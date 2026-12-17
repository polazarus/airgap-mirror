//! E3: what a popularity selection costs, under each closure rule and
//! version policy, against the real index and the real popularity list.
//!
//! Ignored: it needs a checkout of the crates.io index and a
//! `cargo-popularity/1` blob, which `agm-online`'s `real_dump_popularity`
//! writes when `AGM_POPULARITY_OUT` names a file:
//!
//! ```text
//! AGM_CRATES_INDEX=<index checkout> AGM_POPULARITY=<blob> \
//!     cargo test --release -p agm-src-cargo --test top_n -- --ignored --nocapture
//! ```
//!
//! `AGM_TOP_N` lists the sizes (default `1000,5000,20000`) and
//! `AGM_TOP_N_RULES` the rules, `optional`, `required` or `both` (the
//! default), and `AGM_TOP_N_POLICIES` the policies by name prefix
//! (`latest,cover-recent`, default all): followed optional dependencies make closures large, and the
//! planner's memory with them (E10).
//!
//! The roots are the top N crates by 90-day downloads, each with the
//! policy's versions; index files are read from the checkout as the
//! closures reach them, resolved by the planner's own rule, and the
//! planner then runs without a budget. Optional dependencies are either
//! followed (an unresolvable one left out, E3) or dropped; dev
//! dependencies never followed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use agm_plan::{
    Cargo, Dep, Ecosystem, PkgVer, PkgVersionInfo, PlanConfig, PlanInput, Registry, Root,
    VersionPolicy, plan,
};
use agm_src_cargo::popularity::Popularity;
use agm_src_cargo::{index_path, parse_index_file};

/// The sizes of every version, from the popularity list.
struct Sizes<'a>(&'a Popularity);

impl Sizes<'_> {
    fn of(&self, name: &str, num: &str) -> Option<u64> {
        self.version(name, num).map(|version| version.size)
    }

    fn recent(&self, name: &str, num: &str) -> u64 {
        self.version(name, num).map_or(0, |version| version.recent)
    }

    fn version(
        &self,
        name: &str,
        num: &str,
    ) -> Option<&agm_src_cargo::popularity::VersionPopularity> {
        let crates = &self.0.crates;
        let at = crates
            .binary_search_by(|krate| krate.name.as_bytes().cmp(name.as_bytes()))
            .ok()?;
        let versions = &crates[at].versions;
        let at = versions
            .binary_search_by(|version| version.num.as_bytes().cmp(num.as_bytes()))
            .ok()?;
        Some(&versions[at])
    }
}

/// A registry filled from the index checkout as crates are asked for.
struct Lazy<'a> {
    index: PathBuf,
    sizes: Sizes<'a>,
    optional: bool,
    registry: Registry,
    loaded: BTreeSet<String>,
    missing: usize,
    skipped: usize,
}

impl Lazy<'_> {
    /// Read `name`'s index file into the registry, once.
    fn load(&mut self, name: &str) {
        if !self.loaded.insert(name.to_string()) {
            return;
        }
        let Ok(layout) = index_path(name) else {
            self.missing += 1;
            return;
        };
        let Ok(text) = std::fs::read_to_string(self.index.join(layout)) else {
            self.missing += 1;
            return;
        };
        let Ok(entries) = parse_index_file(&text) else {
            self.skipped += 1;
            return;
        };
        for entry in entries {
            let Some(version) = Cargo::parse_version(&entry.version) else {
                self.skipped += 1;
                continue;
            };
            let mut deps = Vec::new();
            for dep in &entry.deps {
                if dep.kind.as_deref() == Some("dev") || (dep.optional && !self.optional) {
                    continue;
                }
                let target = dep.package.as_deref().unwrap_or(&dep.name);
                let Some(req) = Cargo::parse_req(&dep.req) else {
                    self.skipped += 1;
                    continue;
                };
                let planned = Dep::new(target, req);
                deps.push(if dep.optional {
                    planned.optional()
                } else {
                    planned
                });
            }
            let size = self.sizes.of(&entry.name, &entry.version).unwrap_or(0);
            let ver = PkgVer::new(entry.name.clone(), version);
            self.registry
                .set_recent_downloads(ver.clone(), self.sizes.recent(&entry.name, &entry.version));
            self.registry.insert(PkgVersionInfo {
                ver,
                deps,
                yanked: entry.yanked,
                size,
            });
        }
    }

    /// Load every crate the closure of `seeds` reaches.
    fn reach(&mut self, seeds: Vec<PkgVer>) {
        let mut seen: BTreeSet<PkgVer> = BTreeSet::new();
        let mut work = seeds;
        while let Some(ver) = work.pop() {
            if !seen.insert(ver.clone()) {
                continue;
            }
            let deps = match self.registry.get(&ver.name, &ver.version) {
                Some(info) => info.deps.clone(),
                None => continue,
            };
            for dep in deps {
                self.load(&dep.name);
                if let Some(next) = self.registry.resolve_dep(&dep) {
                    work.push(next);
                }
            }
        }
    }
}

/// One measured selection.
struct Row {
    roots_bytes: u64,
    versions: usize,
    crates: usize,
    bytes: u64,
    cut: usize,
    left_out: usize,
    /// The selection's 90-day downloads.
    recent: u64,
}

