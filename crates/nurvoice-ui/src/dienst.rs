//! The connection to nurvoiced over its IPC socket (`nurvoice-ipc`).
//!
//! One connection is held for the life of the app and shared by every short
//! call. After an I/O error the client reconnects by itself on the next call;
//! calls that only read retry once at once, so a restarted daemon costs no
//! failed click. Calls that block for long (capturing a chord, the
//! microphone test) open their own connection, so the list stays responsive
//! meanwhile, and so does the event stream (`ereignisse`).

use std::sync::{LazyLock, Mutex};

use std::time::Duration;

use nurvoice_base::ai::{AiConfig, AiTestResult, Secret, Summary};
use nurvoice_base::ipc::{
    AccelTestResult, Cursor, DiagnoseInfo, ErrorKind, Event, ExportInfo, GpuReport, MicTestResult, PairedClient, PairingInfo, Request,
    Response, StatusInfo,
};
use nurvoice_base::meeting::{AudioApp, MeetingDefaults, MeetingInfo, MeetingLevels, MeetingSource};
use nurvoice_base::ports::InputDevice;
use nurvoice_ipc::{Client, ClientError, Events};
use nurvoice_proto::swarm::{self, Devices, RecordingShare, Rules, RulesPatch, SharePut};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, ClientError>;

/// A row of `List`, as the archive stores it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Aufnahme {
    pub id: i64,
    /// "snippet", "memo" or "meeting"
    pub kind: String,
    /// Unix seconds
    pub created_at: i64,
    pub duration_ms: i64,
    /// "queued", "transcribing", "done" or "failed"
    pub status: String,
    /// text of the shown transcript; None in a brief row
    pub text: Option<String>,
    /// a brief row's start of that text
    #[serde(default)]
    pub preview: Option<String>,
    /// id of the shown transcript version
    #[serde(default)]
    pub shown_transcript: Option<i64>,
    /// AI title, or the first words of the transcript
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<Summary>,
    /// "off", "queued", "running", "done" or "failed"; None for schnipsel and
    /// recordings from before AI notes existed
    #[serde(default)]
    pub ai_status: Option<String>,
    #[serde(default)]
    pub ai_error: Option<String>,
    /// Source and names of a gespräch.
    #[serde(default)]
    pub meeting: Option<MeetingInfo>,
    /// Without `#`; from the app or the note file.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Path of its note inside the note folder; None without one.
    #[serde(default)]
    pub note: Option<String>,
    /// Where it comes from and whether the other own devices get it; None
    /// from a daemon before that.
    #[serde(default)]
    pub share: Option<RecordingShare>,
}

/// A row of `Transcripts`: one transcription run of a recording.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Transkript {
    pub id: i64,
    pub model: String,
    #[serde(default)]
    pub params: serde_json::Value,
    pub text: String,
    pub elapsed_ms: i64,
}

impl Transkript {
    /// Model file name without folder and extension.
    pub fn modell(&self) -> String {
        let p = std::path::Path::new(&self.model);
        p.file_stem().map_or_else(|| self.model.clone(), |s| s.to_string_lossy().into_owned())
    }
    pub fn beam(&self) -> Option<u32> {
        self.params["beam_size"].as_u64().map(|b| b as u32)
    }
}

pub struct Dienst {
    addr: String,
    conn: Mutex<Option<Client>>,
}

/// The daemon at the default address (`NURVOICE_SOCKET`, `NURVOICE_DATA_DIR`).
pub static DIENST: LazyLock<Dienst> = LazyLock::new(|| Dienst::at(&nurvoice_ipc::default_addr()));

impl Dienst {
    pub fn at(addr: &str) -> Self {
        Self { addr: addr.to_string(), conn: Mutex::new(None) }
    }

