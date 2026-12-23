//! Pins closed over their dependencies (H5, DESIGN §7.3), for a target
//! matrix, without I/O: [`Closure::run`] says which pages and metadata
//! files it still lacks; the caller fetches them, adds them and runs it
//! again, until it is done.
//!
//! For each target, each requirement whose marker holds takes the newest
//! version that matches it and has a file the target installs: an sdist,
//! or a wheel of its tags, either with a `requires-python` the target's
//! Python meets; yanked files only for a requirement of one exact
//! version (PEP 592). Pre-releases only as [`Specifiers::filter`] allows.
//! Its dependencies are the `Requires-Dist` of the `.metadata` of its
//! first such wheel on the page, or else of any wheel of it; a version
//! with no wheel metadata takes them from its sdist, when the sdist states
//! them statically (H15, [`read_sdist`](crate::read_sdist)). A target that
//! no wheel of the version fits builds it from its sdist: the sdist's build
//! requirements are followed for that target too. A package's extras are
//! all it provides but the denied ones, with those a requirement names.
//!
//! Each requirement takes its own newest version: two requirements of one
//! project may take two versions, where a resolver would take one that
//! meets both; that one is not always among them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::metadata::CoreMetadata;
use crate::name::normalize_name;
use crate::requirement::{Requirement, VersionOrUrl};
use crate::sdist::{SdistRead, is_readable_sdist};
use crate::simple::{MetadataFile, SimpleFile, SimplePage, Yanked};
use crate::specifier::{Operator, Specifiers};
use crate::tags::{Target, WheelName};
use crate::version::Version;
use crate::{file_version, is_sdist, is_wheel};

/// Which extras of a package are followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtrasPolicy {
    /// Every extra a package provides, or none but those asked for.
    pub all: bool,
    /// Extras never followed unless a requirement names them.
    pub deny: BTreeSet<String>,
}

impl Default for ExtrasPolicy {
    /// All but those for development (DESIGN §7.3).
    fn default() -> Self {
        Self {
            all: true,
            deny: ["all", "dev", "doc", "docs", "test", "tests", "testing"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }
}

/// A metadata file the closure needs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NeededMetadata {
    /// Its URL, `<wheel URL>.metadata`.
    pub url: String,
    /// Its SHA-256, when the page gives it.
    pub sha256: Option<String>,
}

/// An sdist the closure needs read.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NeededSdist {
    /// Its URL.
    pub url: String,
    /// Its file name.
    pub filename: String,
    /// Its SHA-256, when the page gives it.
    pub sha256: Option<String>,
    /// Its size, when the page gives it.
    pub size: Option<u64>,
}

/// What a run of the closure gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It needs these pages (normalized names), metadata files and sdists.
    Need {
        /// Projects whose page is missing.
        pages: BTreeSet<String>,
        /// Metadata files missing.
        metadata: BTreeSet<NeededMetadata>,
        /// Sdists to read.
        sdists: BTreeSet<NeededSdist>,
    },
    /// It is complete.
    Done(Closed),
}

/// A complete closure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Closed {
    /// For each target, in the order given, each project's versions.
    pub per_target: Vec<BTreeMap<String, BTreeSet<Version>>>,
    /// Versions taken for a requirement of one exact version, whose yanked
    /// files count.
    pub exact: BTreeSet<(String, Version)>,
    /// What could not be followed, one line each, sorted.
    pub notes: BTreeSet<String>,
}

impl Closed {
    /// Every project's versions, over the targets.
    #[must_use]
    pub fn selected(&self) -> BTreeMap<String, BTreeSet<Version>> {
        let mut all: BTreeMap<String, BTreeSet<Version>> = BTreeMap::new();
        for target in &self.per_target {
            for (project, versions) in target {
                all.entry(project.clone())
                    .or_default()
                    .extend(versions.iter().cloned());
            }
        }
        all
    }
}

/// The pages and metadata files read so far, for a matrix.
#[derive(Clone, Debug)]
pub struct Closure {
    targets: Vec<Target>,
    extras: ExtrasPolicy,
    pages: BTreeMap<String, SimplePage>,
    metadata: BTreeMap<String, CoreMetadata>,
    sdists: BTreeMap<String, SdistRead>,
    /// Projects known to have no page: a note each.
    absent: BTreeSet<String>,
    /// Projects never selected (`drop`, DESIGN §6.3): a note each.
    dropped: BTreeSet<String>,
}

