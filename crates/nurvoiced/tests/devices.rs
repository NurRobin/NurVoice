//! The device list across real nodes on loopback: introductions bound to a
//! device key, tombstones that strike tokens, rejoin, migration and the
//! compute-only role. No audio hardware; the engine is absent.

use std::path::{Path, PathBuf};

use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use nurvoice_net::client::{TcpRoute, read_body};
use nurvoice_net::introduce::{Hop, connect_new};
use nurvoice_node::TokenStore;
use nurvoice_proto::devices::*;
use nurvoice_proto::endpoints::{DEVICES, PAIR_ACCEPT, PAIR_INTRODUCE, PAIR_REDEEM, SYNC};
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::pairing::{RedeemAnswer, RedeemRequest};
use nurvoice_proto::sync::DeviceId;
use nurvoiced::archive::Archive;
use nurvoiced::config::NodeSettings;
use nurvoiced::node::{HostOptions, NodeHost};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nurvoice-devices-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn start(root: &Path, name: &str, role: Option<DeviceRole>) -> NodeHost {
    start_via(root, name, role, None)
}

/// The Connect relay on loopback over plain HTTP; it stops when the first
/// value is dropped.
async fn local_relay() -> (impl Sized, String) {
    nurvoice_connect::install_crypto();
    let cfg = nurvoice_connect::config::RelayConfig {
        enabled: true,
        http_bind: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    };
    let server = nurvoice_connect::relay::spawn(&cfg).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap());
    (server, url)
}

/// `start` with iroh on through the relay `relay`, when given.
fn start_via(root: &Path, name: &str, role: Option<DeviceRole>, relay: Option<&str>) -> NodeHost {
    let port = free_port();
    let settings = NodeSettings {
        iroh: relay.is_some(),
        relays: relay.map(|r| vec![r.to_string()]).unwrap_or_default(),
        relay_fallback: false,
        iroh_relay_only: relay.is_some(),
        enabled: true,
        name: Some(name.into()),
        bind: vec![format!("127.0.0.1:{port}")],
        tls_bind: vec![],
        urls: vec![format!("http://127.0.0.1:{port}")],
        bonjour: false,
        role,
        ..Default::default()
    };
    NodeHost::start(HostOptions { archive_root: root.to_path_buf(), settings, engine: None, daemon: None, watch: None }).unwrap()
}

fn route(h: &NodeHost) -> TcpRoute {
    TcpRoute::parse(&format!("http://{}", h.reachable().local[0]), None).unwrap()
}

