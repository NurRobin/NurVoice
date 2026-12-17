//! End-to-end encryption for the NurVoice Connect bridge.
//!
//! The bridge is an HTTPS mailbox for iOS background transfers when the node
//! cannot be reached directly; it only ever sees ciphertext. The format is
//! [`BridgeEnvelope`] with [`BridgeCipher::X25519XChaCha20Poly1305`]:
//!
//! - an ephemeral X25519 key per object, Diffie-Hellman with the recipient's
//!   static key (the node's `bridge_key` from the pairing ticket for uploads,
//!   the app's reply key for results);
//! - a result object is also authenticated by the node: the input key
//!   material is `DH(ephemeral, recipient) || DH(node static, recipient)`, so
//!   only the holder of the node key from the pairing ticket can make a
//!   result the app opens. Uploads use `DH(ephemeral, recipient)` alone;
//! - HKDF-SHA256 with salt `ephemeral_pub || recipient_pub` (followed by
//!   `sender_static_pub` when the sender is authenticated) and info
//!   `nurvoice bridge v1` (anonymous sender) or `nurvoice bridge v1 static`
//!   (authenticated sender) gives the 32-byte content key;
//! - every chunk carries the associated data `utf8(job_id) || 0x00 ||
//!   utf8(object_name)`, where the object name is the last path segment in
//!   the mailbox (`{job}.upload`, `{job}.result`): an object moved to
//!   another job or name does not open;
//! - the plaintext is cut into chunks of `chunk_size` bytes (0: one chunk),
//!   chunk `i` is sealed with XChaCha20-Poly1305 under the nonce
//!   `prefix(19) || i (u32 BE) || last` where `last` is 1 only on the final
//!   chunk, so truncating at a chunk border fails to open.
//!
//! An upload object's plaintext is a JSON [`UploadHeader`] (the
//! transcription request, where the result goes and the [`ClientProof`] of
//! the paired client that sends it) followed by the audio. Only headers of
//! [`UPLOAD_VERSION`] (a paired client, proven by its token) and
//! [`UPLOAD_VERSION_CLOUD`] (a cloud client, proven by a grant and its
//! device key, see [`CloudProof`]) are read.
//! A result object's plaintext is the JSON of the [`nurvoice_proto::api::Job`].

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use nurvoice_proto::api::TranscriptionRequest;
use nurvoice_proto::connect::{BridgeCipher, BridgeEnvelope, BridgeObjectKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

/// `info` of the HKDF step for an anonymous sender (uploads).
pub const HKDF_INFO: &[u8] = b"nurvoice bridge v1";

/// `info` of the HKDF step when the sender's static key is mixed in
/// (results from the node).
pub const HKDF_INFO_STATIC: &[u8] = b"nurvoice bridge v1 static";

/// Version of the [`UploadHeader`]; an upload with another one (or none,
/// the anonymous version 1) does not open.
pub const UPLOAD_VERSION: u32 = 2;

/// Version of an [`UploadHeader`] from a device that holds a grant instead
/// of a pairing token; it carries a [`CloudProof`], not a [`ClientProof`].
pub const UPLOAD_VERSION_CLOUD: u32 = 3;

/// Domain tag of the [`ClientProof`] MAC.
pub const CLIENT_PROOF_TAG: &[u8] = b"nurvoice bridge upload v2";

/// Plaintext bytes per chunk the app uses for audio (1 MiB).
pub const DEFAULT_CHUNK: u32 = 1 << 20;
/// Largest chunk an envelope may declare. A chunk size of 0 (the whole
/// object in one chunk, used for small results) is read up to the end of
/// the input, which the caller bounds.
pub const MAX_CHUNK: u32 = 16 << 20;

/// Errors of sealing and opening.
#[derive(Debug, PartialEq, Eq)]
pub enum BridgeError {
    /// Header unreadable, unknown cipher or a payload for another job.
    Format(String),
    /// A chunk failed authentication: wrong key, wrong sender, wrong job or
    /// object name, tampered or truncated.
    Auth,
    Io(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::Format(m) => write!(f, "bridge object: {m}"),
            BridgeError::Auth => f.write_str(
                "bridge object does not decrypt (wrong key, wrong sender, wrong job or damaged)",
            ),
            BridgeError::Io(m) => write!(f, "bridge object: {m}"),
        }
    }
}

impl std::error::Error for BridgeError {}

impl From<std::io::Error> for BridgeError {
    fn from(e: std::io::Error) -> Self {
        BridgeError::Io(e.to_string())
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("system random source");
    b
}

/// A static X25519 key pair (the app's reply key, or a node's bridge key).
#[derive(Clone)]
pub struct KeyPair {
    secret: StaticSecret,
}

impl KeyPair {
    pub fn generate() -> Self {
        Self::from_secret(random())
    }

    pub fn from_secret(secret: [u8; 32]) -> Self {
        KeyPair {
            secret: StaticSecret::from(secret),
        }
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    pub fn public(&self) -> [u8; 32] {
        PublicKey::from(&self.secret).to_bytes()
    }

    /// Whether something can be sealed to `peer` at all: a low-order key
    /// (all zeros, for one) gives no shared secret.
    pub fn can_reach(&self, peer: &[u8; 32]) -> bool {
        self.agree(peer).is_ok()
    }

    /// DH with `peer`; a low-order peer key (all-zero result) is refused.
    fn agree(&self, peer: &[u8; 32]) -> Result<[u8; 32], BridgeError> {
        let shared = self.secret.diffie_hellman(&PublicKey::from(*peer));
        if !shared.was_contributory() {
            return Err(BridgeError::Auth);
        }
        Ok(shared.to_bytes())
    }
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPair")
            .field(
                "public",
                &nurvoice_proto::pairing::fingerprint_hex(&self.public()),
            )
            .finish_non_exhaustive()
    }
}

/// Name of an object in a mailbox: `{job}.upload`, `{job}.result` or `{job}.wait`.
pub fn object_name(job_id: &str, kind: BridgeObjectKind) -> String {
    match kind {
        BridgeObjectKind::Upload => format!("{job_id}.upload"),
        BridgeObjectKind::Result => format!("{job_id}.result"),
        BridgeObjectKind::Wait => format!("{job_id}.wait"),
    }
}

/// Associated data of every chunk: `utf8(job_id) || 0x00 || utf8(object_name)`.
pub fn associated_data(job_id: &str, object_name: &str) -> Vec<u8> {
    let mut ad = Vec::with_capacity(job_id.len() + 1 + object_name.len());
    ad.extend_from_slice(job_id.as_bytes());
    ad.push(0);
    ad.extend_from_slice(object_name.as_bytes());
    ad
}

/// What a sealed object is bound to besides the keys: its job and its name
/// in the mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    ad: Vec<u8>,
}

