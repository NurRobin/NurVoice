//! The daemon's answer to every IPC request, shared by the local socket
//! (`nurvoice-ipc`). Reads go straight to
//! SQLite; commands are forwarded to the control loop.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_base::audio::{Processing, Source};
use nurvoice_base::ai::{AiConfig, PromptContext, Secret};
use nurvoice_base::ipc::{
    AccelTestResult, DiagnoseInfo, Error, Event, ExportInfo, Handler, MicTestResult, PairedClient, PairingInfo, PeerEntry, Pong, Request,
    Response, StatusInfo, VERSION,
};
use nurvoice_base::i18n::{tr, trf};
use nurvoice_base::ipc::ShareMark;
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::swarm::{Devices, RecordingShare, SharePut, SyncState};
use nurvoice_proto::sync::DeviceId;

use crate::archive::{Archive, Kind, Page, Status};
use crate::asr::AsrParams;
use crate::asr_process::{Accel, ChildSpec, Variant};
use crate::config::{Access, ConfigExt, Fallback};
use crate::events::Hub;
use crate::node::{NodeFailure, NodeWork};
use crate::service::{Ev, SharedStatus};

/// Same provider kind, address (or program) and keyring entry as the saved config.
fn same_provider(a: &AiConfig, saved: &AiConfig) -> bool {
    let url = |c: &AiConfig| c.url.trim().trim_end_matches('/').trim_end_matches("/v1").to_ascii_lowercase();
    a.provider == saved.provider
        && url(a) == url(saved)
        && a.command.trim() == saved.command.trim()
        && a.api_key_ref.as_deref().map(str::trim) == saved.api_key_ref.as_deref().map(str::trim)
}

pub struct Daemon {
    access: Access,
    pub archive: Mutex<Archive>,
    pub events: Mutex<Sender<Ev>>,
    /// Status, gespräch levels and the event subscribers.
    pub hub: Arc<Hub>,
    pub defaults: AsrParams,
    /// Keep only one decoded local file in memory while waiting for the GPU.
    file_slot: Mutex<()>,
    memo_now_max_secs: u64,
    /// Live level of a running microphone test.
    pub mic_level: Mutex<Option<Arc<AtomicU32>>>,
    /// Counts `CaptureHotkey` calls; the newest one owns `chord::CAPTURE`.
    pub capture_turn: Mutex<u64>,
    /// How long `MicTestStop` waits for the transcript of the test.
    pub mic_test_wait: Duration,
    /// The `[ai]` section of the loaded config.
    pub ai: AiConfig,
    /// The user's language and own words for the prompts of a connection test.
    pub prompt: PromptContext,
    /// The configured transcription child; its `use_gpu` and `accel` also
    /// apply to a re-transcription with another model.
    pub child: ChildSpec,
    /// The node API while it runs (`Pair`, `Unpair`, `PairedClients`).
    pub node: Option<Arc<crate::node::NodeHost>>,
}

/// Default for `Daemon::mic_test_wait`; below the client's 70 s for `MicTestStop`.
pub const MIC_TEST_WAIT: Duration = Duration::from_secs(50);

/// How long a request waits for the control loop; it only blocks while it
/// starts or stops a capture stream.
const LOOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds for the parameters a re-transcription request may set; far above
/// anything useful, far below what exhausts the machine.
const MAX_BEAM_SIZE: u32 = 32;
const MAX_THREADS: u32 = 256;

/// How long `KeepAsNote` waits for the note folder's thread.
const KEEP_TIMEOUT: Duration = Duration::from_secs(50);

impl Daemon {
    /// A daemon whose hub knows only `status`; `with_hub` gives it the real one.
    pub fn new(archive: Archive, events: Sender<Ev>, status: SharedStatus, defaults: AsrParams) -> Self {
        let mut cfg = crate::config::Config::default();
        Self {
            access: Access::apply(Fallback::None, &mut cfg),
            archive: Mutex::new(archive),
            events: Mutex::new(events),
            hub: Hub::new(status, Default::default(), Default::default(), None),
            defaults,
            file_slot: Mutex::new(()),
            mic_level: Mutex::new(None),
            capture_turn: Mutex::new(0),
            mic_test_wait: MIC_TEST_WAIT,
            ai: AiConfig::default(),
            prompt: PromptContext::default(),
            child: cfg.asr_child(),
            memo_now_max_secs: cfg.memo_now_max_secs,
            node: None,
        }
    }

    /// The hub the control loop reports to (status with hotkeys and crash,
    /// gespräch levels, event subscribers).
    pub fn with_hub(mut self, hub: Arc<Hub>) -> Self {
        self.hub = hub;
        self
    }

    fn status(&self) -> StatusInfo {
        self.hub.status()
    }

    /// Gathers the diagnostics bundle and writes it into the data directory.
    /// GPU and microphones come from the control loop; when it does not
    /// answer, the bundle says so instead of failing.
    fn diagnose(&self, log_lines: u32) -> Result<DiagnoseInfo, Error> {
        let gpu = {
            let (tx, rx) = channel();
            self.send(Ev::GpuInfo { reply: tx })?;
            rx.recv_timeout(LOOP_TIMEOUT).map_err(|e| e.to_string())
        };
        let mics = {
            let (tx, rx) = channel();
            self.send(Ev::ListMicrophones { reply: tx })?;
            rx.recv_timeout(LOOP_TIMEOUT).map_err(|e| e.to_string()).and_then(|r| r)
        };
        let config = crate::config::Config::load().map_err(|e| format!("{e}"));
        let inputs = crate::diagnose::Inputs {
            status: self.status(),
            models: crate::diagnose::models(config.as_ref().ok()),
            config,
            logs: crate::diagnose::logs(log_lines),
            crash_dir: nurvoice_base::paths::crash_dir(),
            gpu,
            mics,
        };
        let dir = nurvoice_base::paths::data_root().join("diagnose");
        crate::diagnose::write(&dir, &crate::diagnose::files(&inputs)).map_err(|e| Error::failed(format!("{e:#}")))
    }

    pub fn with_access(mut self, access: Access) -> Self {
        self.access = access;
        self
    }

    pub fn with_asr_config(mut self, cfg: &crate::config::Config) -> Self {
        self.child = cfg.asr_child();
        self.memo_now_max_secs = cfg.memo_now_max_secs;
        self
    }

    pub fn with_node(mut self, node: Option<Arc<crate::node::NodeHost>>) -> Self {
        self.node = node;
        self
    }

    fn node(&self) -> Result<&crate::node::NodeHost, Error> {
        self.node.as_deref().ok_or_else(|| Error::failed(tr("the node API is off; switch it on under [node] in the config.")))
    }

    /// A re-transcription request: `model` (catalog id or path) and `engine`
    /// pick the child, everything else overrides the ASR parameters.
    fn rerun(&self, overrides: serde_json::Value) -> Result<(AsrParams, Option<ChildSpec>), Error> {
        let mut overrides = overrides;
        let (model, engine) = match overrides.as_object_mut() {
            Some(o) => (o.remove("model"), o.remove("engine")),
            None => (None, None),
        };
        let text = |v: Option<serde_json::Value>, what: &str| -> Result<Option<String>, Error> {
            match v {
                None | Some(serde_json::Value::Null) => Ok(None),
                Some(serde_json::Value::String(s)) if s.trim().is_empty() => Ok(None),
                Some(serde_json::Value::String(s)) => Ok(Some(s)),
                Some(_) => Err(Error::invalid(format!("{what} must be a string"))),
            }
        };
        let (model, engine) = (text(model, "model")?, text(engine, "engine")?);
        let params = self.params(overrides)?;
        Ok((params, self.model_override(model, engine)?))
    }

