//! Paper lines: repository state and repair requests (protocol §4.2).
//!
//! Both formats are typed by hand or copied onto paper, so they are short
//! and carry a check of two Crockford base32 characters. Input is
//! case-insensitive and accepts the Crockford look-alikes `O`→`0`,
//! `I`/`L`→`1`.

use sha2::{Digest, Sha256};

use crate::crockford;
use crate::root::is_repository_id;
use crate::store::Hash;

/// A state line: one repository, its sequence number and a check.
///
/// ```text
/// crates-top5000 41-QK
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateLine {
    /// The repository id.
    pub repository: String,
    /// The sequence number of the last applied transition.
    pub seq: u64,
    /// The two check characters as written (upper case), if the line was
    /// parsed or rendered with a root.
    pub check: String,
}

/// What a repair line asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Find alternatives for whatever depended on these files.
    Alternatives,
    /// Retry these files.
    Retry,
}

impl Request {
    /// The letter used on paper.
    #[must_use]
    pub fn as_char(self) -> char {
        match self {
            Request::Alternatives => 'A',
            Request::Retry => 'R',
        }
    }

    fn parse(c: char) -> Option<Self> {
        match c.to_ascii_uppercase() {
            'A' => Some(Request::Alternatives),
            'R' => Some(Request::Retry),
            _ => None,
        }
    }
}

/// A range of file indices in a transition's `files` list, inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexRange {
    /// The first index.
    pub first: u64,
    /// The last index, equal to `first` for a single file.
    pub last: u64,
}

impl IndexRange {
    /// One single file.
    #[must_use]
    pub fn single(index: u64) -> Self {
        Self {
            first: index,
            last: index,
        }
    }

    /// How many indices the range covers.
    #[must_use]
    pub fn len(self) -> u64 {
        self.last - self.first + 1
    }

    /// Whether the range covers nothing (it cannot: `last >= first`).
    #[must_use]
    pub fn is_empty(self) -> bool {
        false
    }

    fn contains(self, index: u64) -> bool {
        (self.first..=self.last).contains(&index)
    }

    /// The ranges of consecutive indices in `indices`, sorted and unique:
    /// `[3, 4, 5, 9]` is `3-5, 9`.
    #[must_use]
    pub fn runs(indices: &std::collections::BTreeSet<u64>) -> Vec<Self> {
        let mut runs: Vec<Self> = Vec::new();
        for &index in indices {
            match runs.last_mut() {
                Some(run) if run.last.checked_add(1) == Some(index) => run.last = index,
                _ => runs.push(Self::single(index)),
            }
        }
        runs
    }
}

/// A repair line (protocol §4.2.2).
///
/// ```text
/// crates-top5000 42 7KQ2M9XA A: 118, 4021-4023 /K7
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepairLine {
    /// The repository id.
    pub repository: String,
    /// The sequence number of the transition's result.
    pub seq: u64,
    /// The transition id, eight Crockford characters.
    pub tid: String,
    /// What the site asks for.
    pub request: Request,
    /// The file indices, sorted and non-overlapping.
    pub indices: Vec<IndexRange>,
    /// The two check characters.
    pub check: String,
}

/// A line error.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The line is not syntactically valid.
    Syntax(&'static str),
    /// The check characters do not match the line.
    BadCheck,
    /// A repository id that does not match the pattern.
    BadRepository(String),
    /// A transition id that is not eight Crockford characters.
    BadTid(String),
    /// Indices that are empty, unsorted or overlapping.
    BadIndices,
    /// More than 50 lines or 500 indices in total (protocol §4.2.2).
    TooMany,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Syntax(what) => write!(f, "invalid line: {what}"),
            Error::BadCheck => write!(f, "the check characters do not match"),
            Error::BadRepository(value) => write!(f, "invalid repository id {value:?}"),
            Error::BadTid(value) => write!(f, "invalid transition id {value:?}"),
            Error::BadIndices => write!(f, "indices must be sorted and not overlap"),
            Error::TooMany => write!(f, "too many lines or indices"),
        }
    }
}

impl std::error::Error for Error {}

/// The largest number of repair lines on one sheet.
pub const MAX_LINES: usize = 50;

