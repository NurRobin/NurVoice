//! Session-bus interface org.nurrobin.NurVoice1 at /org/nurrobin/NurVoice: a
//! thin adapter over the daemon's `ipc::Handler`, the same one the socket
//! serves. Results that are structured come back as JSON strings.
//!
//!   busctl --user call org.nurrobin.NurVoice /org/nurrobin/NurVoice org.nurrobin.NurVoice1 List u 20
//!   busctl --user call ... TranscribeNow x 0          (0 = all queued)
//!   busctl --user call ... Retranscribe xs 7 '{"beam_size":1}'
//!   busctl --user --timeout=30 call ... CaptureHotkey u 15   (next chord, for the settings)
//!   busctl --user call ... MicTestStart sdb '' 6 true   (mic, gain dB, denoise)
//!   busctl --user call ... MicTestLevel ; busctl --user --timeout=60 call ... MicTestStop
//!   busctl --user call ... Ping | ListMicrophones | GpuInfo | Shutdown
//!   busctl --user --timeout=150 call ... AiTest ss '{"provider":"program",...}' ''   (config JSON, key or '')
//!   busctl --user call ... AiModels ss '{"provider":"openai","url":"http://localhost:11434"}' ''
//!   busctl --user call ... ListAudioApps | MeetingLevels | MeetingStop
//!   busctl --user call ... MeetingDefaults s 'null'
//!   busctl --user call ... MeetingStart sss '{"type":"desktop"}' '["Sam"]' 'null'
//!   busctl --user call ... MeetingUpdate sss 'null' '[]' '"Alex"'
//!   busctl --user call ... ForgetNames s 'null'
//!   busctl --user call ... Resummarize x 7
//!   busctl --user --timeout=60 call ... KeepAsNote x 7   (path of the note file)

use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread;

use anyhow::Result;
use nurvoice_base::ai::{AiConfig, Secret};
use nurvoice_base::ipc::{self, ErrorKind, Handler, Request, Response};
use zbus::fdo;

pub const BUS_NAME: &str = "org.nurrobin.NurVoice";
pub const PATH: &str = "/org/nurrobin/NurVoice";

struct Api {
    handler: Arc<dyn Handler>,
}

