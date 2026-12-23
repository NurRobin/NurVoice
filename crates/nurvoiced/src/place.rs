//! Where this PC's own jobs run: on itself, or on a faster device of the
//! user that it holds a token of (a sync peer).
//!
//! The rule is [`nurvoice_proto::placement::choose`], the same the phone
//! uses: best model class first, then the earliest expected finish. The
//! speed of a peer is what its `/health` reports (`speeds`) until a job went
//! there; from then on it is what that job took here, the way included
//! ([`Measure`]), so a peer cannot keep a place by what it says of itself.
//! This PC's own speed comes from its [`SpeedBook`]. Nothing runs on a
//! timer: a peer's `/health` is read when a job asks, and kept for [`FRESH`].
//!
//! A job that goes out comes back as text here (a dictation still lands in
//! the window of this PC, like a local result). When the peer does not
//! answer, answers an error or is gone halfway, the caller gets `None` and
//! transcribes itself. The worker of this PC waits meanwhile, so its node
//! does not take the same job back from a router ([`JobsAway`]).
//!
//! A dictation (`short`) goes out only to a peer whose identity is proven: an
//! iroh route, whose endpoint key belongs to a live member of the device list
//! with the full role ([`KeyMember`]). A peer reached by URL, or one the list
//! does not have so, gets long jobs only. It goes out only when the share
//! mode allows it, the setting `node.place_dictation` is not off, and the
//! peer is clearly faster:
//! at least [`DICTATION_GAIN`] sooner and [`DICTATION_MIN_GAIN_S`] seconds
//! sooner than here. Its deadline is the expected time here plus
//! [`DICTATION_SLACK`]; when it passes, the peer's job is cancelled and this
//! PC transcribes it, so the user never waits for a peer longer than
//! for their own machine.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use nurvoice_base::asr_proto::{AsrParams, Segment, Transcript};
use nurvoice_net::client::{AnswerWithin, Client};
use nurvoice_node::{JobsAway, SpeedBook};
use nurvoice_proto::api::{Health, TranscriptionVerbose};
use nurvoice_proto::endpoints::{HEALTH, TRANSCRIPTIONS};
use nurvoice_proto::placement::{self, Candidate, CandidateKind, NodeSpeed};

use crate::asr_process::AbortSignal;
use crate::sync::Remote;

/// A peer's `/health` counts this long.
const FRESH: Duration = Duration::from_secs(20);
/// A peer that did not answer is not asked again for this long.
const DOWN_FOR: Duration = Duration::from_secs(30);
/// Longest wait for a `/health` answer.
const HEALTH_WAIT: Duration = Duration::from_secs(2);
/// Assumed bytes per second to a peer, until a better figure exists.
const LINK_BYTES_PER_S: f64 = 2_000_000.0;
/// Up to this many audio seconds travel as WAV, longer ones as Ogg Opus.
const WAV_MAX_S: f64 = 120.0;
/// A dictation goes to a peer when it is done in at most this share of the
/// time it takes here...
pub const DICTATION_GAIN: f64 = 0.7;
/// ...and that is at least this many seconds sooner.
pub const DICTATION_MIN_GAIN_S: f64 = 1.0;
/// Time added to the expected local time before a dictation at a peer is given up.
pub const DICTATION_SLACK: Duration = Duration::from_secs(2);

/// Whether a dictation that takes `local_s` here and `remote_s` at a peer
/// (the way included) goes to the peer: clearly better, not just better.
pub fn dictation_goes_out(local_s: f64, remote_s: f64) -> bool {
    remote_s <= local_s * DICTATION_GAIN && local_s - remote_s >= DICTATION_MIN_GAIN_S
}

/// What a job tells the placer.
pub struct PlaceJob<'a> {
    pub samples: &'a [f32],
    pub params: &'a AsrParams,
    /// The model this PC would use.
    pub model: &'a str,
    /// A dictation: asked for urgently, and not worth a long wait.
    pub short: bool,
    /// This PC's model is in memory (no load time to count).
    pub loaded: bool,
    /// Ends the wait when a dictation needs this PC after all.
    pub abort: Option<&'a AbortSignal>,
}

/// A transcript that a peer made.
pub struct Placed {
    pub transcript: Transcript,
    /// The model it ran.
    pub model: String,
    /// The peer, as the log names it.
    pub node: String,
}

