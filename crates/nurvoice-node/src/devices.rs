//! The device list at a node: `POST /v1/devices` (list exchange) and
//! `POST /v1/pair/introduce` (a one-time code for another listed device).
//! The rules and the merge are in [`nurvoice_proto::devices`]; this is where
//! they meet tokens:
//!
//! - Only the user's own devices (tokens with `own`) take part, and a device
//!   the list marks removed or compute-only does not, even with a token.
//! - A tombstone that arrives (or is written here) strikes the token of the
//!   removed device at once ([`Introductions::revoke`]).
//! - An introduction code is issued only for a device that is on the list
//!   and not removed, bound to that device's key (rules a and b); redeeming
//!   checks the list again (rule c, [`DeviceBook::may_redeem`]).
//! - Migration: a device paired before the list existed binds its token at
//!   its next contact with a [`BindProof`] signed by its device key. Only an
//!   own token may: it binds to a device the list has not seen (this node
//!   takes the device in and countersigns it, [`DeviceBook::exchange`]) or to
//!   a live entry with that key. A foreign token never binds. A token without
//!   a device id may not use the list or an introduction once a list exists,
//!   may sync only when it is of the kind [`PairKind::App`], and is never
//!   found by a name when a device is removed.
//! - A new entry reaches the list only by a scan or a pairing at a member,
//!   which countersigns it ([`nurvoice_proto::devices::Admission`]). An entry
//!   that only [`DeviceBook::meet`] took from a peer is known but not listed:
//!   no code is redeemed for it and no job goes there until a member
//!   countersigned it; it is still synced with and its answers to a list
//!   message are read, which is how the countersignature reaches this node.
//! - Pairing two PCs over the LAN/TCP only does not list either of them for
//!   the other: only a transport that proves the key (iroh) lets
//!   [`DeviceBook::meet`] take the peer's entry, and even that stays "known".
//! - What a peer answers is taken only from a peer this node knows as an
//!   own device of the list ([`ListPeer`]); see [`DeviceBook::absorb`].

use std::sync::Mutex;
use std::time::Duration;

use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::devices::{
    BindProof, DeviceList, DeviceRecord, DeviceRole, DevicesMessage, IntroduceAnswer, NewDevice, RuleError, WriteError,
};
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::swarm;
use nurvoice_proto::sync::DeviceId;
use std::sync::Arc;

use crate::auth::{ClientInfo, PairKind};
use crate::contacts::Contacts;

/// How long an introduction code works.
pub const INTRODUCE_VALID: Duration = Duration::from_secs(10 * 60);

/// Where the list is kept between runs.
pub trait DeviceRows: Send + Sync + 'static {
    fn load(&self) -> Result<Vec<DeviceRecord>, String>;
    fn save(&self, records: &[DeviceRecord]) -> Result<(), String>;
}

/// What the list needs of the token table.
pub trait Introductions: Send + Sync + 'static {
    /// Whether the token of `client` counts as a pairing for the list; not
    /// every API token does.
    fn allows_list(&self, _client: &ClientInfo) -> bool {
        true
    }

    /// A one-time code for the device `target` (whose key is `key`), good
    /// for `valid_for`, to be redeemed under the client name `name` with a
    /// proof of that key.
    fn offer_bound(
        &self,
        name: &str,
        target: DeviceId,
        key: [u8; 32],
        valid_for: Duration,
    ) -> Result<String, String>;

    /// Ends every pairing bound to the device `device` and every code bound
    /// to it, and stops syncing with it. Never by a name: a name is chosen
    /// by whoever pairs.
    fn revoke(&self, device: DeviceId) -> Result<usize, String>;

    /// Binds the token of client `client` to `device` when it has none yet;
    /// a bound token is a desktop ([`PairKind::Desktop`]).
    fn bind_device(&self, client: &str, device: DeviceId) -> Result<(), String>;

    /// The devices this node holds a bound token of (every pairing bound to a
    /// device id).
    fn bound_devices(&self) -> Result<Vec<DeviceId>, String> {
        Ok(Vec::new())
    }
}

/// Who answered a list message of this node: the device this node expects
/// there. It decides whether the answer is taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListPeer {
    /// A peer paired for a device id (a linked or configured peer).
    Device(DeviceId),
    /// A peer reached over iroh: the endpoint id is the device key.
    Key([u8; 32]),
}

