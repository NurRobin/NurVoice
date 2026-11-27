//! Stand-in for the `nurvoice-asr` child: speaks the real protocol through
//! `asr_proto::serve`, loads no model and touches no GPU. Point nurvoiced at it
//! with NURVOICE_ASR_BIN.
//!
//! Behaviour: the text is "stub: <n> samples" (`--model` path containing
//! "fail-load" makes loading fail); a request with initial_prompt "hold" runs
//! until it is aborted (at most 30 s).
//!
//! For the pill test (tests/pill-check.sh): NURVOICE_STUB_DELAY_MS makes every
//! transcription take that long (abortable), and while the file named by
//! NURVOICE_STUB_FAIL_IF exists, transcriptions fail.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Engine, Raw, Segment, serve};

struct Stub;

impl Engine for Stub {
    fn transcribe(&mut self, samples: &[f32], params: &AsrParams, abort: &AtomicBool) -> Result<Raw> {
        let hold = if params.initial_prompt.as_deref() == Some("hold") {
            Duration::from_secs(30)
        } else {
            let ms = std::env::var("NURVOICE_STUB_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
            Duration::from_millis(ms)
        };
        let t0 = Instant::now();
        while !abort.load(Ordering::Relaxed) && t0.elapsed() < hold {
            std::thread::sleep(Duration::from_millis(5));
        }
        if abort.load(Ordering::Relaxed) {
            return Err(Aborted.into());
        }
        if std::env::var_os("NURVOICE_STUB_FAIL_IF").is_some_and(|p| std::path::Path::new(&p).exists()) {
            bail!("stub: failed on request");
        }
        let text = format!("stub: {} samples", samples.len());
        let end_ms = samples.len() as i64 * 1000 / 16_000;
        Ok(Raw { segments: vec![Segment::new(0, end_ms, text.clone())], text })
    }

    fn caps(&self) -> Caps {
        Caps { language_select: false, prompt: false, beam: false, timestamps: true, translate: false, max_secs: Some(1440) }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fail = args.iter().any(|a| a.contains("fail-load"));
    serve(std::io::stdin(), std::io::stdout().lock(), || {
        if fail {
            bail!("stub: model failed to load");
        }
        Ok(Box::new(Stub))
    })
}
