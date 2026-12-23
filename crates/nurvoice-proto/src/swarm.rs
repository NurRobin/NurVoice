//! What an app shows and changes of the user's own devices: the bodies of
//! `/local/v1/devices` and `/local/v1/recordings/{id}/share`, which exist
//! only on the owner's local socket. The iOS core has the same records.
//!
//! `None` (JSON `null`) is always "not known" or "does not apply", never a
//! permission. Profiles, tasks, kinds and reasons are open strings: a reader
//! shows one it does not know in a neutral way. Ids are canonical UUIDs,
//! times Unix milliseconds. Examples: `tests/data/swarm`.

use serde::{Deserialize, Deserializer, Serialize};

use crate::devices::DeviceRecord;
use crate::sync::DeviceId;

/// How long a device counts as there after its last contact, while no
/// connection is open.
pub const RECENT_MS: u64 = 2 * 60 * 1000;

pub const DEVICES: &str = "/local/v1/devices";
pub const DEVICES_REFRESH: &str = "/local/v1/devices/refresh";

/// `PATCH`: [`RulesPatch`] in, [`Rules`] out.
pub fn rules_path(device: &str) -> String {
    format!("{DEVICES}/{device}/rules")
}

/// `GET`, and `PUT` with [`SharePut`]; both answer [`RecordingShare`].
pub fn share_path(recording: &str) -> String {
    format!("/local/v1/recordings/{recording}/share")
}

/// `GET /local/v1/devices` and `POST /local/v1/devices/refresh`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Devices {
    /// This device first, the others in an order that never changes with
    /// their state.
    pub devices: Vec<Device>,
    #[serde(default)]
    pub sync: SyncState,
}

/// One of the user's own devices.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// The device that answers.
    pub local: bool,
    /// `pc`, `laptop`, `iphone`, `ipad` or `server`, only as far as the
    /// device itself knows and signed it.
    #[serde(default)]
    pub kind: Option<String>,
    /// `desktop`, `mobile`, `gateway`, `gpu`, `home`.
    #[serde(default)]
    pub profile: Option<String>,
    /// `record`, `compute`, `compute.external`, `router`, `cache`,
    /// `collection`.
    #[serde(default)]
    pub tasks: Vec<String>,
    /// `true`: a connection is open or was moments ago; `false`: the last
    /// attempt got no answer; `None`: nothing recent either way.
    #[serde(default)]
    pub reachable: Option<bool>,
    /// The last contact this device had with it itself.
    #[serde(default)]
    pub last_seen_ms: Option<u64>,
    /// Whether what it makes from now on is shared.
    #[serde(default)]
    pub share_new: Option<bool>,
    /// Whether it receives what others share.
    #[serde(default)]
    pub receive: Option<bool>,
    #[serde(default)]
    pub share_new_status: Option<RuleStatus>,
    #[serde(default)]
    pub receive_status: Option<RuleStatus>,
    /// At least one rule can be changed from here: with `local` both ways,
    /// else only from `true` to `false`.
    #[serde(default)]
    pub editable: bool,
}

impl Device {
    /// What the list says of a device; contact and rules are left unknown.
    pub fn of(record: &DeviceRecord, me: DeviceId) -> Self {
        let profile = record.profile.as_ref();
        Self {
            id: record.id.to_string(),
            name: record.body.name.clone(),
            local: record.id == me,
            kind: profile.and_then(|p| p.kind()).map(str::to_owned),
            profile: profile.map(|p| p.profile.clone()),
            tasks: profile
                .map(|p| p.tasks().map(str::to_owned).collect())
                .unwrap_or_default(),
            ..Self::default()
        }
    }
}

/// How far a rule has come. `None` in its place is unknown, never effective.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleStatus {
    /// Every device that could hand something out confirmed this state.
    pub effective: bool,
    /// Ids of the devices whose confirmation is missing.
    pub pending_devices: Vec<String>,
}

/// A field left out stays as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_new: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receive: Option<bool>,
}

impl RulesPatch {
    pub fn is_empty(&self) -> bool {
        self.share_new.is_none() && self.receive.is_none()
    }
}

