//! Where things live: HTTP paths, headers, ports, discovery names.
//!
//! The same paths are served over every transport (loopback HTTP, the Unix
//! socket, HTTPS on the LAN or a VPN address, and HTTP/1.1 inside an iroh
//! stream with [`IROH_ALPN`]). Paths with a `{...}` part are listed as a
//! prefix plus a helper that builds the full path.

use crate::api::JobId;
use crate::sync::{BlobHash, DeviceId};

/// Default TCP port of a node (HTTPS on the network, HTTP on 127.0.0.1).
pub const DEFAULT_PORT: u16 = 7473;

/// Bonjour / mDNS service type a node announces on the home network.
/// TXT records: [`TXT_DEVICE`], [`TXT_ROLES`], [`TXT_PROTO`], [`TXT_FINGERPRINT`].
pub const BONJOUR_SERVICE: &str = "_nurvoice._tcp";
/// TXT key: the node's [`DeviceId`] in its text form.
pub const TXT_DEVICE: &str = "id";
/// TXT key: comma-separated role names as in [`crate::api::Roles`].
pub const TXT_ROLES: &str = "roles";
/// TXT key: [`crate::PROTOCOL_VERSION`].
pub const TXT_PROTO: &str = "proto";
/// TXT key: the first 8 hex digits of the TLS certificate's SHA-256, so a
/// client can tell a paired node from a stranger before it connects.
pub const TXT_FINGERPRINT: &str = "fp";

/// ALPN of the iroh (QUIC) connection. One bidirectional stream per HTTP/1.1
/// request; the request and response bytes are exactly what TCP would carry.
pub const IROH_ALPN: &[u8] = b"nurvoice/1";

// --- node API -------------------------------------------------------------

/// GET: [`crate::api::Health`]. Answered without a token, but over the
/// network without a valid token only `protocol`, `version` and `roles`
/// are filled in.
pub const HEALTH: &str = "/health";
/// POST multipart: OpenAI-compatible transcription
/// ([`crate::api::TranscriptionRequest`] plus the `file` part).
pub const TRANSCRIPTIONS: &str = "/v1/audio/transcriptions";
/// GET `/v1/jobs`: list of [`crate::api::Job`] of the calling token.
pub const JOBS: &str = "/v1/jobs";
/// Prefix of `/v1/jobs/{id}` (GET: [`crate::api::Job`], DELETE: cancel) and
/// `/v1/jobs/{id}/result` (GET with `?wait=<s>`: long poll).
pub const JOBS_PREFIX: &str = "/v1/jobs/";
/// Query parameter of the long poll: seconds to hold the request open,
/// clamped by the node to [`MAX_WAIT_SECS`].
pub const WAIT_PARAM: &str = "wait";
/// Upper bound of a long poll; a client re-asks after
/// [`crate::api::Job::retry_after_s`].
pub const MAX_WAIT_SECS: u32 = 55;
/// PUT: [`crate::connect::PushTargets`] — where the node pushes when a job
/// of the calling client ends (own clients with a token only).
pub const PUSH: &str = "/v1/push";
/// POST: [`crate::pairing::RedeemRequest`] -> [`crate::pairing::RedeemAnswer`]
/// — trades the one-time code of a pairing ticket for the client's own
/// device token. Needs no token; the code is good for one call.
pub const PAIR_REDEEM: &str = "/v1/pair/redeem";
/// POST: [`crate::devices::IntroduceRequest`] ->
/// [`crate::devices::IntroduceAnswer`] — an own device asks this node for a
/// one-time code that only another device of the list can redeem (with a
/// [`crate::devices::RedeemProof`] in [`PAIR_REDEEM`]). Own tokens only.
pub const PAIR_INTRODUCE: &str = "/v1/pair/introduce";
/// POST: [`crate::devices::AcceptRequest`] -> 204 — an own device hands this
/// node the ticket of another device with an introduction code; the node
/// redeems it with its device key and syncs with that device from then on.
pub const PAIR_ACCEPT: &str = "/v1/pair/accept";
/// POST: [`crate::api::ClipboardRequest`] -> 204 — puts the text on the
/// node's clipboard. Only nurvoiced answers it (not part of protocol v1),
/// and only for the token of one of the user's own devices.
pub const CLIPBOARD: &str = "/v1/clipboard";

// --- sync -----------------------------------------------------------------

/// POST: [`crate::sync::SyncRequest`] -> [`crate::sync::SyncResponse`].
pub const SYNC: &str = "/v1/sync";
/// POST: [`crate::devices::DevicesMessage`] -> [`crate::devices::DevicesMessage`]
/// — the device list: the caller sends its list, the answer is the joined
/// one. Own tokens only; a device with the role compute-only takes no part.
pub const DEVICES: &str = "/v1/devices";
/// Prefix of `/v1/blobs/{hash}`: HEAD (size received so far in
/// [`UPLOAD_OFFSET`]), GET (with `Range`), PUT (resumable, see
/// [`UPLOAD_OFFSET`]).
pub const BLOBS_PREFIX: &str = "/v1/blobs/";

// --- router ---------------------------------------------------------------

/// GET: [`crate::sync::SwarmStatus`] (devices and what each has confirmed).
pub const SWARM: &str = "/v1/swarm";
/// Prefix of `/v1/swarm/{device}`: DELETE removes a device from the swarm,
/// so cached ops no longer wait for it.
pub const SWARM_PREFIX: &str = "/v1/swarm/";

// --- headers --------------------------------------------------------------

