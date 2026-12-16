//! Sending to APNs: HTTP/2, token auth (ES256 JWT from the `.p8` key).
//!
//! Every push is content-free: a background push carries only
//! `content-available`, an alert only a localization key the app resolves
//! itself, a Live Activity update only the job state. Besides that the
//! payload names the kind and, if given, the job id, so the app knows what
//! to fetch from its node.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nurvoice_proto::api::{ApiError, ErrorCode, JobState};
use nurvoice_proto::connect::{AlertKey, PushChannel, PushPlatform, WakeHandle, WakeKind};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde_json::{Value, json};

use crate::config::ApnsConfig;
use crate::store::Registration;

/// One request to APNs.
#[derive(Clone, Debug, PartialEq)]
pub struct PushMessage {
    pub token: String,
    pub sandbox: bool,
    /// `apns-topic`
    pub topic: String,
    /// `apns-push-type`
    pub push_type: &'static str,
    /// `apns-priority`
    pub priority: u8,
    /// `apns-expiration` (unix seconds; 0 = deliver now or never)
    pub expiration: u64,
    pub collapse_id: Option<String>,
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// APNs accepted it.
    Delivered,
    /// No key configured: logged, not sent.
    Disabled,
    /// The token is no longer valid; the handle should be forgotten.
    Gone,
    /// APNs throttles this device token.
    Throttled,
    /// APNs refused the request (its `reason`).
    Rejected(String),
    /// Network or server trouble; worth retrying later.
    Failed(String),
}

pub type SendFuture<'a> = Pin<Box<dyn Future<Output = SendOutcome> + Send + 'a>>;

pub trait PushSender: Send + Sync {
    fn send<'a>(&'a self, msg: &'a PushMessage, log_tag: &'a str) -> SendFuture<'a>;
    /// False in "disabled" mode.
    fn enabled(&self) -> bool;
}

/// APNs `loc-key` of an alert; the app's Localizable.strings holds the text.
pub fn alert_loc_key(key: AlertKey) -> &'static str {
    match key {
        AlertKey::TranscriptReady => "NV_TRANSCRIPT_READY",
        AlertKey::JobFailed => "NV_JOB_FAILED",
        AlertKey::SyncConflict => "NV_SYNC_CONFLICT",
    }
}

fn alert_name(key: AlertKey) -> &'static str {
    match key {
        AlertKey::TranscriptReady => "transcript_ready",
        AlertKey::JobFailed => "job_failed",
        AlertKey::SyncConflict => "sync_conflict",
    }
}

fn job_state_name(s: JobState) -> &'static str {
    match s {
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Done => "done",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
    }
}

/// Longest `apns-collapse-id` APNs accepts.
pub const MAX_COLLAPSE_ID: usize = 64;

