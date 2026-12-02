//! Error types for `nadir-core`.

use thiserror::Error;

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by `nadir-core` transports and codecs.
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

    /// An I/O error occurred on a UDP/TCP socket.
    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// An operation did not receive a reply before its deadline.
    #[error("timed out waiting for {0}")]
    Timeout(String),
}
