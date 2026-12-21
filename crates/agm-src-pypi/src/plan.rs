//! The raw files of a `PyPI` snapshot (protocol §3.3).

use std::collections::{BTreeMap, BTreeSet};

use crate::simple::{MetadataFile, SimplePage};

/// The name of the public name list, at the top of the `PyPI` host
/// (protocol §3.3).
const NAMES_FILE: &str = ".agm-names";

/// One raw file a snapshot carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanFile {
    /// The path in the snapshot tree, starting with the host name.
    pub path: String,
    /// The SHA-256 the content must have, when known before the fetch.
    pub sha256: Option<String>,
    /// The byte length, when known before the fetch.
    pub size: Option<u64>,
}

/// The raw files of one `PyPI` snapshot and its `.agm-names` content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyPiPlan {
    /// The files.
    pub files: Vec<PlanFile>,
    /// Every project name in the plan, sorted and unique.
    pub names: Vec<String>,
}

/// The URL of a version's JSON API page: `base_url` without its trailing
/// `/`, then `/pypi/<project>/<version>/json`.
#[must_use]
pub fn release_url(base_url: &str, project: &str, version: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/pypi/{project}/{version}/json")
}

/// The URL of a project's simple page: `base_url` without its trailing
/// `/`, then `/simple/<project>/`.
#[must_use]
pub fn simple_url(base_url: &str, project: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/simple/{project}/")
}

/// The snapshot path of `url`, when it can be one (`agm_core::url`).
fn served(url: &str) -> Option<String> {
    agm_core::url::served_path(url).ok().map(str::to_string)
}

/// Plan the raw files of one `PyPI` snapshot (protocol §3.3).
///
/// Below the host of `base_url`: the name list, the simple page of every
/// project, and the JSON API page of each version its page lists (decision
/// 60). Below the host of their URLs: every distribution file, with the
/// hash and size its page gives, and the metadata file of each that has
/// one, `<path>.metadata`. Each group is sorted by path; a path given
/// twice keeps its first hash. A URL that is not `https` with a host has
/// no path in the tree, so its file is left out.
#[must_use]
pub fn plan_snapshot(projects: &[(String, SimplePage)], base_url: &str) -> PyPiPlan {
    let mut names = BTreeSet::new();
    let mut pages = BTreeSet::new();
    let mut downloads: BTreeMap<String, (Option<String>, Option<u64>)> = BTreeMap::new();
    for (project, page) in projects {
        names.insert(project.clone());
        pages.extend(served(&simple_url(base_url, project)));
        for version in &page.versions {
            pages.extend(served(&release_url(base_url, project, version)));
        }
        for file in &page.files {
            let Some(path) = served(&file.url) else {
                continue;
            };
            if let MetadataFile::Present(hash) = &file.metadata {
                downloads
                    .entry(format!("{path}.metadata"))
                    .or_insert_with(|| (hash.clone(), None));
            }
            downloads
                .entry(path)
                .or_insert_with(|| (file.sha256.clone(), file.size));
        }
    }
    let names_file = served(&format!("{}/{NAMES_FILE}", base_url.trim_end_matches('/')));
    let mut files = Vec::with_capacity(1 + pages.len() + downloads.len());
    files.extend(names_file.into_iter().chain(pages).map(|path| PlanFile {
        path,
        sha256: None,
        size: None,
    }));
    files.extend(
        downloads
            .into_iter()
            .map(|(path, (sha256, size))| PlanFile { path, sha256, size }),
    );
    PyPiPlan {
        files,
        names: names.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use agm_core::store::Hash;

    use super::*;
    use crate::DEFAULT_BASE_URL;
    use crate::simple::{SimpleFile, Yanked};

    fn hash(tag: &str) -> String {
        Hash::of(tag.as_bytes()).to_hex()
    }

    /// A page of one version with an sdist and a wheel with metadata.
    fn page(project: &str, version: &str) -> SimplePage {
        let file = |name: String, metadata| SimpleFile {
            url: format!("https://files.pythonhosted.org/packages/aa/{name}"),
            sha256: Some(hash(&name)),
            filename: name,
            requires_python: None,
            size: Some(7),
            upload_time: None,
            yanked: Yanked::No,
            metadata,
        };
        SimplePage {
            name: Some(project.to_string()),
            api_minor: 4,
            last_serial: None,
            status: None,
            versions: vec![version.to_string()],
            files: vec![
                file(format!("{project}-{version}.tar.gz"), MetadataFile::Absent),
                file(
                    format!("{project}-{version}-py3-none-any.whl"),
                    MetadataFile::Present(Some(hash("m"))),
                ),
            ],
        }
    }

    #[test]
    fn the_plan_lists_names_pages_files_and_metadata_files() {
        let projects = [
            ("demo".to_string(), page("demo", "1.0")),
            ("alpha".to_string(), page("alpha", "2.0")),
        ];
        let plan = plan_snapshot(&projects, DEFAULT_BASE_URL);
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "pypi.org/.agm-names",
                "pypi.org/pypi/alpha/2.0/json",
                "pypi.org/pypi/demo/1.0/json",
                "pypi.org/simple/alpha/",
                "pypi.org/simple/demo/",
                "files.pythonhosted.org/packages/aa/alpha-2.0-py3-none-any.whl",
                "files.pythonhosted.org/packages/aa/alpha-2.0-py3-none-any.whl.metadata",
                "files.pythonhosted.org/packages/aa/alpha-2.0.tar.gz",
                "files.pythonhosted.org/packages/aa/demo-1.0-py3-none-any.whl",
                "files.pythonhosted.org/packages/aa/demo-1.0-py3-none-any.whl.metadata",
                "files.pythonhosted.org/packages/aa/demo-1.0.tar.gz",
            ]
        );
        assert_eq!(plan.names, ["alpha", "demo"]);
        assert_eq!(
            plan.files[5].sha256,
            Some(hash("alpha-2.0-py3-none-any.whl"))
        );
        assert_eq!(plan.files[5].size, Some(7));
        assert_eq!(
            (plan.files[6].sha256.clone(), plan.files[6].size),
            (Some(hash("m")), None)
        );
    }

    #[test]
    fn the_plan_leaves_out_what_has_no_path_and_follows_the_base_url() {
        let mut broken = page("demo", "1.0");
        broken.files[0].url = "http://files.pythonhosted.org/demo-1.0.tar.gz".to_string();
        let plan = plan_snapshot(
            &[("demo".to_string(), broken)],
            "https://mirror.example/pypi/",
        );
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "mirror.example/pypi/.agm-names",
                "mirror.example/pypi/pypi/demo/1.0/json",
                "mirror.example/pypi/simple/demo/",
                "files.pythonhosted.org/packages/aa/demo-1.0-py3-none-any.whl",
                "files.pythonhosted.org/packages/aa/demo-1.0-py3-none-any.whl.metadata",
            ]
        );
    }
}
