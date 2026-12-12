//! Carry transitions: splitting one transition across volumes
//! (protocol §5.3).
//!
//! A snapshot bigger than one medium is split: the payload files go into
//! one or more **carry transitions**, each of which changes nothing
//! (`bases` is its own `result`), and the transition that needs them
//! lists them in `needs`. A site waits with the carried files in staging
//! until that transition applies.

use crate::volume::{File, Need, Transition};

/// A transition split into carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    /// The transition itself, with no files of its own: they travel in
    /// the carries.
    pub main: Transition,
    /// The carry transitions, in the order the files had.
    pub carries: Vec<Transition>,
}

impl Split {
    /// The `needs` entries of the main transition, for `bundle` starting
    /// at volume `first_volume`. Carries are numbered in order.
    ///
    /// # Errors
    /// Returns an error if the volume numbers overflow or a carry would be
    /// volume zero.
    pub fn needs(&self, bundle: &str, first_volume: u32) -> Result<Vec<Need>, Error> {
        if first_volume == 0 {
            return Err(Error::VolumeZero);
        }
        let mut needs = Vec::with_capacity(self.carries.len());
        for i in 0..self.carries.len() {
            let offset = u32::try_from(i).map_err(|_| Error::TooManyCarries)?;
            let volume = first_volume
                .checked_add(offset)
                .ok_or(Error::TooManyCarries)?;
            needs.push(Need {
                bundle: bundle.to_string(),
                volume,
            });
        }
        Ok(needs)
    }
}

/// A carry-split error.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A single file is larger than one volume can carry.
    FileTooLarge {
        /// The file's logical path.
        path: String,
        /// Its size.
        size: u64,
    },
    /// The per-volume capacity is zero.
    NoCapacity,
    /// More carries than volume numbers allow.
    TooManyCarries,
    /// A carry cannot be volume zero.
    VolumeZero,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::FileTooLarge { path, size } => {
                write!(f, "file {path:?} is {size} bytes, larger than one volume")
            }
            Error::NoCapacity => write!(f, "a volume must have some capacity"),
            Error::TooManyCarries => write!(f, "too many carry transitions"),
            Error::VolumeZero => write!(f, "volumes are numbered from 1"),
        }
    }
}

impl std::error::Error for Error {}

