//! Canonical JSON (CJSON), protocol §1.
//!
//! CJSON is the subset of RFC 8785 (JCS) that `agm` uses wherever bytes
//! are hashed:
//!
//! - UTF-8;
//! - object keys sorted by their UTF-16 code units;
//! - no insignificant whitespace;
//! - no floating-point numbers: integers only, in `[0, 2^53)`;
//! - strings escaped as JCS specifies.
//!
//! [`to_cjson`] serialises a [`serde_json::Value`] in that form, and
//! [`from_cjson`] parses strictly: unknown top-level shapes are not a
//! concern here, but floats, negative or too large integers and duplicate
//! object keys are rejected, as protocol §1 requires of every JSON
//! document.

use std::fmt;

/// The largest integer a CJSON document may contain: `2^53 - 1`.
pub const MAX_INT: u64 = (1 << 53) - 1;

/// A CJSON error.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A number that is not an integer.
    Float,
    /// A negative integer (CJSON has none).
    NegativeInteger(i64),
    /// An integer that does not fit in `[0, 2^53)`.
    IntegerOutOfRange(u64),
    /// The same key appears twice in one object (protocol §1 rejects it).
    DuplicateKey(String),
    /// The text is not valid JSON.
    Syntax {
        /// Byte offset of the problem.
        at: usize,
        /// What went wrong.
        message: &'static str,
    },
    /// The document nests deeper than [`MAX_DEPTH`].
    TooDeep,
}

/// The deepest nesting [`from_cjson`] accepts.
pub const MAX_DEPTH: usize = 128;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Float => write!(f, "CJSON has no floating-point numbers"),
            Error::NegativeInteger(value) => {
                write!(f, "CJSON integers are non-negative, found {value}")
            }
            Error::IntegerOutOfRange(value) => {
                write!(f, "CJSON integer {value} is not below 2^53")
            }
            Error::DuplicateKey(key) => write!(f, "duplicate object key {key:?}"),
            Error::Syntax { at, message } => write!(f, "invalid JSON at byte {at}: {message}"),
            Error::TooDeep => write!(f, "JSON nests deeper than {MAX_DEPTH} levels"),
        }
    }
}

impl std::error::Error for Error {}

/// Serialise `value` as CJSON (protocol §1).
///
/// # Errors
/// Returns an error for floats, negative integers and integers that are
/// not below `2^53`.
pub fn to_cjson(value: &serde_json::Value) -> Result<String, Error> {
    let mut out = String::new();
    write_value(value, &mut out)?;
    Ok(out)
}

/// Serialise `value` as CJSON bytes.
///
/// # Errors
/// See [`to_cjson`].
pub fn to_cjson_vec(value: &serde_json::Value) -> Result<Vec<u8>, Error> {
    to_cjson(value).map(String::into_bytes)
}

