//! The phone's transcription queue: stages, why an item waits, retry
//! timing, and the upload rules. Pure functions over [`QueueItem`]s; the
//! rows live in `m_queue` (see [`crate::store`]).

use nurvoice_net::route::Cause;
use nurvoice_proto::api::{Job, JobState};

use crate::types::{
    BlockReason, FailureOrigin, NetworkConditions, NetworkKind, QueueItem, QueueStage, UploadRules,
    Via, WaitReason,
};

/// First retry delay after a failed transfer; doubles per attempt.
pub const RETRY_BASE_MS: u64 = 15_000;
/// Longest retry delay.
pub const RETRY_MAX_MS: u64 = 30 * 60_000;

pub fn stage_str(s: QueueStage) -> &'static str {
    match s {
        QueueStage::Recorded => "recorded",
        QueueStage::Uploading => "uploading",
        QueueStage::Waiting => "waiting",
        QueueStage::Transcribing => "transcribing",
        QueueStage::Transcribed => "transcribed",
        QueueStage::Summarized => "summarized",
        QueueStage::Failed => "failed",
        QueueStage::Cancelled => "cancelled",
    }
}

pub fn parse_stage(s: &str) -> QueueStage {
    match s {
        "uploading" => QueueStage::Uploading,
        "waiting" => QueueStage::Waiting,
        "transcribing" => QueueStage::Transcribing,
        "transcribed" => QueueStage::Transcribed,
        "summarized" => QueueStage::Summarized,
        "failed" => QueueStage::Failed,
        "cancelled" => QueueStage::Cancelled,
        _ => QueueStage::Recorded,
    }
}

pub fn block_str(b: BlockReason) -> &'static str {
    match b {
        BlockReason::NotPaired => "not_paired",
        BlockReason::NoNetwork => "no_network",
        BlockReason::WaitingForWifi => "waiting_for_wifi",
        BlockReason::CellularLimit => "cellular_limit",
        BlockReason::LowPowerMode => "low_power_mode",
        BlockReason::NodeOffline => "node_offline",
        BlockReason::NodeBusy => "node_busy",
        BlockReason::TokenInvalid => "token_invalid",
        BlockReason::FingerprintMismatch => "fingerprint_mismatch",
        BlockReason::WrongNode => "wrong_node",
        BlockReason::RelayUnreachable => "relay_unreachable",
        BlockReason::ForegroundOnly => "foreground_only",
        BlockReason::CloudNeedsGrant => "cloud_needs_grant",
        BlockReason::CloudWaiting => "cloud_waiting",
        BlockReason::CloudRefused => "cloud_refused",
        BlockReason::CloudNeedsConsent => "cloud_needs_consent",
    }
}

pub fn parse_block(s: &str) -> Option<BlockReason> {
    Some(match s {
        "not_paired" => BlockReason::NotPaired,
        "no_network" => BlockReason::NoNetwork,
        "waiting_for_wifi" => BlockReason::WaitingForWifi,
        "cellular_limit" => BlockReason::CellularLimit,
        "low_power_mode" => BlockReason::LowPowerMode,
        "node_offline" => BlockReason::NodeOffline,
        "node_busy" => BlockReason::NodeBusy,
        "token_invalid" => BlockReason::TokenInvalid,
        "fingerprint_mismatch" => BlockReason::FingerprintMismatch,
        "wrong_node" => BlockReason::WrongNode,
        "relay_unreachable" => BlockReason::RelayUnreachable,
        "foreground_only" => BlockReason::ForegroundOnly,
        "cloud_needs_grant" => BlockReason::CloudNeedsGrant,
        "cloud_waiting" => BlockReason::CloudWaiting,
        "cloud_refused" => BlockReason::CloudRefused,
        "cloud_needs_consent" => BlockReason::CloudNeedsConsent,
        _ => return None,
    })
}

/// `error.param` of a cloud job that waits (the node's `WAIT_*` values).
pub fn parse_wait(param: &str) -> Option<WaitReason> {
    Some(match param {
        "trial_used" => WaitReason::TrialUsed,
        "monthly_limit" => WaitReason::MonthlyLimit,
        "daily_limit" => WaitReason::DailyLimit,
        "budget" => WaitReason::Budget,
        "processor_busy" => WaitReason::ProcessorBusy,
        _ => return None,
    })
}

pub fn wait_str(w: WaitReason) -> &'static str {
    match w {
        WaitReason::TrialUsed => "trial_used",
        WaitReason::MonthlyLimit => "monthly_limit",
        WaitReason::DailyLimit => "daily_limit",
        WaitReason::Budget => "budget",
        WaitReason::ProcessorBusy => "processor_busy",
    }
}

pub fn via_str(v: Via) -> &'static str {
    match v {
        Via::Direct => "direct",
        Via::Bridge => "bridge",
    }
}

pub fn parse_via(s: &str) -> Option<Via> {
    match s {
        "direct" => Some(Via::Direct),
        "bridge" => Some(Via::Bridge),
        _ => None,
    }
}

