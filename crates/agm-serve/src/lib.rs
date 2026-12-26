//! Serving: tree lookup, SNI certificates, holes, and the wishlist and blocked logs (DESIGN 5, 11.3).
//!
//! This is the request-to-response part of DESIGN §5.3, without a network
//! stack: [`TreeView::lookup`] turns a `(host, path)` pair into the leaf to
//! stream by walking a snapshot's tree nodes (protocol §3.2). It enforces
//! the serving rules of protocol §3.3, §6.1, §7.1.1 and §12: `.agm-` names
//! are never served, a filtered path is only answered by an overlay, and a
//! hole answers `410 Gone`.
//!
//! [`http`] maps a request to a response on top of the lookup, and
//! [`server`] is the network layer: TLS with one leaf per SNI name
//! ([`server::CertResolver`]) and HTTP/1.1 and HTTP/2 ([`server::serve`]).
//! A filtered path is answered from the view's overlay tree
//! ([`TreeView::with_overlay`], protocol §7.3). The git handlers are a
//! later step of §11.3.

pub mod cache;
pub mod dns;
pub mod git;
pub mod http;
mod lfs;
mod raw;
pub mod server;
pub mod setup;

use std::collections::BTreeSet;
use std::sync::Arc;

use agm_core::root::{Kind, Root};
use agm_core::store::{BlobReader, Hash, Store};
use agm_core::tree::{Attr, AttrRef, EntryKind, NodeView, is_valid_name, name_prefix};

pub use http::Form;

pub use cache::NodeCache;

/// The per-kind rules of protocol §3.3, from `agm-core`, where serving,
/// the static tree, export and the import overlay read them.
pub use agm_core::served::{CARGO_INDEX_HOST, HIDDEN_PREFIX, PYPI_HOST};

/// The entry name that holds the content of a directory URL (protocol §3.2).
pub const DIRECTORY_ENTRY: &str = ".";

/// The one cargo sparse-index path served raw (protocol §3.3).
pub const CARGO_CONFIG_PATH: &str = agm_core::served::CARGO_CONFIG;

/// The length of a hash, in bytes, and so the deepest useful bucket.
const HASH_LEN: usize = 32;

/// What one request resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    /// A file leaf: stream the blob `hash`, with `Content-Type`
    /// `content_type` (protocol §12), defaulting to
    /// `application/octet-stream` when it is `None`.
    File {
        /// The leaf's blob hash, which is also its `ETag`.
        hash: Hash,
        /// The file's byte length.
        size: u64,
        /// The content type: the node's attribute if it has one, else the
        /// extension's, else `None`.
        content_type: Option<String>,
        /// The node's `last-modified` attribute (protocol §3.2), for the
        /// response's `Last-Modified`: the server has no clock of its own.
        last_modified: Option<String>,
    },
    /// A generated file, not a blob in the store: the setup page (decision
    /// 34). The bytes are shared between requests.
    Bytes {
        /// The file's bytes.
        bytes: Arc<[u8]>,
        /// The `Content-Type` (protocol §12).
        content_type: &'static str,
    },
    /// A tree node was requested without its trailing slash; the caller
    /// answers with a redirect so that the directory URL is used.
    Redirect {
        /// The target path: the request path with a trailing slash.
        location: String,
    },
    /// Nothing serves this path, so the caller logs it to the wishlist
    /// (protocol §4.3, §12). See [`TreeView::lookup`] for the paths that
    /// answer this by rule.
    NotFound,
    /// An apt index the live `Release` lists, of a kind the repository
    /// does not carry (protocol §7.1.1, B28): answers `404`, and goes to the
    /// blocked log with `kind` (`contents`, `sources`, …), so an operator
    /// sees which kind its clients ask for.
    NotCarried {
        /// The index kind, as `indexes` and `docs/refs/apt.md` §1.2 name it.
        kind: &'static str,
    },
    /// A hole: the leaf is in the missing set (protocol §6.1, §7.1.1).
    /// Answers `410 Gone` with the "blocked in transfer" body, and goes to
    /// the blocked log rather than the wishlist.
    Gone(Hash),
    /// The path cannot name anything in a tree. Answers `400`.
    BadRequest,
}

/// An error while opening a snapshot or walking its tree.
#[derive(Debug)]
pub enum Error {
    /// The store does not hold the snapshot root blob.
    MissingRoot(Hash),
    /// The snapshot root blob is not UTF-8.
    RootNotUtf8,
    /// The snapshot root document is invalid (protocol §3.1).
    Root(agm_core::root::Error),
    /// The store does not hold a tree node the walk needed. Structural
    /// blobs must be present for a snapshot to go live (protocol §2), so
    /// this is a corrupt or incomplete store.
    MissingTree(Hash),
    /// A tree node the walk needed is invalid (protocol §3.2).
    Tree(agm_core::tree::Error),
    /// A bucket node keys on a hash byte past the 32 bytes of a hash.
    BucketDepth(u8),
    /// The store does not hold a blob a response needs, or holds fewer bytes
    /// of it than the response covers. A lookup names only blobs of a usable
    /// snapshot, so this is a corrupt or incomplete store.
    MissingBlob(Hash),
    /// The store failed.
    Store(agm_core::store::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::MissingRoot(hash) => write!(f, "snapshot root {hash} is not in the store"),
            Error::RootNotUtf8 => write!(f, "the snapshot root is not UTF-8"),
            Error::Root(e) => write!(f, "invalid snapshot root: {e}"),
            Error::MissingTree(hash) => write!(f, "tree node {hash} is not in the store"),
            Error::Tree(e) => write!(f, "invalid tree node: {e}"),
            Error::BucketDepth(depth) => {
                write!(f, "bucket node keys on byte {depth}, past the hash")
            }
            Error::MissingBlob(hash) => write!(f, "blob {hash} is not in the store"),
            Error::Store(e) => write!(f, "store error: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<agm_core::store::Error> for Error {
    fn from(e: agm_core::store::Error) -> Self {
        Error::Store(e)
    }
}

impl From<agm_core::tree::Error> for Error {
    fn from(e: agm_core::tree::Error) -> Self {
        Error::Tree(e)
    }
}

impl From<agm_core::root::Error> for Error {
    fn from(e: agm_core::root::Error) -> Self {
        Error::Root(e)
    }
}

/// One snapshot, opened for lookup.
///
/// The view holds a handle on the store and keeps the parsed root document
/// (protocol §3.1), so a live snapshot is a root id and a pointer swap is a
/// new view (protocol §7.3). It owns that handle rather than borrowing it, so
/// an `Arc<TreeView>` can outlive the caller and move into a connection task.
///
/// Decoded tree nodes are kept in a [`NodeCache`], which views of one server
/// share ([`TreeView::with_cache`]), so a walk reads the store only for
/// nodes it has not seen (DESIGN §5.3).
#[derive(Clone)]
pub struct TreeView {
    store: Arc<Store>,
    root: Root,
    missing: BTreeSet<Hash>,
    overlay: Option<Hash>,
    cache: Arc<NodeCache>,
}

impl TreeView {
    /// Open the snapshot whose root id is `root`.
    ///
    /// The view starts with an empty missing set: every leaf resolves.
    ///
    /// # Errors
    /// Returns [`Error::MissingRoot`] when the store has no blob for
    /// `root`, [`Error::RootNotUtf8`] or [`Error::Root`] when the blob is
    /// not a valid root document (protocol §3.1), and [`Error::Store`]
    /// when the store cannot be read.
    pub fn open(store: Arc<Store>, root: Hash) -> Result<Self, Error> {
        let blob = store.get(&root)?.ok_or(Error::MissingRoot(root))?;
        let text = std::str::from_utf8(&blob).map_err(|_| Error::RootNotUtf8)?;
        let root = Root::from_cjson(text)?;
        Ok(Self {
            store,
            root,
            missing: BTreeSet::new(),
            overlay: None,
            cache: Arc::new(NodeCache::default()),
        })
    }

    /// Answer the snapshot's filtered paths (protocol §3.3) from the
    /// overlay tree `tree` (protocol §7.3): the site's derived files, such
    /// as the filtered sparse index. Without an overlay a filtered path is
    /// a `404`; with one, a path the overlay lacks is a `404` too, never
    /// the raw upstream file (protocol §12).
    #[must_use]
    pub fn with_overlay(mut self, tree: Hash) -> Self {
        self.overlay = Some(tree);
        self
    }

    /// Use `cache` for tree nodes instead of the view's own, so that
    /// every view of a server shares one bounded cache, and a new view after
    /// an update finds the nodes it shares with the old one already decoded.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<NodeCache>) -> Self {
        self.cache = cache;
        self
    }

    /// The node cache this view uses.
    #[must_use]
    pub fn cache(&self) -> &Arc<NodeCache> {
        &self.cache
    }

    /// Record the missing set `M` of the repository this snapshot belongs
    /// to (protocol §4.1), so that a leaf in it answers [`Response::Gone`]
    /// instead of being streamed (protocol §6.1, §7.1.1).
    ///
    /// The set replaces any earlier one; a site that fills a hole (protocol
    /// §6.2) passes the smaller set to a new view.
    #[must_use]
    pub fn with_holes(mut self, missing: &BTreeSet<Hash>) -> Self {
        self.missing.clone_from(missing);
        self
    }

    /// Resolve one request against the snapshot tree.
    ///
    /// `host` is a host name of the snapshot, i.e. an entry of the top tree
    /// level (protocol §3.2, §3.3). `path` is the URL path as it arrived,
    /// with or without its leading `/`: it is percent-decoded and split on
    /// `/`. A path ending in `/` selects the `.` entry of the directory it
    /// names (protocol §3.2, §12).
    ///
    /// The answers, in protocol terms:
    /// - [`Response::File`] for a leaf, with the content type from its
    ///   attribute (§3.2) or else from [`content_type`] (§12), and the
    ///   node's `last-modified` when it has one;
    /// - [`Response::Redirect`] for a tree node requested without its
    ///   trailing slash, so the caller can send the directory URL;
    /// - [`Response::Gone`] for a leaf in the missing set (§6.1, §7.1.1);
    /// - [`Response::NotFound`] for an unknown path, for a path with an
    ///   `.agm-` name (§3.3), and for a filtered path (§3.3) that the
    ///   overlay ([`TreeView::with_overlay`]) lacks: only the overlay
    ///   answers there, never the raw upstream file;
    /// - [`Response::NotCarried`] for an apt index under `dists/` that the
    ///   suite's `Release` lists, of a kind no variant of which the snapshot
    ///   holds ([`TreeView::not_carried`]);
    /// - [`Response::BadRequest`] for a path that does not decode to entry
    ///   names: an empty segment, `..`, a NUL, an invalid escape or
    ///   invalid UTF-8, and for a `host` that is not an entry name.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read, when the store lacks
    /// a tree node the walk needed, or when a tree node is invalid.
    pub fn lookup(&self, host: &str, path: &str) -> Result<Response, Error> {
        self.lookup_form(host, path, Form::Html)
    }

    /// [`TreeView::lookup`], a `PyPI` simple page answered in `form`: its
    /// HTML at the directory's `.`, its JSON at
    /// [`agm_core::served::PYPI_JSON_ENTRY`] beside it (H7). Every other
    /// path is answered as [`TreeView::lookup`] answers it.
    ///
    /// # Errors
    /// As [`TreeView::lookup`].
    pub fn lookup_form(&self, host: &str, path: &str, form: Form) -> Result<Response, Error> {
        let answer = self.lookup_tree(host, path, form)?;
        if answer != Response::NotFound || self.root.kind != Kind::Apt {
            return Ok(answer);
        }
        let Some(requested) = RequestedPath::parse(path) else {
            return Ok(answer);
        };
        if requested.directory_url {
            return Ok(answer);
        }
        Ok(match self.not_carried(host, &requested.segments)? {
            Some(kind) => Response::NotCarried { kind },
            None => answer,
        })
    }

    /// The largest `Release` read to name a kind: Debian's are under 1 MB.
    const MAX_RELEASE: u64 = 16 << 20;

    /// The kind of the apt index at `host`/`segments` that the suite's
    /// `Release` lists and the snapshot lacks in every variant (B28,
    /// `docs/refs/apt.md` §4.2), read from the snapshot: its `Release`,
    /// else the text of its `InRelease`, never the configuration. `None`
    /// when the path is not below `dists/<suite>/`, is below a `pool/`
    /// there, is not an index of a kind `Release` lists, or a variant of
    /// it is carried, such as the `.xz` when the client asked for `.gz`.
    fn not_carried(&self, host: &str, segments: &[String]) -> Result<Option<&'static str>, Error> {
        let Some(at) = segments.iter().position(|name| name == "dists") else {
            return Ok(None);
        };
        if segments.len() <= at + 2 || segments[at..].iter().any(|name| name == "pool") {
            return Ok(None);
        }
        let (suite, rest) = segments.split_at(at + 2);
        let release = match self.leaf_text(host, suite, "Release")? {
            Some(text) => Some(text),
            None => self
                .leaf_text(host, suite, "InRelease")?
                .and_then(|text| agm_src_apt::cleartext_body(&text)),
        };
        let Some(release) = release.and_then(|text| agm_src_apt::parse_release(&text).ok()) else {
            return Ok(None);
        };
        let Some(listed) = agm_src_apt::listed_index(&release, &rest.join("/")) else {
            return Ok(None);
        };
        for suffix in agm_src_apt::VARIANT_SUFFIXES {
            let mut names = suite.to_vec();
            names.extend(
                format!("{}{suffix}", listed.base)
                    .split('/')
                    .map(str::to_string),
            );
            if self.leaf_at(host, &names)?.is_some() {
                return Ok(None);
            }
        }
        Ok(Some(listed.kind.name()))
    }

