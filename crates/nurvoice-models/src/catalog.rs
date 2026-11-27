use std::path::{Path, PathBuf};

use nurvoice_base::asr_proto::Caps;
use nurvoice_base::i18n::{tr, trf};
use serde::{Deserialize, Serialize};

/// Longest piece Parakeet gets at once. The model takes up to 24 min, but
/// attention memory grows with the square of the length, and the child can
/// only stop between pieces.
pub const PARAKEET_MAX_SECS: u32 = 120;
/// Canary and Cohere were trained on pieces of 30 to 40 s and decode at most
/// a few hundred tokens per piece.
pub const DECODER_MAX_SECS: u32 = 30;

/// Parakeet TDT 0.6B v3 and Canary 1B v2 (the model cards on Hugging Face).
const EUROPEAN_25: &[&str] = &[
    "bg", "cs", "da", "de", "el", "en", "es", "et", "fi", "fr", "hr", "hu", "it", "lt", "lv", "mt", "nl", "pl", "pt",
    "ro", "ru", "sk", "sl", "sv", "uk",
];

/// Cohere Transcribe (transcribe-rs `onnx::cohere`).
const COHERE_14: &[&str] = &["ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh"];

/// Generated from `catalog/models.src.toml` by `examples/gen_catalog.rs`.
const BUILTIN: &str = include_str!("../catalog/models.toml");

/// Runtime family a model needs. Unknown names from a user catalog parse as
/// [`Engine::Other`] so a newer catalog does not break an older app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Whisper,
    Parakeet,
    Canary,
    Cohere,
    Moonshine,
    Sensevoice,
    Silero,
    /// NVIDIA Streaming Sortformer: tells up to four speakers apart.
    Sortformer,
    #[serde(other)]
    Other,
}

impl Engine {
    /// Parses the name used in catalogs and in the daemon's `engine` setting,
    /// ignoring case; unknown names give [`Engine::Other`].
    pub fn from_name(name: &str) -> Self {
        use serde::de::IntoDeserializer;
        let lower = name.trim().to_ascii_lowercase();
        let de: serde::de::value::StrDeserializer<serde::de::value::Error> = lower.as_str().into_deserializer();
        Self::deserialize(de).unwrap_or(Engine::Other)
    }

    /// The name [`Engine::from_name`] reads.
    pub fn name(&self) -> &'static str {
        match self {
            Engine::Whisper => "whisper",
            Engine::Parakeet => "parakeet",
            Engine::Canary => "canary",
            Engine::Cohere => "cohere",
            Engine::Moonshine => "moonshine",
            Engine::Sensevoice => "sensevoice",
            Engine::Silero => "silero",
            Engine::Sortformer => "sortformer",
            Engine::Other => "other",
        }
    }

    /// Whether nurvoiced can transcribe with this engine: whisper.cpp, and
    /// the ONNX families nurvoice-asr runs through transcribe-rs.
    pub fn daemon_supports(&self) -> bool {
        matches!(self, Engine::Whisper | Engine::Parakeet | Engine::Canary | Engine::Cohere)
    }

    /// Languages a model of this family transcribes (codes as in
    /// `nurvoice_base::lang`); `None` for families nurvoiced cannot run.
    pub fn languages(&self) -> Option<Vec<&'static str>> {
        match self {
            Engine::Whisper => Some(nurvoice_base::lang::NAMES.iter().map(|(c, _)| *c).collect()),
            Engine::Parakeet | Engine::Canary => Some(EUROPEAN_25.to_vec()),
            Engine::Cohere => Some(COHERE_14.to_vec()),
            _ => None,
        }
    }

    /// What a model of this family can do, the same figures the transcription
    /// child reports once it has loaded one; `None` for families it cannot run.
    pub fn caps(&self) -> Option<Caps> {
        let no = Caps { language_select: false, prompt: false, beam: false, timestamps: false, translate: false, max_secs: None };
        match self {
            // whisper.cpp slides its 30 s window over audio of any length
            Engine::Whisper => Some(Caps { language_select: true, prompt: true, beam: true, timestamps: true, translate: true, max_secs: None }),
            // the ONNX engines get audio cut at pauses into pieces of at most max_secs
            Engine::Parakeet => Some(Caps { timestamps: true, max_secs: Some(PARAKEET_MAX_SECS), ..no }),
            Engine::Canary => Some(Caps { language_select: true, translate: true, max_secs: Some(DECODER_MAX_SECS), ..no }),
            Engine::Cohere => Some(Caps { language_select: true, max_secs: Some(DECODER_MAX_SECS), ..no }),
            _ => None,
        }
    }

    /// Whisper models are single `ggml-*.bin` files in the model directory
    /// (the daemon's `model` setting is a file path), so is the Silero VAD.
    fn single_file(&self) -> bool {
        matches!(self, Engine::Whisper | Engine::Silero)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// A speech recognition model the user can choose.
    #[default]
    Asr,
    /// The voice activity model loaded next to Whisper; not a choice.
    Vad,
    /// Speaker diarization of a gespräch's other side, run after the
    /// transcription when it is installed; not a choice either.
    Diar,
}

