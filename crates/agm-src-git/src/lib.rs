//! git source: ref lists, git bundles and repository groups (DESIGN §7.2,
//! §7.3; protocol §3.4, §5.3).
//!
//! A git repository is a group of git repos that update together, so that
//! the number of repositories and of state lines stays small (protocol
//! §3.4). A snapshot of the group holds one `.agm-refs` list per repo,
//! which [`parse_refs`] and [`render_refs`] read and write, and its objects
//! travel as one git bundle per repo and transition, which [`bundle_file`]
//! turns into the `volume.json` entry of a transition and [`group_files`]
//! collects for a whole group (protocol §5.3).
//!
//! There is no network here. [`process`] runs the system's `git` for both
//! sides; what to fetch, pack or apply is the caller's part.

pub mod lfs;
pub mod process;

use std::fmt;

use agm_core::naming;
use agm_core::refs::Refs;
use agm_core::store::Hash;
use agm_core::volume::{File, FileKind, is_object_id};

pub use agm_core::refs::RefsError;

// ---------------------------------------------------------------------------
// ref lists
// ---------------------------------------------------------------------------

/// One line of an `.agm-refs` list: one ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefLine {
    /// The object the ref points at: 40 or 64 lowercase hex characters.
    pub object: String,
    /// The refname, e.g. `refs/heads/main`.
    pub name: String,
}

/// A git repo's `.agm-refs` list (protocol §3.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefsFile {
    /// The refs, sorted by refname bytes.
    pub refs: Vec<RefLine>,
    /// The symbolic HEAD, if there is one.
    pub head: Option<String>,
}

/// Read an `.agm-refs` list (protocol §3.4).
///
/// The codec is [`agm_core::refs`], wrapped here only so that the lines
/// have names; every rule is checked there: one line
/// `<object id> <refname>` per ref, sorted by refname bytes, unique
/// refnames, and at most one `@HEAD <refname>` line, last.
///
/// # Errors
/// Returns [`RefsError`] for a line that does not have the shape of the
/// format, an object id that is not 40 or 64 lowercase hex characters, an
/// invalid or repeated refname, refs that are not sorted, or a `@HEAD`
/// line that is misplaced or repeated.
pub fn parse_refs(text: &str) -> Result<RefsFile, RefsError> {
    let refs = Refs::from_text(text)?;
    Ok(RefsFile {
        refs: refs
            .refs
            .into_iter()
            .map(|(object, name)| RefLine { object, name })
            .collect(),
        head: refs.head,
    })
}

/// Write an `.agm-refs` list (protocol §3.4).
///
/// The refs are sorted by refname bytes and the `@HEAD` line, when there
/// is one, is written last. The value itself is not reordered.
///
/// # Errors
/// Returns [`RefsError`] when the list has a repeated refname, an object
/// id that is not 40 or 64 lowercase hex characters, or an invalid
/// refname.
pub fn render_refs(refs: &RefsFile) -> Result<String, RefsError> {
    Refs {
        refs: refs
            .refs
            .iter()
            .map(|line| (line.object.clone(), line.name.clone()))
            .collect(),
        head: refs.head.clone(),
    }
    .to_text()
}

// ---------------------------------------------------------------------------
// bundles
// ---------------------------------------------------------------------------

/// Where a bundle names its tips, each by its own id (protocol §5.3).
pub const TIP_PREFIX: &str = "refs/agm/tips/";

/// One git bundle to put in a volume: the objects of one repo, up to its
/// tips, that the receiving site does not have yet (protocol §5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    /// The full repo id, e.g. `github.com/tokio-rs/tokio`.
    pub repo: String,
    /// Where the bundle was written on the exporting host. It is not the
    /// volume's logical path, which [`bundle_file`] derives from `sha256`.
    pub path: String,
    /// The SHA-256 of the bundle's bytes, as 64 lowercase hex characters.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
    /// Its prerequisites: commits the receiving site already has.
    pub prerequisites: Vec<String>,
    /// Its tips: the object ids the bundle delivers.
    pub tips: Vec<String>,
}

