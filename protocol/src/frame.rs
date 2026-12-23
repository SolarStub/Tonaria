//! Frame codec: 8-byte header + per-message payload, little-endian.
//!
//! Byte-level spec: `PROTOCOL.md` at the workspace root.

use std::fmt;

use crate::types::{
    msg_type, PeerInfo, HEADER_SIZE, MAX_ROOM_PEERS, NICK_MAX_LEN, PROTOCOL_VERSION, ROOM_CODE_LEN,
};

/// Errors produced while decoding (or encoding) a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// Input shorter than the fixed header.
    TooShort { have: usize, need: usize },
    /// Byte 0 does not match `PROTOCOL_VERSION`.
    UnsupportedVersion(u8),
    /// Byte 1 is not a known message tag.
    UnknownMsgType(u8),
    /// Payload ends before the message is complete.
    TruncatedPayload,
    /// Payload has bytes after the message is complete.
    TrailingBytes(usize),
    /// Nick exceeds `NICK_MAX_LEN` bytes.
    NickTooLong { len: usize },
    /// Nick bytes are not valid UTF-8.
    InvalidUtf8,
    /// Roster exceeds `MAX_ROOM_PEERS`.
    PeerOverflow,
    /// AEAD sealing failed (contract violation; unreachable with a valid key).
    Aead,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { have, need } => {
                write!(f, "frame too short: have {have} bytes, need {need}")
            }
            Self::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            Self::UnknownMsgType(t) => write!(f, "unknown message type 0x{t:02X}"),
            Self::TruncatedPayload => write!(f, "payload truncated"),
            Self::TrailingBytes(n) => write!(f, "{n} trailing payload byte(s)"),
            Self::NickTooLong { len } => write!(f, "nick too long: {len} bytes"),
            Self::InvalidUtf8 => write!(f, "nick is not valid UTF-8"),
            Self::PeerOverflow => write!(f, "roster exceeds room peer limit"),
            Self::Aead => write!(f, "AEAD sealing failed"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Decoded 8-byte frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub msg_type: u8,
    pub session_id: u16,
    pub seq: u16,
    pub ts_ms: u16,
}

impl Header {
    /// Append the little-endian header to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.version);
        out.push(self.msg_type);
        out.extend_from_slice(&self.session_id.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.ts_ms.to_le_bytes());
    }

    /// Decode the fixed header; returns the header and the remaining payload.
    pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        if bytes.len() < HEADER_SIZE {
            return Err(ProtocolError::TooShort {
                have: bytes.len(),
                need: HEADER_SIZE,
            });
        }
        let version = bytes[0];
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(version));
        }
        let header = Self {
            version,
            msg_type: bytes[1],
            session_id: u16::from_le_bytes([bytes[2], bytes[3]]),
            seq: u16::from_le_bytes([bytes[4], bytes[5]]),
            ts_ms: u16::from_le_bytes([bytes[6], bytes[7]]),
        };
        Ok((header, &bytes[HEADER_SIZE..]))
    }
}

