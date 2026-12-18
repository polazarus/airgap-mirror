//! The fetch index: what the online side knows about each URL it mirrored.
//!
//! Each upstream's index is a table of the online store (R72, DESIGN §3.5),
//! one entry per URL ([`agm_core::store::FetchTable`]). A [`FetchIndex`]
//! reads the entries it is asked about from the table, keeps those that
//! changed, and writes them back when saved; nothing else is held, so a
//! sync of millions of URLs holds what it changed since its last save.
//!
//! Before store format 3 the index was a CJSON document per upstream, with
//! the tag [`FORMAT`]; [`FetchIndex::read_legacy`] reads one once, for the
//! migration. Its parsing is strict: unknown fields, duplicate URLs and
//! malformed hashes are errors, and the format tag must be exactly
//! [`FORMAT`].

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::fmt;
use std::io;

use agm_core::cjson;
use agm_core::store::{FetchTable, Hash};

/// The format tag of a fetch index document, before store format 3.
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

/// An entry as the table stores it, its URL being the key: CJSON, its
/// fields in this order, a validator only when there is one.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    sha256: String,
    size: cjson::Int53,
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    etag: Option<String>,
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    last_modified: Option<String>,
}

/// An entry as a line of `agm debug fetch-index`, and of the hash that is
/// an `http` snapshot's upstream point: the URL first, then as stored.
#[derive(serde::Serialize)]
struct Line<'a> {
    url: &'a str,
    sha256: String,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_modified: Option<&'a str>,
}

impl IndexEntry {
    /// The value the table stores for this entry.
    fn stored(&self) -> Result<Vec<u8>, Error> {
        let size = cjson::Int53::try_from(self.size)
            .map_err(|_| Error::Store(format!("{}: size too large", self.url)))?;
        cjson::to_vec(&Stored {
            sha256: self.sha256.to_hex(),
            size,
            etag: self.etag.clone(),
            last_modified: self.last_modified.clone(),
        })
        .map_err(|error| Error::Store(format!("{}: {error}", self.url)))
    }

    /// The entry of `url` from the value the table stores.
    fn from_stored(url: &str, value: &[u8]) -> Result<Self, Error> {
        let bad = |what: String| Error::Store(format!("the entry of {url}: {what}"));
        let stored: Stored = cjson::from_reader(value).map_err(|error| bad(error.to_string()))?;
        Ok(Self {
            url: url.to_string(),
            etag: stored.etag,
            last_modified: stored.last_modified,
            sha256: Hash::from_hex(&stored.sha256).map_err(|error| bad(error.to_string()))?,
            size: stored.size.get(),
        })
    }

    /// This entry as one line of CJSON, with its newline.
    fn write_line(&self, out: &mut dyn io::Write) -> io::Result<()> {
        cjson::to_writer(
            &mut *out,
            &Line {
                url: &self.url,
                sha256: self.sha256.to_hex(),
                size: self.size,
                etag: self.etag.as_deref(),
                last_modified: self.last_modified.as_deref(),
            },
        )
        .map_err(io::Error::other)?;
        out.write_all(b"\n")
    }
}

/// A fetch index: the table of an upstream, and the entries changed since
/// it was last saved.
#[derive(Clone, Default)]
pub struct FetchIndex {
    /// Where the saved entries are; none for an index held in memory
    /// only.
    table: Option<FetchTable>,
    /// The entries changed since the last save, by URL.
    changed: BTreeSet<ByUrl>,
}

