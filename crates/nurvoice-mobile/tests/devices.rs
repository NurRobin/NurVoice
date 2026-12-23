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
    let toks = Arc::new(Toks {
        client: Mutex::new(ClientInfo::own("phone")),
        offered: Mutex::new(Vec::new()),
    });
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

#[tokio::test(flavor = "multi_thread")]
async fn rules_and_marks_are_refused_until_a_device_enforces_them() {
    let dir = tempfile::tempdir().unwrap();
    let core = phone(dir.path());
    let me = core.device_id();
    let row = &core.swarm_devices().unwrap()[0];
    assert!(row.share_new.is_none() && row.receive.is_none() && row.share_new_status.is_none() && !row.editable);
    assert!(matches!(core.set_device_rules(me.clone(), Some(false), None), Err(MobileError::Unavailable { .. })));
    assert!(matches!(core.set_device_rules(me.clone(), None, None), Err(MobileError::InvalidInput { .. })));
    assert!(matches!(core.set_device_rules(PC.to_string(), None, Some(false)), Err(MobileError::NotFound { .. })));

    let mine = core.create_recording(RecordingKind::Memo, 1, 1, None).unwrap();
    let share = core.recording_share(mine.clone()).unwrap();
    assert_eq!((share.recording.as_str(), share.origin.as_deref()), (mine.as_str(), Some(me.as_str())));
    assert!(share.made_here && share.shared.is_none() && !share.editable && share.origin_name.is_none());
    assert_eq!(core.set_recording_share(mine.clone(), None).unwrap(), share, "it has no mark to drop");
    assert!(matches!(core.set_recording_share(mine, Some(false)), Err(MobileError::Unavailable { .. })));
    let unknown = nurvoice_proto::sync::Uid::new().to_string();
    assert!(matches!(core.recording_share(unknown), Err(MobileError::NotFound { .. })));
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
    let all = ListFilter { inbox_only: false, project: None, tag: None, kind: None, trash: false, limit: 0, offset: 0 };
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
