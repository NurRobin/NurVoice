//! Limits of one client (`ClientLimits`): jobs at once, upload size, audio
//! per day and the retention of its finished jobs. They hold for an own
//! client as for a foreign one, over HTTP and for a direct submission (the
//! way a bridge upload comes in).

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use bytes::Bytes;
use common::*;
use nurvoice_node::{
    Audio, BoxFuture, Caller, CancelToken, ClientInfo, ClientLimits, Node, StaticTokens,
    Submission, TranscribeJob, Transcriber,
};
use nurvoice_proto::api::{
    ApiError, ErrorCode, Job, JobClass, JobState, TranscriptionRequest, TranscriptionVerbose,
};

const ALEX: &str = "alex-token";
const SAM: &str = "sam-token";

fn guest(name: &str, limits: ClientLimits) -> ClientInfo {
    ClientInfo {
        limits,
        ..ClientInfo::own(name)
    }
}

/// Two limited guests next to the unlimited own phone of `common::tokens`.
fn guests(limits: ClientLimits) -> Arc<StaticTokens> {
    Arc::new(
        (*tokens())
            .clone()
            .with(ALEX, guest("alex", limits.clone()))
            .with(SAM, guest("sam", limits)),
    )
}

fn job(r: &Reply) -> Job {
    serde_json::from_slice(&r.body).unwrap()
}

async fn wait_until(mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(5), "condition not reached");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_limited_client_holds_only_its_share_of_the_queue() {
    let (fake, gate) = Fake::gated();
    let n = Node::builder(config())
        .tokens(guests(ClientLimits {
            max_active_jobs: Some(2),
            ..Default::default()
        }))
        .transcriber(fake.clone())
        .build();
    let send = |who: &'static str, a: &'static [u8]| {
        call(&n, From::Net(Some(who)), upload(&[("async", "true")], a))
    };
    assert_eq!(send(ALEX, b"a1").await.status, StatusCode::ACCEPTED);
    wait_until(|| fake.started().len() == 1).await;
    assert_eq!(send(ALEX, b"a2").await.status, StatusCode::ACCEPTED);
    let r = send(ALEX, b"a3").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "busy");
    assert_eq!(r.headers["retry-after"], "5");
    // the same upload again finds its job and needs no room
    let mine: Vec<Job> =
        serde_json::from_slice(&call(&n, From::Net(Some(ALEX)), get("/v1/jobs")).await.body).unwrap();
    let first = &mine[0];
    let mut replay = upload(&[("async", "true")], b"a1");
    replay
        .headers_mut()
        .insert("idempotency-key", first.id.to_string().parse().unwrap());
    let again = call(&n, From::Net(Some(ALEX)), replay).await;
    assert_eq!(again.status, StatusCode::ACCEPTED, "{}", again.text());

    // the other guest and the own phone are not held up
    assert_eq!(send(SAM, b"s1").await.status, StatusCode::ACCEPTED);
    assert_eq!(send(OWN, b"own").await.status, StatusCode::ACCEPTED);
    // one job done: there is room for the next
    gate.add_permits(1);
    wait_until(|| fake.started().len() == 2).await;
    assert_eq!(send(ALEX, b"a3").await.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_client_held_out_of_the_urgent_class_runs_as_own() {
    let n = Node::builder(config())
        .tokens(guests(ClientLimits {
            no_urgent: true,
            ..Default::default()
        }))
        .transcriber(Arc::new(Fake::default()))
        .build();
    let urgent = |who: &'static str| {
        call(&n, From::Net(Some(who)), upload(&[("async", "true"), ("priority", "urgent")], b"now"))
    };
    assert_eq!(job(&urgent(ALEX).await).class, JobClass::Own);
    assert_eq!(job(&urgent(OWN).await).class, JobClass::Urgent);
}

