//! Wishes for the kinds whose scope the configuration sets (protocol §10,
//! I12): rustup, uv, `github-release` and git.
//!
//! A wish there widens a setting of a repository the input names, for this
//! run only: a rustup toolchain, host, target or component; a uv release,
//! Python or triple; a release's tag and asset; a mirrored git repository's
//! LFS objects. The widening is applied to the configuration in memory
//! ([`apply`]) and never written, so the next run without the wish plans
//! as configured. Something not mirrored at all (a git repository, or the
//! releases of a repository no `github-release` repository lists) is a
//! line for the operator to approve, never added (protocol §10).

use std::collections::{BTreeMap, BTreeSet};

use crate::config::{Config, Repository, TagSelector};
use crate::git_lfs::LfsPolicy;

/// The settings widened, by repository id: `(setting, value)` pairs, the
/// setting as the configuration names it (`toolchains`, `pythons`,
/// `assets.<repo>.tags`, `lfs`, …).
pub type Widening = BTreeMap<String, BTreeSet<(String, String)>>;

/// The named repositories of `kind`, by id.
fn of_kind<'a>(
    config: &'a Config,
    repositories: &'a BTreeSet<String>,
    kind: &'a str,
) -> impl Iterator<Item = (&'a str, &'a Repository)> {
    repositories.iter().filter_map(move |id| {
        let repository = config.repositories.get(id)?;
        (repository.kind_name() == kind).then_some((id.as_str(), repository))
    })
}

/// Widen `setting` of every named repository of `kind` by each of
/// `values`; `false` when there is none.
fn widen_all(
    config: &Config,
    repositories: &BTreeSet<String>,
    widening: &mut Widening,
    kind: &str,
    changes: &[(&str, String)],
) -> bool {
    let mut any = false;
    for (id, _) in of_kind(config, repositories, kind) {
        any = true;
        let set = widening.entry(id.to_string()).or_default();
        for (setting, value) in changes {
            set.insert(((*setting).to_string(), value.clone()));
        }
    }
    any
}

/// A wish URL of one of these kinds: the widening it asks, or a line for
/// the operator. `None` when the host is none of theirs.
pub(crate) fn wish(
    config: &Config,
    repositories: &BTreeSet<String>,
    widening: &mut Widening,
    host: &str,
    path: &str,
) -> Option<Result<(), String>> {
    let segments: Vec<&str> = path.split('/').collect();
    let none = |kind: &str| Err(format!("no {kind} repository of the input serves it"));
    Some(match (host, segments.as_slice()) {
        ("static.rust-lang.org", ["dist", ..]) => match rustup_changes(&segments) {
            Some(changes) => {
                if widen_all(config, repositories, widening, "rustup", &changes) {
                    Ok(())
                } else {
                    none("rustup")
                }
            }
            None => Err("not a rustup file this side maps".to_string()),
        },
        (
            "github.com",
            [
                "astral-sh",
                project @ ("uv" | "python-build-standalone"),
                "releases",
                "download",
                tag,
                file,
            ],
        )
        | (
            "releases.astral.sh",
            [
                "github",
                project @ ("uv" | "python-build-standalone"),
                "releases",
                "download",
                tag,
                file,
            ],
        ) => {
            let changes = uv_changes(project, tag, file)
                .ok_or_else(|| "not a uv release or Python build".to_string());
            changes.and_then(|changes| {
                if widen_all(config, repositories, widening, "uv", &changes) {
                    Ok(())
                } else {
                    none("uv")
                }
            })
        }
        ("astral.sh", ["uv", version, ..])
        | ("releases.astral.sh", ["installers", "uv", version, ..]) => {
            let changes = [("versions", (*version).to_string())];
            if *version == "latest" {
                Err("the newest installer: uv's newest selected release is mirrored".to_string())
            } else if widen_all(config, repositories, widening, "uv", &changes) {
                Ok(())
            } else {
                none("uv")
            }
        }
        ("github.com", [owner, name, "releases", "download", tag, asset]) => release(
            config,
            repositories,
            widening,
            &format!("{owner}/{name}"),
            tag,
            asset,
        ),
        ("github.com" | "gitlab.com" | "codeberg.org", [owner, name, ..]) => git(
            config,
            repositories,
            widening,
            &format!("{host}/{owner}/{}", name.trim_end_matches(".git")),
        ),
        _ => return None,
    })
}