impl Binding {
    /// Binds to `job_id` and the object `{job_id}.{kind}`.
    pub fn object(job_id: &str, kind: BridgeObjectKind) -> Self {
        Self::named(job_id, &object_name(job_id, kind))
    }

    /// Binds to `job_id` and an explicit object name.
    pub fn named(job_id: &str, object_name: &str) -> Self {
        Binding {
            ad: associated_data(job_id, object_name),
        }
    }

    pub fn ad(&self) -> &[u8] {
        &self.ad
    }
}

fn content_key(
    eph_shared: &[u8; 32],
    static_part: Option<(&[u8; 32], &[u8; 32])>,
    ephemeral: &[u8; 32],
    recipient: &[u8; 32],
) -> [u8; 32] {
    let mut salt = Vec::with_capacity(96);
    salt.extend_from_slice(ephemeral);
    salt.extend_from_slice(recipient);
    let mut ikm = Vec::with_capacity(64);
    ikm.extend_from_slice(eph_shared);
    let info = match static_part {
        Some((static_shared, sender_pub)) => {
            salt.extend_from_slice(sender_pub);
            ikm.extend_from_slice(static_shared);
            HKDF_INFO_STATIC
        }
        None => HKDF_INFO,
    };
    let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut key = [0u8; 32];
    hk.expand(info, &mut key)
        .expect("32 bytes is a valid HKDF-SHA256 length");
    key
}

fn nonce(prefix: &[u8; 19], index: u32, last: bool) -> XNonce {
    let mut n = [0u8; 24];
    n[..19].copy_from_slice(prefix);
    n[19..23].copy_from_slice(&index.to_be_bytes());
    n[23] = last as u8;
    XNonce::from(n)
}

/// Writes one envelope to `out`, reading the plaintext from `input`.
/// `sender` is the sender's static key when it authenticates itself (the
/// node for results), `None` for an anonymous sender (the app's uploads).
/// Returns the number of bytes written.
pub fn seal_stream(
    recipient: &[u8; 32],
    sender: Option<&KeyPair>,
    binding: &Binding,
    chunk_size: u32,
    input: &mut impl Read,
    out: &mut impl Write,
) -> Result<u64, BridgeError> {
    let eph = KeyPair::generate();
    let eph_pub = eph.public();
    let eph_shared = eph.agree(recipient)?;
    let static_shared = sender.map(|s| s.agree(recipient)).transpose()?;
    let sender_pub = sender.map(KeyPair::public);
    let key = content_key(
        &eph_shared,
        static_shared.as_ref().zip(sender_pub.as_ref()),
        &eph_pub,
        recipient,
    );
    let cipher = XChaCha20Poly1305::new(&key.into());
    let env = BridgeEnvelope {
        cipher: BridgeCipher::X25519XChaCha20Poly1305,
        ephemeral_key: eph_pub,
        nonce_prefix: random(),
        chunk_size,
    };
    out.write_all(&env.header_bytes())?;
    let mut written = BridgeEnvelope::HEADER_LEN as u64;
    let step = if chunk_size == 0 {
        usize::MAX
    } else {
        chunk_size as usize
    };

    // Read one chunk ahead so the final chunk is known when it is sealed.
    let mut cur = read_up_to(input, step)?;
    let mut index: u32 = 0;
    loop {
        let next = if cur.len() == step {
            read_up_to(input, step)?
        } else {
            Vec::new()
        };
        let last = next.is_empty();
        let sealed = cipher
            .encrypt(
                &nonce(&env.nonce_prefix, index, last),
                Payload {
                    msg: cur.as_slice(),
                    aad: binding.ad(),
                },
            )
            .map_err(|_| BridgeError::Auth)?;
        out.write_all(&sealed)?;
        written += sealed.len() as u64;
        if last {
            break;
        }
        cur = next;
        index = index
            .checked_add(1)
            .ok_or_else(|| BridgeError::Format("too many chunks".into()))?;
    }
    out.flush()?;
    Ok(written)
}

