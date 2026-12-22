//! Dependency specifiers (PEP 508): `name [extras] specifiers ; marker`,
//! or `name [extras] @ url ; marker`.

use std::fmt;
use std::str::FromStr;

use crate::Error;
use crate::marker::{Environment, Marker};
use crate::name::is_valid_name;
use crate::specifier::Specifiers;

/// What a requirement asks of the project's version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VersionOrUrl {
    /// Versions satisfying these clauses, possibly none.
    Specifiers(Specifiers),
    /// The file at this URL, a direct reference.
    Url(String),
}

/// A requirement on another project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requirement {
    /// The project's name as written; [`crate::normalize_name`] gives
    /// the one to look up.
    pub name: String,
    /// The extras asked for, as written.
    pub extras: Vec<String>,
    /// The versions it takes, or a URL.
    pub version_or_url: VersionOrUrl,
    /// When it applies; always without one.
    pub marker: Option<Marker>,
}

impl Requirement {
    /// Whether the requirement applies in `environment`.
    #[must_use]
    pub fn applies(&self, environment: &Environment) -> bool {
        self.marker
            .as_ref()
            .is_none_or(|marker| marker.evaluate(environment))
    }
}

/// Whether `byte` may be in the version part of a clause (the grammar's
/// `version`) or be its operator.
fn in_clauses(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'_'
                | b'.'
                | b'*'
                | b'+'
                | b'!'
                | b'<'
                | b'>'
                | b'='
                | b'~'
                | b','
                | b' '
                | b'\t'
        )
}

impl FromStr for Requirement {
    type Err = Error;

