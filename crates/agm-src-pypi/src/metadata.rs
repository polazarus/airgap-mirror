//! Core metadata, as a wheel's `<file>.metadata` gives it (PEP 658; the
//! core metadata specification, versions 1.0 to 2.5).
//!
//! The format is email headers: `Name: value` lines, a line starting with
//! whitespace continuing the one before, and a body after the first empty
//! line, the description, which is not read.

use crate::Error;

/// The highest major version of core metadata this reader knows: the
/// specification asks a reader to refuse a higher one.
const MAJOR: u32 = 2;

/// The fields of core metadata that resolving dependencies needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreMetadata {
    /// `Metadata-Version`, e.g. `2.1`.
    pub metadata_version: String,
    /// `Name`, as the project spells it.
    pub name: String,
    /// `Version`.
    pub version: String,
    /// `Requires-Python`.
    pub requires_python: Option<String>,
    /// Every `Requires-Dist`, in order.
    pub requires_dist: Vec<String>,
    /// Every `Provides-Extra`, in order.
    pub provides_extra: Vec<String>,
    /// Every `Dynamic` (metadata 2.2): fields a build may still change.
    pub dynamic: Vec<String>,
}

/// Parse core metadata.
///
/// Header names are case-insensitive. `Metadata-Version`, `Name` and
/// `Version` are required, once each, and so is `Requires-Python` at most
/// once; the others above may repeat. Other headers are skipped. A
/// `Metadata-Version` above 2.x is refused.
///
/// # Errors
/// Returns [`Error::Metadata`] for a line that is not a header, or a
/// continuation with nothing to continue, [`Error::MissingField`] for a
/// required header missing, and [`Error::Field`] for one repeated or a
/// bad `Metadata-Version`.
pub fn parse_core_metadata(text: &str) -> Result<CoreMetadata, Error> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            let Some((_, value)) = headers.last_mut() else {
                return Err(Error::Metadata {
                    line: number + 1,
                    what: "a continuation with no header before it",
                });
            };
            value.push('\n');
            value.push_str(line.trim());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(Error::Metadata {
                line: number + 1,
                what: "expected <name>: <value>",
            });
        };
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Err(Error::Metadata {
                line: number + 1,
                what: "a header name with no text or with spaces",
            });
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let mut metadata = CoreMetadata::default();
    let mut seen = [false; 4];
    // A header given once at most: its slot in `seen`, then its value.
    let once = |seen: &mut [bool; 4], index: usize, name: &str| {
        if seen[index] {
            return Err(Error::wrong(name, "given twice"));
        }
        seen[index] = true;
        Ok(())
    };
    for (name, value) in headers {
        match name.as_str() {
            "metadata-version" => {
                once(&mut seen, 0, "Metadata-Version")?;
                metadata.metadata_version = value;
            }
            "name" => {
                once(&mut seen, 1, "Name")?;
                metadata.name = value;
            }
            "version" => {
                once(&mut seen, 2, "Version")?;
                metadata.version = value;
            }
            "requires-python" => {
                once(&mut seen, 3, "Requires-Python")?;
                metadata.requires_python = Some(value);
            }
            "requires-dist" => metadata.requires_dist.push(value),
            "provides-extra" => metadata.provides_extra.push(value),
            "dynamic" => metadata.dynamic.push(value),
            _ => {}
        }
    }
    for (index, name) in ["Metadata-Version", "Name", "Version"]
        .into_iter()
        .enumerate()
    {
        if !seen[index] {
            return Err(Error::missing(name));
        }
    }
    let major = metadata
        .metadata_version
        .split_once('.')
        .and_then(|(major, minor)| minor.parse::<u32>().ok().and(major.parse::<u32>().ok()));
    match major {
        Some(1..=MAJOR) => Ok(metadata),
        Some(_) => Err(Error::wrong(
            "Metadata-Version",
            "a major version this reader does not know",
        )),
        None => Err(Error::wrong("Metadata-Version", "expected <major>.<minor>")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_repeat_continue_and_stop_at_the_body() {
        let text = concat!(
            "Metadata-Version: 2.4\r\nname: demo\nVersion: 1.0\n",
            "Requires-Dist: a>=1\nRequires-Dist: b ; extra == \"x\"\nProvides-Extra: x\n",
            "Dynamic: Requires-Dist\nLicense: MIT\n  and more\nRequires-Python: >=3.9\n",
            "\nRequires-Dist: not a header, the description\n",
        );
        let metadata = parse_core_metadata(text).unwrap();
        assert_eq!(metadata.metadata_version, "2.4");
        assert_eq!(
            (metadata.name.as_str(), metadata.version.as_str()),
            ("demo", "1.0")
        );
        assert_eq!(metadata.requires_dist, ["a>=1", "b ; extra == \"x\""]);
        assert_eq!(metadata.provides_extra, ["x"]);
        assert_eq!(metadata.dynamic, ["Requires-Dist"]);
        assert_eq!(metadata.requires_python.as_deref(), Some(">=3.9"));
    }

    #[test]
    fn required_headers_and_versions_are_checked() {
        let base = "Metadata-Version: 2.1\nName: demo\nVersion: 1.0\n";
        assert_eq!(
            parse_core_metadata("Metadata-Version: 2.1\nName: demo\n"),
            Err(Error::missing("Version"))
        );
        assert_eq!(
            parse_core_metadata(&format!("{base}Name: other\n")),
            Err(Error::wrong("Name", "given twice"))
        );
        assert_eq!(
            parse_core_metadata(&base.replace("2.1", "3.0")),
            Err(Error::wrong(
                "Metadata-Version",
                "a major version this reader does not know"
            ))
        );
        assert_eq!(
            parse_core_metadata(&base.replace("2.1", "2")),
            Err(Error::wrong("Metadata-Version", "expected <major>.<minor>"))
        );
        assert!(matches!(
            parse_core_metadata(&format!("{base}just text\n")),
            Err(Error::Metadata { line: 4, .. })
        ));
        assert!(matches!(
            parse_core_metadata(" continued\n"),
            Err(Error::Metadata { line: 1, .. })
        ));
        assert!(parse_core_metadata(&base.replace("2.1", "1.0")).is_ok());
    }
}