fn read_up_to(input: &mut impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    // `take` stops at the limit; usize::MAX reads the whole stream.
    input.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Seals bytes in memory.
pub fn seal(
    recipient: &[u8; 32],
    sender: Option<&KeyPair>,
    binding: &Binding,
    chunk_size: u32,
    plaintext: &[u8],
) -> Result<Vec<u8>, BridgeError> {
    let mut out = Vec::with_capacity(plaintext.len() + BridgeEnvelope::HEADER_LEN + 64);
    seal_stream(
        recipient,
        sender,
        binding,
        chunk_size,
        &mut &plaintext[..],
        &mut out,
    )?;
    Ok(out)
}

/// Opens an envelope from `input` with the recipient's key pair and
/// writes the plaintext to `out`. `sender` is the static key the sender
/// must have sealed with (the node's bridge key from the pairing ticket for
/// results), `None` for an anonymous sender. Returns the plaintext length.
pub fn open_stream(
    keys: &KeyPair,
    sender: Option<&[u8; 32]>,
    binding: &Binding,
    input: &mut impl Read,
    out: &mut impl Write,
) -> Result<u64, BridgeError> {
    let mut header = [0u8; BridgeEnvelope::HEADER_LEN];
    input.read_exact(&mut header).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            BridgeError::Format("short header".into())
        } else {
            BridgeError::from(e)
        }
    })?;
    let (env, _) =
        BridgeEnvelope::parse_header(&header).map_err(|e| BridgeError::Format(e.to_string()))?;
    // the header picks the read buffer: no more than a sender ever uses
    if env.chunk_size > MAX_CHUNK {
        return Err(BridgeError::Format(format!(
            "chunk size {} above {MAX_CHUNK}",
            env.chunk_size
        )));
    }
    let recipient = keys.public();
    let eph_shared = keys.agree(&env.ephemeral_key)?;
    let static_shared = sender.map(|s| keys.agree(s)).transpose()?;
    let key = content_key(
        &eph_shared,
        static_shared.as_ref().zip(sender),
        &env.ephemeral_key,
        &recipient,
    );
    let cipher = XChaCha20Poly1305::new(&key.into());
    let step = if env.chunk_size == 0 {
        usize::MAX
    } else {
        env.chunk_size as usize + BridgeEnvelope::TAG_LEN
    };
    let mut cur = read_up_to(input, step)?;
    let mut index: u32 = 0;
    let mut total = 0u64;
    loop {
        let next = if cur.len() == step {
            read_up_to(input, step)?
        } else {
            Vec::new()
        };
        let last = next.is_empty();
        let plain = cipher
            .decrypt(
                &nonce(&env.nonce_prefix, index, last),
                Payload {
                    msg: cur.as_slice(),
                    aad: binding.ad(),
                },
            )
            .map_err(|_| BridgeError::Auth)?;
        out.write_all(&plain)?;
        total += plain.len() as u64;
        if last {
            break;
        }
        cur = next;
        index = index.checked_add(1).ok_or(BridgeError::Auth)?;
    }
    out.flush()?;
    Ok(total)
}

/// Opens bytes in memory.
pub fn open(
    keys: &KeyPair,
    sender: Option<&[u8; 32]>,
    binding: &Binding,
    envelope: &[u8],
) -> Result<Vec<u8>, BridgeError> {
    let mut out = Vec::with_capacity(envelope.len());
    open_stream(keys, sender, binding, &mut &envelope[..], &mut out)?;
    Ok(out)
}

/// Seals a result object (the JSON of the finished job) from the node to
/// the app's reply key, authenticated with the node's bridge key.
pub fn seal_result(
    node: &KeyPair,
    reply_key: &[u8; 32],
    job_id: &str,
    job_json: &[u8],
) -> Result<Vec<u8>, BridgeError> {
    seal(
        reply_key,
        Some(node),
        &Binding::object(job_id, BridgeObjectKind::Result),
        0,
        job_json,
    )
}

/// Seals the waiting state of a job (see [`BridgeObjectKind::Wait`]).
pub fn seal_wait(
    node: &KeyPair,
    reply_key: &[u8; 32],
    job_id: &str,
    job_json: &[u8],
) -> Result<Vec<u8>, BridgeError> {
    seal(
        reply_key,
        Some(node),
        &Binding::object(job_id, BridgeObjectKind::Wait),
        0,
        job_json,
    )
}

/// Opens the waiting state of `job_id`, from the node `node_key`.
pub fn open_wait(
    app: &KeyPair,
    node_key: &[u8; 32],
    job_id: &str,
    envelope: &[u8],
) -> Result<Vec<u8>, BridgeError> {
    open(
        app,
        Some(node_key),
        &Binding::object(job_id, BridgeObjectKind::Wait),
        envelope,
    )
}

/// Opens the result object of `job_id`; it must come from the node whose
/// bridge key is `node_key` (from the pairing ticket).
pub fn open_result(
    app: &KeyPair,
    node_key: &[u8; 32],
    job_id: &str,
    envelope: &[u8],
) -> Result<Vec<u8>, BridgeError> {
    open(
        app,
        Some(node_key),
        &Binding::object(job_id, BridgeObjectKind::Result),
        envelope,
    )
}

/// Domain separation of [`mailbox_access`].
pub const MAILBOX_ACCESS_TAG: &[u8] = b"nurvoice bridge mailbox access v1";

fn access_mac(shared: &[u8; 32], owner: &[u8; 32], gateway: &[u8; 32]) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(shared).expect("any key length");
    m.update(MAILBOX_ACCESS_TAG);
    m.update(owner);
    m.update(gateway);
    m
}

/// What the owner of a mailbox shows a gateway to list, read and delete in
/// it: HMAC-SHA256 keyed with the X25519 secret shared between the
/// mailbox's key pair and the gateway's key, over [`MAILBOX_ACCESS_TAG`],
/// the owner's public key and the gateway's. Only the holder of the
/// mailbox's secret key (or the gateway) can compute it; knowing the
/// mailbox or its public key, as every sender does, is not enough.
pub fn mailbox_access(owner: &KeyPair, gateway: &[u8; 32]) -> Result<[u8; 32], BridgeError> {
    let shared = owner.agree(gateway)?;
    Ok(access_mac(&shared, &owner.public(), gateway)
        .finalize()
        .into_bytes()
        .into())
}

/// The gateway's check of a [`mailbox_access`] proof (constant time).
pub fn verify_mailbox_access(gateway: &KeyPair, owner: &[u8; 32], proof: &[u8; 32]) -> bool {
    let Ok(shared) = gateway.agree(owner) else {
        return false;
    };
    access_mac(&shared, owner, &gateway.public())
        .verify_slice(proof)
        .is_ok()
}

