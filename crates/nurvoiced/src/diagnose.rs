//! The diagnostics bundle (`Request::Diagnose`): one zip in the data
//! directory that a user can attach to a bug report. It holds what helps to
//! find a fault and nothing the user said or typed as a secret:
//!
//! - in: version, platform, status, config.toml without keys, replacements,
//!   prompt texts and program arguments, the last log lines (scrubbed like
//!   crash reports), crash reports, GPU, microphones, models
//! - never: audio, transcripts, AI notes, the archive database, API keys
//!
//! The daemon only writes the file; nothing is sent anywhere.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nurvoice_base::crash;
use nurvoice_base::ipc::{DiagnoseInfo, GpuReport, StatusInfo};
use nurvoice_base::ports::InputDevice;
use serde_json::json;

use crate::config::Config;

/// Log lines when the request names no number.
pub const DEFAULT_LOG_LINES: u32 = 500;
/// Upper bound for the number of log lines.
pub const MAX_LOG_LINES: u32 = 5000;
/// Bundles kept in the directory; older ones are deleted.
const KEEP: usize = 5;

/// What goes into a bundle, gathered by the caller (the IPC handler asks the
/// control loop for GPU and microphones).
pub struct Inputs {
    pub status: StatusInfo,
    /// The config file as it is now, or why it could not be read.
    pub config: Result<Config, String>,
    /// Log sources: file name in the bundle and its last lines.
    pub logs: Vec<(String, Result<Vec<String>, String>)>,
    pub crash_dir: PathBuf,
    pub gpu: Result<Option<GpuReport>, String>,
    pub mics: Result<Vec<InputDevice>, String>,
    pub models: serde_json::Value,
}

fn home() -> Option<String> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var).ok().filter(|h| h.len() > 1)
}

fn short(path: &Path) -> String {
    let p = path.display().to_string();
    match home() {
        Some(h) => p.replace(&h, "~"),
        None => p,
    }
}

fn pretty(v: &impl serde::Serialize) -> Vec<u8> {
    let mut s = serde_json::to_vec_pretty(v).unwrap_or_else(|e| format!("\"{e}\"").into_bytes());
    s.push(b'\n');
    s
}

fn result_json<T: serde::Serialize>(r: &Result<T, String>) -> Vec<u8> {
    match r {
        Ok(v) => pretty(v),
        Err(e) => pretty(&json!({ "error": crash::scrub(e, home().as_deref()) })),
    }
}

/// The files of the bundle, in order: name and content.
pub fn files(inputs: &Inputs) -> Vec<(String, Vec<u8>)> {
    let home = home();
    let mut out = vec![("README.txt".to_string(), README.as_bytes().to_vec())];
    let info = format!(
        "NurVoice diagnostics\nversion: {}\ncreated: {}\nplatform: {}\ndaemon pid: {}\nprotocol: {}\nconfig file: {}\ndata directory: {}\n",
        nurvoice_base::VERSION,
        crash::rfc3339(std::time::SystemTime::now()),
        crash::platform(),
        std::process::id(),
        nurvoice_base::ipc::VERSION,
        short(&Config::path()),
        short(&nurvoice_base::paths::data_root()),
    );
    out.push(("info.txt".into(), info.into_bytes()));
    out.push(("status.json".into(), pretty(&status_json(&inputs.status, home.as_deref()))));
    match &inputs.config {
        Ok(cfg) => out.push(("config.toml".into(), sanitized_config(cfg).into_bytes())),
        Err(e) => out.push(("config-error.txt".into(), format!("{}\n", crash::scrub(e, home.as_deref())).into_bytes())),
    }
    for (name, lines) in &inputs.logs {
        let text = match lines {
            Ok(lines) => log_text(lines, home.as_deref()),
            Err(e) => format!("(no log: {e})\n"),
        };
        out.push((name.clone(), text.into_bytes()));
    }
    for (path, _) in crash::list(&inputs.crash_dir) {
        // reports are scrubbed when written; reading them back keeps out anything else in the directory
        if let (Some(name), Ok(text)) = (path.file_name().and_then(|n| n.to_str()), std::fs::read_to_string(&path)) {
            out.push((format!("crashes/{name}"), text.into_bytes()));
        }
    }
    out.push(("gpu.json".into(), result_json(&inputs.gpu)));
    out.push(("microphones.json".into(), result_json(&inputs.mics)));
    out.push(("models.json".into(), pretty(&inputs.models)));
    out
}

