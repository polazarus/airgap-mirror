//! Snapshot roots (protocol §3.1).
//!
//! A root is a CJSON blob that names one snapshot of one repository. Its
//! hash is the snapshot id, so the encoding is fixed: field set, field
//! order (protocol §3.1's), and value ranges.

use crate::cjson;
use crate::store::Hash;

/// The format tag of a root document that names no upstream.
pub const FORMAT: &str = "snapshot/1";

/// The format tag of a root document that names its upstream (decision 38,
/// B20): `upstream` and, for apt, `suites`.
pub const FORMAT_VIEW: &str = "snapshot/2";

/// The most suites one root names.
pub const MAX_SUITES: usize = 1024;

/// The longest suite, in characters.
pub const MAX_SUITE: usize = 512;

/// The longest `upstream_point`, in characters.
pub const MAX_UPSTREAM_POINT: usize = 200;

/// The longest repository id, in characters.
pub const MAX_REPOSITORY: usize = 64;

/// The source type of a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Debian or Ubuntu archive.
    Apt,
    /// `crates.io`.
    Cargo,
    /// `PyPI`.
    Pypi,
    /// rustup.
    Rustup,
    /// `uv` and python-build-standalone.
    Uv,
    /// A group of git repositories.
    Git,
    /// GitHub release assets.
    GithubRelease,
    /// A generic URL source.
    Http,
}

impl Kind {
    /// Whether a root of this kind lists in `repositories` what it serves,
    /// and overlaps another by it (protocol §3.1).
    #[must_use]
    pub fn names_repositories(self) -> bool {
        matches!(self, Self::Git | Self::GithubRelease)
    }

    /// The name used in the document.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Apt => "apt",
            Kind::Cargo => "cargo",
            Kind::Pypi => "pypi",
            Kind::Rustup => "rustup",
            Kind::Uv => "uv",
            Kind::Git => "git",
            Kind::GithubRelease => "github-release",
            Kind::Http => "http",
        }
    }

    /// Parse a source type name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "apt" => Kind::Apt,
            "cargo" => Kind::Cargo,
            "pypi" => Kind::Pypi,
            "rustup" => Kind::Rustup,
            "uv" => Kind::Uv,
            "git" => Kind::Git,
            "github-release" => Kind::GithubRelease,
            "http" => Kind::Http,
            _ => return None,
        })
    }
}

/// A snapshot root (protocol §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// The repository id.
    pub repository: String,
    /// The repository's source type.
    pub kind: Kind,
    /// The snapshot's sequence number in its repository's history.
    pub seq: u64,
    /// The planning run's reference time (informative).
    pub created: String,
    /// Free text identifying the upstream state.
    pub upstream_point: String,
    /// The root of snapshot `seq - 1`, or `None` for `seq = 1`.
    pub parent: Option<Hash>,
    /// The top tree node.
    pub tree: Hash,
    /// The number of file leaves.
    pub files: u64,
    /// The number of file bytes.
    pub bytes: u64,
    /// The upstream this repository is a view of, when it names one
    /// (`snapshot/2`); `None` reads as its own upstream.
    pub view: Option<View>,
}

/// What a `snapshot/2` root says of its upstream (protocol §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    /// The upstream id.
    pub upstream: String,
    /// For apt, the suites the snapshot serves, each as the URL of its
    /// `dists/<suite>` directory, sorted and unique; empty for other kinds.
    pub suites: Vec<String>,
    /// For `github-release`, the sorted `owner/repository` names whose
    /// paths this root serves (F2); for `git`, its sorted repos,
    /// `<host>/<path>` (G3); empty for other kinds (protocol §3.1).
    pub repositories: Vec<String>,
}