/// Who sends an upload: the app's device id and a MAC that proves it holds
/// its pairing token without carrying it. The MAC is HMAC-SHA256 keyed with
/// SHA-256 of the token ([`token_key`], what the node keeps of a token)
/// over [`CLIENT_PROOF_TAG`], the device id, the job id, the reply key and
/// the SHA-256 of the audio, each but the last followed by a zero byte.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct ClientProof {
    /// The app's device id (UUID).
    pub device: String,
    /// The MAC, 64 hex.
    pub proof: String,
}

/// Domain tag of the [`CloudProof`] signature.
pub const CLOUD_PROOF_TAG: &[u8] = b"nurvoice bridge upload v3\0";

/// Who sends a version 3 upload: the grant, and the device key's signature
/// that binds this upload to it. The signature (Ed25519, 128 hex) covers
/// [`cloud_message`]: the app's device id, job id, reply key, `time` and
/// the SHA-256 of the grant token, each text part followed by a zero byte,
/// then the SHA-256 of the audio. That is everything the version 2 MAC
/// binds, plus the grant: a stolen upload object cannot be redirected to
/// another reply key, and a stolen grant is useless without the device key.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct CloudProof {
    /// The grant token (`nurvoice_proto::grant`).
    pub grant: String,
    /// Unix seconds the upload was made at (signed).
    pub time: i64,
    /// The signature, 128 hex digits.
    pub sig: String,
}

/// The bytes a [`CloudProof`] signs; `grant_token` is hashed here.
pub fn cloud_message(
    device: &str,
    job_id: &str,
    reply_key: &str,
    time: i64,
    grant_token: &str,
    audio_sha256: &[u8; 32],
) -> Vec<u8> {
    let mut m = CLOUD_PROOF_TAG.to_vec();
    for part in [device, job_id, reply_key] {
        m.extend_from_slice(part.as_bytes());
        m.push(0);
    }
    m.extend_from_slice(time.to_string().as_bytes());
    m.push(0);
    m.extend_from_slice(&nurvoice_proto::grant::token_hash(grant_token));
    m.extend_from_slice(audio_sha256);
    m
}

/// Whether the header's cloud proof was signed by `device_key` for this
/// header and the audio with SHA-256 `audio_sha256`. The grant itself is
/// checked by the caller (`nurvoice_proto::grant::verify`).
pub fn verify_cloud_proof(
    device_key: &[u8; 32],
    header: &UploadHeader,
    audio_sha256: &[u8; 32],
) -> bool {
    let (Ok(job), Some(cloud)) = (upload_job(header), header.cloud.as_ref()) else {
        return false;
    };
    let Some(sig) = nurvoice_proto::grant::parse_sig_hex(&cloud.sig) else {
        return false;
    };
    let msg = cloud_message(
        &header.client.device,
        &job,
        &header.reply_key,
        cloud.time,
        &cloud.grant,
        audio_sha256,
    );
    nurvoice_proto::grant::verify_message(device_key, &msg, &sig)
}

/// SHA-256 of a pairing token: the key of its [`ClientProof`]s.
pub fn token_key(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// SHA-256 of the audio of an upload, as its [`ClientProof`] binds it.
pub fn audio_digest(audio: &mut impl Read) -> std::io::Result<[u8; 32]> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = audio.read(&mut buf)?;
        if n == 0 {
            return Ok(h.finalize().into());
        }
        h.update(&buf[..n]);
    }
}

fn proof_mac(
    token_key: &[u8; 32],
    device: &str,
    job_id: &str,
    reply_key: &str,
    audio_sha256: &[u8; 32],
) -> Hmac<Sha256> {
    let mut m = Hmac::<Sha256>::new_from_slice(token_key).expect("any key length");
    for part in [
        CLIENT_PROOF_TAG,
        device.as_bytes(),
        job_id.as_bytes(),
        reply_key.as_bytes(),
    ] {
        m.update(part);
        m.update(&[0]);
    }
    m.update(audio_sha256);
    m
}

/// The [`ClientProof::proof`] for an upload.
pub fn client_proof(
    token_key: &[u8; 32],
    device: &str,
    job_id: &str,
    reply_key: &str,
    audio_sha256: &[u8; 32],
) -> [u8; 32] {
    proof_mac(token_key, device, job_id, reply_key, audio_sha256)
        .finalize()
        .into_bytes()
        .into()
}

/// Whether the header's client proof was made with the token whose
/// SHA-256 is `token_key`, for this header and `audio` (constant time).
pub fn verify_client_proof(token_key: &[u8; 32], header: &UploadHeader, audio: &[u8]) -> bool {
    verify_client_proof_digest(token_key, header, &Sha256::digest(audio).into())
}

/// [`verify_client_proof`] with the audio's SHA-256 computed once by the
/// caller, so checking one upload against every paired token hashes the
/// audio only once.
pub fn verify_client_proof_digest(
    token_key: &[u8; 32],
    header: &UploadHeader,
    audio_sha256: &[u8; 32],
) -> bool {
    let (Ok(job), Some(proof)) = (
        upload_job(header),
        nurvoice_proto::pairing::parse_hex32(&header.client.proof),
    ) else {
        return false;
    };
    proof_mac(
        token_key,
        &header.client.device,
        &job,
        &header.reply_key,
        audio_sha256,
    )
    .verify_slice(&proof)
    .is_ok()
}

