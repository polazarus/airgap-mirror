//! Signatures made upstream: apt's `InRelease` and `Release.gpg`, and
//! detached `.asc` files (check C4, task B2; DESIGN §11.1, `docs/refs/apt.md` §4.10).
//!
//! The keyring is the operator's: the archive keyring a distribution ships,
//! or a vendor's key. It holds `OpenPGP` v4 (or later) certificates, binary or
//! armored. A signature counts when a usable key of the keyring made it and
//! it verifies; signatures by other keys are ignored, as apt's verifier
//! ignores them, but a signature by a keyring key that does not verify fails
//! the whole check. The policy follows `sqv`'s, which apt uses on Debian 13:
//!
//! - a data signature hashed with MD5, SHA-1 or RIPEMD-160 does not count;
//! - a key is usable only if its self-signatures verify and the ones it
//!   relies on (the newest certification of the primary key, the newest
//!   binding of a subkey) use a strong hash, it is not revoked, and it had
//!   not expired when the signature was made;
//! - a subkey signs only if its binding gives it the signing flag.

use std::io::BufReader;

use jiff::Timestamp;
use pgp::composed::{CleartextSignedMessage, Deserializable, DetachedSignature, SignedPublicKey};
use pgp::crypto::hash::HashAlgorithm;
use pgp::packet::{Signature, SignatureType};
use pgp::types::{KeyDetails, Tag};

use crate::{Error, check_size};

/// The largest keyring accepted, in bytes.
pub const MAX_KEYRING: usize = 1024 * 1024;

/// The largest signed message or signed file accepted, in bytes: an
/// `InRelease` is a few hundred kilobytes, a rustup manifest about one
/// megabyte.
pub const MAX_SIGNED: usize = 16 * 1024 * 1024;

/// The largest detached signature file accepted, in bytes.
pub const MAX_UPSTREAM_SIGNATURE: usize = 64 * 1024;

/// What an upstream signature check proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upstream {
    /// The fingerprints of the keyring's primary keys whose signatures
    /// verified, in uppercase hexadecimal as `gpg` prints them, sorted.
    pub signers: Vec<String>,
    /// The newest creation time among those signatures.
    pub created: Timestamp,
}

/// Verify a cleartext-signed message, such as an `InRelease`, against a
/// keyring, and return the signed text with the result.
///
/// The text is the message body with its dash-escaping removed, each line
/// ending in `\n`, as apt reads it.
///
/// # Errors
/// [`Error::TooLarge`] for an input above its bound, [`Error::Certificate`]
/// for a keyring that does not parse or holds no usable key,
/// [`Error::Signature`] for a message that does not parse or a signature by
/// a keyring key that does not verify or uses a weak hash, and
/// [`Error::Untrusted`] when no keyring key signed.
pub fn verify_cleartext(message: &[u8], keyring: &[u8]) -> Result<(String, Upstream), Error> {
    check_size("signed message", message.len(), MAX_SIGNED)?;
    let keys = parse_keyring(keyring)?;
    let text = std::str::from_utf8(message)
        .map_err(|error| Error::Signature(format!("the message is not UTF-8: {error}")))?;
    let (parsed, _headers) = CleartextSignedMessage::from_string(text)
        .map_err(|error| Error::Signature(format!("parsing the message: {error}")))?;
    let signed = parsed.signed_text();
    let upstream = verify_all(parsed.signatures(), signed.as_bytes(), &keys)?;
    let mut body = String::with_capacity(parsed.text().len() + 1);
    for line in parsed.text().lines() {
        body.push_str(line.strip_prefix("- ").unwrap_or(line));
        body.push('\n');
    }
    Ok((body, upstream))
}

/// Verify a detached signature file, such as `Release.gpg` or a rustup
/// `.asc`, over `bytes`, against a keyring.
///
/// # Errors
/// As [`verify_cleartext`].
pub fn verify_detached_upstream(
    signature: &[u8],
    bytes: &[u8],
    keyring: &[u8],
) -> Result<Upstream, Error> {
    check_size("signature", signature.len(), MAX_UPSTREAM_SIGNATURE)?;
    check_size("signed file", bytes.len(), MAX_SIGNED)?;
    let keys = parse_keyring(keyring)?;
    let mut packets = Vec::new();
    let parsed = if signature.starts_with(b"-----BEGIN") {
        DetachedSignature::from_armor_many(BufReader::new(signature))
            .map(|(packets, _headers)| packets)
            .map_err(|error| Error::Signature(format!("parsing the file: {error}")))?
    } else {
        DetachedSignature::from_bytes_many(BufReader::new(signature))
            .map_err(|error| Error::Signature(format!("parsing the file: {error}")))?
    };
    for packet in parsed {
        let packet =
            packet.map_err(|error| Error::Signature(format!("parsing the file: {error}")))?;
        packets.push(packet.signature);
    }
    verify_all(&packets, bytes, &keys)
}

