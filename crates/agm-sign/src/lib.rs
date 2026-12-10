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
//! [`TrustStore`] is the offline trust store at epoch 0 (protocol §9.3): the
//! known signers with their certificates, labels, `added_at` and `revoked_at`
//! times. A revoked key stays in the document, so the revocation survives a
//! round trip; [`verify_volume_signature`] refuses a volume whose only valid
//! signatures are by revoked signers.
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
//! This is the first step of `agm-sign` in DESIGN §11.3: single-signer signing
//! and verification with the trust store at epoch 0. Still open: the trust
//! policy with groups and quorums and the age bound on signatures (protocol
//! §9.2), trust statements with epochs (protocol §9.3), co-signing, and the
//! optional `SLH-DSA-SHAKE-128s` signature (algorithm 32).

#![deny(missing_docs)]
#![forbid(unsafe_code)]

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::BufReader;

use agm_core::cjson;
use agm_core::root::is_rfc3339_utc;
use pgp::composed::{
    ArmorOptions, Deserializable, DetachedSignature, KeyType, SecretKeyParamsBuilder,
    SignedPublicKey, SignedSecretKey,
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

/// The epoch of the trust store this crate reads and writes (protocol §9.3,
/// §9.4).
pub const TRUST_EPOCH: u64 = 0;

/// The length of a v6 fingerprint in lowercase hexadecimal: a SHA-256.
pub const FINGERPRINT_LEN: usize = 64;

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
            Error::Revoked { fingerprint } => {
                write!(f, "the signer {fingerprint} is revoked")
            }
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
            | Error::Untrusted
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
        let params = SecretKeyParamsBuilder::default()
            .version(KeyVersion::V6)
            .key_type(KeyType::MlDsa65Ed25519)
            .can_sign(true)
            .can_certify(true)
            .primary_user_id(user_id.to_string())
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
        signature
            .to_bytes()
            .map_err(|error| Error::Signing(format!("writing the signature: {error}")))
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
/// # Errors
/// Returns [`Error::TooLarge`] for a signature file above [`MAX_SIGNATURE`] or
/// a certificate above [`MAX_CERTIFICATE`], [`Error::Certificate`] for a
/// certificate that does not parse or does not verify,
/// [`Error::Signature`] for a signature file that does not parse or a
/// signature that does not verify, and [`Error::NotSignedByCertificate`] when
/// the certificate issued none of the signatures.
pub fn verify_detached(
    signature: &[u8],
    bytes: &[u8],
    certificate_armored: &str,
) -> Result<Verification, Error> {
    let packets = parse_signatures(signature)?;
    let certificate = parse_certificate(certificate_armored)?;
    let mut seen = BTreeSet::new();
    for packet in &packets {
        if let Some(algorithm) = verify_signature(packet, &certificate, bytes)? {
            seen.insert(algorithm);
        }
    }
    if seen.is_empty() {
        return Err(Error::NotSignedByCertificate);
    }
    Ok(Verification {
        fingerprint: certificate.fingerprint().to_string(),
        algorithms: seen.iter().map(ToString::to_string).collect(),
    })
}

/// Verify that a trusted, non-revoked signer signed the volume.
///
/// The trust store decides which signers count (protocol §9.2, epoch 0): a
/// signature by a key that is not in the store is ignored, and a signature by
/// a revoked key does not authorise anything. Any packet that names a trusted
/// key must verify over `volume_json`; a forged or stale packet therefore
/// fails the whole check instead of being skipped. With several valid trusted
/// signers the report is for the first in fingerprint order (the epoch-0 store
/// holds one signer in practice); the quorum policy of protocol §9.2 comes
/// later.
///
/// # Errors
/// Returns [`Error::TooLarge`] or [`Error::Signature`] as [`verify_detached`]
/// does, [`Error::Trust`] or [`Error::Certificate`] when a stored certificate
/// is unusable, [`Error::Untrusted`] when no trusted signer signed the volume,
/// and [`Error::Revoked`] when the only valid signatures are by revoked
/// signers.
pub fn verify_volume_signature(
    signature: &[u8],
    volume_json: &[u8],
    trust: &TrustStore,
) -> Result<Verification, Error> {
    let packets = parse_signatures(signature)?;
    let mut known = Vec::with_capacity(trust.entries.len());
    for entry in trust.entries.values() {
        known.push((entry, parse_certificate(&entry.certificate_armored)?));
    }
    let mut hits: BTreeMap<String, SignerHit> = BTreeMap::new();
    for packet in &packets {
        for (entry, certificate) in &known {
            let Some(algorithm) = verify_signature(packet, certificate, volume_json)? else {
                continue;
            };
            hits.entry(entry.fingerprint.clone())
                .or_insert_with(|| SignerHit {
                    fingerprint: entry.fingerprint.clone(),
                    revoked: entry.revoked_at.is_some(),
                    algorithms: BTreeSet::new(),
                })
                .algorithms
                .insert(algorithm);
        }
    }
    if let Some(hit) = hits.values().find(|hit| !hit.revoked) {
        return Ok(Verification {
            fingerprint: hit.fingerprint.clone(),
            algorithms: hit.algorithms.iter().map(ToString::to_string).collect(),
        });
    }
    if let Some(hit) = hits.values().next() {
        return Err(Error::Revoked {
            fingerprint: hit.fingerprint.clone(),
        });
    }
    Err(Error::Untrusted)
}

/// What the signatures by one trusted signer proved.
struct SignerHit {
    /// The signer's fingerprint.
    fingerprint: String,
    /// Whether the trust store marks the signer as revoked.
    revoked: bool,
    /// The algorithms of the signatures that verified.
    algorithms: BTreeSet<u8>,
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
    bytes: &[u8],
) -> Result<Option<u8>, Error> {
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
    if !named && !unattributed {
        return Ok(None);
    }
    match signature.verify(certificate, bytes) {
        Ok(()) => {
            let algorithm = packet
                .config()
                .map(|config| u8::from(config.pub_alg))
                .ok_or_else(|| Error::Signature("the signature version is unknown".to_string()))?;
            Ok(Some(algorithm))
        }
        Err(error) if named => Err(Error::Signature(format!("does not verify: {error}"))),
        Err(_) => Ok(None),
    }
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

/// The offline trust store (protocol §9.2), at epoch 0.
///
/// Entries are keyed and sorted by fingerprint. [`TrustStore::to_cjson`] and
/// [`TrustStore::from_cjson`] read and write the `trust/1` document strictly:
/// unknown fields, a wrong format tag, an epoch other than 0, a wrong type and
/// an entry whose certificate is not its fingerprint are errors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustStore {
    entries: BTreeMap<String, TrustedKey>,
}

impl TrustStore {
    /// An empty trust store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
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
    /// `revoked_at` field.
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
        object.insert("epoch".to_string(), Value::from(TRUST_EPOCH));
        object.insert("keys".to_string(), Value::Array(keys));
        Ok(cjson::to_cjson(&Value::Object(object))?)
    }

    /// Parse a `trust/1` CJSON document strictly.
    ///
    /// # Errors
    /// Returns [`Error::Cjson`] when the text is not CJSON, [`Error::Trust`]
    /// for a wrong format tag, an epoch other than 0, a missing or unknown
    /// field, a wrong type, a duplicate fingerprint or an entry whose
    /// certificate is not its fingerprint, [`Error::Certificate`] for an
    /// unusable certificate, [`Error::TooLarge`] for a certificate above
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
        if epoch != TRUST_EPOCH {
            return Err(Error::Trust(format!(
                "the epoch {epoch} is not {TRUST_EPOCH}"
            )));
        }
        let items = match object.get("keys") {
            Some(Value::Array(items)) => items,
            Some(_) => {
                return Err(Error::Trust("keys must be an array".to_string()));
            }
            None => return Err(Error::Trust("keys is missing".to_string())),
        };
        let mut store = Self::new();
        for (index, item) in items.iter().enumerate() {
            store.add(TrustedKey::from_value(item, &format!("keys[{index}]"))?)?;
        }
        Ok(store)
    }
}

