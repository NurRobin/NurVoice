//! The node's side of the NurVoice Connect bridge: opening upload objects
//! the app left in the node's mailbox and sealing the finished job for the
//! app's mailbox.
//!
//! The format, the associated data (`job_id || 0x00 || object_name`) and
//! the key agreement are [`nurvoice_bridge`]'s, the same code the app core
//! uses; this module adds what only the node checks: the object's name in
//! the mailbox, the reply key and mailbox the result goes to, that the
//! result is for the job that was uploaded, and ([`client_of`]) which
//! paired client sent it.

use nurvoice_proto::api::{ApiError, Job, JobId};
use nurvoice_proto::sync::DeviceId;

use crate::auth::{ClientInfo, TokenStore};
use nurvoice_proto::connect::{BridgeObjectKind, bridge_mailbox};
use nurvoice_proto::pairing::parse_hex32;

pub use nurvoice_bridge::{BridgeError, ClientProof, CloudProof, KeyPair, UploadHeader};

/// How old a version 3 upload's signed time may be: the longest an upload
/// can wait in a mailbox, with room.
pub const CLOUD_UPLOAD_MAX_AGE_S: i64 = 7 * 24 * 3600;
/// How far in the future it may be (clock skew).
pub const CLOUD_UPLOAD_SKEW_S: i64 = 300;

#[cfg(feature = "bridge-worker")]
pub mod worker;

/// An opened upload object.
#[derive(Debug)]
pub struct BridgeUpload {
    /// The job the object is bound to; the request inside names the same.
    pub job: JobId,
    pub header: UploadHeader,
    pub audio: Vec<u8>,
    reply_key: [u8; 32],
}

impl BridgeUpload {
    /// The app's X25519 key the result is sealed to.
    pub fn reply_key(&self) -> &[u8; 32] {
        &self.reply_key
    }
}

/// A sealed result and where it goes on the bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultObject {
    pub mailbox: String,
    /// `{job}.result`.
    pub name: String,
    pub envelope: Vec<u8>,
}

fn format(m: impl Into<String>) -> BridgeError {
    BridgeError::Format(m.into())
}

/// Opens the upload object `name` (the last path segment in the node's
/// mailbox, `{job}.upload`) with the node's bridge key. Refuses an object
/// sealed for another job or name, a request inside it for another job and
/// a reply mailbox that is not the reply key's own.
pub fn open_upload(
    node: &KeyPair,
    name: &str,
    envelope: &[u8],
) -> Result<BridgeUpload, BridgeError> {
    open_upload_stream(node, name, &mut &envelope[..])
}

/// Öffnet denselben Upload aus einem Reader, ohne den Chiffretext zu sammeln.
pub fn open_upload_stream(
    node: &KeyPair,
    name: &str,
    input: &mut impl std::io::Read,
) -> Result<BridgeUpload, BridgeError> {
    let job_str = name
        .strip_suffix(".upload")
        .ok_or_else(|| format(format!("{name} is no upload object")))?;
    let job: JobId = job_str
        .parse()
        .map_err(|_| format(format!("{name}: no job id")))?;
    if job.to_string() != job_str {
        return Err(format(format!("{name}: job id not in canonical form")));
    }
    let (header, audio) = nurvoice_bridge::open_upload_stream(node, job_str, input)?;
    let reply_key =
        parse_hex32(&header.reply_key).ok_or_else(|| format("reply key is not 64 hex"))?;
    if !node.can_reach(&reply_key) {
        // no result could ever be sealed to it
        return Err(format("reply key is no usable key"));
    }
    if header.reply_mailbox != bridge_mailbox(&reply_key) {
        return Err(format("reply mailbox does not belong to the reply key"));
    }
    Ok(BridgeUpload {
        job,
        header,
        audio,
        reply_key,
    })
}

