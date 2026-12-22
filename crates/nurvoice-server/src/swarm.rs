//! Eigene Geräte eines Servers. Liste und Schlüsselbindungen werden gemeinsam
//! ersetzt: auch nach einem Absturz gibt es kein Token neben einem Grabstein.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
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
    fn live(&self, id: DeviceId) -> bool {
        self.records.iter().any(|r| r.id == id && r.is_live())
    }
}

struct Introduction {
    key: [u8; 32],
    code: BlobHash,
    until: u64,
}

type Forget = Arc<dyn Fn(&str, bool) + Send + Sync>;

struct Store {
    failed: AtomicBool,
    forget: OnceLock<Forget>,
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
        if let Err(e) = write_private(&self.path, &bytes) {
            // Insbesondere bei einem nicht speicherbaren Widerruf nicht mit
            // den alten Berechtigungen weiterarbeiten.
            self.failed.store(true, Ordering::Release);
            return Err(e.into());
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
        if !self.state.lock().unwrap().live(device) && let Some(cache) = &self.cache {
            cache
                .remove_member(&device, now_ms())
                .map_err(|e| e.message)?;
        }
        // Die Bindung selbst ist schon mit der Liste verschwunden.
        Ok(0)
    }

    fn bind_device(&self, _: &str, _: DeviceId) -> Result<(), String> {
        Err("a server requires proof when redeeming the code".into())
    }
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
        ensure!(!path.is_symlink(), "devices.json must not be a symlink");
        let state: State = match std::fs::File::open(&path) {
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
                    s.device == me && list.get(&me).is_some() && list.records().eq(&s.records),
                    "invalid device list"
                );
                ensure!(
                    s.tokens
                        .keys()
                        .all(|d| s.live(*d) && s.live(me) && *d != me),
                    "invalid device binding"
                );
                s
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => State {
                device: me,
                records: Vec::new(),
                tokens: BTreeMap::new(),
            },
            Err(e) => return Err(e.into()),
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
        // Statische Cache-Mitglieder wurden beim Start aus der Konfiguration
        // ergänzt. Ein gespeicherter Widerruf hat auch hier Vorrang.
        if let Some(cache) = &cache {
            for r in state.records.iter().filter(|r| !r.is_live()) {
                cache
                    .remove_member(&r.id, now_ms())
                    .map_err(|e| anyhow!(e.message))?;
            }
        }
        let store = Arc::new(Store {
            path,
            failed: AtomicBool::new(false),
            forget: OnceLock::new(),
            state: Mutex::new(state),
            introductions: Mutex::default(),
            cache,
        });
        let book = Arc::new(
            DeviceBook::open(me, key.clone(), store.clone(), store.clone())
                .map_err(|e| anyhow!(e))?,
        );
        book.announce_self(
            NewDevice {
                id: me,
                key: key.verifying_key().to_bytes(),
                name: name[..name.floor_char_boundary(nurvoice_proto::devices::MAX_NAME)].into(),
                role: DeviceRole::Full,
                // Keine fremden Router-Zugänge oder Auftragsziele in der Liste.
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

    pub fn on_revoke(&self, forget: Forget) {
        let _ = self.store.forget.set(forget);
    }

    pub fn permits_existing(&self, id: DeviceId) -> bool {
        let state = self.store.state.lock().unwrap();
        !self.store.failed.load(Ordering::Acquire)
            && !state.records.iter().any(|r| r.id == id && !r.is_live())
    }

    pub fn find(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        let state = self.store.state.lock().unwrap();
        if self.store.failed.load(Ordering::Acquire) {
            return None;
        }
        let (&id, hash) = state.tokens.iter().find(|(_, h)| proves(&h.0))?;
        Some(ClientInfo {
            device: Some(id),
            kind: PairKind::Desktop,
            ..ClientInfo::own(client_id(hash))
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
        if self.store.failed.load(Ordering::Acquire)
            || !proof.verify(self.book.device(), code)
            || id == self.book.device()
            || self.book.removed_self()
            || !self.book.may_bind(&id, &proof.key)
            || list.records().any(|r| r.id != id && r.key == proof.key)
            || previous
                .is_some_and(|h| self.store.state.lock().unwrap().tokens.get(&id) != Some(&h))
        {
            return Ok(false);
        }
        self.book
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
        self.store.update(|s| {
            // Ein gleichzeitig eingetroffener Grabstein gewinnt auch nach adopt.
            ensure!(
                s.live(s.device)
                    && s.records
                        .iter()
                        .any(|r| r.id == id && r.key == proof.key && r.is_live()),
                "device removed"
            );
            if let Some(cache) = &self.store.cache {
                cache.add_member(id, name).map_err(|e| anyhow!(e.message))?;
            }
            s.tokens.insert(id, token);
            Ok(())
        })?;
        Ok(true)
    }
}
