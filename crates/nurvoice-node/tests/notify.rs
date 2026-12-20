//! Stage-1 notifications and the Connect wake, against a local receiver.
#![cfg(feature = "notify-http")]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use nurvoice_node::{
    Audio, ClientInfo, Node, Notifier, NotifyConfig, Ntfy, PushTarget, StaticTokens, Submission,
    Webhook,
};
use nurvoice_proto::api::{JobEvent, JobState, TranscriptionRequest};
use nurvoice_proto::connect::{PushHandle, WakeHandle};
use nurvoice_proto::sync::DeviceId;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

#[derive(Debug)]
struct Seen {
    path: String,
    headers: hyper::HeaderMap,
    body: Bytes,
}

/// An HTTP receiver: answers 404 below `/gone`, 200 elsewhere.
async fn receiver() -> (String, mpsc::UnboundedReceiver<Seen>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let tx = tx.clone();
                        async move {
                            let path = req.uri().path().to_string();
                            let headers = req.headers().clone();
                            let body = req.into_body().collect().await?.to_bytes();
                            let gone = path.starts_with("/gone");
                            let busy = path.starts_with("/busy");
                            let stray = path.starts_with("/stray");
                            tx.send(Seen {
                                path,
                                headers,
                                body,
                            })
                            .unwrap();
                            let (status, body) = if stray {
                                (404, "<html>not found</html>")
                            } else if busy {
                                (503, r#"{"error":{"message":"busy","code":"busy"}}"#)
                            } else if gone {
                                (
                                    404,
                                    r#"{"error":{"message":"unknown handle","type":"invalid_request_error","code":"not_found","param":"handle"}}"#,
                                )
                            } else {
                                (200, r#"{"delivered":true}"#)
                            };
                            Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .status(status)
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), svc)
                    .await;
            });
        }
    });
    (base, rx)
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("a notification arrives")
        .unwrap()
}