/// Builds the APNs request for a wake. Fails when the kind does not fit the
/// registered channel (a Live Activity update needs a Live Activity token
/// and the other kinds a device token).
pub fn build_message(
    reg: &Registration,
    wake: &WakeHandle,
    now_s: u64,
) -> Result<PushMessage, ApiError> {
    if let Some(c) = &wake.collapse_id
        && (c.len() > MAX_COLLAPSE_ID || c.is_empty())
    {
        return Err(
            ApiError::new(ErrorCode::BadRequest, "collapse_id must be 1 to 64 bytes")
                .with_param("collapse_id"),
        );
    }
    let mut nv = serde_json::Map::new();
    if let Some(job) = &wake.job {
        nv.insert("job".into(), json!(job.to_string()));
    }
    let (push_type, priority, expiration, topic, aps) = match (&wake.kind, reg.channel) {
        (WakeKind::Background, PushChannel::Device) => {
            nv.insert("kind".into(), json!("background"));
            (
                "background",
                5,
                now_s + 3600,
                reg.topic.clone(),
                json!({"content-available": 1}),
            )
        }
        (WakeKind::Alert { key }, PushChannel::Device) => {
            nv.insert("kind".into(), json!("alert"));
            nv.insert("key".into(), json!(alert_name(*key)));
            (
                "alert",
                10,
                now_s + 3600,
                reg.topic.clone(),
                json!({
                    "alert": {"loc-key": alert_loc_key(*key)},
                    "sound": "default",
                    "content-available": 1,
                    // lets the app's notification service extension put the
                    // local recording title in; the push itself stays empty
                    "mutable-content": 1,
                }),
            )
        }
        (
            WakeKind::LiveActivity {
                state,
                position,
                end,
            },
            PushChannel::LiveActivity,
        ) => {
            nv.insert("kind".into(), json!("live_activity"));
            let mut content = serde_json::Map::new();
            content.insert("state".into(), json!(job_state_name(*state)));
            if let Some(p) = position {
                content.insert("position".into(), json!(p));
            }
            let mut aps = json!({
                "timestamp": now_s,
                "event": if *end { "end" } else { "update" },
                "content-state": Value::Object(content),
            });
            if *end {
                aps["dismissal-date"] = json!(now_s + 15 * 60);
            }
            // Ordinary updates go out at the low priority, which Apple does
            // not count against the activity's update budget.
            let priority = if *end || state.is_final() { 10 } else { 5 };
            (
                "liveactivity",
                priority,
                0,
                format!("{}.push-type.liveactivity", reg.topic),
                aps,
            )
        }
        (WakeKind::LiveActivity { .. }, PushChannel::Device) => {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "handle is a device token, not a Live Activity token",
            )
            .with_param("kind"));
        }
        (_, PushChannel::LiveActivity) => {
            return Err(ApiError::new(
                ErrorCode::BadRequest,
                "handle is a Live Activity token; only live_activity wakes are possible",
            )
            .with_param("kind"));
        }
    };
    Ok(PushMessage {
        token: reg.token.clone(),
        sandbox: reg.platform == PushPlatform::ApnsSandbox,
        topic,
        push_type,
        priority,
        expiration,
        collapse_id: wake.collapse_id.clone(),
        payload: json!({"aps": aps, "nv": Value::Object(nv)}),
    })
}

/// "Disabled" mode: no APNs key. Logs that a push would go out (kind and
/// handle tag only) and reports it as not delivered.
pub struct DisabledSender;

impl PushSender for DisabledSender {
    fn send<'a>(&'a self, msg: &'a PushMessage, log_tag: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            tracing::debug!(
                handle = log_tag,
                push_type = msg.push_type,
                sandbox = msg.sandbox,
                "push disabled (no APNs key): not sent"
            );
            SendOutcome::Disabled
        })
    }
    fn enabled(&self) -> bool {
        false
    }
}

/// Signs the provider token. Apple wants it renewed at most every 20 and at
/// least every 60 minutes; it is renewed on use after 40, without a timer.
pub struct JwtSigner {
    key: EcdsaKeyPair,
    rng: SystemRandom,
    key_id: String,
    team_id: String,
    cached: Mutex<Option<(String, u64)>>,
}

const JWT_RENEW_S: u64 = 40 * 60;

impl JwtSigner {
    pub fn from_pem(pem: &[u8], key_id: &str, team_id: &str) -> anyhow::Result<Self> {
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use rustls::pki_types::pem::PemObject;
        let der = PrivatePkcs8KeyDer::from_pem_slice(pem)
            .map_err(|e| anyhow::anyhow!("APNs key is not a PKCS#8 PEM (.p8): {e}"))?;
        Self::from_pkcs8(der.secret_pkcs8_der(), key_id, team_id)
    }