/// The JSON header of an upload object, followed in the plaintext by the
/// audio bytes. Layout: `u32 LE` header length, the header, the audio.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct UploadHeader {
    /// [`UPLOAD_VERSION`].
    pub version: u32,
    /// The request as it would go to `POST /v1/audio/transcriptions`; its
    /// `job_id` is the job the object is bound to.
    pub request: TranscriptionRequest,
    /// Media type of the audio part.
    pub mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// X25519 key (64 hex) the node seals the result object to.
    pub reply_key: String,
    /// The bridge mailbox the result object goes to.
    pub reply_mailbox: String,
    /// The paired client that sends it; [`seal_upload_file`] fills in the
    /// proof. Version 3 names only the app's `device` id here (bound by
    /// the cloud signature) and no proof.
    #[serde(default)]
    pub client: ClientProof,
    /// Version 3: the grant and the device key's signature;
    /// [`seal_upload_cloud_file`] fills in the signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudProof>,
}

/// Builds the plaintext of an upload object from a header and an audio
/// stream into `out`.
pub fn write_upload_payload(
    header: &UploadHeader,
    audio: &mut impl Read,
    out: &mut impl Write,
) -> std::io::Result<u64> {
    let json = serde_json::to_vec(header).map_err(std::io::Error::other)?;
    out.write_all(&(json.len() as u32).to_le_bytes())?;
    out.write_all(&json)?;
    let n = std::io::copy(audio, out)?;
    Ok(4 + json.len() as u64 + n)
}

/// Splits an opened upload object into its header and audio bytes.
pub fn read_upload_payload(plain: &[u8]) -> Result<(UploadHeader, &[u8]), BridgeError> {
    let len = plain
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize)
        .ok_or_else(|| BridgeError::Format("short payload".into()))?;
    let json = plain
        .get(4..4 + len)
        .ok_or_else(|| BridgeError::Format("payload header cut off".into()))?;
    #[derive(Deserialize)]
    struct Version {
        version: Option<u32>,
    }
    let v: Version =
        serde_json::from_slice(json).map_err(|e| BridgeError::Format(format!("header: {e}")))?;
    if !matches!(v.version, Some(UPLOAD_VERSION | UPLOAD_VERSION_CLOUD)) {
        return Err(BridgeError::Format(format!(
            "upload header version {}, this node reads {UPLOAD_VERSION} and {UPLOAD_VERSION_CLOUD}",
            v.version.unwrap_or(1)
        )));
    }
    let header: UploadHeader =
        serde_json::from_slice(json).map_err(|e| BridgeError::Format(format!("header: {e}")))?;
    if (header.version == UPLOAD_VERSION_CLOUD) != header.cloud.is_some() {
        return Err(BridgeError::Format(
            "upload header: version and proof do not match".into(),
        ));
    }
    Ok((header, &plain[4 + len..]))
}

/// The job id an upload header is bound to.
fn upload_job(header: &UploadHeader) -> Result<String, BridgeError> {
    header
        .request
        .job_id
        .map(|j| j.to_string())
        .ok_or_else(|| BridgeError::Format("upload without job id".into()))
}

/// Seals an upload object (header + audio file) for the node into `dst`,
/// bound to the job id of the request and its object name `{job}.upload`.
/// The header goes out as [`UPLOAD_VERSION`] with the client proof made
/// from `token` (the app's pairing token) for `header.client.device`.
pub fn seal_upload_file(
    node_key: &[u8; 32],
    header: &UploadHeader,
    token: &str,
    audio: &Path,
    dst: &Path,
) -> Result<u64, BridgeError> {
    let job = upload_job(header)?;
    let digest = audio_digest(&mut BufReader::new(File::open(audio)?))?;
    let mut header = header.clone();
    header.version = UPLOAD_VERSION;
    header.cloud = None;
    header.client.proof = nurvoice_proto::pairing::fingerprint_hex(&client_proof(
        &token_key(token),
        &header.client.device,
        &job,
        &header.reply_key,
        &digest,
    ));
    seal_header_and_file(node_key, &job, &header, audio, dst)
}

/// [`seal_upload_file`] for a device that holds a grant: the header goes
/// out as [`UPLOAD_VERSION_CLOUD`], carrying `grant` and `device`'s
/// signature (see [`CloudProof`]) made at `time` (Unix seconds).
pub fn seal_upload_cloud_file(
    node_key: &[u8; 32],
    header: &UploadHeader,
    grant: &str,
    device: &nurvoice_proto::grant::SigningKey,
    time: i64,
    audio: &Path,
    dst: &Path,
) -> Result<u64, BridgeError> {
    let job = upload_job(header)?;
    let digest = audio_digest(&mut BufReader::new(File::open(audio)?))?;
    let mut header = header.clone();
    header.version = UPLOAD_VERSION_CLOUD;
    let msg = cloud_message(
        &header.client.device,
        &job,
        &header.reply_key,
        time,
        grant,
        &digest,
    );
    header.client.proof = String::new();
    header.cloud = Some(CloudProof {
        grant: grant.trim().to_string(),
        time,
        sig: nurvoice_proto::grant::sig_hex(&nurvoice_proto::grant::sign_message(device, &msg)),
    });
    seal_header_and_file(node_key, &job, &header, audio, dst)
}

fn seal_header_and_file(
    node_key: &[u8; 32],
    job: &str,
    header: &UploadHeader,
    audio: &Path,
    dst: &Path,
) -> Result<u64, BridgeError> {
    // The payload is sealed as one stream: header, then the file.
    let json = serde_json::to_vec(header).map_err(|e| BridgeError::Format(e.to_string()))?;
    let mut prefix = Vec::with_capacity(4 + json.len());
    prefix.extend_from_slice(&(json.len() as u32).to_le_bytes());
    prefix.extend_from_slice(&json);
    let file = BufReader::new(File::open(audio)?);
    let mut input = (&prefix[..]).chain(file);
    let mut out = BufWriter::new(File::create(dst)?);
    seal_stream(
        node_key,
        None,
        &Binding::object(job, BridgeObjectKind::Upload),
        DEFAULT_CHUNK,
        &mut input,
        &mut out,
    )
}

