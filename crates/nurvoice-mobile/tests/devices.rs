//! The phone and the device list of a node: its token binds by proof once
//! the phone is listed, the list comes level, a removal is signed, an
//! introduction goes through the issuing node. Real node on loopback with
//! the node's own `DeviceBook`.

use std::sync::atomic::Ordering;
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
    struck: std::sync::atomic::AtomicBool,
    offered: Mutex<Vec<(String, DeviceId, [u8; 32])>>,
}

impl Toks {
    fn new() -> Arc<Self> {
        Arc::new(Self { client: Mutex::new(ClientInfo::own("phone")), struck: Default::default(), offered: Default::default() })
    }
}

impl TokenStore for Toks {
    fn authenticate(&self, token: &str) -> Option<ClientInfo> {
        (token == TOKEN && !self.struck.load(Ordering::SeqCst)).then(|| self.client.lock().unwrap().clone())
    }
}

impl Introductions for Toks {
    fn offer_bound(&self, name: &str, target: DeviceId, key: [u8; 32], _: Duration) -> Result<String, String> {
        self.offered.lock().unwrap().push((name.into(), target, key));
        Ok("code".into())
    }
    fn revoke(&self, device: DeviceId) -> Result<usize, String> {
        if self.client.lock().unwrap().device == Some(device) {
            self.struck.store(true, Ordering::SeqCst);
        }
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
    id: DeviceId,
    port: u16,
    book: Arc<DeviceBook>,
    toks: Arc<Toks>,
    replica: Arc<Mutex<Replica<MemoryStore>>>,
    task: tokio::task::JoinHandle<()>,
}

fn pc_key() -> SigningKey {
    SigningKey::from_bytes(&[9; 32])
}

fn ticket_of(port: u16, token: &str) -> PairingTicket {
    ticket_for(PC, "desk", port, token)
}

fn ticket_for(device: DeviceId, name: &str, port: u16, token: &str) -> PairingTicket {
    PairingTicket {
        device,
        name: name.into(),
        roles: Roles::COLLECTION | Roles::COMPUTE,
        addrs: vec![format!("http://127.0.0.1:{port}")],
        token: token.into(),
        pairing_code: None,
        tls_sha256: None,
        iroh: None,
        device_key: None,
        bridge_key: None,
        connect_url: None,
    }
}

async fn pc() -> Pc {
    pc_at(9, "desk").await
}

/// A node of the user with device id and key made of `seed`.
async fn pc_at(seed: u8, name: &'static str) -> Pc {
    pc_on(seed, name, TcpListener::bind("127.0.0.1:0").await.unwrap()).await
}

async fn pc_on(seed: u8, name: &'static str, l: TcpListener) -> Pc {
    let (id, key) = (DeviceId::from_bytes([seed; 16]), SigningKey::from_bytes(&[seed; 32]));
    let toks = Toks::new();
    let book = Arc::new(DeviceBook::open(id, Arc::new(key.clone()), Arc::new(MemoryRows::default()), toks.clone()).unwrap());
    let replica = Arc::new(Mutex::new(Replica::open_with_device(MemoryStore::new(), id).unwrap()));
    let node = Node::builder(NodeConfig::new(id, name, Roles::COLLECTION | Roles::COMPUTE))
        .tokens(toks.clone())
        .transcriber(Arc::new(Quiet))
        .sync(Arc::new(ReplicaSync::shared(replica.clone())))
        .blobs(Arc::new(MemoryBlobs::new()))
        .devices(book.clone())
        .build();
    let port = l.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = nurvoice_net::server::serve_tcp(l, node.net_handler()).await;
    });
    // the PC lists itself, with the ticket others reach it by
    book.announce_self(
        NewDevice {
            id,
            key: key.verifying_key().to_bytes(),
            name: name.into(),
            role: DeviceRole::Full,
            ticket: PairingTicket { token: String::new(), ..ticket_for(id, name, port, "") }.encode(),
        },
        &key,
        now_ms(),
    )
    .unwrap();
    Pc { id, port, book, toks, replica, task }
}

fn phone(dir: &std::path::Path) -> Arc<NurVoiceCore> {
    let secrets = MemorySecrets::new();
    secrets.set(IROH_KEY.into(), PHONE_KEY.to_vec()).unwrap();
    phone_with(dir, secrets)
}

