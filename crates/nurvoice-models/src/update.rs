//! Self-update: the published versions of NurVoice per channel, and a
//! download that is kept only when it is signed.
//!
//! A release carries `SHA256SUMS` (sha256sum format) and
//! `SHA256SUMS.minisig`, a minisign signature by the NurVoice release key
//! ([`PUBLIC_KEY`]) whose trusted comment names the version
//! (`version=0.2.0`). A file is installed only when the signature holds
//! for this key, the comment names the version that was asked for (no older
//! signed release passed off as a newer one) and the file's SHA-256 is the
//! one listed. Anything else, a missing signature included, is refused.
//!
//! Channels: `stable` has releases without a pre-release part, `beta` adds
//! pre-releases (`v0.2.0-rc.1`), `dev` adds the rolling pre-release with the
//! tag `dev`, whose version (`0.2.0-dev.17+3fa2c1d`) stands in its title.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::Duration;

use minisign_verify::{PublicKey, Signature};
use sha2::{Digest, Sha256};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

use crate::release::{ReleaseError, Version, plain};

/// The NurVoice release key (minisign, Ed25519): stable and beta releases.
/// Its secret half never enters the repository or the dev CI.
pub const PUBLIC_KEY: &str = "RWTkuSPKXSlaPw37KJ+/4nPYzOm3Sutv0AkxWaa+CvGiv4C6ZtebiT+j";
/// The dev key: only the rolling pre-release `dev` with a `-dev.N`
/// version, never anything stable or beta (see [`Keys::for_release`]).
pub const DEV_PUBLIC_KEY: &str = "RWRrb/b3t3G3nCF1xk8pbzRTENwNbw+BVAh+5X14GdoI5rW4ewSSfN0N";

/// The keys a release may be signed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    pub release: String,
    pub dev: String,
}

impl Keys {
    pub fn builtin() -> Self {
        Keys { release: PUBLIC_KEY.into(), dev: DEV_PUBLIC_KEY.into() }
    }

    /// The one key `r` has to carry: the dev key for the release `dev` whose
    /// version is a dev build, the release key for every other release. A
    /// release `dev` with a stable or beta version is refused, so the dev
    /// key can never pass off a stable build.
    pub fn for_release(&self, r: &Published) -> Result<&str, UpdateError> {
        match (r.dev, Channel::of_version(&r.version) == Channel::Dev) {
            (true, true) => Ok(&self.dev),
            (true, false) => Err(UpdateError::NotDev(r.version.clone())),
            (false, _) => Ok(&self.release),
        }
    }
}
/// The checksum list every release carries, and its signature.
pub const SUMS: &str = "SHA256SUMS";
pub const SUMS_SIG: &str = "SHA256SUMS.minisig";
/// The tag of the rolling dev pre-release.
pub const DEV_TAG: &str = "dev";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Channel {
    #[default]
    Stable,
    Beta,
    Dev,
}

impl Channel {
    pub const ALL: [Channel; 3] = [Channel::Stable, Channel::Beta, Channel::Dev];

    /// The config value: `stable`, `beta`, `dev`.
    pub fn key(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Beta => "beta",
            Channel::Dev => "dev",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == s.trim())
    }

    /// The channel a build belongs to by its own version: a dev build follows
    /// dev, a pre-release beta, everything else stable.
    pub fn of_version(v: &str) -> Self {
        let p = plain(v);
        match p.split_once('-') {
            Some((_, pre)) if pre.starts_with("dev") => Channel::Dev,
            Some(_) => Channel::Beta,
            None => Channel::Stable,
        }
    }

    /// Whether a published version is offered in this channel.
    pub fn admits(self, r: &Published) -> bool {
        match self {
            Channel::Stable => !r.dev && !r.version.contains('-'),
            Channel::Beta => !r.dev,
            Channel::Dev => true,
        }
    }
}

/// One file of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    /// the public download address
    pub download_url: String,
}

/// One published version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub tag: String,
    /// as the build calls itself, build metadata included (`0.2.0-dev.17+3fa2c1d`)
    pub version: String,
    /// the release's web page
    pub page: String,
    /// the rolling dev pre-release
    pub dev: bool,
    pub assets: Vec<Asset>,
}

impl Published {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// What this installation updates itself with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `NurVoice-<version>-Setup.exe` (not the CUDA variant)
    WindowsSetup,
    /// `NurVoice-<version>-x86_64.AppImage`
    AppImage,
}

