//! Catch-up transitions from state and repair lines (protocol §4.5, §5.1,
//! I3, I5).
//!
//! A site behind on some repositories sends one state line for each, on
//! paper (protocol §4.2.1). Each line names a snapshot of that
//! repository's shared history and binds it to the root by its check; the
//! answer is one transition per line, from that snapshot straight to the
//! latest. Repair lines beside them name files of transitions in the
//! history by index (protocol §4.2.2): a retry carries those files again,
//! in that repository's catch-up, or for a site already at the latest
//! snapshot in a carry at it, which only a site at that snapshot takes
//! (protocol §5.3). A report (protocol §4.3, I10) says the same with full
//! roots and blob hashes: each repository it names is a state line, and
//! each hash it asks to retry is carried again once a kept root of that
//! repository's state reaches it. The input is used for this one export
//! and kept nowhere (protocol §4.0): only the file it came in holds it.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::lines::{RepairLine, Request, StateLine};
use agm_core::report::{ArchiveName, Formats, Recovery, Report};
use agm_core::store::Hash;
use agm_core::volume::{Base, File};

use crate::Error;
use crate::dir::{Online, ReleaseSnapshot};

/// The largest input read, in bytes: a report at its bounds (protocol
/// §4.3: 10,000 wishes of 2 KiB, 50,000 scan entries, 10,000 hashes).
pub const MAX_INPUT: u64 = 64 << 20;

/// The most state lines in one file: one per repository, so far more than
/// any configuration has.
pub const MAX_LINES: usize = 10_000;

/// Retrying more files than this in one run is flagged (protocol §4.5).
pub const MANY_FILES: usize = 100;

/// Extensions of files a scanner rarely removes: text and metadata. A
/// retry of one is flagged, since naming files that were not removed is
/// how repairs would leak (protocol §4.5).
const RARELY_FLAGGED: &[&str] = &[
    "asc", "gpg", "html", "json", "md", "metadata", "sha256", "sig", "toml", "txt", "xml", "yaml",
    "yml",
];

/// What a site sent: its state lines and its repair lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    /// One state line per repository it is behind on, or wants a repair
    /// for.
    pub states: Vec<StateLine>,
    /// Its repair lines.
    pub repairs: Vec<RepairLine>,
    /// Its report, when it sent one instead.
    pub report: Option<Reported>,
    /// The `have.sha256` that came with a report's recovery (protocol
    /// §4.4), as read.
    pub have: Option<Vec<u8>>,
}

/// What a report asks of a catch-up (protocol §4.5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reported {
    /// Each repository's snapshot, by full root.
    pub repositories: BTreeMap<String, Base>,
    /// The blobs to carry again.
    pub retry: Vec<Hash>,
    /// The blobs to find alternatives for.
    pub alternatives: Vec<Hash>,
    /// The repository it asks recovery for, with a have list (I14).
    pub recovery: Option<Recovery>,
    /// Its wishlist, which `agm answer` takes into the run (I15).
    pub wishlist: Vec<agm_core::report::Wish>,
    /// Its scan, likewise.
    pub scan: agm_core::report::Scan,
}

/// Parse a file of typed lines: a state line or a repair line (which ends
/// in ` /` and its check) on each line, blank lines and lines starting
/// with `#` skipped, case and Crockford look-alikes accepted (protocol
/// §4.2).
///
/// # Errors
/// Returns every malformed line, by number; a file of more than
/// [`MAX_LINES`] lines, two state lines of one repository, repair lines
/// past what paper carries, or no state line.
pub fn parse(text: &str) -> Result<Input, Error> {
    if text.trim_start().starts_with('{') {
        return parse_report(text);
    }
    let mut input = Input::default();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if input.states.len() + input.repairs.len() + problems.len() == MAX_LINES {
            return Err(Error::Export(format!("more than {MAX_LINES} lines")));
        }
        let number = number + 1;
        if line.contains('/') {
            match RepairLine::parse(line) {
                Ok(parsed) => input.repairs.push(parsed),
                Err(error) => problems.push(format!("line {number}: {error}")),
            }
            continue;
        }
        match StateLine::parse(line) {
            Ok(parsed) if !seen.insert(parsed.repository.clone()) => problems.push(format!(
                "line {number}: a second line for {}",
                parsed.repository
            )),
            Ok(parsed) => input.states.push(parsed),
            Err(error) => problems.push(format!("line {number}: {error}")),
        }
    }
    if agm_core::lines::check_limits(&input.repairs).is_err() {
        problems.push(format!(
            "more than {} repair lines or {} files: send them in a report",
            agm_core::lines::MAX_LINES,
            agm_core::lines::MAX_INDICES
        ));
    }
    if !problems.is_empty() {
        return Err(Error::Export(problems.join("\n")));
    }
    if input.states.is_empty() {
        return Err(Error::Export("no state line in the input".to_string()));
    }
    Ok(input)
}

