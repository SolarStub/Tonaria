//! Pure per-peer network statistics tracker and compact HUD formatter (todo 004).
//!
//! Zero WinAPI: tracks rolling received POS rate (Hz), EWMA RTT (ms),
//! active-path probe loss % (from `P2pRouter`, immune to shared-`seq` non-POS
//! frames), and transport route (`P2P` vs `Relay`) per peer session.

use std::collections::{HashMap, VecDeque};

/// Rolling measurement window (ms) for received POS rate (Hz).
const WINDOW_MS: u64 = 2_000;
/// RTT EWMA smoothing factor.
const RTT_EWMA_ALPHA: f32 = 0.25;

#[derive(Debug, Default)]
struct PeerStats {
    direct: bool,
    rtt_ewma_ms: Option<f32>,
    loss_pct: f32,
    rx_times: VecDeque<u64>,
}

impl PeerStats {
    fn prune(&mut self, now_ms: u64) {
        while self
            .rx_times
            .front()
            .is_some_and(|&t| now_ms.saturating_sub(t) > WINDOW_MS)
        {
            self.rx_times.pop_front();
        }
    }

    fn rx_hz(&self) -> f32 {
        self.rx_times.len() as f32 / (WINDOW_MS as f32 / 1000.0)
    }
}

/// Pure per-peer network stats registry.
#[derive(Debug, Default)]
pub struct NetStatsTracker {
    peers: HashMap<u16, PeerStats>,
}

