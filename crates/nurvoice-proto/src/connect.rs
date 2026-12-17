//! NurVoice Connect: the small optional service for what a phone cannot do
//! alone. No accounts, no content:
//!
//! 1. Push gateway. The app registers its APNs token and gets an anonymous
//!    [`PushHandle`]; it gives the handle to its node (by sync or pairing);
//!    the node asks the gateway to wake the handle ([`WakeHandle`]); the
//!    gateway sends a push without content. It persists only handle -> token,
//!    can bind an activity in memory and throttles per handle. Errors use [`crate::api::ErrorBody`]
//!    (`rate_limited`, `not_found` for a handle that is gone — the node then
//!    forgets it).
//! 2. iroh relay: stock `iroh-relay`, no types here.
//! 3. HTTPS bridge (off by default): a mailbox for iOS background transfers
//!    when the node is not directly reachable. The app encrypts to the
//!    node's bridge key first; the bridge only ever sees a
//!    [`BridgeEnvelope`].
//!
//! The same open-source binary can be self-hosted; only push needs the App
//! Store app's APNs key.

use serde::{Deserialize, Serialize};

use crate::ParseError;
use crate::api::{JobId, JobState};

/// Anonymous push address handed out by the gateway: 128 random bits as
/// base32 (26 characters). Whoever holds it can wake the app, nothing more.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PushHandle(pub String);

/// Where a node sends a paired client's pushes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum PushTarget {
    /// A handle the app got from a NurVoice Connect gateway.
    Connect {
        handle: PushHandle,
        /// Base URL of the gateway that issued the handle; `None` uses the
        /// node's configured gateway.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway: Option<String>,
    },
    /// The app's APNs device token (hex), for an own app build whose `.p8`
    /// key the node has.
    Apns {
        token: String,
        #[serde(default)]
        sandbox: bool,
    },
}

/// `PUT /v1/push` on a node: the calling client's push targets, replacing
/// what it registered before (empty: no pushes).
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PushTargets {
    pub targets: Vec<PushTarget>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushPlatform {
    Apns,
    /// Development builds (APNs sandbox environment).
    ApnsSandbox,
}

/// Which iOS token is registered: the app's device token, or the push token
/// of one Live Activity (each gets its own handle).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushChannel {
    #[default]
    Device,
    LiveActivity,
}

/// `POST /connect/v1/push/register`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PushRegister {
    pub platform: PushPlatform,
    #[serde(default)]
    pub channel: PushChannel,
    /// APNs token as hex.
    pub token: String,
    /// APNs topic: the app's bundle id (Live Activity: the gateway appends
    /// `.push-type.liveactivity`).
    pub topic: String,
    /// Re-registration after a token change keeps the handle: the old handle
    /// as proof of possession.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PushHandle>,
    /// App Attest attestation object (base64) as proof of a genuine app
    /// instead of accounts; the gateway ignores, logs or requires it
    /// (`[attest] mode` of NurVoice Connect).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<String>,
}

/// `POST /connect/v1/push/activity`: end the recording's activity when
/// the node reports the jobs. Neither token is shared with the node.
#[derive(Serialize, Deserialize)]
pub struct BindActivity {
    pub handle: PushHandle,
    pub device_token: String,
    pub activity_token: String,
    pub jobs: Vec<JobId>,
}

/// Answer of the registration.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PushRegistered {
    pub handle: PushHandle,
    /// Wakes per hour the gateway forwards for this handle.
    pub limit_per_hour: u32,
}

/// What the app shows for an alert push. The text is in the app
/// (localized), never in the push.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKey {
    /// "Transkript fertig".
    TranscriptReady,
    JobFailed,
    /// Sync conflicts to look at.
    SyncConflict,
}

/// The push to send.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WakeKind {
    /// Silent `content-available` push: the app wakes and fetches.
    Background,
    /// Visible notification with a fixed, app-localized text.
    Alert { key: AlertKey },
    /// Live Activity update (handle registered with
    /// [`PushChannel::LiveActivity`]); only a state, no text.
    LiveActivity {
        state: JobState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        position: Option<u32>,
        /// End the activity.
        #[serde(default)]
        end: bool,
    },
}

