//! `agm status --review FILE` (protocol §11.1, I9): what would leave the
//! site, in readable form, for the operator to approve.
//!
//! FILE is either a report (`report.json`, protocol §4.3) or the lines
//! copied for paper (§4.2): state lines and repair lines, one per line.
//! Every field is shown; a hash the site holds a hole for is shown with
//! its paths in the repository's kept snapshots, so the operator sees what
//! a repair reveals.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agm_core::lines::{RepairLine, Request, StateLine};
use agm_core::report::Report;
use agm_core::root::Root;
use agm_core::store::Hash;
use agm_import::ImportStore;

use crate::Error;

/// The largest file reviewed: a report at its bounds.
pub const MAX_REVIEWED: u64 = 64 << 20;

/// The review of `file` against the site at `store_dir`, one line each.
///
/// # Errors
/// Returns [`Error::Report`] when the file cannot be read or does not
/// parse, or the store cannot be read.
pub fn review(store_dir: &Path, file: &Path) -> Result<Vec<String>, Error> {
    let bytes = agm_core::fsio::read_bounded(file, MAX_REVIEWED)
        .map_err(|error| Error::Report(format!("{}: {error}", file.display())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::Report(format!("{}: not UTF-8", file.display())))?;
    let store = ImportStore::open(store_dir)?;
    if text.trim_start().starts_with('{') {
        let report = Report::from_cjson(&text)
            .map_err(|error| Error::Report(format!("{}: {error}", file.display())))?;
        report_lines(&store, &report)
    } else {
        lines_review(&store, &text)
    }
}

/// Review state lines and repair lines.
fn lines_review(store: &ImportStore, text: &str) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let bad = |error: agm_core::lines::Error| {
            Error::Report(format!("line {}: {line:?}: {error:?}", at + 1))
        };
        if line.contains('/') {
            let repair = RepairLine::parse(line).map_err(bad)?;
            repair_review(store, &repair, &mut out)?;
        } else {
            let state = StateLine::parse(line).map_err(bad)?;
            out.push(format!(
                "state line {line}: {} is at snapshot {} ({})",
                state.repository,
                state.seq,
                state_match(store, &state)?
            ));
        }
    }
    Ok(out)
}

/// Whether a state line names this site's snapshot.
fn state_match(store: &ImportStore, line: &StateLine) -> Result<String, Error> {
    let Some(state) = store.state(&line.repository)? else {
        return Ok("not a repository of this site".to_string());
    };
    Ok(match state.root {
        Some(root) if state.seq == line.seq && line.verify(root) => {
            "this site's latest snapshot".to_string()
        }
        _ => format!("not this site's latest snapshot, {}", state.seq),
    })
}

/// Review a repair line: each file it names, with its paths.
fn repair_review(
    store: &ImportStore,
    line: &RepairLine,
    out: &mut Vec<String>,
) -> Result<(), Error> {
    let files: BTreeMap<u64, Hash> = store
        .holes(&line.repository)?
        .into_iter()
        .filter(|record| record.seq == line.seq && record.tid == line.tid)
        .flat_map(|record| record.files)
        .collect();
    let indices: Vec<u64> = line
        .indices
        .iter()
        .flat_map(|range| range.first..=range.last)
        .collect();
    out.push(format!(
        "repair line: {}, transition {} {}: {} {} files",
        line.repository,
        line.seq,
        line.tid,
        request_words(line.request),
        indices.len()
    ));
    let wanted: BTreeSet<Hash> = files.values().copied().collect();
    let paths = paths_of(store, &[line.repository.as_str()], &wanted)?;
    for index in indices {
        match files.get(&index) {
            Some(hash) => out.push(format!("  file {index}: {}", described(hash, &paths))),
            None => out.push(format!("  file {index}: not a hole this site records")),
        }
    }
    Ok(())
}

/// What a request asks, in words.
fn request_words(request: Request) -> &'static str {
    match request {
        Request::Retry => "send again",
        Request::Alternatives => "find alternatives for",
    }
}

/// A hash with its paths, or a note that none was found.
fn described(hash: &Hash, paths: &BTreeMap<Hash, Vec<String>>) -> String {
    match paths.get(hash) {
        Some(paths) => format!("{} ({hash})", paths.join(", ")),
        None => format!("{hash} (no path in the kept snapshots)"),
    }
}

