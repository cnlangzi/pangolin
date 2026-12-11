use super::*;

/// A configuration that points at a real cert dir passes.
///
/// The check is the operator's "can I start with this?" — a
/// configuration the gateway would serve has to come out clean.
#[test]
fn a_valid_configuration_passes_the_check() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");
    std::fs::create_dir_all(&cert_dir).expect("create the cert dir");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();

    let db_path = dir.path().join("pangolin.db");
    run_check_in(config, &db_path).expect("a valid configuration passes the check");
}

/// A listen address the gateway cannot parse fails the check.
///
/// The real startup dies with `invalid tunnel server address`
/// (or, for the pingora ones, leaves a process that serves
/// nothing) — a check that answered "yes" here would send the
/// operator into a handover that cannot work.
#[test]
fn an_unparsable_listen_address_fails_the_check() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");
    std::fs::create_dir_all(&cert_dir).expect("create the cert dir");
    let db_path = dir.path().join("pangolin.db");

    for (key, value) in [
        ("tunnel.addr", "not-an-address"),
        ("addr.http", "http://127.0.0.1:8000"),
        ("admin.addr", "127.0.0.1:not-a-port"),
    ] {
        let mut config = Config::default();
        config.acme.cert_dir = cert_dir.display().to_string();
        match key {
            "tunnel.addr" => config.tunnel.addr = value.to_string(),
            "addr.http" => config.addr.http = value.to_string(),
            "admin.addr" => config.admin.addr = value.to_string(),
            _ => unreachable!(),
        }

        let error = run_check_in(config, &db_path)
            .expect_err("an unparsable listen address must fail the check");
        assert!(
            error.to_string().contains(key),
            "the error has to name {key}: {error}"
        );
    }
}

/// The "do not listen" switches are valid addresses.
///
/// `addr.https: ":0"` keeps the gateway from adding the TLS
/// listener — it is not an error, and a check that refused it
/// would send the operator chasing a problem that does not
/// exist.
///
/// `addr.http: ":0"` is **not** one of them: the gateway hands it
/// to pingora, which cannot resolve it — its listener thread
/// panics and the process stays up serving nothing. The check
/// refuses it, and the documentation says so too.
#[test]
fn the_disabled_listeners_are_not_an_error() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");
    std::fs::create_dir_all(&cert_dir).expect("create the cert dir");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();
    config.addr.https = ":0".to_string();
    config.addr.http = "127.0.0.1:0".to_string();

    let db_path = dir.path().join("pangolin.db");
    run_check_in(config, &db_path).expect("the disabled listeners are not an error");
}

/// A hostname is a valid admin address.
///
/// The regression this pins: the gateway resolves `admin.addr`
/// itself now (issue #261), and a deployment that exposes the
/// admin UI by name has to pass the check — the check and the
/// runtime have to agree on what "usable" means.
#[test]
fn a_hostname_is_a_valid_admin_address() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");
    std::fs::create_dir_all(&cert_dir).expect("create the cert dir");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();
    config.admin.addr = "localhost:9081".to_string();

    let db_path = dir.path().join("pangolin.db");
    run_check_in(config, &db_path).expect("a hostname is a valid admin address");
}

/// An admin address that does not resolve fails the check.
///
/// The regression this pins: the same agreement as above — an
/// address the runtime cannot resolve is an address the check has
/// to refuse, and it has to name the key.
#[test]
fn an_unresolvable_admin_address_fails_the_check() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");
    std::fs::create_dir_all(&cert_dir).expect("create the cert dir");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();
    config.admin.addr = "no-such-host.invalid:9081".to_string();

    let db_path = dir.path().join("pangolin.db");
    let error = run_check_in(config, &db_path)
        .expect_err("an admin address that does not resolve must fail the check");
    assert!(
        error.to_string().contains("admin.addr"),
        "the error has to name the key: {error}"
    );
}

/// A cert dir that is not there fails the check.
///
/// The gateway would create the directory and start; the check
/// refuses, because "the operator meant to point at a directory
/// that exists" is the thing worth telling them.
#[test]
fn a_missing_cert_dir_fails_the_check() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();

    let db_path = dir.path().join("pangolin.db");
    let error = run_check_in(config, &db_path).expect_err("a missing cert dir must fail");
    assert!(
        error.to_string().contains("cert dir"),
        "the error has to name the cert dir: {error}"
    );
}

/// The check does not create the cert dir it complained about.
///
/// A check that creates the directory turns the operator's
/// mistake into a silent success on the next run.
#[test]
fn the_check_does_not_create_the_cert_dir() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();

    let db_path = dir.path().join("pangolin.db");
    let _ = run_check_in(config, &db_path);
    assert!(
        !cert_dir.exists(),
        "the check must not create the cert dir it complained about"
    );
}

/// A cert dir that is a file, not a directory, fails the check.
///
/// The gateway would fail later — when it tries to write a
/// certificate into it — so the check is the place that says so.
#[test]
fn a_cert_dir_that_is_a_file_fails_the_check() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let cert_dir = dir.path().join("certs");
    std::fs::write(&cert_dir, b"not a directory").expect("write a file");

    let mut config = Config::default();
    config.acme.cert_dir = cert_dir.display().to_string();

    let db_path = dir.path().join("pangolin.db");
    let error = run_check_in(config, &db_path).expect_err("a cert dir that is a file must fail");
    assert!(
        error.to_string().contains("cert dir"),
        "the error has to name the cert dir: {error}"
    );
}