/// Parse a report strictly (protocol §4.3), refusing one whose formats
/// do not include what this side writes: format 1 volumes, trees and
/// snapshots in ZIP archives.
///
/// # Errors
/// Returns what does not parse or which format is missing.
fn parse_report(text: &str) -> Result<Input, Error> {
    let report =
        Report::from_cjson(text).map_err(|error| Error::Export(format!("the report: {error}")))?;
    formats_written(&report.formats).map_err(Error::Export)?;
    if report.repositories.is_empty() {
        return Err(Error::Export("the report names no repository".to_string()));
    }
    if report.recovery.is_some()
        && !(report.repair.retry.is_empty() && report.repair.alternatives.is_empty())
    {
        return Err(Error::Export(
            "the report asks recovery and repairs: a recovery carries every hole again, \
             so it comes alone"
                .to_string(),
        ));
    }
    Ok(Input {
        report: Some(Reported {
            repositories: report.repositories,
            retry: report.repair.retry,
            alternatives: report.repair.alternatives,
            recovery: report.recovery,
            wishlist: report.wishlist,
            scan: report.scan,
        }),
        ..Input::default()
    })
}

/// The input of several files (I14, I15): each a file of state and repair
/// lines, a report, or a `have.sha256`, told apart by its first bytes. At
/// most one report and one have list, which goes with the report's
/// recovery and nothing else.
///
/// # Errors
/// As [`parse`], and for a second report or have list, a file that is not
/// UTF-8 text, or a have list without a recovery to go with.
pub fn parse_files(files: &[(String, Vec<u8>)]) -> Result<Input, Error> {
    let mut input = Input::default();
    for (name, bytes) in files {
        if bytes.starts_with(agm_core::have::MAGIC) {
            if input.have.replace(bytes.clone()).is_some() {
                return Err(Error::Export(format!("{name}: a second have list")));
            }
            continue;
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|_| Error::Export(format!("{name}: neither text nor a have list")))?;
        let parsed = parse(text).map_err(|error| Error::Export(format!("{name}: {error}")))?;
        if parsed.report.is_some() && input.report.is_some() {
            return Err(Error::Export(format!("{name}: a second report")));
        }
        input.states.extend(parsed.states);
        input.repairs.extend(parsed.repairs);
        input.report = input.report.or(parsed.report);
    }
    let recovery = input
        .report
        .as_ref()
        .and_then(|report| report.recovery.as_ref());
    match (recovery, &input.have) {
        (Some(recovery), None) => Err(Error::Export(format!(
            "the report asks recovery of {} without its have list",
            recovery.repository
        ))),
        (None, Some(_)) => Err(Error::Export(
            "a have list without a report that asks recovery".to_string(),
        )),
        _ => Ok(input),
    }
}

/// Whether a site that reads `formats` reads what an export writes.
fn formats_written(formats: &Formats) -> Result<(), String> {
    let mut missing = Vec::new();
    for (name, versions) in [
        ("volume", &formats.volume),
        ("tree", &formats.tree),
        ("snapshot", &formats.snapshot),
    ] {
        if !versions.contains(&1) {
            missing.push(format!("{name} format 1"));
        }
    }
    if !formats.archive.contains(&ArchiveName::Zip) {
        missing.push("zip archives".to_string());
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the site does not read {}, which an export writes: update its agm first",
            missing.join(", ")
        ))
    }
}

