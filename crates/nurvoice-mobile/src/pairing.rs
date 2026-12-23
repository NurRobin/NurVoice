//! Pairing: a scanned QR code (`NURVOICE://PAIR/NV1...` or `NV1...`) gives
//! the node's id, addresses, certificate pin, iroh address and bridge key,
//! and a one-time code the core redeems at the node for this device's
//! token (or, from a headless server, the token itself). `m_nodes` keeps
//! the ticket without token and code ([`stored_form`]); the token goes to
//! the app's secret store and never leaves the core otherwise.

use nurvoice_proto::api::Roles;
use nurvoice_proto::pairing::{PairingTicket, fingerprint_hex};

use crate::types::{PairedNode, Role};

pub fn roles_of(r: Roles) -> Vec<Role> {
    let mut v = Vec::new();
    if r.contains(Roles::COLLECTION) {
        v.push(Role::Collection);
    }
    if r.contains(Roles::COMPUTE) {
        v.push(Role::Compute);
    }
    if r.contains(Roles::ROUTER) {
        v.push(Role::Router);
    }
    v
}

/// The ticket as the app shows it.
pub fn view(t: &PairingTicket, paired_ms: u64, active: bool, flags: Flags) -> PairedNode {
    PairedNode {
        device: t.device.to_string(),
        name: t.name.clone(),
        roles: roles_of(t.roles),
        addrs: t.addrs.clone(),
        tls_sha256: t.tls_sha256.as_ref().map(fingerprint_hex),
        iroh_id: t.iroh.as_ref().map(|i| fingerprint_hex(&i.endpoint_id)),
        relays: t
            .iroh
            .as_ref()
            .map(|i| i.relays.clone())
            .unwrap_or_default(),
        bridge: t.bridge_key.is_some(),
        connect_url: t.connect_url.clone(),
        paired_ms,
        active,
        own: flags.own,
        claims_own: flags.claims_own,
        enabled: flags.enabled,
    }
}

/// The ownership columns of a paired node.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flags {
    pub own: Option<bool>,
    pub claims_own: Option<bool>,
    pub enabled: bool,
}

/// Parses a scanned code and checks that the node can be reached in some
/// way at all.
pub fn parse(code: &str) -> Result<PairingTicket, String> {
    let t = parse_stored(code)?;
    if t.token.is_empty()
        && t.pairing_code
            .as_deref()
            .is_none_or(|c| c.trim().is_empty())
    {
        return Err("the code carries neither a pairing code nor a device token".into());
    }
    Ok(t)
}

/// Whether two tickets of one device name the same node keys. A key the
/// older ticket did not have yet (a node that got iroh or the bridge later)
/// may be added; one it had may not change or vanish.
pub fn same_keys(old: &PairingTicket, new: &PairingTicket) -> bool {
    fn kept<T: PartialEq>(old: &Option<T>, new: &Option<T>) -> bool {
        old.is_none() || old == new
    }
    kept(&old.tls_sha256, &new.tls_sha256)
        && kept(
            &old.iroh.as_ref().map(|i| i.endpoint_id),
            &new.iroh.as_ref().map(|i| i.endpoint_id),
        )
        && kept(&old.bridge_key, &new.bridge_key)
        // a node of an older version does not name its device key
        && old.issuer_key().zip(new.issuer_key()).is_none_or(|(a, b)| a == b)
}

/// The ticket as `m_nodes` keeps it: without token and pairing code.
pub fn stored_form(t: &PairingTicket) -> String {
    PairingTicket {
        token: String::new(),
        pairing_code: None,
        ..t.clone()
    }
    .encode()
}

/// Reads a ticket from `m_nodes`: [`parse`] that lets the token be empty
/// (older databases still hold it; [`stored_form`] does not).
pub fn parse_stored(code: &str) -> Result<PairingTicket, String> {
    let t: PairingTicket = code.trim().parse().map_err(|e| format!("{e}"))?;
    if t.addrs.is_empty() && t.iroh.is_none() && t.bridge_key.is_none() {
        return Err("the code names no way to reach the node".into());
    }
    for a in &t.addrs {
        let uri = nurvoice_net::client::parse_node_uri(a).map_err(|e| e.to_string())?;
        if uri.scheme_str() == Some("https") && t.tls_sha256.is_none() {
            return Err(format!(
                "{a}: https address without a certificate fingerprint"
            ));
        }
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nurvoice_proto::pairing::IrohAddr;
    use nurvoice_proto::sync::DeviceId;

    pub fn ticket() -> PairingTicket {
        PairingTicket {
            device: DeviceId::from_bytes([7; 16]),
            name: "desk".into(),
            roles: Roles::COLLECTION | Roles::COMPUTE,
            addrs: vec!["https://192.0.2.20:7473".into()],
            token: "secret-token".into(),
            pairing_code: None,
            tls_sha256: Some([1; 32]),
            iroh: Some(IrohAddr {
                endpoint_id: [2; 32],
                relays: vec![],
            }),
            device_key: None,
            bridge_key: Some([3; 32]),
            connect_url: Some("https://connect.example.org".into()),
        }
    }

    #[test]
    fn parses_uri_and_shows_no_token() {
        let t = ticket();
        let parsed = parse(&format!("  {}\n", t.to_uri())).unwrap();
        assert_eq!(parsed, t);
        let v = view(&parsed, 5, true, Flags::default());
        assert_eq!(v.roles, vec![Role::Collection, Role::Compute]);
        assert_eq!(v.tls_sha256.as_deref(), Some(&"01".repeat(32)[..]));
        assert!(v.bridge && v.active);
        assert!(!format!("{v:?}").contains("secret-token"));
    }

    #[test]
    fn the_stored_form_has_no_token_and_is_no_pairing_code() {
        let t = ticket();
        let stored = stored_form(&t);
        let back = parse_stored(&stored).unwrap();
        assert_eq!(back.token, "");
        assert_eq!(
            PairingTicket {
                token: t.token.clone(),
                ..back
            },
            t
        );
        assert!(parse(&stored).unwrap_err().contains("token"));
        assert_eq!(
            parse_stored(&t.encode()).unwrap(),
            t,
            "older rows with the token"
        );
    }

    #[test]
    fn a_ticket_with_a_pairing_code_is_taken_and_stored_without_it() {
        let t = PairingTicket {
            token: String::new(),
            pairing_code: Some("one-time".into()),
            ..ticket()
        };
        let parsed = parse(&t.to_uri()).unwrap();
        assert_eq!(parsed.pairing_code.as_deref(), Some("one-time"));
        let stored = parse_stored(&stored_form(&parsed)).unwrap();
        assert_eq!((stored.token.as_str(), stored.pairing_code), ("", None));
        let empty = PairingTicket {
            pairing_code: Some(" ".into()),
            ..t
        };
        assert!(parse(&empty.encode()).is_err());
    }

    #[test]
    fn a_bad_port_is_an_error_even_with_another_route() {
        for url in ["http://127.0.0.1:0", "https://pc.example:99999", "https://[::1]:hello"] {
            let mut t = ticket();
            t.addrs.push(url.into());
            assert!(parse(&t.to_uri()).is_err());
            assert!(parse_stored(&stored_form(&t)).is_err());
        }
    }

    #[test]
    fn rejects_unusable_codes() {
        assert!(parse("hello").is_err());
        let mut t = ticket();
        t.tls_sha256 = None;
        assert!(parse(&t.encode()).unwrap_err().contains("fingerprint"));
        let mut t = ticket();
        t.addrs.clear();
        t.iroh = None;
        t.bridge_key = None;
        assert!(parse(&t.encode()).is_err());
    }
}
