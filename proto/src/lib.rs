//! Wire protocol for pterm daemon <-> client communication.
//!
//! All messages are framed as: [type: u8] [length: u32 LE] [payload: &[u8]]
//!
//! ```text
//!  ┌─ message type
//!  │              ┌─ payload
//! ┌┴─┬───────────┬┴───────
//! │  │  │  │  │  │  │  │   ...
//! └──┴┬──────────┴────────
//!     └─ payload length
//! ```

use std::fmt;

/// Wire protocol version. Bump on incompatible changes.
pub const PROTO_VERSION: u32 = 2;
/// Per-frame payload limits. Framing and protocol version remain unchanged.
// ponytail: fixed caps cover measured colored histories; stream/chunk replies
// if larger individual responses must be supported.
pub const MAX_CLIENT_PAYLOAD: usize = 1024 * 1024;
pub const MAX_SERVER_PAYLOAD: usize = 64 * 1024 * 1024;

/// Client → Daemon message types
pub mod client {
    /// Forward keyboard input to pty
    /// Payload: raw bytes to write to pty stdin
    pub const INPUT: u8 = 0x01;

    /// Resize the pty
    /// Payload: [cols: u16 LE] [rows: u16 LE]
    pub const RESIZE: u8 = 0x02;

    /// Graceful detach request (no payload)
    pub const DETACH: u8 = 0x03;

    /// Request terminal redraw (no payload)
    pub const REDRAW: u8 = 0x04;

    /// Request a plain-text snapshot of the visible terminal screen (no payload)
    pub const SNAPSHOT_TEXT: u8 = 0x05;

    /// Request a diagnostic dump of the daemon-side terminal state (no payload)
    pub const DUMP: u8 = 0x06;

    /// Handshake. Payload: [proto_version: u32 LE] [flags: u32 LE]
    pub const HELLO: u8 = 0x07;

    /// Request full contents (scrollback + visible screen).
    /// Payload: empty for plain text, or [`crate::full_text_flags::ANSI`] for SGR.
    /// Older daemons ignore the optional payload and return plain text.
    pub const FULL_TEXT: u8 = 0x08;

    /// Request an ANSI-colored snapshot of the visible terminal screen (no payload)
    pub const SNAPSHOT_ANSI: u8 = 0x09;

    /// Report a managed client renderer size without changing PTY authority.
    /// Payload: cols:u16, rows:u16 (little endian).
    pub const VIEW_SIZE: u8 = 0x0a;

    /// Set authoritative dimensions from a one-shot controller. The server
    /// replies with RESIZE_ACK only after processing this request.
    pub const SET_SIZE: u8 = 0x0b;

    /// Managed mouse origin, ordered before the native mouse reports.
    /// Payload: row_base:i32, leftcol:i32 (little endian). row_base=i32::MIN
    /// invalidates the origin while the native display is being reset.
    pub const INPUT_ORIGIN: u8 = 0x0c;

    /// Subscribe on a dedicated, non-rendering connection to live context changes.
    /// A one-byte mask requests shell cwd (bit 0) and/or foreground executable (bit 1).
    pub const SUBSCRIBE_CONTEXT: u8 = 0x0d;
}

pub mod context_fields {
    pub const CWD: u8 = 1;
    pub const FOREGROUND: u8 = 2;
    pub const ALL: u8 = CWD | FOREGROUND;
}

/// Bound the context payload independently of terminal frames.
pub const MAX_CONTEXT_PAYLOAD: usize = 16 * 1024;

/// Optional flags carried in a FULL_TEXT request's single-byte payload.
pub mod full_text_flags {
    pub const ANSI: u8 = 1;
}

/// Flags carried in the client HELLO payload.
pub mod hello_flags {
    /// Client wants scrollback history replay on attach.
    pub const REQUEST_HISTORY: u32 = 1 << 0;

    /// Request canonical, cropped view frames instead of raw terminal output.
    pub const CANONICAL_VIEW: u32 = 1 << 1;
}

/// Daemon → Client message types
pub mod server {
    /// pty output (raw bytes from pty stdout)
    /// Payload: raw bytes
    pub const OUTPUT: u8 = 0x01;

    /// Child process exited
    /// Payload: [exit_code: i32 LE]
    pub const EXIT: u8 = 0x02;

    /// Terminal state snapshot (sent on initial attach)
    /// Payload: escape sequences reproducing current terminal state
    pub const STATE_SYNC: u8 = 0x80;