/// The rules of a device after a change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    pub share_new: bool,
    pub receive: bool,
    #[serde(default)]
    pub share_new_status: Option<RuleStatus>,
    #[serde(default)]
    pub receive_status: Option<RuleStatus>,
}

/// How the exchange with the other devices stands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// A round runs right now.
    pub running: bool,
    /// The last round with any device that went through.
    pub last_ok_ms: Option<u64>,
    /// The devices whose last round failed; empty when all is well.
    pub failures: Vec<SyncFailure>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFailure {
    /// `None` for a configured peer the list does not know.
    pub device: Option<String>,
    /// The device's name, else its address.
    pub name: String,
    /// [`Self::UNREACHABLE`] or [`Self::FAILED`], for the app's own words.
    pub reason: String,
    /// The technical text, for a details view.
    pub message: String,
    pub at_ms: u64,
}

impl SyncFailure {
    /// No connection: off, asleep, out of reach.
    pub const UNREACHABLE: &'static str = "unreachable";
    /// It answered, but the round did not go through.
    pub const FAILED: &'static str = "failed";
}

/// Where a recording comes from and whether the other devices get it. Every
/// row of a recordings list carries it, so a list needs no call per row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingShare {
    /// The recording's id for the next call; a change may give it a new one.
    pub recording: String,
    pub shared: Option<bool>,
    /// The mark of this one recording; `None`: it is as the rule for new ones
    /// had it.
    pub override_shared: Option<bool>,
    /// It can be changed on this device now.
    pub editable: bool,
    /// Made on this device. False also while the origin is unknown.
    pub made_here: bool,
    /// Id of the device that made it.
    pub origin: Option<String>,
    /// That device's name, also when it left the list; `None` for this one.
    pub origin_name: Option<String>,
}

/// The body of a share change. `shared` has to be there; `null` drops the
/// recording's own mark, and it goes by the rule for new ones as it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharePut {
    #[serde(deserialize_with = "present")]
    pub shared: Option<bool>,
}

/// With a function of its own a missing field is an error, not `None`.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Option::deserialize(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;

    /// The example reads into the type and is written back the same.
    fn example<T: Serialize + DeserializeOwned>(json: &str) -> T {
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let typed: T = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&typed).unwrap(), value);
        typed
    }

    #[test]
    fn the_examples_are_the_types() {
        let d: Devices = example(include_str!("../tests/data/swarm/devices.json"));
        assert_eq!(d.devices.iter().filter(|d| d.local).count(), 1);
        assert!(d.devices[0].local && d.sync.failures.len() == 1);
        let now: Devices = example(include_str!(
            "../tests/data/swarm/devices-without-rules.json"
        ));
        assert!(
            now.devices
                .iter()
                .all(|d| d.share_new.is_none() && d.receive.is_none() && !d.editable)
        );
        example::<RulesPatch>(include_str!("../tests/data/swarm/rules-request.json"));
        example::<Rules>(include_str!("../tests/data/swarm/rules.json"));
        example::<SharePut>(include_str!("../tests/data/swarm/share-request.json"));
        let mine: RecordingShare = example(include_str!("../tests/data/swarm/share-own.json"));
        assert!(mine.made_here && mine.editable && mine.origin_name.is_none());
        let theirs: RecordingShare =
            example(include_str!("../tests/data/swarm/share-received.json"));
        assert!(!theirs.made_here && !theirs.editable && theirs.origin_name.is_some());
    }

    #[test]
    fn a_change_says_what_it_changes() {
        assert!(serde_json::from_str::<SharePut>("{}").is_err());
        assert!(
            serde_json::from_str::<SharePut>(r#"{"shared":null}"#)
                .unwrap()
                .shared
                .is_none()
        );
        assert!(serde_json::from_str::<RulesPatch>("{}").unwrap().is_empty());
        assert!(serde_json::from_str::<RulesPatch>(r#"{"recieve":false}"#).is_err());
    }

    #[test]
    fn an_older_answer_reads_as_unknown() {
        let d: Devices =
            serde_json::from_str(r#"{"devices":[{"id":"a","name":"x","local":false}]}"#).unwrap();
        assert_eq!(
            (d.devices[0].receive, d.devices[0].reachable, d.sync.running),
            (None, None, false)
        );
    }
}
