//! Audio per client and day, for
//! [`ClientLimits::max_audio_secs_per_day`](crate::ClientLimits).
//!
//! A day is a UTC day. A job is counted once, when its engine knows how
//! long the audio is
//! ([`TranscribeJob::charge_audio`](crate::TranscribeJob::charge_audio)),
//! before it transcribes. It stays counted however the job ends: a client
//! that cancels its jobs late would otherwise use the engine for nothing.
//! A job that the node puts back in the queue for a dictation is not
//! counted again. A job whose engine never reports a length is counted
//! with the duration of its result. Once the day's audio is used up,
//! further jobs of the client end as failed with `rate_limited` right when
//! they arrive.
//!
//! A cloud client's job that meets the end of its bucket's day does not
//! fail: it waits for the next day (`429` with `Retry-After`; a bridge
//! upload stays in its mailbox), unless its audio is longer than a whole
//! day's allowance, which can never run.
//!
//! A client's allowance runs over a [`Period`]: a UTC day (the default),
//! a calendar month (a subscription) or for good (the free sample). A
//! bucket's day, month and total are different rows; rows of a period that
//! is over are dropped on the next write, a total is never.
//!
//! A cloud job is counted when its engine says how long the audio is, as
//! at most the processor's minimum billing is counted per request
//! ([`AudioMeter::with_min_billed`]). An engine that hands the audio to a
//! processor gives the count back when no transcript came
//! ([`AudioMeter::refund`]): what is not delivered is not charged. The
//! same job id with the same audio costs once, with at most
//! [`FREE_REPEATS`] free repeats (a result that got lost on the way);
//! that memory is kept in RAM for [`REPEAT_KEEP_MS`], not in the file.
//!
//! Buckets are named in the file by [`crate::cloud::quota_key`]: label and
//! a short hash, not the bucket id.
//!
//! A job whose audio is longer than what is left of the day is refused and
//! counts as [`REFUSED_COUNTS_MS`]: the upload and its decoding were work,
//! and attempts that cost nothing could be repeated without end. An engine
//! decodes no further than what is left
//! ([`TranscribeJob::audio_left_ms`](crate::TranscribeJob::audio_left_ms)):
//! a small upload can hold hours.
//!
//! The ledger holds client ids and milliseconds, nothing of the audio. With
//! a path it survives a restart; days that are over are dropped on the next
//! write. The file is written off the async threads.

use std::collections::BTreeMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use nurvoice_proto::api::{ApiError, ErrorCode};
use serde::{Deserialize, Serialize};

const DAY_MS: u64 = 24 * 3600 * 1000;

/// Free repeats of a job id with the same audio after it was counted once.
pub const FREE_REPEATS: u8 = 2;
/// How often the count of one job id is given back for an answer that may
/// have been processed and billed all the same (a timeout, an answer that
/// is no transcript). The next such failure keeps the count and the job
/// fails for good.
pub const MAX_GIVEN_BACK: u8 = 2;
/// How long the memory of counted jobs is kept (the bridge TTL).
pub const REPEAT_KEEP_MS: u64 = 72 * 3600 * 1000;
/// Most counted jobs remembered at once.
const REPEATS_MAX: usize = 4096;
/// A cloud job that waits for a purchase looks again after this long.
pub const TRIAL_RETRY_S: u32 = 24 * 3600;

/// What an allowance counts over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Period {
    /// A UTC day.
    #[default]
    Day,
    /// A calendar month (UTC).
    Month,
    /// For good: a one-time sample.
    Total,
}

impl Period {
    fn is_day(&self) -> bool {
        *self == Period::Day
    }

    /// The number of the period `now_ms` is in (0 for a total).
    fn index(self, now_ms: u64) -> u64 {
        let day = now_ms / DAY_MS;
        match self {
            Period::Day => day,
            Period::Month => {
                let (y, m, _) = civil_from_days(day as i64);
                ((y - 1970) * 12 + i64::from(m) - 1).max(0) as u64
            }
            Period::Total => 0,
        }
    }

    /// Seconds until the next period starts; `None` for a total.
    pub fn secs_until_next(self, now_ms: u64) -> Option<u64> {
        let day = now_ms / DAY_MS;
        let next_ms = match self {
            Period::Day => (day + 1) * DAY_MS,
            Period::Month => {
                let (y, m, _) = civil_from_days(day as i64);
                let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                days_from_civil(y, m, 1) as u64 * DAY_MS
            }
            Period::Total => return None,
        };
        Some((next_ms - now_ms).div_ceil(1000))
    }

    /// The suffix of a bucket's ledger key under this period (a day has none).
    pub fn key_suffix(self) -> &'static str {
        match self {
            Period::Day => "",
            Period::Month => "/month",
            Period::Total => "/total",
        }
    }

    fn what(self) -> &'static str {
        match self {
            Period::Day => "daily audio allowance",
            Period::Month => "monthly audio allowance",
            Period::Total => "free sample",
        }
    }

    /// The error of a cloud job that meets the end of its allowance: not a
    /// failure but a `429` that says how long to wait and why
    /// (`error.param`): until the next day or month starts, or, for the
    /// free sample, until a subscription is active.
    pub(crate) fn waits(self, now_ms: u64) -> ApiError {
        match self {
            Period::Day => waits_for_tomorrow("the allowance of this account", crate::cloud::WAIT_DAILY, now_ms),
            Period::Month => ApiError::new(
                ErrorCode::RateLimited,
                "the monthly allowance of this account is used up; the job waits and runs when it starts anew on the 1st (UTC)",
            )
            .with_retry(self.secs_until_next(now_ms).unwrap_or(1).clamp(1, u64::from(u32::MAX)) as u32)
            .with_param(crate::cloud::WAIT_MONTHLY),
            Period::Total => ApiError::new(
                ErrorCode::RateLimited,
                "the free sample is used up; the job waits until a subscription is active",
            )
            .with_retry(TRIAL_RETRY_S)
            .with_param(crate::cloud::WAIT_TRIAL),
        }
    }
}

