//! The crates.io database dump, read as a stream (A7).
//!
//! `static.crates.io/db-dump.tar.gz` is a small tar archive of CSV files
//! describing crates.io: `crates.csv`, `versions.csv`, `dependencies.csv`
//! and a few more, under one directory named after the export, with the
//! tables in `data/` (`docs/refs/cargo.md` §2). The mirror needs two things
//! from it: the list of crate *names* (A7), and in phase 2c the popularity
//! of crates and versions (E1, `agm_src_cargo::popularity`). [`read`]
//! streams the dump once for either: names alone stop at `crates.csv`;
//! popularity reads on to `version_downloads.csv`.
//!
//! The dump is never written to disk by this module: the tar stream is
//! decompressed and scanned as it arrives, and only the names and the
//! per-version figures survive. Reading is bounded: each member at
//! [`MAX_CSV_BYTES`], each record at [`MAX_RECORD_BYTES`], each table at
//! its own row count, so a corrupt or hostile archive cannot exhaust
//! memory or disk. The tables must come in the order crates.io writes
//! them, `versions.csv` before `version_downloads.csv`, which a dump of
//! 2026-12-17 does; another order is refused rather than buffered.

use std::io::{BufRead, BufReader, Read};

use agm_src_cargo::popularity::{CratePopularity, Popularity, VersionPopularity, recent_window};
use jiff::Timestamp;
use jiff::civil::Date;

/// Where the dump is published.
pub(crate) const DUMP_URL: &str = "https://static.crates.io/db-dump.tar.gz";

/// How much of `crates.csv` is read before the dump is refused. The real
/// one was 1.6 GB on 2026-12-14, most of it readmes, and grows.
const MAX_CSV_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// The longest one record may be: a crate's row holds its whole readme.
const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;

/// How many crates one dump may carry: 413,160 on 2026-12-17.
const MAX_CRATES: usize = 2_000_000;

/// How many versions: 4,104,007 on 2026-12-17.
const MAX_VERSIONS: usize = 40_000_000;

/// How many daily download rows: 49,381,574 on 2026-12-17, 90 days of them.
const MAX_DAILY_ROWS: usize = 1_000_000_000;

/// The longest `metadata.json` read.
const MAX_METADATA_BYTES: u64 = 64 * 1024;

/// The archive member the names come from.
const CRATES_CSV: &str = "crates.csv";

/// How much of the body one chunk to the parser holds.
const CHUNK: usize = 64 * 1024;

/// How many chunks wait for the parser at most.
const CHUNKS_AHEAD: usize = 16;

/// What one read of the dump gave.
#[derive(Debug)]
pub(crate) struct Dump {
    /// Every crate name, in file order.
    pub(crate) names: Vec<String>,
    /// The popularity list, when it was asked for.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the sync reads it once a view needs it, E5")
    )]
    pub(crate) popularity: Option<Popularity>,
    /// How many versions the list leaves out: their text cannot be a
    /// `.crate` URL's segment (`agm_src_cargo::is_valid_version`), so no
    /// snapshot can carry them.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the sync reports it once a view needs it, E5")
    )]
    pub(crate) left_out: usize,
}

