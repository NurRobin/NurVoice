//! Content-free diagnostics. The own-device sync envelope can carry a snapshot, never a replicated op.
//! Keep the vocabulary closed: no host, model, error message or user input.
use serde::{Deserialize, Serialize};

pub const LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Held,
    Latched,
    Conversation,
    Recording,
    Stopped,
    Saved,
    Recovered,
    Preview,
    PreviewDone,
    PreviewFailed,
    PreviewSkipped,
    PreviewCancelled,
    Upload,
    Uploaded,
    Arrived,
    Queued,
    WaitingGpu,
    Loading,
    Transcribing,
    Done,
    Failed,
    Cancelled,
    Retry,
    Delivered,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    Lan,
    Relay,
    Bridge,
    Direct,
    #[serde(other)]
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    Wifi,
    Cellular,
    Wired,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transfer {
    pub route: Route,
    pub network: Network,
    pub expensive: bool,
    pub constrained: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Station {
    pub at_ms: u64,
    pub reason: Reason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_s: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<Transfer>,
    /// Set only by the receiving phone. False marks a PC time whose
    /// translation to the phone clock is too uncertain for transit times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_clock_reliable: Option<bool>,
    /// Original PC clock, before the phone aligned this observation. Not
    /// part of the feedback formatter or of the local wall clock display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub phone: bool,
}

impl std::fmt::Display for Station {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn code(value: impl Serialize) -> String {
            serde_json::to_value(value)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        }
        write!(f, "{}", code(self.reason))?;
        if let Some(p) = self.gpu_pct {
            write!(f, " util={p}")?;
        }
        if let Some(w) = self.window_s {
            write!(f, " window={w}s")?;
        }
        if let Some(t) = self.transfer {
            write!(
                f,
                " route={} network={} expensive={} constrained={}",
                code(t.route),
                code(t.network),
                t.expensive,
                t.constrained
            )?;
        }
        Ok(())
    }
}

impl Station {
    pub fn at(reason: Reason, at_ms: u64) -> Self {
        Self {
            reason,
            at_ms,
            gpu_pct: None,
            window_s: None,
            transfer: None,
            pc_clock_reliable: None,
            pc_at_ms: None,
            phone: false,
        }
    }
    pub fn gpu_wait(busy_pct: Option<u32>, window: std::time::Duration) -> Self {
        let mut event = Self::now(Reason::WaitingGpu);
        event.gpu_pct = busy_pct.map(|pct| pct.min(100) as u8);
        event.window_s = Some(window.as_secs_f64().ceil() as u32);
        event
    }

    pub fn now(reason: Reason) -> Self {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self::at(reason, t.as_millis() as u64)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<Station>")]
pub struct Timeline(Vec<Station>);

impl From<Vec<Station>> for Timeline {
    fn from(mut events: Vec<Station>) -> Self {
        events.drain(..events.len().saturating_sub(LIMIT));
        events.sort_by_key(|s| (s.at_ms, s.reason == Reason::Delivered));
        Self(events)
    }
}

impl Timeline {
    pub fn events(&self) -> &[Station] {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn mark(&mut self, reason: Reason) {
        self.push(Station::now(reason));
    }
    pub fn push(&mut self, event: Station) {
        if let Some(last) = self.0.last_mut()
            && last.reason == Reason::WaitingGpu
            && event.reason == last.reason
            && event.phone == last.phone
        {
            // Keep the start of the wait, refresh only the observation.
            *last = Station {
                at_ms: last.at_ms,
                ..event
            };
            return;
        }
        self.0.push(event);
        self.0
            .sort_by_key(|s| (s.at_ms, s.reason == Reason::Delivered));
        if self.0.len() > LIMIT {
            self.0.drain(..self.0.len() - LIMIT);
        }
    }
    /// A poll may repeat part or all of an earlier report.
    pub fn merge(&mut self, report: &Self) {
        for &s in report.events().iter().rev().take(LIMIT).rev() {
            if let Some(old) = self.0.iter_mut().find(|old| {
                old.reason == s.reason
                    && old.phone == s.phone
                    && match (old.pc_at_ms, s.pc_at_ms) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => {
                            old.at_ms == s.at_ms && old.pc_clock_reliable == s.pc_clock_reliable
                        }
                        _ => false,
                    }
            }) {
                // A later poll can refresh utilization, but not move a station
                // that was already bounded by the first receipt time.
                *old = Station {
                    at_ms: old.at_ms,
                    pc_clock_reliable: old.pc_clock_reliable,
                    ..s
                };
            } else {
                self.push(s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_and_content_free() {
        let mut t: Timeline = serde_json::from_str(r#"[{"reason":"saved","at_ms":5,"name":"private","text":"secret","audio":[42]},{"reason":"secret","at_ms":9}]"#).unwrap();
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            r#"[{"at_ms":5,"reason":"saved"},{"at_ms":9,"reason":"unknown"}]"#
        );
        for _ in 0..100 {
            t.mark(Reason::Retry);
        }
        assert_eq!(t.events().len(), LIMIT);
    }
}
