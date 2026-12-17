//! A processor: a speech-to-text service behind the OpenAI-compatible
//! `POST {endpoint}/v1/audio/transcriptions` (multipart: `file`, `model`,
//! `response_format=verbose_json`, optional `language` and `prompt`).
//! Groq's `whisper-large-v3-turbo` is the default; any server that speaks
//! the same interface works by changing [`Settings`].
//!
//! What this client promises, because the audio is a user's:
//!
//! - nothing goes to disk, and nothing of the audio or the text is logged
//!   (only status codes);
//! - redirects are not followed, so the audio goes to the configured
//!   address and nowhere else, over https (plain http only for a loopback
//!   address);
//! - the API key is read from a file ([`Settings::api_key_file`]) per
//!   request, never kept in the settings;
//! - a 4xx answer is final (no retry here or by the caller), a 429, a 5xx,
//!   a timeout or a broken connection is [`Error::Busy`]: the caller waits
//!   and asks again later, there is no silent fallback to another service.
//!
//! Billing at the processor has a minimum per request (Groq: 10 s). The
//! client knows nothing of it; the node counts it against the allowance
//! (`nurvoice_node::cloud::CloudConfig::min_billed_secs`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

pub const DEFAULT_ENDPOINT: &str = "https://api.groq.com/openai";
pub const DEFAULT_MODEL: &str = "whisper-large-v3-turbo";
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// What a processor that gives no `Retry-After` is asked again after.
pub const DEFAULT_RETRY_S: u64 = 60;
/// The longest wait a `Retry-After` is believed.
pub const MAX_RETRY_S: u64 = 6 * 3600;

/// Which service speaks for the endpoint. Both use the same interface;
/// the name is what a grant's `processor` says (`"groq"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub enum Provider {
    #[default]
    #[serde(rename = "groq")]
    Groq,
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Groq => "groq",
            Provider::OpenAiCompatible => "openai-compatible",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub provider: Provider,
    /// Without `/v1/audio/transcriptions`, e.g. `https://api.groq.com/openai`.
    pub endpoint: String,
    pub model: String,
    /// A file that holds the API key (one line). Unset: no key is sent.
    pub api_key_file: Option<PathBuf>,
    pub timeout_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: Provider::Groq,
            endpoint: DEFAULT_ENDPOINT.into(),
            model: DEFAULT_MODEL.into(),
            api_key_file: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl Settings {
    /// The URL of the transcription call.
    pub fn url(&self) -> String {
        let base = self.endpoint.trim().trim_end_matches('/');
        let base = base.strip_suffix("/v1").unwrap_or(base);
        format!("{base}/v1/audio/transcriptions")
    }

    /// Whether the settings can be used: an https endpoint (or http on a
    /// loopback address), a model, a timeout and, for Groq, a key file.
    pub fn check(&self) -> Result<(), String> {
        let url = self.endpoint.trim();
        let (https, rest) = match url.split_once("://") {
            Some(("https", r)) => (true, r),
            Some(("http", r)) => (false, r),
            _ => return Err("endpoint must be an http(s) URL".into()),
        };
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host.is_empty() || host.contains('@') {
            return Err("endpoint needs a host and no user name".into());
        }
        if !https && !is_loopback(host) {
            return Err("endpoint must be https: audio would cross the network unencrypted (http only for a loopback address)".into());
        }
        if self.model.trim().is_empty() {
            return Err("model must not be empty".into());
        }
        if self.timeout_secs == 0 {
            return Err("timeout_secs must be at least 1".into());
        }
        if self.provider == Provider::Groq && self.api_key_file.is_none() {
            return Err("provider groq needs api_key_file".into());
        }
        Ok(())
    }
}

fn is_loopback(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(h, p)| if p.bytes().all(|b| b.is_ascii_digit()) { h } else { host }),
    };
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// One call.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub audio: &'a [u8],
    /// The file name the processor sees; its extension tells the format.
    pub file_name: &'a str,
    pub content_type: &'a str,
    /// ISO-639-1; `None`: the processor detects it.
    pub language: Option<&'a str>,
    pub prompt: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    /// Seconds, as the processor measured the audio.
    pub duration: Option<f64>,
    pub segments: Vec<Segment>,
}