impl Role {
    fn is_asr(&self) -> bool {
        *self == Role::Asr
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSpec {
    pub name: String,
    /// Bytes; 0 only in the hand-written source catalog.
    #[serde(default)]
    pub size: u64,
    /// sha256 of the content (the LFS oid on Hugging Face).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Git blob id of a small file that is not in LFS: sha1 of
    /// `"blob <len>\0" + content`. Hugging Face reports only this for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha1: Option<String>,
    /// Another repository and revision than the model's, for files a model
    /// needs but its repository lacks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Path inside the repository when it differs from `name` (a file in a
    /// subfolder); on disk the file is always called `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

impl FileSpec {
    /// Where the file lies in its repository.
    pub fn repo_path(&self) -> &str {
        self.path.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub label: String,
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "Role::is_asr")]
    pub role: Role,
    pub repo: String,
    /// Commit sha the sizes and checksums belong to.
    #[serde(default)]
    pub revision: String,
    /// Short figure for the UI ("99", "25").
    #[serde(default)]
    pub languages: String,
    #[serde(default)]
    pub note: String,
    /// SPDX id of the model's license ("MIT", "CC-BY-4.0").
    #[serde(default)]
    pub license: String,
    /// Who made the model, as its license wants them named ("NVIDIA").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    /// The original the downloaded files were made from ("huggingface.co/
    /// nvidia/parakeet-tdt-0.6b-v3"); empty when `repo` is the original.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
    /// Peak graphics memory while transcribing, measured, never estimated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mb: Option<u32>,
    pub files: Vec<FileSpec>,
}

impl Model {
    /// Bytes on disk once installed.
    pub fn disk_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn is_single_file(&self) -> bool {
        self.engine.single_file() && self.files.len() == 1
    }

    /// What the daemon's `model` setting points at: the file for a single-file
    /// model, otherwise the directory `<models_dir>/<id>`.
    pub fn path_in(&self, models_dir: &Path) -> PathBuf {
        if self.is_single_file() { models_dir.join(&self.files[0].name) } else { models_dir.join(&self.id) }
    }

    /// Where one of its files lives.
    pub fn file_path(&self, models_dir: &Path, file: &FileSpec) -> PathBuf {
        if self.is_single_file() { models_dir.join(&file.name) } else { models_dir.join(&self.id).join(&file.name) }
    }

    /// `<base>/<owner>/<name>/resolve/<revision>/<file>`, every segment
    /// percent-encoded. An empty revision means the default branch.
    pub fn file_url(&self, base: &str, file: &FileSpec) -> String {
        let repo = file.repo.as_deref().unwrap_or(&self.repo);
        let rev = file.revision.as_deref().unwrap_or(&self.revision);
        let rev = if rev.is_empty() { "main" } else { rev };
        let repo: Vec<String> = repo.split('/').map(encode_segment).collect();
        format!("{}/{}/resolve/{}/{}", base.trim_end_matches('/'), repo.join("/"), encode_segment(rev), file.repo_path().split('/').map(encode_segment).collect::<Vec<_>>().join("/"))
    }

    /// Ids, file names, repositories and revisions are safe to use as paths
    /// on every OS and as URL segments; see [`check_name`].
    /// Every file has a checksum a download is compared with. All built-in
    /// models do; an entry of the user's own `models.toml` need not.
    pub fn checked(&self) -> bool {
        self.files.iter().all(|f| f.sha256.is_some() || f.git_sha1.is_some())
    }

    pub fn validate(&self) -> Result<(), String> {
        check_name(&self.id).map_err(|e| trf("model {id}: invalid id ({error})", &[("id", &format!("{:?}", self.id)), ("error", &e)]))?;
        check_repo(&self.repo).map_err(|e| trf("model {id}: invalid repo {repo} ({error})", &[("id", &self.id), ("repo", &format!("{:?}", self.repo)), ("error", &e)]))?;
        check_revision(&self.revision).map_err(|e| trf("model {id}: invalid revision {revision} ({error})", &[("id", &self.id), ("revision", &format!("{:?}", self.revision)), ("error", &e)]))?;
        if self.files.is_empty() {
            return Err(trf("model {id}: no files", &[("id", &self.id)]));
        }
        for f in &self.files {
            check_name(&f.name).map_err(|e| trf("model {id}: invalid file name {file} ({error})", &[("id", &self.id), ("file", &format!("{:?}", f.name)), ("error", &e)]))?;
            if f.size == 0 {
                return Err(trf("model {id}: {file} without a size", &[("id", &self.id), ("file", &f.name)]));
            }
            // the path goes into the download address: every part a plain name, so it stays in its repository
            if let Some(path) = &f.path
                && let Some(e) = path.split('/').find_map(|part| check_name(part).err())
            {
                return Err(trf("model {id}: invalid file name {file} ({error})", &[("id", &self.id), ("file", &format!("{path:?}")), ("error", &e)]));
            }
            if let Some(r) = &f.repo {
                check_repo(r).map_err(|e| trf("model {id}: {file}: invalid repo {repo} ({error})", &[("id", &self.id), ("file", &f.name), ("repo", &format!("{r:?}")), ("error", &e)]))?;
            }
            if let Some(r) = &f.revision {
                check_revision(r).map_err(|e| trf("model {id}: {file}: invalid revision {revision} ({error})", &[("id", &self.id), ("file", &f.name), ("revision", &format!("{r:?}")), ("error", &e)]))?;
            }
        }
        Ok(())
    }
}

/// Device names Windows reserves in every directory, with or without extension.
const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT0", "LPT1",
    "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// A model id or file name: only `[A-Za-z0-9._-]`, at most 128 characters,
/// not starting or ending with a dot and no Windows device name. Rules out
/// path separators, `..`, drive letters and alternate data streams (`:`).
pub fn check_name(s: &str) -> Result<(), &'static str> {
    if s.is_empty() || s.len() > 128 {
        return Err(tr("empty or too long"));
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(tr("only letters, digits, dot, underscore and hyphen"));
    }
    if s.starts_with('.') || s.ends_with('.') {
        return Err(tr("dot at the start or end"));
    }
    let stem = s.split('.').next().unwrap_or(s);
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return Err(tr("reserved device name"));
    }
    Ok(())
}

