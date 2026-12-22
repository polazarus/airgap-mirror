//! Version specifiers (the version specifiers specification, PEP 440):
//! clauses such as `~= 0.9`, sets of them, and which versions they take.

use std::fmt;
use std::str::FromStr;

use crate::Error;
use crate::version::Version;

/// The operator of a clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
    /// `~=`, compatible release.
    Compatible,
    /// `==`, version matching, a prefix with `.*`.
    Equal,
    /// `!=`, version exclusion.
    NotEqual,
    /// `<=`.
    LessEqual,
    /// `>=`.
    GreaterEqual,
    /// `<`, which excludes the pre-releases of its version.
    Less,
    /// `>`, which excludes the post-releases and local versions of its
    /// version.
    Greater,
    /// `===`, arbitrary equality: text, without the rules of versions.
    Arbitrary,
}

impl Operator {
    /// Every operator with its spelling, longer spellings first so that
    /// `===` is not read as `==`.
    pub(crate) const SPELLINGS: [(&'static str, Operator); 8] = [
        ("===", Operator::Arbitrary),
        ("~=", Operator::Compatible),
        ("==", Operator::Equal),
        ("!=", Operator::NotEqual),
        ("<=", Operator::LessEqual),
        (">=", Operator::GreaterEqual),
        ("<", Operator::Less),
        (">", Operator::Greater),
    ];

    /// How the operator is written.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        Operator::SPELLINGS
            .iter()
            .find(|(_, operator)| *operator == self)
            .map_or("", |(spelling, _)| spelling)
    }
}

/// What a clause compares with.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Value {
    /// A version, with `.*` after it for a prefix match.
    Version { version: Version, wildcard: bool },
    /// The text of `===`, in lowercase.
    Text(String),
}

/// One clause: an operator and a version.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Specifier {
    operator: Operator,
    value: Value,
}

impl Specifier {
    /// The clause's operator.
    #[must_use]
    pub fn operator(&self) -> Operator {
        self.operator
    }

    /// The clause's version; `None` for `===`.
    #[must_use]
    pub fn version(&self) -> Option<&Version> {
        match &self.value {
            Value::Version { version, .. } => Some(version),
            Value::Text(_) => None,
        }
    }

    /// Whether the clause names a pre-release, which lets pre-releases
    /// match the set it is in. `!=` never does.
    #[must_use]
    pub fn names_prerelease(&self) -> bool {
        match &self.value {
            _ if self.operator == Operator::NotEqual => false,
            Value::Version { version, .. } => version.is_prerelease(),
            Value::Text(text) => text
                .parse::<Version>()
                .is_ok_and(|version| version.is_prerelease()),
        }
    }

    /// Whether `candidate` satisfies the clause, pre-releases allowed.
    #[must_use]
    pub fn contains(&self, candidate: &Version) -> bool {
        let (version, wildcard) = match &self.value {
            Value::Version { version, wildcard } => (version, *wildcard),
            Value::Text(text) => return candidate.to_string() == *text,
        };
        match self.operator {
            Operator::Equal => equal(candidate, version, wildcard),
            Operator::NotEqual => !equal(candidate, version, wildcard),
            Operator::LessEqual => candidate.public() <= *version,
            Operator::GreaterEqual => candidate.public() >= *version,
            // `<V` takes no pre-release of V unless V is one: it is
            // `<V.dev0` then. "Of V" is read as `packaging` 26.4 reads it:
            // `2.2a1` is a pre-release of `2.2`, not of `2.2.post3`.
            Operator::Less if version.is_prerelease() => candidate.public() < *version,
            Operator::Less => candidate.public() < version.dev0(),
            // `>V` takes no post-release of V unless V is one, nor a local
            // version of V: of the versions above V with its release, only
            // those of another pre-release segment.
            Operator::Greater => {
                let public = candidate.public();
                public > *version
                    && (version.dev().is_some()
                        || version.is_postrelease()
                        || public.base() != version.base()
                        || public.pre() != version.pre())
            }
            Operator::Compatible => {
                let release = version.release();
                let prefix =
                    Version::from_release(version.epoch(), release[..release.len() - 1].to_vec());
                candidate.public() >= *version && equal(candidate, &prefix, true)
            }
            Operator::Arbitrary => false,
        }
    }

