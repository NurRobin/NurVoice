//! What a device does with recordings: whether what it makes from now on is
//! shared, and whether it receives what the others share.
//!
//! Two independent registers per device. The decision in each belongs to
//! the device itself. Any other member can only add a block, signed with its
//! own key and counter; there is no message with which it could allow
//! anything. A block holds until the device itself allows again, which
//! names the blocks it saw: one it did not see yet still holds. A merge takes
//! the highest decision and, per author, the highest block, so a missing
//! field, an old copy or the removal of the author lifts nothing.
//!
//! Each device also signs which restrictions it knows ([`RulesSeen`]). That is
//! what [`DeviceList::rules_of`] calls a rule effective by: handing something
//! on is no confirmation, and an older device never confirms. A rule that
//! allows needs no confirmation and gets none, so the list stays small.

use std::collections::BTreeSet;

use super::*;
use crate::swarm::{RuleStatus, Rules as RulesView, RulesPatch};

/// Which of the two registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rule {
    ShareNew = 0,
    Receive = 1,
}

/// What a signature is about: the device, its key and the register.
type Target = (DeviceId, [u8; 32], u8);

/// The state of a register: the counter of its decision and, per author, of
/// the blocks. It only grows.
type Known = (u64, BTreeMap<DeviceId, u64>);

/// The bytes that are signed. The values are numbers, arrays and maps with
/// sorted keys, so there is one form of each.
fn message(domain: &str, data: impl Serialize) -> Vec<u8> {
    serde_json::to_vec(&(domain, data)).expect("rules serialize")
}

/// The device's own word.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Decision {
    seq: u64,
    allow: bool,
    /// The blocks it lifts, by author.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    lifts: BTreeMap<DeviceId, u64>,
    #[serde(with = "hex_sig")]
    sig: [u8; 64],
}

impl Decision {
    fn sign(target: Target, key: &SigningKey, seq: u64, allow: bool, lifts: BTreeMap<DeviceId, u64>) -> Self {
        let mut d = Self { seq, allow, lifts, sig: [0; 64] };
        d.sig = sign_message(key, &d.message(target));
        d
    }

    fn message(&self, target: Target) -> Vec<u8> {
        message("nurvoice-rule-v1", (target, self.seq, self.allow, &self.lifts))
    }

    fn valid(&self, target: Target) -> bool {
        self.seq > 0 && self.lifts.len() <= MAX_DEVICES && verify_message(&target.1, &self.message(target), &self.sig)
    }

    /// Two decisions with one counter exist only after the device was
    /// restored from a backup: the stricter one counts.
    fn rank(&self) -> (u64, bool, [u8; 64]) {
        (self.seq, !self.allow, self.sig)
    }
}

/// Another member's block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Block {
    seq: u64,
    #[serde(with = "hex_sig")]
    sig: [u8; 64],
}

