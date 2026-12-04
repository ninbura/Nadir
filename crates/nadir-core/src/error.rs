//! Error types for `nadir-core`.

use thiserror::Error;

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by `nadir-core` transports, codecs, motion, and persistence.
#[derive(Debug, Error)]
pub enum Error {
    /// A VISCA-over-IP frame or payload could not be parsed.
    #[error("invalid VISCA frame: {0}")]
    InvalidViscaFrame(String),

    /// A VISCA command or inquiry was rejected by the camera.
    #[error("VISCA error reply (code 0x{code:02X}): {meaning}")]
    ViscaReply {
        /// Raw VISCA error byte.
        code: u8,
        /// Human-readable meaning of the error byte.
        meaning: &'static str,
    },

    /// An HTTP transport error occurred talking to the camera.
    #[error("camera HTTP request to {endpoint} failed: {source}")]
    Http {
        /// Request path or description.
        endpoint: String,
        /// Underlying `reqwest` error.
        #[source]
        source: reqwest::Error,
    },

    /// The camera HTTP server returned a non-success status code.
    #[error("camera HTTP {endpoint} returned status {status}: {body}")]
    HttpStatus {
        /// Request path or description.
        endpoint: String,
        /// HTTP status code.
        status: u16,
        /// Response body snippet.
        body: String,
    },

    /// A camera WebSocket connection or frame error occurred.
    #[error("camera status WebSocket error: {0}")]
    WebSocket(String),

    /// An I/O error occurred on a socket or file.
    #[error("I/O error ({context}): {source}")]
    Io {
        /// Operation that failed.
        context: String,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization failed.
    #[error("JSON error ({context}): {source}")]
    Json {
        /// Operation or payload that failed.
        context: String,
        /// Underlying `serde_json` error.
        #[source]
        source: serde_json::Error,
    },

    /// TOML config serialization or deserialization failed.
    #[error("config TOML error ({context}): {message}")]
    ConfigToml {
        /// Operation that failed.
        context: String,
        /// Human-readable reason.
        message: String,
    },

    /// An operation did not receive a reply before its deadline.
    #[error("timed out waiting for {0}")]
    Timeout(String),

    /// A caller passed an invalid argument or out-of-range setting.
    #[error("invalid parameter: {0}")]
    InvalidParameter(String),

    /// Requested shot was not found in the shot store.
    #[error("shot not found: {0}")]
    ShotNotFound(String),

    /// Camera is currently in Ethernet hibernate/sleep mode (`HTTP 405`).
    #[error("camera is hibernating; call wake/power_on first")]
    CameraHibernating,

    /// Camera did not reach the requested setting after retries.
    #[error("verification failed for {setting}: {detail}")]
    VerificationFailed {
        /// Name of the setting being verified.
        setting: &'static str,
        /// Detail of wanted vs. observed value.
        detail: String,
    },

    /// Config or data directory could not be resolved on this platform.
    #[error("could not determine Nadir data/config directory")]
    MissingAppDirs,
}
