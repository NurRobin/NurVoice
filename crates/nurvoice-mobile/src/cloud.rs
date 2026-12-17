//! The cloud as a target without pairing: a switch, a grant ("Zusage") the
//! gate in NurVoice Connect signs after App Attest, and the state Swift
//! shows from them. The cloud takes jobs through the Connect bridge only
//! (sealed upload v3 into the gated cloud mailbox), see
//! [`crate::transfer`] for the planning.
//!
//! Order on the phone: `set_cloud_target` (fixed app configuration), the
//! first tap on "cloud" calls `set_cloud_enabled(true)`, then
//! `cloud_grant_client_data` -> App Attest -> `cloud_grant_request` -> the
//! app POSTs it -> `cloud_grant_answer`. The core has no HTTPS client with
//! public CA trust (its own client pins node certificates), so the app runs
//! this one request, like it runs every other Connect request.
//!
//! The device key is the phone's iroh key. The grant names it; every upload
//! is signed with it, so a grant seen by someone else is worth nothing.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nurvoice_proto::api::{Job, JobId, JobState};
use nurvoice_proto::connect::bridge_mailbox;
use nurvoice_proto::endpoints::{CONNECT_GRANT, CONNECT_GRANT_FORGET};
use nurvoice_proto::grant::{self, Grant, GrantRequest, GrantResponse, SigningKey, VerifyingKey};
use nurvoice_proto::pairing::{fingerprint_hex, parse_hex32};
use nurvoice_sync::{Replica, SqliteStore, now_ms};
use serde::{Deserialize, Serialize};

use crate::app::{NurVoiceCore, conn, invalid, storage};
use crate::secrets;
use crate::store;
use crate::queue;
use crate::types::{
    BlockReason, FailureOrigin, HttpHeader, Notice, NoticeKind, QueueItem, QueueStage,
    TransferOutcome, WaitReason,
};
use crate::MobileError;

/// The processor every phone agreed to before grants named one.
const LEGACY_PROCESSOR: &str = "media";

/// What a queue item's `origin` says for the cloud.
pub const CLOUD_ORIGIN: &str = "cloud";

const KV_ENABLED: &str = "cloud_enabled";
const KV_TARGET: &str = "cloud_target";
const KV_REFUSAL: &str = "cloud_refusal";
const KV_NODE_401: &str = "cloud_node_401";
const KV_CONSENT: &str = "cloud_consent";

/// A grant that ends within this many seconds is "expiring soon": the app
/// renews it in its next run.
pub const RENEW_WITHIN_S: i64 = 5 * 24 * 3600;
/// Wait after a 429 without `Retry-After`, and after an unclear answer.
const LATER_DEFAULT_S: u64 = 15 * 60;
const OTHER_DEFAULT_S: u64 = 5 * 60;
/// A blocked allowance is tried again after this long: blocklists change.
const BLOCKED_RETRY_S: u64 = 24 * 3600;
/// Backoff after the node refused a fresh grant again: from the second
/// refusal in a row 1 h, doubling, at most 24 h.
const NODE_401_FIRST_S: u64 = 3600;
const NODE_401_MAX_S: u64 = 24 * 3600;

/// Who the cloud is. The mailbox is derived from `bridge_key`
/// ([`bridge_mailbox`]); Connect's base URL is the core's `connect_url`.
///
/// P1: Swift sets this from fixed app configuration. A later step takes it
/// from a signed cloud address (Connect serves it, an offline root key the
/// app knows signs it), so a taken-over Connect cannot point audio at
/// another machine: that replaces the caller of
/// [`NurVoiceCore::set_cloud_target`], nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct CloudTarget {
    /// The cloud node's bridge X25519 public key, 64 hex.
    pub bridge_key: String,
    /// The gate's pinned Ed25519 public key, 64 hex: grants signed by any
    /// other key are refused.
    pub gate_key: String,
}

/// What the gate or the cloud refused, as the app acts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum CloudRefusal {
    /// 401: attest again (a new App Attest key if the gate does not know
    /// the old one), then ask for a new grant.
    Reattest,
    /// 403: this allowance is blocked; tried again after 24 h
    /// (`retry_at_ms`).
    Blocked,
    /// 429: not now; `retry_at_ms` says when.
    Later,
    /// Anything else (5xx, 400 ...); `retry_at_ms` says when to try again.
    Other,
}