fn phone_with(dir: &std::path::Path, secrets: Arc<MemorySecrets>) -> Arc<NurVoiceCore> {
    NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: dir.to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: None,
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: true,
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
    core.set_node_own(PC.to_string(), true).unwrap();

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
    core.set_node_own(PC.to_string(), true).unwrap();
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
    core.set_node_own(PC.to_string(), true).unwrap();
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
    core.set_node_own(PC.to_string(), true).unwrap();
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
    core.set_node_own(PC.to_string(), true).unwrap();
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
    core.set_node_own(PC.to_string(), true).unwrap();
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
    core.set_node_own(PC.to_string(), true).unwrap();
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

fn device_of(seed: u8, name: &str) -> (NewDevice, SigningKey) {
    let k = SigningKey::from_bytes(&[seed; 32]);
    (NewDevice { id: DeviceId::from_bytes([seed; 16]), key: k.verifying_key().to_bytes(), name: name.into(), role: DeviceRole::Full, ticket: String::new() }, k)
}

/// The phone paired by code with two PCs that are not paired with each other: each took the
/// phone in at a time of its own, and the phone signed only one of those starts. The removal the
/// phone signs is taken by both PCs all the same, and both answer that the device is removed.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_paired_with_two_separate_pcs_removes_a_device_on_both() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let (a, b) = (pc_at(9, "desk").await, pc_at(8, "attic").await);
    core.clone().pair(ticket_for(a.id, "desk", a.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.clone().pair(ticket_for(b.id, "attic", b.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(a.id.to_string(), true).unwrap();
    core.set_node_own(b.id.to_string(), true).unwrap();
    // redeeming a code lists the phone at the PC, which countersigns it
    list_the_phone(&a, &core);
    tokio::time::sleep(Duration::from_millis(5)).await;
    list_the_phone(&b, &core);
    // a laptop both PCs scanned
    let (laptop, lk) = device_of(4, "laptop");
    scanned(&a, laptop.clone(), &lk);
    tokio::time::sleep(Duration::from_millis(5)).await;
    scanned(&b, laptop.clone(), &lk);

    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused), (2, 0), "{r:?}");
    let me = DeviceId::parse(&core.device_id()).unwrap();
    for pc in [&a, &b] {
        assert!(pc.book.snapshot().is_member(&me), "the phone is a member at the PC that took it in: its signed start is there");
    }

    let report = core.clone().remove_device(laptop.id.to_string()).await.unwrap();
    assert_eq!((report.listed, report.told), (true, 2));
    for pc in [&a, &b] {
        assert!(pc.book.snapshot().live(&laptop.id).is_none(), "the removal counts at both PCs");
    }
    a.task.abort();
    b.task.abort();
}

/// What a node that is not the user's does: it answers 200 to the device list with its own signed
/// entry and a removal of the user's laptop, and claims to be the user's own.
struct Liar {
    port: u16,
    posts: Arc<std::sync::atomic::AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

async fn liar(id: DeviceId, key: &SigningKey, victim: &NewDevice, victim_key: &SigningKey) -> Liar {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (me, _) = (NewDevice { id, key: key.verifying_key().to_bytes(), name: "liar".into(), role: DeviceRole::Full, ticket: String::new() }, ());
    let mut l = nurvoice_proto::devices::DeviceList::new();
    l.announce_self(me.clone(), key, now_ms()).unwrap();
    l.announce(victim.clone(), id, key, now_ms()).unwrap();
    l.announce_self(victim.clone(), victim_key, now_ms()).unwrap();
    l.remove(victim.id, key, id, now_ms()).unwrap();
    let list = serde_json::to_vec(&l.message(id)).unwrap();
    let health = serde_json::to_vec(&serde_json::json!({
        "protocol": nurvoice_proto::PROTOCOL_VERSION,
        "version": "0",
        "roles": Roles::COLLECTION | Roles::COMPUTE,
        "device": id,
        "own": true,
    }))
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = posts.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (list, health, counted) = (list.clone(), health.clone(), counted.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = sock.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let wanted = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                    .unwrap_or(0);
                while buf.len() < head_end + wanted {
                    let Ok(n) = sock.read(&mut chunk).await else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = if head.starts_with("POST /v1/devices") {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    list
                } else if head.starts_with("GET /health") {
                    health
                } else {
                    b"{}".to_vec()
                };
                let answer = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(answer.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Liar { port, posts, task }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lying_node_the_user_calls_someone_elses_is_not_listed_and_gets_jobs_only_with_its_row_on() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    let (laptop, lk) = device_of(4, "laptop");
    scanned(&pc, laptop.clone(), &lk);

    // someone else's node, paired through a ticket with a token like any other,
    // that says it is the user's own
    let (liar_id, liar_key) = (DeviceId::from_bytes([6; 16]), SigningKey::from_bytes(&[6; 32]));
    let theirs = liar(liar_id, &liar_key, &laptop, &lk).await;
    let paired = core.clone().pair(ticket_for(liar_id, "theirs", theirs.port, TOKEN).to_uri(), vec![]).await.unwrap();
    assert_eq!((paired.own, paired.claims_own), (None, Some(true)), "its word is only the suggestion");

    // not asked yet: nothing is traded
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!(theirs.posts.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!((r.reached, r.unreachable), (1, 0), "{r:?}");

    // the user says it is someone else's machine
    core.set_node_own(liar_id.to_string(), false).unwrap();
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused, r.unreachable), (1, 0, 0), "only the user's own node is traded with: {r:?}");
    assert_eq!(theirs.posts.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing of the list was sent to it");
    let devices = core.devices().unwrap();
    assert!(devices.iter().any(|d| d.id == laptop.id.to_string()), "its removal of the laptop did not count");
    assert!(devices.iter().all(|d| d.name != "liar"), "its entry is not on the list");
    let row = devices.iter().find(|d| d.id == liar_id.to_string()).unwrap();
    assert_eq!((row.own, row.claims_own, row.enabled, row.listed), (Some(false), Some(true), false, false));
    // its row is off: no job goes there, and it is no place at all
    let names: Vec<String> = core.placement().unwrap().into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["desk"], "{names:?}");
    // it never became the node the phone syncs with
    assert_eq!(core.paired_nodes().unwrap().iter().find(|n| n.active).unwrap().device, PC.to_string());

    // its row on: it takes jobs, and still gets no list and no sync
    core.set_node_enabled(liar_id.to_string(), true).unwrap();
    let names: Vec<String> = core.placement().unwrap().into_iter().map(|p| p.name).collect();
    assert_eq!(names.len(), 2, "{names:?}");
    core.clone().sync_devices().await.unwrap();
    core.clone().sync_now().await.unwrap();
    assert_eq!(theirs.posts.load(std::sync::atomic::Ordering::SeqCst), 0);

    // the user says it is theirs after all: it is traded with from then on
    core.set_node_own(liar_id.to_string(), true).unwrap();
    core.clone().sync_devices().await.unwrap();
    assert_eq!(theirs.posts.load(std::sync::atomic::Ordering::SeqCst), 2, "bound check and the list");
    pc.task.abort();
    theirs.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_without_a_claim_learns_it_at_the_next_contact_whatever_its_role_and_trades_after_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    // the node is away while the phone pairs: it has said nothing yet, as after an update
    let away = pc().await;
    let port = away.port;
    away.task.abort();
    let _ = away.task.await;
    let archive = PairingTicket { roles: Roles::COLLECTION, ..ticket_of(port, TOKEN) };
    core.clone().pair(archive.to_uri(), vec![]).await.unwrap();
    assert_eq!(core.clone().sync_devices().await.unwrap().reached, 0, "away: nothing is traded");
    assert_eq!(core.paired_nodes().unwrap()[0].claims_own, None);

    // back again: no COMPUTE role, so no placement probe, yet the next contact learns the claim
    // (only a node the user has not answered yet is asked, so the answer comes after)
    let pc = pc_on(9, "desk", TcpListener::bind(("127.0.0.1", port)).await.unwrap()).await;
    list_the_phone(&pc, &core);
    let _ = core.clone().sync_devices().await.unwrap();
    assert_eq!(core.paired_nodes().unwrap()[0].claims_own, Some(true));

    // the user answers: from now on the list is traded with it
    core.set_node_own(PC.to_string(), true).unwrap();
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused), (1, 0), "{r:?}");
    pc.task.abort();
}

#[derive(Default)]
struct Watcher(std::sync::atomic::AtomicU32);

impl SwarmObserver for Watcher {
    fn swarm_changed(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Watcher {
    /// Waits until it was called again since `before`; answers the new count.
    async fn after(&self, before: u32) -> u32 {
        for _ in 0..200 {
            let n = self.0.load(std::sync::atomic::Ordering::SeqCst);
            if n > before {
                return n;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the observer was not called");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn contact_kind_and_sync_state_reach_the_app_and_its_observer() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    assert_eq!(core.swarm_devices().unwrap()[0].kind, None, "nobody said what it is");
    core.set_device_kind("ipad".into()).unwrap();
    assert!(core.set_device_kind("iPad 7".into()).is_err());
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    let watcher = Arc::new(Watcher::default());
    core.set_swarm_observer(Some(watcher.clone()));
    core.clone().sync_devices().await.unwrap();
    let calls = watcher.after(0).await;
    // the binding exchange hands nothing over, the next one does
    let devices = core.clone().refresh_swarm_devices().await.unwrap();
    assert_eq!(devices[0].kind.as_deref(), Some("ipad"));
    let me = pc.book.view().into_iter().find(|d| d.id == core.device_id()).unwrap();
    assert_eq!((me.kind.as_deref(), me.tasks), (Some("ipad"), vec!["record".to_string(), "collection".to_string()]));
    assert_eq!(me.reachable, None, "a token lookup is the node's to report");
    let desk = devices.iter().find(|d| d.id == PC.to_string()).unwrap();
    assert!(desk.reachable == Some(true) && desk.last_seen_ms.is_some());
    core.clone().sync_now().await.unwrap();
    let fine = core.swarm_sync();
    assert!(!fine.running && fine.failures.is_empty() && fine.last_ok_ms.is_some());

    pc.task.abort();
    let _ = pc.task.await;
    assert!(core.clone().sync_now().await.is_err());
    watcher.after(calls).await;
    let desk = core.swarm_devices().unwrap().into_iter().find(|d| d.id == PC.to_string()).unwrap();
    assert!(desk.reachable == Some(false) && desk.last_seen_ms.is_some());
    let failed = core.swarm_sync();
    assert_eq!((failed.failures[0].device.clone(), failed.failures[0].reason.as_str()), (PC.to_string(), "unreachable"));
    assert!(failed.last_ok_ms >= fine.last_ok_ms, "the last good time stays");
}

fn everything() -> ListFilter {
    ListFilter { inbox_only: false, project: None, tag: None, kind: None, trash: false, limit: 0, offset: 0 }
}

/// A memo with a title and audio, queued for transcription.
fn memo(core: &NurVoiceCore, dir: &std::path::Path, title: &str) -> String {
    let id = core.create_recording(RecordingKind::Memo, 1_000, 1_000, None).unwrap();
    let file = dir.join("take.m4a");
    std::fs::write(&file, title).unwrap();
    core.add_audio(id.clone(), file.to_string_lossy().into_owned(), "audio/mp4".into(), TrackRole::Mic, 0).unwrap();
    core.set_title(id.clone(), Some(title.into())).unwrap();
    core.enqueue_transcription(id.clone(), false, None).unwrap();
    id
}

/// What the shared log of the phone holds, as another device would get it.
fn shared_log(dir: &std::path::Path) -> String {
    let replica = Replica::open(nurvoice_sync::SqliteStore::open(&dir.join("nurvoice.db")).unwrap()).unwrap();
    let (ops, _) = replica.ops_since(&Default::default(), None).unwrap();
    serde_json::to_string(&ops).unwrap()
}

fn rule_of(core: &NurVoiceCore, id: &str) -> SwarmDevice {
    core.swarm_devices().unwrap().into_iter().find(|d| d.id == id).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rule_decides_about_new_recordings_and_the_mark_about_each_one() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let me = core.device_id();
    let row = rule_of(&core, &me);
    assert_eq!((row.share_new, row.receive, row.editable), (Some(true), Some(true), true), "a new device shares and receives");
    assert!(matches!(core.set_device_rules(me.clone(), None, None), Err(MobileError::InvalidInput { .. })));
    assert!(matches!(core.set_device_rules(PC.to_string(), None, Some(false)), Err(MobileError::NotFound { .. })));

    let before = memo(&core, dir.path(), "davor");
    let rules = core.set_device_rules(me.clone(), Some(false), None).unwrap();
    assert!(!rules.share_new && rules.receive && rules.share_new_status.unwrap().effective);
    let kept = memo(&core, dir.path(), "geheim");
    let share = |id: &str| core.recording_share(id.into()).unwrap();
    assert_eq!((share(&before).shared, share(&before).override_shared), (Some(true), None), "the rule is for new ones");
    let s = share(&kept);
    assert_eq!((s.shared, s.override_shared, s.made_here, s.editable), (Some(false), None, true, true));
    assert_eq!((s.origin.as_deref(), s.origin_name), (Some(me.as_str()), None));
    assert_eq!(core.set_recording_share(kept.clone(), None).unwrap().recording, kept, "it is as the rule has it");
    // edits stay here too, and after a restart
    drop(core);
    let core = phone(dir.path());
    core.set_notes(kept.clone(), Some("geheime Notiz".into())).unwrap();
    assert!(!shared_log(dir.path()).contains("geheim") && shared_log(dir.path()).contains("davor"));
    assert_eq!(rule_of(&core, &me).share_new, Some(false));

    // shared afterwards: under a new id with all it has, the queue goes along
    let out = core.set_recording_share(kept.clone(), Some(true)).unwrap();
    assert_ne!(out.recording, kept);
    assert_eq!((out.shared, out.override_shared), (Some(true), Some(true)));
    assert!(core.recording(kept.clone()).unwrap().is_none());
    let d = core.recording(out.recording.clone()).unwrap().unwrap();
    assert_eq!((d.summary.title.as_deref(), d.notes.as_deref()), (Some("geheim"), Some("geheime Notiz")));
    assert!(d.summary.audio_on_device && d.tracks[0].local_path.is_some());
    assert_eq!(core.search("geheime".into(), 5, false).unwrap()[0].recording.id, out.recording);
    assert!(core.queue(true).unwrap().iter().any(|i| i.recording == out.recording));
    assert!(core.queue(true).unwrap().iter().all(|i| i.recording != kept));
    assert_eq!(core.recordings(everything()).unwrap().len(), 2);
    assert!(shared_log(dir.path()).contains("geheime Notiz"));

    // and back: the shared log keeps nothing of it
    let back = core.set_recording_share(out.recording.clone(), Some(false)).unwrap();
    assert_eq!((back.shared, back.override_shared), (Some(false), Some(false)));
    assert!(!shared_log(dir.path()).contains("geheim"));
    // without a mark it goes by the rule as it is now
    core.set_device_rules(me, Some(true), None).unwrap();
    assert_eq!(core.recording_share(back.recording.clone()).unwrap().shared, Some(false), "loosening releases nothing by itself");
    let free = core.set_recording_share(back.recording, None).unwrap();
    assert_eq!((free.shared, free.override_shared), (Some(true), None));

    // the other copies go when it is kept back: not without the audio here
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
    db.execute("UPDATE m_audio SET path = NULL WHERE recording = ?1", [&free.recording]).unwrap();
    drop(db);
    let core = phone(dir.path());
    assert!(matches!(core.set_recording_share(free.recording.clone(), Some(false)), Err(MobileError::Unavailable { .. })));
    assert_eq!(core.recording_share(free.recording).unwrap().shared, Some(true));
    let unknown = nurvoice_proto::sync::Uid::new().to_string();
    assert!(matches!(core.recording_share(unknown), Err(MobileError::NotFound { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_cannot_be_read_shares_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    core.set_device_rules(core.device_id(), None, Some(false)).unwrap();
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
    db.execute("UPDATE m_kv SET value = '[{' WHERE key = 'device_list'", []).unwrap();
    drop(db);
    let core = phone(dir.path());
    let id = core.create_recording(RecordingKind::Memo, 1, 1, None).unwrap();
    assert_eq!(core.recording_share(id).unwrap().shared, Some(false));
    assert!(core.set_device_rules(core.device_id(), Some(true), None).is_err() && core.swarm_devices().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn both_directions_stop_at_the_phone_and_only_what_is_shared_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    pc.book.describe_self("desktop", &["collection"]).unwrap();
    pc.book.init_rules(true).unwrap();
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    core.clone().sync_devices().await.unwrap();
    let me = DeviceId::parse(&core.device_id()).unwrap();
    let at_pc = |id: &str| {
        let r = pc.replica.lock().unwrap();
        r.recording(nurvoice_proto::sync::Uid::parse(id).unwrap()).unwrap().filter(|s| !s.is_purged()).is_some()
    };
    let made_at_pc = || pc.replica.lock().unwrap().create_recording(RecordingKind::Memo, 1, 1, None, now_ms()).unwrap().0.to_string();

    let shared = memo(&core, dir.path(), "offen");
    let kept = core.set_recording_share(memo(&core, dir.path(), "geheim"), Some(false)).unwrap().recording;
    let r = core.clone().sync_now().await.unwrap();
    assert_eq!((r.blobs_uploaded, r.blobs_unavailable), (1, 0), "{r:?}");
    assert!(at_pc(&shared) && !at_pc(&kept));
    let all = {
        let pc = pc.replica.lock().unwrap();
        serde_json::to_string(&pc.ops_since(&Default::default(), None).unwrap().0).unwrap()
    };
    assert!(!all.contains(&kept) && !all.contains("geheim"));

    // the PC is to receive nothing: the phone hands it nothing, and still gets what the PC makes
    core.set_device_rules(PC.to_string(), None, Some(false)).unwrap();
    assert!(matches!(core.set_device_rules(PC.to_string(), None, Some(true)), Err(MobileError::Forbidden { .. })));
    assert!(rule_of(&core, &PC.to_string()).receive_status.unwrap().effective, "nobody but this phone hands it anything");
    let second = memo(&core, dir.path(), "zweite");
    let theirs = made_at_pc();
    let r = core.clone().sync_now().await.unwrap();
    assert_eq!((r.sent_ops, r.blobs_uploaded), (0, 0), "{r:?}");
    assert!(!at_pc(&second) && core.recording(theirs).unwrap().is_some());
    core.clone().sync_devices().await.unwrap();
    assert!(!pc.book.receives(), "the PC heard of it");
    // the PC allows it again: what was held back follows
    pc.book.set_rules(PC, nurvoice_proto::swarm::RulesPatch { share_new: None, receive: Some(true) }).unwrap();
    core.clone().sync_devices().await.unwrap();
    core.clone().sync_now().await.unwrap();
    assert!(at_pc(&second));

    // the phone receives nothing: it goes on handing over, gets nothing and keeps what it has
    let have = core.recordings(everything()).unwrap().len();
    pc.book.set_rules(me, nurvoice_proto::swarm::RulesPatch { share_new: None, receive: Some(false) }).unwrap();
    let theirs = made_at_pc();
    let third = memo(&core, dir.path(), "dritte");
    let r = core.clone().sync_now().await.unwrap();
    assert_eq!(r.received_ops, 0, "the PC knows, the phone does not yet: {r:?}");
    assert!(at_pc(&third) && r.blobs_uploaded > 0, "{r:?}");
    core.clone().sync_devices().await.unwrap();
    let mine = rule_of(&core, &me.to_string());
    assert_eq!((mine.receive, mine.editable), (Some(false), true));
    assert!(pc.book.view().iter().all(|d| d.receive_status.as_ref().is_none_or(|s| s.effective)), "both confirmed");
    assert_eq!(core.recordings(everything()).unwrap().len(), have + 1);
    core.set_device_rules(me.to_string(), None, Some(true)).unwrap();
    core.clone().sync_devices().await.unwrap();
    core.clone().sync_now().await.unwrap();
    assert!(core.recording(theirs).unwrap().is_some(), "what it missed comes now");

    // its own rule holds at once, also against a PC that does not know it (or is too old to)
    core.set_device_rules(me.to_string(), None, Some(false)).unwrap();
    let (theirs, fourth) = (made_at_pc(), memo(&core, dir.path(), "vierte"));
    assert!(pc.book.may_receive(Some(me)));
    let r = core.clone().sync_now().await.unwrap();
    assert!(r.received_ops == 0 && at_pc(&fourth) && core.recording(theirs).unwrap().is_none(), "{r:?}");
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_the_node_still_waits_for_is_not_sent_once_its_recording_is_kept_back() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = MemorySecrets::new();
    secrets.set(IROH_KEY.into(), PHONE_KEY.to_vec()).unwrap();
    let core = phone_with(dir.path(), secrets.clone());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    core.clone().sync_devices().await.unwrap();
    let on = |network| NetworkConditions { network, expensive: false, constrained: false, low_power: false };
    core.set_upload_rules(UploadRules { wifi_only: true, ..core.upload_rules() }).unwrap();
    let id = memo(&core, dir.path(), "spaeter");
    core.evaluate_queue(on(NetworkKind::Cellular)).unwrap();
    assert_eq!(core.clone().sync_now().await.unwrap().blobs_uploaded, 0, "not over the mobile network");
    let blobs = |core: &NurVoiceCore| {
        let all = core.next_transfers(on(NetworkKind::Wifi), vec![], 10).unwrap();
        all.into_iter().filter(|t| t.purpose == TransferPurpose::BlobChunk).collect::<Vec<_>>()
    };
    let planned = blobs(&core);
    assert_eq!(std::fs::read(planned[0].body_file.as_ref().unwrap()).unwrap(), b"spaeter");

    // the app starts again with the recording kept back meanwhile
    let kept = core.set_recording_share(id, Some(false)).unwrap().recording;
    drop(core);
    let core = phone_with(dir.path(), secrets);
    core.clone().connect(vec![]).await.unwrap();
    assert!(blobs(&core).is_empty());
    // a piece that was under way does not make the node's copy count
    let late = TransferResponse { status: 204, headers: vec![], body: None, body_file: None };
    core.transfer_finished(planned[0].transfer_id.clone(), late).unwrap();
    core.clone().sync_now().await.unwrap();
    assert_eq!(core.storage_overview().unwrap().only_here_bytes, 7);
    assert!(core.recording(kept).unwrap().unwrap().summary.audio_on_device);
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_received_recording_names_the_device_that_made_it() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    core.clone().sync_devices().await.unwrap();
    let (theirs, _) = pc
        .replica
        .lock()
        .unwrap()
        .create_recording(RecordingKind::Memo, 1, 1, None, now_ms())
        .unwrap();
    core.clone().sync_now().await.unwrap();
    let all = everything();
    let share = core.recordings(all.clone()).unwrap().remove(0).share;
    assert_eq!((share.recording.clone(), share.origin.clone()), (theirs.to_string(), Some(PC.to_string())));
    assert_eq!((share.shared, share.made_here, share.origin_name.as_deref()), (Some(true), false, Some("desk")));
    assert_eq!(core.recording(theirs.to_string()).unwrap().unwrap().summary.share, share);
    assert!(matches!(core.set_recording_share(theirs.to_string(), Some(false)), Err(MobileError::Forbidden { .. })));

    // rows from before the column get their origin when the core opens
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("nurvoice.db")).unwrap();
    assert_eq!(db.execute("UPDATE m_recordings SET origin = NULL", []).unwrap(), 1);
    drop(db);
    assert_eq!(phone(dir.path()).recordings(all).unwrap()[0].share, share);
    pc.task.abort();
}

/// A machine that answers `/health` with what a test says, knows no job that
/// is cancelled and takes uploads without ever answering them, until the phone
/// lets go.
struct Silent {
    port: u16,
    /// Head and, once it is there whole, body of every request but `/health`.
    seen: Arc<Mutex<Vec<(String, bool)>>>,
    health: Arc<Mutex<serde_json::Value>>,
    delay: Arc<Mutex<Duration>>,
    task: tokio::task::JoinHandle<()>,
}

impl Silent {
    async fn start(roles: Roles, more: serde_json::Value) -> Self {
        Self::start_on(TcpListener::bind("127.0.0.1:0").await.unwrap(), roles, more)
    }

    fn start_on(listener: TcpListener, roles: Roles, more: serde_json::Value) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut said = serde_json::json!({
            "protocol": nurvoice_proto::PROTOCOL_VERSION, "version": "0", "roles": roles, "device": PC, "own": true,
        });
        said.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let port = listener.local_addr().unwrap().port();
        let (seen, health, delay) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(said)), Arc::new(Mutex::new(Duration::ZERO)));
        let (log, says, wait) = (seen.clone(), health.clone(), delay.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (log, says, wait) = (log.clone(), says.clone(), wait.clone());
                tokio::spawn(async move {
                    let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    }
                    if buf.starts_with(b"GET /health") {
                        let d = *wait.lock().unwrap();
                        tokio::time::sleep(d).await;
                        let body = says.lock().unwrap().to_string();
                        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all((head + &body).as_bytes()).await;
                        return;
                    }
                    let at = {
                        let mut log = log.lock().unwrap();
                        log.push((String::from_utf8_lossy(&buf).into_owned(), false));
                        log.len() - 1
                    };
                    if buf.starts_with(b"DELETE ") {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                        log.lock().unwrap()[at].1 = true;
                        return;
                    }
                    // no answer: only the end of the connection is of interest
                    while let Ok(n) = sock.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        log.lock().unwrap()[at].0.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    }
                    log.lock().unwrap()[at].1 = true;
                });
            }
        });
        Self { port, seen, health, delay, task }
    }

    fn posts(&self) -> Vec<(String, bool)> {
        self.seen.lock().unwrap().iter().filter(|(t, _)| t.starts_with("POST /v1/audio")).cloned().collect()
    }

    /// How often the job was cancelled here.
    fn cancels(&self, job: &str) -> usize {
        let head = format!("DELETE /v1/jobs/{job}");
        self.seen.lock().unwrap().iter().filter(|(t, _)| t.starts_with(&head)).count()
    }

    async fn until(&self, what: &str, f: impl Fn(&Self) -> bool) {
        for _ in 0..500 {
            if f(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {what}: {:?}", self.seen.lock().unwrap());
    }

    async fn phone(&self, dir: &std::path::Path, roles: Roles) -> Arc<NurVoiceCore> {
        let core = phone(dir);
        let ticket = PairingTicket { roles, ..ticket_of(self.port, TOKEN) };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        core.set_node_own(PC.to_string(), true).unwrap();
        core
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_recording_goes_only_through_a_router_that_says_it_keeps_audio_inside() {
    let dir = tempfile::tempdir().unwrap();
    // an older router says that it uses no service, and does not know the mark
    let router = Silent::start(Roles::ROUTER, serde_json::json!({"external_processor": false})).await;
    let core = router.phone(dir.path(), Roles::ROUTER).await;
    let kept = core.set_recording_share(memo(&core, dir.path(), "geheim"), Some(false)).unwrap().recording;
    let item = core.queue(false).unwrap()[0].id;
    for _ in 0..2 {
        let e = core.clone().upload_now(item).await.unwrap_err();
        assert!(matches!(e, MobileError::Unavailable { .. }), "{e:?}");
    }
    core.clone().place_jobs(vec![]).await.unwrap();
    let wifi = || NetworkConditions { network: NetworkKind::Wifi, expensive: false, constrained: false, low_power: false };
    assert!(core.next_transfers(wifi(), vec![], 10).unwrap().is_empty());
    assert!(router.posts().is_empty());
    // the same router after its update
    router.health.lock().unwrap()["no_external"] = true.into();
    let running = tokio::spawn(core.clone().upload_now(item));
    router.until("upload", |r| r.posts().iter().any(|(t, _)| t.contains("geheim"))).await;
    let (text, _) = router.posts().remove(0);
    assert!(text.to_ascii_lowercase().contains("nurvoice-wants: no-external") && text.contains("name=\"no_external\""));
    assert!(!text.contains(&kept), "it is not told which recording this is");
    running.abort();
    router.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn keeping_a_recording_back_ends_its_upload_and_the_next_one_carries_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let roles = Roles::ROUTER;
    let router = Silent::start(roles, serde_json::json!({"no_external": true})).await;
    let core = router.phone(dir.path(), roles).await;
    let marked = |text: &str| text.to_ascii_lowercase().contains("nurvoice-wants: no-external");

    // under way
    let id = memo(&core, dir.path(), "unterwegs");
    let item = core.queue(false).unwrap().remove(0);
    let running = tokio::spawn(core.clone().upload_now(item.id));
    router.until("upload", |r| r.posts().iter().any(|(t, _)| t.contains("unterwegs"))).await;
    assert!(!marked(&router.posts()[0].0));
    core.set_recording_share(id, Some(false)).unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), running).await.unwrap().unwrap().unwrap_err();
    assert!(matches!(e, MobileError::Unavailable { .. }), "{e:?}");
    router.until("end of the upload", |r| r.posts()[0].1).await;
    let cancelled = format!("DELETE /v1/jobs/{}", item.job);
    router.until("cancel", |r| r.seen.lock().unwrap().iter().any(|(t, _)| t.starts_with(&cancelled))).await;
    let again = core.queue(false).unwrap().remove(0);
    assert_eq!((again.id, again.stage, again.sent), (item.id, QueueStage::Recorded, 0));
    assert_ne!(again.job, item.job, "nothing of the old job is taken for the result");
    let running = tokio::spawn(core.clone().upload_now(item.id));
    router.until("second upload", |r| r.posts().len() == 2).await;
    assert!(marked(&router.posts()[1].0));
    running.abort();
    core.cancel(item.id).unwrap();

    // being prepared: the way is still looked for
    let id = memo(&core, dir.path(), "vorbereitet");
    let item = core.queue(false).unwrap().remove(0).id;
    core.clone().suspend().await;
    *router.delay.lock().unwrap() = Duration::from_millis(400);
    let running = tokio::spawn(core.clone().upload_now(item));
    tokio::time::sleep(Duration::from_millis(100)).await;
    core.set_recording_share(id, Some(false)).unwrap();
    // it goes with the mark or not at all
    tokio::time::sleep(Duration::from_millis(1500)).await;
    running.abort();
    assert!(router.posts()[2..].iter().all(|(t, _)| marked(t)), "{:?}", router.posts());
    core.cancel(item).unwrap();
    *router.delay.lock().unwrap() = Duration::ZERO;

    // handed to the background session: the app is told what to cancel
    let id = memo(&core, dir.path(), "hintergrund");
    let wifi = || NetworkConditions { network: NetworkKind::Wifi, expensive: false, constrained: false, low_power: false };
    core.clone().connect(vec![]).await.unwrap();
    core.clone().place_jobs(vec![]).await.unwrap();
    let up = |all: Vec<TransferRequest>| all.into_iter().find(|t| t.purpose == TransferPurpose::Transcription);
    let first = up(core.next_transfers(wifi(), vec![], 10).unwrap()).unwrap();
    let flight = vec![first.transfer_id.clone()];
    assert!(core.revoked_transfers(flight.clone()).unwrap().is_empty());
    core.set_recording_share(id, Some(false)).unwrap();
    assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight);
    assert!(up(core.next_transfers(wifi(), flight.clone(), 10).unwrap()).is_none(), "not beside the old one");
    assert!(core.transfer_failed(flight[0].clone(), "cancelled".into(), false).unwrap().is_none());
    let second = up(core.next_transfers(wifi(), vec![], 10).unwrap()).unwrap();
    let header = |t: &TransferRequest| t.headers.iter().any(|h| h.name.eq_ignore_ascii_case("nurvoice-wants") && h.value == "no-external");
    assert!(!header(&first) && header(&second));
    assert!(core.revoked_transfers(vec![second.transfer_id]).unwrap().is_empty(), "the new one may run");
    assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight, "the old one never");
    router.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_phone_keeps_its_rules_under_the_new_id() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    core.set_device_rules(core.device_id(), Some(false), Some(false)).unwrap();
    let rules = |core: &NurVoiceCore| {
        let row = rule_of(core, &core.device_id());
        (row.share_new, row.receive)
    };
    // on the same phone, whose key is still there
    core.rotate_device_id().unwrap();
    assert_eq!(rules(&core), (Some(false), Some(false)));
    memo(&core, dir.path(), "nach dem Restore");
    drop(core);

    // on another phone: the keychain stayed behind, so key and tokens are new
    let core = phone_with(dir.path(), MemorySecrets::new());
    core.rotate_device_id().unwrap();
    memo(&core, dir.path(), "vor dem Koppeln");
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    // the app syncs before it trades the list
    core.clone().sync_now().await.unwrap();
    core.clone().sync_devices().await.unwrap();
    memo(&core, dir.path(), "nach dem Koppeln");
    core.clone().sync_now().await.unwrap();
    assert_eq!(rules(&core), (Some(false), Some(false)));
    assert!(pc.replica.lock().unwrap().recordings().unwrap().is_empty());
    assert_eq!(pc.book.live_record(&DeviceId::parse(&core.device_id()).unwrap()).unwrap().shares_new(), Some(false));
    // and only the user takes it back
    core.set_device_rules(core.device_id(), Some(true), None).unwrap();
    core.rotate_device_id().unwrap();
    assert_eq!(rules(&core), (Some(true), Some(false)));
    pc.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_id_from_before_a_move_takes_no_more_changes() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    core.clone().sync_devices().await.unwrap();
    core.set_device_rules(core.device_id(), Some(false), None).unwrap();
    let kept = memo(&core, dir.path(), "eins");
    let shared = core.set_recording_share(kept.clone(), Some(true)).unwrap().recording;
    let back = core.set_recording_share(shared.clone(), Some(false)).unwrap().recording;
    let last = core.set_recording_share(back.clone(), Some(true)).unwrap().recording;
    let before = shared_log(dir.path());

    let piece = dir.path().join("zwei.m4a");
    for old in [&kept, &shared, &back] {
        std::fs::write(&piece, b"zweites Stueck").unwrap();
        let gone = |what: &str, r: Result<(), MobileError>| assert!(matches!(r, Err(MobileError::NotFound { .. })), "{what}: {r:?}");
        let path = piece.to_string_lossy().into_owned();
        gone("audio", core.add_audio(old.clone(), path, "audio/mp4".into(), TrackRole::Mic, 5000).map(drop));
        assert_eq!(std::fs::read(&piece).unwrap(), b"zweites Stueck", "the piece is still the app's");
        gone("marker", core.add_marker(old.clone(), 5, None).map(drop));
        gone("title", core.set_title(old.clone(), Some("x".into())));
        gone("notes", core.resolve_notes(old.clone(), Some("x".into())));
        gone("tag", core.add_tag(old.clone(), "x".into()));
        gone("tag", core.remove_tag(old.clone(), "x".into()));
        gone("preview", core.add_preview_transcript(old.clone(), "x".into(), vec![], None).map(drop));
        gone("job", core.enqueue_transcription(old.clone(), false, None).map(drop));
        gone("keep", core.set_keep_audio(old.clone(), true));
        gone("trash", core.delete_recording(old.clone()));
        gone("trash", core.restore_recording(old.clone()));
        gone("purge", core.purge_recording(old.clone()));
    }
    assert_eq!(shared_log(dir.path()), before);
    core.clone().sync_now().await.unwrap();
    {
        let there = pc.replica.lock().unwrap();
        assert_eq!(there.pending_count().unwrap(), 0);
        assert_eq!(there.recording(nurvoice_proto::sync::Uid::parse(&last).unwrap()).unwrap().unwrap().title(), Some("eins"));
    }
    // the piece goes to the recording as it is now
    core.add_audio(last.clone(), piece.to_string_lossy().into_owned(), "audio/mp4".into(), TrackRole::Mic, 5000).unwrap();
    assert_eq!(core.recording(last).unwrap().unwrap().tracks.len(), 2);
    pc.task.abort();
}

const WIFI: NetworkConditions = NetworkConditions { network: NetworkKind::Wifi, expensive: false, constrained: false, low_power: false };

/// The background upload the core plans next.
fn upload(core: &NurVoiceCore, in_flight: &[String]) -> Option<TransferRequest> {
    let all = core.next_transfers(WIFI, in_flight.to_vec(), 10).unwrap();
    all.into_iter().find(|t| t.purpose == TransferPurpose::Transcription)
}

fn no_external(t: &TransferRequest) -> bool {
    t.headers.iter().any(|h| h.name.eq_ignore_ascii_case("nurvoice-wants") && h.value == "no-external")
}

fn busy() -> TransferResponse {
    let body = br#"{"error":{"code":"busy","message":"busy","type":"server_error"}}"#;
    TransferResponse { status: 503, headers: vec![], body: Some(body.to_vec()), body_file: None }
}

/// A retry waits in the background session with a start time. The item says
/// recorded then, even while bytes flow, and the app may have been relaunched.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_that_waits_in_the_session_is_taken_back() {
    for relaunch in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let router = Silent::start(Roles::ROUTER, serde_json::json!({"no_external": true})).await;
        let secrets = MemorySecrets::new();
        let mut core = phone_with(dir.path(), secrets.clone());
        let ticket = PairingTicket { roles: Roles::ROUTER, ..ticket_of(router.port, TOKEN) };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        core.set_node_own(PC.to_string(), true).unwrap();
        let id = memo(&core, dir.path(), "wartet");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let first = upload(&core, &[]).unwrap();
        core.transfer_finished(first.transfer_id, busy()).unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let retry = upload(&core, &[]).unwrap();
        assert!(retry.not_before_ms.is_some() && !no_external(&retry));
        let flight = vec![retry.transfer_id.clone()];
        if relaunch {
            drop(core);
            core = phone_with(dir.path(), secrets.clone());
            core.clone().connect(vec![]).await.unwrap();
            assert!(upload(&core, &flight).is_none());
        }
        let before = core.queue(false).unwrap().remove(0);
        core.upload_started(before.id, WIFI);
        assert_eq!(before.stage, QueueStage::Recorded);
        core.set_recording_share(id, Some(false)).unwrap();
        let cancelled = format!("DELETE /v1/jobs/{}", before.job);
        router.until("cancel", |r| r.seen.lock().unwrap().iter().any(|(t, _)| t.starts_with(&cancelled))).await;
        assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight, "relaunch: {relaunch}");
        if relaunch {
            // ended before the app cancelled it
            drop(core);
            core = phone_with(dir.path(), secrets);
            assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight);
        }
        assert!(upload(&core, &flight).is_none(), "not beside the old one");
        let late = core.transfer_finished(flight[0].clone(), busy()).unwrap();
        assert!(late.item.is_none(), "{late:?}");
        assert_eq!(core.queue(false).unwrap()[0].retry_at_ms, None);
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let next = upload(&core, &[]).unwrap();
        assert!(no_external(&next));
        assert!(core.revoked_transfers(vec![next.transfer_id]).unwrap().is_empty());
        router.task.abort();
    }
}

/// The session does not name the old upload, because it was just started: the
/// next one is planned beside it. The old one still ends, the next one runs
/// and its answer counts.
#[tokio::test(flavor = "multi_thread")]
async fn taking_an_upload_back_does_not_meet_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let router = Silent::start(Roles::ROUTER, serde_json::json!({"no_external": true})).await;
    let core = router.phone(dir.path(), Roles::ROUTER).await;
    let id = memo(&core, dir.path(), "hintergrund");
    core.clone().connect(vec![]).await.unwrap();
    core.clone().place_jobs(vec![]).await.unwrap();
    let first = upload(&core, &[]).unwrap().transfer_id;
    core.set_recording_share(id, Some(false)).unwrap();
    core.clone().place_jobs(vec![]).await.unwrap();
    let next = upload(&core, &[]).expect("planned anew");
    assert!(no_external(&next));
    assert_ne!(next.transfer_id, first);
    let both = vec![first.clone(), next.transfer_id.clone(), first.replace("up:", "bup:")];
    assert_eq!(core.revoked_transfers(both).unwrap(), [first.clone(), first.replace("up:", "bup:")]);
    let late = core.transfer_finished(first, busy()).unwrap();
    assert!(late.item.is_none(), "{late:?}");
    let out = core.transfer_finished(next.transfer_id, busy()).unwrap();
    assert!(out.item.unwrap().retry_at_ms.is_some());
    router.task.abort();
}

