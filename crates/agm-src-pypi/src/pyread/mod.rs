//! Python read and never run (H19, decisions 62 and 63, DESIGN §7.3,
//! `docs/refs/pypi.md` §2): what `setup.py` passes to `setup()`, and what
//! an in-tree backend's `get_requires_for_build_wheel` returns.
//!
//! Ruff's parser gives the tree, after a check with its lexer that bounds
//! how deep it nests, as the parser itself does not; the tree is read by
//! [`scope`] and [`eval`] on a thread of its own with a large stack.
//! Modules of the sdist a file imports are read too, from the directory of
//! `setup.py` or the backend's `backend-path`; files a reading opens, or
//! modules whose names it uses, that were not kept are asked for, and the
//! caller streams the archive again for them.

mod calls;
mod eval;
mod scope;
mod value;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ruff_python_ast::token::TokenKind;
use ruff_python_ast::{ModModule, PySourceType, Stmt};
use ruff_python_parser::{Mode, lexer::lex, parse_unchecked_source};
use ruff_text_size::Ranged;

use eval::{Args, Eval, Frame, Program};
use scope::Resolve;
use value::{Const, Value, join_path, parent};

/// The deepest brackets and f-strings, as `CPython`'s own limit.
const MAX_BRACKETS: usize = 200;
/// The deepest indentation, as `CPython`'s own limit.
const MAX_INDENT: usize = 100;
/// The most operators and keywords in one logical line.
const MAX_OPERATORS: usize = 2000;
/// The keywords of `setup()` read.
const KEYWORDS: [&str; 3] = ["install_requires", "extras_require", "setup_requires"];
/// The most modules one reading reads.
const MAX_MODULES: usize = 64;
/// The deepest requirement files that name others (`-r`).
const MAX_INCLUDES: usize = 8;
/// The stack of a reading's thread: the parser's recursion bounded by the
/// limits above takes under 20 MiB unoptimized (measured 2026-12-23).
const STACK: usize = 256 * 1024 * 1024;

/// The files of an sdist, below its top directory.
#[derive(Clone, Copy)]
pub(crate) struct Tree<'f> {
    /// Those kept, by path.
    pub texts: &'f BTreeMap<String, String>,
    /// Every file's path.
    pub listed: &'f BTreeSet<String>,
}

/// What a reading could not read, and the files it would read.
#[derive(Debug, Default)]
pub(crate) struct Reading {
    pub notes: Vec<String>,
    pub wants: BTreeSet<String>,
}

/// What the calls of `setup()` pass, as requirements; `None` for a
/// keyword no call passes.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SetupPy {
    /// The calls of `setup()` read.
    pub calls: usize,
    pub install_requires: Option<Vec<String>>,
    /// Each extra's requirements, markers of `name:marker` keys added; a
    /// `:marker` key's are in `install_requires`.
    pub extras_require: Option<Vec<(String, Vec<String>)>>,
    pub setup_requires: Option<Vec<String>>,
    /// The keywords passed whose value is not known at all.
    pub unread: BTreeSet<String>,
}

/// What an in-tree backend's hook returns: requirements, and the known
/// backends whose own hook it calls.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Hook {
    pub requires: Vec<String>,
    pub backends: Vec<String>,
}

/// Read `setup.py`: `None` without one.
pub(crate) fn read_setup_py(tree: Tree<'_>, reading: &mut Reading) -> Option<SetupPy> {
    tree.texts.get("setup.py")?;
    Some(guarded("setup.py", reading, |reading| {
        setup_py(tree, reading)
    }))
}

/// Read an in-tree backend's `get_requires_for_build_wheel`: `None` when
/// it is not read, with a note or a file asked for.
pub(crate) fn read_hook(
    tree: Tree<'_>,
    roots: &[String],
    backend: &str,
    reading: &mut Reading,
) -> Option<Hook> {
    guarded(backend, reading, |reading| {
        hook(tree, roots, backend, reading)
    })
}