    /// The text of the leaf `name` in the directory `dir` below `host` of
    /// the snapshot tree, if it is there, UTF-8 and at most
    /// [`Self::MAX_RELEASE`] bytes.
    fn leaf_text(&self, host: &str, dir: &[String], name: &str) -> Result<Option<String>, Error> {
        let mut names = dir.to_vec();
        names.push(name.to_string());
        let Some(found) = self.leaf_at(host, &names)? else {
            return Ok(None);
        };
        if found.size > Self::MAX_RELEASE {
            return Ok(None);
        }
        Ok(self
            .store
            .get(&found.hash)?
            .and_then(|bytes| String::from_utf8(bytes).ok()))
    }

    /// The file leaf at `host`/`names` of the snapshot tree, if any.
    fn leaf_at(&self, host: &str, names: &[String]) -> Result<Option<Found>, Error> {
        let Some(mut found) = self.find(self.root.tree, host)? else {
            return Ok(None);
        };
        for name in names {
            if found.kind != EntryKind::Tree {
                return Ok(None);
            }
            let Some(next) = self.find(found.hash, name)? else {
                return Ok(None);
            };
            found = next;
        }
        Ok((found.kind == EntryKind::File).then_some(found))
    }

    /// [`TreeView::lookup`], from the tree alone.
    fn lookup_tree(&self, host: &str, path: &str, form: Form) -> Result<Response, Error> {
        let Some(requested) = RequestedPath::parse(path) else {
            return Ok(Response::BadRequest);
        };
        if !is_valid_host(host) {
            return Ok(Response::BadRequest);
        }
        if is_hidden(host, &requested.segments) {
            return Ok(Response::NotFound);
        }
        let filtered = is_filtered_segments(self.root.kind, host, &requested.segments);
        let pypi = filtered && self.root.kind == Kind::Pypi;
        let answer = self.lookup_requested(host, path, &requested, filtered, pypi, form)?;
        Ok(match answer {
            Response::File {
                hash,
                size,
                last_modified,
                ..
            } if pypi => Response::File {
                hash,
                size,
                content_type: Some(
                    if requested.directory_url {
                        form.content_type()
                    } else {
                        // The JSON API pages (protocol §12).
                        "application/json"
                    }
                    .to_string(),
                ),
                last_modified,
            },
            answer => answer,
        })
    }

    /// [`TreeView::lookup_tree`] of a parsed request path.
    fn lookup_requested(
        &self,
        host: &str,
        path: &str,
        requested: &RequestedPath,
        filtered: bool,
        pypi: bool,
        form: Form,
    ) -> Result<Response, Error> {
        // A `PyPI` simple page's JSON form is its hidden sibling.
        let entry_name = if pypi && form == Form::Json {
            agm_core::served::PYPI_JSON_ENTRY
        } else {
            DIRECTORY_ENTRY
        };
        let top = if filtered {
            match self.overlay {
                Some(overlay) => overlay,
                None => return Ok(Response::NotFound),
            }
        } else {
            self.root.tree
        };
        let Some(host_entry) = self.find(top, host)? else {
            return Ok(Response::NotFound);
        };
        if host_entry.kind != EntryKind::Tree {
            return Ok(Response::NotFound);
        }
        let mut node = host_entry.hash;
        let Some((last, rest)) = requested.segments.split_last() else {
            return self.directory_entry(node, entry_name, path);
        };
        for segment in rest {
            let Some(entry) = self.find(node, segment)? else {
                return Ok(Response::NotFound);
            };
            if entry.kind != EntryKind::Tree {
                return Ok(Response::NotFound);
            }
            node = entry.hash;
        }
        let Some(entry) = self.find(node, last)? else {
            return Ok(Response::NotFound);
        };
        match entry.kind {
            EntryKind::File if requested.directory_url => Ok(Response::NotFound),
            EntryKind::File => Ok(self.leaf(&entry, path)),
            EntryKind::Tree if requested.directory_url => {
                self.directory_entry(entry.hash, entry_name, path)
            }
            EntryKind::Tree => Ok(Response::Redirect {
                location: redirect_location(path),
            }),
        }
    }

    /// Resolve a request as a kept root other than the live one answers
    /// it, in the apt grace period (protocol §12): only a grace path
    /// ([`Kind::is_grace_path`], the `pool/` files) is looked up, and only
    /// a file or a hole answers. Anything else, a directory included, is
    /// [`Response::NotFound`], so the live snapshots alone decide it.
    ///
    /// # Errors
    /// As [`TreeView::lookup`].
    pub fn lookup_grace(&self, host: &str, path: &str) -> Result<Response, Error> {
        let Some(requested) = RequestedPath::parse(path) else {
            return Ok(Response::NotFound);
        };
        if requested.directory_url || !self.root.kind.is_grace_path(host, &requested.segments) {
            return Ok(Response::NotFound);
        }
        match self.lookup(host, path)? {
            answer @ (Response::File { .. } | Response::Gone(_)) => Ok(answer),
            _ => Ok(Response::NotFound),
        }
    }

    /// The snapshot's root document.
    #[must_use]
    pub fn root(&self) -> &Root {
        &self.root
    }

    /// The store the snapshot is read from.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The largest public name list read.
    pub const MAX_NAMES: u64 = 64 << 20;

    /// The snapshot's public name list, `.agm-names` on its kind's index
    /// host (protocol §3.3), never served: `None` for a kind without one,
    /// a snapshot without it, or one larger than [`Self::MAX_NAMES`].
    ///
    /// # Errors
    /// Returns an error when the store lacks a node or a node is invalid.
    pub fn public_names(&self) -> Result<Option<Vec<u8>>, Error> {
        let Some(host) = self.root.kind.index_host() else {
            return Ok(None);
        };
        let Some(found) = self.leaf_at(host, &[".agm-names".to_string()])? else {
            return Ok(None);
        };
        if found.size > Self::MAX_NAMES {
            return Ok(None);
        }
        Ok(self.store.get(&found.hash)?)
    }

