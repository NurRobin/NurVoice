//! App Attest, prepared instead of accounts: a registration can carry the
//! attestation object of a fresh App Attest key, which proves it comes
//! from a genuine copy of the app on a real Apple device.
//!
//! Wire format of `PushRegister::attestation`: standard base64 of the CBOR
//! attestation object returned by `DCAppAttestService.attestKey`, created
//! with `clientDataHash = SHA-256(token_hex_lowercase || "\n" || topic)`.
//! That binds the attestation to this registration; a replayed one can only
//! register the same token again.
//!
//! Checked as Apple describes it: certificate chain to the App Attest root,
//! the nonce extension against SHA-256(authData || clientDataHash), the
//! key id against the credential id, the RP id hash against the configured
//! app ids, counter 0 and the production (or allowed development) AAGUID.
//! The receipt is not used, so nothing here needs an Apple account; the
//! tests run against a generated stand-in root.

use base64::Engine;
use ciborium::Value;
use ring::digest;
use x509_parser::prelude::*;

/// Apple App Attestation Root CA, valid until 2045.
pub const APPLE_ROOT_PEM: &[u8] = include_bytes!("apple_app_attestation_root_ca.pem");

/// OID of the nonce extension in the credential certificate.
const NONCE_OID: &str = "1.2.840.113635.100.8.2";
const AAGUID_PRODUCTION: &[u8; 16] = b"appattest\0\0\0\0\0\0\0";
const AAGUID_DEVELOPMENT: &[u8; 16] = b"appattestdevelop";

pub trait AttestationVerifier: Send + Sync {
    /// `Ok` for a valid attestation of this token and topic, `Err` with the
    /// reason otherwise.
    fn verify(
        &self,
        attestation_b64: &str,
        token_hex: &str,
        topic: &str,
        now_s: i64,
    ) -> Result<(), String>;
}

pub fn client_data_hash(token_hex: &str, topic: &str) -> [u8; 32] {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(token_hex.as_bytes());
    ctx.update(b"\n");
    ctx.update(topic.as_bytes());
    sha256_finish(ctx)
}

fn sha256(data: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, data)
        .as_ref()
        .try_into()
        .expect("32 bytes")
}

fn sha256_finish(ctx: digest::Context) -> [u8; 32] {
    ctx.finish().as_ref().try_into().expect("32 bytes")
}

pub struct AppAttest {
    roots: Vec<Vec<u8>>,
    app_id_hashes: Vec<[u8; 32]>,
    allow_development: bool,
}

