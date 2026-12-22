//! Versions (the version specifiers specification, PEP 440): parsing with
//! every normalization the specification requires, the normal form, and
//! the order.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::Error;

/// The whitespace a version may have around it: Python's `str.strip()` of
/// ASCII.
const WHITESPACE: [char; 6] = [' ', '\t', '\n', '\r', '\x0c', '\x0b'];

/// A pre-release phase, with its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PreRelease {
    /// `aN`, also spelled `alpha`.
    Alpha(u64),
    /// `bN`, also spelled `beta`.
    Beta(u64),
    /// `rcN`, also spelled `c`, `pre` and `preview`.
    Candidate(u64),
}

/// One segment of a local version label.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LocalPart {
    /// A segment of digits only, compared as a number.
    Number(u64),
    /// Any other segment, in lowercase, compared as text.
    Text(String),
}

impl Ord for LocalPart {
    /// A number sorts after any text.
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (LocalPart::Number(a), LocalPart::Number(b)) => a.cmp(b),
            (LocalPart::Text(a), LocalPart::Text(b)) => a.cmp(b),
            (LocalPart::Number(_), LocalPart::Text(_)) => Ordering::Greater,
            (LocalPart::Text(_), LocalPart::Number(_)) => Ordering::Less,
        }
    }
}

impl PartialOrd for LocalPart {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A version, as the specification orders it. `1.0` and `1.0.0` are
/// equal, as the order pads release segments with zeros; the normal form
/// keeps the segments given.
#[derive(Clone, Debug)]
pub struct Version {
    epoch: u64,
    release: Vec<u64>,
    pre: Option<PreRelease>,
    post: Option<u64>,
    dev: Option<u64>,
    local: Vec<LocalPart>,
}

impl Version {
    /// The epoch, 0 when not given.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The release segment: at least one number.
    #[must_use]
    pub fn release(&self) -> &[u64] {
        &self.release
    }

    /// The pre-release, if any.
    #[must_use]
    pub fn pre(&self) -> Option<PreRelease> {
        self.pre
    }

    /// The post-release number, if any.
    #[must_use]
    pub fn post(&self) -> Option<u64> {
        self.post
    }

    /// The development release number, if any.
    #[must_use]
    pub fn dev(&self) -> Option<u64> {
        self.dev
    }

    /// The local version label's segments; empty for a public version.
    #[must_use]
    pub fn local(&self) -> &[LocalPart] {
        &self.local
    }

    /// Whether this is a pre-release of any kind, a development release
    /// included.
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some() || self.dev.is_some()
    }

    /// Whether this is a post-release.
    #[must_use]
    pub fn is_postrelease(&self) -> bool {
        self.post.is_some()
    }

    /// The public version: this one without its local label.
    #[must_use]
    pub fn public(&self) -> Version {
        Version {
            local: Vec::new(),
            ..self.clone()
        }
    }

    /// The base version: the epoch and the release segment only.
    #[must_use]
    pub fn base(&self) -> Version {
        Version {
            epoch: self.epoch,
            release: self.release.clone(),
            pre: None,
            post: None,
            dev: None,
            local: Vec::new(),
        }
    }

    /// This version's first development release, `V.dev0`: below every
    /// pre-release of V, without a local label.
    pub(crate) fn dev0(&self) -> Version {
        Version {
            dev: Some(0),
            local: Vec::new(),
            ..self.clone()
        }
    }

    /// A version of `release` alone, for building one from parts.
    pub(crate) fn from_release(epoch: u64, release: Vec<u64>) -> Version {
        Version {
            epoch,
            release,
            pre: None,
            post: None,
            dev: None,
            local: Vec::new(),
        }
    }

