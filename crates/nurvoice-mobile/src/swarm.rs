//! The user's own devices as the app shows them: contact, sharing rules,
//! where a recording comes from, how the sync stands. The desktop gives its
//! app the same over HTTP ([`nurvoice_proto::swarm`], with examples).
//!
//! `None` is always "not known", never a permission.
//!
//! A recording kept on this phone is stamped under the phone's shadow origin
//! (`DeviceId::local_shadow`), whose log is never offered to another device;
//! `m_recordings.origin` says which one it is. Sharing it later and keeping it
//! back later both move it to a new id.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nurvoice_proto::devices::{DeviceProfile, RuleError};
use nurvoice_proto::swarm::{self, RulesPatch, SyncFailure};
use nurvoice_proto::sync::DeviceId;
use nurvoice_sync::{Replica, SqliteStore, now_ms};
use rusqlite::params;

use crate::MobileError;
use crate::app::{NurVoiceCore, conn, invalid, runtime, storage};
use crate::devices::{checked_list, may_address, own_rules, save_list};
use crate::place;
use crate::queue::parse_block;
use crate::store;
use crate::types::{BlockReason, RecordingSummary};

const KV_KIND: &str = "device_kind";

/// One of the user's own devices.
#[derive(Clone, Debug, Default, PartialEq, uniffi::Record)]
pub struct SwarmDevice {
    pub id: String,
    pub name: String,
    /// This phone.
    pub local: bool,
    /// `pc`, `laptop`, `iphone`, `ipad` or `server`; an open string.
    pub kind: Option<String>,
    /// `desktop`, `mobile`, `gateway`, `gpu` or `home`; an open string.
    pub profile: Option<String>,
    /// `record`, `compute`, `compute.external`, `router`, `cache`,
    /// `collection`; open strings.
    pub tasks: Vec<String>,
    /// `true`: it answered moments ago; `false`: the last attempt got no
    /// answer; `nil`: nothing recent, or this phone has no way to it.
    pub reachable: Option<bool>,
    pub last_seen_ms: Option<u64>,
    /// Whether what it makes from now on is shared.
    pub share_new: Option<bool>,
    /// Whether it receives what others share.
    pub receive: Option<bool>,
    pub share_new_status: Option<RuleStatus>,
    pub receive_status: Option<RuleStatus>,
    /// At least one rule can be changed from here: on this phone both ways,
    /// for another device only from `true` to `false`.
    pub editable: bool,
}

/// How far a rule has come. `nil` in its place is unknown, never effective.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct RuleStatus {
    /// Every device that could hand something out confirmed this state.
    pub effective: bool,
    /// Ids of the devices whose confirmation is missing.
    pub pending_devices: Vec<String>,
}

impl From<swarm::RuleStatus> for RuleStatus {
    fn from(s: swarm::RuleStatus) -> Self {
        Self { effective: s.effective, pending_devices: s.pending_devices }
    }
}

/// The rules of a device after a change.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct DeviceRules {
    pub share_new: bool,
    pub receive: bool,
    pub share_new_status: Option<RuleStatus>,
    pub receive_status: Option<RuleStatus>,
}

impl From<swarm::Rules> for DeviceRules {
    fn from(r: swarm::Rules) -> Self {
        Self {
            share_new: r.share_new,
            receive: r.receive,
            share_new_status: r.share_new_status.map(Into::into),
            receive_status: r.receive_status.map(Into::into),
        }
    }
}

/// Where a recording comes from and whether the other devices get it. Every
/// [`RecordingSummary`] carries it.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct RecordingShare {
    /// The recording's id for the next call; a change may give it a new one.
    pub recording: String,
    pub shared: Option<bool>,
    /// The mark of this one recording; `nil`: it is as the rule for new ones
    /// had it.
    pub override_shared: Option<bool>,
    /// It can be changed on this phone now.
    pub editable: bool,
    /// Made on this phone. False also while the origin is unknown.
    pub made_here: bool,
    /// Id of the device that made it.
    pub origin: Option<String>,
    /// That device's name, also when it left the list; `nil` for this phone.
    pub origin_name: Option<String>,
}