impl NetStatsTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.peers.clear();
    }

    pub fn remove_peer(&mut self, session: u16) {
        self.peers.remove(&session);
    }

    /// Clear active direct flags for all peers (e.g. when `relay_only` is
    /// toggled on, so toggling it back off never displays stale `P2P`).
    pub fn reset_direct_routes(&mut self) {
        for peer in self.peers.values_mut() {
            peer.direct = false;
        }
    }

    /// Latest EWMA RTT (ms) for `session`, if measured.
    pub fn peer_rtt_ms(&self, session: u16) -> Option<u32> {
        self.peers
            .get(&session)?
            .rtt_ewma_ms
            .map(|v| v.round().max(0.0) as u32)
    }

    /// Record an accepted forward-seq `POS` packet for `session` (rate only;
    /// packet loss is measured via active-path `PING`/`PONG` probes so non-POS
    /// frames sharing `FrameSealer`'s `seq` never cause false loss).
    pub fn on_pos(&mut self, session: u16, now_ms: u64) {
        let entry = self.peers.entry(session).or_default();
        entry.rx_times.push_back(now_ms);
        entry.prune(now_ms);
    }

    /// Record a route / RTT / active-path loss sample from `NetEvent::PeerLink`.
    pub fn on_link(
        &mut self,
        session: u16,
        direct: bool,
        rtt_ms: Option<u32>,
        loss_pct: Option<f32>,
    ) {
        let entry = self.peers.entry(session).or_default();
        entry.direct = direct;
        if let Some(rtt) = rtt_ms {
            let sample = rtt as f32;
            entry.rtt_ewma_ms = Some(match entry.rtt_ewma_ms {
                Some(prev) => prev * (1.0 - RTT_EWMA_ALPHA) + sample * RTT_EWMA_ALPHA,
                None => sample,
            });
        }
        if let Some(loss) = loss_pct {
            entry.loss_pct = loss.clamp(0.0, 100.0);
        }
    }

    /// Format Russian HUD lines + RGB colors for the top-left overlay panel.
    /// `peer_meta` supplies `(session, nick, jitter_ms)` for live peers.
    pub fn build_hud_lines(
        &mut self,
        now_ms: u64,
        relay_only: bool,
        peer_meta: &[(u16, &str, f32)],
    ) -> Vec<(String, (f32, f32, f32))> {
        let mut lines = Vec::with_capacity(peer_meta.len() + 2);
        let header = if relay_only {
            "Сеть · Только сервер".to_string()
        } else {
            "Сеть · P2P".to_string()
        };
        lines.push((header, (0.86, 0.90, 1.0)));

        if peer_meta.is_empty() {
            lines.push(("Нет пиров в комнате".to_string(), (0.68, 0.72, 0.80)));
            return lines;
        }

        let mut sorted: Vec<(u16, &str, f32)> = peer_meta.to_vec();
        sorted.sort_unstable_by_key(|&(s, _, _)| s);

        for (session, nick, jitter_ms) in sorted {
            let entry = self.peers.entry(session).or_default();
            entry.prune(now_ms);
            let route = if !relay_only && entry.direct {
                "P2P"
            } else {
                "Relay"
            };
            let rtt_text = match entry.rtt_ewma_ms {
                Some(rtt) => format!("{} мс", rtt.round() as u32),
                None => "—".to_string(),
            };
            let hz = entry.rx_hz().round() as u32;
            let loss = entry.loss_pct;
            let loss_text = if loss < 0.05 {
                "0%".to_string()
            } else {
                format!("{loss:.1}%")
            };
            let jitter_text = if jitter_ms >= 1.0 {
                format!(" · ±{} мс", jitter_ms.round() as u32)
            } else {
                String::new()
            };
            let line =
                format!("{nick} · {rtt_text} · {route} · {hz} Гц · {loss_text}{jitter_text}");
            let degraded = loss >= 3.0 || entry.rtt_ewma_ms.is_some_and(|r| r >= 120.0);
            let color = if degraded {
                (1.0, 0.76, 0.36) // amber warning
            } else if !relay_only && entry.direct {
                (0.55, 0.96, 0.72) // mint green P2P
            } else {
                (0.76, 0.88, 1.0) // soft sky Relay
            };
            lines.push((line, color));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_hz_rtt_ewma_and_probe_loss_without_false_seq_gap_loss() {
        let mut stats = NetStatsTracker::new();
        stats.on_link(1, true, Some(20), Some(0.0));
        stats.on_link(1, true, Some(28), Some(0.0));
        // Interleaved non-POS frames on a 0% loss link must never inflate loss %.
        for i in 0..20 {
            stats.on_pos(1, 1000 + i * 50);
        }
        let lines = stats.build_hud_lines(1950, false, &[(1, "Alice", 2.4)]);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].0.contains("P2P"));
        assert!(lines[1].0.contains("Alice"));
        assert!(lines[1].0.contains("22 мс"));
        assert!(lines[1].0.contains("P2P"));
        assert!(lines[1].0.contains("0%"));
        assert!(lines[1].0.contains("±2 мс"));

        // Active-path probe loss is reported accurately.
        stats.on_link(1, true, None, Some(10.0));
        let lines2 = stats.build_hud_lines(1950, false, &[(1, "Alice", 2.4)]);
        assert!(lines2[1].0.contains("10.0%"));
    }

    #[test]
    fn reset_direct_routes_clears_stale_p2p_after_relay_only_toggle() {
        let mut stats = NetStatsTracker::new();
        stats.on_link(2, true, Some(15), Some(0.0));
        stats.reset_direct_routes();
        let lines = stats.build_hud_lines(1000, false, &[(2, "Bob", 0.0)]);
        assert!(lines[1].0.contains("Relay"));
    }

    #[test]
    fn relay_only_and_empty_room_format_cleanly() {
        let mut stats = NetStatsTracker::new();
        let empty = stats.build_hud_lines(1000, true, &[]);
        assert_eq!(empty.len(), 2);
        assert!(empty[0].0.contains("Только сервер"));
        assert!(empty[1].0.contains("Нет пиров"));
    }

    #[test]
    fn remove_peer_clears_stale_session_stats() {
        let mut stats = NetStatsTracker::new();
        stats.on_link(3, true, Some(15), Some(5.0));
        stats.remove_peer(3);
        let lines = stats.build_hud_lines(2000, false, &[(3, "Bob", 0.0)]);
        assert!(lines[1].0.contains("—"));
        assert!(lines[1].0.contains("Relay"));
        assert!(lines[1].0.contains("0%"));
    }

    #[test]
    fn peer_rtt_ms_tracks_ewma_and_unknown_peers() {
        let mut stats = NetStatsTracker::new();
        assert_eq!(stats.peer_rtt_ms(1), None);
        stats.on_link(2, false, None, Some(0.0));
        assert_eq!(stats.peer_rtt_ms(2), None);
        stats.on_link(1, true, Some(20), Some(0.0));
        stats.on_link(1, true, Some(28), Some(0.0));
        assert_eq!(stats.peer_rtt_ms(1), Some(22));
    }
}
