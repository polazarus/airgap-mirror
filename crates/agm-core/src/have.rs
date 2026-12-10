//! The `have.sha256` binary format of protocol §4.4.
//!
//! A have list is the set of blob hashes one site holds for one repository:
//!
//! ```text
//! "AGMH"  u8 version=1  [3] reserved=0  u64 count
//! count × [32] hash     sorted ascending, unique
//! [32] H(all preceding bytes)
//! ```
//!
//! The binary form is canonical: the hashes are sorted and the digest
//! covers every byte before it.

use crate::store::Hash;

/// The magic of a have list (protocol §4.4).
pub const MAGIC: &[u8; 4] = b"AGMH";

/// The version of a have list (protocol §4.4).
pub const VERSION: u8 = 1;

/// The fixed header: magic, version, reserved bytes and count.
const HEADER_LEN: usize = 16;

/// The length of one hash.
const HASH_LEN: usize = 32;

/// The length of the trailing digest.
const DIGEST_LEN: usize = 32;

/// A have list: the blob hashes one site holds for one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Have {
    /// The hashes, in ascending order and without duplicates in a
    /// canonical list.
    pub hashes: Vec<Hash>,
}

/// An error in a have list, while reading or writing one.
#[derive(Debug, PartialEq, Eq)]
pub enum HaveError {
    /// The blob does not start with [`MAGIC`].
    BadMagic,
    /// The format version is not 1.
    BadVersion(u8),
    /// The reserved bytes are not zero.
    ReservedNotZero,
    /// The blob ends in the middle of a field, or counts more hashes than
    /// it holds.
    UnexpectedEnd,
    /// Bytes follow the digest.
    TrailingBytes,
    /// The hashes are not in strictly increasing order.
    HashesNotSorted,
    /// Two hashes are equal.
    DuplicateHash(Hash),
    /// The digest does not hash the preceding bytes.
    BadDigest,
    /// The list has more hashes than a `u64` can count.
    TooManyHashes,
}

impl std::fmt::Display for HaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HaveError::BadMagic => write!(f, "not a have list"),
            HaveError::BadVersion(version) => write!(f, "unknown have list version {version}"),
            HaveError::ReservedNotZero => write!(f, "have list reserved bytes are not zero"),
            HaveError::UnexpectedEnd => write!(f, "have list ends unexpectedly"),
            HaveError::TrailingBytes => write!(f, "trailing bytes after the have list"),
            HaveError::HashesNotSorted => write!(f, "hashes are not strictly ascending"),
            HaveError::DuplicateHash(hash) => write!(f, "duplicate hash {hash}"),
            HaveError::BadDigest => write!(f, "have list digest mismatch"),
            HaveError::TooManyHashes => write!(f, "too many hashes"),
        }
    }
}

impl std::error::Error for HaveError {}

