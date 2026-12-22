//! The clients a server knows: those of `[[tokens]]` in its configuration
//! file, fixed while it runs, and the testers of [`crate::testers`], read
//! again whenever their table changed.
//!
//! A token is kept only as its SHA-256. The configuration may give the
//! token itself or just that hash (`token_sha256`), so the file on the
//! server need not hold a usable secret; the testers table never holds
//! more than the hash.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use nurvoice_node::{ClientInfo, ClientLimits, TokenStore};
use nurvoice_proto::sync::{BlobHash, DeviceId};

use crate::testers::TesterTable;

#[derive(Default)]
pub struct ConfigTokens {
    pub(crate) revoked: std::sync::Arc<HashSet<DeviceId>>,
    // Auch geklonte HTTP-Handler und Router können weiter schreiben.
    pub(crate) data_lock: Option<crate::app::DataLock>,
    by_hash: HashMap<BlobHash, ClientInfo>,
    admins: HashSet<String>,
    testers: Option<Testers>,
    pub(crate) paired: Option<std::sync::Arc<crate::pairing::Clients>>,
}

impl std::fmt::Debug for ConfigTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigTokens")
            .field("clients", &self.by_hash.len())
            .field("testers", &self.testers.as_ref().map(|t| &t.path))
            .finish_non_exhaustive()
    }
}

/// What tells a changed file from the one read last: `None` while there is
/// no file. The table is replaced by a rename, so the file's identity
/// changes with every write, whatever the clock's resolution.
pub(crate) type Stamp = Option<(SystemTime, u64, u64)>;

pub(crate) fn stamp(path: &Path) -> Stamp {
    let m = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let id = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let id = 0;
    Some((m.modified().ok()?, m.len(), id))
}

/// Called with the client id of a tester that is no longer in the table.
type Gone = Box<dyn Fn(&str) + Send + Sync>;

struct Testers {
    path: PathBuf,
    limits: ClientLimits,
    /// Client ids of `[[tokens]]`; a tester never takes one of them.
    fixed: HashSet<String>,
    state: Mutex<TesterState>,
    gone: OnceLock<Gone>,
}

#[derive(Default)]
struct TesterState {
    /// The file the testers below were read from; `None` until the table
    /// was read once.
    seen: Option<Stamp>,
    /// Who gets in. Empty while the table cannot be read.
    by_hash: HashMap<BlobHash, ClientInfo>,
    /// The client ids of the table read last, which the next one is
    /// compared with. Kept while the table cannot be read.
    known: HashSet<String>,
    /// Ids this process was already told to forget: the table names a
    /// revoked id for a month, once is enough.
    forgotten: HashSet<String>,
    /// Why the table could not be read at the last look.
    failed: Option<String>,
}

impl Testers {
    /// Reads the table again if its file changed since the last look, and
    /// returns the client ids to forget: testers that are gone from it,
    /// and every id it names as revoked. One `stat` when nothing changed.
    ///
    /// A table that cannot be read lets no tester in: what it holds may be
    /// a revocation. Nothing is forgotten meanwhile, and every lookup tries
    /// again, so a repaired file (or just its permissions) counts at once.
    fn refresh(&self) -> Vec<String> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let now = stamp(&self.path);
        if st.failed.is_none() && st.seen == Some(now) {
            return Vec::new();
        }
        let table = match TesterTable::load(&self.path) {
            Ok(t) => t,
            Err(e) => {
                let why = format!("{e:#}");
                if st.failed.as_deref() != Some(why.as_str()) {
                    log::error!("no tester gets in until the table can be read: {why}");
                }
                st.failed = Some(why);
                st.by_hash.clear();
                return Vec::new();
            }
        };
        st.failed = None;
        st.seen = Some(now);
        let mut by_hash = HashMap::new();
        for t in table.testers() {
            let id = t.client_id();
            if self.fixed.contains(&id) || self.fixed.contains(&t.name) {
                log::error!(
                    "tester {:?} in {} is left out: a client of [[tokens]] has that name",
                    t.name,
                    self.path.display()
                );
                continue;
            }
            let info = ClientInfo {
                limits: self.limits.clone(),
                register_push: true,
                ..ClientInfo::foreign(id)
            };
            by_hash.insert(t.hash(), info);
        }
        let now_ids: HashSet<String> = by_hash.values().map(|c| c.id.clone()).collect();
        let mut forget: Vec<String> = st.known.difference(&now_ids).cloned().collect();
        for r in table.revoked() {
            if !now_ids.contains(&r.id) && !self.fixed.contains(&r.id) {
                forget.push(r.id.clone());
            }
        }
        forget.sort();
        forget.dedup();
        st.forgotten.retain(|id| !now_ids.contains(id));
        forget.retain(|id| st.forgotten.insert(id.clone()));
        log::info!("{} testers in {}", by_hash.len(), self.path.display());
        st.by_hash = by_hash;
        st.known = now_ids;
        forget
    }
}

