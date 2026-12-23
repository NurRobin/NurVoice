//! The pairing ticket: everything a client needs to reach and trust a node,
//! shown by the node as a QR code. No account anywhere. A node's ticket
//! carries a one-time pairing code that expires after a few minutes; the
//! client trades it once for a device token of its own
//! ([`crate::endpoints::PAIR_REDEEM`]), so a photo of the code taken later
//! is worth nothing. A ticket may instead carry the device token itself
//! (a headless server's `[[tokens]]`, or what the app keeps after pairing).
//!
//! String form: `NV1` + base32 (RFC 4648, upper case, no padding) of a
//! binary record, so the whole string fits the QR alphanumeric mode. As a
//! link that opens the app: `NURVOICE://PAIR/NV1...` (scheme and path are
//! case-insensitive; upper case keeps alphanumeric mode).
//!
//! Binary record: a sequence of fields `tag: u8, len: LEB128, bytes`,
//! followed by a CRC-32 (IEEE, little endian) over all preceding bytes.
//! Readers skip unknown tags, so v1 can gain fields; a change older readers
//! must not ignore gets a new prefix (`NV2`).
//!
//! | tag | field | bytes |
//! |---|---|---|
//! | 1 | device id | 16 |
//! | 2 | display name | UTF-8 |
//! | 3 | address URL (repeatable, in the order to try) | UTF-8 |
//! | 4 | device token (empty when the ticket carries a pairing code) | UTF-8 |
//! | 5 | TLS certificate SHA-256 | 32 |
//! | 6 | iroh endpoint id (Ed25519 public key) | 32 |
//! | 7 | iroh relay URL (repeatable) | UTF-8 |
//! | 8 | roles bit set | 1 |
//! | 9 | bridge X25519 public key | 32 |
//! | 10 | one-time pairing code | UTF-8 |
//! | 11 | NurVoice Connect base URL (bridge, relay, push gateway) | UTF-8 |
//! | 12 | device key (Ed25519), only in a ticket without tag 6, which is the same key | 32 |
//!
//! A reader from before tag 10 sees an empty token in a ticket with a
//! pairing code and turns it down as one without a token.

use serde::{Deserialize, Serialize};

use crate::api::Roles;
use crate::sync::{DeviceId, hex32, write_hex};
use crate::{ParseError, base32};

/// Prefix of the ticket string; the digit is the ticket format version.
pub const TICKET_PREFIX: &str = "NV1";
/// Prefix of the ticket as a link.
pub const TICKET_URI_PREFIX: &str = "NURVOICE://PAIR/";

/// How to reach a node by iroh: its endpoint id and the relays it uses
/// (NurVoice Connect relay by default, n0 relays as fallback, or own).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IrohAddr {
    /// The 32-byte Ed25519 public key (`iroh::EndpointId::from_bytes`).
    pub endpoint_id: [u8; 32],
    /// Relay URLs; empty means the client's configured defaults.
    pub relays: Vec<String>,
}

/// What a QR code hands from a node to a new client.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PairingTicket {
    /// The node's device id.
    pub device: DeviceId,
    /// Display name of the node ("desk", "Server").
    pub name: String,
    pub roles: Roles,
    /// Base URLs in the order to try, e.g. `https://192.0.2.20:7473`,
    /// `https://pc.netbird.cloud:7473`. Bonjour discovery comes before these
    /// and iroh after them.
    pub addrs: Vec<String>,
    /// Bearer token issued to this client; empty when the ticket carries a
    /// [`Self::pairing_code`] instead.
    pub token: String,
    /// One-time code to trade for a token at [`crate::endpoints::PAIR_REDEEM`].
    pub pairing_code: Option<String>,
    /// SHA-256 of the node's self-signed TLS certificate (DER); the client
    /// pins it instead of trusting a CA.
    pub tls_sha256: Option<[u8; 32]>,
    pub iroh: Option<IrohAddr>,
    /// The node's device key when the ticket has no [`Self::iroh`] (whose
    /// endpoint id is that key). A device that knows the node under another
    /// key turns the ticket down before it spends the code.
    pub device_key: Option<[u8; 32]>,
    /// X25519 public key the app encrypts to for the NurVoice Connect
    /// bridge ([`crate::connect::BridgeEnvelope`]).
    pub bridge_key: Option<[u8; 32]>,
    /// The NurVoice Connect server the node uses (`[node.notify]
    /// connect_url`): where the bridge mailboxes, the relay and the push
    /// gateway are. The app takes it as its Connect address unless one is set.
    pub connect_url: Option<String>,
}