impl Block {
    fn message(target: Target, by: DeviceId, seq: u64) -> Vec<u8> {
        message("nurvoice-block-v1", (target, by, seq))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Register {
    decision: Decision,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    blocks: BTreeMap<DeviceId, Block>,
}

impl Register {
    fn new(target: Target, key: &SigningKey, allow: bool) -> Self {
        Self { decision: Decision::sign(target, key, 1, allow, BTreeMap::new()), blocks: BTreeMap::new() }
    }

    fn allows(&self) -> bool {
        self.decision.allow
            && self.blocks.iter().all(|(by, b)| self.decision.lifts.get(by).is_some_and(|seq| *seq >= b.seq))
    }

    fn known(&self) -> Known {
        (self.decision.seq, self.blocks.iter().map(|(by, b)| (*by, b.seq)).collect())
    }

    fn known_to(&self, seen: &Known) -> bool {
        seen.0 >= self.decision.seq && self.blocks.iter().all(|(by, b)| seen.1.get(by).is_some_and(|seq| *seq >= b.seq))
    }

    fn set(&mut self, target: Target, by: DeviceId, key: &SigningKey, allow: bool) -> Result<(), RuleError> {
        if by != target.0 && allow && !self.allows() {
            return Err(RuleError::Forbidden);
        }
        if allow == self.allows() {
            return Ok(());
        }
        if by == target.0 {
            let seq = self.decision.seq.checked_add(1).ok_or(RuleError::Unavailable)?;
            let mut lifts = std::mem::take(&mut self.decision.lifts);
            if allow {
                lifts.extend(self.known().1);
            }
            self.decision = Decision::sign(target, key, seq, allow, lifts);
        } else {
            let last = self.blocks.get(&by).map(|b| b.seq).max(self.decision.lifts.get(&by).copied());
            let seq = last.unwrap_or(0).checked_add(1).ok_or(RuleError::Unavailable)?;
            self.blocks.insert(by, Block { seq, sig: sign_message(key, &Block::message(target, by, seq)) });
        }
        Ok(())
    }

    /// Joins `other`, whose decision was checked. A block that does not hold
    /// is left out alone.
    fn merge(&mut self, other: &Self, target: Target, list: &DeviceList) {
        if other.decision.rank() > self.decision.rank() {
            self.decision = other.decision.clone();
        }
        for (&by, block) in &other.blocks {
            if self.blocks.get(&by).is_none_or(|b| b.seq < block.seq) && list.holds(target, by, block) {
                self.blocks.insert(by, block.clone());
            }
        }
    }
}

/// The rules of one device, in its [`DeviceRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    share_new: Register,
    receive: Register,
}

impl Rules {
    fn get(&self, rule: Rule) -> &Register {
        match rule {
            Rule::ShareNew => &self.share_new,
            Rule::Receive => &self.receive,
        }
    }
}

/// The rules of the devices with a restriction, as far as a device knows
/// them, signed by it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesSeen {
    revision: u64,
    seen: BTreeMap<DeviceId, [Known; 2]>,
    #[serde(with = "hex_sig")]
    sig: [u8; 64],
}

impl RulesSeen {
    fn message(&self, id: DeviceId, key: &[u8; 32]) -> Vec<u8> {
        message("nurvoice-rules-seen-v1", (id, key, self.revision, &self.seen))
    }

    fn valid(&self, id: DeviceId, key: &[u8; 32]) -> bool {
        self.seen.len() <= MAX_DEVICES && verify_message(key, &self.message(id, key), &self.sig)
    }
}

/// Why a rule was not changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleError {
    /// Nothing to change.
    Empty,
    /// Not a device of the list.
    Unknown,
    /// Only the device itself allows again, and a server has no rules.
    Forbidden,
    /// The device has no rules (an older version).
    Unavailable,
}

impl DeviceRecord {
    fn target(&self, rule: Rule) -> Target {
        (self.id, self.key, rule as u8)
    }

    /// Whether what the device makes from now on is shared; `None` for a
    /// device without rules.
    pub fn shares_new(&self) -> Option<bool> {
        self.rules.as_ref().map(|r| r.share_new.allows())
    }

    /// Whether the device receives what others share; `None` for a device
    /// without rules.
    pub fn receives(&self) -> Option<bool> {
        self.rules.as_ref().map(|r| r.receive.allows())
    }

    fn is_server(&self) -> bool {
        self.profile.as_ref().is_some_and(|p| matches!(p.profile.as_str(), "gateway" | "gpu" | "home"))
    }

    fn knows(&self, target: &DeviceRecord, rule: Rule) -> bool {
        let Some(rules) = &target.rules else { return true };
        self.rules_seen
            .as_ref()
            .and_then(|s| s.seen.get(&target.id))
            .is_some_and(|seen| rules.get(rule).known_to(&seen[rule as usize]))
    }
}

impl DeviceList {
    /// Whether `block` is one of the member `by`. One of a member removed
    /// since still counts: its entry keeps the key.
    fn holds(&self, target: Target, by: DeviceId, block: &Block) -> bool {
        by != target.0
            && self.get(&by).is_some_and(|r| {
                (self.member(r) || !r.is_live()) && verify_message(&r.key, &Block::message(target, by, block.seq), &block.sig)
            })
    }

