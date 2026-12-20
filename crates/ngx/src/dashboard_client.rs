//! The outbound dashboard channel (issue #262, reworked by issue
//! #366).
//!
//! The node dials **out** to the dashboard: it opens an SSE
//! subscription, executes the commands that arrive on it and reports
//! every result back over a plain HTTP POST. A gateway behind a NAT —
//! or on a private network — is reachable, because it is the one that
//! opens the connection, and the node exposes **no** management port
//! of its own.
//!
//! ## The two directions
//!
//! * **down** — `GET {dash_api}connect` with `Accept:
//!   text/event-stream`. The dashboard answers with the stream of
//!   commands.
//! * **up** — `POST {dash_api}result` with the JSON body
//!   `{"id", "status", "headers", "body"}`.
//!
//! ## The credentials (issue #366)
//!
//! The node holds **its own** identity on the channel: the **node
//! key**. It travels as the bearer credential of every request, and
//! the node signs nothing any more — a signature under the same key
//! would say nothing the bearer does not.
//!
//! The **access token** is the organisation's enrolment token. It
//! rides on the connect request only, and only when it is
//! configured: the dashboard registers the node key it finds in the
//! `Authorization` header and remembers it. Every connect request
//! carries both, so the node needs no state of its own about whether
//! it is enrolled — the dashboard decides.
//!
//! The dashboard's answer to the connect request is signed with the
//! dashboard's Ed25519 key, and the node verifies it against the key
//! compiled into the binary.
//!
//! ## What never happens here
//!
//! A dashboard that is unreachable, slow or hostile must not take the
//! gateway down (invariant 6). Every failure of the channel is
//! contained: the subscription is retried with an exponential
//! backoff, a command that cannot be parsed is skipped, and a result
//! that cannot be reported is kept until it can be.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use api::client::{NodeClient, NodeRequest};
use api::protocol::canonical::{CanonicalRequest, canonical_string, is_in_window, is_valid_nonce};
use api::protocol::error::codes;
use api::protocol::signature::{
    DashboardKey, HEADER_ACCESS_TOKEN, HEADER_DASHBOARD_NONCE, HEADER_DASHBOARD_SIG,
    HEADER_DASHBOARD_TS, HEADER_NODE_HOSTNAME,
};
use api::server::{ApiRequest, ApiState};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use pangolin_core::{App, DashboardStatus};
use rand::Rng;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::runtime::{Service, ServiceContext};
use crate::sse_client::{SseFrame, SseParser};

/// The endpoint the node subscribes to, relative to the dash API
/// base.
pub const CONNECT_PATH: &str = "connect";

/// The endpoint the node reports to, relative to the dash API base.
pub const RESULT_PATH: &str = "result";

/// The first backoff between two connection attempts.
const BACKOFF_BASE: Duration = Duration::from_secs(1);

/// The longest backoff between two connection attempts.
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// How long the node waits before it looks at the settings again when
/// it has nothing to dial with.
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How often the node checks whether the operator changed the
/// settings while the subscription is up.
const CONFIG_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// How often the node re-reads the settings while it is **offline**.
///
/// The admin UI and the channel are not always in the same process:
/// during a handover the new generation has to learn that the
/// operator changed the settings without the old one telling it. The
/// poll is that fallback — the in-process signal is the fast path
/// (issue #368).
const OFFLINE_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How long the node waits for the dashboard's **response headers**.
///
/// A dashboard that accepts the TCP connection and then says nothing
/// must not park the channel for ever (issue #368): the node would
/// neither back off nor reconnect, and the operator would watch a
/// channel that is neither online nor offline.
///
/// The bound is on the **headers**, not on the whole exchange: the
/// connect request answers with an event stream that stays open for
/// as long as the subscription lives, so a total timeout would cut
/// the stream off.
const CONNECT_HEADER_TIMEOUT: Duration = Duration::from_secs(15);

/// How many results may wait for the dashboard.
///
/// The queue is bounded: a dashboard that accepts the subscription but
/// refuses the reports would otherwise make the node hold a result
/// per command — up to a megabyte each — until the process runs out
/// of memory. The oldest result is dropped when the queue is full.
const MAX_PENDING_RESULTS: usize = 64;

/// The largest report the node sends, in bytes.
///
/// The same limit the inbound API put on a request body: the
/// dashboard refuses a bigger one, so the node does not send it. A
/// result that does not fit is **dropped**, not retried — it never
/// will.
pub const MAX_REPORT_BYTES: usize = 1024 * 1024;

/// How many bytes of a refusal the node reads.
///
/// The dashboard's answer to a refused connect carries the error
/// envelope — the node reads the `code` out of it. The read is
/// bounded: a dashboard that streams a gigabyte of prose is not
/// allowed to make the node hold it in memory.
const MAX_REFUSAL_BYTES: usize = 8 * 1024;

