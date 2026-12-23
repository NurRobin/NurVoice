//! What the node API's connections do, for `StatusInfo::net`: the home
//! network, iroh's relay, the Connect bridge, the last notification and the
//! sync with each peer. Every part is written by the code that saw it
//! happen (a relay watcher, the bridge worker, the notifier, the peer sync
//! loop) and the hub is told only when something changed; nothing here
//! looks on a clock.
//!
//! Also when each paired client was last seen (`SeenBook`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use nurvoice_base::ipc::{BridgeStatus, NetStatus, PeerStatus, PushStatus, RelayStatus};
use nurvoice_proto::swarm::{SyncFailure, SyncState};
use nurvoice_proto::sync::DeviceId;
use rusqlite::{Connection, params};

type Watch = Arc<dyn Fn() + Send + Sync>;

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The node's connection state; one per running node.
#[derive(Default)]
pub struct NetBoard {
    state: Mutex<NetStatus>,
    watch: Mutex<Option<Watch>>,
    /// Starts a peer sync round; set while the peer sync loop runs.
    nudge: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl NetBoard {
    /// A board for the configured peers (their names, in config order).
    pub fn new(peers: Vec<String>) -> Arc<Self> {
        let state = NetStatus { peers: peers.into_iter().map(|name| PeerStatus { name, ..Default::default() }).collect(), ..Default::default() };
        Arc::new(Self { state: Mutex::new(state), ..Default::default() })
    }

    pub fn snapshot(&self) -> NetStatus {
        lock(&self.state).clone()
    }

    /// Calls `f` after each change, from the thread that made it; replaces
    /// an earlier watcher. `f` may read the board.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *lock(&self.watch) = Some(Arc::new(f));
    }

    /// Changes the state; the watcher hears of it only when it differs.
    pub fn update(&self, f: impl FnOnce(&mut NetStatus)) {
        let changed = {
            let mut s = lock(&self.state);
            let before = s.clone();
            f(&mut s);
            *s != before
        };
        if changed {
            let w = lock(&self.watch).clone();
            if let Some(w) = w {
                w();
            }
        }
    }

    pub fn set_lan(&self, bonjour: bool, addrs: Vec<String>) {
        self.update(|n| {
            n.lan.bonjour = bonjour;
            n.lan.addrs = addrs;
        });
    }

    pub fn set_relay(&self, relay: Option<RelayStatus>) {
        self.update(|n| n.relay = relay);
    }

    /// The bridge worker's report (`BridgeWorker::on_state`).
    pub fn bridge(&self, st: &nurvoice_node::bridge::worker::PollState) {
        use nurvoice_node::bridge::worker::PollState;
        let t = now();
        self.update(|n| {
            n.bridge = Some(match st {
                PollState::Ok => BridgeStatus { ok: true, since: t, next_try: None, last_error: None },
                PollState::Failing { error, retry_in } => BridgeStatus {
                    ok: false,
                    // a failure after a failure keeps the time it started failing
                    since: n.bridge.as_ref().filter(|b| !b.ok).map_or(t, |b| b.since),
                    next_try: Some(t + retry_in.as_secs() as i64),
                    last_error: Some(error.clone()),
                },
            })
        });
    }

    /// The notifier's report (`Notifier::on_delivery`).
    pub fn push(&self, d: &nurvoice_node::Delivery) {
        let t = now();
        self.update(|n| {
            n.push = Some(PushStatus {
                at: t,
                sent: d.sent as u32,
                failed: d.failed as u32,
                error: if d.failed > 0 { d.error.clone() } else { None },
            })
        });
    }

    /// The end of a sync round with peer number `i`, the device `device` of
    /// the list.
    pub fn peer_round<T>(&self, i: usize, device: Option<DeviceId>, r: &anyhow::Result<T>) {
        let t = now();
        self.update(|n| {
            let Some(p) = n.peers.get_mut(i) else { return };
            p.last_try = t;
            p.device = device.map(|d| d.to_string()).or(p.device.take());
            match r {
                Ok(_) => {
                    p.last_ok = t;
                    p.last_error = None;
                    p.unreachable = false;
                }
                Err(e) => {
                    p.last_error = Some(format!("{e:#}"));
                    p.unreachable = crate::sync::unreachable(e);
                }
            }
        });
    }

    pub fn set_syncing(&self, on: bool) {
        self.update(|n| n.syncing = on);
    }

    /// The answer to `GET /local/v1/devices` is another one now.
    pub fn devices_changed(&self) {
        self.update(|n| n.devices_revision = n.devices_revision.wrapping_add(1));
    }

