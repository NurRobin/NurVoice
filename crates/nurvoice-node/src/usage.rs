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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use nurvoice_proto::api::{ApiError, ErrorCode};
use serde::{Deserialize, Serialize};

const DAY_MS: u64 = 24 * 3600 * 1000;

/// What a job refused for its length counts as (or what is left of the
/// day, if that is less).
pub const REFUSED_COUNTS_MS: u64 = 60 * 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Spent {
    /// Days since the Unix epoch (UTC).
    day: u64,
    ms: u64,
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
}

impl AudioUsage {
    /// A ledger that is gone with the process.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The ledger at `path`. Without the file it starts empty; so it does
    /// with a file that cannot be read, which is said in the log: every
    /// client's day then starts anew.
    pub fn open(path: &Path) -> Self {
        let spent = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!(
                    "audio usage: {} is not readable ({e}); every client's day starts anew",
                    path.display()
                );
                BTreeMap::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                log::warn!(
                    "audio usage: {}: {e}; every client's day starts anew",
                    path.display()
                );
                BTreeMap::new()
            }
        };
        Self {
            path: Some(path.to_path_buf()),
            ledger: Mutex::new(Ledger { spent, version: 0 }),
            written: Arc::default(),
        }
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Milliseconds of audio `client` used on the day of `now_ms`.
    pub fn used_ms(&self, client: &str, now_ms: u64) -> u64 {
        let day = now_ms / DAY_MS;
        self.ledger()
            .spent
            .get(client)
            .filter(|s| s.day == day)
            .map_or(0, |s| s.ms)
    }

    /// Counts `ms` for `client` unless that goes beyond `limit_ms`; then
    /// the refused attempt counts instead ([`REFUSED_COUNTS_MS`]). `None`
    /// as the limit counts in any case.
    pub(crate) fn charge(
        &self,
        client: &str,
        ms: u64,
        limit_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<(), ApiError> {
        let day = now_ms / DAY_MS;
        let mut l = self.ledger();
        let used = l
            .spent
            .get(client)
            .filter(|s| s.day == day)
            .map_or(0, |s| s.ms);
        let (counted, refused) = match limit_ms {
            Some(limit) if used.saturating_add(ms) > limit => (
                used.saturating_add(REFUSED_COUNTS_MS).min(limit.max(used)),
                Some(limit_reached(limit, now_ms)),
            ),
            _ => (used.saturating_add(ms), None),
        };
        if counted != used {
            l.spent
                .insert(client.to_string(), Spent { day, ms: counted });
            self.save(&mut l, day);
        }
        refused.map_or(Ok(()), Err)
    }

    /// Forgets what is kept under the name of `client`.
    pub fn forget(&self, client: &str) {
        let mut l = self.ledger();
        if l.spent.remove(client).is_some() {
            let today = l.spent.values().map(|s| s.day).max().unwrap_or(0);
            self.save(&mut l, today);
        }
    }

    /// Writes the ledger to its file. Under the lock only the text is
    /// made; the file is written on a blocking thread (callers are async
    /// handlers and engines), or right here outside a runtime.
    fn save(&self, l: &mut Ledger, today: u64) {
        l.spent.retain(|_, s| s.day >= today && s.ms > 0);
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

/// One job's share of its client's daily audio.
pub struct AudioMeter {
    usage: Arc<AudioUsage>,
    client: String,
    limit_ms: u64,
    /// A key counted along with the client's, without a limit that fails
    /// the job: the global free budget (jobs wait at arrival instead).
    pool: Option<String>,
    /// A cloud client's job: beyond the day's rest it waits (see
    /// [`waits_for_tomorrow`]) instead of failing for good.
    cloud: bool,
    /// The job was counted; a second run of it is not counted again.
    charged: Mutex<bool>,
}

impl std::fmt::Debug for AudioMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioMeter")
            .field("client", &self.client)
            .field("limit_ms", &self.limit_ms)
            .finish_non_exhaustive()
    }
}

