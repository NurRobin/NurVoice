//! The phone's copy of the device list: which devices belong together.
//!
//! The list is replicated like data ([`nurvoice_proto::devices`]); the
//! phone keeps its copy in `m_kv`, brings it level with every paired node
//! over `POST /v1/devices` and writes to it with its own device key (the
//! phone's iroh key): its own entry, signed, and the tombstone of a device
//! the user removes. After a scan it introduces the new device to the
//! others ([`nurvoice_net::introduce::connect_new`]).
//!
//! The phone trades the list only with nodes the user said are their own PC
//! (`m_nodes.own`, set by [`NurVoiceCore::set_node_own`]); what a node says of
//! itself (`claims_own`) is only the suggestion for that question. Another
//! machine, or one not asked about yet, is not joined, not countersigned,
//! never listed and gets no archive or sync.
//!
//! The phone's token at a node is an app token, bound to no device. A node
//! with a list lets only bound tokens use it, and binds a token only to an
//! entry that was on its list before, on a [`BindProof`] by that entry's
//! key. So each exchange carries the proof; it takes effect as soon as an
//! own device has listed the phone with its key. Until then the node
//! answers 403 and the phone's list stays what it read elsewhere.

use std::sync::Arc;

use hyper::Method;
use nurvoice_net::introduce::{Hop, connect_new};
use nurvoice_proto::devices::{BindProof, DeviceList, DeviceProfile, DeviceRecord, DeviceRole, DevicesMessage, NewDevice};
use nurvoice_proto::endpoints::DEVICES;
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::sync::DeviceId;
use nurvoice_sync::{Replica, SqliteStore, now_ms};

use crate::{BlockReason, MobileError};
use crate::app::{NurVoiceCore, conn, invalid, runtime, storage};
use crate::place::{self, DeviceRoleKind, PlaceKind};
use crate::store;
use rusqlite::OptionalExtension;

pub(crate) const KV_LIST: &str = "device_list";
/// The rules of this phone (`share_new`, `receive`) beside the list: the
/// entry they are signed in belongs to an id, and a phone restored from a
/// backup takes another one, on a new phone with another key.
const KV_OWN_RULES: &str = "own_rules";
const KV_NAME: &str = "device_name";
const DEFAULT_NAME: &str = "iphone";

/// The phone's copy of the list.
pub(crate) fn list_in(r: &Replica<SqliteStore>) -> DeviceList {
    checked_list(r).unwrap_or_default()
}

/// A list that cannot be read is an error here, not an empty list.
pub(crate) fn checked_list(r: &Replica<SqliteStore>) -> Result<DeviceList, MobileError> {
    let Some(json) = store::kv_get(conn(r), KV_LIST).map_err(storage)? else {
        return Ok(DeviceList::new());
    };
    let records: Vec<DeviceRecord> = serde_json::from_str(&json).map_err(storage)?;
    let list = DeviceList::from_records(records.clone());
    if list.records().ne(&records) {
        return Err(storage("inconsistent device list"));
    }
    Ok(list)
}

pub(crate) fn save_list(r: &Replica<SqliteStore>, list: &DeviceList) -> Result<(), MobileError> {
    let all: Vec<&DeviceRecord> = list.records().collect();
    let json = serde_json::to_string(&all).map_err(storage)?;
    store::kv_set(conn(r), KV_LIST, Some(&json)).map_err(storage)?;
    if let Some(own) = list.get(&r.device()).and_then(rules_in) {
        let own = serde_json::to_string(&own).map_err(storage)?;
        store::kv_set(conn(r), KV_OWN_RULES, Some(&own)).map_err(storage)?;
    }
    Ok(())
}

fn rules_in(entry: &DeviceRecord) -> Option<(bool, bool)> {
    entry.shares_new().zip(entry.receives())
}

/// The role of a live device on the phone's list.
pub(crate) fn role_in(r: &Replica<SqliteStore>, id: DeviceId) -> Option<DeviceRole> {
    list_in(r).role_of(&id)
}

/// Whether the node `id` takes archive data (sync, audio blobs): only a PC
/// the user said is their own, and not when the list marks it removed or
/// compute-only. A node the list does not know is paired only, and takes it.
pub(crate) fn takes_archive_in(r: &Replica<SqliteStore>, id: DeviceId) -> bool {
    let Ok(list) = checked_list(r) else { return false };
    is_own_node(r, &id.to_string()) && matches!(store::kv_get(conn(r), &format!("pair_issuer:{id}")), Ok(None))
        && list.get(&id).is_none_or(DeviceRecord::has_archive)
}

/// What this phone does with recordings: whether new ones are shared, and
/// whether it takes in what others share. Under a new id, what held under the
/// last one; yes to both until something else is known; no to both when that
/// cannot be read.
pub(crate) fn own_rules(r: &Replica<SqliteStore>) -> (bool, bool) {
    let read = || -> Result<Option<(bool, bool)>, MobileError> {
        if let Some(own) = checked_list(r)?.get(&r.device()).and_then(rules_in) {
            return Ok(Some(own));
        }
        let kept = store::kv_get(conn(r), KV_OWN_RULES).map_err(storage)?;
        kept.map(|json| serde_json::from_str(&json).map_err(storage)).transpose()
    };
    match read() {
        Ok(own) => own.unwrap_or((true, true)),
        Err(e) => {
            log::error!("sharing rules: {e}; nothing is shared or taken in");
            (false, false)
        }
    }
}

/// Whether recordings may be handed to the node `id` now.
pub(crate) fn may_give_to(r: &Replica<SqliteStore>, id: DeviceId) -> bool {
    takes_archive_in(r, id) && checked_list(r).is_ok_and(|list| list.may_receive(Some(id)))
}

/// Whether the phone may talk to `node` about the device list: a paired
/// node only when the user said it is their own PC; a device that is on the
/// list and not paired has no word of the user against it.
pub(crate) fn may_address(r: &Replica<SqliteStore>, node: &str) -> bool {
    let row = conn(r)
        .query_row("SELECT own FROM m_nodes WHERE device = ?1", [node], |row| row.get::<_, Option<bool>>(0))
        .optional();
    match row {
        Ok(None) => true,
        Ok(Some(own)) => own == Some(true),
        Err(_) => false,
    }
}

/// Whether the user said the node is their own PC. Nothing else makes it one.
pub(crate) fn is_own_node(r: &Replica<SqliteStore>, node: &str) -> bool {
    conn(r)
        .query_row("SELECT own FROM m_nodes WHERE device = ?1", [node], |row| row.get::<_, Option<bool>>(0))
        .ok()
        .flatten()
        == Some(true)
}