impl Kind {
    /// The file of `r` for this kind, if the release has one.
    pub fn pick(self, r: &Published) -> Option<&Asset> {
        r.assets.iter().find(|a| {
            let n = a.name.as_str();
            n.starts_with("NurVoice-")
                && match self {
                    Kind::WindowsSetup => n.ends_with("-Setup.exe") && !n.contains("-cuda"),
                    Kind::AppImage => n.ends_with(&format!("-{}.AppImage", std::env::consts::ARCH)),
                }
        })
    }
}

/// `true` when `a` is a higher version than `b` (see [`crate::release::newer`]).
pub fn newer(a: &str, b: &str) -> bool {
    crate::release::newer(a, b)
}

#[derive(Debug)]
pub enum UpdateError {
    Release(ReleaseError),
    /// the release has no SHA256SUMS or no signature for it
    Unsigned,
    /// the signature does not hold for the built-in key
    BadSignature(String),
    /// signed, but for another version than the one asked for
    WrongVersion { signed: String, wanted: String },
    /// the file is not in the signed list
    NotListed(String),
    /// the release dev names a version that is no dev build
    NotDev(String),
    /// the download folder is not private to this user
    Unsafe(String),
    Checksum(String),
    Size { file: String, got: u64, want: u64 },
    Cancelled,
    Io(std::io::Error),
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use nurvoice_base::i18n::{tr, trf};
        match self {
            UpdateError::Release(e) => write!(f, "{e}"),
            UpdateError::Unsigned => f.write_str(tr("the release is not signed; nothing was installed")),
            UpdateError::BadSignature(e) => f.write_str(&trf("the signature does not match ({error}); nothing was installed", &[("error", e)])),
            UpdateError::WrongVersion { signed, wanted } => {
                f.write_str(&trf("the signature is for {signed}, not {wanted}; nothing was installed", &[("signed", signed), ("wanted", wanted)]))
            }
            UpdateError::NotListed(n) => f.write_str(&trf("{file} is not in the signed list; nothing was installed", &[("file", n)])),
            UpdateError::NotDev(v) => f.write_str(&trf("the dev release names {version}, which is no dev build; nothing was installed", &[("version", v)])),
            UpdateError::Unsafe(p) => f.write_str(&trf("the download folder {path} is not private; nothing was installed", &[("path", p)])),
            UpdateError::Checksum(n) => f.write_str(&trf("{file}: checksum does not match, the file was discarded", &[("file", n)])),
            UpdateError::Size { file, got, want } => f.write_str(&trf("{file}: {got} instead of {want} bytes", &[("file", file), ("got", got), ("want", want)])),
            UpdateError::Cancelled => f.write_str(tr("cancelled")),
            UpdateError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for UpdateError {}

impl From<std::io::Error> for UpdateError {
    fn from(e: std::io::Error) -> Self {
        UpdateError::Io(e)
    }
}

impl From<ReleaseError> for UpdateError {
    fn from(e: ReleaseError) -> Self {
        UpdateError::Release(e)
    }
}

// ---------------------------------------------------------------- listing

#[derive(serde::Deserialize)]
struct RawAsset {
    name: String,
    #[serde(default)]
    size: u64,
    browser_download_url: String,
}

#[derive(serde::Deserialize)]
struct RawRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

/// An address the app may fetch or open: https, or plain http on this
/// machine only (the tests' release server). The signature guards what an
/// update installs; TLS guards that nobody on the way sees the request,
/// holds an update back or answers without end.
fn web(u: &str) -> bool {
    u.starts_with("https://") || local_http(u)
}

fn local_http(u: &str) -> bool {
    let Some(rest) = u.strip_prefix("http://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let name = if host.starts_with('[') { host.split(']').next().unwrap_or("").trim_start_matches('[') } else { host.split(':').next().unwrap_or("") };
    matches!(name, "127.0.0.1" | "localhost" | "::1")
}

/// Most bytes one file of a release may have. The size the release list
/// names is not signed, so it cannot be the only bound for what is written
/// to disk before the checksum is known.
pub const MAX_ASSET_BYTES: u64 = 4 << 30;

/// The version of a release: its tag, or for the dev release the last word
/// of its title that is a version.
fn version_of(r: &RawRelease) -> Option<String> {
    if r.tag_name == DEV_TAG {
        let title = r.name.as_deref()?;
        return title.split_whitespace().rev().map(|w| w.trim_start_matches(['v', 'V'])).find(|w| Version::parse(w).is_some()).map(str::to_string);
    }
    let t = r.tag_name.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t);
    Version::parse(t).map(|_| t.to_string())
}

/// The releases in a GitHub `releases` list answer, newest version first.
/// Drafts, tags that are no version and assets with odd addresses are left out.
pub fn parse_list(text: &str) -> Result<Vec<Published>, ReleaseError> {
    // a `releases/latest` endpoint (an older update_url) answers with one release
    let raw: Vec<RawRelease> = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => vec![serde_json::from_str::<RawRelease>(text).map_err(|_| ReleaseError::Parse(e.to_string()))?],
    };
    let mut out: Vec<Published> = raw
        .into_iter()
        .filter(|r| !r.draft && web(&r.html_url))
        .filter_map(|r| {
            let version = version_of(&r)?;
            let assets = r
                .assets
                .into_iter()
                .filter(|a| web(&a.browser_download_url) && !a.name.contains(['/', '\\']) && !a.name.starts_with('.'))
                .map(|a| Asset { name: a.name, size: a.size, download_url: a.browser_download_url })
                .collect();
            Some(Published { dev: r.tag_name == DEV_TAG, tag: r.tag_name, version, page: r.html_url, assets })
        })
        .collect();
    out.sort_by(|a, b| match (Version::parse(&a.version), Version::parse(&b.version)) {
        (Some(x), Some(y)) => y.cmp(&x),
        _ => Ordering::Equal,
    });
    Ok(out)
}

/// The versions a channel offers, newest first.
pub fn in_channel(list: &[Published], c: Channel) -> Vec<Published> {
    list.iter().filter(|r| c.admits(r)).cloned().collect()
}

fn agent(url: &str, timeout: Option<Duration>) -> Agent {
    let tls = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
    let mut b = Agent::config_builder()
        .tls_config(tls)
        .proxy(crate::download::proxy_for(url))
        .timeout_connect(Some(Duration::from_secs(20)))
        // a stalled connection fails instead of hanging
        .timeout_per_read(Some(Duration::from_secs(60)))
        // an https address is never left for http by a redirect
        .https_only(url.starts_with("https://"))
        .user_agent("nurvoice");
    if timeout.is_some() {
        b = b.timeout_global(timeout);
    }
    b.build().new_agent()
}

fn http_error(e: ureq::Error, timeout: Option<Duration>) -> ReleaseError {
    match e {
        ureq::Error::StatusCode(404) => ReleaseError::NotFound,
        ureq::Error::StatusCode(s) => ReleaseError::Http(s),
        ureq::Error::Timeout(_) => ReleaseError::Net(match timeout {
            Some(t) => format!("no answer within {} s", t.as_secs_f32()),
            None => "the connection stalled".into(),
        }),
        e => ReleaseError::Net(e.to_string()),
    }
}

/// One request for the list of releases at `url` (a GitHub
/// `repos/<owner>/<repo>/releases` endpoint), without credentials.
pub fn list(url: &str, timeout: Duration) -> Result<Vec<Published>, ReleaseError> {
    if !web(url) {
        return Err(ReleaseError::Net("the release address has to start with https://".into()));
    }
    let a = agent(url, Some(timeout));
    let req = a.get(url).header("Accept", "application/vnd.github+json");
    let mut resp = req.call().map_err(|e| http_error(e, Some(timeout)))?;
    let text = resp.body_mut().with_config().limit(8 << 20).read_to_string().map_err(|e| ReleaseError::Net(e.to_string()))?;
    parse_list(&text)
}

// ------------------------------------------------------------ verification

/// The files of a verified `SHA256SUMS`: name and SHA-256 (lower-case hex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sums(Vec<(String, String)>);

impl Sums {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, h)| h.as_str())
    }
}