/// (year, month 1..=12, day) of a day count since 1970-01-01 (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Day count since 1970-01-01 of a civil date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// What a job refused for its length counts as (or what is left of the
/// day, if that is less).
pub const REFUSED_COUNTS_MS: u64 = 60 * 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Spent {
    /// The period's number ([`Period::index`]): days since the Unix epoch
    /// for a day (the only kind older files hold), months since 1970 for a
    /// month, 0 for a total.
    day: u64,
    #[serde(default, skip_serializing_if = "Period::is_day")]
    period: Period,
    ms: u64,
}

/// A job that was counted: what a repeat of it is compared with.
#[derive(Clone, Copy, Debug)]
struct Counted {
    audio: [u8; 32],
    free_left: u8,
    at_ms: u64,
    /// The job ended as done: a repeat has nothing left to make up for.
    delivered: bool,
}

#[derive(Debug, Default)]
struct Ledger {
    spent: BTreeMap<String, Spent>,
    /// Counts the changes, so that the file ends up with the newest one.
    version: u64,
}

/// What each limited client used today.
#[derive(Debug, Default)]
pub struct AudioUsage {
    path: Option<PathBuf>,
    ledger: Mutex<Ledger>,
    /// The version of the ledger that is in the file.
    written: Arc<Mutex<u64>>,
    /// Counted jobs by (client, job id), see [`FREE_REPEATS`]. RAM only.
    counted: Mutex<std::collections::HashMap<(String, String), Counted>>,
    /// Counts given back by (client, job id) with the time of the first,
    /// see [`MAX_GIVEN_BACK`]. RAM only, forgotten like [`Self::counted`].
    given_back: Mutex<std::collections::HashMap<(String, String), (u8, u64)>>,
}

impl AudioUsage {
    /// A ledger that is gone with the process.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The ledger at `path`. Without the file it starts empty; so it does
    /// with a file that cannot be read, which is set aside (see
    /// [`Self::open_checked`]) and said in the log: every client's day then
    /// starts anew. A node that serves the cloud uses `open_checked`.
    pub fn open(path: &Path) -> Self {
        Self::open_checked(path).unwrap_or_else(|e| {
            log::warn!("audio usage: {e}; every client's day starts anew");
            Self::at(path, BTreeMap::new())
        })
    }

