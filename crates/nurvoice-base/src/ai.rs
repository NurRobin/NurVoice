//! AI titles and summaries: the settings, the default prompts, the provider
//! suggestions for the setup assistant and the schema every answer has to
//! pass. Pure data; the HTTP clients and the program runner live in the
//! `nurvoice-ai` crate.
//!
//! Opt-in: `AiConfig::default()` is off and names no provider, so a config
//! without an `[ai]` section never reaches anything.
//!
//! ```toml
//! [ai]
//! enabled = true
//! provider = "anthropic"            # "openai", "anthropic" or "program"
//! url = "https://api.anthropic.com"
//! api_key_ref = "anthropic"         # name of the entry in the system keyring, never the key
//! title_model = "claude-haiku-5-5"
//! summary_model = "claude-sonnet-5-5"
//! summary_min_words = 150
//! ```

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::i18n::{tr, trf};

/// Service name of the keyring entries; `api_key_ref` is the user name.
pub const KEYRING_SERVICE: &str = "nurvoice";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// `POST {url}/v1/chat/completions`, models from `GET {url}/v1/models`:
    /// Ollama, LM Studio, OpenRouter, OpenAI, Azure.
    #[serde(rename = "openai")]
    OpenAi,
    /// `POST {url}/v1/messages` with `anthropic-version`, models from
    /// `GET {url}/v1/models`: the Claude API and compatible proxies.
    Anthropic,
    /// A local program: prompt and transcript on stdin, JSON on stdout.
    Program,
}

/// The longest a request to the provider may take, whatever `timeout_secs`
/// says; callers waiting for the daemon's answer wait this long at most.
pub const MAX_TIMEOUT_SECS: u64 = 1800;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AiConfig {
    /// No recording goes to a provider and no program gets one unless this
    /// is true. The settings' connection test (`AiTest`, `AiModels`) runs
    /// before the switch is on, with a test sentence instead of a recording.
    pub enabled: bool,
    /// No default: whoever turns the feature on picks the provider.
    pub provider: Option<ProviderKind>,
    /// Base URL of an HTTP provider, without `/v1`.
    pub url: String,
    /// Name of the API key in the system keyring (service `nurvoice`), never
    /// the key itself. None: the provider needs no key.
    pub api_key_ref: Option<String>,
    /// Program provider: the executable, started without a shell.
    pub command: String,
    /// Its arguments; `{model}` is replaced by the title or summary model.
    pub args: Vec<String>,
    pub title_model: String,
    pub summary_model: String,
    /// What the title should look like; the JSON format is appended.
    pub title_prompt: String,
    /// What the summary should contain; the JSON format is appended.
    pub summary_prompt: String,
    /// Transcripts with fewer words get a title only. 0: always summarize.
    pub summary_min_words: u32,
    /// Per request or program run.
    pub timeout_secs: u64,
    /// Anthropic protocol: `max_tokens` of a request.
    pub max_tokens: u32,
    /// Anthropic protocol: the `anthropic-version` header.
    pub anthropic_version: String,
    /// Run through the GPU queue, after and never alongside a Whisper job.
    /// Unset: HTTP providers on localhost, 127.0.0.1 or ::1 do, programs do not.
    pub gpu_queue: Option<bool>,
}

pub const DEFAULT_TITLE_PROMPT: &str = "You receive the transcript of a voice recording, a memo or a conversation. \
Write a short, fitting title of at most eight words that says what it is about. \
Write it in {language}. \
No quotation marks, no full stop at the end, no lead-in such as \"Memo about\".\n\
Names and terms are spelled like this: {glossary}";

pub const DEFAULT_SUMMARY_PROMPT: &str = "You receive the transcript of a voice recording, a memo or a conversation. \
Summarize it in {language}.\n\
- overview: two to four sentences on what it is about and what was noted or decided.\n\
- action_items: concrete tasks, one short sentence each, with person and date when they are mentioned.\n\
- open_questions: questions that remained open or need to be settled.\n\
Names and terms are spelled like this: {glossary}\n\
Do not invent anything that is not in the transcript. Empty lists are allowed.";

