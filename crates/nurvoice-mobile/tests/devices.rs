//! The phone and the device list of a node: its token binds by proof once
//! the phone is listed, the list comes level, a removal is signed, an
//! introduction goes through the issuing node. Real node on loopback with
//! the node's own `DeviceBook`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nurvoice_mobile::secrets::{IROH_KEY, MemorySecrets, SecretStore};
use nurvoice_mobile::*;
use nurvoice_node::{
    BoxFuture, CancelToken, ClientInfo, DeviceBook, Introductions, MemoryBlobs, MemoryRows, Node, NodeConfig,
    ReplicaSync, TokenStore, TranscribeJob, Transcriber,
};
use nurvoice_node::PairKind;
use nurvoice_proto::api::{ApiError, Roles, TranscriptionVerbose};
use nurvoice_proto::devices::{DeviceRole, NewDevice};
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::pairing::PairingTicket;
use nurvoice_proto::sync::DeviceId;
use nurvoice_sync::{MemoryStore, Replica, now_ms};
use tokio::net::TcpListener;

const TOKEN: &str = "phone-token";
const PHONE_KEY: [u8; 32] = [5; 32];
const PC: DeviceId = DeviceId::from_bytes([9; 16]);

/// The token of one phone; a bind turns it into a desktop token with a device.
struct Toks {
    client: Mutex<ClientInfo>,
    offered: Mutex<Vec<(String, DeviceId, [u8; 32])>>,
}

impl TokenStore for Toks {
    fn authenticate(&self, token: &str) -> Option<ClientInfo> {
        (token == TOKEN).then(|| self.client.lock().unwrap().clone())
    }
}

impl Introductions for Toks {
    fn offer_bound(&self, name: &str, target: DeviceId, key: [u8; 32], _: Duration) -> Result<String, String> {
        self.offered.lock().unwrap().push((name.into(), target, key));
        Ok("code".into())
    }
    fn revoke(&self, _: DeviceId) -> Result<usize, String> {
        Ok(1)
    }
    fn bind_device(&self, _: &str, device: DeviceId) -> Result<(), String> {
        let mut c = self.client.lock().unwrap();
        c.device = Some(device);
        c.kind = PairKind::Desktop;
        Ok(())
    }
}

struct Quiet;
impl Transcriber for Quiet {
    fn transcribe<'a>(
        &'a self,
        _: &'a TranscribeJob,
        _: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move { Err(ApiError::new(nurvoice_proto::api::ErrorCode::Internal, "unused")) })
    }
}

struct Pc {
    port: u16,
    book: Arc<DeviceBook>,
    toks: Arc<Toks>,
    task: tokio::task::JoinHandle<()>,
}

fn pc_key() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn ticket_of(port: u16, token: &str) -> PairingTicket {
    PairingTicket {
        device: PC,
        name: "desk".into(),
        roles: Roles::COLLECTION | Roles::COMPUTE,
        addrs: vec![format!("http://127.0.0.1:{port}")],
        token: token.into(),
        pairing_code: None,
        tls_sha256: None,
        iroh: None,
        bridge_key: None,
        connect_url: None,
    }
}

async fn pc() -> Pc {
    let toks = Arc::new(Toks {
        client: Mutex::new(ClientInfo::own("phone")),
        offered: Mutex::new(Vec::new()),
    });
    let book = Arc::new(DeviceBook::open(PC, Arc::new(pc_key()), Arc::new(MemoryRows::default()), toks.clone()).unwrap());
    let replica = Replica::open_with_device(MemoryStore::new(), PC).unwrap();
    let node = Node::builder(NodeConfig::new(PC, "desk", Roles::COLLECTION | Roles::COMPUTE))
        .tokens(toks.clone())
        .transcriber(Arc::new(Quiet))
        .sync(Arc::new(ReplicaSync::new(replica)))
        .blobs(Arc::new(MemoryBlobs::new()))
        .devices(book.clone())
        .build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = nurvoice_net::server::serve_tcp(l, node.net_handler()).await;
    });
    // the PC lists itself, with the ticket others reach it by
    book.announce_self(
        NewDevice {
            id: PC,
            key: pc_key().verifying_key().to_bytes(),
            name: "desk".into(),
            role: DeviceRole::Full,
            ticket: PairingTicket { token: String::new(), ..ticket_of(port, "") }.encode(),
        },
        &pc_key(),
        now_ms(),
    )
    .unwrap();
    Pc { port, book, toks, task }
}

