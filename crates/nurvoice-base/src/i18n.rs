//! Interface language: which language the app and the daemon's messages use,
//! and the translations of texts that come from Rust code (the `.slint` files
//! carry their own through `@tr`).
//!
//! English is the source language: `tr("recording saved.")` is the English
//! text and the key into `lang/de.po`. A language without a catalog shows the
//! English text. The catalogs are compiled in, so nothing has to be installed
//! next to the program on any system.
//!
//! The config key is `ui_language`: "system" (or unset) follows the system,
//! any other code is kept as it is. `language` in the same file is the
//! recognition language and has nothing to do with the interface.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, RwLock};

/// The value of `ui_language` that follows the system.
pub const SYSTEM: &str = "system";

/// Languages with a compiled-in catalog, English (the source) first.
pub const CATALOGS: &[&str] = &["en", "de"];

const DE_PO: &str = include_str!("../lang/de.po");

/// One table per entry of `CATALOGS` after the first.
static TABLES: LazyLock<Vec<HashMap<String, String>>> = LazyLock::new(|| vec![parse_po(DE_PO)]);

/// Index into `CATALOGS` of what `tr` translates into.
static CATALOG: AtomicUsize = AtomicUsize::new(0);
/// The user's language as a code, also when there is no catalog for it
/// ("fr"): the AI writes in it.
static LANGUAGE: RwLock<String> = RwLock::new(String::new());

/// The interface language from the config: `ui_language` when set
/// ("system" follows `system`), else `system`, else English.
///
/// Configs written before the interface had a choice have no `ui_language`;
/// that interface was German. Such a config with `language = "de"` keeps the
/// German interface (the settings write the key on their next save).
pub fn resolve(ui_language: Option<&str>, recognition: Option<&str>, system: Option<&str>) -> String {
    let configured = ui_language.map(str::trim).filter(|s| !s.is_empty());
    let pick = match configured {
        Some(c) if c.eq_ignore_ascii_case(SYSTEM) => None,
        Some(c) => Some(c.to_ascii_lowercase()),
        None => legacy(recognition).map(str::to_string),
    };
    pick.or_else(|| system.map(str::to_string)).unwrap_or_else(|| "en".into())
}

/// `ui_language` for a config that has none yet (see `resolve`).
pub fn legacy(recognition: Option<&str>) -> Option<&'static str> {
    recognition.map(str::trim).is_some_and(|r| r.eq_ignore_ascii_case("de")).then_some("de")
}

/// Switches `tr` to `code` ("de", "fr" …); a language without a catalog
/// translates to English.
pub fn set_language(code: &str) {
    let code = code.trim().to_ascii_lowercase();
    let base = code.split(['-', '_', '.', '@']).next().unwrap_or("").to_string();
    CATALOG.store(catalog_index(&base), Ordering::Relaxed);
    *LANGUAGE.write().unwrap_or_else(|e| e.into_inner()) = base;
}

fn catalog_index(base: &str) -> usize {
    CATALOGS.iter().position(|c| *c == base).unwrap_or(0)
}

/// The user's language as set by `set_language`; "en" before that.
pub fn language() -> String {
    let l = LANGUAGE.read().unwrap_or_else(|e| e.into_inner()).clone();
    if l.is_empty() { "en".into() } else { l }
}

/// The catalog `tr` uses now ("en" or "de").
pub fn catalog() -> &'static str {
    CATALOGS[CATALOG.load(Ordering::Relaxed)]
}