impl AppAttest {
    /// `roots_pem`: one or more PEM certificates; `app_ids`: `TEAMID.bundle.id`.
    pub fn new(
        roots_pem: &[u8],
        app_ids: &[String],
        allow_development: bool,
    ) -> anyhow::Result<Self> {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject;
        let roots = CertificateDer::pem_slice_iter(roots_pem)
            .map(|c| c.map(|c| c.to_vec()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("App Attest root: {e}"))?;
        anyhow::ensure!(!roots.is_empty(), "App Attest root: no certificate");
        for r in &roots {
            let (_, cert) =
                parse_x509_certificate(r).map_err(|e| anyhow::anyhow!("App Attest root: {e}"))?;
            cert.verify_signature(None)
                .map_err(|e| anyhow::anyhow!("App Attest root is not self-signed: {e}"))?;
        }
        Ok(Self {
            roots,
            app_id_hashes: app_ids.iter().map(|a| sha256(a.as_bytes())).collect(),
            allow_development,
        })
    }

    pub fn apple(app_ids: &[String], allow_development: bool) -> anyhow::Result<Self> {
        Self::new(APPLE_ROOT_PEM, app_ids, allow_development)
    }

    fn verify_chain(&self, x5c: &[Vec<u8>], now_s: i64) -> Result<(), String> {
        let now = ASN1Time::from_timestamp(now_s).map_err(|e| e.to_string())?;
        let certs = x5c
            .iter()
            .map(|der| {
                parse_x509_certificate(der)
                    .map(|(_, c)| c)
                    .map_err(|e| format!("bad certificate: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (i, c) in certs.iter().enumerate() {
            if !c.validity().is_valid_at(now) {
                return Err(format!("certificate {i} is not valid now"));
            }
            if i > 0 {
                let is_ca = c
                    .basic_constraints()
                    .ok()
                    .flatten()
                    .is_some_and(|b| b.value.ca);
                if !is_ca {
                    return Err(format!("certificate {i} is not a CA"));
                }
            }
            if let Some(issuer) = certs.get(i + 1) {
                c.verify_signature(Some(issuer.public_key()))
                    .map_err(|e| format!("certificate {i} not signed by {}: {e}", i + 1))?;
            }
        }
        let top = certs.last().ok_or("empty x5c")?;
        for root in &self.roots {
            let Ok((_, root)) = parse_x509_certificate(root) else {
                continue;
            };
            if root.validity().is_valid_at(now)
                && top.issuer() == root.subject()
                && top.verify_signature(Some(root.public_key())).is_ok()
            {
                return Ok(());
            }
        }
        Err("chain does not end at the App Attest root".into())
    }
}

impl AttestationVerifier for AppAttest {
    fn verify(
        &self,
        attestation_b64: &str,
        token_hex: &str,
        topic: &str,
        now_s: i64,
    ) -> Result<(), String> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(attestation_b64.trim())
            .map_err(|_| "attestation is not base64")?;
        let obj: Value =
            ciborium::de::from_reader(raw.as_slice()).map_err(|_| "attestation is not CBOR")?;
        let fmt = map_get(&obj, "fmt").and_then(Value::as_text);
        if fmt != Some("apple-appattest") {
            return Err("fmt is not apple-appattest".into());
        }
        let stmt = map_get(&obj, "attStmt").ok_or("attStmt missing")?;
        let x5c: Vec<Vec<u8>> = map_get(stmt, "x5c")
            .and_then(Value::as_array)
            .ok_or("x5c missing")?
            .iter()
            .map(|v| v.as_bytes().cloned().ok_or("x5c entry is not bytes"))
            .collect::<Result<_, _>>()?;
        if x5c.len() < 2 {
            return Err("x5c needs credential and intermediate certificate".into());
        }
        let auth_data = map_get(&obj, "authData")
            .and_then(Value::as_bytes)
            .ok_or("authData missing")?;

        self.verify_chain(&x5c, now_s)?;

        let (_, leaf) = parse_x509_certificate(&x5c[0]).map_err(|e| e.to_string())?;
        let mut ctx = digest::Context::new(&digest::SHA256);
        ctx.update(auth_data);
        ctx.update(&client_data_hash(token_hex, topic));
        let nonce = sha256_finish(ctx);
        let ext = leaf
            .iter_extensions()
            .find(|e| e.oid.to_id_string() == NONCE_OID)
            .ok_or("nonce extension missing")?;
        if nonce_from_extension(ext.value) != Some(&nonce[..]) {
            return Err("nonce does not match".into());
        }

        let key_id = sha256(leaf.public_key().subject_public_key.data.as_ref());
        // authData: rpIdHash(32) flags(1) signCount(4) aaguid(16) credIdLen(2) credId
        if auth_data.len() < 55 {
            return Err("authData too short".into());
        }
        let rp_id_hash: &[u8] = &auth_data[..32];
        if !self.app_id_hashes.iter().any(|h| h[..] == *rp_id_hash) {
            return Err("app id not allowed".into());
        }
        if auth_data[33..37] != [0, 0, 0, 0] {
            return Err("counter is not 0".into());
        }
        let aaguid = &auth_data[37..53];
        let aaguid_ok =
            aaguid == AAGUID_PRODUCTION || (self.allow_development && aaguid == AAGUID_DEVELOPMENT);
        if !aaguid_ok {
            return Err("environment (aaguid) not allowed".into());
        }
        let cred_len = u16::from_be_bytes([auth_data[53], auth_data[54]]) as usize;
        if auth_data.get(55..55 + cred_len) != Some(&key_id[..]) {
            return Err("credential id is not the key id".into());
        }
        Ok(())
    }
}

fn map_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_map()?
        .iter()
        .find(|(k, _)| k.as_text() == Some(key))
        .map(|(_, v)| v)
}

/// The extension value is `SEQUENCE { [1] EXPLICIT OCTET STRING nonce }`.
fn nonce_from_extension(v: &[u8]) -> Option<&[u8]> {
    let (tag, seq, _) = der_tlv(v)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, inner, _) = der_tlv(seq)?;
    if tag != 0xA1 {
        return None;
    }
    let (tag, nonce, _) = der_tlv(inner)?;
    (tag == 0x04).then_some(nonce)
}

/// One DER element: (tag, contents, rest). Short and long length forms.
fn der_tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let first = *b.get(1)? as usize;
    let (len, start) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let end = start.checked_add(len)?;
    Some((tag, b.get(start..end)?, b.get(end..)?))
}

