//! The NurVoice wire contract, version 1.
//!
//! Every NurVoice installation (desktop daemon, headless server, router) and
//! every client (iOS app, `nurvoicectl`, scripts) speaks the same API; a
//! client only changes the address when a router is put in front of a node.
//! This crate holds the types of that API and nothing that runs it:
//!
//! - [`endpoints`]: paths, headers, ALPN, Bonjour service type, ports.
//! - [`api`]: the node API — OpenAI-compatible transcription, jobs, health,
//!   error bodies.
//! - [`sync`]: replica sync — ids, hybrid logical clock, ops, version
//!   vectors, blob references.
//! - [`pairing`]: the pairing ticket a QR code carries.
//! - [`connect`]: NurVoice Connect — push gateway and HTTPS bridge messages.
//! - [`grant`]: signed cloud grants ("Zusage") and the request that gets one.
//! - [`swarm`]: the own devices, their rules and a recording's share as the
//!   local socket gives them to an app.
//! - [`base32`]: the codec behind the ticket string.
//!
//! JSON is the encoding everywhere (serde); field names are `snake_case`,
//! enums are lower-case strings. Readers ignore unknown fields so a newer
//! peer can add optional ones within v1.

/// A 128-bit id as a newtype over [`uuid::Uuid`]: text form is the
/// lower-case hyphenated UUID, in JSON a string, ordered by bytes (so UUIDv7
/// ids sort by creation time).
macro_rules! uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub uuid::Uuid);

        impl $name {
            pub const fn from_bytes(b: [u8; 16]) -> Self {
                Self(uuid::Uuid::from_bytes(b))
            }
            pub const fn as_bytes(&self) -> &[u8; 16] {
                self.0.as_bytes()
            }
            pub fn parse(s: &str) -> Result<Self, crate::ParseError> {
                uuid::Uuid::try_parse(s.trim())
                    .map(Self)
                    .map_err(|_| crate::ParseError::new(concat!("invalid ", stringify!($name))))
            }
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.0.hyphenated(), f)
            }
        }
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0.hyphenated())
            }
        }
        impl std::str::FromStr for $name {
            type Err = crate::ParseError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(&self.0.hyphenated())
            }
        }
        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
                Self::parse(&s).map_err(serde::de::Error::custom)
            }
        }
    };
}

/// A string or byte form that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub std::borrow::Cow<'static, str>);

impl ParseError {
    pub fn new(msg: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self(msg.into())
    }
}
impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ParseError {}

pub mod api;
pub mod base32;
pub mod connect;
pub mod devices;
pub mod endpoints;
pub mod grant;
pub mod pairing;
pub mod placement;
pub mod swarm;
pub mod sync;
pub mod timeline;

/// Protocol generation. Bumped only for changes an older peer cannot ignore;
/// reported in [`api::Health::protocol`] and in the ticket prefix.
pub const PROTOCOL_VERSION: u32 = 1;