fn phone(dir: &std::path::Path) -> Arc<NurVoiceCore> {
    let secrets = MemorySecrets::new();
    secrets.set(IROH_KEY.into(), PHONE_KEY.to_vec()).unwrap();
    NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: dir.to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: None,
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: false,
        },
        secrets,
    )
    .unwrap()
}

/// What an own device does for the phone when it scans: lists it with its key.
fn list_the_phone(pc: &Pc, core: &NurVoiceCore) {
    pc.book
        .announce(
            NewDevice {
                id: DeviceId::parse(&core.device_id()).unwrap(),
                key: SigningKey::from_bytes(&PHONE_KEY).verifying_key().to_bytes(),
                name: "phone".into(),
                role: DeviceRole::Full,
                ticket: String::new(),
            },
            now_ms(),
        )
        .unwrap();
}

/// A device the node scanned (countersigned) that has signed its own entry since.
fn scanned(pc: &Pc, d: NewDevice, key: &SigningKey) {
    pc.book.announce(d.clone(), now_ms()).unwrap();
    pc.book.announce_self(d, key, now_ms()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_own_phone_token_from_before_the_list_is_bound_and_listed_by_its_first_contact() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();

    // an app token from before the list, no entry for the phone anywhere: the
    // first exchange carries the proof of the phone's key; the node lists the
    // phone, countersigns it and binds the token, and the phone hands over
    // its own signed entry in a second round
    assert_eq!(pc.toks.client.lock().unwrap().device, None);
    assert!(pc.book.snapshot().get(&DeviceId::parse(&core.device_id()).unwrap()).is_none());
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused), (1, 0), "{r:?}");
    let me = DeviceId::parse(&core.device_id()).unwrap();
    assert_eq!(pc.toks.client.lock().unwrap().device, Some(me));
    let mine = pc.book.snapshot().get(&me).cloned().unwrap();
    assert_eq!(mine.admission.map(|a| a.by), Some(PC), "the node countersigned the phone");
    assert!(mine.origin.is_some(), "the node holds the phone's signed entry now");

    // the phone has the list: the PC with its name and role
    let devices = core.devices().unwrap();
    let desk = devices.iter().find(|d| d.id == PC.to_string()).unwrap();
    assert!(desk.paired && desk.listed && desk.active);
    assert_eq!((desk.name.as_str(), desk.role), ("desk", DeviceRoleKind::Full));
    assert!(devices.iter().all(|d| d.id != core.device_id()), "the phone is not in its own list");
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_is_signed_by_the_phone_and_the_node_takes_it() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    list_the_phone(&pc, &core);
    // another PC of the user, on the list only (the node scanned it)
    let other = DeviceId::from_bytes([4; 16]);
    let other_key = SigningKey::from_bytes(&[4; 32]);
    scanned(
        &pc,
        NewDevice { id: other, key: other_key.verifying_key().to_bytes(), name: "garage".into(), role: DeviceRole::ComputeOnly, ticket: String::new() },
        &other_key,
    );
    core.clone().sync_devices().await.unwrap();
    let devices = core.devices().unwrap();
    let garage = devices.iter().find(|d| d.name == "garage").unwrap();
    assert!(!garage.paired && garage.listed);
    assert_eq!(garage.role, DeviceRoleKind::ComputeOnly, "the role comes with the list");

    let report = core.clone().remove_device(other.to_string()).await.unwrap();
    assert_eq!((report.listed, report.told), (true, 1));
    assert!(pc.book.snapshot().live(&other).is_none(), "the node has the tombstone");
    assert!(core.devices().unwrap().iter().all(|d| d.name != "garage"));

    // removing the node the phone is paired with forgets its token
    let report = core.clone().remove_device(PC.to_string()).await.unwrap();
    assert!(report.listed);
    assert!(core.paired_nodes().unwrap().is_empty());
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_scan_the_issuing_node_is_asked_for_a_code_for_the_new_device() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    list_the_phone(&pc, &core);
    let new = DeviceId::from_bytes([3; 16]);
    let new_key = SigningKey::from_bytes(&[3; 32]);
    scanned(
        &pc,
        NewDevice {
            id: new,
            key: new_key.verifying_key().to_bytes(),
            name: "laptop".into(),
            role: DeviceRole::Full,
            ticket: PairingTicket { device: new, name: "laptop".into(), ..ticket_of(1, "") }.encode(),
        },
        &new_key,
    );

    let report = core.clone().introduce_new(new.to_string()).await.unwrap();
    // the PC issued a code bound to the laptop's key; the phone holds no
    // token at the laptop (the node there is not running), so the hand-over fails
    let offered = pc.toks.offered.lock().unwrap().clone();
    assert_eq!(offered.len(), 1);
    assert_eq!((offered[0].1, offered[0].2), (new, new_key.verifying_key().to_bytes()));
    assert_eq!(report.failed, vec!["desk".to_string()]);
    assert!(report.linked.is_empty());
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_the_list_removes_loses_its_pairing_on_the_phone() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    list_the_phone(&pc, &core);
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused), (1, 0), "{r:?}");
    assert_eq!(core.paired_nodes().unwrap().len(), 1);

    // another own device removes the node itself: the phone learns it with
    // the next exchange and forgets the pairing, token included
    pc.book.remove(PC, &pc_key(), now_ms()).unwrap();
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!(r.reached, 1, "{r:?}");
    assert!(core.paired_nodes().unwrap().is_empty(), "the removed device is unpaired");
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compute_only_node_gets_no_sync_from_the_phone() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    list_the_phone(&pc, &core);
    core.clone().sync_devices().await.unwrap();
    let r = core.clone().sync_now().await.unwrap();
    assert!(r.rounds > 0, "a full node is synced with");

    pc.book
        .announce(
            NewDevice {
                id: PC,
                key: pc_key().verifying_key().to_bytes(),
                name: "desk".into(),
                role: DeviceRole::ComputeOnly,
                ticket: String::new(),
            },
            now_ms() + 1000,
        )
        .unwrap();
    core.clone().sync_devices().await.unwrap();
    assert_eq!(
        core.devices().unwrap().iter().find(|d| d.id == PC.to_string()).unwrap().role,
        DeviceRoleKind::ComputeOnly
    );
    let r = core.clone().sync_now().await.unwrap();
    assert_eq!(r.rounds, 0, "no archive data goes to a compute-only device");
    pc.task.abort();
}

