//! `volume.json` and transition ids (protocol §5.3, §4.2.2).
//!
//! A volume is one directory on the transfer medium; `volume.json` is its
//! manifest. It is signed, so it is written as CJSON and parsed strictly:
//! unknown fields, wrong types and out-of-range values are errors.
//!
//! The **transition id** (`tid`) is the first 40 bits of the hash of the
//! transition object as it appears in `volume.json`, in Crockford base32.
//! Repair lines name transitions by it, since several transitions can
//! produce the same snapshot.

use serde_json::{Map, Value};

use crate::cjson;
use crate::root::is_rfc3339_utc;
use crate::store::Hash;

/// The format tag of a volume document.
pub const FORMAT: &str = "volume/1";

/// A volume document (protocol §5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// The bundle id, shared by all volumes of one export.
    pub bundle: String,
    /// This volume's number, starting at 1.
    pub volume: u32,
    /// How many volumes the bundle has.
    pub volumes: u32,
    /// The reference time of the run that built it.
    pub created: String,
    /// The transitions this volume carries.
    pub transitions: Vec<Transition>,
    /// The structural archives, for limits.
    pub meta: Vec<MetaArchive>,
    /// The transport archives as written, for information.
    pub archives: Vec<String>,
    /// Key-transition statements (protocol §9.3), usually empty.
    pub trust: Vec<Value>,
    /// Figures for this volume.
    pub totals: Totals,
}

/// One transition of one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    /// The repository id.
    pub repository: String,
    /// The snapshots this transition applies to, sorted by `seq`;
    /// `None` is a site starting from nothing and may only appear alone.
    pub bases: Vec<Option<Base>>,
    /// The snapshot it produces.
    pub result: Base,
    /// The complete kept roots of the repository after it.
    pub keep: Vec<Hash>,
    /// Carry transitions this one depends on.
    pub needs: Vec<Need>,
    /// Its payload files and git bundles; the position is the file index.
    pub files: Vec<File>,
}

/// A snapshot: a sequence number and its root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Base {
    /// The snapshot's sequence number.
    pub seq: u64,
    /// Its root id.
    pub root: Hash,
}

/// A carry transition this transition depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Need {
    /// The bundle id of the carry transition.
    pub bundle: String,
    /// Its volume number.
    pub volume: u32,
}

/// What a file is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// A payload blob.
    Blob,
    /// A git bundle.
    Git,
}

impl FileKind {
    /// The name used in the document.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Blob => "blob",
            FileKind::Git => "git",
        }
    }
}

/// One payload file or git bundle of a transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    /// Whether it is a blob or a git bundle.
    pub kind: FileKind,
    /// Its logical path inside the volume.
    pub path: String,
    /// The SHA-256 of its bytes.
    pub sha256: Hash,
    /// Its size in bytes.
    pub size: u64,
    /// The git repository, for a bundle.
    pub repo: Option<String>,
    /// The bundle's prerequisites, for a git bundle.
    pub prerequisites: Vec<String>,
    /// The bundle's tips, for a git bundle.
    pub tips: Vec<String>,
}

/// One structural archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaArchive {
    /// Its path, e.g. `meta/0001.zip`.
    pub file: String,
    /// How many structural blobs it holds.
    pub blobs: u64,
    /// The total uncompressed size.
    pub bytes: u64,
    /// The largest structural blob in it.
    pub max_blob: u64,
}

/// Totals of one volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Totals {
    /// The number of blobs.
    pub blobs: u64,
    /// Their total size.
    pub bytes: u64,
}