/// [`DeviceRows`] in memory.
#[derive(Default)]
pub struct MemoryRows(Mutex<Vec<DeviceRecord>>);

impl DeviceRows for MemoryRows {
    fn load(&self) -> Result<Vec<DeviceRecord>, String> {
        Ok(self.0.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }
    fn save(&self, records: &[DeviceRecord]) -> Result<(), String> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = records.to_vec();
        Ok(())
    }
}

/// The node's copy of the device list.
pub struct DeviceBook {
    contacts: Arc<Contacts>,
    /// Counts the changes of the list.
    changes: tokio::sync::watch::Sender<u64>,
    /// The count each device was given the list at, or told that there is a
    /// newer one ([`Self::news_for`]).
    told: Mutex<std::collections::HashMap<DeviceId, u64>>,
    // Removed devices whose tokens could not be struck yet; the next change
    // tries again. The removal itself is stored and already counts.
    cleanup: Mutex<std::collections::BTreeSet<DeviceId>>,
    me: DeviceId,
    /// This node's device key: it countersigns the devices it takes in.
    key: Arc<SigningKey>,
    list: Mutex<DeviceList>,
    rows: Arc<dyn DeviceRows>,
    tokens: Arc<dyn Introductions>,
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    log::warn!("device list: {e}");
    ApiError::new(ErrorCode::Internal, "the device list failed")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn short(id: &DeviceId) -> String {
    id.to_string().chars().take(8).collect()
}

/// The client name an introduced device gets at the issuer: the list's name
/// plus a piece of its id, so a name taken by another device is never
/// replaced.
pub fn introduced_name(rec: &DeviceRecord) -> String {
    format!("{} {}", rec.body.name, short(&rec.id))
}

/// A pairing that is not visible yet. The caller stores the records in one
/// transaction with the token or the way to the issuer.
pub struct Enrollment<'a> {
    book: &'a DeviceBook,
    next: DeviceList,
}

impl Enrollment<'_> {
    /// Whether this node itself is on the list and not removed.
    pub fn active(&self) -> bool { self.next.live(&self.book.me).is_some() }

    /// Whether `id` is live with `key`.
    pub fn matches(&self, id: DeviceId, key: [u8;32]) -> bool {
        self.next.live(&id).is_some_and(|r| r.key == key)
    }

    pub fn records(&self) -> Vec<DeviceRecord> { self.next.records().cloned().collect() }

    /// Lists a device that proved its key, countersigned by this node.
    pub fn adopt(&mut self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        let me = self.book.me;
        let l = &mut self.next;
        if l.live(&me).is_none() || d.id == me || l.records().any(|r| r.id != d.id && r.key == d.key) {
            return Err(ApiError::new(ErrorCode::Forbidden, "device removed or key already registered"));
        }
        if let Some(record) = l.get(&d.id) {
            if !record.is_live() || record.key != d.key {
                return Err(ApiError::new(ErrorCode::Forbidden, "device removed or key changed"));
            }
            l.countersign(d.id, me, &self.book.key).map_err(write_error)?;
        } else {
            l.announce(d, me, &self.book.key, now_ms).map_err(write_error)?;
        }
        Ok(())
    }

    /// Takes in the issuer a ticket was scanned from, over its pinned route.
    /// No other entry, countersignature or tombstone of the answer counts.
    pub fn accept(&mut self, issuer: DeviceId, client: &nurvoice_proto::devices::RedeemProof,
        proof: &nurvoice_proto::devices::IssuerProof) -> Result<(), ApiError> {
        if !self.active() || client.device != self.book.me || !proof.verify(issuer, client) {
            return Err(ApiError::new(ErrorCode::Forbidden, "invalid device proof"));
        }
        self.next.accept_issuer(self.book.me, &self.book.key, &proof.record).map_err(write_error)
    }
}

impl DeviceBook {
    pub fn open(
        me: DeviceId,
        key: Arc<SigningKey>,
        rows: Arc<dyn DeviceRows>,
        tokens: Arc<dyn Introductions>,
    ) -> Result<Self, String> {
        let list = DeviceList::from_records(rows.load()?);
        let book = Self { contacts: Arc::default(), me, key, list: Mutex::new(list), rows, tokens, cleanup: Mutex::default(), changes: tokio::sync::watch::channel(0).0, told: Mutex::default() };
        book.migrate()?;
        Ok(book)
    }

