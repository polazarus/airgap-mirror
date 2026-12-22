//! Environment markers (the dependency specifiers specification, PEP
//! 508, as amended in January 2026): parsing, and evaluation against an
//! environment some of whose values may be unknown.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use crate::Error;
use crate::name::normalize_name;
use crate::specifier::{Operator, Specifier};

/// How deep parentheses may nest: the parser recurses into them.
const MAX_DEPTH: usize = 32;

/// A marker field, and how its values compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    OsName,
    SysPlatform,
    PlatformMachine,
    PlatformPythonImplementation,
    PlatformRelease,
    PlatformSystem,
    PlatformVersion,
    PythonVersion,
    PythonFullVersion,
    ImplementationName,
    ImplementationVersion,
    Extra,
    Extras,
    DependencyGroups,
}

/// How a field's values compare (the specification's "Marker field
/// types", as `packaging` 26.4 reads them: `platform_version` is a
/// string, `platform_release` a version).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    String,
    Version,
    Extra,
    Set,
}

impl Field {
    const ALL: [(&'static str, Field); 14] = [
        ("os_name", Field::OsName),
        ("sys_platform", Field::SysPlatform),
        ("platform_machine", Field::PlatformMachine),
        (
            "platform_python_implementation",
            Field::PlatformPythonImplementation,
        ),
        ("platform_release", Field::PlatformRelease),
        ("platform_system", Field::PlatformSystem),
        ("platform_version", Field::PlatformVersion),
        ("python_version", Field::PythonVersion),
        ("python_full_version", Field::PythonFullVersion),
        ("implementation_name", Field::ImplementationName),
        ("implementation_version", Field::ImplementationVersion),
        ("extra", Field::Extra),
        ("extras", Field::Extras),
        ("dependency_groups", Field::DependencyGroups),
    ];

    /// The names before PEP 508 that `packaging`, and so pip, still
    /// reads.
    const ALIASES: [(&'static str, Field); 6] = [
        ("os.name", Field::OsName),
        ("sys.platform", Field::SysPlatform),
        ("platform.version", Field::PlatformVersion),
        ("platform.machine", Field::PlatformMachine),
        (
            "platform.python_implementation",
            Field::PlatformPythonImplementation,
        ),
        ("python_implementation", Field::PlatformPythonImplementation),
    ];

    fn name(self) -> &'static str {
        Field::ALL
            .iter()
            .find(|(_, field)| *field == self)
            .map_or("", |(name, _)| name)
    }

    fn kind(self) -> Kind {
        match self {
            Field::PythonVersion
            | Field::PythonFullVersion
            | Field::ImplementationVersion
            | Field::PlatformRelease => Kind::Version,
            Field::Extra => Kind::Extra,
            Field::Extras | Field::DependencyGroups => Kind::Set,
            _ => Kind::String,
        }
    }
}

/// The values a marker is evaluated against. A field left `None` is
/// unknown, as a field of a target matrix that no target fixes: any
/// comparison with it holds, which, as markers have no negation of their
/// own, makes a marker hold whenever some value of it would.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Environment {
    /// `os_name`: `posix`, `nt`.
    pub os_name: Option<String>,
    /// `sys_platform`: `linux`, `darwin`, `win32`.
    pub sys_platform: Option<String>,
    /// `platform_machine`: `x86_64`, `aarch64`, `arm64`, `AMD64`.
    pub platform_machine: Option<String>,
    /// `platform_python_implementation`: `CPython`, `PyPy`.
    pub platform_python_implementation: Option<String>,
    /// `platform_release`.
    pub platform_release: Option<String>,
    /// `platform_system`: `Linux`, `Darwin`, `Windows`.
    pub platform_system: Option<String>,
    /// `platform_version`.
    pub platform_version: Option<String>,
    /// `python_version`: `3.12`.
    pub python_version: Option<String>,
    /// `python_full_version`: `3.12.4`.
    pub python_full_version: Option<String>,
    /// `implementation_name`: `cpython`, `pypy`.
    pub implementation_name: Option<String>,
    /// `implementation_version`.
    pub implementation_version: Option<String>,
    /// The extras asked for, normalized: what `extra == "x"` and `"x" in
    /// extras` look in.
    pub extras: BTreeSet<String>,
    /// The dependency groups asked for, normalized (lock files only).
    pub dependency_groups: BTreeSet<String>,
}

