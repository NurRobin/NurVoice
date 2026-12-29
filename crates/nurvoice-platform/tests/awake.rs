//! The lock that keeps the screen on, against a stand-in desktop service on a
//! private bus of its own, never the desktop's. Needs `dbus-daemon`; skips
//! without it.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use nurvoice_base::ports::KeepAwake;
use nurvoice_platform::linux::awake::{Awake, PATH, SERVER};

struct Bus {
    child: Child,
    address: String,
    dir: std::path::PathBuf,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn private_bus() -> Option<Bus> {
    let dir = std::env::temp_dir().join(format!("nurvoice-awake-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let conf = dir.join("bus.conf");
    std::fs::write(
        &conf,
        format!(
            "<busconfig><type>session</type><listen>unix:dir={}</listen><policy context=\"default\">\
             <allow send_destination=\"*\"/><allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
            dir.display()
        ),
    )
    .ok()?;
    let mut child = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", conf.display()))
        .args(["--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut address = String::new();
    BufReader::new(child.stdout.take()?).read_line(&mut address).ok()?;
    Some(Bus { child, address: address.trim().to_string(), dir })
}

struct Server(Sender<&'static str>);

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl Server {
    fn inhibit(&self, app: String, _reason: String) -> u32 {
        assert_eq!(app, "NurVoice");
        let _ = self.0.send("hold");
        7
    }
    fn un_inhibit(&self, cookie: u32) {
        assert_eq!(cookie, 7);
        let _ = self.0.send("release");
    }
}

fn next(rx: &Receiver<&'static str>) -> &'static str {
    rx.recv_timeout(Duration::from_secs(5)).expect("a call to the desktop")
}

#[test]
fn holds_once_and_lets_go() {
    let Some(bus) = private_bus() else {
        eprintln!("skipped: needs dbus-daemon");
        return;
    };
    let mut awake = Awake::new(Some(bus.address.clone()));
    // nobody offers the service: no error, nothing blocks
    let t0 = Instant::now();
    awake.set(true);
    awake.set(false);
    assert!(t0.elapsed() < Duration::from_secs(1));

    let (tx, rx) = channel();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let _server = rt
        .block_on(async {
            zbus::connection::Builder::address(bus.address.as_str()).serve_at(PATH, Server(tx)).name(SERVER).build().await
        })
        .unwrap();
    awake.set(true);
    awake.set(true);
    assert_eq!(next(&rx), "hold");
    awake.set(false);
    awake.set(false);
    assert_eq!(next(&rx), "release");
    awake.set(true);
    assert_eq!(next(&rx), "hold");
    drop(awake);
    assert_eq!(next(&rx), "release");
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "asked once each time");
}