/// What the prompts' placeholders stand for: `{language}` the user's
/// language, `{glossary}` the user's own words (the targets of the
/// replacement table). A line with `{glossary}` is left out when there are none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptContext {
    /// English name of the language the AI writes in ("German").
    pub language: String,
    pub glossary: Vec<String>,
}

impl Default for PromptContext {
    fn default() -> Self {
        Self { language: "the language of the transcript".into(), glossary: Vec::new() }
    }
}

impl PromptContext {
    /// For the user's language code ("de") and own words; repeats and empty
    /// words are dropped, the order is kept.
    pub fn new(language_code: Option<&str>, words: impl IntoIterator<Item = String>) -> Self {
        let mut glossary: Vec<String> = Vec::new();
        for w in words {
            let w = w.trim().to_string();
            if !w.is_empty() && !glossary.contains(&w) {
                glossary.push(w);
            }
        }
        let language = language_code
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(crate::i18n::english_name)
            .unwrap_or_else(|| Self::default().language);
        Self { language, glossary }
    }
}

/// The placeholders a prompt may use, for the hint at the prompt editor.
pub const PROMPT_PLACEHOLDERS: &[&str] = &["{language}", "{glossary}"];

/// `prompt` with its placeholders filled in (see `PromptContext`); prompts
/// without them come out as they are.
pub fn render_prompt(prompt: &str, ctx: &PromptContext) -> String {
    let glossary = ctx.glossary.join(", ");
    prompt
        .lines()
        .filter(|l| !(glossary.is_empty() && l.contains("{glossary}")))
        .map(|l| l.replace("{language}", &ctx.language).replace("{glossary}", &glossary))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Appended to the title prompt, so a custom prompt only describes the title.
pub const TITLE_FORMAT: &str = "Answer with a JSON object in exactly this form and nothing else: {\"title\": \"...\"}";

/// Appended to the summary prompt.
pub const SUMMARY_FORMAT: &str = "Answer with a JSON object in exactly this form and nothing else: \
{\"overview\": \"...\", \"action_items\": [\"...\"], \"open_questions\": [\"...\"]}";

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: None,
            url: String::new(),
            api_key_ref: None,
            command: String::new(),
            args: Vec::new(),
            title_model: String::new(),
            summary_model: String::new(),
            title_prompt: DEFAULT_TITLE_PROMPT.into(),
            summary_prompt: DEFAULT_SUMMARY_PROMPT.into(),
            summary_min_words: 150,
            timeout_secs: 120,
            max_tokens: 4096,
            anthropic_version: "2023-06-01".into(),
            gpu_queue: None,
        }
    }
}

impl AiConfig {
    /// On and complete enough to try; `check` says what is missing.
    pub fn active(&self) -> bool {
        self.enabled && self.check().is_ok()
    }

    /// What is missing or wrong, in words for the settings.
    pub fn check(&self) -> Result<ProviderKind, String> {
        let Some(kind) = self.provider else { return Err(tr("no ai provider set.").into()) };
        match kind {
            ProviderKind::OpenAi | ProviderKind::Anthropic => {
                let u = self.url.trim();
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Err(trf("the url has to start with http:// or https://: {url}", &[("url", &format!("{u:?}"))]));
                }
                if host_of(u).is_empty() {
                    return Err(trf("the url names no host: {url}", &[("url", &format!("{u:?}"))]));
                }
            }
            ProviderKind::Program => {
                if self.command.trim().is_empty() {
                    return Err(tr("no program set.").into());
                }
            }
        }
        if let Some(r) = &self.api_key_ref
            && looks_like_a_key(r)
        {
            return Err(tr("api_key_ref is only the name of the keyring entry, not the key itself.").into());
        }
        if self.title_model.trim().is_empty() && kind != ProviderKind::Program {
            return Err(tr("no model set for the title.").into());
        }
        Ok(kind)
    }

    /// Whether jobs wait for the GPU queue instead of running at once.
    pub fn uses_gpu_queue(&self) -> bool {
        self.gpu_queue.unwrap_or(match self.provider {
            Some(ProviderKind::OpenAi | ProviderKind::Anthropic) => is_local_url(&self.url),
            _ => false,
        })
    }

    /// Summary model, or the title model when none is set.
    pub fn summary_model(&self) -> &str {
        if self.summary_model.trim().is_empty() { &self.title_model } else { &self.summary_model }
    }

    pub fn wants_summary(&self, transcript: &str) -> bool {
        transcript.split_whitespace().count() >= self.summary_min_words as usize
    }
}

