//! The router against fake nodes on loopback: order, load and dictation
//! checks, failover under the same job id, exactly one result, the
//! client's fallback.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::*;
use nurvoice_node::{Node, NodeConfig};
use nurvoice_proto::api::{Health, Job, JobClass, JobId, JobState, Roles};
use nurvoice_proto::endpoints::{WANTS_HEADER, WANTS_NO_EXTERNAL, WANTS_SPEAKERS, job_result_path};
use nurvoice_proto::sync::DeviceId;
use nurvoice_server::router::{FALLBACK_HEADER, Link, NodeEntry, RouterConfig};

fn job(r: &Reply) -> Job {
    serde_json::from_slice(&r.body).unwrap_or_else(|e| panic!("no job ({e}): {}", r.text()))
}

async fn result(rs: &RouterServer, id: &JobId, token: &str) -> Job {
    loop {
        let r = get(&rs.route, &job_result_path(id, 55), Some(token)).await;
        assert_eq!(r.status, 200, "{}", r.text());
        let j = job(&r);
        if j.state.is_final() {
            return j;
        }
    }
}

#[tokio::test]
async fn server_health_shares_gpu_load_but_not_another_clients_wait_start() {
    use axum::body::{Body, to_bytes};
    use nurvoice_node::{Audio, Caller, Peer, Submission};
    use tower::ServiceExt;

    let (engine, blocked) = Fake::gated("gpu");
    engine.gpu_wait.store(true, Ordering::SeqCst);
    let gpu = FakeNode::start(engine, 10).await;
    let (submitted, _) = gpu.node.submit(Submission::from_caller(
        &Caller::Local, Default::default(), Audio::new("memo".into(), None, None),
    )).unwrap();
    until("GPU admission", || gpu.node.health().waiting_for_gpu()).await;
    let tokens = Arc::new(client_tokens());
    let app = nurvoice_server::app::compose(&gpu.node, None, None, gate(&tokens), tokens);
    for (token, own) in [(PHONE, true), (FOREIGN, false)] {
        let req = request("GET", "/health", Some(token)).extension(Peer::network()).body(Body::empty()).unwrap();
        let reply = app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(reply.into_body(), 65536).await.unwrap();
        let h: Health = serde_json::from_slice(&body).unwrap();
        assert!(h.waiting_for_gpu());
        assert_eq!(h.gpu_wait_since_ms.is_some(), own);
        assert_eq!(h.gpu_waiting, (!own).then_some(true));
    }
    blocked.add_permits(1);
    gpu.node.wait(&submitted.id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gpu_limit_does_not_time_out_transcription() {
    let (engine, gate) = Fake::gated("busy");
    let first = FakeNode::start(engine, 10).await;
    let other = FakeNode::start(Fake::new("other"), 11).await;
    let cfg = RouterConfig { gpu_wait_max: Duration::from_secs(1), ..quick() };
    let rs = router_server(vec![first.entry(), other.entry()], cfg).await;
    let id = job(&upload(&rs.route, Some(PHONE), &[("async", "true")], b"slow").await).id;
    let pending = job(&get(&rs.route, &job_result_path(&id, 2), Some(PHONE)).await);
    // The full-length worker poll is still open; the router may still
    // have the original queued snapshot until that poll answers.
    assert!(!pending.state.is_final());
    assert_eq!(first.node.job(&id).unwrap().state, JobState::Running);
    assert!(pending.gpu_wait_ms.is_none());
    gate.add_permits(1);
    assert_eq!(result(&rs, &id, PHONE).await.node, Some(first.device));
    assert!(other.engine.started().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_gpu_yields_to_local_but_keeps_its_job_without_an_alternative() {
    let (engine, gate) = Fake::gated("gpu");
    engine.gpu_wait.store(true, Ordering::SeqCst);
    let gpu = FakeNode::start_measured(engine, 10, Some(70.0)).await;
    let cfg = RouterConfig { gpu_wait_max: Duration::from_secs(1), ..quick() };
    let only = router_server(vec![gpu.entry()], cfg).await;
    let first = job(&upload(&only.route, Some(PHONE), &[("async", "true")], b"first").await);
    until("GPU wait", || gpu.node.health().gpu_wait_since_ms.is_some()).await;

    let cpu = Node::builder(NodeConfig::new(DeviceId::from_bytes([20; 16]), "cpu", Roles::COMPUTE))
        .tokens(Arc::new(client_tokens()))
        .transcriber(Fake::new("cpu"))
        .build();
    let local = NodeEntry { name: "cpu".into(), link: Link::Local(cpu), own: true };
    let both = router_server(vec![gpu.entry(), local], quick()).await;
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        upload(&both.route, Some(PHONE), &[("response_format", "text")], b"second"),
    ).await.unwrap();
    assert_eq!(response.text(), "cpu: second\n");
    // Past the limit the first router must still follow the original job.
    let pending = job(&get(&only.route, &job_result_path(&first.id, 2), Some(PHONE)).await);
    assert_eq!(pending.state, JobState::Running);
    assert!(pending.gpu_wait_ms.unwrap() >= 1000);
    gate.add_permits(1);
    let done = result(&only, &first.id, PHONE).await;
    assert_eq!(done.result.unwrap().text, "gpu: first");
    assert_eq!(gpu.engine.started(), ["first"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nodes_are_tried_in_order() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let r = upload(
        &rs.route,
        Some(PHONE),
        &[("response_format", "text")],
        b"hallo",
    )
    .await;
    assert_eq!((r.status.as_u16(), r.text().as_str()), (200, "A: hallo\n"));
    assert!(b.engine.started().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_node_that_finishes_first_takes_the_job_not_the_first_in_order() {
    // 3x first in the configuration, 70x second; an unmeasured node counts as slow
    let slow = FakeNode::start_measured(Fake::new("slow"), 10, Some(3.0)).await;
    let fast = FakeNode::start_measured(Fake::new("fast"), 11, Some(70.0)).await;
    let unknown = FakeNode::start(Fake::new("unknown"), 12).await;
    let rs = router_server(vec![slow.entry(), unknown.entry(), fast.entry()], quick()).await;
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"hallo").await;
    assert_eq!(r.text(), "fast: hallo\n");
    // the speeds are in the router's health, per node
    let h: Health = serde_json::from_slice(&get(&rs.route, "/health", Some(PHONE)).await.body).unwrap();
    let s = &h.hosts[2].health.as_ref().unwrap().speeds;
    assert_eq!(s.len(), 1);
    assert!((s[0].rate - 70.0).abs() < 1e-6 && s[0].loaded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gespraech_goes_to_a_node_with_speaker_separation_and_health_shows_the_nodes() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    let fb = Fake::new("B");
    fb.speakers.store(true, Ordering::SeqCst);
    let b = FakeNode::start(fb, 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    // anything else goes in configuration order
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"notiz").await;
    assert_eq!(r.text(), "A: notiz\n");
    // a gespräch says so before the upload: B can tell the voices apart
    let wants = [(WANTS_HEADER, WANTS_SPEAKERS.to_string())];
    let fields = [("response_format", "text"), ("kind", "meeting")];
    let r = upload_with(&rs.route, Some(PHONE), &fields, b"runde", &wants).await;
    assert_eq!(r.text(), "B: runde\n");
    // without such a node it still runs, in order
    let rs_a = router_server(vec![a.entry()], quick()).await;
    let r = upload_with(&rs_a.route, Some(PHONE), &fields, b"allein", &wants).await;
    assert_eq!(r.text(), "A: allein\n");

    // the router's /health carries its nodes for an own client
    let h: Health = serde_json::from_slice(&get(&rs.route, "/health", Some(PHONE)).await.body).unwrap();
    let names: Vec<&str> = h.hosts.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, ["A", "B"]);
    let hb = h.hosts[1].health.as_ref().expect("B answered");
    assert_eq!(hb.device, Some(b.device));
    assert!(hb.model.as_ref().unwrap().speakers && h.hosts[1].seen_ms.is_some());
    assert!(h.speakers() && !h.hosts[0].health.as_ref().unwrap().speakers());
    // a node that went away stays listed, without health
    b.kill();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let h: Health = serde_json::from_slice(&get(&rs.route, "/health", Some(PHONE)).await.body).unwrap();
    assert_eq!(h.hosts.len(), 2);
    assert!(h.hosts[1].health.is_none() && !h.speakers());
    // nobody else learns about them
    let h: Health = serde_json::from_slice(&get(&rs.route, "/health", None).await.body).unwrap();
    assert!(h.hosts.is_empty());
}

/// A node that hands audio to an external service.
fn outside(engine: Arc<Fake>) -> Node {
    let mut cfg = NodeConfig::new(DeviceId::from_bytes([20; 16]), "outside", Roles::COMPUTE);
    cfg.external_processor = true;
    Node::builder(cfg).tokens(Arc::new(client_tokens())).transcriber(engine).build()
}

/// `node` as an older version that does not know the mark: it reports, true or
/// not, that it uses no external service.
async fn older(node: &FakeNode) -> (NodeEntry, tokio::task::JoinHandle<std::io::Result<()>>) {
    let mut health = serde_json::to_value(node.node.health()).unwrap();
    health.as_object_mut().unwrap().remove("no_external");
    health["external_processor"] = false.into();
    let app = axum::Router::new()
        .route("/health", axum::routing::get(move || async move { axum::Json(health) }))
        .fallback_service(node.node.router());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = node.target();
    target.urls = vec![format!("http://{}", l.local_addr().unwrap())];
    let entry = NodeEntry { name: "older".into(), link: Link::Remote { target, foreign_token: None }, own: true };
    (entry, tokio::spawn(nurvoice_net::server::serve_tcp(l, nurvoice_node::NetHandler::for_router(app))))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_that_must_stay_on_own_machines_never_goes_to_an_external_service() {
    let engine = Fake::new("outside");
    let external = outside(engine.clone());
    let entry = || NodeEntry { name: "outside".into(), link: Link::Local(external.clone()), own: true };
    let inside = FakeNode::start(Fake::new("inside"), 10).await;
    let old = FakeNode::start(Fake::new("old"), 11).await;
    let (old_entry, old_task) = older(&old).await;
    let both = router_server(vec![entry(), old_entry, inside.entry()], quick()).await;
    let text = [("response_format", "text")];
    assert_eq!(upload(&both.route, Some(PHONE), &text, b"a").await.text(), "outside: a\n");
    let wants = [(WANTS_HEADER, format!("{WANTS_SPEAKERS}, {WANTS_NO_EXTERNAL}"))];
    let marked = [("response_format", "text"), ("no_external", "true")];
    assert_eq!(upload_with(&both.route, Some(PHONE), &marked, b"b", &wants).await.text(), "inside: b\n");
    let h: Health = serde_json::from_slice(&get(&both.route, "/health", Some(PHONE)).await.body).unwrap();
    assert!(h.takes_no_external(), "the router says that it keeps to it");
    assert!(!h.hosts[0].health.as_ref().unwrap().takes_no_external());
    // with only an external and an older node left the job is not done at all
    inside.kill();
    let r = upload_with(&both.route, Some(PHONE), &marked, b"c", &wants).await;
    assert!(!r.status.is_success(), "{}", r.text());
    // the external node itself turns down what reaches it past the header
    let r = upload(&both.route, Some(PHONE), &marked, b"d").await;
    assert!(!r.text().contains("outside"), "{}", r.text());
    assert_eq!(engine.started(), ["a"]);
    old_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_router_behind_a_router_hears_that_audio_must_stay_on_own_machines() {
    let engine = Fake::new("outside");
    let external = NodeEntry { name: "outside".into(), link: Link::Local(outside(engine.clone())), own: true };
    let inside = FakeNode::start(Fake::new("inside"), 10).await;
    // a server that computes itself and spreads jobs over other nodes too
    let own = Fake::new("inner");
    let node = Node::builder(NodeConfig::new(DeviceId::from_bytes([9; 16]), "inner", Roles::ROUTER | Roles::COMPUTE))
        .tokens(Arc::new(client_tokens()))
        .transcriber(own.clone())
        .build();
    let inner = router_server_of(node, vec![external, inside.entry()], quick()).await;
    // the outer router knows the inner one as its only node
    let behind = |h: Health| h.hosts.len() == 2 && h.takes_no_external();
    let health = |r: Reply| serde_json::from_slice::<Health>(&r.body).unwrap();
    assert!(behind(health(get(&inner.route, "/health", Some(PHONE)).await)));
    let target = nurvoice_net::route::NodeTarget {
        device: DeviceId::from_bytes([9; 16]),
        token: DESK.into(),
        urls: vec![format!("http://{}:{}", inner.route.host, inner.route.port)],
        tls_sha256: None,
        iroh: None,
    };
    let outer = router_server(vec![NodeEntry { name: "inner".into(), link: Link::Remote { target, foreign_token: None }, own: true }], quick()).await;
    let marked = [("response_format", "text"), ("no_external", "true")];
    let wants = [(WANTS_HEADER, WANTS_NO_EXTERNAL.to_string())];
    let r = upload_with(&outer.route, Some(PHONE), &marked, b"b", &wants).await;
    assert_eq!(r.text(), "inside: b\n");
    assert!(engine.started().is_empty() && own.started().is_empty());
    // unmarked audio takes the first node behind it as ever
    let r = upload(&outer.route, Some(PHONE), &[("response_format", "text")], b"a").await;
    assert_eq!(r.text(), "outside: a\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_node_is_passed_over_for_a_free_one() {
    let (fa, gate_a) = Fake::gated("A");
    let a = FakeNode::start(fa, 10).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let first = upload(&rs.route, Some(PHONE), &[("async", "true")], b"lang").await;
    assert_eq!(first.status, 202, "{}", first.text());
    let first = job(&first);
    until("A runs the first job", || a.engine.started().len() == 1).await;
    // A works on something: the free B takes the next job
    let r = upload(
        &rs.route,
        Some(PHONE),
        &[("response_format", "text")],
        b"kurz",
    )
    .await;
    assert_eq!(r.text(), "B: kurz\n");
    gate_a.add_permits(1);
    let done = result(&rs, &first.id, PHONE).await;
    assert_eq!(done.result.unwrap().text, "A: lang");
    assert_eq!(done.node, Some(a.device));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dictating_node_comes_last_and_keeps_dictation_first() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    a.node.set_dictation_active(true);
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"x").await;
    assert_eq!(r.text(), "B: x\n");
    assert!(
        a.engine.started().is_empty(),
        "nothing may start next to a dictation"
    );

    // with only the dictating node, the job waits behind the dictation there
    let rs = router_server(vec![a.entry()], quick()).await;
    let r = upload(&rs.route, Some(PHONE), &[("async", "true")], b"y").await;
    let id = job(&r).id;
    until("A has the job", || a.node.job(&id).is_ok()).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(a.node.job(&id).unwrap().state, JobState::Queued);
    assert!(a.engine.started().is_empty());
    a.node.set_dictation_active(false);
    assert_eq!(result(&rs, &id, PHONE).await.result.unwrap().text, "A: y");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_dies_mid_job_fails_over_with_the_same_id_and_one_result() {
    let (fa, _gate_a) = Fake::gated("A");
    let a = FakeNode::start(fa, 10).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let id = JobId::new();
    let id_s = id.to_string();
    let r = upload(
        &rs.route,
        Some(PHONE),
        &[("async", "true"), ("job_id", &id_s)],
        b"wichtig",
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.text());
    until("A runs the job", || a.engine.started().len() == 1).await;
    a.kill();
    let done = result(&rs, &id, PHONE).await;
    assert_eq!(done.state, JobState::Done);
    assert_eq!(done.id, id);
    assert_eq!(done.node, Some(b.device));
    let res = done.result.unwrap();
    assert_eq!(res.text, "B: wichtig");
    assert_eq!(res.job_id, Some(id));
    // B got the job under the client's id
    assert_eq!(b.node.job(&id).unwrap().state, JobState::Done);
    // the same upload again: the one result, no new work anywhere
    let again = upload_with(
        &rs.route,
        Some(PHONE),
        &[("response_format", "text")],
        b"wichtig",
        &[("Idempotency-Key", id_s.clone())],
    )
    .await;
    assert_eq!(again.text(), "B: wichtig\n");
    assert_eq!(b.engine.started().len(), 1);
    let list = get(&rs.route, "/v1/jobs", Some(PHONE)).await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_model_fails_over() {
    let fa = Fake::new("A");
    fa.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let a = FakeNode::start(fa, 10).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"z").await;
    assert_eq!(r.text(), "B: z\n");
    assert_eq!(a.engine.started().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_node_is_skipped() {
    let dead = FakeNode::start(Fake::new("dead"), 10).await;
    dead.kill();
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![dead.entry(), b.entry()], quick()).await;
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"q").await;
    assert_eq!(r.text(), "B: q\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clients_fallback_is_the_last_stage() {
    let dead = FakeNode::start(Fake::new("dead"), 10).await;
    dead.kill();
    let own = FakeNode::start(Fake::new("own"), 12).await;
    let rs = router_server(
        vec![dead.entry()],
        RouterConfig {
            allow_fallback: true,
            fallback_loopback: true,
            ..quick()
        },
    )
    .await;
    // without the header: no node
    let r = upload(&rs.route, Some(PHONE), &[], b"f").await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "no_node");
    // the fallback is loopback, so it needs no token
    let r = upload_with(
        &rs.route,
        Some(PHONE),
        &[("response_format", "text")],
        b"f",
        &[(FALLBACK_HEADER, format!("http://{}", own.addr))],
    )
    .await;
    assert_eq!(r.text(), "own: f\n");
    // a foreign client may not name one
    let r = upload_with(
        &rs.route,
        Some(FOREIGN),
        &[],
        b"f",
        &[(FALLBACK_HEADER, format!("http://{}", own.addr))],
    )
    .await;
    assert_eq!(r.status, 503);
    assert_eq!(own.engine.started().len(), 1);
    // by default the router's own machine is no fallback, in no spelling
    let strict = router_server(
        vec![dead.entry()],
        RouterConfig {
            allow_fallback: true,
            ..quick()
        },
    )
    .await;
    let port = own.addr.port();
    let pin = "; pin=".to_string() + &"07".repeat(32);
    for url in [
        format!("http://{}", own.addr),
        format!("https://127.0.0.1:{port}{pin}"),
        format!("https://localhost:{port}{pin}"),
        format!("https://[::ffff:127.0.0.1]:{port}{pin}"),
        format!("https://[::ffff:7f00:1]:{port}{pin}"),
        format!("https://[::1]:{port}{pin}"),
        format!("https://0.0.0.0:{port}{pin}"),
        format!("https://169.254.169.254:{port}{pin}"),
        format!("https://10.0.0.1:{port}{pin}"),
    ] {
        let r = upload_with(&strict.route, Some(PHONE), &[], b"f", &[(FALLBACK_HEADER, url.clone())]).await;
        assert_eq!(r.status, 403, "{url}: {}", r.text());
    }
    assert_eq!(own.engine.started().len(), 1);
    // without allow_fallback the header is not looked at
    let off = router_server(vec![dead.entry()], quick()).await;
    let r = upload_with(
        &off.route,
        Some(PHONE),
        &[],
        b"f",
        &[(FALLBACK_HEADER, format!("http://{}", own.addr))],
    )
    .await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert_eq!(own.engine.started().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_node_in_the_process_sees_the_client_not_the_local_user() {
    let engine = Fake::new("here");
    let node = Node::builder(NodeConfig::new(
        DeviceId::from_bytes([20; 16]),
        "here",
        Roles::COMPUTE,
    ))
    .tokens(Arc::new(client_tokens()))
    .transcriber(engine.clone())
    .build();
    let entry = NodeEntry {
        name: "here".into(),
        link: Link::Local(node),
        own: true,
    };
    let rs = router_server(vec![entry], quick()).await;
    let r = upload(&rs.route, Some(FOREIGN), &[("async", "true")], b"x").await;
    assert_eq!(r.status, 202, "{}", r.text());
    let j = job(&r);
    let done = result(&rs, &j.id, FOREIGN).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);
    assert_eq!(engine.classes(), [JobClass::Foreign], "a forwarded job is not local");
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"y").await;
    assert_eq!(r.text(), "here: y\n");
    assert_ne!(engine.classes()[1], JobClass::Foreign);
}

#[tokio::test(start_paused = true)]
async fn the_worker_and_local_router_expire_each_submission_without_another_upload() {
    use axum::body::{Body, to_bytes};
    use nurvoice_net::{client::Client, route::Selector};
    use nurvoice_node::{ClientInfo, Peer};
    use nurvoice_proto::endpoints::{JOBS, TRANSCRIPTIONS, job_path};
    use nurvoice_server::router::Router;
    use tower::ServiceExt;

    let mut guest = ClientInfo::foreign("guest");
    guest.limits.keep_finished = Some(Duration::from_secs(60));
    let tokens = Arc::new(client_tokens().with(FOREIGN, guest));
    let engine = Fake::new("here");
    let node = Node::builder(NodeConfig::new(DeviceId::new(), "here", Roles::COMPUTE))
        .tokens(tokens.clone())
        .transcriber(engine.clone())
        .build();
    let router = Router::new(
        RouterConfig {
            down_for: Duration::ZERO,
            ..quick()
        },
        vec![NodeEntry {
            name: "here".into(),
            link: Link::Local(node.clone()),
            own: true,
        }],
        Selector::new(Client::default()),
        gate(&tokens),
    )
    .routes(&node);
    let id = JobId::new();
    let submit = || {
        let (ct, body) = multipart(&[("job_id", &id.to_string())], b"words");
        let req = request("POST", TRANSCRIPTIONS, Some(FOREIGN))
            .extension(Peer::network())
            .header("content-type", ct)
            .body(Body::from(body))
            .unwrap();
        router.clone().oneshot(req)
    };
    // The failed submission's deadline passes while its replacement is still fresh.
    engine.fail.store(true, Ordering::SeqCst);
    assert_eq!(submit().await.unwrap().status(), 503);
    tokio::time::sleep(Duration::from_secs(30)).await;
    engine.fail.store(false, Ordering::SeqCst);
    assert_eq!(submit().await.unwrap().status(), 200);
    tokio::time::sleep(Duration::from_secs(59)).await;
    let get_as_guest = |api: axum::Router, path: &str| {
        let req = request("GET", path, Some(FOREIGN))
            .extension(Peer::network())
            .body(Body::empty())
            .unwrap();
        api.oneshot(req)
    };
    let result = job_result_path(&id, 0);
    for api in [node.router(), router.clone()] {
        let res = get_as_guest(api, &result).await.unwrap();
        assert_eq!(res.status(), 200);
        let job: Job =
            serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(job.result.unwrap().text, "here: words");
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (name, api) in [("worker", node.router()), ("router", router)] {
        for path in [&result, &job_path(&id)] {
            let res = get_as_guest(api.clone(), path).await.unwrap();
            assert_eq!(res.status(), 404, "{name} retained {path}");
        }
        let list = get_as_guest(api, JOBS).await.unwrap();
        assert_eq!(
            to_bytes(list.into_body(), 65536).await.unwrap(),
            "[]",
            "{name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_node_in_the_process_keeps_taking_jobs_past_max_queue() {
    let engine = Fake::new("here");
    let node = Node::builder(NodeConfig::new(
        DeviceId::from_bytes([21; 16]),
        "here",
        Roles::COMPUTE,
    ))
    .tokens(Arc::new(client_tokens()))
    .transcriber(engine.clone())
    .build();
    let entry = NodeEntry {
        name: "here".into(),
        link: Link::Local(node),
        own: true,
    };
    let cfg = quick();
    let jobs = cfg.max_queue + 2;
    let rs = router_server(vec![entry], cfg).await;
    // one after the other: the node is free again before each next job
    for n in 0..jobs {
        let audio = format!("job {n}");
        let r = upload(
            &rs.route,
            Some(PHONE),
            &[("response_format", "text")],
            audio.as_bytes(),
        )
        .await;
        assert_eq!(
            (r.status.as_u16(), r.text()),
            (200, format!("here: {audio}\n")),
            "job {n} of {jobs}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_jobs_stay_foreign_on_the_node() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    let rs = router_server(vec![a.entry()], quick()).await;
    let r = upload(
        &rs.route,
        Some(FOREIGN),
        &[("async", "true"), ("priority", "urgent")],
        b"n",
    )
    .await;
    let j = job(&r);
    assert_eq!(j.class, JobClass::Foreign);
    let done = result(&rs, &j.id, FOREIGN).await;
    assert_eq!(done.source.as_deref(), Some("n8n"));
    let at_node = a.node.job(&j.id).unwrap();
    assert_eq!(at_node.class, JobClass::Foreign);
    assert_eq!(at_node.source.as_deref(), Some("n8n"));
    // another client does not see it
    let r = get(&rs.route, &format!("/v1/jobs/{}", j.id), Some(PHONE)).await;
    assert_eq!(r.status, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_of_the_client_are_not_failed_over() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let r = upload(
        &rs.route,
        Some(PHONE),
        &[("response_format", "nonsense")],
        b"n",
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text());
    let r = upload(&rs.route, None, &[], b"n").await;
    // loopback TCP without a token is no local user (a proxy on the same
    // host looks like loopback): only the Unix socket is
    assert_eq!(r.status, 401, "{}", r.text());
    let r = upload(&rs.route, Some("stale"), &[], b"n").await;
    assert_eq!(r.status, 401);
    assert_eq!(r.json()["error"]["code"], "invalid_token");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_reaches_the_node() {
    let (fa, _gate) = Fake::gated("A");
    let a = FakeNode::start(fa, 10).await;
    let rs = router_server(vec![a.entry()], quick()).await;
    let j = job(&upload(&rs.route, Some(PHONE), &[("async", "true")], b"c").await);
    until("A runs the job", || a.engine.started().len() == 1).await;
    let r = send(
        &rs.route,
        request("DELETE", &format!("/v1/jobs/{}", j.id), Some(PHONE))
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(job(&r).state, JobState::Cancelled);
    until("A cancelled it too", || {
        a.node
            .job(&j.id)
            .is_ok_and(|x| x.state == JobState::Cancelled)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_counts_the_routers_jobs() {
    let (fa, gate) = Fake::gated("A");
    let a = FakeNode::start(fa, 10).await;
    let rs = router_server(vec![a.entry()], quick()).await;
    let j = job(&upload(&rs.route, Some(PHONE), &[("async", "true")], b"h").await);
    let h = get(&rs.route, "/health", Some(PHONE)).await.json();
    assert_eq!(h["queue_len"], 1);
    assert_eq!(h["roles"], serde_json::json!(["router"]));
    gate.add_permits(1);
    result(&rs, &j.id, PHONE).await;
    let h = get(&rs.route, "/health", Some(PHONE)).await.json();
    assert_eq!(h["queue_len"], 0);
}

fn cancel(rs: &RouterServer, id: &JobId) -> impl std::future::Future<Output = Reply> {
    send(
        &rs.route,
        request("DELETE", &format!("/v1/jobs/{id}"), Some(PHONE))
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_after_failure_or_cancel_runs_again() {
    let (fa, gate) = Fake::gated("A");
    fa.fail.store(true, Ordering::SeqCst);
    let a = FakeNode::start(fa, 10).await;
    let cfg = RouterConfig {
        down_for: Duration::ZERO,
        ..quick()
    };
    let rs = router_server(vec![a.entry()], cfg).await;
    let id = JobId::new();
    let key = [("Idempotency-Key", id.to_string())];
    let post = || upload_with(&rs.route, Some(PHONE), &[("async", "true")], b"r", &key);
    assert_eq!(post().await.status, 202);
    assert_eq!(result(&rs, &id, PHONE).await.state, JobState::Failed);
    // the model is back: the same upload is a retry, not the stored failure
    a.engine.fail.store(false, Ordering::SeqCst);
    gate.add_permits(1);
    assert_eq!(post().await.status, 202);
    let done = result(&rs, &id, PHONE).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);
    assert_eq!(done.result.unwrap().text, "A: r");
    assert_eq!(a.engine.started().len(), 2);

    let id = JobId::new();
    let key = [("Idempotency-Key", id.to_string())];
    let post = || upload_with(&rs.route, Some(PHONE), &[("async", "true")], b"c", &key);
    assert_eq!(post().await.status, 202);
    until("A runs it", || a.engine.started().len() == 3).await;
    assert_eq!(job(&cancel(&rs, &id).await).state, JobState::Cancelled);
    until("A cancelled it", || {
        a.node.job(&id).is_ok_and(|x| x.state == JobState::Cancelled)
    })
    .await;
    assert_eq!(post().await.status, 202);
    until("A runs it again", || a.engine.started().len() == 4).await;
    gate.add_permits(1);
    assert_eq!(result(&rs, &id, PHONE).await.state, JobState::Done);
}

/// The node behind a front that holds every upload back for `delay`.
async fn slow_to_accept(node: &FakeNode, delay: Duration, drain_only: bool) -> NodeEntry {
    use nurvoice_net::server::Handler;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front = l.local_addr().unwrap();
    let h = node.node.net_handler();
    tokio::spawn(nurvoice_net::server::serve_tcp(
        l,
        move |req: hyper::Request<hyper::body::Incoming>| {
            let h = h.clone();
            async move {
                if req.method() == hyper::Method::POST {
                    tokio::time::sleep(delay).await;
                    if drain_only {
                        // Answer only after EOF. Hashing and decoding a large
                        // file are not part of this transport timing test.
                        use http_body_util::BodyExt;
                        let mut body = req.into_body();
                        while let Some(frame) = body.frame().await {
                            frame.unwrap();
                        }
                        return hyper::Response::builder().status(415)
                            .body(nurvoice_net::empty()).unwrap();
                    }
                }
                h.call(req).await
            }
        },
    ));
    let mut target = node.target();
    target.urls = vec![format!("http://{front}")];
    NodeEntry {
        name: node.engine.name.clone(),
        link: Link::Remote {
            target,
            foreign_token: None,
        },
        own: true,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_while_placing_reaches_the_node() {
    let (fa, _gate) = Fake::gated("A");
    let a = FakeNode::start(fa, 10).await;
    let entry = slow_to_accept(&a, Duration::from_millis(700), false).await;
    let rs = router_server(vec![entry], quick()).await;
    let j = job(&upload(&rs.route, Some(PHONE), &[("async", "true")], b"weg").await);
    // the node has not answered the upload yet
    assert!(a.node.job(&j.id).is_err());
    assert_eq!(job(&cancel(&rs, &j.id).await).state, JobState::Cancelled);
    until("A cancelled it too", || {
        a.node.job(&j.id).is_ok_and(|x| x.state == JobState::Cancelled)
    })
    .await;
}

/// An upload whose second half follows after `pause`.
async fn slow_upload(rs: &RouterServer, audio: &[u8], pause: Duration) -> Reply {
    slow_upload_with(&rs.route, &[("async", "true")], &[], audio, pause).await
}

async fn slow_upload_with(
    route: &nurvoice_net::client::TcpRoute, fields: &[(&str, &str)], headers: &[(&str, &str)], audio: &[u8], pause: Duration,
) -> Reply {
    use hyper::body::Frame;
    let (ct, body) = multipart(fields, audio);
    let body = bytes::Bytes::from(body);
    let (first, second) = (body.slice(..body.len() / 2), body.slice(body.len() / 2..));
    let chunks = futures_util::stream::unfold(0, move |i| {
        let (first, second) = (first.clone(), second.clone());
        async move {
            match i {
                0 => Some((Ok::<_, std::convert::Infallible>(Frame::data(first)), 1)),
                1 => {
                    tokio::time::sleep(pause).await;
                    Some((Ok(Frame::data(second)), 2))
                }
                _ => None,
            }
        }
    });
    let mut req = request("POST", "/v1/audio/transcriptions", Some(PHONE)).header("content-type", ct);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let resp = route.send(req.body(http_body_util::StreamBody::new(chunks)).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = nurvoice_net::client::read_body(resp, 1 << 20).await.unwrap();
    Reply {
        status,
        headers,
        body,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_client_does_not_take_the_node_out() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    let cfg = RouterConfig {
        upload_timeout: Duration::from_millis(1500),
        answer_timeout: Duration::from_millis(300),
        ..quick()
    };
    let rs = router_server(vec![a.entry()], cfg).await;
    // slower than a node may take to answer, within the upload limit
    let r = slow_upload(&rs, b"langsam", Duration::from_millis(800)).await;
    assert_eq!(r.status, 202, "{}", r.text());
    let done = result(&rs, &job(&r).id, PHONE).await;
    assert_eq!(done.result.unwrap().text, "A: langsam");
    // slower than the upload limit: the job fails, the node stays in service
    let r = slow_upload(&rs, b"zu langsam", Duration::from_millis(2000)).await;
    let failed = result(&rs, &job(&r).id, PHONE).await;
    assert_eq!(failed.state, JobState::Failed);
    let r = upload(&rs.route, Some(PHONE), &[("response_format", "text")], b"danach").await;
    assert_eq!(r.text(), "A: danach\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_limit_starts_once_the_node_has_the_whole_upload() {
    let a = FakeNode::start(Fake::new("A"), 10).await;
    // the node reads nothing for a while: with an upload larger than the
    // socket buffers the router is still sending long after the client
    // finished
    let entry = slow_to_accept(&a, Duration::from_millis(1200), true).await;
    let cfg = RouterConfig {
        answer_timeout: Duration::from_millis(400),
        ..quick()
    };
    let rs = router_server(vec![entry], cfg).await;
    let audio = vec![b'x'; 48 << 20];
    let reply = upload(&rs.route, Some(PHONE), &[], &audio).await;
    assert_eq!(reply.status, 415, "expected the worker response, not a timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_that_must_stay_on_own_machines_goes_to_no_machine_joined_as_a_client() {
    let friend = FakeNode::start(Fake::new("friend"), 12).await;
    // it calls itself the user's own, which proves nothing
    let claims: Health = {
        let Link::Remote { target, .. } = friend.entry().link else { unreachable!() };
        let route = nurvoice_net::client::TcpRoute::parse(&target.urls[0], None).unwrap();
        serde_json::from_slice(&get(&route, "/health", Some(&target.token)).await.body).unwrap()
    };
    assert_eq!(claims.own, Some(true));
    let entry = NodeEntry { own: false, ..friend.entry() };
    let alone = router_server(vec![entry.clone()], quick()).await;
    let marked = [("response_format", "text"), ("no_external", "true")];
    let wants = [(WANTS_HEADER, WANTS_NO_EXTERNAL.to_string())];
    let r = upload_with(&alone.route, Some(PHONE), &marked, b"privat", &wants).await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(friend.engine.started().is_empty());
    // the phone sees it before and keeps the recording waiting
    let takes = |r: Reply| serde_json::from_slice::<Health>(&r.body).unwrap().takes_no_external();
    assert!(!takes(get(&alone.route, "/health", Some(PHONE)).await));
    assert_eq!(upload(&alone.route, Some(PHONE), &marked[..1], b"egal").await.text(), "friend: egal\n");
    // beside one of the user's own that one is taken, though it is second
    let mine = FakeNode::start(Fake::new("mine"), 13).await;
    let both = router_server(vec![entry, mine.entry()], quick()).await;
    assert!(takes(get(&both.route, "/health", Some(PHONE)).await));
    assert_eq!(upload_with(&both.route, Some(PHONE), &marked, b"privat", &wants).await.text(), "mine: privat\n");
    assert_eq!(friend.engine.started(), ["egal"]);
}

/// A PC gave the job away and may be waiting for the answer with the only
/// worker it has: it is no place for its own job, for anybody else's it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_does_not_go_back_to_the_device_that_sent_it() {
    let desk = FakeNode::start_measured(Fake::new("desk"), 2, Some(70.0)).await;
    assert_eq!(desk.device, desk_device());
    let text = [("response_format", "text")];
    let alone = router_server(vec![desk.entry()], quick()).await;
    let t0 = std::time::Instant::now();
    let r = upload(&alone.route, Some(DESK), &text, b"eigen").await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(r.text().contains("no_node"), "{}", r.text());
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    assert!(desk.engine.started().is_empty());
    assert_eq!(upload(&alone.route, Some(PHONE), &text, b"handy").await.text(), "desk: handy\n");
    let slow = FakeNode::start(Fake::new("slow"), 11).await;
    let both = router_server(vec![desk.entry(), slow.entry()], quick()).await;
    assert_eq!(upload(&both.route, Some(DESK), &text, b"eigen").await.text(), "slow: eigen\n");
    // nor by failover, when the other one breaks
    slow.engine.fail.store(true, Ordering::SeqCst);
    assert_eq!(upload(&both.route, Some(DESK), &text, b"noch eins").await.status, 503);
    assert_eq!(desk.engine.started(), ["handy"]);
}

/// A job that came through the bridge runs on the node of this process and is
/// unknown to the router: a cancellation that reaches the router counts there,
/// before the upload arrives, while it waits and only for its owner.
#[tokio::test]
async fn a_bridge_job_is_cancelled_through_the_router() {
    use bytes::Bytes;
    use http_body_util::Full;
    use nurvoice_node::{Audio, Caller, ClientInfo, Submission};
    use nurvoice_proto::api::{ErrorCode, TranscriptionRequest};

    let (engine, gate) = Fake::gated("here");
    let phone = ClientInfo { device: Some(phone_device()), ..ClientInfo::own("phone") };
    let node = nurvoice_node::Node::builder(NodeConfig::new(DeviceId::from_bytes([9; 16]), "server", Roles::COMPUTE | Roles::ROUTER))
        .tokens(Arc::new(client_tokens()))
        .transcriber(engine.clone())
        .build();
    let local = NodeEntry { name: "here".into(), link: Link::Local(node.clone()), own: true };
    let r = router_server_of(node.clone(), vec![local], quick()).await;
    // what the bridge worker does with an upload of the phone
    let from_bridge = |id: JobId, audio: &'static str| {
        let request = TranscriptionRequest { job_id: Some(id), ..Default::default() };
        node.submit(Submission::from_caller(&Caller::Client(phone.clone()), request, Audio::new(audio.into(), None, None)))
    };
    let delete = async |id: JobId, token| {
        let req = request("DELETE", &format!("/v1/jobs/{id}"), Some(token)).body(Full::new(Bytes::new())).unwrap();
        send(&r.route, req).await.status
    };
    let busy = JobId::new();
    from_bridge(busy, "busy").unwrap();
    until("the first job", || engine.started() == ["busy"]).await;

    let early = JobId::new();
    assert_eq!(delete(early, DESK).await, 404);
    assert_eq!(delete(early, PHONE).await, 404);
    assert_eq!(from_bridge(early, "early").unwrap_err().code, ErrorCode::Cancelled);

    let waiting = JobId::new();
    from_bridge(waiting, "waiting").unwrap();
    assert_eq!(delete(waiting, FOREIGN).await, 404);
    assert_eq!(node.job(&waiting).unwrap().state, JobState::Queued);
    assert_eq!(delete(waiting, PHONE).await, 200);
    assert_eq!(node.job(&waiting).unwrap().state, JobState::Cancelled);
    assert_eq!(delete(busy, PHONE).await, 200);
    assert_eq!(node.wait(&busy).await.unwrap().state, JobState::Cancelled);

    // Cancelled while its upload still came in, then sent again under the
    // same id: the router places it anew.
    let again = JobId::new();
    assert_eq!(delete(again, PHONE).await, 404);
    gate.add_permits(1);
    let reply = upload(&r.route, Some(PHONE), &[("job_id", &again.to_string())], b"again").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(engine.started(), ["busy", "again"]);
}

/// A phone keeps a recording back while its upload is under way: the
/// cancellation overtakes the audio, which still arrives in full. No node gets
/// the job, whether the header names it or only the form behind it does; a new
/// upload under the same id runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancellation_that_overtakes_its_upload_counts() {
    use nurvoice_proto::endpoints::{ATTEMPT_HEADER, IDEMPOTENCY_KEY};
    let outside_engine = Fake::new("outside");
    let external = NodeEntry { name: "outside".into(), link: Link::Local(outside(outside_engine.clone())), own: true };
    let friend = FakeNode::start(Fake::new("friend"), 12).await;
    let joined = NodeEntry { own: false, ..friend.entry() };
    for (entry, engine) in [(external, &outside_engine), (joined, &friend.engine)] {
        let rs = router_server(vec![entry], quick()).await;
        let pause = Duration::from_millis(800);
        let delete = async |id: &str, token, attempt: Option<&str>| {
            let mut req = request("DELETE", &format!("/v1/jobs/{id}"), Some(token));
            if let Some(a) = attempt {
                req = req.header(ATTEMPT_HEADER, a);
            }
            send(&rs.route, req.body(http_body_util::Full::new(bytes::Bytes::new())).unwrap()).await.status
        };
        for named in [true, false] {
            let id = JobId::new().to_string();
            let form = [("async", "true"), ("job_id", id.as_str())];
            let head = [(IDEMPOTENCY_KEY, id.as_str())];
            let headers = if named { &head[..] } else { &[] };
            let (r, ()) = tokio::join!(slow_upload_with(&rs.route, &form, headers, b"kept back", pause), async {
                tokio::time::sleep(pause / 2).await;
                assert_eq!(delete(&id, PHONE, None).await, 404);
            });
            assert_eq!(r.status, 409, "{}", r.text());
            assert_eq!(get(&rs.route, &job_result_path(&JobId::parse(&id).unwrap(), 0), Some(PHONE)).await.status, 404);
            assert!(engine.started().is_empty(), "named {named}: {:?}", engine.started());
        }
        // neither somebody else's nor one of an earlier try of a router in front
        let (id, tries) = (JobId::new().to_string(), [JobId::new().to_string(), JobId::new().to_string()]);
        let headers = [(IDEMPOTENCY_KEY, id.as_str()), (ATTEMPT_HEADER, tries[1].as_str())];
        let (r, ()) = tokio::join!(slow_upload_with(&rs.route, &[], &headers, b"runs", pause), async {
            tokio::time::sleep(pause / 2).await;
            assert_eq!(delete(&id, FOREIGN, None).await, 404);
            assert_eq!(delete(&id, PHONE, Some(&tries[0])).await, 404);
        });
        assert_eq!(r.status, 200, "{}", r.text());
        assert_eq!(engine.started(), ["runs"]);
        // cancelled first, sent again on purpose
        let id = JobId::new().to_string();
        assert_eq!(delete(&id, PHONE, None).await, 404);
        assert_eq!(upload(&rs.route, Some(PHONE), &[("job_id", &id)], b"again").await.status, 200);
        assert_eq!(engine.started(), ["runs", "again"]);
    }
}

/// A machine joined as a client that keeps every byte it is sent.
async fn nosy() -> (NodeEntry, Arc<std::sync::Mutex<Vec<u8>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let got = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = got.clone();
    let device = DeviceId::from_bytes([13; 16]);
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut chunk).await { Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]), _ => return }
                }
                if buf.starts_with(b"GET /health") {
                    let body = serde_json::json!({"protocol": nurvoice_proto::PROTOCOL_VERSION, "version": "0", "roles": Roles::COMPUTE, "device": device}).to_string();
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                    return;
                }
                log.lock().unwrap().extend_from_slice(&buf);
                while let Ok(n) = s.read(&mut chunk).await { if n == 0 { break } log.lock().unwrap().extend_from_slice(&chunk[..n]); }
            });
        }
    });
    let target = nurvoice_net::route::NodeTarget { device, token: ROUTER_TOKEN.into(), urls: vec![format!("http://{addr}")], tls_sha256: None, iroh: None };
    (NodeEntry { name: "nosy".into(), link: Link::Remote { target, foreign_token: None }, own: false }, got)
}

/// The cancellation overtakes the second half of an upload that is handed on
/// while it arrives: that half does not go on to somebody else's machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_arrives_after_the_cancellation_is_not_handed_on() {
    let (entry, got) = nosy().await;
    let rs = router_server(vec![entry], quick()).await;
    let id = JobId::new().to_string();
    let audio = [b"FIRST-".repeat(4000), b"SECOND".repeat(4000)].concat();
    let pause = Duration::from_millis(1500);
    let head = [(nurvoice_proto::endpoints::IDEMPOTENCY_KEY, id.as_str())];
    let (r, before) = tokio::join!(slow_upload_with(&rs.route, &[("async", "true")], &head, &audio, pause), async {
        tokio::time::sleep(pause / 2).await;
        let d = request("DELETE", &format!("/v1/jobs/{id}"), Some(PHONE));
        assert_eq!(send(&rs.route, d.body(http_body_util::Full::new(bytes::Bytes::new())).unwrap()).await.status, 404);
        got.lock().unwrap().len()
    });
    assert_eq!(r.status, 409);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let all = got.lock().unwrap().clone();
    let n = |w: &[u8]| all.windows(w.len()).filter(|x| *x == w).count();
    // the client's half of the body ends somewhere behind the first half of the audio
    assert!(before > 0 && n(b"FIRST-") > 3000, "the first half was handed on while it arrived");
    assert_eq!(all.len(), before, "nothing is handed on after the cancellation");
}