impl ConfigTokens {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, token: &str, client: ClientInfo) {
        self.insert_hash(BlobHash::of(token.as_bytes()), client);
    }

    pub fn insert_hash(&mut self, hash: BlobHash, client: ClientInfo) {
        self.by_hash.insert(hash, client);
    }

    pub fn with(mut self, token: &str, client: ClientInfo) -> Self {
        self.insert(token, client);
        self
    }

    /// Also knows the testers of the table at `path`, each held to
    /// `limits`. Call it after the clients of `[[tokens]]` are in; the
    /// table is read with the first [`Self::refresh`] or request.
    pub fn with_testers(mut self, path: &Path, limits: ClientLimits) -> Self {
        self.testers = Some(Testers {
            path: path.to_path_buf(),
            limits,
            fixed: self.by_hash.values().map(|c| c.id.clone()).collect(),
            state: Mutex::default(),
            gone: OnceLock::new(),
        });
        self
    }

    /// What to do when a tester is gone from the table: forget what the
    /// node kept under its client id. The first call counts.
    pub fn on_tester_gone(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        if let Some(t) = &self.testers {
            let _ = t.gone.set(Box::new(f));
        }
    }

    /// Looks whether the testers table changed and takes it over. Every
    /// lookup does this, so a tester added or revoked counts from the next
    /// request on; called on its own (SIGHUP), a revoked tester's running
    /// jobs end right away instead.
    pub fn refresh(&self) {
        let Some(t) = &self.testers else { return };
        let forget = t.refresh();
        // outside the lock: the callback reaches into the node
        if let Some(gone) = t.gone.get() {
            for id in &forget {
                log::info!("tester {id} is gone: forgetting its jobs and push targets");
                gone(id);
            }
        }
    }

    fn tester(&self, hash: &BlobHash) -> Option<ClientInfo> {
        let t = self.testers.as_ref()?;
        let st = t.state.lock().unwrap_or_else(|p| p.into_inner());
        st.by_hash.get(hash).cloned()
    }

    /// Clients that may manage the swarm (`DELETE /v1/swarm/{device}`); the
    /// local user always may.
    pub fn set_admin(&mut self, client_id: &str) {
        self.admins.insert(client_id.to_string());
    }

    pub fn is_admin(&self, client_id: &str) -> bool {
        self.admins.contains(client_id)
    }

    /// Ein altes Token mit expliziter Gerätebindung darf einen späteren
    /// Widerruf weder über HTTP noch über den Brückennachweis umgehen.
    fn configured(&self, client: &ClientInfo) -> Option<ClientInfo> {
        if let Some(id) = client.device
            && (self.revoked.contains(&id) || self.paired.as_ref().and_then(|p| p.swarm.get()).is_some_and(|s| !s.permits_existing(id)))
        {
            return None;
        }
        Some(client.clone())
    }

    /// The paired devices of own clients: the swarm a cache waits for.
    /// Testers have no paired device and are never part of it.
    pub fn own_devices(&self) -> BTreeMap<DeviceId, String> {
        self.by_hash
            .values()
            .filter(|c| c.own && self.configured(c).is_some())
            .filter_map(|c| c.device.map(|d| (d, c.id.clone())))
            .collect()
    }
}