    pub fn from_pkcs8(der: &[u8], key_id: &str, team_id: &str) -> anyhow::Result<Self> {
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der, &rng)
            .map_err(|e| anyhow::anyhow!("APNs key is not a P-256 key: {e}"))?;
        Ok(Self {
            key,
            rng,
            key_id: key_id.into(),
            team_id: team_id.into(),
            cached: Mutex::new(None),
        })
    }

    pub fn token(&self, now_s: u64) -> anyhow::Result<String> {
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, at)) = cached.as_ref()
            && now_s >= *at
            && now_s - at < JWT_RENEW_S
        {
            return Ok(t.clone());
        }
        let header = json!({"alg": "ES256", "kid": self.key_id});
        let claims = json!({"iss": self.team_id, "iat": now_s});
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let sig = self
            .key
            .sign(&self.rng, signing_input.as_bytes())
            .map_err(|_| anyhow::anyhow!("signing the APNs token failed"))?;
        let jwt = format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()));
        *cached = Some((jwt.clone(), now_s));
        Ok(jwt)
    }

    /// After APNs called the token expired or invalid.
    pub fn forget(&self) {
        *self.cached.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn public_key(&self) -> &[u8] {
        use ring::signature::KeyPair;
        self.key.public_key().as_ref()
    }
}

pub struct ApnsSender {
    client: reqwest::Client,
    signer: JwtSigner,
    production_url: String,
    sandbox_url: String,
}

impl ApnsSender {
    pub fn new(cfg: &ApnsConfig) -> anyhow::Result<Self> {
        let pem = std::fs::read(&cfg.key_path)
            .map_err(|e| anyhow::anyhow!("reading APNs key {}: {e}", cfg.key_path.display()))?;
        let signer = JwtSigner::from_pem(&pem, &cfg.key_id, &cfg.team_id)?;
        Ok(Self {
            client: http2_client()?,
            signer,
            production_url: cfg.production_url.trim_end_matches('/').into(),
            sandbox_url: cfg.sandbox_url.trim_end_matches('/').into(),
        })
    }
}

/// HTTP/2-only client with the Mozilla roots built in (the image has no CA
/// store) and ring as the crypto provider.
// rustls deprecates the ring provider for lacking post-quantum key exchange; that
// needs aws-lc-rs, which pulls in a C toolchain, so ring stays on purpose.
#[allow(deprecated)]
fn http2_client() -> anyhow::Result<reqwest::Client> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec()];
    Ok(reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .http2_prior_knowledge()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()?)
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Maps an APNs answer to an outcome.
pub fn classify(status: u16, reason: &str) -> SendOutcome {
    match (status, reason) {
        (200, _) => SendOutcome::Delivered,
        (410, _) => SendOutcome::Gone,
        (400, "BadDeviceToken" | "DeviceTokenNotForTopic") => SendOutcome::Gone,
        (429, _) => SendOutcome::Throttled,
        (500 | 503, _) => SendOutcome::Failed(format!("{status} {reason}")),
        _ => SendOutcome::Rejected(format!("{status} {reason}")),
    }
}

impl ApnsSender {
    /// One request to APNs with the current provider token. `true` when
    /// APNs refused the token itself (expired or invalid): it is dropped,
    /// and the next request signs a new one.
    async fn post(&self, msg: &PushMessage, log_tag: &str) -> (SendOutcome, bool) {
        let jwt = match self.signer.token(unix_now()) {
            Ok(t) => t,
            Err(e) => return (SendOutcome::Failed(e.to_string()), false),
        };
        let base = if msg.sandbox {
            &self.sandbox_url
        } else {
            &self.production_url
        };
        let mut req = self
            .client
            .post(format!("{base}/3/device/{}", msg.token))
            .header("authorization", format!("bearer {jwt}"))
            .header("apns-topic", &msg.topic)
            .header("apns-push-type", msg.push_type)
            .header("apns-priority", msg.priority.to_string())
            .header("apns-expiration", msg.expiration.to_string())
            .header("content-type", "application/json")
            .body(msg.payload.to_string());
        if let Some(c) = &msg.collapse_id {
            req = req.header("apns-collapse-id", c);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                // the URL holds the device token
                let e = e.without_url();
                tracing::warn!(handle = log_tag, "APNs request failed: {e}");
                return (SendOutcome::Failed("APNs unreachable".into()), false);
            }
        };
        let status = resp.status().as_u16();
        let body = resp.bytes().await.unwrap_or_default();
        let reason = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        let token_refused = status == 403
            && matches!(
                reason.as_str(),
                "ExpiredProviderToken" | "InvalidProviderToken"
            );
        if token_refused {
            self.signer.forget();
        }
        // one line per push: only the ones that did not go through are news
        if status == 200 {
            tracing::debug!(handle = log_tag, push_type = msg.push_type, status, "APNs answered");
        } else {
            tracing::info!(
                handle = log_tag,
                push_type = msg.push_type,
                status,
                reason = reason.as_str(),
                "APNs answered"
            );
        }
        (classify(status, &reason), token_refused)
    }
}

