//! Snapshot tree nodes (protocol §3.2).
//!
//! A node is either a **directory** (a sorted list of entries) or a
//! **bucket** (a partition of a large directory by hash prefix). Both are
//! binary blobs with a fixed encoding, so the same content always gives
//! the same bytes and therefore the same hash.
//!
//! Directory nodes hold at most [`BUCKET_THRESHOLD`] entries; a larger
//! directory must be a bucket node, whose children are directory nodes or
//! deeper bucket nodes.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

use crate::store::{Hash, Store};

/// The node magic (protocol §3.2).
pub const MAGIC: &[u8; 4] = b"AGMT";

/// The node format version.
pub const VERSION: u8 = 1;

/// A directory with more entries than this must be stored as a bucket.
pub const BUCKET_THRESHOLD: usize = 4096;

/// The attribute tag for a content type.
pub const ATTR_CONTENT_TYPE: u8 = 1;

/// The attribute tag for a last-modified timestamp.
pub const ATTR_LAST_MODIFIED: u8 = 2;

/// The longest content type, in bytes.
pub const MAX_CONTENT_TYPE: usize = 127;

/// The longest entry name, in bytes.
pub const MAX_NAME: usize = 255;

/// A node attribute (protocol §3.2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attr {
    /// Tag 1: an ASCII media type. Present only when the source's default
    /// mapping would give the wrong type.
    ContentType(String),
    /// Tag 2: an RFC 3339 timestamp, used for HTTP `Last-Modified`.
    LastModified(String),
}

impl Attr {
    /// The attribute's tag.
    #[must_use]
    pub fn tag(&self) -> u8 {
        match self {
            Attr::ContentType(_) => ATTR_CONTENT_TYPE,
            Attr::LastModified(_) => ATTR_LAST_MODIFIED,
        }
    }

    fn value(&self) -> &str {
        match self {
            Attr::ContentType(value) | Attr::LastModified(value) => value,
        }
    }
}

/// What an entry points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// A file leaf.
    File,
    /// A tree node.
    Tree,
}

impl EntryKind {
    fn byte(self) -> u8 {
        match self {
            EntryKind::File => 0,
            EntryKind::Tree => 1,
        }
    }
}

/// One entry of a directory node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The entry name: a percent-decoded path segment.
    pub name: String,
    /// Whether the entry is a file leaf or a tree node.
    pub kind: EntryKind,
    /// The hash of the leaf or of the child node.
    pub hash: Hash,
    /// The file's byte length, or the sum of the file bytes below a tree.
    pub size: u64,
    /// Attributes, sorted by tag and unique.
    pub attrs: Vec<Attr>,
}

impl Entry {
    /// A file leaf.
    #[must_use]
    pub fn file(name: impl Into<String>, hash: Hash, size: u64) -> Self {
        Self {
            name: name.into(),
            kind: EntryKind::File,
            hash,
            size,
            attrs: Vec::new(),
        }
    }

    /// A subtree entry.
    #[must_use]
    pub fn tree(name: impl Into<String>, hash: Hash, size: u64) -> Self {
        Self {
            name: name.into(),
            kind: EntryKind::Tree,
            hash,
            size,
            attrs: Vec::new(),
        }
    }
}

/// One child of a bucket node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketChild {
    /// The hash prefix the child collects.
    pub prefix: u8,
    /// The hash of the child node.
    pub hash: Hash,
    /// The sum of the file bytes below the child.
    pub bytes: u64,
}

/// A tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    /// A directory node: at most [`BUCKET_THRESHOLD`] entries.
    Directory(Vec<Entry>),
    /// A bucket node at `depth`: children keyed by `H(name)[depth]`.
    Bucket {
        /// The depth of this bucket.
        depth: u8,
        /// The children, sorted by prefix.
        children: Vec<BucketChild>,
    },
}

/// A tree-node error.
#[derive(Debug)]
pub enum Error {
    /// A name that the protocol does not allow.
    InvalidName(String),
    /// Entries were not sorted by name bytes, or a name repeats.
    EntriesNotSorted,
    /// Attributes were not sorted by tag, or a tag repeats.
    AttrsNotSorted,
    /// A content type that is not ASCII or too long.
    InvalidContentType(String),
    /// A last-modified value that is not RFC 3339 UTC.
    InvalidTimestamp(String),
    /// A directory with more entries than [`BUCKET_THRESHOLD`].
    TooManyEntries(usize),
    /// A bucket with more than 255 children, or nesting deeper than 255.
    BucketTooDeep,
    /// The blob is not a node: bad magic, version or reserved bytes.
    BadMagic,
    /// A version this reader does not know.
    BadVersion(u8),
    /// A node type this reader does not know.
    BadNodeType(u8),
    /// Non-zero reserved bytes or an unknown attribute tag.
    ReservedNotZero,
    /// The blob ends in the middle of a field.
    UnexpectedEnd,
    /// Bytes are left over after the node.
    TrailingBytes,
    /// A name that is not UTF-8.
    NameNotUtf8,
    /// A store error while writing a node.
    Store(crate::store::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::InvalidName(name) => write!(f, "invalid entry name {name:?}"),
            Error::EntriesNotSorted => write!(f, "entries are not sorted by name"),
            Error::AttrsNotSorted => write!(f, "attributes are not sorted by tag"),
            Error::InvalidContentType(value) => write!(f, "invalid content type {value:?}"),
            Error::InvalidTimestamp(value) => {
                write!(f, "invalid last-modified {value:?}, want RFC 3339 UTC")
            }
            Error::TooManyEntries(count) => {
                write!(
                    f,
                    "directory has {count} entries, more than {BUCKET_THRESHOLD}"
                )
            }
            Error::BucketTooDeep => write!(f, "bucket nesting is too deep"),
            Error::BadMagic => write!(f, "not a tree node"),
            Error::BadVersion(version) => write!(f, "unknown tree node version {version}"),
            Error::BadNodeType(kind) => write!(f, "unknown tree node type {kind}"),
            Error::ReservedNotZero => write!(f, "reserved bytes are not zero"),
            Error::UnexpectedEnd => write!(f, "tree node ends unexpectedly"),
            Error::TrailingBytes => write!(f, "trailing bytes after the tree node"),
            Error::NameNotUtf8 => write!(f, "an entry name is not UTF-8"),
            Error::Store(e) => write!(f, "store error: {e}"),
        }
    }
}

