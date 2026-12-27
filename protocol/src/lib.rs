//! Tonaria wire protocol — the pure shared contract between client and server.
//!
//! Zero WinAPI, zero tokio, zero network I/O, zero rendering, zero UI strings.
//! Byte-level spec: `PROTOCOL.md` at the workspace root.
//!
//! Modules:
//! - [`types`]: wire constants and shared value types;
//! - [`frame`]: 8-byte header + per-message payload codec;
//! - [`normalize`]: physical pixels <-> normalized u16 coordinates;
//! - [`aead`]: ChaCha20-Poly1305 primitives + the wire sealing contract
//!   (nonce layout, sender sealer, receiver epoch resync).

pub mod aead;
pub mod frame;
pub mod normalize;
pub mod types;

pub use frame::{decode_frame, encode_frame, Frame, Header, ProtocolError};
pub use types::{PeerInfo, SpatialRect};