/// A volume error.
#[derive(Debug)]
pub enum Error {
    /// The document is not valid CJSON.
    Cjson(cjson::Error),
    /// The top level is not an object.
    NotAnObject,
    /// A field is missing, unknown, or of the wrong type.
    Field {
        /// The field's path, e.g. `transitions[0].keep`.
        path: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A value is outside the range the protocol allows.
    Value {
        /// The field's path.
        path: String,
        /// The offending value.
        value: String,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cjson(e) => write!(f, "invalid CJSON: {e}"),
            Error::NotAnObject => write!(f, "volume.json must be a JSON object"),
            Error::Field { path, what } => write!(f, "field {path:?}: {what}"),
            Error::Value { path, value } => write!(f, "field {path:?} has invalid value {value:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<cjson::Error> for Error {
    fn from(e: cjson::Error) -> Self {
        Error::Cjson(e)
    }
}

const VOLUME_FIELDS: [&str; 10] = [
    "agm",
    "bundle",
    "volume",
    "volumes",
    "created",
    "transitions",
    "meta",
    "archives",
    "trust",
    "totals",
];

const TRANSITION_FIELDS: [&str; 6] = ["repository", "bases", "result", "keep", "needs", "files"];

const FILE_FIELDS: [&str; 7] = [
    "kind",
    "path",
    "sha256",
    "size",
    "repo",
    "prerequisites",
    "tips",
];

pub(crate) fn field(path: &str, what: &'static str) -> Error {
    Error::Field {
        path: path.to_string(),
        what,
    }
}

pub(crate) fn invalid(path: &str, value: impl std::fmt::Display) -> Error {
    Error::Value {
        path: path.to_string(),
        value: value.to_string(),
    }
}

impl Volume {
    /// Serialise the volume as CJSON (protocol §5.3).
    ///
    /// # Errors
    /// Returns an error if a field is out of range.
    pub fn to_cjson(&self) -> Result<String, Error> {
        self.validate()?;
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(FORMAT.to_string()));
        object.insert("bundle".to_string(), Value::String(self.bundle.clone()));
        object.insert("volume".to_string(), Value::from(self.volume));
        object.insert("volumes".to_string(), Value::from(self.volumes));
        object.insert("created".to_string(), Value::String(self.created.clone()));
        // The files are written one at a time below, not as a tree: a
        // volume can list a million (check C5).
        object.insert(
            "transitions".to_string(),
            Value::Array(
                self.transitions
                    .iter()
                    .map(Transition::to_value_without_files)
                    .collect(),
            ),
        );
        object.insert(
            "meta".to_string(),
            Value::Array(
                self.meta
                    .iter()
                    .map(|meta| {
                        let mut object = Map::new();
                        object.insert("file".to_string(), Value::String(meta.file.clone()));
                        object.insert("blobs".to_string(), Value::from(meta.blobs));
                        object.insert("bytes".to_string(), Value::from(meta.bytes));
                        object.insert("max_blob".to_string(), Value::from(meta.max_blob));
                        Value::Object(object)
                    })
                    .collect(),
            ),
        );
        object.insert(
            "archives".to_string(),
            Value::Array(
                self.archives
                    .iter()
                    .map(|path| Value::String(path.clone()))
                    .collect(),
            ),
        );
        object.insert("trust".to_string(), Value::Array(self.trust.clone()));
        let mut totals = Map::new();
        totals.insert("blobs".to_string(), Value::from(self.totals.blobs));
        totals.insert("bytes".to_string(), Value::from(self.totals.bytes));
        object.insert("totals".to_string(), Value::Object(totals));
        Ok(cjson::to_cjson_with(
            &Value::Object(object),
            &mut |path, out| {
                let [
                    cjson::Step::Key(transitions),
                    cjson::Step::Index(i),
                    cjson::Step::Key(files),
                ] = path
                else {
                    return Ok(false);
                };
                if transitions != "transitions" || files != "files" {
                    return Ok(false);
                }
                write_files(&self.transitions[*i].files, out)?;
                Ok(true)
            },
        )?)
    }

    /// Parse a volume strictly (protocol §1 and §5.3).
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types and
    /// out-of-range values.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        // Each file is converted as it is parsed, not kept as a tree: a
        // volume can list a million (check C5).
        let mut sink = FileSink::default();
        let value = match cjson::from_cjson_with(text, &mut sink) {
            Ok(value) => value,
            Err(cjson::Error::Rejected) => {
                return Err(sink
                    .error
                    .unwrap_or_else(|| field("transitions", "a file was rejected")));
            }
            Err(error) => return Err(error.into()),
        };
        let Value::Object(object) = value else {
            return Err(Error::NotAnObject);
        };
        check_fields(&object, &VOLUME_FIELDS, "")?;
        if string(&object, "agm", "")? != FORMAT {
            return Err(invalid("agm", string(&object, "agm", "")?));
        }
        let bundle = string(&object, "bundle", "")?;
        if !is_bundle_id(&bundle) {
            return Err(invalid("bundle", bundle));
        }
        let volume = integer(&object, "volume", "")?;
        let volumes = integer(&object, "volumes", "")?;
        let volume = u32::try_from(volume).map_err(|_| invalid("volume", volume))?;
        let volumes = u32::try_from(volumes).map_err(|_| invalid("volumes", volumes))?;
        if volume == 0 || volumes == 0 || volume > volumes {
            return Err(invalid("volume", format!("{volume} of {volumes}")));
        }
        let created = string(&object, "created", "")?;
        if !is_rfc3339_utc(&created) {
            return Err(invalid("created", created));
        }
        let mut transitions = array(&object, "transitions", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| Transition::from_value(value, &format!("transitions[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        for (i, transition) in transitions.iter_mut().enumerate() {
            transition.files = sink.files.remove(&i).unwrap_or_default();
        }
        let meta = array(&object, "meta", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| MetaArchive::from_value(value, &format!("meta[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let archives = array(&object, "archives", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let path = value
                    .as_str()
                    .ok_or_else(|| field(&format!("archives[{i}]"), "expected a string"))?;
                if !is_printable(path, 200) {
                    return Err(invalid(&format!("archives[{i}]"), path));
                }
                Ok(path.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let trust = array(&object, "trust", "")?.clone();
        let totals_value = object
            .get("totals")
            .ok_or_else(|| field("totals", "missing"))?;
        let Value::Object(totals_object) = totals_value else {
            return Err(field("totals", "expected an object"));
        };
        check_fields(totals_object, &["blobs", "bytes"], "totals")?;
        let totals = Totals {
            blobs: integer(totals_object, "blobs", "totals")?,
            bytes: integer(totals_object, "bytes", "totals")?,
        };
        let volume = Self {
            bundle,
            volume,
            volumes,
            created,
            transitions,
            meta,
            archives,
            trust,
            totals,
        };
        volume.validate()?;
        Ok(volume)
    }

    /// Validate the document's invariants (protocol §5.3).
    ///
    /// # Errors
    /// Returns an error for an empty transition list or an invalid one.
    pub fn validate(&self) -> Result<(), Error> {
        if !is_bundle_id(&self.bundle) {
            return Err(invalid("bundle", &self.bundle));
        }
        if self.transitions.is_empty() {
            return Err(field("transitions", "a volume carries at least one"));
        }
        for (i, transition) in self.transitions.iter().enumerate() {
            transition.validate(&format!("transitions[{i}]"))?;
        }
        for (i, meta) in self.meta.iter().enumerate() {
            meta.validate(&format!("meta[{i}]"))?;
        }
        for (i, archive) in self.archives.iter().enumerate() {
            if !is_logical_path(archive) {
                return Err(invalid(&format!("archives[{i}]"), archive));
            }
        }
        Ok(())
    }
}

/// Write `files` as a CJSON array, one file at a time.
pub(crate) fn write_files(files: &[File], out: &mut String) -> Result<(), cjson::Error> {
    out.push('[');
    for (j, file) in files.iter().enumerate() {
        if j > 0 {
            out.push(',');
        }
        out.push_str(&cjson::to_cjson(&file.to_value())?);
    }
    out.push(']');
    Ok(())
}

/// Takes the files of `transitions[i].files` as they are parsed, in a
/// volume or a history.
#[derive(Default)]
pub(crate) struct FileSink {
    /// The files of each transition, by its index.
    pub(crate) files: std::collections::BTreeMap<usize, Vec<File>>,
    /// Why a file was refused.
    pub(crate) error: Option<Error>,
}

impl cjson::ItemSink for FileSink {
    fn takes(&self, path: &[cjson::Step]) -> bool {
        match path {
            [
                cjson::Step::Key(transitions),
                cjson::Step::Index(_),
                cjson::Step::Key(files),
            ] => transitions == "transitions" && files == "files",
            // A record stored on its own (protocol §4.0) has its `files`
            // at the top level.
            [cjson::Step::Key(files)] => files == "files",
            _ => false,
        }
    }

    fn item(&mut self, path: &[cjson::Step], value: Value) -> bool {
        let (index, where_) = match path {
            [_, cjson::Step::Index(i), _, cjson::Step::Index(j)] => {
                (*i, format!("transitions[{i}].files[{j}]"))
            }
            [_, cjson::Step::Index(j)] => (0, format!("files[{j}]")),
            _ => return true,
        };
        match File::from_value(&value, &where_) {
            Ok(file) => {
                self.files.entry(index).or_default().push(file);
                true
            }
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }
}

impl Transition {
    /// The transition as one tree, files included: what [`Transition::tid`]
    /// and `Volume::to_cjson` write piecewise, kept for the tests that
    /// compare the two.
    #[cfg(test)]
    pub(crate) fn to_value(&self) -> Value {
        let mut value = self.to_value_without_files();
        if let Value::Object(object) = &mut value {
            object.insert(
                "files".to_string(),
                Value::Array(self.files.iter().map(File::to_value).collect()),
            );
        }
        value
    }

    /// The transition as a tree, with an empty `files` list.
    pub(crate) fn to_value_without_files(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "repository".to_string(),
            Value::String(self.repository.clone()),
        );
        object.insert(
            "bases".to_string(),
            Value::Array(
                self.bases
                    .iter()
                    .map(|base| match base {
                        Some(base) => base.to_value(),
                        None => Value::Null,
                    })
                    .collect(),
            ),
        );
        object.insert("result".to_string(), self.result.to_value());
        object.insert(
            "keep".to_string(),
            Value::Array(
                self.keep
                    .iter()
                    .map(|hash| Value::String(hash.to_hex()))
                    .collect(),
            ),
        );
        object.insert(
            "needs".to_string(),
            Value::Array(
                self.needs
                    .iter()
                    .map(|need| {
                        let mut object = Map::new();
                        object.insert("bundle".to_string(), Value::String(need.bundle.clone()));
                        object.insert("volume".to_string(), Value::from(need.volume));
                        Value::Object(object)
                    })
                    .collect(),
            ),
        );
        object.insert("files".to_string(), Value::Array(Vec::new()));
        Value::Object(object)
    }

    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &TRANSITION_FIELDS, path)?;
        let repository = string(object, "repository", path)?;
        if !crate::root::is_repository_id(&repository) {
            return Err(invalid(&format!("{path}.repository"), repository));
        }
        let bases = array(object, "bases", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| {
                if value.is_null() {
                    Ok(None)
                } else {
                    Base::from_value(value, &format!("{path}.bases[{i}]")).map(Some)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result = Base::from_value(
            object
                .get("result")
                .ok_or_else(|| field(&format!("{path}.result"), "missing"))?,
            &format!("{path}.result"),
        )?;
        let keep = array(object, "keep", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let text = value
                    .as_str()
                    .ok_or_else(|| field(&format!("{path}.keep[{i}]"), "expected a string"))?;
                Hash::from_hex(text).map_err(|_| invalid(&format!("{path}.keep[{i}]"), text))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let needs = array(object, "needs", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let Value::Object(object) = value else {
                    return Err(field(&format!("{path}.needs[{i}]"), "expected an object"));
                };
                check_fields(object, &["bundle", "volume"], &format!("{path}.needs[{i}]"))?;
                let bundle = string(object, "bundle", &format!("{path}.needs[{i}]"))?;
                if !is_bundle_id(&bundle) {
                    return Err(invalid(&format!("{path}.needs[{i}].bundle"), bundle));
                }
                let volume = integer(object, "volume", &format!("{path}.needs[{i}]"))?;
                let volume = u32::try_from(volume)
                    .map_err(|_| invalid(&format!("{path}.needs[{i}].volume"), volume))?;
                if volume == 0 {
                    return Err(invalid(&format!("{path}.needs[{i}].volume"), volume));
                }
                Ok(Need { bundle, volume })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let files = array(object, "files", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| File::from_value(value, &format!("{path}.files[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let transition = Self {
            repository,
            bases,
            result,
            keep,
            needs,
            files,
        };
        transition.validate(path)?;
        Ok(transition)
    }

    /// Whether this is a carry transition: its single base is its own
    /// result, so it changes nothing and only brings files that another
    /// transition of the same bundle `needs` (protocol §5.3).
    #[must_use]
    pub fn is_carry(&self) -> bool {
        self.bases == [Some(self.result)]
    }

    /// Validate the transition's invariants (protocol §5.3).
    ///
    /// # Errors
    /// Returns an error for unsorted or repeated bases, a null base that is
    /// not alone, a `keep` that is empty, repeated or missing the result,
    /// and files whose kind does not match their fields.
    pub fn validate(&self, path: &str) -> Result<(), Error> {
        validate_transition(
            &self.bases,
            self.result,
            &self.keep,
            &self.needs,
            &self.files,
            path,
        )
    }

    /// The transition id of the object as it stands, without validation
    /// (used when recording a history entry).
    #[cfg(test)]
    pub(crate) fn raw_tid(&self) -> String {
        let text = cjson::to_cjson(&self.to_value()).unwrap_or_default();
        tid_of(text.as_bytes())
    }

    /// The transition id: the first 40 bits of the hash of this transition
    /// object, in Crockford base32 (protocol §4.2.2).
    ///
    /// # Errors
    /// Returns an error if the transition is invalid.
    pub fn tid(&self) -> Result<String, Error> {
        self.validate("transition")?;
        let text = cjson::to_cjson_with(&self.to_value_without_files(), &mut |path, out| {
            if !matches!(path, [cjson::Step::Key(key)] if key == "files") {
                return Ok(false);
            }
            write_files(&self.files, out)?;
            Ok(true)
        })?;
        Ok(crate::volume::tid_of(text.as_bytes()))
    }
}

/// Validate a transition from its parts, without building one: the history
/// records transitions that carry no repository of their own.
///
/// # Errors
/// Returns an error for unsorted or repeated bases, a null base that is not
/// alone, a `keep` that is empty, repeated or missing the result, and files
/// whose kind does not match their fields.
pub(crate) fn validate_transition(
    bases: &[Option<Base>],
    result: Base,
    keep: &[Hash],
    needs: &[Need],
    files: &[File],
    path: &str,
) -> Result<(), Error> {
    if bases.iter().any(Option::is_none) && bases.len() != 1 {
        return Err(field(
            &format!("{path}.bases"),
            "a null base may only appear alone",
        ));
    }
    let mut previous = 0u64;
    for base in bases.iter().flatten() {
        if base.seq <= previous {
            return Err(field(
                &format!("{path}.bases"),
                "bases must be sorted by seq and unique",
            ));
        }
        previous = base.seq;
    }
    if result.seq == 0 {
        return Err(invalid(&format!("{path}.result.seq"), 0));
    }
    if bases == [Some(result)] {
        // A carry changes nothing and depends on nothing (§5.3).
        if !needs.is_empty() {
            return Err(field(
                &format!("{path}.needs"),
                "a carry transition needs nothing",
            ));
        }
    } else {
        for base in bases.iter().flatten() {
            if base.seq >= result.seq {
                return Err(field(
                    &format!("{path}.bases"),
                    "a base must be older than the result, except in a carry transition",
                ));
            }
        }
    }
    if keep.is_empty() {
        return Err(field(&format!("{path}.keep"), "must not be empty"));
    }
    if !keep.contains(&result.root) {
        return Err(field(
            &format!("{path}.keep"),
            "must contain the result root",
        ));
    }
    // Protocol §5.3: `keep` must still contain the newest allowed base
    // root, so a site at that base has a fallback.
    if let Some(newest) = bases.iter().flatten().next_back()
        && !keep.contains(&newest.root)
    {
        return Err(field(
            &format!("{path}.keep"),
            "must contain the newest base root",
        ));
    }
    let unique: std::collections::BTreeSet<&Hash> = keep.iter().collect();
    if unique.len() != keep.len() {
        return Err(field(&format!("{path}.keep"), "roots must be unique"));
    }
    for (i, file) in files.iter().enumerate() {
        file.validate(&format!("{path}.files[{i}]"))?;
    }
    Ok(())
}

/// The transition id of a CJSON document: the first 40 bits of its hash,
/// in Crockford base32 (protocol §4.2.2).
#[must_use]
pub fn tid_of(bytes: &[u8]) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(bytes);
    crate::crockford::encode(&digest, 8)
}

/// The bundle id of an export (protocol §5.1):
/// `<YYYYMMDDTHHMMZ>-<8 hex>`, where the hex part is the first 32 bits of
/// the hash over the CJSON array of `[repository, bases, result]` of every
/// transition in the bundle, sorted.
///
/// # Errors
/// Returns an error for an invalid timestamp or an invalid transition.
pub fn bundle_id(reference_time: &str, transitions: &[Transition]) -> Result<String, Error> {
    let stamp =
        compact_timestamp(reference_time).ok_or_else(|| invalid("created", reference_time))?;
    let mut keyed = Vec::with_capacity(transitions.len());
    for transition in transitions {
        transition.validate("transition")?;
        let key = Value::Array(vec![
            Value::String(transition.repository.clone()),
            Value::Array(
                transition
                    .bases
                    .iter()
                    .map(|base| match base {
                        Some(base) => base.to_value(),
                        None => Value::Null,
                    })
                    .collect(),
            ),
            transition.result.to_value(),
        ]);
        let text = cjson::to_cjson(&key)?;
        keyed.push((text, key));
    }
    // Sorting the serialised elements sorts by the repository, then by the
    // bases and the result, which is the same on every run.
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let elements: Vec<Value> = keyed.into_iter().map(|(_, value)| value).collect();
    let text = cjson::to_cjson(&Value::Array(elements))?;
    let digest = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes());
    let mut hex = String::with_capacity(8);
    for byte in &digest[..4] {
        use std::fmt::Write as _;
        // Writing to a `String` cannot fail.
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(format!("{stamp}-{hex}"))
}

/// `YYYY-MM-DDTHH:MM:SSZ` → `YYYYMMDDTHHMMZ` (protocol §5.1).
#[must_use]
pub fn compact_timestamp(rfc3339: &str) -> Option<String> {
    if !is_rfc3339_utc(rfc3339) {
        return None;
    }
    Some(format!(
        "{}{}{}T{}{}Z",
        &rfc3339[0..4],
        &rfc3339[5..7],
        &rfc3339[8..10],
        &rfc3339[11..13],
        &rfc3339[14..16],
    ))
}

impl Base {
    /// The base as a JSON value (also used by the history document).
    #[must_use]
    pub(crate) fn to_value(self) -> Value {
        let mut object = Map::new();
        object.insert("seq".to_string(), Value::from(self.seq));
        object.insert("root".to_string(), Value::String(self.root.to_hex()));
        Value::Object(object)
    }

    pub(crate) fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &["seq", "root"], path)?;
        let seq = integer(object, "seq", path)?;
        let root_text = string(object, "root", path)?;
        let root =
            Hash::from_hex(&root_text).map_err(|_| invalid(&format!("{path}.root"), &root_text))?;
        Ok(Self { seq, root })
    }
}

impl File {
    pub(crate) fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "kind".to_string(),
            Value::String(self.kind.as_str().to_string()),
        );
        object.insert("path".to_string(), Value::String(self.path.clone()));
        object.insert("sha256".to_string(), Value::String(self.sha256.to_hex()));
        object.insert("size".to_string(), Value::from(self.size));
        if self.kind == FileKind::Git {
            object.insert(
                "repo".to_string(),
                Value::String(self.repo.clone().unwrap_or_default()),
            );
            object.insert(
                "prerequisites".to_string(),
                Value::Array(
                    self.prerequisites
                        .iter()
                        .map(|id| Value::String(id.clone()))
                        .collect(),
                ),
            );
            object.insert(
                "tips".to_string(),
                Value::Array(
                    self.tips
                        .iter()
                        .map(|id| Value::String(id.clone()))
                        .collect(),
                ),
            );
        }
        Value::Object(object)
    }

    pub(crate) fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &FILE_FIELDS, path)?;
        let kind = match string(object, "kind", path)?.as_str() {
            "blob" => FileKind::Blob,
            "git" => FileKind::Git,
            other => return Err(invalid(&format!("{path}.kind"), other)),
        };
        let file_path = string(object, "path", path)?;
        if !is_logical_path(&file_path) {
            return Err(invalid(&format!("{path}.path"), file_path));
        }
        let sha256_text = string(object, "sha256", path)?;
        let sha256 = Hash::from_hex(&sha256_text)
            .map_err(|_| invalid(&format!("{path}.sha256"), &sha256_text))?;
        let size = integer(object, "size", path)?;
        let (repo, prerequisites, tips) = match kind {
            FileKind::Blob => {
                for extra in ["repo", "prerequisites", "tips"] {
                    if object.contains_key(extra) {
                        return Err(field(
                            &format!("{path}.{extra}"),
                            "only a git file has this field",
                        ));
                    }
                }
                (None, Vec::new(), Vec::new())
            }
            FileKind::Git => {
                let repo = string(object, "repo", path)?;
                if !is_printable(&repo, 200) {
                    return Err(invalid(&format!("{path}.repo"), repo));
                }
                let prerequisites = object_ids(object, "prerequisites", path)?;
                let tips = object_ids(object, "tips", path)?;
                (Some(repo), prerequisites, tips)
            }
        };
        Ok(Self {
            kind,
            path: file_path,
            sha256,
            size,
            repo,
            prerequisites,
            tips,
        })
    }

    pub(crate) fn validate(&self, path: &str) -> Result<(), Error> {
        if !is_logical_path(&self.path) {
            return Err(invalid(&format!("{path}.path"), &self.path));
        }
        // Protocol §5.2: `files/<hh>/<h12>-<name>` for a payload blob,
        // `git/<hh>/<h12>-<repo>.bundle` for a git bundle.
        let shape_ok = match self.kind {
            FileKind::Blob => self.path.starts_with("files/"),
            FileKind::Git => self.path.starts_with("git/") && self.path.ends_with(".bundle"),
        };
        if !shape_ok {
            return Err(invalid(&format!("{path}.path"), &self.path));
        }
        match self.kind {
            FileKind::Git => {
                if self.repo.is_none() {
                    return Err(field(&format!("{path}.repo"), "a git file needs a repo"));
                }
                for id in self.prerequisites.iter().chain(self.tips.iter()) {
                    if !is_object_id(id) {
                        return Err(invalid(
                            &format!("{path}.tips"),
                            format!("{id:?} is not a git object id"),
                        ));
                    }
                }
            }
            FileKind::Blob => {
                if self.repo.is_some() || !self.prerequisites.is_empty() || !self.tips.is_empty() {
                    return Err(field(path, "a blob file has no git fields"));
                }
            }
        }
        Ok(())
    }
}

/// Whether `file` may name structural data: an archive under `meta/`
/// (protocol §5.2), or with `layout = "tree"` the directory `meta` that
/// holds the plain structural files (§5.3).
fn is_meta_file(file: &str) -> bool {
    file == META_DIRECTORY || (is_logical_path(file) && file.starts_with("meta/"))
}

/// The directory of the structural data in a volume (protocol §5.2).
pub const META_DIRECTORY: &str = "meta";

impl MetaArchive {
    /// Validate the archive's path.
    ///
    /// # Errors
    /// Returns an error if it is neither a relative path under `meta/` nor
    /// the directory `meta` itself.
    pub fn validate(&self, path: &str) -> Result<(), Error> {
        if !is_meta_file(&self.file) {
            return Err(invalid(&format!("{path}.file"), &self.file));
        }
        Ok(())
    }

    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &["file", "blobs", "bytes", "max_blob"], path)?;
        let file = string(object, "file", path)?;
        if !is_meta_file(&file) {
            return Err(invalid(&format!("{path}.file"), file));
        }
        Ok(Self {
            file,
            blobs: integer(object, "blobs", path)?,
            bytes: integer(object, "bytes", path)?,
            max_blob: integer(object, "max_blob", path)?,
        })
    }
}

pub(crate) fn check_fields(
    object: &Map<String, Value>,
    known: &[&str],
    path: &str,
) -> Result<(), Error> {
    for key in object.keys() {
        if !known.contains(&key.as_str()) {
            let field_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            return Err(field(&field_path, "unknown field"));
        }
    }
    Ok(())
}

pub(crate) fn string(
    object: &Map<String, Value>,
    field_name: &str,
    path: &str,
) -> Result<String, Error> {
    let full = if path.is_empty() {
        field_name.to_string()
    } else {
        format!("{path}.{field_name}")
    };
    match object.get(field_name) {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(field(&full, "expected a string")),
        None => Err(field(&full, "missing")),
    }
}

pub(crate) fn integer(
    object: &Map<String, Value>,
    field_name: &str,
    path: &str,
) -> Result<u64, Error> {
    let full = if path.is_empty() {
        field_name.to_string()
    } else {
        format!("{path}.{field_name}")
    };
    match object.get(field_name) {
        Some(Value::Number(number)) => number
            .as_u64()
            .ok_or_else(|| field(&full, "expected a non-negative integer")),
        Some(_) => Err(field(&full, "expected an integer")),
        None => Err(field(&full, "missing")),
    }
}

pub(crate) fn array<'a>(
    object: &'a Map<String, Value>,
    field_name: &str,
    path: &str,
) -> Result<&'a Vec<Value>, Error> {
    let full = if path.is_empty() {
        field_name.to_string()
    } else {
        format!("{path}.{field_name}")
    };
    match object.get(field_name) {
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(field(&full, "expected an array")),
        None => Err(field(&full, "missing")),
    }
}

fn object_ids(
    object: &Map<String, Value>,
    field_name: &str,
    path: &str,
) -> Result<Vec<String>, Error> {
    let full = format!("{path}.{field_name}");
    let items = array(object, field_name, path)?;
    let mut ids = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .ok_or_else(|| field(&format!("{full}[{i}]"), "expected a string"))?;
        if !is_object_id(text) {
            return Err(invalid(&format!("{full}[{i}]"), text));
        }
        ids.push(text.to_string());
    }
    Ok(ids)
}

