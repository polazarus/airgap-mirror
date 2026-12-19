/// The longest package, channel-file, or target name accepted in a path.
pub const MAX_NAME_LEN: usize = 64;

/// Whether a component or rename name is a safe rustup package name.
#[must_use]
pub fn is_valid_component_name(name: &str) -> bool {
    valid_name(name, false)
}

/// Whether a target triple is safe to use in a snapshot path.
///
/// Dots are accepted because real triples such as `thumbv8m.base-none-eabi`
/// contain them. A leading dot, `.agm-` metadata names, slashes, whitespace,
/// uppercase ASCII, and non-ASCII text are refused.
#[must_use]
pub fn is_valid_target(target: &str) -> bool {
    valid_name(target, true)
}

/// Whether the name in a `channel-rust-<name>.toml` list entry is safe.
#[must_use]
pub fn is_valid_channel_file_name(name: &str) -> bool {
    valid_name(name, true) && !name.contains('_')
}

/// Check the common bounded ASCII path-name grammar.
fn valid_name(name: &str, allow_dot: bool) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= MAX_NAME_LEN
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || byte == b'-'
                || byte == b'_'
                || (allow_dot && byte == b'.')
        })
        && (allow_dot || !name.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_bounded_and_path_safe() {
        assert!(is_valid_component_name("rustc-codegen-cranelift-preview"));
        assert!(is_valid_target("x86_64-unknown-linux-gnu"));
        assert!(is_valid_target("thumbv8m.base-none-eabi"));
        assert!(is_valid_channel_file_name("1.101.0-beta.7"));
        for invalid in ["", ".", "..", ".agm-names", "a/b", "a b", "A", "é"] {
            assert!(!is_valid_target(invalid), "{invalid:?}");
            assert!(!is_valid_component_name(invalid), "{invalid:?}");
        }
        assert!(!is_valid_target(&"a".repeat(MAX_NAME_LEN + 1)));
        assert!(!is_valid_component_name("thumbv8m.base"));
        assert!(!is_valid_channel_file_name("nightly_2026"));
    }
}
