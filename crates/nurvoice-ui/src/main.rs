//! The NurVoice app (Slint, Panel look). Recordings and transcripts come from
//! nurvoiced over its IPC socket (`dienst`), which also transcribes on request;
//! audio plays from the archive through the app's own output (`sound`), copies
//! go to the clipboard of the platform crate. Notes
//! live only as long as the window. NV_DEMO=1 adds a few marked examples for
//! what the daemon does not deliver yet (titles, tags, overviews, notes).
//!
//! Words: schnipsel = push-to-talk into the clipboard, memo =
//! toggled recording, gespräch = meeting, aufnahmen = memos and gespräche,
//! notiz = own text, either attached to one recording or free (kind "notiz")
//! with quotes from any transcript.

// a GUI program on Windows: no console window opens next to the app
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod assistent;
mod daten;
mod feedback;
mod fenster;
mod dienst;
mod eigenes;
mod geraete;
mod gespraech;
mod ki;
mod kuerzel;
mod lizenzen;
mod modelle;
mod rechte;
mod settings;
mod sound;
mod update;
mod verlauf;
#[cfg(test)]
mod uebersetzung;

use dienst::DIENST;
use nurvoice_base::ai::Summary;
use nurvoice_base::chord::Target;
use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::ipc::MicTestResult;

use slint::{Model as _, ModelRc, SharedString, Timer, TimerMode, VecModel};
use time::{OffsetDateTime, UtcOffset};

slint::include_modules!();

#[derive(Clone)]
struct Version {
    /// the daemon's transcript id; 0 for examples
    id: i64,
    model: String,
    beam: Option<u32>,
    ms: u64,
    text: Option<String>,
}

impl From<dienst::Transkript> for Version {
    fn from(t: dienst::Transkript) -> Self {
        Version { id: t.id, model: t.modell(), beam: t.beam(), ms: t.elapsed_ms.max(0) as u64, text: Some(t.text) }
    }
}

#[derive(Clone)]
struct Rec {
    id: i64,
    kind: String,
    created: i64,
    duration_ms: u64,
    status: String,
    /// the whole shown text; for a recording from the daemon only once it
    /// was opened (the list gets `vorschau`)
    text: Option<String>,
    /// the start of the shown text, as the daemon's brief rows carry it
    vorschau: Option<String>,
    /// the daemon's id of the transcript version shown
    gezeigt: Option<i64>,
    /// transcription runs, oldest first; loaded from the daemon when opened
    versions: Vec<Version>,
    peaks: Vec<f32>,
    tags: Vec<String>,
    title: Option<String>,
    /// AI überblick, action items and open questions
    notizen: Option<Summary>,
    /// the daemon's ai_status: "off", "queued", "running", "done", "failed"
    ki_status: Option<String>,
    ki_fehler: Option<String>,
    demo: bool,
    /// index into `versions` of the fassung shown; None = the newest
    aktuell: Option<usize>,
    /// the daemon's row this came from; None for notes and examples
    quelle: Option<dienst::Aufnahme>,
}

impl From<dienst::Aufnahme> for Rec {
    fn from(a: dienst::Aufnahme) -> Self {
        Rec {
            id: a.id,
            kind: a.kind.clone(),
            created: a.created_at,
            duration_ms: a.duration_ms.max(0) as u64,
            status: a.status.clone(),
            text: a.text.clone(),
            vorschau: a.preview.clone(),
            gezeigt: a.shown_transcript,
            versions: vec![],
            peaks: vec![],
            tags: a.tags.clone(),
            title: a.title.clone(),
            notizen: a.summary.clone(),
            ki_status: a.ai_status.clone(),
            ki_fehler: a.ai_error.clone(),
            demo: false,
            aktuell: None,
            quelle: Some(a),
        }
    }
}

impl Rec {
    /// What the list shows of the text: the whole text when loaded, else the preview.
    fn zeile(&self) -> Option<&str> {
        self.text.as_deref().or(self.vorschau.as_deref())
    }
    fn hat_text(&self) -> bool {
        self.zeile().is_some()
    }
}

/// How many recordings one page of the list asks the daemon for.
const LISTE_SEITE: u32 = 200;
/// The most rows a comparison after a reconnect asks for at once.
const ABGLEICH_MAX: usize = 10_000;
/// Hits a search asks the daemon for.
const TREFFER: u32 = 500;
/// The list loads the next page when a filter shows fewer rows than this.
const MINDESTENS: usize = 40;

/// The event stream from the daemon.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Abo {
    /// not connected yet
    Offen,
    /// events arrive; nothing is asked in intervals
    Aktiv,
    /// the connection broke; the stream thread reconnects
    Getrennt,
    /// a daemon from before events: ask in intervals as before
    Alt,
}

/// Free notes share the list machinery with recordings; their ids start here.
const NOTIZ_ID: i64 = 1_000_000;

/// The title a row shows next to its first line: an AI title, or a note's
/// own one. A title made of the first words (no AI, or AI failed) would only
/// repeat the line, so the row shows the line alone.
fn listen_titel(r: &Rec) -> Option<String> {
    let t = r.title.as_deref().map(str::trim).filter(|t| !t.is_empty())?;
    if r.kind == "notiz" {
        return Some(t.to_string());
    }
    let anfang = t.trim_end_matches('…').trim();
    let text = r.zeile().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.starts_with(anfang)).then(|| t.to_string())
}

/// The start of `t` for a question that names a recording: an untitled
/// recording's first line can be the whole transcript.
fn anriss(t: &str) -> String {
    const MAX: usize = 60;
    if t.chars().count() <= MAX {
        return t.to_string();
    }
    let kopf: String = t.chars().take(MAX).collect();
    let kopf = kopf.rsplit_once(' ').map_or(kopf.as_str(), |(k, _)| k);
    format!("{}…", kopf.trim_end_matches([',', '.', ';', ':']))
}

fn titel_aus(text: &str) -> Option<String> {
    let l = text.lines().find(|l| !l.trim().is_empty())?.trim();
    (!l.starts_with('>')).then(|| l.trim_start_matches('#').trim().to_string())
}

/// Marked examples for what the daemon does not deliver yet, with NV_DEMO=1.
fn beispiele() -> Vec<Rec> {
    if std::env::var_os("NV_DEMO").is_none() {
        return vec![];
    }
    let mut recs = Vec::new();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let peaks = |seed: u32| -> Vec<f32> {
        let mut x = seed;
        (0..96)
            .map(|i| {
                x = (x.wrapping_mul(9301) + 49297) % 233280;
                0.1 + 0.7 * ((i as f32 / 5.0 + seed as f32).sin().abs()) * (x as f32 / 233280.0)
            })
            .collect()
    };
    let v = |ms| vec![Version { id: 0, model: "ggml-large-v3-turbo-q8_0".into(), beam: Some(5), ms, text: None }];
    let leer = |id, kind: &str, created| Rec { id, kind: kind.into(), created, duration_ms: 0, status: "done".into(), text: None, versions: vec![], peaks: vec![], tags: vec![], title: None, notizen: None, ki_status: None, ki_fehler: None, demo: true, aktuell: None, quelle: None, vorschau: None, gezeigt: None };
    let liste_alt = tr("Idea for the shopping list, sort the items by the aisles in the supermarket and tick them off while shopping.\n\nalso the list should show who added something last.");
    let liste = tr("Idea for the shopping list: sort the items by the aisles in the supermarket and tick them off while shopping.\n\nAlso, the list should show who added something last.");
    let ui_notiz = tr("Decisions on the home page\n\n> Then let's keep it clearly structured, everything labelled, calm sections and exactly one accent colour.\n> — Direction for the home page, conversation\n\nExactly. One accent colour, nothing else.\n\n> The list shows who added something last.\n> — Sort the shopping list by aisle, memo\n\nGoes for the home page too: new things on top, with names.");
    recs.extend([
        Rec { id: -4, kind: "meeting".into(), created: now - 86400 - 3 * 3600, duration_ms: 47 * 60000 + 12000, status: "queued".into(), text: None, versions: vec![], peaks: peaks(3), tags: vec![tr("workshop").into()], title: None, notizen: None, ki_status: None, ki_fehler: None, demo: true, aktuell: None, quelle: None, vorschau: None, gezeigt: None },
        Rec { id: -3, kind: "memo".into(), created: now - 2 * 86400, duration_ms: 4 * 60000 + 31000, status: "done".into(), text: Some(liste.into()), versions: vec![Version { id: 0, model: "ggml-large-v3-turbo".into(), beam: Some(1), ms: 1400, text: Some(liste_alt.into()) }, Version { id: 0, model: "ggml-large-v3-turbo-q8_0".into(), beam: Some(5), ms: 2100, text: Some(liste.into()) }], peaks: peaks(7), tags: vec![tr("household").into(), tr("idea").into()], title: Some(tr("Sort the shopping list by aisle").into()), notizen: Some(Summary { overview: tr("The shopping list is sorted by the aisles in the supermarket; items can be ticked off while shopping.").into(), action_items: vec![tr("The list shows who added something last.").into()], open_questions: vec![] }), ki_status: Some("done".into()), ki_fehler: None, demo: true, aktuell: None, quelle: None, vorschau: None, gezeigt: None },
        Rec { id: -2, kind: "snippet".into(), created: now - 2 * 86400 - 600, duration_ms: 5200, status: "done".into(), text: Some(tr("Could you put the date for the test run into the project plan?").into()), versions: v(310), peaks: peaks(11), tags: vec![], title: None, notizen: None, ki_status: None, ki_fehler: None, demo: true, aktuell: None, quelle: None, vorschau: None, gezeigt: None },
        Rec { id: -1, kind: "meeting".into(), created: now - 4 * 86400, duration_ms: 32 * 60000, status: "done".into(), text: Some(tr("[00:04] Sam: Okay, then let's tackle the home page. The three drafts all look the same, just coloured differently.\n\n[00:11] Mira: Then let's keep it clearly structured, everything labelled, calm sections and exactly one accent colour.\n\n[00:19] Sam: And the news sits on top, one click opens the whole post.").into()), versions: v(14200), peaks: peaks(13), tags: vec![tr("website").into(), tr("draft").into()], title: Some(tr("Direction for the home page").into()), notizen: None, ki_status: None, ki_fehler: None, demo: true, aktuell: None, quelle: None, vorschau: None, gezeigt: None },
        Rec { text: Some(ui_notiz.into()), title: titel_aus(ui_notiz), tags: vec![tr("website").into()], ..leer(NOTIZ_ID + 1, "notiz", now - 3600) },
    ]);
    recs
}

const SORT: [&str; 3] = ["neu", "alt", "lang"];

/// The label of `SORT[i]`.
fn sort_text(i: usize) -> &'static str {
    match SORT[i] {
        "neu" => tr("NEWEST FIRST"),
        "alt" => tr("OLDEST FIRST"),
        _ => tr("LONGEST FIRST"),
    }
}

/// A decimal number as the interface language writes it ("1,5" in German).
fn dezimal(s: String) -> String {
    nurvoice_base::i18n::decimal(s)
}

struct State {
    recs: Vec<Rec>,
    off: UtcOffset,
    bereich: String,
    query: String,
    tag: String,
    sort: usize,
    markiert: Option<i64>,
    offen: Option<i64>,
    /// notes attached to one recording
    notizen: HashMap<i64, String>,
    naechste_notiz: i64,
    spiel: Option<(i64, Instant, Option<nurvoice_platform::sound::Playback>)>,
    timer: Timer,
    toast: Timer,
    /// new fassungen asked for: recording id -> fassungen before the request
    angefordert: HashMap<i64, usize>,
    /// sharing asked for and not answered yet: recording id -> shared
    freigaben: HashMap<i64, bool>,
    /// the next comparison of the list with the daemon's (single shot); only
    /// for a daemon without events
    abgleich: Timer,
    abgleich_laeuft: bool,
    abo: Abo,
    /// the oldest daemon row loaded: the next page starts after it
    vor: Option<(i64, i64)>,
    /// every daemon row is loaded
    alles_da: bool,
    seite_laeuft: bool,
    /// the daemon's hits for a search (the query and the ids): it searches
    /// whole texts, the list has only previews
    treffer: Option<(String, HashSet<i64>)>,
    katalog: nurvoice_models::Catalog,
    modelle_dir: PathBuf,
    /// installed speech models for NEUE FASSUNG (label, catalog id or path)
    wahl: Vec<(String, String)>,
    /// the entry of `wahl` the service uses now
    wahl_aktiv: Option<usize>,
}

impl State {
    fn local(&self, ts: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(ts).unwrap().to_offset(self.off)
    }
    /// The day of `ts` and how many days back from today it is.
    fn tag_von(&self, ts: i64) -> (nurvoice_base::datetime::Day, i64, i32) {
        let d = self.local(ts).date();
        let heute = OffsetDateTime::now_utc().to_offset(self.off).date();
        let day = nurvoice_base::datetime::Day {
            year: d.year(),
            month: u8::from(d.month()),
            day: d.day(),
            weekday: d.weekday().number_days_from_monday(),
        };
        (day, (heute - d).whole_days(), heute.year())
    }
    /// A day's heading in the list: "today", "friday, november 14".
    fn tag(&self, ts: i64) -> String {
        let (d, vor, jahr) = self.tag_von(ts);
        nurvoice_base::datetime::heading(d, vor, jahr)
    }
    /// "nov 14" or "14. nov."; "today" and "yesterday" as words.
    fn kurz_tag(&self, ts: i64) -> String {
        let (d, vor, jahr) = self.tag_von(ts);
        nurvoice_base::datetime::short_date(d, vor, jahr)
    }
    fn uhr(&self, ts: i64) -> String {
        let t = self.local(ts);
        nurvoice_base::datetime::time(t.hour(), t.minute())
    }
    /// "nov 14, 3:05 pm", "14. nov., 15:05", "today, 15:05".
    fn wann(&self, ts: i64) -> String {
        let (d, vor, jahr) = self.tag_von(ts);
        let t = self.local(ts);
        nurvoice_base::datetime::date_time(d, vor, jahr, t.hour(), t.minute())
    }
    fn sichtbar(&self) -> Vec<&Rec> {
        let q = self.query.to_lowercase();
        let mut v: Vec<&Rec> = self
            .recs
            .iter()
            .filter(|r| bereich_von(&r.kind) == self.bereich)
            .filter(|r| self.tag.is_empty() || r.tags.contains(&self.tag))
            .filter(|r| {
                q.is_empty()
                    || r.zeile().unwrap_or("").to_lowercase().contains(&q)
                    || r.title.as_deref().unwrap_or("").to_lowercase().contains(&q)
                    || r.tags.iter().any(|t| t.contains(&q))
                    || (r.quelle.is_some() && self.treffer.as_ref().is_some_and(|(t, ids)| *t == self.query && ids.contains(&r.id)))
            })
            .collect();
        match SORT[self.sort] {
            "neu" => v.sort_by_key(|r| -r.created),
            "alt" => v.sort_by_key(|r| r.created),
            _ => v.sort_by_key(|r| std::cmp::Reverse(r.duration_ms)),
        }
        v
    }
    /// The daemon still works on something shown here: worth asking soon.
    fn wartet(&self) -> bool {
        !self.angefordert.is_empty()
            || self.recs.iter().any(|r| {
                r.quelle.is_some()
                    && (matches!(r.status.as_str(), "queued" | "transcribing")
                        || matches!(r.ki_status.as_deref(), Some("queued" | "running")))
            })
    }
    /// the free note edited last, other than the open one
    fn letzte_notiz(&self) -> Option<&Rec> {
        self.recs.iter().filter(|r| r.kind == "notiz" && Some(r.id) != self.offen).max_by_key(|r| r.created)
    }
}

fn bereich_von(kind: &str) -> &'static str {
    match kind {
        "snippet" => "schnipsel",
        "notiz" => "notizen",
        _ => "aufnahmen",
    }
}

fn dauer(ms: u64) -> String {
    let s = (ms + 500) / 1000;
    if s < 60 { format!("{s} s") } else { format!("{}:{:02}", s / 60, s % 60) }
}
fn mmss(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}", s / 60, s % 60)
}
fn kind_wort(k: &str) -> &'static str {
    match k {
        "snippet" => tr("snippet"),
        "memo" => tr("memo"),
        "notiz" => tr("note"),
        _ => tr("conversation"),
    }
}

thread_local!(static LISTE: Rc<VecModel<Zeile>> = Rc::new(VecModel::default()));

