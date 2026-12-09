//! Wire protocol between makiwm and its Dock plug-in (MAKI-65).
//!
//! Only the Dock may move, hide or re-desktop *other* apps' windows freely, so makiwm can load a
//! small plug-in into `Dock.app` and send it requests over a Unix socket in the user's
//! Application Support folder. This crate is the protocol both sides share. It is deliberately
//! dependency-free and allocation-light, and the decoder validates everything: a malformed or
//! hostile message must produce an error, never a panic inside the Dock.
//!
//! Framing: every message is `u32` little-endian body length, then the body. A body starts with a
//! one-byte opcode followed by that message's fields, all little-endian. Bodies longer than
//! [`MAX_BODY_LEN`] are rejected before anything is read.
//!
//! The first exchange on a connection is always [`Request::Handshake`] /
//! [`Response::Handshake`]; a peer whose [`PROTOCOL_VERSION`] differs must close the connection.

use std::fmt;
use std::path::{Path, PathBuf};

/// Bumped on any incompatible change to a message's layout or meaning.
pub const PROTOCOL_VERSION: u16 = 1;

/// Largest accepted message body. Every request is a few dozen bytes.
pub const MAX_BODY_LEN: u32 = 256;

/// Socket file name inside makiwm's Application Support folder.
pub const SOCKET_NAME: &str = "dock.sock";

/// `~/Library/Application Support/makiwm/dock.sock` for the given home folder.
pub fn socket_path(home: &Path) -> PathBuf {
    home.join("Library/Application Support/makiwm")
        .join(SOCKET_NAME)
}

/// What the loaded plug-in can do, reported in its handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities(pub u32);

impl Capabilities {
    /// Move a window to any position, including fully off screen.
    pub const MOVE: Self = Self(1 << 0);
    /// Move a window to another desktop (macOS Space).
    pub const MOVE_TO_SPACE: Self = Self(1 << 1);
    /// Change a window's opacity.
    pub const OPACITY: Self = Self(1 << 2);
    /// Turn a window's shadow on or off.
    pub const SHADOW: Self = Self(1 << 3);
    /// Order a window above another one.
    pub const ORDER: Self = Self(1 << 4);
    /// Visually slide a window via WindowServer transform without moving its AppKit backing frame.
    pub const SLIDE: Self = Self(1 << 5);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// A request from makiwm to the plug-in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Request {
    /// First message on every connection.
    Handshake { protocol_version: u16 },
    /// Move window `wid`'s top-left corner to `(x, y)` in global display points.
    MoveWindow { wid: u32, x: i32, y: i32 },
    /// Move window `wid` to the desktop with managed Space id `space`.
    MoveWindowToSpace { wid: u32, space: u64 },
    /// Set window `wid`'s opacity, `0.0..=1.0`.
    SetOpacity { wid: u32, opacity: f32 },
    /// Turn window `wid`'s shadow on or off.
    SetShadow { wid: u32, shadow: bool },
    /// Order window `wid` directly above `relative_to`.
    OrderAbove { wid: u32, relative_to: u32 },
    /// Visually slide window `wid`'s top-left corner to `(x, y)` via WindowServer transform
    /// without moving its AppKit backing frame (used for smooth 120 fps animations past the menu
    /// bar / screen edges without AppKit snap-back or clamping).
    SlideWindow { wid: u32, x: i32, y: i32 },
}

/// The plug-in's answer to one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Response {
    Handshake {
        protocol_version: u16,
        capabilities: Capabilities,
    },
    Ok,
    Error(ErrorCode),
}

/// Why the plug-in refused or failed a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// The window id doesn't exist (any more).
    NoSuchWindow,
    /// The plug-in doesn't support this request (see [`Capabilities`]).
    Unsupported,
    /// The request was malformed.
    BadRequest,
    /// The underlying system call failed.
    Failed,
    /// An error code this side doesn't know about.
    Unknown(u8),
}

impl ErrorCode {
    fn to_byte(self) -> u8 {
        match self {
            Self::NoSuchWindow => 1,
            Self::Unsupported => 2,
            Self::BadRequest => 3,
            Self::Failed => 4,
            Self::Unknown(b) => b,
        }
    }

    fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::NoSuchWindow,
            2 => Self::Unsupported,
            3 => Self::BadRequest,
            4 => Self::Failed,
            b => Self::Unknown(b),
        }
    }
}

/// Why a message couldn't be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Fewer bytes than the framing or the message needs.
    Truncated,
    /// The body length is larger than [`MAX_BODY_LEN`].
    TooLong(u32),
    /// Bytes left over after the message's last field.
    TrailingBytes,
    /// Unknown opcode.
    UnknownOpcode(u8),
    /// A field holds a value outside its allowed range.
    InvalidField(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "message is truncated"),
            Self::TooLong(n) => write!(f, "message body of {n} bytes exceeds {MAX_BODY_LEN}"),
            Self::TrailingBytes => write!(f, "unexpected bytes after the message"),
            Self::UnknownOpcode(op) => write!(f, "unknown opcode {op:#04x}"),
            Self::InvalidField(name) => write!(f, "invalid value for {name}"),
        }
    }
}

impl std::error::Error for DecodeError {}

mod op {
    pub const HANDSHAKE: u8 = 0x01;
    pub const MOVE_WINDOW: u8 = 0x10;
    pub const MOVE_WINDOW_TO_SPACE: u8 = 0x11;
    pub const SET_OPACITY: u8 = 0x12;
    pub const SET_SHADOW: u8 = 0x13;
    pub const ORDER_ABOVE: u8 = 0x14;
    pub const SLIDE_WINDOW: u8 = 0x15;

    pub const R_HANDSHAKE: u8 = 0x81;
    pub const R_OK: u8 = 0x82;
    pub const R_ERROR: u8 = 0x83;
}

impl Request {
    /// The framed message (length prefix included).
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(24);
        match *self {
            Self::Handshake { protocol_version } => {
                body.push(op::HANDSHAKE);
                body.extend_from_slice(&protocol_version.to_le_bytes());
            }
            Self::MoveWindow { wid, x, y } => {
                body.push(op::MOVE_WINDOW);
                body.extend_from_slice(&wid.to_le_bytes());
                body.extend_from_slice(&x.to_le_bytes());
                body.extend_from_slice(&y.to_le_bytes());
            }
            Self::MoveWindowToSpace { wid, space } => {
                body.push(op::MOVE_WINDOW_TO_SPACE);
                body.extend_from_slice(&wid.to_le_bytes());
                body.extend_from_slice(&space.to_le_bytes());
            }
            Self::SetOpacity { wid, opacity } => {
                body.push(op::SET_OPACITY);
                body.extend_from_slice(&wid.to_le_bytes());
                body.extend_from_slice(&opacity.to_le_bytes());
            }
            Self::SetShadow { wid, shadow } => {
                body.push(op::SET_SHADOW);
                body.extend_from_slice(&wid.to_le_bytes());
                body.push(u8::from(shadow));
            }
            Self::OrderAbove { wid, relative_to } => {
                body.push(op::ORDER_ABOVE);
                body.extend_from_slice(&wid.to_le_bytes());
                body.extend_from_slice(&relative_to.to_le_bytes());
            }
            Self::SlideWindow { wid, x, y } => {
                body.push(op::SLIDE_WINDOW);
                body.extend_from_slice(&wid.to_le_bytes());
                body.extend_from_slice(&x.to_le_bytes());
                body.extend_from_slice(&y.to_le_bytes());
            }
        }
        frame(body)
    }

    /// Decodes one message body (without the length prefix).
    pub fn decode_body(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        let req = match r.u8()? {
            op::HANDSHAKE => Self::Handshake {
                protocol_version: r.u16()?,
            },
            op::MOVE_WINDOW => Self::MoveWindow {
                wid: r.u32()?,
                x: r.i32()?,
                y: r.i32()?,
            },
            op::MOVE_WINDOW_TO_SPACE => Self::MoveWindowToSpace {
                wid: r.u32()?,
                space: r.u64()?,
            },
            op::SET_OPACITY => {
                let wid = r.u32()?;
                let opacity = r.f32()?;
                if !(0.0..=1.0).contains(&opacity) {
                    return Err(DecodeError::InvalidField("opacity"));
                }
                Self::SetOpacity { wid, opacity }
            }
            op::SET_SHADOW => Self::SetShadow {
                wid: r.u32()?,
                shadow: r.bool("shadow")?,
            },
            op::ORDER_ABOVE => Self::OrderAbove {
                wid: r.u32()?,
                relative_to: r.u32()?,
            },
            op::SLIDE_WINDOW => Self::SlideWindow {
                wid: r.u32()?,
                x: r.i32()?,
                y: r.i32()?,
            },
            other => return Err(DecodeError::UnknownOpcode(other)),
        };
        r.finish()?;
        Ok(req)
    }
}

