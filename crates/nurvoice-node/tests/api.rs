//! The node API over its router, with a fake engine: response formats,
//! tokens, idempotency, priorities, long poll, cancel, archive hook.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use common::*;
use nurvoice_node::{ArchiveHook, ArchiveItem, Audio, BoxFuture, Node, StaticTokens, Submission};
use nurvoice_proto::api::{
    ApiError, ErrorCode, Job, JobClass, JobId, JobState, TranscriptionRequest, TranscriptionVerbose,
};
use nurvoice_proto::sync::Uid;
use serde_json::json;

fn job(r: &Reply) -> Job {
    serde_json::from_slice(&r.body).unwrap()
}

async fn wait_until(mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "condition not reached"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn verbose_json_is_openai_shaped() {
    let n = node(Arc::new(Fake::default()));
    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(
            &[
                ("model", "whisper-1"),
                ("response_format", "verbose_json"),
                ("timestamp_granularities[]", "segment"),
                ("timestamp_granularities[]", "word"),
                ("unknown_field", "ignored"),
            ],
            b"hallo welt",
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let v = r.json();
    assert_eq!(v["task"], "transcribe");
    assert_eq!(v["language"], "de");
    assert_eq!(v["duration"], 1.5);
    assert_eq!(v["text"], "hallo welt");
    let seg = &v["segments"][0];
    for key in [
        "id",
        "seek",
        "start",
        "end",
        "text",
        "tokens",
        "temperature",
        "avg_logprob",
        "compression_ratio",
        "no_speech_prob",
    ] {
        assert!(seg.get(key).is_some(), "segment lacks {key}: {seg}");
    }
    assert!(seg.get("speaker").is_none());
    assert_eq!(v["words"][0]["word"], "hallo welt");
    assert!(JobId::parse(v["job_id"].as_str().unwrap()).is_ok());
    // what an OpenAI client parses, the proto type parses too
    let back: TranscriptionVerbose = serde_json::from_value(v).unwrap();
    assert_eq!(back.segments.len(), 1);

    // without word granularity there are no words
    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("response_format", "verbose_json")], b"zwei"),
    )
    .await;
    assert!(r.json().get("words").is_none());
}

#[tokio::test]
async fn other_response_formats() {
    let n = node(Arc::new(Fake::default()));
    let r = call(&n, From::Local, upload(&[], b"eins")).await;
    assert_eq!(r.json(), json!({"text": "eins"}));
    let r = call(
        &n,
        From::Local,
        upload(&[("response_format", "text")], b"eins"),
    )
    .await;
    assert_eq!(r.text(), "eins\n");
    assert!(
        r.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let r = call(
        &n,
        From::Local,
        upload(&[("response_format", "srt")], b"eins"),
    )
    .await;
    assert_eq!(r.text(), "1\n00:00:00,000 --> 00:00:01,500\neins\n\n");
    let r = call(
        &n,
        From::Local,
        upload(&[("response_format", "vtt")], b"eins"),
    )
    .await;
    assert!(
        r.text()
            .starts_with("WEBVTT\n\n00:00:00.000 --> 00:00:01.500\neins")
    );
    let r = call(
        &n,
        From::Local,
        upload(&[("response_format", "xml")], b"eins"),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["param"], "response_format");
}

#[tokio::test]
async fn bad_uploads() {
    let n = node(Arc::new(Fake::default()));
    // no file part
    let (ct, body) = multipart(&[("model", "x")], None);
    let req = Request::post("/v1/audio/transcriptions")
        .header("content-type", ct)
        .body(Body::from(body))
        .unwrap();
    let r = call(&n, From::Local, req).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["param"], "file");
    // not multipart at all
    let req = Request::post("/v1/audio/transcriptions")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let r = call(&n, From::Local, req).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "bad_request");
    // too large
    let mut cfg = config();
    cfg.max_upload_bytes = 1000;
    let small = Node::builder(cfg)
        .transcriber(Arc::new(Fake::default()))
        .build();
    let r = call(&small, From::Local, upload(&[], &[b'x'; 5000])).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.json()["error"]["code"], "payload_too_large");
    // unknown path and method
    let r = call(&n, From::Local, get("/v2/nothing")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json()["error"]["code"], "not_found");
    let r = call(
        &n,
        From::Local,
        Request::delete("/health").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn tokens_are_checked() {
    let n = node(Arc::new(Fake::default()));
    // network without token
    let r = call(&n, From::Net(None), upload(&[], b"x")).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let e = &r.json()["error"];
    assert_eq!(e["code"], "invalid_token");
    assert_eq!(e["type"], "authentication_error");
    // unknown token, also locally
    let r = call(&n, From::Net(Some("nope")), get("/v1/jobs")).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let mut req = get("/v1/jobs");
    req.headers_mut()
        .insert("authorization", "Bearer nope".parse().unwrap());
    assert_eq!(
        call(&n, From::Local, req).await.status,
        StatusCode::UNAUTHORIZED
    );
    // local without a token is fine
    assert_eq!(
        call(&n, From::Local, get("/v1/jobs")).await.status,
        StatusCode::OK
    );
    // ... unless switched off
    let mut cfg = config();
    cfg.local_without_token = false;
    let strict = Node::builder(cfg).tokens(tokens()).build();
    assert_eq!(
        call(&strict, From::Local, get("/v1/jobs")).await.status,
        StatusCode::UNAUTHORIZED
    );
    // a foreign token may transcribe but not sync
    let r = call(&n, From::Net(Some(FOREIGN)), upload(&[], b"x")).await;
    assert_eq!(r.status, StatusCode::OK);
    let sync = Request::post("/v1/sync").body(Body::from("{}")).unwrap();
    assert_eq!(
        call(&n, From::Net(Some(FOREIGN)), sync).await.status,
        StatusCode::FORBIDDEN
    );
}

/// A token store whose database fails.
struct BrokenStore;

impl nurvoice_node::TokenStore for BrokenStore {
    fn authenticate(&self, _token: &str) -> Option<nurvoice_node::ClientInfo> {
        None
    }

    fn lookup(&self, _token: &str) -> Result<Option<nurvoice_node::ClientInfo>, String> {
        Err("database is locked".into())
    }
}

#[tokio::test]
async fn a_token_store_that_fails_is_busy_not_a_revoked_token() {
    let n = Node::builder(config())
        .tokens(Arc::new(BrokenStore))
        .transcriber(Arc::new(Fake::default()))
        .build();
    // a phone takes 401 for "pair again"; this is only a passing failure
    let r = call(&n, From::Net(Some(OWN)), get("/v1/jobs")).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "busy");
    let r = call(&n, From::Net(Some(OWN)), get("/health")).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    // without a token there is nothing to look up
    let r = call(&n, From::Net(None), get("/health")).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn health_is_public_only_in_part() {
    let n = node(Arc::new(Fake::default()));
    let anon = call(&n, From::Net(None), get("/health")).await;
    assert_eq!(anon.status, StatusCode::OK);
    let v = anon.json();
    assert_eq!(v["protocol"], 1);
    assert_eq!(v["roles"], json!(["collection", "compute"]));
    assert!(v.get("device").is_none() && v.get("name").is_none());
    assert_eq!(v["version"], "", "no build number for a caller without a token");
    let bad = call(&n, From::Net(Some("stale")), get("/health"))
        .await
        .json();
    assert!(bad.get("device").is_none());
    let full = call(&n, From::Net(Some(FOREIGN)), get("/health"))
        .await
        .json();
    assert_eq!(full["device"], "07070707-0707-0707-0707-070707070707");
    assert_eq!(full["name"], "test-node");
    assert_eq!(full["queue_len"], 0);
    assert_eq!(full["dictation_active"], false);
    // without an engine the node does not claim the compute role
    let bare = Node::builder(config()).build();
    let v = call(&bare, From::Local, get("/health")).await.json();
    assert_eq!(v["roles"], json!(["collection"]));
    let r = call(&bare, From::Local, upload(&[], b"x")).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json()["error"]["code"], "model_unavailable");
}