/// A key of the keyring that may sign, with its primary key's fingerprint.
struct Signer<'a> {
    primary: String,
    key: Material<'a>,
    fingerprint: pgp::types::Fingerprint,
    key_id: pgp::types::KeyId,
    created: Timestamp,
    expires: Option<Timestamp>,
    /// Why the key may not sign, if it may not; a signature by it fails.
    unusable: Option<String>,
}

/// The key material that verifies a signature.
enum Material<'a> {
    Primary(&'a pgp::packet::PublicKey),
    Subkey(&'a pgp::packet::PublicSubkey),
}

/// Every signature by a keyring key must verify; at least one must.
fn verify_all(
    signatures: &[Signature],
    bytes: &[u8],
    keys: &[SignedPublicKey],
) -> Result<Upstream, Error> {
    let signers = signers(keys);
    let mut found: Vec<String> = Vec::new();
    let mut created = Timestamp::UNIX_EPOCH;
    for signature in signatures {
        let fingerprints = signature.issuer_fingerprint();
        let key_ids = signature.issuer_key_id();
        let Some(signer) = signers.iter().find(|signer| {
            fingerprints.iter().any(|f| **f == signer.fingerprint)
                || key_ids.iter().any(|id| **id == signer.key_id)
        }) else {
            continue;
        };
        if let Some(reason) = &signer.unusable {
            return Err(Error::Signature(format!(
                "made by key {}, which may not sign: {reason}",
                signer.fingerprint
            )));
        }
        let hash = hash_of(signature);
        if !is_strong(hash) {
            return Err(Error::Signature(format!(
                "made by key {} with {hash}, a hash no longer accepted",
                signer.fingerprint
            )));
        }
        let at = signature
            .created()
            .map(to_jiff)
            .ok_or_else(|| Error::Signature("the signature has no creation time".to_string()))?;
        if at < signer.created || signer.expires.is_some_and(|expires| at >= expires) {
            return Err(Error::Signature(format!(
                "made by key {} at {at}, outside the key's lifetime",
                signer.fingerprint
            )));
        }
        let verified = match signer.key {
            Material::Primary(key) => signature.verify(key, bytes),
            Material::Subkey(key) => signature.verify(key, bytes),
        };
        verified.map_err(|error| {
            Error::Signature(format!(
                "made by key {}, does not verify: {error}",
                signer.fingerprint
            ))
        })?;
        if !found.contains(&signer.primary) {
            found.push(signer.primary.clone());
        }
        created = created.max(at);
    }
    if found.is_empty() {
        return Err(Error::Untrusted);
    }
    found.sort();
    Ok(Upstream {
        signers: found,
        created,
    })
}

/// The primary keys and subkeys of the keyring, each with whether it may
/// sign and its lifetime.
fn signers(keys: &[SignedPublicKey]) -> Vec<Signer<'_>> {
    let mut signers = Vec::new();
    for key in keys {
        let primary = format!("{:X}", key.fingerprint());
        let certification = certification(key);
        let key_unusable = match certification {
            Err(ref reason) => Some(reason.clone()),
            Ok(_) if is_revoked(key) => Some("it is revoked".to_string()),
            Ok(_) => None,
        };
        let primary_created = to_jiff(key.primary_key.created_at());
        signers.push(Signer {
            primary: primary.clone(),
            key: Material::Primary(&key.primary_key),
            fingerprint: key.primary_key.fingerprint(),
            key_id: key.primary_key.legacy_key_id(),
            created: primary_created,
            expires: certification
                .ok()
                .and_then(|signature| expiry(signature, primary_created)),
            unusable: key_unusable.clone(),
        });
        for subkey in &key.public_subkeys {
            let binding = newest(subkey.signatures.iter().filter(|signature| {
                signature.typ() == Some(SignatureType::SubkeyBinding)
                    && signature
                        .verify_subkey_binding(&key.primary_key, &subkey.key)
                        .is_ok()
            }));
            let revoked = subkey.signatures.iter().any(|signature| {
                signature.typ() == Some(SignatureType::SubkeyRevocation)
                    && signature
                        .verify_subkey_binding(&key.primary_key, &subkey.key)
                        .is_ok()
            });
            let created = to_jiff(subkey.key.created_at());
            let unusable = key_unusable.clone().or_else(|| match binding {
                None => Some("the subkey has no valid binding signature".to_string()),
                Some(_) if revoked => Some("the subkey is revoked".to_string()),
                Some(binding) if !binding.key_flags().sign() => {
                    Some("the subkey's binding does not let it sign".to_string())
                }
                Some(binding) if !is_strong(hash_of(binding)) => {
                    Some(format!("the subkey's binding uses {}", hash_of(binding)))
                }
                Some(binding) => {
                    // A signing subkey must agree to its primary key
                    // (RFC 9580 §5.2.1, the primary key binding).
                    let back = binding.embedded_signature().is_some_and(|back| {
                        back.verify_primary_key_binding(&subkey.key, &key.primary_key)
                            .is_ok()
                    });
                    (!back).then(|| "the subkey's binding has no valid back-signature".to_string())
                }
            });
            signers.push(Signer {
                primary: primary.clone(),
                key: Material::Subkey(&subkey.key),
                fingerprint: subkey.key.fingerprint(),
                key_id: subkey.key.legacy_key_id(),
                created,
                expires: binding.and_then(|signature| expiry(signature, created)),
                unusable,
            });
        }
    }
    signers
}

