//! Sends one audio file through the Connect bridge of a pairing ticket the
//! way the iOS app does in the background: the core plans the transfers,
//! curl runs them as URLSession would (public HTTPS only, no route to the
//! node), until the sealed result has come back and opened.
//!
//!   NV_TICKET_FILE=ticket.txt cargo run --release -p nurvoice-mobile \
//!       --example bridge_probe -- clip.wav [language]
//!
//! The ticket needs a token (a headless server's `--ticket`), a bridge key
//! and a Connect URL; keep the ticket file private.

use std::process::Command;
use std::time::{Duration, Instant};

use nurvoice_mobile::secrets::MemorySecrets;
use nurvoice_mobile::*;

fn curl(t: &TransferRequest, dir: &std::path::Path) -> Result<TransferResponse, String> {
    let head = dir.join("head");
    let body = dir.join("body");
    let mut c = Command::new("curl");
    c.args(["-sS", "--max-time", "120", "-X", &t.method, "-D"])
        .arg(&head)
        .arg("-o")
        .arg(&body)
        .args(["-w", "%{http_code}"]);
    for h in &t.headers {
        c.arg("-H").arg(format!("{}: {}", h.name, h.value));
    }
    if let Some(f) = &t.body_file {
        c.arg("--data-binary").arg(format!("@{f}"));
    }
    let out = c.arg(&t.url).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let status: u16 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .map_err(|_| "no status".to_string())?;
    let headers = std::fs::read_to_string(&head)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| HttpHeader {
            name: k.trim().to_ascii_lowercase(),
            value: v.trim().to_string(),
        })
        .collect();
    Ok(TransferResponse {
        status,
        headers,
        body: Some(std::fs::read(&body).unwrap_or_default()),
        body_file: None,
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let ticket_file = std::env::var("NV_TICKET_FILE").expect("NV_TICKET_FILE");
    let ticket = std::fs::read_to_string(&ticket_file).expect("read ticket file");
    let ticket = ticket.lines().next().unwrap_or_default().to_string();
    let preview = preview_pairing(ticket.clone()).expect("pairing ticket");
    let connect = preview
        .connect_url
        .clone()
        .expect("the ticket names no Connect server");
    let mut args = std::env::args().skip(1);
    let audio = args.next().expect("audio file");
    let language = args.next();

    let dir = tempfile::tempdir().expect("temp dir");
    let core = NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: dir.path().join("core").to_string_lossy().into_owned(),
            source: "probe".into(),
            connect_url: Some(connect.clone()),
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: true,
        },
        MemorySecrets::new(),
    )
    .expect("open core");
    core.clone().pair(ticket, vec![]).await.expect("pair");
    println!("paired with {} via the bridge at {connect}", preview.name);

    let copy = dir.path().join("clip.wav");
    std::fs::copy(&audio, &copy).expect("copy audio");
    let rec = core
        .create_recording(RecordingKind::Memo, 1, 1, None)
        .expect("recording");
    core.add_audio(
        rec.clone(),
        copy.to_string_lossy().into_owned(),
        "audio/wav".into(),
        TrackRole::Mic,
        0,
    )
    .expect("add audio");
    core.enqueue_transcription(rec.clone(), false, language)
        .expect("enqueue");

    let wifi = NetworkConditions {
        network: NetworkKind::Wifi,
        expensive: false,
        constrained: false,
        low_power: false,
    };
    let started = Instant::now();
    let mut queue = core.next_transfers(wifi.clone(), vec![], 4).expect("plan");
    while started.elapsed() < Duration::from_secs(300) {
        let Some(t) = queue.pop() else {
            queue = core.next_transfers(wifi.clone(), vec![], 4).expect("plan");
            if queue.is_empty() {
                break;
            }
            continue;
        };
        if let Some(at) = t.not_before_ms {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            if at > now {
                tokio::time::sleep(Duration::from_millis(at - now)).await;
            }
        }
        let t0 = Instant::now();
        match curl(&t, dir.path()) {
            Ok(resp) => {
                println!(
                    "{:?} {} {} -> {} in {:.2} s",
                    t.purpose,
                    t.method,
                    t.url.rsplit('/').next().unwrap_or_default(),
                    resp.status,
                    t0.elapsed().as_secs_f64()
                );
                let out = core
                    .transfer_finished(t.transfer_id.clone(), resp)
                    .expect("take answer");
                if let Some(n) = &out.notice {
                    println!("notice {:?}", n.kind);
                }
                queue.extend(out.follow_up);
            }
            Err(e) => {
                println!("{:?} failed: {e}", t.purpose);
                core.transfer_failed(t.transfer_id.clone(), e, false).ok();
            }
        }
        let detail = core.recording(rec.clone()).expect("read recording");
        if let Some(tr) = detail.and_then(|d| d.transcript).filter(|t| !t.preview) {
            println!(
                "transcript after {:.2} s ({}, language {:?}): {}",
                started.elapsed().as_secs_f64(),
                tr.model,
                tr.language,
                tr.text
            );
            return;
        }
    }
    panic!("no transcript came back through the bridge");
}