impl PartialEq for Error {
    fn eq(&self, other: &Self) -> bool {
        // `Store` wraps a foreign error without `PartialEq`; the other
        // variants compare structurally.
        match (self, other) {
            (Error::InvalidName(a), Error::InvalidName(b))
            | (Error::InvalidContentType(a), Error::InvalidContentType(b))
            | (Error::InvalidTimestamp(a), Error::InvalidTimestamp(b)) => a == b,
            (Error::TooManyEntries(a), Error::TooManyEntries(b)) => a == b,
            (Error::BadVersion(a), Error::BadVersion(b))
            | (Error::BadNodeType(a), Error::BadNodeType(b)) => a == b,
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        }
    }
}

impl Eq for Error {}

impl std::error::Error for Error {}

impl From<crate::store::Error> for Error {
    fn from(e: crate::store::Error) -> Self {
        Error::Store(e)
    }
}

/// Whether `name` is a valid entry name (protocol §3.2).
///
/// 1–255 bytes of UTF-8, no `/` and no NUL, and not `..`. `.` is reserved
/// for the content of the directory URL itself, so it is allowed here.
#[must_use]
pub fn is_valid_name(name: &str) -> bool {
    // One pass over the bytes: `/` and NUL are ASCII, so no byte of a
    // longer UTF-8 sequence can match them.
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != ".."
        && !name.bytes().any(|byte| byte == b'/' || byte == 0)
}

/// The hash prefix of `name` at `depth`, as bucket nodes use it.
#[must_use]
pub fn name_prefix(name: &str, depth: usize) -> u8 {
    let digest = Sha256::digest(name.as_bytes());
    digest[depth]
}

/// Write a tree for `entries` into `store` and return the node id.
///
/// A directory of at most [`BUCKET_THRESHOLD`] entries becomes a
/// directory node; a larger one becomes a bucket node whose children are
/// built the same way at the next depth (protocol §3.2).
///
/// # Errors
/// Returns an error for invalid names, attributes or entry counts, or if
/// the store fails.
pub fn write_node(store: &Store, entries: Vec<Entry>) -> Result<Hash, Error> {
    let (hash, _bytes) = write_node_bytes(store, entries, 0, BUCKET_THRESHOLD)?;
    Ok(hash)
}

/// Write a tree with a smaller bucket threshold, so tests can exercise
/// nesting without a million entries.
#[cfg(test)]
fn write_node_with_threshold(
    store: &Store,
    entries: Vec<Entry>,
    threshold: usize,
) -> Result<Hash, Error> {
    let (hash, _bytes) = write_node_bytes(store, entries, 0, threshold)?;
    Ok(hash)
}

/// Write a node and its children, returning the node id and the file
/// bytes below it.
fn write_node_bytes(
    store: &Store,
    entries: Vec<Entry>,
    depth: u8,
    threshold: usize,
) -> Result<(Hash, u64), Error> {
    let mut entries = entries;
    entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    let bytes: u64 = entries.iter().map(|e| e.size).sum();
    if entries.len() <= threshold {
        let node = Node::Directory(entries);
        let encoded = node.encode()?;
        let hash = Hash::of(&encoded);
        store.insert(&hash, &encoded)?;
        return Ok((hash, bytes));
    }
    // A bucket: partition the entries by the next hash byte.
    let mut groups: BTreeMap<u8, Vec<Entry>> = BTreeMap::new();
    for entry in entries {
        groups
            .entry(name_prefix(&entry.name, usize::from(depth)))
            .or_default()
            .push(entry);
    }
    let mut children = Vec::with_capacity(groups.len());
    for (prefix, group) in groups {
        let next_depth = depth.checked_add(1).ok_or(Error::BucketTooDeep)?;
        let (hash, bytes) = write_node_bytes(store, group, next_depth, threshold)?;
        children.push(BucketChild {
            prefix,
            hash,
            bytes,
        });
    }
    let node = Node::Bucket { depth, children };
    let encoded = node.encode()?;
    let hash = Hash::of(&encoded);
    store.insert(&hash, &encoded)?;
    Ok((hash, bytes))
}