#[tokio::test]
async fn an_upload_beyond_the_clients_size_is_refused() {
    let n = Node::builder(config())
        .tokens(guests(ClientLimits {
            max_upload_bytes: Some(1000),
            ..Default::default()
        }))
        .transcriber(Arc::new(Fake::default()))
        .build();
    static LARGE: [u8; 2000] = [b'a'; 2000];
    let r = call(&n, From::Net(Some(ALEX)), upload(&[], &LARGE)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "payload_too_large");
    assert!(
        r.json()["error"]["message"].as_str().unwrap().contains("this client may send"),
        "{}",
        r.text()
    );
    assert_eq!(
        call(&n, From::Net(Some(ALEX)), upload(&[], b"small")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        call(&n, From::Net(Some(OWN)), upload(&[], &LARGE)).await.status,
        StatusCode::OK,
        "the limit is the guest's, not the node's"
    );
    // not over HTTP (a bridge upload): the same limit
    let direct = |bytes: &'static [u8]| {
        let caller = Caller::Client(guest(
            "alex",
            ClientLimits {
                max_upload_bytes: Some(1000),
                ..Default::default()
            },
        ));
        let audio = Audio::new(Bytes::from_static(bytes), None, None);
        n.submit(Submission::from_caller(&caller, TranscriptionRequest::default(), audio))
    };
    assert_eq!(direct(&LARGE).unwrap_err().code, ErrorCode::PayloadTooLarge);
    assert!(direct(b"small").is_ok());
}

/// The fake engine never says how long the audio is: each job counts with
/// the 1.5 s of its result, so the third one is the first beyond 3 s.
#[tokio::test]
async fn jobs_beyond_the_daily_audio_end_as_failed() {
    let n = Node::builder(config())
        .tokens(guests(ClientLimits {
            max_audio_secs_per_day: Some(3),
            ..Default::default()
        }))
        .transcriber(Arc::new(Fake::default()))
        .build();
    let send = |who: &'static str, fields: &'static [(&'static str, &'static str)]| {
        call(&n, From::Net(Some(who)), upload(fields, b"memo"))
    };
    assert_eq!(send(ALEX, &[]).await.status, StatusCode::OK);
    assert_eq!(send(ALEX, &[]).await.status, StatusCode::OK);

    // async, as the app sends it: taken, and failed with a message
    let r = send(ALEX, &[("async", "true")]).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text());
    let j = job(&r);
    assert_eq!(j.state, JobState::Failed);
    let e = j.error.unwrap();
    assert_eq!(e.code, ErrorCode::RateLimited);
    assert!(e.message.contains("daily audio limit"), "{}", e.message);
    assert!(e.retry_after_s.is_some_and(|s| s > 0 && s <= 24 * 3600));
    // synchronous, as an OpenAI client sends it: the job's error
    let r = send(ALEX, &[]).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "rate_limited");
    assert!(r.headers.contains_key("retry-after"));

    // the day is each client's own
    assert_eq!(send(SAM, &[]).await.status, StatusCode::OK);
    assert_eq!(send(OWN, &[]).await.status, StatusCode::OK);
    // a pairing that ends takes its count with it
    n.forget_client("alex");
    assert_eq!(send(ALEX, &[]).await.status, StatusCode::OK);
}

/// An engine that knows the length before it transcribes: one second per
/// byte of the upload.
struct Metered;

impl Transcriber for Metered {
    fn transcribe<'a>(
        &'a self,
        job: &'a TranscribeJob,
        _cancel: CancelToken,
    ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
        Box::pin(async move {
            let secs = job.audio.bytes.len() as f64;
            job.charge_audio(secs)?;
            if job.request.prompt.as_deref() == Some("break") {
                return Err(ApiError::new(ErrorCode::ModelUnavailable, "model crashed"));
            }
            Ok(TranscriptionVerbose {
                duration: secs,
                ..heard("ok")
            })
        })
    }
}