/// An API key pasted where only its name belongs.
fn looks_like_a_key(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("sk-") || s.len() > 64 || (s.len() >= 32 && !s.contains([' ', ':', '/', '-', '_', '.']))
}

/// Host part of a URL, lower case, without port and brackets.
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

impl AiConfig {
    /// The provider is another machine reached without TLS: recordings, and
    /// the key if there is one, cross the network readable for everyone on
    /// the way. Allowed (a proxy in the own network), but said out loud.
    pub fn unencrypted(&self) -> bool {
        matches!(self.provider, Some(ProviderKind::OpenAi | ProviderKind::Anthropic))
            && self.url.trim().to_ascii_lowercase().starts_with("http://")
            && !is_local_url(&self.url)
    }
}

/// localhost, 127.0.0.1 or ::1: a model on this machine, which shares the GPU with Whisper.
pub fn is_local_url(url: &str) -> bool {
    matches!(host_of(url).as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// An API key that travels in a request (connection test before saving) and
/// never shows up in a log line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

// ------------------------------------------------------------------ results

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub overview: String,
    pub action_items: Vec<String>,
    pub open_questions: Vec<String>,
}

/// Where the AI notes of a recording stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiStatus {
    /// AI was off when the recording was transcribed; the title is the first words.
    Off,
    /// Waiting for the AI worker (or the GPU queue for a local model).
    Queued,
    Running,
    Done,
    /// The provider failed; the title is the first words, the error is kept.
    Failed,
}

impl AiStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AiStatus::Off => "off",
            AiStatus::Queued => "queued",
            AiStatus::Running => "running",
            AiStatus::Done => "done",
            AiStatus::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Option<AiStatus> {
        Some(match s {
            "off" => AiStatus::Off,
            "queued" => AiStatus::Queued,
            "running" => AiStatus::Running,
            "done" => AiStatus::Done,
            "failed" => AiStatus::Failed,
            _ => return None,
        })
    }
}

/// Answer of a connection test: the title the provider made for a sample text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiTestResult {
    pub title: String,
    pub elapsed_ms: u64,
}

/// Longest title kept; longer ones are cut at a word.
pub const TITLE_MAX_CHARS: usize = 80;

/// Title made from the first words of a transcript: the fallback without AI
/// or after a provider error.
pub fn fallback_title(transcript: &str) -> String {
    const WORDS: usize = 8;
    let words: Vec<&str> = transcript.split_whitespace().collect();
    let mut t = words.iter().take(WORDS).copied().collect::<Vec<_>>().join(" ");
    let cut = words.len() > WORDS;
    t = t.trim_end_matches([',', ';', ':', '.', '-']).to_string();
    let mut t = shorten(&t, TITLE_MAX_CHARS - 1);
    if cut && !t.is_empty() && !t.ends_with('…') {
        t.push('…');
    }
    t
}

/// At most `max` characters, cut at a word boundary with "…".
fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max.saturating_sub(1)).collect();
    let head = match head.rfind(' ') {
        Some(i) if i > max / 2 => &head[..i],
        _ => head.as_str(),
    };
    format!("{}…", head.trim_end_matches([',', ';', ':', '.', '-', ' ']))
}

