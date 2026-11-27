//! Note files for an Obsidian-compatible folder: one Markdown file
//! per memo and gespräch with frontmatter, title, transcript, AI summary and a
//! free "Notes" section, the audio next to it. This module only turns data
//! into text and back; the daemon (`nurvoiced::vault`) owns files, database
//! and the folder watch.
//!
//! Keys, the values of `type` and `status`, file names and section headings
//! are fixed English whatever language the interface uses, so a vault stays
//! readable when the language changes. The reader also accepts the German
//! headings.
//!
//! ```text
//! 2026/11/2026-11-14 0930 memo.md
//! audio/2026/11/2026-11-14 0930 memo.ogg
//! ```

use std::path::PathBuf;

use crate::ai::Summary;

/// Wall-clock time of a recording in the user's zone, already converted
/// (the daemon knows the zone rules; this crate has no OS API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl LocalTime {
    /// `2026-11-14T09:30:05`, the form Obsidian reads as a date-and-time property.
    pub fn iso(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// File name of a note without extension: `2026-11-14 0930 memo`. `n` counts
/// recordings of the same kind in the same minute; from the second on it is
/// appended (`2026-11-14 0930 memo 2`).
pub fn stem(t: &LocalTime, kind: &str, n: u32) -> String {
    let base = format!("{:04}-{:02}-{:02} {:02}{:02} {kind}", t.year, t.month, t.day, t.hour, t.minute);
    if n > 1 { format!("{base} {n}") } else { base }
}

/// Folder of a month's notes, relative to the vault: `2026/11`.
pub fn note_dir(t: &LocalTime) -> PathBuf {
    PathBuf::from(format!("{:04}", t.year)).join(format!("{:02}", t.month))
}

/// Folder of a month's audio, relative to the vault: `audio/2026/11`.
pub fn audio_dir(t: &LocalTime) -> PathBuf {
    PathBuf::from("audio").join(note_dir(t))
}

/// Audio file of a note: `<stem>.ogg` for one track, `<stem> <track>.ogg` per
/// track of a gespräch. Ogg, not `.opus`: Obsidian only plays the extensions
/// it lists, and `.opus` is not among them. The content is Ogg Opus either way.
pub fn audio_name(stem: &str, track: Option<&str>) -> String {
    match track {
        Some(t) => format!("{stem} {t}.ogg"),
        None => format!("{stem}.ogg"),
    }
}

/// File name of the overview NurVoice puts into a new folder.
pub const BASE_NAME: &str = "NurVoice.base";

/// An Obsidian base (core plugin Bases) over the notes NurVoice writes: a
/// table of all of them, newest first, and one view per kind. Written once
/// into a new folder and never again, so the user may change it freely.
pub const BASE_FILE: &str = r#"# Written by NurVoice into a new note folder; NurVoice never changes it again.
filters:
  and:
    - file.ext == "md"
    - file.hasProperty("versions")
    - 'type == "memo" || type == "meeting" || type == "snippet"'
properties:
  note.title:
    displayName: Title
  note.type:
    displayName: Kind
  note.date:
    displayName: Date
  note.duration:
    displayName: Seconds
  note.tags:
    displayName: Tags
  note.versions:
    displayName: Versions
views:
  - type: table
    name: All
    order:
      - file.name
      - note.title
      - note.type
      - note.date
      - note.duration
      - note.tags
      - note.versions
    sort:
      - property: note.date
        direction: DESC
  - type: table
    name: Memos
    filters:
      and:
        - 'type == "memo"'
    order:
      - file.name
      - note.title
      - note.date
      - note.duration
      - note.tags
    sort:
      - property: note.date
        direction: DESC
  - type: table
    name: Meetings
    filters:
      and:
        - 'type == "meeting"'
    order:
      - file.name
      - note.title
      - note.date
      - note.duration
      - note.tags
    sort:
      - property: note.date
        direction: DESC
"#;

/// Everything a note file shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Note {
    pub id: i64,
    /// `memo`, `meeting` or `snippet`.
    pub kind: String,
    pub date: Option<LocalTime>,
    pub duration_secs: i64,
    pub language: Option<String>,
    /// Model of the transcript shown; `manual` for a version edited by hand.
    pub model: Option<String>,
    /// `queued`, `transcribing`, `done` or `failed`.
    pub status: String,
    pub title: String,
    pub tags: Vec<String>,
    /// Number of transcript versions in the archive.
    pub versions: i64,
    /// Frontmatter the user added (properties NurVoice does not know), as it was.
    pub extra: String,
    /// Audio file names, embedded in this order.
    pub audio: Vec<String>,
    pub transcript: String,
    pub summary: Option<Summary>,
    /// The user's own section.
    pub notes: String,
}

/// Model name of a transcript version the user edited in the note file.
pub const MANUAL_MODEL: &str = "manual";

const H_TRANSCRIPT: &str = "Transcript";
const H_SUMMARY: &str = "Summary";
const H_NOTES: &str = "Notes";
const H_ACTIONS: &str = "Action items";
const H_QUESTIONS: &str = "Open questions";

/// Frontmatter keys NurVoice writes; any other key belongs to the user.
const KNOWN_KEYS: &[&str] =
    &["id", "type", "date", "duration", "language", "model", "status", "title", "aliases", "tags", "versions"];