/// The outcome of asking where a job should go.
pub enum Placement {
    /// Run it here.
    Local,
    /// A peer did it.
    Remote(Placed),
}

/// What the worker calls; see [`install`].
pub trait Placer: Send + Sync {
    /// Blocks until the job is done elsewhere, or answers [`Placement::Local`].
    /// Errs only with [`crate::asr_process::Aborted`] when `job.abort` fired.
    fn place(&self, job: &PlaceJob<'_>) -> Result<Placement>;
}

static INSTALLED: Mutex<Option<Arc<dyn Placer>>> = Mutex::new(None);

/// Makes `p` the placer of this process's worker (the daemon's main does
/// it once the node runs; tests of the worker never do).
pub fn install(p: Option<Arc<dyn Placer>>, speeds: Option<Arc<SpeedBook>>) {
    *INSTALLED.lock().unwrap_or_else(|e| e.into_inner()) = p;
    *LOCAL.lock().unwrap_or_else(|e| e.into_inner()) = speeds;
}

/// What the worker measures its own jobs into: the one book the placement reads.
static LOCAL: Mutex<Option<Arc<SpeedBook>>> = Mutex::new(None);

pub(crate) fn local_speeds() -> Option<Arc<SpeedBook>> {
    LOCAL.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn installed() -> Option<Arc<dyn Placer>> {
    INSTALLED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What a job at a peer took from here: audio seconds and the seconds from
/// sending it to having the text, so upload, wait, compute and answer.
#[derive(Clone, Copy, Debug)]
struct Measure {
    audio_s: f64,
    took_s: f64,
}

impl Measure {
    /// `reported` with the rate this measure gives, for a peer whose job
    /// was measured: no wait, load or fixed time on top, they are in it.
    fn over(&self, reported: &NodeSpeed) -> NodeSpeed {
        let rate = (self.audio_s / self.took_s).min(placement::MAX_RATE);
        NodeSpeed { rate, fixed_s: 0.0, cold_load_s: 0.0, loaded: true, queued_audio_s: 0.0, samples: reported.samples.max(1), ..reported.clone() }
    }

    fn usable(&self) -> bool {
        self.audio_s.is_finite() && self.took_s.is_finite() && self.audio_s > 0.0 && self.took_s > 0.0
    }
}

/// The measure by peer. Not by the model name a peer reports, which a peer
/// could pick to dodge its measure; of several jobs the slowest counts.
type Measures = HashMap<usize, Measure>;

/// Keeps `m` for peer `i` unless a slower one is held.
fn record(measured: &mut Measures, i: usize, m: Measure) {
    let slower = |a: &Measure, b: &Measure| a.took_s / a.audio_s > b.took_s / b.audio_s;
    match measured.get(&i) {
        Some(old) if !slower(&m, old) => {}
        _ => {
            measured.insert(i, m);
        }
    }
}

struct Seen {
    at: Instant,
    rtt: Duration,
    /// `None`: it did not answer.
    health: Option<Health>,
}

/// Whether peer `i` may take a job now (still a device of the list).
pub type PeerLive = Arc<dyn Fn(usize) -> bool + Send + Sync>;

/// Whether the device with this key is a live member of the list with the full role.
pub type KeyMember = Arc<dyn Fn(&[u8; 32]) -> bool + Send + Sync>;

/// Which peers a dictation may go to.
enum Dictation {
    /// Those whose proven key belongs to a full member of the list.
    Members(KeyMember),
    /// Any peer; for tests that reach their peer by URL.
    Anyone,
    Nobody,
}

/// Told whether peer `i` answered when it was asked.
type OnContact = Box<dyn Fn(usize, bool) + Send + Sync>;

struct Inner {
    heard: OnceLock<OnContact>,
    peers: Vec<Remote>,
    live: Option<PeerLive>,
    dictation: Dictation,
    speeds: Arc<SpeedBook>,
    rt: OnceLock<tokio::runtime::Handle>,
    client: OnceLock<Client>,
    seen: Mutex<HashMap<usize, Seen>>,
    measured: Mutex<Measures>,
    away: Arc<JobsAway>,
}

/// The peers of this PC as places for jobs.
#[derive(Clone)]
pub struct PeerPlacer(Arc<Inner>);

impl PeerPlacer {
    pub fn new(peers: Vec<Remote>, speeds: Arc<SpeedBook>) -> Self {
        Self::new_with(peers, speeds, None)
    }

    /// `live` is asked before each job: a peer that is no longer a device of
    /// the list gets none.
    pub fn new_with(peers: Vec<Remote>, speeds: Arc<SpeedBook>, live: Option<PeerLive>) -> Self {
        Self::new_gated(peers, speeds, live, None)
    }

    /// As [`Self::new_with`]; `dictation` says which keys may be given a
    /// dictation. Without it no peer is.
    pub fn new_gated(peers: Vec<Remote>, speeds: Arc<SpeedBook>, live: Option<PeerLive>, dictation: Option<KeyMember>) -> Self {
        let dictation = dictation.map_or(Dictation::Nobody, Dictation::Members);
        Self(Arc::new(Inner { heard: OnceLock::new(), peers, live, dictation, speeds, rt: OnceLock::new(), client: OnceLock::new(), seen: Mutex::new(HashMap::new()), measured: Mutex::new(HashMap::new()), away: Arc::default() }))
    }

    /// As [`Self::new`], but a dictation goes to any peer: for tests, whose
    /// peers are reached by URL.
    #[doc(hidden)]
    pub fn new_dictating_anywhere(peers: Vec<Remote>, speeds: Arc<SpeedBook>) -> Self {
        let p = Self::new(peers, speeds);
        match Arc::try_unwrap(p.0) {
            Ok(inner) => Self(Arc::new(Inner { dictation: Dictation::Anyone, ..inner })),
            Err(shared) => Self(shared),
        }
    }

    /// The runtime and the client (with the iroh endpoint) the calls go over.
    pub fn attach(&self, rt: tokio::runtime::Handle, client: Client) {
        let _ = self.0.rt.set(rt);
        let _ = self.0.client.set(client);
    }

    /// Calls `f` after each peer was asked for its health.
    pub fn on_contact(&self, f: impl Fn(usize, bool) + Send + Sync + 'static) {
        let _ = self.0.heard.set(Box::new(f));
    }

    /// The jobs that wait at a peer now, for the node of this PC: a router
    /// may choose this PC for them.
    pub fn away(&self) -> &Arc<JobsAway> {
        &self.0.away
    }

    /// The speeds this PC measured for its own jobs.
    pub fn speeds(&self) -> &Arc<SpeedBook> {
        &self.0.speeds
    }
}

impl Inner {
    /// Whether peer `i` may be given this job: any job, unless it is a
    /// dictation, which only a peer with a proven key of a list member gets.
    fn takes(&self, i: usize, short: bool) -> bool {
        !short
            || match &self.dictation {
                Dictation::Anyone => true,
                Dictation::Members(m) => dictation_peer(&self.peers[i].route, Some(m)),
                Dictation::Nobody => false,
            }
    }

    async fn send(client: &Client, peer: &Remote, req: hyper::Request<http_body_util::Full<bytes::Bytes>>) -> Result<(u16, bytes::Bytes)> {
        let mut req = req;
        req.headers_mut().insert(hyper::header::AUTHORIZATION, format!("Bearer {}", peer.token).parse()?);
        let resp = client.send(&peer.route, req).await?;
        let status = resp.status().as_u16();
        let body = nurvoice_net::client::read_body(resp, 256 << 20).await?;
        Ok((status, body))
    }

    /// `/health` of peer `i`, from the cache while it is fresh.
    async fn health_of(&self, client: &Client, i: usize) -> Seen {
        {
            let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = seen.get(&i) {
                let keep = if s.health.is_some() { FRESH } else { DOWN_FOR };
                if s.at.elapsed() < keep {
                    return Seen { at: s.at, rtt: s.rtt, health: s.health.clone() };
                }
            }
        }
        let t0 = Instant::now();
        let got = async {
            let req = hyper::Request::get(HEALTH).body(http_body_util::Full::new(bytes::Bytes::new()))?;
            let (status, body) = Inner::send(client, &self.peers[i], req).await?;
            anyhow::ensure!(status == 200, "health: {status}");
            Ok::<_, anyhow::Error>(serde_json::from_slice::<Health>(&body)?)
        };
        let got = tokio::time::timeout(HEALTH_WAIT, got).await.unwrap_or_else(|_| Err(nurvoice_net::NetError::Timeout.into()));
        if let Some(heard) = self.heard.get()
            && (got.is_ok() || got.as_ref().is_err_and(crate::sync::unreachable))
        {
            heard(i, got.is_ok());
        }
        let health = got.map_err(|e| log::debug!("placement: {}: {e:#}", self.peers[i].route)).ok();
        let s = Seen { at: Instant::now(), rtt: t0.elapsed(), health };
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).insert(i, Seen { at: s.at, rtt: s.rtt, health: s.health.clone() });
        s
    }

    fn forget(&self, i: usize) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).insert(i, Seen { at: Instant::now(), rtt: Duration::ZERO, health: None });
    }