/// The phone takes the list of a node only from a node that takes part: not
/// one its list has as compute-only or removed.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_of_a_node_the_list_marks_compute_only_is_not_taken() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    let device = |seed: u8, name: &str| {
        let k = SigningKey::from_bytes(&[seed; 32]);
        (NewDevice { id: DeviceId::from_bytes([seed; 16]), key: k.verifying_key().to_bytes(), name: name.into(), role: DeviceRole::Full, ticket: String::new() }, k)
    };
    let (garage, gk) = device(4, "garage");
    scanned(&pc, garage.clone(), &gk);
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!(r.reached, 1, "{r:?}");
    assert!(core.devices().unwrap().iter().any(|d| d.name == "garage"), "a node that takes part is believed");

    // the node turns compute-only (the phone hears it with this very answer), and lists one more device
    pc.book
        .announce_self(
            NewDevice { id: PC, key: pc_key().verifying_key().to_bytes(), name: "desk".into(), role: DeviceRole::ComputeOnly, ticket: String::new() },
            &pc_key(),
            now_ms() + 5_000,
        )
        .unwrap();
    core.clone().sync_devices().await.unwrap();
    let (attic, ak) = device(6, "attic");
    scanned(&pc, attic, &ak);
    core.clone().sync_devices().await.unwrap();
    let devices = core.devices().unwrap();
    assert_eq!(devices.iter().find(|d| d.id == PC.to_string()).unwrap().role, DeviceRoleKind::ComputeOnly);
    assert!(devices.iter().all(|d| d.name != "attic"), "what a compute-only node lists is not taken: {devices:?}");
    pc.task.abort();
}

/// The node wrote its list before countersignatures existed (it has none for itself):
/// what it removes still reaches the phone.
#[tokio::test(flavor = "multi_thread")]
async fn a_removal_by_a_node_without_a_countersignature_reaches_the_phone() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    list_the_phone(&pc, &core);
    let other = DeviceId::from_bytes([4; 16]);
    let other_key = SigningKey::from_bytes(&[4; 32]);
    scanned(
        &pc,
        NewDevice { id: other, key: other_key.verifying_key().to_bytes(), name: "garage".into(), role: DeviceRole::Full, ticket: String::new() },
        &other_key,
    );
    assert!(pc.book.snapshot().get(&PC).is_some_and(|r| r.admission.is_none()));
    core.clone().sync_devices().await.unwrap();
    assert!(core.devices().unwrap().iter().any(|d| d.name == "garage"));
    pc.book.remove(other, &pc_key(), now_ms()).unwrap();
    core.clone().sync_devices().await.unwrap();
    assert!(core.devices().unwrap().iter().all(|d| d.name != "garage"), "the phone took the removal");
    pc.task.abort();
}
