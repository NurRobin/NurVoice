use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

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
        if runs.active == 1 {
            runs.list
                .retain(|(_, end)| end.is_none_or(|end| now.saturating_duration_since(end) < MEMORY));
            runs.list.push_back((now, None));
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

    /// Whether a reading that measured this interval can contain our load.
    pub(crate) fn ran(&self, from: Instant, to: Instant) -> bool {
        let list = &self.runs().list;
        list.iter()
            .any(|&(start, end)| start < to && end.is_none_or(|end| end > from))
    }

    /// The part of an interval that was not ours.
    pub(crate) fn others(&self, from: Instant, to: Instant) -> Duration {
        let own: Duration = self
            .runs()
            .list
            .iter()
            .map(|&(start, end)| {
                end.map_or(to, |end| to.min(end))
                    .saturating_duration_since(start.max(from))
            })
            .sum();
        to.saturating_duration_since(from).saturating_sub(own)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_runs_are_one_and_old_ones_are_dropped() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let own = OwnLoad::default();
        own.begin_at(at(10));
        own.begin_at(at(11));
        own.end_at(at(12));
        assert!(own.ran(at(499), at(500)), "the outer run is still going");
        assert_eq!(own.others(at(0), at(20)), Duration::from_secs(10));
        own.end_at(at(20));
        assert!(!own.ran(at(9), at(10)) && own.ran(at(19), at(40)) && !own.ran(at(20), at(40)));
        own.begin_at(at(21));
        own.end_at(at(30));
        assert_eq!(own.others(at(0), at(100)), Duration::from_secs(81));
        assert_eq!(own.others(at(15), at(25)), Duration::from_secs(1));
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