const README: &str = "NurVoice diagnostics bundle

Written on request by the NurVoice service, on this computer only; nothing
was sent anywhere. Pass it on yourself if you want help with a problem.

Inside: version and platform (info.txt), what the service was doing
(status.json), the settings without keys, names, replacements, vocabulary,
prompt texts and program arguments (config.toml), the last lines of the log, crash reports,
graphics card, microphones and speech models.

Not inside: recordings, transcripts, AI notes, the archive database, API keys.
Log lines are shortened: the home folder reads ~, longer quoted text and
anything that looks like a key are replaced.
";

/// config.toml with everything private or secret taken out or replaced by a
/// short description. Comments at the top say what was left out.
pub fn sanitized_config(cfg: &Config) -> String {
    let home = home();
    let mut value = toml::Value::try_from(cfg).unwrap_or_else(|_| toml::Value::Table(Default::default()));
    let mut notes = vec![];
    if let toml::Value::Table(t) = &mut value {
        if let Some(toml::Value::Array(rules)) = t.remove("replacements") {
            notes.push(format!("replacements: {} rules, left out", rules.len()));
        }
        if let Some(toml::Value::Array(words)) = t.remove("vocabulary") {
            notes.push(format!("vocabulary: {} words, left out", words.len()));
        }
        if let Some(toml::Value::Table(ai)) = t.get_mut("ai") {
            if let Some(toml::Value::Array(args)) = ai.remove("args") {
                notes.push(format!("ai.args: {} arguments, left out", args.len()));
            }
            if let Some(toml::Value::String(cmd)) = ai.get_mut("command") {
                *cmd = Path::new(cmd.as_str()).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            }
            for (field, default) in [("title_prompt", nurvoice_base::ai::DEFAULT_TITLE_PROMPT), ("summary_prompt", nurvoice_base::ai::DEFAULT_SUMMARY_PROMPT)] {
                if let Some(toml::Value::String(p)) = ai.get_mut(field) {
                    *p = if p.trim().is_empty() || p == default { "<default>".into() } else { format!("<own text, {} characters>", p.chars().count()) };
                }
            }
            if let Some(toml::Value::String(url)) = ai.get_mut("url") {
                *url = bare_url(url);
            }
        }
    }
    redact(&mut value, home.as_deref());
    let mut out = String::from("# config.toml as the diagnostics bundle shows it\n");
    for n in notes {
        out.push_str(&format!("# {n}\n"));
    }
    out.push_str(&toml::to_string_pretty(&value).unwrap_or_default());
    out
}

/// Scheme, host and path of a URL, without user, password, query or fragment.
/// A password may hold '/', '?', '#' or '@', so everything up to the last '@'
/// goes first; an '@' in the path costs that part of the path, never more.
fn bare_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let rest = rest.rsplit_once('@').map_or(rest, |(_, after)| after);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    if scheme.is_empty() { rest.to_string() } else { format!("{scheme}://{rest}") }
}

/// The daemon logs AI errors with the provider's answer or the program's
/// output in them, which can repeat a transcript: such lines keep only their
/// head ("AI notes for 4: ").
const AI_MARKERS: [&str; 3] = ["AI notes", "AI queue", "resummarize"];

/// One log line as the bundle shows it.
fn log_line(line: &str, home: Option<&str>) -> String {
    let line = crash::scrub(line, home);
    for m in AI_MARKERS {
        if let Some(i) = line.find(m)
            && let Some(j) = line[i..].find(": ")
        {
            return format!("{}[details left out]", &line[..i + j + 2]);
        }
    }
    line
}

