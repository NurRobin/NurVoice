//! The HTTPS bridge: a mailbox per node for end-to-end encrypted objects,
//! for iOS background transfers when the node is not directly reachable.
//!
//! Only objects that start with a valid `BridgeEnvelope` header are taken,
//! so the bridge stores ciphertext only. Waiting (`?wait=s`) parks on a
//! notification, there is no polling; expired objects are removed when a
//! mailbox is touched and by a sweep that runs at most hourly, triggered by
//! uploads. Nothing runs while nobody uses the bridge.
//!
//! Quotas hold under concurrency: an upload reserves its bytes against the
//! mailbox and the total while it streams in (and stops as soon as they run
//! out), and every change to stored objects happens under one lock, so the
//! byte counts always match the disk.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::connect::BridgeEnvelope;
use nurvoice_bridge::KeyPair;
use nurvoice_proto::connect::bridge_mailbox;
use nurvoice_proto::endpoints::{BRIDGE_MAILBOX_KEY, MAX_WAIT_SECS};
use nurvoice_proto::pairing::parse_hex32;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::config::BridgeConfig;
use crate::http::{Failure, HttpResult};
use crate::limit::IpKey;

const SWEEP_EVERY: Duration = Duration::from_secs(3600);
const TMP_PREFIX: &str = ".tmp-";
/// An upload that sends nothing for this long is dropped.
pub(crate) const UPLOAD_IDLE: Duration = Duration::from_secs(60);
/// The gateway's X25519 key in the store directory: mailbox owners compute
/// their access proof against it.
const KEY_FILE: &str = "gateway.key";

pub struct Bridge {
    dir: PathBuf,
    cfg: BridgeConfig,
    /// Held for every change to stored objects (commit, delete, sweeps).
    /// Taken before `state`, never the other way round.
    files: Mutex<()>,
    state: Mutex<State>,
    waiters: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    rng: SystemRandom,
    key: KeyPair,
}

