//! The mock dashboard the node talks to (issue #262, reworked by issue
//! #366).
//!
//! The node dials **out** to the dashboard, so the end-to-end suite
//! needs a dashboard to dial. This module is it: a small HTTP server
//! that answers the `connect` subscription with a stream of commands
//! and collects the `result` of every command.
//!
//! It is a **mock**, not a stub: it checks the node's request the way
//! the real dashboard does — the headers, the timestamp window, the
//! identity and the replay check, in that order — and it **enrols** a
//! node that presents a valid access token (issue #366). A node that
//! presents neither a known node key nor a valid access token is
//! refused, and the two refusals carry two different codes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use api::protocol::canonical::{NONCE_TTL_SECS, is_in_window, is_valid_nonce};
use api::protocol::error::{ApiError, codes, error_body};
use api::protocol::signature::{
    HEADER_ACCESS_TOKEN, HEADER_AUTHORIZATION, HEADER_DASHBOARD_NONCE, HEADER_DASHBOARD_SIG,
    HEADER_DASHBOARD_TS, HEADER_NODE_NONCE, HEADER_NODE_TS,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body::Frame;
use http_body_util::BodyExt;
use http_body_util::Full;
use http_body_util::combinators::BoxBody;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};

/// The body type of the mock's answers.
type MockBody = BoxBody<Bytes, Infallible>;

/// How the mock answers the node's `connect` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handshake {
    /// The dashboard answers correctly.
    Good,
    /// The dashboard echoes a **different** nonce.
    WrongNonce,
    /// The dashboard answers with a timestamp outside the window.
    StaleTimestamp,
    /// The dashboard answers with a signature that does not verify.
    BadSignature,
}

/// The state the mock shares between its connections.
#[derive(Debug)]
struct MockState {
    /// The organisation's **access token** — what a node presents to
    /// enrol itself.
    access_token: String,
    /// The node keys the dashboard knows.
    enrolled: Mutex<HashSet<String>>,
    /// The nonces that were already spent: nonce → the Unix second it
    /// falls out of the window.
    nonces: Mutex<HashMap<String, i64>>,
    /// The commands the test queued.
    commands: Mutex<VecDeque<serde_json::Value>>,
    /// Wakes the connection that is waiting for a command.
    command_notify: Notify,
    /// The results the node sent.
    results: Mutex<Vec<serde_json::Value>>,
    /// Wakes the test that waits for a result.
    result_notify: Notify,
    /// The headers of the last `connect` request.
    connect_headers: Mutex<hyper::HeaderMap>,
    /// The headers of the last `result` request.
    result_headers: Mutex<hyper::HeaderMap>,
    /// How the handshake answers.
    handshake: Mutex<Handshake>,
    /// How many `connect` requests the node made.
    connects: AtomicUsize,
    /// Whether a refusal is answered with a body that never ends.
    hold_refusal: AtomicBool,
    /// Whether a connect request is accepted and then left unanswered.
    hold_connect: AtomicBool,
    /// Whether the subscriptions were closed by the test.
    closed: AtomicBool,
    /// The permit requests the node made: the certificate identifier
    /// and the answer the dashboard gave (issue #371).
    permits: Mutex<Vec<(String, bool)>>,
    /// Whether a permit request is granted, and the reason a refusal
    /// carries.
    permit_granted: Mutex<Permit>,
    /// The certificates the node published: domain → blob.
    published_certs: Mutex<Vec<(String, String)>>,
    /// The challenges the node published: token → key authorization.
    published_challenges: Mutex<HashMap<String, String>>,
    /// The identifiers the dashboard holds a permit for, and the node
    /// that holds it (issue #371, R6).
    ///
    /// The dashboard grants **one** permit per identifier: the second
    /// applicant is refused with `held_by_other` until the holder
    /// publishes its certificate — the issuance's result releases the
    /// identifier, the same way the permit's expiry does.
    held: Mutex<HashMap<String, String>>,
}

