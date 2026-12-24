//! Where the phone sends a job: the fastest instance first.
//!
//! The phone submits, so it decides, per job, with the shared rating in
//! [`nurvoice_proto::placement`]: every paired own node and, when the switch
//! is on and a grant is valid, the cloud. A node counts as own only when the
//! user said so when pairing; what it says of itself, or answering the
//! device list, proves nothing. A machine of someone else (tester, app
//! review) is a place like the cloud: only while its own row is on. One
//! the user was not asked about yet is none. What it needs:
//!
//! - the speed of each node: its `/health` (`speeds`), asked only when a
//!   job is waiting to be placed ([`NurVoiceCore::place_jobs`]), never in
//!   idle time;
//! - the way to each node: latency and upload rate per route kind,
//!   measured here (a timed `/health`, the uploads that ran), smoothed and
//!   kept in `m_kv`;
//! - the cloud's speed: learned from its last job, starting from an
//!   assumption. The cloud is never asked and never a candidate while its
//!   switch is off.
//!
//! The choice itself ([`NurVoiceCore::place_item`]) reads only what is
//! kept, so the sync planning of transfers needs no network. A job placed
//! on a node that then fails goes to the next candidate with the same job
//! id, except when it went through the bridge: that result object is
//! written once, so the new try gets a new id.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use hyper::Method;
use nurvoice_proto::api::{Health, JobId, Roles};
use nurvoice_proto::endpoints::HEALTH;
use nurvoice_proto::placement::{
    self, BYTES_PER_AUDIO_S, Candidate, CandidateKind, ModelClass, NodeSpeed, UNKNOWN_AUDIO_S,
};
use nurvoice_proto::sync::DeviceId;
use nurvoice_sync::{Replica, SqliteStore, now_ms};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::app::{NurVoiceCore, conn, runtime};
use crate::cloud::CLOUD_ORIGIN;
use crate::store;
use crate::queue::{block_str, needs_user};
use crate::types::{BlockReason, LanService, PathKind, QueueItem};
use crate::MobileError;

/// The `m_queue.node` value of a job placed on the cloud.
pub const CLOUD_NODE: &str = "cloud";

const KV_STATS: &str = "place_stats";
/// What the cloud is taken to do until its first job: audio seconds per
/// compute second, and seconds to get there and back.
pub const CLOUD_RATE: f64 = 50.0;
pub const CLOUD_PATH_S: f64 = 4.0;
const CLOUD_MODEL: &str = "whisper-large-v3-turbo";
/// A node's `/health` this young is not asked again.
const HEALTH_FRESH_MS: u64 = 30_000;
/// A node that failed is left out this long, unless a probe reaches it.
const DOWN_MS: u64 = 60_000;
/// Jobs remembered per node in [`NodeStat::unanswered`].
const MAX_UNANSWERED: usize = 64;
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const ALPHA: f64 = 0.3;
/// Uploads below this size say little about the rate.
const MIN_RATE_BYTES: u64 = 128 * 1024;
/// A way that takes longer than this for a result is not a measurement.
const MAX_PATH_S: f64 = 120.0;

/// The way to a node or the cloud as measured here.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Path {
    /// Seconds one request takes there and back.
    pub latency_s: f64,
    /// Upload bytes per second; 0 until an upload was measured.
    pub up_bps: f64,
    pub samples: u32,
    pub at_ms: u64,
}

fn smooth(old: f64, new: f64, first: bool) -> f64 {
    if first { new } else { old + ALPHA * (new - old) }
}

impl Path {
    pub(crate) fn note_latency(&mut self, secs: f64, now: u64) {
        if secs.is_finite() && secs >= 0.0 {
            self.latency_s = smooth(self.latency_s, secs, self.samples == 0);
            self.samples += 1;
            self.at_ms = now;
        }
    }

    /// An upload of `bytes` that took `secs` on the wire.
    pub(crate) fn note_upload(&mut self, bytes: u64, secs: f64, now: u64) {
        if bytes < MIN_RATE_BYTES || !(secs.is_finite() && secs > 0.05) {
            return;
        }
        let bps = bytes as f64 / secs;
        self.up_bps = smooth(self.up_bps, bps, self.up_bps == 0.0);
        self.at_ms = now;
    }

    /// Seconds to get `bytes` there; `default_bps` stands in for an upload
    /// rate not measured yet (0: no size term).
    pub(crate) fn seconds(&self, bytes: u64, default_bps: f64) -> f64 {
        let bps = if self.up_bps > 0.0 { self.up_bps } else { default_bps };
        let size = if bps > 0.0 { bytes as f64 / bps } else { 0.0 };
        self.latency_s.max(0.0) + size
    }
}