/// A device of the list as the app shows it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DeviceInfo {
    /// The device id.
    pub id: String,
    pub name: String,
    pub role: DeviceRoleKind,
    /// The phone holds a token for it (it can send jobs there).
    pub paired: bool,
    /// The node the app syncs with.
    pub active: bool,
    /// On the list (as opposed to paired only).
    pub listed: bool,
    /// Can take a job now.
    pub reachable: bool,
    /// No measurement behind the numbers yet.
    pub measuring: bool,
    /// Audio seconds per compute second.
    pub rate: Option<f64>,
    /// Seconds until a minute of audio is transcribed there.
    pub minute_s: Option<f64>,
    /// What the user chose for a paired node: `Some(true)` their own PC,
    /// `Some(false)` someone else's machine, `None` not asked yet. A device
    /// that is only on the list is always the user's.
    pub own: Option<bool>,
    /// What the node said of itself; only the suggestion for the choice.
    pub claims_own: Option<bool>,
    /// The switch of a machine that is not the user's own.
    pub enabled: bool,
}

/// What [`NurVoiceCore::sync_devices`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct DevicesReport {
    /// Nodes whose list was brought level.
    pub reached: u32,
    /// Nodes that turned the phone away: its token is bound to no device
    /// of their list (yet), or the node takes no part.
    pub refused: u32,
    /// Nodes without a device list.
    pub no_list: u32,
    /// Nodes that did not answer.
    pub unreachable: u32,
}

/// What [`NurVoiceCore::introduce_new`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct IntroduceReport {
    /// Names of the devices the new one is linked with now.
    pub linked: Vec<String>,
    /// Names of the devices it could not be linked with.
    pub failed: Vec<String>,
}

/// What [`NurVoiceCore::remove_device`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct RemoveReport {
    /// The device was on the list, so a signed tombstone was written.
    pub listed: bool,
    /// Nodes that took the tombstone in.
    pub told: u32,
}

enum Contact {
    /// The list was brought level; the devices the node's answer lists as removed.
    Reached(Vec<DeviceId>),
    Refused,
    NoList,
}

/// Reaches a device of the list through the phone's own token there.
struct PhoneHop<'a>(&'a NurVoiceCore);

impl Hop for PhoneHop<'_> {
    async fn post(&self, device: DeviceId, path: &'static str, body: Vec<u8>) -> Result<(u16, Vec<u8>), String> {
        if !may_address(&self.0.lock(), &device.to_string()) {
            return Err("not a device of the user".into());
        }
        let link = self.0.link_to(&device.to_string()).await.map_err(|e| e.to_string())?;
        let me = self.0.lock().device();
        let a = link
            .json(Method::POST, path, me, Some(body))
            .await
            .map_err(|e| e.to_string())?;
        Ok((a.status.as_u16(), a.body.to_vec()))
    }
}

impl NurVoiceCore {
    /// The name of a device: a paired node's, else the list's.
    pub(crate) fn device_name_of(&self, r: &Replica<SqliteStore>, id: DeviceId) -> Option<String> {
        Self::stored_ticket_for(r, &id.to_string())
            .ok()
            .flatten()
            .map(|(t, _)| t.name)
            .or_else(|| list_in(r).live(&id).map(|rec| rec.body.name.clone()))
    }

    /// Where a transcript was made. The device that stamped it ran it (a
    /// PC files its own results); one the phone stamped itself came back
    /// from the job it sent, whose item knows the place.
    pub(crate) fn transcript_place(
        &self,
        r: &Replica<SqliteStore>,
        recording: &str,
        t: &nurvoice_sync::state::Transcript,
    ) -> Option<String> {
        if t.model == crate::app::PREVIEW_MODEL {
            return None;
        }
        if t.hlc.device != r.device() && !t.hlc.device.is_local_shadow() {
            return self.device_name_of(r, t.hlc.device);
        }
        conn(r)
            .query_row(
                "SELECT origin FROM m_queue WHERE recording = ?1
                   AND stage IN ('transcribed', 'summarized') AND origin IS NOT NULL
                 ORDER BY updated_ms DESC LIMIT 1",
                [recording],
                |row| row.get(0),
            )
            .ok()
    }

