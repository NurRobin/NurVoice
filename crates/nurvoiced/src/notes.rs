//! AI notes worker: title and summary of a transcribed memo or gespräch from
//! the provider in `[ai]`. One thread ("ai") that blocks on its channel, so
//! an idle daemon does not wake; the control loop decides when a job runs
//! (local models only through the GPU queue, service.rs).

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::Result;
use nurvoice_ai::{Engine, Error};
use nurvoice_base::ai::{AiConfig, AiStatus, PromptContext};
use nurvoice_base::i18n::tr;

use crate::archive::Archive;

/// The running worker; dropping it ends the thread.
#[derive(Clone)]
pub struct NotesHandle {
    jobs: Sender<i64>,
    /// Jobs wait for the GPU queue (a model on this machine).
    pub gpu_queue: bool,
    cancel: Arc<Cancel>,
}

/// Recordings whose notes were cancelled, and the job running now.
#[derive(Default)]
struct Cancel {
    ids: Mutex<HashSet<i64>>,
    running: Mutex<Option<(i64, Arc<AtomicBool>)>>,
}

impl Cancel {
    /// Whether `id` was cancelled; forgets it.
    fn take(&self, id: i64) -> bool {
        self.ids.lock().unwrap_or_else(|p| p.into_inner()).remove(&id)
    }
}

impl NotesHandle {
    /// Queues AI notes for the newest transcript of `id`.
    pub fn send(&self, id: i64) {
        self.uncancel(id);
        let _ = self.jobs.send(id);
    }

    /// A job for `id` that waits is skipped, a running one is stopped
    /// (`Engine::with_cancel`); either way nothing it made is stored.
    pub fn cancel(&self, id: i64) {
        self.cancel.ids.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
        if let Some((r, flag)) = self.cancel.running.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
            && *r == id
        {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// A new job for `id` runs even after an earlier one was cancelled.
    pub fn uncancel(&self, id: i64) {
        self.cancel.take(id);
    }
}

/// Starts the worker when AI notes are on and complete. None otherwise, and
/// then nothing in the daemon contacts a provider or starts a program: this
/// is the only place that builds an `Engine` without the user asking (the
/// connection test in ipc.rs is the other, on request).
pub fn start(
    cfg: &AiConfig,
    prompt: PromptContext,
    archive_root: &Path,
    done: impl Fn(i64, Result<(), String>) + Send + 'static,
) -> Result<Option<NotesHandle>> {
    start_with(cfg, prompt, || Archive::open(archive_root), done)
}

/// `start` with the archive opened by `archive`, only when the worker runs
/// (the daemon's reports its changes).
pub fn start_with(
    cfg: &AiConfig,
    prompt: PromptContext,
    archive: impl FnOnce() -> Result<Archive>,
    done: impl Fn(i64, Result<(), String>) + Send + 'static,
) -> Result<Option<NotesHandle>> {
    if !cfg.enabled {
        return Ok(None);
    }
    if let Err(e) = cfg.check() {
        log::warn!("AI notes are switched on but incomplete ({e}); they stay off");
        return Ok(None);
    }
    let cancel = Arc::new(Cancel::default());
    let worker = Worker { cfg: cfg.clone(), prompt, archive: archive()?, key: None, cancel: cancel.clone() };
    let (tx, rx) = channel();
    thread::Builder::new().name("ai".into()).spawn(move || worker.run(rx, done))?;
    log::info!(
        "AI notes on: {:?} {}{}",
        cfg.provider.expect("checked"),
        if cfg.url.is_empty() { &cfg.command } else { &cfg.url },
        if cfg.uses_gpu_queue() { " (through the GPU queue)" } else { "" }
    );
    Ok(Some(NotesHandle { jobs: tx, gpu_queue: cfg.uses_gpu_queue(), cancel }))
}

struct Worker {
    cfg: AiConfig,
    prompt: PromptContext,
    archive: Archive,
    /// Read from the keyring on the first job that needs it, then kept.
    key: Option<String>,
    cancel: Arc<Cancel>,
}

impl Worker {
    fn run(mut self, jobs: Receiver<i64>, done: impl Fn(i64, Result<(), String>)) {
        for id in jobs {
            if self.cancel.take(id) {
                log::info!("AI notes for {id}: cancelled before they started");
                done(id, Err("cancelled".into()));
                continue;
            }
            let flag = Arc::new(AtomicBool::new(false));
            *self.cancel.running.lock().unwrap_or_else(|p| p.into_inner()) = Some((id, flag.clone()));
            let r = self.process(id, flag);
            self.cancel.running.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Err(e) = &r {
                log::warn!("AI notes for {id}: {e}");
            }
            done(id, r);
        }
    }

    fn key(&mut self) -> Result<Option<String>, Error> {
        if let Some(k) = &self.key {
            return Ok(Some(k.clone()));
        }
        let k = nurvoice_ai::key_for(&self.cfg)?;
        self.key.clone_from(&k);
        Ok(k)
    }

    /// Whoever cancelled has already marked the recording; nothing is
    /// written then.
    fn process(&mut self, id: i64, cancel: Arc<AtomicBool>) -> Result<(), String> {
        let latest = self.archive.latest_transcript(id).map_err(|e| format!("{e:#}"))?;
        let Some((tid, text)) = latest else {
            let _ = self.archive.set_ai_failed(id, None, tr("there is no transcript yet."));
            return Err("no transcript".into());
        };
        if text.trim().is_empty() {
            let _ = self.archive.set_ai_failed(id, Some(tid), tr("the transcript is empty."));
            return Err("empty transcript".into());
        }
        self.archive.set_ai_status(id, AiStatus::Running).map_err(|e| format!("{e:#}"))?;
        let t0 = std::time::Instant::now();
        let result = self.key().and_then(|key| Engine::new(self.cfg.clone(), key))
            .map(|e| e.with_context(self.prompt.clone()).with_cancel(cancel))
            .and_then(|e| e.notes(&text));
        if self.cancel.take(id) || matches!(result, Err(Error::Cancelled)) {
            log::info!("AI notes for {id}: cancelled after {:.1?}", t0.elapsed());
            return Err("cancelled".into());
        }
        match result {
            Ok((title, summary)) => {
                self.archive.set_ai_notes(id, tid, &title, summary.as_ref()).map_err(|e| format!("{e:#}"))?;
                log::info!(
                    "AI notes for {id} in {:.1?}: \"{title}\"{}",
                    t0.elapsed(),
                    if summary.is_some() { " with summary" } else { "" }
                );
                Ok(())
            }
            Err(e) => {
                // the key may have been replaced in the keyring meanwhile
                if matches!(e, Error::Http { status: 401 | 403, .. } | Error::Key(_)) {
                    self.key = None;
                }
                let msg = e.to_string();
                self.archive.set_ai_failed(id, Some(tid), &msg).map_err(|e| format!("{e:#}"))?;
                Err(msg)
            }
        }
    }
}
