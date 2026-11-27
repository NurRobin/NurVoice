//! Sounds of the app: switches, buttons, assistant steps, saved. The switch
//! and the volume are the daemon's (`sounds`, `sound_volume` in the config);
//! one player lives as long as the app and is only created once sounds are on.
//! Recordings and the microphone test play through the same output
//! (`abspielen`), each on a stream of its own; no player program is needed.
//!
//! A run with screenshot aids (NV_*) or a test archive (NURVOICE_DATA_DIR,
//! NURVOICE_SOCKET) plays nothing unless NURVOICE_SOUND_SINK names an output,
//! so headless runs never reach the real speakers.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use nurvoice_base::ports::SoundSink;
use nurvoice_base::sound::{Silent, Sound, Sounds, Volume};

static KLANG: Mutex<Option<Sounds>> = Mutex::new(None);

/// The one player, shared by every `Sounds` the settings create.
struct Geteilt(Arc<dyn SoundSink>);

impl SoundSink for Geteilt {
    fn play(&self, sound: Sound, gain: f32) {
        self.0.play(sound, gain);
    }
}

fn ziel() -> Option<String> {
    std::env::var("NURVOICE_SOUND_SINK").ok().filter(|s| !s.is_empty())
}

fn testlauf() -> bool {
    cfg!(test)
        || std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("NV_"))
        || std::env::var_os("NURVOICE_DATA_DIR").is_some()
        || std::env::var_os("NURVOICE_SOCKET").is_some()
}

fn player() -> Arc<dyn SoundSink> {
    static PLAYER: OnceLock<Arc<dyn SoundSink>> = OnceLock::new();
    PLAYER
        .get_or_init(|| {
            let ziel = ziel();
            if ziel.is_none() && testlauf() {
                return Arc::new(Silent);
            }
            Arc::from(nurvoice_platform::sound::player(ziel.as_deref()))
        })
        .clone()
}

/// Plays a recording (Ogg/Opus from the archive) or a WAV (the microphone
/// test) until its end or until the handle is dropped. None when the file
/// cannot be read, the output fails, or a test run names no output.
pub fn abspielen(datei: &Path) -> Option<nurvoice_platform::sound::Playback> {
    let ziel = ziel();
    if ziel.is_none() && testlauf() {
        return None;
    }
    let quelle = match quelle(datei) {
        Ok(q) => q,
        Err(e) => {
            eprintln!("play {}: {e}", datei.display());
            return None;
        }
    };
    nurvoice_platform::sound::play(quelle.0, quelle.1, ziel.as_deref())
        .inspect_err(|e| eprintln!("play {}: {e:#}", datei.display()))
        .ok()
}

/// Plays `von_ms` to `bis_ms` of a recording's track (Ogg/Opus from the
/// archive): the clip of one voice of a gespräch. None like `abspielen`.
pub fn ausschnitt(datei: &Path, von_ms: i64, bis_ms: i64) -> Option<nurvoice_platform::sound::Playback> {
    let ziel = ziel();
    if ziel.is_none() && testlauf() {
        return None;
    }
    let mut stream = match nurvoice_base::opusfile::Stream::open(datei) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("play {}: {e:#}", datei.display());
            return None;
        }
    };
    let rate = nurvoice_base::audio::RATE as i64;
    let pull = begrenzt(move |out: &mut [f32]| stream.fill(out).unwrap_or(0), (von_ms.max(0) * rate / 1000) as usize, ((bis_ms - von_ms).max(0) * rate / 1000) as usize);
    nurvoice_platform::sound::play(Box::new(pull), nurvoice_base::audio::RATE, ziel.as_deref())
        .inspect_err(|e| eprintln!("play {}: {e:#}", datei.display()))
        .ok()
}

