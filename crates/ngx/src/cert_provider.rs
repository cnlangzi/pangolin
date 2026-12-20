//! The certificate providers — the node's two runtime modes (issue
//! #371).
//!
//! Both modes share one ACME engine; they differ in **who decides
//! whether a certificate is issued**:
//!
//! * [`LocalCertProvider`] — the standalone node. It decides itself
//!   and issues from its own DNS credentials. It never talks to a
//!   dashboard.
//! * [`DashboardCertProvider`] — the cluster node. It asks the
//!   dashboard for a **permit** before every issuance, publishes the
//!   result to the dashboard's central store, and installs the
//!   certificates the dashboard hands down.
//!
//! The **trigger** is the node's own renewal loop in both modes: the
//! node knows its renewal window and the dashboard must not guess it.
//!
//! The installation logic is shared: the material is validated, the
//! blob is written atomically, the row is upserted with
//! `source = 'central'`, the parsed-certificate cache is invalidated
//! and the link cache is relinked — in that order, so a handshake
//! never sees a half-installed certificate.

use std::sync::Arc;

use openssl::pkey::{Id, PKey};
use openssl::x509::X509;
use pangolin_core::cert_provider::{CertError, CertInstall, CertProvider, CertView, EnsureOutcome};
use pangolin_core::{App, CertStatus};

use crate::acme::AcmeState;
use crate::dashboard_cert::DashboardCert;

/// The blob file name of a certificate, by its key type.
///
/// The ECDSA blob is the plain name and the RSA blob carries the
/// `+rsa` suffix — the convention the TLS layer already follows when
/// it looks a certificate up on disk.
fn blob_filename(domain: &str, key_type: Id) -> String {
    match key_type {
        Id::RSA => format!("{domain}+rsa"),
        _ => domain.to_string(),
    }
}

/// The SAN names of a leaf certificate.
///
/// Only the DNS names count: an IP or an e-mail SAN does not map onto
/// a domain of this gateway.
fn sans_of(leaf: &X509) -> Vec<String> {
    leaf.subject_alt_names()
        .iter()
        .flatten()
        .filter_map(|name| name.dnsname().map(|dns| dns.to_string()))
        .collect()
}

/// The Unix timestamp of an ASN.1 time.
fn asn1_unix(time: &openssl::asn1::Asn1TimeRef) -> Option<i64> {
    let epoch = openssl::asn1::Asn1Time::from_unix(0).ok()?;
    let diff = epoch.diff(time).ok()?;
    Some(diff.days as i64 * 86_400 + diff.secs as i64)
}

/// Validate the material a dashboard handed down.
///
/// Four things have to hold, and each of them is a reason to refuse
/// the material rather than to store it:
///
/// 1. the blob parses — a private key and at least one certificate;
/// 2. the private key belongs to the leaf certificate;
/// 3. the leaf's SANs cover the name the certificate is filed under;
/// 4. the certificate has not expired.
fn validate_blob(
    blob: &str,
    domain: &str,
) -> Result<(PKey<openssl::pkey::Private>, X509, Vec<String>), CertError> {
    let (key_pem, cert_pems) = crate::tls::split_blob(blob)
        .map_err(|e| CertError::Invalid(format!("the certificate does not parse: {e}")))?;
    let key = PKey::private_key_from_pem(key_pem.as_bytes())
        .map_err(|e| CertError::Invalid(format!("the private key does not parse: {e}")))?;
    let leaf_pem = cert_pems
        .first()
        .ok_or_else(|| CertError::Invalid("the blob carries no certificate".to_string()))?;
    let leaf = X509::from_pem(leaf_pem.as_bytes())
        .map_err(|e| CertError::Invalid(format!("the leaf certificate does not parse: {e}")))?;

    // The key has to belong to the leaf: a blob that pairs a key with
    // somebody else's certificate cannot serve.
    let leaf_key = leaf
        .public_key()
        .map_err(|e| CertError::Invalid(format!("the leaf's public key does not parse: {e}")))?;
    if !key.public_eq(&leaf_key) {
        return Err(CertError::Invalid(
            "the private key does not belong to the leaf certificate".to_string(),
        ));
    }

    let sans = sans_of(&leaf);
    if !pangolin_core::cert_provider::covers(&sans, domain) {
        return Err(CertError::Invalid(format!(
            "the certificate does not cover '{domain}' — it covers {sans:?}"
        )));
    }

    let not_after = asn1_unix(leaf.not_after()).ok_or_else(|| {
        CertError::Invalid("the leaf certificate carries an invalid expiry".to_string())
    })?;
    let now = chrono::Utc::now().timestamp();
    if not_after <= now {
        return Err(CertError::Invalid(format!(
            "the certificate expired at {}",
            chrono::DateTime::from_timestamp(not_after, 0)
                .map(|t| t.to_rfc3339())
                .unwrap_or_else(|| not_after.to_string())
        )));
    }

    Ok((key, leaf, sans))
}