/// Run a reading of `what` on a thread with a large stack. A reading that
/// panics, a bug of Ruff's parser or of this reader on one sdist's file,
/// or a thread that cannot start, is a note and reads nothing: it never
/// ends the sync (R89).
fn guarded<T: Default + Send>(
    what: &str,
    reading: &mut Reading,
    work: impl FnOnce(&mut Reading) -> T + Send,
) -> T {
    let mut inner = Reading::default();
    let outcome = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("agm-pyread".to_string())
            .stack_size(STACK)
            .spawn_scoped(scope, || work(&mut inner))
            .map_err(|error| format!("{what}: no thread to read it: {error}"))
            .and_then(|handle| {
                handle
                    .join()
                    .map_err(|_| format!("{what}: its reading failed (a panic), not read"))
            })
    });
    match outcome {
        Ok(found) => {
            reading.notes.append(&mut inner.notes);
            reading.wants.append(&mut inner.wants);
            found
        }
        Err(note) => {
            reading.notes.push(note);
            T::default()
        }
    }
}

fn setup_py(tree: Tree<'_>, reading: &mut Reading) -> SetupPy {
    let mut read = SetupPy::default();
    let loaded = match load(tree, "setup.py", vec![String::new()], reading) {
        Ok(loaded) => loaded,
        Err(note) => {
            reading.notes.push(note);
            return read;
        }
    };
    let submodule = |module: usize, name: &str| loaded.submodule(module, name);
    let program = loaded.program(tree, &submodule);
    let mut eval = Eval::new(&program);
    let mut keywords: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut calls = 0;
    for (scope, call) in program
        .scopes
        .iter()
        .enumerate()
        .flat_map(|(id, scope)| scope.setup_calls.iter().map(move |call| (id, *call)))
    {
        calls += 1;
        let frame = Frame::bare(scope);
        // Only the keywords read: a `long_description` read from a file is
        // not.
        for keyword in &call.arguments.keywords {
            match &keyword.arg {
                Some(name) if KEYWORDS.contains(&name.as_str()) => {
                    let value = eval.eval(&keyword.value, &frame);
                    keywords
                        .entry(name.as_str().to_string())
                        .or_default()
                        .push(value);
                }
                Some(_) => {}
                None => {
                    let value = eval.eval(&keyword.value, &frame);
                    for alternative in value.alternatives() {
                        dict_keywords(alternative, &mut keywords, &mut reading.notes);
                    }
                }
            }
        }
    }
    reading.wants.extend(std::mem::take(&mut eval.wants));
    read.calls = calls;
    if calls == 0 {
        reading.notes.push(format!(
            "setup.py: no `setup()` call is read{}",
            loaded.syntax_note()
        ));
        return read;
    }
    let mut lines = Lines { tree, reading };
    for (key, field) in [
        ("install_requires", &mut read.install_requires),
        ("setup_requires", &mut read.setup_requires),
    ] {
        if let Some(values) = keywords.get(key) {
            let value = value::any(values.clone());
            *field = Some(lines.requirements(key, &value));
            if is_unknown(&value) {
                read.unread.insert(key.to_string());
            }
        }
    }
    if let Some(values) = keywords.get("extras_require") {
        let mut extras = Vec::new();
        for value in values.iter().flat_map(Value::alternatives) {
            lines.extras(
                value,
                &mut extras,
                read.install_requires.get_or_insert_with(Vec::new),
            );
        }
        read.extras_require = Some(extras);
        if values.iter().all(is_unknown) {
            read.unread.insert("extras_require".to_string());
        }
    }
    read
}

/// Whether nothing of a value is known.
fn is_unknown(value: &Value) -> bool {
    value
        .alternatives()
        .iter()
        .all(|alternative| matches!(alternative, Value::Unknown(_)))
}

/// The keywords a `**dict` passes.
fn dict_keywords(
    value: &Value,
    keywords: &mut BTreeMap<String, Vec<Value>>,
    notes: &mut Vec<String>,
) {
    match value {
        Value::Dict(entries) => {
            for (key, value) in entries {
                match key {
                    Value::Str(key) if !KEYWORDS.contains(&key.as_str()) => {}
                    Value::Str(key) => keywords.entry(key.clone()).or_default().push(value.clone()),
                    other => notes.push(format!(
                        "setup.py: a keyword of `**`: {}",
                        value::describe(other)
                    )),
                }
            }
        }
        other => notes.push(format!("setup.py: `**` of {}", value::describe(other))),
    }
}