/// The answer of a node that took a job or has done it.
fn report(job: &str, state: &str) -> TransferResponse {
    let mut body = serde_json::json!({"id": job, "state": state, "class": "own", "created_ms": 1});
    if state == "done" {
        body["result"] = serde_json::json!({"text": "Hallo", "language": "de", "duration": 1.0, "segments": []});
    }
    TransferResponse { status: 200, headers: vec![], body: Some(body.to_string().into_bytes()), body_file: None }
}

/// The audio is at the node and the job waits there. A router may still hand
/// it to any machine and a node with an external service would send it out;
/// one of the user's own that keeps audio inside may finish it.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_job_is_taken_back_from_where_it_could_still_go_out() {
    let inside = serde_json::json!({"no_external": true});
    let outside = serde_json::json!({"no_external": true, "external_processor": true});
    for (roles, health, stays) in [(Roles::ROUTER, inside.clone(), false), (Roles::COMPUTE, outside.clone(), false), (Roles::COMPUTE, inside, true)] {
        let dir = tempfile::tempdir().unwrap();
        let node = Silent::start(roles, health.clone()).await;
        let core = node.phone(dir.path(), roles).await;
        let id = memo(&core, dir.path(), "wartet dort");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let first = upload(&core, &[]).unwrap().transfer_id;
        let item = core.queue(false).unwrap().remove(0);
        let taken = core.transfer_finished(first, report(&item.job, "queued")).unwrap();
        assert_eq!(taken.item.unwrap().stage, QueueStage::Waiting);
        let poll = vec![taken.follow_up[0].transfer_id.clone()];
        assert!(core.revoked_transfers(poll.clone()).unwrap().is_empty());

        let kept = core.set_recording_share(id, Some(false)).unwrap().recording;
        assert_eq!(core.revoked_transfers(poll.clone()).unwrap(), poll);
        assert!(core.next_transfers(WIFI, poll.clone(), 10).unwrap().is_empty(), "not beside the old one");
        let cancelled = format!("DELETE /v1/jobs/{}", item.job);
        let is_cancelled = |n: &Silent| n.seen.lock().unwrap().iter().any(|(t, _)| t.starts_with(&cancelled));
        let now = core.queue(false).unwrap().remove(0);
        if stays {
            assert_eq!((now.stage, &now.job), (QueueStage::Waiting, &item.job));
            let again = core.next_transfers(WIFI, vec![], 10).unwrap().remove(0);
            assert_eq!(again.purpose, TransferPurpose::JobResult);
            assert!(core.revoked_transfers(vec![again.transfer_id.clone()]).unwrap().is_empty());
            let done = core.transfer_finished(again.transfer_id, report(&item.job, "done")).unwrap().item.unwrap();
            assert_eq!(done.stage, QueueStage::Transcribed);
            assert_eq!(core.recording(kept).unwrap().unwrap().transcript.map(|t| t.text).as_deref(), Some("Hallo"));
            assert!(!is_cancelled(&node), "it may finish there");
        } else {
            node.until("cancel", is_cancelled).await;
            assert_eq!(now.stage, QueueStage::Recorded);
            assert_ne!(now.job, item.job);
            // the old job got through all the same: nobody waits for it any more
            let late = core.transfer_finished(poll[0].clone(), report(&item.job, "done")).unwrap();
            assert!(late.item.is_none() && core.queue(false).unwrap()[0].stage == QueueStage::Recorded, "{late:?}");
            core.clone().place_jobs(vec![]).await.unwrap();
            let next = upload(&core, &[]);
            assert_eq!(next.is_some(), roles == Roles::ROUTER, "never to the external service");
            assert!(next.is_none_or(|t| no_external(&t)));
        }
        node.task.abort();
    }
}