    fn model_override(&self, model: Option<String>, engine: Option<String>) -> Result<Option<ChildSpec>, Error> {
        Ok(match model {
            None if engine.is_some() => return Err(Error::invalid("engine only together with model")),
            None => None,
            // the model of the config, wherever the user keeps it
            Some(m) if Path::new(&m) == self.child.model => Some(ChildSpec { engine: engine.or_else(|| self.child.engine.clone()), ..self.child.clone() }),
            Some(m) => {
                let (catalog, _) = nurvoice_models::Catalog::load();
                let spec = ChildSpec::for_model(
                    &catalog,
                    &nurvoice_models::models_dir(),
                    &m,
                    engine.as_deref(),
                    self.child.use_gpu,
                    self.child.accel,
                )
                .map_err(Error::invalid)?;
                Some(ChildSpec { onnx_gpu: self.child.onnx_gpu, ..spec })
            }
        })
    }

    /// Run on the socket thread: neither decoding nor filing blocks the
    /// control loop. A dictation can interrupt the worker and take its place.
    fn transcribe_file(
        &self, path: &str, language: Option<String>, model: Option<String>, keep: bool, connected: &dyn Fn() -> bool,
    ) -> Result<Response, Error> {
        const POLL: Duration = Duration::from_millis(100);
        let disconnected = || Error::failed("transcription client disconnected");
        let child = self.model_override(model, None)?;
        let spec = child.as_ref().unwrap_or(&self.child);
        if !spec.model.exists() {
            return Err(Error::failed(format!("no speech model installed at {}; download a model in NurVoice", spec.model.display())));
        }
        let mut params = self.defaults.clone();
        if language.is_some() {
            params.language = language;
        }
        let params = spec.fit_language(&params);
        let _slot = loop {
            if !connected() {
                return Err(disconnected());
            }
            match self.file_slot.try_lock() {
                Ok(slot) => break slot,
                Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(POLL),
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            }
        };
        let samples: Arc<[f32]> = crate::audio_in::decode_file(Path::new(path)).map_err(|e| Error::failed(format!("{path}: {e:#}")))?.into();
        let secs = samples.len() as f32 / nurvoice_base::audio::RATE as f32;
        let class = if secs <= self.memo_now_max_secs as f32 {
            nurvoice_proto::api::JobClass::Urgent
        } else {
            nurvoice_proto::api::JobClass::Own
        };
        use nurvoice_proto::timeline::Reason;
        let progress = if keep {
            nurvoice_node::Progress::new()
        } else {
            nurvoice_node::Progress::for_job(nurvoice_proto::api::JobId::new())
        };
        let mut transcript = loop {
            progress.mark(Reason::Queued);
            if !connected() {
                return Err(disconnected());
            }
            let id = NodeWork::next_id();
            let (reply, mut rx) = tokio::sync::oneshot::channel();
            self.send(Ev::NodeJob(NodeWork {
                progress: progress.clone(),
                id,
                samples: samples.clone(),
                params: params.clone(),
                class,
                child: child.clone(),
                by_voice: false,
                phone: None,
                reply,
            }))?;
            let result = loop {
                use tokio::sync::oneshot::error::TryRecvError;
                if !connected() {
                    rx.close();
                    self.send(Ev::NodeCancel(id))?;
                    return Err(disconnected());
                }
                match rx.try_recv() {
                    Ok(result) => break result,
                    Err(TryRecvError::Empty) => std::thread::sleep(POLL),
                    Err(TryRecvError::Closed) => return Err(Error::failed("service stopped")),
                }
            };
            match result {
                Ok(t) => break t,
                Err(NodeFailure::Dictation) => { progress.mark(Reason::Retry); continue; }
                Err(NodeFailure::Cancelled) => return Err(Error::failed("transcription cancelled")),
                Err(NodeFailure::Failed(e)) => return Err(Error::failed(e)),
            }
        };
        transcript.text = transcript.text.trim().to_string();
        let model = spec.model_name();
        progress.mark(Reason::Done);
        if keep {
            let id = self.keep_file(&samples, &model, &params, &transcript, &progress).map_err(|e| Error::failed(format!("save memo: {e:#}")))?;
            self.send(Ev::FileKept { id, forced: class == nurvoice_proto::api::JobClass::Urgent })?;
        }
        Ok(Response::Transcription {
            text: transcript.text,
            language: params.language.unwrap_or_else(|| nurvoice_base::lang::AUTO.into()),
            model,
            segments: transcript.segments,
        })
    }

    fn keep_file(&self, samples: &[f32], model: &str, params: &AsrParams, transcript: &crate::asr::Transcript, progress: &nurvoice_node::Progress) -> anyhow::Result<i64> {
        let archive = self.archive.lock().unwrap().another()?.watched(Some(self.hub.archive_watch()));
        let tracks = [(Source::Mic { target: None }, samples.to_vec())];
        let memo = archive.reserve_recording(Kind::Memo, 1, &tracks)?;
        // Once the track exists, a queued memo would be transcribed a second time.
        archive.set_status(memo.id, Status::Transcribing)?;
        let saved = archive.add_tracks(&memo, &tracks).and_then(|()| {
            archive.add_transcript(memo.id, model, params, transcript, &transcript.text)
        });
        if let Err(e) = saved {
            let _ = archive.set_status(memo.id, Status::Failed);
            return Err(e);
        }
        progress.mark(nurvoice_proto::timeline::Reason::Saved);
        archive.stations(memo.id, progress.timeline().events());
        Ok(memo.id)
    }

    /// `AccelTest`: the test sentence through exactly the child build `variant`.
    fn accel_test(&self, variant: &str, model: &str) -> Result<AccelTestResult, Error> {
        let v = Variant::parse(variant).ok_or_else(|| Error::invalid(format!("unknown variant {variant:?} (cpu, cuda, vulkan)")))?;
        let (catalog, _) = nurvoice_models::Catalog::load();
        let dir = nurvoice_models::models_dir();
        let mut spec = match model.trim() {
            "" => self.child.clone(),
            m if Path::new(m) == self.child.model => self.child.clone(),
            m => ChildSpec::for_model(&catalog, &dir, m, None, true, Accel::Auto).map_err(Error::invalid)?,
        };
        let whisper = spec.is_whisper(&catalog, &dir);
        if !whisper && v != Variant::Cuda {
            return Err(Error::invalid("an onnx model is tested on cuda; the other builds run it on the processor"));
        }
        (spec.use_gpu, spec.accel, spec.onnx_gpu) = (true, Accel::Only(v), true);
        let r = if whisper {
            crate::accel_test::run(&spec, &self.defaults)
        } else {
            let cpu = ChildSpec { use_gpu: false, accel: Accel::Only(Variant::Cpu), onnx_gpu: false, ..spec.clone() };
            crate::accel_test::compare(&spec, &cpu, &self.defaults)
        }
        .map_err(|e| Error::failed(format!("{e:#}")))?;
        log::info!(
            "accel test {} with {}: {} of {} words wrong in {} ms{} ({}): {:?}",
            v.name(),
            spec.model_name(),
            r.errors,
            r.words,
            r.elapsed_ms,
            r.cpu_ms.map(|c| format!(", processor {c} ms")).unwrap_or_default(),
            if r.passed { "passed" } else { "failed" },
            r.heard
        );
        Ok(r)
    }

