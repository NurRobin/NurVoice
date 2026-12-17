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
//! - Migration: a device paired before the list existed writes its record
//!   at its next contact; its token is then bound to its device id.

use std::sync::Mutex;
use std::time::Duration;

use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::devices::{
    DeviceList, DeviceRecord, DeviceRole, DevicesMessage, IntroduceAnswer, NewDevice, WriteError,
};
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::sync::DeviceId;
use std::sync::Arc;

use crate::auth::ClientInfo;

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

    /// Ends every pairing of the device `device` (also an unbound one named
    /// `name`) and every code bound to it.
    fn revoke(&self, device: DeviceId, name: &str) -> Result<usize, String>;

    /// Binds the token of client `client` to `device` when it has none yet.
    fn bind_device(&self, client: &str, device: DeviceId) -> Result<(), String>;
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

    /// Persists and applies the consequences of a merge. Called with the
    /// list lock held.
    fn settle(&self, list: &DeviceList, report: &nurvoice_proto::devices::MergeReport) -> Result<(), ApiError> {
        if report.changed {
            let all: Vec<DeviceRecord> = list.records().cloned().collect();
            self.rows.save(&all).map_err(internal)?;
        }
        for id in &report.removed {
            let name = list.get(id).map(|r| r.body.name.clone()).unwrap_or_default();
            let n = self.tokens.revoke(*id, &name).map_err(internal)?;
            log::info!("device {id} was removed from the list; {n} pairing(s) ended");
        }
        Ok(())
    }

    /// Writes this node's own entry (name, role, ticket without token).
    pub fn announce_self(&self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        match l.live(&d.id) {
            Some(r) if r.body.name == d.name && r.body.role == d.role && r.body.ticket == d.ticket => {
                return Ok(());
            }
            _ => {}
        }
        if l.get(&d.id).is_some_and(|r| !r.is_live()) {
            // removed: only a rejoin by the key lifts it
            return Ok(());
        }
        let report = l.announce(d, self.me, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// Adds or updates a device as this node's own write (a scan of it).
    pub fn announce(&self, d: NewDevice, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.announce(d, self.me, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// Removes a device: tombstone, and its token ends here at once.
    pub fn remove(&self, id: DeviceId, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.remove(id, self.me, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    /// This node joins again after its own removal, signed with its key.
    pub fn rejoin_self(&self, key: &SigningKey, now_ms: u64) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.rejoin(self.me, key, now_ms).map_err(write_error)?;
        self.settle(&l, &report)
    }

    fn check_member(&self, l: &DeviceList, caller: &ClientInfo) -> Result<(), ApiError> {
        if !caller.own {
            return Err(ApiError::new(ErrorCode::Forbidden, "this token may not use the device list"));
        }
        if let Some(d) = caller.device
            && l.get(&d).is_some()
            && l.role_of(&d) != Some(DeviceRole::Full)
        {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "this device is removed or takes no part",
            ));
        }
        Ok(())
    }

    /// `POST /v1/devices`: joins the caller's list, answers the joined one.
    pub fn exchange(&self, caller: &ClientInfo, msg: DevicesMessage) -> Result<DevicesMessage, ApiError> {
        let mut l = self.lock();
        self.check_member(&l, caller)?;
        // migration: a token from before the list learns its device here,
        // from the record the caller writes for itself
        if caller.device.is_none() && msg.records.iter().any(|r| r.id == msg.device) {
            self.tokens.bind_device(&caller.id, msg.device).map_err(internal)?;
        }
        let report = l.merge(msg.records);
        self.settle(&l, &report)?;
        Ok(l.message(self.me))
    }

    /// The answer of a peer to our own list message: joins it. No caller
    /// check, the peer is one this node holds a token of.
    pub fn absorb(&self, msg: DevicesMessage) -> Result<(), ApiError> {
        let mut l = self.lock();
        let report = l.merge(msg.records);
        self.settle(&l, &report)
    }

    /// `POST /v1/pair/introduce`: a code for `target`, bound to its key.
    pub fn introduce(&self, caller: &ClientInfo, target: DeviceId) -> Result<IntroduceAnswer, ApiError> {
        let l = self.lock();
        self.check_member(&l, caller)?;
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
