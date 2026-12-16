//! The push gateway: register a token for an anonymous handle, wake a
//! handle, forget a handle.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use nurvoice_proto::api::{ApiError, ErrorCode, JobState};
use nurvoice_proto::connect::{
    AlertKey, BindActivity, PushChannel, PushHandle, PushRegister, PushRegistered, WakeHandle,
    WakeKind, WakeResult,
};

use crate::activity::{Activities, Event, LIFETIME, Limit, MAX_JOBS, fingerprint};
use crate::apns::{PushSender, SendOutcome, build_message, unix_now};
use crate::attest::AttestationVerifier;
use crate::config::{AttestMode, PushConfig};
use crate::http::{Failure, HttpResult};
use crate::limit::{IpKey, RateLimiter, retry_secs};
use crate::store::{HandleKey, Registration, Store, handle_key, log_tag, valid_handle};

/// Shortest and longest APNs token accepted, in hex digits.
const TOKEN_HEX_MIN: usize = 32;
const TOKEN_HEX_MAX: usize = 400;

pub struct PushService {
    pub store: Store,
    pub sender: Box<dyn PushSender>,
    pub attest_mode: AttestMode,
    pub attest: Option<Box<dyn AttestationVerifier>>,
    pub topics: Vec<String>,
    pub limit_per_hour: u32,
    activities: Mutex<Activities>,
    activity_ends: RateLimiter<[u8; 32]>,
    activity_updates: RateLimiter<[u8; 32]>,
    per_handle: RateLimiter<HandleKey>,
    register_per_ip: RateLimiter<IpKey>,
}

impl PushService {
    pub fn new(
        cfg: &PushConfig,
        store: Store,
        sender: Box<dyn PushSender>,
        attest_mode: AttestMode,
        attest: Option<Box<dyn AttestationVerifier>>,
        max_tracked: usize,
    ) -> Self {
        Self {
            store,
            sender,
            attest_mode,
            attest,
            topics: cfg.topics.clone(),
            limit_per_hour: cfg.limit_per_hour,
            activities: Mutex::new(Activities::new(max_tracked)),
            activity_ends: RateLimiter::new(1, LIFETIME, 1, max_tracked.max(MAX_JOBS)),
            activity_updates: RateLimiter::new(60, Duration::from_secs(3600), 10, max_tracked),
            per_handle: RateLimiter::new(
                cfg.limit_per_hour,
                Duration::from_secs(3600),
                cfg.burst,
                max_tracked,
            ),
            register_per_ip: RateLimiter::new(
                cfg.register_per_ip_per_hour,
                Duration::from_secs(3600),
                cfg.register_per_ip_per_hour.clamp(1, 10),
                max_tracked,
            ),
        }
    }

