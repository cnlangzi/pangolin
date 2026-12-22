//! The pingora custom downstream session for an HTTP/3 request.
//!
//! pingora's public seam for a downstream that is neither h1 nor h2
//! is `pingora_core::protocols::http::custom::server::Session`: a
//! trait that carries the request in and the response out. This
//! module implements it on top of an h3 request stream, so the
//! request reaches pingora's **existing** executor — the same
//! `AppProxy`, the same upstream client, the same forwarding path
//! (invariant 1 and invariant 2).
//!
//! ## What the request looks like on the wire
//!
//! An HTTP/3 request carries no `Host` header: RFC 9114 §4.3 puts
//! the host in the `:authority` pseudo-header. The session therefore
//! puts the authority in the request's **URI** and leaves the header
//! map alone — the gateway's `effective_host` falls back to the URI's
//! authority when there is no `Host` header, exactly like it does for
//! an HTTP/2 request.
//!
//! ## The body
//!
//! The request body comes off the h3 stream in DATA frames. The
//! session reads it the way pingora's h1 session does: one chunk at
//! a time, and `None` when the body is over.

use std::time::Duration;

use async_trait::async_trait;
use bytes::{Buf, Bytes, BytesMut};
use futures_util::Stream;
use h3::server::RequestStream;
use http::HeaderMap;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora_core::protocols::Digest;
use pingora_core::protocols::http::HttpTask;
use pingora_core::protocols::http::custom::CustomMessageWrite;
use pingora_core::protocols::http::custom::server::Session as CustomSession;
use pingora_core::protocols::l4::socket::SocketAddr;
use pingora_core::{Error, ErrorType, Result};

/// The h3 stream the session reads the request from and writes the
/// response to.
pub type H3Stream = RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

/// How much of the request body is kept for a retry.
///
/// The same limit pingora's own sessions use: a body larger than
/// this is not replayable, so the request is not retried (a
/// non-idempotent request is not retried either — see
/// `ProxyHttp::error_while_proxy`).
const RETRY_BUFFER_LIMIT: usize = 64 * 1024;

/// How long the gateway waits for the rest of a request body.
///
/// The same default pingora's own HTTP/1.1 session carries (60 s):
/// a client that sends the request header and then stalls must not
/// pin a request task — and with it a connection and a worker —
/// for ever. The h3 endpoint is a public listener, so an unbounded
/// read is a public liability.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// The downstream session of one HTTP/3 request.
///
/// It owns the h3 stream: the request body is read from it, the
/// response is written to it, and the stream is finished when the
/// response is complete.
pub struct H3Session {
    /// The request the client sent, in pingora's own header type.
    req: RequestHeader,
    /// The h3 stream the request arrived on.
    stream: H3Stream,
    /// The response header, once it has been written.
    response: Option<ResponseHeader>,
    /// Whether the request body has been read to its end.
    body_done: bool,
    /// Whether the request carries a body at all.
    has_body: bool,
    /// The bytes of the request body read so far.
    body_read: usize,
    /// The bytes of the response body written so far.
    body_sent: usize,
    /// The peer address of the QUIC connection.
    client: Option<SocketAddr>,
    /// The local address of the QUIC endpoint.
    server: Option<SocketAddr>,
    /// Whether the request body is being kept for a retry.
    retry_buffering: bool,
    /// The kept request body.
    retry_buffer: BytesMut,
    /// Whether the kept request body outgrew [`RETRY_BUFFER_LIMIT`].
    retry_truncated: bool,
    /// Whether the response has been finished.
    finished: bool,
    /// The read timeout pingora asked for.
    read_timeout: Option<Duration>,
    /// The write timeout pingora asked for.
    write_timeout: Option<Duration>,
    /// The total drain timeout pingora asked for.
    total_drain_timeout: Option<Duration>,
}

impl H3Session {
    /// Build the session for one h3 request.
    ///
    /// `client` and `server` are the QUIC connection's addresses: the
    /// peer address is what the gateway's origin guard and the
    /// `X-Forwarded-For` chain read, so it has to be the real one.
    pub fn new(
        req: RequestHeader,
        stream: H3Stream,
        client: Option<std::net::SocketAddr>,
        server: Option<std::net::SocketAddr>,
    ) -> Self {
        let has_body = request_has_body(&req);
        Self {
            req,
            stream,
            response: None,
            body_done: !has_body,
            has_body,
            body_read: 0,
            body_sent: 0,
            client: client.map(SocketAddr::Inet),
            server: server.map(SocketAddr::Inet),
            retry_buffering: false,
            retry_buffer: BytesMut::new(),
            retry_truncated: false,
            finished: false,
            // The same default pingora's own HTTP/1.1 session
            // carries: a client that sends the request header and
            // then stalls must not pin a request task for ever.
            read_timeout: Some(DEFAULT_READ_TIMEOUT),
            write_timeout: None,
            total_drain_timeout: None,
        }
    }

