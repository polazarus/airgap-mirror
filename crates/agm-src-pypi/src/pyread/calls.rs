//! Calls read, never run: the sdist's functions, Python's own that build
//! strings, lists, dicts and paths or open files, the methods of those,
//! and a known backend's `get_requires_for_build_wheel`. Any other call
//! is not known, and says which.

use super::eval::{Args, Eval, merge_into, text};
use super::value::{Const, Value, any, elements, join_path, list, map1, map2, parent, string};

/// The build backends whose own hook the table of `sdist.rs` gives.
const KNOWN_BACKENDS: [&str; 3] = [
    "setuptools.build_meta",
    "setuptools.build_meta.__legacy__",
    "pbr.build",
];

impl Eval<'_, '_> {
    /// A call of a value, for an alternative.
    pub(crate) fn call(&mut self, func: &Value, args: &Args) -> Value {
        match func {
            Value::Func(scope) => self.call_function(*scope, args),
            Value::Ext(name) => self.call_ext(name, args),
            Value::Method(receiver, method) => self.method(receiver, method, args),
            Value::Unknown(_) => func.clone(),
            other => Value::unknown(format!("calling {}", super::value::describe(other))),
        }
    }

    /// A call of a name from outside the sdist.
    fn call_ext(&mut self, name: &str, args: &Args) -> Value {
        let first = args.positional.first();
        match name {
            "builtins.open" | "io.open" | "codecs.open" => match args.get(0, "file") {
                Some(path) => {
                    let path = as_path(path);
                    map1(&path, |path| match path {
                        Value::Path(path) => self.open(path),
                        other => other.clone(),
                    })
                }
                None => Value::unknown("`open` of nothing"),
            },
            "builtins.dict" => dict_of(args),
            "builtins.list" | "builtins.tuple" | "builtins.set" | "builtins.frozenset"
            | "builtins.sorted" | "builtins.reversed" => match first {
                Some(value) => elements(value, &|path| self.lines(path)),
                None => list(Vec::new()),
            },
            "builtins.filter" => match args.positional.get(1) {
                Some(value) => elements(value, &|path| self.lines(path)),
                None => Value::unknown("`filter` of nothing"),
            },
            "builtins.map" => self.map_call(args),
            "builtins.str" => first.map_or_else(
                || Value::Str(String::new()),
                |value| {
                    map1(value, |value| {
                        text(value).map_or_else(
                            || Value::unknown("`str` of a value not known"),
                            Value::Str,
                        )
                    })
                },
            ),
            "builtins.print" => Value::Const(Const::None),
            "os.path.join"
            | "pathlib.Path"
            | "pathlib.PurePath"
            | "pathlib.PosixPath"
            | "pathlib.PurePosixPath" => join_all(&args.positional),
            "os.path.dirname" => first.map_or_else(
                || Value::unknown("`dirname` of nothing"),
                |value| {
                    map1(&as_path(value), |path| match path {
                        Value::Path(path) => Value::Path(parent(path)),
                        other => other.clone(),
                    })
                },
            ),
            "os.path.abspath" | "os.path.realpath" | "os.path.normpath" | "os.path.expanduser"
            | "os.fspath" => first.map_or_else(|| Value::unknown("a path of nothing"), as_path),
            "os.path.basename" => first.map_or_else(
                || Value::unknown("`basename` of nothing"),
                |value| {
                    map1(&as_path(value), |path| match path {
                        Value::Path(path) => {
                            Value::Str(path.rsplit('/').next().unwrap_or_default().to_string())
                        }
                        other => other.clone(),
                    })
                },
            ),
            "os.getcwd" | "pathlib.Path.cwd" => Value::Path(String::new()),
            // `os.getenv(name) or default` reads as its default.
            "os.getenv" | "os.environ.get" => args
                .get(1, "default")
                .cloned()
                .unwrap_or(Value::Const(Const::None)),
            _ => backend_hook(name),
        }
    }

