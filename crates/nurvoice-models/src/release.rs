//! The newest published version of NurVoice, for the app's update notice.
//!
//! One GET on a GitHub-style "latest release" endpoint, over the same HTTP
//! path as the model downloads (platform certificates, system proxy), with a
//! short overall timeout. Nothing is sent but the request itself: no id, no
//! installed version beyond the user agent's product name.
//!
//! The version comparison ([`newer`]) needs no network and is always built.

use std::cmp::Ordering;

/// `true` when `candidate` is a higher semantic version than `current`.
/// A leading `v` is ignored, build metadata (`+…`) too; a pre-release
/// (`0.2.0-rc.1`) ranks below its release. Anything that is not a version
/// is never newer.
pub fn newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(a), Some(b)) => a.cmp(&b) == Ordering::Greater,
        _ => false,
    }
}

/// The version without a leading `v` or build metadata, as the notice shows it.
pub fn plain(tag: &str) -> String {
    let t = tag.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t);
    t.split('+').next().unwrap_or(t).to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Version<'a> {
    core: [u64; 3],
    pre: Vec<&'a str>,
}

impl<'a> Version<'a> {
    pub(crate) fn parse(s: &'a str) -> Option<Self> {
        let s = s.trim();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let s = s.split('+').next()?;
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut n = core.split('.');
        let mut part = || -> Option<u64> {
            let p = n.next()?;
            // no leading zeros, digits only
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || (p.len() > 1 && p.starts_with('0')) {
                return None;
            }
            p.parse().ok()
        };
        let core = [part()?, part()?, part()?];
        if n.next().is_some() {
            return None;
        }
        let pre: Vec<&str> = match pre {
            Some(p) => p.split('.').collect(),
            None => vec![],
        };
        if pre.iter().any(|i| i.is_empty() || !i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
            return None;
        }
        Some(Self { core, pre })
    }
}

impl Ord for Version<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            // a release ranks above its pre-releases
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.pre.iter().zip(&other.pre) {
                    let o = match (a.parse::<u64>(), b.parse::<u64>()) {
                        (Ok(x), Ok(y)) => x.cmp(&y),
                        // numeric identifiers rank below alphanumeric ones
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => a.cmp(b),
                    };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                self.pre.len().cmp(&other.pre.len())
            }
        })
    }
}

impl PartialOrd for Version<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(feature = "download")]
pub use fetch::{Release, ReleaseError, latest_release};

#[cfg(feature = "download")]
mod fetch {
    use std::time::Duration;

    use ureq::Agent;
    use ureq::tls::{RootCerts, TlsConfig};

