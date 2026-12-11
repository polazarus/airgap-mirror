//! The verification policy: signer groups and quorum clauses (protocol
//! §9.2).
//!
//! [`Groups`] is `trust/groups.json`: named groups of signer fingerprints.
//! [`Policy`] is `trust/policy.json`: a list of `accept` entries, each a
//! list of clauses. A clause `{ group?, signers, algorithms }` holds when
//! at least `signers` distinct trusted signers, from `group` if it names
//! one, each have a valid signature for every algorithm in `algorithms`.
//! An entry holds when all of its clauses do, and a volume is accepted when
//! any entry holds. A signer counts once per clause, so it satisfies two
//! clauses only if it belongs to both groups.
//!
//! Both documents are written by an operator, so they are read as strict
//! JSON (unknown fields are errors) and written back as CJSON.

use std::collections::{BTreeMap, BTreeSet};

use agm_core::cjson;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{Error, FINGERPRINT_LEN};

/// The format tag of [`Groups`].
pub const GROUPS_FORMAT: &str = "trust-groups/1";

/// The format tag of [`Policy`].
pub const POLICY_FORMAT: &str = "trust-policy/1";

/// The signing algorithms a policy may require (RFC 9580 §9.1, RFC 9980):
/// 30, `ML-DSA-65+Ed25519`, and 32, `SLH-DSA-SHAKE-128s`.
pub const POLICY_ALGORITHMS: [u8; 2] = [30, 32];

/// The longest group name, in bytes.
const MAX_GROUP_NAME: usize = 64;

/// Named groups of signers: `trust/groups.json` (protocol §9.2).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Groups {
    /// The fingerprints of each group, by name.
    pub groups: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupsWire {
    agm: String,
    groups: BTreeMap<String, Vec<String>>,
}

impl Groups {
    /// Parse `trust/groups.json`.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] for an unknown field, another format, a
    /// group name that is not lowercase letters, digits and hyphens, or a
    /// member that is not a v6 fingerprint.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        let wire: GroupsWire =
            serde_json::from_str(text).map_err(|error| Error::Trust(format!("groups: {error}")))?;
        if wire.agm != GROUPS_FORMAT {
            return Err(Error::Trust(format!(
                "groups: the format {:?} is not {GROUPS_FORMAT:?}",
                wire.agm
            )));
        }
        let mut groups = BTreeMap::new();
        for (name, members) in wire.groups {
            check_group_name(&name)?;
            let mut set = BTreeSet::new();
            for member in members {
                if !is_fingerprint(&member) {
                    return Err(Error::Trust(format!(
                        "groups.{name}: {member:?} is not a v6 fingerprint"
                    )));
                }
                set.insert(member);
            }
            groups.insert(name, set);
        }
        Ok(Self { groups })
    }

    /// The canonical form of the document.
    ///
    /// # Errors
    /// Returns [`Error::Cjson`] if the value cannot be encoded.
    pub fn to_cjson(&self) -> Result<String, Error> {
        let mut groups = Map::new();
        for (name, members) in &self.groups {
            groups.insert(
                name.clone(),
                Value::Array(members.iter().cloned().map(Value::String).collect()),
            );
        }
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(GROUPS_FORMAT.to_string()));
        object.insert("groups".to_string(), Value::Object(groups));
        Ok(cjson::to_cjson(&Value::Object(object))?)
    }

    /// Whether `fingerprint` belongs to `group`.
    #[must_use]
    pub fn contains(&self, group: &str, fingerprint: &str) -> bool {
        self.groups
            .get(group)
            .is_some_and(|members| members.contains(fingerprint))
    }
}

/// One clause: `signers` distinct signers, from `group` if given, each with
/// a valid signature for every algorithm in `algorithms`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clause {
    /// The group the signers must belong to; any trusted signer when absent.
    #[serde(default)]
    pub group: Option<String>,
    /// How many distinct signers, at least 1.
    pub signers: u32,
    /// The algorithms each of them must have signed with.
    pub algorithms: BTreeSet<u8>,
}