    /// The first rules of this device; nothing when it has some. An entry
    /// with its key under an earlier id (restored from a backup) keeps what
    /// was forbidden there.
    pub fn init_rules(&mut self, me: DeviceId, key: &SigningKey, share_new: bool, receive: bool) -> Result<(), WriteError> {
        self.check_signer(me, key)?;
        let own = key.verifying_key().to_bytes();
        let earlier = || self.records.values().filter(|r| r.id != me && r.key == own);
        let share_new = share_new && earlier().all(|r| r.shares_new() != Some(false));
        let receive = receive && earlier().all(|r| r.receives() != Some(false));
        let r = self.records.get_mut(&me).filter(|r| r.is_live()).ok_or(WriteError::Unknown)?;
        if r.rules.is_none() {
            r.rules = Some(Rules {
                share_new: Register::new(r.target(Rule::ShareNew), key, share_new),
                receive: Register::new(r.target(Rule::Receive), key, receive),
            });
        }
        Ok(())
    }

    /// `me` changes the rules of `target`: its own both ways, another
    /// device's only to `false`. All of `patch` or nothing.
    pub fn set_rules(&mut self, me: DeviceId, key: &SigningKey, target: DeviceId, patch: RulesPatch) -> Result<(), RuleError> {
        if patch.is_empty() {
            return Err(RuleError::Empty);
        }
        if self.check_signer(me, key).is_err() || self.live(&me).is_none() {
            return Err(RuleError::Unavailable);
        }
        let r = self.live(&target).filter(|r| target == me || self.is_listed(&r.id)).ok_or(RuleError::Unknown)?;
        if r.is_server() {
            return Err(RuleError::Forbidden);
        }
        let mut rules = r.rules.clone().ok_or(RuleError::Unavailable)?;
        if let Some(allow) = patch.share_new {
            rules.share_new.set(r.target(Rule::ShareNew), me, key, allow)?;
        }
        if let Some(allow) = patch.receive {
            rules.receive.set(r.target(Rule::Receive), me, key, allow)?;
        }
        self.records.get_mut(&target).expect("live above").rules = Some(rules);
        Ok(())
    }

    /// Signs which restrictions this device knows, when that changed. Call it before
    /// the list is stored: a signed state is one this device keeps to.
    pub fn confirm_rules(&mut self, me: DeviceId, key: &SigningKey) -> Result<(), WriteError> {
        self.check_signer(me, key)?;
        let seen: BTreeMap<DeviceId, [Known; 2]> = self
            .live_records()
            .filter_map(|r| r.rules.as_ref().map(|v| (r.id, v)))
            .filter(|(_, v)| !v.share_new.allows() || !v.receive.allows())
            .map(|(id, v)| (id, [v.share_new.known(), v.receive.known()]))
            .collect();
        let r = self.records.get_mut(&me).filter(|r| r.is_live()).ok_or(WriteError::Unknown)?;
        let revision = match &r.rules_seen {
            Some(old) if old.seen == seen => return Ok(()),
            None if seen.is_empty() => return Ok(()),
            old => old.as_ref().map_or(0, |o| o.revision).saturating_add(1),
        };
        let mut next = RulesSeen { revision, seen, sig: [0; 64] };
        next.sig = sign_message(key, &next.message(me, &r.key));
        r.rules_seen = Some(next);
        Ok(())
    }

    /// Joins the rules and confirmations of a message whose entries are in
    /// the list already.
    pub(super) fn merge_rules(&mut self, records: &[DeviceRecord], report: &mut MergeReport) {
        for theirs in records {
            let Some(mine) = self.live(&theirs.id).filter(|r| r.key == theirs.key) else { continue };
            if let Some(rules) = &theirs.rules {
                let (share_new, receive) = (mine.target(Rule::ShareNew), mine.target(Rule::Receive));
                if rules.share_new.decision.valid(share_new) && rules.receive.decision.valid(receive) {
                    let bare = |r: &Register| Register { decision: r.decision.clone(), blocks: BTreeMap::new() };
                    let mut next = mine.rules.clone().unwrap_or_else(|| Rules {
                        share_new: bare(&rules.share_new),
                        receive: bare(&rules.receive),
                    });
                    next.share_new.merge(&rules.share_new, share_new, self);
                    next.receive.merge(&rules.receive, receive, self);
                    self.records.get_mut(&theirs.id).expect("live above").rules = Some(next);
                } else {
                    report.rejected += 1;
                }
            }
            if let Some(seen) = &theirs.rules_seen {
                let mine = self.records.get_mut(&theirs.id).expect("live above");
                let newer = mine.rules_seen.as_ref().is_none_or(|old| (old.revision, old.sig) < (seen.revision, seen.sig));
                if newer && seen.valid(theirs.id, &mine.key) {
                    mine.rules_seen = Some(seen.clone());
                }
            }
        }
    }

