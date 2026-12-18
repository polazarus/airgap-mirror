//! CJSON through serde (decision 43, R70): documents as serde types,
//! written by `serde_json` with [`Formatter`], which makes the bytes
//! canonical or fails, and read by `serde_json` with derived strict types,
//! [`Int53`] for integers and [`unique_map`] for maps.
//!
//! The formatter writes no whitespace and refuses what CJSON cannot hold:
//! a float, a negative integer, an integer of 2^53 or more, a raw fragment.
//! String escapes are written here, as JCS specifies, whatever
//! `serde_json` would choose. The order of an object's fields is the order
//! its type declares them, which is the order its format lists them
//! (protocol §1, decision 43); a map, whose keys are data, is a
//! `BTreeMap<String, _>`, so its keys come in byte order. The golden tests
//! pin each format's bytes, so a field moved by a refactor fails one.

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, Serializer};
use serde_json::ser::CharEscape;

use super::{Error, MAX_INT};

/// Write `value` as CJSON into `writer`.
///
/// # Errors
/// Returns [`Error::Serialize`] when `value` holds what CJSON cannot (a
/// float, a negative or too large integer), or the writer fails.
pub fn to_writer<W: io::Write, T: Serialize + ?Sized>(writer: W, value: &T) -> Result<(), Error> {
    let mut serializer = serde_json::Serializer::with_formatter(writer, Formatter::new());
    value
        .serialize(&mut serializer)
        .map_err(|error| Error::Serialize(error.to_string()))
}

/// `value` as CJSON bytes.
///
/// # Errors
/// As [`to_writer`].
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    to_writer(&mut out, value)?;
    Ok(out)
}

/// `value` as CJSON text.
///
/// # Errors
/// As [`to_writer`].
pub fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    // The formatter writes only UTF-8: strings are `str`, escapes ASCII.
    String::from_utf8(to_vec(value)?).map_err(|error| Error::Serialize(error.to_string()))
}

/// The `serde_json` formatter of CJSON (protocol §1): `serde_json`'s
/// compact output, with CJSON's numbers and JCS's escapes.
#[derive(Debug, Default)]
pub struct Formatter;

impl Formatter {
    /// A formatter.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// The error a formatter returns: `serde_json` wraps it.
fn refused(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

impl serde_json::ser::Formatter for Formatter {
    fn write_i8<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i8) -> io::Result<()> {
        self.write_i64(writer, i64::from(value))
    }

    fn write_i16<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i16) -> io::Result<()> {
        self.write_i64(writer, i64::from(value))
    }

    fn write_i32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i32) -> io::Result<()> {
        self.write_i64(writer, i64::from(value))
    }

    fn write_i64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i64) -> io::Result<()> {
        let value = u64::try_from(value)
            .map_err(|_| refused(format!("CJSON integers are non-negative, found {value}")))?;
        self.write_u64(writer, value)
    }

    fn write_i128<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: i128) -> io::Result<()> {
        let value = u64::try_from(value)
            .map_err(|_| refused(format!("CJSON integers are in [0, 2^53), found {value}")))?;
        self.write_u64(writer, value)
    }

    fn write_u8<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u8) -> io::Result<()> {
        self.write_u64(writer, u64::from(value))
    }

    fn write_u16<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u16) -> io::Result<()> {
        self.write_u64(writer, u64::from(value))
    }

    fn write_u32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u32) -> io::Result<()> {
        self.write_u64(writer, u64::from(value))
    }

    fn write_u64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u64) -> io::Result<()> {
        if value > MAX_INT {
            return Err(refused(format!(
                "CJSON integers are below 2^53, found {value}"
            )));
        }
        writer.write_all(value.to_string().as_bytes())
    }

    fn write_u128<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: u128) -> io::Result<()> {
        let value = u64::try_from(value)
            .map_err(|_| refused(format!("CJSON integers are below 2^53, found {value}")))?;
        self.write_u64(writer, value)
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, _: &mut W, _: f32) -> io::Result<()> {
        Err(refused("CJSON has no floating-point numbers".to_string()))
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, _: &mut W, _: f64) -> io::Result<()> {
        Err(refused("CJSON has no floating-point numbers".to_string()))
    }

    fn write_number_str<W: ?Sized + io::Write>(&mut self, _: &mut W, _: &str) -> io::Result<()> {
        Err(refused("CJSON writes no number from text".to_string()))
    }

    fn write_raw_fragment<W: ?Sized + io::Write>(&mut self, _: &mut W, _: &str) -> io::Result<()> {
        Err(refused("CJSON writes no raw JSON".to_string()))
    }

    /// The escapes of JCS (RFC 8785 §3.2.2.2): the short forms where JSON
    /// has one, `\u00xx` in lower case for the other control characters.
    fn write_char_escape<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        escape: CharEscape,
    ) -> io::Result<()> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let text: &[u8] = match escape {
            CharEscape::Quote => b"\\\"",
            CharEscape::ReverseSolidus => b"\\\\",
            // JCS does not escape `/`; `serde_json` never asks to.
            CharEscape::Solidus => b"/",
            CharEscape::Backspace => b"\\b",
            CharEscape::FormFeed => b"\\f",
            CharEscape::LineFeed => b"\\n",
            CharEscape::CarriageReturn => b"\\r",
            CharEscape::Tab => b"\\t",
            CharEscape::AsciiControl(byte) => {
                return writer.write_all(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 0xf)],
                ]);
            }
        };
        writer.write_all(text)
    }
}

