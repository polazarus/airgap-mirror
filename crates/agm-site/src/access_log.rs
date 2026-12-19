//! `agm wishlist --from-log FILE`: the misses of a web server's access
//! log, recorded as `agm serve` records its own (proposal §5.3, protocol
//! §10, A18).
//!
//! A line is in the common or the combined log format, optionally with
//! the virtual host first, as Apache's `vhost_combined` and the format
//! `agm static web-config --access-log` sets for nginx write it:
//!
//! ```text
//! [host[:port] ]remote ident user [time] "METHOD target PROTOCOL" status bytes[ "referer" "agent"]
//! ```
//!
//! The common formats carry no host; for a log of one host, `--host`
//! names it. Each `GET` or `HEAD` answered `404` is recorded with its
//! target's path, the query dropped, through the same filter as
//! `agm serve`: a mirrored host only.

use std::fmt::Write as _;

/// One request of an access log.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    /// The virtual host, lowercased and without its port, when the line
    /// has one.
    pub host: Option<String>,
    /// The request method.
    pub method: String,
    /// The path of the request target, as sent, without the query.
    pub path: String,
    /// The status answered.
    pub status: u16,
}

/// The longest line read; a longer one is not a request line.
pub const MAX_LINE: usize = 64 * 1024;

/// Parse one line, or say why it is not a request of a known format.
///
/// # Errors
/// Returns what is wrong with the line.
pub(crate) fn parse(line: &str) -> Result<Entry, &'static str> {
    if line.len() > MAX_LINE {
        return Err("longer than a request line");
    }
    let open = line.find(" [").ok_or("no [time]")?;
    let before: Vec<&str> = line[..open].split(' ').collect();
    let host = match before.len() {
        3 => None,
        4 => Some(strip_port(before[0])?.to_ascii_lowercase()),
        _ => return Err("not the common or combined format"),
    };
    let rest = &line[open + 2..];
    let close = rest.find("] \"").ok_or("no request after [time]")?;
    let rest = &rest[close + 3..];
    // The request ends at the first quote not escaped: nginx writes a
    // quote in it as \x22, Apache as \".
    let mut end = None;
    let mut escaped = false;
    for (index, character) in rest.char_indices() {
        match character {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => {
                end = Some(index);
                break;
            }
            _ => escaped = false,
        }
    }
    let end = end.ok_or("the request has no closing quote")?;
    let request = &rest[..end];
    let mut after = rest[end + 1..].split(' ').filter(|field| !field.is_empty());
    let status = after
        .next()
        .and_then(|status| status.parse::<u16>().ok())
        .filter(|status| (100..=599).contains(status))
        .ok_or("no status")?;
    let mut parts = request.split(' ');
    let (Some(method), Some(target), Some(_protocol), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("the request is not `METHOD target PROTOCOL`");
    };
    if !target.starts_with('/') {
        return Err("the target is not a path");
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    Ok(Entry {
        host,
        method: method.to_string(),
        path: path.to_string(),
        status,
    })
}

/// `host` without a `:port`, which must be digits.
fn strip_port(host: &str) -> Result<&str, &'static str> {
    match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            Ok(name)
        }
        Some(_) => Err("the virtual host is not host[:port]"),
        None => Ok(host),
    }
}

/// What one log gave.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Read {
    /// Lines read.
    pub lines: u64,
    /// Misses on a mirrored host, recorded.
    pub recorded: u64,
    /// Lines of no known format, with the first few line numbers.
    pub unreadable: u64,
    pub first_unreadable: Vec<(u64, &'static str)>,
    /// `404` lines without a host, and no `--host`.
    pub hostless: u64,
    /// Misses on a host the site does not mirror, not recorded.
    pub foreign: u64,
}

impl Read {
    #[must_use]
    pub fn summary(&self) -> String {
        let mut text = format!(
            "wishlist: {} lines, {} misses recorded, {} on hosts not mirrored",
            self.lines, self.recorded, self.foreign
        );
        if self.hostless > 0 {
            let _ = write!(
                text,
                "; {} misses without a host skipped: give --host, or log the host first",
                self.hostless
            );
        }
        if self.unreadable > 0 {
            let _ = write!(text, "; {} lines not read", self.unreadable);
            for (number, why) in &self.first_unreadable {
                let _ = write!(text, "\n  line {number}: {why}");
            }
        }
        text
    }
}