/// Read the dump's response `body`: the body is read on the sync's runtime
/// and handed, a chunk at a time, to [`read`] on a thread of its own, which
/// the parser blocks (R59). With `popularity`, the whole dump is read.
///
/// # Errors
/// As [`read`], and a body that breaks off.
pub(crate) async fn read_body(
    mut body: agm_src_http::BoxBody<'_>,
    popularity: bool,
) -> Result<Dump, String> {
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
            let _ = done.send(read(reader, popularity));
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

/// One version as `versions.csv` gives it, then its recent downloads.
struct VersionRow {
    id: u32,
    crate_id: u32,
    num: Box<str>,
    size: u64,
    recent: u64,
    /// Whether a snapshot can carry it: when not, its downloads are matched
    /// and dropped, and it is left out of the list.
    carried: bool,
}

/// What the tables read so far hold.
#[derive(Default)]
struct Tables {
    /// The dump's time, from `metadata.json`.
    dump: Option<Timestamp>,
    /// `crate_downloads.csv`: crate id, all-time downloads.
    downloads: Vec<(u32, u64)>,
    /// `crates.csv`: crate id, name, in file order.
    crates: Vec<(u32, String)>,
    /// `versions.csv`, sorted by id once read.
    versions: Option<Vec<VersionRow>>,
    /// Whether `version_downloads.csv` was read.
    daily: bool,
}

/// Read `reader`, a gzipped tar, for the crate names and, with
/// `popularity`, the popularity list.
///
/// # Errors
/// Returns the message for a stream that is not a gzipped tar, an archive
/// without one of the members asked for or with `version_downloads.csv`
/// before `versions.csv` or `metadata.json`, a table without a column it
/// needs, a row that is not valid CSV or holds a field that does not parse,
/// a version of an unknown crate or downloads of an unknown version, or a
/// bound passed.
pub(crate) fn read(reader: impl Read, popularity: bool) -> Result<Dump, String> {
    let decoder = flate2::read::GzDecoder::new(reader);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|error| format!("reading the dump: {error}"))?;
    let mut tables = Tables::default();
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("reading the dump: {error}"))?;
        let path = entry
            .path()
            .map_err(|error| format!("reading a dump member: {error}"))?
            .to_string_lossy()
            .into_owned();
        let member = path.rsplit('/').next().unwrap_or_default().to_string();
        match member.as_str() {
            CRATES_CSV => {
                table(
                    &mut entry,
                    CRATES_CSV,
                    &["id", "name"],
                    MAX_CRATES,
                    &mut |row| {
                        tables
                            .crates
                            .push((id(CRATES_CSV, &row[0])?, row[1].clone()));
                        Ok(())
                    },
                )?;
                if !popularity {
                    break;
                }
            }
            "metadata.json" if popularity => tables.dump = Some(metadata(&mut entry)?),
            "crate_downloads.csv" if popularity => {
                let name = "crate_downloads.csv";
                table(
                    &mut entry,
                    name,
                    &["crate_id", "downloads"],
                    MAX_CRATES,
                    &mut |row| {
                        tables
                            .downloads
                            .push((id(name, &row[0])?, number(name, &row[1])?));
                        Ok(())
                    },
                )?;
            }
            "versions.csv" if popularity => tables.versions = Some(versions(&mut entry)?),
            "version_downloads.csv" if popularity => {
                daily(&mut entry, &mut tables)?;
                tables.daily = true;
                break;
            }
            _ => {}
        }
    }
    if tables.crates.is_empty() {
        return Err(format!("the dump has no {CRATES_CSV}, or it is empty"));
    }
    let (popularity, left_out) = if popularity {
        let (list, left_out) = build(&mut tables)?;
        (Some(list), left_out)
    } else {
        (None, 0)
    };
    Ok(Dump {
        names: tables.crates.into_iter().map(|(_, name)| name).collect(),
        popularity,
        left_out,
    })
}

/// The dump's time, from `metadata.json`'s `timestamp`.
fn metadata(reader: &mut impl Read) -> Result<Timestamp, String> {
    let mut text = String::new();
    reader
        .take(MAX_METADATA_BYTES)
        .read_to_string(&mut text)
        .map_err(|error| format!("reading metadata.json: {error}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("metadata.json: {error}"))?;
    value
        .get("timestamp")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "metadata.json has no timestamp".to_string())?
        .parse()
        .map_err(|error| format!("metadata.json: timestamp: {error}"))
}

/// The versions of `versions.csv`, sorted by id.
fn versions(reader: &mut impl Read) -> Result<Vec<VersionRow>, String> {
    let name = "versions.csv";
    let mut versions = Vec::new();
    let columns = ["id", "crate_id", "num", "crate_size"];
    table(reader, name, &columns, MAX_VERSIONS, &mut |row| {
        let carried = agm_src_cargo::is_valid_version(&row[2]);
        versions.push(VersionRow {
            id: id(name, &row[0])?,
            crate_id: id(name, &row[1])?,
            num: if carried {
                row[2].clone().into_boxed_str()
            } else {
                Box::default()
            },
            size: number(name, &row[3])?,
            recent: 0,
            carried,
        });
        Ok(())
    })?;
    versions.sort_unstable_by_key(|version| version.id);
    if versions.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err(format!("{name}: a version id twice"));
    }
    Ok(versions)
}

