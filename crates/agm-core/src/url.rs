//! Upstream URLs as snapshot paths (protocol §3.3).
//!
//! A file fetched from `https://host/path` is served at the snapshot path
//! `host/path`: the URL without its scheme. The host becomes the first
//! segment of that path and the name a site answers to, so it is a plain
//! lower-case DNS name: no port, no user, no IP literal. Only `https://` is
//! fetched online. A query or a fragment has no place in a path, and a `.`
//! or `..` segment would name another path than the one asked. Every
//! source kind checks its URLs here; each keeps only its own syntax.

use std::fmt;

/// Why a URL cannot be a snapshot path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// It does not start with `https://`.
    NotHttps,
    /// Its host is empty, or not a plain lower-case name of `[a-z0-9.-]`:
    /// a port, a user or an upper-case letter.
    Host,
    /// It has a query (`?`) or a fragment (`#`).
    QueryOrFragment,
    /// Its path has a `.` or `..` segment.
    DotSegment,
    /// Its path has a space or a control character, which a URL escapes.
    Character,
}

/// A URL that cannot be a snapshot path, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlError {
    /// The URL, as given.
    pub url: String,
    /// What is wrong with it.
    pub reason: Reason,
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self.reason {
            Reason::NotHttps => "not an https:// URL",
            Reason::Host => "the host is not a plain lower-case name (no port, no user)",
            Reason::QueryOrFragment => "a query or fragment cannot be served",
            Reason::DotSegment => "a `.` or `..` segment",
            Reason::Character => "a space or control character",
        };
        write!(f, "{:?}: {why}", self.url)
    }
}

impl std::error::Error for UrlError {}

/// Whether `host` is a plain lower-case DNS name: not empty, only
/// `[a-z0-9.-]`.
#[must_use]
pub fn is_plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'-'
        })
}

/// The snapshot path of `url`: `host` or `host/path`, the URL without
/// `https://`.
///
/// # Errors
/// Returns the [`Reason`] `url` cannot be one.
pub fn served_path(url: &str) -> Result<&str, UrlError> {
    let error = |reason| UrlError {
        url: url.to_string(),
        reason,
    };
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| error(Reason::NotHttps))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !is_plain_host(host) {
        return Err(error(Reason::Host));
    }
    if path.contains(['?', '#']) {
        return Err(error(Reason::QueryOrFragment));
    }
    if path
        .bytes()
        .any(|byte| byte == b' ' || byte.is_ascii_control())
    {
        return Err(error(Reason::Character));
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(error(Reason::DotSegment));
    }
    Ok(rest)
}

/// The host of `url`, checked as [`served_path`] checks it.
///
/// # Errors
/// As [`served_path`].
pub fn host(url: &str) -> Result<&str, UrlError> {
    let path = served_path(url)?;
    Ok(path.split_once('/').map_or(path, |(host, _)| host))
}

/// `text` with its `%XX` escapes decoded, each two hexadecimal digits;
/// `None` for another `%` or bytes that are not UTF-8. GitHub writes a
/// `+` of an asset's name `%2B` in its download URL (R94).
#[must_use]
pub fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let digits = bytes.get(at + 1..at + 3)?;
            if !digits.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let hex = std::str::from_utf8(digits).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_are_decoded_and_bad_ones_refused() {
        assert_eq!(
            percent_decode("cpython-3.11.18%2B20261215.tar.zst").as_deref(),
            Some("cpython-3.11.18+20261215.tar.zst")
        );
        assert_eq!(percent_decode("a%2fb").as_deref(), Some("a/b"));
        assert_eq!(percent_decode("plain").as_deref(), Some("plain"));
        for bad in ["%", "%2", "%+1", "%zz", "%ff"] {
            assert_eq!(percent_decode(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_url_is_its_host_and_path() {
        for (url, path) in [
            (
                "https://static.crates.io/crates/serde/1.0.0/download",
                "static.crates.io/crates/serde/1.0.0/download",
            ),
            ("https://pypi.org/simple/demo/", "pypi.org/simple/demo/"),
            ("https://pypi.org", "pypi.org"),
            ("https://deb.debian.org/debian", "deb.debian.org/debian"),
            ("https://x-1.example/a..b/c.d", "x-1.example/a..b/c.d"),
        ] {
            assert_eq!(served_path(url), Ok(path), "{url}");
        }
        assert_eq!(host("https://pypi.org/simple/demo/"), Ok("pypi.org"));
        assert_eq!(host("https://pypi.org"), Ok("pypi.org"));
    }

    #[test]
    fn a_url_that_is_not_a_path_is_refused_with_its_reason() {
        for (url, reason) in [
            ("http://deb.debian.org/debian", Reason::NotHttps),
            ("deb.debian.org/debian", Reason::NotHttps),
            ("HTTPS://deb.debian.org/debian", Reason::NotHttps),
            ("https://", Reason::Host),
            ("https:///debian", Reason::Host),
            ("https://deb.debian.org:443/debian", Reason::Host),
            ("https://user:pw@deb.debian.org/debian", Reason::Host),
            ("https://user@deb.debian.org/debian", Reason::Host),
            ("https://Deb.Debian.org/debian", Reason::Host),
            ("https://[::1]/debian", Reason::Host),
            ("https://deb.debian.org?x", Reason::Host),
            ("https://deb.debian.org/debian?x=1", Reason::QueryOrFragment),
            (
                "https://pypi.org/a.tar.gz#sha256=00",
                Reason::QueryOrFragment,
            ),
            ("https://deb.debian.org/debian/../etc", Reason::DotSegment),
            ("https://deb.debian.org/./debian", Reason::DotSegment),
            ("https://deb.debian.org/debian/..", Reason::DotSegment),
            ("https://deb.debian.org/de bian", Reason::Character),
            ("https://deb.debian.org/debian\n", Reason::Character),
        ] {
            let error = served_path(url).expect_err(url);
            assert_eq!(error.reason, reason, "{url}");
            assert_eq!(error.url, url);
        }
        assert_eq!(
            served_path("http://x.org/a").unwrap_err().to_string(),
            "\"http://x.org/a\": not an https:// URL"
        );
    }
}
