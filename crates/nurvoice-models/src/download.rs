use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha1::Sha1;
use sha2::{Digest, Sha256};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Proxy};

use nurvoice_base::i18n::{tr, trf};

use crate::catalog::{FileSpec, Model};
use crate::local::{have_per_file, part_path};

/// Room left over after a download, so the disk is never filled to the byte.
const RESERVE: u64 = 64 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;

/// Reported after every chunk; the caller throttles what it shows.
#[derive(Clone, Debug)]
pub struct Progress<'a> {
    pub file: &'a str,
    pub file_index: usize,
    pub file_count: usize,
    pub file_done: u64,
    pub file_total: u64,
    pub done: u64,
    pub total: u64,
}

#[derive(Debug)]
pub enum Error {
    /// The cancel flag was set; finished files stay, the current one stays as
    /// `.part` and the next download resumes it.
    Cancelled,
    NoSpace { needed: u64, available: u64 },
    /// Downloaded completely but the checksum differs; the piece is deleted.
    Checksum { file: String },
    Size { file: String, got: u64, want: u64 },
    Http { file: String, status: u16 },
    Network { file: String, message: String },
    /// Deleting the model the daemon is configured to use.
    Active,
    /// Another download of the same model runs (a second UI window).
    Busy,
    /// The catalog entry is unsafe to use as a path or URL.
    Invalid(String),
    Io(std::io::Error),
}

