//! `agm status --report FILE REPOSITORY...` (protocol §4.3, I8): the
//! report about some repositories, for the online side.
//!
//! It holds, for the repositories named and nothing else: their `seq` and
//! root, the volumes imported since the previous report that name them
//! ([`crate::imports`]), their staged volumes and held roots, their holes
//! under `retry` or `alternatives` as asked, the misses of
//! `<store>/logs/wishlist.log` on the hosts they serve, counted, and the
//! scan of the directories given ([`crate::scan`]). Writing it takes the
//! imports it names off the site's log.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agm_core::lines::Request as Repairs;
use agm_core::report::{
    ArchiveName, Formats, HaveSummary, Held, Import, MAX_REPAIR_HASHES, MAX_WISHLIST, Pending,
    Recovery, Repair, Report, Scan, Wish,
};
use agm_core::root::Kind;
use agm_core::store::Hash;
use agm_core::volume::Base;
use agm_import::ImportStore;
use jiff::Timestamp;

use crate::Error;
use crate::wish::WishFilter;

/// The wishlist log, below the store.
pub const WISHLIST_LOG: &str = "logs/wishlist.log";

/// The largest wishlist log read.
pub const MAX_WISHLIST_LOG: u64 = 256 << 20;

/// The longest wish URL a report carries (protocol §4.3).
const MAX_WISH_URL: usize = 2048;

/// What a report is asked to hold.
#[derive(Debug)]
pub struct Request {
    /// The repositories it is about; at least one.
    pub repositories: Vec<String>,
    /// Which list their holes go in; none without.
    pub repairs: Option<Repairs>,
    /// The directories to scan; no scan without.
    pub scan: Vec<PathBuf>,
    /// When the report is written, from the offline clock.
    pub created: Timestamp,
    /// Recovery (protocol §4.4, I14): the report's one repository's have
    /// list is written beside it, and its summary and kept roots go in the
    /// report.
    pub have: bool,
}

/// A report built, with what writing it takes off the imports log.
#[derive(Debug)]
pub struct Built {
    /// The report.
    pub report: Report,
    /// The imports log's entries it holds.
    pub taken: Vec<crate::imports::Entry>,
    /// Lines for stderr: what was left out.
    pub notes: Vec<String>,
    /// The `have.sha256` bytes, for a recovery.
    pub have: Option<Vec<u8>>,
}

/// Build the report `request` asks for, from the store at `store_dir`.
///
/// # Errors
/// Returns [`Error::Report`] for no repository, one without a snapshot, a
/// log that cannot be read, a scan that fails, or more holes than a report
/// carries.
pub fn build(store_dir: &Path, request: &Request) -> Result<Built, Error> {
    if request.repositories.is_empty() {
        return Err(Error::Report(
            "name the repositories the report is about".to_string(),
        ));
    }
    if request.have && request.repairs.is_some() {
        return Err(Error::Report(
            "a have list asks recovery, which carries every hole again: leave out --repairs"
                .to_string(),
        ));
    }
    let named: BTreeSet<&str> = request.repositories.iter().map(String::as_str).collect();
    let mut notes = Vec::new();
    let mut report = empty(request.created)?;
    let (holes, have) = {
        let store = ImportStore::open(store_dir)?;
        let holes = states(&store, &named, request.repairs, &mut report)?;
        pending(&store, &named, &mut report)?;
        let have = if request.have {
            Some(recovery(&store, &request.repositories, &mut report)?)
        } else {
            None
        };
        (holes, have)
    };
    if holes > 0 {
        notes.push(format!(
            "{holes} holes not in the report: choose a list with --repairs"
        ));
    }
    let taken: Vec<crate::imports::Entry> = crate::imports::read(store_dir)
        .map_err(Error::Report)?
        .into_iter()
        .filter(|entry| {
            entry
                .repositories
                .iter()
                .any(|id| named.contains(id.as_str()))
        })
        .collect();
    report.imports = taken
        .iter()
        .map(|entry| Import {
            bundle: entry.bundle.clone(),
            volume: entry.volume,
            result: entry.result,
            errors: entry.errors.clone(),
        })
        .collect();
    let filter = {
        let (site, _, _) = crate::site::open_site(store_dir)?;
        let filter = WishFilter::load(store_dir, &site).map_err(Error::Report)?;
        let hosts = hosts(&site, &named).map_err(Error::Report)?;
        report.wishlist = wishlist(store_dir, &filter, &hosts, &mut notes)?;
        filter
    };
    if !request.scan.is_empty() {
        let scanned =
            crate::scan::scan(store_dir, &filter, &request.scan).map_err(Error::Report)?;
        notes.extend(scanned.notes);
        if scanned.left_out > 0 {
            notes.push(format!(
                "left out {} scan entries: not public, not allowed or redacted",
                scanned.left_out
            ));
        }
        report.scan = scanned.scan;
    }
    report
        .validate()
        .map_err(|error| Error::Report(format!("the report: {error}")))?;
    Ok(Built {
        report,
        taken,
        notes,
        have,
    })
}

