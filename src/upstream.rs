//! Upstreams and views in the configuration (decision 38, DESIGN §3.3,
//! §10).
//!
//! An `[upstream.<id>]` is what `agm sync` downloads; a `[repository.<id>]`
//! with `from` is a view of it, which only narrows it. A repository without
//! `from` is its own upstream, under its own name. For apt, an upstream's
//! suites are templates: `{release}` expands to each of its `releases`, and
//! the suites of one release form one dist set (DESIGN §7.3).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use serde::Deserialize;

/// The placeholder of a suite template.
const RELEASE: &str = "{release}";

/// An upstream, by its source kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Upstream {
    /// An apt upstream: archives, suites and the scope they carry.
    Apt(AptUpstream),
    /// A cargo upstream: the crates.io index and its download host.
    Cargo(CargoUpstream),
}

impl Upstream {
    /// The source kind, as `kind` names it.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Apt(_) => "apt",
            Self::Cargo(_) => "cargo",
        }
    }
}

/// A cargo upstream: where crates are downloaded and how often the name
/// list is read (A7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CargoUpstream {
    /// The upstream id.
    pub id: String,
    /// The base URL of the `.crate` downloads.
    pub base_url: String,
    /// How often the crates.io database dump is read, as written.
    pub names_refresh: String,
}

/// An apt upstream, as configured: templates, not yet expanded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AptUpstream {
    /// The upstream id.
    pub id: String,
    /// The releases `{release}` expands to; empty when no suite names it.
    pub releases: Vec<String>,
    /// The archives, each with its suite templates.
    pub archives: Vec<ArchiveTemplate>,
    /// What every release carries, unless its override narrows it.
    pub scope: Scope,
    /// The overrides of single releases, each narrowing [`Self::scope`].
    pub overrides: BTreeMap<String, Narrowing>,
    /// The keyring that signs every suite.
    pub keyring: PathBuf,
}

/// One archive of an apt upstream: a base URL and its suite templates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveTemplate {
    /// The base URL, `https://`, without a trailing `/`.
    pub url: String,
    /// The suite templates.
    pub suites: Vec<String>,
    /// The other base URLs the archive is served under (`docs/refs/apt.md` §4.7).
    pub also: Vec<String>,
}

/// What an apt upstream, or one of its releases, carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    /// Every suite template of the archives, in order, each once.
    pub suites: Vec<String>,
    /// The components, as the paths below `dists/<suite>/` name them.
    pub components: Vec<String>,
    /// The architectures; `all` is always added.
    pub arch: Vec<String>,
    /// The translations carried.
    pub languages: Languages,
    /// The optional index kinds, by name.
    pub indexes: Vec<String>,
}

/// The translations an apt upstream or view carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Languages {
    /// Every `Translation-*` the `Release` lists.
    All,
    /// These languages only; clients then set `Acquire::Languages` (R52).
    Only(Vec<String>),
}

impl Languages {
    /// Whether `language`'s translation is carried.
    pub(crate) fn has(&self, language: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(list) => list.iter().any(|kept| kept == language),
        }
    }

    fn narrow(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, other) => other.clone(),
            (this, Self::All) => this.clone(),
            (Self::Only(this), Self::Only(other)) => Self::Only(
                this.iter()
                    .filter(|language| other.contains(language))
                    .cloned()
                    .collect(),
            ),
        }
    }
}

impl std::fmt::Display for Languages {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => formatter.write_str("all"),
            Self::Only(list) => formatter.write_str(&list.join(" ")),
        }
    }
}

/// What a release override or a view keeps: `None` keeps everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Narrowing {
    /// The suite templates kept.
    pub suites: Option<Vec<String>>,
    /// The components kept.
    pub components: Option<Vec<String>>,
    /// The architectures kept.
    pub arch: Option<Vec<String>>,
    /// The translations kept.
    pub languages: Option<Languages>,
    /// The optional index kinds kept.
    pub indexes: Option<Vec<String>>,
}

/// One dist set: the suites of one release, with what they carry
/// (DESIGN §7.3). The closure of a subset runs over one dist set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DistSet {
    /// The release, or `None` when the upstream's suites name none.
    pub release: Option<String>,
    /// The archives, each with the suites of this release.
    pub archives: Vec<crate::online::AptArchive>,
    /// The components.
    pub components: Vec<String>,
    /// The architectures; an archive gives those its `Release` lists.
    pub arch: Vec<String>,
    /// The translations.
    pub languages: Languages,
    /// The optional index kinds.
    pub indexes: agm_src_apt::OptionalKinds,
}