fn clean_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The JSON object in a model's answer: plain, in a ``` fence, after a
/// `<think>` block, or as the `result` of a `claude -p --output-format json`
/// envelope.
pub fn extract_json(text: &str) -> Result<serde_json::Map<String, Value>, String> {
    let mut text = text.trim().to_string();
    // reasoning models (qwen3, deepseek-r1) think out loud first
    while let (Some(a), Some(b)) = (text.find("<think>"), text.find("</think>")) {
        if b < a {
            break;
        }
        text.replace_range(a..b + "</think>".len(), "");
    }
    let candidates = {
        let mut c = vec![text.trim().to_string()];
        if let Some(start) = text.find("```") {
            let inner = &text[start + 3..];
            let inner = inner.strip_prefix("json").unwrap_or(inner);
            if let Some(end) = inner.find("```") {
                c.push(inner[..end].trim().to_string());
            }
        }
        if let (Some(a), Some(b)) = (text.find('{'), text.rfind('}'))
            && a < b
        {
            c.push(text[a..=b].to_string());
        }
        // a raw line break inside a string is invalid JSON, but small models write it
        let flat: Vec<String> = c.iter().map(|s| s.replace(['\n', '\r', '\t'], " ")).collect();
        c.extend(flat);
        c
    };
    for c in candidates {
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&c) {
            // claude -p --output-format json wraps the answer
            if o.get("type").and_then(Value::as_str) == Some("result")
                && let Some(Value::String(inner)) = o.get("result")
            {
                if o.get("is_error").and_then(Value::as_bool) == Some(true) {
                    return Err(trf("the program reports an error: {error}", &[("error", &shorten(inner, 300))]));
                }
                return extract_json(inner);
            }
            return Ok(o);
        }
    }
    Err(trf("the answer contains no json object: {answer}", &[("answer", &shorten(&clean_line(&text), 200))]))
}

fn string_field(o: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    match o.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(trf("\"{key}\" is not text but {other}", &[("key", &key), ("other", other)])),
        None => Err(trf("\"{key}\" is missing in the answer", &[("key", &key)])),
    }
}

fn string_list(o: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match o.get(key) {
        // models leave an empty list out now and then; that is not worth an error
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| match v {
                Value::String(s) => Ok(clean_line(s)),
                other => Err(trf("\"{key}\" contains something other than text: {other}", &[("key", &key), ("other", other)])),
            })
            .filter(|r| r.as_ref().map_or(true, |s| !s.is_empty()))
            .collect(),
        Some(other) => Err(trf("\"{key}\" is not a list but {other}", &[("key", &key), ("other", other)])),
    }
}

/// Checks a title answer against `{"title": string}` and tidies the title.
pub fn parse_title(answer: &str) -> Result<String, String> {
    let o = extract_json(answer)?;
    let t = clean_line(&string_field(&o, "title")?);
    let t = t.trim_matches(|c: char| matches!(c, '"' | '\'' | '„' | '“' | '”' | '«' | '»')).trim();
    let t = t.strip_suffix('.').unwrap_or(t).trim();
    if t.is_empty() {
        return Err(tr("the title is empty").into());
    }
    Ok(shorten(t, TITLE_MAX_CHARS))
}

/// Checks a summary answer against
/// `{"overview": string, "action_items": [string], "open_questions": [string]}`.
pub fn parse_summary(answer: &str) -> Result<Summary, String> {
    let o = extract_json(answer)?;
    let overview = string_field(&o, "overview")?.trim().to_string();
    if overview.is_empty() {
        return Err(tr("the overview is empty").into());
    }
    Ok(Summary {
        overview,
        action_items: string_list(&o, "action_items")?,
        open_questions: string_list(&o, "open_questions")?,
    })
}

// ------------------------------------------------------------------ presets

/// A starting point for the setup assistant. Every field stays editable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: ProviderKind,
    /// Empty where only the user knows it (a proxy).
    pub url: &'static str,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// Empty: pick from the provider's model list.
    pub title_model: &'static str,
    pub summary_model: &'static str,
    pub needs_key: bool,
}