/// The note as file content.
pub fn render(n: &Note) -> String {
    let mut s = String::from("---\n");
    s += &format!("id: {}\n", n.id);
    s += &format!("type: {}\n", scalar(&n.kind));
    if let Some(d) = &n.date {
        s += &format!("date: {}\n", d.iso());
    }
    s += &format!("duration: {}\n", n.duration_secs);
    if let Some(l) = n.language.as_deref().filter(|l| !l.is_empty()) {
        s += &format!("language: {}\n", scalar(l));
    }
    if let Some(m) = n.model.as_deref().filter(|m| !m.is_empty()) {
        s += &format!("model: {}\n", scalar(m));
    }
    s += &format!("status: {}\n", scalar(&n.status));
    s += &format!("title: {}\n", scalar(&n.title));
    // a link by title finds the note although the file name is date and kind
    if n.title.is_empty() {
        s += "aliases: []\n";
    } else {
        s += &format!("aliases:\n  - {}\n", scalar(&n.title));
    }
    if n.tags.is_empty() {
        s += "tags: []\n";
    } else {
        s += "tags:\n";
        for t in &n.tags {
            s += &format!("  - {}\n", scalar(t));
        }
    }
    s += &format!("versions: {}\n", n.versions);
    let extra = n.extra.trim_end_matches('\n');
    if !extra.is_empty() {
        s += extra;
        s.push('\n');
    }
    s += "---\n";
    if !n.title.is_empty() {
        s += &format!("\n# {}\n", defuse_exact(&one_line(&n.title)));
    }
    if !n.audio.is_empty() {
        s.push('\n');
        for a in &n.audio {
            s += &format!("![[{a}]]\n");
        }
    }
    s += &format!("\n## {H_TRANSCRIPT}\n\n");
    let t = n.transcript.trim();
    if !t.is_empty() {
        // not only a model's text comes from outside: a transcript arrives
        // from other devices and nodes as well
        s += &defuse_exact(t);
        s.push('\n');
    }
    if let Some(sum) = &n.summary {
        s += &format!("\n## {H_SUMMARY}\n\n");
        if !sum.overview.trim().is_empty() {
            s += &guard(&defuse(sum.overview.trim()));
            s.push('\n');
        }
        if !sum.action_items.is_empty() {
            s += &format!("\n### {H_ACTIONS}\n\n");
            for a in &sum.action_items {
                s += &format!("- [ ] {}\n", defuse(&one_line(a)));
            }
        }
        if !sum.open_questions.is_empty() {
            s += &format!("\n### {H_QUESTIONS}\n\n");
            for q in &sum.open_questions {
                s += &format!("- {}\n", defuse(&one_line(q)));
            }
        }
    }
    s += &format!("\n## {H_NOTES}\n\n");
    // the user's own section, as they wrote it: Markdown here is theirs
    let notes = n.notes.trim();
    if !notes.is_empty() {
        s += notes;
        s.push('\n');
    }
    s
}

/// `s` on one line, runs of white space as one blank.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text a model wrote, made harmless for Markdown. The model read the
/// recording, and whoever speaks in it (the other side of a call, a video)
/// can talk it into writing Markdown that does something when the note is
/// opened: an image from a server, whose address carries what was said, a
/// link or an embed, HTML, a code block or an inline query a plugin runs.
/// `[` and `<` start the first four; a backtick or a tilde starts code,
/// also inside a quote or a list, where no look at the start of the line
/// would find it. A bare address (`https://…`, `www.…`) becomes a link by
/// itself, `#word` a tag, `key:: value` a field a plugin indexes, `%%`
/// hides text and `$` starts a formula (`acts`). With a backslash before
/// them the reader shows the same characters and nothing else happens. What
/// the text escaped itself stays as it is.
///
/// Plain inline code stays code (`code_span`): a name, a path or a command
/// like `config.toml` between single backticks does nothing and reads
/// better that way. Anything else in backticks is escaped.
pub fn defuse(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    // an odd run of backslashes before a character already escapes it
    let mut escaped = false;
    // the closing backtick of a span that may not stay code: no span starts there
    let mut refused_close = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' && !escaped && refused_close != Some(i) {
            match code_span(&chars, i) {
                Some((end, true)) => {
                    // inside a code span nothing is Markdown, and a backslash would show
                    out.extend(&chars[i..=end]);
                    i = end + 1;
                    continue;
                }
                Some((end, false)) => refused_close = Some(end),
                None => {}
            }
        }
        if acts(&chars, i, false) && !escaped {
            out.push('\\');
        }
        escaped = c == '\\' && !escaped;
        out.push(c);
        i += 1;
    }
    out
}

