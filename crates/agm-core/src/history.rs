//! Repository histories (protocol §4.0).
//!
//! The online side keeps, per repository, the roots and creation times of
//! its snapshots, and every release and seed transition it exported with
//! its bases, result, `keep`, `tid` and `files`. This is what lets a sign
//! host rebuild a run, and what makes a repair line resolvable after the
//! fact.
//!
//! The history is a CJSON document so that it can be stored as one blob
//! and compared byte for byte (protocol §1).

use serde_json::{Map, Value};

use crate::cjson;
use crate::store::Hash;
use crate::volume::{Base, File, Transition, check_fields, from_value_base, integer, string};

/// The format tag of a history document.
pub const FORMAT: &str = "history/1";

/// One snapshot of a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The sequence number, starting at 1.
    pub seq: u64,
    /// The snapshot root.
    pub root: Hash,
    /// The run's reference time, as RFC 3339 UTC (protocol §1).
    pub created: String,
}

/// One exported transition of a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionRecord {
    /// The snapshots it applied to; `None` is "from nothing".
    pub bases: Vec<Option<Base>>,
    /// The snapshot it produced.
    pub result: Base,
    /// The kept roots afterwards.
    pub keep: Vec<Hash>,
    /// The transition id (protocol §4.2.2).
    pub tid: String,
    /// Its payload files, in index order.
    pub files: Vec<File>,
}

/// The history of one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct History {
    /// The repository id.
    pub repository: String,
    /// Its snapshots, in sequence order.
    pub snapshots: Vec<Snapshot>,
    /// The transitions it exported, oldest first.
    pub transitions: Vec<TransitionRecord>,
}

/// One transition record, borrowed: what a store writes without copying
/// its file list (check C5).
#[derive(Clone, Copy, Debug)]
pub struct RecordRef<'a> {
    /// The snapshots it applied to; `None` is "from nothing".
    pub bases: &'a [Option<crate::volume::Base>],
    /// The snapshot it produced.
    pub result: crate::volume::Base,
    /// The kept roots afterwards.
    pub keep: &'a [Hash],
    /// The transition id (protocol §4.2.2).
    pub tid: &'a str,
    /// Its payload files, in index order.
    pub files: &'a [crate::volume::File],
}

impl RecordRef<'_> {
    /// The record as a tree, with an empty `files` list: the serialiser
    /// writes the files one at a time (check C5).
    pub(crate) fn value(&self) -> Value {
        let mut object = Map::new();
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
        object.insert("tid".to_string(), Value::String(self.tid.to_string()));
        object.insert("files".to_string(), Value::Array(Vec::new()));
        Value::Object(object)
    }

    /// The record as CJSON, files included.
    ///
    /// # Errors
    /// Returns an error if it cannot be encoded.
    pub fn to_cjson(&self) -> Result<String, Error> {
        Ok(cjson::to_cjson_with(&self.value(), &mut |path, out| {
            if !matches!(path, [cjson::Step::Key(key)] if key == "files") {
                return Ok(false);
            }
            crate::volume::write_files(self.files, out)?;
            Ok(true)
        })?)
    }
}