impl Environment {
    /// The value of a field of the string kinds.
    fn value(&self, field: Field) -> Option<&str> {
        match field {
            Field::OsName => self.os_name.as_deref(),
            Field::SysPlatform => self.sys_platform.as_deref(),
            Field::PlatformMachine => self.platform_machine.as_deref(),
            Field::PlatformPythonImplementation => self.platform_python_implementation.as_deref(),
            Field::PlatformRelease => self.platform_release.as_deref(),
            Field::PlatformSystem => self.platform_system.as_deref(),
            Field::PlatformVersion => self.platform_version.as_deref(),
            Field::PythonVersion => self.python_version.as_deref(),
            Field::PythonFullVersion => self.python_full_version.as_deref(),
            Field::ImplementationName => self.implementation_name.as_deref(),
            Field::ImplementationVersion => self.implementation_version.as_deref(),
            Field::Extra | Field::Extras | Field::DependencyGroups => None,
        }
    }
}

/// A comparison's operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Compare(Operator),
    In,
    NotIn,
}

/// One side of a comparison.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Side {
    Field(Field),
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    Compare { left: Side, op: Op, right: Side },
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
}

/// An environment marker: comparisons joined by `and` and `or`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marker(Node);

impl Marker {
    /// Whether the marker holds in `environment`.
    #[must_use]
    pub fn evaluate(&self, environment: &Environment) -> bool {
        evaluate(&self.0, environment)
    }
}

fn evaluate(node: &Node, environment: &Environment) -> bool {
    match node {
        Node::And(left, right) => evaluate(left, environment) && evaluate(right, environment),
        Node::Or(left, right) => evaluate(left, environment) || evaluate(right, environment),
        Node::Compare { left, op, right } => compare(left, *op, right, environment),
    }
}

/// One comparison. The parser leaves exactly one side a field.
fn compare(left: &Side, op: Op, right: &Side, environment: &Environment) -> bool {
    let (field, text, field_left) = match (left, right) {
        (Side::Field(field), Side::Text(text)) => (*field, text.as_str(), true),
        (Side::Text(text), Side::Field(field)) => (*field, text.as_str(), false),
        _ => return false,
    };
    match field.kind() {
        // No extra asked for: `extra` is the empty string, as in
        // `packaging`.
        Kind::Extra if environment.extras.is_empty() => {
            let (left, right) = if field_left { ("", text) } else { (text, "") };
            compare_values(Kind::String, left, op, right)
        }
        Kind::Extra => {
            // Membership of the extras asked for; other operators are not
            // defined, and false.
            let inside = normalize_name(text).is_ok_and(|name| environment.extras.contains(&name));
            match op {
                Op::Compare(Operator::Equal) => inside,
                Op::Compare(Operator::NotEqual) => !inside,
                _ => false,
            }
        }
        Kind::Set => {
            let set = if field == Field::Extras {
                &environment.extras
            } else {
                &environment.dependency_groups
            };
            let inside = !field_left && normalize_name(text).is_ok_and(|name| set.contains(&name));
            match op {
                Op::In => !field_left && inside,
                Op::NotIn => !field_left && !inside,
                Op::Compare(_) => false,
            }
        }
        kind => {
            let Some(value) = environment.value(field) else {
                // The patch release a target leaves open: some patch release
                // of its version makes it hold, as for `requires-python`.
                if matches!(
                    field,
                    Field::PythonFullVersion | Field::ImplementationVersion
                ) && let Some(minor) = environment.python_version.as_deref()
                {
                    return (0..=40).any(|patch| {
                        let value = format!("{minor}.{patch}");
                        let (left, right) = if field_left {
                            (value.as_str(), text)
                        } else {
                            (text, value.as_str())
                        };
                        compare_values(kind, left, op, right)
                    });
                }
                // Unknown otherwise: some value would make it hold.
                return true;
            };
            let (left, right) = if field_left {
                (value, text)
            } else {
                (text, value)
            };
            compare_values(kind, left, op, right)
        }
    }
}

/// A comparison of two known values of a field of `kind`. Where the
/// specification lets tools choose, the choice is `packaging` 26.4's, as
/// pip installs by it: a version field compares as the clause `op right`
/// holding `left`, false when `left` is no version, and as strings when
/// the clause is none; strings compare with `>=` and `<=` as `==`, `<`
/// and `>` false, `~=` and `===` as `==`; `in` and `not in` are substrings,
/// for versions too.
fn compare_values(kind: Kind, left: &str, op: Op, right: &str) -> bool {
    match op {
        Op::In => right.contains(left),
        Op::NotIn => !right.contains(left),
        Op::Compare(operator) => {
            if kind == Kind::Version
                && let Ok(clause) = format!("{}{right}", operator.as_str()).parse::<Specifier>()
            {
                return clause.contains_text(left).unwrap_or(false);
            }
            match operator {
                Operator::NotEqual => left != right,
                Operator::Less | Operator::Greater => false,
                _ => left == right,
            }
        }
    }
}