/// A group of git repos that update together, e.g. `git-rust`
/// (protocol §3.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    /// The repository id of the group in the snapshot.
    pub name: String,
    /// The full repo ids the group holds, e.g. `github.com/tokio-rs/tokio`.
    pub repos: Vec<String>,
}

/// An error in a git bundle or in a group of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A bundle's SHA-256 is not 64 lowercase hex characters.
    InvalidSha256(String),
    /// A prerequisite or a tip is not 40 or 64 lowercase hex characters.
    InvalidObjectId(String),
    /// The path derived for a bundle is not a git bundle path
    /// (protocol §5.2).
    InvalidBundleName(String),
    /// A bundle belongs to a repo that is not in the group.
    ForeignRepo(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidSha256(text) => write!(f, "invalid SHA-256 {text:?}"),
            Error::InvalidObjectId(text) => write!(f, "invalid git object id {text:?}"),
            Error::InvalidBundleName(path) => write!(f, "not a git bundle path: {path:?}"),
            Error::ForeignRepo(repo) => write!(f, "bundle for a foreign repo {repo:?}"),
        }
    }
}

impl std::error::Error for Error {}

/// Whether `path` is a git bundle's logical path in a volume
/// (protocol §5.2): `git/<hh>/<h12>-<repo>.bundle`, where `<hh>` is the
/// first two hex digits of the bundle's hash, `<h12>` the next twelve,
/// and the whole path is a valid volume path.
#[must_use]
pub fn is_bundle_path(path: &str) -> bool {
    let mut segments = path.split('/');
    let (Some("git"), Some(directory), Some(file), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };
    let Some(stem) = file.strip_suffix(".bundle") else {
        return false;
    };
    let Some((prefix, name)) = stem.split_once('-') else {
        return false;
    };
    directory.len() == 2
        && is_lower_hex(directory)
        && prefix.len() == 12
        && is_lower_hex(prefix)
        && !name.is_empty()
        && naming::is_volume_path(path)
}

/// Whether every byte of `text` is a lowercase hex digit.
#[must_use]
fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The `volume.json` entry of a git bundle (protocol §5.3).
///
/// The logical path is `git/<hh>/<h12>-<repo>.bundle` (protocol §5.2):
/// `<hh>` and `<h12>` come from the hash in `sha256`, and `<repo>` is the
/// last path segment of the full repo id, so
/// `github.com/tokio-rs/tokio` gives `<h12>-tokio.bundle`.
///
/// # Errors
/// Returns [`Error::InvalidSha256`] when the SHA-256 is not 64 lowercase
/// hex characters, [`Error::InvalidBundleName`] when the derived path is
/// not a git bundle path, and [`Error::InvalidObjectId`] when a
/// prerequisite or a tip is not a 40 or 64 character object id.
pub fn bundle_file(bundle: &Bundle) -> Result<File, Error> {
    let sha256 =
        Hash::from_hex(&bundle.sha256).map_err(|_| Error::InvalidSha256(bundle.sha256.clone()))?;
    let path = naming::git_bundle_path(&sha256, &bundle.repo);
    if !is_bundle_path(&path) {
        return Err(Error::InvalidBundleName(path));
    }
    for id in bundle.prerequisites.iter().chain(&bundle.tips) {
        if !is_object_id(id) {
            return Err(Error::InvalidObjectId(id.clone()));
        }
    }
    Ok(File {
        kind: FileKind::Git,
        path,
        sha256,
        size: bundle.size,
        repo: Some(bundle.repo.clone()),
        prerequisites: bundle.prerequisites.clone(),
        tips: bundle.tips.clone(),
    })
}