/// How the mock dashboard answers a permit request (issue #371).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permit {
    /// The permit is granted.
    Granted,
    /// The permit is refused: another node holds it.
    HeldByOther,
    /// The permit is refused: another node holds it, and this is
    /// which one.
    HeldByOtherWithHolder(String),
    /// The permit is refused: the central store already covers the name.
    Covered,
    /// The permit is refused: the node may not sign the name.
    NotIssuer,
}

impl Permit {
    /// The same refusal, but naming the node that holds the permit.
    fn with_holder(self, holder: &str) -> Self {
        match self {
            Self::HeldByOther => Self::HeldByOtherWithHolder(holder.to_string()),
            other => other,
        }
    }

    /// The answer the mock sends for a permit request.
    fn answer(&self, domain: &str) -> serde_json::Value {
        match self {
            Self::Granted => serde_json::json!({
                "granted": true,
                "permit_id": format!("permit-{domain}"),
                "expires_at": "2026-12-20T12:30:00Z",
            }),
            Self::HeldByOther => serde_json::json!({
                "granted": false,
                "reason": "held_by_other",
                "holder": "gw-02",
                "retry_after_secs": 60,
            }),
            Self::HeldByOtherWithHolder(holder) => serde_json::json!({
                "granted": false,
                "reason": "held_by_other",
                "holder": holder,
                "retry_after_secs": 60,
            }),
            Self::Covered => serde_json::json!({
                "granted": false,
                "reason": "covered",
            }),
            Self::NotIssuer => serde_json::json!({
                "granted": false,
                "reason": "not_issuer",
            }),
        }
    }
}

impl MockState {
    /// Record a result and wake the waiter.
    async fn record_result(&self, result: serde_json::Value) {
        self.results.lock().await.push(result);
        self.result_notify.notify_waiters();
    }

    /// Take the next queued command, if there is one.
    async fn next_command(&self) -> Option<serde_json::Value> {
        self.commands.lock().await.pop_front()
    }

    /// Whether the nonce was already used inside the window.
    async fn is_replay(&self, nonce: &str, now: i64) -> bool {
        let mut nonces = self.nonces.lock().await;
        nonces.retain(|_, expiry| *expiry > now);
        nonces.contains_key(nonce)
    }

    /// Remember a nonce until `now + ttl`.
    async fn remember(&self, nonce: &str, now: i64) {
        let mut nonces = self.nonces.lock().await;
        nonces.retain(|_, expiry| *expiry > now);
        nonces.insert(nonce.to_string(), now + NONCE_TTL_SECS);
    }
}

/// A running mock dashboard.
pub struct MockDashboard {
    /// The dash API base address the node has to be pointed at.
    base: String,
    state: Arc<MockState>,
}