/// A scanned `rust-toolchain` version: a toolchain of each named rustup
/// repository.
pub(crate) fn toolchain(
    config: &Config,
    repositories: &BTreeSet<String>,
    widening: &mut Widening,
    version: &str,
) -> Result<(), String> {
    if agm_src_rustup::parse_toolchain(version).is_err() {
        return Err("not a toolchain this side mirrors".to_string());
    }
    let changes = [("toolchains", version.to_string())];
    if widen_all(config, repositories, widening, "rustup", &changes) {
        Ok(())
    } else {
        Err("no rustup repository of the input serves it".to_string())
    }
}

/// A scanned Python version: a Python of each named uv repository.
pub(crate) fn python(
    config: &Config,
    repositories: &BTreeSet<String>,
    widening: &mut Widening,
    version: &str,
) -> Result<(), String> {
    if version.parse::<agm_src_uv::PythonSpec>().is_err() {
        return Err("not a Python version uv installs".to_string());
    }
    let changes = [("pythons", version.to_string())];
    if widen_all(config, repositories, widening, "uv", &changes) {
        Ok(())
    } else {
        Err("no uv repository of the input serves it".to_string())
    }
}

/// A git repository asked for, `host/owner/name`: a mirrored one's LFS
/// objects, all of them, for the run (a miss on a mirrored repository is a
/// ref or an LFS object it does not carry); one not mirrored is for the
/// operator.
pub(crate) fn git(
    config: &Config,
    repositories: &BTreeSet<String>,
    widening: &mut Widening,
    repo: &str,
) -> Result<(), String> {
    let mut mirrored = false;
    for (id, repository) in of_kind(config, repositories, "git") {
        if repository
            .git()
            .is_some_and(|git| git.repos.iter().any(|listed| listed == repo))
        {
            mirrored = true;
            widening
                .entry(id.to_string())
                .or_default()
                .insert(("lfs".to_string(), repo.to_string()));
        }
    }
    if mirrored {
        Ok(())
    } else {
        Err(format!(
            "git repository {repo} is not mirrored: approve it into a git repository"
        ))
    }
}

/// A release asset of `repo`: its tag and its name, in each named
/// `github-release` repository that lists `repo`.
fn release(
    config: &Config,
    repositories: &BTreeSet<String>,
    widening: &mut Widening,
    repo: &str,
    tag: &str,
    asset: &str,
) -> Result<(), String> {
    let mut listed = false;
    for (id, repository) in of_kind(config, repositories, "github-release") {
        let Some(releases) = repository.github_release() else {
            continue;
        };
        for (key, assets) in &releases.assets {
            if format!("{}/{}", assets.repo.owner, assets.repo.name) == repo {
                listed = true;
                let set = widening.entry(id.to_string()).or_default();
                set.insert((format!("assets.{key}.tags"), tag.to_string()));
                set.insert((format!("assets.{key}.files"), asset.to_string()));
            }
        }
    }
    if listed {
        Ok(())
    } else {
        Err(format!(
            "a release of {repo}, which no repository of the input mirrors: approve it into a \
             github-release repository"
        ))
    }
}

