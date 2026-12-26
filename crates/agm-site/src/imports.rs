//! The site's log of imported volumes, kept for the next report (protocol
//! §4.3 `imports`, I8).
//!
//! `agm import` appends one line per volume whose manifest it read, in
//! `<store>/logs/imports.log`:
//!
//! ```text
//! <bundle> <volume> <result> <codes> <repositories>
//! ```
//!
//! `result` is `applied`, `pending` or `rejected`; `codes` the §6.5 error
//! codes, comma-separated, or `-`; `repositories` those the volume's
//! transitions name, comma-separated, or `-`. `agm status --report` takes
//! the lines about its repositories and removes them from the log.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use agm_core::report::{ImportResult, MAX_IMPORT_ERRORS, is_error_code};
use agm_core::volume::Volume;

/// The log, below the store.
pub const LOG: &str = "logs/imports.log";

/// The largest log read.
pub const MAX_LOG: u64 = 64 << 20;

/// One imported volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The bundle id.
    pub bundle: String,
    /// The volume number.
    pub volume: u32,
    /// What happened to it.
    pub result: ImportResult,
    /// Its §6.5 error codes, sorted and each once.
    pub errors: Vec<String>,
    /// The repositories its transitions name, sorted and each once.
    pub repositories: Vec<String>,
}

impl Entry {
    /// The entry for `volume`, imported with `outcome`.
    #[must_use]
    pub fn of(volume: &Volume, outcome: &Result<crate::import::Report, String>) -> Self {
        let mut errors = BTreeSet::new();
        let result = match outcome {
            Ok(report) => {
                for note in &report.notes {
                    errors.extend(codes(note));
                }
                if report.failed {
                    ImportResult::Rejected
                } else if report.applied == 0 && report.waiting > 0 {
                    errors.insert("waiting-for-base".to_string());
                    ImportResult::Pending
                } else {
                    ImportResult::Applied
                }
            }
            Err(error) => {
                errors.extend(codes(error));
                ImportResult::Rejected
            }
        };
        Self {
            bundle: volume.bundle.clone(),
            volume: volume.volume,
            result,
            errors: errors.into_iter().take(MAX_IMPORT_ERRORS).collect(),
            repositories: volume
                .transitions
                .iter()
                .map(|transition| transition.repository.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        }
    }

    /// The entry's line.
    #[must_use]
    pub fn line(&self) -> String {
        let list = |items: &[String]| {
            if items.is_empty() {
                "-".to_string()
            } else {
                items.join(",")
            }
        };
        format!(
            "{} {} {} {} {}",
            self.bundle,
            self.volume,
            self.result.as_str(),
            list(&self.errors),
            list(&self.repositories)
        )
    }

    /// Parse a line.
    ///
    /// # Errors
    /// Returns what is wrong with it.
    pub fn parse(line: &str) -> Result<Self, String> {
        let fields: Vec<&str> = line.split(' ').collect();
        let [bundle, volume, result, errors, repositories] = fields[..] else {
            return Err("not five fields".to_string());
        };
        let list = |text: &str| -> Vec<String> {
            if text == "-" {
                Vec::new()
            } else {
                text.split(',').map(str::to_string).collect()
            }
        };
        let entry = Self {
            bundle: bundle.to_string(),
            volume: volume
                .parse()
                .ok()
                .filter(|volume| *volume > 0)
                .ok_or_else(|| format!("volume {volume:?}"))?,
            result: ImportResult::parse(result).ok_or_else(|| format!("result {result:?}"))?,
            errors: list(errors),
            repositories: list(repositories),
        };
        if !agm_core::volume::is_bundle_id(&entry.bundle) {
            return Err(format!("bundle {bundle:?}"));
        }
        if entry.errors.len() > MAX_IMPORT_ERRORS
            || entry.errors.iter().any(|code| !is_error_code(code))
        {
            return Err(format!("errors {errors:?}"));
        }
        if entry
            .repositories
            .iter()
            .any(|id| !agm_core::root::is_repository_id(id))
        {
            return Err(format!("repositories {repositories:?}"));
        }
        Ok(entry)
    }
}

/// The §6.5 codes a message names: each `<code>:` it holds.
fn codes(message: &str) -> Vec<String> {
    message
        .split([' ', '\n'])
        .filter_map(|word| word.strip_suffix(':'))
        .filter(|word| is_error_code(word))
        .map(str::to_string)
        .collect()
}

/// The log's path for the store at `store_dir`.
fn path(store_dir: &Path) -> PathBuf {
    store_dir.join(LOG)
}

/// Append `entry` to the log.
///
/// # Errors
/// Returns the message for stderr when the log cannot be written.
pub fn append(store_dir: &Path, entry: &Entry) -> Result<(), String> {
    let path = path(store_dir);
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(file, "{}", entry.line())?;
        file.sync_all()
    };
    write().map_err(|error| format!("recording the import in {}: {error}", path.display()))
}

