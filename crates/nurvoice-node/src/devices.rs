//! The device list at a node: `POST /v1/devices` (list exchange) and
//! `POST /v1/pair/introduce` (a one-time code for another listed device).
//! The rules and the merge are in [`nurvoice_proto::devices`]; this is where
//! they meet tokens:
//!
//! - Only the user's own devices (tokens with `own`) take part, and a device
//!   the list marks removed or compute-only does not, even with a token.
//! - A tombstone that arrives (or is written here) strikes the token of the
//!   removed device at once ([`Introductions::revoke`]).
//! - An introduction code is issued only for a device that is on the list
//!   and not removed, bound to that device's key (rules a and b); redeeming
//!   checks the list again (rule c, [`DeviceBook::may_redeem`]).
//! - Migration: a device paired before the list existed binds its token at
//!   its next contact with a [`BindProof`] signed by its device key, but
//!   only to an entry that was on this node's list before the request; a
//!   token that brings its own new entry is turned away. A token without a
//!   device id may not use the list or an introduction once a list exists,
//!   may sync only when it is of the kind [`PairKind::App`], and is never
//!   found by a name when a device is removed.
//! - What a peer answers is taken only from a peer this node knows as an
//!   own device of the list ([`ListPeer`]); see [`DeviceBook::absorb`].

use std::sync::Mutex;
use std::time::Duration;

use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::devices::{
    BindProof, DeviceList, DeviceRecord, DeviceRole, DevicesMessage, IntroduceAnswer, NewDevice, WriteError,
};
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::sync::DeviceId;
use std::sync::Arc;

use crate::auth::{ClientInfo, PairKind};

/// How long an introduction code works.
pub const INTRODUCE_VALID: Duration = Duration::from_secs(10 * 60);

/// Where the list is kept between runs.
pub trait DeviceRows: Send + Sync + 'static {
    fn load(&self) -> Result<Vec<DeviceRecord>, String>;
    fn save(&self, records: &[DeviceRecord]) -> Result<(), String>;
}

/// What the list needs of the token table.
pub trait Introductions: Send + Sync + 'static {
    /// A one-time code for the device `target` (whose key is `key`), good
    /// for `valid_for`, to be redeemed under the client name `name` with a
    /// proof of that key.
    fn offer_bound(
        &self,
        name: &str,
        target: DeviceId,
        key: [u8; 32],
        valid_for: Duration,
    ) -> Result<String, String>;

    /// Ends every pairing bound to the device `device` and every code bound
    /// to it, and stops syncing with it. Never by a name: a name is chosen
    /// by whoever pairs.
    fn revoke(&self, device: DeviceId) -> Result<usize, String>;

    /// Binds the token of client `client` to `device` when it has none yet;
    /// a bound token is a desktop ([`PairKind::Desktop`]).
    fn bind_device(&self, client: &str, device: DeviceId) -> Result<(), String>;
}

/// Who answered a list message of this node: the device this node expects
/// there. It decides whether the answer is taken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListPeer {
    /// A peer paired for a device id (a linked or configured peer).
    Device(DeviceId),
    /// A peer reached over iroh: the endpoint id is the device key.
    Key([u8; 32]),
}

/// [`DeviceRows`] in memory.
#[derive(Default)]
pub struct MemoryRows(Mutex<Vec<DeviceRecord>>);

impl DeviceRows for MemoryRows {
    fn load(&self) -> Result<Vec<DeviceRecord>, String> {
        Ok(self.0.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }
    fn save(&self, records: &[DeviceRecord]) -> Result<(), String> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = records.to_vec();
        Ok(())
    }
}

/// The node's copy of the device list.
pub struct DeviceBook {
    me: DeviceId,
    list: Mutex<DeviceList>,
    rows: Arc<dyn DeviceRows>,
    tokens: Arc<dyn Introductions>,
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    log::warn!("device list: {e}");
    ApiError::new(ErrorCode::Internal, "the device list failed")
}

fn short(id: &DeviceId) -> String {
    id.to_string().chars().take(8).collect()
}