fn parse_sums(text: &str) -> Sums {
    Sums(
        text.lines()
            .filter_map(|l| {
                let (hash, name) = l.split_once(char::is_whitespace)?;
                // "hash  name" or "hash *name" (binary mode)
                let name = name.trim_start().trim_start_matches('*').trim_end();
                (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !name.is_empty())
                    .then(|| (name.to_string(), hash.to_ascii_lowercase()))
            })
            .collect(),
    )
}

/// Checks `sums` (the bytes of SHA256SUMS) against `sig` (SHA256SUMS.minisig)
/// with the public `key` (base64, as in [`PUBLIC_KEY`]) and that the trusted
/// comment names `version` (`version=<version>` as one of its words).
pub fn verify_sums(sums: &[u8], sig: &str, key: &str, version: &str) -> Result<Sums, UpdateError> {
    let pk = PublicKey::from_base64(key).map_err(|e| UpdateError::BadSignature(format!("key: {e}")))?;
    let s = Signature::decode(sig).map_err(|e| UpdateError::BadSignature(e.to_string()))?;
    pk.verify(sums, &s, false).map_err(|e| UpdateError::BadSignature(e.to_string()))?;
    let signed = s.trusted_comment().split_whitespace().find_map(|w| w.strip_prefix("version=")).unwrap_or("").to_string();
    if signed != version {
        return Err(UpdateError::WrongVersion { signed, wanted: version.to_string() });
    }
    let text = std::str::from_utf8(sums).map_err(|_| UpdateError::BadSignature("SHA256SUMS is no text".into()))?;
    Ok(parse_sums(text))
}