/// One catch-up to export: the repository, the snapshot the site is at,
/// the latest one, and the files to carry again. A site already at the
/// latest snapshot gets a carry at it, with only the retried files.
pub(crate) struct CatchUp {
    /// The repository id.
    pub repository: String,
    /// The snapshot the site reported.
    pub base: Base,
    /// The latest snapshot, the transition's result.
    pub latest: ReleaseSnapshot,
    /// The files its repair lines ask to retry, by path.
    pub retry: Vec<File>,
    /// For a recovery (I14), the blobs the site holds: the transition
    /// goes from nothing and carries what they lack.
    pub have: Option<BTreeSet<Hash>>,
}

/// Resolve each line against its repository's history (protocol §4.5):
/// a state line's repository must be configured, its snapshot `#seq` must
/// still be in the history and the check must match its root; a repair
/// line must come with its repository's state line, name a transition of
/// the history the site has applied, by `seq` and `tid`, and indices
/// inside its `files`, and ask for a retry. A repository already at the
/// latest snapshot with nothing to retry needs nothing and is left out.
///
/// # Errors
/// Returns every refused line, each with what to do; more files to retry
/// than `[feedback] max_repair`; or an error reading a history.
pub(crate) fn resolve(
    online: &Online,
    input: &Input,
    current: &BTreeMap<String, ReleaseSnapshot>,
) -> Result<Vec<CatchUp>, Error> {
    resolve_all(online, input, current).map(|resolved| resolved.catch_ups)
}

/// What an input resolves to: its catch-ups, and the blobs it asks
/// alternatives for, by repository (I13).
pub(crate) struct Resolved {
    /// The catch-ups to export.
    pub catch_ups: Vec<CatchUp>,
    /// The blobs each cargo or `PyPI` repository is to do without for
    /// this run.
    pub alternatives: BTreeMap<String, BTreeSet<Hash>>,
}

/// The blobs `input` asks alternatives for, by repository (protocol §4.5,
/// I13): each named file resolved as a retry's is, on a cargo or `PyPI`
/// repository only. The answer's sync does without them for its one run
/// (`Asked::unavailable`).
///
/// # Errors
/// As [`resolve`].
pub fn alternatives(
    online: &Online,
    input: &Input,
) -> Result<BTreeMap<String, BTreeSet<Hash>>, Error> {
    let current = crate::release::latest_snapshots(online)?;
    resolve_all(online, input, &current).map(|resolved| resolved.alternatives)
}

/// Whether alternatives can be found in `id`: a cargo or `PyPI`
/// repository, whose selection closes over dependencies; or why not.
fn alternatives_served(online: &Online, id: &str) -> Result<(), String> {
    match online.config.repositories.get(id) {
        Some(repository) if repository.cargo().is_some() || repository.pypi().is_some() => Ok(()),
        _ => Err(format!(
            "{id}: alternatives are found for cargo and PyPI repositories only, whose \
             selection closes over dependencies; ask for a retry (R)"
        )),
    }
}