impl PushSender for ApnsSender {
    fn send<'a>(&'a self, msg: &'a PushMessage, log_tag: &'a str) -> SendFuture<'a> {
        Box::pin(async move {
            match self.post(msg, log_tag).await {
                // the push itself was fine: once more with a fresh token, so
                // it is not lost to the token's age
                (_, true) => self.post(msg, log_tag).await.0,
                (outcome, false) => outcome,
            }
        })
    }
    fn enabled(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::JobId;
    use nurvoice_proto::connect::PushHandle;

    fn reg(channel: PushChannel) -> Registration {
        Registration {
            token: "ab".repeat(32),
            platform: PushPlatform::ApnsSandbox,
            channel,
            topic: "app.example.voice".into(),
        }
    }

    fn wake(kind: WakeKind) -> WakeHandle {
        WakeHandle {
            handle: PushHandle("H".into()),
            kind,
            job: None,
            collapse_id: None,
        }
    }

    #[test]
    fn background_is_content_available_only() {
        let job = JobId::new();
        let mut w = wake(WakeKind::Background);
        w.job = Some(job);
        let m = build_message(&reg(PushChannel::Device), &w, 1000).unwrap();
        assert_eq!(m.push_type, "background");
        assert_eq!(m.priority, 5);
        assert!(m.sandbox);
        assert_eq!(m.topic, "app.example.voice");
        assert_eq!(
            m.payload,
            json!({"aps": {"content-available": 1}, "nv": {"kind": "background", "job": job.to_string()}})
        );
    }

    #[test]
    fn alert_carries_only_a_key() {
        let m = build_message(
            &reg(PushChannel::Device),
            &wake(WakeKind::Alert {
                key: AlertKey::TranscriptReady,
            }),
            1000,
        )
        .unwrap();
        assert_eq!(m.push_type, "alert");
        assert_eq!(
            m.payload["aps"]["alert"],
            json!({"loc-key": "NV_TRANSCRIPT_READY"})
        );
        assert_eq!(m.payload["nv"]["key"], "transcript_ready");
        assert_eq!(m.payload["aps"]["mutable-content"], 1);
    }

    #[test]
    fn live_activity_topic_and_state() {
        let m = build_message(
            &reg(PushChannel::LiveActivity),
            &wake(WakeKind::LiveActivity {
                state: JobState::Running,
                position: Some(2),
                end: false,
            }),
            1000,
        )
        .unwrap();
        assert_eq!(m.push_type, "liveactivity");
        assert_eq!(m.topic, "app.example.voice.push-type.liveactivity");
        assert_eq!(m.priority, 5);
        assert_eq!(
            m.payload["aps"]["content-state"],
            json!({"state": "running", "position": 2})
        );
        assert_eq!(m.payload["aps"]["event"], "update");
        let end = build_message(
            &reg(PushChannel::LiveActivity),
            &wake(WakeKind::LiveActivity {
                state: JobState::Done,
                position: None,
                end: true,
            }),
            1000,
        )
        .unwrap();
        assert_eq!(end.priority, 10);
        assert_eq!(end.payload["aps"]["event"], "end");
    }

    #[test]
    fn kind_must_fit_channel() {
        assert!(
            build_message(
                &reg(PushChannel::LiveActivity),
                &wake(WakeKind::Background),
                0
            )
            .is_err()
        );
        let la = WakeKind::LiveActivity {
            state: JobState::Queued,
            position: None,
            end: false,
        };
        assert!(build_message(&reg(PushChannel::Device), &wake(la), 0).is_err());
        let mut w = wake(WakeKind::Background);
        w.collapse_id = Some("x".repeat(65));
        assert!(build_message(&reg(PushChannel::Device), &w, 0).is_err());
    }

    #[test]
    fn jwt_is_es256_and_cached() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let s = JwtSigner::from_pkcs8(pkcs8.as_ref(), "KEYID12345", "TEAMID1234").unwrap();
        let t = s.token(10_000).unwrap();
        let parts: Vec<&str> = t.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header, json!({"alg": "ES256", "kid": "KEYID12345"}));
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims, json!({"iss": "TEAMID1234", "iat": 10_000}));
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 64, "JWS wants r||s, not DER");
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            s.public_key(),
        )
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
        .unwrap();
        // reused within 40 minutes, renewed after
        assert_eq!(s.token(10_000 + 39 * 60).unwrap(), t);
        assert_ne!(s.token(10_000 + 41 * 60).unwrap(), t);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref())
        );
        JwtSigner::from_pem(pem.as_bytes(), "KEYID12345", "TEAMID1234").unwrap();
        assert!(JwtSigner::from_pem(b"not a key", "K", "T").is_err());
    }

    #[test]
    fn apns_answers() {
        assert_eq!(classify(200, ""), SendOutcome::Delivered);
        assert_eq!(classify(410, "Unregistered"), SendOutcome::Gone);
        assert_eq!(classify(400, "BadDeviceToken"), SendOutcome::Gone);
        assert_eq!(classify(429, "TooManyRequests"), SendOutcome::Throttled);
        assert!(matches!(
            classify(400, "BadTopic"),
            SendOutcome::Rejected(_)
        ));
        assert!(matches!(
            classify(503, "ServiceUnavailable"),
            SendOutcome::Failed(_)
        ));
    }

    /// APNs refuses the provider token as expired (it went stale between
    /// two pushes): the push goes once more with a fresh token instead of
    /// being lost.
    #[tokio::test]
    async fn an_expired_provider_token_is_renewed_and_the_push_sent_again() {
        use hyper::service::service_fn;
        use hyper_util::rt::{TokioExecutor, TokioIo};
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let tokens = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = l.accept().await {
                let tokens = tokens.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let tokens = tokens.clone();
                        async move {
                            let auth = req.headers()["authorization"].to_str().unwrap().to_string();
                            let mut t = tokens.lock().unwrap();
                            t.push(auth);
                            let (status, body) = if t.len() == 1 {
                                (403, r#"{"reason":"ExpiredProviderToken"}"#)
                            } else {
                                (200, "")
                            };
                            Ok::<_, std::convert::Infallible>(
                                hyper::Response::builder()
                                    .status(status)
                                    .body(body.to_string())
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let sender = ApnsSender {
            client: http2_client().unwrap(),
            signer: JwtSigner::from_pkcs8(pkcs8.as_ref(), "KEYID12345", "TEAMID1234").unwrap(),
            production_url: url.clone(),
            sandbox_url: url,
        };
        let msg = build_message(&reg(PushChannel::Device), &wake(WakeKind::Background), 0).unwrap();
        assert_eq!(sender.send(&msg, "test").await, SendOutcome::Delivered);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "sent once more");
        assert_ne!(seen[0], seen[1], "with a newly signed token");
    }
}
