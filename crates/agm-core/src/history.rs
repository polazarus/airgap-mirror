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

use crate::cjson;
use crate::store::Hash;
use crate::volume::{Base, File, Transition};

/// The format tag of a history document.
pub const FORMAT: &str = "history/1";

/// One snapshot of a repository: `seq`, `root`, `created`, in that
/// order.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// The sequence number, starting at 1.
    #[serde(deserialize_with = "cjson::int53")]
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
    /// The record as CJSON, files included.
    ///
    /// # Errors
    /// Returns an error if it cannot be encoded.
    pub fn to_cjson(&self) -> Result<String, Error> {
        Ok(cjson::to_string(self)?)
    }
}

/// A record in the order DESIGN §3.3 declares: `tid`, `bases`, `result`,
/// `keep`, then `files`, written a file at a time.
impl serde::Serialize for RecordRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut out = serializer.serialize_struct("TransitionRecord", 5)?;
        out.serialize_field("tid", self.tid)?;
        out.serialize_field("bases", self.bases)?;
        out.serialize_field("result", &self.result)?;
        out.serialize_field("keep", self.keep)?;
        out.serialize_field("files", self.files)?;
        out.end()
    }
}

impl serde::Serialize for TransitionRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

/// A record as read, in any order of its fields.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordIn {
    tid: String,
    bases: Vec<Option<Base>>,
    result: Base,
    keep: Vec<Hash>,
    files: Vec<File>,
}

/// A history document as read.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryIn {
    agm: String,
    repository: String,
    snapshots: Vec<Snapshot>,
    transitions: Vec<RecordIn>,
}

impl From<RecordIn> for TransitionRecord {
    fn from(input: RecordIn) -> Self {
        Self {
            bases: input.bases,
            result: input.result,
            keep: input.keep,
            tid: input.tid,
            files: input.files,
        }
    }
}

/// A history in the order DESIGN §3.3 declares: `agm`, `repository`,
/// `snapshots`, then `transitions`.
impl serde::Serialize for History {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut out = serializer.serialize_struct("History", 4)?;
        out.serialize_field("agm", FORMAT)?;
        out.serialize_field("repository", &self.repository)?;
        out.serialize_field("snapshots", &self.snapshots)?;
        out.serialize_field("transitions", &self.transitions)?;
        out.end()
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

/// A value error, as the history reports it.
fn invalid(path: &str, value: impl std::fmt::Display) -> Error {
    Error::Value {
        path: path.to_string(),
        value: value.to_string(),
    }
}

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
        Ok(cjson::to_string(self)?)
    }

    /// Parse a history strictly.
    ///
    /// # Errors
    /// Returns an error for unknown or missing fields, wrong types and
    /// values the protocol does not allow.
    pub fn from_cjson(text: &str) -> Result<Self, Error> {
        // Each file is converted as it is read, never kept as a tree.
        let input: HistoryIn =
            cjson::from_reader(text.as_bytes()).map_err(|error| Error::Parse(error.to_string()))?;
        if input.agm != FORMAT {
            return Err(invalid("agm", input.agm));
        }
        let history = Self {
            repository: input.repository,
            snapshots: input.snapshots,
            transitions: input.transitions.into_iter().map(Into::into).collect(),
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
        cjson::from_reader::<_, RecordIn>(text.as_bytes())
            .map(Into::into)
            .map_err(|error| Error::Parse(error.to_string()))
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
        // The bytes, in the order DESIGN §3.3 declares: the snapshots
        // before the records, a record's `tid` first and `files` last.
        let h = |byte: &str| byte.repeat(32);
        assert_eq!(
            text,
            format!(
                concat!(
                    r#"{{"agm":"history/1","repository":"crates-top5000","snapshots":["#,
                    r#"{{"seq":1,"root":"{one}","created":"2026-12-08T19:47:50Z"}},"#,
                    r#"{{"seq":2,"root":"{two}","created":"2026-12-08T19:47:50Z"}}],"#,
                    r#""transitions":[{{"tid":"{tid}","bases":[{{"seq":1,"root":"{one}"}}],"#,
                    r#""result":{{"seq":2,"root":"{two}"}},"keep":["{one}","{two}"],"#,
                    r#""files":[{{"kind":"blob","path":"files/aa/bb-serde-1.0.210.crate","#,
                    r#""sha256":"{nine}","size":78000}}]}}]}}"#
                ),
                one = h("01"),
                two = h("02"),
                nine = h("09"),
                tid = history.transitions[0].tid,
            )
        );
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