#[tokio::test]
async fn same_job_id_is_the_same_job() {
    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    let id = JobId::new().to_string();
    let send = |audio: &'static [u8], token| {
        let mut req = upload(&[("async", "true")], audio);
        req.headers_mut()
            .insert("idempotency-key", id.parse().unwrap());
        call(&n, From::Net(Some(token)), req)
    };
    let first = send(b"aufnahme", OWN).await;
    assert_eq!(first.status, StatusCode::ACCEPTED);
    let j1 = job(&first);
    assert_eq!(j1.id.to_string(), id);
    assert_eq!(first.headers["location"], format!("/v1/jobs/{id}"));
    let again = send(b"aufnahme", OWN).await;
    assert_eq!(again.status, StatusCode::ACCEPTED);
    assert_eq!(job(&again).id, j1.id);
    // other content or another client under the same id
    let r = send(b"anderes", OWN).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["error"]["code"], "conflict");
    assert_eq!(
        send(b"aufnahme", FOREIGN).await.status,
        StatusCode::CONFLICT
    );
    // header and form field must agree
    let mut req = upload(&[("job_id", &JobId::new().to_string())], b"aufnahme");
    req.headers_mut()
        .insert("idempotency-key", id.parse().unwrap());
    assert_eq!(
        call(&n, From::Local, req).await.status,
        StatusCode::BAD_REQUEST
    );
    // the form field alone works the same way
    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("job_id", &id), ("async", "1")], b"aufnahme"),
    )
    .await;
    assert_eq!(job(&r).id, j1.id);

    gate.add_permits(1);
    let done = n.wait(&j1.id).await.unwrap();
    assert_eq!(done.state, JobState::Done);
    // a synchronous retry after the end returns the stored result
    let mut req = upload(&[], b"aufnahme");
    req.headers_mut()
        .insert("idempotency-key", id.parse().unwrap());
    let r = call(&n, From::Net(Some(OWN)), req).await;
    assert_eq!(r.json(), json!({"text": "aufnahme"}));
    assert_eq!(fake.started(), vec!["aufnahme"], "transcribed exactly once");
}