/// Install a certificate blob the dashboard handed down.
///
/// The installation **overwrites** the certificate the node holds: one
/// fleet, one certificate. A material that fails the validation
/// changes nothing at all — no blob, no row, no cache invalidation.
pub async fn install_blob(
    app: &Arc<App>,
    parsed_certs: &Arc<crate::cert_cache::ParsedCertCache>,
    domain: &str,
    blob: &str,
) -> Result<CertView, CertError> {
    let (key, leaf, sans) = validate_blob(blob, domain)?;

    let cert_dir = app.cert_manager.cert_dir.clone();
    // The directory exists in production (the process creates it at
    // startup) — but a node whose directory was removed by hand must
    // not fail the installation for that.
    if let Err(e) = tokio::fs::create_dir_all(&cert_dir).await {
        return Err(CertError::Storage(format!(
            "the certificate directory could not be created: {e}"
        )));
    }
    let filename = blob_filename(domain, key.id());
    let path = cert_dir.join(&filename);
    // The other spelling of the same certificate is removed: a
    // certificate's primary domain has exactly one blob.
    let other = cert_dir.join(blob_filename(
        domain,
        if key.id() == Id::RSA { Id::EC } else { Id::RSA },
    ));

    // The write is atomic: the blob is written under a temporary name
    // in the same directory and renamed over the target, so a
    // handshake never reads a half-written file.
    let tmp = cert_dir.join(format!(".{filename}.tmp"));
    tokio::fs::write(&tmp, blob.as_bytes())
        .await
        .map_err(|e| CertError::Storage(format!("the blob could not be written: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&tmp, perms)
            .map_err(|e| CertError::Storage(format!("the blob's mode could not be set: {e}")))?;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|e| CertError::Storage(format!("the blob could not be installed: {e}")))?;
    if other != path {
        let _ = tokio::fs::remove_file(&other).await;
    }

    let not_before = asn1_unix(leaf.not_before()).ok_or_else(|| {
        CertError::Invalid("the leaf certificate carries an invalid issuance date".to_string())
    })?;
    let not_before = chrono::DateTime::from_timestamp(not_before, 0).ok_or_else(|| {
        CertError::Invalid("the leaf certificate carries an invalid issuance date".to_string())
    })?;
    let not_after = asn1_unix(leaf.not_after()).ok_or_else(|| {
        CertError::Invalid("the leaf certificate carries an invalid expiry".to_string())
    })?;
    let not_after = chrono::DateTime::from_timestamp(not_after, 0).ok_or_else(|| {
        CertError::Invalid("the leaf certificate carries an invalid expiry".to_string())
    })?;

    let row = pangolin_core::Cert {
        domain: domain.to_string(),
        cert_file: path.to_string_lossy().into_owned(),
        key_file: path.to_string_lossy().into_owned(),
        expires_at: Some(not_after),
        created_at: not_before,
        sans: sans.clone(),
        // The blob came from the dashboard's central store.
        source: "central".to_string(),
        acme_dns_provider: None,
        acme_account_id: None,
        issued_at: not_before.timestamp(),
        status: CertStatus::Issued,
        started_at: None,
        last_error: None,
        next_retry_at: None,
        error_class: None,
        attempt_count: 0,
        order_url: None,
    };

    {
        // The write and the relink belong to one connection: the row
        // has to be there before the links are derived from it.
        let cert_links = app.cert_links.clone();
        let row_for_db = row.clone();
        let domain_for_relink = domain.to_string();
        app.with_db_res(move |conn| {
            pangolin_core::db::upsert_cert(conn, &row_for_db)?;
            if let Err(e) = cert_links.relink_for_cert(conn, &domain_for_relink) {
                log::warn!("cert_links: relink for {domain_for_relink} failed: {e}");
            }
            Ok(())
        })
        .await
        .map_err(|e| {
            CertError::Storage(format!("the certificate row could not be written: {e}"))
        })?;
    }

    // The cached parse of the old blob is worthless from now on: the
    // next handshake parses the new one.
    parsed_certs.invalidate(domain);
    parsed_certs.invalidate_blob(&filename);

    Ok(CertView::of(&row, Some(blob.as_bytes())))
}

/// Withdraw a certificate.
///
/// Idempotent: withdrawing a certificate the node does not hold is not
/// an error.
pub async fn remove_blob(
    app: &Arc<App>,
    parsed_certs: &Arc<crate::cert_cache::ParsedCertCache>,
    domain: &str,
) -> anyhow::Result<()> {
    let cert_dir = app.cert_manager.cert_dir.clone();
    {
        let cert_links = app.cert_links.clone();
        let domain = domain.to_string();
        app.with_db_res(move |conn| {
            let _ = pangolin_core::db::delete_cert(conn, &domain);
            if let Err(e) = cert_links.relink_for_cert(conn, &domain) {
                log::warn!("cert_links: relink for {domain} failed: {e}");
            }
            Ok(())
        })
        .await?;
    }
    for name in [domain.to_string(), format!("{domain}+rsa")] {
        let _ = tokio::fs::remove_file(cert_dir.join(&name)).await;
    }
    parsed_certs.invalidate(domain);
    parsed_certs.invalidate_blob(domain);
    parsed_certs.invalidate_blob(&format!("{domain}+rsa"));
    Ok(())
}

/// The certificate the node holds for `domain`, if any.
async fn stored_cert(app: &Arc<App>, domain: &str) -> Option<pangolin_core::Cert> {
    let domain = domain.to_string();
    app.with_db_or(move |conn| pangolin_core::db::get_cert(conn, &domain).unwrap_or(None))
        .await
}

/// The outcome of an issuance attempt, read off the certificate row.
///
/// The row is what the renewal loop and the dashboard both look at, so
/// the outcome is derived from it rather than from a second source of
/// truth.
fn outcome_of(
    before: Option<&pangolin_core::Cert>,
    after: Option<&pangolin_core::Cert>,
) -> EnsureOutcome {
    let Some(after) = after else {
        return EnsureOutcome::Skipped("the certificate row is gone".to_string());
    };
    if after.status != CertStatus::Issued {
        let reason = after
            .last_error
            .clone()
            .unwrap_or_else(|| format!("the certificate is {}", after.status.as_str()));
        return EnsureOutcome::Skipped(reason);
    }
    // A fresh issuance moves the row's issuance time; an attempt that
    // found a valid certificate leaves it alone.
    let fresh = match before {
        None => true,
        Some(before) => {
            before.issued_at != after.issued_at || before.expires_at != after.expires_at
        }
    };
    if fresh {
        EnsureOutcome::Issued
    } else {
        EnsureOutcome::Ready
    }
}

/// The standalone node's certificate provider.
pub struct LocalCertProvider {
    app: Arc<App>,
    acme: Arc<AcmeState>,
}

impl LocalCertProvider {
    /// Build the provider.
    pub fn new(app: Arc<App>, acme: Arc<AcmeState>) -> Self {
        Self { app, acme }
    }
}
#[async_trait::async_trait]
impl CertProvider for LocalCertProvider {
    async fn ensure_cert(&self, domain: &str) -> anyhow::Result<EnsureOutcome> {
        let before = stored_cert(&self.app, domain).await;
        self.acme.ensure_domain(&self.app, domain).await?;
        let after = stored_cert(&self.app, domain).await;
        Ok(outcome_of(before.as_ref(), after.as_ref()))
    }

    async fn challenge_response(&self, token: &str) -> Option<String> {
        // The standalone node answers from its own file — it never
        // asks anybody.
        match crate::acme::read_http01_challenge(&self.app.cert_manager.cert_dir, token).await {
            Ok(answer) => answer,
            Err(e) => {
                // A read error is not a "not found": the operator has
                // to see it, so it goes into the log.
                log::error!("cert: the challenge {token} could not be read: {e}");
                None
            }
        }
    }

    async fn install_cert(&self, req: &CertInstall) -> Result<CertView, CertError> {
        install_blob(&self.app, &self.acme.parsed_certs(), &req.domain, &req.blob).await
    }

    async fn remove_cert(&self, domain: &str) -> anyhow::Result<()> {
        remove_blob(&self.app, &self.acme.parsed_certs(), domain).await
    }
}

/// The cluster node's certificate provider.
pub struct DashboardCertProvider {
    app: Arc<App>,
    acme: Arc<AcmeState>,
    dash: Arc<DashboardCert>,
}

impl DashboardCertProvider {
    /// Build the provider.
    pub fn new(app: Arc<App>, acme: Arc<AcmeState>, dash: Arc<DashboardCert>) -> Self {
        Self { app, acme, dash }
    }

    /// The identifier a permit is asked for.
    ///
    /// The identifier is the **certificate's primary domain** — the
    /// certificate that covers the name, not the name itself. Two
    /// nodes that serve the same name therefore ask for the same
    /// identifier, and the dashboard hands out one permit.
    ///
    /// A node that does not hold the certificate's own domain row
    /// cannot sign it: the permit request is refused with
    /// `not_issuer`, and the node that does hold the row renews it.
    async fn identifier_for(&self, domain: &str) -> anyhow::Result<String> {
        // The read runs on the blocking pool (issue #254). A lookup
        // that fails is treated as "no certificate covers this name" —
        // the identifier then is the name itself.
        let covering: Option<String> = self
            .app
            .with_db_or({
                let domain = domain.to_string();
                move |conn| {
                    pangolin_core::cert_link::find_best_cert_for(conn, &domain).unwrap_or(None)
                }
            })
            .await;
        Ok(covering.unwrap_or_else(|| domain.to_string()))
    }
}

#[async_trait::async_trait]
impl CertProvider for DashboardCertProvider {
    async fn ensure_cert(&self, domain: &str) -> anyhow::Result<EnsureOutcome> {
        // 1 — the permit. The node does not decide whether it may
        //     issue: the dashboard does (issue #371, R5).
        let identifier = self.identifier_for(domain).await?;
        let permit = self.dash.request_permit(&identifier).await?;
        if !permit.granted {
            let reason = permit.refusal();
            log::info!("cert: no permit for {identifier} — {reason}");
            app_event(
                &self.app,
                &format!("cert: no permit for {identifier} — {reason}"),
            );
            return Ok(EnsureOutcome::Skipped(reason));
        }

        // 2 — the local ACME run. The trigger is the node's own loop;
        //     the permit is the only thing the dashboard decides.
        let before = stored_cert(&self.app, &identifier).await;
        self.acme.ensure_domain(&self.app, &identifier).await?;
        let after = stored_cert(&self.app, &identifier).await;

        // 3 — publish the result. The dashboard stores it and hands it
        //     to the peers of the fleet.
        if let Some(cert) = after.as_ref()
            && let Ok(blob) = tokio::fs::read_to_string(&cert.cert_file).await
            && let Err(e) = self.dash.publish_cert(&identifier, &blob).await
        {
            // The certificate is on disk and in the row — the dashboard
            // will pick it up with the next "poll → compare → reinstall"
            // round.
            log::warn!("cert: the certificate for {identifier} could not be published: {e}");
        }

        Ok(outcome_of(before.as_ref(), after.as_ref()))
    }

    async fn challenge_response(&self, token: &str) -> Option<String> {
        // The local file first: it is the issuer node's own copy, it
        // costs nothing, and it has no race (issue #371, R10).
        if let Some(local) =
            crate::acme::read_http01_challenge(&self.app.cert_manager.cert_dir, token)
                .await
                .ok()
                .flatten()
        {
            return Some(local);
        }
        // Not ours: the issuer is a peer, and the dashboard holds the
        // challenge it published.
        match self.dash.pull_challenge(token).await {
            Ok(Some(answer)) => Some(answer),
            Ok(None) => None,
            Err(e) => {
                // The ACME validator retries a challenge it cannot
                // answer, so a failure here costs a round and not the
                // issuance.
                log::warn!("cert: the challenge {token} could not be pulled: {e}");
                None
            }
        }
    }

    async fn install_cert(&self, req: &CertInstall) -> Result<CertView, CertError> {
        install_blob(&self.app, &self.acme.parsed_certs(), &req.domain, &req.blob).await
    }

    async fn remove_cert(&self, domain: &str) -> anyhow::Result<()> {
        remove_blob(&self.app, &self.acme.parsed_certs(), domain).await
    }
}

/// Push a line into the activity feed.
///
/// The feed is what the operator (and the dashboard) reads, so a
/// refusal has to be visible there and not only in the log.
fn app_event(app: &Arc<App>, message: &str) {
    app.add_event(pangolin_core::EventType::Info {
        message: message.to_string(),
    });
}

/// The hook that publishes an http-01 challenge to the dashboard.
///
/// The peers of a cluster node hold no copy of the challenge file, so
/// the issuer publishes it: the ACME validator may reach a peer, and
/// the peer pulls the answer from the dashboard (issue #371, R9).
pub struct ChallengePublisherHandle {
    app: Arc<App>,
    dash: Arc<DashboardCert>,
}

impl ChallengePublisherHandle {
    /// Build the hook.
    pub fn new(app: Arc<App>, dash: Arc<DashboardCert>) -> Self {
        Self { app, dash }
    }
}

#[async_trait::async_trait]
impl crate::acme::ChallengePublisher for ChallengePublisherHandle {
    async fn publish(&self, domain: &str, token: &str, key_authorization: &str) {
        // A standalone node has no dashboard to publish to — the
        // challenge is answered from its own file.
        let is_cluster = self
            .app
            .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
            .await
            .is_some_and(|row| row.is_cluster);
        if !is_cluster {
            return;
        }
        if let Err(e) = self
            .dash
            .publish_challenge(domain, token, key_authorization)
            .await
        {
            // The validation may fail on the peer — the ACME server
            // retries. The node must not die for it.
            log::warn!("cert: the challenge {token} could not be published: {e}");
        }
    }
}

/// The certificate provider of this node.
///
/// It dispatches on the node's **runtime mode** (issue #371): the mode
/// is changed on the settings page while the process runs, so the
/// provider cannot be picked once at startup — a node that is switched
/// to the cluster mode has to start asking for permits right away, and
/// a node that is switched back has to issue locally again.
pub struct NodeCertProvider {
    local: Arc<LocalCertProvider>,
    cluster: Arc<DashboardCertProvider>,
}

impl NodeCertProvider {
    /// Build the provider.
    pub fn new(app: Arc<App>, acme: Arc<AcmeState>, dash: Arc<DashboardCert>) -> Arc<Self> {
        Arc::new(Self {
            local: Arc::new(LocalCertProvider::new(app.clone(), acme.clone())),
            cluster: Arc::new(DashboardCertProvider::new(app, acme, dash)),
        })
    }

    /// Whether the node runs in the cluster mode right now.
    ///
    /// The read runs on the blocking pool (issue #254). A row that
    /// cannot be read counts as "standalone": the node then keeps its
    /// certificates to itself, which is the safe side of the switch.
    async fn is_cluster(&self) -> bool {
        self.local
            .app
            .with_db_or(|db| pangolin_core::db::get_api_config(db).unwrap_or(None))
            .await
            .is_some_and(|row| row.is_cluster)
    }

    /// The provider of the node's current mode.
    async fn current(&self) -> Arc<dyn CertProvider> {
        if self.is_cluster().await {
            self.cluster.clone()
        } else {
            self.local.clone()
        }
    }
}

#[async_trait::async_trait]
impl CertProvider for NodeCertProvider {
    async fn ensure_cert(&self, domain: &str) -> anyhow::Result<EnsureOutcome> {
        self.current().await.ensure_cert(domain).await
    }

    async fn challenge_response(&self, token: &str) -> Option<String> {
        self.current().await.challenge_response(token).await
    }

    async fn install_cert(&self, req: &CertInstall) -> Result<CertView, CertError> {
        // A standalone node issues its own certificates: it refuses a
        // certificate the dashboard pushes.
        if !self.is_cluster().await {
            return Err(CertError::WrongMode(
                "this node runs in the standalone mode and does not accept certificates \
                 from the dashboard"
                    .to_string(),
            ));
        }
        self.cluster.install_cert(req).await
    }

    async fn remove_cert(&self, domain: &str) -> anyhow::Result<()> {
        self.current().await.remove_cert(domain).await
    }
}

#[cfg(test)]
mod tests;