/// Reject an input above `limit` bytes.
fn check_size(what: &'static str, found: usize, limit: usize) -> Result<(), Error> {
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

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = signature(&key, VOLUME);
        let verification = verify_detached(&signature, VOLUME, &certificate(&key)).unwrap();
        assert_eq!(verification.fingerprint, key.fingerprint());
        assert_eq!(verification.algorithms, vec!["30".to_string()]);
    }

    #[test]
    fn one_tampered_byte_is_rejected() {
        let key = generate("AGM Test <sign@example.com>");
        let mut volume = VOLUME.to_vec();
        let signature = signature(&key, &volume);
        volume[0] ^= 0x01;
        let error = verify_detached(&signature, &volume, &certificate(&key)).unwrap_err();
        assert!(matches!(error, Error::Signature(_)), "{error}");
    }

    #[test]
    fn another_certificate_is_rejected() {
        let signer = generate("Signer <signer@example.com>");
        let other = generate("Other <other@example.com>");
        let signature = signature(&signer, VOLUME);
        let error = verify_detached(&signature, VOLUME, &certificate(&other)).unwrap_err();
        assert_eq!(error, Error::NotSignedByCertificate);
    }

    #[test]
    fn oversized_signature_is_too_large() {
        let key = generate("AGM Test <sign@example.com>");
        let signature = vec![0u8; 70 * 1024];
        let error = verify_detached(&signature, VOLUME, &certificate(&key)).unwrap_err();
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
        let error = verify_detached(&signature, VOLUME, &certificate).unwrap_err();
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
        verify_detached(&signature, VOLUME, &certificate(&key)).unwrap();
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
        verify_volume_signature(&signature, VOLUME, &store).unwrap();
        store.revoke(&key.fingerprint(), REVOKED_AT).unwrap();
        assert_eq!(
            store.get(&key.fingerprint()).unwrap().revoked_at.as_deref(),
            Some(REVOKED_AT)
        );
        let error = verify_volume_signature(&signature, VOLUME, &store).unwrap_err();
        assert!(matches!(error, Error::Revoked { .. }), "{error}");
    }

    #[test]
    fn an_untrusted_signer_fails_the_volume_signature() {
        let signer = generate("Signer <signer@example.com>");
        let trusted_key = generate("Trusted <trusted@example.com>");
        let store = store_with(&trusted_key);
        let signature = signature(&signer, VOLUME);
        let error = verify_volume_signature(&signature, VOLUME, &store).unwrap_err();
        assert_eq!(error, Error::Untrusted);
    }
}
