//! Signing and verification: `OpenPGP` v6 detached signatures (protocol §9,
//! DESIGN §4).
//!
//! [`SigningKey::generate`] makes an `OpenPGP` v6 key (RFC 9580) whose primary
//! key is `ML-DSA-65+Ed25519` (algorithm 30, RFC 9980). `rPGP` 0.22 selects it
//! explicitly with `KeyVersion::V6` and `KeyType::MlDsa65Ed25519`, so no
//! fallback is needed. [`SigningKey::sign_detached`] produces the binary
//! detached signature that `volume.json.sig` holds, over the exact bytes of
//! `volume.json`. [`verify_detached`] checks one signature file against one
//! armored certificate, and [`verify_volume_signature`] checks it against the
//! offline trust store. A signature file may hold several concatenated
//! signature packets (protocol §9.1); the functions here check the packets a
//! given certificate issued and leave other signers alone.
//!
//! A third party verifies the same volume without `agm` (DESIGN §4):
//!
//! ```text
//! sqv --keyring signer.pgp volume.json.sig volume.json
//! ```
//!
//! [`TrustStore`] is the offline trust store (protocol §9.2, §9.3): the
//! `trust/1` index over `trust/signers/`, `trust/groups.json` and
//! `trust/policy.json`, holding the current epoch and the known signers with
//! their certificates, labels, `added_at` and `revoked_at` times. A revoked key
//! stays in the document, so the revocation survives a round trip;
//! [`verify_volume_signature`] refuses a volume whose only valid signatures are
//! by revoked signers.
//
//! A verified signature also reports its algorithm, and that report is
//! enforced: [`verify_detached`] and [`verify_volume_signature`] take the
//! algorithms the verification policy requires and refuse a signature that
//! does not report all of them (protocol §9.2). Callers pass
//! [`REQUIRED_ALGORITHMS`], since protocol §9.1 allows only algorithm 30.
//!
//! # Bounds
//!
//! A signature file and a certificate both arrive from transfer media, so
//! both are bounded before parsing: [`MAX_SIGNATURE`] for a signature file and
//! [`MAX_CERTIFICATE`] for an armored certificate.
//!
//! # Determinism
//!
//! This crate reads no clock and no environment: `added_at` and `revoked_at`
//! are caller arguments, and every output except key material is a pure
//! function of its inputs, with sorted iteration. Key generation and signing
//! use the operating system's random number generator, as `OpenPGP` requires,
//! and `rPGP` stamps new keys and signatures with the host clock (protocol §9.2
//! checks each signature at its own creation time, so that stamp is wanted).
//!
//! # Not implemented yet
//!
//! Signing, co-signing (a concatenated signature file), the trust store, and
//! [`verify_volume`] under the groups and quorum clauses of [`Policy`] with
//! the age bound (protocol §9.1, §9.2) are here, as is the hash-only hedge:
//! [`SigningKey::generate_hedged`] adds an `SLH-DSA-SHAKE-128s` signing
//! subkey (algorithm 32), [`SigningKey::sign_detached`] then signs with
//! both keys into one file, and a subkey's signature counts for its primary
//! signer. [`statement`] holds the trust statements of protocol §9.3 and
//! the chain that applies them.

#![deny(missing_docs)]

pub mod policy;
pub mod statement;
pub mod upstream;

pub use policy::{Accept, Clause, Groups, Policy};
pub use statement::{Action, Chain, Statement, TrustState, apply_chain, parse_statements};

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::BufReader;

use agm_core::cjson;
use agm_core::root::is_rfc3339_utc;
use jiff::{SignedDuration, Timestamp};
use pgp::composed::{
    ArmorOptions, Deserializable, DetachedSignature, KeyType, SecretKeyParamsBuilder,
    SignedPublicKey, SignedSecretKey, SubkeyParamsBuilder,
};
use pgp::ser::Serialize;
use pgp::types::{KeyDetails, KeyVersion, Password};
use serde_json::{Map, Value};

/// The largest signature file [`verify_detached`] and
/// [`verify_volume_signature`] accept, in bytes.
pub const MAX_SIGNATURE: usize = 64 * 1024;

/// The largest armored certificate the crate accepts, in bytes.
pub const MAX_CERTIFICATE: usize = 1024 * 1024;

/// The format tag of a trust store document.
pub const TRUST_FORMAT: &str = "trust/1";

/// The epoch [`TrustStore::new`] starts at (protocol §9.3, §9.4), and so the
/// epoch a bootstrap store is written with. A parsed store keeps the epoch its
/// document carries.
pub const TRUST_EPOCH: u64 = 0;

/// The signing algorithms a verified signature must report: algorithm 30,
/// `ML-DSA-65+Ed25519` (RFC 9980). Protocol §9.1 permits no other signing
/// algorithm, and protocol §9.2 says the algorithm a signature file declares
/// never relaxes the policy, so a trusted certificate that signs with another
/// algorithm satisfies nothing.
pub const REQUIRED_ALGORITHMS: [u8; 1] = [30];

/// The length of a v6 fingerprint in lowercase hexadecimal: a SHA-256.
pub const FINGERPRINT_LEN: usize = 64;

/// How much older than the newest accepted volume a signature may be: 90
/// days, like staging retention (protocol §9.2).
pub const MAX_AGE: SignedDuration = SignedDuration::from_hours(90 * 24);

/// An error from signing, verification or the trust store.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// An input from transfer media is larger than the crate accepts.
    TooLarge {
        /// What was too large: `"signature"` or `"certificate"`.
        what: &'static str,
        /// The bound that was exceeded.
        limit: usize,
        /// The size of the input, in bytes.
        found: usize,
    },
    /// The secret key could not be generated, serialised, parsed or used.
    Key(String),
    /// Signing the bytes failed.
    Signing(String),
    /// A certificate is too large, not armored `OpenPGP`, not a v6 key, or its
    /// self-signatures do not verify.
    Certificate(String),
    /// A signature file is invalid, or a signature does not verify over the
    /// bytes it names.
    Signature(String),
    /// The trust store document or one of its entries is invalid.
    Trust(String),
    /// A trust store document is not valid CJSON.
    Cjson(cjson::Error),
    /// The signature file holds no signature made by the given certificate.
    NotSignedByCertificate,
    /// The signature file holds no signature made by a trusted signer.
    Untrusted,
    /// The accepted signature does not report every algorithm the verification
    /// policy requires.
    PolicyNotMet {
        /// The fingerprint of the signer whose signature was accepted.
        fingerprint: String,
        /// The decimal algorithm ids (RFC 9580 §9.1) the accepted signatures
        /// reported, sorted and without duplicates. At least one required
        /// algorithm is missing from this list.
        algorithms: Vec<String>,
    },
    /// The signature was created more than [`MAX_AGE`] before the newest
    /// accepted volume (protocol §9.2).
    TooOld {
        /// The signature's creation time.
        created: Timestamp,
        /// The newest accepted signature's creation time.
        newest: Timestamp,
    },
    /// The valid signatures by trusted signers do not satisfy the
    /// verification policy (protocol §9.2).
    NotAccepted {
        /// Each trusted, non-revoked signer that signed, with the decimal
        /// algorithm ids its signatures reported, by fingerprint.
        signed: Vec<(String, Vec<String>)>,
    },
    /// A trust statement cannot apply (protocol §9.3,
    /// `trust-statement-invalid`).
    StatementInvalid {
        /// The statement's epoch.
        epoch: u64,
        /// Why.
        reason: String,
    },
    /// The signature was made by a signer the trust store marks as revoked.
    Revoked {
        /// The revoked signer's fingerprint.
        fingerprint: String,
    },
    /// The trust store already holds this fingerprint.
    AlreadyTrusted {
        /// The fingerprint that is already trusted.
        fingerprint: String,
    },
    /// The trust store does not hold this fingerprint.
    UnknownKey {
        /// The fingerprint that is not trusted.
        fingerprint: String,
    },
    /// The trust store already marks this fingerprint as revoked.
    AlreadyRevoked {
        /// The fingerprint that is already revoked.
        fingerprint: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::TooLarge { what, limit, found } => write!(
                f,
                "the {what} is {found} bytes, above the {limit}-byte limit"
            ),
            Error::Key(message) => write!(f, "signing key: {message}"),
            Error::Signing(message) => write!(f, "signing: {message}"),
            Error::Certificate(message) => write!(f, "certificate: {message}"),
            Error::Signature(message) => write!(f, "signature: {message}"),
            Error::Trust(message) => write!(f, "trust store: {message}"),
            Error::Cjson(error) => write!(f, "trust store CJSON: {error}"),
            Error::NotSignedByCertificate => {
                write!(
                    f,
                    "the signature file holds no signature by this certificate"
                )
            }
            Error::Untrusted => write!(f, "no signature is made by a trusted signer"),
            Error::PolicyNotMet {
                fingerprint,
                algorithms,
            } => write!(
                f,
                "the signer {fingerprint} signed with algorithm(s) [{}], \
                 not every algorithm the policy requires",
                algorithms.join(", ")
            ),
            Error::NotAccepted { signed } => {
                let signers: Vec<String> = signed
                    .iter()
                    .map(|(fingerprint, algorithms)| {
                        format!("{fingerprint} ({})", algorithms.join(", "))
                    })
                    .collect();
                write!(
                    f,
                    "the signatures of [{}] do not satisfy the verification policy",
                    signers.join("; ")
                )
            }
            Error::StatementInvalid { epoch, reason } => {
                write!(f, "the trust statement at epoch {epoch}: {reason}")
            }
            Error::Revoked { fingerprint } => {
                write!(f, "the signer {fingerprint} is revoked")
            }
            Error::TooOld { created, newest } => write!(
                f,
                "the signature was made at {created}, more than {} days before the newest accepted volume ({newest})",
                MAX_AGE.as_hours() / 24
            ),
            Error::AlreadyTrusted { fingerprint } => {
                write!(f, "the signer {fingerprint} is already trusted")
            }
            Error::UnknownKey { fingerprint } => {
                write!(f, "the signer {fingerprint} is not in the trust store")
            }
            Error::AlreadyRevoked { fingerprint } => {
                write!(f, "the signer {fingerprint} is already revoked")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Cjson(error) => Some(error),
            Error::TooLarge { .. }
            | Error::Key(_)
            | Error::Signing(_)
            | Error::Certificate(_)
            | Error::Signature(_)
            | Error::Trust(_)
            | Error::NotSignedByCertificate
            | Error::TooOld { .. }
            | Error::Untrusted
            | Error::PolicyNotMet { .. }
            | Error::NotAccepted { .. }
            | Error::StatementInvalid { .. }
            | Error::Revoked { .. }
            | Error::AlreadyTrusted { .. }
            | Error::UnknownKey { .. }
            | Error::AlreadyRevoked { .. } => None,
        }
    }
}