/// `owner/name` with two [`check_name`] parts, like Hugging Face.
fn check_repo(s: &str) -> Result<(), &'static str> {
    match s.split_once('/') {
        Some((owner, name)) if !name.contains('/') => {
            check_name(owner)?;
            check_name(name)
        }
        _ => Err(tr("expected owner/name")),
    }
}

/// A commit hash (7 to 64 hex digits); empty means the default branch.
fn check_revision(s: &str) -> Result<(), &'static str> {
    if s.is_empty() || ((7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())) {
        Ok(())
    } else {
        Err(tr("expected a commit hash"))
    }
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(rename = "model", default)]
    pub models: Vec<Model>,
}

impl Catalog {
    pub fn parse(text: &str) -> Result<Self, String> {
        let c: Catalog = toml::from_str(text).map_err(|e| e.to_string())?;
        c.validate()?;
        Ok(c)
    }

    fn validate(&self) -> Result<(), String> {
        for (i, m) in self.models.iter().enumerate() {
            m.validate().map_err(|e| format!("modell {}: {e}", i + 1))?;
            if self.models[..i].iter().any(|o| o.id == m.id) {
                return Err(format!("modell {} steht doppelt im katalog", m.id));
            }
        }
        Ok(())
    }

    /// The catalog compiled into the binary.
    pub fn builtin() -> Self {
        Self::parse(BUILTIN).expect("built-in catalog parses")
    }

