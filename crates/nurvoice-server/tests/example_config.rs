//! The shipped example configuration starts: it passes the check and every
//! listener it names binds next to the others, at the addresses it names
//! (on free ports, so the test runs beside a real server).

use std::process::Command;

use nurvoice_server::config::{Config, Role, UnixSocket};

const SERVER: &str = env!("CARGO_BIN_EXE_nurvoice-server");

#[cfg(unix)]
#[test]
fn image_smoke_listener_does_not_depend_on_the_last_table() {
    let template = include_str!("../../../deploy/server/server.gateway.example.toml");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.toml");
    // Also cover a configuration in which another table follows [listen].
    for suffix in ["", "\n[[router.nodes]]\nname = 'desk'\n"] {
        std::fs::write(&path, format!("{template}{suffix}")).unwrap();
        let output = Command::new("sed")
            .args(["-f", concat!(env!("CARGO_MANIFEST_DIR"), "/../../packaging/server/gateway-smoke.sed")])
            .arg(&path).output().unwrap();
        assert!(output.status.success());
        let cfg: Config = toml::from_str(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
        assert_eq!(cfg.listen.http.unwrap().port(), 7472);
        assert_eq!(cfg.listen.https.unwrap().port(), 7473);
        assert_eq!(cfg.router.gpu_wait_max_secs, Some(60));
    }
}

#[tokio::test]
async fn the_example_configuration_binds_its_listeners() {
    let text = include_str!("../../../deploy/server/server.example.toml");
    let mut cfg: Config = toml::from_str(text).unwrap();
    cfg.check().unwrap();
    assert_eq!(cfg.router.gpu_wait_max_secs, Some(60));
    let (http, https) = (cfg.listen.http.unwrap(), cfg.listen.https.unwrap());
    assert_ne!(http.port(), https.port(), "HTTPS takes its port on every address");

    let dir = tempfile::tempdir().unwrap();
    cfg.data_dir = dir.path().to_path_buf();
    cfg.listen.http = Some((http.ip(), 0).into());
    cfg.listen.https = Some((https.ip(), 0).into());
    let l = nurvoice_server::app::listen(&cfg).await.unwrap();
    let bound_http = l.http.as_ref().unwrap().local_addr().unwrap();
    let bound_https = l.https.as_ref().unwrap().0.local_addr().unwrap();
    assert_eq!(bound_http.ip(), http.ip());
    assert_eq!(bound_https.ip(), https.ip());

    // the same ports again while they are taken: the start fails, it does
    // not end up half running
    cfg.listen.http = Some(bound_http);
    cfg.listen.https = None;
    assert!(nurvoice_server::app::listen(&cfg).await.is_err());
}

/// Who connects to the Unix socket is the local user without a token, so
/// the socket is the owner's alone, whatever the umask, and only an old
/// socket is replaced.
#[cfg(unix)]
#[tokio::test]
async fn the_unix_socket_is_the_owners_alone() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let text = include_str!("../../../deploy/server/server.example.toml");
    let mut cfg: Config = toml::from_str(text).unwrap();
    let dir = tempfile::tempdir().unwrap();
    cfg.data_dir = dir.path().to_path_buf();
    cfg.listen.http = None;
    cfg.listen.https = None;
    let path = dir.path().join("api.sock");
    cfg.listen.unix = Some(UnixSocket::Path(path.clone()));

    let first = nurvoice_server::app::listen(&cfg).await.unwrap();
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "nothing left beside the socket");
    drop(first);

    // the socket of an earlier run is replaced
    let again = nurvoice_server::app::listen(&cfg).await.unwrap();
    assert!(again.unix.is_some());
    assert_eq!(std::fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    drop(again);

    // anything else at that path stays
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "not a socket").unwrap();
    assert!(nurvoice_server::app::listen(&cfg).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a socket");
}

