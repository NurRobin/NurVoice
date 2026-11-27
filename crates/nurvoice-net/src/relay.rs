//! Which iroh relays an endpoint uses.
//!
//! A relay forwards QUIC packets when two devices cannot reach each other
//! directly; it sees only encrypted traffic. The default is the NurVoice
//! Connect relay (its URL is configured, there is no built-in domain yet)
//! with the public n0 relays as fallback; a user can run an own
//! relay instead or turn relays off (home network and VPN only).

use iroh::{RelayMode, RelayUrl};
use std::time::Duration;

/// How long the primary relays get to connect before the fallback relays
/// are added.
pub const DEFAULT_FALLBACK_AFTER: Duration = Duration::from_secs(10);

/// Relay choice of an endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayPolicy {
    /// Used from the start: the NurVoice Connect relay or an own relay.
    pub primary: Vec<RelayUrl>,
    /// Added when no primary relay is connected after `fallback_after`;
    /// used from the start when `primary` is empty.
    pub fallback: Vec<RelayUrl>,
    pub fallback_after: Duration,
}

impl Default for RelayPolicy {
    /// No primary relay configured: the n0 relays.
    fn default() -> Self {
        RelayPolicy::with_primary(Vec::new())
    }
}

impl RelayPolicy {
    /// No relays at all: only direct addresses (home network, VPN).
    pub fn disabled() -> Self {
        RelayPolicy {
            primary: Vec::new(),
            fallback: Vec::new(),
            fallback_after: DEFAULT_FALLBACK_AFTER,
        }
    }

    /// `primary` first, the n0 relays as fallback.
    pub fn with_primary(primary: Vec<RelayUrl>) -> Self {
        RelayPolicy {
            primary,
            fallback: n0_relays(),
            fallback_after: DEFAULT_FALLBACK_AFTER,
        }
    }

    /// Only the given relays, no fallback (an own relay, or tests).
    pub fn only(relays: Vec<RelayUrl>) -> Self {
        RelayPolicy {
            primary: relays,
            fallback: Vec::new(),
            fallback_after: DEFAULT_FALLBACK_AFTER,
        }
    }

    /// Parses relay URLs from configuration text.
    pub fn parse_urls<'a>(
        urls: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<RelayUrl>, String> {
        urls.into_iter()
            .map(|u| {
                u.trim()
                    .parse::<RelayUrl>()
                    .map_err(|e| format!("relay URL {u:?}: {e}"))
            })
            .collect()
    }

    pub fn is_disabled(&self) -> bool {
        self.primary.is_empty() && self.fallback.is_empty()
    }

    /// The relays the endpoint starts with.
    pub fn initial(&self) -> &[RelayUrl] {
        if self.primary.is_empty() {
            &self.fallback
        } else {
            &self.primary
        }
    }

    /// Relays to add later if the initial ones do not connect.
    pub fn deferred(&self) -> &[RelayUrl] {
        if self.primary.is_empty() {
            &[]
        } else {
            &self.fallback
        }
    }

    /// Every relay this policy may use, initial ones first.
    pub fn all(&self) -> Vec<RelayUrl> {
        let mut v = self.initial().to_vec();
        v.extend(
            self.deferred()
                .iter()
                .filter(|u| !v.contains(u))
                .cloned()
                .collect::<Vec<_>>(),
        );
        v
    }

    /// The iroh relay mode for binding.
    pub fn initial_mode(&self) -> RelayMode {
        if self.initial().is_empty() {
            RelayMode::Disabled
        } else {
            RelayMode::custom(self.initial().iter().cloned())
        }
    }
}

/// The public n0 production relays.
pub fn n0_relays() -> Vec<RelayUrl> {
    iroh::defaults::prod::default_relay_map().urls::<Vec<_>>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_first_n0_later() {
        let own = RelayPolicy::parse_urls(["https://relay.example.org"]).unwrap();
        let p = RelayPolicy::with_primary(own.clone());
        assert_eq!(p.initial(), own.as_slice());
        assert_eq!(p.deferred().len(), 4);
        assert_eq!(p.all().len(), 5);
        assert!(matches!(p.initial_mode(), RelayMode::Custom(_)));

        let d = RelayPolicy::default();
        assert_eq!(
            d.initial().len(),
            4,
            "without a primary the n0 relays start at once"
        );
        assert!(d.deferred().is_empty());

        let off = RelayPolicy::disabled();
        assert!(off.is_disabled());
        assert_eq!(off.initial_mode(), RelayMode::Disabled);
    }

    #[test]
    fn bad_url_is_reported() {
        assert!(RelayPolicy::parse_urls(["not a url"]).is_err());
    }
}