impl FromStr for Marker {
    type Err = Error;

    /// Parse a marker: comparisons of a field and a quoted string, with
    /// `and` binding tighter than `or`, and parentheses. Python's chained
    /// comparisons are not markers; a field the specification does not
    /// define, or a comparison of two strings or two fields, is refused.
    /// Parentheses nest 32 deep at most.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for text that is no marker.
    fn from_str(text: &str) -> Result<Self, Error> {
        let mut parser = Parser { text, at: 0 };
        let node = parser.or(0)?;
        parser.space();
        if parser.at != text.len() {
            return Err(parser.error("expected 'and', 'or' or the end"));
        }
        Ok(Marker(node))
    }
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn error(&self, what: &'static str) -> Error {
        Error::syntax("marker", self.text, what)
    }

    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    /// Skip spaces and tabs.
    fn space(&mut self) {
        let rest = self.rest();
        self.at += rest.len() - rest.trim_start_matches([' ', '\t']).len();
    }

    /// Take the keyword `word` if it is next, whole.
    fn keyword(&mut self, word: &str) -> bool {
        let rest = self.rest();
        let whole = rest.strip_prefix(word).is_some_and(|after| {
            !after
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if whole {
            self.at += word.len();
        }
        whole
    }

    fn or(&mut self, depth: usize) -> Result<Node, Error> {
        let mut node = self.and(depth)?;
        loop {
            let start = self.at;
            self.space();
            if !self.keyword("or") {
                self.at = start;
                return Ok(node);
            }
            node = Node::Or(Box::new(node), Box::new(self.and(depth)?));
        }
    }

    fn and(&mut self, depth: usize) -> Result<Node, Error> {
        let mut node = self.expression(depth)?;
        loop {
            let start = self.at;
            self.space();
            if !self.keyword("and") {
                self.at = start;
                return Ok(node);
            }
            node = Node::And(Box::new(node), Box::new(self.expression(depth)?));
        }
    }

    fn expression(&mut self, depth: usize) -> Result<Node, Error> {
        self.space();
        if self.rest().starts_with('(') {
            if depth == MAX_DEPTH {
                return Err(self.error("parentheses nest too deep"));
            }
            self.at += 1;
            let node = self.or(depth + 1)?;
            self.space();
            if !self.rest().starts_with(')') {
                return Err(self.error("expected ')'"));
            }
            self.at += 1;
            return Ok(node);
        }
        let left = self.side()?;
        let op = self.operator()?;
        let right = self.side()?;
        match (&left, &right) {
            (Side::Field(_), Side::Text(_)) | (Side::Text(_), Side::Field(_)) => {
                Ok(Node::Compare { left, op, right })
            }
            (Side::Text(_), Side::Text(_)) => Err(self.error("a comparison of no field")),
            (Side::Field(_), Side::Field(_)) => Err(self.error("a comparison of two fields")),
        }
    }

    /// A field or a quoted string.
    fn side(&mut self) -> Result<Side, Error> {
        self.space();
        let rest = self.rest();
        if let Some(quote) = rest
            .chars()
            .next()
            .filter(|quote| matches!(quote, '"' | '\''))
        {
            let Some(end) = rest[1..].find(quote) else {
                return Err(self.error("a string without its closing quote"));
            };
            let text = rest[1..=end].to_string();
            self.at += end + 2;
            return Ok(Side::Text(text));
        }
        let length = rest
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
            .count();
        let name = &rest[..length];
        let Some((_, field)) = Field::ALL
            .iter()
            .chain(&Field::ALIASES)
            .find(|(known, _)| *known == name)
        else {
            return Err(
                self.error("expected a marker field the specification defines, or a quoted string")
            );
        };
        self.at += length;
        Ok(Side::Field(*field))
    }

    fn operator(&mut self) -> Result<Op, Error> {
        self.space();
        if let Some((spelling, operator)) = Operator::SPELLINGS
            .iter()
            .find(|(spelling, _)| self.rest().starts_with(spelling))
        {
            self.at += spelling.len();
            return Ok(Op::Compare(*operator));
        }
        if self.keyword("in") {
            return Ok(Op::In);
        }
        let start = self.at;
        if self.keyword("not") {
            let before = self.at;
            self.space();
            if self.at > before && self.keyword("in") {
                return Ok(Op::NotIn);
            }
        }
        self.at = start;
        Err(self.error("expected a comparison operator, 'in' or 'not in'"))
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Side::Field(field) => f.write_str(field.name()),
            Side::Text(text) if text.contains('"') => write!(f, "'{text}'"),
            Side::Text(text) => write!(f, "\"{text}\""),
        }
    }
}

impl fmt::Display for Node {
    /// The marker with single spaces, double quotes where they can be,
    /// and parentheses only where an `or` is inside an `and`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let operand = |f: &mut fmt::Formatter<'_>, node: &Node| match node {
            Node::Or(..) => write!(f, "({node})"),
            _ => write!(f, "{node}"),
        };
        match self {
            Node::Compare { left, op, right } => {
                let op = match op {
                    Op::Compare(operator) => operator.as_str(),
                    Op::In => "in",
                    Op::NotIn => "not in",
                };
                write!(f, "{left} {op} {right}")
            }
            Node::And(left, right) => {
                operand(f, left)?;
                f.write_str(" and ")?;
                operand(f, right)
            }
            Node::Or(left, right) => write!(f, "{left} or {right}"),
        }
    }
}