    /// Finish the h3 stream, once.
    async fn finish_stream(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.stream.finish().await.map_err(|e| {
            Error::explain(ErrorType::WriteError, format!("finish the h3 stream: {e}"))
        })
    }

    /// Read the next chunk of the request body, under the read
    /// timeout.
    ///
    /// The timeout is not optional: the h3 endpoint is a public
    /// listener, and a client that opens a stream and then stalls
    /// would otherwise pin a request task, its connection and a
    /// worker for ever — the transport's keep-alive keeps the
    /// connection open, so the QUIC idle timeout never fires.
    async fn recv_body_chunk(&mut self) -> Result<Option<Bytes>> {
        let timeout = self.read_timeout;
        let read = self.stream.recv_data();
        let result = match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, read).await {
                Ok(result) => result,
                Err(_) => {
                    return Err(Error::explain(
                        ErrorType::ReadError,
                        "the h3 request body read timed out",
                    ));
                }
            },
            None => read.await,
        };
        match result {
            Ok(Some(mut data)) => {
                let len = data.remaining();
                Ok(Some(data.copy_to_bytes(len)))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(Error::explain(
                ErrorType::ReadError,
                format!("read the h3 request body: {e}"),
            )),
        }
    }

    /// Write a chunk of the response body, under the write timeout.
    async fn send_body_chunk(&mut self, data: Bytes) -> Result<()> {
        let timeout = self.write_timeout;
        let send = self.stream.send_data(data);
        match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, send).await {
                Ok(result) => result.map_err(|e| {
                    Error::explain(
                        ErrorType::WriteError,
                        format!("write the h3 response body: {e}"),
                    )
                }),
                Err(_) => Err(Error::explain(
                    ErrorType::WriteError,
                    "the h3 response write timed out",
                )),
            },
            None => send.await.map_err(|e| {
                Error::explain(
                    ErrorType::WriteError,
                    format!("write the h3 response body: {e}"),
                )
            }),
        }
    }
}

/// Turn an h3 request into pingora's request header.
///
/// The authority goes into the request's **URI**, and no `Host`
/// header is created: RFC 9114 §4.3 forbids a `Host` header on an
/// HTTP/3 request, and the gateway's `effective_host` falls back to
/// the URI's authority when there is no `Host` header — exactly like
/// it does for an HTTP/2 request.
///
/// The scheme is `https`: the h3 endpoint only ever serves TLS.
///
/// The version is `HTTP_3`, and that is not a decoration: pingora's
/// executor reads it to know that this is not an HTTP/1.1 request —
/// so it does not look for a `Host` header, and the gateway's
/// `upstream_request_filter` is the one that fills the header in.
pub fn request_header(request: &http::Request<()>) -> Result<RequestHeader> {
    let uri = request.uri();
    let authority = uri.authority().map(|a| a.as_str()).unwrap_or_default();
    let path = uri.path();
    let target = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    // The absolute form carries the authority; pingora derives the
    // origin-form target from the URI when it writes the request
    // upstream.
    let absolute = format!("https://{authority}{target}");
    let parsed: http::Uri = absolute.parse().map_err(|e| {
        Error::explain(
            ErrorType::InvalidHTTPHeader,
            format!("the h3 request target is invalid: {e}"),
        )
    })?;

    let mut header = RequestHeader::build(
        request.method().clone(),
        target.as_bytes(),
        Some(request.headers().len()),
    )
    .map_err(|e| {
        Error::explain(
            ErrorType::InvalidHTTPHeader,
            format!("the h3 request header is invalid: {e}"),
        )
    })?;
    header.set_uri(parsed);
    header.set_version(http::Version::HTTP_3);

    for (name, value) in request.headers() {
        header.append_header(name, value.as_bytes()).map_err(|e| {
            Error::explain(
                ErrorType::InvalidHTTPHeader,
                format!("the h3 request header is invalid: {e}"),
            )
        })?;
    }

    Ok(header)
}

/// Does the request carry a body?
///
/// RFC 9114 §4.1 makes the `Content-Length` header **optional**: a
/// request whose body is streamed (a file upload, a JSON patch) sends
/// no length, and the body is delimited by the DATA frames and ends
/// with the stream's FIN. So "no `Content-Length`" does not mean "no
/// body" — it means "the length is not declared".
///
/// The rule is therefore:
///
/// * a `Content-Length` decides it — a length of zero is no body,
///   a length above zero is a body;
/// * without a `Content-Length`, the **method** decides it. The
///   methods that carry a payload may have one; the ones RFC 9110
///   §9.3 gives no body semantics to certainly have not.
///
/// The methods that may have a body are the ones a body is actually
/// sent with. A `GET` without a `Content-Length` has no body — the
/// same answer the HTTP/1.1 path gives it, so the upstream request
/// is framed the same way on both paths.
fn request_has_body(req: &RequestHeader) -> bool {
    if let Some(len) = req
        .headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        return len > 0;
    }
    method_may_carry_a_body(&req.method)
}

