//! The signed AppTransaction (StoreKit 2, `AppTransaction.shared`): Apple's
//! statement that this app was obtained by an Apple account, in which
//! environment, with a stable `appTransactionId` per account and app.
//!
//! It is a JWS in compact form. Checked here without any Apple account or
//! network access: the `x5c` chain up to a trusted root (Apple Root CA G3
//! in production, a test CA in tests; the root is a parameter), the marker
//! extensions that tell an App Store signing certificate from any other
//! certificate Apple issues (a free developer certificate chains to the
//! same root and must not pass), and the ES256 signature. The verifier
//! reads `bundleId`, `appTransactionId` and `environment`; whether the
//! bundle id is the right one is the caller's decision.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::Deserialize;
use x509_parser::prelude::*;

use crate::attest::{load_roots, verify_chain};

/// Apple Root CA - G3, valid until 2039 (SHA-256 fingerprint
/// 63343abfb89a6a03ebb57e9b3f5fa7be7c4f5c756f3017b3a8c488c3653e9179).
pub const APPLE_ROOT_G3_PEM: &[u8] = include_bytes!("apple_root_ca_g3.pem");

/// Marker extension of the leaf certificate that signs App Store JWS.
const LEAF_MARKER_OID: &str = "1.2.840.113635.100.6.11.1";
/// Marker extension of the intermediate (Apple WWDR) above it.
const INTERMEDIATE_MARKER_OID: &str = "1.2.840.113635.100.6.2.1";

/// The App Store environment a transaction was made in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Environment {
    Production,
    /// TestFlight, the App Store sandbox and local Xcode runs: purchases
    /// here are free and prove nothing.
    Sandbox,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppTransaction {
    pub bundle_id: String,
    pub app_transaction_id: String,
    pub environment: Environment,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    x5c: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    bundle_id: String,
    app_transaction_id: Option<String>,
    environment: String,
}

pub struct AppTransactionVerifier {
    roots: Vec<Vec<u8>>,
}

impl AppTransactionVerifier {
    /// `roots_pem`: the trusted root certificates (PEM).
    pub fn new(roots_pem: &[u8]) -> anyhow::Result<Self> {
        Ok(Self {
            roots: load_roots(roots_pem, "AppTransaction root")?,
        })
    }

    pub fn apple() -> anyhow::Result<Self> {
        Self::new(APPLE_ROOT_G3_PEM)
    }

    /// Verifies `jws` at `now_s` (Unix seconds) and reads it.
    pub fn verify(&self, jws: &str, now_s: i64) -> Result<AppTransaction, String> {
        let mut parts = jws.trim().split('.');
        let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("not a compact JWS".into());
        };
        let header: Header = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(h)
                .map_err(|_| "JWS header is not base64url")?,
        )
        .map_err(|_| "JWS header is not JSON")?;
        if header.alg != "ES256" {
            return Err("JWS algorithm is not ES256".into());
        }
        let x5c = header
            .x5c
            .iter()
            .map(|c| STANDARD.decode(c).map_err(|_| "x5c entry is not base64"))
            .collect::<Result<Vec<_>, _>>()?;
        if x5c.len() < 2 {
            return Err("x5c needs a leaf and an intermediate certificate".into());
        }
        verify_chain(&self.roots, &x5c, now_s)?;
        let (_, leaf) = parse_x509_certificate(&x5c[0]).map_err(|e| e.to_string())?;
        let (_, intermediate) = parse_x509_certificate(&x5c[1]).map_err(|e| e.to_string())?;
        if !has_extension(&leaf, LEAF_MARKER_OID) {
            return Err("leaf certificate is not an App Store signing certificate".into());
        }
        if !has_extension(&intermediate, INTERMEDIATE_MARKER_OID) {
            return Err("intermediate certificate is not Apple's App Store intermediate".into());
        }

        let sig = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| "JWS signature is not base64url")?;
        let signed = &jws.trim()[..h.len() + 1 + p.len()];
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            leaf.public_key().subject_public_key.data.as_ref(),
        )
        .verify(signed.as_bytes(), &sig)
        .map_err(|_| "JWS signature is not valid")?;

        let payload: Payload = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(p)
                .map_err(|_| "JWS payload is not base64url")?,
        )
        .map_err(|_| "JWS payload is not an AppTransaction")?;
        let app_transaction_id = payload
            .app_transaction_id
            .filter(|id| !id.is_empty() && id.len() <= 64)
            .ok_or("appTransactionId missing")?;
        let environment = match payload.environment.as_str() {
            "Production" => Environment::Production,
            "Sandbox" | "Xcode" => Environment::Sandbox,
            _ => return Err("unknown environment".into()),
        };
        Ok(AppTransaction {
            bundle_id: payload.bundle_id,
            app_transaction_id,
            environment,
        })
    }
}

