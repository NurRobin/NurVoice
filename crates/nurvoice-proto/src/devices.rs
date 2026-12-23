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
//! - **Founder**: the entry with a valid signature of its own that took
//!   others in without a countersignature itself (smallest `added_at`, then
//!   smallest id) counts as a member: nobody took the first device in, and a
//!   list from before countersignatures has none either. Everyone else needs
//!   one, and an entry that took nobody in is no founder.
//! - **Body** (name, role, ticket): last writer wins by `(updated, by)`;
//!   `updated` is capped at the local clock plus [`FUTURE_SLACK_MS`] when it
//!   arrives, so no writer can win for good with a time far ahead. A capped
//!   body that says what is stored here already changes nothing: its cap
//!   moves with the clock, and each arrival would count as a change.
//! - **Tombstone**: removes the device. It is signed by the removing device
//!   over `(id, key, epoch, at, by)` and is taken when it arrives and the
//!   signature holds, and then only by where it came from, never by a time its
//!   signer states: (a) straight from its signer, who is a live countersigned
//!   member here at that moment, or (b) passed on by a live countersigned
//!   member as the tombstone that counts in its own list. No age is checked:
//!   the sender being a member now is what protects against removed devices,
//!   and nothing lifts a tombstone, so an old one stays true. A taken
//!   tombstone counts for good, whatever becomes of its signer; one that is
//!   not taken is dropped. A removed device therefore cannot remove anyone,
//!   however it dates its tombstone. The set of taken tombstones only grows
//!   and the one with the highest `(epoch, by, sig, at)` per record is kept,
//!   so replicas that took the same ones agree. Two members who remove each
//!   other are both removed wherever a live member passes on the one that
//!   arrived second; a replica that heard only one directly keeps it.
//! - **No rejoin**: nothing lifts a tombstone, neither a signature of the
//!   device itself (a member would only sign it for itself) nor a later
//!   write. A removed device comes back only as a new entry with a new device
//!   id that a live member takes in by a scan or a pairing. (`epoch` of a
//!   tombstone is always 0; it stays in the signed message for the format.)
//!
//! A record is live when it has no tombstone. What a device shares and
//! receives is in [`rules`].

mod rules;
pub use rules::{RuleError, Rules, RulesSeen};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::grant::{SigningKey, sig_hex, sign_message, verify_message};
use crate::pairing::{fingerprint_hex, parse_hex32};
use crate::sync::DeviceId;

/// Most records a list holds; a write beyond it is turned down.
pub const MAX_DEVICES: usize = 64;
pub const MAX_NAME: usize = 100;
const MAX_TICKET: usize = 2048;
/// How far ahead of the local clock the `updated` of an arriving body may be.
pub const FUTURE_SLACK_MS: u64 = 5 * 60 * 1000;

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

/// The device was removed. `epoch` is 0: it is kept in the signed message only.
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
    /// Which of several taken tombstones of a record is kept: the generation
    /// first, then a fixed tie-break that no stated time takes part in.
    fn rank(&self) -> (u32, DeviceId, Option<[u8; 64]>, u64) {
        (self.epoch, self.by, self.sig, self.at)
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

/// What a device says of itself, signed apart from [`Origin`] and the body.
/// For display only: it grants nothing and nothing is trusted on it.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub profile: String,
    /// As signed, with the kind among them; see [`Self::tasks`].
    tasks: Vec<String>,
    revision: u64,
    #[serde(with = "hex_sig")]
    sig: [u8; 64],
}

/// The task that carries what kind of machine the device is.
const KIND: &str = "kind.";

impl DeviceProfile {
    /// The task that names the kind (`pc`, `laptop`, `iphone`, `ipad`)
    /// in [`DeviceList::describe`].
    pub fn kind_task(kind: &str) -> String {
        format!("{KIND}{kind}")
    }

    /// What kind of machine it says it is. A headless profile is a server.
    pub fn kind(&self) -> Option<&str> {
        self.tasks.iter().find_map(|t| t.strip_prefix(KIND))
            .or_else(|| matches!(self.profile.as_str(), "gateway" | "gpu" | "home").then_some("server"))
    }

    /// What the device does.
    pub fn tasks(&self) -> impl Iterator<Item = &str> {
        self.tasks.iter().map(String::as_str).filter(|t| !t.starts_with(KIND))
    }

    fn message(&self, id: DeviceId, key: &[u8; 32]) -> Option<Vec<u8>> {
        let mut m = b"nurvoice-device-profile-v1\0".to_vec();
        m.extend_from_slice(id.as_bytes());
        m.extend_from_slice(key);
        m.extend_from_slice(&self.revision.to_be_bytes());
        if self.revision == 0 || self.tasks.len() > 16 {
            return None;
        }
        for field in std::iter::once(&self.profile).chain(&self.tasks) {
            if field.is_empty() || field.len() > 32 || !field.bytes().all(|b| b.is_ascii_lowercase() || b"._-".contains(&b)) {
                return None;
            }
            m.push(field.len() as u8);
            m.extend_from_slice(field.as_bytes());
        }
        Some(m)
    }

    fn valid(&self, id: DeviceId, key: &[u8; 32]) -> bool {
        self.message(id, key).is_some_and(|m| verify_message(key, &m, &self.sig))
    }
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
    /// The removal that counts: the highest of those taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tomb: Option<Tomb>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<DeviceProfile>,
    /// What it shares and receives; none for an older device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Rules>,
    /// The restrictions of all devices, as far as this one knows them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_seen: Option<RulesSeen>,
}