impl Have {
    /// Serialise the list to `have.sha256` bytes (protocol §4.4).
    ///
    /// The hashes are sorted in a copy and duplicates are rejected; the
    /// value itself is not reordered. The digest covers every preceding
    /// byte.
    ///
    /// # Errors
    /// Returns [`HaveError::DuplicateHash`] when two hashes are equal, or
    /// [`HaveError::TooManyHashes`] when the list is too long to count.
    pub fn to_bytes(&self) -> Result<Vec<u8>, HaveError> {
        let mut hashes = self.hashes.clone();
        hashes.sort();
        for pair in hashes.windows(2) {
            if pair[0] == pair[1] {
                return Err(HaveError::DuplicateHash(pair[1]));
            }
        }
        let count = u64::try_from(hashes.len()).map_err(|_| HaveError::TooManyHashes)?;
        let mut out = Vec::with_capacity(HEADER_LEN + hashes.len() * HASH_LEN + DIGEST_LEN);
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&count.to_be_bytes());
        for hash in &hashes {
            out.extend_from_slice(hash.as_bytes());
        }
        let digest = Hash::of(&out);
        out.extend_from_slice(digest.as_bytes());
        Ok(out)
    }

    /// Parse `have.sha256` bytes strictly (protocol §4.4).
    ///
    /// The magic, version and reserved bytes are checked, the count must
    /// match the blob, the hashes must be strictly ascending (so unique),
    /// and the trailing digest must cover all preceding bytes with no
    /// trailing bytes.
    ///
    /// # Errors
    /// Returns [`HaveError::BadMagic`], [`HaveError::BadVersion`],
    /// [`HaveError::ReservedNotZero`], [`HaveError::UnexpectedEnd`],
    /// [`HaveError::TrailingBytes`], [`HaveError::HashesNotSorted`],
    /// [`HaveError::DuplicateHash`] or [`HaveError::BadDigest`].
    pub fn from_bytes(blob: &[u8]) -> Result<Self, HaveError> {
        if blob.len() < HEADER_LEN {
            return Err(HaveError::UnexpectedEnd);
        }
        if &blob[..MAGIC.len()] != MAGIC {
            return Err(HaveError::BadMagic);
        }
        let version = blob[4];
        if version != VERSION {
            return Err(HaveError::BadVersion(version));
        }
        if blob[5..8] != [0, 0, 0] {
            return Err(HaveError::ReservedNotZero);
        }
        let count_bytes: [u8; 8] = blob[8..16]
            .try_into()
            .map_err(|_| HaveError::UnexpectedEnd)?;
        let count = u64::from_be_bytes(count_bytes);
        let hash_bytes = usize::try_from(count)
            .map_err(|_| HaveError::UnexpectedEnd)?
            .checked_mul(HASH_LEN)
            .and_then(|n| n.checked_add(DIGEST_LEN))
            .ok_or(HaveError::UnexpectedEnd)?;
        let total = HEADER_LEN
            .checked_add(hash_bytes)
            .ok_or(HaveError::UnexpectedEnd)?;
        if total > blob.len() {
            return Err(HaveError::UnexpectedEnd);
        }
        if total != blob.len() {
            return Err(HaveError::TrailingBytes);
        }
        let mut hashes =
            Vec::with_capacity(usize::try_from(count).map_err(|_| HaveError::UnexpectedEnd)?);
        let mut at = HEADER_LEN;
        for _ in 0..count {
            let end = at.checked_add(HASH_LEN).ok_or(HaveError::UnexpectedEnd)?;
            let mut raw = [0u8; HASH_LEN];
            raw.copy_from_slice(&blob[at..end]);
            hashes.push(Hash::from_bytes(raw));
            at = end;
        }
        for pair in hashes.windows(2) {
            if pair[0] == pair[1] {
                return Err(HaveError::DuplicateHash(pair[1]));
            }
            if pair[0] > pair[1] {
                return Err(HaveError::HashesNotSorted);
            }
        }
        let digest = Hash::of(&blob[..at]);
        let digest_bytes: &[u8] = digest.as_bytes();
        let stored: &[u8] = &blob[at..];
        if digest_bytes != stored {
            return Err(HaveError::BadDigest);
        }
        Ok(Self { hashes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    /// Encode hashes with the format's own rules, for tests that need a
    /// blob that is not canonical (for example unsorted hashes).
    fn encode(hashes: &[Hash]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&u64::try_from(hashes.len()).unwrap().to_be_bytes());
        for hash in hashes {
            out.extend_from_slice(hash.as_bytes());
        }
        let digest = Hash::of(&out);
        out.extend_from_slice(digest.as_bytes());
        out
    }

    #[test]
    fn roundtrips() {
        let have = Have {
            hashes: vec![hash(1), hash(2), hash(3)],
        };
        let bytes = have.to_bytes().unwrap();
        assert_eq!(&bytes[..4], MAGIC);
        assert_eq!(bytes[4], VERSION);
        assert_eq!(&bytes[5..8], &[0, 0, 0]);
        assert_eq!(u64::from_be_bytes(bytes[8..16].try_into().unwrap()), 3);
        assert_eq!(Have::from_bytes(&bytes).unwrap(), have);
    }

    #[test]
    fn to_bytes_sorts_and_rejects_duplicates() {
        let unsorted = Have {
            hashes: vec![hash(3), hash(1), hash(2)],
        };
        let bytes = unsorted.to_bytes().unwrap();
        assert_eq!(
            Have::from_bytes(&bytes).unwrap(),
            Have {
                hashes: vec![hash(1), hash(2), hash(3)]
            }
        );
        // The value itself is not reordered.
        assert_eq!(unsorted.hashes, vec![hash(3), hash(1), hash(2)]);
        let duplicated = Have {
            hashes: vec![hash(1), hash(1)],
        };
        assert!(matches!(
            duplicated.to_bytes(),
            Err(HaveError::DuplicateHash(_))
        ));
    }

    #[test]
    fn rejects_unsorted_and_duplicated_hashes() {
        assert!(matches!(
            Have::from_bytes(&encode(&[hash(2), hash(1)])),
            Err(HaveError::HashesNotSorted)
        ));
        assert!(matches!(
            Have::from_bytes(&encode(&[hash(1), hash(1)])),
            Err(HaveError::DuplicateHash(_))
        ));
    }

    #[test]
    fn verifies_the_digest() {
        let bytes = encode(&[hash(1), hash(2)]);
        let mut bad = bytes.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        assert!(matches!(Have::from_bytes(&bad), Err(HaveError::BadDigest)));
        // A flipped hash also breaks the digest.
        let mut bad = bytes.clone();
        bad[HEADER_LEN] ^= 0xff;
        assert!(Have::from_bytes(&bad).is_err());
    }

    #[test]
    fn rejects_bad_headers() {
        let bytes = encode(&[hash(1)]);
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(matches!(Have::from_bytes(&bad), Err(HaveError::BadMagic)));
        let mut bad = bytes.clone();
        bad[4] = 2;
        assert!(matches!(
            Have::from_bytes(&bad),
            Err(HaveError::BadVersion(2))
        ));
        let mut bad = bytes.clone();
        bad[5] = 1;
        assert!(matches!(
            Have::from_bytes(&bad),
            Err(HaveError::ReservedNotZero)
        ));
    }

    #[test]
    fn rejects_truncated_and_trailing_bytes() {
        let bytes = encode(&[hash(1), hash(2)]);
        assert!(matches!(
            Have::from_bytes(&bytes[..bytes.len() - 1]),
            Err(HaveError::UnexpectedEnd)
        ));
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(matches!(
            Have::from_bytes(&trailing),
            Err(HaveError::TrailingBytes)
        ));
        // A count that promises more hashes than the blob holds.
        let mut short_count = bytes.clone();
        short_count[8..16].copy_from_slice(&4u64.to_be_bytes());
        assert!(matches!(
            Have::from_bytes(&short_count),
            Err(HaveError::UnexpectedEnd)
        ));
    }

    #[test]
    fn accepts_an_empty_list() {
        let have = Have { hashes: Vec::new() };
        let bytes = have.to_bytes().unwrap();
        assert_eq!(bytes.len(), HEADER_LEN + DIGEST_LEN);
        assert_eq!(Have::from_bytes(&bytes).unwrap(), have);
    }
}