/// An integer CJSON can hold: in `[0, 2^53)` (protocol §1). Read, it
/// refuses a larger one; written, it cannot be one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Int53(u64);

impl Int53 {
    /// The largest value, `2^53 - 1`.
    pub const MAX: Self = Self(MAX_INT);

    /// `value`, when CJSON can hold it.
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        if value > MAX_INT {
            None
        } else {
            Some(Self(value))
        }
    }

    /// The value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl From<u32> for Int53 {
    fn from(value: u32) -> Self {
        Self(u64::from(value))
    }
}

impl TryFrom<u64> for Int53 {
    type Error = Error;

    fn try_from(value: u64) -> Result<Self, Error> {
        Self::new(value).ok_or(Error::IntegerOutOfRange(value))
    }
}

impl fmt::Display for Int53 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for Int53 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

impl<'de> Deserialize<'de> for Int53 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u64::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| {
            serde::de::Error::custom(format!("CJSON integers are below 2^53, found {value}"))
        })
    }
}

/// Read a map, refusing a key that appears twice (protocol §1), which
/// `serde_json` would otherwise let the last one win: for a map field's
/// `#[serde(deserialize_with = "cjson::unique_map")]`.
///
/// # Errors
/// Returns the deserializer's error, or one naming the repeated key.
pub fn unique_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord + fmt::Debug,
    V: Deserialize<'de>,
{
    struct Unique<K, V>(std::marker::PhantomData<(K, V)>);

    impl<'de, K, V> Visitor<'de> for Unique<K, V>
    where
        K: Deserialize<'de> + Ord + fmt::Debug,
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<K, V>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object with unique keys")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = access.next_entry::<K, V>()? {
                if map.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                }
                map.insert(key, value);
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(Unique(std::marker::PhantomData))
}

/// For an optional field, `#[serde(default, deserialize_with =
/// "cjson::some")]`: present, it must hold a value, as CJSON has no
/// absent-by-`null` (protocol §1); `serde`'s own `Option` would read a
/// `null` as absent.
///
/// # Errors
/// Returns the error of `T`'s, a `null` among them.
pub fn some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// A list written from an iterator, an item at a time, so a document's
/// long list is never built (decision 43): `Seq(items.iter().map(...))`.
/// The iterator is cloned to be walked, so a document can be written more
/// than once.
#[derive(Clone)]
pub struct Seq<I>(pub I);

impl<I> Serialize for Seq<I>
where
    I: Iterator + Clone,
    I::Item: Serialize,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.clone())
    }
}

