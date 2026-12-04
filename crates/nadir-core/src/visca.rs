//! Sony VISCA-over-IP framing, packet builders, reply parsers, and async UDP transport.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::{Error, Result};

/// Default UDP port for VISCA over IP on the Tail 2.
pub const DEFAULT_PORT: u16 = 52381;

/// Degrees per VISCA pan/tilt step on the Tail 2 (`0.075°`).
pub const DEGREES_PER_STEP: f64 = 0.075;

/// Sony VISCA-over-IP payload type identifiers (bytes 0..2 of the 8-byte header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum PayloadType {
    /// VISCA command (`0x0100`).
    Command = 0x0100,
    /// VISCA inquiry (`0x0110`).
    Inquiry = 0x0110,
    /// VISCA reply (`0x0111`).
    Reply = 0x0111,
    /// Device setting / control command, e.g. sequence number reset (`0x0200`).
    ControlCommand = 0x0200,
    /// Device setting / control reply (`0x0201`).
    ControlReply = 0x0201,
}

impl PayloadType {
    /// Parse a 16-bit big-endian payload type field.
    pub fn from_u16(raw: u16) -> Result<Self> {
        match raw {
            0x0100 => Ok(Self::Command),
            0x0110 => Ok(Self::Inquiry),
            0x0111 => Ok(Self::Reply),
            0x0200 => Ok(Self::ControlCommand),
            0x0201 => Ok(Self::ControlReply),
            other => Err(Error::InvalidViscaFrame(format!(
                "unknown VISCA-over-IP payload type 0x{other:04X}"
            ))),
        }
    }
}

/// Decoded Sony VISCA-over-IP frame (8-byte header + payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Frame payload type.
    pub payload_type: PayloadType,
    /// 32-bit sequence number.
    pub sequence: u32,
    /// Raw VISCA payload bytes.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Encode a VISCA-over-IP datagram with the 8-byte Sony header.
    pub fn encode(payload_type: PayloadType, sequence: u32, payload: &[u8]) -> Result<Vec<u8>> {
        let len = u16::try_from(payload.len()).map_err(|_| {
            Error::InvalidViscaFrame(format!("VISCA payload too large: {} bytes", payload.len()))
        })?;
        let mut buf = Vec::with_capacity(8 + payload.len());
        buf.extend_from_slice(&(payload_type as u16).to_be_bytes());
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(&sequence.to_be_bytes());
        buf.extend_from_slice(payload);
        Ok(buf)
    }

    /// Decode a VISCA-over-IP datagram.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 {
            return Err(Error::InvalidViscaFrame(format!(
                "frame shorter than 8-byte header ({} bytes)",
                bytes.len()
            )));
        }
        let payload_type = PayloadType::from_u16(u16::from_be_bytes([bytes[0], bytes[1]]))?;
        let declared_len = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
        let sequence = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let body = &bytes[8..];
        if body.len() < declared_len {
            return Err(Error::InvalidViscaFrame(format!(
                "declared payload length {declared_len} exceeds received {} bytes",
                body.len()
            )));
        }
        Ok(Self {
            payload_type,
            sequence,
            payload: body[..declared_len].to_vec(),
        })
    }
}

/// Decoded VISCA reply payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Command accepted into socket `socket` (`90 4x FF`).
    Ack {
        /// Command socket number (low nibble of byte 1).
        socket: u8,
    },
    /// Command completed on socket `socket` (`90 5x FF`).
    Completion {
        /// Command socket number (low nibble of byte 1).
        socket: u8,
    },
    /// Inquiry data response (`90 50 <data...> FF`).
    InquiryData(Vec<u8>),
    /// Error response (`90 6x <err> FF`).
    Error {
        /// Socket number (0 if syntax error).
        socket: u8,
        /// Raw VISCA error byte.
        code: u8,
    },
    /// Network change notification (`90 38 FF`).
    NetworkChange,
}

