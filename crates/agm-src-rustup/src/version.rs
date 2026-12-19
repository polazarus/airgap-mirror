use crate::Error;

/// Validate the explicit stable/beta version syntax accepted by rustup.
pub(crate) fn validate_explicit(version: &str) -> Result<(), Error> {
    if let Some(base) = version.strip_suffix("-nightly") {
        let _ = base;
        return Err(Error::InvalidVersion(version.to_string()));
    }
    if let Some((base, suffix)) = version.split_once("-beta") {
        validate_base(base)?;
        if !suffix.is_empty() {
            let digits = suffix
                .strip_prefix('.')
                .ok_or_else(|| Error::InvalidVersion(version.to_string()))?;
            if digits.is_empty()
                || digits.len() > 2
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(Error::InvalidVersion(version.to_string()));
            }
        }
        if version.matches("-beta").count() != 1 {
            return Err(Error::InvalidVersion(version.to_string()));
        }
        return Ok(());
    }
    validate_base(version)
}

/// Validate a version extracted from `pkg.rust.version` for any channel.
pub(crate) fn validate_any_release(version: &str) -> Result<(), Error> {
    if let Some(base) = version.strip_suffix("-nightly") {
        return validate_base(base);
    }
    validate_explicit(version)
}

/// Validate a stable release version, with no channel suffix.
pub(crate) fn validate_stable(version: &str) -> Result<(), Error> {
    validate_base(version)
}

/// Validate a beta release version and its optional numeric beta suffix.
pub(crate) fn validate_beta(version: &str) -> Result<(), Error> {
    let (base, suffix) = version
        .split_once("-beta")
        .ok_or_else(|| Error::InvalidVersion(version.to_string()))?;
    validate_base(base)?;
    if !suffix.is_empty() {
        let digits = suffix
            .strip_prefix('.')
            .ok_or_else(|| Error::InvalidVersion(version.to_string()))?;
        if digits.is_empty()
            || digits.len() > 2
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(Error::InvalidVersion(version.to_string()));
        }
    }
    if version.matches("-beta").count() != 1 {
        return Err(Error::InvalidVersion(version.to_string()));
    }
    Ok(())
}

/// Validate a nightly release version and its required suffix.
pub(crate) fn validate_nightly(version: &str) -> Result<(), Error> {
    let base = version
        .strip_suffix("-nightly")
        .ok_or_else(|| Error::InvalidVersion(version.to_string()))?;
    validate_base(base)
}

/// Validate the numeric core shared by stable, beta, and nightly versions.
fn validate_base(version: &str) -> Result<(), Error> {
    let invalid = || Error::InvalidVersion(version.to_string());
    let mut parts = version.split('.');
    let major = parts.next().ok_or_else(invalid)?;
    let minor = parts.next().ok_or_else(invalid)?;
    let patch = parts.next();
    if parts.next().is_some()
        || major.len() != 1
        || !major.bytes().all(|byte| byte.is_ascii_digit())
        || !valid_number(minor, 3)
        || patch.is_some_and(|part| !valid_number(part, 2))
    {
        return Err(invalid());
    }
    Ok(())
}

/// Whether a decimal component has no leading zero and fits its rustup bound.
fn valid_number(part: &str, maximum_digits: usize) -> bool {
    !part.is_empty()
        && part.len() <= maximum_digits
        && part.bytes().all(|byte| byte.is_ascii_digit())
        && (part == "0" || !part.starts_with('0'))
}

/// The suffix of a parsed release version, borrowing its numeric beta part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Suffix<'a> {
    Stable,
    Beta(Option<&'a str>),
    Nightly,
}

/// The components compared when an explicit toolchain alias is resolved.
#[derive(Clone, Copy, Debug)]
struct Release<'a> {
    major: &'a str,
    minor: &'a str,
    patch: Option<&'a str>,
    suffix: Suffix<'a>,
}