impl Node {
    /// Encode the node (protocol §3.2).
    ///
    /// # Errors
    /// Returns an error for invalid names, unsorted or duplicate entries
    /// and attributes, or too many entries in a directory.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        match self {
            Node::Directory(entries) => {
                if entries.len() > BUCKET_THRESHOLD {
                    return Err(Error::TooManyEntries(entries.len()));
                }
                out.push(0);
                out.extend_from_slice(&0u16.to_be_bytes());
                let count = u32::try_from(entries.len()).map_err(|_| Error::BucketTooDeep)?;
                out.extend_from_slice(&count.to_be_bytes());
                let mut previous: Option<&[u8]> = None;
                for entry in entries {
                    if !is_valid_name(&entry.name) {
                        return Err(Error::InvalidName(entry.name.clone()));
                    }
                    let name = entry.name.as_bytes();
                    if previous.is_some_and(|p| p >= name) {
                        return Err(Error::EntriesNotSorted);
                    }
                    previous = Some(name);
                    let name_len = u16::try_from(name.len())
                        .map_err(|_| Error::InvalidName(entry.name.clone()))?;
                    out.extend_from_slice(&name_len.to_be_bytes());
                    out.extend_from_slice(name);
                    out.push(entry.kind.byte());
                    out.extend_from_slice(entry.hash.as_bytes());
                    out.extend_from_slice(&entry.size.to_be_bytes());
                    encode_attrs(&entry.attrs, &mut out)?;
                }
            }
            Node::Bucket { depth, children } => {
                out.push(1);
                out.push(*depth);
                out.push(0);
                let count = u16::try_from(children.len()).map_err(|_| Error::BucketTooDeep)?;
                out.extend_from_slice(&count.to_be_bytes());
                let mut previous: Option<u8> = None;
                for child in children {
                    if previous.is_some_and(|p| p >= child.prefix) {
                        return Err(Error::EntriesNotSorted);
                    }
                    previous = Some(child.prefix);
                    out.push(child.prefix);
                    out.extend_from_slice(child.hash.as_bytes());
                    out.extend_from_slice(&child.bytes.to_be_bytes());
                }
            }
        }
        Ok(out)
    }

    /// Decode a node strictly (protocol §3.2).
    ///
    /// # Errors
    /// Returns an error for unknown versions or node types, non-zero
    /// reserved bytes, unknown or duplicate attribute tags, unsorted or
    /// invalid entries, and trailing bytes.
    pub fn decode(blob: &[u8]) -> Result<Self, Error> {
        let layout = Layout::of(blob)?;
        Ok(materialize(blob, &layout))
    }
}

/// Where the parts of a validated node are (R38): what [`NodeView`] reads
/// in place and [`Node::decode`] copies out.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Layout {
    /// The offset of each entry from the start of the blob, in entry order.
    Directory(Box<[u32]>),
    /// A bucket's depth and child count; the children are fixed records
    /// from [`BUCKET_HEADER`] on.
    Bucket { depth: u8, count: u16 },
}

/// The bytes before a bucket's children: magic, version, type, depth,
/// reserved, count.
const BUCKET_HEADER: usize = 10;

/// One bucket child: prefix, hash, bytes.
const BUCKET_CHILD: usize = 1 + 32 + 8;

impl Layout {
    /// Check `blob` against protocol §3.2, allocating only the offsets:
    /// the one validator of both [`Node::decode`] and [`NodeView::parse`].
    fn of(blob: &[u8]) -> Result<Self, Error> {
        let mut reader = Reader { blob, at: 0 };
        if reader.take(4)? != MAGIC {
            return Err(Error::BadMagic);
        }
        let version = reader.u8()?;
        if version != VERSION {
            return Err(Error::BadVersion(version));
        }
        let node_type = reader.u8()?;
        let layout = match node_type {
            0 => {
                if reader.u16()? != 0 {
                    return Err(Error::ReservedNotZero);
                }
                let count = reader.u32()?;
                let count = usize::try_from(count).map_err(|_| Error::UnexpectedEnd)?;
                if count > BUCKET_THRESHOLD {
                    return Err(Error::TooManyEntries(count));
                }
                let mut offsets = Vec::with_capacity(count);
                let mut previous: Option<&[u8]> = None;
                for _ in 0..count {
                    let start = u32::try_from(reader.at).map_err(|_| Error::UnexpectedEnd)?;
                    let name_len = usize::from(reader.u16()?);
                    if name_len == 0 || name_len > MAX_NAME {
                        return Err(Error::InvalidName(format!("name of {name_len} bytes")));
                    }
                    let name_bytes = reader.take(name_len)?;
                    let name = std::str::from_utf8(name_bytes).map_err(|_| Error::NameNotUtf8)?;
                    if !is_valid_name(name) {
                        return Err(Error::InvalidName(name.to_string()));
                    }
                    if previous.is_some_and(|p| p >= name_bytes) {
                        return Err(Error::EntriesNotSorted);
                    }
                    previous = Some(name_bytes);
                    // The fixed part, in one bounds check: kind, hash,
                    // size and the attributes' length.
                    let fixed = reader.take(1 + 32 + 8 + 2)?;
                    match fixed[0] {
                        0 | 1 => {}
                        other => return Err(Error::BadNodeType(other)),
                    }
                    let attrs_len = usize::from(u16::from_be_bytes([fixed[41], fixed[42]]));
                    if attrs_len > 0 {
                        validate_attrs(reader.take(attrs_len)?)?;
                    }
                    offsets.push(start);
                }
                Layout::Directory(offsets.into_boxed_slice())
            }
            1 => {
                let depth = reader.u8()?;
                if reader.u8()? != 0 {
                    return Err(Error::ReservedNotZero);
                }
                let count = reader.u16()?;
                let mut previous: Option<u8> = None;
                for _ in 0..count {
                    let prefix = reader.u8()?;
                    if previous.is_some_and(|p| p >= prefix) {
                        return Err(Error::EntriesNotSorted);
                    }
                    previous = Some(prefix);
                    reader.take(32)?;
                    reader.u64()?;
                }
                Layout::Bucket { depth, count }
            }
            other => return Err(Error::BadNodeType(other)),
        };
        if reader.at != reader.blob.len() {
            return Err(Error::TrailingBytes);
        }
        Ok(layout)
    }
}

