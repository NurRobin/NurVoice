//! Crash reports: a panic hook that writes one small text file per panic into
//! [`paths::crash_dir`], and the reading side for the daemon's status and the
//! diagnostics bundle. Nothing is sent anywhere; the file stays on the machine
//! until the user passes it on.
//!
//! A report holds time, program, version, platform, thread, the code location,
//! the panic message and a backtrace. It never holds what the user said: the
//! message is scrubbed ([`scrub`]) because some std panics quote the string
//! they failed on, and the home directory is shortened to `~`.
//!
//! ```text
//! NurVoice crash report
//! program: nurvoiced
//! version: 0.1.0
//! time: 2026-11-14T03:12:45Z
//! platform: linux x86_64 (Arch Linux, kernel 6.12.1)
//! thread: worker
//! location: crates/nurvoiced/src/service.rs:123:5
//! message: called `Option::unwrap()` on a `None` value
//!
//! backtrace:
//!    0: ...
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths;

/// First line of every report; also how a file is recognised as one.
pub const MAGIC: &str = "NurVoice crash report";
/// Older reports beyond this many are deleted when a new one is written.
pub const KEEP: usize = 20;
/// The status reports a crash only this long after it happened.
pub const RECENT: Duration = Duration::from_secs(14 * 86400);
/// Longest message kept, in characters.
const MESSAGE_MAX: usize = 600;
/// Most backtrace lines kept.
const BACKTRACE_MAX_LINES: usize = 200;
/// Marks the newest report the user has seen (written by the UI later).
const SEEN_FILE: &str = "seen";

/// Head of a report, as the status and the UI show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashInfo {
    /// File name inside the crash directory.
    pub file: String,
    pub program: String,
    pub version: String,
    /// UTC, RFC 3339.
    pub time: String,
    pub message: String,
}

/// Everything a report holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub program: String,
    pub version: String,
    pub time: SystemTime,
    pub platform: String,
    pub thread: String,
    pub location: String,
    pub message: String,
    pub backtrace: String,
}

impl Report {
    /// The file's text. Message and backtrace are scrubbed here, so a caller
    /// cannot forget it.
    pub fn render(&self) -> String {
        let home = home();
        let message = scrub(&self.message, home.as_deref());
        let message = message.replace('\n', " / ");
        let backtrace: Vec<String> = self
            .backtrace
            .lines()
            .take(BACKTRACE_MAX_LINES)
            .map(|l| shorten_home(l, home.as_deref()))
            .collect();
        format!(
            "{MAGIC}\nprogram: {}\nversion: {}\ntime: {}\nplatform: {}\nthread: {}\nlocation: {}\nmessage: {}\n\nbacktrace:\n{}\n",
            self.program,
            self.version,
            rfc3339(self.time),
            self.platform,
            self.thread,
            shorten_home(&self.location, home.as_deref()),
            message,
            backtrace.join("\n"),
        )
    }

    /// `nurvoiced-20261114T031245Z-4242.txt`: sorts by time within a program.
    pub fn file_name(&self, pid: u32) -> String {
        let (y, mo, d, h, mi, s) = civil(self.time);
        format!("{}-{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z-{pid}.txt", self.program)
    }
}

/// Installs the panic hook for `program`. The previous hook still runs
/// afterwards, so the message also reaches stderr (the journal, the log file).
pub fn install(program: &'static str, version: &'static str) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let report = Report {
            program: program.into(),
            version: version.into(),
            time: SystemTime::now(),
            platform: platform(),
            thread: thread.name().map_or_else(|| format!("{:?}", thread.id()), str::to_string),
            location: info.location().map_or_else(|| "unknown".into(), |l| format!("{}:{}:{}", l.file(), l.line(), l.column())),
            message: info.payload_as_str().unwrap_or("(no message)").to_string(),
            backtrace: std::backtrace::Backtrace::force_capture().to_string(),
        };
        match write(&paths::crash_dir(), &report) {
            Ok(p) => eprintln!("crash report: {}", p.display()),
            Err(e) => eprintln!("crash report not written: {e}"),
        }
        previous(info);
    }));
}

/// Writes the report into `dir` and drops the oldest beyond [`KEEP`].
pub fn write(dir: &Path, report: &Report) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(report.file_name(std::process::id()));
    std::fs::write(&path, report.render())?;
    let mut all = list(dir);
    while all.len() > KEEP {
        let (old, _) = all.remove(0);
        let _ = std::fs::remove_file(old);
    }
    Ok(path)
}