/// Every entry of the log, oldest first; none when there is no log.
///
/// # Errors
/// Returns the message for stderr when the log cannot be read, is larger
/// than [`MAX_LOG`], or holds a line that does not parse.
pub fn read(store_dir: &Path) -> Result<Vec<Entry>, String> {
    let path = path(store_dir);
    let bytes = match agm_core::fsio::read_bounded(&path, MAX_LOG) {
        Ok(bytes) => bytes,
        Err(agm_core::fsio::BoundedError::Missing) => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let text = String::from_utf8(bytes).map_err(|_| format!("{}: not UTF-8", path.display()))?;
    text.lines()
        .enumerate()
        .map(|(at, line)| {
            Entry::parse(line).map_err(|why| format!("{} line {}: {why}", path.display(), at + 1))
        })
        .collect()
}

/// Rewrite the log without the entries `reported` holds.
///
/// # Errors
/// Returns the message for stderr when the log cannot be rewritten.
pub fn remove(store_dir: &Path, reported: &[Entry]) -> Result<(), String> {
    if reported.is_empty() {
        return Ok(());
    }
    let kept: String = read(store_dir)?
        .into_iter()
        .filter(|entry| !reported.contains(entry))
        .map(|entry| entry.line() + "\n")
        .collect();
    let path = path(store_dir);
    agm_core::fsio::write_atomic(&path, kept.as_bytes())
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line format, as protocol §4.3's note on the site's log gives it.
    #[test]
    fn a_line_round_trips() {
        let line =
            "20261205T1010Z-3f2a9c1e 2 rejected payload-missing,seq-mismatch crates,git-rust";
        let entry = Entry::parse(line).unwrap();
        assert_eq!(
            entry,
            Entry {
                bundle: "20261205T1010Z-3f2a9c1e".into(),
                volume: 2,
                result: ImportResult::Rejected,
                errors: vec!["payload-missing".into(), "seq-mismatch".into()],
                repositories: vec!["crates".into(), "git-rust".into()],
            }
        );
        assert_eq!(entry.line(), line);
        let quiet = "20261205T1010Z-3f2a9c1e 1 applied - -";
        assert_eq!(Entry::parse(quiet).unwrap().line(), quiet);
        for bad in [
            "20261205T1010Z-3f2a9c1e 0 applied - -",
            "20261205T1010Z-3f2a9c1e 1 done - -",
            "20261205T1010Z-3f2a9c1e 1 rejected oops -",
            "20261205T1010Z-3f2a9c1e 1 applied -",
            "bundle 1 applied - -",
        ] {
            assert!(Entry::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn codes_are_taken_from_messages() {
        assert_eq!(
            codes("crates 4 7KQ2M9XA: payload-missing: 3 files\nbad-signature: x"),
            vec!["payload-missing", "bad-signature"]
        );
        assert_eq!(codes("not-a-code: x"), Vec::<String>::new());
    }

    #[test]
    fn reported_entries_leave_the_log() {
        let dir = agm_testutil::TestDir::new("site-imports");
        let one = Entry::parse("20261205T1010Z-3f2a9c1e 1 applied - crates").unwrap();
        let two = Entry::parse("20261205T1010Z-3f2a9c1e 2 applied - apt").unwrap();
        assert_eq!(read(dir.path()).unwrap(), Vec::new());
        append(dir.path(), &one).unwrap();
        append(dir.path(), &two).unwrap();
        assert_eq!(read(dir.path()).unwrap(), vec![one.clone(), two.clone()]);
        remove(dir.path(), &[one]).unwrap();
        assert_eq!(read(dir.path()).unwrap(), vec![two]);
    }
}
