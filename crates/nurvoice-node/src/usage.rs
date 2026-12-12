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
//! The ledger holds client ids and milliseconds, nothing of the audio. With
//! a path it survives a restart; days that are over are dropped on the next
//! write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use nurvoice_proto::api::{ApiError, ErrorCode};
use serde::{Deserialize, Serialize};

const DAY_MS: u64 = 24 * 3600 * 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Spent {
    /// Days since the Unix epoch (UTC).
    day: u64,
    ms: u64,
}

/// What each limited client used today.
#[derive(Debug, Default)]
pub struct AudioUsage {
    path: Option<PathBuf>,
    spent: Mutex<BTreeMap<String, Spent>>,
}

impl AudioUsage {
    /// A ledger that is gone with the process.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// The ledger at `path`; a missing or unreadable file starts empty.
    pub fn open(path: &Path) -> Self {
        let spent = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path: Some(path.to_path_buf()),
            spent: Mutex::new(spent),
        }
    }

    fn map(&self) -> MutexGuard<'_, BTreeMap<String, Spent>> {
        self.spent.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Milliseconds of audio `client` used on the day of `now_ms`.
    pub fn used_ms(&self, client: &str, now_ms: u64) -> u64 {
        let day = now_ms / DAY_MS;
        self.map()
            .get(client)
            .filter(|s| s.day == day)
            .map_or(0, |s| s.ms)
    }

    /// Counts `ms` for `client` unless that goes beyond `limit_ms`. `None`
    /// as the limit counts in any case.
    pub(crate) fn charge(
        &self,
        client: &str,
        ms: u64,
        limit_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<(), ApiError> {
        let day = now_ms / DAY_MS;
        let mut m = self.map();
        let used = m.get(client).filter(|s| s.day == day).map_or(0, |s| s.ms);
        if let Some(limit) = limit_ms
            && used.saturating_add(ms) > limit
        {
            return Err(limit_reached(limit, now_ms));
        }
        m.insert(
            client.to_string(),
            Spent {
                day,
                ms: used.saturating_add(ms),
            },
        );
        self.save(&mut m, day);
        Ok(())
    }

    /// Forgets what is kept under the name of `client`.
    pub fn forget(&self, client: &str) {
        let mut m = self.map();
        if m.remove(client).is_some() {
            let today = m.values().map(|s| s.day).max().unwrap_or(0);
            self.save(&mut m, today);
        }
    }

    fn save(&self, m: &mut BTreeMap<String, Spent>, today: u64) {
        m.retain(|_, s| s.day >= today && s.ms > 0);
        let Some(path) = &self.path else { return };
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(m).map_err(std::io::Error::other)?)?;
            std::fs::rename(tmp, path)
        };
        if let Err(e) = write() {
            log::warn!("audio usage: {}: {e}", path.display());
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

/// One job's share of its client's daily audio.
pub struct AudioMeter {
    usage: Arc<AudioUsage>,
    client: String,
    limit_ms: u64,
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
            charged: Mutex::new(false),
        }
    }

    fn charged(&self) -> MutexGuard<'_, bool> {
        self.charged.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The error of a job that arrives when the day's audio is used up.
    pub(crate) fn used_up(&self, now_ms: u64) -> Option<ApiError> {
        (self.usage.used_ms(&self.client, now_ms) >= self.limit_ms)
            .then(|| limit_reached(self.limit_ms, now_ms))
    }

    /// Counts the job's audio once; a second call (the job runs again
    /// after it made way for a dictation) changes nothing.
    pub(crate) fn charge(&self, secs: f64, now_ms: u64) -> Result<(), ApiError> {
        let mut charged = self.charged();
        if *charged {
            return Ok(());
        }
        self.usage
            .charge(&self.client, millis(secs), Some(self.limit_ms), now_ms)?;
        *charged = true;
        Ok(())
    }

    /// The job ended as done with `secs` of audio: counts it now if its
    /// engine never said how long the audio is.
    pub(crate) fn done(&self, secs: f64, now_ms: u64) {
        let mut charged = self.charged();
        if !*charged && self.usage.charge(&self.client, millis(secs), None, now_ms).is_ok() {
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

    #[test]
    fn a_day_holds_only_its_limit_and_the_next_day_starts_empty() {
        let u = AudioUsage::in_memory();
        let limit = Some(60_000);
        u.charge("alex", 40_000, limit, NOON).unwrap();
        let e = u.charge("alex", 20_001, limit, NOON).unwrap_err();
        assert_eq!(e.code, ErrorCode::RateLimited);
        assert_eq!(e.retry_after_s, Some(12 * 3600));
        assert!(e.message.contains("1 min per day"), "{}", e.message);
        // exactly the rest still fits, and another client has its own day
        u.charge("alex", 20_000, limit, NOON).unwrap();
        u.charge("sam", 60_000, limit, NOON).unwrap();
        assert_eq!(u.used_ms("alex", NOON), 60_000);
        assert_eq!(u.used_ms("alex", NOON + DAY_MS), 0);
        u.charge("alex", 60_000, limit, NOON + DAY_MS).unwrap();
        assert_eq!(u.used_ms("sam", NOON + DAY_MS), 0);
    }

    #[test]
    fn a_job_is_counted_once_however_often_it_runs() {
        let u = Arc::new(AudioUsage::in_memory());
        let m = AudioMeter::new(u.clone(), "alex", 60);
        m.charge(45.0, NOON).unwrap();
        // it made way for a dictation and runs again, then ends as done
        m.charge(45.0, NOON).unwrap();
        m.done(45.0, NOON);
        assert_eq!(u.used_ms("alex", NOON), 45_000);
        assert!(m.used_up(NOON).is_none());

        let next = AudioMeter::new(u.clone(), "alex", 60);
        assert_eq!(next.charge(30.0, NOON).unwrap_err().code, ErrorCode::RateLimited);
        assert_eq!(u.used_ms("alex", NOON), 45_000, "a refused job counts nothing");
        next.charge(15.0, NOON).unwrap();
        assert!(next.used_up(NOON).is_some());
    }

    #[test]
    fn an_engine_that_names_no_length_is_counted_by_its_result() {
        let u = Arc::new(AudioUsage::in_memory());
        let m = AudioMeter::new(u.clone(), "alex", 60);
        m.done(90.0, NOON);
        assert_eq!(u.used_ms("alex", NOON), 90_000);
        let e = AudioMeter::new(u.clone(), "alex", 60).used_up(NOON).unwrap();
        assert_eq!(e.code, ErrorCode::RateLimited);
        u.forget("alex");
        assert_eq!(u.used_ms("alex", NOON), 0);
    }

    #[test]
    fn the_ledger_survives_a_restart_and_drops_old_days() {
        let dir = std::env::temp_dir().join(format!("nurvoice-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("usage.json");
        let u = AudioUsage::open(&path);
        u.charge("alex", 5_000, Some(60_000), NOON).unwrap();
        u.charge("sam", 7_000, Some(60_000), NOON).unwrap();
        let again = AudioUsage::open(&path);
        assert_eq!(again.used_ms("alex", NOON), 5_000);
        assert_eq!(again.used_ms("sam", NOON), 7_000);
        // the next day's first write leaves yesterday out
        again.charge("alex", 1_000, Some(60_000), NOON + DAY_MS).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sam"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