impl MockDashboard {
    /// Start the dashboard on a free port.
    ///
    /// `access_token` is the organisation's enrolment token: a node
    /// that presents it registers itself, and a node that presents
    /// nothing else is refused.
    pub async fn start(access_token: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock dashboard");
        let port = listener.local_addr().expect("the local address").port();
        let state = Arc::new(MockState {
            access_token: access_token.to_string(),
            enrolled: Mutex::new(HashSet::new()),
            nonces: Mutex::new(HashMap::new()),
            commands: Mutex::new(VecDeque::new()),
            command_notify: Notify::new(),
            results: Mutex::new(Vec::new()),
            result_notify: Notify::new(),
            connect_headers: Mutex::new(hyper::HeaderMap::new()),
            result_headers: Mutex::new(hyper::HeaderMap::new()),
            handshake: Mutex::new(Handshake::Good),
            connects: AtomicUsize::new(0),
            hold_refusal: AtomicBool::new(false),
            hold_connect: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            permits: Mutex::new(Vec::new()),
            permit_granted: Mutex::new(Permit::Granted),
            published_certs: Mutex::new(Vec::new()),
            published_challenges: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
        });

        let accept_state = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = accept_state.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let state = state.clone();
                        async move { Ok::<_, Infallible>(handle(state, req).await) }
                    });
                    let mut builder = hyper::server::conn::http1::Builder::new();
                    if let Err(e) = builder.serve_connection(io, service).await {
                        // The node closes the subscription on every
                        // reconnect — that is not an error.
                        let msg = e.to_string();
                        if !msg.contains("closed") && !msg.contains("reset") {
                            log::debug!("mock dashboard: the connection ended: {msg}");
                        }
                    }
                });
            }
        });

        Self {
            base: format!("http://127.0.0.1:{port}/api/v1/"),
            state,
        }
    }

    /// The dash API base address.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Register a node key as **already known** to the dashboard.
    ///
    /// This is the "the dashboard already knows this node" case: the
    /// node presents its key, the dashboard lets it through and the
    /// access token is ignored.
    pub async fn enroll(&self, node_key: &str) {
        self.state
            .enrolled
            .lock()
            .await
            .insert(node_key.to_string());
    }

    /// Queue a command; the node receives it on the open subscription.
    pub async fn send_command(&self, command: serde_json::Value) {
        self.state.commands.lock().await.push_back(command);
        self.state.command_notify.notify_waiters();
    }

    /// Queue a frame of another type — the dashboard's own control
    /// traffic. The node must not run it as a command.
    pub async fn send_frame(&self, event: &str, data: &str) {
        self.state
            .commands
            .lock()
            .await
            .push_back(serde_json::json!({ "__event": event, "__data": data }));
        self.state.command_notify.notify_waiters();
    }

    /// Queue a `GET` command and return its id.
    pub async fn send_get(&self, id: &str, path: &str) -> String {
        let id = id.to_string();
        self.send_command(serde_json::json!({
            "id": id,
            "method": "GET",
            "path": path,
        }))
        .await;
        id
    }

    /// Wait for the next result the node sent.
    ///
    /// The result is **taken** out of the queue: a second call waits
    /// for the next one.
    pub async fn wait_for_result(&self, within: Duration) -> Option<serde_json::Value> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            // A result that arrived while the test was not waiting is
            // still a result.
            let mut results = self.state.results.lock().await;
            if !results.is_empty() {
                return Some(results.remove(0));
            }
            drop(results);
            let notified = self.state.result_notify.notified();
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    /// Close every open subscription.
    ///
    /// The node sees the end of the stream and reconnects — the
    /// regression `the_node_reconnects_after_the_subscription_ends`
    /// pins.
    pub async fn close_subscriptions(&self) {
        self.state.closed.store(true, Ordering::SeqCst);
        self.state.command_notify.notify_waiters();
    }

    /// Take every result the node sent.
    pub async fn take_results(&self) -> Vec<serde_json::Value> {
        std::mem::take(&mut *self.state.results.lock().await)
    }

    /// How many `connect` requests the node made.
    pub fn connects(&self) -> usize {
        self.state.connects.load(Ordering::SeqCst)
    }

    /// The headers of the last `connect` request.
    pub async fn connect_headers(&self) -> hyper::HeaderMap {
        self.state.connect_headers.lock().await.clone()
    }

    /// The headers of the last `result` request.
    pub async fn result_headers(&self) -> hyper::HeaderMap {
        self.state.result_headers.lock().await.clone()
    }

    /// Change how the handshake answers.
    pub async fn set_handshake(&self, handshake: Handshake) {
        *self.state.handshake.lock().await = handshake;
    }

    /// Answer a refusal with a body that **never ends**.
    ///
    /// The status line goes out and the body does not: a dashboard
    /// that does this must not be able to park the node's channel for
    /// ever.
    pub async fn hold_the_refusal(&self, hold: bool) {
        self.state.hold_refusal.store(hold, Ordering::SeqCst);
    }

    /// How the dashboard answers a permit request (issue #371).
    pub async fn set_permit(&self, permit: Permit) {
        *self.state.permit_granted.lock().await = permit;
    }

    /// The permit requests the node made: the identifier and whether
    /// the dashboard granted it.
    pub async fn permits(&self) -> Vec<(String, bool)> {
        self.state.permits.lock().await.clone()
    }

    /// The certificates the node published.
    pub async fn published_certs(&self) -> Vec<(String, String)> {
        self.state.published_certs.lock().await.clone()
    }

    /// The challenges the node published.
    pub async fn published_challenges(&self) -> HashMap<String, String> {
        self.state.published_challenges.lock().await.clone()
    }

    /// Publish a challenge the node will pull (issue #371).
    ///
    /// The peer node holds no copy of the issuer's challenge file, so
    /// the dashboard keeps it for the peer.
    pub async fn publish_challenge(&self, token: &str, key_authorization: &str) {
        self.state
            .published_challenges
            .lock()
            .await
            .insert(token.to_string(), key_authorization.to_string());
    }

    /// Accept a connect request and then say **nothing** (issue #368).
    ///
    /// The TCP connection is accepted and the request is read — but
    /// the response headers never go out. A dashboard that does this
    /// must not be able to park the node's channel for ever: the node
    /// has to give up on the attempt and try again.
    pub async fn hold_the_connect(&self, hold: bool) {
        self.state.hold_connect.store(hold, Ordering::SeqCst);
    }
}

