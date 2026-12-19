//! The `.agm-refs` text format of git snapshots (protocol §3.4).
//!
//! One line per ref, `<object id> <refname>`, sorted by refname bytes,
//! then `@HEAD <refname>` when HEAD is symbolic. The format is text and
//! line-oriented, so the reader is strict about every line and the whole
//! list must already be in canonical order.

use std::cmp::Ordering;

/// The prefix of the line that names a symbolic HEAD.
const HEAD_MARKER: &str = "@HEAD ";

/// A ref list: the refs of a git repository and its symbolic HEAD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refs {
    /// The refs as `(object id, refname)` pairs.
    pub refs: Vec<(String, String)>,
    /// The symbolic HEAD, if there is one.
    pub head: Option<String>,
}

/// An error in a refs list, while reading or writing one.
#[derive(Debug, PartialEq, Eq)]
pub enum RefsError {
    /// A refname is empty, starts or ends with `/`, starts with `-`, or
    /// contains whitespace or a control character.
    InvalidRefname(String),
    /// An object id is not exactly 40 or 64 lowercase hex characters.
    InvalidObjectId(String),
    /// Two refs share a refname.
    DuplicateRefname(String),
    /// The refs are not sorted by refname bytes.
    RefsNotSorted,
    /// More than one `@HEAD` line.
    MultipleHeads,
    /// An `@HEAD` line that is not the last line.
    HeadNotLast,
    /// A line does not have the shape `<object id> <refname>`.
    MalformedLine(String),
}

impl std::fmt::Display for RefsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefsError::InvalidRefname(name) => write!(f, "invalid refname {name:?}"),
            RefsError::InvalidObjectId(id) => write!(f, "invalid object id {id:?}"),
            RefsError::DuplicateRefname(name) => write!(f, "duplicate refname {name:?}"),
            RefsError::RefsNotSorted => write!(f, "refs are not sorted by refname bytes"),
            RefsError::MultipleHeads => write!(f, "more than one @HEAD line"),
            RefsError::HeadNotLast => write!(f, "@HEAD is not the last line"),
            RefsError::MalformedLine(line) => write!(f, "malformed line {line:?}"),
        }
    }
}

impl std::error::Error for RefsError {}

impl Refs {
    /// Render the list as `.agm-refs` text (protocol §3.4).
    ///
    /// The refs are sorted by refname bytes and the `@HEAD` line, when
    /// there is one, is written last. The value itself is not reordered.
    ///
    /// # Errors
    /// Returns [`RefsError::DuplicateRefname`], [`RefsError::InvalidObjectId`]
    /// or [`RefsError::InvalidRefname`] when the list cannot be written in
    /// the canonical form.
    pub fn to_text(&self) -> Result<String, RefsError> {
        let mut refs = self.refs.clone();
        refs.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        for pair in refs.windows(2) {
            if pair[0].1 == pair[1].1 {
                return Err(RefsError::DuplicateRefname(pair[1].1.clone()));
            }
        }
        let mut text = String::new();
        for (object, name) in &refs {
            check_object_id(object)?;
            check_refname(name)?;
            text.push_str(object);
            text.push(' ');
            text.push_str(name);
            text.push('\n');
        }
        if let Some(head) = &self.head {
            check_refname(head)?;
            text.push_str(HEAD_MARKER);
            text.push_str(head);
            text.push('\n');
        }
        Ok(text)
    }