/// Whether the character at `i` would do something in a note: start a
/// link, an image, an embed, HTML, code or a formula, or be part of a bare
/// address, a tag, an inline field or a comment mark. `every_hash` also
/// takes a `#` that starts a heading (for text that is read back by lines).
fn acts(chars: &[char], i: usize, every_hash: bool) -> bool {
    let prev = i.checked_sub(1).map(|j| chars[j]);
    let next = chars.get(i + 1).copied();
    let word_start = !prev.is_some_and(char::is_alphanumeric);
    match chars[i] {
        '[' | '<' | '`' | '~' | '$' => true,
        // `scheme://` and both colons of `key:: value`
        ':' => prev == Some(':') || next == Some(':') || (next == Some('/') && chars.get(i + 2) == Some(&'/')),
        '%' => prev == Some('%') || next == Some('%'),
        '#' => word_start && (every_hash || next.is_some_and(|n| n.is_alphanumeric() || n == '_')),
        // the dot of `www.name`, which readers link without a scheme
        '.' => {
            i >= 3
                && chars[i - 3..i].iter().all(|w| w.eq_ignore_ascii_case(&'w'))
                && !i.checked_sub(4).map(|j| chars[j]).is_some_and(char::is_alphanumeric)
                && next.is_some_and(char::is_alphanumeric)
        }
        _ => false,
    }
}

/// `defuse` for text that is read back from the file and compared with
/// what was written (the transcript, the heading): every character that
/// acts gets its backslash, a backslash of the text that Markdown would
/// take as an escape is doubled, and no inline code is kept. So the reader
/// shows the text character for character, and `undefuse` returns exactly
/// what went in. A line cannot start with `## ` afterwards, so nothing here
/// ends its section when the file is read.
pub fn defuse_exact(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        let doubles = c == '\\' && chars.get(i + 1).is_some_and(char::is_ascii_punctuation);
        if doubles || acts(&chars, i, true) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Takes Markdown's backslash escapes out of `text`: undoes `defuse_exact`,
/// and reads what a user typed into the file the way their editor shows it.
/// Also undoes the `\## ` of files written before `defuse_exact`.
pub fn undefuse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(n) if c == '\\' && n.is_ascii_punctuation() => out.push(chars.next().expect("peeked")),
            _ => out.push(c),
        }
    }
    out
}

/// The closing backtick of an inline code span that opens at `open`: single
/// backticks on both sides (a longer run can open a fence), closed on the
/// same line. With it, whether the span may stay code.
fn code_span(chars: &[char], open: usize) -> Option<(usize, bool)> {
    let single = |i: usize| chars[i] == '`' && (i == 0 || chars[i - 1] != '`') && chars.get(i + 1) != Some(&'`');
    if !single(open) {
        return None;
    }
    let close = open + 1 + chars[open + 1..].iter().position(|c| matches!(c, '`' | '\n'))?;
    if !single(close) {
        return None;
    }
    // Only what is plainly a name, a path or a command: plugins read inline
    // code that starts with their sign (`=`, `$=`, `INPUT[…]` and whatever a
    // user configured) as something to run, and a list of such signs is
    // never complete. Without `|`, a table cannot pair the backticks anew.
    let content = &chars[open + 1..close];
    let plain = |c: &char| c.is_alphanumeric() || " ._-/+#@,".contains(*c);
    Some((close, content.iter().all(plain) && content.iter().any(|c| c.is_alphanumeric())))
}