/// A root error.
#[derive(Debug)]
pub enum Error {
    /// The document is not valid CJSON.
    Cjson(cjson::Error),
    /// The top level is not an object.
    NotAnObject,
    /// The document does not read as a root: its syntax, a field of the
    /// wrong type or unknown, with `serde_json`'s line and column.
    Parse(String),
    /// A required field is missing.
    Missing(&'static str),
    /// A field that the protocol does not define.
    UnknownField(String),
    /// A field has the wrong type.
    WrongType(&'static str),
    /// `agm` is not `snapshot/1`.
    BadFormat(String),
    /// An unknown source type.
    UnknownKind(String),
    /// A repository id that does not match the pattern.
    BadRepository(String),
    /// A `created` value that is not RFC 3339 UTC with second precision.
    BadTimestamp(String),
    /// An `upstream_point` that is not printable ASCII or too long.
    BadUpstreamPoint(String),
    /// A hash field that is not 64 lowercase hex characters.
    BadHash(&'static str, String),
    /// `parent` is set for `seq = 1`, or missing for a later one.
    BadParent,
    /// The sequence number is zero.
    BadSeq,
    /// An `upstream` that is not an id, or `suites` that are not a sorted
    /// list of distinct suites, or that the kind does not take.
    BadView(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cjson(e) => write!(f, "invalid CJSON: {e}"),
            Error::NotAnObject => write!(f, "a root must be a JSON object"),
            Error::Parse(message) => write!(f, "{message}"),
            Error::Missing(field) => write!(f, "missing field {field:?}"),
            Error::UnknownField(field) => write!(f, "unknown field {field:?}"),
            Error::WrongType(field) => write!(f, "field {field:?} has the wrong type"),
            Error::BadFormat(value) => write!(f, "unknown format tag {value:?}"),
            Error::UnknownKind(value) => write!(f, "unknown repository kind {value:?}"),
            Error::BadRepository(value) => write!(f, "invalid repository id {value:?}"),
            Error::BadTimestamp(value) => {
                write!(f, "invalid timestamp {value:?}, want RFC 3339 UTC")
            }
            Error::BadUpstreamPoint(value) => {
                write!(f, "invalid upstream_point {value:?}")
            }
            Error::BadHash(field, value) => write!(f, "invalid hash in {field:?}: {value:?}"),
            Error::BadParent => write!(f, "parent does not match the sequence number"),
            Error::BadSeq => write!(f, "seq must be at least 1"),
            Error::BadView(what) => write!(f, "invalid upstream: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<cjson::Error> for Error {
    fn from(e: cjson::Error) -> Self {
        Error::Cjson(e)
    }
}

/// A root as read: every field optional, so a missing one is
/// [`Error::Missing`], and checked as it is converted (decision 43).
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RootIn {
    #[serde(default, deserialize_with = "cjson::some")]
    agm: Option<String>,
    #[serde(default, deserialize_with = "cjson::some")]
    repository: Option<String>,
    #[serde(default, deserialize_with = "cjson::some")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "cjson::some")]
    upstream: Option<String>,
    #[serde(default, deserialize_with = "cjson::some")]
    suites: Option<Vec<String>>,
    #[serde(default, deserialize_with = "cjson::some")]
    repositories: Option<Vec<String>>,
    #[serde(default, deserialize_with = "cjson::some")]
    seq: Option<cjson::Int53>,
    #[serde(default, deserialize_with = "cjson::some")]
    created: Option<String>,
    #[serde(default, deserialize_with = "cjson::some")]
    upstream_point: Option<String>,
    /// Present, `null` or a hash.
    #[serde(default, deserialize_with = "cjson::nullable")]
    #[allow(
        clippy::option_option,
        reason = "absent (refused), null (the first snapshot) and a hash are three cases"
    )]
    parent: Option<Option<Hash>>,
    #[serde(default, deserialize_with = "cjson::some")]
    tree: Option<Hash>,
    #[serde(default, deserialize_with = "cjson::some")]
    files: Option<cjson::Int53>,
    #[serde(default, deserialize_with = "cjson::some")]
    bytes: Option<cjson::Int53>,
}

impl serde::Serialize for Root {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut out = serializer.serialize_struct("Root", 13)?;
        out.serialize_field(
            "agm",
            if self.view.is_some() {
                FORMAT_VIEW
            } else {
                FORMAT
            },
        )?;
        out.serialize_field("repository", &self.repository)?;
        out.serialize_field("kind", self.kind.as_str())?;
        if let Some(view) = &self.view {
            out.serialize_field("upstream", &view.upstream)?;
            if self.kind == Kind::Apt {
                out.serialize_field("suites", &view.suites)?;
            }
            if self.kind.names_repositories() {
                out.serialize_field("repositories", &view.repositories)?;
            }
        }
        out.serialize_field("seq", &self.seq)?;
        out.serialize_field("created", &self.created)?;
        out.serialize_field("upstream_point", &self.upstream_point)?;
        out.serialize_field("parent", &self.parent)?;
        out.serialize_field("tree", &self.tree)?;
        out.serialize_field("files", &self.files)?;
        out.serialize_field("bytes", &self.bytes)?;
        out.end()
    }
}

impl Root {
    /// Serialise the root as CJSON (protocol §3.1).
    ///
    /// # Errors
    /// Returns an error if a field is out of range or CJSON cannot encode
    /// the value.
    pub fn to_cjson(&self) -> Result<String, Error> {
        self.validate()?;
        Ok(cjson::to_string(self)?)
    }

    /// The snapshot id: the hash of the canonical bytes.
    ///
    /// # Errors
    /// See [`Root::to_cjson`].
    pub fn id(&self) -> Result<Hash, Error> {
        let text = self.to_cjson()?;
        Ok(Hash::of(text.as_bytes()))
    }

    /// Parse a root strictly (protocol §1 and §3.1).
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types, an
    /// unknown format tag or kind, invalid ranges, and CJSON violations.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        let input: RootIn =
            cjson::from_reader(text.as_bytes()).map_err(|error| Error::Parse(error.to_string()))?;
        let format = input.agm.ok_or(Error::Missing("agm"))?;
        let has_view = match format.as_str() {
            FORMAT => false,
            FORMAT_VIEW => true,
            _ => return Err(Error::BadFormat(format)),
        };
        if !has_view {
            if input.upstream.is_some() {
                return Err(Error::UnknownField("upstream".to_string()));
            }
            if input.suites.is_some() {
                return Err(Error::UnknownField("suites".to_string()));
            }
            if input.repositories.is_some() {
                return Err(Error::UnknownField("repositories".to_string()));
            }
        }
        let repository = input.repository.ok_or(Error::Missing("repository"))?;
        if !is_repository_id(&repository) {
            return Err(Error::BadRepository(repository));
        }
        let kind_text = input.kind.ok_or(Error::Missing("kind"))?;
        let kind = Kind::parse(&kind_text).ok_or(Error::UnknownKind(kind_text))?;
        let seq = input.seq.ok_or(Error::Missing("seq"))?.get();
        if seq == 0 {
            return Err(Error::BadSeq);
        }
        let created = input.created.ok_or(Error::Missing("created"))?;
        if !is_rfc3339_utc(&created) {
            return Err(Error::BadTimestamp(created));
        }
        let upstream_point = input
            .upstream_point
            .ok_or(Error::Missing("upstream_point"))?;
        if !is_upstream_point(&upstream_point) {
            return Err(Error::BadUpstreamPoint(upstream_point));
        }
        let parent = input.parent.ok_or(Error::Missing("parent"))?;
        if parent.is_some() != (seq > 1) {
            return Err(Error::BadParent);
        }
        let view = if has_view {
            let upstream = input.upstream.ok_or(Error::Missing("upstream"))?;
            let suites = match input.suites {
                None if kind == Kind::Apt => return Err(Error::Missing("suites")),
                None => Vec::new(),
                Some(_) if kind != Kind::Apt => {
                    return Err(Error::BadView(format!(
                        "suites in a {} root",
                        kind.as_str()
                    )));
                }
                Some(suites) => suites,
            };
            let repositories = match input.repositories {
                None if kind.names_repositories() => {
                    return Err(Error::Missing("repositories"));
                }
                None => Vec::new(),
                Some(_) if !kind.names_repositories() => {
                    return Err(Error::BadView(format!(
                        "repositories in a {} root",
                        kind.as_str()
                    )));
                }
                Some(repositories) => repositories,
            };
            Some(View {
                upstream,
                suites,
                repositories,
            })
        } else {
            None
        };
        let root = Self {
            repository,
            kind,
            seq,
            created,
            upstream_point,
            parent,
            tree: input.tree.ok_or(Error::Missing("tree"))?,
            files: input.files.ok_or(Error::Missing("files"))?.get(),
            bytes: input.bytes.ok_or(Error::Missing("bytes"))?.get(),
            view,
        };
        root.validate()?;
        Ok(root)
    }

    /// The upstream this root's repository is a view of: the one it names,
    /// or else the repository itself (decision 38).
    #[must_use]
    pub fn upstream(&self) -> &str {
        self.view
            .as_ref()
            .map_or(&self.repository, |view| &view.upstream)
    }

    /// What `self` and `other`, roots of two repositories, would both serve
    /// on one site (decision 38, B24), whatever upstreams they name: `None`
    /// when nothing; else the suites they share, empty when they share a
    /// whole index.
    ///
    /// Two apt roots that list suites share the suite URLs both list. Two
    /// distinct rustup repositories always share the fixed upstream hosts,
    /// whatever their upstreams or leaves. Other roots of one kind share
    /// everything when they name the same upstream, or when the kind serves
    /// one index on a fixed host (cargo, `PyPI`, protocol §3.3). Roots of
    /// different kinds serve different paths.
    #[must_use]
    pub fn shared_with(&self, other: &Root) -> Option<Vec<String>> {
        if self.repository == other.repository || self.kind != other.kind {
            return None;
        }
        if self.kind == Kind::Rustup {
            return Some(Vec::new());
        }
        let suites = |root: &Root| {
            root.view
                .as_ref()
                .filter(|view| !view.suites.is_empty())
                .map(|view| view.suites.clone())
        };
        if self.kind.names_repositories() {
            let mine = self.view.as_ref().map(|view| &view.repositories);
            let theirs = other.view.as_ref().map(|view| &view.repositories);
            if let (Some(mine), Some(theirs)) = (mine, theirs) {
                let shared: Vec<String> = mine
                    .iter()
                    .filter(|repository| theirs.contains(repository))
                    .cloned()
                    .collect();
                return (!shared.is_empty()).then_some(shared);
            }
        }
        match (suites(self), suites(other)) {
            (Some(mine), Some(theirs)) => {
                let shared: Vec<String> = mine
                    .into_iter()
                    .filter(|suite| theirs.contains(suite))
                    .collect();
                (!shared.is_empty()).then_some(shared)
            }
            _ => (self.upstream() == other.upstream() || self.kind.index_host().is_some())
                .then(Vec::new),
        }
    }

    fn validate(&self) -> Result<(), Error> {
        if !is_repository_id(&self.repository) {
            return Err(Error::BadRepository(self.repository.clone()));
        }
        if self.seq == 0 {
            return Err(Error::BadSeq);
        }
        if !is_rfc3339_utc(&self.created) {
            return Err(Error::BadTimestamp(self.created.clone()));
        }
        if !is_upstream_point(&self.upstream_point) {
            return Err(Error::BadUpstreamPoint(self.upstream_point.clone()));
        }
        if self.parent.is_some() != (self.seq > 1) {
            return Err(Error::BadParent);
        }
        if self.kind.names_repositories() && self.view.is_none() {
            return Err(Error::BadView(format!(
                "a {} root requires a snapshot/2 view with repositories",
                self.kind.as_str()
            )));
        }
        if let Some(view) = &self.view {
            check_view(view, self.kind)?;
        }
        Ok(())
    }
}

/// Check the `repositories` of a root whose kind names them: 1 to
/// [`MAX_SUITES`], sorted and distinct, each a GitHub `owner/repository`
/// or, for `git`, a `<host>/<path>` (protocol §3.1).
fn check_repositories(view: &View, kind: Kind) -> Result<(), Error> {
    let what = kind.as_str();
    if !view.suites.is_empty() {
        return Err(Error::BadView(format!("suites in a {what} root")));
    }
    if view.repositories.is_empty() || view.repositories.len() > MAX_SUITES {
        return Err(Error::BadView(format!(
            "{} repositories in a {what} root, want 1 to {MAX_SUITES}",
            view.repositories.len()
        )));
    }
    for repository in &view.repositories {
        let valid = if kind == Kind::Git {
            crate::refs::is_repo(repository)
        } else {
            is_github_repository(repository)
        };
        if !valid {
            return Err(Error::BadView(format!("{what} repository {repository:?}")));
        }
    }
    if view.repositories.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(Error::BadView(format!(
            "{what} repositories not sorted and distinct"
        )));
    }
    Ok(())
}