    /// `map(f, items)`: `f` of each item.
    fn map_call(&mut self, args: &Args) -> Value {
        let (Some(func), Some(items)) = (args.positional.first(), args.positional.get(1)) else {
            return Value::unknown("`map` of nothing");
        };
        let items = elements(items, &|path| self.lines(path));
        map1(&items, |items| match items {
            Value::List(items) => {
                let mapped = items
                    .iter()
                    .map(|item| {
                        let one = Args {
                            positional: vec![item.clone()],
                            keywords: Vec::new(),
                        };
                        match func {
                            // `map(str.strip, lines)`.
                            Value::Ext(name) if name.starts_with("builtins.str.") => {
                                self.method(item, &name["builtins.str.".len()..], &Args::default())
                            }
                            other => map1(other, |func| self.call(func, &one)),
                        }
                    })
                    .collect();
                list(mapped)
            }
            other => other.clone(),
        })
    }

    /// A method of a value, for an alternative.
    fn method(&mut self, receiver: &Value, method: &str, args: &Args) -> Value {
        match receiver {
            Value::Str(text) => string_method(text, method, args),
            Value::Dict(entries) => dict_method(entries, method, args),
            Value::List(_) => match method {
                "copy" => receiver.clone(),
                "append" | "extend" | "insert" | "add" | "update" | "sort" | "remove" => {
                    Value::Const(Const::None)
                }
                _ => Value::unknown(format!("the list method `{method}`")),
            },
            Value::File(path) => match method {
                "read" => self.text(path).map_or_else(
                    || Value::unknown("a file not read"),
                    |text| Value::Str(text.to_string()),
                ),
                "readlines" | "__iter__" => self.lines(path),
                "__enter__" => receiver.clone(),
                _ => Value::unknown(format!("the file method `{method}`")),
            },
            Value::Path(path) => self.path_method(path, method, args),
            Value::Unknown(_) => receiver.clone(),
            other => Value::unknown(format!(
                "the method `{method}` of {}",
                super::value::describe(other)
            )),
        }
    }

    fn path_method(&mut self, path: &str, method: &str, args: &Args) -> Value {
        match method {
            "read_text" => match self.open(path) {
                Value::File(path) => self.text(&path).map_or_else(
                    || Value::unknown("a file not read"),
                    |text| Value::Str(text.to_string()),
                ),
                other => other,
            },
            "open" => self.open(path),
            "joinpath" => {
                let mut parts = vec![Value::Path(path.to_string())];
                parts.extend(args.positional.iter().cloned());
                join_all(&parts)
            }
            "resolve" | "absolute" | "expanduser" => Value::Path(path.to_string()),
            "as_posix" | "__str__" => Value::Str(path.to_string()),
            "with_name" => match args.positional.first() {
                Some(Value::Str(name)) => join_path(&parent(path), name)
                    .map_or_else(|| Value::unknown("a path outside the sdist"), Value::Path),
                _ => Value::unknown("`with_name` of a value not known"),
            },
            _ => Value::unknown(format!("the path method `{method}`")),
        }
    }
}

/// A value as a path below the top directory: a string is one relative
/// to it, where builds run.
fn as_path(value: &Value) -> Value {
    map1(value, |value| match value {
        Value::Path(_) | Value::Unknown(_) => value.clone(),
        Value::Str(text) => join_path("", text).map_or_else(
            || Value::unknown(format!("the path `{text}`, outside the sdist")),
            Value::Path,
        ),
        other => Value::unknown(format!("a path of {}", super::value::describe(other))),
    })
}

/// Paths joined, as `os.path.join` and `Path(...)` do.
fn join_all(parts: &[Value]) -> Value {
    let mut out = Value::Path(String::new());
    for part in parts {
        let part = map1(part, |part| match part {
            Value::Str(text) => Value::Str(text.clone()),
            Value::Path(path) => Value::Str(path.clone()),
            other => other.clone(),
        });
        out = map2(&out, &part, |base, more| match (base, more) {
            (Value::Path(base), Value::Str(more)) => join_path(base, more)
                .map_or_else(|| Value::unknown("a path outside the sdist"), Value::Path),
            (Value::Unknown(_), _) => base.clone(),
            (_, Value::Unknown(_)) => more.clone(),
            _ => Value::unknown("a path of values not known"),
        });
    }
    out
}