/// Parse a JSON text strictly (protocol §1).
///
/// Rejects duplicate object keys, floating-point numbers, negative
/// integers and integers of `2^53` or more, as well as anything that is
/// not JSON (trailing content, raw control characters, lone surrogates,
/// nesting deeper than [`MAX_DEPTH`]).
///
/// # Errors
/// Returns an error for malformed JSON or for any of the rejected forms.
pub fn from_cjson(text: &str) -> Result<serde_json::Value, Error> {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        text,
        at: 0,
    };
    parser.skip_whitespace();
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.at != parser.bytes.len() {
        return Err(parser.syntax("trailing content"));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn syntax(&self, message: &'static str) -> Error {
        Error::Syntax {
            at: self.at,
            message,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.at += 1;
        Some(byte)
    }

    fn expect(&mut self, byte: u8) -> Result<(), Error> {
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(self.syntax("unexpected character"))
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<serde_json::Value, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        match self.peek() {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => Ok(serde_json::Value::String(self.string()?)),
            Some(b't') => self.literal("true", serde_json::Value::Bool(true)),
            Some(b'f') => self.literal("false", serde_json::Value::Bool(false)),
            Some(b'n') => self.literal("null", serde_json::Value::Null),
            Some(b'-') => Err(Error::NegativeInteger(self.negative_integer()?)),
            Some(b'0'..=b'9') => self.number(),
            Some(_) => Err(self.syntax("expected a value")),
            None => Err(self.syntax("unexpected end of input")),
        }
    }

    fn literal(
        &mut self,
        text: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, Error> {
        if self.bytes[self.at..].starts_with(text.as_bytes()) {
            self.at += text.len();
            Ok(value)
        } else {
            Err(self.syntax("unknown literal"))
        }
    }

    /// Parse a negative integer far enough to report it precisely.
    fn negative_integer(&mut self) -> Result<i64, Error> {
        let start = self.at;
        self.bump();
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.text[start..self.at]
            .parse()
            .map_err(|_| self.syntax("malformed number"))
    }

    fn number(&mut self) -> Result<serde_json::Value, Error> {
        let start = self.at;
        if self.peek() == Some(b'0') {
            self.at += 1;
            if matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.syntax("leading zero"));
            }
        } else {
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
        }
        // A fraction or an exponent makes it a float, which CJSON forbids.
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            return Err(Error::Float);
        }
        let digits = &self.text[start..self.at];
        let value: u64 = digits
            .parse()
            .map_err(|_| Error::IntegerOutOfRange(u64::MAX))?;
        if value > MAX_INT {
            return Err(Error::IntegerOutOfRange(value));
        }
        Ok(serde_json::Value::Number(value.into()))
    }

    fn string(&mut self) -> Result<String, Error> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let Some(byte) = self.bump() else {
                return Err(self.syntax("unterminated string"));
            };
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let escape = self
                        .bump()
                        .ok_or_else(|| self.syntax("unterminated escape"))?;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(self.unicode_escape()?),
                        _ => return Err(self.syntax("unknown escape")),
                    }
                }
                0x00..=0x1f => return Err(self.syntax("raw control character in string")),
                byte if byte < 0x80 => out.push(char::from(byte)),
                _ => {
                    // The input is a `&str`, so this is a UTF-8 boundary.
                    let start = self.at - 1;
                    let rest = &self.text[start..];
                    let c = rest
                        .chars()
                        .next()
                        .ok_or_else(|| self.syntax("invalid UTF-8"))?;
                    self.at = start + c.len_utf8();
                    out.push(c);
                }
            }
        }
    }

    /// Parse the hex digits of a `\u` escape, combining surrogate pairs.
    fn unicode_escape(&mut self) -> Result<char, Error> {
        let first = self.hex4()?;
        let code = if (0xd800..0xdc00).contains(&first) {
            // A high surrogate must be followed by a low one.
            if !self.bytes[self.at..].starts_with(b"\\u") {
                return Err(self.syntax("lone surrogate"));
            }
            self.at += 2;
            let second = self.hex4()?;
            if !(0xdc00..0xe000).contains(&second) {
                return Err(self.syntax("lone surrogate"));
            }
            0x1_0000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00)
        } else if (0xdc00..0xe000).contains(&first) {
            return Err(self.syntax("lone surrogate"));
        } else {
            u32::from(first)
        };
        char::from_u32(code).ok_or_else(|| self.syntax("invalid code point"))
    }

    fn hex4(&mut self) -> Result<u16, Error> {
        let mut value = 0u16;
        for _ in 0..4 {
            let byte = self.bump().ok_or_else(|| self.syntax("short escape"))?;
            let digit = match byte {
                b'0'..=b'9' => u16::from(byte - b'0'),
                b'a'..=b'f' => u16::from(byte - b'a' + 10),
                b'A'..=b'F' => u16::from(byte - b'A' + 10),
                _ => return Err(self.syntax("bad hex digit")),
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn array(&mut self, depth: usize) -> Result<serde_json::Value, Error> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(serde_json::Value::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value(depth + 1)?);
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => {}
                Some(b']') => return Ok(serde_json::Value::Array(items)),
                _ => return Err(self.syntax("expected ',' or ']'")),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<serde_json::Value, Error> {
        self.expect(b'{')?;
        let mut object = serde_json::Map::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(serde_json::Value::Object(object));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.syntax("expected a string key"));
            }
            let key = self.string()?;
            if object.contains_key(&key) {
                return Err(Error::DuplicateKey(key));
            }
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.value(depth + 1)?;
            object.insert(key, value);
            self.skip_whitespace();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => return Ok(serde_json::Value::Object(object)),
                _ => return Err(self.syntax("expected ',' or '}'")),
            }
        }
    }
}

