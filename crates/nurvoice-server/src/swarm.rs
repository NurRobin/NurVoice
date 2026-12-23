//! The own devices of a server. The list and the token hashes are one file,
//! replaced as a whole: there is never a token beside its tombstone.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use nurvoice_net::keys::{load_or_create_secret_key, signing_key, write_private};
use nurvoice_node::{ClientInfo, DeviceBook, DeviceRows, Introductions, PairKind};
use nurvoice_proto::devices::{DeviceList, DeviceRecord, DeviceRole, NewDevice, RedeemProof};
use nurvoice_proto::sync::{BlobHash, DeviceId};
use nurvoice_sync::now_ms;
use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::config::{Config, Profile, Role};
use crate::testers::{new_token, unix_now};

#[derive(Clone, Serialize, Deserialize)]
struct State {
    device: DeviceId,
    records: Vec<DeviceRecord>,
    tokens: BTreeMap<DeviceId, BlobHash>,
}

impl State {
    fn read(path: &std::path::Path) -> Result<Option<Self>> {
        ensure!(!path.is_symlink(), "devices.json must not be a symlink");
        match std::fs::File::open(path) {
            Ok(file) => {
                let metadata = file.metadata()?;
                ensure!(metadata.is_file(), "devices.json must be a regular file");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    ensure!(
                        metadata.nlink() == 1,
                        "devices.json must not have hard links"
                    );
                    ensure!(
                        metadata.mode() & 0o400 != 0,
                        "devices.json is not readable by its owner"
                    );
                    if metadata.mode() & 0o7777 != 0o600 {
                        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                    }
                }
                let s: State = serde_json::from_reader(std::io::BufReader::new(file))?;
                let list = DeviceList::from_records(s.records.clone());
                ensure!(
                    list.get(&s.device).is_some() && list.records().eq(&s.records),
                    "invalid device list"
                );
                ensure!(
                    s.tokens
                        .keys()
                        .all(|d| s.live(*d) && s.live(s.device) && *d != s.device),
                    "invalid device binding"
                );
                Ok(Some(s))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn live(&self, id: DeviceId) -> bool {
        self.records.iter().any(|r| r.id == id && r.is_live())
    }
}

/// The devices removed according to the file. For a server without a profile:
/// it pairs no devices, but a stored removal holds whatever its roles are.
pub(crate) fn revoked(dir: &std::path::Path) -> Result<std::collections::HashSet<DeviceId>> {
    let Some(state) = State::read(&dir.join("devices.json"))? else {
        return Ok(Default::default());
    };
    Ok(state
        .records
        .iter()
        .filter(|r| !r.is_live() && r.id != state.device)
        .map(|r| r.id)
        .collect())
}

struct Introduction {
    key: [u8; 32],
    code: BlobHash,
    until: u64,
}

type Forget = Arc<dyn Fn(&str, bool) + Send + Sync>;

struct Store {
    forget: OnceLock<Forget>,
    forget_device: OnceLock<Arc<dyn Fn(DeviceId) + Send + Sync>>,
    path: PathBuf,
    state: Mutex<State>,
    introductions: Mutex<BTreeMap<DeviceId, Introduction>>,
    cache: Option<Arc<Cache>>,
}

impl Store {
    fn update(&self, change: impl FnOnce(&mut State) -> Result<()>) -> Result<()> {
        let mut current = self.state.lock().unwrap();
        let mut next = current.clone();
        change(&mut next)?;
        let bytes = serde_json::to_vec(&next)?;
        write_private(&self.path, &bytes)?;
        // The rename made the new state visible; a failed directory sync
        // cannot take it back.
        #[cfg(unix)]
        if let Err(e) = std::fs::File::open(self.path.parent().expect("data directory"))
            .and_then(|d| d.sync_all())
        {
            log::error!("device directory sync failed after rename: {e}");
        }
        let old = std::mem::replace(&mut *current, next);
        let revoked: Vec<_> = old
            .tokens
            .iter()
            .filter(|(id, h)| current.tokens.get(id) != Some(*h))
            .map(|(_, hash)| client_id(hash))
            .collect();
        drop(current);
        if let Some(forget) = self.forget.get() {
            for id in revoked {
                forget(&id, true);
            }
        }
        Ok(())
    }
}

impl DeviceRows for Store {
    fn load(&self) -> Result<Vec<DeviceRecord>, String> {
        Ok(self.state.lock().unwrap().records.clone())
    }

    fn save(&self, records: &[DeviceRecord]) -> Result<(), String> {
        self.update(|s| {
            s.records = records.to_vec();
            if s.live(s.device) {
                s.tokens
                    .retain(|d, _| records.iter().any(|r| r.id == *d && r.is_live()));
            } else {
                s.tokens.clear();
            }
            Ok(())
        })
        .map_err(|e| e.to_string())
    }
}

fn client_id(hash: &BlobHash) -> String {
    format!("device-{}", &hash.to_string()[..32])
}

impl Introductions for Store {
    fn allows_list(&self, client: &ClientInfo) -> bool {
        let state = self.state.lock().unwrap();
        client
            .device
            .and_then(|id| state.tokens.get(&id))
            .is_some_and(|h| client_id(h) == client.id)
    }

    fn offer_bound(
        &self,
        _: &str,
        target: DeviceId,
        key: [u8; 32],
        valid: Duration,
    ) -> Result<String, String> {
        let code = new_token().map_err(|e| e.to_string())?;
        self.introductions.lock().unwrap().insert(
            target,
            Introduction {
                key,
                code: BlobHash::of(code.as_bytes()),
                until: unix_now() + valid.as_secs(),
            },
        );
        Ok(code)
    }

    fn revoke(&self, device: DeviceId) -> Result<usize, String> {
        self.introductions.lock().unwrap().remove(&device);
        if let Some(forget) = self.forget_device.get() {
            forget(device);
        }
        if !self.state.lock().unwrap().live(device)
            && let Some(cache) = &self.cache
        {
            cache
                .remove_member(&device, now_ms())
                .map_err(|e| e.message)?;
        }
        // The token went with the list in `save`.
        Ok(0)
    }

    fn bind_device(&self, _: &str, _: DeviceId) -> Result<(), String> {
        Err("a server requires proof when redeeming the code".into())
    }
}

/// Finishes a requested renewal. The request stays until the last file is
/// written, so an abort continues with the same new identity.
pub(crate) fn finish_renewal(cfg: &Config) -> Result<()> {
    use nurvoice_net::keys::Renewal;
    let dir = &cfg.data_dir;
    let Some(change) = Renewal::read(dir)? else {
        return Ok(());
    };
    ensure!(
        matches!(
            cfg.profile,
            Some(Profile::Gateway | Profile::Home | Profile::Gpu)
        ),
        "cannot renew this profile"
    );
    let path = dir.join("devices.json");
    let mut state =
        State::read(&path)?.ok_or_else(|| anyhow!("missing device list during renewal"))?;
    ensure!(
        [change.old, change.new].contains(&state.device),
        "pending renewal belongs to another device"
    );
    let old_key = signing_key(&load_or_create_secret_key(&dir.join("iroh.key"))?);
    let mut list = DeviceList::from_records(state.records.clone());
    list.replace_self(
        change.old,
        &old_key,
        change.new,
        &signing_key(&change.key),
        now_ms(),
    )
    .map_err(|e| anyhow!("could not renew device: {e:?}"))?;
    state.device = change.new;
    state.records = list.message(change.new).records;
    state.tokens.clear();
    write_private(&path, &serde_json::to_vec(&state)?)?;
    let collection = dir.join("collection.db");
    if collection.try_exists()? {
        let store = nurvoice_sync::SqliteStore::open(&collection)?;
        nurvoice_sync::Replica::open(store)?.renew_identity(change.new)?;
    }
    let id_file = match &cfg.device {
        Some(configured) => dir.join(format!("renewed-{}", DeviceId::parse(configured)?)),
        None => dir.join("device-id"),
    };
    write_private(&id_file, change.new.to_string().as_bytes())?;
    change.finish(dir)?;
    Ok(())
}

pub(crate) struct Swarm {
    pub book: Arc<DeviceBook>,
    store: Arc<Store>,
}

impl Swarm {
    pub fn open(
        cfg: &Config,
        me: DeviceId,
        name: &str,
        cache: Option<Arc<Cache>>,
    ) -> Result<Option<Self>> {
        let profile = match cfg.profile {
            Some(Profile::Gateway) => "gateway",
            Some(Profile::Gpu) => "gpu",
            Some(Profile::Home) => "home",
            Some(Profile::Cloud) | None => return Ok(None),
        };
        let path = cfg.data_dir.join("devices.json");
        let state = match State::read(&path)? {
            Some(s) => {
                ensure!(s.device == me, "wrong device identity");
                s
            }
            None => State {
                device: me,
                records: Vec::new(),
                tokens: BTreeMap::new(),
            },
        };
        let key_path = cfg.data_dir.join("iroh.key");
        ensure!(
            state.records.is_empty() || key_path.is_file(),
            "missing device key"
        );
        let key = Arc::new(signing_key(&load_or_create_secret_key(&key_path)?));
        if let Some(rec) = state.records.iter().find(|r| r.id == me) {
            ensure!(
                rec.key == key.verifying_key().to_bytes(),
                "device key changed"
            );
        }
        // The configuration's devices are members already; a stored removal
        // goes before them.
        if let Some(cache) = &cache {
            for r in state
                .records
                .iter()
                .filter(|r| state.tokens.contains_key(&r.id))
            {
                cache
                    .add_member(r.id, &r.body.name)
                    .map_err(|e| anyhow!(e.message))?;
            }
            for r in state.records.iter().filter(|r| !r.is_live()) {
                cache
                    .remove_member(&r.id, now_ms())
                    .map_err(|e| anyhow!(e.message))?;
            }
        }
        let store = Arc::new(Store {
            path,
            forget: OnceLock::new(),
            forget_device: OnceLock::new(),
            state: Mutex::new(state),
            introductions: Mutex::default(),
            cache,
        });
        let book = Arc::new(
            DeviceBook::open(me, key.clone(), store.clone(), store.clone())
                .map_err(|e| anyhow!(e))?,
        );
        book.contacts().keep_in(cfg.data_dir.join("contacts.json"));
        book.announce_self(
            NewDevice {
                id: me,
                key: key.verifying_key().to_bytes(),
                name: name[..name.floor_char_boundary(nurvoice_proto::devices::MAX_NAME)].into(),
                role: DeviceRole::Full,
                // The list carries no way to this server and no token.
                ticket: String::new(),
            },
            &key,
            now_ms(),
        )
        .map_err(|e| anyhow!(e.message))?;
        let mut tasks = Vec::new();
        if cfg.has(Role::Router) {
            tasks.push("router");
        }
        if cfg.has(Role::Worker) {
            tasks.push(if cfg.processor.is_some() {
                "compute.external"
            } else {
                "compute"
            });
        }
        if cfg.has(Role::Collection) {
            tasks.push("collection");
        }
        if cfg.has(Role::Cache) {
            tasks.push("cache");
        }
        book.describe_self(profile, &tasks)
            .map_err(|e| anyhow!(e.message))?;
        Ok(Some(Self { book, store }))
    }

    /// The key a scanning device finds in the ticket of an own code.
    pub fn device_key(&self) -> Option<[u8; 32]> {
        Some(self.book.live_record(&self.book.device())?.key)
    }

    pub fn request_renewal(&self) -> Result<()> {
        ensure!(
            self.book.snapshot().records().count() < nurvoice_proto::devices::MAX_DEVICES,
            "device list full"
        );
        nurvoice_net::keys::Renewal::request(
            self.store.path.parent().expect("data directory"),
            self.book.device(),
        )?;
        Ok(())
    }

    pub fn on_revoke(&self, forget: Forget, bound: impl Fn(DeviceId) + Send + Sync + 'static) {
        let _ = self.store.forget_device.set(Arc::new(bound));
        let _ = self.store.forget.set(forget);
    }

    pub fn permits_existing(&self, id: DeviceId) -> bool {
        !self.book.is_removed(&id)
    }

    pub fn find(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        let state = self.store.state.lock().unwrap();
        let (&id, hash) = state.tokens.iter().find(|(_, h)| proves(&h.0))?;
        let owner = client_id(hash);
        drop(state);
        if !self.permits_existing(id) {
            return None;
        }
        self.book.contacts().reached(id);
        Some(ClientInfo {
            device: Some(id),
            kind: PairKind::Desktop,
            ..ClientInfo::own(owner)
        })
    }

    pub fn introduced(&self, proof: &RedeemProof, code: &str) -> bool {
        if !proof.verify(self.book.device(), code) || !self.book.may_redeem(&proof.device) {
            return false;
        }
        let mut pending = self.store.introductions.lock().unwrap();
        if pending.get(&proof.device).is_some_and(|i| {
            i.until > unix_now()
                && i.key == proof.key
                && i.code == BlobHash::of(code.trim().as_bytes())
        }) {
            pending.remove(&proof.device);
            return true;
        }
        false
    }

    pub fn bind(
        &self,
        name: &str,
        proof: &RedeemProof,
        code: &str,
        previous: Option<BlobHash>,
        token: BlobHash,
    ) -> Result<bool> {
        let id = proof.device;
        let list = self.book.snapshot();
        if !proof.verify(self.book.device(), code)
            || id == self.book.device()
            || self.book.removed_self()
            || !self.book.may_bind(&id, &proof.key)
            || list.records().any(|r| r.id != id && r.key == proof.key)
            || previous
                .is_some_and(|h| self.store.state.lock().unwrap().tokens.get(&id) != Some(&h))
        {
            return Ok(false);
        }
        self.book.enroll(|change| {
            change
                .adopt(
                    NewDevice {
                        id,
                        key: proof.key,
                        name: name.into(),
                        role: DeviceRole::Full,
                        ticket: String::new(),
                    },
                    now_ms(),
                )
                .map_err(|e| anyhow!(e.message))?;
            let persist = || {
                self.store.update(|state| {
                    state.records = change.records();
                    state.tokens.insert(id, token);
                    Ok(())
                })
            };
            match &self.store.cache {
                Some(cache) => cache.with_new_member(id, name, persist),
                None => persist(),
            }
        })?;
        self.book.contacts().reached(id);
        Ok(true)
    }
}
