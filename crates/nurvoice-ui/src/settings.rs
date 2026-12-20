//! Settings: reads and writes the config file (`nurvoice_base::paths`) with
//! toml_edit, so comments and order stay as they are. Everything the daemon
//! knows (microphones, GPU, whether it records) comes over its IPC socket
//! (`dienst`); start, stop and autostart go through `ServiceControl`.
//! Defaults mirror nurvoice_config::Config.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::LazyLock;

use nurvoice_base::ai::{AiConfig, DEFAULT_SUMMARY_PROMPT, DEFAULT_TITLE_PROMPT, ProviderKind};
use nurvoice_base::chord::PRESET_STANDARD;
use nurvoice_base::i18n::tr;
use nurvoice_base::ports::{GpuVendor, ServiceControl};
use nurvoice_config::{read_text as read, replace_existing};
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::dienst::DIENST;

pub use nurvoice_base::paths::config_file as config_path;
pub use nurvoice_platform::keylabels::keycaps;

/// The tables of `[[a.b]]` or `b = [{..}]`, whichever the file uses.
fn entries(i: Option<&Item>) -> Vec<toml_edit::Table> {
    match i {
        Some(Item::ArrayOfTables(a)) => a.iter().cloned().collect(),
        Some(i) => i
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_inline_table()).map(|t| t.clone().into_table()).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// The `url` of each entry (webhooks, ntfy topics).
fn urls(i: Option<&Item>) -> Vec<String> {
    entries(i)
        .iter()
        .filter_map(|t| t.get("url").and_then(Item::as_str))
        .filter(|u| !u.trim().is_empty())
        .map(str::to_string)
        .collect()
}

/// The parts of `[node]` that decide what leaves the computer.
#[derive(Debug, Default, PartialEq)]
pub struct Knoten {
    pub iroh: bool,
    /// Own iroh relays; empty: iroh's public ones; `["none"]`: no relay.
    pub relays: Vec<String>,
    pub relay_fallback: bool,
    /// `notify.connect_url`.
    pub connect: Option<String>,
    /// The Connect bridge is on (`bridge`, on whenever `connect` is set).
    pub bridge: bool,
    /// Other nodes this one syncs with.
    pub peers: usize,
    /// Webhook and ntfy URLs.
    pub hooks: Vec<String>,
}

#[derive(Clone)]
pub struct Settings {
    doc: DocumentMut,
    /// Last load or successful save, not the most recent attempted save.
    base: DocumentMut,
    invalid_key: Option<String>,
}

/// Recheck after confirmation: the watcher may not have reported an
/// external repair yet. Never reset a valid file from the error page.
pub fn reset_invalid(path: &Path) -> io::Result<()> {
    match std::fs::read_to_string(path) {
        Ok(text) if nurvoice_config::Config::parse(&text).is_ok() => return Err(conflict("config.toml")),
        Err(e) if !matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData) => return Err(e),
        _ => {}
    }
    nurvoice_ipc::reset_config(path)
}

fn conflict(key: &str) -> io::Error {
    io::Error::other(format!("{}: {key}", tr("config.toml changed elsewhere")))
}

/// Compare values, not spelling, key order or comments. Arrays (including
/// arrays of tables) are one field; changing the list on both sides conflicts.
fn fields(doc: &DocumentMut) -> io::Result<BTreeMap<Vec<String>, toml::Value>> {
    fn collect(path: &mut Vec<String>, table: toml::Table, out: &mut BTreeMap<Vec<String>, toml::Value>) {
        for (k, v) in table {
            path.push(k);
            if let toml::Value::Table(t) = v {
                collect(path, t, out);
            } else {
                out.insert(path.clone(), v);
            }
            path.pop();
        }
    }
    let mut out = BTreeMap::new();
    collect(&mut Vec::new(), toml::from_str(&doc.to_string()).map_err(io::Error::other)?, &mut out);
    Ok(out)
}

/// Keep the spelling, comments and order of untouched entries, including
/// formatting changes made on disk while the editor was open.
fn preserve_rules(original: Option<&Item>, edited: &mut Item) {
    let Some(tables) = edited.as_array_of_tables_mut() else { return };
    let mut existing = entries(original);
    for t in tables.iter_mut() {
        let same = |old: &Table| ["from", "to"].iter().all(|k| old.get(k).and_then(Item::as_str) == t.get(k).and_then(Item::as_str));
        if let Some(i) = existing.iter().position(same) {
            *t = existing.remove(i);
        }
    }
}

fn merge(base: &DocumentMut, draft: &DocumentMut, file: &mut DocumentMut) -> io::Result<()> {
    let old = fields(base)?;
    let edited = fields(draft)?;
    let disk = fields(file)?;
    for path in old.keys().chain(edited.keys().filter(|k| !old.contains_key(*k))) {
        let (before, after, current) = (old.get(path), edited.get(path), disk.get(path));
        if before == after || current == after {
            continue;
        }
        if current != before {
            return Err(conflict(&path.join(".")));
        }
        let (key, parents) = path.split_last().unwrap();
        let mut table: &mut dyn toml_edit::TableLike = file.as_table_mut();
        for name in parents {
            if !table.contains_key(name) {
                table.insert(name, toml_edit::table());
            }
            table = table.get_mut(name).and_then(Item::as_table_like_mut).ok_or_else(|| conflict(name))?;
        }
        if after.is_none() {
            table.remove(key);
            continue;
        }
        let mut item = path.iter().fold(draft.as_item(), |item, k| &item[k.as_str()]).clone();
        if let Some(slot) = table.get_mut(key) {
            if key == "replacements" {
                preserve_rules(Some(slot), &mut item);
            }
            if let (Some(old), Some(new)) = (slot.as_value(), item.as_value_mut()) {
                *new.decor_mut() = old.decor().clone();
            }
            *slot = item;
        } else {
            table.insert(key, item);
        }
    }
    Ok(())
}