/// Upload bytes per second assumed for a way of this kind until measured.
fn default_bps(kind: &str) -> f64 {
    match kind {
        "lan" => 10_000_000.0,
        "url" => 2_000_000.0,
        _ => 1_000_000.0,
    }
}

/// The key of a route kind in [`NodeStat::paths`].
pub(crate) fn kind_key(k: PathKind) -> &'static str {
    match k {
        PathKind::HomeNetwork => "lan",
        PathKind::Url => "url",
        PathKind::Iroh => "iroh",
    }
}

/// Why the last exchange with a node failed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct SyncError {
    pub at_ms: u64,
    pub unreachable: bool,
    pub message: String,
    /// What only the user can clear, as [`crate::queue::block_str`].
    #[serde(default)]
    pub block: Option<String>,
    /// What the node answered.
    #[serde(default)]
    pub status: Option<u16>,
}

impl SyncError {
    pub fn of(e: &MobileError, at_ms: u64) -> Self {
        let status = match e {
            MobileError::Http { status, .. } => Some(*status),
            _ => None,
        };
        let block = match e {
            MobileError::Unreachable { reason, .. } if needs_user(*reason) => Some(*reason),
            _ => (status == Some(401)).then_some(BlockReason::TokenInvalid),
        };
        Self {
            at_ms,
            unreachable: block.is_none() && matches!(e, MobileError::Unreachable { .. } | MobileError::Network { .. }),
            message: e.to_string(),
            block: block.map(|b| block_str(b).to_owned()),
            status,
        }
    }

    /// The node itself answered, if only to turn this phone away.
    fn answered(&self) -> bool {
        self.status.is_some() || self.block.as_deref() == Some(block_str(BlockReason::TokenInvalid))
    }
}

/// What is known about one paired node.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct NodeStat {
    pub speeds: Vec<NodeSpeed>,
    /// When `/health` was read.
    pub health_ms: u64,
    /// Last time the node answered, and last time it failed.
    pub ok_ms: u64,
    // The list exchange must not change how a node is rated for jobs.
    #[serde(default)]
    pub list_ok_ms: u64,
    #[serde(default)]
    pub list_error: Option<SyncError>,
    /// The archive sync with it, apart from the list.
    #[serde(default)]
    pub archive_ok_ms: u64,
    #[serde(default)]
    pub archive_error: Option<SyncError>,
    pub down_ms: u64,
    pub paths: BTreeMap<String, Path>,
    pub last_kind: Option<String>,
    /// The node's token is bound to this phone's device on its list.
    pub bound: bool,
    /// The node has no device list (a headless server, an older version).
    pub no_list: bool,
    /// It said that it keeps a recording of this phone from every external
    /// service (`Health::takes_no_external`). `false` until it was asked.
    #[serde(default)]
    pub no_external: bool,
    /// Jobs taken back from it that it has not been heard to cancel. They are
    /// cancelled there at the next contact ([`NurVoiceCore::cancel_recalled`]).
    #[serde(default)]
    pub recalled: Vec<JobId>,
    /// Jobs sent there without an answer that went on to another place, with
    /// their queue item: the node may have them all the same.
    #[serde(default)]
    pub unanswered: Vec<(i64, JobId)>,
}

impl NodeStat {
    /// When it answered last, whatever it was asked, and when it last did not.
    pub(crate) fn contact(&self) -> (u64, u64) {
        let last = |of: fn(&SyncError) -> bool| {
            let errors = [&self.archive_error, &self.list_error].into_iter().flatten();
            errors.filter(|e| of(e)).map(|e| e.at_ms).max().unwrap_or(0)
        };
        (
            self.ok_ms.max(self.list_ok_ms).max(self.archive_ok_ms).max(last(SyncError::answered)),
            self.down_ms.max(last(|e| e.unreachable)),
        )
    }