    pub(crate) fn device_name_in(r: &Replica<SqliteStore>) -> String {
        store::kv_get(conn(r), KV_NAME)
            .ok()
            .flatten()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_NAME.into())
    }

    /// This phone's id and key as the list knows it, with its own entry on
    /// `list` (signed; written only when it is missing or the name changed).
    pub(crate) fn me_in(
        &self,
        r: &Replica<SqliteStore>,
        list: &mut DeviceList,
    ) -> Result<(DeviceId, SigningKey), MobileError> {
        let me = r.device();
        let key = self.device_signing_key()?;
        let name = Self::device_name_in(r);
        // an entry the node wrote for the phone has no signature yet: sign it
        let current = list.live(&me).filter(|rec| rec.origin.is_some()).map(|rec| (rec.body.name.clone(), rec.body.role));
        if current.as_ref() != Some(&(name.clone(), DeviceRole::Full)) {
            let d = NewDevice {
                id: me,
                key: key.verifying_key().to_bytes(),
                name,
                role: DeviceRole::Full,
                ticket: String::new(),
            };
            list.announce_self(d, &key, now_ms()).map_err(|e| invalid(format!("device list: {e:?}")))?;
        }
        let kind = Self::device_kind_in(r).map(|k| DeviceProfile::kind_task(&k));
        let tasks: Vec<&str> = ["record", "collection"].into_iter().chain(kind.as_deref()).collect();
        list.describe(me, &key, "mobile", &tasks).map_err(|e| invalid(format!("device profile: {e:?}")))?;
        let (share_new, receive) = own_rules(r);
        list.init_rules(me, &key, share_new, receive)
            .and_then(|()| list.confirm_rules(me, &key))
            .map_err(|e| invalid(format!("device rules: {e:?}")))?;
        Ok((me, key))
    }

    pub(crate) fn accept_pending(&self, r: &Replica<SqliteStore>, device: &str) -> Result<(), MobileError> {
        let pending = format!("pair_issuer:{device}");
        let Some(json) = store::kv_get(conn(r), &pending).map_err(storage)? else { return Ok(()) };
        let rec: DeviceRecord = serde_json::from_str(&json).map_err(storage)?;
        if rec.id.to_string() != device { return Err(invalid("wrong pairing issuer")); }
        let mut list = checked_list(r)?;
        let (me, key) = self.me_in(r, &mut list)?;
        list.accept_issuer(me, &key, &rec).map_err(|_| invalid("invalid device identity"))?;
        save_list(r, &list)?;
        store::kv_set(conn(r), &pending, None).map_err(storage)
    }

    /// The new key waits in the secret store, so a renewal cut off between the
    /// change of the list and that of the key is finished at the next open.
    pub(crate) fn finish_renewal(&self) -> Result<(), MobileError> {
        let Some(pending) = store::kv_get(conn(&self.lock()), "identity_change").map_err(storage)? else { return Ok(()) };
        // A pairing is bound to the old identity when its code is redeemed,
        // before the user says whose node it is. A client token issued as
        // foreign is bound to no device and stays.
        let nodes = {
            let r = self.lock();
            let mut query = conn(&r).prepare("SELECT device FROM m_nodes WHERE claims_own = 1 OR (own = 1 AND claims_own IS NULL)
                OR EXISTS (SELECT 1 FROM m_kv WHERE key = 'pair_issuer:' || m_nodes.device)").map_err(storage)?;
            query.query_map([], |row| row.get::<_, String>(0)).map_err(storage)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(storage)?
        };
        for node in nodes { self.unpair(node)?; }
        let mut r = self.lock();
        let (old, new): (DeviceId, DeviceId) = serde_json::from_str(&pending).map_err(storage)?;
        if r.device() != old && r.device() != new { return Err(invalid("wrong pending device identity")); }
        let slot = format!("new-device-key/{new}");
        let bytes: [u8;32] = self.secrets.get(slot.clone())?.ok_or_else(|| storage("missing pending device key"))?
            .try_into().map_err(|_| storage("invalid pending device key"))?;
        let mut list = checked_list(&r)?;
        list.replace_self(old, &self.device_signing_key()?, new, &SigningKey::from_bytes(&bytes), now_ms())
            .map_err(|e| storage(format!("cannot renew device: {e:?}")))?;
        save_list(&r, &list)?;
        r.renew_identity(new).map_err(storage)?;
        self.secrets.set(crate::secrets::IROH_KEY.into(), bytes.to_vec())?;
        store::kv_set(conn(&r), "identity_change", None).map_err(storage)?;
        self.secrets.delete(slot)?;
        Ok(())
    }

    /// One exchange with a node: the phone's list and the proof that binds
    /// its token; the node's answer joins the phone's list. Once the node
    /// let the phone in for the first time, a second exchange hands over
    /// what the first could not (a node that binds a token takes nothing
    /// else from that message).
    async fn exchange_node(&self, node: &str) -> Result<Contact, MobileError> {
        let node_id = DeviceId::parse(node).map_err(|_| invalid(format!("not a device id: {node}")))?;
        if !Self::is_own_node(&self.lock(), node) {
            return Ok(Contact::Refused);
        }
        let was_bound = place::stats_in(&self.lock()).nodes.get(node).is_some_and(|s| s.bound);
        let mut rounds = if was_bound { 1 } else { 2 };
        let mut confirmed = false;
        let mut dead = Vec::new();
        while rounds > 0 {
            rounds -= 1;
            let (me, body) = {
                let r = self.lock();
                let mut list = checked_list(&r)?;
                let (me, key) = self.me_in(&r, &mut list)?;
                save_list(&r, &list)?;
                let mut msg = list.message(me);
                msg.bind = Some(BindProof::sign(&key, me, node_id));
                (me, serde_json::to_vec(&msg).map_err(storage)?)
            };
            let link = self.link_to(node).await?;
            let a = match link.json(Method::POST, DEVICES, me, Some(body)).await {
                Ok(a) => a,
                Err(e) => {
                    self.drop_link(node);
                    return Err(e);
                }
            };
            match a.status.as_u16() {
                200 => {}
                404 => {
                    place::with_stats(&self.lock(), |s| s.nodes.entry(node.into()).or_default().no_list = true);
                    return Ok(Contact::NoList);
                }
                403 => {
                    place::with_stats(&self.lock(), |s| s.nodes.entry(node.into()).or_default().bound = false);
                    return Ok(Contact::Refused);
                }
                _ => return Err(a.error()),
            }
            let answer: DevicesMessage = a.json()?;
            if answer.device != node_id {
                return Ok(Contact::Refused);
            }
            dead = answer.records.iter().filter(|r| !r.is_live()).map(|r| r.id).collect();
            let ended = {
                let r = self.lock();
                // only the answer of the node this phone is bound to joins the
                // list (its token was just taken, and it speaks for itself),
                // and only while the list does not have that node removed or
                // compute-only; a node the list has not seen yet brings its
                // own entry
                let mut ended = Vec::new();
                let mut list = checked_list(&r)?;
                let takes_part = list.get(&node_id).is_none() || list.role_of(&node_id) == Some(DeviceRole::Full);
                if !Self::is_own_node(&r, node) {
                    return Ok(Contact::Refused);
                }
                if takes_part {
                    // the phone paired with this node, so it takes the node in itself, before
                    // and after the merge (the node's entry may only arrive with it): with
                    // that, what the node vouched for (this phone's entry) and signed counts
                    let key = self.device_signing_key().ok();
                    let vouch = |list: &mut DeviceList| {
                        key.as_ref()
                            .is_some_and(|k| list.countersign(node_id, r.device(), k).is_ok_and(|c| c.changed))
                    };
                    vouch(&mut list);
                    let mut report = list.merge_from(Some(node_id), answer.records.clone());
                    if vouch(&mut list) {
                        let again = list.merge_from(Some(node_id), answer.records);
                        report.removed.extend(again.removed);
                    }
                    // the node told of rules this phone did not know: one more
                    // exchange hands it the confirmation
                    let seen = |l: &DeviceList| l.get(&me).and_then(|r| r.rules_seen.clone());
                    let before = seen(&list);
                    if let Some(k) = &key {
                        let _ = list.confirm_rules(me, k);
                    }
                    if seen(&list) != before && !std::mem::replace(&mut confirmed, true) {
                        rounds = rounds.max(1);
                    }
                    save_list(&r, &list)?;
                    // a device the list removed gets no more data from this
                    // phone: its pairing ends here, token and link
                    ended = report.removed;
                }
                place::with_stats(&r, |s| {
                    let st = s.nodes.entry(node.into()).or_default();
                    st.bound = true;
                    st.no_list = false;
                });
                let paired = Self::paired_devices(&r);
                ended.retain(|d| paired.contains(&d.to_string()));
                ended
            };
            for d in &ended {
                let _ = self.unpair(d.to_string());
            }
            if ended.contains(&node_id) {
                break;
            }
        }
        Ok(Contact::Reached(dead))
    }

    /// Brings the list level with the nodes in `nodes`, in parallel.
    async fn exchange_nodes(self: &Arc<Self>, nodes: Vec<String>) -> DevicesReport {
        self.exchange_nodes_seen(nodes).await.0
    }

    /// The same, and for every node that was reached the devices its answer
    /// lists as removed.
    async fn exchange_nodes_seen(self: &Arc<Self>, nodes: Vec<String>) -> (DevicesReport, Vec<Vec<DeviceId>>) {
        let mut set = tokio::task::JoinSet::new();
        for node in nodes {
            let this = self.clone();
            set.spawn(async move {
                let result = this.exchange_node(&node).await;
                let r = this.lock();
                if Self::is_own_node(&r, &node) {
                    place::with_stats(&r, |s| {
                        let st = s.nodes.entry(node).or_default();
                        if matches!(result, Ok(Contact::Reached(_))) {
                            st.list_ok_ms = now_ms();
                        }
                        st.list_error = result.as_ref().err().map(|e| place::SyncError::of(e, now_ms()));
                    });
                }
                result
            });
        }
        let mut report = DevicesReport::default();
        let mut seen = Vec::new();
        while let Some(c) = set.join_next().await {
            match c {
                Ok(Ok(Contact::Reached(dead))) => {
                    report.reached += 1;
                    seen.push(dead);
                }
                Ok(
                    Ok(Contact::Refused)
                    | Err(MobileError::Http { status: 401, .. } | MobileError::Unreachable { reason: BlockReason::TokenInvalid, .. }),
                ) => report.refused += 1,
                Ok(Ok(Contact::NoList)) => report.no_list += 1,
                _ => report.unreachable += 1,
            }
        }
        self.swarm_moved();
        (report, seen)
    }

    fn is_own_node(r: &Replica<SqliteStore>, node: &str) -> bool {
        is_own_node(r, node)
    }

    /// Asks every node that has not said whose it is yet (a pairing from
    /// before the column, or one that did not answer then), whatever its
    /// role, once per contact, for the suggestion of the question. A node
    /// that stays silent is asked at the next one.
    async fn learn_unknown_owners(self: &Arc<Self>) {
        let unknown = Self::nodes_to_ask_owner(&self.lock());
        let mut set = tokio::task::JoinSet::new();
        for device in unknown {
            let this = self.clone();
            set.spawn(async move { this.learn_own(device, Vec::new()).await });
        }
        while set.join_next().await.is_some() {}
    }

    /// The paired nodes to ask over /health: those that have not said whose
    /// they are and that the user has not answered yet.
    fn nodes_to_ask_owner(r: &Replica<SqliteStore>) -> Vec<String> {
        let db = conn(r);
        let Ok(mut st) = db.prepare("SELECT device FROM m_nodes WHERE claims_own IS NULL AND own IS NULL") else {
            return Vec::new();
        };
        st.query_map([], |row| row.get(0)).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    /// The paired nodes known as the user's own: the only ones the list is traded with.
    /// Whether the user's devices may have removed this phone: one it is
    /// paired with no longer takes its token, or it knows them from before
    /// and is paired with none.
    pub(crate) fn may_be_removed(&self) -> Result<bool, MobileError> {
        if self.swarm_sync().failures.iter().any(|f| f.block == Some(BlockReason::TokenInvalid)) {
            return Ok(true);
        }
        let r = self.lock();
        let known = checked_list(&r)?.records().any(|d| d.id != r.device());
        Ok(known && Self::own_paired_devices(&r).is_empty())
    }

    pub(crate) fn own_paired_devices(r: &Replica<SqliteStore>) -> Vec<String> {
        Self::paired_devices(r).into_iter().filter(|n| Self::is_own_node(r, n)).collect()
    }

    fn assign_node(&self, device: String, own: bool) -> Result<(), MobileError> {
        {
            let r = self.lock();
            if own && Self::stored_ticket_for(&r, &device)?.is_some() {
                self.accept_pending(&r, &device)?;
            }
            if !own {
                self.recall_from(&r, &device)?;
            }
            let n = conn(&r)
                .execute("UPDATE m_nodes SET own = ?2 WHERE device = ?1", rusqlite::params![device, own])
                .map_err(storage)?;
            if n == 0 {
                return Err(MobileError::NotFound { message: format!("node {device}") });
            }
        }
        if own {
            // an own PC takes the sync when none does, or when the one that
            // does has no archive and this one has
            let r = self.lock();
            let t = Self::stored_ticket_for(&r, &device)?;
            if let Some((t, _)) = t
                && Self::takes_active_place(&r, &t)?
            {
                store::kv_set(conn(&r), "active_node", Some(&device)).map_err(storage)?;
                drop(r);
                self.forget_route();
            }
            return Ok(());
        }
        self.leave_sync_and_replace(&device)
    }

    /// A node that is no own PC (any more) does not sync: the sync moves to
    /// the newest own PC, and jobs not sent yet that were placed there are
    /// placed again (it stays a place only while its switch is on).
    fn leave_sync_and_replace(&self, device: &str) -> Result<(), MobileError> {
        let r = self.lock();
        let db = conn(&r);
        if store::kv_get(db, "active_node").map_err(storage)?.as_deref() == Some(device) {
            let next: Option<String> = db
                .query_row("SELECT device FROM m_nodes WHERE own = 1 ORDER BY paired_ms DESC LIMIT 1", [], |row| row.get(0))
                .optional()
                .map_err(storage)?;
            // without an own PC left nothing is active
            store::kv_set(db, "active_node", next.as_deref()).map_err(storage)?;
        }
        let enabled: bool = Self::flags_in(&r, device).enabled;
        if !enabled {
            db.execute("UPDATE m_queue SET node = NULL WHERE node = ?1 AND stage = 'recorded'", [device])
                .map_err(storage)?;
        }
        drop(r);
        self.forget_route();
        Ok(())
    }

    /// Whether an own PC is paired, or a foreign machine whose switch is on.
    pub(crate) fn has_own_place(r: &Replica<SqliteStore>) -> bool {
        conn(r)
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM m_nodes WHERE own = 1 OR (own = 0 AND enabled = 1))",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false)
    }

    pub(crate) fn paired_devices(r: &Replica<SqliteStore>) -> Vec<String> {
        let db = conn(r);
        let Ok(mut st) = db.prepare("SELECT device FROM m_nodes ORDER BY paired_ms") else {
            return Vec::new();
        };
        st.query_map([], |row| row.get(0))
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }
}