/// [`resolve`], with the alternatives.
pub(crate) fn resolve_all(
    online: &Online,
    input: &Input,
    current: &BTreeMap<String, ReleaseSnapshot>,
) -> Result<Resolved, Error> {
    let mut problems = Vec::new();
    let mut bases = BTreeMap::new();
    for line in &input.states {
        match base_of(online, line, current)? {
            Ok(base) => {
                bases.insert(line.repository.clone(), base);
            }
            Err(problem) => problems.push(problem),
        }
    }
    let reported = input.report.as_ref();
    let mut recovered = recovered(online, input, current, &mut bases, &mut problems)?;
    for (id, base) in reported.iter().flat_map(|report| &report.repositories) {
        if recovered.contains_key(id) {
            continue;
        }
        match base_by_root(online, id, *base, current)? {
            Ok(base) => {
                bases.insert(id.clone(), base);
            }
            Err(problem) => problems.push(problem),
        }
    }
    problems.extend(over_cap(online, input));
    let mut retries: BTreeMap<String, BTreeMap<String, File>> = BTreeMap::new();
    let mut alternatives: BTreeMap<String, BTreeSet<Hash>> = BTreeMap::new();
    for line in &input.repairs {
        match retried(online, line, bases.get(&line.repository))? {
            Ok(files) if line.request == Request::Alternatives => alternatives
                .entry(line.repository.clone())
                .or_default()
                .extend(files.iter().map(|file| file.sha256)),
            Ok(files) => retries
                .entry(line.repository.clone())
                .or_default()
                .extend(files.into_iter().map(|file| (file.path.clone(), file))),
            Err(problem) => problems.push(problem),
        }
    }
    if let Some(report) = reported {
        match reported_retries(online, &report.alternatives, &bases)? {
            Ok(found) => {
                for (id, files) in found {
                    match alternatives_served(online, &id) {
                        Ok(()) => alternatives
                            .entry(id)
                            .or_default()
                            .extend(files.iter().map(|file| file.sha256)),
                        Err(problem) => problems.push(problem),
                    }
                }
            }
            Err(problem) => problems.push(problem),
        }
        match reported_retries(online, &report.retry, &bases)? {
            Ok(found) => {
                for (id, files) in found {
                    retries
                        .entry(id)
                        .or_default()
                        .extend(files.into_iter().map(|file| (file.path.clone(), file)));
                }
            }
            Err(problem) => problems.push(problem),
        }
    }
    if !problems.is_empty() {
        return Err(Error::Export(problems.join("\n")));
    }
    let mut catch_ups = Vec::new();
    for (repository, (base, latest)) in bases {
        let retry: Vec<File> = retries
            .remove(&repository)
            .map_or_else(Vec::new, |files| files.into_values().collect());
        let have = recovered.remove(&repository);
        if base.seq < latest.seq || !retry.is_empty() || have.is_some() {
            catch_ups.push(CatchUp {
                repository,
                base,
                latest,
                retry,
                have,
            });
        }
    }
    Ok(Resolved {
        catch_ups,
        alternatives,
    })
}

/// What the operator should look at before the answer leaves (protocol
/// §4.5): many files retried, and retries of files a scanner rarely
/// removes.
///
/// # Errors
/// As [`resolve`].
pub fn warnings(online: &Online, input: &Input) -> Result<Vec<String>, Error> {
    let current = crate::release::latest_snapshots(online)?;
    let catch_ups = resolve(online, input, &current)?;
    let mut warnings = Vec::new();
    let total: usize = catch_ups.iter().map(|catch_up| catch_up.retry.len()).sum();
    if total > MANY_FILES {
        warnings.push(format!(
            "the repair lines retry {total} files, more than {MANY_FILES}: check that \
             a scanner really removed them all"
        ));
    }
    for catch_up in &catch_ups {
        for file in &catch_up.retry {
            let extension = file.path.rsplit_once('.').map(|(_, extension)| extension);
            if extension.is_some_and(|extension| RARELY_FLAGGED.contains(&extension)) {
                warnings.push(format!(
                    "{}: a retry of {}, a file scanners rarely remove",
                    catch_up.repository, file.path
                ));
            }
        }
    }
    Ok(warnings)
}

/// The snapshot a state line names and the latest one, or why the line is
/// refused.
fn base_of(
    online: &Online,
    line: &StateLine,
    current: &BTreeMap<String, ReleaseSnapshot>,
) -> Result<Result<(Base, ReleaseSnapshot), String>, Error> {
    let id = &line.repository;
    let refuse = |what: &str| Ok(Err(format!("{id} {}-{}: {what}", line.seq, line.check)));
    if !online.config.repositories.contains_key(id) {
        return refuse("no such repository in the configuration");
    }
    let (Some(history), Some(latest)) = (online.store.snapshots(id)?, current.get(id)) else {
        return refuse("the repository has no snapshot yet");
    };
    let Some(snapshot) = history.snapshots.iter().find(|entry| entry.seq == line.seq) else {
        let oldest = history.snapshots.first().map_or(0, |entry| entry.seq);
        return refuse(if line.seq < oldest {
            "older than the history: send a have list for this repository \
             (protocol §4.4), or bring the site a seed"
        } else {
            "no such snapshot: re-check the paper"
        });
    };
    if !line.verify(snapshot.root) {
        return refuse("the check does not match: re-check the paper");
    }
    Ok(Ok((
        Base {
            seq: snapshot.seq,
            root: snapshot.root,
        },
        *latest,
    )))
}

