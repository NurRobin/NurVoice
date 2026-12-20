//! Guard the unauthenticated pairing endpoint before looking up any code.
use http_body_util::BodyExt;
use hyper::Request;
use nurvoice_proto::api::{ApiError, ErrorCode};
use nurvoice_proto::pairing::RedeemRequest;
use std::sync::Mutex;
use std::time::Duration;

/// Largest body of `POST /v1/pair/redeem`.
const MAX_REDEEM_BYTES: usize = 4096;

/// How long the body of `POST /v1/pair/redeem` may take. It is the one
/// body the node reads from a caller without a token, so a peer that sends
/// the head and then nothing must not hold its connection for good.
pub const REDEEM_BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// Pairing codes one network source may try per [`REDEEM_WINDOW`]. There is
/// nothing to guess in 244 random bits; this keeps a flood away from the
/// archive database and the log.
const REDEEM_TRIES: u32 = 10;
const REDEEM_WINDOW: Duration = Duration::from_secs(60);
/// Sources the gate remembers; beyond that the oldest makes room for a
/// source not seen yet.
const REDEEM_SOURCES: usize = 4096;

/// Who tries a pairing code: an address (IPv6 by /64) or an iroh endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RedeemSource {
    V4(std::net::Ipv4Addr),
    V6([u8; 8]),
    Iroh([u8; 32]),
}

impl RedeemSource {
    /// `None` for this machine (loopback, the Unix socket), which is not
    /// held back.
    fn of(peer: Option<&nurvoice_net::Peer>) -> Option<Self> {
        let ip = match peer? {
            nurvoice_net::Peer::Tcp(a) | nurvoice_net::Peer::Tls(a) => a.ip().to_canonical(),
            nurvoice_net::Peer::Iroh(id) => return Some(RedeemSource::Iroh(*id.as_bytes())),
            nurvoice_net::Peer::Unix => return None,
        };
        match ip {
            _ if ip.is_loopback() => None,
            std::net::IpAddr::V4(a) => Some(RedeemSource::V4(a)),
            std::net::IpAddr::V6(a) => {
                let mut net = [0u8; 8];
                net.copy_from_slice(&a.octets()[..8]);
                Some(RedeemSource::V6(net))
            }
        }
    }
}

/// Counts the pairing codes each network source tried in the running
/// window. No timer: entries that ran out go when the table is full.
#[derive(Default)]
pub struct RedeemGate {
    tries: Mutex<std::collections::HashMap<RedeemSource, (std::time::Instant, u32)>>,
}

impl RedeemGate {
    /// Whether `source` may try one more code at `now`; counts the try.
    fn admit(&self, source: RedeemSource, now: std::time::Instant) -> bool {
        let mut m = self.tries.lock().unwrap_or_else(|p| p.into_inner());
        let fresh =
            |since: &std::time::Instant| now.saturating_duration_since(*since) < REDEEM_WINDOW;
        if let Some((since, n)) = m.get_mut(&source) {
            if !fresh(since) {
                (*since, *n) = (now, 0);
            }
            if *n >= REDEEM_TRIES {
                return false;
            }
            *n += 1;
            return true;
        }
        if m.len() >= REDEEM_SOURCES {
            m.retain(|_, (since, _)| fresh(since));
            if m.len() >= REDEEM_SOURCES {
                // Full of sources still counting (endpoint ids cost nothing
                // to make): the oldest goes. Refusing the new source instead
                // would let a flood of made-up sources keep a real phone
                // from pairing; the gate only spares database and log.
                let oldest = m
                    .iter()
                    .min_by_key(|(_, (since, _))| *since)
                    .map(|(k, _)| *k);
                if let Some(k) = oldest {
                    m.remove(&k);
                }
            }
        }
        m.insert(source, (now, 1));
        true
    }
}

impl RedeemGate {
    pub async fn read<B>(&self, req: Request<B>) -> Result<RedeemRequest, ApiError>
    where
        B: hyper::body::Body<Data = bytes::Bytes>,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let h = req.headers();
        if h.contains_key(hyper::header::ORIGIN)
            || h.contains_key("sec-fetch-site")
            || h.contains_key("sec-fetch-mode")
        {
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "a web page cannot pair",
            ));
        }
        if let Some(source) = RedeemSource::of(req.extensions().get::<nurvoice_net::Peer>())
            && !self.admit(source, std::time::Instant::now())
        {
            return Err(ApiError::new(
                ErrorCode::RateLimited,
                "too many pairing attempts; try again in a minute",
            )
            .with_retry(REDEEM_WINDOW.as_secs() as u32));
        }
        let body = tokio::time::timeout(
            REDEEM_BODY_TIMEOUT,
            http_body_util::Limited::new(req.into_body(), MAX_REDEEM_BYTES).collect(),
        )
        .await
        .map_err(|_| ApiError::new(ErrorCode::BadRequest, "pairing body: not received in time"))?
        .map_err(|e| ApiError::new(ErrorCode::PayloadTooLarge, format!("pairing body: {e}")))?
        .to_bytes();
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::new(ErrorCode::BadRequest, format!("pairing body: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A table full of made-up sources (iroh endpoint ids cost nothing)
    /// must not keep a source it has not seen from trying a code.
    #[test]
    fn a_full_redeem_gate_still_admits_a_new_source() {
        let gate = RedeemGate::default();
        let now = std::time::Instant::now();
        for i in 0..REDEEM_SOURCES as u32 + 10 {
            let mut id = [0u8; 32];
            id[..4].copy_from_slice(&i.to_be_bytes());
            assert!(gate.admit(RedeemSource::Iroh(id), now), "source {i}");
        }
        assert!(gate.tries.lock().unwrap().len() <= REDEEM_SOURCES);
        // and one source is still held to its share
        let phone = RedeemSource::V4([192, 0, 2, 7].into());
        for _ in 0..REDEEM_TRIES {
            assert!(gate.admit(phone, now));
        }
        assert!(!gate.admit(phone, now));
        assert!(gate.admit(phone, now + REDEEM_WINDOW));
    }
}