/// What a run still lacks.
#[derive(Default)]
struct Needs {
    pages: BTreeSet<String>,
    metadata: BTreeSet<NeededMetadata>,
    sdists: BTreeSet<NeededSdist>,
}

/// One target's walk.
#[derive(Default)]
struct Walk {
    selected: BTreeMap<String, BTreeSet<Version>>,
    nodes: BTreeMap<(String, Version), BTreeSet<String>>,
    /// Versions whose build requirements are queued.
    built: BTreeSet<(String, Version)>,
    queue: VecDeque<(Requirement, BTreeSet<String>)>,
}

/// A version a requirement took on a target.
struct Step<'a> {
    page: &'a SimplePage,
    project: &'a str,
    version: &'a Version,
    /// Its first wheel the target installs with metadata.
    wheel: Option<&'a SimpleFile>,
    exact: bool,
}

impl Closure {
    /// A closure for `targets`.
    #[must_use]
    pub fn new(targets: &[Target], extras: ExtrasPolicy) -> Self {
        Self {
            targets: targets.to_vec(),
            extras,
            pages: BTreeMap::new(),
            metadata: BTreeMap::new(),
            sdists: BTreeMap::new(),
            absent: BTreeSet::new(),
            dropped: BTreeSet::new(),
        }
    }

    /// Add what the sdist at `url` declares.
    pub fn add_sdist(&mut self, url: &str, read: SdistRead) {
        self.sdists.insert(url.to_string(), read);
    }

    /// Add the page of `project`, its normalized name.
    pub fn add_page(&mut self, project: &str, page: SimplePage) {
        self.pages.insert(project.to_string(), page);
    }

    /// Say that `project` has no page: requirements of it are notes.
    pub fn add_absent(&mut self, project: &str) {
        self.absent.insert(project.to_string());
    }

    /// Say that `project` is never selected (`drop`, DESIGN §6.3): a
    /// requirement of it is a note, as one of a project `PyPI` lacks.
    pub fn add_dropped(&mut self, project: &str) {
        self.dropped.insert(project.to_string());
    }

    /// Add the metadata file at `url`.
    pub fn add_metadata(&mut self, url: &str, metadata: CoreMetadata) {
        self.metadata.insert(url.to_string(), metadata);
    }

    /// The page of `project`, once added.
    #[must_use]
    pub fn page(&self, project: &str) -> Option<&SimplePage> {
        self.pages.get(project)
    }

    /// Close `roots` with what was added; what is missing, or the result.
    #[must_use]
    pub fn run(&self, roots: &[Requirement]) -> Outcome {
        let mut needs = Needs::default();
        let mut closed = Closed::default();
        for target in &self.targets {
            let walk = self.walk(target, roots, &mut needs, &mut closed);
            closed.per_target.push(walk.selected);
        }
        if needs.pages.is_empty() && needs.metadata.is_empty() && needs.sdists.is_empty() {
            Outcome::Done(closed)
        } else {
            Outcome::Need {
                pages: needs.pages,
                metadata: needs.metadata,
                sdists: needs.sdists,
            }
        }
    }