/// How the exchange with the other devices stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SwarmSync {
    pub running: bool,
    /// The last exchange with any device that went through.
    pub last_ok_ms: Option<u64>,
    /// The devices whose last exchange failed; empty when all is well.
    pub failures: Vec<SwarmSyncFailure>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SwarmSyncFailure {
    pub device: String,
    pub name: String,
    /// `unreachable` or `failed`; an open string.
    pub reason: String,
    /// What only the user can clear: this phone was removed or unpaired there
    /// ([`BlockReason::TokenInvalid`]), or another machine answers.
    pub block: Option<BlockReason>,
    /// The HTTP status the device answered with.
    pub status: Option<u16>,
    /// The technical text, for a details view.
    pub message: String,
    pub at_ms: u64,
}

/// Hears that [`NurVoiceCore::swarm_devices`] or [`NurVoiceCore::swarm_sync`]
/// would answer something else now. Called from a thread of the core; it may
/// call the core.
#[uniffi::export(with_foreign)]
pub trait SwarmObserver: Send + Sync {
    fn swarm_changed(&self);
}

type Seen = (Vec<SwarmDevice>, SwarmSync);

/// The observer, what it was told of last, and the syncs that run.
#[derive(Default)]
pub(crate) struct Watching {
    observer: Mutex<Option<(Arc<dyn SwarmObserver>, Seen)>>,
    running: AtomicU32,
}

/// A sync while it runs.
pub(crate) struct Running<'a>(&'a NurVoiceCore);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.watching.running.fetch_sub(1, Ordering::SeqCst);
        self.0.swarm_moved();
    }
}

/// The devices a recording can come from.
pub(crate) type Names = HashMap<String, String>;

impl NurVoiceCore {
    pub(crate) fn sync_runs(&self) -> Running<'_> {
        self.watching.running.fetch_add(1, Ordering::SeqCst);
        self.swarm_moved();
        Running(self)
    }

    fn seen(&self) -> Option<Seen> {
        let mut devices = self.swarm_devices().ok()?;
        for d in devices.iter_mut().filter(|d| d.reachable == Some(true)) {
            // the time of a device that is there moves with every call
            d.last_seen_ms = None;
        }
        let mut sync = self.swarm_sync();
        if sync.failures.is_empty() && !sync.running {
            sync.last_ok_ms = sync.last_ok_ms.map(|_| 0);
        }
        Some((devices, sync))
    }

    /// Tells the observer when something is different from the last time. Not
    /// with the database locked.
    pub(crate) fn swarm_moved(&self) {
        let mut observer = self
            .watching
            .observer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some((tell, last)) = observer.as_mut() else {
            return;
        };
        let Some(now) = self.seen() else { return };
        if *last != now {
            *last = now;
            let tell = tell.clone();
            runtime().spawn_blocking(move || tell.swarm_changed());
        }
    }

    pub(crate) fn device_kind_in(r: &Replica<SqliteStore>) -> Option<String> {
        store::kv_get(conn(r), KV_KIND).ok().flatten()
    }

    /// The outcome of an archive sync with `node`.
    pub(crate) fn note_archive_sync<T>(&self, node: &str, result: &Result<T, MobileError>) {
        let now = now_ms();
        place::with_stats(&self.lock(), |s| {
            let st = s.nodes.entry(node.to_owned()).or_default();
            match result {
                Ok(_) => {
                    st.archive_ok_ms = now;
                    st.archive_error = None;
                }
                Err(e) => {
                    st.archive_error = Some(place::SyncError::of(e, now));
                }
            }
        });
    }

    /// Who the user's devices are, removed ones too. For names only: the
    /// entries are not checked again.
    pub(crate) fn device_names(r: &Replica<SqliteStore>) -> Names {
        #[derive(serde::Deserialize)]
        struct Entry {
            id: String,
            body: Body,
        }
        #[derive(serde::Deserialize)]
        struct Body {
            name: String,
        }
        let stored = store::kv_get(conn(r), crate::devices::KV_LIST)
            .ok()
            .flatten();
        let entries: Vec<Entry> = stored
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        entries
            .into_iter()
            .filter(|e| !e.body.name.is_empty())
            .map(|e| (e.id, e.body.name))
            .collect()
    }

    /// Fills in what the row alone does not say. `names` is read once, for
    /// the first recording of another device.
    pub(crate) fn complete_share(
        r: &Replica<SqliteStore>,
        s: &mut RecordingSummary,
        names: &mut Option<Names>,
    ) {
        let Some(origin) = s.share.origin.clone() else {
            return;
        };
        let me = r.device().to_string();
        let shadow = DeviceId::parse(&origin).is_ok_and(|d| d.is_local_shadow());
        if origin == me || shadow {
            s.share.made_here = true;
            s.share.editable = true;
            s.share.shared = Some(!shadow);
            s.share.origin = Some(me);
            return;
        }
        // it arrived here, so it is shared
        (s.share.shared, s.share.override_shared) = (Some(true), None);
        s.share.origin_name = names
            .get_or_insert_with(|| Self::device_names(r))
            .get(&origin)
            .cloned();
    }

    /// Tells the replica which recordings are kept here, before anything is
    /// written to them.
    pub(crate) fn load_kept(&self) -> Result<(), MobileError> {
        let mut r = self.lock();
        let kept: Vec<String> = conn(&r)
            .prepare("SELECT uid FROM m_recordings WHERE origin LIKE ?1")
            .and_then(|mut st| st.query_map([store::KEPT_HERE], |row| row.get(0))?.collect())
            .map_err(storage)?;
        let kept = kept.iter().map(|id| crate::app::uid(id)).collect::<Result<Vec<_>, _>>()?;
        r.set_local_only(kept);
        Ok(())
    }

    /// Notes the origin of recordings listed before the column existed.
    pub(crate) fn backfill_origins(&self) -> Result<(), MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let missing: Vec<String> = db
            .prepare("SELECT uid FROM m_recordings WHERE origin IS NULL")
            .and_then(|mut st| st.query_map([], |row| row.get(0))?.collect())
            .map_err(storage)?;
        for id in missing {
            let state = r.recording(crate::app::uid(&id)?).map_err(storage)?;
            if let Some(created) = state.and_then(|s| s.created) {
                db.execute(
                    "UPDATE m_recordings SET origin = ?2 WHERE uid = ?1",
                    [&id, &created.hlc.device.to_string()],
                )
                .map_err(storage)?;
            }
        }
        Ok(())
    }
}