/// Add each day of `version_downloads.csv` inside the recent window to its
/// version.
fn daily(reader: &mut impl Read, tables: &mut Tables) -> Result<(), String> {
    let name = "version_downloads.csv";
    let dump = tables
        .dump
        .ok_or_else(|| format!("the dump has {name} before metadata.json"))?;
    let versions = tables
        .versions
        .as_mut()
        .ok_or_else(|| format!("the dump has {name} before versions.csv"))?;
    let (first, last) = recent_window(dump)?;
    let columns = ["version_id", "date", "downloads"];
    table(reader, name, &columns, MAX_DAILY_ROWS, &mut |row| {
        let day: Date = row[1]
            .parse()
            .map_err(|error| format!("{name}: {:?}: {error}", row[1]))?;
        let downloads = number(name, &row[2])?;
        let version = id(name, &row[0])?;
        if day < first || day > last {
            return Ok(());
        }
        let at = versions
            .binary_search_by_key(&version, |row| row.id)
            .map_err(|_| format!("{name}: downloads of an unknown version {version}"))?;
        versions[at].recent = versions[at]
            .recent
            .checked_add(downloads)
            .ok_or_else(|| format!("{name}: too many downloads"))?;
        Ok(())
    })?;
    Ok(())
}

/// The popularity list from the tables read, and how many versions it
/// leaves out.
fn build(tables: &mut Tables) -> Result<(Popularity, usize), String> {
    let dump = tables
        .dump
        .ok_or_else(|| "the dump has no metadata.json".to_string())?;
    if !tables.daily {
        return Err("the dump has no version_downloads.csv".to_string());
    }
    let mut versions = tables
        .versions
        .take()
        .ok_or_else(|| "the dump has no versions.csv".to_string())?;
    let (first_day, last_day) = recent_window(dump)?;
    let mut ids: Vec<(u32, usize)> = tables
        .crates
        .iter()
        .enumerate()
        .map(|(at, (id, _))| (*id, at))
        .collect();
    ids.sort_unstable();
    if ids.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(format!("{CRATES_CSV}: a crate id twice"));
    }
    tables.downloads.sort_unstable();
    let mut crates: Vec<CratePopularity> = tables
        .crates
        .iter()
        .map(|(id, name)| CratePopularity {
            name: name.clone(),
            all_time: tables
                .downloads
                .binary_search_by_key(id, |(crate_id, _)| *crate_id)
                .map_or(0, |at| tables.downloads[at].1),
            recent: 0,
            versions: Vec::new(),
        })
        .collect();
    let left_out = versions.iter().filter(|version| !version.carried).count();
    versions.retain(|version| version.carried);
    versions.sort_unstable_by_key(|version| version.crate_id);
    for version in versions {
        let at = ids
            .binary_search_by_key(&version.crate_id, |(id, _)| *id)
            .map_err(|_| {
                format!(
                    "versions.csv: a version of an unknown crate {}",
                    version.crate_id
                )
            })?;
        let krate = &mut crates[ids[at].1];
        krate.recent = krate.recent.saturating_add(version.recent);
        krate.versions.push(VersionPopularity {
            num: version.num.into_string(),
            size: version.size,
            recent: version.recent,
        });
    }
    crates.sort_unstable_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
    for krate in &mut crates {
        krate
            .versions
            .sort_unstable_by(|left, right| left.num.as_bytes().cmp(right.num.as_bytes()));
    }
    Ok((
        Popularity {
            dump,
            first_day,
            last_day,
            crates,
        },
        left_out,
    ))
}

/// A table id: a non-negative 32-bit integer, as crates.io's are.
fn id(member: &str, text: &str) -> Result<u32, String> {
    text.parse()
        .map_err(|_| format!("{member}: {text:?} is not an id"))
}

/// A count: a non-negative integer.
fn number(member: &str, text: &str) -> Result<u64, String> {
    text.parse()
        .map_err(|_| format!("{member}: {text:?} is not a number"))
}

/// Visit the `columns` of every row of the CSV table `member` at `reader`,
/// in that order, and return how many rows there were.
fn table(
    reader: &mut impl Read,
    member: &str,
    columns: &[&str],
    max_rows: usize,
    visit: &mut dyn FnMut(&[String]) -> Result<(), String>,
) -> Result<usize, String> {
    let mut reader = BufReader::new(reader.take(MAX_CSV_BYTES));
    let mut header = String::new();
    reader
        .read_line(&mut header)
        .map_err(|error| format!("reading {member}: {error}"))?;
    let at = columns
        .iter()
        .map(|name| column(member, &header, name))
        .collect::<Result<Vec<usize>, String>>()?;
    let mut visited = 0;
    let mut line = String::new();
    loop {
        line.clear();
        if !record(&mut reader, member, &mut line)? {
            return Ok(visited);
        }
        if line.trim().is_empty() {
            continue;
        }
        let values = fields(&line, member, &at)?;
        visit(&values)?;
        visited += 1;
        if visited > max_rows {
            return Err(format!("{member} has more than {max_rows} rows"));
        }
    }
}

