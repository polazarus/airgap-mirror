//! What a `PyPI` snapshot carries beyond the selection's leaves
//! (protocol §3.3): the URLs of its pages and its name list.

/// The URL of a version's JSON API page: `base_url` without its trailing
/// `/`, then `/pypi/<project>/<version>/json`.
#[must_use]
pub fn release_url(base_url: &str, project: &str, version: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/pypi/{project}/{version}/json")
}

/// The URL of a project's simple page: `base_url` without its trailing
/// `/`, then `/simple/<project>/`.
#[must_use]
pub fn simple_url(base_url: &str, project: &str) -> String {
    let base_url = base_url.trim_end_matches('/');
    format!("{base_url}/simple/{project}/")
}

/// The bytes of `.agm-names` (protocol §3.3): each name once, sorted by
/// bytes, each followed by `\n`.
#[must_use]
pub fn names_bytes(mut names: Vec<String>) -> Vec<u8> {
    names.sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    names.dedup();
    let mut bytes = Vec::with_capacity(names.iter().map(|name| name.len() + 1).sum());
    for name in names {
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(b'\n');
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DEFAULT_BASE_URL;

    #[test]
    fn urls_follow_the_base_url() {
        assert_eq!(
            release_url(DEFAULT_BASE_URL, "six", "1.17.0"),
            "https://pypi.org/pypi/six/1.17.0/json"
        );
        assert_eq!(
            simple_url("https://mirror.example/pypi/", "six"),
            "https://mirror.example/pypi/simple/six/"
        );
    }

    #[test]
    fn names_are_sorted_by_bytes_once_each() {
        let names = ["zope-interface", "a", "Z", "six", "a"].map(str::to_string);
        assert_eq!(names_bytes(names.to_vec()), b"Z\na\nsix\nzope-interface\n");
        assert_eq!(names_bytes(Vec::new()), b"");
    }
}