/// The header of a git bundle (git's `gitformat-bundle`): the pack follows
/// it. Version 2 for SHA-1 ids, version 3 with its object format for
/// SHA-256 ones, as `git bundle create` chooses.
///
/// `prerequisites` are commits the reader must have. Each tip is named
/// [`TIP_PREFIX`] and its id: a tip may have one name in one snapshot and
/// another in the next, and the `.agm-refs` of each says which
/// (protocol §3.4). The caller sorts both, so the header is a function of
/// the two sets.
#[must_use]
pub fn bundle_header(prerequisites: &[String], tips: &[String]) -> String {
    use fmt::Write as _;
    let mut text = if tips.iter().any(|id| id.len() == 64) {
        "# v3 git bundle\n@object-format=sha256\n".to_string()
    } else {
        "# v2 git bundle\n".to_string()
    };
    for id in prerequisites {
        // The format wants a space, then a comment, here empty.
        let _ = writeln!(text, "-{id} ");
    }
    for id in tips {
        let _ = writeln!(text, "{id} {TIP_PREFIX}{id}");
    }
    text.push('\n');
    text
}

/// The `volume.json` entries of a group's bundles (protocol §5.3).
///
/// Every bundle must belong to a repo of `group`. The entries are sorted
/// by logical path, so the result does not depend on the order of
/// `bundles`.
///
/// # Errors
/// Returns [`Error::ForeignRepo`] for a bundle of a repo that is not one
/// of [`Group::repos`], and otherwise what [`bundle_file`] returns for a
/// bundle that is not valid.
pub fn group_files(group: &Group, bundles: &[Bundle]) -> Result<Vec<File>, Error> {
    let mut files = Vec::with_capacity(bundles.len());
    for bundle in bundles {
        if !group.repos.contains(&bundle.repo) {
            return Err(Error::ForeignRepo(bundle.repo.clone()));
        }
        files.push(bundle_file(bundle)?);
    }
    files.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(files)
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const TOKIO: &str = "github.com/tokio-rs/tokio";
    const RUST: &str = "github.com/rust-lang/rust";
    const MAIN: &str = "refs/heads/main";

    #[test]
    fn bundle_header_golden() {
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(64));
        assert_eq!(
            bundle_header(std::slice::from_ref(&a), std::slice::from_ref(&b)),
            format!("# v2 git bundle\n-{a} \n{b} refs/agm/tips/{b}\n\n")
        );
        assert_eq!(
            bundle_header(&[], std::slice::from_ref(&c)),
            format!("# v3 git bundle\n@object-format=sha256\n{c} refs/agm/tips/{c}\n\n")
        );
    }

    /// A SHA-256 of the given tag, as the bundle's file name is computed
    /// from.
    fn sha256(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// A bundle of `repo`, made from `tag`.
    fn bundle(repo: &str, tag: &str) -> Bundle {
        Bundle {
            repo: repo.to_string(),
            path: format!("bundles/{tag}.bundle"),
            sha256: sha256(tag),
            size: 123_456,
            prerequisites: vec!["0".repeat(40)],
            tips: vec!["a".repeat(40), "b".repeat(64)],
        }
    }

    fn group() -> Group {
        Group {
            name: "git-rust".to_string(),
            repos: vec![TOKIO.to_string(), RUST.to_string()],
        }
    }

    /// The logical path `bundle_file` must derive for a bundle of
    /// [`TOKIO`], whose file name ends in `-tokio.bundle`.
    fn expected_path(bundle: &Bundle) -> String {
        let hex = &bundle.sha256;
        format!("git/{}/{}-tokio.bundle", &hex[..2], &hex[2..14])
    }

    #[test]
    fn a_bundle_becomes_a_git_file_with_its_prerequisites_and_tips() {
        let sample = bundle(TOKIO, "tokio");
        let file = bundle_file(&sample).expect("the bundle is valid");
        assert_eq!(file.kind, FileKind::Git);
        assert_eq!(file.path, expected_path(&sample));
        assert_eq!(file.sha256.to_hex(), sample.sha256);
        assert_eq!(file.size, 123_456);
        assert_eq!(file.repo.as_deref(), Some(TOKIO));
        assert_eq!(file.prerequisites, sample.prerequisites);
        assert_eq!(file.tips, sample.tips);
        // The repo's last path segment names the file, and the hash part
        // is the digest's `<hh>` and `<h12>`.
        let path = &file.path;
        assert!(path.ends_with("-tokio.bundle"), "{path}");
        assert!(is_bundle_path(path), "{path}");
        // A `.git` suffix on the repo id is normalised away.
        let odd = bundle("github.com/tokio-rs/tokio.git", "tokio");
        assert_eq!(
            bundle_file(&odd).expect("a .git suffix is normalised").path,
            file.path
        );
    }

    #[test]
    fn a_sha256_that_is_not_64_lowercase_hex_is_rejected() {
        let good = sha256("tokio");
        for bad in [
            good.to_uppercase(),
            good[..63].to_string(),
            format!("{good}0"),
            "z".repeat(64),
            String::new(),
        ] {
            let sample = Bundle {
                sha256: bad.clone(),
                ..bundle(TOKIO, "tokio")
            };
            assert!(
                matches!(bundle_file(&sample), Err(Error::InvalidSha256(text)) if text == bad),
                "accepted SHA-256 {bad:?}"
            );
        }
    }

    #[test]
    fn an_object_id_that_is_not_40_or_64_lowercase_hex_is_rejected() {
        let bad: Vec<String> = vec![
            String::new(),
            "xyz".to_string(),
            "0".repeat(39),
            "A".repeat(40),
            "0".repeat(65),
        ];
        for id in &bad {
            let mut with_bad_prerequisite = bundle(TOKIO, "tokio");
            with_bad_prerequisite.prerequisites = vec![id.clone()];
            assert!(
                matches!(
                    bundle_file(&with_bad_prerequisite),
                    Err(Error::InvalidObjectId(text)) if text == id.as_str()
                ),
                "accepted prerequisite {id:?}"
            );
            let mut with_bad_tip = bundle(TOKIO, "tokio");
            with_bad_tip.tips = vec![id.clone()];
            assert!(
                matches!(
                    bundle_file(&with_bad_tip),
                    Err(Error::InvalidObjectId(text)) if text == id.as_str()
                ),
                "accepted tip {id:?}"
            );
        }
        // No prerequisites at all is fine: a seed bundle starts from
        // nothing.
        let mut seed = bundle(TOKIO, "tokio");
        seed.prerequisites = Vec::new();
        assert!(
            bundle_file(&seed)
                .expect("a seed bundle is valid")
                .prerequisites
                .is_empty(),
            "a seed bundle has no prerequisites"
        );
    }

    #[test]
    fn bundle_paths_have_the_protocol_shape() {
        // The example of protocol §5.3.
        assert!(is_bundle_path("git/7c/41d09a2b3e5f-tokio.bundle"));
        let hex = sha256("tokio");
        let good = format!("git/{}/{}-tokio.bundle", &hex[..2], &hex[2..14]);
        assert!(is_bundle_path(&good), "{good}");
        let empty_name = format!("git/{}/{}-.bundle", &hex[..2], &hex[2..14]);
        for bad in [
            good.replacen("git/", "files/", 1),  // wrong directory
            good.replacen(".bundle", ".zip", 1), // wrong extension
            good.replacen(".bundle", "", 1),     // no extension
            good.replacen('-', "", 1),           // no separator
            good.replacen(&hex[..2], "zz", 1),   // not hex
            good.replacen(&hex[..2], "FF", 1),   // upper-case hex
            format!("{good}/extra"),             // too deep
            empty_name,                          // nothing to name the file
        ] {
            assert!(!is_bundle_path(&bad), "accepted {bad:?}");
        }
        // `<hh>` must be the first two hex digits of the hash and `<h12>`
        // the next twelve, so a one-character directory is not the shape.
        let short_directory = format!("git/{}/{}-tokio.bundle", &hex[..1], &hex[1..13]);
        assert!(!is_bundle_path(&short_directory), "{short_directory}");
        let too_long = format!("git/{}/{}-tokio.bundle", &hex[..3], &hex[3..15]);
        assert!(!is_bundle_path(&too_long), "{too_long}");
    }

    #[test]
    fn two_bundles_are_sorted_by_path() {
        let one = bundle(TOKIO, "one");
        let two = bundle(TOKIO, "two");
        let derived = vec![expected_path(&one), expected_path(&two)];
        assert_ne!(derived[0], derived[1], "the tags give different paths");
        let mut sorted = derived.clone();
        sorted.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        // Either input order gives the same, path-sorted result.
        for input in [vec![one.clone(), two.clone()], vec![two, one]] {
            let files = group_files(&group(), &input).expect("both are valid");
            let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
            assert_eq!(paths, sorted);
            assert!(files.iter().all(|file| file.kind == FileKind::Git));
        }
    }

    #[test]
    fn a_bundle_of_a_foreign_repo_is_rejected_by_name() {
        let foreign = bundle("github.com/other/repo", "other");
        let err = group_files(&group(), std::slice::from_ref(&foreign)).expect_err("foreign");
        assert!(
            matches!(&err, Error::ForeignRepo(repo) if repo == "github.com/other/repo"),
            "{err}"
        );
        assert!(err.to_string().contains("github.com/other/repo"), "{err}");
        // A group of another repo rejects this one in the same way.
        let only_rust = Group {
            name: "git-rust".to_string(),
            repos: vec![RUST.to_string()],
        };
        let tokio = bundle(TOKIO, "tokio");
        assert!(matches!(
            group_files(&only_rust, &[tokio]),
            Err(Error::ForeignRepo(repo)) if repo == TOKIO
        ));
    }

    #[test]
    fn grouping_is_deterministic() {
        let bundles = vec![
            bundle(TOKIO, "one"),
            bundle(RUST, "rust"),
            bundle(TOKIO, "two"),
        ];
        let first = group_files(&group(), &bundles).expect("all are valid");
        let mut reversed = bundles.clone();
        reversed.reverse();
        let second = group_files(&group(), &reversed).expect("all are valid");
        assert_eq!(first, second);
        assert_eq!(first.len(), 3);
        // Every repo of the group is represented, and each file is valid.
        let repos: Vec<&str> = first
            .iter()
            .filter_map(|file| file.repo.as_deref())
            .collect();
        assert!(repos.contains(&TOKIO));
        assert!(repos.contains(&RUST));
        assert!(first.iter().all(|file| is_bundle_path(&file.path)));
        // Paths are unique, so the sorted order is the whole order.
        let paths: Vec<&str> = first.iter().map(|file| file.path.as_str()).collect();
        let unique: std::collections::BTreeSet<&str> = paths.iter().copied().collect();
        assert_eq!(unique.len(), paths.len());
    }

    #[test]
    fn the_agm_refs_codec_round_trips_one_ref_and_a_head() {
        let list = RefsFile {
            refs: vec![RefLine {
                object: "a".repeat(40),
                name: MAIN.to_string(),
            }],
            head: Some(MAIN.to_string()),
        };
        let text = render_refs(&list).expect("the list renders");
        assert_eq!(text, format!("{} {MAIN}\n@HEAD {MAIN}\n", "a".repeat(40)));
        assert_eq!(parse_refs(&text).expect("the text parses"), list);
        // The codec is `agm_core::refs`, so its rules apply unchanged.
        let unsorted = format!(
            "{} {MAIN}\n{} refs/heads/develop\n",
            "a".repeat(40),
            "b".repeat(40)
        );
        let err = parse_refs(&unsorted).expect_err("unsorted");
        assert!(matches!(err, RefsError::RefsNotSorted), "{err}");
        let repeated = RefsFile {
            refs: vec![
                RefLine {
                    object: "a".repeat(40),
                    name: MAIN.to_string(),
                },
                RefLine {
                    object: "b".repeat(40),
                    name: MAIN.to_string(),
                },
            ],
            head: None,
        };
        assert!(matches!(
            render_refs(&repeated),
            Err(RefsError::DuplicateRefname(name)) if name == MAIN
        ));
        // HEAD is optional.
        let headless = RefsFile {
            refs: vec![RefLine {
                object: "c".repeat(64),
                name: MAIN.to_string(),
            }],
            head: None,
        };
        let text = render_refs(&headless).expect("the list renders");
        assert!(!text.contains("@HEAD"));
        assert_eq!(parse_refs(&text).expect("the text parses"), headless);
    }
}