/// Read one CSV record into `record`: one line, or several when a quoted
/// field holds newlines, as descriptions and readmes do. Returns `false` at
/// the end of the stream.
fn record(reader: &mut impl BufRead, member: &str, record: &mut String) -> Result<bool, String> {
    let mut quotes = 0usize;
    loop {
        let start = record.len();
        let read = reader
            .read_line(record)
            .map_err(|error| format!("reading {member}: {error}"))?;
        if read == 0 {
            // A quoted field still open at the end is left to `fields`.
            return Ok(start > 0);
        }
        quotes += record[start..].bytes().filter(|&b| b == b'"').count();
        if quotes.is_multiple_of(2) {
            return Ok(true);
        }
        if record.len() > MAX_RECORD_BYTES {
            return Err(format!(
                "{member}: a record longer than {MAX_RECORD_BYTES} bytes"
            ));
        }
    }
}

/// The index of the column `name` in the CSV header line of `member`.
fn column(member: &str, header: &str, name: &str) -> Result<usize, String> {
    split(header, member, MAX_COLUMNS)?
        .iter()
        .position(|field| field == name)
        .ok_or_else(|| format!("{member} has no {name} column"))
}

/// The fields of one CSV record at the indexes `columns`, in that order.
///
/// # Errors
/// As [`split`], and a record with too few fields.
fn fields(line: &str, member: &str, columns: &[usize]) -> Result<Vec<String>, String> {
    let last = columns.iter().copied().max().unwrap_or(0);
    let mut all = split(line, member, last + 1)?;
    if all.len() <= last {
        return Err(format!("{member}: a record with too few fields"));
    }
    Ok(columns
        .iter()
        .map(|&at| std::mem::take(&mut all[at]))
        .collect())
}

/// The most columns a header may have.
const MAX_COLUMNS: usize = 256;