/// The list's rows into the window. The same number of rows changes them in
/// place, so a row keeps its element: a new row that slides in is not cut
/// short by the next change (its status a moment later).
fn zeilen_setzen(ui: &AppWindow, zeilen: Vec<Zeile>) {
    LISTE.with(|m| {
        if m.row_count() == zeilen.len() {
            for (i, z) in zeilen.into_iter().enumerate() {
                if m.row_data(i).as_ref() != Some(&z) {
                    m.set_row_data(i, z);
                }
            }
        } else {
            m.set_vec(zeilen);
        }
    });
    thread_local!(static GESETZT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !GESETZT.with(|g| g.replace(true)) {
        ui.set_zeilen(LISTE.with(|m| ModelRc::from(m.clone())));
    }
}

/// Rows a list drawing marks as new: daemon recordings not in the list the
/// time before and made in the last two minutes (a page of older rows loaded
/// while scrolling is not new). None before the first drawing.
fn neue_zeilen(s: &State) -> HashSet<i64> {
    thread_local!(static BEKANNT: RefCell<Option<HashSet<i64>>> = const { RefCell::new(None) });
    let jetzt = OffsetDateTime::now_utc().unix_timestamp();
    let ids: HashSet<i64> = s.recs.iter().filter(|r| r.quelle.is_some()).map(|r| r.id).collect();
    let vorher = BEKANNT.with(|b| b.replace(Some(ids)));
    let Some(vorher) = vorher else { return HashSet::new() };
    s.recs
        .iter()
        .filter(|r| r.quelle.is_some() && !vorher.contains(&r.id) && jetzt - r.created < 120)
        .map(|r| r.id)
        .collect()
}

fn zeichne_liste(ui: &AppWindow, s: &State) {
    let gruppieren = SORT[s.sort] != "lang";
    let neu = neue_zeilen(s);
    let mut zeilen = Vec::new();
    let mut letzter = String::new();
    for r in s.sichtbar() {
        if gruppieren {
            let t = s.tag(r.created);
            if t != letzter {
                zeilen.push(Zeile { kopf: true, text: t.to_uppercase().into(), ..Default::default() });
                letzter = t;
            }
        }
        let text = r.zeile().unwrap_or("");
        let mut marken: Vec<String> = Vec::new();
        let (erste, rechts) = if r.kind == "notiz" {
            // a free note: title is its first line, the row shows the next own (unquoted) line
            let eigene = text.lines().skip(1).find(|l| !l.trim().is_empty() && !l.starts_with('>')).unwrap_or("");
            let zitate = text.lines().filter(|l| l.starts_with("> — ")).count();
            if zitate > 0 {
                marken.push(if zitate == 1 { tr("1 quote").to_string() } else { trf("{n} quotes", &[("n", &zitate)]) });
            }
            (eigene.to_string(), format!("{} w", text.split_whitespace().count()))
        } else {
            if r.kind == "meeting" {
                marken.push(tr("conversation").into());
            }
            if s.notizen.contains_key(&r.id) {
                marken.push(tr("note").into());
            }
            if r.ki_status.as_deref() == Some("failed") {
                marken.push(tr("ai error").into());
            }
            (text.lines().next().unwrap_or("").to_string(), dauer(r.duration_ms))
        };
        marken.extend(r.tags.iter().map(|t| format!("#{t}")));
        zeilen.push(Zeile {
            kopf: false,
            text: SharedString::default(),
            id: r.id as i32,
            uhr: if gruppieren { s.uhr(r.created) } else { s.kurz_tag(r.created) }.into(),
            titel: listen_titel(r).unwrap_or_default().into(),
            satz: if r.hat_text() { erste.into() } else { tr("no text yet.").into() },
            marken: marken.join(" ").into(),
            rechts: rechts.into(),
            wartet: r.status == "queued",
            erkennt: r.status == "transcribing",
            leer: !r.hat_text(),
            markiert: Some(r.id) == s.markiert,
            neu: neu.contains(&r.id),
            loeschbar: r.quelle.is_some(),
            geteilt: geteilt(r),
            teilbar: r.quelle.as_ref().and_then(|q| q.share.as_ref()).is_some_and(|f| f.editable),
            von: von(r).into(),
        });
    }
    let gezeigt = zeilen.iter().filter(|z| !z.kopf).count();
    // too few rows for this filter, or an order that needs every row: the next page
    if !s.alles_da && !s.seite_laeuft && s.abo != Abo::Alt && (gezeigt < MINDESTENS || SORT[s.sort] != "neu") {
        let w = ui.as_weak();
        Timer::single_shot(Duration::ZERO, move || {
            if let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) {
                mehr_laden(&ui, &s);
            }
        });
    }
    zeilen_setzen(ui, zeilen);
    let mut tags: Vec<String> = s
        .recs
        .iter()
        .filter(|r| bereich_von(&r.kind) == s.bereich)
        .flat_map(|r| r.tags.clone())
        .collect();
    tags.sort();
    tags.dedup();
    ui.set_tags(ModelRc::new(VecModel::from(tags.into_iter().map(SharedString::from).collect::<Vec<_>>())));
    ui.set_tag_filter(s.tag.clone().into());
    ui.set_sort_text(sort_text(s.sort).into());
    ui.set_bereich(s.bereich.clone().into());
    ui.set_wartend(s.recs.iter().filter(|r| r.status == "queued").count() as i32);
}

/// Whether the other own devices get `r`: 1 yes, 0 no, -1 not known.
fn geteilt(r: &Rec) -> i32 {
    r.quelle.as_ref().and_then(|q| q.share.as_ref()?.shared).map_or(-1, i32::from)
}

/// The other device `r` was made on; "" for this one, or not known.
fn von(r: &Rec) -> String {
    let Some(f) = r.quelle.as_ref().and_then(|q| q.share.as_ref()).filter(|f| !f.made_here) else { return String::new() };
    f.origin.as_deref().and_then(geraete::name_von).or_else(|| f.origin_name.clone()).unwrap_or_default()
}

/// Bars of the player: at most this many, so each one is as wide as the
/// bars of the level track and the pill.
const PLAYER_BALKEN: usize = 64;

/// `peaks` in at most `n` bars, each the loudest of its stretch.
fn balken(peaks: &[f32], n: usize) -> Vec<f32> {
    if peaks.len() <= n {
        return peaks.to_vec();
    }
    (0..n).map(|i| peaks[i * peaks.len() / n..(i + 1) * peaks.len() / n].iter().copied().fold(0.0, f32::max)).collect()
}

/// The sharing of the open recording.
fn zeichne_freigabe(ui: &AppWindow, s: &State) {
    let Some(r) = s.offen.and_then(|id| s.recs.iter().find(|r| r.id == id)) else { return };
    ui.set_d_geteilt(geteilt(r));
    ui.set_d_teilbar(r.quelle.as_ref().and_then(|q| q.share.as_ref()).is_some_and(|f| f.editable));
    ui.set_d_von(von(r).into());
    ui.set_d_freigabe_wartet(s.freigaben.get(&r.id).map_or(-1, |an| i32::from(*an)));
}

fn zeichne_blatt(ui: &AppWindow, s: &State) {
    let Some(id) = s.offen else { return };
    let rows = s.sichtbar();
    if rows.is_empty() {
        return;
    }
    let i = rows.iter().position(|r| r.id == id).unwrap_or(0);
    let r = rows[i];
    let wann = s.wann(r.created).to_uppercase();
    let mut meta = if r.kind == "notiz" {
        vec![tr("NOTE").into(), trf("EDITED {when}", &[("when", &wann)])]
    } else {
        vec![kind_wort(&r.kind).to_uppercase(), wann, dauer(r.duration_ms).to_uppercase()]
    };
    if r.demo {
        meta.push(tr("EXAMPLE").into());
    }
    ui.set_d_meta(meta.join("   /   ").into());
    ui.set_d_art(r.kind.clone().into());
    ui.set_d_loeschbar(r.quelle.is_some());
    ui.set_d_id(r.id as i32);
    zeichne_freigabe(ui, s);
    ui.set_d_zeige_titel(r.kind == "memo" || r.kind == "meeting");
    ui.set_d_ohne_titel(r.title.is_none());
    ui.set_d_titel(r.title.clone().unwrap_or_else(|| tr("untitled.").into()).into());
    ui.set_d_tags(r.tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join("  ").into());
    ui.set_d_tags_roh(r.tags.join(" ").into());
    // another recording drawn: an open tags field belonged to the last one
    thread_local!(static GEZEICHNET: std::cell::Cell<i64> = const { std::cell::Cell::new(i64::MIN) });
    if GEZEICHNET.with(|g| g.replace(r.id)) != r.id {
        ui.set_d_tags_offen(false);
    }
    let notiz_datei = r.quelle.as_ref().and_then(|q| q.note.clone()).unwrap_or_default();
    ui.set_d_notiz_datei(notiz_datei.into());
    ui.set_d_behaltbar(r.quelle.is_some() && r.kind == "snippet" && daten::notizordner_an());
    ui.set_d_text(
        r.text
            .clone()
            .or_else(|| r.vorschau.clone())
            .unwrap_or_else(|| {
                match r.status.as_str() {
                    "failed" => tr("transcription failed."),
                    "transcribing" => tr("transcribing …"),
                    _ => tr("not transcribed yet."),
                }
                .into()
            })
            .into(),
    );
    let sprecher = match (&r.kind[..], &r.text) {
        ("meeting", Some(t)) => gespraech::zeilen(t, r.quelle.as_ref().and_then(|q| q.meeting.as_ref())),
        _ => vec![],
    };
    ui.set_d_zeilen(ModelRc::new(VecModel::from(sprecher)));
    let (stimmen, stimmen_hinweis) = match (&r.kind[..], r.quelle.as_ref().and_then(|q| q.meeting.as_ref())) {
        ("meeting", Some(info)) if r.status == "done" => gespraech::stimmen(info, gespraech::spielt(r.id), gespraech::modell_da()),
        _ => (vec![], String::new()),
    };
    ui.global::<Gespraech>().set_stimmen(ModelRc::new(VecModel::from(stimmen)));
    ui.global::<Gespraech>().set_stimmen_hinweis(stimmen_hinweis.into());
    let (aktion, frei, neu) = transkribier_knopf(r, &s.angefordert);
    ui.set_d_neue_fassung(neu);
    ui.set_d_transkribieren(aktion.into());
    ui.set_d_transkribieren_frei(frei);
    zeichne_ki(ui, r);
    let notiz = if r.kind == "notiz" { r.text.clone() } else { s.notizen.get(&id).cloned() };
    ui.set_d_notiz(notiz.unwrap_or_default().into());
    ui.set_letzte_notiz(s.letzte_notiz().map(|n| n.title.clone().unwrap_or_else(|| tr("untitled").into())).unwrap_or_default().into());
    ui.set_d_index(format!("{} / {}", i + 1, rows.len()).into());
    ui.set_d_kann_vor(i > 0);
    ui.set_d_kann_nach(i + 1 < rows.len());
    let max = r.peaks.iter().cloned().fold(0.0f32, f32::max).max(1e-6);
    ui.set_d_peaks(ModelRc::new(VecModel::from(balken(&r.peaks, PLAYER_BALKEN).into_iter().map(|p| (p / max).max(0.07)).collect::<Vec<_>>())));
    ui.set_d_pos(0.0);
    ui.set_d_spielt(false);
    ui.set_d_zeit(mmss(r.duration_ms).into());
    let aktuell = r.aktuell.unwrap_or(r.versions.len().saturating_sub(1));
    let fassungen: Vec<Fassung> = r
        .versions
        .iter()
        .enumerate()
        .rev()
        .map(|(k, v)| {
            let (modell, familie) = modelle::modell_anzeige(&s.katalog, &s.modelle_dir, &v.model);
            // beam search exists only on the whisper path
            let beam = match (familie, v.beam) {
                (Some(nurvoice_models::Engine::Whisper) | None, Some(b)) => format!(" · beam {b}"),
                _ => String::new(),
            };
            Fassung {
                text: format!(
                    "{}{}",
                    trf("version {n} · {model}{beam} · {secs} s",
                        &[("n", &(k + 1)), ("model", &modell), ("beam", &beam), ("secs", &dezimal(format!("{:.2}", v.ms as f64 / 1000.0)))]
                    ),
                    if k == aktuell { tr(" · current") } else { "" }
                )
                .into(),
                aktiv: k == aktuell,
            }
        })
        .collect();
    ui.set_d_fassungen(ModelRc::new(VecModel::from(fassungen)));
}

/// Looks which speech models are installed, for NEUE FASSUNG, and preselects
/// the one the service uses.
fn modelle_auffrischen(ui: &AppWindow, st: &mut State) {
    st.wahl = modelle::waehlbar(&st.katalog, &st.modelle_dir);
    let aktiv = PathBuf::from(settings::Settings::load().model());
    st.wahl_aktiv = st.wahl.iter().position(|(_, wert)| {
        st.katalog.get(wert).map(|m| m.path_in(&st.modelle_dir)).unwrap_or_else(|| PathBuf::from(wert)) == aktiv
    });
    ui.set_d_modelle(strings(st.wahl.iter().map(|(l, _)| l.to_uppercase()).collect()));
    ui.set_d_modell(st.wahl_aktiv.map_or(-1, |i| i as i32));
}

/// Asks the daemon to show version `k` (transcript `tid`) of recording `id`;
/// the sheet follows when it answers.
fn fassung_beim_dienst(ui: &AppWindow, id: i64, tid: i64, k: usize) {
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.fassung_zeigen(id, tid);
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
            let mut st = s.borrow_mut();
            match r {
                Ok(()) => {
                    if let Some(r) = st.recs.iter_mut().find(|r| r.id == id) {
                        r.gezeigt = Some(tid);
                        r.aktuell = Some(k);
                        if let Some(t) = r.versions.get(k).and_then(|v| v.text.clone()) {
                            r.text = Some(t);
                        }
                    }
                    if st.offen == Some(id) {
                        zeichne_blatt(&ui, &st);
                    }
                    zeichne_liste(&ui, &st);
                    toast(&ui, &st, &trf("version {n} is current now.", &[("n", &(k + 1))]));
                }
                Err(e) => fehler(&ui, &st, &trf("service: {error}", &[("error", &e)])),
            }
        });
    });
}

/// "arbeit, #umzug idee" as tags: split at commas and blanks, `#` dropped.
fn tags_aus(text: &str) -> Vec<String> {
    nurvoice_base::vault::clean_tags(text.split([',', ' ', '\t']))
}

/// The überblick tab: AI status, overview, action items, open questions.
fn zeichne_ki(ui: &AppWindow, r: &Rec) {
    let n = r.notizen.as_ref();
    let status = r.ki_status.as_deref().unwrap_or("");
    ui.set_d_ki_status(status.into());
    ui.set_d_ki_fehler(r.ki_fehler.clone().unwrap_or_default().into());
    ui.set_d_ueberblick(n.map(|n| n.overview.clone()).unwrap_or_default().into());
    ui.set_d_aktionen(strings(n.map(|n| n.action_items.clone()).unwrap_or_default()));
    ui.set_d_fragen(strings(n.map(|n| n.open_questions.clone()).unwrap_or_default()));
    let ki_an = ki::aktiv();
    ui.set_d_ueberblick_leer(ueberblick_leer(status, ki_an, r.hat_text()).into());
    ui.set_d_ki_knopf(r.quelle.is_some() && r.kind != "snippet" && ki_an && r.hat_text());
    ui.set_d_ki_frei(!matches!(status, "queued" | "running"));
    ui.set_d_ki_sekunden(ki_laeuft_seit(r.id, status == "running"));
}

thread_local! {
    /// since when the AI notes of a recording run, as this app saw them start
    static KI_SEIT: RefCell<HashMap<i64, Instant>> = RefCell::new(HashMap::new());
}

/// Seconds the AI notes of `id` run; counted from when this app first saw
/// them running.
fn ki_laeuft_seit(id: i64, laeuft: bool) -> i32 {
    KI_SEIT.with(|k| {
        let mut k = k.borrow_mut();
        if !laeuft {
            k.remove(&id);
            return 0;
        }
        k.entry(id).or_insert_with(Instant::now).elapsed().as_secs() as i32
    })
}

/// What the überblick tab says while there is no overview.
fn ueberblick_leer(status: &str, ki_an: bool, hat_text: bool) -> &'static str {
    match status {
        _ if !hat_text => tr("not transcribed yet."),
        // the status line above says it
        "queued" | "running" | "failed" => "",
        "done" => tr("too short for a summary."),
        _ if ki_an => tr("no summary yet."),
        _ => tr("no summary: ai is off."),
    }
}

/// What a message at the bottom says: done (green), a hint (orange, goes by
/// itself) or an error (orange, stays until clicked or replaced).
#[derive(Clone, Copy, PartialEq)]
enum Art {
    Erledigt,
    Hinweis,
    Fehler,
}

fn melden(ui: &AppWindow, s: &State, text: &str, art: Art) {
    ui.set_toast_fehler(art != Art::Erledigt);
    ui.set_toast(text.to_uppercase().into());
    if art == Art::Fehler {
        s.toast.stop();
        return;
    }
    let w = ui.as_weak();
    s.toast.start(TimerMode::SingleShot, Duration::from_millis(1600), move || {
        if let Some(ui) = w.upgrade() {
            ui.set_toast("".into());
        }
    });
}

fn toast(ui: &AppWindow, s: &State, text: &str) {
    melden(ui, s, text, Art::Erledigt);
}

fn hinweis(ui: &AppWindow, s: &State, text: &str) {
    melden(ui, s, text, Art::Hinweis);
}

fn fehler(ui: &AppWindow, s: &State, text: &str) {
    melden(ui, s, text, Art::Fehler);
}

/// `fehler` from where the state is not at hand.
fn fehler_melden(ui: &AppWindow, text: &str) {
    if let Some((_, s)) = UI_STATE.with(|u| u.borrow().clone()) {
        fehler(ui, &s.borrow(), text);
    }
}

thread_local! {
    /// when the event stream of a running service broke (Unix seconds);
    /// None while connected, and when it never was
    static VERLOREN: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// What the top bar says while the service is not there: since when the
/// connection is gone, when it was there before; the time alone the same
/// day, the date with it later.
fn aus_text(verloren: Option<i64>) -> String {
    let Some(t) = verloren else { return tr("SERVICE OFF").into() };
    let off = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let dann = OffsetDateTime::from_unix_timestamp(t).unwrap_or(OffsetDateTime::UNIX_EPOCH).to_offset(off);
    let wann = if dann.date() == OffsetDateTime::now_utc().to_offset(off).date() {
        nurvoice_base::datetime::time(dann.hour(), dann.minute())
    } else {
        update::wann_text(t.max(0) as u64)
    };
    trf("RECONNECTING SINCE {time}", &[("time", &wann.to_uppercase())])
}

/// The service's state in the list's top bar.
fn kopf_zeigen(ui: &AppWindow, status: Option<&nurvoice_base::ipc::StatusInfo>) {
    gespraech::status(ui, status);
    geraete::status(ui, status);
    daten::status(ui, status);
    feedback::status(ui, status);
    let (zustand, mut text) = eigenes::kopf(status);
    if status.is_none() {
        text = aus_text(VERLOREN.with(|v| v.get()));
    }
    ui.set_dienst_zustand(zustand.into());
    ui.set_dienst_text(text.into());
    ui.set_e_modell_fehlt(status.is_some_and(|s| s.model_missing));
    ui.set_e_konfig_fehler(status.and_then(|s| s.config_error.clone()).unwrap_or_default().into());
    // The open service page follows the same events, including reconnects.
    let mut z = eigenes::zeile(status.is_some(), status.map(|s| &s.hotkeys));
    if status.is_some_and(|s| s.config_restricted) {
        z.oben = tr("RESTRICTED").into();
        z.hinweis = z.oben.clone();
        z.ok = false;
    } else if status.is_some_and(|s| s.model_missing) && z.ok {
        z.oben = tr("NO SPEECH MODEL").into();
        z.ok = false;
    }
    ui.set_e_dienst_an(status.is_some());
    ui.set_e_dienst(z.oben.into());
    ui.set_e_dienst_hinweis(z.hinweis.into());
    ui.set_e_dienst_ok(z.ok);
    // top bar, settings and assistant explain a missing permission alike
    let rechte = eigenes::rechte_fehlen(status);
    ui.set_e_rechte_fehlen(rechte);
    ui.global::<Assistent>().set_rechte_fehlen(rechte);
}

fn stop(ui: &AppWindow, s: &mut State) {
    if let Some((_, _, Some(p))) = s.spiel.take() {
        p.stop();
    }
    s.spiel = None;
    s.timer.stop();
    ui.set_d_spielt(false);
    ui.set_d_pos(0.0);
    if let Some(r) = s.offen.and_then(|id| s.recs.iter().find(|r| r.id == id)) {
        ui.set_d_zeit(mmss(r.duration_ms).into());
    }
}

fn merke_notiz(ui: &AppWindow, s: &mut State) {
    let Some(id) = s.offen else { return };
    let n = ui.get_d_notiz().to_string();
    if id >= NOTIZ_ID {
        let Some(i) = s.recs.iter().position(|r| r.id == id) else { return };
        if n.trim().is_empty() {
            s.recs.remove(i);
        } else if s.recs[i].text.as_deref() != Some(n.as_str()) {
            let r = &mut s.recs[i];
            r.title = titel_aus(&n);
            r.text = Some(n);
            r.created = OffsetDateTime::now_utc().unix_timestamp();
        }
    } else if n.is_empty() {
        s.notizen.remove(&id);
    } else {
        s.notizen.insert(id, n);
    }
}

fn mit_absatz(mut text: String, neu: &str) -> String {
    if !text.is_empty() && !text.ends_with("\n\n") {
        text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
    }
    text.push_str(neu);
    text.push_str("\n\n");
    text
}

// ------------------------------------------------------------ daemon

/// What a row from the daemon changed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Neu {
    /// only who gets the recording: its texts and its player go on
    Freigabe,
    Inhalt,
}