impl Response {
    /// The framed message (length prefix included).
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(8);
        match *self {
            Self::Handshake {
                protocol_version,
                capabilities,
            } => {
                body.push(op::R_HANDSHAKE);
                body.extend_from_slice(&protocol_version.to_le_bytes());
                body.extend_from_slice(&capabilities.0.to_le_bytes());
            }
            Self::Ok => body.push(op::R_OK),
            Self::Error(code) => {
                body.push(op::R_ERROR);
                body.push(code.to_byte());
            }
        }
        frame(body)
    }

    /// Decodes one message body (without the length prefix).
    pub fn decode_body(body: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(body);
        let resp = match r.u8()? {
            op::R_HANDSHAKE => Self::Handshake {
                protocol_version: r.u16()?,
                capabilities: Capabilities(r.u32()?),
            },
            op::R_OK => Self::Ok,
            op::R_ERROR => Self::Error(ErrorCode::from_byte(r.u8()?)),
            other => return Err(DecodeError::UnknownOpcode(other)),
        };
        r.finish()?;
        Ok(resp)
    }
}

/// Reads the body length from a 4-byte frame header, rejecting oversized bodies.
pub fn body_len(header: [u8; 4]) -> Result<usize, DecodeError> {
    let len = u32::from_le_bytes(header);
    if len > MAX_BODY_LEN {
        return Err(DecodeError::TooLong(len));
    }
    Ok(len as usize)
}

/// Splits one framed message off the front of `buf`: `(body, rest)`.
pub fn split_frame(buf: &[u8]) -> Result<(&[u8], &[u8]), DecodeError> {
    let header: [u8; 4] = buf
        .get(..4)
        .and_then(|h| h.try_into().ok())
        .ok_or(DecodeError::Truncated)?;
    let len = body_len(header)?;
    let rest = &buf[4..];
    if rest.len() < len {
        return Err(DecodeError::Truncated);
    }
    Ok(rest.split_at(len))
}