fn has_extension(cert: &X509Certificate<'_>, oid: &str) -> bool {
    cert.iter_extensions().any(|e| e.oid.to_id_string() == oid)
}

#[cfg(test)]
pub(crate) mod testkit {
    //! A stand-in Apple CA that issues AppTransaction JWS the way the App
    //! Store does, for tests without an Apple account.
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, CustomExtension, DnType, IsCa, Issuer, KeyPair,
        PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384,
    };
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};

    pub struct FakeStore {
        pub root_pem: String,
        root_der: Vec<u8>,
        root_params: CertificateParams,
        root_key: KeyPair,
    }

    pub struct Options<'a> {
        pub bundle_id: &'a str,
        pub transaction_id: &'a str,
        pub environment: &'a str,
        /// Leave out the App Store marker extensions, like a developer
        /// certificate chained to the same root.
        pub no_markers: bool,
        pub alg: &'a str,
    }

    impl Default for Options<'_> {
        fn default() -> Self {
            Self {
                bundle_id: "app.example.voice",
                transaction_id: "100000000000001",
                environment: "Production",
                no_markers: false,
                alg: "ES256",
            }
        }
    }

    fn marker(oid: &[u64]) -> CustomExtension {
        // DER NULL, as Apple's marker extensions carry
        CustomExtension::from_oid_content(oid, vec![0x05, 0x00])
    }

    impl FakeStore {
        pub fn new() -> Self {
            let root_key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
            let mut root_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            root_params
                .distinguished_name
                .push(DnType::CommonName, "Test Apple Root CA - G3");
            root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let root = root_params.self_signed(&root_key).unwrap();
            Self {
                root_pem: root.pem(),
                root_der: root.der().to_vec(),
                root_params,
                root_key,
            }
        }

        /// A compact JWS over `{bundleId, appTransactionId, environment}`.
        pub fn jws(&self, o: &Options) -> String {
            let int_key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
            let mut int_params = CertificateParams::new(Vec::<String>::new()).unwrap();
            int_params
                .distinguished_name
                .push(DnType::CommonName, "Test Apple WWDR");
            int_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            if !o.no_markers {
                int_params.custom_extensions = vec![marker(&[1, 2, 840, 113635, 100, 6, 2, 1])];
            }
            let root_issuer = Issuer::from_params(&self.root_params, &self.root_key);
            let int_der = int_params
                .clone()
                .signed_by(&int_key, &root_issuer)
                .unwrap()
                .der()
                .to_vec();

            let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
            let mut leaf = CertificateParams::new(Vec::<String>::new()).unwrap();
            leaf.distinguished_name
                .push(DnType::CommonName, "Test App Store signing");
            if !o.no_markers {
                leaf.custom_extensions = vec![marker(&[1, 2, 840, 113635, 100, 6, 11, 1])];
            }
            let leaf_der = leaf
                .signed_by(&leaf_key, &Issuer::from_params(&int_params, &int_key))
                .unwrap()
                .der()
                .to_vec();

            let header = serde_json::json!({
                "alg": o.alg,
                "x5c": [STANDARD.encode(&leaf_der), STANDARD.encode(&int_der), STANDARD.encode(&self.root_der)],
            });
            let payload = serde_json::json!({
                "bundleId": o.bundle_id,
                "appTransactionId": o.transaction_id,
                "environment": o.environment,
            });
            let signing_input = format!(
                "{}.{}",
                URL_SAFE_NO_PAD.encode(header.to_string()),
                URL_SAFE_NO_PAD.encode(payload.to_string())
            );
            let rng = SystemRandom::new();
            let key = EcdsaKeyPair::from_pkcs8(
                &ECDSA_P256_SHA256_FIXED_SIGNING,
                &leaf_key.serialize_der(),
                &rng,
            )
            .unwrap();
            let sig = key.sign(&rng, signing_input.as_bytes()).unwrap();
            format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{FakeStore, Options};
    use super::*;

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn verifier(fake: &FakeStore) -> AppTransactionVerifier {
        AppTransactionVerifier::new(fake.root_pem.as_bytes()).unwrap()
    }

    #[test]
    fn apple_root_loads_and_has_the_known_fingerprint() {
        AppTransactionVerifier::apple().unwrap();
        let der = load_roots(APPLE_ROOT_G3_PEM, "root").unwrap().remove(0);
        let fp = ring::digest::digest(&ring::digest::SHA256, &der);
        let hex: String = fp.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "63343abfb89a6a03ebb57e9b3f5fa7be7c4f5c756f3017b3a8c488c3653e9179"
        );
    }

    #[test]
    fn valid_transaction_is_read() {
        let fake = FakeStore::new();
        let t = verifier(&fake)
            .verify(&fake.jws(&Options::default()), now())
            .unwrap();
        assert_eq!(t.bundle_id, "app.example.voice");
        assert_eq!(t.app_transaction_id, "100000000000001");
        assert_eq!(t.environment, Environment::Production);
        for (name, env) in [
            ("Sandbox", Environment::Sandbox),
            ("Xcode", Environment::Sandbox),
        ] {
            let jws = fake.jws(&Options {
                environment: name,
                ..Default::default()
            });
            assert_eq!(
                verifier(&fake).verify(&jws, now()).unwrap().environment,
                env
            );
        }
        let odd = fake.jws(&Options {
            environment: "LocalTesting",
            ..Default::default()
        });
        assert!(verifier(&fake).verify(&odd, now()).is_err());
    }

    #[test]
    fn foreign_root_is_refused() {
        let fake = FakeStore::new();
        let jws = fake.jws(&Options::default());
        assert!(
            AppTransactionVerifier::apple()
                .unwrap()
                .verify(&jws, now())
                .is_err()
        );
        assert!(verifier(&FakeStore::new()).verify(&jws, now()).is_err());
    }

    #[test]
    fn certificates_without_the_store_markers_are_refused() {
        let fake = FakeStore::new();
        let jws = fake.jws(&Options {
            no_markers: true,
            ..Default::default()
        });
        let err = verifier(&fake).verify(&jws, now()).unwrap_err();
        assert!(err.contains("App Store"), "{err}");
    }

    #[test]
    fn tampering_and_garbage_are_refused() {
        let fake = FakeStore::new();
        let v = verifier(&fake);
        let jws = fake.jws(&Options::default());
        let parts: Vec<&str> = jws.split('.').collect();
        let other = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"bundleId": "app.example.voice", "appTransactionId": "2", "environment": "Production"})
                .to_string(),
        );
        let forged = format!("{}.{other}.{}", parts[0], parts[2]);
        assert_eq!(
            v.verify(&forged, now()),
            Err("JWS signature is not valid".into())
        );
        let none = fake.jws(&Options {
            alg: "none",
            ..Default::default()
        });
        assert!(v.verify(&none, now()).is_err());
        for bad in ["", "a.b", "a.b.c", "a.b.c.d", "%%%.%%%.%%%"] {
            assert!(v.verify(bad, now()).is_err(), "{bad}");
        }
    }

    #[test]
    fn certificates_expire() {
        let fake = FakeStore::new();
        let jws = fake.jws(&Options::default());
        // rcgen's default validity ends in 4096
        let far = 100_000_000_000;
        assert!(verifier(&fake).verify(&jws, far).is_err());
    }
}