    /// The `[ai]` section of the loaded config; off without it.
    pub fn with_ai(mut self, ai: AiConfig, prompt: PromptContext) -> Self {
        self.ai = ai;
        self.prompt = prompt;
        self
    }

    /// A command for the control loop that answers with success or a message.
    fn on_loop(&self, ev: impl FnOnce(Sender<Result<(), String>>) -> Ev) -> Result<(), Error> {
        let (tx, rx) = channel();
        self.send(ev(tx))?;
        rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?.map_err(Error::failed)
    }

    fn send(&self, ev: Ev) -> Result<(), Error> {
        self.events.lock().unwrap().send(ev).map_err(|_| Error::failed("service stopped"))
    }

    /// `overrides` on top of the configured ASR parameters.
    fn params(&self, overrides: serde_json::Value) -> Result<AsrParams, Error> {
        let mut base = serde_json::to_value(&self.defaults).map_err(Error::failed)?;
        match overrides {
            serde_json::Value::Null => {}
            serde_json::Value::Object(o) => {
                let b = base.as_object_mut().expect("AsrParams is a struct");
                b.extend(o);
            }
            _ => return Err(Error::invalid("params must be a JSON object")),
        }
        let params: AsrParams = serde_json::from_value(base).map_err(Error::invalid)?;
        if !(1..=MAX_BEAM_SIZE).contains(&params.beam_size) {
            return Err(Error::invalid(format!("beam_size must be 1 to {MAX_BEAM_SIZE}")));
        }
        if params.threads > MAX_THREADS {
            return Err(Error::invalid(format!("threads must be at most {MAX_THREADS}")));
        }
        // the VAD model is a file whisper.cpp parses: the configured one or one in the model folder
        if let Some(v) = params.vad_model.as_deref()
            && self.defaults.vad_model.as_deref() != Some(v)
            && !crate::asr_process::in_folder(Path::new(v), &nurvoice_models::models_dir())
        {
            return Err(Error::invalid(trf("model {model} is not in the model folder.", &[("model", &v)])));
        }
        Ok(params)
    }

    /// An engine for a config the settings send; it is not saved. The key is
    /// the one typed in. The stored key is only used for the provider it was
    /// saved for: a caller must not send it to an address of its choosing.
    fn ai_engine(&self, config: AiConfig, api_key: Option<Secret>) -> Result<nurvoice_ai::Engine, Error> {
        let key = match api_key.map(|s| s.0).filter(|k| !k.trim().is_empty()) {
            Some(k) => Some(k),
            None if config.api_key_ref.is_none() => None,
            None if same_provider(&config, &self.ai) => nurvoice_ai::key_for(&config).map_err(Error::failed)?,
            None => {
                return Err(Error::invalid(
                    tr("the saved key only works for the saved provider; enter the key for another one."),
                ));
            }
        };
        nurvoice_ai::Engine::new(config, key).map(|e| e.with_context(self.prompt.clone())).map_err(|e| match e {
            nurvoice_ai::Error::Config(_) => Error::invalid(e),
            _ => Error::failed(e),
        })
    }

    fn resummarize(&self, id: i64) -> Result<(), Error> {
        if !self.ai.active() {
            return Err(Error::failed(tr("ai titles and summaries are off.")));
        }
        let archive = self.archive.lock().unwrap();
        match archive.latest_transcript(id) {
            Ok(Some(_)) => {}
            Ok(None) => return Err(Error::invalid(trf("recording {id} has no transcript.", &[("id", &id)]))),
            Err(e) => return Err(Error::failed(e)),
        }
        // schnipsel are dictations into other windows; they never go to a provider
        if archive.kind(id).map_err(Error::failed)? == crate::archive::Kind::Snippet {
            return Err(Error::invalid(tr("snippets get no ai notes.")));
        }
        drop(archive);
        self.send(Ev::Resummarize(id))
    }

    /// The note folder's thread answers; it may be busy with a first export.
    fn keep_as_note(&self, id: i64) -> Result<String, Error> {
        if self.archive.lock().unwrap().kind(id).is_err() {
            return Err(Error::invalid(trf("no recording {id}.", &[("id", &id)])));
        }
        let (tx, rx) = channel();
        self.send(Ev::KeepAsNote { id, reply: tx })?;
        rx.recv_timeout(KEEP_TIMEOUT).map_err(Error::failed)?.map_err(Error::failed)
    }

    /// `SetTags` and `ShowVersion`: the archive changes here, the note file
    /// follows on the note folder's thread.
    fn note_change(&self, id: i64, change: impl FnOnce(&Archive) -> anyhow::Result<()>) -> Result<(), Error> {
        let archive = self.archive.lock().unwrap();
        if archive.kind(id).is_err() {
            return Err(Error::invalid(trf("no recording {id}.", &[("id", &id)])));
        }
        change(&archive).map_err(|e| Error::invalid(format!("{e:#}")))?;
        drop(archive);
        self.send(Ev::NoteChanged(id))
    }

    /// `SetSpeakers`: the archive renames on this thread (every version, the
    /// AI notes), the note file follows on the note folder's thread and the
    /// control loop remembers the names for the gespräch's source.
    fn set_speakers(&self, id: i64, me: Option<String>, others: Option<Vec<String>>, voices: Option<Vec<String>>) -> Result<(), Error> {
        use nurvoice_base::meeting as mtg;
        let archive = self.archive.lock().unwrap();
        let Some(row) = archive.row(id, true).map_err(Error::failed)? else {
            return Err(Error::invalid(trf("no recording {id}.", &[("id", &id)])));
        };
        if row.kind != crate::archive::Kind::Meeting {
            return Err(Error::invalid(tr("only a gespräch has speakers.")));
        }
        if row.status == crate::archive::Status::Transcribing {
            return Err(Error::failed(tr("the recording is being transcribed right now; try again in a moment.")));
        }
        let mut info = archive.meeting(id).map_err(Error::failed)?.unwrap_or_default();
        if let Some(me) = me {
            info.me = mtg::clean_name(&me);
        }
        if let Some(others) = others {
            info.others = mtg::clean_names(&others);
        }
        if let Some(names) = voices {
            if names.len() > info.voices.len() {
                return Err(Error::invalid(trf("the gespräch has {n} voice(s) told apart.", &[("n", &info.voices.len())])));
            }
            for (v, n) in info.voices.iter_mut().zip(names) {
                v.name = mtg::clean_name(&n);
            }
        }
        let lang = nurvoice_base::i18n::language();
        let renamed = archive.rename_speakers(id, &info, Some(lang.as_str()).filter(|l| !l.is_empty())).map_err(Error::failed)?;
        drop(archive);
        log::info!("speakers of gespräch {id} renamed ({} label(s) changed)", renamed.len());
        let names: Vec<String> = info.voices.iter().filter_map(|v| v.name.clone()).chain(info.others.iter().cloned()).collect();
        self.send(Ev::NamesUsed { source: info.source, names })?;
        self.send(Ev::NoteChanged(id))
    }