impl fmt::Display for Marker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(text: &str) -> Marker {
        text.parse()
            .unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    fn linux_312() -> Environment {
        Environment {
            os_name: Some("posix".into()),
            sys_platform: Some("linux".into()),
            platform_machine: Some("x86_64".into()),
            platform_python_implementation: Some("CPython".into()),
            platform_release: Some("6.12.0-amd64".into()),
            platform_system: Some("Linux".into()),
            platform_version: Some("#1 SMP PREEMPT_DYNAMIC Debian 6.12.1-1".into()),
            python_version: Some("3.12".into()),
            python_full_version: Some("3.12.4".into()),
            implementation_name: Some("cpython".into()),
            implementation_version: Some("3.12.4".into()),
            extras: BTreeSet::new(),
            dependency_groups: BTreeSet::new(),
        }
    }

    /// The precedence cases of the specification's test program, printed
    /// with the parentheses that show how they were read.
    #[test]
    fn and_binds_tighter_than_or() {
        for (given, read) in [
            (
                "os_name=='a' or os_name=='b'",
                r#"os_name == "a" or os_name == "b""#,
            ),
            (
                "os_name=='a' and os_name=='b' or os_name=='c'",
                r#"os_name == "a" and os_name == "b" or os_name == "c""#,
            ),
            (
                "os_name=='a' and (os_name=='b' or os_name=='c')",
                r#"os_name == "a" and (os_name == "b" or os_name == "c")"#,
            ),
            (
                "os_name=='a' or os_name=='b' and os_name=='c'",
                r#"os_name == "a" or os_name == "b" and os_name == "c""#,
            ),
            (
                "(os_name=='a' or os_name=='b') and os_name=='c'",
                r#"(os_name == "a" or os_name == "b") and os_name == "c""#,
            ),
        ] {
            assert_eq!(marker(given).to_string(), read, "{given}");
        }
        let environment = Environment {
            os_name: Some("c".into()),
            ..Environment::default()
        };
        assert!(marker("os_name=='a' and os_name=='b' or os_name=='c'").evaluate(&environment));
        assert!(!marker("os_name=='a' and (os_name=='b' or os_name=='c')").evaluate(&environment));
    }

