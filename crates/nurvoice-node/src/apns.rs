//! Notification stage 2: APNs directly from the node, for an own app build
//! with its own key (`AuthKey_<id>.p8` from the Apple developer account).
//!
//! Token-based authentication: an ES256 JWT signed with the `.p8` key,
//! reused for 50 minutes (Apple accepts 20 to 60). One HTTP/2 connection
//! per push; a node sends a handful a day and keeps nothing open.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::{TokioExecutor, TokioIo};
use nurvoice_proto::api::JobId;
use nurvoice_proto::connect::{AlertKey, WakeKind};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use rustls::ClientConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};
use serde_json::{Value, json};

const HOST: &str = "api.push.apple.com";
const SANDBOX_HOST: &str = "api.sandbox.push.apple.com";
const JWT_REUSE_S: u64 = 50 * 60;
const TIMEOUT: Duration = Duration::from_secs(15);

/// The key of an own app build. The `.p8` stays a file; only its path is
/// configured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApnsConfig {
    pub key_path: PathBuf,
    /// The 10-character key id.
    pub key_id: String,
    pub team_id: String,
    /// The app's bundle id.
    pub topic: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApnsError {
    /// The token is no longer valid for this app (410, `BadDeviceToken`,
    /// `Unregistered`, `DeviceTokenNotForTopic`): forget it.
    Gone,
    /// APNs answered with an error status and reason.
    Rejected(u16, String),
    /// Connection, TLS or timeout.
    Transport(String),
}

impl std::fmt::Display for ApnsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApnsError::Gone => f.write_str("device token is gone"),
            ApnsError::Rejected(s, r) => write!(f, "APNs rejected the push: {s} {r}"),
            ApnsError::Transport(e) => write!(f, "APNs transport: {e}"),
        }
    }
}

impl std::error::Error for ApnsError {}

pub struct ApnsClient {
    cfg: ApnsConfig,
    key: EcdsaKeyPair,
    rng: SystemRandom,
    tls: Arc<ClientConfig>,
    jwt: Mutex<Option<(u64, String)>>,
}

impl std::fmt::Debug for ApnsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApnsClient")
            .field("key_id", &self.cfg.key_id)
            .field("topic", &self.cfg.topic)
            .finish_non_exhaustive()
    }
}

fn io_err(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::other(msg.into())
}

impl ApnsClient {
    /// Reads the `.p8` key and prepares TLS with the system's trust store.
    pub fn new(cfg: ApnsConfig) -> std::io::Result<Self> {
        let pem = std::fs::read(&cfg.key_path)?;
        Self::with_key_pem(cfg, &pem)
    }