    /// The response for the content of the directory `node`.
    fn directory_entry(&self, node: Hash, name: &str, path: &str) -> Result<Response, Error> {
        match self.find(node, name)? {
            Some(entry) if entry.kind == EntryKind::File => Ok(self.leaf(&entry, path)),
            _ => Ok(Response::NotFound),
        }
    }

    /// The response for the file leaf `entry`, for a request path whose
    /// extension names the default content type.
    fn leaf(&self, entry: &Found, path: &str) -> Response {
        if self.missing.contains(&entry.hash) {
            return Response::Gone(entry.hash);
        }
        let mut node_type = None;
        let mut last_modified = None;
        for attr in &entry.attrs {
            match attr {
                Attr::ContentType(value) => node_type = Some(value.clone()),
                Attr::LastModified(value) => last_modified = Some(value.clone()),
            }
        }
        Response::File {
            hash: entry.hash,
            size: entry.size,
            content_type: node_type.or_else(|| content_type(path)),
            last_modified,
        }
    }

    /// The bytes `offset..offset + len` of the blob `hash`, as a reader, for
    /// the body of a response (DESIGN §5.3).
    ///
    /// The network layer reads a [`http::Body::Blob`] through the view, so
    /// that it needs no store of its own. The reader is owned and yields
    /// exactly `len` bytes when the blob is intact; a large blob is read
    /// from its file as the body is sent, never whole.
    ///
    /// # Errors
    /// Returns [`Error::MissingBlob`] when the store has no such blob, or
    /// holds fewer than `offset + len` bytes of it, and [`Error::Store`] when
    /// the store cannot be read.
    pub fn open_range(
        &self,
        hash: Hash,
        offset: u64,
        len: u64,
    ) -> Result<std::io::Take<BlobReader>, Error> {
        use std::io::{Read, Seek, SeekFrom};
        let mut blob = self
            .store
            .open_blob(&hash)?
            .ok_or(Error::MissingBlob(hash))?;
        let end = offset.checked_add(len).ok_or(Error::MissingBlob(hash))?;
        if end > blob.len() {
            return Err(Error::MissingBlob(hash));
        }
        blob.seek(SeekFrom::Start(offset))
            .map_err(|error| Error::Store(error.into()))?;
        Ok(blob.take(len))
    }

    /// Whether `host` is a host name of the snapshot: a tree entry of its
    /// top tree node (protocol §3.2, §3.3).
    ///
    /// # Errors
    /// Returns an error when the store lacks a node or a node is invalid.
    pub fn serves_host(&self, host: &str) -> Result<bool, Error> {
        if !is_valid_host(host) {
            return Ok(false);
        }
        Ok(self
            .find(self.root.tree, host)?
            .is_some_and(|entry| entry.kind == EntryKind::Tree))
    }

    /// The bytes of the file leaf at `host`/`names` of the snapshot tree, if
    /// it is there and at most [`Self::MAX_RELEASE`] bytes. The setup page
    /// reads a suite's `Release` and the archive keyring through this, so
    /// `.agm-` leaves are reachable without being served.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read or a node is invalid.
    pub fn leaf_bytes(&self, host: &str, names: &[String]) -> Result<Option<Vec<u8>>, Error> {
        let Some(found) = self.leaf_at(host, names)? else {
            return Ok(None);
        };
        if found.size > Self::MAX_RELEASE {
            return Ok(None);
        }
        Ok(self.store.get(&found.hash)?)
    }

    /// The hash of the file leaf at `host`/`names` of the snapshot tree, if
    /// it is there, whether or not the store holds its blob: the setup page
    /// tells which uv release the latest installer is (H9).
    ///
    /// # Errors
    /// Returns an error when the store cannot be read or a node is invalid.
    pub fn leaf_hash(&self, host: &str, names: &[String]) -> Result<Option<Hash>, Error> {
        Ok(self.leaf_at(host, names)?.map(|found| found.hash))
    }

