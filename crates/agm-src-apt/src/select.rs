//! Which indexes of a suite a mirror fetches (task B4; `docs/refs/apt.md` §4.2,
//! §4.3).
//!
//! The upstream `InRelease` is served unchanged, so every index it lists
//! that a site's clients ask for must be carried. [`select_indexes`] takes
//! the kinds apt and its companions ask for by default, plus the optional
//! kinds the repository names, for the configured components and
//! architectures, and gives each index its variants in the order to try:
//! the first of xz, gz and bz2 that `Release` lists, then the next one if
//! upstream answers `404`; the uncompressed file only when nothing
//! compressed is listed. pdiffs are never chosen: apt falls back to the
//! whole index without them.

use std::collections::BTreeMap;

use crate::{ReleaseFile, ReleaseIndex};

/// The optional index kinds a repository may add to the defaults
/// (`indexes` in its configuration; `docs/refs/apt.md` §4.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent switches, one per kind the configuration names"
)]
pub struct OptionalKinds {
    /// `Sources`, for `deb-src` lines.
    pub sources: bool,
    /// `Contents-<arch>`, for `apt-file`.
    pub contents: bool,
    /// The DEP-11 icon tarballs.
    pub icons: bool,
    /// The installer's indexes: `debian-installer/`, `installer-<arch>/`
    /// and `Contents-udeb-<arch>`.
    pub installer: bool,
}

impl OptionalKinds {
    /// The names `indexes` accepts, in the order they are documented.
    pub const NAMES: [&'static str; 4] = ["sources", "contents", "icons", "installer"];

    /// Turn on the kind `name` names; `false` for a name that is none.
    pub fn enable(&mut self, name: &str) -> bool {
        match name {
            "sources" => self.sources = true,
            "contents" => self.contents = true,
            "icons" => self.icons = true,
            "installer" => self.installer = true,
            _ => return false,
        }
        true
    }
}

/// The kind of an index, as `docs/refs/apt.md` §1.2 names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// `<component>/binary-<arch>/Packages`.
    Packages,
    /// `<component>/i18n/Translation-<language>`.
    Translation,
    /// `<component>/dep11/Components-<arch>.yml`.
    Dep11,
    /// `<component>/cnf/Commands-<arch>`.
    Cnf,
    /// `<component>/source/Sources`.
    Sources,
    /// `<component>/Contents-<arch>`, or `Contents-<arch>` at the top of
    /// the suite as Ubuntu has it.
    Contents,
    /// `<component>/Contents-source`: apt-file's `Contents-dsc` target,
    /// for `deb-src` lines (B21). Debian lists it; Ubuntu does not.
    ContentsSource,
    /// `<component>/dep11/icons-<size>.tar`.
    Icons,
    /// The installer's indexes.
    Installer,
}

impl Kind {
    /// The kind's name on the blocked log: the value of `indexes` for an
    /// optional kind (`docs/refs/apt.md` §4.2).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Kind::Packages => "packages",
            Kind::Translation => "translations",
            Kind::Dep11 => "dep11",
            Kind::Cnf => "cnf",
            Kind::Sources => "sources",
            Kind::Contents => "contents",
            // Both are needed: `indexes` takes the two names.
            Kind::ContentsSource => "contents,sources",
            Kind::Icons => "icons",
            Kind::Installer => "installer",
        }
    }

    /// Whether a repository with these optional kinds carries this kind.
    #[must_use]
    pub fn wanted(self, optional: OptionalKinds) -> bool {
        match self {
            Kind::Packages | Kind::Translation | Kind::Dep11 | Kind::Cnf => true,
            Kind::Sources => optional.sources,
            Kind::Contents => optional.contents,
            Kind::ContentsSource => optional.contents && optional.sources,
            Kind::Icons => optional.icons,
            Kind::Installer => optional.installer,
        }
    }
}

/// One index to carry, with its listed variants in the order to try.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexChoice {
    /// The index without its compression suffix, below `dists/<suite>/`.
    pub base: String,
    /// Its kind.
    pub kind: Kind,
    /// The variants to try, in order; never empty.
    pub variants: Vec<ReleaseIndex>,
}

