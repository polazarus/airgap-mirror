//! What a site's wishes and scan ask of this run's sync (protocol §10,
//! decision 66, I11).
//!
//! Each wish URL is mapped to a request of a repository the report names
//! by protocol §10's table, and so is each scan entry: a crate and its
//! version to each cargo repository, a project and its version to each
//! `PyPI` repository. The sync takes them as pins of that run only, before
//! the popularity roots, so they are first within the budget; a name
//! upstream does not have is dropped there, with a note. An apt package
//! of a subset repository is a pin of the run too, and the kinds whose
//! scope the configuration sets are widened for the run
//! ([`crate::widen`]). What no named repository serves is listed for the
//! operator, never added. Nothing of it is written: [`Asked`] lives in
//! memory for the one run.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::report::{Scan, Wish};

use crate::config::{Config, Repository};

/// The cargo hosts a wish names a crate on.
const CRATES_HOSTS: [&str; 2] = ["static.crates.io", "index.crates.io"];

/// The `PyPI` hosts a wish names a project on.
const PYPI_HOSTS: [&str; 2] = ["pypi.org", "files.pythonhosted.org"];

/// A package asked for: its name, and its version when one is named.
pub type Request = (String, Option<String>);

/// What a site asks of this run, by repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// The crates each cargo repository is asked for.
    pub cargo: BTreeMap<String, BTreeSet<Request>>,
    /// The projects each `PyPI` repository is asked for, names normalized.
    pub pypi: BTreeMap<String, BTreeSet<Request>>,
    /// The packages each apt repository in subset mode is asked for (I12).
    pub apt: BTreeMap<String, BTreeSet<String>>,
    /// The blobs each cargo or `PyPI` repository does without for this run
    /// (I13, protocol §4.5): an alternatives repair's files. The sync
    /// leaves out the versions they belong to, so the selection picks
    /// others for what depended on them.
    pub unavailable: BTreeMap<String, BTreeSet<agm_core::store::Hash>>,
    /// The settings of rustup, uv, `github-release` and git repositories
    /// widened for the run (I12), applied with [`crate::widen::apply`].
    pub widen: crate::widen::Widening,
    /// What no repository of the input serves, one line each, for the
    /// operator to approve into a repository or leave.
    pub unserved: Vec<String>,
}

impl Asked {
    /// Whether nothing is asked of any repository.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cargo.is_empty()
            && self.pypi.is_empty()
            && self.apt.is_empty()
            && self.widen.is_empty()
            && self.unavailable.is_empty()
    }

    /// What this run takes besides the widened settings, one line each
    /// (I18): every pin, as `<repository>: pin <name>` with `@=<version>`
    /// for a crate or `==<version>` for a project when one is named, and
    /// the files of each repository its alternatives do without. The
    /// versions those leave out are the sync's notes.
    #[must_use]
    pub fn pinned(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (id, requests) in &self.cargo {
            for (name, version) in requests {
                let version = version.as_ref().map_or(String::new(), |v| format!("@={v}"));
                lines.push(format!("{id}: pin {name}{version}"));
            }
        }
        for (id, requests) in &self.pypi {
            for (name, version) in requests {
                let version = version.as_ref().map_or(String::new(), |v| format!("=={v}"));
                lines.push(format!("{id}: pin {name}{version}"));
            }
        }
        for (id, packages) in &self.apt {
            lines.extend(
                packages
                    .iter()
                    .map(|package| format!("{id}: pin {package}")),
            );
        }
        for (id, hashes) in &self.unavailable {
            lines.push(format!(
                "{id}: without the {} files named for alternatives",
                hashes.len()
            ));
        }
        lines
    }

    /// The repositories something is asked of.
    #[must_use]
    pub fn repositories(&self) -> BTreeSet<String> {
        self.cargo
            .keys()
            .chain(self.pypi.keys())
            .chain(self.apt.keys())
            .chain(self.widen.keys())
            .chain(self.unavailable.keys())
            .cloned()
            .collect()
    }
}

