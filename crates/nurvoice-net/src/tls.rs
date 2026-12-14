//! Self-signed TLS for the URL route, trusted by pinning instead of a CA.
//!
//! A node creates one certificate (ECDSA P-256, which iOS verifies natively)
//! and keeps it; the pairing ticket carries the SHA-256 of its DER encoding
//! ([`nurvoice_proto::pairing::PairingTicket::tls_sha256`]). A client accepts
//! exactly that certificate, whatever host name or IP address it dialed and
//! whatever the validity dates say: the pin is the whole trust decision.

use crate::NetError;
use crate::keys::write_private;
use rustls::DigitallySignedStruct;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;
use std::sync::Arc;

/// File names inside the directory given to [`NodeCert::load_or_create`].
pub const CERT_FILE: &str = "tls-cert.der";
pub const KEY_FILE: &str = "tls-key.der";

/// The ring crypto provider every config here is built with (iroh uses the
/// same one through its `tls-ring` feature).
#[allow(deprecated)] // see the ring note in nurvoice-connect/src/lib.rs
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// SHA-256 of a DER certificate: the pinned fingerprint.
pub fn fingerprint(cert_der: &[u8]) -> [u8; 32] {
    Sha256::digest(cert_der).into()
}

/// A node's certificate and private key (PKCS#8), both DER.
#[derive(Clone)]
pub struct NodeCert {
    pub cert_der: Vec<u8>,
    key_der: Vec<u8>,
}

impl std::fmt::Debug for NodeCert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeCert")
            .field(
                "sha256",
                &nurvoice_proto::pairing::fingerprint_hex(&self.fingerprint()),
            )
            .finish_non_exhaustive()
    }
}

impl NodeCert {
    /// A new self-signed certificate. `names` become subject alternative
    /// names (informational only, since clients pin).
    pub fn generate(names: &[String]) -> Result<Self, NetError> {
        let mut names = names.to_vec();
        if names.is_empty() {
            names.push("nurvoice.local".into());
        }
        let ck = rcgen::generate_simple_self_signed(names)
            .map_err(|e| NetError::Config(format!("certificate: {e}")))?;
        Ok(NodeCert {
            cert_der: ck.cert.der().to_vec(),
            key_der: ck.signing_key.serialize_der(),
        })
    }

    /// Loads the certificate from `dir`, or creates and stores one.
    pub fn load_or_create(dir: &Path, names: &[String]) -> Result<Self, NetError> {
        let (cp, kp) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
        match (std::fs::read(&cp), std::fs::read(&kp)) {
            (Ok(cert_der), Ok(key_der)) => {
                let c = NodeCert { cert_der, key_der };
                // Fail now, not at the first handshake, if the files are damaged.
                c.server_config()?;
                Ok(c)
            }
            (Err(e), _) | (_, Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => {
                let c = Self::generate(names)?;
                write_private(&kp, &c.key_der)?;
                write_private(&cp, &c.cert_der)?;
                Ok(c)
            }
        }
    }

    /// SHA-256 of the certificate, for the pairing ticket.
    pub fn fingerprint(&self) -> [u8; 32] {
        fingerprint(&self.cert_der)
    }

    /// The first 8 hex digits, for the Bonjour TXT record
    /// [`nurvoice_proto::endpoints::TXT_FINGERPRINT`].
    pub fn fingerprint_short(&self) -> String {
        nurvoice_proto::pairing::fingerprint_hex(&self.fingerprint())[..8].to_string()
    }

    /// rustls server config presenting this certificate, ALPN `http/1.1`.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, NetError> {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()));
        let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| NetError::Config(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(self.cert_der.clone())], key)
            .map_err(|e| NetError::Config(format!("certificate: {e}")))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    pub fn acceptor(&self) -> Result<tokio_rustls::TlsAcceptor, NetError> {
        Ok(tokio_rustls::TlsAcceptor::from(self.server_config()?))
    }
}

/// Accepts exactly one certificate, by SHA-256. Handshake signatures are
/// still checked against that certificate's key, so a stolen certificate
/// without its key does not help.
#[derive(Debug)]
pub struct PinnedVerifier {
    pin: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl PinnedVerifier {
    pub fn new(pin: [u8; 32]) -> Self {
        PinnedVerifier {
            pin,
            provider: provider(),
        }
    }
}

/// The error a [`PinnedVerifier`] raises; [`pin_mismatch`] finds it again in
/// an I/O error from the handshake.
#[derive(Debug)]
pub struct PinMismatch {
    pub expected: [u8; 32],
    pub got: [u8; 32],
}

impl std::fmt::Display for PinMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("certificate does not match the pinned fingerprint")
    }
}
impl std::error::Error for PinMismatch {}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = fingerprint(end_entity);
        if got == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::Other(rustls::OtherError(Arc::new(PinMismatch {
                    expected: self.pin,
                    got,
                }))),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Client config that trusts only the certificate with SHA-256 `pin`.
pub fn pinned_client_config(pin: [u8; 32]) -> Result<Arc<rustls::ClientConfig>, NetError> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Config(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier::new(pin)))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// The pin mismatch inside a TLS handshake error, if that is what failed.
pub fn pin_mismatch(e: &io::Error) -> Option<&PinMismatch> {
    let inner = e.get_ref()?;
    let rustls::Error::InvalidCertificate(rustls::CertificateError::Other(other)) =
        inner.downcast_ref::<rustls::Error>()?
    else {
        return None;
    };
    other.0.downcast_ref::<PinMismatch>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_is_kept_and_fingerprint_is_stable() {
        let dir = std::env::temp_dir().join(format!("nurvoice-net-tls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = NodeCert::load_or_create(&dir, &["desk.local".into()]).unwrap();
        let b = NodeCert::load_or_create(&dir, &[]).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint_short().len(), 8);
        assert!(format!("{a:?}").contains(&a.fingerprint_short()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verifier_accepts_only_the_pinned_certificate() {
        let a = NodeCert::generate(&[]).unwrap();
        let b = NodeCert::generate(&[]).unwrap();
        let v = PinnedVerifier::new(a.fingerprint());
        let name = ServerName::try_from("192.0.2.20").unwrap();
        let now = UnixTime::now();
        assert!(
            v.verify_server_cert(
                &CertificateDer::from(a.cert_der.clone()),
                &[],
                &name,
                &[],
                now
            )
            .is_ok()
        );
        let err = v
            .verify_server_cert(
                &CertificateDer::from(b.cert_der.clone()),
                &[],
                &name,
                &[],
                now,
            )
            .unwrap_err();
        let io = io::Error::new(io::ErrorKind::InvalidData, err);
        let m = pin_mismatch(&io).expect("pin mismatch is recognisable");
        assert_eq!(m.expected, a.fingerprint());
        assert_eq!(m.got, b.fingerprint());
    }
}