    /// Runs `f` on the held connection, connecting first if there is none.
    /// `nochmal`: on an I/O error, try once more on a fresh connection; only
    /// for calls that change nothing, so nothing runs twice.
    fn mit<T>(&self, nochmal: bool, f: impl Fn(&mut Client) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut versuch = 0;
        loop {
            if conn.is_none() {
                *conn = Some(Client::connect_to(&self.addr)?);
            }
            match f(conn.as_mut().expect("connected above")) {
                Err(ClientError::Io(_)) if nochmal && versuch == 0 => {
                    *conn = None;
                    versuch += 1;
                }
                r => return r,
            }
        }
    }

    /// A connection of its own, for calls that block for a long time.
    pub fn eigene(&self) -> Result<Client> {
        Client::connect_to(&self.addr)
    }

    pub fn erreichbar(&self) -> bool {
        self.mit(true, |c| c.ping()).is_ok()
    }

    pub fn status(&self) -> Result<StatusInfo> {
        self.mit(true, |c| c.status())
    }

    /// A page of brief rows (a preview instead of the text), newest first,
    /// after `vor`; `suche`: only those whose title or text contains it. A
    /// daemon from before brief rows sends whole ones and ignores both.
    pub fn seite(&self, limit: u32, vor: Option<Cursor>, suche: Option<&str>) -> Result<Vec<Aufnahme>> {
        let req = Request::List { limit, brief: true, before: vor, query: suche.map(str::to_string) };
        match self.mit(true, |c| c.call(&req))? {
            Response::Recordings(v) => serde_json::from_value(v).map_err(|e| ClientError::Protocol(e.to_string())),
            other => Err(unerwartet(other)),
        }
    }

    /// The daemon's events on a connection of their own. The one without
    /// levels is the main window's: clicks on notifications come there.
    pub fn ereignisse(&self, pegel: bool) -> Result<Events> {
        self.eigene()?.subscribe_as(pegel, !pegel)
    }

    /// One recording as a brief row; None when it was deleted.
    pub fn aufnahme(&self, id: i64) -> Result<Option<Aufnahme>> {
        match self.mit(true, |c| c.call(&Request::Recording { id }))? {
            Response::Recordings(v) => {
                let zeilen: Vec<Aufnahme> = serde_json::from_value(v).map_err(|e| ClientError::Protocol(e.to_string()))?;
                Ok(zeilen.into_iter().next())
            }
            other => Err(unerwartet(other)),
        }
    }

    /// The user sees recording `id` (None: only the window): a notification
    /// about it goes away.
    pub fn gezeigt(&self, id: Option<i64>) -> Result<()> {
        self.erledigt(&Request::Shown { id })
    }