    /// `Delete` and `DeleteAudio`: what the note folder holds of the
    /// recording is looked up first, then the archive trashes the recording
    /// (or deletes the audio), then those files go. Refused while the
    /// recording is transcribed.
    fn delete(&self, id: i64, audio_only: bool) -> Result<(), Error> {
        let archive = self.archive.lock().unwrap();
        let Some(row) = archive.row(id, true).map_err(Error::failed)? else {
            return Err(Error::invalid(trf("no recording {id}.", &[("id", &id)])));
        };
        if row.status == crate::archive::Status::Transcribing {
            return Err(Error::failed(tr("the recording is being transcribed right now; try again in a moment.")));
        }
        if audio_only && archive.transcript_count(id).map_err(Error::failed)? == 0 {
            return Err(Error::invalid(tr("the recording has no text yet; without its audio nothing would be left.")));
        }
        let files = crate::vault::own_files(&archive, id, !audio_only).unwrap_or_else(|e| {
            log::warn!("note folder files of recording {id}: {e:#}");
            Vec::new()
        });
        if audio_only {
            archive.delete_audio(id).map_err(Error::failed)?;
        } else {
            archive.delete(id).map_err(Error::failed)?;
        }
        drop(archive);
        crate::vault::remove(&files);
        log::info!("recording {id}: {}", if audio_only { "audio deleted" } else { "into the trash" });
        if !audio_only {
            self.hub.recording_removed(id);
        }
        // the control loop forgets it; a failure there costs nothing deleted
        let _ = self.send(Ev::Deleted { id, audio_only });
        Ok(())
    }

    /// `Delete` for every recording outside the trash; one being transcribed
    /// stays.
    fn delete_all(&self) -> Result<u32, Error> {
        let ids = {
            let a = self.archive.lock().unwrap();
            let trashed = a.trashed_ids().map_err(Error::failed)?;
            a.ids().map_err(Error::failed)?.into_iter().filter(|id| !trashed.contains(id)).collect::<Vec<_>>()
        };
        let mut n = 0;
        for id in ids {
            match self.delete(id, false) {
                Ok(()) => n += 1,
                Err(e) => log::warn!("delete all: recording {id} stays: {}", e.message),
            }
        }
        Ok(n)
    }

    /// Purges every recording in the trash; its note files went when it was
    /// trashed.
    fn empty_trash(&self) -> Result<u32, Error> {
        let archive = self.archive.lock().unwrap();
        let mut n = 0;
        for id in archive.trashed_ids().map_err(Error::failed)? {
            match archive.purge(id) {
                Ok(()) => n += 1,
                Err(e) => log::warn!("empty trash: recording {id}: {e:#}"),
            }
        }
        log::info!("trash emptied: {n} recording(s) deleted for good");
        Ok(n)
    }

    /// Reads on a connection of its own, so List and the control loop go on
    /// while a large archive is copied.
    fn export(&self, id: Option<i64>, dir: &str) -> Result<ExportInfo, Error> {
        if dir.trim().is_empty() {
            return Err(Error::invalid(tr("no folder chosen for the export.")));
        }
        let dir = crate::config::expand_home(Path::new(dir.trim()));
        if !dir.is_absolute() {
            return Err(Error::invalid(tr("the folder needs its full path.")));
        }
        let archive = self.archive.lock().unwrap().another().map_err(Error::failed)?;
        let ids = match id {
            Some(id) => {
                if archive.kind(id).is_err() {
                    return Err(Error::invalid(trf("no recording {id}.", &[("id", &id)])));
                }
                vec![id]
            }
            None => archive.ids().map_err(Error::failed)?,
        };
        crate::vault::export(&archive, &ids, &dir).map_err(|e| Error::failed(format!("{e:#}")))
    }

    /// The next chord with its gesture ("hold ctrl+y", "double f13"); "" when
    /// Escape cancelled or nothing came. A second capture replaces the first: dropping the first's sender ends
    /// its wait with "" at once. Each one clears the slot only while it still
    /// owns it, so the first never removes the second's sender.
    fn capture_hotkey(&self, timeout_secs: u32) -> String {
        let (tx, rx) = channel();
        let turn = {
            let mut owner = self.capture_turn.lock().unwrap();
            *owner += 1;
            *nurvoice_base::chord::CAPTURE.lock().unwrap() = Some(tx);
            *owner
        };
        let mut got = rx.recv_timeout(Duration::from_secs(timeout_secs.clamp(1, 60) as u64)).ok();
        // a tap becomes a double tap if the same chord goes down again in time
        if got.as_deref().is_some_and(|h| h.starts_with("tap "))
            && let Ok(again) = rx.recv_timeout(Duration::from_millis(nurvoice_base::chord::DOUBLE_TAP_GAP_MS + 150))
            && again.starts_with("double ")
        {
            got = Some(again);
        }
        let owner = self.capture_turn.lock().unwrap();
        if *owner == turn {
            nurvoice_base::chord::CAPTURE.lock().unwrap().take();
        }
        got.unwrap_or_default()
    }

    fn mic_test_start(&self, mic: String, gain_db: f64, denoise: bool) -> Result<(), Error> {
        // "" is the configured microphone; Mic { target: None } would be the system default
        let source = (!mic.is_empty()).then_some(Source::Mic { target: Some(mic) });
        let proc = Processing { gain_db: gain_db.clamp(-12.0, 30.0) as f32, denoise, echo_cancel: false };
        let (tx, rx) = channel();
        self.send(Ev::MicTestStart { source, proc, reply: tx })?;
        let level = rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?.map_err(Error::failed)?;
        *self.mic_level.lock().unwrap() = Some(level);
        Ok(())
    }

    fn mic_test_stop(&self) -> Result<MicTestResult, Error> {
        self.mic_level.lock().unwrap().take();
        let (tx, rx) = channel();
        self.send(Ev::MicTestStop { reply: tx })?;
        let (stats, text_rx) = rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?.map_err(Error::failed)?;
        // the worker may have to load Whisper first, or finish a long job;
        // the level figures and the WAV count even without a transcript
        let text = match text_rx.recv_timeout(self.mic_test_wait) {
            Ok(t) => t,
            Err(RecvTimeoutError::Timeout) => Err(tr("the speech model is busy; the text does not come in time.").into()),
            Err(RecvTimeoutError::Disconnected) => Err(tr("the transcription worker is not running.").into()),
        };
        Ok(match text {
            Ok(t) => MicTestResult { stats, text: Some(t.trim().to_string()), error: None },
            Err(e) => MicTestResult { stats, text: None, error: Some(e) },
        })
    }
}

/// A body that has to be JSON of this shape.
fn body_of<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| ApiError::new(ErrorCode::BadRequest, format!("invalid body: {e}")))
}

fn no_list() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no device list")
}

