//! When this node last heard from each of the user's devices, and whether
//! one is there now. Only contacts of this node itself count, in either
//! direction; what another device says of a third one never does.
//!
//! Nothing here runs on a clock. An open connection (a long poll waits here
//! or there) is a device that is there; when it breaks, or an attempt gets
//! no answer, the device is away. A device that only calls now and then (a
//! phone) is there for [`RECENT_MS`] after its last call and unknown after
//! that, which is worked out when somebody asks.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use nurvoice_proto::swarm::RECENT_MS;
use nurvoice_proto::sync::DeviceId;

/// How often the time of a device that stays in contact is written at most.
const WRITE_EVERY_MS: u64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Default)]
struct Contact {
    /// Requests and long polls that run right now.
    open: usize,
    last_seen_ms: Option<u64>,
    /// The last attempt got no answer.
    failed: bool,
    written_ms: u64,
}

impl Contact {
    fn reachable(&self, now: u64) -> Option<bool> {
        if self.open > 0 {
            return Some(true);
        }
        if self.failed {
            return Some(false);
        }
        self.last_seen_ms
            .filter(|t| now.saturating_sub(*t) < RECENT_MS)
            .map(|_| true)
    }
}

type Watch = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Inner {
    contacts: BTreeMap<DeviceId, Contact>,
    file: Option<PathBuf>,
    watch: Option<Watch>,
}

#[derive(Default)]
pub struct Contacts(Mutex<Inner>);

/// A request or long poll with a device while it runs.
pub struct OpenContact {
    contacts: Arc<Contacts>,
    device: DeviceId,
    lost: bool,
}

impl OpenContact {
    /// The connection broke: the device is away from now on.
    pub fn lost(mut self) {
        self.lost = true;
    }
}

impl Drop for OpenContact {
    fn drop(&mut self) {
        if !self.contacts.lock().contacts.contains_key(&self.device) {
            return; // removed meanwhile
        }
        let lost = self.lost;
        self.contacts.change(self.device, |c, now| {
            c.open = c.open.saturating_sub(1);
            if lost {
                c.failed = true;
            } else if !c.failed {
                c.last_seen_ms = Some(now);
            }
        });
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Contacts {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Keeps the times in `file` over a restart. An unreadable file only
    /// means that they start anew.
    pub fn keep_in(&self, file: PathBuf) {
        let stored: BTreeMap<DeviceId, u64> = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("contacts: {} is not readable: {e}", file.display());
                BTreeMap::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                log::warn!("contacts: {}: {e}", file.display());
                BTreeMap::new()
            }
        };
        let mut inner = self.lock();
        for (id, at) in stored {
            let c = inner.contacts.entry(id).or_default();
            c.last_seen_ms = c.last_seen_ms.max(Some(at));
            c.written_ms = at;
        }
        inner.file = Some(file);
    }

    /// Calls `f` whenever a device comes or goes and when the device list
    /// changed; replaces an earlier watcher. It must not block and must not
    /// call back into the device list.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.lock().watch = Some(Arc::new(f));
    }

    pub(crate) fn changed(&self) {
        let watch = self.lock().watch.clone();
        if let Some(f) = watch {
            f();
        }
    }

    fn change(&self, id: DeviceId, f: impl FnOnce(&mut Contact, u64)) {
        let now = now_ms();
        let turned = {
            let mut inner = self.lock();
            let c = inner.contacts.entry(id).or_default();
            let before = c.reachable(now);
            f(c, now);
            let turned = c.reachable(now) != before;
            let seen = c.last_seen_ms.unwrap_or(0);
            // the exact time counts once the device is away
            if seen > c.written_ms && (seen - c.written_ms >= WRITE_EVERY_MS || c.failed) {
                c.written_ms = seen;
                inner.write();
            }
            turned
        };
        if turned {
            self.changed();
        }
    }

    /// The device answered, or called with its own token.
    pub fn reached(&self, id: DeviceId) {
        self.change(id, |c, now| {
            c.last_seen_ms = Some(now);
            c.failed = false;
        });
    }

    /// An attempt to reach it got no answer.
    pub fn missed(&self, id: DeviceId) {
        self.change(id, |c, _| c.failed = true);
    }

    /// The device is there until the answer is dropped.
    pub fn open(self: &Arc<Self>, id: DeviceId) -> OpenContact {
        self.change(id, |c, now| {
            c.open += 1;
            c.last_seen_ms = Some(now);
            c.failed = false;
        });
        OpenContact {
            contacts: Arc::clone(self),
            device: id,
            lost: false,
        }
    }

    pub(crate) fn forget(&self, id: &DeviceId) {
        let mut inner = self.lock();
        if inner.contacts.remove(id).is_some() {
            inner.write();
        }
    }

    /// Whether the device is there, and when it was seen last.
    pub fn state(&self, id: &DeviceId) -> (Option<bool>, Option<u64>) {
        self.state_at(id, now_ms())
    }

    fn state_at(&self, id: &DeviceId, now: u64) -> (Option<bool>, Option<u64>) {
        let inner = self.lock();
        let Some(c) = inner.contacts.get(id) else {
            return (None, None);
        };
        (
            c.reachable(now),
            if c.open > 0 {
                Some(now)
            } else {
                c.last_seen_ms
            },
        )
    }
}