/// The first `count` fields of one CSV record, or all of them when it has
/// fewer.
///
/// RFC 4180 quoting: a field may be quoted, a quoted field may hold commas
/// and newlines, and `""` inside it is one quote.
///
/// # Errors
/// Returns the message for a quoted field left open.
fn split(line: &str, member: &str, count: usize) -> Result<Vec<String>, String> {
    let mut chars = line.chars().peekable();
    let mut fields = Vec::new();
    while fields.len() < count {
        // Start of a field: a quote opens a quoted one.
        let mut quoted = chars.peek() == Some(&'"');
        if quoted {
            chars.next();
        }
        let mut value = String::new();
        let end = loop {
            match chars.next() {
                Some('"') if quoted => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        value.push('"');
                    } else {
                        quoted = false;
                    }
                }
                Some(',') if !quoted => break false,
                Some('\n' | '\r') | None if !quoted => break true,
                None => return Err(format!("{member}: an unterminated quoted field")),
                Some(c) => value.push(c),
            }
        };
        fields.push(value);
        if end {
            break;
        }
    }
    Ok(fields)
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
        let dump = read(&fixture()[..], false).expect("the fixture dump reads");
        assert_eq!(dump.names, ["serde", "tokio", "syn", "cc", "unicode-ident"]);
        assert_eq!(dump.popularity, None);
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
    fn read_trickle(body: Trickle) -> Result<Dump, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(read_body(Box::pin(agm_src_http::ReadBody(body)), false))
    }

    #[test]
    fn a_body_in_pieces_gives_the_same_names() {
        let body = Trickle {
            bytes: fixture(),
            at: 0,
            end: None,
        };
        let dump = read_trickle(body).expect("the fixture dump reads");
        assert_eq!(dump.names, ["serde", "tokio", "syn", "cc", "unicode-ident"]);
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
        let dump = read(&fixture()[..], false).expect("reads");
        assert!(dump.names.contains(&"syn".to_string()));
    }

    #[test]
    fn csv_fields_are_read_with_rfc4180_quoting() {
        let one = |line: &str, at: usize| fields(line, "t.csv", &[at]).map(|mut f| f.remove(0));
        assert_eq!(one("1,serde,x", 1).unwrap(), "serde");
        assert_eq!(one("1,\"with, comma\",x", 1).unwrap(), "with, comma");
        assert_eq!(one("1,\"a \"\"quote\"\"\",x", 1).unwrap(), "a \"quote\"");
        assert!(one("1,only", 2).is_err(), "too few fields");
        assert!(one("1,\"unterminated", 1).is_err());
        assert_eq!(
            fields("a,b,c,d\n", "t.csv", &[3, 0]).unwrap(),
            ["d".to_string(), "a".to_string()]
        );
    }

    #[test]
    fn a_quoted_field_may_span_lines() {
        // As the real crates.csv does: a readme over several lines, with a
        // doubled quote and a comma, before and after the name.
        let csv = "created_at,description,name,readme\n\
                   2020,\"one\nline, two\",serde,\"# Serde\n\n\"\"quoted\"\"\n\"\n\
                   2021,plain,tokio,\n";
        let mut names = Vec::new();
        let visited = table(&mut csv.as_bytes(), CRATES_CSV, &["name"], 10, &mut |row| {
            names.push(row[0].clone());
            Ok(())
        })
        .expect("reads");
        assert_eq!(names, ["serde", "tokio"]);
        assert_eq!(visited, 2);
        let error = table(
            &mut "name\n\"open\n".as_bytes(),
            CRATES_CSV,
            &["name"],
            10,
            &mut |_| Ok(()),
        )
        .expect_err("open");
        assert!(error.contains("unterminated"), "{error}");
    }

    #[test]
    fn a_header_without_a_name_column_is_refused() {
        assert!(column(CRATES_CSV, "id,other\n", "name").is_err());
        assert_eq!(column(CRATES_CSV, "id,name,c\n", "name").unwrap(), 1);
    }

    #[test]
    fn a_stream_that_is_not_a_dump_is_refused() {
        let error = read(&b"not a tar"[..], false).expect_err("not a dump");
        assert!(error.contains("dump"), "{error}");
    }

    /// The dump fixture of 2026-12-17: today's member order and headers,
    /// hand-made rows (`tests/fixtures/cargo/README.md`).
    fn popularity_fixture() -> Vec<u8> {
        let path = format!(
            "{}/../../tests/fixtures/cargo/db-dump-2026-12-17.tar.gz",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
    }

    /// The popularity list of [`popularity_fixture`], worked out by hand:
    /// `serde` 1.0.209 counts its first day of the window and not the day
    /// before, `tiny` has no download count and `gone` no version.
    const POPULARITY_GOLDEN: &str = "agm cargo-popularity/1\n\
        dump 2026-12-17T02:00:08.840673173Z\n\
        window 2026-09-19 2026-12-17\n\
        crate gone 7 0\n\
        crate serde 1000000 18\n\
        version 1.0.209 77000 3\n\
        version 1.0.210 78000 15\n\
        crate syn 800000 20\n\
        version 1.0.109 150000 20\n\
        version 2.0.0 200000 0\n\
        crate tiny 0 0\n\
        version 0.1.0 1200 0\n";

    #[test]
    fn the_dump_gives_the_golden_popularity_list_every_time() {
        let dump = read(&popularity_fixture()[..], true).expect("the fixture reads");
        assert_eq!(dump.names, ["serde", "syn", "gone", "tiny"]);
        let bytes = dump.popularity.expect("asked for").to_bytes().unwrap();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), POPULARITY_GOLDEN);
        let again = read(&popularity_fixture()[..], true).unwrap();
        assert_eq!(again.popularity.unwrap().to_bytes().unwrap(), bytes);
        // The names alone stop at crates.csv, and are the same.
        assert_eq!(
            read(&popularity_fixture()[..], false).unwrap().names,
            dump.names
        );
    }

    /// A gzipped dump of `members`, in that order, under one directory.
    fn dump_of(members: &[(&str, &str)]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for (name, text) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    format!("2026-12-17-020008/{name}"),
                    text.as_bytes(),
                )
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    const METADATA: (&str, &str) = ("metadata.json", "{\"timestamp\": \"2026-12-17T02:00:08Z\"}");
    const CRATES: (&str, &str) = ("data/crates.csv", "id,name\n1,a\n");
    const VERSIONS: (&str, &str) = (
        "data/versions.csv",
        "crate_id,crate_size,id,num\n1,10,7,1.0.0\n",
    );
    const DAILY: (&str, &str) = (
        "data/version_downloads.csv",
        "date,downloads,version_id\n2026-12-01,4,7\n",
    );

    #[test]
    fn tables_out_of_order_or_inconsistent_are_refused() {
        let ok = read(&dump_of(&[METADATA, CRATES, VERSIONS, DAILY])[..], true).unwrap();
        assert_eq!(
            (ok.popularity.unwrap().crates[0].recent, ok.left_out),
            (4, 0)
        );
        // A version no snapshot can carry is left out, its downloads with it.
        let long = format!("1.0.0-{}", "a".repeat(64));
        let versions = format!("crate_id,crate_size,id,num\n1,10,7,{long}\n");
        let members = [
            METADATA,
            CRATES,
            ("data/versions.csv", versions.as_str()),
            DAILY,
        ];
        let dump = read(&dump_of(&members)[..], true).unwrap();
        let krate = &dump.popularity.unwrap().crates[0];
        assert_eq!(
            (krate.versions.len(), krate.recent, dump.left_out),
            (0, 0, 1)
        );
        let refused = [
            (
                "daily before versions",
                vec![METADATA, CRATES, DAILY, VERSIONS],
                "before versions.csv",
            ),
            (
                "daily before metadata",
                vec![CRATES, VERSIONS, DAILY, METADATA],
                "before metadata.json",
            ),
            (
                "no daily",
                vec![METADATA, CRATES, VERSIONS],
                "no version_downloads.csv",
            ),
            (
                "an unknown version",
                vec![
                    METADATA,
                    CRATES,
                    VERSIONS,
                    (
                        "data/version_downloads.csv",
                        "date,downloads,version_id\n2026-12-01,4,8\n",
                    ),
                ],
                "unknown version",
            ),
            (
                "an unknown crate",
                vec![
                    METADATA,
                    CRATES,
                    (
                        "data/versions.csv",
                        "crate_id,crate_size,id,num\n2,10,7,1.0.0\n",
                    ),
                    DAILY,
                ],
                "unknown crate",
            ),
            (
                "a size that is no number",
                vec![
                    METADATA,
                    CRATES,
                    (
                        "data/versions.csv",
                        "crate_id,crate_size,id,num\n1,,7,1.0.0\n",
                    ),
                    DAILY,
                ],
                "not a number",
            ),
        ];
        for (what, members, expected) in refused {
            let error = read(&dump_of(&members)[..], true).expect_err(what);
            assert!(error.contains(expected), "{what}: {error}");
        }
    }

    /// E1: a real dump, named by `AGM_DB_DUMP`, read for its popularity in
    /// bounded memory: `cargo test --release -p agm-online
    /// real_dump_popularity -- --ignored --nocapture`. With
    /// `AGM_POPULARITY_OUT`, the blob is written there too.
    #[test]
    #[ignore = "needs a real dump: AGM_DB_DUMP=<db-dump.tar.gz>"]
    fn real_dump_popularity() {
        let path = std::env::var("AGM_DB_DUMP").expect("AGM_DB_DUMP names a dump");
        let started = std::time::Instant::now();
        let file = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
        let dump = read(file, true).unwrap();
        let popularity = dump.popularity.unwrap();
        let read_in = started.elapsed();
        let bytes = popularity.to_bytes().unwrap();
        let versions: usize = popularity
            .crates
            .iter()
            .map(|krate| krate.versions.len())
            .sum();
        let peak = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status
                    .lines()
                    .find(|line| line.starts_with("VmHWM:"))
                    .map(ToString::to_string)
            })
            .unwrap_or_default();
        println!(
            "{} names, {} crates, {versions} versions ({} left out), window {} to {}; \
             read in {read_in:.1?}; blob {} bytes; peak {peak}",
            dump.names.len(),
            popularity.crates.len(),
            dump.left_out,
            popularity.first_day,
            popularity.last_day,
            bytes.len()
        );
        assert_eq!(
            agm_src_cargo::popularity::Popularity::parse(&bytes).unwrap(),
            popularity
        );
        // For E3's measurement (`agm-src-cargo`'s `top_n`).
        if let Ok(out) = std::env::var("AGM_POPULARITY_OUT") {
            std::fs::write(out, &bytes).unwrap();
        }
    }
}