impl Reply {
    /// Parse a raw VISCA reply payload (starting with `0x90..0xF0` and ending with `0xFF`).
    pub fn parse(payload: &[u8]) -> Result<Self> {
        if payload.len() < 3 {
            return Err(Error::InvalidViscaFrame(format!(
                "reply payload too short ({} bytes): {payload:02X?}",
                payload.len()
            )));
        }
        if payload.last().copied() != Some(0xFF) {
            return Err(Error::InvalidViscaFrame(format!(
                "reply missing 0xFF terminator: {payload:02X?}"
            )));
        }
        let kind = payload[1] & 0xF0;
        let low = payload[1] & 0x0F;
        match kind {
            0x40 if payload.len() == 3 => Ok(Self::Ack { socket: low }),
            0x50 if payload.len() == 3 => Ok(Self::Completion { socket: low }),
            0x50 if low == 0x00 && payload.len() > 3 => {
                Ok(Self::InquiryData(payload[2..payload.len() - 1].to_vec()))
            }
            0x60 if payload.len() == 4 => Ok(Self::Error {
                socket: low,
                code: payload[2],
            }),
            0x30 if payload.len() == 3 && payload[1] == 0x38 => Ok(Self::NetworkChange),
            _ => Err(Error::InvalidViscaFrame(format!(
                "unrecognized VISCA reply payload: {payload:02X?}"
            ))),
        }
    }

    /// Convert a VISCA error reply code into a human-readable description.
    pub fn error_meaning(code: u8) -> &'static str {
        match code {
            0x01 => "message length error",
            0x02 => "syntax error",
            0x03 => "command buffer full",
            0x04 => "command cancelled",
            0x05 => "no socket",
            0x41 => "command not executable",
            _ => "unknown VISCA error",
        }
    }
}

/// Encode a 16-bit unsigned value as four low-nibble VISCA bytes (`0p 0q 0r 0s`).
pub fn encode_u16_nibbles(val: u16) -> [u8; 4] {
    [
        ((val >> 12) & 0x0F) as u8,
        ((val >> 8) & 0x0F) as u8,
        ((val >> 4) & 0x0F) as u8,
        (val & 0x0F) as u8,
    ]
}

/// Encode a 16-bit signed two's-complement value as four low-nibble VISCA bytes.
pub fn encode_i16_nibbles(val: i16) -> [u8; 4] {
    encode_u16_nibbles(val as u16)
}

/// Decode four VISCA low-nibble bytes (`0p 0q 0r 0s`) into a 16-bit unsigned integer.
pub fn decode_u16_nibbles(bytes: [u8; 4]) -> Result<u16> {
    for (idx, b) in bytes.iter().enumerate() {
        if *b > 0x0F {
            return Err(Error::InvalidViscaFrame(format!(
                "nibble byte {idx} has high bits set: 0x{b:02X}"
            )));
        }
    }
    Ok((u16::from(bytes[0]) << 12)
        | (u16::from(bytes[1]) << 8)
        | (u16::from(bytes[2]) << 4)
        | u16::from(bytes[3]))
}

/// Decode four VISCA low-nibble bytes into a 16-bit signed two's-complement integer.
pub fn decode_i16_nibbles(bytes: [u8; 4]) -> Result<i16> {
    decode_u16_nibbles(bytes).map(|v| v as i16)
}

/// Convert degrees to Tail 2 VISCA pan/tilt steps (`0.075°` per step, rounded).
pub fn degrees_to_steps(deg: f64) -> i16 {
    (deg / DEGREES_PER_STEP)
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Convert Tail 2 VISCA pan/tilt steps to degrees (`steps * 0.075°`).
pub fn steps_to_degrees(steps: i16) -> f64 {
    f64::from(steps) * DEGREES_PER_STEP
}

/// Pan/tilt position returned by the VISCA pan/tilt position inquiry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanTiltPosition {
    /// Raw pan steps (16-bit signed two's complement).
    pub pan_steps: i16,
    /// Raw tilt steps (16-bit signed two's complement).
    pub tilt_steps: i16,
}