/// The have list of the report's one repository, and its recovery entry
/// (protocol §4.4).
fn recovery(
    store: &ImportStore,
    repositories: &[String],
    report: &mut Report,
) -> Result<Vec<u8>, Error> {
    let [repository] = repositories else {
        return Err(Error::Report(
            "a have list is for one repository: name only that one".to_string(),
        ));
    };
    let Some(agm_import::gc::HaveList { hashes, keep }) = store.have(repository)? else {
        return Err(Error::NoState(repository.clone()));
    };
    let count = hashes.len() as u64;
    let bytes = agm_core::have::Have { hashes }
        .to_bytes()
        .map_err(|error| Error::Report(format!("the have list: {error}")))?;
    report.recovery = Some(Recovery {
        repository: repository.clone(),
        have: HaveSummary {
            count,
            digest: Hash::of(&bytes),
        },
        keep,
    });
    Ok(bytes)
}

/// A report of this `agm` at `created`, with nothing in it yet.
fn empty(created: Timestamp) -> Result<Report, Error> {
    Ok(Report {
        created: created
            .round(jiff::Unit::Second)
            .map_err(|error| Error::Report(error.to_string()))?
            .to_string(),
        agm_version: env!("CARGO_PKG_VERSION").to_string(),
        formats: Formats {
            volume: vec![1],
            archive: vec![ArchiveName::Zip, ArchiveName::Tar],
            tree: vec![1],
            snapshot: vec![1],
        },
        repositories: BTreeMap::new(),
        recovery: None,
        imports: Vec::new(),
        pending: Vec::new(),
        held: Vec::new(),
        repair: Repair {
            alternatives: Vec::new(),
            retry: Vec::new(),
        },
        wishlist: Vec::new(),
        scan: Scan::default(),
    })
}

/// Build the report and write it to `file`, then take its imports off the
/// site's log.
///
/// # Errors
/// As [`build`], and [`Error::Report`] when the file or the log cannot be
/// written.
pub fn write(
    store_dir: &Path,
    file: &Path,
    have: Option<&Path>,
    request: &Request,
) -> Result<Built, Error> {
    let built = build(store_dir, request)?;
    if let (Some(path), Some(bytes)) = (have, &built.have) {
        agm_core::fsio::write_atomic(path, bytes)
            .map_err(|error| Error::Report(format!("{}: {error}", path.display())))?;
    }
    let text = built
        .report
        .to_cjson()
        .map_err(|error| Error::Report(format!("the report: {error}")))?;
    agm_core::fsio::write_atomic(file, text.as_bytes())
        .map_err(|error| Error::Report(format!("{}: {error}", file.display())))?;
    crate::imports::remove(store_dir, &built.taken).map_err(Error::Report)?;
    Ok(built)
}

/// Fill the named repositories' `seq` and root, held roots and holes;
/// return how many holes were left out, with no list chosen.
fn states(
    store: &ImportStore,
    named: &BTreeSet<&str>,
    repairs: Option<Repairs>,
    report: &mut Report,
) -> Result<usize, Error> {
    let mut left_out = 0;
    for repository in named {
        let Some(state) = store.state(repository)? else {
            return Err(Error::NoState((*repository).to_string()));
        };
        let Some(root) = state.root else {
            return Err(Error::Report(format!(
                "{repository} has no snapshot yet: a report names a seq and a root"
            )));
        };
        report.repositories.insert(
            (*repository).to_string(),
            Base {
                seq: state.seq,
                root,
            },
        );
        if state.live != Some(root) {
            report.held.push(Held {
                repository: (*repository).to_string(),
                reason: "repository-held".to_string(),
            });
        }
        match repairs {
            Some(Repairs::Retry) => report.repair.retry.extend(&state.missing),
            Some(Repairs::Alternatives) => report.repair.alternatives.extend(&state.missing),
            None => left_out += state.missing.len(),
        }
    }
    let holes = report.repair.retry.len() + report.repair.alternatives.len();
    if holes > MAX_REPAIR_HASHES {
        return Err(Error::Report(format!(
            "{holes} holes, more than the {MAX_REPAIR_HASHES} a report carries: \
             report on fewer repositories at a time"
        )));
    }
    Ok(left_out)
}

