//! The queue and its transfers.
//!
//! The app runs uploads and the long poll for results on a background
//! `URLSession`, so they go on while the app is suspended. The core plans
//! them ([`NurVoiceCore::next_transfers`]: URL, headers, body file, pin) and
//! takes the answers ([`NurVoiceCore::transfer_finished`]), moving queue
//! items through their stages. Each transfer carries an id the app keeps in
//! `taskDescription`:
//!
//! | id | what |
//! |---|---|
//! | `up:<item>` | multipart upload, answered with a 202 job |
//! | `res:<item>` | long poll `/v1/jobs/{id}/result?wait=55` |
//! | `bup:<item>` | sealed upload to the bridge mailbox of the node |
//! | `bres:<item>` | sealed result from the app's own bridge mailbox |
//! | `bwait:<item>` | sealed "waits until ..." of a cloud job from the same mailbox |
//! | `blob:<hash>:<start>` | one piece of a resumable blob upload |
//! | `dl:<hash>` | audio download |
//!
//! The transfers of an item end with `:<n>` once its recording was kept on
//! this phone, `n` times so far: those with a smaller number were meant for
//! the job as it was before and are taken back.
//!
//! When the app is in the foreground, [`NurVoiceCore::upload_now`] and
//! [`NurVoiceCore::poll_result`] do the same over any route, iroh included,
//! and [`NurVoiceCore::fetch_audio`] brings a recording's audio to play.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hyper::Method;
use nurvoice_proto::api::{Job, JobId, RequestedPriority, ResponseFormat, TranscriptionRequest};
use nurvoice_proto::connect::{BridgeObjectKind, bridge_mailbox};
use nurvoice_proto::endpoints::{
    AUTHORIZATION, BLOBS_PREFIX, BRIDGE_GATEWAY_KEY, BRIDGE_MAILBOX_KEY, DEVICE_HEADER,
    IDEMPOTENCY_KEY, MAX_WAIT_SECS, RETRY_AFTER, TRANSCRIPTIONS, UPLOAD_LENGTH, UPLOAD_OFFSET,
    WANTS_HEADER, WANTS_NO_EXTERNAL, WANTS_SPEAKERS, blob_path, bridge_path, job_result_path,
};
use nurvoice_proto::pairing::{PairingTicket, fingerprint_hex, parse_hex32};
use nurvoice_proto::sync::{BlobHash, Uid};
use nurvoice_sync::{Replica, SqliteStore, now_ms};
use rusqlite::{OptionalExtension, params};

use crate::app::{NurVoiceCore, conn, invalid, parse_kind, runtime, storage, uid};
use crate::bridge::{self, UploadHeader};
use crate::queue::{self, apply_job, awaiting_result, block_str, needs_upload};
use crate::store;
use crate::timeline::{Timing, update};
use nurvoice_proto::timeline::Reason;
use crate::types::*;
use crate::net::Resume;
use crate::{MobileError, upload};

/// How long a transfer handed to the app counts as running although the
/// app does not list it as a task: covers the moment between planning and
/// `resume()` (and between a task's end and `transfer_finished`), when two
/// pumps run at once. A plan the app never started is planned again after.
const PLANNED_GRACE_MS: u64 = 5 * 60 * 1000;

/// How long finding the way to a node may take longer for the jobs that are
/// still to be cancelled there.
const CANCEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Transfers the core handed to the app and has not heard back about, by
/// id, with the time they were last seen planned or running.
#[derive(Default)]
pub(crate) struct Planned(std::sync::Mutex<std::collections::HashMap<String, u64>>);

impl Planned {
    fn map(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, u64>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The app's running tasks plus what was handed out and may not have
    /// started yet. Refreshes the entries the app lists as running.
    fn busy(&self, in_flight: &[String], now: u64) -> Vec<String> {
        let mut m = self.map();
        for t in in_flight {
            if let Some(at) = m.get_mut(t) {
                *at = now;
            }
        }
        m.retain(|_, at| now.saturating_sub(*at) < PLANNED_GRACE_MS);
        let mut out = in_flight.to_vec();
        out.extend(m.keys().filter(|k| !in_flight.contains(k)).cloned());
        out
    }

    fn add<'a>(&self, ids: impl IntoIterator<Item = &'a TransferRequest>, now: u64) {
        let mut m = self.map();
        for t in ids {
            m.insert(t.transfer_id.clone(), now);
        }
    }

    fn done(&self, id: &str) {
        self.map().remove(id);
    }

    /// Forgets every transfer of a queue item (retried or cancelled).
    pub(crate) fn forget_item(&self, item: i64) {
        self.map().retain(|k, _| item_of(k) != Some(item));
    }
}

/// The queue item a transfer id belongs to (`up`, `res`, `bup`, `bres`,
/// `bwait`).
fn item_of(transfer_id: &str) -> Option<i64> {
    parts_of(transfer_id).map(|(item, _)| item)
}

/// The queue item of a transfer id and how often its recording had been kept
/// here when the transfer was planned.
fn parts_of(transfer_id: &str) -> Option<(i64, i64)> {
    let mut parts = transfer_id.split(':');
    if !matches!(parts.next()?, "up" | "res" | "bup" | "bres" | "bwait") {
        return None;
    }
    let item = parts.next()?.parse().ok()?;
    let kept = parts.next().map_or(Some(0), |n| n.parse().ok())?;
    parts.next().is_none().then_some((item, kept))
}

/// Largest audio file [`NurVoiceCore::fetch_audio`] takes (many hours of
/// speech in any format the app records).
pub const AUDIO_FETCH_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

/// Hears how far a [`NurVoiceCore::fetch_audio`] is, from the core's
/// runtime: about every percent, and once at the start and at the end.
#[uniffi::export(with_foreign)]
pub trait FetchProgress: Send + Sync {
    fn progress(&self, received: u64, total: u64);
}

/// A file being downloaded; removed unless it was renamed into place or
/// (`keep_bytes`) holds bytes a later fetch continues from.
struct Partial {
    path: PathBuf,
    keep_bytes: bool,
    _claim: Option<PartClaim>,
}

