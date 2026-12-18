//! Canonical JSON (CJSON), protocol §1.
//!
//! CJSON is the form of every JSON document of the protocol:
//!
//! - UTF-8;
//! - an object's fields in the order its format declares, a map's keys
//!   sorted by their UTF-8 bytes (decision 43);
//! - no insignificant whitespace;
//! - no floating-point numbers: integers only, in `[0, 2^53)`;
//! - strings escaped as JCS (RFC 8785) specifies.
//!
//! Documents are serde types: [`to_writer`] writes one through
//! [`Formatter`], its fields in declaration order, and [`from_reader`]
//! reads one strictly, with [`Int53`], [`unique_map`], [`some`] and
//! [`nullable`] for what `serde_json` alone accepts. A long list is
//! written from an iterator ([`Seq`]) and read as a stream, so it never
//! exists as a tree (check C5). Upstream JSON is not CJSON: each source
//! crate reads it with `serde_json` into its own types.

mod typed;
pub use typed::{
    Formatter, Int53, Seq, from_reader, int53, nullable, some, to_string, to_vec, to_writer,
    unique_map,
};

use std::fmt;

/// The largest integer a CJSON document may contain: `2^53 - 1`.
pub const MAX_INT: u64 = (1 << 53) - 1;

/// A CJSON error.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// An integer that does not fit in `[0, 2^53)`.
    IntegerOutOfRange(u64),
    /// A serde type could not be written as CJSON ([`to_writer`]): a
    /// float, a negative or too large integer, keys out of order, or the
    /// writer failed.
    Serialize(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::IntegerOutOfRange(value) => {
                write!(f, "CJSON integer {value} is not below 2^53")
            }
            Error::Serialize(what) => write!(f, "not written as CJSON: {what}"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn no_insignificant_whitespace() {
        let value = json!({"b": [1, 2, {"c": true}], "a": null});
        assert_eq!(
            to_string(&value).unwrap(),
            r#"{"a":null,"b":[1,2,{"c":true}]}"#
        );
    }

    #[test]
    fn object_keys_are_sorted() {
        let value = json!({"z": 1, "a": 2, "m": 3, "A": 4, "_": 5, "0": 6});
        assert_eq!(
            to_string(&value).unwrap(),
            r#"{"0":6,"A":4,"_":5,"a":2,"m":3,"z":1}"#
        );
    }

    #[test]
    fn map_keys_sort_by_utf8_bytes() {
        // U+1F600 is F0 9F 98 80 in UTF-8, U+FF61 is EF BD A1: the
        // halfwidth stop sorts first, although its UTF-16 code unit is
        // larger (protocol §1 sorts a map's keys by their UTF-8 bytes).
        let value = json!({"\u{1f600}": 2, "\u{ff61}": 1});
        let text = to_string(&value).unwrap();
        assert_eq!(text, "{\"\u{ff61}\":1,\"\u{1f600}\":2}");
    }

    #[test]
    fn map_order_does_not_matter() {
        let mut first = serde_json::Map::new();
        first.insert("b".to_string(), json!(2));
        first.insert("a".to_string(), json!(1));
        let mut second = serde_json::Map::new();
        second.insert("a".to_string(), json!(1));
        second.insert("b".to_string(), json!(2));
        let first = serde_json::Value::Object(first);
        let second = serde_json::Value::Object(second);
        assert_eq!(to_string(&first).unwrap(), to_string(&second).unwrap());
    }

    #[test]
    fn strings_are_escaped_as_jcs() {
        let value =
            json!({"s": "quote \" backslash \\ nl \n tab \t cr \r bs \u{8} ff \u{c} null \u{0}"});
        assert_eq!(
            to_string(&value).unwrap(),
            r#"{"s":"quote \" backslash \\ nl \n tab \t cr \r bs \b ff \f null \u0000"}"#
        );
    }

    #[test]
    fn non_ascii_is_written_as_utf8_and_del_is_not_escaped() {
        let value = json!({"s": "café ☕ \u{7f}"});
        let text = to_string(&value).unwrap();
        assert_eq!(text, "{\"s\":\"café ☕ \u{7f}\"}");
        assert!(text.contains("café ☕"));
        assert!(!text.contains("\\u007f"));
    }

    #[test]
    fn integers_within_range_are_accepted() {
        for value in [0u64, 1, 42, MAX_INT] {
            let text = to_string(&json!(value)).unwrap();
            assert_eq!(text, value.to_string());
        }
    }

    #[test]
    fn integers_out_of_range_are_rejected() {
        // The writer refuses them (protocol §1); the typed writer's own
        // test names each refusal.
        for value in [json!(MAX_INT + 1), json!(-1), json!(1.5)] {
            assert!(
                matches!(to_string(&value), Err(Error::Serialize(_))),
                "{value}"
            );
        }
    }

    /// What `from_reader` reads a string as.
    fn read(text: &str) -> Result<String, serde_json::Error> {
        from_reader(text.as_bytes())
    }

    #[test]
    fn reading_understands_escapes_and_surrogate_pairs() {
        assert_eq!(
            read(r#""a\"b\\c\/d\n\u00e9\ud83d\ude00""#).unwrap(),
            "a\"b\\c/d\né😀"
        );
        for refused in [
            r#""\ud83d""#,
            r#""\udc00""#,
            r#""\u12""#,
            r#""\q""#,
            "\"a\u{1}b\"",
            r#""a" "b""#,
        ] {
            assert!(read(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn escaped_strings_roundtrip_through_canonical_form() {
        let original = "tab\t nl\n quote\" backslash\\ null\u{0} emoji😀";
        let text = to_string(original).unwrap();
        assert_eq!(read(&text).unwrap(), original);
        assert_eq!(to_string(&read(&text).unwrap()).unwrap(), text);
    }

    #[test]
    fn hash_of_cjson_is_stable() {
        // The reason CJSON exists: the same value hashes identically.
        let first = serde_json::json!({"b": 2, "a": [1, {"d": null, "c": true}]});
        let second = serde_json::json!({"a": [1, {"c": true, "d": null}], "b": 2});
        let first = crate::store::Hash::of(&to_vec(&first).unwrap());
        let second = crate::store::Hash::of(&to_vec(&second).unwrap());
        assert_eq!(first, second);
    }
}