fn write(p: &Path, expected: &str, text: &str) -> io::Result<()> {
    nurvoice_config::Config::parse(text).map_err(io::Error::other)?;
    let dir = p.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    if read(p)?.as_deref() != Some(expected) {
        return Err(conflict("config.toml"));
    }
    replace_existing(&tmp.into_temp_path(), p)
}

/// A probe may temporarily change the active model. Undo only our own
/// write, never a repair or another editor's subsequent changes.
pub struct ProbeUndo {
    before: String,
    after: String,
}

impl ProbeUndo {
    pub fn restore(self, p: &Path) -> io::Result<()> {
        write(p, &self.after, &self.before)
    }
}

impl Settings {
    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    fn load_from(p: &Path) -> Self {
        let doc = read(p).ok().flatten().and_then(|s| s.parse().ok()).unwrap_or_default();
        Self::new(doc)
    }

    fn new(doc: DocumentMut) -> Self {
        Self { base: doc.clone(), doc, invalid_key: None }
    }

    #[cfg(test)]
    pub fn from_str(text: &str) -> Self {
        Self::new(text.parse().unwrap())
    }

    pub fn save(&mut self) -> io::Result<()> {
        self.save_to(&config_path())
    }

    fn save_to(&mut self, p: &Path) -> io::Result<()> {
        self.commit(p, None).map(drop)
    }

    pub fn save_probe(&mut self, previous: Option<&ProbeUndo>) -> io::Result<ProbeUndo> {
        self.commit(&config_path(), previous)
    }

    fn commit(&mut self, p: &Path, previous: Option<&ProbeUndo>) -> io::Result<ProbeUndo> {
        let result = self.try_commit(p, previous);
        if result.is_err() {
            // Never queue a rejected change for an unrelated later save.
            // Prefer a concurrent repair; otherwise show the last good view.
            let disk = read(p).ok().map(Option::unwrap_or_default).filter(|s| nurvoice_config::Config::parse(s).is_ok());
            *self = Self::new(disk.and_then(|s| s.parse().ok()).unwrap_or_else(|| self.base.clone()));
        }
        result
    }

    fn try_commit(&mut self, p: &Path, previous: Option<&ProbeUndo>) -> io::Result<ProbeUndo> {
        if let Some(key) = &self.invalid_key {
            return Err(io::Error::other(format!("config.toml: unknown field `{key}`")));
        }
        let current = std::fs::read_to_string(p)?;
        if previous.is_some_and(|undo| current != undo.after) {
            return Err(conflict("config.toml"));
        }
        let text = current.as_str();
        nurvoice_config::Config::parse(text).map_err(io::Error::other)?;
        let mut file = text.parse().map_err(|_| io::Error::other(tr("config.toml has an error. fix it first.")))?;
        merge(&self.base, &self.doc, &mut file)?;
        let mut after = file.to_string();
        if text.split_once('\n').is_some_and(|(first, _)| first.ends_with('\r')) {
            after = after.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        write(p, text, &after)?;
        *self = Self::new(file);
        let before = previous.map_or(current, |undo| undo.before.clone());
        Ok(ProbeUndo { before, after })
    }

    fn get(&self, key: &str) -> Option<&toml_edit::Item> {
        self.doc.get(key).filter(|i| !i.is_none())
    }
    pub fn string(&self, key: &str, default: &str) -> String {
        self.get(key).and_then(|i| i.as_str()).unwrap_or(default).to_string()
    }
    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(|i| i.as_bool()).unwrap_or(default)
    }
    pub fn int(&self, key: &str, default: i64) -> i64 {
        self.get(key).and_then(|i| i.as_integer()).unwrap_or(default)
    }

