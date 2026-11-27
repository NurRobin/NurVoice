//! Stand-in for the `nurvoice-asr` child in the server tests: speaks the
//! real protocol through `asr_proto::serve`, loads no model.
//!
//! The text is "stub: <n> samples"; a request with initial_prompt "hold"
//! runs until it is aborted (at most 30 s).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use nurvoice_base::asr_proto::{Aborted, AsrParams, Caps, Engine, Raw, Segment, serve};

struct Stub;

impl Engine for Stub {
    fn transcribe(
        &mut self,
        samples: &[f32],
        params: &AsrParams,
        abort: &AtomicBool,
    ) -> Result<Raw> {
        if params.initial_prompt.as_deref() == Some("hold") {
            let t0 = Instant::now();
            while !abort.load(Ordering::Relaxed) && t0.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if abort.load(Ordering::Relaxed) {
            return Err(Aborted.into());
        }
        let text = format!("stub: {} samples", samples.len());
        let end_ms = samples.len() as i64 * 1000 / 16_000;
        Ok(Raw {
            segments: vec![Segment::new(0, end_ms, text.clone())],
            text,
        })
    }

    fn caps(&self) -> Caps {
        Caps {
            language_select: false,
            prompt: true,
            beam: false,
            timestamps: true,
            translate: false,
            max_secs: None,
        }
    }
}

fn main() -> Result<()> {
    serve(std::io::stdin(), std::io::stdout().lock(), || {
        Ok(Box::new(Stub))
    })
}