    /// Like [`Self::open`], but a file that cannot be read is an error, not
    /// an empty ledger: starting empty would give every client, the used-up
    /// free samples included, a new allowance. The file is moved aside as
    /// `<name>.broken-<unix time>` so the next start does not trip over it
    /// again and the operator can look at it or put a backup back.
    pub fn open_checked(path: &Path) -> Result<Self, String> {
        let problem = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(spent) => return Ok(Self::at(path, spent)),
                Err(e) => e.to_string(),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::at(path, BTreeMap::new()));
            }
            Err(e) => e.to_string(),
        };
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut aside = path.as_os_str().to_owned();
        aside.push(format!(".broken-{secs}"));
        let moved = match std::fs::rename(path, &aside) {
            Ok(()) => format!("moved to {}", Path::new(&aside).display()),
            Err(e) => format!("could not be moved aside: {e}"),
        };
        Err(format!("{} is not readable ({problem}); {moved}", path.display()))
    }

    fn at(path: &Path, spent: BTreeMap<String, Spent>) -> Self {
        Self {
            path: Some(path.to_path_buf()),
            ledger: Mutex::new(Ledger { spent, version: 0 }),
            written: Arc::default(),
            counted: Mutex::default(),
            given_back: Mutex::default(),
        }
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Milliseconds of audio `client` used on the day of `now_ms`.
    pub fn used_ms(&self, client: &str, now_ms: u64) -> u64 {
        self.used_in(client, Period::Day, now_ms)
    }

    /// Milliseconds `client` used in the `period` that `now_ms` is in.
    pub fn used_in(&self, client: &str, period: Period, now_ms: u64) -> u64 {
        let index = period.index(now_ms);
        self.ledger()
            .spent
            .get(client)
            .filter(|s| s.period == period && s.day == index)
            .map_or(0, |s| s.ms)
    }

    /// [`Self::charge_in`] for a day.
    pub(crate) fn charge(
        &self,
        client: &str,
        ms: u64,
        limit_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<(), ApiError> {
        self.charge_in(client, Period::Day, ms, limit_ms, now_ms)
    }

    /// Counts `ms` for `client` unless that goes beyond `limit_ms`; then
    /// the refused attempt counts instead ([`REFUSED_COUNTS_MS`]). `None`
    /// as the limit counts in any case.
    pub(crate) fn charge_in(
        &self,
        client: &str,
        period: Period,
        ms: u64,
        limit_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<(), ApiError> {
        let index = period.index(now_ms);
        let mut l = self.ledger();
        let used = l
            .spent
            .get(client)
            .filter(|s| s.period == period && s.day == index)
            .map_or(0, |s| s.ms);
        let (counted, refused) = match limit_ms {
            // A refused attempt costs a minute of a day's allowance (it was
            // work, and free attempts could be repeated without end). A
            // month or the free sample are not worn down by attempts: what
            // does not fit waits and is not charged.
            Some(limit) if used.saturating_add(ms) > limit => (
                if period == Period::Day {
                    used.saturating_add(REFUSED_COUNTS_MS).min(limit.max(used))
                } else {
                    used
                },
                Some(limit_reached(limit, now_ms)),
            ),
            _ => (used.saturating_add(ms), None),
        };
        if counted != used {
            l.spent.insert(
                client.to_string(),
                Spent { day: index, period, ms: counted },
            );
            self.save(&mut l, now_ms);
        }
        refused.map_or(Ok(()), Err)
    }

    /// Takes `ms` back that [`Self::charge_in`] counted in the same period
    /// (a period that has ended since is gone and needs nothing).
    pub(crate) fn refund(&self, client: &str, period: Period, ms: u64, now_ms: u64) {
        let index = period.index(now_ms);
        let mut l = self.ledger();
        if let Some(s) = l.spent.get_mut(client).filter(|s| s.period == period && s.day == index) {
            s.ms = s.ms.saturating_sub(ms);
            self.save(&mut l, now_ms);
        }
    }

    /// A repeat of a job that was counted: true, once per free repeat, when
    /// `client` already had `job` counted with this very `audio`.
    pub(crate) fn free_repeat(&self, client: &str, job: &str, audio: [u8; 32], now_ms: u64) -> bool {
        let mut m = self.counted.lock().unwrap_or_else(|p| p.into_inner());
        match m.get_mut(&(client.to_string(), job.to_string())) {
            Some(c) if c.audio == audio
                && !c.delivered
                && now_ms.saturating_sub(c.at_ms) < REPEAT_KEEP_MS
                && c.free_left > 0 =>
            {
                c.free_left -= 1;
                true
            }
            _ => false,
        }
    }

    /// Remembers that `job` was counted with `audio`. An entry for the same
    /// audio that has not expired stays as it is, remaining free repeats
    /// included.
    pub(crate) fn note_counted(&self, client: &str, job: &str, audio: [u8; 32], now_ms: u64) {
        let mut m = self.counted.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= REPEATS_MAX {
            m.retain(|_, c| now_ms.saturating_sub(c.at_ms) < REPEAT_KEEP_MS);
            while m.len() >= REPEATS_MAX {
                let Some(oldest) = m.iter().min_by_key(|(_, c)| c.at_ms).map(|(k, _)| k.clone()) else { break };
                m.remove(&oldest);
            }
        }
        // a paid repeat of a job still remembered must not refill its free
        // repeats; the count runs from the first counting until it expires
        match m.entry((client.to_string(), job.to_string())) {
            Entry::Occupied(e) if e.get().audio == audio && now_ms.saturating_sub(e.get().at_ms) < REPEAT_KEEP_MS => {}
            Entry::Occupied(mut e) => {
                e.insert(Counted { audio, free_left: FREE_REPEATS, at_ms: now_ms, delivered: false });
            }
            Entry::Vacant(e) => {
                e.insert(Counted { audio, free_left: FREE_REPEATS, at_ms: now_ms, delivered: false });
            }
        }
    }

    /// The job ended as done: its free repeats are over, a repeat counts.
    fn note_delivered(&self, client: &str, job: &str) {
        let mut m = self.counted.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = m.get_mut(&(client.to_string(), job.to_string())) {
            c.delivered = true;
        }
    }

    /// Notes one more count given back for `job`; false once
    /// [`MAX_GIVEN_BACK`] were given back already (within the memory time).
    fn allow_give_back(&self, client: &str, job: &str, now_ms: u64) -> bool {
        let mut m = self.given_back.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= REPEATS_MAX {
            m.retain(|_, (_, at)| now_ms.saturating_sub(*at) < REPEAT_KEEP_MS);
            while m.len() >= REPEATS_MAX {
                let Some(oldest) = m.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k.clone()) else { break };
                m.remove(&oldest);
            }
        }
        let e = m.entry((client.to_string(), job.to_string())).or_insert((0, now_ms));
        if now_ms.saturating_sub(e.1) >= REPEAT_KEEP_MS {
            *e = (0, now_ms);
        }
        if e.0 >= MAX_GIVEN_BACK {
            return false;
        }
        e.0 += 1;
        true
    }

    /// The job's count was taken back: it is not remembered as counted.
    pub(crate) fn forget_counted(&self, client: &str, job: &str) {
        self.counted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(client.to_string(), job.to_string()));
    }

    /// A free repeat that gave no transcript is not used up.
    fn give_back_repeat(&self, client: &str, job: &str) {
        let mut m = self.counted.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = m.get_mut(&(client.to_string(), job.to_string())) {
            c.free_left = (c.free_left + 1).min(FREE_REPEATS);
        }
    }

    /// Forgets what is kept under the name of `client`.
    pub fn forget(&self, client: &str) {
        let mut l = self.ledger();
        if l.spent.remove(client).is_some() {
            self.save(&mut l, wall_ms());
        }
    }

    /// Writes the ledger to its file. Under the lock only the text is
    /// made; the file is written on a blocking thread (callers are async
    /// handlers and engines), or right here outside a runtime.
    fn save(&self, l: &mut Ledger, now_ms: u64) {
        l.spent.retain(|_, s| s.day >= s.period.index(now_ms) && s.ms > 0);
        let Some(path) = self.path.clone() else { return };
        l.version += 1;
        let version = l.version;
        let text = match serde_json::to_vec_pretty(&l.spent) {
            Ok(t) => t,
            Err(e) => return log::warn!("audio usage: {e}"),
        };
        let written = self.written.clone();
        let write = move || {
            let mut on_disk = written.lock().unwrap_or_else(|p| p.into_inner());
            // a later change may have been written first
            if *on_disk >= version {
                return;
            }
            let put = || -> std::io::Result<()> {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let tmp = path.with_extension("tmp");
                std::fs::write(&tmp, &text)?;
                std::fs::rename(tmp, &path)
            };
            match put() {
                Ok(()) => *on_disk = version,
                Err(e) => log::warn!("audio usage: {}: {e}", path.display()),
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => drop(rt.spawn_blocking(write)),
            Err(_) => write(),
        }
    }
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The error of a job beyond its client's daily audio; `retry_after_s` is
/// the time until the next day starts.
pub(crate) fn limit_reached(limit_ms: u64, now_ms: u64) -> ApiError {
    let minutes = (limit_ms / 1000).div_ceil(60);
    let left_s = (DAY_MS - now_ms % DAY_MS).div_ceil(1000);
    ApiError::new(
        ErrorCode::RateLimited,
        format!(
            "the daily audio limit of this client is used up ({minutes} min per day); \
             it starts anew at 00:00 UTC"
        ),
    )
    .with_retry(left_s.min(u32::MAX as u64) as u32)
}

/// The error of a cloud job that arrives while its allowance for the day
/// is used up: not a failed job but `429` with the time until the next day
/// in `retry_after_s`. The app reads it as "busy" and sends the upload
/// again later (a bridge upload stays in its mailbox), so the job runs on
/// the next day or as soon as there is room.
pub(crate) fn waits_for_tomorrow(what: &str, reason: &str, now_ms: u64) -> ApiError {
    let left_s = (DAY_MS - now_ms % DAY_MS).div_ceil(1000);
    ApiError::new(
        ErrorCode::RateLimited,
        format!("{what} is used up for today; the job waits and runs when it starts anew at 00:00 UTC"),
    )
    .with_retry(left_s.min(u32::MAX as u64) as u32)
    .with_param(reason)
}

/// What a job's count was made of, to take it back.
#[derive(Clone, Copy, Debug)]
struct Charged {
    /// Milliseconds counted under the client and the pool (0 for a free repeat).
    ms: u64,
    /// Counted as a free repeat of an earlier run, not on the ledger.
    repeat: bool,
}

/// One job's share of its client's audio allowance.
pub struct AudioMeter {
    usage: Arc<AudioUsage>,
    client: String,
    limit_ms: u64,
    period: Period,
    /// A key counted along with the client's, without a limit that fails
    /// the job: the global free budget (jobs wait at arrival instead).
    pool: Option<String>,
    /// A cloud client's job: beyond the allowance's rest it waits (see
    /// [`Period::waits`]) instead of failing for good.
    cloud: bool,
    /// What the processor bills at least per request; a shorter job is
    /// counted as this long.
    min_billed_ms: u64,
    /// (job id, SHA-256 of the audio): the same job with the same audio is
    /// counted once, see [`FREE_REPEATS`].
    repeat: Option<(String, [u8; 32])>,
    /// The job was counted; a second run of it is not counted again.
    charged: Mutex<Option<Charged>>,
}

impl std::fmt::Debug for AudioMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioMeter")
            .field("client", &self.client)
            .field("limit_ms", &self.limit_ms)
            .field("period", &self.period)
            .finish_non_exhaustive()
    }
}