    /// A list from before countersignatures has entries nobody vouched for,
    /// whose removals the others would not take. This node vouches for every
    /// live, self-signed entry it holds a bound token of, and signs its own
    /// start if that is missing.
    fn migrate(&self) -> Result<(), String> {
        let bound = self.tokens.bound_devices()?;
        let mut current = self.lock();
        let mut l = current.clone();
        for d in bound.into_iter().filter(|d| *d != self.me) {
            if l.get(&d).is_some_and(|r| !r.is_live()) {
                self.tokens.revoke(d)?;
            } else if l.live(&d).is_some_and(|r| r.origin_valid() && r.admission.is_none()) {
                let _ = l.countersign(d, self.me, &self.key);
            }
        }
        self.sign_own_start(&mut l).map_err(|e| e.message)?;
        self.commit(&mut current, l).map_err(|e| e.message)
    }

    /// Changes whenever the list did (after it was stored).
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn note_told(&self, id: DeviceId) {
        self.told.lock().unwrap_or_else(|p| p.into_inner()).insert(id, *self.changes.borrow());
    }

    /// Ends when the list is another than the one `device` got last, once per
    /// change: the device waits here and has to come for it, this node may
    /// have no way to it. Never ends for an older version (it has no rules),
    /// which would not come.
    pub async fn news_for(book: Option<&Self>, device: Option<DeviceId>) {
        let (Some(book), Some(id)) = (book, device) else { return std::future::pending().await };
        let mut changes = book.changes();
        loop {
            {
                // an exchange that is still running notes its answer before
                // it lets go of the list
                let list = book.lock();
                let now = *changes.borrow_and_update();
                if list.live(&id).is_some_and(|r| r.shares_new().is_some()) {
                    let mut told = book.told.lock().unwrap_or_else(|p| p.into_inner());
                    if std::mem::replace(told.entry(id).or_insert(now), now) < now {
                        return;
                    }
                }
            }
            if changes.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// Ends when `device` is removed. Subscribes before the first look, so a
    /// removal in between is not missed. Never ends without a device.
    pub async fn wait_removed(book: Option<&Self>, device: Option<DeviceId>) {
        let (Some(book), Some(id)) = (book, device) else { return std::future::pending().await };
        let mut changes = book.changes();
        while !book.is_removed(&id) && changes.changed().await.is_ok() {}
    }

    /// Runs `work` for `caller` and ends it when the caller's device is
    /// removed meanwhile. The device is in contact as long as it runs.
    pub async fn while_authorized<T>(book: Option<&Self>, caller: &crate::Caller,
        work: impl std::future::Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
        let Some(id) = caller.client().and_then(|c| c.device) else { return work.await };
        let Some(book) = book else { return work.await };
        let _open = book.contacts.open(id);
        let denied = || Failure::new(ErrorCode::InvalidToken, "device removed");
        tokio::select! {
            biased;
            _ = Self::wait_removed(Some(book), Some(id)) => Err(denied()),
            result = work => if book.is_removed(&id) { Err(denied()) } else { result },
        }
    }

    pub fn device(&self) -> DeviceId {
        self.me
    }

    /// Who was in contact with this node, and who hears of a change.
    pub fn contacts(&self) -> &Arc<Contacts> {
        &self.contacts
    }

    /// The own devices for an app: this one first, then by id. No tickets,
    /// no keys; an entry nobody countersigned is not shown.
    pub fn view(&self) -> Vec<swarm::Device> {
        let list = self.snapshot();
        let mut rows: Vec<_> = list.live_records()
            .filter(|r| r.id == self.me || list.is_listed(&r.id))
            .map(|r| {
                let (reachable, last_seen_ms) = if r.id == self.me { (Some(true), None) } else { self.contacts.state(&r.id) };
                let mut d = swarm::Device { reachable, last_seen_ms, editable: list.rules_editable(self.me, r.id), ..swarm::Device::of(r, self.me) };
                if let Some(rules) = list.rules_of(r.id) {
                    (d.share_new, d.receive) = (Some(rules.share_new), Some(rules.receive));
                    (d.share_new_status, d.receive_status) = (rules.share_new_status, rules.receive_status);
                }
                d
            })
            .collect();
        rows.sort_by_key(|r| !r.local);
        rows
    }

    /// Changes the rules of a device: this one's both ways, another one's
    /// only to `false`. The others hear of it with the next list exchange.
    pub fn set_rules(&self, id: DeviceId, patch: swarm::RulesPatch) -> Result<swarm::Rules, ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        l.set_rules(self.me, &self.key, id, patch).map_err(|e| match e {
            RuleError::Empty => ApiError::new(ErrorCode::BadRequest, "share_new or receive is missing"),
            RuleError::Unknown => ApiError::new(ErrorCode::NotFound, "no such device"),
            RuleError::Forbidden => ApiError::new(ErrorCode::Forbidden, "only the device itself allows this"),
            RuleError::Unavailable => ApiError::new(ErrorCode::Busy, "the device has no rules"),
        })?;
        self.commit(&mut current, l).map_err(|_| ApiError::new(ErrorCode::Busy, "the rules could not be stored"))?;
        current.rules_of(id).ok_or_else(|| internal("rules went missing"))
    }

    /// The first rules of this device; nothing when it has some.
    pub fn init_rules(&self, share_new: bool) -> Result<(), ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        if l.live(&self.me).is_none() {
            return Ok(());
        }
        l.init_rules(self.me, &self.key, share_new, true).map_err(write_error)?;
        self.commit(&mut current, l)
    }