/// The daemon's row `z` into the one shown; None when it says nothing new.
fn zeile_neu(r: &mut Rec, z: dienst::Aufnahme) -> Option<Neu> {
    if let Some(q) = r.quelle.as_mut() {
        if *q == z {
            return None;
        }
        q.share.clone_from(&z.share);
        if *q == z {
            return Some(Neu::Freigabe);
        }
    }
    *r = Rec::from(z);
    Some(Neu::Inhalt)
}

/// Merges daemon rows into the list: new ones are added, changed ones
/// replaced, the rest stays (the daemon never deletes a recording; rows of
/// pages not asked for again stay as they are). A row that did not change
/// keeps its loaded text and fassungen. Returns the ids that are new or changed, and how.
fn einpflegen(st: &mut State, zeilen: Vec<dienst::Aufnahme>) -> HashMap<i64, Neu> {
    let mut wo: HashMap<i64, usize> =
        st.recs.iter().enumerate().filter(|(_, r)| r.quelle.is_some()).map(|(i, r)| (r.id, i)).collect();
    let mut geaendert = HashMap::new();
    for z in zeilen {
        let id = z.id;
        match wo.get(&id) {
            Some(&i) => geaendert.extend(zeile_neu(&mut st.recs[i], z).map(|neu| (id, neu))),
            None => {
                geaendert.insert(id, Neu::Inhalt);
                wo.insert(z.id, st.recs.len());
                st.recs.push(Rec::from(z));
            }
        }
    }
    st.vor = st.recs.iter().filter(|r| r.quelle.is_some()).map(|r| (r.created, r.id)).min();
    geaendert
}

/// Loads the fassungen of a recording from the daemon, once.
fn fassungen_laden(st: &mut State, id: i64) {
    let Some(r) = st.recs.iter_mut().find(|r| r.id == id) else { return };
    if r.quelle.is_none() || !r.versions.is_empty() {
        return;
    }
    let t = DIENST.transkripte(id);
    if let Err(e) = &t {
        eprintln!("versions of {id}: {e}");
    }
    if let Ok(t) = t {
        r.versions = t.into_iter().map(Version::from).collect();
        // the version the daemon shows (the note file shows it too), else the newest
        r.aktuell = r.versions.iter().position(|v| Some(v.id) == r.gezeigt);
        // the whole text of that version (the list has a preview)
        let gezeigt = r.aktuell.and_then(|k| r.versions.get(k)).or(r.versions.last());
        if let Some(t) = gezeigt.and_then(|v| v.text.clone()) {
            r.text = Some(t);
        }
    }
}

/// Compares with the daemon after something was asked of it; with events
/// the answer comes by itself.
fn abgleichen(ui: &AppWindow, s: &Rc<RefCell<State>>) {
    if s.borrow().abo != Abo::Aktiv {
        abgleich_jetzt(ui, s);
    }
}

/// Asks the daemon for status and every row loaded (in brief) in a worker
/// thread and merges the answer on the UI thread; also looks whether
/// requested fassungen have arrived.
fn abgleich_jetzt(ui: &AppWindow, s: &Rc<RefCell<State>>) {
    let (angefordert, wie_viele) = {
        let mut st = s.borrow_mut();
        if st.abgleich_laeuft {
            return;
        }
        st.abgleich_laeuft = true;
        let geladen = st.recs.iter().filter(|r| r.quelle.is_some()).count();
        (st.angefordert.keys().copied().collect::<Vec<i64>>(), geladen.clamp(LISTE_SEITE as usize, ABGLEICH_MAX) as u32)
    };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let status = DIENST.status().ok();
        let zeilen = DIENST.seite(wie_viele, None, None);
        let komplett = zeilen.as_ref().is_ok_and(|z| z.len() < wie_viele as usize);
        let fassungen: Vec<(i64, Vec<Version>)> = angefordert
            .into_iter()
            .filter_map(|id| Some((id, DIENST.transkripte(id).ok()?.into_iter().map(Version::from).collect())))
            .collect();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some((_, s)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
            kopf_zeigen(&ui, status.as_ref());
            if komplett {
                s.borrow_mut().alles_da = true;
            }
            nach_abgleich(&ui, &s, zeilen, fassungen);
        });
    });
}

/// The next page of brief rows after the oldest one loaded.
fn mehr_laden(ui: &AppWindow, s: &Rc<RefCell<State>>) {
    let vor = {
        let mut st = s.borrow_mut();
        if st.alles_da || st.seite_laeuft || st.abo == Abo::Alt {
            return;
        }
        st.seite_laeuft = true;
        st.vor
    };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let cursor = vor.map(|(created_at, id)| nurvoice_base::ipc::Cursor { created_at, id });
        let zeilen = DIENST.seite(LISTE_SEITE, cursor, None);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some((_, s)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
            let mut st = s.borrow_mut();
            st.seite_laeuft = false;
            // daemon away: try again when the list asks next time
            let Ok(zeilen) = zeilen else { return };
            st.alles_da = zeilen.len() < LISTE_SEITE as usize;
            let neu = einpflegen(&mut st, zeilen);
            if !neu.is_empty() || st.alles_da {
                zeichne_liste(&ui, &st);
            }
        });
    });
}

/// Asks the daemon which recordings contain `q` (it has the whole texts)
/// and shows them with the rows that match by preview, title or tag.
fn suchen(ui: &AppWindow, q: String) {
    if q.trim().is_empty() {
        return;
    }
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let Ok(zeilen) = DIENST.seite(TREFFER, None, Some(&q)) else { return };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            let Some((_, s)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
            let mut st = s.borrow_mut();
            if st.query != q {
                return;
            }
            let klein = q.to_lowercase();
            // a daemon from before searching sends whole rows of everything: look here
            let ids = zeilen
                .iter()
                .filter(|z| {
                    z.text.as_deref().is_none_or(|t| t.to_lowercase().contains(&klein))
                        || z.title.as_deref().is_some_and(|t| t.to_lowercase().contains(&klein))
                })
                .map(|z| z.id)
                .collect();
            einpflegen(&mut st, zeilen);
            st.treffer = Some((q, ids));
            zeichne_liste(&ui, &st);
        });
    });
}

/// Keeps one subscribed connection to the daemon (`dienst::abo_schleife`)
/// and passes what comes to the UI thread. A daemon without events is asked
/// again every minute; meanwhile the UI asks in intervals.
fn abo_starten(w: slint::Weak<AppWindow>) {
    let spawned = std::thread::Builder::new().name("dienst-abo".into()).spawn(move || {
        dienst::abo_schleife(&DIENST, false, Some(Duration::from_secs(60)), || true, |n| {
            let w = w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) {
                    nachricht(&ui, &s, n);
                }
            });
        });
    });
    if let Err(e) = spawned {
        eprintln!("event thread: {e}");
    }
}

/// One message of the event stream, on the UI thread.
fn nachricht(ui: &AppWindow, s: &Rc<RefCell<State>>, n: dienst::AboNachricht) {
    use dienst::AboNachricht as Nachricht;
    use nurvoice_base::ipc::Event;
    match n {
        Nachricht::Verbunden => {
            VERLOREN.with(|v| v.set(None));
            {
                let mut st = s.borrow_mut();
                st.abo = Abo::Aktiv;
                st.abgleich.stop();
            }
            // whatever happened while not connected: compare once
            abgleich_jetzt(ui, s);
        }
        Nachricht::Getrennt => {
            // a stream that ran broke: the thread reconnects by itself
            if s.borrow().abo == Abo::Aktiv {
                VERLOREN.with(|v| v.set(Some(OffsetDateTime::now_utc().unix_timestamp())));
            }
            s.borrow_mut().abo = Abo::Getrennt;
            kopf_zeigen(ui, None);
        }
        Nachricht::Alt => {
            let neu = s.borrow().abo != Abo::Alt;
            if neu {
                s.borrow_mut().abo = Abo::Alt;
                abgleich_jetzt(ui, s);
            }
        }
        Nachricht::Ereignis(Event::Status(status)) => kopf_zeigen(ui, Some(&status)),
        Nachricht::Ereignis(Event::Recording(v)) => match serde_json::from_value::<dienst::Aufnahme>(v) {
            Ok(z) => {
                let (id, fertig) = (z.id, matches!(z.status.as_str(), "done" | "failed"));
                zeilen_einpflegen(ui, s, vec![z], vec![]);
                if fertig && s.borrow().offen == Some(id) {
                    // the notification comes right after this event
                    let s = s.clone();
                    Timer::single_shot(Duration::from_secs(1), move || {
                        if fenster::aktiv() {
                            offene_gelesen(&s);
                        }
                    });
                }
            }
            Err(e) => eprintln!("event: {e}"),
        },
        Nachricht::Ereignis(Event::Transcript { id }) => {
            if !s.borrow().angefordert.contains_key(&id) {
                return;
            }
            let w = ui.as_weak();
            std::thread::spawn(move || {
                let Ok(t) = DIENST.transkripte(id) else { return };
                let v: Vec<Version> = t.into_iter().map(Version::from).collect();
                let _ = slint::invoke_from_event_loop(move || {
                    if let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) {
                        zeilen_einpflegen(&ui, &s, vec![], vec![(id, v)]);
                    }
                });
            });
        }
        Nachricht::Ereignis(Event::Config) => {
            modelle_auffrischen(ui, &mut s.borrow_mut());
            gespraech::konfig_neu(ui);
        }
        Nachricht::Ereignis(Event::Removed { id }) => entfernen(ui, s, id),
        Nachricht::Ereignis(Event::Open { id, token }) => {
            fenster::nach_vorn(ui, token.as_deref());
            aufnahme_zeigen(ui, id);
        }
        Nachricht::Ereignis(Event::Levels(_) | Event::Lagged) => {}
    }
}

/// Opens recording `id` for a click on its notification, over whatever the
/// window shows; it may be older than the rows loaded. None: only answers.
fn aufnahme_zeigen(ui: &AppWindow, id: Option<i64>) {
    let w = ui.as_weak();
    std::thread::spawn(move || {
        // first: the daemon starts a second window when nobody answers
        let _ = DIENST.gezeigt(id);
        let Some(id) = id else { return };
        let zeile = DIENST.aufnahme(id);
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
            match zeile {
                Ok(Some(z)) => {
                    // the list goes on loading where it was, not after this one
                    let vor = s.borrow().vor;
                    zeilen_einpflegen(&ui, &s, vec![z], vec![]);
                    if vor.is_some() {
                        s.borrow_mut().vor = vor;
                    }
                }
                Ok(None) => return hinweis(&ui, &s.borrow(), tr("this recording was deleted.")),
                Err(e) => return fehler(&ui, &s.borrow(), &trf("service: {error}", &[("error", &e)])),
            }
            ui.set_einstellungen_offen(false);
            ui.set_anleitung_offen(false);
            if ui.global::<Gespraech>().get_offen() {
                // only the sheet; a running gespräch goes on
                gespraech::schliessen(&ui);
            }
            ui.invoke_oeffnen(id as i32);
        });
    });
}

/// The open sheet's recording is in front of the user: its notification goes.
fn offene_gelesen(s: &Rc<RefCell<State>>) {
    let Ok(st) = s.try_borrow() else { return };
    if let Some(id) = st.offen.filter(|id| st.recs.iter().any(|r| r.id == *id && r.quelle.is_some())) {
        std::thread::spawn(move || DIENST.gezeigt(Some(id)));
    }
}

/// A recording the daemon deleted leaves the list; an open sheet of it closes.
fn entfernen(ui: &AppWindow, s: &Rc<RefCell<State>>, id: i64) {
    let mut st = s.borrow_mut();
    let Some(i) = st.recs.iter().position(|r| r.id == id && r.quelle.is_some()) else { return };
    st.recs.remove(i);
    if st.markiert == Some(id) {
        st.markiert = None;
    }
    if st.offen == Some(id) {
        stop(ui, &mut st);
        st.offen = None;
        ui.set_offen(false);
        ui.invoke_liste_fokus();
    }
    zeichne_liste(ui, &st);
}

/// For a daemon without events: arms the single-shot timer for the next
/// comparison, soon while the daemon works on something shown, otherwise in
/// 20 s. A timer that only fires when something is due keeps the idle UI
/// asleep. A minimized window (where the platform reports it; Wayland does
/// not) skips the call to the daemon.
fn abgleich_planen(ui: &AppWindow, s: &Rc<RefCell<State>>) {
    let st = s.borrow();
    if st.abo != Abo::Alt {
        return;
    }
    let ab = if st.wartet() { Duration::from_secs(3) } else { Duration::from_secs(20) };
    let (w, s2) = (ui.as_weak(), s.clone());
    st.abgleich.start(TimerMode::SingleShot, ab, move || {
        let Some(ui) = w.upgrade() else { return };
        if ui.window().is_minimized() {
            abgleich_planen(&ui, &s2);
        } else {
            abgleich_jetzt(&ui, &s2);
        }
    });
}

fn nach_abgleich(ui: &AppWindow, s: &Rc<RefCell<State>>, zeilen: dienst::Result<Vec<dienst::Aufnahme>>, fassungen: Vec<(i64, Vec<Version>)>) {
    abgleich_einpflegen(ui, s, zeilen, fassungen);
    abgleich_planen(ui, s);
}

fn abgleich_einpflegen(ui: &AppWindow, s: &Rc<RefCell<State>>, zeilen: dienst::Result<Vec<dienst::Aufnahme>>, fassungen: Vec<(i64, Vec<Version>)>) {
    s.borrow_mut().abgleich_laeuft = false;
    // daemon away: keep what is shown
    let Ok(zeilen) = zeilen else { return };
    zeilen_einpflegen(ui, s, zeilen, fassungen);
}

/// Rows and fassungen from the daemon into the list, the open sheet drawn
/// again when its recording changed.
fn zeilen_einpflegen(ui: &AppWindow, s: &Rc<RefCell<State>>, zeilen: Vec<dienst::Aufnahme>, fassungen: Vec<(i64, Vec<Version>)>) {
    let mut st = s.borrow_mut();
    let mut geaendert = einpflegen(&mut st, zeilen);
    for (id, v) in fassungen {
        if st.angefordert.get(&id).is_some_and(|vorher| v.len() > *vorher) {
            st.angefordert.remove(&id);
            if let Some(r) = st.recs.iter_mut().find(|r| r.id == id) {
                r.aktuell = v.iter().position(|v| Some(v.id) == r.gezeigt);
                let gezeigt = r.aktuell.and_then(|k| v.get(k)).or(v.last());
                r.text = gezeigt.and_then(|v| v.text.clone()).or(r.text.take());
                r.versions = v;
            }
            geaendert.insert(id, Neu::Inhalt);
        }
    }
    // a failed or vanished run ends the wait as well
    let laeuft: HashSet<i64> = st.recs.iter().filter(|r| r.status != "failed").map(|r| r.id).collect();
    st.angefordert.retain(|id, _| laeuft.contains(id));
    if geaendert.is_empty() {
        return;
    }
    zeichne_liste(ui, &st);
    let Some((id, neu)) = st.offen.and_then(|id| Some((id, *geaendert.get(&id)?))) else { return };
    if neu == Neu::Freigabe {
        return zeichne_freigabe(ui, &st);
    }
    if st.recs.iter().any(|r| r.id == id) {
        merke_notiz(ui, &mut st);
        stop(ui, &mut st);
        fassungen_laden(&mut st, id);
        zeichne_blatt(ui, &st);
    } else {
        st.offen = None;
        ui.set_offen(false);
    }
}

/// The tab a recording opens on: a free note on its text, a recording with
/// an AI überblick (or an AI error) on that, every other one on its transcript.
fn erster_reiter(st: &State, id: i64) -> &'static str {
    match st.recs.iter().find(|r| r.id == id) {
        _ if id >= NOTIZ_ID => "notiz",
        Some(r) if (r.notizen.is_some() || r.ki_status.as_deref() == Some("failed")) && matches!(r.kind.as_str(), "memo" | "meeting") => {
            "ueberblick"
        }
        _ => "transkript",
    }
}

/// The transcription action of the open recording: (label, clickable).
/// The third value says it makes a new version of a finished transcript.
fn transkribier_knopf(r: &Rec, angefordert: &HashMap<i64, usize>) -> (&'static str, bool, bool) {
    if r.quelle.is_none() {
        return ("", true, false);
    }
    if angefordert.contains_key(&r.id) {
        return (tr("MAKING A NEW VERSION"), false, false);
    }
    match r.status.as_str() {
        "queued" => (tr("TRANSCRIBE NOW"), true, false),
        "transcribing" => (tr("TRANSCRIBING"), false, false),
        "failed" => (tr("TRANSCRIBE AGAIN"), true, false),
        _ => (tr("NEW VERSION"), true, true),
    }
}

/// Where the archive keeps the first track (the microphone) of a recording;
/// mirrors `Archive::add_recording` in nurvoiced: audio/YYYY/MM/NNNNNN-0.opus
/// by the UTC month of its start.
/// The clipboard, held as long as the app runs: under X11 its owner serves it.
pub(crate) fn zwischenablage() -> std::sync::MutexGuard<'static, Box<dyn nurvoice_base::ports::Clipboard>> {
    static ABLAGE: std::sync::OnceLock<std::sync::Mutex<Box<dyn nurvoice_base::ports::Clipboard>>> = std::sync::OnceLock::new();
    ABLAGE.get_or_init(|| std::sync::Mutex::new(nurvoice_platform::clipboard::system())).lock().unwrap_or_else(|e| e.into_inner())
}

fn audio_datei(r: &Rec) -> PathBuf {
    spur_datei(r, 0)
}