    fn local_candidate(&self, job: &PlaceJob<'_>) -> Candidate {
        let mut s = self.speeds.get(job.model).map_or_else(|| NodeSpeed::assumed(job.model, job.loaded), |s| s.from_report());
        s.loaded = job.loaded;
        Candidate { id: "local".into(), kind: CandidateKind::Own, reachable: true, path_s: 0.0, speeds: vec![s] }
    }

    fn peer_candidate(i: usize, seen: &Seen, bytes: usize, measured: &Measures) -> Candidate {
        let id = i.to_string();
        let Some(h) = &seen.health else {
            return Candidate { id, kind: CandidateKind::Own, reachable: false, path_s: 0.0, speeds: Vec::new() };
        };
        let speeds: Vec<NodeSpeed> = if !h.speeds.is_empty() {
            h.speeds.iter().map(NodeSpeed::from_report).collect()
        } else {
            // a node that reports no speeds: a slow guess, so measured ones go first
            h.model.iter().map(|m| NodeSpeed::assumed(&m.name, m.loaded)).collect()
        };
        // a job that went there tells better than the peer does
        let speeds = speeds
            .into_iter()
            .map(|s| match measured.get(&i) {
                Some(m) => m.over(&s),
                None => s,
            })
            .collect();
        Candidate {
            id,
            kind: CandidateKind::Own,
            // it does not take a job while the user dictates there
            reachable: !h.dictation_active,
            path_s: seen.rtt.as_secs_f64() + bytes as f64 / LINK_BYTES_PER_S,
            speeds,
        }
    }