/// Split `transition` so that each piece of payload fits in `per_volume`
/// bytes (protocol §5.3).
///
/// Files keep their order and are packed greedily. When they already fit,
/// the transition is returned unchanged with no carries. The transition is
/// taken by value: its files move into the pieces, so they are held once
/// (check C5).
///
/// # Errors
/// Returns an error for a zero capacity or a single file larger than the
/// capacity.
pub fn split_across_volumes(transition: Transition, per_volume: u64) -> Result<Split, Error> {
    if per_volume == 0 {
        return Err(Error::NoCapacity);
    }
    // The files move into the pieces, so the transition is taken apart
    // first (check C5).
    let Transition {
        repository,
        bases,
        result,
        keep,
        needs,
        files,
    } = transition;
    let total: u64 = files.iter().map(|file| file.size).sum();
    if total <= per_volume {
        return Ok(Split {
            main: Transition {
                repository,
                bases,
                result,
                keep,
                needs,
                files,
            },
            carries: Vec::new(),
        });
    }
    let mut chunks: Vec<Vec<File>> = Vec::new();
    let mut current: Vec<File> = Vec::new();
    let mut current_bytes = 0u64;
    for file in files {
        if file.size > per_volume {
            return Err(Error::FileTooLarge {
                path: file.path,
                size: file.size,
            });
        }
        if current_bytes.saturating_add(file.size) > per_volume && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(file.size);
        current.push(file);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    let carries = chunks
        .into_iter()
        .map(|files| Transition {
            repository: repository.clone(),
            // A carry changes nothing: its only base is its own result.
            bases: vec![Some(result)],
            result,
            keep: keep.clone(),
            needs: Vec::new(),
            files,
        })
        .collect();
    let main = Transition {
        repository,
        bases,
        result,
        keep,
        needs,
        files: Vec::new(),
    };
    Ok(Split { main, carries })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Hash;
    use crate::volume::{Base, FileKind};

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn file(name: &str, size: u64) -> File {
        File {
            kind: FileKind::Blob,
            path: format!("files/aa/{name}"),
            sha256: Hash::of(name.as_bytes()),
            size,
            repo: None,
            prerequisites: vec![],
            tips: vec![],
        }
    }

    fn transition(files: Vec<File>) -> Transition {
        Transition {
            repository: "crates-top5000".to_string(),
            bases: vec![Some(Base {
                seq: 41,
                root: hash(2),
            })],
            result: Base {
                seq: 42,
                root: hash(3),
            },
            keep: vec![hash(2), hash(3)],
            needs: vec![],
            files,
        }
    }

    #[test]
    fn small_transitions_are_not_split() {
        let original = transition(vec![file("a", 10), file("b", 20)]);
        let split = split_across_volumes(original.clone(), 100).unwrap();
        assert_eq!(split.main, original);
        assert_eq!(split.carries, Vec::<Transition>::new());
        assert_eq!(split.needs("bundle", 1).unwrap(), Vec::<Need>::new());
    }

    #[test]
    fn large_transitions_become_carries() {
        let files = vec![file("a", 40), file("b", 40), file("c", 40)];
        let original = transition(files.clone());
        let split = split_across_volumes(original.clone(), 50).unwrap();
        // Files keep their order, packed greedily.
        assert_eq!(split.carries.len(), 3);
        assert_eq!(split.carries[0].files, vec![files[0].clone()]);
        assert_eq!(split.carries[1].files, vec![files[1].clone()]);
        assert_eq!(split.carries[2].files, vec![files[2].clone()]);
        // The main transition keeps none of them.
        assert_eq!(split.main.files, Vec::<File>::new());
        assert_eq!(split.main.result, original.result);
        assert_eq!(split.main.bases, original.bases);
        // A carry changes nothing and keeps the same set.
        for carry in &split.carries {
            assert_eq!(carry.bases, vec![Some(carry.result)]);
            assert_eq!(carry.result, original.result);
            assert_eq!(carry.keep, original.keep);
            assert_eq!(carry.repository, original.repository);
            assert_eq!(carry.needs, Vec::<Need>::new());
        }
        // Each piece fits.
        for carry in &split.carries {
            let bytes: u64 = carry.files.iter().map(|f| f.size).sum();
            assert!(bytes <= 50);
        }
        // The needs name the carries' volumes in order.
        let needs = split.needs("20261208T1947Z-3f2a9c1e", 4).unwrap();
        assert_eq!(needs.len(), 3);
        assert_eq!(needs[0].volume, 4);
        assert_eq!(needs[2].volume, 6);
        assert_eq!(needs[0].bundle, "20261208T1947Z-3f2a9c1e");
    }

    #[test]
    fn packing_is_greedy_and_ordered() {
        let files = vec![file("a", 30), file("b", 19), file("c", 30), file("d", 5)];
        let split = split_across_volumes(transition(files.clone()), 50).unwrap();
        assert_eq!(split.carries.len(), 2);
        assert_eq!(
            split.carries[0].files,
            vec![files[0].clone(), files[1].clone()]
        );
        assert_eq!(
            split.carries[1].files,
            vec![files[2].clone(), files[3].clone()]
        );
    }

    #[test]
    fn splitting_is_deterministic() {
        let files: Vec<File> = (0..20).map(|i| file(&format!("f{i}"), 7)).collect();
        let original = transition(files);
        let first = split_across_volumes(original.clone(), 30).unwrap();
        let second = split_across_volumes(original.clone(), 30).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn oversized_files_and_zero_capacity_are_rejected() {
        let original = transition(vec![file("huge", 101)]);
        assert_eq!(
            split_across_volumes(original.clone(), 100).unwrap_err(),
            Error::FileTooLarge {
                path: "files/aa/huge".to_string(),
                size: 101,
            }
        );
        assert_eq!(
            split_across_volumes(original.clone(), 0).unwrap_err(),
            Error::NoCapacity
        );
        let split =
            split_across_volumes(transition(vec![file("a", 10), file("b", 10)]), 10).unwrap();
        assert_eq!(split.needs("bundle", 0).unwrap_err(), Error::VolumeZero);
    }

    #[test]
    fn empty_file_lists_do_not_produce_carries() {
        let split = split_across_volumes(transition(vec![]), 10).unwrap();
        assert_eq!(split.carries, Vec::<Transition>::new());
        assert_eq!(split.main.files, Vec::<File>::new());
    }
}