impl fmt::Debug for FetchIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchIndex")
            .field("upstream", &self.table.as_ref().map(FetchTable::upstream))
            .field("changed", &self.changed.len())
            .finish()
    }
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
    /// An empty index held in memory only, for tests: [`Self::save`] keeps
    /// its entries.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            table: None,
            changed: BTreeSet::new(),
        }
    }

    /// The index kept in `table`.
    #[must_use]
    pub const fn on(table: FetchTable) -> Self {
        Self {
            table: Some(table),
            changed: BTreeSet::new(),
        }
    }

    /// Insert `entry`, replacing any entry that had the same URL; it is
    /// written at the next [`Self::save`].
    pub fn insert(&mut self, entry: IndexEntry) {
        self.changed.replace(ByUrl(entry));
    }

    /// The entry for `url`, if the index has one.
    ///
    /// # Errors
    /// Returns [`Error::Store`] when the table cannot be read, or holds a
    /// value that is not an entry.
    pub fn get(&self, url: &str) -> Result<Option<IndexEntry>, Error> {
        if let Some(entry) = self.changed.get(url) {
            return Ok(Some(entry.0.clone()));
        }
        let Some(table) = &self.table else {
            return Ok(None);
        };
        match table
            .get(url)
            .map_err(|error| Error::Store(error.to_string()))?
        {
            Some(value) => IndexEntry::from_stored(url, &value).map(Some),
            None => Ok(None),
        }
    }

    /// How many entries changed since the last save.
    #[must_use]
    pub fn changed(&self) -> usize {
        self.changed.len()
    }

    /// Write the changed entries to the table, in one transaction, and
    /// forget them: they are read from the table from now on. An entry
    /// changed back to what the table has is not written. An index in
    /// memory only keeps them. How many were written.
    ///
    /// # Errors
    /// Returns [`Error::Store`] when the table cannot be written.
    pub fn save(&mut self) -> Result<usize, Error> {
        let Some(table) = &self.table else {
            return Ok(0);
        };
        let values = self
            .changed
            .iter()
            .map(|entry| Ok((entry.0.url.as_str(), entry.0.stored()?)))
            .collect::<Result<Vec<_>, Error>>()?;
        let written = table
            .put(values.iter().map(|(url, value)| (*url, value.as_slice())))
            .map_err(|error| Error::Store(error.to_string()))?;
        self.changed.clear();
        Ok(written)
    }

    /// Hand `visit` every entry, saved or changed, in URL order.
    ///
    /// # Errors
    /// Returns [`Error::Store`] when the table cannot be read or holds a
    /// value that is not an entry, or `visit`'s error.
    pub fn walk(
        &self,
        visit: &mut dyn FnMut(&IndexEntry) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut changed = self.changed.iter().map(|entry| &entry.0).peekable();
        if let Some(table) = &self.table {
            // An error of ours goes through the table's walk as text, and
            // comes back as itself.
            let mut failed = None;
            let walked = table.walk(&mut |url, value| {
                let mut step = || {
                    while let Some(entry) = changed.next_if(|entry| entry.url.as_str() < url) {
                        visit(entry)?;
                    }
                    // A changed entry stands for the saved one.
                    if let Some(entry) = changed.next_if(|entry| entry.url == url) {
                        return visit(entry);
                    }
                    visit(&IndexEntry::from_stored(url, value)?)
                };
                let result = step();
                result.map_err(|error| {
                    let text = error.to_string();
                    failed = Some(error);
                    agm_core::store::Error::Backend(text.into())
                })
            });
            if let Err(error) = walked {
                return Err(failed.unwrap_or_else(|| Error::Store(error.to_string())));
            }
        }
        for entry in changed {
            visit(entry)?;
        }
        Ok(())
    }

    /// Every entry as a line of CJSON, in URL order (`agm debug
    /// fetch-index`): `url`, `sha256`, `size`, then `etag` and
    /// `last_modified` when there are.
    ///
    /// # Errors
    /// As [`Self::walk`], or `out`'s error.
    pub fn write_lines(&self, out: &mut dyn io::Write) -> Result<(), Error> {
        self.walk(&mut |entry| {
            entry
                .write_line(out)
                .map_err(|error| Error::Store(format!("writing: {error}")))
        })
    }

    /// The SHA-256 of [`Self::write_lines`]: an `http` snapshot's upstream
    /// point.
    ///
    /// # Errors
    /// As [`Self::walk`].
    pub fn digest(&self) -> Result<Hash, Error> {
        struct Hashing(agm_core::store::Hasher);
        impl io::Write for Hashing {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut hashing = Hashing(Hash::hasher());
        self.write_lines(&mut hashing)?;
        Ok(hashing.0.finish().0)
    }

    /// The index `table` held once a `fetch-index/1` document, `text`, is
    /// written into it, for the migration to store format 3 (R72): its
    /// entries are changed, until [`Self::save`].
    ///
    /// # Errors
    /// Returns [`Error::Cjson`] for text that is not valid CJSON (including
    /// duplicate object keys), [`Error::UnknownField`] for a field this
    /// format does not define, [`Error::MissingField`] for a missing
    /// required field, [`Error::DuplicateUrl`] for two entries with one URL
    /// and [`Error::Field`] for a malformed hash or size.
    pub fn read_legacy(text: &str, table: Option<FetchTable>) -> Result<Self, Error> {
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
        let mut index = sink.index;
        index.table = table;
        Ok(index)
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
            if self.index.changed.contains(entry.url.as_str()) {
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
    /// The store's table could not be read or written, or holds a value
    /// that is not an entry.
    Store(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Cjson(error) => write!(f, "invalid CJSON: {error}"),
            Error::UnknownField(field) => write!(f, "unknown field {field:?}"),
            Error::MissingField(field) => write!(f, "missing field {field:?}"),
            Error::DuplicateUrl(url) => write!(f, "duplicate url {url:?}"),
            Error::Field { path, what } => write!(f, "field {path:?}: {what}"),
            Error::Store(what) => write!(f, "the fetch index: {what}"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use agm_core::store::Store;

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

    /// Entries go to the table when saved, and are read back from it; a
    /// walk merges the saved and the changed in URL order; the lines are
    /// golden (decision 43).
    #[test]
    fn entries_are_saved_to_the_table_and_walked_in_order() {
        let dir = agm_testutil::TestDir::new("fetch-table");
        let store = Store::open(&dir.join("store")).unwrap();
        let mut index = FetchIndex::on(store.fetch_table("up"));
        index.insert(entry(
            "https://example.test/b",
            Some("\"2\""),
            None,
            b"second",
        ));
        index.insert(entry("https://example.test/d", None, None, b"d"));
        assert_eq!(index.changed(), 2);
        assert_eq!(index.save().unwrap(), 2);
        assert_eq!(index.changed(), 0);
        // The same entry again is not written.
        index.insert(entry("https://example.test/d", None, None, b"d"));
        assert_eq!((index.changed(), index.save().unwrap()), (1, 0));
        let reopened = FetchIndex::on(store.fetch_table("up"));
        assert_eq!(
            reopened
                .get("https://example.test/b")
                .unwrap()
                .unwrap()
                .size,
            6
        );
        assert_eq!(reopened.get("https://example.test/x").unwrap(), None);
        assert_eq!(
            FetchIndex::on(store.fetch_table("other"))
                .get("https://example.test/b")
                .unwrap(),
            None
        );
        index.insert(entry(
            "https://example.test/a",
            None,
            Some("2026-12-08T19:47:50Z"),
            b"first",
        ));
        index.insert(entry(
            "https://example.test/b",
            Some("\"3\""),
            None,
            b"third",
        ));
        index.insert(entry("https://example.test/c\n", None, None, b"c"));
        let mut out = Vec::new();
        index.write_lines(&mut out).unwrap();
        let hash = |body: &[u8]| Hash::of(body).to_hex();
        assert_eq!(
            String::from_utf8(out.clone()).unwrap(),
            format!(
                "{{\"url\":\"https://example.test/a\",\"sha256\":\"{}\",\"size\":5,\"last_modified\":\"2026-12-08T19:47:50Z\"}}\n\
                 {{\"url\":\"https://example.test/b\",\"sha256\":\"{}\",\"size\":5,\"etag\":\"\\\"3\\\"\"}}\n\
                 {{\"url\":\"https://example.test/c\\n\",\"sha256\":\"{}\",\"size\":1}}\n\
                 {{\"url\":\"https://example.test/d\",\"sha256\":\"{}\",\"size\":1}}\n",
                hash(b"first"),
                hash(b"third"),
                hash(b"c"),
                hash(b"d"),
            )
        );
        assert_eq!(index.digest().unwrap(), Hash::of(&out));
        index.save().unwrap();
        let mut again = Vec::new();
        FetchIndex::on(store.fetch_table("up"))
            .write_lines(&mut again)
            .unwrap();
        assert_eq!(again, out);
    }

    /// A stored value that is not an entry is an error, not an absence.
    #[test]
    fn a_damaged_value_is_an_error() {
        let dir = agm_testutil::TestDir::new("fetch-damaged");
        let store = Store::open(&dir.join("store")).unwrap();
        let table = store.fetch_table("up");
        table
            .put([("u", b"{\"sha256\":\"x\",\"size\":1}".as_slice())])
            .unwrap();
        table
            .put([("v", b"{\"size\":1,\"etag\":null}".as_slice())])
            .unwrap();
        let index = FetchIndex::on(table);
        assert!(matches!(index.get("u"), Err(Error::Store(_))));
        assert!(matches!(index.get("v"), Err(Error::Store(_))));
        assert!(index.walk(&mut |_| Ok(())).is_err());
    }

    #[test]
    fn a_legacy_document_is_read_into_the_table() {
        let dir = agm_testutil::TestDir::new("fetch-legacy");
        let store = Store::open(&dir.join("store")).unwrap();
        let a = Hash::of(b"first").to_hex();
        let b = Hash::of(b"second").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[\
             {{\"etag\":null,\"last_modified\":\"2026-12-08T19:47:50Z\",\"sha256\":\"{a}\",\"size\":5,\"url\":\"https://example.test/a\"}},\
             {{\"etag\":\"\\\"2\\\"\",\"last_modified\":null,\"sha256\":\"{b}\",\"size\":6,\"url\":\"https://example.test/b\"}}]}}"
        );
        let mut legacy = FetchIndex::read_legacy(&text, Some(store.fetch_table("up"))).unwrap();
        legacy.save().unwrap();
        let index = FetchIndex::on(store.fetch_table("up"));
        assert_eq!(
            index.get("https://example.test/a").unwrap(),
            Some(entry(
                "https://example.test/a",
                None,
                Some("2026-12-08T19:47:50Z"),
                b"first"
            ))
        );
        assert_eq!(
            index.get("https://example.test/b").unwrap(),
            Some(entry(
                "https://example.test/b",
                Some("\"2\""),
                None,
                b"second"
            ))
        );
    }

    #[test]
    fn a_legacy_document_with_an_unknown_field_is_refused() {
        let hash = Hash::of(b"body").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{hash}\",\"size\":4,\"extra\":0}}]}}"
        );
        assert!(matches!(
            FetchIndex::read_legacy(&text, None),
            Err(Error::UnknownField(_))
        ));
    }

    #[test]
    fn a_legacy_document_with_a_duplicate_url_is_refused() {
        let first = Hash::of(b"first").to_hex();
        let second = Hash::of(b"second").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{first}\",\"size\":5}},{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{second}\",\"size\":6}}]}}"
        );
        assert!(matches!(
            FetchIndex::read_legacy(&text, None),
            Err(Error::DuplicateUrl(_))
        ));
    }

    #[test]
    fn a_legacy_document_without_a_size_is_refused() {
        let hash = Hash::of(b"body").to_hex();
        let text = format!(
            "{{\"agm\":\"fetch-index/1\",\"entries\":[{{\"url\":\"u\",\"etag\":null,\"last_modified\":null,\"sha256\":\"{hash}\"}}]}}"
        );
        assert!(matches!(
            FetchIndex::read_legacy(&text, None),
            Err(Error::MissingField(_))
        ));
    }
}
