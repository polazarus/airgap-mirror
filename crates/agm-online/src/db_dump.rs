//! The crates.io database dump, read as a stream (A7).
//!
//! `static.crates.io/db-dump.tar.gz` is a small tar archive of CSV files
//! describing crates.io: `crates.csv`, `versions.csv`, `dependencies.csv`
//! and a few more. The mirror needs two things from it — the list of crate
//! *names*, now, and popularity counts in phase 2c — so the reader is kept
//! apart from the name list: [`read`] streams the dump and hands every row
//! of `crates.csv` to a visitor, which the caller decides what to do with.
//!
//! The dump is never written to disk by this module: the tar stream is
//! decompressed and scanned as it arrives, and only the visitor's output
//! survives. Reading is bounded twice — the CSV is cut at
//! [`MAX_CSV_BYTES`] and the visitor sees at most [`MAX_NAMES`] rows — so a
//! corrupt or hostile archive cannot exhaust memory or disk.

use std::io::{BufRead, BufReader, Read};

/// Where the dump is published.
pub(crate) const DUMP_URL: &str = "https://static.crates.io/db-dump.tar.gz";

/// How much of `crates.csv` is read before the dump is refused. The real
/// one was 1.6 GB on 2026-12-14, most of it readmes, and grows.
const MAX_CSV_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// The longest one record may be: a crate's row holds its whole readme.
const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;

/// How many rows one dump may carry.
const MAX_ROWS: usize = 2_000_000;

/// The archive member the names come from.
const CRATES_CSV: &str = "crates.csv";

/// How much of the body one chunk to the parser holds.
const CHUNK: usize = 64 * 1024;

/// How many chunks wait for the parser at most.
const CHUNKS_AHEAD: usize = 16;

/// Read the dump's response `body` for its names: the body is read on the
/// sync's runtime and handed, a chunk at a time, to [`read`] on a thread
/// of its own, which the parser blocks (R59). Returns the names, in file
/// order, and how many rows there were.
///
/// # Errors
/// As [`read`], and a body that breaks off.
pub(crate) async fn read_body(
    mut body: agm_src_http::BoxBody<'_>,
) -> Result<(Vec<String>, usize), String> {
    let (sender, receiver) = tokio::sync::mpsc::channel(CHUNKS_AHEAD);
    let (done, parsed) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("agm-db-dump".to_string())
        .spawn(move || {
            let reader = Chunks {
                receiver,
                chunk: Vec::new(),
                at: 0,
            };
            let mut names = Vec::new();
            let rows = read(reader, &mut |name| names.push(name.to_string()));
            let _ = done.send(rows.map(|rows| (names, rows)));
        })
        .map_err(|error| format!("starting the dump reader: {error}"))?;
    let mut buf = vec![0; CHUNK];
    loop {
        let chunk = match agm_src_http::read_body(&mut body, &mut buf).await {
            Ok(0) => break,
            Ok(read) => Ok(buf[..read].to_vec()),
            Err(error) => Err(error),
        };
        let broke = chunk.is_err();
        // A parser that stopped has its answer already.
        if sender.send(chunk).await.is_err() || broke {
            break;
        }
    }
    drop(sender);
    parsed
        .await
        .map_err(|_| "the dump reader stopped".to_string())?
}

/// The chunks of a body, as a blocking reader.
struct Chunks {
    receiver: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.receiver.blocking_recv() {
                Some(chunk) => {
                    self.chunk = chunk?;
                    self.at = 0;
                }
                None => return Ok(0),
            }
        }
        let read = buf.len().min(self.chunk.len() - self.at);
        buf[..read].copy_from_slice(&self.chunk[self.at..self.at + read]);
        self.at += read;
        Ok(read)
    }
}