impl AudioMeter {
    pub(crate) fn new(usage: Arc<AudioUsage>, client: &str, limit_secs: u64) -> Self {
        Self {
            usage,
            client: client.to_string(),
            limit_ms: limit_secs.saturating_mul(1000),
            period: Period::Day,
            pool: None,
            cloud: false,
            min_billed_ms: 0,
            repeat: None,
            charged: Mutex::new(None),
        }
    }

    /// The allowance counts over `period` instead of a day.
    pub(crate) fn with_period(mut self, period: Period) -> Self {
        self.period = period;
        self
    }

    /// Marks the job as a cloud client's: when its audio is longer than
    /// what is left of the allowance but would fit an empty one, it waits
    /// (`429` with `Retry-After`, or in the bridge mailbox) instead of
    /// ending as failed. Audio longer than a whole allowance can never run
    /// and still fails.
    pub(crate) fn with_cloud(mut self) -> Self {
        self.cloud = true;
        self
    }

    /// A job counts for at least `secs` seconds (the processor's minimum billing).
    pub(crate) fn with_min_billed(mut self, secs: u64) -> Self {
        self.min_billed_ms = secs.saturating_mul(1000);
        self
    }

    /// The job's identity for [`FREE_REPEATS`].
    pub(crate) fn with_repeat(mut self, job: &str, audio: [u8; 32]) -> Self {
        self.repeat = Some((job.to_string(), audio));
        self
    }

    /// The error for audio beyond the allowance's rest. `fits_empty`: the
    /// audio would be allowed on an unused allowance.
    fn over_the_rest(&self, fits_empty: bool, now_ms: u64) -> ApiError {
        match (self.cloud, fits_empty) {
            (false, _) => limit_reached(self.limit_ms, now_ms),
            (true, true) => self.period.waits(now_ms),
            (true, false) => {
                // no retry time: this recording never fits
                let mut e = limit_reached(self.limit_ms, now_ms);
                e.retry_after_s = None;
                e.message = format!(
                    "this recording is longer than the whole {} ({} min)",
                    self.period.what(),
                    (self.limit_ms / 1000).div_ceil(60)
                );
                e
            }
        }
    }

    /// Counts the job's audio under `key` as well.
    pub(crate) fn with_pool(mut self, key: &str) -> Self {
        self.pool = Some(key.to_string());
        self
    }

    fn pool_add(&self, ms: u64, now_ms: u64) {
        if let Some(p) = &self.pool {
            // a job that is running is not stopped by the budget: it can
            // end beyond it by one job per bucket at most, and the next
            // arrival waits
            let _ = self.usage.charge(p, ms, None, now_ms);
        }
    }

    fn charged(&self) -> MutexGuard<'_, Option<Charged>> {
        self.charged.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The error of a job that arrives when the allowance is used up.
    pub(crate) fn used_up(&self, now_ms: u64) -> Option<ApiError> {
        (self.usage.used_in(&self.client, self.period, now_ms) >= self.limit_ms)
            .then(|| self.over_the_rest(true, now_ms))
    }

