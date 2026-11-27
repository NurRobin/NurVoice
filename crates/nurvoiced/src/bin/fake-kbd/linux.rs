use std::io::BufRead;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use evdev::raw_stream::RawDevice;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode};

fn key(name: &str) -> Result<KeyCode> {
    Ok(match name {
        "ctrl" => KeyCode::KEY_LEFTCTRL,
        "alt" => KeyCode::KEY_LEFTALT,
        "shift" => KeyCode::KEY_LEFTSHIFT,
        "meta" => KeyCode::KEY_LEFTMETA,
        "capslock" => KeyCode::KEY_CAPSLOCK,
        "space" => KeyCode::KEY_SPACE,
        "a" => KeyCode::KEY_A,
        _ => bail!("unknown key {name}"),
    })
}

pub fn main() -> Result<()> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for k in ["ctrl", "alt", "shift", "meta", "capslock", "space", "a"] {
        keys.insert(key(k)?);
    }
    let tag = std::env::args().nth(1).unwrap_or_default();
    let name = format!("NurVoice selftest kbd {tag}");
    let mut dev = VirtualDevice::builder()?
        .name(name.trim_end())
        .input_id(InputId::new(BusType::BUS_USB, 0x1d6b, 0x0104, 1))
        .with_keys(&keys)?
        .build()?;
    let node = {
        let start = Instant::now();
        loop {
            if let Some(p) = dev.enumerate_dev_nodes_blocking()?.next() {
                break p?;
            }
            if start.elapsed() > Duration::from_secs(5) {
                bail!("device node did not appear");
            }
            thread::sleep(Duration::from_millis(20));
        }
    };
    println!("ready {}", node.display());
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let mut w = line.split_whitespace();
        match (w.next(), w.next()) {
            (Some("down"), Some(k)) => dev.emit(&[InputEvent::new(EventType::KEY.0, key(k)?.0, 1)])?,
            (Some("up"), Some(k)) => dev.emit(&[InputEvent::new(EventType::KEY.0, key(k)?.0, 0)])?,
            (Some("sleep"), Some(ms)) => thread::sleep(Duration::from_millis(ms.parse()?)),
            (Some("grabbed?"), _) => {
                let mut d = RawDevice::open(&node)?;
                match d.grab() {
                    Ok(()) => {
                        d.ungrab()?;
                        println!("free");
                    }
                    Err(_) => println!("grabbed"),
                }
            }
            _ => bail!("bad command: {line}"),
        }
        thread::sleep(Duration::from_millis(15));
    }
    Ok(())
}