/// One `accept` entry: every clause must hold.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accept {
    /// The clauses.
    pub all: Vec<Clause>,
}

/// The verification policy: `trust/policy.json` (protocol §9.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// The entries; a volume is accepted when any of them holds.
    pub accept: Vec<Accept>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyWire {
    agm: String,
    accept: Vec<Accept>,
}

impl Default for Policy {
    /// One signer with algorithm 30: the policy of a site that never set
    /// one.
    fn default() -> Self {
        Self {
            accept: vec![Accept {
                all: vec![Clause {
                    group: None,
                    signers: 1,
                    algorithms: BTreeSet::from([30]),
                }],
            }],
        }
    }
}

impl Policy {
    /// Parse `trust/policy.json`.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] for an unknown field, another format, or a
    /// policy that [`Policy::validate`] refuses.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        let wire: PolicyWire =
            serde_json::from_str(text).map_err(|error| Error::Trust(format!("policy: {error}")))?;
        if wire.agm != POLICY_FORMAT {
            return Err(Error::Trust(format!(
                "policy: the format {:?} is not {POLICY_FORMAT:?}",
                wire.agm
            )));
        }
        let policy = Self {
            accept: wire.accept,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Check that every entry can be met and asks for something.
    ///
    /// # Errors
    /// Returns [`Error::Trust`] for an empty `accept` or `all`, a clause
    /// with no signers or no algorithms, an algorithm other than
    /// [`POLICY_ALGORITHMS`], or an invalid group name.
    pub fn validate(&self) -> Result<(), Error> {
        if self.accept.is_empty() {
            return Err(Error::Trust("policy: accept is empty".to_string()));
        }
        for (i, entry) in self.accept.iter().enumerate() {
            if entry.all.is_empty() {
                return Err(Error::Trust(format!("policy: accept[{i}].all is empty")));
            }
            for (j, clause) in entry.all.iter().enumerate() {
                let at = format!("policy: accept[{i}].all[{j}]");
                if clause.signers == 0 {
                    return Err(Error::Trust(format!("{at}: signers must be at least 1")));
                }
                if clause.algorithms.is_empty() {
                    return Err(Error::Trust(format!("{at}: algorithms is empty")));
                }
                if let Some(other) = clause
                    .algorithms
                    .iter()
                    .find(|algorithm| !POLICY_ALGORITHMS.contains(algorithm))
                {
                    return Err(Error::Trust(format!(
                        "{at}: algorithm {other} is not one of 30, 32"
                    )));
                }
                if let Some(group) = &clause.group {
                    check_group_name(group)?;
                }
            }
        }
        Ok(())
    }

    /// The canonical form of the document.
    ///
    /// # Errors
    /// Returns [`Error::Cjson`] if the value cannot be encoded.
    pub fn to_cjson(&self) -> Result<String, Error> {
        Ok(cjson::to_cjson(&self.to_value())?)
    }

    /// The policy as a JSON value, `agm` included.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let accept = self
            .accept
            .iter()
            .map(|entry| {
                let all = entry
                    .all
                    .iter()
                    .map(|clause| {
                        let mut object = Map::new();
                        if let Some(group) = &clause.group {
                            object.insert("group".to_string(), Value::String(group.clone()));
                        }
                        object.insert("signers".to_string(), Value::from(clause.signers));
                        object.insert(
                            "algorithms".to_string(),
                            Value::Array(
                                clause.algorithms.iter().map(|&a| Value::from(a)).collect(),
                            ),
                        );
                        Value::Object(object)
                    })
                    .collect();
                let mut object = Map::new();
                object.insert("all".to_string(), Value::Array(all));
                Value::Object(object)
            })
            .collect();
        let mut object = Map::new();
        object.insert("agm".to_string(), Value::String(POLICY_FORMAT.to_string()));
        object.insert("accept".to_string(), Value::Array(accept));
        Value::Object(object)
    }