/// Read `reader` (a gzipped tar) and visit every row of `crates.csv`.
///
/// The visitor gets one name per row, in file order, as it streams; nothing
/// is collected here. Returns how many rows were visited.
///
/// # Errors
/// Returns the message for a stream that is not a gzipped tar, an archive
/// without `crates.csv`, a `crates.csv` without a `name` column, a row that
/// is not valid CSV, or more than [`MAX_ROWS`] rows or [`MAX_CSV_BYTES`]
/// bytes of CSV.
pub(crate) fn read(reader: impl Read, visit: &mut dyn FnMut(&str)) -> Result<usize, String> {
    let decoder = flate2::read::GzDecoder::new(reader);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("reading the dump: {error}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("reading the dump: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("reading a dump member: {error}"))?
            .to_string_lossy()
            .into_owned();
        if !(path == CRATES_CSV || path.ends_with(&format!("/{CRATES_CSV}"))) {
            continue;
        }
        return rows(&mut entry, visit);
    }
    Err(format!("the dump has no {CRATES_CSV}"))
}

/// Visit the name in every row of the `crates.csv` at `reader`.
fn rows(reader: &mut impl Read, visit: &mut dyn FnMut(&str)) -> Result<usize, String> {
    let mut reader = BufReader::new(reader.take(MAX_CSV_BYTES));
    let mut header = String::new();
    reader
        .read_line(&mut header)
        .map_err(|error| format!("reading {CRATES_CSV}: {error}"))?;
    let column = column(&header)?;
    let mut visited = 0;
    let mut line = String::new();
    loop {
        line.clear();
        if !record(&mut reader, &mut line)? {
            return Ok(visited);
        }
        if line.trim().is_empty() {
            continue;
        }
        let Some(name) = field(&line, column)? else {
            continue;
        };
        visit(&name);
        visited += 1;
        if visited > MAX_ROWS {
            return Err(format!("{CRATES_CSV} has more than {MAX_ROWS} rows"));
        }
    }
}

/// Read one CSV record into `record`: one line, or several when a quoted
/// field holds newlines, as descriptions and readmes do. Returns `false` at
/// the end of the stream.
fn record(reader: &mut impl BufRead, record: &mut String) -> Result<bool, String> {
    let mut quotes = 0usize;
    loop {
        let start = record.len();
        let read = reader
            .read_line(record)
            .map_err(|error| format!("reading {CRATES_CSV}: {error}"))?;
        if read == 0 {
            // A quoted field still open at the end is left to `field`.
            return Ok(start > 0);
        }
        quotes += record[start..].bytes().filter(|&b| b == b'"').count();
        if quotes.is_multiple_of(2) {
            return Ok(true);
        }
        if record.len() > MAX_RECORD_BYTES {
            return Err(format!(
                "{CRATES_CSV}: a record longer than {MAX_RECORD_BYTES} bytes"
            ));
        }
    }
}

/// The index of the `name` column in a CSV header line.
fn column(header: &str) -> Result<usize, String> {
    let mut index = 0;
    while let Some(field) = field(header, index)? {
        if field == "name" {
            return Ok(index);
        }
        index += 1;
        if index > 64 {
            break;
        }
    }
    Err(format!("{CRATES_CSV} has no name column"))
}