    /// The upload for a job: WAV for short audio, Ogg Opus beyond.
    fn encode(samples: &[f32], audio_s: f64) -> Result<(Vec<u8>, &'static str)> {
        if audio_s <= WAV_MAX_S {
            return Ok((crate::audio_in::wav_bytes(samples)?, "audio/wav"));
        }
        let tmp = std::env::temp_dir().join(format!("nurvoice-place-{}-{:x}.opus", std::process::id(), rand_tag()));
        let r = crate::opusfile::write(&tmp, samples).and_then(|()| Ok(std::fs::read(&tmp)?));
        let _ = std::fs::remove_file(&tmp);
        Ok((r.context("encoding the audio for a peer")?, "audio/ogg"))
    }

    /// Ends the job `id` at peer `i`, best effort: its result is not wanted.
    async fn cancel_at(&self, client: &Client, i: usize, id: nurvoice_proto::api::JobId) {
        let path = format!("{}{id}", nurvoice_proto::endpoints::JOBS_PREFIX);
        let Ok(req) = hyper::Request::delete(path).body(http_body_util::Full::new(bytes::Bytes::new())) else { return };
        match tokio::time::timeout(Duration::from_secs(3), Inner::send(client, &self.peers[i], req)).await {
            Ok(Ok(_)) => {}
            _ => log::debug!("placement: {}: the job was not cancelled", self.peers[i].route),
        }
    }