/// The paired client that sent `upload`, from the same token store HTTP
/// requests use: the client whose token made the upload's proof. A client
/// paired with a device id must send under that id, as its syncs must.
/// Refused: an unknown device id, no client with that token (never paired,
/// removed), a proof for other audio, job or reply key.
pub fn client_of(
    tokens: &dyn TokenStore,
    upload: &BridgeUpload,
) -> Result<ClientInfo, BridgeError> {
    proven_client(tokens, upload).map(|p| p.client)
}

/// The client an upload proved, with what it takes to ask the token store
/// once more ([`Proven::still_paired`]).
#[derive(Clone, Debug)]
pub struct Proven {
    pub client: ClientInfo,
    audio_sha256: [u8; 32],
    /// Proven by a grant (version 3): there is no pairing to look up again.
    cloud: bool,
}

impl Proven {
    /// Whether the proof in `header` still finds this client in `tokens`:
    /// asked again once the upload's job is in the queue, since the
    /// pairing may have been removed after [`proven_client`] looked.
    pub fn still_paired(&self, tokens: &dyn TokenStore, header: &UploadHeader) -> bool {
        if self.cloud {
            return true;
        }
        tokens
            .find_by_token_hash(&mut |key| {
                nurvoice_bridge::verify_client_proof_digest(key, header, &self.audio_sha256)
            })
            .is_some_and(|c| c.id == self.client.id && c.own == self.client.own)
    }
}

/// [`client_of`], keeping the audio's digest for a second look.
pub fn proven_client(
    tokens: &dyn TokenStore,
    upload: &BridgeUpload,
) -> Result<Proven, BridgeError> {
    proven_upload(tokens, None, upload, crate::cloud::now_s())
}

/// [`proven_client`] for a node that also takes version 3 uploads
/// (`cloud`): the grant must be valid at `now` (signature, expiry, cut-off,
/// blocklist) and the device key in it must have signed this upload
/// (`nurvoice_bridge::CloudProof`): the app's device id, the job, the reply
/// key, the time, the grant and the audio, so nothing of it can be changed
/// or redirected, and a grant without its device key is worth nothing.
pub fn proven_upload(
    tokens: &dyn TokenStore,
    cloud: Option<&crate::cloud::Cloud>,
    upload: &BridgeUpload,
    now: i64,
) -> Result<Proven, BridgeError> {
    if upload.header.version == nurvoice_bridge::UPLOAD_VERSION_CLOUD {
        return proven_cloud(cloud, upload, now);
    }
    let device = DeviceId::parse(&upload.header.client.device)
        .map_err(|_| format("upload names no device id"))?;
    if nurvoice_proto::pairing::parse_hex32(&upload.header.client.proof).is_none() {
        return Err(format("upload carries no readable proof"));
    }
    // hashed once, not once per paired token
    let audio_sha256 = nurvoice_bridge::audio_digest(&mut upload.audio.as_slice())
        .map_err(|e| format(format!("upload audio: {e}")))?;
    let client = tokens
        .find_by_token_hash(&mut |key| {
            nurvoice_bridge::verify_client_proof_digest(key, &upload.header, &audio_sha256)
        })
        .ok_or_else(|| format("upload proves no paired client's token"))?;
    if client.device.is_some_and(|d| d != device) {
        return Err(format(format!(
            "client {} is paired as another device than {device}",
            client.id
        )));
    }
    Ok(Proven {
        client,
        audio_sha256,
        cloud: false,
    })
}

