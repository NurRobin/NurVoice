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
//!   signature over `(id, key, added_at, first body)`; unsigned new entries
//!   are dropped. An entry written here by a scan stays unsigned until the
//!   device signs it (same key, then it takes the signed `added_at`); an
//!   entry stored before signatures existed keeps its key the same way. An
//!   arriving record with another key for a known device is ignored.
//! - **Body** (name, role, ticket): last writer wins by `(updated, by)`.
//! - **Tombstone**: removes the device. It is bound to a generation `epoch`:
//!   the generation of the entry it removed, and signed by the removing
//!   device; one that arrives from another device counts only when a live
//!   member of the local list signed it.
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

const REJOIN_LABEL: &[u8] = b"nurvoice-rejoin-v1\0";
const ORIGIN_LABEL: &[u8] = b"nurvoice-origin-v1\0";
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
/// `sig` is the signature of `by` over `(id, epoch, at, by)`; a tombstone
/// from before signatures existed has none and is kept, never passed on.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Tomb {
    pub epoch: u32,
    pub at: u64,
    pub by: DeviceId,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_hex_sig")]
    pub sig: Option<[u8; 64]>,
}

/// The device's own signature over its first entry: `(id, key, added_at)`
/// of the record and the body the entry started with.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Origin {
    pub body: DeviceBody,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejoin: Option<Rejoin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tomb: Option<Tomb>,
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

fn tomb_message(id: DeviceId, epoch: u32, at: u64, by: DeviceId) -> Vec<u8> {
    let mut m = TOMB_LABEL.to_vec();
    m.extend_from_slice(id.as_bytes());
    m.extend_from_slice(&epoch.to_be_bytes());
    m.extend_from_slice(&at.to_be_bytes());
    m.extend_from_slice(by.as_bytes());
    m
}