/// What a record is checked for before it joins a list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    Malformed,
    BadSignature,
    ListFull,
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

    /// Whether archive data goes there: not to a pure router or compute node.
    /// A device without a profile is judged by its role alone.
    pub fn has_archive(&self) -> bool {
        self.is_live() && self.body.role.syncs()
            && !self.profile.as_ref().is_some_and(|p| matches!(p.profile.as_str(), "gateway" | "gpu"))
    }

    /// Only a removal is known of this entry: no start of its own, no body.
    fn is_placeholder(&self) -> bool {
        self.added_at == 0 && self.origin.is_none() && self.admission.is_none()
    }

    /// Live, signed by itself and countersigned. A device that only
    /// introduced itself is none of this until a member took it in; the
    /// founder is the exception, see [`DeviceList::is_member`].
    fn is_countersigned(&self) -> bool {
        self.is_live() && self.origin_valid() && self.admission.is_some()
    }

    /// Not removed.
    pub fn is_live(&self) -> bool {
        self.tomb.is_none()
    }

    fn check(&self) -> Result<(), Reject> {
        if self.body.name.len() > MAX_NAME || self.body.ticket.len() > MAX_TICKET {
            return Err(Reject::Malformed);
        }
        if self.origin.is_some() && !self.origin_valid() {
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
            tomb: Some(t),
            profile: None,
            rules: None,
            rules_seen: None,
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
    fn join(&mut self, o: &DeviceRecord, admitted: bool) {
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
        // an older reader does not send the profile back, which removes nothing
        if let Some(p) = &o.profile
            && self.profile.as_ref().is_none_or(|old| (old.revision, old.sig) < (p.revision, p.sig))
        {
            self.profile = Some(p.clone());
        }
        if o.body.rank() > self.body.rank() {
            self.body = o.body.clone();
        }
    }

    /// Keeps `t` when it outranks the removal held.
    fn take(&mut self, t: Tomb) {
        if self.tomb.is_none_or(|c| c.rank() < t.rank()) {
            self.tomb = Some(t);
        }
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

    /// The founder of the list: among the entries with a valid signature of
    /// their own and no countersignature, the one that took others in (or is
    /// the only entry), by the smallest `added_at` and then the smallest id, so
    /// every replica of the same records names the same device. Nobody took
    /// the first device in, and a list from before countersignatures has none.
    /// An entry that took nobody in is no founder, whatever date it claims:
    /// `added_at` is the device's own word.
    fn founder(&self) -> Option<DeviceId> {
        let admitters: std::collections::BTreeSet<DeviceId> =
            self.records.values().filter_map(|r| r.admission.map(|a| a.by)).collect();
        let entries = self.records.values().filter(|r| !r.is_placeholder()).count();
        self.records
            .values()
            .filter(|r| !r.is_placeholder() && r.origin_valid() && r.admission.is_none())
            .filter(|r| entries == 1 || admitters.contains(&r.id))
            .min_by_key(|r| (r.added_at, r.id))
            .map(|r| r.id)
    }

    fn member(&self, r: &DeviceRecord) -> bool {
        r.is_countersigned() || (r.is_live() && r.origin_valid() && self.founder() == Some(r.id))
    }

    /// May admit devices and remove them: live, signed by itself and
    /// countersigned, or the founder of the list. A device that only
    /// introduced itself is none of this until a member took it in.
    pub fn is_member(&self, id: &DeviceId) -> bool {
        self.records.get(id).is_some_and(|r| self.member(r))
    }

    /// Live and listed by someone: not an entry that only introduced itself
    /// (signed by itself, taken in by nobody, and not the founder). Such an
    /// entry is known here, but is no device of the list until a member
    /// countersigns it.
    pub fn is_listed(&self, id: &DeviceId) -> bool {
        self.live(id).is_some_and(|r| !(r.origin_valid() && r.admission.is_none() && self.founder() != Some(r.id)))
    }

    fn liveness(&self) -> BTreeMap<DeviceId, bool> {
        self.records.iter().map(|(i, r)| (*i, r.is_live())).collect()
    }

    /// Joins records of unknown origin: nothing new is taken on trust, so a
    /// device's own first entry is not taken either, and no removal is. See
    /// [`Self::merge_from`].
    pub fn merge(&mut self, records: impl IntoIterator<Item = DeviceRecord>) -> MergeReport {
        self.merge_from(None, records)
    }

    /// Joins records that came from another device, `sender` being the device
    /// that sent them (known from its token or its key). An entry that is new
    /// here must carry the device's own signature and the countersignature of
    /// a member on this list, or be the sender's own first entry; a record
    /// with another key for a known device is ignored. A removal is taken by
    /// where it came from, see the module text. Entries go in first (and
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
            .map(|r| DeviceRecord { tomb: None, rules: None, rules_seen: None, ..r.clone() })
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
        // judged against the list as the entries left it, so no removal of this
        // message changes who may bring the others
        let from_member = sender.filter(|s| self.is_member(s));
        for rec in &records {
            let Some(t) = rec.tomb else { continue };
            let came = from_member.is_some();
            self.take_tomb(rec, t, came, &mut report);
        }
        self.merge_rules(&records, &mut report);
        report.changed = self.records != snapshot;
        report.set_liveness(&before, &self.records);
        report
    }

    /// Takes a removal that arrived with a good provenance (`came`) and a
    /// signature that holds. One for a device nobody has a start of is kept as
    /// a placeholder, so it is not lost when the device's own entry arrives.
    fn take_tomb(&mut self, rec: &DeviceRecord, t: Tomb, came: bool, report: &mut MergeReport) {
        let key = self.records.get(&rec.id).map_or(rec.key, |m| m.key);
        let signed = match (t.sig, self.records.get(&t.by)) {
            (Some(sig), Some(by)) => by.origin_valid() && verify_message(&by.key, &tomb_message(rec.id, &key, t.epoch, t.at, t.by), &sig),
            _ => false,
        };
        if !signed || !came {
            report.rejected += 1;
            return;
        }
        let room = self.records.len() < MAX_DEVICES;
        match self.records.get_mut(&rec.id) {
            Some(mine) => mine.take(t),
            None if room && rec.check().is_ok() => {
                self.records.insert(rec.id, DeviceRecord::placeholder(rec.id, key, t));
            }
            None => report.rejected += 1,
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
        // a removed member's countersignature is not taken (what is stored stays)
        Some(self.member(by) && verify_message(&by.key, &admission_message(rec.id, &rec.key, rec.added_at, adm.by), &adm.sig))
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
        // a bad profile is dropped alone, not the entry or its tombstone
        rec.profile = rec.profile.filter(|p| p.valid(rec.id, &rec.key));
        let id = rec.id;
        if let Some((_, now)) = from {
            let cap = now.saturating_add(FUTURE_SLACK_MS);
            if rec.body.updated > cap {
                rec.body.updated = cap;
                if let Some(mine) = self.records.get(&id)
                    && (DeviceBody { updated: cap, ..mine.body.clone() }) == rec.body
                {
                    rec.body = mine.body.clone();
                }
            }
        }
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
            let founder = sender == Some(id);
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
                mine.join(&rec, admitted);
                Entry::Other
            }
            Some(mine) => {
                // the removal that is known stays
                let tomb = mine.tomb;
                rec.admission = rec.admission.filter(|_| admitted);
                *mine = DeviceRecord { tomb, ..rec };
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
        report.changed = self.records != snapshot;
        report.set_liveness(&before, &self.records);
        report
    }

    /// Replaces this device's identity. The old one gets a tombstone; none of its
    /// countersignatures carry over.
    pub fn replace_self(&mut self, old: DeviceId, previous: &SigningKey, new: DeviceId, key: &SigningKey, now: u64) -> Result<(), WriteError> {
        if self.live(&new).is_some_and(|r| r.key == key.verifying_key().to_bytes()) && self.live(&old).is_none() {
            return Ok(());
        }
        let r = self.get(&old).ok_or(WriteError::Unknown)?;
        let profile = r.profile.clone();
        let rules = r.shares_new().zip(r.receives());
        let d = NewDevice { id: new, key: key.verifying_key().to_bytes(), name: r.body.name.clone(), role: r.body.role, ticket: String::new() };
        if r.is_live() { self.remove(old, previous, old, now)?; }
        self.announce_self(d, key, now)?;
        if let Some(profile) = profile {
            let tasks: Vec<_> = profile.tasks.iter().map(String::as_str).collect();
            self.describe(new, key, &profile.profile, &tasks)?;
        }
        if let Some((share_new, receive)) = rules {
            self.init_rules(new, key, share_new, receive)?;
        }
        Ok(())
    }

    /// What this list and the scanned ticket already rule out, to be checked
    /// before the one-time code is spent.
    pub fn check_pairing(&self, me: DeviceId, issuer: DeviceId, key: Option<[u8;32]>) -> Result<(), &'static str> {
        if issuer == me { return Err("cannot pair this device with itself"); }
        if [me, issuer].iter().any(|id| self.get(id).is_some_and(|r| !r.is_live())) {
            return Err("a removed device needs a new identity before pairing again");
        }
        let needed = [me, issuer].iter().filter(|id| self.get(id).is_none()).count();
        if self.records.len() + needed > MAX_DEVICES { return Err("device list full"); }
        if let Some(key) = key && self.records().any(|r| (r.id == issuer) != (r.key == key)) {
            return Err("device key belongs to a different identity");
        }
        Ok(())
    }

    /// Takes in the issuer of a scanned ticket: only the start and the profile
    /// it signed itself.
    pub fn accept_issuer(&mut self, me: DeviceId, key: &SigningKey, issuer: &DeviceRecord) -> Result<(), WriteError> {
        self.check_signer(me, key)?;
        let invalid = WriteError::Rejected(Reject::BadSignature);
        self.check_pairing(me, issuer.id, Some(issuer.key)).map_err(|_| invalid)?;
        if !issuer.is_live() || !issuer.origin_valid() { return Err(invalid); }
        let mut entry = issuer.clone();
        entry.admission = None;
        entry.body = issuer.origin.as_ref().ok_or(invalid)?.body.clone();
        if self.merge_from(Some(issuer.id), [entry]).rejected != 0 { return Err(invalid); }
        self.adopt_start(issuer, me, key)?;
        self.countersign(issuer.id, me, key)?;
        Ok(())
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
            tomb: None,
            profile: None,
            rules: None,
            rules_seen: None,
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

    /// The member `by` takes over the start the device signed itself, for an
    /// entry of this list that has no signed start: the device was scanned
    /// here at a time of its own and signed a start another member took in
    /// (so this list never got its signature). The entry takes that start
    /// (`added_at`, origin) and `by` countersigns it, so the device is a member
    /// here too. Only for the same key; the caller vouches that the sender of
    /// `start` is the device (a token bound to it).
    pub fn adopt_start(&mut self, start: &DeviceRecord, by: DeviceId, key: &SigningKey) -> Result<MergeReport, WriteError> {
        self.check_signer(by, key)?;
        let id = start.id;
        let mine = self.records.get(&id).filter(|r| !r.is_placeholder()).ok_or(WriteError::Unknown)?;
        if id == by || mine.key != start.key || mine.origin.is_some() || !mine.is_live() {
            return Ok(MergeReport::default());
        }
        if start.added_at == 0 || !start.origin_valid() {
            return Err(WriteError::Rejected(Reject::BadSignature));
        }
        let sig = sign_message(key, &admission_message(id, &mine.key, start.added_at, by));
        let rec = DeviceRecord {
            added_at: start.added_at,
            origin: start.origin.clone(),
            admission: Some(Admission { by, sig }),
            ..mine.clone()
        };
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
        let rec = DeviceRecord { id, key: key_bytes, added_at, body, origin: Some(origin), admission, tomb: None, profile: None, rules: None, rules_seen: None };
        rec.check().map_err(WriteError::Rejected)?;
        let r = self.write(rec);
        if r.rejected > 0 { Err(WriteError::Rejected(Reject::ListFull)) } else { Ok(r) }
    }

    /// Signs the profile of `id`. The revision grows only with a change.
    pub fn describe(&mut self, id: DeviceId, key: &SigningKey, profile: &str, tasks: &[&str]) -> Result<MergeReport, WriteError> {
        self.check_signer(id, key)?;
        let mut rec = self.live(&id).ok_or(WriteError::Unknown)?.clone();
        if rec.profile.as_ref().is_some_and(|p| p.profile == profile && p.tasks == tasks) {
            return Ok(MergeReport::default());
        }
        let invalid = WriteError::Rejected(Reject::Malformed);
        let revision = rec.profile.as_ref().map_or(0, |p| p.revision).checked_add(1).ok_or(invalid)?;
        let mut p = DeviceProfile {
            profile: profile.to_owned(), tasks: tasks.iter().map(|t| (*t).to_owned()).collect(), revision, sig: [0; 64],
        };
        p.sig = sign_message(key, &p.message(id, &rec.key).ok_or(invalid)?);
        rec.profile = Some(p);
        Ok(self.write(rec))
    }

    /// Removes a device, signed by `by` with `key`: the tombstone beats
    /// every later write. `by` needs a live entry of its own signing, or the
    /// others would not take it.
    pub fn remove(&mut self, id: DeviceId, key: &SigningKey, by: DeviceId, now_ms: u64) -> Result<MergeReport, WriteError> {
        self.check_signer(by, key)?;
        if !self.records.get(&by).is_some_and(|r| r.is_live() && r.origin_valid()) {
            return Err(WriteError::Rejected(Reject::BadSignature));
        }
        let rec = self.records.get(&id).ok_or(WriteError::Unknown)?;
        let epoch = 0;
        let sig = sign_message(key, &tomb_message(id, &rec.key, epoch, now_ms, by));
        let snapshot = self.records.clone();
        let before = self.liveness();
        if let Some(mine) = self.records.get_mut(&id) {
            mine.take(Tomb { epoch, at: now_ms, by, sig: Some(sig) });
        }
        let mut report = MergeReport { changed: self.records != snapshot, ..Default::default() };
        report.set_liveness(&before, &self.records);
        Ok(report)
    }

    /// The message to send a peer: every record.
    pub fn message(&self, from: DeviceId) -> DevicesMessage {
        DevicesMessage { device: from, records: self.records.values().cloned().collect(), bind: None }
    }

    /// Rebuilds a list from records this node stored (each checked). Entries
    /// and tombstones from before signatures existed stay. A stored record
    /// whose origin does not hold loses only that part, never the record:
    /// dropping it would drop a tombstone it carries.
    pub fn from_records(records: impl IntoIterator<Item = DeviceRecord>) -> Self {
        let mut l = Self::new();
        let mut report = MergeReport::default();
        for mut rec in records {
            if rec.origin.is_some() && !rec.origin_valid() {
                rec.origin = None;
            }
            l.merge_entry(rec, None, false, &mut report);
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

/// The issuer's proof of its key in the answer to a redeemed code, for a route
/// without iroh. Bound to that one redemption by the client's signature.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct IssuerProof {
    pub record: DeviceRecord,
    #[serde(with = "hex_sig")]
    sig: [u8; 64],
}

impl IssuerProof {
    fn message(record: &DeviceRecord, client: &RedeemProof) -> Vec<u8> {
        let mut m = b"nurvoice-pair-issuer-v1\0".to_vec();
        m.extend_from_slice(record.id.as_bytes());
        m.extend_from_slice(&record.key);
        m.extend_from_slice(&client.sig);
        m
    }

    pub fn sign(key: &SigningKey, record: DeviceRecord, client: &RedeemProof) -> Self {
        let sig = sign_message(key, &Self::message(&record, client));
        Self { record, sig }
    }

    pub fn verify(&self, issuer: DeviceId, client: &RedeemProof) -> bool {
        self.record.id == issuer && self.record.is_live() && self.record.origin_valid()
            && verify_message(&self.record.key, &Self::message(&self.record, client), &self.sig)
    }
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
    fn profile_is_independent_of_origin_and_survives_old_readers_and_replay() {
        let (mut l, a, key) = own(1, 10);
        let old = l.message(a.id);
        l.describe(a.id, &key, "gateway", &["router"]).unwrap();
        let first = l.message(a.id);
        let mut legacy = serde_json::to_value(&first).unwrap();
        legacy["records"][0].as_object_mut().unwrap().remove("profile");
        assert_eq!(serde_json::from_value::<DevicesMessage>(legacy).unwrap(), old);
        let mut replica = DeviceList::new();
        replica.merge_from(Some(a.id), first.records.clone());
        assert_eq!(l, replica);
        l.describe(a.id, &key, "gpu", &["compute", "router"]).unwrap();
        replica.merge_from(Some(a.id), l.message(a.id).records);
        replica.merge_from(Some(a.id), old.records);
        replica.merge_from(Some(a.id), first.records);
        assert_eq!(replica, l);
        assert!(replica.live(&a.id).unwrap().origin_valid());
        let mut forged = l.message(a.id);
        let p = forged.records[0].profile.as_mut().unwrap();
        p.revision = u64::MAX;
        p.tasks.clear();
        replica.merge_from(Some(a.id), forged.records);
        assert_eq!(replica, l);
        assert!(!l.describe(a.id, &key, "gpu", &["compute", "router"]).unwrap().changed);
        assert_eq!(l.live(&a.id).unwrap().profile.as_ref().unwrap().kind(), Some("server"));
        let kind = DeviceProfile::kind_task("laptop");
        l.describe(a.id, &key, "desktop", &["compute", &kind]).unwrap();
        let p = l.live(&a.id).unwrap().profile.clone().unwrap();
        assert_eq!((p.kind(), p.tasks().collect::<Vec<_>>()), (Some("laptop"), vec!["compute"]));
        l.describe(a.id, &key, "desktop", &["compute"]).unwrap();
        assert_eq!(l.live(&a.id).unwrap().profile.as_ref().unwrap().kind(), None, "it does not know");
    }

    /// The local clock of the replicas in these tests; removals are stamped near it.
    const NOW: u64 = 100;

    /// `own`, plus a second member that countersigned the first: a root that may take others in.
    fn rooted(seed: u8, now: u64) -> (DeviceList, NewDevice, SigningKey) {
        let (mut l, a, ak) = own(seed, now);
        let (h, hk) = dev(200, DeviceRole::Full);
        l.announce(h.clone(), a.id, &ak, now + 1).unwrap();
        l.announce_self(h.clone(), &hk, now + 2).unwrap();
        l.countersign(a.id, h.id, &hk).unwrap();
        (l, a, ak)
    }

    /// `l` takes the list `src` that `sender` sends it, at [`NOW`].
    fn take(l: &mut DeviceList, sender: &NewDevice, src: &DeviceList) -> MergeReport {
        l.merge_at(Some(sender.id), src.records().cloned(), NOW)
    }

    #[test]
    fn a_tombstone_beats_a_later_write_and_nothing_lifts_it() {
        let (mut l, a, ak) = own(1, 10);
        let (b, _) = dev(2, DeviceRole::Full);
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        let r = l.remove(b.id, &ak, a.id, 20).unwrap();
        assert_eq!(r.removed, [b.id]);
        // a later write of the entry, from anyone, changes nothing
        l.announce(b.clone(), a.id, &ak, 30).unwrap();
        assert!(l.live(&b.id).is_none());
        // a record that carries a rejoin with a signature that does not hold changes nothing
        let forged = with_rejoin(l.get(&b.id).unwrap(), 1, 50, [7; 64]);
        l.merge([forged]);
        assert!(l.live(&b.id).is_none());
    }

    /// A record as an older peer wrote it: with a rejoin of `epoch` carrying `sig`.
    fn with_rejoin(rec: &DeviceRecord, epoch: u32, at: u64, sig: [u8; 64]) -> DeviceRecord {
        let mut v = serde_json::to_value(rec).unwrap();
        v["rejoin"] = serde_json::json!({ "epoch": epoch, "at": at, "key": fingerprint_hex(&rec.key), "sig": sig_hex(&sig) });
        serde_json::from_value(v).unwrap()
    }

    /// The old message a device signed to join again: the label, id, key, epoch and time.
    fn old_rejoin_sig(k: &SigningKey, id: DeviceId, epoch: u32, at: u64) -> [u8; 64] {
        let mut m = b"nurvoice-rejoin-v1\0".to_vec();
        m.extend_from_slice(id.as_bytes());
        m.extend_from_slice(&k.verifying_key().to_bytes());
        m.extend_from_slice(&epoch.to_be_bytes());
        m.extend_from_slice(&at.to_be_bytes());
        sign_message(k, &m)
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
        l.countersign(a.id, b.id, &bk).unwrap();
        (l, [(a, ak), (b, bk), (c, ck)])
    }

    #[test]
    fn a_self_signed_rejoin_spread_beforehand_does_not_undo_a_removal_from_an_older_state() {
        let (base, [(a, ak), (b, bk), (c, _)]) = trio();
        // b is still a member and signs a rejoin of generation 1 for itself, and sends it around
        let rejoin = with_rejoin(base.get(&b.id).unwrap(), 1, 15, old_rejoin_sig(&bk, b.id, 1, 15));
        let mut from_b = base.clone();
        from_b.merge_at(None, [rejoin], NOW);
        // a removes b from the state it had before it ever heard of that rejoin
        let mut la = base.clone();
        la.remove(b.id, &ak, a.id, 20).unwrap();
        // the two reach c and a replica of a in either order
        let (mut x, mut y) = (base.clone(), base.clone());
        let mut x2 = base.clone();
        take(&mut x, &b, &from_b);
        take(&mut x, &a, &la);
        take(&mut x2, &a, &la);
        take(&mut x2, &b, &from_b);
        take(&mut y, &c, &x);
        for l in [&x, &x2, &y] {
            assert!(l.live(&b.id).is_none(), "b is removed everywhere");
            assert!(l.live(&a.id).is_some() && l.live(&c.id).is_some());
        }
        // and what a member signs for b changes nothing either: nobody lifts a removal
        let mut z = la.clone();
        z.announce(b.clone(), a.id, &ak, 30).unwrap();
        assert!(z.live(&b.id).is_none());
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
        let senders = [a.clone(), b.clone(), c.clone()];
        let (mut la, mut lb, lc) = (base.clone(), base.clone(), base.clone());
        la.remove(c.id, &ak, a.id, 20).unwrap();
        lb.remove(b.id, &bk, b.id, 21).unwrap();
        let all = [la.clone(), lb.clone(), lc.clone()];
        let mut results = Vec::new();
        for order in orders(&[0usize, 1, 2]) {
            let mut x = base.clone();
            for i in order {
                take(&mut x, &senders[i], &all[i]);
            }
            results.push(x);
        }
        for r in &results {
            assert_eq!(r, &results[0]);
        }
        assert!(results[0].live(&a.id).is_some());
        assert!(results[0].live(&b.id).is_none());
        assert!(results[0].live(&c.id).is_none());
        // joining again changes nothing
        let mut again = results[0].clone();
        assert!(!take(&mut again, &a, &results[0]).changed);
        let mut lc = lc;
        take(&mut lc, &a, &results[0]);
        assert!(lc.live(&c.id).is_none());
    }



    /// An entry that arrives in the same message as removals signed with its key
    /// removes nobody: without a member's countersignature it is not on the list at all.
    #[test]
    fn an_entry_smuggled_in_with_removals_removes_nobody() {
        let (mut l, a, _ak) = rooted(1, 10);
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
        let r = l.merge(msg.clone());
        assert!(r.rejected >= 3, "{r:?}");
        assert!(l.live(&a.id).is_some() && l.live(&b.id).is_some() && l.get(&x.id).is_none());
        // sent by x itself: its first entry is taken, but nobody took x in, so its removals are not
        let r = l.merge_at(Some(x.id), msg, NOW);
        assert!(r.rejected >= 2, "{r:?}");
        assert!(l.get(&x.id).is_some_and(|r| r.admission.is_none()));
        assert!(l.live(&a.id).is_some() && l.live(&b.id).is_some());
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
    fn an_entry_from_a_clock_far_ahead_counts_as_a_change_only_once() {
        let (mut l, a, ak) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        l.announce_self(b.clone(), &bk, 12).unwrap();
        let now = 1_000_000;
        let ahead = |l: &DeviceList, name: &str, at: u64| {
            let mut there = l.clone();
            there.announce_self(NewDevice { name: name.into(), ..b.clone() }, &bk, at).unwrap();
            there.message(b.id).records
        };
        let sent = ahead(&l, "neu", now + 3_600_000);
        let take = |l: &mut DeviceList, records: &[DeviceRecord], at: u64| l.merge_at(Some(b.id), records.to_vec(), at).changed;
        assert!(take(&mut l, &sent, now));
        for later in [1, 1_000, 60_000] {
            assert!(!take(&mut l, &sent, now + later), "{later} ms later");
        }
        // once the clocks agree on the stamp it is stored as it is
        let mut then = l.clone();
        assert!(take(&mut then, &sent, now + 3_600_000) && !take(&mut then, &sent, now + 3_600_001));
        // something new in it still arrives, whatever its stamp
        let again = ahead(&l, "noch neuer", now + 7_200_000);
        assert!(take(&mut l, &again, now + 1_000));
        assert_eq!(l.live(&b.id).unwrap().body.name, "noch neuer");
    }

    #[test]
    fn a_tombstone_vouches_for_the_key_it_saw() {
        let (l, a, ak) = rooted(1, 10);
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
        take(&mut late, &a, &seen);
        assert_eq!(late.get(&c.id).unwrap().key, c.key);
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
        let (mut l, a, ak) = rooted(1, 10);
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
        let (mut l, a, ak) = rooted(1, 10);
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
            DeviceRecord { id: b.id, key: b.key, added_at: 30, body: DeviceBody { name: "b".into(), role: DeviceRole::Full, ticket: String::new(), updated: 30, by: a.id }, origin: None, admission: None, tomb: None, profile: None, rules: None, rules_seen: None },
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
        let (mut l, a, ak) = rooted(1, 10);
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
        let r = take(&mut l, &a, &theirs);
        assert_eq!(r.removed, [b.id]);
        // a removal on an entry nobody signed yet is kept for when it comes
        let (c, ck) = dev(3, DeviceRole::Full);
        let mut scan0 = l.clone();
        scan0.announce(c.clone(), a.id, &ak, 50).unwrap();
        let mut scan = scan0.clone();
        scan.remove(c.id, &ak, a.id, 51).unwrap();
        let (mut late, ..) = rooted(1, 10);
        take(&mut late, &a, &scan);
        assert!(late.get(&c.id).is_some_and(|r| !r.is_live()));
        let mut own_c = scan0.clone();
        own_c.announce_self(c.clone(), &ck, 52).unwrap();
        let r = late.merge(own_c.records().cloned());
        assert!(late.get(&c.id).is_some_and(|r| r.origin.is_some()), "the entry itself is taken in: {r:?}");
        assert!(late.live(&c.id).is_none(), "the removal is not lost when the device's own entry arrives");
    }

    #[test]
    fn a_placeholder_for_a_removed_entry_carries_no_body() {
        let (l, a, ak) = rooted(1, 10);
        let (c, _) = dev(3, DeviceRole::Full);
        let mut scan = l.clone();
        let mut named = c.clone();
        named.name = "evil".into();
        named.ticket = "NV1-whatever".into();
        scan.announce(named, a.id, &ak, 50).unwrap();
        scan.remove(c.id, &ak, a.id, 51).unwrap();

        // the removal of an entry nobody signed is kept, with nothing else of it
        let mut late = l.clone();
        take(&mut late, &a, &scan);
        let kept = late.get(&c.id).unwrap();
        assert!(!kept.is_live());
        assert_eq!((kept.body.name.as_str(), kept.body.ticket.as_str(), kept.body.role), ("", "", DeviceRole::ComputeOnly));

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
    fn loading_keeps_a_stored_tombstone_that_carries_a_rejoin_of_an_older_version() {
        let (mut l, a, ak) = own(1, 10);
        let (b, _) = dev(2, DeviceRole::Full);
        // an unsigned entry (a scan), removed
        l.announce(b.clone(), a.id, &ak, 11).unwrap();
        l.remove(b.id, &ak, a.id, 20).unwrap();
        let mut stored: Vec<DeviceRecord> = l.records().cloned().collect();
        for r in &mut stored {
            if r.id == b.id {
                *r = with_rejoin(r, 1, 30, [7; 64]);
            }
        }
        let loaded = DeviceList::from_records(stored);
        assert!(loaded.get(&b.id).is_some_and(|r| r.tomb.is_some()), "the record is kept");
        assert!(loaded.live(&b.id).is_none());
    }

    /// `trio` and a fourth member, taken in by `a`.
    fn quad() -> (DeviceList, [(NewDevice, SigningKey); 4]) {
        let (mut l, [(a, ak), (b, bk), (c, ck)]) = trio();
        let (d, dk) = dev(4, DeviceRole::Full);
        l.announce(d.clone(), a.id, &ak, 15).unwrap();
        l.announce_self(d.clone(), &dk, 16).unwrap();
        (l, [(a, ak), (b, bk), (c, ck), (d, dk)])
    }

    /// `victim`'s record of `l` with a removal of it signed by `by`, stamped `at`.
    fn removal_by(l: &DeviceList, victim: DeviceId, by: &(NewDevice, SigningKey), at: u64) -> DeviceRecord {
        let rec = l.get(&victim).unwrap().clone();
        let epoch = 0;
        let sig = sign_message(&by.1, &tomb_message(victim, &rec.key, epoch, at, by.0.id));
        DeviceRecord { tomb: Some(Tomb { epoch, at, by: by.0.id, sig: Some(sig) }), ..rec }
    }

    #[test]
    fn a_removed_device_removes_nobody_whatever_time_its_tombstone_states() {
        let (base, [(a, ak), (b, _), (c, ck)]) = trio();
        let mut la = base.clone();
        la.remove(b.id, &ak, a.id, NOW).unwrap();
        la.remove(c.id, &ak, a.id, NOW).unwrap();
        let mut x = base.clone();
        take(&mut x, &a, &la);
        assert!(x.live(&b.id).is_none() && x.live(&c.id).is_none());
        let c_dev = (c.clone(), ck);
        // c signs a removal of a with a time before its own removal, and with a current one
        for at in [1, NOW, NOW + 1] {
            let evil = removal_by(&x, a.id, &c_dev, at);
            // straight from c
            let r = x.merge_at(Some(c.id), [evil.clone()], NOW);
            assert!(r.rejected >= 1 && !r.changed, "{r:?}");
            // passed on by another removed device
            let r = x.merge_at(Some(b.id), [evil], NOW);
            assert!(r.rejected >= 1 && !r.changed, "{r:?}");
            assert!(x.live(&a.id).is_some());
        }
    }

    /// A phone removes a laptop while it has no network and syncs hours later: the member's
    /// removal counts however long ago it was stamped, on every replica it reaches.
    #[test]
    fn a_tombstone_straight_from_a_member_counts_however_long_ago_it_was_stamped() {
        let (base, [(a, ak), (b, _), (c, _)]) = trio();
        let hours_later = NOW + 6 * 60 * 60 * 1000;
        let mut offline = base.clone();
        offline.remove(b.id, &ak, a.id, NOW).unwrap();
        let (mut x, mut y) = (base.clone(), base.clone());
        let r = x.merge_at(Some(a.id), offline.records().cloned(), hours_later);
        assert_eq!(r.removed, [b.id], "{r:?}");
        // another replica hears it from c, which took it in from a hours ago
        let mut lc = base.clone();
        take(&mut lc, &a, &offline);
        y.merge_at(Some(c.id), lc.records().cloned(), hours_later);
        assert!(y.live(&b.id).is_none() && x.live(&a.id).is_some());
        // and a clock that is far off the replica's changes nothing about that
        let mut far = base.clone();
        far.merge_at(Some(a.id), offline.records().cloned(), NOW + 3 * 365 * 24 * 60 * 60 * 1000);
        assert!(far.live(&b.id).is_none());
    }

    #[test]
    fn a_tombstone_that_is_taken_counts_for_good_whatever_becomes_of_its_signer() {
        let (base, [(a, ak), (b, bk), (c, _)]) = trio();
        let mut la = base.clone();
        la.remove(c.id, &ak, a.id, NOW).unwrap();
        let mut lb = base.clone();
        lb.remove(a.id, &bk, b.id, NOW + 1).unwrap();
        // a's removal of c is taken while a is a member; removing a afterwards undoes nothing
        let mut x = base.clone();
        take(&mut x, &a, &la);
        take(&mut x, &b, &lb);
        assert!(x.live(&a.id).is_none() && x.live(&c.id).is_none() && x.live(&b.id).is_some());
        assert!(!take(&mut x, &b, &lb).changed && !take(&mut x, &a, &la).changed);
        // heard the other way round, a is gone before its tombstone arrives, and it is not taken
        let mut y = base.clone();
        take(&mut y, &b, &lb);
        let r = take(&mut y, &a, &la);
        assert!(r.rejected >= 1 && y.live(&c.id).is_some() && y.live(&a.id).is_none(), "{r:?}");
    }

    #[test]
    fn a_tombstone_passed_on_by_a_member_arrives_everywhere() {
        let (base, [(a, ak), (b, _), (c, _)]) = trio();
        let mut la = base.clone();
        la.remove(b.id, &ak, a.id, NOW).unwrap();
        let later = NOW + 100 * 60 * 60 * 1000;
        // c took it from a, y from c, w from y: each hop a member's list in which it counts
        let mut lc = base.clone();
        take(&mut lc, &a, &la);
        let mut y = base.clone();
        let r = y.merge_at(Some(c.id), lc.records().cloned(), later);
        assert_eq!(r.removed, [b.id], "{r:?}");
        let mut w = base.clone();
        let r = w.merge_at(Some(c.id), y.records().cloned(), later + 1);
        assert_eq!(r.removed, [b.id], "{r:?}");
        // straight from a, however old, it is taken too
        let mut z = base.clone();
        assert_eq!(z.merge_at(Some(a.id), la.records().cloned(), later).removed, [b.id]);
        // and relaying needs a member: a removed device passing a valid tombstone on is nobody
        let mut v = base.clone();
        take(&mut v, &a, &la);
        let by_a = removal_by(&base, c.id, &(a.clone(), ak), NOW);
        let r = v.merge_at(Some(b.id), [by_a.clone()], NOW);
        assert!(r.rejected >= 1 && v.live(&c.id).is_some(), "{r:?}");
        assert_eq!(v.merge_at(Some(c.id), [by_a], NOW).removed, [c.id]);
    }

    /// The members that hear only one of two removals directly take the other from a member that
    /// heard it first, so every replica that is in contact with both ends with both removed.
    #[test]
    fn two_members_removing_each_other_are_both_removed_where_a_live_member_passes_it_on() {
        let (base, [(a, ak), (b, bk), (c, _), (d, _)]) = quad();
        let mut ra = base.clone();
        ra.remove(b.id, &ak, a.id, NOW).unwrap();
        let mut rb = base.clone();
        rb.remove(a.id, &bk, b.id, NOW + 1).unwrap();
        for ((first, f), (second, s)) in [((&ra, &a), (&rb, &b)), ((&rb, &b), (&ra, &a))] {
            let (mut lc, mut ld) = (base.clone(), base.clone());
            take(&mut lc, f, first);
            take(&mut ld, s, second);
            // heard straight from the other one, whose signer is removed here: not taken
            let mut again = lc.clone();
            let r = take(&mut again, s, second);
            assert!(r.rejected >= 1 && !r.changed, "{r:?}");
            // c and d meet, in either order and as often as they like
            for _ in 0..2 {
                take(&mut lc, &d, &ld);
                take(&mut ld, &c, &lc);
            }
            assert_eq!(lc, ld);
            for l in [&lc, &ld] {
                assert!(l.live(&a.id).is_none() && l.live(&b.id).is_none());
                assert!(l.live(&c.id).is_some() && l.live(&d.id).is_some());
            }
            // nothing a or b sends brings either back
            assert!(!take(&mut lc, &a, &ra).changed && !take(&mut lc, &b, &rb).changed);
        }
    }

    #[test]
    fn a_removed_member_takes_nobody_in_but_what_is_stored_stays() {
        let (base, [(a, ak), (b, bk), (c, _)]) = trio();
        let (d, dk) = dev(4, DeviceRole::Full);
        // a takes d in with an entry dated before anything: the date plays no part
        let mut src = base.clone();
        src.announce(d.clone(), a.id, &ak, 1).unwrap();
        src.announce_self(d.clone(), &dk, 2).unwrap();
        assert_eq!(src.get(&d.id).unwrap().added_at, 1);
        let mut rb = base.clone();
        rb.remove(a.id, &bk, b.id, NOW).unwrap();
        // a replica that heard a was removed before d's entry: not taken from a member
        let mut x = base.clone();
        take(&mut x, &b, &rb);
        assert!(x.live(&a.id).is_none());
        let r = take(&mut x, &c, &src);
        assert!(r.rejected >= 1 && x.get(&d.id).is_none(), "{r:?}");
        // from d itself its first entry is taken, but nobody took it in
        take(&mut x, &d, &src);
        assert!(x.get(&d.id).is_some_and(|r| r.admission.is_none()) && !x.is_member(&d.id));
        // a replica that had d's entry first keeps it when a is removed, and when it comes again
        let mut y = base.clone();
        take(&mut y, &c, &src);
        assert!(y.is_member(&d.id));
        take(&mut y, &b, &rb);
        assert!(y.live(&a.id).is_none() && y.live(&d.id).is_some());
        assert!(!take(&mut y, &c, &src).changed);
        // in one message the entries go in before the removals
        let mut z = base.clone();
        let mut both: Vec<DeviceRecord> = src.records().cloned().collect();
        both.extend(rb.records().cloned());
        z.merge_at(Some(b.id), both, NOW);
        assert!(z.live(&a.id).is_none() && z.live(&d.id).is_some());
    }

    #[test]
    fn a_first_entry_may_neither_take_in_nor_remove_until_a_member_countersigned_it() {
        let (base, [(a, ak), (b, _), (c, _)]) = trio();
        let (f, fk) = dev(9, DeviceRole::Full);
        let (e, ek) = dev(10, DeviceRole::Full);
        let mut fl = DeviceList::new();
        fl.announce_self(f.clone(), &fk, 20).unwrap();
        let mut x = base.clone();
        take(&mut x, &f, &fl);
        assert!(x.live(&f.id).is_some() && !x.is_member(&f.id));
        // f takes e in, and a member passes it on
        let mut fe = fl.clone();
        fe.announce(e.clone(), f.id, &fk, 21).unwrap();
        fe.announce_self(e.clone(), &ek, 22).unwrap();
        let r = take(&mut x, &c, &fe);
        assert!(r.rejected >= 1 && x.get(&e.id).is_none(), "{r:?}");
        // and f removes b, straight
        let evil = removal_by(&x, b.id, &(f.clone(), fk.clone()), NOW);
        assert!(x.merge_at(Some(f.id), [evil.clone()], NOW).rejected >= 1);
        assert!(x.live(&b.id).is_some());
        // a member countersigns f: now both work
        x.countersign(f.id, a.id, &ak).unwrap();
        assert!(x.is_member(&f.id));
        assert!(take(&mut x, &c, &fe).added.contains(&e.id));
        assert_eq!(x.merge_at(Some(f.id), [evil], NOW).removed, [b.id]);
    }


    #[test]
    fn a_founder_without_a_countersignature_removes_a_device_and_the_removal_spreads() {
        // the founder wrote the list before countersignatures existed
        let (mut f_list, f, fk) = own(1, 10);
        let (b, bk) = dev(2, DeviceRole::Full);
        f_list.announce(b.clone(), f.id, &fk, 20).unwrap();
        f_list.announce_self(b.clone(), &bk, 21).unwrap();
        assert!(f_list.get(&f.id).is_some_and(|r| r.admission.is_none()));
        assert!(f_list.is_member(&f.id) && f_list.is_member(&b.id) && !f_list.is_member(&DeviceId::from_bytes([9; 16])));
        // a second replica and a phone-like replica hold the same list
        let mut second = f_list.clone();
        let mut third = DeviceList::new();
        take(&mut third, &f, &f_list);
        assert!(third.is_member(&f.id));
        // the founder removes b
        let mut gone = f_list.clone();
        gone.remove(b.id, &fk, f.id, NOW).unwrap();
        assert_eq!(take(&mut second, &f, &gone).removed, [b.id]);
        assert_eq!(take(&mut third, &f, &gone).removed, [b.id]);
        assert!(second.live(&b.id).is_none() && third.live(&b.id).is_none());
    }

    #[test]
    fn the_founder_took_others_in_and_ties_go_to_the_smallest_id() {
        let (mut l, a, ak) = own(5, 10);
        let (x, _) = dev(6, DeviceRole::Full);
        l.announce(x.clone(), a.id, &ak, 11).unwrap();
        assert_eq!(l.founder(), Some(a.id));
        // an entry of its own with an early date that took nobody in is no founder
        let (e, ek) = dev(7, DeviceRole::Full);
        let mut from_e = DeviceList::new();
        from_e.announce_self(e.clone(), &ek, 1).unwrap();
        take(&mut l, &e, &from_e);
        assert!(l.get(&e.id).is_some_and(|r| r.added_at == 1));
        assert_eq!(l.founder(), Some(a.id));
        assert!(!l.is_member(&e.id) && l.is_member(&a.id));
        // two that took others in at the same time: the smaller id
        let (mut m, c, ck) = own(3, 10);
        m.announce(dev(8, DeviceRole::Full).0, c.id, &ck, 11).unwrap();
        let (mut n, d, dk) = own(4, 10);
        n.announce(dev(9, DeviceRole::Full).0, d.id, &dk, 11).unwrap();
        let both = DeviceList::from_records(m.records().chain(n.records()).cloned());
        assert_eq!(both.founder(), Some(c.id));
    }
}