impl Daemon {
    fn local_answer(&self, method: &str, path: &str, body: &[u8]) -> Result<serde_json::Value, ApiError> {
        if !self.access.maintenance {
            return Err(ApiError::new(ErrorCode::Busy, "config.toml: restricted mode"));
        }
        let unknown = || ApiError::new(ErrorCode::NotFound, "unknown path");
        let parts: Vec<&str> = path.strip_prefix("/local/v1/").ok_or_else(unknown)?.split('/').collect();
        let answer = match (method, parts.as_slice()) {
            ("GET", ["devices"]) => serde_json::to_value(self.swarm()),
            ("POST", ["devices", "refresh"]) => {
                if let Some(node) = &self.node {
                    node.refresh_devices();
                }
                serde_json::to_value(self.swarm())
            }
            ("POST", ["devices", "renew"]) => {
                if body_of::<serde_json::Value>(body)? != serde_json::json!({"confirm":true}) {
                    return Err(ApiError::new(ErrorCode::Forbidden, "renewal requires explicit local confirmation"));
                }
                let node = self.node.as_ref().ok_or_else(no_list)?;
                node.request_renewal().map_err(|_| ApiError::new(ErrorCode::Busy, "cannot renew device identity"))?;
                Ok(serde_json::json!({"restart_required":true}))
            }
            ("PATCH", ["devices", id, "rules"]) => {
                let book = self.node.as_ref().and_then(|n| n.devices()).ok_or_else(no_list)?;
                serde_json::to_value(book.set_rules(device_id(id)?, body_of(body)?)?)
            }
            ("DELETE", ["devices", id]) => {
                let id = device_id(id)?;
                let node = self.node.as_ref().ok_or_else(no_list)?;
                let book = node.devices().ok_or_else(no_list)?;
                if id == book.device() {
                    return Err(ApiError::new(ErrorCode::BadRequest, "cannot remove this device locally"));
                }
                if book.live_record(&id).is_none() {
                    return Err(ApiError::new(ErrorCode::NotFound, "no such device"));
                }
                node.remove_device(id).map_err(|e| {
                    log::warn!("removing a device: {e:#}");
                    ApiError::new(ErrorCode::Busy, "the removal could not be stored")
                })?;
                // the others hear of it with the round that starts now, or
                // come for it when they wait here
                Ok(serde_json::json!({"listed":true, "told":0}))
            }
            ("GET", ["recordings", id, "share"]) => serde_json::to_value(self.share(id)?),
            ("PUT", ["recordings", id, "share"]) => {
                let put: SharePut = body_of(body)?;
                serde_json::to_value(self.set_share(id, put.shared)?)
            }
            _ => return Err(unknown()),
        };
        answer.map_err(|e| ApiError::new(ErrorCode::Internal, e.to_string()))
    }

    fn swarm(&self) -> Devices {
        match &self.node {
            Some(node) => node.swarm(),
            None => {
                let id = self.archive.lock().unwrap_or_else(|e| e.into_inner()).device();
                let me = crate::node::only_device(id, crate::node::host_name(), &["collection", "compute"]);
                Devices { devices: vec![me], sync: SyncState::default() }
            }
        }
    }

    fn share(&self, id: &str) -> Result<RecordingShare, ApiError> {
        let missing = || ApiError::new(ErrorCode::NotFound, "no such recording");
        let id: i64 = id.parse().map_err(|_| missing())?;
        let archive = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        archive.sharing(id).map_err(archive_failed)?.ok_or_else(missing)
    }

    /// Marks one own recording; without a mark it follows the rule for new
    /// ones as it is now.
    fn set_share(&self, id: &str, shared: Option<bool>) -> Result<RecordingShare, ApiError> {
        let now = self.share(id)?;
        if !now.editable {
            return Err(ApiError::new(ErrorCode::Forbidden, "only the device that made a recording decides about it"));
        }
        let mark = match shared {
            Some(true) => Some(ShareMark::Shared),
            Some(false) => Some(ShareMark::Local),
            None if now.override_shared.is_none() => return Ok(now),
            None => None,
        };
        let row: i64 = now.recording.parse().map_err(|_| ApiError::new(ErrorCode::NotFound, "no such recording"))?;
        self.archive.lock().unwrap_or_else(|e| e.into_inner()).set_share(row, mark).map_err(archive_failed)?;
        self.share(id)
    }
}

fn device_id(id: &str) -> Result<DeviceId, ApiError> {
    DeviceId::parse(id).map_err(|_| ApiError::new(ErrorCode::BadRequest, "invalid device id"))
}

fn archive_failed(e: anyhow::Error) -> ApiError {
    log::warn!("sharing of a recording: {e:#}");
    ApiError::new(ErrorCode::Internal, "the archive failed")
}

impl nurvoice_ipc::LocalApi for Daemon {
    fn local(&self, method: &str, path: &str, body: &[u8]) -> (u16, serde_json::Value) {
        match self.local_answer(method, path, body) {
            Ok(v) => (200, v),
            Err(e) => (e.code.http_status(), serde_json::json!({ "error": e })),
        }
    }
}

impl Handler for Daemon {
    fn handle(&self, req: Request) -> Result<Response, Error> {
        self.handle_connected(req, &|| true)
    }