/// The indexes of a suite to carry, sorted by `base` (`docs/refs/apt.md` §4.2,
/// §4.3).
///
/// `components` and `architectures` are the repository's; `all` is always
/// added to the architectures, as apt adds it when `Release` lists it. An
/// index that names an architecture is kept only for those. Paths `Release`
/// lists that are no index of a known kind (per-component `Release` files,
/// `i18n/Index`, pdiffs, by-hash) are not chosen.
#[must_use]
pub fn select_indexes(
    release: &ReleaseFile,
    components: &[String],
    architectures: &[String],
    optional: OptionalKinds,
) -> Vec<IndexChoice> {
    let mut groups: BTreeMap<String, (Kind, Ranked<'_>)> = BTreeMap::new();
    for index in &release.indexes {
        let (base, rank) = split_compression(&index.path);
        let Some(rank) = rank else { continue };
        let Some(kind) = classify(base, components, architectures) else {
            continue;
        };
        if !kind.wanted(optional) {
            continue;
        }
        groups
            .entry(base.to_string())
            .or_insert_with(|| (kind, Vec::new()))
            .1
            .push((rank, index));
    }
    groups
        .into_iter()
        .map(|(base, (kind, mut variants))| {
            variants.sort_by_key(|(rank, _)| *rank);
            // The uncompressed file only when nothing compressed is listed.
            if variants.iter().any(|(rank, _)| *rank < PLAIN) {
                variants.retain(|(rank, _)| *rank < PLAIN);
            }
            IndexChoice {
                base,
                kind,
                variants: variants
                    .into_iter()
                    .map(|(_, index)| index.clone())
                    .collect(),
            }
        })
        .collect()
}

/// An index `release` lists that a site was asked for and lacks (B28,
/// `docs/refs/apt.md` §4.2): its kind and its path without a compression
/// suffix, below `dists/<suite>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The index's kind.
    pub kind: Kind,
    /// The index without its compression suffix, e.g. `main/Contents-amd64`.
    pub base: String,
}

/// The index of `release` at `path`, below `dists/<suite>/`: a path the
/// `SHA256` section lists, or its `by-hash/SHA256/<hex>` name in the same
/// directory, of a kind §1.2 names, in a component and an architecture
/// (or `all`) that `release` lists. `None` for anything else, pdiffs and
/// per-component `Release` files among them: those are not index kinds a
/// repository chooses.
#[must_use]
pub fn listed_index(release: &ReleaseFile, path: &str) -> Option<Listed> {
    let listed = match path.split_once("/by-hash/SHA256/") {
        Some((dir, hex)) => release.indexes.iter().find(|index| {
            index.sha256 == hex
                && index
                    .path
                    .strip_prefix(dir)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .is_some_and(|name| !name.contains('/'))
        })?,
        None => release.indexes.iter().find(|index| index.path == path)?,
    };
    let (base, rank) = split_compression(&listed.path);
    rank?;
    let kind = classify(base, &release.components, &release.architectures)?;
    Some(Listed {
        kind,
        base: base.to_string(),
    })
}

/// The suffixes of the variants of an index this crate may carry: xz, gz,
/// bz2 and none (§4.3).
pub const VARIANT_SUFFIXES: [&str; 4] = [".xz", ".gz", ".bz2", ""];

/// The listed variants of one index, each with the rank of its compression.
type Ranked<'a> = Vec<(u8, &'a ReleaseIndex)>;

/// The rank of the uncompressed variant.
const PLAIN: u8 = 3;

/// A path without its compression suffix, and the rank of that compression:
/// xz 0, gz 1, bz2 2, none 3; `None` for a compression never chosen (lzma,
/// zstd, lz4: neither archive lists them for indexes).
fn split_compression(path: &str) -> (&str, Option<u8>) {
    for (suffix, rank) in [(".xz", 0), (".gz", 1), (".bz2", 2)] {
        if let Some(base) = path.strip_suffix(suffix) {
            return (base, Some(rank));
        }
    }
    for suffix in [".lzma", ".zst", ".lz4"] {
        if let Some(base) = path.strip_suffix(suffix) {
            return (base, None);
        }
    }
    (path, Some(PLAIN))
}