/// Map `wishlist` and `scan` to requests of the cargo and `PyPI`
/// repositories among `repositories` (protocol §10).
#[must_use]
pub fn asked(
    config: &Config,
    repositories: &BTreeSet<String>,
    wishlist: &[Wish],
    scan: &Scan,
) -> Asked {
    let of_kind = |is: fn(&Repository) -> bool| -> Vec<String> {
        repositories
            .iter()
            .filter(|id| config.repositories.get(*id).is_some_and(is))
            .cloned()
            .collect()
    };
    let cargo = of_kind(|repository| repository.cargo().is_some());
    let pypi = of_kind(|repository| repository.pypi().is_some());
    let mut asked = Asked::default();
    for wish in wishlist {
        let Some((host, path)) = wish
            .url
            .strip_prefix("https://")
            .and_then(|rest| rest.split_once('/'))
        else {
            continue;
        };
        if CRATES_HOSTS.contains(&host) {
            match crate_request(host, path) {
                Some(request) => add(&mut asked, &cargo, "cargo", &request, &wish.url),
                None => asked.unserved.push(format!("{}: not a crate", wish.url)),
            }
        } else if PYPI_HOSTS.contains(&host) {
            match project_request(host, path) {
                Some(request) => add(&mut asked, &pypi, "pypi", &request, &wish.url),
                None => asked.unserved.push(format!("{}: not a project", wish.url)),
            }
        } else if let Some(line) = other_kind(config, repositories, &mut asked, host, path) {
            asked.unserved.push(format!("{}: {line}", wish.url));
        }
    }
    for [name, version] in &scan.cargo {
        let request = (name.clone(), Some(version.clone()));
        add(
            &mut asked,
            &cargo,
            "cargo",
            &request,
            &format!("crate {name} {version}"),
        );
    }
    for [name, version] in &scan.pypi {
        let Ok(project) = agm_src_pypi::normalize_name(name) else {
            continue;
        };
        let request = (project, Some(version.clone()));
        add(
            &mut asked,
            &pypi,
            "pypi",
            &request,
            &format!("project {name} {version}"),
        );
    }
    for [url, commit] in &scan.cargo_git {
        let repo = url.trim_start_matches("https://").trim_end_matches(".git");
        if let Err(line) = crate::widen::git(config, repositories, &mut asked.widen, repo) {
            asked
                .unserved
                .push(format!("git {url} at {commit}: {line}"));
        }
    }
    for version in &scan.rust_toolchain {
        if let Err(line) = crate::widen::toolchain(config, repositories, &mut asked.widen, version)
        {
            asked
                .unserved
                .push(format!("rust toolchain {version}: {line}"));
        }
    }
    for version in &scan.python {
        if let Err(line) = crate::widen::python(config, repositories, &mut asked.widen, version) {
            asked.unserved.push(format!("python {version}: {line}"));
        }
    }
    asked
}

/// The kind of each named repository, by id.
fn kinds<'a>(
    config: &'a Config,
    repositories: &'a BTreeSet<String>,
) -> impl Iterator<Item = (&'a str, &'a Repository)> {
    repositories
        .iter()
        .filter_map(|id| Some((id.as_str(), config.repositories.get(id)?)))
}

/// A wish of a kind other than cargo and `PyPI` (I12, protocol §10): an
/// apt package of a subset repository, or a setting widened for the run,
/// is added to `asked`, and `None` returned; anything else is a line for
/// the operator.
fn other_kind(
    config: &Config,
    repositories: &BTreeSet<String>,
    asked: &mut Asked,
    host: &str,
    path: &str,
) -> Option<String> {
    let url = format!("{host}/{path}");
    if let Some(package) = deb_package(path) {
        return apt_wish(config, repositories, asked, &url, &package);
    }
    match crate::widen::wish(config, repositories, &mut asked.widen, host, path) {
        Some(Ok(())) => None,
        Some(Err(line)) => Some(line),
        None => Some("not a request of any kind this side maps (protocol §10)".to_string()),
    }
}