#[tokio::test]
async fn an_engine_that_knows_the_length_refuses_before_it_transcribes() {
    let n = Node::builder(config())
        .tokens(guests(ClientLimits {
            max_audio_secs_per_day: Some(10),
            ..Default::default()
        }))
        .transcriber(Arc::new(Metered))
        .build();
    let send = |fields: &'static [(&'static str, &'static str)], a: &'static [u8]| {
        call(&n, From::Net(Some(ALEX)), upload(fields, a))
    };
    assert_eq!(send(&[], b"123456").await.status, StatusCode::OK);
    // six of ten seconds are used: five more do not fit and count nothing
    let r = send(&[], b"12345").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "rate_limited");
    assert_eq!(send(&[], b"12").await.status, StatusCode::OK);
    // counted audio stays counted when the job fails afterwards: ending a
    // job late is no way around the limit
    let r = send(&[("prompt", "break")], b"12").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    // now the day is used up: the next job does not reach the engine
    let r = send(&[("async", "true")], b"1").await;
    let refused = job(&r);
    assert_eq!(refused.state, JobState::Failed);
    assert_eq!(refused.error.unwrap().code, ErrorCode::RateLimited);
}

/// Uploads that keep coming after the day is used up are answered, but
/// they take no place among the finished jobs the clients share, and only
/// a few of them are kept.
#[tokio::test]
async fn refused_jobs_cost_the_other_clients_nothing() {
    let mut cfg = config();
    cfg.keep_finished = 3;
    let n = Node::builder(cfg)
        .tokens(guests(ClientLimits {
            max_audio_secs_per_day: Some(1),
            ..Default::default()
        }))
        .transcriber(Arc::new(Fake::default()))
        .build();
    let send = |who: &'static str| {
        call(&n, From::Net(Some(who)), upload(&[("async", "true")], b"memo"))
    };
    let own = job(&send(OWN).await);
    n.wait(&own.id).await.unwrap();
    let first = job(&send(ALEX).await);
    n.wait(&first.id).await.unwrap();
    for _ in 0..10 {
        let r = send(ALEX).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text());
        assert_eq!(job(&r).state, JobState::Failed);
    }
    assert_eq!(n.job(&own.id).unwrap().state, JobState::Done, "not pushed out");
    let mine: Vec<Job> =
        serde_json::from_slice(&call(&n, From::Net(Some(ALEX)), get("/v1/jobs")).await.body).unwrap();
    let failed = mine.iter().filter(|j| j.state == JobState::Failed).count();
    assert_eq!((mine.len(), failed), (5, 4), "the done one and the last four refused");
}

#[tokio::test(start_paused = true)]
async fn finished_jobs_of_a_client_with_a_retention_are_forgotten() {
    let keep = Duration::from_secs(600);
    let n = Node::builder(config())
        .tokens(guests(ClientLimits {
            keep_finished: Some(keep),
            ..Default::default()
        }))
        .transcriber(Arc::new(Fake::default()))
        .build();
    let send = |who: &'static str| {
        call(&n, From::Net(Some(who)), upload(&[("async", "true")], b"spoken words"))
    };
    let guest_job = job(&send(ALEX).await);
    let own_job = job(&send(OWN).await);
    let done = n.wait(&guest_job.id).await.unwrap();
    assert_eq!(done.result.unwrap().text, "spoken words");
    n.wait(&own_job.id).await.unwrap();

    tokio::time::sleep(keep - Duration::from_secs(1)).await;
    let path = format!("/v1/jobs/{}", guest_job.id);
    assert_eq!(call(&n, From::Net(Some(ALEX)), get(&path)).await.status, StatusCode::OK);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let gone = call(&n, From::Net(Some(ALEX)), get(&path)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text());
    assert!(n.job(&guest_job.id).is_err(), "not kept for the local user either");
    // a client without a retention keeps its jobs as before
    assert_eq!(n.job(&own_job.id).unwrap().state, JobState::Done);

    // the same job id again is a new job, and its timer is its own
    let again = call(
        &n,
        From::Net(Some(ALEX)),
        upload(&[("async", "true"), ("job_id", &guest_job.id.to_string())], b"spoken words"),
    )
    .await;
    assert_eq!(again.status, StatusCode::ACCEPTED, "{}", again.text());
    n.wait(&guest_job.id).await.unwrap();
    tokio::time::sleep(keep / 2).await;
    assert_eq!(n.job(&guest_job.id).unwrap().state, JobState::Done);
}