    /// Whether recordings may be handed to the device `id`; `None` is one
    /// nobody knows. Asked again before every piece that goes out.
    pub fn may_receive(&self, id: Option<DeviceId>) -> bool {
        self.lock().may_receive(id)
    }

    /// Whether this device takes in what others share.
    pub fn receives(&self) -> bool {
        self.may_receive(Some(self.me))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DeviceList> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn snapshot(&self) -> DeviceList {
        self.lock().clone()
    }

    /// The role of a live device on the list.
    pub fn role_of(&self, id: &DeviceId) -> Option<DeviceRole> {
        self.lock().role_of(id)
    }

    /// True when this device itself is on the list and removed.
    pub fn removed_self(&self) -> bool {
        let l = self.lock();
        l.get(&self.me).is_some() && l.live(&self.me).is_none()
    }

    pub fn is_removed(&self, id: &DeviceId) -> bool {
        self.lock().get(id).is_some_and(|r| !r.is_live())
    }

    pub fn has_removals(&self) -> bool {
        self.lock().records().any(|r| !r.is_live())
    }

    /// Whether the device `id` may take a token now: listed and not removed.
    /// A code bound to a removed device is worth nothing (rule c).
    pub fn may_redeem(&self, id: &DeviceId) -> bool {
        let l = self.lock();
        l.live(&self.me).is_some() && l.is_listed(id) && l.role_of(id) == Some(DeviceRole::Full)
    }

    /// Whether the device `id` with key `key` may take a token bound to its
    /// id (a phone paired by an ordinary code): not on the list yet, or live
    /// with that key. Never a removed device or another key.
    pub fn may_bind(&self, id: &DeviceId, key: &[u8; 32]) -> bool {
        let l = self.lock();
        if *id == self.me || l.live(&self.me).is_none() { return false; }
        match l.get(id) {
            None => l.records().count() < nurvoice_proto::devices::MAX_DEVICES && !l.records().any(|r| r.key == *key),
            Some(r) => r.is_live() && r.key == *key,
        }
    }

    /// Runs `persist` on a copy of the list, which becomes visible only when
    /// it returns `Ok`. The list stays locked meanwhile.
    pub fn enroll<T, E>(&self, persist: impl FnOnce(&mut Enrollment<'_>) -> Result<T,E>) -> Result<T,E> {
        let mut current = self.lock();
        let mut candidate = Enrollment { book: self, next: current.clone() };
        let value = persist(&mut candidate)?;
        let changed = *current != candidate.next;
        *current = candidate.next;
        drop(current);
        if changed {
            self.changes.send_modify(|n| *n += 1);
            self.contacts.changed();
        }
        Ok(value)
    }

    pub fn adopt(&self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        self.enroll(|change| {
            change.adopt(d, now_ms)?;
            self.rows.save(&change.records()).map_err(internal)
        })
    }

    /// Stores `next`, then makes it visible. When storing fails nothing
    /// changed, and the same change may be tried again.
    fn commit(&self, current: &mut DeviceList, mut next: DeviceList) -> Result<(), ApiError> {
        if next.live(&self.me).is_some()
            && let Err(e) = next.confirm_rules(self.me, &self.key)
        {
            log::warn!("device list: the rules are not confirmed: {e:?}");
        }
        let mut cleanup = self.cleanup.lock().unwrap_or_else(|p| p.into_inner());
        if *current != next {
            self.rows.save(&next.message(self.me).records).map_err(internal)?;
            cleanup.extend(next.records()
                .filter(|r| !r.is_live() && current.get(&r.id).is_none_or(DeviceRecord::is_live))
                .map(|r| r.id));
            *current = next;
            for id in cleanup.iter() { self.contacts.forget(id); }
            self.changes.send_modify(|n| *n += 1);
            self.contacts.changed();
        }
        let mut result = Ok(());
        cleanup.retain(|id| match self.tokens.revoke(*id) {
            Ok(_) => false,
            Err(e) => { result = Err(internal(e)); true }
        });
        result
    }

    /// A member that took this node in countersigned a start of the entry
    /// that the node has not signed: it signs that start now, so the entry
    /// is complete (origin and countersignature) and the others take it.
    fn sign_own_start(&self, l: &mut DeviceList) -> Result<(), ApiError> {
        let Some(r) = l.live(&self.me).filter(|r| r.origin.is_none()) else { return Ok(()) };
        let d = NewDevice { id: self.me, key: self.key.verifying_key().to_bytes(), name: r.body.name.clone(), role: r.body.role, ticket: r.body.ticket.clone() };
        l.announce_self(d, &self.key, now_ms()).map_err(write_error)?;
        Ok(())
    }

    /// Writes this node's own entry (name, role, ticket without token),
    /// signed with its device key.
    pub fn announce_self(&self, d: NewDevice, key: &SigningKey, now_ms: u64) -> Result<(), ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        match l.live(&d.id) {
            Some(r) if r.body.name == d.name && r.body.role == d.role && r.body.ticket == d.ticket && r.origin.is_some() => {
                return Ok(());
            }
            _ => {}
        }
        if l.get(&d.id).is_some_and(|r| !r.is_live()) {
            // removed: nothing lifts it, the device comes back under a new id
            return Ok(());
        }
        l.announce_self(d, key, now_ms).map_err(write_error)?;
        self.commit(&mut current, l)
    }

    /// Writes this node's signed profile. It is for display and grants nothing.
    pub fn describe_self(&self, profile: &str, tasks: &[&str]) -> Result<(), ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        if l.live(&self.me).is_none() {
            return Ok(());
        }
        l.describe(self.me, &self.key, profile, tasks).map_err(write_error)?;
        self.commit(&mut current, l)
    }

