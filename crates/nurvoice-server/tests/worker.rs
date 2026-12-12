//! The worker role against the protocol stub of nurvoice-asr: decoding,
//! the child conversation, cancelling, unloading after idle time.
#![cfg(feature = "worker")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use http_body_util::Full;
use nurvoice_net::client::TcpRoute;
use nurvoice_node::{Node, NodeConfig, Transcriber};
use nurvoice_proto::api::{Job, JobState, Roles};
use nurvoice_proto::sync::DeviceId;
use nurvoice_server::worker::{AsrWorker, WorkerConfig};
use tokio::net::TcpListener;

fn wav(seconds: f32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
    for i in 0..(seconds * 16_000.0) as usize {
        w.write_sample(((i as f32 * 0.03).sin() * 3000.0) as i16)
            .unwrap();
    }
    w.finalize().unwrap();
    out.into_inner()
}

async fn worker_node(
    unload_after: Duration,
) -> (
    Node,
    Arc<AsrWorker>,
    TcpRoute,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let w = Arc::new(AsrWorker::new(WorkerConfig {
        asr_exe: env!("CARGO_BIN_EXE_server-asr-stub").into(),
        model: "/nowhere/model.bin".into(),
        engine: None,
        gpu: false,
        gpu_wait: Default::default(),
        gpu_min_free_vram_mb: 2560,
        model_name: "stub".into(),
        unload_after,
        ffmpeg: None,
        beam_size: 1,
        threads: 0,
        vad_model: None,
        language: None,
    }));
    let mut cfg = NodeConfig::new(DeviceId::from_bytes([4; 16]), "worker", Roles::COMPUTE);
    cfg.concurrency = 1;
    // the tests talk to the worker over loopback TCP without a token
    cfg.loopback_without_token = true;
    let node = Node::builder(cfg).transcriber(w.clone()).build();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let server = tokio::spawn(nurvoice_net::server::serve_tcp(l, node.net_handler()));
    (
        node,
        w,
        TcpRoute::parse(&format!("http://{addr}"), None).unwrap(),
        server,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribes_through_the_child_and_unloads_when_idle() {
    let (_node, w, route, server) = worker_node(Duration::from_millis(300)).await;
    assert!(!w.status().model.unwrap().loaded);
    let r = upload(&route, None, &[("response_format", "text")], &wav(1.0)).await;
    assert_eq!(
        (r.status.as_u16(), r.text().as_str()),
        (200, "stub: 16000 samples\n")
    );
    let r = upload(
        &route,
        None,
        &[("response_format", "verbose_json")],
        &wav(0.5),
    )
    .await;
    let v = r.json();
    assert_eq!(v["text"], "stub: 8000 samples");
    assert_eq!(v["duration"], 0.5);
    assert_eq!(v["model"], "stub");
    assert_eq!(v["segments"][0]["end"], 0.5);
    let m = w.status().model.unwrap();
    assert!(m.loaded);
    assert_eq!(m.backend.as_deref(), Some("cpu"));
    until("the model is unloaded", || {
        !w.status().model.unwrap().loaded
    })
    .await;
    // and comes back for the next job
    let r = upload(&route, None, &[("response_format", "text")], &wav(0.25)).await;
    assert_eq!(r.text(), "stub: 4000 samples\n");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_job_aborts_the_child_and_the_next_one_runs() {
    let (node, _w, route, server) = worker_node(Duration::from_secs(60)).await;
    let r = upload(
        &route,
        None,
        &[("async", "true"), ("prompt", "hold")],
        &wav(0.2),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.text());
    let job: Job = serde_json::from_slice(&r.body).unwrap();
    until("the job runs", || {
        node.job(&job.id)
            .is_ok_and(|j| j.state == JobState::Running)
    })
    .await;
    let r = send(
        &route,
        request("DELETE", &format!("/v1/jobs/{}", job.id), None)
            .body(Full::new(Bytes::new()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text());
    until("the job is cancelled", || {
        node.job(&job.id)
            .is_ok_and(|j| j.state == JobState::Cancelled)
    })
    .await;
    let r = upload(&route, None, &[("response_format", "text")], &wav(0.1)).await;
    assert_eq!(r.text(), "stub: 1600 samples\n");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_formats_without_ffmpeg_are_refused() {
    let (_node, _w, route, server) = worker_node(Duration::from_secs(60)).await;
    let r = upload(&route, None, &[], b"\x00\x00\x00\x20ftypM4A not really").await;
    assert_eq!(r.status, 415, "{}", r.text());
    assert_eq!(r.json()["error"]["code"], "unsupported_media");
    server.abort();
}
