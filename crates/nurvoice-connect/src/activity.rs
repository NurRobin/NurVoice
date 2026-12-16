//! Join the phone's ActivityKit token and the node's final alerts in either
//! order. Only the recorder's current activity is live on a device.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nurvoice_proto::api::{JobId, JobState};

use crate::store::HandleKey;

pub(crate) const MAX_JOBS: usize = 32;
const LIFETIME: Duration = Duration::from_secs(8 * 3600);
const LATE_TOKEN: Duration = Duration::from_secs(120);

pub(crate) enum Event {
    Bind(String, Vec<JobId>),
    Finished(JobId, JobState),
}

#[derive(Default)]
struct Device {
    pending: Option<(Instant, String, Vec<JobId>)>,
    recent: Vec<(Instant, JobId, JobState)>,
}

impl Device {
    fn expire(&mut self, now: Instant) {
        if self.pending.as_ref().is_some_and(|p| p.0 <= now) {
            self.pending = None;
        }
        self.recent.retain(|(until, ..)| *until > now);
    }

    fn apply(&mut self, event: Event, now: Instant) -> Option<(String, JobState)> {
        self.expire(now);
        match event {
            Event::Bind(token, mut jobs) => {
                // A rotation must not resurrect already completed tracks.
                if let Some((_, _, waiting)) = &self.pending
                    && waiting.iter().all(|id| jobs.contains(id))
                {
                    jobs.clone_from(waiting);
                }
                self.pending = Some((now + LIFETIME, token, jobs));
            }
            Event::Finished(job, state) => {
                if self.recent.len() == MAX_JOBS {
                    self.recent.remove(0);
                }
                self.recent.push((now + LATE_TOKEN, job, state));
            }
        }
        let (_, _, jobs) = self.pending.as_mut()?;
        let mut result = JobState::Done;
        self.recent.retain(|&(_, job, state)| {
            if !jobs.contains(&job) {
                return true;
            }
            jobs.retain(|j| *j != job);
            if state == JobState::Failed {
                result = state;
            }
            false
        });
        if jobs.is_empty() || result == JobState::Failed {
            let (_, token, _) = self.pending.take()?;
            return Some((token, result));
        }
        None
    }
}

pub(crate) struct Activities {
    devices: HashMap<HandleKey, Device>,
    sweep: Instant,
    limit: usize,
}

impl Activities {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            devices: HashMap::new(),
            sweep: Instant::now(),
            limit: limit.max(1),
        }
    }

    pub(crate) fn apply(
        &mut self,
        key: HandleKey,
        event: Event,
        now: Instant,
    ) -> Option<(String, JobState)> {
        if now >= self.sweep {
            self.devices.retain(|_, d| {
                d.expire(now);
                d.pending.is_some() || !d.recent.is_empty()
            });
            self.sweep = now + Duration::from_secs(60);
        }
        if self.devices.len() >= self.limit && !self.devices.contains_key(&key) {
            return None;
        }
        self.devices.entry(key).or_default().apply(event, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Event::*;
    use JobState::{Done, Failed};

    #[test]
    fn rotation_and_out_of_order_tracks() {
        let mut a = Activities::new(10);
        let t = Instant::now();
        let (j, k) = (JobId::new(), JobId::new());
        let key = [0; 32];
        assert_eq!(a.apply(key, Finished(j, Done), t), None);
        assert_eq!(a.apply(key, Bind("old".into(), vec![j, k]), t), None);
        assert_eq!(a.apply(key, Bind("new".into(), vec![j, k]), t), None);
        assert_eq!(a.apply([1; 32], Finished(k, Failed), t), None);
        assert_eq!(
            a.apply(key, Finished(k, Done), t),
            Some(("new".into(), Done))
        );
        assert_eq!(a.apply(key, Finished(k, Done), t), None);
    }

    #[test]
    fn replacing_an_activity_does_not_finish_the_new_recording() {
        let mut a = Activities::new(1);
        let t = Instant::now();
        let (old, new) = (JobId::new(), JobId::new());
        let key = [0; 32];
        assert_eq!(a.apply(key, Bind("old".into(), vec![old]), t), None);
        assert_eq!(a.apply(key, Bind("new".into(), vec![new]), t), None);
        assert_eq!(a.apply(key, Finished(old, Done), t), None);
        assert_eq!(
            a.apply(key, Finished(new, Failed), t),
            Some(("new".into(), Failed))
        );
    }

    #[test]
    fn expiry_and_late_token() {
        let mut a = Activities::new(1);
        let t = Instant::now();
        let j = JobId::new();
        let key = [0; 32];
        let bind = || Bind("x".into(), vec![j]);
        assert_eq!(a.apply(key, Finished(j, Done), t), None);
        assert_eq!(a.apply(key, bind(), t + LATE_TOKEN), None);
        let later = t + LATE_TOKEN + LIFETIME;
        assert_eq!(a.apply(key, Finished(j, Failed), later), None);
        assert_eq!(a.apply(key, bind(), later), Some(("x".into(), Failed)));
    }
}