    async fn run_on(&self, client: &Client, i: usize, job: &PlaceJob<'_>, audio_s: f64, expected_s: f64, id: nurvoice_proto::api::JobId) -> Result<Placed> {
        let (audio, mime) = Inner::encode(job.samples, audio_s)?;
        let boundary = format!("nurvoice-place-{:x}", rand_tag());
        let mut fields = vec![("response_format", "verbose_json".to_string())];
        if let Some(l) = job.params.language.as_deref().filter(|l| !l.is_empty()) {
            fields.push(("language", l.to_string()));
        }
        if let Some(p) = job.params.initial_prompt.as_deref().filter(|p| !p.is_empty()) {
            fields.push(("prompt", p.to_string()));
        }
        if job.short {
            fields.push(("priority", "urgent".into()));
        }
        let mut body = Vec::with_capacity(audio.len() + 512);
        for (k, v) in &fields {
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
        }
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"own.audio\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&audio);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let mut req = hyper::Request::post(TRANSCRIPTIONS)
            .header(hyper::header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
            // the job's id is ours, so it can be cancelled when it takes too long
            .header(nurvoice_proto::endpoints::IDEMPOTENCY_KEY, id.to_string())
            .body(http_body_util::Full::new(bytes::Bytes::from(body)))?;
        // the answer comes when the job is done: three times what was expected, and a margin
        req.extensions_mut().insert(AnswerWithin::long_poll(Duration::from_secs_f64(expected_s * 3.0 + 30.0)));
        let t0 = Instant::now();
        let (status, body) = Inner::send(client, &self.peers[i], req).await?;
        anyhow::ensure!(status == 200, "{}: {status}: {}", self.peers[i].route, String::from_utf8_lossy(&body[..body.len().min(200)]));
        let v: TranscriptionVerbose = serde_json::from_slice(&body)?;
        let segments = v
            .segments
            .iter()
            .map(|s| Segment {
                start_ms: (s.start * 1000.0) as i64,
                end_ms: (s.end * 1000.0) as i64,
                text: s.text.clone(),
                speaker: s.speaker,
            })
            .collect();
        Ok(Placed {
            transcript: Transcript { text: v.text, segments, elapsed: t0.elapsed() },
            model: v.model.unwrap_or_default(),
            node: self.peers[i].route.to_string(),
        })
    }

    /// What is known of peer `i` without asking it. A peer never asked counts
    /// as not answering; one whose entry is old is asked again in the
    /// background, for the next job.
    fn cached_health(self: &Arc<Self>, client: &Client, i: usize) -> Seen {
        let cached = self.seen.lock().unwrap_or_else(|e| e.into_inner()).get(&i).map(|s| Seen { at: s.at, rtt: s.rtt, health: s.health.clone() });
        let stale = cached.as_ref().is_none_or(|s| s.at.elapsed() >= if s.health.is_some() { FRESH } else { DOWN_FOR });
        if stale {
            let (inner, client) = (self.clone(), client.clone());
            tokio::spawn(async move {
                inner.health_of(&client, i).await;
            });
        }
        cached.unwrap_or(Seen { at: Instant::now(), rtt: Duration::ZERO, health: None })
    }

    /// `/health` of every peer in `todo`, asked at the same time: the wait is
    /// the slowest answer, not the sum.
    async fn health_of_all(self: &Arc<Self>, client: &Client, todo: &[usize]) -> Vec<Seen> {
        let mut set = tokio::task::JoinSet::new();
        for &i in todo {
            let (inner, client) = (self.clone(), client.clone());
            set.spawn(async move { (i, inner.health_of(&client, i).await) });
        }
        let mut got: HashMap<usize, Seen> = HashMap::new();
        while let Some(Ok((i, s))) = set.join_next().await {
            got.insert(i, s);
        }
        todo.iter().map(|i| got.remove(i).unwrap_or(Seen { at: Instant::now(), rtt: Duration::ZERO, health: None })).collect()
    }

    async fn decide_and_run(self: &Arc<Self>, client: &Client, job: &PlaceJob<'_>) -> Placement {
        let audio_s = job.samples.len() as f64 / nurvoice_base::audio::RATE as f64;
        let bytes = (audio_s * if audio_s <= WAV_MAX_S { 32_000.0 } else { 16_000.0 }) as usize;
        let mut cands = vec![self.local_candidate(job)];
        let ask: Vec<usize> = (0..self.peers.len())
            .filter(|&i| self.live.as_ref().is_none_or(|f| f(i)) && self.takes(i, job.short))
            .collect();
        // a dictation waits for nobody: only what is cached counts
        let seens = if job.short {
            ask.iter().map(|&i| self.cached_health(client, i)).collect()
        } else {
            self.health_of_all(client, &ask).await
        };
        let measured = self.measured.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for i in 0..self.peers.len() {
            match ask.iter().position(|&a| a == i) {
                Some(k) => cands.push(Inner::peer_candidate(i, &seens[k], bytes, &measured)),
                None => cands.push(Inner::peer_candidate(i, &Seen { at: Instant::now(), rtt: Duration::ZERO, health: None }, bytes, &HashMap::new())),
            }
        }
        let Some((id, expected_s)) = placement::choose(&cands, audio_s, None, false) else {
            return Placement::Local;
        };
        let Ok(i) = id.parse::<usize>() else { return Placement::Local };
        // a dictation: only for a clear gain, and only for as long as it would take here
        let deadline = if job.short {
            let local_s = cands[0].best(audio_s, None).map_or(f64::INFINITY, |b| b.1);
            if !dictation_goes_out(local_s, expected_s) {
                return Placement::Local;
            }
            Some(Duration::from_secs_f64(local_s) + DICTATION_SLACK)
        } else {
            None
        };
        log::info!("placement: {audio_s:.1} s of audio goes to {} (expected {expected_s:.1} s)", self.peers[i].route);
        let job_id = nurvoice_proto::api::JobId::new();
        let _away = self.away.send(job_id);
        let run = self.run_on(client, i, job, audio_s, expected_s, job_id);
        let result = match deadline {
            Some(d) => match tokio::time::timeout(d, run).await {
                Ok(r) => r,
                Err(_) => {
                    self.cancel_at(client, i, job_id).await;
                    Err(anyhow!("no answer within {d:.1?}"))
                }
            },
            None => run.await,
        };
        match result {
            Ok(p) => {
                let m = Measure { audio_s, took_s: p.transcript.elapsed.as_secs_f64() };
                if m.usable() {
                    record(&mut self.measured.lock().unwrap_or_else(|e| e.into_inner()), i, m);
                }
                Placement::Remote(p)
            }
            Err(e) => {
                // gone, busy or broken: this PC does it, and the peer rests a while
                log::warn!("placement: {}: {e:#}; transcribing here", self.peers[i].route);
                self.forget(i);
                Placement::Local
            }
        }
    }
}

/// A dictation may go to `route` only when it is an iroh route (the transport
/// proves the key) whose key `members` accepts; a URL proves nothing.
fn dictation_peer(route: &nurvoice_net::client::Route, members: Option<&KeyMember>) -> bool {
    match (route, members) {
        (nurvoice_net::client::Route::Iroh(a), Some(m)) => m(a.id.as_bytes()),
        _ => false,
    }
}

fn rand_tag() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

impl Placer for PeerPlacer {
    fn place(&self, job: &PlaceJob<'_>) -> Result<Placement> {
        let (Some(rt), Some(client)) = (self.0.rt.get(), self.0.client.get()) else { return Ok(Placement::Local) };
        if self.0.peers.is_empty() {
            return Ok(Placement::Local);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        // the task owns what it works on: it may outlive this call when the wait is cut short
        let (inner, client) = (self.0.clone(), client.clone());
        let samples: Arc<[f32]> = job.samples.into();
        let (params, model) = (job.params.clone(), job.model.to_string());
        let (short, loaded) = (job.short, job.loaded);
        let task = rt.spawn(async move {
            let owned = PlaceJob { samples: &samples, params: &params, model: &model, short, loaded, abort: None };
            let _ = tx.send(inner.decide_and_run(&client, &owned).await);
        });
        // the wait ends early only when the worker is needed for a dictation
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(p) => return Ok(p),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if job.abort.is_some_and(|a| a.requested()) {
                        task.abort();
                        return Err(nurvoice_base::asr_proto::Aborted.into());
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(anyhow!("placement ended without an answer")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(rate: f64) -> Seen {
        let mut health: Health = serde_json::from_value(serde_json::json!({ "protocol": 1, "version": "t", "roles": [] })).unwrap();
        health.speeds = vec![NodeSpeed { rate, loaded: true, samples: 5, measured_at: 1, ..NodeSpeed::new("large-v3") }];
        Seen { at: Instant::now(), rtt: Duration::from_millis(20), health: Some(health) }
    }

    #[test]
    fn what_a_job_took_at_a_peer_replaces_what_the_peer_says_of_itself() {
        let (audio_s, bytes) = (10.0, 320_000);
        let local = NodeSpeed { rate: 5.0, loaded: true, ..NodeSpeed::new("large-v3") };
        let local = Candidate { id: "local".into(), kind: CandidateKind::Own, reachable: true, path_s: 0.0, speeds: vec![local] };
        let pick = |peer: &Candidate| placement::choose(&[local.clone(), peer.clone()], audio_s, None, false).map(|c| c.0.to_string());
        // a peer that claims the fastest rate there is gets the first job
        let mut measured = Measures::new();
        let claimed = Inner::peer_candidate(1, &seen(1e9), bytes, &measured);
        assert_eq!(claimed.speeds[0].rate, placement::MAX_RATE, "the claim is capped");
        assert_eq!(pick(&claimed).as_deref(), Some("1"));
        // that job took 40 s for 10 s of audio: now it is slower than here
        measured.insert(1, Measure { audio_s, took_s: 40.0 });
        let timed = Inner::peer_candidate(1, &seen(1e9), bytes, &measured);
        assert!((timed.speeds[0].rate - 0.25).abs() < 1e-9);
        assert_eq!(pick(&timed).as_deref(), Some("local"));
        // it holds for every model the peer reports, and a measure of another peer changes nothing
        measured.clear();
        measured.insert(1, Measure { audio_s, took_s: 40.0 });
        let mut two = seen(1e9);
        if let Some(h) = two.health.as_mut() {
            h.speeds.push(NodeSpeed { rate: 1e9, loaded: true, samples: 5, measured_at: 1, ..NodeSpeed::new("tiny") });
        }
        assert!(Inner::peer_candidate(1, &two, bytes, &measured).speeds.iter().all(|s| (s.rate - 0.25).abs() < 1e-9));
        measured.clear();
        measured.insert(2, Measure { audio_s, took_s: 40.0 });
        assert_eq!(pick(&Inner::peer_candidate(1, &seen(1e9), bytes, &measured)).as_deref(), Some("1"));
        // a measure that says nothing usable is not recorded
        assert!(!Measure { audio_s: 10.0, took_s: 0.0 }.usable() && !Measure { audio_s: f64::NAN, took_s: 1.0 }.usable());
    }

    #[test]
    fn a_dictation_goes_out_on_the_measured_time_not_the_claim() {
        let local_s = 6.0;
        // claimed: done in a second, so a clear gain
        assert!(dictation_goes_out(local_s, 1.0));
        // measured: the round trip of the first job was 5.5 s for the same audio
        let m = Measure { audio_s: 5.0, took_s: 5.5 };
        let finish = 5.0 / m.over(&NodeSpeed { rate: 100.0, ..NodeSpeed::new("large-v3") }).rate;
        assert!((finish - 5.5).abs() < 1e-9);
        assert!(!dictation_goes_out(local_s, finish), "no clear gain: it stays here");
    }

    #[test]
    fn the_slowest_measure_of_a_peer_counts_whatever_model_it_names() {
        let mut measured = Measures::new();
        record(&mut measured, 1, Measure { audio_s: 10.0, took_s: 2.0 });
        record(&mut measured, 1, Measure { audio_s: 10.0, took_s: 40.0 });
        // a later, faster job (of a model the peer names as it likes) does not lift it
        record(&mut measured, 1, Measure { audio_s: 10.0, took_s: 1.0 });
        assert_eq!(measured.len(), 1);
        assert_eq!(measured[&1].took_s, 40.0);
        let reported = seen(1e9).health.unwrap().speeds[0].clone();
        assert!((measured[&1].over(&reported).rate - 0.25).abs() < 1e-9);
    }

    #[test]
    fn a_dictation_goes_only_to_a_key_of_a_full_member_over_iroh() {
        use nurvoice_net::client::{Route, TcpRoute};
        use nurvoice_net::iroh::{EndpointAddr, EndpointId};
        let key = nurvoice_proto::grant::SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes();
        let other = nurvoice_proto::grant::SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
        let iroh = |k: [u8; 32]| Route::Iroh(EndpointAddr::new(EndpointId::from_bytes(&k).unwrap()));
        let url = Route::Tcp(TcpRoute::parse("http://127.0.0.1:1", None).unwrap());
        let members: KeyMember = Arc::new(move |k| *k == key);
        assert!(dictation_peer(&iroh(key), Some(&members)));
        assert!(!dictation_peer(&iroh(other), Some(&members)), "a key the list does not have so");
        assert!(!dictation_peer(&url, Some(&members)), "a URL proves no key");
        assert!(!dictation_peer(&iroh(key), None), "no list, no member");
        // a long job is not held back by any of this
        let peer = |route| Remote { route, token: String::new() };
        let p = PeerPlacer::new_gated(vec![peer(url), peer(iroh(key)), peer(iroh(other))], Arc::new(SpeedBook::in_memory()), None, Some(members));
        let takes: Vec<(bool, bool)> = (0..3).map(|i| (p.0.takes(i, true), p.0.takes(i, false))).collect();
        assert_eq!(takes, [(false, true), (true, true), (false, true)]);
    }
}
