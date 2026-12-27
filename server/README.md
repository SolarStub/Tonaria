# tonaria-server — UDP room relay

Tokio UDP relay for Tonaria rooms: one socket, on-demand rooms keyed by a
6-char code, fan-out of cursor/event frames unchanged. Pure registry logic
lives in `src/room.rs` (no I/O); `src/main.rs` only wires tokio; `src/relay.rs`
encodes server frames and forwards datagrams; `src/auth.rs` normalizes room
codes.

## Run

```
cargo run -p tonaria-server -- --bind 0.0.0.0:9000
```

`--bind` defaults to `0.0.0.0:9000`. No other flags yet.

## Behavior contract

- Rooms are created on the first HELLO with a valid code (ASCII alnum,
  case-insensitive) and removed when the last member leaves or is swept.
- HELLO allocates a per-room u16 session (0 is reserved for server frames).
  The joiner receives JOINED whose **header** carries its own session id and
  whose payload lists the other members; existing members receive PEER_JOIN.
- Relayable frames (POS/AFK/WAVE/STROKE_*/KNOCK/TOY_EVENT) are forwarded as raw
  bytes unchanged to all members except the sender. A packet is dropped when the
  source address is unbound or the header session id does not match the
  address binding (anti-spoof).
- Any member traffic refreshes liveness; a 5 s sweeper removes peers silent
  for 15 s (PEER_LEAVE fan-out). BYE leaves immediately. HELLO validation
  happens before any drop: an invalid code or a nick collision in the target
  room is refused without ejecting the existing binding; only a valid
  re-HELLO replaces the old member (sleep/resume resync path).
- Rate limit: at most 120 POS packets per second per peer (excess dropped;
  covers 60 Hz active motion plus immediate brake/turn flushes).
  Room cap: 16 members.
- REFUSED reasons: 1 bad room code, 2 protocol version, 3 nick taken,
  4 room full (see `PROTOCOL.md`).

## Privacy

Cursor coordinates are sensitive telemetry and are never logged. Operational
logs mention room/peer counts only — no room codes, nicks, or coordinates.

## AEAD posture (stage 2)

Member-relay payloads (POS/AFK/WAVE/STROKE_*/KNOCK/TOY_EVENT) are AEAD-sealed
end-to-end (`PROTOCOL.md` "AEAD & room secret"): the relay routes by header
only and forwards sealed bytes unchanged — it never holds room keys and
cannot decode member payloads. Control frames (HELLO/HB/BYE client->server;
JOINED/PEER_JOIN/PEER_LEAVE/REFUSED server->client) stay plaintext metadata.

## Tests

`cargo test -p tonaria-server`: room registry rules (join/refuse/relay/
rate-limit/sweep/re-HELLO/binding/forgery), room-code normalization, CLI
parsing.