impl TokenStore for ConfigTokens {
    fn authenticate(&self, token: &str) -> Option<ClientInfo> {
        self.refresh();
        let hash = BlobHash::of(token.as_bytes());
        if let Some(client) = self.by_hash.get(&hash) {
            return self.configured(client);
        }
        self.paired.as_ref().and_then(|p| p.find(&mut |h| h == &hash.0))
            .or_else(|| self.tester(&hash))
    }

    fn find_by_token_hash(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        self.refresh();
        if let Some((_, c)) = self.by_hash.iter().find(|(h, _)| proves(&h.0)) {
            return self.configured(c);
        }
        if let Some(client) = self.paired.as_ref().and_then(|p| p.find(proves)) {
            return Some(client);
        }
        let t = self.testers.as_ref()?;
        let st = t.state.lock().unwrap_or_else(|p| p.into_inner());
        st.by_hash
            .iter()
            .find(|(h, _)| proves(&h.0))
            .map(|(_, c)| c.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn token_or_hash() {
        let mut t = ConfigTokens::new().with("abc", ClientInfo::own("phone"));
        t.insert_hash(
            BlobHash::of(b"xyz"),
            ClientInfo {
                device: Some(DeviceId::from_bytes([3; 16])),
                ..ClientInfo::own("desk")
            },
        );
        assert_eq!(t.authenticate("abc").unwrap().id, "phone");
        assert_eq!(t.authenticate("xyz").unwrap().id, "desk");
        assert!(t.authenticate("nope").is_none());
        assert_eq!(t.own_devices().len(), 1);
    }

    fn limits() -> ClientLimits {
        ClientLimits {
            max_active_jobs: Some(2),
            keep_finished: Some(Duration::from_secs(600)),
            ..Default::default()
        }
    }

    /// The store of a server with the client `appreview` and the testers
    /// table in `dir`, and the ids it was told to forget.
    fn store(dir: &Path) -> (ConfigTokens, Arc<Mutex<Vec<String>>>) {
        let t = ConfigTokens::new()
            .with("review-token", ClientInfo::own("appreview"))
            .with_testers(&dir.join("testers.toml"), limits());
        let gone = Arc::new(Mutex::new(Vec::new()));
        let g = gone.clone();
        t.on_tester_gone(move |id| g.lock().unwrap().push(id.to_string()));
        (t, gone)
    }

    fn edit<R>(dir: &Path, f: impl FnOnce(&mut TesterTable) -> R) -> R {
        let mut table = TesterTable::load(&dir.join("testers.toml")).unwrap();
        let r = f(&mut table);
        table.save(100).unwrap();
        r
    }

    #[test]
    fn testers_come_and_go_while_the_store_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let (t, gone) = store(dir.path());
        assert_eq!(t.authenticate("review-token").unwrap().id, "appreview");
        assert!(t.authenticate("anything").is_none(), "no table yet");

        let alex = edit(dir.path(), |tb| tb.add("alex", &["appreview"], 1).unwrap());
        let sam = edit(dir.path(), |tb| tb.add("sam", &["appreview"], 2).unwrap());
        let a = t.authenticate(&alex).expect("known from the next request on");
        assert!(a.id.starts_with("alex.") && a.device.is_none());
        // a stranger to the operator: foreign, whose app may still be told
        // that a job ended
        assert!(!a.own, "a tester is never one of the owner's devices");
        assert!(a.register_push && !a.archive && a.push.is_empty());
        assert_eq!(a.limits, limits(), "held to the limits of [testers]");
        let s = t.authenticate(&sam).unwrap();
        assert!(!s.own);
        let review = t.authenticate("review-token").unwrap();
        assert!(review.own && review.limits.is_unlimited(), "a client of [[tokens]] keeps its entry");
        // a bridge upload proves the token by its hash
        let hash = BlobHash::of(sam.as_bytes());
        assert_eq!(t.find_by_token_hash(&mut |h| *h == hash.0).unwrap().id, s.id);
        assert!(gone.lock().unwrap().is_empty());

        edit(dir.path(), |tb| tb.revoke("alex", 50).unwrap());
        assert!(t.authenticate(&alex).is_none(), "revoked");
        assert_eq!(gone.lock().unwrap().as_slice(), std::slice::from_ref(&a.id));
        assert_eq!(t.authenticate(&sam).unwrap().id, s.id, "the other tester stays");
        assert_eq!(t.authenticate("review-token").unwrap().id, "appreview");

        // the name again: another token, another client id
        let alex2 = edit(dir.path(), |tb| tb.add("alex", &["appreview"], 60).unwrap());
        assert!(t.authenticate(&alex).is_none());
        let a2 = t.authenticate(&alex2).unwrap();
        assert_ne!(a2.id, a.id);
        assert_eq!(gone.lock().unwrap().len(), 1, "a revoked id is forgotten once");
    }

    #[test]
    fn a_server_that_was_down_forgets_the_revoked_at_its_start() {
        let dir = tempfile::tempdir().unwrap();
        let (alex, sam) = edit(dir.path(), |tb| {
            (tb.add("alex", &[], 1).unwrap(), tb.add("sam", &[], 2).unwrap())
        });
        let id = edit(dir.path(), |tb| tb.revoke("alex", 50).unwrap().client_id());
        let (t, gone) = store(dir.path());
        t.refresh();
        assert_eq!(*gone.lock().unwrap(), [id]);
        assert!(t.authenticate(&alex).is_none());
        assert!(t.authenticate(&sam).is_some());
        t.refresh();
        assert_eq!(gone.lock().unwrap().len(), 1, "the table did not change");
    }

    #[test]
    fn a_table_that_cannot_be_read_lets_no_tester_in_and_forgets_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("testers.toml");
        let (t, gone) = store(dir.path());
        let alex = edit(dir.path(), |tb| tb.add("alex", &[], 1).unwrap());
        assert!(t.authenticate(&alex).is_some());

        // written by hand and broken: it may hold a revocation
        let good = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, "[[tester]]\nname = ").unwrap();
        assert!(t.authenticate(&alex).is_none(), "closed while unreadable");
        assert_eq!(t.authenticate("review-token").unwrap().id, "appreview");
        assert!(gone.lock().unwrap().is_empty(), "jobs and push targets stay");
        std::fs::write(&path, &good).unwrap();
        assert!(t.authenticate(&alex).is_some(), "repaired: in again");