/// The SHA-256 of a file as lower-case hex.
pub fn sha256_file(p: &Path) -> std::io::Result<String> {
    let mut f = File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

// --------------------------------------------------------------- download

/// How the files of a release are fetched: from their public download
/// addresses, without credentials.
#[derive(Clone, Default)]
pub struct Fetch;

impl Fetch {
    fn open(&self, a: &Asset, timeout: Option<Duration>) -> Result<ureq::http::Response<ureq::Body>, ReleaseError> {
        agent(&a.download_url, timeout).get(&a.download_url).call().map_err(|e| http_error(e, timeout))
    }

    /// A small file (the checksum list, its signature) into memory.
    pub fn small(&self, a: &Asset) -> Result<Vec<u8>, ReleaseError> {
        let t = Some(Duration::from_secs(30));
        let mut r = self.open(a, t)?;
        r.body_mut().with_config().limit(1 << 20).read_to_vec().map_err(|e| ReleaseError::Net(e.to_string()))
    }

    /// The signed list of `r`, verified for `r.version` with the key
    /// `keys` allow for it.
    pub fn sums(&self, r: &Published, keys: &Keys) -> Result<Sums, UpdateError> {
        let key = keys.for_release(r)?;
        let (Some(sums), Some(sig)) = (r.asset(SUMS), r.asset(SUMS_SIG)) else {
            return Err(UpdateError::Unsigned);
        };
        let sig = String::from_utf8(self.small(sig)?).map_err(|_| UpdateError::BadSignature("no text".into()))?;
        let bytes = self.small(sums)?;
        verify_sums(&bytes, &sig, key, &r.version)
    }

    /// Fetches `asset` of `r` into `dir` (see [`private_dir`]), verified
    /// against the signed list. The file lies there under its own name only
    /// when it matches; the result carries its SHA-256, which the caller
    /// checks again right before it uses the file ([`Verified::check`]).
    /// `progress(done, total)` after each chunk. A broken connection is
    /// resumed where it broke ([`DOWNLOAD_RETRIES`] times in a row without
    /// new bytes, pausing 2 s, then twice as long each time).
    pub fn verified(&self, r: &Published, asset: &Asset, keys: &Keys, dir: &Path, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<Verified, UpdateError> {
        self.verified_retrying(r, asset, keys, dir, cancel, progress, DOWNLOAD_RETRIES, Duration::from_secs(2))
    }

    /// [`Self::verified`] with its own number of retries and first pause.
    #[allow(clippy::too_many_arguments)]
    pub fn verified_retrying(
        &self,
        r: &Published,
        asset: &Asset,
        keys: &Keys,
        dir: &Path,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64, u64),
        retries: u32,
        first_pause: Duration,
    ) -> Result<Verified, UpdateError> {
        let sums = self.sums(r, keys)?;
        let want = sums.get(&asset.name).ok_or_else(|| UpdateError::NotListed(asset.name.clone()))?.to_string();
        if asset.size > MAX_ASSET_BYTES {
            return Err(UpdateError::Size { file: asset.name.clone(), got: asset.size, want: MAX_ASSET_BYTES });
        }
        let dest = dir.join(&asset.name);
        let part = dir.join(format!("{}.part", asset.name));
        let _ = std::fs::remove_file(&part);
        // a new file: O_CREAT|O_EXCL never follows a symlink someone put
        // there; every attempt writes through this one handle
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&part)?;
        let mut piece = Piece { h: Sha256::new(), done: 0 };
        let mut attempt = 0;
        let r: Result<(), UpdateError> = loop {
            let had = piece.done;
            match self.attempt(asset, &mut out, &mut piece, cancel, progress) {
                Ok(()) => break Ok(()),
                Err(UpdateError::Release(e)) if retryable(&e) && attempt < retries => {
                    let pause = first_pause * 2u32.pow(attempt);
                    // a connection that broke after bringing bytes is no
                    // failing server: it does not use up an attempt
                    attempt = if piece.done > had { 0 } else { attempt + 1 };
                    let until = std::time::Instant::now() + pause;
                    while std::time::Instant::now() < until {
                        if cancel.load(AtomicOrdering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50).min(pause));
                    }
                }
                Err(e) => break Err(e),
            }
        };
        let r = r.and_then(|()| {
            out.sync_all()?;
            if asset.size > 0 && piece.done != asset.size {
                return Err(UpdateError::Size { file: asset.name.clone(), got: piece.done, want: asset.size });
            }
            let got: String = piece.h.clone().finalize().iter().map(|b| format!("{b:02x}")).collect();
            if got != want {
                return Err(UpdateError::Checksum(asset.name.clone()));
            }
            Ok(())
        });
        drop(out);
        if let Err(e) = r {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        std::fs::rename(&part, &dest)?;
        Ok(Verified { path: dest, sha256: want })
    }

    /// One request: the rest of `asset` from `piece.done` on, appended to
    /// `out`. A server that sends the whole file instead starts it over.
    fn attempt(&self, asset: &Asset, out: &mut File, piece: &mut Piece, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u64)) -> Result<(), UpdateError> {
        use std::io::{Seek, SeekFrom};
        if cancel.load(AtomicOrdering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }
        let mut req = agent(&asset.download_url, None).get(&asset.download_url);
        if piece.done > 0 {
            req = req.header("Range", format!("bytes={}-", piece.done));
        }
        let mut resp = req.call().map_err(|e| http_error(e, None))?;
        let resumed = piece.done > 0 && resp.status().as_u16() == 206;
        if resumed {
            let start = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split_once('-'))
                .and_then(|(a, _)| a.trim().parse::<u64>().ok());
            if start != Some(piece.done) {
                // appending there would corrupt the file: start over
                out.set_len(0)?;
                out.seek(SeekFrom::Start(0))?;
                *piece = Piece { h: Sha256::new(), done: 0 };
                return Err(UpdateError::Release(ReleaseError::Net("the server resumes at the wrong place".into())));
            }
        } else if piece.done > 0 {
            // a plain 200: the whole file again
            out.set_len(0)?;
            out.seek(SeekFrom::Start(0))?;
            *piece = Piece { h: Sha256::new(), done: 0 };
        }
        let mut body = resp.body_mut().with_config().limit(MAX_ASSET_BYTES + 1).reader();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            if cancel.load(AtomicOrdering::Relaxed) {
                return Err(UpdateError::Cancelled);
            }
            let n = body.read(&mut buf).map_err(|e| UpdateError::Release(ReleaseError::Net(e.to_string())))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            piece.h.update(&buf[..n]);
            piece.done += n as u64;
            if asset.size > 0 && piece.done > asset.size {
                return Err(UpdateError::Size { file: asset.name.clone(), got: piece.done, want: asset.size });
            }
            // a list that names no size still cannot fill the disk
            if piece.done > MAX_ASSET_BYTES {
                return Err(UpdateError::Size { file: asset.name.clone(), got: piece.done, want: MAX_ASSET_BYTES });
            }
            progress(piece.done, asset.size);
        }
        if asset.size > 0 && piece.done < asset.size {
            return Err(UpdateError::Release(ReleaseError::Net(format!("connection lost after {} of {} bytes", piece.done, asset.size))));
        }
        Ok(())
    }
}

