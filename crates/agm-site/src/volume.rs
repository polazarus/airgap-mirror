//! A volume on a medium: which directories are volumes, the short digest
//! an operator carries on paper (modes.md §3.1), and signing it (protocol
//! §9.1).

use std::fs;
use std::path::{Path, PathBuf};

use agm_core::store::Hash;
use agm_sign::SigningKey;

use crate::{Error, SIGNATURE_FILE, VOLUME_FILE};

/// The characters of a manual digest: 100 bits of SHA-256, beyond a
/// second-preimage search by whoever holds a signing key (modes.md §3.1).
const DIGEST_CHARS: usize = 20;

/// The short digest of `volume.json` an operator copies on paper: the
/// first 100 bits of its SHA-256 in Crockford base32, in four groups of
/// five, such as `7KQ2M-9XW4T-B3H8D-1RFZC`.
#[must_use]
pub fn digest(manifest: &[u8]) -> String {
    hash_digest(&Hash::of(manifest))
}

/// The digest of a manifest whose hash is `hash`.
fn hash_digest(hash: &Hash) -> String {
    let encoded = agm_core::crockford::encode(hash.as_bytes(), DIGEST_CHARS);
    encoded
        .as_bytes()
        .chunks(5)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// With `--expect-digest`, refuse a volume whose `volume.json` does not
/// have the digest the operator typed (modes.md §3.1).
///
/// # Errors
/// Returns [`Error::Volume`] when `volume.json` cannot be read or has
/// another digest.
pub fn check_digest(volume: &Path, expected: Option<&str>, max_manifest: u64) -> Result<(), Error> {
    let Some(expected) = expected else {
        return Ok(());
    };
    check_digest_of(&volume.join(crate::VOLUME_FILE), expected, max_manifest).map_err(Error::Volume)
}

/// [`check_digest`] over the manifest at `path`, hashed as a stream under
/// `limit`: the import checks its own copy, the bytes it verifies and
/// parses (R74).
///
/// # Errors
/// Returns the message when the file cannot be read, is larger than
/// `limit`, or has another digest.
pub(crate) fn check_digest_of(path: &Path, expected: &str, limit: u64) -> Result<(), String> {
    let file =
        fs::File::open(path).map_err(|error| format!("reading {}: {error}", path.display()))?;
    let (hash, _) = Hash::of_reader(std::io::BufReader::with_capacity(
        1 << 16,
        agm_core::fsio::Bounded::new(file, limit),
    ))
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::InvalidData {
            // Past the bound (`Bounded`), as `read_manifest` says it.
            format!(
                "parse-error: {} is larger than {limit} bytes (--max-manifest)",
                path.display()
            )
        } else {
            format!("reading {}: {error}", path.display())
        }
    })?;
    let digest = hash_digest(&hash);
    if typed_matches(expected, &digest) {
        Ok(())
    } else {
        Err(format!(
            "digest-mismatch: volume.json has the digest {digest}, not {expected}"
        ))
    }
}

/// Whether `expected`, as an operator typed it, is the digest of
/// `manifest`: case, hyphens, spaces and the look-alikes `O`, `I`, `L` do
/// not matter.
#[must_use]
pub fn digest_matches(expected: &str, manifest: &[u8]) -> bool {
    typed_matches(expected, &digest(manifest))
}

/// Whether `expected`, as typed, is `digest`.
fn typed_matches(expected: &str, digest: &str) -> bool {
    let typed: String = expected
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .collect();
    agm_core::crockford::is_valid(&typed, DIGEST_CHARS)
        && agm_core::crockford::canonical(&typed) == digest.replace('-', "")
}

/// The volume directories `paths` name, in the order given: a path that
/// holds `volume.json` is one; any other stands for the volumes directly
/// inside it, in name order (protocol §6).
///
/// # Errors
/// Returns [`Error::Volume`] when a path cannot be read or holds no
/// volume.
pub fn dirs(paths: &[PathBuf]) -> Result<Vec<PathBuf>, Error> {
    let mut dirs = Vec::new();
    for path in paths {
        if path.join(VOLUME_FILE).is_file() {
            dirs.push(path.clone());
            continue;
        }
        let unreadable =
            |error: std::io::Error| Error::Volume(format!("reading {}: {error}", path.display()));
        let mut inside = Vec::new();
        for entry in fs::read_dir(path).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            if entry.path().join(VOLUME_FILE).is_file() {
                inside.push(entry.path());
            }
        }
        if inside.is_empty() {
            return Err(Error::Volume(format!(
                "{} holds no {VOLUME_FILE}, and no volume directory",
                path.display()
            )));
        }
        inside.sort();
        dirs.extend(inside);
    }
    Ok(dirs)
}

