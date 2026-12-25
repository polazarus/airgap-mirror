//! Catch-up transitions from state lines (protocol §4.5, §5.1, I3).
//!
//! A site behind on some repositories sends one state line for each, on
//! paper (protocol §4.2.1). Each line names a snapshot of that
//! repository's shared history and binds it to the root by its check; the
//! answer is one transition per line, from that snapshot straight to the
//! latest. The lines are used for this one export and kept nowhere
//! (protocol §4.0): only the file the operator typed them into holds them.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::lines::StateLine;
use agm_core::volume::Base;

use crate::Error;
use crate::dir::{Online, ReleaseSnapshot};

/// The largest file of state lines read, in bytes.
pub const MAX_INPUT: u64 = 1 << 20;

/// The most state lines in one file: one per repository, so far more than
/// any configuration has.
pub const MAX_LINES: usize = 10_000;

/// Parse a file of typed state lines: one per line, blank lines and lines
/// starting with `#` skipped, case and Crockford look-alikes accepted
/// (protocol §4.2.1).
///
/// # Errors
/// Returns every malformed line, by number, and a file of more than
/// [`MAX_LINES`] lines or two lines of one repository.
pub fn parse(text: &str) -> Result<Vec<StateLine>, Error> {
    let mut lines = Vec::new();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if lines.len() + problems.len() == MAX_LINES {
            return Err(Error::Export(format!(
                "more than {MAX_LINES} state lines; a site sends one per repository"
            )));
        }
        match StateLine::parse(line) {
            Ok(parsed) if !seen.insert(parsed.repository.clone()) => problems.push(format!(
                "line {}: a second line for {}",
                number + 1,
                parsed.repository
            )),
            Ok(parsed) => lines.push(parsed),
            Err(error) => problems.push(format!("line {}: {error}", number + 1)),
        }
    }
    if !problems.is_empty() {
        return Err(Error::Export(problems.join("\n")));
    }
    if lines.is_empty() {
        return Err(Error::Export("no state line in the input".to_string()));
    }
    Ok(lines)
}

/// One catch-up to export: the repository, the snapshot the site is at,
/// and the latest one.
pub(crate) struct CatchUp {
    /// The repository id.
    pub repository: String,
    /// The snapshot the site reported.
    pub base: Base,
    /// The latest snapshot, the transition's result.
    pub latest: ReleaseSnapshot,
}

/// Resolve each line against its repository's history (protocol §4.5):
/// the repository must be configured, its snapshot `#seq` must still be in
/// the history and the check must match its root. A line already at the
/// latest snapshot needs nothing and is left out.
///
/// # Errors
/// Returns every refused line, each with what to do, or an error reading
/// a history.
pub(crate) fn resolve(
    online: &Online,
    lines: &[StateLine],
    current: &BTreeMap<String, ReleaseSnapshot>,
) -> Result<Vec<CatchUp>, Error> {
    let mut catch_ups = Vec::new();
    let mut problems = Vec::new();
    for line in lines {
        let id = &line.repository;
        let refuse = |what: &str| format!("{id} {}-{}: {what}", line.seq, line.check);
        if !online.config.repositories.contains_key(id) {
            problems.push(refuse("no such repository in the configuration"));
            continue;
        }
        let (Some(history), Some(latest)) = (online.store.snapshots(id)?, current.get(id)) else {
            problems.push(refuse("the repository has no snapshot yet"));
            continue;
        };
        let Some(snapshot) = history.snapshots.iter().find(|entry| entry.seq == line.seq) else {
            let oldest = history.snapshots.first().map_or(0, |entry| entry.seq);
            problems.push(refuse(if line.seq < oldest {
                "older than the history: send a have list for this repository \
                 (protocol §4.4), or bring the site a seed"
            } else {
                "no such snapshot: re-check the paper"
            }));
            continue;
        };
        if !line.verify(snapshot.root) {
            problems.push(refuse("the check does not match: re-check the paper"));
            continue;
        }
        if snapshot.seq < latest.seq {
            catch_ups.push(CatchUp {
                repository: id.clone(),
                base: Base {
                    seq: snapshot.seq,
                    root: snapshot.root,
                },
                latest: *latest,
            });
        }
    }
    if !problems.is_empty() {
        return Err(Error::Export(problems.join("\n")));
    }
    Ok(catch_ups)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blank and `#` lines are skipped, case and look-alikes accepted;
    /// every bad line is named, and so is a repository twice.
    #[test]
    fn a_file_of_lines_parses_and_names_its_bad_lines() {
        let lines = parse("# site lab\n\nCRATES 41-qk\n  pypi 3-0I\n").unwrap();
        let read: Vec<(&str, u64, &str)> = lines
            .iter()
            .map(|line| (line.repository.as_str(), line.seq, line.check.as_str()))
            .collect();
        assert_eq!(read, vec![("crates", 41, "QK"), ("pypi", 3, "01")]);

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
}
