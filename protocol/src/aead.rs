//! AEAD primitives + the wire sealing contract: ChaCha20-Poly1305 with a
//! 16-byte tag (byte-level spec: `PROTOCOL.md` "AEAD & room secret").
//!
//! The key is derived from the 256-bit room secret (SHA-256; the secret is
//! already high-entropy, so no memory-hard KDF). Member-relay payloads are
//! sealed end-to-end above the plaintext header; the relay never holds keys.
//! Nonce layout: `session_id || seq || epoch` — the sender epoch keeps
//! nonces unique across `seq` (u16) wraps; receivers resync a bounded epoch
//! window on open failure.

use std::collections::HashMap;
use std::fmt;

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305, Nonce,
};
use sha2::{Digest, Sha256};

use crate::frame::{Frame, Header, ProtocolError};
use crate::types::{msg_type, HEADER_SIZE, PROTOCOL_VERSION};

/// Key size in bytes.
pub const KEY_LEN: usize = 32;
/// Nonce size in bytes (ChaCha20-Poly1305 standard).
pub const NONCE_LEN: usize = 12;
/// Authentication tag size in bytes.
pub const TAG_LEN: usize = 16;

/// AEAD failure (wrong key, wrong nonce, tampered ciphertext/tag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AeadError;

impl fmt::Display for AeadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AEAD decryption failed")
    }
}

impl std::error::Error for AeadError {}

/// Derive the 32-byte AEAD key from the room secret (SHA-256).
pub fn derive_key(room_secret: &[u8]) -> [u8; KEY_LEN] {
    let digest = Sha256::digest(room_secret);
    digest.into()
}

/// Seal `plaintext`; returns `ciphertext || 16-byte tag`.
pub fn seal(
    key: &[u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<Vec<u8>, AeadError> {
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| AeadError)?;
    cipher
        .encrypt(Nonce::from_slice(&nonce), plaintext)
        .map_err(|_| AeadError)
}

/// Open `ciphertext || tag`; fails on wrong key, wrong nonce, or tampering.
pub fn open(
    key: &[u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    ciphertext: &[u8],
) -> Result<Vec<u8>, AeadError> {
    if ciphertext.len() < TAG_LEN {
        return Err(AeadError);
    }
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| AeadError)?;
    cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext)
        .map_err(|_| AeadError)
}

/// Room secret length in bytes (256-bit, out-of-band invite; never on the
/// wire — `PROTOCOL.md` "AEAD & room secret").
pub const ROOM_SECRET_LEN: usize = 32;

/// True for member-relayed frame types sealed end-to-end (`PROTOCOL.md`).
/// Control frames (HELLO/HB/BYE client->server, JOINED/PEER_JOIN/PEER_LEAVE/
/// REFUSED server->client) stay plaintext: the relay never holds room keys.
pub fn is_sealed(msg_type: u8) -> bool {
    matches!(
        msg_type,
        msg_type::POS
            | msg_type::AFK
            | msg_type::WAVE
            | msg_type::STROKE_BEGIN
            | msg_type::STROKE_POINT
            | msg_type::STROKE_END
            | msg_type::KNOCK
            | msg_type::TOY_EVENT
            | msg_type::LAYOUT
            | msg_type::P2P_CANDIDATE
            | msg_type::PING
            | msg_type::PONG
            | msg_type::ACTIVITY
    )
}

/// Wire nonce layout: `session_id u16 LE || seq u16 LE || epoch u64 LE`.
///
/// The sender `session_id` prefix keeps nonces unique across members under
/// the shared room key; the epoch keeps them unique across `seq` wraps.
pub fn build_nonce(session_id: u16, seq: u16, epoch: u64) -> [u8; NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    nonce[0..2].copy_from_slice(&session_id.to_le_bytes());
    nonce[2..4].copy_from_slice(&seq.to_le_bytes());
    nonce[4..12].copy_from_slice(&epoch.to_le_bytes());
    nonce
}