    pub fn register(&self, ip: IpKey, body: &Bytes) -> HttpResult<PushRegistered> {
        self.register_per_ip
            .check(&ip, Instant::now())
            .map_err(|wait| {
                Failure(
                    ApiError::new(
                        ErrorCode::RateLimited,
                        "too many registrations from this address",
                    )
                    .with_retry(retry_secs(wait)),
                )
            })?;
        let req: PushRegister = parse_json(body)?;
        let token = normalize_token(&req.token).ok_or_else(|| {
            ApiError::new(ErrorCode::BadRequest, "token must be the APNs token in hex")
                .with_param("token")
        })?;
        if !valid_topic(&req.topic) {
            return Err(
                ApiError::new(ErrorCode::BadRequest, "topic must be a bundle id")
                    .with_param("topic")
                    .into(),
            );
        }
        if !self.topics.is_empty() && !self.topics.contains(&req.topic) {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "this gateway does not serve that app",
            )
            .with_param("topic")
            .into());
        }
        let attested = self.check_attestation(req.attestation.as_deref(), &token, &req.topic)?;
        let reg = Registration {
            token,
            platform: req.platform,
            channel: req.channel,
            topic: req.topic,
        };
        let handle = {
            let mut activities = self.activities();
            let (handle, removed) =
                self.store
                    .register_with_removals(&reg, req.previous.as_ref(), attested)?;
            for key in removed {
                activities.remove(&key);
            }
            handle
        };
        tracing::info!(
            handle = log_tag(&handle_key(&handle)),
            attested,
            "registered"
        );
        Ok(PushRegistered {
            handle,
            limit_per_hour: self.limit_per_hour,
        })
    }

    /// Refuses (mode `require`) or lets through; `true` only for a valid
    /// attestation of this token and topic.
    fn check_attestation(
        &self,
        attestation: Option<&str>,
        token: &str,
        topic: &str,
    ) -> HttpResult<bool> {
        if self.attest_mode == AttestMode::Off {
            return Ok(false);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let result = match (attestation, &self.attest) {
            (None, _) => Err("no attestation".to_string()),
            (Some(_), None) => Err("no verifier configured".to_string()),
            (Some(a), Some(v)) => v.verify(a, token, topic, now),
        };
        match (result, self.attest_mode) {
            (Ok(()), _) => Ok(true),
            (Err(reason), AttestMode::Log) => {
                tracing::info!(
                    reason = reason.as_str(),
                    "attestation not valid (accepted, mode log)"
                );
                Ok(false)
            }
            (Err(reason), _) => {
                tracing::info!(
                    reason = reason.as_str(),
                    "registration refused: attestation"
                );
                Err(ApiError::new(ErrorCode::Forbidden, "attestation required")
                    .with_param("attestation")
                    .into())
            }
        }
    }

    pub(crate) fn bind_activity(self: &Arc<Self>, body: &Bytes) -> HttpResult<()> {
        let req: BindActivity = parse_json(body)?;
        let key = self.known_key(&req.handle)?;
        let token = normalize_token(&req.activity_token)
            .ok_or_else(|| Failure::new(ErrorCode::BadRequest, "invalid activity token"))?;
        if req.jobs.is_empty() || req.jobs.len() > MAX_JOBS {
            return Err(Failure::new(
                ErrorCode::BadRequest,
                "invalid number of jobs",
            ));
        }
        let mut activities = self.activities();
        // A node knows the handle, but not the phone's registered token.
        // This issues no new handle and cannot change the alert destination.
        let reg = self
            .store
            .lookup(&key)?
            .filter(|r| r.channel == PushChannel::Device && r.token == req.device_token)
            .ok_or_else(handle_not_found)?;
        let end = activities
            .apply(key, Event::Bind(token, req.jobs), Instant::now())
            .map_err(|limit| match limit {
                Limit::Full => {
                    ApiError::new(ErrorCode::Busy, "activity capacity reached").with_retry(60)
                }
                Limit::Rotations(wait) => {
                    ApiError::new(ErrorCode::RateLimited, "activity rotation limit reached")
                        .with_retry(retry_secs(wait))
                }
            })?;
        drop(activities);
        if let Some((token, state)) = end {
            self.end_activity(key, &reg, req.handle, token, state);
        }
        Ok(())
    }

    // Serialize the lookup and RAM mutation with every handle deletion.
    fn activities(&self) -> std::sync::MutexGuard<'_, Activities> {
        self.activities.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn prune_activities(&self) {
        self.activities().prune(Instant::now());
    }

    fn remove(&self, key: &HandleKey) -> HttpResult<bool> {
        let mut activities = self.activities();
        let removed = self.store.remove(key)?;
        activities.remove(key);
        Ok(removed)
    }

    fn check_activity_token(&self, token: &str, end: bool) -> HttpResult<()> {
        let key = fingerprint(token);
        let limit = if end {
            &self.activity_ends
        } else {
            &self.activity_updates
        };
        limit.check(&key, Instant::now()).map_err(|wait| {
            Failure(
                ApiError::new(ErrorCode::RateLimited, "activity token limit reached")
                    .with_retry(retry_secs(wait)),
            )
        })
    }

    fn end_activity(
        self: &Arc<Self>,
        key: HandleKey,
        device: &Registration,
        handle: PushHandle,
        token: String,
        state: JobState,
    ) {
        if self.check_activity_token(&token, true).is_err() {
            return;
        }
        let reg = Registration {
            channel: PushChannel::LiveActivity,
            token,
            ..device.clone()
        };
        let wake = WakeHandle {
            handle,
            kind: WakeKind::LiveActivity {
                state,
                position: None,
                end: true,
            },
            job: None,
            collapse_id: None,
        };
        // Never delay or retry the visible alert because of an activity, or
        // unregister the device when only its short-lived token is gone.
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let tag = log_tag(&key);
            let now = unix_now();
            let Ok(mut msg) = build_message(&reg, &wake, now) else {
                return;
            };
            msg.expiration = now + 3600;
            let outcome = service.sender.send(&msg, &tag).await;
            if !matches!(outcome, SendOutcome::Delivered | SendOutcome::Disabled) {
                tracing::warn!(handle = tag.as_str(), "activity end not delivered");
            }
        });
    }

    pub async fn wake(self: &Arc<Self>, body: &Bytes) -> HttpResult<WakeResult> {
        let req: WakeHandle = parse_json(body)?;
        let key = self.known_key(&req.handle)?;
        let reg = self.store.lookup(&key)?.ok_or_else(handle_not_found)?;
        let tag = log_tag(&key);
        self.per_handle
            .check(&key, Instant::now())
            .map_err(|wait| {
                tracing::debug!(handle = tag.as_str(), "wake throttled");
                Failure(
                    ApiError::new(ErrorCode::RateLimited, "wake limit of this handle reached")
                        .with_retry(retry_secs(wait)),
                )
            })?;
        let msg = build_message(&reg, &req, unix_now())?;
        if let WakeKind::LiveActivity { end, .. } = &req.kind {
            self.check_activity_token(&reg.token, *end)?;
        }
        if let (Some(job), WakeKind::Alert { key: alert }) = (req.job, &req.kind) {
            let state = match alert {
                AlertKey::TranscriptReady => Some(JobState::Done),
                AlertKey::JobFailed => Some(JobState::Failed),
                AlertKey::SyncConflict => None,
            };
            if let Some(state) = state {
                // A full activity table must not block a normal device alert.
                let mut activities = self.activities();
                if self.store.lookup(&key)?.as_ref() == Some(&reg)
                    && let Ok(Some((token, state))) =
                        activities.apply(key, Event::Finished(job, state), Instant::now())
                {
                    self.end_activity(key, &reg, req.handle, token, state);
                }
            }
        }
        match self.sender.send(&msg, &tag).await {
            SendOutcome::Delivered => Ok(WakeResult { delivered: true }),
            SendOutcome::Disabled => Ok(WakeResult { delivered: false }),
            SendOutcome::Gone => {
                self.remove(&key)?;
                tracing::info!(handle = tag.as_str(), "token gone, handle removed");
                Err(handle_not_found().into())
            }
            SendOutcome::Throttled => Err(Failure(
                ApiError::new(ErrorCode::RateLimited, "APNs throttles this device").with_retry(600),
            )),
            SendOutcome::Rejected(reason) => {
                tracing::warn!(
                    handle = tag.as_str(),
                    reason = reason.as_str(),
                    "APNs rejected"
                );
                Err(Failure::new(
                    ErrorCode::Internal,
                    format!("APNs rejected the push: {reason}"),
                ))
            }
            SendOutcome::Failed(reason) => {
                tracing::warn!(
                    handle = tag.as_str(),
                    reason = reason.as_str(),
                    "APNs failed"
                );
                Err(Failure(
                    ApiError::new(ErrorCode::Busy, "APNs not reachable, try again").with_retry(30),
                ))
            }
        }
    }

    pub fn unregister(&self, headers: &HeaderMap) -> HttpResult<StatusCode> {
        let handle = crate::http::bearer(headers)
            .map(|h| PushHandle(h.to_string()))
            .ok_or_else(|| {
                Failure::new(
                    ErrorCode::InvalidToken,
                    "the handle goes in Authorization: Bearer",
                )
            })?;
        let key = self.known_key(&handle)?;
        if self.remove(&key)? {
            tracing::info!(handle = log_tag(&key), "unregistered");
            Ok(StatusCode::NO_CONTENT)
        } else {
            Err(handle_not_found().into())
        }
    }

    /// Old clients kept a handle but not its issuer. Only its gateway knows
    /// the second half of SHA-256(handle); the first half locates the row.
    /// A database key alone must not authorize deletion: check the preimage.
    pub(crate) fn unregister_legacy(&self, sealed: &str) -> HttpResult<String> {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        use ring::{aead, hmac};

        let packet = STANDARD.decode(sealed).map_err(|_| handle_not_found())?;
        if packet.len() != 16 + 12 + crate::store::HANDLE_LEN + 16 {
            return Err(handle_not_found().into());
        }
        let prefix = packet[..16].try_into().unwrap();
        // Also authenticate unknown prefixes so a miss doesn't skip AES-GCM.
        let found = self.store.legacy_key(prefix)?;
        let key = found.unwrap_or_default();
        let cipher = aead::LessSafeKey::new(
            aead::UnboundKey::new(&aead::AES_128_GCM, &key[16..]).expect("16-byte key"),
        );
        let mut ciphertext = packet[28..].to_vec();
        let plaintext = cipher
            .open_in_place(
                aead::Nonce::assume_unique_for_key(packet[16..28].try_into().unwrap()),
                aead::Aad::from(b"NurVoice legacy unregister v1"),
                &mut ciphertext,
            )
            .ok()
            .filter(|_| found.is_some())
            .ok_or_else(handle_not_found)?;
        let handle =
            PushHandle(String::from_utf8(plaintext.to_vec()).map_err(|_| handle_not_found())?);
        if !valid_handle(&handle) || handle_key(&handle) != key || !self.remove(&key)? {
            return Err(handle_not_found().into());
        }
        let receipt = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), &packet);
        Ok(STANDARD.encode(receipt.as_ref()))
    }

    fn known_key(&self, handle: &PushHandle) -> HttpResult<HandleKey> {
        if valid_handle(handle) {
            Ok(handle_key(handle))
        } else {
            Err(handle_not_found().into())
        }
    }
}