/// `dict(...)`: a dict or pairs, then keywords.
pub(crate) fn dict_of(args: &Args) -> Value {
    let mut entries = Vec::new();
    if let Some(first) = args.positional.first() {
        for alternative in first.alternatives() {
            match alternative {
                Value::Dict(more) => entries.extend(more.iter().cloned()),
                Value::List(pairs) => {
                    for pair in pairs {
                        if let Value::List(pair) = pair
                            && let [key, value] = pair.as_slice()
                        {
                            entries.push((key.clone(), value.clone()));
                        }
                    }
                }
                other => {
                    entries.push((Value::unknown("`dict` of a value not known"), other.clone()));
                }
            }
        }
    }
    for (name, value) in &args.keywords {
        match name {
            Some(name) => entries.push((Value::Str(name.clone()), value.clone())),
            None => merge_into(&mut entries, value),
        }
    }
    Value::Dict(entries)
}

fn dict_method(entries: &[(Value, Value)], method: &str, args: &Args) -> Value {
    match method {
        "get" | "setdefault" | "pop" => {
            let Some(key) = args.positional.first() else {
                return Value::unknown("`get` of nothing");
            };
            let mut found: Vec<Value> = entries
                .iter()
                .filter(|(found, _)| found == key || matches!(key, Value::Unknown(_)))
                .map(|(_, value)| value.clone())
                .collect();
            found.push(
                args.positional
                    .get(1)
                    .cloned()
                    .unwrap_or(Value::Const(Const::None)),
            );
            any(found)
        }
        "items" => list(
            entries
                .iter()
                .map(|(key, value)| list(vec![key.clone(), value.clone()]))
                .collect(),
        ),
        "keys" => list(entries.iter().map(|(key, _)| key.clone()).collect()),
        "values" => list(entries.iter().map(|(_, value)| value.clone()).collect()),
        "copy" => Value::Dict(entries.to_vec()),
        "update" => Value::Const(Const::None),
        _ => Value::unknown(format!("the dict method `{method}`")),
    }
}

fn string_method(text: &str, method: &str, args: &Args) -> Value {
    let first = args.positional.first();
    let chars = |value: Option<&Value>| match value {
        Some(Value::Str(chars)) => Some(chars.chars().collect::<Vec<char>>()),
        _ => None,
    };
    let trim = |text: &str, chars: Option<Vec<char>>, start: bool, end: bool| -> String {
        let is_trimmed = |c: char| {
            chars
                .as_ref()
                .map_or(c.is_whitespace(), |chars| chars.contains(&c))
        };
        let mut out = text;
        if start {
            out = out.trim_start_matches(is_trimmed);
        }
        if end {
            out = out.trim_end_matches(is_trimmed);
        }
        out.to_string()
    };
    match method {
        "strip" => Value::Str(trim(text, chars(first), true, true)),
        "lstrip" => Value::Str(trim(text, chars(first), true, false)),
        "rstrip" => Value::Str(trim(text, chars(first), false, true)),
        "lower" | "casefold" => Value::Str(text.to_lowercase()),
        "upper" => Value::Str(text.to_uppercase()),
        "encode" | "decode" => Value::Str(text.to_string()),
        "removeprefix" | "removesuffix" => match first {
            Some(Value::Str(affix)) => Value::Str(if method == "removeprefix" {
                text.strip_prefix(affix.as_str())
                    .unwrap_or(text)
                    .to_string()
            } else {
                text.strip_suffix(affix.as_str())
                    .unwrap_or(text)
                    .to_string()
            }),
            _ => Value::unknown("a string method of a value not known"),
        },
        "replace" => match (first, args.positional.get(1)) {
            (Some(Value::Str(from)), Some(Value::Str(to))) if !from.is_empty() => {
                string(text.replace(from.as_str(), to))
            }
            _ => Value::unknown("`replace` of values not known"),
        },
        "split" | "rsplit" => match first {
            None | Some(Value::Const(Const::None)) => list(
                text.split_whitespace()
                    .map(|part| Value::Str(part.to_string()))
                    .collect(),
            ),
            Some(Value::Str(sep)) if !sep.is_empty() => list(
                text.split(sep.as_str())
                    .map(|part| Value::Str(part.to_string()))
                    .collect(),
            ),
            _ => Value::unknown("`split` of a value not known"),
        },
        "splitlines" => list(
            text.lines()
                .map(|line| Value::Str(line.to_string()))
                .collect(),
        ),
        "partition" => match first {
            Some(Value::Str(sep)) if !sep.is_empty() => {
                let (before, after) = text
                    .split_once(sep.as_str())
                    .map_or((text, ""), |(before, after)| (before, after));
                let found = if text.contains(sep.as_str()) {
                    sep.as_str()
                } else {
                    ""
                };
                list(vec![
                    Value::Str(before.to_string()),
                    Value::Str(found.to_string()),
                    Value::Str(after.to_string()),
                ])
            }
            _ => Value::unknown("`partition` of a value not known"),
        },
        "join" => match first {
            Some(items) => map1(items, |items| match items {
                Value::List(items) => {
                    let parts: Option<Vec<String>> = items.iter().map(text_of).collect();
                    parts.map_or_else(
                        || Value::unknown("`join` of values not known"),
                        |parts| string(parts.join(text)),
                    )
                }
                other => other.clone(),
            }),
            None => Value::unknown("`join` of nothing"),
        },
        "format" => format(text, args),
        "startswith" | "endswith" | "isdigit" | "isalpha" | "isspace" | "find" | "count"
        | "index" => Value::unknown("a test"),
        _ => Value::unknown(format!("the string method `{method}`")),
    }
}

