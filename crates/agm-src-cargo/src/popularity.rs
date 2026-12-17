//! The popularity of crates.io's crates and versions (DESIGN §6.1, §9.5;
//! E1): what phase 2c's planner ranks roots by and sizes a selection with,
//! read from the database dump and kept as one blob, `cargo-popularity/1`.
//!
//! The blob is a planning input: a sign host rebuilds a selection from it
//! (protocol §9.5), so it is deterministic, sorted, and parsed strictly.
//! It is UTF-8 text, one record per line, fields separated by one space,
//! each line ending in `\n`:
//!
//! ```text
//! agm cargo-popularity/1
//! dump 2026-12-17T02:00:08.840673173Z
//! window 2026-09-19 2026-12-17
//! crate serde 812345678 34567890
//! version 1.0.209 77000 1234567
//! version 1.0.210 78000 2345678
//! crate syn …
//! ```
//!
//! - `dump`: the dump's own time, from its `metadata.json`.
//! - `window`: the first and last day, inclusive, whose downloads count as
//!   recent: the 90 days that end on the dump's day (UTC).
//! - `crate <name> <all-time> <recent>`: one per crate, sorted by the bytes
//!   of the name; the all-time downloads crates.io counts for the crate,
//!   and the sum of its versions' recent downloads.
//! - `version <num> <size> <recent>`: the crate's versions, under it,
//!   sorted by the bytes of the version text; the `.crate` file's size in
//!   bytes and the version's downloads in the window.
//!
//! Numbers are decimal, without sign or leading zeros. A crate without a
//! version line is allowed (every version deleted).

use std::fmt::Write as _;

use jiff::Timestamp;
use jiff::civil::Date;

use crate::{is_valid_crate_name, is_valid_version};

/// The format tag of the blob's first line.
pub const POPULARITY_FORMAT: &str = "cargo-popularity/1";

/// How many days count as recent, ending on the dump's day.
pub const RECENT_DAYS: i16 = 90;

/// The popularity of every crate the dump lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Popularity {
    /// The dump's own time.
    pub dump: Timestamp,
    /// The first day of the recent window.
    pub first_day: Date,
    /// The last day of the recent window, the dump's day.
    pub last_day: Date,
    /// The crates, sorted by the bytes of their names.
    pub crates: Vec<CratePopularity>,
}

/// One crate's downloads and its versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CratePopularity {
    /// The crate's name.
    pub name: String,
    /// Its downloads since it was published.
    pub all_time: u64,
    /// Its downloads in the recent window: the sum of its versions'.
    pub recent: u64,
    /// Its versions, sorted by the bytes of their text.
    pub versions: Vec<VersionPopularity>,
}

/// One version's size and recent downloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionPopularity {
    /// The version, as the index writes it.
    pub num: String,
    /// The size of its `.crate` file, in bytes.
    pub size: u64,
    /// Its downloads in the recent window.
    pub recent: u64,
}

/// The recent window of a dump made at `dump`: the [`RECENT_DAYS`] days
/// that end on its day, in UTC.
///
/// # Errors
/// Returns a message when the window would start before the calendar.
pub fn recent_window(dump: Timestamp) -> Result<(Date, Date), String> {
    let last = jiff::tz::Offset::UTC.to_datetime(dump).date();
    let first = last
        .checked_sub(jiff::Span::new().days(RECENT_DAYS - 1))
        .map_err(|error| format!("the recent window of {dump}: {error}"))?;
    Ok((first, last))
}

