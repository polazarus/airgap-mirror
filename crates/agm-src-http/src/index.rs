//! The fetch index: what the online side knows about each URL it mirrored.
//!
//! The index is CJSON (protocol §1) with the tag [`FORMAT`]. Entries are
//! sorted by URL when written. Parsing is strict: unknown fields,
//! duplicate URLs and malformed hashes are errors, and the format tag
//! must be exactly [`FORMAT`].

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;

use agm_core::cjson;
use agm_core::store::Hash;

/// The format tag of a fetch index (protocol §3.3).
pub const FORMAT: &str = "fetch-index/1";

/// One URL the online side mirrored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// The URL.
    pub url: String,
    /// The validator the online side sent last time, when it has one.
    pub etag: Option<String>,
    /// The `Last-Modified` validator the online side sent last time.
    pub last_modified: Option<String>,
    /// The SHA-256 of the body at this URL.
    pub sha256: Hash,
    /// The length of the body in bytes.
    pub size: u64,
}

/// A fetch index: its entries keyed by URL, in URL order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchIndex {
    /// Each entry once, found by its own URL: a full cargo mirror's index
    /// has millions, so the URL is not kept twice (E11).
    entries: BTreeSet<ByUrl>,
}

/// An entry ordered and compared by its URL alone, so the set finds it by
/// the URL.
#[derive(Clone, Debug)]
struct ByUrl(IndexEntry);

impl Borrow<str> for ByUrl {
    fn borrow(&self) -> &str {
        &self.0.url
    }
}

impl PartialEq for ByUrl {
    fn eq(&self, other: &Self) -> bool {
        self.0.url == other.0.url
    }
}

impl Eq for ByUrl {}

impl PartialOrd for ByUrl {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ByUrl {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.url.cmp(&other.0.url)
    }
}

impl FetchIndex {
    /// An empty index.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeSet::new(),
        }
    }

    /// Insert `entry`, replacing any entry that had the same URL.
    pub fn insert(&mut self, entry: IndexEntry) {
        self.entries.replace(ByUrl(entry));
    }

    /// The entry for `url`, if the index has one.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<&IndexEntry> {
        self.entries.get(url).map(|entry| &entry.0)
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the index has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Serialise the index as CJSON, with entries sorted by URL.
    #[must_use]
    pub fn to_cjson(&self) -> String {
        let mut out = Vec::new();
        // Writing to a `Vec` cannot fail, and CJSON is UTF-8.
        let _ = self.write_cjson(&mut out);
        String::from_utf8(out).unwrap_or_default()
    }

    /// [`Self::to_cjson`] into `out`, an entry at a time, so the text of a
    /// large index is never whole in memory (E11).
    ///
    /// # Errors
    /// Returns the error of `out`.
    pub fn write_cjson(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let mut text = String::new();
        text.push_str("{\"agm\":");
        write_string(&mut text, FORMAT);
        text.push_str(",\"entries\":[");
        for (position, entry) in self.entries.iter().enumerate() {
            if position > 0 {
                text.push(',');
            }
            write_entry(&mut text, &entry.0);
            out.write_all(text.as_bytes())?;
            text.clear();
        }
        text.push_str("]}");
        out.write_all(text.as_bytes())
    }

    /// Parse a fetch index from CJSON.
    ///
    /// # Errors
    /// Returns [`Error::Cjson`] for text that is not valid CJSON (including
    /// duplicate object keys), [`Error::UnknownField`] for a field this
    /// format does not define, [`Error::MissingField`] for a missing
    /// required field, [`Error::DuplicateUrl`] for two entries with one URL
    /// and [`Error::Field`] for a malformed hash or size.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        // Entries are converted as they are parsed, not kept as a tree: an
        // index can hold a million URLs (check C5).
        let mut sink = EntrySink {
            index: Self::new(),
            error: None,
        };
        let value = match cjson::from_cjson_with(text, &mut sink) {
            Ok(value) => value,
            Err(cjson::Error::Rejected) => {
                return Err(sink
                    .error
                    .unwrap_or_else(|| invalid("entries", "an entry was rejected")));
            }
            Err(error) => return Err(Error::Cjson(error)),
        };
        let root = value
            .as_object()
            .ok_or_else(|| invalid("$", "expected an object"))?;
        for key in root.keys() {
            if !matches!(key.as_str(), "agm" | "entries") {
                return Err(Error::UnknownField(key.clone()));
            }
        }
        let format = root
            .get("agm")
            .and_then(|value| value.as_str())
            .ok_or_else(|| invalid("agm", "expected a string"))?;
        if format != FORMAT {
            return Err(Error::Field {
                path: "agm".to_string(),
                what: "expected `fetch-index/1`",
            });
        }
        root.get("entries")
            .and_then(|value| value.as_array())
            .ok_or_else(|| invalid("entries", "expected an array"))?;
        Ok(sink.index)
    }
}