/// The newest self-signature of a primary key that verifies, on a user id
/// or on the key itself; an error says why the key may not be used.
///
/// Certifications by other keys are not checked: Debian's keys carry them,
/// and they say nothing about the key's own use.
fn certification(key: &SignedPublicKey) -> Result<&Signature, String> {
    let on_users = key.details.users.iter().flat_map(|user| {
        user.signatures.iter().filter(move |signature| {
            is_self_signature(signature, key)
                && signature
                    .verify_certification(&key.primary_key, Tag::UserId, &user.id)
                    .is_ok()
        })
    });
    let direct = key.details.direct_signatures.iter().filter(|signature| {
        is_self_signature(signature, key) && signature.verify_key(&key.primary_key).is_ok()
    });
    let newest = newest(on_users.chain(direct))
        .ok_or_else(|| "it has no valid self-signature".to_string())?;
    let hash = hash_of(newest);
    if is_strong(hash) {
        Ok(newest)
    } else {
        Err(format!("its newest self-signature uses {hash}"))
    }
}

/// Whether the primary key carries a valid revocation by itself.
fn is_revoked(key: &SignedPublicKey) -> bool {
    key.details.revocation_signatures.iter().any(|signature| {
        is_self_signature(signature, key) && signature.verify_key(&key.primary_key).is_ok()
    })
}

/// The hash a signature was made with.
fn hash_of(signature: &Signature) -> HashAlgorithm {
    signature.hash_alg().unwrap_or(HashAlgorithm::None)
}

/// Whether a signature on the key's user ids or the key itself was made by
/// the key (a self-signature), not by a third party.
fn is_self_signature(signature: &Signature, key: &SignedPublicKey) -> bool {
    let fingerprint = key.primary_key.fingerprint();
    let key_id = key.primary_key.legacy_key_id();
    signature
        .issuer_fingerprint()
        .iter()
        .any(|f| **f == fingerprint)
        || signature.issuer_key_id().iter().any(|id| **id == key_id)
}

/// The newest of some signatures, by creation time.
fn newest<'a>(signatures: impl Iterator<Item = &'a Signature>) -> Option<&'a Signature> {
    signatures.max_by_key(|signature| signature.created().map(pgp::types::Timestamp::as_secs))
}

/// When a key created at `created` expires, by the self-signature that
/// gives its lifetime.
fn expiry(signature: &Signature, created: Timestamp) -> Option<Timestamp> {
    match signature.key_expiration_time()? {
        pgp::types::ExpirationDuration::NoExpiration => None,
        pgp::types::ExpirationDuration::Expiring { duration } => created
            .checked_add(jiff::SignedDuration::from_secs(i64::from(duration.get())))
            .ok(),
    }
}

/// Whether a hash is accepted for signatures: SHA-2 and SHA-3.
fn is_strong(hash: HashAlgorithm) -> bool {
    matches!(
        hash,
        HashAlgorithm::Sha224
            | HashAlgorithm::Sha256
            | HashAlgorithm::Sha384
            | HashAlgorithm::Sha512
            | HashAlgorithm::Sha3_256
            | HashAlgorithm::Sha3_512
    )
}