/// Where the cloud stands for this phone.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum CloudState {
    /// The switch is off: nothing goes to the cloud.
    Off,
    /// The switch is on, but the target or Connect's URL is not set.
    NotConfigured,
    /// On, and no usable grant (none yet, or it ended): get one.
    NoGrant,
    /// The grant names another processor than the one the user agreed to
    /// (`media` to `groq`): nothing goes out until the app asked again and
    /// [`NurVoiceCore::cloud_consent_accept`] was called.
    NeedsConsent { processor: String },
    /// A grant until `expires_at` (Unix seconds); `class` is `beta`,
    /// `review`, `trial`, `subscription` or `pack`.
    Valid { expires_at: i64, class: String },
    /// Valid, but ends in less than five days: renew in this run.
    ExpiresSoon { expires_at: i64, class: String },
    /// The gate or the cloud refused. `status` is the HTTP code.
    Refused {
        reason: CloudRefusal,
        status: u16,
        retry_at_ms: Option<u64>,
    },
}

/// The App Attest object for the grant request.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppAttestProof {
    /// `attestKey`: the first time this key is seen by the gate.
    Attestation { data: Vec<u8> },
    /// `generateAssertion`: every time after.
    Assertion { data: Vec<u8> },
}

/// A request the app runs itself and answers to
/// [`NurVoiceCore::cloud_grant_answer`].
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct CloudHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<HttpHeader>,
    pub body: Vec<u8>,
}

/// The stored last refusal.
#[derive(Serialize, Deserialize)]
struct StoredRefusal {
    status: u16,
    retry_at_ms: Option<u64>,
}

/// Consecutive refusals of a fresh grant by the node, and until when the
/// app leaves the cloud alone because of them.
#[derive(Default, Serialize, Deserialize)]
struct NodeRefusals {
    count: u32,
    until_ms: u64,
}

/// How long the app waits after the `count`-th refusal in a row; none for
/// the first (a new grant may help).
fn node_401_backoff_s(count: u32) -> Option<u64> {
    let shift = count.checked_sub(2)?.min(16);
    Some((NODE_401_FIRST_S << shift).min(NODE_401_MAX_S))
}

fn refusal_kind(status: u16) -> CloudRefusal {
    match status {
        401 => CloudRefusal::Reattest,
        403 => CloudRefusal::Blocked,
        429 => CloudRefusal::Later,
        _ => CloudRefusal::Other,
    }
}

/// Everything an upload to the cloud needs.
pub(crate) struct CloudRoute {
    pub connect: String,
    pub bridge_key: [u8; 32],
    pub token: String,
    pub device: SigningKey,
}

fn gate_key(t: &CloudTarget) -> Result<VerifyingKey, MobileError> {
    let bytes = parse_hex32(&t.gate_key).ok_or_else(|| invalid("gate_key is not 64 hex digits"))?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| invalid("gate_key is not an Ed25519 key"))
}

