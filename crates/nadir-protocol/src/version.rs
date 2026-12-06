//! Protocol version tag and default local WebSocket endpoint constants.

use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Current local WebSocket protocol version (`"v": 1`).
pub const PROTOCOL_VERSION: u16 = 1;

/// Bind address for Nadir's local WebSocket API (strictly loopback-only).
pub const DEFAULT_API_HOST: &str = "127.0.0.1";

/// Default TCP port for Nadir's local WebSocket API on `127.0.0.1`.
pub const DEFAULT_API_PORT: u16 = 17942;

/// WebSocket endpoint path served by `nadir-app` (`ws://127.0.0.1:<port>/ws`).
pub const DEFAULT_WS_PATH: &str = "/ws";

/// Version sentinel representing `"v": 1` on every wire message.
///
/// Serializes strictly as integer `1`, rejects any other value on deserialization,
/// and exports `"const": 1` in JSON Schema.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ProtocolVersion;

impl ProtocolVersion {
    /// Numeric version value (`1`).
    pub const fn as_u16(self) -> u16 {
        PROTOCOL_VERSION
    }
}

impl Serialize for ProtocolVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(PROTOCOL_VERSION)
    }
}

impl<'de> Deserialize<'de> for ProtocolVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VersionVisitor;

        impl Visitor<'_> for VersionVisitor {
            type Value = ProtocolVersion;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "integer protocol version {PROTOCOL_VERSION}")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                if value == u64::from(PROTOCOL_VERSION) {
                    Ok(ProtocolVersion)
                } else {
                    Err(E::custom(format!(
                        "unsupported protocol version {value}; expected {PROTOCOL_VERSION}"
                    )))
                }
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                if value == i64::from(PROTOCOL_VERSION) {
                    Ok(ProtocolVersion)
                } else {
                    Err(E::custom(format!(
                        "unsupported protocol version {value}; expected {PROTOCOL_VERSION}"
                    )))
                }
            }
        }

        deserializer.deserialize_any(VersionVisitor)
    }
}

impl JsonSchema for ProtocolVersion {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("ProtocolVersion")
    }

    fn schema_id() -> Cow<'static, str> {
        Cow::Borrowed(concat!(module_path!(), "::ProtocolVersion"))
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "const": PROTOCOL_VERSION,
            "description": "Local WebSocket protocol version (must be 1)."
        })
    }
}
