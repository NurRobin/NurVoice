//! The shipped example configuration starts: it passes the check and every
//! listener it names binds next to the others, at the addresses it names
//! (on free ports, so the test runs beside a real server).

use nurvoice_server::config::Config;

#[tokio::test]
async fn the_example_configuration_binds_its_listeners() {
    let text = include_str!("../../../deploy/server/server.example.toml");
    let mut cfg: Config = toml::from_str(text).unwrap();
    cfg.check().unwrap();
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
    cfg.listen.unix = Some(path.clone());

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
