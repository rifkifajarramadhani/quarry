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

/// Converts ascending byte offsets into UTF-16 offsets in one pass over
/// `text`. Returns `None` when an offset is not a character boundary or the
/// offsets are not sorted.
#[must_use]
pub fn bytes_to_utf16_sorted(text: &str, byte_offsets: &[usize]) -> Option<Vec<usize>> {
    let mut out = Vec::with_capacity(byte_offsets.len());
    let mut byte = 0;
    let mut units = 0;
    for &target in byte_offsets {
        if target < byte || !text.is_char_boundary(target) {
            return None;
        }
        units += text[byte..target]
            .chars()
            .map(char::len_utf16)
            .sum::<usize>();
        byte = target;
        out.push(units);
    }
    Some(out)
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
        assert_eq!(
            bytes_to_utf16_sorted(text, &[0, 1, 3, 3, 7, 8]),
            Some(vec![0, 1, 2, 2, 4, 5])
        );
        assert_eq!(bytes_to_utf16_sorted(text, &[3, 1]), None, "unsorted");
        assert_eq!(bytes_to_utf16_sorted(text, &[2]), None, "not a boundary");
    }
}