async fn post(route: &TcpRoute, token: Option<&str>, path: &str, body: Vec<u8>) -> (u16, Vec<u8>) {
    let mut req = Request::post(path).header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let resp = route.send(req.body(Full::new(Bytes::from(body))).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    (status, read_body(resp, 1 << 20).await.unwrap().to_vec())
}

fn json<T: serde::Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

/// The device key of a node (what iroh would use), from its key file.
fn device_key(root: &Path) -> SigningKey {
    let b = std::fs::read(root.join("node/iroh.key")).unwrap();
    SigningKey::from_bytes(&b.try_into().unwrap())
}

fn device_of(root: &Path) -> DeviceId {
    Archive::open(root).unwrap().device()
}

/// The member M: one own token at each node, routes to them.
struct Member {
    hops: Vec<(DeviceId, TcpRoute, String)>,
}

impl Hop for Member {
    async fn post(&self, device: DeviceId, path: &'static str, body: Vec<u8>) -> Result<(u16, Vec<u8>), String> {
        let (_, route, token) = self.hops.iter().find(|(d, ..)| *d == device).ok_or("no token there")?;
        Ok(post(route, Some(token), path, body).await)
    }
}

struct Pair {
    ra: PathBuf,
    rb: PathBuf,
    a: NodeHost,
    b: NodeHost,
    member: Member,
    m_id: DeviceId,
    m_key: SigningKey,
    /// The member's list after it scanned both nodes.
    list: DeviceList,
    ta: String,
    tb: String,
}

/// Two full nodes A and B, a member M with an own token at both, and M's
/// merged list sent to both (the state after M scanned them).
async fn two_nodes(tag: &str) -> Pair {
    two_nodes_via(tag, None).await
}

async fn two_nodes_via(tag: &str, relay: Option<&str>) -> Pair {
    let (ra, rb) = (dir(&format!("{tag}-a")), dir(&format!("{tag}-b")));
    let (a, b) = (start_via(&ra, "alpha", None, relay), start_via(&rb, "beta", None, relay));
    let m_id = DeviceId::from_bytes([77; 16]);
    let ta = a.tokens().add("m", true, Some(m_id)).unwrap();
    let tb = b.tokens().add("m", true, Some(m_id)).unwrap();
    let (ia, ib) = (device_of(&ra), device_of(&rb));
    let member = Member { hops: vec![(ia, route(&a), ta.clone()), (ib, route(&b), tb.clone())] };
    // M has its own entry, collects both lists, countersigns the two nodes (the
    // scan) and tells both about the other
    let m_key = SigningKey::from_bytes(&[77; 32]);
    let mut list = DeviceList::new();
    list.announce_self(NewDevice { id: m_id, key: m_key.verifying_key().to_bytes(), name: "member".into(), role: DeviceRole::Full, ticket: String::new() }, &m_key, 1).unwrap();
    for (id, r, t) in &member.hops {
        let (s, body) = post(r, Some(t), DEVICES, json(&list.message(m_id))).await;
        assert_eq!(s, 200, "{} {}", id, String::from_utf8_lossy(&body));
        list.merge_from(Some(*id), serde_json::from_slice::<DevicesMessage>(&body).unwrap().records);
    }
    for (id, ..) in &member.hops {
        list.countersign(*id, m_id, &m_key).unwrap();
    }
    for (_, r, t) in &member.hops {
        let (s, _) = post(r, Some(t), DEVICES, json(&list.message(m_id))).await;
        assert_eq!(s, 200);
    }
    assert!(list.live(&ia).is_some() && list.live(&ib).is_some());
    Pair { ra, rb, a, b, member, m_id, m_key, list, ta, tb }
}

fn names(h: &NodeHost) -> Vec<(String, bool)> {
    h.tokens().list().unwrap().into_iter().map(|p| (p.name, p.own)).collect()
}

fn linked_peers(root: &Path) -> i64 {
    let db = rusqlite::Connection::open(root.join("nurvoice.db")).unwrap();
    db.query_row("SELECT count(*) FROM linked_peers", [], |r| r.get(0)).unwrap()
}

#[tokio::test]
async fn a_member_introduces_a_new_device_to_the_others_and_a_tombstone_ends_it() {
    // iroh through a relay on loopback: the only route that shows the
    // answering node holds the key of the list entry
    let (_relay, relay_url) = local_relay().await;
    let p = two_nodes_via("flow", Some(&relay_url)).await;
    let (ia, ib) = (device_of(&p.ra), device_of(&p.rb));
    let list = p.a.devices().unwrap().snapshot();

    // B is new: every other full device (A) issues a code, B redeems it with its key
    let report = connect_new(&p.member, &list, ib, p.m_id).await;
    assert_eq!(report.linked, [(ia, ib)], "{report:?}");
    assert!(report.failed.is_empty());
    let at_a = names(&p.a);
    assert!(at_a.iter().any(|(n, own)| n.starts_with("beta ") && *own), "B holds an own token at A: {at_a:?}");
    assert_eq!(linked_peers(&p.rb), 1, "B keeps A as a peer");

    // the tombstone arrives at A over the list exchange: B's token is gone
    // (signed by A, a live member of the list)
    let mut theirs = p.a.devices().unwrap().snapshot();
    theirs.remove(ib, &device_key(&p.ra), ia, 1).unwrap();
    let (s, _) = post(&route(&p.a), Some(&p.ta), DEVICES, json(&theirs.message(p.m_id))).await;
    assert_eq!(s, 200);
    assert!(!names(&p.a).iter().any(|(n, _)| n.starts_with("beta ")), "the token of the removed device is struck");
    drop((p.a, p.b));
}

#[tokio::test]
async fn a_code_for_one_device_is_worthless_with_another_key() {
    let p = two_nodes("key").await;
    let (ia, ib) = (device_of(&p.ra), device_of(&p.rb));
    let ra = route(&p.a);
    let ask = |t: DeviceId| json(&IntroduceRequest { target: t });
    let (s, body) = post(&ra, Some(&p.ta), PAIR_INTRODUCE, ask(ib)).await;
    assert_eq!(s, 200);
    let code = serde_json::from_slice::<IntroduceAnswer>(&body).unwrap().code;
    let redeem = |proof: Option<RedeemProof>| json(&RedeemRequest { code: code.clone(), attempt: None, proof });

    // a thief with the code but not B's key: no proof, a proof of its own key, a replayed one for another code
    assert_eq!(post(&ra, None, PAIR_REDEEM, redeem(None)).await.0, 403, "no proof");
    let thief = SigningKey::from_bytes(&[99; 32]);
    assert_eq!(post(&ra, None, PAIR_REDEEM, redeem(Some(RedeemProof::sign(&thief, ib, ia, &code)))).await.0, 403, "foreign key");
    let other = RedeemProof::sign(&device_key(&p.rb), ib, ia, "another code");
    assert_eq!(post(&ra, None, PAIR_REDEEM, redeem(Some(other))).await.0, 403, "proof of another code");
    assert!(!names(&p.a).iter().any(|(n, _)| n.starts_with("beta ")), "nothing was issued");

    // the failed tries did not burn the code: B itself redeems it
    let proof = RedeemProof::sign(&device_key(&p.rb), ib, ia, &code);
    let (s, body) = post(&ra, None, PAIR_REDEEM, redeem(Some(proof.clone()))).await;
    assert_eq!(s, 200);
    let token = serde_json::from_slice::<RedeemAnswer>(&body).unwrap().token;
    let info = p.a.tokens().authenticate(&token).unwrap();
    assert_eq!((info.own, info.device), (true, Some(ib)), "the token belongs to B's device");
    assert_eq!(post(&ra, None, PAIR_REDEEM, redeem(Some(proof))).await.0, 403, "once");
}

#[tokio::test]
async fn a_tombstone_beats_an_introduction_and_only_the_device_itself_rejoins() {
    let p = two_nodes("tomb").await;
    let (ia, ib) = (device_of(&p.ra), device_of(&p.rb));
    let ra = route(&p.a);
    let (s, body) = post(&ra, Some(&p.ta), PAIR_INTRODUCE, json(&IntroduceRequest { target: ib })).await;
    assert_eq!(s, 200);
    let code = serde_json::from_slice::<IntroduceAnswer>(&body).unwrap().code;

    // A removes B after the code was issued but before B redeemed it
    p.a.remove_device(ib).unwrap();
    let proof = RedeemProof::sign(&device_key(&p.rb), ib, ia, &code);
    assert_eq!(post(&ra, None, PAIR_REDEEM, json(&RedeemRequest { code: code.clone(), attempt: None, proof: Some(proof) })).await.0, 403);
    assert_eq!(post(&ra, Some(&p.ta), PAIR_INTRODUCE, json(&IntroduceRequest { target: ib })).await.0, 403, "no new code either");

    // nobody else can lift it: a rewrite of B's entry by a member changes nothing
    let rec = p.a.devices().unwrap().snapshot().get(&ib).unwrap().clone();
    let mut again = p.list.clone();
    again
        .announce(NewDevice { id: ib, key: rec.key, name: "beta".into(), role: DeviceRole::Full, ticket: rec.body.ticket.clone() }, p.m_id, &p.m_key, 9_999_999_999_999)
        .unwrap();
    post(&ra, Some(&p.ta), DEVICES, json(&again.message(p.m_id))).await;
    assert!(p.a.devices().unwrap().snapshot().live(&ib).is_none());

    // B learns that it was removed, and only B's own rejoin lifts it
    let (s, body) = post(&route(&p.b), Some(&p.tb), DEVICES, json(&p.a.devices().unwrap().snapshot().message(p.m_id))).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    assert!(p.b.devices().unwrap().snapshot().live(&ib).is_none());
    p.b.rejoin().unwrap();
    assert!(p.b.devices().unwrap().snapshot().live(&ib).is_some());
    let (s, _) = post(&ra, Some(&p.ta), DEVICES, json(&p.b.devices().unwrap().snapshot().message(p.m_id))).await;
    assert_eq!(s, 200);
    assert!(p.a.devices().unwrap().snapshot().live(&ib).is_some(), "the signed rejoin reaches A");
    // and then A introduces it again
    assert_eq!(post(&ra, Some(&p.ta), PAIR_INTRODUCE, json(&IntroduceRequest { target: ib })).await.0, 200);
    drop(p.b);
}

#[tokio::test]
async fn migration_binds_and_lists_an_own_phone_token_from_before_the_list() {
    let r = dir("migrate");
    let h = start(&r, "alpha", None);
    // the node itself wrote its entry at start
    assert!(h.devices().unwrap().snapshot().live(&device_of(&r)).is_some());
    let legacy = h.tokens().add("old-phone", true, None).unwrap();
    assert_eq!(h.tokens().authenticate(&legacy).unwrap().device, None);
    let pk = SigningKey::from_bytes(&[5; 32]);
    let phone = NewDevice { id: DeviceId::from_bytes([5; 16]), key: pk.verifying_key().to_bytes(), name: "old-phone".into(), role: DeviceRole::Full, ticket: String::new() };
    let mut l = DeviceList::new();
    l.announce_self(phone.clone(), &pk, 10).unwrap();
    // an unbound token does not use the list without the proof
    let (s, _) = post(&route(&h), Some(&legacy), DEVICES, json(&l.message(phone.id))).await;
    assert_eq!(s, 403);
    assert!(h.devices().unwrap().snapshot().get(&phone.id).is_none());
    // a foreign token never binds, whatever it proves
    let foreign = h.tokens().add("tester", false, None).unwrap();
    let mut msg = l.message(phone.id);
    msg.bind = Some(BindProof::sign(&pk, phone.id, device_of(&r)));
    let (s, _) = post(&route(&h), Some(&foreign), DEVICES, json(&msg)).await;
    assert_eq!(s, 403);
    assert!(h.devices().unwrap().snapshot().get(&phone.id).is_none());
    // the own token with the device's proof: no list entry needed beforehand
    let (s, body) = post(&route(&h), Some(&legacy), DEVICES, json(&msg)).await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&body));
    let rec = h.devices().unwrap().snapshot().live(&phone.id).cloned().expect("listed now");
    assert_eq!(rec.admission.map(|a| a.by), Some(device_of(&r)), "countersigned by the node that holds the token");
    assert_eq!(h.tokens().authenticate(&legacy).unwrap().device, Some(phone.id), "the token is bound to its device now");
    assert_eq!(h.tokens().authenticate(&legacy).unwrap().kind, nurvoice_node::PairKind::Desktop, "and it is a desktop");
    // so removing the device strikes that very token
    h.remove_device(phone.id).unwrap();
    assert!(h.tokens().authenticate(&legacy).is_none());
}