impl Inner {
    fn write(&self) {
        let Some(file) = &self.file else { return };
        let times: BTreeMap<&DeviceId, u64> = self
            .contacts
            .iter()
            .filter_map(|(id, c)| Some((id, c.last_seen_ms?)))
            .collect();
        let put = || -> std::io::Result<()> {
            let tmp = file.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec(&times)?)?;
            std::fs::rename(tmp, file)
        };
        if let Err(e) = put() {
            log::warn!("contacts: {}: {e}", file.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn counted(c: &Contacts) -> Arc<AtomicU32> {
        let n = Arc::new(AtomicU32::new(0));
        let m = n.clone();
        c.on_change(move || {
            m.fetch_add(1, Ordering::SeqCst);
        });
        n
    }

    #[test]
    fn a_call_counts_for_a_while_and_then_only_its_time_is_known() {
        let c = Contacts::default();
        let id = DeviceId::new();
        assert_eq!(c.state(&id), (None, None));
        c.reached(id);
        let (there, seen) = c.state(&id);
        let seen = seen.unwrap();
        assert_eq!(there, Some(true));
        assert_eq!(
            c.state_at(&id, seen + RECENT_MS - 1),
            (Some(true), Some(seen))
        );
        assert_eq!(c.state_at(&id, seen + RECENT_MS), (None, Some(seen)));
        c.missed(id);
        assert_eq!(c.state(&id), (Some(false), Some(seen)));
    }

    #[test]
    fn an_open_connection_is_there_however_long_it_lasts() {
        let c = Arc::new(Contacts::default());
        let id = DeviceId::new();
        let first = c.open(id);
        let second = c.open(id);
        c.missed(id);
        let later = now_ms() + 10 * RECENT_MS;
        assert_eq!(c.state_at(&id, later), (Some(true), Some(later)));
        drop(first);
        assert_eq!(
            c.state_at(&id, later).0,
            Some(true),
            "the other one is still open"
        );
        second.lost();
        assert_eq!(c.state(&id).0, Some(false));
    }

    #[test]
    fn only_coming_and_going_is_reported() {
        let c = Arc::new(Contacts::default());
        let n = counted(&c);
        let id = DeviceId::new();
        for _ in 0..5 {
            c.reached(id);
        }
        drop(c.open(id));
        assert_eq!(n.load(Ordering::SeqCst), 1);
        c.missed(id);
        c.missed(id);
        assert_eq!(n.load(Ordering::SeqCst), 2);
        c.reached(id);
        assert_eq!(n.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn the_last_time_survives_a_restart_and_goes_with_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("contacts.json");
        let (a, b) = (DeviceId::new(), DeviceId::new());
        let c = Contacts::default();
        c.keep_in(file.clone());
        c.reached(a);
        c.reached(b);
        c.forget(&b);
        let seen = c.state(&a).1;
        let again = Contacts::default();
        again.keep_in(file.clone());
        assert_eq!((again.state(&a).1, again.state(&b)), (seen, (None, None)));
        std::fs::write(&file, "{").unwrap();
        let broken = Contacts::default();
        broken.keep_in(file);
        assert_eq!(broken.state(&a), (None, None));
    }
}