/// Track `n` of a recording (a gespräch's other side is 1), next to the first.
fn spur_datei(r: &Rec, n: usize) -> PathBuf {
    let t = OffsetDateTime::from_unix_timestamp(r.created).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    nurvoice_base::paths::data_root()
        .join("audio")
        .join(format!("{:04}", t.year()))
        .join(format!("{:02}", u8::from(t.month())))
        .join(format!("{:06}-{n}.opus", r.id))
}

// ------------------------------------------------------------ einstellungen

const PASTE: [&str; 3] = ["ctrl+v", "ctrl+shift+v", "shift+insert"];
const MEMO_SOFORT: [i64; 4] = [60, 180, 600, 86_400];

struct Einst {
    cfg: settings::Settings,
    /// model cards and running downloads; lives as long as the window
    modelle: modelle::Modelle,
    /// (node name, label); first entry "" = default source
    mics: Vec<(String, String)>,
    /// what the daemon reported when the settings were opened
    dienst_mics: Vec<(String, String)>,
    neustart: Timer,
    gpu: Option<settings::Gpu>,
    /// set while a microphone test records; clearing it ends the test
    test_laeuft: Arc<AtomicBool>,
    test_wav: String,
    /// the take of the microphone test while it plays
    test_spiel: Option<nurvoice_platform::sound::Playback>,
    /// bumped per capture, so a late answer of an abandoned one is ignored
    fang: u32,
    /// "EIGENE" clicked: show the capture buttons even while the config
    /// still matches a preset
    eigene: bool,
    /// language codes in the order of the choice
    sprachen: Vec<String>,
    /// the Vulkan self-test runs
    vulkan_test: bool,
    /// outcome of the last Vulkan self-test; "" shows the plain hint
    vulkan_text: String,
    /// the same for the ONNX models on the graphics card
    onnx_test: bool,
    onnx_text: String,
}

/// Config key the app sets once the empty list has played its gesture demo.
pub(crate) const VORFUEHRUNG_GESEHEN: &str = "gesture_demo_seen";

/// A graphics card switch that is set only after the daemon's self-test.
#[derive(Clone, Copy, PartialEq)]
enum Beschleunigung {
    /// Whisper through Vulkan (AMD, Intel): the sentence must come out right.
    Vulkan,
    /// The ONNX models through CUDA: right and faster than the processor.
    OnnxGpu,
}

impl Beschleunigung {
    fn schluessel(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::OnnxGpu => "onnx_gpu",
        }
    }
    fn variante(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::OnnxGpu => "cuda",
        }
    }
    fn zustand(self, e: &mut Einst) -> (&mut bool, &mut String) {
        match self {
            Self::Vulkan => (&mut e.vulkan_test, &mut e.vulkan_text),
            Self::OnnxGpu => (&mut e.onnx_test, &mut e.onnx_text),
        }
    }
}

/// Settings and app state, shared by the callbacks of one window.
type Geteilt = (Rc<RefCell<Einst>>, Rc<RefCell<State>>);

thread_local! {
    // settings and app state for callbacks that come back from worker threads
    // (Rc cannot cross threads, so they look it up here on the UI thread)
    static UI_STATE: RefCell<Option<Geteilt>> = const { RefCell::new(None) };
}

/// "2.5 GB", "8 GB", "+6 DB", "OFF" (German: "2,5 GB", "AUS")
fn zahl(art: &str, v: f32) -> String {
    match art {
        "gb" => {
            let t = format!("{:.2}", (v * 4.0).round() / 4.0);
            let t = t.trim_end_matches('0').trim_end_matches('.');
            format!("{} GB", dezimal(t.to_string()))
        }
        "db" if v.round() == 0.0 => tr("OFF").into(),
        "db" => format!("{:+} DB", v.round() as i32),
        _ => v.to_string(),
    }
}

/// Plain verdict on a microphone test: (text, good, figures).
fn urteil(v: &MicTestResult, entrauscht: bool) -> (String, bool, String) {
    let st = &v.stats;
    let (sprache, rauschen, spitze, clip) = (st.speech_db, st.noise_db, st.peak_db, st.clipped_pct);
    let werte = trf("SPEECH {speech} DB · NOISE {noise} DB · PEAK {peak} DB",
        &[("speech", &format!("{sprache:.0}")), ("noise", &format!("{rauschen:.0}")), ("peak", &format!("{spitze:.0}"))],
    )
    .replace('-', "−");
    let text = v.text.as_deref().unwrap_or("").trim();
    let (u, gut) = if sprache < -50.0 {
        (tr("hardly any signal. wrong microphone, or muted?"), false)
    } else if clip > 0.1 || spitze > -0.3 {
        (tr("clipping. less gain."), false)
    } else if sprache < -32.0 {
        (tr("too quiet. more gain."), false)
    } else if sprache - rauschen < 18.0 && !entrauscht {
        (tr("a lot of noise. turn on noise suppression."), false)
    } else if let Some(e) = v.error.as_deref().filter(|_| text.is_empty()) {
        return (trf("level is fine. no text: {error}", &[("error", &e)]), false, werte);
    } else if text.is_empty() {
        (tr("level is fine, but nothing recognized."), false)
    } else {
        (tr("sounds good."), true)
    };
    (u.to_string(), gut, werte)
}

fn test_ende(ui: &AppWindow, r: Result<MicTestResult, String>, entrauscht: bool) {
    match r {
        Ok(v) => {
            let (u, gut, werte) = urteil(&v, entrauscht);
            ui.set_e_test_text(v.text.as_deref().unwrap_or("").trim().into());
            ui.set_e_test_urteil(u.into());
            ui.set_e_test_gut(gut);
            ui.set_e_test_werte(werte.into());
            if let Some((es, _)) = UI_STATE.with(|u| u.borrow().clone()) {
                es.borrow_mut().test_wav = v.stats.wav.clone();
            }
            ui.set_e_test("fertig".into());
        }
        Err(e) => {
            ui.set_e_test_text("".into());
            ui.set_e_test_urteil(trf("test failed: {error}", &[("error", &e)]).into());
            ui.set_e_test_gut(false);
            ui.set_e_test_werte("".into());
            ui.set_e_test("fehler".into());
        }
    }
}

fn naechster(werte: &[i64], v: i64) -> i32 {
    werte.iter().enumerate().min_by_key(|(_, w)| (*w - v).abs()).map(|(i, _)| i as i32).unwrap_or(0)
}

fn strings(v: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

fn dienst_status(ui: &AppWindow) {
    let an = settings::service_active();
    let status = an.then(|| DIENST.status().ok()).flatten();
    kopf_zeigen(ui, status.as_ref());
    ui.set_e_autostart(settings::service_enabled());
}

/// The settings pages in the order of the rail (`einst-seiten` in app.slint).
const EINST_SEITEN: [&str; 13] =
    ["aufnahme", "mikrofon", "erkennung", "modelle", "ki", "klang", "anzeige", "dienst", "geraete", "daten", "updates", "lizenzen", "feedback"];

/// The chords as key caps with their gestures: the shortcut rows and the
/// stage of the empty list.
fn kuerzel_zeigen(ui: &AppWindow, c: &settings::Settings) {
    ui.set_e_snippet_kappen(strings(kuerzel::kappen(c, Target::Snippet)));
    ui.set_e_memo_kappen(strings(kuerzel::kappen(c, Target::Memo)));
    ui.set_e_gespraech_kappen(strings(kuerzel::kappen(c, Target::Meeting)));
    ui.set_e_gesten(ModelRc::new(VecModel::from(kuerzel::gesten(c).to_vec())));
    let snippet = kuerzel::kappen(c, Target::Snippet);
    feedback::kuerzel(ui, (!snippet.is_empty()).then(|| snippet.join(" + ").to_lowercase()));
}

/// A change of a shortcut row: checked, written, confirmed next to the row
/// and taken over by the service; the reason under the rows if it does not fit.
fn kuerzel_aendern(
    ui: &AppWindow,
    es: &Rc<RefCell<Einst>>,
    st: &Rc<RefCell<State>>,
    t: Target,
    aendern: impl FnOnce(&mut settings::Settings) -> Result<(), String>,
) {
    let r = {
        let mut e = es.borrow_mut();
        let r = aendern(&mut e.cfg);
        if r.is_ok() {
            zeichne_einst(ui, &mut e);
        }
        r
    };
    match r {
        Ok(()) => {
            ui.set_e_kuerzel_hinweis("".into());
            if uebernehmen(ui, es, st) {
                sound::spiel(nurvoice_base::sound::Sound::Saved);
                ui.invoke_quittiere(t.config_key().into());
            }
        }
        Err(h) => ui.set_e_kuerzel_hinweis(h.into()),
    }
}

fn zeichne_einst(ui: &AppWindow, e: &mut Einst) {
    let c = &e.cfg;
    kuerzel_zeigen(ui, c);
    ui.set_e_vorlage(if e.eigene { kuerzel::EIGENE } else { kuerzel::vorlage(c) });
    ui.set_e_einfuegen(c.snippet_paste());
    ui.set_e_einfuegen_mit(PASTE.iter().position(|k| *k == c.paste_keys()).unwrap_or(0) as i32);
    ui.set_e_memo_sofort(naechster(&MEMO_SOFORT, c.memo_now_max_secs()));
    ui.set_e_memo_kopieren(c.memo_clipboard());
    let ui_lang = c.ui_language().unwrap_or_else(|| nurvoice_base::i18n::SYSTEM.into());
    ui.set_e_oberflaeche(OBERFLAECHE.iter().position(|k| *k == ui_lang).unwrap_or(0) as i32);
    let engine = eigenes::engine(&e.modelle.catalog, &e.modelle.dir, c);
    let system = nurvoice_platform::locale::system_language();
    let sp = eigenes::sprachen(engine, c.language().as_deref(), system.as_deref());
    ui.set_e_sprachen(strings(sp.namen));
    ui.set_e_sprache(sp.gewaehlt as i32);
    e.sprachen = sp.codes;
    ui.set_e_woerter(ModelRc::new(VecModel::from(
        c.replacements().into_iter().map(|(f, r)| Wort { falsch: f.into(), richtig: r.into() }).collect::<Vec<_>>(),
    )));
    let max_gb = e.gpu.as_ref().map_or(8.0, |g| (g.total_mb as f32 / 1024.0 * 4.0).floor() / 4.0).max(1.0);
    let vram_gb = (c.gpu_min_free_vram_mb() as f32 / 1024.0).clamp(0.5, max_gb);
    let need_gb = settings::whisper_need_mb(&c.model()) as f32 / 1024.0;
    ui.set_e_vram_max(max_gb);
    ui.set_e_vram_gb(vram_gb);
    ui.set_e_gpu_da(e.gpu.is_some());
    ui.set_e_gpu(match &e.gpu {
        Some(_) => String::new(),
        None => tr("no graphics card found.").into(),
    }.into());
    let mut marken = vec![Marke { wert: need_gb, text: trf("MODEL ≈{size}", &[("size", &zahl("gb", need_gb))]).into(), signal: false }];
    if let Some(frei) = e.gpu.as_ref().and_then(|g| g.free_mb) {
        marken.push(Marke { wert: frei as f32 / 1024.0, text: trf("FREE NOW {size}", &[("size", &zahl("gb", frei as f32 / 1024.0))]).into(), signal: true });
    }
    ui.set_e_vram_marken(ModelRc::new(VecModel::from(marken)));
    ui.set_e_vram_warnung(if vram_gb < need_gb {
        tr("less than the model needs. long recordings may fail.").into()
    } else {
        "".into()
    });
    ui.set_e_gain(c.mic_gain_db() as f32);
    ui.set_e_entrauschen(c.mic_denoise());
    ui.set_e_anzeige(c.overlay());
    ui.set_e_tray(c.tray());
    ui.set_e_mitteilungen(c.notify());
    sound::zeichnen(ui, c);

    let model = c.model();
    ui.set_e_vulkan_zeigen(eigenes::vulkan_zeigen(&e.modelle.catalog, &e.modelle.dir, c, e.gpu.as_ref()));
    ui.set_e_vulkan(c.vulkan() || e.vulkan_test);
    ui.set_e_vulkan_hinweis(
        if !e.vulkan_text.is_empty() {
            e.vulkan_text.clone()
        } else if c.vulkan() {
            String::new()
        } else {
            tr("turning it on runs a short test.").into()
        }
        .into(),
    );
    ui.set_e_onnx_gpu_zeigen(eigenes::onnx_gpu_zeigen(&e.modelle.catalog, &e.modelle.dir, c, e.gpu.as_ref()));
    ui.set_e_onnx_gpu(c.onnx_gpu() || e.onnx_test);
    ui.set_e_onnx_gpu_hinweis(
        if !e.onnx_text.is_empty() {
            e.onnx_text.clone()
        } else if c.onnx_gpu() {
            String::new()
        } else {
            tr("on the processor; turning it on compares both.").into()
        }
        .into(),
    );
    let gpu_mb = e.gpu.as_ref().and_then(|g| g.nutzbar_mb(e.cfg.vulkan()));
    e.modelle.zeichne(&model, gpu_mb);
    ui.set_e_modell_hinweis(e.modelle.hinweis().into());
    ui.set_e_sprache_hinweis(sprache_hinweis(&e.modelle.catalog, &e.modelle.dir, c).into());

    let mic = c.mic();
    e.mics = vec![(String::new(), tr("SYSTEM DEFAULT").into())];
    e.mics.extend(e.dienst_mics.iter().map(|(n, d)| (n.clone(), d.to_uppercase())));
    if !mic.is_empty() && !e.mics.iter().any(|(n, _)| *n == mic) {
        e.mics.push((mic.clone(), trf("{name} (NOT CONNECTED)", &[("name", &mic.to_uppercase())])));
    }
    ui.set_e_mikros(strings(e.mics.iter().map(|(_, l)| l.clone()).collect()));
    ui.set_e_mikro(e.mics.iter().position(|(n, _)| *n == mic).unwrap_or(0) as i32);
}

/// What the active model does with the language setting: Parakeet always
/// detects it; the others take it.
fn sprache_hinweis(catalog: &nurvoice_models::Catalog, dir: &Path, c: &settings::Settings) -> String {
    match eigenes::engine(catalog, dir, c).and_then(|e| e.caps()) {
        Some(caps) if !caps.language_select => tr("the active model detects the language itself.").into(),
        _ => String::new(),
    }
}

/// Save, then restart the service a moment later (several clicks in a row
/// give one restart). A running recording is never cut: the restart waits.
/// A card switch goes off at once and on only after the daemon's self-test
/// passed (for the ONNX models: right and faster than the processor).
fn beschleunigung_schalten(ui: &AppWindow, es: &Rc<RefCell<Einst>>, st: &Rc<RefCell<State>>, art: Beschleunigung, an: bool) {
    let model = {
        let mut e = es.borrow_mut();
        if *art.zustand(&mut e).0 {
            return;
        }
        if !an {
            e.cfg.remove(art.schluessel());
            art.zustand(&mut e).1.clear();
            zeichne_einst(ui, &mut e);
            drop(e);
            uebernehmen(ui, es, st);
            return;
        }
        let (test, text) = art.zustand(&mut e);
        *test = true;
        *text = tr("testing …").into();
        zeichne_einst(ui, &mut e);
        e.cfg.model()
    };
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let r = DIENST.beschleunigung_testen(art.variante(), &model).map_err(|e| e.to_string());
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some((es, st))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
            let (text, ok) = beschleunigung_urteil(art, &r);
            {
                let mut e = es.borrow_mut();
                let (test, t) = art.zustand(&mut e);
                *test = false;
                *t = text;
                if ok {
                    e.cfg.set_bool(art.schluessel(), true);
                }
                zeichne_einst(&ui, &mut e);
            }
            if ok {
                uebernehmen(&ui, &es, &st);
            }
        });
    });
}

/// Config key set once the app ran the Vulkan self-test by itself, so a
/// failed test does not come back on every start.
pub(crate) const VULKAN_PROBIERT: &str = "vulkan_auto_tested";

/// Once per install: a card that may use the Vulkan build (the Windows setup
/// ships no CUDA build) gets the self-test without a click, and Vulkan goes
/// on when it passes. Waits for a Whisper model on disk: the test needs one.
fn vulkan_von_selbst(ui: &AppWindow) {
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let gpu = settings::gpu();
        let _ = slint::invoke_from_event_loop(move || {
            let (Some(ui), Some((es, st))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
            {
                let mut e = es.borrow_mut();
                let c = &e.cfg;
                if c.vulkan()
                    || c.bool(VULKAN_PROBIERT, false)
                    || !gpu.as_ref().is_some_and(settings::Gpu::vulkan_moeglich)
                    || eigenes::engine(&e.modelle.catalog, &e.modelle.dir, c) != Some(nurvoice_models::Engine::Whisper)
                    || !Path::new(&c.model()).is_file()
                {
                    return;
                }
                e.cfg.set_bool(VULKAN_PROBIERT, true);
                if let Err(err) = e.cfg.save() {
                    eprintln!("{VULKAN_PROBIERT} not saved: {err}");
                    return;
                }
                e.gpu = gpu;
            }
            beschleunigung_schalten(&ui, &es, &st, Beschleunigung::Vulkan, true);
        });
    });
}

/// What a self-test means for the user, and whether the switch may stay on.
fn beschleunigung_urteil(art: Beschleunigung, r: &Result<nurvoice_base::ipc::AccelTestResult, String>) -> (String, bool) {
    let falsch = |t: &nurvoice_base::ipc::AccelTestResult| {
        trf("test failed, {errors} of {words} words wrong: “{heard}”. stays off.",
            &[("errors", &t.errors), ("words", &t.words), ("heard", &t.heard.chars().take(80).collect::<String>())],
        )
    };
    match (art, r) {
        (Beschleunigung::OnnxGpu, Ok(t)) => match t.cpu_ms {
            Some(cpu) if t.passed => (trf("test passed: {gpu} ms on the graphics card, {cpu} ms on the processor.", &[("gpu", &t.elapsed_ms), ("cpu", &cpu)]), true),
            Some(cpu) if t.errors as f64 / t.words.max(1) as f64 <= 0.15 => (
                trf("the processor is faster here ({cpu} ms against {gpu} ms). stays off.", &[("gpu", &t.elapsed_ms), ("cpu", &cpu)]),
                false,
            ),
            _ => (falsch(t), false),
        },
        (Beschleunigung::OnnxGpu, Err(e)) => (trf("cuda does not start for these models: {error}. stays off.", &[("error", &e)]), false),
        (Beschleunigung::Vulkan, Ok(t)) if t.passed && t.errors == 0 => {
            let secs = dezimal(format!("{:.1}", t.elapsed_ms as f32 / 1000.0));
            (trf("test passed, {secs} s.", &[("secs", &secs)]), true)
        }
        (Beschleunigung::Vulkan, Ok(t)) if t.passed => (trf("test passed, {errors} of {words} words wrong.", &[("errors", &t.errors), ("words", &t.words)]), true),
        (Beschleunigung::Vulkan, Ok(t)) => (falsch(t), false),
        (Beschleunigung::Vulkan, Err(e)) => (trf("vulkan does not start: {error}. stays off.", &[("error", &e)]), false),
    }
}