fn hook(tree: Tree<'_>, roots: &[String], backend: &str, reading: &mut Reading) -> Option<Hook> {
    let note = |reading: &mut Reading, what: &str| {
        reading
            .notes
            .push(format!("in-tree backend {backend}: {what}"));
    };
    let (module, object) = backend
        .split_once(':')
        .map_or((backend, None), |(module, object)| (module, Some(object)));
    if object.is_some() {
        note(reading, "an object of a module is not read");
        return None;
    }
    let candidates: Vec<String> = roots
        .iter()
        .flat_map(|root| module_paths(root, module.trim()))
        .collect();
    let Some(entry) = candidates.iter().find(|path| tree.listed.contains(*path)) else {
        note(reading, "its module is not in the sdist");
        return None;
    };
    if !tree.texts.contains_key(entry) {
        reading.wants.insert(entry.clone());
        return None;
    }
    let loaded = match load(tree, entry, roots.to_vec(), reading) {
        Ok(loaded) => loaded,
        Err(error) => {
            note(reading, &error);
            return None;
        }
    };
    let submodule = |module: usize, name: &str| loaded.submodule(module, name);
    let program = loaded.program(tree, &submodule);
    let mut eval = Eval::new(&program);
    let function = eval.name(
        "get_requires_for_build_wheel",
        &Frame::bare(program.modules[0].1),
    );
    if function == Value::Ext("builtins.get_requires_for_build_wheel".to_string()) {
        note(
            reading,
            "it defines no `get_requires_for_build_wheel` that is read",
        );
        return None;
    }
    let args = Args {
        positional: vec![Value::Const(Const::None)],
        keywords: Vec::new(),
    };
    let returned = value::map1(&function, |function| eval.call(function, &args));
    reading.wants.extend(std::mem::take(&mut eval.wants));
    let mut hook = Hook::default();
    let mut lines = Lines { tree, reading };
    let key = format!("in-tree backend {backend}'s get_requires_for_build_wheel");
    hook.requires = lines.requirements_with(&key, &returned, &mut hook.backends);
    Some(hook)
}

/// The requirements of requirements files, as setuptools reads those
/// `[tool.setuptools.dynamic]` names: `None` while one is not kept.
pub(crate) fn requirement_files(
    tree: Tree<'_>,
    key: &str,
    paths: &[String],
    reading: &mut Reading,
) -> Option<Vec<String>> {
    let mut found = Vec::new();
    let mut pending = false;
    let mut lines = Lines { tree, reading };
    for path in paths {
        let Some(normal) = join_path("", path) else {
            lines
                .reading
                .notes
                .push(format!("{key}: `{path}`, outside the sdist"));
            continue;
        };
        if let Some(text) = tree.texts.get(&normal) {
            lines.lines(key, text, Some(&normal), 0, &mut found);
        } else if tree.listed.contains(&normal) {
            lines.reading.wants.insert(normal);
            pending = true;
        } else {
            lines
                .reading
                .notes
                .push(format!("{key}: no file `{path}` in the sdist"));
        }
    }
    (!pending).then_some(found)
}

/// A path below the top directory, normalized: `None` outside it.
pub(crate) fn normal_path(path: &str) -> Option<String> {
    join_path("", path)
}

/// A module's file below a root: `a/b.py` or `a/b/__init__.py`.
fn module_paths(root: &str, dotted: &str) -> Vec<String> {
    let relative = dotted.replace('.', "/");
    match join_path(root, &relative) {
        Some(base) if base.is_empty() => vec!["__init__.py".to_string()],
        Some(base) => vec![format!("{base}.py"), format!("{base}/__init__.py")],
        None => Vec::new(),
    }
}

/// The modules a reading reads, parsed.
struct Loaded<'f> {
    tree: Tree<'f>,
    paths: Vec<String>,
    modules: Vec<ModModule>,
    roots: Vec<String>,
    syntax_errors: Vec<String>,
}