/// Reports in `dir`, oldest first, with the head of each.
pub fn list(dir: &Path) -> Vec<(PathBuf, CrashInfo)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut all: Vec<(PathBuf, CrashInfo)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "txt"))
        .filter_map(|p| {
            let text = std::fs::read_to_string(&p).ok()?;
            let info = parse(p.file_name()?.to_str()?, &text)?;
            Some((p, info))
        })
        .collect();
    all.sort_by(|a, b| (&a.1.time, &a.1.file).cmp(&(&b.1.time, &b.1.file)));
    all
}

/// The head of a report, None for anything else.
pub fn parse(file: &str, text: &str) -> Option<CrashInfo> {
    let mut lines = text.lines();
    if lines.next()? != MAGIC {
        return None;
    }
    let mut info = CrashInfo { file: file.into(), program: String::new(), version: String::new(), time: String::new(), message: String::new() };
    for line in lines.take_while(|l| !l.is_empty()) {
        let Some((key, value)) = line.split_once(": ") else { continue };
        match key {
            "program" => info.program = value.into(),
            "version" => info.version = value.into(),
            "time" => info.time = value.into(),
            "message" => info.message = value.into(),
            _ => {}
        }
    }
    (!info.program.is_empty() && !info.time.is_empty()).then_some(info)
}

/// The newest report of the last [`RECENT`] days the user has not marked as
/// seen; what the daemon puts into its status when it starts.
pub fn last_unseen(dir: &Path, now: SystemTime) -> Option<CrashInfo> {
    let (_, newest) = list(dir).pop()?;
    let seen = std::fs::read_to_string(dir.join(SEEN_FILE)).unwrap_or_default();
    if seen.trim() == newest.file {
        return None;
    }
    let oldest = rfc3339(now.checked_sub(RECENT).unwrap_or(UNIX_EPOCH));
    // RFC 3339 in UTC with a fixed width compares as text
    (newest.time >= oldest).then_some(newest)
}

/// Marks `file` (and everything older) as seen.
pub fn mark_seen(dir: &Path, file: &str) -> std::io::Result<()> {
    std::fs::write(dir.join(SEEN_FILE), file)
}

/// Operating system, architecture and, where it can be read, distribution and
/// kernel: "linux x86_64 (Arch Linux, kernel 6.12.1)".
pub fn platform() -> String {
    let mut extra = vec![];
    if cfg!(target_os = "linux") {
        if let Ok(rel) = std::fs::read_to_string("/etc/os-release")
            && let Some(name) = rel.lines().find_map(|l| l.strip_prefix("PRETTY_NAME="))
        {
            extra.push(name.trim_matches('"').to_string());
        }
        if let Ok(k) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            extra.push(format!("kernel {}", k.trim()));
        }
    }
    let base = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    if extra.is_empty() { base } else { format!("{base} ({})", extra.join(", ")) }
}

fn home() -> Option<String> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var).ok().filter(|h| h.len() > 1)
}

fn shorten_home(text: &str, home: Option<&str>) -> String {
    match home {
        Some(h) => text.replace(h, "~"),
        None => text.to_string(),
    }
}

/// Makes a panic message or log line safe to pass on: the home directory
/// becomes `~`, quoted text longer than a few words (std quotes the string a
/// slice failed on; `Debug` output quotes strings) is replaced by its length,
/// API-key-like tokens are masked, and the result is cut to a sane length.
pub fn scrub(text: &str, home: Option<&str>) -> String {
    let text = shorten_home(text, home);
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // an apostrophe inside a word (can't) opens nothing
        let apostrophe = c == '\'' && i > 0 && chars[i - 1].is_alphanumeric();
        if matches!(c, '"' | '`' | '\'' | '“' | '„' | '«') && !apostrophe {
            // an unclosed quote runs to the end: everything after it may be quoted text
            let (len, closed) = match quoted_len(&chars[i + 1..], c) {
                Some(len) => (len, true),
                None => (chars.len() - i - 1, false),
            };
            if len > 40 {
                out.push(c);
                out.push_str(&format!("[{len} characters removed]"));
                if closed {
                    out.push(chars[i + 1 + len]);
                }
                i += len + 1 + usize::from(closed);
                continue;
            }
            // a short quote stays whole, so its closing mark opens nothing
            let end = (i + len + 1 + usize::from(closed)).min(chars.len());
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        out.push(c);
        i += 1;
    }
    let masked = mask_userinfo(&mask_keys(&out));
    if masked.chars().count() > MESSAGE_MAX {
        let cut: String = masked.chars().take(MESSAGE_MAX).collect();
        format!("{cut}…")
    } else {
        masked
    }
}