/// Claude, latest generation: Haiku for titles, Sonnet for summaries
/// (IDs checked against the Claude API model list of 2026-11).
pub const CLAUDE_TITLE_MODEL: &str = "claude-haiku-5-5";
pub const CLAUDE_SUMMARY_MODEL: &str = "claude-sonnet-5-5";

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "claude-api",
        label: "Claude API (Anthropic)",
        provider: ProviderKind::Anthropic,
        url: "https://api.anthropic.com",
        command: "",
        args: &[],
        title_model: CLAUDE_TITLE_MODEL,
        summary_model: CLAUDE_SUMMARY_MODEL,
        needs_key: true,
    },
    Preset {
        id: "anthropic-proxy",
        label: "Anthropic-compatible proxy",
        provider: ProviderKind::Anthropic,
        url: "",
        command: "",
        args: &[],
        title_model: CLAUDE_TITLE_MODEL,
        summary_model: CLAUDE_SUMMARY_MODEL,
        needs_key: true,
    },
    Preset {
        id: "claude-cli",
        label: "Claude Code as a program (claude -p)",
        provider: ProviderKind::Program,
        url: "",
        command: "claude",
        // The transcript is text from outside: whoever speaks in a recording
        // could ask the agent for more than a title. So it gets no tools, no
        // MCP servers and no skills, and keeps no session of it.
        args: &[
            "-p",
            "--output-format",
            "json",
            "--model",
            "{model}",
            "--tools=",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            // only the user's own settings: none of a project or folder it runs in
            "--setting-sources",
            "user",
        ],
        // the CLI's own aliases for the latest Haiku and Sonnet
        title_model: "haiku",
        summary_model: "sonnet",
        needs_key: false,
    },
    Preset {
        id: "codex-cli",
        label: "Codex as a program (codex exec)",
        provider: ProviderKind::Program,
        url: "",
        command: "codex",
        // for the same reason its commands may read but not write, and nothing is kept
        args: &["exec", "--skip-git-repo-check", "--sandbox", "read-only", "--ephemeral", "-"],
        title_model: "",
        summary_model: "",
        needs_key: false,
    },
    Preset {
        id: "ollama",
        label: "Ollama (local)",
        provider: ProviderKind::OpenAi,
        url: "http://localhost:11434",
        command: "",
        args: &[],
        title_model: "",
        summary_model: "",
        needs_key: false,
    },
    Preset {
        id: "lm-studio",
        label: "LM Studio (local)",
        provider: ProviderKind::OpenAi,
        url: "http://localhost:1234",
        command: "",
        args: &[],
        title_model: "",
        summary_model: "",
        needs_key: false,
    },
    Preset {
        id: "openrouter",
        label: "OpenRouter",
        provider: ProviderKind::OpenAi,
        url: "https://openrouter.ai/api",
        command: "",
        args: &[],
        title_model: "",
        summary_model: "",
        needs_key: true,
    },
    Preset {
        id: "openai",
        label: "OpenAI",
        provider: ProviderKind::OpenAi,
        url: "https://api.openai.com",
        command: "",
        args: &[],
        title_model: "",
        summary_model: "",
        needs_key: true,
    },
];

impl Preset {
    /// `label` in the interface language.
    pub fn shown_label(&self) -> &'static str {
        match self.id {
            "claude-api" => tr("Claude API (Anthropic)"),
            "anthropic-proxy" => tr("Anthropic-compatible proxy"),
            "claude-cli" => tr("Claude Code as a program (claude -p)"),
            "codex-cli" => tr("Codex as a program (codex exec)"),
            "ollama" => tr("Ollama (local)"),
            "lm-studio" => tr("LM Studio (local)"),
            _ => self.label,
        }
    }

    /// A config with this preset filled in and the default prompts; still off.
    pub fn config(&self) -> AiConfig {
        AiConfig {
            provider: Some(self.provider),
            url: self.url.into(),
            command: self.command.into(),
            args: self.args.iter().map(|s| s.to_string()).collect(),
            title_model: self.title_model.into(),
            summary_model: self.summary_model.into(),
            api_key_ref: self.needs_key.then(|| self.id.to_string()),
            ..AiConfig::default()
        }
    }
}