#[tokio::test]
async fn a_cancel_too_late_to_stop_the_engine_does_not_hide_its_result() {
    use nurvoice_node::{BoxFuture, CancelToken, TranscribeJob, Transcriber};
    use nurvoice_proto::api::{ApiError, Job, TranscriptionVerbose};

    struct Finished;
    impl Transcriber for Finished {
        fn transcribe<'a>(
            &'a self, _: &'a TranscribeJob, cancel: CancelToken,
        ) -> BoxFuture<'a, Result<TranscriptionVerbose, ApiError>> {
            Box::pin(async move {
                cancel.cancelled().await;
                Ok(heard("already done"))
            })
        }
    }
    let (base, mut rx) = receiver().await;
    let notifier = Notifier::new(NotifyConfig {
        webhooks: vec![Webhook { url: format!("{base}/hook"), bearer: None }],
        ..Default::default()
    }, config().device).unwrap();
    let n = Node::builder(config()).tokens(tokens())
        .transcriber(Arc::new(Finished)).notifier(notifier).build();
    let r = call(&n, From::Net(Some(FOREIGN)), upload(&[("async", "true")], b"memo")).await;
    let job: Job = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(n.cancel(&job.id).unwrap().state, JobState::Running);
    assert_eq!(n.wait(&job.id).await.unwrap().state, JobState::Done);
    assert_eq!(next(&mut rx).await.path, "/hook");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_token_cannot_suppress_an_operator_webhook() {
    use nurvoice_proto::endpoints::DEFER_NOTIFY;
    let (base, mut rx) = receiver().await;
    let notifier = Notifier::new(NotifyConfig {
        webhooks: vec![Webhook { url: format!("{base}/hook"), bearer: None }],
        ..Default::default()
    }, config().device).unwrap();
    let n = Node::builder(config()).tokens(tokens())
        .transcriber(Arc::new(Fake::default())).notifier(notifier).build();
    let mut request = upload(&[("async", "true")], b"memo");
    request.headers_mut().insert(DEFER_NOTIFY, "1".parse().unwrap());
    let reply = call(&n, From::Net(Some(FOREIGN)), request).await;
    assert_eq!(reply.status, 202);
    assert!(!reply.headers.contains_key(DEFER_NOTIFY));
    assert_eq!(next(&mut rx).await.path, "/hook");
    let mut request = upload(&[("async", "true")], b"copy");
    request.headers_mut().insert(DEFER_NOTIFY, "required".parse().unwrap());
    assert_eq!(call(&n, From::Net(Some(FOREIGN)), request).await.status, 409);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_end_reaches_webhook_ntfy_and_connect() {
    let (base, mut rx) = receiver().await;
    let cfg = NotifyConfig {
        webhooks: vec![Webhook {
            url: format!("{base}/hook"),
            bearer: Some("hook-secret".into()),
        }],
        ntfy: vec![Ntfy::new(format!("{base}/topic"))],
        connect_url: Some(format!("{base}/ok")),
        ..Default::default()
    };
    let gone = Arc::new(Mutex::new(Vec::new()));
    let g = gone.clone();
    let device = DeviceId::from_bytes([7; 16]);
    let notifier = Notifier::new(cfg, device)
        .unwrap()
        .on_target_gone(move |t| g.lock().unwrap().push(t.clone()));
    let phone = ClientInfo {
        push: vec![
            PushTarget::Connect {
                handle: PushHandle("HANDLE1".into()),
                gateway: None,
            },
            PushTarget::Connect {
                handle: PushHandle("HANDLE2".into()),
                gateway: Some(format!("{base}/gone")),
            },
        ],
        ..ClientInfo::own("phone")
    };
    let n = Node::builder(config())
        .tokens(Arc::new(StaticTokens::new().with(OWN, phone)))
        .transcriber(Arc::new(Fake::default()))
        .notifier(notifier)
        .build();

    // a dictation tells nobody
    let (d, _) = n
        .submit(Submission::dictation(
            TranscriptionRequest::default(),
            Audio::new("diktat".into(), None, None),
        ))
        .unwrap();
    n.wait(&d.id).await.unwrap();

    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("source", "ios")], b"fertig"),
    )
    .await;
    assert_eq!(r.status, 200);

    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(next(&mut rx).await);
    }
    seen.sort_by(|a, b| a.path.cmp(&b.path));
    let paths: Vec<&str> = seen.iter().map(|s| s.path.as_str()).collect();
    // HANDLE2 named a gateway the operator did not configure: no request
    assert_eq!(paths, vec!["/hook", "/ok/connect/v1/push/wake", "/topic"]);
    let hook = &seen[0];
    assert_eq!(hook.headers["authorization"], "Bearer hook-secret");
    let ev: JobEvent = serde_json::from_slice(&hook.body).unwrap();
    assert_eq!(ev.state, JobState::Done);
    assert_eq!(ev.source.as_deref(), Some("ios"));
    assert_eq!(ev.node, device);
    assert!(
        !String::from_utf8_lossy(&hook.body).contains("fertig"),
        "no transcript text"
    );

    let wake: WakeHandle = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(wake.handle, PushHandle("HANDLE1".into()));
    assert_eq!(wake.job, Some(ev.job));
    let raw: serde_json::Value = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(raw["kind"], "alert");
    assert_eq!(raw["key"], "transcript_ready");

    let topic = &seen[2];
    assert_eq!(&topic.body[..], b"Transcript ready");
    assert_eq!(topic.headers["title"], "NurVoice");

    // nothing else arrived (the dictation sent nothing, HANDLE2 was skipped)
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_err());
    assert!(gone.lock().unwrap().is_empty(), "a skipped target is not gone");
}

