//! Pure room-registry logic for the relay: no tokio, no sockets.
//!
//! The caller feeds raw packets plus a monotonic clock; the registry returns
//! [`Action`]s that the I/O layer dispatches. Time is passed in as monotonic
//! milliseconds so every rule is deterministically testable.
//!
//! Wire contract: `PROTOCOL.md` at the workspace root.

use std::collections::HashMap;
use std::net::SocketAddr;

use tonaria_protocol::aead::is_sealed;
use tonaria_protocol::frame::ProtocolError;
use tonaria_protocol::types::{
    msg_type, PeerInfo, MAX_ROOM_PEERS, REFUSED_BAD_ROOM, REFUSED_NICK_TAKEN, REFUSED_ROOM_FULL,
    REFUSED_VERSION, ROOM_CODE_LEN,
};
use tonaria_protocol::{Frame, Header};

use crate::auth::normalize_room_code;

/// A peer silent longer than this (ms) is swept out of its room.
pub const HB_TIMEOUT_MS: u64 = 15_000;
/// POS rate-limit window (ms) and the per-peer POS allowance inside it.
/// Covers 60 Hz active cursor streaming plus immediate brake/turn flushes.
pub const POS_RATE_WINDOW_MS: u64 = 1_000;
pub const POS_RATE_LIMIT: u32 = 120;

/// One room member bound to a source address.
#[derive(Debug, Clone)]
pub struct Peer {
    pub session: u16,
    pub nick: String,
    pub addr: SocketAddr,
    pub last_seen_ms: u64,
    pos_window_start_ms: u64,
    pos_count: u32,
}

/// Members sharing one room code.
#[derive(Debug)]
pub struct Room {
    peers: Vec<Peer>,
    next_session: u16,
    server_seq: u16,
}

impl Room {
    fn new() -> Self {
        Self {
            peers: Vec::new(),
            next_session: 1,
            server_seq: 0,
        }
    }

    /// Lowest free session id (1..=65535, wrapping, skipping in-use ids;
    /// session 0 is reserved for server-originated frames).
    fn alloc_session(&mut self) -> Option<u16> {
        for _ in 0..=u16::MAX as usize {
            let candidate = self.next_session;
            self.next_session = self.next_session.wrapping_add(1);
            if candidate != 0 && !self.peers.iter().any(|p| p.session == candidate) {
                return Some(candidate);
            }
        }
        None
    }

    /// Next sequence value for server-originated frames.
    fn next_server_seq(&mut self) -> u16 {
        let seq = self.server_seq;
        self.server_seq = self.server_seq.wrapping_add(1);
        seq
    }
}

/// A server-originated frame ready for encode + send.
#[derive(Debug, Clone)]
pub struct ServerFrame {
    /// Recipient member addresses.
    pub to_addrs: Vec<SocketAddr>,
    /// `session_id` header value: the joiner's session for JOINED, 0 otherwise.
    pub header_session: u16,
    /// `seq` header value taken from the per-room server sequence.
    pub seq: u16,
    pub frame: Frame,
}

/// What the I/O layer must do after one packet or one sweep tick.
#[derive(Debug)]
pub enum Action {
    /// Encode and send a server-originated frame to its recipients.
    ServerFrame(ServerFrame),
    /// Forward raw bytes unchanged to every listed recipient.
    RelayRaw {
        recipients: Vec<SocketAddr>,
        bytes: Vec<u8>,
    },
}