fn release(text: &str) -> Option<Release<'_>> {
    let (core, suffix) = if let Some(base) = text.strip_suffix("-nightly") {
        (base, Suffix::Nightly)
    } else if let Some((base, suffix)) = text.split_once("-beta") {
        if text.matches("-beta").count() != 1 {
            return None;
        }
        let number = if suffix.is_empty() {
            None
        } else {
            let digits = suffix.strip_prefix('.')?;
            if digits.is_empty()
                || digits.len() > 2
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            Some(digits)
        };
        (base, Suffix::Beta(number))
    } else {
        (text, Suffix::Stable)
    };
    let mut parts = core.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next();
    if parts.next().is_some()
        || major.len() != 1
        || !valid_number(major, 1)
        || !valid_number(minor, 3)
        || patch.is_some_and(|part| !valid_number(part, 2))
    {
        return None;
    }
    Some(Release {
        major,
        minor,
        patch,
        suffix,
    })
}

/// Whether `text` is a complete, valid stable, beta, or nightly release
/// version (used to check component archive filenames).
#[must_use]
pub fn is_valid_release_version(text: &str) -> bool {
    release(text).is_some()
}

/// Whether a manifest's release version is compatible with an explicit
/// toolchain selector. Major and minor must match exactly. A requested patch
/// or numeric beta suffix must also match; when the selector omits them,
/// rustup's partial-version and unspecified-beta aliases are allowed.
/// Stable, beta and nightly channels never match one another.
#[must_use]
pub fn explicit_version_matches(requested: &str, actual: &str) -> bool {
    let (Some(requested), Some(actual)) = (release(requested), release(actual)) else {
        return false;
    };
    if requested.major != actual.major
        || requested.minor != actual.minor
        || (requested.patch.is_some() && requested.patch != actual.patch)
    {
        return false;
    }
    match (requested.suffix, actual.suffix) {
        (Suffix::Stable, Suffix::Stable) | (Suffix::Nightly, Suffix::Nightly) => true,
        (Suffix::Beta(requested), Suffix::Beta(actual)) => {
            requested.is_none() || requested == actual
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_versions_follow_rustups_bounds() {
        for valid in [
            "1.100.1",
            "1.0",
            "1.999.0",
            "1.101-beta",
            "1.101.0-beta",
            "1.101.0-beta.7",
            "1.101.0-beta.10",
        ] {
            assert_eq!(validate_explicit(valid), Ok(()), "{valid}");
        }
        for invalid in [
            "",
            "1",
            "1.0.999",
            "1.0000.0",
            "01.0.0",
            "1.01.0",
            "1.0.01",
            "1.0.0-nightly",
            "1.0.0-beta.100",
            "1.0.0-beta.-1",
            "1.0.0-rc.1",
            "1.0.0/evil",
        ] {
            assert_eq!(
                validate_explicit(invalid),
                Err(Error::InvalidVersion(invalid.to_string())),
                "{invalid}"
            );
        }
    }

    #[test]
    fn explicit_aliases_match_only_compatible_release_versions() {
        for (requested, actual) in [
            ("1.100.1", "1.100.1"),
            ("1.100", "1.100.1"),
            ("1.101-beta", "1.101.0-beta.7"),
            ("1.101.0-beta", "1.101.0-beta.7"),
            ("1.101.0-beta.7", "1.101.0-beta.7"),
        ] {
            assert!(
                explicit_version_matches(requested, actual),
                "{requested} should allow {actual}"
            );
        }
        for (requested, actual) in [
            ("1.0.0", "1.1.0"),
            ("1.0.0", "1.0.1"),
            ("1.101.0-beta.7", "1.101.0-beta.8"),
            ("1.101.0", "1.101.0-beta.7"),
            ("1.101.0-beta.7", "1.101.0"),
        ] {
            assert!(
                !explicit_version_matches(requested, actual),
                "{requested} must not allow {actual}"
            );
        }
    }

    #[test]
    fn release_versions_can_carry_their_channel_suffix() {
        assert_eq!(validate_any_release("1.103.0-nightly"), Ok(()));
        assert_eq!(validate_nightly("1.103.0-nightly"), Ok(()));
        assert!(validate_nightly("1.103.0").is_err());
        assert_eq!(validate_beta("1.101.0-beta.7"), Ok(()));
        assert!(validate_beta("1.101.0").is_err());
        assert_eq!(validate_stable("1.100.1"), Ok(()));
        assert!(validate_stable("1.100.1-beta").is_err());
    }
}
