//! [`NurVoiceCore`]: the object the app holds. Archive, pairing, edits,
//! search, storage and the foreground connection to the node.
//!
//! Everything synced goes through the replica (ops); the `m_*` tables are
//! refreshed from the merged state after every change, so the list, the
//! search index and the queue always follow what the ops say.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use hyper::Method;
use nurvoice_net::client::Client;
use nurvoice_net::p2p::{P2p, P2pConfig};
use nurvoice_net::relay::RelayPolicy;
use nurvoice_net::route::{IrohBind, NodeTarget, RedeemError, Selector};
use nurvoice_proto::api::ClipboardRequest;
use nurvoice_proto::timeline::{Reason, Station};
use nurvoice_proto::pairing::{PairingTicket, fingerprint_hex};
use nurvoice_proto::sync::{
    BlobHash, BlobRef, DeviceId, Field, Hlc, OpBody, RecordingKind, SyncResponse, TimedText,
    TrackRole, Uid, VersionVector,
};
use nurvoice_sync::{RecordingState, Replica, SqliteStore, now_ms};
use rusqlite::{Connection, OptionalExtension, params};

use crate::bridge::KeyPair;
use crate::net::{self, Link};
use crate::queue::{self, block_for_cause};
use crate::secrets::{self, SecretStore};
use crate::store::{self, join_tags, split_tags};
use crate::types::*;
use crate::{MobileError, pairing, upload};

/// Model name of Apple's on-device preview transcript.
pub const PREVIEW_MODEL: &str = "ios-speech";

const DB_FILE: &str = "nurvoice.db";
const STAGING_DIR: &str = "staging";
const IROH_KEY_FILE: &str = "iroh.key";
const REPLY_KEY_FILE: &str = "bridge-reply.key";
const KV_ACTIVE: &str = "active_node";
const KV_RULES: &str = "upload_rules";
const KV_WANT: &str = "want_blobs";
/// Ops per sync round in each direction.
const ROUND_OPS: u32 = 500;
const MAX_ROUNDS: u32 = 64;

/// The key of a node's remembered home network addresses.
fn home_lan_key(device: DeviceId) -> String {
    format!("home_lan/{device}")
}

/// A node's remembered home network addresses: the phone's network
/// (`10.42.0.0/24`) to the node's `ip:port` that answered there.
fn home_lan_in(db: &Connection, device: DeviceId) -> std::collections::BTreeMap<String, String> {
    store::kv_get(db, &home_lan_key(device))
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// One runtime for every core in the process; async calls from Swift run
/// their network work on it. Idle worker threads park without timers.
pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("nurvoice-core")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

pub(crate) struct Dirs {
    pub root: PathBuf,
    pub audio: PathBuf,
    pub staging: PathBuf,
}

/// The core of the app: one per data directory.
#[derive(uniffi::Object)]
pub struct NurVoiceCore {
    pub(crate) dirs: Dirs,
    pub(crate) cfg: Mutex<CoreConfig>,
    pub(crate) db: Mutex<Replica<SqliteStore>>,
    pub(crate) link: Mutex<Option<Link>>,
    /// Ways to the paired nodes that are not the active one, found when a
    /// job is placed ([`crate::place`]); the active node's is `link`.
    pub(crate) others: Mutex<HashMap<String, Link>>,
    /// What the app's last Bonjour browse found, for route choices the core
    /// makes on its own (after a failed transfer, before a sync).
    pub(crate) lan_seen: Mutex<Vec<LanService>>,
    /// Why the last route choice failed, for queue items.
    pub(crate) last_block: Mutex<Option<BlockReason>>,
    pub(crate) p2p: Arc<tokio::sync::Mutex<Option<P2p>>>,
    /// The bridge reply key, read from `secrets` when it is first needed:
    /// the store may still be locked when the app is opened in the
    /// background, and opening must not fail for that.
    reply: OnceLock<KeyPair>,
    reply_file: PathBuf,
    pub(crate) secrets: Arc<dyn SecretStore>,
    /// Device tokens read from `secrets`, by node.
    tokens: Mutex<HashMap<String, String>>,
    /// Transfers handed to the app and not yet answered.
    pub(crate) planned: crate::transfer::Planned,
    /// The direct way (base URL and pin) of the last route that had one.
    /// Kept over `suspend` and failed transfers: a job uploaded that way
    /// lives on that node, and its result poll needs an address while the
    /// app is in the background and holds no route.
    pub(crate) last_direct: Mutex<Option<(String, Option<String>)>>,
    /// Failed pieces of blob uploads by hash: how often in a row, and when
    /// the next try may start.
    pub(crate) blob_retry: Mutex<HashMap<String, (u32, u64)>>,
    /// The network as the app last described it (each pump passes it), so
    /// a sync uploads audio by the same rules as the background session.
    pub(crate) conditions: Mutex<Option<NetworkConditions>>,
    pub(crate) watching: crate::swarm::Watching,
    /// Counts the times uploads were taken back, for those that run here.
    pub(crate) recalls: tokio::sync::watch::Sender<u64>,
}

pub(crate) fn storage(e: impl std::fmt::Display) -> MobileError {
    MobileError::Storage {
        message: e.to_string(),
    }
}

pub(crate) fn invalid(e: impl std::fmt::Display) -> MobileError {
    MobileError::InvalidInput {
        message: e.to_string(),
    }
}

pub(crate) fn uid(s: &str) -> Result<Uid, MobileError> {
    Uid::parse(s.trim()).map_err(|_| invalid(format!("not a recording id: {s}")))
}

pub(crate) fn conn(r: &Replica<SqliteStore>) -> &Connection {
    r.store().connection()
}

pub(crate) fn stamp_text(h: &Hlc) -> String {
    format!("{}-{}-{}", h.ms, h.counter, h.device)
}

fn ms(seconds: f64, offset_ms: i64) -> u64 {
    ((seconds * 1000.0).round() as i64 + offset_ms).max(0) as u64
}

/// The app's bridge reply key, from the secret store (the keychain). A key
/// an earlier version kept as a file in the data directory moves there and
/// the file goes; without either a new key is made.
fn load_reply_key(secrets: &dyn SecretStore, old_file: &Path) -> Result<KeyPair, MobileError> {
    let key_of = |b: Vec<u8>| -> Result<KeyPair, MobileError> {
        let secret: [u8; 32] = b
            .try_into()
            .map_err(|_| storage("bridge reply key must be 32 bytes"))?;
        Ok(KeyPair::from_secret(secret))
    };
    if let Some(b) = secrets.get(secrets::REPLY_KEY.into())? {
        let _ = std::fs::remove_file(old_file);
        return key_of(b);
    }
    let key = match std::fs::read(old_file) {
        Ok(b) => key_of(b)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => KeyPair::generate(),
        Err(e) => return Err(storage(e)),
    };
    secrets.set(secrets::REPLY_KEY.into(), key.secret_bytes().to_vec())?;
    let _ = std::fs::remove_file(old_file);
    Ok(key)
}

fn remove_if_there(p: &Path) -> Result<(), MobileError> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(storage(e)),
        _ => Ok(()),
    }
}

fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

impl NurVoiceCore {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Replica<SqliteStore>> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn config(&self) -> CoreConfig {
        self.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn rules_in(r: &Replica<SqliteStore>) -> UploadRules {
        store::kv_get(conn(r), KV_RULES)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<RulesJson>(&s).ok())
            .map(Into::into)
            .unwrap_or_default()
    }

    /// The ownership columns of a paired node (all empty for an unknown one).
    pub(crate) fn flags_in(r: &Replica<SqliteStore>, device: &str) -> pairing::Flags {
        conn(r)
            .query_row(
                "SELECT own, claims_own, enabled FROM m_nodes WHERE device = ?1",
                [device],
                |row| Ok(pairing::Flags { own: row.get(0)?, claims_own: row.get(1)?, enabled: row.get(2)? }),
            )
            .unwrap_or_default()
    }

    /// The node the app syncs with: the one kept as active, and only while
    /// the user said it is their own PC. A node not answered yet, or someone
    /// else's, is never active.
    pub(crate) fn active_device_in(r: &Replica<SqliteStore>) -> Option<String> {
        store::kv_get(conn(r), KV_ACTIVE)
            .ok()
            .flatten()
            .filter(|d| crate::devices::is_own_node(r, d))
    }

    /// The active node's ticket as `m_nodes` keeps it: without the token.
    pub(crate) fn stored_ticket_in(
        r: &Replica<SqliteStore>,
    ) -> Result<Option<(PairingTicket, Option<VersionVector>)>, MobileError> {
        match Self::active_device_in(r) {
            Some(d) => Self::stored_ticket_for(r, &d),
            None => Ok(None),
        }
    }