    /// Plain-text snapshot of the visible terminal screen
    /// Payload: UTF-8 text rows separated by LF
    pub const SNAPSHOT_TEXT: u8 = 0x81;

    /// Diagnostic dump of the daemon-side terminal state
    /// Payload: UTF-8 JSON
    pub const DUMP: u8 = 0x82;

    /// Handshake reply. Payload:
    /// [proto_version: u32 LE] [pkg_version: UTF-8 (rest of payload)]
    pub const HELLO_ACK: u8 = 0x83;

    /// Scrollback history replay, sent once before the initial STATE_SYNC to
    /// clients that requested it via `hello_flags::REQUEST_HISTORY`.
    /// Payload: raw escape sequences, written to stdout like OUTPUT.
    pub const HISTORY: u8 = 0x84;

    /// Full contents (scrollback + visible screen).
    /// Payload: UTF-8 logical lines separated by LF, optionally with SGR
    /// when the FULL_TEXT request included full_text_flags::ANSI.
    pub const FULL_TEXT: u8 = 0x85;

    /// ANSI-colored snapshot of the visible terminal screen.
    /// Payload: UTF-8 text rows with SGR escape sequences, separated by LF
    pub const SNAPSHOT_ANSI: u8 = 0x86;

    /// Managed renderer update: flags:u8 followed by ANSI bytes. Bit 0 asks
    /// the client to replace its scrollback before replaying the bytes.
    pub const VIEW: u8 = 0x87;

    /// A one-shot non-render event for managed clients (e.g. BEL or an OSC52
    /// clipboard write). Never replay these on resize or screen refresh.
    pub const VIEW_EVENT: u8 = 0x88;

    /// Successful SET_SIZE acknowledgement, echoing cols:u16, rows:u16.
    pub const RESIZE_ACK: u8 = 0x89;

    /// Live context as UTF-8 JSON, with nullable cwd and foreground.
    pub const CONTEXT: u8 = 0x8a;
}

