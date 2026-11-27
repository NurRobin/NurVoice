//! The VPS deploy scripts (deploy/connect/vps), run locally with `ssh`
//! and `sudo` replaced by stubs: `ssh` runs the remote command here, `sudo`
//! only writes its arguments to a log. Nothing privileged runs.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn script(name: &str) -> PathBuf {
    repo().join("deploy/connect/vps").join(name)
}

struct Stubs {
    dir: tempfile::TempDir,
}

impl Stubs {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = dir.path().join("sudo.log");
        let stub = |name: &str, body: &str| {
            let p = bin.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // `tee` also logs what it was given
        stub(
            "sudo",
            &format!(
                "echo \"$*\" >> '{0}'\n[ \"$1\" = tee ] && cat >> '{0}'\nexit 0",
                log.display()
            ),
        );
        // like OpenSSH: the arguments after the host are one shell command
        stub("ssh", "shift\nexec sh -c \"$*\"");
        Self { dir }
    }

    fn path(&self) -> String {
        format!(
            "{}:{}",
            self.dir.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    fn sudo_log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("sudo.log")).unwrap_or_default()
    }
}

fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn run_install(stubs: &Stubs, args: &[&str], stdin: &[u8]) -> std::process::Output {
    let mut child = Command::new("bash")
        .arg(script("install.sh"))
        .args(args)
        .env("PATH", stubs.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

/// The path `sudo tar -x -f <path>` unpacked, from the stub's log.
fn unpacked_from(log: &str) -> Option<String> {
    log.lines()
        .find_map(|l| l.strip_prefix("tar -x -f "))
        .and_then(|rest| rest.split(' ').next())
        .map(str::to_string)
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn scripts_parse() {
    for name in ["deploy.sh", "install.sh"] {
        let ok = Command::new("bash")
            .arg("-n")
            .arg(script(name))
            .status()
            .unwrap()
            .success();
        assert!(ok, "{name}");
    }
}

#[test]
fn a_wrong_checksum_unpacks_nothing() {
    let stubs = Stubs::new();
    let out = run_install(&stubs, &[SHA, &"0".repeat(64)], b"not the snapshot");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"));
    assert_eq!(stubs.sudo_log(), "", "no privileged step ran");

    // malformed arguments stop before reading anything
    let out = run_install(&stubs, &[SHA, "abc"], b"");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stubs.sudo_log(), "");
}

#[test]
fn the_snapshot_goes_through_a_private_directory() {
    let stubs = Stubs::new();
    let tar = b"pretend this is a tar archive".to_vec();
    // the run stops at `cd /srv/nurvoice-connect`, which does not exist here
    let _ = run_install(&stubs, &[SHA, &sha256_hex(&tar)], &tar);
    let log = stubs.sudo_log();
    let from = unpacked_from(&log).unwrap_or_else(|| panic!("no tar step:\n{log}"));
    assert_ne!(from, "/tmp/nvc-src.tar");
    assert!(from.ends_with("/src.tar"), "{from}");
    // mktemp -d: gone again after the run
    assert!(!Path::new(&from).exists());
    assert!(
        log.contains("rm -f /tmp/nvc-src.tar"),
        "old leftovers removed"
    );
}

#[test]
fn the_live_configuration_changes_only_after_build_and_check() {
    let stubs = Stubs::new();
    let base = stubs.dir.path().join("srv");
    std::fs::create_dir(&base).unwrap();
    let tar = b"pretend this is a tar archive".to_vec();
    let mut child = Command::new("bash")
        .arg(script("install.sh"))
        .args([SHA, &sha256_hex(&tar)])
        .env("PATH", stubs.path())
        .env("NVC_BASE", &base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&tar).unwrap();
    let out = child.wait_with_output().unwrap();
    let log = stubs.sudo_log();
    assert!(out.status.success(), "{}\n{log}", String::from_utf8_lossy(&out.stderr));
    let b = base.display();
    let at = |what: &str| {
        log.lines()
            .position(|l| l.contains(what))
            .unwrap_or_else(|| panic!("no {what:?} in:\n{log}"))
    };
    let staged = at(&format!("connect.toml {b}/connect.toml.new"));
    let build = at("compose -f compose.yaml.new build");
    let check = at("connect.new.toml --check");
    let live = at(&format!("mv -f {b}/connect.toml.new {b}/connect.toml"));
    let compose = at(&format!("mv -f {b}/compose.yaml.new {b}/compose.yaml"));
    let up = at("compose up -d");
    assert!(staged < build && build < check, "{log}");
    assert!(check < live && check < compose && live < up && compose < up, "{log}");
    assert!(
        !log.contains(&format!("connect.toml {b}/connect.toml\n")),
        "the live file is never written directly:\n{log}"
    );
}

#[test]
fn deploy_streams_the_checked_snapshot() {
    let stubs = Stubs::new();
    let out = Command::new("bash")
        .arg(script("deploy.sh"))
        .arg("HEAD")
        .env("PATH", stubs.path())
        .env("NVC_HOST", "stub-host")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("checksum mismatch"), "{stdout}\n{stderr}");
    let log = stubs.sudo_log();
    assert!(
        unpacked_from(&log).is_some(),
        "install.sh reached the unpack step:\n{stdout}\n{stderr}\n{log}"
    );
    let head = Command::new("git")
        .arg("-C")
        .arg(repo())
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert!(
        log.contains(&head),
        "REVISION is the deployed commit:\n{log}"
    );
}