/// Saves the settings and restarts the service with them; false when the
/// file could not be written.
fn uebernehmen(ui: &AppWindow, es: &Rc<RefCell<Einst>>, st: &Rc<RefCell<State>>) -> bool {
    let saved = es.borrow_mut().cfg.save();
    if let Err(err) = saved {
        let language = es.borrow().cfg.ui_language_code();
        if language != nurvoice_base::i18n::language() {
            sprache_anwenden(&language);
            texte_neu(ui);
        }
        let mut e = es.borrow_mut();
        e.eigene = false;
        zeichne_einst(ui, &mut e);
        daten::zeichne_frist(ui, &e.cfg);
        gespraech::einst_laden(ui, &e.cfg);
        drop(e);
        fehler(ui, &st.borrow(), &trf("not saved: {error}", &[("error", &err)]));
        return false;
    }
    neustart_planen(ui, es, st, 700);
    true
}

fn neustart_planen(ui: &AppWindow, es: &Rc<RefCell<Einst>>, st: &Rc<RefCell<State>>, ms: u64) {
    let (w, es2, st2) = (ui.as_weak(), es.clone(), st.clone());
    es.borrow().neustart.start(TimerMode::SingleShot, Duration::from_millis(ms), move || {
        let Some(ui) = w.upgrade() else { return };
        if !settings::service_active() {
            toast(&ui, &st2.borrow(), tr("saved. applies on the next start."));
            return dienst_status(&ui);
        }
        if settings::service_busy() {
            ui.set_e_dienst(tr("WAITING FOR THE RECORDING").into());
            return neustart_planen(&ui, &es2, &st2, 2000);
        }
        ui.set_e_dienst(tr("RESTARTING").into());
        let w = ui.as_weak();
        std::thread::spawn(move || {
            let ok = settings::restart_service();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    dienst_status(&ui);
                    if !ok || !ui.get_e_dienst_an() {
                        ui.set_e_kuerzel_hinweis(tr("the service does not start. journalctl --user -u nurvoiced shows why.").into());
                    }
                }
            });
        });
        toast(&ui, &st2.borrow(), tr("applied."));
    });
}

/// Redraws the model cards from the current config, e.g. after a download.
fn karten_neu(e: &mut Einst) {
    let model = e.cfg.model();
    let gpu_mb = e.gpu.as_ref().and_then(|g| g.nutzbar_mb(e.cfg.vulkan()));
    e.modelle.zeichne(&model, gpu_mb);
}

fn modell_aktion(ui: &AppWindow, es: &Rc<RefCell<Einst>>, st: &Rc<RefCell<State>>, aktion: &str, i: usize) {
    let mut guard = es.borrow_mut();
    let e = &mut *guard;
    let Some(ziel) = e.modelle.ziele.get(i).cloned() else { return };
    let katalog = match &ziel {
        modelle::Ziel::Katalog(id) => e.modelle.catalog.get(id).cloned(),
        modelle::Ziel::Eigen(_) => None,
    };
    let dir = e.modelle.dir.clone();
    match aktion {
        "laden" => {
            let Some(m) = katalog else { return };
            if e.modelle.demo {
                return hinweis(ui, &st.borrow(), tr("the demo downloads nothing."));
            }
            if e.modelle.laeuft.contains_key(&m.id) {
                return;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let total = m.disk_bytes();
            let done = total - nurvoice_models::needed_bytes(&m, &dir);
            e.modelle.laeuft.insert(m.id.clone(), modelle::Laden::new(cancel.clone(), done, total));
            e.modelle.fehler.remove(&m.id);
            karten_neu(e);
            let w = ui.as_weak();
            std::thread::spawn(move || {
                let id = m.id.clone();
                let mut zuletzt = Instant::now() - Duration::from_secs(1);
                let r = nurvoice_models::Downloader::new().download(&m, &dir, &cancel, &mut |p| {
                    // about eight updates a second are plenty for the bar
                    if zuletzt.elapsed() < Duration::from_millis(120) && p.done < p.total {
                        return;
                    }
                    zuletzt = Instant::now();
                    let (id, done, total) = (id.clone(), p.done, p.total);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some((es, _)) = UI_STATE.with(|u| u.borrow().clone()) {
                            es.borrow_mut().modelle.fortschritt(&id, done, total);
                        }
                    });
                });
                let r = r.map_err(|e| (matches!(e, nurvoice_models::Error::Cancelled), e.to_string()));
                let _ = slint::invoke_from_event_loop(move || {
                    let Some((es, st)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
                    let mut guard = es.borrow_mut();
                    let e = &mut *guard;
                    e.modelle.laeuft.remove(&m.id);
                    let ok = r.is_ok();
                    match r {
                        Ok(_) => {
                            sound::spiel(nurvoice_base::sound::Sound::Done);
                            if let Some(ui) = w.upgrade() {
                                toast(&ui, &st.borrow(), &trf("{name} downloaded.", &[("name", &m.label)]));
                            }
                            // every file passed its checksum: the card says so for a moment
                            // (not for an own catalog entry that names none)
                            e.modelle.geprueft = m.checked().then(|| m.id.clone());
                            e.modelle.geprueft_timer.start(TimerMode::SingleShot, Duration::from_millis(1600), || {
                                if let Some((es, _)) = UI_STATE.with(|u| u.borrow().clone()) {
                                    let mut e = es.borrow_mut();
                                    e.modelle.geprueft = None;
                                    karten_neu(&mut e);
                                }
                            });
                        }
                        Err((true, _)) => {}
                        Err((false, msg)) => {
                            e.modelle.fehler.insert(m.id.clone(), trf("download failed: {error}", &[("error", &msg)]));
                        }
                    }
                    karten_neu(e);
                    drop(guard);
                    // the setup assistant takes a model it loaded as its choice
                    if let (true, Some(ui)) = (ok, w.upgrade()) {
                        assistent::geladen(&ui, &m);
                        // it may be the configured one the service lacked
                        dienst_status(&ui);
                    }
                });
            });
        }
        "abbrechen" => {
            if let modelle::Ziel::Katalog(id) = &ziel
                && let Some(l) = e.modelle.laeuft.get(id)
            {
                l.cancel.store(true, Ordering::SeqCst);
            }
        }
        "verwenden" => {
            let (path, engine) = match (&ziel, &katalog) {
                (_, Some(m)) if m.engine.daemon_supports() && m.role == nurvoice_models::Role::Asr => (m.path_in(&dir), m.engine.clone()),
                (modelle::Ziel::Eigen(p), None) => match nurvoice_models::detect_engine(p).filter(|e| e.daemon_supports()) {
                    Some(engine) => (p.clone(), engine),
                    None => return,
                },
                _ => return,
            };
            e.cfg.set_str("model", &path.to_string_lossy());
            // an engine line from before (say whisper) would load the new model wrongly
            match modelle::engine_eintrag(&e.modelle.catalog, &dir, &path, &engine) {
                Some(name) => e.cfg.set_str("engine", name),
                None => e.cfg.remove("engine"),
            }
            zeichne_einst(ui, e);
            drop(guard);
            uebernehmen(ui, es, st);
        }
        "loeschen" => {
            let Some(m) = katalog else { return };
            if e.modelle.frage.as_deref() != Some(m.id.as_str()) {
                // first click only asks; the question goes away by itself
                e.modelle.frage = Some(m.id.clone());
                karten_neu(e);
                e.modelle.frage_timer.start(TimerMode::SingleShot, Duration::from_secs(4), || {
                    if let Some((es, _)) = UI_STATE.with(|u| u.borrow().clone()) {
                        let mut guard = es.borrow_mut();
                        guard.modelle.frage = None;
                        karten_neu(&mut guard);
                    }
                });
                return;
            }
            e.modelle.frage = None;
            e.modelle.frage_timer.stop();
            if e.modelle.demo {
                karten_neu(e);
                return hinweis(ui, &st.borrow(), tr("the demo deletes nothing."));
            }
            let active = PathBuf::from(e.cfg.model());
            match nurvoice_models::delete(&m, &dir, Some(&active)) {
                Ok(()) => toast(ui, &st.borrow(), &trf("{name} deleted.", &[("name", &m.label)])),
                Err(err) => fehler(ui, &st.borrow(), &trf("not deleted: {error}", &[("error", &err)])),
            }
            karten_neu(e);
        }
        _ => {}
    }
}

/// Bars of the mic test's level track: 72 readings of 60 ms, the last 4 s.
const SPUR: usize = 72;

thread_local! {
    /// The track's model, one row per bar; rows change in place, so the bars
    /// are not built anew for every reading.
    static SPUR_MODELL: Rc<VecModel<f32>> = Rc::new(VecModel::from(vec![0.0; SPUR]));
}

/// The level track: `werte` oldest first (0..1 on -60..0 dB), the peak as
/// "-6 dB" ("" none yet).
fn spur_zeigen(ui: &AppWindow, werte: &[f32], spitze: Option<f32>) {
    SPUR_MODELL.with(|m| {
        for (i, w) in werte.iter().enumerate().take(SPUR) {
            if m.row_data(i) != Some(*w) {
                m.set_row_data(i, *w);
            }
        }
    });
    ui.set_e_test_spitze(spitze_text(spitze).into());
}

/// "-6 dB" for a peak amplitude; a clipping one is "0 dB".
fn spitze_text(peak: Option<f32>) -> String {
    match peak {
        Some(p) if p > 0.0 => format!("{} dB", (20.0 * p.log10()).round().min(0.0) as i32),
        _ => String::new(),
    }
}

/// -60..0 dB as 0..1, the scale of the level track.
fn pegel_anteil(peak: f32) -> f32 {
    ((20.0 * peak.max(1e-5).log10() + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Records the microphone with these settings until the test is stopped
/// (or 15 s), then shows level figures, verdict and transcript in the
/// e-test-* properties. The settings use the saved values, the setup
/// assistant its unsaved ones.
fn test_starten(ui: &AppWindow, es: &Rc<RefCell<Einst>>, st: &Rc<RefCell<State>>, mic: String, gain: f64, entrauscht: bool) {
    if !DIENST.erreichbar() {
        return fehler(ui, &st.borrow(), tr("the service is not running."));
    }
    let flag = es.borrow().test_laeuft.clone();
    flag.store(true, Ordering::SeqCst);
    ui.set_e_test("laeuft".into());
    ui.set_e_test_pegel(0.0);
    ui.set_e_test_zeit("0:00".into());
    spur_zeigen(ui, &[0.0; SPUR], None);
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let post = |f: Box<dyn FnOnce(&AppWindow) + Send>| {
            let w = w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = w.upgrade() {
                    f(&ui)
                }
            });
        };
        let mut test = match dienst::MicTest::start(&DIENST, &mic, gain, entrauscht) {
            Ok(t) => t,
            Err(e) => {
                flag.store(false, Ordering::SeqCst);
                return post(Box::new(move |ui| test_ende(ui, Err(e.to_string()), entrauscht)));
            }
        };
        let start = Instant::now();
        let mut spur = vec![0.0f32; SPUR];
        let mut spitze: Option<f32> = None;
        // a forgotten test ends by itself
        while flag.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(15) {
            let l = test.pegel().unwrap_or(0.0) as f32;
            let pegel = pegel_anteil(l);
            spur.rotate_left(1);
            spur[SPUR - 1] = pegel;
            spitze = Some(spitze.unwrap_or(0.0).max(l));
            let s = start.elapsed().as_secs();
            let (werte, hoch) = (spur.clone(), spitze);
            post(Box::new(move |ui| {
                ui.set_e_test_pegel(pegel);
                spur_zeigen(ui, &werte, hoch);
                ui.set_e_test_zeit(format!("{}:{:02}", s / 60, s % 60).into());
            }));
            std::thread::sleep(Duration::from_millis(60));
        }
        flag.store(false, Ordering::SeqCst);
        // the track stands while the text is recognized
        post(Box::new(|ui| {
            ui.set_e_test("erkennt".into());
            ui.set_e_test_pegel(0.0);
        }));
        let r = test.stop().map_err(|e| e.to_string());
        post(Box::new(move |ui| test_ende(ui, r, entrauscht)));
    });
}