    /// Whether `text`, which may be no version, satisfies the clause, as
    /// markers compare: `===` as text, in any case; other operators as
    /// versions, when `text` is one.
    pub(crate) fn contains_text(&self, text: &str) -> Option<bool> {
        match &self.value {
            Value::Text(value) => Some(text.to_ascii_lowercase() == *value),
            Value::Version { .. } => text
                .parse::<Version>()
                .ok()
                .map(|version| self.contains(&version)),
        }
    }
}

/// `==` without its sense inverted: equality, or a prefix match with
/// `wildcard`.
fn equal(candidate: &Version, version: &Version, wildcard: bool) -> bool {
    if !wildcard {
        return if version.local().is_empty() {
            candidate.public() == *version
        } else {
            candidate == version
        };
    }
    // A release segment alone: the candidate's first segments, padded.
    let given = candidate.release();
    candidate.epoch() == version.epoch()
        && version
            .release()
            .iter()
            .enumerate()
            .all(|(index, wanted)| given.get(index).copied().unwrap_or(0) == *wanted)
}

impl FromStr for Specifier {
    type Err = Error;

    /// Parse a clause: an operator, optional whitespace, and a version.
    /// `.*` may end the version of `==` and `!=` only, after a release
    /// segment alone (as `packaging` has it); a local label may be given
    /// to `==` and `!=` only; `~=` needs two release segments; `===`
    /// takes any text without whitespace.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for a clause that breaks these rules.
    fn from_str(text: &str) -> Result<Self, Error> {
        let wrong = |what| Error::syntax("version specifier", text, what);
        let trimmed = text.trim_matches([' ', '\t']);
        let (operator, rest) = Operator::SPELLINGS
            .iter()
            .find_map(|(spelling, operator)| {
                trimmed.strip_prefix(spelling).map(|rest| (*operator, rest))
            })
            .ok_or_else(|| wrong("expected an operator"))?;
        let rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return Err(wrong("expected one version after the operator"));
        }
        if operator == Operator::Arbitrary {
            return Ok(Specifier {
                operator,
                value: Value::Text(rest.to_ascii_lowercase()),
            });
        }
        let (bare, wildcard) = match rest.strip_suffix(".*") {
            Some(bare) => (bare, true),
            None => (rest, false),
        };
        let version: Version = bare.parse()?;
        let matching = matches!(operator, Operator::Equal | Operator::NotEqual);
        // The specification forbids `.*` after a development release or a
        // local label; `packaging`, and so pip, after a pre- or
        // post-release too (its issue 563).
        let release_alone = version == version.base() && version.local().is_empty();
        if wildcard && !(matching && release_alone) {
            return Err(wrong(".* follows a release segment alone, of == or !="));
        }
        if !matching && !version.local().is_empty() {
            return Err(wrong("a local version is allowed with == and != only"));
        }
        if operator == Operator::Compatible && version.release().len() < 2 {
            return Err(wrong("~= needs a version of two release segments or more"));
        }
        Ok(Specifier {
            operator,
            value: Value::Version { version, wildcard },
        })
    }
}

impl fmt::Display for Specifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.operator.as_str())?;
        match &self.value {
            Value::Version { version, wildcard } => {
                write!(f, "{version}{}", if *wildcard { ".*" } else { "" })
            }
            Value::Text(text) => f.write_str(text),
        }
    }
}

/// A set of clauses, all of which a version must satisfy: what
/// `Requires-Python` and a requirement give.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Specifiers(Vec<Specifier>);

impl Specifiers {
    /// The clauses, in the order given.
    #[must_use]
    pub fn clauses(&self) -> &[Specifier] {
        &self.0
    }

    /// Whether `candidate` satisfies every clause. A pre-release does only
    /// when `prereleases` says so, or, with `None`, when a clause names a
    /// pre-release (the specification's "Handling of pre-releases").
    #[must_use]
    pub fn contains(&self, candidate: &Version, prereleases: Option<bool>) -> bool {
        let allowed = prereleases.unwrap_or_else(|| self.0.iter().any(Specifier::names_prerelease));
        (allowed || !candidate.is_prerelease())
            && self.0.iter().all(|clause| clause.contains(candidate))
    }