/// Reads the gateway key from `path`, or creates it there (`0600`).
fn load_or_create_key(path: &Path) -> anyhow::Result<KeyPair> {
    use std::io::Write;
    match std::fs::read(path) {
        Ok(b) => {
            let secret: [u8; 32] = b
                .try_into()
                .map_err(|_| anyhow::anyhow!("{}: the gateway key must be 32 bytes", path.display()))?;
            Ok(KeyPair::from_secret(secret))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = KeyPair::generate();
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            let mut f = o.open(path)?;
            f.write_all(&key.secret_bytes())?;
            f.sync_all()?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

fn no_access(msg: &str) -> Failure {
    Failure::new(ErrorCode::InvalidToken, msg)
}

#[derive(Default, Debug)]
struct Usage {
    /// Committed objects.
    stored: u64,
    /// Uploads to this mailbox still streaming in.
    reserved: u64,
}

struct State {
    /// Committed objects in all mailboxes.
    total: u64,
    /// Uploads still streaming in, in all mailboxes.
    reserved: u64,
    mailboxes: HashMap<String, Usage>,
    uploads_per_ip: HashMap<IpKey, usize>,
    /// What each client address stored within the TTL, and has in flight.
    sources: HashMap<IpKey, Source>,
    /// The shares of addresses dropped from a full `sources` table.
    overflow: Source,
    /// Size of the `sources` table ([`max_sources`]).
    max_sources: usize,
    last_sweep: Instant,
    notify: HashMap<String, Arc<Notify>>,
}

/// The least an object counts against its address's share, so a source
/// cannot fill the disk with millions of tiny files.
const MIN_CHARGE: u64 = 256 * 1024;

/// One client address's share of the store: bytes per hour of upload
/// (never refunded, they age out with the TTL) and bytes streaming in.
#[derive(Default, Debug)]
struct Source {
    hours: VecDeque<(u64, u64)>,
    reserved: u64,
}

impl Source {
    /// Bytes charged within the last `ttl_hours`; older hours are dropped.
    fn used(&mut self, now_hour: u64, ttl_hours: u64) -> u64 {
        while self
            .hours
            .front()
            .is_some_and(|(h, _)| h + ttl_hours <= now_hour)
        {
            self.hours.pop_front();
        }
        self.hours.iter().map(|(_, b)| b).sum()
    }

    fn charge(&mut self, now_hour: u64, bytes: u64) {
        match self.hours.back_mut() {
            Some((h, b)) if *h == now_hour => *b += bytes,
            _ => self.hours.push_back((now_hour, bytes)),
        }
    }

    /// Takes over the hours of `other`, kept in order.
    fn absorb(&mut self, other: Source) {
        for (hour, bytes) in other.hours {
            match self.hours.binary_search_by_key(&hour, |(h, _)| *h) {
                Ok(i) => self.hours[i].1 += bytes,
                Err(i) => self.hours.insert(i, (hour, bytes)),
            }
        }
    }
}

fn hour_now() -> u64 {
    ms(SystemTime::now()) / 3_600_000
}

/// Addresses tracked at once: more than the store holds objects at the
/// least charge, so the table only fills when addresses stored and
/// deleted again, many times the store within the TTL.
fn max_sources(cfg: &BridgeConfig) -> usize {
    usize::try_from(cfg.max_total_bytes / MIN_CHARGE)
        .unwrap_or(usize::MAX)
        .saturating_add(1)
        .max(1024)
}

impl State {
    /// The share of `ip`, tracked from now on. A full table first forgets
    /// addresses that hold nothing, then the one that holds least: its
    /// bytes move to the overflow, which only refuses newcomers once it
    /// alone holds as much as the whole store may.
    fn source(&mut self, ip: IpKey, cfg: &BridgeConfig) -> HttpResult<&mut Source> {
        let max = self.max_sources;
        if !self.sources.contains_key(&ip) && self.sources.len() >= max {
            let (now, ttl) = (hour_now(), cfg.ttl_hours);
            self.sources
                .retain(|_, s| s.reserved > 0 || s.used(now, ttl) > 0);
            if self.sources.len() >= max {
                if self.overflow.used(now, ttl) >= cfg.max_total_bytes {
                    return Err(source_full());
                }
                let least = self
                    .sources
                    .iter_mut()
                    .filter(|(_, s)| s.reserved == 0)
                    .map(|(k, s)| (s.used(now, ttl), *k))
                    .min();
                // every address has an upload streaming in: the uploads
                // cap bounds that, so this is a moment, not a state
                let Some((_, key)) = least else {
                    return Err(storage_full());
                };
                if let Some(s) = self.sources.remove(&key) {
                    self.overflow.absorb(s);
                }
            }
        }
        Ok(self.sources.entry(ip).or_default())
    }

    fn usage(&mut self, mailbox: &str) -> &mut Usage {
        self.mailboxes.entry(mailbox.to_string()).or_default()
    }

    fn forget_if_empty(&mut self, mailbox: &str) {
        if self
            .mailboxes
            .get(mailbox)
            .is_some_and(|u| u.stored == 0 && u.reserved == 0)
        {
            self.mailboxes.remove(mailbox);
        }
    }

    fn set_stored(&mut self, mailbox: &str, bytes: u64) {
        self.usage(mailbox).stored = bytes;
        self.forget_if_empty(mailbox);
    }

    fn release_source(&mut self, ip: IpKey, bytes: u64) {
        if let Some(s) = self.sources.get_mut(&ip) {
            s.reserved = s.reserved.saturating_sub(bytes);
        }
    }

    fn release(&mut self, mailbox: &str, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.reserved = self.reserved.saturating_sub(bytes);
        let u = self.usage(mailbox);
        u.reserved = u.reserved.saturating_sub(bytes);
        self.forget_if_empty(mailbox);
    }
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub name: String,
    pub size: u64,
    pub modified_ms: u64,
}

#[derive(Serialize, Debug)]
pub struct Listing {
    pub objects: Vec<ObjectInfo>,
}

/// 32 lower-case hex digits (`bridge_mailbox`).
pub fn valid_mailbox(m: &str) -> bool {
    m.len() == 32
        && m.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `{uuid}.upload`, `{uuid}.result` or `{uuid}.wait`, the UUID lower-case and hyphenated.
pub fn valid_object(o: &str) -> bool {
    let Some((id, kind)) = o.split_once('.') else {
        return false;
    };
    if !matches!(kind, "upload" | "result" | "wait") {
        return false;
    }
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

fn bad(msg: &str, param: &str) -> Failure {
    Failure(ApiError::new(ErrorCode::BadRequest, msg).with_param(param))
}

fn mailbox_full() -> Failure {
    Failure(ApiError::new(ErrorCode::PayloadTooLarge, "mailbox is full").with_retry(60))
}

fn storage_full() -> Failure {
    Failure(ApiError::new(ErrorCode::Busy, "bridge storage is full").with_retry(300))
}

fn source_full() -> Failure {
    Failure(
        ApiError::new(
            ErrorCode::RateLimited,
            "this address has stored its share of the bridge for now",
        )
        .with_retry(3600),
    )
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// One upload's place in the concurrency limits, given back on drop.
struct UploadSlot<'a> {
    bridge: &'a Bridge,
    ip: IpKey,
    _permit: OwnedSemaphorePermit,
}

impl Drop for UploadSlot<'_> {
    fn drop(&mut self) {
        let mut st = self.bridge.lock();
        if let Some(n) = st.uploads_per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                st.uploads_per_ip.remove(&self.ip);
            }
        }
    }
}

/// Bytes an upload has claimed so far; released on drop unless committed.
struct Reservation<'a> {
    bridge: &'a Bridge,
    mailbox: &'a str,
    ip: IpKey,
    bytes: u64,
    /// Size of the object this upload replaces: freed when it commits.
    credit: u64,
}

impl Reservation<'_> {
    /// Claims room for `size` bytes in all, or refuses with the quota that
    /// ran out.
    fn grow_to(&mut self, size: u64) -> HttpResult<()> {
        if size <= self.bytes {
            return Ok(());
        }
        let more = size - self.bytes;
        let cfg = &self.bridge.cfg;
        let mut st = self.bridge.lock();
        let in_mailbox = st
            .mailboxes
            .get(self.mailbox)
            .map_or(0, |u| u.stored + u.reserved);
        if in_mailbox + more > cfg.max_mailbox_bytes.saturating_add(self.credit) {
            return Err(mailbox_full());
        }
        if st.total + st.reserved + more > cfg.max_total_bytes.saturating_add(self.credit) {
            return Err(storage_full());
        }
        let src = st.source(self.ip, cfg)?;
        if src.used(hour_now(), cfg.ttl_hours) + src.reserved + more > cfg.max_bytes_per_ip {
            return Err(source_full());
        }
        src.reserved += more;
        st.reserved += more;
        st.usage(self.mailbox).reserved += more;
        self.bytes = size;
        Ok(())
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        let mut st = self.bridge.lock();
        st.release(self.mailbox, bytes);
        st.release_source(self.ip, bytes);
    }
}