    pub fn verlauf(&self, id: i64) -> Result<nurvoice_proto::timeline::Timeline> {
        let v = self.mit(true, |c| c.timeline(id))?;
        serde_json::from_value(v).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// Every transcription run of one recording, oldest first.
    pub fn transkripte(&self, id: i64) -> Result<Vec<Transkript>> {
        let v = self.mit(true, |c| c.transcripts(id))?;
        serde_json::from_value(v).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// Skips the wait for an idle GPU: one recording, or all queued ones.
    pub fn jetzt_transkribieren(&self, id: Option<i64>) -> Result<()> {
        self.mit(false, |c| c.transcribe_now(id))
    }

    /// A new transcript version with the configured parameters plus `params`.
    pub fn neu_transkribieren(&self, id: i64, params: serde_json::Value) -> Result<()> {
        self.mit(false, |c| c.retranscribe(id, params.clone()))
    }

    /// Stops the AI notes of `id` that wait or run.
    pub fn ki_abbrechen(&self, id: i64) -> Result<()> {
        match self.mit(false, |c| c.call(&Request::CancelAi { id }))? {
            Response::Done => Ok(()),
            other => Err(unerwartet(other)),
        }
    }

    /// A pairing ticket for a new device (`own`) or service, valid as long
    /// as the daemon's default.
    pub fn koppeln(&self, name: &str, own: bool) -> Result<PairingInfo> {
        let req = Request::Pair { name: name.to_string(), own, valid_for_secs: None };
        match self.mit(false, |c| c.call(&req))? {
            Response::Pairing(p) => Ok(p),
            other => Err(unerwartet(other)),
        }
    }

    pub fn gekoppelte(&self) -> Result<Vec<PairedClient>> {
        match self.mit(true, |c| c.call(&Request::PairedClients))? {
            Response::PairedClients(p) => Ok(p),
            other => Err(unerwartet(other)),
        }
    }

    /// Ends the pairing of `name`, and a ticket for it not redeemed yet.
    pub fn entkoppeln(&self, name: &str) -> Result<()> {
        let req = Request::Unpair { name: name.to_string() };
        match self.mit(false, |c| c.call(&req))? {
            Response::Done => Ok(()),
            other => Err(unerwartet(other)),
        }
    }

    /// Syncs with the other nodes now.
    pub fn jetzt_abgleichen(&self) -> Result<()> {
        match self.mit(false, |c| c.call(&Request::SyncNow))? {
            Response::Done => Ok(()),
            other => Err(unerwartet(other)),
        }
    }

    /// One call of the owner's HTTP API (`/local/v1`), on a connection of
    /// its own. An error status is `ClientError::Daemon` with its text; a
    /// daemon from before that API is `Io` with `Unsupported`.
    fn lokal<T: DeserializeOwned>(&self, methode: &str, pfad: &str, body: Option<&impl Serialize>) -> Result<T> {
        let body = body.map(|b| serde_json::to_value(b).expect("the bodies always serialize"));
        let (status, v) = nurvoice_ipc::local_call(&self.addr, methode, pfad, body.as_ref()).map_err(ClientError::Io)?;
        if status != 200 {
            return Err(ClientError::Daemon(nurvoice_base::ipc::Error::failed(nurvoice_ipc::local_error(&v))));
        }
        serde_json::from_value(v).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// The own devices, this one first. `fragen`: asks every device first
    /// whether it is there, which may take some seconds.
    pub fn schwarm(&self, fragen: bool) -> Result<Devices> {
        if fragen {
            self.lokal("POST", swarm::DEVICES_REFRESH, None::<&()>)
        } else {
            self.lokal("GET", swarm::DEVICES, None::<&()>)
        }
    }

    pub fn regeln(&self, geraet: &str, neu: RulesPatch) -> Result<Rules> {
        self.lokal("PATCH", &swarm::rules_path(geraet), Some(&neu))
    }

    /// Takes a device out of the swarm.
    pub fn geraet_entfernen(&self, geraet: &str) -> Result<()> {
        self.lokal::<serde_json::Value>("DELETE", &format!("{}/{geraet}", swarm::DEVICES), None::<&()>).map(|_| ())
    }

    /// Whether the other own devices get recording `id`.
    pub fn freigeben(&self, id: i64, geteilt: bool) -> Result<RecordingShare> {
        self.lokal("PUT", &swarm::share_path(&id.to_string()), Some(&SharePut { shared: Some(geteilt) }))
    }

    /// AI title and summary again, from the newest transcript.
    pub fn neu_zusammenfassen(&self, id: i64) -> Result<()> {
        match self.mit(false, |c| c.call(&Request::Resummarize { id }))? {
            Response::Done => Ok(()),
            other => Err(unerwartet(other)),
        }
    }

    /// Asks the provider in `config` (not saved) for a sample title. On its
    /// own connection: a slow provider may take up to its timeout.
    pub fn ki_test(&self, config: AiConfig, api_key: Option<Secret>) -> Result<AiTestResult> {
        let warten = ki_wartezeit(&config);
        match self.eigene()?.call_timeout(&Request::AiTest { config, api_key }, warten)? {
            Response::AiTest(r) => Ok(r),
            other => Err(unerwartet(other)),
        }
    }

    /// The model IDs the provider in `config` offers.
    pub fn ki_modelle(&self, config: AiConfig, api_key: Option<Secret>) -> Result<Vec<String>> {
        let warten = ki_wartezeit(&config);
        match self.eigene()?.call_timeout(&Request::AiModels { config, api_key }, warten)? {
            Response::AiModels(m) => Ok(m),
            other => Err(unerwartet(other)),
        }
    }

    pub fn mikrofone(&self) -> Result<Vec<InputDevice>> {
        self.mit(true, |c| c.list_microphones())
    }

    pub fn gpu(&self) -> Result<Option<GpuReport>> {
        self.mit(true, |c| c.gpu_info())
    }

    /// The built-in test sentence through the child build `variant` with
    /// `model`; loads the model first, so it takes a while.
    pub fn beschleunigung_testen(&self, variant: &str, model: &str) -> Result<AccelTestResult> {
        self.eigene()?.accel_test(variant, model)
    }

    /// What the meeting window starts with, for `source` or the last one.
    pub fn gespraech_vorgaben(&self, source: Option<MeetingSource>) -> Result<MeetingDefaults> {
        match self.mit(true, |c| c.call(&Request::MeetingDefaults { source: source.clone() }))? {
            Response::MeetingDefaults(d) => Ok(*d),
            other => Err(unerwartet(other)),
        }
    }

    /// Forgets the names remembered for `source`, or all of them.
    pub fn namen_vergessen(&self, source: Option<MeetingSource>) -> Result<()> {
        self.erledigt(&Request::ForgetNames { source })
    }

    /// Starts, changes or stops a gespräch: the request answers with Done.
    pub fn erledigt(&self, req: &Request) -> Result<()> {
        match self.mit(false, |c| c.call(req))? {
            Response::Done => Ok(()),
            other => Err(unerwartet(other)),
        }
    }

    /// Moves a recording to the trash, or deletes only its audio (`nur_audio`). On a
    /// connection of its own: the daemon also clears the note folder.
    pub fn loeschen(&self, id: i64, nur_audio: bool) -> Result<u32> {
        let req = if nur_audio { Request::DeleteAudio { id } } else { Request::Delete { id } };
        match self.eigene()?.call_timeout(&req, LANG)? {
            Response::Deleted(n) => Ok(n),
            other => Err(unerwartet(other)),
        }
    }

    /// Deletes every recording; answers how many went.
    pub fn alles_loeschen(&self) -> Result<u32> {
        match self.eigene()?.call_timeout(&Request::DeleteAll, LANG)? {
            Response::Deleted(n) => Ok(n),
            other => Err(unerwartet(other)),
        }
    }

    /// One recording (`id`) or all as notes with audio into a new folder in `ziel`.
    pub fn exportieren(&self, id: Option<i64>, ziel: &str) -> Result<ExportInfo> {
        match self.eigene()?.call_timeout(&Request::Export { id, dir: ziel.to_string() }, LANG)? {
            Response::Export(i) => Ok(i),
            other => Err(unerwartet(other)),
        }
    }

    /// Switches the note folder on or off, moves it (`ordner`) or changes
    /// whether audio is copied; answers once the daemon runs it that way.
    pub fn notizordner(&self, an: bool, ordner: Option<String>, audio: Option<bool>) -> Result<()> {
        match self.eigene()?.call_timeout(&Request::SetVault { on: an, dir: ordner, audio }, LANG)? {
            Response::Done => Ok(()),
            other => Err(unerwartet(other)),
        }
    }

    /// Puts a recording (a schnipsel) into the note folder; the note's path inside it.
    pub fn als_notiz(&self, id: i64) -> Result<String> {
        match self.eigene()?.call_timeout(&Request::KeepAsNote { id }, LANG)? {
            Response::Note(p) => Ok(p),
            other => Err(unerwartet(other)),
        }
    }

    /// The tags of a recording; its note shows them.
    pub fn tags_setzen(&self, id: i64, tags: Vec<String>) -> Result<()> {
        self.erledigt(&Request::SetTags { id, tags })
    }

    /// New names for the speakers of a finished gespräch (`SetSpeakers`).
    pub fn sprecher(&self, id: i64, me: Option<String>, others: Option<Vec<String>>, voices: Option<Vec<String>>) -> Result<()> {
        self.erledigt(&Request::SetSpeakers { id, me, others, voices })
    }

    /// Shows transcript version `transcript` of the recording, in the note too.
    pub fn fassung_zeigen(&self, id: i64, transcript: i64) -> Result<()> {
        self.erledigt(&Request::ShowVersion { id, transcript })
    }

    /// Writes the diagnostics bundle into the data directory.
    pub fn diagnose(&self) -> Result<DiagnoseInfo> {
        match self.eigene()?.call_timeout(&Request::Diagnose { log_lines: None }, LANG)? {
            Response::Diagnose(i) => Ok(i),
            other => Err(unerwartet(other)),
        }
    }

    /// Blocks until the next chord on the grabbed keyboards ("ctrl+alt+y");
    /// "" on Escape, on the timeout or when another capture took over.
    pub fn kuerzel_fangen(&self, timeout_secs: u32) -> Result<String> {
        self.eigene()?.capture_hotkey(timeout_secs)
    }
}

/// How long deleting, exporting and the diagnostics bundle may take: a large
/// archive on a slow disk.
const LANG: Duration = Duration::from_secs(600);

/// The daemon gives the provider `timeout_secs`, clamped as `nurvoice-ai`
/// does; the answer needs a moment more.
fn ki_wartezeit(c: &AiConfig) -> Duration {
    Duration::from_secs(c.timeout_secs.clamp(5, nurvoice_ai::MAX_TIMEOUT_SECS) + 10)
}

/// What `abo_schleife` reports.
// a few messages a second at most, and the callers match on the event inside;
// boxing it would only add a dereference to every match
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub enum AboNachricht {
    /// subscribed (again): whatever happened meanwhile needs one comparison
    Verbunden,
    /// the stream broke or the daemon is not there
    Getrennt,
    /// a daemon from before events
    Alt,
    Ereignis(Event),
}

/// Keeps a subscribed connection to `d` and reports what comes, until
/// `weiter` says no (asked before each attempt and after each event). After a
/// break it reconnects, soon at first and then every few seconds; `Getrennt`
/// comes once per break. A daemon without events: `alt` None ends the loop,
/// else it is asked again after that long.
pub fn abo_schleife(d: &Dienst, pegel: bool, alt: Option<Duration>, weiter: impl Fn() -> bool, mut melde: impl FnMut(AboNachricht)) {
    const ERST: Duration = Duration::from_millis(250);
    let mut warten = ERST;
    let mut verbunden = true;
    while weiter() {
        match d.ereignisse(pegel) {
            Ok(events) => {
                warten = ERST;
                melde(AboNachricht::Verbunden);
                for ev in events {
                    if !weiter() {
                        return;
                    }
                    match ev {
                        Ok(ev) => melde(AboNachricht::Ereignis(ev)),
                        Err(_) => break,
                    }
                }
                melde(AboNachricht::Getrennt);
                verbunden = false;
            }
            Err(e) if ohne_ereignisse(&e) => {
                melde(AboNachricht::Alt);
                match alt {
                    Some(p) => std::thread::sleep(p),
                    None => return,
                }
                continue;
            }
            Err(_) => {
                if verbunden {
                    verbunden = false;
                    melde(AboNachricht::Getrennt);
                }
            }
        }
        std::thread::sleep(warten);
        warten = (warten * 2).min(Duration::from_secs(5));
    }
}

/// The daemon is from before events: it does not know `Subscribe`.
pub fn ohne_ereignisse(e: &ClientError) -> bool {
    matches!(e, ClientError::Daemon(e) if e.kind == ErrorKind::InvalidArgs)
}

fn unerwartet(r: Response) -> ClientError {
    ClientError::Protocol(format!("unexpected answer {r:?}"))
}

/// A running microphone test on its own connection; the level poll costs no
/// process start and never waits behind another call.
pub struct MicTest(Client);

impl MicTest {
    /// Records the microphone with these settings until `stop`; "" is the
    /// configured microphone.
    pub fn start(d: &Dienst, mic: &str, gain_db: f64, denoise: bool) -> Result<Self> {
        let mut c = d.eigene()?;
        c.mic_test_start(mic, gain_db, denoise)?;
        Ok(Self(c))
    }

    /// Peak of the last buffer, 0..1.
    pub fn pegel(&mut self) -> Result<f64> {
        self.0.mic_test_level()
    }

    /// Level figures, WAV and transcript; a transcript that did not come in
    /// time is `error` in the result, the figures stay.
    pub fn stop(mut self) -> Result<MicTestResult> {
        self.0.mic_test_stop()
    }
}

/// A connection of its own for the meeting window, while it is open: the
/// app list (which may take seconds) and the levels never wait behind the
/// list's calls.
pub struct GespraechVerbindung(Client);

impl GespraechVerbindung {
    pub fn neu(d: &Dienst) -> Result<Self> {
        d.eigene().map(Self)
    }

    pub fn status(&mut self) -> Result<StatusInfo> {
        self.0.status()
    }

    pub fn apps(&mut self) -> Result<Vec<AudioApp>> {
        match self.0.call(&Request::ListAudioApps)? {
            Response::AudioApps(a) => Ok(a),
            other => Err(unerwartet(other)),
        }
    }

    pub fn pegel(&mut self) -> Result<MeetingLevels> {
        match self.0.call(&Request::MeetingLevels)? {
            Response::MeetingLevels(l) => Ok(l),
            other => Err(unerwartet(other)),
        }
    }

    pub fn vorgaben(&mut self) -> Result<MeetingDefaults> {
        match self.0.call(&Request::MeetingDefaults { source: None })? {
            Response::MeetingDefaults(d) => Ok(*d),
            other => Err(unerwartet(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::ipc::{Error, Handler, Pong, Request, Response};
    use nurvoice_ipc::Server;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use std::sync::Mutex;

    struct Fake {
        rufe: AtomicUsize,
    }

    impl Handler for Fake {
        fn handle(&self, req: Request) -> std::result::Result<Response, Error> {
            self.rufe.fetch_add(1, Ordering::SeqCst);
            Ok(match req {
                Request::Ping => Response::Pong(Pong { protocol: 1, daemon: "test".into(), pid: 1 }),
                Request::List { .. } => Response::Recordings(json!([
                    {"id": 7, "kind": "memo", "project_id": 1, "created_at": 1_700_000_000, "duration_ms": 4200, "status": "done", "text": "hallo",
                     "title": "Release am Freitag", "summary": {"overview": "Es geht um den Release.", "action_items": ["Alex baut"], "open_questions": []},
                     "ai_status": "done", "ai_error": null},
                    {"id": 6, "kind": "meeting", "project_id": 1, "created_at": 1_699_999_000, "duration_ms": 60000, "status": "queued", "text": null}
                ])),
                Request::Timeline { .. } => Response::Timeline(json!([{"reason":"saved", "at_ms":5}])),
                Request::Transcripts { id } => Response::Transcripts(json!([
                    {"id": 1, "created_at": 1, "model": "/m/ggml-large-v3-turbo.bin", "params": {"beam_size": 5}, "text": format!("t{id}"), "segments": [], "elapsed_ms": 900}
                ])),
                Request::Retranscribe { .. } | Request::TranscribeNow { .. } | Request::Resummarize { .. } => Response::Done,
                // echoes what it got, so the test sees the config and the key
                Request::AiTest { config, api_key } => Response::AiTest(nurvoice_base::ai::AiTestResult {
                    title: format!("{} {}", config.title_model, api_key.map_or("-".into(), |k| k.0)),
                    elapsed_ms: 812,
                }),
                Request::AiModels { .. } => Response::AiModels(vec!["claude-haiku-5-5".into(), "claude-sonnet-5-5".into()]),
                _ => return Err(Error::invalid("not in this fake")),
            })
        }
    }

    fn sock(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nv-ui-dienst-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("s.sock")
    }

    fn serve(path: &Path) -> Arc<Fake> {
        let fake = Arc::new(Fake { rufe: AtomicUsize::new(0) });
        let server = Server::bind(path.to_str().unwrap()).unwrap();
        server.spawn(fake.clone()).unwrap();
        fake
    }

    #[test]
    fn rows_parse_and_one_connection_carries_every_call() {
        let path = sock("rows");
        let fake = serve(&path);
        let d = Dienst::at(path.to_str().unwrap());
        let rows = d.seite(10, None, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text.as_deref(), Some("hallo"));
        assert_eq!(rows[1].status, "queued");
        assert_eq!(rows[0].title.as_deref(), Some("Release am Freitag"));
        assert_eq!(rows[0].summary.as_ref().map(|s| s.action_items.clone()), Some(vec!["Alex baut".to_string()]));
        assert_eq!((rows[0].ai_status.as_deref(), rows[1].ai_status.as_deref(), rows[1].title.as_deref()), (Some("done"), None, None));
        let t = d.transkripte(7).unwrap();
        assert_eq!((t[0].modell().as_str(), t[0].beam(), t[0].text.as_str()), ("ggml-large-v3-turbo", Some(5), "t7"));
        d.neu_transkribieren(7, json!({})).unwrap();
        d.jetzt_transkribieren(None).unwrap();
        assert!(d.erreichbar());
        assert_eq!(fake.rufe.load(Ordering::SeqCst), 5);
    }

    /// A daemon that answers one call per connection and then hangs up, as a
    /// restarted daemon does to every connection it had.
    #[cfg(unix)]
    #[test]
    fn a_restarted_daemon_costs_no_failed_read() {
        use nurvoice_base::ipc::{decode_request, encode_response};
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let path = sock("restart");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let fake = Arc::new(Fake { rufe: AtomicUsize::new(0) });
        let (f, verbindungen) = (fake.clone(), Arc::new(AtomicUsize::new(0)));
        let v = verbindungen.clone();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                v.fetch_add(1, Ordering::SeqCst);
                let mut s = s.unwrap();
                let mut line = String::new();
                if BufReader::new(&s).read_line(&mut line).unwrap_or(0) > 0 {
                    let answer = encode_response(decode_request(line.trim()).and_then(|q| f.handle(q)));
                    let _ = writeln!(s, "{answer}");
                }
            }
        });
        let d = Dienst::at(path.to_str().unwrap());
        assert!(d.erreichbar());
        assert_eq!(d.seite(5, None, None).unwrap().len(), 2, "the broken connection is replaced, the read retried");
        assert_eq!(verbindungen.load(Ordering::SeqCst), 2);
        // a call that changes something is not sent twice: it reports the break
        assert!(matches!(d.jetzt_transkribieren(None), Err(ClientError::Io(_))));
        assert_eq!(fake.rufe.load(Ordering::SeqCst), 2);
        d.jetzt_transkribieren(None).unwrap();
    }

    /// A daemon with events that a test can restart: each connection that
    /// subscribes gets Done and one status event, and is closed when the test
    /// says so, as a restarted daemon closes all of its connections.
    #[cfg(unix)]
    struct Neustartbar {
        verbindungen: Arc<AtomicUsize>,
        schliessen: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>>,
    }

    #[cfg(unix)]
    impl Neustartbar {
        fn starten(path: &Path, mit_ereignissen: bool) -> Self {
            use nurvoice_base::ipc::{decode_request, encode_event, encode_response};
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixListener;
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path).unwrap();
            let verbindungen = Arc::new(AtomicUsize::new(0));
            let schliessen: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>> = Default::default();
            let (v, z) = (verbindungen.clone(), schliessen.clone());
            std::thread::spawn(move || {
                for s in listener.incoming() {
                    let mut s = s.unwrap();
                    let mut line = String::new();
                    if BufReader::new(&s).read_line(&mut line).unwrap_or(0) == 0 {
                        continue;
                    }
                    match decode_request(line.trim()) {
                        Ok(Request::Subscribe { .. }) if mit_ereignissen => {
                            // A restart as soon as the status arrives must see this stream.
                            z.lock().unwrap().push(s.try_clone().unwrap());
                            v.fetch_add(1, Ordering::SeqCst);
                            let _ = writeln!(s, "{}", encode_response(Ok(Response::Done)));
                            let _ = writeln!(s, "{}", encode_event(&Event::Status(StatusInfo { mic_test: true, ..Default::default() })));
                        }
                        Ok(_) => {
                            let _ = writeln!(s, "{}", encode_response(Err(nurvoice_base::ipc::Error::invalid("unknown variant `Subscribe`"))));
                        }
                        Err(e) => {
                            let _ = writeln!(s, "{}", encode_response(Err(e)));
                        }
                    }
                }
            });
            Self { verbindungen, schliessen }
        }

        /// Closes every stream, as a daemon that stops.
        fn neustart(&self) {
            for s in self.schliessen.lock().unwrap().drain(..) {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_stream_reconnects_after_a_restart_and_says_so() {
        use std::sync::mpsc::channel;
        let path = sock("abo");
        let daemon = Neustartbar::starten(&path, true);
        let (tx, rx) = channel();
        let addr = path.to_str().unwrap().to_string();
        let ende = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let e2 = ende.clone();
        std::thread::spawn(move || {
            let d = Dienst::at(&addr);
            abo_schleife(&d, false, None, || !e2.load(Ordering::SeqCst), |n| {
                let _ = tx.send(n);
            });
        });
        let warte = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(warte(), AboNachricht::Verbunden);
        assert!(matches!(warte(), AboNachricht::Ereignis(Event::Status(s)) if s.mic_test));
        daemon.neustart();
        assert_eq!(warte(), AboNachricht::Getrennt);
        // subscribed again by itself; the UI compares once on Verbunden
        assert_eq!(warte(), AboNachricht::Verbunden);
        assert!(matches!(warte(), AboNachricht::Ereignis(Event::Status(_))));
        assert_eq!(daemon.verbindungen.load(Ordering::SeqCst), 2);
        ende.store(true, Ordering::SeqCst);
        daemon.neustart();
    }

    #[cfg(unix)]
    #[test]
    fn without_events_the_stream_reports_an_old_daemon() {
        let path = sock("alt");
        let _daemon = Neustartbar::starten(&path, false);
        let d = Dienst::at(path.to_str().unwrap());
        let mut got = vec![];
        abo_schleife(&d, true, None, || true, |n| got.push(n));
        assert_eq!(got, [AboNachricht::Alt]);
    }

    #[test]
    fn without_a_daemon_the_stream_says_getrennt_once_and_keeps_trying() {
        let d = Dienst::at(sock("abo-none").to_str().unwrap());
        let versuche = AtomicUsize::new(0);
        let mut got = vec![];
        abo_schleife(&d, false, None, || versuche.fetch_add(1, Ordering::SeqCst) < 3, |n| got.push(n));
        assert_eq!(got, [AboNachricht::Getrennt]);
    }

    #[test]
    fn ai_calls_carry_config_and_key() {
        use nurvoice_base::ai::{AiConfig, Secret};
        let path = sock("ai");
        serve(&path);
        let d = Dienst::at(path.to_str().unwrap());
        let c = AiConfig { title_model: "haiku".into(), ..AiConfig::default() };
        assert_eq!(d.ki_test(c.clone(), Some(Secret("k1".into()))).unwrap().title, "haiku k1");
        assert_eq!(d.ki_test(c.clone(), None).unwrap().title, "haiku -");
        assert_eq!(d.ki_modelle(c, None).unwrap().len(), 2);
        d.neu_zusammenfassen(7).unwrap();
    }

    #[test]
    fn without_a_daemon_calls_fail_cleanly() {
        let d = Dienst::at(sock("none").to_str().unwrap());
        assert!(!d.erreichbar());
        assert!(matches!(d.seite(5, None, None), Err(ClientError::Unreachable(_))));
    }
}