    pub fn with_key_pem(cfg: ApnsConfig, pem: &[u8]) -> std::io::Result<Self> {
        let der = PrivatePkcs8KeyDer::from_pem_slice(pem)
            .map_err(|e| io_err(format!("APNs key is not a PKCS#8 PEM: {e}")))?;
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            der.secret_pkcs8_der(),
            &rng,
        )
        .map_err(|e| io_err(format!("APNs key is not a P-256 key: {e}")))?;
        #[allow(deprecated)] // see the ring note in nurvoice-connect/src/lib.rs
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = {
            use rustls_platform_verifier::BuilderVerifierExt;
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| io_err(e.to_string()))?
                .with_platform_verifier()
                .map_err(|e| io_err(e.to_string()))?
                .with_no_client_auth()
        };
        tls.alpn_protocols = vec![b"h2".to_vec()];
        Ok(Self {
            cfg,
            key,
            rng,
            tls: Arc::new(tls),
            jwt: Mutex::new(None),
        })
    }

    /// The provider token for `now_s`, signed anew after 50 minutes.
    pub fn jwt(&self, now_s: u64) -> Result<String, ApnsError> {
        let mut cache = self.jwt.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((iat, tok)) = cache.as_ref()
            && now_s.saturating_sub(*iat) < JWT_REUSE_S
        {
            return Ok(tok.clone());
        }
        let header = json!({"alg": "ES256", "kid": self.cfg.key_id});
        let claims = json!({"iss": self.cfg.team_id, "iat": now_s});
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let sig = self
            .key
            .sign(&self.rng, input.as_bytes())
            .map_err(|_| ApnsError::Transport("signing the provider token failed".into()))?;
        let tok = format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()));
        *cache = Some((now_s, tok.clone()));
        Ok(tok)
    }

    fn forget_jwt(&self) {
        *self.jwt.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Sends one push to a device token (hex).
    pub async fn send(
        &self,
        token: &str,
        sandbox: bool,
        kind: &WakeKind,
        job: Option<JobId>,
    ) -> Result<(), ApnsError> {
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApnsError::Gone);
        }
        let now_s = crate::queue::now_ms() / 1000;
        let push = Push::new(&self.cfg.topic, kind, job, now_s);
        let host = if sandbox { SANDBOX_HOST } else { HOST };
        let once = async |jwt: String| match tokio::time::timeout(TIMEOUT, self.post(host, token, &jwt, &push)).await {
            Err(_) => Err(ApnsError::Transport("timeout".into())),
            Ok(r) => r,
        };
        match once(self.jwt(now_s)?).await {
            Err(ApnsError::Rejected(403, reason)) if reason == "ExpiredProviderToken" => {
                // the push itself was fine: once more with a fresh token,
                // so it is not lost to the token's age
                self.forget_jwt();
                once(self.jwt(now_s)?).await
            }
            r => r,
        }
    }

    async fn post(&self, host: &str, token: &str, jwt: &str, push: &Push) -> Result<(), ApnsError> {
        let t = |e: &dyn std::fmt::Display| ApnsError::Transport(e.to_string());
        let tcp = tokio::net::TcpStream::connect((host, 443))
            .await
            .map_err(|e| t(&e))?;
        let name = ServerName::try_from(host.to_string()).map_err(|e| t(&e))?;
        let tls = tokio_rustls::TlsConnector::from(self.tls.clone())
            .connect(name, tcp)
            .await
            .map_err(|e| t(&e))?;
        let (mut send, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .map_err(|e| t(&e))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = Request::post(format!("https://{host}/3/device/{token}"))
            .header("authorization", format!("bearer {jwt}"))
            .header("apns-topic", &push.topic)
            .header("apns-push-type", push.push_type)
            .header("apns-priority", push.priority.to_string())
            .header("content-type", "application/json");
        if let Some(c) = &push.collapse_id {
            req = req.header("apns-collapse-id", c);
        }
        let req = req
            .body(Full::new(Bytes::from(push.payload.to_string())))
            .map_err(|e| t(&e))?;
        let resp = send.send_request(req).await.map_err(|e| t(&e))?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        let body = resp
            .into_body()
            .collect()
            .await
            .map(|b| b.to_bytes())
            .unwrap_or_default();
        let reason = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("reason")?.as_str().map(str::to_string))
            .unwrap_or_default();
        if status == 410
            || matches!(
                reason.as_str(),
                "BadDeviceToken" | "Unregistered" | "DeviceTokenNotForTopic"
            )
        {
            return Err(ApnsError::Gone);
        }
        Err(ApnsError::Rejected(status, reason))
    }
}

/// One APNs request: headers and JSON payload. No transcript text, only
/// the app-localized key, the job id and a Live Activity state.
#[derive(Debug, Clone, PartialEq)]
pub struct Push {
    pub topic: String,
    pub push_type: &'static str,
    pub priority: u8,
    pub collapse_id: Option<String>,
    pub payload: Value,
}