    /// One target's closure.
    fn walk(
        &self,
        target: &Target,
        roots: &[Requirement],
        needs: &mut Needs,
        closed: &mut Closed,
    ) -> Walk {
        let mut walk = Walk::default();
        let environment = target.environment();
        walk.queue = roots
            .iter()
            .map(|root| (root.clone(), BTreeSet::new()))
            .collect();
        while let Some((requirement, parent_extras)) = walk.queue.pop_front() {
            let mut environment = environment.clone();
            environment.extras = parent_extras;
            if !requirement.applies(&environment) {
                continue;
            }
            let Ok(project) = normalize_name(&requirement.name) else {
                continue;
            };
            if self.dropped.contains(&project) {
                closed
                    .notes
                    .insert(format!("{requirement}: {project} is dropped"));
                continue;
            }
            let Some(page) = self.pages.get(&project) else {
                if self.absent.contains(&project) {
                    closed
                        .notes
                        .insert(format!("{project}: not a project of PyPI"));
                } else {
                    needs.pages.insert(project);
                }
                continue;
            };
            let exact = is_exact(&requirement);
            let Some((version, wheel)) = choose(page, &project, &requirement, target, exact) else {
                closed
                    .notes
                    .insert(format!("{requirement}: no version fits {}", show(target)));
                continue;
            };
            walk.selected
                .entry(project.clone())
                .or_default()
                .insert(version.clone());
            if exact {
                closed.exact.insert((project.clone(), version.clone()));
            }
            let step = Step {
                page,
                project: &project,
                version: &version,
                wheel,
                exact,
            };
            let Some(metadata) = self.dependencies(target, &step, &mut walk, needs, closed) else {
                continue;
            };
            let requested = requirement
                .extras
                .iter()
                .filter_map(|extra| normalize_name(extra).ok());
            let extras: BTreeSet<String> = metadata
                .provides_extra
                .iter()
                .filter_map(|extra| normalize_name(extra).ok())
                .filter(|extra| self.extras.all && !self.extras.deny.contains(extra))
                .chain(requested)
                .collect();
            // A node is walked when first met, and again when it gains
            // extras.
            let key = (project.clone(), version.clone());
            if walk
                .nodes
                .get(&key)
                .is_some_and(|known| extras.is_subset(known))
            {
                continue;
            }
            let node = walk.nodes.entry(key).or_default();
            node.extend(extras);
            let extras = node.clone();
            for line in &metadata.requires_dist {
                match line.parse::<Requirement>() {
                    Ok(dependency) => walk.queue.push_back((dependency, extras.clone())),
                    Err(error) => {
                        closed
                            .notes
                            .insert(format!("{project} {version}: Requires-Dist {error}"));
                    }
                }
            }
        }
        walk
    }
}

impl Closure {
    /// The metadata giving a chosen version's dependencies: its wheel's,
    /// else its sdist's; `None` while it is not read, or when there is
    /// none. When no wheel of it fits the target, its sdist's build
    /// requirements are queued, once.
    fn dependencies(
        &self,
        target: &Target,
        step: &Step<'_>,
        walk: &mut Walk,
        needs: &mut Needs,
        closed: &mut Closed,
    ) -> Option<&CoreMetadata> {
        let (project, version) = (step.project, step.version);
        let builds = !step.page.files.iter().any(|file| {
            installs(file, project, target, step.exact) == Some((version.clone(), true))
        });
        let file = step
            .wheel
            .or_else(|| any_wheel(step.page, project, version));
        let sdist = if builds || file.is_none() {
            self.sdist(step, target, needs, closed)
        } else {
            None
        };
        if let Some(read) = sdist {
            for note in &read.notes {
                closed.notes.insert(format!("{project} {version}: {note}"));
            }
            if builds && walk.built.insert((project.to_string(), version.clone())) {
                for line in &read.build {
                    match line.parse::<Requirement>() {
                        Ok(requirement) => walk.queue.push_back((requirement, BTreeSet::new())),
                        Err(error) => {
                            closed
                                .notes
                                .insert(format!("{project} {version}: build requirement {error}"));
                        }
                    }
                }
            }
        }
        let Some(file) = file else {
            return sdist.and_then(|read| read.metadata.as_ref());
        };
        let url = format!("{}.metadata", file.url);
        let metadata = self.metadata.get(&url);
        if metadata.is_none()
            && let MetadataFile::Present(sha256) = &file.metadata
        {
            needs.metadata.insert(NeededMetadata {
                url,
                sha256: sha256.clone(),
            });
        }
        metadata
    }

