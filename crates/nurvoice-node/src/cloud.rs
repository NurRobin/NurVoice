//! The cloud entrance: a request that carries a grant instead of a token.
//!
//! A grant is signed by the gate in NurVoice Connect (`nurvoice_proto::grant`)
//! for one device key. This node checks it without asking anyone: the
//! signature against its pinned gate keys, the expiry, its own cut-off
//! (`not_before`) and its blocklist. Limits are this node's, not the
//! grant's, so a change takes effect at once.
//!
//! A valid grant makes a foreign [`ClientInfo`], like a tester: no archive,
//! no sync, the lowest class. The grant names who computes
//! ([`Grant::processor`]); a node serves only grants for its own
//! processor ([`CloudConfig::processor`]), so a grant for `groq` never runs
//! on `media` and the other way round.
//!
//! What each class may use, counted at this node only:
//!
//! | class | allowance | counts into the free budget |
//! |---|---|---|
//! | beta, review | per day | yes |
//! | trial (the free sample) | once, for good | yes |
//! | subscription | per calendar month | no: never behind the free budget |
//!
//! A job beyond its allowance waits (`429`, `Retry-After`; a bridge upload
//! stays in its mailbox) and is not charged; the used-up sample says so
//! with [`WAIT_TRIAL`] and waits until a grant of class subscription comes.
//! The ledger holds only the bucket's keyed name and milliseconds (see
//! [`crate::usage`]); a day or month row ends with its period, the used-up
//! sample is kept on purpose: it is what stops a new install from being a
//! new sample. So the node has nothing to delete when a user asks the gate
//! to forget their data. Two things are told apart:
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
pub use crate::usage::Period;

pub use nurvoice_proto::grant::{HEADER_DEVICE_SIG, HEADER_DEVICE_TIME};

/// `param` of the error of a deferred cloud job: the bucket's own day is used up.
pub const WAIT_DAILY: &str = "daily_limit";
/// `param` of the error of a deferred cloud job: the free capacity of the whole cloud is.
pub const WAIT_BUDGET: &str = "budget";
/// `param`: the bucket's month is used up; the job runs when the next month starts.
pub const WAIT_MONTHLY: &str = "monthly_limit";
/// `param`: the free sample is used up; the job waits until a subscription is active.
pub const WAIT_TRIAL: &str = "trial_used";
/// `param` of the error of a job that waits for the processor (it was busy,
/// failed or too slow): not charged, tried again after `retry_after_s`.
pub const WAIT_PROCESSOR: &str = "processor_busy";

/// What an allowance of one class lets a bucket do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassLimit {
    /// Audio per bucket and [`Self::period`], in seconds.
    pub secs: u64,
    pub period: Period,
    /// Jobs queued or running at once per bucket.
    pub active_jobs: usize,
}

impl ClassLimit {
    pub fn per_day(secs: u64, active_jobs: usize) -> Self {
        Self { secs, period: Period::Day, active_jobs }
    }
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
    /// The free sample: once, for good ([`Period::Total`]).
    pub trial: ClassLimit,
    /// A subscription: per calendar month ([`Period::Month`]).
    pub subscription: ClassLimit,
    /// Who this node is, matched against [`Grant::processor`]: a grant for
    /// another processor is refused with 403.
    pub processor: String,
    /// The node computes at an outside processor (`[processor]`), not on
    /// its own machine. Paid grants (subscription, pack) are served only
    /// then, and never as `media`: a purchase does not run on the free
    /// machine.
    pub external_processor: bool,
    /// What the processor bills at least per request, in seconds; a
    /// shorter job counts as this long against the allowance.
    pub min_billed_secs: u64,
    /// Audio per day (UTC) across all free classes together; `None`: no
    /// global budget. When it is used up, free jobs wait for the next day.
    pub free_secs_per_day: Option<u64>,
    /// Secret of the HMAC that names buckets in the ledger of audio used
    /// per day ([`quota_key`]); the server keeps it in a file in its data
    /// directory ([`load_or_create_quota_secret`]).
    pub quota_secret: [u8; 32],
    /// Largest upload of a cloud client.
    pub max_upload_bytes: usize,
    /// A finished job is forgotten this long after its end.
    pub keep_finished: Duration,
}

impl CloudConfig {
    /// The defaults: beta like a tester (60 min a day, 2 jobs at once),
    /// review small (10 min a day), the free sample 60 min once, a
    /// subscription 15 h a month, no global budget, processor `media`
    /// without a minimum billing.
    pub fn new(gate_keys: Vec<VerifyingKey>) -> Self {
        let tester = ClassLimit::per_day(60 * 60, 2);
        CloudConfig {
            gate_keys,
            not_before: 0,
            blocked: Vec::new(),
            beta: tester,
            review: ClassLimit {
                secs: 10 * 60,
                ..tester
            },
            trial: ClassLimit { period: Period::Total, ..tester },
            subscription: ClassLimit { secs: 15 * 3600, period: Period::Month, ..tester },
            processor: "media".into(),
            external_processor: false,
            min_billed_secs: 0,
            free_secs_per_day: None,
            quota_secret: [0; 32],
            max_upload_bytes: 50 << 20,
            keep_finished: Duration::from_secs(900),
        }
    }
}