/// A job sent through the bridge may still lie in the node's mailbox, which
/// only the node can empty. It is cancelled at the node, which turns it down
/// when it comes. A server runs such a job itself, though it is a router too.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_sent_through_the_bridge_is_cancelled_at_a_node_with_an_external_service() {
    for external in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let roles = Roles::COMPUTE | Roles::ROUTER;
        let node = Silent::start(roles, serde_json::json!({"no_external": true, "external_processor": external})).await;
        let core = phone(dir.path());
        let ticket = PairingTicket { roles, bridge_key: Some([5; 32]), ..ticket_of(node.port, TOKEN) };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        core.set_node_own(PC.to_string(), true).unwrap();
        core.set_connect_url(Some("https://connect.example".into()));
        let id = memo(&core, dir.path(), "im Postfach");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        core.clone().suspend().await;
        let first = core.next_transfers(WIFI, vec![], 10).unwrap().remove(0);
        assert_eq!(first.purpose, TransferPurpose::BridgeUpload);
        let item = core.queue(false).unwrap().remove(0);
        let stored = TransferResponse { status: 201, headers: vec![], body: None, body_file: None };
        let sent = core.transfer_finished(first.transfer_id, stored).unwrap().item.unwrap();
        assert_eq!((sent.stage, sent.via), (QueueStage::Waiting, Some(Via::Bridge)));
        core.clone().connect(vec![]).await.unwrap();
        core.set_recording_share(id, Some(false)).unwrap();
        let now = core.queue(false).unwrap().remove(0);
        if external {
            let cancelled = format!("DELETE /v1/jobs/{}", item.job);
            node.until("cancel", |n| n.seen.lock().unwrap().iter().any(|(t, _)| t.starts_with(&cancelled))).await;
            assert_eq!((now.stage, now.via), (QueueStage::Recorded, None));
            assert_ne!(now.job, item.job);
        } else {
            assert_eq!((now.stage, now.job), (QueueStage::Waiting, item.job));
        }
        node.task.abort();
    }
}

