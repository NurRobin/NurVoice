//! The user's own devices as the app shows them: contact, sharing rules,
//! where a recording comes from, how the sync stands. The desktop gives its
//! app the same over HTTP ([`nurvoice_proto::swarm`], with examples).
//!
//! `None` is always "not known", never a permission. The rules are not
//! enforced by any device yet: they read as unknown, nothing is editable and
//! a change fails with [`MobileError::Unavailable`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use nurvoice_proto::devices::DeviceProfile;
use nurvoice_proto::swarm::{self, SyncFailure};
use nurvoice_proto::sync::DeviceId;
use nurvoice_sync::{Replica, SqliteStore, now_ms};

use crate::MobileError;
use crate::app::{NurVoiceCore, conn, invalid, runtime, storage};
use crate::devices::{checked_list, may_address};
use crate::place;
use crate::store;
use crate::types::RecordingSummary;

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

/// The rules of a device after a change.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct DeviceRules {
    pub share_new: bool,
    pub receive: bool,
    pub share_new_status: Option<RuleStatus>,
    pub receive_status: Option<RuleStatus>,
}

/// Where a recording comes from and whether the other devices get it. Every
/// [`RecordingSummary`] carries it.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct RecordingShare {
    /// The recording's id for the next call; a change may give it a new one.
    pub recording: String,
    pub shared: Option<bool>,
    /// The mark of this one recording; `nil` follows the default it was made
    /// under.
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
                    st.archive_error = Some(place::SyncError {
                        at_ms: now,
                        unreachable: matches!(
                            e,
                            MobileError::Unreachable { .. } | MobileError::Network { .. }
                        ),
                        message: e.to_string(),
                    });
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
            s.share.origin = Some(me);
            return;
        }
        // it arrived here, so it is shared
        s.share.shared = Some(true);
        s.share.origin_name = names
            .get_or_insert_with(|| Self::device_names(r))
            .get(&origin)
            .cloned();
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
        let mut devices = vec![SwarmDevice {
            id: r.device().to_string(),
            name: Self::device_name_in(&r),
            local: true,
            kind: Self::device_kind_in(&r),
            profile: Some("mobile".into()),
            tasks: vec!["record".into(), "collection".into()],
            reachable: Some(true),
            ..Default::default()
        }];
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
            devices.push(SwarmDevice {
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
            });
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
            let list_error = (st.list_down_ms > st.list_ok_ms).then(|| place::SyncError {
                at_ms: st.list_down_ms,
                unreachable: true,
                message: "no answer to the device list".into(),
            });
            let Some(e) = st.archive_error.clone().or(list_error) else {
                continue;
            };
            sync.failures.push(SwarmSyncFailure {
                name: names.get(&node).cloned().unwrap_or_else(|| node.clone()),
                device: node,
                reason: if e.unreachable {
                    SyncFailure::UNREACHABLE
                } else {
                    SyncFailure::FAILED
                }
                .into(),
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
    /// device can only be restricted (`false`).
    pub fn set_device_rules(
        &self,
        device: String,
        share_new: Option<bool>,
        receive: Option<bool>,
    ) -> Result<DeviceRules, MobileError> {
        if share_new.is_none() && receive.is_none() {
            return Err(invalid("no rule to change"));
        }
        if !self.swarm_devices()?.iter().any(|d| d.id == device) {
            return Err(MobileError::NotFound {
                message: format!("device {device}"),
            });
        }
        Err(MobileError::Unavailable {
            message: "sharing rules are not available yet".into(),
        })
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
    /// mark. Use the `recording` of the answer from then on.
    pub fn set_recording_share(
        &self,
        recording: String,
        shared: Option<bool>,
    ) -> Result<RecordingShare, MobileError> {
        let now = self.recording_share(recording)?;
        if !now.made_here {
            return Err(MobileError::Forbidden {
                message: "only the device that made a recording decides about it".into(),
            });
        }
        if shared.is_none() && now.override_shared.is_none() {
            return Ok(now);
        }
        Err(MobileError::Unavailable {
            message: "keeping a recording on this phone is not available yet".into(),
        })
    }
}
