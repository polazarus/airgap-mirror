//! Crockford base32 (protocol §4.1, §4.2.2).
//!
//! The alphabet leaves out `I`, `L`, `O` and `U`. Input is case-insensitive
//! and accepts the look-alikes `O`→`0`, `I`/`L`→`1`, so a hand-copied line
//! still verifies.

/// The Crockford base32 alphabet.
pub const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Encode the first `chars` characters of `digest`, most significant bit
/// first.
///
/// # Panics
/// Panics if `chars` is more than the digest can provide
/// (`chars * 5 > digest.len() * 8`).
#[must_use]
pub fn encode(digest: &[u8], chars: usize) -> String {
    assert!(
        chars * 5 <= digest.len() * 8,
        "a {}-byte digest holds only {} characters",
        digest.len(),
        digest.len() * 8 / 5
    );
    let mut out = String::with_capacity(chars);
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    for byte in digest {
        accumulator = (accumulator << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 && out.len() < chars {
            bits -= 5;
            out.push(ALPHABET[((accumulator >> bits) & 0x1f) as usize] as char);
        }
        if out.len() == chars {
            break;
        }
    }
    out
}

/// The value of one Crockford character, accepting lowercase and the
/// look-alikes `O`→`0`, `I`/`L`→`1`.
#[must_use]
pub fn value(c: char) -> Option<u8> {
    let c = c.to_ascii_uppercase();
    if let Some(index) = ALPHABET.iter().position(|b| char::from(*b) == c) {
        return u8::try_from(index).ok();
    }
    match c {
        'O' => Some(0),
        'I' | 'L' => Some(1),
        _ => None,
    }
}

/// Whether `text` is a Crockford string of exactly `chars` characters
/// (after accepting look-alikes and lowercase).
#[must_use]
pub fn is_valid(text: &str, chars: usize) -> bool {
    text.chars().count() == chars && text.chars().all(|c| value(c).is_some())
}

/// Upper-case `text` and replace look-alikes, the canonical form used in
/// comparisons.
#[must_use]
pub fn canonical(text: &str) -> String {
    text.chars()
        .map(|c| match value(c) {
            Some(index) => char::from(ALPHABET[usize::from(index)]),
            None => c.to_ascii_uppercase(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alphabet_leaves_out_look_alikes() {
        let alphabet = std::str::from_utf8(ALPHABET).unwrap();
        for c in ['I', 'L', 'O', 'U'] {
            assert!(!alphabet.contains(c), "{c} is in the alphabet");
        }
        assert_eq!(alphabet.len(), 32);
    }

    #[test]
    fn encoding_takes_the_most_significant_bits() {
        // All ones: 40 bits give eight `Z`.
        assert_eq!(encode(&[0xff; 8], 8), "ZZZZZZZZ");
        // All zeros.
        assert_eq!(encode(&[0u8; 8], 8), "00000000");
        // 0b10000 = 16, the 17th character, then five zero bits.
        assert_eq!(encode(&[0b1000_0000, 0b0000_0000], 2), "G0");
        assert_eq!(encode(&[0b0000_1000, 0b0000_0000], 2), "10");
        // 00000 00100: the last bit of the first byte is the third bit of
        // the second character.
        assert_eq!(encode(&[0b0000_0001, 0b0000_0000], 2), "04");
    }

    #[test]
    fn look_alikes_and_case_are_accepted() {
        assert_eq!(value('O'), Some(0));
        assert_eq!(value('I'), Some(1));
        assert_eq!(value('l'), Some(1));
        assert_eq!(value('u'), None);
        assert_eq!(value('z'), Some(31));
        assert_eq!(canonical("o1l-z"), "011-Z");
        assert!(is_valid("7kq2m9xa", 8));
        assert!(is_valid("7KQ2M9XA", 8));
        assert!(!is_valid("7KQ2M9X", 8));
        assert!(!is_valid("7KQ2M9XU", 8));
    }
}
