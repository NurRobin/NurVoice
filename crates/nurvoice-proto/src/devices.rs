//! The device list: which devices belong together, replicated like data.
//!
//! One record per device: name, device id, device key (the Ed25519 key of
//! its iroh identity), role, the ticket without token (addresses) and a
//! tombstone. Only the user's own devices may write (they sync with each
//! other with their tokens); there is no cluster key and no certificate.
//! The list is a state-based CRDT: records of one device join field by
//! field, so any order of exchanges converges.
//!
//! - **Origin**: the device key and `added_at` of an entry never change. A
//!   new entry that arrives from another device must carry the device's own
//!   signature over `(id, key, added_at, first body)` and the countersignature
//!   of a member that took the device in by a scan or pairing (the
//!   [`Admission`]); anything else is dropped. The one exception is a device's
//!   own first entry, taken from the device itself (the sender of the message,
//!   see [`DeviceList::merge_from`]). An entry written here by a scan stays
//!   unsigned until the device signs it (same key, same `added_at`); an entry
//!   stored before signatures existed keeps its key the same way. An arriving
//!   record with another key for a known device is ignored.
//! - **Body** (name, role, ticket): last writer wins by `(updated, by)`;
//!   `updated` is capped at the local clock plus [`FUTURE_SLACK_MS`] when it
//!   arrives, so no writer can win for good with a time far ahead.
//! - **Tombstone**: removes the device. It is bound to a generation `epoch`:
//!   the generation of the entry it removed, and signed by the removing
//!   device over `(id, key, epoch, at, by)`. Whether it counts is a pure
//!   function of all tombstones and entries seen, never of the order they
//!   arrived in: it counts when its signer has a valid self-signed entry and
//!   no earlier counting tombstone of its own (one that no rejoin lifted):
//!   a device removed before cannot remove others afterwards. Tombstones
//!   that do not count yet are kept and judged again at every merge.
//! - **Rejoin**: a signature by the device's own key over a higher `epoch`.
//!   Only that signed record lifts a tombstone; nobody else can write it,
//!   so no later introduction or list write revives a removed device.
//!   (A new scan on a device that took a new device id is a new record.)
//!
//! A record is live when it has no tombstone, or a valid rejoin whose `epoch`
//! is above the tombstone's.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::grant::{SigningKey, sig_hex, sign_message, verify_message};
use crate::pairing::{fingerprint_hex, parse_hex32};
use crate::sync::DeviceId;

/// Most records a list holds; a write beyond it is turned down.
pub const MAX_DEVICES: usize = 64;
const MAX_NAME: usize = 100;
const MAX_TICKET: usize = 2048;
/// Removals kept per record besides the one that counts.
const MAX_TOMBS: usize = 16;
/// How far ahead of the local clock the `updated` of an arriving body may be.
pub const FUTURE_SLACK_MS: u64 = 5 * 60 * 1000;

const REJOIN_LABEL: &[u8] = b"nurvoice-rejoin-v1\0";
const ORIGIN_LABEL: &[u8] = b"nurvoice-origin-v1\0";
const ADMIT_LABEL: &[u8] = b"nurvoice-admit-v1\0";
const TOMB_LABEL: &[u8] = b"nurvoice-tomb-v1\0";
const BIND_LABEL: &[u8] = b"nurvoice-bind-v1\0";
const PROOF_LABEL: &[u8] = b"nurvoice-introduce-v1\0";

mod opt_hex_sig {
    use super::*;
    pub fn serialize<S: serde::Serializer>(k: &Option<[u8; 64]>, s: S) -> Result<S::Ok, S::Error> {
        match k {
            Some(k) => s.serialize_str(&sig_hex(k)),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<[u8; 64]>, D::Error> {
        let Some(s) = <Option<std::borrow::Cow<'de, str>>>::deserialize(d)? else { return Ok(None) };
        crate::grant::parse_sig_hex(&s)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected 128 hex digits"))
    }
}

/// What a device does in the group.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    /// Archive and sync.
    #[default]
    Full,
    /// Computes jobs only: neither archive nor sync, in both directions.
    ComputeOnly,
}

impl DeviceRole {
    pub fn syncs(self) -> bool {
        self == DeviceRole::Full
    }
}

mod hex_key {
    use super::*;
    pub fn serialize<S: serde::Serializer>(k: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&fingerprint_hex(k))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        parse_hex32(&s).ok_or_else(|| serde::de::Error::custom("expected 64 hex digits"))
    }
}

mod hex_sig {
    use super::*;
    pub fn serialize<S: serde::Serializer>(k: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&sig_hex(k))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        crate::grant::parse_sig_hex(&s).ok_or_else(|| serde::de::Error::custom("expected 128 hex digits"))
    }
}

/// The part of a record any own device may change.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DeviceBody {
    pub name: String,
    #[serde(default)]
    pub role: DeviceRole,
    /// The device's `NV1...` ticket without token and code: addresses and
    /// keys to reach it. Empty when unknown.
    #[serde(default)]
    pub ticket: String,
    /// Unix milliseconds of this write.
    pub updated: u64,
    /// The own device that wrote it.
    pub by: DeviceId,
}

impl DeviceBody {
    fn put_into(&self, m: &mut Vec<u8>) {
        m.extend_from_slice(&(self.name.len() as u32).to_be_bytes());
        m.extend_from_slice(self.name.as_bytes());
        m.push(match self.role {
            DeviceRole::Full => 0,
            DeviceRole::ComputeOnly => 1,
        });
        m.extend_from_slice(&(self.ticket.len() as u32).to_be_bytes());
        m.extend_from_slice(self.ticket.as_bytes());
        m.extend_from_slice(&self.updated.to_be_bytes());
        m.extend_from_slice(self.by.as_bytes());
    }

    fn rank(&self) -> (u64, DeviceId, &str, DeviceRole, &str) {
        (self.updated, self.by, &self.name, self.role, &self.ticket)
    }
}

/// A device's own signature that it joins again after a tombstone.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Rejoin {
    pub epoch: u32,
    pub at: u64,
    #[serde(with = "hex_key")]
    pub key: [u8; 32],
    #[serde(with = "hex_sig")]
    pub sig: [u8; 64],
}

/// The device was removed. `epoch` is the generation of the entry removed.
/// `sig` is the signature of `by` over `(id, key, epoch, at, by)`; a tombstone
/// from before signatures existed has none and is kept, never passed on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Tomb {
    pub epoch: u32,
    pub at: u64,
    pub by: DeviceId,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_hex_sig")]
    pub sig: Option<[u8; 64]>,
}

impl Tomb {
    /// The order tombstones are judged in: time first, the rest breaks ties.
    fn order(&self, id: DeviceId) -> (u64, DeviceId, DeviceId, u32, Option<[u8; 64]>) {
        (self.at, self.by, id, self.epoch, self.sig)
    }

    /// The order the one that wins among several counting ones is picked in.
    fn rank(&self) -> (u32, u64, DeviceId, Option<[u8; 64]>) {
        (self.epoch, self.at, self.by, self.sig)
    }
}

/// The device's own signature over its first entry: `(id, key, added_at)`
/// of the record and the body the entry started with.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Origin {
    pub body: DeviceBody,
    #[serde(with = "hex_sig")]
    pub sig: [u8; 64],
}

/// A member's countersignature that it took the device in (by a scan or a
/// pairing): `by` signs `(id, key, added_at)` of the entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Admission {
    pub by: DeviceId,
    #[serde(with = "hex_sig")]
    pub sig: [u8; 64],
}

