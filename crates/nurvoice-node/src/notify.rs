//! Telling someone that a job ended (notification stages 1 and 2).
//!
//! - Webhooks get the [`JobEvent`] as JSON, ntfy topics a short text; both
//!   without transcript text.
//! - Push targets of the submitting client: a NurVoice Connect handle
//!   (the gateway sends a content-free push) or, with the `apns` feature and
//!   an own `.p8` key, an APNs device token directly.
//!
//! Sending happens once per finished job on a blocking thread (webhooks,
//! ntfy, Connect) or a task (APNs); nothing stays open in between.

use std::sync::Arc;
use std::time::Duration;

use nurvoice_proto::api::{Job, JobClass, JobEvent, JobState};
use nurvoice_proto::sync::DeviceId;

use crate::auth::ClientInfo;

pub use nurvoice_proto::connect::PushTarget;

/// A URL that gets every [`JobEvent`] as `POST` JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Webhook {
    pub url: String,
    /// Sent as `Authorization: Bearer`, if set.
    pub bearer: Option<String>,
}

/// An ntfy topic (`https://ntfy.sh/<topic>` or a self-hosted one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ntfy {
    /// Full topic URL.
    pub url: String,
    /// Access token of a protected topic.
    pub token: Option<String>,
    pub title: String,
    pub done: String,
    pub failed: String,
}

impl Ntfy {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            token: None,
            title: "NurVoice".into(),
            done: "Transcript ready".into(),
            failed: "Transcription failed".into(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct NotifyConfig {
    pub webhooks: Vec<Webhook>,
    pub ntfy: Vec<Ntfy>,
    /// Default NurVoice Connect gateway (there is no built-in one yet);
    /// used for [`PushTarget::Connect`] without own gateway.
    pub connect_url: Option<String>,
    /// Further gateways a client may name for its handle, next to
    /// `connect_url`. A client's gateway must be one of these (https, by
    /// host name, resolving only to public addresses); the node never
    /// posts to a URL a client made up.
    pub gateways: Vec<String>,
    /// Stage 2: APNs directly with the key of an own app build.
    #[cfg(feature = "apns")]
    pub apns: Option<crate::apns::ApnsConfig>,
    /// Per request; default 10 s.
    pub timeout: Option<Duration>,
}

/// What happened to one job event; for logs and tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Delivery {
    pub sent: usize,
    pub failed: usize,
    /// Push targets the gateway or APNs no longer knows; already passed to
    /// the [`Notifier::on_target_gone`] callback.
    pub gone: Vec<PushTarget>,
    /// Push targets whose gateway was unreachable or busy (no answer, 429,
    /// 5xx): worth one more try a little later.
    pub retry: Vec<PushTarget>,
    /// Why the last failed one failed, short, for display.
    pub error: Option<String>,
}

/// How long a push that found its gateway unreachable or busy waits for
/// its one more try.
pub const PUSH_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

type GoneFn = dyn Fn(&PushTarget) + Send + Sync;
type DeliveryFn = dyn Fn(&Delivery) + Send + Sync;

pub struct Notifier {
    cfg: NotifyConfig,
    device: DeviceId,
    identity: Option<Arc<dyn crate::config::Identity>>,
    gone: Option<Arc<GoneFn>>,
    delivered: Option<Arc<DeliveryFn>>,
    /// What clients registered with `PUT /v1/push`, read when a job ends.
    book: Option<Arc<crate::push::PushBook>>,
    #[cfg(feature = "notify-http")]
    http: ureq::Agent,
    #[cfg(feature = "notify-http")]
    gateway_http: ureq::Agent,
    #[cfg(feature = "apns")]
    apns: Option<crate::apns::ApnsClient>,
}

impl std::fmt::Debug for Notifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notifier")
            .field("webhooks", &self.cfg.webhooks.len())
            .field("ntfy", &self.cfg.ntfy.len())
            .finish_non_exhaustive()
    }
}