    /// What the engine may decode of the client's allowance; `None` once
    /// this job is counted (it runs again and its audio is the same). A
    /// cloud job may be decoded up to a whole allowance, not just the rest:
    /// its length must be known to tell "waits" from "never fits".
    pub(crate) fn left_ms(&self, now_ms: u64) -> Option<u64> {
        if self.charged().is_some() {
            return None;
        }
        if self.cloud {
            return Some(self.limit_ms);
        }
        Some(
            self.limit_ms
                .saturating_sub(self.usage.used_in(&self.client, self.period, now_ms)),
        )
    }

    /// The job's audio is longer than what [`Self::left_ms`] allowed: counts
    /// the refused attempt and gives the error the job ends with. For a
    /// cloud job that limit is a whole allowance, so the audio never fits
    /// and it fails for good; for the others, the audio is longer than the
    /// rest.
    pub(crate) fn refuse(&self, now_ms: u64) -> ApiError {
        let _ = self
            .usage
            .charge_in(&self.client, self.period, u64::MAX, Some(self.limit_ms), now_ms);
        self.over_the_rest(false, now_ms)
    }

    /// Counts the job's audio once; a second call (the job runs again
    /// after it made way for a dictation) changes nothing. The same job id
    /// with the same audio as one counted before is a free repeat.
    pub(crate) fn charge(&self, secs: f64, now_ms: u64) -> Result<(), ApiError> {
        let mut charged = self.charged();
        if charged.is_some() {
            return Ok(());
        }
        if let Some((job, audio)) = &self.repeat
            && self.usage.free_repeat(&self.client, job, *audio, now_ms)
        {
            *charged = Some(Charged { ms: 0, repeat: true });
            return Ok(());
        }
        let ms = millis(secs).max(self.min_billed_ms);
        self.usage
            .charge_in(&self.client, self.period, ms, Some(self.limit_ms), now_ms)
            .map_err(|_| self.over_the_rest(ms <= self.limit_ms, now_ms))?;
        self.pool_add(ms, now_ms);
        self.note(now_ms);
        *charged = Some(Charged { ms, repeat: false });
        Ok(())
    }

    fn note(&self, now_ms: u64) {
        if let Some((job, audio)) = &self.repeat {
            self.usage.note_counted(&self.client, job, *audio, now_ms);
        }
    }

    /// The job ended as done with `secs` of audio: counts it now if its
    /// engine never said how long the audio is. A job that delivered a
    /// result has no free repeats left.
    pub(crate) fn done(&self, secs: f64, now_ms: u64) {
        let mut charged = self.charged();
        if charged.is_none() {
            let ms = millis(secs).max(self.min_billed_ms);
            if self.usage.charge_in(&self.client, self.period, ms, None, now_ms).is_ok() {
                self.pool_add(ms, now_ms);
                self.note(now_ms);
                *charged = Some(Charged { ms, repeat: false });
            }
        }
        if let Some((job, _)) = &self.repeat {
            self.usage.note_delivered(&self.client, job);
        }
    }

    /// No transcript came of the job: takes its count back, so that what
    /// was not delivered is not charged, and a later run counts afresh.
    /// Nothing happens for a job that was not counted.
    pub(crate) fn refund(&self, now_ms: u64) {
        let Some(c) = self.charged().take() else { return };
        if c.repeat {
            if let Some((job, _)) = &self.repeat {
                self.usage.give_back_repeat(&self.client, job);
            }
            return;
        }
        self.usage.refund(&self.client, self.period, c.ms, now_ms);
        if let Some(p) = &self.pool {
            self.usage.refund(p, Period::Day, c.ms, now_ms);
        }
        if let Some((job, _)) = &self.repeat {
            self.usage.forget_counted(&self.client, job);
        }
    }
}

impl AudioMeter {
    /// [`Self::refund`] for a failure after which the processor may have
    /// billed the audio (timeout, answer without a transcript): the count
    /// of one job id is given back at most [`MAX_GIVEN_BACK`] times. False:
    /// it stays counted and the caller fails the job for good.
    pub(crate) fn refund_limited(&self, now_ms: u64) -> bool {
        if let Some((job, _)) = &self.repeat
            && self.charged().is_some()
            && !self.usage.allow_give_back(&self.client, job, now_ms)
        {
            return false;
        }
        self.refund(now_ms);
        true
    }
}