/// One device of the list.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub id: DeviceId,
    /// The device's Ed25519 public key (its iroh endpoint id).
    #[serde(with = "hex_key")]
    pub key: [u8; 32],
    /// Unix milliseconds of the first entry.
    pub added_at: u64,
    pub body: DeviceBody,
    /// The device's signature over this entry's start; none for an entry
    /// written by a scan or stored before signatures existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// The countersignature of the member that took the device in; none for
    /// a device's own first entry and for one stored before they existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<Admission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejoin: Option<Rejoin>,
    /// The removal that counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tomb: Option<Tomb>,
    /// Removals signed by someone that do not count (yet) or were outranked,
    /// kept so the verdict can be given again when more arrives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<Tomb>,
}

/// What a record is checked for before it joins a list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    Malformed,
    BadSignature,
    ListFull,
}

fn rejoin_message(id: DeviceId, key: &[u8; 32], epoch: u32, at: u64) -> Vec<u8> {
    let mut m = REJOIN_LABEL.to_vec();
    m.extend_from_slice(id.as_bytes());
    m.extend_from_slice(key);
    m.extend_from_slice(&epoch.to_be_bytes());
    m.extend_from_slice(&at.to_be_bytes());
    m
}

fn origin_message(id: DeviceId, key: &[u8; 32], added_at: u64, first: &DeviceBody) -> Vec<u8> {
    let mut m = ORIGIN_LABEL.to_vec();
    m.extend_from_slice(id.as_bytes());
    m.extend_from_slice(key);
    m.extend_from_slice(&added_at.to_be_bytes());
    first.put_into(&mut m);
    m
}

/// The key of the removed device is in the message, so a member's signature
/// never vouches for a key it did not see.
fn tomb_message(id: DeviceId, key: &[u8; 32], epoch: u32, at: u64, by: DeviceId) -> Vec<u8> {
    let mut m = TOMB_LABEL.to_vec();
    m.extend_from_slice(id.as_bytes());
    m.extend_from_slice(key);
    m.extend_from_slice(&epoch.to_be_bytes());
    m.extend_from_slice(&at.to_be_bytes());
    m.extend_from_slice(by.as_bytes());
    m
}

fn admission_message(id: DeviceId, key: &[u8; 32], added_at: u64, by: DeviceId) -> Vec<u8> {
    let mut m = ADMIT_LABEL.to_vec();
    m.extend_from_slice(id.as_bytes());
    m.extend_from_slice(key);
    m.extend_from_slice(&added_at.to_be_bytes());
    m.extend_from_slice(by.as_bytes());
    m
}

fn clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// What [`DeviceRecord::start_rank`] gives: admitted, signed, then earliest.
type StartRank = (bool, bool, std::cmp::Reverse<(u64, Option<(DeviceId, [u8; 64])>, Option<[u8; 64]>)>);

impl DeviceRecord {
    /// The record's own signature over its start is there and holds.
    pub fn origin_valid(&self) -> bool {
        self.origin.as_ref().is_some_and(|o| {
            o.body.by == self.id
                && verify_message(&self.key, &origin_message(self.id, &self.key, self.added_at, &o.body), &o.sig)
        })
    }

    fn rejoin_valid(&self) -> bool {
        self.rejoin.as_ref().is_some_and(|r| {
            r.key == self.key && verify_message(&r.key, &rejoin_message(self.id, &r.key, r.epoch, r.at), &r.sig)
        })
    }

    /// Only a removal is known of this entry: no start of its own, no body.
    fn is_placeholder(&self) -> bool {
        self.added_at == 0 && self.origin.is_none() && self.admission.is_none()
    }

    /// The generation of the entry as it stands: 0, or that of its valid rejoin.
    pub fn generation(&self) -> u32 {
        match &self.rejoin {
            Some(r) if self.rejoin_valid() => r.epoch,
            _ => 0,
        }
    }

    /// Not removed, or removed and rejoined by the device itself since.
    pub fn is_live(&self) -> bool {
        match &self.tomb {
            None => true,
            Some(t) => self.rejoin_valid() && self.generation() > t.epoch,
        }
    }

    fn check(&self) -> Result<(), Reject> {
        if self.body.name.len() > MAX_NAME || self.body.ticket.len() > MAX_TICKET {
            return Err(Reject::Malformed);
        }
        if self.origin.is_some() && !self.origin_valid() {
            return Err(Reject::BadSignature);
        }
        // a rejoin lifts a removal, so only a record the device itself signed
        // from the start may carry one
        if self.rejoin.is_some() && !self.origin_valid() {
            return Err(Reject::BadSignature);
        }
        if let Some(r) = &self.rejoin
            && (r.epoch == 0 || !verify_message(&r.key, &rejoin_message(self.id, &r.key, r.epoch, r.at), &r.sig))
        {
            return Err(Reject::BadSignature);
        }
        Ok(())
    }

    /// The record as it is kept when only a member's removal of it is known:
    /// the removal, the key the member signed and nothing else, so it never
    /// comes alive and carries nothing the device did not sign.
    fn placeholder(id: DeviceId, key: [u8; 32], t: Tomb) -> DeviceRecord {
        DeviceRecord {
            id,
            key,
            added_at: 0,
            body: DeviceBody { name: String::new(), role: DeviceRole::ComputeOnly, ticket: String::new(), updated: 0, by: id },
            origin: None,
            admission: None,
            rejoin: None,
            tomb: None,
            others: vec![t],
        }
    }

    /// How good a start the record has: countersigned, then signed, then the
    /// earliest (`added_at`, signatures).
    fn start_rank(&self, admitted: bool) -> StartRank {
        let adm = if admitted { self.admission.map(|a| (a.by, a.sig)) } else { None };
        (adm.is_some(), self.origin.is_some(), std::cmp::Reverse((self.added_at, adm, self.origin.as_ref().map(|o| o.sig))))
    }

    /// Joins `o` (same device, same key, checked) into `self`. The key never
    /// changes. The start (`added_at`, origin, admission) moves only to a
    /// better one; the starts of one `added_at` fill each other. `admitted`:
    /// the admission of `o` holds.
    fn join(&mut self, o: &DeviceRecord, admitted: bool, now: Option<u64>) {
        let o_adm = if admitted { o.admission } else { None };
        if o.added_at == self.added_at && !self.is_placeholder() {
            if self.origin.is_none() {
                self.origin = o.origin.clone();
            }
            self.admission = match (self.admission, o_adm) {
                (Some(a), Some(b)) => Some(if (b.by, b.sig) < (a.by, a.sig) { b } else { a }),
                (a, b) => a.or(b),
            };
        } else if (o.origin.is_some() || o_adm.is_some()) && o.start_rank(admitted) > self.start_rank(true) {
            self.added_at = o.added_at;
            self.origin = o.origin.clone();
            self.admission = o_adm;
        }
        let mut body = o.body.clone();
        if let Some(now) = now {
            body.updated = body.updated.min(now.saturating_add(FUTURE_SLACK_MS));
        }
        if body.rank() > self.body.rank() {
            self.body = body;
        }
        if let Some(r) = &o.rejoin
            && self.rejoin.as_ref().is_none_or(|m| (r.epoch, r.at, r.sig) > (m.epoch, m.at, m.sig))
        {
            self.rejoin = Some(r.clone());
        }
    }

    fn has_tomb(&self, t: &Tomb) -> bool {
        self.tomb.as_ref() == Some(t) || self.others.contains(t)
    }
}

/// A device that goes into the list.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NewDevice {
    pub id: DeviceId,
    pub key: [u8; 32],
    pub name: String,
    pub role: DeviceRole,
    pub ticket: String,
}

/// What a merge did.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MergeReport {
    pub changed: bool,
    /// Devices that were live before and are not now.
    pub removed: Vec<DeviceId>,
    /// Devices that were not live before and are now.
    pub added: Vec<DeviceId>,
    pub rejected: usize,
}