#[tokio::test]
async fn classes_run_in_order() {
    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    let submit = |audio: &'static [u8], token, prio: &'static str| {
        call(
            &n,
            From::Net(Some(token)),
            upload(&[("async", "true"), ("priority", prio)], audio),
        )
    };
    let first = job(&submit(b"first", OWN, "normal").await);
    wait_until(|| fake.started().len() == 1).await;
    let foreign = job(&submit(b"foreign", FOREIGN, "urgent").await);
    let background = job(&submit(b"background", OWN, "background").await);
    let own = job(&submit(b"own", OWN, "normal").await);
    let urgent = job(&submit(b"urgent", OWN, "urgent").await);
    assert_eq!(
        foreign.class,
        JobClass::Foreign,
        "a foreign token cannot raise itself"
    );
    assert_eq!(background.class, JobClass::Foreign);
    assert_eq!(own.class, JobClass::Own);
    assert_eq!(urgent.class, JobClass::Urgent);
    // positions: urgent, own, foreign, background
    let pos = |id: JobId| n.job(&id).unwrap().position.unwrap();
    assert_eq!(
        [
            pos(urgent.id),
            pos(own.id),
            pos(foreign.id),
            pos(background.id)
        ],
        [0, 1, 2, 3]
    );
    let h = n.health();
    assert_eq!(h.queue_len, 4);
    assert_eq!(h.running, Some(JobClass::Own));

    gate.add_permits(5);
    for j in [&first, &foreign, &background, &own, &urgent] {
        assert_eq!(n.wait(&j.id).await.unwrap().state, JobState::Done);
    }
    assert_eq!(
        fake.started(),
        vec!["first", "urgent", "own", "foreign", "background"]
    );
    // the foreign token sees only its own jobs
    let mine = call(&n, From::Net(Some(FOREIGN)), get("/v1/jobs"))
        .await
        .json();
    assert_eq!(mine.as_array().unwrap().len(), 1);
    assert_eq!(mine[0]["id"], foreign.id.to_string());
    let r = call(
        &n,
        From::Net(Some(FOREIGN)),
        get(&format!("/v1/jobs/{}", own.id)),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // the local user sees all
    let all = call(&n, From::Local, get("/v1/jobs")).await.json();
    assert_eq!(all.as_array().unwrap().len(), 5);
    let batches = fake.batches.lock().unwrap().clone();
    assert!(batches.iter().all(|b| *b == batches[0]));
    gate.add_permits(1);
    let later = job(&submit(b"later", OWN, "normal").await);
    n.wait(&later.id).await.unwrap();
    assert_ne!(fake.batches.lock().unwrap().last(), Some(&batches[0]));
}

#[tokio::test]
async fn dictation_goes_first_and_preempts_foreign_work() {
    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    let foreign = job(&call(
        &n,
        From::Net(Some(FOREIGN)),
        upload(&[("async", "true")], b"long foreign"),
    )
    .await);
    wait_until(|| fake.started().len() == 1).await;
    let own = job(&call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("async", "true")], b"own"),
    )
    .await);

    let (dictation, new) = n
        .submit(Submission::dictation(
            TranscriptionRequest::default(),
            Audio::new("diktat".into(), None, None),
        ))
        .unwrap();
    assert!(new);
    // the foreign job yields and waits again, at its old place behind own work
    wait_until(|| fake.started().len() == 2).await;
    assert_eq!(fake.started()[1], "diktat");
    assert!(n.health().dictation_active);
    let f = n.job(&foreign.id).unwrap();
    assert_eq!(f.state, JobState::Queued);
    assert_eq!(f.position, Some(1));

    gate.add_permits(1);
    let d = n.wait(&dictation.id).await.unwrap();
    assert_eq!(d.state, JobState::Done);
    assert_eq!(d.result.unwrap().text, "diktat");
    gate.add_permits(2);
    assert_eq!(n.wait(&foreign.id).await.unwrap().state, JobState::Done);
    assert_eq!(n.wait(&own.id).await.unwrap().state, JobState::Done);
    assert_eq!(
        fake.started(),
        vec!["long foreign", "diktat", "own", "long foreign"]
    );
}