    fn handle_connected(&self, req: Request, connected: &dyn Fn() -> bool) -> Result<Response, Error> {
        if !self.access.allows(&req) {
            return Err(Error::failed("config.toml: restricted mode"));
        }
        Ok(match req {
            Request::Ping => {
                Response::Pong(Pong { protocol: VERSION, daemon: nurvoice_base::VERSION.into(), pid: std::process::id() })
            }
            Request::List { limit, brief, before, query } => {
                let page = Page { limit: limit as i64, brief, before: before.map(|c| (c.created_at, c.id)), query };
                let rows = self.archive.lock().unwrap().list_page(&page).map_err(Error::failed)?;
                Response::Recordings(serde_json::to_value(rows).map_err(Error::failed)?)
            }
            Request::Recording { id } => {
                let archive = self.archive.lock().unwrap();
                let trashed = archive.trashed_ids().map_err(Error::failed)?.contains(&id);
                let row = archive.row(id, true).map_err(Error::failed)?.filter(|_| !trashed);
                Response::Recordings(serde_json::to_value(Vec::from_iter(row)).map_err(Error::failed)?)
            }
            Request::TranscribeFile { path, language, model, keep } => self.transcribe_file(&path, language, model, keep, connected)?,
            Request::TranscribeNow { id } => {
                self.send(Ev::TranscribeNow(id.filter(|i| *i > 0)))?;
                Response::Done
            }
            Request::Retranscribe { id, params } => {
                let (params, child) = self.rerun(params)?;
                self.send(Ev::Retranscribe(id, params, child))?;
                Response::Done
            }
            Request::SetShare { id, mark } => {
                self.archive.lock().unwrap().set_share(id, mark).map_err(Error::failed)?;
                Response::Done
            }
            Request::Timeline { id } => {
                let timeline = self.archive.lock().unwrap().timeline(id).map_err(Error::failed)?;
                Response::Timeline(serde_json::to_value(timeline).map_err(Error::failed)?)
            }
            Request::Transcripts { id } => {
                let rows = self.archive.lock().unwrap().transcripts(id).map_err(Error::failed)?;
                Response::Transcripts(serde_json::to_value(rows).map_err(Error::failed)?)
            }
            Request::CaptureHotkey { timeout_secs } => Response::Hotkey(self.capture_hotkey(timeout_secs)),
            Request::MicTestStart { mic, gain_db, denoise } => {
                self.mic_test_start(mic, gain_db, denoise)?;
                Response::Done
            }
            Request::MicTestLevel => Response::Level(
                self.mic_level.lock().unwrap().as_ref().map_or(0.0, |l| f32::from_bits(l.load(Ordering::Relaxed)) as f64),
            ),
            Request::MicTestStop => Response::MicTest(self.mic_test_stop()?),
            Request::Status => Response::Status(self.status()),
            Request::Diagnose { log_lines } => {
                Response::Diagnose(self.diagnose(log_lines.unwrap_or(crate::diagnose::DEFAULT_LOG_LINES))?)
            }
            Request::ListMicrophones => {
                let (tx, rx) = channel();
                self.send(Ev::ListMicrophones { reply: tx })?;
                Response::Microphones(rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?.map_err(Error::failed)?)
            }
            Request::GpuInfo => {
                let (tx, rx) = channel();
                self.send(Ev::GpuInfo { reply: tx })?;
                Response::Gpu(rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?)
            }
            Request::AiTest { config, api_key } => {
                Response::AiTest(self.ai_engine(config, api_key)?.test().map_err(Error::failed)?)
            }
            Request::AiModels { config, api_key } => {
                Response::AiModels(self.ai_engine(config, api_key)?.models().map_err(Error::failed)?)
            }
            Request::Resummarize { id } => {
                self.resummarize(id)?;
                Response::Done
            }
            Request::AccelTest { variant, model } => Response::AccelTest(self.accel_test(&variant, &model)?),
            Request::KeepAsNote { id } => Response::Note(self.keep_as_note(id)?),
            Request::SetTags { id, tags } => {
                let tags = nurvoice_base::vault::clean_tags(tags);
                self.note_change(id, |a| a.set_tags(id, &tags))?;
                Response::Done
            }
            Request::ShowVersion { id, transcript } => {
                self.note_change(id, |a| a.show_version(id, transcript))?;
                Response::Done
            }
            Request::SetVault { on, dir, audio } => {
                let (tx, rx) = channel();
                self.send(Ev::SetVault { on, dir, audio, reply: tx })?;
                rx.recv_timeout(KEEP_TIMEOUT).map_err(Error::failed)?.map_err(Error::failed)?;
                Response::Done
            }
            Request::Delete { id } => {
                self.delete(id, false)?;
                Response::Deleted(1)
            }
            Request::DeleteAudio { id } => {
                self.delete(id, true)?;
                Response::Deleted(1)
            }
            Request::DeleteAll => Response::Deleted(self.delete_all()?),
            Request::Restore { id } => {
                self.archive.lock().unwrap().restore(id).map_err(|e| Error::invalid(format!("{e:#}")))?;
                let _ = self.send(Ev::NoteChanged(id));
                Response::Done
            }
            Request::EmptyTrash => Response::Deleted(self.empty_trash()?),
            Request::Export { id, dir } => Response::Export(self.export(id, &dir)?),
            Request::ListAudioApps => Response::AudioApps(nurvoice_platform::audio_apps().map_err(|e| Error::failed(format!("{e:#}")))?),
            Request::MeetingStart { source, names, me } => {
                self.on_loop(|reply| Ev::MeetingStart { source, names, me, reply })?;
                Response::Done
            }
            Request::MeetingUpdate { source, names, me } => {
                self.on_loop(|reply| Ev::MeetingUpdate { source, names, me, reply })?;
                Response::Done
            }
            Request::MeetingLevels => Response::MeetingLevels(self.hub.meeting_levels()),
            Request::Shown { id } => {
                log::debug!("the app shows recording {id:?}");
                self.hub.shown(id);
                if let Some(id) = id {
                    self.send(Ev::Shown(id))?;
                }
                Response::Done
            }
            // the socket transport answers it through `subscribe`
            Request::Subscribe { .. } => return Err(Error::invalid("events need a connection of their own")),
            Request::MeetingStop => {
                self.on_loop(|reply| Ev::MeetingStop { reply })?;
                Response::Done
            }
            Request::MeetingDefaults { source } => {
                let (tx, rx) = channel();
                self.send(Ev::MeetingDefaults { source, reply: tx })?;
                let mut d = rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?;
                d.app_capture = nurvoice_platform::app_capture();
                Response::MeetingDefaults(Box::new(d))
            }
            Request::ForgetNames { source } => {
                let (tx, rx) = channel();
                self.send(Ev::ForgetNames { source, reply: tx })?;
                rx.recv_timeout(LOOP_TIMEOUT).map_err(Error::failed)?;
                Response::Done
            }
            Request::SetSpeakers { id, me, others, voices } => {
                self.set_speakers(id, me, others, voices)?;
                Response::Done
            }
            Request::Pair { name, own, valid_for_secs } => {
                let node = self.node()?;
                if name.trim().is_empty() {
                    return Err(Error::invalid(tr("a pairing needs a name.")));
                }
                let valid_for = valid_for_secs.map_or(crate::node::PAIRING_VALID_DEFAULT, Duration::from_secs);
                if valid_for < Duration::from_secs(60) || valid_for > crate::node::PAIRING_VALID_MAX {
                    return Err(Error::invalid(tr("a pairing ticket is valid for at least a minute and at most 24 hours.")));
                }
                let (t, expires_at) = node.pair(&name, own, valid_for).map_err(|e| Error::failed(format!("{e:#}")))?;
                log::info!(
                    "pairing ticket for {:?} ({}), valid for {} s",
                    name.trim(),
                    if own { "own device" } else { "foreign service" },
                    valid_for.as_secs()
                );
                Response::Pairing(PairingInfo {
                    uri: t.to_uri(),
                    code: t.encode(),
                    node: t.name.clone(),
                    client: name.trim().into(),
                    expires_at,
                    valid_for_secs: valid_for.as_secs(),
                })
            }
            Request::PairPeer { ticket } => {
                let node = self.node()?;
                let parsed: nurvoice_proto::pairing::PairingTicket =
                    ticket.trim().parse().map_err(|e| Error::invalid(format!("{e}")))?;
                let p = node.redeem_peer(&ticket).map_err(|e| Error::failed(format!("{e:#}")))?;
                log::info!("paired with node {:?} as a peer", parsed.name);
                Response::Peer(PeerEntry {
                    device: p.device.map(|d| d.to_string()),
                    node: parsed.name,
                    url: p.url,
                    fingerprint: p.fingerprint,
                    iroh: p.iroh,
                    relays: p.relays,
                    token: p.token,
                })
            }
            Request::Unpair { name } => {
                let gone = self.node()?.tokens().remove(name.trim()).map_err(|e| Error::failed(format!("{e:#}")))?;
                if gone {
                    log::info!("pairing of {:?} removed", name.trim());
                }
                Response::Done
            }
            Request::PairedClients => Response::PairedClients(
                self.node()?
                    .tokens()
                    .list()
                    .map_err(|e| Error::failed(format!("{e:#}")))?
                    .into_iter()
                    .map(|p| PairedClient { name: p.name, own: p.own, created_at: p.created_at, last_seen: p.last_seen, device: p.device })
                    .collect(),
            ),
            Request::SyncNow => {
                if !self.node()?.net().sync_now() {
                    return Err(Error::failed(tr("no other device is set up to sync with.")));
                }
                log::info!("sync with the peers now, as asked");
                Response::Done
            }
            Request::CancelAi { id } => {
                self.on_loop(|reply| Ev::CancelNotes { id, reply })?;
                Response::Done
            }
            Request::Shutdown => {
                // a moment for the transport to deliver this answer before the process ends
                let events = self.events.lock().unwrap().clone();
                std::thread::Builder::new()
                    .name("shutdown".into())
                    .spawn(move || {
                        std::thread::sleep(Duration::from_millis(100));
                        let _ = events.send(Ev::Shutdown);
                    })
                    .map_err(Error::failed)?;
                Response::Done
            }
        })
    }