impl Bridge {
    /// Creates the store directory, removes leftovers and expired objects.
    pub fn open(dir: PathBuf, cfg: BridgeConfig) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let key = load_or_create_key(&dir.join(KEY_FILE))?;
        let table = max_sources(&cfg);
        let b = Self {
            key,
            waiters: Arc::new(Semaphore::new(cfg.max_waiters.max(1))),
            uploads: Arc::new(Semaphore::new(cfg.max_uploads.max(1))),
            dir,
            cfg,
            files: Mutex::new(()),
            state: Mutex::new(State {
                total: 0,
                reserved: 0,
                mailboxes: HashMap::new(),
                uploads_per_ip: HashMap::new(),
                sources: HashMap::new(),
                overflow: Source::default(),
                max_sources: table,
                last_sweep: Instant::now(),
                notify: HashMap::new(),
            }),
            rng: SystemRandom::new(),
        };
        let _files = b.files();
        let per_mailbox = b.sweep_all(true)?;
        b.lock().replace_stored(per_mailbox);
        drop(_files);
        Ok(b)
    }

    /// The gateway's public key, sent with every bridge answer.
    pub fn gateway_key(&self) -> [u8; 32] {
        self.key.public()
    }

    /// Whether the request comes from the owner of `mailbox`: it names the
    /// public key the mailbox is called after and proves the secret key to
    /// it (`nurvoice_bridge::mailbox_access`). Listing, reading and
    /// deleting need it; storing does not, since senders only know the
    /// public key.
    pub fn authorize(&self, mailbox: &str, headers: &HeaderMap) -> HttpResult<()> {
        Self::check_names(mailbox, None)?;
        if self.cfg.open_mailboxes {
            return Ok(());
        }
        let hex32 = |v: Option<&HeaderValue>| v.and_then(|v| v.to_str().ok()).and_then(|v| parse_hex32(v.trim()));
        let owner = hex32(headers.get(BRIDGE_MAILBOX_KEY))
            .ok_or_else(|| no_access("this mailbox opens only to its owner"))?;
        let proof = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .and_then(|(_, p)| parse_hex32(p.trim()))
            .ok_or_else(|| no_access("this mailbox opens only to its owner"))?;
        if bridge_mailbox(&owner) != mailbox
            || !nurvoice_bridge::verify_mailbox_access(&self.key, &owner, &proof)
        {
            return Err(no_access("not the owner of this mailbox"));
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn files(&self) -> MutexGuard<'_, ()> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ttl(&self) -> Duration {
        Duration::from_secs(self.cfg.ttl_hours.saturating_mul(3600))
    }

    fn expired(&self, modified: SystemTime) -> bool {
        SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age > self.ttl())
    }

    /// Bytes stored in total.
    pub fn total_bytes(&self) -> u64 {
        self.lock().total
    }

    /// Bytes claimed by uploads still streaming in.
    pub fn reserved_bytes(&self) -> u64 {
        self.lock().reserved
    }

    /// Deletes expired objects (and, at startup, unfinished uploads) in every
    /// mailbox; returns the bytes that remain per mailbox. Needs `files`.
    fn sweep_all(&self, startup: bool) -> anyhow::Result<HashMap<String, u64>> {
        let mut remaining = HashMap::new();
        for mb in std::fs::read_dir(&self.dir)? {
            let mb = mb?;
            if !mb.file_type()?.is_dir() {
                continue;
            }
            let bytes = self.sweep_mailbox_sync(&mb.path(), startup)?.1;
            remaining.insert(mb.file_name().to_string_lossy().into_owned(), bytes);
        }
        Ok(remaining)
    }

    /// (bytes removed, bytes remaining) of one mailbox. Needs `files`.
    fn sweep_mailbox_sync(&self, dir: &Path, remove_tmp: bool) -> anyhow::Result<(u64, u64)> {
        let (mut removed, mut remaining) = (0, 0);
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(e.into()),
        };
        for e in entries {
            let e = e?;
            let name = e.file_name();
            let name = name.to_string_lossy();
            let meta = e.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let is_tmp = name.starts_with(TMP_PREFIX);
            if is_tmp && !remove_tmp {
                continue;
            }
            if is_tmp || self.expired(meta.modified()?) {
                std::fs::remove_file(e.path())?;
                if !is_tmp {
                    removed += meta.len();
                }
            } else {
                remaining += meta.len();
            }
        }
        if remaining == 0 {
            // fails while an upload's temporary file is in it, as it should
            let _ = std::fs::remove_dir(dir);
        }
        Ok((removed, remaining))
    }

    /// Sweeps one mailbox and records what it holds. Needs `files`.
    fn sweep_mailbox_locked(&self, mailbox: &str) -> anyhow::Result<u64> {
        let (removed, remaining) = self.sweep_mailbox_sync(&self.dir.join(mailbox), false)?;
        let mut st = self.lock();
        st.total = st.total.saturating_sub(removed);
        st.set_stored(mailbox, remaining);
        Ok(remaining)
    }

    fn sweep_mailbox(&self, mailbox: &str) -> anyhow::Result<u64> {
        let _files = self.files();
        self.sweep_mailbox_locked(mailbox)
    }

    fn maybe_sweep_all(&self) -> anyhow::Result<()> {
        {
            let mut st = self.lock();
            if st.last_sweep.elapsed() < SWEEP_EVERY {
                return Ok(());
            }
            st.last_sweep = Instant::now();
        }
        let _files = self.files();
        let per_mailbox = self.sweep_all(false)?;
        // Nothing commits while `files` is held, so this is exact; uploads
        // in flight are only reservations yet.
        self.lock().replace_stored(per_mailbox);
        Ok(())
    }

    fn notify_for(&self, mailbox: &str) -> Arc<Notify> {
        let mut st = self.lock();
        st.notify.retain(|_, n| Arc::strong_count(n) > 1);
        st.notify
            .entry(mailbox.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    fn wake_waiters(&self, mailbox: &str) {
        if let Some(n) = self.lock().notify.get(mailbox) {
            n.notify_waiters();
        }
    }

    fn check_names(mailbox: &str, object: Option<&str>) -> HttpResult<()> {
        if !valid_mailbox(mailbox) {
            return Err(bad("mailbox must be 32 lower-case hex digits", "mailbox"));
        }
        if let Some(o) = object
            && !valid_object(o)
        {
            return Err(bad(
                "object must be {uuid}.upload, {uuid}.result or {uuid}.wait",
                "object",
            ));
        }
        Ok(())
    }

    /// A place among the concurrent uploads, in total and for `client`.
    fn upload_slot(&self, client: IpKey) -> HttpResult<UploadSlot<'_>> {
        let busy = |msg: &str| Failure(ApiError::new(ErrorCode::Busy, msg).with_retry(5));
        let permit = self
            .uploads
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy("too many uploads at once"))?;
        let mut st = self.lock();
        let n = st.uploads_per_ip.entry(client).or_insert(0);
        if *n >= self.cfg.max_uploads_per_ip.max(1) {
            return Err(busy("too many uploads from this address at once"));
        }
        *n += 1;
        Ok(UploadSlot {
            bridge: self,
            ip: client,
            _permit: permit,
        })
    }

    /// Stores an object. A name is written once: the same bytes again are
    /// answered like the first time (a sender that lost the answer), other
    /// bytes under a name that exists are refused, so nobody replaces what
    /// someone else stored.
    pub async fn put(
        &self,
        client: IpKey,
        mailbox: &str,
        object: &str,
        content_length: Option<u64>,
        body: Body,
    ) -> HttpResult<StatusCode> {
        Self::check_names(mailbox, Some(object))?;
        if content_length.is_some_and(|l| l > self.cfg.max_object_bytes) {
            return Err(self.too_large());
        }
        let _slot = self.upload_slot(client)?;
        {
            let ttl = self.cfg.ttl_hours;
            let mut st = self.lock();
            let src = st.source(client, &self.cfg)?;
            if src.used(hour_now(), ttl) + src.reserved + MIN_CHARGE > self.cfg.max_bytes_per_ip {
                return Err(source_full());
            }
        }
        self.maybe_sweep_all()?;
        // fresh counts for this mailbox before reserving against them
        self.sweep_mailbox(mailbox)?;
        let mb_dir = self.dir.join(mailbox);
        let target = mb_dir.join(object);
        let existing = tokio::fs::metadata(&target).await.ok().map(|m| m.len());
        if let (Some(have), Some(coming)) = (existing, content_length)
            && have != coming
        {
            return Err(taken());
        }
        // the same object sent again is compared and dropped, never stored
        // on top: it reserves against the room the stored one takes
        let credit = existing.unwrap_or(0);
        // Only bytes that arrived are reserved: a declared length costs the
        // client nothing and must not hold quota for others.
        let mut reservation = Reservation {
            bridge: self,
            mailbox,
            ip: client,
            bytes: 0,
            credit,
        };
        let mut suffix = [0u8; 8];
        self.rng
            .fill(&mut suffix)
            .map_err(|_| anyhow::anyhow!("system random failed"))?;
        let tmp = mb_dir.join(format!(
            "{TMP_PREFIX}{}",
            suffix
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ));
        // with the temporary file in it a sweep leaves the directory alone
        let file = {
            let _files = self.files();
            std::fs::create_dir_all(&mb_dir)
                .and_then(|()| std::fs::File::create(&tmp))
                .map_err(anyhow::Error::from)?
        };
        let file = tokio::fs::File::from_std(file);
        let received = self.receive(file, body, &mut reservation).await;
        let committed = match received {
            Ok(_) if tokio::fs::try_exists(&target).await.unwrap_or(false) => {
                let (a, b) = (tmp.clone(), target.clone());
                let same = tokio::task::spawn_blocking(move || same_content(&a, &b))
                    .await
                    .unwrap_or(false);
                let _ = tokio::fs::remove_file(&tmp).await;
                return if same { Ok(StatusCode::CREATED) } else { Err(taken()) };
            }
            Ok(size) => self.commit(mailbox, object, &tmp, size, &mut reservation),
            Err(e) => Err(e),
        };
        if committed.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        committed?;
        self.wake_waiters(mailbox);
        Ok(StatusCode::CREATED)
    }

    /// Whether an object is stored under this name.
    pub fn holds(&self, mailbox: &str, object: &str) -> bool {
        Self::check_names(mailbox, Some(object)).is_ok() && self.dir.join(mailbox).join(object).exists()
    }

    /// Runs `f` with whether an object is stored under this name, while no
    /// upload can land: the answer holds until `f` returns.
    pub fn while_holding<R>(&self, mailbox: &str, object: &str, f: impl FnOnce(bool) -> R) -> R {
        let _files = self.files();
        f(self.holds(mailbox, object))
    }

    fn too_large(&self) -> Failure {
        Failure::new(
            ErrorCode::PayloadTooLarge,
            format!("objects are limited to {} bytes", self.cfg.max_object_bytes),
        )
    }

    /// When an upload that has received `size` bytes since `start` must have
    /// sent its next chunk: after the idle timeout, and once the grace
    /// period is over no later than the minimum rate allows. With the
    /// object size limit this also bounds the whole upload in time.
    fn next_chunk_deadline(&self, start: tokio::time::Instant, size: u64) -> tokio::time::Instant {
        let idle = tokio::time::Instant::now() + UPLOAD_IDLE;
        let rate = self.cfg.min_upload_bytes_per_second;
        if rate == 0 {
            return idle;
        }
        let allowed = Duration::from_secs(self.cfg.upload_grace_secs)
            + Duration::from_secs_f64(size as f64 / rate as f64);
        idle.min(start + allowed)
    }

    /// Streams the body into `tmp`, checking the envelope header, the
    /// object size, the quotas and the upload rate on the way.
    async fn receive(
        &self,
        mut file: tokio::fs::File,
        body: Body,
        reservation: &mut Reservation<'_>,
    ) -> HttpResult<u64> {
        let start = tokio::time::Instant::now();
        let mut stream = body.into_data_stream();
        let mut size: u64 = 0;
        let mut head = Vec::with_capacity(BridgeEnvelope::HEADER_LEN);
        loop {
            let deadline = self.next_chunk_deadline(start, size);
            let next = tokio::time::timeout_at(deadline, stream.next())
                .await
                .map_err(|_| bad("upload too slow or stalled", "body"))?;
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|_| bad("upload interrupted", "body"))?;
            size += chunk.len() as u64;
            if size > self.cfg.max_object_bytes {
                return Err(self.too_large());
            }
            reservation.grow_to(size)?;
            if head.len() < BridgeEnvelope::HEADER_LEN {
                let need = BridgeEnvelope::HEADER_LEN - head.len();
                head.extend_from_slice(&chunk[..need.min(chunk.len())]);
                if head.len() == BridgeEnvelope::HEADER_LEN {
                    BridgeEnvelope::parse_header(&head)
                        .map_err(|e| bad(&format!("not an encrypted envelope: {e}"), "body"))?;
                }
            }
            file.write_all(&chunk).await.map_err(anyhow::Error::from)?;
        }
        // a header and at least one tag
        if size < (BridgeEnvelope::HEADER_LEN + BridgeEnvelope::TAG_LEN) as u64 {
            return Err(bad("not an encrypted envelope: too short", "body"));
        }
        file.sync_all().await.map_err(anyhow::Error::from)?;
        Ok(size)
    }

    /// Checks the quotas against what is on disk and moves the upload in
    /// place, all under `files`; turns the reservation into stored bytes.
    fn commit(
        &self,
        mailbox: &str,
        object: &str,
        tmp: &Path,
        size: u64,
        reservation: &mut Reservation<'_>,
    ) -> HttpResult<()> {
        let _files = self.files();
        let mailbox_bytes = self.sweep_mailbox_locked(mailbox)?;
        let target = self.dir.join(mailbox).join(object);
        if target.exists() {
            // stored by another upload since this one was checked
            return Err(taken());
        }
        let stored = mailbox_bytes + size;
        if stored > self.cfg.max_mailbox_bytes {
            return Err(mailbox_full());
        }
        let mut st = self.lock();
        let total = st.total + size;
        if total > self.cfg.max_total_bytes {
            return Err(storage_full());
        }
        let (ttl, now) = (self.cfg.ttl_hours, hour_now());
        let charge = size.max(MIN_CHARGE);
        let src = st.source(reservation.ip, &self.cfg)?;
        // the reservation is part of the share and becomes the charge
        let others = src.reserved.saturating_sub(reservation.bytes);
        if src.used(now, ttl) + others + charge > self.cfg.max_bytes_per_ip {
            return Err(source_full());
        }
        std::fs::rename(tmp, &target).map_err(anyhow::Error::from)?;
        src.charge(now, charge);
        let bytes = std::mem::take(&mut reservation.bytes);
        st.release_source(reservation.ip, bytes);
        st.total = total;
        st.release(mailbox, bytes);
        st.set_stored(mailbox, stored);
        Ok(())
    }

    /// Reads an object; with `wait` holds the request until it exists.
    pub async fn get(
        &self,
        mailbox: &str,
        object: &str,
        wait: Option<u32>,
    ) -> HttpResult<Response> {
        Self::check_names(mailbox, Some(object))?;
        let path = self.dir.join(mailbox).join(object);
        let found = self
            .wait_for(mailbox, wait, || {
                let path = path.clone();
                async move {
                    let meta = tokio::fs::metadata(&path).await.ok()?;
                    (!self.expired(meta.modified().ok()?)).then_some(())
                }
            })
            .await?;
        if found.is_none() {
            return Err(not_yet());
        }
        let file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            // deleted between the check and the open
            Err(_) => return Err(not_yet()),
        };
        let len = file.metadata().await.map_err(anyhow::Error::from)?.len();
        let mut resp = Body::from_stream(tokio_util::io::ReaderStream::new(file)).into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        Ok(resp)
    }

    /// Lists a mailbox; with `wait` holds the request until it is not empty.
    pub async fn list(&self, mailbox: &str, wait: Option<u32>) -> HttpResult<Listing> {
        Self::check_names(mailbox, None)?;
        self.sweep_mailbox(mailbox)?;
        let dir = self.dir.join(mailbox);
        let objects = self
            .wait_for(mailbox, wait, || {
                let dir = dir.clone();
                async move {
                    let list = read_listing(&dir).await;
                    (!list.is_empty()).then_some(list)
                }
            })
            .await?
            .unwrap_or_default();
        Ok(Listing { objects })
    }

    pub async fn delete(&self, mailbox: &str, object: &str) -> HttpResult<StatusCode> {
        Self::check_names(mailbox, Some(object))?;
        let path = self.dir.join(mailbox).join(object);
        let _files = self.files();
        match std::fs::metadata(&path) {
            Ok(meta) => {
                std::fs::remove_file(&path).map_err(anyhow::Error::from)?;
                let mut st = self.lock();
                st.total = st.total.saturating_sub(meta.len());
                let left = st.usage(mailbox).stored.saturating_sub(meta.len());
                st.set_stored(mailbox, left);
                if left == 0 {
                    let _ = std::fs::remove_dir(self.dir.join(mailbox));
                }
                Ok(StatusCode::NO_CONTENT)
            }
            Err(_) => Err(Failure::new(ErrorCode::NotFound, "no such object")),
        }
    }

    /// Runs `check` until it yields something or `wait` seconds have passed.
    /// Wakes up only when an upload lands in this mailbox.
    async fn wait_for<T, F, Fut>(
        &self,
        mailbox: &str,
        wait: Option<u32>,
        check: F,
    ) -> HttpResult<Option<T>>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        let wait = wait.unwrap_or(0).min(MAX_WAIT_SECS);
        if wait == 0 {
            return Ok(check().await);
        }
        let _permit = self.waiters.clone().try_acquire_owned().map_err(|_| {
            Failure(ApiError::new(ErrorCode::Busy, "too many waiting requests").with_retry(5))
        })?;
        let notify = self.notify_for(mailbox);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait as u64);
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(v) = check().await {
                return Ok(Some(v));
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(check().await);
            }
        }
    }
}