/// The client name an introduced device gets at the issuer: the list's name
/// plus a piece of its id, so a name taken by another device is never
/// replaced.
pub fn introduced_name(rec: &DeviceRecord) -> String {
    format!("{} {}", rec.body.name, short(&rec.id))
}

impl DeviceBook {
    pub fn open(
        me: DeviceId,
        rows: Arc<dyn DeviceRows>,
        tokens: Arc<dyn Introductions>,
    ) -> Result<Self, String> {
        let list = DeviceList::from_records(rows.load()?);
        Ok(Self { me, list: Mutex::new(list), rows, tokens })
    }

    pub fn device(&self) -> DeviceId {
        self.me
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DeviceList> {
        self.list.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn snapshot(&self) -> DeviceList {
        self.lock().clone()
    }

    /// The role of a live device on the list.
    pub fn role_of(&self, id: &DeviceId) -> Option<DeviceRole> {
        self.lock().role_of(id)
    }

    /// True when this device itself is on the list and removed.
    pub fn removed_self(&self) -> bool {
        let l = self.lock();
        l.get(&self.me).is_some() && l.live(&self.me).is_none()
    }

    /// Whether the device `id` may take a token now: listed and not removed.
    /// A code bound to a removed device is worth nothing (rule c).
    pub fn may_redeem(&self, id: &DeviceId) -> bool {
        self.lock().role_of(id) == Some(DeviceRole::Full)
    }

    /// Whether the device `id` with key `key` may take a token bound to its
    /// id (a phone paired by an ordinary code): not on the list yet, or live
    /// with that key. Never a removed device or another key.
    pub fn may_bind(&self, id: &DeviceId, key: &[u8; 32]) -> bool {
        let l = self.lock();
        match l.get(id) {
            None => true,
            Some(r) => r.is_live() && r.key == *key,
        }
    }

    /// Lists a device this node paired (a phone that proved its key when it
    /// redeemed a code) as this node's own write, unsigned until the device
    /// signs its entry. An entry that is there stays as it is.
    pub fn adopt(&self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        if l.get(&d.id).is_some() {
            return Ok(());
        }
        let report = l.announce(d, self.me, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// Persists and applies the consequences of a merge. Called with the
    /// list lock held.
    fn settle(&self, list: &DeviceList, report: &nurvoice_proto::devices::MergeReport) -> Result<(), ApiError> {
        if report.changed {
            let all: Vec<DeviceRecord> = list.records().cloned().collect();
            self.rows.save(&all).map_err(internal)?;
        }
        for id in &report.removed {
            let n = self.tokens.revoke(*id).map_err(internal)?;
            log::info!("device {id} was removed from the list; {n} pairing(s) ended");
        }
        Ok(())
    }

    /// Writes this node's own entry (name, role, ticket without token),
    /// signed with its device key.
    pub fn announce_self(&self, d: NewDevice, key: &SigningKey, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        match l.live(&d.id) {
            Some(r) if r.body.name == d.name && r.body.role == d.role && r.body.ticket == d.ticket && r.origin.is_some() => {
                return Ok(());
            }
            _ => {}
        }
        if l.get(&d.id).is_some_and(|r| !r.is_live()) {
            // removed: only a rejoin by the key lifts it
            return Ok(());
        }
        let report = l.announce_self(d, key, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// Adds or updates a device as this node's own write (a scan of it).
    pub fn announce(&self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.announce(d, self.me, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// Removes a device, signed with this node's key: tombstone, and its
    /// token ends here at once.
    pub fn remove(&self, id: DeviceId, key: &SigningKey, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.remove(id, key, self.me, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// This node joins again after its own removal, signed with its key.
    pub fn rejoin_self(&self, key: &SigningKey, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.rejoin(self.me, key, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// What a caller of the list or of an introduction must be: one of the
    /// user's own devices, bound to a device id once a list exists, and not
    /// removed or compute-only.
    pub fn check_member(&self, caller: &ClientInfo) -> Result<(), ApiError> {
        self.check_member_in(&self.lock(), caller)
    }

    fn check_member_in(&self, l: &DeviceList, caller: &ClientInfo) -> Result<(), ApiError> {
        if !caller.own {
            return Err(ApiError::new(ErrorCode::Forbidden, "this token may not use the device list"));
        }
        match caller.device {
            None if !l.is_empty() => {
                return Err(ApiError::new(ErrorCode::Forbidden, "this token belongs to no device of the list"));
            }
            Some(d) if l.get(&d).is_some() && l.role_of(&d) != Some(DeviceRole::Full) => {
                return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed or takes no part"));
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether the token of an own client may sync and fetch blobs: not when
    /// it is bound to a device that is removed or compute-only. A token bound
    /// to no device may only while no list exists or when it is an app
    /// ([`PairKind::App`]): a phone paired by QR code has no device key to
    /// bind with, and sync is all it does; it never reaches the list or an
    /// introduction ([`Self::check_member`]). An unbound desktop or old token
    /// is turned away once a list exists.
    pub fn may_sync(&self, client: &ClientInfo) -> bool {
        let l = self.lock();
        match client.device {
            Some(d) => l.get(&d).is_none() || l.role_of(&d) == Some(DeviceRole::Full),
            None => l.is_empty() || client.kind == PairKind::App,
        }
    }

    /// A copy of the entry of a live device.
    pub fn live_record(&self, id: &DeviceId) -> Option<DeviceRecord> {
        self.lock().live(id).cloned()
    }

    /// The device `peer` stands for, when this node syncs with it: on the
    /// list, live, with the full role.
    pub fn peer_device(&self, peer: ListPeer) -> Option<DeviceId> {
        peer_device_in(&self.lock(), peer)
    }

    /// Whether this node may sync with `peer` and place jobs on it. A peer
    /// made for a device needs that device live on the list with the full
    /// role. A peer known by its key is the same once any entry (live or
    /// removed, whatever its role) carries that key; a key the list does not
    /// know at all is a peer of the configuration only and is the list's
    /// business no further.
    pub fn peer_listed(&self, peer: ListPeer) -> bool {
        let l = self.lock();
        match peer {
            ListPeer::Device(_) => peer_device_in(&l, peer).is_some(),
            ListPeer::Key(k) => peer_device_in(&l, peer).is_some() || !l.records().any(|r| r.key == k),
        }
    }

    /// `POST /v1/devices`: joins the caller's list, answers the joined one.
    pub fn exchange(&self, caller: &ClientInfo, msg: DevicesMessage) -> Result<DevicesMessage, ApiError> {
        let mut l = self.lock();
        if caller.device.is_none() && caller.own && !l.is_empty() {
            // a token from before the list: the device proves with its key
            // that the token is its own, on this node. It binds only to an
            // entry this node already had, never to one this very request
            // brings (the caller could sign that itself), and nothing of
            // the message is taken now.
            let proved = l.live(&msg.device).is_some_and(|r| {
                r.body.role == DeviceRole::Full && msg.bind.as_ref().is_some_and(|b| b.verify(&r.key, msg.device, self.me))
            });
            if !proved {
                return Err(ApiError::new(ErrorCode::Forbidden, "this token belongs to no device of the list"));
            }
            self.tokens.bind_device(&caller.id, msg.device).map_err(internal)?;
            return Ok(l.message(self.me));
        }
        self.check_member_in(&l, caller)?;
        let report = l.merge(msg.records);
        self.settle(&l, &report)?;
        Ok(l.message(self.me))
    }

    /// The answer of `peer` to our own list message: joined only when the
    /// peer is an own device of the list (live, full role) and the message
    /// says it is that device. Not when this node is removed itself.
    pub fn absorb(&self, peer: ListPeer, msg: DevicesMessage) -> Result<(), ApiError> {
        let mut l = self.lock();
        if l.get(&self.me).is_some() && l.live(&self.me).is_none() {
            return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed"));
        }
        if peer_device_in(&l, peer) != Some(msg.device) {
            return Err(ApiError::new(ErrorCode::Forbidden, "the answer is not from a device of the list"));
        }
        let report = l.merge(msg.records);
        self.settle(&l, &report)
    }

    /// The message to send `peer` (the device it is on the list as): this
    /// node's list, with the proof that binds the token the peer holds of it
    /// when the peer is known.
    pub fn message_for(&self, key: &SigningKey, peer: Option<DeviceId>) -> DevicesMessage {
        let mut m = self.lock().message(self.me);
        m.bind = peer.map(|p| BindProof::sign(key, self.me, p));
        m
    }

    /// `POST /v1/pair/introduce`: a code for `target`, bound to its key.
    pub fn introduce(&self, caller: &ClientInfo, target: DeviceId) -> Result<IntroduceAnswer, ApiError> {
        let l = self.lock();
        self.check_member_in(&l, caller)?;
        if l.get(&self.me).is_some() && l.live(&self.me).is_none() {
            return Err(ApiError::new(ErrorCode::Forbidden, "this device is removed"));
        }
        if target == self.me {
            return Err(ApiError::new(ErrorCode::BadRequest, "a device is not introduced to itself"));
        }
        let rec = l
            .live(&target)
            .filter(|r| r.body.role == DeviceRole::Full)
            .ok_or_else(|| ApiError::new(ErrorCode::Forbidden, "that device is not on the list"))?;
        let code = self
            .tokens
            .offer_bound(&introduced_name(rec), target, rec.key, INTRODUCE_VALID)
            .map_err(internal)?;
        Ok(IntroduceAnswer { code, issuer: self.me })
    }
}

fn peer_device_in(l: &DeviceList, peer: ListPeer) -> Option<DeviceId> {
    let rec = match peer {
        ListPeer::Device(d) => l.live(&d)?,
        ListPeer::Key(k) => l.live_records().find(|r| r.key == k)?,
    };
    (rec.body.role == DeviceRole::Full).then_some(rec.id)
}

fn write_error(e: WriteError) -> ApiError {
    match e {
        WriteError::Unknown => ApiError::new(ErrorCode::NotFound, "no such device"),
        WriteError::NotRemoved | WriteError::WrongKey | WriteError::Rejected(_) => {
            ApiError::new(ErrorCode::BadRequest, "the device list refused the change")
        }
    }
}

// --------------------------------------------------------------- endpoints

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use nurvoice_proto::devices::IntroduceRequest;

use crate::error::{Failure, bad_request, not_found};
use crate::server::{Auth, Shared};

fn book(s: &Shared) -> Result<&Arc<DeviceBook>, Failure> {
    s.devices.as_ref().ok_or_else(|| not_found("device list"))
}

fn member(caller: &crate::auth::Caller) -> Result<&ClientInfo, Failure> {
    caller
        .client()
        .ok_or_else(|| Failure::new(ErrorCode::Forbidden, "the device list needs a device token"))
}

pub(crate) async fn post_devices(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<DevicesMessage>, Failure> {
    crate::auth::local_json(&caller, &headers)?;
    let book = Arc::clone(book(&s)?);
    let client = member(&caller)?.clone();
    let msg: DevicesMessage =
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("invalid device list: {e}")))?;
    let out = tokio::task::spawn_blocking(move || book.exchange(&client, msg))
        .await
        .map_err(|e| Failure(internal(e)))??;
    Ok(Json(out))
}

pub(crate) async fn post_introduce(
    State(s): State<Arc<Shared>>,
    Auth(caller): Auth,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<IntroduceAnswer>, Failure> {
    crate::auth::local_json(&caller, &headers)?;
    let book = Arc::clone(book(&s)?);
    let client = member(&caller)?.clone();
    let req: IntroduceRequest =
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("invalid request: {e}")))?;
    let out = tokio::task::spawn_blocking(move || book.introduce(&client, req.target))
        .await
        .map_err(|e| Failure(internal(e)))??;
    Ok(Json(out))
}