/// Takes the entries of a fetch index as they are parsed.
struct EntrySink {
    /// The index so far.
    index: FetchIndex,
    /// Why an entry was refused.
    error: Option<Error>,
}

impl cjson::ItemSink for EntrySink {
    fn takes(&self, path: &[cjson::Step]) -> bool {
        matches!(path, [cjson::Step::Key(key)] if key == "entries")
    }

    fn item(&mut self, path: &[cjson::Step], item: cjson::Value) -> bool {
        let position = match path.last() {
            Some(cjson::Step::Index(position)) => *position,
            _ => 0,
        };
        let result = entry(&item, position).and_then(|entry| {
            if self.index.get(entry.url.as_str()).is_some() {
                return Err(Error::DuplicateUrl(entry.url));
            }
            self.index.insert(entry);
            Ok(())
        });
        match result {
            Ok(()) => true,
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }
}

/// One entry of a fetch index, checked.
fn entry(item: &cjson::Value, position: usize) -> Result<IndexEntry, Error> {
    let path = format!("entries[{position}]");
    let object = item
        .as_object()
        .ok_or_else(|| invalid(&path, "expected an object"))?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "url" | "etag" | "last_modified" | "sha256" | "size"
        ) {
            return Err(Error::UnknownField(format!("{path}.{key}")));
        }
    }
    let get = |key: &str| object.get(key);
    let required_string = |key: &str| -> Result<String, Error> {
        match get(key) {
            None => Err(Error::MissingField(key.to_string())),
            Some(value) => value
                .as_str()
                .map(ToString::to_string)
                .ok_or_else(|| Error::Field {
                    path: key.to_string(),
                    what: "expected a string",
                }),
        }
    };
    let required_u64 = |key: &str| -> Result<u64, Error> {
        match get(key) {
            None => Err(Error::MissingField(key.to_string())),
            Some(value) => value.as_u64().ok_or_else(|| Error::Field {
                path: key.to_string(),
                what: "expected a non-negative integer",
            }),
        }
    };
    let optional_string = |key: &str| -> Result<Option<String>, Error> {
        match get(key) {
            None => Ok(None),
            Some(value) if value.is_null() => Ok(None),
            Some(value) => value
                .as_str()
                .map(|text| Some(text.to_string()))
                .ok_or_else(|| Error::Field {
                    path: key.to_string(),
                    what: "expected a string or null",
                }),
        }
    };
    let url = required_string("url")?;
    let sha256_text = required_string("sha256")?;
    let sha256 = Hash::from_hex(&sha256_text).map_err(|_| Error::Field {
        path: "sha256".to_string(),
        what: "expected a lowercase SHA-256 hex string",
    })?;
    let size = required_u64("size")?;
    let etag = optional_string("etag")?;
    let last_modified = optional_string("last_modified")?;
    Ok(IndexEntry {
        url,
        etag,
        last_modified,
        sha256,
        size,
    })
}

/// Write `entry` as one JSON object, with keys in CJSON order.
fn write_entry(out: &mut String, entry: &IndexEntry) {
    out.push('{');
    out.push_str("\"etag\":");
    write_optional_string(out, entry.etag.as_deref());
    out.push_str(",\"last_modified\":");
    write_optional_string(out, entry.last_modified.as_deref());
    out.push_str(",\"sha256\":");
    write_string(out, &entry.sha256.to_hex());
    out.push_str(",\"size\":");
    out.push_str(&entry.size.to_string());
    out.push_str(",\"url\":");
    write_string(out, &entry.url);
    out.push('}');
}

/// Write an optional string, or `null`.
fn write_optional_string(out: &mut String, value: Option<&str>) {
    match value {
        Some(text) => write_string(out, text),
        None => out.push_str("null"),
    }
}

/// Write `text` as a JSON string with the JCS escapes.
fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if u32::from(character) < 0x20 => {
                use std::fmt::Write as _;
                // Writing to a `String` cannot fail.
                let _ = write!(out, "\\u{:04x}", u32::from(character));
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

/// An error in a fetch index, while writing or reading one.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The text is not valid CJSON, including duplicate object keys.
    Cjson(cjson::Error),
    /// The document has a field this format does not define.
    UnknownField(String),
    /// A required field is absent.
    MissingField(String),
    /// Two entries in one document share a URL.
    DuplicateUrl(String),
    /// A field has the wrong type or an invalid value.
    Field {
        /// The field's path.
        path: String,
        /// What is wrong with it.
        what: &'static str,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cjson(error) => write!(f, "invalid CJSON: {error}"),
            Error::UnknownField(field) => write!(f, "unknown field {field:?}"),
            Error::MissingField(field) => write!(f, "missing field {field:?}"),
            Error::DuplicateUrl(url) => write!(f, "duplicate url {url:?}"),
            Error::Field { path, what } => write!(f, "field {path:?}: {what}"),
        }
    }
}

