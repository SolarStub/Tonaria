# tonaria-protocol

Pure shared wire contract for Tonaria: frame codec, message types, coordinate
normalization, and the AEAD sealing contract. Platform-agnostic by construction —
no WinAPI, no tokio, no network I/O, no rendering, no UI strings.

## Commands

```
cargo test -p tonaria-protocol   # codec, normalization, AEAD unit tests
cargo clippy -p tonaria-protocol -- -D warnings
```

## Dependencies

- `chacha20poly1305` — AEAD (ChaCha20-Poly1305, 16-byte tag).
- `sha2` — room-secret key derivation (SHA-256).

## Inputs / outputs

- `frame::encode_frame(&Frame, session_id, seq, ts_ms) -> Result<Vec<u8>>` —
  bytes ready for UDP transmission (8-byte header + payload, little-endian).
- `frame::decode_frame(&[u8]) -> Result<(Header, Frame)>` — strict decoding;
  rejects wrong version, unknown tags, truncated payloads, trailing bytes,
  oversized nicks, invalid UTF-8, roster overflow.
- `normalize::px_to_norm` / `norm_to_px` — monitor-local or virtual-screen
  pixel offsets <-> normalized u16 (0..=65535).
- `normalize::REL_SCALE` / `rel_to_fixed` / `fixed_to_rel` — signed fixed-point
  `i16` spatial coordinates (`2048 = 1.0` primary monitor height, ~+-16.0
  heights) carried in `POS`, `KNOCK`, and `LAYOUT` (`SpatialRect`).
- `aead::derive_key` / `aead::seal` / `aead::open` — sealing primitives.
- `aead::FrameSealer` / `aead::open_member_frame` / `aead::EpochTracker` —
  the wire sealing contract (`PROTOCOL.md` "AEAD & room secret"): sealed
  member-relay types, `session_id || seq || epoch` nonce layout, sender send
  counter (epoch on `seq` wrap), receiver bounded epoch resync.

Byte-level message tables: `PROTOCOL.md` at the workspace root.