impl From<cjson::Error> for Error {
    fn from(error: cjson::Error) -> Self {
        Error::Cjson(error)
    }
}

/// What one certificate's valid signatures over one document proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verification {
    /// The signer's v6 fingerprint, as lowercase hexadecimal.
    pub fingerprint: String,
    /// The decimal algorithm ids (RFC 9580 §9.1) of the signatures that
    /// verified, sorted and without duplicates. Algorithm 30 is
    /// `ML-DSA-65+Ed25519`.
    pub algorithms: Vec<String>,
    /// The creation time of the newest signature that verified. The signer
    /// chooses it (protocol §9.2), so it bounds replay through
    /// [`check_age`], nothing more.
    pub created: Timestamp,
}

/// Refuse a signature created more than [`MAX_AGE`] before
/// `newest_accepted`, the creation time of the newest volume the site has
/// accepted (protocol §9.2).
///
/// Expiry is not a security boundary, since a stolen key can backdate its
/// signatures; this only bounds how far back a replay can reach.
///
/// # Errors
/// Returns [`Error::TooOld`] for a signature beyond the bound.
pub fn check_age(created: Timestamp, newest_accepted: Option<Timestamp>) -> Result<(), Error> {
    match newest_accepted {
        Some(newest) if newest.duration_since(created) > MAX_AGE => {
            Err(Error::TooOld { created, newest })
        }
        _ => Ok(()),
    }
}

/// The secret half of an `OpenPGP` v6 certificate: an `ML-DSA-65+Ed25519`
/// primary key that signs.
pub struct SigningKey {
    key: SignedSecretKey,
}

impl fmt::Debug for SigningKey {
    // Shows the fingerprint only: a debug print must not leak secret key
    // material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey")
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

impl SigningKey {
    /// Generate a v6 signing key with the given user id.
    ///
    /// The primary key is `ML-DSA-65+Ed25519` (algorithm 30), can sign and
    /// certify, and carries no subkeys and no passphrase (DESIGN §4): the
    /// secret key belongs on a signing host, ideally in a hardware module.
    ///
    /// # Errors
    /// Returns an error if `rPGP` cannot build, generate or self-sign the key.
    pub fn generate(user_id: &str) -> Result<Self, Error> {
        Self::generate_with(user_id, false)
    }

    /// Generate a v6 signing key as [`SigningKey::generate`] does, with an
    /// `SLH-DSA-SHAKE-128s` signing subkey (algorithm 32) for the hash-only
    /// hedge (protocol §9.1): [`SigningKey::sign_detached`] then signs with
    /// both keys.
    ///
    /// # Errors
    /// As [`SigningKey::generate`].
    pub fn generate_hedged(user_id: &str) -> Result<Self, Error> {
        Self::generate_with(user_id, true)
    }

    /// Generate a v6 `Ed25519` signing key (algorithm 27), for the interop
    /// tests whose verifier lacks `ML-DSA` (apt's `sqv` 1.3, B10). `agm`
    /// never makes such a key for itself: the feature that offers this is
    /// enabled by tests only.
    ///
    /// # Errors
    /// As [`SigningKey::generate`].
    #[cfg(feature = "interop-keys")]
    pub fn generate_interop(user_id: &str) -> Result<Self, Error> {
        Self::generate_of(user_id, false, KeyType::Ed25519)
    }

    fn generate_with(user_id: &str, hedge: bool) -> Result<Self, Error> {
        Self::generate_of(user_id, hedge, KeyType::MlDsa65Ed25519)
    }

    fn generate_of(user_id: &str, hedge: bool, key_type: KeyType) -> Result<Self, Error> {
        let mut builder = SecretKeyParamsBuilder::default();
        builder
            .version(KeyVersion::V6)
            .key_type(key_type)
            .can_sign(true)
            .can_certify(true)
            .primary_user_id(user_id.to_string());
        if hedge {
            builder.subkey(
                SubkeyParamsBuilder::default()
                    .version(KeyVersion::V6)
                    .key_type(KeyType::SlhDsaShake128s)
                    .can_sign(true)
                    .build()
                    .map_err(|error| Error::Key(format!("subkey parameters: {error}")))?,
            );
        }
        let params = builder
            .build()
            .map_err(|error| Error::Key(format!("key parameters: {error}")))?;
        let key = params
            .generate(rand::thread_rng())
            .map_err(|error| Error::Key(format!("generating the key: {error}")))?;
        key.verify_bindings()
            .map_err(|error| Error::Key(format!("the new key does not verify: {error}")))?;
        Ok(Self { key })
    }

    /// Parse a secret key from ASCII armor.
    ///
    /// The key must be a v6 key, and its self-signatures must verify, so a
    /// corrupted or truncated key file is refused instead of signing.
    ///
    /// # Errors
    /// Returns an error if the armor does not parse, the key is not v6, or its
    /// bindings do not verify.
    pub fn from_armored(text: &str) -> Result<Self, Error> {
        let (key, _headers) = SignedSecretKey::from_string(text)
            .map_err(|error| Error::Key(format!("parsing the key: {error}")))?;
        let version = key.version();
        if version != KeyVersion::V6 {
            return Err(Error::Key(format!("the key is {version:?}, not V6")));
        }
        key.verify_bindings()
            .map_err(|error| Error::Key(format!("the key does not verify: {error}")))?;
        Ok(Self { key })
    }

    /// Serialise the secret key as ASCII armor.
    ///
    /// # Errors
    /// Returns an error if `rPGP` cannot write the key.
    pub fn to_armored(&self) -> Result<String, Error> {
        self.key
            .to_armored_string(ArmorOptions::default())
            .map_err(|error| Error::Key(format!("armoring the key: {error}")))
    }

    /// Serialise the certificate (the public key) as ASCII armor.
    ///
    /// This is the `signer.pgp` of the bootstrap medium (protocol §9.4); the
    /// offline side confirms [`SigningKey::fingerprint`] out of band before it
    /// adds the certificate to the trust store.
    ///
    /// # Errors
    /// Returns an error if `rPGP` cannot write the certificate.
    pub fn certificate_armored(&self) -> Result<String, Error> {
        self.key
            .to_public_key()
            .to_armored_string(ArmorOptions::default())
            .map_err(|error| Error::Certificate(format!("armoring the certificate: {error}")))
    }

    /// The v6 fingerprint as lowercase hexadecimal.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        self.key.fingerprint().to_string()
    }

    /// Sign `text` as a cleartext-signed message, the form of apt's
    /// `InRelease`, with the primary key only.
    ///
    /// For test archives (B4's synthetic suite, B9's shrunk suite): what
    /// [`upstream::verify_cleartext`] reads back.
    ///
    /// # Errors
    /// [`Error::Signing`] when signing or armoring fails.
    pub fn sign_cleartext(&self, text: &str) -> Result<String, Error> {
        pgp::composed::CleartextSignedMessage::sign(
            rand::thread_rng(),
            text,
            &self.key.primary_key,
            &Password::empty(),
        )
        .and_then(|message| message.to_armored_string(ArmorOptions::default()))
        .map_err(|error| Error::Signing(format!("signing the text: {error}")))
    }

    /// Sign the exact bytes with a binary detached signature.
    ///
    /// The result is the binary `OpenPGP` signature packet that `volume.json.sig`
    /// holds (protocol §9.1). It is not armored.
    ///
    /// # Errors
    /// Returns an error if `rPGP` cannot sign the bytes.
    pub fn sign_detached(&self, bytes: &[u8]) -> Result<Vec<u8>, Error> {
        let hash = self.key.primary_key.public_params().hash_alg();
        let signature = DetachedSignature::sign_binary_data(
            rand::thread_rng(),
            &self.key.primary_key,
            &Password::empty(),
            hash,
            bytes,
        )
        .map_err(|error| Error::Signing(format!("signing the bytes: {error}")))?;
        let mut file = signature
            .to_bytes()
            .map_err(|error| Error::Signing(format!("writing the signature: {error}")))?;
        // The hedge: an SLH-DSA signing subkey signs too, into the same
        // file (protocol §9.1).
        for subkey in self.hedge_subkeys() {
            let hash = subkey.public_params().hash_alg();
            let signature = DetachedSignature::sign_binary_data(
                rand::thread_rng(),
                subkey,
                &Password::empty(),
                hash,
                bytes,
            )
            .map_err(|error| Error::Signing(format!("signing with the subkey: {error}")))?;
            file.extend(
                signature
                    .to_bytes()
                    .map_err(|error| Error::Signing(format!("writing the signature: {error}")))?,
            );
        }
        Ok(file)
    }

    /// Whether the key holds an `SLH-DSA-SHAKE-128s` signing subkey.
    #[must_use]
    pub fn is_hedged(&self) -> bool {
        self.hedge_subkeys().next().is_some()
    }