/// How long the node waits for a refused request's body.
///
/// A refusal is answered with a small envelope, so the body is either
/// already there or never coming. The timeout is what keeps a
/// dashboard that answers `401` and then holds the connection open
/// from parking the channel: the node gives up on the envelope, logs
/// the refusal without a code and backs off.
const REFUSAL_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The command the dashboard sends down the subscription.
#[derive(Debug, Clone, Deserialize)]
pub struct Command {
    /// The dashboard's id for this command. The node carries it back
    /// in the result.
    pub id: String,
    /// The HTTP method, upper-case.
    #[serde(default)]
    pub method: String,
    /// The request target — path **and** query string, as it was in
    /// today's REST API.
    #[serde(default)]
    pub path: String,
    /// The request body. `null` or absent means "no body".
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

/// The result the node reports back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    /// The id of the command this result belongs to.
    pub id: String,
    /// The HTTP status the command's request answered with.
    pub status: u16,
    /// The response headers.
    pub headers: std::collections::BTreeMap<String, String>,
    /// The response body, base64-encoded.
    ///
    /// Base64 and not text: the body of a raw-log command is
    /// arbitrary bytes, and the encoding has to survive the round
    /// trip unchanged.
    pub body: String,
}

/// The connection settings the node reads out of the database.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChannelConfig {
    /// The node key — the node's own credential on the channel.
    node_key: String,
    /// The organisation's enrolment token.
    access_token: String,
    /// The dashboard's API base address.
    dash_api: String,
    /// Whether the node runs in the **cluster** mode (issue #371).
    ///
    /// A standalone node does not dial the dashboard at all: it has no
    /// fleet to share its certificates with, and "connected to the
    /// dashboard" is what makes a node a cluster node.
    is_cluster: bool,
}

/// Why a result could not be reported.
#[derive(Debug)]
enum ReportFailure {
    /// The dashboard could not be reached — the result is retried
    /// after a backoff.
    Transient(anyhow::Error),
    /// The result will never be accepted — it is dropped.
    Permanent(anyhow::Error),
}

/// Why the subscription ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disconnect {
    /// The stream ended — the dashboard closed it or the network
    /// dropped. The node reconnects after a backoff.
    Ended,
    /// The operator changed the settings. The node reconnects at once,
    /// with the new ones.
    Reconfigured,
}

/// How a wait for a settings change ended (issue #368).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// The settings changed: the channel dials with the new ones at
    /// once, without waiting out the backoff.
    Changed,
    /// The wait is over and nothing changed: the channel tries again
    /// after the backoff.
    Unchanged,
    /// The shutdown was cancelled.
    Stopped,
}

/// An endpoint of the dash API: the URL to call and the request target
/// the canonical string has to cover.
#[derive(Debug, Clone)]
pub(crate) struct Endpoint {
    pub(crate) url: reqwest::Url,
    pub(crate) target: String,
}

/// Build the endpoint `name` of the dash API at `base`.
///
/// The base is normalised to end with a slash, so a base without one
/// still resolves to `{base}/{name}` instead of replacing its last
/// segment.
pub(crate) fn endpoint(base: &str, name: &str) -> anyhow::Result<Endpoint> {
    let base = format!("{}/", base.trim_end_matches('/'));
    let url = reqwest::Url::parse(&base)?.join(name)?;
    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    Ok(Endpoint { url, target })
}