fn millis(secs: f64) -> u64 {
    if secs.is_finite() && secs > 0.0 {
        (secs * 1000.0).ceil() as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOON: u64 = 20_000 * DAY_MS + DAY_MS / 2;
    /// Five minutes a day.
    const LIMIT: u64 = 300_000;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nurvoice-usage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_day_holds_only_its_limit_and_the_next_day_starts_empty() {
        let u = AudioUsage::in_memory();
        let limit = Some(LIMIT);
        u.charge("alex", 100_000, limit, NOON).unwrap();
        let e = u.charge("alex", 200_001, limit, NOON).unwrap_err();
        assert_eq!(e.code, ErrorCode::RateLimited);
        assert_eq!(e.retry_after_s, Some(12 * 3600));
        assert!(e.message.contains("5 min per day"), "{}", e.message);
        // the refused attempt counted as a minute; exactly the rest still
        // fits, and another client has its own day
        assert_eq!(u.used_ms("alex", NOON), 160_000);
        u.charge("alex", 140_000, limit, NOON).unwrap();
        u.charge("sam", LIMIT, limit, NOON).unwrap();
        assert_eq!(u.used_ms("alex", NOON), LIMIT);
        assert_eq!(u.used_ms("alex", NOON + DAY_MS), 0);
        u.charge("alex", LIMIT, limit, NOON + DAY_MS).unwrap();
        assert_eq!(u.used_ms("sam", NOON + DAY_MS), 0);
    }

    #[test]
    fn a_job_is_counted_once_however_often_it_runs() {
        let u = Arc::new(AudioUsage::in_memory());
        let m = AudioMeter::new(u.clone(), "alex", 300);
        assert_eq!(m.left_ms(NOON), Some(LIMIT));
        m.charge(45.0, NOON).unwrap();
        // it made way for a dictation and runs again, then ends as done:
        // its own audio is not what is left for it
        assert_eq!(m.left_ms(NOON), None);
        m.charge(45.0, NOON).unwrap();
        m.done(45.0, NOON);
        assert_eq!(u.used_ms("alex", NOON), 45_000);
        assert!(m.used_up(NOON).is_none());
    }

    #[test]
    fn attempts_beyond_the_rest_of_the_day_count_until_the_day_is_used_up() {
        let u = Arc::new(AudioUsage::in_memory());
        u.charge("alex", 45_000, Some(LIMIT), NOON).unwrap();
        let long = AudioMeter::new(u.clone(), "alex", 300);
        assert_eq!(long.left_ms(NOON), Some(255_000));
        assert_eq!(long.charge(256.0, NOON).unwrap_err().code, ErrorCode::RateLimited);
        assert_eq!(u.used_ms("alex", NOON), 105_000, "the attempt counts as a minute");
        // an engine that stopped decoding at the rest of the day says so
        let e = AudioMeter::new(u.clone(), "alex", 300).refuse(NOON);
        assert_eq!(e.code, ErrorCode::RateLimited);
        assert_eq!(u.used_ms("alex", NOON), 165_000);
        // what fits is still taken
        AudioMeter::new(u.clone(), "alex", 300).charge(15.0, NOON).unwrap();
        assert_eq!(u.used_ms("alex", NOON), 180_000);
        // never beyond the limit, however often
        for _ in 0..10 {
            AudioMeter::new(u.clone(), "alex", 300).refuse(NOON);
        }
        assert_eq!(u.used_ms("alex", NOON), LIMIT);
        assert!(AudioMeter::new(u.clone(), "alex", 300).used_up(NOON).is_some());
        assert_eq!(u.used_ms("sam", NOON), 0);
    }

    #[test]
    fn a_cloud_job_beyond_the_rest_waits_unless_it_never_fits() {
        let u = Arc::new(AudioUsage::in_memory());
        let cloud = || AudioMeter::new(u.clone(), "cloud/x", 300).with_cloud();
        u.charge("cloud/x", 100_000, Some(LIMIT), NOON).unwrap();
        // 250 s fit a day, not its rest
        let e = cloud().charge(250.0, NOON).unwrap_err();
        assert_eq!(e.code, ErrorCode::RateLimited);
        assert_eq!(e.retry_after_s, Some(12 * 3600));
        // the engine decodes up to a whole day, so its length is known
        // before the day's rest decides
        assert_eq!(cloud().left_ms(NOON), Some(LIMIT));
        // one that stopped even there is longer than a day: never fits,
        // whether or not the day is used
        assert_eq!(cloud().refuse(NOON).retry_after_s, None);
        // more than a whole day: no retry time, a failure for good
        let e = cloud().charge(301.0, NOON).unwrap_err();
        assert_eq!((e.code, e.retry_after_s), (ErrorCode::RateLimited, None));
        assert!(e.message.contains("5 min"), "{}", e.message);
        // untouched day and still too long: never fits
        let fresh = AudioMeter::new(u.clone(), "cloud/y", 300).with_cloud();
        assert_eq!(fresh.refuse(NOON).retry_after_s, None);
        assert!(fresh.refuse(NOON).message.contains("longer than the whole daily"));
        // an own client's error is as before
        let own = AudioMeter::new(u.clone(), "alex", 300);
        u.charge("alex", 100_000, Some(LIMIT), NOON).unwrap();
        assert_eq!(own.charge(250.0, NOON).unwrap_err().retry_after_s, Some(12 * 3600));
    }

    #[test]
    fn an_engine_that_names_no_length_is_counted_by_its_result() {
        let u = Arc::new(AudioUsage::in_memory());
        let m = AudioMeter::new(u.clone(), "alex", 60);
        m.done(90.0, NOON);
        assert_eq!(u.used_ms("alex", NOON), 90_000);
        let next = AudioMeter::new(u.clone(), "alex", 60);
        assert_eq!(next.used_up(NOON).unwrap().code, ErrorCode::RateLimited);
        next.refuse(NOON);
        assert_eq!(u.used_ms("alex", NOON), 90_000, "nothing is added beyond the limit");
        u.forget("alex");
        assert_eq!(u.used_ms("alex", NOON), 0);
    }

    #[test]
    fn the_ledger_survives_a_restart_and_drops_old_days() {
        let dir = dir("restart");
        let path = dir.join("usage.json");
        let u = AudioUsage::open(&path);
        u.charge("alex", 5_000, Some(LIMIT), NOON).unwrap();
        u.charge("sam", 7_000, Some(LIMIT), NOON).unwrap();
        let again = AudioUsage::open(&path);
        assert_eq!(again.used_ms("alex", NOON), 5_000);
        assert_eq!(again.used_ms("sam", NOON), 7_000);
        // the next day's first write leaves yesterday out
        again.charge("alex", 1_000, Some(LIMIT), NOON + DAY_MS).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sam"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_file_is_set_aside_and_refused_when_the_caller_wants_the_check() {
        let dir = dir("checked");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        // no file: a new ledger
        assert!(AudioUsage::open_checked(&path).is_ok());
        std::fs::write(&path, "{ \"alex\": { \"day\": ").unwrap();
        let err = AudioUsage::open_checked(&path).err().expect("must not start empty");
        assert!(err.contains("usage.json") && err.contains(".broken-"), "{err}");
        assert!(!path.exists(), "the broken file is set aside");
        let aside: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("usage.json.broken-"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        // the next start finds no file and goes on
        assert!(AudioUsage::open_checked(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_file_starts_empty_and_is_replaced_by_the_next_write() {
        let dir = dir("broken");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        std::fs::write(&path, "{ \"alex\": { \"day\": ").unwrap();
        let u = AudioUsage::open(&path);
        assert_eq!(u.used_ms("alex", NOON), 0);
        u.charge("alex", 5_000, Some(LIMIT), NOON).unwrap();
        assert_eq!(AudioUsage::open(&path).used_ms("alex", NOON), 5_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Inside a runtime the file is written on a blocking thread; whatever
    /// order those writes run in, the file ends up with the last change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writes_from_async_code_end_with_the_newest_state() {
        let dir = dir("async");
        let path = dir.join("usage.json");
        let u = AudioUsage::open(&path);
        for _ in 0..200 {
            u.charge("alex", 1_000, Some(LIMIT), NOON).unwrap();
        }
        let mut on_disk = 0;
        for _ in 0..500 {
            on_disk = AudioUsage::open(&path).used_ms("alex", NOON);
            if on_disk == 200_000 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(on_disk, 200_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn months_are_calendar_months_in_utc() {
        let day = |y: i64, m: u32, d: u32| days_from_civil(y, m, d) as u64 * DAY_MS;
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(days_from_civil(2028, 2, 29)), (2028, 2, 29));
        let jan = day(2027, 1, 15) + 12 * 3600_000;
        assert_eq!(Period::Month.secs_until_next(jan), Some((day(2027, 2, 1) - jan) / 1000));
        let dec = day(2026, 12, 31) + 23 * 3600_000;
        assert_eq!(Period::Month.secs_until_next(dec), Some(3600));
        assert_eq!(Period::Month.index(day(2027, 1, 1)), Period::Month.index(day(2027, 1, 31)));
        assert_eq!(Period::Month.index(day(2027, 2, 1)), Period::Month.index(day(2027, 1, 1)) + 1);
        assert_eq!(Period::Month.index(day(2027, 1, 1)), Period::Month.index(day(2026, 12, 1)) + 1);
        assert_eq!(Period::Total.index(day(2027, 1, 1)), 0);
        assert_eq!(Period::Total.secs_until_next(jan), None);
        assert_eq!(Period::Day.secs_until_next(jan), Some(12 * 3600));
    }

    #[test]
    fn a_month_resets_a_total_never_and_a_refused_attempt_wears_neither_down() {
        let u = AudioUsage::in_memory();
        let feb = days_from_civil(2027, 2, 10) as u64 * DAY_MS;
        let mar = days_from_civil(2027, 3, 1) as u64 * DAY_MS;
        u.charge_in("m", Period::Month, 50_000, Some(60_000), feb).unwrap();
        u.charge_in("t", Period::Total, 50_000, Some(60_000), feb).unwrap();
        // what does not fit is refused and not counted
        assert!(u.charge_in("m", Period::Month, 20_000, Some(60_000), feb).is_err());
        assert!(u.charge_in("t", Period::Total, 20_000, Some(60_000), feb).is_err());
        assert_eq!(u.used_in("m", Period::Month, feb), 50_000);
        assert_eq!(u.used_in("t", Period::Total, feb), 50_000);
        // the day's allowance of the same name is its own row kind
        assert_eq!(u.used_in("m", Period::Day, feb), 0);
        // next month: the month is empty, the total is not
        assert_eq!(u.used_in("m", Period::Month, mar), 0);
        assert_eq!(u.used_in("t", Period::Total, mar + 400 * DAY_MS), 50_000);
        u.refund("m", Period::Month, 20_000, feb);
        assert_eq!(u.used_in("m", Period::Month, feb), 30_000);
        u.refund("m", Period::Month, 99_000, mar);
        assert_eq!(u.used_in("m", Period::Month, feb), 30_000, "another month's refund changes nothing");
    }

    #[test]
    fn totals_and_months_survive_a_restart_and_a_write_in_a_later_period() {
        let dir = dir("periods");
        let path = dir.join("usage.json");
        let jan = days_from_civil(2027, 1, 20) as u64 * DAY_MS;
        let feb = days_from_civil(2027, 2, 2) as u64 * DAY_MS;
        let u = AudioUsage::open(&path);
        u.charge_in("trial", Period::Total, 9_000, None, jan).unwrap();
        u.charge_in("sub", Period::Month, 7_000, None, jan).unwrap();
        u.charge_in("dayrow", Period::Day, 5_000, None, jan).unwrap();
        let again = AudioUsage::open(&path);
        assert_eq!(again.used_in("trial", Period::Total, jan), 9_000);
        assert_eq!(again.used_in("sub", Period::Month, jan), 7_000);
        // a write in February drops January's month and day, never the total
        again.charge_in("other", Period::Day, 1_000, None, feb).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("trial") && !text.contains("\"sub\"") && !text.contains("dayrow"), "{text}");
        assert_eq!(AudioUsage::open(&path).used_in("trial", Period::Total, feb + 200 * DAY_MS), 9_000);
        // files written before periods existed have days only
        std::fs::write(&path, r#"{"old": {"day": 20000, "ms": 4000}}"#).unwrap();
        assert_eq!(AudioUsage::open(&path).used_in("old", Period::Day, 20_000 * DAY_MS), 4_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_job_id_with_the_same_audio_costs_once_with_two_free_repeats() {
        let u = Arc::new(AudioUsage::in_memory());
        let run = |job: &str, audio: u8| {
            let m = AudioMeter::new(u.clone(), "c", 1000).with_cloud().with_repeat(job, [audio; 32]);
            m.charge(40.0, NOON).unwrap();
            m
        };
        run("j1", 1);
        assert_eq!(u.used_ms("c", NOON), 40_000);
        run("j1", 1);
        run("j1", 1);
        assert_eq!(u.used_ms("c", NOON), 40_000, "two free repeats");
        run("j1", 1);
        assert_eq!(u.used_ms("c", NOON), 80_000, "the third repeat counts");
        // another job, other audio under the same id, another client
        run("j2", 1);
        run("j1", 2);
        assert_eq!(u.used_ms("c", NOON), 160_000);
        let other = AudioMeter::new(u.clone(), "d", 1000).with_cloud().with_repeat("j2", [1; 32]);
        other.charge(40.0, NOON).unwrap();
        assert_eq!(u.used_ms("d", NOON), 40_000);
        // a repeat is not counted twice within one run either
        let m = run("j3", 3);
        m.charge(40.0, NOON).unwrap();
        m.done(40.0, NOON);
        assert_eq!(u.used_ms("c", NOON), 200_000);
        // the memory ends after its keep time
        assert!(!u.free_repeat("c", "j3", [3; 32], NOON + REPEAT_KEEP_MS));
    }

    #[test]
    fn a_job_that_delivered_has_no_free_repeats() {
        let u = Arc::new(AudioUsage::in_memory());
        let meter = || AudioMeter::new(u.clone(), "c", 1000).with_cloud().with_repeat("j", [1; 32]);
        // no result yet: the repeat is free
        let m = meter();
        m.charge(40.0, NOON).unwrap();
        let again = meter();
        again.charge(40.0, NOON).unwrap();
        assert_eq!(u.used_ms("c", NOON), 40_000, "free while nothing was delivered");
        // the job ends as done: the next run counts
        again.done(40.0, NOON);
        let after = meter();
        after.charge(40.0, NOON).unwrap();
        assert_eq!(u.used_ms("c", NOON), 80_000, "counted after a result");
        // and the allowance is checked for it
        let tight = AudioMeter::new(u.clone(), "c", 100).with_cloud().with_repeat("j", [1; 32]);
        assert!(tight.charge(40.0, NOON).is_err());
    }

    #[test]
    fn the_count_of_one_job_id_is_given_back_twice_for_an_unsure_failure_then_stays() {
        let u = Arc::new(AudioUsage::in_memory());
        let meter = |job: &str| AudioMeter::new(u.clone(), "c", 1000).with_cloud().with_repeat(job, [1; 32]);
        for n in 0..MAX_GIVEN_BACK {
            let m = meter("j1");
            m.charge(40.0, NOON).unwrap();
            assert!(m.refund_limited(NOON), "give-back {n}");
            assert_eq!(u.used_ms("c", NOON), 0);
        }
        // the third failure of the same job id keeps the count
        let m = meter("j1");
        m.charge(40.0, NOON).unwrap();
        assert!(!m.refund_limited(NOON));
        assert_eq!(u.used_ms("c", NOON), 40_000);
        // another job id, and the plain refund, are not held to it
        let other = meter("j2");
        other.charge(40.0, NOON).unwrap();
        assert!(other.refund_limited(NOON));
        assert_eq!(u.used_ms("c", NOON), 40_000);
        // the memory ends after its keep time
        let later = meter("j1");
        later.charge(40.0, NOON + REPEAT_KEEP_MS).unwrap();
        assert!(later.refund_limited(NOON + REPEAT_KEEP_MS));
    }

    #[test]
    fn a_paid_repeat_does_not_refill_the_free_repeats() {
        let u = Arc::new(AudioUsage::in_memory());
        let run = |at: u64| {
            let m = AudioMeter::new(u.clone(), "c", 1000).with_cloud().with_repeat("j", [1; 32]);
            m.charge(40.0, at).unwrap();
        };
        run(NOON);
        run(NOON);
        run(NOON);
        assert_eq!(u.used_ms("c", NOON), 40_000, "two free repeats");
        run(NOON);
        assert_eq!(u.used_ms("c", NOON), 80_000, "the third repeat is paid");
        // the paid run left the counter at zero: the next ones are paid too
        run(NOON);
        run(NOON);
        assert_eq!(u.used_ms("c", NOON), 160_000);
        // after the keep time from the first counting it starts afresh
        let later = NOON + REPEAT_KEEP_MS;
        run(later);
        assert_eq!(u.used_ms("c", later), 40_000);
        run(later);
        assert_eq!(u.used_ms("c", later), 40_000, "free again");
    }

    #[test]
    fn what_was_not_delivered_is_given_back() {
        let u = Arc::new(AudioUsage::in_memory());
        let pool = "pool";
        let meter = |job: &str| {
            AudioMeter::new(u.clone(), "c", 1000)
                .with_cloud()
                .with_min_billed(10)
                .with_pool(pool)
                .with_repeat(job, [7; 32])
        };
        let m = meter("j");
        m.charge(3.0, NOON).unwrap();
        // the minimum billing counts, for the client and the pool
        assert_eq!((u.used_ms("c", NOON), u.used_ms(pool, NOON)), (10_000, 10_000));
        m.refund(NOON);
        assert_eq!((u.used_ms("c", NOON), u.used_ms(pool, NOON)), (0, 0));
        m.refund(NOON);
        assert_eq!(u.used_ms("c", NOON), 0, "a second refund changes nothing");
        // it counts afresh, in full: the refunded run left no free repeat behind
        let again = meter("j");
        again.charge(3.0, NOON).unwrap();
        assert_eq!(u.used_ms("c", NOON), 10_000);
        // a free repeat that gets no transcript keeps its repeat
        let repeat = meter("j");
        repeat.charge(3.0, NOON).unwrap();
        assert_eq!(u.used_ms("c", NOON), 10_000);
        repeat.refund(NOON);
        assert_eq!(u.used_ms("c", NOON), 10_000);
        for _ in 0..2 {
            let m = meter("j");
            m.charge(3.0, NOON).unwrap();
        }
        assert_eq!(u.used_ms("c", NOON), 10_000);
        meter("j").charge(3.0, NOON).unwrap();
        assert_eq!(u.used_ms("c", NOON), 20_000);
        // a job that was never counted has nothing to give back
        meter("never").refund(NOON);
        assert_eq!(u.used_ms("c", NOON), 20_000);
    }
}