    fn hedge_subkeys(&self) -> impl Iterator<Item = &pgp::packet::SecretSubkey> {
        self.key
            .secret_subkeys
            .iter()
            .filter(|subkey| {
                subkey.key.algorithm()
                    == pgp::crypto::public_key::PublicKeyAlgorithm::SlhDsaShake128s
                    && subkey
                        .signatures
                        .iter()
                        .any(|binding| binding.key_flags().sign())
            })
            .map(|subkey| &subkey.key)
    }
}

/// Verify a signature file over the exact bytes with one armored certificate.
///
/// The signature file may hold several concatenated signature packets
/// (protocol §9.1). Every packet the certificate issued must verify over
/// `bytes`; packets by other signers are not this certificate's business and
/// are ignored. At least one packet must be the certificate's, otherwise the
/// result is [`Error::NotSignedByCertificate`]. The certificate's
/// self-signatures are verified too.
///
/// `required` lists the algorithm ids the verification policy requires, which
/// callers take from [`REQUIRED_ALGORITHMS`]. The algorithms a packet declares
/// are part of the signed data, so they cannot be forged, but they must be
/// checked: a trusted certificate that signs with another algorithm must not
/// satisfy a policy that requires algorithm 30 (protocol §9.2).
///
/// # Errors
/// Returns [`Error::TooLarge`] for a signature file above [`MAX_SIGNATURE`] or
/// a certificate above [`MAX_CERTIFICATE`], [`Error::Certificate`] for a
/// certificate that does not parse or does not verify,
/// [`Error::Signature`] for a signature file that does not parse or a
/// signature that does not verify, [`Error::NotSignedByCertificate`] when the
/// certificate issued none of the signatures, and [`Error::PolicyNotMet`] when
/// the signatures of the certificate do not report every algorithm in
/// `required`.
pub fn verify_detached(
    signature: &[u8],
    bytes: &[u8],
    certificate_armored: &str,
    required: &[u8],
) -> Result<Verification, Error> {
    let packets = parse_signatures(signature)?;
    let certificate = parse_certificate(certificate_armored)?;
    let mut seen = BTreeSet::new();
    let mut created = Timestamp::UNIX_EPOCH;
    for packet in &packets {
        if let Some((algorithm, at)) =
            verify_signature(packet, &certificate, &Content::Bytes(bytes))?
        {
            seen.insert(algorithm);
            created = created.max(at);
        }
    }
    if seen.is_empty() {
        return Err(Error::NotSignedByCertificate);
    }
    let fingerprint = certificate.fingerprint().to_string();
    check_required(&fingerprint, &seen, required)?;
    Ok(Verification {
        fingerprint,
        algorithms: seen.iter().map(ToString::to_string).collect(),
        created,
    })
}

/// What a volume's signatures proved under the verification policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepted {
    /// The signers the satisfied `accept` entry counted, by fingerprint.
    pub signers: Vec<Verification>,
    /// The newest creation time among their signatures, for the site's
    /// `newest-signature` (protocol §9.2).
    pub created: Timestamp,
}

/// Verify a volume's signature file against the trust store, the groups
/// and the policy (protocol §9.1, §9.2).
///
/// Every packet that names a trusted key must verify over `volume_json`,
/// so a forged packet fails the whole check instead of being skipped; a
/// packet by an unknown key is ignored. Then the signers that count are
/// those not revoked whose signatures are within [`MAX_AGE`] of
/// `newest_accepted` (each signature is checked at its own creation time),
/// and the policy must hold over them.
///
/// # Errors
/// Returns [`Error::TooLarge`] or [`Error::Signature`] as [`verify_detached`]
/// does, [`Error::Trust`] or [`Error::Certificate`] when a stored certificate
/// is unusable, [`Error::Untrusted`] when no trusted signer signed,
/// [`Error::Revoked`] when only revoked signers did, [`Error::TooOld`] when
/// the policy would hold but for signatures beyond the age bound, and
/// [`Error::NotAccepted`] when it does not hold.
pub fn verify_volume(
    signature: &[u8],
    volume_json: &[u8],
    trust: &TrustStore,
    groups: &Groups,
    policy: &Policy,
    newest_accepted: Option<Timestamp>,
) -> Result<Accepted, Error> {
    accept_volume(
        signature,
        &Content::Bytes(volume_json),
        trust,
        groups,
        policy,
        newest_accepted,
    )
}

/// [`verify_volume`] over the file at `volume_json`, read as a stream once
/// per signature checked, so a manifest of any size is never held (R74).
/// The caller passes a copy no one else writes, such as the site's staged
/// one: each pass reads it again.
///
/// # Errors
/// As [`verify_volume`], and [`Error::Signature`] when the file cannot be
/// read.
pub fn verify_volume_file(
    signature: &[u8],
    volume_json: &std::path::Path,
    trust: &TrustStore,
    groups: &Groups,
    policy: &Policy,
    newest_accepted: Option<Timestamp>,
) -> Result<Accepted, Error> {
    accept_volume(
        signature,
        &Content::File(volume_json),
        trust,
        groups,
        policy,
        newest_accepted,
    )
}

/// What a signature covers: bytes in memory, or a file read as a stream.
enum Content<'a> {
    Bytes(&'a [u8]),
    File(&'a std::path::Path),
}

impl Content<'_> {
    /// Whether `signature` verifies over the content with `key`: `Ok(false)`
    /// when it does not, an error when the file cannot be read, which is
    /// not the signature's fault.
    fn verifies(
        &self,
        signature: &DetachedSignature,
        key: &impl pgp::types::VerifyingKey,
    ) -> Result<Result<(), pgp::errors::Error>, Error> {
        match self {
            Content::Bytes(bytes) => Ok(signature.verify(key, bytes)),
            Content::File(path) => {
                let file = std::fs::File::open(path).map_err(|error| {
                    Error::Signature(format!("reading {}: {error}", path.display()))
                })?;
                let mut reader = Watched {
                    inner: BufReader::with_capacity(1 << 16, file),
                    failed: None,
                };
                let outcome = signature.signature.verify(key, &mut reader);
                match reader.failed {
                    Some(error) => Err(Error::Signature(format!(
                        "reading {}: {error}",
                        path.display()
                    ))),
                    None => Ok(outcome),
                }
            }
        }
    }
}

/// A reader that keeps its first error, so a failed read is told apart
/// from a signature that does not verify.
struct Watched<R> {
    inner: R,
    failed: Option<std::io::Error>,
}

impl<R: std::io::Read> std::io::Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(error) => {
                let message = error.to_string();
                if self.failed.is_none() {
                    self.failed = Some(error);
                }
                Err(std::io::Error::other(message))
            }
        }
    }
}

/// [`verify_volume`] over either kind of content.
fn accept_volume(
    signature: &[u8],
    volume_json: &Content<'_>,
    trust: &TrustStore,
    groups: &Groups,
    policy: &Policy,
    newest_accepted: Option<Timestamp>,
) -> Result<Accepted, Error> {
    let hits = signer_hits(signature, volume_json, trust)?;
    if hits.is_empty() {
        return Err(Error::Untrusted);
    }
    let current: Vec<&SignerHit> = hits.values().filter(|hit| !hit.revoked).collect();
    let Some(first) = current.first() else {
        let revoked = hits.values().next().map(|hit| hit.fingerprint.clone());
        return Err(Error::Revoked {
            fingerprint: revoked.unwrap_or_default(),
        });
    };
    let mut fresh = BTreeMap::new();
    let mut all = BTreeMap::new();
    let mut too_old = None;
    for hit in &current {
        all.insert(hit.fingerprint.clone(), hit.algorithms.clone());
        match check_age(hit.created, newest_accepted) {
            Ok(()) => {
                fresh.insert(hit.fingerprint.clone(), hit.algorithms.clone());
            }
            Err(error) => too_old = Some(error),
        }
    }
    if let Some(counted) = policy.satisfied_by(groups, &fresh) {
        let signers: Vec<Verification> = counted
            .iter()
            .filter_map(|fingerprint| hits.get(fingerprint))
            .map(SignerHit::verification)
            .collect();
        let created = signers
            .iter()
            .map(|signer| signer.created)
            .max()
            .unwrap_or(first.created);
        return Ok(Accepted { signers, created });
    }
    if let Some(error) = too_old
        && policy.satisfied_by(groups, &all).is_some()
    {
        return Err(error);
    }
    Err(Error::NotAccepted {
        signed: current
            .iter()
            .map(|hit| {
                (
                    hit.fingerprint.clone(),
                    hit.algorithms.iter().map(ToString::to_string).collect(),
                )
            })
            .collect(),
    })
}

/// Verify that one trusted, non-revoked signer signed the volume with every
/// algorithm in `required`: [`verify_volume`] under the policy
/// `{ signers: 1, algorithms: required }`, without the age bound, which
/// callers apply with [`check_age`].
///
/// # Errors
/// As [`verify_volume`], except that a single signer whose signatures lack
/// an algorithm in `required` is [`Error::PolicyNotMet`].
pub fn verify_volume_signature(
    signature: &[u8],
    volume_json: &[u8],
    trust: &TrustStore,
    required: &[u8],
) -> Result<Verification, Error> {
    let policy = Policy {
        accept: vec![Accept {
            all: vec![Clause {
                group: None,
                signers: 1,
                algorithms: required.iter().copied().collect(),
            }],
        }],
    };
    match verify_volume(
        signature,
        volume_json,
        trust,
        &Groups::default(),
        &policy,
        None,
    ) {
        Ok(accepted) => accepted.signers.into_iter().next().ok_or(Error::Untrusted),
        Err(Error::NotAccepted { mut signed }) if !signed.is_empty() => {
            let (fingerprint, algorithms) = signed.remove(0);
            Err(Error::PolicyNotMet {
                fingerprint,
                algorithms,
            })
        }
        Err(error) => Err(error),
    }
}

