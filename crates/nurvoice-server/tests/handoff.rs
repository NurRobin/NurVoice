//! Race the router against real job endpoints, stopping one HTTP exchange
//! at a time rather than relying on a delay in the worker.
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use common::*;
use nurvoice_node::{NetHandler, Notifier, NotifyConfig, Webhook};
use nurvoice_proto::api::{Job, JobEvent, JobId, JobState};
use nurvoice_proto::endpoints::{MAX_WAIT_SECS, TRANSCRIPTIONS, job_path, job_result_path};
use nurvoice_proto::sync::DeviceId;
use nurvoice_server::router::{Link, NodeEntry, RouterConfig};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, mpsc};

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Probe,
    Accepted,
    BeforeSubmit,
    BeforeRetry,
    Body,
    BadGateway,
    Refuse,
    Delete,
    Record,
}

struct Front {
    stop: Stop,
    probes: AtomicUsize,
    posts: AtomicUsize,
    deletes: AtomicUsize,
    late_status: AtomicUsize,
    polls: std::sync::Mutex<Vec<String>>,
    entered: Notify,
    release: Notify,
}

impl Front {
    async fn pause(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }

    async fn stopped(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .unwrap();
    }
}

async fn intercept(State(f): State<Arc<Front>>, req: Request, next: Next) -> Response {
    let upload = req.uri().path() == TRANSCRIPTIONS;
    if req.uri().path().ends_with("/result") {
        f.polls
            .lock()
            .unwrap()
            .push(req.uri().query().unwrap_or_default().into());
    }
    if req.uri().path() == "/health" && f.probes.fetch_add(1, SeqCst) == 1 && f.stop == Stop::Probe
    {
        f.pause().await;
    }
    if req.method() == Method::DELETE {
        f.deletes.fetch_add(1, SeqCst);
    }
    if upload {
        let previous = f.posts.fetch_add(1, SeqCst);
        if f.stop == Stop::BeforeSubmit || (f.stop == Stop::BeforeRetry && previous == 1) {
            // Preserve a fully received request even if the router drops
            // the connection before the worker gets around to submitting it.
            let (parts, body) = req.into_parts();
            let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
            let request = Request::from_parts(parts, axum::body::Body::from(body));
            return tokio::spawn(async move {
                f.pause().await;
                let response = next.run(request).await;
                f.late_status
                    .store(response.status().as_u16().into(), SeqCst);
                response
            })
            .await
            .unwrap();
        }
        if f.stop == Stop::Refuse {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
    }
    if f.stop == Stop::Delete {
        if req.method() == Method::DELETE {
            f.pause().await;
        } else if req.uri().query() == Some(&format!("wait={MAX_WAIT_SECS}")) {
            // Make DELETE the only response that can carry the winner.
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    let response = next.run(req).await;
    if upload && f.stop == Stop::Accepted {
        f.pause().await;
    }
    if upload && f.stop == Stop::BadGateway {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    if upload && f.stop == Stop::Body {
        use futures_util::{StreamExt, stream};
        let prefix =
            stream::once(async { Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{")) });
        let body = axum::body::Body::from_stream(prefix.chain(stream::pending()));
        return (StatusCode::ACCEPTED, body).into_response();
    }
    response
}

async fn front(node: &FakeNode, stop: Stop) -> (NodeEntry, Arc<Front>) {
    let f = Arc::new(Front {
        stop,
        probes: 0.into(),
        posts: 0.into(),
        deletes: 0.into(),
        late_status: 0.into(),
        polls: Default::default(),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut target = node.target();
    target.urls = vec![format!("http://{}", l.local_addr().unwrap())];
    let app = node
        .node
        .router()
        .layer(from_fn_with_state(f.clone(), intercept));
    tokio::spawn(nurvoice_net::server::serve_tcp(
        l,
        NetHandler::for_router(app),
    ));
    (
        NodeEntry {
            name: node.engine.name.clone(),
            link: Link::Remote {
                target,
                foreign_token: None,
            },
            own: true,
        },
        f,
    )
}

async fn waiting(notifier: Option<Notifier>) -> (FakeNode, Arc<Semaphore>) {
    let (a, gate) = Fake::gated("A");
    a.gpu_wait.store(true, SeqCst);
    (
        FakeNode::with_notifier(a, 10, Some(70.0), notifier).await,
        gate,
    )
}

async fn start(entries: Vec<NodeEntry>) -> (RouterServer, JobId) {
    let cfg = RouterConfig {
        gpu_wait_max: Duration::ZERO,
        health_ttl: Duration::ZERO,
        ..quick()
    };
    let rs = router_server(entries, cfg).await;
    let r = upload(&rs.route, Some(PHONE), &[("async", "true")], b"memo").await;
    let job: Job = serde_json::from_slice(&r.body).unwrap();
    (rs, job.id)
}

async fn result(rs: &RouterServer, id: JobId) -> Job {
    let r = get(&rs.route, &job_result_path(&id, 4), Some(PHONE)).await;
    serde_json::from_slice(&r.body).unwrap()
}

async fn cancel(rs: &RouterServer, id: JobId) {
    let r = send(
        &rs.route,
        request("DELETE", &job_path(&id), Some(PHONE))
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.json()["state"], "cancelled");
}

async fn short_answer(entries: Vec<NodeEntry>) -> (RouterServer, JobId) {
    let cfg = RouterConfig {
        gpu_wait_max: Duration::ZERO,
        answer_timeout: Duration::from_millis(300),
        ..quick()
    };
    let rs = router_server(entries, cfg).await;
    let r = upload(&rs.route, Some(PHONE), &[("async", "true")], b"memo").await;
    (rs, serde_json::from_slice::<Job>(&r.body).unwrap().id)
}

#[tokio::test]
async fn an_uncertain_post_cancels_the_replacement_before_or_after_registration() {
    for stop in [
        Stop::BeforeSubmit,
        Stop::Accepted,
        Stop::Body,
        Stop::BadGateway,
    ] {
        let (a, _gate) = waiting(None).await;
        let (engine, _blocked) = Fake::gated("B");
        let b = FakeNode::start(engine, 11).await;
        let (entry, f) = front(&b, stop).await;
        let c = FakeNode::start(Fake::new("C"), 12).await;
        let (rs, id) = short_answer(vec![a.entry(), entry, c.entry()]).await;
        let done = result(&rs, id).await;
        assert_eq!(done.node, Some(c.device));
        assert_eq!(done.result.unwrap().job_id, Some(id));
        assert_eq!(f.deletes.load(SeqCst), 1);
        f.release.notify_one();
        if stop == Stop::BeforeSubmit {
            until("late POST answered", || f.late_status.load(SeqCst) != 0).await;
            assert_eq!(f.late_status.load(SeqCst), 409);
            assert!(b.engine.started().is_empty());
        } else {
            until("accepted copy cancelled", || {
                b.node.job(&id).unwrap().state == JobState::Cancelled
            })
            .await;
        }
    }
}

#[tokio::test]
async fn a_cancelled_409_skips_only_that_worker_for_this_job() {
    let a = FakeNode::start_measured(Fake::new("A"), 10, Some(70.0)).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let rs = router_server(vec![a.entry(), b.entry()], quick()).await;
    let id = JobId::new();
    let route = nurvoice_net::client::TcpRoute::parse(&format!("http://{}", a.addr), None).unwrap();
    let req = request("DELETE", &job_path(&id), Some(ROUTER_TOKEN))
        .body(http_body_util::Full::new(bytes::Bytes::new()))
        .unwrap();
    assert_eq!(send(&route, req).await.status, 404);
    let reply = upload_with(
        &rs.route,
        Some(PHONE),
        &[("response_format", "text")],
        b"memo",
        &[("Idempotency-Key", id.to_string())],
    )
    .await;
    assert_eq!(reply.text(), "B: memo\n");
    assert_eq!(b.node.job(&id).unwrap().state, JobState::Done);
    assert!(a.engine.started().is_empty());
    let next = upload(
        &rs.route,
        Some(PHONE),
        &[("response_format", "text")],
        b"next",
    )
    .await;
    assert_eq!(next.text(), "A: next\n");
}

#[tokio::test]
async fn a_cancelled_job_does_not_hide_the_delete_of_a_late_retry() {
    let (a, _gate) = waiting(None).await;
    let (engine, _blocked) = Fake::gated("B");
    let b = FakeNode::start(engine, 11).await;
    let (entry, f) = front(&b, Stop::BeforeRetry).await;
    let c = FakeNode::start(Fake::new("C"), 12).await;
    let rs = router_server(
        vec![a.entry(), entry, c.entry()],
        RouterConfig {
            gpu_wait_max: Duration::ZERO,
            health_ttl: Duration::ZERO,
            answer_timeout: Duration::from_millis(300),
            ..quick()
        },
    )
    .await;
    let id = JobId::new();
    let key = [("Idempotency-Key", id.to_string())];
    let submit = || upload_with(&rs.route, Some(PHONE), &[("async", "true")], b"memo", &key);
    assert_eq!(submit().await.status, 202);
    until("A handed off to B", || {
        a.node
            .job(&id)
            .is_ok_and(|j| j.state == JobState::Cancelled)
            && b.engine.started().len() == 1
    })
    .await;
    cancel(&rs, id).await;
    until("B cancelled too", || {
        b.node.job(&id).unwrap().state == JobState::Cancelled
    })
    .await;

    // B already has a cancelled entry when DELETE overtakes the second POST.
    assert_eq!(submit().await.status, 202);
    f.stopped().await;
    let done = result(&rs, id).await;
    assert_eq!(done.node, Some(c.device));
    assert_eq!(done.result.unwrap().job_id, Some(id));
    assert_eq!(f.deletes.load(SeqCst), 2);
    f.release.notify_one();
    until("delayed second POST answered", || {
        f.late_status.load(SeqCst) != 0
    })
    .await;
    assert_eq!(b.engine.started().len(), 1);
    assert_eq!(f.late_status.load(SeqCst), 409);
    assert_eq!(b.node.job(&id).unwrap().state, JobState::Cancelled);
    assert_eq!(c.engine.started().len(), 1);
}

#[tokio::test]
async fn a_stalled_response_body_also_times_out_on_the_first_post() {
    let (engine, _blocked) = Fake::gated("A");
    let a = FakeNode::start(engine, 10).await;
    let (entry, f) = front(&a, Stop::Body).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let (rs, id) = short_answer(vec![entry, b.entry()]).await;
    let done = result(&rs, id).await;
    assert_eq!(done.result.unwrap().text, "B: memo");
    assert_eq!(f.deletes.load(SeqCst), 1);
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Cancelled);
}

#[tokio::test]
async fn a_recovered_worker_can_return_once_after_hard_failure_without_ping_pong() {
    let (a, gate) = waiting(None).await;
    let (engine, _blocked) = Fake::gated("B");
    let b = FakeNode::start(engine, 11).await;
    let c = FakeNode::start(Fake::new("C"), 12).await;
    let (rs, id) = start(vec![a.entry(), b.entry(), c.entry()]).await;
    until("handoff to B", || {
        a.node
            .job(&id)
            .is_ok_and(|j| j.state == JobState::Cancelled)
    })
    .await;
    assert!(!a.node.health().waiting_for_gpu());
    b.kill();
    until("A gets the same job back", || a.engine.started().len() == 2).await;
    // The second admission can block again. This must not cause another
    // voluntary move, even though C is available and the deadline is zero.
    let snapshot = get(&rs.route, &job_result_path(&id, 1), Some(PHONE)).await;
    let snapshot: Job = serde_json::from_slice(&snapshot.body).unwrap();
    assert!(snapshot.gpu_wait_ms.is_some());
    gate.add_permits(1);
    let done = result(&rs, id).await;
    assert_eq!(done.result.unwrap().text, "A: memo");
    assert_eq!(a.engine.started().len(), 2);
    assert_eq!(b.engine.started().len(), 1);
    assert!(c.engine.started().is_empty());
}

#[tokio::test]
async fn a_client_fallback_must_be_available_and_worth_the_move() {
    use nurvoice_server::router::{FALLBACK_HEADER, FALLBACK_TOKEN_HEADER};
    for (busy, rate) in [(true, None), (false, Some(2.0)), (false, None)] {
        let (a, gate) = waiting(None).await;
        let (engine, release_b) = Fake::gated("fallback");
        engine.gpu_wait.store(busy, SeqCst);
        let b = FakeNode::start_measured(engine, 11, rate).await;
        if busy {
            let route =
                nurvoice_net::client::TcpRoute::parse(&format!("http://{}", b.addr), None).unwrap();
            upload(&route, Some(ROUTER_TOKEN), &[("async", "true")], b"other").await;
            until("fallback is waiting", || b.node.health().waiting_for_gpu()).await;
        }
        let (entry, f) = front(&b, Stop::Record).await;
        let Link::Remote { target, .. } = entry.link else {
            unreachable!()
        };
        let cfg = RouterConfig {
            allow_fallback: true,
            fallback_loopback: true,
            gpu_wait_max: Duration::ZERO,
            ..quick()
        };
        let rs = router_server(vec![a.entry()], cfg).await;
        let r = upload_with(
            &rs.route,
            Some(PHONE),
            &[("async", "true")],
            &vec![b'a'; 320_000],
            &[
                (FALLBACK_HEADER, target.urls[0].clone()),
                (FALLBACK_TOKEN_HEADER, ROUTER_TOKEN.into()),
            ],
        )
        .await;
        let id = serde_json::from_slice::<Job>(&r.body).unwrap().id;
        if !busy && rate.is_none() {
            release_b.add_permits(1);
            let done = result(&rs, id).await;
            assert_eq!(done.node, Some(b.device));
            assert_eq!(done.state, JobState::Done);
            assert_eq!(f.posts.load(SeqCst), 1);
            continue;
        }
        until("fallback checked twice", || f.probes.load(SeqCst) >= 2).await;
        assert_eq!(f.posts.load(SeqCst), 0);
        gate.add_permits(1);
        assert_eq!(result(&rs, id).await.node, Some(a.device));
        release_b.add_permits(1);
    }
}

#[tokio::test]
async fn short_deadlines_only_shorten_polls_after_a_gpu_signal() {
    let (a, gate) = waiting(None).await;
    let (entry, f) = front(&a, Stop::Record).await;
    let (rs, id) = start(vec![entry]).await;
    until("admission poll", || {
        f.polls
            .lock()
            .unwrap()
            .iter()
            .any(|q| q.ends_with("gpu=true"))
    })
    .await;
    let polls = f.polls.lock().unwrap().clone();
    assert_eq!(polls[0], format!("wait={MAX_WAIT_SECS}&gpu=false"));
    assert!(polls.iter().any(|q| q == "wait=1&gpu=true"));
    gate.add_permits(1);
    assert_eq!(result(&rs, id).await.state, JobState::Done);
}

#[tokio::test]
async fn no_second_try_on_a_refusing_worker_when_there_is_no_other_target() {
    let (a, gate) = waiting(None).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let (entry, f) = front(&b, Stop::Refuse).await;
    let (rs, id) = start(vec![a.entry(), entry]).await;
    until("first refusal", || f.posts.load(SeqCst) == 1).await;
    let still_waiting = get(&rs.route, &job_result_path(&id, 2), Some(PHONE)).await;
    assert_eq!(still_waiting.json()["state"], "running");
    assert_eq!(f.posts.load(SeqCst), 1);
    gate.add_permits(1);
    assert_eq!(result(&rs, id).await.node, Some(a.device));
}

#[tokio::test]
async fn cancel_during_probe_never_starts_an_upload() {
    let (a, _gate) = waiting(None).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let (entry, f) = front(&b, Stop::Probe).await;
    let (rs, id) = start(vec![a.entry(), entry]).await;
    f.stopped().await;
    cancel(&rs, id).await;
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Cancelled);
    f.release.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.posts.load(SeqCst), 0);
    assert!(b.engine.started().is_empty());
}

#[tokio::test]
async fn a_completed_source_during_probe_prevents_a_second_upload() {
    let (a, gate) = waiting(None).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let (entry, f) = front(&b, Stop::Probe).await;
    let (rs, id) = start(vec![a.entry(), entry]).await;
    f.stopped().await;
    gate.add_permits(1);
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Done);
    f.release.notify_one();
    assert_eq!(result(&rs, id).await.result.unwrap().text, "A: memo");
    assert_eq!(f.posts.load(SeqCst), 0);
}

#[tokio::test]
async fn cancel_or_a_source_result_during_post_cancels_the_accepted_copy() {
    for client_cancel in [false, true] {
        let (a, gate) = waiting(None).await;
        let (engine, _blocked) = Fake::gated("B");
        let b = FakeNode::start(engine, 11).await;
        let (entry, f) = front(&b, Stop::Accepted).await;
        let c = FakeNode::start(Fake::new("C"), 12).await;
        let (rs, id) = start(vec![a.entry(), entry, c.entry()]).await;
        f.stopped().await;
        if client_cancel {
            cancel(&rs, id).await;
            assert_eq!(result(&rs, id).await.state, JobState::Cancelled);
        } else {
            gate.add_permits(1);
            assert_eq!(result(&rs, id).await.result.unwrap().text, "A: memo");
        }
        until("B cancelled without waiting for its POST response", || {
            b.node.job(&id).unwrap().state == JobState::Cancelled
        })
        .await;
        f.release.notify_one();
        assert!(c.engine.started().is_empty());
    }
}

#[tokio::test]
async fn a_refusal_is_specific_to_one_target_and_one_job() {
    let (a, _gate) = waiting(None).await;
    let b = FakeNode::start(Fake::new("B"), 11).await;
    let (entry, f) = front(&b, Stop::Refuse).await;
    let c = FakeNode::start(Fake::new("C"), 12).await;
    let (rs, id) = start(vec![a.entry(), entry, c.entry()]).await;
    assert_eq!(result(&rs, id).await.result.unwrap().text, "C: memo");
    assert_eq!(f.posts.load(SeqCst), 1);
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Cancelled);
}

#[tokio::test]
async fn a_finished_delete_reply_wins_even_when_the_replacement_fails() {
    let (a, gate) = waiting(None).await;
    let (entry, f) = front(&a, Stop::Delete).await;
    let engine = Fake::new("B");
    engine.fail.store(true, SeqCst);
    let b = FakeNode::start(engine, 11).await;
    let (rs, id) = start(vec![entry, b.entry()]).await;
    f.stopped().await;
    gate.add_permits(1);
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Done);
    f.release.notify_one();
    let done = result(&rs, id).await;
    assert_eq!(done.node, Some(a.device));
    assert_eq!(done.result.unwrap().text, "A: memo");
}

async fn webhooks() -> (impl Fn(u8) -> Notifier, mpsc::UnboundedReceiver<JobEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", l.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |axum::Json(event): axum::Json<JobEvent>| async move {
            tx.send(event).unwrap();
            StatusCode::OK
        }),
    );
    tokio::spawn(nurvoice_net::server::serve_tcp(
        l,
        NetHandler::for_router(app),
    ));
    let notifier = move |id| {
        Notifier::new(
            NotifyConfig {
                webhooks: vec![Webhook {
                    url: url.clone(),
                    bearer: None,
                }],
                ..Default::default()
            },
            DeviceId::from_bytes([id; 16]),
        )
        .unwrap()
    };
    (notifier, rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_worker_notifies_even_if_the_router_runs_out_of_targets() {
    let (notifier, mut rx) = webhooks().await;
    let engine = Fake::new("A");
    engine.fail.store(true, SeqCst);
    let a = FakeNode::with_notifier(engine, 10, None, Some(notifier(10))).await;
    let (rs, id) = start(vec![a.entry()]).await;
    let done = result(&rs, id).await;
    assert_eq!(
        done.error.unwrap().code,
        nurvoice_proto::api::ErrorCode::NoNode
    );
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((event.job, event.state), (id, JobState::Failed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_finished_workers_notify_independently_with_the_same_job_id() {
    let (notifier, mut rx) = webhooks().await;
    let (a, gate) = waiting(Some(notifier(10))).await;
    let (entry, f) = front(&a, Stop::Delete).await;
    let b = FakeNode::with_notifier(Fake::new("B"), 11, None, Some(notifier(11))).await;
    let (rs, id) = start(vec![entry, b.entry()]).await;
    f.stopped().await;
    assert_eq!(b.node.wait(&id).await.unwrap().state, JobState::Done);
    gate.add_permits(1);
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Done);
    f.release.notify_one();
    let done = result(&rs, id).await;
    assert_eq!(done.node, Some(a.device));
    assert_eq!(done.id, id);
    assert_eq!(done.result.unwrap().job_id, Some(id));
    let mut nodes = Vec::new();
    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((event.job, event.state), (id, JobState::Done));
        nodes.push(event.node);
    }
    assert!(nodes.contains(&a.device) && nodes.contains(&b.device));
}