/// A source that skips its first `ab` samples and ends after `laenge` more.
fn begrenzt(mut fill: impl FnMut(&mut [f32]) -> usize + Send + 'static, ab: usize, laenge: usize) -> impl FnMut(&mut [f32]) -> usize + Send + 'static {
    let (mut weg, mut rest) = (ab, laenge);
    let mut puffer = vec![0f32; 4096];
    move |out: &mut [f32]| {
        while weg > 0 {
            let n = weg.min(puffer.len());
            let got = fill(&mut puffer[..n]);
            if got == 0 {
                return 0;
            }
            weg -= got;
        }
        let n = out.len().min(rest);
        let got = fill(&mut out[..n]);
        rest -= got;
        got
    }
}

/// The samples of a file as the output pulls them, and their rate.
fn quelle(datei: &Path) -> Result<(nurvoice_platform::sound::Pull, u32), String> {
    if datei.extension().is_some_and(|e| e == "wav") {
        let bytes = std::fs::read(datei).map_err(|e| e.to_string())?;
        let (rate, samples) = nurvoice_base::sound::decode_wav(&bytes).ok_or("not a 16-bit WAV")?;
        let mut pos = 0;
        let pull = move |out: &mut [f32]| {
            let n = out.len().min(samples.len() - pos);
            out[..n].copy_from_slice(&samples[pos..pos + n]);
            pos += n;
            n
        };
        return Ok((Box::new(pull), rate));
    }
    let mut stream = nurvoice_base::opusfile::Stream::open(datei).map_err(|e| format!("{e:#}"))?;
    let pull = move |out: &mut [f32]| stream.fill(out).unwrap_or(0);
    Ok((Box::new(pull), nurvoice_base::audio::RATE))
}

/// Takes over the setting; called at start and whenever it changes.
pub fn einstellen(an: bool, stufe: Volume) {
    let sink: Box<dyn SoundSink> = if an { Box::new(Geteilt(player())) } else { Box::new(Silent) };
    *KLANG.lock().unwrap() = Some(Sounds::new(an, stufe, sink));
}

pub fn spiel(s: Sound) {
    if let Some(k) = KLANG.lock().unwrap().as_ref() {
        k.play(s);
    }
}

/// From the Slint side, by the clip's name ("toggle_on", "press", ...).
pub fn spiel_name(name: &str) {
    if let Some(s) = Sound::from_name(name) {
        spiel(s);
    }
}

/// Takes the setting over and shows it in the KLÄNGE section.
pub fn zeichnen(ui: &crate::AppWindow, cfg: &crate::settings::Settings) {
    use slint::ComponentHandle;
    einstellen(cfg.sounds(), cfg.sound_volume());
    let k = ui.global::<crate::Klang>();
    k.set_an(cfg.sounds());
    k.set_stufe(Volume::ALL.iter().position(|v| *v == cfg.sound_volume()).unwrap_or(0) as i32);
}

type Einst = std::rc::Rc<std::cell::RefCell<crate::Einst>>;

/// Wires the KLÄNGE section and the clips the Slint parts ask for.
pub fn verbinden(ui: &crate::AppWindow, es: &Einst, st: &std::rc::Rc<std::cell::RefCell<crate::State>>) {
    use slint::ComponentHandle;
    zeichnen(ui, &es.borrow().cfg);
    let k = ui.global::<crate::Klang>();
    k.on_spiel(|name| spiel_name(&name));
    // a change applies to the app at once, to the daemon after its restart
    let aendern = move |ui: &crate::AppWindow, es: &Einst, f: &dyn Fn(&mut crate::settings::Settings)| {
        f(&mut es.borrow_mut().cfg);
        zeichnen(ui, &es.borrow().cfg);
    };
    let (w, es, st) = (ui.as_weak(), es.clone(), st.clone());
    k.on_waehlen(move |i| {
        let Some(ui) = w.upgrade() else { return };
        let stufe = (i > 0).then(|| Volume::ALL[(i as usize - 1).min(Volume::ALL.len() - 1)]);
        aendern(&ui, &es, &|c| {
            c.set_bool("sounds", stufe.is_some());
            if let Some(v) = stufe {
                c.set_str("sound_volume", v.name());
            }
        });
        if crate::uebernehmen(&ui, &es, &st) {
            ui.invoke_quittiere("sounds".into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_skips_its_start_and_ends_on_time() {
        // a source counting 0, 1, 2, ... up to 10 000 samples
        let mut i = 0usize;
        let quelle = move |out: &mut [f32]| {
            let n = out.len().min(10_000 - i);
            for (k, s) in out[..n].iter_mut().enumerate() {
                *s = (i + k) as f32;
            }
            i += n;
            n
        };
        let mut pull = begrenzt(quelle, 5000, 3000);
        let mut alles = Vec::new();
        let mut buf = [0f32; 700];
        loop {
            let n = pull(&mut buf);
            if n == 0 {
                break;
            }
            alles.extend_from_slice(&buf[..n]);
        }
        assert_eq!(alles.len(), 3000);
        assert_eq!((alles[0], alles[2999]), (5000.0, 7999.0));
        // past the end of the track: silence ends at once
        let mut leer = begrenzt(|_: &mut [f32]| 0, 100, 100);
        assert_eq!(leer(&mut buf), 0);
    }
}