/// Why [`Cloud::check_grant`] refused a grant.
#[derive(Clone, Debug)]
pub enum Refusal {
    /// A grant of a trusted gate that this node does not honour now: the
    /// app is told (401 for an expired or too old grant, 403 for a blocked
    /// bucket or a class this node does not serve).
    Told(ApiError),
    /// Not a grant of a trusted gate (forged, damaged): nothing to tell.
    Invalid(ApiError),
}

impl Refusal {
    pub fn into_error(self) -> ApiError {
        match self {
            Refusal::Told(e) | Refusal::Invalid(e) => e,
        }
    }
}

/// What a client holds besides its device key: the bucket it draws on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudTag {
    pub bucket: BucketId,
    pub class: GrantClass,
    /// The bucket's name in the usage ledger ([`quota_key_in`]).
    pub quota: std::sync::Arc<str>,
    /// What the class's allowance counts over.
    pub period: Period,
    /// See [`CloudConfig::min_billed_secs`] (a small number: this tag is
    /// copied into every client, so it stays small).
    pub min_billed_secs: u32,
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
    /// not serve (the minute pack: there is no balance book here yet).
    pub fn limit(&self, class: GrantClass) -> Option<ClassLimit> {
        match class {
            GrantClass::Beta => Some(self.cfg.beta),
            GrantClass::Review => Some(self.cfg.review),
            GrantClass::Trial => Some(self.cfg.trial),
            GrantClass::Subscription => Some(self.cfg.subscription),
            GrantClass::Pack => None,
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
        self.check_grant(token, now).map_err(Refusal::into_error)
    }

    /// The grant of `token` if a trusted gate signed it at some time,
    /// whatever else is wrong with it now (expired, before the cut-off ...).
    pub fn genuine_grant(&self, token: &str) -> Option<Grant> {
        let signed = grant::SignedGrant::from_token(token).ok()?;
        let at = serde_json::from_slice::<Grant>(&signed.grant_bytes).ok()?.issued_at;
        grant::verify(token, &self.cfg.gate_keys, at, 0).ok()
    }

    /// [`Self::check`], telling a grant the gate signed but this node
    /// refuses now (expired, before the cut-off, blocked, class not served:
    /// the app can be told) from one that is no grant of a trusted gate.
    pub fn check_grant(&self, token: &str, now: i64) -> Result<Grant, Refusal> {
        let genuine = self.genuine_grant(token).is_some();
        let tell = |e: ApiError| if genuine { Refusal::Told(e) } else { Refusal::Invalid(e) };
        let g = grant::verify(token, &self.cfg.gate_keys, now, self.cfg.not_before).map_err(
            |e| tell(match e {
                GrantError::Expired => unauthorized("the grant has expired; ask for a new one"),
                GrantError::BeforeNotBefore => {
                    unauthorized("the grant was issued before this node's cut-off; ask for a new one")
                }
                e => unauthorized(e.to_string()),
            }),
        )?;
        let id = g.bucket_id();
        if self
            .cfg
            .blocked
            .iter()
            .any(|(a, prefix)| *a == id.anchor && id.bucket.starts_with(prefix.as_str()))
        {
            log::info!("cloud: bucket {} is blocked", id.label());
            return Err(Refusal::Told(ApiError::new(
                ErrorCode::Forbidden,
                "this allowance is blocked on this node",
            )));
        }
        if g.processor != self.cfg.processor {
            log::info!(
                "cloud: grant of {} is for processor {:?}, this node is {:?}",
                id.label(),
                g.processor,
                self.cfg.processor
            );
            return Err(Refusal::Told(ApiError::new(
                ErrorCode::Forbidden,
                "this grant is for another processor",
            )));
        }
        if g.class.is_paid() && (!self.cfg.external_processor || self.cfg.processor == "media") {
            log::warn!("cloud: a paid grant of {} reached a node that computes on its own machine", id.label());
            return Err(Refusal::Told(ApiError::new(
                ErrorCode::Forbidden,
                "this node does not serve this kind of allowance",
            )));
        }
        if self.limit(g.class).is_none() {
            return Err(Refusal::Told(ApiError::new(
                ErrorCode::Forbidden,
                "this node does not serve this kind of allowance",
            )));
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
            kind: crate::auth::PairKind::App,
            push: Vec::new(),
            archive: false,
            register_push: false,
            limits: ClientLimits {
                max_active_jobs: Some(l.active_jobs),
                max_upload_bytes: Some(self.cfg.max_upload_bytes),
                max_audio_secs_per_day: Some(l.secs),
                audio_period: l.period,
                keep_finished: Some(self.cfg.keep_finished),
                no_urgent: true,
            },
            cloud: Some(CloudTag {
                quota: quota_key_in(&self.cfg.quota_secret, &g.bucket_id(), l.period).into(),
                bucket: g.bucket_id(),
                class: g.class,
                period: l.period,
                min_billed_secs: u32::try_from(self.cfg.min_billed_secs).unwrap_or(u32::MAX),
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
/// file on disk: the short log label plus the first 16 hex digits of
/// `HMAC-SHA256(secret, bucket id)`. Counting stays unique per bucket and
/// anchor, but the file holds no bucket that the gate's records, or anyone
/// without this node's secret, could be matched with (a plain hash of the
/// bucket id could be tested against guesses or a leaked bucket list).
pub fn quota_key(secret: &[u8; 32], bucket: &BucketId) -> String {
    quota_key_in(secret, bucket, Period::Day)
}

/// [`quota_key`] of the allowance that counts over `period`: a bucket's day,
/// month and total are different rows.
pub fn quota_key_in(secret: &[u8; 32], bucket: &BucketId, period: Period) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let tag = ring::hmac::sign(&key, bucket.to_string().as_bytes());
    let hex: String = tag.as_ref().iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("cloud/{}-{hex}{}", bucket.label(), period.key_suffix())
}

/// Reads the node's 32-byte quota secret from `path`, or creates it there
/// (owner-only) on the first start.
#[cfg(feature = "net")]
pub fn load_or_create_quota_secret(path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    use ring::rand::SecureRandom;
    match std::fs::read(path) {
        Ok(b) => b.try_into().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: must be exactly 32 bytes", path.display()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut secret = [0u8; 32];
            ring::rand::SystemRandom::new()
                .fill(&mut secret)
                .map_err(|_| std::io::Error::other("system random failed"))?;
            nurvoice_net::keys::write_private(path, &secret)?;
            Ok(secret)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quota_key_is_keyed_and_stable() {
        let b = BucketId::new(AnchorKind::Apple, "ab".repeat(32));
        let plain = nurvoice_proto::sync::BlobHash::of(b.to_string().as_bytes()).to_string();
        let k = quota_key(&[1; 32], &b);
        assert_eq!(k, quota_key(&[1; 32], &b));
        assert_ne!(k, quota_key(&[2; 32], &b));
        assert!(k.starts_with("cloud/apple:abababab-"), "{k}");
        assert!(!k.contains(&plain[..16]), "not the bare SHA-256");
        let other = BucketId::new(AnchorKind::Google, "ab".repeat(32));
        assert_ne!(k, quota_key(&[1; 32], &other));
    }

    /// A purchase is never served on the free machine or by a node that
    /// transcribes locally; only an outside processor takes it.
    #[test]
    fn paid_grants_run_only_at_an_outside_processor_never_as_media() {
        use nurvoice_proto::grant::{GRANT_VERSION, SigningKey};
        let gate = SigningKey::from_bytes(&[9; 32]);
        let now = 1_000_000;
        let token = |class: GrantClass, processor: &str| {
            Grant {
                v: GRANT_VERSION,
                anchor: AnchorKind::Apple,
                bucket: "ab".repeat(32),
                class,
                processor: processor.into(),
                device_key: "cd".repeat(32),
                issued_at: now - 10,
                expires_at: now + 3600,
                receipt_hash: None,
            }
            .sign(&gate)
            .to_token()
        };
        let node = |processor: &str, external: bool| {
            let mut c = CloudConfig::new(vec![gate.verifying_key()]);
            c.processor = processor.into();
            c.external_processor = external;
            Cloud::new(c)
        };
        for class in [GrantClass::Subscription, GrantClass::Pack] {
            // the free machine, a local node under another name, an outside one named media
            for (name, external) in [("media", false), ("groq", false), ("media", true)] {
                let r = node(name, external).check_grant(&token(class, name), now);
                assert!(matches!(r, Err(Refusal::Told(_))), "{class:?} at {name} external={external}");
            }
        }
        let ok = node("groq", true);
        assert!(ok.check_grant(&token(GrantClass::Subscription, "groq"), now).is_ok());
        // free grants keep running on the free machine
        assert!(node("media", false).check_grant(&token(GrantClass::Beta, "media"), now).is_ok());
    }

    #[cfg(feature = "net")]
    #[test]
    fn the_quota_secret_is_created_once_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cloud-quota.secret");
        let a = load_or_create_quota_secret(&path).unwrap();
        assert_eq!(a, load_or_create_quota_secret(&path).unwrap());
        assert_ne!(a, [0; 32]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        std::fs::write(&path, b"short").unwrap();
        assert!(load_or_create_quota_secret(&path).is_err());
    }
}