impl std::error::Error for Error {}

/// A field error with a static description.
fn invalid(path: &str, what: &'static str) -> Error {
    Error::Field {
        path: path.to_string(),
        what,
    }
}

/// The URLs a run must fetch: entries that are new or whose `etag` or
/// `last_modified` differs from `seen`.
///
/// `seen` holds the URLs the caller already has with their validators.
/// The result is sorted by URL and contains only URLs in `index`.
#[must_use]
pub fn diff(index: &FetchIndex, seen: &[(String, Option<String>, Option<String>)]) -> Vec<String> {
    let known: BTreeMap<&str, (Option<&str>, Option<&str>)> = seen
        .iter()
        .map(|(url, etag, last_modified)| {
            (url.as_str(), (etag.as_deref(), last_modified.as_deref()))
        })
        .collect();
    index
        .entries
        .iter()
        .map(|entry| (&entry.0.url, &entry.0))
        .filter_map(|(url, entry)| {
            let current = (entry.etag.as_deref(), entry.last_modified.as_deref());
            match known.get(url.as_str()) {
                Some(previous) if previous == &current => None,
                _ => Some(url.clone()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        body: &[u8],
    ) -> IndexEntry {
        IndexEntry {
            url: url.to_string(),
            etag: etag.map(ToString::to_string),
            last_modified: last_modified.map(ToString::to_string),
            sha256: Hash::of(body),
            size: u64::try_from(body.len()).expect("a length fits in a `u64`"),
        }
    }

    #[test]
    fn round_trips_through_cjson() {
        let mut index = FetchIndex::new();
        index.insert(entry(
            "https://example.test/b",
            Some("\"2\""),
            None,
            b"second",
        ));
        index.insert(entry(
            "https://example.test/a",
            None,
            Some("2026-12-08T19:47:50Z"),
            b"first",
        ));
        let text = index.to_cjson();
        assert!(text.starts_with("{\"agm\":\"fetch-index/1\",\"entries\":["));
        let parsed = FetchIndex::from_cjson(&text).expect("the index parses");
        assert_eq!(index, parsed);
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed
                .get("https://example.test/a")
                .expect("the a entry")
                .size,
            5
        );
    }

    #[test]
    fn from_cjson_rejects_an_unknown_field() {
        let hash = Hash::of(b"body").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{hash}\",\"size\":4,\"extra\":0}}]}}"
        );
        assert!(matches!(
            FetchIndex::from_cjson(&text),
            Err(Error::UnknownField(_))
        ));
    }

    #[test]
    fn from_cjson_rejects_a_duplicate_url() {
        let first = Hash::of(b"first").to_hex();
        let second = Hash::of(b"second").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{first}\",\"size\":5}},{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{second}\",\"size\":6}}]}}"
        );
        assert!(matches!(
            FetchIndex::from_cjson(&text),
            Err(Error::DuplicateUrl(_))
        ));
    }

    #[test]
    fn from_cjson_rejects_a_missing_required_field() {
        let hash = Hash::of(b"body").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{hash}\"}}]}}"
        );
        assert!(matches!(
            FetchIndex::from_cjson(&text),
            Err(Error::MissingField(_))
        ));
    }

    #[test]
    fn to_cjson_emits_entries_sorted_by_url() {
        let mut index = FetchIndex::new();
        index.insert(entry("https://example.test/z", None, None, b"z"));
        index.insert(entry("https://example.test/a", None, None, b"a"));
        let text = index.to_cjson();
        let z = text.find("https://example.test/z").expect("the z entry");
        let a = text.find("https://example.test/a").expect("the a entry");
        assert!(a < z);
    }

    #[test]
    fn diff_returns_only_changed_and_new_urls_sorted() {
        let mut index = FetchIndex::new();
        index.insert(entry("https://example.test/a", None, None, b"a"));
        index.insert(entry("https://example.test/b", Some("\"1\""), None, b"b"));
        index.insert(entry(
            "https://example.test/c",
            Some("\"3\""),
            Some("2026-12-08T19:47:50Z"),
            b"c",
        ));
        let seen = vec![
            ("https://example.test/a".to_string(), None, None),
            (
                "https://example.test/b".to_string(),
                Some("\"2\"".to_string()),
                None,
            ),
            ("https://example.test/z".to_string(), None, None),
        ];
        assert_eq!(
            diff(&index, &seen),
            vec![
                "https://example.test/b".to_string(),
                "https://example.test/c".to_string(),
            ]
        );
    }
}
