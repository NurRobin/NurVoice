//! The app's own tables next to the sync tables, in the same SQLite file.
//!
//! The sync engine owns `sync_*` (ops, merged states, blob presence). This
//! module owns `m_*`: what the app needs to show and to send, all of it
//! local to the phone and derived or operational:
//!
//! - `m_recordings`: one row per recording for fast lists, rebuilt from the
//!   merged state whenever a recording changes;
//! - `m_fts`: FTS5 index over title, notes, shown transcript, tags and
//!   project for offline full-text search;
//! - `m_audio`: audio files on this device (content-addressed by hash) and
//!   whether they may go ("keep" mark, already on a node);
//! - `m_queue`: transcription jobs with stage, block reason and progress;
//! - `m_nodes` and `m_kv`: pairings and small settings.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

/// The core's audio folder inside its data directory.
pub const AUDIO_DIR: &str = "audio";

const SCHEMA: &str =
    "CREATE TABLE IF NOT EXISTS m_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);";

/// Schema steps, one per `m_meta.schema` version. Only append.
const MIGRATIONS: &[&str] = &[
    // 1
    "CREATE TABLE m_kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
     CREATE TABLE m_nodes (
         device TEXT PRIMARY KEY,
         ticket TEXT NOT NULL,
         paired_ms INTEGER NOT NULL,
         server_have TEXT
     );
     CREATE TABLE m_recordings (
         uid TEXT PRIMARY KEY,
         kind TEXT,
         started_ms INTEGER NOT NULL DEFAULT 0,
         duration_ms INTEGER NOT NULL DEFAULT 0,
         title TEXT,
         project TEXT,
         tags TEXT NOT NULL DEFAULT '',
         deleted INTEGER NOT NULL DEFAULT 0,
         transcript_model TEXT,
         has_summary INTEGER NOT NULL DEFAULT 0,
         conflicts INTEGER NOT NULL DEFAULT 0,
         excerpt TEXT
     ) WITHOUT ROWID;
     CREATE INDEX m_recordings_started ON m_recordings(started_ms);
     CREATE VIRTUAL TABLE m_fts USING fts5(
         uid UNINDEXED, title, notes, transcript, tags, project,
         tokenize = 'unicode61 remove_diacritics 2'
     );
     CREATE TABLE m_audio (
         hash TEXT PRIMARY KEY,
         path TEXT,
         size INTEGER NOT NULL,
         mime TEXT NOT NULL,
         recording TEXT NOT NULL,
         track TEXT,
         created_ms INTEGER NOT NULL,
         on_node INTEGER NOT NULL DEFAULT 0,
         sent INTEGER NOT NULL DEFAULT 0,
         keep INTEGER NOT NULL DEFAULT 0
     ) WITHOUT ROWID;
     CREATE INDEX m_audio_recording ON m_audio(recording);
     CREATE TABLE m_queue (
         id INTEGER PRIMARY KEY,
         job TEXT NOT NULL UNIQUE,
         recording TEXT NOT NULL,
         track TEXT,
         hash TEXT NOT NULL,
         mime TEXT NOT NULL,
         size INTEGER NOT NULL,
         offset_ms INTEGER NOT NULL DEFAULT 0,
         kind TEXT,
         language TEXT,
         urgent INTEGER NOT NULL DEFAULT 0,
         stage TEXT NOT NULL,
         blocked TEXT,
         detail TEXT,
         position INTEGER,
         progress REAL,
         sent INTEGER NOT NULL DEFAULT 0,
         attempts INTEGER NOT NULL DEFAULT 0,
         via TEXT,
         created_ms INTEGER NOT NULL,
         updated_ms INTEGER NOT NULL,
         retry_at_ms INTEGER,
         result TEXT
     );
     CREATE INDEX m_queue_recording ON m_queue(recording);",
    // 2
    "ALTER TABLE m_queue ADD COLUMN node_confirmed INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE m_queue ADD COLUMN failure_origin TEXT;",
    "ALTER TABLE m_recordings ADD COLUMN timeline TEXT NOT NULL DEFAULT '[]';",
    "ALTER TABLE m_queue ADD COLUMN timing TEXT;",
    "ALTER TABLE m_recordings ADD COLUMN timeline_sent_to TEXT;",
    // Each paired desktop independently acknowledges the current snapshot.
    "CREATE TABLE m_timeline_sent (
         recording TEXT NOT NULL, device TEXT NOT NULL,
         PRIMARY KEY(recording, device)
     ) WITHOUT ROWID;
     INSERT INTO m_timeline_sent SELECT uid, timeline_sent_to FROM m_recordings
         WHERE timeline_sent_to IS NOT NULL;
     ALTER TABLE m_recordings DROP COLUMN timeline_sent_to;
     CREATE TRIGGER timeline_changed AFTER UPDATE OF timeline ON m_recordings
         WHEN NEW.timeline != OLD.timeline BEGIN
         DELETE FROM m_timeline_sent WHERE recording = OLD.uid;
     END;
     CREATE TRIGGER timeline_purged AFTER DELETE ON m_recordings BEGIN
         DELETE FROM m_timeline_sent WHERE recording = OLD.uid;
     END;
     CREATE TRIGGER timeline_unpaired AFTER DELETE ON m_nodes BEGIN
         DELETE FROM m_timeline_sent WHERE device = OLD.device;
     END;",
    // Where a job runs: the node's name or "cloud".
    "ALTER TABLE m_queue ADD COLUMN origin TEXT;",
    // Why a waiting cloud job waits (the node's `param`).
    "ALTER TABLE m_queue ADD COLUMN wait_reason TEXT;",
    // Where a job was placed: a node's device id or "cloud"; NULL until placed.
    "ALTER TABLE m_queue ADD COLUMN node TEXT;",
    // Whether a paired node took this phone as one of the user's own
    // devices: 1 own, 0 foreign (a tester, app review), NULL not known yet.
    // A node that is not known as own is no place for a job while the cloud
    // is off; the next contact fills it in.
    "ALTER TABLE m_nodes ADD COLUMN own INTEGER;",
    // `own` is now only what the user chose (1 mine, 0 someone else's, NULL
    // not asked yet). Until now it held what the node said of itself, which
    // proves nothing (nothing kept says a pairing came from the user's own
    // QR code), so that word moves to `claims_own` and stays a suggestion;
    // `own` starts empty and the app asks once on the devices page.
    // `enabled` is the switch of a foreign machine (off until turned on).
    "ALTER TABLE m_nodes ADD COLUMN claims_own INTEGER;
     UPDATE m_nodes SET claims_own = own, own = NULL;
     ALTER TABLE m_nodes ADD COLUMN enabled INTEGER NOT NULL DEFAULT 0;",
    // A job ran at the cloud when `node` says so; the shown name `origin`
    // may be any machine's name. Jobs from before placement that only had
    // the name are marked now. Jobs not sent yet that sit on a node the
    // user has not answered for are placed again.
    "UPDATE m_queue SET node = 'cloud' WHERE node IS NULL AND origin = 'cloud';
     UPDATE m_queue SET node = NULL WHERE stage = 'recorded'
         AND node IN (SELECT device FROM m_nodes WHERE own IS NULL);",
    // The device that made the recording; NULL until the core filled it in.
    "ALTER TABLE m_recordings ADD COLUMN origin TEXT;",
    // The mark of one recording: 1 shared, 0 kept here, NULL as the rule
    // for new ones had it. Whether it is kept here says `origin`.
    "ALTER TABLE m_recordings ADD COLUMN share INTEGER;",
    // 1 while every background upload of the item is from before its
    // recording was kept here; 0 again with the next one that is planned.
    "ALTER TABLE m_queue ADD COLUMN revoked INTEGER NOT NULL DEFAULT 0;",
];