impl Drop for Partial {
    fn drop(&mut self) {
        let has_bytes = std::fs::metadata(&self.path).is_ok_and(|m| m.len() > 0);
        if !(self.keep_bytes && has_bytes) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The resumable `.part` files a fetch is writing right now.
static PARTS_IN_USE: std::sync::Mutex<BTreeSet<PathBuf>> =
    std::sync::Mutex::new(BTreeSet::new());

/// One fetch's hold on a resumable `.part` file.
struct PartClaim(PathBuf);

impl PartClaim {
    fn take(path: PathBuf) -> Option<Self> {
        let mut in_use = PARTS_IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        in_use.insert(path.clone()).then_some(PartClaim(path))
    }
}

impl Drop for PartClaim {
    fn drop(&mut self) {
        PARTS_IN_USE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// What a kept `.part` file of a `total`-byte blob holds: its length and
/// hash so far, or None (emptied) when it is longer than the blob.
fn resume_from(file: &mut std::fs::File, total: u64) -> std::io::Result<Option<Resume>> {
    use std::io::{Read, Seek, SeekFrom};
    let have = file.metadata()?.len();
    if have == 0 {
        return Ok(None);
    }
    if have > total {
        file.set_len(0)?;
        return Ok(None);
    }
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = nurvoice_proto::sync::BlobHasher::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    file.seek(SeekFrom::End(0))?;
    Ok(Some(Resume { have, hasher }))
}

const ITEM_SELECT: &str = "SELECT id, job, recording, track, stage, blocked, detail, urgent,
    size, sent, position, progress, attempts, via, created_ms, updated_ms, retry_at_ms,
    node_confirmed, failure_origin, origin, wait_reason FROM m_queue";

fn item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueueItem> {
    let stage: String = row.get(4)?;
    let blocked: Option<String> = row.get(5)?;
    let via: Option<String> = row.get(13)?;
    Ok(QueueItem {
        id: row.get(0)?,
        job: row.get(1)?,
        recording: row.get(2)?,
        track: row.get(3)?,
        stage: queue::parse_stage(&stage),
        blocked: blocked.as_deref().and_then(queue::parse_block),
        detail: row.get(6)?,
        urgent: row.get(7)?,
        size: row.get::<_, i64>(8)? as u64,
        sent: row.get::<_, i64>(9)? as u64,
        position: row.get::<_, Option<i64>>(10)?.map(|p| p as u32),
        progress: row.get::<_, Option<f64>>(11)?.map(|p| p as f32),
        attempts: row.get::<_, i64>(12)? as u32,
        via: via.as_deref().and_then(queue::parse_via),
        created_ms: row.get::<_, i64>(14)? as u64,
        updated_ms: row.get::<_, i64>(15)? as u64,
        retry_at_ms: row.get::<_, Option<i64>>(16)?.map(|t| t as u64),
        node_confirmed: row.get(17)?,
        failure_origin: match row.get::<_, Option<String>>(18)?.as_deref() {
            Some("transport") => Some(FailureOrigin::Transport),
            Some("node_job") => Some(FailureOrigin::NodeJob),
            _ => None,
        },
        origin: row.get(19)?,
        wait_reason: row
            .get::<_, Option<String>>(20)?
            .as_deref()
            .and_then(queue::parse_wait),
    })
}

/// Columns of an item the queue keeps besides the [`QueueItem`].
struct ItemFiles {
    hash: String,
    mime: String,
    kind: Option<String>,
    language: Option<String>,
}

fn header(name: &str, value: impl Into<String>) -> HttpHeader {
    HttpHeader {
        name: name.into(),
        value: value.into(),
    }
}

fn find_header<'a>(headers: &'a [HttpHeader], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn header_u64(headers: &[HttpHeader], name: &str) -> Option<u64> {
    find_header(headers, name).and_then(|v| v.trim().parse().ok())
}

/// How long a refused poll of the app's mailbox waits when the gateway
/// named no new key to prove ownership with.
const OWNER_RETRY_MS: u64 = 60_000;

/// What an answer read into memory may be long: a job with its transcript
/// is some hundred KiB, and nothing else comes back this way.
const MAX_ANSWER: u64 = 64 << 20;

fn body_of(resp: &TransferResponse) -> Result<Vec<u8>, MobileError> {
    match (&resp.body, &resp.body_file) {
        (Some(b), _) => Ok(b.clone()),
        (None, Some(f)) => {
            let len = std::fs::metadata(f).map_err(storage)?.len();
            if len > MAX_ANSWER {
                let _ = std::fs::remove_file(f);
                return Err(invalid(format!("an answer of {len} bytes is not read")));
            }
            let b = std::fs::read(f).map_err(storage)?;
            let _ = std::fs::remove_file(f);
            Ok(b)
        }
        (None, None) => Ok(Vec::new()),
    }
}

pub(crate) fn api_message(body: &[u8]) -> String {
    serde_json::from_slice::<nurvoice_proto::api::ErrorBody>(body)
        .map(|b| b.error.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(body).chars().take(200).collect())
}

/// Where an item's job is, as the plans see it.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ItemTarget {
    Cloud,
    Node(PairingTicket),
    None,
}

impl NurVoiceCore {
    pub(crate) fn item_in(r: &Replica<SqliteStore>, id: i64) -> Result<QueueItem, MobileError> {
        conn(r)
            .query_row(&format!("{ITEM_SELECT} WHERE id = ?1"), [id], item_row)
            .optional()
            .map_err(storage)?
            .ok_or_else(|| MobileError::NotFound {
                message: format!("queue item {id}"),
            })
    }

    fn files_in(r: &Replica<SqliteStore>, id: i64) -> Result<ItemFiles, MobileError> {
        conn(r)
            .query_row(
                "SELECT hash, mime, kind, language FROM m_queue WHERE id = ?1",
                [id],
                |row| {
                    Ok(ItemFiles {
                        hash: row.get(0)?,
                        mime: row.get(1)?,
                        kind: row.get(2)?,
                        language: row.get(3)?,
                    })
                },
            )
            .map_err(storage)
    }

    pub(crate) fn save_item(r: &Replica<SqliteStore>, it: &QueueItem) -> Result<(), MobileError> {
        conn(r)
            .execute(
                "UPDATE m_queue SET stage = ?2, blocked = ?3, detail = ?4, urgent = ?5,
                    sent = ?6, position = ?7, progress = ?8, attempts = ?9, via = ?10,
                    updated_ms = ?11, retry_at_ms = ?12, node_confirmed = ?13, failure_origin = ?14,
                    origin = ?15, wait_reason = ?16
                 WHERE id = ?1",
                params![
                    it.id,
                    queue::stage_str(it.stage),
                    it.blocked.map(block_str),
                    it.detail,
                    it.urgent,
                    it.sent as i64,
                    it.position.map(|p| p as i64),
                    it.progress.map(|p| p as f64),
                    it.attempts as i64,
                    it.via.map(queue::via_str),
                    now_ms() as i64,
                    it.retry_at_ms.map(|t| t as i64),
                    it.node_confirmed,
                    it.failure_origin.map(|origin| match origin {
                        FailureOrigin::Transport => "transport",
                        FailureOrigin::NodeJob => "node_job",
                    }),
                    it.origin,
                    it.wait_reason.map(queue::wait_str),
                ],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub(crate) fn staging(&self, name: &str) -> PathBuf {
        self.dirs.staging.join(name)
    }

    pub(crate) fn remove_staging(&self, name: &str) {
        let _ = std::fs::remove_file(self.staging(name));
    }

    /// The request a job is uploaded with.
    fn transcription_request(&self, r: &Replica<SqliteStore>, it: &QueueItem, f: &ItemFiles) -> TranscriptionRequest {
        TranscriptionRequest {
            response_format: ResponseFormat::VerboseJson,
            language: f.language.clone(),
            archive: false,
            // the node never hears of a recording that is kept here
            phone_recording: Uid::parse(&it.recording).ok().filter(|id| !r.is_kept_local(id)),
            no_external: Self::is_kept(r, &it.recording),
            source: Some(self.config().source),
            priority: if it.urgent {
                RequestedPriority::Urgent
            } else {
                RequestedPriority::Normal
            },
            job_id: JobId::parse(&it.job).ok(),
            kind: f.kind.as_deref().and_then(parse_kind),
            r#async: true,
            ..Default::default()
        }
    }

    fn auth_headers(token: &str, device: &str) -> Vec<HttpHeader> {
        vec![
            header(AUTHORIZATION, format!("Bearer {token}")),
            header(DEVICE_HEADER, device),
        ]
    }

    fn result_poll(
        &self,
        r: &Replica<SqliteStore>,
        base: &str,
        pin: Option<String>,
        token: &str,
        it: &QueueItem,
        not_before: Option<u64>,
    ) -> Option<TransferRequest> {
        let job = JobId::parse(&it.job).ok()?;
        Some(TransferRequest {
            transfer_id: Self::transfer_id(r, "res", it.id),
            purpose: TransferPurpose::JobResult,
            item_id: Some(it.id),
            method: "GET".into(),
            url: format!("{base}{}", job_result_path(&job, MAX_WAIT_SECS)),
            headers: Self::auth_headers(token, &r.device().to_string()),
            body_file: None,
            pinned_sha256: pin,
            not_before_ms: not_before,
        })
    }

    /// Where the key of the Connect server at `connect` is kept, once one of
    /// its answers named it.
    fn gateway_kv(connect: &str) -> String {
        format!("bridge_gateway:{}", connect.trim_end_matches('/'))
    }

    /// The headers that show the gateway the owner of the app's mailbox:
    /// none while its key is unknown (a server from before owners were
    /// checked names none and wants none).
    fn owner_headers(&self, r: &Replica<SqliteStore>, connect: &str) -> Vec<HttpHeader> {
        let gateway = store::kv_get(conn(r), &Self::gateway_kv(connect))
            .ok()
            .flatten()
            .and_then(|h| parse_hex32(&h));
        let Ok(reply) = self.reply() else {
            return Vec::new();
        };
        let Some(proof) = gateway.and_then(|g| bridge::mailbox_access(reply, &g).ok()) else {
            return Vec::new();
        };
        vec![
            header(BRIDGE_MAILBOX_KEY, fingerprint_hex(&reply.public())),
            header(
                "Authorization",
                format!("Bearer {}", fingerprint_hex(&proof)),
            ),
        ]
    }

    /// Keeps the gateway key a bridge answer named; `true` when it is new.
    fn note_gateway_key(&self, r: &Replica<SqliteStore>, headers: &[HttpHeader]) -> bool {
        let Some(named) = find_header(headers, BRIDGE_GATEWAY_KEY)
            .map(str::trim)
            .filter(|h| parse_hex32(h).is_some())
        else {
            return false;
        };
        let Some(connect) = self.config().connect_url else {
            return false;
        };
        let key = Self::gateway_kv(&connect);
        if store::kv_get(conn(r), &key).ok().flatten().as_deref() == Some(named) {
            return false;
        }
        store::kv_set(conn(r), &key, Some(named)).is_ok()
    }

    fn bridge_result(
        &self,
        r: &Replica<SqliteStore>,
        connect: &str,
        it: &QueueItem,
        not_before: Option<u64>,
    ) -> Result<TransferRequest, MobileError> {
        let mailbox = bridge_mailbox(&self.reply()?.public());
        Ok(TransferRequest {
            transfer_id: Self::transfer_id(r, "bres", it.id),
            purpose: TransferPurpose::BridgeResult,
            item_id: Some(it.id),
            method: "GET".into(),
            url: format!(
                "{}{}?wait={MAX_WAIT_SECS}",
                connect.trim_end_matches('/'),
                bridge_path(
                    &mailbox,
                    &bridge::object_name(&it.job, BridgeObjectKind::Result)
                )
            ),
            headers: self.owner_headers(r, connect),
            body_file: None,
            pinned_sha256: None,
            not_before_ms: not_before,
        })
    }

    /// The look at the waiting state of a cloud job (no long poll): asked
    /// when the result is not there, to learn that the node left the upload
    /// for a used-up day.
    fn bridge_wait(
        &self,
        r: &Replica<SqliteStore>,
        connect: &str,
        it: &QueueItem,
    ) -> Result<TransferRequest, MobileError> {
        let mailbox = bridge_mailbox(&self.reply()?.public());
        Ok(TransferRequest {
            transfer_id: Self::transfer_id(r, "bwait", it.id),
            purpose: TransferPurpose::BridgeResult,
            item_id: Some(it.id),
            method: "GET".into(),
            url: format!(
                "{}{}",
                connect.trim_end_matches('/'),
                bridge_path(&mailbox, &bridge::object_name(&it.job, BridgeObjectKind::Wait))
            ),
            headers: self.owner_headers(r, connect),
            body_file: None,
            pinned_sha256: None,
            not_before_ms: None,
        })
    }

    /// Where an item goes or went: its placed node, the cloud, or (an item
    /// from before placement) the active node.
    pub(crate) fn item_target(
        &self,
        r: &Replica<SqliteStore>,
        it: &QueueItem,
    ) -> Result<ItemTarget, MobileError> {
        Ok(match Self::item_node(r, it.id) {
            Some(n) if n == crate::place::CLOUD_NODE => ItemTarget::Cloud,
            Some(n) => self.ticket_for_in(r, &n)?.map_or(ItemTarget::None, ItemTarget::Node),
            None if needs_upload(it.stage) => ItemTarget::None,
            None => self.active_ticket_in(r)?.map_or(ItemTarget::None, ItemTarget::Node),
        })
    }

    /// The way an item's node is reached now, for the plan.
    fn route_of_node(&self, r: &Replica<SqliteStore>, device: &str) -> Option<RouteInfo> {
        if Self::stored_ticket_in(r).ok().flatten().is_some_and(|(t, _)| t.device.to_string() == device) {
            return self.route();
        }
        self.link_of_in(r, device).map(|l| l.info)
    }

    /// Where the result of a direct upload to `device` is asked for.
    fn result_base_of(&self, r: &Replica<SqliteStore>, device: &str) -> Option<(String, Option<String>)> {
        if Self::stored_ticket_in(r).ok().flatten().is_some_and(|(t, _)| t.device.to_string() == device) {
            return self.result_base();
        }
        self.link_of_in(r, device)
            .and_then(|l| l.info.base_url.map(|b| (b, l.info.pinned_sha256)))
    }

    /// The ticket (without token) of the node an item's job went to.
    fn node_ticket_of(
        r: &Replica<SqliteStore>,
        it: &QueueItem,
    ) -> Result<Option<PairingTicket>, MobileError> {
        let found = match Self::item_node(r, it.id) {
            Some(n) if n != crate::place::CLOUD_NODE => Self::stored_ticket_for(r, &n)?,
            Some(_) => None,
            None => Self::stored_ticket_in(r)?,
        };
        Ok(found.map(|(t, _)| t))
    }

    /// [`Self::may_compute`] as an error for the app.
    fn check_compute(r: &Replica<SqliteStore>, recording: &str, node: &str) -> Result<(), MobileError> {
        if Self::may_compute(r, recording, node) {
            return Ok(());
        }
        Err(MobileError::Unavailable { message: "no machine of the user's own can take this recording now".into() })
    }

    /// A way to the node an item was placed on, found now when needed; an
    /// item without a place gets one first.
    async fn link_for_item(&self, item: i64) -> Result<crate::net::Link, MobileError> {
        let kept = {
            let r = self.lock();
            let it = Self::item_in(&r, item)?;
            needs_upload(it.stage) && Self::is_kept(&r, &it.recording)
        };
        if kept {
            self.ask_no_external().await;
        }
        let node = {
            let r = self.lock();
            let mut it = Self::item_in(&r, item)?;
            if needs_upload(it.stage) {
                self.place_item(&r, &mut it);
                Self::save_item(&r, &it)?;
            }
            let node = Self::item_node(&r, item);
            if needs_upload(it.stage)
                && let Some(to) = node.clone().or_else(|| Self::active_device_in(&r))
            {
                Self::check_compute(&r, &it.recording, &to)?;
            }
            node
        };
        match node {
            Some(n) if n == crate::place::CLOUD_NODE => {
                Err(invalid("this job goes to the cloud, which takes it through the bridge"))
            }
            Some(n) => self.link_to(&n).await,
            None => self.current_link().await,
        }
    }

    /// Plans the background transfer for one item, or says why there is none.
    /// With a paired node (`ticket`) the item goes there, as ever; without
    /// one it goes to the cloud when `cloud` is there.
    fn plan_item(
        &self,
        r: &Replica<SqliteStore>,
        it: &mut QueueItem,
        ticket: Option<&PairingTicket>,
        cloud: Option<&crate::cloud::CloudRoute>,
    ) -> Result<Option<TransferRequest>, MobileError> {
        let route = match ticket {
            Some(t) => self.route_of_node(r, &t.device.to_string()),
            None => self.route(),
        };
        let cfg = self.config();
        let device = r.device().to_string();
        let is_cloud = Self::item_at_cloud(r, it);
        let f = Self::files_in(r, it.id)?;
        if awaiting_result(it.stage) {
            return Ok(match it.via {
                Some(Via::Bridge) => {
                    // a cloud job's result comes through the same mailbox
                    let url = match (&cfg.connect_url, ticket.and_then(|t| t.bridge_key)) {
                        (Some(u), _) if is_cloud => Some(u.clone()),
                        (Some(u), Some(_)) if cfg.bridge_enabled => Some(u.clone()),
                        _ => None,
                    };
                    url.map(|u| self.bridge_result(r, &u, it, None))
                        .transpose()?
                }
                _ => match ticket {
                    Some(t) => self
                        .result_base_of(r, &t.device.to_string())
                        .and_then(|(b, pin)| self.result_poll(r, &b, pin, &t.token, it, None)),
                    None => None,
                },
            });
        }
        let Some(audio) = Self::audio_file_in(r, &f.hash) else {
            it.stage = QueueStage::Failed;
            it.detail = Some("the audio is no longer on this device".into());
            return Ok(None);
        };
        let Some(ticket) = ticket else {
            return match cloud {
                Some(c) => self.plan_cloud_upload(r, it, &f, &audio, &device, c).map(Some),
                None => Ok(None),
            };
        };
        let token = ticket.token.as_str();
        let direct = route
            .as_ref()
            .and_then(|i| i.base_url.clone().map(|b| (b, i.pinned_sha256.clone())));
        let bridge = match (&cfg.connect_url, ticket.bridge_key) {
            (Some(u), Some(k)) if cfg.bridge_enabled => Some((u.clone(), k)),
            _ => None,
        };
        if let Some((base, pin)) = direct {
            let name = format!("{}.multipart", it.job);
            let req = self.transcription_request(r, it, &f);
            let file_name = audio
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "audio".into());
            let mp =
                upload::write_multipart(&req, &audio, &file_name, &f.mime, &self.staging(&name))
                    .map_err(storage)?;
            let mut headers = Self::auth_headers(token, &device);
            headers.push(header("Content-Type", mp.content_type));
            headers.push(header(IDEMPOTENCY_KEY, it.job.clone()));
            if let Some(w) = wants(&req) {
                headers.push(header(WANTS_HEADER, w));
            }
            it.stage = QueueStage::Uploading;
            it.via = Some(Via::Direct);
            it.origin = Some(ticket.name.clone());
            it.blocked = None;
            return Ok(Some(TransferRequest {
                transfer_id: Self::transfer_id(r, "up", it.id),
                purpose: TransferPurpose::Transcription,
                item_id: Some(it.id),
                method: "POST".into(),
                url: format!("{base}{TRANSCRIPTIONS}"),
                headers,
                body_file: Some(self.staging(&name).to_string_lossy().into_owned()),
                pinned_sha256: pin,
                not_before_ms: None,
            }));
        }
        if let Some((connect, key)) = bridge {
            let name = format!("{}.nvb", it.job);
            let mut req = self.transcription_request(r, it, &f);
            // the node answers into the app's mailbox, not over HTTP
            req.r#async = true;
            // the node runs it as this paired client: device id plus a
            // proof of the token, inside the sealed header
            let head = UploadHeader {
                version: bridge::UPLOAD_VERSION,
                client: bridge::ClientProof {
                    device: device.to_string(),
                    proof: String::new(),
                },
                cloud: None,
                request: req,
                mime: f.mime.clone(),
                file_name: audio.file_name().map(|n| n.to_string_lossy().into_owned()),
                reply_key: fingerprint_hex(&self.reply()?.public()),
                reply_mailbox: bridge_mailbox(&self.reply()?.public()),
            };
            bridge::seal_upload_file(&key, &head, token, &audio, &self.staging(&name)).map_err(
                |e| MobileError::Crypto {
                    message: e.to_string(),
                },
            )?;
            it.stage = QueueStage::Uploading;
            it.via = Some(Via::Bridge);
            it.origin = Some(ticket.name.clone());
            it.blocked = None;
            return Ok(Some(TransferRequest {
                transfer_id: Self::transfer_id(r, "bup", it.id),
                purpose: TransferPurpose::BridgeUpload,
                item_id: Some(it.id),
                method: "PUT".into(),
                url: format!(
                    "{}{}",
                    connect.trim_end_matches('/'),
                    bridge_path(
                        &bridge_mailbox(&key),
                        &bridge::object_name(&it.job, BridgeObjectKind::Upload)
                    )
                ),
                headers: vec![header("Content-Type", "application/octet-stream")],
                body_file: Some(self.staging(&name).to_string_lossy().into_owned()),
                pinned_sha256: None,
                not_before_ms: None,
            }));
        }
        let active = self.is_active_in(r, ticket.device);
        let known = active
            .then(|| *self.last_block.lock().unwrap_or_else(|e| e.into_inner()))
            .flatten();
        it.blocked = Some(known.unwrap_or(match route {
            Some(_) => BlockReason::ForegroundOnly,
            None => BlockReason::NodeOffline,
        }));
        Ok(None)
    }

    /// The sealed upload of a job to the cloud: version 3 header (the
    /// device key signs it with the grant) into the gated cloud mailbox,
    /// whose put is signed again for Connect.
    fn plan_cloud_upload(
        &self,
        r: &Replica<SqliteStore>,
        it: &mut QueueItem,
        f: &ItemFiles,
        audio: &Path,
        device: &str,
        c: &crate::cloud::CloudRoute,
    ) -> Result<TransferRequest, MobileError> {
        use nurvoice_proto::grant;
        let name = format!("{}.nvb", it.job);
        let mut req = self.transcription_request(r, it, f);
        req.r#async = true;
        let reply = self.reply()?;
        let head = UploadHeader {
            version: bridge::UPLOAD_VERSION_CLOUD,
            client: bridge::ClientProof {
                device: device.to_string(),
                proof: String::new(),
            },
            cloud: None,
            request: req,
            mime: f.mime.clone(),
            file_name: audio.file_name().map(|n| n.to_string_lossy().into_owned()),
            reply_key: fingerprint_hex(&reply.public()),
            reply_mailbox: bridge_mailbox(&reply.public()),
        };
        let time = (now_ms() / 1000) as i64;
        bridge::seal_upload_cloud_file(
            &c.bridge_key,
            &head,
            &c.token,
            &c.device,
            time,
            audio,
            &self.staging(&name),
        )
        .map_err(|e| MobileError::Crypto {
            message: e.to_string(),
        })?;
        let mailbox = Self::cloud_mailbox(c);
        let object = bridge::object_name(&it.job, BridgeObjectKind::Upload);
        let sig = grant::sign_message(
            &c.device,
            &grant::put_message(&mailbox, &object, time, &c.token),
        );
        it.stage = QueueStage::Uploading;
        it.via = Some(Via::Bridge);
        it.origin = Some(crate::cloud::CLOUD_ORIGIN.into());
        it.blocked = None;
        Ok(TransferRequest {
            transfer_id: Self::transfer_id(r, "bup", it.id),
            purpose: TransferPurpose::BridgeUpload,
            item_id: Some(it.id),
            method: "PUT".into(),
            url: format!("{}{}", c.connect, bridge_path(&mailbox, &object)),
            headers: vec![
                header("Content-Type", "application/octet-stream"),
                header(AUTHORIZATION, format!("{} {}", grant::AUTH_SCHEME, c.token)),
                header(grant::HEADER_DEVICE_TIME, time.to_string()),
                header(grant::HEADER_DEVICE_SIG, grant::sig_hex(&sig)),
            ],
            body_file: Some(self.staging(&name).to_string_lossy().into_owned()),
            pinned_sha256: None,
            not_before_ms: None,
        })
    }

    /// Next piece of each blob the node asked for.
    fn plan_blobs(
        &self,
        r: &Replica<SqliteStore>,
        token: &str,
        device: &str,
        in_flight: &[String],
        cond: &NetworkConditions,
        rules: &UploadRules,
    ) -> Result<Vec<TransferRequest>, MobileError> {
        let Some(route) = self.route() else {
            return Ok(Vec::new());
        };
        let Some(base) = route.base_url.clone() else {
            return Ok(Vec::new());
        };
        if !rules.sync_audio || !route.roles.contains(&Role::Collection) {
            return Ok(Vec::new());
        }
        // not to a node the list marks removed, compute-only or without access
        if let Some((t, _)) = Self::stored_ticket_in(r)?
            && !crate::devices::may_give_to(r, t.device)
        {
            return Ok(Vec::new());
        }
        let want: Vec<BlobHash> = store::kv_get(conn(r), "want_blobs")
            .map_err(storage)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut out = Vec::new();
        for hash in want {
            let h = hash.to_string();
            if in_flight
                .iter()
                .any(|t| t.starts_with(&format!("blob:{h}:")))
            {
                continue;
            }
            let row: Option<(Option<String>, i64, i64)> = conn(r)
                .query_row(
                    "SELECT path, size, sent FROM m_audio WHERE hash = ?1",
                    [&h],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(storage)?;
            let Some((Some(path), size, sent)) = row else {
                continue;
            };
            // kept here since the node asked for it
            if !r.blob_shared(&hash).map_err(storage)? {
                continue;
            }
            let (size, sent) = (size as u64, sent as u64);
            let probe = QueueItem {
                sent,
                ..queue::blob_probe(size)
            };
            if queue::rule_block(&probe, rules, cond).is_some() {
                continue;
            }
            let Some(&(start, end)) = upload::chunks_from(sent, size).first() else {
                continue;
            };
            let name = format!("{h}.{start}");
            upload::write_chunk(
                &store::audio_path_from_db(Some(&self.dirs.root), &path),
                start,
                end,
                &self.staging(&name),
            )
            .map_err(storage)?;
            let mut headers = Self::auth_headers(token, device);
            headers.push(header(UPLOAD_OFFSET, start.to_string()));
            headers.push(header(UPLOAD_LENGTH, size.to_string()));
            headers.push(header("Content-Type", "application/octet-stream"));
            let not_before_ms = self
                .blob_retry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&h)
                .map(|&(_, at)| at)
                .filter(|at| *at > now_ms());
            out.push(TransferRequest {
                transfer_id: format!("blob:{h}:{start}"),
                purpose: TransferPurpose::BlobChunk,
                item_id: None,
                method: "PUT".into(),
                url: format!("{base}{}", blob_path(&hash)),
                headers,
                body_file: Some(self.staging(&name).to_string_lossy().into_owned()),
                pinned_sha256: route.pinned_sha256.clone(),
                not_before_ms,
            });
        }
        Ok(out)
    }

    /// A piece of a blob upload failed: the next one waits, longer each
    /// time, instead of going out again with the next pump at once.
    fn blob_failed(&self, hash: &str) {
        let mut m = self.blob_retry.lock().unwrap_or_else(|e| e.into_inner());
        let e = m.entry(hash.to_string()).or_insert((0, 0));
        e.0 += 1;
        e.1 = now_ms() + queue::backoff_ms(e.0);
    }

    /// Handles a job report (upload answer or poll answer).
    fn take_job(
        &self,
        r: &mut Replica<SqliteStore>,
        it: &mut QueueItem,
        job: Job,
        out: &mut TransferOutcome,
    ) -> Result<(), MobileError> {
        if job.id.to_string() != it.job {
            return Err(invalid("job report does not match the queue item"));
        }
        // the cloud node does not honour the grant: not a failed job. Only
        // the node's own refusal counts (its fixed `param`), not any 401/403
        // a job may end with.
        let is_cloud = Self::item_at_cloud(r, it);
        if is_cloud
            && job.state == nurvoice_proto::api::JobState::Failed
            && let Some(e) = &job.error
            && e.param.as_deref() == Some(nurvoice_proto::grant::PARAM_GRANT_REFUSED)
            && matches!(e.code.http_status(), 401 | 403)
        {
            self.remove_staging(&format!("{}.nvb", it.job));
            Self::cloud_job_refused(r, it, e.code.http_status(), e.message.clone())?;
            update(conn(r), &it.recording, |t| t.mark(Reason::Retry));
            return Ok(());
        }
        if is_cloud {
            Self::note_cloud_node_ok(r);
        }
        let mut timing = Timing::load(conn(r), it.id);
        update(conn(r), &it.recording, |t| timing.merge_job(t, &job, now_ms()));
        if job.state.is_final() {
            out.sync_suggested = timing.via_sync;
            timing.via_sync = false;
        }
        timing.save(conn(r), it.id);
        // Sync or another poll may already have filed the transcript. Only
        // the authenticated station report was still missing in that case.
        if matches!(it.stage, QueueStage::Transcribed | QueueStage::Summarized) {
            return Ok(());
        }
        if is_cloud && job.state == nurvoice_proto::api::JobState::Done {
            let started = Timing::load(conn(r), it.id).started_ms();
            Self::learn_cloud(r, &job, started, it.size);
        }
        // behind a router (or another PC the node placed the job on) the job
        // names the node that ran it
        if !is_cloud
            && let Some(name) = job.node.and_then(|n| self.device_name_of(r, n))
        {
            it.origin = Some(name);
        }
        let stage = apply_job(it, &job);
        it.retry_at_ms = None;
        it.wait_reason = None;
        match stage {
            QueueStage::Transcribed => {
                conn(r)
                    .execute(
                        "UPDATE m_queue SET result = ?2 WHERE id = ?1",
                        params![it.id, serde_json::to_string(&job).map_err(storage)?],
                    )
                    .map_err(storage)?;
                Self::save_item(r, it)?;
                update(conn(r), &it.recording, |t| timing.deliver(t, false));
                timing.save(conn(r), it.id);
                if Self::settle_results(r, &it.recording)? {
                    let title = r
                        .recording(uid(&it.recording)?)
                        .map_err(storage)?
                        .and_then(|s| s.title().map(str::to_string));
                    out.notice = Some(Notice {
                        kind: NoticeKind::TranscriptReady,
                        recording: it.recording.clone(),
                        title,
                    });
                    out.sync_suggested = true;
                }
            }
            QueueStage::Failed => {
                out.notice = Some(Notice {
                    kind: NoticeKind::JobFailed,
                    recording: it.recording.clone(),
                    title: None,
                });
            }
            _ => {
                let not_before = job
                    .retry_after_s
                    .filter(|s| *s > 0)
                    .map(|s| now_ms() + s as u64 * 1000);
                out.follow_up.extend(self.follow_poll(r, it, not_before)?);
            }
        }
        Ok(())
    }

    /// Opens a result from the app's bridge mailbox. It must be sealed by the
    /// paired node's bridge key, bound to this item's job and object name,
    /// carry that job, and arrive while the item still waits for it; a
    /// swapped, forged or replayed result is refused and changes nothing.
    fn open_bridge_result(
        &self,
        r: &Replica<SqliteStore>,
        it: &QueueItem,
        body: &[u8],
    ) -> Result<Job, MobileError> {
        self.open_bridge_job(r, it, body, BridgeObjectKind::Result)
    }

    /// [`Self::open_bridge_result`] for either object a node puts into the
    /// mailbox: the result, or the waiting state of a cloud job.
    fn open_bridge_job(
        &self,
        r: &Replica<SqliteStore>,
        it: &QueueItem,
        body: &[u8],
        kind: BridgeObjectKind,
    ) -> Result<Job, MobileError> {
        let crypto = |message: String| MobileError::Crypto { message };
        let settled = matches!(it.stage, QueueStage::Transcribed | QueueStage::Summarized)
            && Timing::load(conn(r), it.id).via_sync;
        if !awaiting_result(it.stage) && !settled {
            return Err(crypto(format!(
                "bridge result for job {} that is not waiting for one",
                it.job
            )));
        }
        let node_key = if Self::item_at_cloud(r, it) {
            Self::cloud_bridge_key_in(r)
                .ok_or_else(|| crypto("the cloud target is not set".into()))?
        } else {
            Self::node_ticket_of(r, it)?
                .and_then(|t| t.bridge_key)
                .ok_or_else(|| crypto("the paired node has no bridge key".into()))?
        };
        let plain = match kind {
            BridgeObjectKind::Wait => bridge::open_wait(self.reply()?, &node_key, &it.job, body),
            _ => bridge::open_result(self.reply()?, &node_key, &it.job, body),
        }
        .map_err(|e| crypto(e.to_string()))?;
        let job: Job = serde_json::from_slice(&plain)
            .map_err(|e| crypto(format!("result does not parse: {e}")))?;
        if job.id.to_string() != it.job {
            return Err(crypto(format!(
                "bridge result is for job {}, not {}",
                job.id, it.job
            )));
        }
        Ok(job)
    }

    /// Where the result of a direct upload is asked for: the current route
    /// when it has an address; with no route at all (the app was suspended,
    /// or a transfer failed) the direct way that worked last, since the job
    /// lives on that node. Over an iroh route there is none: the foreground
    /// asks through the core ([`NurVoiceCore::refresh_jobs`]).
    fn result_base(&self) -> Option<(String, Option<String>)> {
        match self.route() {
            Some(info) => info.base_url.map(|b| (b, info.pinned_sha256)),
            None => self
                .last_direct
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    fn follow_poll(
        &self,
        r: &Replica<SqliteStore>,
        it: &QueueItem,
        not_before: Option<u64>,
    ) -> Result<Option<TransferRequest>, MobileError> {
        Ok(match it.via {
            Some(Via::Bridge) => self
                .config()
                .connect_url
                .map(|u| self.bridge_result(r, &u, it, not_before))
                .transpose()?,
            _ => {
                let ItemTarget::Node(t) = self.item_target(r, it)? else {
                    return Ok(None);
                };
                let Some((base, pin)) = self.result_base_of(r, &t.device.to_string()) else {
                    return Ok(None);
                };
                self.result_poll(
                    r,
                    &base,
                    pin,
                    &t.token,
                    it,
                    not_before,
                )
            }
        })
    }

    /// A non-2xx answer to an upload or a poll.
    fn http_failure(
        it: &mut QueueItem,
        status: u16,
        body: &[u8],
        retry_after: Option<u64>,
        out: &mut TransferOutcome,
    ) {
        let message = api_message(body);
        it.detail = Some(message);
        match status {
            401 | 403 => {
                it.blocked = Some(BlockReason::TokenInvalid);
                out.notice = Some(Notice {
                    kind: NoticeKind::PairAgain,
                    recording: it.recording.clone(),
                    title: None,
                });
            }
            413 | 415 | 400 => {
                it.stage = QueueStage::Failed;
                it.failure_origin = Some(FailureOrigin::Transport);
                out.notice = Some(Notice {
                    kind: NoticeKind::JobFailed,
                    recording: it.recording.clone(),
                    title: None,
                });
            }
            429 | 503 => {
                it.blocked = Some(BlockReason::NodeBusy);
                it.retry_at_ms = Some(now_ms() + retry_after.unwrap_or(30) * 1000);
            }
            _ => {
                it.attempts += 1;
                it.retry_at_ms = Some(now_ms() + queue::backoff_ms(it.attempts));
            }
        }
    }
}

#[uniffi::export]
impl NurVoiceCore {
    /// Queues every track of a recording that has no job yet. `urgent`
    /// goes first here and asks the node for the urgent class.
    pub fn enqueue_transcription(
        &self,
        recording: String,
        urgent: bool,
        language: Option<String>,
    ) -> Result<Vec<QueueItem>, MobileError> {
        let rec = uid(&recording)?;
        let r = self.lock();
        let s = Self::writable(&r, rec)?;
        let db = conn(&r);
        let now = now_ms() as i64;
        let kind = s.created.as_ref().map(|c| crate::app::kind_str(c.kind));
        let mut ids = Vec::new();
        for (tid, t) in &s.tracks {
            let exists: i64 = db
                .query_row(
                    "SELECT count(*) FROM m_queue WHERE track = ?1
                     AND stage NOT IN ('failed', 'cancelled')",
                    [tid.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            if exists > 0 {
                continue;
            }
            db.execute(
                "INSERT INTO m_queue (job, recording, track, hash, mime, size, offset_ms, kind,
                    language, urgent, stage, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'recorded', ?11, ?11)",
                params![
                    JobId::new().to_string(),
                    recording,
                    tid.to_string(),
                    t.blob.hash.to_string(),
                    t.blob.mime,
                    t.blob.size as i64,
                    t.offset_ms,
                    kind,
                    language,
                    urgent,
                    now
                ],
            )
            .map_err(storage)?;
            ids.push(db.last_insert_rowid());
            update(db, &recording, |t| {
                if t.events().last().is_some_and(|s| matches!(s.reason, Reason::Failed | Reason::Cancelled)) { t.mark(Reason::Retry); }
                t.mark(Reason::Queued);
            });
        }
        ids.into_iter().map(|id| Self::item_in(&r, id)).collect()
    }

    /// The queue, open items first (urgent, then oldest), then the rest
    /// newest first.
    pub fn queue(&self, include_finished: bool) -> Result<Vec<QueueItem>, MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let mut st = db
            .prepare(&format!("{ITEM_SELECT} ORDER BY id"))
            .map_err(storage)?;
        let mut all: Vec<QueueItem> = st
            .query_map([], item_row)
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)?;
        let (mut open, mut done): (Vec<_>, Vec<_>) =
            all.drain(..).partition(|i| queue::is_open(i.stage));
        open.sort_by(queue::upload_order);
        done.sort_by_key(|i| std::cmp::Reverse(i.updated_ms));
        if include_finished {
            open.extend(done);
        }
        Ok(open)
    }

    pub fn set_urgent(&self, item: i64, urgent: bool) -> Result<QueueItem, MobileError> {
        let r = self.lock();
        let mut it = Self::item_in(&r, item)?;
        it.urgent = urgent;
        Self::save_item(&r, &it)?;
        Ok(it)
    }

    /// Tries a failed or waiting item again now.
    pub fn retry(&self, item: i64) -> Result<QueueItem, MobileError> {
        let r = self.lock();
        let mut it = Self::item_in(&r, item)?;
        if matches!(it.stage, QueueStage::Failed | QueueStage::Cancelled) {
            if it.via == Some(Via::Bridge) {
                // A job that went through the bridge keeps its result object
                // (`{job}.result`, written once) in the app's mailbox, and the
                // node would otherwise meet the same id again: a retry over
                // the bridge is a new job, so it runs and its result is
                // not the old failure.
                self.remove_staging(&format!("{}.nvb", it.job));
                it.job = JobId::new().to_string();
                conn(&r)
                    .execute(
                        "UPDATE m_queue SET job = ?2 WHERE id = ?1",
                        params![it.id, it.job],
                    )
                    .map_err(storage)?;
            }
            it.stage = QueueStage::Recorded;
            it.sent = 0;
            it.node_confirmed = false;
            it.failure_origin = None;
        }
        it.retry_at_ms = None;
        it.blocked = None;
        Self::save_item(&r, &it)?;
        update(conn(&r), &it.recording, |t| t.mark(Reason::Retry));
        self.planned.forget_item(item);
        Ok(it)
    }

    /// Stops an item on the phone. A job the node may hold already is
    /// cancelled there too when a route exists (without waiting for it;
    /// with no route the node finishes it, and its result is kept).
    pub fn cancel(&self, item: i64) -> Result<QueueItem, MobileError> {
        let r = self.lock();
        let mut it = Self::item_in(&r, item)?;
        let on_node = matches!(
            it.stage,
            QueueStage::Uploading | QueueStage::Waiting | QueueStage::Transcribing
        ) && it.via != Some(Via::Bridge);
        update(conn(&r), &it.recording, |t| t.mark(Reason::Cancelled));
        it.stage = QueueStage::Cancelled;
        it.failure_origin = None;
        it.blocked = None;
        Self::save_item(&r, &it)?;
        let device = r.device();
        let link = self.link_of_item(&r, item);
        drop(r);
        if let (true, Some(link), Ok(job)) = (on_node, link, JobId::parse(&it.job)) {
            Self::cancel_on(link, job, device);
        }
        self.planned.forget_item(item);
        self.remove_staging(&format!("{}.multipart", it.job));
        self.remove_staging(&format!("{}.nvb", it.job));
        Ok(it)
    }

    /// Asks the node how each item it holds stands (no waiting), over the
    /// current way, iroh included, and takes the answers in: finished
    /// results land in the archive, a job the node forgot goes back to be
    /// sent again. For the foreground, where the background session cannot
    /// poll (an iroh route), and after the app was suspended. Items the
    /// archive already has the result of are closed first.
    pub async fn refresh_jobs(self: Arc<Self>) -> Result<Vec<TransferOutcome>, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move { this.refresh_jobs_inner().await })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    /// Applies the upload rules and the route's state to the open items, so
    /// the list shows why each one waits.
    pub fn evaluate_queue(
        &self,
        conditions: NetworkConditions,
    ) -> Result<Vec<QueueItem>, MobileError> {
        *self.conditions.lock().unwrap_or_else(|e| e.into_inner()) = Some(conditions.clone());
        let route_block = *self.last_block.lock().unwrap_or_else(|e| e.into_inner());
        let r = self.lock();
        // a place of the user's: an own PC, or a foreign machine switched on.
        // A node not answered for yet is none; the cloud reasons apply.
        let paired = Self::has_own_place(&r);
        Self::settle_from_archive(&r)?;
        let rules = Self::rules_in(&r);
        let items: Vec<QueueItem> = {
            let db = conn(&r);
            let mut st = db
                .prepare(&format!(
                    "{ITEM_SELECT} WHERE stage IN ('recorded', 'uploading', 'waiting', 'transcribing')"
                ))
                .map_err(storage)?;
            st.query_map([], item_row)
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        // with no node, or for a job placed at the cloud, the cloud's state
        // decides what the job that still has to travel waits for
        let cloud = self.cloud_status(&r, (now_ms() / 1000) as i64)?.0;
        let now = now_ms();
        let mut out = Vec::new();
        for mut it in items {
            let at_cloud = Self::item_at_cloud(&r, &it);
            it.blocked = if Self::is_kept(&r, &it.recording) && needs_upload(it.stage) {
                // only an own machine takes it, whatever else is switched on
                if !Self::compute_nodes_in(&r).iter().any(|n| n.own) {
                    Some(BlockReason::NotPaired)
                } else {
                    queue::rule_block(&it, &rules, &conditions).or(route_block)
                }
            } else if at_cloud || !paired {
                if needs_upload(it.stage) {
                    match Self::cloud_block(&cloud) {
                        None => queue::rule_block(&it, &rules, &conditions).or(
                            // told to wait: stays so until its time
                            (it.blocked == Some(BlockReason::CloudWaiting)
                                && it.retry_at_ms.is_some_and(|t| t > now))
                            .then_some(BlockReason::CloudWaiting),
                        ),
                        some => some,
                    }
                } else if at_cloud {
                    // already at the cloud: only its result is awaited, or
                    // its node said it waits for a new day
                    if conditions.network == NetworkKind::None {
                        Some(BlockReason::NoNetwork)
                    } else {
                        (it.blocked == Some(BlockReason::CloudWaiting)
                            && it.retry_at_ms.is_some_and(|t| t > now))
                        .then_some(BlockReason::CloudWaiting)
                    }
                } else {
                    Some(BlockReason::NotPaired)
                }
            } else if needs_upload(it.stage) {
                queue::rule_block(&it, &rules, &conditions).or(route_block)
            } else if conditions.network == NetworkKind::None {
                Some(BlockReason::NoNetwork)
            } else {
                route_block.filter(|b| *b != BlockReason::NodeBusy)
            };
            if it.blocked != Some(BlockReason::CloudWaiting) {
                it.wait_reason = None;
            }
            Self::save_item(&r, &it)?;
            out.push(it);
        }
        out.sort_by(queue::upload_order);
        Ok(out)
    }

    /// URLSession observed the first bytes of this attempt, possibly after
    /// a delayed retry or after the process was relaunched.
    pub fn upload_started(&self, item: i64, conditions: NetworkConditions) {
        let r = self.lock();
        let Ok(it) = Self::item_in(&r, item) else { return };
        if !needs_upload(it.stage) { return; }
        let mut timing = Timing::load(conn(&r), item);
        let station = self.upload_station(it.via, Some(&conditions));
        update(conn(&r), &it.recording, |t| timing.start(t, station));
        timing.save(conn(&r), item);
    }

    /// What the app should start on its background session now. Pass the
    /// `taskDescription`s of the tasks still running so nothing starts
    /// twice (they survive an app relaunch). Transfers this core planned a
    /// moment ago count as running too, so two pumps at once (each listing
    /// the session's tasks before the other started its own) neither plan
    /// the same upload twice nor use up `limit` with duplicates. Call it
    /// again whenever a transfer ends: `limit` caps each call, and the
    /// items left over wait for the next one.
    pub fn next_transfers(
        &self,
        conditions: NetworkConditions,
        in_flight: Vec<String>,
        limit: u32,
    ) -> Result<Vec<TransferRequest>, MobileError> {
        let ticket = match self.active_ticket() {
            Ok(t) => Some(t),
            Err(MobileError::NotPaired) => None,
            Err(e) => return Err(e),
        };
        let items = self.evaluate_queue(conditions.clone())?;
        let r = self.lock();
        // the cloud takes jobs when the switch is on and a grant is there
        let cloud = self.cloud_status(&r, (now_ms() / 1000) as i64)?.1;
        let rules = Self::rules_in(&r);
        let now = now_ms();
        let in_flight = self.planned.busy(&in_flight, now);
        let mut out = Vec::new();
        for mut it in items {
            if out.len() >= limit.max(1) as usize {
                break;
            }
            let busy = in_flight.iter().any(|t| {
                t.split(':').nth(1).and_then(|n| n.parse::<i64>().ok()) == Some(it.id)
                    && !t.starts_with("blob:")
                    && !t.starts_with("dl:")
            });
            if busy {
                continue;
            }
            // pair again, or a certificate that changed: no try helps
            if it.blocked.is_some_and(queue::needs_user) {
                continue;
            }
            let before = it.clone();
            // the fastest place that is there now: an own node or the cloud
            if needs_upload(it.stage) && !self.place_item(&r, &mut it) {
                if it != before {
                    Self::save_item(&r, &it)?;
                }
                continue;
            }
            let target = self.item_target(&r, &it)?;
            // a try that has to wait goes to the session with its start
            // time, so it runs then even when nothing else wakes the app
            let later = it.retry_at_ms.filter(|t| *t > now);
            // A cloud put is signed for five minutes: one that has to wait
            // is planned by the next pump after its time, not handed to the
            // session now.
            if later.is_some() && matches!(target, ItemTarget::Cloud) && needs_upload(it.stage) {
                continue;
            }
            if needs_upload(it.stage) && queue::rule_block(&it, &rules, &conditions).is_some() {
                continue;
            }
            if conditions.network == NetworkKind::None {
                continue;
            }
            let (node, to_cloud) = match &target {
                ItemTarget::Node(t) => (Some(t), None),
                ItemTarget::Cloud => (None, cloud.as_ref()),
                ItemTarget::None => (None, None),
            };
            let mut planned = self.plan_item(&r, &mut it, node, to_cloud)?;
            if let Some(at) = later {
                if let Some(p) = planned.as_mut() {
                    p.not_before_ms = Some(at);
                }
                // not being sent before its time: the item still waits
                if needs_upload(before.stage) && planned.is_some() {
                    it.stage = before.stage;
                }
            }
            if it != before {
                Self::save_item(&r, &it)?;
            }
            if planned.is_some() && needs_upload(before.stage) {
                // An earliestBeginDate is not evidence that any bytes moved.
                Timing::planned(self.upload_station(it.via, Some(&conditions))).save(conn(&r), it.id);
            }
            out.extend(planned);
        }
        if let Some(t) = &ticket {
            let device = r.device().to_string();
            out.extend(self.plan_blobs(&r, &t.token, &device, &in_flight, &conditions, &rules)?);
        }
        self.planned.add(&out, now);
        Ok(out)
    }

    /// The transfers among `in_flight` (the session's `taskDescription`s) the
    /// app has to cancel now: those of a recording that is kept on this
    /// phone since they were planned, or whose machine was removed, unpaired
    /// or is not the user's any more, also by an earlier run of the app. Ask
    /// after every [`Self::set_recording_share`], [`Self::remove_device`],
    /// [`Self::unpair`], [`Self::set_node_own`], [`Self::sync_devices`] and
    /// [`Self::refresh_swarm_devices`] (a removal made elsewhere) and before every
    /// [`Self::next_transfers`], which plans their jobs anew once the tasks
    /// are gone.
    pub fn revoked_transfers(&self, in_flight: Vec<String>) -> Result<Vec<String>, MobileError> {
        let r = self.lock();
        let mut out = Vec::new();
        for id in in_flight {
            let audio = id.strip_prefix("blob:").and_then(|rest| rest.split(':').next()).and_then(|h| BlobHash::parse(h).ok());
            let kept = match audio {
                Some(hash) => !r.blob_shared(&hash).map_err(storage)?,
                None => Self::is_revoked(&r, &id),
            };
            if kept {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// Takes the answer of a finished background transfer.
    pub fn transfer_finished(
        &self,
        transfer_id: String,
        response: TransferResponse,
    ) -> Result<TransferOutcome, MobileError> {
        self.planned.done(&transfer_id);
        if Self::is_revoked(&self.lock(), &transfer_id) {
            return Ok(TransferOutcome { item: None, follow_up: Vec::new(), notice: None, sync_suggested: false });
        }
        let out = self.take_answer(transfer_id, response)?;
        self.planned.add(&out.follow_up, now_ms());
        Ok(out)
    }

    /// A transfer ended without an HTTP answer (no network, timeout, TLS
    /// pin mismatch). `pin_mismatch` marks the node as untrusted.
    pub fn transfer_failed(
        &self,
        transfer_id: String,
        error: String,
        pin_mismatch: bool,
    ) -> Result<Option<QueueItem>, MobileError> {
        self.planned.done(&transfer_id);
        if Self::is_revoked(&self.lock(), &transfer_id) {
            return Ok(None);
        }
        self.take_failure(transfer_id, error, pin_mismatch)
    }

    /// A download of a recording's audio (a PC recording heard on the go,
    /// or audio freed from the phone). `None` without a direct route; then
    /// [`Self::fetch_audio`] brings it over iroh.
    pub fn audio_download(&self, hash: String) -> Result<Option<TransferRequest>, MobileError> {
        let h = BlobHash::parse(&hash).map_err(invalid)?;
        let Some(route) = self.route() else {
            return Ok(None);
        };
        let Some(base) = route.base_url else {
            return Ok(None);
        };
        let t = self.active_ticket()?;
        Ok(Some(TransferRequest {
            transfer_id: format!("dl:{h}"),
            purpose: TransferPurpose::BlobDownload,
            item_id: None,
            method: "GET".into(),
            url: format!("{base}{BLOBS_PREFIX}{h}"),
            headers: Self::auth_headers(&t.token, &self.device_id()),
            body_file: None,
            pinned_sha256: route.pinned_sha256,
            not_before_ms: None,
        }))
    }

    /// Fetches a recording's audio over the current route, iroh included,
    /// into `dir` (the app's cache) and answers the local file to play.
    /// For when [`Self::audio_download`] has no direct route to stream
    /// from. Audio already in the archive answers its archive file; a file
    /// fetched earlier into `dir` is used again. The download must match
    /// the track's size and hash; a partial or wrong file is removed.
    pub async fn fetch_audio(
        self: Arc<Self>,
        hash: String,
        dir: String,
        progress: Option<Arc<dyn FetchProgress>>,
    ) -> Result<String, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move {
                this.fetch_audio_inner(&hash, Path::new(&dir), progress)
                    .await
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    /// A live dictation for the active node: the phone as a radio
    /// microphone. The app streams the multipart body itself (chunked)
    /// to `/v1/audio/transcriptions` and reads the answer; nothing is
    /// queued or archived here. `None` without a direct route (the
    /// background session and the stream cannot use iroh).
    pub fn live_dictation(&self) -> Result<Option<TransferRequest>, MobileError> {
        let Some(route) = self.route() else {
            return Ok(None);
        };
        let Some(base) = route.base_url else {
            return Ok(None);
        };
        let t = self.active_ticket()?;
        Ok(Some(TransferRequest {
            transfer_id: format!("live:{}", now_ms()),
            purpose: TransferPurpose::Live,
            item_id: None,
            method: "POST".into(),
            url: format!("{base}{TRANSCRIPTIONS}"),
            headers: Self::auth_headers(&t.token, &self.device_id()),
            body_file: None,
            pinned_sha256: route.pinned_sha256,
            not_before_ms: None,
        }))
    }

    /// Uploads one item now over the current route (any way, iroh
    /// included) and returns it with the node's job state.
    pub async fn upload_now(self: Arc<Self>, item: i64) -> Result<QueueItem, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move { this.upload_now_inner(item).await })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    /// Asks the node for an item's result, waiting up to `wait_s` seconds.
    pub async fn poll_result(
        self: Arc<Self>,
        item: i64,
        wait_s: u32,
    ) -> Result<TransferOutcome, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move { this.poll_inner(item, wait_s).await })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }
}

impl NurVoiceCore {
    /// Closes open items whose job the archive already holds the result of:
    /// the node files a job's transcript under an id made from the job id
    /// (`job_uid`), and sync brings it here, also when the result long
    /// poll never came back (app suspended, iroh only). Returns how many
    /// items it closed.
    pub(crate) fn settle_from_archive(r: &Replica<SqliteStore>) -> Result<usize, MobileError> {
        let open: Vec<(i64, String, String)> = {
            let db = conn(r);
            let mut st = db
                .prepare(
                    "SELECT id, job, recording FROM m_queue
                     WHERE stage IN ('recorded', 'uploading', 'waiting', 'transcribing')",
                )
                .map_err(storage)?;
            st.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        let mut closed = 0;
        for (id, job, recording) in open {
            let (Ok(job), Ok(rec)) = (JobId::parse(&job), Uid::parse(&recording)) else {
                continue;
            };
            let Some(state) = r.recording(rec).map_err(storage)? else {
                continue;
            };
            let job = Uid::from_bytes(*job.as_bytes());
            let done = ["transcript", "transcript of tracks"].iter().any(|label| {
                state
                    .transcripts
                    .contains_key(&nurvoice_sync::job_uid(job, label))
            });
            if done {
                conn(r)
                    .execute(
                        "UPDATE m_queue SET stage = 'transcribed', blocked = NULL,
                             position = NULL, progress = NULL, retry_at_ms = NULL,
                             detail = NULL, sent = size, updated_ms = ?2
                         WHERE id = ?1",
                        params![id, now_ms() as i64],
                    )
                    .map_err(storage)?;
                let mut timing = Timing::load(conn(r), id);
                update(conn(r), &recording, |t| timing.deliver(t, true));
                timing.save(conn(r), id);
                closed += 1;
            }
        }
        Ok(closed)
    }

    /// The node holds `sent` bytes of the blob. Not noted for audio that is
    /// kept here since: a copy there goes, so this one is the only one.
    pub(crate) fn note_blob_sent(r: &Replica<SqliteStore>, hash: &BlobHash, sent: u64) -> Result<(), MobileError> {
        if !r.blob_shared(hash).map_err(storage)? {
            return Ok(());
        }
        conn(r)
            .execute(
                "UPDATE m_audio SET sent = ?2, on_node = (?2 >= size) WHERE hash = ?1",
                params![hash.to_string(), sent as i64],
            )
            .map_err(storage)?;
        Ok(())
    }

    async fn refresh_jobs_inner(&self) -> Result<Vec<TransferOutcome>, MobileError> {
        let ids: Vec<i64> = {
            let r = self.lock();
            Self::settle_from_archive(&r)?;
            let db = conn(&r);
            let mut st = db
                .prepare(
                    "SELECT id FROM m_queue WHERE stage IN ('waiting', 'transcribing')
                     AND (via IS NULL OR via = 'direct') ORDER BY id",
                )
                .map_err(storage)?;
            st.query_map([], |row| row.get(0))
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        let mut out = Vec::new();
        for id in ids {
            match self.poll_inner(id, 0).await {
                Ok(o) => out.push(o),
                // no way to the node: the others would fail the same way
                Err(e @ (MobileError::Network { .. } | MobileError::Unreachable { .. })) => {
                    if out.is_empty() {
                        return Err(e);
                    }
                    break;
                }
                Err(e) => log::debug!("queue item {id}: {e}"),
            }
        }
        Ok(out)
    }

    /// Ends when `transfer`, an upload of `item`, was taken back
    /// ([`Self::recall`]).
    async fn recalled(&self, item: i64, transfer: &str) {
        let runs = || {
            let r = self.lock();
            Self::item_in(&r, item).is_ok() && !Self::is_revoked(&r, transfer)
        };
        let mut changes = self.recalls.subscribe();
        while runs() {
            if changes.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// The transfers of a recording that is kept on this phone from now on
    /// end: they were meant for any place and did not carry the mark.
    pub(crate) fn recall(&self, r: &Replica<SqliteStore>, recording: &str) -> Result<(), MobileError> {
        let ids: Vec<i64> = {
            let mut st = conn(r).prepare("SELECT id FROM m_queue WHERE recording = ?1").map_err(storage)?;
            st.query_map([recording], |row| row.get(0)).map_err(storage)?.collect::<Result<_, _>>().map_err(storage)?
        };
        for id in ids {
            self.recall_item(r, id, false)?;
        }
        self.recalls.send_modify(|n| *n += 1);
        Ok(())
    }

    /// `node` is about to be no machine of the user's any more: the uploads
    /// and jobs there of recordings kept on this phone are taken back. The
    /// background session would send them even days later.
    pub(crate) fn recall_from(&self, r: &Replica<SqliteStore>, node: &str) -> Result<(), MobileError> {
        let mut items: Vec<(i64, String)> = {
            let mut st = conn(r)
                .prepare("SELECT id, recording FROM m_queue WHERE node = ?1 AND via IS NOT NULL")
                .map_err(storage)?;
            st.query_map([node], |row| Ok((row.get(0)?, row.get(1)?))).map_err(storage)?.collect::<Result<_, _>>().map_err(storage)?
        };
        items.retain(|(_, recording)| Self::is_kept(r, recording));
        for (id, _) in &items {
            conn(r).execute("UPDATE m_queue SET revoked = revoked + 1 WHERE id = ?1", [id]).map_err(storage)?;
            self.recall_item(r, *id, true)?;
        }
        if !items.is_empty() {
            self.recalls.send_modify(|n| *n += 1);
        }
        Ok(())
    }

    /// Takes the transfers of one item back. It can have an upload at any
    /// stage, because its result may come another way first. A job goes back
    /// to be placed again unless it is done or [stays](Self::job_stays) where
    /// it is, which it cannot when its place is `gone`; under a new id, so
    /// that nothing of the old one is taken for its result.
    fn recall_item(&self, r: &Replica<SqliteStore>, id: i64, gone: bool) -> Result<(), MobileError> {
        let mut it = Self::item_in(r, id)?;
        let again = queue::is_open(it.stage) && (gone || !(awaiting_result(it.stage) && Self::job_stays(r, &it)));
        let body = format!("{}.multipart", it.job);
        // the body goes with the answer: while it is there, a node may be
        // getting a job whose result nobody waits for any more
        let unanswered = !awaiting_result(it.stage) && self.staging(&body).exists();
        let (placed, job) = (Self::item_node(r, id), JobId::parse(&it.job).ok());
        let mut cancel: Vec<(String, JobId)> = Vec::new();
        // a retry given to the session with a start time may be under way
        // while the item still says recorded. A job sent through the
        // bridge is cancelled too: the node turns it down when it comes.
        if it.via.is_some()
            && (again || unanswered)
            && let (Some(node), Some(job)) = (placed.clone().or_else(|| Self::active_device_in(r)), job)
        {
            cancel.push((node, job));
        }
        let paired = Self::paired_devices(r);
        crate::place::with_stats(r, |s| {
            // and where it was sent before, without an answer
            for (node, st) in &mut s.nodes {
                st.unanswered.retain(|(item, sent)| {
                    let here = placed.as_ref() == Some(node) && job == Some(*sent);
                    let at = (node.clone(), *sent);
                    if *item == id && !here && !cancel.contains(&at) {
                        cancel.push(at);
                    }
                    *item != id
                });
            }
            cancel.retain(|(node, _)| paired.contains(node));
            // a node may be off just now, so it is noted for the next contact
            for (node, job) in &cancel {
                s.nodes.entry(node.clone()).or_default().recalled.push(*job);
            }
        });
        for (node, job) in cancel {
            if let Some(link) = self.link_of_in(r, &node) {
                Self::cancel_on(link, job, r.device());
            }
        }
        self.remove_staging(&body);
        self.remove_staging(&format!("{}.nvb", it.job));
        self.planned.forget_item(id);
        if !again {
            return Ok(());
        }
        Self::set_item_node(r, id, None);
        it.job = JobId::new().to_string();
        conn(r)
            .execute("UPDATE m_queue SET job = ?2 WHERE id = ?1", params![id, it.job])
            .map_err(storage)?;
        it.stage = QueueStage::Recorded;
        (it.sent, it.via, it.origin, it.retry_at_ms, it.blocked) = (0, None, None, None, None);
        (it.position, it.progress, it.wait_reason) = (None, None, None);
        it.node_confirmed = false;
        Self::save_item(r, &it)
    }

    /// Whether a job whose audio has arrived may end where it is although its
    /// recording is kept here now. At one of the user's own machines that
    /// keeps audio inside, yes; a router may still hand it to any other,
    /// except what came through the bridge, which it runs itself. The cloud
    /// has the audio already, taking the job back would change nothing.
    fn job_stays(r: &Replica<SqliteStore>, it: &QueueItem) -> bool {
        let Some(node) = Self::item_node(r, it.id).or_else(|| Self::active_device_in(r)) else {
            return false;
        };
        let handed_on = || {
            let nodes = Self::compute_nodes_in(r);
            it.via != Some(Via::Bridge)
                && nodes.iter().any(|n| n.device == node && n.roles.contains(nurvoice_proto::api::Roles::ROUTER))
        };
        node == crate::place::CLOUD_NODE || (Self::may_compute(r, &it.recording, &node) && !handed_on())
    }

    /// The kept way to the node that has, or is getting, an item's job.
    fn link_of_item(&self, r: &Replica<SqliteStore>, item: i64) -> Option<crate::net::Link> {
        match Self::item_node(r, item) {
            Some(n) if n == crate::place::CLOUD_NODE => None,
            Some(n) => self.link_of_in(r, &n),
            None => self.link.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }

    /// Cancels a job a node may hold, without waiting for it.
    fn cancel_on(link: crate::net::Link, job: JobId, device: nurvoice_proto::sync::DeviceId) {
        let path = nurvoice_proto::endpoints::job_path(&job);
        runtime().spawn(async move {
            match link.json(Method::DELETE, &path, device, None).await {
                Ok(a) if a.status.is_success() || a.status == 404 => {}
                Ok(a) => log::info!("cancel of job {job} on the node: {}", a.status),
                Err(e) => log::info!("cancel of job {job} on the node: {e}"),
            }
        });
    }

    /// Cancels the jobs taken back from the node of `link`, which has just
    /// answered. What it does not answer for stays noted.
    pub(crate) async fn cancel_recalled(&self, link: &crate::net::Link) {
        let node = link.target.device.to_string();
        let (jobs, me) = {
            let r = self.lock();
            let jobs = crate::place::stats_in(&r).nodes.remove(&node).map_or_else(Vec::new, |s| s.recalled);
            (jobs, r.device())
        };
        let cancel = async {
            for job in jobs {
                let a = link.json(Method::DELETE, &nurvoice_proto::endpoints::job_path(&job), me, None).await?;
                // 404: it does not have the job and turns down an upload of it
                // that is still arriving
                if a.status.is_server_error() || a.status == 401 {
                    return Err(a.error());
                }
                crate::place::with_stats(&self.lock(), |s| {
                    if let Some(st) = s.nodes.get_mut(&node) {
                        st.recalled.retain(|j| *j != job);
                    }
                });
            }
            Ok::<_, MobileError>(())
        };
        match tokio::time::timeout(CANCEL_TIMEOUT, cancel).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::info!("cancelling at {node}: {e}; again at the next contact"),
            Err(_) => log::info!("cancelling at {node}: no answer; again at the next contact"),
        }
    }

    /// The id of a transfer of `item` planned now.
    fn transfer_id(r: &Replica<SqliteStore>, kind: &str, item: i64) -> String {
        match Self::times_kept(r, item) {
            0 => format!("{kind}:{item}"),
            n => format!("{kind}:{item}:{n}"),
        }
    }

    /// How often the recording of an item was kept on this phone afterwards.
    fn times_kept(r: &Replica<SqliteStore>, item: i64) -> i64 {
        conn(r)
            .query_row("SELECT revoked FROM m_queue WHERE id = ?1", [item], |row| row.get(0))
            .optional()
            .unwrap_or_else(|e| {
                log::warn!("queue item {item}: {e}");
                None
            })
            .unwrap_or(0)
    }

    /// Whether `transfer` is from before its recording was kept here: it has
    /// to end, and its answer means nothing.
    fn is_revoked(r: &Replica<SqliteStore>, transfer: &str) -> bool {
        parts_of(transfer).is_some_and(|(item, kept)| kept < Self::times_kept(r, item))
    }

    async fn upload_now_inner(&self, item: i64) -> Result<QueueItem, MobileError> {
        let link = self.link_for_item(item).await?;
        // The body is written without the database locked. What it says has
        // to be true when it is sent: checked again right before.
        let (it, req, mp, name, transfer) = loop {
            let (it, req, f, audio) = {
                let r = self.lock();
                let it = Self::item_in(&r, item)?;
                let f = Self::files_in(&r, item)?;
                let audio = Self::audio_file_in(&r, &f.hash).ok_or_else(|| MobileError::NotFound {
                    message: "the audio is no longer on this device".into(),
                })?;
                let req = self.transcription_request(&r, &it, &f);
                (it, req, f, audio)
            };
            if !needs_upload(it.stage) {
                return Ok(it);
            }
            let name = format!("{}.multipart", it.job);
            let file_name = audio
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "audio".into());
            let mp = upload::write_multipart(&req, &audio, &file_name, &f.mime, &self.staging(&name))
                .map_err(storage)?;
            let r = self.lock();
            let mut up = Self::item_in(&r, item)?;
            if self.transcription_request(&r, &up, &f) != req {
                self.remove_staging(&name);
                continue;
            }
            if let Err(e) = Self::check_compute(&r, &up.recording, &link.target.device.to_string()) {
                self.remove_staging(&name);
                return Err(e);
            }
            up.stage = QueueStage::Uploading;
            up.via = Some(Via::Direct);
            // sent to the active node although no place could take it (that
            // one just failed): it is known there from now on, see `recall_from`
            if Self::item_node(&r, item).is_none() {
                let node = link.target.device.to_string();
                Self::set_item_node(&r, item, Some(&node));
                up.origin = Some(self.place_name(&r, &node));
            }
            Self::save_item(&r, &up)?;
            let start = self.upload_station(up.via, None);
            let mut timing = Timing::planned(start);
            update(conn(&r), &up.recording, |t| timing.start(t, start));
            timing.save(conn(&r), item);
            break (it, req, mp, name, Self::transfer_id(&r, "up", item));
        };
        let device = self.device_id();
        let mut extra = vec![(IDEMPOTENCY_KEY, it.job.clone()), (DEVICE_HEADER, device)];
        if let Some(w) = wants(&req) {
            extra.push((WANTS_HEADER, w));
        }
        let sending = link.post_file(TRANSCRIPTIONS, &mp.content_type, &extra, self.staging(&name));
        let taken_back = || MobileError::Unavailable {
            message: "the recording is kept on this phone now; it is placed again".into(),
        };
        let sent = tokio::select! {
            biased;
            // what is on its way still arrives there; the cancellation
            // reaches the node before it has all of it, or cancels the job
            _ = self.recalled(item, &transfer) => return Err(taken_back()),
            sent = sending => sent,
        };
        self.planned.done(&transfer);
        if Self::is_revoked(&self.lock(), &transfer) {
            return Err(taken_back());
        }
        let response = match sent {
            Ok(a) => TransferResponse {
                status: a.status.as_u16(),
                headers: a
                    .headers
                    .iter()
                    .filter_map(|(k, v)| Some(header(k.as_str(), v.to_str().ok()?)))
                    .collect(),
                body: Some(a.body.to_vec()),
                body_file: None,
            },
            Err(e) => {
                self.remove_staging(&name);
                self.take_failure(transfer, e.to_string(), false)?;
                return Err(e);
            }
        };
        let out = self.take_answer(transfer, response)?;
        self.planned.add(&out.follow_up, now_ms());
        out.item.ok_or_else(|| MobileError::NotFound {
            message: format!("queue item {item}"),
        })
    }

    async fn fetch_audio_inner(
        &self,
        hash: &str,
        dir: &Path,
        progress: Option<Arc<dyn FetchProgress>>,
    ) -> Result<PathBuf, MobileError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let want = BlobHash::parse(hash).map_err(invalid)?;
        let (blob, local) = {
            let r = self.lock();
            (Self::track_of(&r, &want)?, Self::audio_file_in(&r, hash))
        };
        if let Some(p) = local {
            return Ok(p);
        }
        let (_, _, blob) = blob.ok_or_else(|| MobileError::NotFound {
            message: format!("no track with audio {want}"),
        })?;
        if blob.size > AUDIO_FETCH_LIMIT {
            return Err(invalid(format!(
                "audio of {} bytes is more than the {AUDIO_FETCH_LIMIT} fetched",
                blob.size
            )));
        }
        let total = blob.size;
        std::fs::create_dir_all(dir).map_err(storage)?;
        let dst = dir.join(format!("{want}.{}", upload::extension_for(&blob.mime)));
        // only a verified download is renamed to this name
        if std::fs::metadata(&dst).is_ok_and(|m| m.is_file() && m.len() == total) {
            return Ok(dst);
        }
        let link = self.current_link().await?;
        let device = self.lock().device();
        // `<hash>.part` collects the bytes over interrupted fetches; a
        // second fetch of the same audio at the same time uses a file of
        // its own and does not resume
        let claim = PartClaim::take(dir.join(format!("{want}.part")));
        let (part, resume) = match claim {
            Some(c) => {
                let p = c.0.clone();
                (Partial { path: p, keep_bytes: true, _claim: Some(c) }, true)
            }
            None => (
                Partial {
                    path: dir.join(format!(
                        "{want}.{}-{}.part",
                        now_ms(),
                        SEQ.fetch_add(1, Ordering::Relaxed)
                    )),
                    keep_bytes: false,
                    _claim: None,
                },
                false,
            ),
        };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(!resume)
            .read(true)
            .write(true)
            .open(&part.path)
            .map_err(storage)?;
        let from = if resume {
            resume_from(&mut file, total).map_err(storage)?
        } else {
            None
        };
        let step = (total / 100).max(64 * 1024);
        let mut told = from.as_ref().map_or(0, |r| r.have);
        if let Some(p) = &progress {
            p.progress(told, total);
        }
        let got = match from {
            // every byte is there already: only the check below is left
            Some(r) if r.have == total => Ok((r.hasher.finish(), total)),
            from => {
                link.download(device, &blob_path(&want), &mut file, total, from, |n| {
                    if let Some(p) = &progress
                        && (n - told >= step || n == total)
                    {
                        told = n;
                        p.progress(n, total);
                    }
                })
                .await
            }
        };
        let (got, size) = match got {
            Ok(v) => v,
            Err(e) => {
                if matches!(e, MobileError::Network { .. }) {
                    // the route is stale; the next call finds a new one
                    *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                return Err(e);
            }
        };
        file.sync_all().map_err(storage)?;
        drop(file);
        if got != want || size != total {
            // damaged: the next fetch starts from the first byte
            let _ = std::fs::remove_file(&part.path);
            return Err(invalid(format!(
                "downloaded audio has hash {got} and {size} bytes, expected {want} and {total}"
            )));
        }
        std::fs::rename(&part.path, &dst).map_err(storage)?;
        Ok(dst)
    }

    async fn poll_inner(&self, item: i64, wait_s: u32) -> Result<TransferOutcome, MobileError> {
        let link = self.link_for_item(item).await?;
        let (job, transfer, device) = {
            let r = self.lock();
            let job = JobId::parse(&Self::item_in(&r, item)?.job).map_err(invalid)?;
            (job, Self::transfer_id(&r, "res", item), r.device())
        };
        let a = link
            .json(Method::GET, &job_result_path(&job, wait_s), device, None)
            .await?;
        let response = TransferResponse {
            status: a.status.as_u16(),
            headers: a
                .headers
                .iter()
                .filter_map(|(k, v)| Some(header(k.as_str(), v.to_str().ok()?)))
                .collect(),
            body: Some(a.body.to_vec()),
            body_file: None,
        };
        let mut out = self.transfer_finished(transfer, response)?;
        // the foreground caller polls itself
        out.follow_up.clear();
        Ok(out)
    }

    /// What [`Self::transfer_failed`] does with the error.
    fn take_failure(
        &self,
        transfer_id: String,
        error: String,
        pin_mismatch: bool,
    ) -> Result<Option<QueueItem>, MobileError> {
        let Some((kind, rest)) = transfer_id.split_once(':') else {
            return Err(invalid(format!("unknown transfer {transfer_id}")));
        };
        if kind == "blob" {
            if let Some((hash, _)) = rest.split_once(':') {
                self.blob_failed(hash);
            }
            return Ok(None);
        }
        if !matches!(kind, "up" | "res" | "bup" | "bres" | "bwait") {
            return Ok(None);
        }
        if pin_mismatch {
            *self.last_block.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(BlockReason::FingerprintMismatch);
        }
        let id = item_of(&transfer_id).ok_or_else(|| invalid(format!("unknown transfer {transfer_id}")))?;
        let r = self.lock();
        let mut it = Self::item_in(&r, id)?;
        if matches!(it.stage, QueueStage::Cancelled | QueueStage::Transcribed | QueueStage::Summarized) {
            return Ok(Some(it));
        }
        let failed_node = needs_upload(it.stage)
            .then(|| Self::item_node(&r, id))
            .flatten()
            .filter(|n| n != crate::place::CLOUD_NODE);
        let was_upload = needs_upload(it.stage);
        if was_upload {
            it.stage = QueueStage::Recorded;
        }
        update(conn(&r), &it.recording, |t| t.mark(Reason::Retry));
        it.detail = Some(error);
        it.attempts += 1;
        it.retry_at_ms = Some(now_ms() + queue::backoff_ms(it.attempts));
        it.blocked = Some(if pin_mismatch {
            BlockReason::FingerprintMismatch
        } else {
            BlockReason::NodeOffline
        });
        if was_upload && matches!(kind, "up" | "bup") {
            // the place did not answer: the same job goes to the next
            // candidate at once, if there is one
            self.note_node_down(&r, &mut it);
            if !pin_mismatch && self.choose_cached(&r, &it).is_some() {
                it.retry_at_ms = None;
                it.blocked = None;
            }
        }
        Self::save_item(&r, &it)?;
        drop(r);
        // the route is stale; the next connect finds a new one
        *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(n) = failed_node {
            self.drop_link(&n);
        }
        Ok(Some(it))
    }

    /// What [`Self::transfer_finished`] does with the answer.
    fn take_answer(
        &self,
        transfer_id: String,
        response: TransferResponse,
    ) -> Result<TransferOutcome, MobileError> {
        let mut out = TransferOutcome {
            item: None,
            follow_up: Vec::new(),
            notice: None,
            sync_suggested: false,
        };
        let (kind, rest) = transfer_id
            .split_once(':')
            .ok_or_else(|| invalid(format!("unknown transfer {transfer_id}")))?;
        let status = response.status;
        let ok = (200..300).contains(&status);
        let retry_after = header_u64(&response.headers, RETRY_AFTER);
        match kind {
            "up" | "res" | "bup" | "bres" | "bwait" => {
                let id = item_of(&transfer_id).ok_or_else(|| invalid(format!("unknown transfer {transfer_id}")))?;
                let body = match body_of(&response) {
                    Ok(b) => b,
                    // nothing a result can be: handled as one that does not open
                    Err(e) if matches!(kind, "bres" | "bwait") => {
                        log::warn!("bridge result: {e}");
                        Vec::new()
                    }
                    Err(e) => return Err(e),
                };
                let mut r = self.lock();
                let mut it = Self::item_in(&r, id)?;
                let new_gateway_key =
                    matches!(kind, "bup" | "bres" | "bwait") && self.note_gateway_key(&r, &response.headers);
                if it.stage == QueueStage::Cancelled {
                    out.item = Some(it);
                    return Ok(out);
                }
                // a poll of a job the item has left (sent again under a new
                // id, e.g. after a purchase) ends here
                if matches!(kind, "bres" | "bwait") && it.stage == QueueStage::Recorded {
                    out.item = Some(it);
                    return Ok(out);
                }
                let settled = matches!(it.stage, QueueStage::Transcribed | QueueStage::Summarized);
                if settled && !(ok && matches!(kind, "up" | "res" | "bres") && status != 204) {
                    out.item = Some(it);
                    return Ok(out);
                }
                if ok && matches!(kind, "up" | "bup") && !it.node_confirmed && !settled {
                    let mut timing = Timing::load(conn(&r), id);
                    let started = timing.started_ms();
                    let fallback = self.upload_station(it.via, None);
                    update(conn(&r), &it.recording, |t| timing.uploaded(t, fallback));
                    timing.save(conn(&r), id);
                    // the time the bytes took teaches the way to the node
                    if let (true, Some(from), Some(node)) =
                        (kind == "up", started, Self::item_node(&r, id))
                        && let Some(link) = self.link_of_in(&r, &node)
                    {
                        let secs = now_ms().saturating_sub(from) as f64 / 1000.0;
                        Self::learn_upload(&r, &node, link.info.path, it.size, secs);
                    }
                }
                match (kind, ok, status) {
                    ("up", true, _) => {
                        self.remove_staging(&format!("{}.multipart", it.job));
                        it.sent = it.size;
                        let job: Job =
                            serde_json::from_slice(&body).map_err(|e| MobileError::Http {
                                status,
                                message: format!("unexpected answer: {e}"),
                            })?;
                        self.take_job(&mut r, &mut it, job, &mut out)?;
                    }
                    ("res", true, _) => {
                        let job: Job =
                            serde_json::from_slice(&body).map_err(|e| MobileError::Http {
                                status,
                                message: format!("unexpected answer: {e}"),
                            })?;
                        self.take_job(&mut r, &mut it, job, &mut out)?;
                    }
                    ("res", false, 404) => {
                        // the node forgot the job (restart): upload again,
                        // with the same job id, so nothing runs twice
                        it.stage = QueueStage::Recorded;
                        it.sent = 0;
                        it.node_confirmed = false;
                        it.failure_origin = None;
                        it.detail = Some("the node no longer knows the job".into());
                        update(conn(&r), &it.recording, |t| t.mark(Reason::Retry));
                    }
                    ("bup", true, _) => {
                        self.remove_staging(&format!("{}.nvb", it.job));
                        it.sent = it.size;
                        it.stage = QueueStage::Waiting;
                        it.blocked = None;
                        out.follow_up.extend(self.follow_poll(&r, &it, None)?);
                    }
                    ("bres", true, 200) => match self.open_bridge_result(&r, &it, &body) {
                        Ok(job) => self.take_job(&mut r, &mut it, job, &mut out)?,
                        // an item that waits for nothing: refused as before
                        Err(e) if !awaiting_result(it.stage) => return Err(e),
                        Err(e) => {
                            // not the node's result (damaged, or put there
                            // by someone else): the app keeps waiting and
                            // asks again, a little later each time
                            log::warn!("bridge result of job {}: {e}", it.job);
                            it.attempts += 1;
                            it.detail = Some("the result could not be read".into());
                            let at = now_ms() + queue::backoff_ms(it.attempts);
                            out.follow_up.extend(self.follow_poll(&r, &it, Some(at))?);
                        }
                    },
                    ("bres", false, 401) => {
                        // the gateway wants the mailbox owner's proof: at
                        // once with the key it just named, else in a while
                        let at = (!new_gateway_key).then(|| now_ms() + OWNER_RETRY_MS);
                        out.follow_up.extend(self.follow_poll(&r, &it, at)?);
                    }
                    ("bres", _, 204 | 404 | 408) => {
                        // nothing there yet: a cloud job may be waiting for
                        // a new day, which its node says in a second
                        // object; else wait again
                        let at_the_cloud = Self::item_at_cloud(&r, &it)
                            && awaiting_result(it.stage)
                            && it.retry_at_ms.is_none_or(|t| t <= now_ms());
                        match (at_the_cloud, self.config().connect_url) {
                            (true, Some(u)) => out.follow_up.push(self.bridge_wait(&r, &u, &it)?),
                            _ => out.follow_up.extend(self.follow_poll(&r, &it, None)?),
                        }
                    }
                    ("bwait", true, 200) => {
                        let at = match self.open_bridge_job(&r, &it, &body, BridgeObjectKind::Wait) {
                            Ok(w) => Self::cloud_wait_until(&mut it, &w),
                            Err(e) => {
                                log::warn!("bridge wait of job {}: {e}", it.job);
                                None
                            }
                        };
                        if !self.restart_if_paid(&r, &mut it)? {
                            out.follow_up.extend(self.follow_poll(&r, &it, at)?);
                        }
                    }
                    ("bwait", _, _) => {
                        // none: the result is what is awaited
                        out.follow_up.extend(self.follow_poll(&r, &it, None)?);
                    }
                    ("bup", false, 409) if Self::item_at_cloud(&r, &it) => {
                        // The cloud mailbox never reuses a name: this job's own
                        // upload is there (or was taken already), so a new job
                        // id would run and bill it twice. Wait for the result.
                        self.remove_staging(&format!("{}.nvb", it.job));
                        it.sent = it.size;
                        it.stage = QueueStage::Waiting;
                        it.blocked = None;
                        out.follow_up.extend(self.follow_poll(&r, &it, None)?);
                    }
                    ("up" | "bup", false, 409) => {
                        // the job id is taken by other content or another
                        // client, so this upload never ran: a new id, again
                        self.remove_staging(&format!("{}.multipart", it.job));
                        self.remove_staging(&format!("{}.nvb", it.job));
                        it.job = JobId::new().to_string();
                        conn(&r)
                            .execute(
                                "UPDATE m_queue SET job = ?2 WHERE id = ?1",
                                params![it.id, it.job],
                            )
                            .map_err(storage)?;
                        it.stage = QueueStage::Recorded;
                        it.sent = 0;
                        it.node_confirmed = false;
                        it.failure_origin = None;
                        it.detail = Some(api_message(&body));
                        it.attempts += 1;
                        it.retry_at_ms = Some(now_ms() + queue::backoff_ms(it.attempts));
                    }
                    ("bup", false, s) if Self::item_at_cloud(&r, &it) => {
                        if needs_upload(it.stage) {
                            it.stage = QueueStage::Recorded;
                        }
                        Self::cloud_upload_refused(&r, &mut it, s, &body, retry_after, &mut out);
                        let reason = if it.stage == QueueStage::Failed { Reason::Failed } else { Reason::Retry };
                        update(conn(&r), &it.recording, |t| t.mark(reason));
                    }
                    (_, _, s) => {
                        if needs_upload(it.stage) {
                            it.stage = QueueStage::Recorded;
                            if refuses_kept(&body)
                                && let Some(node) = Self::item_node(&r, id)
                            {
                                // it uses an external service since it was asked
                                crate::place::with_stats(&r, |s| s.nodes.entry(node).or_default().no_external = false);
                                self.place_item(&r, &mut it);
                            }
                            if matches!(kind, "up" | "bup") && matches!(s, 500 | 502 | 504) {
                                // the place is broken: the next candidate
                                self.note_node_down(&r, &mut it);
                            }
                        }
                        if matches!(kind, "up" | "res") && matches!(s, 401 | 403) {
                            // the node no longer takes the token: every item
                            // waits for pairing again, none is sent meanwhile
                            *self.last_block.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(BlockReason::TokenInvalid);
                        }
                        Self::http_failure(&mut it, s, &body, retry_after, &mut out);
                        let reason = if it.stage == QueueStage::Failed { Reason::Failed } else { Reason::Retry };
                        update(conn(&r), &it.recording, |t| t.mark(reason));
                        if awaiting_result(it.stage)
                            && it.blocked != Some(BlockReason::TokenInvalid)
                        {
                            out.follow_up
                                .extend(self.follow_poll(&r, &it, it.retry_at_ms)?);
                        }
                    }
                }
                if !settled { Self::save_item(&r, &it)?; }
                out.item = Some(Self::item_in(&r, id)?);
            }
            "blob" => {
                let (hash, start) = rest
                    .split_once(':')
                    .ok_or_else(|| invalid(format!("unknown transfer {transfer_id}")))?;
                self.remove_staging(&format!("{hash}.{start}"));
                let r = self.lock();
                let size: Option<i64> = conn(&r)
                    .query_row("SELECT size FROM m_audio WHERE hash = ?1", [hash], |row| {
                        row.get(0)
                    })
                    .optional()
                    .map_err(storage)?;
                let Some(size) = size else {
                    return Ok(out);
                };
                let offset = match status {
                    s if (200..300).contains(&s) => header_u64(&response.headers, UPLOAD_OFFSET)
                        .unwrap_or_else(|| {
                            let s: u64 = start.parse().unwrap_or(0);
                            (s + upload::BLOB_CHUNK).min(size as u64)
                        }),
                    409 => header_u64(&response.headers, UPLOAD_OFFSET).unwrap_or(0),
                    _ => {
                        drop(r);
                        self.blob_failed(hash);
                        return Ok(out);
                    }
                };
                self.blob_retry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(hash);
                Self::note_blob_sent(&r, &BlobHash::parse(hash).map_err(invalid)?, offset)?;
                if offset >= size as u64 {
                    let mut want: Vec<BlobHash> = store::kv_get(conn(&r), "want_blobs")
                        .map_err(storage)?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                    want.retain(|h| h.to_string() != hash);
                    store::kv_set(
                        conn(&r),
                        "want_blobs",
                        Some(&serde_json::to_string(&want).map_err(storage)?),
                    )
                    .map_err(storage)?;
                }
            }
            "dl" => {
                if ok {
                    let file = match (&response.body_file, &response.body) {
                        (Some(f), _) => PathBuf::from(f),
                        (None, Some(b)) => {
                            let p = self.staging(&format!("{rest}.download"));
                            std::fs::write(&p, b).map_err(storage)?;
                            p
                        }
                        (None, None) => return Ok(out),
                    };
                    let hash = BlobHash::parse(rest).map_err(invalid)?;
                    self.adopt_blob(hash, &file)?;
                }
            }
            _ => return Err(invalid(format!("unknown transfer {transfer_id}"))),
        }
        Ok(out)
    }
}

/// What the upload asks of the node ([`WANTS_HEADER`]), for a router in
/// front: a gespräch wants speaker separation, a recording kept on this
/// phone no node that hands audio to an external service.
fn wants(req: &TranscriptionRequest) -> Option<String> {
    let speakers = req.kind == Some(nurvoice_proto::sync::RecordingKind::Meeting);
    let all: Vec<&str> = [(speakers, WANTS_SPEAKERS), (req.no_external, WANTS_NO_EXTERNAL)]
        .iter()
        .filter_map(|(want, name)| want.then_some(*name))
        .collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// Whether the node turned the job down for `TranscriptionRequest::no_external`.
fn refuses_kept(body: &[u8]) -> bool {
    serde_json::from_slice::<nurvoice_proto::api::ErrorBody>(body)
        .is_ok_and(|b| b.error.param.as_deref() == Some(nurvoice_proto::api::form::NO_EXTERNAL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::sync::RecordingKind;

    #[test]
    fn a_gespraech_wants_speaker_separation_and_a_kept_recording_no_external_service() {
        let req = |kind| TranscriptionRequest {
            kind,
            ..Default::default()
        };
        assert_eq!(
            wants(&req(Some(RecordingKind::Meeting))).as_deref(),
            Some(WANTS_SPEAKERS)
        );
        assert_eq!(wants(&req(Some(RecordingKind::Memo))), None);
        let kept = |kind| TranscriptionRequest { no_external: true, ..req(kind) };
        assert_eq!(wants(&kept(None)).as_deref(), Some(WANTS_NO_EXTERNAL));
        assert_eq!(wants(&kept(Some(RecordingKind::Meeting))).as_deref(), Some("speakers, no-external"));
    }
}
