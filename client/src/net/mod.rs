//! Client networking: UDP transport thread + pure session logic.
//!
//! The net thread owns the socket (HELLO + heartbeat + receive) and delivers
//! [`NetEvent`]s over a channel; the UI thread drains them in [`crate::app`].
//! No WinAPI here (project boundaries); session logic is pure + tested.
//!
//! Wire contract: `PROTOCOL.md` at the workspace root.

pub mod p2p;
mod reconnect;
pub mod session;
mod udp;

pub use udp::NetThread;

use tonaria_protocol::aead::{parse_secret_hex, ROOM_SECRET_LEN};
use tonaria_protocol::types::ROOM_CODE_LEN;
use tonaria_protocol::{PeerInfo, SpatialRect};

/// Event delivered from the net thread to the UI thread.
#[derive(Debug, Clone)]
pub enum NetEvent {
    /// Room roster snapshot (JOINED): the own session id (JOINED header
    /// convention) plus every other member.
    Joined {
        self_session: u16,
        peers: Vec<PeerInfo>,
    },
    /// A peer joined the room.
    PeerJoin { session: u16, nick: String },
    /// A peer left the room.
    PeerLeave { session: u16 },
    /// Peer position: monitor-local normalized coords + signed fixed-point
    /// spatial coords relative to sender primary + wire seq + sender `ts_ms`.
    PeerPos {
        session: u16,
        monitor_idx: u8,
        x: u16,
        y: u16,
        flags: u8,
        rel_x: i16,
        rel_y: i16,
        seq: u16,
        ts_ms: u16,
    },
    /// Peer AFK state change (reliable/duplicate frame; the app dedups by
    /// `(session, seq)` like POS). `asleep` = the peer crossed the idle
    /// threshold; `false` = movement resumed.
    PeerAfk {
        session: u16,
        asleep: bool,
        seq: u16,
    },
    /// Peer membrane knock (reliable/duplicate frame; the app dedups by
    /// `(session, seq)` like AFK). `impulse` = strike strength (0..=255),
    /// `rel_x`/`rel_y` = spatial coords relative to sender primary.
    PeerKnock {
        session: u16,
        monitor_idx: u8,
        x: u16,
        y: u16,
        impulse: u8,
        rel_x: i16,
        rel_y: i16,
        seq: u16,
    },
    /// Peer monitor layout in spatial coordinates (reliable/duplicate frame;
    /// deduped by `(session, seq)`).
    PeerLayout {
        session: u16,
        rects: Vec<SpatialRect>,
        seq: u16,
    },
    /// Peer room-toy event (stage 5 / issue 008). Pushes and state snapshots
    /// are unreliable single sends carrying authoritative spatial `(rel_x,
    /// rel_y, vx, vy)`.
    #[allow(dead_code)]
    PeerToy {
        session: u16,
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
        seq: u16,
    },
    /// Peer link quality update from P2P/Relay probes (todos 004 + 005).
    PeerLink {
        session: u16,
        direct: bool,
        rtt_ms: Option<u32>,
        loss_pct: Option<f32>,
    },
    /// Room activity lifecycle / state / input event (todo 008 + 007).
    PeerActivity {
        session: u16,
        kind: u8,
        op: u8,
        match_id: u16,
        data: Vec<u8>,
        seq: u16,
    },
    /// Join refused (fatal for this session).
    Refused { reason: u8 },
}