#[tokio::test]
async fn external_dictation_holds_the_queue() {
    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    n.set_dictation_active(true);
    let j = job(&call(&n, From::Local, upload(&[("async", "true")], b"wartet")).await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(fake.started().is_empty());
    assert!(n.health().dictation_active);
    n.set_dictation_active(false);
    gate.add_permits(1);
    assert_eq!(n.wait(&j.id).await.unwrap().state, JobState::Done);
}

#[tokio::test]
async fn long_poll_waits_for_the_result() {
    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    let j = job(&call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("async", "true")], b"lang"),
    )
    .await);
    let path = format!("/v1/jobs/{}/result", j.id);

    // no wait: at once, with a hint when to ask again
    let r = call(&n, From::Net(Some(OWN)), get(&path)).await;
    let now = job(&r);
    assert!(!now.state.is_final());
    assert_eq!(now.retry_after_s, Some(5));
    assert_eq!(r.headers["retry-after"], "5");

    // the wait runs out: not final, ask again right away
    let t0 = Instant::now();
    let r = call(&n, From::Net(Some(OWN)), get(&format!("{path}?wait=1"))).await;
    assert!(t0.elapsed() >= Duration::from_millis(900));
    assert_eq!(job(&r).state, JobState::Running);
    assert_eq!(job(&r).retry_after_s, Some(0));
    assert_eq!(job(&r).gpu_wait_reason.as_deref(), Some("GPU busy: 72 % in the last 60 s"));

    assert!(job(&r).gpu_wait_ms.is_some());
    let health = call(&n, From::Net(Some(OWN)), get("/health")).await.json();
    let since = health["gpu_wait_since_ms"].as_u64().unwrap();
    assert!(since >= j.created_ms && since <= nurvoice_sync::now_ms());
    let shared = call(&n, From::Net(Some(FOREIGN)), get("/health")).await.json();
    assert_eq!(shared["gpu_waiting"], true);
    assert!(shared.get("gpu_wait_since_ms").is_none());
    let public = call(&n, From::Net(None), get("/health")).await.json();
    assert!(public.get("gpu_waiting").is_none());
    assert!(public.get("gpu_wait_since_ms").is_none());

    // the result arrives while the client waits
    let g = gate.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        g.add_permits(1);
    });
    let t0 = Instant::now();
    let r = call(&n, From::Net(Some(OWN)), get(&format!("{path}?wait=30"))).await;
    assert!(t0.elapsed() < Duration::from_secs(5));
    let done = job(&r);
    assert_eq!(done.state, JobState::Done);
    assert!(done.gpu_wait_reason.is_none());
    assert!(done.gpu_wait_ms.is_none());
    assert!(n.health().gpu_wait_since_ms.is_none());
    assert_eq!(done.result.unwrap().text, "lang");
    assert!(done.retry_after_s.is_none());
    assert!(r.headers.get("retry-after").is_none());
    // also on /v1/jobs/{id}; a huge wait is clamped, not refused
    let r = call(
        &n,
        From::Net(Some(OWN)),
        get(&format!("/v1/jobs/{}?wait=9999", j.id)),
    )
    .await;
    assert_eq!(job(&r).state, JobState::Done);
    let r = call(
        &n,
        From::Net(Some(OWN)),
        get(&format!("/v1/jobs/{}?wait=soon", j.id)),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&n, From::Net(Some(OWN)), get("/v1/jobs/not-a-uuid")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(start_paused = true)]