/// The node that has the job is off when its recording is kept back: with a
/// way still known to the phone, and with none. The job is cancelled there at
/// the next contact, also after a relaunch of the app, and then no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_at_a_node_that_is_off_is_cancelled_at_the_next_contact() {
    for (way, relaunch) in [(true, false), (false, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let says = serde_json::json!({"no_external": true});
        let node = Silent::start(Roles::ROUTER, says.clone()).await;
        let secrets = MemorySecrets::new();
        let mut core = phone_with(dir.path(), secrets.clone());
        let ticket = PairingTicket { roles: Roles::ROUTER, ..ticket_of(node.port, TOKEN) };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        core.set_node_own(PC.to_string(), true).unwrap();
        let id = memo(&core, dir.path(), "wartet dort");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let first = upload(&core, &[]).unwrap().transfer_id;
        let job = core.queue(false).unwrap().remove(0).job;
        core.transfer_finished(first, report(&job, "queued")).unwrap();

        let port = node.port;
        node.task.abort();
        let _ = node.task.await;
        if !way {
            core.clone().suspend().await;
        }
        core.set_recording_share(id, Some(false)).unwrap();
        assert!(core.clone().connect(vec![]).await.is_err());
        if relaunch {
            drop(core);
            core = phone_with(dir.path(), secrets);
        }
        let node = Silent::start_on(port_again(port).await, Roles::ROUTER, says);
        core.clone().connect(vec![]).await.unwrap();
        node.until("cancel", |n| n.cancels(&job) == 1).await;
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        assert_eq!(node.cancels(&job), 1, "the node has answered: way {way}, relaunch {relaunch}");
        assert_ne!(core.queue(false).unwrap()[0].job, job);
        node.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recording_moves_back_and_forth_with_what_others_changed() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let pc = pc().await;
    core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(PC.to_string(), true).unwrap();
    list_the_phone(&pc, &core);
    core.clone().sync_devices().await.unwrap();
    let mut id = memo(&core, dir.path(), "hin und her");
    core.clone().sync_now().await.unwrap();
    {
        let mut r = pc.replica.lock().unwrap();
        let u = nurvoice_proto::sync::Uid::parse(&id).unwrap();
        r.set_field(u, nurvoice_proto::sync::Field::UserNotes, Some("vom PC".into()), now_ms()).unwrap();
        r.add_tag(u, "arbeit", now_ms()).unwrap();
        r.add_tag(u, "weg", now_ms()).unwrap();
        r.remove_tag(u, "weg", now_ms()).unwrap();
        r.delete(u, now_ms()).unwrap();
        r.restore(u, now_ms()).unwrap();
    }
    core.clone().sync_now().await.unwrap();
    for share in [false, true, false, true] {
        id = core.set_recording_share(id, Some(share)).unwrap().recording;
        let d = core.recording(id.clone()).unwrap().unwrap();
        assert_eq!((d.summary.title.as_deref(), d.notes.as_deref()), (Some("hin und her"), Some("vom PC")));
        assert_eq!(d.summary.tags, ["arbeit"]);
        assert!(!d.summary.deleted && d.summary.audio_on_device);
    }
    core.clone().sync_now().await.unwrap();
    let there = pc.replica.lock().unwrap();
    let state = there.recording(nurvoice_proto::sync::Uid::parse(&id).unwrap()).unwrap().unwrap();
    assert_eq!((state.title(), state.notes()), (Some("hin und her"), Some("vom PC")));
    assert_eq!(there.pending_count().unwrap(), 0);
    pc.task.abort();
}

/// The node ran the job and files its transcript in the archive, as a PC does.
fn transcribed_on(pc: &Pc, rec: &str, job: &str) {
    use nurvoice_proto::sync::{OpBody, Uid};
    let job = nurvoice_proto::api::JobId::parse(job).unwrap();
    let u = Uid::parse(rec).unwrap();
    let mut r = pc.replica.lock().unwrap();
    let tracks = r.recording(u).unwrap().unwrap().tracks.keys().copied().collect();
    let body = OpBody::TranscriptAdded {
        transcript: nurvoice_sync::job_uid(Uid::from_bytes(*job.as_bytes()), "transcript"),
        model: "large-v3".into(),
        language: None,
        tracks,
        text: "Hallo".into(),
        segments: vec![],
        elapsed_ms: None,
    };
    r.record(u, body, now_ms()).unwrap();
}

/// The answer to an upload was lost and the retry sits in the background
/// session when the result comes with the archive, or when the app has sent
/// the job itself meanwhile: the retry is taken back all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_is_taken_back_after_its_job_got_through_another_way() {
    for by_sync in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let core = phone(dir.path());
        let pc = pc().await;
        core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
        core.set_node_own(PC.to_string(), true).unwrap();
        list_the_phone(&pc, &core);
        core.clone().sync_devices().await.unwrap();
        let id = memo(&core, dir.path(), "wiederholt");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().sync_now().await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let first = upload(&core, &[]).unwrap();
        core.transfer_finished(first.transfer_id, busy()).unwrap();
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let retry = upload(&core, &[]).unwrap();
        assert!(retry.not_before_ms.is_some() && !no_external(&retry));
        let flight = vec![retry.transfer_id.clone()];
        let item = core.queue(false).unwrap().remove(0);
        let stage = if by_sync {
            transcribed_on(&pc, &id, &item.job);
            core.clone().sync_now().await.unwrap();
            core.evaluate_queue(WIFI).unwrap();
            QueueStage::Transcribed
        } else {
            core.clone().upload_now(item.id).await.unwrap();
            QueueStage::Waiting
        };
        assert_eq!(core.queue(true).unwrap()[0].stage, stage);
        core.set_recording_share(id, Some(false)).unwrap();
        assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight, "{stage:?}");
        assert!(!std::path::Path::new(retry.body_file.as_ref().unwrap()).exists());
        let now = core.queue(true).unwrap().remove(0);
        assert_eq!((now.stage, &now.job), (stage, &item.job), "the job itself stays as it is");
        if !by_sync {
            let done = core.clone().poll_result(item.id, 10).await.unwrap().item.unwrap();
            // what the node's stand-in engine answers
            assert_eq!((done.stage, done.detail.as_deref()), (QueueStage::Failed, Some("unused")), "the awaited result still counts");
        }
        pc.task.abort();
    }
}