/// Why no transcript came. None of these carries any content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// 429, 5xx, a timeout or no connection: the call may work later.
    /// `retry_after_s` is the processor's `Retry-After`, else
    /// [`DEFAULT_RETRY_S`], at most [`MAX_RETRY_S`].
    Busy { retry_after_s: u64, status: Option<u16> },
    /// 401 or 403: the key is missing, wrong or not allowed. Nothing a
    /// retry changes; the operator has to act.
    Unauthorized { status: u16 },
    /// Any other 4xx: the processor will not take this request.
    Rejected { status: u16 },
    /// A 2xx that is no transcript.
    BadAnswer,
    /// The key file is not readable, or the settings are unusable.
    Setup(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Busy { status: Some(s), .. } => write!(f, "the processor is busy ({s})"),
            Error::Busy { status: None, .. } => f.write_str("the processor did not answer in time"),
            Error::Unauthorized { status } => write!(f, "the processor refused the key ({status})"),
            Error::Rejected { status } => write!(f, "the processor refused the request ({status})"),
            Error::BadAnswer => f.write_str("the processor's answer is no transcript"),
            Error::Setup(m) => write!(f, "processor setup: {m}"),
        }
    }
}

impl std::error::Error for Error {}

pub struct Client {
    agent: ureq::Agent,
    url: String,
    model: String,
    key_file: Option<PathBuf>,
}

impl Client {
    pub fn new(s: &Settings) -> Result<Self, Error> {
        s.check().map_err(Error::Setup)?;
        let mut config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(s.timeout_secs)))
            // only the configured address, never wherever a redirect points
            .max_redirects(0)
            .http_status_as_error(false)
            .user_agent(concat!("nurvoice/", env!("CARGO_PKG_VERSION")));
        #[cfg(feature = "tls")]
        {
            use ureq::tls::{RootCerts, TlsConfig};
            config = config.tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build());
        }
        let host = s.endpoint.split("://").nth(1).unwrap_or_default().split('/').next().unwrap_or_default();
        if is_loopback(host) {
            config = config.proxy(None);
        }
        Ok(Self {
            agent: config.build().new_agent(),
            url: s.url(),
            model: s.model.trim().to_string(),
            key_file: s.api_key_file.clone(),
        })
    }

    /// The key, read now: a rotated key needs no restart.
    fn key(&self) -> Result<Option<String>, Error> {
        let Some(path) = &self.key_file else { return Ok(None) };
        read_key(path).map(Some)
    }

    /// Sends the audio and waits for the transcript. Blocks.
    pub fn transcribe(&self, r: &Request<'_>) -> Result<Transcript, Error> {
        let key = self.key()?;
        let boundary = boundary();
        let body = multipart(&boundary, &self.model, r);
        let mut call = self
            .agent
            .post(&self.url)
            .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"));
        if let Some(k) = &key {
            call = call.header("Authorization", &format!("Bearer {k}"));
        }
        let mut resp = call.send(&body[..]).map_err(transport)?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            let text = resp.body_mut().read_to_string().map_err(transport)?;
            return parse_transcript(&text);
        }
        let retry = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        log::warn!("processor answered {status}");
        Err(match status {
            401 | 403 => Error::Unauthorized { status },
            408 | 425 | 429 | 500..=599 => Error::Busy {
                retry_after_s: retry.unwrap_or(DEFAULT_RETRY_S).clamp(1, MAX_RETRY_S),
                status: Some(status),
            },
            _ => Error::Rejected { status },
        })
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("url", &self.url).field("model", &self.model).finish_non_exhaustive()
    }
}

fn read_key(path: &Path) -> Result<String, Error> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Setup(format!("api_key_file {}: {}", path.display(), e.kind())))?;
    let key = text.trim();
    if key.is_empty() || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::Setup(format!("api_key_file {} holds no key", path.display())));
    }
    Ok(key.to_string())
}

fn transport(e: ureq::Error) -> Error {
    log::warn!("processor: no answer ({})", error_kind(&e));
    Error::Busy { retry_after_s: DEFAULT_RETRY_S, status: None }
}