/// The log as the bundle shows it. A panic message can run over several
/// lines and quote what the program was working on (a transcript); the
/// crash report has it in a safe form, so here only its first line stays.
fn log_text(lines: &[String], home: Option<&str>) -> String {
    let mut out = String::new();
    let mut in_panic = false;
    let mut dropped = 0;
    let flush = |out: &mut String, dropped: &mut usize| {
        if *dropped > 0 {
            out.push_str(&format!("[{dropped} more lines of the panic message left out]\n"));
            *dropped = 0;
        }
    };
    for line in lines {
        // Station history has its own explicit opt-in and preview.
        if line.contains("timeline rec=") || line.contains("timeline job=") { continue; }
        // a line of the logger again: "[2026-… INFO  nurvoiced] …", in the journal after "nurvoiced[123]: "
        let logged = line.starts_with('[') || line.contains("]: [");
        if in_panic && !logged {
            dropped += 1;
            continue;
        }
        flush(&mut out, &mut dropped);
        in_panic = line.contains("panicked at");
        out.push_str(&log_line(line, home));
        out.push('\n');
    }
    flush(&mut out, &mut dropped);
    out
}

/// The status without what names people: the speakers of a running gespräch
/// and the user's own name become placeholders, paths lose the home
/// folder and error texts are scrubbed like log lines.
fn status_json(status: &StatusInfo, home: Option<&str>) -> serde_json::Value {
    fn walk(v: &mut serde_json::Value, home: Option<&str>) {
        match v {
            serde_json::Value::Object(o) => {
                for (k, v) in o.iter_mut() {
                    match (k.as_str(), &*v) {
                        ("names", serde_json::Value::Array(a)) => *v = (1..=a.len()).map(|n| json!(format!("<name {n}>"))).collect(),
                        ("my_name" | "me", serde_json::Value::String(s)) if !s.is_empty() => *v = json!("<set>"),
                        ("asr_error" | "config_error" | "message" | "error", serde_json::Value::String(s)) => *v = json!(crash::scrub(s, home)),
                        _ => walk(v, home),
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|v| walk(v, home)),
            serde_json::Value::String(s) => {
                if let Some(h) = home {
                    *s = s.replace(h, "~");
                }
            }
            _ => {}
        }
    }
    let mut v = serde_json::to_value(status).unwrap_or_else(|e| json!({ "error": e.to_string() }));
    walk(&mut v, home);
    v
}

/// A config name whose value is a secret or names a person. `hotkey_memo`,
/// `paste_keys` and `keyboards` are none: they are what a report about the
/// shortcuts needs.
fn private_name(k: &str) -> bool {
    ["token", "secret", "password", "api_key", "apikey"].iter().any(|s| k.contains(s)) || k == "key" || k.ends_with("_key") || k == "my_name"
}

/// Every value under a name that sounds secret becomes "<set>"; every other
/// string loses the home directory.
fn redact(v: &mut toml::Value, home: Option<&str>) {
    match v {
        toml::Value::Table(t) => {
            for (k, v) in t.iter_mut() {
                let k = k.to_ascii_lowercase();
                if private_name(&k) {
                    *v = toml::Value::String("<set>".into());
                } else {
                    redact(v, home);
                }
            }
        }
        toml::Value::Array(a) => a.iter_mut().for_each(|v| redact(v, home)),
        toml::Value::String(s) => {
            if let Some(h) = home {
                *s = s.replace(h, "~");
            }
        }
        _ => {}
    }
}

/// The last `n` lines of the daemon's log: the log files on Windows and
/// macOS, the journal of the systemd unit on Linux.
pub fn logs(n: u32) -> Vec<(String, Result<Vec<String>, String>)> {
    let n = n.clamp(1, MAX_LOG_LINES) as usize;
    match nurvoice_base::paths::log_dir() {
        Some(dir) => ["nurvoiced.log", "nurvoice-asr.log"]
            .into_iter()
            .map(|name| (format!("log/{name}"), tail_file(&dir.join(name), n)))
            .collect(),
        None => vec![("log/journal.txt".into(), journal(n))],
    }
}

fn tail_file(path: &Path, n: usize) -> Result<Vec<String>, String> {
    let text = std::fs::read(path).map_err(|e| format!("{}: {e}", short(path)))?;
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    Ok(lines[lines.len().saturating_sub(n)..].iter().map(|l| l.to_string()).collect())
}

/// The systemd unit this process runs in, from its cgroup
/// (`…/app.slice/nurvoiced.service`); None outside a NurVoice unit, for
/// example in tests, where reading the journal would show another program.
fn own_unit(cgroup: &str) -> Option<String> {
    cgroup
        .lines()
        .filter_map(|l| l.rsplit('/').next())
        .find(|u| u.starts_with("nurvoice") && u.ends_with(".service"))
        .map(str::to_string)
}

fn journal(n: usize) -> Result<Vec<String>, String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let unit = own_unit(&cgroup).ok_or("not started as a systemd service, the log went to stderr")?;
    let out = std::process::Command::new("journalctl")
        .args(["--user", "-u", &unit, "-n", &n.to_string(), "-o", "short-iso", "--no-pager", "-q"])
        .output()
        .map_err(|e| format!("journalctl: {e}"))?;
    if !out.status.success() {
        return Err(format!("journalctl: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// Catalog models with their state on disk, plus model files the catalog
/// does not know, and the configured one.
pub fn models(cfg: Option<&Config>) -> serde_json::Value {
    let (catalog, err) = nurvoice_models::Catalog::load();
    let dir = nurvoice_models::models_dir();
    let installed: Vec<_> = nurvoice_models::scan(&catalog, &dir)
        .into_iter()
        .map(|m| json!({ "id": m.model.id, "engine": format!("{:?}", m.model.engine), "state": format!("{:?}", m.state) }))
        .collect();
    let unknown: Vec<_> = nurvoice_models::unknown_models(&catalog, &dir)
        .into_iter()
        .map(|m| json!({ "name": m.name, "engine": format!("{:?}", m.engine), "bytes": m.bytes }))
        .collect();
    json!({
        "models_dir": short(&dir),
        "configured": cfg.map(|c| short(&c.model)),
        "engine": cfg.and_then(|c| c.engine.clone()),
        "catalog": installed,
        "other_files": unknown,
        "catalog_error": err,
    })
}

/// Writes the bundle into `dir` as `nurvoice-diagnose-<local time>.zip`.
pub fn write(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<DiagnoseInfo> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let stamp = now.format(time::macros::format_description!("[year][month][day]-[hour][minute][second]"))?;
    let mut path = dir.join(format!("nurvoice-diagnose-{stamp}.zip"));
    for i in 2.. {
        if !path.exists() {
            break;
        }
        path = dir.join(format!("nurvoice-diagnose-{stamp}-{i}.zip"));
    }
    let part = path.with_extension("zip.part");
    let mut f = std::fs::File::create(&part).with_context(|| format!("create {}", part.display()))?;
    f.write_all(&zip::store(files, zip::dos_time(now)))?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&part, &path)?;
    prune(dir);
    Ok(DiagnoseInfo { path: path.display().to_string(), files: files.iter().map(|(n, _)| n.clone()).collect() })
}

fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut all: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("nurvoice-diagnose-") && n.ends_with(".zip")))
        .collect();
    all.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    while all.len() > KEEP {
        let _ = std::fs::remove_file(all.remove(0));
    }
}

/// Just enough of the zip format for a handful of small text files: stored
/// (uncompressed) entries, UTF-8 names, no zip64. Any unzip tool reads it.
mod zip {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    /// MS-DOS time and date of `t`, as zip headers store them.
    pub fn dos_time(t: time::OffsetDateTime) -> (u16, u16) {
        let time = (u16::from(t.hour()) << 11) | (u16::from(t.minute()) << 5) | (u16::from(t.second()) / 2);
        let year = (t.year().clamp(1980, 2107) - 1980) as u16;
        let date = (year << 9) | ((t.month() as u16) << 5) | u16::from(t.day());
        (time, date)
    }

    /// The whole archive.
    pub fn store(files: &[(String, Vec<u8>)], (time, date): (u16, u16)) -> Vec<u8> {
        const FLAGS: u16 = 0x0800; // names are UTF-8
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let (n, len) = (name.as_bytes(), data.len() as u32);
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            for v in [20u16, FLAGS, 0, time, date] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            for v in [crc, len, len] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(&(n.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(n);
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            for v in [20u16, 20, FLAGS, 0, time, date] {
                central.extend_from_slice(&v.to_le_bytes());
            }
            for v in [crc, len, len] {
                central.extend_from_slice(&v.to_le_bytes());
            }
            for v in [n.len() as u16, 0, 0, 0, 0] {
                central.extend_from_slice(&v.to_le_bytes());
            }
            central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(n);
        }
        let (cd_offset, cd_size, count) = (out.len() as u32, central.len() as u32, files.len() as u16);
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        for v in [0u16, 0, count, count] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in [cd_size, cd_offset] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[cfg(test)]
    pub fn crc(data: &[u8]) -> u32 {
        crc32(data)
    }
}

#[cfg(test)]
pub mod tests {
    #[test]
    fn log_bundle_does_not_bypass_the_timeline_opt_in() {
        let logs = ["[INFO] timeline rec=1 station=loading", "[INFO] timeline job=2 station=done", "[INFO] ready"].map(str::to_string);
        assert_eq!(super::log_text(&logs, None), "[INFO] ready\n");
    }

    use super::*;
    use crate::replace::Rule;

    /// Entries of a stored zip by walking its central directory; checks the
    /// CRC of each.
    pub fn read_zip(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]) as usize;
        let u32_at = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        let eocd = bytes.len() - 22;
        assert_eq!(u32_at(eocd), 0x0605_4b50, "end of central directory");
        let (count, mut at) = (u16_at(eocd + 10), u32_at(eocd + 16));
        let mut out = vec![];
        for _ in 0..count {
            assert_eq!(u32_at(at), 0x0201_4b50);
            let (crc, size, name_len, local) = (u32_at(at + 16), u32_at(at + 20), u16_at(at + 28), u32_at(at + 42));
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec()).unwrap();
            assert_eq!(u32_at(local), 0x0403_4b50);
            let data_at = local + 30 + u16_at(local + 26) + u16_at(local + 28);
            let data = bytes[data_at..data_at + size].to_vec();
            assert_eq!(zip::crc(&data) as usize, crc, "{name}");
            out.push((name, data));
            at += 46 + name_len;
        }
        out
    }

    #[test]
    fn crc32_matches_the_reference() {
        assert_eq!(zip::crc(b"123456789"), 0xCBF4_3926);
        assert_eq!(zip::crc(b""), 0);
    }

    #[test]
    fn zip_round_trip_and_unzip_reads_it() {
        let files = vec![("a.txt".to_string(), b"hello\n".to_vec()), ("crashes/ü.txt".to_string(), vec![]), ("b.json".to_string(), b"{}".to_vec())];
        let t = time::macros::datetime!(2026-11-14 03:22:46 UTC);
        let bytes = zip::store(&files, zip::dos_time(t));
        assert_eq!(read_zip(&bytes), files);
        // cross-check with a real unzip where one is installed
        let dir = std::env::temp_dir().join(format!("nv-zip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.zip");
        std::fs::write(&p, &bytes).unwrap();
        if let Ok(out) = std::process::Command::new("unzip").arg("-t").arg(&p).output() {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_unit_comes_from_the_cgroup() {
        assert_eq!(own_unit("0::/user.slice/user-1000.slice/user@1000.service/app.slice/nurvoiced.service\n").as_deref(), Some("nurvoiced.service"));
        assert_eq!(own_unit("0::/user.slice/user-1000.slice/user@1000.service/app.slice/other.service\n"), None);
        assert_eq!(own_unit(""), None);
        assert_eq!(bare_url("https://user:pw@proxy.example:8443/v1?token=abc#x"), "https://proxy.example:8443/v1");
        assert_eq!(bare_url("http://localhost:11434"), "http://localhost:11434");
        assert_eq!(bare_url("https://u:p/w?x#y@proxy.example/v1"), "https://proxy.example/v1");
        assert_eq!(bare_url("https://u:pa@ss@proxy.example"), "https://proxy.example");
    }

    const SAID: &str = "Morgen treffe ich Maria wegen der Wohnung in der Gartenstraße und bringe Kuchen mit";
    const KEY: &str = "sk-ant-api03-Zq8xV1mN2bC3dE4fG5hJ6kL7"; // gitleaks:allow (made up)

    fn inputs(dir: &Path) -> Inputs {
        let mut cfg = Config { replacements: vec![Rule { from: "Projekt Kranich".into(), to: "Kranich-Plan".into() }], vocabulary: vec!["Projekt Kranich".into()], ..Default::default() };
        cfg.ai.enabled = true;
        cfg.ai.provider = Some(nurvoice_base::ai::ProviderKind::Program);
        cfg.ai.api_key_ref = Some("anthropic-privat".into());
        cfg.ai.url = "https://alex:geheimespasswort@proxy.example/v1?token=tok123".into();
        cfg.ai.command = "/opt/tools/bin/llm-wrapper".into();
        cfg.ai.args = vec!["--api-key".into(), KEY.into()];
        cfg.ai.summary_prompt = "Fasse die Notizen über Familie Brandt zusammen.".into();
        cfg.mic = Some("alsa_input.usb-headset".into());
        cfg.my_name = Some("Mia Kranz".into());
        let crash_dir = dir.join("crashes");
        let report = crash::Report {
            program: "nurvoiced".into(),
            version: "0.1.0".into(),
            time: std::time::SystemTime::now(),
            platform: "linux x86_64".into(),
            thread: "main".into(),
            location: "src/x.rs:1:1".into(),
            message: format!("byte index 3 is not a char boundary of `{SAID}`"),
            backtrace: String::new(),
        };
        crash::write(&crash_dir, &report).unwrap();
        // something else in the crash directory stays out
        std::fs::write(crash_dir.join("aufnahme.wav"), b"RIFF").unwrap();
        Inputs {
            status: StatusInfo {
                queued_job_running: Some(4),
                asr_error: Some(format!("model answered \"{SAID}\"")),
                config_error: Some(format!("line 3: unknown field `{SAID}`, got \"{SAID}\"")),
                meeting: Some(Box::new(nurvoice_base::meeting::MeetingStatus {
                    names: vec!["Sam Kranz".into(), "Alex".into()],
                    my_name: Some("Mia Kranz".into()),
                    ..Default::default()
                })),
                ..Default::default()
            },
            config: Ok(cfg),
            logs: vec![(
                "log/journal.txt".into(),
                Ok(vec![
                    "2026-11-14T03:00:00 nurvoiced[1]: memo 4 saved (31.0 s, 1 tracks), queued".into(),
                    format!("2026-11-14T03:00:09 nurvoiced[1]: AI notes for 4: provider answered \"{SAID}\""),
                    format!("2026-11-14T03:00:10 nurvoiced[1]: request failed: Authorization: Bearer {KEY}"),
                    "2026-11-14T03:00:11 nurvoiced[1]: AI notes for 5: unbrauchbare Antwort: kein Text in der Antwort: Familie Brandt zieht um".into(),
                    "2026-11-14T03:00:12 nurvoiced[1]: fetching https://alex:geheimespasswort@proxy.example/v1/models failed".into(),
                    "2026-11-14T03:00:13 nurvoiced[1]: refresh failed: access_token=kurz7 client_secret: kurz8".into(),
                    "2026-11-14T03:00:14 nurvoiced[1]: thread 'vault' panicked at src/x.rs:1:1:".into(),
                    "2026-11-14T03:00:14 nurvoiced[1]: byte index 3 is not a char boundary of `Familie".into(),
                    "2026-11-14T03:00:14 nurvoiced[1]: Brandt zieht nach Kranichstein`".into(),
                    "2026-11-14T03:00:15 nurvoiced[1]: [2026-11-14T02:00:15Z INFO  nurvoiced] memo 5 saved".into(),
                ]),
            )],
            crash_dir,
            gpu: Ok(Some(GpuReport { name: "Test GPU".into(), vram_total_mb: 4096, vram_free_mb: Some(1000), vendor: Default::default(), asr_variants: vec!["cpu".into()] })),
            mics: Err("no PipeWire".into()),
            models: json!({"catalog": []}),
        }
    }

    #[test]
    fn the_bundle_has_what_helps_and_nothing_private() {
        let dir = std::env::temp_dir().join(format!("nv-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let info = write(&dir.join("out"), &files(&inputs(&dir))).unwrap();
        assert!(info.path.ends_with(".zip") && Path::new(&info.path).starts_with(dir.join("out")), "{info:?}");
        let entries = read_zip(&std::fs::read(&info.path).unwrap());
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, info.files.iter().map(String::as_str).collect::<Vec<_>>());
        for want in ["README.txt", "info.txt", "status.json", "config.toml", "log/journal.txt", "gpu.json", "microphones.json", "models.json"] {
            assert!(names.contains(&want), "{want} missing: {names:?}");
        }
        assert_eq!(names.iter().filter(|n| n.starts_with("crashes/") && n.ends_with(".txt")).count(), 1, "{names:?}");
        // no audio, no database, whatever lies around
        for n in &names {
            for ext in [".wav", ".opus", ".ogg", ".flac", ".mp3", ".db", ".sqlite"] {
                assert!(!n.ends_with(ext), "{n}");
            }
        }
        let all: String = entries.iter().map(|(_, d)| String::from_utf8_lossy(d).into_owned()).collect();
        for secret in [SAID, "Wohnung", KEY, "Zq8xV1mN2bC3", "anthropic-privat", "geheimespasswort", "tok123", "Kranich", "Familie Brandt", "Brandt zieht", "Kranz", "kurz7", "kurz8", "llm-wrapper --api-key"] { // gitleaks:allow (made up)
            assert!(!all.contains(secret), "{secret:?} leaked");
        }
        let text = |name: &str| String::from_utf8(entries.iter().find(|(n, _)| n == name).unwrap().1.clone()).unwrap();
        let cfg: toml::Value = toml::from_str(&text("config.toml")).expect("still TOML");
        assert_eq!(cfg["ai"]["api_key_ref"].as_str(), Some("<set>"));
        assert_eq!(cfg["ai"]["url"].as_str(), Some("https://proxy.example/v1"));
        assert_eq!(cfg["ai"]["command"].as_str(), Some("llm-wrapper"));
        assert_eq!(cfg["ai"]["summary_prompt"].as_str(), Some("<own text, 47 characters>"));
        assert_eq!(cfg["ai"]["title_prompt"].as_str(), Some("<default>"));
        assert!(cfg.get("replacements").is_none() && cfg["ai"].get("args").is_none());
        assert_eq!(cfg["mic"].as_str(), Some("alsa_input.usb-headset"), "settings that help stay");
        assert_eq!(cfg["my_name"].as_str(), Some("<set>"));
        // a report about shortcuts needs them; "key" in a name is not a secret
        assert_eq!(cfg["hotkey_snippet"].as_str(), Some(Config::default().hotkey_snippet.as_str()));
        assert_eq!(cfg["paste_keys"].as_str(), Some("ctrl+v"));
        assert!(text("config.toml").contains("# replacements: 1 rules, left out"));
        assert!(cfg.get("vocabulary").is_none() && text("config.toml").contains("# vocabulary: 1 words, left out"));
        let log = text("log/journal.txt");
        assert!(log.contains("memo 4 saved") && log.contains("Bearer [key removed]"), "{log}");
        assert!(log.contains("AI notes for 5: [details left out]") && log.contains("AI notes for 4: [details left out]"), "{log}");
        assert!(text("info.txt").contains(&format!("version: {}", nurvoice_base::VERSION)));
        assert!(log.contains("https://[key removed]@proxy.example/v1/models"), "{log}");
        assert!(log.contains("panicked at src/x.rs:1:1") && log.contains("[2 more lines of the panic message left out]") && log.contains("memo 5 saved"), "{log}");
        let status: StatusInfo = serde_json::from_str(&text("status.json")).unwrap();
        assert_eq!(status.queued_job_running, Some(4));
        let meeting = status.meeting.unwrap();
        assert_eq!((meeting.names.len(), meeting.my_name.as_deref()), (2, Some("<set>")));
        assert!(text("microphones.json").contains("no PipeWire"));
        assert!(text("gpu.json").contains("Test GPU"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_bundles_are_pruned() {
        let dir = std::env::temp_dir().join(format!("nv-diag-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for _ in 0..(KEEP + 2) {
            write(&dir, &[("a.txt".into(), b"x".to_vec())]).unwrap();
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), KEEP);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