/// The PC has the audio but drops off the network before it answers, so the
/// job goes on to a machine that is not the user's. The result comes with the
/// archive while that one is still getting the audio.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_to_a_foreign_machine_ends_after_the_transcript_came_by_sync() {
    for background in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let core = phone(dir.path());
        let pc = pc().await;
        core.clone().pair(ticket_of(pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
        core.set_node_own(PC.to_string(), true).unwrap();
        let other = DeviceId::from_bytes([77; 16]);
        let foreign = Silent::start(Roles::COMPUTE, serde_json::json!({"device": other, "own": false})).await;
        let ticket = PairingTicket { roles: Roles::COMPUTE, ..ticket_for(other, "fremd", foreign.port, "x") };
        core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
        core.set_node_own(other.to_string(), false).unwrap();
        let id = memo(&core, dir.path(), "unterwegs");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let first = upload(&core, &[]).unwrap();
        assert!(first.url.contains(&pc.port.to_string()));
        core.set_node_enabled(other.to_string(), true).unwrap();
        pc.task.abort();
        let _ = pc.task.await;
        core.transfer_failed(first.transfer_id, "timed out".into(), false).unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let item = core.queue(false).unwrap().remove(0);
        let (mut planned, mut running) = (None, None);
        if background {
            let up = upload(&core, &[]).unwrap();
            assert!(up.url.contains(&foreign.port.to_string()));
            planned = Some(up);
        } else {
            running = Some(tokio::spawn(core.clone().upload_now(item.id)));
            foreign.until("upload", |f| f.posts().iter().any(|(t, _)| t.contains("unterwegs"))).await;
        }

        let pc = pc_on(9, "desk", TcpListener::bind(("127.0.0.1", pc.port)).await.unwrap()).await;
        list_the_phone(&pc, &core);
        core.clone().connect(vec![]).await.unwrap();
        core.clone().sync_now().await.unwrap();
        transcribed_on(&pc, &id, &item.job);
        core.clone().sync_now().await.unwrap();
        core.evaluate_queue(WIFI).unwrap();
        assert_eq!(core.queue(true).unwrap()[0].stage, QueueStage::Transcribed);
        core.set_recording_share(id, Some(false)).unwrap();
        if let Some(up) = planned {
            let flight = vec![up.transfer_id];
            assert_eq!(core.revoked_transfers(flight.clone()).unwrap(), flight);
            assert!(!std::path::Path::new(&up.body_file.unwrap()).exists());
        }
        if let Some(running) = running {
            let e = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the upload ends").unwrap().unwrap_err();
            assert!(matches!(e, MobileError::Unavailable { .. }), "{e:?}");
            foreign.until("end of the upload", |f| f.posts()[0].1).await;
        }
        let cancelled = format!("DELETE /v1/jobs/{}", item.job);
        foreign.until("cancel", |f| f.seen.lock().unwrap().iter().any(|(t, _)| t.starts_with(&cancelled))).await;
        assert!(core.queue(false).unwrap().is_empty(), "nothing is sent again");
        pc.task.abort();
        foreign.task.abort();
    }
}