/// `m_recordings.origin` of a recording kept on this phone: the shadow
/// origins (`DeviceId::local_shadow`) as a LIKE pattern.
pub const KEPT_HERE: &str = "6e762d6c-6f63-616c-2d%";

pub fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)?;
    let have: usize = db
        .query_row("SELECT value FROM m_meta WHERE key = 'schema'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    for (i, step) in MIGRATIONS.iter().enumerate().skip(have) {
        let tx = db.transaction()?;
        tx.execute_batch(step)?;
        tx.execute(
            "INSERT INTO m_meta (key, value) VALUES ('schema', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [(i + 1).to_string()],
        )?;
        tx.commit()?;
    }
    Ok(())
}

pub fn kv_get(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT value FROM m_kv WHERE key = ?1")?
        .query_row([key], |r| r.get(0))
        .optional()
}

pub fn kv_set(db: &Connection, key: &str, value: Option<&str>) -> rusqlite::Result<()> {
    match value {
        Some(v) => db
            .prepare_cached(
                "INSERT INTO m_kv (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, v])
            .map(drop),
        None => db
            .prepare_cached("DELETE FROM m_kv WHERE key = ?1")?
            .execute([key])
            .map(drop),
    }
}

// --- audio paths -------------------------------------------------------------
//
// `m_audio.path` is relative to the data directory (the folder of the
// database file), e.g. `audio/<hash>.m4a`. iOS gives an app a new container
// path on reinstall and may on updates; absolute paths would then point
// into a container that no longer exists.

/// The folder whose files `m_audio.path` names: the one holding the
/// database file. `None` for an in-memory database.
pub fn data_root(db: &Connection) -> Option<PathBuf> {
    let p = db.path().filter(|p| !p.is_empty())?;
    Path::new(p).parent().map(Path::to_path_buf)
}

/// What `m_audio.path` keeps for a file in the data directory.
pub fn audio_path_to_db(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .map(Path::to_path_buf)
        .ok()
        .or_else(|| audio_tail(file))
        .unwrap_or_else(|| file.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The file a stored `m_audio.path` names under `root`. An absolute path
/// from an older version is taken as it is if the file is there, else as
/// its `audio/<file>` tail under `root`.
pub fn audio_path_from_db(root: Option<&Path>, stored: &str) -> PathBuf {
    let p = Path::new(stored);
    match root {
        Some(root) if p.is_relative() => root.join(p),
        Some(root) if !p.exists() => {
            audio_tail(p).map_or_else(|| p.to_path_buf(), |t| root.join(t))
        }
        _ => p.to_path_buf(),
    }
}

/// `audio/<file>` of a path whose last folder is the core's audio folder.
fn audio_tail(p: &Path) -> Option<PathBuf> {
    let name = p.file_name()?;
    let parent = p.parent()?;
    (parent.file_name()? == AUDIO_DIR).then(|| Path::new(AUDIO_DIR).join(name))
}

/// Rewrites absolute `m_audio.path` values of earlier versions to paths
/// relative to `root`: a path under `root` loses that prefix, one under an
/// old container keeps its `audio/<file>` tail. A file that still exists
/// at its absolute path while nothing is under `root` keeps that path.
/// Returns how many rows changed.
pub fn relativize_audio_paths(db: &Connection, root: &Path) -> rusqlite::Result<usize> {
    let rows: Vec<(String, String)> = db
        .prepare("SELECT hash, path FROM m_audio WHERE path IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut changed = 0;
    for (hash, stored) in rows {
        let p = Path::new(&stored);
        if p.is_relative() {
            continue;
        }
        let rel = match p.strip_prefix(root) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => match audio_tail(p) {
                Some(t) if root.join(&t).exists() || !p.exists() => t,
                _ => continue,
            },
        };
        db.execute(
            "UPDATE m_audio SET path = ?2 WHERE hash = ?1",
            params![hash, rel.to_string_lossy()],
        )?;
        changed += 1;
    }
    Ok(changed)
}

/// Turns what a user types into an FTS5 query: every word must occur, as a
/// prefix, quoted so that FTS5 operators in the text stay plain words.
pub fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{}\"*", w.replace('"', "")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Separator of the `m_recordings.tags` text: tags never contain it.
pub const TAG_SEP: char = '\u{1f}';

pub fn join_tags<'a>(tags: impl Iterator<Item = &'a str>) -> String {
    let mut s = String::new();
    for t in tags {
        s.push(TAG_SEP);
        s.push_str(t);
    }
    if !s.is_empty() {
        s.push(TAG_SEP);
    }
    s
}

pub fn split_tags(s: &str) -> Vec<String> {
    s.split(TAG_SEP)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many steps come before the one that contains `text`.
    fn before(text: &str) -> usize {
        MIGRATIONS.iter().position(|step| step.contains(text)).unwrap()
    }

    #[test]
    fn old_queue_failure_migrates_without_reclassification() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(MIGRATIONS[0]).unwrap();
        db.execute("INSERT INTO m_meta VALUES ('schema', '1')", [])
            .unwrap();
        db.execute("INSERT INTO m_queue (job, recording, hash, mime, size, stage, created_ms, updated_ms) VALUES ('j', 'r', 'h', 'audio/mp4', 1, 'failed', 0, 0)", []).unwrap();
        migrate(&mut db).unwrap();
        let row: (bool, Option<String>, String) = db
            .query_row(
                "SELECT node_confirmed, failure_origin, stage FROM m_queue",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (false, None, "failed".into()));
    }

    #[test]
    fn pairings_from_before_keep_the_nodes_word_as_a_claim_and_are_asked_again() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let last = before("ADD COLUMN claims_own");
        for step in &MIGRATIONS[..last] {
            db.execute_batch(step).unwrap();
        }
        db.execute("INSERT INTO m_meta VALUES ('schema', ?1)", [last.to_string()]).unwrap();
        // a node that took the phone as own, one that says it is not (a tester or
        // review ticket), and one that never answered
        for (device, own) in [("mine", Some(1)), ("tester", Some(0)), ("silent", None)] {
            db.execute(
                "INSERT INTO m_nodes (device, ticket, paired_ms, own) VALUES (?1, 't', 0, ?2)",
                rusqlite::params![device, own],
            )
            .unwrap();
        }
        migrate(&mut db).unwrap();
        let rows: Vec<(String, Option<i64>, Option<i64>, i64)> = db
            .prepare("SELECT device, own, claims_own, enabled FROM m_nodes ORDER BY device")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows,
            [
                ("mine".into(), None, Some(1), 0),
                ("silent".into(), None, None, 0),
                ("tester".into(), None, Some(0), 0),
            ]
        );
    }

    #[test]
    fn the_cloud_is_the_node_not_the_name_and_unasked_nodes_lose_their_unsent_jobs() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let last = before("SET node = 'cloud'");
        for step in &MIGRATIONS[..last] {
            db.execute_batch(step).unwrap();
        }
        db.execute("INSERT INTO m_meta VALUES ('schema', ?1)", [last.to_string()]).unwrap();
        db.execute("INSERT INTO m_nodes (device, ticket, paired_ms) VALUES ('silent', 't', 0)", []).unwrap();
        db.execute("INSERT INTO m_nodes (device, ticket, paired_ms, own) VALUES ('mine', 't', 0, 1)", []).unwrap();
        // (job, stage, node, origin)
        for (job, stage, node, origin) in [
            ("old-cloud", "waiting", None, Some("cloud")),
            ("unsent-silent", "recorded", Some("silent"), Some("pc")),
            ("sent-silent", "waiting", Some("silent"), Some("pc")),
            ("unsent-mine", "recorded", Some("mine"), Some("pc")),
        ] {
            db.execute(
                "INSERT INTO m_queue (job, recording, hash, mime, size, stage, created_ms, updated_ms, node, origin)
                 VALUES (?1, ?1, 'h', 'audio/mp4', 1, ?2, 0, 0, ?3, ?4)",
                rusqlite::params![job, stage, node, origin],
            )
            .unwrap();
        }
        migrate(&mut db).unwrap();
        let nodes: Vec<(String, Option<String>)> = db
            .prepare("SELECT job, node FROM m_queue ORDER BY job")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            nodes,
            [
                ("old-cloud".into(), Some("cloud".into())),
                ("sent-silent".into(), Some("silent".into())),
                ("unsent-mine".into(), Some("mine".into())),
                ("unsent-silent".into(), None),
            ]
        );
    }

    #[test]
    fn migrates_twice_and_fts5_is_there() {
        let mut db = Connection::open_in_memory().unwrap();
        migrate(&mut db).unwrap();
        migrate(&mut db).unwrap();
        db.execute(
            "INSERT INTO m_fts (uid, title, notes, transcript, tags, project)
             VALUES ('a', 'Einkaufsliste', '', 'Äpfel und Birnen kaufen', '', '')",
            [],
        )
        .unwrap();
        let q = fts_query("apfel").unwrap();
        let n: i64 = db
            .query_row(
                "SELECT count(*) FROM m_fts WHERE m_fts MATCH ?1",
                [q],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "diacritics are folded and prefixes match");
    }

    #[test]
    fn absolute_audio_paths_become_relative_to_the_new_root() {
        let base = tempfile::tempdir().unwrap();
        let old = base.path().join("A/NurVoice");
        let root = base.path().join("B/NurVoice");
        let elsewhere = base.path().join("Inbox/kept.m4a");
        std::fs::create_dir_all(root.join(AUDIO_DIR)).unwrap();
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(root.join("audio/moved.m4a"), "x").unwrap();
        std::fs::write(&elsewhere, "x").unwrap();
        let mut db = Connection::open(root.join("nurvoice.db")).unwrap();
        migrate(&mut db).unwrap();
        let rows = [
            ("moved", old.join("audio/moved.m4a")),
            ("gone", old.join("audio/gone.m4a")),
            ("here", root.join("audio/here.m4a")),
            ("kept", elsewhere.clone()),
            ("rel", PathBuf::from("audio/rel.m4a")),
        ];
        for (h, p) in &rows {
            db.execute(
                "INSERT INTO m_audio (hash, path, size, mime, recording, created_ms)
                 VALUES (?1, ?2, 1, 'audio/mp4', 'r', 0)",
                params![h, p.to_string_lossy()],
            )
            .unwrap();
        }
        assert_eq!(relativize_audio_paths(&db, &root).unwrap(), 3);
        assert_eq!(relativize_audio_paths(&db, &root).unwrap(), 0, "once");
        let path = |h: &str| -> String {
            db.query_row("SELECT path FROM m_audio WHERE hash = ?1", [h], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(path("moved"), "audio/moved.m4a");
        assert_eq!(path("gone"), "audio/gone.m4a");
        assert_eq!(path("here"), "audio/here.m4a");
        assert_eq!(
            path("kept"),
            elsewhere.to_string_lossy(),
            "existing file elsewhere stays"
        );
        assert_eq!(path("rel"), "audio/rel.m4a");

        let r = data_root(&db).unwrap();
        assert_eq!(
            audio_path_from_db(Some(&r), "audio/moved.m4a"),
            r.join("audio/moved.m4a")
        );
        // an absolute path that was not migrated yet still lands under the root
        let stale = old.join("audio/moved.m4a");
        assert_eq!(
            audio_path_from_db(Some(&root), &stale.to_string_lossy()),
            root.join("audio/moved.m4a")
        );
        assert_eq!(
            audio_path_to_db(&root, &root.join("audio/x.m4a")),
            "audio/x.m4a"
        );
        assert_eq!(data_root(&Connection::open_in_memory().unwrap()), None);
    }

    #[test]
    fn the_pattern_is_that_of_every_shadow_origin() {
        use nurvoice_proto::sync::DeviceId;
        let db = Connection::open_in_memory().unwrap();
        let kept = |id: DeviceId| -> bool { db.query_row("SELECT ?1 LIKE ?2", [&id.to_string(), KEPT_HERE], |r| r.get(0)).unwrap() };
        let id = DeviceId::new();
        assert!(kept(id.local_shadow()) && !kept(id));
    }

    #[test]
    fn query_quotes_operators() {
        assert_eq!(fts_query("a OR b").unwrap(), "\"a\"* \"OR\"* \"b\"*");
        assert_eq!(fts_query("  -- "), None);
        assert_eq!(
            split_tags(&join_tags(["x", "y z"].into_iter())),
            ["x", "y z"]
        );
        assert_eq!(join_tags(std::iter::empty()), "");
    }
}