impl MergeReport {
    /// Fills `removed` and `added` from the liveness before and the records now.
    fn set_liveness(&mut self, before: &BTreeMap<DeviceId, bool>, now: &BTreeMap<DeviceId, DeviceRecord>) {
        for (id, rec) in now {
            match (before.get(id), rec.is_live()) {
                (Some(true), false) => self.removed.push(*id),
                (None | Some(false), true) => self.added.push(*id),
                _ => {}
            }
        }
    }
}

/// Why a local write on the list did not happen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteError {
    Unknown,
    /// Not removed: nothing to rejoin.
    NotRemoved,
    /// The signing key is not the device's key.
    WrongKey,
    Rejected(Reject),
}

/// What became of an entry that arrived.
enum Entry {
    Inserted,
    Other,
    /// A new entry whose admitter is not on the list (yet).
    Wait,
}

/// The replicated list. See the module text for the rules.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct DeviceList {
    records: BTreeMap<DeviceId, DeviceRecord>,
}

impl DeviceList {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every record, removed ones included (they keep the tombstone).
    pub fn records(&self) -> impl Iterator<Item = &DeviceRecord> {
        self.records.values()
    }

    pub fn get(&self, id: &DeviceId) -> Option<&DeviceRecord> {
        self.records.get(id)
    }

    /// The record of `id` if the device is on the list and not removed.
    pub fn live(&self, id: &DeviceId) -> Option<&DeviceRecord> {
        self.records.get(id).filter(|r| r.is_live())
    }