#[uniffi::export]
impl NurVoiceCore {
    /// Gives this phone a new device id and key, after the user confirmed it.
    /// Transfers are suspended meanwhile; own nodes are paired again after it.
    pub async fn renew_device(self: Arc<Self>, confirm: bool) -> Result<String, MobileError> {
        if !confirm { return Err(invalid("device renewal requires confirmation")); }
        self.clone().suspend().await;
        {
            let r = self.lock();
            if store::kv_get(conn(&r), "identity_change").map_err(storage)?.is_none() {
                let mut list = checked_list(&r)?;
                if list.get(&r.device()).is_none() {
                    self.me_in(&r, &mut list)?;
                    save_list(&r, &list)?;
                }
                if list.records().count() >= nurvoice_proto::devices::MAX_DEVICES { return Err(invalid("device list full")); }
                let new = DeviceId::new();
                let bytes = nurvoice_net::iroh::SecretKey::generate().to_bytes();
                self.secrets.set(format!("new-device-key/{new}"),bytes.to_vec())?;
                let pending = serde_json::to_string(&(r.device(),new)).map_err(storage)?;
                store::kv_set(conn(&r), "identity_change",Some(&pending)).map_err(storage)?;
            }
        }
        self.finish_renewal()?;
        Ok(self.device_id())
    }