/// What kind of failure, without anything the error text might carry.
fn error_kind(e: &ureq::Error) -> &'static str {
    match e {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::Io(_) => "connection",
        ureq::Error::Tls(_) => "tls",
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => "redirect",
        _ => "other",
    }
}

fn boundary() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("system random source");
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("nurvoice-{hex}")
}

fn multipart(boundary: &str, model: &str, r: &Request<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(r.audio.len() + 1024);
    let mut field = |name: &str, value: &str| {
        out.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    };
    field("model", model);
    field("response_format", "verbose_json");
    if let Some(l) = r.language.filter(|l| !l.is_empty() && *l != "auto") {
        field("language", l);
    }
    if let Some(p) = r.prompt.filter(|p| !p.is_empty()) {
        field("prompt", p);
    }
    // a file name without quotes or line breaks: it is a header value
    let name: String = r.file_name.chars().filter(|c| !c.is_control() && *c != '"' && *c != '\\').collect();
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {}\r\n\r\n",
            r.content_type.chars().filter(|c| !c.is_control()).collect::<String>()
        )
        .as_bytes(),
    );
    out.extend_from_slice(r.audio);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

#[derive(Deserialize)]
struct Verbose {
    text: Option<String>,
    language: Option<String>,
    duration: Option<f64>,
    #[serde(default)]
    segments: Vec<RawSegment>,
}

#[derive(Deserialize)]
struct RawSegment {
    #[serde(default)]
    start: f64,
    #[serde(default)]
    end: f64,
    #[serde(default)]
    text: String,
}

fn parse_transcript(body: &str) -> Result<Transcript, Error> {
    let v: Verbose = serde_json::from_str(body).map_err(|_| Error::BadAnswer)?;
    let text = v.text.ok_or(Error::BadAnswer)?;
    Ok(Transcript {
        text: text.trim().to_string(),
        language: v.language.filter(|l| !l.is_empty()),
        duration: v.duration.filter(|d| d.is_finite() && *d >= 0.0),
        segments: v
            .segments
            .into_iter()
            .map(|s| Segment { start: s.start, end: s.end, text: s.text })
            .collect(),
    })
}

