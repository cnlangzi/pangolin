use super::*;
use http_body_util::BodyExt;

/// A gateway with an empty database.
async fn start() -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("utf8"),
            pangolin_core::Config::default(),
            pangolin_core::CertManager::default(),
        )
        .expect("App::new"),
    );
    (app, dir)
}

/// Put the node into the cluster mode (issue #371).
async fn set_cluster(app: &Arc<App>, is_cluster: bool) {
    app.with_db_res(move |db| {
        pangolin_core::db::ensure_api_config(db)?;
        pangolin_core::db::update_api_settings(db, None, None, None, Some(is_cluster))?;
        Ok(())
    })
    .await
    .expect("the mode is written");
}

/// A cluster node refuses a hand-uploaded certificate.
///
/// The cluster mode manages the certificates centrally: the dashboard
/// hands them down and the node installs them. A manual upload would
/// replace a certificate the whole fleet shares with one only this
/// node knows (issue #371, R11).
#[tokio::test]
async fn cluster_mode_refuses_a_manually_uploaded_cert() {
    let (app, _dir) = start().await;
    set_cluster(&app, true).await;

    let resp = handle_create(
        &app,
        b"domain=example.com&cert_file=/tmp/cert.pem&key_file=/tmp/key.pem",
        "csrf",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(
        resp.status().as_u16(),
        409,
        "the cluster mode refuses the upload"
    );
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("the body")
        .to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("cluster mode"),
        "the reason must be on the page: {body}"
    );
}

/// A standalone node still accepts a hand-uploaded certificate.
///
/// The cluster mode is the only thing that refuses it — the
/// standalone mode's behaviour does not change (issue #371, R11).
#[tokio::test]
async fn standalone_mode_accepts_a_manually_uploaded_cert() {
    let (app, _dir) = start().await;
    set_cluster(&app, false).await;

    let resp = handle_create(
        &app,
        b"domain=example.com&cert_file=/tmp/cert.pem&key_file=/tmp/key.pem",
        "csrf",
        Lang::En,
    )
    .await
    .expect("the form is handled");
    assert_eq!(
        resp.status().as_u16(),
        302,
        "the upload is accepted: the form redirects to the list"
    );
}