    /// Adds or updates a device as this node's own write (a scan of it).
    pub fn announce(&self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        l.announce(d, self.me, &self.key, now_ms).map_err(write_error)?;
        self.commit(&mut current, l)
    }

    /// Removes a device, signed with this node's key: tombstone, and its
    /// token ends here at once.
    pub fn remove(&self, id: DeviceId, key: &SigningKey, now_ms: u64) -> Result<(), ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        l.remove(id, key, self.me, now_ms).map_err(write_error)?;
        self.commit(&mut current, l)
    }

    /// [`Self::remove`] for any device but this one.
    pub fn remove_other(&self, id: DeviceId) -> Result<(), ApiError> {
        if id == self.me {
            return Err(ApiError::new(ErrorCode::BadRequest, "cannot remove this device locally"));
        }
        self.remove(id, &self.key, now_ms())
    }

    /// What a caller of the list or of an introduction must be: one of the
    /// user's own devices, bound to a device id once a list exists, and not
    /// removed or compute-only.
    pub fn check_member(&self, caller: &ClientInfo) -> Result<(), ApiError> {
        self.check_member_in(&self.lock(), caller)
    }

    fn check_member_in(&self, l: &DeviceList, caller: &ClientInfo) -> Result<(), ApiError> {
        if !caller.own || !self.tokens.allows_list(caller) {
            return Err(ApiError::new(ErrorCode::Forbidden, "this token may not use the device list"));
        }
        match caller.device {
            None if !l.is_empty() => {
                return Err(ApiError::new(ErrorCode::Forbidden, "this token belongs to no device of the list"));
            }
            Some(d) if l.get(&d).is_some() && l.role_of(&d) != Some(DeviceRole::Full) => {
                return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed or takes no part"));
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether the token of an own client may sync and fetch blobs: not when
    /// it is bound to a device that is removed or compute-only. A token bound
    /// to no device may only while no list exists or when it is an app
    /// ([`PairKind::App`]): a phone paired by QR code has no device key to
    /// bind with, and sync is all it does; it never reaches the list or an
    /// introduction ([`Self::check_member`]). An unbound desktop or old token
    /// is turned away once a list exists.
    pub fn may_sync(&self, client: &ClientInfo) -> bool {
        let l = self.lock();
        if l.get(&self.me).is_some_and(|r| !r.is_live()) { return false; }
        match client.device {
            Some(d) => l.get(&d).is_none() || l.role_of(&d) == Some(DeviceRole::Full),
            None => l.is_empty() || client.kind == PairKind::App,
        }
    }

    /// A copy of the entry of a live device.
    pub fn live_record(&self, id: &DeviceId) -> Option<DeviceRecord> {
        self.lock().live(id).cloned()
    }

    /// The device `peer` stands for, when this node syncs with it: on the
    /// list, live, with the full role.
    pub fn peer_device(&self, peer: ListPeer) -> Option<DeviceId> {
        peer_device_in(&self.lock(), peer)
    }

    /// Whether this node may sync with `peer`. A peer made for a device needs
    /// that device live on the list with the full role once the list has an
    /// entry for it. A peer known by its key is the same once any entry (live
    /// or removed, whatever its role) carries that key; a device or key the
    /// list does not know at all is a peer of the configuration only and is
    /// the list's business no further. An entry that only [`Self::meet`] took
    /// counts: the list exchange that brings its countersignature runs over
    /// this very sync.
    pub fn peer_syncs(&self, peer: ListPeer) -> bool {
        let l = self.lock();
        match peer {
            ListPeer::Device(d) => peer_device_in(&l, peer).is_some() || l.get(&d).is_none(),
            ListPeer::Key(k) => peer_device_in(&l, peer).is_some() || !l.records().any(|r| r.key == k),
        }
    }

    /// Whether this node may place jobs on `peer`: [`Self::peer_syncs`], and
    /// the entry is listed. An entry that only [`Self::meet`] took is known,
    /// not listed, until a member countersigns it.
    pub fn peer_listed(&self, peer: ListPeer) -> bool {
        let l = self.lock();
        let known = match peer {
            ListPeer::Device(d) => l.get(&d).is_some(),
            ListPeer::Key(k) => l.records().any(|r| r.key == k),
        };
        !known || peer_device_in(&l, peer).is_some_and(|id| l.is_listed(&id))
    }

    /// `POST /v1/devices`: joins the caller's list, answers the joined one.
    pub fn exchange(&self, caller: &ClientInfo, msg: DevicesMessage) -> Result<DevicesMessage, ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        if caller.device.is_none() && caller.own && self.tokens.allows_list(caller) && !l.is_empty() {
            // a token from before the list: the device proves with its key
            // that the token is its own, on this node. Nothing of the message
            // is taken now, but the device itself: a live entry is bound as
            // it is; a device the list has not seen is taken in here (the
            // token is the scan) and countersigned. Never a removed device,
            // and only an own token gets this far.
            let claimed = msg.device;
            let proved = match l.get(&claimed) {
                Some(r) if r.is_live() => {
                    r.body.role == DeviceRole::Full && msg.bind.as_ref().is_some_and(|b| b.verify(&r.key, claimed, self.me))
                }
                Some(_) => false,
                None => msg.records.iter().find(|r| r.id == claimed).is_some_and(|r| {
                    !l.records().any(|x| x.key == r.key) && msg.bind.as_ref().is_some_and(|b| b.verify(&r.key, claimed, self.me))
                }),
            };
            if !proved {
                return Err(ApiError::new(ErrorCode::Forbidden, "this token belongs to no device of the list"));
            }
            if l.get(&claimed).is_none() {
                let rec = msg.records.iter().find(|r| r.id == claimed).expect("proved above");
                let d = NewDevice { id: claimed, key: rec.key, name: rec.body.name.clone(), role: DeviceRole::Full, ticket: String::new() };
                l.announce(d, self.me, &self.key, now_ms()).map_err(write_error)?;
            }
            self.commit(&mut current, l)?;
            self.tokens.bind_device(&caller.id, claimed).map_err(internal)?;
            self.note_told(claimed);
            return Ok(current.message(self.me));
        }
        self.check_member_in(&l, caller)?;
        // a device this node holds the token of: when its stored entry has no signed start
        // (this node scanned it at a time of its own) and the device sends the start it
        // signed for another member's scan, this node takes that start and countersigns
        // it; else an entry listed before countersignatures existed gets this node's
        if let Some(d) = caller.device {
            if let Some(start) = msg.records.iter().find(|r| r.id == d) {
                let _ = l.adopt_start(start, self.me, &self.key);
            }
            let _ = l.countersign(d, self.me, &self.key);
        }
        l.merge_from(caller.device, msg.records);
        // and once more for one whose first entry came with this message
        if let Some(d) = caller.device {
            let _ = l.countersign(d, self.me, &self.key);
        }
        self.sign_own_start(&mut l)?;
        self.commit(&mut current, l)?;
        if let Some(d) = caller.device {
            self.note_told(d);
        }
        Ok(current.message(self.me))
    }

    pub fn issuer_proof(&self, client: &nurvoice_proto::devices::RedeemProof) -> Option<Box<nurvoice_proto::devices::IssuerProof>> {
        let record = self.live_record(&self.me)?;
        Some(Box::new(nurvoice_proto::devices::IssuerProof::sign(&self.key, record, client)))
    }

    /// The answer of `peer` to our own list message: joined only when the
    /// peer is an own device of the list (live, full role) and the message
    /// says it is that device. Not when this node is removed itself. `true`:
    /// this node confirmed rules it did not know, which the peer has to hear.
    pub fn absorb(&self, peer: ListPeer, msg: DevicesMessage) -> Result<bool, ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        if l.get(&self.me).is_some() && l.live(&self.me).is_none() {
            return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed"));
        }
        if peer_device_in(&l, peer) != Some(msg.device) {
            return Err(ApiError::new(ErrorCode::Forbidden, "the answer is not from a device of the list"));
        }
        l.merge_from(Some(msg.device), msg.records);
        self.sign_own_start(&mut l)?;
        let confirmed = |l: &DeviceList| l.get(&self.me).and_then(|r| r.rules_seen.clone());
        let before = confirmed(&current);
        self.commit(&mut current, l)?;
        Ok(before != confirmed(&current))
    }

    /// Whether the list knows anything of `peer`: an entry for the device,
    /// or one with the key it is reached at, live or not.
    pub fn peer_known(&self, peer: ListPeer) -> bool {
        let l = self.lock();
        match peer {
            ListPeer::Device(d) => l.get(&d).is_some(),
            ListPeer::Key(k) => l.records().any(|r| r.key == k),
        }
    }

    /// The answer of a peer this list has not met (a pairing from before the
    /// list, a configured peer): this node holds a token of it, and the
    /// peer's own first entry joins, nothing else of it and nothing of another
    /// device's. Only for a peer whose transport proved its key
    /// (`authenticated`, the iroh endpoint): the entry must carry that key,
    /// and a route made for a device or a key must be that one. The entry
    /// joins without countersignature, so it takes nobody in and removes
    /// nobody until a member countersigned it ([`Self::exchange`] does that
    /// for a device whose token this node holds). Not for a peer the list
    /// knows already (that is [`Self::absorb`]).
    pub fn meet(
        &self,
        authenticated: Option<[u8; 32]>,
        peer: Option<ListPeer>,
        device: DeviceId,
        msg: DevicesMessage,
    ) -> Result<(), ApiError> {
        let mut current = self.lock();
        let mut l = current.clone();
        if l.get(&self.me).is_some() && l.live(&self.me).is_none() {
            return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed"));
        }
        let Some(key) = authenticated else {
            return Err(ApiError::new(ErrorCode::Forbidden, "the peer's key is not proven by its route"));
        };
        let route_fits = match peer {
            Some(ListPeer::Device(d)) => d == device,
            Some(ListPeer::Key(k)) => k == key,
            None => true,
        };
        let own = msg.records.iter().find(|r| r.id == device);
        let consistent = msg.device == device
            && route_fits
            && l.get(&device).is_none()
            && own.is_some_and(|r| r.key == key && r.origin_valid() && !l.records().any(|x| x.key == key));
        let Some(own) = own.filter(|_| consistent) else {
            return Err(ApiError::new(ErrorCode::Forbidden, "the answer is not from the device this node asked"));
        };
        // the one entry, as the device itself signed it
        let entry = DeviceRecord { admission: None, tomb: None, ..own.clone() };
        l.merge_from(Some(device), [entry]);
        self.sign_own_start(&mut l)?;
        self.commit(&mut current, l)
    }

    /// Whether `key` is that of a live member of the list with the full role:
    /// the device a transport that proved the key is talking to.
    pub fn is_full_member_key(&self, key: &[u8; 32]) -> bool {
        let l = self.lock();
        l.live_records().any(|r| r.key == *key && r.body.role == DeviceRole::Full && l.is_member(&r.id))
    }

    /// The message to send `peer` (the device it is on the list as): this
    /// node's list, with the proof that binds the token the peer holds of it
    /// when the peer is known.
    pub fn message_for(&self, key: &SigningKey, peer: Option<DeviceId>) -> DevicesMessage {
        let mut m = self.lock().message(self.me);
        m.bind = peer.map(|p| BindProof::sign(key, self.me, p));
        m
    }

    /// `POST /v1/pair/introduce`: a code for `target`, bound to its key.
    pub fn introduce(&self, caller: &ClientInfo, target: DeviceId) -> Result<IntroduceAnswer, ApiError> {
        let l = self.lock();
        self.check_member_in(&l, caller)?;
        if l.get(&self.me).is_some() && l.live(&self.me).is_none() {
            return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed"));
        }
        if target == self.me {
            return Err(ApiError::new(ErrorCode::BadRequest, "a device is not introduced to itself"));
        }
        let rec = l
            .live(&target)
            .filter(|r| r.body.role == DeviceRole::Full)
            .ok_or_else(|| ApiError::new(ErrorCode::Forbidden, "that device is not on the list"))?;
        let code = self
            .tokens
            .offer_bound(&introduced_name(rec), target, rec.key, INTRODUCE_VALID)
            .map_err(internal)?;
        Ok(IntroduceAnswer { code, issuer: self.me })
    }
}

