//! Grants ("Zusage"): a short-lived permission, signed by the gate in
//! NurVoice Connect, for one device key to use the cloud.
//!
//! A grant carries who it is for (`device_key`), which allowance it draws on
//! (`anchor` + `bucket`), what kind of allowance that is (`class`) and which
//! processor serves it. It carries no quantities: limits live at the node
//! that checks the grant, so a change there takes effect at once.
//!
//! Token format: `base64url(payload) "." base64url(signature)`, no padding.
//! `payload` is the JSON of [`Grant`]; the Ed25519 signature covers
//! [`SIGN_LABEL`] followed by the payload bytes exactly as sent, so nothing
//! has to be canonicalized on the way. The verifier checks the signature
//! first and only then reads the payload.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Signer};
pub use ed25519_dalek::{SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

/// Grant payload version understood by this code.
pub const GRANT_VERSION: u8 = 1;

/// Domain separation: a grant signature is never valid for another message.
pub const SIGN_LABEL: &[u8] = b"nurvoice-grant-v1\0";

/// Seconds a grant's `issued_at` may lie in the future (clock skew between
/// the gate and a node).
pub const FUTURE_SKEW_S: i64 = 300;

/// What an allowance hangs on. A bucket is never just an id: the same
/// identifier under another anchor is another bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnchorKind {
    /// Apple's `appTransactionID` (one per Apple account and app).
    Apple,
    Google,
    License,
}

impl AnchorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AnchorKind::Apple => "apple",
            AnchorKind::Google => "google",
            AnchorKind::License => "license",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "apple" => Some(AnchorKind::Apple),
            "google" => Some(AnchorKind::Google),
            "license" => Some(AnchorKind::License),
            _ => None,
        }
    }
}

impl std::fmt::Display for AnchorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The kind of allowance a grant draws on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrantClass {
    /// TestFlight testers.
    Beta,
    /// The App Review team after the store launch.
    Review,
    /// One-time free sample.
    Trial,
    Subscription,
    Pack,
}

impl GrantClass {
    pub fn as_str(self) -> &'static str {
        match self {
            GrantClass::Beta => "beta",
            GrantClass::Review => "review",
            GrantClass::Trial => "trial",
            GrantClass::Subscription => "subscription",
            GrantClass::Pack => "pack",
        }
    }

    /// Classes that stand for a purchase.
    pub fn is_paid(self) -> bool {
        matches!(self, GrantClass::Subscription | GrantClass::Pack)
    }
}

impl std::fmt::Display for GrantClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Length of a bucket and of a device key in hex digits.
const HEX32: usize = 64;

/// The key of an allowance: anchor kind plus the HMAC of the anchor's value
/// (64 lower-case hex digits). `Display` is the full `anchor:bucket`, for
/// maps and databases; logs and error reports use [`BucketId::label`].
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BucketId {
    pub anchor: AnchorKind,
    pub bucket: String,
}

impl BucketId {
    pub fn new(anchor: AnchorKind, bucket: impl Into<String>) -> Self {
        Self {
            anchor,
            bucket: bucket.into(),
        }
    }

    /// `anchor:` and the first 8 characters of the bucket: a tag for logs
    /// that finds a user again but proves nothing.
    pub fn label(&self) -> String {
        let n = self.bucket.len().min(8);
        format!("{}:{}", self.anchor, &self.bucket[..n])
    }
}

impl std::fmt::Display for BucketId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.anchor, self.bucket)
    }
}

/// Prints the label only, so a `{:?}` in a log line cannot leak a bucket.
impl std::fmt::Debug for BucketId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BucketId({})", self.label())
    }
}

