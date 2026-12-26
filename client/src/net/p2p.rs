//! Pure P2P direct-UDP routing, hole-punching, and active-path probe loss state
//! machine (todos 004 + 005).
//!
//! Zero WinAPI, zero sockets: tracks per-peer candidate endpoints, active
//! direct routes, hole-punch / keepalive / RTT probe scheduling, active-path
//! probe loss %, and seamless relay fallback. Unit-tested deterministically.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;

/// Maximum candidate endpoints remembered per peer (external + LAN).
const MAX_CANDIDATES_PER_PEER: usize = 4;
/// Direct P2P liveness timeout (ms): if no authenticated direct packet arrives
/// within this window, seamlessly fall back to relay.
pub const DIRECT_TIMEOUT_MS: u64 = 3_500;
/// Fast initial hole-punch burst duration (ms) after learning a peer/candidate.
const PUNCH_BURST_WINDOW_MS: u64 = 10_000;
/// Fast hole-punch probe interval (ms) during the initial burst.
const PUNCH_FAST_INTERVAL_MS: u64 = 500;
/// Slow hole-punch retry interval (ms) after the initial burst (symmetric NAT).
const PUNCH_SLOW_INTERVAL_MS: u64 = 5_000;
/// Direct P2P keepalive + RTT probe interval (ms) while direct path is healthy.
const DIRECT_KEEPALIVE_MS: u64 = 1_000;
/// Relay RTT probe interval (ms) while a peer is routed through the relay.
const RELAY_PING_INTERVAL_MS: u64 = 2_000;
/// Timeout (ms) after which an unanswered active-path probe counts as lost.
pub const PING_LOSS_TIMEOUT_MS: u64 = 1_500;
/// Rolling outcome window size for active-path probe loss %.
const LOSS_WINDOW_PROBES: usize = 20;

/// Active direct path to a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirectLink {
    addr: SocketAddr,
    last_rx_ms: u64,
}

#[derive(Debug, Clone)]
struct PeerLink {
    candidates: Vec<SocketAddr>,
    direct: Option<DirectLink>,
    first_seen_ms: u64,
    last_probe_ms: u64,
    last_relay_ping_ms: u64,
    /// Rolling active-path probe outcomes (`true` = PONG received, `false` = lost).
    /// Hole-punch probes to untested candidates are excluded so NAT probing
    /// never inflates reported packet loss.
    probe_outcomes: VecDeque<bool>,
}

impl PeerLink {
    fn new(now_ms: u64) -> Self {
        Self {
            candidates: Vec::new(),
            direct: None,
            first_seen_ms: now_ms,
            last_probe_ms: 0,
            last_relay_ping_ms: 0,
            probe_outcomes: VecDeque::with_capacity(LOSS_WINDOW_PROBES),
        }
    }

    fn record_outcome(&mut self, received: bool) -> f32 {
        if self.probe_outcomes.len() >= LOSS_WINDOW_PROBES {
            self.probe_outcomes.pop_front();
        }
        self.probe_outcomes.push_back(received);
        self.loss_pct()
    }

    fn loss_pct(&self) -> f32 {
        if self.probe_outcomes.is_empty() {
            return 0.0;
        }
        let lost = self.probe_outcomes.iter().filter(|&&ok| !ok).count();
        (lost as f32 * 100.0) / self.probe_outcomes.len() as f32
    }
}

#[derive(Debug, Clone, Copy)]
struct InflightPing {
    target_session: u16,
    sent_ms: u64,
    direct: bool,
    /// True for active-path keepalive/RTT probes; false for speculative
    /// hole-punch probes to untested candidates.
    tracked_for_loss: bool,
}

/// Probe packet scheduled by [`P2pRouter::poll_probes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeAction {
    /// Send authenticated `PING (direct=1)` directly to `addr`.
    Direct {
        target_session: u16,
        addr: SocketAddr,
        ping_id: u32,
    },
    /// Send authenticated `PING (direct=0)` through the relay to measure Relay RTT.
    Relay { target_session: u16, ping_id: u32 },
}

/// Link-state change emitted by [`P2pRouter::poll_probes`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinkUpdate {
    pub session: u16,
    pub direct: bool,
    pub loss_pct: f32,
}