    /// The versions that satisfy the set, in the order given: pre-releases
    /// only if a clause names one, or if no other version satisfies it, as
    /// the specification asks of resolvers by default.
    #[must_use]
    pub fn filter<'a>(&self, versions: impl IntoIterator<Item = &'a Version>) -> Vec<&'a Version> {
        let matching: Vec<&Version> = versions
            .into_iter()
            .filter(|version| self.contains(version, Some(true)))
            .collect();
        let named = self.0.iter().any(Specifier::names_prerelease);
        if named || matching.iter().all(|version| version.is_prerelease()) {
            return matching;
        }
        matching
            .into_iter()
            .filter(|version| !version.is_prerelease())
            .collect()
    }
}

impl FromStr for Specifiers {
    type Err = Error;

    /// Parse clauses separated by commas, with optional whitespace around
    /// them and one comma allowed at the end (PEP 508, June 2024). Empty
    /// text is the set of no clause, which every final release satisfies.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for a clause that is empty or wrong.
    fn from_str(text: &str) -> Result<Self, Error> {
        let trimmed = text.trim_matches([' ', '\t']);
        if trimmed.is_empty() {
            return Ok(Specifiers::default());
        }
        let body = trimmed.strip_suffix(',').unwrap_or(trimmed);
        body.split(',')
            .map(|clause| {
                if clause.trim_matches([' ', '\t']).is_empty() {
                    Err(Error::syntax("version specifier", text, "an empty clause"))
                } else {
                    clause.parse()
                }
            })
            .collect::<Result<_, _>>()
            .map(Specifiers)
    }
}