impl PanTiltPosition {
    /// Pan angle in degrees (`pan_steps * 0.075`).
    pub fn pan_deg(self) -> f64 {
        steps_to_degrees(self.pan_steps)
    }

    /// Tilt angle in degrees (`tilt_steps * 0.075`).
    pub fn tilt_deg(self) -> f64 {
        steps_to_degrees(self.tilt_steps)
    }
}

/// Control payload that resets the VISCA-over-IP sequence number to 0 (`01`).
pub const RESET_SEQUENCE_PAYLOAD: [u8; 1] = [0x01];

/// Pan/tilt position inquiry (`81 09 06 12 FF`).
pub const INQ_PAN_TILT_POS: [u8; 5] = [0x81, 0x09, 0x06, 0x12, 0xFF];

/// Zoom position inquiry (`81 09 04 47 FF`).
pub const INQ_ZOOM_POS: [u8; 5] = [0x81, 0x09, 0x04, 0x47, 0xFF];

/// Build an absolute pan/tilt command (`81 01 06 02 vv ww 0p0p0p0p 0t0t0t0t FF`).
pub fn cmd_pan_tilt_absolute(
    pan_speed: u8,
    tilt_speed: u8,
    pan_steps: i16,
    tilt_steps: i16,
) -> [u8; 15] {
    let p = encode_i16_nibbles(pan_steps);
    let t = encode_i16_nibbles(tilt_steps);
    [
        0x81, 0x01, 0x06, 0x02, pan_speed, tilt_speed, p[0], p[1], p[2], p[3], t[0], t[1], t[2],
        t[3], 0xFF,
    ]
}

/// Build a direct zoom command (`81 01 04 47 0z 0z 0z 0z FF`, `z = ratio * 1000`).
pub fn cmd_zoom_direct(ratio_x1000: u16) -> [u8; 9] {
    let z = encode_u16_nibbles(ratio_x1000);
    [0x81, 0x01, 0x04, 0x47, z[0], z[1], z[2], z[3], 0xFF]
}

/// VISCA preset memory operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PresetOp {
    /// Reset / clear preset slot (`0x00`).
    Reset = 0x00,
    /// Save current pose to preset slot (`0x01`).
    Set = 0x01,
    /// Recall preset slot (`0x02`).
    Recall = 0x02,
}

/// Build a VISCA preset memory command (`81 01 04 3F op slot FF`).
pub fn cmd_preset(op: PresetOp, slot: u8) -> [u8; 7] {
    [0x81, 0x01, 0x04, 0x3F, op as u8, slot, 0xFF]
}

/// Parse the 8 data bytes of a pan/tilt position inquiry reply.
pub fn parse_pan_tilt_position(data: &[u8]) -> Result<PanTiltPosition> {
    if data.len() != 8 {
        return Err(Error::InvalidViscaFrame(format!(
            "expected 8 bytes for pan/tilt position data, got {}: {data:02X?}",
            data.len()
        )));
    }
    let pan_steps = decode_i16_nibbles([data[0], data[1], data[2], data[3]])?;
    let tilt_steps = decode_i16_nibbles([data[4], data[5], data[6], data[7]])?;
    Ok(PanTiltPosition {
        pan_steps,
        tilt_steps,
    })
}

/// Parse the 4 data bytes of a zoom position inquiry reply (returns ratio * 1000).
pub fn parse_zoom_position(data: &[u8]) -> Result<u16> {
    if data.len() != 4 {
        return Err(Error::InvalidViscaFrame(format!(
            "expected 4 bytes for zoom position data, got {}: {data:02X?}",
            data.len()
        )));
    }
    decode_u16_nibbles([data[0], data[1], data[2], data[3]])
}