/// The signed statement. Field names are the wire names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// [`GRANT_VERSION`].
    pub v: u8,
    pub anchor: AnchorKind,
    /// HMAC-SHA256 of the anchor's value under the gate's secret, 64 hex.
    pub bucket: String,
    pub class: GrantClass,
    /// Who computes: `"media"`, `"groq"`, ...
    pub processor: String,
    /// The device's Ed25519 public key (its iroh key), 64 hex.
    pub device_key: String,
    /// Unix seconds.
    pub issued_at: i64,
    pub expires_at: i64,
    /// SHA-256 (hex) of the receipt the grant was issued against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_hash: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantError {
    /// Not a token, not base64url, not JSON of a grant, or fields of the
    /// wrong shape.
    Malformed,
    /// No trusted key signed it.
    BadSignature,
    /// A payload version this code does not know.
    Version(u8),
    Expired,
    /// Issued before the node's `not_before`: revoked wholesale.
    BeforeNotBefore,
    /// Issued in the future beyond [`FUTURE_SKEW_S`].
    FromFuture,
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GrantError::Malformed => f.write_str("malformed grant"),
            GrantError::BadSignature => f.write_str("grant signature is not valid"),
            GrantError::Version(v) => write!(f, "unknown grant version {v}"),
            GrantError::Expired => f.write_str("grant has expired"),
            GrantError::BeforeNotBefore => f.write_str("grant was issued before the cut-off"),
            GrantError::FromFuture => f.write_str("grant is issued in the future"),
        }
    }
}

impl std::error::Error for GrantError {}

/// A grant as signed: the exact payload bytes and the signature over them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedGrant {
    pub grant_bytes: Vec<u8>,
    pub sig: [u8; 64],
}

impl SignedGrant {
    /// `base64url(payload).base64url(sig)`.
    pub fn to_token(&self) -> String {
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&self.grant_bytes),
            URL_SAFE_NO_PAD.encode(self.sig)
        )
    }

    pub fn from_token(token: &str) -> Result<Self, GrantError> {
        let (payload, sig) = token.trim().split_once('.').ok_or(GrantError::Malformed)?;
        let grant_bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| GrantError::Malformed)?;
        let sig: [u8; 64] = URL_SAFE_NO_PAD
            .decode(sig)
            .map_err(|_| GrantError::Malformed)?
            .try_into()
            .map_err(|_| GrantError::Malformed)?;
        Ok(Self { grant_bytes, sig })
    }

    /// True when `key` signed these bytes (strict: no malleable signatures).
    fn signed_by(&self, key: &VerifyingKey) -> bool {
        let mut msg = Vec::with_capacity(SIGN_LABEL.len() + self.grant_bytes.len());
        msg.extend_from_slice(SIGN_LABEL);
        msg.extend_from_slice(&self.grant_bytes);
        key.verify_strict(&msg, &Signature::from_bytes(&self.sig))
            .is_ok()
    }
}

impl Grant {
    /// Signs the grant as the gate. Serialization of this struct cannot fail.
    pub fn sign(&self, key: &SigningKey) -> SignedGrant {
        let grant_bytes = serde_json::to_vec(self).expect("a grant is plain data");
        let mut msg = Vec::with_capacity(SIGN_LABEL.len() + grant_bytes.len());
        msg.extend_from_slice(SIGN_LABEL);
        msg.extend_from_slice(&grant_bytes);
        let sig = key.sign(&msg).to_bytes();
        SignedGrant { grant_bytes, sig }
    }

    /// The bucket this grant draws on.
    pub fn bucket_id(&self) -> BucketId {
        BucketId::new(self.anchor, self.bucket.clone())
    }

    /// The device key as bytes (checked by [`verify`]).
    pub fn device_key_bytes(&self) -> Option<[u8; 32]> {
        crate::pairing::parse_hex32(&self.device_key)
    }
}

/// Checks a token: signature by one of `keys` (several during a key
/// rotation), payload version and shape, expiry at `now`, and
/// `issued_at >= not_before` (the node's emergency cut-off; 0 for none).
/// All times are Unix seconds.
pub fn verify(
    token: &str,
    keys: &[VerifyingKey],
    now: i64,
    not_before: i64,
) -> Result<Grant, GrantError> {
    let signed = SignedGrant::from_token(token)?;
    if !keys.iter().any(|k| signed.signed_by(k)) {
        return Err(GrantError::BadSignature);
    }
    let grant: Grant =
        serde_json::from_slice(&signed.grant_bytes).map_err(|_| GrantError::Malformed)?;
    if grant.v != GRANT_VERSION {
        return Err(GrantError::Version(grant.v));
    }
    if grant.bucket.len() != HEX32
        || !grant.bucket.bytes().all(|b| b.is_ascii_hexdigit())
        || grant.device_key_bytes().is_none()
    {
        return Err(GrantError::Malformed);
    }
    if grant.expires_at <= now {
        return Err(GrantError::Expired);
    }
    if grant.issued_at < not_before {
        return Err(GrantError::BeforeNotBefore);
    }
    if grant.issued_at > now.saturating_add(FUTURE_SKEW_S) {
        return Err(GrantError::FromFuture);
    }
    Ok(grant)
}