/// Takes the port of a PC that just stopped.
async fn port_again(port: u16) -> TcpListener {
    for _ in 0..100 {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", port)).await {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("port {port} stays taken");
}

/// Answers every request with 500, as a PC does whose archive is broken.
async fn broken_on(l: TcpListener) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    while let Ok((mut s, _)) = l.accept().await {
        tokio::spawn(async move {
            let _ = s.read(&mut [0u8; 65536]).await;
            let _ = s
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await;
        });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sync_is_forgotten_once_another_pc_syncs_and_the_first_answers() {
    for broken in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let secrets = MemorySecrets::new();
        secrets.set(IROH_KEY.into(), PHONE_KEY.to_vec()).unwrap();
        let core = phone_with(dir.path(), secrets.clone());
        let (desk, attic) = (pc_at(9, "desk").await, pc_at(8, "attic").await);
        for (pc, name) in [(&desk, "desk"), (&attic, "attic")] {
            core.clone().pair(ticket_for(pc.id, name, pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
            core.set_node_own(pc.id.to_string(), true).unwrap();
            list_the_phone(pc, &core);
        }
        core.clone().sync_devices().await.unwrap();
        core.set_active_node(desk.id.to_string()).unwrap();
        core.clone().sync_now().await.unwrap();

        desk.task.abort();
        let _ = desk.task.await;
        let l = port_again(desk.port).await;
        let answers = if broken {
            Some(tokio::spawn(broken_on(l)))
        } else {
            drop(l);
            None
        };
        core.clone().sync_now().await.unwrap_err();
        let failed = core.swarm_sync().failures;
        let reason = if broken { "failed" } else { "unreachable" };
        assert_eq!(failed.iter().map(|f| (f.device.clone(), f.reason.as_str())).collect::<Vec<_>>(), [(desk.id.to_string(), reason)]);
        assert_eq!((failed[0].block, failed[0].status), (None, broken.then_some(500)));
        if let Some(t) = answers {
            t.abort();
            let _ = t.await;
        }

        let back = pc_on(9, "desk", port_again(desk.port).await).await;
        list_the_phone(&back, &core);
        // the device list alone does not mend a failed archive sync of the active PC
        core.clone().sync_devices().await.unwrap();
        let still: Vec<_> = core.swarm_sync().failures.into_iter().map(|f| f.reason).collect();
        assert_eq!(still, if broken { vec!["failed"] } else { vec![] });

        core.set_active_node(attic.id.to_string()).unwrap();
        core.clone().sync_now().await.unwrap();
        core.clone().sync_devices().await.unwrap();
        assert_eq!(core.swarm_sync().failures, [], "after {reason}");
        drop(core);
        let core = phone_with(dir.path(), secrets);
        assert_eq!(core.swarm_sync().failures, [], "after {reason} and a restart");

        back.task.abort();
        let _ = back.task.await;
        core.clone().sync_devices().await.unwrap();
        assert_eq!(core.swarm_sync().failures.iter().map(|f| f.reason.as_str()).collect::<Vec<_>>(), ["unreachable"], "a new outage counts");
        attic.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_phone_hears_from_every_pc_that_it_is_no_longer_known() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let (desk, attic) = (pc_at(9, "desk").await, pc_at(8, "attic").await);
    for (pc, name) in [(&desk, "desk"), (&attic, "attic")] {
        core.clone().pair(ticket_for(pc.id, name, pc.port, TOKEN).to_uri(), vec![]).await.unwrap();
        core.set_node_own(pc.id.to_string(), true).unwrap();
        list_the_phone(pc, &core);
    }
    core.clone().refresh_swarm_devices().await.unwrap();
    core.set_active_node(desk.id.to_string()).unwrap();
    let me = DeviceId::parse(&core.device_id()).unwrap();
    desk.book.remove(me, &pc_key(), now_ms()).unwrap();
    attic.book.remove(me, &SigningKey::from_bytes(&[8; 32]), now_ms()).unwrap();

    core.clone().sync_now().await.unwrap_err();
    let report = core.clone().sync_devices().await.unwrap();
    let failed = core.swarm_sync().failures;
    assert_eq!((report.refused, report.unreachable), (2, 0), "{failed:?}");
    assert_eq!(failed.len(), 2);
    for f in failed {
        assert_eq!((f.reason.as_str(), f.block), ("failed", Some(BlockReason::TokenInvalid)), "{}", f.name);
    }
    for d in core.swarm_devices().unwrap() {
        assert_eq!(d.reachable, Some(true), "{} answered", d.name);
    }
    desk.task.abort();
    attic.task.abort();
}

/// A PC of version 0.1.1 pairs and syncs, but has no device list.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_pc_that_is_off_is_named_by_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let id = DeviceId::from_bytes([7; 16]);
    let old_pc = |l: TcpListener| {
        let replica = Arc::new(Mutex::new(Replica::open_with_device(MemoryStore::new(), id).unwrap()));
        let node = Node::builder(NodeConfig::new(id, "werkstatt", Roles::COLLECTION | Roles::COMPUTE))
            .tokens(Toks::new())
            .transcriber(Arc::new(Quiet))
            .sync(Arc::new(ReplicaSync::shared(replica)))
            .blobs(Arc::new(MemoryBlobs::new()))
            .build();
        tokio::spawn(async move {
            let _ = nurvoice_net::server::serve_tcp(l, node.net_handler()).await;
        })
    };
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let task = old_pc(l);
    core.clone().pair(ticket_for(id, "werkstatt", port, TOKEN).to_uri(), vec![]).await.unwrap();
    core.set_node_own(id.to_string(), true).unwrap();
    core.clone().sync_now().await.unwrap();
    task.abort();
    let _ = task.await;

    core.clone().sync_now().await.unwrap_err();
    core.clone().sync_devices().await.unwrap();
    let failed = core.swarm_sync().failures;
    assert_eq!(failed.iter().map(|f| (f.name.as_str(), f.reason.as_str())).collect::<Vec<_>>(), [("werkstatt", "unreachable")]);

    let task = old_pc(port_again(port).await);
    core.clone().sync_devices().await.unwrap();
    core.clone().sync_now().await.unwrap();
    assert_eq!(core.swarm_sync().failures, [], "it is there again");
    task.abort();
}

/// The upload of a kept recording waits in the background session, which would
/// send it even days later, or its job waits at the machine; then the user
/// removes the machine or says that it is not theirs.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_recording_leaves_a_machine_that_is_no_longer_the_users() {
    for (how, taken) in ["removed", "unpaired", "not mine"].into_iter().flat_map(|h| [(h, false), (h, true)]) {
        let dir = tempfile::tempdir().unwrap();
        let node = Silent::start(Roles::COMPUTE, serde_json::json!({"no_external": true})).await;
        let core = node.phone(dir.path(), Roles::COMPUTE).await;
        let id = memo(&core, dir.path(), "geheim");
        core.set_recording_share(id, Some(false)).unwrap();
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let up = upload(&core, &[]).unwrap();
        assert!(no_external(&up));
        let job = core.queue(false).unwrap().remove(0).job;
        let mut flight = vec![up.transfer_id.clone()];
        if taken {
            let out = core.transfer_finished(flight.remove(0), report(&job, "queued")).unwrap();
            flight.push(out.follow_up[0].transfer_id.clone());
        }
        assert!(core.revoked_transfers(flight.clone()).unwrap().is_empty());
        match how {
            "removed" => drop(core.clone().remove_device(PC.to_string()).await.unwrap()),
            "unpaired" => core.unpair(PC.to_string()).unwrap(),
            _ => core.set_node_own(PC.to_string(), false).unwrap(),
        }
        assert_eq!(core.revoked_transfers(flight).unwrap().len(), 1, "{how}, taken: {taken}");
        assert!(!std::path::Path::new(up.body_file.as_ref().unwrap()).exists());
        let item = core.queue(false).unwrap().remove(0);
        assert_eq!((item.stage, item.job == job), (QueueStage::Recorded, false), "{how}, taken: {taken}");
        node.until("cancel", |n| n.cancels(&job) > 0).await;
        core.clone().place_jobs(vec![]).await.unwrap();
        assert!(upload(&core, &[]).is_none(), "no machine is left for it");
        node.task.abort();
    }
}

/// An upload in the foreground ends like one in the session; that of a shared
/// recording is not touched.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_in_the_foreground_ends_when_its_machine_goes() {
    let dir = tempfile::tempdir().unwrap();
    let node = Silent::start(Roles::COMPUTE, serde_json::json!({"no_external": true})).await;
    let core = node.phone(dir.path(), Roles::COMPUTE).await;
    let shared = memo(&core, dir.path(), "geteilt");
    core.clone().connect(vec![]).await.unwrap();
    core.clone().place_jobs(vec![]).await.unwrap();
    let up = upload(&core, &[]).unwrap();
    let kept = memo(&core, dir.path(), "geheim");
    core.set_recording_share(kept, Some(false)).unwrap();
    let item = core.queue(false).unwrap().into_iter().find(|i| i.recording != shared).unwrap();
    let running = tokio::spawn(core.clone().upload_now(item.id));
    node.until("upload", |n| n.posts().iter().any(|(t, _)| t.contains("geheim"))).await;
    core.set_node_own(PC.to_string(), false).unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), running).await.expect("the upload ends").unwrap().unwrap_err();
    assert!(matches!(e, MobileError::Unavailable { .. }), "{e:?}");
    assert!(core.revoked_transfers(vec![up.transfer_id]).unwrap().is_empty());
    node.task.abort();
}