/// A file name with an extension the processors know, for audio whose
/// own name is missing or says nothing: from the first bytes.
pub fn file_name_for(name: Option<&str>, audio: &[u8]) -> String {
    const KNOWN: [&str; 10] = ["flac", "mp3", "mp4", "mpeg", "mpga", "m4a", "ogg", "opus", "wav", "webm"];
    let name = name.map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n)).unwrap_or_default();
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && KNOWN.contains(&ext.to_ascii_lowercase().as_str())
    {
        return name.to_string();
    }
    let ext = match audio {
        [b'R', b'I', b'F', b'F', ..] => "wav",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        [b'f', b'L', b'a', b'C', ..] => "flac",
        [0x1A, 0x45, 0xDF, 0xA3, ..] => "webm",
        [b'I', b'D', b'3', ..] | [0xFF, 0xFB | 0xF3 | 0xF2, ..] => "mp3",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "m4a",
        _ => "wav",
    };
    format!("audio.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_url_and_the_checks() {
        let s = Settings::default();
        assert_eq!(s.url(), "https://api.groq.com/openai/v1/audio/transcriptions");
        for e in ["https://x.example", "https://x.example/", "https://x.example/v1", "https://x.example/v1/"] {
            let s = Settings { endpoint: e.into(), ..Settings::default() };
            assert_eq!(s.url(), "https://x.example/v1/audio/transcriptions", "{e}");
        }
        let ok = |s: &Settings| s.check().is_ok();
        let groq = Settings { api_key_file: Some("key".into()), ..Settings::default() };
        assert!(ok(&groq));
        assert!(!ok(&Settings::default()), "groq needs a key file");
        let compat = |e: &str| Settings { provider: Provider::OpenAiCompatible, endpoint: e.into(), ..Settings::default() };
        assert!(ok(&compat("https://api.mistral.example")));
        assert!(ok(&compat("http://127.0.0.1:9000")));
        assert!(ok(&compat("http://localhost:9000")));
        assert!(ok(&compat("http://[::1]:9000")));
        assert!(!ok(&compat("http://api.mistral.example")), "audio over plain http");
        assert!(!ok(&compat("http://127.0.0.1.example")));
        assert!(!ok(&compat("ftp://x.example")));
        assert!(!ok(&compat("https://user@x.example")));
        assert!(!ok(&compat("https://")));
        assert!(!ok(&Settings { model: " ".into(), ..compat("https://x.example") }));
        assert!(!ok(&Settings { timeout_secs: 0, ..compat("https://x.example") }));
    }

    #[test]
    fn the_multipart_body_has_the_fields_the_interface_asks_for() {
        let r = Request {
            audio: b"AUDIO",
            file_name: "a\"b\r\n.m4a",
            content_type: "audio/mp4",
            language: Some("de"),
            prompt: None,
        };
        let body = String::from_utf8(multipart("B", "whisper-large-v3-turbo", &r)).unwrap();
        assert!(body.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo\r\n"));
        assert!(body.contains("name=\"response_format\"\r\n\r\nverbose_json\r\n"));
        assert!(body.contains("name=\"language\"\r\n\r\nde\r\n"));
        assert!(!body.contains("name=\"prompt\""));
        assert!(body.contains("name=\"file\"; filename=\"ab.m4a\"\r\nContent-Type: audio/mp4\r\n\r\nAUDIO\r\n--B--\r\n"));
        // detect the language when none or "auto" is given
        for l in [None, Some("auto"), Some("")] {
            let b = multipart("B", "m", &Request { language: l, ..r });
            assert!(!String::from_utf8(b).unwrap().contains("name=\"language\""));
        }
    }

    #[test]
    fn verbose_json_is_read_with_or_without_segments() {
        let t = parse_transcript(
            r#"{"task":"transcribe","language":"german","duration":7.5,"text":" Hallo Welt ","x_groq":{"id":"1"},
                "segments":[{"id":0,"seek":0,"start":0.0,"end":3.2,"text":" Hallo","tokens":[1]},{"id":1,"start":3.2,"end":7.5,"text":" Welt"}]}"#,
        )
        .unwrap();
        assert_eq!((t.text.as_str(), t.duration, t.language.as_deref()), ("Hallo Welt", Some(7.5), Some("german")));
        assert_eq!(t.segments.len(), 2);
        assert_eq!(t.segments[1], Segment { start: 3.2, end: 7.5, text: " Welt".into() });
        let plain = parse_transcript(r#"{"text":"nur Text"}"#).unwrap();
        assert!(plain.segments.is_empty() && plain.duration.is_none());
        for bad in ["", "not json", "{}", r#"{"segments":[]}"#, r#"{"text":5}"#] {
            assert_eq!(parse_transcript(bad), Err(Error::BadAnswer), "{bad}");
        }
    }

    #[test]
    fn file_names_carry_the_format() {
        assert_eq!(file_name_for(Some("rec.M4A"), b""), "rec.M4A");
        assert_eq!(file_name_for(Some("/tmp/x/rec.ogg"), b""), "rec.ogg");
        assert_eq!(file_name_for(Some("rec.txt"), b"OggS...."), "audio.ogg");
        assert_eq!(file_name_for(None, b"RIFF\0\0\0\0WAVE"), "audio.wav");
        assert_eq!(file_name_for(None, b"\0\0\0\x20ftypM4A "), "audio.m4a");
        assert_eq!(file_name_for(None, b"fLaC"), "audio.flac");
        assert_eq!(file_name_for(None, b"ID3\x04"), "audio.mp3");
        assert_eq!(file_name_for(Some(".wav"), b"OggS"), "audio.ogg", "no stem is no name");
        assert_eq!(file_name_for(None, b"?"), "audio.wav");
    }

    #[test]
    fn a_key_file_holds_one_key() {
        let dir = std::env::temp_dir().join(format!("nurvoice-processor-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("key");
        std::fs::write(&f, "gsk_abc\n").unwrap();
        assert_eq!(read_key(&f).unwrap(), "gsk_abc");
        for bad in ["", "  \n", "two words", "a\nb"] {
            std::fs::write(&f, bad).unwrap();
            assert!(matches!(read_key(&f), Err(Error::Setup(_))), "{bad:?}");
        }
        let e = read_key(&dir.join("missing")).unwrap_err().to_string();
        assert!(!e.contains("gsk_"), "{e}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
