//! The cloud entrance: a request that carries a grant instead of a token.
//!
//! A grant is signed by the gate in NurVoice Connect (`nurvoice_proto::grant`)
//! for one device key. This node checks it without asking anyone: the
//! signature against its pinned gate keys, the expiry, its own cut-off
//! (`not_before`) and its blocklist. Limits are this node's, not the
//! grant's, so a change takes effect at once.
//!
//! A valid grant makes a foreign [`ClientInfo`], like a tester: no archive,
//! no sync, the lowest class. Two things are told apart:
//!
//! - the owner of a job is the *device key* (`id`): only the device that
//!   submitted a job sees, waits for or cancels it;
//! - allowances (audio per day, jobs at once) are counted per *bucket*
//!   ([`ClientInfo::quota_key`]), so a second device of the same Apple
//!   account shares them, and the same identifier under another anchor kind
//!   is another bucket.
//!
//! The grant is bound to its device key in one of two ways. Over iroh the
//! transport proves the key (the connection's endpoint id must be the
//! grant's `device_key`). Anywhere else the request must be signed by the
//! device key: [`HEADER_DEVICE_TIME`] and [`HEADER_DEVICE_SIG`] over
//! `nurvoice_proto::grant::request_message`, valid for five minutes. The
//! body is not hashed (it streams in after the check), so the signature
//! binds method, target, declared length, time and grant, not the bytes.
//! Over the bridge the upload header (version 3) is signed instead, see
//! `nurvoice_bridge::CloudProof`.

use std::time::Duration;

use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::grant::{
    self, AnchorKind, BucketId, DEVICE_SIG_WINDOW_S, Grant, GrantClass, GrantError, VerifyingKey,
};

use crate::auth::{ClientInfo, ClientLimits};

pub use nurvoice_proto::grant::{HEADER_DEVICE_SIG, HEADER_DEVICE_TIME};

/// What an allowance of one class lets a bucket do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassLimit {
    /// Audio per bucket and day (UTC), in seconds.
    pub secs_per_day: u64,
    /// Jobs queued or running at once per bucket.
    pub active_jobs: usize,
}

/// How a node treats grants.
#[derive(Clone, Debug)]
pub struct CloudConfig {
    /// The gate's public keys this node trusts (several during a rotation).
    pub gate_keys: Vec<VerifyingKey>,
    /// Grants issued before this (Unix seconds) are void; 0: none.
    pub not_before: i64,
    /// Buckets that get nothing: anchor kind and a lower-case hex prefix of
    /// the bucket.
    pub blocked: Vec<(AnchorKind, String)>,
    pub beta: ClassLimit,
    pub review: ClassLimit,
    pub trial: ClassLimit,
    /// Audio per day (UTC) across all free classes together; `None`: no
    /// global budget. When it is used up, free jobs wait for the next day.
    pub free_secs_per_day: Option<u64>,
    /// Largest upload of a cloud client.
    pub max_upload_bytes: usize,
    /// A finished job is forgotten this long after its end.
    pub keep_finished: Duration,
}

impl CloudConfig {
    /// The defaults: beta and trial like a tester (60 min a day, 2 jobs at
    /// once), review small (10 min), no global budget.
    pub fn new(gate_keys: Vec<VerifyingKey>) -> Self {
        let tester = ClassLimit {
            secs_per_day: 60 * 60,
            active_jobs: 2,
        };
        CloudConfig {
            gate_keys,
            not_before: 0,
            blocked: Vec::new(),
            beta: tester,
            review: ClassLimit {
                secs_per_day: 10 * 60,
                ..tester
            },
            trial: tester,
            free_secs_per_day: None,
            max_upload_bytes: 50 << 20,
            keep_finished: Duration::from_secs(900),
        }
    }
}

/// What a client holds besides its device key: the bucket it draws on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudTag {
    pub bucket: BucketId,
    pub class: GrantClass,
}

/// The key under which the global free budget is counted in the ledger. It
/// cannot be a bucket's key: those start with `cloud/` and an anchor.
pub const FREE_POOL_KEY: &str = "cloud-free-pool";

/// The cloud entrance of one node.
#[derive(Clone, Debug)]
pub struct Cloud {
    cfg: CloudConfig,
}

/// How the grant's device key was proven for one HTTP request.
#[derive(Clone, Copy, Debug)]
pub struct Presented<'a> {
    /// The transport's key (an iroh connection), if there is one.
    pub transport_key: Option<[u8; 32]>,
    pub method: &'a str,
    /// Path and query as received.
    pub target: &'a str,
    pub content_length: u64,
    /// [`HEADER_DEVICE_TIME`], parsed.
    pub time: Option<i64>,
    /// [`HEADER_DEVICE_SIG`], parsed.
    pub sig: Option<[u8; 64]>,
}

fn unauthorized(msg: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::InvalidToken, msg)
}

impl Cloud {
    pub fn new(cfg: CloudConfig) -> Self {
        Cloud { cfg }
    }

    pub fn config(&self) -> &CloudConfig {
        &self.cfg
    }