/// Characters up to the quote that closes `open`, None when it never closes.
/// A backslash escapes the next character, as in `Debug` output.
fn quoted_len(rest: &[char], open: char) -> Option<usize> {
    let closes = |c: char| match open {
        // German „…“, English “…”
        '„' | '“' => c == '“' || c == '”',
        '«' => c == '»',
        o => c == o,
    };
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            '\\' => i += 2,
            // kann's, don't: an apostrophe inside a word closes nothing
            '\'' if open == '\'' && i > 0 && rest[i - 1].is_alphanumeric() && rest.get(i + 1).is_some_and(|n| n.is_alphanumeric()) => i += 1,
            // after a space an apostrophe opens a quote rather than closing one
            '\'' if open == '\'' && i > 0 && rest[i - 1].is_whitespace() => i += 1,
            c if closes(c) => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Words that look like secrets: provider key prefixes, bearer tokens and long
/// runs of key characters.
fn mask_keys(text: &str) -> String {
    let mut out = Vec::new();
    let mut next_is_secret = false;
    for word in text.split_inclusive([' ', '=', ':', '&', ',']) {
        let bare = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
        if next_is_secret {
            // spaces between the name and the value
            if word.trim().is_empty() {
                out.push(word.to_string());
                continue;
            }
            // "Authorization: Bearer abc", "token=Bearer abc": the scheme is no secret, the credential follows
            if ["bearer", "basic"].iter().any(|k| bare.eq_ignore_ascii_case(k)) {
                out.push(word.to_string());
                continue;
            }
            // the whole value up to the next space, even if it holds ':', '=', ',' or '&'
            let ends = word.ends_with(char::is_whitespace);
            out.push(if ends { "[key removed] ".into() } else { "[key removed]".into() });
            next_is_secret = !ends;
            continue;
        }
        if bare.is_empty() {
            out.push(word.to_string());
            continue;
        }
        let keyish = bare.len() >= 24 && bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') && bare.chars().any(|c| c.is_ascii_digit());
        let prefixed = ["sk-", "sk_", "xoxb-", "xoxp-", "ghp_", "gho_", "github_pat_", "glpat-", "AIza", "AKIA", "hf_"]
            .iter()
            .any(|p| bare.starts_with(p) && bare.len() > 12);
        // a JSON web token: three base64 parts with dots, the first always starting like this
        let jwt = bare.starts_with("eyJ") && bare.len() > 30 && bare.matches('.').count() >= 2;
        if keyish || prefixed || jwt {
            out.push(word.replace(bare, "[key removed]"));
        } else {
            out.push(word.to_string());
        }
        // the last name in the word: "url?api_key=" names api_key; a name
        // like that only counts when a value is assigned to it
        let name = bare.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_').next().unwrap_or(bare);
        let assigns = word.trim_end().ends_with(['=', ':']);
        let is = |names: &[&str]| names.iter().any(|k| name.eq_ignore_ascii_case(k));
        next_is_secret = is(&["bearer", "basic"]) || (assigns && secret_name(name));
    }
    let mut s = out.concat();
    // consecutive pieces of one value read as a single mark
    while s.contains("[key removed][key removed]") {
        s = s.replace("[key removed][key removed]", "[key removed]");
    }
    s
}

/// A name whose value is a secret: `key`, `authorization` and the like, and
/// every name that ends in one of them (`access_token`, `client_secret`,
/// `x-api-key`). `max_tokens` and `hotkey` are none.
fn secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["key", "authorization", "pwd"].contains(&n.as_str())
        || ["token", "secret", "password", "passwd", "apikey", "_key", "-key"].iter().any(|s| n.ends_with(s))
}