/// Opens the upload object of `job_id` with the node's bridge key and
/// checks that the request inside is for that job. Returns the header and
/// the audio bytes.
pub fn open_upload(
    node: &KeyPair,
    job_id: &str,
    envelope: &[u8],
) -> Result<(UploadHeader, Vec<u8>), BridgeError> {
    open_upload_stream(node, job_id, &mut &envelope[..])
}

/// Wie [`open_upload`], zieht den Chiffretext aber stückweise aus `input`.
pub fn open_upload_stream(
    node: &KeyPair,
    job_id: &str,
    input: &mut impl Read,
) -> Result<(UploadHeader, Vec<u8>), BridgeError> {
    let mut plain = Vec::new();
    open_stream(
        node,
        None,
        &Binding::object(job_id, BridgeObjectKind::Upload),
        input,
        &mut plain,
    )?;
    let (header, audio) = read_upload_payload(&plain)?;
    if upload_job(&header)? != job_id {
        return Err(BridgeError::Format("upload is for another job".into()));
    }
    let start = plain.len() - audio.len();
    plain.drain(..start);
    Ok((header, plain))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::api::JobId;

    fn anon(job: &str) -> Binding {
        Binding::object(job, BridgeObjectKind::Upload)
    }

    #[test]
    fn round_trip_in_all_chunkings() {
        let node = KeyPair::generate();
        let b = anon("j1");
        for len in [0usize, 1, 15, 16, 17, 32, 33, 1000] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
            for chunk in [0u32, 1, 16, 1 << 20] {
                let env = seal(&node.public(), None, &b, chunk, &data).unwrap();
                assert_eq!(&env[..4], b"NVB1");
                assert_eq!(
                    open(&node, None, &b, &env).unwrap(),
                    data,
                    "len {len} chunk {chunk}"
                );
            }
        }
    }

    #[test]
    fn a_declared_chunk_beyond_the_limit_is_refused() {
        let node = KeyPair::generate();
        let b = anon("j");
        let env = seal(&node.public(), None, &b, 16, &[1u8; 40]).unwrap();
        let mut big = env.clone();
        big[56..60].copy_from_slice(&(MAX_CHUNK + 1).to_le_bytes());
        assert!(BridgeEnvelope::parse_header(&big[..BridgeEnvelope::HEADER_LEN]).is_ok());
        assert!(matches!(
            open(&node, None, &b, &big),
            Err(BridgeError::Format(_))
        ));
        let mut fits = env;
        fits[56..60].copy_from_slice(&MAX_CHUNK.to_le_bytes());
        // read as one chunk now, so the tag check fails, but nothing larger
        assert_eq!(open(&node, None, &b, &fits), Err(BridgeError::Auth));
    }

    #[test]
    fn size_is_header_plus_tags() {
        let node = KeyPair::generate();
        let env = seal(&node.public(), None, &anon("j"), 16, &[0u8; 40]).unwrap();
        // 3 chunks: 16 + 16 + 8, each with a tag
        assert_eq!(env.len(), BridgeEnvelope::HEADER_LEN + 40 + 3 * 16);
    }

    #[test]
    fn wrong_key_tamper_and_truncation_fail() {
        let node = KeyPair::generate();
        let other = KeyPair::generate();
        let b = anon("j");
        let data = vec![42u8; 100];
        let env = seal(&node.public(), None, &b, 16, &data).unwrap();
        assert_eq!(open(&other, None, &b, &env), Err(BridgeError::Auth));

        let mut bad = env.clone();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert_eq!(open(&node, None, &b, &bad), Err(BridgeError::Auth));

        // cut after the second full chunk: that chunk was not sealed as last
        let cut = BridgeEnvelope::HEADER_LEN + 2 * (16 + 16);
        assert_eq!(open(&node, None, &b, &env[..cut]), Err(BridgeError::Auth));

        let mut magic = env.clone();
        magic[0] = b'X';
        assert!(matches!(
            open(&node, None, &b, &magic),
            Err(BridgeError::Format(_))
        ));
    }

    #[test]
    fn associated_data_layout() {
        assert_eq!(associated_data("abc", "abc.result"), b"abc\0abc.result");
        assert_eq!(
            Binding::object("abc", BridgeObjectKind::Upload).ad(),
            b"abc\0abc.upload"
        );
    }

    /// An object only opens under the job and object name it was sealed for.
    #[test]
    fn object_bound_to_job_and_name() {
        let node = KeyPair::generate();
        let env = seal(&node.public(), None, &anon("job-a"), 0, b"x").unwrap();
        assert!(open(&node, None, &anon("job-a"), &env).is_ok());
        assert_eq!(
            open(&node, None, &anon("job-b"), &env),
            Err(BridgeError::Auth)
        );
        assert_eq!(
            open(
                &node,
                None,
                &Binding::object("job-a", BridgeObjectKind::Result),
                &env
            ),
            Err(BridgeError::Auth)
        );
        assert_eq!(
            open(&node, None, &Binding::named("job-a", "job-a.other"), &env),
            Err(BridgeError::Auth)
        );
    }

    /// Only the node from the pairing ticket can make a result the app opens;
    /// someone who knows just the app's public reply key cannot.
    #[test]
    fn result_authenticates_the_node() {
        let node = KeyPair::generate();
        let app = KeyPair::generate();
        let forger = KeyPair::generate();
        let env = seal_result(&node, &app.public(), "j", b"{}").unwrap();
        assert_eq!(open_result(&app, &node.public(), "j", &env).unwrap(), b"{}");

        // anonymous seal to the app's public key
        let anon_env = seal(
            &app.public(),
            None,
            &Binding::object("j", BridgeObjectKind::Result),
            0,
            b"{}",
        )
        .unwrap();
        assert_eq!(
            open_result(&app, &node.public(), "j", &anon_env),
            Err(BridgeError::Auth)
        );
        // sealed by another static key
        let forged = seal_result(&forger, &app.public(), "j", b"{}").unwrap();
        assert_eq!(
            open_result(&app, &node.public(), "j", &forged),
            Err(BridgeError::Auth)
        );
        // the result of one job does not open as another job's
        assert_eq!(
            open_result(&app, &node.public(), "k", &env),
            Err(BridgeError::Auth)
        );
    }

    #[test]
    fn low_order_keys_are_refused() {
        let app = KeyPair::generate();
        // the identity point: DH with it is all zeros
        let zero = [0u8; 32];
        assert_eq!(
            seal(&zero, None, &anon("j"), 0, b"x"),
            Err(BridgeError::Auth)
        );
        let env = seal_result(&KeyPair::generate(), &app.public(), "j", b"x").unwrap();
        assert_eq!(open_result(&app, &zero, "j", &env), Err(BridgeError::Auth));
    }

    #[test]
    fn upload_payload_round_trip() {
        let node = KeyPair::generate();
        let app = KeyPair::generate();
        let job = JobId::new();
        let header = UploadHeader {
            version: UPLOAD_VERSION,
            client: ClientProof {
                device: "0192f1e4-7a3b-7c00-8000-000000000001".into(),
                proof: String::new(),
            },
            cloud: None,
            request: TranscriptionRequest {
                source: Some("ios".into()),
                r#async: true,
                job_id: Some(job),
                ..Default::default()
            },
            mime: "audio/mp4".into(),
            file_name: Some("a.m4a".into()),
            reply_key: nurvoice_proto::pairing::fingerprint_hex(&app.public()),
            reply_mailbox: nurvoice_proto::connect::bridge_mailbox(&app.public()),
        };
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("a.m4a");
        std::fs::write(&audio, vec![9u8; 3_000_000]).unwrap();
        let sealed = dir.path().join("a.nvb");
        seal_upload_file(&node.public(), &header, "the-token", &audio, &sealed).unwrap();
        let env = std::fs::read(&sealed).unwrap();
        let (h, bytes) = open_upload(&node, &job.to_string(), &env).unwrap();
        assert_eq!(
            h,
            UploadHeader {
                client: h.client.clone(),
                ..header.clone()
            }
        );
        assert_eq!(h.client.device, header.client.device);
        assert_eq!(bytes.len(), 3_000_000);
        assert!(bytes.iter().all(|&b| b == 9));
        // the proof holds for the token, the audio, the device and the reply key
        assert!(verify_client_proof(&token_key("the-token"), &h, &bytes));
        assert!(!verify_client_proof(&token_key("another"), &h, &bytes));
        assert!(!verify_client_proof(
            &token_key("the-token"),
            &h,
            &bytes[1..]
        ));
        for changed in [
            UploadHeader {
                client: ClientProof {
                    device: "0192f1e4-7a3b-7c00-8000-000000000002".into(),
                    ..h.client.clone()
                },
                ..h.clone()
            },
            UploadHeader {
                reply_key: "00".repeat(32),
                ..h.clone()
            },
            UploadHeader {
                client: ClientProof {
                    proof: "zz".into(),
                    ..h.client.clone()
                },
                ..h.clone()
            },
        ] {
            assert!(!verify_client_proof(
                &token_key("the-token"),
                &changed,
                &bytes
            ));
        }
        // moved to another job's object name: does not open
        assert_eq!(
            open_upload(&node, &JobId::new().to_string(), &env),
            Err(BridgeError::Auth)
        );
    }

    fn cloud_upload(
        device: &nurvoice_proto::grant::SigningKey,
        grant: &str,
        time: i64,
    ) -> (KeyPair, String, UploadHeader, Vec<u8>) {
        let node = KeyPair::generate();
        let app = KeyPair::generate();
        let job = JobId::new();
        let header = UploadHeader {
            version: 0,
            client: ClientProof {
                device: "0192f1e4-7a3b-7c00-8000-000000000001".into(),
                proof: String::new(),
            },
            cloud: None,
            request: TranscriptionRequest {
                job_id: Some(job),
                ..Default::default()
            },
            mime: "audio/mp4".into(),
            file_name: None,
            reply_key: nurvoice_proto::pairing::fingerprint_hex(&app.public()),
            reply_mailbox: nurvoice_proto::connect::bridge_mailbox(&app.public()),
        };
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("a.m4a");
        std::fs::write(&audio, vec![7u8; 2_500_000]).unwrap();
        let sealed = dir.path().join("a.nvb");
        seal_upload_cloud_file(&node.public(), &header, grant, device, time, &audio, &sealed).unwrap();
        let env = std::fs::read(sealed).unwrap();
        let (h, bytes) = open_upload(&node, &job.to_string(), &env).unwrap();
        (node, job.to_string(), h, bytes)
    }

    /// Version 3 binds device, job, reply key, time, grant and audio to the
    /// device key; the grant alone proves nothing.
    #[test]
    fn a_cloud_upload_is_bound_to_its_device_key() {
        let device = nurvoice_proto::grant::SigningKey::from_bytes(&[3; 32]);
        let other = nurvoice_proto::grant::SigningKey::from_bytes(&[4; 32]);
        let (_, _, h, audio) = cloud_upload(&device, "the.grant", 1_800_000_000);
        assert_eq!(h.version, UPLOAD_VERSION_CLOUD);
        assert_eq!(h.client.proof, "");
        let key = device.verifying_key().to_bytes();
        let digest: [u8; 32] = sha2::Sha256::digest(&audio).into();
        assert!(verify_cloud_proof(&key, &h, &digest));
        // another key's signature, other audio, a moved reply key, another
        // device id, another grant or time all break it
        assert!(!verify_cloud_proof(&other.verifying_key().to_bytes(), &h, &digest));
        assert!(!verify_cloud_proof(&key, &h, &[0; 32]));
        let moved = UploadHeader { reply_key: "00".repeat(32), ..h.clone() };
        assert!(!verify_cloud_proof(&key, &moved, &digest));
        let mut v = h.clone();
        v.client.device = "0192f1e4-7a3b-7c00-8000-000000000002".into();
        assert!(!verify_cloud_proof(&key, &v, &digest));
        let mut v = h.clone();
        v.cloud.as_mut().unwrap().grant = "another.grant".into();
        assert!(!verify_cloud_proof(&key, &v, &digest));
        let mut v = h.clone();
        v.cloud.as_mut().unwrap().time += 1;
        assert!(!verify_cloud_proof(&key, &v, &digest));
        let mut v = h.clone();
        v.cloud.as_mut().unwrap().sig = "zz".into();
        assert!(!verify_cloud_proof(&key, &v, &digest));
        // a version 2 header is no cloud proof
        let mut v = h;
        v.cloud = None;
        assert!(!verify_cloud_proof(&key, &v, &digest));
    }

    /// The version and the proof must agree, or the header does not open.
    #[test]
    fn a_header_version_and_proof_must_match() {
        let node = KeyPair::generate();
        let job = JobId::new().to_string();
        for (version, cloud) in [(3, serde_json::Value::Null), (2, serde_json::json!({"grant": "g", "time": 1, "sig": "s"}))] {
            let mut v = serde_json::json!({
                "version": version,
                "request": {"job_id": job, "response_format": "json"},
                "mime": "audio/mp4", "reply_key": "", "reply_mailbox": ""
            });
            if !cloud.is_null() {
                v["cloud"] = cloud;
                v["client"] = serde_json::json!({"device": "d", "proof": "p"});
            }
            let json = serde_json::to_vec(&v).unwrap();
            let mut plain = (json.len() as u32).to_le_bytes().to_vec();
            plain.extend_from_slice(&json);
            plain.extend_from_slice(b"x");
            let env = seal(&node.public(), None, &anon(&job), 0, &plain).unwrap();
            assert!(matches!(open_upload(&node, &job, &env), Err(BridgeError::Format(_))), "version {version}");
        }
    }

    #[test]
    fn upload_needs_a_job_id() {
        let node = KeyPair::generate();
        let header = UploadHeader {
            version: UPLOAD_VERSION,
            client: ClientProof::default(),
            cloud: None,
            request: TranscriptionRequest::default(),
            mime: "audio/mp4".into(),
            file_name: None,
            reply_key: String::new(),
            reply_mailbox: String::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("a.m4a");
        std::fs::write(&audio, b"x").unwrap();
        assert!(matches!(
            seal_upload_file(&node.public(), &header, "t", &audio, &dir.path().join("o")),
            Err(BridgeError::Format(_))
        ));
    }

    /// A node that opened a well-formed object for job A must not take a
    /// request inside it that names job B.
    #[test]
    fn upload_header_must_name_the_job() {
        let node = KeyPair::generate();
        let a = JobId::new().to_string();
        let header = UploadHeader {
            version: UPLOAD_VERSION,
            client: ClientProof::default(),
            cloud: None,
            request: TranscriptionRequest {
                job_id: Some(JobId::new()),
                ..Default::default()
            },
            mime: "audio/mp4".into(),
            file_name: None,
            reply_key: String::new(),
            reply_mailbox: String::new(),
        };
        let mut plain = Vec::new();
        write_upload_payload(&header, &mut &b"x"[..], &mut plain).unwrap();
        let env = seal(&node.public(), None, &anon(&a), 0, &plain).unwrap();
        assert!(matches!(
            open_upload(&node, &a, &env),
            Err(BridgeError::Format(_))
        ));
    }

    /// The anonymous version-1 header (no version, no client) is refused.
    #[test]
    fn old_upload_headers_do_not_open() {
        let node = KeyPair::generate();
        let job = JobId::new().to_string();
        let v1 = serde_json::json!({
            "request": {"job_id": job, "response_format": "json"},
            "mime": "audio/mp4", "reply_key": "", "reply_mailbox": ""
        });
        for json in [v1.clone(), {
            let mut v = v1.clone();
            v["version"] = 1.into();
            v["client"] = serde_json::json!({"device": "", "proof": ""});
            v
        }] {
            let json = serde_json::to_vec(&json).unwrap();
            let mut plain = (json.len() as u32).to_le_bytes().to_vec();
            plain.extend_from_slice(&json);
            plain.extend_from_slice(b"x");
            let env = seal(&node.public(), None, &anon(&job), 0, &plain).unwrap();
            assert!(matches!(
                open_upload(&node, &job, &env),
                Err(BridgeError::Format(m)) if m.contains("version")
            ));
        }
    }

    #[test]
    fn mailbox_access_needs_the_owners_secret() {
        let (owner, gateway, other) = (KeyPair::generate(), KeyPair::generate(), KeyPair::generate());
        let proof = mailbox_access(&owner, &gateway.public()).unwrap();
        assert!(verify_mailbox_access(&gateway, &owner.public(), &proof));
        // another gateway, another owner, another key pair's proof
        assert!(!verify_mailbox_access(&other, &owner.public(), &proof));
        assert!(!verify_mailbox_access(&gateway, &other.public(), &proof));
        let theirs = mailbox_access(&other, &gateway.public()).unwrap();
        assert!(!verify_mailbox_access(&gateway, &owner.public(), &theirs));
        // a low-order key proves nothing and is no gateway
        assert!(!verify_mailbox_access(&gateway, &[0; 32], &[0; 32]));
        assert!(mailbox_access(&owner, &[0; 32]).is_err());
    }
}