fn frame(body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let (head, rest) = self.buf.split_at_checked(N).ok_or(DecodeError::Truncated)?;
        self.buf = rest;
        Ok(head.try_into().expect("split_at_checked returned N bytes"))
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take()?))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take()?))
    }

    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(i32::from_le_bytes(self.take()?))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take()?))
    }

    fn f32(&mut self) -> Result<f32, DecodeError> {
        Ok(f32::from_le_bytes(self.take()?))
    }

    fn bool(&mut self, name: &'static str) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::InvalidField(name)),
        }
    }

    fn finish(self) -> Result<(), DecodeError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_requests() -> Vec<Request> {
        vec![
            Request::Handshake {
                protocol_version: PROTOCOL_VERSION,
            },
            Request::MoveWindow {
                wid: 4871,
                x: -1767,
                y: 1168,
            },
            Request::MoveWindowToSpace {
                wid: 121,
                space: u64::MAX,
            },
            Request::SetOpacity {
                wid: 7,
                opacity: 0.5,
            },
            Request::SetShadow {
                wid: 7,
                shadow: false,
            },
            Request::OrderAbove {
                wid: 1,
                relative_to: 2,
            },
        ]
    }

    #[test]
    fn every_request_round_trips() {
        for req in all_requests() {
            let framed = req.encode();
            let (body, rest) = split_frame(&framed).unwrap();
            assert!(rest.is_empty());
            assert_eq!(Request::decode_body(body), Ok(req));
        }
    }

    #[test]
    fn every_response_round_trips() {
        let responses = [
            Response::Handshake {
                protocol_version: PROTOCOL_VERSION,
                capabilities: Capabilities::MOVE.union(Capabilities::MOVE_TO_SPACE),
            },
            Response::Ok,
            Response::Error(ErrorCode::NoSuchWindow),
            Response::Error(ErrorCode::Unknown(200)),
        ];
        for resp in responses {
            let framed = resp.encode();
            let (body, rest) = split_frame(&framed).unwrap();
            assert!(rest.is_empty());
            assert_eq!(Response::decode_body(body), Ok(resp));
        }
    }

    #[test]
    fn several_frames_split_in_order() {
        let mut stream = Vec::new();
        for req in all_requests() {
            stream.extend(req.encode());
        }
        let mut rest = stream.as_slice();
        for req in all_requests() {
            let (body, tail) = split_frame(rest).unwrap();
            assert_eq!(Request::decode_body(body), Ok(req));
            rest = tail;
        }
        assert!(rest.is_empty());
    }

    #[test]
    fn every_truncation_is_an_error_not_a_panic() {
        for req in all_requests() {
            let framed = req.encode();
            for cut in 0..framed.len() {
                assert_eq!(
                    split_frame(&framed[..cut]),
                    Err(DecodeError::Truncated),
                    "{req:?} cut at {cut}"
                );
            }
            let body = &framed[4..];
            for cut in 0..body.len() {
                assert_eq!(
                    Request::decode_body(&body[..cut]),
                    Err(DecodeError::Truncated),
                    "{req:?} body cut at {cut}"
                );
            }
        }
    }

    #[test]
    fn rejects_bad_messages() {
        assert_eq!(
            split_frame(&(MAX_BODY_LEN + 1).to_le_bytes()),
            Err(DecodeError::TooLong(MAX_BODY_LEN + 1))
        );
        assert_eq!(
            Request::decode_body(&[0x7f]),
            Err(DecodeError::UnknownOpcode(0x7f))
        );

        let mut body = Request::Handshake {
            protocol_version: 1,
        }
        .encode()[4..]
            .to_vec();
        body.push(0);
        assert_eq!(Request::decode_body(&body), Err(DecodeError::TrailingBytes));

        for bad in [-0.1f32, 1.5, f32::NAN, f32::INFINITY] {
            let mut body = vec![op::SET_OPACITY];
            body.extend_from_slice(&1u32.to_le_bytes());
            body.extend_from_slice(&bad.to_le_bytes());
            assert_eq!(
                Request::decode_body(&body),
                Err(DecodeError::InvalidField("opacity")),
                "{bad}"
            );
        }

        let mut body = vec![op::SET_SHADOW];
        body.extend_from_slice(&1u32.to_le_bytes());
        body.push(2);
        assert_eq!(
            Request::decode_body(&body),
            Err(DecodeError::InvalidField("shadow"))
        );
    }

    #[test]
    fn decoding_arbitrary_bytes_never_panics() {
        // A tiny deterministic fuzz: every 1- to 3-byte body, plus every opcode followed by a
        // range of field bytes.
        for a in 0..=255u8 {
            let _ = Request::decode_body(&[a]);
            let _ = Response::decode_body(&[a]);
            for b in (0..=255u8).step_by(17) {
                let _ = Request::decode_body(&[a, b]);
                let _ = Response::decode_body(&[a, b, b]);
                let body = [a, b, b, b, b, b, b, b, b, b, b, b, b, b];
                for len in 0..body.len() {
                    let _ = Request::decode_body(&body[..len]);
                    let _ = Response::decode_body(&body[..len]);
                }
            }
        }
    }

    #[test]
    fn socket_lives_in_application_support() {
        assert_eq!(
            socket_path(Path::new("/Users/someone")),
            PathBuf::from("/Users/someone/Library/Application Support/makiwm/dock.sock")
        );
    }

    #[test]
    fn capabilities_contain_their_parts() {
        let caps = Capabilities::MOVE.union(Capabilities::SHADOW);
        assert!(caps.contains(Capabilities::MOVE));
        assert!(caps.contains(Capabilities::SHADOW));
        assert!(!caps.contains(Capabilities::MOVE_TO_SPACE));
        assert!(Capabilities::default().contains(Capabilities(0)));
    }
}
