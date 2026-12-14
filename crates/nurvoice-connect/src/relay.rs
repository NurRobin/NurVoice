//! The stock iroh relay, run as a library inside the same process, with an
//! access gate: allow- or denylist of endpoint ids, a cap on clients and on
//! connections per endpoint, and iroh-relay's own per-client receive rate.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use iroh_base::EndpointId;
use iroh_relay::server::{
    self as relay, Access, AccessControl, AcmeConfig, ClientRateLimit, ClientRequest, ConnectionId,
};

use crate::config::{RelayAccess, RelayConfig, RelayTls};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotAllowed,
    Full,
    TooManyConnections,
}

#[derive(Debug, Default)]
struct Counts {
    total: usize,
    per_endpoint: HashMap<[u8; 32], usize>,
}

#[derive(Debug)]
pub struct RelayGate {
    access: RelayAccess,
    endpoints: HashSet<[u8; 32]>,
    max_clients: usize,
    max_per_endpoint: usize,
    counts: Mutex<Counts>,
}

impl RelayGate {
    pub fn new(cfg: &RelayConfig) -> Self {
        Self {
            access: cfg.access,
            endpoints: cfg
                .endpoints
                .iter()
                .filter_map(|e| nurvoice_proto::pairing::parse_hex32(e))
                .collect(),
            max_clients: cfg.max_clients.max(1),
            max_per_endpoint: cfg.max_connections_per_endpoint.max(1),
            counts: Mutex::new(Counts::default()),
        }
    }

    /// Admits a connection of `id` and counts it, or says why not.
    pub fn admit(&self, id: &[u8; 32]) -> Result<(), Refusal> {
        let listed = self.endpoints.contains(id);
        let allowed = match self.access {
            RelayAccess::Everyone => true,
            RelayAccess::Allowlist => listed,
            RelayAccess::Denylist => !listed,
        };
        if !allowed {
            return Err(Refusal::NotAllowed);
        }
        let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if c.total >= self.max_clients {
            return Err(Refusal::Full);
        }
        let n = c.per_endpoint.entry(*id).or_insert(0);
        if *n >= self.max_per_endpoint {
            return Err(Refusal::TooManyConnections);
        }
        *n += 1;
        c.total += 1;
        Ok(())
    }

    /// The end of a connection `admit` let in.
    pub fn release(&self, id: &[u8; 32]) {
        let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = c.per_endpoint.get_mut(id) {
            *n -= 1;
            if *n == 0 {
                c.per_endpoint.remove(id);
            }
            c.total = c.total.saturating_sub(1);
        }
    }

    pub fn connected(&self) -> usize {
        self.counts.lock().unwrap_or_else(|e| e.into_inner()).total
    }
}

impl AccessControl for RelayGate {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        match self.admit(request.endpoint_id().as_bytes()) {
            Ok(()) => Access::Allow,
            Err(r) => {
                tracing::debug!(endpoint = %request.endpoint_id().fmt_short(), ?r, "relay refused");
                Access::Deny { reason: None }
            }
        }
    }

    fn on_disconnect(&self, endpoint_id: EndpointId, _connection_id: ConnectionId) {
        self.release(endpoint_id.as_bytes());
    }
}

// rustls deprecates the ring provider for lacking post-quantum key exchange; that
// needs aws-lc-rs, which pulls in a C toolchain, so ring stays on purpose.
#[allow(deprecated)]
fn server_config_builder()
-> anyhow::Result<rustls::ConfigBuilder<rustls::ServerConfig, rustls::server::WantsServerCert>> {
    Ok(rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth())
}

