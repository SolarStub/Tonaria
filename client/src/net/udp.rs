//! UDP transport thread: HELLO + heartbeat + commands + receive -> events.
//!
//! The socket is connected UDP: only packets from the relay are accepted
//! (extra client-side anti-spoof) and sends need no address. The UI thread
//! pushes [`NetCommand`]s in and drains [`NetEvent`]s out; the thread owns
//! frame sequencing and stamps outgoing frames with the session learned
//! from JOINED (the server binds session -> source address and drops
//! mismatched headers).
//!
//! Transport resilience (issue 006): any recv/send error other than
//! WouldBlock marks the transport dead; the thread then rebinds and
//! re-HELLOs on an exponential backoff schedule (reset on JOINED). A
//! REFUSED reply with a transient reason (nick taken / room full) is
//! retried the same way — a re-HELLO from a NEW source address collides
//! with the client's own old binding until the server sweeps it (~20 s).
//! The [`NetEvent`] surface stays unchanged for the UI thread; only the
//! terminal refusal outcome is forwarded.

use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tonaria_protocol::aead::{self, EpochTracker, FrameSealer, KEY_LEN};
use tonaria_protocol::types::{AFK_ASLEEP, HEADER_SIZE};
use tonaria_protocol::{decode_frame, encode_frame, Frame, Header, SpatialRect};

use crate::error::OverlayError;

use super::p2p::{accept_packet_source, P2pRouter, ProbeAction};
use super::reconnect::{refusal_retryable, Backoff, REFUSAL_MAX_RETRIES};
use super::{NetCommand, NetConfig, NetEvent};

/// Heartbeat interval (5 s per PROTOCOL.md; beats NAT timeouts).
const HB_INTERVAL_MS: u64 = 5_000;
/// Receive/poll granularity (2 ms: low added latency while idle CPU stays ~0%).
const POLL_MS: u64 = 2;
/// Maximum datagrams drained per transport iteration before yielding to sends/HB.
const MAX_RECV_BURST: usize = 128;

/// Reliable-duplicate delay (ms, PROTOCOL.md "Reliability"): a reliable
/// member frame (AFK now; WAVE/STROKE/KNOCK later) is sent immediately and
/// re-sent ~300 ms later with the SAME sealed bytes (same `seq`).
const RELIABLE_DUP_MS: u64 = 300;

/// Re-HELLO guard (ms): when a re-HELLO gets no JOINED answer within this
/// window, send another one. Covers the silent relay / firewall-DROP death
/// (no ICMP error, so the send/recv death path never fires) and the initial
/// join while the relay is still starting; issue 006.
const REJOIN_PROBE_MS: u64 = 3_000;

/// Handle to the net thread: the UI thread drains events and pushes commands.
pub struct NetThread {
    rx: Receiver<NetEvent>,
    tx: Sender<NetCommand>,
    /// Runs for the process lifetime; holding the handle keeps the thread
    /// joined on drop (App is never dropped in practice).
    #[allow(dead_code)]
    handle: JoinHandle<()>,
}

/// Resolve `host:port` (IP literal or DNS hostname), preferring IPv4.
fn resolve_server(server: &str) -> io::Result<SocketAddr> {
    let mut addrs = server.to_socket_addrs()?;
    let first = addrs
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no address resolved"))?;
    if first.is_ipv4() {
        return Ok(first);
    }
    Ok(addrs.find(|a| a.is_ipv4()).unwrap_or(first))
}

fn bind_socket(server: &str) -> io::Result<(UdpSocket, SocketAddr)> {
    let resolved = resolve_server(server)?;
    let bind_addr = if resolved.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind_addr)?;
    socket.set_nonblocking(true)?;
    Ok((socket, resolved))
}

/// Discover our local LAN candidate endpoint matching the relay's IP family
/// and our bound UDP port (best-effort; returns `None` on loopback/failure).
fn discover_lan_candidate(socket: &UdpSocket, relay_addr: SocketAddr) -> Option<SocketAddr> {
    let local_port = socket.local_addr().ok()?.port();
    if local_port == 0 {
        return None;
    }
    let probe_bind = if relay_addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let probe = UdpSocket::bind(probe_bind).ok()?;
    probe.connect(relay_addr).ok()?;
    let ip = probe.local_addr().ok()?.ip();
    if ip.is_unspecified() || ip.is_loopback() {
        return None;
    }
    Some(SocketAddr::new(ip, local_port))
}

impl NetThread {
    /// Spawn the transport thread for `config` (HELLO + HB + P2P + receive + commands).
    pub fn spawn(config: &NetConfig) -> Result<Self, OverlayError> {
        let (socket, relay_addr) =
            bind_socket(&config.server).map_err(|err| io_err("udp bind", err))?;

        let hello = encode_frame(
            &Frame::Hello {
                room_code: config.room,
                nick: config.nick.clone(),
            },
            0,
            0,
            0,
        )
        .map_err(|err| OverlayError::Msg(format!("encode hello: {err}")))?;
        socket
            .send_to(&hello, relay_addr)
            .map_err(|err| io_err("send hello", err))?;

        let (tx_event, rx_event) = std::sync::mpsc::channel();
        let (tx_command, rx_command) = std::sync::mpsc::channel();
        // AEAD wiring (PROTOCOL.md "AEAD & room secret"): the key comes from
        // the out-of-band invite secret; the relay never sees it.
        let key = aead::derive_key(&config.room_secret);
        let sealer = FrameSealer::new(&config.room_secret);
        let tracker = EpochTracker::default();
        let p2p = P2pRouter::new(config.relay_only);
        // The same HELLO bytes are re-sent on a Resync command
        // (sleep/resume resync; PROTOCOL.md "Reliability") and on every
        // reconnect attempt (issue 006).
        let hello_resend = hello.clone();
        let server = config.server.clone();
        let handle = thread::spawn(move || {
            run(RunContext {
                socket,
                relay_addr,
                server,
                key,
                sealer,
                tracker,
                p2p,
                hello: hello_resend,
                pending_dup: VecDeque::new(),
                tx: tx_event,
                rx_command,
            })
        });
        Ok(Self {
            rx: rx_event,
            tx: tx_command,
            handle,
        })
    }