/// The block reason for a route failure.
pub fn block_for_cause(c: Cause) -> BlockReason {
    match c {
        Cause::NotConfigured => BlockReason::NotPaired,
        Cause::NoNetwork => BlockReason::NoNetwork,
        Cause::FingerprintMismatch => BlockReason::FingerprintMismatch,
        Cause::TokenInvalid => BlockReason::TokenInvalid,
        Cause::WrongNode => BlockReason::WrongNode,
        Cause::NodeBusy { .. } => BlockReason::NodeBusy,
        Cause::RelayUnreachable => BlockReason::RelayUnreachable,
        Cause::NodeOffline => BlockReason::NodeOffline,
    }
}

/// Whether a reason clears by itself (network back, node awake) or needs
/// the user (pair again).
pub fn needs_user(b: BlockReason) -> bool {
    matches!(
        b,
        BlockReason::NotPaired
            | BlockReason::TokenInvalid
            | BlockReason::FingerprintMismatch
            | BlockReason::WrongNode
            | BlockReason::CloudNeedsGrant
            | BlockReason::CloudRefused
            | BlockReason::CloudNeedsConsent
    )
}

/// A blob upload as a queue item, to weigh it by the upload rules.
pub fn blob_probe(size: u64) -> QueueItem {
    QueueItem {
        id: 0,
        job: String::new(),
        recording: String::new(),
        track: None,
        stage: QueueStage::Recorded,
        blocked: None,
        detail: None,
        urgent: false,
        size,
        sent: 0,
        position: None,
        progress: None,
        attempts: 0,
        via: None,
        node_confirmed: false,
        failure_origin: None,
        created_ms: 0,
        updated_ms: 0,
        retry_at_ms: None,
        origin: None,
        wait_reason: None,
    }
}

/// The upload rules applied to one item. Urgent items ignore Wi-Fi only,
/// the cellular limit and Low Power Mode, but not a missing network.
pub fn rule_block(
    item: &QueueItem,
    rules: &UploadRules,
    cond: &NetworkConditions,
) -> Option<BlockReason> {
    if cond.network == NetworkKind::None {
        return Some(BlockReason::NoNetwork);
    }
    if item.urgent {
        return None;
    }
    // Low Data Mode counts like cellular: the user asked to save data
    let metered = cond.network == NetworkKind::Cellular || cond.expensive || cond.constrained;
    if metered && rules.wifi_only {
        return Some(BlockReason::WaitingForWifi);
    }
    let left = item.size.saturating_sub(item.sent);
    if metered && rules.cellular_max_bytes > 0 && left > rules.cellular_max_bytes {
        return Some(BlockReason::CellularLimit);
    }
    if cond.low_power && rules.pause_in_low_power {
        return Some(BlockReason::LowPowerMode);
    }
    None
}

/// Items that still have to travel (nothing on the node yet).
pub fn needs_upload(s: QueueStage) -> bool {
    matches!(s, QueueStage::Recorded | QueueStage::Uploading)
}

/// Items the node holds and whose result is still to come.
pub fn awaiting_result(s: QueueStage) -> bool {
    matches!(s, QueueStage::Waiting | QueueStage::Transcribing)
}

pub fn is_open(s: QueueStage) -> bool {
    needs_upload(s) || awaiting_result(s)
}

/// Delay before attempt `attempts + 1`.
pub fn backoff_ms(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(16);
    (RETRY_BASE_MS << shift).min(RETRY_MAX_MS)
}

/// Order of uploads: urgent first, then oldest first.
pub fn upload_order(a: &QueueItem, b: &QueueItem) -> std::cmp::Ordering {
    b.urgent
        .cmp(&a.urgent)
        .then(a.created_ms.cmp(&b.created_ms))
        .then(a.id.cmp(&b.id))
}

