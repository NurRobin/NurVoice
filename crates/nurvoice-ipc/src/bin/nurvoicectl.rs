//! nurvoicectl: talks to nurvoiced over its IPC socket and prints the answer
//! as JSON. The address is `NURVOICE_SOCKET` or the default of the platform.
//!
//!   nurvoicectl config reset [--yes]   (local; also works without a running daemon)
//!   nurvoicectl ping | status | mics | gpu | shutdown | level | stop
//!   nurvoicectl list [N] | brief [N] | transcripts ID | timeline ID | now [ID] | capture [SECS]
//!   nurvoicectl events [levels]   (one JSON line per event until the daemon ends the stream)
//!   nurvoicectl mictest MIC GAIN_DB DENOISE   (starts the test of one microphone; level, stop)
//!   nurvoicectl transcribe FILE [--lang LANG] [--model ID] [--json] [--keep]
//!   nurvoicectl retranscribe ID '{"beam_size":1}' | resummarize ID
//!   nurvoicectl diagnose [LOG_LINES]   (writes the diagnostics zip, prints its path and files)
//!   nurvoicectl ai-test CONFIG_JSON [KEY] | ai-models CONFIG_JSON [KEY]   (the [ai] section as JSON)
//!   nurvoicectl accel-test VARIANT [MODEL]   (test sentence through nurvoice-asr-VARIANT)
//!   nurvoicectl apps   (apps that play sound, for a gespräch with one app)
//!   nurvoicectl meeting-start [desktop|app:ID|-] [NAME ...]   (- or nothing: the last source;
//!                                                              no names: the remembered ones)
//!   nurvoicectl meeting-update [desktop|app:ID|-] [NAME ...] | meeting-stop | meeting-levels
//!   nurvoicectl meeting-defaults [desktop|app:ID] | forget-names [desktop|app:ID]
//!   nurvoicectl speakers ID [me=NAME] [others=A,B] [voices=A,B,C]   (names of a finished
//!                                                                  gespräch; "" the default)
//!   nurvoicectl [--server [PATH]] join [-|TICKET] | pair NAME [--client] | transcribe FILE
//!   nurvoicectl pair NAME [foreign] [--valid-for TIME]
//!                      (pairs a phone or service with the node API: the ticket as a QR
//!                       code in the terminal, its URI and code. It works once, for TIME:
//!                       minutes, or with s/m/h; default 10 minutes, at most 24 hours)
//!   nurvoicectl pair-peer TICKET   (pairs this node with another one from that node's
//!                                   ticket and prints the [[node.peers]] entry for the config)
//!   nurvoicectl unpair NAME | paired
//!   nurvoicectl sync-now          (syncs with the [[node.peers]] now)
//!   nurvoicectl ai-cancel ID      (stops the AI notes of a recording)
//!   nurvoicectl raw '{"v":1,"method":"Status"}'      (any request line)

use std::process::ExitCode;

use nurvoice_base::ipc::{Request, Response, decode_request};
use nurvoice_base::meeting::MeetingSource;
use nurvoice_ipc::{Client, default_addr};

#[cfg(unix)]
#[path = "nurvoicectl/server.rs"]
mod server;

