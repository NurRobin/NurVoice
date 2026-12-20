//! Watches config.toml while the daemon runs and says whether it is still
//! fine. Changes take effect at the next start. Compare parsed settings
//! with the selected startup file, not its formatting or the last edit.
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

/// What the file at the moment says about the daemon's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigState {
    /// The file describes the same settings.
    Fine,
    /// The file cannot be taken, for this reason.
    Broken(String),
    /// Valid settings that differ from those selected at startup.
    RestartNeeded,
}

/// The watch; dropping it ends the thread.
pub struct ConfigWatch {
    _watcher: notify::RecommendedWatcher,
}

pub fn state(path: &Path, running: &Config) -> ConfigState {
    match Config::read(path) {
        Ok(cfg) if cfg.same_service_settings(running) => ConfigState::Fine,
        Ok(_) => ConfigState::RestartNeeded,
        Err(e) => ConfigState::Broken(format!("{e:#}")),
    }
}

fn same_name(a: &std::ffi::OsStr, b: &std::ffi::OsStr, windows: bool) -> bool {
    a == b || (windows && match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => a.to_uppercase() == b.to_uppercase(),
        _ => a.eq_ignore_ascii_case(b),
    })
}

/// Calls `report` with the state each time it differs from the last report,
/// starting with `known`, what the daemon found at start; once at the start
/// of the watch itself, since the file may have changed between the daemon
/// reading it and the watch being set up. The folder of the file is watched,
/// since a rename replaces the file itself. None when no watch can be set up;
/// the daemon then reads the file only at its start.
pub fn start(path: PathBuf, running: Config, known: ConfigState, report: impl Fn(ConfigState) + Send + 'static) -> Option<ConfigWatch> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&dir);
    let name = path.file_name()?.to_owned();
    let (tx, rx) = channel::<()>();
    let mut watcher = match notify::recommended_watcher(move |ev: notify::Result<notify::Event>| {
        if let Ok(ev) = ev
            && !ev.kind.is_access()
            && ev.paths.iter().any(|p| p.file_name().is_some_and(|n| same_name(n, &name, cfg!(windows))))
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
    // Check synchronously before a fresh start creates its first archive.
    let initial = state(&path, &running);
    let spawned = thread::Builder::new().name("config-watch".into()).spawn(move || {
        let mut last = known;
        let check = |last: &mut ConfigState, now: ConfigState| {
            if now == *last {
                return;
            }
            match &now {
                ConfigState::Broken(e) => log::error!("{e}; the service keeps what it started with"),
                ConfigState::RestartNeeded => log::info!("{} has changed; restart to apply", path.display()),
                ConfigState::Fine => log::info!("{} matches the running configuration", path.display()),
            }
            *last = now.clone();
            report(now);
        };
        // the watch is set up: whatever changed since the first read shows now
        check(&mut last, initial);
        // ends when the watcher, which holds the sender, is dropped
        while rx.recv().is_ok() {
            loop {
                match rx.recv_timeout(QUIET) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            check(&mut last, state(&path, &running));
        }
    });
    spawned.ok()?;
    Some(ConfigWatch { _watcher: watcher })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn next(rx: &Receiver<ConfigState>) -> ConfigState {
        rx.recv_timeout(Duration::from_secs(10)).expect("a report")
    }

    fn broken(s: ConfigState) -> String {
        match s {
            ConfigState::Broken(e) => e,
            other => panic!("not broken: {other:?}"),
        }
    }

    /// The app's way of saving: a temporary file, then a rename.
    fn save(path: &Path, text: &str) {
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, path).unwrap();
    }

    #[test]
    fn a_typo_shows_up_while_it_runs_and_goes_when_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\n").unwrap();
        let running = crate::config::Loaded::at(&path).config;
        assert_eq!(state(&path, &running), ConfigState::Fine);
        let (tx, rx) = channel();
        let _w = start(path.clone(), running, ConfigState::Fine, move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");

        save(&path, "notify = false\nsouunds = false\n");
        let e = broken(next(&rx));
        assert!(e.contains("line 2") && e.contains("unknown field `souunds`"), "{e}");
        assert!(!e.contains("expected one of"), "short: {e}");
        save(&path, "notify = false\nsounds = false\n");
        assert_eq!(next(&rx), ConfigState::RestartNeeded);
        save(&path, "notify=false # only formatting changed\n");
        assert_eq!(next(&rx), ConfigState::Fine);
        // a wrong value is an error too
        save(&path, "beam_size = \"many\"\n");
        broken(next(&rx));
        // The snapshot still exists: this is not a fresh installation.
        std::fs::remove_file(&path).unwrap();
        broken(next(&rx));
    }

    #[test]
    fn windows_events_match_without_case() {
        use std::ffi::OsStr;
        let (a, b) = (OsStr::new("Config.TOML"), OsStr::new("config.toml"));
        assert!(same_name(a, b, true));
        assert!(!same_name(a, b, false));
        assert!(!same_name(a, OsStr::new("config.toml.tmp"), true));
    }

    #[test]
    fn ui_markers_and_retired_keys_do_not_require_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let running = Config::default();
        for key in nurvoice_base::config_keys::APP.iter().chain(nurvoice_base::config_keys::REMOVED) {
            save(&path, &format!("{key} = true"));
            assert_eq!(state(&path, &running), ConfigState::Fine, "{key}");
        }
        save(&path, "[[node.wake_on_lan]]\nmac = 'old'");
        assert_eq!(state(&path, &running), ConfigState::Fine);
        save(&path, "gesture_demo_seen = true\n[node]\nshare = 'whitelist'");
        assert_eq!(state(&path, &running), ConfigState::RestartNeeded);
    }

    #[test]
    fn a_repair_is_compared_to_the_selected_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        use crate::config::Loaded;
        save(&path, "sounds = false");
        Loaded::at(&path);
        save(&path, "souunds = true");
        let running = Loaded::at(&path).config;
        let (tx, rx) = channel();
        let known = state(&path, &running);
        broken(known.clone());
        let _w = start(path.clone(), running, known, move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "nothing changed since the start");
        save(&path, "sounds = true\n");
        assert_eq!(next(&rx), ConfigState::RestartNeeded);
        save(&path, "sounds = tru\n");
        broken(next(&rx));
        save(&path, "sounds = false\n");
        assert_eq!(next(&rx), ConfigState::Fine);
    }

    /// The file changed between the daemon's first read and the watch.
    #[test]
    fn a_change_between_the_first_read_and_the_watch_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "souunds = true\n").unwrap();
        let (tx, rx) = channel();
        // the daemon read a good file, then it broke
        let _w = start(path.clone(), Config::default(), ConfigState::Fine, move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");
        broken(next(&rx));
        // and the other way round: it was broken at the read, fixed before the watch
        let (tx, rx) = channel();
        std::fs::write(&path, "sounds = true\n").unwrap();
        let _w2 = start(path.clone(), Config::default(), ConfigState::Broken("old".into()), move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");
        assert_eq!(next(&rx), ConfigState::Fine);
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
        let _w = start(path.clone(), Config::default(), ConfigState::Fine, move |s| hub2.set_config_state(s)).expect("a watch");
        // The valid file already differs from the selected settings.
        let wait = |ok: &dyn Fn(&nurvoice_base::ipc::StatusInfo) -> bool| {
            for _ in 0..100 {
                if ok(&hub.status()) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            panic!("the status never changed: {:?}", hub.status());
        };
        wait(&|s| s.config_restart && s.config_error.is_none());
        std::fs::write(&path, "notify = flase\n").unwrap();
        wait(&|s| s.config_error.is_some() && !s.config_restart);
        assert!(hub.status().config_error.unwrap().contains("line 1"));
        // a subscriber was told: a status with the error, and the config event
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.iter().any(|e| matches!(e, nurvoice_base::ipc::Event::Status(s) if s.config_error.is_some())), "{events:?}");
        assert!(events.contains(&nurvoice_base::ipc::Event::Config));
        std::fs::write(&path, "notify = false\n").unwrap();
        wait(&|s| s.config_restart && s.config_error.is_none());
    }

    #[test]
    fn another_file_in_the_folder_is_not_a_reason_to_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify = false\n").unwrap();
        let (tx, rx) = channel();
        let _w = start(path.clone(), Config::read(&path).unwrap(), ConfigState::Fine, move |p| {
            let _ = tx.send(p);
        })
        .expect("a watch");
        std::fs::write(dir.path().join("other.toml"), "garbage = [").unwrap();
        // the last good copy of the daemon lies next to the file
        std::fs::write(crate::config::last_good_path(&path), "garbage = [").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(800)).is_err());
    }
}