/// A document of type `T` read from `reader`, which a caller buffers and
/// bounds: neither the text nor a tree of it is ever whole, and nothing
/// may follow the document.
///
/// # Errors
/// Returns `serde_json`'s error, with its line and column.
pub fn from_reader<R: io::Read, T: serde::de::DeserializeOwned>(
    reader: R,
) -> Result<T, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::{Value, json};

    /// A small deterministic generator for the comparison below.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        /// A string of every kind of character: controls, the two JSON
        /// escapes, DEL, the BMP and the astral planes. Keys stay below
        /// U+D800, where byte order and UTF-16 order agree, since a
        /// `serde_json::Map` sorts by bytes.
        fn text(&mut self, key: bool) -> String {
            let pool: &[(u32, u32)] = if key {
                &[(0, 0x20), (0x20, 0x7f), (0x7f, 0x800), (0x800, 0xd800)]
            } else {
                &[
                    (0, 0x20),
                    (0x20, 0x7f),
                    (0x7f, 0x800),
                    (0xe000, 0x1_0000),
                    (0x1_0000, 0x11_0000),
                ]
            };
            let mut text = String::new();
            for _ in 0..self.below(6) {
                let (low, high) = pool[usize::try_from(self.below(pool.len() as u64)).unwrap()];
                let code = low + u32::try_from(self.below(u64::from(high - low))).unwrap();
                text.push(char::from_u32(code).unwrap_or('"'));
            }
            if self.below(4) == 0 {
                text.push('\\');
            }
            text
        }

        fn value(&mut self, depth: u32) -> Value {
            match self.below(if depth == 0 { 4 } else { 6 }) {
                0 => Value::Null,
                1 => Value::Bool(self.below(2) == 0),
                2 => json!(self.below(MAX_INT + 1)),
                3 => Value::String(self.text(false)),
                4 => Value::Array((0..self.below(4)).map(|_| self.value(depth - 1)).collect()),
                _ => Value::Object(
                    (0..self.below(4))
                        .map(|_| (self.text(true), self.value(depth - 1)))
                        .collect(),
                ),
            }
        }
    }

    /// The formatter writes the bytes `to_cjson` writes, on 5,000
    /// generated values (R70).
    #[test]
    fn the_formatter_writes_what_to_cjson_writes() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..5_000 {
            let value = rng.value(4);
            assert_eq!(
                to_string(&value).unwrap(),
                super::super::to_cjson(&value).unwrap(),
                "{value:?}"
            );
        }
        let every_control: String = (0..0x20_u8).map(char::from).collect();
        let value = json!({ every_control.clone(): every_control, "\u{7f}/\"\\": "\u{10ffff}" });
        assert_eq!(
            to_string(&value).unwrap(),
            super::super::to_cjson(&value).unwrap()
        );
    }

    /// What CJSON cannot hold is refused, never written otherwise.
    #[test]
    fn what_cjson_cannot_hold_is_refused() {
        assert_eq!(to_string(&json!(MAX_INT)).unwrap(), "9007199254740991");
        assert_eq!(to_string(&7_i64).unwrap(), "7");
        for refused in [
            to_string(&(MAX_INT + 1)),
            to_string(&-1_i32),
            to_string(&1.5_f64),
            to_string(&json!({"a": 1.0})),
            to_string(&u128::MAX),
        ] {
            assert!(matches!(refused, Err(Error::Serialize(_))), "{refused:?}");
        }
    }

    #[derive(serde::Serialize)]
    struct Declared {
        agm: &'static str,
        repository: &'static str,
        files: Vec<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<&'static str>,
    }

    /// Fields come in the order their type declares them, which is the
    /// order the format lists them, not sorted; an absent optional field
    /// leaves the others in order; a map's keys come in byte order, which
    /// is not UTF-16 order: U+E000 before U+10000 (protocol §1, decision
    /// 43).
    #[test]
    fn fields_in_declared_order_and_map_keys_in_byte_order() {
        let declared = Declared {
            agm: "x/1",
            repository: "crates",
            files: vec![1, 2],
            note: None,
        };
        assert_eq!(
            to_string(&declared).unwrap(),
            r#"{"agm":"x/1","repository":"crates","files":[1,2]}"#
        );
        let mut map = BTreeMap::new();
        map.insert("\u{10000}", 2);
        map.insert("\u{e000}", 1);
        map.insert("\u{1}", 0);
        assert_eq!(
            to_string(&map).unwrap(),
            "{\"\\u0001\":0,\"\u{e000}\":1,\"\u{10000}\":2}"
        );
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Doc {
        #[allow(dead_code, reason = "read only to be checked")]
        size: Int53,
        #[serde(default, deserialize_with = "unique_map")]
        names: BTreeMap<String, Int53>,
    }

    /// Reading: what derived strict types refuse, and what `Int53` and
    /// `unique_map` add (protocol §1).
    #[test]
    fn strict_reading_refuses_what_protocol_1_refuses() {
        let read = |text: &str| serde_json::from_str::<Doc>(text).map_err(|e| e.to_string());
        let doc = read(r#"{"names":{"a":1},"size":9007199254740991}"#).unwrap();
        assert_eq!(doc.names["a"], Int53::from(1_u32));
        for (text, says) in [
            (r#"{"size":9007199254740992}"#, "below 2^53"),
            (r#"{"size":1.0}"#, "invalid type"),
            (r#"{"size":-1}"#, "invalid value"),
            (r#"{"size":1,"size":2}"#, "duplicate field"),
            (r#"{"size":1,"other":2}"#, "unknown field"),
            (r#"{"size":1,"names":{"a":1,"a":2}}"#, "duplicate key \"a\""),
            (r#"{"names":{}}"#, "missing field"),
        ] {
            let error = read(text).unwrap_err();
            assert!(error.contains(says), "{text}: {error}");
        }
        // Depth: a derived type nests only as deep as it is declared. A
        // free-form `Value` stops one level before `from_cjson` does
        // (127 against 128); skipping is not recursive, so it has no limit
        // to need, and a strict type skips nothing.
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        let depth = super::super::MAX_DEPTH;
        assert!(super::super::from_cjson(&deep(depth)).is_ok());
        assert!(serde_json::from_str::<Value>(&deep(depth - 1)).is_ok());
        assert!(serde_json::from_str::<Value>(&deep(depth)).is_err());
        assert!(serde_json::from_str::<serde::de::IgnoredAny>(&deep(10 * depth)).is_ok());
        assert_eq!(Int53::new(MAX_INT + 1), None);
        assert_eq!(Int53::try_from(MAX_INT).unwrap(), Int53::MAX);
    }
}
