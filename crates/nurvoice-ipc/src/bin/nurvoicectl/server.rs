//! One synchronous HTTP request per invocation. HTTP/1.0 with close keeps
//! the response body unchunked. Only the server's Unix socket is supported.
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::time::Duration;

use nurvoice_base::asr_proto::Segment;
use nurvoice_base::ipc::{Request, Response};
use serde_json::json;

pub(super) fn socket() -> String {
    std::env::var("NURVOICE_SERVER_SOCKET")
        .unwrap_or_else(|_| "/run/nurvoice-server/server.sock".into())
}

/// Accept --server [PATH] before the command or after its arguments.
pub(super) fn option(args: &mut Vec<String>) -> Option<String> {
    let i = if args.first().is_some_and(|s| s == "--server") {
        0
    } else if matches!(
        args.first()?.as_str(),
        "join" | "pair" | "transcribe" | "renew-device"
    ) {
        args.iter().position(|s| s == "--server")?
    } else {
        return None;
    };
    args.remove(i);
    if i == 1 && args[0] == "join" && args.len() == 2 {
        let value = args[1].to_ascii_lowercase();
        if value == "-" || value.starts_with("nv1") || value.starts_with("nurvoice://pair/") {
            return Some(socket());
        }
    }
    if args.get(i).is_some_and(|s| {
        !s.starts_with("--")
            && (i != 0 || !matches!(s.as_str(), "join" | "pair" | "transcribe" | "renew-device"))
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
    Ok(parse_response(&response)?.to_owned())
}

fn parse_response(response: &str) -> Result<&str> {
    let (headers, text) = response
        .split_once("\r\n\r\n")
        .ok_or("invalid HTTP response")?;
    let mut lines = headers.lines();
    let status = lines.next().ok_or("no HTTP status")?;
    let mut length = None;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or("invalid HTTP header")?;
        if key.trim().eq_ignore_ascii_case("transfer-encoding") {
            return Err("unsupported HTTP Transfer-Encoding".into());
        }
        if key.trim().eq_ignore_ascii_case("content-length") {
            let digits = value.trim();
            if length.is_some() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid HTTP Content-Length".into());
            }
            length = Some(digits.parse::<usize>()?);
        }
    }
    if length != Some(text.len()) {
        return Err("missing or mismatched HTTP Content-Length".into());
    }
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!("{status}: {text}").into());
    }
    Ok(text)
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
    if json {
        let mut segments = Vec::new();
        for s in answer["segments"].as_array().ok_or("missing segments")? {
            let ms = |key: &str| {
                s[key]
                    .as_f64()
                    .map(|t| (t * 1000.0).round() as i64)
                    .ok_or("missing segment timestamp")
            };
            let mut segment = Segment::new(
                ms("start")?,
                ms("end")?,
                s["text"].as_str().ok_or("missing segment text")?,
            );
            segment.speaker = serde_json::from_value(s["speaker"].clone())?;
            segments.push(segment);
        }
        let response = Response::Transcription {
            text: transcript.into(),
            language: answer["language"]
                .as_str()
                .or(language)
                .unwrap_or("auto")
                .into(),
            model: answer["model"]
                .as_str()
                .or(model)
                .unwrap_or_default()
                .into(),
            segments,
        };
        println!("{}", serde_json::to_value(response)?["data"]);
    } else {
        println!("{transcript}");
    }
    Ok(())
}

struct HiddenInput(libc::termios);

impl HiddenInput {
    fn start() -> io::Result<Self> {
        let mut saved = std::mem::MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes the complete termios on success.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, saved.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: tcgetattr succeeded above.
        let saved = unsafe { saved.assume_init() };
        let mut hidden = saved;
        // Read Ctrl-C as a byte so the guard restores echo on cancellation.
        hidden.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG);
        hidden.c_cc[libc::VMIN] = 1;
        hidden.c_cc[libc::VTIME] = 0;
        // SAFETY: hidden is a copy of the terminal's valid settings.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &hidden) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(saved))
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        // SAFETY: restore the settings obtained from the same descriptor.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
        eprintln!();
    }
}

fn read_ticket(interactive: bool) -> Result<String> {
    let stdin = io::stdin();
    let tty = stdin.is_terminal();
    if interactive && !tty {
        return Err("use join - to read the ticket from stdin".into());
    }
    let _hidden = if tty {
        let mode = HiddenInput::start()?;
        eprint!("Pairing ticket: ");
        Some(mode)
    } else {
        None
    };
    let mut line = Vec::new();
    for byte in stdin.lock().bytes() {
        match byte? {
            b'\n' | b'\r' | 4 => break,
            3 if tty => return Err("cancelled".into()),
            8 | 127 if tty => {
                line.pop();
            }
            b if line.len() < 65536 => line.push(b),
            _ => return Err("ticket too long".into()),
        }
    }
    let ticket = std::str::from_utf8(&line)?.trim();
    if ticket.is_empty() {
        return Err("empty ticket".into());
    }
    Ok(ticket.into())
}

fn call(path: &str, args: &[String]) -> Result<()> {
    if args == ["renew-device", "--yes"] {
        json_post(path, "/local/v1/devices/renew", json!({"confirm":true}))?;
        println!("Restart nurvoice-server, then pair again with a fresh code.");
        return Ok(());
    }
    if args.first().is_some_and(|s| s == "join") {
        let ticket = match &args[1..] {
            [] => read_ticket(true)?,
            [s] if s == "-" => read_ticket(false)?,
            [s] => s.clone(),
            _ => return Err("expected join [-|TICKET]".into()),
        };
        json_post(path, "/local/v1/join", json!({"ticket": ticket}))?;
        return Ok(());
    }
    match super::parse(args) {
        Some(Request::Pair {
            name,
            own,
            valid_for_secs,
        }) if args[0] == "pair" => {
            let reply = json_post(
                path,
                "/local/v1/pair",
                json!({"name": name, "valid_for_secs": valid_for_secs, "own": own}),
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
        _ => Err("expected join TICKET, pair NAME [--client] or transcribe FILE".into()),
    }
}

pub(super) fn run(path: &str, args: &[String]) -> ExitCode {
    match call(path, args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if args.first().is_some_and(|s| s == "join") {
                eprintln!("nurvoicectl: {e}");
            } else {
                eprintln!("nurvoicectl: {e} ({path})");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_framing_is_exact_and_never_chunked() {
        let response = |header| format!("HTTP/1.0 200 OK\r\n{header}\r\n\r\nä");
        assert_eq!(parse_response(&response("content-length: 2")).unwrap(), "ä");
        for header in [
            "Content-Length: 1",
            "Content-Length: 3",
            "Content-Length: x",
            "Content-Length: 2\r\ncontent-length: 2",
            "Content-Length: 2\r\nTransfer-ENCODING: chunked",
            "transfer-encoding: identity",
            "Other: 2",
        ] {
            assert!(parse_response(&response(header)).is_err(), "{header}");
        }
    }
}
