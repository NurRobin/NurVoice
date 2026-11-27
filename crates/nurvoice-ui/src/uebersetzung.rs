//! Checks the compiled-in German translation of the `.slint` files against
//! their `@tr` texts. (The Rust texts are checked in `nurvoice_base::i18n`.)

use std::collections::BTreeSet;
use std::path::Path;

use nurvoice_base::i18n::{PoEntry, po_entries, unescape};

const UI_PO: &str = include_str!("../lang/de/LC_MESSAGES/nurvoice-ui.po");

/// msgid and, for `@tr("a" | "b" % n)`, the plural msgid.
type Msg = (String, Option<String>);

/// Every `@tr(...)` in a `.slint` source: its text and plural text.
fn slint_msgids(src: &str) -> Vec<Msg> {
    let mut out = Vec::new();
    for (i, _) in src.match_indices("@tr(") {
        let line_start = src[..i].rfind('\n').map_or(0, |n| n + 1);
        if src[line_start..i].trim_start().starts_with("//") {
            continue;
        }
        let rest = &src[i + 4..];
        let Some((first, after)) = literal(rest) else { continue };
        let after = after.trim_start();
        assert!(!after.starts_with("=>"), "no translation contexts: {first:?}");
        let plural = after.strip_prefix('|').and_then(|p| literal(p).map(|(s, _)| s));
        out.push((first, plural));
    }
    out
}

/// The first string literal at the start of `s` (after blanks) and what follows it.
fn literal(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    let body = s.strip_prefix('"')?;
    let bytes = body.as_bytes();
    let mut end = 0;
    while end < bytes.len() && bytes[end] != b'"' {
        end += if bytes[end] == b'\\' { 2 } else { 1 };
    }
    Some((unescape(&body[..end]), &body[end + 1..]))
}

fn sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut v: Vec<(String, String)> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "slint"))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), std::fs::read_to_string(e.path()).unwrap()))
        .collect();
    v.sort();
    assert!(v.len() >= 5, "found the .slint files: {}", v.len());
    v
}

#[test]
fn the_scanner_reads_slint_calls() {
    let src = "text: @tr(\"one\");\n// @tr(\"comment\")\nt: @tr(\"{} word\" | \"{} words\" % n);\nx: @tr( \"q\\\"\" , a);";
    assert_eq!(
        slint_msgids(src),
        [("one".into(), None), ("{} word".into(), Some("{} words".into())), ("q\"".into(), None)]
    );
}

/// Every `@tr` text has a German entry, de has nothing stale, and plural
/// texts have both forms.
#[test]
fn german_covers_every_slint_text() {
    let mut used: BTreeSet<Msg> = BTreeSet::new();
    for (_, src) in sources() {
        used.extend(slint_msgids(&src));
    }
    assert!(used.len() > 200, "found the texts: {}", used.len());
    let entries: Vec<PoEntry> = po_entries(UI_PO).into_iter().filter(|e| !e.msgid.is_empty()).collect();
    let have: BTreeSet<Msg> = entries.iter().map(|e| (e.msgid.clone(), e.plural.clone())).collect();
    let missing: Vec<&Msg> = used.difference(&have).collect();
    assert!(missing.is_empty(), "no German for {} texts:\n{missing:#?}", missing.len());
    let stale: Vec<&Msg> = have.difference(&used).collect();
    assert!(stale.is_empty(), "nurvoice-ui.po has texts no .slint file uses:\n{stale:#?}");
    for e in &entries {
        assert!(!e.fuzzy, "fuzzy: {:?}", e.msgid);
        assert!(!e.msgstr.trim().is_empty() || e.msgid.trim().is_empty(), "empty translation: {:?}", e.msgid);
        if e.plural.is_some() {
            assert!(e.plural_strs.len() == 1 && !e.plural_strs[0].is_empty(), "second form missing: {:?}", e.msgid);
        }
        let braces = |s: &str| s.matches('{').count();
        assert_eq!(braces(&e.msgid), braces(&e.msgstr), "placeholders of {:?} → {:?}", e.msgid, e.msgstr);
    }
    assert_eq!(entries.len(), have.len(), "a text twice in nurvoice-ui.po");
}

/// German is a translation now: no German text left in the `.slint` sources.
#[test]
fn no_german_text_in_the_slint_sources() {
    let mut found = Vec::new();
    for (name, src) in sources() {
        for (n, line) in src.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            let mut rest = code;
            while let Some(i) = rest.find('"') {
                let Some((lit, after)) = literal(&rest[i..]) else { break };
                if lit.contains(['ä', 'ö', 'ü', 'ß', 'Ä', 'Ö', 'Ü']) {
                    found.push(format!("{name}:{}: {lit}", n + 1));
                }
                rest = after;
            }
        }
    }
    assert!(found.is_empty(), "German in the .slint files:\n{}", found.join("\n"));
}