impl Popularity {
    /// The blob: sorted, as the module documentation describes.
    ///
    /// # Errors
    /// Returns a message for a name or version that the format cannot
    /// carry, two crates or two versions of a crate with one name, or a
    /// crate whose `recent` is not the sum of its versions'.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let mut crates: Vec<&CratePopularity> = self.crates.iter().collect();
        crates.sort_unstable_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
        let mut text = String::new();
        let _ = write!(
            text,
            "agm {POPULARITY_FORMAT}\ndump {}\nwindow {} {}\n",
            self.dump, self.first_day, self.last_day
        );
        let mut previous: Option<&str> = None;
        for krate in crates {
            if previous == Some(krate.name.as_str()) {
                return Err(format!("the crate {} twice", krate.name));
            }
            previous = Some(&krate.name);
            check_crate(krate)?;
            let _ = writeln!(
                text,
                "crate {} {} {}",
                krate.name, krate.all_time, krate.recent
            );
            let mut versions: Vec<&VersionPopularity> = krate.versions.iter().collect();
            versions.sort_unstable_by(|left, right| left.num.as_bytes().cmp(right.num.as_bytes()));
            for pair in versions.windows(2) {
                if pair[0].num == pair[1].num {
                    return Err(format!("{} {} twice", krate.name, pair[0].num));
                }
            }
            for version in versions {
                let _ = writeln!(
                    text,
                    "version {} {} {}",
                    version.num, version.size, version.recent
                );
            }
        }
        Ok(text.into_bytes())
    }

    /// Parse a blob, strictly: the header lines in order, crates and their
    /// versions sorted and unique, every number well formed, each crate's
    /// `recent` the sum of its versions', and nothing else.
    ///
    /// # Errors
    /// Returns a message naming the line that breaks the format.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| format!("{POPULARITY_FORMAT}: not UTF-8: {error}"))?;
        let Some(body) = text.strip_suffix('\n') else {
            return Err(format!("{POPULARITY_FORMAT}: no final newline"));
        };
        let mut lines = body
            .split('\n')
            .enumerate()
            .map(|(index, line)| (index + 1, line));
        let (dump, first_day, last_day) = parse_header(&mut lines)?;
        let mut crates: Vec<CratePopularity> = Vec::new();
        for (number, line) in lines {
            let fail = |what: &str| format!("{POPULARITY_FORMAT} line {number}: {what}");
            let mut fields = line.split(' ');
            let (kind, name, first, second) = (
                fields.next().unwrap_or_default(),
                fields.next().ok_or_else(|| fail("too few fields"))?,
                fields.next().ok_or_else(|| fail("too few fields"))?,
                fields.next().ok_or_else(|| fail("too few fields"))?,
            );
            if fields.next().is_some() {
                return Err(fail("too many fields"));
            }
            let (first, second) = (
                number_field(first).ok_or_else(|| fail("not a number"))?,
                number_field(second).ok_or_else(|| fail("not a number"))?,
            );
            match kind {
                "crate" => {
                    if !is_valid_crate_name(name) {
                        return Err(fail("not a crate name"));
                    }
                    if let Some(last) = crates.last() {
                        check_crate(last).map_err(|error| fail(&error))?;
                        if last.name.as_bytes() >= name.as_bytes() {
                            return Err(fail("crates out of order"));
                        }
                    }
                    crates.push(CratePopularity {
                        name: name.to_string(),
                        all_time: first,
                        recent: second,
                        versions: Vec::new(),
                    });
                }
                "version" => {
                    let krate = crates
                        .last_mut()
                        .ok_or_else(|| fail("a version before any crate"))?;
                    if !is_valid_version(name) {
                        return Err(fail("not a version"));
                    }
                    if krate
                        .versions
                        .last()
                        .is_some_and(|last| last.num.as_bytes() >= name.as_bytes())
                    {
                        return Err(fail("versions out of order"));
                    }
                    krate.versions.push(VersionPopularity {
                        num: name.to_string(),
                        size: first,
                        recent: second,
                    });
                }
                _ => return Err(fail("not a crate or version line")),
            }
        }
        if let Some(last) = crates.last() {
            check_crate(last)?;
        }
        Ok(Self {
            dump,
            first_day,
            last_day,
            crates,
        })
    }
}

/// The three header lines of a blob: the format, the dump's time and its
/// recent window, which must be the one [`recent_window`] gives.
fn parse_header<'a>(
    lines: &mut impl Iterator<Item = (usize, &'a str)>,
) -> Result<(Timestamp, Date, Date), String> {
    let mut header = |word: &str| -> Result<String, String> {
        match lines.next() {
            Some((_, line)) => line
                .strip_prefix(word)
                .and_then(|rest| rest.strip_prefix(' '))
                .map(ToString::to_string)
                .ok_or_else(|| format!("{POPULARITY_FORMAT}: no {word} line")),
            None => Err(format!("{POPULARITY_FORMAT}: no {word} line")),
        }
    };
    if header("agm")? != POPULARITY_FORMAT {
        return Err(format!("not a {POPULARITY_FORMAT}"));
    }
    let dump: Timestamp = header("dump")?
        .parse()
        .map_err(|error| format!("{POPULARITY_FORMAT}: dump: {error}"))?;
    let window = header("window")?;
    let (first_day, last_day) = window
        .split_once(' ')
        .ok_or_else(|| format!("{POPULARITY_FORMAT}: window: two days"))?;
    let parse_day = |day: &str| -> Result<Date, String> {
        day.parse()
            .map_err(|error| format!("{POPULARITY_FORMAT}: window: {error}"))
    };
    let (first_day, last_day) = (parse_day(first_day)?, parse_day(last_day)?);
    if (first_day, last_day) != recent_window(dump)? {
        return Err(format!(
            "{POPULARITY_FORMAT}: the window is not the {RECENT_DAYS} days ending on the dump's day"
        ));
    }
    Ok((dump, first_day, last_day))
}

/// A crate the format can carry, whose `recent` is its versions' sum.
fn check_crate(krate: &CratePopularity) -> Result<(), String> {
    if !is_valid_crate_name(&krate.name) {
        return Err(format!("{:?} is not a crate name", krate.name));
    }
    if let Some(version) = krate
        .versions
        .iter()
        .find(|version| !is_valid_version(&version.num))
    {
        return Err(format!("{} {:?} is not a version", krate.name, version.num));
    }
    let sum = krate
        .versions
        .iter()
        .try_fold(0_u64, |sum, version| sum.checked_add(version.recent));
    if sum != Some(krate.recent) {
        return Err(format!(
            "{}: recent {} is not the sum of its versions'",
            krate.name, krate.recent
        ));
    }
    Ok(())
}