/// Decode a 64-char hex room secret (case-insensitive). Error messages are
/// English contract text suitable for CLI wrapping.
pub fn parse_secret_hex(raw: &str) -> Result<[u8; ROOM_SECRET_LEN], String> {
    let bytes = raw.as_bytes();
    if bytes.len() != ROOM_SECRET_LEN * 2 {
        return Err(format!(
            "secret must be {} hex characters",
            ROOM_SECRET_LEN * 2
        ));
    }
    let mut out = [0u8; ROOM_SECRET_LEN];
    for (index, pair) in bytes.chunks(2).enumerate() {
        let high = hex_digit(pair[0]).ok_or("secret must be hex (0-9, a-f, A-F)")?;
        let low = hex_digit(pair[1]).ok_or("secret must be hex (0-9, a-f, A-F)")?;
        out[index] = high << 4 | low;
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Sender-side sealer for member-relay frames (`PROTOCOL.md` "Nonce").
///
/// Owns the per-session send counter: wire `seq` = counter low 16 bits,
/// nonce `epoch` = counter >> 16, so nonces stay unique across `seq` wraps
/// by construction. [`FrameSealer::reset`] restarts the counter for a new
/// session (rejoin/resync), matching the receiver's fresh epoch tracking.
#[derive(Debug)]
pub struct FrameSealer {
    key: [u8; KEY_LEN],
    counter: u64,
}

impl FrameSealer {
    /// Sealer for a room secret (32 bytes, out-of-band invite).
    pub fn new(room_secret: &[u8; ROOM_SECRET_LEN]) -> Self {
        Self {
            key: derive_key(room_secret),
            counter: 0,
        }
    }

    /// Restart the send counter (new session after rejoin/resync).
    pub fn reset(&mut self) {
        self.counter = 0;
    }

    /// Current send counter (tests/telemetry aid).
    pub fn counter(&self) -> u64 {
        self.counter
    }

    /// Seal `frame` as a member-relay packet: plaintext header followed by
    /// the AEAD-sealed payload. `frame` must be a member-relay type (see
    /// [`is_sealed`]); the wire `seq` advances per call (first frame = 1).
    ///
    /// **One logical message = exactly one call.** Reliable duplication
    /// (`PROTOCOL.md`: sent twice ~300 ms apart, same `seq`) must re-send
    /// the returned bytes; calling `seal` again advances the counter (new
    /// `seq`, new nonce) and the receiver would treat the copies as two
    /// distinct events (e.g. two clicks, two stroke points).
    pub fn seal(
        &mut self,
        frame: &Frame,
        session_id: u16,
        ts_ms: u16,
    ) -> Result<Vec<u8>, ProtocolError> {
        debug_assert!(
            is_sealed(frame.msg_type()),
            "FrameSealer::seal is for member-relay frames"
        );
        self.counter = self.counter.wrapping_add(1);
        let seq = self.counter as u16;
        let epoch = self.counter >> 16;

        let mut packet = Vec::with_capacity(HEADER_SIZE + 64 + TAG_LEN);
        Header {
            version: PROTOCOL_VERSION,
            msg_type: frame.msg_type(),
            session_id,
            seq,
            ts_ms,
        }
        .encode(&mut packet);

        let mut payload = Vec::new();
        frame.encode_payload(&mut payload)?;
        let sealed = seal(&self.key, build_nonce(session_id, seq, epoch), &payload)
            .map_err(|_| ProtocolError::Aead)?;
        packet.extend_from_slice(&sealed);
        Ok(packet)
    }
}

/// Bounded epoch search window per sealed frame: covers a late joiner
/// (peer counters unknown at join) and loss across a wrap boundary. The
/// receiver's tracked epoch never leads the sender's (only epochs that
/// successfully opened a frame are adopted), so only upward drift occurs.
pub const MAX_EPOCH_RESYNC: u64 = 8;

/// Receiver-side epoch tracking per sender session (`PROTOCOL.md` "Nonce").
///
/// A fresh session starts at epoch 0 (the sender resets its counter on
/// join); [`EpochTracker::confirm`] adopts the epoch that successfully
/// opened a frame. Forget sessions on PEER_JOIN/PEER_LEAVE (session-id
/// reuse) and clear on JOINED (full roster, counters unknown).
#[derive(Debug, Default)]
pub struct EpochTracker {
    epochs: HashMap<u16, u64>,
}

impl EpochTracker {
    /// Tracked epoch for `session` (0 when unseen).
    pub fn epoch(&self, session: u16) -> u64 {
        self.epochs.get(&session).copied().unwrap_or(0)
    }

    /// Adopt `epoch` as the confirmed epoch for `session`.
    pub fn confirm(&mut self, session: u16, epoch: u64) {
        self.epochs.insert(session, epoch);
    }

    /// Drop tracking for `session` (leave, or session-id reuse on join).
    pub fn forget(&mut self, session: u16) {
        self.epochs.remove(&session);
    }

    /// Drop all tracking (new room snapshot; peer counters unknown).
    pub fn clear(&mut self) {
        self.epochs.clear();
    }
}

/// Open a sealed member payload: tries the tracked epoch ..= tracked +
/// [`MAX_EPOCH_RESYNC`]; on success confirms the winning epoch and decodes
/// the frame. Returns `None` on wrong key, stale nonce, or tampering —
/// callers drop silently (no plaintext leak, no error frame).
pub fn open_member_frame(
    key: &[u8; KEY_LEN],
    tracker: &mut EpochTracker,
    header: Header,
    sealed: &[u8],
) -> Option<Frame> {
    let base = tracker.epoch(header.session_id);
    for epoch in base..=base.saturating_add(MAX_EPOCH_RESYNC) {
        let nonce = build_nonce(header.session_id, header.seq, epoch);
        if let Ok(payload) = open(key, nonce, sealed) {
            tracker.confirm(header.session_id, epoch);
            return Frame::decode(header.msg_type, &payload).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> [u8; KEY_LEN] {
        derive_key(b"ABC123")
    }

    #[test]
    fn derive_key_is_deterministic_and_secret_dependent() {
        assert_eq!(derive_key(b"ABC123"), derive_key(b"ABC123"));
        assert_ne!(derive_key(b"ABC123"), derive_key(b"ABC124"));
        assert_eq!(derive_key(b"").len(), KEY_LEN);
    }

    #[test]
    fn seal_open_round_trip() {
        let sealed = seal(&key(), [7u8; NONCE_LEN], b"hello membrane").unwrap();
        assert_eq!(sealed.len(), b"hello membrane".len() + TAG_LEN);
        let opened = open(&key(), [7u8; NONCE_LEN], &sealed).unwrap();
        assert_eq!(opened, b"hello membrane");
    }

    #[test]
    fn empty_plaintext_round_trip() {
        let sealed = seal(&key(), [0u8; NONCE_LEN], b"").unwrap();
        assert_eq!(sealed.len(), TAG_LEN);
        assert_eq!(
            open(&key(), [0u8; NONCE_LEN], &sealed).unwrap(),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn wrong_key_fails() {
        let sealed = seal(&key(), [7u8; NONCE_LEN], b"secret").unwrap();
        let other = derive_key(b"WRONG1");
        assert_eq!(open(&other, [7u8; NONCE_LEN], &sealed), Err(AeadError));
    }

    #[test]
    fn wrong_nonce_fails() {
        let sealed = seal(&key(), [7u8; NONCE_LEN], b"secret").unwrap();
        assert_eq!(open(&key(), [8u8; NONCE_LEN], &sealed), Err(AeadError));
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let mut sealed = seal(&key(), [7u8; NONCE_LEN], b"secret").unwrap();
        sealed[0] ^= 0xFF;
        assert_eq!(open(&key(), [7u8; NONCE_LEN], &sealed), Err(AeadError));
    }

    #[test]
    fn tampered_tag_fails() {
        let mut sealed = seal(&key(), [7u8; NONCE_LEN], b"secret").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0x01;
        assert_eq!(open(&key(), [7u8; NONCE_LEN], &sealed), Err(AeadError));
    }

    #[test]
    fn truncated_ciphertext_fails() {
        let sealed = seal(&key(), [7u8; NONCE_LEN], b"secret").unwrap();
        assert_eq!(
            open(&key(), [7u8; NONCE_LEN], &sealed[..sealed.len() - 1]),
            Err(AeadError)
        );
        assert_eq!(open(&key(), [7u8; NONCE_LEN], &[]), Err(AeadError));
        assert_eq!(open(&key(), [7u8; NONCE_LEN], &[1, 2, 3]), Err(AeadError));
    }

    #[test]
    fn nonce_reuse_changes_ciphertext() {
        // Same key+nonce+plaintext => same ciphertext (deterministic AEAD);
        // this documents that nonce uniqueness is the caller's job — the
        // wire contract (FrameSealer/EpochTracker below) owns it.
        let a = seal(&key(), [1u8; NONCE_LEN], b"x").unwrap();
        let b = seal(&key(), [1u8; NONCE_LEN], b"x").unwrap();
        assert_eq!(a, b);
        let c = seal(&key(), [2u8; NONCE_LEN], b"x").unwrap();
        assert_ne!(a, c);
    }

    #[test]
    fn build_nonce_layout() {
        let nonce = build_nonce(0x0102, 0x0304, 0x0A0B0C0D0E0F1011);
        assert_eq!(nonce[0..2], [0x02, 0x01]); // session_id LE
        assert_eq!(nonce[2..4], [0x04, 0x03]); // seq LE
        assert_eq!(nonce[4..12], 0x0A0B0C0D0E0F1011u64.to_le_bytes());
    }

    #[test]
    fn is_sealed_covers_member_relay_types_only() {
        for tag in [
            msg_type::POS,
            msg_type::AFK,
            msg_type::WAVE,
            msg_type::STROKE_BEGIN,
            msg_type::STROKE_POINT,
            msg_type::STROKE_END,
            msg_type::KNOCK,
            msg_type::TOY_EVENT,
            msg_type::LAYOUT,
            msg_type::P2P_CANDIDATE,
            msg_type::PING,
            msg_type::PONG,
            msg_type::ACTIVITY,
        ] {
            assert!(is_sealed(tag), "{tag:#04X} must be sealed");
        }
        for tag in [
            msg_type::HELLO,
            msg_type::HB,
            msg_type::BYE,
            msg_type::JOINED,
            msg_type::PEER_JOIN,
            msg_type::PEER_LEAVE,
            msg_type::REFUSED,
            0x7F,
        ] {
            assert!(!is_sealed(tag), "{tag:#04X} must stay plaintext");
        }
    }

    #[test]
    fn parse_secret_hex_accepts_and_rejects() {
        assert_eq!(parse_secret_hex(&"00".repeat(32)).unwrap(), [0u8; 32]);
        assert_eq!(parse_secret_hex(&"ff".repeat(32)).unwrap(), [0xFFu8; 32]);
        // Case-insensitive: "0A" and "0a" decode identically.
        assert_eq!(
            parse_secret_hex(&"0A".repeat(32)).unwrap(),
            parse_secret_hex(&"0a".repeat(32)).unwrap()
        );
        assert!(parse_secret_hex(&"00".repeat(31)).is_err()); // 62 chars
        assert!(parse_secret_hex(&"000".repeat(22)).is_err()); // 66 chars
        assert!(parse_secret_hex(&"z".repeat(64)).is_err()); // non-hex
        assert!(parse_secret_hex("").is_err());
    }

    fn test_pos() -> Frame {
        Frame::Pos {
            monitor_idx: 1,
            x: 111,
            y: 222,
            buttons: 1,
            flags: 0,
            rel_x: -1024,
            rel_y: 512,
        }
    }

    #[test]
    fn sealer_and_receiver_round_trip() {
        let secret = [7u8; ROOM_SECRET_LEN];
        let key = derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let mut tracker = EpochTracker::default();

        let packet = sealer.seal(&test_pos(), 7, 42).expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        assert_eq!(header.session_id, 7);
        assert_eq!(header.msg_type, msg_type::POS);
        assert_eq!(header.seq, 1); // first member frame
        assert!(is_sealed(header.msg_type));

        let opened =
            open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..]).expect("opens");
        assert_eq!(opened, test_pos());
        assert_eq!(tracker.epoch(7), 0);
    }

    #[test]
    fn resealing_advances_seq_duplicates_must_reuse_sealed_bytes() {
        // The duplication trap: sealing the same logical message twice
        // produces two different seq values, so the receiver's (session, seq)
        // dedup would count them as two events. The ~300 ms duplicate must
        // re-send the sealed buffer instead (PROTOCOL.md reliability).
        let secret = [7u8; ROOM_SECRET_LEN];
        let mut sealer = FrameSealer::new(&secret);
        let first = sealer.seal(&test_pos(), 5, 0).expect("seals");
        let second = sealer.seal(&test_pos(), 5, 0).expect("seals");
        let (header_a, _) = Header::decode(&first).expect("header");
        let (header_b, _) = Header::decode(&second).expect("header");
        assert_eq!(header_a.seq, 1);
        assert_eq!(header_b.seq, 2); // re-seal = a NEW event, not a duplicate
        assert_ne!(header_a.seq, header_b.seq);
    }

    #[test]
    fn wrong_secret_never_opens() {
        let mut sealer = FrameSealer::new(&[7u8; ROOM_SECRET_LEN]);
        let packet = sealer.seal(&test_pos(), 3, 0).expect("seals");
        let other_key = derive_key(&[8u8; ROOM_SECRET_LEN]);
        let (header, _) = Header::decode(&packet).expect("header");
        let mut tracker = EpochTracker::default();
        assert!(
            open_member_frame(&other_key, &mut tracker, header, &packet[HEADER_SIZE..]).is_none()
        );
    }

    #[test]
    fn tampered_sealed_payload_never_opens() {
        let secret = [7u8; ROOM_SECRET_LEN];
        let mut sealer = FrameSealer::new(&secret);
        let mut packet = sealer.seal(&test_pos(), 3, 0).expect("seals");
        let last = packet.len() - 1;
        packet[last] ^= 0x01; // flip a tag byte
        let key = derive_key(&secret);
        let (header, _) = Header::decode(&packet).expect("header");
        let mut tracker = EpochTracker::default();
        assert!(open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..]).is_none());
    }

    #[test]
    fn epoch_advances_on_seq_wrap_and_receiver_resyncs() {
        let secret = [7u8; ROOM_SECRET_LEN];
        let key = derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);

        // Burn through the first seq window (counter 1..=65536): the last
        // frame has wire seq 0 and nonce epoch 1.
        let mut last = Vec::new();
        for _ in 0..=u16::MAX as u64 {
            last = sealer.seal(&test_pos(), 9, 0).expect("seals");
        }
        assert_eq!(sealer.counter(), 65_536);
        let (header, _) = Header::decode(&last).expect("header");
        assert_eq!(header.seq, 0); // wrapped

        // A fresh receiver (tracked epoch 0) resyncs up to the sender's
        // epoch 1 within the bounded window and confirms it.
        let mut tracker = EpochTracker::default();
        let opened =
            open_member_frame(&key, &mut tracker, header, &last[HEADER_SIZE..]).expect("resyncs");
        assert_eq!(opened, test_pos());
        assert_eq!(tracker.epoch(9), 1);

        // The next frame (epoch 1, seq 1) opens directly at the tracked epoch.
        let next = sealer.seal(&test_pos(), 9, 0).expect("seals");
        let (header2, _) = Header::decode(&next).expect("header");
        assert_eq!(header2.seq, 1);
        assert!(open_member_frame(&key, &mut tracker, header2, &next[HEADER_SIZE..]).is_some());
    }

    #[test]
    fn epoch_tracker_confirm_forget_clear() {
        let mut tracker = EpochTracker::default();
        assert_eq!(tracker.epoch(1), 0);
        tracker.confirm(1, 3);
        assert_eq!(tracker.epoch(1), 3);
        tracker.forget(1);
        assert_eq!(tracker.epoch(1), 0);
        tracker.confirm(2, 1);
        tracker.clear();
        assert_eq!(tracker.epoch(2), 0);
    }

    #[test]
    fn resync_window_is_saturating_and_never_scans_backwards() {
        let secret = [7u8; ROOM_SECRET_LEN];
        let key = derive_key(&secret);
        let mut sealer = FrameSealer::new(&secret);
        let packet = sealer.seal(&test_pos(), 4, 0).expect("seals");
        let (header, _) = Header::decode(&packet).expect("header");
        let mut tracker = EpochTracker::default();
        // A tracked epoch ahead of the sender's must not wrap or scan
        // backwards into a false open: the window saturates and fails.
        tracker.confirm(4, u64::MAX);
        assert!(open_member_frame(&key, &mut tracker, header, &packet[HEADER_SIZE..]).is_none());
    }
}