/// The paths of `wanted` in the kept snapshots of `repositories`.
fn paths_of(
    store: &ImportStore,
    repositories: &[&str],
    wanted: &BTreeSet<Hash>,
) -> Result<BTreeMap<Hash, Vec<String>>, Error> {
    let mut paths: BTreeMap<Hash, BTreeSet<String>> = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    for repository in repositories {
        let Some(state) = store.state(repository)? else {
            continue;
        };
        for root in &state.keep {
            let tree = root_tree(store, repository, root).map_err(Error::Report)?;
            let mut leaves = Vec::new();
            crate::static_tree::walk(store.store(), tree, &mut leaves, &mut Vec::new())
                .map_err(Error::Report)?;
            for (path, hash, _) in leaves {
                if wanted.contains(&hash) {
                    paths
                        .entry(hash)
                        .or_default()
                        .insert(format!("{repository}:{path}"));
                }
            }
        }
    }
    Ok(paths
        .into_iter()
        .map(|(hash, paths)| (hash, paths.into_iter().collect()))
        .collect())
}

/// The tree of the root `root`.
fn root_tree(store: &ImportStore, repository: &str, root: &Hash) -> Result<Hash, String> {
    let bytes = store
        .store()
        .get(root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{repository}: the root {root} is not in the store"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{repository}: the root is not UTF-8"))?;
    Ok(Root::from_cjson(text)
        .map_err(|error| format!("{repository}: {error}"))?
        .tree)
}

/// A report, every field.
fn report_lines(store: &ImportStore, report: &Report) -> Result<Vec<String>, Error> {
    let mut out = vec![
        format!(
            "report written {} by agm {}",
            report.created, report.agm_version
        ),
        format!(
            "formats: volume {:?}, archive {}, tree {:?}, snapshot {:?}",
            report.formats.volume,
            report
                .formats
                .archive
                .iter()
                .map(|archive| archive.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            report.formats.tree,
            report.formats.snapshot
        ),
    ];
    section(
        &mut out,
        "repositories",
        report.repositories.iter(),
        |(id, base)| {
            let line = StateLine::new(id.as_str(), base.seq);
            format!(
                "{id} at snapshot {} (state line {id} {}-{}), root {}",
                base.seq,
                base.seq,
                line.check_for(base.root),
                base.root
            )
        },
    );
    if let Some(recovery) = &report.recovery {
        // The have list beside it is not readable, only its size is: it
        // can name nothing the online side did not send (protocol §11.1).
        out.push(format!(
            "recovery of {}: a have list of {} blobs (digest {}), keeping {} roots:",
            recovery.repository,
            recovery.have.count,
            recovery.have.digest,
            recovery.keep.len()
        ));
        out.extend(recovery.keep.iter().map(|root| format!("  {root}")));
    }
    section(&mut out, "imports", report.imports.iter(), |import| {
        let errors = if import.errors.is_empty() {
            String::new()
        } else {
            format!(": {}", import.errors.join(", "))
        };
        format!(
            "{} volume {} {}{errors}",
            import.bundle,
            import.volume,
            import.result.as_str()
        )
    });
    section(&mut out, "pending", report.pending.iter(), |pending| {
        format!(
            "{} volume {}: {}",
            pending.bundle, pending.volume, pending.reason
        )
    });
    section(&mut out, "held", report.held.iter(), |held| {
        format!("{}: {}", held.repository, held.reason)
    });
    let wanted: BTreeSet<Hash> = report
        .repair
        .retry
        .iter()
        .chain(&report.repair.alternatives)
        .copied()
        .collect();
    let repositories: Vec<&str> = report.repositories.keys().map(String::as_str).collect();
    let paths = paths_of(store, &repositories, &wanted)?;
    for (request, hashes) in [
        (Request::Retry, &report.repair.retry),
        (Request::Alternatives, &report.repair.alternatives),
    ] {
        let title = format!("repair, {}", request_words(request));
        section(&mut out, &title, hashes.iter(), |hash| {
            described(hash, &paths)
        });
    }
    section(&mut out, "wishlist", report.wishlist.iter(), |wish| {
        format!("{} ({} requests)", wish.url, wish.hits)
    });
    scan_lines(&mut out, &report.scan);
    Ok(out)
}

/// The scan's entries, by ecosystem.
fn scan_lines(out: &mut Vec<String>, scan: &agm_core::report::Scan) {
    let pair = |[a, b]: &[String; 2]| format!("{a} {b}");
    section(out, "scan, cargo", scan.cargo.iter(), pair);
    section(out, "scan, cargo-git", scan.cargo_git.iter(), pair);
    section(out, "scan, pypi", scan.pypi.iter(), pair);
    section(
        out,
        "scan, rust-toolchain",
        scan.rust_toolchain.iter(),
        String::clone,
    );
    section(out, "scan, python", scan.python.iter(), String::clone);
}

/// A titled section, its items indented, `(none)` when empty.
fn section<T>(
    out: &mut Vec<String>,
    title: &str,
    items: impl ExactSizeIterator<Item = T>,
    show: impl Fn(T) -> String,
) {
    out.push(format!("{title} ({}):", items.len()));
    let before = out.len();
    out.extend(items.map(|item| format!("  {}", show(item))));
    if out.len() == before {
        out.push("  (none)".to_string());
    }
}