impl State {
    /// After a full sweep: the stored bytes of every mailbox, as on disk.
    fn replace_stored(&mut self, per_mailbox: HashMap<String, u64>) {
        self.total = per_mailbox.values().sum();
        for u in self.mailboxes.values_mut() {
            u.stored = 0;
        }
        for (mailbox, bytes) in per_mailbox {
            self.usage(&mailbox).stored = bytes;
        }
        self.mailboxes.retain(|_, u| u.stored > 0 || u.reserved > 0);
    }
}

fn taken() -> Failure {
    Failure::new(ErrorCode::Conflict, "an object of this name is stored already")
}

/// Whether two files hold the same bytes.
fn same_content(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(fa), Ok(fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    if fa.metadata().map(|m| m.len()).ok() != fb.metadata().map(|m| m.len()).ok() {
        return false;
    }
    let (mut ra, mut rb) = (std::io::BufReader::new(fa), std::io::BufReader::new(fb));
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let Ok(n) = ra.read(&mut ba) else { return false };
        if n == 0 {
            return true;
        }
        if rb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}

fn not_yet() -> Failure {
    // "ask again": the client long-polls once more right away
    Failure(ApiError::new(ErrorCode::NotFound, "no such object yet").with_retry(1))
}

async fn read_listing(dir: &Path) -> Vec<ObjectInfo> {
    let mut out = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return out;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let name = e.file_name().to_string_lossy().into_owned();
        if !valid_object(&name) {
            continue;
        }
        if let Ok(meta) = e.metadata().await {
            out.push(ObjectInfo {
                name,
                size: meta.len(),
                modified_ms: meta.modified().map(ms).unwrap_or(0),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use nurvoice_proto::connect::BridgeCipher;
    use tokio::sync::mpsc;

    #[test]
    fn names() {
        assert!(valid_mailbox(&"0a".repeat(16)));
        assert!(!valid_mailbox(&"0A".repeat(16)));
        assert!(!valid_mailbox("../etc"));
        assert!(valid_object("0192f1e4-7a3b-7c00-8000-000000000001.upload"));
        assert!(valid_object("0192f1e4-7a3b-7c00-8000-000000000001.result"));
        assert!(valid_object("0192f1e4-7a3b-7c00-8000-000000000001.wait"));
        assert!(!valid_object("0192f1e4-7a3b-7c00-8000-000000000001.exe"));
        assert!(!valid_object(
            "../../0192f1e4-7a3b-7c00-8000-00000000.upload"
        ));
        assert!(!valid_object(".tmp-00"));
    }

    fn header() -> Vec<u8> {
        BridgeEnvelope {
            cipher: BridgeCipher::X25519XChaCha20Poly1305,
            ephemeral_key: [7; 32],
            nonce_prefix: [9; 19],
            chunk_size: 0,
        }
        .header_bytes()
        .to_vec()
    }

    fn envelope(payload: usize) -> Vec<u8> {
        let mut b = header();
        b.extend(std::iter::repeat_n(0u8, payload + BridgeEnvelope::TAG_LEN));
        b
    }

    fn open(cfg: BridgeConfig) -> (tempfile::TempDir, Arc<Bridge>) {
        let dir = tempfile::tempdir().unwrap();
        let b = Bridge::open(dir.path().join("bridge"), cfg).unwrap();
        (dir, Arc::new(b))
    }

    fn obj(n: u32) -> String {
        format!("0192f1e4-7a3b-7c00-8000-{n:012x}.upload")
    }

    fn ip(last: u8) -> IpKey {
        IpKey::from(std::net::IpAddr::from([192, 0, 2, last]))
    }

    /// A body that streams whatever is sent on the channel and stays open
    /// until the sender is dropped.
    fn open_body() -> (mpsc::Sender<Vec<u8>>, Body) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|b| (Ok::<_, std::io::Error>(Bytes::from(b)), rx))
        });
        (tx, Body::from_stream(stream))
    }

    async fn until(mut f: impl FnMut() -> bool) {
        for _ in 0..500 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached");
    }

    fn code(r: HttpResult<StatusCode>) -> ErrorCode {
        r.unwrap_err().0.code
    }

    #[tokio::test]
    async fn concurrent_uploads_cannot_overrun_the_mailbox() {
        let (_d, b) = open(BridgeConfig {
            max_mailbox_bytes: 1500,
            ..BridgeConfig::default()
        });
        let mb = "0a".repeat(16);
        let mut tasks = Vec::new();
        for i in 0..8 {
            let (b, mb) = (b.clone(), mb.clone());
            tasks.push(tokio::spawn(async move {
                b.put(ip(i as u8), &mb, &obj(i), None, Body::from(envelope(800)))
                    .await
            }));
        }
        let mut ok = 0;
        for t in tasks {
            match t.await.unwrap() {
                Ok(_) => ok += 1,
                Err(e) => assert_eq!(e.0.code, ErrorCode::PayloadTooLarge),
            }
        }
        assert_eq!(ok, 1);
        let listing = b.list(&mb, None).await.unwrap();
        let on_disk: u64 = listing.objects.iter().map(|o| o.size).sum();
        assert!(on_disk <= 1500);
        assert_eq!(b.total_bytes(), on_disk);
        assert_eq!(b.reserved_bytes(), 0);
    }

    #[tokio::test]
    async fn uploads_in_flight_count_against_the_quota() {
        let (_d, b) = open(BridgeConfig {
            max_mailbox_bytes: 1500,
            max_total_bytes: 2000,
            ..BridgeConfig::default()
        });
        let mb = "0b".repeat(16);
        // A streams 1000 bytes and holds the connection open
        let (tx, body) = open_body();
        let a = {
            let (b, mb) = (b.clone(), mb.clone());
            tokio::spawn(async move { b.put(ip(1), &mb, &obj(1), None, body).await })
        };
        tx.send(envelope(1000)[..1000].to_vec()).await.unwrap();
        until(|| b.reserved_bytes() >= 1000).await;

        // B into the same mailbox is refused at once, with nothing on disk
        let r = b
            .put(ip(2), &mb, &obj(2), None, Body::from(envelope(600)))
            .await;
        assert_eq!(code(r), ErrorCode::PayloadTooLarge);
        // ... and so is a declared length into another mailbox beyond the total
        let other = "0c".repeat(16);
        let r = b
            .put(
                ip(3),
                &other,
                &obj(3),
                Some(1400),
                Body::from(envelope(1300)),
            )
            .await;
        assert_eq!(code(r), ErrorCode::Busy);

        // A going over the mailbox while streaming stops right there: the
        // sender is still open, nobody waits for the rest of the body
        tx.send(vec![0; 600]).await.unwrap();
        let r = a.await.unwrap();
        assert_eq!(code(r), ErrorCode::PayloadTooLarge);
        drop(tx);
        assert_eq!(b.reserved_bytes(), 0);
        assert_eq!(b.total_bytes(), 0);
        // the temporary file is gone
        let left = std::fs::read_dir(b.dir.join(&mb)).unwrap().count();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn concurrent_uploads_are_capped_per_address_and_in_total() {
        let (_d, b) = open(BridgeConfig {
            max_uploads: 2,
            max_uploads_per_ip: 1,
            ..BridgeConfig::default()
        });
        let mb = "0d".repeat(16);
        let (tx1, body1) = open_body();
        let first = {
            let (b, mb) = (b.clone(), mb.clone());
            tokio::spawn(async move { b.put(ip(1), &mb, &obj(1), None, body1).await })
        };
        tx1.send(header()).await.unwrap();
        until(|| b.reserved_bytes() > 0).await;
        // the same address again
        let r = b
            .put(ip(1), &mb, &obj(2), None, Body::from(envelope(10)))
            .await;
        assert_eq!(code(r), ErrorCode::Busy);
        // another address takes the second slot
        let (tx2, body2) = open_body();
        let second = {
            let (b, mb) = (b.clone(), mb.clone());
            tokio::spawn(async move { b.put(ip(2), &mb, &obj(3), None, body2).await })
        };
        tx2.send(header()).await.unwrap();
        until(|| b.reserved_bytes() >= 2 * header().len() as u64).await;
        // no slot left for a third
        let r = b
            .put(ip(3), &mb, &obj(4), None, Body::from(envelope(10)))
            .await;
        assert_eq!(code(r), ErrorCode::Busy);
        // finishing frees the slots
        tx1.send(vec![0; BridgeEnvelope::TAG_LEN]).await.unwrap();
        drop(tx1);
        tx2.send(vec![0; BridgeEnvelope::TAG_LEN]).await.unwrap();
        drop(tx2);
        assert_eq!(first.await.unwrap().unwrap(), StatusCode::CREATED);
        assert_eq!(second.await.unwrap().unwrap(), StatusCode::CREATED);
        let r = b
            .put(ip(1), &mb, &obj(5), None, Body::from(envelope(10)))
            .await;
        assert_eq!(r.unwrap(), StatusCode::CREATED);
        assert!(b.lock().uploads_per_ip.is_empty());
    }

    #[tokio::test]
    async fn a_declared_length_reserves_nothing() {
        let (_d, b) = open(BridgeConfig {
            max_mailbox_bytes: 1500,
            ..BridgeConfig::default()
        });
        let mb = "0f".repeat(16);
        // announces the largest object, then sends only a header
        let (tx, body) = open_body();
        let big = {
            let (b, mb) = (b.clone(), mb.clone());
            let len = b.cfg.max_object_bytes;
            tokio::spawn(async move { b.put(ip(1), &mb, &obj(1), Some(len), body).await })
        };
        tx.send(header()).await.unwrap();
        until(|| b.reserved_bytes() > 0).await;
        assert_eq!(b.reserved_bytes(), header().len() as u64);
        // so the mailbox still has room for someone else
        let r = b
            .put(ip(2), &mb, &obj(2), None, Body::from(envelope(800)))
            .await;
        assert_eq!(r.unwrap(), StatusCode::CREATED);
        drop(tx);
        // the short body is just an envelope that is too short
        assert_eq!(code(big.await.unwrap()), ErrorCode::BadRequest);
    }

    #[tokio::test]
    async fn slow_uploads_lose_their_slot() {
        let (_d, b) = open(BridgeConfig {
            max_uploads: 1,
            min_upload_bytes_per_second: 1000,
            upload_grace_secs: 0,
            ..BridgeConfig::default()
        });
        let mb = "1a".repeat(16);
        let (tx, body) = open_body();
        let slow = {
            let (b, mb) = (b.clone(), mb.clone());
            tokio::spawn(async move { b.put(ip(1), &mb, &obj(1), None, body).await })
        };
        let started = Instant::now();
        // a header (~60 bytes) buys ~60 ms at 1000 B/s, then nothing comes
        tx.send(header()).await.unwrap();
        let r = slow.await.unwrap();
        assert_eq!(code(r), ErrorCode::BadRequest);
        assert!(started.elapsed() < UPLOAD_IDLE / 2, "cut off by the rate");
        assert_eq!(b.reserved_bytes(), 0);
        // the only slot is free again while the sender still hangs on
        let r = b
            .put(ip(1), &mb, &obj(2), None, Body::from(envelope(10)))
            .await;
        assert_eq!(r.unwrap(), StatusCode::CREATED);
        drop(tx);
    }

    #[tokio::test]
    async fn one_address_stores_only_its_share() {
        let (_d, b) = open(BridgeConfig {
            max_bytes_per_ip: 2 * MIN_CHARGE,
            ..BridgeConfig::default()
        });
        let (m1, m2) = ("1b".repeat(16), "1c".repeat(16));
        // small objects count the minimum, in any mailbox
        b.put(ip(1), &m1, &obj(1), None, Body::from(envelope(10)))
            .await
            .unwrap();
        b.put(ip(1), &m2, &obj(2), None, Body::from(envelope(10)))
            .await
            .unwrap();
        let r = b
            .put(ip(1), &m1, &obj(3), None, Body::from(envelope(10)))
            .await;
        assert_eq!(code(r), ErrorCode::RateLimited);
        // deleting gives nothing back within the TTL
        b.delete(&m1, &obj(1)).await.unwrap();
        let r = b
            .put(ip(1), &m1, &obj(3), None, Body::from(envelope(10)))
            .await;
        assert_eq!(code(r), ErrorCode::RateLimited);
        // another address has its own share
        b.put(ip(2), &m1, &obj(3), None, Body::from(envelope(10)))
            .await
            .unwrap();
        // a large upload stops once it streams past the share
        let r = b
            .put(
                ip(3),
                &m2,
                &obj(4),
                None,
                Body::from(envelope(3 * MIN_CHARGE as usize)),
            )
            .await;
        assert_eq!(code(r), ErrorCode::RateLimited);
        assert_eq!(b.reserved_bytes(), 0);
        assert!(b.lock().sources.values().all(|s| s.reserved == 0));
    }

    #[tokio::test]
    async fn a_full_table_of_addresses_locks_nobody_out() {
        let (_d, b) = open(BridgeConfig {
            max_total_bytes: 3 * MIN_CHARGE,
            ..BridgeConfig::default()
        });
        assert!(max_sources(&b.cfg) as u64 * MIN_CHARGE > b.cfg.max_total_bytes);
        b.lock().max_sources = 4;
        let mb = "1f".repeat(16);
        let put = |n: u8| {
            let (b, mb) = (b.clone(), mb.clone());
            async move {
                let r = b
                    .put(ip(n), &mb, &obj(n.into()), None, Body::from(envelope(10)))
                    .await;
                // the objects are tiny: only the shares fill up
                if r.is_ok() {
                    b.delete(&mb, &obj(n.into())).await.unwrap();
                }
                r
            }
        };
        for n in 1..=4 {
            put(n).await.unwrap();
        }
        // the table is full: newcomers push out the address that holds least
        for n in 5..=7 {
            put(n).await.unwrap();
            assert!(b.lock().sources.len() <= 4);
        }
        assert_eq!(b.lock().overflow.used(hour_now(), 72), 3 * MIN_CHARGE);
        // only once the pushed-out shares alone add up to the whole store
        assert_eq!(code(put(8).await), ErrorCode::RateLimited);
        // addresses still in the table go on
        put(7).await.unwrap();
    }

    #[test]
    fn a_share_ages_out_with_the_ttl() {
        let mut s = Source::default();
        s.charge(100, 5);
        s.charge(100, 5);
        s.charge(101, 1);
        assert_eq!(s.used(101, 72), 11);
        assert_eq!(s.used(172, 72), 1);
        assert_eq!(s.used(173, 72), 0);
        assert!(s.hours.is_empty());
    }

    #[tokio::test]
    async fn empty_mailboxes_leave_no_directory_behind() {
        let (_d, b) = open(BridgeConfig::default());
        let mb = "1d".repeat(16);
        b.put(ip(1), &mb, &obj(1), None, Body::from(envelope(10)))
            .await
            .unwrap();
        assert!(b.dir.join(&mb).is_dir());
        b.delete(&mb, &obj(1)).await.unwrap();
        assert!(!b.dir.join(&mb).exists());
        // a mailbox emptied some other way goes with the next sweep
        let other = "1e".repeat(16);
        std::fs::create_dir_all(b.dir.join(&other)).unwrap();
        assert!(b.list(&other, None).await.unwrap().objects.is_empty());
        assert!(!b.dir.join(&other).exists());
        // and an upload into a fresh mailbox still works
        b.put(ip(1), &other, &obj(2), None, Body::from(envelope(10)))
            .await
            .unwrap();
        assert_eq!(b.list(&other, None).await.unwrap().objects.len(), 1);
    }

    #[tokio::test]
    async fn counts_follow_deletes_and_replacements() {
        let (_d, b) = open(BridgeConfig {
            max_mailbox_bytes: 1500,
            ..BridgeConfig::default()
        });
        let mb = "0e".repeat(16);
        let one = envelope(800).len() as u64;
        b.put(ip(1), &mb, &obj(1), None, Body::from(envelope(800)))
            .await
            .unwrap();
        // the same object again reserves against its own size and stores nothing new
        b.put(ip(1), &mb, &obj(1), Some(one), Body::from(envelope(800)))
            .await
            .unwrap();
        assert_eq!(b.total_bytes(), one);
        b.delete(&mb, &obj(1)).await.unwrap();
        assert_eq!(b.total_bytes(), 0);
        assert!(b.lock().mailboxes.is_empty());
        b.put(ip(1), &mb, &obj(2), None, Body::from(envelope(800)))
            .await
            .unwrap();
        assert_eq!(b.total_bytes(), one);
    }
}