// --- Issuing request ------------------------------------------------------

/// `POST` [`crate::endpoints::CONNECT_GRANT`]. Exactly one of `attestation`
/// (the first time this App Attest key is seen) and `assertion`.
///
/// Both are made over `clientDataHash = SHA-256(`[`client_data`]`)`, which
/// binds the device key, the receipt and the time into the signed data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRequest {
    /// The App Attest key id: standard base64 of SHA-256 of the key's public
    /// key, as `DCAppAttestService` returns it.
    pub key_id: String,
    /// Standard base64 of the CBOR attestation object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<String>,
    /// Standard base64 of the CBOR assertion object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assertion: Option<String>,
    /// The signed AppTransaction (`AppTransaction.shared`,
    /// `jwsRepresentation`).
    pub app_transaction: String,
    /// The device's Ed25519 public key, 64 hex.
    pub device_key: String,
    /// Unix seconds when the request was made; accepted within 24 h.
    pub timestamp: i64,
    /// `AppStore.deviceVerificationID` of this device (a UUID string).
    /// Part of the signed [`client_data`]; on a first attestation the gate
    /// also checks it against the AppTransaction's `deviceVerification`, so
    /// the receipt only works from the device it was issued to.
    pub device_verification_id: String,
    /// The signed StoreKit 2 transactions the device holds
    /// (`Transaction.currentEntitlements`, each `jwsRepresentation`). The
    /// gate reads them for a subscription; any that does not hold is
    /// ignored and the grant is the free one. At most
    /// [`MAX_TRANSACTIONS`]. Not part of [`client_data`]: Apple's
    /// signature and the `appTransactionId` inside bind them to the
    /// installation, not to this request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transactions: Vec<String>,
}

/// Most transactions a grant request may carry; more is a 400.
pub const MAX_TRANSACTIONS: usize = 4;

/// The answer of [`crate::endpoints::CONNECT_GRANT_FORGET`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetResponse {
    /// Attest keys the gate dropped for this installation.
    pub keys_removed: u32,
}

/// The answer: the grant and when it ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantResponse {
    /// The token, see the module documentation.
    pub grant: String,
    pub expires_at: i64,
    pub class: GrantClass,
}

/// `GET` [`crate::endpoints::CONNECT_GRANT_KEY`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateKey {
    pub v: u8,
    /// The gate's Ed25519 public key, 64 hex.
    pub key: String,
    /// The gate's emergency cut-off, when configured; a node may use the
    /// later of this and its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
}

/// The data an App Attest attestation or assertion is made over (v2):
/// `"nurvoice-grant-request-v2\0" || device_key(32) ||
/// SHA-256(app_transaction JWS bytes)(32) || timestamp (u64, big endian) ||
/// lowercase(device_verification_id)` (the UUID string as ASCII/UTF-8, 36
/// bytes, last field, no terminator).
/// The client hands `SHA-256` of this to App Attest as `clientDataHash`.
#[cfg(feature = "hash")]
pub fn client_data(
    device_key: &[u8; 32],
    app_transaction: &str,
    timestamp: i64,
    device_verification_id: &str,
) -> Vec<u8> {
    const LABEL: &[u8] = b"nurvoice-grant-request-v2\0";
    let mut out = Vec::with_capacity(LABEL.len() + 32 + 32 + 8 + 36);
    out.extend_from_slice(LABEL);
    out.extend_from_slice(device_key);
    out.extend_from_slice(&crate::sync::BlobHash::of(app_transaction.as_bytes()).0);
    out.extend_from_slice(&(timestamp as u64).to_be_bytes());
    out.extend_from_slice(device_verification_id.to_lowercase().as_bytes());
    out
}

// --- Presenting a grant ---------------------------------------------------

