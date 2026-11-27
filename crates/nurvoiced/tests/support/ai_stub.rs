//! Stand-in AI program for tests: reads prompt and transcript from stdin like
//! `claude -p` and answers with the title or summary JSON the prompt asks
//! for, made from the transcript's words. Contacts nothing.
//!
//! Arguments: `--model NAME` (logged), `--envelope` (wrap the answer like
//! `claude -p --output-format json`), `--fail` (exit 1 with a message).
//! `NURVOICE_AI_STUB_LOG`: a file that gets one line per run, "<model> <title|summary>".

use std::io::{Read, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let model = args.iter().position(|a| a == "--model").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).expect("stdin");
    let summary = input.contains("\"action_items\"");
    if let Ok(log) = std::env::var("NURVOICE_AI_STUB_LOG") {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log).expect("log");
        writeln!(f, "{model} {}", if summary { "summary" } else { "title" }).unwrap();
    }
    if args.iter().any(|a| a == "--fail") {
        eprintln!("stub: kein Guthaben");
        std::process::exit(1);
    }
    let transcript = input.split("--- Transcript ---").nth(1).unwrap_or("").trim();
    let words: Vec<&str> = transcript.split_whitespace().collect();
    let answer = if summary {
        serde_json::json!({
            "overview": format!("Stub-Überblick über {} Wörter.", words.len()),
            "action_items": [format!("Mit \"{}\" weitermachen", words.first().unwrap_or(&""))],
            "open_questions": ["Stimmt das?"],
        })
    } else {
        serde_json::json!({ "title": format!("Stub: {}", words.iter().take(3).copied().collect::<Vec<_>>().join(" ")) })
    };
    let out = if args.iter().any(|a| a == "--envelope") {
        serde_json::json!({"type": "result", "subtype": "success", "is_error": false, "result": answer.to_string()})
    } else {
        answer
    };
    println!("{out}");
}
