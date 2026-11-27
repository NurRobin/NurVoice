//! Minimal uinput mirror device. evdev's builder cannot set LED bits, but the
//! mirror must carry the keyboard LEDs so Caps/Num Lock still light up while the
//! physical keyboard is grabbed.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;

use evdev::raw_stream::RawDevice;
use evdev::{EventType, InputEvent, KeyCode};
use nurvoice_base::keys::Key;
use nurvoice_base::ports::Paster;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_MSC: u16 = 0x04;
const EV_LED: u16 = 0x11;

#[repr(C)]
struct InputIdC {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputIdC,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawEvent {
    sec: i64,
    usec: i64,
    kind: u16,
    code: u16,
    value: i32,
}

nix::ioctl_none!(ui_dev_create, b'U', 1);
nix::ioctl_none!(ui_dev_destroy, b'U', 2);
nix::ioctl_write_ptr!(ui_dev_setup, b'U', 3, UinputSetup);
nix::ioctl_write_int!(ui_set_evbit, b'U', 100);
nix::ioctl_write_int!(ui_set_keybit, b'U', 101);
nix::ioctl_write_int!(ui_set_relbit, b'U', 102);
nix::ioctl_write_int!(ui_set_mscbit, b'U', 104);
nix::ioctl_write_int!(ui_set_ledbit, b'U', 105);

pub const MIRROR_PREFIX: &str = "NurVoice mirror";

/// Name of the paste keyboard. Tests rename it to "NurVoice selftest paste …",
/// which the real KWin ignores (udev rule).
pub fn paste_name() -> String {
    std::env::var("NURVOICE_PASTE_NAME").unwrap_or_else(|_| "NurVoice paste".into())
}

pub struct Mirror {
    file: File,
}

impl Mirror {
    /// Create a virtual device with the same key, relative-axis, misc and LED
    /// capabilities as `src`.
    pub fn of(src: &RawDevice) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        let e = |r: nix::Result<i32>| r.map(|_| ()).map_err(io::Error::from);
        unsafe {
            if let Some(keys) = src.supported_keys() {
                e(ui_set_evbit(fd, EV_KEY as _))?;
                for k in keys.iter() {
                    e(ui_set_keybit(fd, k.0 as _))?;
                }
            }
            if let Some(rel) = src.supported_relative_axes() {
                e(ui_set_evbit(fd, EV_REL as _))?;
                for r in rel.iter() {
                    e(ui_set_relbit(fd, r.0 as _))?;
                }
            }
            if let Some(msc) = src.misc_properties() {
                e(ui_set_evbit(fd, EV_MSC as _))?;
                for m in msc.iter() {
                    e(ui_set_mscbit(fd, m.0 as _))?;
                }
            }
            if let Some(leds) = src.supported_leds() {
                e(ui_set_evbit(fd, EV_LED as _))?;
                for l in leds.iter() {
                    e(ui_set_ledbit(fd, l.0 as _))?;
                }
            }
            let id = src.input_id();
            let mut setup = UinputSetup {
                id: InputIdC {
                    bustype: 0x06, // BUS_VIRTUAL
                    vendor: id.vendor(),
                    product: id.product(),
                    version: id.version(),
                },
                name: [0; 80],
                ff_effects_max: 0,
            };
            let name = format!("{MIRROR_PREFIX} ({})", src.name().unwrap_or("keyboard"));
            let n = name.len().min(79);
            setup.name[..n].copy_from_slice(&name.as_bytes()[..n]);
            e(ui_dev_setup(fd, &setup))?;
            e(ui_dev_create(fd))?;
        }
        Ok(Self { file })
    }

    /// A virtual keyboard that only types paste chords. It declares the usual
    /// keyboard keys so udev tags it as a keyboard (and grants the session
    /// access, which the tests need to read it); hotkeys.rs skips it because it
    /// sits on BUS_VIRTUAL like the mirrors.
    pub fn paster() -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        let e = |r: nix::Result<i32>| r.map(|_| ()).map_err(io::Error::from);
        unsafe {
            e(ui_set_evbit(fd, EV_KEY as _))?;
            for k in 1..=KeyCode::KEY_MICMUTE.0 {
                e(ui_set_keybit(fd, k as _))?;
            }
            let mut setup = UinputSetup {
                id: InputIdC { bustype: 0x06, vendor: 0, product: 0, version: 1 },
                name: [0; 80],
                ff_effects_max: 0,
            };
            let name = paste_name();
            let n = name.len().min(79);
            setup.name[..n].copy_from_slice(&name.as_bytes()[..n]);
            e(ui_dev_setup(fd, &setup))?;
            e(ui_dev_create(fd))?;
        }
        Ok(Self { file })
    }

    /// Press the keys in order, then release them in reverse, one frame each,
    /// a few milliseconds apart so every client sees each change on its own.
    pub fn tap(&mut self, keys: &[KeyCode]) -> io::Result<()> {
        let pause = || std::thread::sleep(std::time::Duration::from_millis(4));
        for k in keys {
            self.emit(&[InputEvent::new(EventType::KEY.0, k.0, 1)])?;
            pause();
        }
        for k in keys.iter().rev() {
            self.emit(&[InputEvent::new(EventType::KEY.0, k.0, 0)])?;
            pause();
        }
        Ok(())
    }

    /// Write events and terminate the frame with SYN_REPORT.
    pub fn emit(&mut self, events: &[InputEvent]) -> io::Result<()> {
        let mut raw: Vec<RawEvent> = events
            .iter()
            .map(|e| RawEvent { sec: 0, usec: 0, kind: e.event_type().0, code: e.code(), value: e.value() })
            .collect();
        raw.push(RawEvent { sec: 0, usec: 0, kind: EV_SYN, code: 0, value: 0 });
        let bytes = unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const u8, raw.len() * size_of::<RawEvent>())
        };
        self.file.write_all(bytes)
    }

    /// Drain LED events the compositor wrote to the mirror (non-blocking).
    pub fn read_leds(&mut self) -> io::Result<Vec<InputEvent>> {
        let mut out = Vec::new();
        let mut buf = [0u8; size_of::<RawEvent>() * 16];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for chunk in buf[..n].as_chunks::<{ size_of::<RawEvent>() }>().0 {
                        let ev: RawEvent = unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                        if ev.kind == EV_LED {
                            out.push(InputEvent::new(EventType::LED.0, ev.code, ev.value));
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }
}

impl AsFd for Mirror {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        unsafe {
            let _ = ui_dev_destroy(self.file.as_raw_fd());
        }
    }
}

impl Paster for Mirror {
    fn paste(&mut self, keys: &[Key]) -> anyhow::Result<()> {
        let codes: Vec<KeyCode> = keys.iter().map(|k| KeyCode(k.0)).collect();
        Ok(self.tap(&codes)?)
    }
}