fn usage() -> ExitCode {
    eprintln!(
        "usage: nurvoicectl --version | ping|status|mics|gpu|shutdown|level|stop|list [N]|brief [N]|transcripts ID|timeline ID|now [ID]|capture [SECS]\n\
         \x20      nurvoicectl transcribe FILE [--lang LANG] [--model ID] [--json] [--keep]\n\
         \x20      nurvoicectl [--server [PATH]] join [-|TICKET] | pair NAME [--client] | transcribe FILE (Unix)\n\
         \x20      nurvoicectl config reset [--yes]\n\
         \x20      nurvoicectl events [levels]\n\
         \x20      nurvoicectl mictest MIC GAIN_DB DENOISE | retranscribe ID JSON | resummarize ID | ai-cancel ID | raw REQUEST_LINE\n\
         \x20      nurvoicectl ai-test CONFIG_JSON [KEY] | ai-models CONFIG_JSON [KEY] | accel-test VARIANT [MODEL] | diagnose [LOG_LINES]\n\
         \x20      nurvoicectl apps | meeting-start|meeting-update [desktop|app:ID|-] [NAME ...] | meeting-stop | meeting-levels\n\
         \x20      nurvoicectl meeting-defaults [desktop|app:ID] | forget-names [desktop|app:ID]\n\
         \x20      nurvoicectl speakers ID [me=NAME] [others=A,B] [voices=A,B,C]\n\
         \x20      nurvoicectl delete ID | delete-audio ID | delete-all | restore ID | empty-trash\n\
         \x20      nurvoicectl export DIR [ID]\n\
         \x20      nurvoicectl [--server [PATH]] renew-device --yes (new device ID and key on next start)\n\
         \x20      nurvoicectl pair NAME [foreign] [--valid-for MINUTES|30s|2h] | pair-peer TICKET | unpair NAME | paired | sync-now\n\
         \x20      nurvoicectl tags ID [TAG ...] | show ID TRANSCRIPT_ID | vault on|off [DIR|-] [audio|no-audio]"
    );
    ExitCode::from(2)
}

/// "desktop" or "app:ID"; "-" or nothing: None. Anything else is an error.
fn source(arg: Option<&str>) -> Result<Option<MeetingSource>, ()> {
    match arg {
        None | Some("-") => Ok(None),
        Some("desktop") => Ok(Some(MeetingSource::Desktop)),
        Some(a) => match a.strip_prefix("app:") {
            Some(id) if !id.is_empty() => Ok(Some(MeetingSource::App { id: id.to_string(), name: String::new() })),
            _ => Err(()),
        },
    }
}

/// `SetSpeakers` from "me=NAME", "others=A,B" and "voices=A,B,C" (a voice
/// left empty keeps its default); None on anything else.
fn speakers(id: i64, args: &[String]) -> Option<Request> {
    let (mut me, mut others, mut voices) = (None, None, None);
    let list = |v: &str| v.split(',').map(|s| s.trim().to_string()).collect::<Vec<_>>();
    for arg in args {
        match arg.split_once('=')? {
            ("me", v) => me = Some(v.to_string()),
            ("others", v) => others = Some(list(v).into_iter().filter(|s| !s.is_empty()).collect()),
            ("voices", v) => voices = Some(list(v)),
            _ => return None,
        }
    }
    Some(Request::SetSpeakers { id, me, others, voices })
}

/// Names after the source; None when there are none.
fn names(args: &[String]) -> Option<Vec<String>> {
    (args.len() > 1).then(|| args[1..].to_vec())
}

/// The longest a pairing ticket may work, in seconds.
const MAX_VALID_SECS: u64 = 24 * 60 * 60;

/// `--valid-for`: plain minutes, or a number with `s`, `m` or `h`; between
/// a minute and 24 hours.
fn valid_for(arg: &str) -> Option<u64> {
    let arg = arg.trim();
    let (num, unit) = match arg.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => arg.split_at(i),
        None => (arg, "m"),
    };
    let factor = match unit {
        "s" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        _ => return None,
    };
    let secs = num.parse::<u64>().ok()?.checked_mul(factor)?;
    (60..=MAX_VALID_SECS).contains(&secs).then_some(secs)
}

/// `pair NAME [foreign|--client] [--valid-for TIME]`.
fn pair(args: &[String]) -> Option<Request> {
    let mut rest = args.iter().map(String::as_str);
    let name = rest.next().filter(|n| !n.starts_with("--"))?.to_string();
    let (mut own, mut valid_for_secs) = (true, None);
    while let Some(arg) = rest.next() {
        match arg {
            "foreign" if own => own = false,
            #[cfg(unix)]
            "--client" if own => own = false,
            "--valid-for" if valid_for_secs.is_none() => valid_for_secs = Some(valid_for(rest.next()?)?),
            _ => match arg.strip_prefix("--valid-for=") {
                Some(v) if valid_for_secs.is_none() => valid_for_secs = Some(valid_for(v)?),
                _ => return None,
            },
        }
    }
    Some(Request::Pair { name, own, valid_for_secs })
}