/// The largest number of indices over all repair lines on one sheet.
pub const MAX_INDICES: u64 = 500;

/// The number of check characters.
pub const CHECK_CHARS: usize = 2;

impl StateLine {
    /// Create a state line without a check; [`StateLine::render`] adds it.
    #[must_use]
    pub fn new(repository: impl Into<String>, seq: u64) -> Self {
        Self {
            repository: repository.into(),
            seq,
            check: String::new(),
        }
    }

    /// The check characters for this line and `root` (protocol §4.2.1):
    /// the first 10 bits of `H(repository id ‖ "\n" ‖ root id hex)`.
    #[must_use]
    pub fn check_for(&self, root: Hash) -> String {
        check_of(&state_check_input(&self.repository, &root))
    }

    /// Render the line with its check.
    ///
    /// # Errors
    /// Returns an error for an invalid repository id.
    pub fn render(&self, root: Hash) -> Result<String, Error> {
        if !is_repository_id(&self.repository) {
            return Err(Error::BadRepository(self.repository.clone()));
        }
        Ok(format!(
            "{} {}-{}",
            self.repository,
            self.seq,
            self.check_for(root)
        ))
    }

    /// Parse a state line, ignoring case and accepting look-alikes.
    ///
    /// # Errors
    /// Returns an error for a malformed line, an invalid repository id or
    /// check characters that are not Crockford.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let collapsed = collapse(text);
        let mut parts = collapsed.split(' ');
        let repository = parts.next().ok_or(Error::Syntax("empty line"))?;
        let tail = parts.next().ok_or(Error::Syntax("missing seq and check"))?;
        if parts.next().is_some() {
            return Err(Error::Syntax("too many fields"));
        }
        let repository = repository.to_ascii_lowercase();
        if !is_repository_id(&repository) {
            return Err(Error::BadRepository(repository));
        }
        let (seq_text, check) = tail.split_once('-').ok_or(Error::Syntax("missing check"))?;
        let seq = parse_u64(seq_text)?;
        if !crockford::is_valid(check, CHECK_CHARS) {
            return Err(Error::Syntax("bad check characters"));
        }
        Ok(Self {
            repository,
            seq,
            check: crockford::canonical(check),
        })
    }

    /// Whether the line's check matches `root` (protocol §4.2.1).
    #[must_use]
    pub fn verify(&self, root: Hash) -> bool {
        self.check == self.check_for(root)
    }
}

impl RepairLine {
    /// Create a repair line without a check; [`RepairLine::render`] adds it.
    #[must_use]
    pub fn new(
        repository: impl Into<String>,
        seq: u64,
        tid: impl Into<String>,
        request: Request,
        indices: Vec<IndexRange>,
    ) -> Self {
        Self {
            repository: repository.into(),
            seq,
            tid: tid.into(),
            request,
            indices,
            check: String::new(),
        }
    }

    /// The line without its check, normalised: upper case, single spaces.
    #[must_use]
    pub fn body(&self) -> String {
        let indices: Vec<String> = self
            .indices
            .iter()
            .map(|range| {
                if range.first == range.last {
                    range.first.to_string()
                } else {
                    format!("{}-{}", range.first, range.last)
                }
            })
            .collect();
        format!(
            "{} {} {} {}: {}",
            self.repository,
            self.seq,
            crockford::canonical(&self.tid),
            self.request.as_char(),
            indices.join(", ")
        )
    }

    /// The check characters: the first 10 bits of the hash of the
    /// normalised line without the check (protocol §4.2.2).
    #[must_use]
    pub fn check_for(&self) -> String {
        check_of(&normalise(&self.body()))
    }

    /// Render the line with its check.
    ///
    /// # Errors
    /// Returns an error if the line is invalid.
    pub fn render(&self) -> Result<String, Error> {
        self.validate()?;
        Ok(format!("{} /{}", self.body(), self.check_for()))
    }