    /// The key of the pre-release segment in the order: a development
    /// release without a pre-release sorts before every pre-release, a
    /// release without either after them.
    fn pre_key(&self) -> (u8, Option<PreRelease>) {
        match (self.pre, self.post, self.dev) {
            (None, None, Some(_)) => (0, None),
            (Some(pre), _, _) => (1, Some(pre)),
            (None, _, _) => (2, None),
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let length = self.release.len().max(other.release.len());
        let padded =
            |version: &Version, index: usize| version.release.get(index).copied().unwrap_or(0);
        self.epoch
            .cmp(&other.epoch)
            .then_with(|| {
                (0..length)
                    .map(|index| padded(self, index).cmp(&padded(other, index)))
                    .find(|order| order.is_ne())
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| self.pre_key().cmp(&other.pre_key()))
            // No post-release sorts first, no development release last,
            // no local label first.
            .then_with(|| self.post.cmp(&other.post))
            .then_with(|| match (self.dev, other.dev) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            })
            .then_with(|| self.local.cmp(&other.local))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Version {}

impl std::hash::Hash for Version {
    /// What the order compares: the release without its trailing zeros,
    /// so `1.0` and `1.0.0` hash alike, as they are equal.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let end = self
            .release
            .iter()
            .rposition(|number| *number != 0)
            .map_or(0, |last| last + 1);
        self.epoch.hash(state);
        self.release[..end].hash(state);
        self.pre_key().hash(state);
        self.post.hash(state);
        self.dev.hash(state);
        self.local.hash(state);
    }
}

impl fmt::Display for Version {
    /// The normal form.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.epoch != 0 {
            write!(f, "{}!", self.epoch)?;
        }
        let release: Vec<String> = self.release.iter().map(u64::to_string).collect();
        f.write_str(&release.join("."))?;
        match self.pre {
            Some(PreRelease::Alpha(number)) => write!(f, "a{number}")?,
            Some(PreRelease::Beta(number)) => write!(f, "b{number}")?,
            Some(PreRelease::Candidate(number)) => write!(f, "rc{number}")?,
            None => {}
        }
        if let Some(post) = self.post {
            write!(f, ".post{post}")?;
        }
        if let Some(dev) = self.dev {
            write!(f, ".dev{dev}")?;
        }
        for (index, part) in self.local.iter().enumerate() {
            f.write_str(if index == 0 { "+" } else { "." })?;
            match part {
                LocalPart::Number(number) => write!(f, "{number}")?,
                LocalPart::Text(text) => f.write_str(text)?,
            }
        }
        Ok(())
    }
}

impl FromStr for Version {
    type Err = Error;

    /// Parse a version, normalizing as the specification requires: any
    /// case, a leading `v`, the other spellings and separators of the
    /// pre-, post- and development release segments, implicit numbers,
    /// `-N` for a post-release, `-` and `_` in local labels, and
    /// whitespace around it.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for text that is no version, or holds a
    /// number above `u64::MAX`.
    fn from_str(text: &str) -> Result<Self, Error> {
        parse(text).ok_or_else(|| Error::syntax("version", text, "not a PEP 440 version"))
    }
}

/// A number of more digits than `u64` holds: no index has one.
struct TooBig;

