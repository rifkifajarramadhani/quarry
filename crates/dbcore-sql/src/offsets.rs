//! Conversions between UTF-16 code-unit offsets (what VS Code and JavaScript
//! use) and UTF-8 byte offsets (what Rust strings use).

/// Converts a UTF-16 offset into a byte offset. Returns `None` when the
/// offset is past the end or splits a surrogate pair.
#[must_use]
pub fn utf16_to_byte(text: &str, utf16_offset: usize) -> Option<usize> {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units == utf16_offset {
            return Some(byte);
        }
        units += ch.len_utf16();
        if units > utf16_offset {
            return None;
        }
    }
    (units == utf16_offset).then_some(text.len())
}

/// Converts a byte offset into a UTF-16 offset. `byte_offset` must lie on a
/// character boundary.
#[must_use]
pub fn byte_to_utf16(text: &str, byte_offset: usize) -> Option<usize> {
    let prefix = text.get(..byte_offset)?;
    Some(prefix.chars().map(char::len_utf16).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_ascii_multibyte_and_astral_text() {
        // "é" is 2 bytes / 1 unit; "😀" is 4 bytes / 2 units.
        let text = "aé😀b";
        assert_eq!(utf16_to_byte(text, 0), Some(0));
        assert_eq!(utf16_to_byte(text, 1), Some(1));
        assert_eq!(utf16_to_byte(text, 2), Some(3));
        assert_eq!(utf16_to_byte(text, 3), None, "inside a surrogate pair");
        assert_eq!(utf16_to_byte(text, 4), Some(7));
        assert_eq!(utf16_to_byte(text, 5), Some(8));
        assert_eq!(utf16_to_byte(text, 6), None);
        for (units, bytes) in [(0, 0), (1, 1), (2, 3), (4, 7), (5, 8)] {
            assert_eq!(byte_to_utf16(text, bytes), Some(units));
        }
        assert_eq!(byte_to_utf16(text, 2), None, "not a char boundary");
    }
}