/// Sign, or with `cosign` add a signature to, the volume in `volume_dir`
/// (protocol §9.1): with `cosign` the existing `volume.json.sig` must hold
/// a signature, and none by this key. Returns what to print: the
/// signature's size, the signer and the digest.
///
/// # Errors
/// Returns [`Error::Volume`] when a file cannot be read or written, the
/// key signed already, or the signature file would grow too large.
pub fn sign(volume_dir: &Path, key: &SigningKey, cosign: bool) -> Result<String, Error> {
    let failed = |error: agm_sign::Error| Error::Volume(error.to_string());
    let bytes =
        crate::read_manifest(volume_dir, crate::DEFAULT_MAX_MANIFEST).map_err(Error::Volume)?;
    let path = volume_dir.join(SIGNATURE_FILE);
    let mut file = Vec::new();
    if cosign {
        // Bounded as every signature file is (R91).
        file = agm_core::fsio::read_bounded(&path, agm_sign::MAX_SIGNATURE as u64).map_err(
            |error| {
                Error::Volume(format!(
                    "reading {}: {error}; `agm sign` the volume first",
                    path.display()
                ))
            },
        )?;
        let certificate = key.certificate_armored().map_err(failed)?;
        match agm_sign::verify_detached(&file, &bytes, &certificate, &[]) {
            Ok(_) => {
                return Err(Error::Volume(format!(
                    "{} already holds a signature by {}",
                    path.display(),
                    key.fingerprint()
                )));
            }
            Err(agm_sign::Error::NotSignedByCertificate) => {}
            Err(error) => return Err(Error::Volume(format!("{}: {error}", path.display()))),
        }
    }
    file.extend(key.sign_detached(&bytes).map_err(failed)?);
    if file.len() > agm_sign::MAX_SIGNATURE {
        return Err(Error::Volume(format!(
            "{} would exceed {} bytes",
            path.display(),
            agm_sign::MAX_SIGNATURE
        )));
    }
    agm_core::fsio::write_atomic(&path, &file)
        .map_err(|error| Error::Volume(format!("writing {}: {error}", path.display())))?;
    // The digest an operator may carry to the offline side on paper
    // (modes.md §3.1, `agm import --expect-digest`).
    Ok(format!(
        "signed {} bytes as {}\ndigest {}",
        file.len(),
        key.fingerprint(),
        digest(&bytes)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R91: `agm sign --cosign` reads the signature file already there
    /// bounded, as every signature file is: one over the bound is refused
    /// unread past it.
    #[test]
    fn cosigning_refuses_an_oversized_signature_file() {
        let dir = agm_testutil::TestDir::new("cosign-oversized");
        fs::write(
            dir.path().join(crate::VOLUME_FILE),
            br#"{"agm":"volume/1"}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join(SIGNATURE_FILE),
            vec![b'x'; agm_sign::MAX_SIGNATURE + 1],
        )
        .unwrap();
        let error = sign(dir.path(), crate::testing::key(), true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("larger than {} bytes", agm_sign::MAX_SIGNATURE)),
            "{error}"
        );
    }

    #[test]
    fn a_manual_digest_is_short_and_forgiving_to_copy() {
        let manifest = br#"{"agm":"volume/1"}"#;
        let digest = digest(manifest);
        assert_eq!(digest.len(), 23, "{digest}");
        assert_eq!(digest.matches('-').count(), 3, "{digest}");
        assert!(digest_matches(&digest, manifest));
        // As an operator types it back.
        let typed = digest
            .to_lowercase()
            .replace('-', " ")
            .replace('0', "o")
            .replace('1', "l");
        assert!(digest_matches(&typed, manifest), "{typed}");
        assert!(!digest_matches(&digest, b"{}"));
        assert!(
            !digest_matches(&digest[..17], manifest),
            "a prefix is not enough"
        );
        assert!(!digest_matches("", manifest));
        // Spec check: the first 100 bits of SHA-256, most significant first.
        let expected = agm_core::crockford::encode(Hash::of(manifest).as_bytes(), 20);
        assert_eq!(digest.replace('-', ""), expected);
    }
}
