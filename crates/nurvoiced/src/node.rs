//! The node API inside the daemon (roles collection and compute): the same
//! HTTP API as the headless server, served by nurvoice-node through
//! nurvoice-net on loopback, on the network with the pinned certificate,
//! and over iroh. Off by default (`[node]` in the config).
//!
//! Everything runs on one current-thread Tokio runtime in the thread
//! "node". Nothing in it has a timer of its own while nobody calls: no
//! polling, no keep-alive (iroh and Bonjour have their own, and both are
//! opt-in). Peer sync runs only after a local change, once, after
//! `sync_delay_secs`.
//!
//! Besides the protocol's paths the daemon answers `POST /v1/dictation`:
//! the phone as a wireless microphone. The audio is a dictation like one
//! from the hotkey (archived as a schnipsel), but its text only goes into
//! the clipboard, it is never typed into the focused window; the answer is
//! the text. It takes the token of one of the user's own devices, or no
//! token over a Unix socket; never tokenless loopback TCP, which every
//! process on this machine reaches. `POST /v1/clipboard` takes the same
//! callers and puts a finished text (`{"text": ...}`) on this machine's
//! clipboard, again without typing it anywhere. And `POST /v1/pair/redeem`,
//! where a client trades the one-time code of its pairing ticket for its
//! token.

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use nurvoice_node::redeem::{RedeemGate, REDEEM_BODY_TIMEOUT};
use nurvoice_node::{
    ArchiveHook, ArchiveItem, BoxFuture, CancelToken, ClientInfo, NetHandler, Node, NodeConfig, PairKind, Peer, TokenStore,
    TranscribeJob, Transcriber,
};
use nurvoice_proto::devices::{AcceptRequest, DeviceRole, NewDevice, RedeemProof};
use nurvoice_proto::api::{ApiError, ClipboardRequest, ErrorBody, ErrorCode, Roles, Segment as ApiSegment, TranscriptionJson, TranscriptionVerbose};
use nurvoice_proto::endpoints::{PAIR_ACCEPT, PAIR_REDEEM};
use nurvoice_proto::pairing::{PairingTicket, REDEEM_REPEAT_SECS, RedeemAnswer};
use nurvoice_proto::swarm;
use nurvoice_proto::sync::{BlobHash, DeviceId, Uid};
use rusqlite::{Connection, OptionalExtension, params};

use crate::archive::{Archive, Kind, Version};
use crate::asr::{AsrParams, Transcript};
use crate::config::{NodeSettings, PeerSettings};
use crate::sync::{ArchiveSync, OnRemote, Remote, RemoteChange};
use nurvoice_base::audio::Source;

/// The wireless microphone (nurvoiced only, not part of protocol v1).
pub const DICTATION: &str = "/v1/dictation";

/// Text from the phone for this machine's clipboard (nurvoiced only, not
/// part of protocol v1).
pub use nurvoice_proto::endpoints::CLIPBOARD;

/// Largest body of `POST /v1/clipboard`.
const MAX_CLIPBOARD_BYTES: usize = 256 << 10;

/// How long the phone waits for the clipboard to take its text.
const CLIPBOARD_WAIT: Duration = Duration::from_secs(10);

/// Largest dictation upload.
const MAX_DICTATION_BYTES: usize = 64 << 20;

/// How long the phone waits for the text of its dictation.
const DICTATION_WAIT: Duration = Duration::from_secs(120);

/// How long a peer may hold a sync long poll (it answers sooner when ops
/// for this archive arrive there; nurvoice-node caps it at 25 minutes).
const PEER_WAIT_S: u32 = 20 * 60;

// ------------------------------------------------------------------ tokens

/// How long a pairing ticket works when nobody says otherwise.
pub const PAIRING_VALID_DEFAULT: Duration = Duration::from_secs(10 * 60);
/// The longest a pairing ticket may work.
pub const PAIRING_VALID_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// The paired clients in the archive (`paired_clients`): a token is kept
/// only as its SHA-256, looked up on every request, so removing a pairing
/// takes effect at once. Tickets carry a one-time code instead
/// (`pairing_codes`, also SHA-256 only) that [`Self::redeem`] trades for a
/// token. Codes are found by their hash, so no comparison of the secret
/// itself runs byte by byte; with 244 random bits there is nothing to
/// guess, and a code is gone after its first use or its expiry.
pub struct PairedTokens {
    devices: std::sync::OnceLock<std::sync::Weak<nurvoice_node::DeviceBook>>,
    db: Mutex<Connection>,
    /// Told the name of a pairing that was removed or replaced, see
    /// [`Self::on_client_gone`].
    gone: Mutex<Option<ClientGone>>,
    /// When each client last made a request.
    seen: crate::netstate::SeenBook,
}

/// A `pairing_codes` row: name, own, expiry, bound device, bound key.
type CodeRow = (String, bool, i64, Option<String>, Option<String>);

/// What redeeming with a device's proof needs: the proof, this node's own
/// id (the proof names its issuer) and what the list says of the device.
pub struct Bind<'a> {
    pub proof: &'a nurvoice_proto::devices::RedeemProof,
    pub issuer: DeviceId,
    /// For a code bound to a device: the list still has it.
    pub live: &'a dyn Fn(&DeviceId) -> bool,
    /// For an ordinary own code redeemed by a phone: the device may take a
    /// token bound to its id (not on the list yet, or live with this key;
    /// never removed).
    pub free: &'a dyn Fn(&DeviceId, &[u8; 32]) -> bool,
}

/// A redeemed code: the client's name, the token and the device the token
/// is bound to.
type Redeem = (String, String, Option<DeviceId>);

type ClientGone = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// One pairing as the settings list it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Paired {
    pub name: String,
    pub own: bool,
    pub created_at: i64,
    /// Its last request with its token (Unix seconds), see `SeenBook`.
    pub last_seen: Option<i64>,
    /// The entry of the device list the pairing is bound to.
    pub device: Option<String>,
}