    /// The rules of a device and how far each came; `None` without rules.
    pub fn rules_of(&self, id: DeviceId) -> Option<RulesView> {
        let r = self.live(&id)?;
        let rules = r.rules.as_ref()?;
        let status = |rule: Rule| {
            // what a device makes, it alone hands out; what the others have,
            // each of them that keeps recordings
            let pending: BTreeSet<DeviceId> = match rule {
                _ if rules.get(rule).allows() => BTreeSet::new(),
                Rule::ShareNew => (!r.knows(r, rule)).then_some(id).into_iter().collect(),
                Rule::Receive => self
                    .live_records()
                    .filter(|o| o.id != id && o.has_archive() && !o.knows(r, rule))
                    .map(|o| o.id)
                    .collect(),
            };
            RuleStatus { effective: pending.is_empty(), pending_devices: pending.iter().map(DeviceId::to_string).collect() }
        };
        Some(RulesView {
            share_new: rules.share_new.allows(),
            receive: rules.receive.allows(),
            share_new_status: Some(status(Rule::ShareNew)),
            receive_status: Some(status(Rule::Receive)),
        })
    }

    /// Whether `me` can change a rule of the device: its own both ways,
    /// another device's while one still allows something.
    pub fn rules_editable(&self, me: DeviceId, id: DeviceId) -> bool {
        self.live(&id).filter(|r| !r.is_server()).is_some_and(|r| {
            r.rules.is_some() && (id == me || r.shares_new() == Some(true) || r.receives() == Some(true))
        })
    }