    /// Drain pending events (non-blocking).
    pub fn drain(&self) -> Vec<NetEvent> {
        let mut out = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            out.push(event);
        }
        out
    }

    /// Queue a POS command for the transport thread (best-effort; the
    /// channel is unbounded, so this never blocks; the server applies its
    /// own rate limit).
    #[allow(clippy::too_many_arguments)]
    pub fn send_pos(
        &self,
        monitor_idx: u8,
        x: u16,
        y: u16,
        buttons: u8,
        flags: u8,
        rel_x: i16,
        rel_y: i16,
    ) {
        let _ = self.tx.send(NetCommand::Pos {
            monitor_idx,
            x,
            y,
            buttons,
            flags,
            rel_x,
            rel_y,
        });
    }

    /// Queue an AFK state frame (reliable/duplicate: the transport seals it
    /// once and re-sends the same sealed bytes ~300 ms later).
    pub fn send_afk(&self, state: u8) {
        let _ = self.tx.send(NetCommand::Afk { state });
    }

    /// Queue a membrane knock frame (reliable/duplicate like AFK: sealed
    /// once, re-sent ~300 ms later with the same bytes).
    pub fn send_knock(&self, monitor_idx: u8, x: u16, y: u16, impulse: u8, rel_x: i16, rel_y: i16) {
        let _ = self.tx.send(NetCommand::Knock {
            monitor_idx,
            x,
            y,
            impulse,
            rel_x,
            rel_y,
        });
    }

    /// Queue a spatial monitor-layout frame (reliable/duplicate like AFK).
    pub fn send_layout(&self, rects: Vec<SpatialRect>) {
        if !rects.is_empty() {
            let _ = self.tx.send(NetCommand::Layout { rects });
        }
    }

    /// Queue a toy event (push or authoritative state snapshot; unreliable single send).
    #[allow(clippy::too_many_arguments)]
    pub fn send_toy_event(
        &self,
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
    ) {
        let _ = self.tx.send(NetCommand::ToyEvent {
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
        });
    }

    /// Queue a room activity frame (`reliable`: duplicate re-send ~300 ms later).
    pub fn send_activity(&self, kind: u8, op: u8, match_id: u16, data: Vec<u8>, reliable: bool) {
        let _ = self.tx.send(NetCommand::Activity {
            kind,
            op,
            match_id,
            data,
            reliable,
        });
    }

    /// Queue a sleep/resume resync: the transport re-sends the original
    /// HELLO (PROTOCOL.md "Reliability": re-HELLO replaces the member and
    /// reissues the session).
    pub fn send_resync(&self) {
        let _ = self.tx.send(NetCommand::Resync);
    }

    /// Toggle relay-only mode live on the transport thread (todo 005).
    pub fn set_relay_only(&self, relay_only: bool) {
        let _ = self.tx.send(NetCommand::SetRelayOnly(relay_only));
    }
}

fn io_err(context: &str, err: io::Error) -> OverlayError {
    OverlayError::Msg(format!("{context}: {err}"))
}

/// Send to the relay server with death classification (issue 006): WouldBlock
/// means the send buffer is momentarily full (transient); any other error
/// (route gone, firewall flush, adapter reset) kills the transport.
fn try_send_relay(socket: &UdpSocket, relay_addr: SocketAddr, buf: &[u8]) -> io::Result<()> {
    match socket.send_to(buf, relay_addr) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(err) => Err(err),
    }
}

/// Route a sealed member frame to all healthy direct P2P peers (best-effort)
/// and to the relay server if any peer is on Relay or `relay_only` is enabled.
fn send_member_bytes(
    socket: &UdpSocket,
    relay_addr: SocketAddr,
    p2p: &P2pRouter,
    buf: &[u8],
) -> io::Result<()> {
    let (direct_addrs, send_relay) = p2p.route_targets();
    for addr in direct_addrs {
        let _ = socket.send_to(buf, addr);
    }
    if send_relay {
        try_send_relay(socket, relay_addr, buf)?;
    }
    Ok(())
}

/// Dev telemetry (TONARIA_RECONNECT_LOG=1): compiled out of release,
/// mirroring the resync-telemetry pattern (TONARIA_RESYNC_LOG).
#[cfg(feature = "dev")]
fn telemetry(event: &str) {
    if std::env::var_os("TONARIA_RECONNECT_LOG").is_some() {
        eprintln!("tonaria-reconnect: {event}");
    }
}

#[cfg(not(feature = "dev"))]
fn telemetry(_event: &str) {}

/// Everything the transport thread owns, bundled into one value (single
/// owner, single lifetime; also keeps `run` under clippy's argument
/// limit).
struct RunContext {
    socket: UdpSocket,
    relay_addr: SocketAddr,
    server: String,
    key: [u8; KEY_LEN],
    sealer: FrameSealer,
    tracker: EpochTracker,
    p2p: P2pRouter,
    /// The ORIGINAL HELLO bytes: re-sent on Resync and on every reconnect
    /// attempt (issue 006).
    hello: Vec<u8>,
    /// Pending reliable duplicates (PROTOCOL.md "Reliability"): sealed bytes
    /// of reliable member frames (AFK, KNOCK, LAYOUT), re-sent ~300 ms later.
    pending_dup: VecDeque<(Instant, Vec<u8>)>,
    tx: Sender<NetEvent>,
    rx_command: Receiver<NetCommand>,
}