    /// The newest release as the endpoint names it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Release {
        /// without a leading `v`
        pub version: String,
        /// the release's web page
        pub page: String,
    }

    #[derive(Debug)]
    pub enum ReleaseError {
        /// 404: nothing published yet, or the repository is not public.
        NotFound,
        Http(u16),
        /// no connection, a timeout, a broken body
        Net(String),
        /// an answer that is not the expected JSON
        Parse(String),
    }

    impl std::fmt::Display for ReleaseError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                ReleaseError::NotFound => write!(f, "no published release (404)"),
                ReleaseError::Http(s) => write!(f, "HTTP {s}"),
                ReleaseError::Net(e) => write!(f, "{e}"),
                ReleaseError::Parse(e) => write!(f, "unexpected answer: {e}"),
            }
        }
    }

    impl std::error::Error for ReleaseError {}

    #[derive(serde::Deserialize)]
    struct Body {
        tag_name: String,
        html_url: String,
    }

    /// One request to `url` (a GitHub `releases/latest` endpoint or anything
    /// answering the same JSON), at most `timeout` from start to end.
    pub fn latest_release(url: &str, timeout: Duration) -> Result<Release, ReleaseError> {
        let tls = TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build();
        let agent: Agent = Agent::config_builder()
            .tls_config(tls)
            .proxy(crate::download::proxy_for(url))
            .timeout_global(Some(timeout))
            .https_only(url.starts_with("https://"))
            .user_agent("nurvoice")
            .build()
            .new_agent();
        let mut resp = match agent.get(url).header("Accept", "application/vnd.github+json").call() {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Err(ReleaseError::NotFound),
            Err(ureq::Error::StatusCode(s)) => return Err(ReleaseError::Http(s)),
            Err(ureq::Error::Timeout(_)) => return Err(ReleaseError::Net(format!("no answer within {} s", timeout.as_secs_f32()))),
            Err(e) => return Err(ReleaseError::Net(e.to_string())),
        };
        let text = resp.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| ReleaseError::Net(e.to_string()))?;
        parse(&text)
    }

    pub(super) fn parse(text: &str) -> Result<Release, ReleaseError> {
        let b: Body = serde_json::from_str(text).map_err(|e| ReleaseError::Parse(e.to_string()))?;
        let version = super::plain(&b.tag_name);
        if super::Version::parse(&version).is_none() {
            return Err(ReleaseError::Parse(format!("tag {:?} is no version", b.tag_name)));
        }
        if !b.html_url.starts_with("https://") && !b.html_url.starts_with("http://") {
            return Err(ReleaseError::Parse(format!("page {:?} is no web address", b.html_url)));
        }
        Ok(Release { version, page: b.html_url })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_versions_compare_by_number() {
        assert!(newer("0.2.0", "0.1.0"));
        assert!(newer("v0.1.1", "0.1.0"));
        assert!(newer("1.0.0", "0.99.99"));
        assert!(newer("0.10.0", "0.9.0"), "numbers, not text");
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("v0.1.0+build.7", "0.1.0"), "build metadata does not count");
    }

    #[test]
    fn pre_releases_rank_below_their_release() {
        assert!(newer("0.1.0", "0.1.0-rc.1"));
        assert!(!newer("0.1.0-rc.1", "0.1.0"));
        assert!(newer("0.2.0-rc.1", "0.1.0"));
        assert!(newer("0.1.0-rc.2", "0.1.0-rc.1"));
        assert!(newer("0.1.0-rc.10", "0.1.0-rc.9"), "numeric identifiers as numbers");
        assert!(newer("0.1.0-rc", "0.1.0-beta"));
        assert!(newer("0.1.0-alpha.1", "0.1.0-alpha"), "more identifiers rank higher");
        assert!(newer("0.1.0-alpha.beta", "0.1.0-alpha.1"), "alphanumeric above numeric");
        // the order from semver.org 11.4
        let order = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0"];
        for w in order.windows(2) {
            assert!(newer(w[1], w[0]), "{} > {}", w[1], w[0]);
            assert!(!newer(w[0], w[1]), "{} < {}", w[0], w[1]);
        }
    }

    #[test]
    fn what_is_no_version_is_never_newer() {
        for bad in ["", "latest", "1.2", "1.2.3.4", "01.2.3", "1.2.x", "1.2.3-", "1.2.3-rc..1", "nightly-2026"] {
            assert!(!newer(bad, "0.1.0"), "{bad:?}");
            assert!(!newer("9.9.9", bad), "{bad:?} as the own version");
        }
    }

    #[test]
    fn the_shown_version() {
        assert_eq!(plain("v0.2.0"), "0.2.0");
        assert_eq!(plain(" 0.2.0-rc.1+abc "), "0.2.0-rc.1");
    }

    #[cfg(feature = "download")]
    #[test]
    fn the_answer_of_the_endpoint() {
        let r = fetch::parse(r#"{"tag_name":"v0.2.0","html_url":"https://example.com/r/v0.2.0","name":"x","assets":[]}"#).unwrap();
        assert_eq!(r, Release { version: "0.2.0".into(), page: "https://example.com/r/v0.2.0".into() });
        assert!(matches!(fetch::parse("{\"tag_name\": \"v0.2"), Err(ReleaseError::Parse(_))), "cut off");
        assert!(matches!(fetch::parse("<html>rate limited</html>"), Err(ReleaseError::Parse(_))));
        assert!(matches!(fetch::parse(r#"{"tag_name":"nightly","html_url":"https://example.com"}"#), Err(ReleaseError::Parse(_))));
        assert!(matches!(fetch::parse(r#"{"tag_name":"v1.0.0","html_url":"javascript:alert(1)"}"#), Err(ReleaseError::Parse(_))));
    }
}