/// The methods whose requests may carry a body.
///
/// RFC 9110 §9.3 gives `GET`, `HEAD`, `OPTIONS`, `TRACE` and
/// `CONNECT` no body semantics; `POST`, `PUT` and `PATCH` carry a
/// payload, and `DELETE` may carry one too.
fn method_may_carry_a_body(method: &http::Method) -> bool {
    matches!(
        method,
        &http::Method::POST | &http::Method::PUT | &http::Method::PATCH | &http::Method::DELETE
    )
}

#[async_trait]
impl CustomSession for H3Session {
    fn req_header(&self) -> &RequestHeader {
        &self.req
    }

    fn req_header_mut(&mut self) -> &mut RequestHeader {
        &mut self.req
    }

    async fn read_body_bytes(&mut self) -> Result<Option<Bytes>> {
        if self.body_done {
            return Ok(None);
        }
        let Some(chunk) = self.recv_body_chunk().await? else {
            self.body_done = true;
            return Ok(None);
        };
        self.body_read += chunk.len();
        if self.retry_buffering {
            // The body is kept so a retry can replay it. A body that
            // outgrows the limit is not replayable, and the request
            // is then not retried at all.
            if self.retry_buffer.len() + chunk.len() > RETRY_BUFFER_LIMIT {
                self.retry_truncated = true;
            } else {
                self.retry_buffer.extend_from_slice(&chunk);
            }
        }
        Ok(Some(chunk))
    }

    async fn drain_request_body(&mut self) -> Result<()> {
        while !self.body_done {
            if self.read_body_bytes().await?.is_none() {
                break;
            }
        }
        Ok(())
    }

    async fn write_response_header(
        &mut self,
        mut resp: Box<ResponseHeader>,
        end: bool,
    ) -> Result<()> {
        // The h1 hop-by-hop headers cannot travel over HTTP/3 either
        // (RFC 9114 §4.2) — the h2 session strips the same set, and
        // a client that honours the rule would reject the response.
        resp.remove_header(&http::header::TRANSFER_ENCODING);
        resp.remove_header(&http::header::CONNECTION);
        resp.remove_header(&http::header::UPGRADE);
        resp.remove_header(&http::HeaderName::from_static("keep-alive"));
        resp.remove_header(&http::HeaderName::from_static("proxy-connection"));
        // The `Date` is the gateway's own, exactly as on the h1 and
        // h2 paths.
        resp.insert_header(
            http::header::DATE,
            pingora_core::protocols::http::date::get_cached_date(),
        )
        .ok();

        let parts = resp.as_owned_parts();
        let response = http::Response::from_parts(parts, ());
        self.stream.send_response(response).await.map_err(|e| {
            Error::explain(
                ErrorType::WriteError,
                format!("write the h3 response header: {e}"),
            )
        })?;
        self.response = Some(*resp);
        if end {
            self.finish_stream().await?;
        }
        Ok(())
    }

    async fn write_response_header_ref(&mut self, resp: &ResponseHeader, end: bool) -> Result<()> {
        self.write_response_header(Box::new(resp.clone()), end)
            .await
    }

    async fn write_body(&mut self, data: Bytes, end: bool) -> Result<()> {
        if !data.is_empty() {
            let len = data.len();
            self.send_body_chunk(data).await?;
            self.body_sent += len;
        }
        if end {
            self.finish_stream().await?;
        }
        Ok(())
    }

    async fn write_trailers(&mut self, trailers: HeaderMap) -> Result<()> {
        self.stream.send_trailers(trailers).await.map_err(|e| {
            Error::explain(
                ErrorType::WriteError,
                format!("write the h3 response trailers: {e}"),
            )
        })
    }