    /// The specification's examples of each operator and of composition.
    #[test]
    fn the_specification_comparisons() {
        let environment = linux_312();
        for (text, expected) in [
            (r#"sys_platform == "win32""#, false),
            (r#"sys_platform != "win32""#, true),
            (r#"python_version > "3.10""#, true),
            (r#"python_version >= "3.10""#, true),
            (r#"python_version < "3.10""#, false),
            (r#"python_version <= "3.10""#, false),
            (r#"python_version ~= "3""#, false),
            (r#"python_version ~= "3.1""#, true),
            (r#"implementation_version === "not.a.valid.version""#, false),
            (r#""SMP" in platform_version"#, true),
            (r#""SMP" not in platform_version"#, false),
            (
                r#"sys_platform == "ios" or sys_platform == "darwin""#,
                false,
            ),
            (
                r#"sys_platform == "linux" and "SMP" in platform_version"#,
                true,
            ),
            (
                r#"sys_platform == "darwin" and platform_release >= "12""#,
                false,
            ),
            (r#""3.10" < python_version"#, true),
            (r#"python_full_version >= "3.12.4""#, true),
            (r#"python_full_version < "3.12.4rc1""#, false),
            // Versions compare as versions, not text.
            (r#"python_version > "3.9""#, true),
            (r#"python_version == "3.12.*""#, true),
            // Strings: >= and <= are ==, < and > false.
            (r#"sys_platform >= "linux""#, true),
            (r#"sys_platform > "a""#, false),
            (r#"sys_platform ~= "linux""#, true),
            (r#"sys_platform === "linux""#, true),
            // Containment is of substrings, versions too.
            (r#""3" in python_version"#, true),
            // A version clause on no version is false.
            (r#"python_version != "linux""#, true),
            (r#""linux" != python_version"#, false),
            // No version: platform_release compares as a string.
            (r#"platform_release >= "6.12.0-amd64""#, true),
            (r#"platform_release > "1""#, false),
            ("platform_release == '6.12.0-amd64'", true),
        ] {
            assert_eq!(marker(text).evaluate(&environment), expected, "{text}");
        }
    }

    #[test]
    fn extras_and_groups() {
        let mut environment = linux_312();
        environment.extras.insert("security".into());
        environment.dependency_groups.insert("test".into());
        for (text, expected) in [
            ("extra == 'security'", true),
            ("extra == 'Security'", true),
            ("'security' == extra", true),
            ("extra == 'tests'", false),
            ("extra != 'tests'", true),
            ("extra != 'security'", false),
            ("extra in 'security'", false),
            ("'security' in extras", true),
            ("'tests' not in extras", true),
            ("'TEST' in dependency_groups", true),
            ("extras == 'security'", false),
        ] {
            assert_eq!(marker(text).evaluate(&environment), expected, "{text}");
        }
    }

    #[test]
    fn an_open_patch_release_holds_when_some_patch_makes_it_hold() {
        let mut environment = linux_312();
        environment.python_full_version = None;
        environment.implementation_version = None;
        environment.platform_release = None;
        for (text, expected) in [
            ("python_full_version < '3.11'", false),
            ("python_full_version < '3.12.4'", true),
            ("python_full_version >= '3.12.4'", true),
            ("python_full_version == '3.12.*'", true),
            ("python_full_version < '3.12.0rc1'", false),
            ("'3.13' <= python_full_version", false),
            ("implementation_version >= '3.13'", false),
            ("platform_release >= '7'", true),
        ] {
            assert_eq!(marker(text).evaluate(&environment), expected, "{text}");
        }
    }

    #[test]
    fn old_names_and_no_extra() {
        let environment = linux_312();
        assert!(
            marker("os.name == 'posix' and python_implementation == 'CPython'")
                .evaluate(&environment)
        );
        assert!(
            marker("sys.platform == 'linux' and platform.machine == 'x86_64'")
                .evaluate(&environment)
        );
        // No extra asked for is the empty name.
        assert!(marker("extra == ''").evaluate(&environment));
        assert!(!marker("extra == 'x'").evaluate(&environment));
    }

    #[test]
    fn unknown_fields_hold_either_way() {
        let environment = Environment {
            sys_platform: Some("linux".into()),
            ..Environment::default()
        };
        assert!(marker("platform_machine == 'arm64'").evaluate(&environment));
        assert!(marker("platform_machine != 'arm64'").evaluate(&environment));
        assert!(
            !marker("sys_platform == 'win32' and platform_machine == 'x'").evaluate(&environment)
        );
    }

    #[test]
    fn non_markers_are_refused() {
        let deep = format!("{}os_name == 'a'{}", "(".repeat(33), ")".repeat(33));
        assert!(
            format!("{}os_name == 'a'{}", "(".repeat(32), ")".repeat(32))
                .parse::<Marker>()
                .is_ok()
        );
        for text in [
            "",
            "os_name",
            "os_name ==",
            "os_name = 'a'",
            "'a' == 'b'",
            "os_name == sys_platform",
            "os-name == 'posix'",
            "'3.4' < python_version < '3.9'",
            "os_name == 'a",
            "(os_name == 'a'",
            "os_name == 'a')",
            "os_name == 'a' and",
            "os_name == 'a' andos_name == 'b'",
            "'a' notin extras",
            "'a' not  in_ extras",
            &deep,
        ] {
            assert!(
                matches!(
                    text.parse::<Marker>(),
                    Err(Error::Syntax { kind: "marker", .. })
                ),
                "{text:?}"
            );
        }
    }

    #[test]
    fn spacing_and_quotes() {
        assert_eq!(
            marker("\t'a\"b'  not\t in platform_version and(os_name=='x')").to_string(),
            r#"'a"b' not in platform_version and os_name == "x""#
        );
        assert_eq!(
            marker("python_version=='3.12'and os_name=='a'").to_string(),
            r#"python_version == "3.12" and os_name == "a""#
        );
    }
}
