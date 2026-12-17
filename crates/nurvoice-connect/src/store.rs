//! The state of the gateway: push (handle -> APNs token, platform, channel
//! and topic) and the gate's App Attest keys.
//!
//! The handle itself is never stored, only its SHA-256: a copy of the
//! database is a list of tokens, but no list of handles anyone could use to
//! wake those phones through the gateway.

use std::path::Path;
use std::sync::Mutex;

use nurvoice_proto::connect::{PushChannel, PushHandle, PushPlatform};
use nurvoice_proto::grant::{AnchorKind, BucketId};
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};

/// A gate key unused for this long is forgotten (its owner attests again).
pub const GATE_KEY_IDLE_MS: i64 = 90 * 86_400_000;

/// Characters of a handle: 128 random bits in base32.
pub const HANDLE_LEN: usize = 26;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Registration {
    /// Lower-case hex.
    pub token: String,
    pub platform: PushPlatform,
    pub channel: PushChannel,
    pub topic: String,
}

/// What [`Store::gate_add_key`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum AddKey {
    Added { evicted: usize },
    /// Already stored for this bucket; nothing changed (the counter stays).
    Known,
    /// The key belongs to another bucket and never moves.
    OtherBucket,
    /// The bucket already took its daily share of new keys; nothing stored.
    Limited,
}

/// What [`Store::cloud_reserve`] decided.
#[derive(Debug, PartialEq, Eq)]
pub enum CloudReserve {
    /// Room taken for the object; the nonce binds the record to this request.
    Reserved(String),
    /// The same bucket and size hold a finished record already (a retry,
    /// possibly from another address); nothing changed.
    Known,
    /// The upload that reserved the name is still being received; only its
    /// outcome tells whether a retry may pass.
    Pending,
    /// The object name is taken by another record, or was used and deleted
    /// within the ledger's lifetime; names are not reused.
    Conflict,
    /// The bucket holds too many bytes or objects in the mailbox.
    BucketFull,
    /// The client address uploaded its share into the mailbox.
    IpFull,
    /// One object is bigger than a bucket may hold at all.
    TooLarge,
}

/// What a bucket and an address may take in the cloud mailbox.
#[derive(Clone, Copy, Debug)]
pub struct CloudLimits {
    pub bucket_bytes: u64,
    pub bucket_objects: u32,
    pub ip_bytes: u64,
    /// The least one object counts against the address.
    pub min_charge: u64,
    /// Records older than this are dropped (the bridge deletes by then).
    pub ttl_s: i64,
    /// How long a record whose upload never reported back blocks its name;
    /// at least as long as the longest upload the bridge lets run.
    pub pending_s: i64,
}

pub struct GateKeyRow {
    pub bucket: BucketId,
    pub public_key: Vec<u8>,
    pub counter: u32,
}

pub struct Store {
    conn: Mutex<Connection>,
    rng: SystemRandom,
}

/// The database key of a handle.
pub type HandleKey = [u8; 32];

pub fn handle_key(handle: &PushHandle) -> HandleKey {
    let d = digest::digest(&digest::SHA256, handle.0.as_bytes());
    d.as_ref().try_into().expect("sha256 is 32 bytes")
}

/// A short, non-reversible tag for logs (never the handle or the token).
pub fn log_tag(key: &HandleKey) -> String {
    key[..3].iter().map(|b| format!("{b:02x}")).collect()
}

/// Shape check only; whether the handle exists is the database's answer.
pub fn valid_handle(handle: &PushHandle) -> bool {
    handle.0.len() == HANDLE_LEN
        && nurvoice_proto::base32::decode(&handle.0).is_some_and(|b| b.len() == 16)
        && handle
            .0
            .bytes()
            .all(|c| c.is_ascii_uppercase() || (b'2'..=b'7').contains(&c))
}

fn platform_str(p: PushPlatform) -> &'static str {
    match p {
        PushPlatform::Apns => "apns",
        PushPlatform::ApnsSandbox => "apns_sandbox",
    }
}
fn parse_platform(s: &str) -> Option<PushPlatform> {
    match s {
        "apns" => Some(PushPlatform::Apns),
        "apns_sandbox" => Some(PushPlatform::ApnsSandbox),
        _ => None,
    }
}
fn channel_str(c: PushChannel) -> &'static str {
    match c {
        PushChannel::Device => "device",
        PushChannel::LiveActivity => "live_activity",
    }
}
fn parse_channel(s: &str) -> Option<PushChannel> {
    match s {
        "device" => Some(PushChannel::Device),
        "live_activity" => Some(PushChannel::LiveActivity),
        _ => None,
    }
}

fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Milliseconds: the order in which keys were last used needs finer
/// steps than the seconds of the push tables.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS handles (
                 key      BLOB PRIMARY KEY,
                 token    TEXT NOT NULL,
                 platform TEXT NOT NULL,
                 channel  TEXT NOT NULL,
                 topic    TEXT NOT NULL,
                 created  INTEGER NOT NULL,
                 updated  INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS handles_token ON handles(token, topic, channel);
             CREATE TABLE IF NOT EXISTS gate_keys (
                 key_id     BLOB PRIMARY KEY,
                 anchor     TEXT NOT NULL,
                 bucket     TEXT NOT NULL,
                 public_key BLOB NOT NULL,
                 counter    INTEGER NOT NULL,
                 seq        INTEGER NOT NULL,
                 created    INTEGER NOT NULL,
                 last_used  INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS gate_keys_bucket ON gate_keys(anchor, bucket);
             CREATE TABLE IF NOT EXISTS gate_key_adds (
                 anchor TEXT NOT NULL,
                 bucket TEXT NOT NULL,
                 at     INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS gate_key_adds_bucket ON gate_key_adds(anchor, bucket, at);
             CREATE TABLE IF NOT EXISTS cloud_puts (
                 object TEXT PRIMARY KEY,
                 anchor TEXT NOT NULL,
                 bucket TEXT NOT NULL,
                 ip     TEXT NOT NULL,
                 size   INTEGER NOT NULL,
                 at     INTEGER NOT NULL,
                 gone   INTEGER NOT NULL DEFAULT 0,
                 nonce  TEXT NOT NULL DEFAULT '',
                 done   INTEGER NOT NULL DEFAULT 1
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS cloud_puts_bucket ON cloud_puts(anchor, bucket);
             CREATE INDEX IF NOT EXISTS cloud_puts_ip ON cloud_puts(ip);
             CREATE TABLE IF NOT EXISTS gate_meta (key TEXT PRIMARY KEY) WITHOUT ROWID;
             PRAGMA user_version = 1;",
        )?;
        // The marker outlives the keys: the idle cleanup below must not make
        // a lost signing key look like a first start. Set before the cleanup
        // for ledgers that predate it.
        conn.execute(
            "INSERT OR IGNORE INTO gate_meta (key) SELECT 'keys_created' WHERE EXISTS (SELECT 1 FROM gate_keys)",
            [],
        )?;
        // ledgers from before the nonce keep working; old rows get ''
        let has_nonce = conn
            .prepare("SELECT 1 FROM pragma_table_info('cloud_puts') WHERE name = 'nonce'")?
            .exists([])?;
        if !has_nonce {
            conn.execute("ALTER TABLE cloud_puts ADD COLUMN nonce TEXT NOT NULL DEFAULT ''", [])?;
        }
        // rows from before `done` are finished uploads
        let has_done = conn
            .prepare("SELECT 1 FROM pragma_table_info('cloud_puts') WHERE name = 'done'")?
            .exists([])?;
        if !has_done {
            conn.execute("ALTER TABLE cloud_puts ADD COLUMN done INTEGER NOT NULL DEFAULT 1", [])?;
        }
        // keys nobody used for a long time go with the next start
        conn.execute(
            "DELETE FROM gate_keys WHERE last_used < ?1",
            params![now_ms() - GATE_KEY_IDLE_MS],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
            rng: SystemRandom::new(),
        })
    }

    fn new_handle(&self) -> anyhow::Result<PushHandle> {
        let mut b = [0u8; 16];
        self.rng
            .fill(&mut b)
            .map_err(|_| anyhow::anyhow!("system random failed"))?;
        Ok(PushHandle(nurvoice_proto::base32::encode(&b)))
    }

    /// Registers a token. With `previous` (a handle the app already had)
    /// the handle stays and only the token behind it changes. Otherwise a
    /// fresh random handle is issued.
    ///
    /// `replace_older` drops earlier handles of the same token, topic and
    /// channel, so a re-installed app is not woken twice. Only for a caller
    /// that proved it is the app (a valid attestation): an APNs token is no
    /// secret, and anyone holding one could otherwise cut a phone off from
    /// its nodes. Without it, stale handles go when APNs reports the token
    /// gone.
    pub fn register(
        &self,
        reg: &Registration,
        previous: Option<&PushHandle>,
        replace_older: bool,
    ) -> anyhow::Result<PushHandle> {
        Ok(self.register_with_removals(reg, previous, replace_older)?.0)
    }

    pub(crate) fn register_with_removals(
        &self,
        reg: &Registration,
        previous: Option<&PushHandle>,
        replace_older: bool,
    ) -> anyhow::Result<(PushHandle, Vec<HandleKey>)> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let now = now_s();
        if let Some(prev) = previous.filter(|p| valid_handle(p)) {
            let n = tx.execute(
                "UPDATE handles SET token = ?2, platform = ?3, channel = ?4, topic = ?5, updated = ?6
                 WHERE key = ?1",
                params![
                    handle_key(prev).as_slice(),
                    reg.token,
                    platform_str(reg.platform),
                    channel_str(reg.channel),
                    reg.topic,
                    now
                ],
            )?;
            if n == 1 {
                tx.commit()?;
                return Ok((prev.clone(), Vec::new()));
            }
        }
        let mut removed = Vec::new();
        if replace_older {
            let mut stmt = tx.prepare(
                "DELETE FROM handles WHERE token = ?1 AND topic = ?2 AND channel = ?3 RETURNING key",
            )?;
            let keys = stmt.query_map(
                params![reg.token, reg.topic, channel_str(reg.channel)],
                |r| r.get(0),
            )?;
            for key in keys {
                removed.push(key?);
            }
        }
        let handle = self.new_handle()?;
        tx.execute(
            "INSERT INTO handles (key, token, platform, channel, topic, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![
                handle_key(&handle).as_slice(),
                reg.token,
                platform_str(reg.platform),
                channel_str(reg.channel),
                reg.topic,
                now
            ],
        )?;
        tx.commit()?;
        Ok((handle, removed))
    }

    pub fn lookup(&self, key: &HandleKey) -> anyhow::Result<Option<Registration>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row = conn
            .query_row(
                "SELECT token, platform, channel, topic FROM handles WHERE key = ?1",
                params![key.as_slice()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.and_then(|(token, platform, channel, topic)| {
            Some(Registration {
                token,
                platform: parse_platform(&platform)?,
                channel: parse_channel(&channel)?,
                topic,
            })
        }))
    }

    /// One primary-key seek, not a scan of all handles for each migration.
    pub(crate) fn legacy_key(&self, prefix: &[u8; 16]) -> anyhow::Result<Option<HandleKey>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let key: Option<HandleKey> = conn
            .query_row(
                "SELECT key FROM handles WHERE key >= ?1 ORDER BY key LIMIT 1",
                params![prefix.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(key.filter(|k| k.starts_with(prefix)))
    }

    pub fn remove(&self, key: &HandleKey) -> anyhow::Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn.execute(
            "DELETE FROM handles WHERE key = ?1",
            params![key.as_slice()],
        )? == 1)
    }

    /// Remembers an attested App Attest key for `bucket` with counter 0.
    /// A bucket takes at most `max_new_per_day` new keys per 24 h before
    /// `now_s` (more: [`AddKey::Limited`]), so a stranger who got hold of
    /// someone's receipt cannot churn their keys out. A bucket holds at
    /// most `max_keys`; within the daily share, a new key beyond that
    /// replaces the least recently used ones (a reinstall makes a fresh
    /// key; the owner of an evicted key attests again).
    pub fn gate_add_key(
        &self,
        bucket: &BucketId,
        key_id: &[u8; 32],
        public_key: &[u8],
        max_keys: usize,
        max_new_per_day: usize,
        now_s: i64,
    ) -> anyhow::Result<AddKey> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let known: Option<(String, String)> = tx
            .query_row(
                "SELECT anchor, bucket FROM gate_keys WHERE key_id = ?1",
                params![key_id.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((anchor, b)) = known {
            return Ok(if anchor == bucket.anchor.as_str() && b == bucket.bucket {
                AddKey::Known
            } else {
                AddKey::OtherBucket
            });
        }
        let now = now_ms();
        let (anchor, b) = (bucket.anchor.as_str(), bucket.bucket.as_str());
        tx.execute(
            "DELETE FROM gate_keys WHERE last_used < ?1",
            params![now - GATE_KEY_IDLE_MS],
        )?;
        tx.execute(
            "DELETE FROM gate_key_adds WHERE at <= ?1",
            params![now_s - 86_400],
        )?;
        let recent: i64 = tx.query_row(
            "SELECT count(*) FROM gate_key_adds WHERE anchor = ?1 AND bucket = ?2",
            params![anchor, b],
            |r| r.get(0),
        )?;
        if recent >= max_new_per_day as i64 {
            return Ok(AddKey::Limited);
        }
        tx.execute(
            "INSERT INTO gate_key_adds (anchor, bucket, at) VALUES (?1, ?2, ?3)",
            params![anchor, b, now_s],
        )?;
        let have: i64 = tx.query_row(
            "SELECT count(*) FROM gate_keys WHERE anchor = ?1 AND bucket = ?2",
            params![anchor, b],
            |r| r.get(0),
        )?;
        let excess = (have + 1 - max_keys as i64).max(0);
        if excess > 0 {
            tx.execute(
                "DELETE FROM gate_keys WHERE key_id IN (
                     SELECT key_id FROM gate_keys WHERE anchor = ?1 AND bucket = ?2
                     ORDER BY last_used, seq LIMIT ?3)",
                params![anchor, b, excess],
            )?;
        }
        tx.execute("INSERT OR IGNORE INTO gate_meta (key) VALUES ('keys_created')", [])?;
        tx.execute(
            "INSERT INTO gate_keys (key_id, anchor, bucket, public_key, counter, seq, created, last_used)
             VALUES (?1, ?2, ?3, ?4, 0, (SELECT coalesce(max(seq), 0) + 1 FROM gate_keys), ?5, ?5)",
            params![key_id.as_slice(), anchor, b, public_key, now],
        )?;
        tx.commit()?;
        Ok(AddKey::Added {
            evicted: excess as usize,
        })
    }

    /// A key not used for [`GATE_KEY_IDLE_MS`] is gone, whether or not a
    /// cleanup has removed its row yet (the cleanup runs on start and on a
    /// write, never on a timer).
    pub fn gate_key(&self, key_id: &[u8; 32]) -> anyhow::Result<Option<GateKeyRow>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row = conn
            .query_row(
                "SELECT anchor, bucket, public_key, counter FROM gate_keys WHERE key_id = ?1 AND last_used >= ?2",
                params![key_id.as_slice(), now_ms() - GATE_KEY_IDLE_MS],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.and_then(|(anchor, bucket, public_key, counter)| {
            Some(GateKeyRow {
                bucket: BucketId::new(AnchorKind::parse(&anchor)?, bucket),
                public_key,
                counter: u32::try_from(counter).ok()?,
            })
        }))
    }

    /// Moves the counter of a key up to `counter`; false when the stored one
    /// is already at or beyond it (a replay, or a concurrent request).
    pub fn gate_advance_counter(&self, key_id: &[u8; 32], counter: u32) -> anyhow::Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn.execute(
            "UPDATE gate_keys SET counter = ?2, last_used = ?3 WHERE key_id = ?1 AND counter < ?2",
            params![key_id.as_slice(), i64::from(counter), now_ms()],
        )? == 1)
    }

    /// Whether the gate ever stored a key (a durable marker, so the idle
    /// cleanup does not undo it): then a missing signing key is a loss, not
    /// a first start.
    pub fn gate_has_keys(&self) -> anyhow::Result<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM gate_meta WHERE key = 'keys_created') OR EXISTS (SELECT 1 FROM gate_keys)",
            [],
            |r| r.get::<_, bool>(0),
        )?)
    }

    /// Takes room for an upload of `size` bytes into the cloud mailbox for
    /// `bucket` (and `ip`, a pseudonym of the client address). Records
    /// older than the TTL are dropped here, on a write, not by a timer.
    pub fn cloud_reserve(
        &self,
        bucket: &BucketId,
        ip: &str,
        object: &str,
        size: u64,
        l: &CloudLimits,
        now_s: i64,
    ) -> anyhow::Result<CloudReserve> {
        let mut nonce = [0u8; 16];
        self.rng
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("system random failed"))?;
        let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        // the bridge keeps an object while its age is not above the TTL
        tx.execute("DELETE FROM cloud_puts WHERE at < ?1", params![now_s - l.ttl_s])?;
        if size > l.bucket_bytes {
            return Ok(CloudReserve::TooLarge);
        }
        let (anchor, b) = (bucket.anchor.as_str(), bucket.bucket.as_str());
        let known: Option<(String, String, i64, i64, i64, i64)> = tx
            .query_row(
                "SELECT anchor, bucket, size, gone, done, at FROM cloud_puts WHERE object = ?1",
                params![object],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;
        // An object name is never reused while its record lives, so the
        // address's and bucket's consumption cannot be reset by reusing it.
        // The address is not compared: a retry after a network change must
        // not turn into a conflict. Only a finished record is `Known`; while
        // the first upload is in flight its outcome is open.
        if let Some((ka, kb, ksize, gone, done, at)) = known {
            let same = ka == anchor && kb == b && ksize == size as i64 && gone == 0;
            if !same {
                return Ok(CloudReserve::Conflict);
            }
            if done == 1 {
                return Ok(CloudReserve::Known);
            }
            if now_s - at < l.pending_s {
                return Ok(CloudReserve::Pending);
            }
            // an upload that never reported back (a crash) does not hold the name
            tx.execute("DELETE FROM cloud_puts WHERE object = ?1", params![object])?;
        }
        let (objects, bytes): (i64, i64) = tx.query_row(
            "SELECT count(*), coalesce(sum(size), 0) FROM cloud_puts
             WHERE anchor = ?1 AND bucket = ?2 AND gone = 0",
            params![anchor, b],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if objects >= i64::from(l.bucket_objects) || (bytes as u64).saturating_add(size) > l.bucket_bytes {
            return Ok(CloudReserve::BucketFull);
        }
        let charge = size.max(l.min_charge) as i64;
        let ip_used: i64 = tx.query_row(
            "SELECT coalesce(sum(max(size, ?2)), 0) FROM cloud_puts WHERE ip = ?1",
            params![ip, l.min_charge as i64],
            |r| r.get(0),
        )?;
        if (ip_used as u64).saturating_add(charge as u64) > l.ip_bytes {
            return Ok(CloudReserve::IpFull);
        }
        tx.execute(
            "INSERT INTO cloud_puts (object, anchor, bucket, ip, size, at, nonce, done)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![object, anchor, b, ip, size as i64, now_s, nonce],
        )?;
        tx.commit()?;
        Ok(CloudReserve::Reserved(nonce))
    }

    /// Gives back the room of an upload that failed, only for the request
    /// that holds the record's nonce and only while the record is pending.
    pub fn cloud_release(&self, object: &str, nonce: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "DELETE FROM cloud_puts WHERE object = ?1 AND nonce = ?2 AND nonce != '' AND done = 0",
            params![object, nonce],
        )?;
        Ok(())
    }

    /// The bridge stored the object: its record is finished and counts from
    /// now on, like the bridge's own object. Written whatever request holds
    /// the record, and created from the given data when it is gone (a slow
    /// upload outlived its pending record), so a stored object is never
    /// left without its charge.
    pub fn cloud_commit(
        &self,
        bucket: &BucketId,
        ip: &str,
        object: &str,
        size: u64,
        now_s: i64,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let n = conn.execute(
            "UPDATE cloud_puts SET done = 1, at = ?2 WHERE object = ?1",
            params![object, now_s],
        )?;
        if n == 0 {
            conn.execute(
                "INSERT INTO cloud_puts (object, anchor, bucket, ip, size, at, nonce, done)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', 1)",
                params![object, bucket.anchor.as_str(), bucket.bucket.as_str(), ip, size as i64, now_s],
            )?;
        }
        Ok(())
    }

    /// The node deleted the object: it no longer fills its bucket's room
    /// (the address's share stays charged until the record ages out).
    pub fn cloud_gone(&self, object: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("UPDATE cloud_puts SET gone = 1 WHERE object = ?1", params![object])?;
        Ok(())
    }

    /// Drops the attest keys of `bucket` with their counters. Returns the
    /// number of keys removed. The record of when keys were added stays, so
    /// forgetting does not reset the daily limit for new keys; it ages out
    /// after 24 h like any other. The marker that keys were ever created
    /// stays too (it names no bucket).
    pub fn gate_forget(&self, bucket: &BucketId) -> anyhow::Result<u32> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let (anchor, b) = (bucket.anchor.as_str(), bucket.bucket.as_str());
        let keys = tx.execute("DELETE FROM gate_keys WHERE anchor = ?1 AND bucket = ?2", params![anchor, b])?;
        tx.commit()?;
        Ok(u32::try_from(keys).unwrap_or(u32::MAX))
    }

    pub fn gate_key_count(&self, bucket: &BucketId) -> anyhow::Result<usize> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn.query_row(
            "SELECT count(*) FROM gate_keys WHERE anchor = ?1 AND bucket = ?2",
            params![bucket.anchor.as_str(), bucket.bucket],
            |r| r.get::<_, i64>(0),
        )? as usize)
    }

    pub fn count(&self) -> anyhow::Result<u64> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Ok(conn.query_row("SELECT count(*) FROM handles", [], |r| r.get::<_, i64>(0))? as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(token: &str) -> Registration {
        Registration {
            token: token.into(),
            platform: PushPlatform::Apns,
            channel: PushChannel::Device,
            topic: "app.example.voice".into(),
        }
    }

    #[test]
    fn register_lookup_remove() {
        let s = Store::open_in_memory().unwrap();
        let h = s.register(&reg(&"ab".repeat(32)), None, false).unwrap();
        assert!(valid_handle(&h), "{h:?}");
        let k = handle_key(&h);
        assert_eq!(s.lookup(&k).unwrap(), Some(reg(&"ab".repeat(32))));
        assert!(s.remove(&k).unwrap());
        assert!(!s.remove(&k).unwrap());
        assert_eq!(s.lookup(&k).unwrap(), None);
    }

    #[test]
    fn previous_keeps_the_handle() {
        let s = Store::open_in_memory().unwrap();
        let h = s.register(&reg(&"01".repeat(32)), None, false).unwrap();
        let h2 = s.register(&reg(&"02".repeat(32)), Some(&h), false).unwrap();
        assert_eq!(h, h2);
        assert_eq!(
            s.lookup(&handle_key(&h)).unwrap().unwrap().token,
            "02".repeat(32)
        );
        assert_eq!(s.count().unwrap(), 1);
        // an unknown previous handle just gets a new one
        let ghost = PushHandle("A".repeat(HANDLE_LEN));
        let h3 = s
            .register(&reg(&"03".repeat(32)), Some(&ghost), false)
            .unwrap();
        assert_ne!(h3, ghost);
    }

    #[test]
    fn re_registering_a_token_replaces_its_old_handle() {
        let s = Store::open_in_memory().unwrap();
        let t = "cd".repeat(32);
        let a = s.register(&reg(&t), None, true).unwrap();
        let b = s.register(&reg(&t), None, true).unwrap();
        assert_ne!(a, b);
        assert_eq!(s.lookup(&handle_key(&a)).unwrap(), None);
        assert!(s.lookup(&handle_key(&b)).unwrap().is_some());
        // a Live Activity token of the same app is a separate handle
        let mut la = reg(&t);
        la.channel = PushChannel::LiveActivity;
        s.register(&la, None, true).unwrap();
        assert_eq!(s.count().unwrap(), 2);
    }

    #[test]
    fn unproven_registration_keeps_other_handles() {
        let s = Store::open_in_memory().unwrap();
        let t = "ef".repeat(32);
        let victim = s.register(&reg(&t), None, true).unwrap();
        // someone who only knows the token gets a handle of their own
        let other = s.register(&reg(&t), None, false).unwrap();
        assert_ne!(victim, other);
        assert!(s.lookup(&handle_key(&victim)).unwrap().is_some());
        assert!(s.lookup(&handle_key(&other)).unwrap().is_some());
        assert_eq!(s.count().unwrap(), 2);
    }

    #[test]
    fn gate_keys_per_bucket() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let b = BucketId::new(AnchorKind::Apple, "bb".repeat(32));
        let other_anchor = BucketId::new(AnchorKind::Google, "aa".repeat(32));
        let id = |n: u8| [n; 32];
        assert_eq!(
            s.gate_add_key(&a, &id(1), b"pk1", 3, 100, 0).unwrap(),
            AddKey::Added { evicted: 0 }
        );
        // the same key again changes nothing; in another bucket it is refused
        assert_eq!(s.gate_add_key(&a, &id(1), b"pk1", 3, 100, 0).unwrap(), AddKey::Known);
        assert_eq!(
            s.gate_add_key(&b, &id(1), b"pk1", 3, 100, 0).unwrap(),
            AddKey::OtherBucket
        );
        assert_eq!(
            s.gate_add_key(&other_anchor, &id(1), b"pk1", 3, 100, 0).unwrap(),
            AddKey::OtherBucket,
            "the same bucket value under another anchor is another bucket"
        );
        // the counter only goes up, and adding the key again keeps it
        s.gate_add_key(&b, &id(8), b"pk8", 3, 100, 0).unwrap();
        assert!(s.gate_advance_counter(&id(8), 4).unwrap());
        assert!(!s.gate_advance_counter(&id(8), 4).unwrap());
        assert!(!s.gate_advance_counter(&id(8), 2).unwrap());
        assert!(s.gate_advance_counter(&id(8), 5).unwrap());
        assert_eq!(s.gate_add_key(&b, &id(8), b"pk8", 3, 100, 0).unwrap(), AddKey::Known);
        assert_eq!(s.gate_key(&id(8)).unwrap().unwrap().counter, 5);
        // beyond the limit the least recently used goes; other buckets stay
        s.gate_add_key(&a, &id(2), b"pk2", 3, 100, 0).unwrap();
        s.gate_add_key(&a, &id(3), b"pk3", 3, 100, 0).unwrap();
        s.gate_add_key(&b, &id(9), b"pk9", 3, 100, 0).unwrap();
        assert_eq!(
            s.gate_add_key(&a, &id(4), b"pk4", 3, 100, 0).unwrap(),
            AddKey::Added { evicted: 1 }
        );
        assert_eq!(s.gate_key_count(&a).unwrap(), 3);
        assert!(s.gate_key(&id(1)).unwrap().is_none());
        assert!(s.gate_key(&id(4)).unwrap().is_some());
        assert_eq!(s.gate_key_count(&b).unwrap(), 2);
        assert_eq!(s.gate_key(&id(4)).unwrap().unwrap().bucket, a);
    }

    #[test]
    fn keys_unused_for_90_days_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.sqlite");
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let id = |n: u8| [n; 32];
        let s = Store::open(&path).unwrap();
        s.gate_add_key(&a, &id(1), b"pk1", 5, 100, 0).unwrap();
        s.gate_add_key(&a, &id(2), b"pk2", 5, 100, 0).unwrap();
        drop(s);
        // key 1 was last used 91 days ago
        let c = Connection::open(&path).unwrap();
        c.execute(
            "UPDATE gate_keys SET last_used = ?1 WHERE key_id = ?2",
            params![now_ms() - 91 * 86_400_000, id(1).as_slice()],
        )
        .unwrap();
        drop(c);
        let s = Store::open(&path).unwrap();
        assert!(s.gate_key(&id(1)).unwrap().is_none(), "removed at start");
        assert!(s.gate_key(&id(2)).unwrap().is_some());
        // and on a write
        let s = Store::open_in_memory().unwrap();
        s.gate_add_key(&a, &id(3), b"pk3", 5, 100, 0).unwrap();
        s.conn.lock().unwrap().execute(
            "UPDATE gate_keys SET last_used = ?1 WHERE key_id = ?2",
            params![now_ms() - 91 * 86_400_000, id(3).as_slice()],
        ).unwrap();
        s.gate_add_key(&a, &id(4), b"pk4", 5, 100, 0).unwrap();
        assert!(s.gate_key(&id(3)).unwrap().is_none());
        assert!(s.gate_key(&id(4)).unwrap().is_some());
        // and a lookup does not wait for either: past 90 days the key is gone
        let s = Store::open_in_memory().unwrap();
        s.gate_add_key(&a, &id(5), b"pk5", 5, 100, 0).unwrap();
        let age = |days: i64| {
            s.conn.lock().unwrap().execute(
                "UPDATE gate_keys SET last_used = ?1 WHERE key_id = ?2",
                params![now_ms() - days * 86_400_000, id(5).as_slice()],
            ).unwrap();
        };
        age(89);
        assert!(s.gate_key(&id(5)).unwrap().is_some());
        age(91);
        assert!(s.gate_key(&id(5)).unwrap().is_none());
    }

    #[test]
    fn forgetting_a_bucket_drops_its_keys_of_that_bucket_only() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let b = BucketId::new(AnchorKind::Apple, "bb".repeat(32));
        let same_id_other_anchor = BucketId::new(AnchorKind::Google, "aa".repeat(32));
        for (bucket, n) in [(&a, 1), (&a, 2), (&b, 3), (&same_id_other_anchor, 4)] {
            s.gate_add_key(bucket, &[n; 32], b"pk", 5, 100, now_s()).unwrap();
        }
        assert_eq!(s.gate_forget(&a).unwrap(), 2);
        assert_eq!(s.gate_key_count(&a).unwrap(), 0);
        assert_eq!(s.gate_key_count(&b).unwrap(), 1);
        assert_eq!(s.gate_key_count(&same_id_other_anchor).unwrap(), 1);
        assert_eq!(s.gate_forget(&a).unwrap(), 0);
        // the "keys were created" marker names no bucket and stays
        s.gate_forget(&b).unwrap();
        s.gate_forget(&same_id_other_anchor).unwrap();
        assert!(s.gate_has_keys().unwrap());
    }

    #[test]
    fn the_cloud_mailbox_ledger_limits_bucket_and_address() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let b = BucketId::new(AnchorKind::Apple, "bb".repeat(32));
        let l = CloudLimits { bucket_bytes: 100, bucket_objects: 2, ip_bytes: 1000, min_charge: 10, ttl_s: 1000, pending_s: 900 };
        let t = 5000;
        let CloudReserve::Reserved(_) = s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap() else {
            panic!("o1 reserves")
        };
        s.cloud_commit(&a, "ip1", "o1", 40, t).unwrap();
        // a retry of the same object is no second charge
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Known);
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o2", 40, &l, t).unwrap(), CloudReserve::Reserved(_)));
        // objects, then bytes
        assert_eq!(s.cloud_reserve(&a, "ip1", "o3", 1, &l, t).unwrap(), CloudReserve::BucketFull);
        assert!(matches!(s.cloud_reserve(&b, "ip2", "o4", 90, &l, t).unwrap(), CloudReserve::Reserved(_)));
        assert_eq!(s.cloud_reserve(&b, "ip2", "o5", 20, &l, t).unwrap(), CloudReserve::BucketFull);
        assert_eq!(s.cloud_reserve(&b, "ip2", "o6", 101, &l, t).unwrap(), CloudReserve::TooLarge);
        // the node took o1: room for another in bucket a
        s.cloud_gone("o1").unwrap();
        let CloudReserve::Reserved(n3) = s.cloud_reserve(&a, "ip1", "o3", 10, &l, t).unwrap() else {
            panic!("o3 reserves")
        };
        // a refused upload gives its room back
        s.cloud_release("o3", &n3).unwrap();
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o7", 10, &l, t).unwrap(), CloudReserve::Reserved(_)));
        // the address share counts taken objects too
        let tight = CloudLimits { ip_bytes: 100, ..l };
        let c = BucketId::new(AnchorKind::Apple, "cc".repeat(32));
        assert_eq!(s.cloud_reserve(&c, "ip1", "o8", 50, &tight, t).unwrap(), CloudReserve::IpFull);
        // records age out
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o9", 50, &l, t + 2000).unwrap(), CloudReserve::Reserved(_)));
    }

    #[test]
    fn a_finished_record_is_known_only_to_the_same_bucket_and_size() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let b = BucketId::new(AnchorKind::Apple, "bb".repeat(32));
        let l = CloudLimits { bucket_bytes: 100, bucket_objects: 5, ip_bytes: 1000, min_charge: 10, ttl_s: 1000, pending_s: 900 };
        let t = 5000;
        let CloudReserve::Reserved(n) = s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap() else {
            panic!("o1 reserves")
        };
        // another bucket or size gets no free pass on the name
        assert_eq!(s.cloud_reserve(&b, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Conflict);
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 41, &l, t).unwrap(), CloudReserve::Conflict);
        // while the first upload is in flight nobody else passes
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Pending);
        assert_eq!(s.cloud_reserve(&a, "ip2", "o1", 40, &l, t).unwrap(), CloudReserve::Pending);
        // only the holder of the nonce gives the room back
        s.cloud_release("o1", "").unwrap();
        s.cloud_release("o1", "wrong").unwrap();
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Pending);
        s.cloud_commit(&a, "ip1", "o1", 40, t).unwrap();
        // finished: a retry is known, from another address too (network change)
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Known);
        assert_eq!(s.cloud_reserve(&a, "ip2", "o1", 40, &l, t).unwrap(), CloudReserve::Known);
        // a finished record is not released
        s.cloud_release("o1", &n).unwrap();
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Known);
        // a released pending record frees the name
        let CloudReserve::Reserved(n2) = s.cloud_reserve(&a, "ip1", "o2", 40, &l, t).unwrap() else {
            panic!("o2 reserves")
        };
        s.cloud_release("o2", &n2).unwrap();
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o2", 40, &l, t).unwrap(), CloudReserve::Reserved(_)));
    }

    #[test]
    fn a_pending_retry_cannot_save_an_object_the_first_upload_then_drops() {
        // A reserves o1; B (same bucket, address, size) must not be told
        // "known" while A can still fail and release the record
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let l = CloudLimits { bucket_bytes: 100, bucket_objects: 5, ip_bytes: 1000, min_charge: 10, ttl_s: 1000, pending_s: 900 };
        let t = 5000;
        let CloudReserve::Reserved(n) = s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap() else {
            panic!("o1 reserves")
        };
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Pending);
        // A fails; the bridge holds nothing, so the record goes
        s.cloud_release("o1", &n).unwrap();
        // nothing of B's got stored under the name without a charge
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap(), CloudReserve::Reserved(_)));
        // an upload that never reported back does not hold the name for ever
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t + 10).unwrap(), CloudReserve::Pending);
        assert!(matches!(
            s.cloud_reserve(&a, "ip1", "o1", 40, &l, t + l.pending_s).unwrap(),
            CloudReserve::Reserved(_)
        ));
    }

    #[test]
    fn reusing_an_object_name_does_not_reset_the_consumption() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let l = CloudLimits { bucket_bytes: 100, bucket_objects: 5, ip_bytes: 100, min_charge: 10, ttl_s: 1000, pending_s: 900 };
        let t = 5000;
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o1", 60, &l, t).unwrap(), CloudReserve::Reserved(_)));
        s.cloud_gone("o1").unwrap();
        // the deleted name stays used: no fresh record, no reset of the address share
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 60, &l, t).unwrap(), CloudReserve::Conflict);
        assert_eq!(s.cloud_reserve(&a, "ip1", "o2", 60, &l, t).unwrap(), CloudReserve::IpFull);
        // after the TTL the record is gone and the name is free again
        // the record lives as long as the bridge keeps an object: age above the TTL
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 60, &l, t + 1000).unwrap(), CloudReserve::Conflict);
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o1", 60, &l, t + 1001).unwrap(), CloudReserve::Reserved(_)));
    }

    #[test]
    fn a_slow_upload_still_counts_after_another_request_replaced_and_released_its_record() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let l = CloudLimits { bucket_bytes: 100, bucket_objects: 5, ip_bytes: 1000, min_charge: 10, ttl_s: 1000, pending_s: 900 };
        let t = 5000;
        let CloudReserve::Reserved(n1) = s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap() else {
            panic!("o1 reserves")
        };
        // B replaces the stale pending record and then gives up
        let CloudReserve::Reserved(n2) = s.cloud_reserve(&a, "ip1", "o1", 40, &l, t + 900).unwrap() else {
            panic!("o1 is replaced")
        };
        assert_ne!(n1, n2);
        s.cloud_release("o1", &n2).unwrap();
        // A finishes: the object is stored and must be charged
        s.cloud_commit(&a, "ip1", "o1", 40, t + 950).unwrap();
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t + 960).unwrap(), CloudReserve::Known);
        assert_eq!(s.cloud_reserve(&a, "ip1", "o2", 61, &l, t + 960).unwrap(), CloudReserve::BucketFull);
        assert!(matches!(s.cloud_reserve(&a, "ip1", "o2", 60, &l, t + 960).unwrap(), CloudReserve::Reserved(_)));
    }

    #[test]
    fn a_commit_with_another_requests_record_still_writes_it_and_sets_the_time() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let l = CloudLimits { bucket_bytes: 100, bucket_objects: 5, ip_bytes: 1000, min_charge: 10, ttl_s: 1000, pending_s: 900 };
        let t = 5000;
        let CloudReserve::Reserved(_) = s.cloud_reserve(&a, "ip1", "o1", 40, &l, t).unwrap() else {
            panic!("o1 reserves")
        };
        // the commit knows no nonce: it finishes the record, and `at` is now
        s.cloud_commit(&a, "ip1", "o1", 40, t + 800).unwrap();
        let row: (i64, i64) = s
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT done, at FROM cloud_puts WHERE object = 'o1'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(row, (1, t + 800));
        assert_eq!(s.cloud_reserve(&a, "ip1", "o1", 40, &l, t + 1500).unwrap(), CloudReserve::Known);
    }

    #[test]
    fn the_first_start_marker_outlives_the_idle_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.sqlite");
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let s = Store::open(&path).unwrap();
        assert!(!s.gate_has_keys().unwrap());
        s.gate_add_key(&a, &[1; 32], b"pk1", 5, 100, 0).unwrap();
        drop(s);
        let c = Connection::open(&path).unwrap();
        c.execute("UPDATE gate_keys SET last_used = ?1", params![now_ms() - 91 * 86_400_000]).unwrap();
        drop(c);
        // the cleanup at open removes the key, but a lost signing key stays a loss
        let s = Store::open(&path).unwrap();
        assert!(s.gate_key(&[1; 32]).unwrap().is_none());
        assert!(s.gate_has_keys().unwrap());
    }

    #[test]
    fn keys_of_an_older_ledger_set_the_marker_before_the_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.sqlite");
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let s = Store::open(&path).unwrap();
        s.gate_add_key(&a, &[1; 32], b"pk1", 5, 100, 0).unwrap();
        drop(s);
        let c = Connection::open(&path).unwrap();
        c.execute_batch("DROP TABLE gate_meta").unwrap();
        c.execute("UPDATE gate_keys SET last_used = ?1", params![now_ms() - 91 * 86_400_000]).unwrap();
        drop(c);
        let s = Store::open(&path).unwrap();
        assert!(s.gate_key(&[1; 32]).unwrap().is_none());
        assert!(s.gate_has_keys().unwrap());
    }

    #[test]
    fn a_ledger_from_before_the_nonce_is_migrated() {
        let dir = std::env::temp_dir().join(format!("nvc-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let _ = std::fs::remove_file(&path);
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE cloud_puts (object TEXT PRIMARY KEY, anchor TEXT NOT NULL, bucket TEXT NOT NULL,
                 ip TEXT NOT NULL, size INTEGER NOT NULL, at INTEGER NOT NULL, gone INTEGER NOT NULL DEFAULT 0)
                 WITHOUT ROWID;
                 INSERT INTO cloud_puts (object, anchor, bucket, ip, size, at) VALUES ('old', 'apple', 'x', 'i', 1, 9999999999);",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let conn = s.conn.lock().unwrap();
        let n: String = conn.query_row("SELECT nonce FROM cloud_puts WHERE object = 'old'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, "");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_keys_are_limited_per_bucket_and_day() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let b = BucketId::new(AnchorKind::Apple, "bb".repeat(32));
        let id = |n: u8| [n; 32];
        let t = 1_000_000;
        for n in 1..=3 {
            assert!(matches!(
                s.gate_add_key(&a, &id(n), b"pk", 5, 3, t + i64::from(n)).unwrap(),
                AddKey::Added { .. }
            ));
        }
        assert_eq!(s.gate_add_key(&a, &id(4), b"pk", 5, 3, t + 10).unwrap(), AddKey::Limited);
        assert!(s.gate_key(&id(4)).unwrap().is_none(), "nothing stored");
        // a known key is no new key; another bucket has its own share
        assert_eq!(s.gate_add_key(&a, &id(1), b"pk", 5, 3, t + 11).unwrap(), AddKey::Known);
        assert!(matches!(
            s.gate_add_key(&b, &id(5), b"pk", 5, 3, t + 12).unwrap(),
            AddKey::Added { .. }
        ));
        // the share comes back after 24 h
        assert!(matches!(
            s.gate_add_key(&a, &id(4), b"pk", 5, 3, t + 86_401 + 3).unwrap(),
            AddKey::Added { .. }
        ));
    }

    #[test]
    fn forgetting_does_not_reset_the_daily_limit_for_new_keys() {
        let s = Store::open_in_memory().unwrap();
        let a = BucketId::new(AnchorKind::Apple, "aa".repeat(32));
        let id = |n: u8| [n; 32];
        let t = 1_000_000;
        for n in 1..=3 {
            s.gate_add_key(&a, &id(n), b"pk", 5, 3, t + i64::from(n)).unwrap();
        }
        assert_eq!(s.gate_forget(&a).unwrap(), 3);
        assert_eq!(s.gate_key_count(&a).unwrap(), 0);
        assert_eq!(s.gate_add_key(&a, &id(4), b"pk", 5, 3, t + 10).unwrap(), AddKey::Limited);
        // the history ages out after 24 h as before
        assert!(matches!(
            s.gate_add_key(&a, &id(4), b"pk", 5, 3, t + 86_401 + 3).unwrap(),
            AddKey::Added { .. }
        ));
    }

    #[test]
    fn handle_shape() {
        assert!(!valid_handle(&PushHandle("short".into())));
        assert!(!valid_handle(&PushHandle("a".repeat(HANDLE_LEN))));
        assert!(!valid_handle(&PushHandle("1".repeat(HANDLE_LEN))));
    }
}