/// Every trusted signer with a valid signature in `signature` over
/// `volume_json`, by fingerprint.
fn signer_hits(
    signature: &[u8],
    volume_json: &Content<'_>,
    trust: &TrustStore,
) -> Result<BTreeMap<String, SignerHit>, Error> {
    let packets = parse_signatures(signature)?;
    let mut known = Vec::with_capacity(trust.entries.len());
    for entry in trust.entries.values() {
        known.push((entry, parse_certificate(&entry.certificate_armored)?));
    }
    let mut hits: BTreeMap<String, SignerHit> = BTreeMap::new();
    for packet in &packets {
        for (entry, certificate) in &known {
            let Some((algorithm, at)) = verify_signature(packet, certificate, volume_json)? else {
                continue;
            };
            let hit = hits
                .entry(entry.fingerprint.clone())
                .or_insert_with(|| SignerHit {
                    fingerprint: entry.fingerprint.clone(),
                    revoked: entry.revoked_at.is_some(),
                    algorithms: BTreeSet::new(),
                    created: Timestamp::UNIX_EPOCH,
                });
            hit.algorithms.insert(algorithm);
            hit.created = hit.created.max(at);
        }
    }
    Ok(hits)
}

/// What the signatures by one trusted signer proved.
struct SignerHit {
    /// The signer's fingerprint.
    fingerprint: String,
    /// Whether the trust store marks the signer as revoked.
    revoked: bool,
    /// The algorithms of the signatures that verified.
    algorithms: BTreeSet<u8>,
    /// The newest creation time among them.
    created: Timestamp,
}

impl SignerHit {
    fn verification(&self) -> Verification {
        Verification {
            fingerprint: self.fingerprint.clone(),
            algorithms: self.algorithms.iter().map(ToString::to_string).collect(),
            created: self.created,
        }
    }
}

/// Reject an accepted signature that does not report every required algorithm.
///
/// `reported` holds the algorithm ids of the signatures of one signer that
/// verified. The algorithm sits inside the signed packet, so it is authentic,
/// but it is the signer's choice: without this check a trusted certificate that
/// signs with algorithm 27 (`Ed25519`) would satisfy a policy that requires
/// algorithm 30 (protocol §9.2).
fn check_required(
    fingerprint: &str,
    reported: &BTreeSet<u8>,
    required: &[u8],
) -> Result<(), Error> {
    if required
        .iter()
        .all(|algorithm| reported.contains(algorithm))
    {
        return Ok(());
    }
    Err(Error::PolicyNotMet {
        fingerprint: fingerprint.to_string(),
        algorithms: reported.iter().map(ToString::to_string).collect(),
    })
}

/// Parse a signature file, enforcing [`MAX_SIGNATURE`].
fn parse_signatures(signature: &[u8]) -> Result<Vec<DetachedSignature>, Error> {
    check_size("signature", signature.len(), MAX_SIGNATURE)?;
    let parsed = DetachedSignature::from_bytes_many(BufReader::new(signature))
        .map_err(|error| Error::Signature(format!("parsing the file: {error}")))?;
    let mut packets = Vec::new();
    for packet in parsed {
        let packet =
            packet.map_err(|error| Error::Signature(format!("parsing the file: {error}")))?;
        packets.push(packet);
    }
    if packets.is_empty() {
        return Err(Error::Signature(
            "the file holds no signature packet".to_string(),
        ));
    }
    Ok(packets)
}

/// Parse a v6 certificate, enforcing [`MAX_CERTIFICATE`].
fn parse_certificate(certificate_armored: &str) -> Result<SignedPublicKey, Error> {
    check_size("certificate", certificate_armored.len(), MAX_CERTIFICATE)?;
    let (certificate, _headers) = SignedPublicKey::from_string(certificate_armored)
        .map_err(|error| Error::Certificate(format!("parsing: {error}")))?;
    let version = certificate.version();
    if version != KeyVersion::V6 {
        return Err(Error::Certificate(format!(
            "the key is {version:?}, not V6"
        )));
    }
    certificate
        .verify_bindings()
        .map_err(|error| Error::Certificate(format!("self-signatures do not verify: {error}")))?;
    Ok(certificate)
}

/// Verify one signature packet against one certificate.
///
/// Returns the signature's algorithm when it is the certificate's and
/// verifies, `None` when the packet belongs to another signer, and an error
/// when the packet names the certificate but does not verify over the bytes.
fn verify_signature(
    signature: &DetachedSignature,
    certificate: &SignedPublicKey,
    content: &Content<'_>,
) -> Result<Option<(u8, Timestamp)>, Error> {
    let packet = &signature.signature;
    let issuer_fingerprints = packet.issuer_fingerprint();
    let issuer_key_ids = packet.issuer_key_id();
    let named = issuer_fingerprints
        .iter()
        .any(|fingerprint| **fingerprint == certificate.fingerprint())
        || issuer_key_ids
            .iter()
            .any(|key_id| **key_id == certificate.legacy_key_id());
    let unattributed = issuer_fingerprints.is_empty() && issuer_key_ids.is_empty();
    if !named {
        // A signing subkey of the certificate, such as the hedge's
        // SLH-DSA key, signs for its primary signer (protocol §9.1). Its
        // binding was verified with the certificate.
        for subkey in &certificate.public_subkeys {
            let by_subkey = issuer_fingerprints
                .iter()
                .any(|fingerprint| **fingerprint == subkey.key.fingerprint())
                || issuer_key_ids
                    .iter()
                    .any(|key_id| **key_id == subkey.key.legacy_key_id());
            if !by_subkey && !unattributed {
                continue;
            }
            if !subkey
                .signatures
                .iter()
                .any(|binding| binding.key_flags().sign())
            {
                if by_subkey {
                    return Err(Error::Signature(
                        "made by a subkey that may not sign".to_string(),
                    ));
                }
                continue;
            }
            match content.verifies(signature, &subkey.key)? {
                Ok(()) => return signed_by(packet).map(Some),
                Err(error) if by_subkey => {
                    return Err(Error::Signature(format!("does not verify: {error}")));
                }
                Err(_) => {}
            }
        }
    }
    if !named && !unattributed {
        return Ok(None);
    }
    match content.verifies(signature, certificate)? {
        Ok(()) => signed_by(packet).map(Some),
        Err(error) if named => Err(Error::Signature(format!("does not verify: {error}"))),
        Err(_) => Ok(None),
    }
}

/// The algorithm and creation time of a signature packet that verified.
fn signed_by(packet: &pgp::packet::Signature) -> Result<(u8, Timestamp), Error> {
    let algorithm = packet
        .config()
        .map(|config| u8::from(config.pub_alg))
        .ok_or_else(|| Error::Signature("the signature version is unknown".to_string()))?;
    let created = packet
        .created()
        .ok_or_else(|| Error::Signature("the signature has no creation time".to_string()))?;
    let created = Timestamp::try_from(std::time::SystemTime::from(created))
        .map_err(|error| Error::Signature(format!("creation time: {error}")))?;
    Ok((algorithm, created))
}

/// One trusted signer of the trust store (protocol §9.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedKey {
    /// The signer's v6 fingerprint, as 64 lowercase hexadecimal characters.
    pub fingerprint: String,
    /// The signer's certificate, ASCII armored.
    pub certificate_armored: String,
    /// A local label for the operator, for example the site that holds the key.
    pub label: String,
    /// When the operator added the key, as RFC 3339 UTC.
    pub added_at: String,
    /// When the key was revoked, as RFC 3339 UTC, or `None` while it is
    /// trusted. A revoked key stays in the store, so the revocation survives a
    /// round trip and only an operator can undo it.
    pub revoked_at: Option<String>,
}

impl TrustedKey {
    /// Build an entry from an armored certificate.
    ///
    /// The fingerprint is computed from the certificate; the operator confirms
    /// it out of band (protocol §9.4) and the caller passes `label` and
    /// `added_at`, so the crate never reads a clock.
    ///
    /// # Errors
    /// Returns an error for a certificate above [`MAX_CERTIFICATE`], a
    /// certificate that does not parse or verify, an empty label, or an
    /// `added_at` that is not RFC 3339 UTC.
    pub fn from_certificate(
        certificate_armored: &str,
        label: &str,
        added_at: &str,
    ) -> Result<Self, Error> {
        let certificate = parse_certificate(certificate_armored)?;
        let key = Self {
            fingerprint: certificate.fingerprint().to_string(),
            certificate_armored: certificate_armored.to_string(),
            label: label.to_string(),
            added_at: added_at.to_string(),
            revoked_at: None,
        };
        key.validate_fields()?;
        Ok(key)
    }

    /// Check everything but the certificate, which was just parsed.
    fn validate_fields(&self) -> Result<(), Error> {
        if !is_fingerprint(&self.fingerprint) {
            return Err(Error::Trust(format!(
                "the fingerprint {:?} is not {FINGERPRINT_LEN} lowercase hexadecimal characters",
                self.fingerprint
            )));
        }
        if self.label.is_empty() {
            return Err(Error::Trust("the label is empty".to_string()));
        }
        if !is_rfc3339_utc(&self.added_at) {
            return Err(Error::Trust(format!(
                "added_at {:?} is not RFC 3339 UTC",
                self.added_at
            )));
        }
        if let Some(revoked_at) = &self.revoked_at
            && !is_rfc3339_utc(revoked_at)
        {
            return Err(Error::Trust(format!(
                "revoked_at {revoked_at:?} is not RFC 3339 UTC"
            )));
        }
        Ok(())
    }