impl AptUpstream {
    /// The dist sets a view with `releases` and `narrowing` carries: every
    /// release when `releases` is `None`.
    ///
    /// # Errors
    /// Returns a message, prefixed with `who`, when a release keeps no
    /// suite, component, architecture or language.
    pub(crate) fn dist_sets(
        &self,
        who: &str,
        releases: Option<&[String]>,
        narrowing: &Narrowing,
    ) -> Result<Vec<DistSet>, String> {
        let names: Vec<Option<&String>> = if self.releases.is_empty() {
            vec![None]
        } else {
            releases
                .unwrap_or(&self.releases)
                .iter()
                .map(Some)
                .collect()
        };
        let mut sets = Vec::with_capacity(names.len());
        for name in names {
            let mut scope = self.scope.clone();
            if let Some(release) = name.and_then(|name| self.overrides.get(name)) {
                scope = narrow(&scope, release);
            }
            scope = narrow(&scope, narrowing);
            let label = name.map_or_else(String::new, |name| format!(" release {name}"));
            let mut archives = Vec::new();
            for archive in &self.archives {
                let suites: Vec<String> = archive
                    .suites
                    .iter()
                    .filter(|template| scope.suites.contains(template))
                    .map(|template| expand(template, name.map(String::as_str)))
                    .collect();
                if !suites.is_empty() {
                    archives.push(crate::online::AptArchive {
                        url: archive.url.clone(),
                        suites,
                        also: archive.also.clone(),
                    });
                }
            }
            for (empty, what) in [
                (archives.is_empty(), "suite"),
                (scope.components.is_empty(), "component"),
                (scope.arch.is_empty(), "architecture"),
                (scope.languages == Languages::Only(Vec::new()), "language"),
            ] {
                if empty {
                    return Err(format!("{who}:{label} keeps no {what}"));
                }
            }
            let mut indexes = agm_src_apt::OptionalKinds::default();
            for kind in &scope.indexes {
                indexes.enable(kind);
            }
            sets.push(DistSet {
                release: name.cloned(),
                archives,
                components: scope.components,
                arch: scope.arch,
                languages: scope.languages,
                indexes,
            });
        }
        Ok(sets)
    }

    /// Every suite the upstream carries, under each of its base URLs:
    /// `(base URL, suite)`. A suite a release override drops is not one.
    pub(crate) fn owned_suites(&self) -> Vec<(String, String)> {
        let mut owned = Vec::new();
        // `apt_upstream` expanded every release already.
        let sets = self
            .dist_sets(&self.id, None, &Narrowing::default())
            .unwrap_or_default();
        for archive in sets.iter().flat_map(|set| &set.archives) {
            for suite in &archive.suites {
                for base in std::iter::once(&archive.url).chain(&archive.also) {
                    owned.push((base.clone(), suite.clone()));
                }
            }
        }
        owned
    }
}

/// `template` with `{release}` replaced by `release`.
fn expand(template: &str, release: Option<&str>) -> String {
    match release {
        Some(release) => template.replace(RELEASE, release),
        None => template.to_string(),
    }
}

/// `scope` narrowed by `narrowing`, keeping `scope`'s order.
fn narrow(scope: &Scope, narrowing: &Narrowing) -> Scope {
    fn keep(list: &[String], kept: Option<&Vec<String>>) -> Vec<String> {
        match kept {
            Some(kept) => list
                .iter()
                .filter(|item| kept.contains(item))
                .cloned()
                .collect(),
            None => list.to_vec(),
        }
    }
    Scope {
        suites: keep(&scope.suites, narrowing.suites.as_ref()),
        components: keep(&scope.components, narrowing.components.as_ref()),
        arch: keep(&scope.arch, narrowing.arch.as_ref()),
        languages: narrowing.languages.as_ref().map_or_else(
            || scope.languages.clone(),
            |kept| scope.languages.narrow(kept),
        ),
        indexes: keep(&scope.indexes, narrowing.indexes.as_ref()),
    }
}

/// The fields of an apt upstream (decision 38).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AptUpstreamFields {
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: String,
    #[serde(default)]
    releases: Vec<String>,
    archives: Vec<ArchiveFields>,
    components: Vec<String>,
    arch: Vec<String>,
    languages: Option<LanguagesField>,
    #[serde(default)]
    indexes: Vec<String>,
    keyring: String,
    #[serde(default)]
    release: BTreeMap<String, NarrowingFields>,
}

