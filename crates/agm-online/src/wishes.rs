//! What a site's wishes and scan ask of this run's sync (protocol §10,
//! decision 66, I11).
//!
//! Each wish URL is mapped to a request of a repository the report names
//! by protocol §10's table, and so is each scan entry: a crate and its
//! version to each cargo repository, a project and its version to each
//! `PyPI` repository. The sync takes them as pins of that run only, before
//! the popularity roots, so they are first within the budget; a name
//! upstream does not have is dropped there, with a note. What no named
//! repository serves is listed for the operator, never added. Nothing of
//! it is written: [`Asked`] lives in memory for the one run.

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
    /// What no repository of the input serves, one line each, for the
    /// operator to approve into a repository or leave.
    pub unserved: Vec<String>,
}

impl Asked {
    /// Whether nothing is asked of any repository.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cargo.is_empty() && self.pypi.is_empty()
    }

    /// The repositories something is asked of.
    #[must_use]
    pub fn repositories(&self) -> BTreeSet<String> {
        self.cargo.keys().chain(self.pypi.keys()).cloned().collect()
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
        } else {
            asked.unserved.push(format!(
                "{}: not a crate or a PyPI project; other kinds are not taken yet (I12)",
                wish.url
            ));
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
        asked.unserved.push(format!(
            "git {url} at {commit}: a git source is mirrored only once approved into a git \
             repository"
        ));
    }
    for version in &scan.rust_toolchain {
        asked
            .unserved
            .push(format!("rust toolchain {version}: not taken yet (I12)"));
    }
    for version in &scan.python {
        asked
            .unserved
            .push(format!("python {version}: not taken yet (I12)"));
    }
    asked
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