    /// The signers that satisfy the first entry that holds, sorted, or
    /// `None` when no entry holds.
    ///
    /// `signed` maps each eligible signer (trusted, not revoked, within the
    /// age bound) to the algorithms its valid signatures reported.
    #[must_use]
    pub fn satisfied_by(
        &self,
        groups: &Groups,
        signed: &BTreeMap<String, BTreeSet<u8>>,
    ) -> Option<Vec<String>> {
        'entries: for entry in &self.accept {
            let mut counted = BTreeSet::new();
            for clause in &entry.all {
                let eligible: Vec<&String> = signed
                    .iter()
                    .filter(|(fingerprint, algorithms)| {
                        clause
                            .group
                            .as_ref()
                            .is_none_or(|group| groups.contains(group, fingerprint))
                            && clause.algorithms.is_subset(algorithms)
                    })
                    .map(|(fingerprint, _)| fingerprint)
                    .collect();
                if eligible.len() < clause.signers as usize {
                    continue 'entries;
                }
                counted.extend(eligible.into_iter().cloned());
            }
            return Some(counted.into_iter().collect());
        }
        None
    }
}

/// Refuse a group name that is not 1 to 64 lowercase letters, digits and
/// hyphens.
fn check_group_name(name: &str) -> Result<(), Error> {
    let valid = !name.is_empty()
        && name.len() <= MAX_GROUP_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(Error::Trust(format!("{name:?} is not a group name")))
    }
}