/// One entry of an apt upstream's `archives`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveFields {
    url: String,
    suites: Vec<String>,
    #[serde(default)]
    also: Vec<String>,
}

/// `languages` as written: `"all"` or a list.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum LanguagesField {
    /// A word: only `"all"` is one.
    Word(String),
    /// A list of languages.
    List(Vec<String>),
}

/// The fields of `[upstream.<id>.release.<name>]`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NarrowingFields {
    suites: Option<Vec<String>>,
    components: Option<Vec<String>>,
    arch: Option<Vec<String>>,
    languages: Option<LanguagesField>,
    indexes: Option<Vec<String>>,
}

/// The view fields of an apt repository with `from`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AptViewFields {
    #[allow(dead_code, reason = "read by the caller from the table")]
    from: String,
    #[allow(
        dead_code,
        reason = "read to be refused when unknown, and checked by the caller"
    )]
    kind: Option<String>,
    /// `full` (the default) or `subset`.
    pub mode: Option<String>,
    /// The packages a subset carries with their closure.
    #[serde(default)]
    pub pins: Vec<String>,
    releases: Option<Vec<String>>,
    suites: Option<Vec<String>>,
    components: Option<Vec<String>>,
    arch: Option<Vec<String>>,
    languages: Option<LanguagesField>,
    indexes: Option<Vec<String>>,
}

impl AptViewFields {
    /// The releases and narrowing of the view, each checked against
    /// `upstream`: a view names nothing its upstream lacks.
    ///
    /// # Errors
    /// Returns a message naming the view and what its upstream lacks.
    pub(crate) fn narrowing(
        &self,
        who: &str,
        upstream: &AptUpstream,
    ) -> Result<(Option<Vec<String>>, Narrowing), String> {
        if let Some(releases) = &self.releases {
            if upstream.releases.is_empty() {
                return Err(format!(
                    "{who}: upstream {} has no `releases`: its suites name no {RELEASE}",
                    upstream.id
                ));
            }
            unique(who, "release", releases)?;
            subset(who, "release", releases, &upstream.releases, &upstream.id)?;
            if releases.is_empty() {
                return Err(format!("{who}: `releases` is empty"));
            }
        }
        let narrowing = narrowing(
            who,
            &upstream.id,
            &upstream.scope,
            NarrowingFields {
                suites: self.suites.clone(),
                components: self.components.clone(),
                arch: self.arch.clone(),
                languages: self.languages.clone(),
                indexes: self.indexes.clone(),
            },
        )?;
        Ok((self.releases.clone(), narrowing))
    }
}

/// An apt upstream from its fields; `who` prefixes the messages.
///
/// # Errors
/// Returns a message for an invalid URL, suite template, release, component,
/// architecture, language, index kind or override.
pub(crate) fn apt_upstream(
    who: &str,
    id: &str,
    fields: AptUpstreamFields,
) -> Result<AptUpstream, String> {
    if fields.archives.is_empty() {
        return Err(format!("{who}: `archives` is empty"));
    }
    unique(who, "release", &fields.releases)?;
    for release in &fields.releases {
        if !crate::online::is_path_word(release, false) {
            return Err(format!("{who}: {release:?} is not a release name"));
        }
    }
    let (archives, templates) = archives(who, fields.archives, !fields.releases.is_empty())?;
    if fields.components.is_empty() || fields.arch.is_empty() {
        return Err(format!(
            "{who}: `components` and `arch` name at least one each"
        ));
    }
    unique(who, "component", &fields.components)?;
    for component in &fields.components {
        if !crate::online::is_path_word(component, true) {
            return Err(format!("{who}: {component:?} is not a component"));
        }
    }
    unique(who, "architecture", &fields.arch)?;
    for arch in &fields.arch {
        if !crate::online::is_path_word(arch, false) || arch == "all" {
            return Err(format!(
                "{who}: {arch:?} is not an architecture (`all` is always added)"
            ));
        }
    }
    let languages = match fields.languages {
        None => Languages::All,
        Some(field) => languages(who, field)?,
    };
    unique(who, "index kind", &fields.indexes)?;
    for name in &fields.indexes {
        if !agm_src_apt::OptionalKinds::default().enable(name) {
            return Err(format!(
                "{who}: index kind {name:?} is not one of {}",
                agm_src_apt::OptionalKinds::NAMES.join(", ")
            ));
        }
    }
    if fields.keyring.is_empty() {
        return Err(format!("{who}: `keyring` is empty"));
    }
    let scope = Scope {
        suites: templates,
        components: fields.components,
        arch: fields.arch,
        languages,
        indexes: fields.indexes,
    };
    let mut overrides = BTreeMap::new();
    for (release, table) in fields.release {
        if !fields.releases.contains(&release) {
            return Err(format!(
                "{who}: release.{release} names a release not in `releases`"
            ));
        }
        let narrowing = narrowing(&format!("{who}: release.{release}"), id, &scope, table)?;
        overrides.insert(release, narrowing);
    }
    let upstream = AptUpstream {
        id: id.to_string(),
        releases: fields.releases,
        archives,
        scope,
        overrides,
        keyring: PathBuf::from(fields.keyring),
    };
    // Every release must keep something on its own.
    upstream.dist_sets(who, None, &Narrowing::default())?;
    Ok(upstream)
}

