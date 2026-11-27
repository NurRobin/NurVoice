//! SET UP for keyboard access (Linux): runs nurvoice-keyboard-access
//! (packaging/linux) through pkexec, which asks for an administrator
//! password. A package's helper in /usr/lib/nurvoice is started as it is,
//! with the text of the polkit action org.nurrobin.nurvoice.keyboard-access;
//! an AppImage or a build from source has no file only root can change, so
//! the helper built into the app goes to `pkexec bash -s` on standard input
//! (the prompt is pkexec's generic one). The helper puts the user into the
//! group nurvoice and gives them ACLs on the keyboards and /dev/uinput at
//! once; the running service sees the change (hotkeys.rs watches the
//! devices) and takes the keyboards. If it does not within a few seconds,
//! the user has to log in again for the group.
//!
//! The assistant's step "tastatur", the settings page "dienst" and the guide
//! in the top bar show the same `Zugriff` with the global `Rechte`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use slint::ComponentHandle;

use crate::dienst::DIENST;
use crate::{AppWindow, Rechte};

/// The helper's name: its file in a package and the prefix of its errors.
pub const HELFER: &str = "nurvoice-keyboard-access";

/// The helper of a package: root owns it and the polkit action names it, so
/// the password prompt carries NurVoice's own text.
const PAKET_HELFER: &str = "/usr/lib/nurvoice/nurvoice-keyboard-access";

/// The helper's text, built into the app. Without a package it reaches root
/// through bash's standard input and never through a file: a copy in the
/// home folder could be swapped by any program of the user before pkexec
/// starts it.
const SKRIPT: &str = include_str!("../../../packaging/linux/nurvoice-keyboard-access");

/// The first of `orte` that is a file only root can change.
fn system_datei(orte: &[&str]) -> Option<PathBuf> {
    orte.iter().map(PathBuf::from).find(|p| nur_root(p))
}

#[cfg(unix)]
fn nur_root(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

#[cfg(not(unix))]
fn nur_root(_: &Path) -> bool {
    false
}

/// pkexec and bash from the system's folders, never from PATH (which a
/// program of the user can put its own folder into).
fn pkexec() -> Option<PathBuf> {
    system_datei(&["/usr/bin/pkexec", "/bin/pkexec", "/run/wrappers/bin/pkexec"])
}

fn bash() -> Option<PathBuf> {
    system_datei(&["/usr/bin/bash", "/bin/bash", "/run/current-system/sw/bin/bash"])
}

/// What bash reads: the helper as one function, called with the standard
/// input closed, so bash has the whole text before the first command runs
/// and no command of the helper can read on in it.
fn eingabe() -> String {
    format!("nurvoice_keyboard_access() {{\n{SKRIPT}\n}}\nnurvoice_keyboard_access \"$@\" </dev/null\n")
}

/// How SET UP reaches root, if it can.
enum Weg {
    /// pkexec HELPER USER
    Paket(PathBuf, PathBuf),
    /// pkexec bash -s -- USER, the built-in helper on standard input
    Eingebaut(PathBuf, PathBuf),
}

fn weg() -> Option<Weg> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let pkexec = pkexec()?;
    match system_datei(&[PAKET_HELFER]) {
        Some(h) => Some(Weg::Paket(pkexec, h)),
        None => Some(Weg::Eingebaut(pkexec, bash()?)),
    }
}

/// SET UP can work.
pub fn per_klick() -> bool {
    weg().is_some()
}

/// `s` as one word for a shell.
fn shell_wort(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The command for the terminal, if this installation has one: the helper
/// of a package, the AppImage's own copy, or the one scripts/install.sh put
/// next to the programs.
pub fn befehl() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    if let Some(h) = system_datei(&[PAKET_HELFER]) {
        return Some(format!("sudo {} \"$USER\"", shell_wort(&h.to_string_lossy())));
    }
    if let Some(a) = crate::update::appimage() {
        return Some(format!("{} keyboard-access | sudo bash -s -- \"$USER\"", shell_wort(&a.to_string_lossy())));
    }
    let neben = std::env::current_exe().ok()?.parent()?.join(HELFER);
    neben.is_file().then(|| format!("sudo {} \"$USER\"", shell_wort(&neben.to_string_lossy())))
}