    /// Parse `.agm-refs` text (protocol §3.4).
    ///
    /// Every line must parse, the refs must already be sorted by refname
    /// bytes, at most one `@HEAD` line is allowed and it must be last.
    /// An optional single trailing newline is tolerated; an empty text is
    /// an empty list.
    ///
    /// # Errors
    /// Returns [`RefsError::MalformedLine`], [`RefsError::InvalidObjectId`],
    /// [`RefsError::InvalidRefname`], [`RefsError::DuplicateRefname`],
    /// [`RefsError::RefsNotSorted`], [`RefsError::MultipleHeads`] or
    /// [`RefsError::HeadNotLast`] when the text is not canonical.
    pub fn from_text(text: &str) -> Result<Self, RefsError> {
        let body = text.strip_suffix('\n').unwrap_or(text);
        let lines: Vec<&str> = if text.is_empty() {
            Vec::new()
        } else if body.is_empty() {
            // A single empty line, not an empty list.
            vec![""]
        } else {
            body.split('\n').collect()
        };
        let head_lines = lines
            .iter()
            .filter(|line| line.starts_with(HEAD_MARKER))
            .count();
        if head_lines > 1 {
            return Err(RefsError::MultipleHeads);
        }
        let mut refs = Vec::new();
        let mut head = None;
        let mut previous: Option<&str> = None;
        for (index, line) in lines.iter().enumerate() {
            if let Some(name) = line.strip_prefix(HEAD_MARKER) {
                if index + 1 != lines.len() {
                    return Err(RefsError::HeadNotLast);
                }
                check_refname(name)?;
                head = Some(name.to_string());
                continue;
            }
            let Some((object, name)) = line.split_once(' ') else {
                return Err(RefsError::MalformedLine((*line).to_string()));
            };
            check_object_id(object)?;
            check_refname(name)?;
            if let Some(previous) = previous {
                match previous.as_bytes().cmp(name.as_bytes()) {
                    Ordering::Equal => return Err(RefsError::DuplicateRefname(name.to_string())),
                    Ordering::Greater => return Err(RefsError::RefsNotSorted),
                    Ordering::Less => {}
                }
            }
            previous = Some(name);
            refs.push((object.to_string(), name.to_string()));
        }
        Ok(Self { refs, head })
    }
}

/// The most bytes of a git repo's name.
const MAX_REPO: usize = 200;

/// Whether `text` names a git repo, `<host>/<path>` without scheme and
/// without `.git`, as a bare repository's directory and a snapshot's path
/// carry it (protocol §3.4).
#[must_use]
pub fn is_repo(text: &str) -> bool {
    let segment = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && !part.starts_with(".agm-")
            && part.strip_suffix(".git").is_none()
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+' | b'~')
            })
    };
    text.len() <= MAX_REPO
        && text.split_once('/').is_some_and(|(host, path)| {
            crate::url::is_plain_host(host)
                && host.split('.').all(|label| !label.is_empty())
                && path.split('/').all(segment)
        })
}

/// Whether `text` is a git object id: 40 or 64 lowercase hex characters.
#[must_use]
fn is_object_id(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64)
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `text` is a valid refname: non-empty, no whitespace or control
/// characters, not starting with `-` or `/`, and not ending with `/`.
#[must_use]
fn is_valid_refname(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('-')
        && !text.starts_with('/')
        && !text.ends_with('/')
        && text
            .chars()
            .all(|character| !character.is_whitespace() && !character.is_control())
}

fn check_object_id(text: &str) -> Result<(), RefsError> {
    if is_object_id(text) {
        Ok(())
    } else {
        Err(RefsError::InvalidObjectId(text.to_string()))
    }
}

