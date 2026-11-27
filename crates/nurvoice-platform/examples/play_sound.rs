//! Plays feedback sounds through the same output the daemon uses.
//!
//!     cargo run -p nurvoice-platform --example play_sound -- [--sink NODE] [--volume low|medium|high] [NAME...]
//!
//! Without names it plays every sound in turn.

use std::time::Duration;

use nurvoice_base::sound::{Sound, Volume};

fn main() {
    env_logger_lite();
    let mut args = std::env::args().skip(1);
    let (mut sink, mut volume, mut names) = (None, Volume::Low, Vec::new());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--sink" => sink = args.next(),
            "--volume" => volume = Volume::from_name(&args.next().unwrap_or_default()),
            n => names.push(Sound::from_name(n).unwrap_or_else(|| panic!("unknown sound {n:?}"))),
        }
    }
    if names.is_empty() {
        names = Sound::ALL.to_vec();
    }
    let player = nurvoice_platform::sound::player(sink.as_deref());
    for s in names {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        println!("{:<14} {:>4} ms  played at {}.{:06}", s.name(), s.duration_ms(), t.as_secs() % 60, t.subsec_micros());
        player.play(s, volume.gain());
        std::thread::sleep(Duration::from_millis(s.duration_ms() as u64 + 600));
    }
}

/// Warnings of the player on stderr without pulling in a logger crate.
fn env_logger_lite() {
    struct L;
    impl log::Log for L {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Warn
        }
        fn log(&self, r: &log::Record) {
            eprintln!("{}: {}", r.level(), r.args());
        }
        fn flush(&self) {}
    }
    let _ = log::set_logger(&L).map(|()| log::set_max_level(log::LevelFilter::Warn));
}