#[uniffi::export]
impl NurVoiceCore {
    /// The user's own devices, this phone first and the others in a fixed
    /// order. No network. Unlike [`Self::devices`] without foreign machines
    /// and pairings the user has not confirmed.
    pub fn swarm_devices(&self) -> Result<Vec<SwarmDevice>, MobileError> {
        let r = self.lock();
        let list = checked_list(&r)?;
        let stats = place::stats_in(&r);
        let now = now_ms();
        let rules = |id: DeviceId, d: SwarmDevice| match list.rules_of(id) {
            Some(rules) => {
                let rules = DeviceRules::from(rules);
                SwarmDevice {
                    share_new: Some(rules.share_new),
                    receive: Some(rules.receive),
                    share_new_status: rules.share_new_status,
                    receive_status: rules.receive_status,
                    editable: list.rules_editable(r.device(), id),
                    ..d
                }
            }
            None => d,
        };
        // until the first change or exchange writes them to the list
        let (share_new, receive) = own_rules(&r);
        let others = list.live_records().filter(|o| !receive && o.id != r.device() && o.has_archive());
        let pending: Vec<String> = others.map(|o| o.id.to_string()).collect();
        let me = SwarmDevice {
            id: r.device().to_string(),
            name: Self::device_name_in(&r),
            local: true,
            kind: Self::device_kind_in(&r),
            profile: Some("mobile".into()),
            tasks: vec!["record".into(), "collection".into()],
            reachable: Some(true),
            share_new: Some(share_new),
            receive: Some(receive),
            share_new_status: Some(RuleStatus { effective: true, pending_devices: vec![] }),
            receive_status: Some(RuleStatus { effective: pending.is_empty(), pending_devices: pending }),
            editable: true,
            ..Default::default()
        };
        let mut devices = vec![rules(r.device(), me)];
        for rec in list
            .live_records()
            .filter(|rec| rec.id != r.device() && list.is_listed(&rec.id))
        {
            let d = swarm::Device::of(rec, r.device());
            if !may_address(&r, &d.id) {
                continue;
            }
            let (seen, failed) = stats
                .nodes
                .get(&d.id)
                .map_or((0, 0), place::NodeStat::contact);
            devices.push(rules(rec.id, SwarmDevice {
                id: d.id,
                name: d.name,
                kind: d.kind,
                profile: d.profile,
                tasks: d.tasks,
                reachable: if failed > seen {
                    Some(false)
                } else {
                    (seen != 0 && now.saturating_sub(seen) < swarm::RECENT_MS).then_some(true)
                },
                last_seen_ms: (seen != 0).then_some(seen),
                ..Default::default()
            }));
        }
        Ok(devices)
    }