/// The owned node of a validated `blob`.
fn materialize(blob: &[u8], layout: &Layout) -> Node {
    match layout {
        Layout::Directory(offsets) => Node::Directory(
            offsets
                .iter()
                .map(|offset| entry_at(blob, *offset).to_entry())
                .collect(),
        ),
        Layout::Bucket { depth, count } => Node::Bucket {
            depth: *depth,
            children: (0..usize::from(*count))
                .map(|index| child_at(blob, index))
                .collect(),
        },
    }
}

/// A big-endian `u16` at `at` of a validated blob.
fn be_u16(blob: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([blob[at], blob[at + 1]])
}

/// A big-endian `u64` at `at` of a validated blob.
fn be_u64(blob: &[u8], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&blob[at..at + 8]);
    u64::from_be_bytes(bytes)
}

/// A hash at `at` of a validated blob.
fn hash_at(blob: &[u8], at: usize) -> Hash {
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&blob[at..at + 32]);
    Hash::from_bytes(bytes)
}

/// The name bytes of the entry at `offset` of a validated blob.
fn name_at(blob: &[u8], offset: u32) -> &[u8] {
    let at = offset as usize;
    let len = usize::from(be_u16(blob, at));
    &blob[at + 2..at + 2 + len]
}

/// The entry at `offset` of a validated blob, borrowed.
fn entry_at(blob: &[u8], offset: u32) -> EntryRef<'_> {
    let name = name_at(blob, offset);
    let mut at = offset as usize + 2 + name.len();
    let kind = if blob[at] == 0 {
        EntryKind::File
    } else {
        EntryKind::Tree
    };
    at += 1;
    let hash = hash_at(blob, at);
    at += 32;
    let size = be_u64(blob, at);
    at += 8;
    let attrs_len = usize::from(be_u16(blob, at));
    at += 2;
    EntryRef {
        // Checked by `Layout::of`, so this never fails.
        name: std::str::from_utf8(name).unwrap_or_default(),
        kind,
        hash,
        size,
        attrs: &blob[at..at + attrs_len],
    }
}

/// The bucket child `index` of a validated blob.
fn child_at(blob: &[u8], index: usize) -> BucketChild {
    let at = BUCKET_HEADER + index * BUCKET_CHILD;
    BucketChild {
        prefix: blob[at],
        hash: hash_at(blob, at + 1),
        bytes: be_u64(blob, at + 33),
    }
}

/// A validated tree node read in place (R38): the encoded bytes and the
/// offset of each directory entry, nothing decoded. A name is found by a
/// binary search over the bytes, and an entry is handed out borrowed, so
/// a lookup allocates nothing and a node takes about its encoded size in
/// memory. It accepts exactly the blobs [`Node::decode`] accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeView {
    blob: Box<[u8]>,
    layout: Layout,
}

impl NodeView {
    /// Validate `blob` and keep it.
    ///
    /// # Errors
    /// Returns the error [`Node::decode`] would return.
    pub fn parse(blob: Vec<u8>) -> Result<Self, Error> {
        let layout = Layout::of(&blob)?;
        Ok(Self {
            blob: blob.into_boxed_slice(),
            layout,
        })
    }

    /// The bytes the view holds: the blob and its entry offsets.
    #[must_use]
    pub fn memory(&self) -> usize {
        self.blob.len()
            + match &self.layout {
                Layout::Directory(offsets) => offsets.len() * 4,
                Layout::Bucket { .. } => 0,
            }
    }

    /// The depth of a bucket node; `None` for a directory node.
    #[must_use]
    pub fn bucket_depth(&self) -> Option<u8> {
        match &self.layout {
            Layout::Directory(_) => None,
            Layout::Bucket { depth, .. } => Some(*depth),
        }
    }

    /// The entry named `name` of a directory node; `None` when it has no
    /// such entry, or is a bucket.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<EntryRef<'_>> {
        let Layout::Directory(offsets) = &self.layout else {
            return None;
        };
        offsets
            .binary_search_by(|offset| name_at(&self.blob, *offset).cmp(name.as_bytes()))
            .ok()
            .map(|index| entry_at(&self.blob, offsets[index]))
    }

    /// The child of a bucket node collecting `prefix`; `None` when it has
    /// none, or is a directory.
    #[must_use]
    pub fn child(&self, prefix: u8) -> Option<BucketChild> {
        let Layout::Bucket { count, .. } = &self.layout else {
            return None;
        };
        let (mut low, mut high) = (0, usize::from(*count));
        while low < high {
            let middle = low + (high - low) / 2;
            match self.blob[BUCKET_HEADER + middle * BUCKET_CHILD].cmp(&prefix) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return Some(child_at(&self.blob, middle)),
            }
        }
        None
    }

    /// The entries of a directory node, in order; none for a bucket.
    pub fn entries(&self) -> impl Iterator<Item = EntryRef<'_>> {
        let offsets: &[u32] = match &self.layout {
            Layout::Directory(offsets) => offsets,
            Layout::Bucket { .. } => &[],
        };
        offsets.iter().map(|offset| entry_at(&self.blob, *offset))
    }

    /// The children of a bucket node, in order; none for a directory.
    pub fn children(&self) -> impl Iterator<Item = BucketChild> + '_ {
        let count = match &self.layout {
            Layout::Directory(_) => 0,
            Layout::Bucket { count, .. } => usize::from(*count),
        };
        (0..count).map(|index| child_at(&self.blob, index))
    }

    /// The owned node, as [`Node::decode`] gives it.
    #[must_use]
    pub fn to_node(&self) -> Node {
        materialize(&self.blob, &self.layout)
    }
}