/// The `column`-th field of one CSV line, or `None` when the line has fewer
/// fields.
///
/// RFC 4180 quoting: a field may be quoted, a quoted field may hold commas
/// and newlines, and `""` inside it is one quote.
fn field(line: &str, column: usize) -> Result<Option<String>, String> {
    let mut chars = line.chars().peekable();
    let mut value = String::new();
    let mut index = 0;
    loop {
        // Start of a field: a quote opens a quoted one.
        let mut quoted = false;
        if chars.peek() == Some(&'"') {
            chars.next();
            quoted = true;
        }
        loop {
            match chars.next() {
                Some('"') if quoted => {
                    let mut rest = chars.clone();
                    if rest.next() == Some('"') {
                        chars = rest;
                        value.push('"');
                    } else {
                        quoted = false;
                    }
                }
                Some(',') if !quoted => {
                    if index == column {
                        return Ok(Some(value));
                    }
                    break;
                }
                Some('\n' | '\r') if !quoted => {
                    return Ok(if index == column { Some(value) } else { None });
                }
                None if quoted => {
                    return Err(format!("{CRATES_CSV}: an unterminated quoted field"));
                }
                None => {
                    return Ok(if index == column { Some(value) } else { None });
                }
                Some(c) => value.push(c),
            }
        }
        index += 1;
        value.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The small dump fixture, as bytes.
    fn fixture() -> Vec<u8> {
        let path = format!(
            "{}/../../tests/fixtures/cargo/db-dump.tar.gz",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
    }

    #[test]
    fn the_fixture_dump_gives_its_names() {
        let mut names = Vec::new();
        let visited = read(&fixture()[..], &mut |name| names.push(name.to_string()))
            .expect("the fixture dump reads");
        assert_eq!(names, ["serde", "tokio", "syn", "cc", "unicode-ident"]);
        assert_eq!(visited, 5);
    }

    /// A body that gives at most 100 bytes a read, then `end` once the
    /// bytes run out.
    struct Trickle {
        bytes: Vec<u8>,
        at: usize,
        end: Option<std::io::ErrorKind>,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.at == self.bytes.len()
                && let Some(kind) = self.end
            {
                return Err(kind.into());
            }
            let read = buf.len().min(100).min(self.bytes.len() - self.at);
            buf[..read].copy_from_slice(&self.bytes[self.at..self.at + read]);
            self.at += read;
            Ok(read)
        }
    }

    /// [`read_body`] over `body`, on a runtime of its own.
    fn read_trickle(body: Trickle) -> Result<(Vec<String>, usize), String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(read_body(Box::pin(agm_src_http::ReadBody(body))))
    }

    #[test]
    fn a_body_in_pieces_gives_the_same_names() {
        let body = Trickle {
            bytes: fixture(),
            at: 0,
            end: None,
        };
        let (names, rows) = read_trickle(body).expect("the fixture dump reads");
        assert_eq!(names, ["serde", "tokio", "syn", "cc", "unicode-ident"]);
        assert_eq!(rows, 5);
        // A body that breaks off is a failure, not a short list.
        let mut half = fixture();
        half.truncate(half.len() / 2);
        let body = Trickle {
            bytes: half,
            at: 0,
            end: Some(std::io::ErrorKind::ConnectionReset),
        };
        let error = read_trickle(body).expect_err("broken off");
        assert!(error.contains("connection reset"), "{error}");
    }

    #[test]
    fn a_quoted_field_does_not_break_the_name_column() {
        // The fixture's `syn` row has a description with a comma and escaped
        // quotes after the name; the names above prove it was skipped over.
        let mut names = Vec::new();
        read(&fixture()[..], &mut |name| names.push(name.to_string())).expect("reads");
        assert!(names.contains(&"syn".to_string()));
    }

    #[test]
    fn csv_fields_are_read_with_rfc4180_quoting() {
        assert_eq!(field("1,serde,x", 1).unwrap().as_deref(), Some("serde"));
        assert_eq!(
            field("1,\"with, comma\",x", 1).unwrap().as_deref(),
            Some("with, comma")
        );
        assert_eq!(
            field("1,\"a \"\"quote\"\"\",x", 1).unwrap().as_deref(),
            Some("a \"quote\"")
        );
        assert_eq!(field("1,only", 2).unwrap(), None);
        assert!(field("1,\"unterminated", 1).is_err());
    }

    #[test]
    fn a_quoted_field_may_span_lines() {
        // As the real crates.csv does: a readme over several lines, with a
        // doubled quote and a comma, before and after the name.
        let csv = "created_at,description,name,readme\n\
                   2020,\"one\nline, two\",serde,\"# Serde\n\n\"\"quoted\"\"\n\"\n\
                   2021,plain,tokio,\n";
        let mut names = Vec::new();
        let visited = rows(&mut csv.as_bytes(), &mut |name| {
            names.push(name.to_string());
        })
        .expect("reads");
        assert_eq!(names, ["serde", "tokio"]);
        assert_eq!(visited, 2);
        let error = rows(&mut "name\n\"open\n".as_bytes(), &mut |_| {}).expect_err("open");
        assert!(error.contains("unterminated"), "{error}");
    }

    #[test]
    fn a_header_without_a_name_column_is_refused() {
        assert!(column("id,other\n").is_err());
        assert_eq!(column("id,name,c\n").unwrap(), 1);
    }

    #[test]
    fn a_stream_that_is_not_a_dump_is_refused() {
        let error = read(&b"not a tar"[..], &mut |_| {}).expect_err("not a dump");
        assert!(error.contains("dump"), "{error}");
    }
}