    pub fn live_records(&self) -> impl Iterator<Item = &DeviceRecord> {
        self.records.values().filter(|r| r.is_live())
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The role of a live device.
    pub fn role_of(&self, id: &DeviceId) -> Option<DeviceRole> {
        self.live(id).map(|r| r.body.role)
    }

    fn liveness(&self) -> BTreeMap<DeviceId, bool> {
        self.records.iter().map(|(i, r)| (*i, r.is_live())).collect()
    }

    /// Joins records of unknown origin: nothing new is taken on trust, so a
    /// device's own first entry is not taken either. See [`Self::merge_from`].
    pub fn merge(&mut self, records: impl IntoIterator<Item = DeviceRecord>) -> MergeReport {
        self.merge_from(None, records)
    }

    /// Joins records that came from another device, `sender` being the device
    /// that sent them (known from its token or its key). An entry that is new
    /// here must carry the device's own signature and the countersignature of
    /// a member on this list, or be the sender's own first entry; a record
    /// with another key for a known device is ignored. Removals are judged by
    /// [`Self::reevaluate`] over everything known. Entries go in first (and
    /// again while an admitter arrives in the same message), removals after,
    /// so the order within `records` does not matter.
    pub fn merge_from(&mut self, sender: Option<DeviceId>, records: impl IntoIterator<Item = DeviceRecord>) -> MergeReport {
        self.merge_at(sender, records, clock_ms())
    }

    fn merge_at(&mut self, sender: Option<DeviceId>, records: impl IntoIterator<Item = DeviceRecord>, now: u64) -> MergeReport {
        let records: Vec<DeviceRecord> = records.into_iter().collect();
        let snapshot = self.records.clone();
        let before = self.liveness();
        let mut report = MergeReport::default();
        let mut todo: Vec<DeviceRecord> = records
            .iter()
            .map(|r| DeviceRecord { tomb: None, others: Vec::new(), ..r.clone() })
            .collect();
        loop {
            let mut wait = Vec::new();
            let mut progress = false;
            for rec in todo {
                match self.merge_entry(rec.clone(), Some((sender, now)), true, &mut report) {
                    Entry::Wait => wait.push(rec),
                    Entry::Inserted => progress = true,
                    Entry::Other => {}
                }
            }
            if wait.is_empty() {
                break;
            }
            if !progress {
                // nobody else comes: an admission still not to be checked does not count
                for rec in wait {
                    self.merge_entry(rec, Some((sender, now)), false, &mut report);
                }
                break;
            }
            todo = wait;
        }
        for rec in &records {
            for t in rec.tomb.iter().chain(rec.others.iter().take(MAX_TOMBS)) {
                self.take_tomb(rec, *t, &mut report);
            }
        }
        self.reevaluate();
        report.changed = self.records != snapshot;
        report.set_liveness(&before, &self.records);
        report
    }

    /// Keeps a removal that arrived when its signature holds, whether it
    /// counts or not. One for a device nobody has a start of is kept as a
    /// placeholder, so it is not lost when the device's own entry arrives.
    fn take_tomb(&mut self, rec: &DeviceRecord, t: Tomb, report: &mut MergeReport) {
        let key = self.records.get(&rec.id).map_or(rec.key, |m| m.key);
        let signed = match (t.sig, self.records.get(&t.by)) {
            (Some(sig), Some(by)) => verify_message(&by.key, &tomb_message(rec.id, &key, t.epoch, t.at, t.by), &sig),
            _ => false,
        };
        if !signed {
            report.rejected += 1;
            return;
        }
        let room = self.records.len() < MAX_DEVICES;
        match self.records.get_mut(&rec.id) {
            Some(mine) => {
                if !mine.has_tomb(&t) && mine.others.len() < MAX_TOMBS {
                    mine.others.push(t);
                }
            }
            None if room && rec.check().is_ok() => {
                self.records.insert(rec.id, DeviceRecord::placeholder(rec.id, key, t));
            }
            None => report.rejected += 1,
        }
    }

    /// Whether the removal `t` of `id` counts, given the counting removals
    /// that come before it in the order. Its signer must have a valid
    /// self-signed entry and must not have been removed before, unless a
    /// rejoin lifted that before `t.at`.
    fn tomb_holds(&self, id: DeviceId, t: &Tomb, counting: &[(DeviceId, Tomb)]) -> bool {
        let Some(sig) = t.sig else {
            // from before signatures existed: only ever read from storage
            return true;
        };
        let (Some(by), Some(x)) = (self.records.get(&t.by), self.records.get(&id)) else { return false };
        if !by.origin_valid() || !verify_message(&by.key, &tomb_message(id, &x.key, t.epoch, t.at, t.by), &sig) {
            return false;
        }
        let lifted = |u: &Tomb| by.rejoin_valid() && by.rejoin.as_ref().is_some_and(|r| r.epoch > u.epoch && r.at <= t.at);
        !counting.iter().any(|(y, u)| *y == t.by && !lifted(u))
    }

    /// Judges every removal known, oldest first, and sets which one counts
    /// per record. The verdict depends only on the records and removals
    /// there are, so every replica that holds the same ones agrees.
    fn reevaluate(&mut self) {
        let mut all: Vec<(DeviceId, Tomb)> = Vec::new();
        for r in self.records.values() {
            all.extend(r.tomb.iter().chain(r.others.iter()).map(|t| (r.id, *t)));
        }
        all.sort_by_key(|(id, t)| t.order(*id));
        all.dedup();
        let mut counting: Vec<(DeviceId, Tomb)> = Vec::new();
        for (id, t) in &all {
            if self.tomb_holds(*id, t, &counting) {
                counting.push((*id, *t));
            }
        }
        for r in self.records.values_mut() {
            let best = counting.iter().filter(|(id, _)| *id == r.id).map(|(_, t)| *t).max_by_key(Tomb::rank);
            let mut rest: Vec<Tomb> = all.iter().filter(|(id, t)| *id == r.id && Some(*t) != best).map(|(_, t)| *t).collect();
            if rest.len() > MAX_TOMBS {
                rest.drain(..rest.len() - MAX_TOMBS);
            }
            r.tomb = best;
            r.others = rest;
        }
    }

    /// Whether the admission of `rec` holds: `Some(true)`, `Some(false)` when
    /// it does not, `None` when the admitter is not on the list.
    fn admission_holds(&self, rec: &DeviceRecord) -> Option<bool> {
        let adm = rec.admission?;
        if adm.by == rec.id {
            return Some(false);
        }
        let by = self.records.get(&adm.by)?;
        let standing = !by.is_placeholder() && (by.is_live() || by.tomb.is_some_and(|t| t.at > rec.added_at));
        Some(standing && verify_message(&by.key, &admission_message(rec.id, &rec.key, rec.added_at, adm.by), &adm.sig))
    }

    /// One entry. `from`: `(sender, now)` of a message from another device;
    /// none when written here or read from storage, so a new entry needs
    /// no signature.
    /// `defer`: an entry whose admitter is not on the list yet waits for it.
    fn merge_entry(&mut self, mut rec: DeviceRecord, from: Option<(Option<DeviceId>, u64)>, defer: bool, report: &mut MergeReport) -> Entry {
        if rec.check().is_err() {
            report.rejected += 1;
            return Entry::Other;
        }
        let now = from.map(|(_, n)| n);
        if let Some(now) = now {
            rec.body.updated = rec.body.updated.min(now.saturating_add(FUTURE_SLACK_MS));
        }
        let id = rec.id;
        let full = self.records.len() >= MAX_DEVICES;
        let existing = self.records.get(&id);
        if existing.is_some_and(|m| m.key != rec.key) {
            report.rejected += 1;
            return Entry::Other;
        }
        // a record that stands for a removal only is still a new entry
        let is_new = existing.is_none_or(|m| m.is_placeholder());
        let holds = self.admission_holds(&rec);
        if from.is_some() && defer && holds.is_none() && rec.admission.is_some() {
            return Entry::Wait;
        }
        let admitted = from.is_none() || holds == Some(true);
        if let Some((sender, _)) = from
            && is_new
        {
            let founder = rec.admission.is_none() && sender == Some(id);
            if !rec.origin_valid() {
                report.rejected += 1;
                return Entry::Other;
            }
            if !founder && !admitted {
                report.rejected += 1;
                return Entry::Other;
            }
        }
        match self.records.get_mut(&id) {
            Some(mine) if !is_new => {
                mine.join(&rec, admitted, now);
                Entry::Other
            }
            Some(mine) => {
                // the removal that is known stays
                let (tomb, others) = (mine.tomb, std::mem::take(&mut mine.others));
                rec.admission = rec.admission.filter(|_| admitted);
                *mine = DeviceRecord { tomb, others, ..rec };
                Entry::Inserted
            }
            None if full => {
                report.rejected += 1;
                Entry::Other
            }
            None => {
                if from.is_some() {
                    rec.admission = rec.admission.filter(|_| admitted);
                }
                self.records.insert(id, rec);
                Entry::Inserted
            }
        }
    }

    /// A write made here: one record, report of its own.
    fn write(&mut self, rec: DeviceRecord) -> MergeReport {
        let snapshot = self.records.clone();
        let before = self.liveness();
        let mut report = MergeReport::default();
        self.merge_entry(rec, None, false, &mut report);
        self.reevaluate();
        report.changed = self.records != snapshot;
        report.set_liveness(&before, &self.records);
        report
    }

    /// The key `by` signs with, when it is the key of its entry on the list.
    fn check_signer(&self, by: DeviceId, key: &SigningKey) -> Result<(), WriteError> {
        match self.records.get(&by) {
            None => Err(WriteError::Unknown),
            Some(r) if r.key != key.verifying_key().to_bytes() => Err(WriteError::WrongKey),
            Some(_) => Ok(()),
        }
    }

    /// Writes (or updates) a device's entry as the own write of the member
    /// `by` (a scan of the device): unsigned until the device signs its own
    /// entry, countersigned by `by` with `key` so the others take it in. A
    /// key that differs from the one on the list is not taken: the first key
    /// stays. `by` must have its own entry on the list.
    pub fn announce(&mut self, d: NewDevice, by: DeviceId, key: &SigningKey, now_ms: u64) -> Result<MergeReport, WriteError> {
        self.check_signer(by, key)?;
        let (dev_key, added_at, origin, admission) = match self.records.get(&d.id).filter(|r| !r.is_placeholder()) {
            Some(r) => (r.key, r.added_at, r.origin.clone(), r.admission),
            None => (d.key, now_ms, None, None),
        };
        let admission = admission.or_else(|| {
            let sig = sign_message(key, &admission_message(d.id, &dev_key, added_at, by));
            Some(Admission { by, sig })
        });
        let rec = DeviceRecord {
            id: d.id,
            key: dev_key,
            added_at,
            body: DeviceBody { name: d.name, role: d.role, ticket: d.ticket, updated: now_ms, by },
            origin,
            admission,
            rejoin: None,
            tomb: None,
            others: Vec::new(),
        };
        rec.check().map_err(WriteError::Rejected)?;
        let r = self.write(rec);
        if r.rejected > 0 { Err(WriteError::Rejected(Reject::ListFull)) } else { Ok(r) }
    }

    /// Countersigns an entry of this list that no member has: the member `by`
    /// vouches for a device it holds a token of. Nothing else changes.
    pub fn countersign(&mut self, id: DeviceId, by: DeviceId, key: &SigningKey) -> Result<MergeReport, WriteError> {
        self.check_signer(by, key)?;
        let r = self.records.get(&id).filter(|r| !r.is_placeholder()).ok_or(WriteError::Unknown)?;
        if r.admission.is_some() || id == by {
            return Ok(MergeReport::default());
        }
        let sig = sign_message(key, &admission_message(id, &r.key, r.added_at, by));
        let mut rec = r.clone();
        rec.admission = Some(Admission { by, sig });
        Ok(self.write(rec))
    }

    /// A device writes its own entry, signed with its key: a new entry
    /// carries the signature over its start, an unsigned one that is there
    /// gets it now (same key). `d.id` is the writer.
    pub fn announce_self(&mut self, d: NewDevice, key: &SigningKey, now_ms: u64) -> Result<MergeReport, WriteError> {
        if key.verifying_key().to_bytes() != d.key {
            return Err(WriteError::WrongKey);
        }
        let id = d.id;
        let body = DeviceBody { name: d.name, role: d.role, ticket: d.ticket, updated: now_ms, by: id };
        let (key_bytes, added_at, origin, admission) = match self.records.get(&id).filter(|r| !r.is_placeholder()) {
            Some(r) if r.key != d.key => return Err(WriteError::WrongKey),
            Some(r) => (r.key, r.added_at, r.origin.clone(), r.admission),
            None => (d.key, now_ms, None, None),
        };
        let origin = origin.unwrap_or_else(|| {
            let sig = sign_message(key, &origin_message(id, &key_bytes, added_at, &body));
            Origin { body: body.clone(), sig }
        });
        let rec = DeviceRecord { id, key: key_bytes, added_at, body, origin: Some(origin), admission, rejoin: None, tomb: None, others: Vec::new() };
        rec.check().map_err(WriteError::Rejected)?;
        let r = self.write(rec);
        if r.rejected > 0 { Err(WriteError::Rejected(Reject::ListFull)) } else { Ok(r) }
    }

    /// Removes a device, signed by `by` with `key`: the tombstone beats
    /// every later write that is not the device's own rejoin. `by` needs a
    /// valid self-signed entry on the list, or the removal would not count.
    pub fn remove(&mut self, id: DeviceId, key: &SigningKey, by: DeviceId, now_ms: u64) -> Result<MergeReport, WriteError> {
        self.check_signer(by, key)?;
        let rec = self.records.get(&id).ok_or(WriteError::Unknown)?;
        let epoch = rec.generation();
        let sig = sign_message(key, &tomb_message(id, &rec.key, epoch, now_ms, by));
        let t = Tomb { epoch, at: now_ms, by, sig: Some(sig) };
        let snapshot = self.records.clone();
        let before = self.liveness();
        if let Some(mine) = self.records.get_mut(&id) {
            mine.others.push(t);
        }
        self.reevaluate();
        // the removal counts, or a stronger one does
        if self.records.get(&id).and_then(|r| r.tomb).is_none_or(|c| c.rank() < t.rank()) {
            self.records = snapshot;
            return Err(WriteError::Rejected(Reject::BadSignature));
        }
        let mut report = MergeReport { changed: self.records != snapshot, ..Default::default() };
        report.set_liveness(&before, &self.records);
        Ok(report)
    }

    /// The device itself joins again after its removal: `key` signs a new
    /// generation above the tombstone's. Only the holder of the device key
    /// can make this record.
    pub fn rejoin(&mut self, id: DeviceId, key: &SigningKey, now_ms: u64) -> Result<MergeReport, WriteError> {
        let rec = self.records.get(&id).ok_or(WriteError::Unknown)?;
        let tomb = rec.tomb.ok_or(WriteError::NotRemoved)?;
        let public = key.verifying_key().to_bytes();
        if public != rec.key {
            return Err(WriteError::WrongKey);
        }
        let epoch = tomb.epoch.max(rec.generation()).checked_add(1).ok_or(WriteError::Rejected(Reject::Malformed))?;
        let sig = sign_message(key, &rejoin_message(id, &public, epoch, now_ms));
        let mut j = rec.clone();
        j.rejoin = Some(Rejoin { epoch, at: now_ms, key: public, sig });
        Ok(self.write(j))
    }

    /// The message to send a peer: every record.
    pub fn message(&self, from: DeviceId) -> DevicesMessage {
        DevicesMessage { device: from, records: self.records.values().cloned().collect(), bind: None }
    }

    /// Rebuilds a list from records this node stored (each checked). Entries
    /// and tombstones from before signatures existed stay. A stored record
    /// whose rejoin or origin does not hold loses only that part, never the
    /// record: dropping it would drop a tombstone it carries.
    pub fn from_records(records: impl IntoIterator<Item = DeviceRecord>) -> Self {
        let mut l = Self::new();
        let mut report = MergeReport::default();
        for mut rec in records {
            if rec.origin.is_some() && !rec.origin_valid() {
                rec.origin = None;
            }
            if rec.rejoin.is_some() && !(rec.origin_valid() && rec.rejoin_valid() && rec.rejoin.as_ref().is_some_and(|r| r.epoch > 0)) {
                rec.rejoin = None;
            }
            l.merge_entry(rec, None, false, &mut report);
        }
        l.reevaluate();
        l
    }
}

/// Body of `POST /v1/devices` and its answer: the sender's list. The
/// receiver joins it into its own and answers with the result, so one round
/// brings both sides to the same list.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct DevicesMessage {
    /// The sending device.
    pub device: DeviceId,
    pub records: Vec<DeviceRecord>,
    /// A token from before the device list proves with this which device it
    /// belongs to; see [`BindProof`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<BindProof>,
}