/// UI -> net thread commands (best-effort; the server rate-limits POS).
#[derive(Debug, Clone)]
pub enum NetCommand {
    /// Send a POS frame (monitor-local normalized coords + button/flag bits +
    /// signed fixed-point spatial coords relative to sender primary).
    Pos {
        monitor_idx: u8,
        x: u16,
        y: u16,
        buttons: u8,
        flags: u8,
        rel_x: i16,
        rel_y: i16,
    },
    /// Send an AFK state frame (`AFK_AWAKE`/`AFK_ASLEEP`). Reliable member
    /// frame (PROTOCOL.md "Reliability"): the transport seals it once and
    /// re-sends the SAME sealed bytes ~300 ms later (same `seq`).
    Afk { state: u8 },
    /// Send a membrane knock (reliable/duplicate like AFK: sealed once,
    /// re-sent ~300 ms later with the same bytes).
    Knock {
        monitor_idx: u8,
        x: u16,
        y: u16,
        impulse: u8,
        rel_x: i16,
        rel_y: i16,
    },
    /// Send local monitor layout in spatial coordinates (reliable/duplicate).
    Layout { rects: Vec<SpatialRect> },
    /// Send a toy event (push or authoritative state snapshot; unreliable single send).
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
    /// Send a room activity frame (`reliable` = duplicate ~300 ms later).
    Activity {
        kind: u8,
        op: u8,
        match_id: u16,
        data: Vec<u8>,
        reliable: bool,
    },
    /// Sleep/resume resync (PROTOCOL.md "Reliability"): re-send the
    /// original HELLO so the relay replaces the member and reissues the
    /// session; the UI thread has already cleared its receive buffers.
    Resync,
    /// Toggle relay-only mode live (true = disable P2P direct paths, todo 005).
    SetRelayOnly(bool),
}

/// Parsed `--server/--room/--nick/--secret` connection options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetConfig {
    /// Relay address as `host:port` (domain name or IPv4/IPv6 socket address).
    pub server: String,
    pub room: [u8; ROOM_CODE_LEN],
    pub nick: String,
    /// 256-bit room secret from the out-of-band invite (`PROTOCOL.md`
    /// "AEAD & room secret"); never sent on the wire.
    pub room_secret: [u8; ROOM_SECRET_LEN],
    /// Force all traffic through the relay server (disables direct P2P).
    pub relay_only: bool,
}

/// Validate a relay server address (`host:port`, either IP or DNS hostname)
/// without performing network I/O.
pub fn validate_server_addr(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.parse::<std::net::SocketAddr>().is_ok() {
        return Ok(trimmed.to_string());
    }
    let Some((host, port_str)) = trimmed.rsplit_once(':') else {
        return Err("expected host:port".to_string());
    };
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return Err("invalid hostname".to_string());
    }
    let port: u16 = port_str.parse().map_err(|_| "invalid port".to_string())?;
    if port == 0 {
        return Err("port must be non-zero".to_string());
    }
    Ok(trimmed.to_string())
}

