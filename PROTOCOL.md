# PROTOCOL.md — Tonaria wire spec

Machine contract for `tonaria-protocol`. English-only. Byte order: little-endian.
Derived from MASTER_PLAN.md sections 2-3 (frozen); this file is the byte-level
reference the codec implements.

## Frame layout

Every packet: 8-byte header + payload.

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | u8 | version | always 1 |
| 1 | u8 | msg_type | table below |
| 2 | u16 | session_id | issued by the server |
| 4 | u16 | seq | per-sender, monotonic, wraps |
| 6 | u16 | ts_ms | ms since room join (low 16 bits; jitter stats) |

AEAD (ChaCha20-Poly1305, 16-byte tag) is applied above the header by the
transport layer (stage 2); the codec itself is plaintext. Contract: see
"AEAD & room secret".

## Message types

### Client -> server

| Type | Name | Payload | Reliability |
|---|---|---|---|
| 0x01 | HELLO | room_code[6], nick_len u8, nick (<= 24 B UTF-8) | single send (re-HELLO on sleep/resume resync) |
| 0x02 | POS | monitor_idx u8, x u16, y u16 (inside monitor, 0..65535), buttons u8 (bit0 L / bit1 R / bit2 M), flags u8 (bit0 boop, bit1 shook, bit2 in_game, bit3 game_captured), rel_x i16, rel_y i16 (signed fixed-point, scale 2048 = 1.0 primary height, cursor offset from sender primary top-left; 11 B payload LE) | unreliable, last-wins |
| 0x03 | HB | — (every 5 s; NAT keepalive) | — |
| 0x04 | AFK | state u8 (0 awake / 1 asleep) | reliable, duplicate |
| 0x05 | WAVE | x u16, y u16 (epicenter, normalized) | reliable, duplicate |
| 0x06 | STROKE_BEGIN | color u8 | reliable, duplicate |
| 0x07 | STROKE_POINT | x u16, y u16, speed u8 (>= 1 per 16 ms, cap 192 pts / 3 s) | reliable, duplicate |
| 0x08 | STROKE_END | — | reliable, duplicate |
| 0x09 | BYE | — | duplicate |
| 0x0A | KNOCK | monitor_idx u8, x u16, y u16 (normalized point on membrane), impulse u8 = round(intensity * 255), rel_x i16, rel_y i16 (signed fixed-point spatial coords, scale 2048 = 1.0 primary height, 10 B payload LE); intensity = clamp((v - 1200) / 8300, 0, 1) the LINEAR knock intensity of the mean perpendicular approach speed v (px/s); the receiver INVERTS it (intensity = impulse / 255) to drive the wave radius / spark gate / brightness identically to the sender | reliable, duplicate |
| 0x0B | TOY_EVENT | kind u8 (0 push / 1 grab / 2 release / 3 state), toy u8 (0 ball), monitor_idx u8, x u16, y u16 (normalized event position), ix i8, iy i8 (push impulse components, px/s / 16), rel_x i16, rel_y i16 (spatial pos, scale 2048 = 1.0 primary height), vx i16, vy i16 (spatial vel, scale 256 = 1.0 primary height / s; 17 B payload LE) | push/state: unreliable single send; grab/release: reliable, duplicate (stage 5.2) |
| 0x0C | LAYOUT | count u8 (1..=8), then per monitor: left i16, top i16, right i16, bottom i16 (signed fixed-point spatial coords, scale 2048 = 1.0 sender primary height, relative to sender primary top-left; non-degenerate `right > left && bottom > top`; max 65 B payload LE) | reliable, duplicate (sent on JOINED, PEER_JOIN, and local display topology changes) |
| 0x0E | P2P_CANDIDATE | addr_type u8 (4 = IPv4 / 6 = IPv6), ip (4 or 16 B), port u16 LE (optional LAN candidate, AEAD-sealed) | unreliable single send (sent on JOINED / PEER_JOIN when P2P enabled) |
| 0x0F | PING | target_session u16 LE (0 = any), ping_id u32 LE, direct u8 (1 = P2P, 0 = relay; 7 B payload LE, AEAD-sealed) | unreliable single send (hole-punch / keepalive / RTT probe) |
| 0x14 | PONG | target_session u16 LE, ping_id u32 LE, direct u8 (1 = P2P, 0 = relay; 7 B payload LE, AEAD-sealed) | unreliable single send (echo reply to PING) |
| 0x15 | ACTIVITY | kind u8 (1 ping-pong / 2 billiards), op u8 (1 propose / 2 join / 3 cancel / 4 state / 5 input), match_id u16 LE, data_len u8 (0..=64), data[data_len] (AEAD-sealed) | propose/join/cancel: reliable duplicate; state/input: unreliable single send |

### Server -> client