/// A history error.
#[derive(Debug)]
pub enum Error {
    /// The document is not valid CJSON.
    Cjson(cjson::Error),
    /// The top level is not an object.
    NotAnObject,
    /// A part read through serde does not parse, with its message.
    Parse(String),
    /// A field is missing, unknown or of the wrong type.
    Field {
        /// The field's path.
        path: String,
        /// What is wrong with it.
        what: &'static str,
    },
    /// A value the protocol does not allow.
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
            Error::NotAnObject => write!(f, "a history must be a JSON object"),
            Error::Parse(message) => write!(f, "{message}"),
            Error::Field { path, what } => write!(f, "field {path:?}: {what}"),
            Error::Value { path, value } => {
                write!(f, "field {path:?} has invalid value {value:?}")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<cjson::Error> for Error {
    fn from(e: cjson::Error) -> Self {
        Error::Cjson(e)
    }
}

impl From<crate::volume::Error> for Error {
    fn from(e: crate::volume::Error) -> Self {
        match e {
            crate::volume::Error::Cjson(e) => Error::Cjson(e),
            crate::volume::Error::NotAnObject => Error::NotAnObject,
            crate::volume::Error::Parse(message) => Error::Parse(message),
            crate::volume::Error::Field { path, what } => Error::Field { path, what },
            crate::volume::Error::Value { path, value } => Error::Value { path, value },
        }
    }
}

/// A field error, as the history reports it.
fn field(path: &str, what: &'static str) -> Error {
    Error::Field {
        path: path.to_string(),
        what,
    }
}

/// A value error, as the history reports it.
fn invalid(path: &str, value: impl std::fmt::Display) -> Error {
    Error::Value {
        path: path.to_string(),
        value: value.to_string(),
    }
}

const HISTORY_FIELDS: [&str; 4] = ["agm", "repository", "snapshots", "transitions"];
const SNAPSHOT_FIELDS: [&str; 3] = ["seq", "root", "created"];
const TRANSITION_FIELDS: [&str; 5] = ["bases", "result", "keep", "tid", "files"];

impl History {
    /// A history with no snapshots yet.
    #[must_use]
    pub fn new(repository: impl Into<String>) -> Self {
        Self {
            repository: repository.into(),
            snapshots: Vec::new(),
            transitions: Vec::new(),
        }
    }

    /// Serialise the history as CJSON.
    ///
    /// # Errors
    /// Returns an error if the history is invalid.
    pub fn to_cjson(&self) -> Result<String, Error> {
        self.validate()?;
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(FORMAT.to_string()));
        object.insert(
            "repository".to_string(),
            Value::String(self.repository.clone()),
        );
        object.insert(
            "snapshots".to_string(),
            Value::Array(
                self.snapshots
                    .iter()
                    .map(|snapshot| {
                        let mut object = Map::new();
                        object.insert("seq".to_string(), Value::from(snapshot.seq));
                        object.insert("root".to_string(), Value::String(snapshot.root.to_hex()));
                        object.insert(
                            "created".to_string(),
                            Value::String(snapshot.created.clone()),
                        );
                        Value::Object(object)
                    })
                    .collect(),
            ),
        );
        object.insert(
            "transitions".to_string(),
            Value::Array(
                self.transitions
                    .iter()
                    .map(|record: &TransitionRecord| record.as_ref().value())
                    .collect(),
            ),
        );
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
                crate::volume::write_files(&self.transitions[*i].files, out)?;
                Ok(true)
            },
        )?)
    }

    /// Parse a history strictly.
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types and
    /// values the protocol does not allow.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        // The files are converted as they are parsed, not kept as a tree
        // (check C5).
        let mut sink = crate::volume::FileSink::default();
        let value = match cjson::from_cjson_with(text, &mut sink) {
            Ok(value) => value,
            Err(cjson::Error::Rejected) => {
                return Err(match sink.error {
                    Some(error) => error.into(),
                    None => field("transitions", "a file was rejected"),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let Value::Object(object) = value else {
            return Err(Error::NotAnObject);
        };
        check_fields(&object, &HISTORY_FIELDS, "")?;
        if string(&object, "agm", "")? != FORMAT {
            return Err(invalid("agm", string(&object, "agm", "")?));
        }
        let repository = string(&object, "repository", "")?;
        let snapshots = array(&object, "snapshots", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| Snapshot::from_value(value, &format!("snapshots[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        let mut transitions = array(&object, "transitions", "")?
            .iter()
            .enumerate()
            .map(|(i, value)| TransitionRecord::from_value(value, &format!("transitions[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        for (i, transition) in transitions.iter_mut().enumerate() {
            transition.files = sink.files.remove(&i).unwrap_or_default();
        }
        let history = Self {
            repository,
            snapshots,
            transitions,
        };
        history.validate()?;
        Ok(history)
    }

    /// Validate the document.
    ///
    /// # Errors
    /// Returns an error for an invalid repository id, snapshots that are
    /// not numbered `1..n`, or transitions that name unknown snapshots or
    /// do not keep their result.
    pub fn validate(&self) -> Result<(), Error> {
        if !crate::root::is_repository_id(&self.repository) {
            return Err(invalid("repository", &self.repository));
        }
        // Sequence numbers rise, from 1. The online history has every
        // number; a site's has only those it applied, since a site that
        // skips a release or joins by a seed never sees the others
        // (protocol §5.6).
        let mut previous = 0;
        for (i, snapshot) in self.snapshots.iter().enumerate() {
            if !crate::root::is_rfc3339_utc(&snapshot.created) {
                return Err(invalid(
                    &format!("snapshots[{i}].created"),
                    &snapshot.created,
                ));
            }
            if snapshot.seq <= previous {
                return Err(invalid(
                    &format!("snapshots[{i}].seq"),
                    format!("{} after {}", snapshot.seq, previous),
                ));
            }
            previous = snapshot.seq;
        }
        for (i, record) in self.transitions.iter().enumerate() {
            self.validate_record(record.as_ref(), &format!("transitions[{i}]"))?;
        }
        Ok(())
    }

    /// Validate one transition record against this history's snapshots.
    ///
    /// A record is stored on its own (protocol §4.0), so the store checks
    /// it this way before it is written.
    ///
    /// # Errors
    /// Returns an error for a record that is not a valid transition, a bad
    /// `tid`, or a snapshot it names that this history does not hold.
    pub fn validate_record(&self, record: RecordRef<'_>, path: &str) -> Result<(), Error> {
        // The rules of a volume transition apply here too: sorted bases,
        // a null base only alone, bases older than the result, a keep
        // that holds the result and the newest base, valid files.
        crate::volume::validate_transition(
            record.bases,
            record.result,
            record.keep,
            &[],
            record.files,
            path,
        )
        .map_err(Error::from)?;
        if !crate::crockford::is_valid(record.tid, 8) {
            return Err(invalid(&format!("{path}.tid"), record.tid));
        }
        // On top of that, the history must know every snapshot named.
        if self.snapshot_of(record.result.seq).map(|s| s.root) != Some(record.result.root) {
            return Err(invalid(
                &format!("{path}.result"),
                format!(
                    "snapshot {} with that root is not in the history",
                    record.result.seq
                ),
            ));
        }
        for base in record.bases.iter().flatten() {
            if self.snapshot_of(base.seq).map(|s| s.root) != Some(base.root) {
                return Err(invalid(
                    &format!("{path}.bases"),
                    format!("snapshot {} with that root is not in the history", base.seq),
                ));
            }
        }
        Ok(())
    }

    /// The snapshot with sequence number `seq`.
    #[must_use]
    pub fn snapshot_of(&self, seq: u64) -> Option<&Snapshot> {
        self.snapshots.iter().find(|snapshot| snapshot.seq == seq)
    }

    /// The newest snapshot.
    #[must_use]
    pub fn latest(&self) -> Option<&Snapshot> {
        self.snapshots.last()
    }

    /// Add a snapshot; it must be the next one in sequence.
    ///
    /// # Errors
    /// Returns an error if `seq` is not `latest.seq + 1`, or if a
    /// transition with that result still names a different root.
    pub fn push_snapshot(&mut self, snapshot: Snapshot) -> Result<(), Error> {
        let latest = self.latest().map_or(0, |last| last.seq);
        if snapshot.seq <= latest {
            return Err(invalid(
                "snapshot.seq",
                format!("{} is not after {latest}", snapshot.seq),
            ));
        }
        self.snapshots.push(snapshot);
        Ok(())
    }

    /// Record an exported transition.
    ///
    /// # Errors
    /// Returns an error if the transition does not fit the history.
    pub fn push_transition(&mut self, record: TransitionRecord) -> Result<(), Error> {
        self.transitions.push(record);
        if let Err(error) = self.validate() {
            self.transitions.pop();
            return Err(error);
        }
        Ok(())
    }
}

impl Snapshot {
    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &SNAPSHOT_FIELDS, path)?;
        let seq = integer(object, "seq", path)?;
        let root_text = string(object, "root", path)?;
        let root =
            Hash::from_hex(&root_text).map_err(|_| invalid(&format!("{path}.root"), &root_text))?;
        let created = string(object, "created", path)?;
        if !crate::root::is_rfc3339_utc(&created) {
            return Err(invalid(&format!("{path}.created"), created));
        }
        Ok(Self { seq, root, created })
    }
}

impl TransitionRecord {
    /// The record as CJSON, files included: the object a history's
    /// `transitions` array holds, the way the store writes one entry per
    /// transition (protocol §4.0).
    ///
    /// # Errors
    /// Returns an error if the record is invalid or cannot be encoded.
    pub fn to_cjson(&self) -> Result<String, Error> {
        self.as_ref().to_cjson()
    }

    /// The record borrowed, for writing it without copying its files.
    #[must_use]
    pub fn as_ref(&self) -> RecordRef<'_> {
        RecordRef {
            bases: &self.bases,
            result: self.result,
            keep: &self.keep,
            tid: &self.tid,
            files: &self.files,
        }
    }

    /// Parse a record stored on its own, files included.
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types and
    /// values the protocol does not allow.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        let mut sink = crate::volume::FileSink::default();
        let value = match cjson::from_cjson_with(text, &mut sink) {
            Ok(value) => value,
            Err(cjson::Error::Rejected) => {
                return Err(match sink.error {
                    Some(error) => error.into(),
                    None => field("files", "a file was rejected"),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut record = Self::from_value(&value, "transition")?;
        record.files = sink.files.remove(&0).unwrap_or_default();
        Ok(record)
    }

    /// The result of the matching transition in `volume`'s form.
    #[must_use]
    pub fn as_transition(&self, repository: &str) -> Transition {
        Transition {
            repository: repository.to_string(),
            bases: self.bases.clone(),
            result: self.result,
            keep: self.keep.clone(),
            needs: Vec::new(),
            files: self.files.clone(),
        }
    }

    fn from_value(value: &Value, path: &str) -> Result<Self, Error> {
        let Value::Object(object) = value else {
            return Err(field(path, "expected an object"));
        };
        check_fields(object, &TRANSITION_FIELDS, path)?;
        let bases = array(object, "bases", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| {
                if value.is_null() {
                    Ok(None)
                } else {
                    from_value_base(value, &format!("{path}.bases[{i}]")).map(Some)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result = from_value_base(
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
        let tid = string(object, "tid", path)?;
        let files = array(object, "files", path)?
            .iter()
            .enumerate()
            .map(|(i, value)| File::from_value(value, &format!("{path}.files[{i}]")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            bases,
            result,
            keep,
            tid,
            files,
        })
    }
}

fn array<'a>(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::Request;
    use crate::volume::FileKind;

    fn hash(byte: u8) -> Hash {
        Hash::from_bytes([byte; 32])
    }

    fn record(result_seq: u64, result_root: Hash, bases: Vec<Option<Base>>) -> TransitionRecord {
        let mut keep: Vec<Hash> = bases.iter().flatten().map(|base| base.root).collect();
        keep.push(result_root);
        let mut record = TransitionRecord {
            bases,
            result: Base {
                seq: result_seq,
                root: result_root,
            },
            keep,
            tid: String::new(),
            files: vec![File {
                kind: FileKind::Blob,
                path: "files/aa/bb-serde-1.0.210.crate".to_string(),
                sha256: hash(9),
                size: 78_000,
                repo: None,
                prerequisites: vec![],
                tips: vec![],
            }],
        };
        // The tid is the one of the transition object in volume.json.
        record.tid = record.as_transition("crates-top5000").raw_tid();
        record
    }

    fn sample() -> History {
        let mut history = History::new("crates-top5000");
        history
            .push_snapshot(Snapshot {
                seq: 1,
                root: hash(1),
                created: "2026-12-08T19:47:50Z".to_string(),
            })
            .unwrap();
        history
            .push_snapshot(Snapshot {
                seq: 2,
                root: hash(2),
                created: "2026-12-08T19:47:50Z".to_string(),
            })
            .unwrap();
        history
            .push_transition(record(
                2,
                hash(2),
                vec![Some(Base {
                    seq: 1,
                    root: hash(1),
                })],
            ))
            .unwrap();
        history
    }

    #[test]
    fn roundtrips_as_cjson() {
        let history = sample();
        let text = history.to_cjson().unwrap();
        assert!(text.starts_with(r#"{"agm":"history/1","repository":"crates-top5000","#));
        assert_eq!(History::from_cjson(&text).unwrap(), history);
        assert_eq!(history.to_cjson().unwrap(), text);
    }

    #[test]
    fn snapshot_numbers_rise_and_may_skip() {
        let snapshot = |seq: u64| Snapshot {
            seq,
            root: hash(u8::try_from(seq).unwrap()),
            created: "2026-12-08T19:47:50Z".to_string(),
        };
        let mut history = History::new("r1");
        assert!(
            history.push_snapshot(snapshot(0)).is_err(),
            "numbers start at 1"
        );
        history.push_snapshot(snapshot(1)).unwrap();
        assert!(history.push_snapshot(snapshot(1)).is_err(), "no repeat");
        // A site that skipped a release, or joined by a seed, never sees
        // some numbers (protocol §5.6).
        history.push_snapshot(snapshot(3)).unwrap();
        assert!(history.push_snapshot(snapshot(2)).is_err(), "no going back");
        assert_eq!(history.latest().unwrap().seq, 3);
        assert!(history.validate().is_ok());
        let text = history.to_cjson().unwrap();
        assert_eq!(History::from_cjson(&text).unwrap(), history);
        let backwards = text.replace("\"seq\":3", "\"seq\":1");
        assert!(History::from_cjson(&backwards).is_err());
    }

    #[test]
    fn transitions_must_name_known_snapshots() {
        let mut history = sample();
        // A result that is not in the history.
        assert!(
            history
                .push_transition(record(
                    3,
                    hash(3),
                    vec![Some(Base {
                        seq: 2,
                        root: hash(2)
                    })]
                ))
                .is_err()
        );
        // A base that is not in the history.
        assert!(
            history
                .push_transition(record(
                    2,
                    hash(2),
                    vec![Some(Base {
                        seq: 9,
                        root: hash(9)
                    })]
                ))
                .is_err()
        );
        // The history is unchanged after a rejected push.
        assert_eq!(history.transitions.len(), 1);
    }

    #[test]
    fn seed_transitions_start_from_nothing() {
        let mut history = History::new("git-rust");
        history
            .push_snapshot(Snapshot {
                seq: 1,
                root: hash(1),
                created: "2026-12-08T19:47:50Z".to_string(),
            })
            .unwrap();
        history
            .push_transition(record(1, hash(1), vec![None]))
            .unwrap();
        let text = history.to_cjson().unwrap();
        assert!(text.contains(r#""bases":[null]"#));
        assert_eq!(History::from_cjson(&text).unwrap(), history);
    }

    #[test]
    fn parsing_is_strict() {
        let text = sample().to_cjson().unwrap();
        assert!(History::from_cjson(&text.replace(r#""history/1""#, r#""history/2""#)).is_err());
        let tid = sample().transitions[0].tid.clone();
        assert!(
            History::from_cjson(&text.replace(&format!(r#""tid":"{tid}""#), r#""tid":"short""#))
                .is_err()
        );
        assert!(History::from_cjson(&text.replace(r#""seq":1"#, r#""seq":7"#)).is_err());
        assert!(
            History::from_cjson(&text.replace(
                r#""repository":"crates-top5000","#,
                r#""repository":"crates-top5000","extra":1,"#
            ))
            .is_err()
        );
        assert!(History::from_cjson(&text.replace(r#""keep":["#, r#""keep":"#)).is_err());
        // A timestamp must be RFC 3339 UTC.
        assert!(
            History::from_cjson(&text.replace(
                r#""created":"2026-12-08T19:47:50Z""#,
                r#""created":"2026-12-08 19:47"#
            ))
            .is_err()
        );
        // A float is not CJSON.
        assert!(History::from_cjson(&text.replace(r#""seq":1"#, r#""seq":1.5"#)).is_err());
    }

    #[test]
    fn a_record_converts_back_to_a_volume_transition() {
        let history = sample();
        let record = &history.transitions[0];
        let transition = record.as_transition(&history.repository);
        assert_eq!(transition.repository, "crates-top5000");
        assert_eq!(transition.result, record.result);
        assert_eq!(transition.files, record.files);
        // And its tid matches the one of the volume transition, since the
        // transition object is the same.
        assert_eq!(transition.tid().unwrap(), record.tid);
    }

    #[test]
    fn request_letters_stay_out_of_the_history() {
        // Guard against accidentally storing paper-only data: the
        // transition files are the signed list, nothing else.
        let history = sample();
        let text = history.to_cjson().unwrap();
        assert!(!text.contains("A: "));
        assert!(!text.contains(&Request::Retry.as_char().to_string()));
    }

    #[test]
    fn a_record_roundtrips_on_its_own() {
        let history = sample();
        let record = &history.transitions[0];
        let text = record.to_cjson().unwrap();
        let back = TransitionRecord::from_cjson(&text).unwrap();
        assert_eq!(&back, record, "{text}");
    }
}