fn check_refname(text: &str) -> Result<(), RefsError> {
    if is_valid_refname(text) {
        Ok(())
    } else {
        Err(RefsError::InvalidRefname(text.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = "refs/heads/main";
    const DEVELOP: &str = "refs/heads/develop";
    const TAG: &str = "refs/tags/v1.0.0";

    fn id(number: u64) -> String {
        format!("{number:040x}")
    }

    #[test]
    fn roundtrips() {
        let (develop, main, tag) = (id(3), id(1), id(2));
        let list = Refs {
            refs: vec![
                (develop.clone(), DEVELOP.to_string()),
                (main.clone(), MAIN.to_string()),
                (tag.clone(), TAG.to_string()),
            ],
            head: Some(MAIN.to_string()),
        };
        let text = list.to_text().unwrap();
        assert_eq!(
            text,
            format!("{develop} {DEVELOP}\n{main} {MAIN}\n{tag} {TAG}\n@HEAD {MAIN}\n")
        );
        assert_eq!(Refs::from_text(&text).unwrap(), list);
    }

    #[test]
    fn sorts_by_refname_bytes_on_emit() {
        let list = Refs {
            refs: vec![
                (id(1), TAG.to_string()),
                (id(3), DEVELOP.to_string()),
                (id(2), MAIN.to_string()),
            ],
            head: Some(MAIN.to_string()),
        };
        let text = list.to_text().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].ends_with(&format!(" {DEVELOP}")));
        assert!(lines[1].ends_with(&format!(" {MAIN}")));
        assert!(lines[2].ends_with(&format!(" {TAG}")));
        assert_eq!(lines[3], format!("@HEAD {MAIN}"));
        // The emitted text is accepted and keeps the order.
        let mut sorted = list.refs.clone();
        sorted.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
        assert_eq!(Refs::from_text(&text).unwrap().refs, sorted);
    }

    #[test]
    fn rejects_unsorted_input() {
        let text = format!("{} {TAG}\n{} {MAIN}\n", id(1), id(2));
        assert!(matches!(
            Refs::from_text(&text),
            Err(RefsError::RefsNotSorted)
        ));
        // An @HEAD line that is not last is not the format either.
        let text = format!("@HEAD {MAIN}\n{} {DEVELOP}\n", id(1));
        assert!(matches!(
            Refs::from_text(&text),
            Err(RefsError::HeadNotLast)
        ));
        // Two @HEAD lines.
        let first = id(1);
        let text = format!("{first} {DEVELOP}\n@HEAD {MAIN}\n@HEAD {DEVELOP}\n");
        assert!(matches!(
            Refs::from_text(&text),
            Err(RefsError::MultipleHeads)
        ));
    }

    #[test]
    fn rejects_duplicate_refnames() {
        let text = format!("{} {MAIN}\n{} {MAIN}\n", id(1), id(2));
        assert!(matches!(
            Refs::from_text(&text),
            Err(RefsError::DuplicateRefname(name)) if name == MAIN
        ));
        let list = Refs {
            refs: vec![(id(1), MAIN.to_string()), (id(2), MAIN.to_string())],
            head: None,
        };
        assert!(matches!(
            list.to_text(),
            Err(RefsError::DuplicateRefname(_))
        ));
    }

    #[test]
    fn rejects_bad_object_ids() {
        let bad: Vec<String> = vec![
            String::new(),
            "0".to_string(),
            "0".repeat(39),
            "0".repeat(65),
            "A".repeat(40),
            format!("{}g", "0".repeat(40)),
        ];
        for bad in bad {
            let text = format!("{bad} {MAIN}\n");
            assert!(
                matches!(Refs::from_text(&text), Err(RefsError::InvalidObjectId(_))),
                "{bad:?} was accepted"
            );
        }
        // A 64 character lowercase hex id is fine.
        let text = format!("{} {MAIN}\n", "0".repeat(63) + "f");
        assert_eq!(
            Refs::from_text(&text).unwrap().refs,
            vec![("0".repeat(63) + "f", MAIN.to_string())]
        );
    }

    #[test]
    fn rejects_bad_refnames() {
        let bad: Vec<String> = vec![
            String::new(),
            format!("/{MAIN}"),
            format!("{MAIN}/"),
            format!("-{MAIN}"),
            format!("{MAIN} "),
            format!("{MAIN}\tbranch"),
            "refs/heads/ma in".to_string(),
            "refs/heads/ma\u{7}in".to_string(),
        ];
        for name in bad {
            let text = format!("{} {name}\n", id(1));
            assert!(
                matches!(Refs::from_text(&text), Err(RefsError::InvalidRefname(_))),
                "{name:?} was accepted"
            );
        }
    }

    #[test]
    fn head_is_optional_and_last() {
        let with_head = Refs {
            refs: vec![(id(1), MAIN.to_string())],
            head: Some(MAIN.to_string()),
        };
        let text = with_head.to_text().unwrap();
        assert!(text.ends_with(&format!("@HEAD {MAIN}\n")));
        assert_eq!(Refs::from_text(&text).unwrap().head.as_deref(), Some(MAIN));

        let without_head = Refs {
            refs: vec![(id(1), MAIN.to_string())],
            head: None,
        };
        let text = without_head.to_text().unwrap();
        assert!(!text.contains("@HEAD"));
        assert_eq!(Refs::from_text(&text).unwrap().head, None);
    }

    #[test]
    fn tolerates_one_trailing_newline() {
        let plain = format!("{} {MAIN}", id(1));
        assert_eq!(
            Refs::from_text(&plain).unwrap(),
            Refs::from_text(&format!("{plain}\n")).unwrap()
        );
        assert_eq!(Refs::from_text(&plain).unwrap().head, None);
    }

    #[test]
    fn accepts_an_empty_list() {
        assert_eq!(
            Refs::from_text("").unwrap(),
            Refs {
                refs: Vec::new(),
                head: None
            }
        );
        assert_eq!(Refs::from_text("").unwrap().to_text().unwrap(), "");
    }

    #[test]
    fn rejects_garbage_lines() {
        for bad in [
            "not a ref line\n",
            "id\n",
            "id\trefs/heads/main\n",
            "id refs/heads/main\n\n",
            "id refs/heads/main\nextra\n",
        ] {
            assert!(Refs::from_text(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