    /// The name this phone has on the list; `iphone` until the app sets one.
    pub fn device_name(&self) -> String {
        Self::device_name_in(&self.lock())
    }

    /// Sets the name this phone has on the list. It is written to the list
    /// with the next exchange.
    pub fn set_device_name(&self, name: String) -> Result<(), MobileError> {
        let name = name.trim();
        if name.is_empty() || name.len() > 100 {
            return Err(invalid("a device name has 1 to 100 characters"));
        }
        store::kv_set(conn(&self.lock()), KV_NAME, Some(name)).map_err(storage)?;
        self.swarm_moved();
        Ok(())
    }

    /// The devices of the user: every live device on the list (this phone
    /// not) and every paired node, with name, role and the measured number
    /// for it. Reads what is kept; no network.
    pub fn devices(&self) -> Result<Vec<DeviceInfo>, MobileError> {
        let places = self.placement()?;
        let r = self.lock();
        let list = list_in(&r);
        let me = r.device();
        let active = Self::active_device_in(&r);
        let mut out: Vec<DeviceInfo> = Vec::new();
        for n in Self::paired_devices(&r) {
            let Some((t, _)) = Self::stored_ticket_for(&r, &n)? else { continue };
            let id = DeviceId::parse(&n).ok();
            let flags = Self::flags_in(&r, &n);
            // someone else's machine is never on the list, whatever the list says
            let rec = id.and_then(|i| list.live(&i)).filter(|_| flags.own == Some(true));
            let p = places.iter().find(|p| p.id == n && p.kind == PlaceKind::Own);
            let compute = p.is_some();
            out.push(DeviceInfo {
                active: active.as_deref() == Some(n.as_str()),
                paired: true,
                listed: rec.is_some(),
                name: rec.map_or(t.name.clone(), |x| x.body.name.clone()),
                role: p.map(|p| p.role).unwrap_or_else(|| {
                    rec.map_or(DeviceRoleKind::Full, |x| x.body.role.into())
                }),
                reachable: p.is_some_and(|p| p.reachable),
                measuring: !compute || p.is_some_and(|p| p.measuring),
                rate: p.and_then(|p| p.rate),
                minute_s: p.and_then(|p| p.minute_s),
                own: flags.own,
                claims_own: flags.claims_own,
                enabled: flags.enabled,
                id: n,
            });
        }
        for rec in list.live_records().filter(|rec| rec.id != me) {
            let id = rec.id.to_string();
            if out.iter().any(|d| d.id == id) {
                continue;
            }
            out.push(DeviceInfo {
                id,
                name: rec.body.name.clone(),
                role: rec.body.role.into(),
                paired: false,
                active: false,
                listed: true,
                reachable: false,
                measuring: true,
                rate: None,
                minute_s: None,
                own: Some(true),
                claims_own: None,
                enabled: false,
            });
        }
        Ok(out)
    }

    /// The user's answer to "my PC or someone else's machine" for a paired
    /// node. Only `true` lets the node join the list, be countersigned, sync
    /// and hear of removals; `false` makes it a machine like the cloud: it
    /// takes jobs only while its row is on ([`Self::set_node_enabled`]).
    /// Changing it afterwards removes nothing from the other devices' list;
    /// the phone only stops treating the node as part of it. After `true`
    /// call `sync_devices`.
    pub fn set_node_own(&self, device: String, own: bool) -> Result<(), MobileError> {
        let done = self.assign_node(device, own);
        self.swarm_moved();
        done
    }

    /// The switch of a machine that is not the user's own (off until the
    /// user turns it on). Off: jobs not sent yet go to another place.
    /// Only for a node the user answered with "not my PC" (`own == false`).
    pub fn set_node_enabled(&self, device: String, enabled: bool) -> Result<(), MobileError> {
        let r = self.lock();
        let own: Option<Option<bool>> = conn(&r)
            .query_row("SELECT own FROM m_nodes WHERE device = ?1", [&device], |row| row.get(0))
            .optional()
            .map_err(storage)?;
        match own {
            None => return Err(MobileError::NotFound { message: format!("node {device}") }),
            Some(Some(false)) => {}
            // the switch is for other people's machines only; an own PC is always on
            Some(_) => return Err(MobileError::InvalidInput { message: format!("node {device} is not a machine of another person") }),
        }
        let n = conn(&r)
            .execute("UPDATE m_nodes SET enabled = ?2 WHERE device = ?1", rusqlite::params![device, enabled])
            .map_err(storage)?;
        if n == 0 {
            return Err(MobileError::NotFound { message: format!("node {device}") });
        }
        if !enabled {
            conn(&r)
                .execute("UPDATE m_queue SET node = NULL WHERE node = ?1 AND stage = 'recorded'", [&device])
                .map_err(storage)?;
        }
        Ok(())
    }

