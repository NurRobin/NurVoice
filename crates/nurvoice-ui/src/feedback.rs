//! The settings page "feedback" (ui/feedback.slint): a problem or an idea,
//! typed or dictated into the field, sent through the person's own mail
//! program to [`ADRESSE`] or saved as a file. The app sends nothing itself:
//! the mail program shows the message and sends it only when told to.
//!
//! For a problem the diagnostics bundle of the service (no audio, no
//! transcripts, no keys) can go along. A mailto link cannot carry a file, so
//! on Linux `xdg-email --attach` is tried first (Thunderbird and others take
//! it); otherwise the folder with the bundle opens next to the mail.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::paths;
use slint::ComponentHandle;

use crate::dienst::DIENST;
use crate::{AppWindow, Feedback};

pub const ADRESSE: &str = "feedback@nurrobin.de";

/// What the message is about; the subject starts with the tag so the inbox
/// can sort it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Art {
    Problem,
    Idee,
}

impl Art {
    fn von(i: i32) -> Self {
        if i == 0 { Art::Problem } else { Art::Idee }
    }
    fn tag(self) -> &'static str {
        match self {
            Art::Problem => "bug",
            Art::Idee => "feedback",
        }
    }
}

/// Version, system and desktop: what a reader needs before anything else.
fn system() -> String {
    let os = std::env::consts::OS;
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    let sitzung = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let art = match crate::update::art() {
        crate::update::Art::Setup => "windows setup",
        crate::update::Art::AppImage(_) => "appimage",
        crate::update::Art::Deb => "deb",
        crate::update::Art::Arch => "arch package",
        crate::update::Art::Quelle => "source",
    };
    let mut teile = vec![format!("NurVoice {}", nurvoice_base::VERSION), os.to_string()];
    let ds = [desktop.as_str(), sitzung.as_str()].iter().filter(|t| !t.is_empty()).copied().collect::<Vec<_>>().join(" ");
    if !ds.is_empty() {
        teile.push(ds);
    }
    teile.push(art.to_string());
    teile.join(", ")
}

/// Subject line: the tag, the version and the first words of the text.
fn betreff(art: Art, text: &str) -> String {
    let erste: String = text.split_whitespace().take(8).collect::<Vec<_>>().join(" ");
    let erste = if erste.chars().count() > 60 { format!("{}…", erste.chars().take(60).collect::<String>()) } else { erste };
    format!("[NurVoice {}] {} {}", art.tag(), nurvoice_base::VERSION, erste).trim_end().to_string()
}