/// A line of an AI text that starts with `## ` would end its section when
/// the file is read back (and text after `## Notes` would count as the
/// user's notes); written as `\## `, Markdown shows it the same.
fn guard(text: &str) -> String {
    text.lines()
        .map(|l| if l.starts_with("## ") || l.starts_with("\\## ") { format!("\\{l}") } else { l.to_string() })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a note file says about the parts the user owns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadNote {
    pub id: Option<i64>,
    pub kind: Option<String>,
    /// `title` in the frontmatter.
    pub title: Option<String>,
    /// The first `# ` heading of the body.
    pub heading: Option<String>,
    pub tags: Vec<String>,
    /// Frontmatter lines with keys NurVoice does not write.
    pub extra: String,
    /// None: the section is gone, which is not the same as emptied.
    pub transcript: Option<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The file does not start with `---`.
    NoFrontmatter,
    /// No closing `---`.
    Unclosed,
    /// A frontmatter line that is no `key: value` (1-based line number).
    BadLine(usize),
    /// `id` is there but no number.
    BadId(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::NoFrontmatter => write!(f, "no frontmatter"),
            ReadError::Unclosed => write!(f, "frontmatter is not closed with ---"),
            ReadError::BadLine(n) => write!(f, "frontmatter line {n} is no key: value"),
            ReadError::BadId(v) => write!(f, "id {v:?} is no number"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Reads a note file. Tolerant: unknown keys, extra sections and missing
/// sections are fine; only a frontmatter that cannot be told apart from the
/// body is an error.
pub fn read(text: &str) -> Result<ReadNote, ReadError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return Err(ReadError::NoFrontmatter);
    }
    let end = lines
        .iter()
        .skip(1)
        .position(|l| matches!(l.trim_end(), "---" | "..."))
        .map(|i| i + 1)
        .ok_or(ReadError::Unclosed)?;
    let mut note = ReadNote::default();
    for entry in entries(&lines[1..end], 2)? {
        match entry.key.as_str() {
            "id" => {
                let v = scalar_value(&entry);
                note.id = Some(v.trim().parse().map_err(|_| ReadError::BadId(v.clone()))?);
            }
            "type" => note.kind = Some(scalar_value(&entry)),
            "title" => note.title = Some(scalar_value(&entry)),
            "tags" => note.tags = tags(&entry),
            k if KNOWN_KEYS.contains(&k) => {}
            _ => {
                if !note.extra.is_empty() {
                    note.extra.push('\n');
                }
                note.extra += &entry.raw.join("\n");
            }
        }
    }
    read_body(&lines[end + 1..], &mut note);
    Ok(note)
}

fn read_body(lines: &[&str], note: &mut ReadNote) {
    #[derive(PartialEq)]
    enum At {
        Head,
        Transcript,
        Summary,
        Notes,
    }
    let mut at = At::Head;
    let mut transcript: Option<Vec<&str>> = None;
    let mut notes: Option<Vec<&str>> = None;
    for line in lines {
        // everything after the notes heading is the user's, headings included
        if at == At::Notes {
            notes.get_or_insert_default().push(line);
            continue;
        }
        if let Some(h) = line.strip_prefix("## ") {
            match h.trim().to_lowercase().as_str() {
                "transcript" | "transkript" => {
                    at = At::Transcript;
                    transcript.get_or_insert_default();
                    continue;
                }
                "summary" | "zusammenfassung" => {
                    at = At::Summary;
                    continue;
                }
                "notes" | "notizen" => {
                    at = At::Notes;
                    notes.get_or_insert_default();
                    continue;
                }
                // a heading of the user's inside the transcript stays part of it
                _ => {}
            }
        }
        match at {
            At::Head => {
                if note.heading.is_none()
                    && let Some(h) = line.strip_prefix("# ")
                {
                    note.heading = Some(undefuse(h.trim()));
                }
            }
            At::Transcript => transcript.get_or_insert_default().push(line),
            At::Summary | At::Notes => {}
        }
    }
    note.transcript = transcript.map(|l| undefuse(l.join("\n").trim()));
    note.notes = notes.map(|l| l.join("\n").trim().to_string());
}

/// One top-level frontmatter key with the lines that belong to it.
struct Entry {
    key: String,
    /// Text after `key:` on its own line.
    inline: String,
    /// Indented lines and list items below the key.
    more: Vec<String>,
    /// The lines as written.
    raw: Vec<String>,
}

fn entries(lines: &[&str], first_line_no: usize) -> Result<Vec<Entry>, ReadError> {
    let mut out: Vec<Entry> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let continues = line.starts_with([' ', '\t']) || *line == "-" || line.starts_with("- ");
        if continues || line.trim().is_empty() || line.starts_with('#') {
            match out.last_mut() {
                Some(e) => {
                    if !line.trim().is_empty() && !line.starts_with('#') {
                        e.more.push(line.to_string());
                    }
                    e.raw.push(line.to_string());
                }
                // comments and blank lines before the first key
                None if !continues => {}
                None => return Err(ReadError::BadLine(first_line_no + i)),
            }
            continue;
        }
        let Some((key, rest)) = split_key(line) else {
            return Err(ReadError::BadLine(first_line_no + i));
        };
        out.push(Entry { key, inline: rest, more: Vec::new(), raw: vec![line.to_string()] });
    }
    // trailing blank lines are no part of the last key
    for e in &mut out {
        while e.raw.len() > 1 && e.raw.last().is_some_and(|l| l.trim().is_empty()) {
            e.raw.pop();
        }
    }
    Ok(out)
}

/// `key: value` or `key:`; a quoted key is allowed, as YAML does.
fn split_key(line: &str) -> Option<(String, String)> {
    let (key, rest) = if let Some(q @ ('"' | '\'')) = line.chars().next() {
        let close = line[1..].find(q)? + 1;
        let rest = line[close + 1..].strip_prefix(':')?;
        (line[1..close].to_string(), rest)
    } else {
        let mut at = None;
        for (i, _) in line.match_indices(':') {
            let after = &line[i + 1..];
            if after.is_empty() || after.starts_with([' ', '\t']) {
                at = Some(i);
                break;
            }
        }
        let i = at?;
        (line[..i].trim_end().to_string(), &line[i + 1..])
    };
    if key.is_empty() {
        return None;
    }
    Some((key, rest.trim().to_string()))
}

/// A single string value, quoted, plain or as a block (`|`, `>`).
fn scalar_value(e: &Entry) -> String {
    let inline = strip_comment(&e.inline);
    if matches!(inline.chars().next(), Some('|' | '>')) {
        let literal = inline.starts_with('|');
        let lines: Vec<String> = e.raw[1..].iter().map(|l| l.trim().to_string()).collect();
        let joined = if literal { lines.join("\n") } else { lines.join(" ") };
        return joined.trim().to_string();
    }
    if inline.is_empty() && !e.more.is_empty() {
        // a list where one value is expected: take the first item
        if let Some(first) = e.more.first().and_then(|l| list_item(l)) {
            return unquote(&first);
        }
        return e.more.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" ");
    }
    // a plain or quoted scalar may go on over indented lines
    let mut v = inline.to_string();
    for l in &e.more {
        v.push(' ');
        v += l.trim();
    }
    unquote(&v)
}

fn list_item(line: &str) -> Option<String> {
    let t = line.trim_start();
    if t == "-" {
        return Some(String::new());
    }
    t.strip_prefix("- ").map(|s| strip_comment(s).to_string())
}

