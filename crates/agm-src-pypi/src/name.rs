//! Project and extra names: their format and normal form (the names and
//! normalization specification; PEP 503, PEP 508, PEP 685).

use crate::Error;

/// Whether `name` is a valid project or extra name: ASCII letters and
/// digits, `.`, `_` and `-`, starting and ending with a letter or digit.
#[must_use]
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let edge = |byte: Option<&u8>| byte.is_some_and(u8::is_ascii_alphanumeric);
    edge(bytes.first())
        && edge(bytes.last())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The normal form of a valid name: lowercase, each run of `.`, `_` and
/// `-` one `-`. `FrIeNdLy-._.-bArD` is `friendly-bard`.
///
/// # Errors
/// Returns [`Error::Syntax`] for a name that is not valid.
pub fn normalize_name(name: &str) -> Result<String, Error> {
    if !is_valid_name(name) {
        return Err(Error::syntax(
            "name",
            name,
            "expected ASCII letters, digits, '.', '_' and '-', starting and ending with a letter or digit",
        ));
    }
    let mut out = String::with_capacity(name.len());
    let mut in_run = false;
    for character in name.chars() {
        if matches!(character, '.' | '_' | '-') {
            if !in_run {
                out.push('-');
            }
            in_run = true;
        } else {
            out.push(character.to_ascii_lowercase());
            in_run = false;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The specification's examples, all equivalent.
    #[test]
    fn the_specification_names_are_one() {
        for name in [
            "friendly-bard",
            "Friendly-Bard",
            "FRIENDLY-BARD",
            "friendly.bard",
            "friendly_bard",
            "friendly--bard",
            "FrIeNdLy-._.-bArD",
        ] {
            assert_eq!(normalize_name(name).unwrap(), "friendly-bard", "{name}");
        }
        assert_eq!(normalize_name("A").unwrap(), "a");
    }

    #[test]
    fn invalid_names_are_refused() {
        for name in ["", "-a", "a-", "a b", "a\n", "é", "a+b", "_"] {
            assert!(!is_valid_name(name), "{name:?}");
            assert!(matches!(normalize_name(name), Err(Error::Syntax { .. })));
        }
    }
}