/// `POST /connect/v1/push/wake`, sent by a node.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct WakeHandle {
    pub handle: PushHandle,
    #[serde(flatten)]
    pub kind: WakeKind,
    /// The job the push is about, so the app knows what to fetch; the only
    /// payload besides the kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobId>,
    /// APNs collapse id: newer pushes with the same id replace older ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_id: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct WakeResult {
    /// APNs accepted it (not: the phone received it).
    pub delivered: bool,
}

// --- bridge ---------------------------------------------------------------

/// Magic of a [`BridgeEnvelope`].
pub const BRIDGE_MAGIC: &[u8; 4] = b"NVB1";

/// Cipher suites of the bridge envelope.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum BridgeCipher {
    /// Ephemeral X25519 with the recipient's static key (the node's bridge
    /// key for uploads, the app's reply key for results). Results are also
    /// authenticated by the node: the input key material is
    /// `DH(ephemeral, recipient) || DH(node bridge key, recipient)`, the salt
    /// gets the node's bridge public key appended and the info is
    /// `nurvoice bridge v1 static`; uploads use `DH(ephemeral, recipient)`
    /// with info `nurvoice bridge v1`. HKDF-SHA256 (salt: the ephemeral
    /// public key followed by the recipient key) gives a 32-byte key for
    /// XChaCha20-Poly1305 in chunks: chunk i (from 0) uses the nonce
    /// `prefix(19) || i as u32 BE || last` with `last` = 1 on the final
    /// chunk, else 0, and the associated data `utf8(job_id) || 0x00 ||
    /// utf8(object_name)` (object name `{job}.upload` or `{job}.result`).
    /// Implementation: the `nurvoice-bridge` crate (app core and node).
    X25519XChaCha20Poly1305 = 1,
}

/// Header of an end-to-end encrypted object on the bridge. Binary layout
/// (all integers little endian unless stated):
///
/// | bytes | field |
/// |---|---|
/// | 4 | magic `NVB1` |
/// | 1 | [`BridgeCipher`] |
/// | 32 | sender's ephemeral X25519 public key |
/// | 19 | nonce prefix |
/// | 4 | plaintext chunk size (every chunk but the last; 0 = one chunk) |
/// | ... | ciphertext chunks, each its plaintext length + 16-byte tag |
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BridgeEnvelope {
    pub cipher: BridgeCipher,
    pub ephemeral_key: [u8; 32],
    pub nonce_prefix: [u8; 19],
    pub chunk_size: u32,
}

impl BridgeEnvelope {
    pub const HEADER_LEN: usize = 4 + 1 + 32 + 19 + 4;
    /// Poly1305 tag per chunk.
    pub const TAG_LEN: usize = 16;

    pub fn header_bytes(&self) -> [u8; Self::HEADER_LEN] {
        let mut b = [0u8; Self::HEADER_LEN];
        b[..4].copy_from_slice(BRIDGE_MAGIC);
        b[4] = self.cipher as u8;
        b[5..37].copy_from_slice(&self.ephemeral_key);
        b[37..56].copy_from_slice(&self.nonce_prefix);
        b[56..60].copy_from_slice(&self.chunk_size.to_le_bytes());
        b
    }

    /// Parses the header; returns it and the offset of the first chunk.
    pub fn parse_header(b: &[u8]) -> Result<(Self, usize), ParseError> {
        let h = b
            .get(..Self::HEADER_LEN)
            .ok_or_else(|| ParseError::new("bridge: short header"))?;
        if &h[..4] != BRIDGE_MAGIC {
            return Err(ParseError::new("bridge: bad magic"));
        }
        let cipher = match h[4] {
            1 => BridgeCipher::X25519XChaCha20Poly1305,
            _ => return Err(ParseError::new("bridge: unknown cipher")),
        };
        Ok((
            BridgeEnvelope {
                cipher,
                ephemeral_key: h[5..37].try_into().unwrap(),
                nonce_prefix: h[37..56].try_into().unwrap(),
                chunk_size: u32::from_le_bytes(h[56..60].try_into().unwrap()),
            },
            Self::HEADER_LEN,
        ))
    }
}