    /// Write the response tasks to the h3 stream.
    ///
    /// This is the path the executor writes the response through:
    /// `write_response_tasks` hands the tasks to
    /// `response_duplex_vec`, and the h1 and h2 sessions implement it
    /// the same way — the header first, then the body, then the
    /// trailers, and the stream is finished when the last task says
    /// so.
    async fn response_duplex_vec(&mut self, tasks: Vec<HttpTask>) -> Result<bool> {
        let mut end_stream = false;
        for task in tasks {
            end_stream = match task {
                HttpTask::Header(header, end) => {
                    self.write_response_header(header, false).await?;
                    end
                }
                HttpTask::Body(data, end) => {
                    if let Some(data) = data {
                        self.write_body(data, false).await?;
                    }
                    end
                }
                HttpTask::UpgradedBody(data, end) => {
                    // An upgraded body never reaches HTTP/3 — the
                    // upgrade is refused before the request gets
                    // here — but the task still has to be consumed.
                    if let Some(data) = data {
                        self.write_body(data, false).await?;
                    }
                    end
                }
                HttpTask::Trailer(trailers) => {
                    if let Some(trailers) = trailers {
                        self.write_trailers(*trailers).await?;
                    }
                    true
                }
                HttpTask::Done => true,
                HttpTask::Failed(e) => return Err(e),
            };
        }
        if end_stream {
            self.finish_stream().await?;
        }
        Ok(end_stream || self.finished)
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    fn get_read_timeout(&self) -> Option<Duration> {
        self.read_timeout
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    fn get_write_timeout(&self) -> Option<Duration> {
        self.write_timeout
    }

    fn set_total_drain_timeout(&mut self, timeout: Option<Duration>) {
        self.total_drain_timeout = timeout;
    }

    fn get_total_drain_timeout(&self) -> Option<Duration> {
        self.total_drain_timeout
    }

    fn request_summary(&self) -> String {
        format!("{} {}", self.req.method, self.req.uri)
    }

    fn response_written(&self) -> Option<&ResponseHeader> {
        self.response.as_ref()
    }

    /// Abandon the response: the stream is reset, so the client can
    /// tell an abandoned response from a complete one.
    async fn shutdown(&mut self, _code: u32, ctx: &str) {
        self.stream.stop_stream(h3::error::Code::H3_INTERNAL_ERROR);
        log::debug!("h3: the response was abandoned: {ctx}");
    }

    fn is_body_done(&mut self) -> bool {
        self.body_done
    }

    async fn finish(&mut self) -> Result<()> {
        self.finish_stream().await
    }

    fn is_body_empty(&mut self) -> bool {
        !self.has_body
    }

    async fn read_body_or_idle(&mut self, no_body_expected: bool) -> Result<Option<Bytes>> {
        if self.body_done || no_body_expected {
            return Ok(None);
        }
        self.read_body_bytes().await
    }

    fn body_bytes_sent(&self) -> usize {
        self.body_sent
    }

    fn body_bytes_read(&self) -> usize {
        self.body_read
    }

    fn digest(&self) -> Option<&Digest> {
        // The h3 handshake is rustls', not OpenSSL's: there is no
        // OpenSSL digest to hand out.
        None
    }

    fn digest_mut(&mut self) -> Option<&mut Digest> {
        None
    }

    fn client_addr(&self) -> Option<&SocketAddr> {
        self.client.as_ref()
    }

    fn server_addr(&self) -> Option<&SocketAddr> {
        self.server.as_ref()
    }

    fn pseudo_raw_h1_request_header(&self) -> Bytes {
        // The h3 request has no h1 wire form: the pseudo header is
        // only used for the h2 session's own logging.
        Bytes::new()
    }

    fn enable_retry_buffering(&mut self) {
        self.retry_buffering = true;
    }

    fn retry_buffer_truncated(&self) -> bool {
        self.retry_truncated
    }

    fn get_retry_buffer(&self) -> Option<Bytes> {
        if self.retry_truncated {
            return None;
        }
        Some(self.retry_buffer.clone().freeze())
    }

    /// The custom message API is not used: an h3 stream carries the
    /// response in the order the proxy writes it.
    async fn finish_custom(&mut self) -> Result<()> {
        self.finish_stream().await
    }

    fn take_custom_message_reader(
        &mut self,
    ) -> Option<Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>> {
        None
    }

    fn restore_custom_message_reader(
        &mut self,
        _reader: Box<dyn Stream<Item = Result<Bytes>> + Unpin + Send + Sync + 'static>,
    ) -> Result<()> {
        Ok(())
    }

    fn take_custom_message_writer(&mut self) -> Option<Box<dyn CustomMessageWrite>> {
        None
    }

    fn restore_custom_message_writer(
        &mut self,
        _writer: Box<dyn CustomMessageWrite>,
    ) -> Result<()> {
        Ok(())
    }

    /// An HTTP/3 request never carries an upgrade: RFC 9114 §4.1
    /// forbids the `Upgrade` header, and RFC 9220's WebSocket over
    /// HTTP/3 is out of scope (issue #377, R9). The h3 layer refuses
    /// such a request before it reaches the proxy.
    fn is_upgrade_req(&self) -> bool {
        false
    }

    fn was_upgraded(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests;