fn measure(
    index: &Path,
    popularity: &Popularity,
    ranked: &[&str],
    optional: bool,
    policy: VersionPolicy,
) -> Row {
    let mut lazy = Lazy {
        index: index.to_path_buf(),
        sizes: Sizes(popularity),
        optional,
        registry: Registry::new(),
        loaded: BTreeSet::new(),
        missing: 0,
        skipped: 0,
    };
    let mut roots = Vec::new();
    let mut seeds = Vec::new();
    for (rank, name) in ranked.iter().enumerate() {
        lazy.load(name);
        let dep = Dep::parse(*name, "*").expect("a requirement");
        seeds.extend(lazy.registry.policy_seeds(&dep, policy, &[]));
        let score = u64::try_from(ranked.len() - rank).unwrap_or(0);
        roots.push(Root { dep, score, policy });
    }
    let roots_bytes = seeds.iter().map(|ver| size(&lazy.registry, ver)).sum();
    lazy.reach(seeds);
    let input = PlanInput {
        registry: lazy.registry,
        roots,
        mandatory: Vec::new(),
        previous: Vec::new(),
        drop: Vec::new(),
        config: PlanConfig::default(),
        new_snapshot: true,
    };
    let outcome = plan(&input);
    let crates: BTreeSet<&str> = outcome
        .selected
        .keys()
        .map(|ver| ver.name.as_str())
        .collect();
    Row {
        roots_bytes,
        versions: outcome.selected.len(),
        crates: crates.len(),
        bytes: outcome
            .selected
            .keys()
            .map(|ver| size(&input.registry, ver))
            .sum(),
        cut: outcome.cut.len(),
        recent: outcome
            .selected
            .keys()
            .map(|ver| Sizes(popularity).recent(&ver.name, &ver.version_text()))
            .sum(),
        left_out: outcome
            .unresolved
            .iter()
            .filter(|note| note.starts_with("optional dependency"))
            .count(),
    }
}

fn size(registry: &Registry, ver: &PkgVer) -> u64 {
    registry
        .get(&ver.name, &ver.version)
        .map_or(0, |info| info.size)
}

fn percent(part: u64, whole: u64) -> f64 {
    #[allow(clippy::cast_precision_loss, reason = "a figure for a table")]
    let share = part as f64 * 100.0 / whole.max(1) as f64;
    share
}

fn gb(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "a figure for a table")]
    let gb = bytes as f64 / 1e9;
    format!("{gb:.2} GB")
}

#[test]
#[ignore = "needs AGM_CRATES_INDEX and AGM_POPULARITY"]
fn top_n_closures() {
    let index = PathBuf::from(std::env::var("AGM_CRATES_INDEX").expect("AGM_CRATES_INDEX"));
    let blob = std::fs::read(std::env::var("AGM_POPULARITY").expect("AGM_POPULARITY")).unwrap();
    let popularity = Popularity::parse(&blob).unwrap();
    let mut ranked: Vec<(&str, u64)> = popularity
        .crates
        .iter()
        .map(|krate| (krate.name.as_str(), krate.recent))
        .collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(right.0)));
    let ranked: Vec<&str> = ranked.into_iter().map(|(name, _)| name).collect();
    let all_recent: u64 = popularity.crates.iter().map(|krate| krate.recent).sum();
    println!(
        "popularity of {}, window {} to {}",
        popularity.dump, popularity.first_day, popularity.last_day
    );
    let policies = [
        ("latest", VersionPolicy::Latest),
        (
            "latest-per-major max 2",
            VersionPolicy::LatestPerMajor { max: Some(2) },
        ),
        (
            "latest-per-major max 3",
            VersionPolicy::LatestPerMajor { max: Some(3) },
        ),
        (
            "cover-recent 80% max 4",
            VersionPolicy::CoverRecent {
                numerator: 4,
                denominator: 5,
                max: Some(4),
            },
        ),
        (
            "cover-recent 90% max 8",
            VersionPolicy::CoverRecent {
                numerator: 9,
                denominator: 10,
                max: Some(8),
            },
        ),
    ];
    // `AGM_TOP_N_POLICIES`: the names of the policies to run, by prefix.
    let wanted = std::env::var("AGM_TOP_N_POLICIES").ok();
    let policies: Vec<_> = policies
        .into_iter()
        .filter(|(name, _)| {
            wanted
                .as_deref()
                .is_none_or(|wanted| wanted.split(',').any(|prefix| name.starts_with(prefix)))
        })
        .collect();
    let tops: Vec<usize> = std::env::var("AGM_TOP_N")
        .unwrap_or_else(|_| "1000,5000,20000".to_string())
        .split(',')
        .map(|top| top.parse().expect("a number"))
        .collect();
    let rules: Vec<bool> = match std::env::var("AGM_TOP_N_RULES").as_deref() {
        Ok("optional") => vec![true],
        Ok("required") => vec![false],
        _ => vec![true, false],
    };
    let mut table: BTreeMap<(usize, usize, bool), String> = BTreeMap::new();
    for &top in &tops {
        for (at, (policy_name, policy)) in policies.iter().enumerate() {
            for &optional in &rules {
                let started = Instant::now();
                let row = measure(&index, &popularity, &ranked[..top], optional, *policy);
                let line = format!(
                    "top {top:>6} | {policy_name:<22} | {} | roots alone {} | {} versions of {} crates, {} | cut {} | optional left out {} | {:.1}% of 90-day downloads | {:.0?}",
                    if optional {
                        "optional followed"
                    } else {
                        "required only    "
                    },
                    gb(row.roots_bytes),
                    row.versions,
                    row.crates,
                    gb(row.bytes),
                    row.cut,
                    row.left_out,
                    percent(row.recent, all_recent),
                    started.elapsed()
                );
                println!("{line}");
                table.insert((top, at, optional), line);
            }
        }
    }
    assert_eq!(table.len(), tops.len() * policies.len() * rules.len());
    let peak = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .map(ToString::to_string)
        })
        .unwrap_or_default();
    println!("peak {peak}");
}