fn failed(e: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

fn from_ipc(e: ipc::Error) -> fdo::Error {
    match e.kind {
        ErrorKind::InvalidArgs => fdo::Error::InvalidArgs(e.message),
        ErrorKind::Failed | ErrorKind::Version => fdo::Error::Failed(e.message),
    }
}

fn json(v: &impl serde::Serialize) -> fdo::Result<String> {
    serde_json::to_string(v).map_err(failed)
}

/// Config JSON and key of AiTest and AiModels; an empty key means "from the keyring".
fn ai_args(config_json: &str, api_key: &str) -> fdo::Result<(AiConfig, Option<Secret>)> {
    let config = serde_json::from_str(config_json).map_err(|e| fdo::Error::InvalidArgs(format!("config: {e}")))?;
    Ok((config, (!api_key.is_empty()).then(|| Secret(api_key.to_string()))))
}

fn parse_arg<T: serde::de::DeserializeOwned>(s: &str) -> fdo::Result<T> {
    serde_json::from_str(s).map_err(|e| fdo::Error::InvalidArgs(e.to_string()))
}

fn unexpected(r: Response) -> fdo::Error {
    failed(format!("unexpected answer {r:?}"))
}

impl Api {
    /// Slow requests run on tokio's blocking pool so the bus keeps answering.
    async fn call(&self, req: Request) -> fdo::Result<Response> {
        let h = self.handler.clone();
        let r = if req.is_slow() {
            tokio::task::spawn_blocking(move || h.handle(req)).await.map_err(failed)?
        } else {
            h.handle(req)
        };
        r.map_err(from_ipc)
    }

    async fn done(&self, req: Request) -> fdo::Result<()> {
        match self.call(req).await? {
            Response::Done => Ok(()),
            r => Err(unexpected(r)),
        }
    }
}

#[zbus::interface(name = "org.nurrobin.NurVoice1")]
impl Api {
    /// Latest recordings as JSON.
    async fn list(&self, limit: u32) -> fdo::Result<String> {
        match self.call(Request::list(limit)).await? {
            Response::Recordings(v) => json(&v),
            r => Err(unexpected(r)),
        }
    }

    /// Transcribe now regardless of GPU load; 0 means every queued recording.
    async fn transcribe_now(&self, id: i64) -> fdo::Result<()> {
        self.done(Request::TranscribeNow { id: (id > 0).then_some(id) }).await
    }

    /// New transcript version with changed parameters, e.g. {"language":"en","beam_size":1}.
    async fn retranscribe(&self, id: i64, params_json: &str) -> fdo::Result<()> {
        let params = if params_json.trim().is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(params_json).map_err(|e| fdo::Error::InvalidArgs(e.to_string()))?
        };
        self.done(Request::Retranscribe { id, params }).await
    }

    /// Transcript versions of one recording as JSON.
    async fn transcripts(&self, id: i64) -> fdo::Result<String> {
        match self.call(Request::Transcripts { id }).await? {
            Response::Transcripts(v) => json(&v),
            r => Err(unexpected(r)),
        }
    }

    async fn timeline(&self, id: i64) -> fdo::Result<String> {
        match self.call(Request::Timeline { id }).await? {
            Response::Timeline(v) => json(&v),
            r => Err(unexpected(r)),
        }
    }

    /// Wait for the next chord on the grabbed keyboards and return it as
    /// "ctrl+alt+space" instead of acting on it. Escape or the timeout give "".
    async fn capture_hotkey(&self, timeout_secs: u32) -> fdo::Result<String> {
        match self.call(Request::CaptureHotkey { timeout_secs }).await? {
            Response::Hotkey(h) => Ok(h),
            r => Err(unexpected(r)),
        }
    }

    /// Records the microphone ("" = the configured one) with the given gain and
    /// noise suppression, independent of what is saved, until MicTestStop.
    async fn mic_test_start(&self, mic: &str, gain_db: f64, denoise: bool) -> fdo::Result<()> {
        self.done(Request::MicTestStart { mic: mic.to_string(), gain_db, denoise }).await
    }

    /// Peak of the last buffer of the running test, 0..1.
    async fn mic_test_level(&self) -> f64 {
        match self.call(Request::MicTestLevel).await {
            Ok(Response::Level(l)) => l,
            _ => 0.0,
        }
    }

    /// Ends the test. JSON with level figures, the WAV path and what Whisper understood.
    async fn mic_test_stop(&self) -> fdo::Result<String> {
        match self.call(Request::MicTestStop).await? {
            Response::MicTest(r) => json(&r),
            r => Err(unexpected(r)),
        }
    }

    async fn status(&self) -> fdo::Result<String> {
        match self.call(Request::Status).await? {
            Response::Status(s) => json(&s),
            r => Err(unexpected(r)),
        }
    }

    /// Protocol and daemon version and the PID, as JSON.
    async fn ping(&self) -> fdo::Result<String> {
        match self.call(Request::Ping).await? {
            Response::Pong(p) => json(&p),
            r => Err(unexpected(r)),
        }
    }

    /// Microphones as JSON: [{"id": node name, "name": description}].
    async fn list_microphones(&self) -> fdo::Result<String> {
        match self.call(Request::ListMicrophones).await? {
            Response::Microphones(m) => json(&m),
            r => Err(unexpected(r)),
        }
    }

    /// Audio applications as JSON.
    async fn list_audio_apps(&self) -> fdo::Result<String> {
        match self.call(Request::ListAudioApps).await? {
            Response::AudioApps(v) => json(&v),
            r => Err(unexpected(r)),
        }
    }

    /// Optional arguments are JSON values; use null to leave one unchanged.
    async fn meeting_start(&self, source: &str, names: &str, me: &str) -> fdo::Result<()> {
        self.done(Request::MeetingStart { source: parse_arg(source)?, names: parse_arg(names)?, me: parse_arg(me)? }).await
    }

    async fn meeting_update(&self, source: &str, names: &str, me: &str) -> fdo::Result<()> {
        self.done(Request::MeetingUpdate { source: parse_arg(source)?, names: parse_arg(names)?, me: parse_arg(me)? }).await
    }

    async fn meeting_stop(&self) -> fdo::Result<()> {
        self.done(Request::MeetingStop).await
    }

    async fn meeting_defaults(&self, source: &str) -> fdo::Result<String> {
        match self.call(Request::MeetingDefaults { source: parse_arg(source)? }).await? {
            Response::MeetingDefaults(v) => json(&v),
            r => Err(unexpected(r)),
        }
    }

    async fn meeting_levels(&self) -> fdo::Result<String> {
        match self.call(Request::MeetingLevels).await? {
            Response::MeetingLevels(v) => json(&v),
            r => Err(unexpected(r)),
        }
    }

    async fn forget_names(&self, source: &str) -> fdo::Result<()> {
        self.done(Request::ForgetNames { source: parse_arg(source)? }).await
    }

    /// The watched GPU as JSON (name, vram_total_mb, vram_free_mb), or null.
    async fn gpu_info(&self) -> fdo::Result<String> {
        match self.call(Request::GpuInfo).await? {
            Response::Gpu(g) => json(&g),
            r => Err(unexpected(r)),
        }
    }

    /// Saves recordings in progress and ends the daemon.
    async fn shutdown(&self) -> fdo::Result<()> {
        self.done(Request::Shutdown).await
    }

    /// Title of a sample text from the provider in `config_json` (the [ai]
    /// section as JSON), nothing saved. `api_key` "" takes the keyring entry.
    /// JSON {"title", "elapsed_ms"}.
    async fn ai_test(&self, config_json: &str, api_key: &str) -> fdo::Result<String> {
        let (config, api_key) = ai_args(config_json, api_key)?;
        match self.call(Request::AiTest { config, api_key }).await? {
            Response::AiTest(r) => json(&r),
            r => Err(unexpected(r)),
        }
    }

    /// Model IDs of the provider in `config_json`, as a JSON array.
    async fn ai_models(&self, config_json: &str, api_key: &str) -> fdo::Result<String> {
        let (config, api_key) = ai_args(config_json, api_key)?;
        match self.call(Request::AiModels { config, api_key }).await? {
            Response::AiModels(m) => json(&m),
            r => Err(unexpected(r)),
        }
    }

    /// AI title and summary again from the newest transcript.
    async fn resummarize(&self, id: i64) -> fdo::Result<()> {
        self.done(Request::Resummarize { id }).await
    }

    /// Puts a recording into the note folder; the note's path inside it.
    async fn keep_as_note(&self, id: i64) -> fdo::Result<String> {
        match self.call(Request::KeepAsNote { id }).await? {
            Response::Note(p) => Ok(p),
            r => Err(unexpected(r)),
        }
    }
}

/// Serves the interface on the session bus from a thread named "dbus" with a
/// current-thread tokio runtime. zbus' async-io backend leaves a `blocking`
/// pool thread behind that wakes every 500 ms forever; an idle tokio runtime
/// does not wake at all. Returns once the bus name is taken.
pub fn serve(handler: Arc<dyn Handler>) -> Result<()> {
    let api = Api { handler };
    let (ready_tx, ready_rx) = channel::<Result<(), String>>();
    thread::Builder::new().name("dbus".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };
        rt.block_on(async move {
            let conn = zbus::connection::Builder::session().name(BUS_NAME).serve_at(PATH, api).build().await;
            match conn {
                Ok(_conn) => {
                    let _ = ready_tx.send(Ok(()));
                    std::future::pending::<()>().await;
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            }
        });
    })?;
    ready_rx.recv()?.map_err(|e| anyhow::anyhow!("D-Bus session connection: {e}"))
}