    /// One exchange with every paired own device, then
    /// [`Self::swarm_devices`].
    pub async fn refresh_swarm_devices(self: Arc<Self>) -> Result<Vec<SwarmDevice>, MobileError> {
        self.clone().sync_devices().await?;
        self.swarm_devices()
    }

    /// How [`Self::sync_now`] and [`Self::sync_devices`] went last. No
    /// network.
    pub fn swarm_sync(&self) -> SwarmSync {
        let r = self.lock();
        let names = Self::device_names(&r);
        let stats = place::stats_in(&r);
        let active = Self::active_device_in(&r);
        let mut sync = SwarmSync {
            running: self.watching.running.load(Ordering::SeqCst) > 0,
            ..Default::default()
        };
        for node in Self::own_paired_devices(&r) {
            let Some(st) = stats.nodes.get(&node) else {
                continue;
            };
            sync.last_ok_ms = sync
                .last_ok_ms
                .max(Some(st.list_ok_ms.max(st.archive_ok_ms)).filter(|t| *t > 0));
            // Only the archive of the active node is synced: at another one no
            // later round would ever clear the error. No answer is over with
            // the next answer, whatever was asked.
            let archive_error = st.archive_error.as_ref().filter(|_| active.as_ref() == Some(&node));
            let stands = |e: &&place::SyncError| !e.unreachable || e.at_ms > st.contact().0;
            let list_error = st.list_error.as_ref().filter(stands);
            let Some(e) = archive_error.filter(stands).or(list_error).cloned() else {
                continue;
            };
            // a node without a device list is known by its pairing only
            let paired_as = || Self::stored_ticket_for(&r, &node).ok().flatten().map(|(t, _)| t.name);
            sync.failures.push(SwarmSyncFailure {
                name: names.get(&node).cloned().or_else(paired_as).unwrap_or_else(|| node.clone()),
                device: node,
                reason: if e.unreachable {
                    SyncFailure::UNREACHABLE
                } else {
                    SyncFailure::FAILED
                }
                .into(),
                block: e.block.as_deref().and_then(parse_block),
                status: e.status,
                message: e.message,
                at_ms: e.at_ms,
            });
        }
        sync
    }

    /// The one observer of the devices and their sync; `nil` ends it.
    pub fn set_swarm_observer(&self, observer: Option<Arc<dyn SwarmObserver>>) {
        let seen = self.seen().unwrap_or_default();
        *self
            .watching
            .observer
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = observer.map(|o| (o, seen));
    }

    /// Whether this is an `iphone` or an `ipad`, for the other devices. It
    /// is written to the list with the next exchange.
    pub fn set_device_kind(&self, kind: String) -> Result<(), MobileError> {
        if kind.is_empty()
            || DeviceProfile::kind_task(&kind).len() > 32
            || !kind.bytes().all(|b| b.is_ascii_lowercase())
        {
            return Err(invalid("a device kind is one lower-case word"));
        }
        store::kv_set(conn(&self.lock()), KV_KIND, Some(&kind)).map_err(storage)?;
        self.swarm_moved();
        Ok(())
    }