    /// What a bucket of `class` may use, `None` for a class this node does
    /// not serve (the paid ones).
    pub fn limit(&self, class: GrantClass) -> Option<ClassLimit> {
        match class {
            GrantClass::Beta => Some(self.cfg.beta),
            GrantClass::Review => Some(self.cfg.review),
            GrantClass::Trial => Some(self.cfg.trial),
            GrantClass::Subscription | GrantClass::Pack => None,
        }
    }

    /// Free classes count against the global budget.
    pub fn is_free(class: GrantClass) -> bool {
        matches!(
            class,
            GrantClass::Beta | GrantClass::Review | GrantClass::Trial
        )
    }

    /// The signature, expiry and cut-off of a grant, then this node's
    /// blocklist and the classes it serves. Says nothing about whose it is:
    /// see [`Self::admit`].
    pub fn check(&self, token: &str, now: i64) -> Result<Grant, ApiError> {
        let g = grant::verify(token, &self.cfg.gate_keys, now, self.cfg.not_before).map_err(
            |e| match e {
                GrantError::Expired => unauthorized("the grant has expired; ask for a new one"),
                GrantError::BeforeNotBefore => {
                    unauthorized("the grant was issued before this node's cut-off; ask for a new one")
                }
                e => unauthorized(e.to_string()),
            },
        )?;
        let id = g.bucket_id();
        if self
            .cfg
            .blocked
            .iter()
            .any(|(a, prefix)| *a == id.anchor && id.bucket.starts_with(prefix.as_str()))
        {
            log::info!("cloud: bucket {} is blocked", id.label());
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "this allowance is blocked on this node",
            ));
        }
        if self.limit(g.class).is_none() {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "this node does not serve this kind of allowance",
            ));
        }
        Ok(g)
    }

    /// A grant presented with an HTTP request: [`Self::check`] and the
    /// binding to the device key.
    pub fn admit(&self, token: &str, how: &Presented<'_>, now: i64) -> Result<ClientInfo, ApiError> {
        let g = self.check(token, now)?;
        let device = g.device_key_bytes().expect("verify checked the device key");
        match how.transport_key {
            Some(t) if t == device => {}
            Some(_) => return Err(unauthorized("the grant is for another device key")),
            None => {
                let (Some(time), Some(sig)) = (how.time, how.sig) else {
                    return Err(unauthorized(format!(
                        "without an iroh connection the request must carry {HEADER_DEVICE_TIME} and {HEADER_DEVICE_SIG}"
                    )));
                };
                if (time - now).abs() > DEVICE_SIG_WINDOW_S {
                    return Err(unauthorized("the request's time is too far from this node's clock"));
                }
                let msg = grant::request_message(how.method, how.target, how.content_length, time, token);
                if !grant::verify_message(&device, &msg, &sig) {
                    return Err(unauthorized("the request is not signed by the grant's device key"));
                }
            }
        }
        Ok(self.client(&g))
    }

    /// The client a verified grant stands for. Public for the bridge, which
    /// proves the key by a signed upload header instead.
    pub fn client(&self, g: &Grant) -> ClientInfo {
        let l = self.limit(g.class).expect("check refuses classes without limits");
        ClientInfo {
            id: format!("cloud:{}", g.device_key),
            own: false,
            device: None,
            push: Vec::new(),
            archive: false,
            register_push: false,
            limits: ClientLimits {
                max_active_jobs: Some(l.active_jobs),
                max_upload_bytes: Some(self.cfg.max_upload_bytes),
                max_audio_secs_per_day: Some(l.secs_per_day),
                keep_finished: Some(self.cfg.keep_finished),
                no_urgent: true,
            },
            cloud: Some(CloudTag {
                bucket: g.bucket_id(),
                class: g.class,
            }),
        }
    }

    /// The device key of a client made by [`Self::client`], for logs that
    /// must not carry it whole.
    pub fn short_device(id: &str) -> String {
        id.strip_prefix("cloud:")
            .map_or_else(|| id.to_string(), |k| k.chars().take(8).collect())
    }
}

/// A gate key from its 64 hex digits.
pub fn parse_gate_key(hex: &str) -> Option<VerifyingKey> {
    VerifyingKey::from_bytes(&nurvoice_proto::pairing::parse_hex32(hex.trim())?).ok()
}

/// A blocklist entry `anchor:bucket-prefix` (at least 8 hex digits), as the
/// logs print a bucket's label.
pub fn parse_blocked(s: &str) -> Option<(AnchorKind, String)> {
    let (anchor, rest) = s.trim().split_once(':')?;
    let anchor = AnchorKind::parse(anchor)?;
    let rest = rest.to_ascii_lowercase();
    (rest.len() >= 8 && rest.len() <= 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some((anchor, rest))
}

/// Unix seconds now.
pub fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The name of a bucket in the ledger of audio used per day, which is a
/// file on disk: the short log label plus the first 16 hex digits of the
/// SHA-256 of the whole bucket id. Counting stays unique per bucket and
/// anchor, but the file holds no bucket a gate's records could be matched
/// with.
pub fn quota_key(bucket: &BucketId) -> String {
    let h = nurvoice_proto::sync::BlobHash::of(bucket.to_string().as_bytes()).to_string();
    format!("cloud/{}-{}", bucket.label(), &h[..16])
}