/// A decoded protocol message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Join a room: `room_code[6]` + `nick_len u8` + `nick` (UTF-8, <= 24 bytes).
    Hello {
        room_code: [u8; ROOM_CODE_LEN],
        nick: String,
    },
    /// Cursor position inside one monitor (normalized 0..=65535) plus signed
    /// fixed-point spatial coordinates (`rel_x`, `rel_y`, scale 2048 = 1.0)
    /// relative to the sender's primary monitor origin / primary height.
    Pos {
        monitor_idx: u8,
        x: u16,
        y: u16,
        buttons: u8,
        flags: u8,
        rel_x: i16,
        rel_y: i16,
    },
    /// Heartbeat, no payload.
    Hb,
    /// Awake/asleep (`AFK_AWAKE` / `AFK_ASLEEP`).
    Afk { state: u8 },
    /// Ping-wave epicenter (normalized).
    Wave { x: u16, y: u16 },
    /// Neon stroke start.
    StrokeBegin { color: u8 },
    /// Neon stroke point (normalized) with speed bucket.
    StrokePoint { x: u16, y: u16, speed: u8 },
    /// Neon stroke end.
    StrokeEnd,
    /// Graceful leave.
    Bye,
    /// Knock on the membrane at a normalized point with impulse strength.
    Knock {
        monitor_idx: u8,
        x: u16,
        y: u16,
        impulse: u8,
    },
    /// Room toy event (stage 5): push / grab / release of a shared toy.
    /// `(monitor_idx, x, y)` locate the event (normalized inside the monitor);
    /// `ix`/`iy` are push impulse components (`TOY_KIND_PUSH` only, scaled by
    /// `TOY_IMPULSE_SCALE`).
    ToyEvent {
        kind: u8,
        toy: u8,
        monitor_idx: u8,
        x: u16,
        y: u16,
        ix: i8,
        iy: i8,
    },
    /// Room roster snapshot.
    Joined { peers: Vec<PeerInfo> },
    /// Peer joined the room.
    PeerJoin { session: u16, nick: String },
    /// Peer left the room.
    PeerLeave { session: u16 },
    /// Join refused (`REFUSED_*` reason).
    Refused { reason: u8 },
}

impl Frame {
    /// Message type tag for this frame.
    pub fn msg_type(&self) -> u8 {
        match self {
            Self::Hello { .. } => msg_type::HELLO,
            Self::Pos { .. } => msg_type::POS,
            Self::Hb => msg_type::HB,
            Self::Afk { .. } => msg_type::AFK,
            Self::Wave { .. } => msg_type::WAVE,
            Self::StrokeBegin { .. } => msg_type::STROKE_BEGIN,
            Self::StrokePoint { .. } => msg_type::STROKE_POINT,
            Self::StrokeEnd => msg_type::STROKE_END,
            Self::Bye => msg_type::BYE,
            Self::Knock { .. } => msg_type::KNOCK,
            Self::ToyEvent { .. } => msg_type::TOY_EVENT,
            Self::Joined { .. } => msg_type::JOINED,
            Self::PeerJoin { .. } => msg_type::PEER_JOIN,
            Self::PeerLeave { .. } => msg_type::PEER_LEAVE,
            Self::Refused { .. } => msg_type::REFUSED,
        }
    }

    /// Append the payload (without header) to `out`.
    ///
    /// Fails on contract violations (oversized nick, roster overflow) instead
    /// of silently truncating length bytes.
    pub fn encode_payload(&self, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        match self {
            Self::Hello { room_code, nick } => {
                out.extend_from_slice(room_code);
                push_nick(out, nick)?;
            }
            Self::Pos {
                monitor_idx,
                x,
                y,
                buttons,
                flags,
                rel_x,
                rel_y,
            } => {
                out.push(*monitor_idx);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.push(*buttons);
                out.push(*flags);
                out.extend_from_slice(&rel_x.to_le_bytes());
                out.extend_from_slice(&rel_y.to_le_bytes());
            }
            Self::Hb | Self::StrokeEnd | Self::Bye => {}
            Self::Afk { state } => out.push(*state),
            Self::Wave { x, y } => {
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
            }
            Self::StrokeBegin { color } => out.push(*color),
            Self::StrokePoint { x, y, speed } => {
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.push(*speed);
            }
            Self::Knock {
                monitor_idx,
                x,
                y,
                impulse,
            } => {
                out.push(*monitor_idx);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.push(*impulse);
            }
            Self::ToyEvent {
                kind,
                toy,
                monitor_idx,
                x,
                y,
                ix,
                iy,
            } => {
                out.push(*kind);
                out.push(*toy);
                out.push(*monitor_idx);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.push(*ix as u8);
                out.push(*iy as u8);
            }
            Self::Joined { peers } => {
                if peers.len() > MAX_ROOM_PEERS {
                    return Err(ProtocolError::PeerOverflow);
                }
                out.push(peers.len() as u8);
                for peer in peers {
                    out.extend_from_slice(&peer.session.to_le_bytes());
                    push_nick(out, &peer.nick)?;
                }
            }
            Self::PeerJoin { session, nick } => {
                out.extend_from_slice(&session.to_le_bytes());
                push_nick(out, nick)?;
            }
            Self::PeerLeave { session } => out.extend_from_slice(&session.to_le_bytes()),
            Self::Refused { reason } => out.push(*reason),
        }
        Ok(())
    }