/// `Authorization: Grant <token>` carries a grant; `Bearer` stays the
/// paired clients' scheme.
pub const AUTH_SCHEME: &str = "Grant";
/// Unix seconds (decimal) a device-signed request was made at.
pub const HEADER_DEVICE_TIME: &str = "x-nurvoice-device-time";
/// 128 hex digits: the device key's Ed25519 signature, see
/// [`request_message`] and [`put_message`].
pub const HEADER_DEVICE_SIG: &str = "x-nurvoice-device-sig";
/// How far a device-signed request's time may be from the checker's clock.
pub const DEVICE_SIG_WINDOW_S: i64 = 300;
/// How far a put into the gated cloud mailbox may be signed from Connect's
/// clock: wide, since a background upload can start long after the app
/// signed it.
pub const CLOUD_PUT_WINDOW_S: i64 = 3600;
/// The message of the gate's 401 for an assertion by a key it does not know
/// (or knows only for another bucket): the app attests a fresh key. Other
/// 401 answers carry other messages and do not make it attest again.
pub const MSG_UNKNOWN_KEY: &str = "unknown key";
/// The message of the 401 for a put signed too long ago (or ahead): the
/// upload is signed again, the grant is not at fault.
pub const MSG_STALE_TIME: &str = "upload time outside window";
/// The `param` of the failed result a node puts into the app's mailbox when
/// it refuses the grant of an upload (401 or 403): how the app tells that
/// from any other failure.
pub const PARAM_GRANT_REFUSED: &str = "cloud_grant";

const REQUEST_LABEL: &[u8] = b"nurvoice-cloud-request-v1\0";
const PUT_LABEL: &[u8] = b"nurvoice-cloud-put-v1\0";

/// SHA-256 of the token text: what device signatures bind the grant by.
#[cfg(feature = "hash")]
pub fn token_hash(token: &str) -> [u8; 32] {
    crate::sync::BlobHash::of(token.trim().as_bytes()).0
}

/// What a device signs to use a grant on a node's HTTP API without an iroh
/// connection (which would prove the key itself): `REQUEST_LABEL ||
/// method || 0 || path_and_query || 0 || content_length (decimal, 0 when
/// there is none) || 0 || time (decimal) || 0 || SHA-256(token)`.
/// The body is not hashed (it streams in after the check); the signature
/// is good for [`DEVICE_SIG_WINDOW_S`] only.
#[cfg(feature = "hash")]
pub fn request_message(
    method: &str,
    path_and_query: &str,
    content_length: u64,
    time: i64,
    token: &str,
) -> Vec<u8> {
    let mut m = REQUEST_LABEL.to_vec();
    for part in [method, path_and_query] {
        m.extend_from_slice(part.as_bytes());
        m.push(0);
    }
    m.extend_from_slice(content_length.to_string().as_bytes());
    m.push(0);
    m.extend_from_slice(time.to_string().as_bytes());
    m.push(0);
    m.extend_from_slice(&token_hash(token));
    m
}

/// What a device signs to put an object into a gated bridge mailbox:
/// `PUT_LABEL || mailbox || 0 || object || 0 || time (decimal) || 0 ||
/// SHA-256(token)`.
#[cfg(feature = "hash")]
pub fn put_message(mailbox: &str, object: &str, time: i64, token: &str) -> Vec<u8> {
    let mut m = PUT_LABEL.to_vec();
    for part in [mailbox, object] {
        m.extend_from_slice(part.as_bytes());
        m.push(0);
    }
    m.extend_from_slice(time.to_string().as_bytes());
    m.push(0);
    m.extend_from_slice(&token_hash(token));
    m
}

/// The device's Ed25519 signature over `msg`.
pub fn sign_message(key: &SigningKey, msg: &[u8]) -> [u8; 64] {
    key.sign(msg).to_bytes()
}

/// True when `device_key` (32 bytes) signed `msg` (strict).
pub fn verify_message(device_key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(device_key)
        .is_ok_and(|k| k.verify_strict(msg, &Signature::from_bytes(sig)).is_ok())
}

/// Lower-case hex of a 64-byte signature.
pub fn sig_hex(sig: &[u8; 64]) -> String {
    sig.iter().map(|b| format!("{b:02x}")).collect()
}