/// The node forgets a handle on this answer.
fn handle_not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "unknown handle").with_param("handle")
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &Bytes) -> HttpResult<T> {
    serde_json::from_slice(body)
        .map_err(|e| Failure::new(ErrorCode::BadRequest, format!("invalid JSON: {e}")))
}

/// Lower-case hex of a plausible APNs token, or None.
pub fn normalize_token(t: &str) -> Option<String> {
    let t = t.trim();
    (t.len().is_multiple_of(2)
        && (TOKEN_HEX_MIN..=TOKEN_HEX_MAX).contains(&t.len())
        && t.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| t.to_ascii_lowercase())
}

/// Bundle-id shaped: letters, digits, dots and dashes.
pub fn valid_topic(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 200
        && t.contains('.')
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_attestation_modes() {
        use crate::apns::DisabledSender;
        use crate::attest::AppAttest;
        use crate::attest::testkit::{FakeApple, Options};

        let apple = FakeApple::new();
        let options = Options::default();
        let verifier =
            AppAttest::new(apple.root_pem.as_bytes(), &[options.app_id.into()], false).unwrap();
        let mut push = PushService::new(
            &PushConfig::default(),
            Store::open_in_memory().unwrap(),
            Box::new(DisabledSender),
            AttestMode::Log,
            Some(Box::new(verifier)),
            10,
        );
        let ip = IpKey::from(std::net::IpAddr::from([127, 0, 0, 1]));
        let token = "cd".repeat(32);
        let topic = "app.example.voice";
        let proof = apple.attest(&token, topic, &options);
        let body = |token: &str, proof: Option<&str>| {
            Bytes::from(
                serde_json::json!({
                    "platform": "apns", "channel": "device", "token": token,
                    "topic": topic, "attestation": proof,
                })
                .to_string(),
            )
        };
        let valid = body(&token.to_uppercase(), Some(&proof));
        let missing = body(&token, None);
        let wrong = body(&"ab".repeat(32), Some(&proof));
        push.register(ip, &missing).unwrap();
        assert!(push.check_attestation(Some(&proof), &token, topic).unwrap());
        push.register(ip, &valid).unwrap();
        push.attest_mode = AttestMode::Require;
        for rejected in [missing, wrong] {
            let error = push.register(ip, &rejected).unwrap_err();
            assert_eq!(error.0.code, ErrorCode::Forbidden);
        }
        push.register(ip, &valid).unwrap();
    }

    #[test]
    fn tokens() {
        assert_eq!(normalize_token(&"AB".repeat(32)), Some("ab".repeat(32)));
        assert_eq!(normalize_token("abc"), None);
        assert_eq!(normalize_token(&"zz".repeat(32)), None);
        assert_eq!(normalize_token(&"a".repeat(65)), None);
    }

    #[test]
    fn topics() {
        assert!(valid_topic("app.example.voice"));
        assert!(!valid_topic("app/example"));
        assert!(!valid_topic("noperiod"));
        assert!(!valid_topic(""));
    }
}
