//! Frame codec: 8-byte header + per-message payload, little-endian.
//!
//! Byte-level spec: `PROTOCOL.md` at the workspace root.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::types::{
    msg_type, PeerInfo, SpatialRect, HEADER_SIZE, MAX_ACTIVITY_DATA_LEN, MAX_LAYOUT_MONITORS,
    MAX_ROOM_PEERS, NICK_MAX_LEN, PROTOCOL_VERSION, ROOM_CODE_LEN,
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
    /// LAYOUT frame has zero monitors, exceeds `MAX_LAYOUT_MONITORS`, or contains a degenerate rect.
    InvalidLayout,
    /// Socket address payload has an unknown address family tag (expected 4 or 6).
    InvalidAddressType(u8),
    /// ACTIVITY payload exceeds `MAX_ACTIVITY_DATA_LEN`.
    ActivityDataTooLong { len: usize },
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
            Self::InvalidLayout => write!(f, "invalid monitor layout payload"),
            Self::InvalidAddressType(t) => write!(f, "invalid socket address type {t}"),
            Self::ActivityDataTooLong { len } => {
                write!(f, "activity data too long: {len} bytes")
            }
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
    /// Knock on the membrane at a normalized point + signed fixed-point
    /// spatial coordinates (`rel_x`, `rel_y`, scale 2048 = 1.0 primary height)
    /// with impulse strength.
    Knock {
        monitor_idx: u8,
        x: u16,
        y: u16,
        impulse: u8,
        rel_x: i16,
        rel_y: i16,
    },
    /// Room toy event (stage 5): push / grab / release / state snapshot of a
    /// shared toy. `(monitor_idx, x, y)` locate the event (normalized inside
    /// the monitor); `ix`/`iy` are push impulse components (`TOY_KIND_PUSH`
    /// only, scaled by `TOY_IMPULSE_SCALE`); `rel_x`/`rel_y` carry spatial
    /// position (`REL_SCALE`) and `vx`/`vy` spatial velocity (`VEL_SCALE`,
    /// 17 B payload LE).
    ToyEvent {
        kind: u8,
        toy: u8,
        monitor_idx: u8,
        x: u16,
        y: u16,
        ix: i8,
        iy: i8,
        rel_x: i16,
        rel_y: i16,
        vx: i16,
        vy: i16,
    },
    /// Sender monitor layout in signed fixed-point spatial coordinates
    /// (1..=`MAX_LAYOUT_MONITORS` non-degenerate rects).
    Layout { rects: Vec<SpatialRect> },
    /// Server -> client: observed external UDP endpoint of a room peer (P2P signaling).
    PeerEndpoint { session: u16, addr: SocketAddr },
    /// Client -> server -> client: optional local/LAN UDP candidate (AEAD-sealed).
    P2pCandidate { addr: SocketAddr },
    /// Authenticated RTT + direct hole-punch probe (`direct`: 1 = P2P, 0 = relay).
    Ping {
        target_session: u16,
        ping_id: u32,
        direct: u8,
    },
    /// Authenticated RTT + direct hole-punch reply (`direct`: 1 = P2P, 0 = relay).
    Pong {
        target_session: u16,
        ping_id: u32,
        direct: u8,
    },
    /// Room activity lifecycle / state / input frame (`kind` = `ACTIVITY_*`,
    /// `op` = `ACT_*`, `match_id`, and up to `MAX_ACTIVITY_DATA_LEN` bytes of
    /// activity-specific payload).
    Activity {
        kind: u8,
        op: u8,
        match_id: u16,
        data: Vec<u8>,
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
            Self::Layout { .. } => msg_type::LAYOUT,
            Self::PeerEndpoint { .. } => msg_type::PEER_ENDPOINT,
            Self::P2pCandidate { .. } => msg_type::P2P_CANDIDATE,
            Self::Ping { .. } => msg_type::PING,
            Self::Pong { .. } => msg_type::PONG,
            Self::Activity { .. } => msg_type::ACTIVITY,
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
                rel_x,
                rel_y,
            } => {
                out.push(*monitor_idx);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.push(*impulse);
                out.extend_from_slice(&rel_x.to_le_bytes());
                out.extend_from_slice(&rel_y.to_le_bytes());
            }
            Self::ToyEvent {
                kind,
                toy,
                monitor_idx,
                x,
                y,
                ix,
                iy,
                rel_x,
                rel_y,
                vx,
                vy,
            } => {
                out.push(*kind);
                out.push(*toy);
                out.push(*monitor_idx);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
                out.push(*ix as u8);
                out.push(*iy as u8);
                out.extend_from_slice(&rel_x.to_le_bytes());
                out.extend_from_slice(&rel_y.to_le_bytes());
                out.extend_from_slice(&vx.to_le_bytes());
                out.extend_from_slice(&vy.to_le_bytes());
            }
            Self::Layout { rects } => {
                if rects.is_empty() || rects.len() > MAX_LAYOUT_MONITORS {
                    return Err(ProtocolError::InvalidLayout);
                }
                for rect in rects {
                    if rect.right <= rect.left || rect.bottom <= rect.top {
                        return Err(ProtocolError::InvalidLayout);
                    }
                }
                out.push(rects.len() as u8);
                for rect in rects {
                    out.extend_from_slice(&rect.left.to_le_bytes());
                    out.extend_from_slice(&rect.top.to_le_bytes());
                    out.extend_from_slice(&rect.right.to_le_bytes());
                    out.extend_from_slice(&rect.bottom.to_le_bytes());
                }
            }
            Self::PeerEndpoint { session, addr } => {
                out.extend_from_slice(&session.to_le_bytes());
                push_socket_addr(out, *addr);
            }
            Self::P2pCandidate { addr } => {
                push_socket_addr(out, *addr);
            }
            Self::Ping {
                target_session,
                ping_id,
                direct,
            }
            | Self::Pong {
                target_session,
                ping_id,
                direct,
            } => {
                out.extend_from_slice(&target_session.to_le_bytes());
                out.extend_from_slice(&ping_id.to_le_bytes());
                out.push(*direct);
            }
            Self::Activity {
                kind,
                op,
                match_id,
                data,
            } => {
                if data.len() > MAX_ACTIVITY_DATA_LEN {
                    return Err(ProtocolError::ActivityDataTooLong { len: data.len() });
                }
                out.push(*kind);
                out.push(*op);
                out.extend_from_slice(&match_id.to_le_bytes());
                out.push(data.len() as u8);
                out.extend_from_slice(data);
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
                    rel_x: reader.i16()?,
                    rel_y: reader.i16()?,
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
                    rel_x: reader.i16()?,
                    rel_y: reader.i16()?,
                    vx: reader.i16()?,
                    vy: reader.i16()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::LAYOUT => {
                let count = reader.u8()? as usize;
                if count == 0 || count > MAX_LAYOUT_MONITORS {
                    return Err(ProtocolError::InvalidLayout);
                }
                let mut rects = Vec::with_capacity(count);
                for _ in 0..count {
                    let rect = SpatialRect {
                        left: reader.i16()?,
                        top: reader.i16()?,
                        right: reader.i16()?,
                        bottom: reader.i16()?,
                    };
                    if rect.right <= rect.left || rect.bottom <= rect.top {
                        return Err(ProtocolError::InvalidLayout);
                    }
                    rects.push(rect);
                }
                reader.finish()?;
                Ok(Self::Layout { rects })
            }
            msg_type::PEER_ENDPOINT => {
                let session = reader.u16()?;
                let addr = read_socket_addr(&mut reader)?;
                reader.finish()?;
                Ok(Self::PeerEndpoint { session, addr })
            }
            msg_type::P2P_CANDIDATE => {
                let addr = read_socket_addr(&mut reader)?;
                reader.finish()?;
                Ok(Self::P2pCandidate { addr })
            }
            msg_type::PING => {
                let frame = Self::Ping {
                    target_session: reader.u16()?,
                    ping_id: reader.u32()?,
                    direct: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::PONG => {
                let frame = Self::Pong {
                    target_session: reader.u16()?,
                    ping_id: reader.u32()?,
                    direct: reader.u8()?,
                };
                reader.finish()?;
                Ok(frame)
            }
            msg_type::ACTIVITY => {
                let kind = reader.u8()?;
                let op = reader.u8()?;
                let match_id = reader.u16()?;
                let len = reader.u8()? as usize;
                if len > MAX_ACTIVITY_DATA_LEN {
                    return Err(ProtocolError::ActivityDataTooLong { len });
                }
                let data = reader.take(len)?.to_vec();
                reader.finish()?;
                Ok(Self::Activity {
                    kind,
                    op,
                    match_id,
                    data,
                })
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

fn push_socket_addr(out: &mut Vec<u8>, addr: SocketAddr) {
    match addr.ip() {
        IpAddr::V4(ip) => {
            out.push(4);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(6);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.extend_from_slice(&addr.port().to_le_bytes());
}

fn read_socket_addr(reader: &mut Reader<'_>) -> Result<SocketAddr, ProtocolError> {
    let ip = match reader.u8()? {
        4 => {
            let b: [u8; 4] = reader.take(4)?.try_into().expect("take(4) returns 4 bytes");
            IpAddr::V4(Ipv4Addr::from(b))
        }
        6 => {
            let b: [u8; 16] = reader
                .take(16)?
                .try_into()
                .expect("take(16) returns 16 bytes");
            IpAddr::V6(Ipv6Addr::from(b))
        }
        other => return Err(ProtocolError::InvalidAddressType(other)),
    };
    let port = reader.u16()?;
    Ok(SocketAddr::new(ip, port))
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

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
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
                rel_x: -1024,
                rel_y: 2048,
            },
            1,
            15,
            16,
        );
        round_trip(
            Frame::Layout {
                rects: vec![
                    SpatialRect {
                        left: 0,
                        top: 0,
                        right: 3641,
                        bottom: 2048,
                    },
                    SpatialRect {
                        left: -3641,
                        top: -512,
                        right: 0,
                        bottom: 1536,
                    },
                ],
            },
            1,
            23,
            24,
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
                rel_x: 1024,
                rel_y: -512,
                vx: 384,
                vy: -256,
            },
            1,
            20,
            21,
        );
        // Impulse and spatial extremes survive the round trip (sign preservation).
        round_trip(
            Frame::ToyEvent {
                kind: crate::types::TOY_KIND_STATE,
                toy: TOY_BALL,
                monitor_idx: 0,
                x: 0,
                y: 0,
                ix: i8::MIN,
                iy: i8::MAX,
                rel_x: i16::MIN,
                rel_y: i16::MAX,
                vx: i16::MIN,
                vy: i16::MAX,
            },
            1,
            21,
            22,
        );
        assert_eq!(TOY_IMPULSE_SCALE, 16);
        round_trip(
            Frame::PeerEndpoint {
                session: 3,
                addr: "203.0.113.7:54321".parse().unwrap(),
            },
            0,
            25,
            26,
        );
        round_trip(
            Frame::P2pCandidate {
                addr: "[2001:db8::1]:40000".parse().unwrap(),
            },
            1,
            26,
            27,
        );
        round_trip(
            Frame::Ping {
                target_session: 2,
                ping_id: 0xDEAD_BEEF,
                direct: 1,
            },
            1,
            27,
            28,
        );
        round_trip(
            Frame::Pong {
                target_session: 1,
                ping_id: 0xDEAD_BEEF,
                direct: 0,
            },
            2,
            28,
            29,
        );
        round_trip(
            Frame::Activity {
                kind: crate::types::ACTIVITY_PING_PONG,
                op: crate::types::ACT_STATE,
                match_id: 42,
                data: vec![1, 2, 3, 4, 5],
            },
            1,
            29,
            30,
        );
        // Oversized activity payload must fail both encode and decode.
        let mut oversized_out = Vec::new();
        assert_eq!(
            Frame::Activity {
                kind: crate::types::ACTIVITY_PING_PONG,
                op: crate::types::ACT_STATE,
                match_id: 1,
                data: vec![0u8; MAX_ACTIVITY_DATA_LEN + 1],
            }
            .encode_payload(&mut oversized_out),
            Err(ProtocolError::ActivityDataTooLong {
                len: MAX_ACTIVITY_DATA_LEN + 1
            })
        );
        assert_eq!(
            Frame::decode(
                msg_type::ACTIVITY,
                &[1, 4, 1, 0, (MAX_ACTIVITY_DATA_LEN + 1) as u8]
            ),
            Err(ProtocolError::ActivityDataTooLong {
                len: MAX_ACTIVITY_DATA_LEN + 1
            })
        );
        // Truncated ACTIVITY fails decode.
        assert_eq!(
            Frame::decode(msg_type::ACTIVITY, &[1, 4, 1, 0, 5, 9, 9]),
            Err(ProtocolError::TruncatedPayload)
        );
        // Trailing byte after ACTIVITY payload fails decode.
        assert_eq!(
            Frame::decode(msg_type::ACTIVITY, &[1, 4, 1, 0, 2, 9, 9, 0xFF]),
            Err(ProtocolError::TrailingBytes(1))
        );
        // Invalid address family tag must fail cleanly.
        assert_eq!(
            Frame::decode(msg_type::P2P_CANDIDATE, &[9, 1, 2, 3, 4, 0, 80]),
            Err(ProtocolError::InvalidAddressType(9))
        );
        // Truncated PING fails decode.
        assert_eq!(
            Frame::decode(msg_type::PING, &[1, 0, 2, 0, 0, 0]),
            Err(ProtocolError::TruncatedPayload)
        );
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

        // TOY_EVENT needs 17 payload bytes; one missing (or legacy 9 B) fails the decode.
        let mut bytes = encode_frame(
            &Frame::ToyEvent {
                kind: TOY_KIND_PUSH,
                toy: TOY_BALL,
                monitor_idx: 0,
                x: 1,
                y: 2,
                ix: 0,
                iy: 0,
                rel_x: 0,
                rel_y: 0,
                vx: 0,
                vy: 0,
            },
            0,
            0,
            0,
        )
        .expect("encode");
        assert_eq!(bytes.len(), HEADER_SIZE + 17);
        bytes.truncate(bytes.len() - 1);
        assert_eq!(decode_frame(&bytes), Err(ProtocolError::TruncatedPayload));
        // Legacy 9-byte TOY_EVENT payload is rejected.
        bytes.truncate(HEADER_SIZE + 9);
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

    #[test]
    fn layout_validation_and_bounds() {
        // Max monitors (8) round-trips cleanly.
        let full: Vec<SpatialRect> = (0..MAX_LAYOUT_MONITORS as i16)
            .map(|i| SpatialRect {
                left: i * 1000,
                top: 0,
                right: (i + 1) * 1000,
                bottom: 2048,
            })
            .collect();
        round_trip(Frame::Layout { rects: full }, 2, 1, 100);

        // Empty layout rejected on encode and decode.
        assert_eq!(
            Frame::Layout { rects: vec![] }.encode_payload(&mut Vec::new()),
            Err(ProtocolError::InvalidLayout)
        );
        let empty_raw = vec![1, msg_type::LAYOUT, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_frame(&empty_raw), Err(ProtocolError::InvalidLayout));

        // Overflow (> MAX_LAYOUT_MONITORS) rejected on encode and decode.
        let overflow = vec![
            SpatialRect {
                left: 0,
                top: 0,
                right: 100,
                bottom: 100,
            };
            MAX_LAYOUT_MONITORS + 1
        ];
        assert_eq!(
            Frame::Layout { rects: overflow }.encode_payload(&mut Vec::new()),
            Err(ProtocolError::InvalidLayout)
        );
        let overflow_raw = vec![
            1,
            msg_type::LAYOUT,
            0,
            0,
            0,
            0,
            0,
            0,
            (MAX_LAYOUT_MONITORS + 1) as u8,
        ];
        assert_eq!(
            decode_frame(&overflow_raw),
            Err(ProtocolError::InvalidLayout)
        );

        // Degenerate rect (right <= left or bottom <= top) rejected on encode and decode.
        let bad_x = SpatialRect {
            left: 100,
            top: 0,
            right: 100,
            bottom: 2048,
        };
        assert_eq!(
            Frame::Layout { rects: vec![bad_x] }.encode_payload(&mut Vec::new()),
            Err(ProtocolError::InvalidLayout)
        );
        let mut bad_y_raw = vec![1, msg_type::LAYOUT, 0, 0, 0, 0, 0, 0, 1];
        bad_y_raw.extend_from_slice(&0i16.to_le_bytes());
        bad_y_raw.extend_from_slice(&500i16.to_le_bytes());
        bad_y_raw.extend_from_slice(&1000i16.to_le_bytes());
        bad_y_raw.extend_from_slice(&400i16.to_le_bytes());
        assert_eq!(decode_frame(&bad_y_raw), Err(ProtocolError::InvalidLayout));

        // Truncated layout and trailing bytes rejected.
        let mut valid = encode_frame(
            &Frame::Layout {
                rects: vec![SpatialRect {
                    left: 0,
                    top: 0,
                    right: 3641,
                    bottom: 2048,
                }],
            },
            1,
            1,
            0,
        )
        .expect("encode");
        assert_eq!(valid.len(), HEADER_SIZE + 9);
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        assert_eq!(
            decode_frame(&trailing),
            Err(ProtocolError::TrailingBytes(1))
        );
        valid.truncate(valid.len() - 1);
        assert_eq!(decode_frame(&valid), Err(ProtocolError::TruncatedPayload));
    }

    #[test]
    fn knock_spatial_payload_size_and_truncation() {
        let mut bytes = encode_frame(
            &Frame::Knock {
                monitor_idx: 0,
                x: 1,
                y: 2,
                impulse: 128,
                rel_x: -2048,
                rel_y: 2048,
            },
            1,
            1,
            0,
        )
        .expect("encode");
        assert_eq!(bytes.len(), HEADER_SIZE + 10);
        let mut trailing = bytes.clone();
        trailing.push(0xAA);
        assert_eq!(
            decode_frame(&trailing),
            Err(ProtocolError::TrailingBytes(1))
        );
        bytes.truncate(bytes.len() - 1);
        assert_eq!(decode_frame(&bytes), Err(ProtocolError::TruncatedPayload));

        // Legacy 6-byte KNOCK payload (missing rel_x/rel_y) is rejected.
        let legacy_knock = vec![1, msg_type::KNOCK, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2, 0, 50];
        assert_eq!(
            decode_frame(&legacy_knock),
            Err(ProtocolError::TruncatedPayload)
        );
    }
}