/// Bytes as the settings write them: "0.9 MB", "1.6 GB" ("0,9 MB" in German).
fn human(b: u64) -> String {
    let (v, unit) = if b >= 1 << 30 { (b as f64 / (1u64 << 30) as f64, "GB") } else { (b as f64 / (1u64 << 20) as f64, "MB") };
    nurvoice_base::i18n::decimal(format!("{:.1} {unit}", v))
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cancelled => f.write_str(tr("cancelled")),
            Error::NoSpace { needed, available } => {
                let t = trf("not enough space in the model folder: needs {needed}, {free} free",
                    &[("needed", &human(*needed)), ("free", &human(*available))],
                );
                f.write_str(&t)
            }
            Error::Checksum { file } => f.write_str(&trf("{file}: checksum does not match, the file was discarded", &[("file", file)])),
            Error::Size { file, got, want } => f.write_str(&trf("{file}: {got} instead of {want} bytes", &[("file", file), ("got", got), ("want", want)])),
            Error::Http { file, status } => f.write_str(&trf("{file}: the server answers {status}", &[("file", file), ("status", status)])),
            Error::Network { file, message } => write!(f, "{file}: {message}"),
            Error::Active => f.write_str(tr("this is the active model, it stays")),
            Error::Busy => f.write_str(tr("this model is already downloading")),
            Error::Invalid(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl Error {
    /// Worth another attempt: the connection broke or the server hiccuped.
    fn retryable(&self) -> bool {
        match self {
            Error::Network { .. } => true,
            Error::Http { status, .. } => *status >= 500 || *status == 429,
            _ => false,
        }
    }
}

enum Hasher {
    Sha256(Sha256),
    GitSha1(Sha1),
    Unchecked,
}

impl Hasher {
    fn new(f: &FileSpec) -> Self {
        if f.sha256.is_some() {
            Hasher::Sha256(Sha256::new())
        } else if f.git_sha1.is_some() {
            let mut h = Sha1::new();
            h.update(format!("blob {}\0", f.size).as_bytes());
            Hasher::GitSha1(h)
        } else {
            Hasher::Unchecked
        }
    }
    fn update(&mut self, b: &[u8]) {
        match self {
            Hasher::Sha256(h) => h.update(b),
            Hasher::GitSha1(h) => h.update(b),
            Hasher::Unchecked => {}
        }
    }
    fn matches(self, f: &FileSpec) -> bool {
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        match self {
            Hasher::Sha256(h) => f.sha256.as_deref().is_some_and(|w| w.eq_ignore_ascii_case(&hex(&h.finalize()))),
            Hasher::GitSha1(h) => f.git_sha1.as_deref().is_some_and(|w| w.eq_ignore_ascii_case(&hex(&h.finalize()))),
            Hasher::Unchecked => true,
        }
    }
}

/// Bytes still to fetch for this model.
pub fn needed_bytes(model: &Model, models_dir: &Path) -> u64 {
    model.files.iter().zip(have_per_file(model, models_dir)).map(|(f, (have, _))| f.size - have).sum()
}

pub struct Downloader {
    /// Built on the first download: finding the system proxy can take
    /// seconds (WPAD), which must not happen on the UI thread.
    agent: OnceLock<Agent>,
    base: String,
    retries: u32,
    retry_delay: Duration,
}

impl Default for Downloader {
    fn default() -> Self {
        Self::new()
    }
}

impl Downloader {
    /// Hugging Face, or the mirror in `HF_ENDPOINT` like the official tools.
    pub fn new() -> Self {
        let base = std::env::var("HF_ENDPOINT").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "https://huggingface.co".into());
        Self::with_base_url(&base)
    }

    pub fn with_base_url(base: &str) -> Self {
        Self { agent: OnceLock::new(), base: base.trim_end_matches('/').to_string(), retries: 4, retry_delay: Duration::from_secs(2) }
    }

    fn agent(&self) -> &Agent {
        self.agent.get_or_init(|| {
            // the platform store, so a company proxy with its own CA works
            let tls = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
            Agent::config_builder()
                .tls_config(tls)
                .proxy(proxy_for(&self.base))
                .timeout_connect(Some(Duration::from_secs(20)))
                // a stalled connection fails and is resumed instead of hanging
                .timeout_per_read(Some(Duration::from_secs(60)))
                .user_agent(concat!("nurvoice-models/", env!("CARGO_PKG_VERSION")))
                .build()
                .new_agent()
        })
    }

    /// Attempts per file after a broken connection, and the pause before the
    /// first retry (doubled each time).
    pub fn retries(mut self, n: u32, delay: Duration) -> Self {
        self.retries = n;
        self.retry_delay = delay;
        self
    }

    /// Fetches every missing file of `model` into `models_dir`, resuming
    /// `.part` pieces, verifying each file and renaming it into place only
    /// when it matches. Returns what the `model` setting should point at.
    pub fn download(&self, model: &Model, models_dir: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(&Progress)) -> Result<PathBuf, Error> {
        // models built in code skip Catalog::parse; their names become paths
        model.validate().map_err(Error::Invalid)?;
        let target = model.path_in(models_dir);
        let dir = if model.is_single_file() { models_dir.to_path_buf() } else { target.clone() };
        std::fs::create_dir_all(&dir)?;
        let _lock = lock_model(models_dir, &model.id)?;

        let have = have_per_file(model, models_dir);
        let needed: u64 = model.files.iter().zip(&have).map(|(f, (h, _))| f.size - h).sum();
        let available = fs4::available_space(&dir)?;
        if needed > 0 && needed + RESERVE > available {
            return Err(Error::NoSpace { needed, available });
        }

        let total = model.disk_bytes();
        let mut before: u64 = 0;
        for (i, (f, (h, finished))) in model.files.iter().zip(have).enumerate() {
            let mut report = |file_done: u64| {
                progress(&Progress { file: &f.name, file_index: i, file_count: model.files.len(), file_done, file_total: f.size, done: before + file_done, total })
            };
            if finished {
                report(h);
            } else {
                let path = model.file_path(models_dir, f);
                let url = model.file_url(&self.base, f);
                let mut attempt = 0;
                loop {
                    let had = part_len(&path);
                    match self.fetch(f, &url, &path, cancel, &mut report) {
                        Ok(()) => break,
                        Err(e) if e.retryable() && attempt < self.retries => {
                            let pause = self.retry_delay * 2u32.pow(attempt);
                            // a connection that broke after bringing bytes is
                            // no failing server: it does not use up an attempt
                            attempt = if part_len(&path) > had { 0 } else { attempt + 1 };
                            let until = std::time::Instant::now() + pause;
                            while std::time::Instant::now() < until {
                                if cancel.load(Ordering::SeqCst) {
                                    return Err(Error::Cancelled);
                                }
                                std::thread::sleep(Duration::from_millis(50).min(pause));
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            before += f.size;
        }
        Ok(target)
    }

    /// One attempt at one file.
    fn fetch(&self, f: &FileSpec, url: &str, path: &Path, cancel: &AtomicBool, report: &mut dyn FnMut(u64)) -> Result<(), Error> {
        let part = part_path(path);
        let mut have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if have > f.size {
            std::fs::remove_file(&part)?;
            have = 0;
        }
        let mut hasher = Hasher::new(f);
        let net = |message: String| Error::Network { file: f.name.clone(), message };

        if have < f.size {
            let mut req = self.agent().get(url);
            if have > 0 {
                req = req.header("Range", format!("bytes={have}-"));
            }
            let resp = match req.call() {
                Ok(r) => r,
                Err(ureq::Error::StatusCode(416)) => {
                    // the piece no longer fits the file; start over
                    std::fs::remove_file(&part)?;
                    return Err(net(tr("the server refuses to resume").into()));
                }
                Err(ureq::Error::StatusCode(status)) => return Err(Error::Http { file: f.name.clone(), status }),
                Err(e) => return Err(net(e.to_string())),
            };
            let resumed = have > 0 && resp.status().as_u16() == 206;
            if resumed {
                let range = resp.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(content_range);
                if !matches!(range, Some((start, total)) if start == have && total.is_none_or(|t| t == f.size)) {
                    // the server continues somewhere else; appending would corrupt the piece
                    std::fs::remove_file(&part)?;
                    return Err(net(tr("the server resumes at the wrong place").into()));
                }
            }
            let mut out = if resumed {
                // the checksum covers the whole file, so read in what is there
                let mut r = File::open(&part)?;
                let mut buf = vec![0u8; CHUNK];
                loop {
                    let n = r.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                OpenOptions::new().append(true).open(&part)?
            } else {
                // a plain 200 means the server ignored the range: full file
                have = 0;
                File::create(&part)?
            };
            report(have);

            let mut body = resp.into_body().into_reader();
            let mut buf = vec![0u8; CHUNK];
            loop {
                if cancel.load(Ordering::SeqCst) {
                    out.sync_data()?;
                    return Err(Error::Cancelled);
                }
                let n = match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => {
                        out.sync_data()?;
                        return Err(net(e.to_string()));
                    }
                };
                if have + n as u64 > f.size {
                    drop(out);
                    std::fs::remove_file(&part)?;
                    return Err(Error::Size { file: f.name.clone(), got: have + n as u64, want: f.size });
                }
                out.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
                have += n as u64;
                report(have);
            }
            out.sync_data()?;
            if have < f.size {
                return Err(net(trf("connection lost after {have} of {total} bytes", &[("have", &have), ("total", &f.size)])));
            }
        } else {
            // complete piece from an earlier run that never got verified
            let mut r = File::open(&part)?;
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            report(have);
        }

        if !hasher.matches(f) {
            std::fs::remove_file(&part)?;
            return Err(Error::Checksum { file: f.name.clone() });
        }
        std::fs::rename(&part, path)?;
        if let Some(d) = path.parent() {
            // make the rename durable before anyone relies on the file
            let _ = File::open(d).and_then(|d| d.sync_all());
        }
        Ok(())
    }
}

/// Holds `<models_dir>/.locks/<id>.lock` while a model downloads, so two
/// windows never append to the same `.part`. The OS drops the lock when the
/// process dies; the small file stays.
fn lock_model(models_dir: &Path, id: &str) -> Result<File, Error> {
    let dir = models_dir.join(".locks");
    std::fs::create_dir_all(&dir)?;
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(format!("{id}.lock")))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Busy),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// `bytes <start>-<end>/<total>` → (start, total); total is None for `*`.
/// Bytes in the `.part` piece of `path` (0 without one).
fn part_len(path: &Path) -> u64 {
    std::fs::metadata(part_path(path)).map(|m| m.len()).unwrap_or(0)
}

fn content_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (range, total) = v.trim().strip_prefix("bytes ")?.split_once('/')?;
    let start = range.split_once('-')?.0.trim().parse().ok()?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    Some((start, total))
}

/// `HTTPS_PROXY`/`ALL_PROXY` (with `NO_PROXY`) if set, otherwise the
/// system's proxy for `base` (WinHTTP with PAC and WPAD on Windows).
pub(crate) fn proxy_for(base: &str) -> Option<Proxy> {
    if let Some(p) = Proxy::try_from_env() {
        return Some(p);
    }
    let sys = nurvoice_platform::proxy::system_proxy(base)?;
    match Proxy::new(&sys) {
        Ok(p) => Some(p),
        Err(e) => {
            // without user and password, which a proxy address can carry
            let host = sys.rsplit_once('@').map_or(sys.as_str(), |(_, h)| h);
            eprintln!("nurvoice-models: system proxy {host:?} ignored: {e}");
            None
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// Removes a model's files and pieces (and its directory when that is then
/// empty). Refuses the model `active` points at.
pub fn delete(model: &Model, models_dir: &Path, active: Option<&Path>) -> Result<(), Error> {
    let target = model.path_in(models_dir);
    if active.is_some_and(|a| same_path(a, &target)) {
        return Err(Error::Active);
    }
    for f in &model.files {
        let p = model.file_path(models_dir, f);
        for q in [part_path(&p), p] {
            match std::fs::remove_file(&q) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
    }
    if !model.is_single_file() {
        // only when nothing else lies in there
        let _ = std::fs::remove_dir(&target);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_header() {
        assert_eq!(content_range("bytes 100-199/200"), Some((100, Some(200))));
        assert_eq!(content_range("bytes 5-9/*"), Some((5, None)));
        for bad in ["", "bytes */200", "items 1-2/3", "bytes x-2/3", "bytes 1-2"] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_second_download_of_the_same_model_is_busy() {
        let d = std::env::temp_dir().join(format!("nvm-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let held = lock_model(&d, "m").unwrap();
        assert!(matches!(lock_model(&d, "m"), Err(Error::Busy)));
        assert!(lock_model(&d, "other").is_ok());
        drop(held);
        assert!(lock_model(&d, "m").is_ok());
        std::fs::remove_dir_all(d).unwrap();
    }
}