    /// Parse a repair line, ignoring case and accepting look-alikes, and
    /// verify its check.
    ///
    /// # Errors
    /// Returns an error for a malformed line, invalid fields or a check
    /// that does not match.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let collapsed = collapse(text);
        let (body, check) = collapsed
            .rsplit_once(" /")
            .ok_or(Error::Syntax("missing check"))?;
        if !crockford::is_valid(check, CHECK_CHARS) {
            return Err(Error::Syntax("bad check characters"));
        }
        let mut parts = body.split(' ');
        let repository = parts.next().ok_or(Error::Syntax("empty line"))?;
        let repository = repository.to_ascii_lowercase();
        if !is_repository_id(&repository) {
            return Err(Error::BadRepository(repository));
        }
        let seq = parse_u64(parts.next().ok_or(Error::Syntax("missing seq"))?)?;
        let tid = parts.next().ok_or(Error::Syntax("missing tid"))?;
        if !crockford::is_valid(tid, 8) {
            return Err(Error::BadTid(tid.to_string()));
        }
        let request_text = parts.next().ok_or(Error::Syntax("missing request"))?;
        let mut letters = request_text.chars();
        let request = letters
            .next()
            .and_then(Request::parse)
            .ok_or(Error::Syntax("unknown request"))?;
        if letters.next() != Some(':') {
            return Err(Error::Syntax("the request must end with ':'"));
        }
        let indices_text = parts.collect::<Vec<_>>().join(" ");
        if indices_text.is_empty() {
            return Err(Error::Syntax("missing indices"));
        }
        let mut indices = Vec::new();
        for piece in indices_text.split(',') {
            let piece = piece.trim();
            if piece.is_empty() {
                return Err(Error::Syntax("empty index"));
            }
            let range = match piece.split_once('-') {
                None => IndexRange::single(parse_u64(piece)?),
                Some((first, last)) => {
                    let first = parse_u64(first)?;
                    let last = parse_u64(last)?;
                    if last < first {
                        return Err(Error::Syntax("a range must not run backwards"));
                    }
                    IndexRange { first, last }
                }
            };
            indices.push(range);
        }
        indices.sort_by_key(|range| range.first);
        let line = Self {
            repository,
            seq,
            tid: crockford::canonical(tid),
            request,
            indices,
            check: crockford::canonical(check),
        };
        line.validate()?;
        if line.check != line.check_for() {
            return Err(Error::BadCheck);
        }
        Ok(line)
    }

    /// Validate the line: a repository id, a Crockford tid, and sorted,
    /// non-overlapping indices.
    ///
    /// # Errors
    /// Returns an error if any of these does not hold.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_repository_id(&self.repository) {
            return Err(Error::BadRepository(self.repository.clone()));
        }
        if !crockford::is_valid(&self.tid, 8) {
            return Err(Error::BadTid(self.tid.clone()));
        }
        if self.indices.is_empty() {
            return Err(Error::BadIndices);
        }
        let mut previous_end: Option<u64> = None;
        for range in &self.indices {
            if range.last < range.first {
                return Err(Error::BadIndices);
            }
            if let Some(end) = previous_end
                && range.first <= end
            {
                return Err(Error::BadIndices);
            }
            previous_end = Some(range.last);
        }
        Ok(())
    }

    /// How many file indices this line names.
    #[must_use]
    pub fn index_count(&self) -> u64 {
        self.indices.iter().map(|range| range.len()).sum()
    }

    /// Whether `index` is named by this line.
    #[must_use]
    pub fn names(&self, index: u64) -> bool {
        self.indices.iter().any(|range| range.contains(index))
    }
}

/// Check a whole sheet: at most [`MAX_LINES`] lines and [`MAX_INDICES`]
/// indices in total (protocol §4.2.2).
///
/// # Errors
/// Returns an error if the limits are exceeded.
pub fn check_limits(lines: &[RepairLine]) -> Result<(), Error> {
    if lines.len() > MAX_LINES {
        return Err(Error::TooMany);
    }
    let total: u64 = lines.iter().map(RepairLine::index_count).sum();
    if total > MAX_INDICES {
        return Err(Error::TooMany);
    }
    Ok(())
}

/// The first 10 bits of `H(text)`, in two Crockford characters.
fn check_of(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    crockford::encode(&digest, CHECK_CHARS)
}