/// A cursor over the lowercase bytes of a version.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn peek(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.at + ahead).copied()
    }

    /// Take `byte` if it is next.
    fn eat(&mut self, byte: u8) -> bool {
        let next = self.peek(0) == Some(byte);
        self.at += usize::from(next);
        next
    }

    /// Take `word` if it is next.
    fn eat_word(&mut self, word: &str) -> bool {
        let next = self.bytes[self.at..].starts_with(word.as_bytes());
        if next {
            self.at += word.len();
        }
        next
    }

    /// Take one of `-`, `_` and `.` if it is next.
    fn separator(&mut self) -> bool {
        let next = matches!(self.peek(0), Some(b'-' | b'_' | b'.'));
        self.at += usize::from(next);
        next
    }

    /// Take a number, if digits are next.
    fn number(&mut self) -> Result<Option<u64>, TooBig> {
        let start = self.at;
        while self.peek(0).is_some_and(|byte| byte.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at == start {
            return Ok(None);
        }
        // ASCII digits, so UTF-8.
        let digits = std::str::from_utf8(&self.bytes[start..self.at]).map_err(|_| TooBig)?;
        digits.parse().map(Some).map_err(|_| TooBig)
    }

    /// The number after a label: an optional separator then digits, 0
    /// when no digits follow. The separator is taken either way, as the
    /// specification's pattern does: `1.0a.` is `1.0a0`.
    fn label_number(&mut self) -> Result<u64, TooBig> {
        self.separator();
        Ok(self.number()?.unwrap_or(0))
    }

    /// An optional separator, then one of `labels`: which one, or none
    /// with the cursor unmoved.
    fn label(&mut self, labels: &[&'static str]) -> Option<&'static str> {
        let start = self.at;
        self.separator();
        let found = labels.iter().find(|label| self.eat_word(label)).copied();
        if found.is_none() {
            self.at = start;
        }
        found
    }
}

/// Parse a version; `None` if it is not one.
fn parse(text: &str) -> Option<Version> {
    let lower = text.trim_matches(WHITESPACE).to_ascii_lowercase();
    let mut cursor = Cursor {
        bytes: lower.as_bytes(),
        at: 0,
    };
    cursor.eat(b'v');
    let first = cursor.number().ok()??;
    let (epoch, mut release) = if cursor.eat(b'!') {
        (first, vec![cursor.number().ok()??])
    } else {
        (0, vec![first])
    };
    while cursor.peek(0) == Some(b'.') && cursor.peek(1).is_some_and(|byte| byte.is_ascii_digit()) {
        cursor.at += 1;
        release.push(cursor.number().ok()??);
    }
    // Longer labels first: `preview` before `pre`, `rc` before `r`.
    let pre = match cursor.label(&["alpha", "beta", "preview", "pre", "rc", "a", "b", "c"]) {
        Some(label) => {
            let number = cursor.label_number().ok()?;
            Some(match label {
                "alpha" | "a" => PreRelease::Alpha(number),
                "beta" | "b" => PreRelease::Beta(number),
                _ => PreRelease::Candidate(number),
            })
        }
        None => None,
    };
    let post = post(&mut cursor).ok()?;
    let dev = match cursor.label(&["dev"]) {
        Some(_) => Some(cursor.label_number().ok()?),
        None => None,
    };
    let local = if cursor.eat(b'+') {
        local(&mut cursor)?
    } else {
        Vec::new()
    };
    (cursor.at == lower.len()).then_some(Version {
        epoch,
        release,
        pre,
        post,
        dev,
        local,
    })
}

/// The post-release segment, if there is one.
fn post(cursor: &mut Cursor<'_>) -> Result<Option<u64>, TooBig> {
    let start = cursor.at;
    // `-N` alone, with `-` and only `-`, and a number.
    if cursor.eat(b'-') {
        if let Some(number) = cursor.number()? {
            return Ok(Some(number));
        }
        cursor.at = start;
    }
    match cursor.label(&["post", "rev", "r"]) {
        Some(_) => Ok(Some(cursor.label_number()?)),
        None => Ok(None),
    }
}

/// A local label: segments of lowercase letters and digits, separated by
/// one of `-`, `_` and `.`.
fn local(cursor: &mut Cursor<'_>) -> Option<Vec<LocalPart>> {
    let mut parts = Vec::new();
    loop {
        let start = cursor.at;
        while cursor
            .peek(0)
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        {
            cursor.at += 1;
        }
        let segment = std::str::from_utf8(&cursor.bytes[start..cursor.at]).ok()?;
        if segment.is_empty() {
            return None;
        }
        parts.push(if segment.bytes().all(|byte| byte.is_ascii_digit()) {
            LocalPart::Number(segment.parse().ok()?)
        } else {
            LocalPart::Text(segment.to_string())
        });
        if !cursor.separator() {
            return Some(parts);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        text.parse()
            .unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    /// Every normalization the specification lists, with its examples.
    #[test]
    fn the_specification_normalizations() {
        for (given, normal) in [
            ("1.1RC1", "1.1rc1"),
            ("00", "0"),
            ("09000", "9000"),
            ("1.0+foo0100", "1.0+foo0100"),
            ("1.1.a1", "1.1a1"),
            ("1.1-a1", "1.1a1"),
            ("1.0a.1", "1.0a1"),
            ("1.1alpha1", "1.1a1"),
            ("1.1beta2", "1.1b2"),
            ("1.1c3", "1.1rc3"),
            ("1.1pre4", "1.1rc4"),
            ("1.1preview5", "1.1rc5"),
            ("1.2a", "1.2a0"),
            ("1.2-post2", "1.2.post2"),
            ("1.2post2", "1.2.post2"),
            ("1.2.post-2", "1.2.post2"),
            ("1.0-r4", "1.0.post4"),
            ("1.0rev4", "1.0.post4"),
            ("1.2.post", "1.2.post0"),
            ("1.0a.", "1.0a0"),
            ("1.0.post-", "1.0.post0"),
            ("1.0-1", "1.0.post1"),
            ("1.2-dev2", "1.2.dev2"),
            ("1.2dev2", "1.2.dev2"),
            ("1.2.dev", "1.2.dev0"),
            ("1.0+ubuntu-1", "1.0+ubuntu.1"),
            ("1.0+ubuntu_01", "1.0+ubuntu.1"),
            ("v1.0", "1.0"),
            ("1.0\n", "1.0"),
            (" \t1.0\x0c\x0b\r", "1.0"),
            ("1!2.0_rc_1.POST.3-dev-4+A.b", "1!2.0rc1.post3.dev4+a.b"),
        ] {
            assert_eq!(version(given).to_string(), normal, "{given:?}");
        }
    }

    #[test]
    fn non_versions_are_refused() {
        for text in [
            "",
            "v",
            "vv1.0",
            "1.",
            ".1",
            "1..0",
            "1.0-",
            "1.0+",
            "1.0+a..b",
            "1.0+-a",
            "1.0+a-",
            "1.0.dev1.post1",
            "1.0a1b1",
            "1.0 a1",
            "1.0dev1dev",
            "1.0.*",
            "a1",
            "1!",
            "!1",
            "1.0+é",
            "1,0",
            "18446744073709551616",
            "1.0.post18446744073709551616",
        ] {
            let result = text.parse::<Version>();
            assert!(
                matches!(
                    &result,
                    Err(Error::Syntax {
                        kind: "version",
                        ..
                    })
                ),
                "{text:?}: {result:?}"
            );
        }
    }

    /// The specification's own list of combinations, in order, and the
    /// other ordered lists it gives.
    #[test]
    fn the_specification_order() {
        let lists: [&[&str]; 4] = [
            &[
                "1.dev0",
                "1.0.dev456",
                "1.0a1",
                "1.0a2.dev456",
                "1.0a12.dev456",
                "1.0a12",
                "1.0b1.dev456",
                "1.0b2",
                "1.0b2.post345.dev456",
                "1.0b2.post345",
                "1.0rc1.dev456",
                "1.0rc1",
                "1.0",
                "1.0+abc.5",
                "1.0+abc.7",
                "1.0+5",
                "1.0.post456.dev34",
                "1.0.post456",
                "1.0.15",
                "1.1.dev1",
            ],
            &[
                "0.9",
                "1.0.dev1",
                "1.0.dev2",
                "1.0.dev3",
                "1.0.dev4",
                "1.0rc1",
                "1.0rc2",
                "1.0",
                "1.0.post1",
                "1.1.dev1",
            ],
            &["2013.10", "2014.04", "1!1.0", "1!1.1", "1!2.0"],
            &[
                "0.9", "0.9.1", "0.9.2", "0.9.10", "0.9.11", "1.0", "1.0.1", "1.1", "2.0", "2.0.1",
            ],
        ];
        for list in lists {
            for pair in list.windows(2) {
                assert!(
                    version(pair[0]) < version(pair[1]),
                    "{} < {}",
                    pair[0],
                    pair[1]
                );
            }
        }
    }

    #[test]
    fn padding_equality_and_spellings() {
        assert_eq!(version("1.0"), version("1.0.0"));
        assert_eq!(version("1.0.0").to_string(), "1.0.0");
        assert_eq!(version("1.1c1"), version("1.1rc1"));
        assert_eq!(version("v1.0"), version("1.0"));
        assert!(version("1.0+abc") < version("1.0+1"));
        assert!(version("1.0+abc") < version("1.0+abc.1"));
        assert_eq!(version("1.0+ABC"), version("1.0+abc"));
        assert!(version("1.0a1").is_prerelease() && version("1.0.dev1").is_prerelease());
        assert!(!version("1.0.post1").is_prerelease() && version("1.0.post1").is_postrelease());
        assert_eq!(version("1!2.0rc1.post3+x").base().to_string(), "1!2.0");
        assert_eq!(version("1.0+x").public().to_string(), "1.0");
    }
}