    /// Changes the rules of a device; `nil` leaves one as it is. Another
    /// device can only be restricted (`false`). It holds here at once; the
    /// other devices hear of it with the next [`Self::sync_devices`] or
    /// [`Self::refresh_swarm_devices`].
    pub fn set_device_rules(
        &self,
        device: String,
        share_new: Option<bool>,
        receive: Option<bool>,
    ) -> Result<DeviceRules, MobileError> {
        let missing = || MobileError::NotFound { message: format!("device {device}") };
        let id = DeviceId::parse(&device).map_err(|_| missing())?;
        let rules = {
            let r = self.lock();
            if id != r.device() && !may_address(&r, &device) {
                return Err(missing());
            }
            let mut list = checked_list(&r)?;
            let (me, key) = self.me_in(&r, &mut list)?;
            list.set_rules(me, &key, id, RulesPatch { share_new, receive }).map_err(|e| match e {
                RuleError::Empty => invalid("no rule to change"),
                RuleError::Unknown => missing(),
                RuleError::Forbidden => MobileError::Forbidden { message: "only the device itself allows this".into() },
                RuleError::Unavailable => MobileError::Unavailable { message: "the device has no rules".into() },
            })?;
            list.confirm_rules(me, &key).map_err(|e| storage(format!("device rules: {e:?}")))?;
            save_list(&r, &list)?;
            list.rules_of(id).ok_or_else(missing)?
        };
        self.swarm_moved();
        Ok(rules.into())
    }

    /// The share of one recording, as its row in the list has it.
    pub fn recording_share(&self, recording: String) -> Result<RecordingShare, MobileError> {
        crate::app::uid(&recording)?;
        Self::summary_of(&self.lock(), &recording)?
            .map(|s| s.share)
            .ok_or_else(|| MobileError::NotFound {
                message: format!("recording {recording}"),
            })
    }

    /// Shares one recording of this phone or keeps it here; `nil` drops its
    /// mark, and it goes by the rule for new ones as it is now. Use the
    /// `recording` of the answer from then on. Keeping back a recording whose
    /// audio is not on this phone fails with [`MobileError::Unavailable`]: the
    /// other copies go with it, so the audio has to be fetched first. After
    /// keeping one back, cancel what [`Self::revoked_transfers`] names.
    pub fn set_recording_share(
        &self,
        recording: String,
        shared: Option<bool>,
    ) -> Result<RecordingShare, MobileError> {
        let now = self.recording_share(recording.clone())?;
        let forbidden = || MobileError::Forbidden {
            message: "only the device that made a recording decides about it".into(),
        };
        if !now.editable {
            return Err(forbidden());
        }
        let rec = crate::app::uid(&recording)?;
        let mut r = self.lock();
        let kept = r.is_kept_local(&rec);
        let share = shared.unwrap_or_else(|| own_rules(&r).0);
        if share != kept {
            conn(&r)
                .execute("UPDATE m_recordings SET share = ?2 WHERE uid = ?1", params![recording, shared])
                .map_err(storage)?;
            drop(r);
            return self.recording_share(recording);
        }
        if !share {
            let state = r.recording(rec).map_err(storage)?.unwrap_or_default();
            if state.tracks.values().any(|t| Self::audio_file_in(&r, &t.blob.hash.to_string()).is_none()) {
                return Err(MobileError::Unavailable { message: "the audio is not on this phone".into() });
            }
        }
        let origin = if share { r.device() } else { r.device().local_shadow() };
        let moved = r
            .move_recording(rec, !share, now_ms(), |s, fresh| {
                let (db, fresh) = (s.connection(), fresh.to_string());
                db.execute(
                    "UPDATE m_recordings SET uid = ?2, share = ?3, origin = ?4 WHERE uid = ?1",
                    params![recording, fresh, shared, origin.to_string()],
                )?;
                // no node has the audio under the new id (any more)
                db.execute("UPDATE m_audio SET recording = ?2, sent = 0, on_node = 0 WHERE recording = ?1", [&recording, &fresh])?;
                db.execute(
                    "UPDATE m_queue SET recording = ?2, revoked = revoked OR ?3 WHERE recording = ?1",
                    params![recording, fresh, !share],
                )?;
                db.execute("UPDATE m_fts SET uid = ?2 WHERE uid = ?1", [&recording, &fresh])?;
                db.execute("DELETE FROM m_timeline_sent WHERE recording = ?1", [&recording])?;
                Ok(())
            })
            .map_err(storage)?
            .ok_or_else(forbidden)?;
        Self::refresh(&r, [moved])?;
        if !share {
            self.recall(&r, &moved.to_string())?;
        }
        drop(r);
        self.recording_share(moved.to_string())
    }
}
