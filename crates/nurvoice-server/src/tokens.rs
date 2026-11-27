//! The clients a server knows, from its configuration file.
//!
//! A token is kept only as its SHA-256. The configuration may give the
//! token itself or just that hash (`token_sha256`), so the file on the
//! server need not hold a usable secret.

use std::collections::{BTreeMap, HashMap, HashSet};

use nurvoice_node::{ClientInfo, TokenStore};
use nurvoice_proto::sync::{BlobHash, DeviceId};

#[derive(Default, Debug, Clone)]
pub struct ConfigTokens {
    by_hash: HashMap<BlobHash, ClientInfo>,
    admins: HashSet<String>,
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

    /// Clients that may manage the swarm (`DELETE /v1/swarm/{device}`); the
    /// local user always may.
    pub fn set_admin(&mut self, client_id: &str) {
        self.admins.insert(client_id.to_string());
    }

    pub fn is_admin(&self, client_id: &str) -> bool {
        self.admins.contains(client_id)
    }

    /// The paired devices of own clients: the swarm a cache waits for.
    pub fn own_devices(&self) -> BTreeMap<DeviceId, String> {
        self.by_hash
            .values()
            .filter(|c| c.own)
            .filter_map(|c| c.device.map(|d| (d, c.id.clone())))
            .collect()
    }
}

impl TokenStore for ConfigTokens {
    fn authenticate(&self, token: &str) -> Option<ClientInfo> {
        self.by_hash.get(&BlobHash::of(token.as_bytes())).cloned()
    }

    fn find_by_token_hash(&self, proves: &mut dyn FnMut(&[u8; 32]) -> bool) -> Option<ClientInfo> {
        self.by_hash
            .iter()
            .find(|(h, _)| proves(&h.0))
            .map(|(_, c)| c.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
