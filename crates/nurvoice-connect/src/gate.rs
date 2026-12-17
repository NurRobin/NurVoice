//! The gate ("Pförtner"): turns proof of a genuine app on a real Apple
//! device into a signed grant (see `nurvoice_proto::grant`).
//!
//! A request carries the App Attest key id, an attestation (the first time
//! the key is seen) or an assertion, the signed AppTransaction, the
//! device's Ed25519 key, a timestamp and the device verification id.
//! App Attest signs over `SHA-256(client_data(device_key,
//! SHA-256(AppTransaction), timestamp, device_verification_id))`, so the
//! device key, the exact receipt, the time and the id are inside the signed
//! data: a receipt copied from another phone, or a swapped device key, makes
//! the signature fail. On a first attestation the receipt's
//! `deviceVerification` must also match the device verification id (Apple's
//! SHA-384 formula, see `AppTransaction::is_for_device`), so someone who
//! only holds a stranger's receipt cannot attest a key into that bucket. A replay is stopped by the strictly increasing
//! assertion counter, the 24 h window bounds how long an attestation can be
//! presented again.
//!
//! The bucket is `HMAC-SHA256(secret, appTransactionId)`: stable for one
//! Apple account and app, useless without the secret. Connect remembers up
//! to five attested keys per bucket and their counters; a bucket adds at
//! most three new keys per 24 h, further ones get a 429. The gate holds no
//! quantities of audio; those limits live at the node that checks the grant.
//! It does keep a small ledger of what each bucket and client address holds
//! in the cloud mailbox, so one allowance cannot fill it.
//!
//! Errors are 400, 401, 403 and 429 only (a closed error code enum in the
//! apps): 400 for a request that is malformed or too old, 401 when a proof
//! does not hold (also an assertion of an unknown key, after which the app
//! attests a fresh key; the message says "unknown key", and an assertion by a
//! key of another bucket gets the same), 403 for a blocked bucket, a foreign bundle or a key
//! of another bucket in an attestation. Buckets appear in logs only as their short label.

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nurvoice_proto::api::ErrorCode;
use nurvoice_proto::grant::{
    self,
    AnchorKind, BucketId, GRANT_VERSION, GateKey, Grant, GrantClass, GrantRequest, GrantResponse,
    SigningKey, VerifyingKey, client_data,
};
use nurvoice_proto::pairing::{fingerprint_hex, parse_hex32};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

use crate::apptxn::{AppTransactionVerifier, Environment};
use crate::attest::{AppAttest, sha256};
use crate::config::{Config, GateConfig, parse_blocked};
use crate::http::{Failure, HttpResult};
use crate::limit::{IpKey, RateLimiter};
use crate::store::{AddKey, CloudLimits, CloudReserve, Store};

/// The least an object counts against its address in the cloud mailbox,
/// like the bridge's own share.
const CLOUD_MIN_CHARGE: u64 = 256 * 1024;

/// Attest keys remembered per bucket; a sixth takes the place of the least
/// recently used one, within [`MAX_NEW_KEYS_PER_DAY`].
pub const MAX_KEYS_PER_BUCKET: usize = 5;
/// New attest keys one bucket may add per 24 h; more is a 429.
pub const MAX_NEW_KEYS_PER_DAY: usize = 3;
/// How far a request's timestamp may be from the gate's clock.
pub const TIMESTAMP_WINDOW_S: i64 = 24 * 3600;

pub struct Gate {
    signing: SigningKey,
    secret: hmac::Key,
    attest: AppAttest,
    txn: AppTransactionVerifier,
    store: Store,
    bundle_id: String,
    processor: String,
    sandbox_class: GrantClass,
    production_class: GrantClass,
    /// (anchor, lower-case bucket prefix)
    blocked: Vec<(AnchorKind, String)>,
    not_before: Option<i64>,
    /// The mailbox that takes uploads only with this gate's grant.
    cloud_mailbox: Option<String>,
    ttl_s: i64,
    /// What one bucket and one address may hold in the cloud mailbox.
    cloud_limits: CloudLimits,
    /// How long the cloud mailbox ledger keeps a record (the bridge TTL).
    ledger_ttl_s: i64,
    /// Per client address, on top of the general limit.
    pub limiter: RateLimiter<IpKey>,
    /// New buckets per client address and day.
    new_buckets: RateLimiter<IpKey>,
}

/// The ledger record of an upload that was let through, to give back when
/// the bridge refuses it.
pub struct CloudTicket {
    object: String,
    /// The ledger nonce of the record this request created; none for a retry.
    nonce: Option<String>,
    /// What the record is made of, to write it anew if it is gone by the
    /// time the bridge has stored the upload.
    bucket: BucketId,
    ip_tag: String,
    size: u64,
}

/// How long an upload of the largest allowed object may run in the bridge:
/// grace period, time at the minimum rate, one idle period. Without a
/// minimum rate nothing bounds it but the record's lifetime.
fn pending_secs(b: &crate::config::BridgeConfig, bucket_bytes: u64, ttl_s: i64) -> i64 {
    if b.min_upload_bytes_per_second == 0 {
        return ttl_s;
    }
    let s = b
        .upload_grace_secs
        .saturating_add(bucket_bytes / b.min_upload_bytes_per_second)
        .saturating_add(crate::bridge::UPLOAD_IDLE.as_secs());
    i64::try_from(s).unwrap_or(i64::MAX)
}

fn fail(code: ErrorCode, msg: &str) -> Failure {
    Failure::new(code, msg)
}

