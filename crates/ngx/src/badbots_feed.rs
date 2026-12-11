//! Periodic refresh of the reputation library's published lists
//! (issue #141).
//!
//! The library never refreshes a list on its own — the host has to
//! ask. This service asks, on a fixed tick.
//!
//! The library honours the interval each publisher states: a
//! publisher whose interval has not elapsed is not asked again and is
//! reported with the time that is left. The tick may therefore be far
//! more frequent than the shortest publisher interval without
//! spending anything — and since badbots 0.1.4 the floor of every
//! list publisher is 24 hours, so a five-minute tick costs one cheap
//! "is anything due?" answer per tick and nothing more.
//!
//! The operator-facing refresh-interval setting is gone (issue #151):
//! it decided only how often the gateway *asked*, which the library
//! now answers on its own terms. The tick stays at the value the
//! setting used to default to.
//!
//! The service reads the current library instance on every tick, so a
//! rebuild — the operator changed a provider key in the dashboard —
//! is picked up without a restart.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use log::{debug, info, warn};
use pangolin_core::App;

use crate::runtime::{Service, ServiceContext};

/// The tick the service polls on.
///
/// It asks the library whether a publisher is due; it does not decide
/// when a list is downloaded — the publisher's own refresh floor does.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(300);

/// The service that keeps the reputation library's lists fresh.
pub struct BadbotsFeedService {
    /// The tick the service polls on.
    interval: Duration,
}

impl BadbotsFeedService {
    /// Build the service.
    ///
    /// The tick is the service's own: the operator-facing refresh
    /// setting is gone (issue #151), so there is nothing to pass in.
    pub fn new() -> Self {
        Self {
            interval: DEFAULT_INTERVAL,
        }
    }

    /// Refresh every list once.
    ///
    /// Returns `true` when every publisher that was asked answered.
    pub async fn refresh_once(&self, app: &Arc<App>) -> bool {
        let library = { app.badbots.read().clone() };
        let Some(library) = library else {
            // The check is off, or the library failed to build. There
            // is nothing to refresh.
            return true;
        };
        let report = library.refresh_feeds().await;
        let mut all_ok = true;
        for result in &report.results {
            match &result.result {
                Ok(snapshot) => {
                    info!(
                        "badbots: {} — {} entries loaded",
                        result.provider,
                        snapshot.entries.len()
                    );
                }
                Err(e) => {
                    // A publisher that is unreachable is not asked
                    // again before its interval elapses, so a failure
                    // is logged once per interval and never escalates.
                    all_ok = false;
                    warn!("badbots: {} — refresh failed: {e}", result.provider);
                }
            }
        }
        if report.results.is_empty() {
            debug!("badbots: no publisher was due for a refresh");
        }
        all_ok
    }
}

/// The service has nothing to configure — the tick is its own.
impl Default for BadbotsFeedService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Service for BadbotsFeedService {
    fn name(&self) -> &'static str {
        "badbots-feed"
    }

    async fn run(&self, ctx: ServiceContext) -> anyhow::Result<()> {
        loop {
            self.refresh_once(&ctx.app).await;

            tokio::select! {
                _ = ctx.shutdown.cancelled() => {
                    info!("badbots: shutting down");
                    break;
                }
                _ = tokio::time::sleep(self.interval) => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
