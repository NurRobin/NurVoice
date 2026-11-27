//! Shows the recording indicator in its states, for screenshots in a nested KWin:
//! overlay-demo [recording|memo|transcribing] [seconds]
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nurvoice_platform::linux::overlay::{Overlay, State};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "recording".into());
    let secs: f32 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(3.0);
    let level = Arc::new(AtomicU32::new(0));
    let mut ov = Overlay::spawn(true, false)?;
    ov.set(match mode.as_str() {
        "memo" => State::Recording { level: level.clone(), memo: true },
        "transcribing" => State::Transcribing,
        _ => State::Recording { level: level.clone(), memo: false },
    });
    let t0 = Instant::now();
    while t0.elapsed().as_secs_f32() < secs {
        // speech-like envelope
        let t = t0.elapsed().as_secs_f32();
        let peak = 0.02 + 0.5 * ((t * 7.0).sin() * (t * 2.3).sin()).abs();
        level.store(peak.to_bits(), Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(20));
    }
    ov.set(State::Hidden);
    std::thread::sleep(Duration::from_millis(200));
    Ok(())
}
