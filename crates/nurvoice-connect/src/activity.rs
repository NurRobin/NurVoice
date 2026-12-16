//! Join the phone's ActivityKit token and the node's final alerts in either
//! order. Only the recorder's current activity is live on a device.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use nurvoice_proto::api::{JobId, JobState};

use crate::store::HandleKey;

pub(crate) const MAX_JOBS: usize = 32;
pub(crate) const LIFETIME: Duration = Duration::from_secs(8 * 3600);
const MAX_END_TOKENS: usize = 3;
const LATE_TOKEN: Duration = Duration::from_secs(120);

pub(crate) enum Event {
    Bind(String, Vec<JobId>),
    Finished(JobId, JobState),
}

struct Binding {
    until: Instant,
    token: String,
    jobs: Vec<JobId>,
    waiting: Vec<JobId>,
    terminal: Option<JobState>,
    attempted: Vec<[u8; 32]>,
}

#[derive(Default)]
struct Device {
    binding: Option<Binding>,
    recent: Vec<(Instant, JobId, JobState)>,
}

impl Device {
    fn next_expiry(&self) -> Option<Instant> {
        self.binding
            .iter()
            .map(|b| b.until)
            .chain(self.recent.first().map(|r| r.0))
            .min()
    }

    fn expire(&mut self, now: Instant) {
        if self.binding.as_ref().is_some_and(|b| b.until <= now) {
            self.binding = None;
        }
        self.recent.retain(|(until, ..)| *until > now);
    }

    fn apply(&mut self, event: Event, now: Instant) -> Option<(String, JobState)> {
        match event {
            Event::Bind(token, jobs) => {
                if let Some(b) = &mut self.binding
                    && (b.token == token || jobs.iter().any(|id| b.jobs.contains(id)))
                {
                    // The phone may now list only the still-open tracks. Neither
                    // a shorter list nor token rotation extends the deadline.
                    if let Some(state) = b.terminal {
                        return Some((token, state));
                    }
                    b.token = token;
                    b.waiting.retain(|id| jobs.contains(id));
                    for id in jobs {
                        if !b.jobs.contains(&id) && b.jobs.len() < MAX_JOBS {
                            b.jobs.push(id);
                            b.waiting.push(id);
                        }
                    }
                } else {
                    self.binding = Some(Binding {
                        until: now + LIFETIME,
                        token,
                        waiting: jobs.clone(),
                        jobs,
                        terminal: None,
                        attempted: Vec::new(),
                    });
                }
            }
            Event::Finished(job, state) => {
                if self.binding.as_ref().is_some_and(|b| {
                    b.jobs.contains(&job) && (b.terminal.is_some() || !b.waiting.contains(&job))
                }) || self.recent.iter().any(|(_, id, _)| *id == job)
                {
                    return None;
                }
                if self.recent.len() == MAX_JOBS {
                    self.recent.remove(0);
                }
                self.recent.push((now + LATE_TOKEN, job, state));
            }
        }
        let b = self.binding.as_mut()?;
        if b.terminal.is_some() {
            return None;
        }
        let mut result = JobState::Done;
        self.recent.retain(|&(until, job, state)| {
            if !b.waiting.contains(&job) {
                return true;
            }
            b.waiting.retain(|j| *j != job);
            if state == JobState::Failed {
                result = state;
            }
            if b.waiting.is_empty() || state == JobState::Failed {
                b.until = b.until.min(until);
            }
            false
        });
        if b.waiting.is_empty() || result == JobState::Failed {
            b.terminal = Some(result);
            b.until = b.until.min(now + LATE_TOKEN);
            return Some((b.token.clone(), result));
        }
        None
    }
}

#[derive(Debug)]
pub(crate) enum Limit {
    Full,
    Rotations(Duration),
}

pub(crate) fn fingerprint(token: &str) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
    digest.as_ref().try_into().expect("SHA-256")
}

pub(crate) struct Activities {
    devices: HashMap<HandleKey, Device>,
    expiries: BTreeSet<(Instant, HandleKey)>,
    limit: usize,
}