/// Parse connection flags; `Ok(None)` when no connection flags are present.
/// All four flags are required together. Machine contract: English only.
pub fn parse_net_args(args: &[String]) -> Result<Option<NetConfig>, String> {
    let mut server: Option<String> = None;
    let mut room_raw: Option<String> = None;
    let mut nick: Option<String> = None;
    let mut secret_raw: Option<String> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--server" => server = Some(iter.next().ok_or("--server requires an address")?.clone()),
            "--room" => room_raw = Some(iter.next().ok_or("--room requires a code")?.clone()),
            "--nick" => nick = Some(iter.next().ok_or("--nick requires a nickname")?.clone()),
            "--secret" => {
                secret_raw = Some(iter.next().ok_or("--secret requires a hex key")?.clone())
            }
            // Internal self-update restart flag (tolerated by CLI parser).
            "--wait-restart" => {}
            // Dev flags (compiled out of release builds; project-boundaries rule 3).
            #[cfg(feature = "dev")]
            "--fake-peers" | "--sandbox" | "--net-debug" => {}
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if server.is_none() && room_raw.is_none() && nick.is_none() && secret_raw.is_none() {
        return Ok(None);
    }
    let (Some(server_str), Some(room_raw), Some(nick), Some(secret_raw)) =
        (server, room_raw, nick, secret_raw)
    else {
        return Err("--server, --room, --nick and --secret must be given together".to_string());
    };

    let server = validate_server_addr(&server_str)
        .map_err(|err| format!("invalid --server address: {err}"))?;

    let room_bytes = room_raw.as_bytes();
    if room_bytes.len() != ROOM_CODE_LEN {
        return Err(format!(
            "--room must be exactly {} characters",
            ROOM_CODE_LEN
        ));
    }
    if !room_bytes.iter().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err("--room must be ASCII alphanumeric".to_string());
    }
    let mut room = [0u8; ROOM_CODE_LEN];
    room.copy_from_slice(room_bytes);

    if nick.is_empty() || nick.len() > 24 {
        return Err("--nick must be 1..=24 bytes".to_string());
    }

    let room_secret =
        parse_secret_hex(&secret_raw).map_err(|err| format!("invalid --secret: {err}"))?;

    Ok(Some(NetConfig {
        server,
        room,
        nick,
        room_secret,
        relay_only: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[&str]) -> Vec<String> {
        pairs.iter().map(|pair| pair.to_string()).collect()
    }

    #[test]
    fn no_flags_means_offline() {
        assert_eq!(parse_net_args(&args(&[])).expect("parse"), None);
        #[cfg(feature = "dev")]
        {
            assert_eq!(
                parse_net_args(&args(&["--fake-peers"])).expect("parse"),
                None
            );
            assert_eq!(
                parse_net_args(&args(&["--net-debug"])).expect("parse"),
                None
            );
        }
        #[cfg(not(feature = "dev"))]
        {
            assert!(parse_net_args(&args(&["--fake-peers"])).is_err());
            assert!(parse_net_args(&args(&["--sandbox"])).is_err());
            assert!(parse_net_args(&args(&["--net-debug"])).is_err());
        }
    }

    #[test]
    fn all_flags_parse() {
        let config = parse_net_args(&args(&[
            "--server",
            "127.0.0.1:9000",
            "--room",
            "ABCDEF",
            "--nick",
            "me",
            "--secret",
            "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff",
        ]))
        .expect("parse")
        .expect("config");
        assert_eq!(config.server.to_string(), "127.0.0.1:9000");
        assert_eq!(config.room, *b"ABCDEF");
        assert_eq!(config.nick, "me");
        assert_eq!(
            config.room_secret,
            [
                0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00, 0xaa, 0xbb,
                0xcc, 0xdd, 0xee, 0xff,
            ]
        );
    }

    #[test]
    fn partial_flags_are_rejected() {
        assert!(parse_net_args(&args(&["--server", "127.0.0.1:9"])).is_err());
        assert!(parse_net_args(&args(&["--room", "ABCDEF"])).is_err());
        assert!(parse_net_args(&args(&["--nick", "me"])).is_err());
        assert!(parse_net_args(&args(&[
            "--secret",
            "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff"
        ]))
        .is_err());
        // Three of the four flags: still rejected.
        assert!(parse_net_args(&args(&[
            "--server",
            "127.0.0.1:9",
            "--room",
            "ABCDEF",
            "--nick",
            "me"
        ]))
        .is_err());
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(parse_net_args(&args(&["--server", "not-an-address"])).is_err());
        assert!(parse_net_args(&args(&[
            "--server",
            "127.0.0.1:9",
            "--room",
            "AB@DEF",
            "--nick",
            "me"
        ]))
        .is_err());
        assert!(parse_net_args(&args(&[
            "--server",
            "127.0.0.1:9",
            "--room",
            "ABCDE",
            "--nick",
            "me"
        ]))
        .is_err());
        assert!(parse_net_args(&args(&[
            "--server",
            "127.0.0.1:9",
            "--room",
            "ABCDEF",
            "--nick",
            ""
        ]))
        .is_err());
        assert!(parse_net_args(&args(&[
            "--server",
            "127.0.0.1:9",
            "--room",
            "ABCDEF",
            "--nick",
            "m",
            "--nope"
        ]))
        .is_err());
    }

    #[test]
    fn secret_format_is_validated() {
        let base = [
            "--server",
            "127.0.0.1:9",
            "--room",
            "ABCDEF",
            "--nick",
            "me",
            "--secret",
        ];
        // Valid: 64 hex chars, mixed case accepted.
        let mut ok: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        ok.push("AbCdEf0123456789".repeat(4)); // 64 chars, mixed case
        assert!(parse_net_args(&ok).is_ok());

        // Wrong length (63 / 65 chars).
        for secret in ["a".repeat(63), "a".repeat(65)] {
            let len = secret.len();
            let mut bad: Vec<String> = base.iter().map(|s| s.to_string()).collect();
            bad.push(secret);
            assert!(parse_net_args(&bad).is_err(), "len {len} must fail");
        }
        // Non-hex character.
        let mut bad: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        bad.push("z12345678901234567890123456789012345678901234567890123456789".to_string());
        assert!(parse_net_args(&bad).is_err());
    }
}