/// A wish for the apt package `package` at `url`: added to each apt
/// repository in subset mode whose archive serves `url`; a line for the
/// operator otherwise.
fn apt_wish(
    config: &Config,
    repositories: &BTreeSet<String>,
    asked: &mut Asked,
    url: &str,
    package: &str,
) -> Option<String> {
    let mut served = false;
    for (id, repository) in kinds(config, repositories) {
        let Some(apt) = repository.apt() else {
            continue;
        };
        let archives = apt
            .dist_sets
            .iter()
            .flat_map(|set| &set.archives)
            .flat_map(|archive| std::iter::once(&archive.url).chain(&archive.also));
        if !archives
            .map(|base| base.trim_start_matches("https://").to_string() + "/")
            .any(|base| url.starts_with(&base))
        {
            continue;
        }
        served = true;
        if apt.mode == crate::config::AptMode::Subset {
            asked
                .apt
                .entry(id.to_string())
                .or_default()
                .insert(package.to_string());
        } else {
            return Some(format!(
                "[repository.{id}] carries every package its indexes list: \
                 upstream no longer has this one"
            ));
        }
    }
    (!served).then(|| "no apt repository of the input serves it".to_string())
}

/// The package a `pool/` path's `.deb` names: `<name>_<version>_<arch>.deb`.
fn deb_package(path: &str) -> Option<String> {
    if !path.contains("pool/") {
        return None;
    }
    let file = path.rsplit('/').next()?.strip_suffix(".deb")?;
    let name = file.split('_').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Add `request` to each of `ids`, repositories of `kind`, or list `what`
/// as unserved when there is none.
fn add(asked: &mut Asked, ids: &[String], kind: &str, request: &Request, what: &str) {
    if ids.is_empty() {
        asked.unserved.push(format!(
            "{what}: no {kind} repository of the input serves it"
        ));
        return;
    }
    let map = if kind == "cargo" {
        &mut asked.cargo
    } else {
        &mut asked.pypi
    };
    for id in ids {
        map.entry(id.clone()).or_default().insert(request.clone());
    }
}

/// The crate a cargo URL names: `crates/<n>/<v>/download` on the static
/// host, an index file on the index host.
fn crate_request(host: &str, path: &str) -> Option<Request> {
    let segments: Vec<&str> = path.split('/').collect();
    let (name, version) = match (host, segments.as_slice()) {
        ("static.crates.io", ["crates", name, version, "download"]) => {
            (*name, Some((*version).to_string()))
        }
        ("index.crates.io", [.., name]) if segments.len() >= 2 => (*name, None),
        _ => return None,
    };
    agm_src_cargo::is_valid_crate_name(name).then(|| (name.to_string(), version))
}

/// The project a `PyPI` URL names: a simple page, or a file with its
/// version.
fn project_request(host: &str, path: &str) -> Option<Request> {
    if host == "pypi.org" {
        let rest = path.strip_prefix("simple/")?;
        let project = rest.trim_end_matches('/');
        if project.is_empty() || project.contains('/') {
            return None;
        }
        return agm_src_pypi::normalize_name(project)
            .ok()
            .map(|project| (project, None));
    }
    let file = path.rsplit('/').next()?;
    let projects = agm_src_pypi::file_projects(file);
    let project = projects.first()?;
    let version = agm_src_pypi::file_version(file, project)?;
    Some((project.clone(), Some(version.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wish(url: &str) -> Wish {
        Wish {
            url: url.to_string(),
            hits: 1,
        }
    }

    /// Wishes and scan entries become requests of the named repositories
    /// of their kind; the rest is listed for the operator.
    #[test]
    fn wishes_and_scans_map_to_requests() {
        let config = Config::parse(
            "[repository.crates]\nkind = \"cargo\"\n\n\
             [repository.other-crates]\nkind = \"cargo\"\n\n\
             [repository.pypi]\nkind = \"pypi\"\ntargets = [{ python = [\"3.12\"], platform = [\"manylinux_2_28_x86_64\"] }]\npins = [\"six\"]\n",
        )
        .unwrap();
        let named = BTreeSet::from(["crates".to_string(), "pypi".to_string()]);
        let scan = Scan {
            cargo: vec![["serde".into(), "1.0.210".into()]],
            cargo_git: vec![["https://github.com/o/r".into(), "a".repeat(40)]],
            pypi: vec![["Requests".into(), "2.32.3".into()]],
            rust_toolchain: vec!["1.83.0".into()],
            python: Vec::new(),
        };
        let asked = asked(
            &config,
            &named,
            &[
                wish("https://static.crates.io/crates/regex/1.11.0/download"),
                wish("https://index.crates.io/3/l/log"),
                wish("https://pypi.org/simple/NumPy/"),
                wish(
                    "https://files.pythonhosted.org/packages/ab/cd/six-1.16.0-py2.py3-none-any.whl",
                ),
                wish("https://github.com/o/r.git/info/refs"),
            ],
            &scan,
        );
        let requests = |pairs: &[(&str, Option<&str>)]| -> BTreeSet<Request> {
            pairs
                .iter()
                .map(|(name, version)| ((*name).to_string(), version.map(str::to_string)))
                .collect()
        };
        assert_eq!(
            asked.cargo,
            BTreeMap::from([(
                "crates".to_string(),
                requests(&[
                    ("log", None),
                    ("regex", Some("1.11.0")),
                    ("serde", Some("1.0.210"))
                ])
            )])
        );
        assert_eq!(
            asked.pypi,
            BTreeMap::from([(
                "pypi".to_string(),
                requests(&[
                    ("numpy", None),
                    ("requests", Some("2.32.3")),
                    ("six", Some("1.16.0"))
                ])
            )])
        );
        assert_eq!(asked.unserved.len(), 3, "{:?}", asked.unserved);
        assert!(asked.unserved[0].starts_with("https://github.com/o/r.git/info/refs: "));
        assert!(asked.unserved[1].starts_with("git https://github.com/o/r at "));
    }
}

#[cfg(test)]
mod other_kinds {
    use super::*;
    use crate::git_lfs::LfsPolicy;

    const CONFIG: &str = "[repository.deb]\nkind = \"apt\"\nmode = \"subset\"\npins = [\"curl\"]\n\
        archives = [{ url = \"https://deb.example.org/debian\", suites = [\"trixie\"] }]\n\
        components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"/k.pgp\"\n\n\
        [repository.vendor]\nkind = \"apt\"\nmode = \"full\"\n\
        archives = [{ url = \"https://vendor.example.org/apt\", suites = [\"stable\"] }]\n\
        components = [\"main\"]\narch = [\"amd64\"]\nkeyring = \"/k.pgp\"\n\n\
        [repository.rust]\nkind = \"rustup\"\ntoolchains = [\"stable\"]\nhosts = [\"x86_64-unknown-linux-gnu\"]\n\n\
        [repository.uv]\nkind = \"uv\"\npythons = [\"3.12\"]\ntriples = [\"x86_64-unknown-linux-gnu\"]\n\n\
        [repository.tools]\nkind = \"github-release\"\n\
        assets = { \"cli/cli\" = { tags = [\"latest-n:1\"], files = [\"*.tar.gz\"] } }\n\n\
        [repository.src]\nkind = \"git\"\nrepos = [\"github.com/rust-lang/regex\"]\n";

    fn lines(urls: &[&str], scan: &Scan) -> Asked {
        let config = Config::parse(CONFIG).unwrap();
        let named: BTreeSet<String> = config.repositories.keys().cloned().collect();
        let wishes: Vec<Wish> = urls
            .iter()
            .map(|url| Wish {
                url: (*url).to_string(),
                hits: 1,
            })
            .collect();
        asked(&config, &named, &wishes, scan)
    }

    /// A test per kind (I12): an apt package of a subset repository is a
    /// request of the run; a rustup file, a uv Python build, a release
    /// asset of a listed repository and a mirrored git repository widen
    /// their repository's settings, applied to the configuration for the
    /// run; a full apt repository's miss, a release of an unlisted
    /// repository and an unmirrored git repository are lines for the
    /// operator.
    #[test]
    fn each_kind_turns_a_wish_into_a_request_or_a_line() {
        let asked = lines(
            &[
                "https://deb.example.org/debian/pool/main/w/wget/wget_1.25-1_amd64.deb",
                "https://vendor.example.org/apt/pool/main/t/tool/tool_2.0_amd64.deb",
                "https://static.rust-lang.org/dist/2026-12-01/rust-std-1.84.0-aarch64-unknown-linux-gnu.tar.xz",
                "https://static.rust-lang.org/dist/2026-12-01/rust-src-nightly.tar.xz",
                "https://github.com/astral-sh/python-build-standalone/releases/download/20250106/\
                 cpython-3.13.1+20250106-aarch64-unknown-linux-gnu-install_only.tar.gz",
                "https://github.com/cli/cli/releases/download/v1.0/cli_1.0_linux_arm64.tar.gz",
                "https://github.com/other/tool/releases/download/v1/tool.tar.gz",
                "https://github.com/rust-lang/regex.git/info/lfs/objects/batch",
                "https://github.com/someone/private.git/info/refs",
            ],
            &Scan {
                rust_toolchain: vec!["1.83.0".into()],
                python: vec!["3.11".into()],
                ..Scan::default()
            },
        );
        assert_eq!(
            asked.apt,
            BTreeMap::from([("deb".to_string(), BTreeSet::from(["wget".to_string()]))])
        );
        let widened = |id: &str| -> Vec<String> {
            asked.widen[id]
                .iter()
                .map(|(setting, value)| format!("{setting}={value}"))
                .collect()
        };
        assert_eq!(
            widened("rust"),
            [
                "components=rust-src",
                "targets=aarch64-unknown-linux-gnu",
                "toolchains=1.83.0",
                "toolchains=1.84.0",
                "toolchains=nightly-2026-12-01",
            ]
        );
        assert_eq!(
            widened("uv"),
            [
                "pythons=3.11",
                "pythons=3.13.1",
                "triples=aarch64-unknown-linux-gnu"
            ]
        );
        assert_eq!(
            widened("tools"),
            [
                "assets.cli/cli.files=cli_1.0_linux_arm64.tar.gz",
                "assets.cli/cli.tags=v1.0"
            ]
        );
        assert_eq!(widened("src"), ["lfs=github.com/rust-lang/regex"]);
        let expected = [
            "vendor.example.org/apt/pool/main/t/tool/tool_2.0_amd64.deb: [repository.vendor] \
             carries every package",
            "github.com/other/tool/releases/download/v1/tool.tar.gz: a release of other/tool, \
             which no repository of the input mirrors",
            "git repository github.com/someone/private is not mirrored",
        ];
        assert_eq!(
            asked.unserved.len(),
            expected.len(),
            "{:#?}",
            asked.unserved
        );
        for (line, expected) in asked.unserved.iter().zip(expected) {
            assert!(line.contains(expected), "{line}\n  should hold: {expected}");
        }

        // Applied for the run: each setting widened in memory, once.
        let mut config = Config::parse(CONFIG).unwrap();
        let applied = crate::widen::apply(&asked.widen, &mut config).unwrap();
        assert_eq!(applied.len(), 11, "{applied:#?}");
        let rust = config.repositories["rust"].rustup().unwrap();
        assert_eq!(rust.toolchains.len(), 4);
        assert_eq!(rust.targets, ["aarch64-unknown-linux-gnu"]);
        let uv = config.repositories["uv"].uv().unwrap();
        assert_eq!(
            uv.pythons
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["3.11", "3.12", "3.13.1"]
        );
        let tools = &config.repositories["tools"]
            .github_release()
            .unwrap()
            .assets["cli/cli"];
        assert_eq!(tools.files, ["*.tar.gz", "cli_1.0_linux_arm64.tar.gz"]);
        let src = config.repositories["src"].git().unwrap();
        assert_eq!(
            src.lfs.repos.get("github.com/rust-lang/regex"),
            Some(&LfsPolicy::All)
        );
        assert_eq!(
            crate::widen::apply(&asked.widen, &mut config).unwrap(),
            Vec::<String>::new()
        );
    }
}