    /// Brings the phone's device list level with every paired node (each
    /// exchange also carries the proof that binds the phone's token to
    /// its device, which a node takes once an own device has listed the
    /// phone). Call it with every sync.
    pub async fn sync_devices(self: Arc<Self>) -> Result<DevicesReport, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move {
                let _running = this.sync_runs();
                this.learn_unknown_owners().await;
                let nodes = Self::own_paired_devices(&this.lock());
                this.exchange_nodes(nodes).await
            })
            .await
            .map_err(|e| MobileError::Network { message: e.to_string() })
    }

    /// After a scan: links the new device `device` with every other device
    /// of the list that is listed with a ticket and has the full role (each
    /// of them issues a one-time code, the new one redeems it). Never
    /// fails for a device that cannot be reached; those are in `failed`.
    pub async fn introduce_new(self: Arc<Self>, device: String) -> Result<IntroduceReport, MobileError> {
        let new = DeviceId::parse(&device).map_err(|_| invalid(format!("not a device id: {device}")))?;
        let this = self.clone();
        runtime()
            .spawn(async move {
                this.learn_unknown_owners().await;
                let mut nodes = Self::own_paired_devices(&this.lock());
                // The new device first, so the others get its entry in the
                // same call.
                if let Some(i) = nodes.iter().position(|n| n == &device) {
                    this.exchange_nodes(vec![nodes.swap_remove(i)]).await;
                }
                this.exchange_nodes(nodes).await;
                let (list, me) = {
                    let r = this.lock();
                    (list_in(&r), r.device())
                };
                if list.live(&new).and_then(|r| r.profile.as_ref())
                    .is_some_and(|p| matches!(p.profile.as_str(), "gateway" | "gpu" | "home"))
                {
                    // A server takes no job targets from another device.
                    return IntroduceReport::default();
                }
                let name_of = |id: DeviceId| {
                    list.get(&id).map_or_else(|| id.to_string(), |rec| rec.body.name.clone())
                };
                let report = connect_new(&PhoneHop(&this), &list, new, me).await;
                IntroduceReport {
                    linked: report.linked.iter().map(|(a, _)| name_of(*a)).collect(),
                    // a machine the user said is not theirs is left alone, not failed
                    failed: {
                        let r = this.lock();
                        report
                            .failed
                            .iter()
                            .filter(|(a, _, _)| may_address(&r, &a.to_string()))
                            .map(|(a, _, _)| name_of(*a))
                            .collect()
                    },
                }
            })
            .await
            .map_err(|e| MobileError::Network { message: e.to_string() })
    }

    /// Removes a device of the user: a tombstone signed with the phone's
    /// key goes to every other node, which end the device's pairing; the
    /// phone forgets its token for the device too. Removing is final: the
    /// device comes back only as a new entry (a new device id) that a scan takes in.
    pub async fn remove_device(self: Arc<Self>, device: String) -> Result<RemoveReport, MobileError> {
        let id = DeviceId::parse(&device).map_err(|_| invalid(format!("not a device id: {device}")))?;
        let this = self.clone();
        runtime()
            .spawn(async move {
                let listed = {
                    let r = this.lock();
                    if r.device() == id {
                        return Err(invalid("this phone is not removed from its own list"));
                    }
                    let mut list = checked_list(&r)?;
                    let (me, key) = this.me_in(&r, &mut list)?;
                    let listed = list.get(&id).is_some();
                    if listed {
                        list.remove(id, &key, me, now_ms()).map_err(|e| invalid(format!("device list: {e:?}")))?;
                    }
                    save_list(&r, &list)?;
                    listed
                };
                this.learn_unknown_owners().await;
                let others: Vec<String> =
                    Self::own_paired_devices(&this.lock()).into_iter().filter(|n| *n != device).collect();
                // told: the nodes whose answer lists the device as removed
                let told = if listed {
                    let (_, seen) = this.exchange_nodes_seen(others).await;
                    seen.iter().filter(|dead| dead.contains(&id)).count() as u32
                } else {
                    0
                };
                this.unpair(device)?;
                Ok(RemoveReport { listed, told })
            })
            .await
            .map_err(|e| MobileError::Network { message: e.to_string() })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{IROH_KEY, MemorySecrets, SecretStore};
    use nurvoice_proto::api::Roles;
    use nurvoice_proto::pairing::PairingTicket;

    const NODE: DeviceId = DeviceId::from_bytes([9; 16]);

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_node_is_no_place_for_a_job_and_takes_no_archive_data() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        secrets.set(IROH_KEY.into(), vec![5; 32]).unwrap();
        let core = NurVoiceCore::open_with_secrets(
            crate::CoreConfig {
                data_dir: dir.path().to_string_lossy().into_owned(),
                source: "ios".into(),
                connect_url: None,
                relay_urls: vec![],
                iroh_enabled: false,
                bridge_enabled: false,
            },
            secrets,
        )
        .unwrap();
        let ticket = PairingTicket {
            device: NODE,
            name: "desk".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            addrs: vec!["http://127.0.0.1:1".into()],
            token: "t".into(),
            pairing_code: None,
            tls_sha256: None,
            iroh: None,
            device_key: None,
            bridge_key: None,
            connect_url: None,
        };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        core.set_node_own(NODE.to_string(), true).unwrap();
        let r = core.lock();
        assert_eq!(NurVoiceCore::compute_nodes_in(&r).len(), 1);
        assert!(takes_archive_in(&r, NODE), "paired only: no list entry yet");
        store::kv_set(conn(&r), KV_LIST, Some("invalid")).unwrap();
        assert!(!takes_archive_in(&r, NODE));

        // the node's entry, then its role changes
        let key = SigningKey::from_bytes(&[9; 32]);
        let new = |role| NewDevice { id: NODE, key: key.verifying_key().to_bytes(), name: "desk".into(), role, ticket: String::new() };
        let mut list = DeviceList::new();
        list.announce_self(new(DeviceRole::Full), &key, 10).unwrap();
        save_list(&r, &list).unwrap();
        assert!(takes_archive_in(&r, NODE));
        list.describe(NODE, &key, "gateway", &["router"]).unwrap();
        save_list(&r, &list).unwrap();
        assert!(!takes_archive_in(&r, NODE));
        list.describe(NODE, &key, "desktop", &["collection"]).unwrap();
        list.announce_self(new(DeviceRole::ComputeOnly), &key, 11).unwrap();
        save_list(&r, &list).unwrap();
        assert!(!takes_archive_in(&r, NODE), "compute-only: no sync, no blobs");
        assert_eq!(NurVoiceCore::compute_nodes_in(&r).len(), 1, "but it still computes");

        // removed: tombstone signed by a live member (here the node itself)
        list.announce_self(new(DeviceRole::Full), &key, 12).unwrap();
        list.remove(NODE, &key, NODE, 13).unwrap();
        save_list(&r, &list).unwrap();
        assert!(!takes_archive_in(&r, NODE));
        assert!(NurVoiceCore::compute_nodes_in(&r).is_empty(), "no job goes to a removed device");
        assert!(core.candidates_in(&r, 0, false, now_ms()).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_switch_is_only_for_a_machine_answered_as_not_own() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let ticket = PairingTicket {
            device: NODE,
            name: "desk".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            addrs: vec!["http://127.0.0.1:1".into()],
            token: "t".into(),
            pairing_code: None,
            tls_sha256: None,
            iroh: None,
            device_key: None,
            bridge_key: None,
            connect_url: None,
        };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        // not answered yet: no switch
        assert!(matches!(core.set_node_enabled(NODE.to_string(), true), Err(MobileError::InvalidInput { .. })));
        // another person's machine: the switch works
        core.set_node_own(NODE.to_string(), false).unwrap();
        core.set_node_enabled(NODE.to_string(), true).unwrap();
        // own PC: no switch
        core.set_node_own(NODE.to_string(), true).unwrap();
        assert!(matches!(core.set_node_enabled(NODE.to_string(), false), Err(MobileError::InvalidInput { .. })));
        assert!(matches!(core.set_node_enabled("unknown".into(), true), Err(MobileError::NotFound { .. })));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answered_node_is_not_asked_for_its_owner_again() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let ticket = PairingTicket {
            device: NODE,
            name: "desk".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            addrs: vec!["http://127.0.0.1:1".into()],
            token: "t".into(),
            pairing_code: None,
            tls_sha256: None,
            iroh: None,
            device_key: None,
            bridge_key: None,
            connect_url: None,
        };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        assert_eq!(NurVoiceCore::nodes_to_ask_owner(&core.lock()), vec![NODE.to_string()]);
        core.set_node_own(NODE.to_string(), false).unwrap();
        assert!(NurVoiceCore::nodes_to_ask_owner(&core.lock()).is_empty());
    }

    fn core_in(dir: &std::path::Path) -> Arc<NurVoiceCore> {
        let secrets = MemorySecrets::new();
        secrets.set(IROH_KEY.into(), vec![5; 32]).unwrap();
        NurVoiceCore::open_with_secrets(
            crate::CoreConfig {
                data_dir: dir.to_string_lossy().into_owned(),
                source: "ios".into(),
                connect_url: None,
                relay_urls: vec![],
                iroh_enabled: false,
                bridge_enabled: false,
            },
            secrets,
        )
        .unwrap()
    }

    fn review_ticket() -> PairingTicket {
        PairingTicket {
            device: NODE,
            name: "review".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            addrs: vec!["http://127.0.0.1:1".into()],
            token: "t".into(),
            pairing_code: None,
            tls_sha256: None,
            iroh: None,
            device_key: None,
            bridge_key: None,
            connect_url: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_a_node_claims_is_only_a_suggestion_and_the_users_choice_decides() {
        use nurvoice_proto::placement::CandidateKind;
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let node = NODE.to_string();
        // a lying node claims to be the user's own at the redeem
        let node_view = core.store_pairing(&review_ticket(), Some(true)).unwrap();
        assert_eq!((node_view.own, node_view.claims_own, node_view.enabled), (None, Some(true), false));
        // not asked yet: nothing flows
        let r = core.lock();
        assert!(core.candidates_in(&r, 0, false, now_ms()).is_empty());
        assert!(!takes_archive_in(&r, NODE));
        assert!(NurVoiceCore::own_paired_devices(&r).is_empty());
        drop(r);

        // the user says: someone else's machine
        core.set_node_own(node.clone(), false).unwrap();
        let r = core.lock();
        assert!(!NurVoiceCore::compute_nodes_in(&r)[0].own);
        assert!(core.candidates_in(&r, 0, false, now_ms()).is_empty(), "row off: no candidate");
        assert!(core.candidates_in(&r, 0, true, now_ms()).iter().all(|c| c.kind == CandidateKind::Cloud), "the cloud does not open it");
        assert!(!takes_archive_in(&r, NODE), "no archive, no sync");
        assert!(NurVoiceCore::own_paired_devices(&r).is_empty(), "never traded the list with");
        drop(r);
        // a claim again does not change the choice
        core.store_pairing(&review_ticket(), Some(true)).unwrap();
        assert!(!NurVoiceCore::is_own_node(&core.lock(), &node));

        // its row on: it takes jobs, still no sync
        core.set_node_enabled(node.clone(), true).unwrap();
        let r = core.lock();
        assert_eq!(core.candidates_in(&r, 0, false, now_ms()).iter().map(|c| c.kind).collect::<Vec<_>>(), [CandidateKind::Foreign]);
        assert!(!takes_archive_in(&r, NODE));
        drop(r);
        core.set_node_enabled(node.clone(), false).unwrap();
        assert!(core.candidates_in(&core.lock(), 0, false, now_ms()).is_empty());

        // the user says: my PC
        core.set_node_own(node.clone(), true).unwrap();
        let r = core.lock();
        assert_eq!(core.candidates_in(&r, 0, false, now_ms()).iter().map(|c| c.kind).collect::<Vec<_>>(), [CandidateKind::Own]);
        assert!(takes_archive_in(&r, NODE));
        assert_eq!(NurVoiceCore::own_paired_devices(&r), [node]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_foreign_machine_is_never_on_the_list_and_gives_up_the_sync() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let node = NODE.to_string();
        core.store_pairing(&review_ticket(), None).unwrap();
        assert!(!core.paired_nodes().unwrap()[0].active, "a new pairing is not active until the user says it is theirs");
        assert!(matches!(core.active_ticket(), Err(MobileError::NotPaired)));
        // the node's entry is on the list the phone holds
        let key = SigningKey::from_bytes(&[9; 32]);
        let mut list = DeviceList::new();
        list.announce_self(
            NewDevice { id: NODE, key: key.verifying_key().to_bytes(), name: "review".into(), role: DeviceRole::Full, ticket: String::new() },
            &key,
            10,
        )
        .unwrap();
        save_list(&core.lock(), &list).unwrap();
        core.set_node_own(node.clone(), false).unwrap();
        let row = core.devices().unwrap().into_iter().find(|d| d.id == node).unwrap();
        assert!(!row.listed, "someone else's machine is not listed, whatever the list says");
        assert_eq!((row.own, row.enabled), (Some(false), false));
        assert!(core.set_active_node(node.clone()).is_err(), "it never takes the sync");
        assert!(core.paired_nodes().unwrap().iter().all(|n| !n.active), "nobody is active without an own PC");
        // it is a place only with its row on
        assert!(core.placement().unwrap().is_empty());
        core.set_node_enabled(node, true).unwrap();
        assert_eq!(core.placement().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_own_pc_takes_over_the_sync_from_a_foreign_one() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let other = DeviceId::from_bytes([7; 16]);
        let mut mine = review_ticket();
        mine.device = other;
        mine.name = "desk".into();
        core.store_pairing(&mine, None).unwrap();
        core.set_node_own(other.to_string(), true).unwrap();
        // a node paired later does not take the place, answered or not
        core.store_pairing(&review_ticket(), None).unwrap();
        assert_eq!(core.paired_nodes().unwrap().iter().find(|n| n.active).unwrap().device, other.to_string());
        core.set_node_own(NODE.to_string(), false).unwrap();
        assert_eq!(core.paired_nodes().unwrap().iter().find(|n| n.active).unwrap().device, other.to_string());
        // the active one turns foreign: nothing is active, no own PC is left
        core.set_node_own(other.to_string(), false).unwrap();
        assert!(core.paired_nodes().unwrap().iter().all(|n| !n.active));
        assert!(matches!(core.active_ticket(), Err(MobileError::NotPaired)));
        // the first own PC takes the place
        core.set_node_own(NODE.to_string(), true).unwrap();
        assert_eq!(core.paired_nodes().unwrap().iter().find(|n| n.active).unwrap().device, NODE.to_string());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_not_answered_for_is_not_active_even_when_it_was_kept_so() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        core.store_pairing(&review_ticket(), None).unwrap();
        // what an upgrade leaves: the active key points at a node with no answer
        store::kv_set(conn(&core.lock()), "active_node", Some(&NODE.to_string())).unwrap();
        assert!(core.paired_nodes().unwrap().iter().all(|n| !n.active));
        assert!(matches!(core.active_ticket(), Err(MobileError::NotPaired)));
        assert!(!core.is_active(NODE));
        assert!(matches!(core.clone().send_to_clipboard("x".into()).await, Err(MobileError::NotPaired)));
        assert!(matches!(core.clone().set_push_handle(Some("h".into()), None).await, Err(MobileError::NotPaired)));
        assert!(core.clone().fetch_audio("0".repeat(64), dir.path().to_string_lossy().into_owned(), None).await.is_err());
        // sync has nothing to do and no error
        assert_eq!(core.clone().sync_now().await.unwrap().rounds, 0);
        core.set_node_own(NODE.to_string(), true).unwrap();
        assert!(core.active_ticket().is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_own_pc_with_an_archive_takes_the_place_of_one_that_only_computes() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let other = DeviceId::from_bytes([7; 16]);
        let mut compute = review_ticket();
        compute.device = other;
        compute.roles = Roles::COMPUTE;
        core.store_pairing(&compute, None).unwrap();
        core.set_node_own(other.to_string(), true).unwrap();
        assert!(core.is_active(other));
        core.store_pairing(&review_ticket(), None).unwrap();
        core.set_node_own(NODE.to_string(), true).unwrap();
        assert!(core.is_active(NODE), "it has the archive");
        // and one that computes only does not take it back
        let third = DeviceId::from_bytes([6; 16]);
        let mut t = compute.clone();
        t.device = third;
        core.store_pairing(&t, None).unwrap();
        core.set_node_own(third.to_string(), true).unwrap();
        assert!(core.is_active(NODE));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_the_user_said_is_not_theirs_is_never_addressed_for_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let node = NODE.to_string();
        core.store_pairing(&review_ticket(), None).unwrap();
        assert!(!may_address(&core.lock(), &node), "not answered for yet");
        core.set_node_own(node.clone(), false).unwrap();
        assert!(!may_address(&core.lock(), &node));
        let hop = PhoneHop(&core);
        assert!(hop.post(NODE, DEVICES, Vec::new()).await.is_err());
        core.set_node_own(node.clone(), true).unwrap();
        assert!(may_address(&core.lock(), &node));
        // a device that is on the list and not paired is not held against
        assert!(may_address(&core.lock(), &DeviceId::from_bytes([1; 16]).to_string()));
    }

    fn queued(core: &Arc<NurVoiceCore>, dir: &std::path::Path) -> crate::QueueItem {
        use crate::{RecordingKind, TrackRole};
        let rec = core.create_recording(RecordingKind::Memo, 1_000, 1_000, None).unwrap();
        let f = dir.join("a.m4a");
        std::fs::write(&f, "hello").unwrap();
        core.add_audio(rec.clone(), f.to_string_lossy().into_owned(), "audio/mp4".into(), TrackRole::Mic, 0).unwrap();
        core.enqueue_transcription(rec, false, None).unwrap()[0].clone()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_foreign_machine_called_cloud_is_not_the_cloud() {
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        let mut t = review_ticket();
        t.name = "cloud".into();
        core.store_pairing(&t, None).unwrap();
        core.set_node_own(NODE.to_string(), false).unwrap();
        core.set_node_enabled(NODE.to_string(), true).unwrap();
        let mut it = queued(&core, dir.path());
        let r = core.lock();
        // placed on the machine, which shows under its name
        NurVoiceCore::set_item_node(&r, it.id, Some(&NODE.to_string()));
        it.origin = Some(core.place_name(&r, &NODE.to_string()));
        assert_eq!(it.origin.as_deref(), Some("cloud"));
        assert!(!NurVoiceCore::item_at_cloud(&r, &it));
        assert!(matches!(core.item_target(&r, &it).unwrap(), crate::transfer::ItemTarget::Node(_)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_jobs_say_why_while_no_own_pc_or_switched_on_machine_is_there() {
        use crate::{BlockReason, NetworkConditions, NetworkKind};
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        core.store_pairing(&review_ticket(), None).unwrap();
        queued(&core, dir.path());
        let wifi = || NetworkConditions { network: NetworkKind::Wifi, expensive: false, constrained: false, low_power: false };
        // not answered for: the cloud's reason, the cloud being off
        assert_eq!(core.evaluate_queue(wifi()).unwrap()[0].blocked, Some(BlockReason::NotPaired));
        // someone else's machine with its row off is no place either
        core.set_node_own(NODE.to_string(), false).unwrap();
        assert_eq!(core.evaluate_queue(wifi()).unwrap()[0].blocked, Some(BlockReason::NotPaired));
        // its row on: the job waits for its route, not for a pairing
        core.set_node_enabled(NODE.to_string(), true).unwrap();
        assert_ne!(core.evaluate_queue(wifi()).unwrap()[0].blocked, Some(BlockReason::NotPaired));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_kept_recording_is_computed_only_on_own_machines_that_hand_nothing_on() {
        use nurvoice_proto::placement::CandidateKind;
        let dir = tempfile::tempdir().unwrap();
        let core = core_in(dir.path());
        core.store_pairing(&review_ticket(), None).unwrap();
        core.set_node_own(NODE.to_string(), true).unwrap();
        let mut it = queued(&core, dir.path());
        let node = NODE.to_string();
        let says = |yes| place::with_stats(&core.lock(), |s| s.nodes.entry(node.clone()).or_default().no_external = yes);
        let may = |rec: &str, node: &str| NurVoiceCore::may_compute(&core.lock(), rec, node);
        assert!(may(&it.recording, crate::place::CLOUD_NODE) && may(&it.recording, &node), "a shared one goes anywhere");

        // placed at the cloud, then kept here: it goes away from there
        NurVoiceCore::set_item_node(&core.lock(), it.id, Some(crate::place::CLOUD_NODE));
        let kept = core.set_recording_share(it.recording.clone(), Some(false)).unwrap().recording;
        it = core.queue(false).unwrap().remove(0);
        assert_eq!(it.recording, kept);
        {
            let r = core.lock();
            // no way to the node now: nothing takes it, and not the cloud either
            assert!(!core.place_item(&r, &mut it) && NurVoiceCore::item_node(&r, it.id).is_none());
            let req = r.is_kept_local(&nurvoice_proto::sync::Uid::parse(&kept).unwrap());
            assert!(req);
        }
        assert!(!may(&kept, crate::place::CLOUD_NODE));
        assert!(!may(&kept, &node), "it never said that it keeps audio inside");
        assert!(matches!(core.clone().upload_now(it.id).await, Err(MobileError::Unavailable { .. })));
        says(true);
        assert!(may(&kept, &node));
        // someone else's machine does not, whatever it says
        core.set_node_own(node.clone(), false).unwrap();
        core.set_node_enabled(node.clone(), true).unwrap();
        assert!(!may(&kept, &node));
        let wifi = crate::NetworkConditions { network: crate::NetworkKind::Wifi, expensive: false, constrained: false, low_power: false };
        assert_eq!(core.evaluate_queue(wifi).unwrap()[0].blocked, Some(crate::BlockReason::NotPaired));
        assert_eq!(core.candidates_in(&core.lock(), 0, false, now_ms()).iter().map(|c| c.kind).collect::<Vec<_>>(), [CandidateKind::Foreign]);
    }
}