    pub fn hotkey_snippet(&self) -> String {
        self.string("hotkey_snippet", PRESET_STANDARD.snippet)
    }
    pub fn hotkey_memo(&self) -> String {
        self.string("hotkey_memo", PRESET_STANDARD.memo)
    }
    /// "" when the gespräch has no shortcut.
    pub fn hotkey_meeting(&self) -> String {
        self.string("hotkey_meeting", PRESET_STANDARD.meeting)
    }
    pub fn snippet_paste(&self) -> bool {
        self.bool("snippet_paste", true)
    }
    pub fn memo_clipboard(&self) -> bool {
        self.bool("memo_clipboard", true)
    }
    pub fn paste_keys(&self) -> String {
        self.string("paste_keys", "ctrl+v")
    }
    pub fn memo_now_max_secs(&self) -> i64 {
        self.int("memo_now_max_secs", self.int("note_now_max_secs", 180))
    }
    /// `language` as written: a code, "auto", or `None` for the system language.
    pub fn language(&self) -> Option<String> {
        self.get("language").and_then(|i| i.as_str()).map(str::to_string)
    }
    /// `ui_language` as written ("system", "en", "de" …); `None` when unset.
    pub fn ui_language(&self) -> Option<String> {
        self.get("ui_language").and_then(|i| i.as_str()).map(str::to_string)
    }
    /// The interface language as a code, as the daemon resolves it.
    pub fn ui_language_code(&self) -> String {
        nurvoice_base::i18n::resolve(
            self.ui_language().as_deref(),
            self.language().as_deref(),
            nurvoice_platform::locale::system_language().as_deref(),
        )
    }
    /// For a config from before the interface had a language choice: the
    /// `ui_language` it keeps (German when it recognizes German), or `None`
    /// when nothing has to be written.
    pub fn ui_language_to_write(&self) -> Option<&'static str> {
        if self.doc_has("ui_language") {
            return None;
        }
        nurvoice_base::i18n::legacy(self.language().as_deref())
    }
    pub fn model(&self) -> String {
        self.string("model", &nurvoice_base::paths::default_model().to_string_lossy())
    }
    pub fn mic(&self) -> String {
        self.string("mic", "")
    }
    pub fn gpu_min_free_vram_mb(&self) -> i64 {
        self.int("gpu_min_free_vram_mb", 2560)
    }
    pub fn mic_gain_db(&self) -> f64 {
        self.get("mic_gain_db").and_then(|i| i.as_float().or_else(|| i.as_integer().map(|n| n as f64))).unwrap_or(0.0)
    }
    pub fn mic_denoise(&self) -> bool {
        self.bool("mic_denoise", false)
    }
    pub fn overlay(&self) -> bool {
        self.bool("overlay", true)
    }
    /// The daemon's symbol in the notification area or system tray.
    pub fn tray(&self) -> bool {
        self.bool("tray", true)
    }
    pub fn notify(&self) -> bool {
        self.bool("notify", true)
    }
    /// Whisper through Vulkan; set only after the self-test passed.
    pub fn vulkan(&self) -> bool {
        self.bool("vulkan", false)
    }
    /// The ONNX models on the graphics card; set only after the self-test found it faster.
    pub fn onnx_gpu(&self) -> bool {
        self.bool("onnx_gpu", false)
    }
    pub fn sounds(&self) -> bool {
        self.bool("sounds", true)
    }
    pub fn sound_volume(&self) -> nurvoice_base::sound::Volume {
        nurvoice_base::sound::Volume::from_name(&self.string("sound_volume", "low"))
    }

    /// The service reads this file strictly and refuses a key it does not
    /// know (`nurvoice_base::config_keys`), so the settings never write one,
    /// in a release build either: the write is left out and reported.
    fn writes(&mut self, key: &str) -> bool {
        let known = nurvoice_base::config_keys::known(key);
        if !known {
            self.invalid_key = Some(key.to_owned());
        }
        known
    }
    pub fn set_str(&mut self, key: &str, v: &str) {
        if self.writes(key) {
            self.doc[key] = value(v);
        }
    }
    pub fn set_bool(&mut self, key: &str, v: bool) {
        if self.writes(key) {
            self.doc[key] = value(v);
        }
    }
    pub fn set_int(&mut self, key: &str, v: i64) {
        if self.writes(key) {
            self.doc[key] = value(v);
        }
    }
    pub fn set_float(&mut self, key: &str, v: f64) {
        if self.writes(key) {
            self.doc[key] = value(v);
        }
    }
    /// What `[node]` sends out, as the daemon reads it; `None` while the
    /// node is off (then it opens no port and binds no iroh endpoint).
    pub fn knoten(&self) -> Option<Knoten> {
        let t = self.doc.get("node").and_then(Item::as_table_like)?;
        let flag = |k: &str, d: bool| t.get(k).and_then(Item::as_bool).unwrap_or(d);
        if !flag("enabled", false) {
            return None;
        }
        let notify = t.get("notify").and_then(Item::as_table_like);
        let connect = notify
            .and_then(|n| n.get("connect_url"))
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string);
        let mut hooks = urls(notify.and_then(|n| n.get("webhooks")));
        hooks.extend(urls(notify.and_then(|n| n.get("ntfy"))));
        let relays = t
            .get("relays")
            .and_then(Item::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect())
            .unwrap_or_default();
        Some(Knoten {
            iroh: flag("iroh", false),
            relays,
            relay_fallback: flag("relay_fallback", true),
            bridge: connect.is_some() && t.get("bridge").and_then(Item::as_bool).unwrap_or(true),
            connect,
            peers: entries(t.get("peers")).len(),
            hooks,
        })
    }

    /// Switches the node API (`[node] enabled`); the rest of `[node]` stays.
    pub fn set_node_enabled(&mut self, on: bool) {
        if !self.doc.get("node").is_some_and(Item::is_table_like) {
            self.doc["node"] = toml_edit::table();
        }
        self.doc["node"]["enabled"] = value(on);
    }

    /// The `[ai]` section; off and without a provider when it is missing or
    /// broken, as the daemon reads it.
    pub fn ai(&self) -> AiConfig {
        let Some(t) = self.doc.get("ai").and_then(Item::as_table_like) else { return AiConfig::default() };
        toml::from_str(&Self::als_dokument(t)).unwrap_or_default()
    }

    fn als_dokument(t: &dyn toml_edit::TableLike) -> String {
        let mut d = DocumentMut::new();
        for (k, v) in t.iter() {
            d[k] = v.clone();
        }
        d.to_string()
    }

    /// Writes the fields the settings edit into `[ai]`. The key itself never
    /// goes here, only `api_key_ref`, the name of its keyring entry. Default
    /// prompts are left out, so better defaults in a later version reach
    /// everyone who never changed them; keys the settings do not show
    /// (timeout_secs, max_tokens, anthropic_version, gpu_queue) stay as they are.
    pub fn set_ai(&mut self, c: &AiConfig) {
        if !self.doc.get("ai").is_some_and(Item::is_table) {
            let table = self.doc.remove("ai").and_then(|i| i.into_table().ok()).unwrap_or_default();
            self.doc["ai"] = Item::Table(table);
        }
        let t = self.doc["ai"].as_table_mut().expect("made a table above");
        let text = |t: &mut Table, k: &str, v: &str, weg: bool| {
            if weg { t.remove(k); } else { t[k] = value(v); }
        };
        t["enabled"] = value(c.enabled);
        match c.provider {
            Some(p) => t["provider"] = value(match p {
                ProviderKind::OpenAi => "openai",
                ProviderKind::Anthropic => "anthropic",
                ProviderKind::Program => "program",
            }),
            None => {
                t.remove("provider");
            }
        }
        text(t, "url", c.url.trim(), c.url.trim().is_empty());
        text(t, "command", c.command.trim(), c.command.trim().is_empty());
        if c.args.is_empty() {
            t.remove("args");
        } else {
            t["args"] = value(c.args.iter().map(String::as_str).collect::<Array>());
        }
        let r = c.api_key_ref.as_deref().map(str::trim).unwrap_or("");
        text(t, "api_key_ref", r, r.is_empty());
        text(t, "title_model", c.title_model.trim(), c.title_model.trim().is_empty());
        text(t, "summary_model", c.summary_model.trim(), c.summary_model.trim().is_empty());
        text(t, "title_prompt", &c.title_prompt, c.title_prompt.trim() == DEFAULT_TITLE_PROMPT || c.title_prompt.trim().is_empty());
        text(t, "summary_prompt", &c.summary_prompt, c.summary_prompt.trim() == DEFAULT_SUMMARY_PROMPT || c.summary_prompt.trim().is_empty());
        t["summary_min_words"] = value(i64::from(c.summary_min_words));
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        self.doc.to_string()
    }

    /// Takes over `key` from `other` as it is there, or removes it here
    /// when `other` does not have it.
    pub fn uebernehmen(&mut self, other: &Settings, key: &str) {
        if !self.writes(key) {
            return;
        }
        match other.get(key) {
            Some(i) => self.doc[key] = i.clone(),
            None => {
                self.doc.remove(key);
            }
        }
    }

    pub fn doc_has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
    pub fn remove(&mut self, key: &str) {
        if matches!(key, "min_short_ms" | "note_now_max_secs") || self.writes(key) {
            self.doc.remove(key);
        }
    }

    /// The replacement table, `[[replacements]]` with `from` and `to`.
    pub fn replacements(&self) -> Vec<(String, String)> {
        entries(self.get("replacements")).iter()
            .filter_map(|t| {
                let from = t.get("from")?.as_str()?.to_string();
                Some((from, t.get("to").and_then(Item::as_str).unwrap_or("").to_string()))
            })
            .collect()
    }

    /// Writes the table; an empty one removes the key.
    pub fn set_replacements(&mut self, rules: &[(String, String)]) {
        if rules.is_empty() {
            return self.remove("replacements");
        }
        let mut tables = toml_edit::ArrayOfTables::new();
        for (from, to) in rules {
            let mut t = Table::new();
            t["from"] = value(from.as_str());
            t["to"] = value(to.as_str());
            tables.push(t);
        }
        let mut item = Item::ArrayOfTables(tables);
        preserve_rules(self.get("replacements"), &mut item);
        self.doc["replacements"] = item;
    }
}