    /// The sync with the other devices for an app. A peer that was removed
    /// from the list is no failure any more.
    pub fn sync_state(&self, book: Option<&nurvoice_node::DeviceBook>) -> SyncState {
        let ms = |t: i64| u64::try_from(t).unwrap_or(0).saturating_mul(1000);
        let n = self.snapshot();
        let failures = n.peers.iter().filter_map(|p| {
            let message = p.last_error.clone()?;
            let id = p.device.as_deref().and_then(|d| DeviceId::parse(d).ok());
            if id.is_some_and(|id| book.is_some_and(|b| b.is_removed(&id))) {
                return None;
            }
            let record = id.and_then(|id| book?.live_record(&id));
            Some(SyncFailure {
                device: p.device.clone(),
                name: record.map_or_else(|| p.name.clone(), |r| r.body.name),
                reason: if p.unreachable { SyncFailure::UNREACHABLE } else { SyncFailure::FAILED }.into(),
                message,
                at_ms: ms(p.last_try),
            })
        });
        SyncState {
            running: n.syncing,
            last_ok_ms: n.peers.iter().map(|p| p.last_ok).max().filter(|t| *t > 0).map(ms),
            failures: failures.collect(),
        }
    }

    /// The peer sync loop's wake-up, for [`Self::sync_now`].
    pub fn set_nudge(&self, n: Arc<tokio::sync::Notify>) {
        *lock(&self.nudge) = Some(n);
    }

    /// Starts a sync round with every peer; false without peers.
    pub fn sync_now(&self) -> bool {
        match lock(&self.nudge).as_ref() {
            Some(n) => {
                n.notify_one();
                true
            }
            None => false,
        }
    }
}

/// The relay state from iroh's watcher (`Endpoint::home_relay_status`).
pub fn relay_status(configured: bool, list: &[nurvoice_net::iroh::endpoint::RelayStatus]) -> RelayStatus {
    RelayStatus {
        configured,
        connected: list.iter().find(|s| s.is_connected()).map(|s| s.url().to_string()),
        last_error: list.iter().find_map(|s| s.last_error().map(|e| e.to_string())),
    }
}

/// Keeps the board's relay state current until the endpoint closes. Wakes
/// only when iroh's relay state changes.
pub async fn watch_relay(p2p: nurvoice_net::p2p::P2p, board: Arc<NetBoard>) {
    use nurvoice_net::iroh::Watcher;
    let configured = !p2p.relay_policy().is_disabled();
    let mut w = p2p.endpoint().home_relay_status();
    loop {
        board.set_relay(Some(relay_status(configured, &w.get())));
        if w.updated().await.is_err() {
            return;
        }
    }
}

// ------------------------------------------------------------------ seen

/// How often the time a client was last seen is written at most: the
/// settings show it to the minute, and a phone that syncs must not write
/// the archive database on every request.
const SEEN_WRITE_EVERY: i64 = 5 * 60;

/// When each paired client last made a request with its token: kept in
/// memory and written to `paired_seen` at most every [`SEEN_WRITE_EVERY`].
#[derive(Default)]
pub struct SeenBook {
    /// name -> (last seen, last written)
    mem: Mutex<HashMap<String, (i64, i64)>>,
}