/// `msgid` in the current language; the English text itself when there is
/// no translation.
pub fn tr(msgid: &'static str) -> &'static str {
    translate(CATALOG.load(Ordering::Relaxed), msgid)
}

/// `tr` with `{name}` placeholders filled in.
pub fn trf(msgid: &'static str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    fill(tr(msgid), args)
}

pub(crate) fn fill(text: &str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut s = text.to_string();
    for (k, v) in args {
        s = s.replace(&format!("{{{k}}}"), &v.to_string());
    }
    s
}

/// The index into `CATALOGS` that `tr` uses now.
pub(crate) fn catalog_now() -> usize {
    CATALOG.load(Ordering::Relaxed)
}

/// `msgid` in the catalog with index `catalog`, whatever `tr` uses now.
pub(crate) fn translate(catalog: usize, msgid: &'static str) -> &'static str {
    if catalog == 0 {
        return msgid;
    }
    TABLES.get(catalog - 1).and_then(|t| t.get(msgid)).map_or(msgid, String::as_str)
}

/// A number written with a point ("2.5 GB") with the decimal separator of
/// the current catalog: a comma in German.
pub fn decimal(s: String) -> String {
    if catalog() == "de" { s.replace('.', ",") } else { s }
}

/// The English name of a language for the AI prompts ("German"); the
/// language's own name for the ones not listed (models read those as well),
/// the code as the last resort.
pub fn english_name(code: &str) -> String {
    const NAMES: &[(&str, &str)] = &[
        ("ar", "Arabic"),
        ("bg", "Bulgarian"),
        ("ca", "Catalan"),
        ("cs", "Czech"),
        ("da", "Danish"),
        ("de", "German"),
        ("el", "Greek"),
        ("en", "English"),
        ("es", "Spanish"),
        ("et", "Estonian"),
        ("fi", "Finnish"),
        ("fr", "French"),
        ("he", "Hebrew"),
        ("hi", "Hindi"),
        ("hr", "Croatian"),
        ("hu", "Hungarian"),
        ("id", "Indonesian"),
        ("it", "Italian"),
        ("ja", "Japanese"),
        ("ko", "Korean"),
        ("lt", "Lithuanian"),
        ("lv", "Latvian"),
        ("nl", "Dutch"),
        ("no", "Norwegian"),
        ("pl", "Polish"),
        ("pt", "Portuguese"),
        ("ro", "Romanian"),
        ("ru", "Russian"),
        ("sk", "Slovak"),
        ("sl", "Slovenian"),
        ("sr", "Serbian"),
        ("sv", "Swedish"),
        ("th", "Thai"),
        ("tr", "Turkish"),
        ("uk", "Ukrainian"),
        ("vi", "Vietnamese"),
        ("zh", "Chinese"),
    ];
    let code = code.trim().to_ascii_lowercase();
    NAMES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, n)| n.to_string())
        .or_else(|| crate::lang::name(&code).map(str::to_string))
        .unwrap_or(code)
}

// ------------------------------------------------------------------ .po files

/// msgid → msgstr of a gettext catalog. Entries without a translation and
/// fuzzy ones are left out (they show English), so are the header and plural
/// forms (Rust texts have none).
pub fn parse_po(text: &str) -> HashMap<String, String> {
    po_entries(text)
        .into_iter()
        .filter(|e| !e.fuzzy && !e.msgid.is_empty() && !e.msgstr.is_empty() && e.plural.is_none())
        .map(|e| (e.msgid, e.msgstr))
        .collect()
}

/// One entry of a `.po` file, for the catalog and for the completeness tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PoEntry {
    pub msgctxt: Option<String>,
    pub msgid: String,
    pub plural: Option<String>,
    /// `msgstr`, or `msgstr[0]` of a plural entry.
    pub msgstr: String,
    /// The further plural forms, `msgstr[1]` …
    pub plural_strs: Vec<String>,
    pub fuzzy: bool,
}