/// Title and summary model for a provider whose model list is `available`:
/// for Claude the latest Haiku and Sonnet it offers (exact IDs first, else the
/// newest name containing "haiku" or "sonnet"), otherwise nothing.
pub fn suggest_models(available: &[String]) -> (Option<String>, Option<String>) {
    let pick = |exact: &str, family: &str| {
        if available.iter().any(|m| m == exact) {
            return Some(exact.to_string());
        }
        let mut fam: Vec<&String> = available.iter().filter(|m| m.to_ascii_lowercase().contains(family)).collect();
        // claude-haiku-5-5 > claude-haiku-4-5 > claude-3-5-haiku: digits compare as text
        fam.sort_by_key(|m| std::cmp::Reverse(version_key(m)));
        fam.first().map(|s| s.to_string())
    };
    (pick(CLAUDE_TITLE_MODEL, "haiku"), pick(CLAUDE_SUMMARY_MODEL, "sonnet"))
}

/// Numbers in a model name in order, for "newest first" (dated snapshots last).
fn version_key(name: &str) -> (Vec<u32>, bool) {
    let nums: Vec<u32> = name
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty() && s.len() < 8)
        .filter_map(|s| s.parse().ok())
        .collect();
    let undated = !name.split(|c: char| !c.is_ascii_digit()).any(|s| s.len() == 8);
    (nums, undated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_missing_section_are_off_without_provider() {
        let c = AiConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.provider, None);
        assert!(!c.active());
        let c: AiConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, AiConfig::default());
        // switched on but no provider: still nothing to reach
        let c = AiConfig { enabled: true, ..Default::default() };
        assert!(!c.active());
        assert_eq!(c.check().unwrap_err(), "no ai provider set.");
    }

    #[test]
    fn only_another_machine_without_tls_counts_as_unencrypted() {
        let with = |url: &str, provider| AiConfig { provider, url: url.into(), ..AiConfig::default() };
        assert!(with("http://proxy.example:8080", Some(ProviderKind::OpenAi)).unencrypted());
        assert!(with(" HTTP://192.0.2.7/v1", Some(ProviderKind::Anthropic)).unencrypted());
        assert!(!with("https://proxy.example", Some(ProviderKind::OpenAi)).unencrypted());
        assert!(!with("http://localhost:11434", Some(ProviderKind::OpenAi)).unencrypted());
        assert!(!with("http://127.0.0.1:8080", Some(ProviderKind::OpenAi)).unencrypted());
        assert!(!with("http://proxy.example", Some(ProviderKind::Program)).unencrypted());
        assert!(!with("http://proxy.example", None).unencrypted());
    }

    /// The agents behind the program presets read text from outside; they
    /// must not come with their tools.
    #[test]
    fn the_program_presets_start_their_agents_without_tools() {
        let args = |id: &str| PRESETS.iter().find(|p| p.id == id).unwrap().args;
        for a in ["--tools=", "--strict-mcp-config", "--disable-slash-commands"] {
            assert!(args("claude-cli").contains(&a), "{a}");
        }
        // no hooks or instructions from the folder it runs in
        assert!(args("claude-cli").windows(2).any(|w| w == ["--setting-sources", "user"]));
        assert!(args("codex-cli").windows(2).any(|w| w == ["--sandbox", "read-only"]));
    }

    #[test]
    fn check_names_what_is_missing() {
        let mut c = PRESETS.iter().find(|p| p.id == "claude-api").unwrap().config();
        c.enabled = true;
        assert!(c.active());
        c.url = "api.anthropic.com".into();
        assert!(c.check().unwrap_err().contains("http"));
        let mut c = PRESETS.iter().find(|p| p.id == "claude-cli").unwrap().config();
        c.enabled = true;
        assert_eq!(c.check(), Ok(ProviderKind::Program));
        c.command = " ".into();
        assert!(c.check().is_err());
        let mut c = PRESETS[0].config();
        c.api_key_ref = Some("sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789".into());
        assert!(c.check().unwrap_err().contains("keyring"), "a pasted key is refused");
    }

    #[test]
    fn prompt_placeholders_are_filled_in() {
        let ctx = PromptContext::new(Some("de"), ["Quillon".to_string(), " Northwind ".into(), "Quillon".into(), "".into()]);
        assert_eq!(ctx.glossary, ["Quillon", "Northwind"]);
        let t = render_prompt(DEFAULT_TITLE_PROMPT, &ctx);
        assert!(t.contains("Write it in German."), "{t}");
        assert!(t.ends_with("Names and terms are spelled like this: Quillon, Northwind"), "{t}");
        assert!(!t.contains('{'), "{t}");
        let s = render_prompt(DEFAULT_SUMMARY_PROMPT, &ctx);
        assert!(s.contains("Summarize it in German.") && s.contains("Quillon, Northwind\nDo not invent"), "{s}");
        // no own words: the glossary line goes, nothing else
        let bare = PromptContext::new(Some("fr"), Vec::new());
        let s = render_prompt(DEFAULT_SUMMARY_PROMPT, &bare);
        assert!(s.contains("Summarize it in French.") && !s.contains("spelled") && !s.contains('{'), "{s}");
        assert_eq!(s.lines().count(), DEFAULT_SUMMARY_PROMPT.lines().count() - 1);
        // unknown language: the transcript's
        let t = render_prompt("In {language}: {glossary}", &PromptContext::new(None, ["X".to_string()]));
        assert_eq!(t, "In the language of the transcript: X");
        // own prompts without placeholders stay as they are
        assert_eq!(render_prompt("Kurz.\nZweite Zeile.", &ctx), "Kurz.\nZweite Zeile.");
        for p in PROMPT_PLACEHOLDERS {
            assert!(DEFAULT_SUMMARY_PROMPT.contains(p) && DEFAULT_TITLE_PROMPT.contains(p), "{p}");
        }
    }

    #[test]
    fn local_hosts() {
        for u in ["http://localhost:11434", "http://127.0.0.1:1234/v1", "http://[::1]:8080", "http://user:pw@LOCALHOST/"] {
            assert!(is_local_url(u), "{u}");
        }
        for u in ["https://api.anthropic.com", "http://192.0.2.5:11434", "http://localhost.example.com", "https://openrouter.ai/api"] {
            assert!(!is_local_url(u), "{u}");
        }
        let mut c = PRESETS.iter().find(|p| p.id == "ollama").unwrap().config();
        assert!(c.uses_gpu_queue());
        c.gpu_queue = Some(false);
        assert!(!c.uses_gpu_queue());
        assert!(!PRESETS[0].config().uses_gpu_queue());
        assert!(!PRESETS.iter().find(|p| p.id == "claude-cli").unwrap().config().uses_gpu_queue());
    }

    #[test]
    fn titles_are_checked_and_tidied() {
        assert_eq!(parse_title(r#"{"title": "Release am Freitag"}"#).unwrap(), "Release am Freitag");
        assert_eq!(parse_title("```json\n{\"title\": \"„Neues Feature-Flag.“\"}\n```").unwrap(), "Neues Feature-Flag");
        assert_eq!(parse_title("<think>{\"x\":1} hmm</think>\n{\"title\":\"Termin  mit\nMaria\"}").unwrap(), "Termin mit Maria");
        assert_eq!(parse_title("Klar! Hier: {\"title\": \"Budget\"} Viel Erfolg").unwrap(), "Budget");
        assert!(parse_title(r#"{"title": ""}"#).is_err());
        assert!(parse_title(r#"{"title": 3}"#).unwrap_err().contains("not text"));
        assert!(parse_title(r#"{"name": "x"}"#).unwrap_err().contains("missing"));
        assert!(parse_title("Release am Freitag").unwrap_err().contains("no json"));
        let long = format!(r#"{{"title": "{}"}}"#, "Wort ".repeat(40));
        let t = parse_title(&long).unwrap();
        assert!(t.chars().count() <= TITLE_MAX_CHARS && t.ends_with('…'), "{t}");
    }

    #[test]
    fn claude_cli_envelope_is_unwrapped() {
        let env = r#"{"type":"result","subtype":"success","is_error":false,"result":"```json\n{\"title\": \"Umzug planen\"}\n```","session_id":"x"}"#;
        assert_eq!(parse_title(env).unwrap(), "Umzug planen");
        let err = r#"{"type":"result","is_error":true,"result":"Credit balance is too low"}"#;
        assert!(parse_title(err).unwrap_err().contains("Credit balance"));
    }

    #[test]
    fn summaries_are_checked() {
        let s = parse_summary(r#"{"overview":"Es geht um den Release.","action_items":["Alex baut","  "],"open_questions":[]}"#).unwrap();
        assert_eq!(s.overview, "Es geht um den Release.");
        assert_eq!(s.action_items, ["Alex baut"]);
        assert!(s.open_questions.is_empty());
        let s = parse_summary(r#"{"overview":"x"}"#).unwrap();
        assert!(s.action_items.is_empty());
        assert!(parse_summary(r#"{"overview":"x","action_items":"Alex baut"}"#).unwrap_err().contains("not a list"));
        assert!(parse_summary(r#"{"overview":"x","action_items":[{"a":1}]}"#).is_err());
        assert!(parse_summary(r#"{"overview":"  "}"#).is_err());
        assert!(parse_summary(r#"{"title":"x"}"#).is_err());
    }

    #[test]
    fn fallback_titles_are_the_first_words() {
        assert_eq!(fallback_title("Hallo Welt."), "Hallo Welt");
        assert_eq!(
            fallback_title("Wir müssen morgen das neue Feature-Flag für den Login ausrollen und testen"),
            "Wir müssen morgen das neue Feature-Flag für den…"
        );
        assert_eq!(fallback_title("   "), "");
        let t = fallback_title(&"Donaudampfschifffahrtsgesellschaftskapitän ".repeat(8));
        assert!(t.chars().count() <= TITLE_MAX_CHARS, "{t}");
    }

    #[test]
    fn summary_threshold_counts_words() {
        let c = AiConfig { summary_min_words: 3, ..Default::default() };
        assert!(!c.wants_summary("eins zwei"));
        assert!(c.wants_summary("eins zwei drei"));
        assert!(AiConfig { summary_min_words: 0, ..Default::default() }.wants_summary(""));
    }

    #[test]
    fn secrets_stay_out_of_debug_output() {
        let s = Secret("sk-ant-geheim".into());
        assert_eq!(format!("{s:?}"), "Secret(***)");
        assert_eq!(serde_json::to_string(&s).unwrap(), "\"sk-ant-geheim\"");
    }

    #[test]
    fn claude_suggestions() {
        let p = PRESETS.iter().find(|p| p.id == "claude-api").unwrap();
        assert_eq!((p.title_model, p.summary_model), ("claude-haiku-5-5", "claude-sonnet-5-5"));
        let models: Vec<String> =
            ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-haiku-4-5"].map(String::from).to_vec();
        assert_eq!(suggest_models(&models), (Some("claude-haiku-5-5".into()), Some("claude-sonnet-5-5".into())));
        // a proxy with its own names
        let models: Vec<String> = ["claude-3-5-haiku-20241022", "claude-haiku-4-5", "claude-sonnet-4-6", "gpt-5"].map(String::from).to_vec();
        assert_eq!(suggest_models(&models), (Some("claude-haiku-4-5".into()), Some("claude-sonnet-4-6".into())));
        assert_eq!(suggest_models(&["llama3.2".to_string()]), (None, None));
    }
}