    /// The ticket of the paired node `device` as `m_nodes` keeps it.
    pub(crate) fn stored_ticket_for(
        r: &Replica<SqliteStore>,
        device: &str,
    ) -> Result<Option<(PairingTicket, Option<VersionVector>)>, MobileError> {
        let row: Option<(String, Option<String>)> = conn(r)
            .query_row(
                "SELECT ticket, server_have FROM m_nodes WHERE device = ?1",
                [device],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        Ok(match row {
            Some((t, have)) => Some((
                pairing::parse_stored(&t).map_err(invalid)?,
                have.and_then(|h| serde_json::from_str(&h).ok()),
            )),
            None => None,
        })
    }

    /// The active node's ticket with its token from the secret store; a
    /// node whose token is gone from there counts as not paired.
    pub(crate) fn active_ticket_in(
        &self,
        r: &Replica<SqliteStore>,
    ) -> Result<Option<PairingTicket>, MobileError> {
        let Some((t, _)) = Self::stored_ticket_in(r)? else {
            return Ok(None);
        };
        self.with_token(t)
    }

    /// The ticket of the paired node `device` with its token.
    pub(crate) fn ticket_for_in(
        &self,
        r: &Replica<SqliteStore>,
        device: &str,
    ) -> Result<Option<PairingTicket>, MobileError> {
        let Some((t, _)) = Self::stored_ticket_for(r, device)? else {
            return Ok(None);
        };
        self.with_token(t)
    }

    fn with_token(&self, mut t: PairingTicket) -> Result<Option<PairingTicket>, MobileError> {
        let device = t.device.to_string();
        let cached = self.token_cache().get(&device).cloned();
        let token = match cached {
            Some(tok) => tok,
            None => {
                let Some(b) = self.secrets.get(secrets::token_key(&t.device))? else {
                    log::warn!(
                        "pairing: the token of node {device} is not in the secret store; pair again"
                    );
                    return Ok(None);
                };
                let tok = String::from_utf8(b).map_err(|_| MobileError::Secrets {
                    message: format!("the token of node {device} is not text"),
                })?;
                self.token_cache().insert(device, tok.clone());
                tok
            }
        };
        t.token = token;
        Ok(Some(t))
    }

    pub(crate) fn active_ticket(&self) -> Result<PairingTicket, MobileError> {
        self.active_ticket_in(&self.lock())?
            .ok_or(MobileError::NotPaired)
    }

    fn token_cache(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The iroh key: from the secret store, else the key file of earlier
    /// versions (moved into the store and deleted), else a new one.
    pub(crate) fn iroh_secret(&self) -> Result<nurvoice_net::iroh::SecretKey, MobileError> {
        use nurvoice_net::iroh::SecretKey;
        let file = self.dirs.root.join(IROH_KEY_FILE);
        if let Some(b) = self.secrets.get(secrets::IROH_KEY.into())? {
            let b: [u8; 32] = b.try_into().map_err(|_| MobileError::Secrets {
                message: "the iroh key in the secret store is not 32 bytes".into(),
            })?;
            remove_if_there(&file)?;
            return Ok(SecretKey::from_bytes(&b));
        }
        let key = match std::fs::read(&file) {
            Ok(b) => {
                let b: [u8; 32] = b
                    .try_into()
                    .map_err(|_| storage(format!("{}: not 32 bytes", file.display())))?;
                SecretKey::from_bytes(&b)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SecretKey::generate(),
            Err(e) => return Err(storage(e)),
        };
        self.secrets
            .set(secrets::IROH_KEY.into(), key.to_bytes().to_vec())?;
        remove_if_there(&file)?;
        Ok(key)
    }

    /// Moves what earlier versions kept in the database and the key file
    /// into the secret store: tokens out of the stored tickets, the iroh
    /// key file.
    fn move_secrets(&self) -> Result<(), MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let rows: Vec<(String, String)> = {
            let mut st = db
                .prepare("SELECT device, ticket FROM m_nodes")
                .map_err(storage)?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        for (device, text) in rows {
            let Ok(t) = pairing::parse_stored(&text) else {
                continue;
            };
            if t.token.is_empty() {
                continue;
            }
            self.secrets
                .set(secrets::token_key(&t.device), t.token.as_bytes().to_vec())?;
            db.execute(
                "UPDATE m_nodes SET ticket = ?2 WHERE device = ?1",
                params![device, pairing::stored_form(&t)],
            )
            .map_err(storage)?;
        }
        drop(r);
        if self.dirs.root.join(IROH_KEY_FILE).exists() {
            self.iroh_secret()?;
        }
        Ok(())
    }

    /// Path of the local file of a blob, if it is here.
    pub(crate) fn audio_file_in(r: &Replica<SqliteStore>, hash: &str) -> Option<PathBuf> {
        let db = conn(r);
        db.query_row(
            "SELECT path FROM m_audio WHERE hash = ?1 AND path IS NOT NULL",
            [hash],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(|p| store::audio_path_from_db(store::data_root(db).as_deref(), &p))
        .filter(|p| p.exists())
    }

    // --- index ---------------------------------------------------------------

    /// Rebuilds the list row and the search entry of recordings from their
    /// merged state and moves queue items on (summary arrived, purge).
    pub(crate) fn refresh(
        r: &Replica<SqliteStore>,
        uids: impl IntoIterator<Item = Uid>,
    ) -> Result<(), MobileError> {
        let db = conn(r);
        for id in uids {
            let key = id.to_string();
            let state = r.recording(id).map_err(storage)?;
            db.execute("DELETE FROM m_fts WHERE uid = ?1", [&key])
                .map_err(storage)?;
            let Some(s) = state.filter(|s| !s.is_purged()) else {
                db.execute("DELETE FROM m_recordings WHERE uid = ?1", [&key])
                    .map_err(storage)?;
                Self::drop_local(r, &key)?;
                continue;
            };
            let shown = s.shown_transcript().map(|(_, t)| t);
            let tags = join_tags(s.tags());
            let excerpt = shown.map(|t| t.text.trim().chars().take(240).collect::<String>());
            db.execute(
                "INSERT INTO m_recordings
                   (uid, kind, started_ms, duration_ms, title, project, tags, deleted,
                    transcript_model, has_summary, conflicts, excerpt, origin)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(uid) DO UPDATE SET
                   kind = excluded.kind, started_ms = excluded.started_ms,
                   duration_ms = excluded.duration_ms, title = excluded.title,
                   project = excluded.project, tags = excluded.tags,
                   deleted = excluded.deleted, transcript_model = excluded.transcript_model,
                   has_summary = excluded.has_summary, conflicts = excluded.conflicts,
                   excerpt = excluded.excerpt, origin = excluded.origin",
                params![
                    key,
                    s.created.as_ref().map(|c| kind_str(c.kind)),
                    s.created.as_ref().map_or(0, |c| c.started_ms as i64),
                    s.created.as_ref().map_or(0, |c| c.duration_ms as i64),
                    s.title(),
                    s.project(),
                    tags,
                    s.is_deleted(),
                    shown.map(|t| t.model.as_str()),
                    s.latest_summary().is_some(),
                    s.notes.conflicts().len() as i64,
                    excerpt,
                    s.created.as_ref().map(|c| c.hlc.device.to_string()),
                ],
            )
            .map_err(storage)?;
            let tag_text: Vec<&str> = s.tags().collect();
            db.execute(
                "INSERT INTO m_fts (uid, title, notes, transcript, tags, project)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    key,
                    s.title().unwrap_or(""),
                    s.notes().unwrap_or(""),
                    shown.map_or("", |t| t.text.as_str()),
                    tag_text.join(" "),
                    s.project().unwrap_or(""),
                ],
            )
            .map_err(storage)?;
            if s.latest_summary().is_some() {
                db.execute(
                    "UPDATE m_queue SET stage = 'summarized', updated_ms = ?2
                     WHERE recording = ?1 AND stage = 'transcribed'",
                    params![key, now_ms() as i64],
                )
                .map_err(storage)?;
            }
        }
        Ok(())
    }

    /// A purged recording leaves nothing behind on the phone, except audio
    /// that another recording still names (the same file in two): that
    /// goes over to it.
    fn drop_local(r: &Replica<SqliteStore>, key: &str) -> Result<(), MobileError> {
        let db = conn(r);
        let mut st = db
            .prepare("SELECT hash, path FROM m_audio WHERE recording = ?1")
            .map_err(storage)?;
        let files: Vec<(String, Option<String>)> = st
            .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(storage)?
            .filter_map(Result::ok)
            .collect();
        for (hash, path) in files {
            let users = match BlobHash::parse(&hash) {
                Ok(h) => r.blob_users(&h).map_err(storage)?,
                Err(_) => Vec::new(),
            };
            let heir = users.iter().find_map(|u| {
                let s = r.recording(*u).ok().flatten()?;
                let track = s
                    .tracks
                    .iter()
                    .find(|(_, t)| t.blob.hash.to_string() == hash)
                    .map(|(t, _)| *t)?;
                Some((*u, track))
            });
            match heir {
                Some((rec, track)) => {
                    db.execute(
                        "UPDATE m_audio SET recording = ?2, track = ?3 WHERE hash = ?1",
                        params![hash, rec.to_string(), track.to_string()],
                    )
                    .map_err(storage)?;
                }
                None => {
                    if let Some(p) = path {
                        let root = store::data_root(db);
                        let _ =
                            std::fs::remove_file(store::audio_path_from_db(root.as_deref(), &p));
                    }
                    db.execute("DELETE FROM m_audio WHERE hash = ?1", [&hash])
                        .map_err(storage)?;
                }
            }
        }
        db.execute("DELETE FROM m_queue WHERE recording = ?1", [key])
            .map_err(storage)?;
        Ok(())
    }

    /// Records a local op and refreshes the index.
    pub(crate) fn record(
        &self,
        recording: Uid,
        body: OpBody,
    ) -> Result<nurvoice_proto::sync::Op, MobileError> {
        let mut r = self.lock();
        Self::writable(&r, recording)?;
        let op = r.record(recording, body, now_ms()).map_err(storage)?;
        Self::refresh(&r, [recording])?;
        Ok(op)
    }

    /// The state of a recording that takes changes. A purged one takes none,
    /// and neither does the id a recording had before it was shared or kept
    /// back.
    pub(crate) fn writable(r: &Replica<SqliteStore>, recording: Uid) -> Result<RecordingState, MobileError> {
        r.recording(recording)
            .map_err(storage)?
            .filter(|s| !s.is_purged())
            .ok_or_else(|| MobileError::NotFound {
                message: format!("recording {recording}"),
            })
    }

    pub(crate) fn summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecordingSummary> {
        let kind: Option<String> = row.get("kind")?;
        let tags: String = row.get("tags")?;
        let stage: Option<String> = row.get("stage")?;
        let id: String = row.get("uid")?;
        Ok(RecordingSummary {
            share: crate::swarm::RecordingShare {
                recording: id.clone(),
                override_shared: row.get("share")?,
                origin: row.get("origin")?,
                ..Default::default()
            },
            id,
            kind: kind.as_deref().and_then(parse_kind),
            started_ms: row.get::<_, i64>("started_ms")? as u64,
            duration_ms: row.get::<_, i64>("duration_ms")? as u64,
            title: row.get("title")?,
            project: row.get("project")?,
            tags: split_tags(&tags),
            deleted: row.get("deleted")?,
            transcript_model: row.get("transcript_model")?,
            has_summary: row.get("has_summary")?,
            conflicts: row.get::<_, i64>("conflicts")? as u32,
            excerpt: row.get("excerpt")?,
            audio_on_device: row.get::<_, i64>("audio")? > 0,
            queue_stage: stage.as_deref().map(queue::parse_stage),
        })
    }

    pub(crate) const SUMMARY_SELECT: &'static str = "SELECT r.*,
            (SELECT count(*) FROM m_audio a WHERE a.recording = r.uid AND a.path IS NOT NULL) AS audio,
            (SELECT q.stage FROM m_queue q WHERE q.recording = r.uid
              ORDER BY q.id DESC LIMIT 1) AS stage
         FROM m_recordings r";

    pub(crate) fn summary_of(
        r: &Replica<SqliteStore>,
        id: &str,
    ) -> Result<Option<RecordingSummary>, MobileError> {
        let mut row = conn(r)
            .query_row(
                &format!("{} WHERE r.uid = ?1", Self::SUMMARY_SELECT),
                [id],
                Self::summary_row,
            )
            .optional()
            .map_err(storage)?;
        if let Some(s) = &mut row {
            Self::complete_share(r, s, &mut None);
        }
        Ok(row)
    }

    // --- connection ------------------------------------------------------------

    /// A selector for a target: with the iroh endpoint if one is bound,
    /// else (iroh on, the target has an iroh address) one that binds it
    /// only when the iroh candidate's turn comes. At home or on the VPN the
    /// phone then never binds iroh and pays none of its idle cost.
    async fn selector_for(&self, wants_iroh: bool) -> Result<Selector, MobileError> {
        let cfg = self.config();
        if !wants_iroh || !cfg.iroh_enabled {
            return Ok(Selector::new(Client::new(None)));
        }
        if let Some(p) = self.p2p.lock().await.as_ref() {
            return Ok(Selector::new(Client::new(Some(p.clone()))));
        }
        let mut pc = P2pConfig::new(self.iroh_secret()?);
        let relays =
            RelayPolicy::parse_urls(cfg.relay_urls.iter().map(String::as_str)).map_err(invalid)?;
        pc.relays = RelayPolicy::with_primary(relays);
        let slot = self.p2p.clone();
        let bind: IrohBind = Arc::new(move || {
            let (slot, pc) = (slot.clone(), pc.clone());
            Box::pin(async move {
                let mut slot = slot.lock().await;
                if let Some(p) = slot.as_ref() {
                    return Ok(p.clone());
                }
                let p = P2p::bind(pc).await?;
                *slot = Some(p.clone());
                Ok(p)
            })
        });
        Ok(Selector::new(Client::new(None)).with_iroh_bind(bind))
    }

    /// The relays for a ticket that names none.
    fn default_relays(&self) -> Result<Vec<nurvoice_net::iroh::RelayUrl>, MobileError> {
        let cfg = self.config();
        let defaults =
            RelayPolicy::parse_urls(cfg.relay_urls.iter().map(String::as_str)).map_err(invalid)?;
        Ok(if defaults.is_empty() {
            nurvoice_net::relay::n0_relays()
        } else {
            defaults
        })
    }

    /// Trades the ticket's one-time code for this device's token at the
    /// node, over the first way that reaches it.
    async fn redeem_code(
        &self,
        t: &PairingTicket,
        code: &str,
        lan: &[LanService],
    ) -> Result<(String, Option<bool>, Option<nurvoice_proto::devices::DeviceRecord>), MobileError> {
        let target = NodeTarget::from_ticket(t, &self.default_relays()?).map_err(invalid)?;
        let selector = self.selector_for(target.iroh.is_some()).await?;
        let found: Vec<_> = lan.iter().filter_map(net::found).collect();
        // the same attempt each time this phone redeems this code: a code
        // whose answer got lost is recovered by scanning it again
        let secret = self.iroh_secret()?;
        let mut b = b"nurvoice pairing attempt\0".to_vec();
        b.extend_from_slice(&secret.to_bytes());
        b.extend_from_slice(code.trim().as_bytes());
        let attempt = BlobHash::of(&b).to_string();
        // A key that cannot be read must not look like a client that has no
        // device proof.
        let key = nurvoice_net::keys::signing_key(&secret);
        let proof = nurvoice_proto::devices::RedeemProof::sign(&key, self.lock().device(), t.device, code);
        let redeemed = selector.redeem_as_proved(&target, code, &attempt, proof.clone(), &found).await;
        match redeemed {
            Ok(r) => {
                let issuer = match r.issuer {
                    Some(issuer) if r.own == Some(true) => {
                        if !issuer.verify(t.device, &proof) { return Err(invalid("invalid issuer proof")); }
                        Some(issuer.record)
                    }
                    _ => None,
                };
                Ok((r.token, r.own, issuer))
            }
            Err(RedeemError::Rejected(m)) => {
                log::info!("pairing code turned down: {m}");
                Err(MobileError::CodeRejected { renew: self.may_be_removed()? })
            }
            Err(RedeemError::Unreachable(u)) => Err(MobileError::Unreachable {
                reason: block_for_cause(u.cause),
                message: u.cause.to_string(),
                attempts: u.attempts.iter().map(net::attempt_text).collect(),
            }),
        }
    }

    /// Pairs from a scanned code: redeems its one-time code (a ticket with
    /// a token keeps that), then stores the node and makes it active.
    async fn pair_inner(&self, code: &str, lan: &[LanService]) -> Result<PairedNode, MobileError> {
        let mut t = pairing::parse(code).map_err(invalid)?;
        let (mut claim, mut issuer) = (None, None);
        if let Some(c) = t.pairing_code.take() {
            Self::check_ticket(&self.lock(), &t)?;
            (t.token, claim, issuer) = self.redeem_code(&t, &c, lan).await?;
        }
        self.keep_pairing(&t, claim, issuer.as_ref())?;
        if claim.is_none() {
            // a token that came with the ticket does not say whose node this is:
            // ask once, now that the node is there
            self.learn_own(t.device.to_string(), lan.to_vec()).await;
        }
        // the answer carries what the node claims; whose machine it is, is
        // for the user to say ([`NurVoiceCore::set_node_own`])
        self.paired_nodes()?
            .into_iter()
            .find(|n| n.device == t.device.to_string())
            .ok_or_else(|| invalid("the pairing was not kept"))
    }

    /// The app's bridge reply key; an error while the secret store cannot
    /// be read (the phone was not unlocked since it started).
    pub(crate) fn reply(&self) -> Result<&KeyPair, MobileError> {
        if let Some(k) = self.reply.get() {
            return Ok(k);
        }
        let key = load_reply_key(&*self.secrets, &self.reply_file)?;
        Ok(self.reply.get_or_init(|| key))
    }

    fn check_ticket(r: &Replica<SqliteStore>, t: &PairingTicket) -> Result<(), MobileError> {
        crate::devices::checked_list(r)?.check_pairing(r.device(), t.device, t.issuer_key()).map_err(invalid)?;
        // A code for a device that is paired already may renew its token and
        // addresses, but not swap its keys: whoever knows the device id (it
        // is announced in the home network) could otherwise put a node of
        // their own in its place with one scanned code or opened link.
        let known: Option<String> = conn(r)
            .query_row(
                "SELECT ticket FROM m_nodes WHERE device = ?1",
                [t.device.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        if let Some(old) = known.and_then(|k| pairing::parse_stored(&k).ok())
            && !pairing::same_keys(&old, t)
        {
            return Err(invalid(
                "this PC is paired already, with other keys than this code has; unpair it first",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn store_pairing(&self, t: &PairingTicket, claim: Option<bool>) -> Result<PairedNode, MobileError> {
        self.keep_pairing(t, claim, None)
    }

    fn keep_pairing(&self, t: &PairingTicket, claim: Option<bool>, issuer: Option<&nurvoice_proto::devices::DeviceRecord>) -> Result<PairedNode, MobileError> {
        let now = now_ms();
        let r = self.lock();
        Self::check_ticket(&r, t)?;
        // Only noted here until the user says the node is their own; it does
        // not enter the replicated list before.
        let json = issuer.map(serde_json::to_string).transpose().map_err(storage)?;
        store::kv_set(conn(&r), &format!("pair_issuer:{}", t.device), json.as_deref()).map_err(storage)?;
        self.secrets
            .set(secrets::token_key(&t.device), t.token.as_bytes().to_vec())?;
        self.token_cache()
            .insert(t.device.to_string(), t.token.clone());
        let db = conn(&r);
        db.execute(
            "INSERT INTO m_nodes (device, ticket, paired_ms, claims_own) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(device) DO UPDATE SET ticket = excluded.ticket,
                 paired_ms = excluded.paired_ms, claims_own = coalesce(excluded.claims_own, claims_own)",
            params![t.device.to_string(), pairing::stored_form(t), now as i64, claim],
        )
        .map_err(storage)?;
        // only an own PC is the active node: a new pairing is not asked about
        // yet, and `set_node_own(true)` gives it the place
        let flags = Self::flags_in(&r, &t.device.to_string());
        let mut takes = false;
        if flags.own == Some(true) { self.accept_pending(&r, &t.device.to_string())?; }
        if flags.own == Some(true) && Self::takes_active_place(&r, t)? {
            store::kv_set(conn(&r), KV_ACTIVE, Some(&t.device.to_string())).map_err(storage)?;
            takes = true;
        }
        let active = Self::active_device_in(&r).as_deref() == Some(&t.device.to_string());
        drop(r);
        if takes {
            self.forget_route();
        }
        Ok(pairing::view(t, now, active, flags))
    }

    /// Whether the own node `t` takes the active place: nothing is active,
    /// or the active node has no archive and `t` has one.
    pub(crate) fn takes_active_place(r: &Replica<SqliteStore>, t: &PairingTicket) -> Result<bool, MobileError> {
        let collects = |t: &PairingTicket| t.roles.contains(nurvoice_proto::api::Roles::COLLECTION);
        Ok(match Self::stored_ticket_in(r)? {
            None => true,
            Some((a, _)) => a.device == t.device || (!collects(&a) && collects(t)),
        })
    }

    /// The home network addresses of the active node that worked before in
    /// one of the networks this phone is in now, as a Bonjour result: tried
    /// at once even when the browse found nothing (permission still
    /// pending, a browse cut short in the background).
    fn remembered_lan(&self, device: DeviceId) -> Option<LanService> {
        let nets = nurvoice_net::discovery::local_nets();
        let r = self.lock();
        let map = home_lan_in(conn(&r), device);
        let addrs: Vec<String> = nets
            .iter()
            .filter_map(|n| map.get(&n.key()).cloned())
            .collect();
        (!addrs.is_empty()).then(|| LanService {
            device: device.to_string(),
            fingerprint_short: None,
            addrs,
            roles: String::new(),
            proto: 0,
            instance: String::new(),
        })
    }

    /// Keeps a home network address that worked, under the phone's network
    /// it lies in (`10.42.0.0/24`), so the next start in that network tries
    /// it first.
    fn remember_lan(&self, device: DeviceId, route: &nurvoice_net::client::Route) {
        let nurvoice_net::client::Route::Tcp(t) = route else {
            return;
        };
        let host = t.host.trim_start_matches('[').trim_end_matches(']');
        let Ok(ip) = host.parse::<std::net::IpAddr>() else {
            return;
        };
        let Some(net) = nurvoice_net::discovery::local_nets()
            .into_iter()
            .find(|n| n.contains(ip))
        else {
            return;
        };
        let addr = std::net::SocketAddr::new(ip, t.port).to_string();
        let r = self.lock();
        let mut map = home_lan_in(conn(&r), device);
        if map.get(&net.key()) == Some(&addr) {
            return;
        }
        map.insert(net.key(), addr);
        // a handful of networks (home, office, parents) is plenty
        while map.len() > 8 {
            let Some(k) = map.keys().next().cloned() else {
                break;
            };
            map.remove(&k);
        }
        if let Ok(text) = serde_json::to_string(&map) {
            let _ = store::kv_set(conn(&r), &home_lan_key(device), Some(&text));
        }
    }

    pub(crate) async fn select_route(&self, lan: Vec<LanService>) -> Result<Link, MobileError> {
        let ticket = self.active_ticket()?;
        self.select_route_to(ticket, lan).await
    }

    /// Whether `device` is the node the app syncs with.
    pub(crate) fn is_active(&self, device: DeviceId) -> bool {
        self.is_active_in(&self.lock(), device)
    }

    pub(crate) fn is_active_in(&self, r: &Replica<SqliteStore>, device: DeviceId) -> bool {
        Self::active_device_in(r).as_deref() == Some(&device.to_string())
    }

    /// Finds the way to the node `ticket` names. The way is kept as that
    /// node's link; for the active node it is also the route the rest of
    /// the core uses and its failure marks the open uploads.
    pub(crate) async fn select_route_to(
        &self,
        ticket: PairingTicket,
        lan: Vec<LanService>,
    ) -> Result<Link, MobileError> {
        let active = self.is_active(ticket.device);
        let target = NodeTarget::from_ticket(&ticket, &self.default_relays()?).map_err(invalid)?;
        let selector = self.selector_for(target.iroh.is_some()).await?;
        let lan = if lan.is_empty() {
            self.lan_seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            *self.lan_seen.lock().unwrap_or_else(|e| e.into_inner()) = lan.clone();
            lan
        };
        let mut found: Vec<_> = lan.iter().filter_map(net::found).collect();
        if let Some(known) = self
            .remembered_lan(ticket.device)
            .as_ref()
            .and_then(net::found)
        {
            found.push(known);
        }
        let key = ticket.device.to_string();
        match selector.select(&target, &found).await {
            Ok(sel) => {
                if sel.kind == nurvoice_net::route::PathKind::Lan {
                    self.remember_lan(ticket.device, &sel.route);
                }
                let link = Link {
                    client: sel.client.clone(),
                    route: sel.route.clone(),
                    target,
                    info: net::route_info(&sel, now_ms()),
                };
                // it answered: no earlier failure counts against it
                crate::place::with_stats(&self.lock(), |s| s.nodes.entry(key.clone()).or_default().ok_ms = now_ms());
                if !active {
                    self.others
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(key, link.clone());
                    self.cancel_recalled(&link).await;
                    return Ok(link);
                }
                *self.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(link.clone());
                if let Some(base) = &link.info.base_url {
                    *self.last_direct.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((base.clone(), link.info.pinned_sha256.clone()));
                }
                *self.last_block.lock().unwrap_or_else(|e| e.into_inner()) =
                    (link.info.base_url.is_none()).then_some(BlockReason::ForegroundOnly);
                self.update_route_blocks(Some(&link.info), None)?;
                self.cancel_recalled(&link).await;
                Ok(link)
            }
            Err(u) => {
                let reason = block_for_cause(u.cause);
                let err = MobileError::Unreachable {
                    reason,
                    message: u.cause.to_string(),
                    attempts: u.attempts.iter().map(net::attempt_text).collect(),
                };
                if !active {
                    self.others
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&key);
                    return Err(err);
                }
                *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *self.last_block.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                self.update_route_blocks(None, Some(reason))?;
                Err(err)
            }
        }
    }

    /// The way to `device` as it stands: the active link or a kept one.
    pub(crate) fn link_of(&self, device: &str) -> Option<Link> {
        let r = self.lock();
        self.link_of_in(&r, device)
    }

    /// [`Self::link_of`] for a caller that holds the database already.
    pub(crate) fn link_of_in(&self, r: &Replica<SqliteStore>, device: &str) -> Option<Link> {
        let active = Self::active_device_in(r);
        if active.as_deref() == Some(device) {
            return self.link.lock().unwrap_or_else(|e| e.into_inner()).clone();
        }
        self.others
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(device)
            .cloned()
    }

    fn is_active_str(&self, device: &str) -> bool {
        Self::active_device_in(&self.lock()).as_deref() == Some(device)
    }

    /// The way to `device`, found now when none is kept.
    pub(crate) async fn link_to(&self, device: &str) -> Result<Link, MobileError> {
        if let Some(l) = self.link_of(device) {
            return Ok(l);
        }
        let ticket = {
            let r = self.lock();
            self.ticket_for_in(&r, device)?
        }
        .ok_or(MobileError::NotPaired)?;
        self.select_route_to(ticket, Vec::new()).await
    }

    /// A kept way to `device` is no good any more.
    pub(crate) fn drop_link(&self, device: &str) {
        if self.is_active_str(device) {
            *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        self.others.lock().unwrap_or_else(|e| e.into_inner()).remove(device);
    }

    /// Marks open uploads with the route's state: the cause when the node
    /// cannot be reached, nothing when a way works.
    fn update_route_blocks(
        &self,
        info: Option<&RouteInfo>,
        reason: Option<BlockReason>,
    ) -> Result<(), MobileError> {
        let r = self.lock();
        let block = match (info, reason) {
            (Some(i), _) if i.busy => Some(BlockReason::NodeBusy),
            (Some(_), _) => None,
            (None, b) => b,
        };
        conn(&r)
            .execute(
                "UPDATE m_queue SET blocked = ?1
                 WHERE stage IN ('recorded', 'uploading', 'waiting', 'transcribing')
                   AND (blocked IS NULL OR blocked IN ('node_offline', 'node_busy',
                        'relay_unreachable', 'no_network', 'not_paired', 'token_invalid',
                        'fingerprint_mismatch', 'wrong_node', 'foreground_only'))",
                [block.map(queue::block_str)],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Another node is active now (paired, chosen, unpaired): nothing of
    /// the old one's way may be used.
    pub(crate) fn forget_route(&self) {
        *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.others.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.last_direct.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.last_block.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The way to the active node. Only an own PC has one: the clipboard,
    /// the push handle, audio fetches and the sync all come through here.
    pub(crate) async fn current_link(&self) -> Result<Link, MobileError> {
        if Self::active_device_in(&self.lock()).is_none() {
            return Err(MobileError::NotPaired);
        }
        let cur = self.link.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match cur {
            Some(l) => Ok(l),
            None => self.select_route(Vec::new()).await,
        }
    }

    async fn sync_inner(&self) -> Result<SyncReport, MobileError> {
        // someone else's machine (or one not asked about yet) has no archive
        // to sync with; it is not even contacted for it
        let nobody_active = {
            let r = self.lock();
            Self::active_device_in(&r).is_none() && !Self::paired_devices(&r).is_empty()
        };
        if nobody_active {
            return Ok(SyncReport::default());
        }
        let link = self.current_link().await?;
        let mut device = self.lock().device();
        // a node that only computes has no archive: nothing to sync with
        let takes_archive = crate::devices::takes_archive_in(&self.lock(), link.target.device);
        let archive = takes_archive
            && (link.info.roles.contains(&Role::Collection) || link.info.roles.contains(&Role::Router));
        let mut report = SyncReport {
            rounds: 0,
            sent_ops: 0,
            received_ops: 0,
            changed_recordings: 0,
            blobs_uploaded: 0,
            blobs_unavailable: 0,
            conflicts: 0,
            rejected: 0,
            conflicting: 0,
            clock_skewed: 0,
            unconfirmed_stubs: 0,
        };
        if !archive {
            return Ok(report);
        }
        let mut changed: BTreeSet<Uid> = BTreeSet::new();
        let mut want: Vec<BlobHash> = Vec::new();
        let mut snapshots = Vec::new();
        // asked again for every message: a rule may arrive in between
        let ways = |r: &Replica<SqliteStore>| {
            (crate::devices::may_give_to(r, link.target.device), crate::devices::own_rules(r).1)
        };
        while report.rounds < MAX_ROUNDS {
            let body = {
                let r = self.lock();
                let have = Self::stored_ticket_in(&r)?.and_then(|(_, h)| h);
                let mut req = r
                    .sync_request(have.as_ref(), Some(ROUND_OPS as usize), Some(ROUND_OPS))
                    .map_err(storage)?;
                req.timelines.clone_from(&snapshots);
                let (give, take) = ways(&r);
                if !give {
                    req.ops.clear();
                    req.timelines.clear();
                }
                if !take {
                    req.limit = Some(0);
                }
                // a restored or copied phone takes a new id while it syncs
                device = req.device;
                report.sent_ops += req.ops.len() as u64;
                serde_json::to_vec(&req).map_err(storage)?
            };
            let sent_ms = now_ms();
            let a = link
                .json(
                    Method::POST,
                    nurvoice_proto::endpoints::SYNC,
                    device,
                    Some(body),
                )
                .await;
            let a = match a {
                Ok(a) => a,
                Err(e) => {
                    *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    return Err(e);
                }
            };
            if !a.ok() {
                return Err(a.error());
            }
            let mut resp: SyncResponse = a.json()?;
            let (give, take) = ways(&self.lock());
            if !take {
                resp.ops.clear();
                resp.more = false;
            }
            if !give {
                resp.want_blobs.clear();
            }
            // No snapshots on uploads, on an unauthenticated first round,
            // or on cache/router links. The proof is scoped to this link.
            let clock = resp.timeline_clock_ms.filter(|_| resp.device == link.target.device
                && link.info.roles.contains(&Role::Collection));
            let midpoint = sent_ms.midpoint(now_ms());
            report.rounds += 1;
            report.received_ops += resp.ops.len() as u64;
            let more = resp.more;
            let server_have = resp.have.clone();
            want = resp.want_blobs.clone();
            let (push, rotated) = {
                let mut r = self.lock();
                let applied = r.absorb(resp, now_ms()).map_err(storage)?;
                if let Some(old) = applied.rotated_from {
                    log::warn!(
                        "sync: the node holds more ops of this phone's id {old} than the phone (restored from a backup or copied); \
                         it stamps under {} from now on",
                        r.device()
                    );
                }
                if applied.has_trouble() {
                    log::warn!(
                        "sync: {} op(s) applied, {} waiting, {} rejected, {} unconfirmed stub(s), {} conflicting, {} clock skewed, {} reissued",
                        applied.applied,
                        applied.waiting,
                        applied.rejected,
                        applied.unconfirmed_stubs,
                        applied.conflicting,
                        applied.clock_skewed,
                        applied.reissued
                    );
                }
                let rotated = applied.rotated_from.is_some();
                report.rejected += applied.rejected;
                report.conflicting += applied.conflicting;
                report.clock_skewed += applied.clock_skewed;
                report.unconfirmed_stubs += applied.unconfirmed_stubs;
                changed.extend(applied.changed.iter().copied());
                Self::refresh(&r, applied.changed)?;
                conn(&r)
                    .execute(
                        "UPDATE m_nodes SET server_have = ?2 WHERE device = ?1",
                        params![
                            link.target.device.to_string(),
                            serde_json::to_string(&server_have).map_err(storage)?
                        ],
                    )
                    .map_err(storage)?;
                store::kv_set(
                    conn(&r),
                    KV_WANT,
                    Some(&serde_json::to_string(&want).map_err(storage)?),
                )
                .map_err(storage)?;
                (give && r.needs_push(&server_have).map_err(storage)?, rotated)
            };
            if clock.is_some() && !snapshots.is_empty() {
                crate::timeline::sent(conn(&self.lock()), link.target.device, &snapshots);
            }
            snapshots.clear();
            if !more && !push && !rotated {
                if let Some(ms) = clock.filter(|_| give) {
                    let offset = (ms as i64).saturating_sub(midpoint as i64);
                    snapshots = crate::timeline::outgoing(conn(&self.lock()), link.target.device, offset).unwrap_or_default();
                }
                if snapshots.is_empty() { break; }
            }
        }
        report.changed_recordings = changed.len() as u32;

        let (rules, files) = {
            let r = self.lock();
            let rules = Self::rules_in(&r);
            let files: Vec<(BlobHash, Option<(PathBuf, u64)>)> = want
                .iter()
                .map(|h| {
                    let f = Self::audio_file_in(&r, &h.to_string())
                        .and_then(|p| std::fs::metadata(&p).ok().map(|m| (p, m.len())));
                    (*h, f)
                })
                .collect();
            (rules, files)
        };
        let cond = self
            .conditions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if rules.sync_audio && takes_archive && link.info.roles.contains(&Role::Collection) {
            for (hash, file) in files {
                let Some((path, size)) = file else {
                    report.blobs_unavailable += 1;
                    continue;
                };
                // Wi-Fi only, the cellular limit, Low Power Mode: as for the
                // background pieces; the node asks again with the next sync
                if let Some(c) = &cond
                    && crate::queue::rule_block(&crate::queue::blob_probe(size), &rules, c)
                        // the sync just reached the node: there is a network
                        .is_some_and(|b| b != BlockReason::NoNetwork)
                {
                    continue;
                }
                {
                    let r = self.lock();
                    if !ways(&r).0 || !r.blob_shared(&hash).map_err(storage)? {
                        continue;
                    }
                }
                let got = link.upload_blob(device, &hash, path, size).await?;
                Self::note_blob_sent(&self.lock(), &hash, got)?;
                if got >= size {
                    report.blobs_uploaded += 1;
                }
            }
        }
        report.conflicts = self.conflicts()?.len() as u32;
        // results that came by sync close their queue items
        Self::settle_from_archive(&self.lock())?;
        Ok(report)
    }

    fn transcript_view(
        id: Uid,
        t: &nurvoice_sync::state::Transcript,
        s: &RecordingState,
        place: Option<String>,
    ) -> TranscriptView {
        TranscriptView {
            place,
            id: id.to_string(),
            model: t.model.clone(),
            preview: t.model == PREVIEW_MODEL,
            language: t.language.clone(),
            text: t.text.clone(),
            segments: t
                .segments
                .iter()
                .map(|g| SegmentView {
                    start_ms: g.start_ms,
                    end_ms: g.end_ms,
                    text: g.text.clone(),
                    speaker: g.speaker,
                    speaker_name: g
                        .speaker
                        .and_then(|n| s.speaker_name(n).map(str::to_string)),
                })
                .collect(),
        }
    }

    fn note_versions(s: &RecordingState) -> Vec<NoteVersion> {
        s.notes
            .conflicts()
            .into_iter()
            .map(|(h, text)| NoteVersion {
                stamp: stamp_text(&h),
                device: h.device.to_string(),
                at_ms: h.ms,
                text: text.to_string(),
            })
            .collect()
    }
}

pub(crate) fn kind_str(k: RecordingKind) -> &'static str {
    match k {
        RecordingKind::Memo => "memo",
        RecordingKind::Note => "note",
        RecordingKind::Meeting => "meeting",
    }
}

pub(crate) fn parse_kind(s: &str) -> Option<RecordingKind> {
    match s {
        "memo" => Some(RecordingKind::Memo),
        "note" => Some(RecordingKind::Note),
        "meeting" => Some(RecordingKind::Meeting),
        _ => None,
    }
}

/// The upload rules as stored in `m_kv`.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct RulesJson {
    wifi_only: bool,
    cellular_max_bytes: u64,
    pause_in_low_power: bool,
    sync_audio: bool,
}

impl From<RulesJson> for UploadRules {
    fn from(r: RulesJson) -> Self {
        UploadRules {
            wifi_only: r.wifi_only,
            cellular_max_bytes: r.cellular_max_bytes,
            pause_in_low_power: r.pause_in_low_power,
            sync_audio: r.sync_audio,
        }
    }
}

impl From<&UploadRules> for RulesJson {
    fn from(r: &UploadRules) -> Self {
        RulesJson {
            wifi_only: r.wifi_only,
            cellular_max_bytes: r.cellular_max_bytes,
            pause_in_low_power: r.pause_in_low_power,
            sync_audio: r.sync_audio,
        }
    }
}

/// Parses a pairing code without storing anything, for a confirmation
/// screen ("pair with desk?").
#[uniffi::export]
pub fn preview_pairing(code: String) -> Result<PairedNode, MobileError> {
    let t = pairing::parse(&code).map_err(invalid)?;
    Ok(pairing::view(&t, 0, false, pairing::Flags::default()))
}

#[uniffi::export]
impl NurVoiceCore {
    /// Opens (or creates) the archive in `config.data_dir`, with the
    /// secrets (device tokens, iroh key) in `secrets`. What earlier versions
    /// kept in the database and the key file moves there first; if the
    /// store cannot be written, opening fails with `Secrets`.
    #[uniffi::constructor]
    pub fn open_with_secrets(
        config: CoreConfig,
        secrets: Arc<dyn SecretStore>,
    ) -> Result<Arc<Self>, MobileError> {
        let root = PathBuf::from(&config.data_dir);
        let dirs = Dirs {
            audio: root.join(store::AUDIO_DIR),
            staging: root.join(STAGING_DIR),
            root,
        };
        for d in [&dirs.root, &dirs.audio, &dirs.staging] {
            std::fs::create_dir_all(d).map_err(storage)?;
        }
        let mut db = Connection::open(dirs.root.join(DB_FILE)).map_err(storage)?;
        db.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(storage)?;
        db.pragma_update(None, "journal_mode", "WAL")
            .map_err(storage)?;
        store::migrate(&mut db).map_err(storage)?;
        let moved = store::relativize_audio_paths(&db, &dirs.root).map_err(storage)?;
        if moved > 0 {
            log::info!("storage: {moved} audio paths made relative to the data directory");
        }
        let replica = Replica::open(SqliteStore::new(db).map_err(storage)?).map_err(storage)?;
        let reply_file = dirs.root.join(REPLY_KEY_FILE);
        let core = NurVoiceCore {
            dirs,
            cfg: Mutex::new(config),
            db: Mutex::new(replica),
            link: Mutex::new(None),
            others: Mutex::new(HashMap::new()),
            lan_seen: Mutex::new(Vec::new()),
            last_block: Mutex::new(None),
            p2p: Arc::new(tokio::sync::Mutex::new(None)),
            reply: OnceLock::new(),
            reply_file,
            secrets,
            tokens: Mutex::new(HashMap::new()),
            planned: Default::default(),
            last_direct: Mutex::new(None),
            blob_retry: Mutex::new(HashMap::new()),
            conditions: Mutex::new(None),
            watching: Default::default(),
            recalls: tokio::sync::watch::Sender::new(0),
        };
        core.move_secrets()?;
        core.finish_renewal()?;
        core.backfill_origins()?;
        core.load_kept()?;
        Ok(Arc::new(core))
    }

    /// This phone's replica id.
    pub fn device_id(&self) -> String {
        self.lock().device().to_string()
    }

    /// Takes a new replica id for a database the app knows to be restored
    /// from a backup or copied from another device. Ops made under the old id
    /// stay valid; the old id is compared with the nodes' copies on the
    /// next syncs. Answers the new id.
    pub fn rotate_device_id(&self) -> Result<String, MobileError> {
        let id = self.lock().rotate_device().map_err(storage)?;
        Ok(id.to_string())
    }

    pub fn set_connect_url(&self, url: Option<String>) {
        self.cfg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connect_url = url;
    }

    pub fn set_relay_urls(&self, urls: Vec<String>) -> Result<(), MobileError> {
        RelayPolicy::parse_urls(urls.iter().map(String::as_str)).map_err(invalid)?;
        self.cfg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .relay_urls = urls;
        Ok(())
    }

    pub fn set_upload_rules(&self, rules: UploadRules) -> Result<(), MobileError> {
        let r = self.lock();
        let json = serde_json::to_string(&RulesJson::from(&rules)).map_err(storage)?;
        store::kv_set(conn(&r), KV_RULES, Some(&json)).map_err(storage)
    }

    pub fn upload_rules(&self) -> UploadRules {
        Self::rules_in(&self.lock())
    }

    // --- pairing ---------------------------------------------------------------

    /// Pairs with the node of a scanned code and makes it the active one.
    /// The ticket's one-time code is redeemed at the node first, over the
    /// home network (`lan`, the app's Bonjour results), the ticket's URLs
    /// or iroh; the token it brings goes to the secret store. A code that
    /// was used already or has expired fails with `InvalidInput`, a node
    /// out of reach with `Unreachable`; neither stores anything.
    pub async fn pair(
        self: Arc<Self>,
        code: String,
        lan: Vec<LanService>,
    ) -> Result<PairedNode, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move { this.pair_inner(&code, &lan).await })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    pub fn paired_nodes(&self) -> Result<Vec<PairedNode>, MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let active = Self::active_device_in(&r);
        let mut st = db
            .prepare("SELECT device, ticket, paired_ms, own, claims_own, enabled FROM m_nodes ORDER BY paired_ms")
            .map_err(storage)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    pairing::Flags { own: r.get(3)?, claims_own: r.get(4)?, enabled: r.get(5)? },
                ))
            })
            .map_err(storage)?;
        let mut out = Vec::new();
        for row in rows {
            let (device, ticket, at, flags) = row.map_err(storage)?;
            if let Ok(t) = pairing::parse_stored(&ticket) {
                out.push(pairing::view(
                    &t,
                    at as u64,
                    active.as_deref() == Some(&device),
                    flags,
                ));
            }
        }
        Ok(out)
    }

    pub fn set_active_node(&self, device: String) -> Result<(), MobileError> {
        let r = self.lock();
        if !crate::devices::is_own_node(&r, &device) {
            return Err(invalid("only a PC of the user's own syncs"));
        }
        let n: i64 = conn(&r)
            .query_row(
                "SELECT count(*) FROM m_nodes WHERE device = ?1",
                [&device],
                |r| r.get(0),
            )
            .map_err(storage)?;
        if n == 0 {
            return Err(MobileError::NotFound {
                message: format!("node {device}"),
            });
        }
        store::kv_set(conn(&r), KV_ACTIVE, Some(&device)).map_err(storage)?;
        drop(r);
        self.forget_route();
        Ok(())
    }

    /// Forgets a node and its token (the archive stays).
    pub fn unpair(&self, device: String) -> Result<(), MobileError> {
        let r = self.lock();
        self.recall_from(&r, &device)?;
        if let Ok(d) = DeviceId::parse(&device) {
            self.secrets.delete(secrets::token_key(&d))?;
        }
        self.token_cache().remove(&device);
        let db = conn(&r);
        store::kv_set(db, &format!("pair_issuer:{device}"), None).map_err(storage)?;
        db.execute("DELETE FROM m_nodes WHERE device = ?1", [&device])
            .map_err(storage)?;
        if store::kv_get(db, KV_ACTIVE).map_err(storage)?.as_deref() == Some(&device) {
            let rest: Vec<(String, String)> = {
                // only an own PC takes the place: someone else's machine never syncs
                let mut st = db
                    .prepare("SELECT device, ticket FROM m_nodes WHERE own = 1 ORDER BY paired_ms DESC")
                    .map_err(storage)?;
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(storage)?
                    .collect::<Result<_, _>>()
                    .map_err(storage)?
            };
            // the newest node that has an archive, else the newest
            let next = rest
                .iter()
                .find(|(_, t)| {
                    pairing::parse_stored(t)
                        .is_ok_and(|t| t.roles.contains(nurvoice_proto::api::Roles::COLLECTION))
                })
                .or(rest.first())
                .map(|(d, _)| d.clone());
            store::kv_set(db, KV_ACTIVE, next.as_deref()).map_err(storage)?;
        }
        // jobs not sent yet that were placed there are placed again
        db.execute(
            "UPDATE m_queue SET node = NULL WHERE node = ?1 AND stage = 'recorded'",
            [&device],
        )
        .map_err(storage)?;
        crate::place::with_stats(&r, |s| {
            s.nodes.remove(&device);
        });
        drop(r);
        self.forget_route();
        self.swarm_moved();
        Ok(())
    }

    /// The app's bridge reply key (X25519 public, 64 hex).
    pub fn bridge_reply_key(&self) -> String {
        self.reply()
            .map(|k| fingerprint_hex(&k.public()))
            .unwrap_or_default()
    }

    // --- connection ------------------------------------------------------------

    /// Finds the way to the active node: home network (the app's Bonjour
    /// results), then the ticket's URLs, then iroh. On failure the error
    /// carries the reason the queue shows.
    pub async fn connect(self: Arc<Self>, lan: Vec<LanService>) -> Result<RouteInfo, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move {
                let route = this.select_route(lan).await.map(|l| l.info);
                this.swarm_moved();
                route
            })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    /// The way that worked last, if any. For iroh with what iroh says now:
    /// straight between the devices, or through a relay.
    pub fn route(&self) -> Option<RouteInfo> {
        let mut guard = self.link.lock().unwrap_or_else(|e| e.into_inner());
        let link = guard.as_mut()?;
        if let nurvoice_net::client::Route::Iroh(addr) = &link.route
            && let Ok(p2p) = self.p2p.try_lock()
            && let Some(paths) = p2p.as_ref().and_then(|p| p.paths_to(addr.id))
            && let Some(used) = paths.iter().find(|p| p.selected)
        {
            link.info.iroh_direct = Some(!used.is_relay());
        }
        Some(link.info.clone())
    }

    /// The app goes to the background: forget the route and close the iroh
    /// endpoint so nothing keeps waking the phone.
    pub async fn suspend(self: Arc<Self>) {
        *self.link.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.others.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let this = self.clone();
        let _ = runtime()
            .spawn(async move {
                if let Some(p) = this.p2p.lock().await.take() {
                    p.close().await;
                }
            })
            .await;
    }

    /// Exchanges ops with the active node until both sides have everything,
    /// then uploads audio the node asked for (if the rules say so).
    pub async fn sync_now(self: Arc<Self>) -> Result<SyncReport, MobileError> {
        let this = self.clone();
        runtime()
            .spawn(async move {
                let _running = this.sync_runs();
                let node = Self::active_device_in(&this.lock());
                let result = this.sync_inner().await;
                // without a round there is nothing to say about the archive
                if let Some(node) = node.filter(|_| result.as_ref().map_or(true, |r| r.rounds > 0)) {
                    this.note_archive_sync(&node, &result);
                }
                result
            })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    /// Puts `text` on the clipboard of the active node's PC, over whatever
    /// route reaches it. Only a NurVoice desktop daemon does this; a
    /// headless node answers with an error.
    pub async fn send_to_clipboard(self: Arc<Self>, text: String) -> Result<(), MobileError> {
        if text.trim().is_empty() {
            return Err(invalid("no text"));
        }
        let this = self.clone();
        runtime()
            .spawn(async move {
                let link = this.current_link().await?;
                let me = this.lock().device();
                let body = serde_json::to_vec(&ClipboardRequest { text }).map_err(storage)?;
                let a = link
                    .json(
                        Method::POST,
                        nurvoice_proto::endpoints::CLIPBOARD,
                        me,
                        Some(body),
                    )
                    .await?;
                if !a.ok() {
                    return Err(a.error());
                }
                Ok(())
            })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    /// Tells the active node where to push when one of this device's jobs
    /// ends: the handle a NurVoice Connect gateway gave the app (and that
    /// gateway's URL), or nothing to stop the pushes.
    pub async fn set_push_handle(
        self: Arc<Self>,
        handle: Option<String>,
        gateway: Option<String>,
    ) -> Result<(), MobileError> {
        use nurvoice_proto::connect::{PushHandle, PushTarget, PushTargets};
        let targets = PushTargets {
            targets: handle
                .filter(|h| !h.trim().is_empty())
                .map(|h| PushTarget::Connect {
                    handle: PushHandle(h.trim().to_string()),
                    gateway: gateway.filter(|g| !g.trim().is_empty()),
                })
                .into_iter()
                .collect(),
        };
        let this = self.clone();
        runtime()
            .spawn(async move {
                let link = this.current_link().await?;
                let me = this.lock().device();
                let body = serde_json::to_vec(&targets).map_err(storage)?;
                let a = link
                    .json(Method::PUT, nurvoice_proto::endpoints::PUSH, me, Some(body))
                    .await?;
                if !a.ok() {
                    return Err(a.error());
                }
                Ok(())
            })
            .await
            .map_err(|e| MobileError::Network {
                message: e.to_string(),
            })?
    }

    // --- recordings --------------------------------------------------------------

    /// Starts a recording entry (when the first audio piece is safely on
    /// disk). Returns its id.
    pub fn create_recording(
        &self,
        kind: RecordingKind,
        started_ms: u64,
        duration_ms: u64,
        source: Option<String>,
    ) -> Result<String, MobileError> {
        let mut r = self.lock();
        let id = Uid::new();
        // decided before the first op: what is kept never enters the shared log
        let share = crate::devices::own_rules(&r).0;
        r.keep_local(id, !share);
        r.record(id, OpBody::RecordingCreated { kind, started_ms, duration_ms, language: None, source }, now_ms())
            .map_err(storage)?;
        Self::refresh(&r, [id])?;
        crate::timeline::update(conn(&r), &id.to_string(), |t| {
            let start = if kind == RecordingKind::Meeting { Reason::Conversation } else { Reason::Recording };
            t.push(Station::at(start, started_ms));
            t.push(Station::at(Reason::Stopped, started_ms.saturating_add(duration_ms)));
        });
        Ok(id.to_string())
    }

    /// Takes an audio file into the archive: hashes it, moves it into the
    /// core's audio folder (named by hash) and adds it as a track. Pieces
    /// of one recording (after a call interrupted it) are added one by one
    /// with their offset.
    pub fn add_audio(
        &self,
        recording: String,
        path: String,
        mime: String,
        role: TrackRole,
        offset_ms: i64,
    ) -> Result<AudioAdded, MobileError> {
        let rec = uid(&recording)?;
        Self::writable(&self.lock(), rec)?;
        let src = PathBuf::from(&path);
        let (hash, size) = upload::hash_file(&src).map_err(storage)?;
        // asked again, and locked until the track is there: the file is not
        // touched for a recording that went meanwhile
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        let dst = self
            .dirs
            .audio
            .join(format!("{hash}.{}", upload::extension_for(&mime)));
        if src != dst && !dst.exists() {
            if std::fs::rename(&src, &dst).is_err() {
                std::fs::copy(&src, &dst).map_err(storage)?;
                let _ = std::fs::remove_file(&src);
            }
        } else if src != dst {
            let _ = std::fs::remove_file(&src);
        }
        let blob = BlobRef {
            hash,
            size,
            mime: mime.clone(),
        };
        let (track, _) = r
            .add_track(rec, blob, role, offset_ms, now_ms())
            .map_err(storage)?;
        conn(&r)
            .execute(
                "INSERT INTO m_audio (hash, path, size, mime, recording, track, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(hash) DO UPDATE SET path = excluded.path,
                     recording = excluded.recording, track = excluded.track",
                params![
                    hash.to_string(),
                    store::audio_path_to_db(&self.dirs.root, &dst),
                    size as i64,
                    mime,
                    recording,
                    track.to_string(),
                    now_ms() as i64
                ],
            )
            .map_err(storage)?;
        Self::refresh(&r, [rec])?;
        crate::timeline::update(conn(&r), &recording, |t| t.mark(Reason::Saved));
        Ok(AudioAdded {
            track: track.to_string(),
            hash: hash.to_string(),
            size,
            path: dst.to_string_lossy().into_owned(),
        })
    }

    /// Imports a file from the share sheet (voice message, voice memo,
    /// audio, video): a new recording with one imported track, queued for
    /// transcription.
    #[allow(clippy::too_many_arguments)] // one flat call for the share extension
    pub fn import_audio(
        &self,
        path: String,
        mime: String,
        kind: RecordingKind,
        started_ms: u64,
        duration_ms: u64,
        title: Option<String>,
        source: Option<String>,
    ) -> Result<String, MobileError> {
        let id = self.create_recording(kind, started_ms, duration_ms, source)?;
        self.add_audio(id.clone(), path, mime, TrackRole::Imported, 0)?;
        if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
            self.set_title(id.clone(), Some(t))?;
        }
        self.enqueue_transcription(id.clone(), false, None)?;
        Ok(id)
    }

    /// Stores Apple's on-device transcript as its own version with model
    /// `ios-speech`. The node's transcript, added later, is newer and is
    /// shown instead. The check and the write happen under one lock: with
    /// a transcript of the node already there (or the recording in the
    /// trash) nothing is stored and the answer is `None`.
    pub fn add_preview_transcript(
        &self,
        recording: String,
        text: String,
        segments: Vec<TimedSegment>,
        language: Option<String>,
    ) -> Result<Option<String>, MobileError> {
        let rec = uid(&recording)?;
        let mut r = self.lock();
        let s = Self::writable(&r, rec)?;
        if s.is_deleted() || s.transcripts.values().any(|t| t.model != PREVIEW_MODEL) {
            return Ok(None);
        }
        let transcript = Uid::new();
        r.record(
            rec,
            OpBody::TranscriptAdded {
                transcript,
                model: PREVIEW_MODEL.into(),
                language,
                text,
                segments: segments
                    .into_iter()
                    .map(|g| TimedText {
                        start_ms: g.start_ms,
                        end_ms: g.end_ms,
                        text: g.text,
                        speaker: g.speaker,
                        track: None,
                    })
                    .collect(),
                tracks: s.tracks.keys().copied().collect(),
                elapsed_ms: None,
            },
            now_ms(),
        )
        .map_err(storage)?;
        Self::refresh(&r, [rec])?;
        Ok(Some(transcript.to_string()))
    }

    /// A marker set by a tap while recording.
    pub fn add_marker(
        &self,
        recording: String,
        at_ms: u64,
        label: Option<String>,
    ) -> Result<String, MobileError> {
        let rec = uid(&recording)?;
        let marker = Uid::new();
        self.record(
            rec,
            OpBody::MarkerAdded {
                marker,
                at_ms,
                label,
            },
        )?;
        Ok(marker.to_string())
    }

    // --- edits -------------------------------------------------------------------

    pub fn set_title(&self, recording: String, title: Option<String>) -> Result<(), MobileError> {
        self.set(&recording, Field::UserTitle, title)
    }

    /// Edits the notes as seen now; concurrent edits elsewhere stay as
    /// conflict versions.
    pub fn set_notes(&self, recording: String, notes: Option<String>) -> Result<(), MobileError> {
        self.set(&recording, Field::UserNotes, notes)
    }

    /// Sets the notes and closes every conflict version.
    pub fn resolve_notes(
        &self,
        recording: String,
        notes: Option<String>,
    ) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.resolve_notes(rec, notes, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    /// Files a recording into a project; `None` puts it back in the inbox.
    pub fn set_project(
        &self,
        recording: String,
        project: Option<String>,
    ) -> Result<(), MobileError> {
        self.set(&recording, Field::Project, project)
    }

    pub fn set_speaker_name(
        &self,
        recording: String,
        speaker: u32,
        name: Option<String>,
    ) -> Result<(), MobileError> {
        self.set(&recording, Field::SpeakerName(speaker), name)
    }

    /// Pins a transcript version as the shown one (`None`: newest).
    pub fn set_shown_transcript(
        &self,
        recording: String,
        transcript: Option<String>,
    ) -> Result<(), MobileError> {
        if let Some(t) = &transcript {
            uid(t)?;
        }
        self.set(&recording, Field::ShownTranscript, transcript)
    }

    pub fn add_tag(&self, recording: String, tag: String) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let tag = tag.trim().replace(store::TAG_SEP, " ");
        if tag.is_empty() {
            return Err(invalid("empty tag"));
        }
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.add_tag(rec, &tag, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    pub fn remove_tag(&self, recording: String, tag: String) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.remove_tag(rec, &tag, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    /// Moves a recording to the trash (on every device).
    pub fn delete_recording(&self, recording: String) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.delete(rec, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    pub fn restore_recording(&self, recording: String) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.restore(rec, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    /// Removes a recording for good, on every device.
    pub fn purge_recording(&self, recording: String) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.purge(rec, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    // --- reading -----------------------------------------------------------------

    pub fn recordings(&self, filter: ListFilter) -> Result<Vec<RecordingSummary>, MobileError> {
        let r = self.lock();
        let mut sql = format!("{} WHERE r.deleted = ?1", Self::SUMMARY_SELECT);
        let mut args: Vec<rusqlite::types::Value> = vec![(filter.trash as i64).into()];
        if filter.inbox_only {
            sql.push_str(" AND r.project IS NULL");
        }
        if let Some(p) = filter.project {
            args.push(p.into());
            sql.push_str(&format!(" AND r.project = ?{}", args.len()));
        }
        if let Some(t) = filter.tag {
            args.push(format!("%{}{}{}%", store::TAG_SEP, t, store::TAG_SEP).into());
            sql.push_str(&format!(" AND r.tags LIKE ?{}", args.len()));
        }
        if let Some(k) = filter.kind {
            args.push(kind_str(k).to_string().into());
            sql.push_str(&format!(" AND r.kind = ?{}", args.len()));
        }
        let limit = if filter.limit == 0 { 200 } else { filter.limit };
        sql.push_str(&format!(
            " ORDER BY r.started_ms DESC, r.uid DESC LIMIT {limit} OFFSET {}",
            filter.offset
        ));
        let db = conn(&r);
        let mut st = db.prepare(&sql).map_err(storage)?;
        let rows = st
            .query_map(rusqlite::params_from_iter(args), Self::summary_row)
            .map_err(storage)?;
        let mut rows: Vec<RecordingSummary> = rows.collect::<Result<_, _>>().map_err(storage)?;
        let mut names = None;
        for s in &mut rows {
            Self::complete_share(&r, s, &mut names);
        }
        Ok(rows)
    }

    pub fn recording(&self, id: String) -> Result<Option<RecordingDetail>, MobileError> {
        let rec = uid(&id)?;
        let r = self.lock();
        let Some(s) = r.recording(rec).map_err(storage)? else {
            return Ok(None);
        };
        let Some(summary) = Self::summary_of(&r, &id)? else {
            return Ok(None);
        };
        let mut transcripts: Vec<_> = s.transcripts.iter().collect();
        transcripts.sort_by_key(|t| std::cmp::Reverse(t.1.hlc));
        let tracks = s
            .tracks
            .iter()
            .map(|(tid, t)| TrackView {
                id: tid.to_string(),
                hash: t.blob.hash.to_string(),
                size: t.blob.size,
                mime: t.blob.mime.clone(),
                role: t.role,
                offset_ms: t.offset_ms,
                local_path: Self::audio_file_in(&r, &t.blob.hash.to_string())
                    .map(|p| p.to_string_lossy().into_owned()),
            })
            .collect();
        let mut markers: Vec<MarkerView> = s
            .markers
            .iter()
            .map(|(mid, m)| MarkerView {
                id: mid.to_string(),
                at_ms: m.at_ms,
                label: m.label.clone(),
            })
            .collect();
        markers.sort_by_key(|m| m.at_ms);
        let speaker_names = s
            .fields
            .iter()
            .filter_map(|(f, reg)| match (f, &reg.value) {
                (Field::SpeakerName(n), Some(v)) => Some((*n, v.clone())),
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        let keep: i64 = conn(&r)
            .query_row(
                "SELECT coalesce(max(keep), 0) FROM m_audio WHERE recording = ?1",
                [&id],
                |row| row.get(0),
            )
            .map_err(storage)?;
        Ok(Some(RecordingDetail {
            source: s.created.as_ref().and_then(|c| c.source.clone()),
            language: s.created.as_ref().and_then(|c| c.language.clone()),
            notes: s.notes().map(str::to_string),
            note_conflicts: Self::note_versions(&s),
            transcript: s
                .shown_transcript()
                .map(|(tid, t)| Self::transcript_view(tid, t, &s, self.transcript_place(&r, &id, t))),
            transcripts: transcripts
                .into_iter()
                .map(|(tid, t)| Self::transcript_view(*tid, t, &s, self.transcript_place(&r, &id, t)))
                .collect(),
            latest_summary: s.latest_summary().map(|(sid, x)| SummaryView {
                id: sid.to_string(),
                model: x.model.clone(),
                text: x.text.clone(),
                action_items: x.action_items.clone(),
                open_questions: x.open_questions.clone(),
            }),
            markers,
            tracks,
            speaker_names,
            keep_audio: keep != 0,
            summary,
        }))
    }

    /// Offline full-text search over title, notes, shown transcript, tags
    /// and project. Every word counts as a prefix; best matches first.
    pub fn search(
        &self,
        query: String,
        limit: u32,
        include_trash: bool,
    ) -> Result<Vec<SearchHit>, MobileError> {
        let Some(q) = store::fts_query(&query) else {
            return Ok(Vec::new());
        };
        let r = self.lock();
        let db = conn(&r);
        let mut st = db
            .prepare(
                "SELECT uid,
                        snippet(m_fts, -1, '[', ']', '…', 12),
                        highlight(m_fts, 1, '\u{1}', '\u{1}'),
                        highlight(m_fts, 2, '\u{1}', '\u{1}'),
                        highlight(m_fts, 3, '\u{1}', '\u{1}'),
                        highlight(m_fts, 4, '\u{1}', '\u{1}')
                 FROM m_fts WHERE m_fts MATCH ?1 ORDER BY bm25(m_fts, 0, 8, 4, 1, 4, 2)
                 LIMIT ?2",
            )
            .map_err(storage)?;
        let rows: Vec<(String, String, [String; 4])> = st
            .query_map(params![q, (limit.max(1) * 2) as i64], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    [row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?],
                ))
            })
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)?;
        let mut out = Vec::new();
        for (id, snippet, parts) in rows {
            let Some(summary) = Self::summary_of(&r, &id)? else {
                continue;
            };
            if summary.deleted && !include_trash {
                continue;
            }
            let field = ["title", "notes", "transcript", "tags"]
                .iter()
                .zip(parts.iter())
                .find(|(_, p)| p.contains('\u{1}'))
                .map_or("project", |(f, _)| f)
                .to_string();
            out.push(SearchHit {
                recording: summary,
                snippet,
                field,
            });
            if out.len() >= limit.max(1) as usize {
                break;
            }
        }
        Ok(out)
    }

    /// Recordings whose notes were edited on two devices at once: the
    /// shown version and the ones that lost.
    pub fn conflicts(&self) -> Result<Vec<NoteConflict>, MobileError> {
        let r = self.lock();
        let ids: Vec<String> = {
            let db = conn(&r);
            let mut st = db
                .prepare(
                    "SELECT uid FROM m_recordings WHERE conflicts > 0 ORDER BY started_ms DESC",
                )
                .map_err(storage)?;
            st.query_map([], |row| row.get(0))
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(s) = r.recording(uid(&id)?).map_err(storage)? {
                out.push(NoteConflict {
                    recording: id,
                    title: s.title().map(str::to_string),
                    shown: s.notes().map(str::to_string),
                    versions: Self::note_versions(&s),
                });
            }
        }
        Ok(out)
    }

    /// Per device the newest op this phone has (for a sync details view).
    pub fn version_vector(&self) -> Result<HashMap<String, u64>, MobileError> {
        Ok(self
            .lock()
            .version_vector()
            .map_err(storage)?
            .0
            .into_iter()
            .map(|(d, s)| (d.to_string(), s))
            .collect())
    }

    /// Projects in use, for the inbox sorting sheet.
    pub fn projects(&self) -> Result<Vec<String>, MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let mut st = db
            .prepare(
                "SELECT DISTINCT project FROM m_recordings WHERE project IS NOT NULL
                 AND deleted = 0 ORDER BY project",
            )
            .map_err(storage)?;
        st.query_map([], |row| row.get(0))
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)
    }

    // --- audio and storage -------------------------------------------------------

    /// Marks a recording's audio as "keep on this device" (never freed).
    pub fn set_keep_audio(&self, recording: String, keep: bool) -> Result<(), MobileError> {
        let rec = uid(&recording)?;
        let r = self.lock();
        Self::writable(&r, rec)?;
        conn(&r)
            .execute(
                "UPDATE m_audio SET keep = ?2 WHERE recording = ?1",
                params![recording, keep],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn storage_overview(&self) -> Result<StorageOverview, MobileError> {
        let r = self.lock();
        let db = conn(&r);
        let one = |sql: &str| -> Result<(i64, i64), MobileError> {
            db.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(storage)
        };
        let (audio_files, audio_bytes) =
            one("SELECT count(*), coalesce(sum(size), 0) FROM m_audio WHERE path IS NOT NULL")?;
        let (_, only_here) = one("SELECT count(*), coalesce(sum(size), 0) FROM m_audio
             WHERE path IS NOT NULL AND on_node = 0")?;
        let (freeable_files, freeable_bytes) = one(&format!(
            "SELECT count(*), coalesce(sum(size), 0) FROM ({})",
            FREEABLE_SQL
        ))?;
        let (recordings, trash) =
            one("SELECT count(*), coalesce(sum(deleted), 0) FROM m_recordings")?;
        let db_file = self.dirs.root.join(DB_FILE);
        let database_bytes = [db_file.clone(), db_file.with_extension("db-wal")]
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();
        Ok(StorageOverview {
            database_bytes,
            audio_bytes: audio_bytes as u64,
            audio_files: audio_files as u32,
            freeable_bytes: freeable_bytes as u64,
            freeable_files: freeable_files as u32,
            staging_bytes: dir_size(&self.dirs.staging),
            recordings: (recordings - trash) as u32,
            recordings_in_trash: trash as u32,
            only_here_bytes: only_here as u64,
        })
    }

    /// "Free up space": removes audio files from this phone that are safe
    /// elsewhere (on a node), transcribed, not marked "keep", and older than
    /// the policy's days. The recordings stay; their audio is "not on this
    /// device" and can be fetched again.
    pub fn free_space(&self, policy: RetentionPolicy) -> Result<FreedSpace, MobileError> {
        let cutoff = now_ms().saturating_sub(policy.keep_days as u64 * 86_400_000) as i64;
        let mut r = self.lock();
        if !crate::devices::own_rules(&r).1 {
            // it could not be fetched again
            return Ok(FreedSpace { files: 0, bytes: 0 });
        }
        let rows: Vec<(String, String, i64)> = {
            let db = conn(&r);
            let mut st = db
                .prepare(&format!(
                    "SELECT hash, path, size FROM ({FREEABLE_SQL}) WHERE created_ms <= ?1
                     ORDER BY created_ms"
                ))
                .map_err(storage)?;
            st.query_map([cutoff], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)?
        };
        let mut freed = FreedSpace { files: 0, bytes: 0 };
        for (hash, path, size) in rows {
            if policy.target_bytes > 0 && freed.bytes >= policy.target_bytes {
                break;
            }
            match std::fs::remove_file(store::audio_path_from_db(Some(&self.dirs.root), &path)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(storage(e)),
            }
            let h = BlobHash::parse(&hash).map_err(storage)?;
            r.blob_evicted(&h).map_err(storage)?;
            conn(&r)
                .execute("UPDATE m_audio SET path = NULL WHERE hash = ?1", [&hash])
                .map_err(storage)?;
            freed.files += 1;
            freed.bytes += size as u64;
        }
        Ok(freed)
    }

    /// Takes a downloaded audio file (a PC recording heard on the go, or
    /// audio fetched back) into the archive after checking its hash.
    pub fn adopt_audio(&self, hash: String, path: String) -> Result<String, MobileError> {
        let want = BlobHash::parse(&hash).map_err(invalid)?;
        self.adopt_blob(want, Path::new(&path))
            .map(|p| p.to_string_lossy().into_owned())
    }
}

impl NurVoiceCore {
    /// The iroh paths of the current route as iroh reports them, while its
    /// connection is open; `None` when the route is not iroh or the
    /// connection lingered out. For Rust callers (diagnostics, tests); the
    /// app sees only [`RouteInfo`].
    pub async fn iroh_paths(&self) -> Option<Vec<nurvoice_net::p2p::PathSeen>> {
        let id = match self
            .link
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?
            .route
        {
            nurvoice_net::client::Route::Iroh(ref addr) => addr.id,
            nurvoice_net::client::Route::Tcp(_) => return None,
        };
        self.p2p.lock().await.as_ref()?.paths_to(id)
    }

    fn set(&self, recording: &str, field: Field, value: Option<String>) -> Result<(), MobileError> {
        let rec = uid(recording)?;
        let value = value.filter(|v| !v.is_empty());
        let mut r = self.lock();
        Self::writable(&r, rec)?;
        r.set_field(rec, field, value, now_ms()).map_err(storage)?;
        Self::refresh(&r, [rec])
    }

    /// The recording and track whose audio is `want`, with its size and
    /// media type.
    pub(crate) fn track_of(
        r: &Replica<SqliteStore>,
        want: &BlobHash,
    ) -> Result<Option<(Uid, Uid, BlobRef)>, MobileError> {
        for id in r.recordings().map_err(storage)? {
            if let Some(s) = r.recording(id).map_err(storage)?
                && let Some((tid, t)) = s.tracks.iter().find(|(_, t)| t.blob.hash == *want)
            {
                return Ok(Some((id, *tid, t.blob.clone())));
            }
        }
        Ok(None)
    }

    pub(crate) fn adopt_blob(&self, want: BlobHash, src: &Path) -> Result<PathBuf, MobileError> {
        let (got, size) = upload::hash_file(src).map_err(storage)?;
        if got != want {
            let _ = std::fs::remove_file(src);
            return Err(invalid(format!(
                "downloaded audio has hash {got}, expected {want}"
            )));
        }
        let mut r = self.lock();
        // the recording and media type come from the track that names it
        let (rec, track, blob) =
            Self::track_of(&r, &want)?.ok_or_else(|| MobileError::NotFound {
                message: format!("no track with audio {want}"),
            })?;
        let mime = blob.mime;
        let dst = self
            .dirs
            .audio
            .join(format!("{want}.{}", upload::extension_for(&mime)));
        if std::fs::rename(src, &dst).is_err() {
            std::fs::copy(src, &dst).map_err(storage)?;
            let _ = std::fs::remove_file(src);
        }
        r.blob_stored(&want).map_err(storage)?;
        conn(&r)
            .execute(
                "INSERT INTO m_audio (hash, path, size, mime, recording, track, created_ms, on_node)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)
                 ON CONFLICT(hash) DO UPDATE SET path = excluded.path",
                params![
                    want.to_string(),
                    store::audio_path_to_db(&self.dirs.root, &dst),
                    size as i64,
                    mime,
                    rec.to_string(),
                    track.to_string(),
                    now_ms() as i64
                ],
            )
            .map_err(storage)?;
        Self::refresh(&r, [rec])?;
        Ok(dst)
    }

    /// Turns a finished job result into one transcript version once every
    /// piece of the recording is through. Returns the recording if a
    /// transcript was added.
    pub(crate) fn settle_results(
        r: &mut Replica<SqliteStore>,
        recording: &str,
    ) -> Result<bool, MobileError> {
        let rows: Vec<(String, Option<String>, Option<String>, i64)> = {
            let db = conn(r);
            let mut st = db
                .prepare(
                    "SELECT stage, track, result, offset_ms FROM m_queue WHERE recording = ?1
                     AND stage NOT IN ('failed', 'cancelled') ORDER BY offset_ms, id",
                )
                .map_err(storage)?;
            st.query_map([recording], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)?
        };
        if rows
            .iter()
            .any(|(s, ..)| queue::is_open(queue::parse_stage(s)))
            || !rows.iter().any(|(_, _, res, _)| res.is_some())
        {
            return Ok(false);
        }
        let mut text = Vec::new();
        let mut segments = Vec::new();
        let mut tracks = Vec::new();
        let mut language = None;
        let mut model = None;
        let mut elapsed = 0u64;
        let mut jobs = Vec::new();
        for (_, track, result, offset) in rows.iter().filter(|r| r.2.is_some()) {
            let job: nurvoice_proto::api::Job =
                serde_json::from_str(result.as_deref().unwrap_or("{}")).map_err(storage)?;
            let Some(res) = job.result else { continue };
            jobs.push(Uid::from_bytes(*job.id.as_bytes()));
            let index = tracks.len() as u32;
            if let Some(t) = track.as_deref().and_then(|t| Uid::parse(t).ok()) {
                tracks.push(t);
            }
            text.push(res.text.trim().to_string());
            segments.extend(res.segments.iter().map(|g| TimedText {
                start_ms: ms(g.start, *offset),
                end_ms: ms(g.end, *offset),
                text: g.text.trim().to_string(),
                speaker: g.speaker,
                track: (!tracks.is_empty()).then_some(index),
            }));
            language = language.or(Some(res.language.clone()).filter(|l| !l.is_empty()));
            model = model.or(res.model.clone());
            if let (Some(a), Some(b)) = (job.started_ms, job.finished_ms) {
                elapsed += b.saturating_sub(a);
            }
        }
        // from the job, as the node files it: a result taken twice, or by
        // the node's archive too, is one transcript
        let transcript = match jobs.as_slice() {
            [job] => nurvoice_sync::job_uid(*job, "transcript"),
            [first, ..] => nurvoice_sync::job_uid(*first, "transcript of tracks"),
            [] => Uid::new(),
        };
        let rec = uid(recording)?;
        r.record(
            rec,
            OpBody::TranscriptAdded {
                transcript,
                model: model.unwrap_or_else(|| "node".into()),
                language,
                text: text.join("\n\n"),
                segments,
                tracks,
                elapsed_ms: (elapsed > 0).then_some(elapsed),
            },
            now_ms(),
        )
        .map_err(storage)?;
        conn(r)
            .execute(
                "UPDATE m_queue SET result = NULL WHERE recording = ?1",
                [recording],
            )
            .map_err(storage)?;
        Self::refresh(r, [rec])?;
        Ok(true)
    }
}

/// Audio that may leave the phone: on a node, not kept, its recording has a
/// transcript from a node (not just the preview), and nothing is queued.
pub(crate) const FREEABLE_SQL: &str = "SELECT a.* FROM m_audio a
    JOIN m_recordings r ON r.uid = a.recording
    WHERE a.path IS NOT NULL AND a.keep = 0 AND a.on_node = 1
      AND r.transcript_model IS NOT NULL AND r.transcript_model <> 'ios-speech'
      AND NOT EXISTS (SELECT 1 FROM m_queue q WHERE q.recording = a.recording
                      AND q.stage IN ('recorded', 'uploading', 'waiting', 'transcribing'))";