impl Activities {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            devices: HashMap::new(),
            expiries: BTreeSet::new(),
            limit: limit.max(1),
        }
    }

    pub(crate) fn remove(&mut self, key: &HandleKey) {
        if let Some(device) = self.devices.remove(key)
            && let Some(until) = device.next_expiry()
        {
            self.expiries.remove(&(until, *key));
        }
    }

    /// One deadline per device, so even a health check can reap expired
    /// entries without scanning the entire table.
    pub(crate) fn prune(&mut self, now: Instant) {
        while let Some(&(until, key)) = self.expiries.first()
            && until <= now
        {
            self.expiries.pop_first();
            let device = self.devices.get_mut(&key).expect("indexed device");
            device.expire(now);
            if let Some(next) = device.next_expiry() {
                self.expiries.insert((next, key));
            } else {
                self.devices.remove(&key);
            }
        }
    }

    pub(crate) fn apply(
        &mut self,
        key: HandleKey,
        event: Event,
        now: Instant,
    ) -> Result<Option<(String, JobState)>, Limit> {
        self.prune(now);
        if self.devices.len() >= self.limit && !self.devices.contains_key(&key) {
            return Err(Limit::Full);
        }
        let device = self.devices.entry(key).or_default();
        if let Some(old) = device.next_expiry() {
            self.expiries.remove(&(old, key));
        }
        let end = device.apply(event, now);
        self.expiries
            .insert((device.next_expiry().expect("binding or completion"), key));
        // Bound each completion before touching the gateway-wide token budget.
        if let Some((token, _)) = &end {
            let b = device.binding.as_mut().expect("terminal binding");
            let id = fingerprint(token);
            if b.attempted.contains(&id) {
                return Ok(None);
            }
            if b.attempted.len() >= MAX_END_TOKENS {
                return Err(Limit::Rotations(b.until.saturating_duration_since(now)));
            }
            b.attempted.push(id);
        }
        Ok(end)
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
        assert_eq!(a.apply(key, Finished(j, Done), t).unwrap(), None);
        assert_eq!(
            a.apply(key, Bind("old".into(), vec![j, k]), t).unwrap(),
            None
        );
        assert_eq!(
            a.apply(key, Bind("new".into(), vec![j, k]), t).unwrap(),
            None
        );
        assert_eq!(a.apply([1; 32], Finished(k, Failed), t).unwrap(), None);
        assert_eq!(
            a.apply(key, Finished(k, Done), t).unwrap(),
            Some(("new".into(), Done))
        );
        assert_eq!(a.apply(key, Finished(k, Done), t).unwrap(), None);
    }

    #[test]
    fn replacing_an_activity_does_not_finish_the_new_recording() {
        let mut a = Activities::new(1);
        let t = Instant::now();
        let (old, new) = (JobId::new(), JobId::new());
        let key = [0; 32];
        assert_eq!(
            a.apply(key, Bind("old".into(), vec![old]), t).unwrap(),
            None
        );
        assert_eq!(
            a.apply(key, Bind("new".into(), vec![new]), t).unwrap(),
            None
        );
        assert_eq!(a.apply(key, Finished(old, Done), t).unwrap(), None);
        assert_eq!(
            a.apply(key, Finished(new, Failed), t).unwrap(),
            Some(("new".into(), Failed))
        );
    }

    #[test]
    fn rebinding_does_not_extend_retention() {
        let mut a = Activities::new(1);
        let t = Instant::now();
        let (j, k) = (JobId::new(), JobId::new());
        let key = [0; 32];
        a.apply(key, Bind("old".into(), vec![j, k]), t).unwrap();
        a.apply(key, Finished(j, Done), t).unwrap();
        a.apply(key, Bind("new".into(), vec![k]), t + LIFETIME / 2)
            .unwrap();
        a.prune(t + LIFETIME);
        assert!(a.devices.is_empty());
        assert_eq!(a.apply(key, Finished(k, Done), t + LIFETIME).unwrap(), None);
        a.prune(t + LIFETIME + LATE_TOKEN);
        assert!(a.devices.is_empty());
    }

    #[test]
    fn rotation_does_not_refresh_the_terminal_grace_period() {
        let mut a = Activities::new(1);
        let t = Instant::now();
        let j = JobId::new();
        let key = [0; 32];
        a.apply(key, Finished(j, Done), t).unwrap();
        for (i, token) in ["a", "b"].into_iter().enumerate() {
            let later = t + Duration::from_secs(60 + i as u64);
            assert_eq!(
                a.apply(key, Bind(token.into(), vec![j]), later).unwrap(),
                Some((token.into(), Done))
            );
        }
        a.prune(t + LATE_TOKEN);
        assert!(a.devices.is_empty());
        assert!(a.expiries.is_empty());
    }

    #[test]
    fn expiry_and_late_token() {
        let mut a = Activities::new(1);
        let t = Instant::now();
        let j = JobId::new();
        let key = [0; 32];
        let bind = || Bind("x".into(), vec![j]);
        assert_eq!(a.apply(key, Finished(j, Done), t).unwrap(), None);
        assert_eq!(a.apply(key, bind(), t + LATE_TOKEN).unwrap(), None);
        let later = t + LATE_TOKEN + LIFETIME;
        assert_eq!(a.apply(key, Finished(j, Failed), later).unwrap(), None);
        assert_eq!(
            a.apply(key, bind(), later).unwrap(),
            Some(("x".into(), Failed))
        );
    }
}