impl AudioMeter {
    pub(crate) fn new(usage: Arc<AudioUsage>, client: &str, limit_secs: u64) -> Self {
        Self {
            usage,
            client: client.to_string(),
            limit_ms: limit_secs.saturating_mul(1000),
            pool: None,
            cloud: false,
            charged: Mutex::new(false),
        }
    }

    /// Marks the job as a cloud client's: when its audio is longer than
    /// what is left of the day but would fit an empty day, it waits for
    /// the next day (`429` with `Retry-After`, or in the bridge mailbox)
    /// instead of ending as failed. Audio longer than a whole day's
    /// allowance can never run and still fails.
    pub(crate) fn with_cloud(mut self) -> Self {
        self.cloud = true;
        self
    }

    /// The error for audio beyond the day's rest. `fits_empty_day`: the
    /// audio would be allowed on a day without any use.
    fn over_the_rest(&self, fits_empty_day: bool, now_ms: u64) -> ApiError {
        match (self.cloud, fits_empty_day) {
            (false, _) => limit_reached(self.limit_ms, now_ms),
            (true, true) => waits_for_tomorrow("the rest of this account's allowance", crate::cloud::WAIT_DAILY, now_ms),
            (true, false) => {
                // no retry time: this recording never fits
                let mut e = limit_reached(self.limit_ms, now_ms);
                e.retry_after_s = None;
                e.message = format!(
                    "this recording is longer than the daily audio allowance ({} min)",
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

    fn charged(&self) -> MutexGuard<'_, bool> {
        self.charged.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The error of a job that arrives when the day's audio is used up.
    pub(crate) fn used_up(&self, now_ms: u64) -> Option<ApiError> {
        (self.usage.used_ms(&self.client, now_ms) >= self.limit_ms)
            .then(|| self.over_the_rest(true, now_ms))
    }

    /// What the engine may decode of the client's day; `None` once this job
    /// is counted (it runs again and its audio is the same). A cloud job
    /// may be decoded up to a whole day's allowance, not just the rest: its
    /// length must be known to tell "waits for tomorrow" from "never fits".
    pub(crate) fn left_ms(&self, now_ms: u64) -> Option<u64> {
        if *self.charged() {
            return None;
        }
        if self.cloud {
            return Some(self.limit_ms);
        }
        Some(
            self.limit_ms
                .saturating_sub(self.usage.used_ms(&self.client, now_ms)),
        )
    }

    /// The job's audio is longer than what [`Self::left_ms`] allowed: counts
    /// the refused attempt and gives the error the job ends with. For a
    /// cloud job that limit is a whole day, so the audio never fits and it
    /// fails for good; for the others, the audio is longer than the rest of
    /// the day.
    pub(crate) fn refuse(&self, now_ms: u64) -> ApiError {
        let _ = self
            .usage
            .charge(&self.client, u64::MAX, Some(self.limit_ms), now_ms);
        self.over_the_rest(false, now_ms)
    }

    /// Counts the job's audio once; a second call (the job runs again
    /// after it made way for a dictation) changes nothing.
    pub(crate) fn charge(&self, secs: f64, now_ms: u64) -> Result<(), ApiError> {
        let mut charged = self.charged();
        if *charged {
            return Ok(());
        }
        let ms = millis(secs);
        self.usage
            .charge(&self.client, ms, Some(self.limit_ms), now_ms)
            .map_err(|_| self.over_the_rest(ms <= self.limit_ms, now_ms))?;
        self.pool_add(millis(secs), now_ms);
        *charged = true;
        Ok(())
    }

    /// The job ended as done with `secs` of audio: counts it now if its
    /// engine never said how long the audio is.
    pub(crate) fn done(&self, secs: f64, now_ms: u64) {
        let mut charged = self.charged();
        if !*charged && self.usage.charge(&self.client, millis(secs), None, now_ms).is_ok() {
            self.pool_add(millis(secs), now_ms);
            *charged = true;
        }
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
        assert!(fresh.refuse(NOON).message.contains("longer than the daily"));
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
}