    fn subscribe(&self, levels: bool, app: bool) -> Result<Receiver<Event>, Error> {
        Ok(self.hub.subscribe_as(levels, app))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_base::ipc::MicStats;
    use std::sync::mpsc::Receiver;
    use std::thread;
    use std::time::Instant;

    fn daemon(name: &str) -> (Arc<Daemon>, Receiver<Ev>) {
        let dir = std::env::temp_dir().join(format!("nurvoiced-ipc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, rx) = channel();
        let d = Daemon::new(Archive::open(&dir).unwrap(), tx, Default::default(), AsrParams::default());
        (Arc::new(d), rx)
    }

    fn stats() -> MicStats {
        MicStats { secs: 2.0, peak_db: -3.0, speech_db: -14.0, noise_db: -60.0, clipped_pct: 0.0, wav: "/x/mic-test.wav".into() }
    }

    #[test]
    fn meeting_levels_come_from_the_hub() {
        use nurvoice_base::meeting::MeetingLevels;
        let (d, _rx) = daemon("levels");
        let ask = || match d.handle(Request::MeetingLevels).unwrap() {
            Response::MeetingLevels(l) => l,
            other => panic!("{other:?}"),
        };
        assert_eq!(ask(), MeetingLevels::default());
        let mic = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let other = Arc::new(AtomicU32::new(0.25f32.to_bits()));
        *d.hub.levels().lock().unwrap() = Some([mic, other]);
        assert_eq!(ask(), MeetingLevels { mic: 0.5, other: 0.25 });
    }

    #[test]
    fn delete_answers_subscribers_and_refuses_what_it_must_not_take() {
        use crate::archive::{Kind, Status};
        use crate::asr::Transcript;
        use nurvoice_base::audio::Source;
        let (d, rx) = daemon("delete");
        let (done, bare, busy) = {
            let a = d.archive.lock().unwrap();
            let add = |kind| a.add_recording(kind, 1, &[(Source::Mic { target: None }, vec![0.0; 160])]).unwrap();
            let (done, bare, busy) = (add(Kind::Memo), add(Kind::Snippet), add(Kind::Memo));
            let t = Transcript { text: "da".into(), segments: vec![], elapsed: Duration::from_millis(1) };
            a.add_transcript(done, "turbo", &AsrParams::default(), &t, "da").unwrap();
            a.set_status(busy, Status::Transcribing).unwrap();
            (done, bare, busy)
        };
        let events = d.subscribe(false, false).unwrap();
        assert!(matches!(events.recv_timeout(Duration::from_secs(1)), Ok(Event::Status(_))));

        let e = d.handle(Request::DeleteAudio { id: bare }).unwrap_err();
        assert_eq!(e.kind, nurvoice_base::ipc::ErrorKind::InvalidArgs, "without text the audio is all there is");
        assert!(d.handle(Request::Delete { id: busy }).is_err(), "not while it is transcribed");
        assert!(d.handle(Request::Delete { id: 4711 }).is_err());

        assert_eq!(d.handle(Request::DeleteAudio { id: done }).unwrap(), Response::Deleted(1));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Ev::Deleted { id, audio_only: true }) if id == done));
        assert_eq!(d.handle(Request::Delete { id: done }).unwrap(), Response::Deleted(1));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Ev::Deleted { id, audio_only: false }) if id == done));
        let removed = std::iter::from_fn(|| events.recv_timeout(Duration::from_secs(1)).ok())
            .find(|e| matches!(e, Event::Removed { .. }));
        assert_eq!(removed, Some(Event::Removed { id: done }));

        // back from the trash, then everything: the one being transcribed stays
        assert_eq!(d.handle(Request::Restore { id: done }).unwrap(), Response::Done);
        assert!(d.handle(Request::Restore { id: done }).is_err(), "not in the trash");
        assert_eq!(d.handle(Request::DeleteAll).unwrap(), Response::Deleted(2));
        assert_eq!(d.archive.lock().unwrap().trashed_ids().unwrap(), vec![done, bare]);
        assert_eq!(d.handle(Request::EmptyTrash).unwrap(), Response::Deleted(2));
        assert_eq!(d.archive.lock().unwrap().ids().unwrap(), vec![busy]);
        assert!(d.handle(Request::Export { id: None, dir: " ".into() }).is_err(), "an export needs a folder");
    }

    #[test]
    fn list_pages_brief_rows_and_whole_ones_for_old_clients() {
        use nurvoice_base::ipc::Cursor;
        use nurvoice_base::audio::Source;
        let (d, _rx) = daemon("list");
        let ids: Vec<i64> = {
            let a = d.archive.lock().unwrap();
            (0..3).map(|_| a.add_recording(crate::archive::Kind::Memo, 1, &[(Source::Mic { target: None }, vec![0.0; 160])]).unwrap()).collect()
        };
        let rows = |req| match d.handle(req).unwrap() {
            Response::Recordings(v) => v.as_array().unwrap().clone(),
            other => panic!("{other:?}"),
        };
        let old = rows(Request::list(10));
        assert_eq!(old.len(), 3);
        assert!(old[0].get("text").is_some() && old[0].get("preview").is_none(), "an old client gets whole rows");
        let p1 = rows(Request::List { limit: 2, brief: true, before: None, query: None });
        assert_eq!(p1.len(), 2);
        let last = &p1[1];
        let cursor = Cursor { created_at: last["created_at"].as_i64().unwrap(), id: last["id"].as_i64().unwrap() };
        let p2 = rows(Request::List { limit: 2, brief: true, before: Some(cursor), query: None });
        assert_eq!(p2.iter().map(|r| r["id"].as_i64().unwrap()).collect::<Vec<_>>(), [ids[0]]);
        assert!(d.handle(Request::Subscribe { levels: false, app: false }).is_err(), "Subscribe goes through the transport");
    }

    // both tests touch the global chord::CAPTURE
    static CAPTURE_TESTS: Mutex<()> = Mutex::new(());

    fn wait_for_capture(filled: bool) {
        let t = Instant::now();
        while nurvoice_base::chord::CAPTURE.lock().unwrap().is_some() != filled {
            assert!(t.elapsed() < Duration::from_secs(5), "capture slot never became {filled}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn file_jobs_follow_the_memo_threshold_and_retry_after_dictation() {
        use nurvoice_proto::api::JobClass;
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("ggml-test.bin");
        std::fs::write(&model, b"model").unwrap();
        let cfg = crate::config::Config { model, memo_now_max_secs: 1, ..Default::default() };
        let (tx, rx) = channel();
        let d = Arc::new(Daemon::new(Archive::open(dir.path()).unwrap(), tx, Default::default(), cfg.asr_params()).with_asr_config(&cfg));
        let file = dir.path().join("input.wav");
        let next = || match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Ev::NodeJob(w) => w,
            e => panic!("{e:?}"),
        };
        for (len, class) in [(16000, JobClass::Urgent), (16001, JobClass::Own)] {
            std::fs::write(&file, crate::audio_in::wav_bytes(&vec![0.1; len]).unwrap()).unwrap();
            let req = Request::TranscribeFile {
                path: file.to_str().unwrap().into(), language: Some("de".into()), model: None, keep: false,
            };
            let daemon = d.clone();
            let handle = thread::spawn(move || daemon.handle(req));
            let first = next();
            assert_eq!(first.class, class);
            assert!(first.phone.is_none() && first.child.is_none());
            first.reply.send(Err(NodeFailure::Dictation)).unwrap();
            let retry = next();
            assert_ne!(retry.id, first.id);
            assert!(Arc::ptr_eq(&first.samples, &retry.samples));
            assert_eq!(retry.params.language.as_deref(), Some("de"));
            assert_eq!(retry.class, class);
            retry.reply.send(Ok(crate::asr::Transcript { text: "hello".into(), segments: vec![], elapsed: Duration::ZERO })).unwrap();
            assert!(matches!(handle.join().unwrap().unwrap(), Response::Transcription { text, .. } if text == "hello"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn socket_timeout_cancels_the_right_job_without_retry_and_releases_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("message.wav");
        std::fs::write(&file, crate::audio_in::wav_bytes(&[0.1; 320]).unwrap()).unwrap();
        let addr = dir.path().join("ctl.sock");
        let addr = addr.to_str().unwrap();
        let (tx, rx) = channel();
        let mut d = Daemon::new(Archive::open(dir.path()).unwrap(), tx, Default::default(), AsrParams::default());
        d.child.model = file.clone();
        nurvoice_ipc::Server::bind(addr).unwrap().spawn(Arc::new(d)).unwrap();
        let req = Request::TranscribeFile { path: file.to_str().unwrap().into(), language: None, model: None, keep: true };
        for threaded in [false, true] {
            let mut client = nurvoice_ipc::Client::connect_to(addr).unwrap();
            if threaded {
                client = client.with_read_thread();
            }
            assert!(matches!(client.call_timeout(&req, Duration::from_millis(300)), Err(nurvoice_ipc::ClientError::Io(_))));
            let Ev::NodeJob(work) = rx.recv_timeout(Duration::from_secs(3)).unwrap() else { panic!("expected a file job") };
            let Ev::NodeCancel(id) = rx.recv_timeout(Duration::from_secs(3)).unwrap() else { panic!("expected cancellation") };
            assert_eq!(work.id, id);
            assert!(work.reply.is_closed());
            assert!(client.list(10).unwrap().as_array().unwrap().is_empty());
        }
    }

    #[test]
    fn retranscribe_takes_model_and_engine_apart_from_the_parameters() {
        let (d, rx) = daemon("rerun");
        d.handle(Request::Retranscribe { id: 3, params: serde_json::json!({"beam_size": 2}) }).unwrap();
        match rx.recv().unwrap() {
            Ev::Retranscribe(3, p, None) => assert_eq!(p.beam_size, 2),
            e => panic!("{e:?}"),
        }
        // a model that is no catalog id and no path is refused before anything is queued
        let e = d.handle(Request::Retranscribe { id: 3, params: serde_json::json!({"model": "gibtsnicht"}) }).unwrap_err();
        assert!(e.message.contains("neither in the catalog"), "{e:?}");
        let e = d.handle(Request::Retranscribe { id: 3, params: serde_json::json!({"engine": "parakeet"}) }).unwrap_err();
        assert!(e.message.contains("only together with model"), "{e:?}");
        let e = d.handle(Request::Retranscribe { id: 3, params: serde_json::json!({"model": 5}) }).unwrap_err();
        assert!(e.message.contains("must be a string"), "{e:?}");
        // a model file outside the model folder is refused: a request must
        // not make whisper.cpp or ONNX Runtime parse a file from anywhere
        let own = std::env::temp_dir().join(format!("nv-rerun-{}", std::process::id())).join("ggml-x.bin");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, b"x").unwrap();
        let e = d.handle(Request::Retranscribe { id: 4, params: serde_json::json!({"model": own, "beam_size": 1}) }).unwrap_err();
        assert!(e.message.contains("not in the model folder"), "{e:?}");
        let e = d.handle(Request::Retranscribe { id: 4, params: serde_json::json!({"vad_model": own}) }).unwrap_err();
        assert!(e.message.contains("not in the model folder"), "{e:?}");
        std::fs::remove_dir_all(own.parent().unwrap()).unwrap();
        // the model of the config is taken as it is, wherever it lies
        let configured = d.child.model.to_string_lossy().into_owned();
        d.handle(Request::Retranscribe { id: 4, params: serde_json::json!({"model": configured, "beam_size": 1}) }).unwrap();
        match rx.recv().unwrap() {
            Ev::Retranscribe(4, p, Some(c)) => assert_eq!((p.beam_size, &c), (1, &d.child)),
            e => panic!("{e:?}"),
        }
        for bad in [serde_json::json!({"beam_size": 0}), serde_json::json!({"beam_size": 4000}), serde_json::json!({"threads": 100000})] {
            let e = d.handle(Request::Retranscribe { id: 4, params: bad.clone() }).unwrap_err();
            assert!(e.message.contains("must be"), "{bad}: {e:?}");
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_second_capture_keeps_its_sender_when_the_first_ends() {
        let _g = CAPTURE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (d, _rx) = daemon("capture");
        let d1 = d.clone();
        let first = thread::spawn(move || d1.capture_hotkey(30));
        wait_for_capture(true);
        let d2 = d.clone();
        let second = thread::spawn(move || d2.capture_hotkey(30));
        // the second replaces the first's sender, which ends the first at once
        assert_eq!(first.join().unwrap(), "");
        let sender = nurvoice_base::chord::CAPTURE.lock().unwrap().clone().expect("the second still waits");
        sender.send("hold ctrl+alt+y".into()).unwrap();
        assert_eq!(second.join().unwrap(), "hold ctrl+alt+y");
        wait_for_capture(false);
    }

    #[test]
    fn a_captured_tap_waits_for_a_second_press() {
        let _g = CAPTURE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (d, _rx) = daemon("capture-double");
        let d1 = d.clone();
        let waits = thread::spawn(move || d1.capture_hotkey(30));
        wait_for_capture(true);
        let sender = nurvoice_base::chord::CAPTURE.lock().unwrap().clone().unwrap();
        sender.send("tap ctrl+y".into()).unwrap();
        thread::sleep(Duration::from_millis(100));
        sender.send("double ctrl+y".into()).unwrap();
        assert_eq!(waits.join().unwrap(), "double ctrl+y");
        wait_for_capture(false);
        // no second press: the tap stands
        let d1 = d.clone();
        let waits = thread::spawn(move || d1.capture_hotkey(30));
        wait_for_capture(true);
        let sender = nurvoice_base::chord::CAPTURE.lock().unwrap().clone().unwrap();
        sender.send("tap ctrl+y".into()).unwrap();
        assert_eq!(waits.join().unwrap(), "tap ctrl+y");
        wait_for_capture(false);
    }

    #[test]
    fn a_capture_that_times_out_clears_its_slot() {
        let _g = CAPTURE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (d, _rx) = daemon("capture-timeout");
        assert_eq!(d.capture_hotkey(1), "");
        assert!(nurvoice_base::chord::CAPTURE.lock().unwrap().is_none());
    }

    #[test]
    fn mic_test_stop_behind_a_long_job_keeps_the_figures() {
        let (mut d, rx) = daemon("mictest");
        Arc::get_mut(&mut d).unwrap().mic_test_wait = Duration::from_millis(200);
        // a control loop whose worker is busy: the transcript never comes
        let control = thread::spawn(move || {
            let mut keep = vec![];
            for ev in rx {
                if let Ev::MicTestStop { reply } = ev {
                    let (text_tx, text_rx) = channel();
                    keep.push(text_tx);
                    let _ = reply.send(Ok((stats(), text_rx)));
                }
            }
        });
        let r = match d.handle(Request::MicTestStop).unwrap() {
            Response::MicTest(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(r.stats, stats(), "level figures and WAV path survive");
        assert_eq!(r.text, None);
        assert!(r.error.as_deref().is_some_and(|e| e.contains("busy")), "{r:?}");
        drop(d);
        control.join().unwrap();
    }
}
