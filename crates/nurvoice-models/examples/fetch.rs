//! Downloads catalog models into the model directory, the way the settings do
//! (resumable, every file checked against the catalog).
//!
//!     cargo run -p nurvoice-models --example fetch -- parakeet-v3-int8 silero-vad-onnx

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use nurvoice_models::{Catalog, Downloader, models_dir};

fn main() {
    let (catalog, err) = Catalog::load();
    if let Some(e) = err {
        eprintln!("models.toml: {e}");
    }
    let dir = models_dir();
    let ids: Vec<String> = std::env::args().skip(1).collect();
    if ids.is_empty() {
        eprintln!("usage: fetch ID...; known: {}", catalog.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>().join(" "));
        std::process::exit(2);
    }
    let cancel = AtomicBool::new(false);
    let dl = Downloader::new();
    for id in ids {
        let Some(m) = catalog.get(&id) else {
            eprintln!("{id}: not in the catalog");
            std::process::exit(2);
        };
        let mut last = Instant::now();
        let r = dl.download(m, &dir, &cancel, &mut |p| {
            if last.elapsed().as_secs() >= 5 || p.done == p.total {
                last = Instant::now();
                eprintln!("{id}: {} {}/{} MB", p.file, p.done >> 20, p.total >> 20);
            }
        });
        match r {
            Ok(path) => println!("{id}: {}", path.display()),
            Err(e) => {
                eprintln!("{id}: {e}");
                std::process::exit(1);
            }
        }
    }
}
