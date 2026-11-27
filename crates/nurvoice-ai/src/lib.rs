//! Titles and summaries from the provider in `AiConfig`: an OpenAI- or
//! Anthropic-compatible HTTP server or a local program. Every call blocks;
//! the daemon runs them on its own worker thread.
//!
//! The only addresses ever contacted are built from `AiConfig::url`, and
//! redirects are not followed, so the daemon reaches the configured provider
//! and nothing else.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nurvoice_base::ai::{
    AiConfig, AiTestResult, PromptContext, ProviderKind, SUMMARY_FORMAT, Summary, TITLE_FORMAT, parse_summary, parse_title,
    render_prompt,
};
use nurvoice_base::i18n::{tr, trf};

mod http;
mod program;
pub mod secret;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The settings are incomplete or contradict each other.
    Config(String),
    /// The server answered with an error status.
    Http { status: u16, message: String },
    /// No answer: connection refused, DNS, TLS.
    Network(String),
    Timeout,
    /// An answer that is not the JSON the schema asks for.
    BadAnswer(String),
    /// The program could not run or failed.
    Program(String),
    /// No key in the keyring, or the keyring is not reachable.
    Key(String),
    /// Stopped through [`Engine::with_cancel`].
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Config(m) => f.write_str(&trf("setting: {error}", &[("error", m)])),
            Error::Http { status: 401 | 403, message } => {
                f.write_str(&trf("the provider refuses the key ({message})", &[("message", message)]))
            }
            Error::Http { status, message } => {
                f.write_str(&trf("the provider answers with {status}: {message}", &[("status", status), ("message", message)]))
            }
            Error::Network(m) => f.write_str(&trf("no connection to the provider: {error}", &[("error", m)])),
            Error::Timeout => f.write_str(tr("the provider did not answer in time")),
            Error::BadAnswer(m) => f.write_str(&trf("unusable answer: {error}", &[("error", m)])),
            Error::Program(m) => f.write_str(&trf("program: {error}", &[("error", m)])),
            Error::Key(m) => f.write_str(&trf("api key: {error}", &[("error", m)])),
            Error::Cancelled => f.write_str(tr("cancelled")),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Text the connection test sends instead of a real transcript.
pub const TEST_TRANSCRIPT: &str = "A short test note: the new release goes out on Friday. \
Before that I check the feature flag for the login and write to the team about the date.";

/// A configured provider; cheap to build, one per job is fine.
pub struct Engine {
    cfg: AiConfig,
    kind: ProviderKind,
    http: Option<http::Client>,
    ctx: PromptContext,
    /// The folder a program provider runs in.
    work_dir: PathBuf,
    /// Set from another thread to stop: a program is killed at once, an
    /// HTTP request runs out and its answer is dropped.
    cancel: Option<Arc<AtomicBool>>,
}

impl Engine {
    /// `key` is the API key itself, already read from the keyring (or typed
    /// in for a connection test). Works whether or not `cfg.enabled` is set;
    /// whether to call at all is the caller's decision.
    pub fn new(cfg: AiConfig, key: Option<String>) -> Result<Self> {
        let kind = cfg.check().map_err(Error::Config)?;
        let http = match kind {
            ProviderKind::OpenAi | ProviderKind::Anthropic => Some(http::Client::new(&cfg, kind, key)?),
            ProviderKind::Program => None,
        };
        Ok(Self { cfg, kind, http, ctx: PromptContext::default(), work_dir: program::default_work_dir(), cancel: None })
    }

    /// What the prompts' `{language}` and `{glossary}` stand for.
    pub fn with_context(mut self, ctx: PromptContext) -> Self {
        self.ctx = ctx;
        self
    }

    /// The folder a program provider runs in, instead of `ai-cwd` in the
    /// data folder. It is emptied before every run and must be the user's
    /// own: the program may take settings and instructions from it.
    pub fn with_work_dir(mut self, dir: PathBuf) -> Self {
        self.work_dir = dir;
        self
    }

    /// Stops the calls of this engine once `flag` is set (see `Error::Cancelled`).
    pub fn with_cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed))
    }

    pub fn config(&self) -> &AiConfig {
        &self.cfg
    }

    /// The model's raw answer to `prompt` (instructions) about `transcript`.
    fn ask(&self, model: &str, prompt: &str, format: &str, transcript: &str) -> Result<String> {
        if self.cancelled() {
            return Err(Error::Cancelled);
        }
        let instructions = format!("{}\n\n{}", render_prompt(prompt.trim(), &self.ctx), format);
        let answer = match self.kind {
            ProviderKind::Program => program::run(&self.cfg, model, &instructions, transcript, &self.work_dir, self.cancel.as_deref()),
            _ => self.http.as_ref().expect("HTTP provider has a client").complete(model, &instructions, transcript),
        };
        if self.cancelled() {
            return Err(Error::Cancelled);
        }
        answer
    }

    pub fn title(&self, transcript: &str) -> Result<String> {
        let answer = self.ask(&self.cfg.title_model, &self.cfg.title_prompt, TITLE_FORMAT, transcript)?;
        parse_title(&answer).map_err(Error::BadAnswer)
    }

    pub fn summary(&self, transcript: &str) -> Result<Summary> {
        let answer = self.ask(self.cfg.summary_model(), &self.cfg.summary_prompt, SUMMARY_FORMAT, transcript)?;
        parse_summary(&answer).map_err(Error::BadAnswer)
    }

    /// Title always, summary when the transcript is long enough.
    pub fn notes(&self, transcript: &str) -> Result<(String, Option<Summary>)> {
        let title = self.title(transcript)?;
        let summary = if self.cfg.wants_summary(transcript) { Some(self.summary(transcript)?) } else { None };
        Ok((title, summary))
    }

    /// Model IDs the provider offers. Programs have no list.
    pub fn models(&self) -> Result<Vec<String>> {
        match &self.http {
            Some(c) => c.models(),
            None => Err(Error::Config(tr("a program provider has no model list; the model is in the arguments").into())),
        }
    }

    /// Makes a title for `TEST_TRANSCRIPT`: checks URL, key, model and the
    /// answer format in one go.
    pub fn test(&self) -> Result<AiTestResult> {
        let t0 = Instant::now();
        let title = self.title(TEST_TRANSCRIPT)?;
        Ok(AiTestResult { title, elapsed_ms: t0.elapsed().as_millis() as u64 })
    }
}

/// The key for `cfg`: from the keyring when `api_key_ref` names an entry.
pub fn key_for(cfg: &AiConfig) -> Result<Option<String>> {
    match cfg.api_key_ref.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
        Some(name) => secret::get(name).map(Some),
        None => Ok(None),
    }
}

/// The longest a request to the provider may take, whatever `timeout_secs`
/// says; callers waiting for the daemon's answer wait this long at most.
pub const MAX_TIMEOUT_SECS: u64 = 1800;

fn timeout(cfg: &AiConfig) -> Duration {
    Duration::from_secs(cfg.timeout_secs.clamp(1, MAX_TIMEOUT_SECS))
}

/// At most `max` characters of a provider's error text, on one line.
fn snippet(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= max { s } else { format!("{}…", s.chars().take(max).collect::<String>()) }
}