/// The archives of an apt upstream, and every suite template they name,
/// in order, each once.
fn archives(
    who: &str,
    fields: Vec<ArchiveFields>,
    releases: bool,
) -> Result<(Vec<ArchiveTemplate>, Vec<String>), String> {
    let mut archives = Vec::with_capacity(fields.len());
    let mut bases: BTreeSet<String> = BTreeSet::new();
    let mut templates: Vec<String> = Vec::new();
    for archive in fields {
        let url =
            crate::online::archive_url(&archive.url).map_err(|error| format!("{who}: {error}"))?;
        if archive.suites.is_empty() {
            return Err(format!("{who}: archive {url} has no suites"));
        }
        unique(who, "suite", &archive.suites)?;
        for template in &archive.suites {
            check_template(who, template, releases)?;
            if !templates.contains(template) {
                templates.push(template.clone());
            }
        }
        let mut also = Vec::with_capacity(archive.also.len());
        for other in &archive.also {
            also.push(
                crate::online::archive_url(other).map_err(|error| format!("{who}: {error}"))?,
            );
        }
        for base in std::iter::once(&url).chain(&also) {
            if !bases.insert(base.clone()) {
                return Err(format!("{who}: {base} is named twice"));
            }
        }
        archives.push(ArchiveTemplate {
            url,
            suites: archive.suites,
            also,
        });
    }
    Ok((archives, templates))
}

/// Check a suite template: `{release}` is the only placeholder, named by
/// every template when the upstream has releases and by none otherwise.
fn check_template(who: &str, template: &str, releases: bool) -> Result<(), String> {
    let named = template.contains(RELEASE);
    let plain = template.replace(RELEASE, "x");
    if !crate::online::is_path_word(&plain, true) {
        return Err(format!(
            "{who}: {template:?} is not a suite name ({RELEASE} is the only placeholder)"
        ));
    }
    match (releases, named) {
        (true, false) => Err(format!(
            "{who}: suite {template:?} names no {RELEASE}; with `releases`, every suite does \
             (a fixed suite goes in an upstream of its own)"
        )),
        (false, true) => Err(format!(
            "{who}: suite {template:?} names {RELEASE}, but `releases` is missing"
        )),
        _ => Ok(()),
    }
}

/// `languages` from its field: `"all"` or a non-empty list.
fn languages(who: &str, field: LanguagesField) -> Result<Languages, String> {
    match field {
        LanguagesField::Word(word) if word == "all" => Ok(Languages::All),
        LanguagesField::Word(word) => Err(format!(
            "{who}: languages {word:?} is not \"all\" or a list"
        )),
        LanguagesField::List(list) => {
            if list.is_empty() {
                return Err(format!("{who}: `languages` is empty"));
            }
            unique(who, "language", &list)?;
            for language in &list {
                if !crate::online::is_path_word(language, false) {
                    return Err(format!("{who}: {language:?} is not a language"));
                }
            }
            Ok(Languages::Only(list))
        }
    }
}