/// The device `peer` stands for when it is live with the full role: the one whose
/// answer to a list message is read, listed or only known.
fn peer_device_in(l: &DeviceList, peer: ListPeer) -> Option<DeviceId> {
    let rec = match peer {
        ListPeer::Device(d) => l.live(&d)?,
        ListPeer::Key(k) => l.live_records().find(|r| r.key == k)?,
    };
    (rec.body.role == DeviceRole::Full).then_some(rec.id)
}

fn write_error(e: WriteError) -> ApiError {
    match e {
        WriteError::Unknown => ApiError::new(ErrorCode::NotFound, "no such device"),
        WriteError::WrongKey | WriteError::Rejected(_) => {
            ApiError::new(ErrorCode::BadRequest, "the device list refused the change")
        }
    }
}

// --------------------------------------------------------------- endpoints

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use nurvoice_proto::devices::IntroduceRequest;

use crate::error::{Failure, bad_request, not_found};
use crate::server::{Auth, Shared};

fn book(s: &Shared) -> Result<&Arc<DeviceBook>, Failure> {
    s.devices.as_ref().ok_or_else(|| not_found("device list"))
}

fn member(caller: &crate::auth::Caller) -> Result<&ClientInfo, Failure> {
    caller
        .client()
        .ok_or_else(|| Failure::new(ErrorCode::Forbidden, "the device list needs a device token"))
}

pub(crate) async fn post_devices(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<DevicesMessage>, Failure> {
    crate::auth::local_json(&caller, &headers)?;
    let book = Arc::clone(book(&s)?);
    let client = member(&caller)?.clone();
    let msg: DevicesMessage =
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("invalid device list: {e}")))?;
    let out = tokio::task::spawn_blocking(move || book.exchange(&client, msg))
        .await
        .map_err(|e| Failure(internal(e)))??;
    Ok(Json(out))
}

pub(crate) async fn post_introduce(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<IntroduceAnswer>, Failure> {
    crate::auth::local_json(&caller, &headers)?;
    let book = Arc::clone(book(&s)?);
    let client = member(&caller)?.clone();
    let req: IntroduceRequest =
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("invalid request: {e}")))?;
    let out = tokio::task::spawn_blocking(move || book.introduce(&client, req.target))
        .await
        .map_err(|e| Failure(internal(e)))??;
    Ok(Json(out))
}