/// The kind of the index at `base`, when it is one this repository could
/// carry: in a configured component (or Ubuntu's top-level `Contents`),
/// for a configured architecture or `all`.
fn classify(base: &str, components: &[String], architectures: &[String]) -> Option<Kind> {
    let arch_ok = |arch: &str| arch == "all" || architectures.iter().any(|a| a == arch);
    // Ubuntu: `Contents-<arch>` at the top of the suite, for every component.
    if let Some(arch) = base.strip_prefix("Contents-") {
        return (!arch.contains('/') && arch_ok(arch)).then_some(Kind::Contents);
    }
    let rest = components
        .iter()
        .find_map(|component| base.strip_prefix(component.as_str())?.strip_prefix('/'))?;
    if rest.contains(".diff/") || rest.contains("/by-hash/") {
        return None;
    }
    if let Some(tail) = rest.strip_prefix("binary-") {
        let (arch, file) = tail.split_once('/')?;
        return (file == "Packages" && arch_ok(arch)).then_some(Kind::Packages);
    }
    if let Some(language) = rest.strip_prefix("i18n/Translation-") {
        return (!language.is_empty() && !language.contains('/')).then_some(Kind::Translation);
    }
    if let Some(file) = rest.strip_prefix("dep11/") {
        if let Some(arch) = file
            .strip_prefix("Components-")
            .and_then(|tail| tail.strip_suffix(".yml"))
        {
            return arch_ok(arch).then_some(Kind::Dep11);
        }
        // Archive paths are case-sensitive: `.tar` is the name `Release` lists.
        if file.starts_with("icons-") && file.rsplit_once('.').is_some_and(|(_, ext)| ext == "tar")
        {
            return Some(Kind::Icons);
        }
        return None;
    }
    if let Some(arch) = rest.strip_prefix("cnf/Commands-") {
        return arch_ok(arch).then_some(Kind::Cnf);
    }
    if rest == "source/Sources" {
        return Some(Kind::Sources);
    }
    if rest == "Contents-source" {
        return Some(Kind::ContentsSource);
    }
    if let Some(arch) = rest.strip_prefix("Contents-udeb-") {
        return arch_ok(arch).then_some(Kind::Installer);
    }
    if let Some(arch) = rest.strip_prefix("Contents-") {
        return (!arch.contains('/') && arch_ok(arch)).then_some(Kind::Contents);
    }
    if let Some(tail) = rest.strip_prefix("debian-installer/binary-") {
        let (arch, file) = tail.split_once('/')?;
        return (file == "Packages" && arch_ok(arch)).then_some(Kind::Installer);
    }
    if let Some(tail) = rest.strip_prefix("installer-") {
        let (arch, _) = tail.split_once('/')?;
        return arch_ok(arch).then_some(Kind::Installer);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(path: &str) -> ReleaseIndex {
        ReleaseIndex {
            path: path.to_string(),
            sha256: "0".repeat(64),
            size: 1,
        }
    }

    fn release(paths: &[&str]) -> ReleaseFile {
        ReleaseFile {
            suite: Some("stable".to_string()),
            codename: Some("trixie".to_string()),
            date: None,
            architectures: vec!["amd64".to_string(), "arm64".to_string(), "all".to_string()],
            components: vec!["main".to_string(), "contrib".to_string()],
            indexes: paths.iter().map(|path| index(path)).collect(),
        }
    }

    fn chosen(choices: &[IndexChoice]) -> Vec<String> {
        choices
            .iter()
            .map(|choice| {
                let variants: Vec<&str> = choice.variants.iter().map(|v| v.path.as_str()).collect();
                format!("{} <- {}", choice.base, variants.join(" "))
            })
            .collect()
    }

    #[test]
    fn variants_are_xz_gz_bz2_and_plain_only_alone() {
        let release = release(&[
            "main/binary-amd64/Packages",
            "main/binary-amd64/Packages.gz",
            "main/binary-amd64/Packages.xz",
            "main/i18n/Translation-de",
            "main/i18n/Translation-de.bz2",
            "main/cnf/Commands-amd64",
            "main/dep11/Components-amd64.yml.zst",
            "main/dep11/Components-amd64.yml",
        ]);
        let choices = select_indexes(
            &release,
            &["main".to_string()],
            &["amd64".to_string()],
            OptionalKinds::default(),
        );
        assert_eq!(
            chosen(&choices),
            [
                "main/binary-amd64/Packages <- main/binary-amd64/Packages.xz main/binary-amd64/Packages.gz",
                "main/cnf/Commands-amd64 <- main/cnf/Commands-amd64",
                "main/dep11/Components-amd64.yml <- main/dep11/Components-amd64.yml",
                "main/i18n/Translation-de <- main/i18n/Translation-de.bz2",
            ]
        );
    }

    #[test]
    fn components_architectures_and_optional_kinds_filter() {
        let release = release(&[
            "main/binary-arm64/Packages.xz",
            "main/binary-all/Packages.xz",
            "contrib/binary-amd64/Packages.xz",
            "main/binary-amd64/Release",
            "main/i18n/Index",
            "main/binary-amd64/Packages.diff/Index",
            "main/source/Sources.xz",
            "main/Contents-amd64.gz",
            "main/Contents-all.gz",
            "main/Contents-source.gz",
            "Contents-amd64.gz",
            "main/Contents-udeb-amd64.gz",
            "main/dep11/icons-64x64.tar.gz",
            "main/debian-installer/binary-amd64/Packages.xz",
            "main/installer-amd64/current/images/SHA256SUMS",
        ]);
        let components = ["main".to_string()];
        let architectures = ["amd64".to_string()];
        let defaults = select_indexes(
            &release,
            &components,
            &architectures,
            OptionalKinds::default(),
        );
        assert_eq!(
            chosen(&defaults),
            ["main/binary-all/Packages <- main/binary-all/Packages.xz"]
        );
        let all = OptionalKinds {
            sources: true,
            contents: true,
            icons: true,
            installer: true,
        };
        let every: Vec<String> = select_indexes(&release, &components, &architectures, all)
            .into_iter()
            .map(|choice| choice.base)
            .collect();
        assert_eq!(
            every,
            [
                "Contents-amd64",
                "main/Contents-all",
                "main/Contents-amd64",
                "main/Contents-source",
                "main/Contents-udeb-amd64",
                "main/binary-all/Packages",
                "main/debian-installer/binary-amd64/Packages",
                "main/dep11/icons-64x64.tar",
                "main/installer-amd64/current/images/SHA256SUMS",
                "main/source/Sources",
            ]
        );
    }

    #[test]
    fn optional_kind_names() {
        let mut kinds = OptionalKinds::default();
        for name in OptionalKinds::NAMES {
            assert!(kinds.enable(name));
        }
        assert!(!kinds.enable("pdiffs"));
        assert!(kinds.sources && kinds.contents && kinds.icons && kinds.installer);
    }
}