    /// What the sdist of a chosen version declares: `None` while it is not
    /// read, and for one that is not readable, a note.
    fn sdist(
        &self,
        step: &Step<'_>,
        target: &Target,
        needs: &mut Needs,
        closed: &mut Closed,
    ) -> Option<&SdistRead> {
        let (project, version) = (step.project, step.version);
        let sdists = step.page.files.iter().filter(|file| {
            installs(file, project, target, step.exact) == Some((version.clone(), false))
        });
        let mut sdists: Vec<&SimpleFile> = sdists.collect();
        sdists.sort_by_key(|file| !is_readable_sdist(&file.filename));
        let Some(file) = sdists.first() else {
            closed.notes.insert(format!(
                "{project} {version}: no wheel metadata and no sdist {} installs",
                show(target)
            ));
            return None;
        };
        if !is_readable_sdist(&file.filename) {
            closed.notes.insert(format!(
                "{project} {version}: {} is not read (a .zip, .tar.bz2 or .tar.xz sdist)",
                file.filename
            ));
            return None;
        }
        let read = self.sdists.get(&file.url);
        if read.is_none() {
            needs.sdists.insert(NeededSdist {
                url: file.url.clone(),
                filename: file.filename.clone(),
                sha256: file.sha256.clone(),
                size: file.size,
            });
        }
        read
    }
}

/// A target in a note.
fn show(target: &Target) -> String {
    format!(
        "CPython {}.{}{} on {:?}",
        target.python.0,
        target.python.1,
        if target.free_threaded { "t" } else { "" },
        target.platform
    )
}

/// Whether a requirement names one exact version: `==` without `.*`, or
/// `===` (PEP 592).
fn is_exact(requirement: &Requirement) -> bool {
    let VersionOrUrl::Specifiers(specifiers) = &requirement.version_or_url else {
        return false;
    };
    match specifiers.clauses() {
        [clause] => match clause.operator() {
            Operator::Arbitrary => true,
            Operator::Equal => !clause.to_string().ends_with(".*"),
            _ => false,
        },
        _ => false,
    }
}

/// Whether the target's Python meets a `requires-python`: some patch
/// release of its version does. One that does not parse is met.
fn python_meets(requires_python: Option<&str>, target: &Target) -> bool {
    let Some(text) = requires_python else {
        return true;
    };
    let Ok(specifiers) = text.parse::<Specifiers>() else {
        return true;
    };
    let (major, minor) = target.python;
    (0..=40).any(|patch| {
        format!("{major}.{minor}.{patch}")
            .parse::<Version>()
            .is_ok_and(|version| specifiers.contains(&version, None))
    })
}

/// The version of a file the target installs, and whether it is a wheel.
pub(crate) fn installs(
    file: &SimpleFile,
    project: &str,
    target: &Target,
    exact: bool,
) -> Option<(Version, bool)> {
    if file.yanked != Yanked::No && !exact {
        return None;
    }
    let version = file_version(&file.filename, project)?;
    if !python_meets(file.requires_python.as_deref(), target) {
        return None;
    }
    if is_wheel(&file.filename) {
        let wheel: WheelName = file.filename.parse().ok()?;
        return target.installs(&wheel).then_some((version, true));
    }
    is_sdist(&file.filename).then_some((version, false))
}

/// The newest version of a page that a requirement takes on a target, and
/// its first wheel there with metadata.
fn choose<'a>(
    page: &'a SimplePage,
    project: &str,
    requirement: &Requirement,
    target: &Target,
    exact: bool,
) -> Option<(Version, Option<&'a SimpleFile>)> {
    let candidates: BTreeSet<Version> = page
        .files
        .iter()
        .filter_map(|file| installs(file, project, target, exact))
        .map(|(version, _)| version)
        .collect();
    let version = match &requirement.version_or_url {
        VersionOrUrl::Specifiers(specifiers) => {
            specifiers.filter(&candidates).into_iter().max().cloned()?
        }
        VersionOrUrl::Url(_) => return None,
    };
    let wheel = page.files.iter().find(|file| {
        matches!(file.metadata, MetadataFile::Present(_))
            && installs(file, project, target, exact) == Some((version.clone(), true))
    });
    Some((version, wheel))
}

/// The first wheel of a version with metadata, whatever its tags.
fn any_wheel<'a>(page: &'a SimplePage, project: &str, version: &Version) -> Option<&'a SimpleFile> {
    page.files.iter().find(|file| {
        is_wheel(&file.filename)
            && matches!(file.metadata, MetadataFile::Present(_))
            && file_version(&file.filename, project).as_ref() == Some(version)
    })
}