/// Name of the copy `migrate_ui_language` leaves next to the config.
pub const BACKUP_BEFORE_UI_LANGUAGE: &str = "config.toml.before-ui-language";

/// Writes `ui_language` into a config from before the choice existed, so it
/// keeps the interface it had (see `Settings::ui_language_to_write`). The
/// file is copied to `BACKUP_BEFORE_UI_LANGUAGE` first; an older copy is
/// kept. Returns the backup when something was written.
pub fn migrate_ui_language() -> std::io::Result<Option<std::path::PathBuf>> {
    let p = config_path();
    if !p.exists() {
        return Ok(None);
    }
    let mut s = Settings::load();
    let Some(code) = s.ui_language_to_write() else { return Ok(None) };
    let backup = p.with_file_name(BACKUP_BEFORE_UI_LANGUAGE);
    if !backup.exists() {
        std::fs::copy(&p, &backup)?;
    }
    s.set_str("ui_language", code);
    s.save()?;
    Ok(Some(backup))
}

/// The daemon's microphones as (config value, description); empty when it
/// does not answer.
pub fn microphones() -> Vec<(String, String)> {
    DIENST.mikrofone().map(|m| m.into_iter().map(|d| (d.id, d.name)).collect()).unwrap_or_default()
}

/// Who starts and stops the daemon. A UI pointed at a daemon of its own
/// (`NURVOICE_SOCKET` or `NURVOICE_DATA_DIR`, as in tests) never touches the
/// installed service: there "running" means the socket answers, and nothing
/// can be switched.
static STEUERUNG: LazyLock<Box<dyn ServiceControl + Send + Sync>> = LazyLock::new(|| {
    if std::env::var_os("NURVOICE_SOCKET").is_some() || std::env::var_os("NURVOICE_DATA_DIR").is_some() {
        Box::new(EigenerDienst)
    } else {
        nurvoice_platform::service::native()
    }
});

struct EigenerDienst;

impl ServiceControl for EigenerDienst {
    fn active(&self) -> bool {
        DIENST.erreichbar()
    }
    fn enabled(&self) -> bool {
        false
    }
    fn set_enabled(&self, _on: bool) -> bool {
        false
    }
    fn restart(&self) -> bool {
        false
    }
}

pub fn service_active() -> bool {
    STEUERUNG.active()
}
pub fn service_enabled() -> bool {
    STEUERUNG.enabled()
}
pub fn set_service_enabled(on: bool) -> bool {
    STEUERUNG.set_enabled(on)
}
pub fn restart_service() -> bool {
    STEUERUNG.restart()
}