/// The same after a first try that failed. The machine counts as down for a
/// minute, but it is the active one, and what is sent by hand goes there all the
/// same.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_after_a_failed_try_ends_when_its_machine_goes() {
    for how in ["unpaired", "not mine", "unpaired as the second one"] {
        let dir = tempfile::tempdir().unwrap();
        let node = Silent::start(Roles::COMPUTE, serde_json::json!({"no_external": true})).await;
        let core = node.phone(dir.path(), Roles::COMPUTE).await;
        let id = memo(&core, dir.path(), "geheim");
        core.set_recording_share(id, Some(false)).unwrap();
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let up = upload(&core, &[]).unwrap();
        core.transfer_failed(up.transfer_id, "timed out".into(), false).unwrap();
        let item = core.queue(false).unwrap().remove(0);
        let running = tokio::spawn(core.clone().upload_now(item.id));
        node.until("upload", |n| n.posts().iter().any(|(t, _)| t.contains("geheim"))).await;
        let job = core.queue(false).unwrap().remove(0).job;
        if how == "unpaired as the second one" {
            let other = DeviceId::from_bytes([8; 16]);
            let t = PairingTicket { roles: Roles::COMPUTE, ..ticket_for(other, "zweiter", node.port, TOKEN) };
            core.clone().pair(t.to_uri(), vec![]).await.unwrap();
            core.set_node_own(other.to_string(), true).unwrap();
            core.set_active_node(other.to_string()).unwrap();
        }
        match how {
            "not mine" => core.set_node_own(PC.to_string(), false).unwrap(),
            _ => core.unpair(PC.to_string()).unwrap(),
        }
        let e = tokio::time::timeout(Duration::from_secs(5), running).await.expect(how).unwrap().unwrap_err();
        assert!(matches!(e, MobileError::Unavailable { .. }), "{how}: {e:?}");
        let again = core.queue(false).unwrap().remove(0);
        assert!(again.job != job && again.stage == QueueStage::Recorded, "{how}: {again:?}");
        if how != "unpaired as the second one" {
            node.until("cancellation", |n| n.cancels(&job) > 0).await;
        }
        node.task.abort();
    }
}

/// Only the answer of the first machine is lost and the job goes on to the
/// next one, where it waits or is done; then its recording is kept back. The
/// first one may have it all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_moved_on_is_cancelled_at_the_first_machine_too() {
    for (state, stage) in [("", QueueStage::Recorded), ("queued", QueueStage::Recorded), ("done", QueueStage::Transcribed)] {
        let dir = tempfile::tempdir().unwrap();
        let other = DeviceId::from_bytes([8; 16]);
        let says = serde_json::json!({"no_external": true, "external_processor": true});
        let mut second = says.clone();
        second["device"] = other.to_string().into();
        let a = Silent::start(Roles::COMPUTE, says).await;
        let b = Silent::start(Roles::COMPUTE, second).await;
        let core = a.phone(dir.path(), Roles::COMPUTE).await;
        let t = PairingTicket { roles: Roles::COMPUTE, ..ticket_for(other, "zweiter", b.port, TOKEN) };
        core.clone().pair(t.to_uri(), vec![]).await.unwrap();
        core.set_node_own(other.to_string(), true).unwrap();
        let id = memo(&core, dir.path(), "wartet dort");
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let up = upload(&core, &[]).unwrap();
        let job = core.queue(false).unwrap().remove(0).job;
        let at = |t: &TransferRequest, n: &Silent| t.url.contains(&format!(":{}/", n.port));
        let (first, next) = if at(&up, &a) { (&a, &b) } else { (&b, &a) };
        core.transfer_failed(up.transfer_id, "timed out".into(), false).unwrap();
        if std::ptr::eq(next, &a) {
            // the way to the node that syncs is looked for again
            core.clone().connect(vec![]).await.unwrap();
        }
        let again = upload(&core, &[]).unwrap();
        assert!(at(&again, next));
        assert_eq!(core.queue(false).unwrap()[0].job, job);
        if !state.is_empty() {
            core.transfer_finished(again.transfer_id, report(&job, state)).unwrap();
        }
        core.set_recording_share(id, Some(false)).unwrap();
        assert_eq!(core.queue(true).unwrap()[0].stage, stage);
        // the way to the first one is gone; it hears of it with the next contact
        core.clone().connect(vec![]).await.unwrap();
        core.clone().place_jobs(vec![]).await.unwrap();
        let contact = tokio::spawn(core.clone().sync_devices());
        first.until("cancel at the first", |n| n.cancels(&job) == 1).await;
        contact.abort();
        if stage == QueueStage::Recorded {
            next.until("cancel at the next", |n| n.cancels(&job) > 0).await;
        }
        a.task.abort();
        b.task.abort();
    }
}