    /// Built-in catalog merged with the user's file. A broken user file is
    /// ignored and its error returned next to the built-in catalog.
    pub fn load_with(user_file: &Path) -> (Self, Option<String>) {
        let mut c = Self::builtin();
        match std::fs::read_to_string(user_file) {
            Ok(text) => match Self::parse(&text) {
                Ok(user) => c.merge(user),
                Err(e) => return (c, Some(format!("{}: {e}", user_file.display()))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return (c, Some(format!("{}: {e}", user_file.display()))),
        }
        (c, None)
    }

    /// [`Catalog::load_with`] on `~/.config/nurvoice/models.toml`.
    pub fn load() -> (Self, Option<String>) {
        Self::load_with(&crate::user_catalog_path())
    }

    /// Entries of `other` replace those with the same id, new ones go last.
    pub fn merge(&mut self, other: Catalog) {
        for m in other.models {
            match self.models.iter_mut().find(|o| o.id == m.id) {
                Some(slot) => *slot = m,
                None => self.models.push(m),
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.id == id)
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).expect("catalog serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_lists_match_the_catalog_figures() {
        let c = Catalog::builtin();
        for m in c.models.iter().filter(|m| m.role == Role::Asr && m.engine.daemon_supports()) {
            let langs = m.engine.languages().unwrap();
            assert_eq!(langs.len().to_string(), m.languages, "{}", m.id);
            assert!(langs.iter().all(|l| nurvoice_base::lang::name(l).is_some()), "{}: every code has a name", m.id);
        }
        assert_eq!(Engine::Moonshine.languages(), None);
    }

    #[test]
    fn engine_names() {
        for e in [Engine::Whisper, Engine::Parakeet, Engine::Canary, Engine::Cohere, Engine::Moonshine, Engine::Sensevoice, Engine::Silero] {
            assert_eq!(Engine::from_name(e.name()), e);
        }
        assert_eq!(Engine::from_name(" Whisper "), Engine::Whisper);
        assert_eq!(Engine::from_name("zukunft"), Engine::Other);
        assert_eq!(Engine::from_name(""), Engine::Other);
    }

    #[test]
    fn builtin_is_complete() {
        let c = Catalog::builtin();
        assert!(c.models.iter().all(Model::checked), "every built-in file has a checksum");
        let mut own = c.models[0].clone();
        own.files[0].path = Some("../../other/repo/resolve/main/x.bin".into());
        assert!(own.validate().is_err(), "a path that leaves its repository");
        own.files[0].path = Some("sub/x.bin".into());
        assert!(own.validate().is_ok());
        (own.files[0].sha256, own.files[0].git_sha1) = (None, None);
        assert!(!own.checked());
        for id in ["whisper-turbo-q8", "whisper-turbo", "whisper-small", "silero-vad", "silero-vad-onnx", "parakeet-v3-int8", "canary-1b-v2-int8", "cohere-transcribe-int8"] {
            let m = c.get(id).unwrap_or_else(|| panic!("{id} missing"));
            assert_eq!(m.revision.len(), 40, "{id} revision pinned");
            for f in &m.files {
                assert!(f.size > 0, "{id}/{} has a size", f.name);
                assert!(f.sha256.as_ref().map(|s| s.len() == 64).unwrap_or(false) || f.git_sha1.as_ref().map(|s| s.len() == 40).unwrap_or(false), "{id}/{} has a checksum", f.name);
            }
        }
        assert!(c.get("whisper-turbo-q8").unwrap().engine.daemon_supports());
        assert!(c.get("parakeet-v3-int8").unwrap().engine.daemon_supports());
        assert!(!Engine::Moonshine.daemon_supports());
        let vad = c.get("silero-vad-onnx").unwrap();
        assert_eq!((vad.role.clone(), vad.files[0].repo_path()), (Role::Vad, "models/ailia-models/silero_vad.onnx"));
        assert!(vad.file_url("https://hf.co", &vad.files[0]).ends_with("/models/ailia-models/silero_vad.onnx"));
        assert_eq!(c.get("silero-vad").unwrap().role, Role::Vad);
    }

    #[test]
    fn every_builtin_model_names_license_and_author() {
        // the cards and the page "licenses" show them; CC-BY wants the name
        let spdx = ["MIT", "Apache-2.0", "CC-BY-4.0"];
        for m in Catalog::builtin().models {
            assert!(spdx.contains(&m.license.as_str()), "{}: license {:?}", m.id, m.license);
            assert!(!m.author.is_empty(), "{}: no author", m.id);
            assert!(m.origin.starts_with("huggingface.co/") || m.origin.starts_with("github.com/"), "{}: origin {:?}", m.id, m.origin);
        }
    }

    #[test]
    fn paths_and_urls() {
        let c = Catalog::builtin();
        let d = Path::new("/m");
        let w = c.get("whisper-turbo-q8").unwrap();
        assert_eq!(w.path_in(d), Path::new("/m/ggml-large-v3-turbo-q8_0.bin"));
        let p = c.get("parakeet-v3-int8").unwrap();
        assert_eq!(p.path_in(d), Path::new("/m/parakeet-v3-int8"));
        assert_eq!(p.file_path(d, &p.files[3]), Path::new("/m/parakeet-v3-int8/vocab.txt"));
        let canary = c.get("canary-1b-v2-int8").unwrap();
        let nemo = canary.files.iter().find(|f| f.name == "nemo128.onnx").unwrap();
        assert!(canary.file_url("https://hf.co/", nemo).starts_with("https://hf.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/"));
    }

    #[test]
    fn names_repos_and_revisions_are_checked() {
        for ok in ["ggml-small.bin", "a", "encoder-model.int8.onnx", "v_1.2"] {
            assert_eq!(check_name(ok), Ok(()), "{ok}");
        }
        for bad in ["", ".x", "x.", "a/b", "a\\b", "..", "c:x", "a:ads", "CON", "nul.txt", "Lpt1.bin", "ü", "a b", &"x".repeat(129)] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_name("console").is_ok());
        assert!(check_repo("org/repo").is_ok());
        for bad in ["repo", "a/b/c", "../x", "org/", "/x", "o rg/x"] {
            assert!(check_repo(bad).is_err(), "{bad:?}");
        }
        assert!(check_revision("").is_ok());
        assert!(check_revision("0123abc").is_ok());
        for bad in ["main", "abc", "0123abg", "../../x"] {
            assert!(check_revision(bad).is_err(), "{bad:?}");
        }
        let mut m = Catalog::builtin().get("whisper-small").unwrap().clone();
        m.files[0].revision = Some("x/../y".into());
        assert!(m.validate().unwrap_err().contains("invalid revision"));
    }

    #[test]
    fn urls_are_encoded() {
        assert_eq!(encode_segment("a b%/ü"), "a%20b%25%2F%C3%BC");
        let mut m = Catalog::builtin().get("whisper-small").unwrap().clone();
        m.revision.clear();
        assert!(m.file_url("https://hf.co", &m.files[0]).ends_with("/resolve/main/ggml-small.bin"));
    }

    #[test]
    fn user_catalog_replaces_and_extends() {
        let dir = std::env::temp_dir().join(format!("nvm-cat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("models.toml");
        std::fs::write(
            &f,
            r#"
[[model]]
id = "whisper-small"
label = "mein small"
engine = "whisper"
repo = "me/whisper"
revision = "abc0123"
files = [{ name = "ggml-small.bin", size = 3, sha256 = "00" }]

[[model]]
id = "neu"
label = "neu"
engine = "zukunft"
repo = "me/neu"
files = [{ name = "a.onnx", size = 1 }]
"#,
        )
        .unwrap();
        let (c, err) = Catalog::load_with(&f);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(c.get("whisper-small").unwrap().label, "mein small");
        assert_eq!(c.get("neu").unwrap().engine, Engine::Other);
        assert_eq!(c.models.last().unwrap().id, "neu");

        std::fs::write(&f, "[[model]]\nid = \"../x\"\nlabel=\"x\"\nengine=\"whisper\"\nrepo=\"r\"\nfiles=[{name=\"a\"}]\n").unwrap();
        let (c, err) = Catalog::load_with(&f);
        assert!(err.unwrap().contains("invalid id"));
        assert!(c.get("whisper-turbo").is_some(), "built-in survives a broken user file");

        let (_, err) = Catalog::load_with(&dir.join("fehlt.toml"));
        assert!(err.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
