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
    Refuse,
    Delete,
    Record,
}

struct Front {
    stop: Stop,
    probes: AtomicUsize,
    posts: AtomicUsize,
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
    if upload {
        f.posts.fetch_add(1, SeqCst);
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
    response
}

async fn front(node: &FakeNode, stop: Stop) -> (NodeEntry, Arc<Front>) {
    let f = Arc::new(Front {
        stop,
        probes: 0.into(),
        posts: 0.into(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_workers_finish_but_only_the_winners_notifier_fires() {
    let (tx, mut rx) = mpsc::unbounded_channel();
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
    let notifier = |id| {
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
    let (a, gate) = waiting(Some(notifier(10))).await;
    let (entry, f) = front(&a, Stop::Delete).await;
    let b = FakeNode::with_notifier(Fake::new("B"), 11, None, Some(notifier(11))).await;
    let (rs, id) = start(vec![entry, b.entry()]).await;
    f.stopped().await;
    assert_eq!(b.node.wait(&id).await.unwrap().state, JobState::Done);
    gate.add_permits(1);
    assert_eq!(a.node.wait(&id).await.unwrap().state, JobState::Done);
    f.release.notify_one();
    assert_eq!(result(&rs, id).await.node, Some(a.device));
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((event.job, event.node), (id, a.device));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err()
    );
}