        // a new table the server cannot read (the command ran as another
        // user): the same, and repairing the rights alone is noticed
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let rights = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            std::fs::write(&path, format!("{good}\n")).unwrap();
            rights(0o000);
            // root reads anything; then there is nothing to see here
            if std::fs::read(&path).is_err() {
                assert!(t.authenticate(&alex).is_none());
                rights(0o600);
                assert!(t.authenticate(&alex).is_some());
            }
            rights(0o600);
        }
        assert!(gone.lock().unwrap().is_empty());

        // written by hand under the name of a fixed client: not let in
        let hash = BlobHash::of(b"sneaky");
        std::fs::write(
            &path,
            format!("{good}\n[[tester]]\nname = \"appreview\"\ntoken_sha256 = \"{hash}\"\nadded = 5\n"),
        )
        .unwrap();
        assert!(t.authenticate("sneaky").is_none());
        assert!(t.authenticate(&alex).is_some());
        assert_eq!(t.authenticate("review-token").unwrap().id, "appreview");

        // a tester taken out while the table was broken is still forgotten
        std::fs::write(&path, "broken").unwrap();
        assert!(t.authenticate(&alex).is_none());
        std::fs::write(&path, "").unwrap();
        assert!(t.authenticate(&alex).is_none());
        assert_eq!(gone.lock().unwrap().len(), 1);

        // the file removed: no testers
        let sam = edit(dir.path(), |tb| tb.add("sam", &[], 9).unwrap());
        assert!(t.authenticate(&sam).is_some());
        std::fs::remove_file(&path).unwrap();
        assert!(t.authenticate(&sam).is_none());
        assert_eq!(gone.lock().unwrap().len(), 2);
    }
}
