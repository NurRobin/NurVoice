//! Token buckets refilled lazily on each check: no timer, no background
//! task, so an idle gateway costs nothing.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

pub struct RateLimiter<K> {
    buckets: Mutex<HashMap<K, Bucket>>,
    /// Tokens per second; 0 means no limit.
    rate: f64,
    burst: f64,
    max_keys: usize,
}

impl<K: Hash + Eq + Clone> RateLimiter<K> {
    /// `per_period` requests per `period`, at most `burst` in a row.
    /// `per_period == 0` turns the limiter off.
    pub fn new(per_period: u32, period: Duration, burst: u32, max_keys: usize) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            rate: per_period as f64 / period.as_secs_f64(),
            burst: burst.max(1) as f64,
            max_keys: max_keys.max(1),
        }
    }

    /// Takes one token for `key`. On refusal returns how long until the
    /// next token.
    pub fn check(&self, key: &K, now: Instant) -> Result<(), Duration> {
        if self.rate <= 0.0 {
            return Ok(());
        }
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) && map.len() >= self.max_keys {
            // Forget the buckets that have refilled completely: they carry
            // no state a fresh bucket would not have.
            let (rate, burst) = (self.rate, self.burst);
            map.retain(|_, b| b.tokens + now.duration_since(b.last).as_secs_f64() * rate < burst);
            if map.len() >= self.max_keys {
                return Err(Duration::from_secs(1));
            }
        }
        let b = map.entry(key.clone()).or_insert(Bucket {
            tokens: self.burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.rate).min(self.burst);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            let wait = (1.0 - b.tokens) / self.rate;
            Err(Duration::from_secs_f64(wait.max(0.001)))
        }
    }

    pub fn tracked(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// The rate-limit key of a client address: IPv4 as is, IPv6 by its /64
/// (one subscriber usually owns a whole /64).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct IpKey(IpAddr);

impl From<IpAddr> for IpKey {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => IpKey(IpAddr::V4(v4)),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpKey(IpAddr::V4(v4)),
                None => {
                    let s = v6.segments();
                    IpKey(IpAddr::V6(std::net::Ipv6Addr::new(
                        s[0], s[1], s[2], s[3], 0, 0, 0, 0,
                    )))
                }
            },
        }
    }
}

impl std::fmt::Display for IpKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Retry-After seconds for a refusal (at least 1).
pub fn retry_secs(d: Duration) -> u32 {
    d.as_secs_f64().ceil().clamp(1.0, u32::MAX as f64) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_then_rate() {
        let l = RateLimiter::new(60, Duration::from_secs(60), 3, 10);
        let t0 = Instant::now();
        for _ in 0..3 {
            l.check(&"a", t0).unwrap();
        }
        let wait = l.check(&"a", t0).unwrap_err();
        assert!(wait <= Duration::from_secs(1) && wait > Duration::ZERO);
        // other keys are independent
        l.check(&"b", t0).unwrap();
        // one token per second comes back
        l.check(&"a", t0 + Duration::from_millis(1001)).unwrap();
        assert!(l.check(&"a", t0 + Duration::from_millis(1002)).is_err());
        // never more than the burst
        let later = t0 + Duration::from_secs(3600);
        for _ in 0..3 {
            l.check(&"a", later).unwrap();
        }
        assert!(l.check(&"a", later).is_err());
    }

    #[test]
    fn zero_rate_is_unlimited() {
        let l = RateLimiter::new(0, Duration::from_secs(1), 1, 1);
        let t = Instant::now();
        for i in 0..100 {
            l.check(&i, t).unwrap();
        }
        assert_eq!(l.tracked(), 0);
    }

    #[test]
    fn bounded_key_count() {
        let l = RateLimiter::new(1, Duration::from_secs(3600), 2, 2);
        let t0 = Instant::now();
        l.check(&1, t0).unwrap();
        l.check(&2, t0).unwrap();
        // both buckets are still draining: a third address waits
        assert!(l.check(&3, t0).is_err());
        assert_eq!(l.tracked(), 2);
        // once they refilled they are dropped and make room
        let later = t0 + Duration::from_secs(7200);
        l.check(&3, later).unwrap();
        assert_eq!(l.tracked(), 1);
    }

    #[test]
    fn ipv6_by_prefix() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(IpKey::from(a), IpKey::from(b));
        assert_ne!(IpKey::from(a), IpKey::from(c));
        let m: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(
            IpKey::from(m),
            IpKey::from("192.0.2.7".parse::<IpAddr>().unwrap())
        );
    }
}