/// A pairing between two PCs from before the list: B has A as a peer with a
/// token, A has an own token for B, neither list knows the other. B reaches A
/// by URL, which proves no key, so only A takes B in (B proves its key with
/// the bind proof); B does not take A's answer as A's entry.
#[tokio::test]
async fn migration_lists_and_binds_a_pc_pairing_from_before_the_list_and_a_removal_reaches_it() {
    let (ra, rb) = (dir("pcmig-a"), dir("pcmig-b"));
    let a = start(&ra, "alpha", None);
    let (ia, ib) = (device_of(&ra), device_of(&rb));
    let token = a.tokens().add("beta", true, None).unwrap();
    assert_eq!(a.tokens().authenticate(&token).unwrap().device, None);
    let url = format!("http://{}", a.reachable().local[0]);
    // B was configured with A's URL and token, no device named
    let b = start_peering(&rb, "beta", vec![(url, token.clone())]);
    assert!(a.devices().unwrap().snapshot().get(&ib).is_none() && b.devices().unwrap().snapshot().get(&ia).is_none());

    // one contact (B's peer sync) later A has B and the token is bound
    let mut met = false;
    for _ in 0..200 {
        if a.devices().unwrap().snapshot().live(&ib).is_some() {
            met = true;
            break;
        }
        b.net().sync_now();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(met, "the pairing was not listed");
    // B had its rounds, and a URL peer's answer did not bring A's entry
    b.net().sync_now();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(b.devices().unwrap().snapshot().get(&ia).is_none(), "a URL peer proves no key");
    assert_eq!(a.tokens().authenticate(&token).unwrap().device, Some(ib), "bound to B's device");
    let at_a = a.devices().unwrap().snapshot();
    assert_eq!(at_a.get(&ib).unwrap().admission.map(|x| x.by), Some(ia));
    // and a removal at A now reaches it: the token is struck, B hears of it
    a.remove_device(ib).unwrap();
    assert!(a.tokens().authenticate(&token).is_none(), "the removal reached the pairing");
}

/// Addresses in the request of an introduction are not followed: the way to
/// the issuer is its entry on the list.
#[tokio::test]
async fn an_introduction_never_follows_the_addresses_of_the_request() {
    let p = two_nodes("accept").await;
    let (ia, ib) = (device_of(&p.ra), device_of(&p.rb));
    // a listener that counts who connects: where a forged ticket points
    let attacker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    attacker.set_nonblocking(true).unwrap();
    let forged = nurvoice_proto::pairing::PairingTicket {
        device: ia,
        name: "alpha".into(),
        roles: nurvoice_proto::api::Roles::COLLECTION | nurvoice_proto::api::Roles::COMPUTE,
        addrs: vec![format!("http://{}", attacker.local_addr().unwrap())],
        token: String::new(),
        pairing_code: Some("a-code".into()),
        tls_sha256: None,
        iroh: None,
        bridge_key: None,
        connect_url: None,
    };
    let req = json(&AcceptRequest { ticket: forged.encode() });
    let (s, body) = post(&route(&p.b), Some(&p.tb), PAIR_ACCEPT, req.clone()).await;
    assert_eq!(s, 403, "{}", String::from_utf8_lossy(&body));
    assert!(attacker.accept().is_err(), "nobody connected to the address of the request");
    assert_eq!(linked_peers(&p.rb), 0);

    // a token without a device of the list is no caller either
    let legacy = p.b.tokens().add("legacy", true, None).unwrap();
    assert_eq!(post(&route(&p.b), Some(&legacy), PAIR_ACCEPT, req).await.0, 403);
    assert!(attacker.accept().is_err());
    let _ = ib;
}

#[tokio::test]
async fn a_compute_only_node_has_no_archive_no_sync_no_list_and_no_own_clients() {
    let r = dir("cpu");
    let h = start(&r, "worker", Some(DeviceRole::ComputeOnly));
    assert!(h.devices().is_none());
    let rt = route(&h);
    let tok = h.tokens().add("laptop", true, None).unwrap();
    let (s, _) = post(&rt, Some(&tok), SYNC, b"{}".to_vec()).await;
    assert_eq!(s, 404, "no sync served");
    assert_eq!(post(&rt, Some(&tok), DEVICES, b"{}".to_vec()).await.0, 404);
    assert_eq!(post(&rt, Some(&tok), PAIR_INTRODUCE, b"{}".to_vec()).await.0, 404);
    assert_eq!(post(&rt, Some(&tok), PAIR_ACCEPT, b"{}".to_vec()).await.0, 403);
    // pairing a phone makes a foreign client, whatever was asked, and the
    // ticket says compute only
    let (ticket, _) = h.pair("iphone", true, std::time::Duration::from_secs(60)).unwrap();
    assert_eq!(ticket.roles, nurvoice_proto::api::Roles::COMPUTE);
    let code = ticket.pairing_code.clone().unwrap();
    let (s, _) = post(&rt, None, PAIR_REDEEM, json(&RedeemRequest { code, attempt: None, proof: None })).await;
    assert_eq!(s, 200);
    assert!(names(&h).contains(&("iphone".into(), false)), "{:?}", names(&h));
    // it syncs with nobody
    assert!(!h.net().sync_now());
}

#[test]
fn the_role_is_an_optional_setting_and_older_files_still_load() {
    let s: NodeSettings = toml_like(r#"{"enabled": true}"#);
    assert_eq!(s.role, None);
    let s: NodeSettings = toml_like(r#"{"role": "compute_only"}"#);
    assert_eq!(s.role, Some(DeviceRole::ComputeOnly));
}

#[test]
fn handing_dictations_to_a_peer_is_on_unless_the_setting_says_otherwise() {
    let s: NodeSettings = toml_like(r#"{"enabled": true}"#);
    assert_eq!(s.place_dictation, None, "unset means on");
    let s: NodeSettings = toml_like(r#"{"place_dictation": false}"#);
    assert_eq!(s.place_dictation, Some(false));
}

fn toml_like<T: serde::de::DeserializeOwned>(json: &str) -> T {
    serde_json::from_str(json).unwrap()
}

/// A node whose peers are `peers` (url, token, device), syncing without delay.
fn start_syncing(root: &Path, name: &str, peers: Vec<(String, String, DeviceId)>) -> NodeHost {
    let port = free_port();
    let settings = NodeSettings {
        enabled: true,
        name: Some(name.into()),
        bind: vec![format!("127.0.0.1:{port}")],
        tls_bind: vec![],
        urls: vec![format!("http://127.0.0.1:{port}")],
        bonjour: false,
        iroh: false,
        sync_delay_secs: 0,
        peers: peers.into_iter().map(|(url, token, d)| nurvoiced::config::PeerSettings { url, token, device: Some(d), ..Default::default() }).collect(),
        ..Default::default()
    };
    NodeHost::start(HostOptions { archive_root: root.to_path_buf(), settings, engine: None, daemon: None, watch: None }).unwrap()
}

/// A node with peers that name no device (a pairing from before the list).
fn start_peering(root: &Path, name: &str, peers: Vec<(String, String)>) -> NodeHost {
    let port = free_port();
    let settings = NodeSettings {
        enabled: true,
        name: Some(name.into()),
        bind: vec![format!("127.0.0.1:{port}")],
        tls_bind: vec![],
        urls: vec![format!("http://127.0.0.1:{port}")],
        bonjour: false,
        iroh: false,
        sync_delay_secs: 0,
        peers: peers.into_iter().map(|(url, token)| nurvoiced::config::PeerSettings { url, token, ..Default::default() }).collect(),
        ..Default::default()
    };
    NodeHost::start(HostOptions { archive_root: root.to_path_buf(), settings, engine: None, daemon: None, watch: None }).unwrap()
}

/// True once all three hosts hold the same list with `live` devices on it;
/// nudges their peer syncs meanwhile.
async fn wait([a, b, c]: [&NodeHost; 3], live: usize) -> bool {
    for _ in 0..200 {
        let snaps = [a, b, c].map(|h| h.devices().unwrap().snapshot());
        if snaps.iter().all(|s| *s == snaps[0]) && snaps[0].live_records().count() == live {
            return true;
        }
        for h in [a, b, c] {
            h.net().sync_now();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// What a scan of the devices in `others` left in the list of the node at
/// `root`: unsigned entries, written before it starts.
fn seed(root: &Path, others: &[&Path]) {
    use nurvoice_node::DeviceRows;
    let rows = nurvoiced::node::SqlRows::open(root).unwrap();
    let me = device_key(root);
    let mut l = DeviceList::new();
    l.announce_self(NewDevice { id: device_of(root), key: me.verifying_key().to_bytes(), name: "me".into(), role: DeviceRole::Full, ticket: String::new() }, &me, 1).unwrap();
    for o in others {
        let key = device_key(o);
        let d = NewDevice { id: device_of(o), key: key.verifying_key().to_bytes(), name: "other".into(), role: DeviceRole::Full, ticket: String::new() };
        l.announce(d, device_of(root), &me, 1).unwrap();
    }
    rows.save(&l.records().cloned().collect::<Vec<_>>()).unwrap();
}

/// The device key file a node would create, so its public half is known before it starts.
fn pre_key(root: &Path) {
    std::fs::create_dir_all(root.join("node")).unwrap();
    nurvoice_net::keys::load_or_create_secret_key(&root.join("node/iroh.key")).unwrap();
    Archive::open(root).unwrap();
}

#[tokio::test]
async fn the_lists_of_three_devices_converge_over_the_peer_sync_and_a_removal_reaches_all() {
    let (rc, rb, ra) = (dir("tri-c"), dir("tri-b"), dir("tri-a"));
    for r in [&rc, &rb, &ra] {
        pre_key(r);
    }
    let (ia, ib, ic) = (device_of(&ra), device_of(&rb), device_of(&rc));
    // a chain A -> B -> C: nobody talks to everybody, and each knows the one it asks
    // (a token from before the list binds only to an entry its node had already)
    seed(&ra, &[&rb]);
    seed(&rb, &[&rc, &ra]);
    seed(&rc, &[&rb]);
    let c = start_syncing(&rc, "gamma", vec![]);
    // the tokens are those of before the list: they are bound by the first exchange
    let b = start_syncing(&rb, "beta", vec![(format!("http://{}", c.reachable().local[0]), c.tokens().add("beta", true, None).unwrap(), ic)]);
    let a = start_syncing(&ra, "alpha", vec![(format!("http://{}", b.reachable().local[0]), b.tokens().add("alpha", true, None).unwrap(), ib)]);

    assert!(wait([&a, &b, &c], 3).await, "three lists did not converge");
    // the order of the exchanges does not matter: every device lists the others
    for h in [&a, &b, &c] {
        let l = h.devices().unwrap().snapshot();
        assert!([ia, ib, ic].iter().all(|d| l.live(d).is_some()));
    }
    assert_eq!(c.tokens().authenticate(&c.tokens().add("probe", true, None).unwrap()).unwrap().device, None);

    // A removes C: the tombstone travels to B, which stops syncing with C and
    // asks it nothing more (C is cut off, it hears of its removal from a member)
    a.remove_device(ic).unwrap();
    let mut told = false;
    for _ in 0..200 {
        let (la, lb) = (a.devices().unwrap().snapshot(), b.devices().unwrap().snapshot());
        if la == lb && la.live_records().count() == 2 && lb.live(&ic).is_none() {
            told = true;
            break;
        }
        for h in [&a, &b] {
            h.net().sync_now();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(told, "the removal did not reach B");
    drop((a, b, c));
}