/// A signature from its 128 hex digits.
pub fn parse_sig_hex(s: &str) -> Option<[u8; 64]> {
    let s = s.trim();
    if s.len() != 128 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// The token of an `Authorization: Grant <token>` value.
pub fn grant_from_authorization(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case(AUTH_SCHEME) && !token.trim().is_empty()).then(|| token.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn grant() -> Grant {
        Grant {
            v: GRANT_VERSION,
            anchor: AnchorKind::Apple,
            bucket: "ab".repeat(32),
            class: GrantClass::Beta,
            processor: "media".into(),
            device_key: "cd".repeat(32),
            issued_at: NOW - 10,
            expires_at: NOW + 3600,
            receipt_hash: Some("ef".repeat(32)),
        }
    }

    fn token(g: &Grant, k: &SigningKey) -> String {
        g.sign(k).to_token()
    }

    #[test]
    fn roundtrip() {
        let k = key(1);
        let t = token(&grant(), &k);
        assert!(!t.contains('=') && !t.contains('+') && !t.contains('/'));
        assert_eq!(verify(&t, &[k.verifying_key()], NOW, 0).unwrap(), grant());
        // a second trusted key (rotation) does not matter, order neither
        assert!(verify(&t, &[key(9).verifying_key(), k.verifying_key()], NOW, 0).is_ok());
    }

    #[test]
    fn json_wire_names() {
        let v: serde_json::Value = serde_json::to_value(grant()).unwrap();
        assert_eq!(v["anchor"], "apple");
        assert_eq!(v["class"], "beta");
        assert_eq!(v["v"], 1);
        let mut g = grant();
        g.receipt_hash = None;
        assert!(
            serde_json::to_value(&g)
                .unwrap()
                .get("receipt_hash")
                .is_none()
        );
        assert_eq!(
            serde_json::to_value(AnchorKind::License).unwrap(),
            "license"
        );
    }

    #[test]
    fn wrong_key() {
        let t = token(&grant(), &key(1));
        assert_eq!(
            verify(&t, &[key(2).verifying_key()], NOW, 0),
            Err(GrantError::BadSignature)
        );
        assert_eq!(verify(&t, &[], NOW, 0), Err(GrantError::BadSignature));
    }

    #[test]
    fn expired() {
        let k = key(1);
        let mut g = grant();
        g.expires_at = NOW;
        assert_eq!(
            verify(&token(&g, &k), &[k.verifying_key()], NOW, 0),
            Err(GrantError::Expired)
        );
        g.expires_at = NOW + 1;
        assert!(verify(&token(&g, &k), &[k.verifying_key()], NOW, 0).is_ok());
    }

    #[test]
    fn issued_before_not_before() {
        let k = key(1);
        let t = token(&grant(), &k);
        let keys = [k.verifying_key()];
        assert_eq!(
            verify(&t, &keys, NOW, NOW - 9),
            Err(GrantError::BeforeNotBefore)
        );
        assert!(verify(&t, &keys, NOW, NOW - 10).is_ok());
    }

    #[test]
    fn issued_in_the_future() {
        let k = key(1);
        let mut g = grant();
        g.issued_at = NOW + FUTURE_SKEW_S + 1;
        assert_eq!(
            verify(&token(&g, &k), &[k.verifying_key()], NOW, 0),
            Err(GrantError::FromFuture)
        );
    }

    #[test]
    fn tampered_payload_or_signature() {
        let k = key(1);
        let keys = [k.verifying_key()];
        let signed = grant().sign(&k);
        // a changed field, re-encoded under the old signature
        let mut other = grant();
        other.class = GrantClass::Subscription;
        let forged = SignedGrant {
            grant_bytes: serde_json::to_vec(&other).unwrap(),
            sig: signed.sig,
        };
        assert_eq!(
            verify(&forged.to_token(), &keys, NOW, 0),
            Err(GrantError::BadSignature)
        );
        // one flipped bit in the payload, and in the signature
        let mut bytes = signed.clone();
        bytes.grant_bytes[5] ^= 1;
        assert_eq!(
            verify(&bytes.to_token(), &keys, NOW, 0),
            Err(GrantError::BadSignature)
        );
        let mut sig = signed.clone();
        sig.sig[0] ^= 1;
        assert_eq!(
            verify(&sig.to_token(), &keys, NOW, 0),
            Err(GrantError::BadSignature)
        );
    }

    #[test]
    fn signature_is_bound_to_the_label() {
        // the same bytes signed without the label are not a grant
        let k = key(1);
        let bytes = serde_json::to_vec(&grant()).unwrap();
        let sig = k.sign(&bytes).to_bytes();
        let t = SignedGrant {
            grant_bytes: bytes,
            sig,
        }
        .to_token();
        assert_eq!(
            verify(&t, &[k.verifying_key()], NOW, 0),
            Err(GrantError::BadSignature)
        );
    }

    #[test]
    fn version_and_shape() {
        let k = key(1);
        let keys = [k.verifying_key()];
        let mut g = grant();
        g.v = 2;
        assert_eq!(
            verify(&token(&g, &k), &keys, NOW, 0),
            Err(GrantError::Version(2))
        );
        let mut g = grant();
        g.bucket = "short".into();
        assert_eq!(
            verify(&token(&g, &k), &keys, NOW, 0),
            Err(GrantError::Malformed)
        );
        let mut g = grant();
        g.device_key = "zz".repeat(32);
        assert_eq!(
            verify(&token(&g, &k), &keys, NOW, 0),
            Err(GrantError::Malformed)
        );
        for bad in ["", "abc", "a.b", ".", "a.b.c"] {
            assert_eq!(
                verify(bad, &keys, NOW, 0),
                Err(GrantError::Malformed),
                "{bad}"
            );
        }
        // an unknown anchor kind signed by the gate is still refused
        let json = br#"{"v":1,"anchor":"nope","bucket":"x","class":"beta","processor":"m","device_key":"x","issued_at":1,"expires_at":2}"#;
        let mut msg = SIGN_LABEL.to_vec();
        msg.extend_from_slice(json);
        let t = SignedGrant {
            grant_bytes: json.to_vec(),
            sig: k.sign(&msg).to_bytes(),
        }
        .to_token();
        assert_eq!(verify(&t, &keys, NOW, 0), Err(GrantError::Malformed));
    }

    #[test]
    fn same_identifier_under_another_anchor_is_another_bucket() {
        let id = "ab".repeat(32);
        let apple = BucketId::new(AnchorKind::Apple, id.clone());
        let google = BucketId::new(AnchorKind::Google, id.clone());
        assert_ne!(apple, google);
        assert_ne!(apple.to_string(), google.to_string());
        let mut set = std::collections::HashSet::new();
        assert!(set.insert(apple.clone()));
        assert!(set.insert(google));
        assert!(!set.insert(apple.clone()));
        assert_eq!(apple.to_string(), format!("apple:{id}"));
        assert_eq!(apple.label(), "apple:abababab");
        // Debug never prints the whole bucket
        assert!(!format!("{apple:?}").contains(&id));
        // and a grant keeps the anchor apart as well
        let mut g = grant();
        g.bucket = id;
        let mut other = g.clone();
        other.anchor = AnchorKind::License;
        assert_ne!(g.bucket_id(), other.bucket_id());
    }

    #[cfg(feature = "hash")]
    #[test]
    fn client_data_binds_all_inputs() {
        let key = [7u8; 32];
        let id = "AAAAAAAA-0000-4000-8000-000000000001";
        let base = client_data(&key, "jws", 100, id);
        assert_eq!(base.len(), 26 + 32 + 32 + 8 + 36);
        assert!(base.starts_with(b"nurvoice-grant-request-v2\0"));
        assert!(base.ends_with(id.to_lowercase().as_bytes()));
        assert_eq!(base, client_data(&key, "jws", 100, &id.to_lowercase()));
        assert_ne!(base, client_data(&[8u8; 32], "jws", 100, id));
        assert_ne!(base, client_data(&key, "jws2", 100, id));
        assert_ne!(base, client_data(&key, "jws", 101, id));
        assert_ne!(base, client_data(&key, "jws", 100, "bbbbbbbb-0000-4000-8000-000000000001"));
    }
}