/// Whether `text` is a v6 fingerprint: 64 lowercase hex characters.
fn is_fingerprint(text: &str) -> bool {
    text.len() == FINGERPRINT_LEN
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(byte: char) -> String {
        byte.to_string().repeat(64)
    }

    fn signed(entries: &[(&str, &[u8])]) -> BTreeMap<String, BTreeSet<u8>> {
        entries
            .iter()
            .map(|(fingerprint, algorithms)| {
                (
                    (*fingerprint).to_string(),
                    algorithms.iter().copied().collect(),
                )
            })
            .collect()
    }

    fn groups() -> Groups {
        Groups::from_json(&format!(
            r#"{{ "agm": "trust-groups/1",
                 "groups": {{ "build": ["{a}", "{b}"], "security": ["{c}"] }} }}"#,
            a = fp('a'),
            b = fp('b'),
            c = fp('c'),
        ))
        .unwrap()
    }

    #[test]
    fn the_protocol_example_parses_and_round_trips() {
        let text = r#"{
            "agm": "trust-policy/1",
            "accept": [
              { "all": [ { "group": "build", "signers": 1, "algorithms": [30] },
                         { "group": "security", "signers": 1, "algorithms": [30] } ] }
            ]
          }"#;
        let policy = Policy::from_json(text).unwrap();
        let canonical = policy.to_cjson().unwrap();
        assert_eq!(
            canonical,
            r#"{"accept":[{"all":[{"algorithms":[30],"group":"build","signers":1},{"algorithms":[30],"group":"security","signers":1}]}],"agm":"trust-policy/1"}"#
        );
        assert_eq!(Policy::from_json(&canonical).unwrap(), policy);
        let groups = groups();
        assert_eq!(
            Groups::from_json(&groups.to_cjson().unwrap()).unwrap(),
            groups
        );
    }

    #[test]
    fn the_default_is_one_signer_with_algorithm_30() {
        let policy = Policy::default();
        let groups = Groups::default();
        let a = fp('a');
        assert_eq!(
            policy.satisfied_by(&groups, &signed(&[(&a, &[30])])),
            Some(vec![a.clone()])
        );
        assert_eq!(policy.satisfied_by(&groups, &signed(&[(&a, &[27])])), None);
        assert_eq!(policy.satisfied_by(&groups, &signed(&[])), None);
    }

    #[test]
    fn clauses_count_distinct_signers_of_their_group() {
        let policy = Policy::from_json(
            r#"{ "agm": "trust-policy/1", "accept": [ { "all": [
                 { "group": "build", "signers": 1, "algorithms": [30] },
                 { "group": "security", "signers": 1, "algorithms": [30] } ] } ] }"#,
        )
        .unwrap();
        let groups = groups();
        let (a, b, c) = (fp('a'), fp('b'), fp('c'));
        // Two build signers are not a security signer.
        assert_eq!(
            policy.satisfied_by(&groups, &signed(&[(&a, &[30]), (&b, &[30])])),
            None
        );
        assert_eq!(
            policy.satisfied_by(&groups, &signed(&[(&a, &[30]), (&c, &[30])])),
            Some(vec![a.clone(), c.clone()])
        );
        // A signer in both groups satisfies both clauses.
        let mut both = groups.clone();
        both.groups.get_mut("security").unwrap().insert(a.clone());
        assert_eq!(
            policy.satisfied_by(&both, &signed(&[(&a, &[30])])),
            Some(vec![a])
        );
    }

    #[test]
    fn two_person_and_hedge_rules() {
        let two = Policy::from_json(
            r#"{ "agm": "trust-policy/1", "accept": [ { "all": [
                 { "signers": 2, "algorithms": [30] } ] } ] }"#,
        )
        .unwrap();
        let hedge = Policy::from_json(
            r#"{ "agm": "trust-policy/1", "accept": [ { "all": [
                 { "signers": 1, "algorithms": [30, 32] } ] } ] }"#,
        )
        .unwrap();
        let none = Groups::default();
        let (a, b) = (fp('a'), fp('b'));
        assert_eq!(two.satisfied_by(&none, &signed(&[(&a, &[30])])), None);
        assert!(
            two.satisfied_by(&none, &signed(&[(&a, &[30]), (&b, &[30])]))
                .is_some()
        );
        assert_eq!(
            hedge.satisfied_by(&none, &signed(&[(&a, &[30]), (&b, &[32])])),
            None
        );
        assert!(
            hedge
                .satisfied_by(&none, &signed(&[(&a, &[30, 32])]))
                .is_some()
        );
    }

    #[test]
    fn any_entry_may_hold() {
        let policy = Policy::from_json(
            r#"{ "agm": "trust-policy/1", "accept": [
                 { "all": [ { "signers": 2, "algorithms": [30] } ] },
                 { "all": [ { "group": "security", "signers": 1, "algorithms": [30, 32] } ] } ] }"#,
        )
        .unwrap();
        let c = fp('c');
        assert_eq!(
            policy.satisfied_by(&groups(), &signed(&[(&c, &[30, 32])])),
            Some(vec![c])
        );
    }

    #[test]
    fn invalid_documents_are_refused() {
        for (text, needle) in [
            (r#"{"agm":"trust-policy/1","accept":[]}"#, "accept is empty"),
            (
                r#"{"agm":"trust-policy/1","accept":[{"all":[]}]}"#,
                "all is empty",
            ),
            (
                r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":0,"algorithms":[30]}]}]}"#,
                "at least 1",
            ),
            (
                r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":1,"algorithms":[]}]}]}"#,
                "algorithms is empty",
            ),
            (
                r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":1,"algorithms":[27]}]}]}"#,
                "algorithm 27",
            ),
            (
                r#"{"agm":"trust-policy/1","accept":[{"all":[{"signers":1,"algorithms":[30],"extra":1}]}]}"#,
                "unknown field",
            ),
            (r#"{"agm":"trust-policy/2","accept":[]}"#, "format"),
        ] {
            let error = Policy::from_json(text).unwrap_err().to_string();
            assert!(error.contains(needle), "{text}: {error}");
        }
        for (text, needle) in [
            (
                r#"{"agm":"trust-groups/1","groups":{"Build":[]}}"#,
                "group name",
            ),
            (
                r#"{"agm":"trust-groups/1","groups":{"b":["ABC"]}}"#,
                "fingerprint",
            ),
        ] {
            let error = Groups::from_json(text).unwrap_err().to_string();
            assert!(error.contains(needle), "{text}: {error}");
        }
    }
}