    /// Whether recordings may be handed to the device `id`; `None` is a
    /// caller of whom nobody knows which device it is. That one may be the
    /// device that is to receive nothing, so it gets nothing while there is one.
    pub fn may_receive(&self, id: Option<DeviceId>) -> bool {
        match id {
            Some(id) => self.get(&id).is_none_or(|r| r.receives() != Some(false)),
            None => self.live_records().all(|r| r.receives() != Some(false)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARE: RulesPatch = RulesPatch { share_new: Some(true), receive: None };
    const KEEP: RulesPatch = RulesPatch { share_new: Some(false), receive: None };
    const RECEIVE: RulesPatch = RulesPatch { share_new: None, receive: Some(true) };
    const REFUSE: RulesPatch = RulesPatch { share_new: None, receive: Some(false) };

    type Peer = (DeviceId, SigningKey);

    fn join(list: &mut DeviceList, by: Option<&Peer>, (id, key): &Peer, at: u64) {
        let d = NewDevice { id: *id, key: key.verifying_key().to_bytes(), name: format!("device{at}"), role: DeviceRole::Full, ticket: String::new() };
        if let Some((by, by_key)) = by {
            list.announce(d.clone(), *by, by_key, at).unwrap();
        }
        list.announce_self(d, key, at).unwrap();
    }

    fn peer(n: u8) -> Peer {
        (DeviceId::from_bytes([n; 16]), SigningKey::from_bytes(&[n; 32]))
    }

    /// Three members with rules, each knowing those of the others.
    fn group() -> (DeviceList, [Peer; 3]) {
        let peers = [1, 2, 3].map(peer);
        let mut list = DeviceList::new();
        for (i, p) in peers.iter().enumerate() {
            join(&mut list, (i > 0).then_some(&peers[0]), p, i as u64 + 1);
            list.describe(p.0, &p.1, "mobile", &["record"]).unwrap();
            list.init_rules(p.0, &p.1, true, true).unwrap();
        }
        for p in &peers {
            list.confirm_rules(p.0, &p.1).unwrap();
        }
        (list, peers)
    }

    fn pending(list: &DeviceList, id: DeviceId) -> Vec<String> {
        list.rules_of(id).unwrap().receive_status.unwrap().pending_devices
    }

    #[test]
    fn only_the_device_itself_allows_again() {
        let (mut list, [(a, ka), (b, kb), (c, kc)]) = group();
        list.set_rules(b, &kb, a, KEEP).unwrap();
        assert_eq!(list.set_rules(b, &kb, a, SHARE), Err(RuleError::Forbidden));
        assert_eq!(list.set_rules(c, &kc, a, SHARE), Err(RuleError::Forbidden));
        // one forbidden part drops the whole change
        let both = RulesPatch { share_new: Some(true), receive: Some(false) };
        assert_eq!(list.set_rules(c, &kc, a, both), Err(RuleError::Forbidden));
        assert_eq!((list.get(&a).unwrap().shares_new(), list.get(&a).unwrap().receives()), (Some(false), Some(true)));
        assert!(list.rules_editable(c, a), "it can still be told to receive nothing");
        list.set_rules(c, &kc, a, REFUSE).unwrap();
        assert!(!list.rules_editable(c, a) && list.rules_editable(a, a));
        list.set_rules(a, &ka, a, SHARE).unwrap();
        assert_eq!((list.get(&a).unwrap().shares_new(), list.get(&a).unwrap().receives()), (Some(true), Some(false)));
        // and a new block counts again after that
        list.set_rules(b, &kb, a, KEEP).unwrap();
        assert_eq!(list.get(&a).unwrap().shares_new(), Some(false));
        assert_eq!(list.set_rules(a, &ka, a, RulesPatch::default()), Err(RuleError::Empty));
        assert_eq!(list.set_rules(a, &ka, DeviceId::from_bytes([9; 16]), KEEP), Err(RuleError::Unknown));
    }

    #[test]
    fn a_forged_an_old_or_a_missing_rule_lifts_nothing() {
        let (mut list, [(a, ka), (b, kb), (c, _)]) = group();
        let before = list.message(a);
        list.set_rules(b, &kb, a, REFUSE).unwrap();
        let held = |l: &DeviceList| !l.may_receive(Some(a));

        // b signs in the name of a, under its own key and under a's id
        let mut forged = list.message(b);
        let rec = forged.records.iter_mut().find(|r| r.id == a).unwrap();
        let target = rec.target(Rule::Receive);
        rec.rules.as_mut().unwrap().receive.decision = Decision::sign(target, &kb, u64::MAX, true, BTreeMap::from([(b, 9)]));
        assert!(list.merge_from(Some(b), forged.records).rejected > 0);
        // a decision of a for its other register does not fit this one
        let mut moved = list.message(a);
        let rec = moved.records.iter_mut().find(|r| r.id == a).unwrap();
        let other = Decision::sign(rec.target(Rule::ShareNew), &ka, 99, true, BTreeMap::from([(b, 9)]));
        rec.rules.as_mut().unwrap().receive.decision = other;
        assert!(list.merge_from(Some(a), moved.records).rejected > 0);
        assert!(held(&list));

        list.merge_from(Some(c), before.records);
        let mut older = list.message(c);
        for r in &mut older.records {
            (r.rules, r.rules_seen) = (None, None);
        }
        assert!(!list.merge_from(Some(c), older.records).changed);
        assert!(held(&list));
        list.remove(b, &ka, a, 9).unwrap();
        assert!(held(&list), "the block outlives the device that set it");
        // a new copy takes it although its author is gone
        let mut fresh = DeviceList::from_records(list.message(a).records);
        assert!(held(&fresh));
        fresh.set_rules(a, &ka, a, RECEIVE).unwrap();
        assert!(!held(&fresh));
    }

    #[test]
    fn a_block_the_device_did_not_see_survives_its_decision() {
        let (mut one, [(a, ka), (b, kb), (c, kc)]) = group();
        let mut two = one.clone();
        one.set_rules(b, &kb, a, REFUSE).unwrap();
        two.set_rules(c, &kc, a, REFUSE).unwrap();
        one.set_rules(a, &ka, a, RECEIVE).unwrap();
        assert!(one.may_receive(Some(a)));
        let (x, y) = (one.message(a), two.message(c));
        one.merge_from(Some(c), y.records);
        two.merge_from(Some(a), x.records);
        assert_eq!(one.get(&a).unwrap().rules, two.get(&a).unwrap().rules, "both orders give the same");
        assert!(!one.may_receive(Some(a)));
        one.set_rules(a, &ka, a, RECEIVE).unwrap();
        two.merge_from(Some(a), one.message(a).records);
        assert!(two.may_receive(Some(a)));
    }

    #[test]
    fn a_stranger_and_an_unlisted_device_block_nothing() {
        let (mut list, [(a, _), (b, _), _]) = group();
        let (stranger, key) = peer(7);
        let mut theirs = list.clone();
        let target = theirs.get(&a).unwrap().target(Rule::Receive);
        let block = Block { seq: 1, sig: sign_message(&key, &Block::message(target, stranger, 1)) };
        theirs.records.get_mut(&a).unwrap().rules.as_mut().unwrap().receive.blocks.insert(stranger, block);
        list.merge_from(Some(b), theirs.message(b).records);
        assert!(list.may_receive(Some(a)));
        // it introduced itself, but nobody took it in
        let mut own = DeviceList::new();
        join(&mut own, None, &(stranger, key), 5);
        list.merge_from(Some(stranger), own.message(stranger).records);
        assert!(list.live(&stranger).is_some() && !list.is_listed(&stranger));
        list.merge_from(Some(b), theirs.message(b).records);
        assert!(list.may_receive(Some(a)));
    }

    #[test]
    fn a_rule_is_effective_when_everyone_who_hands_out_confirmed_it() {
        let (mut list, [(a, ka), (b, kb), (c, kc)]) = group();
        let (mut at_b, mut at_c) = (list.clone(), list.clone());
        assert!(list.rules_of(b).unwrap().receive_status.unwrap().effective);
        list.set_rules(a, &ka, b, RulesPatch { share_new: Some(false), receive: Some(false) }).unwrap();
        list.confirm_rules(a, &ka).unwrap();
        assert_eq!(pending(&list, b), [c.to_string()]);
        assert_eq!(list.rules_of(b).unwrap().share_new_status.unwrap().pending_devices, [b.to_string()]);

        at_c.merge_from(Some(a), list.message(a).records);
        assert_eq!(pending(&at_c, b), [c.to_string()], "having it is no confirmation");
        at_c.confirm_rules(c, &kc).unwrap();
        list.merge_from(Some(c), at_c.message(c).records);
        assert!(pending(&list, b).is_empty());
        at_b.merge_from(Some(c), at_c.message(c).records);
        at_b.confirm_rules(b, &kb).unwrap();
        list.merge_from(Some(b), at_b.message(b).records);
        assert!(list.rules_of(b).unwrap().share_new_status.unwrap().effective);

        // a newer block needs new confirmations, an old one does not count for it
        let old = list.message(c);
        list.set_rules(b, &kb, b, RECEIVE).unwrap();
        list.set_rules(a, &ka, b, REFUSE).unwrap();
        list.confirm_rules(a, &ka).unwrap();
        list.merge_from(Some(c), old.records);
        assert_eq!(pending(&list, b), [c.to_string()]);
        // nor does one somebody else signed
        let mut forged = list.message(a);
        let mine = list.get(&a).unwrap().rules_seen.clone();
        forged.records.iter_mut().find(|r| r.id == c).unwrap().rules_seen = mine;
        list.merge_from(Some(a), forged.records);
        assert_eq!(pending(&list, b), [c.to_string()]);
        // the confirmations of c for other devices are not touched by it
        assert!(pending(&list, a).is_empty());
    }

    #[test]
    fn an_older_device_is_named_as_missing_and_a_router_is_not() {
        let (mut list, [(a, ka), (b, kb), (c, kc)]) = group();
        let (old, router) = (peer(8), peer(9));
        join(&mut list, Some(&(a, ka.clone())), &old, 10);
        join(&mut list, Some(&(a, ka.clone())), &router, 11);
        list.describe(router.0, &router.1, "gateway", &["router"]).unwrap();
        list.set_rules(a, &ka, b, REFUSE).unwrap();
        for (id, key) in [(a, &ka), (b, &kb), (c, &kc)] {
            list.confirm_rules(id, key).unwrap();
        }
        assert_eq!(pending(&list, b), [old.0.to_string()]);
        assert!(list.may_receive(Some(old.0)), "it still syncs");
        assert!(list.rules_of(old.0).is_none() && !list.rules_editable(a, old.0));
        assert_eq!(list.set_rules(a, &ka, old.0, KEEP), Err(RuleError::Unavailable));
        assert_eq!(list.set_rules(a, &ka, router.0, KEEP), Err(RuleError::Forbidden));
        // nobody knows which device this is: it may be b
        assert!(!list.may_receive(None));
        list.set_rules(b, &kb, b, RECEIVE).unwrap();
        assert!(list.may_receive(None));
    }

    #[test]
    fn a_reader_without_rules_keeps_the_signatures_whole() {
        let (mut list, [(a, _), (b, kb), _]) = group();
        list.set_rules(b, &kb, a, KEEP).unwrap();
        let text = serde_json::to_string(&list.message(b)).unwrap();
        let back: DevicesMessage = serde_json::from_str(&text).unwrap();
        assert_eq!(back, list.message(b));
        // what an older version stores and passes on
        let mut old: serde_json::Value = serde_json::from_str(&text).unwrap();
        for r in old["records"].as_array_mut().unwrap() {
            r.as_object_mut().unwrap().remove("rules");
            r.as_object_mut().unwrap().remove("rules_seen");
        }
        let old: DevicesMessage = serde_json::from_value(old).unwrap();
        let mut there = DeviceList::from_records(old.records);
        assert_eq!(there.records().count(), 3);
        assert_eq!(there.merge_from(Some(b), back.records).rejected, 0);
        assert_eq!(there.get(&a).unwrap().shares_new(), Some(false), "back after the update");
    }

    #[test]
    fn a_new_identity_keeps_the_rules_of_the_old_one() {
        let (mut list, [(a, ka), (b, kb), _]) = group();
        list.set_rules(b, &kb, a, REFUSE).unwrap();
        let (new, key) = peer(5);
        list.replace_self(a, &ka, new, &key, 50).unwrap();
        let r = list.live(&new).unwrap();
        assert_eq!((r.shares_new(), r.receives()), (Some(true), Some(false)));
    }

    #[test]
    fn after_a_restore_the_stricter_of_two_equal_decisions_counts() {
        let (mut list, [(a, ka), _, _]) = group();
        let mut restored = list.clone();
        list.set_rules(a, &ka, a, REFUSE).unwrap();
        list.set_rules(a, &ka, a, RECEIVE).unwrap();
        for _ in 0..2 {
            let allow = !restored.may_receive(Some(a));
            restored.set_rules(a, &ka, a, if allow { RECEIVE } else { REFUSE }).unwrap();
        }
        restored.records.get_mut(&a).unwrap().rules.as_mut().unwrap().receive.decision.allow = false;
        let r = restored.records.get_mut(&a).unwrap();
        let target = r.target(Rule::Receive);
        r.rules.as_mut().unwrap().receive.decision = Decision::sign(target, &ka, 3, false, BTreeMap::new());
        let theirs = restored.message(a).records;
        let mine = list.message(a).records;
        list.merge_from(Some(a), theirs);
        restored.merge_from(Some(a), mine);
        assert!(!list.may_receive(Some(a)) && !restored.may_receive(Some(a)));
    }

    #[test]
    fn only_restrictions_are_confirmed() {
        let (mut list, peers) = group();
        let known = |l: &DeviceList| -> Vec<usize> {
            peers.iter().map(|p| l.get(&p.0).unwrap().rules_seen.as_ref().map_or(0, |s| s.seen.len())).collect()
        };
        assert_eq!(known(&list), [0, 0, 0], "a list where everybody shares does not grow with each pair");
        let confirm = |l: &mut DeviceList| peers.iter().for_each(|p| l.confirm_rules(p.0, &p.1).unwrap());
        let [(a, ka), (b, _), _] = &peers;
        list.set_rules(*a, ka, *b, REFUSE).unwrap();
        assert_eq!(pending(&list, *b).len(), 2);
        confirm(&mut list);
        assert_eq!(known(&list), [1, 1, 1]);
        assert!(pending(&list, *b).is_empty());
        // allowed and blocked again: the old confirmation does not count
        let early = list.clone();
        list.set_rules(*b, &peers[1].1, *b, RECEIVE).unwrap();
        confirm(&mut list);
        assert_eq!(known(&list), [0, 0, 0]);
        list.set_rules(*a, ka, *b, REFUSE).unwrap();
        list.merge_from(Some(*a), early.message(*a).records);
        assert_eq!(pending(&list, *b).len(), 2);
    }
}