impl Notifier {
    pub fn new(cfg: NotifyConfig, device: DeviceId) -> std::io::Result<Self> {
        #[cfg(feature = "apns")]
        let apns = match &cfg.apns {
            Some(a) => Some(crate::apns::ApnsClient::new(a.clone())?),
            None => None,
        };
        #[cfg(feature = "notify-http")]
        let http = {
            use ureq::tls::{RootCerts, TlsConfig};
            ureq::Agent::config_builder()
                .timeout_global(Some(cfg.timeout.unwrap_or(Duration::from_secs(10))))
                .max_redirects(0)
                .http_status_as_error(false)
                .user_agent(concat!("nurvoice-node/", env!("CARGO_PKG_VERSION")))
                .tls_config(
                    TlsConfig::builder()
                        .root_certs(RootCerts::PlatformVerifier)
                        .build(),
                )
                .build()
                .new_agent()
        };
        // a client-named gateway: no proxy, and only public addresses, the
        // very ones that were checked
        #[cfg(feature = "notify-http")]
        let gateway_http = {
            use ureq::tls::{RootCerts, TlsConfig};
            let config = ureq::Agent::config_builder()
                .timeout_global(Some(cfg.timeout.unwrap_or(Duration::from_secs(10))))
                .max_redirects(0)
                .http_status_as_error(false)
                .https_only(true)
                .proxy(None)
                .user_agent(concat!("nurvoice-node/", env!("CARGO_PKG_VERSION")))
                .tls_config(
                    TlsConfig::builder()
                        .root_certs(RootCerts::PlatformVerifier)
                        .build(),
                )
                .build();
            ureq::Agent::with_parts(
                config,
                ureq::unversioned::transport::DefaultConnector::default(),
                PublicOnly,
            )
        };
        Ok(Self {
            cfg,
            device,
            identity: None,
            gone: None,
            delivered: None,
            book: None,
            #[cfg(feature = "notify-http")]
            http,
            #[cfg(feature = "notify-http")]
            gateway_http,
            #[cfg(feature = "apns")]
            apns,
        })
    }

    /// The gateways a client may name: `connect_url` and `gateways`.
    pub fn gateways(&self) -> impl Iterator<Item = &str> {
        self.cfg.connect_url.iter().chain(&self.cfg.gateways).map(String::as_str)
    }

    /// Reads the node's id from `identity` from now on (the builder does
    /// this for the node's notifier).
    pub(crate) fn with_identity(mut self, identity: Arc<dyn crate::config::Identity>) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Reads the push targets of clients from `book` when their jobs end
    /// (the builder does this for the node's notifier).
    pub(crate) fn with_book(mut self, book: Option<Arc<crate::push::PushBook>>) -> Self {
        self.book = book;
        self
    }

    /// Where a job of `client` that ends now is pushed: the targets its
    /// token entry names, else what it registered by now. Read at the end,
    /// not at the upload: a phone that registers (or changes) its target
    /// while a job runs hears of that job.
    fn targets_of(&self, client: &ClientInfo) -> Vec<PushTarget> {
        if !client.push.is_empty() {
            return client.push.clone();
        }
        self.book.as_ref().map(|b| b.get(&client.id)).unwrap_or_default()
    }

    fn device(&self) -> DeviceId {
        self.identity.as_ref().map_or(self.device, |i| i.device())
    }

    /// Called with each push target that turned out to be gone (unknown
    /// handle, unregistered token), so the owner can forget it.
    pub fn on_target_gone(mut self, f: impl Fn(&PushTarget) + Send + Sync + 'static) -> Self {
        self.gone = Some(Arc::new(f));
        self
    }

    /// Called with the outcome of every job notification that went out
    /// (its one more try included), from the task that sent it; must not
    /// block.
    pub fn on_delivery(mut self, f: impl Fn(&Delivery) + Send + Sync + 'static) -> Self {
        self.delivered = Some(Arc::new(f));
        self
    }

    fn delivered(&self, d: &Delivery) {
        if let Some(f) = &self.delivered {
            f(d);
        }
    }

    pub(crate) fn has_destinations(&self, client: Option<&ClientInfo>) -> bool {
        !self.cfg.webhooks.is_empty() || !self.cfg.ntfy.is_empty()
            || client.is_some_and(|c| c.may_register_push() || !self.targets_of(c).is_empty())
    }