impl PairingTicket {
    /// The key the node says it holds; `None` in a ticket of an older node
    /// without iroh.
    pub fn issuer_key(&self) -> Option<[u8; 32]> {
        self.iroh.as_ref().map(|i| i.endpoint_id).or(self.device_key)
    }

    /// `NV1...`
    pub fn encode(&self) -> String {
        let mut b = Vec::with_capacity(128);
        field(&mut b, 1, self.device.as_bytes());
        if !self.name.is_empty() {
            field(&mut b, 2, self.name.as_bytes());
        }
        for a in &self.addrs {
            field(&mut b, 3, a.as_bytes());
        }
        field(&mut b, 4, self.token.as_bytes());
        if let Some(fp) = &self.tls_sha256 {
            field(&mut b, 5, fp);
        }
        if let Some(i) = &self.iroh {
            field(&mut b, 6, &i.endpoint_id);
            for r in &i.relays {
                field(&mut b, 7, r.as_bytes());
            }
        }
        if self.roles != Roles::NONE {
            field(&mut b, 8, &[self.roles.0]);
        }
        if let Some(k) = &self.bridge_key {
            field(&mut b, 9, k);
        }
        if let Some(c) = &self.pairing_code {
            field(&mut b, 10, c.as_bytes());
        }
        if let Some(u) = &self.connect_url {
            field(&mut b, 11, u.as_bytes());
        }
        if let Some(k) = self.device_key.as_ref().filter(|_| self.iroh.is_none()) {
            field(&mut b, 12, k);
        }
        let crc = crc32(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        format!("{TICKET_PREFIX}{}", base32::encode(&b))
    }

    /// `NURVOICE://PAIR/NV1...`
    pub fn to_uri(&self) -> String {
        format!("{TICKET_URI_PREFIX}{}", self.encode())
    }

    /// Reads either form, any case, with spaces or dashes in between.
    pub fn decode(s: &str) -> Result<Self, ParseError> {
        let s = s.trim();
        let s = match s.get(..TICKET_URI_PREFIX.len()) {
            Some(p) if p.eq_ignore_ascii_case(TICKET_URI_PREFIX) => &s[TICKET_URI_PREFIX.len()..],
            _ => s,
        };
        let body = match s.get(..TICKET_PREFIX.len()) {
            Some(p) if p.eq_ignore_ascii_case(TICKET_PREFIX) => &s[TICKET_PREFIX.len()..],
            _ => return Err(ParseError::new("not a NurVoice v1 pairing ticket")),
        };
        let bytes =
            base32::decode(body).ok_or_else(|| ParseError::new("ticket: invalid base32"))?;
        if bytes.len() < 4 {
            return Err(ParseError::new("ticket: too short"));
        }
        let (rec, crc) = bytes.split_at(bytes.len() - 4);
        if crc32(rec).to_le_bytes() != crc {
            return Err(ParseError::new("ticket: checksum mismatch"));
        }

        let mut device = None;
        let mut token = None;
        let mut t = PairingTicket {
            device: DeviceId::default(),
            name: String::new(),
            roles: Roles::NONE,
            addrs: Vec::new(),
            token: String::new(),
            pairing_code: None,
            tls_sha256: None,
            iroh: None,
            device_key: None,
            bridge_key: None,
            connect_url: None,
        };
        let mut endpoint_id = None;
        let mut relays = Vec::new();
        let mut rest = rec;
        while !rest.is_empty() {
            let tag = rest[0];
            let (len, n) =
                leb128(&rest[1..]).ok_or_else(|| ParseError::new("ticket: bad length"))?;
            let start = 1 + n;
            let v = rest
                .get(start..start + len)
                .ok_or_else(|| ParseError::new("ticket: truncated"))?;
            rest = &rest[start + len..];
            let text = || {
                String::from_utf8(v.to_vec()).map_err(|_| ParseError::new("ticket: invalid UTF-8"))
            };
            let arr32 = || {
                <[u8; 32]>::try_from(v)
                    .map_err(|_| ParseError::new("ticket: field must be 32 bytes"))
            };
            match tag {
                1 => {
                    device = Some(DeviceId::from_bytes(
                        v.try_into()
                            .map_err(|_| ParseError::new("ticket: bad device id"))?,
                    ))
                }
                2 => t.name = text()?,
                3 => t.addrs.push(text()?),
                4 => token = Some(text()?),
                5 => t.tls_sha256 = Some(arr32()?),
                6 => endpoint_id = Some(arr32()?),
                7 => relays.push(text()?),
                9 => t.bridge_key = Some(arr32()?),
                10 => t.pairing_code = Some(text()?),
                11 => t.connect_url = Some(text()?),
                12 => t.device_key = Some(arr32()?),
                8 => {
                    t.roles = Roles(
                        *v.first()
                            .ok_or_else(|| ParseError::new("ticket: empty roles"))?,
                    )
                }
                _ => {}
            }
        }
        t.device = device.ok_or_else(|| ParseError::new("ticket: no device id"))?;
        t.token = token.ok_or_else(|| ParseError::new("ticket: no token"))?;
        t.iroh = match endpoint_id {
            Some(endpoint_id) => Some(IrohAddr {
                endpoint_id,
                relays,
            }),
            None if relays.is_empty() => None,
            None => return Err(ParseError::new("ticket: relays without endpoint id")),
        };
        Ok(t)
    }
}

/// Body of `POST /v1/pair/redeem`.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RedeemRequest {
    /// The ticket's [`PairingTicket::pairing_code`].
    pub code: String,
    /// A secret of the client for this pairing (32 hex digits or more),
    /// the same in every try. When the answer to a redeemed code got lost,
    /// the same code with the same attempt within
    /// [`REDEEM_REPEAT_SECS`] brings a new token for that pairing (the
    /// lost one stops working) instead of "used already".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    /// Proof of the device key an introduction code is bound to; without
    /// it such a code is worthless ([`crate::devices`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<crate::devices::RedeemProof>,
}