/// Read the error code out of a refused request's body.
///
/// The dashboard's envelope is `{"error":{"code":…}}`. Only the
/// **code** is read: the message is third-party text, and a
/// credential must never reach the node's log (issue #366).
///
/// The read is bounded twice over: at most [`MAX_REFUSAL_BYTES`] are
/// kept, and the read gives up after [`REFUSAL_READ_TIMEOUT`]. A
/// dashboard that answers `401` and then holds the body open must not
/// be able to park the channel for ever — the node would neither back
/// off nor reconnect, and a cancelled shutdown would not be seen.
async fn read_refusal(response: reqwest::Response, shutdown: &CancellationToken) -> Option<String> {
    let mut stream = response.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    let deadline = tokio::time::Instant::now() + REFUSAL_READ_TIMEOUT;
    while body.len() < MAX_REFUSAL_BYTES {
        let next = tokio::select! {
            _ = shutdown.cancelled() => return None,
            next = tokio::time::timeout_at(deadline, stream.next()) => next.ok()?,
        };
        // The stream ended: the body is complete.
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.ok()?;
        let room = MAX_REFUSAL_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    let json: serde_json::Value = serde_json::from_slice(&body).ok()?;
    json.get("error")?
        .get("code")?
        .as_str()
        .map(|code| code.to_string())
}

/// Whether the channel may dial `dash_api`.
///
/// The address has to be one the protocol can use: an absolute `http`
/// or `https` URL. The protocol does **not** insist on TLS — the
/// address is the operator's to fill in, and a self-hosted deployment
/// or a test environment often has no certificate (issue #366). A
/// scheme that is neither is a typo, and a typo is refused here
/// rather than at the dial.
fn check_dash_api(dash_api: &str) -> anyhow::Result<()> {
    if let Err(e) = pangolin_core::credential::validate_dash_api(dash_api) {
        anyhow::bail!("the dashboard address {dash_api:?} is not usable: {e:?}");
    }
    Ok(())
}

/// The message the node writes down when the dashboard refuses the
/// connect request.
///
/// The wording is the **node's own** — the dashboard's message is
/// never echoed back. The two refusals an operator has to act on
/// differently get two different sentences, and each of them names
/// the way out: a refused access token means the operator has to
/// update it, an unknown node key means the node was never enrolled
/// (or its record was deleted) — which the access token fixes on the
/// next connect.
fn refusal_message(code: Option<&str>, status: reqwest::StatusCode) -> String {
    match code {
        Some(codes::INVALID_ACCESS_TOKEN) => {
            "the dashboard refused the access token — it was rotated, revoked or never valid; \
             update it on the settings page"
                .to_string()
        }
        Some(codes::INVALID_TOKEN) => {
            "the dashboard does not know this node key — the node was never enrolled, or its \
             record was deleted; check the access token on the settings page"
                .to_string()
        }
        Some(codes::TIMESTAMP_OUT_OF_WINDOW) => {
            "the dashboard refused the request: this machine's clock is more than five minutes off"
                .to_string()
        }
        other => format!(
            "the dashboard refused the connect request: {status} ({})",
            other.unwrap_or("no code")
        ),
    }
}

/// The exponential backoff between two connection attempts.
///
/// The delay doubles from one second up to a minute, and every delay
/// carries a jitter: a fleet of nodes that lost the dashboard at the
/// same moment must not come back at the same moment.
#[derive(Debug, Default)]
struct Backoff {
    attempt: u32,
}

impl Backoff {
    /// The delay before the next attempt.
    fn next(&mut self) -> Duration {
        let shift = self.attempt.min(6);
        self.attempt = self.attempt.saturating_add(1);
        let full = BACKOFF_BASE.saturating_mul(1u32 << shift).min(BACKOFF_MAX);
        // Half the delay plus a random half: the delay never falls
        // below `full / 2` and never rises above `full`.
        let half = full / 2;
        let extra = rand::thread_rng().gen_range(0..=half.as_nanos() as u64);
        half + Duration::from_nanos(extra)
    }

    /// Forget the attempts — the channel is up again.
    fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// The outbound channel to the dashboard.
pub struct DashboardClient {
    app: Arc<App>,
    http: reqwest::Client,
    key: Arc<dyn DashboardKey>,
    state: Arc<ApiState>,
    /// The results that could not be reported yet.
    pending: Arc<Mutex<VecDeque<CommandResult>>>,
    /// Wakes the reporting task when a result is queued.
    notify: Arc<Notify>,
}

impl DashboardClient {
    /// Build the client.
    ///
    /// The HTTP client is the gateway's own control-plane client: it
    /// verifies the dashboard's certificate against the **system's**
    /// certificate store, the same way the provider range fetch does.
    pub fn new(app: Arc<App>, key: Arc<dyn DashboardKey>) -> anyhow::Result<Self> {
        let http = crate::http_client::build_stream_client()?;
        let state = Arc::new(ApiState::new(app.clone(), key.clone()));
        Ok(Self {
            app,
            http,
            key,
            state,
            pending: Arc::new(Mutex::new(VecDeque::new())),
            notify: Arc::new(Notify::new()),
        })
    }

    /// Run the channel until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) -> anyhow::Result<()> {
        // The reporting task runs next to the subscription: a result
        // that could not be reported must not block the commands that
        // follow it.
        let reporter = {
            let client = self.clone_handle();
            let shutdown = shutdown.clone();
            tokio::spawn(async move { client.report_loop(shutdown).await })
        };

        let mut backoff = Backoff::default();
        // The settings the channel is running on. `None` until the
        // first read: nothing has been dialed yet.
        let mut active: Option<ChannelConfig> = None;
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            let config = match self.read_config().await {
                Ok(Some(config)) => config,
                // No row yet — the gateway has not been set up.
                Ok(None) => {
                    self.publish_offline(None);
                    active = None;
                    // The wait ends at once when the admin UI writes
                    // the row: the operator must not wait out the
                    // idle poll for the channel to notice what they
                    // just saved.
                    if !self.sleep_until_signal(IDLE_POLL_INTERVAL, &shutdown).await {
                        break;
                    }
                    continue;
                }
                // The database is unhappy: that is a failure of the
                // channel, and it is reported like one.
                Err(e) => {
                    log::warn!("dashboard: the channel failed: {e}");
                    self.publish_offline(Some(e.to_string()));
                    if !self.sleep_until_signal(IDLE_POLL_INTERVAL, &shutdown).await {
                        break;
                    }
                    continue;
                }
            };
            if !config.is_cluster {
                // The **standalone** mode (issue #371): the node does
                // not dial the dashboard at all — not even with
                // credentials in the row. It issues its certificates
                // itself and has nobody to share them with.
                self.publish_offline(None);
                active = Some(config);
                // Same here: the operator's first save must reach the
                // channel at once, not after the idle poll — the mode
                // may have just been switched.
                if !self.sleep_until_signal(IDLE_POLL_INTERVAL, &shutdown).await {
                    break;
                }
                continue;
            }
            if config.node_key.trim().is_empty() && config.access_token.trim().is_empty() {
                // Neither an access token nor a node key: the node has
                // nothing to dial with and nothing to enrol itself
                // with, so it does not dial at all. The gateway keeps
                // serving.
                self.publish_offline(None);
                active = Some(config);
                // Same here: the operator's first save must reach the
                // channel at once, not after the idle poll.
                if !self.sleep_until_signal(IDLE_POLL_INTERVAL, &shutdown).await {
                    break;
                }
                continue;
            }
            // A changed setting is a **new intent**, not another
            // failure: the backoff starts over (issue #368). Without
            // this the operator's edit would wait out a backoff that
            // had grown to a minute.
            if let Some(previous) = active.as_ref()
                && previous != &config
            {
                log::info!("dashboard: the settings changed — reconnecting at once");
                backoff.reset();
            }
            active = Some(config.clone());

            match self.connect_and_serve(&config, &shutdown).await {
                Ok(Disconnect::Reconfigured) => {
                    // The operator changed the settings: reconnect at
                    // once, with the new ones.
                    backoff.reset();
                    continue;
                }
                Ok(Disconnect::Ended) => {
                    // The subscription is gone: the node is not
                    // connected any more.
                    log::info!("dashboard: the subscription ended");
                    self.publish_offline(None);
                }
                Err(e) => {
                    log::warn!("dashboard: the channel failed: {e}");
                    self.publish_offline(Some(e.to_string()));
                }
            }

            // Wait out the backoff — but not blindly: the operator may
            // have changed the settings in the meantime, and the
            // backoff must not hold the new settings back.
            let delay = backoff.next();
            log::info!("dashboard: reconnecting in {delay:?}");
            match self.wait_for_a_change(&config, delay, &shutdown).await {
                Wait::Changed => continue,
                Wait::Stopped => break,
                Wait::Unchanged => {}
            }
        }

        reporter.abort();
        Ok(())
    }

    /// Wait out `delay`, but not blindly: the settings are re-read
    /// and the wait ends at once when they changed.
    ///
    /// Two things end the wait early:
    ///
    /// * the **signal** the admin UI raises after it writes the
    ///   settings — the fast path for the common case, where the
    ///   admin UI and the channel share a process;
    /// * the **poll** every [`OFFLINE_POLL_INTERVAL`] — the fallback
    ///   for the case where they do not (a handover), and the bound
    ///   the operator can rely on.
    ///
    /// A signal that arrives when nothing changed is harmless: the
    /// settings decide, not the signal. The wait then goes on, and
    /// the backoff stays a backoff — a signal must not turn it into a
    /// hot loop.
    async fn wait_for_a_change(
        &self,
        current: &ChannelConfig,
        delay: Duration,
        shutdown: &CancellationToken,
    ) -> Wait {
        let deadline = tokio::time::Instant::now() + delay;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Wait::Unchanged;
            }
            // The poll never waits longer than the poll interval:
            // the settings are read at least that often.
            let step = (deadline - now).min(OFFLINE_POLL_INTERVAL);
            tokio::select! {
                _ = shutdown.cancelled() => return Wait::Stopped,
                _ = self.app.dashboard_signal.notified() => {
                    if self.app.take_dashboard_reconnect() || self.config_changed(current).await {
                        return Wait::Changed;
                    }
                }
                _ = tokio::time::sleep(step) => {
                    if self.config_changed(current).await {
                        return Wait::Changed;
                    }
                }
            }
        }
    }

    /// Sleep for `delay`, but wake at once when the admin UI raises the
    /// dashboard signal.
    ///
    /// The idle path has no settings to compare — the channel has
    /// nothing to dial with — but the operator may be configuring it
    /// right now, and the wait must not keep them waiting for the
    /// next poll.
    ///
    /// The signal carries one permit: a wake that changes nothing ends
    /// one wait and no more, so this cannot become a hot loop.
    ///
    /// A reconnect request that is still standing is **dropped** here:
    /// the channel has nothing to dial with, so there is nothing to
    /// reconnect — and a request that outlives its moment would tear
    /// down a subscription the operator never asked to lose.
    async fn sleep_until_signal(&self, delay: Duration, shutdown: &CancellationToken) -> bool {
        tokio::select! {
            _ = shutdown.cancelled() => false,
            _ = self.app.dashboard_signal.notified() => {
                let _ = self.app.take_dashboard_reconnect();
                true
            }
            _ = tokio::time::sleep(delay) => true,
        }
    }

    /// Read the connection settings out of the database.
    ///
    /// The node key is **generated here** as a **fallback**: the row
    /// has an access token but no key yet, so the node makes one and
    /// writes it back. The settings page is the primary source of the
    /// key (issue #368) — this path is the one that catches a row
    /// written by hand, outside the admin UI.
    ///
    /// Generating it at this point — and not at the first boot — is
    /// what keeps a freshly installed gateway from dialling the
    /// built-in default dashboard address before an operator has
    /// configured anything (issue #366).
    ///
    /// The key is written **once**: the second read of the same
    /// settings returns the very same key, so `config_changed` does
    /// not mistake the generation for an operator's edit and
    /// reconnect for nothing.
    ///
    /// `Ok(None)` means "there is no row" — the gateway has not been
    /// set up. A read that **fails** is an error, not a missing row:
    /// the two are told apart, because a database that is briefly
    /// unhappy must not look like an operator's edit.
    async fn read_config(&self) -> anyhow::Result<Option<ChannelConfig>> {
        // The read runs on the blocking pool (issue #254).
        let row = self
            .app
            .with_db_res(pangolin_core::db::get_api_config)
            .await
            .map_err(|e| anyhow::anyhow!("the dashboard settings could not be read: {e}"))?;
        let Some(row) = row else {
            return Ok(None);
        };
        // The effective address is read before the row is moved.
        let dash_api = row.effective_dash_api().to_string();
        let node_key = row.node_key.trim().to_string();
        let access_token = row.access_token.trim().to_string();
        let is_cluster = row.is_cluster;

        let node_key = if node_key.is_empty() && !access_token.is_empty() && is_cluster {
            // The channel needs a key and there is none: make one and
            // persist it. The write runs on the blocking pool too —
            // it is synchronous SQLite work.
            //
            // The write is **conditional**: it only fills an empty
            // column. An operator who pasted a node key of their own
            // in the meantime keeps it — the gateway does not get to
            // decide the node's identity over the operator's.
            let persisted = self
                .app
                .with_db_res(pangolin_core::db::ensure_node_key)
                .await
                .map_err(|e| anyhow::anyhow!("the node key could not be stored: {e}"))?;
            match persisted {
                Some(key) => key,
                None => {
                    // The row is gone — the gateway has not been set
                    // up after all.
                    return Ok(None);
                }
            }
        } else {
            node_key
        };

        Ok(Some(ChannelConfig {
            node_key,
            access_token,
            dash_api,
            is_cluster,
        }))
    }

    /// Open the subscription and serve the commands that arrive on it.
    async fn connect_and_serve(
        &self,
        config: &ChannelConfig,
        shutdown: &CancellationToken,
    ) -> anyhow::Result<Disconnect> {
        // The address must be one the channel may use: the settings
        // page refuses an address the protocol cannot dial — this is
        // the second line of defence.
        check_dash_api(&config.dash_api)?;
        let connect = endpoint(&config.dash_api, CONNECT_PATH)?;
        let client = NodeClient::new(config.node_key.clone())?;
        let request = client.get(&connect.target);

        let mut builder = self
            .http
            .get(connect.url.clone())
            .header(ACCEPT, "text/event-stream");
        for (name, value) in request.headers.iter() {
            builder = builder.header(name, value);
        }
        // The enrolment token: only the connect request carries it,
        // and only when it is configured (issue #366). The dashboard
        // registers the node key it finds in the `Authorization`
        // header; an already-enrolled node does not need it.
        //
        // The token travels in a header, so it has to be a value a
        // header can carry. The settings page refuses one that is not,
        // but the database can be edited by hand — and a token that
        // cannot go into a header would otherwise fail at the send
        // with an opaque "builder error" that names neither
        // credential.
        if !config.access_token.is_empty() {
            if !pangolin_core::credential::is_valid_token(&config.access_token) {
                anyhow::bail!(
                    "the access token cannot travel in a request header — it must be visible \
                     ASCII without spaces"
                );
            }
            builder = builder.header(HEADER_ACCESS_TOKEN, &config.access_token);
        }
        // The hostname is readable information: the dashboard shows
        // it next to the node, and no check depends on it.
        builder = builder.header(HEADER_NODE_HOSTNAME, pangolin_core::node_id());

        // The channel is dialing: the operator has to see that the
        // settings were picked up, not a channel that is silently
        // down (issue #368).
        self.publish_connecting();

        // The exchange is bounded on the **headers** (issue #368): a
        // dashboard that accepts the connection and then says nothing
        // must not park the channel for ever. The bound is not on the
        // whole exchange — the answer is an event stream that stays
        // open for as long as the subscription lives.
        //
        // The settings may change while the request is on its way: the
        // operator's save must not wait out the bound. The dial is
        // abandoned and the channel reconnects with the new settings.
        let response = tokio::select! {
            _ = self.app.dashboard_signal.notified() => {
                // The request is abandoned — the channel dials again
                // with the settings the operator just saved.
                let _ = self.app.take_dashboard_reconnect();
                return Ok(Disconnect::Reconfigured);
            }
            result = tokio::time::timeout(CONNECT_HEADER_TIMEOUT, builder.send()) => match result {
                Ok(Ok(response)) => response,
                Ok(Err(e)) => {
                    anyhow::bail!("the connect request to {} failed: {e}", connect.url);
                }
                Err(_) => {
                    anyhow::bail!(
                        "the dashboard accepted the connection to {} but did not answer with headers \
                         within {}s",
                        connect.url,
                        CONNECT_HEADER_TIMEOUT.as_secs()
                    );
                }
            },
        };

        let status = response.status();
        if !status.is_success() {
            let code = read_refusal(response, shutdown).await;
            anyhow::bail!("{}", refusal_message(code.as_deref(), status));
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.starts_with("text/event-stream") {
            anyhow::bail!(
                "the connect request answered with {content_type:?}, not an event stream"
            );
        }

        // The handshake: the dashboard has to prove that it holds the
        // dashboard's private key, and it has to echo the nonce the
        // node just sent.
        self.verify_handshake(
            response.headers(),
            &connect.target,
            &config.node_key,
            &request,
        )?;

        log::info!("dashboard: subscribed to {}", connect.url);
        self.publish_online();

        let mut stream = response.bytes_stream();
        let mut parser = SseParser::new();
        let mut ticker = tokio::time::interval(CONFIG_POLL_INTERVAL);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    return Ok(Disconnect::Ended);
                }
                _ = self.app.dashboard_signal.notified() => {
                    // The operator saved the settings: the channel
                    // picks them up at once instead of waiting out the
                    // poll (issue #368).
                    if self.app.take_dashboard_reconnect() || self.config_changed(config).await {
                        return Ok(Disconnect::Reconfigured);
                    }
                }
                _ = ticker.tick() => {
                    // The operator may have rotated the access token,
                    // replaced the node key or moved the dash API:
                    // reconnect with the new settings.
                    if self.config_changed(config).await {
                        return Ok(Disconnect::Reconfigured);
                    }
                }
                chunk = stream.next() => {
                    let Some(chunk) = chunk else {
                        // The stream ended. A last frame that was not
                        // terminated by a blank line still counts.
                        for frame in parser.finish() {
                            self.handle_frame(frame).await;
                        }
                        return Ok(Disconnect::Ended);
                    };
                    let chunk = chunk.map_err(|e| {
                        anyhow::anyhow!("the event stream failed: {e}")
                    })?;
                    log::debug!(
                        "dashboard: a chunk arrived: {:?}",
                        String::from_utf8_lossy(&chunk)
                    );
                    for frame in parser.push(&chunk) {
                        self.handle_frame(frame).await;
                    }
                }
            }
        }
    }

    /// Verify the dashboard's signature on the answer to the connect
    /// request.
    ///
    /// Three checks, all of them fatal: the **nonce** has to be the
    /// one the node just sent, the **timestamp** has to be inside the
    /// accepted window, and the **signature** has to verify against
    /// the key compiled into the binary.
    fn verify_handshake(
        &self,
        headers: &HeaderMap,
        target: &str,
        node_key: &str,
        sent: &NodeRequest,
    ) -> anyhow::Result<()> {
        let ts = headers
            .get(HEADER_DASHBOARD_TS)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow::anyhow!("the answer carries no {HEADER_DASHBOARD_TS} header"))?
            .trim()
            .parse::<i64>()
            .map_err(|_| anyhow::anyhow!("the {HEADER_DASHBOARD_TS} header is not a timestamp"))?;
        let nonce = headers
            .get(HEADER_DASHBOARD_NONCE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                anyhow::anyhow!("the answer carries no {HEADER_DASHBOARD_NONCE} header")
            })?
            .trim()
            .to_string();
        if !is_valid_nonce(&nonce) {
            anyhow::bail!("the answer echoes a malformed nonce");
        }
        let signature = headers
            .get(HEADER_DASHBOARD_SIG)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow::anyhow!("the answer carries no {HEADER_DASHBOARD_SIG} header"))?
            .trim()
            .to_string();
        // The dashboard's signature is base64url. The padding is
        // optional, so it is trimmed before the decode.
        let signature = URL_SAFE_NO_PAD
            .decode(signature.trim_end_matches('=').as_bytes())
            .map_err(|_| anyhow::anyhow!("the {HEADER_DASHBOARD_SIG} header is not base64url"))?;

        // The echoed nonce has to be the one the node just sent.
        let sent_nonce = sent
            .headers
            .get(api::protocol::signature::HEADER_NODE_NONCE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if nonce != sent_nonce {
            anyhow::bail!("the answer echoes a different nonce");
        }

        let now = api::protocol::now_secs();
        if !is_in_window(now, ts) {
            anyhow::bail!("the answer's timestamp is outside the accepted window");
        }
        let canonical = canonical_string(&CanonicalRequest {
            method: "GET",
            path: target,
            ts,
            nonce: &nonce,
            bearer: node_key,
            body: b"",
        });
        if !self.key.verify(canonical.as_bytes(), &signature) {
            anyhow::bail!("the answer's signature does not verify");
        }
        Ok(())
    }

    /// Whether the operator changed the connection settings.
    ///
    /// A read that **fails** is not a change: the settings may well be
    /// the same, and a database that is briefly unhappy must not tear
    /// down a healthy subscription.
    async fn config_changed(&self, current: &ChannelConfig) -> bool {
        match self.read_config().await {
            Ok(Some(config)) => config != *current,
            // The row is gone: the operator removed the configuration.
            Ok(None) => true,
            Err(e) => {
                log::warn!("dashboard: the settings could not be read: {e}");
                false
            }
        }
    }

    /// Execute one command frame.
    async fn handle_frame(&self, frame: SseFrame) {
        // Only a command frame is executed: the dashboard's own
        // control traffic (a keep-alive, a future control frame) must
        // not be run as an API request.
        match frame.event.as_deref() {
            None | Some("command") => {}
            Some(other) => {
                log::debug!("dashboard: a {other} frame arrived — not a command, skipped");
                return;
            }
        }
        if frame.data.trim().is_empty() {
            return;
        }
        log::debug!("dashboard: a command frame arrived: {}", frame.data);
        let command: Command = match serde_json::from_str(&frame.data) {
            Ok(command) => command,
            Err(e) => {
                log::warn!("dashboard: a command frame could not be parsed: {e}");
                return;
            }
        };
        if command.id.trim().is_empty() {
            log::warn!("dashboard: a command frame carries no id — skipped");
            return;
        }
        let result = self.execute(&command).await;
        self.enqueue(result).await;
    }

    /// Execute a command and build its result.
    async fn execute(&self, command: &Command) -> CommandResult {
        let body = match &command.body {
            Some(value) => serde_json::to_vec(value).unwrap_or_default(),
            None => Vec::new(),
        };
        let request = ApiRequest::new(&command.method, &command.path, body);
        let response = api::server::route(&self.state, request).await;
        let mut headers = std::collections::BTreeMap::new();
        headers.insert(
            "content-type".to_string(),
            response.content_type.to_string(),
        );
        let result = CommandResult {
            id: command.id.clone(),
            status: response.status,
            headers,
            body: BASE64.encode(&response.body),
        };
        if self.fits_in_a_report(&result) {
            return result;
        }
        log::error!(
            "dashboard: the answer to {} does not fit in a report — the command is answered with an error",
            command.id
        );
        let error = api::protocol::error::error_body(&api::protocol::error::ApiError::new(
            413,
            "result_too_large",
            format!("the answer is larger than the {MAX_REPORT_BYTES} bytes a report may carry"),
        ));
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("content-type".to_string(), "application/json".to_string());
        CommandResult {
            id: command.id.clone(),
            status: 413,
            headers,
            body: BASE64.encode(&error),
        }
    }

    /// Whether a result fits in a report.
    fn fits_in_a_report(&self, result: &CommandResult) -> bool {
        serde_json::to_vec(result)
            .map(|body| body.len() <= MAX_REPORT_BYTES)
            .unwrap_or(false)
    }

    /// Queue a result for reporting.
    ///
    /// The queue is **bounded**: the oldest result is dropped when it
    /// is full. A dashboard that never takes the reports must not be
    /// able to make the node eat its memory.
    async fn enqueue(&self, result: CommandResult) {
        let mut pending = self.pending.lock().await;
        while pending.len() >= MAX_PENDING_RESULTS {
            let dropped = pending.pop_front();
            if let Some(dropped) = dropped {
                log::error!(
                    "dashboard: the result of {} is dropped — {} results are already waiting",
                    dropped.id,
                    MAX_PENDING_RESULTS
                );
            }
        }
        pending.push_back(result);
        drop(pending);
        self.notify.notify_one();
    }

    /// Publish the state of the channel.
    fn publish(&self, status: DashboardStatus) {
        self.app.set_dashboard_status(DashboardStatus {
            key_fingerprint: self.key.fingerprint(),
            ..status
        });
    }

    /// The channel is up.
    fn publish_online(&self) {
        self.publish(DashboardStatus::online_at(&chrono::Utc::now().to_rfc3339()));
    }

    /// The channel is dialing.
    ///
    /// The last handshake and the last error are kept: the operator
    /// wants to know when the channel was last up — and why it is
    /// trying again.
    fn publish_connecting(&self) {
        let previous = self.app.dashboard_status();
        self.publish(DashboardStatus::connecting(
            previous.last_handshake_at,
            previous.last_error,
        ));
    }

    /// The channel is down; `error` says why.
    fn publish_offline(&self, error: Option<String>) {
        let previous = self.app.dashboard_status();
        let status = match error {
            Some(error) => DashboardStatus::failed(error, previous.last_handshake_at),
            None => DashboardStatus::offline(),
        };
        self.publish(status);
    }

    /// A handle that shares the client's state.
    ///
    /// The reporting task needs the client's queues and its HTTP
    /// client; cloning the whole client would clone the key and the
    /// state as well.
    fn clone_handle(&self) -> DashboardHandle {
        DashboardHandle {
            app: self.app.clone(),
            http: self.http.clone(),
            pending: self.pending.clone(),
            notify: self.notify.clone(),
        }
    }
}