/// An `OpenPGP` time as a jiff timestamp.
fn to_jiff(time: pgp::types::Timestamp) -> Timestamp {
    Timestamp::from_second(i64::from(time.as_secs())).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// Parse a keyring, binary or armored: one or more certificates.
fn parse_keyring(keyring: &[u8]) -> Result<Vec<SignedPublicKey>, Error> {
    check_size("keyring", keyring.len(), MAX_KEYRING)?;
    let parsed: Vec<_> = if keyring.starts_with(b"-----BEGIN") {
        SignedPublicKey::from_armor_many(BufReader::new(keyring))
            .map_err(|error| Error::Certificate(format!("parsing the keyring: {error}")))?
            .0
            .collect()
    } else {
        let packets = without_trust_packets(keyring)?;
        SignedPublicKey::from_bytes_many(BufReader::new(packets.as_slice()))
            .map_err(|error| Error::Certificate(format!("parsing the keyring: {error}")))?
            .collect()
    };
    let mut keys = Vec::with_capacity(parsed.len());
    for key in parsed {
        keys.push(
            key.map_err(|error| Error::Certificate(format!("parsing the keyring: {error}")))?,
        );
    }
    if keys.is_empty() {
        return Err(Error::Certificate("the keyring holds no key".to_string()));
    }
    Ok(keys)
}

/// A binary keyring without its trust packets (tag 12).
///
/// `GnuPG` keyring files, such as Ubuntu's `ubuntu-archive-keyring.gpg`,
/// put a trust packet after the key, each user id and each signature. They
/// are local to `GnuPG` (RFC 9580 §5.10), and rPGP's grouping of a
/// certificate stops at them, so they are dropped before parsing. Every
/// other packet is kept as it is; a header this function cannot frame is an
/// error.
fn without_trust_packets(keyring: &[u8]) -> Result<Vec<u8>, Error> {
    const TRUST: u8 = 12;
    let bad = |what: &str| Error::Certificate(format!("parsing the keyring: {what}"));
    let mut out = Vec::with_capacity(keyring.len());
    let mut at = 0usize;
    while at < keyring.len() {
        let header = keyring[at];
        if header & 0x80 == 0 {
            return Err(bad("not an OpenPGP packet"));
        }
        let byte = |offset: usize| {
            keyring
                .get(at + offset)
                .copied()
                .map(usize::from)
                .ok_or_else(|| bad("a truncated packet header"))
        };
        let (tag, header_len, body_len) = if header & 0x40 != 0 {
            let first = byte(1)?;
            match first {
                0..=191 => (header & 0x3f, 2, first),
                192..=223 => (header & 0x3f, 3, ((first - 192) << 8) + byte(2)? + 192),
                255 => (
                    header & 0x3f,
                    6,
                    (byte(2)? << 24) | (byte(3)? << 16) | (byte(4)? << 8) | byte(5)?,
                ),
                _ => return Err(bad("a partial body length in a keyring")),
            }
        } else {
            let tag = (header >> 2) & 0x0f;
            match header & 0x03 {
                0 => (tag, 2, byte(1)?),
                1 => (tag, 3, (byte(1)? << 8) | byte(2)?),
                2 => (
                    tag,
                    5,
                    (byte(1)? << 24) | (byte(2)? << 16) | (byte(3)? << 8) | byte(4)?,
                ),
                _ => return Err(bad("an indeterminate packet length in a keyring")),
            }
        };
        let end = at
            .checked_add(header_len)
            .and_then(|start| start.checked_add(body_len))
            .filter(|end| *end <= keyring.len())
            .ok_or_else(|| bad("a packet longer than the keyring"))?;
        if tag != TRUST {
            out.extend_from_slice(&keyring[at..end]);
        }
        at = end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/upstream");

    fn read(name: &str) -> Vec<u8> {
        std::fs::read(format!("{FIXTURES}/{name}"))
            .unwrap_or_else(|error| panic!("{name}: {error}"))
    }

    fn signers_of(message: &str, keyring: &str) -> Vec<String> {
        match verify_cleartext(&read(message), &read(keyring)) {
            Ok((_, upstream)) => upstream.signers,
            Err(error) => panic!("{message}: {error}"),
        }
    }

    #[test]
    fn debian_trixie_verifies_with_its_rsa_and_ed25519_keys() {
        assert_eq!(
            signers_of("debian-trixie.InRelease", "debian-archive-keyring.pgp"),
            [
                // as sqv names them: the trixie automatic key (RSA 4096),
                // the trixie stable release key (Ed25519) and the bookworm
                // automatic key (RSA 4096)
                "04B54C3CDCA79751B16BC6B5225629DF75B188BD",
                "41587F7DB8C774BCCF131416762F67A0B2C39DE4",
                "B8B80B5B623EAB6AD8775C45B7C5D7D6350947F8",
            ]
        );
    }

    #[test]
    fn the_other_archives_and_vendors_verify() {
        for (message, keyring, signers) in [
            (
                "debian-trixie-security.InRelease",
                "debian-archive-keyring.pgp",
                2,
            ),
            (
                "ubuntu-resolute-security.InRelease",
                "ubuntu-archive-keyring.gpg",
                1,
            ),
            ("vscode.InRelease", "microsoft.asc", 1),
            ("docker-trixie.InRelease", "docker.asc", 1),
        ] {
            assert_eq!(signers_of(message, keyring).len(), signers, "{message}");
        }
    }

    #[test]
    fn the_text_is_the_body_apt_reads() {
        let (text, _) = verify_cleartext(&read("vscode.InRelease"), &read("microsoft.asc"))
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(text.starts_with("Origin: code stable\n"), "{text}");
        assert!(text.ends_with('\n') && !text.contains("PGP"), "{text}");
    }

    #[test]
    fn the_inrelease_body_is_the_release_file() {
        let (text, inline) = verify_cleartext(
            &read("debian-trixie-security.InRelease"),
            &read("debian-archive-keyring.pgp"),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(text.as_bytes(), read("debian-trixie-security.Release"));
        let detached = verify_detached_upstream(
            &read("debian-trixie-security.Release.gpg"),
            &read("debian-trixie-security.Release"),
            &read("debian-archive-keyring.pgp"),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(detached.signers, inline.signers);
    }

    #[test]
    fn gnupg_trust_packets_are_dropped_and_nothing_else() {
        let keyring = read("ubuntu-archive-keyring.gpg");
        let stripped = without_trust_packets(&keyring).unwrap_or_else(|error| panic!("{error}"));
        assert!(stripped.len() < keyring.len());
        let keys = parse_keyring(&keyring).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(keys.len(), 3);
        assert!(keys.iter().all(|key| key.details.users.len() == 1));
        // A keyring without trust packets is unchanged.
        let debian = read("debian-archive-keyring.pgp");
        assert_eq!(without_trust_packets(&debian), Ok(debian));
        assert!(matches!(
            without_trust_packets(&keyring[..keyring.len() - 1]),
            Err(Error::Certificate(_))
        ));
    }

    #[test]
    fn a_changed_message_fails() {
        let message = String::from_utf8(read("vscode.InRelease")).unwrap_or_default();
        let changed = message.replacen("Origin: code stable", "Origin: code stabl3", 1);
        assert!(matches!(
            verify_cleartext(changed.as_bytes(), &read("microsoft.asc")),
            Err(Error::Signature(_))
        ));
    }

    #[test]
    fn another_keyring_is_untrusted() {
        assert_eq!(
            verify_cleartext(&read("vscode.InRelease"), &read("docker.asc")).map(|_| ()),
            Err(Error::Untrusted)
        );
    }

    #[test]
    fn rusts_key_is_refused_for_its_sha1_self_signatures() {
        let result = verify_detached_upstream(
            &read("channel-rust-1.8.0.toml.asc"),
            &read("channel-rust-1.8.0.toml"),
            &read("rust-key.asc"),
        );
        match result {
            Err(Error::Signature(message)) => assert!(message.contains("SHA1"), "{message}"),
            other => panic!("{other:?}"),
        }
    }
}

#[cfg(test)]
mod cleartext_round_trip {
    use super::*;

    #[test]
    fn a_v6_key_signs_what_verify_cleartext_reads() {
        let key = crate::SigningKey::generate("Test archive <test@example.org>")
            .unwrap_or_else(|error| panic!("{error}"));
        let text = "Origin: Test\nSuite: stable\n- dash\n";
        let signed = key
            .sign_cleartext(text)
            .unwrap_or_else(|error| panic!("{error}"));
        let certificate = key
            .certificate_armored()
            .unwrap_or_else(|error| panic!("{error}"));
        let (read, upstream) = verify_cleartext(signed.as_bytes(), certificate.as_bytes())
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(read, text);
        assert_eq!(upstream.signers.len(), 1);
    }
}