/// The bytes a state-line check covers: `repository ‖ "\n" ‖ root hex`.
fn state_check_input(repository: &str, root: &Hash) -> String {
    format!("{repository}\n{}", root.to_hex())
}

/// Trim and collapse whitespace, keeping case.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The form a check is computed over: collapsed and upper-case.
fn normalise(text: &str) -> String {
    collapse(text).to_ascii_uppercase()
}

fn parse_u64(text: &str) -> Result<u64, Error> {
    text.parse().map_err(|_| Error::Syntax("expected a number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> Hash {
        Hash::from_bytes([0xab; 32])
    }

    #[test]
    fn state_line_roundtrips_and_verifies() {
        let line = StateLine::new("crates-top5000", 41);
        let text = line.render(root()).unwrap();
        let (repository, rest) = text.split_once(' ').unwrap();
        assert_eq!(repository, "crates-top5000");
        assert!(rest.starts_with("41-"));
        let parsed = StateLine::parse(&text).unwrap();
        assert_eq!(parsed.repository, "crates-top5000");
        assert_eq!(parsed.seq, 41);
        assert!(parsed.verify(root()));
        // A different root does not verify.
        assert!(!parsed.verify(Hash::from_bytes([0xac; 32])));
    }

    #[test]
    fn state_lines_are_case_insensitive_and_accept_look_alikes() {
        let line = StateLine::new("debian-bookworm", 17);
        let text = line.render(root()).unwrap();
        let lower = text.to_lowercase();
        assert_eq!(StateLine::parse(&lower).unwrap().seq, 17);
        // Replace a `0` in the check by `O` and a `1` by `I`.
        let check = line.check_for(root());
        let mangled_check: String = check
            .chars()
            .map(|c| match c {
                '0' => 'O',
                '1' | 'L' => 'I',
                other => other,
            })
            .collect();
        let mangled = text.replace(&check, &mangled_check);
        let parsed = StateLine::parse(&mangled).unwrap();
        assert_eq!(parsed.check, check);
        assert!(parsed.verify(root()));
        // A wrong check does not verify.
        let wrong = text.replace(&check, "00");
        assert!(!StateLine::parse(&wrong).unwrap().verify(root()));
    }

    #[test]
    fn state_line_checks_bind_repository_and_root() {
        let line = StateLine::new("crates-top5000", 41);
        let first = line.check_for(root());
        let other_root = line.check_for(Hash::from_bytes([0x01; 32]));
        let other_repo = StateLine::new("crates-top500", 41).check_for(root());
        assert_ne!(first, other_root);
        assert_ne!(first, other_repo);
        assert_eq!(first.len(), 2);
    }

    #[test]
    fn state_lines_reject_bad_input() {
        for bad in [
            "",
            "crates",
            "crates-top5000",
            "crates-top5000 41",
            "not a repo 41-QK",
            "crates-top5000 x-41",
            "crates-top5000 41-Q",
        ] {
            assert!(StateLine::parse(bad).is_err(), "{bad:?} accepted");
        }
        // Case does not matter, so an upper-case repository is accepted and
        // normalised.
        assert_eq!(
            StateLine::parse("Crates-Top5000 41-QK").unwrap().repository,
            "crates-top5000"
        );
    }

    #[test]
    fn repair_line_roundtrips() {
        let line = RepairLine::new(
            "crates-top5000",
            42,
            "7KQ2M9XA",
            Request::Alternatives,
            vec![
                IndexRange::single(118),
                IndexRange {
                    first: 4021,
                    last: 4023,
                },
            ],
        );
        let text = line.render().unwrap();
        assert!(text.starts_with("crates-top5000 42 7KQ2M9XA A: 118, 4021-4023 /"));
        let parsed = RepairLine::parse(&text).unwrap();
        assert_eq!(parsed, line_with_check(&line));
        assert_eq!(parsed.index_count(), 4);
        assert!(parsed.names(118));
        assert!(parsed.names(4022));
        assert!(!parsed.names(4024));
        // Lower case and look-alikes are accepted.
        let lower = text.to_lowercase();
        assert_eq!(RepairLine::parse(&lower).unwrap().tid, "7KQ2M9XA");
    }

    fn line_with_check(line: &RepairLine) -> RepairLine {
        let mut line = line.clone();
        line.check = line.check_for();
        line
    }

    #[test]
    fn repair_lines_verify_their_check() {
        let line = line_with_check(&RepairLine::new(
            "git-rust",
            9,
            "00000000",
            Request::Retry,
            vec![IndexRange::single(1)],
        ));
        let text = line.render().unwrap();
        assert!(RepairLine::parse(&text).is_ok());
        // Flipping a character breaks the check.
        let broken = text.replace(" 1 /", " 2 /");
        assert_eq!(RepairLine::parse(&broken).unwrap_err(), Error::BadCheck);
        // So does a different request letter.
        let broken = text.replace(" R:", " A:");
        assert_eq!(RepairLine::parse(&broken).unwrap_err(), Error::BadCheck);
    }

    #[test]
    fn repair_lines_are_normalised_before_checking() {
        let line = RepairLine::new(
            "crates-top5000",
            42,
            "7kq2m9xa",
            Request::Alternatives,
            vec![
                IndexRange::single(118),
                IndexRange {
                    first: 4021,
                    last: 4023,
                },
            ],
        );
        let messy = "  crates-top5000   42   7kq2m9xa   a:   118,  4021-4023   ";
        let expected = line.check_for();
        assert_eq!(check_of(&normalise(messy)), expected);
        // Case, spacing and look-alikes do not matter.
        let parsed = RepairLine::parse(&format!("{messy} /{expected}")).unwrap();
        assert_eq!(parsed.body(), line.body());
        // Parsing a line that had extra spaces still works.
        let with_check = format!("{messy} /{expected}");
        let parsed = RepairLine::parse(&with_check).unwrap();
        assert_eq!(parsed.tid, "7KQ2M9XA");
        assert_eq!(parsed.index_count(), 4);
    }

    #[test]
    fn repair_lines_reject_bad_input() {
        for bad in [
            "",
            "crates-top5000 42",
            "crates-top5000 42 7KQ2M9XA",
            "crates-top5000 42 7KQ2M9XA X: 1 /K7",
            "crates-top5000 42 7KQ2M9XA A 1 /K7",
            "crates-top5000 42 7KQ2M9X A: 1 /K7",
            "crates-top5000 42 7KQ2M9XA A:  /K7",
            "crates-top5000 42 7KQ2M9XA A: 5-1 /K7",
        ] {
            assert!(RepairLine::parse(bad).is_err(), "{bad:?} accepted");
        }
        // Unsorted or overlapping indices are rejected.
        let mut line = RepairLine::new(
            "crates-top5000",
            42,
            "7KQ2M9XA",
            Request::Retry,
            vec![IndexRange { first: 5, last: 9 }, IndexRange::single(7)],
        );
        line.check = line.check_for();
        assert_eq!(line.validate().unwrap_err(), Error::BadIndices);
    }

    #[test]
    fn sheets_are_bounded() {
        let line = RepairLine::new(
            "crates-top5000",
            1,
            "00000000",
            Request::Retry,
            vec![IndexRange::single(0)],
        );
        assert!(check_limits(&vec![line.clone(); MAX_LINES]).is_ok());
        assert_eq!(
            check_limits(&vec![line.clone(); MAX_LINES + 1]).unwrap_err(),
            Error::TooMany
        );
        let big = RepairLine::new(
            "crates-top5000",
            1,
            "00000000",
            Request::Retry,
            vec![IndexRange {
                first: 0,
                last: MAX_INDICES,
            }],
        );
        assert_eq!(check_limits(&[big]).unwrap_err(), Error::TooMany);
    }

    #[test]
    fn consecutive_indices_make_runs() {
        let indices = [9, 3, 4, 5, 11, 12].into_iter().collect();
        let runs: Vec<(u64, u64)> = IndexRange::runs(&indices)
            .into_iter()
            .map(|run| (run.first, run.last))
            .collect();
        assert_eq!(runs, vec![(3, 5), (9, 9), (11, 12)]);
        assert_eq!(
            IndexRange::runs(&std::collections::BTreeSet::new()),
            Vec::new()
        );
    }
}