fn write_value(value: &serde_json::Value, out: &mut String) -> Result<(), Error> {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(true) => out.push_str("true"),
        serde_json::Value::Bool(false) => out.push_str("false"),
        serde_json::Value::Number(number) => write_number(number, out)?,
        serde_json::Value::String(text) => write_string(text, out),
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, out)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            // JCS sorts keys by their UTF-16 code units, which is plain
            // byte order for the ASCII keys used here (protocol §1).
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| cmp_utf16(a, b));
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(&map[*key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_number(number: &serde_json::Number, out: &mut String) -> Result<(), Error> {
    if let Some(value) = number.as_u64() {
        if value > MAX_INT {
            return Err(Error::IntegerOutOfRange(value));
        }
        out.push_str(&value.to_string());
    } else if let Some(value) = number.as_i64() {
        return Err(Error::NegativeInteger(value));
    } else {
        return Err(Error::Float);
    }
    Ok(())
}

/// Write a string with the JCS escapes (RFC 8785 §3.2.2.2).
fn write_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Other control characters are escaped; everything else,
            // including non-ASCII, is written as UTF-8.
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                // Writing to a `String` cannot fail.
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Compare two strings by their UTF-16 code units, as JCS requires.
fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn no_insignificant_whitespace() {
        let value = json!({"b": [1, 2, {"c": true}], "a": null});
        assert_eq!(
            to_cjson(&value).unwrap(),
            r#"{"a":null,"b":[1,2,{"c":true}]}"#
        );
    }

    #[test]
    fn object_keys_are_sorted() {
        let value = json!({"z": 1, "a": 2, "m": 3, "A": 4, "_": 5, "0": 6});
        assert_eq!(
            to_cjson(&value).unwrap(),
            r#"{"0":6,"A":4,"_":5,"a":2,"m":3,"z":1}"#
        );
    }

    #[test]
    fn keys_sort_by_utf16_code_units() {
        // U+1F600 is D83D DE00 in UTF-16, U+E000 is E000, so the emoji
        // sorts first, although its UTF-8 bytes are larger.
        let value = json!({"\u{e000}": 1, "\u{1f600}": 2});
        let text = to_cjson(&value).unwrap();
        assert_eq!(text, "{\"\u{1f600}\":2,\"\u{e000}\":1}");
        assert!(text.find('\u{1f600}') < text.find('\u{e000}'));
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
        assert_eq!(to_cjson(&first).unwrap(), to_cjson(&second).unwrap());
    }

    #[test]
    fn strings_are_escaped_as_jcs() {
        let value =
            json!({"s": "quote \" backslash \\ nl \n tab \t cr \r bs \u{8} ff \u{c} null \u{0}"});
        assert_eq!(
            to_cjson(&value).unwrap(),
            r#"{"s":"quote \" backslash \\ nl \n tab \t cr \r bs \b ff \f null \u0000"}"#
        );
    }

    #[test]
    fn non_ascii_is_written_as_utf8_and_del_is_not_escaped() {
        let value = json!({"s": "café ☕ \u{7f}"});
        let text = to_cjson(&value).unwrap();
        assert_eq!(text, "{\"s\":\"café ☕ \u{7f}\"}");
        assert!(text.contains("café ☕"));
        assert!(!text.contains("\\u007f"));
    }

    #[test]
    fn integers_within_range_are_accepted() {
        for value in [0u64, 1, 42, MAX_INT] {
            let text = to_cjson(&json!(value)).unwrap();
            assert_eq!(text, value.to_string());
        }
    }

    #[test]
    fn integers_out_of_range_are_rejected() {
        let too_large = json!(MAX_INT + 1);
        assert!(matches!(
            to_cjson(&too_large),
            Err(Error::IntegerOutOfRange(_))
        ));
        let negative = json!(-1);
        assert!(matches!(
            to_cjson(&negative),
            Err(Error::NegativeInteger(-1))
        ));
        let float = json!(1.5);
        assert!(matches!(to_cjson(&float), Err(Error::Float)));
    }

    #[test]
    fn parse_roundtrips_canonical_text() {
        let value = json!({
            "agm": "snapshot-root/1",
            "created": "2026-12-08T19:47:50Z",
            "entries": [1, 2, 3],
            "nested": {"a": null, "b": true, "c": "text"}
        });
        let text = to_cjson(&value).unwrap();
        let parsed = from_cjson(&text).unwrap();
        assert_eq!(parsed, value);
        assert_eq!(to_cjson(&parsed).unwrap(), text);
    }

    #[test]
    fn parse_rejects_duplicate_keys() {
        let err = from_cjson(r#"{"a":1,"a":2}"#).unwrap_err();
        assert!(matches!(err, Error::DuplicateKey(key) if key == "a"));
        // Also nested.
        let err = from_cjson(r#"{"outer":{"x":1,"x":1}}"#).unwrap_err();
        assert!(matches!(err, Error::DuplicateKey(_)));
    }

    #[test]
    fn parse_rejects_floats_and_bad_integers() {
        assert!(matches!(from_cjson("1.5"), Err(Error::Float)));
        assert!(matches!(from_cjson("-3"), Err(Error::NegativeInteger(-3))));
        let too_large = (MAX_INT + 1).to_string();
        assert!(matches!(
            from_cjson(&too_large),
            Err(Error::IntegerOutOfRange(_))
        ));
        assert!(from_cjson("{} trailing").is_err());
        assert!(from_cjson("").is_err());
    }

    #[test]
    fn parsing_accepts_whitespace_and_reformats_canonically() {
        let parsed = from_cjson(" { \"b\" : 2 , \"a\" : [ 1 ] } ").unwrap();
        assert_eq!(to_cjson(&parsed).unwrap(), r#"{"a":[1],"b":2}"#);
    }

    #[test]
    fn parse_understands_escapes_and_surrogate_pairs() {
        let value = from_cjson(r#""a\"b\\c\/d\n\u00e9\ud83d\ude00""#).unwrap();
        assert_eq!(
            value,
            serde_json::Value::String("a\"b\\c/d\né😀".to_string())
        );
        assert!(matches!(
            from_cjson(r#""\ud83d""#),
            Err(Error::Syntax { .. })
        ));
        assert!(matches!(
            from_cjson(r#""\udc00""#),
            Err(Error::Syntax { .. })
        ));
        assert!(matches!(from_cjson(r#""\u12""#), Err(Error::Syntax { .. })));
        assert!(matches!(from_cjson(r#""\q""#), Err(Error::Syntax { .. })));
        assert!(matches!(
            from_cjson("\"a\u{1}b\""),
            Err(Error::Syntax { .. })
        ));
    }

    #[test]
    fn escaped_strings_roundtrip_through_canonical_form() {
        let original = "tab\t nl\n quote\" backslash\\ null\u{0} emoji😀";
        let json = serde_json::Value::String(original.to_string());
        let text = to_cjson(&json).unwrap();
        assert_eq!(from_cjson(&text).unwrap(), json);
        assert_eq!(to_cjson(&from_cjson(&text).unwrap()).unwrap(), text);
    }

    #[test]
    fn parse_rejects_bad_literals_and_leading_zeros() {
        for bad in [
            "tru", "nul", "True", "01", "1e3", "[1,]", "{\"a\"}", "{\"a\":}", "-",
        ] {
            assert!(from_cjson(bad).is_err(), "accepted {bad:?}");
        }
        assert!(from_cjson("0").is_ok());
        assert!(from_cjson("-0").is_err());
    }

    #[test]
    fn parse_enforces_the_depth_limit() {
        let deep = format!("{}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(from_cjson(&deep).is_ok());
        let too_deep = format!(
            "{}1{}",
            "[".repeat(MAX_DEPTH + 1),
            "]".repeat(MAX_DEPTH + 1)
        );
        assert!(matches!(from_cjson(&too_deep), Err(Error::TooDeep)));
    }

    #[test]
    fn hash_of_cjson_is_stable() {
        // The reason CJSON exists: the same value hashes identically.
        let first = serde_json::json!({"b": 2, "a": [1, {"d": null, "c": true}]});
        let second = serde_json::json!({"a": [1, {"c": true, "d": null}], "b": 2});
        let first = crate::store::Hash::of(&to_cjson_vec(&first).unwrap());
        let second = crate::store::Hash::of(&to_cjson_vec(&second).unwrap());
        assert_eq!(first, second);
    }
}