/// One HTTP request of the mock dashboard.
async fn handle(state: Arc<MockState>, req: hyper::Request<Incoming>) -> hyper::Response<MockBody> {
    let path = req.uri().path().to_string();
    log::debug!("mock dashboard: a request for {path}");
    if path.ends_with("/connect") {
        return connect(state, req).await;
    }
    if path.ends_with("/result") {
        return result(state, req).await;
    }
    // The certificate extension (issue #371). The order matters: the
    // challenge of one token is a path of its own, and the collection
    // of the challenges shares the prefix.
    if path.ends_with("/certs/permits") {
        return permits(state, req).await;
    }
    if path.ends_with("/certs/challenges") {
        return publish_challenge(state, req).await;
    }
    if let Some(index) = path.rfind("/certs/challenges/") {
        let token = &path[index + "/certs/challenges/".len()..];
        return pull_challenge(&state, token).await;
    }
    if path.ends_with("/certs") {
        return publish_cert(state, req).await;
    }
    hyper::Response::builder()
        .status(404)
        .body(BoxBody::new(Full::new(Bytes::from_static(
            b"no such endpoint",
        ))))
        .expect("the 404 response builds")
}

/// The `connect` subscription: the handshake headers and the stream of
/// commands.
async fn connect(
    state: Arc<MockState>,
    req: hyper::Request<Incoming>,
) -> hyper::Response<MockBody> {
    state.connects.fetch_add(1, Ordering::SeqCst);
    *state.connect_headers.lock().await = req.headers().clone();

    if state.hold_connect.load(Ordering::SeqCst) {
        // The connection is accepted and the request is read — but
        // the response headers never go out. A dashboard that does
        // this must not be able to park the node's channel for ever
        // (issue #368).
        return std::future::pending().await;
    }

    // The dashboard checks the node's request the way the real one
    // does: the headers, the timestamp window, the identity and the
    // replay check — in that order.
    let now = api::protocol::now_secs();
    if let Err(e) = authenticate(&state, req.headers(), now).await {
        log::warn!("mock dashboard: the connect was refused: {e}");
        if state.hold_refusal.load(Ordering::SeqCst) {
            // The status line goes out, the body never does.
            return hyper::Response::builder()
                .status(e.status)
                .header("content-type", "application/json")
                .body(BoxBody::new(HeldBody))
                .expect("the refusal response builds");
        }
        return error_response(&e);
    }

    let handshake = *state.handshake.lock().await;
    let headers = handshake_headers(&state, &req, handshake);

    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
    let pump_state = state.clone();
    tokio::spawn(async move {
        loop {
            if tx.is_closed() {
                // The node went away.
                break;
            }
            if pump_state.closed.load(Ordering::SeqCst) {
                // The test closed the subscription: dropping the
                // sender ends the response body, and the node sees
                // the end of the stream.
                break;
            }
            let command = pump_state.next_command().await;
            match command {
                Some(command) => {
                    // A frame with an event type carries its payload
                    // under `__data` — the dashboard's control traffic.
                    let frame = match command.get("__event") {
                        Some(event) => format!(
                            "event: {event}\ndata: {}\n\n",
                            command
                                .get("__data")
                                .and_then(|d| d.as_str())
                                .unwrap_or_default()
                        ),
                        None => format!("data: {command}\n\n"),
                    };
                    log::debug!("mock dashboard: pushing a frame: {frame}");
                    if tx.send(Bytes::from(frame)).await.is_err() {
                        break;
                    }
                }
                None => {
                    tokio::select! {
                        _ = pump_state.command_notify.notified() => {}
                        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                }
            }
        }
    });

    let mut response = hyper::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache");
    for (name, value) in headers.iter() {
        response = response.header(name, value);
    }
    response
        .body(BoxBody::new(SseBody { rx }))
        .expect("the connect response builds")
}

/// The `result` of a command's result.
async fn result(state: Arc<MockState>, req: hyper::Request<Incoming>) -> hyper::Response<MockBody> {
    let method = req.method().clone();
    let path = req.uri().path_and_query().map(|p| p.as_str().to_string());
    let headers = req.headers().clone();
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes().to_vec())
        .unwrap_or_default();
    *state.result_headers.lock().await = headers.clone();

    // The dashboard refuses a result bigger than the limit — the
    // same limit the inbound API put on a request body.
    if body.len() > ngx::dashboard_client::MAX_REPORT_BYTES {
        return hyper::Response::builder()
            .status(413)
            .body(BoxBody::new(Full::new(Bytes::from_static(
                b"the result is too big",
            ))))
            .expect("the 413 response builds");
    }

    let now = api::protocol::now_secs();
    if let Err(e) = authenticate(&state, &headers, now).await {
        log::warn!("mock dashboard: the result was refused: {e}");
        return error_response(&e);
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    log::debug!("mock dashboard: a result arrived: {parsed}");
    state.record_result(parsed).await;

    hyper::Response::builder()
        .status(200)
        .body(BoxBody::new(Full::new(Bytes::from_static(b"ok"))))
        .expect("the 200 response builds")
}

/// Authenticate a request the node sent.
///
/// The four checks run in the order the protocol names, and each of
/// them carries its own error code:
///
/// | # | check | failure |
/// | --- | --- | --- |
/// | 1 | the three headers are present and well-formed | `400 malformed_request` |
/// | 2 | `\|now - ts\| ≤ 300` | `401 timestamp_out_of_window` |
/// | 3 | the node key is known — or the access token enrols it | `401 invalid_token` / `401 invalid_access_token` |
/// | 4 | the nonce was not used inside the window | `401 replayed_nonce` |
///
/// The identity check is the enrolment (issue #366): a node key the
/// dashboard does not know is enrolled with the access token, and a
/// node that presents no access token at all is refused.
async fn authenticate(
    state: &MockState,
    headers: &hyper::HeaderMap,
    now: i64,
) -> Result<(), ApiError> {
    // 1 — the headers.
    let ts = headers
        .get(HEADER_NODE_TS)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::malformed(format!("the {HEADER_NODE_TS} header is missing")))?
        .trim()
        .parse::<i64>()
        .map_err(|_| {
            ApiError::malformed(format!(
                "the {HEADER_NODE_TS} header is not a Unix timestamp"
            ))
        })?;
    let nonce = headers
        .get(HEADER_NODE_NONCE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::malformed(format!("the {HEADER_NODE_NONCE} header is missing")))?
        .trim()
        .to_string();
    if !is_valid_nonce(&nonce) {
        return Err(ApiError::malformed(format!(
            "the {HEADER_NODE_NONCE} header must be 32 hex characters"
        )));
    }
    let presented = headers
        .get(HEADER_AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::malformed("the Authorization header is missing"))?
        .trim();
    let bearer = presented
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| ApiError::malformed("the Authorization header is not a bearer token"))?;

    // 2 — the timestamp window.
    if !is_in_window(now, ts) {
        return Err(ApiError::unauthorized(
            codes::TIMESTAMP_OUT_OF_WINDOW,
            "the request's timestamp is outside the accepted window",
        ));
    }

    // 3 — the identity.
    if !state.enrolled.lock().await.contains(bearer) {
        let access = headers
            .get(HEADER_ACCESS_TOKEN)
            .and_then(|v| v.to_str().ok())
            .map(|token| token.trim().to_string());
        match access {
            None => {
                return Err(ApiError::unauthorized(
                    codes::INVALID_TOKEN,
                    "the node key is not known",
                ));
            }
            Some(token) if token == state.access_token => {
                // The access token is valid: the node key in the
                // `Authorization` header becomes a known node.
                state.enrolled.lock().await.insert(bearer.to_string());
            }
            Some(_) => {
                return Err(ApiError::unauthorized(
                    codes::INVALID_ACCESS_TOKEN,
                    "the access token is not known",
                ));
            }
        }
    }

    // 4 — the replay check.
    if state.is_replay(&nonce, now).await {
        return Err(ApiError::unauthorized(
            codes::REPLAYED_NONCE,
            "the nonce was already used inside the accepted window",
        ));
    }
    state.remember(&nonce, now).await;
    Ok(())
}