/// The sender's key signing "this token, at this receiver, is mine": the
/// only way a token from before the list is bound to a device id.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct BindProof {
    #[serde(with = "hex_sig")]
    pub sig: [u8; 64],
}

impl BindProof {
    fn message(receiver: DeviceId, device: DeviceId, key: &[u8; 32]) -> Vec<u8> {
        let mut m = BIND_LABEL.to_vec();
        m.extend_from_slice(receiver.as_bytes());
        m.extend_from_slice(device.as_bytes());
        m.extend_from_slice(key);
        m
    }

    /// Signed by `device` for the node `receiver`.
    pub fn sign(key: &SigningKey, device: DeviceId, receiver: DeviceId) -> Self {
        let public = key.verifying_key().to_bytes();
        Self { sig: sign_message(key, &Self::message(receiver, device, &public)) }
    }

    pub fn verify(&self, key: &[u8; 32], device: DeviceId, receiver: DeviceId) -> bool {
        verify_message(key, &Self::message(receiver, device, key), &self.sig)
    }
}

/// Body of `POST /v1/pair/introduce`: a member asks a device to issue a
/// one-time code that only `target` can redeem.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct IntroduceRequest {
    pub target: DeviceId,
}

/// Answer of `POST /v1/pair/introduce`. The member puts `code` into the
/// issuing device's ticket from the list (`pairing_code`) and hands it to
/// the target, which redeems it with a [`RedeemProof`].
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct IntroduceAnswer {
    pub code: String,
    /// The issuing device.
    pub issuer: DeviceId,
}

/// Body of `POST /v1/pair/accept` at the target: the member hands it the
/// issuer's ticket with the code in it (`pairing_code`); the target redeems
/// it at the issuer with a [`RedeemProof`] and keeps the issuer as a peer.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct AcceptRequest {
    /// `NV1...` of the issuer with its one-time code.
    pub ticket: String,
}

/// The target's proof that it holds the device key a code is bound to.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RedeemProof {
    /// The target's device id.
    pub device: DeviceId,
    #[serde(with = "hex_key")]
    pub key: [u8; 32],
    #[serde(with = "hex_sig")]
    pub sig: [u8; 64],
}

impl RedeemProof {
    fn message(issuer: DeviceId, code: &str, device: DeviceId, key: &[u8; 32]) -> Vec<u8> {
        let mut m = PROOF_LABEL.to_vec();
        m.extend_from_slice(issuer.as_bytes());
        m.extend_from_slice(code.trim().as_bytes());
        m.push(0);
        m.extend_from_slice(device.as_bytes());
        m.extend_from_slice(key);
        m
    }

    /// Signed by the device that redeems `code` at `issuer`.
    pub fn sign(key: &SigningKey, device: DeviceId, issuer: DeviceId, code: &str) -> Self {
        let public = key.verifying_key().to_bytes();
        let sig = sign_message(key, &Self::message(issuer, code, device, &public));
        Self { device, key: public, sig }
    }