async fn an_early_delete_is_authenticated_owner_scoped_and_expires() {
    let fake = Arc::new(Fake::default());
    let n = node(fake.clone());
    let del = |id: JobId, token| {
        call(&n, From::Net(token), Request::delete(format!("/v1/jobs/{id}"))
            .body(Body::empty()).unwrap())
    };
    let post = |id: JobId, token| {
        call(&n, From::Net(Some(token)), upload(&[("job_id", &id.to_string())], b"memo"))
    };
    let other = JobId::new();
    assert_eq!(del(other, Some(FOREIGN)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(post(other, OWN).await.status, StatusCode::OK);
    let id = JobId::new();
    assert_eq!(del(id, None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(del(id, Some(FOREIGN)).await.status, StatusCode::NOT_FOUND);
    let rejected = post(id, FOREIGN).await;
    assert_eq!(rejected.status, StatusCode::CONFLICT);
    assert_eq!(rejected.json()["error"]["code"], "cancelled");
    assert_eq!(post(id, FOREIGN).await.status, StatusCode::CONFLICT);
    assert_eq!(fake.started().len(), 1);
    tokio::time::advance(Duration::from_secs(601)).await;
    assert_eq!(post(id, FOREIGN).await.status, StatusCode::OK);
    assert_eq!(fake.started().len(), 2);
}

#[tokio::test]
async fn a_late_delete_or_post_cannot_interfere_with_a_fresh_attempt() {
    use nurvoice_proto::{api::AttemptId, endpoints::ATTEMPT_HEADER};

    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    let id = JobId::new();
    let post = |attempt: AttemptId| {
        let mut req = upload(&[("job_id", &id.to_string()), ("async", "true")], b"memo");
        req.headers_mut().insert(ATTEMPT_HEADER, attempt.to_string().parse().unwrap());
        call(&n, From::Net(Some(OWN)), req)
    };
    let del = |attempt: AttemptId| {
        let req = Request::delete(format!("/v1/jobs/{id}"))
            .header(ATTEMPT_HEADER, attempt.to_string()).body(Body::empty()).unwrap();
        call(&n, From::Net(Some(OWN)), req)
    };
    let (first, late, current) = (AttemptId::new(), AttemptId::new(), AttemptId::new());
    assert_eq!(post(first).await.status, 202);
    wait_until(|| fake.started().len() == 1).await;
    assert_eq!(del(first).await.status, 200);
    assert_eq!(n.wait(&id).await.unwrap().state, JobState::Cancelled);
    assert_eq!(del(late).await.status, 200);
    assert_eq!(post(late).await.status, 409);
    assert_eq!(post(current).await.status, 202);
    wait_until(|| fake.started().len() == 2).await;
    assert_eq!(del(first).await.status, 404);
    assert_eq!(post(first).await.status, 409);
    assert_eq!(post(late).await.status, 409);
    gate.add_permits(1);
    assert_eq!(n.wait(&id).await.unwrap().state, JobState::Done);
    assert_eq!(fake.started().len(), 2);
}

#[tokio::test]
async fn cancel_queued_and_running() {
    let (fake, _gate) = Fake::gated();
    let n = node(fake.clone());
    let running = job(&call(&n, From::Net(Some(OWN)), upload(&[("async", "true")], b"a")).await);
    wait_until(|| fake.started().len() == 1).await;
    let queued = job(&call(&n, From::Net(Some(OWN)), upload(&[("async", "true")], b"b")).await);
    let del = |id: JobId, token| {
        call(
            &n,
            From::Net(Some(token)),
            Request::delete(format!("/v1/jobs/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(del(queued.id, FOREIGN).await.status, StatusCode::NOT_FOUND);
    let r = del(queued.id, OWN).await;
    assert_eq!(job(&r).state, JobState::Cancelled);
    del(running.id, OWN).await;
    let j = n.wait(&running.id).await.unwrap();
    assert_eq!(j.state, JobState::Cancelled);
    assert_eq!(j.error.unwrap().code, ErrorCode::Cancelled);
    // b never started
    assert_eq!(fake.started(), vec!["a"]);
}

#[tokio::test]
async fn sync_request_reports_a_cancelled_job() {
    let (fake, _gate) = Fake::gated();
    let n = node(fake.clone());
    let id = JobId::new();
    let n2 = n.clone();
    let waiter = tokio::spawn(async move {
        call(
            &n2,
            From::Local,
            upload(&[("job_id", &id.to_string())], b"x"),
        )
        .await
    });
    wait_until(|| fake.started().len() == 1).await;
    n.cancel(&id).unwrap();
    let r = waiter.await.unwrap();
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["error"]["code"], "cancelled");
}

#[tokio::test]
async fn full_queue_is_busy() {
    let (fake, _gate) = Fake::gated();
    let mut cfg = config();
    cfg.max_queued = 1;
    let n = Node::builder(cfg).transcriber(fake.clone()).build();
    let send = |a: &'static [u8]| call(&n, From::Local, upload(&[("async", "true")], a));
    assert_eq!(send(b"1").await.status, StatusCode::ACCEPTED);
    wait_until(|| fake.started().len() == 1).await;
    assert_eq!(send(b"2").await.status, StatusCode::ACCEPTED);
    let r = send(b"3").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.json()["error"]["code"], "busy");
    assert_eq!(r.headers["retry-after"], "5");
}

/// A foreign client holds only its share of the queue and of the node's
/// memory; the user's own devices are not held up by it.
#[tokio::test]
async fn a_foreign_client_gets_only_its_share() {
    let (fake, _gate) = Fake::gated();
    let mut cfg = config();
    cfg.foreign_active_jobs = 2;
    cfg.max_foreign_upload_bytes = 1000;
    let n = Node::builder(cfg)
        .tokens(tokens())
        .transcriber(fake.clone())
        .build();
    let send = |who: &'static str, a: &'static [u8]| {
        call(&n, From::Net(Some(who)), upload(&[("async", "true")], a))
    };
    // a larger file than a foreign client may send; an own device may
    static LARGE: [u8; 2000] = [b'a'; 2000];
    let r = send(FOREIGN, &LARGE).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.text());
    assert_eq!(send(OWN, &LARGE).await.status, StatusCode::ACCEPTED);
    wait_until(|| fake.started().len() == 1).await;

    assert_eq!(send(FOREIGN, b"1").await.status, StatusCode::ACCEPTED);
    assert_eq!(send(FOREIGN, b"2").await.status, StatusCode::ACCEPTED);
    let r = send(FOREIGN, b"3").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "busy");
    assert_eq!(r.headers["retry-after"], "5");
    assert_eq!(send(OWN, b"own").await.status, StatusCode::ACCEPTED);
}

/// When a pairing ends, its jobs go with it: whoever is paired under the
/// name next finds none of them, and a running one frees the engine.
#[tokio::test]
async fn only_own_devices_receive_stations_including_on_the_bridge() {
    let n = node(Arc::new(Fake::default()));
    for (token, visible) in [(FOREIGN, false), (OWN, true)] {
        let send = || call(&n, From::Net(Some(token)), upload(&[("async", "true")], b"sample"));
        let submitted = send().await;
        let id = job(&submitted).id;
        assert_eq!(submitted.json().get("timeline").is_some(), visible);
        // Even an in-process wait must not expose diagnostics of a foreign job.
        let waited = n.wait(&id).await.unwrap();
        assert_eq!(!waited.timeline.is_empty(), visible);
        let path = format!("/v1/jobs/{id}");
        for url in [path.clone(), format!("{path}/result")] {
            let response = call(&n, From::Net(Some(token)), get(&url)).await;
            assert_eq!(response.json().get("timeline").is_some(), visible);
        }
        let list = call(&n, From::Net(Some(token)), get("/v1/jobs")).await.json();
        assert_eq!(list[0].get("timeline").is_some(), visible);
        let replay = call(&n, From::Net(Some(token)), upload(&[("async", "true"), ("job_id", &id.to_string())], b"sample")).await;
        assert_eq!(replay.json().get("timeline").is_some(), visible);
    }
}

#[tokio::test]
async fn a_forgotten_client_leaves_no_jobs() {
    let (fake, _gate) = Fake::gated();
    let n = Node::builder(config())
        .tokens(tokens())
        .transcriber(fake.clone())
        .build();
    let send = |who: From, a: &'static [u8]| call(&n, who, upload(&[("async", "true")], a));
    let running = job(&send(From::Net(Some(FOREIGN)), b"running").await);
    wait_until(|| fake.started().len() == 1).await;
    let view = call(&n, From::Net(Some(FOREIGN)), get(&format!("/v1/jobs/{}", running.id))).await.json();
    assert!(view.get("gpu_wait_reason").is_none() && view.get("timeline").is_none());
    let queued = job(&send(From::Net(Some(FOREIGN)), b"queued").await);
    let other = job(&send(From::Net(Some(OWN)), b"other").await);

    n.forget_client("n8n");
    let mine = call(&n, From::Net(Some(FOREIGN)), get("/v1/jobs")).await.json();
    assert_eq!(mine, json!([]), "nothing of the earlier pairing is left");
    for id in [running.id, queued.id] {
        let r = call(&n, From::Net(Some(FOREIGN)), get(&format!("/v1/jobs/{id}"))).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
    }
    // the engine is free again: the next job in line starts
    wait_until(|| fake.started().len() == 2).await;
    assert_eq!(fake.started()[1], "other");
    assert_eq!(n.job(&other.id).unwrap().state, JobState::Running);
}

/// Source tag, archive flag, text and submitting client of a stored job.
type Stored = (Option<String>, bool, String, Option<String>);

#[derive(Default)]
struct Archive {
    stored: Mutex<Vec<Stored>>,
    uid: Uid,
}

impl ArchiveHook for Archive {
    fn store<'a>(&'a self, item: ArchiveItem<'a>) -> BoxFuture<'a, Result<Option<Uid>, ApiError>> {
        self.stored.lock().unwrap().push((
            item.job.source.clone(),
            item.job.request.archive,
            item.result.text.clone(),
            item.job.client.as_ref().map(|c| c.id.clone()),
        ));
        Box::pin(async move { Ok(Some(self.uid)) })
    }
}

const ARCHIVER: &str = "archiver-token";

#[tokio::test]
async fn archive_only_when_asked() {
    let archive = Arc::new(Archive {
        uid: Uid::new(),
        ..Default::default()
    });
    let archiver = nurvoice_node::ClientInfo {
        archive: true,
        ..nurvoice_node::ClientInfo::foreign("zapier")
    };
    let n = Node::builder(config())
        .tokens(Arc::new((*tokens()).clone().with(ARCHIVER, archiver)))
        .transcriber(Arc::new(Fake::default()))
        .archive(archive.clone())
        .build();
    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("response_format", "verbose_json")], b"weg"),
    )
    .await;
    assert!(r.json().get("recording").is_none());
    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(
            &[
                ("response_format", "verbose_json"),
                ("archive", "true"),
                ("source", "ios"),
            ],
            b"behalten",
        ),
    )
    .await;
    assert_eq!(r.json()["recording"], archive.uid.to_string());
    // a foreign client archives only when its token entry allows it
    let r = call(&n, From::Net(Some(FOREIGN)), upload(&[("archive", "true")], b"fremd")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"]["param"], "archive");
    // with permission its own id is the source; it cannot name another one
    let r = call(
        &n,
        From::Net(Some(ARCHIVER)),
        upload(&[("archive", "true"), ("source", "ios")], b"erlaubt"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    // also not without archiving: the job carries its id, not "ios"
    let r = call(
        &n,
        From::Net(Some(FOREIGN)),
        upload(&[("source", "ios"), ("response_format", "verbose_json"), ("async", "true")], b"x"),
    )
    .await;
    assert_eq!(r.json()["source"], "n8n");
    // nor add a transcript to one of the user's recordings, not even with
    // archive permission
    for token in [FOREIGN, ARCHIVER] {
        let r = call(
            &n,
            From::Net(Some(token)),
            upload(&[("recording", &archive.uid.to_string())], b"dazu"),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    assert_eq!(
        *archive.stored.lock().unwrap(),
        vec![
            (Some("ios".into()), true, "behalten".into(), Some("phone".into())),
            (Some("zapier".into()), true, "erlaubt".into(), Some("zapier".into())),
        ]
    );
}

#[tokio::test]
async fn a_direct_submission_is_restricted_like_an_upload() {
    let archive = Arc::new(Archive {
        uid: Uid::new(),
        ..Default::default()
    });
    let n = Node::builder(config())
        .tokens(tokens())
        .transcriber(Arc::new(Fake::default()))
        .archive(archive.clone())
        .build();
    let foreign = nurvoice_node::Caller::Client(nurvoice_node::ClientInfo::foreign("n8n"));
    let audio = || Audio::new(Bytes::from_static(b"direkt"), None, None);
    let req = |archive: bool, recording: Option<Uid>| TranscriptionRequest {
        archive,
        recording,
        source: Some("ios".into()),
        ..Default::default()
    };
    let e = n
        .submit(Submission::from_caller(&foreign, req(true, None), audio()))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Forbidden);
    let e = n
        .submit(Submission::from_caller(&foreign, req(false, Some(archive.uid)), audio()))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Forbidden);
    let (job, _) = n
        .submit(Submission::from_caller(&foreign, req(false, None), audio()))
        .unwrap();
    assert_eq!(job.source.as_deref(), Some("n8n"));
}

#[tokio::test]
async fn a_web_page_on_this_machine_needs_a_token() {
    use nurvoice_node::Peer;
    use tower::ServiceExt;
    let mut cfg = config();
    cfg.loopback_without_token = true;
    let open = Node::builder(cfg).tokens(tokens()).transcriber(Arc::new(Fake::default())).build();
    let strict = node(Arc::new(Fake::default()));
    let send = |n: &Node, headers: &[(&'static str, &str)]| {
        let mut req = upload(&[], b"hallo");
        req.extensions_mut().insert(Peer::tcp("127.0.0.1:50000".parse().unwrap()));
        for (k, v) in headers {
            req.headers_mut().insert(*k, v.parse().unwrap());
        }
        let n = n.clone();
        async move { n.router().oneshot(req).await.unwrap().status() }
    };
    // by default loopback TCP needs a token like the network
    assert_eq!(send(&strict, &[("host", "127.0.0.1:7472")]).await, StatusCode::UNAUTHORIZED);
    let bearer = format!("Bearer {OWN}");
    assert_eq!(send(&strict, &[("host", "127.0.0.1:7472"), ("authorization", &bearer)]).await, StatusCode::OK);
    // tokenless loopback only when configured, and then only for programs
    assert_eq!(send(&open, &[("host", "127.0.0.1:7472")]).await, StatusCode::OK);
    // DNS rebinding: the page's own host name on the loopback address
    assert_eq!(send(&open, &[("host", "evil.example:7472")]).await, StatusCode::FORBIDDEN);
    // a cross-site form
    assert_eq!(send(&open, &[("host", "127.0.0.1:7472"), ("origin", "https://evil.example")]).await, StatusCode::FORBIDDEN);
    assert_eq!(send(&open, &[("host", "localhost"), ("sec-fetch-site", "cross-site")]).await, StatusCode::FORBIDDEN);
    let mut req = Request::get("/v1/jobs").header("host", "evil.example").body(Body::empty()).unwrap();
    req.extensions_mut().insert(Peer::tcp("127.0.0.1:50000".parse().unwrap()));
    assert_ne!(open.router().oneshot(req).await.unwrap().status(), StatusCode::OK, "no job list for it either");
}

#[tokio::test]
async fn engine_errors_reach_the_client() {
    struct Broken;
    impl nurvoice_node::Transcriber for Broken {
        fn transcribe<'a>(
            &'a self,
            _job: &'a nurvoice_node::TranscribeJob,
            _c: nurvoice_node::CancelToken,
        ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
            Box::pin(async { Err(ApiError::new(ErrorCode::UnsupportedMedia, "cannot decode")) })
        }
    }
    let n = Node::builder(config())
        .tokens(Arc::new(StaticTokens::new()))
        .transcriber(Arc::new(Broken))
        .build();
    let r = call(&n, From::Local, upload(&[], b"kaputt")).await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(r.json()["error"]["message"], "cannot decode");
    let jobs: Vec<Job> =
        serde_json::from_slice(&call(&n, From::Local, get("/v1/jobs")).await.body).unwrap();
    assert_eq!(jobs[0].state, JobState::Failed);
    // DELETE can precede a second submission under a failed job's ID.
    let id = jobs[0].id;
    assert_eq!(n.cancel(&id).unwrap().state, JobState::Failed);
    let retry = call(&n, From::Local, upload(&[("job_id", &id.to_string())], b"kaputt")).await;
    assert_eq!(retry.status, StatusCode::CONFLICT);
    assert_eq!(retry.json()["error"]["code"], "cancelled");
}

#[tokio::test]
async fn own_clients_and_allowed_guests_register_their_push_targets() {
    use nurvoice_node::{Notifier, NotifyConfig, PushBook};
    use nurvoice_proto::connect::{PushHandle, PushTarget, PushTargets};
    let book = Arc::new(PushBook::in_memory());
    let notifier = Notifier::new(
        NotifyConfig {
            connect_url: Some("https://connect.example".into()),
            gateways: vec!["https://push.example/base/".into()],
            ..Default::default()
        },
        config().device,
    )
    .unwrap();
    // a guest: foreign, but its token entry lets it register push targets
    const GUEST: &str = "guest-token";
    let guest = nurvoice_node::ClientInfo {
        register_push: true,
        ..nurvoice_node::ClientInfo::foreign("guest")
    };
    let mut store = (*tokens()).clone();
    store.insert(GUEST, guest);
    let n = Node::builder(config())
        .tokens(Arc::new(store))
        .transcriber(Arc::new(Fake::default()))
        .notifier(notifier)
        .push_book(book.clone())
        .build();
    let connect = |gateway: Option<&str>| PushTargets {
        targets: vec![PushTarget::Connect { handle: PushHandle("abc".into()), gateway: gateway.map(Into::into) }],
    };
    let targets = connect(Some("https://connect.example"));
    let put = |body: &PushTargets| {
        Request::put("/v1/push")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    };
    assert_eq!(call(&n, From::Net(Some(OWN)), put(&targets)).await.status, StatusCode::NO_CONTENT);
    assert_eq!(book.get("phone"), targets.targets);
    assert_eq!(call(&n, From::Net(Some(FOREIGN)), put(&targets)).await.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&n, From::Net(None), put(&targets)).await.status, StatusCode::UNAUTHORIZED);
    assert!(book.get("n8n").is_empty());
    assert_eq!(call(&n, From::Net(Some(GUEST)), put(&targets)).await.status, StatusCode::NO_CONTENT);
    assert_eq!(book.get("guest"), targets.targets);
    // the same gateway rules as for an own device
    let r = call(&n, From::Net(Some(GUEST)), put(&connect(Some("https://evil.example")))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(book.get("guest"), targets.targets);
    // a listed gateway in another spelling is stored as the operator's URL
    let r = call(&n, From::Net(Some(OWN)), put(&connect(Some("https://PUSH.example/base")))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(book.get("phone"), connect(Some("https://push.example/base")).targets);
    // only https gateways by host name from the operator's list
    for bad in [
        "http://connect.example",
        "https://evil.example",
        "https://connect.example.evil.example",
        "https://connect.example@evil.example",
        "https://connect.example/other",
        "https://127.0.0.1",
        "https://[::1]:7473",
        "https://2130706433",
        "https://10.0.0.1/connect",
        "file:///etc/passwd",
    ] {
        let r = call(&n, From::Net(Some(OWN)), put(&connect(Some(bad)))).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(r.json()["error"]["param"], "gateway", "{bad}");
    }
    assert_eq!(book.get("phone"), connect(Some("https://push.example/base")).targets, "refused lists change nothing");
    assert_eq!(call(&n, From::Net(Some(OWN)), put(&connect(None))).await.status, StatusCode::NO_CONTENT);
    assert_eq!(call(&n, From::Net(Some(OWN)), put(&PushTargets::default())).await.status, StatusCode::NO_CONTENT);
    assert!(book.get("phone").is_empty(), "an empty list ends the pushes");
    // without a notifier no gateway is allowed
    let quiet = Node::builder(config()).tokens(tokens()).push_book(Arc::new(PushBook::in_memory())).build();
    assert_eq!(call(&quiet, From::Net(Some(OWN)), put(&targets)).await.status, StatusCode::BAD_REQUEST);
    // a node without a book does not serve the path
    let bare = node(Arc::new(Fake::default()));
    assert_eq!(call(&bare, From::Net(Some(OWN)), put(&targets)).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_retry_after_failure_or_cancel_runs_again() {
    use std::sync::atomic::{AtomicU32, Ordering};
    struct Flaky(AtomicU32);
    impl nurvoice_node::Transcriber for Flaky {
        fn transcribe<'a>(
            &'a self,
            job: &'a nurvoice_node::TranscribeJob,
            _c: nurvoice_node::CancelToken,
        ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
            let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
            let text = String::from_utf8_lossy(&job.audio.bytes).to_string();
            Box::pin(async move {
                if first {
                    Err(ApiError::new(ErrorCode::UnsupportedMedia, "first try breaks"))
                } else {
                    Ok(heard(&text))
                }
            })
        }
    }
    let flaky = Arc::new(Flaky(AtomicU32::new(0)));
    let n = Node::builder(config())
        .tokens(tokens())
        .transcriber(flaky.clone())
        .build();
    let id = JobId::new().to_string();
    let req = |audio: &'static [u8]| upload(&[("job_id", &id), ("async", "true")], audio);
    async fn send(n: &Node, req: Request<Body>) -> Reply {
        call(n, From::Net(Some(OWN)), req).await
    }
    let j = job(&send(&n, req(b"nochmal")).await);
    assert_eq!(n.wait(&j.id).await.unwrap().state, JobState::Failed);
    let again = send(&n, req(b"nochmal")).await;
    assert_eq!(again.status, StatusCode::ACCEPTED);
    assert_eq!(job(&again).id, j.id);
    let done = n.wait(&j.id).await.unwrap();
    assert_eq!(done.state, JobState::Done);
    use nurvoice_proto::timeline::Reason::*;
    assert_eq!(done.timeline.events().iter().map(|s| s.reason).collect::<Vec<_>>(),
        [Arrived, Queued, Failed, Retry, Arrived, Queued, Done, Delivered]);
    assert_eq!(done.result.unwrap().text, "nochmal");
    assert_eq!(flaky.0.load(Ordering::SeqCst), 2);
    // a done job still answers from its result
    assert_eq!(send(&n, req(b"nochmal")).await.status, StatusCode::ACCEPTED);
    assert_eq!(flaky.0.load(Ordering::SeqCst), 2);

    let (fake, gate) = Fake::gated();
    let n = node(fake.clone());
    let j = job(&send(&n, req(b"abbruch")).await);
    wait_until(|| fake.started().len() == 1).await;
    n.cancel(&j.id).unwrap();
    let cancelled = n.wait(&j.id).await.unwrap();
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert_eq!(cancelled.timeline.events().last().unwrap().reason, Cancelled);
    assert_eq!(send(&n, req(b"abbruch")).await.status, StatusCode::ACCEPTED);
    wait_until(|| fake.started().len() == 2).await;
    gate.add_permits(1);
    assert_eq!(n.wait(&j.id).await.unwrap().state, JobState::Done);
}