impl fmt::Display for Specifiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let clauses: Vec<String> = self.0.iter().map(ToString::to_string).collect();
        f.write_str(&clauses.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn holds(specifier: &str, version: &str) -> bool {
        specifier
            .parse::<Specifier>()
            .unwrap()
            .contains(&v(version))
    }

    /// The examples of the specification's sections on each operator.
    #[test]
    fn the_specification_clauses() {
        let cases = [
            // Version matching, given 1.1.post1, 1.1a1 and 1.1.
            ("== 1.1", "1.1.post1", false),
            ("== 1.1.post1", "1.1.post1", true),
            ("== 1.1.*", "1.1.post1", true),
            ("== 1.1", "1.1a1", false),
            ("== 1.1a1", "1.1a1", true),
            ("== 1.1.*", "1.1a1", true),
            ("== 1.1", "1.1", true),
            ("== 1.1.0", "1.1", true),
            ("== 1.1.dev1", "1.1", false),
            ("== 1.1a1", "1.1", false),
            ("== 1.1.post1", "1.1", false),
            ("== 1.1.*", "1.1", true),
            // Version exclusion, given 1.1.post1.
            ("!= 1.1", "1.1.post1", true),
            ("!= 1.1.post1", "1.1.post1", false),
            ("!= 1.1.*", "1.1.post1", false),
            // Exclusive ordered comparison.
            (">1.7", "1.7.1", true),
            (">1.7", "1.7.0.post1", false),
            (">1.7.post2", "1.7.1", true),
            (">1.7.post2", "1.7.0.post3", true),
            (">1.7.post2", "1.7.0", false),
            (">1.7", "1.7+local", false),
            ("<1.7", "1.7rc1", false),
            ("<1.7rc1", "1.7b1", true),
            ("<1.7", "1.6.post1", true),
            // A local label in the clause is compared, else ignored.
            ("==1.0", "1.0+downstream1", true),
            ("==1.0+downstream1", "1.0+downstream1", true),
            ("==1.0+downstream1", "1.0+downstream2", false),
            ("==1.0+downstream1", "1.0", false),
            ("<=1.0", "1.0+x", true),
            (">=1.0", "1.0+x", true),
            // Arbitrary equality.
            ("===foobar", "1.0", false),
            ("===1.0", "1.0", true),
            ("===1.0", "1.0+downstream1", false),
            ("===1.0", "1.0.0", false),
        ];
        for (specifier, version, expected) in cases {
            assert_eq!(
                holds(specifier, version),
                expected,
                "{version} in {specifier}"
            );
        }
    }

    /// The specification's equivalent groups of compatible release clauses,
    /// against a spread of versions.
    #[test]
    fn compatible_releases_are_their_pairs() {
        let groups = [
            ("~= 2.2", ">= 2.2, == 2.*"),
            ("~= 1.4.5", ">= 1.4.5, == 1.4.*"),
            ("~= 2.2.post3", ">= 2.2.post3, == 2.*"),
            ("~= 1.4.5a4", ">= 1.4.5a4, == 1.4.*"),
            ("~= 2.2.0", ">= 2.2.0, == 2.2.*"),
            ("~= 1.4.5.0", ">= 1.4.5.0, == 1.4.5.*"),
            ("== 3.1.*", "~=3.1.0"),
        ];
        let versions = [
            "1.4",
            "1.4.4",
            "1.4.5a3",
            "1.4.5a4",
            "1.4.5",
            "1.4.5.0.1",
            "1.4.6",
            "1.5",
            "2.1",
            "2.2",
            "2.2.post2",
            "2.2.post3",
            "2.2.0.1",
            "2.3",
            "2.9.9",
            "3.0",
            "3.1",
            "3.1.4",
            "3.2.0",
        ];
        for (one, other) in groups {
            let (one, other): (Specifiers, Specifiers) =
                (one.parse().unwrap(), other.parse().unwrap());
            for version in versions {
                assert_eq!(
                    one.contains(&v(version), Some(true)),
                    other.contains(&v(version), Some(true)),
                    "{version} in {one} and {other}"
                );
            }
        }
    }

    /// The specification's closing examples.
    #[test]
    fn the_specification_examples() {
        let cases: [(&str, &[&str], &[&str]); 6] = [
            ("~=3.1", &["3.1", "3.9"], &["4.0", "3.0", "3.2a1"]),
            ("~=3.1.2", &["3.1.2", "3.1.9"], &["3.2.0", "3.1.1"]),
            ("~=3.1a1", &["3.1a1", "3.1", "3.9"], &["4.0", "3.0"]),
            (
                "== 3.1",
                &["3.1", "3.1.0"],
                &["3.1a1", "3.1.post1", "3.1.dev1", "3.1.1"],
            ),
            ("== 3.1.*", &["3.1", "3.1.9"], &["3.2", "3.0"]),
            (
                "~=3.1.0, != 3.1.3",
                &["3.1.0", "3.1.2", "3.1.4"],
                &["3.1.3", "3.2.0"],
            ),
        ];
        for (set, inside, outside) in cases {
            let set: Specifiers = set.parse().unwrap();
            for version in inside {
                assert!(set.contains(&v(version), None), "{version} in {set}");
            }
            for version in outside {
                assert!(!set.contains(&v(version), None), "{version} not in {set}");
            }
        }
    }

    #[test]
    fn pre_releases_come_only_when_named_or_alone() {
        let set: Specifiers = ">=1.0".parse().unwrap();
        assert!(!set.contains(&v("2.0a1"), None));
        assert!(set.contains(&v("2.0a1"), Some(true)));
        let named: Specifiers = ">=2.0a1".parse().unwrap();
        assert!(named.contains(&v("2.0b1"), None));
        let versions = [v("1.0"), v("2.0a1")];
        assert_eq!(set.filter(&versions), [&versions[0]]);
        let later: Specifiers = ">1.0".parse().unwrap();
        assert_eq!(later.filter(&versions), [&versions[1]]);
        assert!(!Specifiers::default().contains(&v("1.0a1"), None));
        assert!(Specifiers::default().contains(&v("1.0"), None));
    }

    #[test]
    fn clauses_and_sets_print_normalized() {
        let set: Specifiers = " ~= 0.9, >= 1.0, != 1.3.4.*, < 2.0 ,".parse().unwrap();
        assert_eq!(set.to_string(), "~=0.9,>=1.0,!=1.3.4.*,<2.0");
        assert_eq!(
            "===FooBar".parse::<Specifier>().unwrap().to_string(),
            "===foobar"
        );
        assert_eq!(
            "==1.0.POST1".parse::<Specifier>().unwrap().to_string(),
            "==1.0.post1"
        );
    }

    #[test]
    fn bad_clauses_are_refused() {
        for text in [
            "",
            "1.0",
            "~=1",
            "~=1.0.*",
            ">=1.0.*",
            "==1.0.dev1.*",
            "==1.0a1.*",
            "!=1.0.post1.*",
            "==1.0+foo1.*",
            ">=1.0+local",
            "~=1.0+local",
            "<1.0+local",
            "== 1.0 1",
            "=>1.0",
            "=1.0",
            "==",
            "===",
            "== foo",
        ] {
            assert!(text.parse::<Specifier>().is_err(), "{text:?}");
        }
        for text in [",", ">=1,,<2", ">=1,,", ",>=1"] {
            assert!(text.parse::<Specifiers>().is_err(), "{text:?}");
        }
    }
}