/// Result of matching an incoming `PONG` against an in-flight probe.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PongSample {
    pub session: u16,
    pub rtt_ms: u32,
    pub direct: bool,
    pub loss_pct: f32,
}

/// Pure guard: when `relay_only` is enabled, packets from non-relay sources
/// must be dropped before decoding or echoing `PONG` (todo 005).
pub fn accept_packet_source(from_relay: bool, relay_only: bool) -> bool {
    from_relay || !relay_only
}

/// Pure per-peer P2P router with automatic relay fallback and active-path
/// probe loss tracking.
#[derive(Debug, Default)]
pub struct P2pRouter {
    relay_only: bool,
    peers: HashMap<u16, PeerLink>,
    inflight: HashMap<u32, InflightPing>,
    next_ping_id: u32,
}

impl P2pRouter {
    pub fn new(relay_only: bool) -> Self {
        Self {
            relay_only,
            peers: HashMap::new(),
            inflight: HashMap::new(),
            next_ping_id: 1,
        }
    }

    pub fn relay_only(&self) -> bool {
        self.relay_only
    }

    /// Toggle relay-only mode.
    /// - Enabling drops all active direct routes and returns the affected
    ///   sessions so the UI immediately reflects `Relay`.
    /// - Disabling re-arms fast hole-punching from `now_ms`.
    pub fn set_relay_only(&mut self, relay_only: bool, now_ms: u64) -> Vec<u16> {
        self.relay_only = relay_only;
        let mut dropped = Vec::new();
        if relay_only {
            for (&session, peer) in &mut self.peers {
                if peer.direct.take().is_some() {
                    peer.probe_outcomes.clear();
                    dropped.push(session);
                }
            }
            self.inflight.retain(|_, p| !p.direct);
        } else {
            for peer in self.peers.values_mut() {
                peer.first_seen_ms = now_ms;
                peer.last_probe_ms = 0;
            }
        }
        dropped.sort_unstable();
        dropped
    }

    /// Clear all peer routes and in-flight pings (on JOINED / reconnect).
    pub fn reset(&mut self) {
        self.peers.clear();
        self.inflight.clear();
    }

    /// Register a room peer (or reset stale state if session id was reused).
    pub fn add_peer(&mut self, session: u16, now_ms: u64) {
        self.peers.insert(session, PeerLink::new(now_ms));
    }

    /// Remove a departed peer.
    pub fn remove_peer(&mut self, session: u16) {
        self.peers.remove(&session);
        self.inflight.retain(|_, p| p.target_session != session);
    }