/// Runs the helper as root for `nutzer` and waits for it.
fn ausfuehren(weg: &Weg, nutzer: &str) -> std::io::Result<std::process::Output> {
    use std::io::Write;
    use std::process::Stdio;
    match weg {
        Weg::Paket(pkexec, helfer) => Command::new(pkexec).arg(helfer).arg(nutzer).stdin(Stdio::null()).output(),
        Weg::Eingebaut(pkexec, bash) => {
            let mut kind = Command::new(pkexec)
                .arg(bash)
                .args(["-s", "--", nutzer])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            // a refused prompt closes the pipe: that is pkexec's exit code to tell, not an error here
            if let Some(mut ein) = kind.stdin.take() {
                let _ = ein.write_all(eingabe().as_bytes());
            }
            kind.wait_with_output()
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ausgang {
    Fertig,
    /// the password prompt was cancelled or refused
    Abgelehnt,
    Fehler(String),
}

/// What pkexec's exit code and error output mean. pkexec exits with 126
/// when the prompt was dismissed or the password wrong and 127 when it
/// could not ask; the helper's own errors start with its name.
pub fn ausgang(code: Option<i32>, stderr: &str) -> Ausgang {
    let zeile = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    match code {
        Some(0) => Ausgang::Fertig,
        _ if zeile.starts_with(HELFER) => Ausgang::Fehler(zeile.trim_start_matches(HELFER).trim_start_matches(':').trim().into()),
        Some(126) | Some(127) => Ausgang::Abgelehnt,
        Some(c) => Ausgang::Fehler(if zeile.is_empty() { format!("exit {c}") } else { zeile.into() }),
        None => Ausgang::Fehler(if zeile.is_empty() { "killed".into() } else { zeile.into() }),
    }
}

fn nutzer() -> Option<String> {
    let out = Command::new("id").arg("-un").output().ok()?;
    let n = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !n.is_empty()).then_some(n)
}

fn einrichten(ui: &AppWindow) {
    let g = ui.global::<Rechte>();
    if g.get_zustand() == "laeuft" {
        return;
    }
    let Some(weg) = weg() else {
        g.set_per_klick(false);
        return;
    };
    g.set_zustand("laeuft".into());
    g.set_meldung("".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = match nutzer() {
            None => Ausgang::Fehler("id -un failed".into()),
            Some(n) => match ausfuehren(&weg, &n) {
                Ok(o) => ausgang(o.status.code(), &String::from_utf8_lossy(&o.stderr)),
                Err(e) => Ausgang::Fehler(format!("pkexec: {e}")),
            },
        };
        if r != Ausgang::Fertig {
            eprintln!("keyboard access: {r:?}");
        }
        // the service takes the keyboards a moment after their ACLs change
        let mut status = DIENST.status().ok();
        if r == Ausgang::Fertig {
            let start = Instant::now();
            // a service that does not answer for a moment is waited for as well
            while (status.is_none() || crate::eigenes::rechte_fehlen(status.as_ref())) && start.elapsed() < Duration::from_secs(4) {
                std::thread::sleep(Duration::from_millis(200));
                status = DIENST.status().ok();
            }
        }
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Rechte>();
            match r {
                Ausgang::Fertig if crate::eigenes::rechte_fehlen(status.as_ref()) => g.set_zustand("anmelden".into()),
                Ausgang::Fertig => g.set_zustand("da".into()),
                Ausgang::Abgelehnt => g.set_zustand("abgelehnt".into()),
                Ausgang::Fehler(m) => {
                    g.set_meldung(m.into());
                    g.set_zustand("fehler".into());
                }
            }
            // top bar, the settings' service row and the sections that explain
            crate::dienst_status(&ui);
        });
    });
}

/// Binds SET UP once.
pub fn verbinden(ui: &AppWindow) {
    let g = ui.global::<Rechte>();
    g.set_per_klick(per_klick());
    let w = ui.as_weak();
    g.on_einrichten(move || einrichten(&w.unwrap()));
    // screenshot aid of test builds: NV_EINRICHTEN=<ms> presses SET UP after that long
    if let Some(ms) = std::env::var("NV_EINRICHTEN").ok().filter(|_| cfg!(debug_assertions)).and_then(|v| v.parse::<u64>().ok()) {
        let w = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<Rechte>().invoke_einrichten();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkexec_codes_and_helper_errors_are_told_apart() {
        assert_eq!(ausgang(Some(0), ""), Ausgang::Fertig);
        assert_eq!(ausgang(Some(126), "Error executing command as another user: Request dismissed\n"), Ausgang::Abgelehnt);
        assert_eq!(ausgang(Some(127), "Error executing command as another user: Not authorized\n"), Ausgang::Abgelehnt);
        assert_eq!(
            ausgang(Some(2), "nurvoice-keyboard-access: setfacl is missing; install the package acl\n"),
            Ausgang::Fehler("setfacl is missing; install the package acl".into())
        );
        assert_eq!(ausgang(Some(1), "boom\n\n"), Ausgang::Fehler("boom".into()));
        assert_eq!(ausgang(Some(3), ""), Ausgang::Fehler("exit 3".into()));
        assert_eq!(ausgang(None, ""), Ausgang::Fehler("killed".into()));
    }

    #[test]
    fn a_file_the_user_can_change_is_never_handed_to_pkexec() {
        let dir = std::env::temp_dir().join(format!("nurvoice-rechte-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let eigen = dir.join(HELFER);
        std::fs::write(&eigen, "#!/bin/sh\n").unwrap();
        // Run as root (a CI container), the user's file is root's own.
        if std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&eigen).unwrap()) == 0 {
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        assert!(!nur_root(&eigen), "a file of the user counts as root's");
        assert_eq!(system_datei(&[eigen.to_str().unwrap()]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The built-in helper as bash gets it: one function, read completely
    /// before it runs, with the caller's arguments and its own error prefix.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_built_in_helper_runs_from_standard_input() {
        use std::io::Write;
        use std::process::Stdio;
        let Some(bash) = bash() else { return };
        let lauf = |args: &[&str]| {
            let mut k = Command::new(&bash)
                .args(["-s", "--"])
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            k.stdin.take().unwrap().write_all(eingabe().as_bytes()).unwrap();
            k.wait_with_output().unwrap()
        };
        // stops at the helper's own checks, long before anything needs root
        let o = lauf(&[]);
        assert_eq!(ausgang(o.status.code(), &String::from_utf8_lossy(&o.stderr)), Ausgang::Fehler("usage: nurvoice-keyboard-access USER".into()));
        let o = lauf(&["no user; id"]);
        assert_eq!(ausgang(o.status.code(), &String::from_utf8_lossy(&o.stderr)), Ausgang::Fehler("not a user name: no user; id".into()));
        assert!(o.stdout.is_empty());
    }
}
