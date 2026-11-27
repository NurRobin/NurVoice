use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode};
use nurvoice_base::chord::{ALT, Binding, Bindings, CTRL, Gesture, Hotkey, HotkeyEvent, SHIFT, Target};
use nurvoice_base::keys::Key;
use nurvoice_platform::linux::hotkeys;

const FAKE: &str = "NurVoice selftest kbd";

fn probe(filter: String) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    // the chords this test presses, whatever the standard ones are; the fake keyboard has no Meta key
    let space = |mods| Binding { mods, key: Key::KEY_SPACE };
    let bindings = Bindings {
        snippet: Hotkey { chord: space(CTRL | ALT), gesture: Gesture::Hold },
        memo: Some(Hotkey { chord: space(CTRL | ALT | SHIFT), gesture: Gesture::Tap }),
        meeting: None,
    };
    let grabs = hotkeys::spawn(tx, vec![filter], bindings, hotkeys::Tally::default(), false)?;
    // "away" and "back" on stdin stand in for the session being locked and unlocked
    thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            match line.trim() {
                "away" => grabs.set_present(false),
                "back" => grabs.set_present(true),
                _ => {}
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) {
            println!("{ev:?}");
        }
    }
    Ok(())
}

fn find_by_name(name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir("/dev/input").ok()? {
        let p = e.ok()?.path();
        if !p.file_name()?.to_str()?.starts_with("event") {
            continue;
        }
        if let Ok(d) = RawDevice::open(&p)
            && d.name() == Some(name)
        {
            return Some(p);
        }
    }
    None
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> Result<T> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if let Some(v) = f() {
            return Ok(v);
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!("timeout waiting for {what}")
}

fn key(fake: &mut VirtualDevice, k: KeyCode, v: i32) -> Result<()> {
    fake.emit(&[InputEvent::new(EventType::KEY.0, k.0, v)])?;
    thread::sleep(Duration::from_millis(15));
    Ok(())
}

pub fn main() -> Result<()> {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("probe") {
        return probe(args.next().context("filter")?);
    }

    let mut keys = AttributeSet::<KeyCode>::new();
    for k in [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTALT, KeyCode::KEY_LEFTSHIFT, KeyCode::KEY_SPACE, KeyCode::KEY_A] {
        keys.insert(k);
    }
    let mut fake = VirtualDevice::builder()?
        .name(FAKE)
        .input_id(InputId::new(BusType::BUS_USB, 0x1d6b, 0x0104, 1))
        .with_keys(&keys)?
        .build()?;
    let fake_path = wait_for("fake device node", || find_by_name(FAKE))?;
    println!("fake keyboard: {}", fake_path.display());

    let mut child = Command::new(std::env::current_exe()?)
        .args(["probe", FAKE])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut session = child.stdin.take().unwrap();
    let (hk_tx, hk_rx) = mpsc::channel::<String>();
    let out = child.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = hk_tx.send(line);
        }
    });

    let mirror_name = format!("NurVoice mirror ({FAKE})");
    let mirror_path = wait_for("mirror device", || find_by_name(&mirror_name))?;
    println!("mirror: {}", mirror_path.display());
    let (m_tx, m_rx) = mpsc::channel::<(u16, i32)>();
    let mut mirror = RawDevice::open(&mirror_path)?;
    thread::spawn(move || {
        while let Ok(evs) = mirror.fetch_events() {
            for e in evs {
                if e.event_type() == EventType::KEY {
                    let _ = m_tx.send((e.code(), e.value()));
                }
            }
        }
    });
    // give the grab a moment after the mirror appears
    thread::sleep(Duration::from_millis(200));

    use KeyCode as K;
    key(&mut fake, K::KEY_LEFTSHIFT, 1)?;
    key(&mut fake, K::KEY_LEFTSHIFT, 0)?;
    // short dictation, modifiers released before Space
    key(&mut fake, K::KEY_LEFTCTRL, 1)?;
    key(&mut fake, K::KEY_LEFTALT, 1)?;
    key(&mut fake, K::KEY_SPACE, 1)?;
    key(&mut fake, K::KEY_LEFTCTRL, 0)?;
    key(&mut fake, K::KEY_LEFTALT, 0)?;
    for _ in 0..3 {
        key(&mut fake, K::KEY_SPACE, 2)?;
    }
    key(&mut fake, K::KEY_SPACE, 0)?;
    // long toggle
    key(&mut fake, K::KEY_LEFTCTRL, 1)?;
    key(&mut fake, K::KEY_LEFTALT, 1)?;
    key(&mut fake, K::KEY_LEFTSHIFT, 1)?;
    key(&mut fake, K::KEY_SPACE, 1)?;
    key(&mut fake, K::KEY_SPACE, 0)?;
    key(&mut fake, K::KEY_LEFTSHIFT, 0)?;
    key(&mut fake, K::KEY_LEFTALT, 0)?;
    key(&mut fake, K::KEY_LEFTCTRL, 0)?;
    thread::sleep(Duration::from_millis(200));

    let forwarded: Vec<(u16, i32)> = m_rx.try_iter().collect();
    let hotkeys: Vec<String> = hk_rx.try_iter().collect();
    println!("forwarded: {forwarded:?}");
    println!("hotkeys:   {hotkeys:?}");

    let space_leaked = forwarded.iter().any(|(c, _)| *c == K::KEY_SPACE.0);
    let expected_fwd: Vec<(u16, i32)> = [
        (K::KEY_LEFTSHIFT, 1), (K::KEY_LEFTSHIFT, 0),
        (K::KEY_LEFTCTRL, 1), (K::KEY_LEFTALT, 1), (K::KEY_LEFTCTRL, 0), (K::KEY_LEFTALT, 0),
        (K::KEY_LEFTCTRL, 1), (K::KEY_LEFTALT, 1), (K::KEY_LEFTSHIFT, 1),
        (K::KEY_LEFTSHIFT, 0), (K::KEY_LEFTALT, 0), (K::KEY_LEFTCTRL, 0),
    ]
    .iter()
    .map(|(k, v)| (k.0, *v))
    .collect();
    let expected_hk = [HotkeyEvent::Down(Target::Snippet), HotkeyEvent::Up(Target::Snippet), HotkeyEvent::Toggle(Target::Memo)]
        .map(|h| format!("{h:?}"));
    ensure!(!space_leaked, "Space reached the mirror");
    ensure!(forwarded == expected_fwd, "unexpected forwarding");
    ensure!(hotkeys == expected_hk, "unexpected hotkeys");
    println!("OK: chords consumed, modifiers forwarded, hotkeys fired");

    // a locked screen: the keyboard is let go with a key still held, the
    // mirror goes, and what is typed then never reaches the service
    use std::io::Write;
    key(&mut fake, K::KEY_LEFTSHIFT, 1)?;
    writeln!(session, "away")?;
    let mut check = RawDevice::open(&fake_path)?;
    wait_for("grab released while away", || check.grab().ok())?;
    check.ungrab()?;
    drop(check);
    wait_for("mirror removed while away", || find_by_name(&mirror_name).is_none().then_some(()))?;
    key(&mut fake, K::KEY_LEFTSHIFT, 0)?;
    key(&mut fake, K::KEY_LEFTCTRL, 1)?;
    key(&mut fake, K::KEY_LEFTALT, 1)?;
    key(&mut fake, K::KEY_SPACE, 1)?;
    key(&mut fake, K::KEY_SPACE, 0)?;
    key(&mut fake, K::KEY_LEFTALT, 0)?;
    thread::sleep(Duration::from_millis(300));
    ensure!(find_by_name(&mirror_name).is_none(), "a keyboard was taken while away");
    let while_away: Vec<String> = hk_rx.try_iter().collect();
    ensure!(while_away.is_empty(), "hotkeys fired while away: {while_away:?}");
    // back with Ctrl still down: the grab waits for its release, then the chords work again
    writeln!(session, "back")?;
    thread::sleep(Duration::from_millis(200));
    ensure!(find_by_name(&mirror_name).is_none(), "grabbed with a key still held");
    key(&mut fake, K::KEY_LEFTCTRL, 0)?;
    wait_for("mirror back", || find_by_name(&mirror_name))?;
    thread::sleep(Duration::from_millis(200));
    key(&mut fake, K::KEY_LEFTCTRL, 1)?;
    key(&mut fake, K::KEY_LEFTALT, 1)?;
    key(&mut fake, K::KEY_SPACE, 1)?;
    key(&mut fake, K::KEY_SPACE, 0)?;
    key(&mut fake, K::KEY_LEFTALT, 0)?;
    key(&mut fake, K::KEY_LEFTCTRL, 0)?;
    thread::sleep(Duration::from_millis(200));
    let after: Vec<String> = hk_rx.try_iter().collect();
    let expected_after = [HotkeyEvent::Down(Target::Snippet), HotkeyEvent::Up(Target::Snippet)].map(|h| format!("{h:?}"));
    ensure!(after == expected_after, "hotkeys after coming back: {after:?}");
    println!("OK: away released the keyboard and its mirror, back took it again");

    // kill -9 must free the device immediately
    let pid = child.id() as i32;
    let t0 = Instant::now();
    unsafe { libc::kill(pid, libc::SIGKILL) };
    child.wait()?;
    let mut check = RawDevice::open(&fake_path)?;
    wait_for("grab released", || check.grab().ok())?;
    let freed = t0.elapsed();
    check.ungrab()?;
    let mirror_gone = wait_for("mirror removed", || find_by_name(&mirror_name).is_none().then_some(()));
    ensure!(mirror_gone.is_ok(), "mirror device still present after kill -9");
    println!("OK: kill -9 released the grab after {freed:.0?}, mirror removed");
    Ok(())
}