/// True while the service records; a restart then would cut the recording.
pub fn service_busy() -> bool {
    DIENST.status().is_ok_and(|s| s.recording())
}

/// The graphics card nurvoiced watches: name, total and free VRAM in MiB.
#[derive(Clone)]
pub struct Gpu {
    pub name: String,
    pub total_mb: i64,
    pub free_mb: Option<i64>,
    pub vendor: GpuVendor,
    /// Builds of the transcription child next to the daemon ("cpu", "cuda",
    /// "vulkan"); empty when the daemon did not answer.
    pub asr_variants: Vec<String>,
}

impl Gpu {
    /// Memory of the card if the transcription can use it: an NVIDIA card
    /// through CUDA, an AMD or Intel card (or NVIDIA without the CUDA build)
    /// only with Vulkan switched on. `None`: the speech model runs on the processor.
    pub fn nutzbar_mb(&self, vulkan: bool) -> Option<i64> {
        match self.vendor {
            GpuVendor::Nvidia if self.nur_vulkan() && !vulkan => None,
            GpuVendor::Nvidia => Some(self.total_mb),
            GpuVendor::Amd | GpuVendor::Intel if vulkan && self.total_mb > 0 => Some(self.total_mb),
            _ => None,
        }
    }

    /// Whether the settings may offer Vulkan: the Vulkan build of the child
    /// installed, and an AMD or Intel card or an NVIDIA card without the CUDA build.
    pub fn vulkan_moeglich(&self) -> bool {
        matches!(self.vendor, GpuVendor::Amd | GpuVendor::Intel) && self.hat("vulkan") || self.nur_vulkan()
    }

    /// An NVIDIA card whose only GPU build is Vulkan (the Windows setup).
    fn nur_vulkan(&self) -> bool {
        self.vendor == GpuVendor::Nvidia && self.hat("vulkan") && !self.hat("cuda")
    }

    fn hat(&self, variant: &str) -> bool {
        self.asr_variants.iter().any(|v| v == variant)
    }

    /// Whether the ONNX models could run on this card: NVIDIA with the CUDA build installed.
    pub fn cuda_moeglich(&self) -> bool {
        self.vendor == GpuVendor::Nvidia && self.asr_variants.iter().any(|v| v == "cuda")
    }
}

/// What the daemon reports (NVML, else sysfs for AMD and Intel). When it does
/// not run, the card from sysfs, without a free figure.
pub fn gpu() -> Option<Gpu> {
    if let Ok(Some(g)) = DIENST.gpu() {
        return Some(Gpu {
            name: g.name,
            total_mb: g.vram_total_mb as i64,
            free_mb: g.vram_free_mb.map(|f| f as i64),
            vendor: g.vendor,
            asr_variants: g.asr_variants,
        });
    }
    #[cfg(target_os = "linux")]
    if let Some(c) = nurvoice_platform::drm::card() {
        return Some(Gpu { name: c.name, total_mb: c.vram_total_mb as i64, free_mb: None, vendor: c.vendor, asr_variants: vec![] });
    }
    None
}

/// Working memory the Whisper worker needs on top of the model file at its
/// peak (turbo q8_0: 0,8 GB file, about 1,3 GB peak).
pub const WHISPER_EXTRA_MB: i64 = 450;

