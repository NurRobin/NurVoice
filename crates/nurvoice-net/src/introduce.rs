//! A member introduces two devices of the list to each other.
//!
//! The member M holds an own token at both. For issuer A and target B:
//!
//! 1. M asks A `POST /v1/pair/introduce {target: B}`; A answers with a
//!    one-time code bound to B's device key (only listed, not removed
//!    devices get one).
//! 2. M puts the code into A's ticket from the list and hands it to B with
//!    `POST /v1/pair/accept`; B redeems it at A with a proof signed by its
//!    device key and gets a token of its own.
//!
//! [`connect_new`] does this for a device that was just scanned and every
//! other full device of the list. M only carries the code: a thief of M's
//! token still needs the target's key, and a removed device gets nothing.
//! The transport is [`Hop`], so the phone core and tests supply their own.

use std::future::Future;

use nurvoice_proto::api::ErrorBody;
use nurvoice_proto::devices::{AcceptRequest, DeviceList, DeviceRole, IntroduceAnswer, IntroduceRequest};
use nurvoice_proto::endpoints::{PAIR_ACCEPT, PAIR_INTRODUCE};
use nurvoice_proto::pairing::PairingTicket;
use nurvoice_proto::sync::DeviceId;

/// How the member reaches a device with its own token there: a POST with a
/// JSON body; the answer is the status and the body.
pub trait Hop {
    fn post(
        &self,
        device: DeviceId,
        path: &'static str,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<(u16, Vec<u8>), String>> + Send;
}

/// What [`connect_new`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ConnectReport {
    /// `(issuer, target)` pairs now linked.
    pub linked: Vec<(DeviceId, DeviceId)>,
    /// Pairs that did not link, with the reason (the device was
    /// unreachable, removed, or refused).
    pub failed: Vec<(DeviceId, DeviceId, String)>,
}

/// Introduces `target` to `issuer`: B (`target`) redeems at A (`issuer`).
pub async fn introduce_pair(
    hop: &impl Hop,
    list: &DeviceList,
    issuer: DeviceId,
    target: DeviceId,
) -> Result<(), String> {
    let rec = list
        .live(&issuer)
        .filter(|r| r.body.role == DeviceRole::Full)
        .ok_or("the issuer is not on the list")?;
    list.live(&target)
        .filter(|r| r.body.role == DeviceRole::Full)
        .ok_or("the target is not on the list")?;
    let base: PairingTicket = rec.body.ticket.parse().map_err(|e| format!("ticket of the issuer: {e}"))?;
    let req = serde_json::to_vec(&IntroduceRequest { target }).map_err(|e| e.to_string())?;
    let (status, body) = hop.post(issuer, PAIR_INTRODUCE, req).await?;
    if status != 200 {
        return Err(format!("the issuer answered {status}"));
    }
    let answer: IntroduceAnswer = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let ticket = PairingTicket { pairing_code: Some(answer.code), token: String::new(), ..base };
    let req = serde_json::to_vec(&AcceptRequest { ticket: ticket.encode() }).map_err(|e| e.to_string())?;
    let (status, body) = hop.post(target, PAIR_ACCEPT, req).await?;
    match status {
        200 | 204 => Ok(()),
        s => Err(match serde_json::from_slice::<ErrorBody>(&body) {
            Ok(b) => format!("the target answered {s}: {}", b.error.message),
            Err(_) => format!("the target answered {s}"),
        }),
    }
}

/// After a scan of `new` by the member `me`: links `new` with every other
/// full device of the list that can be reached by a ticket (each of them
/// issues, `new` redeems). `me` is skipped: it is paired with `new` by the
/// scan itself.
pub async fn connect_new(hop: &impl Hop, list: &DeviceList, new: DeviceId, me: DeviceId) -> ConnectReport {
    let mut report = ConnectReport::default();
    let others: Vec<DeviceId> = list
        .live_records()
        .filter(|r| r.id != new && r.id != me && r.body.role == DeviceRole::Full && !r.body.ticket.is_empty())
        .map(|r| r.id)
        .collect();
    for issuer in others {
        match introduce_pair(hop, list, issuer, new).await {
            Ok(()) => report.linked.push((issuer, new)),
            Err(e) => report.failed.push((issuer, new, e)),
        }
    }
    report
}