impl NurVoiceCore {
    pub(crate) fn cloud_target_in(r: &Replica<SqliteStore>) -> Option<CloudTarget> {
        store::kv_get(conn(r), KV_TARGET)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub(crate) fn cloud_enabled_in(r: &Replica<SqliteStore>) -> bool {
        store::kv_get(conn(r), KV_ENABLED).ok().flatten().as_deref() == Some("1")
    }

    fn cloud_refusal_in(r: &Replica<SqliteStore>) -> Option<StoredRefusal> {
        store::kv_get(conn(r), KV_REFUSAL)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    fn node_refusals_in(r: &Replica<SqliteStore>) -> NodeRefusals {
        store::kv_get(conn(r), KV_NODE_401)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// The node took a cloud job without refusing its grant: the run of
    /// refusals is over.
    pub(crate) fn note_cloud_node_ok(r: &Replica<SqliteStore>) {
        if Self::node_refusals_in(r).count > 0 {
            let _ = store::kv_set(conn(r), KV_NODE_401, None);
        }
    }

    /// What the user agreed to: the processor's name, `""` when the switch
    /// was turned on without a processor shown (any grant asks), `None` for
    /// a phone that agreed before processors were named (the beta machine,
    /// `media`).
    fn consent_in(r: &Replica<SqliteStore>) -> Option<String> {
        store::kv_get(conn(r), KV_CONSENT).ok().flatten()
    }

    /// The processor of `g` when it is not the one agreed to.
    fn consent_gap(r: &Replica<SqliteStore>, g: &Grant) -> Option<String> {
        let agreed = Self::consent_in(r).unwrap_or_else(|| LEGACY_PROCESSOR.into());
        (agreed != g.processor).then(|| g.processor.clone())
    }

    pub(crate) fn device_signing_key(&self) -> Result<SigningKey, MobileError> {
        Ok(SigningKey::from_bytes(&self.iroh_secret()?.to_bytes()))
    }

    /// Records what the gate or the cloud refused with `status`.
    pub(crate) fn note_cloud_refusal(
        r: &Replica<SqliteStore>,
        status: u16,
        retry_after_s: Option<u64>,
    ) {
        let retry_at_ms = match refusal_kind(status) {
            CloudRefusal::Blocked => Some(now_ms() + BLOCKED_RETRY_S * 1000),
            CloudRefusal::Later => {
                Some(now_ms() + retry_after_s.unwrap_or(LATER_DEFAULT_S) * 1000)
            }
            CloudRefusal::Other => {
                Some(now_ms() + retry_after_s.unwrap_or(OTHER_DEFAULT_S) * 1000)
            }
            _ => None,
        };
        let json = serde_json::to_string(&StoredRefusal { status, retry_at_ms }).ok();
        if let Err(e) = store::kv_set(conn(r), KV_REFUSAL, json.as_deref()) {
            log::warn!("cloud: refusal not stored: {e}");
        }
    }

    /// The stored grant that is valid at `now_s` and made for this device.
    fn valid_grant(
        &self,
        gate: &VerifyingKey,
        now_s: i64,
    ) -> Result<Option<(String, Grant)>, MobileError> {
        let Some(bytes) = self.secrets.get(secrets::CLOUD_GRANT.into())? else {
            return Ok(None);
        };
        let Ok(token) = String::from_utf8(bytes) else {
            return Ok(None);
        };
        let Ok(g) = grant::verify(&token, &[*gate], now_s, 0) else {
            return Ok(None);
        };
        let ours = fingerprint_hex(&self.device_signing_key()?.verifying_key().to_bytes());
        Ok((g.device_key == ours).then_some((token, g)))
    }

    /// The state, and the way to the cloud when jobs may go there now.
    pub(crate) fn cloud_status(
        &self,
        r: &Replica<SqliteStore>,
        now_s: i64,
    ) -> Result<(CloudState, Option<CloudRoute>), MobileError> {
        if !Self::cloud_enabled_in(r) {
            return Ok((CloudState::Off, None));
        }
        let (Some(target), Some(connect)) = (Self::cloud_target_in(r), self.config().connect_url)
        else {
            return Ok((CloudState::NotConfigured, None));
        };
        let gate = gate_key(&target)?;
        let mut refusal = Self::cloud_refusal_in(r);
        // a block stored by an older app has no end: it ends a day after
        // this first look, not never
        if let Some(rf) = refusal.as_mut().filter(|f| f.status == 403 && f.retry_at_ms.is_none()) {
            rf.retry_at_ms = Some(now_ms() + BLOCKED_RETRY_S * 1000);
            if let Ok(json) = serde_json::to_string(rf) {
                let _ = store::kv_set(conn(r), KV_REFUSAL, Some(&json));
            }
        }
        let refused = |rf: &StoredRefusal| CloudState::Refused {
            reason: refusal_kind(rf.status),
            status: rf.status,
            retry_at_ms: rf.retry_at_ms,
        };
        // blocked until its retry time, then the next upload finds out
        if let Some(rf) = refusal
            .as_ref()
            .filter(|f| f.status == 403 && f.retry_at_ms.is_none_or(|t| t > now_ms()))
        {
            return Ok((refused(rf), None));
        }
        // the node keeps refusing fresh grants: leave it alone for a while
        let node = Self::node_refusals_in(r);
        if node.until_ms > now_ms() {
            return Ok((
                CloudState::Refused {
                    reason: CloudRefusal::Later,
                    status: 401,
                    retry_at_ms: Some(node.until_ms),
                },
                None,
            ));
        }
        let Some((token, g)) = self.valid_grant(&gate, now_s)? else {
            return Ok((
                match &refusal {
                    Some(rf) if rf.retry_at_ms.is_some_and(|t| t > now_ms()) => refused(rf),
                    _ => CloudState::NoGrant,
                },
                None,
            ));
        };
        if let Some(rf) = refusal.as_ref().filter(|f| f.status == 401) {
            return Ok((refused(rf), None));
        }
        if let Some(processor) = Self::consent_gap(r, &g) {
            return Ok((CloudState::NeedsConsent { processor }, None));
        }
        let class = g.class.as_str().to_string();
        let state = if g.expires_at - now_s < RENEW_WITHIN_S {
            CloudState::ExpiresSoon { expires_at: g.expires_at, class }
        } else {
            CloudState::Valid { expires_at: g.expires_at, class }
        };
        let bridge_key = parse_hex32(&target.bridge_key)
            .ok_or_else(|| invalid("bridge_key is not 64 hex digits"))?;
        let route = CloudRoute {
            connect: connect.trim_end_matches('/').to_string(),
            bridge_key,
            token,
            device: self.device_signing_key()?,
        };
        Ok((state, Some(route)))
    }

    /// The block reason for a queued job that has no node to go to, from the
    /// cloud's state. `None`: the cloud takes it.
    pub(crate) fn cloud_block(state: &CloudState) -> Option<crate::types::BlockReason> {
        use crate::types::BlockReason as B;
        match state {
            CloudState::Off | CloudState::NotConfigured => Some(B::NotPaired),
            CloudState::NoGrant => Some(B::CloudNeedsGrant),
            CloudState::NeedsConsent { .. } => Some(B::CloudNeedsConsent),
            CloudState::Valid { .. } | CloudState::ExpiresSoon { .. } => None,
            CloudState::Refused { reason, .. } => Some(match reason {
                CloudRefusal::Reattest => B::CloudNeedsGrant,
                CloudRefusal::Blocked => B::CloudRefused,
                CloudRefusal::Later | CloudRefusal::Other => B::CloudWaiting,
            }),
        }
    }

    /// A non-2xx answer to a put into the cloud mailbox. A job that is told
    /// to wait (429, 503) stays an item that waits: its next try is planned
    /// after `retry_at_ms`, by the next pump.
    pub(crate) fn cloud_upload_refused(
        r: &Replica<SqliteStore>,
        it: &mut QueueItem,
        status: u16,
        body: &[u8],
        retry_after_s: Option<u64>,
        out: &mut TransferOutcome,
    ) {
        let message = crate::transfer::api_message(body);
        it.detail = Some(message.clone());
        match status {
            // 429: this allowance or address has uploads waiting already;
            // 413 with Retry-After: the mailbox is full for now. Both wait.
            // A 413 without it says the upload is too large for good.
            413 if retry_after_s.is_none() => {
                it.stage = QueueStage::Failed;
                it.failure_origin = Some(FailureOrigin::Transport);
                out.notice = Some(Notice {
                    kind: NoticeKind::JobFailed,
                    recording: it.recording.clone(),
                    title: None,
                });
            }
            413 | 429 | 503 => {
                it.wait_reason = None;
                it.blocked = Some(BlockReason::CloudWaiting);
                it.retry_at_ms = Some(now_ms() + retry_after_s.unwrap_or(LATER_DEFAULT_S) * 1000);
            }
            403 => {
                Self::note_cloud_refusal(r, 403, None);
                it.blocked = Some(BlockReason::CloudRefused);
            }
            401 => {
                it.attempts += 1;
                it.retry_at_ms = Some(now_ms() + queue::backoff_ms(it.attempts));
                // A put signed too long before it started (the session was
                // late) is signed again by the next plan; the grant is not
                // at fault. Only another refusal that keeps coming means
                // the grant is no good.
                if message != grant::MSG_STALE_TIME && it.attempts >= 3 {
                    Self::note_cloud_refusal(r, 401, None);
                    it.blocked = Some(BlockReason::CloudNeedsGrant);
                }
            }
            400 | 415 => {
                it.stage = QueueStage::Failed;
                it.failure_origin = Some(FailureOrigin::Transport);
                out.notice = Some(Notice {
                    kind: NoticeKind::JobFailed,
                    recording: it.recording.clone(),
                    title: None,
                });
            }
            _ => {
                it.attempts += 1;
                it.retry_at_ms = Some(now_ms() + queue::backoff_ms(it.attempts));
            }
        }
    }

    /// The waiting state a cloud node put for the job (queued, the time in
    /// `retry_after_s` from its creation, the reason in the error): the item
    /// waits, blocked as [`BlockReason::CloudWaiting`], with the node's own
    /// message as its detail (it names the daily limit). Nothing is sent
    /// again: the node runs the upload it holds. Returns when to ask for
    /// the result; `None` for a state that is over already.
    pub(crate) fn cloud_wait_until(it: &mut QueueItem, wait: &Job) -> Option<u64> {
        if wait.id.to_string() != it.job || wait.state != JobState::Queued {
            return None;
        }
        let secs = u64::from(wait.retry_after_s.filter(|s| *s > 0)?);
        let reason = wait
            .error
            .as_ref()
            .and_then(|e| e.param.as_deref())
            .and_then(queue::parse_wait);
        let mut at = wait.created_ms + secs * 1000;
        if at <= now_ms() {
            // The node's one waiting object is never rewritten. A used-up
            // sample waits for a purchase, not for a time: it keeps saying
            // so, asked again after the node's own interval.
            if reason != Some(WaitReason::TrialUsed) {
                return None;
            }
            at = now_ms() + secs * 1000;
        }
        it.blocked = Some(BlockReason::CloudWaiting);
        it.wait_reason = reason;
        it.retry_at_ms = Some(at);
        it.detail = wait.error.as_ref().map(|e| e.message.clone());
        Some(at)
    }

    /// The node answered a cloud job with a failed result that says its
    /// grant is refused (the gate let the put in, the node does not honour
    /// the grant): 401 asks for a new grant, 403 blocks the allowance. The
    /// job goes back to the start under a new id, since the failed result
    /// stays in the mailbox, written once; it is sent again by itself as
    /// soon as the cloud takes jobs.
    pub(crate) fn cloud_job_refused(
        r: &Replica<SqliteStore>,
        it: &mut QueueItem,
        status: u16,
        message: String,
    ) -> Result<(), MobileError> {
        // The first refusal asks for a new grant. The same refusal again
        // despite a fresh one is not helped by yet another: wait, longer
        // each time, instead of uploading again at once.
        let mut backoff = None;
        if status == 401 {
            let count = Self::node_refusals_in(r).count + 1;
            backoff = node_401_backoff_s(count).map(|s| now_ms() + s * 1000);
            let n = NodeRefusals { count, until_ms: backoff.unwrap_or(0) };
            if let Ok(json) = serde_json::to_string(&n) {
                store::kv_set(conn(r), KV_NODE_401, Some(&json)).map_err(storage)?;
            }
        }
        if backoff.is_none() {
            Self::note_cloud_refusal(r, status, None);
        }
        it.job = JobId::new().to_string();
        conn(r)
            .execute(
                "UPDATE m_queue SET job = ?2 WHERE id = ?1",
                rusqlite::params![it.id, it.job],
            )
            .map_err(storage)?;
        it.stage = QueueStage::Recorded;
        it.sent = 0;
        it.node_confirmed = false;
        it.failure_origin = None;
        it.wait_reason = None;
        it.retry_at_ms = backoff;
        it.detail = Some(message);
        it.blocked = Some(match (status, backoff) {
            (403, _) => BlockReason::CloudRefused,
            (_, Some(_)) => BlockReason::CloudWaiting,
            _ => BlockReason::CloudNeedsGrant,
        });
        Ok(())
    }

    /// A JSON `POST` of `body` to the gate (Connect) at `path`.
    fn gate_post(&self, path: &str, mut body: GrantRequest) -> Result<CloudHttpRequest, MobileError> {
        let connect = self
            .config()
            .connect_url
            .ok_or_else(|| invalid("no Connect URL is set"))?;
        body.device_key = fingerprint_hex(&self.device_signing_key()?.verifying_key().to_bytes());
        body.device_verification_id = body.device_verification_id.trim().to_string();
        Ok(CloudHttpRequest {
            method: "POST".into(),
            url: format!("{}{path}", connect.trim_end_matches('/')),
            headers: vec![HttpHeader {
                name: "Content-Type".into(),
                value: "application/json".into(),
            }],
            body: serde_json::to_vec(&body).map_err(storage)?,
        })
    }

    /// A subscription is active: jobs that waited for the free sample's end
    /// (`trial_used`) go out again under a new job id with the new grant.
    /// The node writes a result name once, and its copy of the old upload
    /// carries the old trial grant, so it is not the same job.
    ///
    /// No double count: the old copy keeps its trial grant and the sample is
    /// used up, so the node defers it again and again until the bridge TTL
    /// ends it; it never runs. The app cannot delete it (only the mailbox
    /// owner, the node, may).
    fn restart_trial_waits(&self, r: &Replica<SqliteStore>) -> Result<(), MobileError> {
        let ids: Vec<i64> = {
            let db = conn(r);
            let mut st = db
                .prepare(
                    "SELECT id FROM m_queue WHERE node = ?1 AND wait_reason = 'trial_used'
                       AND stage IN ('recorded', 'uploading', 'waiting')",
                )
                .map_err(storage)?;
            st.query_map([crate::place::CLOUD_NODE], |row| row.get(0))
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        for id in ids {
            let mut it = Self::item_in(r, id)?;
            self.restart_trial_item(r, &mut it)?;
            Self::save_item(r, &it)?;
        }
        Ok(())
    }

    /// `it` goes back to the start under a new job id (see
    /// [`Self::restart_trial_waits`]); the caller saves it.
    fn restart_trial_item(&self, r: &Replica<SqliteStore>, it: &mut QueueItem) -> Result<(), MobileError> {
        let id = it.id;
        self.remove_staging(&format!("{}.nvb", it.job));
        it.job = JobId::new().to_string();
        conn(r)
            .execute("UPDATE m_queue SET job = ?2 WHERE id = ?1", rusqlite::params![id, it.job])
            .map_err(storage)?;
        it.stage = QueueStage::Recorded;
        it.sent = 0;
        it.attempts = 0;
        it.node_confirmed = false;
        it.failure_origin = None;
        it.blocked = None;
        it.wait_reason = None;
        it.retry_at_ms = None;
        it.detail = None;
        crate::timeline::update(conn(r), &it.recording, |t| {
            t.mark(nurvoice_proto::timeline::Reason::Retry)
        });
        self.planned.forget_item(id);
        Ok(())
    }

    /// The node says `it` waits for the free sample's end while a paid grant
    /// is stored already (bought after the upload went out): the job starts
    /// again at once instead of waiting for a purchase that happened.
    /// Returns whether it did; the caller saves `it`.
    pub(crate) fn restart_if_paid(&self, r: &Replica<SqliteStore>, it: &mut QueueItem) -> Result<bool, MobileError> {
        if it.wait_reason != Some(WaitReason::TrialUsed) || it.stage == QueueStage::Failed {
            return Ok(false);
        }
        let Some(target) = Self::cloud_target_in(r) else { return Ok(false) };
        let Ok(gate) = gate_key(&target) else { return Ok(false) };
        let paid = self
            .valid_grant(&gate, (now_ms() / 1000) as i64)?
            .is_some_and(|(_, g)| g.class.is_paid());
        if !paid {
            return Ok(false);
        }
        self.restart_trial_item(r, it)?;
        Ok(true)
    }

    /// The cloud node's bridge key, for opening its results.
    pub(crate) fn cloud_bridge_key_in(r: &Replica<SqliteStore>) -> Option<[u8; 32]> {
        Self::cloud_target_in(r).and_then(|t| parse_hex32(&t.bridge_key))
    }

    /// The cloud mailbox name (what Connect guards).
    pub(crate) fn cloud_mailbox(route: &CloudRoute) -> String {
        bridge_mailbox(&route.bridge_key)
    }
}

#[uniffi::export]
impl NurVoiceCore {
    /// The cloud switch. Off by default; the app turns it on with the first
    /// tap on "cloud" (that tap is the consent). Off: nothing new goes to
    /// the cloud; jobs it already holds still deliver their results.
    ///
    /// `shown_processor` is the processor the text behind the (i) named
    /// when the user turned it on; only that one is agreed to. `None` (the
    /// app knew none yet): nothing is agreed to, and the first grant asks
    /// ([`CloudState::NeedsConsent`]). It is ignored when turning off or
    /// when the switch is on already.
    pub fn set_cloud_enabled(
        &self,
        enabled: bool,
        shown_processor: Option<String>,
    ) -> Result<(), MobileError> {
        let r = self.lock();
        if enabled && !Self::cloud_enabled_in(&r) {
            store::kv_set(
                conn(&r),
                KV_CONSENT,
                Some(shown_processor.as_deref().unwrap_or("")),
            )
            .map_err(storage)?;
        }
        store::kv_set(conn(&r), KV_ENABLED, Some(if enabled { "1" } else { "0" }))
            .map_err(storage)
    }

    pub fn cloud_enabled(&self) -> bool {
        Self::cloud_enabled_in(&self.lock())
    }

    /// Sets who the cloud is (or `None`). See [`CloudTarget`].
    pub fn set_cloud_target(&self, target: Option<CloudTarget>) -> Result<(), MobileError> {
        if let Some(t) = &target {
            gate_key(t)?;
            parse_hex32(&t.bridge_key).ok_or_else(|| invalid("bridge_key is not 64 hex digits"))?;
        }
        let r = self.lock();
        let json = target
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(storage)?;
        store::kv_set(conn(&r), KV_TARGET, json.as_deref()).map_err(storage)
    }

    pub fn cloud_target(&self) -> Option<CloudTarget> {
        Self::cloud_target_in(&self.lock())
    }

    /// The bytes App Attest signs for a grant request: pass SHA-256 of them
    /// as `clientDataHash` to `attestKey` or `generateAssertion`.
    /// `device_verification_id` is `AppStore.deviceVerificationID` (a UUID
    /// string), `app_transaction_jws` the `jwsRepresentation` of
    /// `AppTransaction.shared`, `timestamp` Unix seconds now. Use the same
    /// three values in [`Self::cloud_grant_request`].
    pub fn cloud_grant_client_data(
        &self,
        device_verification_id: String,
        app_transaction_jws: String,
        timestamp: i64,
    ) -> Result<Vec<u8>, MobileError> {
        if device_verification_id.trim().is_empty() || app_transaction_jws.trim().is_empty() {
            return Err(invalid("device verification id and AppTransaction are needed"));
        }
        let key = self.device_signing_key()?.verifying_key().to_bytes();
        Ok(grant::client_data(
            &key,
            &app_transaction_jws,
            timestamp,
            device_verification_id.trim(),
        ))
    }

    /// The `POST` to the gate that asks for a grant. The app runs it and
    /// hands the answer to [`Self::cloud_grant_answer`]. `transactions` are
    /// the `jwsRepresentation`s of `Transaction.currentEntitlements`: a
    /// valid subscription among them makes the grant a subscription's.
    pub fn cloud_grant_request(
        &self,
        key_id: String,
        proof: AppAttestProof,
        app_transaction_jws: String,
        device_verification_id: String,
        timestamp: i64,
        transactions: Vec<String>,
    ) -> Result<CloudHttpRequest, MobileError> {
        if transactions.len() > grant::MAX_TRANSACTIONS {
            return Err(invalid("too many transactions"));
        }
        let (attestation, assertion) = match proof {
            AppAttestProof::Attestation { data } => (Some(STANDARD.encode(data)), None),
            AppAttestProof::Assertion { data } => (None, Some(STANDARD.encode(data))),
        };
        self.gate_post(
            CONNECT_GRANT,
            GrantRequest {
                key_id,
                attestation,
                assertion,
                app_transaction: app_transaction_jws,
                device_key: String::new(),
                timestamp,
                device_verification_id,
                transactions,
            },
        )
    }

    /// The `POST` that asks the gate to drop what it keeps for this
    /// installation (its App Attest keys and counters). Made over an
    /// assertion, like a grant request: take `cloud_grant_client_data` for
    /// the hash. The app runs it and hands the answer to
    /// [`Self::cloud_forget_answer`].
    pub fn cloud_forget_request(
        &self,
        key_id: String,
        assertion: Vec<u8>,
        app_transaction_jws: String,
        device_verification_id: String,
        timestamp: i64,
    ) -> Result<CloudHttpRequest, MobileError> {
        self.gate_post(
            CONNECT_GRANT_FORGET,
            GrantRequest {
                key_id,
                attestation: None,
                assertion: Some(STANDARD.encode(assertion)),
                app_transaction: app_transaction_jws,
                device_key: String::new(),
                timestamp,
                device_verification_id,
                transactions: Vec::new(),
            },
        )
    }

    /// Takes the gate's answer to [`Self::cloud_forget_request`]. A 2xx
    /// forgets the stored grant (see [`Self::cloud_forget_grant`]); any
    /// other answer is an error and leaves everything as it was.
    pub fn cloud_forget_answer(&self, status: u16, body: Vec<u8>) -> Result<(), MobileError> {
        if !(200..300).contains(&status) {
            return Err(MobileError::Http {
                status,
                message: crate::transfer::api_message(&body),
            });
        }
        self.cloud_forget_grant()
    }

    /// Takes the gate's answer to [`Self::cloud_grant_request`]: a 2xx
    /// carries the grant, which is checked against the pinned gate key and
    /// this device's key and stored in the secret store; any other answer
    /// is noted as the refusal [`Self::cloud_state`] reports. Returns the
    /// state after. An answer that says 2xx but holds no usable grant is an
    /// error.
    pub fn cloud_grant_answer(
        &self,
        status: u16,
        body: Vec<u8>,
        retry_after_s: Option<u64>,
    ) -> Result<CloudState, MobileError> {
        let r = self.lock();
        let now_s = (now_ms() / 1000) as i64;
        if (200..300).contains(&status) {
            let target = Self::cloud_target_in(&r)
                .ok_or_else(|| invalid("the cloud target is not set"))?;
            let resp: GrantResponse =
                serde_json::from_slice(&body).map_err(|e| MobileError::Http {
                    status,
                    message: format!("unexpected answer: {e}"),
                })?;
            let g = grant::verify(&resp.grant, &[gate_key(&target)?], now_s, 0)
                .map_err(|e| invalid(format!("the grant is not usable: {e}")))?;
            let ours = fingerprint_hex(&self.device_signing_key()?.verifying_key().to_bytes());
            if g.device_key != ours {
                return Err(invalid("the grant is for another device key"));
            }
            self.secrets
                .set(secrets::CLOUD_GRANT.into(), resp.grant.trim().as_bytes().to_vec())?;
            store::kv_set(conn(&r), KV_REFUSAL, None).map_err(storage)?;
            if g.class.is_paid() {
                self.restart_trial_waits(&r)?;
            }
        } else {
            Self::note_cloud_refusal(&r, status, retry_after_s);
        }
        Ok(self.cloud_status(&r, now_s)?.0)
    }

    /// Where the cloud stands now.
    pub fn cloud_state(&self) -> Result<CloudState, MobileError> {
        let r = self.lock();
        Ok(self.cloud_status(&r, (now_ms() / 1000) as i64)?.0)
    }

    /// Who computes for the stored grant (`groq`, `media`, ...), for the
    /// text the user reads before agreeing. `None` without a usable grant.
    pub fn cloud_processor(&self) -> Option<String> {
        let r = self.lock();
        let gate = gate_key(&Self::cloud_target_in(&r)?).ok()?;
        let now_s = (now_ms() / 1000) as i64;
        self.valid_grant(&gate, now_s).ok()??.1.processor.into()
    }

    /// The user agreed to the processor the stored grant names (after the
    /// app asked because [`CloudState::NeedsConsent`] said so, or with a
    /// purchase). Without a usable grant there is nothing to agree to, and
    /// `processor` must be the one the user was shown: when the grant names
    /// another by now, nothing is agreed to and the state stays as it was.
    pub fn cloud_consent_accept(&self, processor: String) -> Result<CloudState, MobileError> {
        let r = self.lock();
        let now_s = (now_ms() / 1000) as i64;
        let target = Self::cloud_target_in(&r).ok_or_else(|| invalid("the cloud target is not set"))?;
        let (_, g) = self
            .valid_grant(&gate_key(&target)?, now_s)?
            .ok_or_else(|| invalid("there is no grant to agree to"))?;
        if g.processor != processor {
            return Err(invalid("the grant names another processor than the one shown"));
        }
        store::kv_set(conn(&r), KV_CONSENT, Some(&g.processor)).map_err(storage)?;
        Ok(self.cloud_status(&r, now_s)?.0)
    }

    /// The short bucket tag for an error report or an anonymous log
    /// (`apple:1a2b3c4d`): finds a user again, proves nothing. `None`
    /// without a stored grant from the pinned gate. Never for display.
    pub fn cloud_support_label(&self) -> Option<String> {
        let target = Self::cloud_target_in(&self.lock())?;
        let gate = gate_key(&target).ok()?;
        let bytes = self.secrets.get(secrets::CLOUD_GRANT.into()).ok()??;
        let token = String::from_utf8(bytes).ok()?;
        // an ended grant still names its bucket: check it as of its issue
        let signed = grant::SignedGrant::from_token(&token).ok()?;
        let issued = serde_json::from_slice::<Grant>(&signed.grant_bytes)
            .ok()?
            .issued_at;
        grant::verify(&token, &[gate], issued, 0)
            .ok()
            .map(|g| g.bucket_id().label())
    }

    /// Forgets the stored grant and the last refusal (the switch stays).
    pub fn cloud_forget_grant(&self) -> Result<(), MobileError> {
        let r = self.lock();
        self.secrets.delete(secrets::CLOUD_GRANT.into())?;
        store::kv_set(conn(&r), KV_REFUSAL, None).map_err(storage)
    }
}