/// A narrowing of `scope`, refusing anything it lacks.
fn narrowing(
    who: &str,
    upstream: &str,
    scope: &Scope,
    fields: NarrowingFields,
) -> Result<Narrowing, String> {
    for (what, list, from) in [
        ("suite", &fields.suites, &scope.suites),
        ("component", &fields.components, &scope.components),
        ("architecture", &fields.arch, &scope.arch),
        ("index kind", &fields.indexes, &scope.indexes),
    ] {
        if let Some(list) = list {
            unique(who, what, list)?;
            subset(who, what, list, from, upstream)?;
        }
    }
    for (what, list) in [
        ("suites", &fields.suites),
        ("components", &fields.components),
        ("arch", &fields.arch),
    ] {
        if list.as_ref().is_some_and(Vec::is_empty) {
            return Err(format!("{who}: `{what}` is empty"));
        }
    }
    let languages = match fields.languages {
        None => None,
        Some(field) => {
            let languages = languages(who, field)?;
            if let (Languages::Only(list), Languages::Only(from)) = (&languages, &scope.languages) {
                subset(who, "language", list, from, upstream)?;
            }
            Some(languages)
        }
    };
    Ok(Narrowing {
        suites: fields.suites,
        components: fields.components,
        arch: fields.arch,
        languages,
        indexes: fields.indexes,
    })
}

/// Refuse an entry of `list` named twice.
fn unique(who: &str, what: &str, list: &[String]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for item in list {
        if !seen.insert(item) {
            return Err(format!("{who}: {what} {item:?} is named twice"));
        }
    }
    Ok(())
}

/// Refuse an entry of `list` that `from` lacks.
fn subset(
    who: &str,
    what: &str,
    list: &[String],
    from: &[String],
    upstream: &str,
) -> Result<(), String> {
    match list.iter().find(|item| !from.contains(item)) {
        Some(item) => Err(format!(
            "{who}: {what} {item:?} is not in upstream {upstream}"
        )),
        None => Ok(()),
    }
}

/// Refuse a suite carried by two upstreams, under any of their base URLs
/// (decision 38): each `dists/<suite>` has one owner.
///
/// # Errors
/// Returns a message naming the suite and both upstreams.
pub(crate) fn check_ownership<'a>(
    upstreams: impl IntoIterator<Item = &'a AptUpstream>,
) -> Result<(), String> {
    let mut owners: BTreeMap<(String, String), &str> = BTreeMap::new();
    for upstream in upstreams {
        for key in upstream.owned_suites() {
            if let Some(owner) = owners.get(&key)
                && *owner != upstream.id
            {
                return Err(format!(
                    "suite {} of {} is in upstreams {owner} and {}; a suite has one upstream",
                    key.1, key.0, upstream.id
                ));
            }
            owners.insert(key, &upstream.id);
        }
    }
    Ok(())
}