fn einstellungen_verbinden(ui: &AppWindow, st: &Rc<RefCell<State>>) {
    ui.set_e_test_spur(SPUR_MODELL.with(|m| ModelRc::from(m.clone())));
    let es = Rc::new(RefCell::new(Einst {
        cfg: settings::Settings::load(),
        modelle: modelle::Modelle::new(),
        mics: vec![],
        dienst_mics: vec![],
        neustart: Timer::default(),
        gpu: None,
        test_laeuft: Arc::new(AtomicBool::new(false)),
        test_wav: String::new(),
        test_spiel: None,
        fang: 0,
        eigene: false,
        sprachen: vec![],
        vulkan_test: false,
        vulkan_text: String::new(),
        onnx_test: false,
        onnx_text: String::new(),
    }));
    ui.set_e_anleitung(eigenes::anleitung().into());
    ui.global::<Assistent>().set_anleitung(eigenes::anleitung().into());
    {
        let e = es.borrow();
        ui.global::<T>().set_bewegt(!e.cfg.bool("reduce_motion", false));
        // the empty list acts out these chords
        kuerzel_zeigen(ui, &e.cfg);
    }
    {
        // 8 s of animation at the display's frame rate: once, not on every start with an empty archive
        let gesehen = {
            let es = es.clone();
            move || {
                let mut e = es.borrow_mut();
                if e.cfg.bool(VORFUEHRUNG_GESEHEN, false) {
                    return;
                }
                e.cfg.set_bool(VORFUEHRUNG_GESEHEN, true);
                if let Err(err) = e.cfg.save() {
                    eprintln!("{VORFUEHRUNG_GESEHEN} not saved: {err}");
                }
            }
        };
        let w = ui.as_weak();
        ui.on_vorfuehrung_gezeigt(move || {
            w.unwrap().set_vorfuehrung(false);
            gesehen();
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_wort_neu(move |falsch, richtig| {
            let ui = w.unwrap();
            {
                let mut e = es.borrow_mut();
                let mut woerter = e.cfg.replacements();
                if !eigenes::wort_dazu(&mut woerter, &falsch, &richtig) {
                    return;
                }
                e.cfg.set_replacements(&woerter);
                zeichne_einst(&ui, &mut e);
            }
            uebernehmen(&ui, &es, &st);
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_wort_loeschen(move |i| {
            let ui = w.unwrap();
            {
                let mut e = es.borrow_mut();
                let mut woerter = e.cfg.replacements();
                if i < 0 || i as usize >= woerter.len() {
                    return;
                }
                woerter.remove(i as usize);
                e.cfg.set_replacements(&woerter);
                zeichne_einst(&ui, &mut e);
            }
            uebernehmen(&ui, &es, &st);
        });
    }
    UI_STATE.with(|u| *u.borrow_mut() = Some((es.clone(), st.clone())));
    vulkan_von_selbst(ui);
    sound::verbinden(ui, &es, st);
    {
        let (w, es2, st2) = (ui.as_weak(), es.clone(), st.clone());
        let ai = es.borrow().cfg.ai();
        ki::verbinden(ui, ai, move |c| {
            let ui = w.upgrade().ok_or(tr("window closed"))?;
            {
                let mut e = es2.borrow_mut();
                e.cfg.set_ai(c);
                if let Err(err) = e.cfg.save() {
                    ki::laden(&ui, e.cfg.ai());
                    return Err(err.to_string());
                }
            }
            neustart_planen(&ui, &es2, &st2, 700);
            // NEU ZUSAMMENFASSEN follows the saved switch, which ki takes
            // over once this returns
            let (w, st3) = (ui.as_weak(), st2.clone());
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(ui) = w.upgrade() {
                    zeichne_blatt(&ui, &st3.borrow());
                }
            });
            Ok(())
        });
    }
    ui.set_e_karten(ModelRc::from(es.borrow().modelle.karten.clone()));
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_modell(move |aktion, i| {
            let ui = w.unwrap();
            modell_aktion(&ui, &es, &st, &aktion, i.max(0) as usize);
        });
    }
    {
        let es = es.clone();
        ui.on_e_modell_ordner(move || {
            let dir = es.borrow().modelle.dir.clone();
            let _ = std::fs::create_dir_all(&dir);
            std::thread::spawn(move || Command::new("xdg-open").arg(dir).stdout(Stdio::null()).stderr(Stdio::null()).status());
        });
    }
    {
        let (w, es) = (ui.as_weak(), es.clone());
        ui.on_e_oeffnen(move || {
            let ui = w.unwrap();
            let mut e = es.borrow_mut();
            // the file may have been edited by hand in the meantime
            e.cfg = settings::Settings::load();
            ki::laden(&ui, e.cfg.ai());
            e.gpu = settings::gpu();
            e.dienst_mics = settings::microphones();
            zeichne_einst(&ui, &mut e);
            gespraech::einst_laden(&ui, &e.cfg);
            let anzahl = UI_STATE.with(|u| u.borrow().clone()).map_or(0, |(_, st)| st.borrow().recs.iter().filter(|r| r.quelle.is_some()).count());
            daten::auffrischen(&ui, &e.cfg, anzahl);
            update::einst(&ui, &e.cfg);
            geraete::einst(&ui, &e.cfg);
            dienst_status(&ui);
            ui.set_e_kuerzel_hinweis("".into());
            ui.set_einstellungen_offen(true);
            ui.invoke_liste_fokus();
            // the sheet can take the focus once it slides in
            let w = ui.as_weak();
            Timer::single_shot(Duration::from_millis(60), move || {
                if let Some(ui) = w.upgrade()
                    && ui.get_einstellungen_offen()
                {
                    ui.invoke_einst_fokus();
                }
            });
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_wahl(move |key, i| {
            let ui = w.unwrap();
            let mut neue_sprache = false;
            {
                let mut e = es.borrow_mut();
                let i = i.max(0) as usize;
                match key.as_str() {
                    "paste_keys" => e.cfg.set_str("paste_keys", PASTE[i.min(2)]),
                    "snippet_audio_days" => e.cfg.set_int("snippet_audio_days", daten::FRISTEN[i.min(3)]),
                    "memo_now_max_secs" => {
                        e.cfg.remove("note_now_max_secs");
                        e.cfg.set_int("memo_now_max_secs", MEMO_SOFORT[i.min(3)]);
                    }
                    "ui_language" => {
                        let Some(code) = OBERFLAECHE.get(i) else { return };
                        e.cfg.set_str("ui_language", code);
                        sprache_anwenden(&e.cfg.ui_language_code());
                        neue_sprache = true;
                    }
                    "language" => match e.sprachen.get(i).cloned() {
                        Some(code) => e.cfg.set_str("language", &code),
                        None => return,
                    },
                    "vorlage" => match kuerzel::VORLAGEN.get(i) {
                        Some(p) => {
                            e.eigene = false;
                            if kuerzel::vorlage(&e.cfg) == i as i32 {
                                return zeichne_einst(&ui, &mut e);
                            }
                            kuerzel::anwenden(&mut e.cfg, p);
                            ui.set_e_kuerzel_hinweis("".into());
                        }
                        None => {
                            // nothing changes until a chord is captured
                            e.eigene = true;
                            return zeichne_einst(&ui, &mut e);
                        }
                    },
                    "mic" => match e.mics.get(i).map(|(n, _)| n.clone()) {
                        Some(n) if n.is_empty() => e.cfg.remove("mic"),
                        Some(n) => e.cfg.set_str("mic", &n),
                        None => return,
                    },
                    _ => return,
                }
                zeichne_einst(&ui, &mut e);
            }
            if neue_sprache {
                texte_neu(&ui);
            }
            if uebernehmen(&ui, &es, &st) {
                ui.invoke_quittiere(key);
            }
        });
    }
    {
        // the node API: into the config, then the service restarts
        let (es, st) = (es.clone(), st.clone());
        geraete::verbinden(ui, move |ui| {
            {
                let mut e = es.borrow_mut();
                let an = e.cfg.knoten().is_none();
                e.cfg.set_node_enabled(an);
            }
            if uebernehmen(ui, &es, &st) {
                ui.invoke_quittiere("node".into());
            }
            let e = es.borrow();
            geraete::einst(ui, &e.cfg);
            daten::auffrischen_verlaesst(ui, &e.cfg);
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_schalter(move |key, an| {
            let ui = w.unwrap();
            if key == "autostart" {
                if settings::set_service_enabled(an) {
                    ui.invoke_quittiere(key);
                } else {
                    fehler(&ui, &st.borrow(), tr("could not change autostart."));
                }
                return dienst_status(&ui);
            }
            if key == "vulkan" {
                return beschleunigung_schalten(&ui, &es, &st, Beschleunigung::Vulkan, an);
            }
            if key == "onnx_gpu" {
                return beschleunigung_schalten(&ui, &es, &st, Beschleunigung::OnnxGpu, an);
            }
            // the app's own settings: no service restart
            if key == "update_check" {
                let mut e = es.borrow_mut();
                update::schalten(&mut e.cfg, an);
                if let Err(err) = e.cfg.save() {
                    update::einst(&ui, &e.cfg);
                    return fehler(&ui, &st.borrow(), &trf("not saved: {error}", &[("error", &err)]));
                }
                update::einst(&ui, &e.cfg);
                update::zeigen(&ui);
                daten::auffrischen_verlaesst(&ui, &e.cfg);
                return ui.invoke_quittiere(key);
            }
            if key == "reduce_motion" {
                let mut e = es.borrow_mut();
                e.cfg.set_bool("reduce_motion", an);
                if let Err(err) = e.cfg.save() {
                    ui.global::<T>().set_bewegt(!e.cfg.bool("reduce_motion", false));
                    return fehler(&ui, &st.borrow(), &trf("not saved: {error}", &[("error", &err)]));
                }
                ui.global::<T>().set_bewegt(!an);
                return ui.invoke_quittiere(key);
            }
            {
                let mut e = es.borrow_mut();
                if key == "snippet_paste" && an && !e.cfg.doc_has("paste_keys") {
                    e.cfg.set_str("paste_keys", "ctrl+v");
                }
                e.cfg.set_bool(&key, an);
                zeichne_einst(&ui, &mut e);
            }
            if uebernehmen(&ui, &es, &st) {
                ui.invoke_quittiere(key);
            }
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.global::<Gespraech>().on_mein_name_fertig(move || {
            let ui = w.unwrap();
            let name = ui.global::<Gespraech>().get_mein_name().trim().to_string();
            {
                let mut e = es.borrow_mut();
                if e.cfg.string("my_name", "").trim() == name {
                    return;
                }
                if name.is_empty() { e.cfg.remove("my_name") } else { e.cfg.set_str("my_name", &name) }
            }
            if uebernehmen(&ui, &es, &st) {
                ui.invoke_quittiere("my_name".into());
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.global::<Gespraech>().on_vergessen(move |i| {
            gespraech::vergessen(&w.unwrap(), i, |ui| {
                sound::spiel(nurvoice_base::sound::Sound::Saved);
                ui.invoke_quittiere("meeting_names".into());
            });
        });
    }
    ui.on_e_zahl(|art, v| zahl(&art, v).into());
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_regler(move |key, v| {
            let ui = w.unwrap();
            {
                let mut e = es.borrow_mut();
                match key.as_str() {
                    "gpu_min_free_vram_mb" => e.cfg.set_int("gpu_min_free_vram_mb", (v as f64 * 1024.0).round() as i64),
                    "mic_gain_db" if v.round() == 0.0 => e.cfg.remove("mic_gain_db"),
                    "mic_gain_db" => e.cfg.set_float("mic_gain_db", v.round() as f64),
                    _ => return,
                }
                zeichne_einst(&ui, &mut e);
            }
            if uebernehmen(&ui, &es, &st) {
                // the slider makes no click of its own
                sound::spiel(nurvoice_base::sound::Sound::Saved);
                ui.invoke_quittiere(key);
            }
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_test_start(move || {
            let (mic, gain, entrauscht) = {
                let e = es.borrow();
                (e.cfg.mic(), e.cfg.mic_gain_db(), e.cfg.mic_denoise())
            };
            test_starten(&w.unwrap(), &es, &st, mic, gain, entrauscht);
        });
    }
    {
        let es = es.clone();
        ui.on_e_test_stop(move || es.borrow().test_laeuft.store(false, Ordering::SeqCst));
    }
    {
        let es = es.clone();
        ui.on_e_test_hoeren(move || {
            let wav = es.borrow().test_wav.clone();
            if !wav.is_empty() {
                // a second click starts the take again
                let spiel = sound::abspielen(Path::new(&wav));
                es.borrow_mut().test_spiel = spiel;
            }
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_konfig_bestaetigt(move || {
            let ui = w.unwrap();
            if let Err(err) = settings::reset_invalid(&settings::config_path()) {
                return fehler(&ui, &st.borrow(), &trf("not saved: {error}", &[("error", &err)]));
            }
            // Reload all controls, then wait for any active recording to finish.
            ui.invoke_e_oeffnen();
            neustart_planen(&ui, &es, &st, 0);
        });
    }
    {
        let (w, st) = (ui.as_weak(), st.clone());
        ui.on_e_neustart(move || {
            let ui = w.unwrap();
            ui.set_e_dienst(tr("STARTING").into());
            toast(&ui, &st.borrow(), tr("service starting."));
            let w = ui.as_weak();
            std::thread::spawn(move || {
                settings::restart_service();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        dienst_status(&ui);
                    }
                });
            });
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_kuerzel(move |welches| {
            let ui = w.unwrap();
            if welches == "meeting-aus" {
                return kuerzel_aendern(&ui, &es, &st, Target::Meeting, |c| kuerzel::setzen(c, Target::Meeting, None));
            }
            let Some(t) = kuerzel::ziel(&welches) else { return };
            if !DIENST.erreichbar() {
                ui.set_e_kuerzel_hinweis(tr("the service is not running.").into());
                return;
            }
            let fang = {
                let mut e = es.borrow_mut();
                e.fang += 1;
                e.fang
            };
            ui.set_e_faengt(welches.clone());
            ui.set_e_kuerzel_hinweis(tr("esc cancels.").into());
            let w = w.clone();
            std::thread::spawn(move || {
                let got = DIENST.kuerzel_fangen(20).ok();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = w.upgrade() else { return };
                    let Some((es, st)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
                    if es.borrow().fang != fang {
                        return;
                    }
                    ui.set_e_faengt("".into());
                    match got.as_deref() {
                        None => ui.set_e_kuerzel_hinweis(tr("the service did not answer.").into()),
                        Some("") => ui.set_e_kuerzel_hinweis("".into()),
                        Some(c) => kuerzel_aendern(&ui, &es, &st, t, |cfg| kuerzel::fangen(cfg, t, c)),
                    }
                });
            });
        });
    }
    {
        let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
        ui.on_e_geste(move |welches, i| {
            let ui = w.unwrap();
            let Some(t) = kuerzel::ziel(&welches) else { return };
            kuerzel_aendern(&ui, &es, &st, t, |c| kuerzel::geste(c, t, i));
        });
    }
    assistent::verbinden(ui);
    rechte::verbinden(ui);
    // screenshot aid: NV_FANG=snippet|memo|meeting starts the capture of that row
    // (in the settings or the assistant) after NV_FANG_AB ms, default 1500
    if let Ok(zeile) = std::env::var("NV_FANG") {
        let ab = std::env::var("NV_FANG_AB").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
        let w = ui.as_weak();
        Timer::single_shot(Duration::from_millis(ab), move || {
            let Some(ui) = w.upgrade() else { return };
            let g = ui.global::<Assistent>();
            if g.get_offen() { g.invoke_kuerzel(zeile.into()) } else { ui.invoke_e_kuerzel(zeile.into()) }
        });
    }
    if std::env::var("NV_EINSTELLUNGEN").is_ok() {
        ui.invoke_e_oeffnen();
    }
    // screenshot aid: NV_GESPRAECH=1 opens the conversation sheet
    if std::env::var("NV_GESPRAECH").is_ok() {
        let w = ui.as_weak();
        Timer::single_shot(Duration::from_millis(300), move || {
            if let Some(ui) = w.upgrade() {
                gespraech::oeffnen(&ui);
            }
        });
    }
    // screenshot aid: NV_EINST_ZU=ki (or another page, by its name in the rail) shows that page
    // (sprache, anleitung open those),
    // NV_KI=an,testen,modelle,liste,prompts
    // clicks through it as a user would (after the first layout)
    if std::env::var_os("NV_EINST_ZU").is_some() || std::env::var_os("NV_KI").is_some() {
        let w = ui.as_weak();
        Timer::single_shot(Duration::from_millis(400), move || {
            let Some(ui) = w.upgrade() else { return };
            let k = ui.global::<Ki>();
            for schritt in std::env::var("NV_KI").unwrap_or_default().split(',') {
                match schritt {
                    "an" => k.invoke_schalten(true),
                    "testen" => k.invoke_testen(),
                    "modelle" => k.invoke_modelle_laden(),
                    "liste" => k.set_titel_liste_offen(true),
                    "prompts" => k.set_prompts_offen(true),
                    _ => {}
                }
            }
            match std::env::var("NV_EINST_ZU").as_deref() {
                Ok("ki") => ui.invoke_zu_ki(),
                Ok(seite) if EINST_SEITEN.contains(&seite) => {
                    ui.set_e_seite(EINST_SEITEN.iter().position(|s| *s == seite).unwrap_or(0) as i32)
                }
                Ok("sprache") => {
                    ui.set_e_seite(2);
                    ui.set_sprachen_offen(true);
                }
                Ok("anleitung") => ui.set_anleitung_offen(true),
                _ => {}
            }
        });
    }
    // screenshot aid: NV_MODELL_LADEN=whisper-small starts that download as if
    // its card were clicked (HF_ENDPOINT and XDG_DATA_HOME point it elsewhere)
    if let Ok(id) = std::env::var("NV_MODELL_LADEN") {
        let w = ui.as_weak();
        Timer::single_shot(Duration::from_millis(600), move || {
            let (Some(ui), Some((es, st))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
            let i = es.borrow().modelle.ziele.iter().position(|z| *z == modelle::Ziel::Katalog(id.clone()));
            if let Some(i) = i {
                modell_aktion(&ui, &es, &st, "laden", i);
            }
        });
    }
    // screenshot aid: NV_MIKROTEST=laeuft|fertig shows the test without a microphone
    match std::env::var("NV_MIKROTEST").as_deref() {
        Ok("laeuft") => {
            ui.set_e_test("laeuft".into());
            ui.set_e_test_pegel(0.72);
            ui.set_e_test_zeit("0:03".into());
            spur_zeigen(ui, &beispiel_spur(), Some(0.71));
        }
        Ok("fertig") => test_ende(
            ui,
            Ok(MicTestResult {
                stats: nurvoice_base::ipc::MicStats { secs: 3.0, peak_db: -3.1, speech_db: -14.2, noise_db: -58.0, clipped_pct: 0.0, wav: String::new() },
                text: Some(tr("Okay, so the main issue is that the websocket connection drops and then the client does not reconnect cleanly.").into()),
                error: None,
            }),
            false,
        ),
        // a real test against the daemon, started as if clicked
        Ok("start") => ui.invoke_e_test_start(),
        _ => {}
    }
    // screenshot aid: NV_TASTEN=tab,tab,return types these keys, one every
    // 300 ms from NV_TASTEN_AB ms on (default 1500): tab, backtab, return,
    // escape, space, up, down, or a single character; "links:X:Y" and
    // "rechts:X:Y" click that button there, "doppel:MS:X:Y" clicks twice, MS
    // apart, "nix" waits
    if let Ok(tasten) = std::env::var("NV_TASTEN") {
        let ab = std::env::var("NV_TASTEN_AB").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
        let folge: Vec<String> = tasten.split(',').filter(|t| !t.is_empty()).map(String::from).collect();
        for (i, t) in folge.into_iter().enumerate() {
            let w = ui.as_weak();
            Timer::single_shot(Duration::from_millis(ab + 300 * i as u64), move || {
                use slint::platform::{Key, WindowEvent};
                let Some(ui) = w.upgrade() else { return };
                if t == "nix" {
                    return;
                }
                let zahlen = |p: &str| -> Vec<f32> { p.split(':').map(|v| v.parse().unwrap_or(0.0)).collect() };
                let klick = |ui: &AppWindow, x: f32, y: f32, button: slint::platform::PointerEventButton| {
                    let position = slint::LogicalPosition::new(x, y);
                    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                    ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
                    ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
                };
                if let Some((art, p)) = t.split_once(':').filter(|(art, _)| matches!(*art, "links" | "rechts" | "doppel")) {
                    use slint::platform::PointerEventButton::{Left, Right};
                    match (art, &zahlen(p)[..]) {
                        ("doppel", &[ms, x, y]) => {
                            klick(&ui, x, y, Left);
                            let w = ui.as_weak();
                            Timer::single_shot(Duration::from_millis(ms as u64), move || {
                                if let Some(ui) = w.upgrade() {
                                    klick(&ui, x, y, Left);
                                }
                            });
                        }
                        (art, &[x, y]) => klick(&ui, x, y, if art == "links" { Left } else { Right }),
                        _ => eprintln!("NV_TASTEN: {t}"),
                    }
                    return;
                }
                let text: SharedString = match t.as_str() {
                    "tab" => Key::Tab.into(),
                    "backtab" => Key::Backtab.into(),
                    "return" => Key::Return.into(),
                    "up" => Key::UpArrow.into(),
                    "down" => Key::DownArrow.into(),
                    "delete" => Key::Delete.into(),
                    "escape" => Key::Escape.into(),
                    "space" => " ".into(),
                    c => c.into(),
                };
                ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                ui.window().dispatch_event(WindowEvent::KeyReleased { text });
            });
        }
    }
    // screenshot aid: NV_GROESSE=1440x1600
    if let Some((w, h)) = std::env::var("NV_GROESSE").ok().and_then(|g| { let (w, h) = g.split_once('x')?; Some((w.parse().ok()?, h.parse().ok()?)) }) {
        ui.window().set_size(slint::LogicalSize::new(w, h));
    }
}

/// Switches the Rust texts and the compiled-in Slint translation to `code`;
/// a language without a catalog shows English.
fn sprache_anwenden(code: &str) {
    nurvoice_base::i18n::set_language(code);
    let catalog = nurvoice_base::i18n::catalog();
    if let Err(e) = slint::select_bundled_translation(if catalog == "en" { "" } else { catalog }) {
        eprintln!("translation {catalog}: {e}");
    }
}

/// Draws again everything that holds texts made in Rust, after the
/// interface language changed: the Slint texts follow by themselves.
fn texte_neu(ui: &AppWindow) {
    let Some((es, st)) = UI_STATE.with(|u| u.borrow().clone()) else { return };
    {
        let st = st.borrow();
        zeichne_liste(ui, &st);
        if st.offen.is_some() {
            zeichne_blatt(ui, &st);
        }
    }
    dienst_status(ui);
    {
        let mut e = es.borrow_mut();
        zeichne_einst(ui, &mut e);
        update::einst(ui, &e.cfg);
        daten::auffrischen_verlaesst(ui, &e.cfg);
    }
    geraete::texte_neu(ui);
    ki::texte_neu(ui);
    assistent::texte_neu(ui);
    gespraech::texte_neu(ui);
}

/// A level track as speech draws it, for screenshots: a pause, three
/// words, one of them touching -3 dB.
fn beispiel_spur() -> Vec<f32> {
    (0..SPUR)
        .map(|i| {
            let t = i as f32;
            let wort = |a: f32, b: f32, h: f32| if t >= a && t < b { h * (0.55 + 0.45 * ((t - a) * 1.7).sin().abs()) } else { 0.0 };
            (0.12 + wort(14.0, 30.0, 0.8) + wort(34.0, 47.0, 0.95) + wort(52.0, 66.0, 0.7)).min(0.95)
        })
        .collect()
}

/// The choices of the interface language, in the order of the settings row.
pub(crate) const OBERFLAECHE: [&str; 3] = [nurvoice_base::i18n::SYSTEM, "en", "de"];

/// `--recording ID` among the arguments.
fn aufnahme_aus(mut args: impl Iterator<Item = String>) -> Option<i64> {
    args.find(|a| a == "--recording")?;
    args.next()?.parse().ok()
}

fn main() {
    nurvoice_platform::harden_dll_search();
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("nurvoice {}", nurvoice_base::VERSION);
        return;
    }
    nurvoice_base::crash::install("nurvoice-ui", nurvoice_base::VERSION);
    for (dir, e) in nurvoice_base::paths::make_private() {
        eprintln!("{} stays readable for other users: {e}", dir.display());
    }
    let off = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    // the software renderer draws the same picture with a third of the memory
    // and a faster first frame; SLINT_BACKEND still picks another one.
    // Not on Windows: there it presents only the damaged regions, and a
    // repaint Windows asks for (alt-tab back) has none, so the window stays
    // blank apart from whatever hovers until it is moved. FemtoVG redraws whole.
    if cfg!(not(windows))
        && std::env::var_os("SLINT_BACKEND").is_none()
        && let Err(e) = slint::BackendSelector::new().renderer_name("software".into()).select()
    {
        eprintln!("software renderer: {e}");
    }
    let ui = AppWindow::new().unwrap();
    // a config from before the language choice keeps its interface; the copy stays next to it
    match settings::migrate_ui_language() {
        Ok(Some(backup)) => eprintln!("ui_language written into the config; the previous file is {}", backup.display()),
        Ok(None) => {}
        Err(e) => eprintln!("ui_language not written: {e}"),
    }
    // before anything builds texts in Rust (the examples below)
    sprache_anwenden(&settings::Settings::load().ui_language_code());
    nurvoice_base::datetime::set_hour12(nurvoice_platform::locale::hour12());
    // after the platform exists, before the window is shown; matches nurvoice.desktop for the taskbar icon
    if let Err(e) = slint::set_xdg_app_id("nurvoice") { eprintln!("app id: {e}"); }
    let status = DIENST.status().ok();
    let (recs, erreichbar, alles_da) = match DIENST.seite(LISTE_SEITE, None, None) {
        Ok(z) => {
            let alles = z.len() < LISTE_SEITE as usize;
            (z.into_iter().map(Rec::from).collect::<Vec<_>>(), true, alles)
        }
        Err(e) => {
            eprintln!("{e}");
            (vec![], false, false)
        }
    };
    let vor = recs.iter().map(|r| (r.created, r.id)).min();
    let s = Rc::new(RefCell::new(State {
        recs: recs.into_iter().chain(beispiele()).collect(),
        off,
        bereich: std::env::var("NV_BEREICH").unwrap_or_else(|_| "aufnahmen".into()),
        query: String::new(),
        tag: String::new(),
        sort: 0,
        markiert: None,
        offen: None,
        notizen: HashMap::new(),
        naechste_notiz: NOTIZ_ID + 100,
        spiel: None,
        timer: Timer::default(),
        toast: Timer::default(),
        angefordert: HashMap::new(),
        freigaben: HashMap::new(),
        abgleich: Timer::default(),
        abgleich_laeuft: false,
        abo: Abo::Offen,
        vor,
        alles_da,
        seite_laeuft: false,
        treffer: None,
        katalog: nurvoice_models::Catalog::load().0,
        modelle_dir: nurvoice_models::models_dir(),
        wahl: vec![],
        wahl_aktiv: None,
    }));
    if std::env::var("NV_DUNKEL").is_ok() {
        ui.global::<T>().set_dunkel(true);
    }
    kopf_zeigen(&ui, status.as_ref());
    // read by the empty list's stage once the event loop runs
    ui.set_vorfuehrung(!settings::Settings::load().bool(VORFUEHRUNG_GESEHEN, false));
    zeichne_liste(&ui, &s.borrow());

    let oeffne = {
        let (w, s) = (ui.as_weak(), s.clone());
        move |id: i64| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            stop(&ui, &mut st);
            merke_notiz(&ui, &mut st);
            st.offen = Some(id);
            st.markiert = Some(id);
            fassungen_laden(&mut st, id);
            modelle_auffrischen(&ui, &mut st);
            let frei = id >= NOTIZ_ID;
            ui.set_d_reiter(erster_reiter(&st, id).into());
            zeichne_blatt(&ui, &st);
            ui.set_offen(true);
            if frei { ui.invoke_notiz_fokus() } else { ui.invoke_liste_fokus() }
            drop(st);
            offene_gelesen(&s);
        }
    };
    {
        let o = oeffne.clone();
        ui.on_oeffnen(move |id| o(id as i64));
    }
    {
        let (o, s) = (oeffne.clone(), s.clone());
        ui.on_oeffne_markiert(move || {
            let id = { let st = s.borrow(); st.markiert.or_else(|| st.sichtbar().first().map(|r| r.id)) };
            if let Some(id) = id { o(id); }
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_schliessen(move || {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            stop(&ui, &mut st);
            merke_notiz(&ui, &mut st);
            st.offen = None;
            ui.set_offen(false);
            zeichne_liste(&ui, &st);
            ui.invoke_liste_fokus();
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_blaettern(move |d| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            let next = {
                let rows = st.sichtbar();
                let i = rows.iter().position(|r| Some(r.id) == st.offen).unwrap_or(0) as i32 + d;
                (i >= 0 && (i as usize) < rows.len()).then(|| rows[i as usize].id)
            };
            if let Some(id) = next {
                stop(&ui, &mut st);
                merke_notiz(&ui, &mut st);
                st.offen = Some(id);
                st.markiert = Some(id);
                fassungen_laden(&mut st, id);
                modelle_auffrischen(&ui, &mut st);
                ui.set_d_reiter(erster_reiter(&st, id).into());
                zeichne_blatt(&ui, &st);
                drop(st);
                offene_gelesen(&s);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_markieren(move |d| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            let next = {
                let rows = st.sichtbar();
                let i = rows.iter().position(|r| Some(r.id) == st.markiert).map(|i| i as i32 + d).unwrap_or(0);
                rows.get(i.clamp(0, rows.len() as i32 - 1) as usize).map(|r| r.id)
            };
            st.markiert = next;
            zeichne_liste(&ui, &st);
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_bereich_waehlen(move |b| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            st.bereich = b.to_string();
            st.tag.clear();
            st.markiert = None;
            zeichne_liste(&ui, &st);
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_suche(move |q| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            st.query = q.to_string();
            zeichne_liste(&ui, &st);
            drop(st);
            suchen(&ui, q.to_string());
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_liste_ende(move || mehr_laden(&w.unwrap(), &s));
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_tag_waehlen(move |t| {
            let mut st = s.borrow_mut();
            st.tag = if st.tag == t.as_str() { String::new() } else { t.to_string() };
            zeichne_liste(&w.unwrap(), &st);
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_sortieren(move || {
            let mut st = s.borrow_mut();
            st.sort = (st.sort + 1) % SORT.len();
            zeichne_liste(&w.unwrap(), &st);
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_play(move |von_vorn| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            let Some(id) = st.offen else { return };
            let laeuft = st.spiel.as_ref().map(|(i, _, _)| *i) == Some(id);
            stop(&ui, &mut st);
            if laeuft && !von_vorn {
                return;
            }
            let r = st.recs.iter().find(|r| r.id == id).unwrap().clone();
            let child = match r.quelle {
                None => None,
                Some(_) => sound::abspielen(&audio_datei(&r)),
            };
            let len = if r.demo { r.duration_ms.min(12000) } else { r.duration_ms } as f32;
            st.spiel = Some((id, Instant::now(), child));
            ui.set_d_spielt(true);
            let (w2, s2) = (w.clone(), s.clone());
            st.timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
                let ui = w2.unwrap();
                let Ok(mut st) = s2.try_borrow_mut() else { return };
                let Some((_, t0, _)) = &st.spiel else { return };
                let pos = t0.elapsed().as_millis() as f32 / len;
                if pos >= 1.0 {
                    stop(&ui, &mut st);
                    return;
                }
                ui.set_d_pos(pos);
                ui.set_d_zeit(mmss((pos * r.duration_ms as f32) as u64).into());
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_kopieren(move |mit_zeit| {
            let ui = w.unwrap();
            let st = s.borrow();
            let Some(r) = st.offen.and_then(|id| st.recs.iter().find(|r| r.id == id)) else { return };
            let Some(text) = &r.text else { return hinweis(&ui, &st, tr("no text.")) };
            let t = if mit_zeit { format!("[{}] {text}", st.wann(r.created)) } else { text.clone() };
            if let Err(e) = zwischenablage().set_text(&t) {
                return fehler(&ui, &st, &trf("not copied: {error}", &[("error", &format!("{e:#}"))]));
            }
            sound::spiel(nurvoice_base::sound::Sound::Saved);
            // a free note has no KOPIEREN key to confirm on
            if ui.get_d_art() == "notiz" {
                toast(&ui, &st, tr("copied."));
            } else {
                ui.invoke_quittiere("kopieren".into());
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_zitieren(move |a, b, ziel| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            let text = ui.get_d_text().to_string();
            let (a, b) = (a.min(b).max(0) as usize, a.max(b).max(0) as usize);
            let (a, b) = (a.min(text.len()), b.min(text.len()));
            if a == b || !text.is_char_boundary(a) || !text.is_char_boundary(b) {
                return hinweis(&ui, &st, tr("select some text first."));
            }
            let zitat = text[a..b].trim().lines().map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n");
            if ziel == "eigene" {
                ui.set_d_notiz(mit_absatz(ui.get_d_notiz().to_string(), &zitat).into());
                ui.set_d_reiter("notiz".into());
                ui.invoke_notiz_fokus();
                return toast(&ui, &st, tr("quote in this recording's note."));
            }
            // a free note gets a source line, so the quote still says where it came from
            let Some(r) = st.offen.and_then(|id| st.recs.iter().find(|r| r.id == id)) else { return };
            let quelle = format!("> — {}, {}", r.title.clone().unwrap_or_else(|| kind_wort(&r.kind).into()), st.wann(r.created));
            let block = format!("{zitat}\n{quelle}");
            let jetzt = OffsetDateTime::now_utc().unix_timestamp();
            let ziel_id = if ziel == "letzte" { st.letzte_notiz().map(|n| n.id) } else { None };
            let titel = match ziel_id.and_then(|id| st.recs.iter_mut().find(|r| r.id == id)) {
                Some(n) => {
                    n.text = Some(mit_absatz(n.text.take().unwrap_or_default(), &block));
                    n.created = jetzt;
                    n.title.clone().unwrap_or_else(|| tr("untitled").into())
                }
                None => {
                    let id = st.naechste_notiz;
                    st.naechste_notiz += 1;
                    let text = mit_absatz(String::new(), &block);
                    st.recs.push(Rec { id, kind: "notiz".into(), created: jetzt, duration_ms: 0, status: "done".into(), title: titel_aus(&text), text: Some(text), versions: vec![], peaks: vec![], tags: vec![], notizen: None, ki_status: None, ki_fehler: None, demo: false, aktuell: None, quelle: None, vorschau: None, gezeigt: None });
                    tr("new note").into()
                }
            };
            ui.set_letzte_notiz(st.letzte_notiz().map(|n| n.title.clone().unwrap_or_else(|| tr("untitled").into())).unwrap_or_default().into());
            toast(&ui, &st, &trf("quote in “{title}”.", &[("title", &titel)]));
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_fassung_waehlen(move |i| {
            let ui = w.unwrap();
            let mut st = s.borrow_mut();
            let Some(id) = st.offen else { return };
            let Some(r) = st.recs.iter_mut().find(|r| r.id == id) else { return };
            // the list shows newest first
            let Some(k) = r.versions.len().checked_sub(1 + i.max(0) as usize) else { return };
            let Some(t) = r.versions[k].text.clone() else {
                return fehler(&ui, &st, tr("version not loaded."));
            };
            // the daemon's recordings: the archive and the note file show it from now on
            if r.quelle.is_some() {
                let tid = r.versions[k].id;
                drop(st);
                return fassung_beim_dienst(&ui, id, tid, k);
            }
            r.aktuell = Some(k);
            r.text = Some(t);
            zeichne_blatt(&ui, &st);
            toast(&ui, &st, &trf("version {n} is current now.", &[("n", &(k + 1))]));
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_transkribieren(move || {
            let ui = w.unwrap();
            let Some((id, status, fassungen, modell)) = ({
                let st = s.borrow();
                // another installed model than the service's own, if one is picked
                let gewaehlt = usize::try_from(ui.get_d_modell()).ok().filter(|i| Some(*i) != st.wahl_aktiv);
                let modell = gewaehlt.and_then(|i| st.wahl.get(i).cloned());
                st.offen
                    .and_then(|id| st.recs.iter().find(|r| r.id == id))
                    .map(|r| (r.id, r.status.clone(), r.versions.len(), modell))
            }) else {
                return;
            };
            let r = match status.as_str() {
                "queued" | "failed" => DIENST.jetzt_transkribieren(Some(id)).map(|_| tr("transcribing now.").to_string()),
                _ => {
                    let params = match &modell {
                        Some((_, wert)) => serde_json::json!({ "model": wert }),
                        None => serde_json::json!({}),
                    };
                    DIENST.neu_transkribieren(id, params).map(|_| {
                        s.borrow_mut().angefordert.insert(id, fassungen);
                        match modell {
                            Some((label, _)) => trf("new version with {model} requested.", &[("model", &label)]),
                            None => tr("new version requested.").to_string(),
                        }
                    })
                }
            };
            match r {
                Ok(t) => {
                    let mut st = s.borrow_mut();
                    if let Some(r) = st.recs.iter_mut().find(|r| r.id == id && r.status != "done") {
                        r.status = "transcribing".into();
                    }
                    zeichne_blatt(&ui, &st);
                    toast(&ui, &st, &t);
                }
                Err(e) => fehler(&ui, &s.borrow(), &trf("service: {error}", &[("error", &e)])),
            }
            abgleichen(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_alle_jetzt(move || {
            let ui = w.unwrap();
            match DIENST.jetzt_transkribieren(None) {
                Ok(()) => toast(&ui, &s.borrow(), tr("transcribing the waiting ones.")),
                Err(e) => fehler(&ui, &s.borrow(), &trf("service: {error}", &[("error", &e)])),
            }
            abgleichen(&ui, &s);
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_ki_abbrechen({
            let (w, s) = (w.clone(), s.clone());
            move || {
                let Some(id) = s.borrow().offen.filter(|id| *id < NOTIZ_ID && *id > 0) else { return };
                let w = w.clone();
                std::thread::spawn(move || {
                    let r = DIENST.ki_abbrechen(id);
                    let _ = slint::invoke_from_event_loop(move || {
                        let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
                        if let Err(e) = r {
                            fehler(&ui, &s.borrow(), &ki::fehlertext(&e));
                        }
                        abgleichen(&ui, &s);
                    });
                });
            }
        });
        ui.on_neu_zusammenfassen(move || {
            let ui = w.unwrap();
            let Some(id) = s.borrow().offen.filter(|id| *id < NOTIZ_ID && *id > 0) else { return };
            match DIENST.neu_zusammenfassen(id) {
                Ok(()) => {
                    let mut st = s.borrow_mut();
                    if let Some(r) = st.recs.iter_mut().find(|r| r.id == id) {
                        r.ki_status = Some("queued".into());
                    }
                    zeichne_blatt(&ui, &st);
                    toast(&ui, &st, tr("summarizing again."));
                }
                Err(e) => fehler(&ui, &s.borrow(), &ki::fehlertext(&e)),
            }
            abgleichen(&ui, &s);
        });
    }
    {
        let (w, s, o) = (ui.as_weak(), s.clone(), oeffne.clone());
        ui.on_neue_notiz(move || {
            let id = {
                let mut st = s.borrow_mut();
                let id = st.naechste_notiz;
                st.naechste_notiz += 1;
                let jetzt = OffsetDateTime::now_utc().unix_timestamp();
                st.recs.push(Rec { id, kind: "notiz".into(), created: jetzt, duration_ms: 0, status: "done".into(), title: None, text: Some(String::new()), versions: vec![], peaks: vec![], tags: vec![], notizen: None, ki_status: None, ki_fehler: None, demo: false, aktuell: None, quelle: None, vorschau: None, gezeigt: None });
                st.bereich = "notizen".into();
                zeichne_liste(&w.unwrap(), &st);
                id
            };
            o(id);
        });
    }

    einstellungen_verbinden(&ui, &s);
    daten::verbinden(&ui);
    feedback::verbinden(&ui);
    lizenzen::verbinden(&ui);
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_loeschen(move |id| {
            let ui = w.unwrap();
            let st = s.borrow();
            let id = if id >= 0 { Some(id as i64) } else { st.offen.or(st.markiert) };
            let Some(r) = id.and_then(|id| st.recs.iter().find(|r| r.id == id && r.quelle.is_some())) else { return };
            let was = listen_titel(r)
                .or_else(|| r.zeile().map(|t| titel_aus(t).unwrap_or_default()))
                .filter(|t| !t.is_empty())
                .map(|t| format!("“{}”", anriss(&t)))
                .unwrap_or_else(|| kind_wort(&r.kind).to_string());
            let audio = audio_datei(r).exists();
            daten::frage_eine(&ui, r.id, &was, audio && r.hat_text());
        });
    }
    {
        let w = ui.as_weak();
        ui.on_freigeben(move |id, an| {
            let id = id as i64;
            let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
            {
                let mut st = s.borrow_mut();
                // one change at a time: the answer to the last one is still out
                if st.freigaben.contains_key(&id) {
                    return;
                }
                st.freigaben.insert(id, an);
                zeichne_freigabe(&ui, &st);
            }
            let w = w.clone();
            std::thread::spawn(move || {
                let r = DIENST.freigeben(id, an);
                let _ = slint::invoke_from_event_loop(move || {
                    let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
                    let mut st = s.borrow_mut();
                    st.freigaben.remove(&id);
                    match r {
                        Ok(neu) => {
                            // the event brings the row as well, before or after this
                            if let Some(q) = st.recs.iter_mut().find(|r| r.id == id).and_then(|r| r.quelle.as_mut()) {
                                q.share = Some(neu);
                            }
                            zeichne_liste(&ui, &st);
                        }
                        Err(e) => fehler(&ui, &st, &trf("sharing not changed: {error}", &[("error", &e)])),
                    }
                    zeichne_freigabe(&ui, &st);
                });
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_tags_setzen(move |text| {
            let Some(id) = s.borrow().offen else { return };
            let tags = tags_aus(&text);
            let w = w.clone();
            std::thread::spawn(move || {
                let r = DIENST.tags_setzen(id, tags.clone());
                let _ = slint::invoke_from_event_loop(move || {
                    let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
                    let mut st = s.borrow_mut();
                    match r {
                        Ok(()) => {
                            // the event brings the row as well; until then the sheet shows it
                            if let Some(r) = st.recs.iter_mut().find(|r| r.id == id) {
                                r.tags = tags;
                            }
                            zeichne_liste(&ui, &st);
                            if st.offen == Some(id) {
                                zeichne_blatt(&ui, &st);
                            }
                        }
                        Err(e) => fehler(&ui, &st, &trf("tags not saved: {error}", &[("error", &e)])),
                    }
                });
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.global::<Gespraech>().on_stimme_name(move |i, name| {
            let st = s.borrow();
            let Some(id) = st.offen else { return };
            let Some(info) = st.recs.iter().find(|r| r.id == id).and_then(|r| r.quelle.as_ref()?.meeting.clone()) else { return };
            let Some((neu, me, others, voices)) = gespraech::umbenennen(&info, i as usize, &name) else { return };
            drop(st);
            let w = w.clone();
            std::thread::spawn(move || {
                let r = DIENST.sprecher(id, me, others, voices);
                let _ = slint::invoke_from_event_loop(move || {
                    let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
                    let mut st = s.borrow_mut();
                    match r {
                        Ok(()) => {
                            // the transcript has the new names in every version now
                            if let Some(r) = st.recs.iter_mut().find(|r| r.id == id) {
                                if let Some(q) = r.quelle.as_mut() {
                                    q.meeting = Some(neu);
                                }
                                r.versions.clear();
                            }
                            fassungen_laden(&mut st, id);
                            zeichne_liste(&ui, &st);
                            if st.offen == Some(id) {
                                zeichne_blatt(&ui, &st);
                            }
                            toast(&ui, &st, tr("name saved."));
                        }
                        Err(e) => fehler(&ui, &st, &trf("name not saved: {error}", &[("error", &e)])),
                    }
                });
            });
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.global::<Gespraech>().on_stimme_hoeren(move |i| {
            let ui = w.unwrap();
            let st = s.borrow();
            let Some(r) = st.offen.and_then(|id| st.recs.iter().find(|r| r.id == id)) else { return };
            let Some(info) = r.quelle.as_ref().and_then(|q| q.meeting.as_ref()) else { return };
            if let Some(gespraech::Zeile::Stimme(v)) = gespraech::zeilen_von(info).get(i as usize).copied() {
                gespraech::hoeren(&ui, r.id, v, &info.voices[v], &spur_datei(r, 1));
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_als_notiz(move || {
            let Some(id) = s.borrow().offen else { return };
            let w = w.clone();
            std::thread::spawn(move || {
                let r = DIENST.als_notiz(id);
                let _ = slint::invoke_from_event_loop(move || {
                    let (Some(ui), Some((_, s))) = (w.upgrade(), UI_STATE.with(|u| u.borrow().clone())) else { return };
                    let mut st = s.borrow_mut();
                    match r {
                        Ok(pfad) => {
                            if let Some(q) = st.recs.iter_mut().find(|r| r.id == id).and_then(|r| r.quelle.as_mut()) {
                                q.note = Some(pfad.clone());
                            }
                            if st.offen == Some(id) {
                                zeichne_blatt(&ui, &st);
                            }
                            toast(&ui, &st, &trf("kept as note: {path}", &[("path", &pfad)]));
                        }
                        Err(e) => fehler(&ui, &st, &trf("not kept: {error}", &[("error", &e)])),
                    }
                });
            });
        });
    }
    {
        let s = s.clone();
        ui.on_notiz_datei_oeffnen(move || {
            let st = s.borrow();
            let datei = st.offen.and_then(|id| st.recs.iter().find(|r| r.id == id)).and_then(|r| r.quelle.as_ref()?.note.clone());
            if let Some(p) = datei.and_then(|d| daten::notiz_datei(&d)) {
                daten::zeigen(&p);
            }
        });
    }
    {
        let (w, s) = (ui.as_weak(), s.clone());
        ui.on_exportieren(move || {
            let id = s.borrow().offen;
            if let Some(id) = id {
                daten::exportieren(&w.unwrap(), Some(id));
            }
        });
    }
    {
        let (s1, s2) = (s.clone(), s.clone());
        gespraech::verbinden(&ui, gespraech::Haken {
            melden: Box::new(move |ui, text, fehl| melden(ui, &s1.borrow(), text, if fehl { Art::Fehler } else { Art::Erledigt })),
            gespeichert: Box::new(move |ui| abgleichen(ui, &s2)),
        });
    }
    // status, new recordings and finished transcriptions come as events; a
    // daemon from before events is asked in intervals instead (abgleich_planen)
    abo_starten(ui.as_weak());
    {
        let s = s.clone();
        fenster::beobachten(&ui, move || {
            // a click on a notification brings the focus first and its
            // recording a moment later: the one still open was not looked at
            let s = s.clone();
            Timer::single_shot(Duration::from_secs(1), move || {
                if fenster::aktiv() {
                    offene_gelesen(&s);
                }
            });
        });
    }
    // started by a click on a notification (nurvoice_platform::tray::launch_app)
    if let Some(id) = aufnahme_aus(std::env::args().skip(1)) {
        aufnahme_zeigen(&ui, Some(id));
    }
    if !erreichbar {
        hinweis(&ui, &s.borrow(), tr("service not reachable."));
    }
    ui.invoke_liste_fokus();
    // a crash report nobody has seen: offered once
    daten::absturz_anbieten(&ui);
    update::verbinden(&ui);
    update::beim_start(&ui);
    // screenshot aid: NV_DATEN=alles asks before deleting everything, loeschen
    // before deleting the open or marked recording; export,diagnose run those
    // (after the first layout, like NV_EINST_ZU); update-weg closes the
    // update line, update-jetzt is CHECK NOW
    if let Ok(was) = std::env::var("NV_DATEN") {
        let w = ui.as_weak();
        let ab = std::env::var("NV_DATEN_AB").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
        Timer::single_shot(Duration::from_millis(ab), move || {
            let Some(ui) = w.upgrade() else { return };
            for schritt in was.split(',') {
                match schritt {
                    "alles" => ui.global::<Daten>().invoke_alles_loeschen(),
                    "loeschen" => ui.invoke_loeschen(-1),
                    "export" => ui.global::<Daten>().invoke_exportieren(),
                    "diagnose" => ui.global::<Daten>().invoke_diagnose(),
                    "notiz" => ui.global::<Daten>().invoke_notiz_schalten(),
                    "audio" => ui.global::<Daten>().invoke_notiz_audio_schalten(),
                    "behalten" => ui.invoke_als_notiz(),
                    "tags-offen" => ui.set_d_tags_offen(true),
                    "update-weg" => ui.global::<Neuheit>().invoke_wegklicken(),
                    "update-jetzt" => ui.global::<Neuheit>().invoke_jetzt(),
                    s => {
                        if let Some(t) = s.strip_prefix("tag=") {
                            ui.invoke_tag_waehlen(t.into());
                        } else if let Some(t) = s.strip_prefix("tags=") {
                            ui.invoke_tags_setzen(t.replace('+', " ").into());
                        } else if let Some(i) = s.strip_prefix("fassung=").and_then(|i| i.parse().ok()) {
                            ui.invoke_fassung_waehlen(i);
                        } else if let Some((i, name)) = s.strip_prefix("sprecher=").and_then(|v| v.split_once(':')) {
                            // a speaker's name as if typed and confirmed: "sprecher=1:Anna"
                            if let Ok(i) = i.parse() {
                                ui.global::<Gespraech>().invoke_stimme_name(i, name.replace('+', " ").into());
                            }
                        } else if let Some(i) = s.strip_prefix("hoeren=").and_then(|i| i.parse().ok()) {
                            ui.global::<Gespraech>().invoke_stimme_hoeren(i);
                        }
                    }
                }
            }
        });
    }
    // first start, or set up without a usable model: the setup assistant
    if std::env::var_os("NV_ASSISTENT").is_none() && assistent::beim_start() {
        assistent::oeffnen(&ui);
    }
    if let Ok(id) = std::env::var("NV_OFFEN") {
        if let Ok(id) = id.parse() { oeffne(id); }
        if let Ok(r) = std::env::var("NV_REITER") { ui.set_d_reiter(r.into()); }
        // test aid: NV_SPIELEN=1 plays the opened recording (tests/ui-playback.sh)
        if std::env::var_os("NV_SPIELEN").is_some() {
            ui.invoke_play(true);
        }
        // screenshot aid: quote the first sentence as if selected by hand
        if std::env::var("NV_ZITAT").is_ok() {
            let n = ui.get_d_text().find('.').map(|i| i + 1).unwrap_or(0) as i32;
            let ziel = if std::env::var("NV_ZITAT").as_deref() == Ok("frei") { "letzte" } else { "eigene" };
            ui.invoke_zitieren(0, n, ziel.into());
            let mut notiz = ui.get_d_notiz().to_string();
            notiz.push_str(tr("I see it the same way: after the merge the diff is final."));
            ui.set_d_notiz(notiz.into());
        }
    }
    // The loop also ends with an error when the display goes away under the
    // window (logout, shutdown, a compositor restart: "Broken pipe" on the
    // Wayland socket). That ends the session, it is no fault of the app, so
    // it leaves a line in the log instead of a crash report.
    let lief = ui.run();
    let mut st = s.borrow_mut();
    stop(&ui, &mut st);
    if let Err(e) = lief {
        eprintln!("window system gone, quitting: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_untitled_recording_is_named_by_its_start() {
        assert_eq!(anriss("Sort the shopping list"), "Sort the shopping list");
        let lang = "the client drops the websocket connection and does not reconnect cleanly after the deploy";
        assert_eq!(anriss(lang), "the client drops the websocket connection and does not…");
        assert!(anriss(&"ä".repeat(200)).chars().count() <= 61);
    }

    #[test]
    fn status_events_refresh_an_open_service_page_after_a_restart() {
        use nurvoice_base::ipc::{HotkeyState, StatusInfo};
        use slint::platform::{Platform, PlatformError, WindowAdapter, software_renderer::MinimalSoftwareWindow};
        struct Headless;
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(Default::default()))
            }
        }
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let ui = AppWindow::new().unwrap();
        ui.set_einstellungen_offen(true);
        ui.set_e_seite(7);
        let mut status = StatusInfo { config_restricted: true, hotkeys: HotkeyState::Keyboards { count: 1 }, ..Default::default() };
        kopf_zeigen(&ui, Some(&status));
        assert_eq!(ui.get_e_dienst(), "RESTRICTED");
        assert!(!ui.get_e_dienst_ok());
        kopf_zeigen(&ui, None);
        assert!(!ui.get_e_dienst_an());
        status.config_restricted = false;
        kopf_zeigen(&ui, Some(&status));
        assert!(ui.get_e_dienst_an() && ui.get_e_dienst_ok());
        assert_eq!(ui.get_e_dienst(), "HOLDS 1 KEYBOARD");
        assert!(ui.get_e_dienst_hinweis().is_empty());

        // The confirmation belongs to the current error, not a later file.
        daten::verbinden(&ui);
        let count = Rc::new(std::cell::Cell::new(0));
        let calls = count.clone();
        ui.on_e_konfig_bestaetigt(move || calls.set(calls.get() + 1));
        ui.invoke_e_konfig_reset();
        assert!(ui.get_frage().is_empty());
        ui.set_e_konfig_fehler("broken".into());
        ui.invoke_e_konfig_reset();
        assert!(!ui.get_frage().is_empty());
        ui.invoke_frage_antwort("nein".into());
        ui.invoke_e_konfig_reset();
        kopf_zeigen(&ui, Some(&status));
        ui.invoke_frage_antwort("ja".into());
        assert_eq!(count.get(), 0);
        ui.set_e_konfig_fehler("missing".into());
        ui.invoke_e_konfig_reset();
        ui.invoke_frage_antwort("ja".into());
        assert_eq!(count.get(), 1);

        geraete::tests::nobody_is_online_without_the_service(&ui);
    }

    #[test]
    fn the_top_bar_says_since_when_the_service_is_gone() {
        assert_eq!(aus_text(None), "SERVICE OFF");
        let t = aus_text(Some(OffsetDateTime::now_utc().unix_timestamp()));
        assert!(t.starts_with("RECONNECTING SINCE ") && t == t.to_uppercase() && !t.contains(','), "{t}");
    }

    #[test]
    fn player_bars_keep_the_loudest_of_their_stretch() {
        assert_eq!(balken(&[0.1, 0.5], 64), vec![0.1, 0.5], "few peaks stay as they are");
        let peaks: Vec<f32> = (0..640).map(|i| if i == 37 { 1.0 } else { 0.2 }).collect();
        let b = balken(&peaks, 64);
        assert_eq!(b.len(), 64);
        assert_eq!((b[3], b[4]), (1.0, 0.2), "one loud peak survives in its bar");
    }

    #[test]
    fn peak_as_decibels() {
        assert_eq!(spitze_text(None), "");
        assert_eq!(spitze_text(Some(1.2)), "0 dB", "clipping reads as the limit");
        assert_eq!(spitze_text(Some(0.5)), "-6 dB");
        assert!((pegel_anteil(0.251) - 0.8).abs() < 0.01, "-12 dB is the yellow line");
    }

    fn zeile(kind: &str, text: &str, title: Option<&str>, status: Option<&str>) -> dienst::Aufnahme {
        dienst::Aufnahme {
            id: 1,
            kind: kind.into(),
            created_at: 0,
            duration_ms: 1000,
            status: "done".into(),
            text: Some(text.into()),
            preview: None,
            shown_transcript: None,
            title: title.map(String::from),
            summary: None,
            ai_status: status.map(String::from),
            ai_error: None,
            meeting: None,
            tags: vec![],
            note: None,
            share: None,
        }
    }

    #[test]
    fn a_changed_sharing_leaves_the_rest_of_a_recording_alone() {
        let mit = |shared| dienst::Aufnahme {
            share: Some(nurvoice_proto::swarm::RecordingShare { shared: Some(shared), editable: true, made_here: true, ..Default::default() }),
            ..zeile("memo", "text", None, None)
        };
        let mut r = Rec::from(mit(false));
        r.peaks = vec![0.5];
        assert_eq!(zeile_neu(&mut r, mit(false)), None);
        assert_eq!(zeile_neu(&mut r, mit(true)), Some(Neu::Freigabe), "the player goes on");
        assert_eq!((geteilt(&r), r.peaks.len()), (1, 1));
        assert_eq!(zeile_neu(&mut r, dienst::Aufnahme { duration_ms: 2000, ..mit(false) }), Some(Neu::Inhalt));
        assert_eq!((geteilt(&r), r.duration_ms, r.peaks.len()), (0, 2000, 0));
    }

    #[test]
    fn tags_typed_in_the_sheet_and_from_the_daemon() {
        assert_eq!(tags_aus("arbeit, #umzug  idee,arbeit"), ["arbeit", "umzug", "idee"]);
        assert!(tags_aus(" , # ").is_empty());
        let a: dienst::Aufnahme = serde_json::from_value(serde_json::json!({
            "id": 3, "kind": "memo", "created_at": 0, "duration_ms": 0, "status": "done",
            "text": null, "tags": ["umzug"], "note": "2026/11/x.md"
        }))
        .unwrap();
        let r = Rec::from(a);
        assert_eq!(r.tags, ["umzug"], "the daemon's tags reach the list and its filter");
        assert_eq!(r.quelle.as_ref().and_then(|q| q.note.as_deref()), Some("2026/11/x.md"));
        // a daemon from before tags sends neither
        let alt: dienst::Aufnahme = serde_json::from_value(serde_json::json!({
            "id": 4, "kind": "memo", "created_at": 0, "duration_ms": 0, "status": "done", "text": null
        }))
        .unwrap();
        assert!(alt.tags.is_empty() && alt.note.is_none());
    }

    #[test]
    fn the_list_shows_ai_titles_not_the_first_words_twice() {
        let text = "Wir müssen morgen das neue Feature-Flag für den Login ausrollen";
        let ki = Rec::from(zeile("memo", text, Some("Login-Flag morgen ausrollen"), Some("done")));
        assert_eq!(listen_titel(&ki).as_deref(), Some("Login-Flag morgen ausrollen"));
        // without AI, or after an error, the title is the first words: the row shows the line alone
        let erste = Rec::from(zeile("memo", text, Some("Wir müssen morgen das neue Feature-Flag für den…"), Some("off")));
        assert_eq!(listen_titel(&erste), None);
        let kurz = Rec::from(zeile("memo", "Hallo Welt.", Some("Hallo Welt"), Some("failed")));
        assert_eq!(listen_titel(&kurz), None);
        assert_eq!(listen_titel(&Rec::from(zeile("snippet", "x", None, None))), None);
        // the row also carries status and error for the sheet
        let r = Rec::from(dienst::Aufnahme { ai_error: Some("401".into()), ..zeile("memo", text, None, Some("failed")) });
        assert_eq!((r.ki_status.as_deref(), r.ki_fehler.as_deref()), (Some("failed"), Some("401")));
    }

    #[test]
    fn the_overview_says_why_it_is_empty() {
        assert!(ueberblick_leer("off", false, true).contains("ai is off"));
        assert!(ueberblick_leer("", true, true).contains("no summary yet"));
        // the status line says these itself
        for s in ["queued", "running", "failed"] {
            assert_eq!(ueberblick_leer(s, true, true), "", "{s}");
        }
        assert!(ueberblick_leer("done", true, true).contains("too short"));
        assert!(ueberblick_leer("queued", true, false).contains("transcribed"));
    }

    #[test]
    fn zahlen() {
        // English (no language set in tests): decimal point
        assert_eq!(zahl("gb", 2.5), "2.5 GB");
        assert_eq!(zahl("gb", 8.0), "8 GB");
        assert_eq!(zahl("gb", 1.26), "1.25 GB");
        assert_eq!(zahl("db", 0.2), "OFF");
        assert_eq!(zahl("db", 6.0), "+6 DB");
    }

    #[test]
    fn urteil_erkennt_die_typischen_faelle() {
        let v = |s: f32, n: f32, p: f32, t: &str| MicTestResult {
            stats: nurvoice_base::ipc::MicStats { secs: 3.0, peak_db: p, speech_db: s, noise_db: n, clipped_pct: 0.0, wav: String::new() },
            text: Some(t.into()),
            error: None,
        };
        assert!(urteil(&v(-14.0, -58.0, -3.0, "hallo"), false).1);
        assert!(urteil(&v(-60.0, -70.0, -40.0, ""), false).0.contains("hardly"));
        assert!(urteil(&v(-6.0, -50.0, -0.1, "x"), false).0.contains("clipping"));
        assert!(urteil(&v(-38.0, -70.0, -20.0, "x"), false).0.contains("quiet"));
        assert!(urteil(&v(-20.0, -30.0, -6.0, "x"), false).0.contains("noise suppression"));
        // whisper was busy: the figures still give a verdict, the reason is shown
        let besetzt = MicTestResult { text: None, error: Some("whisper ist gerade beschäftigt".into()), ..v(-14.0, -58.0, -3.0, "") };
        let (u, gut, werte) = urteil(&besetzt, false);
        assert!(!gut && u.contains("beschäftigt") && werte.contains("SPEECH −14 DB"), "{u} / {werte}");
    }
}