impl PairedTokens {
    pub fn open(archive_root: &Path) -> Result<Self> {
        let db = Connection::open(archive_root.join("nurvoice.db"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        crate::netstate::SeenBook::create_table(&db)?;
        // pairing_retries: codes redeemed here with an attempt id, for a repeat
        // whose first answer got lost. peer_attempts: attempts of this node at
        // others (`pairing_attempt`).
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS pairing_retries (
                code_sha256 TEXT PRIMARY KEY, attempt_sha256 TEXT NOT NULL, name TEXT UNIQUE NOT NULL,
                token_sha256 TEXT NOT NULL, until INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS peer_attempts (
                code_sha256 TEXT PRIMARY KEY, attempt TEXT NOT NULL, started INTEGER NOT NULL);",
        )?;
        Ok(Self { devices: Default::default(), db: Mutex::new(db), gone: Mutex::new(None), seen: Default::default() })
    }

    fn permitted(&self, device: &Option<String>) -> bool {
        let Some(id) = device else { return true };
        let Ok(id) = DeviceId::parse(id) else { return false };
        self.devices.get().is_none_or(|weak| weak.upgrade().is_some_and(|book| !book.is_removed(&id)))
    }

    /// `client` made a request with its token.
    fn note(&self, client: &ClientInfo) {
        self.seen.seen(&client.id, || self.db());
        if let Some(id) = client.device.filter(|_| client.own)
            && let Some(book) = self.devices.get().and_then(std::sync::Weak::upgrade)
        {
            book.contacts().reached(id);
        }
    }

    /// Calls `f` with the name of every pairing that ends from now on:
    /// removed, or replaced by a new one under the same name. The node
    /// forgets the push targets and the jobs it keeps under that name, so
    /// a removed device is not woken any more and the next device of that
    /// name does not see its predecessor's jobs.
    pub fn on_client_gone(&self, f: impl Fn(&str, bool) + Send + Sync + 'static) {
        *self.gone.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(f));
    }

    /// Never called while the database is locked.
    fn client_gone(&self, name: &str, removed: bool) {
        self.seen.forget(name, &self.db());
        let f = self.gone.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(f) = f {
            f(name, removed);
        }
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A new token for client `name` (a second pairing under the same name
    /// replaces the first). Returns the token, which is shown once.
    pub fn add(&self, name: &str, own: bool, device: Option<DeviceId>) -> Result<String> {
        let token = insert_token(&self.db(), name, own, device, kind_of(device))?;
        self.client_gone(name, false);
        Ok(token)
    }

    /// A one-time pairing code for client `name`, good until `expires_at`
    /// (Unix seconds). An earlier code for the same name that was not
    /// redeemed stops working; an existing pairing of the name stays until
    /// the new code is redeemed.
    pub fn offer_until(&self, name: &str, own: bool, expires_at: i64) -> Result<String> {
        if own && let Some(devices) = self.devices.get() {
            anyhow::ensure!(devices.upgrade().is_some_and(|book| !book.removed_self()), "removed device: renew its identity first");
        }
        let code = new_token();
        let mut db = self.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM pairing_retries WHERE name = ?1 OR until <= unixepoch()", [name])?;
        tx.execute("DELETE FROM pairing_codes WHERE name = ?1 OR expires_at <= unixepoch()", [name])?;
        tx.execute(
            "INSERT INTO pairing_codes (code_sha256, name, own, expires_at, created_at) VALUES (?1, ?2, ?3, ?4, unixepoch())",
            params![BlobHash::of(code.as_bytes()).to_string(), name, own, expires_at],
        )?;
        tx.commit()?;
        Ok(code)
    }

    /// A code for the one device `target` (key `key`): redeemable only with
    /// a proof signed by that key ([`Self::redeem_bound_at`]).
    pub fn offer_bound_until(&self, name: &str, target: DeviceId, key: [u8; 32], expires_at: i64) -> Result<String> {
        let code = new_token();
        let mut db = self.db();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM pairing_retries WHERE name = ?1 OR until <= unixepoch()", [name])?;
        tx.execute("DELETE FROM pairing_codes WHERE name = ?1 OR expires_at <= unixepoch()", [name])?;
        tx.execute(
            "INSERT INTO pairing_codes (code_sha256, name, own, expires_at, created_at, target_device, target_key)
             VALUES (?1, ?2, 1, ?3, unixepoch(), ?4, ?5)",
            params![BlobHash::of(code.as_bytes()).to_string(), name, expires_at, target.to_string(), nurvoice_proto::pairing::fingerprint_hex(&key)],
        )?;
        tx.commit()?;
        Ok(code)
    }

    /// [`Self::offer_until`] for `valid_for` from now; also returns the expiry.
    pub fn offer(&self, name: &str, own: bool, valid_for: Duration) -> Result<(String, i64)> {
        let expires_at = unix_now() + i64::try_from(valid_for.as_secs()).unwrap_or(i64::MAX / 2);
        Ok((self.offer_until(name, own, expires_at)?, expires_at))
    }

    /// Trades a pairing code for a token at time `now` (Unix seconds): the
    /// client's name and its new token, replacing an earlier pairing of
    /// that name. None for a code that is unknown, used or expired, without
    /// saying which. A code works once; expired ones go on the way.
    pub fn redeem_at(&self, code: &str, now: i64) -> Result<Option<(String, String)>> {
        self.redeem_attempt_at(code, None, now)
    }

    /// [`Self::redeem_at`] with the client's `attempt` id. The same code
    /// with the same attempt gets a fresh token for that pairing, replacing
    /// the one whose answer got lost, for [`REDEEM_REPEAT_SECS`] and as long
    /// as the ticket was to work; anyone else still gets None. Repeating
    /// needs the code and the attempt, which only the client that redeemed
    /// knows, and at most one token of the pairing works at any time. A
    /// pairing removed or replaced meanwhile is not repeated.
    pub fn redeem_attempt_at(&self, code: &str, attempt: Option<&str>, now: i64) -> Result<Option<(String, String)>> {
        Ok(self.redeem_proved_at(code, attempt, None, now)?.map(|(name, token, _)| (name, token)))
    }

    /// [`Self::redeem_attempt_at`] with the proof of a device in `bind`: a
    /// code bound to a device needs it; an ordinary own code binds the
    /// token to the proving device when the list lets it (then the third
    /// value is that device). A wrong proof leaves the code as it is; a
    /// code whose device was removed meanwhile is gone. While this node is
    /// removed itself, no own code is redeemed.
    ///
    /// The spent code, the device's entry, the token and what a repeat needs
    /// are one transaction. Lock order: device list, then database.
    pub fn redeem_proved_at(
        &self,
        code: &str,
        attempt: Option<&str>,
        bind: Option<&Bind<'_>>,
        now: i64,
    ) -> Result<Option<Redeem>> {
        let out = match self.devices.get() {
            Some(book) => {
                let book = book.upgrade().context("device list unavailable")?;
                book.enroll(|change| self.redeem_code_at(code, attempt, bind, now, Some(change)))?
            }
            None => self.redeem_code_at(code, attempt, bind, now, None)?,
        };
        if let Some((name, ..)) = &out {
            // an earlier pairing of the name ended with this one
            self.client_gone(name, false);
        }
        Ok(out)
    }

    fn redeem_code_at(
        &self,
        code: &str,
        attempt: Option<&str>,
        bind: Option<&Bind<'_>>,
        now: i64,
        mut change: Option<&mut nurvoice_node::devices::Enrollment<'_>>,
    ) -> Result<Option<Redeem>> {
        let hash = BlobHash::of(code.trim().as_bytes()).to_string();
        let attempt = attempt.map(str::trim).filter(|a| a.len() >= 32).map(|a| BlobHash::of(a.as_bytes()).to_string());
        let removed_self = change.as_ref().is_some_and(|c| !c.active());
        let mut db = self.db();
        // a code nobody offered costs one read: no write lock on the
        // archive database, nothing an unpaired caller could keep busy
        let known: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pairing_codes WHERE code_sha256 = ?1
                UNION ALL SELECT 1 FROM pairing_retries WHERE code_sha256 = ?1 AND attempt_sha256 = ?2 AND until > ?3)",
            params![hash, attempt, now],
            |r| r.get(0),
        )?;
        if !known {
            return Ok(None);
        }
        // read again inside the transaction: of two callers with the
        // same code only one finds it
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let earlier: Option<(String, bool, Option<String>, String)> = tx
            .query_row(
                "SELECT c.name, c.own, c.device, c.kind FROM pairing_retries r
                 JOIN paired_clients c ON c.name = r.name AND c.token_sha256 = r.token_sha256
                 WHERE r.code_sha256 = ?1 AND r.attempt_sha256 = ?2 AND r.until > ?3",
                params![hash, attempt, now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((name, own, device, kind)) = earlier {
            let device = device.map(|id| DeviceId::parse(&id)).transpose()?;
            let proved = |id: DeviceId| {
                bind.is_some_and(|b| {
                    b.proof.device == id
                        && b.proof.verify(b.issuer, code)
                        && change.as_ref().is_none_or(|c| c.matches(id, b.proof.key))
                })
            };
            if (own && removed_self) || device.is_some_and(|id| !proved(id)) {
                return Ok(None);
            }
            let token = insert_token(&tx, &name, own, device, PairKind::parse(&kind))?;
            tx.execute(
                "UPDATE pairing_retries SET token_sha256 = ?2 WHERE code_sha256 = ?1",
                params![hash, BlobHash::of(token.as_bytes()).to_string()],
            )?;
            tx.commit()?;
            log::info!("pairing of {name:?} redeemed again by the same client (its first answer got lost)");
            return Ok(Some((name, token, device)));
        }
        let row: Option<CodeRow> = tx
            .query_row("SELECT name, own, expires_at, target_device, target_key FROM pairing_codes WHERE code_sha256 = ?1", [&hash], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        if removed_self && row.as_ref().is_some_and(|row| row.1) {
            return Ok(None);
        }
        let mut device = None;
        // the token of a phone that proved its key: an app token with a device
        let mut phone = false;
        if let (Some((_, true, _, None, None)), Some(b)) = (&row, bind) {
            // only a client that sends no proof at all gets an unbound token
            if !b.proof.verify(b.issuer, code.trim()) || !(b.free)(&b.proof.device, &b.proof.key) {
                return Ok(None);
            }
            device = Some(b.proof.device);
            phone = true;
        }
        if let Some((.., Some(target), Some(key))) = &row {
            // bound to one device: only that device's proof opens it, and
            // only while the list still has the device (a tombstone beats
            // an introduction). A wrong proof leaves the code as it is.
            let proved = bind.filter(|b| {
                b.proof.device.to_string() == *target
                    && nurvoice_proto::pairing::fingerprint_hex(&b.proof.key) == *key
                    && b.proof.verify(b.issuer, code.trim())
            });
            let Some(b) = proved else { return Ok(None) };
            if (b.live)(&b.proof.device) {
                device = Some(b.proof.device);
            }
            if device.is_none() {
                tx.execute("DELETE FROM pairing_codes WHERE code_sha256 = ?1", [&hash])?;
                tx.commit()?;
                return Ok(None);
            }
        }
        tx.execute("DELETE FROM pairing_codes WHERE code_sha256 = ?1 OR expires_at <= ?2", params![hash, now])?;
        let out = match row {
            Some((name, own, expires_at, ..)) if expires_at > now => {
                if let (Some(change), Some(id), Some(bind)) = (change.as_mut(), device, bind) {
                    // a phone listed by the node that paired it: the entry is
                    // the node's own write until the phone signs it
                    let d = NewDevice { id, key: bind.proof.key, name: name.clone(), role: DeviceRole::Full, ticket: String::new() };
                    change.adopt(d, nurvoice_sync::now_ms()).map_err(|e| anyhow!("could not record pairing: {}", e.message))?;
                    SqlRows::write(&tx, &change.records())?;
                }
                let kind = if phone { PairKind::App } else { kind_of(device) };
                let token = insert_token(&tx, &name, own, device, kind)?;
                if let Some(attempt) = &attempt {
                    let until = expires_at.max(now.saturating_add(REDEEM_REPEAT_SECS as i64));
                    tx.execute(
                        "INSERT OR REPLACE INTO pairing_retries (code_sha256, attempt_sha256, name, token_sha256, until)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![hash, attempt, name, BlobHash::of(token.as_bytes()).to_string(), until],
                    )?;
                }
                Some((name, token, device))
            }
            _ => None,
        };
        tx.commit()?;
        Ok(out)
    }

    /// [`Self::redeem_at`] now.
    pub fn redeem(&self, code: &str) -> Result<Option<(String, String)>> {
        self.redeem_at(code, unix_now())
    }

    /// Removes the pairing of `name` and a ticket for it not redeemed yet.
    pub fn remove(&self, name: &str) -> Result<bool> {
        let gone = {
            let db = self.db();
            let codes = db.execute("DELETE FROM pairing_codes WHERE name = ?1", [name])?;
            db.execute("DELETE FROM paired_clients WHERE name = ?1", [name])? + codes > 0
        };
        self.client_gone(name, true);
        Ok(gone)
    }

    pub fn list(&self) -> Result<Vec<Paired>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT c.name, c.own, c.created_at, s.last_seen, c.device FROM paired_clients c
             LEFT JOIN paired_seen s ON s.name = c.name ORDER BY c.created_at, c.name",
        )?;
        let rows = st.query_map([], |r| {
            let name: String = r.get(0)?;
            let last_seen = self.seen.last_seen(&name, r.get(3)?);
            Ok(Paired { name, own: r.get(1)?, created_at: r.get(2)?, last_seen, device: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

impl nurvoice_node::Introductions for PairedTokens {
    fn offer_bound(&self, name: &str, target: DeviceId, key: [u8; 32], valid_for: Duration) -> Result<String, String> {
        let expires_at = unix_now() + i64::try_from(valid_for.as_secs()).unwrap_or(i64::MAX / 2);
        self.offer_bound_until(name, target, key, expires_at).map_err(|e| format!("{e:#}"))
    }

    fn revoke(&self, device: DeviceId) -> Result<usize, String> {
        let names: Vec<String> = {
            let db = self.db();
            let r: rusqlite::Result<Vec<String>> = (|| {
                db.execute("DELETE FROM pairing_codes WHERE target_device = ?1", [device.to_string()])?;
                // the device stops being a sync peer here; a running round is
                // stopped by the peer sync, which asks the list again
                db.execute("DELETE FROM linked_peers WHERE key = ?1", [device.to_string()])?;
                // by the device id only: a name is whatever the pairing chose
                let mut st = db.prepare("SELECT name FROM paired_clients WHERE device = ?1")?;
                let names = st.query_map(params![device.to_string()], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(names)
            })();
            r.map_err(|e| e.to_string())?
        };
        for n in &names {
            self.remove(n).map_err(|e| format!("{e:#}"))?;
        }
        Ok(names.len())
    }

    fn bound_devices(&self) -> Result<Vec<DeviceId>, String> {
        let db = self.db();
        let mut st = db.prepare("SELECT DISTINCT device FROM paired_clients WHERE device IS NOT NULL").map_err(|e| e.to_string())?;
        let ids = st.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        Ok(ids.filter_map(|d| d.ok().and_then(|d| DeviceId::parse(&d).ok())).collect())
    }

    fn bind_device(&self, client: &str, device: DeviceId) -> Result<(), String> {
        self.db()
            .execute(
                "UPDATE paired_clients SET device = ?2, kind = 'desktop' WHERE name = ?1 AND device IS NULL",
                params![client, device.to_string()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl TokenStore for PairedTokens {
    fn authenticate(&self, token: &str) -> Option<ClientInfo> {
        self.lookup(token).unwrap_or_else(|e| {
            log::warn!("token lookup: {e}");
            None
        })
    }

    fn lookup(&self, token: &str) -> Result<Option<ClientInfo>, String> {
        let hash = BlobHash::of(token.as_bytes()).to_string();
        let row: Option<(String, bool, Option<String>, String)> = self
            .db()
            .query_row("SELECT name, own, device, kind FROM paired_clients WHERE token_sha256 = ?1", [hash], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .map_err(|e| e.to_string())?;
        let row = row.filter(|(_, _, device, _)| self.permitted(device));
        Ok(row.map(|(name, own, device, kind)| ClientInfo {
            device: device.and_then(|d| DeviceId::parse(&d).ok()),
            kind: PairKind::parse(&kind),
            ..if own { ClientInfo::own(name) } else { ClientInfo::foreign(name) }
        }).inspect(|client| self.note(client)))
    }

    fn find_by_token_hash(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        let rows: Vec<(String, String, bool, Option<String>, String)> = {
            let db = self.db();
            let mut st = match db.prepare("SELECT token_sha256, name, own, device, kind FROM paired_clients") {
                Ok(st) => st,
                Err(e) => {
                    log::warn!("token lookup: {e}");
                    return None;
                }
            };
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                .and_then(|rows| rows.collect())
                .unwrap_or_else(|e| {
                    log::warn!("token lookup: {e}");
                    Vec::new()
                })
        };
        let found = rows.into_iter().find(|(hash, ..)| BlobHash::parse(hash).is_ok_and(|h| proves(&h.0)));
        let found = found.filter(|(_, _, _, device, _)| self.permitted(device));
        found
            .map(|(_, name, own, device, kind)| ClientInfo {
                device: device.and_then(|d| DeviceId::parse(&d).ok()),
                kind: PairKind::parse(&kind),
                ..if own { ClientInfo::own(name) } else { ClientInfo::foreign(name) }
            })
            .inspect(|client| self.note(client))
    }
}

/// A pairing bound to a device is a desktop; one without is an app (a phone
/// paired by QR code).
fn kind_of(device: Option<DeviceId>) -> PairKind {
    if device.is_some() { PairKind::Desktop } else { PairKind::App }
}

fn insert_token(db: &Connection, name: &str, own: bool, device: Option<DeviceId>, kind: PairKind) -> Result<String> {
    let token = new_token();
    db.execute("DELETE FROM paired_clients WHERE name = ?1", [name])?;
    db.execute(
        "INSERT INTO paired_clients (token_sha256, name, own, device, kind, created_at) VALUES (?1, ?2, ?3, ?4, ?5, unixepoch())",
        params![BlobHash::of(token.as_bytes()).to_string(), name, own, device.map(|d| d.to_string()), kind.as_str()],
    )?;
    Ok(token)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// 32 random bytes in base32, from two v4 UUIDs' worth of system randomness.
fn new_token() -> String {
    let mut b = Vec::with_capacity(32);
    b.extend_from_slice(DeviceId::new().as_bytes());
    b.extend_from_slice(DeviceId::new().as_bytes());
    nurvoice_proto::base32::encode(&b).to_ascii_lowercase()
}

// ------------------------------------------------------------- device list

/// The device list in the archive database.
pub struct SqlRows {
    db: Mutex<Connection>,
}

impl SqlRows {
    fn write(tx: &Connection, records: &[nurvoice_proto::devices::DeviceRecord]) -> Result<()> {
        for r in records {
            tx.execute(
                "INSERT INTO device_list (id, json) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET json = ?2",
                params![r.id.to_string(), serde_json::to_string(r)?],
            )?;
            // an older version rewrites the list without the rules
            if r.rules.is_some() {
                tx.execute(
                    "INSERT OR REPLACE INTO meta (key, value)
                     SELECT ?1, ?2 FROM sync_meta WHERE key = 'device' AND value = ?3",
                    params![crate::sync::OWN_RULES, serde_json::to_string(r)?, r.id.to_string()],
                )?;
            }
        }
        Ok(())
    }

    pub fn open(archive_root: &Path) -> Result<Self> {
        let db = Connection::open(archive_root.join("nurvoice.db"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        Ok(Self { db: Mutex::new(db) })
    }
}

impl nurvoice_node::DeviceRows for SqlRows {
    fn load(&self) -> Result<Vec<nurvoice_proto::devices::DeviceRecord>, String> {
        let db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let mut st = db.prepare("SELECT json FROM device_list").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        let mut out: Vec<nurvoice_proto::devices::DeviceRecord> = Vec::new();
        for j in rows {
            // an entry that cannot be read may be a removal
            let json = j.map_err(|e| e.to_string())?;
            out.push(serde_json::from_str(&json).map_err(|e| e.to_string())?);
        }
        let own: Option<String> = db
            .query_row("SELECT value FROM meta WHERE key = ?1", [crate::sync::OWN_RULES], |r| r.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(own) = own {
            let own: nurvoice_proto::devices::DeviceRecord = serde_json::from_str(&own).map_err(|e| e.to_string())?;
            for r in out.iter_mut().filter(|r| r.id == own.id && r.key == own.key && r.rules.is_none()) {
                r.rules = own.rules.clone();
            }
        }
        Ok(out)
    }

    fn save(&self, records: &[nurvoice_proto::devices::DeviceRecord]) -> Result<(), String> {
        let mut db = self.db.lock().unwrap_or_else(|p| p.into_inner());
        let tx = db.transaction().map_err(|e| e.to_string())?;
        Self::write(&tx, records).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }
}

/// Peers this node was introduced to at runtime (`/v1/pair/accept`), kept
/// beside the `[[node.peers]]` of the configuration; they sync from the next
/// start on.
fn linked_peers(root: &Path) -> Result<Vec<PeerSettings>> {
    let db = Connection::open(root.join("nurvoice.db"))?;
    let mut st = db.prepare("SELECT key, json FROM linked_peers ORDER BY key")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    Ok(rows
        .filter_map(|r| {
            let (key, json) = r.ok()?;
            let mut p: PeerSettings = serde_json::from_str(&json).ok()?;
            // the row's key is the device; older rows have it only there
            p.device = DeviceId::parse(&key).ok();
            Some(p)
        })
        .collect())
}

fn store_linked_peer(root: &Path, device: DeviceId, peer: &PeerSettings) -> Result<()> {
    insert_linked_peer(&open_db(root)?, device, peer)
}

fn insert_linked_peer(db: &Connection, device: DeviceId, peer: &PeerSettings) -> Result<()> {
    db.execute(
        "INSERT INTO linked_peers (key, json) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET json = ?2",
        params![device.to_string(), serde_json::to_string(peer)?],
    )?;
    Ok(())
}

fn open_db(root: &Path) -> Result<Connection> {
    let db = Connection::open(root.join("nurvoice.db"))?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

/// The secret attempt id this node redeems `code` with, the same until
/// [`finish_attempt`] ([`nurvoice_proto::pairing::RedeemRequest::attempt`]).
fn pairing_attempt(root: &Path, code: &str) -> Result<String> {
    let hash = BlobHash::of(code.trim().as_bytes()).to_string();
    let oldest = unix_now() - PAIRING_VALID_MAX.as_secs() as i64 - REDEEM_REPEAT_SECS as i64;
    let mut db = open_db(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM peer_attempts WHERE started < ?1", [oldest])?;
    tx.execute(
        "INSERT INTO peer_attempts (code_sha256, attempt, started) VALUES (?1, ?2, ?3) ON CONFLICT(code_sha256) DO NOTHING",
        params![hash, new_token(), unix_now()],
    )?;
    let attempt = tx.query_row("SELECT attempt FROM peer_attempts WHERE code_sha256 = ?1", [&hash], |r| r.get(0))?;
    tx.commit()?;
    Ok(attempt)
}

/// Ends the attempt for `code`; with `linked`, stores the issuer as a peer
/// and the device list that has it in the same transaction.
fn finish_attempt(root: &Path, code: &str, linked: Option<(DeviceId, &PeerSettings, &[nurvoice_proto::devices::DeviceRecord])>) -> Result<()> {
    let mut db = open_db(root)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some((device, peer, records)) = linked {
        SqlRows::write(&tx, records)?;
        insert_linked_peer(&tx, device, peer)?;
    }
    tx.execute("DELETE FROM peer_attempts WHERE code_sha256 = ?1", [BlobHash::of(code.trim().as_bytes()).to_string()])?;
    tx.commit()?;
    Ok(())
}

/// What `/v1/pair/accept` needs: the list, the device key and the way out.
struct LinkCtx {
    book: Arc<nurvoice_node::DeviceBook>,
    key: Arc<nurvoice_proto::grant::SigningKey>,
    root: PathBuf,
    p2p: std::sync::OnceLock<nurvoice_net::p2p::P2p>,
}

impl LinkCtx {
    /// Redeems the issuer's introduction code with this device's key and
    /// keeps the issuer as a peer. Only the code comes from the request: the
    /// way to the issuer is its own entry on the list, and the node that
    /// answers there must be the one holding the key of that entry.
    async fn accept(&self, caller: Option<&ClientInfo>, ticket: &str) -> Result<(), ApiError> {
        let t: PairingTicket = ticket.trim().parse().map_err(|e| api_error(ErrorCode::BadRequest, format!("ticket: {e}")))?;
        let Some(code) = t.pairing_code.clone() else {
            return Err(api_error(ErrorCode::BadRequest, "the ticket carries no code"));
        };
        if let Some(c) = caller {
            self.book.check_member(c)?;
        }
        if self.book.removed_self() {
            return Err(api_error(ErrorCode::Forbidden, "this device is removed"));
        }
        // only a device of the list, not removed: a new device comes by scan
        let rec = self
            .book
            .live_record(&t.device)
            .filter(|r| r.body.role == DeviceRole::Full)
            .ok_or_else(|| api_error(ErrorCode::Forbidden, "that device is not on the list"))?;
        let target = issuer_ticket(&rec, &code)?;
        let proof = RedeemProof::sign(&self.key, self.book.device(), rec.id, &code);
        let mut peer = tokio::time::timeout(PEER_PAIRING_WAIT, peer_from_ticket(target, self.p2p.get().cloned(), Some(proof), None))
            .await
            .map(|r| r.map(|(peer, _)| peer))
            .map_err(|_| api_error(ErrorCode::Busy, "no answer from the other device in time"))?
            .map_err(|e| api_error(ErrorCode::Busy, format!("{e:#}")))?;
        if !route_is_key(&peer, &rec.key) {
            return Err(api_error(ErrorCode::Forbidden, "the answering node does not hold the key of that device"));
        }
        peer.device = Some(rec.id);
        store_linked_peer(&self.root, rec.id, &peer).map_err(|e| api_error(ErrorCode::Internal, format!("{e:#}")))?;
        log::info!("introduced to device {}; it syncs with this one from the next start", rec.id);
        Ok(())
    }
}

/// The ticket to redeem an introduction with, made from the issuer's entry on
/// the list. Only an iroh route at the entry's own key shows that whoever
/// answers holds that device's key; a URL or a certificate pin in a list
/// entry says nothing about it, so none is used.
fn issuer_ticket(rec: &nurvoice_proto::devices::DeviceRecord, code: &str) -> Result<PairingTicket, ApiError> {
    let listed: PairingTicket =
        rec.body.ticket.parse().map_err(|_| api_error(ErrorCode::BadRequest, "the list holds no usable ticket of that device"))?;
    let iroh = listed
        .iroh
        .clone()
        .filter(|i| i.endpoint_id == rec.key && listed.device == rec.id)
        .ok_or_else(|| api_error(ErrorCode::Forbidden, "the list holds no iroh route to the key of that device"))?;
    Ok(PairingTicket {
        addrs: Vec::new(),
        tls_sha256: None,
        token: String::new(),
        pairing_code: Some(code.to_string()),
        iroh: Some(iroh),
        bridge_key: None,
        connect_url: None,
        ..listed
    })
}

/// Whether `peer` is reached over iroh at the endpoint `key`.
fn route_is_key(peer: &PeerSettings, key: &[u8; 32]) -> bool {
    let Some(id) = peer.iroh.as_deref() else { return false };
    nurvoice_net::iroh::EndpointId::from_bytes(key).is_ok_and(|k| k.to_string() == id.trim())
}

// ------------------------------------------------------------------ engine

/// Only a dictation interruption is retryable, never a client cancellation
/// or a child error (even if its message happens to say "aborted").
#[derive(Debug, PartialEq, Eq)]
pub enum NodeFailure {
    Dictation,
    Cancelled,
    Failed(String),
}

/// What the node asks of the daemon's control loop (service.rs).
#[derive(Debug)]
pub struct NodeWork {
    pub id: u64,
    /// Shared with the job: a retry after a dictation sends it again as is.
    pub samples: Arc<[f32]>,
    pub params: AsrParams,
    pub class: nurvoice_proto::api::JobClass,
    pub progress: nurvoice_node::Progress,
    /// Model override for this job only; otherwise the daemon's default.
    pub child: Option<crate::asr_process::ChildSpec>,
    /// A gespräch from a phone: one track with every voice on it, told
    /// apart when the speaker model is here (segments carry `speaker`).
    pub by_voice: bool,
    /// The audio came from one of the user's own devices for its own
    /// recording: what the archive may hold already (`PhoneAudio`).
    pub phone: Option<PhoneAudio>,
    pub reply: tokio::sync::oneshot::Sender<Result<Transcript, NodeFailure>>,
}

impl NodeWork {
    /// Cancellation and completion share one id space across the node and local IPC.
    pub(crate) fn next_id() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}

/// The audio of a job from one of the user's own devices that the archive
/// does not file (no `archive`, no `recording`): the phone keeps the
/// result as its own transcript of a recording it also syncs here. The
/// same bytes are that recording's track, so the archive does not
/// transcribe it a second time, and with one track it takes the result
/// under the uid the phone gives it (`job_uid(job, "transcript")`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhoneAudio {
    pub recording: Option<Uid>,
    pub hash: BlobHash,
    pub job: Uid,
}

/// The daemon's hands for the node: its transcription queue, its
/// dictation path, and where changes from other devices go.
pub trait Daemon: Send + Sync + 'static {
    /// Queue `work` for the worker under the GPU rules.
    fn transcribe(&self, work: NodeWork);
    /// The job `id` was cancelled while queued or running.
    fn cancel(&self, id: u64);
    /// A dictation from the phone; the text arrives on `reply`.
    fn dictation(&self, samples: Vec<f32>, device: Option<String>, reply: mpsc::Sender<Result<String, String>>);
    /// Text from the phone for the clipboard; the outcome arrives on `reply`.
    fn clipboard(&self, text: String, device: Option<String>, reply: mpsc::Sender<Result<(), String>>) {
        let _ = (text, device);
        let _ = reply.send(Err("no clipboard on this node".into()));
    }
    /// Ops from other devices changed these recordings.
    fn synced(&self, changes: Vec<RemoteChange>);
    /// What the worker holds now, for `/health`.
    fn engine_state(&self) -> EngineState {
        EngineState::default()
    }
}

/// The worker as `/health` reports it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineState {
    /// The model the transcription child holds; `None` while none runs.
    pub loaded: Option<String>,
    /// The GPU's memory at the last sample.
    pub vram: Option<nurvoice_proto::api::Vram>,
}

/// The speech engine of the node: the daemon's worker, with the dictation
/// first and the GPU rules (`Service::schedule_queue`).
pub struct DaemonEngine {
    daemon: Arc<dyn Daemon>,
    params: AsrParams,
    model: String,
    /// `Config::speaker_model`, looked at per `/health`: a download in the
    /// app shows up without a restart.
    speaker_model: std::path::PathBuf,
}

impl DaemonEngine {
    pub fn new(daemon: Arc<dyn Daemon>, params: AsrParams, model: String, speaker_model: std::path::PathBuf) -> Self {
        Self { daemon, params, model, speaker_model }
    }
}

fn api_error(code: ErrorCode, msg: impl Into<String>) -> ApiError {
    ApiError::new(code, msg.into())
}

fn audio_error(e: anyhow::Error) -> ApiError {
    if e.is::<crate::audio_in::Unsupported>() {
        api_error(ErrorCode::UnsupportedMedia, e.to_string())
    } else {
        api_error(ErrorCode::BadRequest, format!("audio: {e:#}"))
    }
}

/// The decoded audio of a job, or the reason it cannot be read. Decoded off
/// the event loop: the node has one thread, and a long file from any paired
/// client would keep every other request waiting meanwhile.
async fn samples_of(job: &TranscribeJob) -> Result<Vec<f32>, ApiError> {
    let (bytes, content_type) = (job.audio.bytes.clone(), job.audio.content_type.clone());
    tokio::task::spawn_blocking(move || crate::audio_in::decode(&bytes, content_type.as_deref()))
        .await
        .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?
        .map_err(audio_error)
}

/// A worker transcript as the API's verbose answer.
pub fn verbose(t: &Transcript, language: &str, duration: f64, model: &str) -> TranscriptionVerbose {
    TranscriptionVerbose {
        task: "transcribe".into(),
        language: language.into(),
        duration,
        text: t.text.trim().to_string(),
        segments: t
            .segments
            .iter()
            .enumerate()
            .map(|(i, s)| ApiSegment {
                id: i as u32,
                seek: 0,
                start: s.start_ms as f64 / 1000.0,
                end: s.end_ms as f64 / 1000.0,
                text: s.text.clone(),
                tokens: Vec::new(),
                temperature: 0.0,
                avg_logprob: 0.0,
                compression_ratio: 0.0,
                no_speech_prob: 0.0,
                speaker: s.speaker,
            })
            .collect(),
        words: None,
        model: Some(model.into()),
        job_id: None,
        recording: None,
    }
}

impl Transcriber for DaemonEngine {
    fn transcribe<'a>(&'a self, job: &'a TranscribeJob, cancel: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let samples: Arc<[f32]> = samples_of(job).await?.into();
            if job.request.archive && job.request.recording.is_none() {
                // the archive files these as the new recording's track
                job.audio.keep_decoded(samples.clone());
            }
            let duration = samples.len() as f64 / nurvoice_base::audio::RATE as f64;
            let mut params = self.params.clone();
            if job.foreign_client().is_some() {
                // the user's own names are neither a guest's business nor their words
                params.initial_prompt = None;
            }
            if let Some(l) = job.request.language.as_deref().filter(|l| !l.trim().is_empty()) {
                params.language = Some(l.trim().to_string());
            }
            if let Some(p) = job.request.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
                params.initial_prompt = Some(p.to_string());
            }
            let by_voice = job.request.kind == Some(nurvoice_proto::sync::RecordingKind::Meeting);
            let phone = match job.foreign_client().is_none() && !job.request.archive && job.request.recording.is_none() {
                true => {
                    let bytes = job.audio.bytes.clone();
                    let hash = tokio::task::spawn_blocking(move || BlobHash::of(&bytes))
                        .await
                        .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?;
                    Some(PhoneAudio { recording: job.request.phone_recording, hash, job: Uid::from_bytes(*job.id.as_bytes()) })
                }
                false => None,
            };
            // a dictation takes the worker in between; the job then starts over
            loop {
                let id = NodeWork::next_id();
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.daemon.transcribe(NodeWork { id, samples: samples.clone(), params: params.clone(), class: job.class, child: None, progress: job.progress.clone(), by_voice, phone, reply: tx });
                let result = tokio::select! {
                    r = rx => r,
                    _ = cancel.cancelled() => {
                        self.daemon.cancel(id);
                        return Err(api_error(ErrorCode::Cancelled, "cancelled"));
                    }
                };
                match result {
                    Ok(Ok(t)) => {
                        let lang = params.language.clone().unwrap_or_else(|| nurvoice_base::lang::AUTO.into());
                        return Ok(verbose(&t, &lang, duration, &self.model));
                    }
                    Ok(Err(NodeFailure::Dictation)) if !cancel.is_cancelled() => {
                        job.progress.mark(nurvoice_proto::timeline::Reason::Retry);
                        job.progress.mark(nurvoice_proto::timeline::Reason::Queued);
                        continue;
                    }
                    Ok(Err(NodeFailure::Dictation | NodeFailure::Cancelled)) => return Err(api_error(ErrorCode::Cancelled, "cancelled")),
                    Ok(Err(NodeFailure::Failed(e))) => return Err(api_error(ErrorCode::Internal, e)),
                    Err(_) => return Err(api_error(ErrorCode::Busy, "the daemon is shutting down")),
                }
            }
        })
    }

    fn status(&self) -> nurvoice_node::BackendStatus {
        let st = self.daemon.engine_state();
        nurvoice_node::BackendStatus {
            model: Some(nurvoice_proto::api::ModelStatus {
                name: st.loaded.clone().unwrap_or_else(|| self.model.clone()),
                loaded: st.loaded.is_some(),
                backend: None,
                speakers: crate::config::speaker_model_ready(&self.speaker_model),
            }),
            vram: st.vram,
        }
    }
}

// ----------------------------------------------------------------- archive

/// `archive=true` and `recording=<uid>` of a transcription request.
#[derive(Clone)]
pub struct ArchiveStore {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    archive: Mutex<Archive>,
    daemon: Option<Arc<dyn Daemon>>,
}

/// What of a finished job goes into the archive.
struct Filing {
    timeline: nurvoice_proto::timeline::Timeline,
    /// The job's id: the uids of what it files derive from it.
    job: Uid,
    /// Put before the labels of those uids: empty for the user's own jobs,
    /// "<client>/" for a foreign client's, whose job ids are its own choice.
    scope: String,
    recording: Option<Uid>,
    kind: Option<nurvoice_proto::sync::RecordingKind>,
    audio: Bytes,
    content_type: Option<String>,
    /// What the engine decoded already, if it did.
    decoded: Option<Arc<[f32]>>,
    source: Option<String>,
    result: TranscriptionVerbose,
}

impl ArchiveStore {
    pub fn new(archive: Archive, daemon: Option<Arc<dyn Daemon>>) -> Self {
        Self { inner: Arc::new(StoreInner { archive: Mutex::new(archive), daemon }) }
    }
}

impl StoreInner {
    fn file(&self, f: Filing) -> Result<Option<Uid>> {
        let a = self.archive.lock().unwrap_or_else(|p| p.into_inner());
        let result = &f.result;
        let segments: Vec<nurvoice_base::asr_proto::Segment> = result
            .segments
            .iter()
            .map(|s| nurvoice_base::asr_proto::Segment {
                start_ms: (s.start * 1000.0) as i64,
                end_ms: (s.end * 1000.0) as i64,
                text: s.text.clone(),
                speaker: s.speaker,
            })
            .collect();
        let version = Version {
            raw_text: &result.text,
            text: &result.text,
            segments: serde_json::to_string(&segments)?,
            elapsed_ms: 0,
            words: &result.text,
            speakers: None,
        };
        let language = Some(result.language.clone()).filter(|l| !l.is_empty() && l != nurvoice_base::lang::AUTO);
        let params = AsrParams { language, ..Default::default() };
        let model = result.model.clone().unwrap_or_else(|| "node".into());
        // a job filed twice (here again, or by another node the router
        // moved it to) files the same uids: nothing doubles
        let transcript = crate::sync::job_uid(f.job, &format!("{}transcript", f.scope));
        let id = match f.recording {
            Some(uid) => {
                let id = a.id_of(uid)?.ok_or_else(|| anyhow!("no recording {uid}"))?;
                if !a.has_transcript(transcript)? {
                    a.add_version_as(transcript, id, &model, &params, &version)?;
                }
                id
            }
            None => {
                let samples = match &f.decoded {
                    Some(s) => s.to_vec(),
                    None => crate::audio_in::decode(&f.audio, f.content_type.as_deref())?,
                };
                let kind = f.kind.map(crate::sync::kind_from_proto).unwrap_or(Kind::Memo);
                let source = Source::Phone { device: f.source.clone() };
                let (id, existed) = a.add_recording_for_job(f.job, &f.scope, kind, 1, &[(source, samples)])?;
                if !existed && !a.has_transcript(transcript)? {
                    a.add_version_as(transcript, id, &model, &params, &version)?;
                    if let Some(tag) = f.source.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                        a.set_tags(id, &[tag.to_string()])?;
                    }
                }
                id
            }
        };
        let mut timeline = f.timeline;
        timeline.mark(nurvoice_proto::timeline::Reason::Done);
        a.stations(id, timeline.events());
        let uid = a.row(id, true)?.and_then(|r| r.uid).and_then(|u| Uid::parse(&u).ok());
        drop(a);
        if let Some(d) = &self.daemon {
            d.synced(vec![RemoteChange { id, change: crate::sync::Change::Updated { transcript: true } }]);
        }
        Ok(uid)
    }
}

impl ArchiveHook for ArchiveStore {
    fn on_purge(&self, forget: nurvoice_node::RecordingForgetter) {
        let a = self.inner.archive.lock().unwrap_or_else(|p| p.into_inner());
        *a.replica.on_purge.lock().unwrap_or_else(|p| p.into_inner()) = Some(forget);
    }

    fn destination(&self, job: &TranscribeJob) -> Option<Uid> {
        let id = Uid::from_bytes(*job.id.as_bytes());
        Some(crate::sync::job_uid(id, &format!("{}recording", job.uid_scope())))
    }

    fn store<'a>(&'a self, item: ArchiveItem<'a>) -> BoxFuture<'a, Result<Option<Uid>, ApiError>> {
        let foreign = item.job.foreign_client();
        if foreign.is_some() && item.job.request.recording.is_some() {
            return Box::pin(async {
                Err(api_error(ErrorCode::Forbidden, "only the user's own devices may add to a recording"))
            });
        }
        let filing = Filing {
            timeline: item.job.progress.timeline(),
            job: Uid::from_bytes(*item.job.id.as_bytes()),
            scope: item.job.uid_scope(),
            recording: item.job.request.recording,
            kind: item.job.request.kind,
            audio: item.job.audio.bytes.clone(),
            content_type: item.job.audio.content_type.clone(),
            decoded: item.job.audio.decoded(),
            // a foreign client's recordings carry its id, not a tag it names
            source: match foreign {
                Some(c) => Some(c.id.clone()),
                None => item.job.source.clone(),
            },
            result: item.result.clone(),
        };
        let inner = self.inner.clone();
        Box::pin(async move {
            // SQLite and an Opus encode: off the event loop
            tokio::task::spawn_blocking(move || inner.file(filing))
                .await
                .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?
                .map_err(|e| api_error(ErrorCode::Internal, format!("archive: {e:#}")))
        })
    }
}


// ------------------------------------------------------------------ handler

/// The node's handler plus the daemon's own path.
#[derive(Clone)]
struct DaemonHandler {
    node: NetHandler,
    tokens: Arc<PairedTokens>,
    daemon: Option<Arc<dyn Daemon>>,
    /// `NodeConfig::local_without_token`, the same for the daemon's path.
    local_without_token: bool,
    redeems: Arc<RedeemGate>,
    /// The device list side; none on a compute-only node.
    link: Option<Arc<LinkCtx>>,
}

type BoxResponse = Pin<Box<dyn Future<Output = Response<nurvoice_net::Body>> + Send>>;

fn json_response<T: serde::Serialize>(status: StatusCode, v: &T) -> Response<nurvoice_net::Body> {
    let body = serde_json::to_vec(v).unwrap_or_default();
    let mut r = Response::new(nurvoice_net::full(body));
    *r.status_mut() = status;
    r.headers_mut().insert(hyper::header::CONTENT_TYPE, "application/json".parse().expect("static"));
    r
}

fn error_response(e: ApiError) -> Response<nurvoice_net::Body> {
    let status = StatusCode::from_u16(e.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_response(status, &ErrorBody { error: e })
}

impl nurvoice_net::server::Handler for DaemonHandler {
    fn call(&self, req: Request<Incoming>) -> impl Future<Output = Response<nurvoice_net::Body>> + Send {
        let fut: BoxResponse = if req.uri().path() == DICTATION && req.method() == hyper::Method::POST {
            let this = self.clone();
            Box::pin(async move { this.authorized(req, Self::dictation).await.unwrap_or_else(error_response) })
        } else if req.uri().path() == CLIPBOARD && req.method() == hyper::Method::POST {
            let this = self.clone();
            Box::pin(async move { this.authorized(req, Self::clipboard).await.unwrap_or_else(error_response) })
        } else if req.uri().path() == PAIR_REDEEM && req.method() == hyper::Method::POST {
            let (tokens, gate, link) = (self.tokens.clone(), self.redeems.clone(), self.link.clone());
            Box::pin(async move { redeem(tokens, gate, link, req).await.unwrap_or_else(error_response) })
        } else if req.uri().path() == PAIR_ACCEPT && req.method() == hyper::Method::POST {
            let this = self.clone();
            Box::pin(async move { this.accept(req).await.unwrap_or_else(error_response) })
        } else {
            let node = self.node.clone();
            Box::pin(async move { node.call(req).await })
        };
        fut
    }
}

/// `POST /v1/pair/redeem`: the one call without a token. The answer to a
/// code that is unknown, used or expired is the same in each case. Not for
/// web pages: the code comes from a QR code, never from a browser.
async fn redeem(tokens: Arc<PairedTokens>, gate: Arc<RedeemGate>, link: Option<Arc<LinkCtx>>, req: Request<Incoming>) -> Result<Response<nurvoice_net::Body>, ApiError> {
    let r = gate.read(req).await?;
    let got = tokio::task::spawn_blocking(move || match (&r.proof, &link) {
        (Some(proof), Some(link)) => {
            // looked at before the transaction, which checks the entry again
            let can_bind = link.book.may_bind(&proof.device, &proof.key);
            let can_redeem = link.book.may_redeem(&proof.device);
            if link.book.is_removed(&proof.device) && proof.verify(link.book.device(), &r.code) {
                return Ok(None);
            }
            let live = |_: &DeviceId| can_redeem;
            let free = |_: &DeviceId, _: &[u8; 32]| can_bind;
            let bind = Bind { proof, issuer: link.book.device(), live: &live, free: &free };
            let got = tokens.redeem_proved_at(&r.code, r.attempt.as_deref(), Some(&bind), unix_now())?;
            Ok(got.and_then(|(name, token, device)| {
                let client = tokens.authenticate(&token)?;
                let issuer = device.filter(|_| client.own).and_then(|_| link.book.issuer_proof(proof));
                Some((name, token, Some(client.own), issuer))
            }))
        }
        // a proof with no device list here proves nothing: a code bound to
        // a device is worthless, an ordinary one is redeemed as before
        _ => tokens.redeem_attempt_at(&r.code, r.attempt.as_deref(), unix_now()).map(|got| {
            got.map(|(name, token)| {
                let own = tokens.authenticate(&token).map(|c| c.own);
                (name, token, own, None)
            })
        }),
    })
        .await
        .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?
        .map_err(|e| api_error(ErrorCode::Internal, format!("{e:#}")))?;
    match got {
        Some((name, token, own, issuer)) => {
            log::info!("pairing of {name:?} redeemed");
            Ok(json_response(StatusCode::OK, &RedeemAnswer { token, own, issuer }))
        }
        None => {
            log::debug!("a pairing code was turned down");
            Err(api_error(ErrorCode::Forbidden, "invalid or expired pairing code, or device removed; a removed device needs a new identity before pairing again"))
        }
    }
}

impl DaemonHandler {
    /// Only the token of one of the user's own devices. Without a token only
    /// over a Unix socket (owner only) and only when `local_without_token`
    /// allows it, never over loopback TCP: any process here, and a web page
    /// through DNS rebinding, reaches that, and this text lands in the
    /// user's clipboard. The node's browser checks (Origin, Sec-Fetch-*,
    /// Host) apply on top.
    fn caller(&self, req: &Request<Incoming>) -> Result<Option<ClientInfo>, ApiError> {
        let peer = dictation_peer(req.extensions().get::<nurvoice_net::Peer>());
        match nurvoice_node::authenticate(&*self.tokens, self.local_without_token, Some(&peer), req.headers())? {
            nurvoice_node::Caller::Local => Ok(None),
            nurvoice_node::Caller::Client(c) if c.own => Ok(Some(c)),
            nurvoice_node::Caller::Client(_) => Err(api_error(ErrorCode::Forbidden, "only the user's own devices may dictate")),
        }
    }

    /// Runs `work` for the caller, until the caller's device is removed.
    async fn authorized<F>(self, req: Request<Incoming>, work: fn(Self, Request<Incoming>, Option<ClientInfo>) -> F) -> Result<Response<nurvoice_net::Body>, ApiError>
    where
        F: Future<Output = Result<Response<nurvoice_net::Body>, ApiError>>,
    {
        let client = self.caller(&req)?;
        let device = client.as_ref().and_then(|c| c.device);
        let link = self.link.clone();
        tokio::select! {
            biased;
            _ = nurvoice_node::DeviceBook::wait_removed(link.as_ref().map(|l| &*l.book), device) => {
                Err(api_error(ErrorCode::InvalidToken, "device removed"))
            }
            r = work(self, req, client) => r,
        }
    }

    async fn dictation(self, req: Request<Incoming>, client: Option<ClientInfo>) -> Result<Response<nurvoice_net::Body>, ApiError> {
        let Some(daemon) = self.daemon.clone() else {
            return Err(api_error(ErrorCode::ModelUnavailable, "no dictation on this node"));
        };
        let ct = req.headers().get(hyper::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        // the media type must name an audio format, before the body is read
        match crate::audio_in::Format::of_content_type(ct.as_deref().unwrap_or_default()) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(api_error(
                    ErrorCode::UnsupportedMedia,
                    "send the audio as audio/wav, audio/ogg, audio/mp4, audio/mpeg, audio/aac, audio/flac or audio/L16",
                ));
            }
            Err(e) => return Err(api_error(ErrorCode::UnsupportedMedia, format!("{e:#}"))),
        }
        let body = http_body_util::Limited::new(req.into_body(), MAX_DICTATION_BYTES)
            .collect()
            .await
            .map_err(|e| api_error(ErrorCode::PayloadTooLarge, format!("dictation body: {e}")))?
            .to_bytes();
        // off the event loop, like every decode
        let samples = tokio::task::spawn_blocking(move || crate::audio_in::decode_declared(&body, ct.as_deref()))
            .await
            .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?
            .map_err(audio_error)?;
        let device = client.map(|c| c.id);
        let (tx, rx) = mpsc::channel();
        daemon.dictation(samples, device, tx);
        let text = tokio::task::spawn_blocking(move || rx.recv_timeout(DICTATION_WAIT))
            .await
            .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?
            .map_err(|_| api_error(ErrorCode::Busy, "no text in time"))?
            .map_err(|e| api_error(ErrorCode::Internal, e))?;
        Ok(json_response(StatusCode::OK, &TranscriptionJson { text }))
    }

    /// `POST /v1/pair/accept`: see [`nurvoice_proto::endpoints::PAIR_ACCEPT`].
    async fn accept(self, req: Request<Incoming>) -> Result<Response<nurvoice_net::Body>, ApiError> {
        let caller = self.caller(&req)?;
        let Some(link) = self.link.clone() else {
            return Err(api_error(ErrorCode::Forbidden, "this device takes no part in the device list"));
        };
        let body = tokio::time::timeout(REDEEM_BODY_TIMEOUT, http_body_util::Limited::new(req.into_body(), 16 << 10).collect())
            .await
            .map_err(|_| api_error(ErrorCode::BadRequest, "body: not received in time"))?
            .map_err(|e| api_error(ErrorCode::PayloadTooLarge, format!("body: {e}")))?
            .to_bytes();
        let r: AcceptRequest = serde_json::from_slice(&body).map_err(|e| api_error(ErrorCode::BadRequest, format!("body: {e}")))?;
        link.accept(caller.as_ref(), &r.ticket).await?;
        let mut resp = Response::new(nurvoice_net::full(Vec::new()));
        *resp.status_mut() = StatusCode::NO_CONTENT;
        Ok(resp)
    }

    async fn clipboard(self, req: Request<Incoming>, client: Option<ClientInfo>) -> Result<Response<nurvoice_net::Body>, ApiError> {
        let Some(daemon) = self.daemon.clone() else {
            return Err(api_error(ErrorCode::NotFound, "no clipboard on this node"));
        };
        let body = http_body_util::Limited::new(req.into_body(), MAX_CLIPBOARD_BYTES)
            .collect()
            .await
            .map_err(|e| api_error(ErrorCode::PayloadTooLarge, format!("clipboard body: {e}")))?
            .to_bytes();
        let r: ClipboardRequest =
            serde_json::from_slice(&body).map_err(|e| api_error(ErrorCode::BadRequest, format!("clipboard body: {e}")))?;
        if r.text.trim().is_empty() {
            return Err(api_error(ErrorCode::BadRequest, "no text"));
        }
        let (tx, rx) = mpsc::channel();
        daemon.clipboard(r.text, client.map(|c| c.id), tx);
        tokio::task::spawn_blocking(move || rx.recv_timeout(CLIPBOARD_WAIT))
            .await
            .map_err(|e| api_error(ErrorCode::Internal, e.to_string()))?
            .map_err(|_| api_error(ErrorCode::Busy, "the clipboard did not answer in time"))?
            .map_err(|e| api_error(ErrorCode::Internal, e))?;
        let mut r = Response::new(nurvoice_net::full(Vec::new()));
        *r.status_mut() = StatusCode::NO_CONTENT;
        Ok(r)
    }
}

/// The transport of a dictation as the node's rules see it: only the Unix
/// socket counts as local; loopback TCP is the network here.
fn dictation_peer(net: Option<&nurvoice_net::Peer>) -> Peer {
    match net {
        Some(p) if p.may_skip_token() => Peer::local(),
        Some(p) => Peer { local: false, ..Peer::from(p) },
        None => Peer::network(),
    }
}

// --------------------------------------------------------------------- host

/// What the running node is reachable at.
#[derive(Debug, Clone, Default)]
pub struct Reachable {
    pub local: Vec<SocketAddr>,
    pub tls: Vec<SocketAddr>,
    pub tls_sha256: Option<[u8; 32]>,
    pub iroh: Option<nurvoice_proto::pairing::IrohAddr>,
}

/// How to start a node.
pub struct HostOptions {
    pub archive_root: PathBuf,
    pub settings: NodeSettings,
    /// None: the node does not transcribe (a test of sync alone).
    pub engine: Option<Arc<dyn Transcriber>>,
    pub daemon: Option<Arc<dyn Daemon>>,
    pub watch: Option<crate::archive::Watch>,
}

/// The node's device id read from the archive's replica, which takes a new
/// one when a peer shows that this archive was restored from a backup or
/// copied. Every id it had is kept in `node/device-ids`, so `/health` names
/// the earlier ones and clients paired under them still find the node.
pub struct ArchiveIdentity {
    replica: crate::sync::SharedReplica,
    file: PathBuf,
    known: Mutex<Vec<DeviceId>>,
}

impl ArchiveIdentity {
    pub fn open(archive: &Archive, file: PathBuf) -> Result<Self> {
        let known = match std::fs::read_to_string(&file) {
            Ok(text) => text.lines().filter_map(|l| DeviceId::parse(l.trim()).ok()).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(anyhow!("{}: {e}", file.display())),
        };
        let id = Self { replica: archive.replica.clone(), file, known: Mutex::new(known) };
        id.current()?;
        Ok(id)
    }

    /// The replica's id now; a new one is added to the file.
    fn current(&self) -> Result<DeviceId> {
        let d = crate::sync::lock(&self.replica).device();
        let mut known = self.known.lock().unwrap_or_else(|p| p.into_inner());
        if !known.contains(&d) {
            known.push(d);
            let text: String = known.iter().map(|k| format!("{k}\n")).collect();
            std::fs::write(&self.file, text).with_context(|| format!("{}", self.file.display()))?;
            if known.len() > 1 {
                log::warn!("node: the archive stamps under the new device id {d} from now on");
            }
        }
        Ok(d)
    }
}

impl nurvoice_node::Identity for ArchiveIdentity {
    fn device(&self) -> DeviceId {
        self.current().unwrap_or_else(|e| {
            log::warn!("node: device ids: {e:#}");
            crate::sync::lock(&self.replica).device()
        })
    }

    fn former(&self) -> Vec<DeviceId> {
        let now = self.device();
        self.known.lock().unwrap_or_else(|p| p.into_inner()).iter().copied().filter(|d| *d != now).collect()
    }
}

/// The running node; dropping it stops the thread and closes every port.
pub struct NodeHost {
    root: PathBuf,
    /// The peers that stand for a device of the list, for a refresh.
    probes: Vec<(Remote, nurvoice_node::ListPeer)>,
    node: Node,
    identity: Arc<ArchiveIdentity>,
    name: String,
    roles: Roles,
    tokens: Arc<PairedTokens>,
    /// The device list; none on a compute-only node.
    book: Option<Arc<nurvoice_node::DeviceBook>>,
    signing: Arc<nurvoice_proto::grant::SigningKey>,
    /// Sends own jobs to a faster device; none without peers.
    placer: Option<crate::place::PeerPlacer>,
    speeds: Arc<nurvoice_node::SpeedBook>,
    reachable: Reachable,
    urls: Vec<String>,
    /// The public half of the bridge key, while the bridge is on.
    bridge_key: Option<[u8; 32]>,
    /// `[node.notify] connect_url`, handed to new clients in the ticket.
    connect_url: Option<String>,
    p2p: Option<nurvoice_net::p2p::P2p>,
    /// What its connections do, for the status.
    net: Arc<crate::netstate::NetBoard>,
    /// The node thread's runtime, for work the daemon hands it.
    rt: tokio::runtime::Handle,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for NodeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeHost").field("device", &nurvoice_node::Identity::device(&*self.identity)).field("reachable", &self.reachable).finish_non_exhaustive()
    }
}

pub(crate) fn host_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "NurVoice".into())
}

fn finish_renewal(archive: &Archive, dir: &Path) -> Result<()> {
    use nurvoice_net::keys::{Renewal, load_or_create_secret_key, signing_key};
    use nurvoice_node::DeviceRows;
    let Some(change) = Renewal::read(dir)? else { return Ok(()) };
    anyhow::ensure!([change.old, change.new].contains(&archive.device()), "pending identity belongs to another archive");
    let rows = SqlRows::open(archive.root())?;
    let mut list = nurvoice_proto::devices::DeviceList::from_records(rows.load().map_err(anyhow::Error::msg)?);
    let old_key = signing_key(&load_or_create_secret_key(&dir.join("iroh.key"))?);
    list.replace_self(change.old, &old_key, change.new, &signing_key(&change.key), nurvoice_sync::now_ms())
        .map_err(|e| anyhow!("could not renew device: {e:?}"))?;
    rows.save(&list.message(change.new).records).map_err(anyhow::Error::msg)?;
    rows.db.lock().unwrap().execute_batch("BEGIN IMMEDIATE;
        DELETE FROM paired_clients WHERE device IS NOT NULL AND own = 1;
        DELETE FROM pairing_codes WHERE own = 1;
        DELETE FROM linked_peers;
        COMMIT;")?;
    crate::sync::lock(&archive.replica).renew_identity(change.new)?;
    change.finish(dir)?;
    Ok(())
}

impl NodeHost {
    pub fn start(opts: HostOptions) -> Result<Self> {
        let s = opts.settings.clone();
        let urls = s.urls.clone();
        let root = opts.archive_root.clone();
        let archive = Archive::open(&root)?.watched(opts.watch.clone());
        // before anything is reserved or projected: a recording made while the mode is unknown stays here
        archive.set_share_mode(s.share.unwrap_or_default());
        // changes from peers that a crash or a broken round left out of the rows
        match archive.project_pending() {
            Ok(c) if !c.is_empty() => {
                if let Some(d) = &opts.daemon {
                    d.synced(c);
                }
            }
            Ok(_) => {}
            Err(e) => log::warn!("sync: projecting earlier changes: {e:#}"),
        }
        let key_dir = root.join("node");
        std::fs::create_dir_all(&key_dir)?;
        finish_renewal(&archive, &key_dir)?;
        let device = archive.device();
        let identity = Arc::new(ArchiveIdentity::open(&archive, key_dir.join("device-ids"))?);
        let name = s.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(host_name);
        let compute_only = s.role == Some(DeviceRole::ComputeOnly);
        let roles = if compute_only { Roles::COMPUTE } else { Roles::COLLECTION | Roles::COMPUTE };
        let tokens = Arc::new(PairedTokens::open(&root)?);
        // the device key exists before iroh does: the device list and the
        // proofs of introductions use it, and iroh keeps the same identity
        let device_key = nurvoice_net::keys::load_or_create_secret_key(&key_dir.join("iroh.key")).context("node: device key")?;
        let signing = Arc::new(nurvoice_net::keys::signing_key(&device_key));
        let book = if compute_only {
            None
        } else {
            Some(Arc::new(
                nurvoice_node::DeviceBook::open(device, signing.clone(), Arc::new(SqlRows::open(&root)?), tokens.clone()).map_err(|e| anyhow!("node: device list: {e}"))?,
            ))
        };
        if let Some(book) = &book { let _ = tokens.devices.set(Arc::downgrade(book)); }
        let link = book.as_ref().map(|b| Arc::new(LinkCtx { book: b.clone(), key: signing.clone(), root: root.clone(), p2p: Default::default() }));
        // the same checks the strict config reader makes (`NodeSettings::check_addrs`)
        let local = crate::config::parse_addrs(&s.bind)?;
        let tls = crate::config::parse_addrs(&s.tls_bind)?;
        for a in &local {
            anyhow::ensure!(a.ip().is_loopback(), "node: plain HTTP only on loopback, not {a}");
        }
        let cert = if tls.is_empty() { None } else { Some(nurvoice_net::tls::NodeCert::load_or_create(&key_dir, std::slice::from_ref(&name))?) };
        let relays = relay_policy(&s.relays, s.relay_fallback)?;
        let bridge = match s.bridge_url() {
            Some(url) => {
                let key = nurvoice_node::bridge::worker::load_or_create_key(&key_dir.join("bridge.key"))
                    .with_context(|| format!("node: bridge key in {}", key_dir.display()))?;
                Some((url.to_string(), key))
            }
            None => None,
        };
        let bridge_key = bridge.as_ref().map(|(_, k)| k.public());
        let connect_url = s.connect_url().map(str::to_string);
        // a compute-only node syncs with nobody, whatever the configuration says
        let mut peer_settings = if compute_only { Vec::new() } else { s.peers.clone() };
        if !compute_only {
            for p in linked_peers(&root)? {
                if p.device.is_some() && p.fingerprint.is_some() {
                    peer_settings.retain(|old| old.device != p.device || old.fingerprint != p.fingerprint);
                }
                if !peer_settings.contains(&p) {
                    peer_settings.push(p);
                }
            }
        }
        // a peer that stands for a device of the list is a peer only while the
        // list has that device live with the full role
        if let Some(b) = &book {
            retain_listed(&mut peer_settings, b);
        }
        let idents: Vec<Option<nurvoice_node::ListPeer>> = peer_settings.iter().map(peer_ident).collect();
        let peers = peer_settings.iter().map(|p| remote_of(p, &relays)).collect::<Result<Vec<_>>>()?;
        let net = crate::netstate::NetBoard::new(peer_settings.iter().map(|p| p.iroh.clone().unwrap_or_else(|| p.url.clone())).collect());
        let net2 = net.clone();
        let probes = peers.iter().zip(&idents).filter_map(|(p, id)| id.map(|id| (p.clone(), id))).collect();
        if let Some(book) = &book {
            book.contacts().keep_in(key_dir.join("contacts.json"));
            let net = Arc::downgrade(&net);
            book.contacts().on_change(move || {
                if let Some(net) = net.upgrade() { net.devices_changed(); }
            });
        }
        if let Some(p) = peer_settings.iter().find(|p| p.iroh.is_some()) {
            anyhow::ensure!(s.iroh, "node: peer {:?} is reached over iroh, but iroh is off", p.iroh.as_deref().unwrap_or_default());
        }

        type Ready = (Node, Reachable, Option<nurvoice_net::p2p::P2p>, tokio::runtime::Handle);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<Ready>>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let daemon = opts.daemon.clone();
        let engine = opts.engine.clone();
        let tokens2 = tokens.clone();
        let (book2, link2) = (book.clone(), link.clone());
        // own jobs may run on a faster peer (crate::place); one speed book for node and worker
        let speeds = Arc::new(nurvoice_node::SpeedBook::open(&key_dir.join("speeds.json")));
        let placer = (!compute_only && !peers.is_empty() && s.place != Some(false)).then(|| {
            let live = book.clone().map(|b| {
                let idents = idents.clone();
                Arc::new(move |i: usize| match idents.get(i) {
                    Some(Some(id)) => b.peer_listed(*id),
                    _ => true,
                }) as crate::place::PeerLive
            });
            // a dictation goes only to a key of a full member of the list
            let members = book.clone().map(|b| Arc::new(move |k: &[u8; 32]| b.is_full_member_key(k)) as crate::place::KeyMember);
            let placer = crate::place::PeerPlacer::new_gated(peers.clone(), speeds.clone(), live, members);
            if let Some(b) = book.clone() {
                let idents = idents.clone();
                placer.on_contact(move |i, answered| {
                    let Some(id) = idents.get(i).copied().flatten().and_then(|p| b.peer_device(p)) else { return };
                    if answered { b.contacts().reached(id) } else { b.contacts().missed(id) }
                });
            }
            placer
        });
        let placer2 = placer.clone();
        let speeds2 = speeds.clone();
        let device_key2 = device_key.clone();
        let signing2 = signing.clone();
        let watch = opts.watch.clone();
        let cfg_name = name.clone();
        let identity2 = identity.clone();
        let thread = std::thread::Builder::new().name("node".into()).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.into()));
                    return;
                }
            };
            let handle = rt.handle().clone();
            rt.block_on(async move {
                let on_remote: OnRemote = {
                    let (daemon, net) = (daemon.clone(), net2.clone());
                    Arc::new(move |changes: &[RemoteChange]| {
                        if let Some(d) = &daemon {
                            d.synced(changes.to_vec());
                        }
                        // the other peers get it (or lose it) from here; a round
                        // that brings nothing new ends this
                        net.sync_now();
                    })
                };
                let started = async {
                    let mut cfg = NodeConfig::new(device, cfg_name, roles);
                    cfg.version = env!("CARGO_PKG_VERSION").into();
                    cfg.local_without_token = s.local_without_token;
                    let push = Arc::new(nurvoice_node::PushBook::open(&key_dir.join("push.json")));
                    let notifier = {
                        let book = push.clone();
                        let net = net2.clone();
                        nurvoice_node::Notifier::new(notify_config(&s.notify), device)?
                            .on_target_gone(move |t| book.forget(t))
                            .on_delivery(move |d| net.push(d))
                    };
                    let sync = ArchiveSync::new(archive.reopen()?, on_remote.clone());
                    let mut b = Node::builder(cfg)
                        .tokens(tokens2.clone())
                        .notifier(notifier)
                        .push_book(push)
                        .speeds(speeds2.clone())
                        .benchmark(true)
                        .identity(identity2);
                    if let Some(e) = engine {
                        b = b.transcriber(e);
                    }
                    if let Some(p) = &placer2 {
                        b = b.jobs_away(p.away().clone());
                    }
                    // a compute-only node has no archive and no sync to serve
                    if !compute_only {
                        b = b
                            .archive(Arc::new(ArchiveStore::new(archive.reopen()?, daemon.clone())))
                            .sync(Arc::new(sync.clone()))
                            .blobs(Arc::new(sync));
                    }
                    if let Some(book) = &book2 {
                        b = b.devices(book.clone());
                    }
                    let node = b.build();
                    // a pairing that ends takes its push targets and jobs along
                    tokens2.on_client_gone({
                        let forget = node.client_forgetter();
                        move |name: &str, removed: bool| forget(name, removed)
                    });
                    if let Some((url, key)) = bridge {
                        let worker = nurvoice_node::bridge::worker::BridgeWorker::new(node.clone(), key, &url)
                            .map_err(|e| anyhow!("node: bridge: {e}"))?
                            .remember_in(&key_dir.join("bridge.done"))
                            .on_state({
                                let net = net2.clone();
                                move |st| net.bridge(st)
                            });
                        // ends with the runtime, when the node stops
                        tokio::spawn(worker.run());
                    }
                    let handler = DaemonHandler {
                        node: node.net_handler(),
                        tokens: tokens2.clone(),
                        daemon: daemon.clone(),
                        local_without_token: s.local_without_token,
                        redeems: Arc::default(),
                        link: link2.clone(),
                    };
                    let mut reach = Reachable::default();
                    for a in local {
                        let l = tokio::net::TcpListener::bind(a).await.with_context(|| format!("node on {a}"))?;
                        reach.local.push(l.local_addr()?);
                        tokio::spawn(nurvoice_net::server::serve_tcp(l, handler.clone()));
                    }
                    if let Some(cert) = &cert {
                        for a in tls {
                            let l = tokio::net::TcpListener::bind(a).await.with_context(|| format!("node (TLS) on {a}"))?;
                            reach.tls.push(l.local_addr()?);
                            tokio::spawn(nurvoice_net::server::serve_tls(l, cert.acceptor()?, handler.clone()));
                        }
                        reach.tls_sha256 = Some(cert.fingerprint());
                    }
                    let mut p2p = None;
                    if s.iroh {
                        let mut pc = nurvoice_net::p2p::P2pConfig::new(device_key2.clone());
                        pc.accept = true;
                        pc.relays = relays;
                        pc.direct = !s.iroh_relay_only;
                        let p = nurvoice_net::p2p::P2p::bind(pc).await?;
                        reach.iroh = Some(p.ticket_addr());
                        if let Some(l) = &link2 {
                            let _ = l.p2p.set(p.clone());
                        }
                        let (p2, h) = (p.clone(), handler.clone());
                        tokio::spawn(async move { p2.serve(h).await });
                        tokio::spawn(crate::netstate::watch_relay(p.clone(), net2.clone()));
                        p2p = Some(p);
                    }
                    Ok::<_, anyhow::Error>((node, reach, p2p))
                };
                let (node, reach, p2p) = match started.await {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // home network: announced while the node runs, again after
                // each change of this host's addresses
                let _announcer = match (&s.bonjour, reach.tls.first(), &cert) {
                    (true, Some(addr), Some(cert)) => {
                        let a = nurvoice_net::discovery::Announcement {
                            device,
                            name: name_for_bonjour(&s),
                            roles,
                            port: addr.port(),
                            fingerprint_short: Some(cert.fingerprint_short()),
                        };
                        let filter = nurvoice_net::discovery::InterfaceFilter {
                            only: s.bonjour_interfaces.clone(),
                            ignore: s.bonjour_ignore.clone(),
                        };
                        // the addresses shown in the settings follow the announcement
                        let (board, tls, settings) = (net2.clone(), reach.tls.clone(), s.clone());
                        nurvoice_net::discovery::Announcer::start(&a, filter)
                            .map_err(|e| log::warn!("Bonjour: {e}"))
                            .ok()
                            .map(|a| a.follow_network_then(move || board.set_lan(true, lan_addrs(&tls, &settings))))
                    }
                    _ => None,
                };
                net2.set_lan(_announcer.is_some(), lan_addrs(&reach.tls, &s));
                if let Some(p) = &placer2 {
                    p.attach(tokio::runtime::Handle::current(), nurvoice_net::client::Client::new(p2p.clone()));
                }
                let _ = ready_tx.send(Ok((node, reach, p2p.clone(), handle)));
                if !peers.is_empty() {
                    let timing = (Duration::from_secs(s.sync_delay_secs), Duration::from_secs(s.peer_retry_secs.max(1)));
                    let lists = book2.clone().map(|book| ListLink { book, key: signing2.clone(), idents });
                    tokio::spawn(peer_sync(root.clone(), watch, peers, timing, p2p.clone(), on_remote, net2.clone(), lists));
                }
                if let Some(book) = &book2 {
                    // a rule, a removal or a new device goes on to the others
                    let (mut changes, net) = (book.changes(), net2.clone());
                    tokio::spawn(async move {
                        while changes.changed().await.is_ok() {
                            net.sync_now();
                        }
                    });
                }
                let _ = stop_rx.await;
                if let Some(p) = p2p {
                    p.close().await;
                }
            });
        })?;
        let (node, reachable, p2p, rt) = ready_rx.recv().map_err(|_| anyhow!("the node thread ended"))??;
        log::info!(
            "node API on {:?} (local) {:?} (network{}), iroh {}",
            reachable.local,
            reachable.tls,
            if opts.settings.bonjour { ", announced" } else { "" },
            if reachable.iroh.is_some() { "on" } else { "off" }
        );
        let host = Self { root: opts.archive_root, probes, node, identity, name, roles, tokens, book, signing, placer, speeds, reachable, urls, bridge_key, connect_url, p2p, net, rt, stop: Some(stop_tx), thread: Some(thread) };
        if let Err(e) = host.announce_self() {
            log::warn!("node: writing the own entry of the device list: {e}");
        }
        if let Err(e) = host.take_over_share(opts.settings.share.unwrap_or_default()) {
            log::warn!("node: the sharing rule of this device: {e:#}");
        }
        Ok(host)
    }

    /// `node.share` of the configuration as this device's own rule: the
    /// first one, and again whenever the configuration changed since. Only a
    /// value known to be stricter before loosens the rule.
    fn take_over_share(&self, configured: crate::config::ShareMode) -> Result<()> {
        use crate::config::ShareMode;
        use crate::sync::{SHARE_APPLIED, share_word};
        let Some(book) = &self.book else { return Ok(()) };
        let shares = configured == ShareMode::Blacklist;
        let db = open_db(&self.root)?;
        let applied: Option<String> =
            db.query_row("SELECT value FROM meta WHERE key = ?1", [SHARE_APPLIED], |r| r.get(0)).optional()?;
        let failed = |e: ApiError| anyhow!("{}", e.message);
        book.init_rules(shares).map_err(failed)?;
        if applied.as_deref() == Some(share_word(configured)) || book.live_record(&book.device()).is_none() {
            return Ok(());
        }
        if !shares || applied.is_some() {
            book.set_rules(book.device(), swarm::RulesPatch { share_new: Some(shares), receive: None }).map_err(failed)?;
        }
        db.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", [SHARE_APPLIED, share_word(configured)])?;
        Ok(())
    }

    /// What the node's connections do (home network, relay, bridge, push, peers).
    pub fn net(&self) -> &Arc<crate::netstate::NetBoard> {
        &self.net
    }

    pub fn node(&self) -> &Node {
        &self.node
    }

    pub fn reachable(&self) -> &Reachable {
        &self.reachable
    }

    /// The node's bridge public key, while the Connect bridge is on.
    pub fn bridge_key(&self) -> Option<[u8; 32]> {
        self.bridge_key
    }

    pub fn tokens(&self) -> &PairedTokens {
        &self.tokens
    }

    /// The node's iroh endpoint, when iroh is on (paths to peers, relay state).
    pub fn p2p(&self) -> Option<&nurvoice_net::p2p::P2p> {
        self.p2p.as_ref()
    }

    /// A pairing ticket for a new client: a one-time code that works for
    /// `valid_for` (at most [`PAIRING_VALID_MAX`]) and everything the client
    /// needs to find and trust this node, as the QR code carries it. A
    /// ticket for the same name not redeemed yet stops working. Also
    /// returns when the code expires (Unix seconds).
    pub fn pair(&self, client: &str, own: bool, valid_for: Duration) -> Result<(PairingTicket, i64)> {
        let client = client.trim();
        anyhow::ensure!(!client.is_empty(), "the client needs a name");
        anyhow::ensure!(!valid_for.is_zero(), "a pairing ticket must be valid for some time");
        anyhow::ensure!(valid_for <= PAIRING_VALID_MAX, "a pairing ticket is valid for at most 24 hours");
        // a compute-only node knows no own devices: whoever pairs is a foreign client
        let own = own && self.book.is_some();
        let (code, expires_at) = self.tokens.offer(client, own, valid_for)?;
        let device_key = own.then(|| self.signing.verifying_key().to_bytes());
        let ticket = PairingTicket { pairing_code: Some(code), device_key, ..self.list_ticket() };
        Ok((ticket, expires_at))
    }

    /// This node's ticket without token and code: the addresses and keys the
    /// device list keeps so that other devices can reach it.
    pub fn list_ticket(&self) -> PairingTicket {
        PairingTicket {
            device: nurvoice_node::Identity::device(&*self.identity),
            name: self.name.clone(),
            roles: self.roles,
            addrs: self.urls.clone(),
            token: String::new(),
            pairing_code: None,
            tls_sha256: self.reachable.tls_sha256,
            iroh: self.reachable.iroh.clone(),
            device_key: None,
            bridge_key: self.bridge_key,
            connect_url: self.connect_url.clone(),
        }
    }

    /// Hands the placement of own jobs to this process's worker
    /// ([`crate::place::install`]); the daemon's main calls it once.
    pub fn install_placement(&self) {
        crate::place::install(
            self.placer.clone().map(|p| Arc::new(p) as Arc<dyn crate::place::Placer>),
            Some(self.speeds.clone()),
        );
    }

    /// Where own jobs may run, when this node has peers and places jobs.
    pub fn placer(&self) -> Option<&crate::place::PeerPlacer> {
        self.placer.as_ref()
    }

    /// The device list, unless this node is compute-only.
    pub fn devices(&self) -> Option<&Arc<nurvoice_node::DeviceBook>> {
        self.book.as_ref()
    }

    /// Writes this node's entry in the device list (also the migration of a
    /// node that was paired before the list existed).
    pub fn announce_self(&self) -> Result<()> {
        let Some(book) = &self.book else { return Ok(()) };
        let t = self.list_ticket();
        book.announce_self(
            NewDevice {
                id: t.device,
                key: self.signing.verifying_key().to_bytes(),
                name: self.name.clone(),
                role: DeviceRole::Full,
                ticket: t.encode(),
            },
            &self.signing,
            nurvoice_sync::now_ms().saturating_add(1),
        )
        .map_err(|e| anyhow!("{}", e.message))?;
        let mut tasks = vec!["collection"];
        if t.roles.contains(Roles::COMPUTE) {
            tasks.push("compute");
        }
        let kind = nurvoice_platform::machine_kind().map(nurvoice_proto::devices::DeviceProfile::kind_task);
        tasks.extend(kind.as_deref());
        book.describe_self("desktop", &tasks).map_err(|e| anyhow!("{}", e.message))
    }

    /// The own devices as an app shows them, with how the sync stands. A
    /// node without a device list knows only itself.
    pub fn swarm(&self) -> swarm::Devices {
        let devices = match &self.book {
            Some(book) => book.view(),
            None => vec![only_device(nurvoice_node::Identity::device(&*self.identity), self.name.clone(), &["compute"])],
        };
        swarm::Devices { devices, sync: self.net.sync_state(self.book.as_deref()) }
    }

    /// Asks every device this node has a configured or paired way to whether
    /// it is there, once. The address in a list entry is no such way: other
    /// devices wrote it.
    pub fn refresh_devices(&self) {
        let Some(book) = self.book.as_ref().filter(|b| !b.removed_self()) else { return };
        let client = nurvoice_net::client::Client::new(self.p2p.clone());
        let (tx, rx) = mpsc::channel::<()>();
        for (remote, peer) in &self.probes {
            let Some(id) = book.peer_device(*peer) else { continue };
            let (remote, client, contacts, me, tx) =
                (remote.clone(), client.clone(), book.contacts().clone(), book.device(), tx.clone());
            self.rt.spawn(async move {
                let asked = tokio::time::timeout(PROBE_WAIT, crate::sync::peer_device(&client, &remote, me))
                    .await
                    .unwrap_or_else(|_| Err(nurvoice_net::NetError::Timeout.into()));
                match asked {
                    Ok(answered) if answered != id => contacts.missed(id),
                    r => note_contact(&contacts, id, &r),
                }
                drop(tx);
            });
        }
        drop(tx);
        // nothing is sent: the wait ends when the last probe drops its sender
        let _ = rx.recv_timeout(PROBE_WAIT + Duration::from_secs(1));
    }

    /// The next start takes over a new identity before any listener opens.
    pub fn request_renewal(&self) -> Result<()> {
        let book = self.book.as_ref().ok_or_else(|| anyhow!("no device list"))?;
        anyhow::ensure!(book.snapshot().records().count() < nurvoice_proto::devices::MAX_DEVICES, "device list full");
        nurvoice_net::keys::Renewal::request(&self.root.join("node"), book.device())?;
        Ok(())
    }

    /// Removes a device from the list: its tokens here end at once and the
    /// tombstone travels to the other devices with the next list exchange.
    pub fn remove_device(&self, id: DeviceId) -> Result<()> {
        let book = self.book.as_ref().ok_or_else(|| anyhow!("this node takes no part in the device list"))?;
        book.remove(id, &self.signing, unix_now() as u64 * 1000).map_err(|e| anyhow!("{}", e.message))?;
        self.net.sync_now();
        Ok(())
    }

    /// Pairs this node as a client of another one from that node's ticket
    /// and answers the `[[node.peers]]` entry to sync with it. A one-time
    /// code is redeemed; a ticket with a token keeps it. The entry names
    /// the way that worked: the home network (Bonjour, when the ticket pins
    /// a certificate), the ticket's URLs, then iroh (needs `iroh` on here).
    pub fn redeem_peer(&self, ticket: &str) -> Result<PeerSettings> {
        let t: PairingTicket = ticket.trim().parse().map_err(|e| anyhow!("{e}"))?;
        let p2p = self.p2p.clone();
        let book = self.book.clone();
        if let Some(book) = &book {
            let list = book.snapshot();
            anyhow::ensure!(list.live(&book.device()).is_some() && !book.is_removed(&t.device),
                "a removed device needs a new identity before pairing again");
            list.check_pairing(book.device(), t.device, t.issuer_key()).map_err(anyhow::Error::msg)?;
            if t.pairing_code.is_some() {
                let pin = t.tls_sha256.as_ref().map(nurvoice_proto::pairing::fingerprint_hex);
                anyhow::ensure!(!linked_peers(&self.root)?.iter().any(|p| p.device == Some(t.device)
                    && p.fingerprint.is_some() && p.fingerprint != pin), "device already paired with another certificate");
            }
        }
        // the proof of this device's key binds the token the issuer hands out
        // to this device, so the issuer lists it and a removal reaches it
        let proof = match (&self.book, t.pairing_code.as_deref()) {
            (Some(book), Some(code)) => Some(RedeemProof::sign(&self.signing, book.device(), t.device, code)),
            _ => None,
        };
        // stored before the code is spent: whatever fails from here on, the
        // same ticket brings the same pairing again
        let attempt = match t.pairing_code.as_deref() {
            Some(code) => Some(pairing_attempt(&self.root, code)?),
            None => None,
        };
        let (issuer, code) = (t.device, t.pairing_code.clone());
        let (tx, rx) = mpsc::channel();
        let sent = proof.clone();
        self.rt.spawn(async move {
            // ends here, not behind the caller's back: a code redeemed after
            // the caller gave up would be an answer nobody reads
            let r = tokio::time::timeout(PEER_PAIRING_WAIT, peer_from_ticket(t, p2p, sent, attempt))
                .await
                .unwrap_or_else(|_| Err(anyhow!("no answer from the other node in time; the same ticket may be tried again")));
            let _ = tx.send(r);
        });
        let (mut peer, answer) = rx.recv_timeout(PEER_PAIRING_WAIT + Duration::from_secs(5))
            .map_err(|_| anyhow!("no answer from the other node in time"))??;
        let Some(code) = code else { return Ok(peer) };
        match (book, proof, answer) {
            // the issuer's entry and the way to it become visible together
            (Some(book), Some(proof), Some(answer)) => {
                peer.device = Some(issuer);
                book.enroll(|change| {
                    change.accept(issuer, &proof, &answer).map_err(|e| anyhow!(e.message))?;
                    finish_attempt(&self.root, &code, Some((issuer, &peer, &change.records())))
                })
            }
            // a client's token, or an issuer that proved nothing: no sync peer
            _ => finish_attempt(&self.root, &code, None),
        }
        .context("the pairing could not be stored here; the same ticket may be tried again")?;
        Ok(peer)
    }
}

/// How long a refresh waits for one device.
const PROBE_WAIT: Duration = Duration::from_secs(5);

/// The list of a node or archive that takes part in none.
pub(crate) fn only_device(id: DeviceId, name: String, tasks: &[&str]) -> swarm::Device {
    swarm::Device {
        id: id.to_string(),
        name,
        local: true,
        kind: nurvoice_platform::machine_kind().map(str::to_owned),
        profile: Some("desktop".into()),
        tasks: tasks.iter().map(|t| (*t).to_owned()).collect(),
        reachable: Some(true),
        ..Default::default()
    }
}

/// What a call to the device `id` says of it. An error of another kind (the
/// device said no, the archive failed) says nothing.
fn note_contact<T>(contacts: &nurvoice_node::Contacts, id: DeviceId, r: &Result<T>) {
    match r {
        Ok(_) => contacts.reached(id),
        Err(e) if crate::sync::unreachable(e) => contacts.missed(id),
        Err(_) => {}
    }
}

/// How long [`NodeHost::redeem_peer`] waits in all.
const PEER_PAIRING_WAIT: Duration = Duration::from_secs(90);

/// The way to the node of a ticket, and the issuer's proof of its key when
/// it took this node as an own device over pinned HTTPS.
async fn peer_from_ticket(
    t: PairingTicket,
    p2p: Option<nurvoice_net::p2p::P2p>,
    proof: Option<RedeemProof>,
    attempt: Option<String>,
) -> Result<(PeerSettings, Option<Box<nurvoice_proto::devices::IssuerProof>>)> {
    use nurvoice_net::client::Route;
    use nurvoice_net::route::{NodeTarget, Selector};
    let target = NodeTarget::from_ticket(&t, &nurvoice_net::relay::n0_relays()).map_err(|e| anyhow!("{e}"))?;
    let lan = match t.tls_sha256 {
        Some(_) => nurvoice_net::discovery::browse_async(Duration::from_secs(3), Some(t.device)).await.unwrap_or_else(|e| {
            log::debug!("pairing: Bonjour: {e}");
            Vec::new()
        }),
        None => Vec::new(),
    };
    let selector = Selector::new(nurvoice_net::client::Client::new(p2p));
    let mut issuer = None;
    let (token, route) = match t.pairing_code.as_deref() {
        Some(code) => {
            let r = match (proof, attempt) {
                (Some(proof), Some(attempt)) => selector.redeem_as_proved(&target, code, &attempt, proof, &lan).await,
                // an introduction: the code is bound to this device's key
                (Some(proof), None) => selector.redeem_proved(&target, code, proof, &lan).await,
                (None, Some(attempt)) => selector.redeem_as(&target, code, &attempt, &lan).await,
                (None, None) => selector.redeem(&target, code, &lan).await,
            }
            .map_err(|e| anyhow!("{e}"))?;
            let pinned = matches!(&r.route, Route::Tcp(tcp) if tcp.tls && tcp.pin.is_some() && tcp.pin == t.tls_sha256);
            issuer = r.issuer.filter(|_| r.own == Some(true) && pinned);
            (r.token, r.route)
        }
        None if !t.token.is_empty() => {
            let s = selector.select(&target, &lan).await.map_err(|e| anyhow!("{e}"))?;
            (t.token.clone(), s.route)
        }
        None => anyhow::bail!("the ticket carries neither a pairing code nor a token"),
    };
    let peer = match route {
        Route::Tcp(r) => PeerSettings {
            url: r.url(),
            fingerprint: r.pin.as_ref().map(nurvoice_proto::pairing::fingerprint_hex),
            token,
            ..Default::default()
        },
        Route::Iroh(addr) => PeerSettings {
            iroh: Some(addr.id.to_string()),
            relays: t.iroh.map(|i| i.relays).unwrap_or_default(),
            token,
            ..Default::default()
        },
    };
    Ok((peer, issuer))
}

impl Drop for NodeHost {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The addresses the node answers at on the home network: each TLS port on
/// the interfaces Bonjour would announce, or the bound address itself when
/// it names one.
fn lan_addrs(tls: &[SocketAddr], s: &NodeSettings) -> Vec<String> {
    let filter = nurvoice_net::discovery::InterfaceFilter { only: s.bonjour_interfaces.clone(), ignore: s.bonjour_ignore.clone() };
    filter.lan_addrs(tls)
}

fn name_for_bonjour(s: &NodeSettings) -> String {
    s.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(host_name)
}

fn relay_policy(relays: &[String], fallback: bool) -> Result<nurvoice_net::relay::RelayPolicy> {
    use nurvoice_net::relay::RelayPolicy;
    if relays.iter().any(|r| r.trim().eq_ignore_ascii_case("none")) {
        return Ok(RelayPolicy::disabled());
    }
    if relays.is_empty() {
        return Ok(RelayPolicy::default());
    }
    let urls = RelayPolicy::parse_urls(relays.iter().map(String::as_str)).map_err(|e| anyhow!(e))?;
    Ok(if fallback { RelayPolicy::with_primary(urls) } else { RelayPolicy::only(urls) })
}

fn notify_config(n: &crate::config::NotifySettings) -> nurvoice_node::NotifyConfig {
    let url = |u: &str| u.trim().to_string();
    nurvoice_node::NotifyConfig {
        webhooks: n
            .webhooks
            .iter()
            .filter(|h| !h.url.trim().is_empty())
            .map(|h| nurvoice_node::Webhook { url: url(&h.url), bearer: h.token.clone() })
            .collect(),
        ntfy: n
            .ntfy
            .iter()
            .filter(|h| !h.url.trim().is_empty())
            .map(|h| nurvoice_node::Ntfy { token: h.token.clone(), ..nurvoice_node::Ntfy::new(url(&h.url)) })
            .collect(),
        connect_url: n.connect_url.as_deref().map(url).filter(|u| !u.is_empty()),
        ..Default::default()
    }
}

fn remote_of(p: &PeerSettings, own_relays: &nurvoice_net::relay::RelayPolicy) -> Result<Remote> {
    if let Some(id) = p.iroh.as_deref().map(str::trim) {
        anyhow::ensure!(p.url.trim().is_empty(), "peer {id}: give url or iroh, not both");
        let endpoint: nurvoice_net::iroh::EndpointId = id.parse().map_err(|e| anyhow!("peer {id}: iroh endpoint id: {e}"))?;
        let relays = if p.relays.is_empty() {
            own_relays.all()
        } else {
            nurvoice_net::relay::RelayPolicy::parse_urls(p.relays.iter().map(String::as_str)).map_err(|e| anyhow!("peer {id}: {e}"))?
        };
        let addr = nurvoice_net::iroh::EndpointAddr::from_parts(endpoint, relays.into_iter().map(nurvoice_net::iroh::TransportAddr::Relay));
        return Ok(Remote { route: nurvoice_net::client::Route::Iroh(addr), token: p.token.clone() });
    }
    let pin = match p.fingerprint.as_deref() {
        Some(f) => Some(nurvoice_proto::pairing::parse_hex32(f).ok_or_else(|| anyhow!("peer {}: bad fingerprint", p.url))?),
        None => None,
    };
    let route = nurvoice_net::client::TcpRoute::parse(&p.url, pin)?;
    Ok(Remote { route: nurvoice_net::client::Route::Tcp(route), token: p.token.clone() })
}

/// Drops the peers that stand for a device (or an iroh key) the list does
/// not have live with the full role, see [`nurvoice_node::DeviceBook::peer_syncs`].
fn retain_listed(peers: &mut Vec<PeerSettings>, book: &nurvoice_node::DeviceBook) {
    peers.retain(|p| peer_ident(p).is_none_or(|id| book.peer_syncs(id)));
}

/// Who a peer is on the device list: the device it was made for, else the
/// iroh endpoint id it is reached at (that is the device key).
fn peer_ident(p: &PeerSettings) -> Option<nurvoice_node::ListPeer> {
    use nurvoice_node::ListPeer;
    if let Some(d) = p.device {
        return Some(ListPeer::Device(d));
    }
    let id: nurvoice_net::iroh::EndpointId = p.iroh.as_deref()?.trim().parse().ok()?;
    Some(ListPeer::Key(*id.as_bytes()))
}

/// What the peer sync needs of the device list: the list, this node's key,
/// and who each peer is on it.
struct ListLink {
    book: Arc<nurvoice_node::DeviceBook>,
    key: Arc<nurvoice_proto::grant::SigningKey>,
    idents: Vec<Option<nurvoice_node::ListPeer>>,
}

impl ListLink {
    /// The device of the list that peer `i` stands for.
    fn device(&self, i: usize) -> Option<DeviceId> {
        self.idents.get(i).copied().flatten().and_then(|peer| self.book.peer_device(peer))
    }

    /// A peer that stands for a device or a listed key is synced with only
    /// while the list has it live with the full role.
    fn syncs_with(&self, i: usize) -> bool {
        match self.idents.get(i) {
            Some(Some(id)) => self.book.peer_syncs(*id),
            _ => true,
        }
    }

    async fn exchange(&self, i: usize, client: &nurvoice_net::client::Client, p: &Remote) -> Result<()> {
        crate::sync::exchange_devices(client, p, &self.book, &self.key, self.idents[i]).await
    }

    fn directions(&self, i: usize) -> crate::sync::Directions {
        crate::sync::Directions { give: self.book.may_receive(self.device(i)), take: self.book.receives() }
    }
}

/// Syncs with the configured peers after local changes: waits for a change,
/// lets `delay` pass so changes in a row go together, then one sync per
/// peer. At start once, for what changed while the daemon was off. A failed
/// round is tried once more after `retry`, then not until the next
/// change. After a good round a long poll waits at each peer for ops from
/// other devices (a phone that went through the swarm cache) and for a change
/// of the device list there, which start the next round; it ends when the peer
/// is gone and comes back with the next good round.
#[allow(clippy::too_many_arguments)]
async fn peer_sync(
    root: PathBuf,
    watch: Option<crate::archive::Watch>,
    peers: Vec<Remote>,
    (delay, retry): (Duration, Duration),
    p2p: Option<nurvoice_net::p2p::P2p>,
    on_remote: OnRemote,
    net: Arc<crate::netstate::NetBoard>,
    lists: Option<ListLink>,
) {
    let lists = lists.map(Arc::new);
    let archive = match Archive::open(&root) {
        Ok(a) => Arc::new(Mutex::new(a.watched(watch))),
        Err(e) => return log::error!("peer sync: {e:#}"),
    };
    let nudge = Arc::new(tokio::sync::Notify::new());
    net.set_nudge(nudge.clone());
    {
        let n = nudge.clone();
        archive.lock().unwrap_or_else(|p| p.into_inner()).on_local_change(Some(Arc::new(move || n.notify_one())));
    }
    let client = nurvoice_net::client::Client::new(p2p);
    let (rounds, _) = tokio::sync::watch::channel(0u64);
    let mut waiters: Vec<Option<tokio::task::JoinHandle<PollPace>>> = peers.iter().map(|_| None).collect();
    // after a failure: whether its one retry ran already
    let (mut failed, mut retried) = (false, false);
    // per peer: whether the last round failed, so a peer that stays away is reported once
    let mut down = vec![false; peers.len()];
    nudge.notify_one();
    loop {
        if failed && !retried {
            tokio::select! {
                _ = nudge.notified() => {}
                _ = tokio::time::sleep(retry) => retried = true,
            }
        } else {
            nudge.notified().await;
            retried = false;
        }
        tokio::time::sleep(delay).await;
        failed = false;
        net.set_syncing(true);
        for (i, (p, waiter)) in peers.iter().zip(waiters.iter_mut()).enumerate() {
            if let Some(l) = &lists {
                if !l.syncs_with(i) {
                    // removed from the list: no round, and no waiting there either
                    if let Some(w) = waiter.take() {
                        w.abort();
                    }
                    continue;
                }
                // the list goes first: a token from before the list is bound by it, and
                // removals and new devices travel the same way
                let exchange = l.exchange(i, &client, p).await;
                let device = l.device(i);
                if let Some(id) = device {
                    note_contact(l.book.contacts(), id, &exchange);
                }
                if l.book.removed_self() || !l.syncs_with(i) {
                    if let Some(w) = waiter.take() { w.abort(); }
                    continue;
                }
                if device.and_then(|id| l.book.live_record(&id)).is_some_and(|rec| !rec.has_archive()) {
                    // the list is all there is to exchange with it
                    if let Some(w) = waiter.take() { w.abort(); }
                    net.peer_round(i, device, &exchange);
                    if let Err(e) = &exchange {
                        report_down(&mut down[i], p, e);
                        failed = true;
                    } else if std::mem::take(&mut down[i]) {
                        log::info!("sync with {}: works again", p.route);
                    }
                    continue;
                }
                if let Err(e) = &exchange {
                    // an older peer has no list, and a dead one fails the round below
                    log::debug!("device list with {}: {e:#}", p.route);
                }
            }
            let r = match &lists {
                Some(l) => crate::sync::sync_within(&archive, &client, p, &|| l.directions(i)).await,
                None => crate::sync::sync_with(&archive, &client, p).await,
            };
            let device = lists.as_ref().and_then(|l| l.device(i));
            if let (Some(l), Some(id)) = (&lists, device) {
                note_contact(l.book.contacts(), id, &r);
            }
            net.peer_round(i, device, &r);
            match r {
                Ok(r) => {
                    let idle = r.sent_ops == 0 && r.received_ops == 0 && r.changes.is_empty() && r.blobs_up == 0 && r.blobs_down == 0;
                    let back = std::mem::take(&mut down[i]);
                    if back {
                        log::info!("sync with {}: works again", p.route);
                    }
                    log::log!(
                        if idle { log::Level::Debug } else { log::Level::Info },
                        "synced with {}: {} op(s) out, {} in, {} recording(s) changed, audio {} up {} down",
                        p.route,
                        r.sent_ops,
                        r.received_ops,
                        r.changes.len(),
                        r.blobs_up,
                        r.blobs_down
                    );
                    if !r.changes.is_empty() {
                        on_remote(&r.changes);
                    }
                    if lists.as_ref().is_some_and(|l| !l.syncs_with(i)) {
                        if let Some(w) = waiter.take() { w.abort(); }
                    } else if waiter.as_ref().is_none_or(|w| w.is_finished()) {
                        // a round for nothing, as the one waiting at another peer
                        // may start, is no reason to count from the start again
                        let pace = match waiter.take() {
                            Some(w) if idle && !back => w.await.unwrap_or_default(),
                            _ => PollPace::default(),
                        };
                        *waiter = Some(tokio::spawn(wait_at_peer(
                            pace,
                            archive.clone(),
                            client.clone(),
                            p.clone(),
                            nudge.clone(),
                            rounds.subscribe(),
                            lists.clone().map(|l| (l, i)),
                        )));
                    }
                }
                Err(e) => {
                    report_down(&mut down[i], p, &e);
                    failed = true;
                }
            }
        }
        net.set_syncing(false);
        rounds.send_modify(|n| *n += 1);
    }
}

/// A peer that is off or out of reach is normal: a warning when it drops
/// out, not at every retry.
fn report_down(down: &mut bool, p: &Remote, e: &anyhow::Error) {
    if std::mem::replace(down, true) {
        log::debug!("sync with {}: {e:#}", p.route);
    } else {
        log::warn!("sync with {}: {e:#}", p.route);
    }
}

/// An empty answer to the long poll sooner than this is a peer (or
/// something between) that does not hold the poll.
const QUICK_EMPTY: Duration = Duration::from_secs(PEER_WAIT_S as u64 / 2);
/// Rest after the first quick empty answer, doubling up to `MAX_REST`.
const FIRST_REST: Duration = Duration::from_secs(5);
const MAX_REST: Duration = Duration::from_secs(10 * 60);
/// Quick empty answers in a row before the waiting there ends.
const MAX_QUICK_EMPTY: u32 = 8;

/// The pace of the long poll at one peer, so a peer that answers at once
/// with nothing does not keep this one busy in a loop.
#[derive(Debug, Default)]
struct PollPace {
    quick_empty: u32,
}

impl PollPace {
    /// After an empty answer that took `took`: the rest before the next
    /// poll, or None to stop waiting at this peer.
    fn after_empty(&mut self, took: Duration) -> Option<Duration> {
        if took >= QUICK_EMPTY {
            self.quick_empty = 0;
            return Some(Duration::ZERO);
        }
        self.quick_empty += 1;
        if self.quick_empty > MAX_QUICK_EMPTY {
            return None;
        }
        Some(FIRST_REST.saturating_mul(1 << (self.quick_empty - 1)).min(MAX_REST))
    }
}

/// The long poll at one peer: asks it to answer once it holds ops this
/// archive lacks, then nudges a sync round and waits for it. An answer with
/// nothing before the time is up says that the device list there changed, or
/// comes from an older version, which holds no poll: only the list is fetched
/// then, and a change of it starts a round by itself. When the way to the peer
/// breaks off it is asked again a few times (`PollPace`): it may only have
/// restarted. Ends when it stays away or turns this device down, when a round
/// after a wake brought nothing (ops the archive cannot take would wake it
/// again at once), and after a run of answers that came back at once for
/// nothing. Answers with the pace it ended at.
async fn wait_at_peer(
    mut pace: PollPace,
    archive: Arc<Mutex<Archive>>,
    client: nurvoice_net::client::Client,
    peer: Remote,
    nudge: Arc<tokio::sync::Notify>,
    mut rounds: tokio::sync::watch::Receiver<u64>,
    list: Option<(Arc<ListLink>, usize)>,
) -> PollPace {
    let state = || crate::sync::on_archive(&archive, |a| a.version_vector().map(|v| (a.device(), v)));
    // the way broke off: what changed there meanwhile woke nobody
    let mut lost = false;
    loop {
        if list.as_ref().is_some_and(|(l, i)| !l.syncs_with(*i)) {
            return pace;
        }
        let (device, have) = match state().await {
            Ok(s) => s,
            Err(e) => {
                log::warn!("waiting at {}: {e:#}", peer.route);
                return pace;
            }
        };
        let asked = std::time::Instant::now();
        let open = list.as_ref().and_then(|(l, i)| Some(l.book.contacts().open(l.device(*i)?)));
        let listed = list.as_ref().map(|(l, _)| l.book.changes());
        let news = || listed.as_ref().is_some_and(|n| n.has_changed().unwrap_or(false));
        let wait_s = if lost { 0 } else { PEER_WAIT_S };
        let waited = crate::sync::wait_for_ops(&client, &peer, device, have.clone(), wait_s).await;
        match open {
            Some(open) if waited.as_ref().is_err_and(crate::sync::unreachable) => open.lost(),
            open => drop(open),
        }
        let took = asked.elapsed();
        rounds.mark_unchanged();
        let ops = match waited {
            Err(e) if crate::sync::unreachable(&e) => {
                lost = true;
                let Some(rest) = pace.after_empty(took) else {
                    log::debug!("no more waiting at {} until the next good sync: {e:#}", peer.route);
                    return pace;
                };
                // a round meanwhile may have found it again
                if matches!(tokio::time::timeout(rest.max(FIRST_REST), rounds.changed()).await, Ok(Err(_))) {
                    return pace;
                }
                continue;
            }
            Err(e) => {
                log::debug!("no more waiting at {} until the next good sync: {e:#}", peer.route);
                return pace;
            }
            Ok(ops) => ops,
        };
        // ops of this device itself: a round brought them there
        if ops && state().await.is_ok_and(|(_, now)| now != have) {
            continue;
        }
        let ops = ops && list.as_ref().is_none_or(|(l, _)| l.book.receives());
        let back = std::mem::take(&mut lost);
        if ops || back {
            nudge.notify_one();
            if rounds.changed().await.is_err() {
                return pace;
            }
            if news() || ops && !state().await.is_ok_and(|(_, now)| now == have) {
                pace = PollPace::default();
            } else if ops && !back {
                log::warn!("{} holds ops this archive cannot take; no more waiting there until the next change", peer.route);
                return pace;
            }
            // else the count goes on: something between may cut every held poll
            continue;
        }
        if took < Duration::from_secs(PEER_WAIT_S.into())
            && let Some((l, i)) = &list
            && let Err(e) = l.exchange(*i, &client, &peer).await
        {
            log::debug!("device list with {}: {e:#}", peer.route);
        }
        if news() {
            pace = PollPace::default();
            continue;
        }
        let Some(rest) = pace.after_empty(took) else {
            log::warn!(
                "{} keeps answering the long poll at once with nothing; no more waiting there until the next change",
                peer.route
            );
            return pace;
        };
        tokio::time::sleep(rest).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_node::{Audio, Progress};
    use nurvoice_proto::api::{JobClass, JobId, TranscriptionRequest};

    fn token_store() -> (tempfile::TempDir, PairedTokens) {
        let dir = tempfile::tempdir().unwrap();
        Archive::open(dir.path()).unwrap();
        let t = PairedTokens::open(dir.path()).unwrap();
        (dir, t)
    }

    #[test]
    fn a_pairing_code_is_redeemed_once_for_a_token() {
        let (_dir, t) = token_store();
        let now = unix_now();
        let code = t.offer_until("iphone", true, now + 600).unwrap();
        assert!(t.authenticate(&code).is_none(), "the code is no bearer token");
        assert!(t.list().unwrap().is_empty(), "nobody is paired before the code is redeemed");
        let (name, token) = t.redeem_at(&code, now).unwrap().expect("redeemed");
        assert_eq!(name, "iphone");
        assert_ne!(token, code);
        let c = t.authenticate(&token).expect("the token works");
        assert!(c.own && c.id == "iphone");
        assert!(t.authenticate(&code).is_none(), "not even after redeeming");
        assert_eq!(t.redeem_at(&code, now).unwrap(), None, "a second redemption is turned down");
        assert_eq!(t.redeem_at(&format!(" {code}\n"), now).unwrap(), None);
        assert!(t.authenticate(&token).is_some(), "a rejected repeat leaves the pairing alone");
    }

    #[test]
    fn a_lost_redeem_answer_is_recovered_by_the_same_attempt_only() {
        let (_dir, t) = token_store();
        let now = unix_now();
        let attempt = "a".repeat(32);
        let code = t.offer_until("iphone", true, now + 60).unwrap();
        let (_, lost) = t.redeem_attempt_at(&code, Some(&attempt), now).unwrap().expect("redeemed");
        // the answer never arrived; the client asks again
        let (name, token) = t.redeem_attempt_at(&code, Some(&attempt), now + 5).unwrap().expect("the same client again");
        assert_eq!(name, "iphone");
        assert!(t.authenticate(&lost).is_none(), "the lost token stops working");
        assert!(t.authenticate(&token).unwrap().own);
        // also after the code itself expired, within the repeat window
        assert!(t.redeem_attempt_at(&code, Some(&attempt), now + 120).unwrap().is_some());
        // someone else with the code: another attempt, none, or a short one
        assert_eq!(t.redeem_attempt_at(&code, Some(&"b".repeat(32)), now + 5).unwrap(), None);
        assert_eq!(t.redeem_attempt_at(&code, None, now + 5).unwrap(), None);
        assert_eq!(t.redeem_attempt_at(&code, Some("a"), now + 5).unwrap(), None);
        // the window ends
        assert_eq!(t.redeem_attempt_at(&code, Some(&attempt), now + REDEEM_REPEAT_SECS as i64 + 1).unwrap(), None);
        // unpairing ends it at once
        let code = t.offer_until("ipad", true, now + 60).unwrap();
        t.redeem_attempt_at(&code, Some(&attempt), now).unwrap().expect("redeemed");
        assert!(t.remove("ipad").unwrap());
        assert_eq!(t.redeem_attempt_at(&code, Some(&attempt), now + 1).unwrap(), None, "unpaired stays unpaired");
        assert!(t.list().unwrap().iter().all(|p| p.name != "ipad"));
    }

    #[test]
    fn a_repeat_never_brings_back_a_removed_or_replaced_pairing() {
        let (_dir, t) = token_store();
        let now = unix_now();
        let attempt = "c".repeat(32);
        // unpaired between the redeem and the repeat
        let code = t.offer_until("iphone", true, now + 60).unwrap();
        t.redeem_attempt_at(&code, Some(&attempt), now).unwrap().expect("redeemed");
        assert!(t.remove("iphone").unwrap());
        assert_eq!(t.redeem_attempt_at(&code, Some(&attempt), now + 1).unwrap(), None);
        assert!(t.list().unwrap().is_empty(), "the pairing stays removed");
        // removed after the redeem by a way that did not clear the repeat
        // (as when an unpairing fell between the redeem's commit and its
        // entry): the pairing it would replace is gone, so nothing comes back
        let code = t.offer_until("ipad", true, now + 60).unwrap();
        t.redeem_attempt_at(&code, Some(&attempt), now).unwrap().expect("redeemed");
        t.db().execute("DELETE FROM paired_clients WHERE name = 'ipad'", []).unwrap();
        assert_eq!(t.redeem_attempt_at(&code, Some(&attempt), now + 1).unwrap(), None);
        assert!(t.list().unwrap().is_empty(), "removed stays removed");
        // replaced by another pairing of the name: the repeat leaves it alone
        let code = t.offer_until("watch", true, now + 60).unwrap();
        t.redeem_attempt_at(&code, Some(&attempt), now).unwrap().expect("redeemed");
        let newer = t.add("watch", true, None).unwrap();
        assert_eq!(t.redeem_attempt_at(&code, Some(&attempt), now + 1).unwrap(), None);
        assert!(t.authenticate(&newer).is_some(), "the newer pairing keeps working");
    }

    #[test]
    fn an_unpairing_racing_a_repeat_always_ends_unpaired() {
        let (_dir, t) = token_store();
        let t = Arc::new(t);
        let now = unix_now();
        let attempt = "d".repeat(32);
        for _ in 0..50 {
            let code = t.offer_until("iphone", true, now + 60).unwrap();
            t.redeem_attempt_at(&code, Some(&attempt), now).unwrap().expect("redeemed");
            let repeat = {
                let (t, code, attempt) = (t.clone(), code.clone(), attempt.clone());
                std::thread::spawn(move || t.redeem_attempt_at(&code, Some(&attempt), now + 1).unwrap())
            };
            t.remove("iphone").unwrap();
            let _ = repeat.join().unwrap();
            assert!(t.list().unwrap().is_empty(), "a repeat undid the unpairing");
        }
    }

    /// A proof of `seed`'s device key for `code` at `issuer`, and what a
    /// list that has `listed` (device ids with their keys) says of it.
    fn proved(
        t: &PairedTokens,
        (code, attempt): (&str, Option<&str>),
        seed: u8,
        issuer: DeviceId,
        known: Option<(bool, [u8; 32])>,
        now: i64,
    ) -> Option<(String, String, Option<DeviceId>)> {
        let key = nurvoice_proto::grant::SigningKey::from_bytes(&[seed; 32]);
        let proof = RedeemProof::sign(&key, DeviceId::from_bytes([seed; 16]), issuer, code);
        let live = |_: &DeviceId| false;
        let free = |_: &DeviceId, k: &[u8; 32]| known.is_none_or(|(live, key)| live && key == *k);
        let bind = Bind { proof: &proof, issuer, live: &live, free: &free };
        t.redeem_proved_at(code, attempt, Some(&bind), now).unwrap()
    }

    #[test]
    fn an_own_code_redeemed_with_a_proof_binds_the_token_to_the_phone() {
        let (_dir, t) = token_store();
        let now = unix_now();
        let issuer = DeviceId::from_bytes([1; 16]);
        let phone = DeviceId::from_bytes([5; 16]);
        let phone_key = nurvoice_proto::grant::SigningKey::from_bytes(&[5; 32]).verifying_key().to_bytes();

        // a proof for another code, or by a key that does not match, leaves the code good
        let code = t.offer_until("iphone", true, now + 600).unwrap();
        let other = RedeemProof::sign(&nurvoice_proto::grant::SigningKey::from_bytes(&[5; 32]), phone, issuer, "another code");
        let (live, free) = (|_: &DeviceId| false, |_: &DeviceId, _: &[u8; 32]| true);
        let bad = Bind { proof: &other, issuer, live: &live, free: &free };
        assert_eq!(t.redeem_proved_at(&code, None, Some(&bad), now).unwrap(), None);

        // a good one: an app token with the phone's device id
        let attempt = "a".repeat(32);
        let (name, token, device) = proved(&t, (&code, Some(&attempt)), 5, issuer, None, now).expect("redeemed");
        assert_eq!((name.as_str(), device), ("iphone", Some(phone)));
        let c = t.authenticate(&token).unwrap();
        assert_eq!((c.device, c.kind, c.own), (Some(phone), PairKind::App, true));

        // the answer got lost: the repeat gets a token for the same device
        let (_, again, device) = proved(&t, (&code, Some(&attempt)), 5, issuer, None, now + 5).expect("the same client again");
        assert_eq!(device, Some(phone));
        assert!(t.authenticate(&token).is_none());
        assert_eq!(t.authenticate(&again).unwrap().device, Some(phone));

        // a wrong or removed key does not fall back to an unbound token
        let code = t.offer_until("ipad", true, now + 600).unwrap();
        assert!(proved(&t, (&code, None), 6, issuer, Some((true, phone_key)), now).is_none());
        assert!(proved(&t, (&code, None), 5, issuer, Some((false, phone_key)), now).is_none());
        let (_, legacy) = t.redeem_at(&code, now).unwrap().unwrap();
        assert_eq!(t.authenticate(&legacy).unwrap().device, None);

        // a foreign client (a tester) is never bound, whatever it proves
        let code = t.offer_until("tester", false, now + 600).unwrap();
        let (_, token, device) = proved(&t, (&code, None), 7, issuer, None, now).expect("redeemed");
        assert_eq!(device, None);
        let c = t.authenticate(&token).unwrap();
        assert!(!c.own && c.device.is_none());
    }

    #[test]
    fn an_expired_pairing_code_is_turned_down_and_gone() {
        let (_dir, t) = token_store();
        let now = unix_now();
        let code = t.offer_until("iphone", true, now + 600).unwrap();
        assert_eq!(t.redeem_at(&code, now + 600).unwrap(), None, "expired at the second it ends");
        assert_eq!(t.redeem_at(&code, now).unwrap(), None, "and deleted on the way");
        let (code, expires_at) = t.offer("ipad", false, Duration::from_secs(120)).unwrap();
        assert!((now + 119..=now + 121).contains(&expires_at), "{expires_at}");
        assert_eq!(t.redeem_at(&code, expires_at + 1).unwrap(), None);
        assert!(t.list().unwrap().is_empty());
        assert_eq!(t.redeem_at("unknown", now).unwrap(), None);
    }

    /// The old revoke also took every unbound token that carried the name
    /// of the entry, and a name is chosen by whoever pairs.
    #[test]
    fn removing_a_device_never_strikes_a_token_by_its_name_and_ends_it_as_a_sync_peer() {
        use nurvoice_node::Introductions;
        let (dir, t) = token_store();
        let victim = DeviceId::from_bytes([5; 16]);
        let bound = t.add("tablet", true, Some(victim)).unwrap();
        // a token without a device whose name the attacker chose to be the one on the list
        let by_name = t.add("dev5 05050505", true, None).unwrap();
        let peer = PeerSettings { iroh: Some("x".into()), token: "t".into(), ..Default::default() };
        store_linked_peer(dir.path(), victim, &peer).unwrap();
        store_linked_peer(dir.path(), DeviceId::from_bytes([6; 16]), &peer).unwrap();
        assert_eq!(linked_peers(dir.path()).unwrap().len(), 2);

        assert_eq!(t.revoke(victim).unwrap(), 1);
        assert!(t.authenticate(&bound).is_none(), "the bound token is struck");
        assert!(t.authenticate(&by_name).is_some(), "a name strikes nothing");
        let left = linked_peers(dir.path()).unwrap();
        assert_eq!(left.len(), 1, "the removed device is no sync peer any more");
        assert_eq!(left[0].device, Some(DeviceId::from_bytes([6; 16])), "the row's key is the device");
    }

    #[test]
    fn a_pairing_is_an_app_unless_a_device_binds_it_and_unpair_ends_an_unbound_one() {
        use nurvoice_node::Introductions;
        let (_dir, t) = token_store();
        let phone = t.add("iphone", true, None).unwrap();
        let desk = t.add("desk", true, Some(DeviceId::from_bytes([5; 16]))).unwrap();
        let old = t.add("old", true, None).unwrap();
        assert_eq!(t.authenticate(&phone).unwrap().kind, PairKind::App);
        assert_eq!(t.authenticate(&desk).unwrap().kind, PairKind::Desktop);
        assert_eq!(t.authenticate(&old).unwrap().kind, PairKind::App);
        // binding makes it a desktop
        t.bind_device("old", DeviceId::from_bytes([6; 16])).unwrap();
        let c = t.authenticate(&old).unwrap();
        assert_eq!((c.kind, c.device), (PairKind::Desktop, Some(DeviceId::from_bytes([6; 16]))));
        // a code bound to a device gives a desktop, a plain code an app
        let now = unix_now();
        let code = t.offer_until("ipad", true, now + 60).unwrap();
        let (_, tok) = t.redeem_at(&code, now).unwrap().unwrap();
        assert_eq!(t.authenticate(&tok).unwrap().kind, PairKind::App);
        // an unbound token is ended by its client id
        assert!(t.remove("iphone").unwrap());
        assert!(t.authenticate(&phone).is_none());
    }

    #[test]
    fn rows_from_before_the_kind_column_are_apps() {
        let dir = tempfile::tempdir().unwrap();
        Archive::open(dir.path()).unwrap();
        {
            let db = Connection::open(dir.path().join("nurvoice.db")).unwrap();
            // a row as it was written before migration 14 (no kind given)
            db.execute(
                "INSERT INTO paired_clients (token_sha256, name, own, device, created_at) VALUES (?1, 'legacy', 1, NULL, 1)",
                [BlobHash::of(b"tok").to_string()],
            )
            .unwrap();
        }
        let t = PairedTokens::open(dir.path()).unwrap();
        assert_eq!(t.authenticate("tok").unwrap().kind, PairKind::App);
    }

    fn listed(key: [u8; 32], ticket: &PairingTicket) -> nurvoice_proto::devices::DeviceRecord {
        let k = nurvoice_proto::grant::SigningKey::from_bytes(&key);
        let mut l = nurvoice_proto::devices::DeviceList::new();
        let d = NewDevice { id: ticket.device, key: k.verifying_key().to_bytes(), name: "a".into(), role: DeviceRole::Full, ticket: ticket.encode() };
        l.announce_self(d, &k, 1).unwrap();
        l.get(&ticket.device).unwrap().clone()
    }

    fn ticket_with(device: DeviceId, iroh: Option<[u8; 32]>) -> PairingTicket {
        PairingTicket {
            device,
            name: "a".into(),
            roles: nurvoice_proto::api::Roles::COLLECTION | nurvoice_proto::api::Roles::COMPUTE,
            addrs: vec!["http://list.example:1".into()],
            token: String::new(),
            pairing_code: None,
            tls_sha256: Some([4; 32]),
            iroh: iroh.map(|endpoint_id| nurvoice_proto::pairing::IrohAddr { endpoint_id, relays: vec![] }),
            device_key: None,
            bridge_key: None,
            connect_url: None,
        }
    }

    #[test]
    fn the_ticket_of_an_introduction_is_the_list_entry_with_the_code_and_only_iroh_at_its_key() {
        let issuer = DeviceId::from_bytes([1; 16]);
        let key = nurvoice_proto::grant::SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes();
        let rec = listed([3; 32], &ticket_with(issuer, Some(key)));
        let t = issuer_ticket(&rec, "the-code").unwrap();
        assert_eq!(t.pairing_code.as_deref(), Some("the-code"));
        assert!(t.addrs.is_empty() && t.tls_sha256.is_none(), "no URL and no pin from an entry anyone may write");
        assert_eq!(t.iroh.unwrap().endpoint_id, key);
        // the entry names no iroh route, or one at another key: nothing is tried
        for iroh in [None, Some([9; 32])] {
            let rec = listed([3; 32], &ticket_with(issuer, iroh));
            assert!(issuer_ticket(&rec, "c").is_err(), "{iroh:?}");
        }
        // an entry that carries the ticket of another device
        let mut rec = listed([3; 32], &ticket_with(issuer, Some(key)));
        rec.id = DeviceId::from_bytes([2; 16]);
        assert!(issuer_ticket(&rec, "c").is_err());
    }

    #[test]
    fn a_route_shows_the_key_only_when_it_is_iroh_at_that_endpoint() {
        let key = nurvoice_proto::grant::SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes();
        let id = nurvoice_net::iroh::EndpointId::from_bytes(&key).unwrap().to_string();
        let iroh = |i: &str| PeerSettings { iroh: Some(i.into()), ..Default::default() };
        assert!(route_is_key(&iroh(&id), &key));
        assert!(!route_is_key(&iroh(&id), &[7; 32]), "another key");
        assert!(!route_is_key(&PeerSettings { url: "https://x".into(), fingerprint: Some("00".repeat(32)), ..Default::default() }, &key), "a pinned URL proves no key");
    }

    #[test]
    fn a_peer_made_for_a_device_is_synced_with_only_while_the_list_has_it_live() {
        use nurvoice_node::{DeviceBook, ListPeer, MemoryRows};
        struct NoTokens;
        impl nurvoice_node::Introductions for NoTokens {
            fn offer_bound(&self, _: &str, _: DeviceId, _: [u8; 32], _: Duration) -> Result<String, String> {
                Ok(String::new())
            }
            fn revoke(&self, _: DeviceId) -> Result<usize, String> {
                Ok(0)
            }
            fn bind_device(&self, _: &str, _: DeviceId) -> Result<(), String> {
                Ok(())
            }
        }
        let me = DeviceId::from_bytes([1; 16]);
        let key = Arc::new(nurvoice_proto::grant::SigningKey::from_bytes(&[1; 32]));
        let book = Arc::new(DeviceBook::open(me, key.clone(), Arc::new(MemoryRows::default()), Arc::new(NoTokens)).unwrap());
        book.announce_self(NewDevice { id: me, key: key.verifying_key().to_bytes(), name: "me".into(), role: DeviceRole::Full, ticket: String::new() }, &key, 1).unwrap();
        let (b, c) = (DeviceId::from_bytes([2; 16]), DeviceId::from_bytes([3; 16]));
        for d in [b, c] {
            let k = nurvoice_proto::grant::SigningKey::from_bytes(&[d.as_bytes()[0]; 32]);
            book.announce(NewDevice { id: d, key: k.verifying_key().to_bytes(), name: "x".into(), role: DeviceRole::Full, ticket: String::new() }, 1).unwrap();
        }
        let link = ListLink { book: book.clone(), key: key.clone(), idents: vec![Some(ListPeer::Device(b)), Some(ListPeer::Device(c)), None] };
        assert!(link.syncs_with(0) && link.syncs_with(1) && link.syncs_with(2));
        book.remove(c, &key, 5).unwrap();
        assert!(link.syncs_with(0) && !link.syncs_with(1), "a removed device is skipped before the next round");
        assert!(link.syncs_with(2), "a peer of the configuration that names no device is not the list's business");
        // at start: the same rule
        let mut peers = vec![
            PeerSettings { device: Some(b), url: "http://b".into(), ..Default::default() },
            PeerSettings { device: Some(c), url: "http://c".into(), ..Default::default() },
            PeerSettings { url: "http://d".into(), ..Default::default() },
        ];
        retain_listed(&mut peers, &book);
        assert_eq!(peers.iter().map(|p| p.url.as_str()).collect::<Vec<_>>(), ["http://b", "http://d"]);
    }

    #[test]
    fn a_peer_known_by_its_key_is_skipped_once_its_entry_is_removed_or_compute_only() {
        use nurvoice_node::{DeviceBook, ListPeer, MemoryRows};
        struct NoTokens;
        impl nurvoice_node::Introductions for NoTokens {
            fn offer_bound(&self, _: &str, _: DeviceId, _: [u8; 32], _: Duration) -> Result<String, String> {
                Ok(String::new())
            }
            fn revoke(&self, _: DeviceId) -> Result<usize, String> {
                Ok(0)
            }
            fn bind_device(&self, _: &str, _: DeviceId) -> Result<(), String> {
                Ok(())
            }
        }
        let me = DeviceId::from_bytes([1; 16]);
        let sk = |n: u8| nurvoice_proto::grant::SigningKey::from_bytes(&[n; 32]);
        let book = Arc::new(DeviceBook::open(me, Arc::new(sk(1)), Arc::new(MemoryRows::default()), Arc::new(NoTokens)).unwrap());
        book.announce_self(NewDevice { id: me, key: sk(1).verifying_key().to_bytes(), name: "me".into(), role: DeviceRole::Full, ticket: String::new() }, &sk(1), 1).unwrap();
        let (b, c, cpu) = (DeviceId::from_bytes([2; 16]), DeviceId::from_bytes([3; 16]), DeviceId::from_bytes([4; 16]));
        for (d, role) in [(b, DeviceRole::Full), (c, DeviceRole::Full), (cpu, DeviceRole::ComputeOnly)] {
            let k = sk(d.as_bytes()[0]).verifying_key().to_bytes();
            book.announce(NewDevice { id: d, key: k, name: "x".into(), role, ticket: String::new() }, 1).unwrap();
        }
        let key_of = |n: u8| ListPeer::Key(sk(n).verifying_key().to_bytes());
        let link = ListLink {
            book: book.clone(),
            key: Arc::new(sk(1)),
            idents: vec![Some(key_of(2)), Some(key_of(3)), Some(key_of(4)), Some(key_of(77))],
        };
        // live full entry: yes; compute-only entry: no; a key the list never heard of: the configuration's business
        assert!(link.syncs_with(0) && link.syncs_with(1) && !link.syncs_with(2) && link.syncs_with(3));
        book.remove(c, &sk(1), 5).unwrap();
        assert!(link.syncs_with(0) && !link.syncs_with(1), "a removed entry stops the peer reached by its key");
        assert!(link.syncs_with(3));
        assert!(!book.peer_listed(key_of(3)) && book.peer_listed(key_of(77)));
    }

    #[test]
    fn a_new_ticket_voids_the_unredeemed_one_and_redeeming_replaces_the_pairing() {
        let (_dir, t) = token_store();
        let now = unix_now();
        let old_token = t.add("iphone", true, None).unwrap();
        let first = t.offer_until("iphone", false, now + 600).unwrap();
        let other = t.offer_until("ipad", true, now + 600).unwrap();
        let second = t.offer_until("iphone", false, now + 600).unwrap();
        assert!(t.authenticate(&old_token).is_some(), "a ticket alone changes nothing");
        assert_eq!(t.redeem_at(&first, now).unwrap(), None, "voided by the newer ticket");
        let (_, token) = t.redeem_at(&second, now).unwrap().expect("the newer ticket works");
        assert!(t.authenticate(&old_token).is_none(), "the earlier pairing of the name is replaced");
        assert!(!t.authenticate(&token).unwrap().own, "as a foreign service, as the ticket said");
        assert!(t.redeem_at(&other, now).unwrap().is_some(), "another name's ticket is untouched");
        let unredeemed = t.offer_until("watch", true, now + 600).unwrap();
        assert!(t.remove("watch").unwrap(), "unpairing drops a ticket not redeemed yet");
        assert_eq!(t.redeem_at(&unredeemed, now).unwrap(), None);
    }

    #[test]
    fn a_dictation_without_token_is_local_only_over_the_unix_socket() {
        let lo: SocketAddr = "127.0.0.1:7472".parse().unwrap();
        assert_eq!(dictation_peer(Some(&nurvoice_net::Peer::Unix)), Peer::local());
        for p in [nurvoice_net::Peer::Tcp(lo), nurvoice_net::Peer::Tls(lo)] {
            assert!(!dictation_peer(Some(&p)).local, "{p:?}");
        }
        assert!(!dictation_peer(None).local);
    }

    #[test]
    fn a_peer_is_reached_by_url_or_by_iroh_id() {
        use nurvoice_net::client::Route;
        let own = relay_policy(&["https://relay.example.org".into()], true).unwrap();
        assert_eq!(own.all().len(), 5, "the own relay and the public ones as fallback");
        assert_eq!(relay_policy(&["https://relay.example.org".into()], false).unwrap().all().len(), 1, "only the own relay");
        let id = nurvoice_net::iroh::SecretKey::generate().public();
        let peer = |url: &str, iroh: Option<String>, relays: Vec<String>| PeerSettings { url: url.into(), iroh, relays, token: "t".into(), ..Default::default() };

        let Route::Iroh(addr) = remote_of(&peer("", Some(id.to_string()), vec![]), &own).unwrap().route else { panic!("not iroh") };
        assert_eq!(addr.id, id);
        // the address keeps its relays as a set, so their order is iroh's
        let mut want = own.all();
        want.sort();
        assert_eq!(addr.relay_urls().cloned().collect::<Vec<_>>(), want, "this node's relays when the peer names none");
        let Route::Iroh(addr) = remote_of(&peer("", Some(id.to_string()), vec!["https://other.example.org".into()]), &own).unwrap().route else {
            panic!("not iroh")
        };
        assert_eq!(addr.relay_urls().map(|u| u.to_string()).collect::<Vec<_>>(), ["https://other.example.org/"]);
        assert!(remote_of(&peer("http://127.0.0.1:1", Some(id.to_string()), vec![]), &own).is_err(), "one way per peer");
        assert!(remote_of(&peer("", Some("not-a-key".into()), vec![]), &own).is_err());
        assert!(matches!(remote_of(&peer("http://127.0.0.1:1", None, vec![]), &own).unwrap().route, Route::Tcp(_)));
    }

    #[test]
    fn a_peer_that_answers_the_long_poll_at_once_is_slowed_then_left() {
        let mut pace = PollPace::default();
        assert_eq!(pace.after_empty(QUICK_EMPTY), Some(Duration::ZERO), "a held poll that ran out");
        let rests: Vec<_> = (0..MAX_QUICK_EMPTY).map(|_| pace.after_empty(Duration::from_millis(5)).unwrap()).collect();
        assert_eq!(rests[0], FIRST_REST);
        assert!(rests.windows(2).all(|w| w[1] >= w[0] && w[1] <= MAX_REST), "{rests:?}");
        assert_eq!(*rests.last().unwrap(), MAX_REST);
        assert_eq!(pace.after_empty(Duration::from_millis(5)), None, "no endless loop");
        // a poll that was held again resets the count
        let mut pace = PollPace { quick_empty: 5 };
        assert_eq!(pace.after_empty(QUICK_EMPTY * 2), Some(Duration::ZERO));
        assert_eq!(pace.after_empty(Duration::ZERO), Some(FIRST_REST));
    }

    fn job(id: JobId, client: Option<ClientInfo>, archive: bool, recording: Option<Uid>) -> TranscribeJob {
        let wav = crate::audio_in::wav_bytes(&[0.1; 1600]).unwrap();
        TranscribeJob {
            id,
            batch: 1,
            class: JobClass::Own,
            request: TranscriptionRequest { archive, recording, job_id: Some(id), ..Default::default() },
            audio: Audio::new(Bytes::from(wav), None, Some("audio/wav".into())),
            source: Some("phone".into()),
            progress: Progress::default(),
            client,
            meter: None,
        }
    }

    fn said(text: &str) -> TranscriptionVerbose {
        let t = Transcript { text: text.into(), segments: vec![], elapsed: Duration::ZERO };
        verbose(&t, "de", 0.1, "fake")
    }

    #[tokio::test]
    async fn both_purge_paths_invalidate_the_live_job_cache() {
        use nurvoice_node::{Caller, Submission};
        struct Engine;
        impl Transcriber for Engine {
            fn transcribe<'a>(&'a self, _: &'a TranscribeJob, _: CancelToken) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
                Box::pin(async { Ok(said("sample")) })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let a = Archive::open(dir.path()).unwrap();
        let node = Node::builder(NodeConfig::new(a.device(), "test", Roles::COMPUTE))
            .archive(Arc::new(ArchiveStore::new(a.reopen().unwrap(), None)))
            .transcriber(Arc::new(Engine)).build();
        for remote in [false, true] {
            let j = job(JobId::new(), None, true, None);
            let (queued, _) = node.submit(Submission::from_caller(&Caller::Local, j.request, j.audio)).unwrap();
            let done = node.wait(&queued.id).await.unwrap();
            let uid = done.recording.unwrap();
            assert!(!node.job(&done.id).unwrap().timeline.is_empty());
            if remote {
                let mut peer = nurvoice_sync::Replica::open(nurvoice_sync::MemoryStore::new()).unwrap();
                peer.purge(uid, nurvoice_sync::now_ms()).unwrap();
                let (ops, _) = peer.ops_since(&a.version_vector().unwrap(), None).unwrap();
                let changed = crate::sync::lock(&a.replica).receive(ops, nurvoice_sync::now_ms()).unwrap().changed;
                a.apply_remote(changed).unwrap();
            } else {
                Archive::open(dir.path()).unwrap().purge(a.id_of(uid).unwrap().unwrap()).unwrap();
            }
            assert!(a.id_of(uid).unwrap().is_none());
            assert_eq!(node.job(&done.id).unwrap_err().code, ErrorCode::NotFound);
        }
    }

    #[tokio::test]
    async fn the_own_vocabulary_is_not_used_for_guests() {
        #[derive(Default)]
        struct Asked(std::sync::Mutex<Vec<Option<String>>>);
        impl Daemon for Asked {
            fn transcribe(&self, work: NodeWork) {
                self.0.lock().unwrap().push(work.params.initial_prompt);
                let _ = work.reply.send(Ok(Transcript { text: "x".into(), segments: vec![], elapsed: Duration::ZERO }));
            }
            fn cancel(&self, _: u64) {}
            fn dictation(&self, _: Vec<f32>, _: Option<String>, _: mpsc::Sender<Result<String, String>>) {}
            fn synced(&self, _: Vec<RemoteChange>) {}
            fn engine_state(&self) -> EngineState { EngineState::default() }
        }
        let asked = Arc::new(Asked::default());
        let params = AsrParams { initial_prompt: Some("Kranich.".into()), ..AsrParams::default() };
        let engine = DaemonEngine::new(asked.clone(), params, "fake".into(), Default::default());
        for (client, prompt) in [(None, None), (Some(ClientInfo::own("iphone")), None), (Some(ClientInfo::foreign("n8n")), None), (Some(ClientInfo::foreign("n8n")), Some("Storch"))] {
            let mut j = job(JobId::new(), client, false, None);
            j.request.prompt = prompt.map(str::to_string);
            engine.transcribe(&j, CancelToken::new()).await.unwrap();
        }
        let own = Some("Kranich.".to_string());
        assert_eq!(*asked.0.lock().unwrap(), [own.clone(), own, None, Some("Storch".into())]);
    }

    #[tokio::test]
    async fn a_foreign_client_files_only_under_its_own_name() {
        let dir = std::env::temp_dir().join(format!("nurvoice-node-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ArchiveStore::new(Archive::open(&dir).unwrap(), None);
        let id = JobId::new();
        let own = job(id, Some(ClientInfo::own("iphone")), true, None);
        let mine = store.store(ArchiveItem { job: &own, result: &said("meins") }).await.unwrap().unwrap();

        // the same job id from a foreign service: a recording of its own
        let n8n = ClientInfo::foreign("n8n");
        let foreign = job(id, Some(n8n.clone()), true, None);
        let theirs = store.store(ArchiveItem { job: &foreign, result: &said("fremd") }).await.unwrap().unwrap();
        assert_ne!(theirs, mine, "a chosen job id does not reach another recording");
        // the local user (no client) files like the own devices
        let local = job(JobId::new(), None, true, None);
        assert!(store.store(ArchiveItem { job: &local, result: &said("lokal") }).await.unwrap().is_some());

        // nothing goes onto a recording of the user
        let onto = job(JobId::new(), Some(n8n), false, Some(mine));
        let e = store.store(ArchiveItem { job: &onto, result: &said("angehängt") }).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
        let own_onto = job(JobId::new(), Some(ClientInfo::own("laptop")), false, Some(mine));
        assert_eq!(store.store(ArchiveItem { job: &own_onto, result: &said("zweite") }).await.unwrap(), Some(mine));

        let a = Archive::open(&dir).unwrap();
        let rows = a.list(10).unwrap();
        let row = |uid: Uid| rows.iter().find(|r| r.uid.as_deref() == Some(uid.to_string().as_str())).unwrap().clone();
        assert_eq!(row(theirs).tags, vec!["n8n".to_string()], "tagged with its id, not the source it named");
        assert_eq!(a.transcripts(row(mine).id).unwrap().len(), 2, "meins and zweite, not angehängt");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_archive_takes_the_engines_samples_instead_of_decoding_again() {
        let dir = std::env::temp_dir().join(format!("nurvoice-node-decoded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ArchiveStore::new(Archive::open(&dir).unwrap(), None);
        let mut j = job(JobId::new(), None, true, None);
        // bytes no decoder reads: only the samples the engine left can be filed
        j.audio = Audio::new(Bytes::from_static(b"not audio at all"), None, None);
        assert!(store.store(ArchiveItem { job: &j, result: &said("x") }).await.is_err());
        j.audio.keep_decoded(vec![0.1f32; 1600].into());
        assert!(store.store(ArchiveItem { job: &j, result: &said("x") }).await.unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
