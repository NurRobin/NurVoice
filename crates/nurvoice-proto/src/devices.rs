//! The device list: which devices belong together, replicated like data.
//!
//! One record per device: name, device id, device key (the Ed25519 key of
//! its iroh identity), role, the ticket without token (addresses) and a
//! tombstone. Only the user's own devices may write (they sync with each
//! other with their tokens); there is no cluster key and no certificate.
//! The list is a state-based CRDT: records of one device join field by
//! field, so any order of exchanges converges.
//!
//! - **Origin**: `(added_at, key)`, smallest wins; it fixes the device key.
//! - **Body** (name, role, ticket): last writer wins by `(updated, by)`.
//! - **Tombstone**: removes the device. It is bound to a generation `epoch`:
//!   the generation of the entry it removed.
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
const PROOF_LABEL: &[u8] = b"nurvoice-introduce-v1\0";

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
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Tomb {
    pub epoch: u32,
    pub at: u64,
    pub by: DeviceId,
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

impl DeviceRecord {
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
        if let Some(r) = &self.rejoin
            && (r.epoch == 0 || !verify_message(&r.key, &rejoin_message(self.id, &r.key, r.epoch, r.at), &r.sig))
        {
            return Err(Reject::BadSignature);
        }
        Ok(())
    }

    /// Joins `o` (same device) into `self`; true when `self` changed.
    fn join(&mut self, o: &DeviceRecord) -> bool {
        let before = self.clone();
        if (o.added_at, o.key) < (self.added_at, self.key) {
            self.added_at = o.added_at;
            self.key = o.key;
        }
        if o.body.rank() > self.body.rank() {
            self.body = o.body.clone();
        }
        if let Some(r) = &o.rejoin
            && self.rejoin.as_ref().is_none_or(|m| (r.epoch, r.at, r.sig) > (m.epoch, m.at, m.sig))
        {
            self.rejoin = Some(r.clone());
        }
        if let Some(t) = &o.tomb
            && self.tomb.as_ref().is_none_or(|m| (t.epoch, t.at, t.by) > (m.epoch, m.at, m.by))
        {
            self.tomb = Some(*t);
        }
        *self != before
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
    fn absorb(&mut self, o: MergeReport) {
        self.changed |= o.changed;
        self.rejected += o.rejected;
        for d in o.removed {
            if !self.removed.contains(&d) {
                self.removed.push(d);
            }
        }
        for d in o.added {
            if !self.added.contains(&d) {
                self.added.push(d);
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

    /// Joins `records` into the list.
    pub fn merge(&mut self, records: impl IntoIterator<Item = DeviceRecord>) -> MergeReport {
        let mut report = MergeReport::default();
        for rec in records {
            report.absorb(self.merge_one(rec));
        }
        report
    }

    fn merge_one(&mut self, rec: DeviceRecord) -> MergeReport {
        let mut report = MergeReport::default();
        if rec.check().is_err() {
            report.rejected = 1;
            return report;
        }
        let id = rec.id;
        let was = self.records.get(&id).map(|r| r.is_live());
        match self.records.get_mut(&id) {
            Some(mine) => report.changed = mine.join(&rec),
            None => {
                if self.records.len() >= MAX_DEVICES {
                    report.rejected = 1;
                    return report;
                }
                self.records.insert(id, rec);
                report.changed = true;
            }
        }
        let now = self.records[&id].is_live();
        match (was, now) {
            (Some(true), false) => report.removed.push(id),
            (None | Some(false), true) => report.added.push(id),
            _ => {}
        }
        report
    }

    /// Writes (or updates) a device's entry. A key that differs from the
    /// one on the list is not taken: the first key stays.
    pub fn announce(&mut self, d: NewDevice, by: DeviceId, now_ms: u64) -> Result<MergeReport, WriteError> {
        let (key, added_at) = match self.records.get(&d.id) {
            Some(r) => (r.key, r.added_at),
            None => (d.key, now_ms),
        };
        let rec = DeviceRecord {
            id: d.id,
            key,
            added_at,
            body: DeviceBody { name: d.name, role: d.role, ticket: d.ticket, updated: now_ms, by },
            rejoin: None,
            tomb: None,
        };
        rec.check().map_err(WriteError::Rejected)?;
        let r = self.merge_one(rec);
        if r.rejected > 0 { Err(WriteError::Rejected(Reject::ListFull)) } else { Ok(r) }
    }

    /// Removes a device: the tombstone beats every later write that is not
    /// the device's own rejoin.
    pub fn remove(&mut self, id: DeviceId, by: DeviceId, now_ms: u64) -> Result<MergeReport, WriteError> {
        let rec = self.records.get(&id).ok_or(WriteError::Unknown)?;
        let mut t = rec.clone();
        t.tomb = Some(Tomb { epoch: rec.generation(), at: now_ms, by });
        Ok(self.merge_one(t))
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
        Ok(self.merge_one(j))
    }

    /// The message to send a peer: every record.
    pub fn message(&self, from: DeviceId) -> DevicesMessage {
        DevicesMessage { device: from, records: self.records.values().cloned().collect() }
    }

    /// Rebuilds a list from stored records (each checked).
    pub fn from_records(records: impl IntoIterator<Item = DeviceRecord>) -> Self {
        let mut l = Self::new();
        l.merge(records);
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

    #[test]
    fn a_tombstone_beats_a_later_write_and_only_the_device_lifts_it() {
        let (a, ak) = dev(1, DeviceRole::Full);
        let (b, _) = dev(2, DeviceRole::Full);
        let mut l = DeviceList::new();
        l.announce(a.clone(), a.id, 10).unwrap();
        l.announce(b.clone(), a.id, 11).unwrap();
        let r = l.remove(b.id, a.id, 20).unwrap();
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
        let (a, _) = dev(1, DeviceRole::Full);
        let (b, bk) = dev(2, DeviceRole::Full);
        let mut l = DeviceList::new();
        l.announce(a.clone(), a.id, 10).unwrap();
        l.announce(b.clone(), a.id, 11).unwrap();
        l.remove(b.id, a.id, 20).unwrap();
        let r = l.rejoin(b.id, &bk, 30).unwrap();
        assert_eq!(r.added, [b.id]);
        assert!(l.live(&b.id).is_some());
        // removing again binds to the new generation and sticks
        l.remove(b.id, a.id, 40).unwrap();
        assert!(l.live(&b.id).is_none());
        // the old rejoin cannot lift the new tombstone
        let old = l.get(&b.id).unwrap().clone();
        assert_eq!(old.generation(), 1);
        assert!(!old.is_live());
    }

    #[test]
    fn three_replicas_converge_in_any_order() {
        let (a, _) = dev(1, DeviceRole::Full);
        let (b, bk) = dev(2, DeviceRole::Full);
        let (c, _) = dev(3, DeviceRole::ComputeOnly);
        let mut la = DeviceList::new();
        let mut lb = DeviceList::new();
        let mut lc = DeviceList::new();
        la.announce(a.clone(), a.id, 10).unwrap();
        lb.announce(b.clone(), b.id, 11).unwrap();
        lc.announce(c.clone(), c.id, 12).unwrap();
        la.announce(c.clone(), a.id, 13).unwrap();
        lb.announce(a.clone(), b.id, 14).unwrap();
        la.remove(c.id, a.id, 20).unwrap();
        lb.remove(b.id, b.id, 21).unwrap();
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
        let (a, ak) = dev(1, DeviceRole::ComputeOnly);
        let mut l = DeviceList::new();
        l.announce(a.clone(), a.id, 10).unwrap();
        l.remove(a.id, a.id, 11).unwrap();
        l.rejoin(a.id, &ak, 12).unwrap();
        let m = l.message(a.id);
        let back: DevicesMessage = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        assert!(serde_json::to_string(&m).unwrap().contains("compute_only"));
    }
}