/// The lines `agm config show` prints for an apt upstream's dist sets.
pub(crate) fn show_dist_sets(sets: &[DistSet], indent: &str) -> String {
    let mut text = String::new();
    for set in sets {
        let release = set.release.as_deref().unwrap_or("(no release)");
        let mut optional: Vec<&str> = Vec::new();
        for (on, name) in [
            (set.indexes.sources, "sources"),
            (set.indexes.contents, "contents"),
            (set.indexes.icons, "icons"),
            (set.indexes.installer, "installer"),
        ] {
            if on {
                optional.push(name);
            }
        }
        let _ = writeln!(
            text,
            "{indent}{release}: arch {}; components {}; languages {}{}",
            set.arch.join(" "),
            set.components.join(" "),
            set.languages,
            if optional.is_empty() {
                String::new()
            } else {
                format!("; indexes {}", optional.join(" "))
            }
        );
        for archive in &set.archives {
            let _ = write!(text, "{indent}  {}", archive.url);
            if !archive.also.is_empty() {
                let _ = write!(text, " (also {})", archive.also.join(" "));
            }
            let _ = writeln!(text, ": {}", archive.suites.join(" "));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream(text: &str) -> Result<AptUpstream, String> {
        let fields: AptUpstreamFields = toml::from_str(text).map_err(|error| error.to_string())?;
        apt_upstream("upstream u", "u", fields)
    }

    const DEBIAN: &str = "kind = \"apt\"\nreleases = [\"bookworm\", \"trixie\"]\n\
        archives = [\n\
          { url = \"https://deb.debian.org/debian\", suites = [\"{release}\", \"{release}-updates\"] },\n\
          { url = \"https://deb.debian.org/debian-security\", suites = [\"{release}-security\"],\n\
            also = [\"https://security.debian.org/debian-security\"] },\n\
        ]\ncomponents = [\"main\", \"contrib\"]\narch = [\"amd64\", \"arm64\"]\n\
        keyring = \"k.pgp\"\n\
        [release.trixie]\narch = [\"amd64\"]\n";

    #[test]
    fn templates_expand_per_release_and_overrides_narrow() {
        let upstream = upstream(DEBIAN).unwrap();
        let sets = upstream
            .dist_sets("u", None, &Narrowing::default())
            .unwrap();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0].release.as_deref(), Some("bookworm"));
        assert_eq!(sets[0].archives[0].suites, ["bookworm", "bookworm-updates"]);
        assert_eq!(sets[0].arch, ["amd64", "arm64"]);
        assert_eq!(sets[1].archives[1].suites, ["trixie-security"]);
        assert_eq!(sets[1].arch, ["amd64"]);
        // Per release, two suites under one base URL and one under two.
        assert_eq!(upstream.owned_suites().len(), 2 * (2 + 2));
    }

    #[test]
    fn a_view_narrows_and_empties_are_refused() {
        let upstream = upstream(DEBIAN).unwrap();
        let narrowing = Narrowing {
            suites: Some(vec!["{release}".to_string()]),
            languages: Some(Languages::Only(vec!["en".to_string()])),
            ..Narrowing::default()
        };
        let sets = upstream
            .dist_sets("v", Some(&["trixie".to_string()]), &narrowing)
            .unwrap();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0].archives.len(), 1);
        assert_eq!(sets[0].archives[0].suites, ["trixie"]);
        assert!(sets[0].languages.has("en") && !sets[0].languages.has("de"));
        let arm = Narrowing {
            arch: Some(vec!["arm64".to_string()]),
            ..Narrowing::default()
        };
        let error = upstream.dist_sets("v", None, &arm).unwrap_err();
        assert_eq!(error, "v: release trixie keeps no architecture");
    }

    #[test]
    fn an_upstream_is_checked() {
        for (from, to, expected) in [
            ("\"{release}-updates\"", "\"stable\"", "names no {release}"),
            (
                "\"{release}-updates\"",
                "\"{codename}\"",
                "only placeholder",
            ),
            (
                "\"bookworm\", \"trixie\"",
                "\"trixie\", \"trixie\"",
                "named twice",
            ),
            ("\"bookworm\", \"trixie\"", "\"../x\"", "not a release name"),
            ("[release.trixie]", "[release.sid]", "not in `releases`"),
            (
                "arch = [\"amd64\"]\n",
                "arch = [\"s390x\"]\n",
                "not in upstream u",
            ),
            (
                "arch = [\"amd64\"]\n",
                "suites = [\"{release}-backports\"]\n",
                "not in upstream u",
            ),
            ("arch = [\"amd64\"]\n", "arch = []\n", "`arch` is empty"),
            ("arch = [\"amd64\"]\n", "hosts = []\n", "unknown field"),
            (
                "keyring",
                "languages = \"some\"\nkeyring",
                "not \"all\" or a list",
            ),
            ("keyring", "languages = []\nkeyring", "`languages` is empty"),
            (
                "keyring",
                "indexes = [\"pdiffs\"]\nkeyring",
                "is not one of",
            ),
        ] {
            assert!(DEBIAN.contains(from), "{from}");
            let error = upstream(&DEBIAN.replacen(from, to, 1)).expect_err(to);
            assert!(error.contains(expected), "{to}: {error}");
        }
        let error = upstream(
            "kind = \"apt\"\narchives = [{ url = \"https://x.org/a\", suites = [\"{release}\"] }]\n\
             components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"k\"\n",
        )
        .unwrap_err();
        assert!(error.contains("`releases` is missing"), "{error}");
    }

    #[test]
    fn a_suite_has_one_upstream() {
        let debian = upstream(DEBIAN).unwrap();
        let mut security = upstream(
            "kind = \"apt\"\narchives = [{ url = \"https://security.debian.org/debian-security\", \
             suites = [\"trixie-security\"] }]\ncomponents = [\"main\"]\narch = [\"amd64\"]\n\
             keyring = \"k\"\n",
        )
        .unwrap();
        security.id = "security".to_string();
        let error = check_ownership([&debian, &security]).unwrap_err();
        assert_eq!(
            error,
            "suite trixie-security of https://security.debian.org/debian-security is in upstreams \
             u and security; a suite has one upstream"
        );
        security.archives[0].suites = vec!["forky-security".to_string()];
        check_ownership([&debian, &security]).unwrap();
    }
}