/// How long after a redeem the same code and attempt may be redeemed again.
pub const REDEEM_REPEAT_SECS: u64 = 600;

/// Answer of a redeemed code: the client's own device token, shown this
/// once. A code that is unknown, used or expired gets a 403 that does not
/// say which.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct RedeemAnswer {
    pub token: String,
    /// Whether the node took the client as one of the user's own devices (a
    /// foreign client, a tester, is not). An older node does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<Box<crate::devices::IssuerProof>>,
}

impl std::str::FromStr for PairingTicket {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::decode(s)
    }
}

/// A certificate fingerprint as 64 hex digits (for display and Bonjour TXT).
pub fn fingerprint_hex(fp: &[u8; 32]) -> String {
    struct H<'a>(&'a [u8]);
    impl std::fmt::Display for H<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write_hex(f, self.0)
        }
    }
    H(fp).to_string()
}

/// Parses 64 hex digits (an iroh endpoint id or a fingerprint).
pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    hex32(s)
}

fn field(out: &mut Vec<u8>, tag: u8, v: &[u8]) {
    out.push(tag);
    let mut n = v.len();
    loop {
        let byte = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    out.extend_from_slice(v);
}

/// (value, bytes consumed); at most 4 bytes (lengths up to 256 MiB).
fn leb128(b: &[u8]) -> Option<(usize, usize)> {
    let mut v = 0usize;
    for (i, &byte) in b.iter().take(4).enumerate() {
        v |= ((byte & 0x7f) as usize) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// CRC-32 (IEEE 802.3, reflected, as in zlib).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> PairingTicket {
        PairingTicket {
            device: DeviceId::parse("6f9c1a52-3b7e-4d10-9a7c-2f1e0b9d8c71").unwrap(),
            name: "Büro-PC".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            addrs: vec![
                "https://192.0.2.20:7473".into(),
                "https://pc.example.net:7473".into(),
            ],
            token: String::new(),
            pairing_code: Some("NVP_4K7Q2M9XW3RZ5B8D6F1H0J".into()), // gitleaks:allow (made up)
            tls_sha256: Some([0x5a; 32]),
            iroh: Some(IrohAddr {
                endpoint_id: [7; 32],
                relays: vec![
                    "https://relay.example.org".into(),
                    "https://relay2.example.org".into(),
                ],
            }),
            device_key: None,
            bridge_key: Some([0x11; 32]),
            connect_url: Some("https://connect.example.org".into()),
        }
    }

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn round_trip_full_and_minimal() {
        let t = full();
        let s = t.encode();
        assert!(s.starts_with("NV1"));
        assert!(
            s.bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
            "{s}"
        );
        assert_eq!(PairingTicket::decode(&s).unwrap(), t);
        assert_eq!(PairingTicket::decode(&t.to_uri()).unwrap(), t);
        assert_eq!(
            PairingTicket::decode(&t.to_uri().to_lowercase()).unwrap(),
            t
        );
        assert!(
            t.to_uri()
                .bytes()
                .all(|c| b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:".contains(&c))
        );

        let m = PairingTicket {
            device: DeviceId::new(),
            name: String::new(),
            roles: Roles::NONE,
            addrs: vec![],
            token: "t".into(),
            pairing_code: None,
            tls_sha256: None,
            iroh: None,
            device_key: None,
            bridge_key: None,
            connect_url: None,
        };
        assert_eq!(m.encode().parse::<PairingTicket>().unwrap(), m);
    }

    #[test]
    fn fits_a_qr_code() {
        // Even with every field set the link fits QR version 14 at error
        // level M (528 alphanumeric characters), which a phone reads off a
        // screen without trouble; a typical ticket is far shorter.
        let s = full().to_uri();
        assert!(s.len() <= 528, "{} chars", s.len());
    }

    #[test]
    fn groups_and_spaces_are_ignored() {
        let s = full().encode();
        let spaced: String = s
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("-");
        assert_eq!(
            PairingTicket::decode(&format!("  {spaced}\n")).unwrap(),
            full()
        );
    }

    #[test]
    fn corruption_is_detected() {
        let s = full().encode();
        let mut b = s.into_bytes();
        let i = b.len() / 2;
        b[i] = if b[i] == b'A' { b'B' } else { b'A' };
        let e = PairingTicket::decode(std::str::from_utf8(&b).unwrap()).unwrap_err();
        assert!(e.0.contains("checksum") || e.0.contains("base32"), "{e}");
        assert!(PairingTicket::decode("NV2AAAA").is_err());
        assert!(PairingTicket::decode("hello").is_err());
    }

    #[test]
    fn unknown_tags_are_skipped() {
        let mut b = Vec::new();
        field(&mut b, 1, &[1; 16]);
        field(&mut b, 99, &[0; 300]);
        field(&mut b, 4, b"tok");
        b.extend_from_slice(&crc32(&b).to_le_bytes());
        let t = PairingTicket::decode(&format!("NV1{}", base32::encode(&b))).unwrap();
        assert_eq!(t.token, "tok");
        assert_eq!(t.device, DeviceId::from_bytes([1; 16]));
    }

    #[test]
    fn the_device_key_travels_only_without_iroh() {
        let mut t = full();
        assert_eq!(t.issuer_key(), Some([7; 32]));
        t.device_key = Some([7; 32]);
        assert_eq!(t.encode(), full().encode(), "iroh names the key already");
        t.iroh = None;
        let back = PairingTicket::decode(&t.encode()).unwrap();
        assert_eq!((back.issuer_key(), &back), (Some([7; 32]), &t));
    }

    #[test]
    fn a_pairing_code_leaves_the_token_field_empty() {
        let t = full();
        let back = PairingTicket::decode(&t.encode()).unwrap();
        assert_eq!(
            back.pairing_code.as_deref(),
            Some("NVP_4K7Q2M9XW3RZ5B8D6F1H0J")
        );
        assert_eq!(back.token, "", "older readers find tag 4, but empty");
        let without = PairingTicket {
            pairing_code: None,
            ..t
        };
        assert_eq!(
            PairingTicket::decode(&without.encode())
                .unwrap()
                .pairing_code,
            None
        );
    }

    #[test]
    fn redeem_bodies_are_snake_case_json() {
        let r: RedeemRequest = serde_json::from_str(r#"{"code":"abc"}"#).unwrap();
        assert_eq!(r.code, "abc");
        let a = serde_json::to_string(&RedeemAnswer { token: "t".into(), own: None, issuer: None }).unwrap();
        assert_eq!(a, r#"{"token":"t"}"#);
    }

    #[test]
    fn hex_helpers() {
        let fp = [0xab; 32];
        assert_eq!(parse_hex32(&fingerprint_hex(&fp)), Some(fp));
    }
}