    /// Check the entry, including that the certificate is the fingerprint's.
    fn validate(&self) -> Result<(), Error> {
        self.validate_fields()?;
        let certificate = parse_certificate(&self.certificate_armored)?;
        if certificate.fingerprint().to_string() != self.fingerprint {
            return Err(Error::Trust(format!(
                "the certificate is not the key {:?}",
                self.fingerprint
            )));
        }
        Ok(())
    }

    /// The JSON object of this entry.
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("added_at".to_string(), Value::String(self.added_at.clone()));
        object.insert(
            "certificate".to_string(),
            Value::String(self.certificate_armored.clone()),
        );
        object.insert(
            "fingerprint".to_string(),
            Value::String(self.fingerprint.clone()),
        );
        object.insert("label".to_string(), Value::String(self.label.clone()));
        let revoked_at = self
            .revoked_at
            .as_ref()
            .map_or(Value::Null, |text| Value::String(text.clone()));
        object.insert("revoked_at".to_string(), revoked_at);
        Value::Object(object)
    }

    /// Parse one entry of the `keys` array.
    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(Error::Trust(format!("{path} must be an object")));
        };
        check_fields(object, &TRUSTED_KEY_FIELDS, path)?;
        let revoked_at = match object.get("revoked_at") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(Error::Trust(format!(
                    "{path}.revoked_at must be a string or null"
                )));
            }
        };
        let key = Self {
            fingerprint: string_field(object, "fingerprint", path)?,
            certificate_armored: string_field(object, "certificate", path)?,
            label: string_field(object, "label", path)?,
            added_at: string_field(object, "added_at", path)?,
            revoked_at,
        };
        key.validate()?;
        Ok(key)
    }
}

/// The fields of one entry of the trust store document.
const TRUSTED_KEY_FIELDS: [&str; 5] = [
    "fingerprint",
    "certificate",
    "label",
    "added_at",
    "revoked_at",
];

/// The fields of the trust store document.
const TRUST_FIELDS: [&str; 3] = ["agm", "epoch", "keys"];

/// The offline trust store (protocol §9.2), the `trust/1` index over
/// `trust/signers/`, `trust/groups.json` and `trust/policy.json`.
///
/// Entries are keyed and sorted by fingerprint. [`TrustStore::to_cjson`] and
/// [`TrustStore::from_cjson`] read and write the `trust/1` document strictly:
/// unknown fields, a wrong format tag, a missing epoch or one that is not a
/// non-negative integer, a wrong type and an entry whose certificate is not its
/// fingerprint are errors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustStore {
    /// The current epoch of the trust chain (protocol §9.3).
    epoch: u64,
    entries: BTreeMap<String, TrustedKey>,
}

impl TrustStore {
    /// An empty trust store at [`TRUST_EPOCH`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: TRUST_EPOCH,
            entries: BTreeMap::new(),
        }
    }

    /// The current epoch of the store (protocol §9.3).
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Move the store to `epoch`, as a trust statement applies (protocol
    /// §9.3).
    pub fn set_epoch(&mut self, epoch: u64) {
        self.epoch = epoch;
    }

    /// Add a signer.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] when the entry is invalid or its certificate is
    /// not its fingerprint, and [`Error::AlreadyTrusted`] when the fingerprint
    /// is already in the store (including a revoked entry: revocation is
    /// undone by hand, not by adding the key again).
    /// Returns [`Error::TooLarge`] for a certificate above
    /// [`MAX_CERTIFICATE`].
    pub fn add(&mut self, key: TrustedKey) -> Result<(), Error> {
        key.validate()?;
        match self.entries.entry(key.fingerprint.clone()) {
            Entry::Occupied(occupied) => Err(Error::AlreadyTrusted {
                fingerprint: occupied.key().clone(),
            }),
            Entry::Vacant(vacant) => {
                vacant.insert(key);
                Ok(())
            }
        }
    }

    /// Revoke a signer (protocol §9.3).
    ///
    /// The entry stays in the store with `revoked_at` set, so the store still
    /// names the key while [`verify_volume_signature`] refuses it. The caller
    /// passes the time, since the crate reads no clock.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] when `revoked_at` is not RFC 3339 UTC,
    /// [`Error::UnknownKey`] when the fingerprint is not in the store, and
    /// [`Error::AlreadyRevoked`] when it is revoked already.
    pub fn revoke(&mut self, fingerprint: &str, revoked_at: &str) -> Result<(), Error> {
        if !is_rfc3339_utc(revoked_at) {
            return Err(Error::Trust(format!(
                "revoked_at {revoked_at:?} is not RFC 3339 UTC"
            )));
        }
        let Some(entry) = self.entries.get_mut(fingerprint) else {
            return Err(Error::UnknownKey {
                fingerprint: fingerprint.to_string(),
            });
        };
        if entry.revoked_at.is_some() {
            return Err(Error::AlreadyRevoked {
                fingerprint: fingerprint.to_string(),
            });
        }
        entry.revoked_at = Some(revoked_at.to_string());
        Ok(())
    }

    /// The entry for a fingerprint, if it is in the store.
    #[must_use]
    pub fn get(&self, fingerprint: &str) -> Option<&TrustedKey> {
        self.entries.get(fingerprint)
    }

    /// The fingerprints of every entry, revoked ones included, sorted.
    #[must_use]
    pub fn fingerprints(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }

    /// Serialise the store as a `trust/1` CJSON document.
    ///
    /// Entries are emitted sorted by fingerprint and revoked ones keep their
    /// `revoked_at` field; `epoch` is the store's current epoch.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] for an invalid entry, [`Error::Certificate`]
    /// for an unusable certificate, [`Error::TooLarge`] for a certificate
    /// above [`MAX_CERTIFICATE`], and [`Error::Cjson`] when the values are not
    /// CJSON.
    pub fn to_cjson(&self) -> Result<String, Error> {
        let mut keys = Vec::with_capacity(self.entries.len());
        for entry in self.entries.values() {
            entry.validate()?;
            keys.push(entry.to_value());
        }
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(TRUST_FORMAT.to_string()));
        object.insert("epoch".to_string(), Value::from(self.epoch));
        object.insert("keys".to_string(), Value::Array(keys));
        Ok(cjson::to_cjson(&Value::Object(object))?)
    }

    /// Parse a `trust/1` CJSON document strictly.
    ///
    /// # Errors
    /// Returns [`Error::Cjson`] when the text is not CJSON, [`Error::Trust`]
    /// for a wrong format tag, a missing or unknown field, an `epoch` that is
    /// not a non-negative integer, a wrong type, a duplicate fingerprint or an
    /// entry whose certificate is not its fingerprint, [`Error::Certificate`]
    /// for an unusable certificate, [`Error::TooLarge`] for a certificate above
    /// [`MAX_CERTIFICATE`], and [`Error::AlreadyTrusted`] for a duplicate
    /// fingerprint.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        let value = cjson::from_cjson(text)?;
        let Value::Object(object) = value else {
            return Err(Error::Trust(
                "the trust store must be a JSON object".to_string(),
            ));
        };
        check_fields(&object, &TRUST_FIELDS, "")?;
        let format = string_field(&object, "agm", "")?;
        if format != TRUST_FORMAT {
            return Err(Error::Trust(format!(
                "the format {format:?} is not {TRUST_FORMAT:?}"
            )));
        }
        let epoch = integer_field(&object, "epoch", "")?;
        let items = match object.get("keys") {
            Some(Value::Array(items)) => items,
            Some(_) => {
                return Err(Error::Trust("keys must be an array".to_string()));
            }
            None => return Err(Error::Trust("keys is missing".to_string())),
        };
        let mut store = Self {
            epoch,
            entries: BTreeMap::new(),
        };
        for (index, item) in items.iter().enumerate() {
            store.add(TrustedKey::from_value(item, &format!("keys[{index}]"))?)?;
        }
        Ok(store)
    }
}

/// Reject an input above `limit` bytes.
pub(crate) fn check_size(what: &'static str, found: usize, limit: usize) -> Result<(), Error> {
    if found > limit {
        return Err(Error::TooLarge { what, limit, found });
    }
    Ok(())
}

/// Whether `text` is 64 lowercase hexadecimal characters.
fn is_fingerprint(text: &str) -> bool {
    text.len() == FINGERPRINT_LEN
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Reject unknown object fields.
fn check_fields(object: &Map<String, Value>, known: &[&str], path: &str) -> Result<(), Error> {
    for name in object.keys() {
        if !known.contains(&name.as_str()) {
            return Err(Error::Trust(format!(
                "{} is an unknown field",
                full_path(path, name)
            )));
        }
    }
    Ok(())
}

/// Read a string field.
fn string_field(object: &Map<String, Value>, name: &str, path: &str) -> Result<String, Error> {
    match object.get(name) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(Error::Trust(format!(
            "{} must be a string",
            full_path(path, name)
        ))),
        None => Err(Error::Trust(format!(
            "{} is missing",
            full_path(path, name)
        ))),
    }
}

/// Read a non-negative integer field.
fn integer_field(object: &Map<String, Value>, name: &str, path: &str) -> Result<u64, Error> {
    match object.get(name) {
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
            Error::Trust(format!(
                "{} must be a non-negative integer",
                full_path(path, name)
            ))
        }),
        Some(_) => Err(Error::Trust(format!(
            "{} must be an integer",
            full_path(path, name)
        ))),
        None => Err(Error::Trust(format!(
            "{} is missing",
            full_path(path, name)
        ))),
    }
}