/// Read the log `reader` and pass each miss to `wish`, as `agm serve`
/// passes its own; `wish` applies the mirrored-host filter and says
/// whether it recorded the miss, or `None` when nothing is missing.
///
/// # Errors
/// Returns the message for stderr when the log cannot be read.
pub(crate) fn read(
    reader: impl std::io::BufRead,
    host: Option<&str>,
    wish: &dyn Fn(&str, &str) -> Option<bool>,
) -> Result<Read, String> {
    let mut read = Read::default();
    let host = host.map(str::to_ascii_lowercase);
    for line in reader.split(b'\n') {
        let line = line.map_err(|error| format!("reading the log: {error}"))?;
        read.lines += 1;
        let line = String::from_utf8_lossy(&line);
        let entry = match parse(line.trim_end_matches('\r')) {
            Ok(entry) => entry,
            Err(why) => {
                read.unreadable += 1;
                if read.first_unreadable.len() < 5 {
                    read.first_unreadable.push((read.lines, why));
                }
                continue;
            }
        };
        if entry.status != 404 || !matches!(entry.method.as_str(), "GET" | "HEAD") {
            continue;
        }
        let Some(name) = entry.host.as_deref().or(host.as_deref()) else {
            read.hostless += 1;
            continue;
        };
        match wish(name, &entry.path) {
            Some(true) => read.recorded += 1,
            Some(false) => read.foreign += 1,
            None => {}
        }
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::{Entry, parse, read};
    use std::cell::RefCell;

    fn entry(host: Option<&str>, method: &str, path: &str, status: u16) -> Entry {
        Entry {
            host: host.map(str::to_string),
            method: method.to_string(),
            path: path.to_string(),
            status,
        }
    }

    #[test]
    fn the_common_combined_and_vhost_forms_parse() {
        assert_eq!(
            parse(r#"10.0.0.1 - - [13/Dec/2026:19:35:05 +0000] "GET /a/b?x=1 HTTP/1.1" 404 153"#),
            Ok(entry(None, "GET", "/a/b", 404))
        );
        assert_eq!(
            parse(
                r#"10.0.0.1 - bob [13/Dec/2026:19:35:05 +0000] "HEAD /crates/syn/3.0.10/download HTTP/2.0" 200 0 "-" "cargo/1.92 (\"x\")""#
            ),
            Ok(entry(None, "HEAD", "/crates/syn/3.0.10/download", 200))
        );
        assert_eq!(
            parse(
                r#"Index.Crates.IO:443 10.0.0.1 - - [13/Dec/2026:19:35:05 +0000] "GET /sy/n/syn HTTP/1.1" 410 0 "-" "cargo""#
            ),
            Ok(entry(Some("index.crates.io"), "GET", "/sy/n/syn", 410))
        );
        // A quote inside the request, as nginx and Apache escape it.
        assert_eq!(
            parse(r#"h 1.2.3.4 - - [t] "GET /a\x22b HTTP/1.1" 404 0"#).map(|e| e.path),
            Ok(r"/a\x22b".to_string())
        );
        assert_eq!(
            parse(r#"h 1.2.3.4 - - [t] "GET /a\"b HTTP/1.1" 404 0"#).map(|e| e.path),
            Ok(r#"/a\"b"#.to_string())
        );
    }

    #[test]
    fn other_lines_say_why_they_are_not_read() {
        for (line, why) in [
            ("", "no [time]"),
            (
                "a b c d e [t] \"GET / HTTP/1.1\" 404 0",
                "not the common or combined format",
            ),
            (
                "h:x a - - [t] \"GET / HTTP/1.1\" 404 0",
                "the virtual host is not host[:port]",
            ),
            ("a - - [t] \"GET / HTTP/1.1\" ok", "no status"),
            (
                "a - - [t] \"-\" 400 0",
                "the request is not `METHOD target PROTOCOL`",
            ),
            (
                "a - - [t] \"GET http://h/ HTTP/1.1\" 404 0",
                "the target is not a path",
            ),
            (
                "a - - [t] \"GET / HTTP/1.1 404 0",
                "the request has no closing quote",
            ),
        ] {
            assert_eq!(parse(line), Err(why), "{line}");
        }
    }

    #[test]
    fn only_get_and_head_misses_with_a_host_are_passed_on() {
        let log = "\
h.test:443 1.2.3.4 - - [t] \"GET /hit HTTP/1.1\" 200 5
h.test:443 1.2.3.4 - - [t] \"GET /miss?q HTTP/1.1\" 404 0
h.test:443 1.2.3.4 - - [t] \"POST /miss HTTP/1.1\" 404 0
h.test:443 1.2.3.4 - - [t] \"GET /nothing HTTP/1.1\" 404 0
h.test:443 1.2.3.4 - - [t] \"GET /hole HTTP/1.1\" 410 0
other.test 1.2.3.4 - - [t] \"HEAD /x HTTP/1.1\" 404 0
1.2.3.4 - - [t] \"GET /no-host HTTP/1.1\" 404 0
garbage
";
        let wishes = RefCell::new(Vec::new());
        let wish = |host: &str, path: &str| {
            wishes.borrow_mut().push(format!("{host}{path}"));
            (path != "/nothing").then_some(host != "other.test")
        };
        let result = read(log.as_bytes(), None, &wish).unwrap();
        assert_eq!(
            (
                result.lines,
                result.recorded,
                result.foreign,
                result.hostless,
                result.unreadable
            ),
            (8, 1, 1, 1, 1)
        );
        assert_eq!(
            wishes.borrow().as_slice(),
            ["h.test/miss", "h.test/nothing", "other.test/x"]
        );
        assert!(
            result.summary().contains("line 8: no [time]"),
            "{}",
            result.summary()
        );

        wishes.borrow_mut().clear();
        let result = read(log.as_bytes(), Some("Given.test"), &wish).unwrap();
        assert_eq!((result.recorded, result.hostless), (2, 0));
        assert_eq!(wishes.borrow().last().unwrap(), "given.test/no-host");
    }
}
