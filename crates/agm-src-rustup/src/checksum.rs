use agm_core::store::Hash;

use crate::Error;

/// One parsed SHA-256 sidecar line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sha256Sidecar {
    /// The expected SHA-256 as 64 lowercase hexadecimal characters.
    pub sha256: String,
    /// The normalized file name, without the installer form's leading `./`.
    pub filename: Option<String>,
}

impl Sha256Sidecar {
    /// Check the file name when the caller knows which file it fetched.
    ///
    /// `None` deliberately imposes no file-name requirement. A present
    /// expectation must equal the normalized name exactly.
    ///
    /// # Errors
    /// Returns [`Error::InvalidSha256`] when the names differ or the sidecar
    /// has no name but an expectation was supplied.
    pub fn verify_filename(&self, expected: Option<&str>) -> Result<(), Error> {
        if expected.is_some() && self.filename.as_deref() != expected {
            return Err(Error::InvalidSha256);
        }
        Ok(())
    }
}

/// Parse a bare SHA-256 or a supported `.sha256` sidecar.
///
/// Accepted forms are exactly 64 lowercase hexadecimal characters, the
/// manifest form `<hash>  <filename>`, and the installer form
/// `<hash> *./<filename>`. One trailing LF is accepted. Uppercase or
/// non-hex hashes, extra lines, CRLF, empty names, and other separators are
/// refused.
///
/// # Errors
/// Returns [`Error::InvalidSha256`] for every form outside that grammar.
pub fn parse_sha256_sidecar(text: &str) -> Result<Sha256Sidecar, Error> {
    let line = text.strip_suffix('\n').unwrap_or(text);
    if line.contains(['\n', '\r']) || line.len() < 64 || !line.is_char_boundary(64) {
        return Err(Error::InvalidSha256);
    }
    let (hash, rest) = line.split_at(64);
    Hash::from_hex(hash).map_err(|_| Error::InvalidSha256)?;
    let filename = if rest.is_empty() {
        None
    } else if let Some(name) = rest.strip_prefix("  ") {
        valid_filename(name).then(|| name.to_string())
    } else if let Some(name) = rest.strip_prefix(" *./") {
        valid_filename(name).then(|| name.to_string())
    } else {
        None
    };
    if !rest.is_empty() && filename.is_none() {
        return Err(Error::InvalidSha256);
    }
    Ok(Sha256Sidecar {
        sha256: hash.to_string(),
        filename,
    })
}

/// Parse a sidecar and return only its SHA-256.
///
/// # Errors
/// Returns [`Error::InvalidSha256`] under the same rules as
/// [`parse_sha256_sidecar`].
pub fn parse_sha256(text: &str) -> Result<String, Error> {
    parse_sha256_sidecar(text).map(|sidecar| sidecar.sha256)
}

/// Whether a sidecar file name is nonempty, single-line, and unambiguous.
fn valid_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(char::is_whitespace)
        && !name.ends_with(char::is_whitespace)
        && !name.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "5b7037aed7436905b9c8ebc5af92554df9e045408a294a8f08f216ff7687d273";

    #[test]
    fn parses_bare_manifest_and_installer_forms() {
        assert_eq!(parse_sha256(HASH), Ok(HASH.to_string()));
        assert_eq!(parse_sha256(&format!("{HASH}\n")), Ok(HASH.to_string()));
        let manifest = parse_sha256_sidecar(&format!("{HASH}  channel-rust-stable.toml\n"))
            .expect("manifest sidecar");
        assert_eq!(
            manifest.filename.as_deref(),
            Some("channel-rust-stable.toml")
        );
        assert_eq!(
            manifest.verify_filename(Some("channel-rust-stable.toml")),
            Ok(())
        );
        assert_eq!(manifest.verify_filename(None), Ok(()));
        assert_eq!(
            manifest.verify_filename(Some("channel-rust-beta.toml")),
            Err(Error::InvalidSha256)
        );

        let installer = parse_sha256_sidecar(&format!("{HASH} *./rustup-init.exe\n"))
            .expect("installer sidecar");
        assert_eq!(installer.filename.as_deref(), Some("rustup-init.exe"));
        assert_eq!(installer.verify_filename(Some("rustup-init.exe")), Ok(()));
        assert_eq!(
            installer.verify_filename(Some("rustup-init")),
            Err(Error::InvalidSha256)
        );
    }

    #[test]
    fn rejects_malformed_hashes_names_and_multiple_lines() {
        for invalid in [
            HASH[..63].to_string(),
            HASH.to_uppercase(),
            "z".repeat(64),
            format!("{HASH} \n"),
            format!("{HASH}   channel-rust-stable.toml"),
            format!("{HASH}  "),
            format!("{HASH} *rustup-init"),
            format!("{HASH} *./"),
            format!("{HASH}\n{HASH}"),
            format!("{HASH}\n\n"),
            format!("{HASH}\r\n"),
            format!(" {HASH}"),
        ] {
            assert_eq!(
                parse_sha256(&invalid),
                Err(Error::InvalidSha256),
                "{invalid:?}"
            );
        }
    }
}