/// A directory entry borrowed from its node's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryRef<'a> {
    /// The entry name.
    pub name: &'a str,
    /// Whether the entry is a file leaf or a tree node.
    pub kind: EntryKind,
    /// The hash of the leaf or of the child node.
    pub hash: Hash,
    /// The file's byte length, or the sum of the file bytes below a tree.
    pub size: u64,
    /// The attribute records, validated.
    attrs: &'a [u8],
}

impl<'a> EntryRef<'a> {
    /// The entry's attributes, sorted by tag, read in place.
    #[must_use]
    pub fn attrs(&self) -> Attrs<'a> {
        Attrs {
            body: self.attrs,
            at: 0,
        }
    }

    /// The owned entry.
    #[must_use]
    pub fn to_entry(&self) -> Entry {
        Entry {
            name: self.name.to_string(),
            kind: self.kind,
            hash: self.hash,
            size: self.size,
            attrs: self.attrs().map(AttrRef::to_attr).collect(),
        }
    }
}

/// An attribute borrowed from its node's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttrRef<'a> {
    /// Tag 1: see [`Attr::ContentType`].
    ContentType(&'a str),
    /// Tag 2: see [`Attr::LastModified`].
    LastModified(&'a str),
}

impl AttrRef<'_> {
    /// The owned attribute.
    #[must_use]
    pub fn to_attr(self) -> Attr {
        match self {
            AttrRef::ContentType(value) => Attr::ContentType(value.to_string()),
            AttrRef::LastModified(value) => Attr::LastModified(value.to_string()),
        }
    }
}

/// The attributes of an [`EntryRef`], read in place.
#[derive(Clone, Debug)]
pub struct Attrs<'a> {
    body: &'a [u8],
    at: usize,
}

impl<'a> Iterator for Attrs<'a> {
    type Item = AttrRef<'a>;

    fn next(&mut self) -> Option<AttrRef<'a>> {
        if self.at >= self.body.len() {
            return None;
        }
        let tag = self.body[self.at];
        let len = usize::from(be_u16(self.body, self.at + 1));
        let value = &self.body[self.at + 3..self.at + 3 + len];
        self.at += 3 + len;
        // Checked by `validate_attrs`: UTF-8, and only these two tags.
        let value = std::str::from_utf8(value).unwrap_or_default();
        Some(if tag == ATTR_CONTENT_TYPE {
            AttrRef::ContentType(value)
        } else {
            AttrRef::LastModified(value)
        })
    }
}

fn encode_attrs(attrs: &[Attr], out: &mut Vec<u8>) -> Result<(), Error> {
    let mut body = Vec::new();
    let mut previous: Option<u8> = None;
    for attr in attrs {
        let tag = attr.tag();
        if previous.is_some_and(|p| p >= tag) {
            return Err(Error::AttrsNotSorted);
        }
        previous = Some(tag);
        let value = attr.value();
        match tag {
            ATTR_CONTENT_TYPE => {
                if value.len() > MAX_CONTENT_TYPE || !value.is_ascii() {
                    return Err(Error::InvalidContentType(value.to_string()));
                }
            }
            ATTR_LAST_MODIFIED if !crate::root::is_rfc3339_utc(value) => {
                return Err(Error::InvalidTimestamp(value.to_string()));
            }
            _ => {}
        }
        let len = u16::try_from(value.len()).map_err(|_| Error::AttrsNotSorted)?;
        body.push(tag);
        body.extend_from_slice(&len.to_be_bytes());
        body.extend_from_slice(value.as_bytes());
    }
    let len = u16::try_from(body.len()).map_err(|_| Error::AttrsNotSorted)?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    Ok(())
}

/// Check the attribute records `body` (protocol §3.2), allocating only
/// for an error.
fn validate_attrs(body: &[u8]) -> Result<(), Error> {
    let mut inner = Reader { blob: body, at: 0 };
    let mut previous: Option<u8> = None;
    while inner.at < body.len() {
        let tag = inner.u8()?;
        if previous.is_some_and(|p| p >= tag) {
            return Err(Error::AttrsNotSorted);
        }
        previous = Some(tag);
        let len = usize::from(inner.u16()?);
        let value = std::str::from_utf8(inner.take(len)?)
            .map_err(|_| Error::InvalidContentType(String::new()))?;
        match tag {
            ATTR_CONTENT_TYPE => {
                if value.len() > MAX_CONTENT_TYPE || !value.is_ascii() {
                    return Err(Error::InvalidContentType(value.to_string()));
                }
            }
            ATTR_LAST_MODIFIED => {
                if !crate::root::is_rfc3339_utc(value) {
                    return Err(Error::InvalidTimestamp(value.to_string()));
                }
            }
            _ => return Err(Error::ReservedNotZero),
        }
    }
    Ok(())
}