impl SeenBook {
    /// The table beside `paired_clients`; kept outside the archive's
    /// migrations because it is a cache whose loss costs nothing.
    pub fn create_table(db: &Connection) -> rusqlite::Result<()> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS paired_seen (name TEXT PRIMARY KEY, last_seen INTEGER NOT NULL);")
    }

    /// `name` made a request now; `db` is only taken when it is time to write.
    pub fn seen<'a>(&self, name: &str, db: impl FnOnce() -> MutexGuard<'a, Connection>) {
        self.seen_at(name, now(), db);
    }

    pub fn seen_at<'a>(&self, name: &str, t: i64, db: impl FnOnce() -> MutexGuard<'a, Connection>) {
        let write = {
            let mut m = lock(&self.mem);
            let e = m.entry(name.to_string()).or_insert((0, 0));
            e.0 = e.0.max(t);
            let due = t - e.1 >= SEEN_WRITE_EVERY;
            if due {
                e.1 = t;
            }
            due
        };
        if write
            && let Err(e) = db().execute(
                "INSERT INTO paired_seen (name, last_seen) VALUES (?1, ?2)
                 ON CONFLICT(name) DO UPDATE SET last_seen = max(last_seen, excluded.last_seen)",
                params![name, t],
            )
        {
            log::warn!("last seen of {name:?}: {e}");
        }
    }

    /// A pairing ended or was replaced: its time goes too.
    pub fn forget(&self, name: &str, db: &Connection) {
        lock(&self.mem).remove(name);
        if let Err(e) = db.execute("DELETE FROM paired_seen WHERE name = ?1", [name]) {
            log::warn!("last seen of {name:?}: {e}");
        }
    }

    /// The newer of the written and the remembered time.
    pub fn last_seen(&self, name: &str, written: Option<i64>) -> Option<i64> {
        let mem = lock(&self.mem).get(name).map(|e| e.0);
        match (written, mem) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn the_watcher_hears_only_of_changes() {
        let board = NetBoard::new(vec!["https://10.0.0.2:7473".into()]);
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        board.on_change(move || {
            c.fetch_add(1, Ordering::SeqCst);
        });
        board.set_lan(true, vec!["192.0.2.20:7473".into()]);
        board.set_lan(true, vec!["192.0.2.20:7473".into()]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let device = DeviceId::new();
        board.peer_round(0, Some(device), &Err::<(), _>(anyhow::anyhow!("refused")));
        board.peer_round(7, None, &Ok(()));
        let s = board.snapshot();
        assert_eq!(s.peers[0].last_error.as_deref(), Some("refused"));
        assert_eq!(s.peers[0].last_ok, 0);
        assert!(s.peers[0].last_try > 0);
        let failed = &board.sync_state(None).failures[0];
        assert_eq!((failed.reason.as_str(), failed.device.clone()), (SyncFailure::FAILED, Some(device.to_string())));
        let off = anyhow::Error::from(nurvoice_net::NetError::Timeout).context("device list");
        board.peer_round(0, None, &Err::<(), _>(off));
        let failed = &board.sync_state(None).failures[0];
        assert_eq!((failed.reason.as_str(), failed.device.clone()), (SyncFailure::UNREACHABLE, Some(device.to_string())));
        assert_eq!(board.sync_state(None).last_ok_ms, None);
        board.peer_round(0, None, &Ok(()));
        let p = &board.snapshot().peers[0];
        assert!(p.last_ok > 0 && p.last_error.is_none() && !p.unreachable);
        let fine = board.sync_state(None);
        assert!(fine.failures.is_empty() && fine.last_ok_ms.is_some_and(|t| t > 1_000_000_000_000));
        let before = calls.load(Ordering::SeqCst);
        board.devices_changed();
        assert_eq!(calls.load(Ordering::SeqCst), before + 1);
    }

    #[test]
    fn a_failing_bridge_keeps_when_it_started_failing() {
        use nurvoice_node::bridge::worker::PollState;
        let board = NetBoard::new(vec![]);
        board.bridge(&PollState::Ok);
        assert!(board.snapshot().bridge.unwrap().ok);
        let fail = |s| PollState::Failing { error: "502".into(), retry_in: std::time::Duration::from_secs(s) };
        board.bridge(&fail(2));
        let first = board.snapshot().bridge.unwrap();
        board.update(|n| n.bridge.as_mut().unwrap().since -= 100);
        board.bridge(&fail(4));
        let b = board.snapshot().bridge.unwrap();
        assert!(!b.ok && b.since == first.since - 100, "{b:?}");
        assert_eq!(b.last_error.as_deref(), Some("502"));
        assert!(b.next_try.unwrap() >= first.since + 4);
    }

    #[test]
    fn sync_now_needs_the_peer_loop() {
        let board = NetBoard::new(vec![]);
        assert!(!board.sync_now());
        let n = Arc::new(tokio::sync::Notify::new());
        board.set_nudge(n.clone());
        assert!(board.sync_now());
        // the permit is stored: the loop's next wait returns at once
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async { tokio::time::timeout(std::time::Duration::from_secs(1), n.notified()).await.unwrap() });
    }

    #[test]
    fn last_seen_is_written_at_most_every_few_minutes() {
        let db = Mutex::new(Connection::open_in_memory().unwrap());
        SeenBook::create_table(&db.lock().unwrap()).unwrap();
        let book = SeenBook::default();
        let written = || -> Option<i64> {
            db.lock().unwrap().query_row("SELECT last_seen FROM paired_seen WHERE name = 'phone'", [], |r| r.get(0)).ok()
        };
        book.seen_at("phone", 1000, || db.lock().unwrap());
        assert_eq!(written(), Some(1000));
        book.seen_at("phone", 1100, || panic!("not written again so soon"));
        assert_eq!(written(), Some(1000));
        assert_eq!(book.last_seen("phone", written()), Some(1100), "memory is newer");
        book.seen_at("phone", 1000 + SEEN_WRITE_EVERY, || db.lock().unwrap());
        assert_eq!(written(), Some(1000 + SEEN_WRITE_EVERY));
        book.forget("phone", &db.lock().unwrap());
        assert_eq!((written(), book.last_seen("phone", None)), (None, None));
        // after a restart only the written time is left
        assert_eq!(SeenBook::default().last_seen("phone", Some(5)), Some(5));
    }
}