/// Every entry of a `.po` file, the header (empty msgid) included.
pub fn po_entries(text: &str) -> Vec<PoEntry> {
    #[derive(PartialEq)]
    enum Field {
        None,
        Ctxt,
        Id,
        Plural,
        Str(usize),
    }
    let mut out = Vec::new();
    let mut cur = PoEntry::default();
    let mut field = Field::None;
    let mut started = false;
    let mut fuzzy_next = false;
    let flush = |cur: &mut PoEntry, out: &mut Vec<PoEntry>, started: &mut bool| {
        if *started {
            out.push(std::mem::take(cur));
        }
        *started = false;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(flags) = line.strip_prefix("#,") {
            fuzzy_next |= flags.split(',').any(|f| f.trim() == "fuzzy");
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let (key, rest) = match line.split_once(char::is_whitespace) {
            Some((k, r)) if !line.starts_with('"') => (k, r.trim()),
            _ => ("", line),
        };
        let value = unquote(rest);
        match key {
            "msgctxt" => {
                flush(&mut cur, &mut out, &mut started);
                cur.msgctxt = Some(value);
                field = Field::Ctxt;
            }
            "msgid" => {
                if field != Field::Ctxt {
                    flush(&mut cur, &mut out, &mut started);
                }
                cur.msgid = value;
                field = Field::Id;
            }
            "msgid_plural" => {
                cur.plural = Some(value);
                field = Field::Plural;
            }
            "msgstr" => {
                cur.msgstr = value;
                field = Field::Str(0);
            }
            k if k.starts_with("msgstr[") => {
                let n: usize = k.trim_start_matches("msgstr[").trim_end_matches(']').parse().unwrap_or(0);
                if n == 0 {
                    cur.msgstr = value;
                } else {
                    cur.plural_strs.push(value);
                }
                field = Field::Str(n);
            }
            "" => match field {
                Field::Ctxt => cur.msgctxt.get_or_insert_default().push_str(&value),
                Field::Id => cur.msgid.push_str(&value),
                Field::Plural => cur.plural.get_or_insert_default().push_str(&value),
                Field::Str(0) => cur.msgstr.push_str(&value),
                Field::Str(_) => {
                    if let Some(s) = cur.plural_strs.last_mut() {
                        s.push_str(&value);
                    }
                }
                Field::None => {}
            },
            _ => {}
        }
        if matches!(key, "msgctxt" | "msgid") && !started {
            started = true;
            cur.fuzzy = std::mem::take(&mut fuzzy_next);
        }
    }
    flush(&mut cur, &mut out, &mut started);
    out
}

/// The content of a C-style string literal as gettext writes it.
pub fn unquote(s: &str) -> String {
    let s = s.trim();
    unescape(s.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(s))
}

/// The text of a string literal's content: `\n`, `\t`, `\"` and `\\` resolved.
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn po_files_parse() {
        let po = "# a comment\nmsgid \"\"\nmsgstr \"\"\n\"Language: de\\n\"\n\n\
                  msgid \"saved.\"\nmsgstr \"gespeichert.\"\n\n\
                  #, fuzzy\nmsgid \"old\"\nmsgstr \"alt\"\n\n\
                  msgid \"two \"\n\"lines\\n\\\"q\\\"\"\nmsgstr \"zwei \"\n\"zeilen\\n\\\"q\\\"\"\n\n\
                  msgctxt \"ctx\"\nmsgid \"a\"\nmsgstr \"b\"\n\n\
                  msgid \"{n} word\"\nmsgid_plural \"{n} words\"\nmsgstr[0] \"{n} wort\"\nmsgstr[1] \"{n} wörter\"\n\n\
                  msgid \"open\"\nmsgstr \"\"\n";
        let all = po_entries(po);
        assert_eq!(all.len(), 7, "{all:#?}");
        assert!(all[2].fuzzy && !all[1].fuzzy && !all[3].fuzzy);
        assert_eq!(all[3].msgid, "two lines\n\"q\"");
        assert_eq!(all[4].msgctxt.as_deref(), Some("ctx"));
        assert_eq!(all[5].plural_strs, ["{n} wörter"]);
        let t = parse_po(po);
        assert_eq!(t.get("saved.").map(String::as_str), Some("gespeichert."));
        assert_eq!(t.get("two lines\n\"q\"").map(String::as_str), Some("zwei zeilen\n\"q\""));
        assert!(!t.contains_key("old") && !t.contains_key("open") && !t.contains_key(""), "fuzzy, empty and header left out");
    }

    #[test]
    fn the_interface_language() {
        assert_eq!(resolve(Some("de"), None, Some("en")), "de");
        assert_eq!(resolve(Some("system"), Some("de"), Some("fr")), "fr");
        assert_eq!(resolve(None, None, Some("fr")), "fr");
        assert_eq!(resolve(None, None, None), "en");
        // a config from before the choice, recognition German: stays German
        assert_eq!(resolve(None, Some("de"), Some("en")), "de");
        assert_eq!(resolve(None, Some("auto"), Some("en")), "en");
        assert_eq!(resolve(Some(" EN "), Some("de"), Some("de")), "en");
    }

    #[test]
    fn english_names_for_the_prompts() {
        assert_eq!(english_name("de"), "German");
        assert_eq!(english_name("FR"), "French");
        assert_eq!(english_name("haw"), "ʻŌlelo Hawaiʻi", "endonym when there is no English name here");
        assert_eq!(english_name("xx"), "xx");
    }

    /// Every `tr("…")` / `trf("…"` in the Rust sources of the workspace has
    /// a German translation, and de.po holds nothing else.
    #[test]
    fn de_po_covers_every_rust_text() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut used = std::collections::BTreeSet::new();
        let mut files = Vec::new();
        collect_rs(&root, &mut files);
        assert!(files.len() > 20, "found the workspace: {}", files.len());
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            for id in rust_msgids(&text) {
                used.insert(id);
            }
        }
        let entries = po_entries(DE_PO);
        let mut missing: Vec<&String> = Vec::new();
        let table = parse_po(DE_PO);
        for id in &used {
            if !table.contains_key(id) {
                missing.push(id);
            }
        }
        assert!(missing.is_empty(), "no German for {} texts:\n{missing:#?}", missing.len());
        let stale: Vec<&str> =
            entries.iter().filter(|e| !e.msgid.is_empty() && !used.contains(&e.msgid)).map(|e| e.msgid.as_str()).collect();
        assert!(stale.is_empty(), "de.po has texts no code uses:\n{stale:#?}");
        let fuzzy: Vec<&str> = entries.iter().filter(|e| e.fuzzy).map(|e| e.msgid.as_str()).collect();
        assert!(fuzzy.is_empty(), "fuzzy entries: {fuzzy:?}");
        let mut seen = std::collections::HashSet::new();
        let dupes: Vec<&str> = entries.iter().filter(|e| !seen.insert(&e.msgid)).map(|e| e.msgid.as_str()).collect();
        assert!(dupes.is_empty(), "twice in de.po: {dupes:?}");
    }

    #[test]
    fn placeholders_survive_the_translation() {
        for e in po_entries(DE_PO).iter().filter(|e| !e.msgid.is_empty()) {
            assert_eq!(placeholders(&e.msgid), placeholders(&e.msgstr), "{:?} → {:?}", e.msgid, e.msgstr);
        }
    }

    #[test]
    fn switching_the_language() {
        // tests run in parallel and expect English: only switch to a
        // language without a catalog, which keeps the texts English
        assert_eq!((catalog_index("de"), catalog_index("en"), catalog_index("fr")), (1, 0, 0));
        set_language("fr_FR.UTF-8");
        assert_eq!((catalog(), language().as_str()), ("en", "fr"), "French: English texts, French for the AI");
        let id = "{a} and {b}";
        assert_eq!(trf(id, &[("a", &1), ("b", &"x")]), "1 and x");
        set_language("en");
        let e = po_entries(DE_PO).into_iter().find(|e| !e.msgid.is_empty()).expect("de.po has entries");
        assert_eq!(translate(1, Box::leak(e.msgid.clone().into_boxed_str())), e.msgstr);
        assert_eq!(translate(1, "no such text"), "no such text");
    }

    fn placeholders(s: &str) -> Vec<String> {
        let mut v: Vec<String> = s
            .match_indices('{')
            .filter_map(|(i, _)| s[i..].find('}').map(|j| s[i..i + j + 1].to_string()))
            .collect();
        v.sort();
        v
    }

    fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    collect_rs(&p, out);
                }
            } else if name.ends_with(".rs") && !(name == "i18n.rs" && p.parent().is_some_and(|d| d.ends_with("nurvoice-base/src"))) {
                out.push(p);
            }
        }
    }

    /// The literal first arguments of `tr(` and `trf(` calls, also when
    /// rustfmt breaks the line after the parenthesis.
    pub(super) fn rust_msgids(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for pat in ["tr(", "trf("] {
            for (i, _) in text.match_indices(pat) {
                let before = text[..i].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '@') {
                    continue;
                }
                let line_start = text[..i].rfind('\n').map_or(0, |n| n + 1);
                if text[line_start..i].trim_start().starts_with("//") {
                    continue;
                }
                let rest = &text[i + pat.len()..];
                let lit = rest.trim_start();
                if !lit.starts_with('"') {
                    continue;
                }
                let bytes = lit.as_bytes();
                let mut end = 1;
                while end < bytes.len() && bytes[end] != b'"' {
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                out.push(unescape(&lit[1..end]));
            }
        }
        out
    }

    #[test]
    fn the_scanner_finds_calls() {
        let src = "let a = tr(\"one\"); x.ptr(\"no\"); trf(\"two {n}\", &[]); i18n::tr(\"q\\\"\\n\")\n// tr(\"comment\")\ntrf(\n    \"wrapped\",\n); tr(x)";
        assert_eq!(rust_msgids(src), ["one", "q\"\n", "two {n}", "wrapped"]);
    }
}