fn proven_cloud(
    cloud: Option<&crate::cloud::Cloud>,
    upload: &BridgeUpload,
    now: i64,
) -> Result<Proven, BridgeError> {
    let cloud = cloud.ok_or_else(|| format("this node takes no grants"))?;
    let proof = upload
        .header
        .cloud
        .as_ref()
        .ok_or_else(|| format("upload carries no cloud proof"))?;
    DeviceId::parse(&upload.header.client.device).map_err(|_| format("upload names no device id"))?;
    let grant = cloud
        .check(&proof.grant, now)
        .map_err(|e| format(e.message))?;
    if proof.time > now + CLOUD_UPLOAD_SKEW_S || now - proof.time > CLOUD_UPLOAD_MAX_AGE_S {
        return Err(format("upload's signed time is out of range"));
    }
    let audio_sha256 = nurvoice_bridge::audio_digest(&mut upload.audio.as_slice())
        .map_err(|e| format(format!("upload audio: {e}")))?;
    let device_key = grant
        .device_key_bytes()
        .ok_or_else(|| format("grant names no device key"))?;
    if !nurvoice_bridge::verify_cloud_proof(&device_key, &upload.header, &audio_sha256) {
        return Err(format("upload is not signed by the grant's device key"));
    }
    Ok(Proven {
        client: cloud.client(&grant),
        audio_sha256,
        cloud: true,
    })
}

/// An upload whose grant the node refuses now, but which is the real thing:
/// a grant a trusted gate signed (expired, before the node's cut-off,
/// blocked bucket, a class this node does not serve), the device key's
/// signature over the upload and its audio intact. The error says what the
/// app is told (401 or 403). `None` for anything else (a forged or damaged
/// grant, a signature that does not hold, no cloud section): that is
/// dropped without an answer.
pub fn cloud_refusal(
    cloud: Option<&crate::cloud::Cloud>,
    upload: &BridgeUpload,
    now: i64,
) -> Option<ApiError> {
    if upload.header.version != nurvoice_bridge::UPLOAD_VERSION_CLOUD {
        return None;
    }
    let (cloud, proof) = (cloud?, upload.header.cloud.as_ref()?);
    let crate::cloud::Refusal::Told(e) = cloud.check_grant(&proof.grant, now).err()? else {
        return None;
    };
    let device_key = cloud.genuine_grant(&proof.grant)?.device_key_bytes()?;
    let digest = nurvoice_bridge::audio_digest(&mut upload.audio.as_slice()).ok()?;
    nurvoice_bridge::verify_cloud_proof(&device_key, &upload.header, &digest)
        .then(|| e.with_param(nurvoice_proto::grant::PARAM_GRANT_REFUSED))
}

/// Seals the finished `job` of `upload` to the app's reply key,
/// authenticated with the node's bridge key.
pub fn seal_result(
    node: &KeyPair,
    upload: &BridgeUpload,
    job: &Job,
) -> Result<ResultObject, BridgeError> {
    seal_job(node, upload, job, BridgeObjectKind::Result)
}

/// Seals the waiting state of `job` (see [`BridgeObjectKind::Wait`]).
pub fn seal_wait(
    node: &KeyPair,
    upload: &BridgeUpload,
    job: &Job,
) -> Result<ResultObject, BridgeError> {
    seal_job(node, upload, job, BridgeObjectKind::Wait)
}