#[cfg(test)]
pub(crate) mod testkit {
    //! A stand-in App Attest CA that issues attestation objects the way an
    //! iPhone would, for tests without an Apple device or account.
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, CustomExtension, DnType, IsCa, Issuer, KeyPair,
        PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384,
    };

    pub struct FakeApple {
        pub root_pem: String,
        root_params: CertificateParams,
        root_key: KeyPair,
    }

    pub struct Options<'a> {
        pub app_id: &'a str,
        pub development: bool,
        pub counter: u32,
        /// Sign the credential certificate with a different intermediate
        /// than the one sent in x5c.
        pub foreign_intermediate: bool,
    }

    impl Default for Options<'_> {
        fn default() -> Self {
            Self {
                app_id: "TEAMID1234.app.example.voice",
                development: false,
                counter: 0,
                foreign_intermediate: false,
            }
        }
    }

    fn ca_params(cn: &str) -> CertificateParams {
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.distinguished_name.push(DnType::CommonName, cn);
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p
    }

    impl FakeApple {
        pub fn new() -> Self {
            let root_key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
            let root_params = ca_params("Test App Attestation Root CA");
            let root = root_params.self_signed(&root_key).unwrap();
            Self {
                root_pem: root.pem(),
                root_params,
                root_key,
            }
        }

        fn intermediate(&self) -> (CertificateParams, KeyPair, Vec<u8>) {
            let key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap();
            let params = ca_params("Test App Attestation CA 1");
            let issuer = Issuer::from_params(&self.root_params, &self.root_key);
            let der = params.signed_by(&key, &issuer).unwrap().der().to_vec();
            (params, key, der)
        }

        /// Base64 attestation object for `token`/`topic`.
        pub fn attest(&self, token_hex: &str, topic: &str, o: &Options) -> String {
            let (int_params, int_key, int_der) = self.intermediate();
            let cred_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
            let key_id = sha256(cred_key.public_key_raw());

            let mut auth = Vec::new();
            auth.extend_from_slice(&sha256(o.app_id.as_bytes()));
            auth.push(0x40);
            auth.extend_from_slice(&o.counter.to_be_bytes());
            auth.extend_from_slice(if o.development {
                AAGUID_DEVELOPMENT
            } else {
                AAGUID_PRODUCTION
            });
            auth.extend_from_slice(&(key_id.len() as u16).to_be_bytes());
            auth.extend_from_slice(&key_id);

            let mut ctx = digest::Context::new(&digest::SHA256);
            ctx.update(&auth);
            ctx.update(&client_data_hash(token_hex, topic));
            let nonce = sha256_finish(ctx);
            // SEQUENCE { [1] { OCTET STRING nonce } }
            let mut ext = vec![0x30, 36, 0xA1, 34, 0x04, 32];
            ext.extend_from_slice(&nonce);

            let mut leaf = CertificateParams::new(Vec::<String>::new()).unwrap();
            leaf.distinguished_name
                .push(DnType::CommonName, "credential");
            leaf.custom_extensions = vec![CustomExtension::from_oid_content(
                &[1, 2, 840, 113635, 100, 8, 2],
                ext,
            )];
            let leaf_der = if o.foreign_intermediate {
                let (p, k, _) = self.intermediate();
                leaf.signed_by(&cred_key, &Issuer::from_params(&p, &k))
            } else {
                leaf.signed_by(&cred_key, &Issuer::from_params(&int_params, &int_key))
            }
            .unwrap()
            .der()
            .to_vec();

            let obj = Value::Map(vec![
                (
                    Value::Text("fmt".into()),
                    Value::Text("apple-appattest".into()),
                ),
                (
                    Value::Text("attStmt".into()),
                    Value::Map(vec![
                        (
                            Value::Text("x5c".into()),
                            Value::Array(vec![Value::Bytes(leaf_der), Value::Bytes(int_der)]),
                        ),
                        (Value::Text("receipt".into()), Value::Bytes(vec![1, 2, 3])),
                    ]),
                ),
                (Value::Text("authData".into()), Value::Bytes(auth)),
            ]);
            let mut out = Vec::new();
            ciborium::ser::into_writer(&obj, &mut out).unwrap();
            base64::engine::general_purpose::STANDARD.encode(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{FakeApple, Options};
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const TOPIC: &str = "app.example.voice";

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn verifier(fake: &FakeApple, dev: bool) -> AppAttest {
        AppAttest::new(
            fake.root_pem.as_bytes(),
            &["TEAMID1234.app.example.voice".into()],
            dev,
        )
        .unwrap()
    }

    #[test]
    fn apple_root_loads() {
        AppAttest::apple(&["TEAMID1234.app.example.voice".into()], false).unwrap();
    }

    #[test]
    fn valid_attestation_passes() {
        let fake = FakeApple::new();
        let a = fake.attest(TOKEN, TOPIC, &Options::default());
        verifier(&fake, false)
            .verify(&a, TOKEN, TOPIC, now())
            .unwrap();
    }

    #[test]
    fn bound_to_token_and_topic() {
        let fake = FakeApple::new();
        let v = verifier(&fake, false);
        let a = fake.attest(TOKEN, TOPIC, &Options::default());
        let other = TOKEN.replace('0', "f");
        assert_eq!(
            v.verify(&a, &other, TOPIC, now()),
            Err("nonce does not match".into())
        );
        assert!(v.verify(&a, TOKEN, "app.example.other", now()).is_err());
    }

    #[test]
    fn foreign_root_or_chain_fails() {
        let fake = FakeApple::new();
        let a = fake.attest(TOKEN, TOPIC, &Options::default());
        // the real Apple root did not sign the stand-in chain
        let apple = AppAttest::apple(&["TEAMID1234.app.example.voice".into()], false).unwrap();
        assert!(apple.verify(&a, TOKEN, TOPIC, now()).is_err());
        let broken = fake.attest(
            TOKEN,
            TOPIC,
            &Options {
                foreign_intermediate: true,
                ..Default::default()
            },
        );
        let err = verifier(&fake, false)
            .verify(&broken, TOKEN, TOPIC, now())
            .unwrap_err();
        assert!(err.contains("not signed"), "{err}");
    }

    #[test]
    fn app_id_counter_and_environment() {
        let fake = FakeApple::new();
        let wrong_app = fake.attest(
            TOKEN,
            TOPIC,
            &Options {
                app_id: "OTHERTEAM1.app.example.voice",
                ..Default::default()
            },
        );
        assert_eq!(
            verifier(&fake, false).verify(&wrong_app, TOKEN, TOPIC, now()),
            Err("app id not allowed".into())
        );
        let counted = fake.attest(
            TOKEN,
            TOPIC,
            &Options {
                counter: 1,
                ..Default::default()
            },
        );
        assert!(
            verifier(&fake, false)
                .verify(&counted, TOKEN, TOPIC, now())
                .is_err()
        );
        let dev = fake.attest(
            TOKEN,
            TOPIC,
            &Options {
                development: true,
                ..Default::default()
            },
        );
        assert!(
            verifier(&fake, false)
                .verify(&dev, TOKEN, TOPIC, now())
                .is_err()
        );
        verifier(&fake, true)
            .verify(&dev, TOKEN, TOPIC, now())
            .unwrap();
    }

    #[test]
    fn garbage_is_refused() {
        let fake = FakeApple::new();
        let v = verifier(&fake, false);
        assert!(v.verify("%%%", TOKEN, TOPIC, now()).is_err());
        assert!(v.verify("AAAA", TOKEN, TOPIC, now()).is_err());
        let mut out = Vec::new();
        ciborium::ser::into_writer(&Value::Map(vec![]), &mut out).unwrap();
        let empty = base64::engine::general_purpose::STANDARD.encode(out);
        assert!(v.verify(&empty, TOKEN, TOPIC, now()).is_err());
    }

    #[test]
    fn der_lengths() {
        assert_eq!(
            der_tlv(&[0x04, 0x01, 0xAA]),
            Some((0x04, &[0xAA][..], &[][..]))
        );
        let mut long = vec![0x04, 0x81, 0x80];
        long.extend(std::iter::repeat_n(7u8, 0x80));
        assert_eq!(der_tlv(&long).unwrap().1.len(), 0x80);
        assert_eq!(der_tlv(&[0x04, 0x05, 0x00]), None);
    }
}