/// `scheme://user:password@host` without the part before the `@`. Only up
/// to the end of the host: an `@` later in a path is no credential.
fn mask_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let host_end = tail.find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace() || c == '"' || c == '\'').unwrap_or(tail.len());
        match tail[..host_end].rfind('@') {
            Some(at) => {
                out.push_str("[key removed]");
                rest = &tail[at..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// UTC date and time of `t`: year, month, day, hour, minute, second.
fn civil(t: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant's days-from-civil, inverted
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (rem / 3600) as u32, (rem % 3600 / 60) as u32, (rem % 60) as u32)
}

/// `2026-11-14T03:12:45Z`.
pub fn rfc3339(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = civil(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn report(secs: u64, message: &str) -> Report {
        Report {
            program: "nurvoiced".into(),
            version: "0.1.0".into(),
            time: at(secs),
            platform: "linux x86_64".into(),
            thread: "worker".into(),
            location: "crates/nurvoiced/src/service.rs:12:5".into(),
            message: message.into(),
            backtrace: "   0: std::backtrace\n   1: nurvoiced::service::run".into(),
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nv-crash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn times_are_utc_rfc3339() {
        assert_eq!(rfc3339(at(0)), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(at(951_782_400)), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(at(1_794_626_565)), "2026-11-14T03:22:45Z");
        assert_eq!(report(1_794_626_565, "x").file_name(42), "nurvoiced-20261114T032245Z-42.txt");
    }

    #[test]
    fn the_file_format_is_fixed() {
        let text = report(1_794_626_565, "called `Option::unwrap()` on a `None` value").render();
        let expected = "NurVoice crash report\nprogram: nurvoiced\nversion: 0.1.0\ntime: 2026-11-14T03:22:45Z\n\
                        platform: linux x86_64\nthread: worker\nlocation: crates/nurvoiced/src/service.rs:12:5\n\
                        message: called `Option::unwrap()` on a `None` value\n\nbacktrace:\n   0: std::backtrace\n   1: nurvoiced::service::run\n";
        assert_eq!(text, expected);
        let info = parse("f.txt", &text).unwrap();
        assert_eq!(
            info,
            CrashInfo {
                file: "f.txt".into(),
                program: "nurvoiced".into(),
                version: "0.1.0".into(),
                time: "2026-11-14T03:22:45Z".into(),
                message: "called `Option::unwrap()` on a `None` value".into(),
            }
        );
        assert_eq!(parse("x.txt", "something else\nprogram: x"), None);
    }

    #[test]
    fn what_was_said_does_not_end_up_in_a_report() {
        // str slicing panics quote the whole string, a transcript for example
        let said = "Morgen um zehn treffe ich Maria wegen der Wohnung in der Gartenstraße";
        let msg = format!("byte index 7 is not a char boundary; it is inside 'ü' (bytes 6..8) of `{said}`");
        let text = report(1, &format!("{msg}\nsecond line")).render();
        assert!(!text.contains("Wohnung"), "{text}");
        assert!(text.contains("of `[69 characters removed]`"), "{text}");
        assert!(text.contains("it is inside 'ü'"), "short quotes stay: {text}");
        assert!(!text.contains("\nsecond line"), "the message stays on one line");
        assert_eq!(scrub("/home/alex/x and \"/home/alex/y\"", Some("/home/alex")), "~/x and \"~/y\"");
        assert_eq!(scrub("Authorization: Bearer abc.def", None), "Authorization: Bearer [key removed]");
        assert_eq!(scrub("key sk-ant-api03-AbCdEf123456 failed", None), "key [key removed] failed");
        assert_eq!(scrub("the key is missing", None), "the key is missing");
        assert_eq!(scrub("Authorization: Basic dXNlcjpw:YXNz=,x&y next", None), "Authorization: Basic [key removed] next");
        assert_eq!(scrub("password=a:b=c,d&e done", None), "password=[key removed] done");
        assert!(!scrub("token=Bearer abc.def", None).contains("abc.def"));
        let s = scrub(&format!("'Peter's '{said}' end"), None);
        assert!(!s.contains("Wohnung"), "{s}");
        let s = scrub(&format!("es kann's 'nicht {}' sein", "lang ".repeat(12)), None);
        assert!(!s.contains("lang lang"), "{s}");
        assert_eq!(scrub("run 3 of 4", None), "run 3 of 4");
        // escaped quotes inside Debug strings do not end the quote early
        let dbg = format!("Err(Parse(\"he said \\\"ok\\\" and then: {said}\"))");
        assert!(!scrub(&dbg, None).contains("Wohnung"), "{}", scrub(&dbg, None));
        // an unclosed quote hides the rest, both kinds of typographic quotes close
        assert!(!scrub(&format!("answer: \"{said}"), None).contains("Wohnung"));
        assert!(!scrub(&format!("„{said}“ and “{said}”"), None).contains("Wohnung"));
        assert_eq!(scrub("url?api_key=abc123&token=xyz", None), "url?api_key=[key removed]");
        assert_eq!(scrub("password: hunter2", None), "password: [key removed]");
        assert_eq!(scrub("GET https://alex:geheim@host.example/v1?x=1 failed", None), "GET https://[key removed]@host.example/v1?x=1 failed");
        assert_eq!(scrub("see https://host.example/users/@alex", None), "see https://host.example/users/@alex");
        assert_eq!(scrub("access_token=abc client_secret: def", None), "access_token=[key removed] client_secret: [key removed]");
        assert_eq!(scrub("max_tokens: 512, hotkey: f13", None), "max_tokens: 512, hotkey: f13");
        assert_eq!(scrub("got eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.c2lnbmF0dXJl back", None), "got [key removed] back"); // gitleaks:allow (made up)
        assert_eq!(scrub("can't open /dev/uinput: Permission denied (os error 13), giving up", None), "can't open /dev/uinput: Permission denied (os error 13), giving up");
        assert!(scrub(&"x".repeat(2000), None).chars().count() <= MESSAGE_MAX + 1);
    }

    #[test]
    fn written_reports_are_listed_pruned_and_reported_once_seen() {
        let dir = tmp("list");
        for i in 0..(KEEP as u64 + 3) {
            write(&dir, &report(1_794_626_565 + i, &format!("panic {i}"))).unwrap();
        }
        std::fs::write(dir.join("notes.txt"), "not a report").unwrap();
        let all = list(&dir);
        assert_eq!(all.len(), KEEP, "the oldest went");
        assert_eq!(all.last().unwrap().1.message, format!("panic {}", KEEP + 2));
        assert_eq!(all[0].1.message, "panic 3");
        let now = at(1_794_626_565 + 86400);
        let newest = last_unseen(&dir, now).expect("a fresh crash is reported");
        assert_eq!(newest.message, format!("panic {}", KEEP + 2));
        assert_eq!(last_unseen(&dir, at(1_794_626_565) + RECENT + Duration::from_secs(86400)), None, "too old");
        mark_seen(&dir, &newest.file).unwrap();
        assert_eq!(last_unseen(&dir, now), None, "seen");
        write(&dir, &report(1_794_626_565 + 100, "again")).unwrap();
        assert_eq!(last_unseen(&dir, now).unwrap().message, "again");
        assert_eq!(last_unseen(&tmp("none"), now), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_hook_writes_a_report_and_keeps_the_previous_hook() {
        // the hook writes to paths::crash_dir(), which follows NURVOICE_DATA_DIR;
        // run it in a child process so this test's environment stays untouched
        if std::env::var_os("NV_CRASH_CHILD").is_some() {
            install("crash-test", "9.9.9");
            let _ = std::thread::Builder::new().name("boom".into()).spawn(|| panic!("test panic {}", 7)).unwrap().join();
            return;
        }
        let dir = tmp("hook");
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--exact", "crash::tests::the_hook_writes_a_report_and_keeps_the_previous_hook", "--nocapture"])
            .env("NV_CRASH_CHILD", "1")
            .env("NURVOICE_DATA_DIR", &dir)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("test panic 7"), "the default hook still prints: {stderr}");
        let all = list(&dir.join("crashes"));
        assert_eq!(all.len(), 1, "{stderr}");
        let text = std::fs::read_to_string(&all[0].0).unwrap();
        assert_eq!(all[0].1.program, "crash-test");
        assert_eq!(all[0].1.version, "9.9.9");
        assert_eq!(all[0].1.message, "test panic 7");
        assert!(text.contains("\nthread: boom\n") && text.contains("\nlocation: ") && text.contains("crash.rs:"), "{text}");
        assert!(text.contains(&format!("\nplatform: {} {}", std::env::consts::OS, std::env::consts::ARCH)), "{text}");
        assert!(text.contains("\nbacktrace:\n"), "{text}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