/// Whether `text` is a lowercase 40 or 64 character git object id.
#[must_use]
pub fn is_object_id(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64)
        && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `text` is a bundle id: `YYYYMMDDTHHMMZ-` followed by eight
/// lowercase hex characters (protocol §5.1).
#[must_use]
pub fn is_bundle_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 23 || bytes[14] != b'-' {
        return false;
    }
    let stamp = &text[..14];
    let date_ok = stamp[..8].bytes().all(|b| b.is_ascii_digit()) && stamp.as_bytes()[8] == b'T';
    let time_ok = stamp[9..13].bytes().all(|b| b.is_ascii_digit()) && stamp.as_bytes()[13] == b'Z';
    date_ok
        && time_ok
        && is_rfc3339_utc(&format!(
            "{}-{}-{}T{}:{}:00Z",
            &stamp[0..4],
            &stamp[4..6],
            &stamp[6..8],
            &stamp[9..11],
            &stamp[11..13],
        ))
        && text[15..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `text` is a volume-relative logical path: printable ASCII, no
/// leading `/`, no `..` segment, at most 200 characters.
#[must_use]
pub fn is_logical_path(text: &str) -> bool {
    !text.is_empty()
        && is_printable(text, 200)
        && !text.starts_with('/')
        // A logical path names a file, never a directory.
        && !text.ends_with('/')
        && !text.contains("//")
        && text
            .split('/')
            .all(|segment| segment != ".." && segment != ".")
        && !text.contains('\\')
}

fn is_printable(text: &str, max: usize) -> bool {
    text.len() <= max && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Parse a [`Base`] from a JSON value (used by the history document).
///
/// # Errors
/// Returns an error for a missing or malformed field.
pub(crate) fn from_value_base(value: &Value, path: &str) -> Result<Base, Error> {
    Base::from_value(value, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn sample() -> Volume {
        Volume {
            bundle: "20261208T1947Z-3f2a9c1e".to_string(),
            volume: 1,
            volumes: 3,
            created: "2026-12-08T19:47:50Z".to_string(),
            transitions: vec![
                Transition {
                    repository: "crates-top5000".to_string(),
                    bases: vec![
                        Some(Base {
                            seq: 38,
                            root: hash(1),
                        }),
                        Some(Base {
                            seq: 41,
                            root: hash(2),
                        }),
                    ],
                    result: Base {
                        seq: 42,
                        root: hash(3),
                    },
                    keep: vec![hash(2), hash(3)],
                    needs: vec![],
                    files: vec![File {
                        kind: FileKind::Blob,
                        path: "files/3f/2a9c1e0b7d44-serde-1.0.210.crate".to_string(),
                        sha256: hash(4),
                        size: 78_000,
                        repo: None,
                        prerequisites: vec![],
                        tips: vec![],
                    }],
                },
                Transition {
                    repository: "git-rust".to_string(),
                    bases: vec![None],
                    result: Base {
                        seq: 9,
                        root: hash(5),
                    },
                    keep: vec![hash(5)],
                    needs: vec![Need {
                        bundle: "20261101T1200Z-0badc0de".to_string(),
                        volume: 2,
                    }],
                    files: vec![File {
                        kind: FileKind::Git,
                        path: "git/7c/41d09a2b3e5f-tokio.bundle".to_string(),
                        sha256: hash(6),
                        size: 123_456,
                        repo: Some("github.com/tokio-rs/tokio".to_string()),
                        prerequisites: vec!["0".repeat(40)],
                        tips: vec!["a".repeat(40)],
                    }],
                },
            ],
            meta: vec![MetaArchive {
                file: "meta/0001.zip".to_string(),
                blobs: 4211,
                bytes: 31_457_280,
                max_blob: 52_428_800,
            }],
            archives: vec!["payload/0001.zip".to_string()],
            trust: vec![],
            totals: Totals {
                blobs: 51234,
                bytes: 987_654_321,
            },
        }
    }

    #[test]
    fn roundtrips_as_cjson() {
        let volume = sample();
        let text = volume.to_cjson().unwrap();
        assert!(text.starts_with(r#"{"agm":"volume/1","archives":["#));
        assert_eq!(Volume::from_cjson(&text).unwrap(), volume);
        // Deterministic: the same document always gives the same bytes.
        assert_eq!(volume.to_cjson().unwrap(), text);
    }

    #[test]
    fn unknown_and_missing_fields_are_rejected() {
        let text = sample().to_cjson().unwrap();
        let with_extra = text.replace(r#""volume":1"#, r#""volume":1,"extra":0"#);
        let err = Volume::from_cjson(&with_extra).unwrap_err();
        assert!(
            matches!(err, Error::Field { ref path, .. } if path == "extra"),
            "{err}"
        );
        let without_bundle = text.replace(r#""bundle":"20261208T1947Z-3f2a9c1e","#, "");
        assert!(Volume::from_cjson(&without_bundle).is_err());
    }

    #[test]
    fn bad_values_are_rejected() {
        let text = sample().to_cjson().unwrap();
        for (from, to) in [
            (r#""volume":1"#, r#""volume":0"#),
            (r#""volume":1,"volumes":3"#, r#""volume":4,"volumes":3"#),
            (
                r#""created":"2026-12-08T19:47:50Z""#,
                r#""created":"08.12.2026""#,
            ),
            ("files/3f/", "../3f/"),
        ] {
            let broken = text.replace(from, to);
            assert!(
                Volume::from_cjson(&broken).is_err(),
                "{from} -> {to} was accepted"
            );
        }
        let broken = text.replace("volume/1", "volume/2");
        assert!(Volume::from_cjson(&broken).is_err());
    }

    #[test]
    fn transitions_are_validated() {
        // Bases must be sorted and unique.
        let mut volume = sample();
        volume.transitions[0].bases = vec![
            Some(Base {
                seq: 41,
                root: hash(2),
            }),
            Some(Base {
                seq: 38,
                root: hash(1),
            }),
        ];
        assert!(volume.to_cjson().is_err());
        // A null base may only appear alone.
        let mut volume = sample();
        volume.transitions[0].bases = vec![
            None,
            Some(Base {
                seq: 41,
                root: hash(2),
            }),
        ];
        assert!(volume.to_cjson().is_err());
        // A base must be older than the result.
        let mut volume = sample();
        volume.transitions[0].bases = vec![Some(Base {
            seq: 42,
            root: hash(2),
        })];
        assert!(volume.to_cjson().is_err());
        // Except in a carry, whose single base is its result (§6.1 check
        // 3), and which needs nothing.
        let mut volume = sample();
        let result = volume.transitions[0].result;
        volume.transitions[0].bases = vec![Some(result)];
        assert!(volume.transitions[0].is_carry());
        let text = volume.to_cjson().unwrap();
        assert_eq!(Volume::from_cjson(&text).unwrap(), volume);
        volume.transitions[0].needs = vec![Need {
            bundle: volume.bundle.clone(),
            volume: 1,
        }];
        assert!(volume.to_cjson().is_err());
        // keep must contain the result root.
        let mut volume = sample();
        volume.transitions[0].keep = vec![hash(2)];
        assert!(volume.to_cjson().is_err());
        // keep must not repeat.
        let mut volume = sample();
        volume.transitions[0].keep = vec![hash(3), hash(3)];
        assert!(volume.to_cjson().is_err());
        // keep must contain the newest base root, as a fallback.
        let mut volume = sample();
        volume.transitions[0].keep = vec![hash(3)];
        assert!(volume.to_cjson().is_err());
    }

    #[test]
    fn meta_names_an_archive_under_meta_or_the_directory_itself() {
        for (file, ok) in [
            ("meta/0001.zip", true),
            ("meta", true),
            ("meta/", false),
            ("metadata", false),
            ("payload/0001.zip", false),
            ("../meta", false),
        ] {
            let mut volume = sample();
            volume.meta[0].file = file.to_string();
            assert_eq!(volume.to_cjson().is_ok(), ok, "{file}");
        }
    }

    #[test]
    fn file_kinds_are_checked() {
        let mut volume = sample();
        volume.transitions[1].files[0].repo = None;
        assert!(volume.to_cjson().is_err());
        // A blob file may not carry git fields.
        let mut volume = sample();
        volume.transitions[0].files[0].tips = vec!["a".repeat(40)];
        assert!(volume.to_cjson().is_err());
        // Object ids must be 40 or 64 lowercase hex characters.
        let mut volume = sample();
        volume.transitions[1].files[0].tips = vec!["xyz".to_string()];
        assert!(volume.to_cjson().is_err());
    }

    #[test]
    fn tid_is_eight_crockford_characters_of_the_transition_hash() {
        let volume = sample();
        let transition = &volume.transitions[0];
        let tid = transition.tid().unwrap();
        assert_eq!(tid.len(), 8);
        assert!(tid.bytes().all(|b| crate::crockford::ALPHABET.contains(&b)));
        // It is stable, and the two transitions differ.
        assert_eq!(tid, transition.tid().unwrap());
        assert_ne!(tid, volume.transitions[1].tid().unwrap());
        // It is the first 40 bits of H(CJSON of the transition object).
        let text = cjson::to_cjson(&transition.to_value()).unwrap();
        let digest = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes());
        let mut expected = String::new();
        let mut bits = 0u32;
        let mut accumulator = 0u32;
        for byte in digest {
            accumulator = (accumulator << 8) | u32::from(byte);
            bits += 8;
            while bits >= 5 && expected.len() < 8 {
                bits -= 5;
                expected.push(
                    crate::crockford::ALPHABET[((accumulator >> bits) & 0x1f) as usize] as char,
                );
            }
            if expected.len() == 8 {
                break;
            }
        }
        assert_eq!(tid, expected);
    }

    #[test]
    fn crockford_encoding_is_upper_case_and_bit_exact() {
        for input in [vec![0u8; 32], vec![0xff; 32], b"transition".to_vec()] {
            let tid = tid_of(&input);
            assert_eq!(tid.len(), 8);
            assert!(tid.bytes().all(|b| crate::crockford::ALPHABET.contains(&b)));
        }
        // The encoding is the first 40 bits of the hash, most significant
        // first, in the Crockford alphabet.
        let digest = <sha2::Sha256 as sha2::Digest>::digest(b"transition");
        let mut expected = String::new();
        let mut bits = 0u32;
        let mut accumulator = 0u32;
        for byte in digest {
            accumulator = (accumulator << 8) | u32::from(byte);
            bits += 8;
            while bits >= 5 && expected.len() < 8 {
                bits -= 5;
                expected.push(
                    crate::crockford::ALPHABET[((accumulator >> bits) & 0x1f) as usize] as char,
                );
            }
            if expected.len() == 8 {
                break;
            }
        }
        assert_eq!(tid_of(b"transition"), expected);
        // Different inputs give different ids.
        assert_ne!(tid_of(b"a"), tid_of(b"b"));
    }

    #[test]
    fn bundle_ids_have_the_protocol_shape() {
        assert!(is_bundle_id("20261208T1947Z-3f2a9c1e"));
        assert!(is_bundle_id("19700101T0000Z-00000000"));
        assert!(!is_bundle_id("20261208T1947Z-3F2A9C1E")); // upper-case hex
        assert!(!is_bundle_id("20261208T1947Z-3f2a9c1")); // short
        assert!(!is_bundle_id("20261208T1947Z3f2a9c1e")); // no dash
        assert!(!is_bundle_id("20261308T1947Z-3f2a9c1e")); // month 13
        assert!(!is_bundle_id("20261208T1947-3f2a9c1e")); // no Z
        assert!(!is_bundle_id(""));
    }

    #[test]
    fn file_paths_must_have_the_shape_of_their_kind() {
        // A blob must live under files/, a bundle under git/ and end in
        // .bundle, a structural archive under meta/.
        let mut volume = sample();
        volume.transitions[0].files[0].path = "git/3f/2a9c1e0b7d44-serde.crate".to_string();
        assert!(volume.to_cjson().is_err());
        let mut volume = sample();
        volume.transitions[1].files[0].path = "git/7c/41d09a2b3e5f-tokio.zip".to_string();
        assert!(volume.to_cjson().is_err());
        let mut volume = sample();
        volume.meta[0].file = "files/0001.zip".to_string();
        assert!(volume.to_cjson().is_err());
    }

    #[test]
    fn logical_paths_are_bounded_and_relative() {
        assert!(is_logical_path("files/3f/2a9c1e0b7d44-serde.crate"));
        assert!(is_logical_path("meta/0001.zip"));
        for bad in [
            "",
            "/abs/path",
            "../escape",
            "a/../b",
            "a/./b",
            "a//b",
            "a\\b",
            &"x".repeat(201),
            "with space in it? no: non-printable\there",
        ] {
            assert!(!is_logical_path(bad), "{bad:?} accepted");
        }
    }

    #[test]
    fn bundle_ids_are_deterministic_and_order_independent() {
        let volume = sample();
        let id = bundle_id("2026-12-08T19:47:50Z", &volume.transitions).unwrap();
        assert_eq!(&id[..14], "20261208T1947Z");
        assert_eq!(id.len(), 23);
        assert_eq!(&id[14..15], "-");
        assert!(
            id[15..]
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        // Same transitions, other order: the same id.
        let mut reversed = volume.transitions.clone();
        reversed.reverse();
        assert_eq!(bundle_id("2026-12-08T19:47:50Z", &reversed).unwrap(), id);
        // A different reference time changes the prefix; different
        // transitions change the hex part.
        let later = bundle_id("2026-12-15T10:10:10Z", &volume.transitions).unwrap();
        assert_eq!(&later[..14], "20261215T1010Z");
        assert_eq!(&later[15..], &id[15..]);
        let other = bundle_id("2026-12-08T19:47:50Z", &volume.transitions[..1]).unwrap();
        assert_ne!(&other[15..], &id[15..]);
    }

    #[test]
    fn bundle_ids_need_a_valid_timestamp() {
        let volume = sample();
        assert!(bundle_id("2026-12-08 19:47:50", &volume.transitions).is_err());
        assert!(bundle_id("", &volume.transitions).is_err());
        assert_eq!(
            compact_timestamp("2026-12-08T19:47:50Z").unwrap(),
            "20261208T1947Z"
        );
        assert_eq!(
            compact_timestamp("1970-01-01T00:00:00Z").unwrap(),
            "19700101T0000Z"
        );
        assert!(compact_timestamp("2026-12-08T19:47:50+00:00").is_none());
    }
}