/// Whether `text` is an `owner/repository` name of GitHub.
fn is_github_repository(text: &str) -> bool {
    let valid = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && !part.starts_with(".agm-")
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    };
    text.split_once('/')
        .is_some_and(|(owner, name)| valid(owner) && valid(name))
}

/// Whether `view` is valid for a root of `kind`: an upstream id, and for
/// apt one to [`MAX_SUITES`] suites, sorted and distinct, each 1 to
/// [`MAX_SUITE`] printable ASCII characters without a space.
fn check_view(view: &View, kind: Kind) -> Result<(), Error> {
    if kind == Kind::Apt && !view.repositories.is_empty() {
        return Err(Error::BadView("repositories in an apt root".to_string()));
    }
    if !is_repository_id(&view.upstream) {
        return Err(Error::BadView(format!("upstream {:?}", view.upstream)));
    }
    if kind.names_repositories() {
        return check_repositories(view, kind);
    }
    if kind != Kind::Apt {
        return if view.suites.is_empty() && view.repositories.is_empty() {
            Ok(())
        } else {
            Err(Error::BadView(format!(
                "suites or repositories in a {} root",
                kind.as_str()
            )))
        };
    }
    if view.suites.is_empty() || view.suites.len() > MAX_SUITES {
        return Err(Error::BadView(format!(
            "{} suites, want 1 to {MAX_SUITES}",
            view.suites.len()
        )));
    }
    for suite in &view.suites {
        if suite.is_empty()
            || suite.len() > MAX_SUITE
            || !suite.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err(Error::BadView(format!("suite {suite:?}")));
        }
    }
    if view.suites.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(Error::BadView("suites not sorted and distinct".to_string()));
    }
    Ok(())
}

