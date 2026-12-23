//! The values a reading of Python gives: what an expression may be, by
//! the rules of `docs/refs/pypi.md` §2. A value may be several (both
//! branches of a condition), or not known, with why.

/// The most alternatives one value keeps.
const MAX_ALTERNATIVES: usize = 64;
/// The most elements a list, or entries a dict, keeps.
const MAX_ITEMS: usize = 4096;
/// The longest string built.
const MAX_STRING: usize = 1024 * 1024;

/// What an expression may be.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Str(String),
    Int(i64),
    /// `None`, `True` or `False`.
    Const(Const),
    /// A list, tuple or set.
    List(Vec<Value>),
    /// A dict's entries; a key set twice is both.
    Dict(Vec<(Value, Value)>),
    /// Any of these.
    Any(Vec<Value>),
    /// A path below the sdist's top directory, `""` the top itself.
    Path(String),
    /// An open file of the sdist, by its path.
    File(String),
    /// A module of the sdist, by its index.
    Module(usize),
    /// A function of the sdist, by its scope.
    Func(usize),
    /// A name from outside the sdist, dotted: `os.path.join`.
    Ext(String),
    /// A method of a value, not yet called.
    Method(Box<Value>, String),
    /// What a known backend's own `get_requires_for_build_wheel` returns.
    Backend(String),
    /// Not known, and why.
    Unknown(String),
}

/// Python's constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Const {
    None,
    True,
    False,
}

impl Value {
    /// Not known, and why.
    pub(crate) fn unknown(why: impl Into<String>) -> Self {
        Value::Unknown(why.into())
    }

    /// The alternatives of a value: itself, or those of an `Any`.
    pub(crate) fn alternatives(&self) -> &[Value] {
        match self {
            Value::Any(values) => values,
            other => std::slice::from_ref(other),
        }
    }

    /// Whether the value is surely false: `None`, `False`, `""`, `0`, an
    /// empty list or dict.
    pub(crate) fn is_falsy(&self) -> bool {
        match self {
            Value::Const(Const::None | Const::False) => true,
            Value::Str(text) => text.is_empty(),
            Value::Int(number) => *number == 0,
            Value::List(items) => items.is_empty(),
            Value::Dict(entries) => entries.is_empty(),
            _ => false,
        }
    }
}

/// Any of `values`: flattened, each once, a single one itself; past 64
/// alternatives, not known.
pub(crate) fn any(values: impl IntoIterator<Item = Value>) -> Value {
    let mut found: Vec<Value> = Vec::new();
    for value in values {
        let parts = match value {
            Value::Any(parts) => parts,
            other => vec![other],
        };
        for part in parts {
            if !found.contains(&part) {
                found.push(part);
            }
        }
        if found.len() > MAX_ALTERNATIVES {
            return Value::unknown("too many alternatives");
        }
    }
    if found.len() == 1 {
        found.remove(0)
    } else {
        Value::Any(found)
    }
}

/// `f` of each alternative of `value`.
pub(crate) fn map1(value: &Value, mut f: impl FnMut(&Value) -> Value) -> Value {
    match value {
        Value::Any(values) => any(values.iter().map(&mut f).collect::<Vec<_>>()),
        other => f(other),
    }
}

/// `f` of each pair of alternatives of `left` and `right`.
pub(crate) fn map2(
    left: &Value,
    right: &Value,
    mut f: impl FnMut(&Value, &Value) -> Value,
) -> Value {
    let (lefts, rights) = (left.alternatives(), right.alternatives());
    if lefts.len() * rights.len() > MAX_ALTERNATIVES {
        return Value::unknown("too many alternatives");
    }
    let mut out = Vec::new();
    for left in lefts {
        for right in rights {
            out.push(f(left, right));
        }
    }
    any(out)
}

/// A list of at most 4,096 items.
pub(crate) fn list(items: Vec<Value>) -> Value {
    if items.len() > MAX_ITEMS {
        Value::unknown("a list too long")
    } else {
        Value::List(items)
    }
}

/// A string of at most 1 MiB.
pub(crate) fn string(text: String) -> Value {
    if text.len() > MAX_STRING {
        Value::unknown("a string too long")
    } else {
        Value::Str(text)
    }
}

/// What iterating over a value gives, as a list of its elements: a
/// list's items, a dict's keys, a string's characters; for a value that
/// is not known, that value.
pub(crate) fn elements(value: &Value, lines: &dyn Fn(&str) -> Value) -> Value {
    map1(value, |value| match value {
        Value::List(_) => value.clone(),
        Value::Dict(entries) => list(entries.iter().map(|(key, _)| key.clone()).collect()),
        Value::Str(text) => list(text.chars().map(|c| Value::Str(c.to_string())).collect()),
        Value::File(path) => lines(path),
        // What is not known, or a backend's hook, stays an item.
        Value::Unknown(_) | Value::Backend(_) => list(vec![value.clone()]),
        other => list(vec![Value::unknown(format!(
            "iterating over {}",
            describe(other)
        ))]),
    })
}

/// A short description of a value, for a note.
pub(crate) fn describe(value: &Value) -> String {
    match value {
        Value::Str(_) => "a string".to_string(),
        Value::Int(_) => "a number".to_string(),
        Value::Const(_) => "a constant".to_string(),
        Value::List(_) => "a list".to_string(),
        Value::Dict(_) => "a dict".to_string(),
        Value::Any(_) => "alternatives".to_string(),
        Value::Path(path) => format!("the path `{path}`"),
        Value::File(path) => format!("the file `{path}`"),
        Value::Module(_) => "a module".to_string(),
        Value::Func(_) => "a function".to_string(),
        Value::Ext(name) => format!("`{name}`"),
        Value::Method(_, name) => format!("the method `{name}`"),
        Value::Backend(name) => format!("{name}'s hook"),
        Value::Unknown(why) => why.clone(),
    }
}

/// Join a path below the top directory and a relative one: `None` when
/// the result leaves the sdist, or the second is absolute.
pub(crate) fn join_path(base: &str, more: &str) -> Option<String> {
    if more.starts_with('/') || more.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in more.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// The directory of a path below the top directory.
pub(crate) fn parent(path: &str) -> String {
    path.rsplit_once('/')
        .map_or_else(String::new, |(directory, _)| directory.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternatives_flatten_and_paths_stay_inside() {
        let a = Value::Str("a".into());
        let b = Value::Str("b".into());
        assert_eq!(
            any([a.clone(), any([a.clone(), b.clone()])]),
            Value::Any(vec![a.clone(), b.clone()])
        );
        assert_eq!(any([a.clone()]), a);
        let both = any([a.clone(), b.clone()]);
        let joined = map2(&both, &both, |l, r| match (l, r) {
            (Value::Str(l), Value::Str(r)) => Value::Str(format!("{l}{r}")),
            _ => Value::unknown("?"),
        });
        assert_eq!(joined.alternatives().len(), 4);
        assert_eq!(
            join_path("", "requirements/base.txt").as_deref(),
            Some("requirements/base.txt")
        );
        assert_eq!(join_path("a/b", "../c").as_deref(), Some("a/c"));
        assert_eq!(join_path("", "../x"), None);
        assert_eq!(join_path("", "/etc/x"), None);
        assert_eq!(parent("a/b/c.py"), "a/b");
        assert_eq!(parent("setup.py"), "");
    }
}