fn failed_event() -> JobEvent {
    JobEvent {
        job: nurvoice_proto::api::JobId::new(),
        state: JobState::Failed,
        source: None,
        recording: None,
        node: DeviceId::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_registered_while_the_job_runs_gets_its_end() {
    let (base, mut rx) = receiver().await;
    let notifier = Notifier::new(
        NotifyConfig {
            connect_url: Some(format!("{base}/ok")),
            ..Default::default()
        },
        DeviceId::from_bytes([7; 16]),
    )
    .unwrap();
    let book = Arc::new(nurvoice_node::PushBook::in_memory());
    let (engine, gate) = Fake::gated();
    let n = Node::builder(config())
        .tokens(tokens())
        .transcriber(engine)
        .notifier(notifier)
        .push_book(book.clone())
        .build();
    // uploaded before the phone told the node where to push
    let r = call(
        &n,
        From::Net(Some(OWN)),
        upload(&[("async", "true")], b"lang"),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.text());
    book.set(
        "phone",
        vec![PushTarget::Connect {
            handle: PushHandle("LATE".into()),
            gateway: None,
        }],
    )
    .unwrap();
    gate.add_permits(1);
    let seen = next(&mut rx).await;
    assert_eq!(seen.path, "/ok/connect/v1/push/wake");
    let wake: WakeHandle = serde_json::from_slice(&seen.body).unwrap();
    assert_eq!(wake.handle, PushHandle("LATE".into()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handle_the_gateway_forgot_is_gone() {
    let (base, mut rx) = receiver().await;
    let gone = Arc::new(Mutex::new(Vec::new()));
    let g = gone.clone();
    let n = Notifier::new(
        NotifyConfig {
            connect_url: Some(format!("{base}/gone")),
            ..Default::default()
        },
        DeviceId::new(),
    )
    .unwrap()
    .on_target_gone(move |t| g.lock().unwrap().push(t.clone()));
    let t = PushTarget::Connect {
        handle: PushHandle("HANDLE2".into()),
        gateway: None,
    };
    let d = n.send(&failed_event(), std::slice::from_ref(&t)).await;
    assert_eq!((d.sent, d.failed), (0, 0));
    assert_eq!(d.gone, vec![t.clone()]);
    assert_eq!(*gone.lock().unwrap(), vec![t]);
    assert_eq!(next(&mut rx).await.path, "/gone/connect/v1/push/wake");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_named_gateway_must_be_allowed_and_public() {
    let (base, mut rx) = receiver().await;
    let port = base.rsplit(':').next().unwrap().to_string();
    // a bare listener: any connection to it would show, TLS or not
    let trap = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_port = trap.local_addr().unwrap().port();
    let n = Notifier::new(
        NotifyConfig {
            connect_url: Some(format!("{base}/ok")),
            // the operator lists a name that resolves to this machine
            gateways: vec![format!("https://localhost:{trap_port}/")],
            ..Default::default()
        },
        DeviceId::new(),
    )
    .unwrap();
    let named = |g: &str| PushTarget::Connect {
        handle: PushHandle("H".into()),
        gateway: Some(g.to_string()),
    };
    let targets = [
        // the receiver itself, by address and over http
        named(&format!("{base}/ok")),
        named(&format!("https://127.0.0.1:{port}/ok")),
        named(&format!("https://[::1]:{port}")),
        named("https://169.254.169.254/latest"),
        named("https://evil.example"),
        // allowed by the list, but it resolves to loopback
        named(&format!("https://LOCALHOST:{trap_port}")),
    ];
    let d = n.send(&failed_event(), &targets).await;
    assert_eq!((d.sent, d.failed, d.gone.len()), (0, targets.len(), 0));
    let connected = tokio::time::timeout(Duration::from_millis(300), trap.accept()).await;
    assert!(connected.is_err(), "the resolver refused loopback before connecting");
    assert!(rx.try_recv().is_err(), "no request reached this machine");
    // without a gateway of its own the operator's connect_url is used
    let d = n
        .send(
            &failed_event(),
            &[PushTarget::Connect {
                handle: PushHandle("H".into()),
                gateway: None,
            }],
        )
        .await;
    assert_eq!(d.sent, 1);
    assert_eq!(next(&mut rx).await.path, "/ok/connect/v1/push/wake");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_reports_failures() {
    let (base, mut rx) = receiver().await;
    let n = Notifier::new(
        NotifyConfig {
            webhooks: vec![
                Webhook {
                    url: format!("{base}/gone/hook"),
                    bearer: None,
                },
                Webhook {
                    url: "http://127.0.0.1:1/closed".into(),
                    bearer: None,
                },
            ],
            ..Default::default()
        },
        DeviceId::new(),
    )
    .unwrap();
    let ev = failed_event();
    let d = n
        .send(
            &ev,
            &[PushTarget::Connect {
                handle: PushHandle("NOGATEWAY".into()),
                gateway: None,
            }],
        )
        .await;
    // 404 from a webhook is a failure, not a gone push target; no gateway
    // configured and a closed port fail too
    assert_eq!((d.sent, d.failed, d.gone.len()), (0, 3, 0));
    assert_eq!(next(&mut rx).await.path, "/gone/hook");
}

/// A gateway that is away or busy: the push target is marked for one more
/// try (the queue sends it again later), webhooks are not; sent again it
/// reaches the gateway without the webhooks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_gateway_gets_the_push_once_more() {
    let (base, mut rx) = receiver().await;
    let busy = Notifier::new(
        NotifyConfig {
            connect_url: Some(format!("{base}/busy")),
            webhooks: vec![Webhook {
                url: format!("{base}/busy/hook"),
                bearer: None,
            }],
            ..Default::default()
        },
        DeviceId::new(),
    )
    .unwrap();
    let t = PushTarget::Connect {
        handle: PushHandle("HANDLE3".into()),
        gateway: None,
    };
    let d = busy.send(&failed_event(), std::slice::from_ref(&t)).await;
    assert_eq!((d.sent, d.failed), (0, 2));
    assert!(d.error.as_deref().is_some_and(|e| e.contains("50")), "a short reason: {:?}", d.error);
    assert_eq!(d.retry, vec![t.clone()], "the push, not the webhook");
    let mut paths = vec![next(&mut rx).await.path, next(&mut rx).await.path];
    paths.sort();
    assert_eq!(paths, ["/busy/connect/v1/push/wake", "/busy/hook"]);

    let back = Notifier::new(
        NotifyConfig {
            connect_url: Some(format!("{base}/ok")),
            webhooks: vec![Webhook {
                url: format!("{base}/ok/hook"),
                bearer: None,
            }],
            ..Default::default()
        },
        DeviceId::new(),
    )
    .unwrap();
    let d = back.send_targets(&failed_event(), &[t]).await;
    assert_eq!((d.sent, d.failed), (1, 0));
    assert_eq!(next(&mut rx).await.path, "/ok/connect/v1/push/wake");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), rx.recv())
            .await
            .is_err(),
        "no webhook the second time"
    );
}

/// A 404 that is not the gateway's "unknown handle" (a wrong connect_url,
/// a proxy page) fails the push but keeps the target: the phone would
/// otherwise never be pushed again until it registers anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stray_404_keeps_the_push_target() {
    let (base, mut rx) = receiver().await;
    let n = Notifier::new(
        NotifyConfig {
            connect_url: Some(format!("{base}/stray")),
            ..Default::default()
        },
        DeviceId::new(),
    )
    .unwrap();
    let t = PushTarget::Connect {
        handle: PushHandle("HANDLE4".into()),
        gateway: None,
    };
    let d = n.send(&failed_event(), &[t]).await;
    assert_eq!((d.sent, d.failed, d.gone.len()), (0, 1, 0));
    assert_eq!(next(&mut rx).await.path, "/stray/connect/v1/push/wake");
}