/// Parse a file and the modules of the sdist it imports that were kept,
/// transitively; those not kept are asked for when a reading uses them.
fn load<'f>(
    tree: Tree<'f>,
    entry: &str,
    roots: Vec<String>,
    reading: &mut Reading,
) -> Result<Loaded<'f>, String> {
    let mut loaded = Loaded {
        tree,
        paths: Vec::new(),
        modules: Vec::new(),
        roots,
        syntax_errors: Vec::new(),
    };
    let mut queue = VecDeque::from([entry.to_string()]);
    while let Some(path) = queue.pop_front() {
        if loaded.paths.contains(&path) || loaded.paths.len() >= MAX_MODULES {
            continue;
        }
        let Some(text) = tree.texts.get(&path) else {
            continue;
        };
        if let Err(error) = guard(text) {
            let note = format!("{path}: {error}");
            if path == entry {
                return Err(note);
            }
            reading.notes.push(note);
            continue;
        }
        let parsed = parse_unchecked_source(text, PySourceType::Python);
        if let Some(error) = parsed.errors().first() {
            loaded
                .syntax_errors
                .push(format!("{path}: {}", error.error));
        }
        let module = parsed.into_syntax();
        let mut imports = Vec::new();
        walk_imports(&module.body, &mut imports);
        for (level, dotted) in imports {
            for candidate in loaded.candidates(&path, level, &dotted) {
                if tree.texts.contains_key(&candidate) {
                    queue.push_back(candidate);
                }
            }
        }
        loaded.paths.push(path);
        loaded.modules.push(module);
    }
    Ok(loaded)
}

impl Loaded<'_> {
    /// The files a dotted name may be, imported from a module at `from`.
    fn candidates(&self, from: &str, level: u32, dotted: &str) -> Vec<String> {
        if level == 0 {
            return self
                .roots
                .iter()
                .flat_map(|root| module_paths(root, dotted))
                .collect();
        }
        let mut base = parent(from);
        for _ in 1..level {
            if base.is_empty() {
                return Vec::new();
            }
            base = parent(&base);
        }
        module_paths(&base, dotted)
    }

    fn index(&self, candidates: &[String]) -> Option<usize> {
        candidates
            .iter()
            .find_map(|candidate| self.paths.iter().position(|path| path == candidate))
    }

    /// A package's submodule, or the files it may be, listed and not
    /// kept.
    fn submodule(&self, module: usize, name: &str) -> Result<usize, Vec<String>> {
        let path = &self.paths[module];
        let Some(package) = path.strip_suffix("__init__.py") else {
            return Err(Vec::new());
        };
        let candidates = module_paths(package.trim_end_matches('/'), name);
        self.index(&candidates)
            .ok_or_else(|| self.unkept(candidates))
    }

    /// The candidates listed in the sdist and not kept.
    fn unkept(&self, candidates: Vec<String>) -> Vec<String> {
        candidates
            .into_iter()
            .filter(|path| self.tree.listed.contains(path) && !self.tree.texts.contains_key(path))
            .collect()
    }

    /// The scopes of every module.
    fn program<'a>(&'a self, tree: Tree<'a>, submodule: &'a eval::Submodule<'a>) -> Program<'a> {
        let mut scopes = Vec::new();
        let mut modules = Vec::new();
        for (index, module) in self.modules.iter().enumerate() {
            let scope = scope::collect(&mut scopes, index, &module.body, module.range(), self);
            modules.push((self.paths[index].clone(), scope));
        }
        Program {
            scopes,
            modules,
            texts: tree.texts,
            listed: tree.listed,
            submodule,
        }
    }

    fn syntax_note(&self) -> String {
        self.syntax_errors
            .first()
            .map_or_else(String::new, |error| format!(" ({error})"))
    }
}

impl Resolve for Loaded<'_> {
    fn resolve(&self, from: usize, level: u32, dotted: &str) -> Option<usize> {
        self.index(&self.candidates(&self.paths[from], level, dotted))
    }

    fn pending(&self, from: usize, level: u32, dotted: &str) -> Vec<String> {
        self.unkept(self.candidates(&self.paths[from], level, dotted))
    }
}

/// Every import of a body, at any depth: its level and dotted name, and
/// for `from m import n` also `m.n`, which may be a module.
fn walk_imports(body: &[Stmt], out: &mut Vec<(u32, String)>) {
    for stmt in body {
        match stmt {
            Stmt::Import(import) => {
                for alias in &import.names {
                    out.push((0, alias.name.as_str().to_string()));
                }
            }
            Stmt::ImportFrom(import) => {
                let dotted = import.module.as_ref().map_or("", |name| name.as_str());
                out.push((import.level, dotted.to_string()));
                for alias in &import.names {
                    let name = alias.name.as_str();
                    if name != "*" {
                        let joined = if dotted.is_empty() {
                            name.to_string()
                        } else {
                            format!("{dotted}.{name}")
                        };
                        out.push((import.level, joined));
                    }
                }
            }
            Stmt::FunctionDef(def) => walk_imports(&def.body, out),
            Stmt::ClassDef(class) => walk_imports(&class.body, out),
            Stmt::For(for_) => {
                walk_imports(&for_.body, out);
                walk_imports(&for_.orelse, out);
            }
            Stmt::While(while_) => {
                walk_imports(&while_.body, out);
                walk_imports(&while_.orelse, out);
            }
            Stmt::If(if_) => {
                walk_imports(&if_.body, out);
                for clause in &if_.elif_else_clauses {
                    walk_imports(&clause.body, out);
                }
            }
            Stmt::With(with) => walk_imports(&with.body, out),
            Stmt::Try(try_) => {
                walk_imports(&try_.body, out);
                for ruff_python_ast::ExceptHandler::ExceptHandler(handler) in &try_.handlers {
                    walk_imports(&handler.body, out);
                }
                walk_imports(&try_.orelse, out);
                walk_imports(&try_.finalbody, out);
            }
            _ => {}
        }
    }
}