    fn reachable(&self, now: u64) -> bool {
        !(self.down_ms > self.ok_ms && now.saturating_sub(self.down_ms) < DOWN_MS)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CloudStat {
    pub speed: NodeSpeed,
    pub path: Path,
    pub down_ms: u64,
}

impl Default for CloudStat {
    fn default() -> Self {
        let mut speed = NodeSpeed::new(CLOUD_MODEL);
        speed.rate = CLOUD_RATE;
        speed.loaded = true;
        let path = Path { latency_s: CLOUD_PATH_S, ..Path::default() };
        Self { speed, path, down_ms: 0 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub nodes: BTreeMap<String, NodeStat>,
    #[serde(default)]
    pub cloud: CloudStat,
}

pub(crate) fn stats_in(r: &Replica<SqliteStore>) -> Stats {
    store::kv_get(conn(r), KV_STATS)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn save_stats(r: &Replica<SqliteStore>, s: &Stats) {
    if let Ok(json) = serde_json::to_string(s)
        && let Err(e) = store::kv_set(conn(r), KV_STATS, Some(&json))
    {
        log::warn!("placement: numbers not kept: {e}");
    }
}

/// Reads, changes and keeps the numbers.
pub(crate) fn with_stats<T>(r: &Replica<SqliteStore>, f: impl FnOnce(&mut Stats) -> T) -> T {
    let mut s = stats_in(r);
    let out = f(&mut s);
    save_stats(r, &s);
    out
}

/// What a place is for the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum PlaceKind {
    /// A paired node of the user.
    Own,
    /// The cloud.
    Cloud,
}

/// What a device does in the group of the user's devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DeviceRoleKind {
    /// Archive and sync.
    Full,
    /// Computes jobs only: no archive, no sync.
    ComputeOnly,
}

impl From<nurvoice_proto::devices::DeviceRole> for DeviceRoleKind {
    fn from(r: nurvoice_proto::devices::DeviceRole) -> Self {
        match r {
            nurvoice_proto::devices::DeviceRole::Full => Self::Full,
            nurvoice_proto::devices::DeviceRole::ComputeOnly => Self::ComputeOnly,
        }
    }
}

/// One place a job may go, with the number the app shows.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct PlaceCandidate {
    /// The node's device id, or `"cloud"`.
    pub id: String,
    pub name: String,
    pub kind: PlaceKind,
    pub role: DeviceRoleKind,
    /// Can take a job now.
    pub reachable: bool,
    /// No measurement behind the numbers yet.
    pub measuring: bool,
    /// Audio seconds per compute second of its best model.
    pub rate: Option<f64>,
    /// Seconds until a minute of audio is transcribed there, all in
    /// (wait, load, compute, way).
    pub minute_s: Option<f64>,
}

/// Audio seconds assumed for a job whose length is unknown.
fn audio_seconds(duration_ms: Option<i64>, bytes: u64) -> f64 {
    match duration_ms.filter(|d| *d > 0) {
        Some(d) => d as f64 / 1000.0,
        None if bytes > 0 => bytes as f64 / BYTES_PER_AUDIO_S,
        None => UNKNOWN_AUDIO_S,
    }
}

/// A paired node as placement sees it.
pub(crate) struct NodeRow {
    pub device: String,
    pub name: String,
    pub roles: Roles,
    pub bridge: bool,
    /// The user's own PC: the user said so when pairing it. What the node
    /// says of itself, or answering the device list, does not make one; not
    /// asked yet counts as not.
    pub own: bool,
    /// The switch of a machine that is not the user's own.
    pub enabled: bool,
}

impl NurVoiceCore {
    /// The paired nodes that can compute (or route to one).
    pub(crate) fn compute_nodes_in(r: &Replica<SqliteStore>) -> Vec<NodeRow> {
        let db = conn(r);
        let Ok(mut st) = db.prepare("SELECT device, ticket, own, enabled FROM m_nodes ORDER BY paired_ms") else {
            return Vec::new();
        };
        let rows: Vec<(String, String, Option<bool>, bool)> = st
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default();
        let list = crate::devices::list_in(r);
        rows.into_iter()
            .filter_map(|(device, ticket, own, enabled)| {
                // a removed device is no place for a job any more
                if DeviceId::parse(&device).is_ok_and(|d| list.get(&d).is_some() && list.live(&d).is_none()) {
                    return None;
                }
                let t = crate::pairing::parse_stored(&ticket).ok()?;
                (t.roles.contains(Roles::COMPUTE) || t.roles.contains(Roles::ROUTER)).then(|| NodeRow {
                    own: own == Some(true),
                    enabled,
                    device,
                    name: t.name.clone(),
                    roles: t.roles,
                    bridge: t.bridge_key.is_some(),
                })
            })
            .collect()
    }

    /// Whether a job for `node` can be sent at all: it has a way (a kept
    /// link) or the bridge reaches it.
    fn node_usable(&self, r: &Replica<SqliteStore>, n: &NodeRow) -> bool {
        let cfg = self.config();
        let bridge = n.bridge && cfg.bridge_enabled && cfg.connect_url.is_some();
        bridge || self.link_of_in(r, &n.device).is_some()
    }

    /// The candidates for a job of `bytes`, from what is kept; no network.
    /// `cloud` says whether the cloud may take it (switch on, grant valid).
    pub(crate) fn candidates_in(
        &self,
        r: &Replica<SqliteStore>,
        bytes: u64,
        cloud: bool,
        now: u64,
    ) -> Vec<Candidate> {
        let stats = stats_in(r);
        let mut out = Vec::new();
        for n in Self::compute_nodes_in(r) {
            // someone else's machine is no place like the cloud: only while its own row is on
            if !n.own && !n.enabled {
                continue;
            }
            let stat = stats.nodes.get(&n.device).cloned().unwrap_or_default();
            let link = self.link_of_in(r, &n.device);
            let kind = link
                .as_ref()
                .map(|l| kind_key(l.info.path).to_string())
                .or(stat.last_kind.clone())
                .unwrap_or_else(|| "url".into());
            let path_s = stat
                .paths
                .get(&kind)
                .map_or(0.5, |p| p.seconds(bytes, default_bps(&kind)));
            let speeds = if stat.speeds.is_empty() {
                vec![NodeSpeed::assumed("", true)]
            } else {
                stat.speeds.clone()
            };
            out.push(Candidate {
                id: n.device.clone(),
                kind: if n.own { CandidateKind::Own } else { CandidateKind::Foreign },
                reachable: stat.reachable(now) && self.node_usable(r, &n),
                path_s,
                speeds,
            });
        }
        if cloud {
            out.push(Candidate {
                id: CLOUD_NODE.into(),
                kind: CandidateKind::Cloud,
                reachable: stats.cloud.down_ms == 0
                    || now.saturating_sub(stats.cloud.down_ms) >= DOWN_MS,
                path_s: stats.cloud.path.seconds(bytes, 0.0),
                speeds: vec![stats.cloud.speed.clone()],
            });
        }
        out
    }

    /// Whether the cloud may take a job now: on, and a valid grant.
    pub(crate) fn cloud_usable(&self, r: &Replica<SqliteStore>) -> bool {
        self.cloud_status(r, (now_ms() / 1000) as i64)
            .map(|(_, route)| route.is_some())
            .unwrap_or(false)
    }

    /// The node an item was placed on: a device id or `"cloud"`.
    pub(crate) fn item_node(r: &Replica<SqliteStore>, id: i64) -> Option<String> {
        conn(r)
            .query_row("SELECT node FROM m_queue WHERE id = ?1", [id], |row| row.get(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub(crate) fn set_item_node(r: &Replica<SqliteStore>, id: i64, node: Option<&str>) {
        if let Err(e) = conn(r).execute("UPDATE m_queue SET node = ?2 WHERE id = ?1", params![id, node]) {
            log::warn!("placement: item {id}: {e}");
        }
    }

    /// Whether an item runs at the cloud: it was placed there. The shown
    /// `origin` is only a name; a machine of someone else may be called the
    /// same, so it decides nothing.
    pub(crate) fn item_at_cloud(r: &Replica<SqliteStore>, it: &QueueItem) -> bool {
        Self::item_node(r, it.id).as_deref() == Some(CLOUD_NODE)
    }

    /// The audio seconds of an item: its recording's length, else its size.
    fn item_audio_s(r: &Replica<SqliteStore>, it: &QueueItem) -> f64 {
        let ms: Option<i64> = conn(r)
            .query_row("SELECT duration_ms FROM m_recordings WHERE uid = ?1", [&it.recording], |row| row.get(0))
            .optional()
            .ok()
            .flatten();
        audio_seconds(ms, it.size)
    }

    /// Whether the audio of `recording` may go to `node`. One that is kept on
    /// this phone goes only to the user's own machines and only to be
    /// transcribed: not to the cloud, not to someone else's machine, and only
    /// to one that said it keeps such audio inside. An older one does not.
    pub(crate) fn may_compute(r: &Replica<SqliteStore>, recording: &str, node: &str) -> bool {
        if !Self::is_kept(r, recording) {
            return true;
        }
        stats_in(r).nodes.get(node).is_some_and(|s| s.no_external)
            && Self::compute_nodes_in(r).iter().any(|n| n.device == node && n.own)
    }

    pub(crate) fn is_kept(r: &Replica<SqliteStore>, recording: &str) -> bool {
        nurvoice_proto::sync::Uid::parse(recording).is_ok_and(|id| r.is_kept_local(&id))
    }

    /// The own machines that may turn out to take a kept recording: those
    /// that have not said yet that they do.
    fn unasked_nodes(r: &Replica<SqliteStore>) -> Vec<String> {
        let stats = stats_in(r);
        Self::compute_nodes_in(r)
            .into_iter()
            .filter(|n| n.own && !stats.nodes.get(&n.device).is_some_and(|s| s.no_external))
            .map(|n| n.device)
            .collect()
    }

    /// Asks the own machines that have not said it yet whether they keep
    /// audio inside, for a kept recording that needs a place now.
    pub(crate) async fn ask_no_external(&self) {
        let nodes = Self::unasked_nodes(&self.lock());
        for node in nodes {
            self.probe_node(node, Vec::new()).await;
        }
    }

    /// The best place for an item from what is kept: its id and the
    /// expected seconds until it is done.
    pub(crate) fn choose_cached(&self, r: &Replica<SqliteStore>, it: &QueueItem) -> Option<(String, f64)> {
        let cloud = self.cloud_usable(r) && !Self::is_kept(r, &it.recording);
        let mut cands = self.candidates_in(r, it.size, cloud, now_ms());
        cands.retain(|c| Self::may_compute(r, &it.recording, &c.id));
        placement::choose(&cands, Self::item_audio_s(r, it), None, cloud)
            .map(|(id, t)| (id.to_string(), t))
    }

    /// Places an item that has no place yet: the earliest expected finish
    /// among the own nodes and the cloud (when on). `false`: nothing can
    /// take it now; it stays unplaced and is asked again.
    pub(crate) fn place_item(&self, r: &Replica<SqliteStore>, it: &mut QueueItem) -> bool {
        if let Some(node) = Self::item_node(r, it.id) {
            if Self::may_compute(r, &it.recording, &node) {
                return true;
            }
            // kept on this phone since it was placed there, or the machine
            // took it back
            self.unplace(r, it, &node);
        }
        let Some((id, finish)) = self.choose_cached(r, it) else {
            return false;
        };
        Self::set_item_node(r, it.id, Some(&id));
        it.origin = Some(self.place_name(r, &id));
        log::debug!("placement: item {} goes to {id}, done in {finish:.1} s", it.id);
        true
    }

    /// The name shown for a place: the node's, or the cloud's.
    pub(crate) fn place_name(&self, r: &Replica<SqliteStore>, id: &str) -> String {
        if id == CLOUD_NODE {
            return CLOUD_ORIGIN.into();
        }
        Self::stored_ticket_for(r, id)
            .ok()
            .flatten()
            .map(|(t, _)| t.name)
            .unwrap_or_default()
    }

    /// A job could not be sent to `node` (no answer, or a server error): it
    /// is left out for a while and the item is free for the next candidate.
    /// With the same job id, except after a try over the bridge.
    pub(crate) fn note_node_down(&self, r: &Replica<SqliteStore>, it: &mut QueueItem) {
        let Some(node) = Self::item_node(r, it.id) else {
            return;
        };
        let now = now_ms();
        let sent = it.via.and_then(|_| JobId::parse(&it.job).ok()).map(|job| (it.id, job));
        with_stats(r, |s| {
            if node == CLOUD_NODE {
                s.cloud.down_ms = now;
                return;
            }
            let st = s.nodes.entry(node.clone()).or_default();
            st.down_ms = now;
            if let Some(sent) = sent.filter(|s| !st.unanswered.contains(s)) {
                if st.unanswered.len() >= MAX_UNANSWERED {
                    st.unanswered.remove(0);
                }
                st.unanswered.push(sent);
            }
        });
        self.unplace(r, it, &node);
    }

    /// Takes a job that was to go to `node` away from there.
    fn unplace(&self, r: &Replica<SqliteStore>, it: &mut QueueItem, node: &str) {
        Self::set_item_node(r, it.id, None);
        if it.via == Some(crate::types::Via::Bridge) || node == CLOUD_NODE {
            // the node may hold or have run the first try: its result object
            // is written once, so the next try is a new job
            self.remove_staging(&format!("{}.nvb", it.job));
            it.job = JobId::new().to_string();
            if let Err(e) = conn(r).execute("UPDATE m_queue SET job = ?2 WHERE id = ?1", params![it.id, it.job]) {
                log::warn!("placement: item {}: {e}", it.id);
            }
        }
        it.origin = None;
    }

    /// Folds a finished cloud job into what is known of the cloud: its
    /// speed from the job's own run, its way from the total time on the
    /// phone minus the time at the node.
    pub(crate) fn learn_cloud(
        r: &Replica<SqliteStore>,
        job: &nurvoice_proto::api::Job,
        upload_started_ms: Option<u64>,
        bytes: u64,
    ) {
        let (Some(done), Some(result)) = (&job.finished_ms, &job.result) else {
            return;
        };
        let now = now_ms();
        with_stats(r, |s| {
            if let Some(started) = job.started_ms {
                let compute = done.saturating_sub(started) as f64 / 1000.0;
                placement::update(&mut s.cloud.speed, result.duration, compute, now);
            }
            s.cloud.down_ms = 0;
            if let Some(from) = upload_started_ms {
                let total = now.saturating_sub(from) as f64 / 1000.0;
                let at_node = done.saturating_sub(job.created_ms) as f64 / 1000.0;
                let way = total - at_node;
                if way.is_finite() && (0.0..MAX_PATH_S).contains(&way) {
                    let p = &mut s.cloud.path;
                    if bytes <= MIN_RATE_BYTES * 4 {
                        // the first measurement replaces the assumption
                        let first = p.samples == 0;
                        p.latency_s = smooth(p.latency_s, way, first);
                        p.samples += 1;
                        p.at_ms = now;
                    } else {
                        p.note_upload(bytes, (way - p.latency_s).max(0.1), now);
                    }
                }
            }
        });
    }

    /// An upload to `device` over `kind` finished: its rate counts.
    pub(crate) fn learn_upload(r: &Replica<SqliteStore>, device: &str, kind: PathKind, bytes: u64, secs: f64) {
        let now = now_ms();
        with_stats(r, |s| {
            s.nodes
                .entry(device.to_string())
                .or_default()
                .paths
                .entry(kind_key(kind).to_string())
                .or_default()
                .note_upload(bytes, secs, now);
        });
    }

    /// Asks one node how it stands: finds the way, reads its `/health`
    /// timed. The answer's numbers and the round trip are kept; a node
    /// that does not answer is marked.
    pub(crate) async fn probe_node(&self, device: String, lan: Vec<LanService>) {
        let ticket = {
            let r = self.lock();
            self.ticket_for_in(&r, &device).ok().flatten()
        };
        let Some(ticket) = ticket else {
            return;
        };
        let me = self.lock().device();
        let reached = async {
            let link = self.select_route_to(ticket, lan).await?;
            let t0 = Instant::now();
            let a = link.json(Method::GET, HEALTH, me, None).await?;
            let rtt = t0.elapsed().as_secs_f64();
            if !a.ok() {
                return Err(a.error());
            }
            Ok::<_, MobileError>((link, a.json::<Health>()?, rtt))
        };
        let result = match tokio::time::timeout(PROBE_TIMEOUT, reached).await {
            Ok(r) => r,
            Err(_) => Err(MobileError::Network { message: "no answer in time".into() }),
        };
        let now = now_ms();
        let r = self.lock();
        match result {
            Ok((link, health, rtt)) => {
                // what the node says of this phone's token: kept, so the next
                // choice knows whose machine it is
                if let Some(own) = health.own
                    && let Err(e) = conn(&r).execute("UPDATE m_nodes SET claims_own = ?2 WHERE device = ?1", params![device, own])
                {
                    log::warn!("placement: {device}: {e}");
                }
                let kind = kind_key(link.info.path).to_string();
                with_stats(&r, |s| {
                    let st = s.nodes.entry(device).or_default();
                    // what the node says of itself, fit to rate by (class from the
                    // model name, rate capped, unmeasured as the assumed guess)
                    st.speeds = health.speeds.iter().map(NodeSpeed::from_report).collect();
                    if st.speeds.is_empty() {
                        let model = health.model.as_ref().map(|m| m.name.clone()).unwrap_or_default();
                        st.speeds = vec![NodeSpeed::assumed(model, true)];
                    }
                    st.no_external = health.takes_no_external();
                    st.health_ms = now;
                    st.ok_ms = now;
                    st.paths.entry(kind.clone()).or_default().note_latency(rtt, now);
                    st.last_kind = Some(kind);
                });
            }
            Err(e) => {
                log::debug!("placement: {device} does not answer: {e}");
                with_stats(&r, |s| s.nodes.entry(device).or_default().down_ms = now);
            }
        }
    }

    /// Asks one node once whose it says it is (`own` of its `/health`) and
    /// keeps that as `claims_own`, the suggestion for the user's choice;
    /// never as the choice. Right after pairing with a token ticket; best
    /// effort.
    pub(crate) async fn learn_own(&self, device: String, lan: Vec<LanService>) {
        let ticket = {
            let r = self.lock();
            self.ticket_for_in(&r, &device).ok().flatten()
        };
        let Some(ticket) = ticket else { return };
        let me = self.lock().device();
        let asked = async {
            let link = self.select_route_to(ticket, lan).await?;
            let a = link.json(Method::GET, HEALTH, me, None).await?;
            if !a.ok() {
                return Err(a.error());
            }
            a.json::<Health>()
        };
        if let Ok(Ok(Health { own: Some(own), .. })) = tokio::time::timeout(PROBE_TIMEOUT, asked).await
            && let Err(e) = conn(&self.lock()).execute("UPDATE m_nodes SET claims_own = ?2 WHERE device = ?1", params![device, own])
        {
            log::warn!("placement: {device}: {e}");
        }
    }

    /// Reads the numbers of every paired node whose own are old, in
    /// parallel. Only called with a job waiting.
    async fn probe_nodes(self: &std::sync::Arc<Self>, lan: Vec<LanService>) {
        let now = now_ms();
        let todo: Vec<String> = {
            let r = self.lock();
            let stats = stats_in(&r);
            Self::compute_nodes_in(&r)
                .into_iter()
                // someone else's machine with its row off is not even asked
                .filter(|n| n.own || n.enabled)
                .filter(|n| {
                    let st = stats.nodes.get(&n.device);
                    let fresh = st.is_some_and(|s| now.saturating_sub(s.health_ms) < HEALTH_FRESH_MS);
                    // numbers read a moment ago are not read again for the
                    // next job of the same burst
                    !(fresh && self.link_of_in(&r, &n.device).is_some())
                })
                .map(|n| n.device)
                .collect()
        };
        let mut set = tokio::task::JoinSet::new();
        for device in todo {
            let this = self.clone();
            let lan = lan.clone();
            set.spawn(async move { this.probe_node(device, lan).await });
        }
        while set.join_next().await.is_some() {}
    }

    /// Items that wait for a place.
    fn unplaced(r: &Replica<SqliteStore>) -> Vec<i64> {
        let db = conn(r);
        let Ok(mut st) = db.prepare(
            "SELECT id FROM m_queue WHERE stage = 'recorded' AND node IS NULL ORDER BY id",
        ) else {
            return Vec::new();
        };
        st.query_map([], |row| row.get(0))
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }
}

#[uniffi::export]
impl NurVoiceCore {
    /// Reads the speed and the way of the paired nodes, when a job waits
    /// for a place (never otherwise), and places the waiting jobs. Returns
    /// how many were placed. Call it before `next_transfers`; the cloud is
    /// not asked.
    pub async fn place_jobs(self: std::sync::Arc<Self>, lan: Vec<LanService>) -> Result<u32, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move {
                if Self::unplaced(&this.lock()).is_empty() {
                    return Ok(0);
                }
                this.probe_nodes(lan).await;
                this.swarm_moved();
                let r = this.lock();
                let mut placed = 0;
                for id in Self::unplaced(&r) {
                    let Ok(mut it) = Self::item_in(&r, id) else { continue };
                    if this.place_item(&r, &mut it) {
                        Self::save_item(&r, &it)?;
                        placed += 1;
                    }
                }
                Ok(placed)
            })
            .await
            .map_err(|e| MobileError::Network { message: e.to_string() })?
    }

    /// The places a job may go now with the number measured for each:
    /// every paired node that can compute and, when its switch is on, the
    /// cloud. Reads what is kept; no network.
    pub fn placement(&self) -> Result<Vec<PlaceCandidate>, MobileError> {
        let r = self.lock();
        let now = now_ms();
        let cloud_on = Self::cloud_enabled_in(&r);
        let cands = self.candidates_in(&r, 0, self.cloud_usable(&r), now);
        let minute = |c: &Candidate| c.best_ignoring_reach(60.0);
        let mut out = Vec::new();
        for n in Self::compute_nodes_in(&r) {
            let Some(c) = cands.iter().find(|c| c.id == n.device) else { continue };
            out.push(self.line(c, &n.name, PlaceKind::Own, role_of(&r, &n), now, minute(c)));
        }
        if cloud_on {
            let stats = stats_in(&r);
            let mut c = Candidate {
                id: CLOUD_NODE.into(),
                kind: CandidateKind::Cloud,
                reachable: cands.iter().any(|c| c.id == CLOUD_NODE),
                path_s: stats.cloud.path.seconds(0, 0.0),
                speeds: vec![stats.cloud.speed.clone()],
            };
            if !c.reachable {
                // shown with its number even while it cannot take a job
                c.reachable = false;
            }
            out.push(self.line(&c, CLOUD_ORIGIN, PlaceKind::Cloud, DeviceRoleKind::Full, now, c.best_ignoring_reach(60.0)));
        }
        Ok(out)
    }
}

fn role_of(r: &Replica<SqliteStore>, n: &NodeRow) -> DeviceRoleKind {
    DeviceId::parse(&n.device)
        .ok()
        .and_then(|d| crate::devices::role_in(r, d))
        .map(Into::into)
        .unwrap_or(if n.roles.contains(Roles::COLLECTION) {
            DeviceRoleKind::Full
        } else {
            DeviceRoleKind::ComputeOnly
        })
}

impl NurVoiceCore {
    fn line(
        &self,
        c: &Candidate,
        name: &str,
        kind: PlaceKind,
        role: DeviceRoleKind,
        _now: u64,
        minute: Option<(ModelClass, f64)>,
    ) -> PlaceCandidate {
        let best = c
            .speeds
            .iter()
            .filter(|s| s.rate > 0.0)
            .max_by(|a, b| a.model_class.cmp(&b.model_class).then(a.rate.total_cmp(&b.rate)));
        let measured = best.is_some_and(|s| s.samples > 0);
        PlaceCandidate {
            id: c.id.clone(),
            name: name.to_string(),
            kind,
            role,
            reachable: c.reachable,
            measuring: !measured,
            rate: best.map(|s| s.rate).filter(|_| measured),
            minute_s: minute.map(|m| m.1).filter(|_| measured),
        }
    }
}

trait BestIgnoringReach {
    fn best_ignoring_reach(&self, audio_s: f64) -> Option<(ModelClass, f64)>;
}

impl BestIgnoringReach for Candidate {
    fn best_ignoring_reach(&self, audio_s: f64) -> Option<(ModelClass, f64)> {
        Candidate { reachable: true, ..self.clone() }.best(audio_s, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_latency_plus_the_upload_and_learns_smoothed() {
        let mut p = Path::default();
        p.note_latency(0.2, 1);
        p.note_latency(0.4, 2);
        assert!((p.latency_s - 0.26).abs() < 1e-9, "{}", p.latency_s);
        // no measured rate: the assumption stands in
        assert!((p.seconds(2_000_000, 1_000_000.0) - 2.26).abs() < 1e-9);
        p.note_upload(4_000_000, 2.0, 3);
        assert_eq!(p.up_bps, 2_000_000.0);
        p.note_upload(4_000_000, 1.0, 4);
        assert!((p.up_bps - 2_600_000.0).abs() < 1.0);
        // too small or instant uploads are not measurements
        p.note_upload(1000, 1.0, 5);
        p.note_upload(4_000_000, 0.0, 5);
        assert!((p.up_bps - 2_600_000.0).abs() < 1.0);
        // no assumption, no measurement: latency only
        assert!((Path { latency_s: 4.0, ..Path::default() }.seconds(60_000_000, 0.0) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn audio_length_falls_back_to_the_size_then_to_a_minute() {
        assert_eq!(audio_seconds(Some(30_000), 1), 30.0);
        assert_eq!(audio_seconds(Some(0), 160_000), 10.0);
        assert_eq!(audio_seconds(None, 0), UNKNOWN_AUDIO_S);
    }

    #[test]
    fn a_node_that_failed_is_left_out_until_it_answers_or_the_wait_is_over() {
        let mut st = NodeStat { down_ms: 1_000, ..NodeStat::default() };
        assert!(!st.reachable(1_000 + DOWN_MS - 1));
        assert!(st.reachable(1_000 + DOWN_MS));
        st.ok_ms = 2_000;
        assert!(st.reachable(2_001), "it answered after it failed");
    }

    #[test]
    fn the_cloud_starts_from_the_assumption() {
        let c = CloudStat::default();
        assert_eq!(c.speed.rate, CLOUD_RATE);
        assert_eq!(c.path.latency_s, CLOUD_PATH_S);
        assert_eq!(c.speed.samples, 0);
        assert_eq!(c.speed.model_class, ModelClass::WhisperLarge);
    }

    fn replica() -> Replica<SqliteStore> {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        store::migrate(&mut db).unwrap();
        Replica::open(SqliteStore::new(db).unwrap()).unwrap()
    }

    fn done_job(audio_s: f64, created: u64, started: u64, finished: u64) -> nurvoice_proto::api::Job {
        serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001", "state": "done", "class": "own",
            "created_ms": created, "started_ms": started, "finished_ms": finished,
            "result": {"task": "transcribe", "language": "de", "duration": audio_s, "text": "x", "segments": []}
        }))
        .unwrap()
    }

    #[test]
    fn the_cloud_learns_its_speed_and_way_from_its_last_job() {
        let r = replica();
        // nothing yet: the assumption
        assert_eq!(stats_in(&r).cloud.speed.rate, CLOUD_RATE);
        let now = now_ms();
        // 100 s of audio computed in 2 s (50x), 3 s on the way in all
        let job = done_job(100.0, now - 2_500, now - 2_000, now);
        NurVoiceCore::learn_cloud(&r, &job, Some(now - 5_500), 40_000);
        let c = stats_in(&r).cloud;
        assert!((c.speed.rate - 50.0).abs() < 0.5, "{}", c.speed.rate);
        assert_eq!(c.speed.samples, 1);
        // 5.5 s on the phone, 2.5 s at the node
        assert!((c.path.latency_s - 3.0).abs() < 0.2, "{}", c.path.latency_s);
        // a faster run smooths in, it does not replace
        let job = done_job(100.0, now - 1_100, now - 1_000, now);
        NurVoiceCore::learn_cloud(&r, &job, Some(now - 4_000), 40_000);
        let c = stats_in(&r).cloud;
        assert!(c.speed.rate > 50.0 && c.speed.rate < 100.0, "{}", c.speed.rate);
        assert_eq!(c.speed.samples, 2);
    }

    #[test]
    fn a_failed_job_or_one_without_a_run_teaches_nothing() {
        let r = replica();
        let mut job = done_job(100.0, 1, 2, 3);
        job.result = None;
        NurVoiceCore::learn_cloud(&r, &job, Some(1), 1);
        assert_eq!(stats_in(&r).cloud.speed.samples, 0);
    }
}