/// The text, then the facts under a separator.
fn inhalt(text: &str, system: &str, beilage: Option<&Path>) -> String {
    let mut s = format!("{}\n\n--\n{system}\n", text.trim());
    if let Some(p) = beilage {
        s.push_str(&format!("diagnostics: {}\n", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    }
    s
}

/// Percent-encoding for a mailto query: everything but the unreserved
/// characters of RFC 3986, line breaks as CRLF (RFC 6068).
fn kodiert(s: &str) -> String {
    let mut out = String::new();
    for b in s.replace("\r\n", "\n").replace('\n', "\r\n").bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn mailto(betreff: &str, inhalt: &str) -> String {
    format!("mailto:{ADRESSE}?subject={}&body={}", kodiert(betreff), kodiert(inhalt))
}

/// The mail program with the message, the bundle attached where it can be.
/// True when the attachment went along.
fn mail_oeffnen(betreff: &str, inhalt: &str, beilage: Option<&Path>) -> bool {
    if cfg!(target_os = "linux")
        && let Some(p) = beilage
    {
        let ok = Command::new("xdg-email")
            .args(["--utf8", "--subject", betreff, "--body", inhalt, "--attach"])
            .arg(p)
            .arg(ADRESSE)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return true;
        }
    }
    crate::daten::oeffnen(&mailto(betreff, inhalt));
    false
}

/// Where saved reports go.
fn ordner() -> PathBuf {
    paths::data_root().join("feedback")
}

fn stempel() -> String {
    let off = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let t = time::OffsetDateTime::now_utc().to_offset(off);
    format!("{:04}-{:02}-{:02} {:02}{:02}{:02}", t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second())
}

/// The report as a text file, with the bundle copied next to it.
fn speichern_in(dir: &Path, betreff: &str, inhalt: &str, beilage: Option<&Path>) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let datei = dir.join(format!("feedback {}.txt", stempel()));
    std::fs::write(&datei, format!("To: {ADRESSE}\nSubject: {betreff}\n\n{inhalt}"))?;
    if let Some(p) = beilage
        && let Some(name) = p.file_name()
    {
        std::fs::copy(p, dir.join(name))?;
    }
    Ok(datei)
}

/// Fills what the page shows besides the text: the line of what goes along.
pub fn zeichnen(ui: &AppWindow) {
    ui.global::<Feedback>().set_mit(trf("your text, {system}", &[("system", &system())]).into());
}

/// The dictation shortcut as words for the hint under the field; "" when it is off.
pub fn kuerzel(ui: &AppWindow, worte: Option<String>) {
    ui.global::<Feedback>().set_kuerzel(worte.unwrap_or_default().into());
}

/// Whether the service answers (the bundle needs it).
pub fn status(ui: &AppWindow, status: Option<&nurvoice_base::ipc::StatusInfo>) {
    ui.global::<Feedback>().set_dienst(status.is_some());
}

/// Makes the bundle when asked for and possible, then runs `weiter` on the UI thread.
fn mit_beilage(ui: &AppWindow, weiter: impl FnOnce(&AppWindow, Option<PathBuf>, Option<String>) + Send + 'static) {
    let f = ui.global::<Feedback>();
    let will = Art::von(f.get_art()) == Art::Problem && f.get_diagnose() && f.get_dienst();
    f.set_laeuft(true);
    f.set_hinweis("".into());
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let (pfad, fehler) = if will {
            match DIENST.diagnose() {
                Ok(i) => (Some(PathBuf::from(i.path)), None),
                Err(e) => (None, Some(e.to_string())),
            }
        } else {
            (None, None)
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<Feedback>().set_laeuft(false);
                weiter(&ui, pfad, fehler);
            }
        });
    });
}

fn hinweis(ui: &AppWindow, text: String, fehler: bool) {
    let f = ui.global::<Feedback>();
    f.set_hinweis(text.into());
    f.set_fehler(fehler);
}

fn nachricht(ui: &AppWindow, beilage: Option<&Path>) -> String {
    let f = ui.global::<Feedback>();
    let mut body = inhalt(&f.get_text(), &system(), beilage);
    if Art::von(f.get_art()) == Art::Problem && f.get_mit_verlauf() {
        body.push_str(&f.get_verlauf());
    }
    body
}

fn senden(ui: &AppWindow) {
    mit_beilage(ui, |ui, beilage, fehler| {
        let f = ui.global::<Feedback>();
        let art = Art::von(f.get_art());
        let text = f.get_text().to_string();
        let b = betreff(art, &text);
        let i = nachricht(ui, beilage.as_deref());
        let angehaengt = mail_oeffnen(&b, &i, beilage.as_deref());
        match (beilage, fehler) {
            (Some(p), _) if !angehaengt => {
                if let Some(dir) = p.parent() {
                    f.set_ordner(dir.to_string_lossy().to_string().into());
                    crate::daten::zeigen(dir);
                }
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                hinweis(ui, trf("the mail is open. please attach {file} from the folder that opened.", &[("file", &name)]), false);
            }
            (_, Some(e)) => hinweis(ui, trf("the mail is open, without the diagnostics bundle: {error}", &[("error", &e)]), true),
            _ => hinweis(ui, tr("the mail is open in your mail program. thanks!").into(), false),
        }
    });
}