/// On-demand registry of rooms.
#[derive(Debug, Default)]
pub struct Registry {
    rooms: HashMap<[u8; ROOM_CODE_LEN], Room>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live rooms (rooms with at least one member).
    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }

    /// Total members across all rooms.
    pub fn peer_count(&self) -> usize {
        self.rooms.values().map(|room| room.peers.len()).sum()
    }

    /// Process one raw packet from `sender_addr` sampled at `now_ms`.
    pub fn handle_packet(
        &mut self,
        sender_addr: SocketAddr,
        raw: &[u8],
        now_ms: u64,
    ) -> Vec<Action> {
        // Header-only routing: member-relay payloads are AEAD-sealed
        // end-to-end and opaque to the relay (PROTOCOL.md "AEAD & room
        // secret"); only control frames (HELLO/HB/BYE) are decoded here.
        let (header, payload) = match Header::decode(raw) {
            Ok(decoded) => decoded,
            Err(ProtocolError::UnsupportedVersion(_)) => {
                return vec![refused_to(sender_addr, REFUSED_VERSION)];
            }
            Err(_) => return Vec::new(),
        };
        match header.msg_type {
            msg_type::HELLO => {
                let Ok(Frame::Hello { room_code, nick }) = Frame::decode(msg_type::HELLO, payload)
                else {
                    return Vec::new();
                };
                self.handle_hello(sender_addr, &room_code, &nick, now_ms)
            }
            msg_type::HB if payload.is_empty() => {
                self.handle_hb(sender_addr, header.session_id, now_ms)
            }
            msg_type::BYE if payload.is_empty() => self.handle_bye(sender_addr, header.session_id),
            tag if is_sealed(tag) => self.handle_relay(sender_addr, header, raw, now_ms),
            // Malformed control frames, unknown tags, and server->client
            // types must never take effect from a client.
            _ => Vec::new(),
        }
    }

    /// Remove peers silent longer than [`HB_TIMEOUT_MS`], fanning out
    /// PEER_LEAVE; empty rooms are dropped.
    pub fn sweep(&mut self, now_ms: u64) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut empty_rooms = Vec::new();

        for (&code, room) in &mut self.rooms {
            let expired: Vec<usize> = room
                .peers
                .iter()
                .enumerate()
                .filter(|(_, peer)| now_ms.saturating_sub(peer.last_seen_ms) > HB_TIMEOUT_MS)
                .map(|(idx, _)| idx)
                .collect();

            for idx in expired.into_iter().rev() {
                let leaving = room.peers.remove(idx);
                if room.peers.is_empty() {
                    continue; // the room dies below; nobody to notify
                }
                let seq = room.next_server_seq();
                let recipients: Vec<SocketAddr> = room.peers.iter().map(|peer| peer.addr).collect();
                actions.push(Action::ServerFrame(ServerFrame {
                    to_addrs: recipients,
                    header_session: 0,
                    seq,
                    frame: Frame::PeerLeave {
                        session: leaving.session,
                    },
                }));
            }

            if room.peers.is_empty() {
                empty_rooms.push(code);
            }
        }

        for code in empty_rooms {
            self.rooms.remove(&code);
        }
        actions
    }

    fn handle_hello(
        &mut self,
        sender_addr: SocketAddr,
        room_code: &[u8; ROOM_CODE_LEN],
        nick: &str,
        now_ms: u64,
    ) -> Vec<Action> {
        // Validate before touching any existing binding: a refused HELLO
        // must never eject a bound member into a roomless state.
        let Some(code) = normalize_room_code(room_code) else {
            return vec![refused_to(sender_addr, REFUSED_BAD_ROOM)];
        };

        // Validate against the target room before any drop: a refused HELLO
        // must never eject a bound member into a roomless state.
        if let Some(room) = self.rooms.get(&code) {
            // Nick collision, ignoring the sender's own nick (the resync
            // path frees it via the drop below).
            if room
                .peers
                .iter()
                .any(|peer| peer.nick == nick && peer.addr != sender_addr)
            {
                return vec![refused_to(sender_addr, REFUSED_NICK_TAKEN)];
            }
            // Capacity: a full room refuses non-members up front; members
            // re-HELLOing their own room free their slot via the drop below.
            let sender_in_room = room.peers.iter().any(|peer| peer.addr == sender_addr);
            if room.peers.len() >= MAX_ROOM_PEERS && !sender_in_room {
                return vec![refused_to(sender_addr, REFUSED_ROOM_FULL)];
            }
        }

        // Re-HELLO from an already-bound address replaces the old member
        // (sleep/resume resync path).
        let mut actions = self.drop_member(sender_addr);

        let room = self.rooms.entry(code).or_insert_with(Room::new);
        let Some(session) = room.alloc_session() else {
            // Unreachable with the 16-peer cap; defensive.
            actions.push(refused_to(sender_addr, REFUSED_ROOM_FULL));
            return actions;
        };

        // JOINED snapshot for the joiner: every other member. The joiner's
        // own session travels in the frame header.
        let existing_endpoints: Vec<(u16, SocketAddr)> = room
            .peers
            .iter()
            .map(|peer| (peer.session, peer.addr))
            .collect();
        let peers: Vec<PeerInfo> = room
            .peers
            .iter()
            .map(|peer| PeerInfo {
                session: peer.session,
                nick: peer.nick.clone(),
            })
            .collect();
        let joined_seq = room.next_server_seq();
        actions.push(Action::ServerFrame(ServerFrame {
            to_addrs: vec![sender_addr],
            header_session: session,
            seq: joined_seq,
            frame: Frame::Joined { peers },
        }));

        // Share observed external UDP endpoints of existing peers with the
        // joiner for P2P hole-punching (todo 005).
        for (peer_session, peer_addr) in existing_endpoints {
            let seq = room.next_server_seq();
            actions.push(Action::ServerFrame(ServerFrame {
                to_addrs: vec![sender_addr],
                header_session: 0,
                seq,
                frame: Frame::PeerEndpoint {
                    session: peer_session,
                    addr: peer_addr,
                },
            }));
        }

        room.peers.push(Peer {
            session,
            nick: nick.to_string(),
            addr: sender_addr,
            last_seen_ms: now_ms,
            pos_window_start_ms: now_ms,
            pos_count: 0,
        });

        // PEER_JOIN + observed external endpoint to the existing members.
        let recipients: Vec<SocketAddr> = room
            .peers
            .iter()
            .map(|peer| peer.addr)
            .filter(|addr| *addr != sender_addr)
            .collect();
        if !recipients.is_empty() {
            let seq = room.next_server_seq();
            actions.push(Action::ServerFrame(ServerFrame {
                to_addrs: recipients.clone(),
                header_session: 0,
                seq,
                frame: Frame::PeerJoin {
                    session,
                    nick: nick.to_string(),
                },
            }));
            let ep_seq = room.next_server_seq();
            actions.push(Action::ServerFrame(ServerFrame {
                to_addrs: recipients,
                header_session: 0,
                seq: ep_seq,
                frame: Frame::PeerEndpoint {
                    session,
                    addr: sender_addr,
                },
            }));
        }

        actions
    }

    fn handle_hb(
        &mut self,
        sender_addr: SocketAddr,
        header_session: u16,
        now_ms: u64,
    ) -> Vec<Action> {
        let Some((code, idx)) = self.member_index(sender_addr) else {
            return Vec::new();
        };
        let peer = &mut self
            .rooms
            .get_mut(&code)
            .expect("index from registry")
            .peers[idx];
        if peer.session != header_session {
            return Vec::new();
        }
        peer.last_seen_ms = now_ms;
        Vec::new()
    }

    fn handle_relay(
        &mut self,
        sender_addr: SocketAddr,
        header: Header,
        raw: &[u8],
        now_ms: u64,
    ) -> Vec<Action> {
        let Some((code, idx)) = self.member_index(sender_addr) else {
            return Vec::new(); // unbound source: drop
        };
        let room = self.rooms.get_mut(&code).expect("index from registry");
        let peer = &mut room.peers[idx];
        if peer.session != header.session_id {
            return Vec::new(); // forged or stale session id: drop
        }
        peer.last_seen_ms = now_ms;

        if header.msg_type == msg_type::POS {
            if now_ms.saturating_sub(peer.pos_window_start_ms) >= POS_RATE_WINDOW_MS {
                peer.pos_window_start_ms = now_ms;
                peer.pos_count = 0;
            }
            peer.pos_count += 1;
            if peer.pos_count > POS_RATE_LIMIT {
                return Vec::new();
            }
        }

        let recipients: Vec<SocketAddr> = room
            .peers
            .iter()
            .map(|member| member.addr)
            .filter(|addr| *addr != sender_addr)
            .collect();
        if recipients.is_empty() {
            return Vec::new();
        }
        vec![Action::RelayRaw {
            recipients,
            bytes: raw.to_vec(),
        }]
    }

    fn handle_bye(&mut self, sender_addr: SocketAddr, header_session: u16) -> Vec<Action> {
        let Some((code, idx)) = self.member_index(sender_addr) else {
            return Vec::new();
        };
        if self.rooms[&code].peers[idx].session != header_session {
            return Vec::new();
        }
        self.drop_member(sender_addr)
    }

    /// Remove the member bound to `addr` (if any), fanning out PEER_LEAVE.
    fn drop_member(&mut self, addr: SocketAddr) -> Vec<Action> {
        let Some((code, idx)) = self.member_index(addr) else {
            return Vec::new();
        };
        let room = self.rooms.get_mut(&code).expect("index from registry");
        let leaving = room.peers.remove(idx);
        if room.peers.is_empty() {
            self.rooms.remove(&code);
            return Vec::new();
        }
        let seq = room.next_server_seq();
        let recipients: Vec<SocketAddr> = room.peers.iter().map(|peer| peer.addr).collect();
        vec![Action::ServerFrame(ServerFrame {
            to_addrs: recipients,
            header_session: 0,
            seq,
            frame: Frame::PeerLeave {
                session: leaving.session,
            },
        })]
    }

    fn member_index(&self, addr: SocketAddr) -> Option<([u8; ROOM_CODE_LEN], usize)> {
        for (code, room) in &self.rooms {
            if let Some(idx) = room.peers.iter().position(|peer| peer.addr == addr) {
                return Some((*code, idx));
            }
        }
        None
    }
}