    /// Decode a payload for the given message tag.
    pub fn decode(msg_type: u8, payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut reader = Reader::new(payload);
        match msg_type {
            msg_type::HELLO => {
                let room_code: [u8; ROOM_CODE_LEN] = reader
                    .take(ROOM_CODE_LEN)?
                    .try_into()
                    .expect("take() guarantees ROOM_CODE_LEN bytes");
                let nick = read_nick(&mut reader)?;
                reader.finish()?;
                Ok(Self::Hello { room_code, nick })
            }
            msg_type::POS => {
                let frame = Self::Pos {
                    monitor_idx: reader.u8()?,
                    x: reader.u16()?,
                    y: reader.u16()?,
                    buttons: reader.u8()?,
                    flags: reader.u8()?,
                    rel_x: reader.i16()?,
                    rel_y: reader.i16()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::HB => {
                reader.finish()?;
                Ok(Self::Hb)
            }
            msg_type::AFK => {
                let frame = Self::Afk {
                    state: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::WAVE => {
                let frame = Self::Wave {
                    x: reader.u16()?,
                    y: reader.u16()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::STROKE_BEGIN => {
                let frame = Self::StrokeBegin {
                    color: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::STROKE_POINT => {
                let frame = Self::StrokePoint {
                    x: reader.u16()?,
                    y: reader.u16()?,
                    speed: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::STROKE_END => {
                reader.finish()?;
                Ok(Self::StrokeEnd)
            }
            msg_type::BYE => {
                reader.finish()?;
                Ok(Self::Bye)
            }
            msg_type::KNOCK => {
                let frame = Self::Knock {
                    monitor_idx: reader.u8()?,
                    x: reader.u16()?,
                    y: reader.u16()?,
                    impulse: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::TOY_EVENT => {
                let frame = Self::ToyEvent {
                    kind: reader.u8()?,
                    toy: reader.u8()?,
                    monitor_idx: reader.u8()?,
                    x: reader.u16()?,
                    y: reader.u16()?,
                    ix: reader.u8()? as i8,
                    iy: reader.u8()? as i8,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::JOINED => {
                let count = reader.u8()?;
                if count as usize > MAX_ROOM_PEERS {
                    return Err(ProtocolError::PeerOverflow);
                }
                let mut peers = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let session = reader.u16()?;
                    let nick = read_nick(&mut reader)?;
                    peers.push(PeerInfo { session, nick });
                }
                reader.finish()?;
                Ok(Self::Joined { peers })
            }
            msg_type::PEER_JOIN => {
                let frame = Self::PeerJoin {
                    session: reader.u16()?,
                    nick: read_nick(&mut reader)?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::PEER_LEAVE => {
                let frame = Self::PeerLeave {
                    session: reader.u16()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::REFUSED => {
                let frame = Self::Refused {
                    reason: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            other => Err(ProtocolError::UnknownMsgType(other)),
        }
    }
}

/// Encode a full frame (header + payload) ready for UDP transmission.
pub fn encode_frame(
    frame: &Frame,
    session_id: u16,
    seq: u16,
    ts_ms: u16,
) -> Result<Vec<u8>, ProtocolError> {
    let mut out = Vec::with_capacity(HEADER_SIZE + 64);
    Header {
        version: PROTOCOL_VERSION,
        msg_type: frame.msg_type(),
        session_id,
        seq,
        ts_ms,
    }
    .encode(&mut out);
    frame.encode_payload(&mut out)?;
    Ok(out)
}

/// Decode a full frame (header + payload).
pub fn decode_frame(bytes: &[u8]) -> Result<(Header, Frame), ProtocolError> {
    let (header, payload) = Header::decode(bytes)?;
    let frame = Frame::decode(header.msg_type, payload)?;
    Ok((header, frame))
}

fn push_nick(out: &mut Vec<u8>, nick: &str) -> Result<(), ProtocolError> {
    let bytes = nick.as_bytes();
    if bytes.len() > NICK_MAX_LEN {
        return Err(ProtocolError::NickTooLong { len: bytes.len() });
    }
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
    Ok(())
}

fn read_nick(reader: &mut Reader<'_>) -> Result<String, ProtocolError> {
    let len = reader.u8()?;
    if len as usize > NICK_MAX_LEN {
        return Err(ProtocolError::NickTooLong { len: len as usize });
    }
    let bytes = reader.take(len as usize)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| ProtocolError::InvalidUtf8)
}

/// Bounds-checked little-endian reader over a payload slice.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        let bytes = self.take(1)?;
        Ok(bytes[0])
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn i16(&mut self) -> Result<i16, ProtocolError> {
        let bytes = self.take(2)?;
        Ok(i16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtocolError> {
        if self.pos + n > self.bytes.len() {
            return Err(ProtocolError::TruncatedPayload);
        }
        let slice = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn finish(&self) -> Result<(), ProtocolError> {
        let remaining = self.bytes.len() - self.pos;
        if remaining != 0 {
            return Err(ProtocolError::TrailingBytes(remaining));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{msg_type, PeerInfo, TOY_BALL, TOY_IMPULSE_SCALE, TOY_KIND_PUSH};

    fn round_trip(frame: Frame, session_id: u16, seq: u16, ts_ms: u16) {
        let bytes = encode_frame(&frame, session_id, seq, ts_ms).expect("encode");
        let (header, decoded) = decode_frame(&bytes).expect("decode");
        assert_eq!(header.version, PROTOCOL_VERSION);
        assert_eq!(header.session_id, session_id);
        assert_eq!(header.seq, seq);
        assert_eq!(header.ts_ms, ts_ms);
        assert_eq!(header.msg_type, frame.msg_type());
        assert_eq!(decoded, frame);
    }

    #[test]
    fn header_is_little_endian_eight_bytes() {
        let mut out = Vec::new();
        Header {
            version: 1,
            msg_type: 0x42,
            session_id: 0x0102,
            seq: 0x0304,
            ts_ms: 0x0506,
        }
        .encode(&mut out);
        assert_eq!(out, vec![1, 0x42, 0x02, 0x01, 0x04, 0x03, 0x06, 0x05]);
    }

    #[test]
    fn round_trip_all_message_types() {
        round_trip(
            Frame::Hello {
                room_code: *b"ABC123",
                nick: "Алиса".into(),
            },
            0,
            7,
            1234,
        );
        round_trip(
            Frame::Pos {
                monitor_idx: 2,
                x: 65535,
                y: 0,
                buttons: 5,
                flags: 3,
                rel_x: -3641,
                rel_y: 1024,
            },
            1,
            u16::MAX,
            0,
        );
        // Signed fixed-point extremes survive the round trip.
        round_trip(
            Frame::Pos {
                monitor_idx: 0,
                x: 0,
                y: 0,
                buttons: 0,
                flags: 0,
                rel_x: i16::MIN,
                rel_y: i16::MAX,
            },
            1,
            2,
            3,
        );
        round_trip(Frame::Hb, 1, 8, 9);
        round_trip(Frame::Afk { state: 1 }, 1, 9, 10);
        round_trip(Frame::Wave { x: 300, y: 400 }, 1, 10, 11);
        round_trip(Frame::StrokeBegin { color: 200 }, 1, 11, 12);
        round_trip(
            Frame::StrokePoint {
                x: 1,
                y: 2,
                speed: 3,
            },
            1,
            12,
            13,
        );
        round_trip(Frame::StrokeEnd, 1, 13, 14);
        round_trip(Frame::Bye, 1, 14, 15);
        round_trip(
            Frame::Knock {
                monitor_idx: 1,
                x: 100,
                y: 200,
                impulse: 50,
            },
            1,
            15,
            16,
        );
        round_trip(
            Frame::ToyEvent {
                kind: TOY_KIND_PUSH,
                toy: TOY_BALL,
                monitor_idx: 2,
                x: 300,
                y: 400,
                ix: -5,
                iy: 12,
            },
            1,
            20,
            21,
        );
        // Impulse extremes survive the round trip (i8 sign preservation).
        round_trip(
            Frame::ToyEvent {
                kind: TOY_KIND_PUSH,
                toy: TOY_BALL,
                monitor_idx: 0,
                x: 0,
                y: 0,
                ix: i8::MIN,
                iy: i8::MAX,
            },
            1,
            21,
            22,
        );
        assert_eq!(TOY_IMPULSE_SCALE, 16);
        round_trip(
            Frame::Joined {
                peers: vec![
                    PeerInfo {
                        session: 1,
                        nick: "Alice".into(),
                    },
                    PeerInfo {
                        session: 2,
                        nick: "Боб".into(),
                    },
                ],
            },
            0,
            16,
            17,
        );
        round_trip(
            Frame::PeerJoin {
                session: 5,
                nick: "Carl".into(),
            },
            0,
            17,
            18,
        );
        round_trip(Frame::PeerLeave { session: 5 }, 0, 18, 19);
        round_trip(Frame::Refused { reason: 4 }, 0, 19, 20);
    }

    #[test]
    fn joined_roster_boundaries() {
        round_trip(Frame::Joined { peers: vec![] }, 0, 0, 0);
        let full: Vec<PeerInfo> = (0..MAX_ROOM_PEERS as u16)
            .map(|session| PeerInfo {
                session,
                nick: format!("p{session}"),
            })
            .collect();
        round_trip(Frame::Joined { peers: full }, 0, 0, 0);
    }

    #[test]
    fn encode_rejects_oversized_nick() {
        let frame = Frame::Hello {
            room_code: *b"ABC123",
            nick: "x".repeat(NICK_MAX_LEN + 1),
        };
        assert_eq!(
            frame.encode_payload(&mut Vec::new()),
            Err(ProtocolError::NickTooLong {
                len: NICK_MAX_LEN + 1
            })
        );
    }

    #[test]
    fn encode_rejects_roster_overflow() {
        let peers: Vec<PeerInfo> = (0..=(MAX_ROOM_PEERS as u16))
            .map(|session| PeerInfo {
                session,
                nick: format!("p{session}"),
            })
            .collect();
        assert_eq!(
            Frame::Joined { peers }.encode_payload(&mut Vec::new()),
            Err(ProtocolError::PeerOverflow)
        );
    }

    #[test]
    fn reject_wrong_version() {
        let mut bytes = encode_frame(&Frame::Hb, 0, 0, 0).expect("encode");
        bytes[0] = 2;
        assert_eq!(
            decode_frame(&bytes),
            Err(ProtocolError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn reject_unknown_msg_type() {
        let bytes = vec![1, 0x7F, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            decode_frame(&bytes),
            Err(ProtocolError::UnknownMsgType(0x7F))
        );
    }

    #[test]
    fn reject_short_header() {
        assert_eq!(
            decode_frame(&[1, 0x03]),
            Err(ProtocolError::TooShort { have: 2, need: 8 })
        );
        assert_eq!(
            decode_frame(&[]),
            Err(ProtocolError::TooShort { have: 0, need: 8 })
        );
    }

    #[test]
    fn reject_truncated_payloads() {
        // POS needs 11 payload bytes (1 + 2 + 2 + 1 + 1 + 2 + 2).
        let mut bytes = encode_frame(
            &Frame::Pos {
                monitor_idx: 0,
                x: 1,
                y: 2,
                buttons: 0,
                flags: 0,
                rel_x: -2048,
                rel_y: 2048,
            },
            0,
            0,
            0,
        )
        .expect("encode");
        assert_eq!(bytes.len(), HEADER_SIZE + 11);
        bytes.truncate(bytes.len() - 1);
        assert_eq!(decode_frame(&bytes), Err(ProtocolError::TruncatedPayload));

        // HELLO with nick_len exceeding the remaining bytes.
        let mut hello = vec![1, msg_type::HELLO, 0, 0, 0, 0, 0, 0];
        hello.extend_from_slice(b"ABC123");
        hello.push(24); // nick_len, but no nick bytes follow
        assert_eq!(decode_frame(&hello), Err(ProtocolError::TruncatedPayload));

        // TOY_EVENT needs 9 payload bytes; one missing fails the decode.
        let mut bytes = encode_frame(
            &Frame::ToyEvent {
                kind: TOY_KIND_PUSH,
                toy: TOY_BALL,
                monitor_idx: 0,
                x: 1,
                y: 2,
                ix: 0,
                iy: 0,
            },
            0,
            0,
            0,
        )
        .expect("encode");
        bytes.truncate(bytes.len() - 1);
        assert_eq!(decode_frame(&bytes), Err(ProtocolError::TruncatedPayload));
    }

    #[test]
    fn reject_trailing_bytes() {
        let mut bytes = encode_frame(&Frame::Hb, 0, 0, 0).expect("encode");
        bytes.push(0xFF);
        assert_eq!(decode_frame(&bytes), Err(ProtocolError::TrailingBytes(1)));

        // POS with 12-byte payload (1 trailing byte) is rejected.
        let mut pos = encode_frame(
            &Frame::Pos {
                monitor_idx: 0,
                x: 1,
                y: 2,
                buttons: 0,
                flags: 0,
                rel_x: 0,
                rel_y: 0,
            },
            0,
            0,
            0,
        )
        .expect("encode");
        pos.push(0xAA);
        assert_eq!(decode_frame(&pos), Err(ProtocolError::TrailingBytes(1)));

        // Legacy 7-byte POS payload (missing rel_x/rel_y) is rejected.
        let legacy_pos = vec![1, msg_type::POS, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2, 0, 0, 0];
        assert_eq!(
            decode_frame(&legacy_pos),
            Err(ProtocolError::TruncatedPayload)
        );
    }

    #[test]
    fn reject_invalid_utf8_nick() {
        // PEER_JOIN with invalid UTF-8 nick bytes.
        let mut frame = vec![1, msg_type::PEER_JOIN, 0, 0, 0, 0, 0, 0];
        frame.extend_from_slice(&1u16.to_le_bytes());
        frame.push(2);
        frame.extend_from_slice(&[0xFF, 0xFE]);
        assert_eq!(decode_frame(&frame), Err(ProtocolError::InvalidUtf8));
    }

    #[test]
    fn reject_roster_overflow_on_decode() {
        let mut frame = vec![1, msg_type::JOINED, 0, 0, 0, 0, 0, 0];
        frame.push((MAX_ROOM_PEERS + 1) as u8);
        assert_eq!(decode_frame(&frame), Err(ProtocolError::PeerOverflow));
    }

    #[test]
    fn reject_empty_hello_room_code() {
        let frame = vec![1, msg_type::HELLO, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_frame(&frame), Err(ProtocolError::TruncatedPayload));
    }
}