/// The part of the client the reporting task needs.
struct DashboardHandle {
    app: Arc<App>,
    http: reqwest::Client,
    pending: Arc<Mutex<VecDeque<CommandResult>>>,
    notify: Arc<Notify>,
}

impl DashboardHandle {
    /// The reporting task: post the queued results, one at a time.
    async fn report_loop(&self, shutdown: CancellationToken) {
        let mut backoff = Backoff::default();
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            let next = { self.pending.lock().await.pop_front() };
            let Some(result) = next else {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = self.notify.notified() => {}
                }
                continue;
            };
            match self.report(&result).await {
                Ok(()) => backoff.reset(),
                Err(ReportFailure::Permanent(e)) => {
                    // The result will never fit — retrying it would
                    // hold the queue for ever.
                    log::error!("dashboard: the result of {} is dropped: {e}", result.id);
                }
                Err(ReportFailure::Transient(e)) => {
                    log::warn!(
                        "dashboard: the result of {} could not be reported: {e}",
                        result.id
                    );
                    self.pending.lock().await.push_front(result);
                    let delay = backoff.next();
                    if !sleep_until(&shutdown, delay).await {
                        break;
                    }
                }
            }
        }
    }

    /// Post one result to the dashboard.
    async fn report(&self, result: &CommandResult) -> Result<(), ReportFailure> {
        let row = self
            .app
            .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
            .await;
        let Some(row) = row else {
            return Err(ReportFailure::Transient(anyhow::anyhow!(
                "the dashboard is not configured"
            )));
        };
        if row.node_key.trim().is_empty() {
            // The result cannot go out without a node key: it stays
            // in the queue until the channel has one.
            return Err(ReportFailure::Transient(anyhow::anyhow!(
                "there is no node key to authenticate with"
            )));
        }
        let target = endpoint(row.effective_dash_api(), RESULT_PATH).map_err(|e| {
            ReportFailure::Permanent(anyhow::anyhow!("the dash API is not usable: {e}"))
        })?;
        let body = serde_json::to_vec(result).map_err(|e| {
            ReportFailure::Permanent(anyhow::anyhow!("the result is not JSON: {e}"))
        })?;
        // The dashboard refuses a report bigger than the limit, and
        // this one will never fit: it is dropped, not retried.
        if body.len() > MAX_REPORT_BYTES {
            return Err(ReportFailure::Permanent(anyhow::anyhow!(
                "the result is {} bytes — the dashboard refuses a report bigger than {MAX_REPORT_BYTES} bytes",
                body.len()
            )));
        }
        let client = NodeClient::new(row.node_key.clone()).map_err(|e| {
            ReportFailure::Transient(anyhow::anyhow!("the node key is not usable: {e}"))
        })?;
        let request = client.post(&target.target, &body);

        // The result carries the three credentials and nothing else:
        // the access token belongs to the connect request, and the
        // hostname is not a credential at all (issue #366).
        let mut builder = self
            .http
            .post(target.url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        for (name, value) in request.headers.iter() {
            builder = builder.header(name, value);
        }
        let response = builder.send().await.map_err(|e| {
            ReportFailure::Transient(anyhow::anyhow!(
                "the result request to {} failed: {e}",
                target.url
            ))
        })?;
        log::debug!("dashboard: the result was answered: {}", response.status());
        let status = response.status();
        if !status.is_success() {
            // A 4xx other than "try again later" is definitive: the
            // dashboard will not take this result, and retrying it
            // would hold the queue for ever.
            let definitive = status.is_client_error() && status != 408 && status != 429;
            let message = anyhow::anyhow!("the dashboard refused the result: {status}");
            return Err(if definitive {
                ReportFailure::Permanent(message)
            } else {
                ReportFailure::Transient(message)
            });
        }
        Ok(())
    }
}