| Type | Name | Payload |
|---|---|---|
| 0x0D | PEER_ENDPOINT | session u16 LE, addr_type u8 (4 / 6), ip (4 or 16 B), port u16 LE (observed external UDP endpoint of a room peer; plaintext control frame) |
| 0x10 | JOINED | peers_count u8, then per peer: session u16 + nick_len u8 + nick (room snapshot) |
| 0x11 | PEER_JOIN | session u16, nick_len u8, nick |
| 0x12 | PEER_LEAVE | session u16 |
| 0x13 | REFUSED | reason u8 (1 bad room / 2 version / 3 nick taken / 4 room full, cap 16) |
| relay | POS/AFK/WAVE/STROKE_*/KNOCK/TOY_EVENT/LAYOUT/P2P_CANDIDATE/PING/PONG/ACTIVITY | relayed unchanged; sender session_id preserved (client maps session -> nick) |

## Reliability

- Reliable messages are sent twice (immediately and ~300 ms later, same seq);
  receiver dedups by `(session_id, seq)` — zero acks. The transport seals each
  logical message once and re-sends the sealed bytes for the duplicate (a
  second seal would advance `seq` and split one message into two events).
- POS: event-driven — send when movement > 2 px (adaptive rate by room size:
  60 Hz for 2-4 members, 45 Hz for 5-8, 30 Hz for 9-16; slow drift relaxes
  to 30 Hz; sharp reversals/decelerations bypass to 9 ms min interval), plus
  a 20 ms stop-confirmation flush after active motion and a 150 ms keepalive
  while still. Peer stale > 300 ms -> bad-link indicator (breathing glyph
  beside the cursor; the cursor itself is not dimmed — user decision
  2026-12-22); > 5 s or PEER_LEAVE -> remove.
- TOY_EVENT push (stage 5.1): unreliable single send (like POS). The relay
  excludes the sender, so a push never echoes back; every member applies
  the impulse to its own locally simulated ball.
- After sleep/resume: clear buffers, HELLO/resync to all peers.

## AEAD & room secret

Threat model: the relay is untrusted for content — it never holds room keys
and forwards sealed payloads unchanged. Secrets are established out-of-band
and never travel on the wire.

### Room secret

- 32 random bytes (256-bit CSPRNG), generated per room by the host.
- Delivered out-of-band inside the invite: `host:port` + `room_code` +
  `room_secret`. Never sent in HELLO or any frame.
- `room_code` stays a public rendezvous identifier; membership is open by
  code, content confidentiality comes from the secret.

### Key

- `key = SHA-256(room_secret)` (32 B); one key per room, shared by all
  members (`aead::derive_key`). No memory-hard KDF: the secret is already
  256-bit random, so SHA-256 suffices.

### Nonce (12 B)

- Layout: `session_id (u16 LE) || seq (u16 LE) || 8 reserved bytes (zero)`.
- The sender `session_id` prefix keeps nonces unique across members under
  the shared room key; `seq` is the per-sender monotonic header counter.
- `seq` wraps at u16; the reserved bytes carry a per-session epoch so
  nonces stay unique across wraps (sender counter — stage 2 wiring).

### Scope

- Sealed end-to-end: member-relayed payloads (POS, AFK, WAVE, STROKE_*,
  KNOCK, TOY_EVENT, LAYOUT), applied above the 8-byte header.
- Plaintext: server control frames (JOINED, PEER_JOIN, PEER_LEAVE, REFUSED)
  — metadata only; the relay never holds the key, so it cannot seal them.
- Anti-replay dedup `(session_id, seq)` ring (64) per sender; the server's
  session/addr binding drops forged sessions unchanged.

### Room registry

- The server isolates rooms by `room_code` (`HashMap<room_code, Room>`);
  the same relay binary serves a local host and a future shared dedicated
  server without changes.

## Coordinates

- POS carries both monitor-local coordinates (`monitor_idx` + `x`/`y`
  normalized 0..65535 inside that monitor, physical px, PMv2-aware) and
  spatial coordinates (`rel_x`, `rel_y` as signed `i16` fixed-point with
  scale 2048 = 1.0 primary monitor height, relative to the sender's primary
  monitor top-left; range ~+-16 primary heights).
- KNOCK carries `monitor_idx` + normalized coordinates inside that monitor +
  spatial coordinates (`rel_x`, `rel_y`, scale 2048 = 1.0 primary height) so
  recipients map knocks spatially onto their outer walls and suppress knocks
  originating from distant off-screen peer monitors.
- LAYOUT carries each sender monitor rect `(left, top, right, bottom)` in the
  same signed fixed-point spatial space so recipients know where a peer has
  real screens (allowing viewport transitions + off-screen indicators) versus
  hard outer walls (where the peer cannot physically go).
- Recipients reconstruct a peer's virtual-screen position spatially via
  `my_primary.origin + (rel_x / 2048, rel_y / 2048) * my_primary.height`,
  preserving aspect ratio and cardinal directions (off-screen positions
  trigger the edge indicator); monitor-local `(monitor_idx, x, y)` remains
  as a fallback when no primary monitor span is available.

## Versioning

Byte 0 is the protocol version; mismatch -> REFUSED(reason=2). Frame layout
stays QUIC-migratable (datagram-compatible).