pub fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Reads 32 random bytes from `path`. A missing file is created (`0600`)
/// only when `may_create`; otherwise it is a lost key and an error.
fn load_or_create_secret(path: &Path, may_create: bool) -> anyhow::Result<[u8; 32]> {
    use std::io::Write;
    match std::fs::read(path) {
        Ok(b) => b
            .try_into()
            .map_err(|_| anyhow::anyhow!("{}: must be exactly 32 bytes", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(
                may_create,
                "{} is missing, but the gate has attested keys stored: a lost key would invalidate every grant and bucket. Restore the file from backup (or remove the gate_keys table's rows on purpose) and start again",
                path.display()
            );
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut secret = [0u8; 32];
            SystemRandom::new()
                .fill(&mut secret)
                .map_err(|_| anyhow::anyhow!("system random failed"))?;
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            let mut f = o.open(path)?;
            f.write_all(&secret)?;
            f.sync_all()?;
            Ok(secret)
        }
        Err(e) => Err(e.into()),
    }
}

/// What a transaction from `env` is worth. A sandbox or Xcode purchase is
/// free and proves nothing, so it never counts as paid, whatever the
/// configuration says; neither does a production transaction while no
/// purchase is checked at all.
pub fn resolve_class(env: Environment, sandbox: GrantClass, production: GrantClass) -> GrantClass {
    match env {
        Environment::Sandbox if sandbox.is_paid() => GrantClass::Review,
        Environment::Sandbox => sandbox,
        Environment::Production if production.is_paid() => GrantClass::Trial,
        Environment::Production => production,
    }
}

impl Gate {
    /// Builds the gate from the configuration: loads or creates its keys,
    /// opens the database and trusts Apple's roots (or the configured
    /// App Attest root).
    pub fn open(cfg: &Config, g: &GateConfig) -> anyhow::Result<Self> {
        let app_id = g
            .app_id(&cfg.attest)
            .ok_or_else(|| anyhow::anyhow!("gate: no app id"))?;
        let bundle = g
            .bundle(&cfg.attest)
            .ok_or_else(|| anyhow::anyhow!("gate: no bundle id"))?;
        let ids = [app_id];
        let attest = match &cfg.attest.root_ca_path {
            Some(p) => AppAttest::new(&std::fs::read(p)?, &ids, cfg.attest.allow_development)?,
            None => AppAttest::apple(&ids, cfg.attest.allow_development)?,
        };
        let store = Store::open(&cfg.db_path())?;
        // a first start has no keys yet; later on a missing file is a loss
        let may_create = !store.gate_has_keys()?;
        let mut gate = Self::new(
            g,
            &bundle,
            load_or_create_secret(&cfg.gate_key_path(g), may_create)?,
            load_or_create_secret(&cfg.gate_secret_path(g), may_create)?,
            attest,
            AppTransactionVerifier::apple()?,
            store,
            cfg.limits.max_tracked,
        )?;
        gate.ledger_ttl_s = i64::try_from(cfg.bridge.ttl_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
        gate.cloud_limits.pending_s = pending_secs(&cfg.bridge, g.cloud_bucket_max_bytes, gate.ledger_ttl_s);
        Ok(gate)
    }

    /// The parts given from outside, so tests can bring their own roots.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        g: &GateConfig,
        bundle_id: &str,
        signing_key: [u8; 32],
        hmac_secret: [u8; 32],
        attest: AppAttest,
        txn: AppTransactionVerifier,
        store: Store,
        max_tracked: usize,
    ) -> anyhow::Result<Self> {
        let blocked = g
            .blocked_buckets
            .iter()
            .map(|b| parse_blocked(b).ok_or_else(|| anyhow::anyhow!("bad blocked bucket {b:?}")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            signing: SigningKey::from_bytes(&signing_key),
            secret: hmac::Key::new(hmac::HMAC_SHA256, &hmac_secret),
            attest,
            txn,
            store,
            bundle_id: bundle_id.to_string(),
            processor: g.processor.clone(),
            sandbox_class: g.sandbox_class,
            production_class: g.production_class,
            blocked,
            not_before: g.not_before,
            cloud_mailbox: g.cloud_mailbox.clone(),
            ttl_s: i64::from(g.grant_ttl_days) * 86_400,
            cloud_limits: CloudLimits {
                bucket_bytes: g.cloud_bucket_max_bytes,
                bucket_objects: g.cloud_bucket_max_objects,
                ip_bytes: g.cloud_max_bytes_per_ip,
                min_charge: CLOUD_MIN_CHARGE,
                ttl_s: 72 * 3600,
                pending_s: 900,
            },
            ledger_ttl_s: 72 * 3600,
            new_buckets: RateLimiter::new(
                g.new_buckets_per_ip_per_day,
                Duration::from_secs(86_400),
                g.new_buckets_per_ip_per_day,
                max_tracked,
            ),
            limiter: RateLimiter::new(
                g.per_ip_per_hour,
                Duration::from_secs(3600),
                g.per_ip_per_hour.min(10),
                max_tracked,
            ),
        })
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    /// The body of `GET /connect/v1/grant/key`.
    pub fn key_info(&self) -> GateKey {
        GateKey {
            v: GRANT_VERSION,
            key: fingerprint_hex(self.verifying_key().as_bytes()),
            not_before: self.not_before,
        }
    }

    /// The bucket of an anchor value: its HMAC under the gate's secret.
    pub fn bucket(&self, anchor: AnchorKind, value: &str) -> BucketId {
        let tag = hmac::sign(&self.secret, value.as_bytes());
        let bytes: [u8; 32] = tag.as_ref().try_into().expect("HMAC-SHA256 is 32 bytes");
        BucketId::new(anchor, fingerprint_hex(&bytes))
    }

    fn is_blocked(&self, id: &BucketId) -> bool {
        self.blocked
            .iter()
            .any(|(a, prefix)| *a == id.anchor && id.bucket.starts_with(prefix.as_str()))
    }

    /// Checks a request at `now` (Unix seconds) and issues a grant.
    pub fn issue(&self, req: &GrantRequest, now: i64) -> HttpResult<GrantResponse> {
        self.issue_from(None, req, now)
    }

    /// [`Self::issue`] for a request from `ip`: a first attestation that
    /// starts a new bucket also counts against the address's daily share of
    /// new buckets.
    pub fn issue_from(
        &self,
        ip: Option<IpKey>,
        req: &GrantRequest,
        now: i64,
    ) -> HttpResult<GrantResponse> {
        let bad = |m: &str| fail(ErrorCode::BadRequest, m);
        let unproven = |m: &str| fail(ErrorCode::InvalidToken, m);

        let device_key =
            parse_hex32(&req.device_key).ok_or_else(|| bad("device_key is not 64 hex digits"))?;
        let key_id: [u8; 32] = STANDARD
            .decode(req.key_id.trim())
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| bad("key_id is not the base64 of a SHA-256"))?;
        if req.timestamp.abs_diff(now) > TIMESTAMP_WINDOW_S as u64 {
            return Err(bad("timestamp is outside the accepted window"));
        }
        if req.attestation.is_some() == req.assertion.is_some() {
            return Err(bad("exactly one of attestation and assertion is needed"));
        }

        let txn = self.txn.verify(&req.app_transaction, now).map_err(|e| {
            tracing::debug!("grant: app transaction refused: {e}");
            unproven("the app transaction is not valid")
        })?;
        if txn.bundle_id != self.bundle_id {
            return Err(fail(
                ErrorCode::Forbidden,
                "this is not the app's transaction",
            ));
        }
        let bucket = self.bucket(AnchorKind::Apple, &txn.app_transaction_id);
        let label = bucket.label();
        if self.is_blocked(&bucket) {
            tracing::info!(bucket = %label, "grant refused: bucket is blocked");
            return Err(fail(ErrorCode::Forbidden, "no grant for this installation"));
        }

        let device_id = req.device_verification_id.trim();
        if device_id.len() != 36 || !device_id.is_ascii() {
            return Err(bad("device_verification_id is not a UUID string"));
        }
        let data = client_data(&device_key, &req.app_transaction, req.timestamp, device_id);
        let hash = sha256(&data);
        let store_err = |e: anyhow::Error| Failure::from(e);
        if let Some(attestation) = &req.attestation {
            if !txn.is_for_device(device_id) {
                tracing::info!(bucket = %label, "grant: receipt was not issued to this device");
                return Err(unproven("the app transaction is not for this device"));
            }
            let key = self.attest.attest(attestation, &hash, now).map_err(|e| {
                tracing::debug!(bucket = %label, "grant: attestation refused: {e}");
                unproven("the attestation is not valid")
            })?;
            if key.key_id != key_id {
                return Err(unproven("key_id is not the attested key"));
            }
            if let Some(ip) = ip
                && self.store.gate_key_count(&bucket).map_err(store_err)? == 0
            {
                crate::http::guard_key(&self.new_buckets, ip, "too many new installations from this address today")?;
            }
            match self
                .store
                .gate_add_key(
                    &bucket,
                    &key_id,
                    &key.public_key,
                    MAX_KEYS_PER_BUCKET,
                    MAX_NEW_KEYS_PER_DAY,
                    now,
                )
                .map_err(store_err)?
            {
                AddKey::Added { evicted } if evicted > 0 => {
                    tracing::info!(bucket = %label, evicted, "attest key replaced an older one");
                }
                AddKey::Added { .. } | AddKey::Known => {}
                AddKey::OtherBucket => {
                    return Err(fail(
                        ErrorCode::Forbidden,
                        "this key belongs to another bucket",
                    ));
                }
                AddKey::Limited => {
                    tracing::info!(bucket = %label, "grant refused: too many new keys today");
                    return Err(fail(
                        ErrorCode::RateLimited,
                        "too many new devices for this installation today",
                    ));
                }
            }
        } else if let Some(assertion) = &req.assertion {
            let row = self
                .store
                .gate_key(&key_id)
                .map_err(store_err)?
                .ok_or_else(|| unproven(grant::MSG_UNKNOWN_KEY))?;
            if row.bucket != bucket {
                // told like an unknown key: the app attests a fresh one
                return Err(unproven(grant::MSG_UNKNOWN_KEY));
            }
            let counter = self
                .attest
                .assert(assertion, &hash, &row.public_key, row.counter)
                .map_err(|e| {
                    tracing::debug!(bucket = %label, "grant: assertion refused: {e}");
                    unproven("the assertion is not valid")
                })?;
            if !self
                .store
                .gate_advance_counter(&key_id, counter)
                .map_err(store_err)?
            {
                return Err(unproven("the assertion was already used"));
            }
        }

        let class = resolve_class(txn.environment, self.sandbox_class, self.production_class);
        let grant = Grant {
            v: GRANT_VERSION,
            anchor: bucket.anchor,
            bucket: bucket.bucket.clone(),
            class,
            processor: self.processor.clone(),
            device_key: req.device_key.to_ascii_lowercase(),
            issued_at: now,
            expires_at: now + self.ttl_s,
            receipt_hash: Some(fingerprint_hex(&sha256(req.app_transaction.as_bytes()))),
        };
        tracing::info!(bucket = %label, class = %class, "grant issued");
        Ok(GrantResponse {
            grant: grant.sign(&self.signing).to_token(),
            expires_at: grant.expires_at,
            class,
        })
    }

    /// Whether uploads into `mailbox` need a grant ([`GateConfig::cloud_mailbox`]).
    pub fn guards_mailbox(&self, mailbox: &str) -> bool {
        self.cloud_mailbox.as_deref() == Some(mailbox)
    }

    /// The check of an upload into the cloud mailbox, from its HTTP
    /// headers alone (nothing of the body is read yet): `Authorization:
    /// Grant <token>` signed by this gate, not expired, issued after the
    /// gate's cut-off and for a bucket that is not blocked; and the
    /// device key named in the grant must have signed this very put
    /// (`nurvoice_proto::grant::put_message`, the time header within
    /// [`grant::CLOUD_PUT_WINDOW_S`]), so a grant someone saw or kept is
    /// worth nothing without the device key. Then the room: what the bucket
    /// and the client address may hold in the mailbox (429 with
    /// `Retry-After` beyond it, 413 for an object no bucket could hold).
    /// The end-to-end envelope itself stays opaque: the node checks the
    /// upload header inside it (version 3) when it opens it.
    ///
    /// The ticket goes back to [`Self::cloud_put_failed`] if the bridge
    /// refuses the upload after all.
    pub fn check_cloud_put(
        &self,
        mailbox: &str,
        object: &str,
        headers: &axum::http::HeaderMap,
        ip: IpKey,
        content_length: Option<u64>,
        now: i64,
    ) -> HttpResult<CloudTicket> {
        let unproven = |m: &str| fail(ErrorCode::InvalidToken, m);
        let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let token = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(grant::grant_from_authorization)
            .ok_or_else(|| unproven("this mailbox takes uploads with a grant only"))?;
        let g = grant::verify(
            token,
            &[self.verifying_key()],
            now,
            self.not_before.unwrap_or(0),
        )
        .map_err(|e| unproven(&e.to_string()))?;
        if self.is_blocked(&g.bucket_id()) {
            tracing::info!(bucket = %g.bucket_id().label(), "cloud upload refused: bucket is blocked");
            return Err(fail(ErrorCode::Forbidden, "this allowance is blocked"));
        }
        let time: i64 = text(grant::HEADER_DEVICE_TIME)
            .and_then(|v| v.trim().parse().ok())
            .ok_or_else(|| unproven("the upload carries no signed time"))?;
        let sig = text(grant::HEADER_DEVICE_SIG)
            .and_then(grant::parse_sig_hex)
            .ok_or_else(|| unproven("the upload is not signed by the device key"))?;
        if time.abs_diff(now) > grant::CLOUD_PUT_WINDOW_S as u64 {
            return Err(unproven(grant::MSG_STALE_TIME));
        }
        let device = g.device_key_bytes().expect("verify checked the device key");
        if !grant::verify_message(&device, &grant::put_message(mailbox, object, time, token), &sig) {
            return Err(unproven("the upload is not signed by the grant's device key"));
        }
        // the size is the ledger's measure: it must be declared
        let size = content_length.ok_or_else(|| {
            fail(ErrorCode::BadRequest, "this mailbox needs a Content-Length")
        })?;
        let bucket = g.bucket_id();
        let tag = {
            let t = hmac::sign(&self.secret, format!("ip\0{ip}").as_bytes());
            fingerprint_hex(t.as_ref().try_into().expect("HMAC-SHA256 is 32 bytes"))[..16].to_string()
        };
        let limits = CloudLimits { ttl_s: self.ledger_ttl_s, ..self.cloud_limits };
        let full = |msg: &str, retry: u32| {
            Failure(nurvoice_proto::api::ApiError::new(ErrorCode::RateLimited, msg).with_retry(retry))
        };
        let ticket = |nonce| CloudTicket {
            object: object.to_string(),
            nonce,
            bucket: bucket.clone(),
            ip_tag: tag.clone(),
            size,
        };
        match self
            .store
            .cloud_reserve(&bucket, &tag, object, size, &limits, now)
            .map_err(Failure::from)?
        {
            CloudReserve::Reserved(nonce) => Ok(ticket(Some(nonce))),
            CloudReserve::Known => Ok(ticket(None)),
            CloudReserve::Pending => Err(full("this upload is still arriving; try again shortly", 30)),
            CloudReserve::Conflict => Err(fail(ErrorCode::Conflict, "this object name is taken")),
            CloudReserve::TooLarge => Err(fail(
                ErrorCode::PayloadTooLarge,
                "this upload is larger than one allowance may hold",
            )),
            CloudReserve::BucketFull => {
                tracing::info!(bucket = %bucket.label(), "cloud upload refused: the bucket's room is full");
                Err(full("this allowance has uploads waiting already; try again later", 600))
            }
            CloudReserve::IpFull => {
                tracing::info!("cloud upload refused: this address uploaded its share");
                Err(full("this address uploaded its share for now", 3600))
            }
        }
    }

    /// The bridge refused an upload [`Self::check_cloud_put`] let through:
    /// its room is given back, unless the bridge holds an object under the
    /// name anyway (then the record stays and counts it).
    pub fn cloud_put_failed(&self, ticket: CloudTicket, bridge_holds_object: bool) {
        if bridge_holds_object {
            return self.cloud_put_stored(ticket);
        }
        if let Some(nonce) = &ticket.nonce
            && let Err(e) = self.store.cloud_release(&ticket.object, nonce)
        {
            tracing::warn!("cloud ledger: {e:#}");
        }
    }

    /// The bridge stored the upload: its record is finished (and written
    /// anew if another request replaced and released it meanwhile). A retry
    /// of a known object changes nothing.
    pub fn cloud_put_stored(&self, ticket: CloudTicket) {
        if ticket.nonce.is_some()
            && let Err(e) =
                self.store.cloud_commit(&ticket.bucket, &ticket.ip_tag, &ticket.object, ticket.size, now_s())
        {
            tracing::warn!("cloud ledger: {e:#}");
        }
    }

    /// The node deleted an object of the cloud mailbox.
    pub fn cloud_object_deleted(&self, object: &str) {
        if let Err(e) = self.store.cloud_gone(object) {
            tracing::warn!("cloud ledger: {e:#}");
        }
    }

    /// A rate-limit check for the request's address, 429 when over.
    pub fn check_rate(&self, ip: std::net::IpAddr) -> HttpResult<()> {
        crate::http::guard(&self.limiter, ip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apptxn::testkit::{FakeStore, Options as TxnOptions};
    use crate::attest::testkit::{DeviceKey, FakeApple, Options as AttestOptions};
    use nurvoice_proto::grant::{GrantError, verify};
    use nurvoice_proto::grant::BucketId;

    const APP_ID: &str = "TEAMID1234.app.example.voice";

    struct Harness {
        gate: Gate,
        apple: FakeApple,
        store: FakeStore,
    }

    fn cfg() -> GateConfig {
        GateConfig {
            team_id: Some("TEAMID1234".into()),
            bundle_id: Some("app.example.voice".into()),
            ..GateConfig::default()
        }
    }

    fn harness(g: GateConfig) -> Harness {
        let apple = FakeApple::new();
        let store = FakeStore::new();
        let gate = Gate::new(
            &g,
            "app.example.voice",
            [1; 32],
            [2; 32],
            AppAttest::new(apple.root_pem.as_bytes(), &[APP_ID.to_string()], false).unwrap(),
            AppTransactionVerifier::new(store.root_pem.as_bytes()).unwrap(),
            Store::open_in_memory().unwrap(),
            1000,
        )
        .unwrap();
        Harness { gate, apple, store }
    }

    fn now() -> i64 {
        now_s()
    }

    fn jws(h: &Harness, id: &str, env: &str) -> String {
        h.store.jws(&TxnOptions {
            transaction_id: id,
            environment: env,
            ..Default::default()
        })
    }

    use crate::apptxn::testkit::TEST_DEVICE_ID;

    fn hash_of(device: &[u8; 32], jws: &str, ts: i64) -> [u8; 32] {
        sha256(&client_data(device, jws, ts, TEST_DEVICE_ID))
    }

    fn base(device: &[u8; 32], jws: &str, ts: i64, key_id: &[u8; 32]) -> GrantRequest {
        GrantRequest {
            key_id: STANDARD.encode(key_id),
            attestation: None,
            assertion: None,
            app_transaction: jws.to_string(),
            device_key: fingerprint_hex(device),
            timestamp: ts,
            device_verification_id: TEST_DEVICE_ID.to_string(),
        }
    }

    /// A first request: attests a fresh key.
    fn attest_req(h: &Harness, device: &[u8; 32], jws: &str, ts: i64) -> (GrantRequest, DeviceKey) {
        let (att, dev) = h
            .apple
            .attest_hash(&hash_of(device, jws, ts), &AttestOptions::default());
        let mut r = base(device, jws, ts, &dev.key_id);
        r.attestation = Some(att);
        (r, dev)
    }

    fn assert_req(
        device: &[u8; 32],
        jws: &str,
        ts: i64,
        dev: &DeviceKey,
        counter: u32,
    ) -> GrantRequest {
        let mut r = base(device, jws, ts, &dev.key_id);
        r.assertion = Some(dev.assert(&hash_of(device, jws, ts), counter));
        r
    }

    fn code(r: HttpResult<GrantResponse>) -> u16 {
        r.unwrap_err().0.code.http_status()
    }

    const DEV: [u8; 32] = [7; 32];

    #[test]
    fn attestation_then_assertions() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "1001", "Sandbox");
        let (req, dev) = attest_req(&h, &DEV, &j, t);
        let r = h.gate.issue(&req, t).unwrap();
        assert_eq!(r.class, GrantClass::Beta);
        assert_eq!(r.expires_at, t + 30 * 86_400);

        let g = verify(&r.grant, &[h.gate.verifying_key()], t, 0).unwrap();
        assert_eq!(g.anchor, AnchorKind::Apple);
        assert_eq!(g.bucket_id(), h.gate.bucket(AnchorKind::Apple, "1001"));
        assert_eq!(g.processor, "media");
        assert_eq!(g.device_key_bytes(), Some(DEV));
        assert_eq!(
            g.receipt_hash.as_deref(),
            Some(fingerprint_hex(&sha256(j.as_bytes())).as_str())
        );
        // a key the gate does not trust did not sign it
        assert_eq!(
            verify(
                &r.grant,
                &[SigningKey::from_bytes(&[9; 32]).verifying_key()],
                t,
                0
            ),
            Err(GrantError::BadSignature)
        );

        // renewal with an assertion
        let a = assert_req(&DEV, &j, t + 5, &dev, 1);
        assert!(h.gate.issue(&a, t + 5).is_ok());
        // the same assertion again is a replay
        assert_eq!(code(h.gate.issue(&a, t + 6)), 401);
        // a lower counter, even if it was never used, is refused too
        let b = assert_req(&DEV, &j, t + 7, &dev, 1);
        assert_eq!(code(h.gate.issue(&b, t + 7)), 401);
        let c = assert_req(&DEV, &j, t + 8, &dev, 3);
        assert!(h.gate.issue(&c, t + 8).is_ok());
        let d = assert_req(&DEV, &j, t + 9, &dev, 2);
        assert_eq!(code(h.gate.issue(&d, t + 9)), 401);
    }

    #[test]
    fn assertion_for_the_wrong_app_or_key_is_refused() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "1002", "Sandbox");
        let (req, dev) = attest_req(&h, &DEV, &j, t);
        h.gate.issue(&req, t).unwrap();

        let mut wrong_rp = base(&DEV, &j, t, &dev.key_id);
        wrong_rp.assertion =
            Some(dev.assert_for(&hash_of(&DEV, &j, t), 1, "OTHERTEAM1.app.example.voice"));
        assert_eq!(code(h.gate.issue(&wrong_rp, t)), 401);

        // an unknown key id: the app has to attest a new key
        let (_, other) = attest_req(&h, &DEV, &j, t);
        let unknown = assert_req(&DEV, &j, t, &other, 1);
        assert_eq!(code(h.gate.issue(&unknown, t)), 401);

        // a good signature from the right key but over other data
        let mut swapped = assert_req(&DEV, &j, t, &dev, 1);
        swapped.device_key = fingerprint_hex(&[8; 32]);
        assert_eq!(code(h.gate.issue(&swapped, t)), 401);
        // none of that used up the counter
        assert!(h.gate.issue(&assert_req(&DEV, &j, t, &dev, 1), t).is_ok());
    }

    #[test]
    fn the_receipt_is_bound_into_the_proof() {
        let h = harness(cfg());
        let t = now();
        let mine = jws(&h, "1003", "Production");
        let friends = jws(&h, "1004", "Production");
        let (mut req, _) = attest_req(&h, &DEV, &mine, t);
        // the same attestation presented with another receipt
        req.app_transaction = friends;
        assert_eq!(code(h.gate.issue(&req, t)), 401);
        // and a different device key
        let (mut req, _) = attest_req(&h, &DEV, &mine, t);
        req.device_key = fingerprint_hex(&[9; 32]);
        assert_eq!(code(h.gate.issue(&req, t)), 401);
        // and a different timestamp
        let (mut req, _) = attest_req(&h, &DEV, &mine, t);
        req.timestamp = t + 1;
        assert_eq!(code(h.gate.issue(&req, t)), 401);
    }

    #[test]
    fn a_key_stays_in_its_bucket() {
        let h = harness(cfg());
        let t = now();
        let a = jws(&h, "2001", "Sandbox");
        let b = jws(&h, "2002", "Sandbox");
        let (req, dev) = attest_req(&h, &DEV, &a, t);
        h.gate.issue(&req, t).unwrap();
        // the key of bucket 2001 with the receipt of 2002
        let moved = assert_req(&DEV, &b, t, &dev, 1);
        // told like an unknown key, so the app attests a fresh one
        let err = h.gate.issue(&moved, t).unwrap_err();
        assert_eq!(err.0.code.http_status(), 401);
        assert_eq!(err.0.message, grant::MSG_UNKNOWN_KEY);
    }

    #[test]
    fn only_an_unknown_key_says_so() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "2101", "Sandbox");
        let (req, dev) = attest_req(&h, &DEV, &j, t);
        // an assertion by a key the gate never saw
        let err = h.gate.issue(&assert_req(&DEV, &j, t, &dev, 1), t).unwrap_err();
        assert_eq!((err.0.code.http_status(), err.0.message.as_str()), (401, grant::MSG_UNKNOWN_KEY));
        h.gate.issue(&req, t).unwrap();
        // a known key with a bad counter is a 401 that does not say so
        let err = h.gate.issue(&assert_req(&DEV, &j, t, &dev, 0), t).unwrap_err();
        assert_eq!(err.0.code.http_status(), 401);
        assert_ne!(err.0.message, grant::MSG_UNKNOWN_KEY);
    }

    #[test]
    fn an_address_starts_a_few_buckets_per_day() {
        let h = harness(GateConfig { new_buckets_per_ip_per_day: 2, ..cfg() });
        let t = now();
        let ip = IpKey::from("192.0.2.1".parse::<std::net::IpAddr>().unwrap());
        for n in 0..2 {
            let j = jws(&h, &format!("31{n}"), "Sandbox");
            h.gate.issue_from(Some(ip), &attest_req(&h, &DEV, &j, t).0, t).unwrap();
        }
        let j = jws(&h, "319", "Sandbox");
        let err = h.gate.issue_from(Some(ip), &attest_req(&h, &DEV, &j, t).0, t).unwrap_err();
        assert_eq!(err.0.code.http_status(), 429);
        assert!(err.0.retry_after_s.is_some());
        // another address, and a new key of a bucket that exists, are fine
        let other = IpKey::from("192.0.2.2".parse::<std::net::IpAddr>().unwrap());
        h.gate.issue_from(Some(other), &attest_req(&h, &DEV, &j, t).0, t).unwrap();
        let j0 = jws(&h, "310", "Sandbox");
        h.gate.issue_from(Some(ip), &attest_req(&h, &DEV, &j0, t).0, t).unwrap();
    }

    #[test]
    fn sandbox_is_never_paid() {
        // even a configuration that asks for it (validation would refuse)
        let h = harness(GateConfig {
            sandbox_class: GrantClass::Subscription,
            production_class: GrantClass::Pack,
            ..cfg()
        });
        let t = now();
        for (env, want) in [
            ("Sandbox", GrantClass::Review),
            ("Xcode", GrantClass::Review),
            ("Production", GrantClass::Trial),
        ] {
            let j = jws(&h, "3001", env);
            let (req, _) = attest_req(&h, &DEV, &j, t);
            let r = h.gate.issue(&req, t).unwrap();
            assert_eq!(r.class, want, "{env}");
            assert!(!r.class.is_paid());
            let g = verify(&r.grant, &[h.gate.verifying_key()], t, 0).unwrap();
            assert_eq!(g.class, want);
        }
        // the configured classes apply when they are fine
        let h = harness(GateConfig {
            sandbox_class: GrantClass::Review,
            production_class: GrantClass::Trial,
            ..cfg()
        });
        let r = |env| {
            let j = jws(&h, "3002", env);
            h.gate
                .issue(&attest_req(&h, &DEV, &j, t).0, t)
                .unwrap()
                .class
        };
        assert_eq!(r("Sandbox"), GrantClass::Review);
        assert_eq!(r("Production"), GrantClass::Trial);
        for class in [GrantClass::Subscription, GrantClass::Pack] {
            for env in [Environment::Sandbox, Environment::Production] {
                assert!(!resolve_class(env, class, class).is_paid());
            }
        }
    }

    #[test]
    fn a_blocked_bucket_gets_nothing() {
        let mut h = harness(cfg());
        let t = now();
        let j = jws(&h, "4001", "Sandbox");
        let id = h.gate.bucket(AnchorKind::Apple, "4001");
        // blocked by the label that logs show, in any case
        h.gate.blocked =
            vec![parse_blocked(&format!("apple:{}", id.bucket[..8].to_uppercase())).unwrap()];
        let (req, _) = attest_req(&h, &DEV, &j, t);
        assert_eq!(code(h.gate.issue(&req, t)), 403);
        assert_eq!(
            h.gate.store.gate_key_count(&id).unwrap(),
            0,
            "no key was kept"
        );
        // other buckets are fine
        let other = jws(&h, "4002", "Sandbox");
        assert!(h.gate.issue(&attest_req(&h, &DEV, &other, t).0, t).is_ok());
        // a block lifted later lets the same device in
        h.gate.blocked.clear();
        let (req, dev) = attest_req(&h, &DEV, &j, t);
        assert!(h.gate.issue(&req, t).is_ok());
        // a key blocked after it was in use is cut off too
        h.gate.blocked = vec![parse_blocked(&id.to_string()).unwrap()];
        assert_eq!(
            code(h.gate.issue(&assert_req(&DEV, &j, t, &dev, 1), t)),
            403
        );
        // the same prefix under another anchor blocks nothing here
        h.gate.blocked = vec![(AnchorKind::Google, id.bucket[..8].to_string())];
        assert!(h.gate.issue(&attest_req(&h, &DEV, &j, t).0, t).is_ok());
    }

    #[test]
    fn old_and_future_timestamps_are_refused() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "5001", "Sandbox");
        for ts in [t - TIMESTAMP_WINDOW_S - 1, t + TIMESTAMP_WINDOW_S + 1] {
            let (req, _) = attest_req(&h, &DEV, &j, ts);
            assert_eq!(code(h.gate.issue(&req, t)), 400, "{ts}");
        }
        let (req, _) = attest_req(&h, &DEV, &j, t - TIMESTAMP_WINDOW_S + 10);
        assert!(h.gate.issue(&req, t).is_ok());
    }

    #[test]
    fn a_sixth_key_replaces_the_oldest() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "6001", "Sandbox");
        let id = h.gate.bucket(AnchorKind::Apple, "6001");
        let mut keys = Vec::new();
        // three new keys a day: one every 9 h stays inside the daily limit
        for i in 0..MAX_KEYS_PER_BUCKET + 1 {
            let device = [i as u8 + 20; 32];
            let at = t + i as i64 * 9 * 3600;
            let ts = at;
            let (req, dev) = attest_req(&h, &device, &j, ts);
            h.gate.issue(&req, at).unwrap();
            keys.push((device, dev, ts));
            assert_eq!(
                h.gate.store.gate_key_count(&id).unwrap(),
                (i + 1).min(MAX_KEYS_PER_BUCKET)
            );
        }
        let at = t + 5 * 9 * 3600;
        // the first one is gone and must attest again; the others still work
        let (device, dev, _) = &keys[0];
        assert_eq!(
            code(h.gate.issue(&assert_req(device, &j, at, dev, 1), at)),
            401
        );
        let (device, dev, _) = &keys[5];
        assert!(h.gate.issue(&assert_req(device, &j, at, dev, 1), at).is_ok());
    }

    #[test]
    fn at_most_three_new_keys_per_bucket_and_day() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "6101", "Sandbox");
        let id = h.gate.bucket(AnchorKind::Apple, "6101");
        let mut first = None;
        for i in 0..MAX_NEW_KEYS_PER_DAY {
            let (req, dev) = attest_req(&h, &[i as u8 + 40; 32], &j, t);
            h.gate.issue(&req, t).unwrap();
            first.get_or_insert(dev);
        }
        // the fourth is refused and evicts nobody
        let (req, _) = attest_req(&h, &[50; 32], &j, t);
        assert_eq!(code(h.gate.issue(&req, t + 1)), 429);
        assert_eq!(h.gate.store.gate_key_count(&id).unwrap(), 3);
        // a known key still renews, and other buckets are not affected
        let first = first.unwrap();
        assert!(h.gate.issue(&assert_req(&[40; 32], &j, t, &first, 1), t).is_ok());
        let other = jws(&h, "6102", "Sandbox");
        assert!(h.gate.issue(&attest_req(&h, &[50; 32], &other, t).0, t).is_ok());
        // a day later the bucket may add again
        let later = t + 86_400 + 10;
        let (req, _) = attest_req(&h, &[51; 32], &j, later);
        assert!(h.gate.issue(&req, later).is_ok());
    }

    #[test]
    fn a_receipt_of_another_device_cannot_attest() {
        let h = harness(cfg());
        let t = now();
        let id = h.gate.bucket(AnchorKind::Apple, "6201");
        // the receipt was issued to TEST_DEVICE_ID; a stranger signs with
        // his own device verification id
        let j = jws(&h, "6201", "Sandbox");
        let stranger = "11111111-2222-4333-8444-555555555555";
        let data = client_data(&DEV, &j, t, stranger);
        let (att, dev) = h.apple.attest_hash(&sha256(&data), &AttestOptions::default());
        let mut r = base(&DEV, &j, t, &dev.key_id);
        r.attestation = Some(att);
        r.device_verification_id = stranger.into();
        assert_eq!(code(h.gate.issue(&r, t)), 401);
        assert_eq!(h.gate.store.gate_key_count(&id).unwrap(), 0);
        // a receipt without device verification fields matches no device
        let bare = h.store.jws(&TxnOptions {
            transaction_id: "6201",
            environment: "Sandbox",
            device_id: None,
            ..Default::default()
        });
        assert_eq!(code(h.gate.issue(&attest_req(&h, &DEV, &bare, t).0, t)), 401);
        // the id is part of the signed data: the right id on a request
        // signed over another one fails too
        let (mut r, _) = attest_req(&h, &DEV, &j, t);
        r.device_verification_id = "0A1B2C3D-0000-4000-8000-00000000AAAA".into();
        assert!(h.gate.issue(&r, t).is_ok(), "case does not matter");
        let (mut r, _) = attest_req(&h, &DEV, &j, t);
        r.device_verification_id = "short".into();
        assert_eq!(code(h.gate.issue(&r, t)), 400);
        // assertions do not need the receipt to match (an AppTransaction
        // refresh may change the nonce), the signature covers the id
        let (req, dev) = attest_req(&h, &DEV, &j, t);
        h.gate.issue(&req, t).unwrap();
        let mut a = assert_req(&DEV, &j, t, &dev, 1);
        a.device_verification_id = stranger.into();
        assert_eq!(code(h.gate.issue(&a, t)), 401);
    }

    #[test]
    fn the_same_account_is_one_bucket_on_every_device() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "7001", "Sandbox");
        let tokens: Vec<Grant> = [[1u8; 32], [2u8; 32]]
            .iter()
            .map(|d| {
                let r = h.gate.issue(&attest_req(&h, d, &j, t).0, t).unwrap();
                verify(&r.grant, &[h.gate.verifying_key()], t, 0).unwrap()
            })
            .collect();
        assert_eq!(tokens[0].bucket_id(), tokens[1].bucket_id());
        assert_ne!(tokens[0].device_key, tokens[1].device_key);
        assert_ne!(
            h.gate.bucket(AnchorKind::Apple, "7001"),
            h.gate.bucket(AnchorKind::Apple, "7002")
        );
        assert_ne!(
            h.gate.bucket(AnchorKind::Apple, "7001"),
            h.gate.bucket(AnchorKind::License, "7001")
        );
        // the bucket is not the id and depends on the secret
        let id = h.gate.bucket(AnchorKind::Apple, "7001");
        assert!(!id.bucket.contains("7001"));
        let h2 = Harness {
            gate: Gate::new(
                &cfg(),
                "app.example.voice",
                [1; 32],
                [3; 32],
                AppAttest::new(h.apple.root_pem.as_bytes(), &[APP_ID.to_string()], false).unwrap(),
                AppTransactionVerifier::new(h.store.root_pem.as_bytes()).unwrap(),
                Store::open_in_memory().unwrap(),
                10,
            )
            .unwrap(),
            apple: FakeApple::new(),
            store: FakeStore::new(),
        };
        assert_ne!(id, h2.gate.bucket(AnchorKind::Apple, "7001"));
    }

    #[test]
    fn malformed_and_foreign_requests() {
        let h = harness(cfg());
        let t = now();
        let j = jws(&h, "8001", "Sandbox");
        let (good, _) = attest_req(&h, &DEV, &j, t);

        let mut r = good.clone();
        r.device_key = "xyz".into();
        assert_eq!(code(h.gate.issue(&r, t)), 400);
        let mut r = good.clone();
        r.key_id = "%%".into();
        assert_eq!(code(h.gate.issue(&r, t)), 400);
        // neither proof, and both
        let mut r = good.clone();
        r.attestation = None;
        assert_eq!(code(h.gate.issue(&r, t)), 400);
        let mut r = good.clone();
        r.assertion = r.attestation.clone();
        assert_eq!(code(h.gate.issue(&r, t)), 400);
        // a receipt from another CA, a receipt for another app
        let mut r = good.clone();
        r.app_transaction = FakeStore::new().jws(&TxnOptions::default());
        assert_eq!(code(h.gate.issue(&r, t)), 401);
        let other_app = h.store.jws(&TxnOptions {
            bundle_id: "app.example.other",
            ..Default::default()
        });
        let (r, _) = attest_req(&h, &DEV, &other_app, t);
        assert_eq!(code(h.gate.issue(&r, t)), 403);
        // an attestation for another app id
        let (att, dev) = h.apple.attest_hash(
            &hash_of(&DEV, &j, t),
            &AttestOptions {
                app_id: "OTHERTEAM1.app.example.voice",
                ..Default::default()
            },
        );
        let mut r = base(&DEV, &j, t, &dev.key_id);
        r.attestation = Some(att);
        assert_eq!(code(h.gate.issue(&r, t)), 401);
        // key_id that is not the attested key
        let mut r = good.clone();
        r.key_id = STANDARD.encode([5u8; 32]);
        assert_eq!(code(h.gate.issue(&r, t)), 401);
        assert!(h.gate.issue(&good, t).is_ok());
    }

    #[test]
    fn keys_are_created_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "data_dir = {:?}\n[gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"",
            dir.path().display().to_string()
        );
        let cfg = Config::from_toml(&toml).unwrap();
        let g = cfg.gate.as_ref().unwrap();
        let first = Gate::open(&cfg, g).unwrap();
        let second = Gate::open(&cfg, g).unwrap();
        assert_eq!(first.key_info(), second.key_info());
        assert_eq!(first.key_info().key.len(), 64);
        assert_eq!(
            first.bucket(AnchorKind::Apple, "x"),
            second.bucket(AnchorKind::Apple, "x")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in ["gate-signing.key", "gate-hmac.secret"] {
                let mode = std::fs::metadata(dir.path().join(f))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{f}");
            }
        }
        std::fs::write(dir.path().join("gate-signing.key"), b"short").unwrap();
        assert!(Gate::open(&cfg, g).is_err());
    }

    #[test]
    fn a_lost_signing_key_is_not_replaced_once_keys_exist() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "data_dir = {:?}\n[gate]\nteam_id = \"TEAMID1234\"\nbundle_id = \"app.example.voice\"",
            dir.path().display().to_string()
        );
        let cfg = Config::from_toml(&toml).unwrap();
        let g = cfg.gate.as_ref().unwrap();
        // no keys stored yet: a missing file is a first start
        Gate::open(&cfg, g).unwrap();
        std::fs::remove_file(dir.path().join("gate-signing.key")).unwrap();
        Gate::open(&cfg, g).unwrap();
        // once the gate has attested a key, a missing file is a loss
        let store = Store::open(&cfg.db_path()).unwrap();
        let b = BucketId::new(AnchorKind::Apple, "ab".repeat(32));
        store.gate_add_key(&b, &[1; 32], b"pk", 5, 3, now()).unwrap();
        drop(store);
        std::fs::remove_file(dir.path().join("gate-signing.key")).unwrap();
        let err = Gate::open(&cfg, g).err().expect("must not start").to_string();
        assert!(err.contains("gate-signing.key"), "{err}");
        assert!(!dir.path().join("gate-signing.key").exists(), "nothing was recreated");
    }
}