/// `POST /certs/permits` — the node asks for a permit to issue a
/// certificate (issue #371).
///
/// The answer is the configured one; the request is recorded so the
/// test can see **which** identifier the node asked for.
async fn permits(
    state: Arc<MockState>,
    req: hyper::Request<Incoming>,
) -> hyper::Response<MockBody> {
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes().to_vec())
        .unwrap_or_default();
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let domain = parsed
        .get("domain")
        .and_then(|d| d.as_str())
        .unwrap_or_default()
        .to_string();
    let permit = state.permit_granted.lock().await.clone();
    // The dashboard grants **one** permit per identifier (issue #371,
    // R6): a second applicant is refused until the holder publishes
    // its certificate.
    let holder = state.held.lock().await.get(&domain).cloned();
    let (permit, granted) = match (&permit, holder) {
        (Permit::Granted, None) => {
            state
                .held
                .lock()
                .await
                .insert(domain.clone(), "gw-01".to_string());
            (permit.clone(), true)
        }
        (Permit::Granted, Some(holder)) => (Permit::HeldByOther.with_holder(&holder), false),
        _ => (permit.clone(), false),
    };
    state.permits.lock().await.push((domain.clone(), granted));

    let answer = permit.answer(&domain);
    hyper::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(BoxBody::new(Full::new(Bytes::from(
            serde_json::to_vec(&answer).expect("the answer is JSON"),
        ))))
        .expect("the answer response builds")
}