/// What the Whisper worker roughly needs at its peak: the model file plus
/// working memory.
pub fn whisper_need_mb(model: &str) -> i64 {
    let file = std::fs::metadata(model).map(|m| m.len() as i64 / (1024 * 1024)).unwrap_or(900);
    file + WHISPER_EXTRA_MB
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_card_the_transcription_uses_counts() {
        let card = |vendor, variants: &[&str]| Gpu {
            name: "x".into(),
            total_mb: 8192,
            free_mb: None,
            vendor,
            asr_variants: variants.iter().map(|v| v.to_string()).collect(),
        };
        assert_eq!(card(GpuVendor::Nvidia, &[]).nutzbar_mb(false), Some(8192));
        assert_eq!(card(GpuVendor::Amd, &["cpu", "vulkan"]).nutzbar_mb(false), None, "AMD without Vulkan: processor");
        assert_eq!(card(GpuVendor::Amd, &["cpu", "vulkan"]).nutzbar_mb(true), Some(8192));
        assert_eq!(Gpu { total_mb: 0, ..card(GpuVendor::Intel, &[]) }.nutzbar_mb(true), None, "shared memory: no figure to fit");
        assert!(card(GpuVendor::Intel, &["cpu", "vulkan"]).vulkan_moeglich());
        assert!(!card(GpuVendor::Amd, &["cpu"]).vulkan_moeglich(), "Vulkan build not installed");
        assert!(!card(GpuVendor::Nvidia, &["cuda", "vulkan"]).vulkan_moeglich(), "NVIDIA uses CUDA");
        assert!(card(GpuVendor::Nvidia, &["vulkan"]).vulkan_moeglich(), "NVIDIA without the CUDA build: Vulkan");
        assert_eq!(card(GpuVendor::Nvidia, &["vulkan"]).nutzbar_mb(false), None, "until Vulkan is on: processor");
        assert_eq!(card(GpuVendor::Nvidia, &["vulkan"]).nutzbar_mb(true), Some(8192));
        assert_eq!(card(GpuVendor::Nvidia, &[]).nutzbar_mb(false), Some(8192), "builds unknown: as before");
    }

    /// The service refuses a key it does not know: what the app writes into
    /// config.toml for itself must be on the list it checks against.
    #[test]
    fn the_keys_the_app_writes_for_itself_are_known_to_the_service() {
        for key in [
            crate::assistent::MERKER,
            crate::update::SCHLUESSEL,
            crate::update::AUTO,
            crate::update::KANAL,
            crate::update::URL_SCHLUESSEL,
            crate::gespraech::EINWILLIGUNG,
            crate::VORFUEHRUNG_GESEHEN,
            crate::VULKAN_PROBIERT,
        ] {
            assert!(nurvoice_base::config_keys::APP.contains(&key), "{key}");
        }
        assert_eq!(nurvoice_base::config_keys::APP.len(), 8, "a new key of the app goes on the list and into this test");
    }

    #[test]
    fn a_key_the_service_would_refuse_is_not_written() {
        let mut s = Settings::from_str("sounds = false\n");
        s.set_bool("souunds", true);
        s.set_str("souunds", "x");
        s.set_int("souunds", 1);
        s.set_float("souunds", 1.0);
        s.uebernehmen(&Settings::from_str("souunds = 1\n"), "souunds");
        assert_eq!(s.text(), "sounds = false\n", "whatever the build profile");
        s.set_bool("sounds", true);
        assert_eq!(s.text(), "sounds = true\n");
    }

    #[test]
    fn confirmed_reset_handles_loss_and_damage_but_never_a_repair() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("config.toml");
        reset_invalid(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        for bad in [b"[node".as_slice(), b"souunds = true", &[0xff]] {
            std::fs::write(&path, bad).unwrap();
            reset_invalid(&path).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"");
        }
        let fixed = "snippet_audio_days = 0";
        std::fs::write(&path, fixed).unwrap();
        assert!(reset_invalid(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), fixed);
    }

    #[test]
    fn neither_a_marker_nor_an_edit_can_recreate_a_lost_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "snippet_audio_days = 0").unwrap();
        let mut s = Settings::load_from(&p);
        std::fs::remove_file(&p).unwrap();
        s.set_bool("gesture_demo_seen", true);
        assert!(s.save_to(&p).is_err());
        assert!(!p.exists());
        let mut s = Settings::load_from(&p);
        s.set_node_enabled(true);
        assert!(s.commit(&p, None).is_err());
        // Missing even at the last instant, after validation and staging.
        let tmp = tempfile::NamedTempFile::new_in(d.path()).unwrap();
        assert!(replace_existing(&tmp.into_temp_path(), &p).is_err());
        assert!(!p.exists());
    }

    #[test]
    fn failed_retention_never_rides_along_on_a_later_marker() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "snippet_audio_days = 0").unwrap();
        let mut s = Settings::load_from(&p);
        std::fs::write(&p, "broken = [").unwrap();
        s.set_int("snippet_audio_days", 30);
        assert!(s.save_to(&p).is_err());
        assert_eq!(s.int("snippet_audio_days", -1), 0);
        std::fs::write(&p, "snippet_audio_days = 0").unwrap();
        s.set_bool("gesture_demo_seen", true);
        s.save_to(&p).unwrap();
        assert_eq!(Settings::load_from(&p).int("snippet_audio_days", -1), 0);
        assert!(s.bool("gesture_demo_seen", false));
    }

    #[test]
    fn unknown_setter_rejects_the_save_once() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let mut s = Settings::load_from(&p);
        s.set_bool("souunds", true);
        assert!(s.save_to(&p).unwrap_err().to_string().contains("souunds"));
        assert!(!p.exists());
        std::fs::write(&p, "").unwrap();
        s.set_bool("sounds", false);
        s.save_to(&p).unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), "sounds = false\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_marker_cannot_replace_a_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::os::unix::fs::symlink("missing", &p).unwrap();
        let mut s = Settings::load_from(&p);
        s.set_bool("gesture_demo_seen", true);
        assert!(s.save_to(&p).is_err());
        assert!(p.is_symlink());
    }

    #[test]
    fn preserves_crlf_when_adding_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "# mine\r\nsounds = true\r\n").unwrap();
        let mut s = Settings::load_from(&p);
        s.set_bool("setup_done", true);
        s.save_to(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "# mine\r\nsounds = true\r\nsetup_done = true\r\n");
    }

    #[test]
    fn appending_a_replacement_preserves_the_existing_rule() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let old = "# names\n[[replacements]]\nfrom='a' # mine\nto  = 'b'\n";
        std::fs::write(&p, old).unwrap();
        let mut s = Settings::load_from(&p);
        let mut rules = s.replacements();
        rules.push(("c".into(), "d".into()));
        s.set_replacements(&rules);
        s.save_to(&p).unwrap();
        let now = std::fs::read_to_string(&p).unwrap();
        assert!(now.starts_with(old), "{now}");
        assert_eq!(Settings::load_from(&p).replacements(), rules);
    }

    #[test]
    fn a_node_toggle_preserves_a_repaired_table_and_its_peers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[node").unwrap();
        let mut s = Settings::load_from(&p);
        s.set_node_enabled(true);
        assert!(s.save_to(&p).is_err());
        let repaired = "[node]\nshare = 'whitelist' # private\ntls_bind = []\n[[node.peers]]\ntoken = 'keep'\n";
        std::fs::write(&p, repaired).unwrap();
        assert!(s.knoten().is_none());
        s.set_node_enabled(true); // explicitly retry after the repair
        s.save_to(&p).unwrap();
        let now = std::fs::read_to_string(&p).unwrap();
        assert!(now.contains("share = 'whitelist' # private") && now.contains("tls_bind = []") && now.contains("token = 'keep'"), "{now}");
        assert!(now.contains("enabled = true"));
    }

    #[test]
    fn a_save_never_replays_old_or_previously_saved_values() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "mic = 'old'\nsounds = true\n").unwrap();
        let mut s = Settings::load_from(&p);
        std::fs::write(&p, "mic = [").unwrap();
        s.set_bool("sounds", false);
        assert!(s.save_to(&p).is_err());
        std::fs::write(&p, "mic = 'repaired'\nsounds = true # keep\n").unwrap();
        assert!(s.bool("sounds", false));
        s.set_bool("sounds", false);
        s.save_to(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "mic = 'repaired'\nsounds = false # keep\n");
        std::fs::write(&p, "mic = 'new'\nsounds = true\n").unwrap();
        s.set_bool("setup_done", true);
        s.save_to(&p).unwrap();
        assert!(Settings::load_from(&p).bool("sounds", false));
        assert_eq!(s.string("mic", ""), "new");
    }

    #[test]
    fn cancelling_a_probe_does_not_undo_an_external_repair() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let mut s = Settings::load_from(&p);
        s.set_str("model", "probe");
        std::fs::write(&p, "mic = 'before'").unwrap();
        let first = s.commit(&p, None).unwrap();
        s.set_str("model", "probe2");
        s.commit(&p, Some(&first)).unwrap().restore(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "mic = 'before'");
        let mut s = Settings::load_from(&p);
        s.set_str("model", "probe");
        let undo = s.commit(&p, None).unwrap();
        std::fs::write(&p, "mic = 'repaired'").unwrap();
        assert!(undo.restore(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "mic = 'repaired'");
    }

    #[test]
    fn editing_inline_ai_preserves_non_form_fields_and_external_edits() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "ai = { enabled = true, timeout_secs = 40, url = 'http://localhost' }").unwrap();
        let mut s = Settings::load_from(&p);
        let mut ai = s.ai();
        assert!(ai.enabled);
        ai.enabled = false;
        s.set_ai(&ai);
        std::fs::write(&p, "ai = { enabled = true, timeout_secs = 60, url = 'http://localhost:9000' }").unwrap();
        s.save_to(&p).unwrap();
        assert!(!s.ai().enabled);
        assert_eq!(s.ai().timeout_secs, 60);
        assert_eq!(s.ai().url, "http://localhost:9000");
    }

    #[test]
    fn inline_node_edits_and_removals_keep_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "mic = 'old'\nnode = { enabled = false }").unwrap();
        let mut s = Settings::load_from(&p);
        s.remove("mic");
        s.set_node_enabled(true);
        std::fs::write(&p, "mic = 'old'\nnode = { enabled = false, share = 'whitelist' } # mine").unwrap();
        s.save_to(&p).unwrap();
        let now = std::fs::read_to_string(&p).unwrap();
        assert!(now.contains("share = 'whitelist'") && now.contains("# mine"), "{now}");
        assert!(s.knoten().is_some() && !s.doc_has("mic"));
    }

    #[test]
    fn conflicting_edits_of_one_field_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "mic = 'old'").unwrap();
        let mut s = Settings::load_from(&p);
        s.set_str("mic", "mine");
        std::fs::write(&p, "mic = 'theirs'").unwrap();
        assert!(s.save_to(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "mic = 'theirs'");
        assert_eq!(s.string("mic", ""), "theirs");
    }

    #[test]
    fn saves_must_pass_the_daemons_strict_reader() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        for bad in ["souunds = true", "[node]\nirho = true", "beam_size = 'x'", "hotkey_snippet = 'capslock'"] {
            std::fs::write(&p, bad).unwrap();
            let mut s = Settings::load_from(&p);
            s.set_bool("setup_done", true);
            assert!(s.save_to(&p).is_err(), "{bad}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), bad);
        }
        std::fs::write(&p, "[node]\nbind = ['not-an-address']").unwrap();
        let mut s = Settings::load_from(&p);
        s.set_node_enabled(true);
        assert!(s.save_to(&p).is_err());
    }

    #[test]
    fn a_broken_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let broken = "model = \"x\"\nnotify = [\n";
        std::fs::write(&p, broken).unwrap();
        // loaded while broken: an empty document that must not replace the file
        let mut s = Settings::load_from(&p);
        s.set_bool("vulkan_auto_tested", true);
        assert!(s.save_to(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), broken, "an automatic marker neither");
        // loaded while fine, broken by hand since: the same
        std::fs::write(&p, "model = \"x\"\n").unwrap();
        let mut s = Settings::load_from(&p);
        std::fs::write(&p, broken).unwrap();
        s.set_bool("gesture_demo_seen", true);
        assert!(s.save_to(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), broken);
        // fixed: what was loaded while it was broken adds to the file, nothing else is lost
        let mut s = Settings::load_from(&p);
        std::fs::write(&p, "model = \"x\" # mine\nmic = \"m\"\n").unwrap();
        s.set_bool("setup_done", true);
        s.save_to(&p).unwrap();
        let now = std::fs::read_to_string(&p).unwrap();
        assert!(now.contains("model = \"x\" # mine") && now.contains("mic = \"m\"") && now.contains("setup_done = true"), "{now}");
        // A missing file or directory is never created by an automatic save.
        let q = dir.path().join("new/config.toml");
        let mut s = Settings::load_from(&q);
        s.set_bool("setup_done", true);
        assert!(s.save_to(&q).is_err());
        assert!(!q.parent().unwrap().exists());
    }

    /// What `set_ai` writes is read back by the strict reader of the service.
    #[test]
    fn the_ai_section_the_settings_write_passes_the_strict_reader() {
        let mut s = Settings::from_str("");
        let c = AiConfig {
            enabled: true,
            provider: Some(ProviderKind::OpenAi),
            url: "http://localhost:11434".into(),
            api_key_ref: Some("ollama".into()),
            command: "claude".into(),
            args: vec!["-p".into()],
            title_model: "a".into(),
            summary_model: "b".into(),
            title_prompt: "own".into(),
            summary_prompt: "own".into(),
            ..AiConfig::default()
        };
        s.set_ai(&c);
        s.set_node_enabled(true);
        let doc: toml::Table = s.text().parse().unwrap();
        let ai = toml::to_string(&doc["ai"]).unwrap();
        assert_eq!(toml::from_str::<AiConfig>(&ai).expect("strict"), c);
    }

    #[test]
    fn switching_the_node_keeps_the_rest_of_its_section() {
        let mut fresh = Settings::from_str("");
        fresh.set_node_enabled(true);
        assert!(fresh.knoten().is_some());
        assert!(fresh.text().contains("[node]\nenabled = true"), "{}", fresh.text());
        let mut set = Settings::from_str("[node]\nenabled = true\niroh = true # mine\n");
        set.set_node_enabled(false);
        assert_eq!(set.knoten(), None);
        assert!(set.text().contains("iroh = true # mine"), "{}", set.text());
    }

    #[test]
    fn the_interface_language_of_old_and_new_configs() {
        // a config from before the choice that recognizes German keeps German
        let old = Settings::from_str("# mine\nlanguage = \"de\"\n");
        assert_eq!(old.ui_language_to_write(), Some("de"));
        assert_eq!(old.ui_language_code(), "de");
        // others need nothing written: unset already means the system
        assert_eq!(Settings::from_str("language = \"en\"\n").ui_language_to_write(), None);
        assert_eq!(Settings::from_str("").ui_language_to_write(), None);
        let chosen = Settings::from_str("language = \"de\"\nui_language = \"system\"\n");
        assert_eq!(chosen.ui_language_to_write(), None, "a choice is never overwritten");
        assert_eq!(Settings::from_str("ui_language = \"en\"\nlanguage = \"de\"\n").ui_language_code(), "en");
    }

    #[test]
    fn migrating_a_copy_of_a_config_backs_it_up_first() {
        // NURVOICE_CONFIG points the settings at a copy; the real file is never touched
        let dir = std::env::temp_dir().join(format!("nv-ui-lang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        let original = "# Recognition language fixed to German.\nlanguage = \"de\"\n\n[[replacements]]\nfrom = \"a\"\nto = \"b\"\n";
        std::fs::write(&cfg, original).unwrap();
        // SAFETY: the only test in this crate that sets NURVOICE_CONFIG; nothing reads it concurrently here
        unsafe { std::env::set_var("NURVOICE_CONFIG", &cfg) };
        assert_eq!(config_path(), cfg);
        let backup = migrate_ui_language().unwrap().expect("written");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original, "backup is the untouched file");
        let now = std::fs::read_to_string(&cfg).unwrap();
        assert!(now.starts_with(original.lines().next().unwrap()) && now.contains("ui_language = \"de\""), "{now}");
        assert!(now.find("ui_language").unwrap() < now.find("[[replacements]]").unwrap(), "{now}");
        assert_eq!(Settings::load().ui_language_code(), "de");
        // a second start writes nothing and keeps the first backup
        assert_eq!(migrate_ui_language().unwrap(), None);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        unsafe { std::env::remove_var("NURVOICE_CONFIG") };
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn edits_keep_comments() {
        let mut s = Settings::from_str("# mine\nkeyboards = [\"x\"]\n");
        assert_eq!(s.hotkey_snippet(), "ctrl+super+space");
        s.set_bool("snippet_paste", false);
        s.set_str("paste_keys", "ctrl+shift+v");
        let out = s.doc.to_string();
        assert!(out.starts_with("# mine\nkeyboards = [\"x\"]\n"));
        assert!(out.contains("snippet_paste = false"));
        assert!(!s.snippet_paste());
    }

    #[test]
    fn ai_section_round_trips_and_keeps_what_the_settings_do_not_show() {
        let mut s = Settings::from_str("mic = \"x\"\n\n[ai]\n# mine\ntimeout_secs = 30\ngpu_queue = false\n");
        assert!(!s.ai().enabled && s.ai().provider.is_none());
        let mut c = nurvoice_base::ai::PRESETS[0].config();
        c.enabled = true;
        c.summary_min_words = 80;
        c.timeout_secs = 30;
        c.gpu_queue = Some(false);
        s.set_ai(&c);
        assert_eq!(s.ai(), c);
        let out = s.text();
        assert!(out.contains("# mine") && out.contains("timeout_secs = 30") && out.contains("api_key_ref = \"claude-api\""), "{out}");
        assert!(!out.contains("title_prompt"), "default prompts stay out of the file: {out}");
        // a top-level key set later still lands above the section
        s.set_bool("notify", false);
        assert!(s.text().find("notify").unwrap() < s.text().find("[ai]").unwrap(), "{}", s.text());
        c.title_prompt = "Kurz.".into();
        c.args = vec!["-p".into(), "a b".into()];
        c.api_key_ref = None;
        s.set_ai(&c);
        assert_eq!(s.ai(), c);
        assert!(!s.text().contains("api_key_ref"));
        // without a section, or a broken one: off
        assert_eq!(Settings::from_str("[ai]\nenabled = \"ja\"\n").ai(), AiConfig::default());
    }
}