/// Maximum VISCA pan speed byte (`0x18` = 24).
pub const MAX_PAN_SPEED: u8 = 0x18;
/// Maximum VISCA tilt speed byte (`0x17` = 23).
pub const MAX_TILT_SPEED: u8 = 0x17;
/// Mechanical pan limit in degrees on the Tail 2 (`±150°`).
pub const PAN_LIMIT_DEG: f64 = 150.0;
/// Mechanical tilt limit in degrees on the Tail 2 (`±90°`).
pub const TILT_LIMIT_DEG: f64 = 90.0;

/// Validate finite pan/tilt angles within Tail 2 mechanical bounds and convert to VISCA steps.
pub fn validate_pan_tilt_degrees(pan_deg: f64, tilt_deg: f64) -> Result<(i16, i16)> {
    if !pan_deg.is_finite() || !tilt_deg.is_finite() {
        return Err(Error::InvalidParameter(format!(
            "pan/tilt angles must be finite, got pan={pan_deg}, tilt={tilt_deg}"
        )));
    }
    if !(-PAN_LIMIT_DEG..=PAN_LIMIT_DEG).contains(&pan_deg) {
        return Err(Error::InvalidParameter(format!(
            "pan angle {pan_deg:.2}° outside mechanical range [-{PAN_LIMIT_DEG}, {PAN_LIMIT_DEG}]"
        )));
    }
    if !(-TILT_LIMIT_DEG..=TILT_LIMIT_DEG).contains(&tilt_deg) {
        return Err(Error::InvalidParameter(format!(
            "tilt angle {tilt_deg:.2}° outside mechanical range [-{TILT_LIMIT_DEG}, {TILT_LIMIT_DEG}]"
        )));
    }
    Ok((degrees_to_steps(pan_deg), degrees_to_steps(tilt_deg)))
}

/// Async Sony VISCA-over-IP UDP transport.
#[derive(Debug)]
pub struct ViscaTransport {
    sock: UdpSocket,
    seq: u32,
}

impl ViscaTransport {
    /// Connect to the camera's default VISCA-over-IP port (`52381`) and reset sequence to 0.
    pub async fn connect(ip: IpAddr) -> Result<Self> {
        Self::connect_addr(SocketAddr::new(ip, DEFAULT_PORT)).await
    }

    /// Connect to an explicit VISCA-over-IP socket address and reset sequence to 0.
    pub async fn connect_addr(addr: SocketAddr) -> Result<Self> {
        let bind_addr = if addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let sock = UdpSocket::bind(bind_addr)
            .await
            .map_err(|source| Error::Io {
                context: "binding local VISCA UDP socket".to_owned(),
                source,
            })?;
        sock.connect(addr).await.map_err(|source| Error::Io {
            context: format!("connecting VISCA UDP socket to {addr}"),
            source,
        })?;
        let mut transport = Self { sock, seq: 0 };
        transport.reset_sequence().await?;
        Ok(transport)
    }

    /// Send the Sony VISCA sequence-reset control packet (`0x0200`) and resync to seq 1.
    pub async fn reset_sequence(&mut self) -> Result<()> {
        let frame = Frame::encode(PayloadType::ControlCommand, 0, &RESET_SEQUENCE_PAYLOAD)?;
        self.sock.send(&frame).await.map_err(|source| Error::Io {
            context: "sending VISCA sequence reset".to_owned(),
            source,
        })?;
        let mut buf = [0u8; 256];
        // Best-effort drain of the 0x0201 reply; some mocks or busy cameras may drop it.
        let _ = timeout(Duration::from_millis(500), self.sock.recv(&mut buf)).await;
        self.seq = 1;
        Ok(())
    }

    fn next_seq(&mut self) -> u32 {
        let s = self.seq;
        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        s
    }

    async fn send_inquiry(&mut self, payload: &[u8], what: &str) -> Result<Vec<u8>> {
        // Retry once on UDP timeout so a single dropped LAN packet does not abort a recall.
        for attempt in 0..2 {
            match self.send_inquiry_once(payload, what).await {
                Ok(data) => return Ok(data),
                Err(Error::Timeout(_)) if attempt == 0 => continue,
                Err(err) => return Err(err),
            }
        }
        Err(Error::Timeout(format!("VISCA {what} inquiry")))
    }