/// `POST /certs` — the node publishes a signed certificate (issue #371).
async fn publish_cert(
    state: Arc<MockState>,
    req: hyper::Request<Incoming>,
) -> hyper::Response<MockBody> {
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes().to_vec())
        .unwrap_or_default();
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let domain = parsed
        .get("domain")
        .and_then(|d| d.as_str())
        .unwrap_or_default()
        .to_string();
    let blob = parsed
        .get("blob")
        .and_then(|b| b.as_str())
        .unwrap_or_default()
        .to_string();
    state
        .published_certs
        .lock()
        .await
        .push((domain.clone(), blob));
    // The issuance's result releases the identifier: the next
    // applicant may take over (issue #371).
    state.held.lock().await.remove(&domain);

    hyper::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(BoxBody::new(Full::new(Bytes::from_static(b"{}"))))
        .expect("the answer response builds")
}

/// `POST /certs/challenges` — the node publishes an http-01 challenge
/// it is answering (issue #371).
async fn publish_challenge(
    state: Arc<MockState>,
    req: hyper::Request<Incoming>,
) -> hyper::Response<MockBody> {
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| b.to_bytes().to_vec())
        .unwrap_or_default();
    let parsed: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let token = parsed
        .get("token")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();
    let key_authorization = parsed
        .get("key_authorization")
        .and_then(|k| k.as_str())
        .unwrap_or_default()
        .to_string();
    state
        .published_challenges
        .lock()
        .await
        .insert(token, key_authorization);

    hyper::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(BoxBody::new(Full::new(Bytes::from_static(b"{}"))))
        .expect("the answer response builds")
}