/// Whether Ruff's parser may read a file within the stack: brackets and
/// indentation no deeper than `CPython` allows, and a bounded number of
/// the operators and keywords that make its parser recurse in a line.
fn guard(text: &str) -> Result<(), String> {
    let mut lexer = lex(text, Mode::Module);
    let (mut brackets, mut indent, mut operators) = (0usize, 0usize, 0usize);
    loop {
        match lexer.next_token() {
            TokenKind::EndOfFile => return Ok(()),
            TokenKind::Lpar
            | TokenKind::Lsqb
            | TokenKind::Lbrace
            | TokenKind::FStringStart
            | TokenKind::TStringStart => {
                brackets += 1;
                if brackets > MAX_BRACKETS {
                    return Err(format!(
                        "nests deeper than {MAX_BRACKETS} brackets, not read"
                    ));
                }
            }
            TokenKind::Rpar
            | TokenKind::Rsqb
            | TokenKind::Rbrace
            | TokenKind::FStringEnd
            | TokenKind::TStringEnd => {
                brackets = brackets.saturating_sub(1);
            }
            TokenKind::Indent => {
                indent += 1;
                if indent > MAX_INDENT {
                    return Err(format!("indents deeper than {MAX_INDENT} levels, not read"));
                }
            }
            TokenKind::Dedent => indent = indent.saturating_sub(1),
            TokenKind::Newline => operators = 0,
            TokenKind::Comma
            | TokenKind::Colon
            | TokenKind::Dot
            | TokenKind::Equal
            | TokenKind::Semi
            | TokenKind::None
            | TokenKind::True
            | TokenKind::False => {}
            kind if kind.is_operator() || kind.is_keyword() => {
                operators += 1;
                if operators > MAX_OPERATORS {
                    return Err(format!(
                        "has a line of more than {MAX_OPERATORS} operators, not read"
                    ));
                }
            }
            _ => {}
        }
    }
}

/// Requirements from values: strings, read as lines of a requirements
/// file.
struct Lines<'r, 'f> {
    tree: Tree<'f>,
    reading: &'r mut Reading,
}

impl Lines<'_, '_> {
    fn requirements(&mut self, key: &str, value: &Value) -> Vec<String> {
        let mut backends = Vec::new();
        let found = self.requirements_with(&format!("setup.py's {key}"), value, &mut backends);
        for backend in backends {
            self.reading
                .notes
                .push(format!("setup.py's {key}: {backend}'s hook"));
        }
        found
    }

    /// The requirements a value gives, its notes under `key`, and the
    /// backends whose hook it holds.
    fn requirements_with(
        &mut self,
        key: &str,
        value: &Value,
        backends: &mut Vec<String>,
    ) -> Vec<String> {
        let mut texts = Vec::new();
        let mut unknown = BTreeSet::new();
        self.texts(value, &mut texts, &mut unknown, backends);
        for why in unknown {
            self.reading.notes.push(format!("{key}: {why}"));
        }
        let mut found = Vec::new();
        for text in texts {
            self.lines(key, &text, None, 0, &mut found);
        }
        found
    }

    /// The strings of a value.
    fn texts(
        &self,
        value: &Value,
        out: &mut Vec<String>,
        unknown: &mut BTreeSet<String>,
        backends: &mut Vec<String>,
    ) {
        match value {
            Value::Str(text) => out.push(text.clone()),
            Value::List(items) | Value::Any(items) => {
                for item in items {
                    self.texts(item, out, unknown, backends);
                }
            }
            Value::File(path) => out.extend(self.tree.texts.get(path).cloned()),
            Value::Const(Const::None) => {}
            Value::Backend(backend) => {
                if !backends.contains(backend) {
                    backends.push(backend.clone());
                }
            }
            Value::Unknown(why) => {
                unknown.insert(why.clone());
            }
            other => {
                unknown.insert(value::describe(other));
            }
        }
    }