#[test]
fn init_writes_the_checked_profile_examples_and_never_overwrites() {
    use Role::*;
    for (profile, roles) in [
        ("gateway", vec![Router]),
        ("gpu", vec![Worker]),
        ("home", vec![Worker, Router, Cache]),
        ("cloud", vec![Worker]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(SERVER);
        cmd.current_dir(dir.path()).args(["init", profile]);
        let path = if profile == "gateway" {
            dir.path().join("server.toml")
        } else {
            cmd.args(["--out", "custom.toml"]);
            dir.path().join("custom.toml")
        };
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../deploy/server/server.{profile}.example.toml"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, std::fs::read_to_string(example).unwrap());
        assert!(text.contains(&format!("profile = \"{profile}\"")) && text.starts_with('#'));
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.roles, roles);
        assert_eq!(cfg.router.gpu_wait_max_secs, roles.contains(&Router).then_some(60));
        if profile == "cloud" {
            assert!(cfg.processor.is_some() && cfg.cloud.is_some());
            assert!(!nurvoice_server::app::takes_testers(&cfg));
        }
        if profile == "home" {
            assert_eq!(cfg.router.nodes.len(), 1);
            assert!(cfg.router.nodes[0].local);
        }
        let check = Command::new(SERVER)
            .arg("--config")
            .arg(&path)
            .arg("--check")
            .output()
            .unwrap();
        let supported = cfg!(feature = "worker") || profile == "gateway";
        assert_eq!(check.status.success(), supported, "{profile}: {check:?}");
        if !supported {
            let message = String::from_utf8_lossy(&check.stderr);
            assert!(message.contains("worker feature") && message.contains(profile));
            assert!(check.stdout.is_empty());
        }
        std::fs::write(&path, "keep this").unwrap();
        assert!(!cmd.output().unwrap().status.success());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "keep this");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_lean_example_still_serves_a_sync_cache_beside_the_router() {
    let mut cfg: Config =
        toml::from_str(include_str!("../../../deploy/server/server.lean.example.toml")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    cfg.data_dir = dir.path().to_owned();
    cfg.check().unwrap();
    let server = nurvoice_server::app::build(&cfg, None).unwrap();
    assert_eq!(cfg.router.gpu_wait_max_secs, Some(60));
    assert!(server.router.is_some() && server.cache.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_needs_no_worker_or_paired_pc_to_accept_the_first_join() {
    let mut cfg: Config =
        toml::from_str("profile = 'gateway'\n[listen]\nhttps = '127.0.0.1:0'").unwrap();
    assert_eq!(
        cfg.listen.unix_path().unwrap(),
        std::path::Path::new("/run/nurvoice-server/server.sock")
    );
    assert!(cfg.listen.http.is_none());
    let dir = tempfile::tempdir().unwrap();
    cfg.data_dir = dir.path().to_owned();
    cfg.listen.unix = Some(UnixSocket::Path(dir.path().join("api.sock")));
    cfg.check().unwrap();
    let server = nurvoice_server::app::build(&cfg, None).unwrap();
    assert_eq!(server.roles, nurvoice_proto::api::Roles::ROUTER);
    assert_eq!(server.router.as_ref().unwrap().config().gpu_wait_max.as_secs(), 60);
    drop(server);
    cfg.router.gpu_wait_max_secs = Some(7);
    let custom = nurvoice_server::app::build(&cfg, None).unwrap();
    assert_eq!(custom.router.unwrap().config().gpu_wait_max.as_secs(), 7);
    let listeners = nurvoice_server::app::listen(&cfg).await.unwrap();
    assert!(listeners.unix.is_some() && listeners.https.is_some());
}

#[test]
fn legacy_roles_warn_and_cannot_override_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.toml");
    let check = |extra: &[&str]| {
        Command::new(SERVER)
            .env("RUST_LOG", "warn")
            .arg("--config")
            .arg(&path)
            .arg("--check")
            .args(extra)
            .output()
            .unwrap()
    };
    for legacy in [
        "roles = ['worker', 'router']\n[worker]\nmodel = 'cpu.bin'\n[[router.nodes]]\nname = 'cpu'\nlocal = true".to_owned(),
        include_str!("../../../deploy/server/server.cloud.example.toml").replace("profile = \"cloud\"", "roles = ['worker']"),
    ] {
        std::fs::write(&path, legacy).unwrap();
        let result = check(&[]);
        assert_eq!(result.status.success(), cfg!(feature = "worker"));
        assert!(String::from_utf8_lossy(&result.stderr).contains("roles is deprecated"));
    }
    std::fs::write(&path, "profile = 'gateway'").unwrap();
    let result = check(&["--roles", "cache"]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not both"));
}

#[cfg(unix)]
#[test]
fn init_creates_a_private_file_and_refuses_even_a_dangling_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.toml");
    let mut init = Command::new(SERVER);
    init.args(["init", "gateway", "--out"]).arg(&path);
    assert!(init.output().unwrap().status.success());
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::remove_file(&path).unwrap();
    let target = dir.path().join("must-not-be-created");
    symlink(&target, &path).unwrap();
    assert!(!init.output().unwrap().status.success());
    assert!(path.is_symlink() && !target.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_gateway_can_explicitly_disable_local_management() {
    let mut cfg: Config =
        toml::from_str("profile = 'gateway'\n[listen]\nhttp = '127.0.0.1:0'\nunix = false")
            .unwrap();
    let dir = tempfile::tempdir().unwrap();
    cfg.data_dir = dir.path().to_owned();
    assert!(cfg.listen.unix_path().is_none());
    assert!(
        cfg.check()
            .unwrap_err()
            .to_string()
            .contains("no [[router.nodes]]")
    );
    cfg.router.allow_fallback = Some(true);
    cfg.check().unwrap();
    let listeners = nurvoice_server::app::listen(&cfg).await.unwrap();
    assert!(listeners.http.is_some() && listeners.unix.is_none());
}

#[test]
fn static_router_targets_need_an_offline_usable_transport() {
    let text = "roles = ['router']\n[[router.nodes]]\nname = 'pc'\n\
                device = '00000000-0000-4000-8000-000000000001'\ntoken = 'test'";
    let check = |extra: &str| {
        toml::from_str::<Config>(&format!("{text}\n{extra}"))
            .unwrap()
            .check()
    };
    for invalid in [
        "",
        "urls = ['https://pc.example']",
        "urls = ['http://192.0.2.1:7473']",
    ] {
        assert!(
            check(invalid)
                .unwrap_err()
                .to_string()
                .contains("transport")
        );
    }
    check("urls = ['http://localhost:7473']").unwrap();
    check(&format!(
        "urls = ['https://pc.example']\npin = '{}'",
        "33".repeat(32)
    ))
    .unwrap();
}
