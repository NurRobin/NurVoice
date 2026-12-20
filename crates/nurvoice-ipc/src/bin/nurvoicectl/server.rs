//! One synchronous HTTP request per invocation. HTTP/1.0 with close keeps
//! the response body unchunked. Only the server's Unix socket is supported.
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::time::Duration;

use nurvoice_base::ipc::Request;
use serde_json::json;

pub(super) fn socket() -> String {
    std::env::var("NURVOICE_SERVER_SOCKET")
        .unwrap_or_else(|_| "/run/nurvoice-server/server.sock".into())
}

/// Accept --server [PATH] before the command or after its arguments.
pub(super) fn option(args: &mut Vec<String>) -> Option<String> {
    let i = if args.first().is_some_and(|s| s == "--server") {
        0
    } else if matches!(args.first()?.as_str(), "join" | "pair" | "transcribe") {
        args.iter().position(|s| s == "--server")?
    } else {
        return None;
    };
    args.remove(i);
    if args.get(i).is_some_and(|s| {
        !s.starts_with("--") && (i != 0 || !matches!(s.as_str(), "join" | "pair" | "transcribe"))
    }) {
        Some(args.remove(i))
    } else {
        Some(socket())
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn post(path: &str, endpoint: &str, mime: &str, len: u64, mut body: impl Read) -> Result<String> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_secs(120)))?;
    stream.set_read_timeout(Some(Duration::from_secs(3600)))?;
    write!(
        stream,
        "POST {endpoint} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\n\r\n"
    )?;
    if io::copy(&mut body, &mut stream)? != len {
        return Err("upload size changed".into());
    }
    let mut response = String::new();
    const MAX: u64 = 32 << 20;
    if stream.take(MAX + 1).read_to_string(&mut response)? as u64 > MAX {
        return Err("response too large".into());
    }
    let (headers, text) = response
        .split_once("\r\n\r\n")
        .ok_or("invalid HTTP response")?;
    let status = headers.lines().next().ok_or("no HTTP status")?;
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!("{status}: {text}").into());
    }
    Ok(text.to_owned())
}

fn json_post(path: &str, endpoint: &str, data: serde_json::Value) -> Result<String> {
    let body = data.to_string();
    post(
        path,
        endpoint,
        "application/json",
        body.len() as u64,
        body.as_bytes(),
    )
}

fn transcribe(
    socket: &str,
    path: &str,
    language: Option<&str>,
    model: Option<&str>,
    json: bool,
) -> Result<()> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err("expected a regular audio file".into());
    }
    let boundary = format!("nurvoice-{:016x}", RandomState::new().hash_one(path));
    let mut prefix = String::new();
    for (name, value) in [
        ("language", language),
        ("model", model),
        (
            "response_format",
            Some(if json { "verbose_json" } else { "json" }),
        ),
    ] {
        if let Some(value) = value {
            prefix.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            ));
        }
    }
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("bin");
    prefix.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{ext}\"\r\nContent-Type: application/octet-stream\r\n\r\n"));
    let suffix = format!("\r\n--{boundary}--\r\n");
    let len = (prefix.len() + suffix.len()) as u64 + meta.len();
    let body = prefix
        .as_bytes()
        .chain(file.take(meta.len()))
        .chain(suffix.as_bytes());
    let text = post(
        socket,
        "/v1/audio/transcriptions",
        &format!("multipart/form-data; boundary={boundary}"),
        len,
        body,
    )?;
    let answer: serde_json::Value = serde_json::from_str(&text)?;
    let transcript = answer["text"].as_str().ok_or("missing transcript")?;
    println!("{}", if json { &text } else { transcript });
    Ok(())
}

fn call(path: &str, args: &[String]) -> Result<()> {
    if let [cmd, ticket] = args
        && cmd == "join"
    {
        json_post(path, "/local/v1/join", json!({"ticket": ticket}))?;
        return Ok(());
    }
    match super::parse(args) {
        Some(Request::Pair {
            name,
            own: false,
            valid_for_secs,
        }) if args[0] == "pair" => {
            let reply = json_post(
                path,
                "/local/v1/pair",
                json!({"name": name, "valid_for_secs": valid_for_secs}),
            )?;
            super::print_pairing(&serde_json::from_str(&reply)?);
            Ok(())
        }
        Some(Request::TranscribeFile {
            path: file,
            language,
            model,
            keep,
        }) if args[0] == "transcribe" => {
            if keep {
                return Err("--keep needs a local nurvoiced archive".into());
            }
            transcribe(
                path,
                &file,
                language.as_deref(),
                model.as_deref(),
                args.iter().any(|a| a == "--json"),
            )
        }
        _ => Err("expected join TICKET, pair NAME --client or transcribe FILE".into()),
    }
}

pub(super) fn run(path: &str, args: &[String]) -> ExitCode {
    match call(path, args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nurvoicectl: {e} ({path})");
            ExitCode::FAILURE
        }
    }
}