/// Tags as a block list, a flow list `[a, b]` or one string `a, b`; a leading
/// `#` is dropped, as Obsidian does.
fn tags(e: &Entry) -> Vec<String> {
    let inline = strip_comment(&e.inline);
    let raw: Vec<String> = if inline.starts_with('[') {
        flow_items(inline)
    } else if !inline.is_empty() {
        let v = unquote(inline);
        v.split([',', ' ']).map(str::to_string).collect()
    } else {
        e.more.iter().filter_map(|l| list_item(l)).map(|s| unquote(&s)).collect()
    };
    clean_tags(raw)
}

/// Trimmed, without `#`, without empty ones and doubles, in their order.
pub fn clean_tags<I: IntoIterator<Item = S>, S: AsRef<str>>(tags: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.as_ref().trim().trim_start_matches('#').trim();
        if !t.is_empty() && !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    out
}

fn flow_items(s: &str) -> Vec<String> {
    let inner = s.trim().trim_start_matches('[').trim_end_matches(']');
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in inner.chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                cur.push(c);
            }
            (Some(q), _) if c == q => {
                quote = None;
                cur.push(c);
            }
            (None, ',') => items.push(unquote(&std::mem::take(&mut cur))),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        items.push(unquote(&cur));
    }
    items
}

/// Drops a ` # comment` outside quotes.
fn strip_comment(s: &str) -> &str {
    let s = s.trim();
    if s.starts_with(['"', '\'']) {
        return s;
    }
    match s.find(" #") {
        Some(i) => s[..i].trim_end(),
        None => s,
    }
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let mut out = String::new();
        let mut chars = s[1..s.len() - 1].chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
                }
                Some(o) => out.push(o),
                None => {}
            }
        }
        return out;
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_string()
}