/// The gateway's service that keeps the channel up.
pub struct DashboardService {
    client: Arc<DashboardClient>,
}

impl DashboardService {
    /// Build the service.
    pub fn new(app: Arc<App>) -> anyhow::Result<Self> {
        let key = api::protocol::signature::dashboard_key();
        // The fingerprint of the key the node trusts is published right
        // away: the API reports it in `GET /api/v1/instance`, and it
        // does not change while the process lives.
        app.set_dashboard_status(DashboardStatus {
            key_fingerprint: key.fingerprint(),
            ..DashboardStatus::default()
        });
        Ok(Self {
            client: Arc::new(DashboardClient::new(app, key)?),
        })
    }
}

#[async_trait::async_trait]
impl Service for DashboardService {
    fn name(&self) -> &'static str {
        "pangolin-dashboard"
    }

    async fn run(&self, ctx: ServiceContext) -> anyhow::Result<()> {
        // The row is created on the first boot: no credentials at all
        // — a gateway that was never configured does not dial the
        // dashboard.
        seed_api_config(&ctx.app).await;
        self.client.run(ctx.shutdown).await
    }
}

/// Seed the `api_config` singleton.
///
/// The row is created on the first boot with empty credentials. The
/// operator fills in the access token (or a node key of their own) on
/// the settings page. The node's id is **not** stored: it is the
/// machine's hostname, read at runtime (issue #364).
async fn seed_api_config(app: &Arc<App>) {
    // The whole seeding runs on the blocking pool: it is synchronous
    // SQLite work, and the sequence belongs to one connection
    // (issue #254).
    app.with_db_or(|db| {
        if let Err(e) = pangolin_core::db::ensure_api_config(db) {
            log::warn!("dashboard: seeding the dashboard configuration failed: {e}");
        }
    })
    .await;
}

/// Sleep for `delay`; `false` when the shutdown was cancelled.
async fn sleep_until(shutdown: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

#[cfg(test)]
mod tests;