fn seal_job(
    node: &KeyPair,
    upload: &BridgeUpload,
    job: &Job,
    kind: BridgeObjectKind,
) -> Result<ResultObject, BridgeError> {
    if job.id != upload.job {
        return Err(format(format!(
            "result of job {} for the upload of {}",
            job.id, upload.job
        )));
    }
    let id = upload.job.to_string();
    let json = serde_json::to_vec(job).map_err(|e| format(e.to_string()))?;
    Ok(ResultObject {
        mailbox: bridge_mailbox(&upload.reply_key),
        name: nurvoice_bridge::object_name(&id, kind),
        envelope: match kind {
            BridgeObjectKind::Wait => nurvoice_bridge::seal_wait(node, &upload.reply_key, &id, &json)?,
            _ => nurvoice_bridge::seal_result(node, &upload.reply_key, &id, &json)?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_bridge::{Binding, seal, write_upload_payload};
    use nurvoice_proto::api::TranscriptionRequest;
    use nurvoice_proto::pairing::fingerprint_hex;

    fn upload(
        node: &KeyPair,
        name: &str,
        job: JobId,
        reply: &[u8; 32],
        mailbox: String,
    ) -> Vec<u8> {
        let header = UploadHeader {
            version: nurvoice_bridge::UPLOAD_VERSION,
            client: ClientProof::default(),
            cloud: None,
            request: TranscriptionRequest {
                job_id: Some(job),
                ..Default::default()
            },
            mime: "audio/mp4".into(),
            file_name: None,
            reply_key: fingerprint_hex(reply),
            reply_mailbox: mailbox,
        };
        let mut plain = Vec::new();
        write_upload_payload(&header, &mut &b"audio"[..], &mut plain).unwrap();
        let job_str = name.split('.').next().unwrap();
        seal(
            &node.public(),
            None,
            &Binding::named(job_str, name),
            0,
            &plain,
        )
        .unwrap()
    }

    #[test]
    fn an_upload_opens_only_as_the_object_it_was_sealed_as() {
        let node = KeyPair::generate();
        let app = KeyPair::generate();
        let job = JobId::new();
        let name = format!("{job}.upload");
        let env = upload(
            &node,
            &name,
            job,
            &app.public(),
            bridge_mailbox(&app.public()),
        );
        let up = open_upload(&node, &name, &env).unwrap();
        assert_eq!(
            (up.job, &up.audio[..], up.reply_key()),
            (job, &b"audio"[..], &app.public())
        );

        for bad in [
            format!("{job}.result"),
            format!("{job}"),
            name.to_uppercase(),
            "x.upload".into(),
        ] {
            assert!(open_upload(&node, &bad, &env).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_reply_mailbox_must_be_the_reply_keys_own() {
        let node = KeyPair::generate();
        let app = KeyPair::generate();
        let job = JobId::new();
        let name = format!("{job}.upload");
        let other = bridge_mailbox(&KeyPair::generate().public());
        let env = upload(&node, &name, job, &app.public(), other);
        assert!(matches!(
            open_upload(&node, &name, &env),
            Err(BridgeError::Format(_))
        ));
    }

    /// An opened upload from `device`, its proof made with `token`.
    fn from_client(token: &str, device: &str) -> BridgeUpload {
        let app = KeyPair::generate();
        let job = JobId::new();
        let reply_key = fingerprint_hex(&app.public());
        let digest = nurvoice_bridge::audio_digest(&mut &b"audio"[..]).unwrap();
        let proof = nurvoice_bridge::client_proof(
            &nurvoice_bridge::token_key(token),
            device,
            &job.to_string(),
            &reply_key,
            &digest,
        );
        BridgeUpload {
            job,
            header: UploadHeader {
                version: nurvoice_bridge::UPLOAD_VERSION,
                client: ClientProof {
                    device: device.into(),
                    proof: fingerprint_hex(&proof),
                },
                cloud: None,
                request: TranscriptionRequest {
                    job_id: Some(job),
                    ..Default::default()
                },
                mime: "audio/mp4".into(),
                file_name: None,
                reply_key,
                reply_mailbox: bridge_mailbox(&app.public()),
            },
            audio: b"audio".to_vec(),
            reply_key: app.public(),
        }
    }

    #[test]
    fn an_upload_belongs_to_the_client_whose_token_made_its_proof() {
        let (phone, other) = (DeviceId::new(), DeviceId::new());
        let tokens = crate::auth::StaticTokens::new()
            .with(
                "phone-token",
                ClientInfo {
                    device: Some(phone),
                    ..ClientInfo::own("phone")
                },
            )
            .with("friend-token", ClientInfo::foreign("friend"));
        let c = client_of(&tokens, &from_client("phone-token", &phone.to_string())).unwrap();
        assert_eq!((c.id.as_str(), c.own), ("phone", true));
        // a client paired without a device id may send under any
        let c = client_of(&tokens, &from_client("friend-token", &other.to_string())).unwrap();
        assert_eq!((c.id.as_str(), c.own), ("friend", false));

        for (what, up) in [
            ("unknown token", from_client("guess", &phone.to_string())),
            (
                "another device",
                from_client("phone-token", &other.to_string()),
            ),
            ("no device id", from_client("phone-token", "phone")),
            ("other audio", {
                let mut u = from_client("phone-token", &phone.to_string());
                u.audio = b"other".to_vec();
                u
            }),
        ] {
            assert!(client_of(&tokens, &up).is_err(), "{what}");
        }
        // a store that cannot list its hashes takes no bridge uploads
        struct Opaque;
        impl TokenStore for Opaque {
            fn authenticate(&self, _: &str) -> Option<ClientInfo> {
                None
            }
        }
        assert!(client_of(&Opaque, &from_client("phone-token", &phone.to_string())).is_err());
    }

    /// Between the proof and the job in the queue a pairing can end; the
    /// second look uses the digest of the first and finds that out.
    #[test]
    fn a_proven_client_is_asked_for_again_after_its_job_is_queued() {
        let phone = DeviceId::new();
        let tokens = crate::auth::StaticTokens::new().with("phone-token", ClientInfo::own("phone"));
        let up = from_client("phone-token", &phone.to_string());
        let proven = proven_client(&tokens, &up).unwrap();
        assert!(proven.still_paired(&tokens, &up.header));
        // the pairing was removed
        let without = crate::auth::StaticTokens::new().with("friend-token", ClientInfo::foreign("friend"));
        assert!(!proven.still_paired(&without, &up.header));
        // the token now belongs to another client
        let renamed = crate::auth::StaticTokens::new().with("phone-token", ClientInfo::own("tablet"));
        assert!(!proven.still_paired(&renamed, &up.header));
    }

    /// A version 3 upload carrying `grant`, signed by `signer`.
    fn cloud_upload(
        signer: &nurvoice_proto::grant::SigningKey,
        grant: &str,
        time: i64,
    ) -> BridgeUpload {
        let mut up = from_client("x", &DeviceId::new().to_string());
        up.header.version = nurvoice_bridge::UPLOAD_VERSION_CLOUD;
        up.header.client.proof = String::new();
        let digest = nurvoice_bridge::audio_digest(&mut up.audio.as_slice()).unwrap();
        let msg = nurvoice_bridge::cloud_message(
            &up.header.client.device,
            &up.job.to_string(),
            &up.header.reply_key,
            time,
            grant,
            &digest,
        );
        up.header.cloud = Some(CloudProof {
            grant: grant.into(),
            time,
            sig: nurvoice_proto::grant::sig_hex(&nurvoice_proto::grant::sign_message(signer, &msg)),
        });
        up
    }

    fn a_grant(device: &nurvoice_proto::grant::SigningKey, gate: &nurvoice_proto::grant::SigningKey, issued: i64, expires: i64) -> String {
        nurvoice_proto::grant::Grant {
            v: nurvoice_proto::grant::GRANT_VERSION,
            anchor: nurvoice_proto::grant::AnchorKind::Apple,
            bucket: "ab".repeat(32),
            class: nurvoice_proto::grant::GrantClass::Beta,
            processor: "media".into(),
            device_key: fingerprint_hex(&device.verifying_key().to_bytes()),
            issued_at: issued,
            expires_at: expires,
            receipt_hash: None,
        }
        .sign(gate)
        .to_token()
    }

    /// A grant for key X with key Y's signature on the upload is worth
    /// nothing over the bridge; nor are an expired grant, one beyond the
    /// node's cut-off, a blocked bucket, or a node without a cloud section.
    #[test]
    fn a_cloud_upload_needs_the_grants_device_key_and_a_good_grant() {
        use nurvoice_proto::grant::SigningKey;
        let (gate, x, y) = (SigningKey::from_bytes(&[9; 32]), SigningKey::from_bytes(&[1; 32]), SigningKey::from_bytes(&[2; 32]));
        let now = crate::cloud::now_s();
        let tokens = crate::auth::StaticTokens::new();
        let cloud = crate::cloud::Cloud::new(crate::cloud::CloudConfig::new(vec![gate.verifying_key()]));
        let g = a_grant(&x, &gate, now - 10, now + 3600);

        let ok = proven_upload(&tokens, Some(&cloud), &cloud_upload(&x, &g, now), now).unwrap();
        assert!(ok.client.cloud.is_some() && !ok.client.own);
        assert_eq!(ok.client.id, format!("cloud:{}", fingerprint_hex(&x.verifying_key().to_bytes())));
        assert!(ok.still_paired(&tokens, &cloud_upload(&x, &g, now).header));

        // X's grant, Y's signature
        assert!(proven_upload(&tokens, Some(&cloud), &cloud_upload(&y, &g, now), now).is_err());
        // a grant that Y holds for Y, signed by X
        let gy = a_grant(&y, &gate, now - 10, now + 3600);
        assert!(proven_upload(&tokens, Some(&cloud), &cloud_upload(&x, &gy, now), now).is_err());
        // changed after signing
        let mut up = cloud_upload(&x, &g, now);
        up.audio = b"other".to_vec();
        assert!(proven_upload(&tokens, Some(&cloud), &up, now).is_err());
        let mut up = cloud_upload(&x, &g, now);
        up.header.reply_key = "00".repeat(32);
        assert!(proven_upload(&tokens, Some(&cloud), &up, now).is_err());
        // expired, from another gate, before the cut-off
        let old = a_grant(&x, &gate, now - 7200, now - 3600);
        assert!(proven_upload(&tokens, Some(&cloud), &cloud_upload(&x, &old, now), now).is_err());
        let other_gate = a_grant(&x, &SigningKey::from_bytes(&[8; 32]), now - 10, now + 3600);
        assert!(proven_upload(&tokens, Some(&cloud), &cloud_upload(&x, &other_gate, now), now).is_err());
        let mut cfg = crate::cloud::CloudConfig::new(vec![gate.verifying_key()]);
        cfg.not_before = now;
        let strict = crate::cloud::Cloud::new(cfg);
        assert!(proven_upload(&tokens, Some(&strict), &cloud_upload(&x, &g, now), now).is_err());
        // a blocked bucket
        let mut cfg = crate::cloud::CloudConfig::new(vec![gate.verifying_key()]);
        cfg.blocked = vec![(nurvoice_proto::grant::AnchorKind::Apple, "abababab".into())];
        let blocking = crate::cloud::Cloud::new(cfg);
        assert!(proven_upload(&tokens, Some(&blocking), &cloud_upload(&x, &g, now), now).is_err());
        // a signed time from the future or from long ago
        for t in [now + 3600, now - CLOUD_UPLOAD_MAX_AGE_S - 10] {
            assert!(proven_upload(&tokens, Some(&cloud), &cloud_upload(&x, &g, t), now).is_err(), "{t}");
        }
        // no cloud section: no grants
        assert!(proven_upload(&tokens, None, &cloud_upload(&x, &g, now), now).is_err());
        // and a version 3 header is no way around the token proof
        let mut up = from_client("phone-token", &DeviceId::new().to_string());
        up.header.version = nurvoice_bridge::UPLOAD_VERSION_CLOUD;
        assert!(proven_upload(&tokens, Some(&cloud), &up, now).is_err());
    }

    #[test]
    fn an_upload_with_a_reply_key_nothing_can_be_sealed_to_is_refused() {
        let node = KeyPair::generate();
        let job = JobId::new();
        let name = format!("{job}.upload");
        let zero = [0u8; 32];
        let env = upload(&node, &name, job, &zero, bridge_mailbox(&zero));
        assert!(open_upload(&node, &name, &env).is_err());
    }
}