fn transcribe(args: &[String]) -> Option<Request> {
    let (file, flags) = args.split_first()?;
    if file.is_empty() || file.starts_with("--") {
        return None;
    }
    let path = std::path::absolute(file).ok()?.into_os_string().into_string().ok()?;
    let (mut language, mut model, mut keep) = (None, None, false);
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--lang" | "--model" => {
                let value = flags.next()?.trim();
                let slot = if flag == "--lang" { &mut language } else { &mut model };
                if value.is_empty() || value.starts_with("--") || slot.is_some() {
                    return None;
                }
                *slot = Some(value.to_string());
            }
            "--keep" => keep = true,
            "--json" => {}
            _ => return None,
        }
    }
    Some(Request::TranscribeFile { path, language, model, keep })
}

fn parse(args: &[String]) -> Option<Request> {
    let a = |i: usize| args.get(i).map(String::as_str);
    let num = |i: usize| a(i).and_then(|s| s.parse::<i64>().ok());
    Some(match a(0)? {
        "ping" => Request::Ping,
        "status" => Request::Status,
        "mics" => Request::ListMicrophones,
        "gpu" => Request::GpuInfo,
        "shutdown" => Request::Shutdown,
        "level" => Request::MicTestLevel,
        "stop" => Request::MicTestStop,
        "list" => Request::list(num(1).unwrap_or(20) as u32),
        "brief" => Request::List { limit: num(1).unwrap_or(20) as u32, brief: true, before: None, query: None },
        "timeline" => Request::Timeline { id: num(1)? },
        "transcripts" => Request::Transcripts { id: num(1)? },
        "share" => Request::SetShare {
            id: num(1)?,
            mark: match a(2)? {
                "local" => Some(nurvoice_base::ipc::ShareMark::Local),
                "shared" => Some(nurvoice_base::ipc::ShareMark::Shared),
                "default" => None,
                _ => return None,
            },
        },
        "transcribe" => transcribe(&args[1..])?,
        "now" => Request::TranscribeNow { id: num(1).filter(|i| *i > 0) },
        "capture" => Request::CaptureHotkey { timeout_secs: num(1).unwrap_or(15) as u32 },
        "mictest" => Request::MicTestStart {
            mic: a(1)?.to_string(),
            gain_db: a(2)?.parse().ok()?,
            denoise: a(3)?.parse().ok()?,
        },
        "retranscribe" => Request::Retranscribe {
            id: num(1)?,
            params: a(2).map_or(Some(serde_json::Value::Null), |p| serde_json::from_str(p).ok())?,
        },
        "resummarize" => Request::Resummarize { id: num(1)? },
        "keep" => Request::KeepAsNote { id: num(1)? },
        "tags" => Request::SetTags { id: num(1)?, tags: args[2..].to_vec() },
        "show" => Request::ShowVersion { id: num(1)?, transcript: num(2)? },
        "vault" => Request::SetVault {
            on: match a(1)? {
                "on" => true,
                "off" => false,
                _ => return None,
            },
            dir: a(2).filter(|d| *d != "-").map(str::to_string),
            audio: match a(3) {
                None => None,
                Some("audio") => Some(true),
                Some("no-audio") => Some(false),
                Some(_) => return None,
            },
        },
        "delete" => Request::Delete { id: num(1)? },
        "delete-audio" => Request::DeleteAudio { id: num(1)? },
        "delete-all" => Request::DeleteAll,
        "restore" => Request::Restore { id: num(1)? },
        "empty-trash" => Request::EmptyTrash,
        "export" => Request::Export { dir: a(1)?.to_string(), id: num(2) },
        "diagnose" => Request::Diagnose { log_lines: num(1).map(|n| n.clamp(1, u32::MAX as i64) as u32) },
        "ai-test" => Request::AiTest {
            config: serde_json::from_str(a(1)?).ok()?,
            api_key: a(2).map(|k| nurvoice_base::ai::Secret(k.to_string())),
        },
        "ai-models" => Request::AiModels {
            config: serde_json::from_str(a(1)?).ok()?,
            api_key: a(2).map(|k| nurvoice_base::ai::Secret(k.to_string())),
        },
        "accel-test" => Request::AccelTest { variant: a(1)?.to_string(), model: a(2).unwrap_or_default().to_string() },
        "apps" => Request::ListAudioApps,
        "meeting-start" => Request::MeetingStart { source: source(a(1)).ok()?, names: names(&args[1..]), me: None },
        "meeting-update" => Request::MeetingUpdate { source: source(a(1)).ok()?, names: names(&args[1..]), me: None },
        "meeting-levels" => Request::MeetingLevels,
        "meeting-stop" => Request::MeetingStop,
        "meeting-defaults" => Request::MeetingDefaults { source: source(a(1)).ok()? },
        "forget-names" => Request::ForgetNames { source: source(a(1)).ok()? },
        "speakers" => speakers(num(1)?, &args[2..])?,
        "pair" => pair(&args[1..])?,
        "pair-peer" => Request::PairPeer { ticket: a(1)?.to_string() },
        "unpair" => Request::Unpair { name: a(1)?.to_string() },
        "paired" => Request::PairedClients,
        "sync-now" => Request::SyncNow,
        "ai-cancel" => Request::CancelAi { id: num(1)? },
        "raw" => match decode_request(a(1)?) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{e}");
                return None;
            }
        },
        _ => return None,
    })
}