/// What a bridge object carries (the last path segment is
/// `{id}.{kind}`, e.g. `0192....upload`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeObjectKind {
    /// Audio plus a JSON header (the [`crate::api::TranscriptionRequest`],
    /// the reply key and a proof of the sending client's pairing token),
    /// app -> node; `nurvoice_bridge::UploadHeader`.
    Upload,
    /// A [`crate::api::Job`] with result, node -> app.
    Result,
    /// A [`crate::api::Job`] that waits (state queued, `retry_after_s`, the
    /// reason in `error`), node -> app: a cloud node left the upload in its
    /// mailbox for a used-up day. `.result` is written once, so the interim
    /// state has a name of its own; the final result replaces it for the app.
    Wait,
}

/// The mailbox name of a node on the bridge: hex of the first 16 bytes of
/// SHA-256 over the node's bridge public key (32 hex characters).
#[cfg(feature = "hash")]
pub fn bridge_mailbox(bridge_key: &[u8; 32]) -> String {
    let h = crate::sync::BlobHash::of(bridge_key).to_string();
    h[..32].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_json_shape() {
        let w = WakeHandle {
            handle: PushHandle("ABCDEFGHIJKLMNOPQRSTUVWXYZ".into()),
            kind: WakeKind::Alert {
                key: AlertKey::TranscriptReady,
            },
            job: None,
            collapse_id: None,
        };
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"handle":"ABCDEFGHIJKLMNOPQRSTUVWXYZ","kind":"alert","key":"transcript_ready"})
        );
        assert_eq!(serde_json::from_value::<WakeHandle>(v).unwrap(), w);

        let l = WakeHandle {
            handle: PushHandle("H".into()),
            kind: WakeKind::LiveActivity {
                state: JobState::Running,
                position: None,
                end: false,
            },
            job: Some(JobId::new()),
            collapse_id: Some("c".into()),
        };
        let s = serde_json::to_string(&l).unwrap();
        assert_eq!(serde_json::from_str::<WakeHandle>(&s).unwrap(), l);
        let b = serde_json::to_string(&WakeHandle {
            kind: WakeKind::Background,
            ..l
        })
        .unwrap();
        assert!(b.contains(r#""kind":"background""#));
    }

    #[test]
    fn register_json() {
        let r = PushRegister {
            platform: PushPlatform::ApnsSandbox,
            channel: PushChannel::LiveActivity,
            token: "ab".repeat(32),
            topic: "app.example.nurvoice".into(),
            previous: None,
            attestation: None,
        };
        let s = serde_json::to_string(&r).unwrap();
        assert!(
            s.contains(r#""platform":"apns_sandbox""#)
                && s.contains(r#""channel":"live_activity""#)
        );
        assert_eq!(serde_json::from_str::<PushRegister>(&s).unwrap(), r);
    }

    #[test]
    fn bridge_header_round_trip() {
        let e = BridgeEnvelope {
            cipher: BridgeCipher::X25519XChaCha20Poly1305,
            ephemeral_key: [3; 32],
            nonce_prefix: [4; 19],
            chunk_size: 1 << 20,
        };
        let mut b = e.header_bytes().to_vec();
        b.extend_from_slice(b"cipher");
        let (back, off) = BridgeEnvelope::parse_header(&b).unwrap();
        assert_eq!(back, e);
        assert_eq!(&b[off..], b"cipher");
        assert!(BridgeEnvelope::parse_header(&b[..10]).is_err());
        b[4] = 9;
        assert!(BridgeEnvelope::parse_header(&b).is_err());
    }

    #[cfg(feature = "hash")]
    #[test]
    fn mailbox_is_32_hex() {
        let m = bridge_mailbox(&[1; 32]);
        assert_eq!(m.len(), 32);
        assert!(m.bytes().all(|c| c.is_ascii_hexdigit()));
    }
}