/// What a rustup `dist/` file asks: its toolchain, and its component on
/// its target (`rust-std` a target, the host tools a host, any other
/// component a component and its host).
fn rustup_changes(segments: &[&str]) -> Option<Vec<(&'static str, String)>> {
    let (date, file) = match segments {
        ["dist", date, file] => (Some(*date), *file),
        ["dist", file] => (None, *file),
        _ => return None,
    };
    let file = file.trim_end_matches(".sha256").trim_end_matches(".asc");
    let dated = |channel: &str| match date {
        Some(date) if date.parse::<jiff::civil::Date>().is_ok() => format!("{channel}-{date}"),
        _ => channel.to_string(),
    };
    if let Some(rest) = file.strip_prefix("channel-rust-") {
        let name = rest.strip_suffix(".toml")?;
        let toolchain = if matches!(name, "stable" | "beta" | "nightly") {
            dated(name)
        } else {
            name.to_string()
        };
        return Some(vec![("toolchains", toolchain)]);
    }
    let stem = [".tar.xz", ".tar.gz", ".tar.zst"]
        .iter()
        .find_map(|extension| file.strip_suffix(extension))?;
    let tokens: Vec<&str> = stem.split('-').collect();
    let at = tokens.iter().position(|token| {
        matches!(*token, "stable" | "beta" | "nightly")
            || (token.split('.').count() == 3
                && token
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
    })?;
    let component = tokens[..at].join("-");
    let target = tokens[at + 1..].join("-");
    let toolchain = if tokens[at].contains('.') {
        tokens[at].to_string()
    } else {
        dated(tokens[at])
    };
    let mut changes = vec![("toolchains", toolchain)];
    match component.as_str() {
        "" => return None,
        "rust-std" if !target.is_empty() => changes.push(("targets", target)),
        "rust" | "rustc" | "cargo" | "rust-docs" | "rust-std" => {
            if !target.is_empty() {
                changes.push(("hosts", target));
            }
        }
        other => {
            changes.push(("components", other.trim_end_matches("-preview").to_string()));
            if !target.is_empty() {
                changes.push(("hosts", target));
            }
        }
    }
    Some(changes)
}

/// What a uv release asset or a Python build asks.
fn uv_changes(project: &str, tag: &str, file: &str) -> Option<Vec<(&'static str, String)>> {
    if project == "uv" {
        return Some(vec![("versions", tag.to_string())]);
    }
    let build = agm_src_uv::parse_build_name(file)?;
    let python = format!(
        "{}{}",
        build.version,
        if build.freethreaded { "t" } else { "" }
    );
    Some(vec![("pythons", python), ("triples", build.triple)])
}

/// Apply `widening` to `config`, in memory, for this run (I12): each
/// value parsed as the configuration would, and added when not already
/// there. Returns one line per setting widened, for the operator.
///
/// # Errors
/// Returns every value that does not parse as its setting, one per line.
pub fn apply(widening: &Widening, config: &mut Config) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let mut problems = Vec::new();
    for (id, changes) in widening {
        let Some(repository) = config.repositories.get_mut(id) else {
            continue;
        };
        for (setting, value) in changes {
            match widen_one(repository, setting, value) {
                Ok(true) => lines.push(format!("{id}: {setting} + {value}, for this run")),
                Ok(false) => {}
                Err(problem) => problems.push(format!("{id}: {setting} {value:?}: {problem}")),
            }
        }
    }
    if problems.is_empty() {
        Ok(lines)
    } else {
        Err(problems.join("\n"))
    }
}

/// Add `value` to `setting` of `repository`; whether it was not there.
fn widen_one(repository: &mut Repository, setting: &str, value: &str) -> Result<bool, String> {
    fn push<T: PartialEq>(list: &mut Vec<T>, item: T) -> bool {
        if list.contains(&item) {
            false
        } else {
            list.push(item);
            true
        }
    }
    Ok(match (repository, setting) {
        (Repository::Rustup(rustup), "toolchains") => push(
            &mut rustup.toolchains,
            agm_src_rustup::parse_toolchain(value).map_err(|error| error.to_string())?,
        ),
        (Repository::Rustup(rustup), "hosts") => push(&mut rustup.hosts, value.to_string()),
        (Repository::Rustup(rustup), "targets") => push(&mut rustup.targets, value.to_string()),
        (Repository::Rustup(rustup), "components") => {
            push(&mut rustup.components, value.to_string())
        }
        (Repository::Uv(uv), "versions") => {
            push(&mut uv.versions, TagSelector::Exact(value.to_string()))
        }
        (Repository::Uv(uv), "pythons") => {
            let added = push(
                &mut uv.pythons,
                value
                    .parse::<agm_src_uv::PythonSpec>()
                    .map_err(|error| error.to_string())?,
            );
            uv.pythons.sort();
            added
        }
        (Repository::Uv(uv), "triples") => {
            if !agm_src_uv::is_known_triple(value) {
                return Err("not a triple uv's Python builds are mirrored for".to_string());
            }
            let added = push(&mut uv.triples, value.to_string());
            uv.triples.sort();
            added
        }
        (Repository::Git(git), "lfs") => {
            git.lfs.repos.insert(value.to_string(), LfsPolicy::All) != Some(LfsPolicy::All)
        }
        (Repository::GithubRelease(releases), setting) => {
            let (key, list) = setting
                .strip_prefix("assets.")
                .and_then(|rest| rest.rsplit_once('.'))
                .ok_or("not a setting of a github-release repository")?;
            let assets = releases
                .assets
                .get_mut(key)
                .ok_or("not an asset entry of the repository")?;
            match list {
                "tags" => push(&mut assets.tags, TagSelector::Exact(value.to_string())),
                "files" => push(&mut assets.files, value.to_string()),
                _ => return Err("not a setting of a github-release repository".to_string()),
            }
        }
        _ => return Err("not a setting of this repository's kind".to_string()),
    })
}
