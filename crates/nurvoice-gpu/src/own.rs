use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// A reading averages up to one second and the newest one can be another
/// second old, plus some clock skew between driver and process.
const SETTLE: Duration = Duration::from_millis(2250);
/// Clock skew at the start of a run.
#[cfg(any(test, all(feature = "probe", target_os = "linux")))]
const LEAD: Duration = Duration::from_millis(250);
/// Evidence from before a run is not carried any further than this.
pub(crate) const MEMORY: Duration = Duration::from_secs(600);

/// When NurVoice itself kept the GPU busy: loading a model, transcribing or
/// a local AI model. A high reading from such a time says nothing about other
/// programs. It is neither foreign load nor proof of an idle GPU.
///
/// Clones share one record.
#[derive(Clone, Debug, Default)]
pub struct OwnLoad(Arc<Mutex<Runs>>);

#[derive(Debug, Default)]
struct Runs {
    active: usize,
    /// Start and end, oldest first and never overlapping. No end: running.
    list: VecDeque<(Instant, Option<Instant>)>,
}

/// The GPU counts as used by NurVoice until this is dropped.
#[derive(Debug)]
pub struct OwnRun(OwnLoad);

impl Drop for OwnRun {
    fn drop(&mut self) {
        self.0.end_at(Instant::now());
    }
}

impl OwnLoad {
    /// The record of this process, which uses only one GPU.
    pub fn shared() -> Self {
        static SHARED: LazyLock<OwnLoad> = LazyLock::new(OwnLoad::default);
        SHARED.clone()
    }

    pub fn begin(&self) -> OwnRun {
        self.begin_at(Instant::now());
        OwnRun(self.clone())
    }

    fn runs(&self) -> std::sync::MutexGuard<'_, Runs> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn begin_at(&self, now: Instant) {
        let mut runs = self.runs();
        runs.active += 1;
        if runs.active > 1 {
            return;
        }
        runs.list
            .retain(|(_, end)| end.is_none_or(|end| now.saturating_duration_since(end) < MEMORY));
        // No reading between two runs this close could be told from their load.
        match runs.list.back_mut() {
            Some((_, end)) if end.is_some_and(|end| now < end + SETTLE) => *end = None,
            _ => runs.list.push_back((now, None)),
        }
    }

    pub(crate) fn end_at(&self, now: Instant) {
        let mut runs = self.runs();
        runs.active -= 1;
        if runs.active == 0
            && let Some((_, end)) = runs.list.back_mut()
        {
            *end = Some(now);
        }
    }

    /// Whether a reading taken at `at` can contain load of a run.
    #[cfg(any(test, all(feature = "probe", target_os = "linux")))]
    pub(crate) fn covers(&self, at: Instant) -> bool {
        let covered =
            |&(start, end): &(Instant, Option<Instant>)| start <= at + LEAD && end.is_none_or(|end| at < end + SETTLE);
        self.runs().list.iter().any(covered)
    }

    /// When a reading can be free of our load again, `None` if it is now.
    pub(crate) fn clear_at(&self, now: Instant) -> Option<Instant> {
        let end = self.runs().list.back()?.1.unwrap_or(now) + SETTLE;
        (now < end).then_some(end)
    }

    /// Whether a run fell into this interval, without any margin.
    pub(crate) fn ran(&self, from: Instant, to: Instant) -> bool {
        self.runs()
            .list
            .iter()
            .any(|&(start, end)| start < to && end.is_none_or(|end| end > from))
    }

    /// Time since `at` during which a reading could show other programs.
    pub(crate) fn others_since(&self, at: Instant, now: Instant) -> Duration {
        let own: Duration = self
            .runs()
            .list
            .iter()
            .map(|&(start, end)| {
                end.map_or(now, |end| now.min(end + SETTLE))
                    .saturating_duration_since(start.max(at))
            })
            .sum();
        now.saturating_duration_since(at).saturating_sub(own)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_and_overlapping_runs_are_one_and_old_ones_are_dropped() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let own = OwnLoad::default();
        own.begin_at(at(10));
        own.begin_at(at(11));
        own.end_at(at(12));
        assert!(own.covers(at(500)), "the outer run is still going");
        assert_eq!(own.others_since(at(0), at(20)), Duration::from_secs(10));
        own.end_at(at(20));
        own.begin_at(at(21));
        own.end_at(at(30));
        assert_eq!(own.runs().list.len(), 1);
        assert!(!own.covers(at(9)) && own.covers(at(32)) && !own.covers(at(33)));
        assert!(own.ran(at(29), at(40)) && !own.ran(at(30), at(40)));
        assert_eq!(own.others_since(at(0), at(100)), Duration::from_secs(80) - SETTLE);
        assert_eq!(own.clear_at(at(31)), Some(at(30) + SETTLE));
        assert_eq!(own.clear_at(at(33)), None);
        own.begin_at(at(700));
        assert_eq!(own.runs().list.len(), 1);
    }

    #[test]
    fn a_run_ends_with_its_guard() {
        let own = OwnLoad::default();
        let run = own.begin();
        assert_eq!(own.runs().active, 1);
        drop(run);
        assert_eq!(own.runs().active, 0);
        assert!(own.runs().list[0].1.is_some());
    }
}