/// The staged volumes with a transition of a named repository.
fn pending(store: &ImportStore, named: &BTreeSet<&str>, report: &mut Report) -> Result<(), Error> {
    for volume in store.staged_volumes()? {
        if volume
            .transitions
            .iter()
            .any(|transition| named.contains(transition.repository.as_str()))
        {
            report.pending.push(Pending {
                bundle: volume.bundle,
                volume: volume.volume,
                reason: "waiting-for-base".to_string(),
            });
        }
    }
    Ok(())
}

/// The hosts the named repositories serve; a git repository's are those
/// of the site's git backend.
fn hosts(site: &agm_serve::SiteView, named: &BTreeSet<&str>) -> Result<BTreeSet<String>, String> {
    let mut hosts = BTreeSet::new();
    let mut git = false;
    for view in site.views() {
        if named.contains(view.root().repository.as_str()) {
            git |= view.root().kind == Kind::Git;
            hosts.extend(view.hosts().map_err(|error| error.to_string())?);
        }
    }
    if git {
        hosts.extend(site.hosts().map_err(|error| error.to_string())?);
    }
    Ok(hosts)
}

/// The wishlist log's misses on `hosts` that the filter still admits,
/// counted, most asked first, at most [`MAX_WISHLIST`].
fn wishlist(
    store_dir: &Path,
    filter: &WishFilter,
    hosts: &BTreeSet<String>,
    notes: &mut Vec<String>,
) -> Result<Vec<Wish>, Error> {
    let path = store_dir.join(WISHLIST_LOG);
    let bytes = match agm_core::fsio::read_bounded(&path, MAX_WISHLIST_LOG) {
        Ok(bytes) => bytes,
        Err(agm_core::fsio::BoundedError::Missing) => return Ok(Vec::new()),
        Err(error) => return Err(Error::Report(format!("{}: {error}", path.display()))),
    };
    let mut hits: BTreeMap<&str, u64> = BTreeMap::new();
    for url in bytes.split(|byte| *byte == b'\n') {
        let Ok(url) = std::str::from_utf8(url) else {
            continue;
        };
        let Some((host, rest)) = url
            .strip_prefix("https://")
            .and_then(|rest| rest.find('/').map(|at| rest.split_at(at)))
        else {
            continue;
        };
        if url.len() <= MAX_WISH_URL
            && url.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
            && !url.contains(['?', '#'])
            && hosts.contains(host)
            && filter.admits(host, rest)
        {
            *hits.entry(url).or_default() += 1;
        }
    }
    let mut wishes: Vec<Wish> = hits
        .into_iter()
        .map(|(url, hits)| Wish {
            url: url.to_string(),
            hits,
        })
        .collect();
    wishes.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.url.cmp(&b.url)));
    if wishes.len() > MAX_WISHLIST {
        notes.push(format!(
            "{} wishes left out, past the {MAX_WISHLIST} a report carries",
            wishes.len() - MAX_WISHLIST
        ));
        wishes.truncate(MAX_WISHLIST);
    }
    Ok(wishes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Misses are counted per URL, most asked first; one on a host the
    /// report is not about, one the filter refuses and one with a query
    /// are left out.
    #[test]
    fn the_wishlist_is_counted_and_filtered() {
        let dir = agm_testutil::TestDir::new("site-report-wishlist");
        std::fs::create_dir_all(dir.path().join("logs")).unwrap();
        let serde = "https://static.crates.io/crates/serde/1.0.0/download";
        let regex = "https://static.crates.io/crates/regex/1.0.0/download";
        std::fs::write(
            dir.path().join(WISHLIST_LOG),
            [
                regex,
                serde,
                serde,
                "https://static.crates.io/crates/secret/1.0.0/download",
                "https://files.pythonhosted.org/packages/a/b/numpy-1.0.tar.gz",
                "https://static.crates.io/crates/serde/1.0.0/download?x",
                "not a url",
            ]
            .join("\n"),
        )
        .unwrap();
        let filter = WishFilter::of(
            &[
                ("static.crates.io", Kind::Cargo),
                ("files.pythonhosted.org", Kind::Pypi),
            ],
            &[
                (Kind::Cargo, "serde"),
                (Kind::Cargo, "regex"),
                (Kind::Pypi, "numpy"),
            ],
            &[],
        );
        let hosts = BTreeSet::from(["static.crates.io".to_string()]);
        let mut notes = Vec::new();
        let wishes = wishlist(dir.path(), &filter, &hosts, &mut notes).unwrap();
        assert_eq!(
            wishes,
            vec![
                Wish {
                    url: serde.to_string(),
                    hits: 2
                },
                Wish {
                    url: regex.to_string(),
                    hits: 1
                },
            ]
        );
        assert_eq!(notes, Vec::<String>::new());
    }
}