    /// The entries of the directory at `host`/`names` of the snapshot tree,
    /// sorted by name, or `None` when it is not a tree node. A bucket node
    /// is walked to its children. The setup page reads the components,
    /// architectures and translations a suite carries through this.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read or a node is invalid.
    pub fn directory_entries(
        &self,
        host: &str,
        names: &[String],
    ) -> Result<Option<Vec<(String, EntryKind)>>, Error> {
        if !is_valid_host(host) {
            return Ok(None);
        }
        let Some(host_entry) = self.find(self.root.tree, host)? else {
            return Ok(None);
        };
        if host_entry.kind != EntryKind::Tree {
            return Ok(None);
        }
        let mut node = host_entry.hash;
        for name in names {
            let Some(entry) = self.find(node, name)? else {
                return Ok(None);
            };
            if entry.kind != EntryKind::Tree {
                return Ok(None);
            }
            node = entry.hash;
        }
        let mut entries = Vec::new();
        let mut stack = vec![node];
        while let Some(hash) = stack.pop() {
            let view = self.node(hash)?;
            if view.bucket_depth().is_some() {
                stack.extend(view.children().map(|child| child.hash));
            } else {
                entries.extend(
                    view.entries()
                        .map(|entry| (entry.name.to_string(), entry.kind)),
                );
            }
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(Some(entries))
    }

    /// The host names the snapshot serves: the entry names of its top tree
    /// node (protocol §3.2).
    ///
    /// # Errors
    /// Returns an error when the store lacks a node or a node is invalid.
    pub fn hosts(&self) -> Result<Vec<String>, Error> {
        let mut hosts = Vec::new();
        let mut stack = vec![self.root.tree];
        while let Some(node) = stack.pop() {
            let view = self.node(node)?;
            hosts.extend(view.entries().map(|entry| entry.name.to_string()));
            stack.extend(view.children().map(|child| child.hash));
        }
        hosts.sort();
        Ok(hosts)
    }

    /// The node `hash`, validated and read in place (R38), from the cache
    /// or else from the store.
    fn node(&self, hash: Hash) -> Result<Arc<NodeView>, Error> {
        if let Some(node) = self.cache.get(&hash) {
            return Ok(node);
        }
        let blob = self.store.get(&hash)?.ok_or(Error::MissingTree(hash))?;
        let node = Arc::new(NodeView::parse(blob)?);
        self.cache.insert(hash, Arc::clone(&node), node.memory());
        Ok(node)
    }

    /// The entry `name` of the tree node `node`, if it has one.
    ///
    /// Directory entries are sorted by name bytes and bucket children by
    /// prefix (protocol §3.2, checked when a node is decoded), so each step
    /// is a binary search.
    fn find(&self, node: Hash, name: &str) -> Result<Option<Found>, Error> {
        let mut node = node;
        loop {
            let view = self.node(node)?;
            let Some(depth) = view.bucket_depth() else {
                // The name is compared in place; only what the answer needs
                // is copied out, and attributes only when there are some.
                return Ok(view.find(name).map(|entry| Found {
                    kind: entry.kind,
                    hash: entry.hash,
                    size: entry.size,
                    attrs: entry.attrs().map(AttrRef::to_attr).collect(),
                }));
            };
            if usize::from(depth) >= HASH_LEN {
                return Err(Error::BucketDepth(depth));
            }
            match view.child(name_prefix(name, usize::from(depth))) {
                Some(child) => node = child.hash,
                None => return Ok(None),
            }
        }
    }
}

/// What a lookup step found: an entry without its name, which the
/// request already holds.
struct Found {
    kind: EntryKind,
    hash: Hash,
    size: u64,
    attrs: Vec<Attr>,
}

/// The default content type of a path, from its extension (protocol §12).
///
/// The tree node's `content-type` attribute wins over this; `None` means
/// the caller sends `application/octet-stream`.
#[must_use]
pub fn content_type(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let (_, extension) = name.rsplit_once('.')?;
    CONTENT_TYPES
        .iter()
        .find(|(known, _)| *known == extension)
        .map(|(_, media_type)| (*media_type).to_string())
}

/// The content type of each file extension (protocol §12), which
/// [`content_type`] uses and `agm static web-config` writes out for a web
/// server whose own table differs.
pub const CONTENT_TYPES: &[(&str, &str)] = &[
    ("json", "application/json"),
    ("html", "text/html"),
    ("pem", "application/x-pem-file"),
    ("txt", "text/plain"),
    ("gz", "application/gzip"),
    ("xz", "application/x-xz"),
    ("zst", "application/zstd"),
    ("deb", "application/vnd.debian.binary-package"),
    ("crate", "application/x-tar"),
    ("whl", "application/zip"),
];

/// The content type of a file without one of [`CONTENT_TYPES`] and
/// without a node attribute.
pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

/// Whether a source derives the served content of `host` and `path`
/// offline, so that only an overlay may answer there (protocol §3.3).
///
/// The rules are the kind's, [`Kind::is_filtered`].
///
/// `path` is decoded like a request path, so `%73imple` is `simple`. A path
/// that [`TreeView::lookup`] rejects as a bad request is not filtered.
#[must_use]
pub fn is_filtered(kind: Kind, host: &str, path: &str) -> bool {
    match RequestedPath::parse(path) {
        Some(requested) => is_filtered_segments(kind, host, &requested.segments),
        None => false,
    }
}

/// [`is_filtered`], on tree entry names: the path's segments already
/// decoded, without a directory URL's `.` entry. `agm static` uses it,
/// since it walks names, not URLs.
#[must_use]
pub fn is_filtered_names(kind: Kind, host: &str, names: &[String]) -> bool {
    is_filtered_segments(kind, host, names)
}

/// [`is_filtered`], on already decoded path segments.
fn is_filtered_segments(kind: Kind, host: &str, segments: &[String]) -> bool {
    kind.is_filtered(host, segments)
}

/// A URL path, decoded into tree entry names (protocol §3.2, §12).
struct RequestedPath {
    /// The path segments, percent-decoded; empty for a host's root.
    segments: Vec<String>,
    /// Whether the path ends in `/`, so the content of the directory URL is
    /// wanted and not the directory itself.
    directory_url: bool,
}

impl RequestedPath {
    /// Parse a URL path; `None` when no tree path can match it.
    fn parse(path: &str) -> Option<Self> {
        let rest = path.strip_prefix('/').unwrap_or(path);
        let (body, trailing) = match rest.strip_suffix('/') {
            Some(body) => (body, true),
            None => (rest, false),
        };
        if body.is_empty() {
            // "", "/" and "//" all name the host's root.
            return Some(Self {
                segments: Vec::new(),
                directory_url: true,
            });
        }
        let mut segments = Vec::new();
        for raw in body.split('/') {
            let segment = percent_decode(raw)?;
            if !is_valid_name(&segment) {
                return None;
            }
            segments.push(segment);
        }
        Some(Self {
            segments,
            directory_url: trailing,
        })
    }
}

/// Percent-decode one path segment (RFC 3986); `None` for an invalid
/// escape or a result that is not UTF-8.
fn percent_decode(raw: &str) -> Option<String> {
    if !raw.contains('%') {
        return Some(raw.to_string());
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        if *byte == b'%' {
            let high = hex_digit(*bytes.get(at + 1)?)?;
            let low = hex_digit(*bytes.get(at + 2)?)?;
            out.push((high << 4) | low);
            at += 3;
        } else {
            out.push(*byte);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The value of one hex digit, in either case.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Whether `host` can be an entry name of the top tree level.
fn is_valid_host(host: &str) -> bool {
    is_valid_name(host) && host != DIRECTORY_ENTRY
}

/// Whether the request names an entry that `agm` never serves (protocol
/// §3.3): any segment, or the host itself, starting with
/// [`HIDDEN_PREFIX`].
fn is_hidden(host: &str, segments: &[String]) -> bool {
    agm_core::served::is_hidden(host)
        || segments
            .iter()
            .any(|segment| agm_core::served::is_hidden(segment))
}

/// Where to send a request for a directory named without its trailing
/// slash: the same path with one. A leading slash is added if the request
/// had none, and the request's own escaping is kept.
fn redirect_location(path: &str) -> String {
    let mut location = String::with_capacity(path.len() + 2);
    if !path.starts_with('/') {
        location.push('/');
    }
    location.push_str(path);
    location.push('/');
    location
}

/// What answers requests: one snapshot ([`TreeView`]) or a whole site
/// ([`SiteView`]).
pub trait Lookup: Send + Sync {
    /// The answer for `host` and `path`, as [`TreeView::lookup`] gives it.
    ///
    /// # Errors
    /// As [`TreeView::lookup`].
    fn lookup(&self, host: &str, path: &str) -> Result<Response, Error>;

    /// The answer for `host` and `path` in `form`, as
    /// [`TreeView::lookup_form`] gives it; by default the form is not
    /// looked at.
    ///
    /// # Errors
    /// As [`TreeView::lookup`].
    fn lookup_form(&self, host: &str, path: &str, form: Form) -> Result<Response, Error> {
        let _ = form;
        self.lookup(host, path)
    }

    /// The bytes `offset..offset + len` of the blob `hash`, as
    /// [`TreeView::open_range`] gives them.
    ///
    /// # Errors
    /// As [`TreeView::open_range`].
    fn open_range(
        &self,
        hash: Hash,
        offset: u64,
        len: u64,
    ) -> Result<std::io::Take<BlobReader>, Error>;

    /// What answers git clients, when git repositories are served.
    fn git(&self) -> Option<&git::GitBackend> {
        None
    }
}

impl Lookup for TreeView {
    fn lookup(&self, host: &str, path: &str) -> Result<Response, Error> {
        TreeView::lookup(self, host, path)
    }

    fn lookup_form(&self, host: &str, path: &str, form: Form) -> Result<Response, Error> {
        TreeView::lookup_form(self, host, path, form)
    }

    fn open_range(
        &self,
        hash: Hash,
        offset: u64,
        len: u64,
    ) -> Result<std::io::Take<BlobReader>, Error> {
        TreeView::open_range(self, hash, offset, len)
    }
}

/// The live snapshots of every served repository, one store behind them
/// (DESIGN §11.3, "The phase 1a commands").
///
/// A request goes to each view in order, and the first answer other than
/// [`Response::NotFound`] wins, so repositories can share a host. Then, if
/// none answered, to the grace views (protocol §12): the kept roots other
/// than the live one of the repositories with a grace period, for their
/// grace paths only ([`TreeView::lookup_grace`]).
pub struct SiteView {
    views: Vec<TreeView>,
    grace: Vec<TreeView>,
    setup: setup::Setup,
    git: Option<git::GitBackend>,
}

impl SiteView {
    /// A site of `views`, asked in this order. All of them must read the
    /// same store.
    #[must_use]
    pub fn new(views: Vec<TreeView>) -> Self {
        Self {
            views,
            grace: Vec::new(),
            setup: setup::Setup::default(),
            git: None,
        }
    }

    /// Ask `grace` too, in this order, after every live view: kept roots
    /// other than the live ones, each repository's newest first. They
    /// must read the views' store.
    #[must_use]
    pub fn with_grace(mut self, grace: Vec<TreeView>) -> Self {
        self.grace = grace;
        self
    }

    /// Attach the setup page files (decision 34), answered on every name
    /// and at `/` on a name this view does not serve. `agm static` writes
    /// the same files into its generation.
    #[must_use]
    pub fn with_setup(mut self, setup: setup::Setup) -> Self {
        self.setup = setup;
        self
    }

    /// Answer git clients for the repos of the live git snapshots, from the
    /// bare repositories below `top` (G5).
    #[must_use]
    pub fn with_git(mut self, top: std::path::PathBuf) -> Self {
        let repos: Vec<String> = self
            .views
            .iter()
            .filter(|view| view.root.kind == Kind::Git)
            .filter_map(|view| view.root.view.as_ref())
            .flat_map(|view| view.repositories.iter().cloned())
            .collect();
        self.git = (!repos.is_empty()).then(|| git::GitBackend::new(top, repos));
        self
    }

    /// The views of this site, in lookup order.
    #[must_use]
    pub fn views(&self) -> &[TreeView] {
        &self.views
    }

    /// The setup page files of this site.
    #[must_use]
    pub fn setup(&self) -> &setup::Setup {
        &self.setup
    }

    /// The views of this site whose snapshot is of a kind `keep` accepts,
    /// with their grace views: what `agm serve` answers on plain HTTP,
    /// apt alone (decision 33), and no git. The setup page stays on every served name.
    #[must_use]
    pub fn only(&self, keep: impl Fn(Kind) -> bool) -> Self {
        let pick = |views: &[TreeView]| {
            views
                .iter()
                .filter(|view| keep(view.root.kind))
                .cloned()
                .collect()
        };
        Self {
            views: pick(&self.views),
            grace: pick(&self.grace),
            setup: self.setup.clone(),
            git: None,
        }
    }

    /// Whether no view answers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    /// Every host any view serves, sorted and unique, with those of the
    /// single files of git repos (G9).
    ///
    /// # Errors
    /// As [`TreeView::hosts`].
    pub fn hosts(&self) -> Result<Vec<String>, Error> {
        let mut hosts = BTreeSet::new();
        for view in &self.views {
            hosts.extend(view.hosts()?);
        }
        if let Some(git) = &self.git {
            hosts.extend(git.file_hosts().map(str::to_string));
        }
        Ok(hosts.into_iter().collect())
    }

    /// The answer the setup page gives for `host`/`path`, if any (decision
    /// 34): `/.agm/` and its files on every name, and `/` on a name this
    /// view does not serve. `None` when the request belongs to the
    /// snapshots.
    fn setup_lookup(&self, host: &str, path: &str) -> Result<Option<Response>, Error> {
        if self.setup.is_empty() {
            return Ok(None);
        }
        let Some(requested) = RequestedPath::parse(path) else {
            return Ok(Some(Response::BadRequest));
        };
        if !is_valid_host(host) {
            return Ok(Some(Response::BadRequest));
        }
        if requested
            .segments
            .first()
            .is_some_and(|segment| segment == setup::SETUP_DIR)
        {
            return Ok(Some(
                self.setup
                    .answer(&requested.segments, requested.directory_url)
                    .unwrap_or(Response::NotFound),
            ));
        }
        if requested.segments.is_empty()
            && requested.directory_url
            && !self.serves_host(host)?
            && let Some(answer) = self.setup.answer_index()
        {
            return Ok(Some(answer));
        }
        Ok(None)
    }

    /// Whether any live or grace view has `host` as a host name.
    fn serves_host(&self, host: &str) -> Result<bool, Error> {
        for view in self.views.iter().chain(self.grace.iter()) {
            if view.serves_host(host)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Lookup for SiteView {
    fn lookup(&self, host: &str, path: &str) -> Result<Response, Error> {
        self.lookup_form(host, path, Form::Html)
    }

    fn lookup_form(&self, host: &str, path: &str, form: Form) -> Result<Response, Error> {
        if let Some(answer) = self.setup_lookup(host, path)? {
            return Ok(answer);
        }
        // An index one repository does not carry may be another's, on a
        // shared host: it answers only if no view serves the path. A hole
        // is answered by a later view that holds the same file present
        // (decision 65), and by no other answer.
        let mut not_carried = None;
        let mut gone = None;
        for view in &self.views {
            match view.lookup_form(host, path, form)? {
                Response::NotFound => {}
                answer @ Response::NotCarried { .. } => {
                    not_carried.get_or_insert(answer);
                }
                Response::Gone(hash) => {
                    gone.get_or_insert(hash);
                }
                answer @ Response::File { hash, .. } if gone.is_none_or(|gone| gone == hash) => {
                    return Ok(answer);
                }
                answer => {
                    if gone.is_none() {
                        return Ok(answer);
                    }
                }
            }
        }
        if let Some(hash) = gone {
            return Ok(Response::Gone(hash));
        }
        if let Some(answer) = not_carried {
            return Ok(answer);
        }
        for view in &self.grace {
            match view.lookup_grace(host, path)? {
                Response::NotFound => {}
                answer => return Ok(answer),
            }
        }
        Ok(Response::NotFound)
    }

    fn open_range(
        &self,
        hash: Hash,
        offset: u64,
        len: u64,
    ) -> Result<std::io::Take<BlobReader>, Error> {
        // Every view reads the same store, so the first one opens any blob.
        match self.views.first() {
            Some(view) => view.open_range(hash, offset, len),
            None => Err(Error::MissingBlob(hash)),
        }
    }

    fn git(&self) -> Option<&git::GitBackend> {
        self.git.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agm_core::tree::{Entry, Node};

    const CARGO_REPOSITORY: &str = "crates-top5000";
    const PYPI_REPOSITORY: &str = "pypi-top1000";
    const STATIC_HOST: &str = "static.crates.io";
    const CRATE_PATH: &str = "crates/serde/serde-1.0.210.crate";

    /// A store with one tree, reachable through a cargo root and a `PyPI`
    /// root:
    ///
    /// ```text
    /// index.crates.io/
    ///     .                     the index page
    ///     .agm-names
    ///     config.json
    ///     se/rd/serde
    ///     se/rd/.agm-refs
    /// pypi.org/
    ///     .                     the PyPI home page
    ///     api/x
    ///     simple/numpy/.        the filtered project page
    /// static.crates.io/
    ///     crates/serde/serde-1.0.210.crate
    /// ```
    ///
    /// `raw()` is the same tree under a source type that filters nothing, so
    /// a test can tell the walk and the hiding rules apart from the filter.
    struct Fixture {
        _dir: agm_testutil::TestDir,
        store: Arc<Store>,
        cargo_root: Hash,
        pypi_root: Hash,
        raw_root: Hash,
        index_dot: Hash,
        pypi_dot: Hash,
        config_json: Hash,
        sparse_serde: Hash,
        api_x: Hash,
        crate_file: Hash,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = agm_testutil::TestDir::new(&format!("serve-{tag}"));
            let store = Arc::new(Store::open(&dir).unwrap());

            let (index_dot, index_dot_size) = blob(&store, b"<html>index</html>");
            let (names, names_size) = blob(&store, b"numpy\nserde\n");
            let (config_json, config_size) = blob(&store, br#"{"dl":"static.crates.io"}"#);
            let (sparse_serde, sparse_size) = blob(&store, br#"{"name":"serde"}"#);
            let (refs, refs_size) = blob(&store, b"refs\n");
            let (pypi_dot, pypi_dot_size) = blob(&store, b"<html>pypi</html>");
            let (api_x, api_size) = blob(&store, br#"{"info":{}}"#);
            let (numpy_page, numpy_page_size) = blob(&store, b"<html>numpy</html>");
            let (crate_file, crate_size) = blob(&store, b"crate bytes");

            let rd = node(
                &store,
                vec![
                    Entry::file(".agm-refs", refs, refs_size),
                    Entry::file("serde", sparse_serde, sparse_size),
                ],
            );
            let se = node(&store, vec![Entry::tree("rd", rd, sparse_size + refs_size)]);
            let crates_index = node(
                &store,
                vec![
                    Entry::file(".", index_dot, index_dot_size),
                    Entry::file(".agm-names", names, names_size),
                    Entry::file(CARGO_CONFIG_PATH, config_json, config_size),
                    Entry::tree("se", se, sparse_size + refs_size),
                ],
            );
            let numpy = node(&store, vec![Entry::file(".", numpy_page, numpy_page_size)]);
            let simple = node(&store, vec![Entry::tree("numpy", numpy, numpy_page_size)]);
            let api = node(&store, vec![Entry::file("x", api_x, api_size)]);
            let pypi = node(
                &store,
                vec![
                    Entry::file(".", pypi_dot, pypi_dot_size),
                    Entry::tree("api", api, api_size),
                    Entry::tree("simple", simple, numpy_page_size),
                ],
            );
            let serde_crate = node(
                &store,
                vec![Entry::file("serde-1.0.210.crate", crate_file, crate_size)],
            );
            let crates = node(&store, vec![Entry::tree("serde", serde_crate, crate_size)]);
            let static_host = node(&store, vec![Entry::tree("crates", crates, crate_size)]);
            let top = node(
                &store,
                vec![
                    Entry::tree(
                        CARGO_INDEX_HOST,
                        crates_index,
                        index_dot_size + names_size + config_size + sparse_size + refs_size,
                    ),
                    Entry::tree(PYPI_HOST, pypi, pypi_dot_size + api_size + numpy_page_size),
                    Entry::tree(STATIC_HOST, static_host, crate_size),
                ],
            );
            let cargo_root = root(&store, Kind::Cargo, CARGO_REPOSITORY, top);
            let pypi_root = root(&store, Kind::Pypi, PYPI_REPOSITORY, top);
            let raw_root = root(&store, Kind::Http, "http-test", top);
            Self {
                _dir: dir,
                store,
                cargo_root,
                pypi_root,
                raw_root,
                index_dot,
                pypi_dot,
                config_json,
                sparse_serde,
                api_x,
                crate_file,
            }
        }

        fn cargo(&self) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.cargo_root).unwrap()
        }

        fn pypi(&self) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.pypi_root).unwrap()
        }

        fn raw(&self) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.raw_root).unwrap()
        }

        /// A cargo view with `missing` as its missing set (protocol §4.1).
        fn cargo_with_holes(&self, missing: &BTreeSet<Hash>) -> TreeView {
            TreeView::open(Arc::clone(&self.store), self.cargo_root)
                .unwrap()
                .with_holes(missing)
        }
    }

    /// Store a payload leaf and return its hash and size.
    fn blob(store: &Store, bytes: &[u8]) -> (Hash, u64) {
        let hash = store.insert(&Hash::of(bytes), bytes).unwrap();
        (hash, u64::try_from(bytes.len()).unwrap())
    }

    fn node(store: &Store, entries: Vec<Entry>) -> Hash {
        agm_core::tree::write_node(store, entries).unwrap()
    }

    /// Write a snapshot root document and return its id.
    fn root(store: &Store, kind: Kind, repository: &str, tree: Hash) -> Hash {
        let root = Root {
            repository: repository.to_string(),
            kind,
            seq: 1,
            created: "2026-12-08T19:47:50Z".to_string(),
            upstream_point: "test".to_string(),
            parent: None,
            tree,
            files: 0,
            bytes: 0,
            view: None,
        };
        let text = root.to_cjson().unwrap();
        store
            .insert(&Hash::of(text.as_bytes()), text.as_bytes())
            .unwrap()
    }

    fn file(response: Response) -> (Hash, u64, Option<String>) {
        match response {
            Response::File {
                hash,
                size,
                content_type,
                ..
            } => (hash, size, content_type),
            other => panic!("expected a file, got {other:?}"),
        }
    }

    #[test]
    fn config_json_is_served_with_its_type() {
        let fixture = Fixture::new("config");
        let view = fixture.cargo();
        for path in [CARGO_CONFIG_PATH, "/config.json"] {
            let (hash, size, content_type) = file(view.lookup(CARGO_INDEX_HOST, path).unwrap());
            assert_eq!(hash, fixture.config_json);
            // The hash names the blob to stream, and is the `ETag`.
            let bytes = fixture.store.get(&hash).unwrap().unwrap();
            assert_eq!(size, u64::try_from(bytes.len()).unwrap());
            assert_eq!(content_type.as_deref(), Some("application/json"));
        }
    }

    #[test]
    fn a_sparse_index_path_resolves() {
        let fixture = Fixture::new("sparse");
        // Through the raw tree: under the Cargo root the same path is
        // filtered (see `filtered_paths_are_not_served_raw`).
        let (hash, _, content_type) = file(
            fixture
                .raw()
                .lookup(CARGO_INDEX_HOST, "se/rd/serde")
                .unwrap(),
        );
        assert_eq!(hash, fixture.sparse_serde);
        // No extension on the path and no attribute: the caller sends
        // `application/octet-stream`.
        assert_eq!(content_type, None);
    }

    #[test]
    fn a_crate_file_takes_its_type_from_the_extension() {
        let fixture = Fixture::new("crate");
        let view = fixture.cargo();
        let (hash, _, content_type) = file(view.lookup(STATIC_HOST, CRATE_PATH).unwrap());
        assert_eq!(hash, fixture.crate_file);
        assert_eq!(content_type.as_deref(), Some("application/x-tar"));
    }

    #[test]
    fn a_directory_without_a_trailing_slash_redirects() {
        let fixture = Fixture::new("redirect");
        let view = fixture.cargo();
        for (path, location) in [
            ("crates", "/crates/"),
            ("/crates", "/crates/"),
            ("crates/serde", "/crates/serde/"),
            ("/crates/serde", "/crates/serde/"),
        ] {
            assert_eq!(
                view.lookup(STATIC_HOST, path).unwrap(),
                Response::Redirect {
                    location: location.to_string()
                },
                "path {path}"
            );
        }
        // A file with a trailing slash names no directory content.
        assert_eq!(
            view.lookup(STATIC_HOST, "serde-1.0.0.crate/").unwrap(),
            Response::NotFound
        );
    }

    #[test]
    fn a_directory_url_returns_the_dot_entry() {
        let fixture = Fixture::new("dot");
        let pypi = fixture.pypi();
        for path in ["/", ""] {
            let (hash, _, _) = file(pypi.lookup(PYPI_HOST, path).unwrap());
            assert_eq!(hash, fixture.pypi_dot, "path {path:?}");
        }
        // A directory with no `.` entry has no directory URL content.
        assert_eq!(pypi.lookup(PYPI_HOST, "api/").unwrap(), Response::NotFound);
        // The cargo index has a `.` entry, but its whole host is filtered,
        // so the raw one is not served either.
        assert_eq!(
            fixture.cargo().lookup(CARGO_INDEX_HOST, "/").unwrap(),
            Response::NotFound
        );
        let (hash, _, _) = file(fixture.raw().lookup(CARGO_INDEX_HOST, "/").unwrap());
        assert_eq!(hash, fixture.index_dot);
    }

    #[test]
    fn bad_paths_are_rejected() {
        let fixture = Fixture::new("bad");
        let view = fixture.cargo();
        for path in [
            "../etc/passwd",
            "%2e%2e/x",
            "/..",
            "se/%2E%2E/rd",
            "crates//serde",
            "crates/serde\0",
            "crates%2fserde",
            "%zz",
            "%",
            "config.json%00",
        ] {
            assert_eq!(
                view.lookup(STATIC_HOST, path).unwrap(),
                Response::BadRequest,
                "path {path:?}"
            );
        }
        // A host is an entry name of the top level too.
        let long = "a".repeat(256);
        for host in ["", "..", "static/crates.io", "static.crates.io\0", &long] {
            assert_eq!(
                view.lookup(host, CRATE_PATH).unwrap(),
                Response::BadRequest,
                "host {host:?}"
            );
        }
    }

    #[test]
    fn agm_names_are_never_served() {
        let fixture = Fixture::new("hidden");
        // The raw tree holds them all; the hidden rule answers anyway.
        let raw = fixture.raw();
        let (hash, _, _) = file(raw.lookup(CARGO_INDEX_HOST, "se/rd/serde").unwrap());
        assert_eq!(hash, fixture.sparse_serde);
        for path in [".agm-names", "/.agm-names", "se/rd/.agm-refs"] {
            assert_eq!(
                raw.lookup(CARGO_INDEX_HOST, path).unwrap(),
                Response::NotFound,
                "path {path} was served"
            );
        }
        // Hidden names at the top level, as a host and as a segment.
        assert_eq!(raw.lookup(".agm-names", "x").unwrap(), Response::NotFound);
        assert_eq!(
            fixture.pypi().lookup(PYPI_HOST, ".agm-anything").unwrap(),
            Response::NotFound
        );
    }

    #[test]
    fn filtered_paths_are_not_served_raw() {
        let fixture = Fixture::new("filtered");
        // cargo: the raw sparse index is in the tree, but filtered, so only
        // an overlay may answer it (protocol §3.3).
        let cargo = fixture.cargo();
        assert_eq!(
            cargo.lookup(CARGO_INDEX_HOST, "se/rd/serde").unwrap(),
            Response::NotFound
        );
        // PyPI: `simple/` and `pypi/` are filtered; other paths are not.
        let pypi = fixture.pypi();
        assert_eq!(
            pypi.lookup(PYPI_HOST, "simple/numpy/").unwrap(),
            Response::NotFound
        );
        assert_eq!(
            pypi.lookup(PYPI_HOST, "pypi/numpy/json").unwrap(),
            Response::NotFound
        );
        let (hash, _, _) = file(pypi.lookup(PYPI_HOST, "/api/x").unwrap());
        assert_eq!(hash, fixture.api_x);
        // Another host of the same snapshot is untouched by these rules.
        let (hash, _, _) = file(cargo.lookup(STATIC_HOST, CRATE_PATH).unwrap());
        assert_eq!(hash, fixture.crate_file);
    }

    #[test]
    fn an_overlay_answers_the_filtered_paths_and_only_them() {
        let fixture = Fixture::new("overlay");
        // The overlay holds a filtered serde file, at the raw file's path.
        let (filtered, filtered_size) = blob(&fixture.store, br#"{"name":"serde","filtered":1}"#);
        let rd = node(
            &fixture.store,
            vec![Entry::file("serde", filtered, filtered_size)],
        );
        let se = node(&fixture.store, vec![Entry::tree("rd", rd, filtered_size)]);
        let index = node(&fixture.store, vec![Entry::tree("se", se, filtered_size)]);
        let overlay = node(
            &fixture.store,
            vec![Entry::tree(CARGO_INDEX_HOST, index, filtered_size)],
        );
        let cargo = fixture.cargo().with_overlay(overlay);
        // The filtered path answers from the overlay, never the raw file.
        let (hash, _, _) = file(cargo.lookup(CARGO_INDEX_HOST, "se/rd/serde").unwrap());
        assert_eq!(hash, filtered);
        assert_ne!(hash, fixture.sparse_serde);
        // A filtered path the overlay lacks is a 404, even though the
        // snapshot has a file there (the index directory's `.` entry).
        assert_eq!(
            cargo.lookup(CARGO_INDEX_HOST, "/").unwrap(),
            Response::NotFound
        );
        // config.json is not filtered: it is the snapshot's.
        let (hash, _, _) = file(cargo.lookup(CARGO_INDEX_HOST, CARGO_CONFIG_PATH).unwrap());
        assert_eq!(hash, fixture.config_json);
        // `.agm-` names stay hidden, overlay or not.
        assert_eq!(
            cargo.lookup(CARGO_INDEX_HOST, ".agm-names").unwrap(),
            Response::NotFound
        );
        // The download host is the snapshot's.
        let (hash, _, _) = file(cargo.lookup(STATIC_HOST, CRATE_PATH).unwrap());
        assert_eq!(hash, fixture.crate_file);
    }

    #[test]
    fn the_filter_rules_match_the_protocol() {
        // cargo: everything under the sparse-index host except config.json.
        assert!(!is_filtered(Kind::Cargo, CARGO_INDEX_HOST, "config.json"));
        assert!(!is_filtered(Kind::Cargo, CARGO_INDEX_HOST, "/config.json"));
        assert!(is_filtered(Kind::Cargo, CARGO_INDEX_HOST, "se/rd/serde"));
        assert!(is_filtered(Kind::Cargo, CARGO_INDEX_HOST, ""));
        assert!(!is_filtered(Kind::Cargo, STATIC_HOST, CRATE_PATH));
        // pypi: the first path segment decides.
        assert!(is_filtered(Kind::Pypi, PYPI_HOST, "simple/numpy/"));
        assert!(is_filtered(Kind::Pypi, PYPI_HOST, "simple/"));
        assert!(is_filtered(Kind::Pypi, PYPI_HOST, "pypi/numpy/json"));
        assert!(!is_filtered(Kind::Pypi, PYPI_HOST, "api/x"));
        assert!(!is_filtered(
            Kind::Pypi,
            "files.pythonhosted.org",
            "packages/numpy-1.26.4-cp312.whl"
        ));
        // The same paths under another source type are not filtered.
        for kind in [Kind::Apt, Kind::Rustup, Kind::Uv, Kind::Git, Kind::Http] {
            assert!(!is_filtered(
                kind,
                "deb.debian.org",
                "dists/bookworm/Release"
            ));
            assert!(!is_filtered(kind, CARGO_INDEX_HOST, "se/rd/serde"));
            assert!(!is_filtered(kind, PYPI_HOST, "simple/numpy/"));
        }
        // The path is decoded first, so an escape cannot dodge the rule.
        assert!(is_filtered(Kind::Pypi, PYPI_HOST, "%73imple/numpy/"));
        assert!(is_filtered(Kind::Cargo, CARGO_INDEX_HOST, "se/%72d/serde"));
        // A path that is a bad request is not filtered; the lookup answers
        // `BadRequest` before any of this applies.
        assert!(!is_filtered(Kind::Pypi, PYPI_HOST, "simple//numpy"));
    }

    /// An apt root of `files` (`path`, bytes) below `deb.debian.org`, the
    /// first or the one after `parent`.
    fn apt_root(store: &Store, parent: Option<Hash>, files: &[(&str, &[u8])]) -> Hash {
        let snapshot = files
            .iter()
            .map(|(path, bytes)| {
                let (hash, size) = blob(store, bytes);
                agm_core::build::SnapshotFile {
                    path: format!("deb.debian.org/{path}"),
                    hash,
                    size,
                }
            })
            .collect();
        agm_core::build::build_snapshot(
            store,
            &agm_core::build::SnapshotSpec {
                repository: "debian".to_string(),
                kind: Kind::Apt,
                seq: if parent.is_some() { 2 } else { 1 },
                created: "2026-12-08T19:47:50Z".to_string(),
                upstream_point: "test".to_string(),
                parent,
                files: snapshot,
                view: Some(agm_core::root::View {
                    upstream: "debian".to_string(),
                    suites: vec!["https://deb.debian.org/debian/dists/trixie".to_string()],
                    repositories: Vec::new(),
                }),
            },
        )
        .unwrap()
    }

    /// A `Release` listing `files` (path, bytes) for `stable`, amd64 and
    /// `all`, component `main`.
    fn release_text(files: &[(&str, &[u8])]) -> String {
        use std::fmt::Write as _;
        let mut text = String::from(
            "Origin: Test\nSuite: stable\nCodename: test\nArchitectures: amd64 all\n\
             Components: main\nSHA256:\n",
        );
        for (path, bytes) in files {
            let _ = writeln!(text, " {} {} {path}", Hash::of(bytes).to_hex(), bytes.len());
        }
        text
    }

    #[test]
    fn an_apt_index_listed_but_not_carried_names_its_kind() {
        let fixture = Fixture::new("not-carried");
        let store = &fixture.store;
        let listed: [(&str, &[u8]); 4] = [
            ("main/binary-amd64/Packages.xz", b"packages xz"),
            ("main/binary-amd64/Packages.gz", b"packages gz"),
            ("main/Contents-amd64.gz", b"contents"),
            ("main/binary-amd64/Packages.diff/Index", b"pdiff"),
        ];
        let release = release_text(&listed);
        // Dash-escaped as a signer writes it, though no line needs it.
        let inrelease = format!(
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n{release}\
             -----BEGIN PGP SIGNATURE-----\n\nAAAA\n-----END PGP SIGNATURE-----\n"
        );
        let dists = "debian/dists/stable";
        let carried = format!("{dists}/main/binary-amd64/Packages.xz");
        let signed = apt_root(
            store,
            None,
            &[
                (&format!("{dists}/InRelease"), inrelease.as_bytes()),
                (&carried, b"packages xz"),
            ],
        );
        let plain = apt_root(
            store,
            None,
            &[
                (&format!("{dists}/Release"), release.as_bytes()),
                (&carried, b"packages xz"),
            ],
        );
        let host = "deb.debian.org";
        let contents = Hash::of(b"contents").to_hex();
        for root in [signed, plain] {
            let view = TreeView::open(Arc::clone(store), root).unwrap();
            let answer = |path: &str| view.lookup(host, &format!("/{dists}/{path}")).unwrap();
            let not_carried = Response::NotCarried { kind: "contents" };
            assert_eq!(answer("main/Contents-amd64.gz"), not_carried);
            assert_eq!(
                answer(&format!("main/by-hash/SHA256/{contents}")),
                not_carried
            );
            // Another variant of a carried index, a pdiff, an index not
            // listed: plain misses.
            assert_eq!(answer("main/binary-amd64/Packages.gz"), Response::NotFound);
            assert_eq!(
                answer("main/binary-amd64/Packages.diff/Index"),
                Response::NotFound
            );
            assert_eq!(answer("main/binary-arm64/Packages.xz"), Response::NotFound);
            assert_eq!(answer("main/Contents-amd64.gz/"), Response::NotFound);
        }
        // A view that carries it answers, whichever view comes first.
        let full = apt_root(
            store,
            None,
            &[
                (&format!("{dists}/Release"), release.as_bytes()),
                (&format!("{dists}/main/Contents-amd64.gz"), b"contents"),
            ],
        );
        let open = |root| TreeView::open(Arc::clone(store), root).unwrap();
        let site = SiteView::new(vec![open(signed), open(full)]);
        let (hash, _, _) = file(
            site.lookup(host, &format!("/{dists}/main/Contents-amd64.gz"))
                .unwrap(),
        );
        assert_eq!(hash, Hash::of(b"contents"));
        // Only apt reads `Release`.
        let http = TreeView::open(Arc::clone(store), fixture.raw_root).unwrap();
        assert_eq!(
            http.lookup(host, &format!("/{dists}/main/Contents-amd64.gz"))
                .unwrap(),
            Response::NotFound
        );
    }

    /// A root of `kind` for `repository` holding `files` (path below
    /// `github.com`, bytes); a `github-release` one names its upstream.
    fn release_root(store: &Store, kind: Kind, repository: &str, files: &[(&str, &[u8])]) -> Hash {
        let files = files
            .iter()
            .map(|(path, bytes)| {
                let (hash, size) = blob(store, bytes);
                agm_core::build::SnapshotFile {
                    path: format!("github.com/{path}"),
                    hash,
                    size,
                }
            })
            .collect();
        let view = (kind == Kind::GithubRelease).then(|| agm_core::root::View {
            upstream: repository.to_string(),
            suites: Vec::new(),
            repositories: vec!["astral-sh/uv".to_string()],
        });
        agm_core::build::build_snapshot(
            store,
            &agm_core::build::SnapshotSpec {
                repository: repository.to_string(),
                kind,
                seq: 1,
                created: "2026-12-08T19:47:50Z".to_string(),
                upstream_point: "test".to_string(),
                parent: None,
                files,
                view,
            },
        )
        .unwrap()
    }

    /// Decision 65: a `uv` and a `github-release` repository serve the
    /// union of their releases; on a path both hold, the first in lookup
    /// order answers, and a hole there is answered by another that holds
    /// the same file, never by a different one.
    #[test]
    fn repositories_sharing_paths_serve_the_union_and_fill_each_others_holes() {
        let fixture = Fixture::new("shared");
        let store = &fixture.store;
        let base = "astral-sh/uv/releases/download";
        let uv = release_root(
            store,
            Kind::Uv,
            "uv",
            &[
                (&format!("{base}/0.14.0/uv.tar.gz"), b"uv 0.14.0"),
                (&format!("{base}/0.14.0/sha256.sum"), b"sums of uv's sync"),
            ],
        );
        let tools = release_root(
            store,
            Kind::GithubRelease,
            "tools",
            &[
                (&format!("{base}/0.13.9/uv.tar.gz"), b"uv 0.13.9"),
                (&format!("{base}/0.14.0/uv.tar.gz"), b"uv 0.14.0"),
                (
                    &format!("{base}/0.14.0/sha256.sum"),
                    b"sums replaced upstream",
                ),
            ],
        );
        let open = |root| TreeView::open(Arc::clone(store), root).unwrap();
        let bytes_of = |site: &SiteView, path: &str| {
            let (hash, _, _) = file(site.lookup("github.com", path).unwrap());
            store.get(&hash).unwrap().unwrap()
        };
        let site = SiteView::new(vec![open(uv), open(tools)]);
        assert_eq!(
            bytes_of(&site, &format!("/{base}/0.13.9/uv.tar.gz")),
            b"uv 0.13.9"
        );
        assert_eq!(
            bytes_of(&site, &format!("/{base}/0.14.0/sha256.sum")),
            b"sums of uv's sync"
        );
        // A hole of the first is the second's same file.
        let shared = Hash::of(b"uv 0.14.0");
        let sums = Hash::of(b"sums of uv's sync");
        let holes = BTreeSet::from([shared, sums]);
        let site = SiteView::new(vec![open(uv).with_holes(&holes), open(tools)]);
        assert_eq!(
            bytes_of(&site, &format!("/{base}/0.14.0/uv.tar.gz")),
            b"uv 0.14.0"
        );
        // Never a different one.
        assert_eq!(
            site.lookup("github.com", &format!("/{base}/0.14.0/sha256.sum"))
                .unwrap(),
            Response::Gone(sums)
        );
        // Holes in both stay a hole.
        let site = SiteView::new(vec![
            open(uv).with_holes(&holes),
            open(tools).with_holes(&holes),
        ]);
        assert_eq!(
            site.lookup("github.com", &format!("/{base}/0.14.0/uv.tar.gz"))
                .unwrap(),
            Response::Gone(shared)
        );
    }

    #[test]
    fn a_kept_apt_root_serves_its_pool_after_the_live_one_and_nothing_else() {
        let fixture = Fixture::new("grace");
        let store = &fixture.store;
        let old = apt_root(
            store,
            None,
            &[
                ("debian/dists/trixie/InRelease", b"release 1"),
                ("debian/dists/trixie/main/Contents-all", b"contents 1"),
                ("debian/pool/main/c/curl/curl_1.deb", b"curl 1"),
                ("debian/pool/main/h/hello/hello_1.deb", b"hello 1"),
            ],
        );
        let live = apt_root(
            store,
            Some(old),
            &[
                ("debian/dists/trixie/InRelease", b"release 2"),
                ("debian/pool/main/c/curl/curl_2.deb", b"curl 2"),
                ("debian/pool/main/h/hello/hello_1.deb", b"hello 1"),
            ],
        );
        let open = |root| TreeView::open(Arc::clone(store), root).unwrap();
        let site = SiteView::new(vec![open(live)]).with_grace(vec![open(old)]);
        let host = "deb.debian.org";
        let served = |path: &str| site.lookup(host, path).unwrap();
        let bytes_of = |path: &str| {
            let (hash, _, _) = file(served(path));
            store.get(&hash).unwrap().unwrap()
        };
        // The dropped `.deb` comes from the kept root, the others from the
        // live one; indexes only ever from the live one.
        assert_eq!(bytes_of("/debian/pool/main/c/curl/curl_1.deb"), b"curl 1");
        assert_eq!(bytes_of("/debian/pool/main/c/curl/curl_2.deb"), b"curl 2");
        assert_eq!(bytes_of("/debian/dists/trixie/InRelease"), b"release 2");
        assert_eq!(
            served("/debian/dists/trixie/main/Contents-all"),
            Response::NotFound
        );
        assert_eq!(served("/debian/pool/main/c/curl/"), Response::NotFound);
        assert_eq!(
            served("/debian/pool/main/c/curl/curl_0.deb"),
            Response::NotFound
        );
        // The plain-HTTP site of apt alone keeps the views and their
        // grace views; one of another kind holds neither (B13).
        let plain = site.only(|kind| kind == Kind::Apt);
        assert!(!plain.is_empty());
        let (hash, _, _) = file(
            plain
                .lookup(host, "/debian/pool/main/c/curl/curl_1.deb")
                .unwrap(),
        );
        assert_eq!(hash, Hash::of(b"curl 1"));
        let none = site.only(|kind| kind == Kind::Cargo);
        assert!(none.is_empty());
        assert_eq!(
            none.lookup(host, "/debian/pool/main/c/curl/curl_1.deb")
                .unwrap(),
            Response::NotFound
        );
        // A hole of the kept root answers `410` there too.
        let curl_1 = Hash::of(b"curl 1");
        let holes = SiteView::new(vec![open(live)])
            .with_grace(vec![open(old).with_holes(&BTreeSet::from([curl_1]))]);
        assert_eq!(
            holes
                .lookup(host, "/debian/pool/main/c/curl/curl_1.deb")
                .unwrap(),
            Response::Gone(curl_1)
        );
        // Without the kept root, the dropped `.deb` is gone.
        let alone = SiteView::new(vec![open(live)]);
        assert_eq!(
            alone
                .lookup(host, "/debian/pool/main/c/curl/curl_1.deb")
                .unwrap(),
            Response::NotFound
        );
    }

    #[test]
    fn a_hole_answers_gone() {
        let fixture = Fixture::new("holes");
        let missing = BTreeSet::from([fixture.config_json]);
        let holed = fixture.cargo_with_holes(&missing);
        assert_eq!(
            holed.lookup(CARGO_INDEX_HOST, "config.json").unwrap(),
            Response::Gone(fixture.config_json)
        );
        // Everything that does not depend on the hole keeps working.
        let (hash, _, _) = file(holed.lookup(STATIC_HOST, CRATE_PATH).unwrap());
        assert_eq!(hash, fixture.crate_file);
        // Without the hole the same leaf is a file again.
        assert!(matches!(
            fixture
                .cargo()
                .lookup(CARGO_INDEX_HOST, "config.json")
                .unwrap(),
            Response::File { .. }
        ));
        // The missing set is the site's: an unrelated hash changes nothing.
        let other = BTreeSet::from([Hash::of(b"unrelated")]);
        let (hash, _, _) = file(
            fixture
                .cargo_with_holes(&other)
                .lookup(STATIC_HOST, CRATE_PATH)
                .unwrap(),
        );
        assert_eq!(hash, fixture.crate_file);
    }

    #[test]
    fn content_types_follow_the_extension() {
        for (path, expected) in [
            ("config.json", Some("application/json")),
            ("/a/b/page.html", Some("text/html")),
            ("NOTES.txt", Some("text/plain")),
            ("Packages.gz", Some("application/gzip")),
            ("Packages.xz", Some("application/x-xz")),
            ("a.tar.zst", Some("application/zstd")),
            (
                "pool/main/a/apt/apt.2.6.1.deb",
                Some("application/vnd.debian.binary-package"),
            ),
            (
                "crates/serde/serde-1.0.210.crate",
                Some("application/x-tar"),
            ),
            ("packages/numpy-1.26.4-cp312.whl", Some("application/zip")),
            ("se/rd/serde", None),
            ("simple/numpy/", None),
            (".json", Some("application/json")),
            ("a.JSON", None),
            ("", None),
        ] {
            assert_eq!(
                content_type(path).as_deref(),
                expected,
                "content type of {path:?}"
            );
        }
    }

    #[test]
    fn an_unknown_host_or_path_is_not_found() {
        let fixture = Fixture::new("unknown");
        let view = fixture.cargo();
        assert_eq!(
            view.lookup("example.invalid", CRATE_PATH).unwrap(),
            Response::NotFound
        );
        for path in [
            "nope",
            "crates/nope",
            "crates/serde/nope.crate",
            // A file is not a directory, so it has no children.
            "crates/serde/serde-1.0.210.crate/x",
            // Nor is the host root a directory of the two-level path.
            "crates/serde/serde-1.0.210.crate/.",
        ] {
            assert_eq!(
                view.lookup(STATIC_HOST, path).unwrap(),
                Response::NotFound,
                "path {path} resolved"
            );
        }
    }

    #[test]
    fn a_bucket_node_is_walked() {
        // A directory over the bucket threshold is stored as a bucket node
        // (protocol §3.2); the walk follows the hash prefix to the child.
        let dir = agm_testutil::TestDir::new("serve-bucket");
        let store = Arc::new(Store::open(&dir).unwrap());
        let names: Vec<String> = (0..=agm_core::tree::BUCKET_THRESHOLD)
            .map(|i| format!("entry{i:04}"))
            .collect();
        let mut entries = Vec::new();
        for name in &names {
            let (hash, size) = blob(&store, name.as_bytes());
            entries.push(Entry::file(name, hash, size));
        }
        let bucket = node(&store, entries);
        let top = node(&store, vec![Entry::tree("big.example", bucket, 0)]);
        let root = root(&store, Kind::Http, "http-test", top);
        let view = TreeView::open(Arc::clone(&store), root).unwrap();
        let last = names.last().unwrap();
        let (hash, _, _) = file(view.lookup("big.example", last).unwrap());
        assert_eq!(hash, Hash::of(last.as_bytes()));
        assert_eq!(
            view.lookup("big.example", "entry9999").unwrap(),
            Response::NotFound
        );
        drop(view);
    }

    #[test]
    fn a_directory_lookup_finds_every_entry_and_only_those() {
        // A directory just under the bucket threshold is one node; its
        // entries are found by binary search on the name bytes.
        let dir = agm_testutil::TestDir::new("serve-binary-search");
        let store = Arc::new(Store::open(&dir).unwrap());
        let names: Vec<String> = (0..agm_core::tree::BUCKET_THRESHOLD)
            .step_by(7)
            .map(|i| format!("entry{i:04}"))
            .collect();
        let mut entries = Vec::new();
        for name in &names {
            let (hash, size) = blob(&store, name.as_bytes());
            entries.push(Entry::file(name, hash, size));
        }
        let top = node(
            &store,
            vec![Entry::tree("wide.example", node(&store, entries), 0)],
        );
        let root = root(&store, Kind::Http, "http-test", top);
        let view = TreeView::open(Arc::clone(&store), root).unwrap();
        for name in &names {
            let (hash, _, _) = file(view.lookup("wide.example", name).unwrap());
            assert_eq!(hash, Hash::of(name.as_bytes()), "{name}");
        }
        // Before the first, between two, and after the last.
        for absent in ["a", "entry0000x", "entry0001", "zzz"] {
            assert_eq!(
                view.lookup("wide.example", absent).unwrap(),
                Response::NotFound,
                "{absent}"
            );
        }
    }

    #[test]
    fn tree_nodes_are_decoded_once_and_shared_between_views() {
        let dir = agm_testutil::TestDir::new("serve-node-cache");
        let store = Arc::new(Store::open(&dir).unwrap());
        let (hash, size) = blob(&store, b"cached");
        let leaf = node(&store, vec![Entry::file("file.txt", hash, size)]);
        let host = node(&store, vec![Entry::tree("dir", leaf, 0)]);
        let top = node(&store, vec![Entry::tree("cache.example", host, 0)]);
        let root = root(&store, Kind::Http, "http-test", top);
        let cache = Arc::new(NodeCache::default());
        let first = TreeView::open(Arc::clone(&store), root)
            .unwrap()
            .with_cache(Arc::clone(&cache));
        file(first.lookup("cache.example", "dir/file.txt").unwrap());
        let cold = cache.stats();
        assert_eq!((cold.misses, cold.nodes), (3, 3), "{cold:?}");
        file(first.lookup("cache.example", "dir/file.txt").unwrap());
        // A second view of the same snapshot, as after a view swap, reads
        // nothing from the store either.
        let second = TreeView::open(Arc::clone(&store), root)
            .unwrap()
            .with_cache(Arc::clone(&cache));
        file(second.lookup("cache.example", "dir/file.txt").unwrap());
        let warm = cache.stats();
        assert_eq!((warm.misses, warm.hits), (3, 6), "{warm:?}");
    }

    #[test]
    fn a_bucket_deeper_than_a_hash_is_rejected() {
        // `name_prefix` indexes the hash, so a node claiming a deeper bucket
        // must be an error, never a panic.
        let dir = agm_testutil::TestDir::new("serve-depth");
        let store = Arc::new(Store::open(&dir).unwrap());
        let deep = Node::Bucket {
            depth: 200,
            children: Vec::new(),
        };
        let blob = deep.encode().unwrap();
        let bucket = store.insert(&Hash::of(&blob), &blob).unwrap();
        let top = node(&store, vec![Entry::tree("big.example", bucket, 0)]);
        let root = root(&store, Kind::Http, "http-test", top);
        let view = TreeView::open(Arc::clone(&store), root).unwrap();
        assert!(matches!(
            view.lookup("big.example", "entry"),
            Err(Error::BucketDepth(200))
        ));
        drop(view);
    }

    #[test]
    fn a_missing_root_or_node_is_an_error() {
        let fixture = Fixture::new("missing");
        let absent = Hash::of(b"no such root");
        assert!(matches!(
            TreeView::open(Arc::clone(&fixture.store), absent),
            Err(Error::MissingRoot(hash)) if hash == absent
        ));
        // Structural blobs must be present for a snapshot to be usable
        // (protocol §2), so a dangling child is an error, not a `404`.
        let dangling = node(
            &fixture.store,
            vec![Entry::tree("dangling.example", Hash::of(b"absent"), 0)],
        );
        let root = root(&fixture.store, Kind::Http, "http-test", dangling);
        let view = TreeView::open(Arc::clone(&fixture.store), root).unwrap();
        assert!(matches!(
            view.lookup("dangling.example", "x"),
            Err(Error::MissingTree(_))
        ));
    }

    #[test]
    fn a_root_that_is_not_a_root_document_is_an_error() {
        let dir = agm_testutil::TestDir::new("serve-root");
        let store = Arc::new(Store::open(&dir).unwrap());
        let id = store.insert(&Hash::of(b"not cjson"), b"not cjson").unwrap();
        assert!(matches!(
            TreeView::open(Arc::clone(&store), id),
            Err(Error::Root(agm_core::root::Error::Parse(_)))
        ));
        let not_utf8 = [0xffu8];
        let id = store.insert(&Hash::of(&not_utf8), &not_utf8).unwrap();
        assert!(matches!(
            TreeView::open(Arc::clone(&store), id),
            Err(Error::RootNotUtf8)
        ));
    }
}