    /// Add a candidate UDP endpoint (external observed or LAN) for `session`.
    pub fn add_candidate(&mut self, session: u16, addr: SocketAddr, now_ms: u64) {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            return;
        }
        let link = self
            .peers
            .entry(session)
            .or_insert_with(|| PeerLink::new(now_ms));
        if !link.candidates.contains(&addr) && link.candidates.len() < MAX_CANDIDATES_PER_PEER {
            link.candidates.push(addr);
            link.first_seen_ms = now_ms;
            link.last_probe_ms = 0;
        }
    }

    /// Record an AEAD-authenticated packet received directly from `src_addr`.
    /// Promotes or refreshes the peer's direct route unless `relay_only`.
    pub fn on_direct_packet(&mut self, session: u16, src_addr: SocketAddr, now_ms: u64) {
        if self.relay_only || src_addr.port() == 0 || src_addr.ip().is_unspecified() {
            return;
        }
        let link = self
            .peers
            .entry(session)
            .or_insert_with(|| PeerLink::new(now_ms));
        if !link.candidates.contains(&src_addr) && link.candidates.len() < MAX_CANDIDATES_PER_PEER {
            link.candidates.push(src_addr);
        }
        if link.direct.is_none() {
            // Switching Relay -> Direct: start fresh loss window for direct path.
            link.probe_outcomes.clear();
        }
        link.direct = Some(DirectLink {
            addr: src_addr,
            last_rx_ms: now_ms,
        });
    }

    /// Match an incoming `PONG` against our in-flight probes and return RTT + loss %.
    pub fn on_pong(
        &mut self,
        from_session: u16,
        ping_id: u32,
        direct: bool,
        src_addr: Option<SocketAddr>,
        now_ms: u64,
    ) -> Option<PongSample> {
        if direct {
            if let Some(addr) = src_addr {
                self.on_direct_packet(from_session, addr, now_ms);
            }
        }
        let ping = self.inflight.remove(&ping_id)?;
        if ping.target_session != from_session {
            return None;
        }
        let rtt_ms = now_ms.saturating_sub(ping.sent_ms).min(u32::MAX as u64) as u32;
        let is_direct = direct && ping.direct && !self.relay_only;
        let loss_pct = self
            .peers
            .get_mut(&from_session)
            .map(|peer| {
                if ping.tracked_for_loss || is_direct {
                    peer.record_outcome(true)
                } else {
                    peer.loss_pct()
                }
            })
            .unwrap_or(0.0);
        Some(PongSample {
            session: from_session,
            rtt_ms,
            direct: is_direct,
            loss_pct,
        })
    }

    /// True if `session` currently has a healthy direct P2P route.
    pub fn is_direct(&self, session: u16) -> bool {
        !self.relay_only && self.peers.get(&session).is_some_and(|p| p.direct.is_some())
    }

    /// Outgoing routing decision for a sealed member frame:
    /// returns `(direct_addrs, send_to_relay)`.
    pub fn route_targets(&self) -> (Vec<SocketAddr>, bool) {
        if self.relay_only || self.peers.is_empty() {
            return (Vec::new(), true);
        }
        let mut direct_addrs = Vec::with_capacity(self.peers.len());
        let mut any_relay = false;
        for link in self.peers.values() {
            if let Some(d) = link.direct {
                direct_addrs.push(d.addr);
            } else {
                any_relay = true;
            }
        }
        (direct_addrs, any_relay)
    }

    /// Expire timed-out direct links and unanswered active-path probes, and
    /// schedule hole-punch / keepalive / RTT probes.
    pub fn poll_probes(&mut self, now_ms: u64) -> (Vec<ProbeAction>, Vec<LinkUpdate>) {
        let mut updates: HashMap<u16, LinkUpdate> = HashMap::new();

        // Expire unanswered in-flight pings; record loss for active-path probes.
        let expired: Vec<u32> = self
            .inflight
            .iter()
            .filter_map(|(&id, p)| {
                (now_ms.saturating_sub(p.sent_ms) >= PING_LOSS_TIMEOUT_MS).then_some(id)
            })
            .collect();
        for id in expired {
            if let Some(ping) = self.inflight.remove(&id) {
                if ping.tracked_for_loss {
                    if let Some(peer) = self.peers.get_mut(&ping.target_session) {
                        let loss_pct = peer.record_outcome(false);
                        let direct = !self.relay_only && peer.direct.is_some();
                        updates.insert(
                            ping.target_session,
                            LinkUpdate {
                                session: ping.target_session,
                                direct,
                                loss_pct,
                            },
                        );
                    }
                }
            }
        }

        let mut actions = Vec::new();
        let relay_only = self.relay_only;

        let mut sessions: Vec<u16> = self.peers.keys().copied().collect();
        sessions.sort_unstable();

        for session in sessions {
            let Some(link) = self.peers.get_mut(&session) else {
                continue;
            };
            // Timeout check on active direct route -> seamless relay fallback.
            if let Some(d) = link.direct {
                if relay_only || now_ms.saturating_sub(d.last_rx_ms) >= DIRECT_TIMEOUT_MS {
                    link.direct = None;
                    link.probe_outcomes.clear();
                    updates.insert(
                        session,
                        LinkUpdate {
                            session,
                            direct: false,
                            loss_pct: 0.0,
                        },
                    );
                }
            }

            if let Some(d) = link.direct {
                // Active Direct P2P keepalive + RTT + loss probe.
                if link.last_probe_ms == 0
                    || now_ms.saturating_sub(link.last_probe_ms) >= DIRECT_KEEPALIVE_MS
                {
                    let ping_id = self.next_ping_id;
                    self.next_ping_id = self.next_ping_id.wrapping_add(1).max(1);
                    link.last_probe_ms = now_ms;
                    self.inflight.insert(
                        ping_id,
                        InflightPing {
                            target_session: session,
                            sent_ms: now_ms,
                            direct: true,
                            tracked_for_loss: true,
                        },
                    );
                    actions.push(ProbeAction::Direct {
                        target_session: session,
                        addr: d.addr,
                        ping_id,
                    });
                }
            } else {
                // Active Relay RTT + loss probe.
                if link.last_relay_ping_ms == 0
                    || now_ms.saturating_sub(link.last_relay_ping_ms) >= RELAY_PING_INTERVAL_MS
                {
                    let ping_id = self.next_ping_id;
                    self.next_ping_id = self.next_ping_id.wrapping_add(1).max(1);
                    link.last_relay_ping_ms = now_ms;
                    self.inflight.insert(
                        ping_id,
                        InflightPing {
                            target_session: session,
                            sent_ms: now_ms,
                            direct: false,
                            tracked_for_loss: true,
                        },
                    );
                    actions.push(ProbeAction::Relay {
                        target_session: session,
                        ping_id,
                    });
                }
                // Speculative hole-punch probes (NOT counted toward loss %).
                if !relay_only && !link.candidates.is_empty() {
                    let in_burst =
                        now_ms.saturating_sub(link.first_seen_ms) < PUNCH_BURST_WINDOW_MS;
                    let interval = if in_burst {
                        PUNCH_FAST_INTERVAL_MS
                    } else {
                        PUNCH_SLOW_INTERVAL_MS
                    };
                    if link.last_probe_ms == 0
                        || now_ms.saturating_sub(link.last_probe_ms) >= interval
                    {
                        link.last_probe_ms = now_ms;
                        for &addr in &link.candidates {
                            let ping_id = self.next_ping_id;
                            self.next_ping_id = self.next_ping_id.wrapping_add(1).max(1);
                            self.inflight.insert(
                                ping_id,
                                InflightPing {
                                    target_session: session,
                                    sent_ms: now_ms,
                                    direct: true,
                                    tracked_for_loss: false,
                                },
                            );
                            actions.push(ProbeAction::Direct {
                                target_session: session,
                                addr,
                                ping_id,
                            });
                        }
                    }
                }
            }
        }
        let mut update_list: Vec<LinkUpdate> = updates.into_values().collect();
        update_list.sort_unstable_by_key(|u| u.session);
        (actions, update_list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn hole_punch_promotes_to_direct_and_bypasses_relay_when_all_direct() {
        let mut r = P2pRouter::new(false);
        r.add_peer(2, 100);
        r.add_candidate(2, addr("203.0.113.2:5000"), 100);

        assert_eq!(r.route_targets(), (vec![], true));
        let (probes, updates) = r.poll_probes(100);
        assert!(updates.is_empty());
        let direct_probe = probes
            .iter()
            .find_map(|p| match *p {
                ProbeAction::Direct { ping_id, addr, .. } => Some((ping_id, addr)),
                _ => None,
            })
            .expect("scheduled direct probe");

        let sample = r
            .on_pong(2, direct_probe.0, true, Some(direct_probe.1), 122)
            .expect("matched pong");
        assert_eq!(sample.session, 2);
        assert_eq!(sample.rtt_ms, 22);
        assert!(sample.direct);
        assert_eq!(sample.loss_pct, 0.0);
        assert!(r.is_direct(2));
        assert_eq!(r.route_targets(), (vec![addr("203.0.113.2:5000")], false));
    }

    #[test]
    fn direct_timeout_falls_back_seamlessly_to_relay() {
        let mut r = P2pRouter::new(false);
        r.add_peer(2, 100);
        r.on_direct_packet(2, addr("203.0.113.2:5000"), 100);
        assert!(r.is_direct(2));

        let (_, updates) = r.poll_probes(100 + DIRECT_TIMEOUT_MS);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].session, 2);
        assert!(!updates[0].direct);
        assert!(!r.is_direct(2));
        assert_eq!(r.route_targets(), (vec![], true));
    }

    #[test]
    fn relay_only_drops_direct_routes_rejects_direct_sources_and_rearms_punch_on_disable() {
        assert!(accept_packet_source(true, true));
        assert!(!accept_packet_source(false, true));
        assert!(accept_packet_source(false, false));

        let mut r = P2pRouter::new(false);
        r.add_peer(2, 100);
        r.add_candidate(2, addr("203.0.113.2:5000"), 100);
        r.on_direct_packet(2, addr("203.0.113.2:5000"), 100);
        assert!(r.is_direct(2));

        // Enabling relay_only drops direct route and reports affected session.
        let dropped = r.set_relay_only(true, 200);
        assert_eq!(dropped, vec![2]);
        assert!(!r.is_direct(2));
        assert_eq!(r.route_targets(), (vec![], true));
        let (probes, _) = r.poll_probes(200);
        assert!(probes
            .iter()
            .all(|p| matches!(p, ProbeAction::Relay { .. })));

        // Disabling relay_only keeps peer on Relay until a new direct PONG arrives,
        // and immediately schedules a fresh hole-punch probe.
        assert!(r.set_relay_only(false, 500).is_empty());
        assert!(!r.is_direct(2));
        let (probes, _) = r.poll_probes(500);
        assert!(probes
            .iter()
            .any(|p| matches!(p, ProbeAction::Direct { .. })));
    }

    #[test]
    fn failed_hole_punch_probes_do_not_inflate_loss_while_active_probe_loss_does() {
        let mut r = P2pRouter::new(false);
        r.add_peer(2, 100);
        r.add_candidate(2, addr("203.0.113.2:5000"), 100);

        // Both a relay ping (tracked) and a hole-punch probe (untracked) are sent.
        let (probes, _) = r.poll_probes(100);
        let relay_id = probes
            .iter()
            .find_map(|p| match *p {
                ProbeAction::Relay { ping_id, .. } => Some(ping_id),
                _ => None,
            })
            .unwrap();
        // Relay PONG arrives, hole-punch probe never answers -> 0% loss!
        let sample = r.on_pong(2, relay_id, false, None, 130).unwrap();
        assert_eq!(sample.loss_pct, 0.0);

        // Advance past hole-punch expiry: still 0% loss (untracked).
        let (_, updates) = r.poll_probes(100 + PING_LOSS_TIMEOUT_MS + 10);
        assert!(updates.is_empty());

        // Next relay ping goes unanswered past PING_LOSS_TIMEOUT_MS -> 50% loss (1 ok, 1 lost).
        let (probes2, _) = r.poll_probes(2200);
        assert!(probes2
            .iter()
            .any(|p| matches!(p, ProbeAction::Relay { .. })));
        let (_, updates2) = r.poll_probes(2200 + PING_LOSS_TIMEOUT_MS);
        assert_eq!(updates2.len(), 1);
        assert!((updates2[0].loss_pct - 50.0).abs() < 0.01);
    }

    #[test]
    fn mixed_room_sends_direct_to_direct_peers_and_relay_for_others() {
        let mut r = P2pRouter::new(false);
        r.add_peer(2, 100);
        r.add_peer(3, 100);
        r.on_direct_packet(2, addr("203.0.113.2:5000"), 100);
        let (direct_addrs, send_relay) = r.route_targets();
        assert_eq!(direct_addrs, vec![addr("203.0.113.2:5000")]);
        assert!(send_relay);
    }

    #[test]
    fn rejects_invalid_candidates_and_mismatched_pong_session() {
        let mut r = P2pRouter::new(false);
        r.add_peer(2, 100);
        r.add_candidate(2, addr("0.0.0.0:5000"), 100);
        r.add_candidate(2, addr("203.0.113.2:0"), 100);
        let (probes, _) = r.poll_probes(100);
        assert!(!probes
            .iter()
            .any(|p| matches!(p, ProbeAction::Direct { .. })));
        let relay_ping_id = probes
            .iter()
            .find_map(|p| match *p {
                ProbeAction::Relay { ping_id, .. } => Some(ping_id),
                _ => None,
            })
            .unwrap();
        assert!(r.on_pong(99, relay_ping_id, false, None, 150).is_none());
    }
}