    async fn send_inquiry_once(&mut self, payload: &[u8], what: &str) -> Result<Vec<u8>> {
        let seq = self.next_seq();
        let frame = Frame::encode(PayloadType::Inquiry, seq, payload)?;
        self.sock.send(&frame).await.map_err(|source| Error::Io {
            context: format!("sending VISCA {what} inquiry"),
            source,
        })?;
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(Error::Timeout(format!("VISCA {what} inquiry")));
            }
            let n = timeout(rem, self.sock.recv(&mut buf))
                .await
                .map_err(|_| Error::Timeout(format!("VISCA {what} inquiry")))?
                .map_err(|source| Error::Io {
                    context: format!("receiving VISCA {what} inquiry reply"),
                    source,
                })?;
            let decoded = Frame::decode(&buf[..n])?;
            if decoded.sequence != seq {
                continue;
            }
            match Reply::parse(&decoded.payload)? {
                Reply::InquiryData(data) => return Ok(data),
                Reply::Error { code, .. } => {
                    return Err(Error::ViscaReply {
                        code,
                        meaning: Reply::error_meaning(code),
                    });
                }
                _ => {}
            }
        }
    }

    /// Send a raw VISCA command and wait for its `Completion` (or `Error`) reply.
    ///
    /// Note: Tail 2 firmware sends `Completion` (`90 51 FF`) ~10 ms after receiving a
    /// pan/tilt move — well before physical motion finishes. Callers that need arrival
    /// confirmation must poll [`Self::inquire_pan_tilt`] until settled.
    pub async fn send_command(&mut self, payload: &[u8], what: &str) -> Result<()> {
        let seq = self.next_seq();
        let frame = Frame::encode(PayloadType::Command, seq, payload)?;
        self.sock.send(&frame).await.map_err(|source| Error::Io {
            context: format!("sending VISCA {what} command"),
            source,
        })?;
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(Error::Timeout(format!("VISCA {what} completion")));
            }
            let n = timeout(rem, self.sock.recv(&mut buf))
                .await
                .map_err(|_| Error::Timeout(format!("VISCA {what} completion")))?
                .map_err(|source| Error::Io {
                    context: format!("receiving VISCA {what} reply"),
                    source,
                })?;
            let decoded = Frame::decode(&buf[..n])?;
            if decoded.sequence != seq {
                continue;
            }
            match Reply::parse(&decoded.payload)? {
                Reply::Completion { .. } => return Ok(()),
                Reply::Error { code, .. } => {
                    return Err(Error::ViscaReply {
                        code,
                        meaning: Reply::error_meaning(code),
                    });
                }
                Reply::Ack { .. } | Reply::InquiryData(_) | Reply::NetworkChange => {}
            }
        }
    }

    /// Query the current pan/tilt position (`81 09 06 12 FF`).
    pub async fn inquire_pan_tilt(&mut self) -> Result<PanTiltPosition> {
        let data = self.send_inquiry(&INQ_PAN_TILT_POS, "pan/tilt").await?;
        parse_pan_tilt_position(&data)
    }

    /// Query the current zoom ratio (`81 09 04 47 FF`), returning e.g. `2.3` for `2.30x`.
    pub async fn inquire_zoom(&mut self) -> Result<f64> {
        let data = self.send_inquiry(&INQ_ZOOM_POS, "zoom").await?;
        let raw = parse_zoom_position(&data)?;
        Ok(f64::from(raw) / 1000.0)
    }

    /// Command an absolute pan/tilt move in degrees at `speed` (`1..=24`, tilt clamped to `23`).
    ///
    /// Rejects non-finite values and angles outside Tail 2 mechanical bounds (`±150°` pan, `±90°` tilt).
    pub async fn move_pan_tilt_absolute(
        &mut self,
        pan_deg: f64,
        tilt_deg: f64,
        speed: u8,
    ) -> Result<()> {
        let (pan_steps, tilt_steps) = validate_pan_tilt_degrees(pan_deg, tilt_deg)?;
        let pan_speed = speed.clamp(1, MAX_PAN_SPEED);
        let tilt_speed = speed.clamp(1, MAX_TILT_SPEED);
        let cmd = cmd_pan_tilt_absolute(pan_speed, tilt_speed, pan_steps, tilt_steps);
        self.send_command(&cmd, "pan/tilt absolute").await
    }

    /// Command a direct zoom position (`1.0..=12.0`).
    ///
    /// Rejects non-finite values. On Tail 2 firmware, any VISCA pan/tilt command sent *after*
    /// this call cancels the zoom move — always send pan/tilt first, then zoom.
    pub async fn set_zoom_direct(&mut self, ratio: f64) -> Result<()> {
        if !ratio.is_finite() {
            return Err(Error::InvalidParameter(format!(
                "zoom ratio must be finite, got {ratio}"
            )));
        }
        let clamped = ratio.clamp(1.0, 12.0);
        let raw = (clamped * 1000.0).round() as u16;
        let cmd = cmd_zoom_direct(raw);
        self.send_command(&cmd, "zoom direct").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nibble_encoding_and_decoding_twos_complement() {
        // -78.0° = -1040 steps = 0xFBF0
        assert_eq!(degrees_to_steps(-78.0), -1040);
        assert_eq!(encode_i16_nibbles(-1040), [0x0F, 0x0B, 0x0F, 0x00]);
        assert_eq!(decode_i16_nibbles([0x0F, 0x0B, 0x0F, 0x00]).unwrap(), -1040);

        // +62.85° = +838 = 0x0346
        assert_eq!(degrees_to_steps(62.85), 0x0346);
        assert_eq!(encode_i16_nibbles(0x0346), [0x00, 0x03, 0x04, 0x06]);
        assert_eq!(
            decode_i16_nibbles([0x00, 0x03, 0x04, 0x06]).unwrap(),
            0x0346
        );

        // -159.9° = -2132 = 0xF7AC (doc table notes 0xF7AB = -2133 = -159.975°)
        assert_eq!(encode_i16_nibbles(-2133), [0x0F, 0x07, 0x0A, 0x0B]);
        assert_eq!(decode_i16_nibbles([0x0F, 0x07, 0x0A, 0x0B]).unwrap(), -2133);

        // Zero
        assert_eq!(encode_i16_nibbles(0), [0, 0, 0, 0]);
        assert_eq!(decode_i16_nibbles([0, 0, 0, 0]).unwrap(), 0);
    }

    #[test]
    fn nibble_decoding_rejects_high_bits() {
        let err = decode_u16_nibbles([0x10, 0x00, 0x00, 0x00]).unwrap_err();
        assert!(err.to_string().contains("high bits"));
    }

    #[test]
    fn frame_roundtrip() {
        let raw = Frame::encode(PayloadType::Inquiry, 42, &INQ_PAN_TILT_POS).unwrap();
        assert_eq!(
            raw,
            vec![
                0x01, 0x10, // Inquiry
                0x00, 0x05, // Length 5
                0x00, 0x00, 0x00, 0x2A, // Seq 42
                0x81, 0x09, 0x06, 0x12, 0xFF,
            ]
        );
        let decoded = Frame::decode(&raw).unwrap();
        assert_eq!(decoded.payload_type, PayloadType::Inquiry);
        assert_eq!(decoded.sequence, 42);
        assert_eq!(decoded.payload, INQ_PAN_TILT_POS);
    }

    #[test]
    fn frame_decode_rejects_truncated() {
        assert!(Frame::decode(&[0x01, 0x11, 0x00]).is_err());
        assert!(Frame::decode(&[0x01, 0x11, 0x00, 0x05, 0, 0, 0, 1, 0x90, 0x50]).is_err());
    }

    #[test]
    fn reply_parsing() {
        assert_eq!(
            Reply::parse(&[0x90, 0x41, 0xFF]).unwrap(),
            Reply::Ack { socket: 1 }
        );
        assert_eq!(
            Reply::parse(&[0x90, 0x51, 0xFF]).unwrap(),
            Reply::Completion { socket: 1 }
        );
        assert_eq!(
            Reply::parse(&[0x90, 0x60, 0x02, 0xFF]).unwrap(),
            Reply::Error {
                socket: 0,
                code: 0x02
            }
        );

        let reply = Reply::parse(&[
            0x90, 0x50, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x0B, 0x0F, 0x00, 0xFF,
        ])
        .unwrap();
        let Reply::InquiryData(data) = reply else {
            panic!("expected inquiry data");
        };
        let pos = parse_pan_tilt_position(&data).unwrap();
        assert_eq!(pos.pan_steps, 0);
        assert_eq!(pos.tilt_steps, -1040);
        assert!((pos.tilt_deg() - (-78.0)).abs() < 1e-6);
    }

    #[test]
    fn pan_tilt_abs_and_zoom_builders() {
        let pt = cmd_pan_tilt_absolute(0x10, 0x10, 0, -1040);
        assert_eq!(
            pt,
            [
                0x81, 0x01, 0x06, 0x02, 0x10, 0x10, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x0B, 0x0F, 0x00,
                0xFF
            ]
        );

        let z = cmd_zoom_direct(2500);
        assert_eq!(z, [0x81, 0x01, 0x04, 0x47, 0x00, 0x09, 0x0C, 0x04, 0xFF]);
        assert_eq!(parse_zoom_position(&z[4..8]).unwrap(), 2500);
    }

    #[tokio::test]
    async fn visca_transport_loopback_roundtrip_and_stale_seq_filter() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            // 1. Sequence reset
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let req = Frame::decode(&buf[..n]).unwrap();
            assert_eq!(req.payload_type, PayloadType::ControlCommand);
            let reply = Frame::encode(PayloadType::ControlReply, 0, &[0x01]).unwrap();
            server.send_to(&reply, peer).await.unwrap();

            // 2. Pan/tilt inquiry: send a stale seq=999 frame first, then the matching reply
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let req = Frame::decode(&buf[..n]).unwrap();
            assert_eq!(req.payload_type, PayloadType::Inquiry);
            let stale = Frame::encode(PayloadType::Reply, 999, &[0x90, 0x41, 0xFF]).unwrap();
            server.send_to(&stale, peer).await.unwrap();
            let p = encode_i16_nibbles(degrees_to_steps(15.0));
            let t = encode_i16_nibbles(degrees_to_steps(-30.0));
            let payload = [
                0x90, 0x50, p[0], p[1], p[2], p[3], t[0], t[1], t[2], t[3], 0xFF,
            ];
            let reply = Frame::encode(PayloadType::Reply, req.sequence, &payload).unwrap();
            server.send_to(&reply, peer).await.unwrap();

            // 3. Zoom direct command: Ack then Completion
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let req = Frame::decode(&buf[..n]).unwrap();
            assert_eq!(req.payload_type, PayloadType::Command);
            let ack = Frame::encode(PayloadType::Reply, req.sequence, &[0x90, 0x41, 0xFF]).unwrap();
            let comp =
                Frame::encode(PayloadType::Reply, req.sequence, &[0x90, 0x51, 0xFF]).unwrap();
            server.send_to(&ack, peer).await.unwrap();
            server.send_to(&comp, peer).await.unwrap();
        });

        let mut client = ViscaTransport::connect_addr(addr).await.unwrap();
        let pos = client.inquire_pan_tilt().await.unwrap();
        assert!((pos.pan_deg() - 15.0).abs() < 0.01);
        assert!((pos.tilt_deg() - (-30.0)).abs() < 0.01);
        client.set_zoom_direct(2.3).await.unwrap();

        server_task.await.unwrap();
    }
}