/// Encode a framed message into a `Vec<u8>`.
pub fn encode(msg_type: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut buf = Vec::with_capacity(HEADER_SIZE + payload.len());
    buf.push(msg_type);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// Header size: 1 byte type + 4 bytes length
pub const HEADER_SIZE: usize = 5;
pub const RESIZE_PAYLOAD_SIZE: usize = 4;
pub const EXIT_PAYLOAD_SIZE: usize = 4;
pub const HELLO_PAYLOAD_SIZE: usize = 8;
/// HELLO_ACK payload starts with the protocol version.
pub const HELLO_ACK_MIN_PAYLOAD_SIZE: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub msg_type: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    FrameTooLarge { length: usize, limit: usize },
    InvalidResizePayloadLen(usize),
    InvalidExitPayloadLen(usize),
    InvalidHelloPayloadLen(usize),
    InvalidHelloAckPayloadLen(usize),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { length, limit } => {
                write!(f, "frame payload length {length} exceeds limit {limit}")
            }
            Self::InvalidResizePayloadLen(len) => {
                write!(
                    f,
                    "invalid resize payload length: expected {} bytes, got {}",
                    RESIZE_PAYLOAD_SIZE, len
                )
            }
            Self::InvalidExitPayloadLen(len) => {
                write!(
                    f,
                    "invalid exit payload length: expected {} bytes, got {}",
                    EXIT_PAYLOAD_SIZE, len
                )
            }
            Self::InvalidHelloPayloadLen(len) => {
                write!(
                    f,
                    "invalid hello payload length: expected {} bytes, got {}",
                    HELLO_PAYLOAD_SIZE, len
                )
            }
            Self::InvalidHelloAckPayloadLen(len) => {
                write!(
                    f,
                    "invalid hello ack payload length: expected at least {} bytes, got {}",
                    HELLO_ACK_MIN_PAYLOAD_SIZE, len
                )
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// Parse a message header. Returns (msg_type, payload_length).
pub fn decode_header(header: &[u8; HEADER_SIZE]) -> (u8, u32) {
    let msg_type = header[0];
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    (msg_type, len)
}

/// Decode all complete frames from `recv_buf`, leaving any trailing partial
/// frame bytes in place for the next read. Call after each bounded socket read
/// so a peer cannot accumulate multiple unprocessed frames in memory.
/// Oversized lengths are rejected as soon as their header is complete.
pub fn decode_frames(
    recv_buf: &mut Vec<u8>,
    max_payload: usize,
) -> Result<Vec<Frame>, DecodeError> {
    let mut frames = Vec::new();
    let mut offset = 0;

    while offset + HEADER_SIZE <= recv_buf.len() {
        let header: [u8; HEADER_SIZE] = recv_buf[offset..offset + HEADER_SIZE]
            .try_into()
            .expect("header slice length should match HEADER_SIZE");
        let (msg_type, payload_len) = decode_header(&header);
        let payload_len = payload_len as usize;
        if payload_len > max_payload {
            return Err(DecodeError::FrameTooLarge {
                length: payload_len,
                limit: max_payload,
            });
        }

        if payload_len > recv_buf.len() - offset - HEADER_SIZE {
            break;
        }

        offset += HEADER_SIZE;
        let payload = recv_buf[offset..offset + payload_len].to_vec();
        offset += payload_len;

        frames.push(Frame { msg_type, payload });
    }

    if offset > 0 {
        recv_buf.drain(..offset);
    }

    Ok(frames)
}

/// Encode a resize payload.
pub fn encode_resize(cols: u16, rows: u16) -> [u8; 4] {
    let mut buf = [0u8; RESIZE_PAYLOAD_SIZE];
    buf[0..2].copy_from_slice(&cols.to_le_bytes());
    buf[2..4].copy_from_slice(&rows.to_le_bytes());
    buf
}

/// Decode a resize payload.
pub fn decode_resize(payload: &[u8; 4]) -> (u16, u16) {
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    (cols, rows)
}

pub fn parse_resize(payload: &[u8]) -> Result<(u16, u16), DecodeError> {
    let payload: &[u8; 4] = payload
        .try_into()
        .map_err(|_| DecodeError::InvalidResizePayloadLen(payload.len()))?;
    Ok(decode_resize(payload))
}

/// Encode a hello payload.
pub fn encode_hello(version: u32, flags: u32) -> [u8; HELLO_PAYLOAD_SIZE] {
    let mut buf = [0u8; HELLO_PAYLOAD_SIZE];
    buf[0..4].copy_from_slice(&version.to_le_bytes());
    buf[4..8].copy_from_slice(&flags.to_le_bytes());
    buf
}

/// Parse a hello payload. Returns (proto_version, flags).
pub fn parse_hello(payload: &[u8]) -> Result<(u32, u32), DecodeError> {
    let payload: &[u8; HELLO_PAYLOAD_SIZE] = payload
        .try_into()
        .map_err(|_| DecodeError::InvalidHelloPayloadLen(payload.len()))?;
    let version = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let flags = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
    Ok((version, flags))
}

/// Encode a hello ack payload.
pub fn encode_hello_ack(version: u32, pkg_version: &str) -> Vec<u8> {
    let mut buf = Vec::with_capacity(HELLO_ACK_MIN_PAYLOAD_SIZE + pkg_version.len());
    buf.extend_from_slice(&version.to_le_bytes());
    buf.extend_from_slice(pkg_version.as_bytes());
    buf
}

/// Parse a hello ack payload. Returns (proto_version, pkg_version).
pub fn parse_hello_ack(payload: &[u8]) -> Result<(u32, String), DecodeError> {
    if payload.len() < HELLO_ACK_MIN_PAYLOAD_SIZE {
        return Err(DecodeError::InvalidHelloAckPayloadLen(payload.len()));
    }
    let version = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let pkg_version = String::from_utf8_lossy(&payload[4..]).into_owned();
    Ok((version, pkg_version))
}

pub fn encode_exit(exit_code: i32) -> [u8; 4] {
    exit_code.to_le_bytes()
}

pub fn parse_exit(payload: &[u8]) -> Result<i32, DecodeError> {
    let payload: &[u8; 4] = payload
        .try_into()
        .map_err(|_| DecodeError::InvalidExitPayloadLen(payload.len()))?;
    Ok(i32::from_le_bytes(*payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encode_decode() {
        let payload = b"hello world";
        let encoded = encode(server::OUTPUT, payload);
        assert_eq!(encoded.len(), HEADER_SIZE + payload.len());

        let header: [u8; HEADER_SIZE] = encoded[..HEADER_SIZE].try_into().unwrap();
        let (msg_type, len) = decode_header(&header);
        assert_eq!(msg_type, server::OUTPUT);
        assert_eq!(len as usize, payload.len());
        assert_eq!(&encoded[HEADER_SIZE..], payload);
    }

    #[test]
    fn roundtrip_resize() {
        let buf = encode_resize(120, 40);
        let (cols, rows) = decode_resize(&buf);
        assert_eq!(cols, 120);
        assert_eq!(rows, 40);
    }

    #[test]
    fn decode_frames_drains_complete_frames_and_keeps_partial_tail() {
        let frame_a = encode(server::OUTPUT, b"abc");
        let frame_b = encode(server::STATE_SYNC, b"xyz");

        let mut recv_buf = Vec::new();
        recv_buf.extend_from_slice(&frame_a);
        recv_buf.extend_from_slice(&frame_b[..HEADER_SIZE + 1]);

        let frames = decode_frames(&mut recv_buf, MAX_SERVER_PAYLOAD).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].msg_type, server::OUTPUT);
        assert_eq!(frames[0].payload, b"abc");
        assert_eq!(recv_buf, frame_b[..HEADER_SIZE + 1]);
    }

    #[test]
    fn oversized_headers_are_rejected_without_waiting_for_payload() {
        for limit in [MAX_CLIENT_PAYLOAD, MAX_SERVER_PAYLOAD] {
            let mut header = vec![client::INPUT];
            header.extend_from_slice(&((limit + 1) as u32).to_le_bytes());
            let mut recv = header[..HEADER_SIZE - 1].to_vec();
            assert!(decode_frames(&mut recv, limit).unwrap().is_empty());
            recv.push(header[HEADER_SIZE - 1]);
            assert_eq!(
                decode_frames(&mut recv, limit),
                Err(DecodeError::FrameTooLarge {
                    length: limit + 1,
                    limit,
                })
            );
            assert_eq!(recv.len(), HEADER_SIZE);
        }
        let mut header = vec![server::OUTPUT];
        header.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_frames(&mut header, MAX_SERVER_PAYLOAD).is_err());
    }

    #[test]
    fn fragmented_frames_at_the_limit_and_following_frames_decode_in_order() {
        let mut wire = encode(server::HISTORY, &[b'x'; 128]);
        wire.extend(encode(server::STATE_SYNC, b"screen"));
        let mut recv = Vec::new();
        let mut frames = Vec::new();
        for chunk in wire.chunks(3) {
            recv.extend_from_slice(chunk);
            frames.extend(decode_frames(&mut recv, 128).unwrap());
            assert!(recv.len() <= HEADER_SIZE + 128);
        }
        assert_eq!(
            frames,
            vec![
                Frame {
                    msg_type: server::HISTORY,
                    payload: vec![b'x'; 128]
                },
                Frame {
                    msg_type: server::STATE_SYNC,
                    payload: b"screen".to_vec()
                }
            ]
        );
        assert!(recv.is_empty());
    }

    #[test]
    fn parse_resize_rejects_invalid_lengths() {
        let err = parse_resize(&[1, 2, 3]).unwrap_err();
        assert_eq!(err, DecodeError::InvalidResizePayloadLen(3));
    }

    #[test]
    fn parse_exit_roundtrip() {
        let payload = encode_exit(42);
        let exit_code = parse_exit(&payload).unwrap();
        assert_eq!(exit_code, 42);
    }

    #[test]
    fn hello_roundtrip() {
        let payload = encode_hello(PROTO_VERSION, hello_flags::REQUEST_HISTORY);
        let (version, flags) = parse_hello(&payload).unwrap();
        assert_eq!(version, PROTO_VERSION);
        assert_eq!(flags, hello_flags::REQUEST_HISTORY);
    }

    #[test]
    fn parse_hello_rejects_invalid_lengths() {
        let err = parse_hello(&[1, 2, 3]).unwrap_err();
        assert_eq!(err, DecodeError::InvalidHelloPayloadLen(3));
    }

    #[test]
    fn hello_ack_roundtrip() {
        let payload = encode_hello_ack(PROTO_VERSION, "1.2.3");
        let (version, pkg_version) = parse_hello_ack(&payload).unwrap();
        assert_eq!(version, PROTO_VERSION);
        assert_eq!(pkg_version, "1.2.3");
    }

    #[test]
    fn parse_hello_ack_rejects_invalid_lengths() {
        let err = parse_hello_ack(&[1, 2]).unwrap_err();
        assert_eq!(err, DecodeError::InvalidHelloAckPayloadLen(2));
    }
}