fn speichern(ui: &AppWindow) {
    mit_beilage(ui, |ui, beilage, fehler| {
        let f = ui.global::<Feedback>();
        let art = Art::von(f.get_art());
        let text = f.get_text().to_string();
        let b = betreff(art, &text);
        let i = nachricht(ui, beilage.as_deref());
        let dir = ordner();
        match speichern_in(&dir, &b, &i, beilage.as_deref()) {
            Ok(datei) => {
                f.set_ordner(dir.to_string_lossy().to_string().into());
                let name = datei.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut t = trf("saved as {file}. send it to {address} when you like.", &[("file", &name), ("address", &ADRESSE)]);
                if let Some(e) = fehler {
                    t = format!("{t} {}", trf("without the diagnostics bundle: {error}", &[("error", &e)]));
                }
                hinweis(ui, t, false);
            }
            Err(e) => hinweis(ui, trf("could not save: {error}", &[("error", &e)]), true),
        }
    });
}

/// Binds the page's callbacks.
pub fn verbinden(ui: &AppWindow) {
    zeichnen(ui);
    let f = ui.global::<Feedback>();
    {
        let w = ui.as_weak();
        f.on_laden(move || {
            let Some(ui) = w.upgrade() else { return };
            ui.global::<Feedback>().set_mit_verlauf(false);
            ui.global::<Feedback>().set_verlauf("".into());
            let w = ui.as_weak();
            std::thread::spawn(move || {
                let Ok(rows) = DIENST.seite(1, None, None) else { return };
                let Some(row) = rows.first() else { return };
                let Ok(timeline) = DIENST.verlauf(row.id) else { return };
                let text = crate::verlauf::feedback(&timeline);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() { ui.global::<Feedback>().set_verlauf(text.into()); }
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        f.on_senden(move || {
            if let Some(ui) = w.upgrade() {
                senden(&ui);
            }
        });
    }
    {
        let w = ui.as_weak();
        f.on_speichern(move || {
            if let Some(ui) = w.upgrade() {
                speichern(&ui);
            }
        });
    }
    {
        let w = ui.as_weak();
        f.on_ordner_oeffnen(move || {
            if let Some(ui) = w.upgrade() {
                let d = ui.global::<Feedback>().get_ordner().to_string();
                if !d.is_empty() {
                    crate::daten::zeigen(Path::new(&d));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_subject_carries_tag_version_and_the_first_words() {
        let b = betreff(Art::Problem, "the memo stops after\na second when I tap twice, every time since yesterday");
        assert!(b.starts_with(&format!("[NurVoice bug] {} the memo stops", nurvoice_base::VERSION)), "{b}");
        assert!(!b.contains('\n'));
        assert!(betreff(Art::Idee, "").starts_with("[NurVoice feedback]"));
    }

    #[test]
    fn mailto_encodes_everything_but_unreserved_characters() {
        let m = mailto("[NurVoice bug] ä & b", "zeile 1\nzeile 2 100%");
        assert!(m.starts_with("mailto:feedback@nurrobin.de?subject=%5BNurVoice%20bug%5D%20%C3%A4%20%26%20b&body="), "{m}");
        assert!(m.ends_with("zeile%201%0D%0Azeile%202%20100%25"), "{m}");
    }

    #[test]
    fn the_body_has_the_facts_under_a_separator() {
        let i = inhalt("  text  ", "NurVoice 0.1.0, linux", Some(Path::new("/tmp/x/nurvoice-diagnose.zip")));
        assert_eq!(i, "text\n\n--\nNurVoice 0.1.0, linux\ndiagnostics: nurvoice-diagnose.zip\n");
    }

    #[test]
    fn a_saved_report_keeps_the_bundle_next_to_it() {
        let dir = std::env::temp_dir().join(format!("nv-feedback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let zip = std::env::temp_dir().join(format!("nv-feedback-{}.zip", std::process::id()));
        std::fs::write(&zip, b"zip").unwrap();
        let datei = speichern_in(&dir, "s", "b", Some(&zip)).unwrap();
        assert!(std::fs::read_to_string(&datei).unwrap().starts_with("To: feedback@nurrobin.de\nSubject: s\n\nb"));
        assert!(dir.join(zip.file_name().unwrap()).exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&zip);
    }
}
