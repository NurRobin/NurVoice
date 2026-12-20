//! Watches config.toml while the daemon runs and says whether it is still
//! fine. The daemon keeps running on what it read at start (a change takes
//! effect at the next start, which the app triggers after saving); this only
//! makes a typo visible when it happens instead of at the next start, and
//! takes the message away once the file is fixed.
//!
//! Event driven (notify: inotify, ReadDirectoryChangesW, FSEvents); the
//! thread blocks on a channel and does nothing while the file stays as it is.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

use notify::{RecursiveMode, Watcher};

use crate::config::Config;

/// An editor or the app writes a temporary file and renames it, in a few
/// events; the file is read once they stopped.
const QUIET: Duration = Duration::from_millis(200);

/// The watch; dropping it ends the thread.
pub struct ConfigWatch {
    _watcher: notify::RecommendedWatcher,
}

/// Why the file at `path` cannot be taken, None when it can (or is missing,
/// which means the defaults).
pub fn problem(path: &Path) -> Option<String> {
    Config::read(path).err().map(|e| format!("{e:#}"))
}

/// Calls `report` with the problem (or None) each time it differs from the
/// last report, starting with `known`, what the daemon found at start. The
/// folder of the file is watched, since a rename replaces the file itself.
/// None when no watch can be set up; the daemon then reads the file only at
/// its start.
pub fn start(path: PathBuf, known: Option<String>, report: impl Fn(Option<String>) + Send + 'static) -> Option<ConfigWatch> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    let name = path.file_name()?.to_owned();
    let (tx, rx) = channel::<()>();
    let mut watcher = match notify::recommended_watcher(move |ev: notify::Result<notify::Event>| {
        if let Ok(ev) = ev
            && !ev.kind.is_access()
            && ev.paths.iter().any(|p| p.file_name() == Some(name.as_os_str()))
        {
            let _ = tx.send(());
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            log::warn!("config.toml is not watched: {e}");
            return None;
        }
    };
    if let Err(e) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
        log::warn!("{} is not watched: {e}", dir.display());
        return None;
    }
    let spawned = thread::Builder::new().name("config-watch".into()).spawn(move || {
        let mut last = known;
        // ends when the watcher, which holds the sender, is dropped
        while rx.recv().is_ok() {
            loop {
                match rx.recv_timeout(QUIET) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            let now = problem(&path);
            if now == last {
                continue;
            }
            match &now {
                Some(e) => log::error!("{e}; the service keeps what it started with"),
                None => log::info!("{} is fine again; it takes effect at the next start", path.display()),
            }
            last = now.clone();
            report(now);
        }
    });
    spawned.ok()?;
    Some(ConfigWatch { _watcher: watcher })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn next(rx: &Receiver<Option<String>>) -> Option<String> {
        rx.recv_timeout(Duration::from_secs(10)).expect("a report")
    }

    #[test]
    fn a_typo_shows_up_while_it_runs_and_goes_when_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\n").unwrap();
        assert_eq!(problem(&path), None);
        let (tx, rx) = channel();
        let _w = start(path.clone(), None, move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");

        // the app's way of saving: a temporary file, then a rename
        let save = |text: &str| {
            let tmp = path.with_extension("toml.tmp");
            std::fs::write(&tmp, text).unwrap();
            std::fs::rename(&tmp, &path).unwrap();
        };
        save("notify = false\nsouunds = false\n");
        let e = next(&rx).expect("an error");
        assert!(e.contains("line 2") && e.contains("unknown field `souunds`"), "{e}");
        assert!(!e.contains("expected one of"), "short: {e}");
        save("notify = false\nsounds = false\n");
        assert_eq!(next(&rx), None, "fixed");
        // a wrong value is an error too
        save("beam_size = \"many\"\n");
        assert!(next(&rx).is_some());
        // a file that is gone is the defaults
        std::fs::remove_file(&path).unwrap();
        assert_eq!(next(&rx), None);
    }

    /// What a client sees: the status carries the error while the file is
    /// broken and the daemon's own state is untouched.
    #[test]
    fn the_status_names_the_error_until_the_file_is_fixed() {
        use crate::events::Hub;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\n").unwrap();
        let hub = Hub::new(Default::default(), Default::default(), Default::default(), None);
        let rx = hub.subscribe(false);
        let hub2 = hub.clone();
        let _w = start(path.clone(), None, move |e| hub2.set_config_error(e)).expect("a watch");
        assert_eq!(hub.status().config_error, None);
        std::fs::write(&path, "notify = flase\n").unwrap();
        let wait = |want: bool| {
            for _ in 0..100 {
                if hub.status().config_error.is_some() == want {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            panic!("config_error never became {want}");
        };
        wait(true);
        assert!(hub.status().config_error.unwrap().contains("line 1"));
        // a subscriber was told: a status with the error, and the config event
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.iter().any(|e| matches!(e, nurvoice_base::ipc::Event::Status(s) if s.config_error.is_some())), "{events:?}");
        assert!(events.contains(&nurvoice_base::ipc::Event::Config));
        std::fs::write(&path, "notify = false\n").unwrap();
        wait(false);
    }

    #[test]
    fn another_file_in_the_folder_is_not_a_reason_to_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\n").unwrap();
        let (tx, rx) = channel();
        let _w = start(path.clone(), None, move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");
        std::fs::write(dir.path().join("other.toml"), "garbage = [").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(800)).is_err());
    }
}