fn refused_to(addr: SocketAddr, reason: u8) -> Action {
    Action::ServerFrame(ServerFrame {
        to_addrs: vec![addr],
        header_session: 0,
        seq: 0,
        frame: Frame::Refused { reason },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonaria_protocol::encode_frame;

    const ADDR_ALICE: &str = "10.0.0.1:5000";
    const ADDR_BOB: &str = "10.0.0.2:5001";

    fn addr(value: &str) -> SocketAddr {
        value.parse().expect("test address")
    }

    fn hello_raw(code: &[u8; ROOM_CODE_LEN], nick: &str) -> Vec<u8> {
        encode_frame(
            &Frame::Hello {
                room_code: *code,
                nick: nick.to_string(),
            },
            0,
            0,
            0,
        )
        .expect("hello encodes")
    }

    fn hello(code: &str, nick: &str) -> Vec<u8> {
        let mut raw = [0u8; ROOM_CODE_LEN];
        raw.copy_from_slice(code.as_bytes());
        hello_raw(&raw, nick)
    }

    fn pos_raw(session: u16, seq: u16) -> Vec<u8> {
        encode_frame(
            &Frame::Pos {
                monitor_idx: 0,
                x: 1000,
                y: 2000,
                buttons: 0,
                flags: 0,
                rel_x: 0,
                rel_y: 0,
            },
            session,
            seq,
            0,
        )
        .expect("pos encodes")
    }

    fn hb_raw(session: u16) -> Vec<u8> {
        encode_frame(&Frame::Hb, session, 0, 0).expect("hb encodes")
    }

    fn bye_raw(session: u16) -> Vec<u8> {
        encode_frame(&Frame::Bye, session, 0, 0).expect("bye encodes")
    }

    fn expect_server_frame(action: &Action) -> &ServerFrame {
        match action {
            Action::ServerFrame(frame) => frame,
            other => panic!("expected ServerFrame, got {other:?}"),
        }
    }

    #[test]
    fn hello_joins_and_announces() {
        let mut registry = Registry::new();

        let first = registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 100);
        assert_eq!(first.len(), 1);
        let joined = expect_server_frame(&first[0]);
        assert_eq!(joined.to_addrs, vec![addr(ADDR_ALICE)]);
        assert_eq!(joined.header_session, 1);
        assert!(matches!(&joined.frame, Frame::Joined { peers } if peers.is_empty()));

        let second = registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 200);
        assert_eq!(second.len(), 4);
        let bob_joined = expect_server_frame(&second[0]);
        assert_eq!(bob_joined.to_addrs, vec![addr(ADDR_BOB)]);
        assert_eq!(bob_joined.header_session, 2);
        match &bob_joined.frame {
            Frame::Joined { peers } => {
                assert_eq!(
                    peers,
                    &vec![PeerInfo {
                        session: 1,
                        nick: "alice".to_string()
                    }]
                );
            }
            other => panic!("expected JOINED, got {other:?}"),
        }
        let bob_gets_alice_ep = expect_server_frame(&second[1]);
        assert_eq!(bob_gets_alice_ep.to_addrs, vec![addr(ADDR_BOB)]);
        assert_eq!(
            bob_gets_alice_ep.frame,
            Frame::PeerEndpoint {
                session: 1,
                addr: addr(ADDR_ALICE),
            }
        );
        let alice_notified = expect_server_frame(&second[2]);
        assert_eq!(alice_notified.to_addrs, vec![addr(ADDR_ALICE)]);
        assert!(matches!(
            &alice_notified.frame,
            Frame::PeerJoin { session: 2, nick } if nick == "bob"
        ));
        let alice_gets_bob_ep = expect_server_frame(&second[3]);
        assert_eq!(alice_gets_bob_ep.to_addrs, vec![addr(ADDR_ALICE)]);
        assert_eq!(
            alice_gets_bob_ep.frame,
            Frame::PeerEndpoint {
                session: 2,
                addr: addr(ADDR_BOB),
            }
        );
        assert_eq!(registry.room_count(), 1);
        assert_eq!(registry.peer_count(), 2);
    }

    #[test]
    fn room_codes_are_case_insensitive() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("abcdef", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);
        assert_eq!(registry.room_count(), 1);
        assert_eq!(registry.peer_count(), 2);
    }

    #[test]
    fn bad_room_code_is_refused_and_creates_no_room() {
        let mut registry = Registry::new();
        let actions = registry.handle_packet(addr(ADDR_ALICE), &hello("AB@DEF", "alice"), 0);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_BAD_ROOM
            }
        ));
        assert_eq!(registry.room_count(), 0);
    }

    #[test]
    fn taken_nick_is_refused() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        let actions = registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "alice"), 0);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_NICK_TAKEN
            }
        ));
        assert_eq!(registry.peer_count(), 1);
    }

    #[test]
    fn room_full_is_refused() {
        let mut registry = Registry::new();
        for i in 0..MAX_ROOM_PEERS {
            registry.handle_packet(
                addr(&format!("10.0.1.{i}:5000")),
                &hello("ABCDEF", &format!("p{i}")),
                i as u64,
            );
        }
        assert_eq!(registry.peer_count(), MAX_ROOM_PEERS);

        let actions = registry.handle_packet(addr("10.0.1.99:5000"), &hello("ABCDEF", "extra"), 0);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_ROOM_FULL
            }
        ));
        assert_eq!(registry.peer_count(), MAX_ROOM_PEERS);
    }

    #[test]
    fn relay_reaches_others_unchanged_and_forgeries_drop() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        let packet = pos_raw(1, 7); // alice's session
        let actions = registry.handle_packet(addr(ADDR_ALICE), &packet, 10);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::RelayRaw { recipients, bytes } => {
                assert_eq!(recipients, &vec![addr(ADDR_BOB)]);
                assert_eq!(bytes, &packet);
            }
            other => panic!("expected RelayRaw, got {other:?}"),
        }

        // Bob relays back to alice.
        let back = pos_raw(2, 3);
        let actions = registry.handle_packet(addr(ADDR_BOB), &back, 20);
        assert!(matches!(
            &actions[0],
            Action::RelayRaw { recipients, .. } if recipients == &vec![addr(ADDR_ALICE)]
        ));

        // Forged session id (bob's) from alice's address: drop.
        let forged = pos_raw(2, 8);
        assert!(registry
            .handle_packet(addr(ADDR_ALICE), &forged, 30)
            .is_empty());

        // Unknown sender address: drop.
        assert!(registry
            .handle_packet(addr("10.0.0.9:6000"), &packet, 40)
            .is_empty());
    }

    #[test]
    fn pos_rate_limit_drops_excess_and_rolls_over() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        let mut relayed = 0;
        for seq in 0..(POS_RATE_LIMIT + 5) {
            if !registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(1, seq as u16), 100)
                .is_empty()
            {
                relayed += 1;
            }
        }
        assert_eq!(relayed, POS_RATE_LIMIT as usize);

        // After the window rolls over, POS flows again.
        assert_eq!(
            registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(1, 99), 100 + POS_RATE_WINDOW_MS)
                .len(),
            1
        );
    }

    #[test]
    fn sweep_removes_stale_peers_and_empty_rooms() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        // Nobody is stale yet.
        assert!(registry.sweep(HB_TIMEOUT_MS).is_empty());

        // Alice keeps heartbeating; bob goes silent.
        registry.handle_packet(addr(ADDR_ALICE), &hb_raw(1), HB_TIMEOUT_MS);
        let actions = registry.sweep(HB_TIMEOUT_MS + 1);
        assert_eq!(actions.len(), 1);
        let leave = expect_server_frame(&actions[0]);
        assert_eq!(leave.to_addrs, vec![addr(ADDR_ALICE)]);
        assert!(matches!(&leave.frame, Frame::PeerLeave { session: 2 }));
        assert_eq!(registry.peer_count(), 1);

        // When the last peer dies the room disappears without fan-out.
        registry.handle_packet(addr(ADDR_ALICE), &hb_raw(1), HB_TIMEOUT_MS * 3);
        assert!(registry
            .sweep(HB_TIMEOUT_MS * 3 + HB_TIMEOUT_MS + 1)
            .is_empty());
        assert_eq!(registry.room_count(), 0);
    }

    #[test]
    fn bye_removes_peer_and_fans_out() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        let actions = registry.handle_packet(addr(ADDR_ALICE), &bye_raw(1), 500);
        assert_eq!(actions.len(), 1);
        let leave = expect_server_frame(&actions[0]);
        assert_eq!(leave.to_addrs, vec![addr(ADDR_BOB)]);
        assert!(matches!(&leave.frame, Frame::PeerLeave { session: 1 }));
        assert_eq!(registry.peer_count(), 1);

        // Forged-session BYE is dropped.
        assert!(registry
            .handle_packet(addr(ADDR_BOB), &bye_raw(9), 600)
            .is_empty());
        assert_eq!(registry.peer_count(), 1);
    }

    #[test]
    fn rehello_replaces_bound_member() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        // Alice re-HELLOs (resync): old member replaced, sessions reissued.
        let actions = registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 1000);
        assert_eq!(actions.len(), 5);
        let leave = expect_server_frame(&actions[0]);
        assert_eq!(leave.to_addrs, vec![addr(ADDR_BOB)]);
        assert!(matches!(&leave.frame, Frame::PeerLeave { session: 1 }));
        let joined = expect_server_frame(&actions[1]);
        assert_eq!(joined.to_addrs, vec![addr(ADDR_ALICE)]);
        assert_eq!(joined.header_session, 3);
        let alice_gets_bob_ep = expect_server_frame(&actions[2]);
        assert_eq!(alice_gets_bob_ep.to_addrs, vec![addr(ADDR_ALICE)]);
        assert_eq!(
            alice_gets_bob_ep.frame,
            Frame::PeerEndpoint {
                session: 2,
                addr: addr(ADDR_BOB),
            }
        );
        let join = expect_server_frame(&actions[3]);
        assert_eq!(join.to_addrs, vec![addr(ADDR_BOB)]);
        assert!(matches!(
            &join.frame,
            Frame::PeerJoin { session: 3, nick } if nick == "alice"
        ));
        let bob_gets_alice_ep = expect_server_frame(&actions[4]);
        assert_eq!(bob_gets_alice_ep.to_addrs, vec![addr(ADDR_BOB)]);
        assert_eq!(
            bob_gets_alice_ep.frame,
            Frame::PeerEndpoint {
                session: 3,
                addr: addr(ADDR_ALICE),
            }
        );
        assert_eq!(registry.peer_count(), 2);

        // The old session no longer relays from alice's address.
        assert!(registry
            .handle_packet(addr(ADDR_ALICE), &pos_raw(1, 5), 1002)
            .is_empty());
        // The new session works.
        assert_eq!(
            registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(3, 6), 1003)
                .len(),
            1
        );
    }

    #[test]
    fn rehello_invalid_code_keeps_existing_binding() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        // Invalid re-HELLO: refused, but alice keeps her old membership.
        let actions = registry.handle_packet(addr(ADDR_ALICE), &hello("AB@DEF", "alice"), 10);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_BAD_ROOM
            }
        ));
        assert_eq!(registry.peer_count(), 2);

        // The old session still relays.
        assert_eq!(
            registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(1, 5), 20)
                .len(),
            1
        );
    }

    #[test]
    fn rehello_taken_nick_keeps_existing_binding() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        // Alice re-HELLOs as "bob" (taken by another member): refused
        // without ejecting her existing binding.
        let actions = registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "bob"), 10);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_NICK_TAKEN
            }
        ));
        assert_eq!(registry.peer_count(), 2);
        assert_eq!(
            registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(1, 5), 20)
                .len(),
            1
        );
    }

    #[test]
    fn rehello_to_full_other_room_keeps_existing_binding() {
        let mut registry = Registry::new();
        // A full room of 16 peers.
        for i in 0..MAX_ROOM_PEERS {
            registry.handle_packet(
                addr(&format!("10.0.2.{i}:5000")),
                &hello("FULL01", &format!("f{i}")),
                0,
            );
        }
        // Alice and bob in a separate room.
        registry.handle_packet(addr(ADDR_ALICE), &hello("EMP001", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("EMP001", "bob"), 0);

        // Alice re-HELLOs into the full room: refused, binding kept.
        let actions = registry.handle_packet(addr(ADDR_ALICE), &hello("FULL01", "alice2"), 10);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_ROOM_FULL
            }
        ));
        assert_eq!(registry.peer_count(), MAX_ROOM_PEERS + 2);

        // Her old session still relays in EMP001.
        assert_eq!(
            registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(1, 5), 20)
                .len(),
            1
        );
    }

    #[test]
    fn non_pos_relay_types_forward_without_rate_limit() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 0);

        // AFK relays unchanged (same code path as POS, no rate limit).
        let afk = encode_frame(&Frame::Afk { state: 1 }, 1, 3, 0).expect("afk encodes");
        let actions = registry.handle_packet(addr(ADDR_ALICE), &afk, 10);
        assert!(matches!(
            &actions[0],
            Action::RelayRaw { recipients, bytes }
                if recipients == &vec![addr(ADDR_BOB)] && bytes == &afk
        ));

        // WAVE relays too.
        let wave = encode_frame(&Frame::Wave { x: 500, y: 600 }, 1, 4, 0).expect("wave encodes");
        assert_eq!(registry.handle_packet(addr(ADDR_ALICE), &wave, 20).len(), 1);

        // Non-POS traffic does not consume the POS budget: 60 AFK packets
        // all relay, then POS still flows.
        for seq in 0..60u16 {
            let packet = encode_frame(&Frame::Afk { state: 0 }, 1, seq, 0).expect("afk encodes");
            assert_eq!(
                registry.handle_packet(addr(ADDR_ALICE), &packet, 30).len(),
                1,
                "afk seq {seq}"
            );
        }
        assert_eq!(
            registry
                .handle_packet(addr(ADDR_ALICE), &pos_raw(1, 99), 40)
                .len(),
            1
        );
    }

    #[test]
    fn wrong_protocol_version_is_refused() {
        let mut registry = Registry::new();
        let mut raw = hb_raw(0);
        raw[0] = 2;
        let actions = registry.handle_packet(addr(ADDR_ALICE), &raw, 0);
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            expect_server_frame(&actions[0]).frame,
            Frame::Refused {
                reason: REFUSED_VERSION
            }
        ));
    }

    #[test]
    fn malformed_and_server_originated_packets_drop() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);

        // Truncated frame: drop.
        assert!(registry
            .handle_packet(addr(ADDR_ALICE), &[1, 2, 3], 0)
            .is_empty());

        // Unknown message type: drop.
        let mut raw = hb_raw(1);
        raw[1] = 0x7F;
        assert!(registry.handle_packet(addr(ADDR_ALICE), &raw, 0).is_empty());

        // Server->client types sent by a client: drop.
        let forged = encode_frame(&Frame::PeerLeave { session: 9 }, 0, 0, 0).expect("encodes");
        assert!(registry
            .handle_packet(addr(ADDR_ALICE), &forged, 0)
            .is_empty());

        // Heartbeat from an unbound address: drop.
        assert!(registry
            .handle_packet(addr("10.0.0.9:6000"), &hb_raw(1), 0)
            .is_empty());
    }

    #[test]
    fn sealed_member_payloads_relay_without_decoding() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 10);

        // POS header with garbage payload: member payloads are sealed
        // end-to-end (PROTOCOL.md "AEAD & room secret"), so the relay
        // forwards them unchanged without decoding — the receiver opens
        // them; a wrong-secret/tampered packet simply never decrypts.
        let mut raw = pos_raw(1, 7);
        for byte in &mut raw[8..] {
            *byte = 0xAB;
        }
        let actions = registry.handle_packet(addr(ADDR_ALICE), &raw, 20);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::RelayRaw { recipients, bytes } => {
                assert_eq!(recipients, &vec![addr(ADDR_BOB)]);
                assert_eq!(bytes, &raw);
            }
            other => panic!("expected RelayRaw, got {other:?}"),
        }
    }

    #[test]
    fn control_frames_with_trailing_payload_drop() {
        let mut registry = Registry::new();
        registry.handle_packet(addr(ADDR_ALICE), &hello("ABCDEF", "alice"), 0);
        registry.handle_packet(addr(ADDR_BOB), &hello("ABCDEF", "bob"), 10);

        // BYE carries no payload; trailing bytes mark a malformed control
        // frame (kept strict from the pre-AEAD decoder behavior): a valid
        // BYE would fan out PEER_LEAVE, so an empty result proves the drop.
        let mut bye = bye_raw(1);
        bye.push(0xFF);
        assert!(registry
            .handle_packet(addr(ADDR_ALICE), &bye, 20)
            .is_empty());
        assert_eq!(registry.peer_count(), 2);
    }
}
