//! Wire constants and shared value types.
//!
//! Machine contract: English-only contract identifiers; Cyrillic is allowed
//! only inside user-payload fixtures (nicknames) in tests.

/// Protocol version written into byte 0 of every frame header.
pub const PROTOCOL_VERSION: u8 = 1;

/// Fixed header size in bytes: version u8 | msg_type u8 | session_id u16 | seq u16 | ts_ms u16.
pub const HEADER_SIZE: usize = 8;

/// Room code length in characters (bytes, ASCII).
pub const ROOM_CODE_LEN: usize = 6;

/// Maximum nickname length in bytes (UTF-8).
pub const NICK_MAX_LEN: usize = 24;

/// Maximum peers per room.
pub const MAX_ROOM_PEERS: usize = 16;

/// Maximum monitor rects per LAYOUT frame (caps UDP payload at 65 bytes).
pub const MAX_LAYOUT_MONITORS: usize = 8;

/// Maximum opaque payload bytes inside an ACTIVITY frame (keeps UDP datagrams small).
pub const MAX_ACTIVITY_DATA_LEN: usize = 64;

/// Message type tags (MASTER_PLAN section 3).
pub mod msg_type {
    /// Client -> server: join room.
    pub const HELLO: u8 = 0x01;
    /// Client -> server: cursor position (unreliable, last-wins).
    pub const POS: u8 = 0x02;
    /// Client -> server: heartbeat (also NAT keepalive).
    pub const HB: u8 = 0x03;
    /// Client -> server: awake/asleep state.
    pub const AFK: u8 = 0x04;
    /// Client -> server: ping-wave epicenter.
    pub const WAVE: u8 = 0x05;
    /// Client -> server: neon stroke start.
    pub const STROKE_BEGIN: u8 = 0x06;
    /// Client -> server: neon stroke point.
    pub const STROKE_POINT: u8 = 0x07;
    /// Client -> server: neon stroke end.
    pub const STROKE_END: u8 = 0x08;
    /// Client -> server: graceful leave.
    pub const BYE: u8 = 0x09;
    /// Client -> server: knock on the membrane.
    pub const KNOCK: u8 = 0x0A;
    /// Client -> server: room toy event (push / grab / release).
    pub const TOY_EVENT: u8 = 0x0B;
    /// Client -> server: sender monitor layout in spatial coordinates.
    pub const LAYOUT: u8 = 0x0C;
    /// Server -> client: observed external UDP endpoint of a room peer (P2P signaling).
    pub const PEER_ENDPOINT: u8 = 0x0D;
    /// Client -> server -> client: optional local/LAN UDP candidate (AEAD-sealed).
    pub const P2P_CANDIDATE: u8 = 0x0E;
    /// Client -> peer (direct or relayed): authenticated RTT + hole-punch probe.
    pub const PING: u8 = 0x0F;
    /// Server -> client: room roster snapshot.
    pub const JOINED: u8 = 0x10;
    /// Server -> client: peer joined.
    pub const PEER_JOIN: u8 = 0x11;
    /// Server -> client: peer left.
    pub const PEER_LEAVE: u8 = 0x12;
    /// Server -> client: join refused.
    pub const REFUSED: u8 = 0x13;
    /// Peer -> client (direct or relayed): authenticated RTT + hole-punch reply.
    pub const PONG: u8 = 0x14;
    /// Client -> server -> client: room activity lifecycle & state (AEAD-sealed).
    pub const ACTIVITY: u8 = 0x15;
}

/// POS `buttons` bitmask.
pub const BUTTON_LEFT: u8 = 1 << 0;
pub const BUTTON_RIGHT: u8 = 1 << 1;
pub const BUTTON_MIDDLE: u8 = 1 << 2;

/// POS `flags` bitmask.
pub const FLAG_BOOP: u8 = 1 << 0;
pub const FLAG_SHOOK: u8 = 1 << 1;
/// Sender is in an active game window (shows compact gamepad badge).
pub const FLAG_IN_GAME: u8 = 1 << 2;
/// Sender's cursor is captured/hidden by the game (parks cursor in corner).
pub const FLAG_GAME_CAPTURED: u8 = 1 << 3;

/// TOY_EVENT `kind` values.
pub const TOY_KIND_PUSH: u8 = 0;
pub const TOY_KIND_GRAB: u8 = 1;
pub const TOY_KIND_RELEASE: u8 = 2;
/// Authoritative toy state snapshot (spatial position + velocity).
pub const TOY_KIND_STATE: u8 = 3;

/// TOY_EVENT `toy` ids.
pub const TOY_BALL: u8 = 0;

/// ACTIVITY `kind` ids (shared room mini-games).
pub const ACTIVITY_PING_PONG: u8 = 1;
pub const ACTIVITY_BILLIARDS: u8 = 2;

/// ACTIVITY `op` values (unified lifecycle + per-activity payloads).
pub const ACT_PROPOSE: u8 = 1;
pub const ACT_JOIN: u8 = 2;
pub const ACT_CANCEL: u8 = 3;
pub const ACT_STATE: u8 = 4;
pub const ACT_INPUT: u8 = 5;

/// TOY_EVENT push impulse scale: wire `ix`/`iy` i8 components are velocity
/// px/s divided by this scale; the receiver multiplies back.
pub const TOY_IMPULSE_SCALE: i32 = 16;

/// AFK `state` values.
pub const AFK_AWAKE: u8 = 0;
pub const AFK_ASLEEP: u8 = 1;

/// REFUSED `reason` values.
pub const REFUSED_BAD_ROOM: u8 = 1;
pub const REFUSED_VERSION: u8 = 2;
pub const REFUSED_NICK_TAKEN: u8 = 3;
pub const REFUSED_ROOM_FULL: u8 = 4;

/// A peer entry in the room roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub session: u16,
    pub nick: String,
}

/// One monitor rectangle in signed fixed-point spatial coordinates
/// (scale 2048 = 1.0 sender primary height, origin at sender primary top-left).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpatialRect {
    pub left: i16,
    pub top: i16,
    pub right: i16,
    pub bottom: i16,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_type_tags_match_master_plan() {
        assert_eq!(msg_type::HELLO, 0x01);
        assert_eq!(msg_type::POS, 0x02);
        assert_eq!(msg_type::HB, 0x03);
        assert_eq!(msg_type::AFK, 0x04);
        assert_eq!(msg_type::WAVE, 0x05);
        assert_eq!(msg_type::STROKE_BEGIN, 0x06);
        assert_eq!(msg_type::STROKE_POINT, 0x07);
        assert_eq!(msg_type::STROKE_END, 0x08);
        assert_eq!(msg_type::BYE, 0x09);
        assert_eq!(msg_type::KNOCK, 0x0A);
        assert_eq!(msg_type::TOY_EVENT, 0x0B);
        assert_eq!(msg_type::LAYOUT, 0x0C);
        assert_eq!(msg_type::PEER_ENDPOINT, 0x0D);
        assert_eq!(msg_type::P2P_CANDIDATE, 0x0E);
        assert_eq!(msg_type::PING, 0x0F);
        assert_eq!(msg_type::JOINED, 0x10);
        assert_eq!(msg_type::PEER_JOIN, 0x11);
        assert_eq!(msg_type::PEER_LEAVE, 0x12);
        assert_eq!(msg_type::REFUSED, 0x13);
        assert_eq!(msg_type::PONG, 0x14);
        assert_eq!(msg_type::ACTIVITY, 0x15);
    }

    #[test]
    fn header_layout_is_eight_bytes() {
        assert_eq!(HEADER_SIZE, 8);
    }
}