/// Builds the iroh-relay server configuration.
pub fn server_config(cfg: &RelayConfig) -> anyhow::Result<relay::ServerConfig> {
    let mut rc = relay::RelayConfig::new(cfg.http_bind);
    rc.access = Arc::new(RelayGate::new(cfg));
    if let Some(bps) = cfg.rx_bytes_per_second.and_then(NonZeroU32::new) {
        let mut l = ClientRateLimit::new(bps);
        l.max_burst_bytes = cfg.rx_burst_bytes.and_then(NonZeroU32::new);
        rc.limits.client_rx = Some(l);
    }
    if let Some(tls) = &cfg.tls {
        let (https_bind, cert) = match tls {
            RelayTls::Manual {
                https_bind,
                cert_path,
                key_path,
            } => {
                use rustls::pki_types::pem::PemObject;
                use rustls::pki_types::{CertificateDer, PrivateKeyDer};
                let certs = CertificateDer::pem_file_iter(cert_path)
                    .and_then(|i| i.collect::<Result<Vec<_>, _>>())
                    .map_err(|e| anyhow::anyhow!("relay cert {}: {e}", cert_path.display()))?;
                let key = PrivateKeyDer::from_pem_file(key_path)
                    .map_err(|e| anyhow::anyhow!("relay key {}: {e}", key_path.display()))?;
                let server_config = server_config_builder()?.with_single_cert(certs, key)?;
                (*https_bind, relay::CertConfig::Manual { server_config })
            }
            RelayTls::LetsEncrypt {
                https_bind,
                hostnames,
                contact,
                cache_dir,
                production,
            } => {
                anyhow::ensure!(!hostnames.is_empty(), "relay.tls.hostnames is empty");
                let acme_config = AcmeConfig::letsencrypt(*production)
                    .domains(hostnames.clone())
                    .contact(vec![format!("mailto:{contact}")])
                    .cache_path(cache_dir.clone());
                (
                    *https_bind,
                    relay::CertConfig::LetsEncrypt {
                        acme_config,
                        server_config_builder: server_config_builder()?,
                    },
                )
            }
        };
        rc.tls = Some(relay::TlsConfig::new(https_bind, cert));
    }
    let mut sc = relay::ServerConfig::default();
    if let Some(quic) = cfg.quic_bind {
        anyhow::ensure!(
            cfg.tls.is_some(),
            "relay.quic_bind (QUIC address discovery) needs relay.tls"
        );
        sc.quic = Some(relay::QuicConfig::new(quic));
    }
    sc.relay = Some(rc);
    Ok(sc)
}

pub async fn spawn(cfg: &RelayConfig) -> anyhow::Result<relay::Server> {
    let server = relay::Server::spawn(server_config(cfg)?)
        .await
        .map_err(|e| anyhow::anyhow!("relay: {e}"))?;
    tracing::info!(
        http = ?server.http_addr(),
        https = ?server.https_addr(),
        quic = ?server.quic_addr(),
        "relay listening"
    );
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(access: RelayAccess, endpoints: &[[u8; 32]]) -> RelayConfig {
        RelayConfig {
            access,
            endpoints: endpoints
                .iter()
                .map(nurvoice_proto::pairing::fingerprint_hex)
                .collect(),
            max_clients: 3,
            max_connections_per_endpoint: 2,
            ..RelayConfig::default()
        }
    }

    #[test]
    fn lists() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let allow = RelayGate::new(&cfg(RelayAccess::Allowlist, &[a]));
        assert_eq!(allow.admit(&a), Ok(()));
        assert_eq!(allow.admit(&b), Err(Refusal::NotAllowed));
        let deny = RelayGate::new(&cfg(RelayAccess::Denylist, &[a]));
        assert_eq!(deny.admit(&a), Err(Refusal::NotAllowed));
        assert_eq!(deny.admit(&b), Ok(()));
    }

    #[test]
    fn caps_and_release() {
        let g = RelayGate::new(&cfg(RelayAccess::Everyone, &[]));
        let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        g.admit(&a).unwrap();
        g.admit(&a).unwrap();
        assert_eq!(g.admit(&a), Err(Refusal::TooManyConnections));
        g.admit(&b).unwrap();
        assert_eq!(g.admit(&c), Err(Refusal::Full));
        g.release(&a);
        assert_eq!(g.connected(), 2);
        g.admit(&c).unwrap();
        // releasing something never admitted changes nothing
        g.release(&[9u8; 32]);
        assert_eq!(g.connected(), 3);
    }

    #[test]
    fn quic_needs_tls() {
        let c = RelayConfig {
            quic_bind: Some("127.0.0.1:0".parse().unwrap()),
            ..RelayConfig::default()
        };
        assert!(server_config(&c).is_err());
    }

    #[tokio::test]
    async fn stock_relay_serves_the_probe() {
        let c = RelayConfig {
            enabled: true,
            http_bind: "127.0.0.1:0".parse().unwrap(),
            ..RelayConfig::default()
        };
        let server = spawn(&c).await.unwrap();
        let addr = server.http_addr().unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /{} HTTP/1.1\r\nHost: relay.example\r\nConnection: close\r\n\r\n",
            iroh_relay::http::RELAY_PROBE_RELATIVE_PATH
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        server.shutdown().await.unwrap();
    }
}