struct Reader<'a> {
    blob: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(len).ok_or(Error::UnexpectedEnd)?;
        let slice = self.blob.get(self.at..end).ok_or(Error::UnexpectedEnd)?;
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        let mut bytes = [0u8; 2];
        bytes.copy_from_slice(self.take(2)?);
        Ok(u16::from_be_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_be_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(u64::from_be_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_of(text: &str) -> Hash {
        Hash::of(text.as_bytes())
    }

    fn entry(name: &str, size: u64) -> Entry {
        Entry::file(name, hash_of(name), size)
    }

    /// A directory whose entries carry each kind of attribute.
    fn directory_with_attrs() -> Node {
        let mut typed = entry("b.json", 2);
        typed.attrs = vec![Attr::ContentType("text/plain".to_string())];
        let mut dated = Entry::tree("c", hash_of("c"), 30);
        dated.attrs = vec![
            Attr::ContentType("text/html".to_string()),
            Attr::LastModified("2026-12-14T08:00:00Z".to_string()),
        ];
        Node::Directory(vec![
            entry(".", 1),
            entry("a", 5),
            typed,
            dated,
            entry("zz", 9),
        ])
    }

    #[test]
    fn a_view_finds_every_entry_in_place_as_decode_gives_it() {
        let node = directory_with_attrs();
        let blob = node.encode().unwrap();
        let view = NodeView::parse(blob.clone()).unwrap();
        assert_eq!(view.to_node(), Node::decode(&blob).unwrap());
        assert_eq!(view.to_node(), node);
        let Node::Directory(entries) = &node else {
            unreachable!()
        };
        for expected in entries {
            assert_eq!(&view.find(&expected.name).unwrap().to_entry(), expected);
        }
        for absent in ["", "0", "b", "b.jso", "zzz", "\u{ff}"] {
            assert_eq!(view.find(absent), None, "{absent:?}");
        }
        assert_eq!(
            view.entries().map(|entry| entry.name).collect::<Vec<_>>(),
            [".", "a", "b.json", "c", "zz"]
        );
        assert_eq!(view.memory(), blob.len() + 5 * 4);
        assert_eq!((view.bucket_depth(), view.child(0)), (None, None));
        assert_eq!(view.children().count(), 0);
    }

    #[test]
    fn a_bucket_view_finds_its_children_by_prefix() {
        let child = |prefix: u8| BucketChild {
            prefix,
            hash: hash_of(&prefix.to_string()),
            bytes: u64::from(prefix) * 10,
        };
        let node = Node::Bucket {
            depth: 2,
            children: vec![child(0), child(3), child(7), child(200), child(255)],
        };
        let blob = node.encode().unwrap();
        let view = NodeView::parse(blob.clone()).unwrap();
        assert_eq!(view.to_node(), Node::decode(&blob).unwrap());
        assert_eq!(view.bucket_depth(), Some(2));
        for prefix in 0..=255u8 {
            let expected = [0, 3, 7, 200, 255].contains(&prefix).then(|| child(prefix));
            assert_eq!(view.child(prefix), expected, "{prefix}");
        }
        assert_eq!(view.children().count(), 5);
        assert_eq!((view.find("a"), view.entries().count()), (None, 0));
        assert_eq!(view.memory(), blob.len());
    }

    /// The view and the decoder share one validator: for every one-byte
    /// change of valid nodes, both accept and give the same node, or both
    /// refuse with the same error.
    #[test]
    fn a_view_accepts_and_refuses_exactly_what_decode_does() {
        let bucket = Node::Bucket {
            depth: 0,
            children: vec![BucketChild {
                prefix: 4,
                hash: hash_of("x"),
                bytes: 1,
            }],
        };
        for node in [directory_with_attrs(), bucket] {
            let blob = node.encode().unwrap();
            for at in 0..blob.len() {
                for value in [0u8, 1, 0x2f, 0x7f, 0xff] {
                    let mut changed = blob.clone();
                    changed[at] = value;
                    let decoded = Node::decode(&changed);
                    let viewed = NodeView::parse(changed.clone());
                    match (decoded, viewed) {
                        (Ok(decoded), Ok(viewed)) => assert_eq!(viewed.to_node(), decoded),
                        (Err(decoded), Err(viewed)) => {
                            assert_eq!(format!("{decoded:?}"), format!("{viewed:?}"));
                        }
                        (decoded, viewed) => {
                            panic!("byte {at} = {value}: {decoded:?} / {viewed:?}")
                        }
                    }
                }
            }
            let mut longer = blob.clone();
            longer.push(0);
            assert!(NodeView::parse(longer).is_err());
            assert!(NodeView::parse(blob[..blob.len() - 1].to_vec()).is_err());
        }
    }

    fn temp_store(_tag: &str) -> ((), Store) {
        ((), Store::open_in_memory().unwrap())
    }

    #[test]
    fn directory_roundtrips_byte_for_byte() {
        let node = Node::Directory(vec![
            Entry::file(".", hash_of("dot"), 1),
            Entry {
                attrs: vec![
                    Attr::ContentType("text/html; charset=utf-8".to_string()),
                    Attr::LastModified("2026-12-08T19:47:50Z".to_string()),
                ],
                ..entry("Packages", 1234)
            },
            Entry::tree("dists", hash_of("dists"), 99),
        ]);
        let encoded = node.encode().unwrap();
        assert_eq!(&encoded[..4], MAGIC);
        assert_eq!(encoded[4], VERSION);
        assert_eq!(encoded[5], 0);
        assert_eq!(Node::decode(&encoded).unwrap(), node);
    }

    #[test]
    fn bucket_roundtrips() {
        let node = Node::Bucket {
            depth: 2,
            children: vec![
                BucketChild {
                    prefix: 0,
                    hash: hash_of("a"),
                    bytes: 10,
                },
                BucketChild {
                    prefix: 255,
                    hash: hash_of("b"),
                    bytes: 20,
                },
            ],
        };
        let encoded = node.encode().unwrap();
        assert_eq!(encoded[5], 1);
        assert_eq!(encoded[6], 2);
        assert_eq!(Node::decode(&encoded).unwrap(), node);
    }

    #[test]
    fn encode_rejects_invalid_names_and_order() {
        for name in ["", "a/b", "..", "a\0b"] {
            let node = Node::Directory(vec![entry(name, 1)]);
            assert!(
                matches!(node.encode(), Err(Error::InvalidName(_))),
                "accepted {name:?}"
            );
        }
        let too_long = "x".repeat(MAX_NAME + 1);
        assert!(matches!(
            Node::Directory(vec![entry(&too_long, 1)]).encode(),
            Err(Error::InvalidName(_))
        ));
        let unsorted = Node::Directory(vec![entry("b", 1), entry("a", 1)]);
        assert_eq!(unsorted.encode().unwrap_err(), Error::EntriesNotSorted);
        let duplicate = Node::Directory(vec![entry("a", 1), entry("a", 2)]);
        assert_eq!(duplicate.encode().unwrap_err(), Error::EntriesNotSorted);
    }

    #[test]
    fn encode_rejects_bad_attrs() {
        let unsorted = Node::Directory(vec![Entry {
            attrs: vec![
                Attr::LastModified("2026-12-08T00:00:00Z".to_string()),
                Attr::ContentType("text/plain".to_string()),
            ],
            ..entry("a", 1)
        }]);
        assert_eq!(unsorted.encode().unwrap_err(), Error::AttrsNotSorted);
        let non_ascii = Node::Directory(vec![Entry {
            attrs: vec![Attr::ContentType("text/café".to_string())],
            ..entry("a", 1)
        }]);
        assert!(matches!(
            non_ascii.encode(),
            Err(Error::InvalidContentType(_))
        ));
        let too_long = Node::Directory(vec![Entry {
            attrs: vec![Attr::ContentType("a".repeat(MAX_CONTENT_TYPE + 1))],
            ..entry("a", 1)
        }]);
        assert!(matches!(
            too_long.encode(),
            Err(Error::InvalidContentType(_))
        ));
    }

    #[test]
    fn decode_rejects_malformed_nodes() {
        let good = Node::Directory(vec![entry("a", 1)]).encode().unwrap();
        // Bad magic.
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(Node::decode(&bad).unwrap_err(), Error::BadMagic);
        // Unknown version.
        let mut bad = good.clone();
        bad[4] = 2;
        assert_eq!(Node::decode(&bad).unwrap_err(), Error::BadVersion(2));
        // Unknown node type.
        let mut bad = good.clone();
        bad[5] = 9;
        assert_eq!(Node::decode(&bad).unwrap_err(), Error::BadNodeType(9));
        // Non-zero reserved bytes.
        let mut bad = good.clone();
        bad[6] = 1;
        assert_eq!(Node::decode(&bad).unwrap_err(), Error::ReservedNotZero);
        // Trailing bytes.
        let mut bad = good.clone();
        bad.push(0);
        assert_eq!(Node::decode(&bad).unwrap_err(), Error::TrailingBytes);
        // Truncated.
        assert_eq!(
            Node::decode(&good[..good.len() - 1]).unwrap_err(),
            Error::UnexpectedEnd
        );
        // Not a node at all.
        assert_eq!(Node::decode(b"").unwrap_err(), Error::UnexpectedEnd);
    }

    #[test]
    fn last_modified_must_be_rfc3339() {
        let bad = Node::Directory(vec![Entry {
            attrs: vec![Attr::LastModified("08 Dec 2026 19:47:50 GMT".to_string())],
            ..entry("a", 1)
        }]);
        assert!(matches!(bad.encode(), Err(Error::InvalidTimestamp(_))));
        let good = Node::Directory(vec![Entry {
            attrs: vec![Attr::LastModified("2026-12-08T19:47:50Z".to_string())],
            ..entry("a", 1)
        }]);
        assert!(good.encode().is_ok());
    }

    #[test]
    fn decode_rejects_a_directory_over_the_bucket_threshold() {
        // A directory node with T + 1 entries must have been a bucket.
        let entries: Vec<Entry> = (0..=BUCKET_THRESHOLD)
            .map(|i| entry(&format!("f{i}"), 1))
            .collect();
        // `encode` refuses it, so build the bytes by hand.
        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.push(VERSION);
        blob.push(0);
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
        for e in &entries {
            blob.extend_from_slice(&u16::try_from(e.name.len()).unwrap().to_be_bytes());
            blob.extend_from_slice(e.name.as_bytes());
            blob.push(0);
            blob.extend_from_slice(e.hash.as_bytes());
            blob.extend_from_slice(&e.size.to_be_bytes());
            blob.extend_from_slice(&0u16.to_be_bytes());
        }
        assert_eq!(
            Node::decode(&blob).unwrap_err(),
            Error::TooManyEntries(BUCKET_THRESHOLD + 1)
        );
    }

    #[test]
    fn decode_rejects_unknown_attribute_tags() {
        // Build a node with an unknown tag by hand: tag 9, no value.
        let mut blob = Vec::new();
        blob.extend_from_slice(MAGIC);
        blob.push(VERSION);
        blob.push(0);
        blob.extend_from_slice(&0u16.to_be_bytes());
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&1u16.to_be_bytes());
        blob.push(b'a');
        blob.push(0);
        blob.extend_from_slice(Hash::of(b"a").as_bytes());
        blob.extend_from_slice(&1u64.to_be_bytes());
        // attrs_len = 3: tag 9, len 0
        blob.extend_from_slice(&3u16.to_be_bytes());
        blob.push(9);
        blob.extend_from_slice(&0u16.to_be_bytes());
        assert_eq!(Node::decode(&blob).unwrap_err(), Error::ReservedNotZero);
    }

    #[test]
    fn small_directories_are_written_as_directory_nodes() {
        let (_root, store) = temp_store("small");
        let entries: Vec<Entry> = (0..BUCKET_THRESHOLD)
            .map(|i| entry(&format!("f{i}"), 1))
            .collect();
        let hash = write_node(&store, entries).unwrap();
        let blob = store.get(&hash).unwrap().unwrap();
        assert!(matches!(
            Node::decode(&blob).unwrap(),
            Node::Directory(entries) if entries.len() == BUCKET_THRESHOLD
        ));
    }

    #[test]
    fn large_directories_become_buckets() {
        let (_root, store) = temp_store("bucket");
        let count = BUCKET_THRESHOLD + 1;
        let entries: Vec<Entry> = (0..count).map(|i| entry(&format!("f{i}"), 2)).collect();
        let hash = write_node(&store, entries).unwrap();
        let blob = store.get(&hash).unwrap().unwrap();
        let node = Node::decode(&blob).unwrap();
        let Node::Bucket { depth, children } = node else {
            panic!("a directory with {count} entries must be a bucket");
        };
        assert_eq!(depth, 0);
        // The children partition all entries, and their byte counts add up.
        let mut total = 0u64;
        let mut entries_found = 0usize;
        for child in &children {
            let child_blob = store.get(&child.hash).unwrap().unwrap();
            let entries = match Node::decode(&child_blob).unwrap() {
                Node::Directory(entries) => entries,
                Node::Bucket { depth, .. } => panic!("unexpected bucket at depth {depth}"),
            };
            for entry in &entries {
                assert_eq!(
                    name_prefix(&entry.name, 0),
                    child.prefix,
                    "entry {} is under the wrong prefix",
                    entry.name
                );
            }
            entries_found += entries.len();
            total += child.bytes;
        }
        assert_eq!(entries_found, count);
        assert_eq!(total, count as u64 * 2);
    }

    #[test]
    fn bucketing_is_deterministic() {
        let (root_a, store_a) = temp_store("det-a");
        let (root_b, store_b) = temp_store("det-b");
        let entries: Vec<Entry> = (0..BUCKET_THRESHOLD + 100)
            .map(|i| entry(&format!("f{i}"), 3))
            .collect();
        let mut shuffled = entries.clone();
        shuffled.reverse();
        let hash_a = write_node(&store_a, entries).unwrap();
        let hash_b = write_node(&store_b, shuffled).unwrap();
        assert_eq!(hash_a, hash_b, "the same content must give the same tree");
        let bytes_a = store_a.get(&hash_a).unwrap().unwrap();
        let bytes_b = store_b.get(&hash_b).unwrap().unwrap();
        assert_eq!(bytes_a, bytes_b);
        let _ = (root_a, root_b);
    }

    #[test]
    fn deep_buckets_nest() {
        let (_root, store) = temp_store("deep");
        // With a threshold of one, every prefix group of two or more
        // entries becomes a bucket, so nesting shows up with few entries
        // and few nodes (each node is a redb commit).
        let threshold = 1;
        let count = 300;
        let entries: Vec<Entry> = (0..count).map(|i| entry(&format!("f{i}"), 1)).collect();
        let hash = write_node_with_threshold(&store, entries, threshold).unwrap();
        let mut buckets = 0usize;
        let mut seen_entries = 0usize;
        let mut max_depth = 0u8;
        let mut stack = vec![hash];
        while let Some(hash) = stack.pop() {
            let blob = store.get(&hash).unwrap().unwrap();
            match Node::decode(&blob).unwrap() {
                Node::Directory(entries) => {
                    assert!(
                        entries.len() <= threshold,
                        "a directory exceeded the threshold"
                    );
                    seen_entries += entries.len();
                }
                Node::Bucket { depth, children } => {
                    buckets += 1;
                    max_depth = max_depth.max(depth);
                    assert!(children.len() <= 256);
                    stack.extend(children.into_iter().map(|child| child.hash));
                }
            }
        }
        assert_eq!(seen_entries, count);
        assert!(buckets > 1, "expected nested buckets, found {buckets}");
        assert!(max_depth >= 1, "expected a bucket below the root");
    }

    #[test]
    fn name_prefix_matches_the_documented_rule() {
        // Entry e of a bucket at depth d goes to H(e.name)[d].
        let digest = Sha256::digest(b"example");
        for depth in 0..4 {
            assert_eq!(name_prefix("example", depth), digest[depth]);
        }
    }

    #[test]
    fn dot_is_a_valid_name_and_double_dot_is_not() {
        assert!(is_valid_name("."));
        assert!(!is_valid_name(".."));
        assert!(is_valid_name(".agm-names"));
    }
}