fn run(mut ctx: RunContext) {
    let start = Instant::now();
    let mut session: Option<u16> = None;
    let mut last_hb_ms = 0u64;
    let mut buf = [0u8; 2048];

    // Reconnect state (issue 006): one backoff schedule shared by socket
    // death and refused-rejoin retries, reset on JOINED. `retry_at` is the
    // pending re-HELLO deadline; `needs_rebind` marks transport death (the
    // socket must be rebound before the re-HELLO — the new source address
    // is what makes the server replace the member).
    let mut backoff = Backoff::new();
    let mut retry_at: Option<Instant> = None;
    let mut needs_rebind = false;
    let mut refusal_streak = 0u32;
    // Re-HELLO guard: armed for the INITIAL join too (the spawn-time HELLO
    // may be lost while the relay is starting); cleared on JOINED and on a
    // terminal refusal.
    let mut rehello_guard: Option<Instant> =
        Some(Instant::now() + Duration::from_millis(REJOIN_PROBE_MS));

    'net_loop: loop {
        let now = start.elapsed().as_millis() as u64;

        // 1. Retry deadline reached: rebind (if the transport died) and
        // re-send the ORIGINAL HELLO bytes.
        if let Some(at) = retry_at {
            if Instant::now() >= at {
                retry_at = None;
                if needs_rebind {
                    match bind_socket(&ctx.server) {
                        Ok((rebound, relay_addr)) => {
                            ctx.socket = rebound;
                            ctx.relay_addr = relay_addr;
                            ctx.p2p.reset();
                            needs_rebind = false;
                        }
                        Err(err) => {
                            // Rebind failed (rare): back off again on the
                            // next schedule step.
                            telemetry(&format!("rebind failed ({err}); retrying"));
                            retry_at = Some(Instant::now() + backoff.next_delay());
                            continue;
                        }
                    }
                }
                if try_send_relay(&ctx.socket, ctx.relay_addr, &ctx.hello).is_err() {
                    telemetry("re-HELLO send failed; retrying");
                    retry_at = Some(Instant::now() + backoff.next_delay());
                    continue;
                }
                telemetry("re-HELLO sent");
                rehello_guard = Some(Instant::now() + Duration::from_millis(REJOIN_PROBE_MS));
            }
        }

        // 1b. Re-HELLO guard: a re-HELLO that never got a JOINED answer
        // (silent relay / firewall DROP — no ICMP error, so the death path
        // never fires). Re-send while roomless; a pending backoff retry
        // (`retry_at`) takes precedence.
        if retry_at.is_none() && session.is_none() {
            if let Some(guard) = rehello_guard {
                if Instant::now() >= guard {
                    if try_send_relay(&ctx.socket, ctx.relay_addr, &ctx.hello).is_err() {
                        telemetry("re-HELLO guard send failed; backoff reconnect");
                        needs_rebind = true;
                        retry_at = Some(Instant::now() + backoff.next_delay());
                        continue;
                    }
                    telemetry("re-HELLO guard fired (no JOINED yet); re-sent");
                    rehello_guard = Some(Instant::now() + Duration::from_millis(REJOIN_PROBE_MS));
                }
            }
        }

        // 2. Outgoing commands. While a retry is pending, incoming
        // commands are drained and DISCARDED: the re-HELLO supersedes
        // them, the queue stays bounded, and no stale POS bursts hit the
        // wire right after rejoin.
        //
        // Normal path: POS frames are sealed + session-stamped here; the
        // sealer owns the send counter (wire seq + nonce epoch). POS is
        // unreliable (single send). Future reliable member frames
        // (PROTOCOL.md: sent twice ~300 ms apart, same seq) must seal once
        // and re-send the sealed Vec<u8> — a second seal() call would
        // advance seq and the receiver would count the copy as a new event.
        let mut transport_dead = false;
        if retry_at.is_none() {
            while let Ok(command) = ctx.rx_command.try_recv() {
                match command {
                    // Sleep/resume resync (PROTOCOL.md "Reliability"):
                    // re-send the ORIGINAL HELLO bytes. Works even without
                    // a session (the relay may have lost our binding while
                    // we slept); the JOINED reply resets sealer/tracker on
                    // a session change. A send failure here is transport
                    // death (issue 006).
                    NetCommand::Resync => {
                        if try_send_relay(&ctx.socket, ctx.relay_addr, &ctx.hello).is_err() {
                            transport_dead = true;
                            break;
                        }
                    }
                    NetCommand::SetRelayOnly(relay_only) => {
                        for peer_session in ctx.p2p.set_relay_only(relay_only, now) {
                            let _ = ctx.tx.send(NetEvent::PeerLink {
                                session: peer_session,
                                direct: false,
                                rtt_ms: None,
                                loss_pct: Some(0.0),
                            });
                        }
                    }
                    NetCommand::Pos {
                        monitor_idx,
                        x,
                        y,
                        buttons,
                        flags,
                        rel_x,
                        rel_y,
                    } => {
                        let Some(session) = session else {
                            continue; // not joined yet: nothing to stamp
                        };
                        let frame = Frame::Pos {
                            monitor_idx,
                            x,
                            y,
                            buttons,
                            flags,
                            rel_x,
                            rel_y,
                        };
                        if let Ok(raw) = ctx.sealer.seal(&frame, session, now as u16) {
                            if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &raw)
                                .is_err()
                            {
                                transport_dead = true;
                                break;
                            }
                        }
                    }
                    NetCommand::Afk { state } => {
                        let Some(session) = session else {
                            continue; // not joined yet: nothing to stamp
                        };
                        let frame = Frame::Afk { state };
                        if let Ok(raw) = ctx.sealer.seal(&frame, session, now as u16) {
                            if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &raw)
                                .is_err()
                            {
                                transport_dead = true;
                                break;
                            }
                            ctx.pending_dup.push_back((
                                Instant::now() + Duration::from_millis(RELIABLE_DUP_MS),
                                raw,
                            ));
                        }
                    }
                    NetCommand::Knock {
                        monitor_idx,
                        x,
                        y,
                        impulse,
                        rel_x,
                        rel_y,
                    } => {
                        let Some(session) = session else {
                            continue; // not joined yet: nothing to stamp
                        };
                        let frame = Frame::Knock {
                            monitor_idx,
                            x,
                            y,
                            impulse,
                            rel_x,
                            rel_y,
                        };
                        if let Ok(raw) = ctx.sealer.seal(&frame, session, now as u16) {
                            if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &raw)
                                .is_err()
                            {
                                transport_dead = true;
                                break;
                            }
                            ctx.pending_dup.push_back((
                                Instant::now() + Duration::from_millis(RELIABLE_DUP_MS),
                                raw,
                            ));
                        }
                    }
                    NetCommand::Layout { rects } => {
                        let Some(session) = session else {
                            continue;
                        };
                        let frame = Frame::Layout { rects };
                        if let Ok(raw) = ctx.sealer.seal(&frame, session, now as u16) {
                            if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &raw)
                                .is_err()
                            {
                                transport_dead = true;
                                break;
                            }
                            ctx.pending_dup.push_back((
                                Instant::now() + Duration::from_millis(RELIABLE_DUP_MS),
                                raw,
                            ));
                        }
                    }
                    NetCommand::ToyEvent {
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
                        let Some(session) = session else {
                            continue; // not joined yet: nothing to stamp
                        };
                        let frame = Frame::ToyEvent {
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
                        };
                        if let Ok(raw) = ctx.sealer.seal(&frame, session, now as u16) {
                            if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &raw)
                                .is_err()
                            {
                                transport_dead = true;
                                break;
                            }
                        }
                    }
                    NetCommand::Activity {
                        kind,
                        op,
                        match_id,
                        data,
                        reliable,
                    } => {
                        let Some(session) = session else {
                            continue; // not joined yet: nothing to stamp
                        };
                        let frame = Frame::Activity {
                            kind,
                            op,
                            match_id,
                            data,
                        };
                        if let Ok(raw) = ctx.sealer.seal(&frame, session, now as u16) {
                            if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &raw)
                                .is_err()
                            {
                                transport_dead = true;
                                break;
                            }
                            if reliable {
                                ctx.pending_dup.push_back((
                                    Instant::now() + Duration::from_millis(RELIABLE_DUP_MS),
                                    raw,
                                ));
                            }
                        }
                    }
                }
            }
        } else {
            while let Ok(cmd) = ctx.rx_command.try_recv() {
                if let NetCommand::SetRelayOnly(relay_only) = cmd {
                    for peer_session in ctx.p2p.set_relay_only(relay_only, now) {
                        let _ = ctx.tx.send(NetEvent::PeerLink {
                            session: peer_session,
                            direct: false,
                            rtt_ms: None,
                            loss_pct: Some(0.0),
                        });
                    }
                }
            }
        }

        // 2b. Reliable duplicates due (PROTOCOL.md "Reliability"): re-send
        // the SAME sealed bytes ~300 ms after the first send.
        if retry_at.is_none() {
            let mut due_queue = std::mem::take(&mut ctx.pending_dup);
            let mut still_pending = VecDeque::new();
            while let Some((due, bytes)) = due_queue.pop_front() {
                if Instant::now() >= due {
                    if send_member_bytes(&ctx.socket, ctx.relay_addr, &ctx.p2p, &bytes).is_err() {
                        transport_dead = true;
                    }
                } else {
                    still_pending.push_back((due, bytes));
                }
            }
            ctx.pending_dup = still_pending;
        }

        // 3. Send-error death: rebind + re-HELLO on the backoff schedule.
        if transport_dead {
            telemetry("send failed; backoff reconnect");
            session = None;
            needs_rebind = true;
            retry_at = Some(Instant::now() + backoff.next_delay());
            ctx.pending_dup.clear(); // old-session sealed bytes must not survive
            ctx.p2p.reset();
            continue;
        }

        // 4. Heartbeat + P2P / Relay RTT probes (live transport, session known).
        if retry_at.is_none() {
            if let Some(hb_session) = session {
                if now.saturating_sub(last_hb_ms) >= HB_INTERVAL_MS {
                    last_hb_ms = now;
                    if let Ok(hb) = encode_frame(&Frame::Hb, hb_session, 0, now as u16) {
                        if try_send_relay(&ctx.socket, ctx.relay_addr, &hb).is_err() {
                            telemetry("heartbeat send failed; backoff reconnect");
                            session = None;
                            needs_rebind = true;
                            retry_at = Some(Instant::now() + backoff.next_delay());
                            ctx.p2p.reset();
                            continue;
                        }
                    }
                }
                let (probes, link_updates) = ctx.p2p.poll_probes(now);
                for upd in link_updates {
                    let _ = ctx.tx.send(NetEvent::PeerLink {
                        session: upd.session,
                        direct: upd.direct,
                        rtt_ms: None,
                        loss_pct: Some(upd.loss_pct),
                    });
                }
                for probe in probes {
                    match probe {
                        ProbeAction::Direct {
                            target_session,
                            addr,
                            ping_id,
                        } => {
                            let frame = Frame::Ping {
                                target_session,
                                ping_id,
                                direct: 1,
                            };
                            if let Ok(raw) = ctx.sealer.seal(&frame, hb_session, now as u16) {
                                let _ = ctx.socket.send_to(&raw, addr);
                            }
                        }
                        ProbeAction::Relay {
                            target_session,
                            ping_id,
                        } => {
                            let frame = Frame::Ping {
                                target_session,
                                ping_id,
                                direct: 0,
                            };
                            if let Ok(raw) = ctx.sealer.seal(&frame, hb_session, now as u16) {
                                let _ = try_send_relay(&ctx.socket, ctx.relay_addr, &raw);
                            }
                        }
                    }
                }
            }
        }

        // 5. Receive (live transport only: while a retry is pending the
        // socket is dead or the room state is settling). Drain up to
        // MAX_RECV_BURST queued datagrams per iteration until WouldBlock so
        // multi-peer bursts never queue behind POLL_MS.
        if retry_at.is_none() {
            for _ in 0..MAX_RECV_BURST {
                if retry_at.is_some() {
                    break;
                }
                match ctx.socket.recv_from(&mut buf) {
                    Ok((len, src_addr)) => {
                        let packet = &buf[..len];
                        let from_relay = src_addr == ctx.relay_addr;
                        if !accept_packet_source(from_relay, ctx.p2p.relay_only()) {
                            continue;
                        }
                        // Sealed member payloads open end-to-end (PROTOCOL.md
                        // "AEAD & room secret"); plaintext control frames are
                        // accepted ONLY from `ctx.relay_addr`.
                        let decoded = Header::decode(packet).ok().and_then(|(header, _)| {
                            if aead::is_sealed(header.msg_type) {
                                aead::open_member_frame(
                                    &ctx.key,
                                    &mut ctx.tracker,
                                    header,
                                    &packet[HEADER_SIZE..],
                                )
                                .map(|frame| (header, frame))
                            } else if from_relay {
                                decode_frame(packet).ok()
                            } else {
                                None
                            }
                        });
                        if let Some((header, frame)) = decoded {
                            if !from_relay && header.session_id != 0 {
                                let was_direct = ctx.p2p.is_direct(header.session_id);
                                ctx.p2p.on_direct_packet(header.session_id, src_addr, now);
                                if !was_direct && ctx.p2p.is_direct(header.session_id) {
                                    let _ = ctx.tx.send(NetEvent::PeerLink {
                                        session: header.session_id,
                                        direct: true,
                                        rtt_ms: None,
                                        loss_pct: Some(0.0),
                                    });
                                }
                            }
                            match &frame {
                                Frame::Joined { peers } => {
                                    if session != Some(header.session_id) {
                                        #[cfg(feature = "dev")]
                                        if std::env::var_os("TONARIA_RESYNC_LOG").is_some() {
                                            eprintln!(
                                                "tonaria-resync: session reissued {:?} -> {}",
                                                session, header.session_id
                                            );
                                        }
                                        ctx.sealer.reset();
                                    }
                                    session = Some(header.session_id);
                                    ctx.tracker.clear();
                                    ctx.p2p.reset();
                                    for p in peers {
                                        ctx.p2p.add_peer(p.session, now);
                                    }
                                    // Announce optional local LAN candidate to peers.
                                    if !ctx.p2p.relay_only() {
                                        if let Some(lan) =
                                            discover_lan_candidate(&ctx.socket, ctx.relay_addr)
                                        {
                                            let cand = Frame::P2pCandidate { addr: lan };
                                            if let Ok(raw) = ctx.sealer.seal(
                                                &cand,
                                                header.session_id,
                                                now as u16,
                                            ) {
                                                let _ = try_send_relay(
                                                    &ctx.socket,
                                                    ctx.relay_addr,
                                                    &raw,
                                                );
                                            }
                                        }
                                    }
                                    backoff.reset();
                                    refusal_streak = 0;
                                    rehello_guard = None;
                                    telemetry(&format!(
                                        "joined; backoff reset (session {})",
                                        header.session_id
                                    ));
                                }
                                Frame::PeerJoin { session: peer, .. } => {
                                    ctx.tracker.forget(*peer);
                                    ctx.p2p.add_peer(*peer, now);
                                    if let Some(my_session) = session {
                                        if !ctx.p2p.relay_only() {
                                            if let Some(lan) =
                                                discover_lan_candidate(&ctx.socket, ctx.relay_addr)
                                            {
                                                let cand = Frame::P2pCandidate { addr: lan };
                                                if let Ok(raw) =
                                                    ctx.sealer.seal(&cand, my_session, now as u16)
                                                {
                                                    let _ = try_send_relay(
                                                        &ctx.socket,
                                                        ctx.relay_addr,
                                                        &raw,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                Frame::PeerLeave { session: peer } => {
                                    ctx.tracker.forget(*peer);
                                    ctx.p2p.remove_peer(*peer);
                                }
                                Frame::PeerEndpoint {
                                    session: peer,
                                    addr,
                                } if from_relay => {
                                    ctx.p2p.add_candidate(*peer, *addr, now);
                                }
                                Frame::P2pCandidate { addr } => {
                                    if header.session_id != 0 {
                                        ctx.p2p.add_candidate(header.session_id, *addr, now);
                                    }
                                }
                                Frame::Ping {
                                    target_session,
                                    ping_id,
                                    direct: _,
                                } => {
                                    if let Some(my_session) = session {
                                        if *target_session == 0 || *target_session == my_session {
                                            let reply = Frame::Pong {
                                                target_session: header.session_id,
                                                ping_id: *ping_id,
                                                direct: if !from_relay { 1 } else { 0 },
                                            };
                                            if let Ok(raw) =
                                                ctx.sealer.seal(&reply, my_session, now as u16)
                                            {
                                                if !from_relay {
                                                    let _ = ctx.socket.send_to(&raw, src_addr);
                                                } else {
                                                    let _ = try_send_relay(
                                                        &ctx.socket,
                                                        ctx.relay_addr,
                                                        &raw,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                Frame::Pong {
                                    target_session,
                                    ping_id,
                                    direct,
                                } => {
                                    if Some(*target_session) == session {
                                        let is_direct = *direct != 0 && !from_relay;
                                        if let Some(sample) = ctx.p2p.on_pong(
                                            header.session_id,
                                            *ping_id,
                                            is_direct,
                                            (!from_relay).then_some(src_addr),
                                            now,
                                        ) {
                                            if ctx
                                                .tx
                                                .send(NetEvent::PeerLink {
                                                    session: sample.session,
                                                    direct: sample.direct,
                                                    rtt_ms: Some(sample.rtt_ms),
                                                    loss_pct: Some(sample.loss_pct),
                                                })
                                                .is_err()
                                            {
                                                break 'net_loop;
                                            }
                                        }
                                    }
                                }
                                Frame::Refused { reason } => {
                                    if refusal_retryable(*reason)
                                        && refusal_streak < REFUSAL_MAX_RETRIES
                                    {
                                        refusal_streak += 1;
                                        let delay = backoff.next_delay();
                                        retry_at = Some(Instant::now() + delay);
                                        ctx.pending_dup.clear();
                                        telemetry(&format!(
                                            "refused (reason {reason}); re-HELLO retry {refusal_streak}/{REFUSAL_MAX_RETRIES} in {} ms",
                                            delay.as_millis()
                                        ));
                                        break;
                                    }
                                    telemetry(&format!(
                                        "refused (reason {reason}): terminal after {refusal_streak} retries"
                                    ));
                                    refusal_streak = 0;
                                    retry_at = None;
                                    needs_rebind = false;
                                    rehello_guard = None;
                                }
                                _ => {}
                            }
                            if let Some(event) = to_event(header, frame) {
                                if ctx.tx.send(event).is_err() {
                                    break 'net_loop; // UI dropped the receiver: stop.
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {
                        // Windows WSAECONNRESET (10054) on unconnected UDP socket:
                        // ICMP Port Unreachable from a failed P2P probe, NOT relay death.
                        continue;
                    }
                    Err(err) => {
                        // Transport death (issue 006): rebind + re-HELLO on
                        // the backoff schedule.
                        telemetry(&format!("recv error ({err}); backoff reconnect"));
                        session = None;
                        needs_rebind = true;
                        retry_at = Some(Instant::now() + backoff.next_delay());
                        ctx.pending_dup.clear();
                        ctx.p2p.reset();
                        break;
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(POLL_MS));
    }
}

/// Map a decoded server frame onto a UI event (uninteresting frames: none).
fn to_event(header: Header, frame: Frame) -> Option<NetEvent> {
    match frame {
        Frame::Joined { peers } => Some(NetEvent::Joined {
            self_session: header.session_id,
            peers,
        }),
        Frame::PeerJoin { session, nick } => Some(NetEvent::PeerJoin { session, nick }),
        Frame::PeerLeave { session } => Some(NetEvent::PeerLeave { session }),
        Frame::Pos {
            monitor_idx,
            x,
            y,
            flags,
            rel_x,
            rel_y,
            ..
        } => Some(NetEvent::PeerPos {
            session: header.session_id,
            monitor_idx,
            x,
            y,
            flags,
            rel_x,
            rel_y,
            seq: header.seq,
            ts_ms: header.ts_ms,
        }),
        Frame::Afk { state } => Some(NetEvent::PeerAfk {
            session: header.session_id,
            asleep: state == AFK_ASLEEP,
            seq: header.seq,
        }),
        Frame::Knock {
            monitor_idx,
            x,
            y,
            impulse,
            rel_x,
            rel_y,
        } => Some(NetEvent::PeerKnock {
            session: header.session_id,
            monitor_idx,
            x,
            y,
            impulse,
            rel_x,
            rel_y,
            seq: header.seq,
        }),
        Frame::Layout { rects } => Some(NetEvent::PeerLayout {
            session: header.session_id,
            rects,
            seq: header.seq,
        }),
        Frame::ToyEvent {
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
        } => Some(NetEvent::PeerToy {
            session: header.session_id,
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
            seq: header.seq,
        }),
        Frame::Activity {
            kind,
            op,
            match_id,
            data,
        } => Some(NetEvent::PeerActivity {
            session: header.session_id,
            kind,
            op,
            match_id,
            data,
            seq: header.seq,
        }),
        Frame::Refused { reason } => Some(NetEvent::Refused { reason }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonaria_protocol::aead::ROOM_SECRET_LEN;

    #[test]
    fn pos_frame_maps_with_header_fields() {
        let raw = encode_frame(
            &Frame::Pos {
                monitor_idx: 2,
                x: 111,
                y: 222,
                buttons: 0,
                flags: 0,
                rel_x: -1024,
                rel_y: 512,
            },
            7,
            9,
            1234,
        )
        .expect("pos encodes");
        let (header, frame) = decode_frame(&raw).expect("pos decodes");
        match to_event(header, frame) {
            Some(NetEvent::PeerPos {
                session,
                monitor_idx,
                x,
                y,
                flags: _,
                rel_x,
                rel_y,
                seq,
                ts_ms,
            }) => {
                assert_eq!(session, 7);
                assert_eq!(monitor_idx, 2);
                assert_eq!(x, 111);
                assert_eq!(y, 222);
                assert_eq!(rel_x, -1024);
                assert_eq!(rel_y, 512);
                assert_eq!(seq, 9);
                assert_eq!(ts_ms, 1234);
            }
            other => panic!("expected PeerPos, got {other:?}"),
        }
    }

    #[test]
    fn roster_and_refused_map() {
        let raw = encode_frame(&Frame::Refused { reason: 3 }, 0, 0, 0).expect("refused encodes");
        let (header, frame) = decode_frame(&raw).expect("refused decodes");
        assert!(matches!(
            to_event(header, frame),
            Some(NetEvent::Refused { reason: 3 })
        ));

        let raw = encode_frame(&Frame::PeerLeave { session: 4 }, 0, 0, 0).expect("encodes");
        let (header, frame) = decode_frame(&raw).expect("decodes");
        assert!(matches!(
            to_event(header, frame),
            Some(NetEvent::PeerLeave { session: 4 })
        ));
    }

    #[test]
    fn joined_and_peer_join_map() {
        let raw = encode_frame(
            &Frame::Joined {
                peers: vec![tonaria_protocol::PeerInfo {
                    session: 1,
                    nick: "alice".to_string(),
                }],
            },
            7,
            0,
            0,
        )
        .expect("joined encodes");
        let (header, frame) = decode_frame(&raw).expect("joined decodes");
        match to_event(header, frame) {
            Some(NetEvent::Joined {
                self_session,
                peers,
            }) => {
                // JOINED header carries our own session (server convention).
                assert_eq!(self_session, 7);
                assert_eq!(peers.len(), 1);
                assert_eq!(peers[0].session, 1);
                assert_eq!(peers[0].nick, "alice");
            }
            other => panic!("expected Joined, got {other:?}"),
        }

        let raw = encode_frame(
            &Frame::PeerJoin {
                session: 3,
                nick: "bob".to_string(),
            },
            0,
            0,
            0,
        )
        .expect("peer_join encodes");
        let (header, frame) = decode_frame(&raw).expect("peer_join decodes");
        assert!(matches!(
            to_event(header, frame),
            Some(NetEvent::PeerJoin { session: 3, nick }) if nick == "bob"
        ));
    }

    #[test]
    fn hb_from_server_is_ignored() {
        let raw = encode_frame(&Frame::Hb, 0, 0, 0).expect("hb encodes");
        let (header, frame) = decode_frame(&raw).expect("decodes");
        assert!(to_event(header, frame).is_none());
    }

    #[test]
    fn sealed_pos_packet_opens_to_peer_pos() {
        // Mimics the receive path: sealer -> open_member_frame -> to_event.
        let secret = [0x42u8; ROOM_SECRET_LEN];
        let key = aead::derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let mut tracker = EpochTracker::default();
        let packet = sealer
            .seal(
                &Frame::Pos {
                    monitor_idx: 2,
                    x: 111,
                    y: 222,
                    buttons: 0,
                    flags: 0,
                    rel_x: -2048,
                    rel_y: 1024,
                },
                7,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        assert!(aead::is_sealed(header.msg_type));
        let frame = aead::open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..])
            .expect("opens");
        match to_event(header, frame) {
            Some(NetEvent::PeerPos {
                session,
                monitor_idx,
                x,
                y,
                flags: _,
                rel_x,
                rel_y,
                seq,
                ts_ms,
            }) => {
                assert_eq!(session, 7);
                assert_eq!(monitor_idx, 2);
                assert_eq!(x, 111);
                assert_eq!(y, 222);
                assert_eq!(rel_x, -2048);
                assert_eq!(rel_y, 1024);
                assert_eq!(seq, 1);
                assert_eq!(ts_ms, 0);
            }
            other => panic!("expected PeerPos, got {other:?}"),
        }
    }

    #[test]
    fn wrong_secret_packet_is_dropped() {
        let mut sealer = FrameSealer::new(&[1u8; ROOM_SECRET_LEN]);
        let packet = sealer
            .seal(
                &Frame::Pos {
                    monitor_idx: 0,
                    x: 1,
                    y: 1,
                    buttons: 0,
                    flags: 0,
                    rel_x: 0,
                    rel_y: 0,
                },
                5,
                0,
            )
            .expect("seals");
        let other_key = aead::derive_key(&[2u8; ROOM_SECRET_LEN]);
        let (header, _) = Header::decode(&packet).expect("header");
        let mut tracker = EpochTracker::default();
        assert!(
            aead::open_member_frame(&other_key, &mut tracker, header, &packet[HEADER_SIZE..])
                .is_none()
        );
    }

    #[test]
    fn duplicate_reliable_sends_share_one_sealed_buffer() {
        // Pins the reliable-duplication contract at the seam: seal once,
        // send the SAME bytes twice -> the receiver's dedup ring
        // (session, seq) sees ONE event. Re-sealing per send would produce
        // two seq values and two events (trap pinned in protocol::aead).
        use crate::net::session::DedupRing;
        let secret = [0x5Au8; ROOM_SECRET_LEN];
        let mut sealer = FrameSealer::new(&secret);
        let packet = sealer
            .seal(
                &Frame::Pos {
                    monitor_idx: 0,
                    x: 42,
                    y: 43,
                    buttons: 1, // a click bit: must not double-count
                    flags: 0,
                    rel_x: 0,
                    rel_y: 0,
                },
                6,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        // "First send" and "duplicate ~300 ms later" of the SAME buffer:
        let mut ring = DedupRing::new();
        assert!(ring.check_and_insert(header.session_id, header.seq));
        let (header2, _) = Header::decode(&packet).expect("header"); // re-send
        assert!(!ring.check_and_insert(header2.session_id, header2.seq));
    }

    #[test]
    fn afk_frame_maps_to_peer_afk_asleep() {
        let raw = encode_frame(
            &Frame::Afk {
                state: tonaria_protocol::types::AFK_ASLEEP,
            },
            8,
            11,
            0,
        )
        .expect("encodes");
        let (header, frame) = decode_frame(&raw).expect("decodes");
        match to_event(header, frame) {
            Some(NetEvent::PeerAfk {
                session,
                asleep,
                seq,
            }) => {
                assert_eq!(session, 8);
                assert!(asleep);
                assert_eq!(seq, 11);
            }
            other => panic!("expected PeerAfk, got {other:?}"),
        }
    }

    #[test]
    fn afk_wake_frame_maps_to_not_asleep() {
        let raw = encode_frame(
            &Frame::Afk {
                state: tonaria_protocol::types::AFK_AWAKE,
            },
            8,
            12,
            0,
        )
        .expect("encodes");
        let (header, frame) = decode_frame(&raw).expect("decodes");
        assert!(matches!(
            to_event(header, frame),
            Some(NetEvent::PeerAfk { asleep: false, .. })
        ));
    }

    #[test]
    fn sealed_afk_packet_opens_to_peer_afk() {
        // Mimics the receive path: sealer -> open_member_frame -> to_event.
        let secret = [0x7Cu8; ROOM_SECRET_LEN];
        let key = aead::derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let mut tracker = EpochTracker::default();
        let packet = sealer
            .seal(
                &Frame::Afk {
                    state: tonaria_protocol::types::AFK_ASLEEP,
                },
                7,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        assert!(aead::is_sealed(header.msg_type));
        let frame = aead::open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..])
            .expect("opens");
        match to_event(header, frame) {
            Some(NetEvent::PeerAfk {
                session,
                asleep,
                seq,
            }) => {
                assert_eq!(session, 7);
                assert!(asleep);
                assert_eq!(seq, 1);
            }
            other => panic!("expected PeerAfk, got {other:?}"),
        }
    }

    #[test]
    fn afk_reliable_duplicate_shares_one_sealed_buffer() {
        // AFK is reliable/duplicate (PROTOCOL.md): seal ONCE, re-send the
        // SAME bytes ~300 ms later; the receiver's (session, seq) dedup sees
        // ONE event. Re-sealing would advance seq and split it into two.
        use crate::net::session::DedupRing;
        let secret = [0x8Du8; ROOM_SECRET_LEN];
        let mut sealer = FrameSealer::new(&secret);
        let packet = sealer
            .seal(
                &Frame::Afk {
                    state: tonaria_protocol::types::AFK_ASLEEP,
                },
                6,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        let mut ring = DedupRing::new();
        assert!(ring.check_and_insert(header.session_id, header.seq));
        let (header2, _) = Header::decode(&packet).expect("header"); // re-send
        assert!(!ring.check_and_insert(header2.session_id, header2.seq));
    }

    #[test]
    fn knock_frame_maps_with_header_fields() {
        let raw = encode_frame(
            &Frame::Knock {
                monitor_idx: 2,
                x: 300,
                y: 400,
                impulse: 77,
                rel_x: -1024,
                rel_y: 2048,
            },
            9,
            13,
            0,
        )
        .expect("encodes");
        let (header, frame) = decode_frame(&raw).expect("decodes");
        match to_event(header, frame) {
            Some(NetEvent::PeerKnock {
                session,
                monitor_idx,
                x,
                y,
                impulse,
                rel_x,
                rel_y,
                seq,
            }) => {
                assert_eq!(session, 9);
                assert_eq!(monitor_idx, 2);
                assert_eq!(x, 300);
                assert_eq!(y, 400);
                assert_eq!(impulse, 77);
                assert_eq!(rel_x, -1024);
                assert_eq!(rel_y, 2048);
                assert_eq!(seq, 13);
            }
            other => panic!("expected PeerKnock, got {other:?}"),
        }
    }

    #[test]
    fn toy_push_frame_maps_with_header_fields() {
        use tonaria_protocol::types::{TOY_BALL, TOY_KIND_PUSH};
        let raw = encode_frame(
            &Frame::ToyEvent {
                kind: TOY_KIND_PUSH,
                toy: TOY_BALL,
                monitor_idx: 1,
                x: 500,
                y: 600,
                ix: -3,
                iy: 8,
                rel_x: 1024,
                rel_y: 512,
                vx: -128,
                vy: 256,
            },
            10,
            21,
            0,
        )
        .expect("encodes");
        let (header, frame) = decode_frame(&raw).expect("decodes");
        match to_event(header, frame) {
            Some(NetEvent::PeerToy {
                session,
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
                seq,
            }) => {
                assert_eq!(session, 10);
                assert_eq!(kind, TOY_KIND_PUSH);
                assert_eq!(toy, TOY_BALL);
                assert_eq!(monitor_idx, 1);
                assert_eq!(x, 500);
                assert_eq!(y, 600);
                assert_eq!(ix, -3);
                assert_eq!(iy, 8);
                assert_eq!(rel_x, 1024);
                assert_eq!(rel_y, 512);
                assert_eq!(vx, -128);
                assert_eq!(vy, 256);
                assert_eq!(seq, 21);
            }
            other => panic!("expected PeerToy, got {other:?}"),
        }
    }

    #[test]
    fn sealed_knock_packet_opens_to_peer_knock() {
        // Mimics the receive path: sealer -> open_member_frame -> to_event.
        let secret = [0x9Eu8; ROOM_SECRET_LEN];
        let key = aead::derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let mut tracker = EpochTracker::default();
        let packet = sealer
            .seal(
                &Frame::Knock {
                    monitor_idx: 0,
                    x: 10,
                    y: 20,
                    impulse: 50,
                    rel_x: 512,
                    rel_y: 0,
                },
                7,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        assert!(aead::is_sealed(header.msg_type));
        let frame = aead::open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..])
            .expect("opens");
        match to_event(header, frame) {
            Some(NetEvent::PeerKnock {
                session,
                impulse,
                seq,
                ..
            }) => {
                assert_eq!(session, 7);
                assert_eq!(impulse, 50);
                assert_eq!(seq, 1);
            }
            other => panic!("expected PeerKnock, got {other:?}"),
        }
    }

    #[test]
    fn sealed_layout_packet_opens_to_peer_layout() {
        let secret = [0xA5u8; ROOM_SECRET_LEN];
        let key = aead::derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let mut tracker = EpochTracker::default();
        let rects = vec![SpatialRect {
            left: 0,
            top: 0,
            right: 3641,
            bottom: 2048,
        }];
        let packet = sealer
            .seal(
                &Frame::Layout {
                    rects: rects.clone(),
                },
                5,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        assert!(aead::is_sealed(header.msg_type));
        let frame = aead::open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..])
            .expect("opens");
        match to_event(header, frame) {
            Some(NetEvent::PeerLayout {
                session,
                rects: decoded,
                seq,
            }) => {
                assert_eq!(session, 5);
                assert_eq!(decoded, rects);
                assert_eq!(seq, 1);
            }
            other => panic!("expected PeerLayout, got {other:?}"),
        }
    }

    #[test]
    fn sealed_toy_packet_opens_to_peer_toy() {
        use tonaria_protocol::types::{TOY_BALL, TOY_KIND_PUSH};
        let secret = [0xAFu8; ROOM_SECRET_LEN];
        let key = aead::derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let mut tracker = EpochTracker::default();
        let packet = sealer
            .seal(
                &Frame::ToyEvent {
                    kind: TOY_KIND_PUSH,
                    toy: TOY_BALL,
                    monitor_idx: 0,
                    x: 1,
                    y: 2,
                    ix: 4,
                    iy: -6,
                    rel_x: 100,
                    rel_y: 200,
                    vx: 10,
                    vy: -20,
                },
                7,
                0,
            )
            .expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        assert!(aead::is_sealed(header.msg_type));
        let frame = aead::open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..])
            .expect("opens");
        match to_event(header, frame) {
            Some(NetEvent::PeerToy {
                session,
                ix,
                iy,
                seq,
                ..
            }) => {
                assert_eq!(session, 7);
                assert_eq!(ix, 4);
                assert_eq!(iy, -6);
                assert_eq!(seq, 1);
            }
            other => panic!("expected PeerToy, got {other:?}"),
        }
    }
}