/// What a download holds so far.
struct Piece {
    h: Sha256,
    done: u64,
}

/// Retries of an update download in a row without new bytes.
pub const DOWNLOAD_RETRIES: u32 = 4;

/// A failure a later attempt may not have: the connection, a timeout, a
/// server error.
fn retryable(e: &ReleaseError) -> bool {
    match e {
        ReleaseError::Net(_) => true,
        ReleaseError::Http(s) => *s >= 500 || *s == 408 || *s == 429,
        ReleaseError::NotFound | ReleaseError::Parse(_) => false,
    }
}

/// A downloaded file whose checksum matched the signed list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub path: PathBuf,
    pub sha256: String,
}

impl Verified {
    /// Hashes `p` (the file itself or a copy of it) again: what is run or
    /// put in place is what was verified.
    pub fn check(&self, p: &Path) -> Result<(), UpdateError> {
        if sha256_file(p)? == self.sha256 {
            Ok(())
        } else {
            Err(UpdateError::Checksum(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
        }
    }
}

/// A fresh folder for one download inside `base` (the user's own data
/// folder, never the shared temp folder): `base` is created private (0700
/// on Unix) and must be a real folder this user owns; what earlier downloads
/// left there is removed. Unix checks: no symlink, same owner as a folder
/// made just now, mode 0700.
pub fn private_dir(base: &Path) -> Result<PathBuf, UpdateError> {
    let unsafe_ = || UpdateError::Unsafe(base.display().to_string());
    std::fs::create_dir_all(base)?;
    let m = std::fs::symlink_metadata(base)?;
    if !m.is_dir() || m.file_type().is_symlink() {
        return Err(unsafe_());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // only the owner (or root) may change the mode
        std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700)).map_err(|_| unsafe_())?;
    }
    for e in std::fs::read_dir(base)?.flatten() {
        let p = e.path();
        let _ = if e.file_type().is_ok_and(|t| t.is_dir()) { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let d = base.join(format!("{}-{stamp}", std::process::id()));
    // create_dir fails on anything already there
    std::fs::create_dir(&d)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // the folder we just made is ours: `base` has to be too, and closed to others
        let (b, own) = (std::fs::symlink_metadata(base)?, std::fs::symlink_metadata(&d)?);
        if b.uid() != own.uid() || b.mode() & 0o077 != 0 {
            let _ = std::fs::remove_dir(&d);
            return Err(unsafe_());
        }
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_or_this_machine() {
        for ok in ["https://api.github.com/repos/x/y/releases", "http://127.0.0.1:8080/r", "http://localhost/r", "http://[::1]:9/r"] {
            assert!(web(ok), "{ok}");
        }
        for bad in [
            "http://example.com/r",
            "http://127.0.0.1.example.com/r",
            "http://localhost@example.com/r",
            "http://example.com/127.0.0.1",
            "ftp://127.0.0.1/r",
            "file:///etc/passwd",
            "",
        ] {
            assert!(!web(bad), "{bad}");
        }
        assert!(matches!(list("http://example.com/releases", Duration::from_secs(1)), Err(ReleaseError::Net(_))));
    }

    fn rel(tag: &str, name: &str, draft: bool) -> String {
        format!(
            r#"{{"tag_name":"{tag}","name":"{name}","html_url":"https://example.com/r/{tag}","draft":{draft},"prerelease":false,"assets":[
              {{"name":"SHA256SUMS","size":10,"url":"https://api.example.com/assets/1","browser_download_url":"https://example.com/d/SHA256SUMS"}},
              {{"name":"NurVoice-x-Setup.exe","size":10,"url":"https://api.example.com/assets/2","browser_download_url":"https://example.com/d/s.exe"}},
              {{"name":"../evil","size":1,"url":"https://api.example.com/assets/3","browser_download_url":"https://example.com/d/e"}}]}}"#
        )
    }

    #[test]
    fn the_list_newest_first_without_drafts() {
        let json = format!(
            "[{},{},{},{},{},{}]",
            rel("v0.1.0", "NurVoice v0.1.0", false),
            rel("v0.2.0-rc.1", "NurVoice v0.2.0-rc.1", false),
            rel("dev", "NurVoice dev 0.2.0-dev.17+3fa2c1d", false),
            rel("v0.3.0", "draft", true),
            rel("nightly", "x", false),
            rel("v0.1.1", "NurVoice v0.1.1", false),
        );
        let l = parse_list(&json).unwrap();
        let v: Vec<&str> = l.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(v, ["0.2.0-rc.1", "0.2.0-dev.17+3fa2c1d", "0.1.1", "0.1.0"]);
        assert!(l[1].dev && !l[0].dev);
        assert_eq!(l[0].assets.len(), 2, "a name with a path is left out");
        let names = |c| in_channel(&l, c).into_iter().map(|r| r.version).collect::<Vec<_>>();
        assert_eq!(names(Channel::Stable), ["0.1.1", "0.1.0"]);
        assert_eq!(names(Channel::Beta), ["0.2.0-rc.1", "0.1.1", "0.1.0"]);
        assert_eq!(names(Channel::Dev), ["0.2.0-rc.1", "0.2.0-dev.17+3fa2c1d", "0.1.1", "0.1.0"]);
        assert!(parse_list("{\"message\":\"Bad credentials\"}").is_err());
        assert!(parse_list("[{\"tag_name\":\"v0.").is_err());
        let one = parse_list(r#"{"tag_name":"v9.9.0","html_url":"https://example.com/r/v9.9.0"}"#).unwrap();
        assert_eq!(one[0].version, "9.9.0", "one release, as releases/latest answers");
        let no_version = r#"[{"tag_name":"dev","name":"rolling","html_url":"https://example.com/r/dev","assets":[]}]"#;
        assert!(parse_list(no_version).unwrap().is_empty());
    }

    #[test]
    fn channels() {
        assert_eq!(Channel::of_version("0.1.0"), Channel::Stable);
        assert_eq!(Channel::of_version("0.2.0-rc.1"), Channel::Beta);
        assert_eq!(Channel::of_version("0.2.0-dev.4+abc"), Channel::Dev);
        for c in Channel::ALL {
            assert_eq!(Channel::from_key(c.key()), Some(c));
        }
        assert_eq!(Channel::from_key("nightly"), None);
        // dev builds count up and rank below the release they lead to
        assert!(newer("0.2.0-dev.10+aaa", "0.2.0-dev.9+bbb"));
        assert!(newer("0.2.0", "0.2.0-dev.10+aaa"));
        assert!(newer("0.2.0-rc.1", "0.2.0-dev.10+aaa"));
        assert!(!newer("0.2.0-dev.9+zzz", "0.2.0-dev.9+aaa"), "the commit does not count");
    }

    #[test]
    fn the_file_per_kind() {
        let a = |n: &str| Asset { name: n.into(), size: 1, download_url: "https://d/1".into() };
        let r = Published {
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            page: "https://x".into(),
            dev: false,
            assets: vec![a("NurVoice-1.0.0-windows-x64.zip"), a("NurVoice-1.0.0-cuda-Setup.exe"), a("NurVoice-1.0.0-Setup.exe"), a(&format!("NurVoice-1.0.0-{}.AppImage", std::env::consts::ARCH))],
        };
        assert_eq!(Kind::WindowsSetup.pick(&r).unwrap().name, "NurVoice-1.0.0-Setup.exe");
        assert!(Kind::AppImage.pick(&r).unwrap().name.ends_with(".AppImage"));
        // release.yml marks the Windows files of a tagged release (-Suffix experimental)
        let tagged = Published {
            assets: vec![a("NurVoice-1.0.0-windows-x64-experimental.zip"), a("NurVoice-1.0.0-experimental-Setup.exe")],
            ..r
        };
        assert_eq!(Kind::WindowsSetup.pick(&tagged).unwrap().name, "NurVoice-1.0.0-experimental-Setup.exe");
    }

    #[test]
    fn checksum_lines() {
        let h = "a".repeat(64);
        let s = parse_sums(&format!("{h}  NurVoice-1-Setup.exe\n{} *b.AppImage\nbroken line\n12  short\n", "B".repeat(64)));
        assert_eq!(s.get("NurVoice-1-Setup.exe"), Some(h.as_str()));
        assert_eq!(s.get("b.AppImage"), Some("b".repeat(64).as_str()));
        assert_eq!(s.get("short"), None);
    }

    // A key pair made for these tests only (rsign generate -W); the secret
    // half was thrown away after signing the fixtures below.
    const TEST_KEY: &str = "RWTIhra8cpYSLa471amxzyMsXwv7mT6+jPZ27DMYDveVVSzKvGbVy1pE";
    const TEST_SUMS: &str = include_str!("../tests/update/SHA256SUMS");
    const TEST_SIG: &str = include_str!("../tests/update/SHA256SUMS.minisig");
    const TEST_SIG_OTHER_KEY: &str = include_str!("../tests/update/SHA256SUMS.other-key.minisig");
    const TEST_VERSION: &str = "0.2.0-dev.17+3fa2c1d";

    #[test]
    fn a_good_signature_gives_the_list() {
        let s = verify_sums(TEST_SUMS.as_bytes(), TEST_SIG, TEST_KEY, TEST_VERSION).unwrap();
        assert!(s.get("NurVoice-0.2.0-dev.17-Setup.exe").is_some());
    }

    #[test]
    fn a_wrong_signature_is_refused() {
        // another key signed it
        assert!(matches!(verify_sums(TEST_SUMS.as_bytes(), TEST_SIG_OTHER_KEY, TEST_KEY, TEST_VERSION), Err(UpdateError::BadSignature(_))));
        // the list was changed after signing
        let changed = TEST_SUMS.replacen('0', "1", 1);
        assert!(matches!(verify_sums(changed.as_bytes(), TEST_SIG, TEST_KEY, TEST_VERSION), Err(UpdateError::BadSignature(_))));
        // the right signature, but for another version than asked for
        assert!(matches!(verify_sums(TEST_SUMS.as_bytes(), TEST_SIG, TEST_KEY, "0.3.0"), Err(UpdateError::WrongVersion { .. })));
        // checked against the real release key: refused
        assert!(matches!(verify_sums(TEST_SUMS.as_bytes(), TEST_SIG, PUBLIC_KEY, TEST_VERSION), Err(UpdateError::BadSignature(_))));
        // no signature at all
        assert!(verify_sums(TEST_SUMS.as_bytes(), "", TEST_KEY, TEST_VERSION).is_err());
        let r = Published { tag: "dev".into(), version: TEST_VERSION.into(), page: "https://x".into(), dev: true, assets: vec![] };
        let keys = Keys { release: PUBLIC_KEY.into(), dev: TEST_KEY.into() };
        assert!(matches!(Fetch.sums(&r, &keys), Err(UpdateError::Unsigned)));
    }

    #[test]
    fn the_built_in_keys_parse() {
        assert!(PublicKey::from_base64(PUBLIC_KEY).is_ok());
        assert!(PublicKey::from_base64(DEV_PUBLIC_KEY).is_ok());
        assert_ne!(PUBLIC_KEY, DEV_PUBLIC_KEY);
    }

    #[test]
    fn the_dev_key_signs_dev_builds_only() {
        let k = Keys::builtin();
        let r = |tag: &str, v: &str| Published { tag: tag.into(), version: v.into(), page: "https://x".into(), dev: tag == DEV_TAG, assets: vec![] };
        assert_eq!(k.for_release(&r("dev", "0.2.0-dev.4+abc")).unwrap(), DEV_PUBLIC_KEY);
        // the release dev that claims a stable or beta version
        assert!(matches!(k.for_release(&r("dev", "1.0.0")), Err(UpdateError::NotDev(_))));
        assert!(matches!(k.for_release(&r("dev", "1.0.0-rc.1")), Err(UpdateError::NotDev(_))));
        // every tagged release needs the release key, dev-like version or not
        assert_eq!(k.for_release(&r("v1.0.0", "1.0.0")).unwrap(), PUBLIC_KEY);
        assert_eq!(k.for_release(&r("v1.0.0-dev.3", "1.0.0-dev.3")).unwrap(), PUBLIC_KEY);
    }

    #[cfg(unix)]
    #[test]
    fn the_download_folder_is_private_and_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("nv-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::write(base.join("old.exe"), "x").unwrap();
        let d = private_dir(&base).unwrap();
        assert_eq!(std::fs::metadata(&base).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(!base.join("old.exe").exists(), "leftovers removed");
        assert!(d.is_dir() && d.parent() == Some(base.as_path()));
        // a symlink in place of the folder is refused
        let link = std::env::temp_dir().join(format!("nv-private-link-{}", std::process::id()));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&base, &link).unwrap();
        assert!(matches!(private_dir(&link), Err(UpdateError::Unsafe(_))));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&base);
    }
}