    /// The requirements of lines, as pip reads a requirements file:
    /// comments and options dropped, `-r` followed.
    fn lines(
        &mut self,
        key: &str,
        text: &str,
        from: Option<&str>,
        depth: usize,
        found: &mut Vec<String>,
    ) {
        for line in text.lines() {
            let line = match line.find('#') {
                Some(0) => "",
                Some(at) if line[..at].ends_with(char::is_whitespace) => &line[..at],
                _ => line,
            }
            .trim();
            if line.is_empty() {
                continue;
            }
            if let Some(included) = line
                .strip_prefix("-r")
                .or_else(|| line.strip_prefix("--requirement"))
                .map(|rest| rest.trim_start_matches(['=', ' ']).trim())
            {
                self.include(key, included, from, depth, found);
                continue;
            }
            if line.starts_with('-') {
                continue;
            }
            if line.parse::<crate::Requirement>().is_ok() {
                if !found.iter().any(|known| known == line) {
                    found.push(line.to_string());
                }
            } else {
                let shown: String = line.chars().take(80).collect();
                self.reading
                    .notes
                    .push(format!("{key}: `{shown}` is not a requirement"));
            }
        }
    }

    /// A requirements file named by `-r`, relative to the file naming it
    /// or to the top directory.
    fn include(
        &mut self,
        key: &str,
        name: &str,
        from: Option<&str>,
        depth: usize,
        found: &mut Vec<String>,
    ) {
        if depth >= MAX_INCLUDES {
            self.reading
                .notes
                .push(format!("{key}: `-r {name}` nested too deep"));
            return;
        }
        let base = from.map_or_else(String::new, parent);
        let Some(path) = join_path(&base, name) else {
            self.reading
                .notes
                .push(format!("{key}: `-r {name}`, outside the sdist"));
            return;
        };
        if let Some(text) = self.tree.texts.get(&path) {
            self.lines(key, text, Some(&path), depth + 1, found);
        } else if self.tree.listed.contains(&path) {
            self.reading.wants.insert(path);
        } else {
            self.reading
                .notes
                .push(format!("{key}: `-r {name}`, no such file in the sdist"));
        }
    }

    /// `extras_require`: `name` and `name:marker` keys, each an extra;
    /// a `:marker` key's requirements are install requirements.
    fn extras(
        &mut self,
        value: &Value,
        extras: &mut Vec<(String, Vec<String>)>,
        install: &mut Vec<String>,
    ) {
        let Value::Dict(entries) = value else {
            let what = value::describe(value);
            self.reading
                .notes
                .push(format!("setup.py's extras_require: {what}"));
            return;
        };
        for (key, requirements) in entries {
            let Value::Str(key) = key else {
                let what = value::describe(key);
                self.reading
                    .notes
                    .push(format!("setup.py's extras_require: a key of {what}"));
                continue;
            };
            let (extra, marker) = key
                .split_once(':')
                .map_or((key.as_str(), None), |(extra, marker)| {
                    (extra, Some(marker.trim()))
                });
            let found = self.requirements(&format!("extras_require[{key}]"), requirements);
            let found: Vec<String> = found
                .into_iter()
                .map(|requirement| match marker {
                    Some(marker) if !marker.is_empty() => with_marker(&requirement, marker),
                    _ => requirement,
                })
                .collect();
            let extra = extra.trim();
            if extra.is_empty() {
                install.extend(found);
            } else if let Some((_, known)) = extras.iter_mut().find(|(known, _)| known == extra) {
                known.extend(found);
            } else {
                extras.push((extra.to_string(), found));
            }
        }
    }
}

/// A requirement under one more marker.
fn with_marker(requirement: &str, marker: &str) -> String {
    match requirement.split_once(';') {
        Some((requirement, own)) if !own.trim().is_empty() => {
            format!("{}; ({}) and ({marker})", requirement.trim(), own.trim())
        }
        _ => format!("{}; {marker}", requirement.trim_end_matches([';', ' '])),
    }
}

#[cfg(test)]
mod tests;