/// A string's text, as an item to join.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::Str(text) => Some(text.clone()),
        _ => None,
    }
}

/// `"...".format(...)`: `{}`, `{0}`, `{name}`, `{{`, `}}`; a field's
/// attribute, item, conversion and spec are not read.
fn format(template: &str, args: &Args) -> Value {
    let mut out = Value::Str(String::new());
    let mut literal = String::new();
    let mut next = 0;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                literal.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                literal.push('}');
            }
            '{' => {
                let mut field = String::new();
                for c in chars.by_ref() {
                    if c == '}' {
                        break;
                    }
                    field.push(c);
                }
                let name = field.split([':', '!']).next().unwrap_or_default();
                let value = if name.is_empty() {
                    next += 1;
                    args.positional.get(next - 1).cloned()
                } else if let Ok(index) = name.parse::<usize>() {
                    args.positional.get(index).cloned()
                } else if name.contains(['.', '[']) {
                    None
                } else {
                    args.keyword(name).cloned()
                };
                let value =
                    value.unwrap_or_else(|| Value::unknown(format!("the field `{{{field}}}`")));
                let piece = map1(&value, |value| {
                    text(value).map_or_else(|| Value::unknown("a field not known"), Value::Str)
                });
                out = join_text(&out, &Value::Str(std::mem::take(&mut literal)));
                out = join_text(&out, &piece);
            }
            other => literal.push(other),
        }
    }
    join_text(&out, &Value::Str(literal))
}

/// `"..." % args`: `%s`, `%d`, `%r`, `%(name)s` and `%%`.
pub(crate) fn percent(template: &str, args: &Value) -> Value {
    let positional: Vec<Value> = match args {
        Value::List(items) => items.clone(),
        other => vec![other.clone()],
    };
    let mut out = String::new();
    let mut next = 0;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
            continue;
        }
        let value = if chars.peek() == Some(&'(') {
            chars.next();
            let key: String = chars.by_ref().take_while(|c| *c != ')').collect();
            match args {
                Value::Dict(entries) => entries
                    .iter()
                    .find(|(found, _)| *found == Value::Str(key.clone()))
                    .map(|(_, value)| value.clone()),
                _ => None,
            }
        } else {
            next += 1;
            positional.get(next - 1).cloned()
        };
        // The conversion: flags, width and precision, then its letter.
        for c in chars.by_ref() {
            if c.is_ascii_alphabetic() {
                break;
            }
        }
        match value.as_ref().and_then(text) {
            Some(text) => out.push_str(&text),
            None => return Value::unknown("a `%` of values not known"),
        }
    }
    string(out)
}

/// Two texts joined, each alternative.
fn join_text(left: &Value, right: &Value) -> Value {
    map2(left, right, |left, right| match (left, right) {
        (Value::Str(left), Value::Str(right)) => string(format!("{left}{right}")),
        (Value::Unknown(_), _) => left.clone(),
        _ => right.clone(),
    })
}

/// A known backend's `get_requires_for_build_wheel`, or a call not known.
fn backend_hook(name: &str) -> Value {
    if let Some(module) = name.strip_suffix(".get_requires_for_build_wheel")
        && KNOWN_BACKENDS.contains(&module)
    {
        return Value::Backend(module.to_string());
    }
    Value::unknown(format!(
        "a call of `{}`",
        name.strip_prefix("builtins.").unwrap_or(name)
    ))
}