/// `Authorization: Bearer <token>`; loopback and the Unix socket may omit it.
pub const AUTHORIZATION: &str = "Authorization";
/// Idempotency of a transcription upload: the client's [`JobId`]. The same
/// key a second time returns the existing job, never a second one. The form
/// field `job_id` means the same.
pub const IDEMPOTENCY_KEY: &str = "Idempotency-Key";
/// Optional on POST and its matching DELETE. Scopes a router cancellation
/// to one upload, never changes job identity or grants access.
pub const ATTEMPT_HEADER: &str = "NurVoice-Attempt";
/// Resumable blob upload. HEAD answers with the bytes stored so far; PUT
/// carries the offset its body starts at and must match it (409 otherwise).
pub const UPLOAD_OFFSET: &str = "Upload-Offset";
/// PUT: the blob's full size, so the node knows when it is complete.
pub const UPLOAD_LENGTH: &str = "Upload-Length";
/// The sending device on sync and blob requests.
pub const DEVICE_HEADER: &str = "NurVoice-Device";
/// What a transcription needs of the node, for a router that picks one
/// before the form fields arrive: [`WANTS_SPEAKERS`] for a gespräch.
pub const WANTS_HEADER: &str = "NurVoice-Wants";
/// [`WANTS_HEADER`]: a node with speaker separation if there is one.
pub const WANTS_SPEAKERS: &str = "speakers";
/// The audio must not reach an external service: a router leaves out every
/// node that hands audio to one (`Health::external_processor`). One that
/// does not say `external_processor` at all may not know this.
pub const WANTS_NO_EXTERNAL: &str = "no-external";
/// Standard `Retry-After` (seconds) on 202 / 429 / 503.
pub const RETRY_AFTER: &str = "Retry-After";

// --- NurVoice Connect -----------------------------------------------------

/// POST: [`crate::connect::PushRegister`] -> [`crate::connect::PushRegistered`].
pub const CONNECT_PUSH_REGISTER: &str = "/connect/v1/push/register";
/// POST: [`crate::connect::BindActivity`] -> 204.
pub const CONNECT_PUSH_ACTIVITY: &str = "/connect/v1/push/activity";
/// POST: [`crate::connect::WakeHandle`] (a node asks the gateway to send a
/// content-free push to a handle).
pub const CONNECT_PUSH_WAKE: &str = "/connect/v1/push/wake";
/// DELETE with the handle as bearer: forget the handle.
pub const CONNECT_PUSH_UNREGISTER: &str = "/connect/v1/push/register";
/// POST: [`crate::grant::GrantRequest`] -> [`crate::grant::GrantResponse`]
/// (the gate issues a grant). 404 when the gate is off.
pub const CONNECT_GRANT: &str = "/connect/v1/grant";
/// POST: [`crate::grant::GrantRequest`] with an assertion (no attestation,
/// `transactions` ignored) -> [`crate::grant::ForgetResponse`]: the gate
/// forgets what it keeps for the installation (attest keys and counters).
pub const CONNECT_GRANT_FORGET: &str = "/connect/v1/grant/forget";
/// GET: [`crate::grant::GateKey`], the gate's public signing key.
pub const CONNECT_GRANT_KEY: &str = "/connect/v1/grant/key";
/// Prefix of `/connect/v1/bridge/{mailbox}/{object}` (PUT / GET / DELETE of a
/// [`crate::connect::BridgeEnvelope`]); off by default.
pub const CONNECT_BRIDGE_PREFIX: &str = "/connect/v1/bridge/";

/// Response header of every bridge answer: the gateway's X25519 public key
/// (64 hex), against which a mailbox owner computes its access proof.
pub const BRIDGE_GATEWAY_KEY: &str = "x-nurvoice-bridge-key";
/// Request header of a mailbox owner: the public key the mailbox is named
/// after (64 hex). With it goes `Authorization: Bearer <proof>`, the proof
/// being `nurvoice_bridge::mailbox_access` (64 hex).
pub const BRIDGE_MAILBOX_KEY: &str = "x-nurvoice-mailbox-key";

/// `/v1/jobs/{id}`
pub fn job_path(id: &JobId) -> String {
    format!("{JOBS_PREFIX}{id}")
}

/// `/v1/jobs/{id}/result?wait={secs}`
pub fn job_result_path(id: &JobId, wait_secs: u32) -> String {
    format!(
        "{JOBS_PREFIX}{id}/result?{WAIT_PARAM}={}",
        wait_secs.min(MAX_WAIT_SECS)
    )
}

/// `/v1/blobs/{hash}`
pub fn blob_path(hash: &BlobHash) -> String {
    format!("{BLOBS_PREFIX}{hash}")
}

/// `/v1/swarm/{device}`
pub fn swarm_device_path(device: &DeviceId) -> String {
    format!("{SWARM_PREFIX}{device}")
}

/// `/connect/v1/bridge/{mailbox}/{object}`
pub fn bridge_path(mailbox: &str, object: &str) -> String {
    format!("{CONNECT_BRIDGE_PREFIX}{mailbox}/{object}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_paths() {
        let id = JobId::parse("0192f1e4-7a3b-7c00-8000-000000000001").unwrap();
        assert_eq!(
            job_path(&id),
            "/v1/jobs/0192f1e4-7a3b-7c00-8000-000000000001"
        );
        assert_eq!(
            job_result_path(&id, 300),
            "/v1/jobs/0192f1e4-7a3b-7c00-8000-000000000001/result?wait=55"
        );
        let h = BlobHash::from_bytes([0xab; 32]);
        assert_eq!(blob_path(&h), format!("/v1/blobs/{}", "ab".repeat(32)));
        assert_eq!(bridge_path("m", "o"), "/connect/v1/bridge/m/o");
    }
}