/// `GET /certs/challenges/{token}` — the node pulls a challenge the
/// issuer published (issue #371).
async fn pull_challenge(state: &Arc<MockState>, token: &str) -> hyper::Response<MockBody> {
    let token = urlencoding::decode(token).unwrap_or_default().into_owned();
    let answer = state.published_challenges.lock().await.get(&token).cloned();
    match answer {
        Some(key_authorization) => {
            let body = serde_json::json!({
                "token": token,
                "key_authorization": key_authorization,
            });
            hyper::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(BoxBody::new(Full::new(Bytes::from(
                    serde_json::to_vec(&body).expect("the answer is JSON"),
                ))))
                .expect("the answer response builds")
        }
        None => hyper::Response::builder()
            .status(404)
            .body(BoxBody::new(Full::new(Bytes::from_static(
                b"no such challenge",
            ))))
            .expect("the 404 response builds"),
    }
}

/// The error envelope of a refusal.
fn error_response(e: &ApiError) -> hyper::Response<MockBody> {
    hyper::Response::builder()
        .status(e.status)
        .header("content-type", "application/json")
        .body(BoxBody::new(Full::new(Bytes::from(error_body(e)))))
        .expect("the error response builds")
}

/// The three headers of the dashboard's answer to a `connect` request.
fn handshake_headers(
    state: &MockState,
    req: &hyper::Request<Incoming>,
    handshake: Handshake,
) -> hyper::HeaderMap {
    let sent_nonce = req
        .headers()
        .get(HEADER_NODE_NONCE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();

    let ts = match handshake {
        Handshake::StaleTimestamp => api::protocol::now_secs() - 3_600,
        _ => api::protocol::now_secs(),
    };
    let nonce = match handshake {
        Handshake::WrongNonce => "00000000000000000000000000000000".to_string(),
        _ => sent_nonce,
    };
    let signature = match handshake {
        Handshake::BadSignature => URL_SAFE_NO_PAD.encode(b"not-the-sentinel"),
        _ => URL_SAFE_NO_PAD.encode(api::protocol::signature::MOCK_SIGNATURE),
    };

    let mut headers = hyper::HeaderMap::new();
    headers.insert(
        HEADER_DASHBOARD_TS,
        ts.to_string().parse().expect("the header value is valid"),
    );
    headers.insert(
        HEADER_DASHBOARD_NONCE,
        nonce.parse().expect("the header value is valid"),
    );
    headers.insert(
        HEADER_DASHBOARD_SIG,
        signature.parse().expect("the header value is valid"),
    );
    headers
}

/// A body that never ends.
///
/// The dashboard answers `401` and then holds the connection open — a
/// dashboard that does that must not be able to park the node's
/// channel for ever.
struct HeldBody;

impl hyper::body::Body for HeldBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Pending
    }
}

/// The body of the subscription: the frames the mock pushes.
struct SseBody {
    rx: tokio::sync::mpsc::Receiver<Bytes>,
}

impl hyper::body::Body for SseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx
            .poll_recv(cx)
            .map(|frame| frame.map(|bytes| Ok(Frame::data(bytes))))
    }
}
