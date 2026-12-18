//! The trust documents a volume carries (protocol §9.2, §9.3), as written:
//! the policy's clauses and a trust statement. `agm-sign` checks what they
//! mean; they live here so that `volume.json` holds them as types, in
//! their declared order, and never as a JSON tree (decision 43, R75).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::cjson;

/// One clause of a policy: `signers` distinct signers, from `group` if
/// given, each with a valid signature for every algorithm in `algorithms`
/// (protocol §9.2). Its fields come in that order: `group`, `signers`,
/// `algorithms`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clause {
    /// The group the signers must belong to; any trusted signer when absent.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub group: Option<String>,
    /// How many distinct signers, at least 1.
    pub signers: u32,
    /// The algorithms each of them must have signed with.
    pub algorithms: BTreeSet<u8>,
}

/// One `accept` entry of a policy: every clause must hold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accept {
    /// The clauses.
    pub all: Vec<Clause>,
}

/// A policy inside a statement: its `accept`, without `agm`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyBody {
    /// The `accept` entries.
    pub accept: Vec<Accept>,
}

/// A trust statement as a volume's `trust` list holds it (protocol §9.3):
/// `epoch`, `action`, `cert`, `groups`, `policy`, `sigs`, the fields its
/// action does not use left out. `agm_sign::Statement` checks it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatementDoc {
    /// The trust epoch it moves to.
    #[serde(deserialize_with = "cjson::int53")]
    pub epoch: u64,
    /// `add`, `revoke`, `set-groups` or `set-policy`.
    pub action: String,
    /// The certificate, as base64 of its binary form, for `add` and
    /// `revoke`.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub cert: Option<String>,
    /// The groups by name, for `set-groups`: a map.
    #[serde(
        default,
        deserialize_with = "some_unique_map",
        skip_serializing_if = "Option::is_none"
    )]
    pub groups: Option<BTreeMap<String, Vec<String>>>,
    /// The policy, for `set-policy`.
    #[serde(
        default,
        deserialize_with = "cjson::some",
        skip_serializing_if = "Option::is_none"
    )]
    pub policy: Option<PolicyBody>,
    /// The signatures over the statement's body, as base64.
    pub sigs: String,
}

/// An optional map field: present, a map whose keys are unique.
fn some_unique_map<'de, D, V>(deserializer: D) -> Result<Option<BTreeMap<String, V>>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    cjson::unique_map(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A statement in the order of protocol §9.3, a policy's clause in the
    /// order of §9.2.
    #[test]
    fn a_statement_is_written_in_its_declared_order() {
        let statement = StatementDoc {
            epoch: 4,
            action: "set-policy".to_string(),
            cert: None,
            groups: None,
            policy: Some(PolicyBody {
                accept: vec![Accept {
                    all: vec![Clause {
                        group: Some("build".to_string()),
                        signers: 1,
                        algorithms: BTreeSet::from([30]),
                    }],
                }],
            }),
            sigs: "AA==".to_string(),
        };
        let text = cjson::to_string(&statement).unwrap();
        assert_eq!(
            text,
            r#"{"epoch":4,"action":"set-policy","policy":{"accept":[{"all":[{"group":"build","signers":1,"algorithms":[30]}]}]},"sigs":"AA=="}"#
        );
        assert_eq!(
            cjson::from_reader::<_, StatementDoc>(text.as_bytes()).unwrap(),
            statement
        );
        assert!(
            cjson::from_reader::<_, StatementDoc>(
                text.replace("\"sigs\"", "\"extra\":1,\"sigs\"").as_bytes()
            )
            .is_err()
        );
    }
}