impl DeviceRecord {
    /// The record's own signature over its start is there and holds.
    fn origin_valid(&self) -> bool {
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
    /// the tombstone and the signed start, but no rejoin and a body that
    /// any real one outranks, so it never comes alive and carries nothing
    /// the device did not sign.
    fn placeholder(&self) -> DeviceRecord {
        DeviceRecord {
            body: DeviceBody { name: String::new(), role: DeviceRole::ComputeOnly, ticket: String::new(), updated: 0, by: self.id },
            rejoin: None,
            ..self.clone()
        }
    }

    /// Joins `o` (same device, same key, checked) into `self`; true when
    /// `self` changed. The key never changes; `added_at` only moves to that
    /// of a valid signed start (the smallest of them).
    fn join(&mut self, o: &DeviceRecord) -> bool {
        let before = self.clone();
        if let Some(oo) = &o.origin
            && self.origin.as_ref().is_none_or(|m| (o.added_at, oo.sig) < (self.added_at, m.sig))
        {
            self.added_at = o.added_at;
            self.origin = o.origin.clone();
        }
        if o.body.rank() > self.body.rank() {
            self.body = o.body.clone();
        }
        if let Some(r) = &o.rejoin
            && self.rejoin.as_ref().is_none_or(|m| (r.epoch, r.at, r.sig) > (m.epoch, m.at, m.sig))
        {
            self.rejoin = Some(r.clone());
        }
        if let Some(t) = &o.tomb {
            self.join_tomb(t);
        }
        *self != before
    }

    fn join_tomb(&mut self, t: &Tomb) -> bool {
        let newer = self.tomb.as_ref().is_none_or(|m| (t.epoch, t.at, t.by, t.sig) > (m.epoch, m.at, m.by, m.sig));
        if newer {
            self.tomb = Some(*t);
        }
        newer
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

    /// Joins records that came from another device. An entry that is new
    /// here must carry the device's own signature; a record with another key
    /// for a known device is ignored; a tombstone counts only when a live
    /// member of this list signed it. Entries go in first, tombstones after,
    /// so the order within `records` does not matter.
    pub fn merge(&mut self, records: impl IntoIterator<Item = DeviceRecord>) -> MergeReport {
        let records: Vec<DeviceRecord> = records.into_iter().collect();
        let before: BTreeMap<DeviceId, bool> = self.records.iter().map(|(i, r)| (*i, r.is_live())).collect();
        let mut report = MergeReport::default();
        for rec in &records {
            // an unsigned new entry with a removal on it waits for the second pass
            if rec.tomb.is_some() && !self.records.contains_key(&rec.id) && !rec.origin_valid() {
                continue;
            }
            let mut bare = rec.clone();
            bare.tomb = None;
            self.merge_one(bare, false, &mut report);
        }
        for rec in &records {
            let Some(t) = rec.tomb else { continue };
            if !self.tomb_counts(rec.id, &t) {
                report.rejected += 1;
                continue;
            }
            let room = self.records.len() < MAX_DEVICES;
            match self.records.get_mut(&rec.id) {
                Some(mine) => report.changed |= mine.join_tomb(&t),
                // an entry nobody signed yet, but a member signed its removal:
                // kept, so the removal is not lost when the device's own entry
                // arrives later
                None if room && rec.check().is_ok() => {
                    self.records.insert(rec.id, rec.placeholder());
                    report.changed = true;
                }
                None => report.rejected += 1,
            }
        }
        report.set_liveness(&before, &self.records);
        report
    }

    /// A tombstone of `id` that arrived: signed by a live member of the list.
    fn tomb_counts(&self, id: DeviceId, t: &Tomb) -> bool {
        let (Some(sig), Some(by)) = (t.sig, self.live(&t.by)) else { return false };
        verify_message(&by.key, &tomb_message(id, t.epoch, t.at, t.by), &sig)
    }

    /// One record. `local`: written here or read from storage, so a new
    /// entry needs no signature.
    fn merge_one(&mut self, rec: DeviceRecord, local: bool, report: &mut MergeReport) {
        if rec.check().is_err() {
            report.rejected += 1;
            return;
        }
        let id = rec.id;
        let full = self.records.len() >= MAX_DEVICES;
        match self.records.get_mut(&id) {
            Some(mine) if mine.key != rec.key => report.rejected += 1,
            Some(mine) => report.changed |= mine.join(&rec),
            None if !local && !rec.origin_valid() => report.rejected += 1,
            None if full => report.rejected += 1,
            None => {
                self.records.insert(id, rec);
                report.changed = true;
            }
        }
    }

    /// A write made here: one record, report of its own.
    fn write(&mut self, rec: DeviceRecord) -> MergeReport {
        let before: BTreeMap<DeviceId, bool> = self.records.iter().map(|(i, r)| (*i, r.is_live())).collect();
        let mut report = MergeReport::default();
        self.merge_one(rec, true, &mut report);
        report.set_liveness(&before, &self.records);
        report
    }

    /// Writes (or updates) a device's entry as this node's own write (a
    /// scan of it): unsigned, until the device signs its own entry. A key
    /// that differs from the one on the list is not taken: the first key stays.
    pub fn announce(&mut self, d: NewDevice, by: DeviceId, now_ms: u64) -> Result<MergeReport, WriteError> {
        let (key, added_at, origin) = match self.records.get(&d.id) {
            Some(r) => (r.key, r.added_at, r.origin.clone()),
            None => (d.key, now_ms, None),
        };
        let rec = DeviceRecord {
            id: d.id,
            key,
            added_at,
            body: DeviceBody { name: d.name, role: d.role, ticket: d.ticket, updated: now_ms, by },
            origin,
            rejoin: None,
            tomb: None,
        };
        rec.check().map_err(WriteError::Rejected)?;
        let r = self.write(rec);
        if r.rejected > 0 { Err(WriteError::Rejected(Reject::ListFull)) } else { Ok(r) }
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
        let (key_bytes, added_at, origin) = match self.records.get(&id) {
            Some(r) if r.key != d.key => return Err(WriteError::WrongKey),
            Some(r) => (r.key, r.added_at, r.origin.clone()),
            None => (d.key, now_ms, None),
        };
        let origin = origin.unwrap_or_else(|| {
            let sig = sign_message(key, &origin_message(id, &key_bytes, added_at, &body));
            Origin { body: body.clone(), sig }
        });
        let rec = DeviceRecord { id, key: key_bytes, added_at, body, origin: Some(origin), rejoin: None, tomb: None };
        rec.check().map_err(WriteError::Rejected)?;
        let r = self.write(rec);
        if r.rejected > 0 { Err(WriteError::Rejected(Reject::ListFull)) } else { Ok(r) }
    }

    /// Removes a device, signed by `by` with `key`: the tombstone beats
    /// every later write that is not the device's own rejoin.
    pub fn remove(&mut self, id: DeviceId, key: &SigningKey, by: DeviceId, now_ms: u64) -> Result<MergeReport, WriteError> {
        let rec = self.records.get(&id).ok_or(WriteError::Unknown)?;
        let epoch = rec.generation();
        let sig = sign_message(key, &tomb_message(id, epoch, now_ms, by));
        let mut t = rec.clone();
        t.tomb = Some(Tomb { epoch, at: now_ms, by, sig: Some(sig) });
        Ok(self.write(t))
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
        let epoch = tomb.epoch.max(rec.generation()) + 1;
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
            l.merge_one(rec, true, &mut report);
        }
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
        l.announce(b.clone(), a.id, 11).unwrap();
        let r = l.remove(b.id, &ak, a.id, 20).unwrap();
        assert_eq!(r.removed, [b.id]);
        // a later write of the entry, from anyone, changes nothing
        l.announce(b.clone(), a.id, 30).unwrap();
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

    #[test]
    fn a_rejoin_by_the_device_lifts_the_tombstone_for_good() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        // b signed its own start: only such an entry can carry a rejoin
        let mut theirs = DeviceList::new();
        theirs.announce_self(b.clone(), &bk, 11).unwrap();
        l.merge(theirs.records().cloned());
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

    #[test]
    fn three_replicas_converge_in_any_order() {
        let (mut la, a, ak) = own(1, 10);
        let (mut lb, b, bk) = own(2, 11);
        let (mut lc, c, _) = own(3, 12);
        // each learns of the others the way a scan or an exchange tells it
        la.merge(lc.records().cloned());
        lb.merge(la.records().cloned());
        la.merge(lb.records().cloned());
        la.remove(c.id, &ak, a.id, 20).unwrap();
        lb.remove(b.id, &bk, b.id, 21).unwrap();
        lb.rejoin(b.id, &bk, 22).unwrap();
        let all = [la.clone(), lb.clone(), lc.clone()];
        let orders: [[usize; 3]; 6] = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
        let mut results = Vec::new();
        for order in orders {
            let mut x = DeviceList::new();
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
        lc.merge(results[0].records().cloned());
        assert!(lc.live(&c.id).is_none());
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
    fn a_new_entry_from_another_device_needs_the_signature_of_its_own_key() {
        let (mut l, ..) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        // written by a scan: unsigned
        let mut scan = DeviceList::new();
        scan.announce(b.clone(), DeviceId::from_bytes([1; 16]), 20).unwrap();
        let r = l.merge(scan.records().cloned());
        assert!((r.changed, r.rejected, l.get(&b.id).is_none()) == (false, 1, true), "{r:?}");
        // signed by another key
        let mut bad = DeviceList::new();
        bad.announce_self(NewDevice { key: key(5).verifying_key().to_bytes(), ..b.clone() }, &key(5), 20).unwrap();
        let mut rec = bad.get(&b.id).unwrap().clone();
        rec.key = b.key;
        assert_eq!(l.merge([rec]).rejected, 1);
        assert!(l.get(&b.id).is_none());
        // signed by its own key
        let mut own_list = DeviceList::new();
        own_list.announce_self(b.clone(), &bk, 20).unwrap();
        assert!(l.merge(own_list.records().cloned()).added == [b.id]);
        // a record that claims another first body than the signed one
        let mut tampered = own_list.get(&b.id).unwrap().clone();
        tampered.origin.as_mut().unwrap().body.name = "other".into();
        assert!(DeviceList::new().merge([tampered]).rejected == 1);
    }

    #[test]
    fn an_unsigned_entry_takes_the_signature_of_its_device_and_never_another_key() {
        let (b, bk) = dev(2, DeviceRole::Full);
        let mut scan = DeviceList::new();
        scan.announce(b.clone(), DeviceId::from_bytes([1; 16]), 20).unwrap();
        // stored before signatures existed: kept as it is
        let stored = DeviceList::from_records(scan.records().cloned());
        assert_eq!(stored, scan);
        let mut l = stored;
        // the device signs its entry: same key, and the signed time
        let mut mine = DeviceList::new();
        mine.announce_self(b.clone(), &bk, 15).unwrap();
        l.merge(mine.records().cloned());
        let rec = l.get(&b.id).unwrap();
        assert!(rec.origin.is_some() && rec.added_at == 15 && rec.key == b.key);
        // an unsigned entry never changes the key either
        let mut other = scan.get(&b.id).unwrap().clone();
        other.key = [8; 32];
        l.merge([other]);
        assert_eq!(l.get(&b.id).unwrap().key, b.key);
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
        let sig = sign_message(&stranger, &tomb_message(b.id, 0, 30, DeviceId::from_bytes([9; 16])));
        by_stranger.tomb = Some(Tomb { epoch: 0, at: 30, by: DeviceId::from_bytes([9; 16]), sig: Some(sig) });
        l.merge([by_stranger]);
        assert!(l.live(&b.id).is_some());
        // signed with a member's id but another key
        let mut forged = theirs.get(&b.id).unwrap().clone();
        let sig = sign_message(&stranger, &tomb_message(b.id, 0, 30, a.id));
        forged.tomb = Some(Tomb { epoch: 0, at: 30, by: a.id, sig: Some(sig) });
        l.merge([forged]);
        assert!(l.live(&b.id).is_some());
        // a live member signed it
        theirs.remove(b.id, &ak, a.id, 40).unwrap();
        let r = l.merge(theirs.records().cloned());
        assert_eq!(r.removed, [b.id]);
        // a removal on an entry nobody signed yet is kept for when it comes
        let (c, ck) = dev(3, DeviceRole::Full);
        let mut scan = l.clone();
        scan.announce(c.clone(), a.id, 50).unwrap();
        scan.remove(c.id, &ak, a.id, 51).unwrap();
        let mut late = DeviceList::new();
        late.announce_self(a.clone(), &ak, 10).unwrap();
        late.merge(scan.records().cloned());
        assert!(late.get(&c.id).is_some_and(|r| !r.is_live()));
        let mut own_c = DeviceList::new();
        own_c.announce_self(c.clone(), &ck, 49).unwrap();
        late.merge(own_c.records().cloned());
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
        scan.announce(named, a.id, 50).unwrap();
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
        l.announce(b.clone(), a.id, 11).unwrap();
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