    /// Fire and forget, from the queue. Dictations and cancelled jobs send
    /// nothing.
    pub(crate) fn job_finished(self: &Arc<Self>, job: &Job, client: Option<&ClientInfo>) {
        if job.class == JobClass::Dictation
            || !matches!(job.state, JobState::Done | JobState::Failed)
        {
            return;
        }
        let event = JobEvent {
            job: job.id,
            state: job.state,
            source: job.source.clone(),
            recording: job.recording,
            node: self.device(),
        };
        let targets = client.map(|c| self.targets_of(c)).unwrap_or_default();
        if self.cfg.webhooks.is_empty() && self.cfg.ntfy.is_empty() && targets.is_empty() {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let d = me.send(&event, &targets).await;
            me.delivered(&d);
            if d.failed > 0 {
                log::warn!(
                    "job {}: {} of {} notifications failed",
                    event.job,
                    d.failed,
                    d.sent + d.failed
                );
            }
            // the phone hears of its result only through this push: once
            // more for a gateway that was away or busy (webhooks not again)
            if !d.retry.is_empty() {
                tokio::time::sleep(PUSH_RETRY_AFTER).await;
                let again = me.send_targets(&event, &d.retry).await;
                me.delivered(&again);
                if again.failed > 0 {
                    log::warn!("job {}: push failed again", event.job);
                }
            }
        });
    }

    /// Sends one event to every webhook and ntfy topic and to `targets`.
    pub async fn send(&self, event: &JobEvent, targets: &[PushTarget]) -> Delivery {
        self.deliver(event, targets, true).await
    }

    /// Sends one event to `targets` only, not to the webhooks and ntfy
    /// topics (a push sent once more).
    pub async fn send_targets(&self, event: &JobEvent, targets: &[PushTarget]) -> Delivery {
        self.deliver(event, targets, false).await
    }

    async fn deliver(&self, event: &JobEvent, targets: &[PushTarget], hooks: bool) -> Delivery {
        let mut d = Delivery::default();
        let mut gone = Vec::new();
        self.send_http(event, targets, hooks, &mut d, &mut gone).await;
        #[cfg(feature = "apns")]
        for t in targets {
            if let PushTarget::Apns { token, sandbox } = t {
                let Some(apns) = &self.apns else {
                    log::warn!("APNs target without a configured APNs key");
                    d.failed += 1;
                    d.error = Some("no APNs key".into());
                    continue;
                };
                match apns
                    .send(token, *sandbox, &wake_kind(event.state), Some(event.job))
                    .await
                {
                    Ok(()) => d.sent += 1,
                    Err(crate::apns::ApnsError::Gone) => gone.push(t.clone()),
                    Err(e) => {
                        log::warn!("APNs: {e}");
                        d.failed += 1;
                        d.error = Some(format!("APNs: {e}"));
                    }
                }
            }
        }
        if let Some(f) = &self.gone {
            gone.iter().for_each(|t| f(t));
        }
        d.gone = gone;
        d
    }

    #[cfg(feature = "notify-http")]
    async fn send_http(
        &self,
        event: &JobEvent,
        targets: &[PushTarget],
        hooks: bool,
        d: &mut Delivery,
        gone: &mut Vec<PushTarget>,
    ) {
        use nurvoice_proto::connect::WakeHandle;
        use nurvoice_proto::endpoints::CONNECT_PUSH_WAKE;

        let mut jobs: Vec<(Option<PushTarget>, Post)> = Vec::new();
        let mut gateway_jobs: Vec<(Option<PushTarget>, Post)> = Vec::new();
        let json = serde_json::to_vec(event).expect("JobEvent serializes");
        let (webhooks, ntfy) = if hooks {
            (&self.cfg.webhooks[..], &self.cfg.ntfy[..])
        } else {
            (&[][..], &[][..])
        };
        for w in webhooks {
            let mut headers = vec![("Content-Type", "application/json".to_string())];
            if let Some(b) = &w.bearer {
                headers.push(("Authorization", format!("Bearer {b}")));
            }
            jobs.push((
                None,
                Post {
                    url: w.url.clone(),
                    headers,
                    body: json.clone(),
                },
            ));
        }
        for n in ntfy {
            let (msg, tags) = match event.state {
                JobState::Done => (&n.done, "white_check_mark"),
                _ => (&n.failed, "warning"),
            };
            let mut headers = vec![
                ("Title", n.title.clone()),
                ("Tags", tags.to_string()),
                ("Content-Type", "text/plain; charset=utf-8".to_string()),
            ];
            if let Some(t) = &n.token {
                headers.push(("Authorization", format!("Bearer {t}")));
            }
            jobs.push((
                None,
                Post {
                    url: n.url.clone(),
                    headers,
                    body: msg.clone().into_bytes(),
                },
            ));
        }
        for t in targets {
            if let PushTarget::Connect { handle, gateway } = t {
                // a gateway the client named is posted to only when the
                // operator allows it (the book may hold older entries)
                let named = match gateway {
                    Some(g) => match crate::push::allowed_gateway(g, self.gateways()) {
                        Ok(url) => Some(url),
                        Err(e) => {
                            log::warn!("Connect push target skipped: {e}");
                            d.failed += 1;
                            d.error = Some(e.to_string());
                            continue;
                        }
                    },
                    None => None,
                };
                let Some(base) = named.clone().or_else(|| self.cfg.connect_url.clone()) else {
                    log::warn!("Connect push target without a gateway URL");
                    d.failed += 1;
                    d.error = Some("no gateway URL".into());
                    continue;
                };
                let wake = WakeHandle {
                    handle: handle.clone(),
                    kind: wake_kind(event.state),
                    job: Some(event.job),
                    collapse_id: Some(event.job.to_string()),
                };
                let url = format!("{}{CONNECT_PUSH_WAKE}", base.trim_end_matches('/'));
                let body = serde_json::to_vec(&wake).expect("WakeHandle serializes");
                let headers = vec![("Content-Type", "application/json".to_string())];
                let post = (Some(t.clone()), Post { url, headers, body });
                if named.is_some() {
                    gateway_jobs.push(post);
                } else {
                    jobs.push(post);
                }
            }
        }
        if jobs.is_empty() && gateway_jobs.is_empty() {
            return;
        }
        let agent = self.http.clone();
        let gateway_agent = self.gateway_http.clone();
        let results = tokio::task::spawn_blocking(move || {
            let plain = jobs.into_iter().map(|(target, post)| (target, post.send(&agent)));
            let named = gateway_jobs
                .into_iter()
                .map(|(target, post)| (target, post.send(&gateway_agent)));
            plain.chain(named).collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (target, status) in results {
            match (target, status) {
                (_, Ok((s, _))) if (200..300).contains(&s) => d.sent += 1,
                // the gateway forgot the handle (or never had it); a 404
                // from anything else keeps the target
                (Some(t), Ok((410, _) | (404, true))) => gone.push(t),
                (Some(t), r @ (Err(_) | Ok((429 | 500..=599, _)))) => {
                    log::warn!("push failed: {r:?}");
                    d.failed += 1;
                    d.error = Some(failure(&r));
                    d.retry.push(t);
                }
                (_, r) => {
                    log::warn!("notification failed: {r:?}");
                    d.failed += 1;
                    d.error = Some(failure(&r));
                }
            }
        }
    }

    #[cfg(not(feature = "notify-http"))]
    async fn send_http(
        &self,
        _event: &JobEvent,
        targets: &[PushTarget],
        hooks: bool,
        d: &mut Delivery,
        _gone: &mut Vec<PushTarget>,
    ) {
        let hooks = if hooks {
            self.cfg.webhooks.len() + self.cfg.ntfy.len()
        } else {
            0
        };
        let n = hooks
            + targets
                .iter()
                .filter(|t| matches!(t, PushTarget::Connect { .. }))
                .count();
        if n > 0 {
            log::warn!("built without notify-http: {n} notifications skipped");
            d.failed += n;
            d.error = Some("built without notify-http".into());
        }
    }
}

/// The push a job end becomes: a visible, app-localized alert.
#[cfg(any(feature = "notify-http", feature = "apns"))]
fn wake_kind(state: JobState) -> nurvoice_proto::connect::WakeKind {
    use nurvoice_proto::connect::{AlertKey, WakeKind};
    WakeKind::Alert {
        key: match state {
            JobState::Done => AlertKey::TranscriptReady,
            _ => AlertKey::JobFailed,
        },
    }
}

/// Resolves like the system and refuses a host with any address that is
/// not public ([`crate::push::is_public_ip`]); ureq then connects to exactly
/// the addresses returned here, so a second lookup cannot swap them.
#[cfg(feature = "notify-http")]
#[derive(Debug)]
struct PublicOnly;

#[cfg(feature = "notify-http")]
impl ureq::unversioned::resolver::Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let addrs = ureq::unversioned::resolver::DefaultResolver::default().resolve(uri, config, timeout)?;
        if let Some(bad) = addrs.iter().find(|a| !crate::push::is_public_ip(a.ip())) {
            return Err(ureq::Error::BadUri(format!("push gateway resolves to {}, not a public address", bad.ip())));
        }
        Ok(addrs)
    }
}

/// A failed post as a short reason: the transport error, or the status.
#[cfg(feature = "notify-http")]
fn failure(r: &Result<(u16, bool), String>) -> String {
    match r {
        Ok((status, _)) => format!("HTTP {status}"),
        Err(e) => e.clone(),
    }
}

#[cfg(feature = "notify-http")]
struct Post {
    url: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

#[cfg(feature = "notify-http")]
impl Post {
    /// The status, and for a 404 whether it is the gateway's answer for an
    /// unknown handle (`param: handle`) rather than any server's 404 (a
    /// wrong `connect_url`, a proxy in front).
    fn send(self, agent: &ureq::Agent) -> Result<(u16, bool), String> {
        let mut req = agent.post(&self.url);
        for (k, v) in &self.headers {
            req = req.header(*k, v);
        }
        let mut resp = req.send(&self.body[..]).map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let handle = status == 404
            && resp
                .body_mut()
                .with_config()
                .limit(16 * 1024)
                .read_to_vec()
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|v| v["error"]["param"] == "handle");
        Ok((status, handle))
    }
}