/// Whether `text` is a valid repository id (protocol §1):
/// `[a-z0-9][a-z0-9.-]{0,63}`.
#[must_use]
pub fn is_repository_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_REPOSITORY {
        return false;
    }
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    rest.iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

/// Whether `text` is `YYYY-MM-DDTHH:MM:SSZ` with a valid calendar date
/// (protocol §1: RFC 3339 UTC, second precision).
///
/// `jiff` parses it; the text must also be exactly what `jiff` prints for
/// that instant, which refuses fractions, offsets, lowercase `t` or `z`, and
/// leap seconds.
#[must_use]
pub fn is_rfc3339_utc(text: &str) -> bool {
    parse_rfc3339_utc(text).is_some()
}

/// The instant `text` names, if it is `YYYY-MM-DDTHH:MM:SSZ` (see
/// [`is_rfc3339_utc`]).
#[must_use]
pub fn parse_rfc3339_utc(text: &str) -> Option<jiff::Timestamp> {
    let at = text.parse::<jiff::Timestamp>().ok()?;
    (text.len() == 20 && at.subsec_nanosecond() == 0 && at.to_string() == text).then_some(at)
}

/// Whether `text` is at most [`MAX_UPSTREAM_POINT`] printable ASCII
/// characters.
#[must_use]
pub fn is_upstream_point(text: &str) -> bool {
    text.len() <= MAX_UPSTREAM_POINT && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn sample() -> Root {
        Root {
            repository: "crates-top5000".to_string(),
            kind: Kind::Cargo,
            seq: 42,
            created: "2026-12-08T19:47:50Z".to_string(),
            upstream_point: "db-dump 2026-12-08".to_string(),
            parent: Some(hash(0xaa)),
            tree: hash(0xbb),
            files: 1_834_211,
            bytes: 212_345_678_901,
            view: None,
        }
    }

    #[test]
    fn roundtrips_and_has_a_stable_id() {
        let root = sample();
        let text = root.to_cjson().unwrap();
        assert_eq!(Root::from_cjson(&text).unwrap(), root);
        assert_eq!(root.id().unwrap(), Hash::of(text.as_bytes()));
        // The bytes, in the order protocol §3.1 declares.
        assert_eq!(
            text,
            concat!(
                r#"{"agm":"snapshot/1","repository":"crates-top5000","kind":"cargo","seq":42,"#,
                r#""created":"2026-12-08T19:47:50Z","upstream_point":"db-dump 2026-12-08","#,
                r#""parent":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","#,
                r#""tree":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","#,
                r#""files":1834211,"bytes":212345678901}"#
            )
        );
    }

    fn apt_view(repository: &str, suites: &[&str]) -> Root {
        Root {
            repository: repository.to_string(),
            kind: Kind::Apt,
            view: Some(View {
                upstream: "debian".to_string(),
                suites: suites.iter().map(ToString::to_string).collect(),
                repositories: Vec::new(),
            }),
            ..sample()
        }
    }

    const TRIXIE: &str = "https://deb.debian.org/debian/dists/trixie";
    const SECURITY: &str = "https://deb.debian.org/debian-security/dists/trixie-security";
    const BOOKWORM: &str = "https://deb.debian.org/debian/dists/bookworm";

    #[test]
    fn a_view_names_its_upstream_in_snapshot_2() {
        // Sorted bytewise: `debian-security` before `debian/`.
        let root = apt_view("debian-13", &[SECURITY, TRIXIE]);
        let text = root.to_cjson().unwrap();
        // `upstream` and `suites` come after `kind` (protocol §3.1).
        assert!(
            text.starts_with(&format!(
                r#"{{"agm":"snapshot/2","repository":"debian-13","kind":"apt","upstream":"debian","suites":["{SECURITY}","{TRIXIE}"],"seq":42,"#
            )),
            "{text}"
        );
        assert_eq!(Root::from_cjson(&text).unwrap(), root);
        assert_eq!(root.upstream(), "debian");
        // A cargo view names its upstream and no suites.
        let cargo = Root {
            view: Some(View {
                upstream: "crates-io".to_string(),
                suites: Vec::new(),
                repositories: Vec::new(),
            }),
            ..sample()
        };
        let text = cargo.to_cjson().unwrap();
        assert!(!text.contains("suites"), "{text}");
        assert_eq!(Root::from_cjson(&text).unwrap(), cargo);
        // No view: snapshot/1, its own upstream; the new fields are unknown.
        let own = sample();
        assert_eq!(own.upstream(), "crates-top5000");
        let text = own.to_cjson().unwrap();
        let with = text.replace(r#""tree":"#, r#""upstream":"x","tree":"#);
        assert!(matches!(
            Root::from_cjson(&with),
            Err(Error::UnknownField(field)) if field == "upstream"
        ));
    }

    #[test]
    fn bad_views_are_refused() {
        let bad = |root: Root| matches!(root.to_cjson(), Err(Error::BadView(_)));
        assert!(bad(apt_view("debian-13", &[])), "apt names its suites");
        assert!(bad(apt_view("debian-13", &[TRIXIE, BOOKWORM])), "sorted");
        assert!(bad(apt_view("debian-13", &[TRIXIE, TRIXIE])), "distinct");
        assert!(bad(apt_view("debian-13", &["a suite"])), "no space");
        let mut root = apt_view("debian-13", &[TRIXIE]);
        root.view.as_mut().unwrap().upstream = "Debian".to_string();
        assert!(bad(root), "an upstream id");
        let cargo = Root {
            view: Some(View {
                upstream: "crates-io".to_string(),
                suites: vec![TRIXIE.to_string()],
                repositories: Vec::new(),
            }),
            ..sample()
        };
        assert!(bad(cargo), "suites are apt's");
        // Parsing refuses the same, and an apt view without suites.
        let text = apt_view("debian-13", &[TRIXIE]).to_cjson().unwrap();
        let without = text.replace(&format!(r#""suites":["{TRIXIE}"],"#), "");
        assert!(matches!(
            Root::from_cjson(&without),
            Err(Error::Missing("suites"))
        ));
    }

    #[test]
    fn views_share_what_they_both_serve() {
        let thirteen = apt_view("debian-13", &[SECURITY, TRIXIE]);
        let twelve = apt_view("debian-12", &[BOOKWORM]);
        let dev = apt_view("debian-13-dev", &[TRIXIE]);
        assert_eq!(thirteen.shared_with(&twelve), None);
        assert_eq!(thirteen.shared_with(&dev), Some(vec![TRIXIE.to_string()]));
        assert_eq!(thirteen.shared_with(&thirteen), None, "itself");
        // The upstream does not matter: a suite is served at one URL.
        let mut other = apt_view("debian-13-mirror", &[TRIXIE]);
        other.view.as_mut().unwrap().upstream = "mirror".to_string();
        assert_eq!(thirteen.shared_with(&other), Some(vec![TRIXIE.to_string()]));
        // An apt root that names no suites shares its whole upstream.
        let mut own = apt_view("debian", &[TRIXIE]);
        own.view = None;
        assert_eq!(thirteen.shared_with(&own), Some(Vec::new()));
        own.repository = "ubuntu".to_string();
        assert_eq!(thirteen.shared_with(&own), None, "another upstream");
        // Two cargo roots share the one index host, whatever their upstreams;
        // roots of different kinds never overlap.
        let top = Root {
            repository: "crates-top".to_string(),
            ..sample()
        };
        assert_eq!(sample().shared_with(&top), Some(Vec::new()));
        assert_eq!(sample().shared_with(&thirteen), None);
        // Every distinct rustup repository overlaps on the fixed hosts,
        // regardless of upstream names, views, or disjoint selected leaves.
        let rustup = |repository: &str, upstream: &str| Root {
            repository: repository.to_string(),
            kind: Kind::Rustup,
            view: Some(View {
                upstream: upstream.to_string(),
                suites: Vec::new(),
                repositories: Vec::new(),
            }),
            ..sample()
        };
        assert_eq!(
            rustup("stable", "one").shared_with(&rustup("nightly", "two")),
            Some(Vec::new())
        );
    }

    #[test]
    fn github_release_roots_overlap_per_owner_and_repository() {
        let github = |repository: &str, repos: &[&str]| Root {
            repository: repository.to_string(),
            kind: Kind::GithubRelease,
            view: Some(View {
                upstream: repository.to_string(),
                suites: Vec::new(),
                repositories: repos.iter().map(|repo| (*repo).to_string()).collect(),
            }),
            ..sample()
        };
        let one = github("one", &["BurntSushi/ripgrep", "cli/cli"]);
        let same = github("same", &["cli/cli"]);
        let disjoint = github("disjoint", &["astral-sh/uv"]);
        assert_eq!(one.shared_with(&same), Some(vec!["cli/cli".to_string()]));
        assert_eq!(one.shared_with(&disjoint), None);
        assert_eq!(one.shared_with(&sample()), None, "another kind");
        let text = one.to_cjson().unwrap();
        assert!(text.contains(
            r#""kind":"github-release","upstream":"one","repositories":["BurntSushi/ripgrep","cli/cli"]"#
        ));
        assert_eq!(Root::from_cjson(&text).unwrap(), one);
        let unsorted = github("bad", &["cli/cli", "BurntSushi/ripgrep"]);
        assert!(matches!(unsorted.to_cjson(), Err(Error::BadView(_))));
        let wrong_kind = Root {
            view: Some(View {
                repositories: vec!["cli/cli".to_string()],
                ..one.view.clone().unwrap()
            }),
            ..sample()
        };
        assert!(matches!(wrong_kind.to_cjson(), Err(Error::BadView(_))));
        for repositories in [[".agm-owner/repo"], ["owner/.agm-repo"]] {
            assert!(matches!(
                github("hidden", &repositories).to_cjson(),
                Err(Error::BadView(_))
            ));
        }
        let no_view = Root {
            view: None,
            ..one.clone()
        };
        assert!(matches!(no_view.to_cjson(), Err(Error::BadView(_))));
        let snapshot1 = text
            .replacen("\"agm\":\"snapshot/2\"", "\"agm\":\"snapshot/1\"", 1)
            .replace(
                "\"upstream\":\"one\",\"repositories\":[\"BurntSushi/ripgrep\",\"cli/cli\"],",
                "",
            );
        assert!(matches!(
            Root::from_cjson(&snapshot1),
            Err(Error::BadView(_))
        ));
    }

    #[test]
    fn first_snapshot_has_a_null_parent() {
        let mut root = sample();
        root.seq = 1;
        root.parent = None;
        let text = root.to_cjson().unwrap();
        assert!(text.contains(r#""parent":null"#));
        assert_eq!(Root::from_cjson(&text).unwrap(), root);
        // A mismatch in either direction is rejected.
        root.seq = 1;
        root.parent = Some(hash(1));
        assert!(matches!(root.to_cjson(), Err(Error::BadParent)));
        root.seq = 7;
        root.parent = None;
        assert!(matches!(root.to_cjson(), Err(Error::BadParent)));
    }

    #[test]
    fn unknown_or_missing_fields_are_rejected() {
        let text = sample().to_cjson().unwrap();
        let with_extra = text.replace(r#""seq":42,"#, r#""seq":42,"extra":1,"#);
        assert!(matches!(
            Root::from_cjson(&with_extra),
            Err(Error::Parse(message)) if message.contains("unknown field `extra`")
        ));
        let without_files = text.replace(r#","files":1834211"#, "");
        assert!(matches!(
            Root::from_cjson(&without_files),
            Err(Error::Missing("files"))
        ));
    }

    #[test]
    fn bad_values_are_rejected() {
        let text = sample().to_cjson().unwrap();
        for (from, to, what) in [
            (r#""kind":"cargo""#, r#""kind":"npm""#, "kind"),
            (
                r#""repository":"crates-top5000""#,
                r#""repository":"Crates""#,
                "repository",
            ),
            (r#""seq":42"#, r#""seq":0"#, "seq"),
            (
                r#""created":"2026-12-08T19:47:50Z""#,
                r#""created":"2026-12-08 19:47:50""#,
                "created",
            ),
            (r#""files":1834211"#, r#""files":"many""#, "files"),
        ] {
            let broken = text.replace(from, to);
            let err = Root::from_cjson(&broken);
            assert!(err.is_err(), "{what} was accepted");
        }
        // A tree hash that is not 64 lowercase hex characters.
        let broken = text.replace(&hash(0xbb).to_hex(), &"Z".repeat(64));
        assert!(matches!(
            Root::from_cjson(&broken),
            Err(Error::Parse(message)) if message.contains("is not a hash")
        ));
        // A float, which CJSON forbids.
        let broken = text.replace(r#""bytes":212345678901"#, r#""bytes":1.5"#);
        assert!(matches!(Root::from_cjson(&broken), Err(Error::Parse(_))));
        // An unknown format tag.
        let broken = text.replace("snapshot/1", "snapshot/3");
        assert!(matches!(
            Root::from_cjson(&broken),
            Err(Error::BadFormat(_))
        ));
    }

    #[test]
    fn repository_ids_follow_the_pattern() {
        for ok in [
            "crates-top5000",
            "debian-bookworm",
            "a",
            "0",
            "git-rust",
            "a1.b-c",
        ] {
            assert!(is_repository_id(ok), "{ok} rejected");
        }
        for bad in [
            "",
            "-a",
            ".a",
            "UPPER",
            "with space",
            "with_underscore",
            &"a".repeat(65),
            "ü",
        ] {
            assert!(!is_repository_id(bad), "{bad} accepted");
        }
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        for ok in [
            "2026-12-08T19:47:50Z",
            "2024-02-29T00:00:00Z",
            "1970-01-01T00:00:00Z",
        ] {
            assert!(is_rfc3339_utc(ok), "{ok} rejected");
        }
        for bad in [
            "2026-12-08T19:47:50+00:00",
            "2026-12-08 19:47:50Z",
            "2023-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-12-08T24:00:00Z",
            "2026-12-08T19:47:60Z",
            "2026-12-08T19:47:50",
            "2026-1-08T19:47:50Z",
            "2026-12-08T19:47:50.5Z",
            "2026-12-08t19:47:50z",
            "+2026-12-08T19:47:50Z",
        ] {
            assert!(!is_rfc3339_utc(bad), "{bad} accepted");
        }
    }

    #[test]
    fn upstream_point_is_bounded_printable_ascii() {
        assert!(is_upstream_point("db-dump 2026-12-08"));
        assert!(is_upstream_point(""));
        assert!(!is_upstream_point(&"a".repeat(MAX_UPSTREAM_POINT + 1)));
        assert!(!is_upstream_point("tab\there"));
        assert!(!is_upstream_point("newline\n"));
        assert!(!is_upstream_point("ünïcode"));
        assert!(is_upstream_point(&"a".repeat(MAX_UPSTREAM_POINT)));
    }
}