/// The snapshot a report names by full root and the latest one, or why
/// it is refused.
/// Why `input` asks for more files than `[feedback] max_repair`, if it
/// does: retries and alternatives, by line or by report.
fn over_cap(online: &Online, input: &Input) -> Option<String> {
    let asked: u64 = input
        .repairs
        .iter()
        .map(RepairLine::index_count)
        .sum::<u64>()
        + input.report.as_ref().map_or(0, |report| {
            (report.retry.len() + report.alternatives.len()) as u64
        });
    (asked > online.config.max_repair).then(|| {
        format!(
            "the repair lines ask for {asked} files, more than feedback.max_repair ({})",
            online.config.max_repair
        )
    })
}

/// The recovery of `input`, checked (protocol §4.5, I14): the blobs the
/// site holds, by repository, with its reported snapshot as its base, or a
/// problem.
fn recovered(
    online: &Online,
    input: &Input,
    current: &BTreeMap<String, ReleaseSnapshot>,
    bases: &mut BTreeMap<String, (Base, ReleaseSnapshot)>,
    problems: &mut Vec<String>,
) -> Result<BTreeMap<String, BTreeSet<Hash>>, Error> {
    let mut recovered = BTreeMap::new();
    let report = input.report.as_ref();
    let (Some(recovery), Some(have)) = (report.and_then(|r| r.recovery.as_ref()), &input.have)
    else {
        return Ok(recovered);
    };
    let id = &recovery.repository;
    let Some(latest) = current.get(id) else {
        problems.push(format!("{id}: no snapshot to recover to"));
        return Ok(recovered);
    };
    match crate::recovery::check(online, recovery, have)? {
        Ok(held) => {
            let base = report
                .and_then(|report| report.repositories.get(id))
                .copied()
                .ok_or_else(|| Error::Export(format!("{id}: not in the report")))?;
            bases.insert(id.clone(), (base, *latest));
            recovered.insert(id.clone(), held);
        }
        Err(problem) => problems.push(problem),
    }
    Ok(recovered)
}

fn base_by_root(
    online: &Online,
    id: &str,
    base: Base,
    current: &BTreeMap<String, ReleaseSnapshot>,
) -> Result<Result<(Base, ReleaseSnapshot), String>, Error> {
    let refuse = |what: &str| Ok(Err(format!("{id} {}: {what}", base.seq)));
    if !online.config.repositories.contains_key(id) {
        return refuse("no such repository in the configuration");
    }
    let (Some(history), Some(latest)) = (online.store.snapshots(id)?, current.get(id)) else {
        return refuse("the repository has no snapshot yet");
    };
    match history.snapshots.iter().find(|entry| entry.seq == base.seq) {
        Some(snapshot) if snapshot.root == base.root => Ok(Ok((base, *latest))),
        Some(_) => refuse("the root is not this snapshot's: not this repository's history"),
        None if history
            .snapshots
            .first()
            .is_some_and(|oldest| base.seq < oldest.seq) =>
        {
            refuse(
                "older than the history: send a have list for this repository \
             (protocol §4.4), or bring the site a seed",
            )
        }
        None => refuse("no such snapshot in the history"),
    }
}

/// The files a report asks to retry, by repository: each hash is found
/// among the files of the kept roots of a reported repository's state,
/// those its producing transition kept, or its root alone (protocol §4.5).
/// A hash no kept root reaches is refused.
fn reported_retries(
    online: &Online,
    retry: &[Hash],
    bases: &BTreeMap<String, (Base, ReleaseSnapshot)>,
) -> Result<Result<BTreeMap<String, Vec<File>>, String>, Error> {
    let mut wanted: BTreeSet<Hash> = retry.iter().copied().collect();
    let mut found: BTreeMap<String, Vec<File>> = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(Ok(found));
    }
    let source = online.store.reader()?;
    for (id, (base, _)) in bases {
        let mut keep: Vec<Hash> = online
            .store
            .transition_heads(id)?
            .into_iter()
            .filter(|record| record.result == *base)
            .flat_map(|record| record.keep)
            .collect();
        keep.push(base.root);
        let files = agm_export::carried_files(&source, &keep, &[None], &BTreeSet::new())
            .map_err(|error| Error::Export(format!("{id}: reading its snapshots: {error}")))?;
        for file in files {
            if wanted.remove(&file.sha256) {
                found.entry(id.clone()).or_default().push(file);
            }
        }
        if wanted.is_empty() {
            break;
        }
    }
    if wanted.is_empty() {
        Ok(Ok(found))
    } else {
        let named: Vec<String> = wanted.iter().take(5).map(Hash::to_hex).collect();
        Ok(Err(format!(
            "{} repair hashes are reached by no kept root of the reported repositories, \
             such as {}: refused",
            wanted.len(),
            named.join(", ")
        )))
    }
}