/// A decimal number without sign or leading zeros.
fn number_field(text: &str) -> Option<u64> {
    let canonical = !text.is_empty()
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if canonical { text.parse().ok() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small popularity list: two crates, out of order as a reader may
    /// produce them.
    fn sample() -> Popularity {
        let dump: Timestamp = "2026-12-17T02:00:08.840673173Z".parse().unwrap();
        let (first_day, last_day) = recent_window(dump).unwrap();
        Popularity {
            dump,
            first_day,
            last_day,
            crates: vec![
                CratePopularity {
                    name: "syn".to_string(),
                    all_time: 900,
                    recent: 30,
                    versions: vec![
                        VersionPopularity {
                            num: "2.0.0".to_string(),
                            size: 200,
                            recent: 20,
                        },
                        VersionPopularity {
                            num: "1.0.109".to_string(),
                            size: 150,
                            recent: 10,
                        },
                    ],
                },
                CratePopularity {
                    name: "gone".to_string(),
                    all_time: 7,
                    recent: 0,
                    versions: Vec::new(),
                },
            ],
        }
    }

    /// The golden blob of [`sample`]: the format of the module's
    /// documentation, byte for byte.
    const GOLDEN: &str = "agm cargo-popularity/1\n\
        dump 2026-12-17T02:00:08.840673173Z\n\
        window 2026-09-19 2026-12-17\n\
        crate gone 7 0\n\
        crate syn 900 30\n\
        version 1.0.109 150 10\n\
        version 2.0.0 200 20\n";

    #[test]
    fn the_blob_is_the_golden_text_and_parses_back() {
        let bytes = sample().to_bytes().unwrap();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), GOLDEN);
        let parsed = Popularity::parse(&bytes).unwrap();
        assert_eq!(parsed.to_bytes().unwrap(), bytes);
        assert_eq!(parsed.crates[1].versions[0].num, "1.0.109");
    }

    #[test]
    fn the_window_is_90_days_ending_on_the_dump_day() {
        let (first, last) = recent_window("2026-12-17T23:59:59Z".parse().unwrap()).unwrap();
        assert_eq!(
            (first.to_string(), last.to_string()),
            ("2026-09-19".into(), "2026-12-17".into())
        );
        assert_eq!((last - first).get_days() + 1, i32::from(RECENT_DAYS));
    }

    #[test]
    fn a_blob_that_breaks_the_format_is_refused() {
        let broken = [
            ("no final newline", GOLDEN.trim_end().to_string()),
            (
                "another format",
                GOLDEN.replace("cargo-popularity/1", "cargo-popularity/2"),
            ),
            (
                "out of order",
                GOLDEN.replace("crate gone 7 0\ncrate syn", "crate zzz 7 0\ncrate syn"),
            ),
            (
                "versions out of order",
                GOLDEN.replace("version 1.0.109", "version 9.0.0"),
            ),
            ("a leading zero", GOLDEN.replace(" 150 ", " 0150 ")),
            ("a sign", GOLDEN.replace(" 150 ", " +150 ")),
            (
                "recent is not the sum",
                GOLDEN.replace("syn 900 30", "syn 900 31"),
            ),
            (
                "an extra field",
                GOLDEN.replace("crate gone 7 0", "crate gone 7 0 1"),
            ),
            (
                "an unknown line",
                GOLDEN.replace("crate gone 7 0", "owner gone 7 0"),
            ),
            (
                "a version first",
                GOLDEN.replace("crate gone 7 0\n", "version 1.0.0 1 0\ncrate gone 7 0\n"),
            ),
            (
                "a window off by one",
                GOLDEN.replace("2026-09-19", "2026-09-18"),
            ),
            (
                "two spaces",
                GOLDEN.replace("crate gone 7 0", "crate gone  7 0"),
            ),
            ("a bad name", GOLDEN.replace("crate gone", "crate g/one")),
        ];
        for (what, text) in broken {
            assert!(Popularity::parse(text.as_bytes()).is_err(), "{what}");
        }
    }

    #[test]
    fn duplicates_and_wrong_sums_are_not_written() {
        let mut twice = sample();
        twice.crates.push(twice.crates[0].clone());
        assert!(twice.to_bytes().is_err());
        let mut version_twice = sample();
        let version = version_twice.crates[0].versions[0].clone();
        version_twice.crates[0].versions.push(version);
        assert!(version_twice.to_bytes().is_err());
        let mut sum = sample();
        sum.crates[0].recent = 31;
        assert!(sum.to_bytes().is_err());
    }
}