/// The QR code of `text` for the terminal, two module rows per text line,
/// with the quiet zone scanners need. `ansi`: dark on light whatever the
/// terminal's colors; without, dark modules are blocks (light background).
fn qr_lines(text: &str, ansi: bool) -> Option<Vec<String>> {
    use qrcodegen::{QrCode, QrCodeEcc};
    const QUIET: i32 = 4;
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium).ok()?;
    let (lo, hi) = (-QUIET, qr.size() + QUIET);
    // get_module is false (light) outside the symbol
    let dark = |x: i32, y: i32| qr.get_module(x, y);
    let mut lines = Vec::new();
    for y in (lo..hi).step_by(2) {
        let mut line = String::new();
        if ansi {
            line.push_str("\x1b[30;47m");
        }
        for x in lo..hi {
            line.push(match (dark(x, y), y + 1 < hi && dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        if ansi {
            line.push_str("\x1b[0m");
        }
        lines.push(line);
    }
    Some(lines)
}

/// The answer to `pair`: the QR code to scan, then the same ticket as URI
/// and as a code to type.
fn print_pairing(p: &nurvoice_base::ipc::PairingInfo) {
    use std::io::IsTerminal;
    let ansi = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    match qr_lines(&p.uri, ansi) {
        Some(lines) => lines.iter().for_each(|l| println!("{l}")),
        None => eprintln!("nurvoicectl: the ticket is too long for a QR code"),
    }
    println!();
    println!("{}", p.uri);
    println!("code: {}", p.code);
    println!(
        "Scan the code with the app on \"{}\" within {} to pair it with {}. The code works once; a new one for \"{}\" makes this one void.",
        p.client,
        span(p.valid_for_secs),
        p.node,
        p.client
    );
}

/// "10 minutes", "1 hour", "90 seconds".
fn span(secs: u64) -> String {
    let (n, unit) = match secs {
        s if s % 3600 == 0 && s > 0 => (s / 3600, "hour"),
        s if s % 60 == 0 && s > 0 => (s / 60, "minute"),
        s => (s, "second"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// A TOML basic string.
fn toml_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The answer to `pair-peer`: the entry to add under `[node]`.
fn print_peer(p: &nurvoice_base::ipc::PeerEntry) {
    if p.device.is_some() {
        println!("Paired with {}. Restart nurvoiced to connect.", toml_str(&p.node));
        return;
    }
    println!("# sync with {}: add to the config and restart nurvoiced", toml_str(&p.node));
    println!("[[node.peers]]");
    if !p.url.is_empty() {
        println!("url = {}", toml_str(&p.url));
    }
    if let Some(f) = &p.fingerprint {
        println!("fingerprint = {}", toml_str(f));
    }
    if let Some(i) = &p.iroh {
        println!("iroh = {}", toml_str(i));
    }
    if !p.relays.is_empty() {
        println!("relays = [{}]", p.relays.iter().map(|r| toml_str(r)).collect::<Vec<_>>().join(", "));
    }
    println!("token = {}", toml_str(&p.token));
}

/// Prints every event as one line until the stream ends.
fn events(levels: bool) -> ExitCode {
    let stream = Client::connect().and_then(|c| c.subscribe(levels));
    let mut stream = match stream {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nurvoicectl: {e} ({})", default_addr());
            return ExitCode::FAILURE;
        }
    };
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    loop {
        match stream.next_event() {
            Ok(Some(ev)) => {
                let line = serde_json::to_string(&ev).unwrap_or_default();
                if writeln!(out, "{line}").and_then(|_| out.flush()).is_err() {
                    return ExitCode::SUCCESS;
                }
            }
            Ok(None) => return ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("nurvoicectl: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
}

/// Explicit recovery must work even when no service can be reached.
fn reset_config(yes: bool) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Write};
    let path = nurvoice_base::paths::config_file();
    if !yes {
        eprint!("Reset {} to defaults? This can remove old snippet audio after restart. [y/N] ", path.display());
        std::io::stderr().flush()?;
        let mut reply = String::new();
        std::io::stdin().read_line(&mut reply)?;
        if !matches!(reply.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(Error::new(ErrorKind::Interrupted, "reset cancelled"));
        }
    }
    nurvoice_ipc::reset_config(&path)?;
    println!("Reset {}. Restart nurvoiced to apply the defaults.", path.display());
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(unix)]
    let args = {
        let mut args = args;
        if let Some(path) = server::option(&mut args) {
            return server::run(&path, &args);
        }
        if args.first().is_some_and(|s| s == "join" || (s == "pair" && args.iter().any(|a| a == "--client"))) {
            return server::run(&server::socket(), &args);
        }
        args
    };
    if args.first().is_some_and(|s| s == "renew-device") {
        if args != ["renew-device", "--yes"] { return usage(); }
        return match nurvoice_ipc::request_renewal(&default_addr()) {
            Ok(()) => { println!("Restart nurvoiced, then pair again with a fresh code."); ExitCode::SUCCESS }
            Err(e) => { eprintln!("nurvoicectl: {e}"); ExitCode::FAILURE }
        };
    }
    if args.first().map(String::as_str) == Some("config") {
        let yes = match &args[1..] {
            [cmd] if cmd == "reset" => false,
            [cmd, flag] if cmd == "reset" && flag == "--yes" => true,
            _ => return usage(),
        };
        return match reset_config(yes) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("nurvoicectl: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if args.first().map(String::as_str) == Some("--version") {
        println!("nurvoicectl {}", nurvoice_base::VERSION);
        return ExitCode::SUCCESS;
    }
    if args.first().map(String::as_str) == Some("events") {
        return events(args.get(1).map(String::as_str) == Some("levels"));
    }
    let Some(req) = parse(&args) else { return usage() };
    let client = Client::connect();
    // Never replay a request after sending it, or bypass a permission failure.
    #[cfg(unix)]
    if let Err(nurvoice_ipc::ClientError::Unreachable(e)) = &client
        && matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)
        && args[0] == "transcribe"
        && std::path::Path::new(&server::socket()).exists()
    {
        return server::run(&server::socket(), &args);
    }
    let result = client.and_then(|mut c| c.call(&req));
    match result {
        Ok(resp) => {
            let out = match resp {
                Response::Done => return ExitCode::SUCCESS,
                Response::Transcription { text, .. } if args[0] == "transcribe" && !args.iter().any(|a| a == "--json") => {
                    println!("{text}");
                    return ExitCode::SUCCESS;
                }
                Response::Pairing(p) => {
                    print_pairing(&p);
                    return ExitCode::SUCCESS;
                }
                Response::Peer(p) => {
                    print_peer(&p);
                    return ExitCode::SUCCESS;
                }
                Response::Recordings(v) | Response::Transcripts(v) | Response::Timeline(v) => v,
                other => serde_json::to_value(&other).map(|v| v["data"].clone()).unwrap_or_default(),
            };
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("nurvoicectl: {e} ({})", default_addr());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_qr_code_has_its_quiet_zone_and_both_halves() {
        let lines = qr_lines("NURVOICE://PAIR/NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", false).unwrap();
        let width = lines[0].chars().count();
        assert!(lines.iter().all(|l| l.chars().count() == width), "every line as wide");
        assert_eq!(lines.len(), width.div_ceil(2), "two module rows per line");
        assert!(lines[0].chars().all(|c| c == ' ') && lines[1].chars().all(|c| c == ' '), "quiet zone on top");
        assert!(lines[2].starts_with("    ") && lines[2].contains('█'), "a finder pattern after the quiet zone");
        let ansi = qr_lines("NURVOICE://PAIR/NV1X", true).unwrap();
        assert!(ansi[0].starts_with("\x1b[30;47m") && ansi[0].ends_with("\x1b[0m"));
    }

    #[test]
    fn spans_and_toml_strings() {
        assert_eq!(span(600), "10 minutes");
        assert_eq!(span(3600), "1 hour");
        assert_eq!(span(90), "90 seconds");
        assert_eq!(toml_str("a\"b\\c"), r#""a\"b\\c""#);
    }

    #[test]
    fn pair_unpair_and_paired_parse() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let pair = |name: &str, own: bool, valid_for_secs: Option<u64>| Some(Request::Pair { name: name.into(), own, valid_for_secs });
        assert_eq!(parse(&args("pair iphone")), pair("iphone", true, None));
        assert_eq!(parse(&args("pair n8n foreign")), pair("n8n", false, None));
        #[cfg(unix)]
        assert_eq!(parse(&args("pair n8n --client")), pair("n8n", false, None));
        assert_eq!(parse(&args("pair --client")), None);
        assert_eq!(parse(&args("pair n8n other")), None);
        assert_eq!(parse(&args("pair")), None);
        assert_eq!(parse(&args("pair iphone --valid-for 30")), pair("iphone", true, Some(1800)));
        assert_eq!(parse(&args("pair n8n foreign --valid-for 2h")), pair("n8n", false, Some(7200)));
        assert_eq!(parse(&args("pair iphone --valid-for=90s")), pair("iphone", true, Some(90)));
        assert_eq!(parse(&args("pair iphone --valid-for 24h")), pair("iphone", true, Some(86_400)));
        assert_eq!(parse(&args("pair iphone --valid-for 25h")), None, "at most 24 hours");
        assert_eq!(parse(&args("pair iphone --valid-for 10s")), None, "at least a minute");
        assert_eq!(parse(&args("pair iphone --valid-for 5x")), None);
        assert_eq!(parse(&args("pair iphone --valid-for")), None);
        assert_eq!(parse(&args("pair iphone foreign foreign")), None);
        assert_eq!(parse(&args("pair-peer NV1ABC")), Some(Request::PairPeer { ticket: "NV1ABC".into() }));
        assert_eq!(parse(&args("pair-peer")), None);
        assert_eq!(parse(&args("unpair iphone")), Some(Request::Unpair { name: "iphone".into() }));
        assert_eq!(parse(&args("paired")), Some(Request::PairedClients));
        assert_eq!(parse(&args("sync-now")), Some(Request::SyncNow));
        assert_eq!(parse(&args("ai-cancel 7")), Some(Request::CancelAi { id: 7 }));
        assert_eq!(parse(&args("ai-cancel")), None);
    }
}