/// Takes a job report from the node into the item: stage, position,
/// progress. Returns the stage the job maps to.
pub fn apply_job(item: &mut QueueItem, job: &Job) -> QueueStage {
    item.node_confirmed = true;
    item.failure_origin = (job.state == JobState::Failed).then_some(FailureOrigin::NodeJob);
    item.position = job.position;
    item.progress = job.progress;
    item.blocked = None;
    let stage = match job.state {
        JobState::Queued => QueueStage::Waiting,
        // The node owns the job before the GPU admits it.
        JobState::Running if job.gpu_wait_reason.is_some() => QueueStage::Waiting,
        JobState::Running if job.timeline.events().last().is_some_and(|s| {
            use nurvoice_proto::timeline::Reason;
            matches!(s.reason, Reason::WaitingGpu | Reason::Queued)
        }) => QueueStage::Waiting,
        JobState::Running => QueueStage::Transcribing,
        JobState::Done => QueueStage::Transcribed,
        JobState::Failed => QueueStage::Failed,
        JobState::Cancelled => QueueStage::Cancelled,
    };
    item.detail = if stage == QueueStage::Waiting {
        job.gpu_wait_reason.clone()
    } else {
        job.error.as_ref().map(|e| e.message.clone())
    };
    item.stage = stage;
    stage
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(size: u64, urgent: bool) -> QueueItem {
        QueueItem {
            id: 1,
            job: "j".into(),
            recording: "r".into(),
            track: None,
            stage: QueueStage::Recorded,
            blocked: None,
            detail: None,
            urgent,
            size,
            sent: 0,
            position: None,
            progress: None,
            attempts: 0,
            via: None,
            node_confirmed: false,
            failure_origin: None,
            created_ms: 0,
            updated_ms: 0,
            retry_at_ms: None,
            origin: None,
            wait_reason: None,
        }
    }

    #[test]
    fn the_wait_reasons_are_the_nodes_params() {
        use nurvoice_node::cloud as c;
        for (param, reason) in [
            (c::WAIT_TRIAL, WaitReason::TrialUsed),
            (c::WAIT_MONTHLY, WaitReason::MonthlyLimit),
            (c::WAIT_DAILY, WaitReason::DailyLimit),
            (c::WAIT_BUDGET, WaitReason::Budget),
            (c::WAIT_PROCESSOR, WaitReason::ProcessorBusy),
        ] {
            assert_eq!(parse_wait(param), Some(reason), "{param}");
            assert_eq!(wait_str(reason), param);
        }
        assert_eq!(parse_wait("other"), None);
    }

    fn cond(network: NetworkKind, low_power: bool) -> NetworkConditions {
        NetworkConditions {
            network,
            expensive: network == NetworkKind::Cellular,
            constrained: false,
            low_power,
        }
    }

    #[test]
    fn gpu_wait_is_not_transcription_and_clears_on_admission() {
        let mut it = item(100, false);
        let mut job: Job = serde_json::from_value(serde_json::json!({
            "id": nurvoice_proto::api::JobId::new(), "class": "own",
            "state": "running", "created_ms": 1,
            "gpu_wait_reason": "GPU busy: 72 % in the last 60 s"
        })).unwrap();
        assert_eq!(apply_job(&mut it, &job), QueueStage::Waiting);
        assert_eq!(it.detail, job.gpu_wait_reason);
        job.gpu_wait_reason = None;
        assert_eq!(apply_job(&mut it, &job), QueueStage::Transcribing);
        assert!(it.detail.is_none());
    }

    #[test]
    fn rules() {
        let r = UploadRules {
            wifi_only: false,
            cellular_max_bytes: 1000,
            pause_in_low_power: true,
            sync_audio: true,
        };
        assert_eq!(
            rule_block(&item(10, false), &r, &cond(NetworkKind::None, false)),
            Some(BlockReason::NoNetwork)
        );
        assert_eq!(
            rule_block(&item(10, false), &r, &cond(NetworkKind::Cellular, false)),
            None
        );
        assert_eq!(
            rule_block(&item(5000, false), &r, &cond(NetworkKind::Cellular, false)),
            Some(BlockReason::CellularLimit)
        );
        assert_eq!(
            rule_block(&item(5000, false), &r, &cond(NetworkKind::Wifi, false)),
            None
        );
        assert_eq!(
            rule_block(&item(5, false), &r, &cond(NetworkKind::Wifi, true)),
            Some(BlockReason::LowPowerMode)
        );
        let wifi_only = UploadRules {
            wifi_only: true,
            ..r.clone()
        };
        assert_eq!(
            rule_block(
                &item(5, false),
                &wifi_only,
                &cond(NetworkKind::Cellular, false)
            ),
            Some(BlockReason::WaitingForWifi)
        );
        // urgent overrides the rules, not the missing network
        assert_eq!(
            rule_block(
                &item(5000, true),
                &wifi_only,
                &cond(NetworkKind::Cellular, true)
            ),
            None
        );
        assert_eq!(
            rule_block(&item(5, true), &r, &cond(NetworkKind::None, false)),
            Some(BlockReason::NoNetwork)
        );
        // partly sent: only the rest counts against the limit
        let mut partly = item(5000, false);
        partly.sent = 4500;
        assert_eq!(
            rule_block(&partly, &r, &cond(NetworkKind::Cellular, false)),
            None
        );
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_ms(1), RETRY_BASE_MS);
        assert_eq!(backoff_ms(2), 2 * RETRY_BASE_MS);
        assert_eq!(backoff_ms(40), RETRY_MAX_MS);
    }

    #[test]
    fn text_forms_round_trip() {
        for s in [
            QueueStage::Recorded,
            QueueStage::Uploading,
            QueueStage::Waiting,
            QueueStage::Transcribing,
            QueueStage::Transcribed,
            QueueStage::Summarized,
            QueueStage::Failed,
            QueueStage::Cancelled,
        ] {
            assert_eq!(parse_stage(stage_str(s)), s);
        }
        for b in [
            BlockReason::NotPaired,
            BlockReason::NoNetwork,
            BlockReason::WaitingForWifi,
            BlockReason::CellularLimit,
            BlockReason::LowPowerMode,
            BlockReason::NodeOffline,
            BlockReason::NodeBusy,
            BlockReason::TokenInvalid,
            BlockReason::FingerprintMismatch,
            BlockReason::WrongNode,
            BlockReason::RelayUnreachable,
            BlockReason::ForegroundOnly,
        ] {
            assert_eq!(parse_block(block_str(b)), Some(b));
        }
    }
}