    /// Parse a requirement by the grammar of PEP 508: spaces and tabs
    /// around its parts, clauses in parentheses or not, a URL ended by
    /// whitespace before its marker.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for text that is no requirement, with a
    /// name, an extra, a clause or a marker that is wrong.
    fn from_str(text: &str) -> Result<Self, Error> {
        let wrong = |what| Error::syntax("requirement", text, what);
        let blank = |byte: u8| byte == b' ' || byte == b'\t';
        let body = text.trim_matches([' ', '\t']);
        let identifier = |rest: &str| {
            rest.bytes()
                .take_while(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                })
                .count()
        };
        let length = identifier(body);
        let name = &body[..length];
        if !is_valid_name(name) {
            return Err(wrong("expected a project name"));
        }
        let mut rest = body[length..].trim_start_matches([' ', '\t']);
        let mut extras = Vec::new();
        if let Some(after) = rest.strip_prefix('[') {
            let Some(end) = after.find(']') else {
                return Err(wrong("expected ']' after the extras"));
            };
            let list = after[..end].trim_matches([' ', '\t']);
            if !list.is_empty() {
                for extra in list.split(',') {
                    let extra = extra.trim_matches([' ', '\t']);
                    if !is_valid_name(extra) {
                        return Err(wrong("expected extra names separated by commas"));
                    }
                    extras.push(extra.to_string());
                }
            }
            rest = after[end + 1..].trim_start_matches([' ', '\t']);
        }
        let version_or_url;
        if let Some(after) = rest.strip_prefix('@') {
            let after = after.trim_start_matches([' ', '\t']);
            let end = after.bytes().position(blank).unwrap_or(after.len());
            let url = &after[..end];
            // A URI reference, which may be relative (RFC 3986).
            if url.is_empty() {
                return Err(wrong("expected a URL after '@'"));
            }
            version_or_url = VersionOrUrl::Url(url.to_string());
            rest = &after[end..];
            if !rest.is_empty() && !rest.trim_start_matches([' ', '\t']).starts_with(';') {
                return Err(wrong("expected ';' and a marker after the URL"));
            }
        } else {
            let (clauses, after) = if let Some(inner) = rest.strip_prefix('(') {
                let Some(end) = inner.find(')') else {
                    return Err(wrong("expected ')' after the clauses"));
                };
                (&inner[..end], &inner[end + 1..])
            } else {
                let end = rest
                    .bytes()
                    .position(|byte| !in_clauses(byte))
                    .unwrap_or(rest.len());
                rest.split_at(end)
            };
            version_or_url = VersionOrUrl::Specifiers(clauses.parse()?);
            rest = after;
        }
        let rest = rest.trim_start_matches([' ', '\t']);
        let marker = match rest.strip_prefix(';') {
            Some(marker) => Some(marker.parse()?),
            None if rest.is_empty() => None,
            None => return Err(wrong("expected clauses, a URL or ';' and a marker")),
        };
        Ok(Requirement {
            name: name.to_string(),
            extras,
            version_or_url,
            marker,
        })
    }
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if !self.extras.is_empty() {
            write!(f, "[{}]", self.extras.join(","))?;
        }
        match &self.version_or_url {
            VersionOrUrl::Specifiers(clauses) => write!(f, "{clauses}")?,
            VersionOrUrl::Url(url) => write!(f, " @ {url}")?,
        }
        if let Some(marker) = &self.marker {
            let space = if matches!(self.version_or_url, VersionOrUrl::Url(_)) {
                " "
            } else {
                ""
            };
            write!(f, "{space}; {marker}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requirement(text: &str) -> Requirement {
        text.parse()
            .unwrap_or_else(|error| panic!("{text:?}: {error}"))
    }

    /// The specification's examples and its test program's list, each
    /// with how it reads.
    #[test]
    fn the_specification_requirements() {
        for (given, read) in [
            (
                r#"requests [security,tests] >= 2.8.1, == 2.8.* ; python_version < "3.7""#,
                r#"requests[security,tests]>=2.8.1,==2.8.*; python_version < "3.7""#,
            ),
            (
                "pip @ https://github.com/pypa/pip/archive/1.3.1.zip#sha1=da9234ee9982d4bbb3c72346a6de940a148ea686",
                "pip @ https://github.com/pypa/pip/archive/1.3.1.zip#sha1=da9234ee9982d4bbb3c72346a6de940a148ea686",
            ),
            ("A", "A"),
            ("A.B-C_D", "A.B-C_D"),
            ("aa", "aa"),
            ("name", "name"),
            ("name<=1", "name<=1"),
            ("name>=3", "name>=3"),
            ("name>=3,", "name>=3"),
            ("name>=3,<2", "name>=3,<2"),
            ("name@http://foo.com", "name @ http://foo.com"),
            (
                "name [fred,bar] @ http://foo.com ; python_version=='2.7'",
                r#"name[fred,bar] @ http://foo.com ; python_version == "2.7""#,
            ),
            (
                "name[quux, strange];python_version<'2.7' and platform_version=='2'",
                r#"name[quux,strange]; python_version < "2.7" and platform_version == "2""#,
            ),
            (
                "name; os_name=='a' or os_name=='b'",
                r#"name; os_name == "a" or os_name == "b""#,
            ),
            (
                "name; (os_name=='a' or os_name=='b') and os_name=='c'",
                r#"name; (os_name == "a" or os_name == "b") and os_name == "c""#,
            ),
            (
                "pywin32; sys_platform == \"win32\"",
                r#"pywin32; sys_platform == "win32""#,
            ),
            ("name (>=1.0, <2)", "name>=1.0,<2"),
            ("name[]", "name"),
            ("\tname ===foo ", "name===foo"),
        ] {
            assert_eq!(requirement(given).to_string(), read, "{given:?}");
        }
        // A URL runs to whitespace: `;` and quotes are characters of URLs.
        assert_eq!(
            requirement("name @ http://foo.com;os_name=='a'").version_or_url,
            VersionOrUrl::Url("http://foo.com;os_name=='a'".into())
        );
        let parsed = requirement(
            "pip @ git+https://github.com/pypa/pip.git@1.3.1#7921be1537eac1e97bc40179a57f0349c2aee67d",
        );
        assert_eq!(
            parsed.version_or_url,
            VersionOrUrl::Url("git+https://github.com/pypa/pip.git@1.3.1#7921be1537eac1e97bc40179a57f0349c2aee67d".into())
        );
    }

    #[test]
    fn a_marker_decides_where_it_applies() {
        let environment = Environment {
            sys_platform: Some("linux".into()),
            ..Environment::default()
        };
        assert!(!requirement("pywin32; sys_platform == 'win32'").applies(&environment));
        assert!(requirement("pywin32").applies(&environment));
    }

    /// Lines of core metadata as projects publish them.
    #[test]
    fn requirements_as_published() {
        for (given, read) in [
            (
                "ruff>=0.6.2; extra == \"all\"",
                r#"ruff>=0.6.2; extra == "all""#,
            ),
            ("idna<4,>=2.5", "idna<4,>=2.5"),
            (
                "typing-extensions>=4.6.0; python_version < \"3.13\"",
                r#"typing-extensions>=4.6.0; python_version < "3.13""#,
            ),
            (
                "PySocks!=1.5.7,>=1.5.6; extra == \"socks\"",
                r#"PySocks!=1.5.7,>=1.5.6; extra == "socks""#,
            ),
            (
                "importlib-metadata (>=1.6.0) ; python_version < \"3.8\"",
                r#"importlib-metadata>=1.6.0; python_version < "3.8""#,
            ),
            (
                "colorama; platform_system == \"Windows\"",
                r#"colorama; platform_system == "Windows""#,
            ),
        ] {
            assert_eq!(requirement(given).to_string(), read, "{given:?}");
        }
    }

    #[test]
    fn non_requirements_are_refused() {
        for text in [
            "",
            "-name",
            "name-",
            "name[",
            "name[a b]",
            "name[a,]",
            "name[,a]",
            "name >= 1.0 extra",
            "name @",
            "name @ http://foo.com ;os_name=='a'x",
            "name @ http://foo.com extra",
            "name (>=1.0",
            "name >=",
            "name ; ",
            "name ; os_name",
            "name == 1.0 ; os-name == 'posix'",
            "name >= 1.0 or",
            "na me",
            "name ~= 1",
        ] {
            assert!(
                matches!(text.parse::<Requirement>(), Err(Error::Syntax { .. })),
                "{text:?}"
            );
        }
    }
}