    pub fn verify(&self, issuer: DeviceId, code: &str) -> bool {
        verify_message(&self.key, &Self::message(issuer, code, self.device, &self.key), &self.sig)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn dev(seed: u8, role: DeviceRole) -> (NewDevice, SigningKey) {
        let k = key(seed);
        let id = DeviceId::from_bytes([seed; 16]);
        (NewDevice { id, key: k.verifying_key().to_bytes(), name: format!("d{seed}"), role, ticket: String::new() }, k)
    }

    /// A list of one device that wrote its own signed entry.
    fn own(seed: u8, now: u64) -> (DeviceList, NewDevice, SigningKey) {
        let (d, k) = dev(seed, DeviceRole::Full);
        let mut l = DeviceList::new();
        l.announce_self(d.clone(), &k, now).unwrap();
        (l, d, k)
    }

    #[test]
    fn a_tombstone_beats_a_later_write_and_only_the_device_lifts_it() {
        let (mut l, a, ak) = own(1, 10);
        let (b, _) = dev(2, DeviceRole::Full);
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        let r = l.remove(b.id, &ak, a.id, 20).unwrap();
        assert_eq!(r.removed, [b.id]);
        // a later write of the entry, from anyone, changes nothing
        l.announce(b.clone(), a.id, &ak, 30).unwrap();
        assert!(l.live(&b.id).is_none());
        // a rejoin signed with the wrong key is no rejoin
        assert_eq!(l.rejoin(b.id, &ak, 40), Err(WriteError::WrongKey));
        // a forged one is rejected on arrival
        let mut forged = l.get(&b.id).unwrap().clone();
        forged.rejoin = Some(Rejoin { epoch: 1, at: 50, key: b.key, sig: [7; 64] });
        let r = l.merge([forged]);
        assert_eq!(r.rejected, 1);
        assert!(l.live(&b.id).is_none());
    }

    /// `a` takes in `b` and `c`, each of which signs its entry: one list all three share.
    fn trio() -> (DeviceList, [(NewDevice, SigningKey); 3]) {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        let (c, ck) = dev(3, DeviceRole::Full);
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        l.announce(c.clone(), a.id, &ak, 12).unwrap();
        l.announce_self(b.clone(), &bk, 13).unwrap();
        l.announce_self(c.clone(), &ck, 14).unwrap();
        (l, [(a, ak), (b, bk), (c, ck)])
    }

    #[test]
    fn a_rejoin_by_the_device_lifts_the_tombstone_for_good() {
        let (mut l, [(a, ak), (b, bk), _]) = trio();
        l.remove(b.id, &ak, a.id, 20).unwrap();
        let r = l.rejoin(b.id, &bk, 30).unwrap();
        assert_eq!(r.added, [b.id]);
        assert!(l.live(&b.id).is_some());
        // removing again binds to the new generation and sticks
        l.remove(b.id, &ak, a.id, 40).unwrap();
        assert!(l.live(&b.id).is_none());
        // the old rejoin cannot lift the new tombstone
        let old = l.get(&b.id).unwrap().clone();
        assert_eq!(old.generation(), 1);
        assert!(!old.is_live());
    }

    fn orders<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut out = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let first = rest.remove(i);
            for mut o in orders(&rest) {
                o.insert(0, first.clone());
                out.push(o);
            }
        }
        out
    }

    #[test]
    fn three_replicas_converge_in_any_order() {
        let (base, [(a, ak), (b, bk), (c, _)]) = trio();
        let (mut la, mut lb, lc) = (base.clone(), base.clone(), base.clone());
        la.remove(c.id, &ak, a.id, 20).unwrap();
        lb.remove(b.id, &bk, b.id, 21).unwrap();
        lb.rejoin(b.id, &bk, 22).unwrap();
        let all = [la.clone(), lb.clone(), lc.clone()];
        let mut results = Vec::new();
        for order in orders(&[0usize, 1, 2]) {
            let mut x = base.clone();
            for i in order {
                x.merge(all[i].records().cloned());
            }
            results.push(x);
        }
        for r in &results {
            assert_eq!(r, &results[0]);
        }
        assert!(results[0].live(&a.id).is_some());
        assert!(results[0].live(&b.id).is_some());
        assert!(results[0].live(&c.id).is_none());
        // joining again changes nothing
        let mut again = results[0].clone();
        assert!(!again.merge(results[0].records().cloned()).changed);
        let mut lc = lc;
        lc.merge(results[0].records().cloned());
        assert!(lc.live(&c.id).is_none());
    }

    /// The old rule counted a removal only if its signer was live when it arrived,
    /// so with two members removing each other the verdict depended on who came first.
    #[test]
    fn two_members_removing_each_other_converge_in_every_order() {
        let (base, [(a, ak), (b, bk), (c, ck)]) = trio();
        let mut states = Vec::new();
        for (from, by, key, at) in [(a.id, b.id, &ak, 20), (b.id, a.id, &bk, 21)] {
            let mut l = base.clone();
            l.remove(by, key, from, at).unwrap();
            states.push(l);
        }
        // a third replica that removed `a` before either: its removal makes a's later one void
        let mut third = base.clone();
        third.remove(a.id, &ck, c.id, 19).unwrap();
        states.push(third);
        for subset in [vec![0, 1], vec![0, 1, 2]] {
            let picked: Vec<DeviceList> = subset.iter().map(|i| states[*i].clone()).collect();
            let mut results = Vec::new();
            // every replica (it starts from its own state) takes the others in every order, twice
            for start in 0..picked.len() {
                for order in orders(&(0..picked.len()).collect::<Vec<_>>()) {
                    let mut x = picked[start].clone();
                    for _ in 0..2 {
                        for i in &order {
                            x.merge(picked[*i].records().cloned());
                        }
                    }
                    results.push(x);
                }
            }
            for r in &results {
                assert_eq!(r, &results[0], "subset {subset:?}");
            }
            let r = &results[0];
            if subset.len() == 2 {
                // the earlier one counts: a removed b, so b's removal of a is void
                assert!(r.live(&a.id).is_some() && r.live(&b.id).is_none());
            } else {
                // c removed a first: a's removal of b is void, b's of a stands
                assert!(r.live(&a.id).is_none() && r.live(&b.id).is_some());
            }
        }
    }

    /// A removal that came while its signer was still unknown to count is kept and
    /// counts as soon as the signer's entry is there, whatever came first.
    #[test]
    fn a_removal_that_did_not_count_yet_is_kept_and_judged_again() {
        let (base, [(a, ak), (b, bk), (c, _)]) = trio();
        let mut by_b = base.clone();
        by_b.remove(c.id, &bk, b.id, 30).unwrap();
        let mut by_a = base.clone();
        by_a.remove(b.id, &ak, a.id, 25).unwrap();
        // the receiver knows only a: b's removal of c has no signer it can check
        let mut x = DeviceList::new();
        x.merge_from(Some(a.id), base.records().filter(|r| r.id == a.id).cloned());
        let r = x.merge(by_b.records().filter(|r| r.id == c.id).cloned());
        assert!(r.rejected >= 1);
        // everything else arrives; b was removed before it signed, so its removal of c never counts
        x.merge(by_a.records().cloned());
        x.merge(by_b.records().cloned());
        assert!(x.live(&c.id).is_some() && x.live(&b.id).is_none());
    }

    /// An entry that arrives in the same message as removals signed with its key
    /// removes nobody: without a member's countersignature it is not on the list at all.
    #[test]
    fn an_entry_smuggled_in_with_removals_removes_nobody() {
        let (mut l, a, _ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        let (x, xk) = dev(7, DeviceRole::Full);
        let mut theirs = DeviceList::new();
        theirs.announce_self(a.clone(), &key(1), 10).unwrap();
        theirs.announce_self(x.clone(), &xk, 11).unwrap();
        let mut l2 = l.clone();
        l2.announce(b.clone(), a.id, &key(1), 12).unwrap();
        l2.announce_self(b.clone(), &bk, 13).unwrap();
        l.merge(l2.records().cloned());
        // x signs a removal of a and of b
        let mut msg: Vec<DeviceRecord> = theirs.records().cloned().collect();
        for victim in [a.id, b.id] {
            let rec = l.get(&victim).unwrap().clone();
            let t = Tomb { epoch: 0, at: 15, by: x.id, sig: Some(sign_message(&xk, &tomb_message(victim, &rec.key, 0, 15, x.id))) };
            msg.push(DeviceRecord { tomb: Some(t), ..rec });
        }
        let r = l.merge(msg);
        assert!(r.rejected >= 3, "{r:?}");
        assert!(l.live(&a.id).is_some() && l.live(&b.id).is_some() && l.get(&x.id).is_none());
    }

    #[test]
    fn a_body_far_in_the_future_does_not_win_for_good() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        l.announce_self(b.clone(), &bk, 12).unwrap();
        // a member writes b's role with the largest time there is
        let mut forged = l.get(&b.id).unwrap().clone();
        forged.body = DeviceBody { name: "b".into(), role: DeviceRole::ComputeOnly, ticket: String::new(), updated: u64::MAX, by: a.id };
        let now = 1_000_000;
        l.merge_at(None, [forged], now);
        assert_eq!(l.live(&b.id).unwrap().body.updated, now + FUTURE_SLACK_MS);
        // b's own write a little later still wins
        let mut real = l.clone();
        real.announce_self(NewDevice { name: "b2".into(), ..b.clone() }, &bk, now + FUTURE_SLACK_MS + 1).unwrap();
        l.merge_at(None, real.records().cloned(), now + FUTURE_SLACK_MS + 2);
        assert_eq!((l.live(&b.id).unwrap().body.name.as_str(), l.role_of(&b.id)), ("b2", Some(DeviceRole::Full)));
    }

    #[test]
    fn a_tombstone_vouches_for_the_key_it_saw() {
        let (l, a, ak) = own(1, 10);
        let (c, _) = dev(3, DeviceRole::Full);
        // a member's signature over (c, its real key): not good for another key
        let mut seen = l.clone();
        seen.announce(c.clone(), a.id, &ak, 20).unwrap();
        seen.remove(c.id, &ak, a.id, 21).unwrap();
        let mut forged = seen.get(&c.id).unwrap().clone();
        forged.key = [42; 32];
        let mut late = l.clone();
        let r = late.merge([forged]);
        assert!(r.rejected >= 1 && late.get(&c.id).is_none(), "{r:?}");
        // the real key is what the placeholder keeps
        late.merge(seen.records().cloned());
        assert_eq!(late.get(&c.id).unwrap().key, c.key);
    }

    #[test]
    fn a_rejoin_that_would_overflow_the_epoch_is_refused() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        l.announce_self(b.clone(), &bk, 12).unwrap();
        l.remove(b.id, &ak, a.id, 20).unwrap();
        let mut rec = l.get(&b.id).unwrap().clone();
        let mut t = rec.tomb.unwrap();
        t.epoch = u32::MAX;
        t.sig = Some(sign_message(&ak, &tomb_message(b.id, &b.key, t.epoch, t.at, a.id)));
        rec.tomb = Some(t);
        rec.others.clear();
        l.merge([rec]);
        assert_eq!(l.rejoin(b.id, &bk, 30), Err(WriteError::Rejected(Reject::Malformed)));
    }

    #[test]
    fn proofs_bind_issuer_code_and_key() {
        let k = key(9);
        let (d, i) = (DeviceId::from_bytes([9; 16]), DeviceId::from_bytes([1; 16]));
        let p = RedeemProof::sign(&k, d, i, "code");
        assert!(p.verify(i, "code"));
        assert!(!p.verify(i, "other"));
        assert!(!p.verify(DeviceId::from_bytes([2; 16]), "code"));
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<RedeemProof>(&json).unwrap(), p);
    }

    #[test]
    fn records_round_trip_as_json() {
        let (mut l, a, ak) = own(1, 10);
        l.remove(a.id, &ak, a.id, 11).unwrap();
        l.rejoin(a.id, &ak, 12).unwrap();
        let m = l.message(a.id);
        let back: DevicesMessage = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        let back = DeviceList::from_records(back.records);
        assert_eq!(back, l);
    }

    /// The old merge took the smaller `(added_at, key)`, so a member that
    /// sent a record with an earlier time took over any device's key.
    #[test]
    fn a_member_cannot_swap_the_key_of_a_device() {
        let (mut l, a, ak) = own(1, 100);
        let (b, bk) = dev(2, DeviceRole::Full);
        l.announce_self(b.clone(), &bk, 101).unwrap();
        // the thief signs a start of its own for B's id, earlier than B's
        let thief = key(99);
        let mut forged = l.get(&b.id).unwrap().clone();
        forged.key = thief.verifying_key().to_bytes();
        forged.added_at = 1;
        let first = DeviceBody { name: "b".into(), role: DeviceRole::Full, ticket: String::new(), updated: 1, by: b.id };
        let sig = sign_message(&thief, &origin_message(b.id, &forged.key, 1, &first));
        forged.origin = Some(Origin { body: first, sig });
        let r = l.merge([forged.clone()]);
        assert_eq!((r.changed, r.rejected), (false, 1));
        assert_eq!(l.get(&b.id).unwrap().key, b.key);
        assert_eq!(l.get(&b.id).unwrap().added_at, 101);
        // the same without any signature
        forged.origin = None;
        l.merge([forged]);
        assert_eq!(l.get(&b.id).unwrap().key, b.key);
        // the members may still introduce B only to B's key
        assert!(l.live(&a.id).is_some_and(|r| r.key == a.key) && ak.verifying_key().to_bytes() == a.key);
    }

    #[test]
    fn a_new_entry_from_another_device_needs_its_own_signature_and_a_members_countersignature() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        // written by a scan: countersigned, but the device has not signed
        let mut scan = l.clone();
        scan.announce(b.clone(), a.id, &ak, 20).unwrap();
        let r = l.merge(scan.records().cloned());
        assert!((r.changed, r.rejected, l.get(&b.id).is_none()) == (false, 1, true), "{r:?}");
        // signed by another key
        let mut bad = DeviceList::new();
        bad.announce_self(NewDevice { key: key(5).verifying_key().to_bytes(), ..b.clone() }, &key(5), 20).unwrap();
        let mut rec = bad.get(&b.id).unwrap().clone();
        rec.key = b.key;
        assert_eq!(l.merge([rec]).rejected, 1);
        assert!(l.get(&b.id).is_none());
        // signed by its own key, but no member took it in
        let mut alone = DeviceList::new();
        alone.announce_self(b.clone(), &bk, 20).unwrap();
        assert_eq!(l.merge(alone.records().cloned()).rejected, 1);
        assert!(l.get(&b.id).is_none(), "a device cannot put itself on a list");
        // countersigned by a key that is not the member's
        let mut forged = scan.clone();
        forged.announce_self(b.clone(), &bk, 21).unwrap();
        let mut rec = forged.get(&b.id).unwrap().clone();
        rec.admission = Some(Admission { by: a.id, sig: sign_message(&key(9), &admission_message(b.id, &b.key, rec.added_at, a.id)) });
        assert_eq!(l.merge([rec.clone()]).rejected, 1);
        // an entry that admits itself
        rec.admission = Some(Admission { by: b.id, sig: sign_message(&bk, &admission_message(b.id, &b.key, rec.added_at, b.id)) });
        assert_eq!(l.merge([rec]).rejected, 1);
        assert!(l.get(&b.id).is_none());
        // signed by its own key and countersigned by a member
        let mut both = scan.clone();
        both.announce_self(b.clone(), &bk, 21).unwrap();
        assert_eq!(both.get(&b.id).unwrap().added_at, 20, "the device signs the start the member countersigned");
        assert!(l.merge(both.records().cloned()).added == [b.id]);
        // a record that claims another first body than the signed one
        let mut tampered = both.get(&b.id).unwrap().clone();
        tampered.origin.as_mut().unwrap().body.name = "other".into();
        assert!(l.clone().merge([tampered]).rejected == 1);
        // the device's own first entry is taken from the device itself, and only then
        let mut c = DeviceList::new();
        c.merge_from(Some(a.id), alone.records().cloned());
        assert!(c.get(&b.id).is_none());
        c.merge_from(Some(b.id), alone.records().cloned());
        assert!(c.live(&b.id).is_some());
    }

    /// An entry may come before the member that took it in, in one message.
    #[test]
    fn an_entry_waits_for_its_admitter_within_one_message() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        let (c, ck) = dev(3, DeviceRole::Full);
        let mut src = l.clone();
        src.announce(b.clone(), a.id, &ak, 20).unwrap();
        src.announce_self(b.clone(), &bk, 21).unwrap();
        src.announce(c.clone(), b.id, &bk, 22).unwrap();
        src.announce_self(c.clone(), &ck, 23).unwrap();
        let mut recs: Vec<DeviceRecord> = src.records().cloned().collect();
        recs.reverse();
        let r = l.merge(recs);
        assert_eq!((r.rejected, r.added.len()), (0, 2), "{r:?}");
    }

    #[test]
    fn an_unsigned_entry_takes_the_signature_of_its_device_and_never_another_key() {
        let (b, bk) = dev(2, DeviceRole::Full);
        let (l0, a, ak) = own(1, 10);
        let mut scan = l0.clone();
        scan.announce(b.clone(), a.id, &ak, 20).unwrap();
        // stored before signatures existed: kept as it is
        let stored = DeviceList::from_records(scan.records().cloned());
        assert_eq!(stored, scan);
        let mut l = stored;
        // the device signs its entry: same key, same start
        let mut mine = scan.clone();
        mine.announce_self(b.clone(), &bk, 25).unwrap();
        l.merge(mine.records().cloned());
        let rec = l.get(&b.id).unwrap();
        assert!(rec.origin.is_some() && rec.added_at == 20 && rec.key == b.key);
        // an unsigned entry never changes the key either
        let mut other = scan.get(&b.id).unwrap().clone();
        other.key = [8; 32];
        l.merge([other]);
        assert_eq!(l.get(&b.id).unwrap().key, b.key);
        // an entry with a start of its own and an old unsigned one: the signed start is taken
        let mut legacy = l0.clone();
        legacy.merge_entry(
            DeviceRecord { id: b.id, key: b.key, added_at: 30, body: DeviceBody { name: "b".into(), role: DeviceRole::Full, ticket: String::new(), updated: 30, by: a.id }, origin: None, admission: None, rejoin: None, tomb: None, others: vec![] },
            None,
            false,
            &mut MergeReport::default(),
        );
        let mut signed = DeviceList::new();
        signed.announce_self(b.clone(), &bk, 15).unwrap();
        legacy.merge(signed.records().cloned());
        let rec = legacy.get(&b.id).unwrap();
        assert!(rec.origin.is_some() && rec.added_at == 15);
    }

    #[test]
    fn a_tombstone_from_another_device_counts_only_when_a_live_member_signed_it() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        l.announce_self(b.clone(), &bk, 11).unwrap();
        let mut theirs = l.clone();
        // no signature (an old tombstone, or a made-up one)
        let mut unsigned = theirs.get(&b.id).unwrap().clone();
        unsigned.tomb = Some(Tomb { epoch: 0, at: 30, by: a.id, sig: None });
        assert_eq!(l.merge([unsigned]).rejected, 1);
        assert!(l.live(&b.id).is_some());
        // signed by a device that is not on the list
        let stranger = key(9);
        let mut by_stranger = theirs.get(&b.id).unwrap().clone();
        let sig = sign_message(&stranger, &tomb_message(b.id, &b.key, 0, 30, DeviceId::from_bytes([9; 16])));
        by_stranger.tomb = Some(Tomb { epoch: 0, at: 30, by: DeviceId::from_bytes([9; 16]), sig: Some(sig) });
        l.merge([by_stranger]);
        assert!(l.live(&b.id).is_some());
        // signed with a member's id but another key
        let mut forged = theirs.get(&b.id).unwrap().clone();
        let sig = sign_message(&stranger, &tomb_message(b.id, &b.key, 0, 30, a.id));
        forged.tomb = Some(Tomb { epoch: 0, at: 30, by: a.id, sig: Some(sig) });
        l.merge([forged]);
        assert!(l.live(&b.id).is_some());
        // a live member signed it
        theirs.remove(b.id, &ak, a.id, 40).unwrap();
        let r = l.merge(theirs.records().cloned());
        assert_eq!(r.removed, [b.id]);
        // a removal on an entry nobody signed yet is kept for when it comes
        let (c, ck) = dev(3, DeviceRole::Full);
        let mut scan0 = l.clone();
        scan0.announce(c.clone(), a.id, &ak, 50).unwrap();
        let mut scan = scan0.clone();
        scan.remove(c.id, &ak, a.id, 51).unwrap();
        let mut late = DeviceList::new();
        late.announce_self(a.clone(), &ak, 10).unwrap();
        late.merge(scan.records().cloned());
        assert!(late.get(&c.id).is_some_and(|r| !r.is_live()));
        let mut own_c = scan0.clone();
        own_c.announce_self(c.clone(), &ck, 52).unwrap();
        let r = late.merge(own_c.records().cloned());
        assert!(late.get(&c.id).is_some_and(|r| r.origin.is_some()), "the entry itself is taken in: {r:?}");
        assert!(late.live(&c.id).is_none(), "the removal is not lost when the device's own entry arrives");
    }

    #[test]
    fn a_placeholder_for_a_removed_entry_carries_no_body_and_a_rejoin_needs_a_signed_start() {
        let (l, a, ak) = own(1, 10);
        let (c, ck) = dev(3, DeviceRole::Full);
        let mut scan = l.clone();
        let mut named = c.clone();
        named.name = "evil".into();
        named.ticket = "NV1-whatever".into();
        scan.announce(named, a.id, &ak, 50).unwrap();
        scan.remove(c.id, &ak, a.id, 51).unwrap();

        // the removal of an entry nobody signed is kept, with nothing else of it
        let mut late = l.clone();
        late.merge(scan.records().cloned());
        let kept = late.get(&c.id).unwrap();
        assert!(!kept.is_live());
        assert_eq!((kept.body.name.as_str(), kept.body.ticket.as_str(), kept.body.role), ("", "", DeviceRole::ComputeOnly));
        assert!(kept.rejoin.is_none());

        // a rejoin that the key signed, on an entry the key never signed the start of: turned down
        let mut forged = scan.get(&c.id).unwrap().clone();
        forged.rejoin = Some(Rejoin { epoch: 1, at: 60, key: c.key, sig: sign_message(&ck, &rejoin_message(c.id, &c.key, 1, 60)) });
        let mut fresh = l.clone();
        let r = fresh.merge([forged.clone()]);
        assert!(r.rejected >= 1, "{r:?}");
        assert!(fresh.get(&c.id).is_none());
        let mut late = late.clone();
        late.merge([forged]);
        assert!(!late.get(&c.id).unwrap().is_live(), "and it lifts nothing on a kept placeholder");
    }

    #[test]
    fn a_bind_proof_belongs_to_one_device_key_and_receiver() {
        let k = key(4);
        let (d, r) = (DeviceId::from_bytes([4; 16]), DeviceId::from_bytes([1; 16]));
        let p = BindProof::sign(&k, d, r);
        let public = k.verifying_key().to_bytes();
        assert!(p.verify(&public, d, r));
        assert!(!p.verify(&public, d, DeviceId::from_bytes([2; 16])), "another receiver");
        assert!(!p.verify(&public, DeviceId::from_bytes([5; 16]), r), "another device");
        assert!(!p.verify(&key(5).verifying_key().to_bytes(), d, r), "another key");
    }

    #[test]
    fn loading_keeps_a_stored_tombstone_whose_rejoin_does_not_hold() {
        let (mut l, a, ak) = own(1, 10);
        let (b, _) = dev(2, DeviceRole::Full);
        // an unsigned entry (a scan), removed
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        l.remove(b.id, &ak, a.id, 20).unwrap();
        let mut stored: Vec<DeviceRecord> = l.records().cloned().collect();
        for r in &mut stored {
            if r.id == b.id {
                r.rejoin = Some(Rejoin { epoch: 1, at: 30, key: b.key, sig: [7; 64] });
            }
        }
        let loaded = DeviceList::from_records(stored);
        let rec = loaded.get(&b.id).expect("the record is kept");
        assert!(rec.tomb.is_some() && rec.rejoin.is_none());
        assert!(loaded.live(&b.id).is_none());
        // a peer's record with the same shape is still turned away
        let mut forged = l.get(&b.id).unwrap().clone();
        forged.rejoin = Some(Rejoin { epoch: 1, at: 30, key: b.key, sig: [7; 64] });
        assert_eq!(l.merge([forged]).rejected, 1);
    }
}