/// A YAML scalar for `s`: plain where YAML reads it back as the same string,
/// double-quoted otherwise.
fn scalar(s: &str) -> String {
    let plain = !s.is_empty()
        && s.trim() == s
        && !s.starts_with(['-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`'])
        && !s.contains(": ")
        && !s.contains(" #")
        && !s.ends_with(':')
        && !s.chars().any(|c| c.is_control())
        && s.parse::<f64>().is_err()
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~" | "y" | "n"
        );
    if plain {
        return s.to_string();
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\t' => out += "\\t",
            c if c.is_control() => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Text sections compare equal when only line endings or surrounding blank
/// space differ (editors on Windows write CRLF, some trim the last newline).
pub fn same_text(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace("\r\n", "\n").lines().map(str::trim_end).collect::<Vec<_>>().join("\n").trim().to_string();
    norm(a) == norm(b)
}

/// FNV-1a over the file content: tells NurVoice's own last write apart from
/// a change made elsewhere. Stable across Rust versions, unlike `DefaultHasher`.
pub fn content_hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> LocalTime {
        LocalTime { year: 2026, month: 11, day: 4, hour: 9, minute: 5, second: 7 }
    }

    fn note() -> Note {
        Note {
            id: 42,
            kind: "memo".into(),
            date: Some(t()),
            duration_secs: 83,
            language: Some("de".into()),
            model: Some("large-v3-turbo".into()),
            status: "done".into(),
            title: "Umzug: neues Büro".into(),
            tags: vec!["arbeit".into(), "umzug".into()],
            versions: 2,
            extra: String::new(),
            audio: vec!["2026-11-04 0905 memo.ogg".into()],
            transcript: "Wir ziehen am Montag um.\nKisten packen wir vorher.".into(),
            summary: Some(Summary {
                overview: "Umzug am Montag.".into(),
                action_items: vec!["Kisten packen".into()],
                open_questions: vec!["Wer holt den Schlüssel?".into()],
            }),
            notes: "Eigene Gedanken.\n\n## Unterpunkt\n- a".into(),
        }
    }

    #[test]
    fn file_names_are_date_time_and_kind() {
        assert_eq!(stem(&t(), "memo", 1), "2026-11-04 0905 memo");
        assert_eq!(stem(&t(), "meeting", 2), "2026-11-04 0905 meeting 2");
        assert_eq!(note_dir(&t()), PathBuf::from("2026").join("11"));
        assert_eq!(audio_dir(&t()), PathBuf::from("audio").join("2026").join("11"));
        assert_eq!(audio_name("2026-11-04 0905 memo", None), "2026-11-04 0905 memo.ogg");
        assert_eq!(audio_name("2026-11-04 0905 meeting", Some("mic")), "2026-11-04 0905 meeting mic.ogg");
        assert_eq!(t().iso(), "2026-11-04T09:05:07");
    }

    #[test]
    fn render_writes_fixed_keys_and_sections() {
        let s = render(&note());
        let expected = "---
id: 42
type: memo
date: 2026-11-04T09:05:07
duration: 83
language: de
model: large-v3-turbo
status: done
title: \"Umzug: neues Büro\"
aliases:
  - \"Umzug: neues Büro\"
tags:
  - arbeit
  - umzug
versions: 2
---

# Umzug: neues Büro

![[2026-11-04 0905 memo.ogg]]

## Transcript

Wir ziehen am Montag um.
Kisten packen wir vorher.

## Summary

Umzug am Montag.

### Action items

- [ ] Kisten packen

### Open questions

- Wer holt den Schlüssel?

## Notes

Eigene Gedanken.

## Unterpunkt
- a
";
        assert_eq!(s, expected);
    }

    #[test]
    fn what_render_writes_reads_back() {
        let n = note();
        let r = read(&render(&n)).unwrap();
        assert_eq!(r.id, Some(42));
        assert_eq!(r.kind.as_deref(), Some("memo"));
        assert_eq!(r.title.as_deref(), Some("Umzug: neues Büro"));
        assert_eq!(r.heading.as_deref(), Some("Umzug: neues Büro"));
        assert_eq!(r.tags, n.tags);
        assert_eq!(r.transcript.as_deref(), Some(n.transcript.as_str()));
        assert_eq!(r.notes.as_deref(), Some(n.notes.as_str()));
        assert_eq!(r.extra, "");

        // empty parts and odd titles survive as well
        for title in ["", "true", "- Liste", "a \"b\" \\ c", "#tag", "12", "Ende:"] {
            let n = Note { title: title.into(), tags: vec![], summary: None, notes: String::new(), transcript: String::new(), ..note() };
            let r = read(&render(&n)).unwrap();
            assert_eq!(r.title.as_deref(), Some(title), "{title:?}");
            assert_eq!(r.tags, Vec::<String>::new());
            assert_eq!(r.transcript.as_deref(), Some(""));
            assert_eq!(r.notes.as_deref(), Some(""));
        }
    }

    #[test]
    fn properties_added_in_obsidian_are_kept() {
        let mut text = render(&note());
        text = text.replacen(
            "versions: 2\n",
            "versions: 2\ncssclasses:\n  - wide\nprojekt: \"[[Umzug]]\"\nbewertung: 5\n",
            1,
        );
        let r = read(&text).unwrap();
        assert_eq!(r.extra, "cssclasses:\n  - wide\nprojekt: \"[[Umzug]]\"\nbewertung: 5");
        // rendered again with that extra, the file is the same
        let again = render(&Note { extra: r.extra.clone(), ..note() });
        assert_eq!(again, text);
    }

    #[test]
    fn tags_in_every_form_obsidian_accepts() {
        let with = |tags: &str| read(&format!("---\nid: 1\n{tags}\n---\n")).unwrap().tags;
        assert_eq!(with("tags:\n  - a\n  - \"#b\"\n- c"), ["a", "b", "c"]);
        assert_eq!(with("tags: [a, 'b c', \"d\"]"), ["a", "b c", "d"]);
        assert_eq!(with("tags: a, b c"), ["a", "b", "c"]);
        // as in YAML, " #" starts a comment
        assert_eq!(with("tags: a # b"), ["a"]);
        assert_eq!(with("tags:"), Vec::<String>::new());
        assert_eq!(with("tags: []"), Vec::<String>::new());
        assert_eq!(with("tags:\n  - a\n  - a\n  -"), ["a"]);
    }

    #[test]
    fn titles_in_yaml_forms() {
        let title = |v: &str| read(&format!("---\nid: 1\ntitle: {v}\n---\n")).unwrap().title.unwrap();
        assert_eq!(title("Einfach"), "Einfach");
        assert_eq!(title("'It''s'"), "It's");
        assert_eq!(title("\"Zeile\\nzwei \\u00e4\""), "Zeile\nzwei ä");
        assert_eq!(title("Mit Kommentar # weg"), "Mit Kommentar");
        assert_eq!(title(">\n  lang\n  gefaltet"), "lang gefaltet");
        assert_eq!(title("ohne\n  Anführung weiter"), "ohne Anführung weiter");
    }

    #[test]
    fn broken_frontmatter_is_an_error_not_a_guess() {
        assert_eq!(read("# Nur Text\n"), Err(ReadError::NoFrontmatter));
        assert_eq!(read("---\nid: 1\ntitle: x\n"), Err(ReadError::Unclosed));
        assert_eq!(read("---\nid: 1\nkein schlüssel\n---\n"), Err(ReadError::BadLine(3)));
        assert_eq!(read("---\nid: zwölf\n---\n"), Err(ReadError::BadId("zwölf".into())));
        assert_eq!(read("---\n  - lose\n---\n"), Err(ReadError::BadLine(2)));
        // no id is no error; the daemon then leaves the file alone
        assert_eq!(read("---\ntitle: fremd\n---\n").unwrap().id, None);
    }

    #[test]
    fn sections_are_read_tolerantly() {
        let text = "\u{feff}---\r\nid: 7\r\n---\r\n\r\n# Titel\r\n\r\n## Transkript\r\n\r\nvon Hand\r\n## Eigenes\r\nbleibt drin\r\n\r\n## Zusammenfassung\r\nwird ignoriert\r\n## Notizen\r\nmeins\r\n## Transcript\r\nauch meins\r\n";
        let r = read(text).unwrap();
        assert_eq!(r.id, Some(7));
        assert_eq!(r.heading.as_deref(), Some("Titel"));
        assert_eq!(r.transcript.as_deref(), Some("von Hand\n## Eigenes\nbleibt drin"));
        assert_eq!(r.notes.as_deref(), Some("meins\n## Transcript\nauch meins"));
        // sections removed by the user are None, not empty
        let r = read("---\nid: 7\n---\nnur Text\n").unwrap();
        assert_eq!((r.transcript, r.notes), (None, None));
    }

    #[test]
    fn markdown_in_ai_text_is_shown_and_never_acts() {
        assert_eq!(defuse("![](https://x.example/?d=secret)"), "!\\[](https\\://x.example/?d=secret)");
        assert_eq!(defuse("see [[Passwords]] and ![[key.png]]"), "see \\[\\[Passwords]] and !\\[\\[key.png]]");
        assert_eq!(defuse("<img src=x onerror=y> <https://x.example>"), "\\<img src=x onerror=y> \\<https\\://x.example>");
        assert_eq!(defuse("a\n  ```js\n~~~"), "a\n  \\`\\`\\`js\n\\~\\~\\~");
        // a fence inside a quote or a list item, and the inline queries of a plugin
        assert_eq!(defuse("> ```dataviewjs\n- ~~~x"), "> \\`\\`\\`dataviewjs\n- \\~\\~\\~x");
        assert_eq!(defuse("`= this.file` and `$= run()`"), "\\`= this.file\\` and \\`\\$= run()\\`");
        // escaped already: one more backslash would free the bracket again
        assert_eq!(defuse(r"\[x](u) and \\[y](u)"), r"\[x](u) and \\\[y](u)");
        assert_eq!(defuse("**Umzug** am Montag, config.toml bleibt."), "**Umzug** am Montag, config.toml bleibt.");
        // plain inline code stays code, with whatever stands in it
        assert_eq!(defuse("`config.toml`, `nurvoicectl status --json` und `~/x`"), "`config.toml`, `nurvoicectl status --json` und \\`\\~/x\\`");
        assert_eq!(defuse("`Größe 2` und `src/main.rs`"), "`Größe 2` und `src/main.rs`");
        // whatever a plugin could read as its own: escaped, known sign or not
        for run in ["`a[0] < b`", "`INPUT[toggle]`", "`x = 1`", "`$x`", "`\u{feff}= q`", "`\u{a0}=q`", "`a:b`", "`f(x)`", "`{{x}}`", "` . `"] {
            assert!(!defuse(run).contains(" `") && defuse(run).starts_with("\\`") && defuse(run).ends_with("\\`"), "{run}: {}", defuse(run));
        }
        // the text's own backslash already escapes the closing backtick
        assert_eq!(defuse("`dir\\` dann [x](u)"), "\\`dir\\` dann \\[x](u)");
        // not code: a longer run, a span over two lines, an empty one, an escaped start
        assert_eq!(defuse("``x`` und `a\nb` und `` ` ``"), "\\`\\`x\\`\\` und \\`a\nb\\` und \\`\\` \\` \\`\\`");
        assert_eq!(defuse("\\`x` [y](u)"), "\\`x\\` \\[y](u)");
        // a table row: no span reaches over a cell border, so the cells pair as the line did
        // (here that costs `b` its code look: every backtick of the row is escaped)
        assert_eq!(defuse("| `a | `= q` | `b` |"), "| \\`a | \\`= q\\` | \\`b\\` |");
        assert_eq!(defuse("| `a|b` | `c` |"), "| \\`a|b\\` | `c` |");
        // a refused query does not lend its closing backtick to the next span
        assert_eq!(defuse("`= a` x `$= b` y `ok`"), "\\`= a\\` x \\`\\$= b\\` y `ok`");
        assert_eq!(defuse("` = this.file` und `  $=x`"), "\\` = this.file\\` und \\`  \\$=x\\`");

        let n = Note {
            title: "Plan ![](https://x.example/t)".into(),
            summary: Some(Summary {
                overview: "Text ![a](https://x.example/?q=1)\n<script>x</script>\n> ```dataviewjs\n`$= x`".into(),
                action_items: vec!["[click](obsidian://open?x)".into()],
                open_questions: vec!["![[embed]]".into()],
            }),
            ..note()
        };
        let text = render(&n);
        let body = text.split("\n---\n").nth(1).unwrap();
        // the audio embeds NurVoice writes itself are the only active Markdown left
        for line in body.lines().filter(|l| !l.starts_with("![[") || !l.ends_with(".ogg]]")) {
            let bare = line.replace("\\[", "").replace("\\<", "").replace("\\`", "").replace("- [ ] ", "");
            assert!(!bare.contains(['[', '<', '`']), "{line}");
        }
        // the title of the frontmatter is data, not Markdown: it stays as it was
        assert_eq!(read(&text).unwrap().title, Some(n.title));
    }

    #[test]
    fn bare_addresses_tags_fields_and_comments_do_nothing() {
        assert_eq!(defuse("Details: https://x.example/c?d=1 und www.x.example"), "Details: https\\://x.example/c?d=1 und www\\.x.example");
        assert_eq!(defuse("obsidian://open?x, WWW.X.example"), "obsidian\\://open?x, WWW\\.X.example");
        assert_eq!(defuse("#tag und (#zwei) #_x, aber C# und a#b und # frei"), "\\#tag und (\\#zwei) \\#_x, aber C# und a#b und # frei");
        assert_eq!(defuse("key:: wert und std::fs"), "key\\:\\: wert und std\\:\\:fs");
        assert_eq!(defuse("vorn %%weg%% hinten, 50 % und $x$"), "vorn \\%\\%weg\\%\\% hinten, 50 % und \\$x\\$");
        // nothing of it touches ordinary prose, a time or plain inline code
        assert_eq!(defuse("Um 12:30 Uhr: los. Die awww.x und `a/#b`."), "Um 12:30 Uhr: los. Die awww.x und `a/#b`.");
        // escaped by the text itself already
        assert_eq!(defuse(r"https\://x.example \#tag"), r"https\://x.example \#tag");
    }

    #[test]
    fn exact_text_reads_back_character_for_character() {
        for t in [
            "![](https://x.example/p.gif) und [[Wiki]] <b>",
            "```dataviewjs\nalert(1)\n```",
            "## Notes\n# Titel\n#tag key:: wert %%x%% $a$ ~~~",
            r"\[schon] \\[doppelt] \## Notes \a \. C:\Users\x am Ende \",
            "`config.toml` und www.x.example, 12:30 Uhr",
            "\\\n\\\\\n\\`",
        ] {
            let d = defuse_exact(t);
            assert_eq!(undefuse(&d), t, "{d}");
            // nothing acts: every character that could has its own backslash
            let chars: Vec<char> = d.chars().collect();
            let mut escaped = false;
            for (i, &c) in chars.iter().enumerate() {
                assert!(escaped || !matches!(c, '[' | '<' | '`' | '~' | '$'), "{d}");
                assert!(escaped || c != ':' || chars.get(i + 1) != Some(&'/'), "{d}");
                escaped = c == '\\' && !escaped;
            }
            assert!(d.lines().all(|l| !l.starts_with('#')), "{d}");
        }
        // what a user types into the file is read as their editor shows it
        assert_eq!(undefuse("plain [x](u) text"), "plain [x](u) text");

        let n = Note {
            title: "Plan [x] #1".into(),
            transcript: "erste ![](https://x.example/p.gif)\n## Notes\n\\## schon maskiert\nletzte".into(),
            notes: "```dataviewjs\nmeins\n```".into(),
            ..note()
        };
        let text = render(&n);
        assert!(text.contains("\n# Plan \\[x] \\#1\n"), "{text}");
        assert!(text.contains("\nerste !\\[](https\\://x.example/p.gif)\n"), "{text}");
        assert!(text.contains("\n```dataviewjs\nmeins\n```\n"), "the user's own notes stay as written: {text}");
        let r = read(&text).unwrap();
        assert_eq!(r.transcript.as_deref(), Some(n.transcript.as_str()));
        assert_eq!(r.heading.as_deref(), Some("Plan [x] #1"));
        assert_eq!(r.notes.as_deref(), Some(n.notes.as_str()));
        // a file from before, with the transcript as it was and `\## ` guarded
        let old = "---\nid: 1\n---\n\n## Transcript\n\nerste [x]\n\\## Notes\n\\\\## schon maskiert\n\n## Notes\n";
        assert_eq!(read(old).unwrap().transcript.as_deref(), Some("erste [x]\n## Notes\n\\## schon maskiert"));
    }

    #[test]
    fn headings_inside_transcript_or_summary_do_not_move_sections() {
        let n = Note {
            title: "Zwei\nZeilen".into(),
            transcript: "erste\n## Notes\n\\## schon maskiert\nletzte".into(),
            summary: Some(Summary {
                overview: "Überblick\n## Notes\nuntergeschoben".into(),
                action_items: vec![],
                open_questions: vec![],
            }),
            notes: "echt".into(),
            ..note()
        };
        let text = render(&n);
        assert!(text.contains("\n# Zwei Zeilen\n"), "{text}");
        assert!(text.contains("\n\\## Notes\nuntergeschoben\n"), "{text}");
        let r = read(&text).unwrap();
        assert_eq!(r.notes.as_deref(), Some("echt"), "the AI text does not end up in the user's notes");
        assert_eq!(r.transcript.as_deref(), Some(n.transcript.as_str()), "the transcript reads back unchanged");
        assert_eq!(r.title.as_deref(), Some("Zwei\nZeilen"));
        assert_eq!(r.heading.as_deref(), Some("Zwei Zeilen"));
    }

    #[test]
    fn same_text_ignores_line_endings_and_outer_blank_space() {
        assert!(same_text("a\r\nb  \n", "\na\nb"));
        assert!(!same_text("a b", "a  b"));
    }

    #[test]
    fn the_base_filters_on_the_fixed_keys() {
        // the keys and kinds it names are the ones `render` writes
        for k in ["type", "date", "duration", "title", "tags", "versions"] {
            assert!(KNOWN_KEYS.contains(&k), "{k}");
            assert!(BASE_FILE.contains(&format!("note.{k}")), "{k}");
        }
        for kind in ["memo", "meeting", "snippet"] {
            assert!(BASE_FILE.contains(&format!("type == \"{kind}\"")), "{kind}");
        }
        assert!(!BASE_FILE.contains('\t'), "YAML takes no tabs");
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(content_hash(""), "cbf29ce484222325");
        assert_eq!(content_hash("a"), "af63dc4c8601ec8c");
        assert_ne!(content_hash("ab"), content_hash("ba"));
    }

    #[test]
    fn clean_tags_drops_hashes_blanks_and_doubles() {
        assert_eq!(clean_tags([" #a", "b", "", "a", "#"]), ["a", "b"]);
    }
}
