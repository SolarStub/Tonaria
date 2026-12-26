//! Room-code normalization: ASCII alnum only, uppercased.
//!
//! Machine contract: room codes are case-insensitive identifiers; anything
//! outside `[A-Za-z0-9]` is refused with `REFUSED_BAD_ROOM` and never creates
//! a room.

use tonaria_protocol::types::ROOM_CODE_LEN;

/// Normalize a raw room code to its canonical uppercase form.
///
/// Returns `None` when any byte is outside `[A-Za-z0-9]`.
pub fn normalize_room_code(raw: &[u8; ROOM_CODE_LEN]) -> Option<[u8; ROOM_CODE_LEN]> {
    let mut out = [0u8; ROOM_CODE_LEN];
    for (slot, &byte) in out.iter_mut().zip(raw.iter()) {
        *slot = match byte {
            b'A'..=b'Z' => byte,
            b'a'..=b'z' => byte.to_ascii_uppercase(),
            b'0'..=b'9' => byte,
            _ => return None,
        };
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uppercases_letters_and_keeps_digits() {
        assert_eq!(normalize_room_code(b"ab1cdE"), Some(*b"AB1CDE"));
    }

    #[test]
    fn keeps_already_canonical_codes() {
        assert_eq!(normalize_room_code(b"Z9Y8X7"), Some(*b"Z9Y8X7"));
    }

    #[test]
    fn rejects_symbols_and_spaces() {
        assert_eq!(normalize_room_code(b"AB@DEF"), None);
        assert_eq!(normalize_room_code(b"ABC DE"), None);
        assert_eq!(normalize_room_code(b"ab-def"), None);
    }
}