impl Push {
    pub fn new(app_topic: &str, kind: &WakeKind, job: Option<JobId>, now_s: u64) -> Self {
        let job_s = job.map(|j| j.to_string());
        let mut push = match kind {
            WakeKind::Background => Push {
                topic: app_topic.into(),
                push_type: "background",
                priority: 5,
                collapse_id: None,
                payload: json!({"aps": {"content-available": 1}}),
            },
            WakeKind::Alert { key } => {
                let name = serde_json::to_value(key).unwrap_or(Value::Null);
                Push {
                    topic: app_topic.into(),
                    push_type: "alert",
                    priority: 10,
                    collapse_id: job_s.clone(),
                    // the same shape NurVoice Connect sends, so the app reads both alike
                    payload: json!({
                        "aps": {
                            "alert": {"loc-key": alert_loc_key(*key)},
                            "sound": "default",
                            // also wakes the app in the background, so the
                            // result is there before the alert is tapped
                            "content-available": 1,
                            "mutable-content": 1,
                        },
                        "nv": {"kind": "alert", "key": name},
                    }),
                }
            }
            WakeKind::LiveActivity {
                state,
                position,
                end,
            } => {
                let mut cs = json!({"state": state});
                if let Some(p) = position {
                    cs["position"] = json!(p);
                }
                Push {
                    topic: format!("{app_topic}.push-type.liveactivity"),
                    push_type: "liveactivity",
                    priority: 10,
                    collapse_id: None,
                    payload: json!({"aps": {
                        "timestamp": now_s,
                        "event": if *end { "end" } else { "update" },
                        "content-state": cs,
                    }}),
                }
            }
        };
        if let Some(j) = job_s {
            push.payload["nv"]["job"] = json!(j);
        }
        push
    }
}

/// APNs `loc-key` of an alert; the app's string catalog holds the text.
/// The same keys as NurVoice Connect.
pub fn alert_loc_key(key: AlertKey) -> &'static str {
    match key {
        AlertKey::TranscriptReady => "NV_TRANSCRIPT_READY",
        AlertKey::JobFailed => "NV_JOB_FAILED",
        AlertKey::SyncConflict => "NV_SYNC_CONFLICT",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::JobState;
    use nurvoice_proto::connect::AlertKey;
    use ring::signature::{ECDSA_P256_SHA256_FIXED, KeyPair, UnparsedPublicKey};

    fn client() -> ApnsClient {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref())
        );
        let cfg = ApnsConfig {
            key_path: PathBuf::new(),
            key_id: "ABC123DEFG".into(),
            team_id: "TEAM123456".into(),
            topic: "app.example.voice".into(),
        };
        ApnsClient::with_key_pem(cfg, pem.as_bytes()).unwrap()
    }

    #[test]
    fn jwt_is_es256_and_verifies() {
        let c = client();
        let tok = c.jwt(1_700_000_000).unwrap();
        let parts: Vec<&str> = tok.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header, json!({"alg": "ES256", "kid": "ABC123DEFG"}));
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            claims,
            json!({"iss": "TEAM123456", "iat": 1_700_000_000u64})
        );
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 64);
        let public = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, c.key.public_key().as_ref());
        public
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .unwrap();
        // reused within 50 minutes, renewed after
        assert_eq!(c.jwt(1_700_000_000 + 49 * 60).unwrap(), tok);
        assert_ne!(c.jwt(1_700_000_000 + 51 * 60).unwrap(), tok);
    }

    #[test]
    fn payloads_carry_no_text() {
        let job = JobId::new();
        let p = Push::new(
            "app.x",
            &WakeKind::Alert {
                key: AlertKey::TranscriptReady,
            },
            Some(job),
            5,
        );
        assert_eq!(p.push_type, "alert");
        assert_eq!(p.topic, "app.x");
        assert_eq!(
            p.payload,
            json!({
                "aps": {
                    "alert": {"loc-key": "NV_TRANSCRIPT_READY"},
                    "sound": "default",
                    "content-available": 1,
                    "mutable-content": 1,
                },
                "nv": {"kind": "alert", "key": "transcript_ready", "job": job.to_string()},
            })
        );
        let p = Push::new(
            "app.x",
            &WakeKind::LiveActivity {
                state: JobState::Queued,
                position: Some(2),
                end: false,
            },
            None,
            5,
        );
        assert_eq!(p.topic, "app.x.push-type.liveactivity");
        assert_eq!(
            p.payload,
            json!({"aps": {"timestamp": 5, "event": "update", "content-state": {"state": "queued", "position": 2}}})
        );
        let p = Push::new("app.x", &WakeKind::Background, None, 5);
        assert_eq!((p.push_type, p.priority), ("background", 5));
    }

    #[test]
    fn rejects_a_key_that_is_not_pkcs8() {
        let cfg = client().cfg.clone();
        assert!(ApnsClient::with_key_pem(cfg, b"not a key").is_err());
    }
}