/// The files a repair line asks to retry, or why it is refused. `state`
/// is its repository's resolved state line, if the input has one.
fn retried(
    online: &Online,
    line: &RepairLine,
    state: Option<&(Base, ReleaseSnapshot)>,
) -> Result<Result<Vec<File>, String>, Error> {
    let id = &line.repository;
    let refuse = |what: &str| Ok(Err(format!("{id} {} {}: {what}", line.seq, line.tid)));
    if line.request == Request::Alternatives
        && let Err(problem) = alternatives_served(online, id)
    {
        return refuse(&problem);
    }
    let Some((base, _)) = state else {
        return refuse("send the repository's state line with its repair lines");
    };
    if line.seq > base.seq {
        return refuse("the site's state line is older than this transition: re-check the paper");
    }
    let tid = agm_core::crockford::canonical(&line.tid);
    let named = online
        .store
        .transition_heads(id)?
        .into_iter()
        .any(|record| record.tid == tid && record.result.seq == line.seq);
    if !named {
        return refuse(
            "no such transition in the history (a catch-up is kept only with \
             keep_catchups): send the repair in a report",
        );
    }
    let mut files = Vec::new();
    for range in &line.indices {
        for index in range.first..=range.last {
            match online.store.transition_file(id, &tid, index)? {
                Some(file) => files.push(file),
                None => return refuse(&format!("file {index} is not in the transition")),
            }
        }
    }
    Ok(Ok(files))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blank and `#` lines are skipped, case and look-alikes accepted;
    /// every bad line is named, and so is a repository twice.
    #[test]
    fn a_file_of_lines_parses_and_names_its_bad_lines() {
        let input = parse("# site lab\n\nCRATES 41-qk\n  pypi 3-0I\n").unwrap();
        let read: Vec<(&str, u64, &str)> = input
            .states
            .iter()
            .map(|line| (line.repository.as_str(), line.seq, line.check.as_str()))
            .collect();
        assert_eq!(read, vec![("crates", 41, "QK"), ("pypi", 3, "01")]);
        assert_eq!(input.repairs, Vec::new());

        let error = parse("crates 41-QK\ncrates 42-QK\nnot a line\n")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("line 2: a second line for crates") && error.contains("line 3: "),
            "{error}"
        );
        assert!(parse("# nothing\n").is_err());
        assert!(parse(&"a 1-00\n".repeat(MAX_LINES + 1)).is_err());
    }

    /// A report's formats must include what an export writes.
    #[test]
    fn a_report_must_read_what_an_export_writes() {
        let formats = |volume: u16, archive: ArchiveName| Formats {
            volume: vec![volume],
            archive: vec![archive],
            tree: vec![1],
            snapshot: vec![1],
        };
        assert!(formats_written(&formats(1, ArchiveName::Zip)).is_ok());
        let error = formats_written(&formats(2, ArchiveName::Tar)).unwrap_err();
        assert!(error.contains("volume format 1, zip archives"), "{error}");
    }

    /// A repair line is told from a state line by its ` /` check, and a
    /// bad check is refused.
    #[test]
    fn repair_lines_parse_beside_state_lines() {
        let line = RepairLine::new(
            "crates",
            42,
            "7KQ2M9XA",
            Request::Retry,
            vec![agm_core::lines::IndexRange::single(118)],
        )
        .render()
        .unwrap();
        let input = parse(&format!("crates 42-QK\n{}\n", line.to_lowercase())).unwrap();
        assert_eq!(input.repairs.len(), 1);
        assert_eq!(input.repairs[0].seq, 42);
        let broken = format!("{}0", &line[..line.len() - 1]);
        assert!(parse(&format!("crates 42-QK\n{broken}\n")).is_err());
    }
}
