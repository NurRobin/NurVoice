//! A phone paired by an ordinary QR code gets onto the node's device list:
//! the node binds the token to the phone's device on redeem and lists it,
//! so the phone can bring its list level, introduce a new device and remove
//! one, all without a 403. A foreign client (a tester) never gets there.

use std::path::{Path, PathBuf};

use nurvoice_mobile::{CoreConfig, NurVoiceCore};
use nurvoice_proto::devices::{DeviceRole, NewDevice};
use nurvoice_proto::grant::SigningKey;
use nurvoice_proto::sync::DeviceId;
use nurvoiced::config::NodeSettings;
use nurvoiced::node::{HostOptions, NodeHost, PAIRING_VALID_DEFAULT};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nurvoice-phone-list-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn start(root: &Path, name: &str) -> NodeHost {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let settings = NodeSettings {
        enabled: true,
        name: Some(name.into()),
        bind: vec![format!("127.0.0.1:{port}")],
        tls_bind: vec![],
        urls: vec![format!("http://127.0.0.1:{port}")],
        bonjour: false,
        iroh: false,
        ..Default::default()
    };
    NodeHost::start(HostOptions { archive_root: root.to_path_buf(), settings, engine: None, daemon: None, watch: None }).unwrap()
}

fn phone(dir: &Path) -> std::sync::Arc<NurVoiceCore> {
    NurVoiceCore::open_with_secrets(
        CoreConfig {
            data_dir: dir.to_string_lossy().into_owned(),
            source: "ios".into(),
            connect_url: None,
            relay_urls: vec![],
            iroh_enabled: false,
            bridge_enabled: false,
        },
        nurvoice_mobile::secrets::MemorySecrets::new(),
    )
    .unwrap()
}

fn garage(seed: u8, role: DeviceRole) -> (NewDevice, SigningKey) {
    let k = SigningKey::from_bytes(&[seed; 32]);
    let id = DeviceId::from_bytes([seed; 16]);
    (NewDevice { id, key: k.verifying_key().to_bytes(), name: format!("dev{seed}"), role, ticket: String::new() }, k)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_paired_by_code_syncs_the_list_introduces_a_device_and_removes_one() {
    let root = dir("own");
    let host = start(&root, "alpha");
    let (ticket, _) = host.pair("iphone", true, PAIRING_VALID_DEFAULT).unwrap();
    let core = phone(&dir("own-phone"));
    let node = core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
    // the user says: my pc
    core.set_node_own(node.device, true).unwrap();
    let me = DeviceId::parse(&core.device_id()).unwrap();

    // the node listed the phone when it redeemed, as its own write, and
    // bound the token to it
    let book = host.devices().unwrap();
    let rec = book.snapshot().live(&me).cloned().expect("the phone is on the list");
    assert_eq!(rec.body.by, ticket.device, "written by the node");
    assert!(rec.origin.is_none(), "unsigned until the phone signs it");

    // another device of the user, known to the node
    let (g, gk) = garage(3, DeviceRole::Full);
    // (the node scanned it, and it signed its own entry: only then do others take it)
    book.announce(NewDevice { ticket: String::new(), ..g.clone() }, 1).unwrap();
    book.announce_self(NewDevice { ticket: String::new(), ..g.clone() }, &gk, 2).unwrap();

    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused, r.unreachable), (1, 0, 0), "{r:?}");
    assert!(book.snapshot().get(&me).unwrap().origin.is_some(), "the phone signed its entry");
    assert!(core.devices().unwrap().iter().any(|d| d.id == g.id.to_string()));

    // introducing a device goes through the node without a 403: it issues a code
    core.clone().introduce_new(g.id.to_string()).await.unwrap();
    let db = rusqlite::Connection::open(root.join("nurvoice.db")).unwrap();
    let codes: i64 = db
        .query_row("SELECT count(*) FROM pairing_codes WHERE target_device = ?1", [g.id.to_string()], |r| r.get(0))
        .unwrap();
    assert_eq!(codes, 1, "the node issued the introduction code");

    // removing one: the tombstone is taken
    let rep = core.clone().remove_device(g.id.to_string()).await.unwrap();
    assert_eq!((rep.listed, rep.told), (true, 1));
    assert!(book.snapshot().live(&g.id).is_none());
    let r = core.clone().sync_devices().await.unwrap();
    assert_eq!((r.reached, r.refused), (1, 0), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_client_never_gets_onto_the_list() {
    let root = dir("foreign");
    let host = start(&root, "beta");
    let (ticket, _) = host.pair("tester", false, PAIRING_VALID_DEFAULT).unwrap();
    let core = phone(&dir("foreign-phone"));
    core.clone().pair(ticket.to_uri(), vec![]).await.unwrap();
    let me = DeviceId::parse(&core.device_id()).unwrap();
    assert!(host.devices().unwrap().snapshot().get(&me).is_none());
    let r = core.clone().sync_devices().await.unwrap();
    // the node said at pairing that it took the phone as a foreign client: the phone does not even ask
    assert_eq!((r.reached, r.refused, r.unreachable), (0, 0, 0), "not asked: {r:?}");
    assert!(host.devices().unwrap().snapshot().get(&me).is_none());
}
