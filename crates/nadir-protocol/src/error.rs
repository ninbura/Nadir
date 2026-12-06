//! Error types for encoding, decoding, and validating Nadir protocol messages.

use thiserror::Error;

use crate::types::ErrorCode;

/// Result alias for `nadir-protocol` operations.
pub type Result<T> = std::result::Result<T, ProtocolError>;

/// Errors returned when parsing, validating, or serializing a local WebSocket message.
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// Failed to parse or serialize JSON.
    #[error("invalid protocol JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),

    /// Top-level JSON structure did not match the v1 message envelope (e.g. non-object or non-integer `"v"`).
    #[error("invalid protocol envelope: {0}")]
    InvalidEnvelope(String),

    /// Required `"v"` version field was omitted from the message object.
    #[error("missing required protocol version field \"v\"")]
    MissingVersion,

    /// Message declared a protocol version other than [`crate::PROTOCOL_VERSION`].
    #[error("unsupported protocol version {got}; expected {expected}")]
    UnsupportedVersion {
        /// Version value received on the wire.
        got: String,
        /// Version supported by this crate.
        expected: u16,
    },

    /// One or more message fields failed range or semantic validation.
    #[error("invalid protocol parameter: {0}")]
    InvalidParameter(String),
}

impl ProtocolError {
    /// Map this protocol error to the corresponding wire [`ErrorCode`].
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidJson(_) | Self::InvalidEnvelope(_) => ErrorCode::InvalidJson,
            Self::MissingVersion => ErrorCode::MissingVersion,
            Self::UnsupportedVersion { .. } => ErrorCode::UnsupportedVersion,
            Self::InvalidParameter(_) => ErrorCode::InvalidParameter,
        }
    }
}