/// The dotted path of a field, for error messages.
fn full_path(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}.{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDED_AT: &str = "2026-12-10T00:00:00Z";
    const REVOKED_AT: &str = "2026-12-11T00:00:00Z";
    const VOLUME: &[u8] =
        br#"{"agm":"volume/1","bundle":"20261210T0000Z-00000000","created":"2026-12-10T00:00:00Z"}"#;

    fn generate(user_id: &str) -> SigningKey {
        SigningKey::generate(user_id).unwrap()
    }

    fn certificate(key: &SigningKey) -> String {
        key.certificate_armored().unwrap()
    }

    fn signature(key: &SigningKey, bytes: &[u8]) -> Vec<u8> {
        key.sign_detached(bytes).unwrap()
    }

    fn trusted(key: &SigningKey, label: &str) -> TrustedKey {
        TrustedKey::from_certificate(&certificate(key), label, ADDED_AT).unwrap()
    }

    fn store_with(key: &SigningKey) -> TrustStore {
        let mut store = TrustStore::new();
        store.add(trusted(key, "bootstrap")).unwrap();
        store
    }

    /// Mint a v6 `Ed25519` key (algorithm 27) and its certificate with `rPGP`
    /// itself.
    ///
    /// [`SigningKey`] only makes and accepts algorithm-30 keys (protocol §9.1),
    /// so the test for the algorithm check needs a key of another algorithm
    /// from the `rPGP` builder.
    fn ed25519_v6(user_id: &str) -> (SignedSecretKey, String) {
        let params = SecretKeyParamsBuilder::default()
            .version(KeyVersion::V6)
            .key_type(KeyType::Ed25519)
            .can_sign(true)
            .can_certify(true)
            .primary_user_id(user_id.to_string())
            .build()
            .unwrap();
        let key = params.generate(rand::thread_rng()).unwrap();
        key.verify_bindings().unwrap();
        let certificate = key
            .to_public_key()
            .to_armored_string(ArmorOptions::default())
            .unwrap();
        (key, certificate)
    }

    /// Sign the bytes with the primary key of a test key made by
    /// [`ed25519_v6`].
    fn sign_with(key: &SignedSecretKey, bytes: &[u8]) -> Vec<u8> {
        let hash = key.primary_key.public_params().hash_alg();
        DetachedSignature::sign_binary_data(
            rand::thread_rng(),
            &key.primary_key,
            &Password::empty(),
            hash,
            bytes,
        )
        .unwrap()
        .to_bytes()
        .unwrap()
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = signature(&key, VOLUME);
        let verification =
            verify_detached(&signature, VOLUME, &certificate(&key), &REQUIRED_ALGORITHMS).unwrap();
        assert_eq!(verification.fingerprint, key.fingerprint());
        assert_eq!(verification.algorithms, vec!["30".to_string()]);
    }

    #[test]
    fn one_tampered_byte_is_rejected() {
        let key = generate("AGM Test <sign@example.com>");
        let mut volume = VOLUME.to_vec();
        let signature = signature(&key, &volume);
        volume[0] ^= 0x01;
        let error = verify_detached(
            &signature,
            &volume,
            &certificate(&key),
            &REQUIRED_ALGORITHMS,
        )
        .unwrap_err();
        assert!(matches!(error, Error::Signature(_)), "{error}");
    }

    #[test]
    fn another_certificate_is_rejected() {
        let signer = generate("Signer <signer@example.com>");
        let other = generate("Other <other@example.com>");
        let signature = signature(&signer, VOLUME);
        let error = verify_detached(
            &signature,
            VOLUME,
            &certificate(&other),
            &REQUIRED_ALGORITHMS,
        )
        .unwrap_err();
        assert_eq!(error, Error::NotSignedByCertificate);
    }

    #[test]
    fn oversized_signature_is_too_large() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = vec![0u8; 70 * 1024];
        let error = verify_detached(&signature, VOLUME, &certificate(&key), &REQUIRED_ALGORITHMS)
            .unwrap_err();
        assert!(
            matches!(
                error,
                Error::TooLarge {
                    what: "signature",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn oversized_certificate_is_too_large() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = signature(&key, VOLUME);
        let certificate = "A".repeat(MAX_CERTIFICATE + 1);
        let error =
            verify_detached(&signature, VOLUME, &certificate, &REQUIRED_ALGORITHMS).unwrap_err();
        assert!(
            matches!(
                error,
                Error::TooLarge {
                    what: "certificate",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn armored_key_roundtrips() {
        let key = generate("AGM Test <sign@example.com>");
        let parsed = SigningKey::from_armored(&key.to_armored().unwrap()).unwrap();
        assert_eq!(parsed.fingerprint(), key.fingerprint());
        let signature = signature(&parsed, VOLUME);
        verify_detached(&signature, VOLUME, &certificate(&key), &REQUIRED_ALGORITHMS).unwrap();
    }

    #[test]
    fn fingerprint_is_lowercase_hex() {
        let key = generate("AGM Test <sign@example.com>");
        let other = generate("Other <other@example.com>");
        let fingerprint = key.fingerprint();
        assert_eq!(fingerprint.len(), FINGERPRINT_LEN);
        assert!(
            fingerprint
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "{fingerprint}"
        );
        assert_ne!(fingerprint, other.fingerprint());
    }

    #[test]
    fn trust_store_cjson_roundtrips() {
        let first = generate("First <first@example.com>");
        let second = generate("Second <second@example.com>");
        let mut store = TrustStore::new();
        store.add(trusted(&second, "second")).unwrap();
        store.add(trusted(&first, "first")).unwrap();
        let text = store.to_cjson().unwrap();
        assert!(text.contains(r#""agm":"trust/1""#));
        assert!(text.contains(r#""epoch":0"#));
        let parsed = TrustStore::from_cjson(&text).unwrap();
        assert_eq!(parsed, store);
        assert_eq!(parsed.to_cjson().unwrap(), text);
        let fingerprints = parsed.fingerprints();
        assert_eq!(fingerprints.len(), 2);
        assert!(fingerprints[0] < fingerprints[1]);
    }

    #[test]
    fn trust_store_rejects_an_unknown_field() {
        let key = generate("AGM Test <sign@example.com>");
        let store = store_with(&key);
        let text = store.to_cjson().unwrap();
        let tampered = text.replace(r#""agm":"trust/1""#, r#""agm":"trust/1","extra":true"#);
        assert_ne!(tampered, text);
        let error = TrustStore::from_cjson(&tampered).unwrap_err();
        assert!(matches!(error, Error::Trust(_)), "{error}");
    }

    #[test]
    fn a_trust_entry_must_match_its_certificate() {
        let first = generate("First <first@example.com>");
        let second = generate("Second <second@example.com>");
        let mut entry = trusted(&first, "first");
        entry.fingerprint = second.fingerprint();
        let error = TrustStore::new().add(entry).unwrap_err();
        assert!(matches!(error, Error::Trust(_)), "{error}");
    }

    #[test]
    fn adding_a_signer_twice_is_rejected() {
        let key = generate("AGM Test <sign@example.com>");
        let mut store = store_with(&key);
        let error = store.add(trusted(&key, "again")).unwrap_err();
        assert!(matches!(error, Error::AlreadyTrusted { .. }), "{error}");
    }

    #[test]
    fn a_revoked_signer_fails_the_volume_signature() {
        let key = generate("AGM Test <sign@example.com>");
        let mut store = store_with(&key);
        let signature = signature(&key, VOLUME);
        verify_volume_signature(&signature, VOLUME, &store, &REQUIRED_ALGORITHMS).unwrap();
        store.revoke(&key.fingerprint(), REVOKED_AT).unwrap();
        assert_eq!(
            store.get(&key.fingerprint()).unwrap().revoked_at.as_deref(),
            Some(REVOKED_AT)
        );
        let error =
            verify_volume_signature(&signature, VOLUME, &store, &REQUIRED_ALGORITHMS).unwrap_err();
        assert!(matches!(error, Error::Revoked { .. }), "{error}");
    }

    #[test]
    fn an_ed25519_signature_fails_the_required_algorithms() {
        // Algorithm 27 is Ed25519: a certificate that is trusted still must
        // not satisfy a policy that requires algorithm 30 (protocol §9.2).
        let (key, certificate) = ed25519_v6("Ed25519 <ed25519@example.com>");
        let signature = sign_with(&key, VOLUME);
        let error =
            verify_detached(&signature, VOLUME, &certificate, &REQUIRED_ALGORITHMS).unwrap_err();
        assert_eq!(
            error,
            Error::PolicyNotMet {
                fingerprint: key.fingerprint().to_string(),
                algorithms: vec!["27".to_string()],
            }
        );
    }

    #[test]
    fn an_ed25519_signer_fails_the_volume_signature() {
        let (key, certificate) = ed25519_v6("Ed25519 <ed25519@example.com>");
        let signature = sign_with(&key, VOLUME);
        let mut store = TrustStore::new();
        store
            .add(TrustedKey::from_certificate(&certificate, "site", ADDED_AT).unwrap())
            .unwrap();
        let error =
            verify_volume_signature(&signature, VOLUME, &store, &REQUIRED_ALGORITHMS).unwrap_err();
        assert_eq!(
            error,
            Error::PolicyNotMet {
                fingerprint: key.fingerprint().to_string(),
                algorithms: vec!["27".to_string()],
            }
        );
    }

    #[test]
    fn a_hash_only_hedge_policy_is_not_met_by_algorithm_30_alone() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = signature(&key, VOLUME);
        let error = verify_detached(&signature, VOLUME, &certificate(&key), &[30, 32]).unwrap_err();
        assert_eq!(
            error,
            Error::PolicyNotMet {
                fingerprint: key.fingerprint(),
                algorithms: vec!["30".to_string()],
            }
        );
    }

    #[test]
    fn an_empty_required_list_accepts_algorithm_30() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = signature(&key, VOLUME);
        let verification = verify_detached(&signature, VOLUME, &certificate(&key), &[]).unwrap();
        assert_eq!(verification.algorithms, vec!["30".to_string()]);
    }

    #[test]
    fn trust_store_keeps_a_later_epoch() {
        let key = generate("AGM Test <sign@example.com>");
        let store = store_with(&key);
        assert_eq!(store.epoch(), TRUST_EPOCH);
        let text = store.to_cjson().unwrap();
        let tampered = text.replace(r#""epoch":0"#, r#""epoch":7"#);
        assert_ne!(tampered, text);
        let parsed = TrustStore::from_cjson(&tampered).unwrap();
        assert_eq!(parsed.epoch(), 7);
        assert_eq!(parsed.to_cjson().unwrap(), tampered);
    }

    #[test]
    fn trust_store_requires_an_epoch() {
        let key = generate("AGM Test <sign@example.com>");
        let text = store_with(&key)
            .to_cjson()
            .unwrap()
            .replace(r#""epoch":0,"#, "");
        let error = TrustStore::from_cjson(&text).unwrap_err();
        assert!(matches!(error, Error::Trust(_)), "{error}");
    }

    #[test]
    fn trust_store_rejects_an_epoch_that_is_not_an_integer() {
        let key = generate("AGM Test <sign@example.com>");
        let text = store_with(&key)
            .to_cjson()
            .unwrap()
            .replace(r#""epoch":0,"#, r#""epoch":"0","#);
        let error = TrustStore::from_cjson(&text).unwrap_err();
        assert!(matches!(error, Error::Trust(_)), "{error}");
    }

    #[test]
    fn trust_store_rejects_a_negative_epoch() {
        // CJSON has no negative integers, so the parser refuses it before the
        // store's own non-negative check can.
        let key = generate("AGM Test <sign@example.com>");
        let text = store_with(&key)
            .to_cjson()
            .unwrap()
            .replace(r#""epoch":0"#, r#""epoch":-1"#);
        let error = TrustStore::from_cjson(&text).unwrap_err();
        assert!(matches!(error, Error::Cjson(_)), "{error}");
    }

    #[test]
    fn an_untrusted_signer_fails_the_volume_signature() {
        let signer = generate("Signer <signer@example.com>");
        let trusted_key = generate("Trusted <trusted@example.com>");
        let store = store_with(&trusted_key);
        let signature = signature(&signer, VOLUME);
        let error =
            verify_volume_signature(&signature, VOLUME, &store, &REQUIRED_ALGORITHMS).unwrap_err();
        assert_eq!(error, Error::Untrusted);
    }

    #[test]
    fn signatures_within_the_age_bound_are_accepted() {
        let newest: Timestamp = "2026-12-10T00:00:00Z".parse().unwrap();
        // No volume accepted yet: anything goes.
        assert_eq!(check_age(Timestamp::UNIX_EPOCH, None), Ok(()));
        // Newer, equal, and exactly 90 days older are all accepted.
        assert_eq!(
            check_age(newest + SignedDuration::from_hours(1), Some(newest)),
            Ok(())
        );
        assert_eq!(check_age(newest, Some(newest)), Ok(()));
        assert_eq!(check_age(newest - MAX_AGE, Some(newest)), Ok(()));
    }

    #[test]
    fn signatures_older_than_the_age_bound_are_refused() {
        let newest: Timestamp = "2026-12-10T00:00:00Z".parse().unwrap();
        let created = newest - MAX_AGE - SignedDuration::from_secs(1);
        assert_eq!(
            check_age(created, Some(newest)),
            Err(Error::TooOld { created, newest })
        );
    }

    #[test]
    fn verification_reports_the_creation_time() {
        let key = SigningKey::generate("Age <age@example.com>").unwrap();
        let before = Timestamp::now() - SignedDuration::from_secs(5);
        let signature = key.sign_detached(VOLUME).unwrap();
        let mut store = TrustStore::new();
        store
            .add(
                TrustedKey::from_certificate(&key.certificate_armored().unwrap(), "age", ADDED_AT)
                    .unwrap(),
            )
            .unwrap();
        let verification =
            verify_volume_signature(&signature, VOLUME, &store, &REQUIRED_ALGORITHMS).unwrap();
        assert!(verification.created >= before, "{}", verification.created);
    }

    /// Two trusted signers, `a` and `b`, in groups `build` and `security`.
    fn two_signers() -> (SigningKey, SigningKey, TrustStore, Groups) {
        let a = generate("a <a@example.org>");
        let b = generate("b <b@example.org>");
        let mut store = TrustStore::new();
        store.add(trusted(&a, "a")).unwrap();
        store.add(trusted(&b, "b")).unwrap();
        let groups = Groups::from_json(&format!(
            r#"{{"agm":"trust-groups/1","groups":{{"build":["{}"],"security":["{}"]}}}}"#,
            a.fingerprint(),
            b.fingerprint()
        ))
        .unwrap();
        (a, b, store, groups)
    }

    fn policy(text: &str) -> Policy {
        Policy::from_json(&format!(r#"{{"agm":"trust-policy/1","accept":{text}}}"#)).unwrap()
    }

    #[test]
    fn a_two_person_rule_needs_both_signatures() {
        let (a, b, store, groups) = two_signers();
        let rule = policy(r#"[{"all":[{"signers":2,"algorithms":[30]}]}]"#);
        let one = signature(&a, VOLUME);
        let error = verify_volume(&one, VOLUME, &store, &groups, &rule, None).unwrap_err();
        assert!(
            matches!(&error, Error::NotAccepted { signed } if signed.len() == 1),
            "{error}"
        );
        // The same signer twice is still one signer.
        let mut twice = one.clone();
        twice.extend(signature(&a, VOLUME));
        assert!(verify_volume(&twice, VOLUME, &store, &groups, &rule, None).is_err());
        let mut both = one;
        both.extend(signature(&b, VOLUME));
        let accepted = verify_volume(&both, VOLUME, &store, &groups, &rule, None).unwrap();
        let mut expected = vec![a.fingerprint(), b.fingerprint()];
        expected.sort();
        let counted: Vec<String> = accepted
            .signers
            .iter()
            .map(|signer| signer.fingerprint.clone())
            .collect();
        assert_eq!(counted, expected);
    }

    /// A volume checked over its file streams it once per signature and
    /// accepts what the bytes accept; a changed file fails, and a missing
    /// one is a read error, not a bad signature (R74).
    #[test]
    fn a_volume_file_is_verified_as_a_stream() {
        let (a, b, store, groups) = two_signers();
        let rule = policy(r#"[{"all":[{"signers":2,"algorithms":[30]}]}]"#);
        let mut both = signature(&a, VOLUME);
        both.extend(signature(&b, VOLUME));
        let dir = agm_testutil::TestDir::new("agm-sign-stream");
        let path = dir.path().join("volume.json");
        std::fs::write(&path, VOLUME).unwrap();
        assert_eq!(
            verify_volume_file(&both, &path, &store, &groups, &rule, None).unwrap(),
            verify_volume(&both, VOLUME, &store, &groups, &rule, None).unwrap()
        );
        let mut changed = VOLUME.to_vec();
        changed.push(b' ');
        std::fs::write(&path, &changed).unwrap();
        let error = verify_volume_file(&both, &path, &store, &groups, &rule, None).unwrap_err();
        assert!(matches!(error, Error::Signature(_)), "{error}");
        std::fs::remove_file(&path).unwrap();
        let error = verify_volume_file(&both, &path, &store, &groups, &rule, None).unwrap_err();
        assert!(
            matches!(&error, Error::Signature(message) if message.starts_with("reading ")),
            "{error}"
        );
    }

    #[test]
    fn group_clauses_take_their_own_members() {
        let (a, b, store, groups) = two_signers();
        let rule = policy(
            r#"[{"all":[{"group":"build","signers":1,"algorithms":[30]},
                        {"group":"security","signers":1,"algorithms":[30]}]}]"#,
        );
        let mut both = signature(&a, VOLUME);
        both.extend(signature(&b, VOLUME));
        assert!(verify_volume(&both, VOLUME, &store, &groups, &rule, None).is_ok());
        let only_build = signature(&a, VOLUME);
        assert!(verify_volume(&only_build, VOLUME, &store, &groups, &rule, None).is_err());
    }

    #[test]
    fn a_revoked_or_unknown_cosigner_does_not_count() {
        let (a, b, mut store, groups) = two_signers();
        let rule = policy(r#"[{"all":[{"signers":2,"algorithms":[30]}]}]"#);
        let stranger = generate("c <c@example.org>");
        let mut file = signature(&a, VOLUME);
        file.extend(signature(&stranger, VOLUME));
        assert!(verify_volume(&file, VOLUME, &store, &groups, &rule, None).is_err());
        store.revoke(&b.fingerprint(), REVOKED_AT).unwrap();
        let mut file = signature(&a, VOLUME);
        file.extend(signature(&b, VOLUME));
        let error = verify_volume(&file, VOLUME, &store, &groups, &rule, None).unwrap_err();
        assert!(
            matches!(&error, Error::NotAccepted { signed } if signed.len() == 1),
            "{error}"
        );
        // Under the default policy, the one current signer is enough.
        assert!(verify_volume(&file, VOLUME, &store, &groups, &Policy::default(), None).is_ok());
    }

    #[test]
    fn a_signature_beyond_the_age_bound_does_not_count() {
        let (a, b, store, groups) = two_signers();
        let mut both = signature(&a, VOLUME);
        both.extend(signature(&b, VOLUME));
        let later = Timestamp::now() + SignedDuration::from_hours(91 * 24);
        let error = verify_volume(
            &both,
            VOLUME,
            &store,
            &groups,
            &Policy::default(),
            Some(later),
        )
        .unwrap_err();
        assert!(matches!(error, Error::TooOld { .. }), "{error}");
        let soon = Timestamp::now() + SignedDuration::from_hours(24);
        let accepted = verify_volume(
            &both,
            VOLUME,
            &store,
            &groups,
            &Policy::default(),
            Some(soon),
        )
        .unwrap();
        // Both are eligible, and the clause reports every eligible signer.
        assert_eq!(accepted.signers.len(), 2, "{accepted:?}");
    }

    #[test]
    fn a_hedged_key_signs_with_both_algorithms() {
        let hedged = SigningKey::generate_hedged("hedged <hedge@example.org>").unwrap();
        assert!(hedged.is_hedged());
        assert!(!generate("plain <plain@example.org>").is_hedged());
        let file = hedged.sign_detached(VOLUME).unwrap();
        assert_eq!(parse_signatures(&file).unwrap().len(), 2);
        assert!(file.len() < MAX_SIGNATURE / 4, "{} bytes", file.len());
        let certificate = certificate(&hedged);
        let verified = verify_detached(&file, VOLUME, &certificate, &[30, 32]).unwrap();
        assert_eq!(verified.fingerprint, hedged.fingerprint());
        assert_eq!(
            verified.algorithms,
            vec!["30".to_string(), "32".to_string()]
        );

        // Under the hedge policy, a plain signer is not enough.
        let hedge = policy(r#"[{"all":[{"signers":1,"algorithms":[30,32]}]}]"#);
        let store = store_with(&hedged);
        let groups = Groups::default();
        assert!(verify_volume(&file, VOLUME, &store, &groups, &hedge, None).is_ok());
        let plain = generate("plain <plain@example.org>");
        let plain_file = plain.sign_detached(VOLUME).unwrap();
        let plain_store = store_with(&plain);
        let error =
            verify_volume(&plain_file, VOLUME, &plain_store, &groups, &hedge, None).unwrap_err();
        assert!(matches!(error, Error::NotAccepted { .. }), "{error}");

        // The subkey's signature alone is the signer's, with algorithm 32.
        let packets = parse_signatures(&file).unwrap();
        let subkey_only = packets[1].to_bytes().unwrap();
        let verified = verify_detached(&subkey_only, VOLUME, &certificate, &[32]).unwrap();
        assert_eq!(verified.algorithms, vec!["32".to_string()]);
        // A subkey signature over other bytes is refused, not skipped.
        assert!(verify_detached(&subkey_only, b"other", &certificate, &[]).is_err());

        // The secret key keeps its subkey through armor.
        let again = SigningKey::from_armored(&hedged.to_armored().unwrap()).unwrap();
        assert!(again.is_hedged());
    }

    /// `sqv` verifies the hedge's SLH-DSA signature for the signer too,
    /// where it supports the algorithms.
    #[test]
    fn sqv_verifies_a_hedged_signature() {
        let hedged = SigningKey::generate_hedged("hedged <sqv@example.org>").unwrap();
        let Some(output) = sqv_check(&[&hedged], 1, "hedged") else {
            interop_skipped("sqv is not installed; skipped");
            return;
        };
        if lacks_ml_dsa(&output) {
            interop_skipped("this sqv has no ML-DSA-65+Ed25519; skipped");
            return;
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The SLH-DSA signature alone is enough for sqv: it checks the
        // subkey's signature itself.
        let binary = sqv_binary().unwrap();
        let dir = agm_testutil::TestDir::new("sign-sqv-slh");
        let file = hedged.sign_detached(VOLUME).unwrap();
        let subkey_only = parse_signatures(&file).unwrap()[1].to_bytes().unwrap();
        std::fs::write(
            dir.join("signer.pgp"),
            hedged.certificate_armored().unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("volume.json"), VOLUME).unwrap();
        std::fs::write(dir.join("volume.json.sig"), subkey_only).unwrap();
        let output = std::process::Command::new(binary)
            .current_dir(&dir)
            .args([
                "--keyring",
                "signer.pgp",
                "--signature-file",
                "volume.json.sig",
            ])
            .arg("volume.json")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Report an interop check skipped for a missing or too old tool, or
    /// fail when `$AGM_REQUIRE_INTEROP` is set, as in CI.
    fn interop_skipped(reason: &str) {
        assert!(
            std::env::var_os("AGM_REQUIRE_INTEROP").is_none(),
            "AGM_REQUIRE_INTEROP is set: {reason}"
        );
        eprintln!("{reason}");
    }

    /// The `sqv` binary: `$AGM_SQV`, or `sqv` on the path; `None` when it
    /// does not run.
    fn sqv_binary() -> Option<String> {
        let binary = std::env::var("AGM_SQV").unwrap_or_else(|_| "sqv".to_string());
        let output = std::process::Command::new(&binary)
            .arg("--version")
            .output()
            .ok()?;
        eprintln!("using {}", String::from_utf8_lossy(&output.stdout).trim());
        Some(binary)
    }

    /// An Ed25519 v6 key: the same encoding as algorithm 30, for an `sqv`
    /// without ML-DSA.
    fn ed25519(user_id: &str) -> SigningKey {
        let params = SecretKeyParamsBuilder::default()
            .version(KeyVersion::V6)
            .key_type(KeyType::Ed25519)
            .can_sign(true)
            .can_certify(true)
            .primary_user_id(user_id.to_string())
            .build()
            .unwrap();
        SigningKey {
            key: params.generate(rand::thread_rng()).unwrap(),
        }
    }

    /// `volume.json` signed by every key of `keys`, their signatures
    /// concatenated into one `volume.json.sig` (protocol §9.1), checked by
    /// `sqv --signatures <required>` with one keyring per key: the
    /// output, or `None` when `sqv` does not run.
    fn sqv_check(keys: &[&SigningKey], required: usize, tag: &str) -> Option<std::process::Output> {
        let binary = sqv_binary()?;
        let data = b"{\"agm\":\"volume/1\"}";
        let dir = agm_testutil::TestDir::new(&format!("sign-sqv-{tag}"));
        std::fs::write(dir.join("volume.json"), data).unwrap();
        let mut signatures = Vec::new();
        let mut command = std::process::Command::new(binary);
        command.current_dir(&dir);
        for (index, key) in keys.iter().enumerate() {
            let name = format!("signer-{index}.pgp");
            std::fs::write(dir.join(&name), key.certificate_armored().unwrap()).unwrap();
            command.args(["--keyring", &name]);
            signatures.extend(key.sign_detached(data).unwrap());
        }
        std::fs::write(dir.join("volume.json.sig"), &signatures).unwrap();
        let output = command
            .args(["--signatures", &required.to_string()])
            .args(["--signature-file", "volume.json.sig", "volume.json"])
            .output()
            .unwrap();
        Some(output)
    }

    /// Whether `sqv` failed only because it cannot check algorithm 30: it
    /// then finds no valid binding on the key.
    fn lacks_ml_dsa(output: &std::process::Output) -> bool {
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("No binding signature")
    }

    /// The fingerprints `sqv` printed, sorted, uppercase as it prints them.
    fn printed(output: &std::process::Output) -> Vec<String> {
        let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        lines.sort();
        lines
    }

    fn fingerprints(keys: &[&SigningKey]) -> Vec<String> {
        let mut all: Vec<String> = keys
            .iter()
            .map(|key| key.fingerprint().to_uppercase())
            .collect();
        all.sort();
        all
    }

    /// Sequoia `sqv` verifies what this crate signs (DESIGN §4, protocol
    /// §9.1). Skipped when `sqv` is not installed; algorithm 30 is skipped
    /// when this `sqv` has no ML-DSA (`AGM_SQV` names another build).
    #[test]
    fn sqv_verifies_what_this_crate_signs() {
        let key = ed25519("ed25519 <sqv@example.org>");
        let Some(output) = sqv_check(&[&key], 1, "one") else {
            interop_skipped("sqv is not installed; skipped");
            return;
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(printed(&output), fingerprints(&[&key]));
        let hybrid = generate("hybrid <sqv@example.org>");
        let output = sqv_check(&[&hybrid], 1, "hybrid").unwrap();
        if lacks_ml_dsa(&output) {
            interop_skipped("this sqv has no ML-DSA-65+Ed25519; algorithm 30 skipped");
            return;
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(printed(&output), fingerprints(&[&hybrid]));
    }

    /// Check C2 (DESIGN §11.3, phase 1b): the detached signatures of two
    /// signers, concatenated into one file, satisfy `sqv --signatures 2`,
    /// and this crate parses the file and finds each signer's signature.
    #[test]
    fn check_c2_concatenated_signatures() {
        let data = b"{\"agm\":\"volume/1\"}";
        for (first, second) in [
            (
                generate("one <c2@example.org>"),
                generate("two <c2@example.org>"),
            ),
            (
                ed25519("one <c2@example.org>"),
                ed25519("two <c2@example.org>"),
            ),
        ] {
            // rPGP: two packets, each verifying against its own signer.
            let mut file = first.sign_detached(data).unwrap();
            file.extend(second.sign_detached(data).unwrap());
            assert_eq!(parse_signatures(&file).unwrap().len(), 2);
            for key in [&first, &second] {
                let certificate = key.certificate_armored().unwrap();
                let algorithm = key.key.primary_key.algorithm();
                let verified =
                    verify_detached(&file, data, &certificate, &[u8::from(algorithm)]).unwrap();
                assert_eq!(verified.fingerprint, key.fingerprint());
            }

            // sqv: two distinct signers satisfy 2, not 3; the same signer
            // twice is one.
            let Some(output) = sqv_check(&[&first, &second], 2, "c2") else {
                interop_skipped("sqv is not installed; its half of C2 skipped");
                continue;
            };
            if lacks_ml_dsa(&output) {
                interop_skipped("this sqv has no ML-DSA-65+Ed25519; skipped for algorithm 30");
                continue;
            }
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(printed(&output), fingerprints(&[&first, &second]));
            let output = sqv_check(&[&first, &second], 3, "c2-three").unwrap();
            assert!(
                !output.status.success(),
                "three signatures required, two given"
            );
            let output = sqv_check(&[&first, &first], 2, "c2-twice").unwrap();
            assert!(!output.status.success(), "one signer counted twice");
        }
    }
}
