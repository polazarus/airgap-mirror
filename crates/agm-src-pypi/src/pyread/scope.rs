//! What each scope of a module states about its names, read once from
//! Ruff's tree: every assignment, import, definition, and every `append`,
//! `extend`, `insert`, `update`, `+=` and item set, wherever it stands.
//! A name used where some of its bindings come before is the latest of
//! them, and the ones before it while it stands in a block that does not
//! hold the use (a branch, a `try`): both branches of a condition, never
//! its test. Otherwise it is any value it is ever given; and every growth
//! it ever has applies (`docs/refs/pypi.md` §2).

use std::collections::BTreeMap;

use ruff_python_ast::{self as ast, Expr, Operator, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::value::Value;

/// A scope: a module's body, or a function's.
pub(crate) struct Scope<'a> {
    /// The module it is in.
    pub module: usize,
    /// The scope it is defined in.
    pub parent: Option<usize>,
    /// A function's parameters.
    pub params: Option<&'a ast::Parameters>,
    /// What each name may be, with the scope its expression is read in
    /// and where it binds.
    pub facts: BTreeMap<String, Vec<(usize, Site, Fact<'a>)>>,
    /// A function's `return`s; `None` for a bare one.
    pub returns: Vec<Option<&'a Expr>>,
    /// `from m import *`: a module of the sdist, or one outside, or the
    /// files, a line each, of one not yet kept.
    pub stars: Vec<Value>,
    /// The calls of `setup(...)`.
    pub setup_calls: Vec<&'a ast::ExprCall>,
}

/// Where a fact binds: the offset after which it holds, and the block
/// that holds its statement.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Site {
    pub at: TextSize,
    pub block: TextRange,
}

impl Site {
    /// Whether the fact holds for a use at `at`, whatever path leads
    /// there: it comes before, in a block that holds the use.
    pub(crate) fn dominates(&self, at: TextSize) -> bool {
        self.at <= at && self.block.contains(at)
    }
}

/// What a statement says of a name.
pub(crate) enum Fact<'a> {
    /// `name = value`, the item at `path` when the target unpacks.
    Assign(&'a Expr, Vec<usize>),
    /// `for name in value`: an element of the value, at `path`.
    Iter(&'a Expr, Vec<usize>),
    /// An import or a definition.
    Is(Value),
    /// `from m import name`, `m` a module of the sdist.
    FromModule(usize, String),
    /// A growth of the value, in place.
    Grow(Grow<'a>),
    /// A module of the sdist not yet kept: its files, and its name.
    Pending(Vec<String>, String),
}

/// A growth in place.
pub(crate) enum Grow<'a> {
    /// `x += value`, `x |= value`, `x = x + value`.
    Add(&'a Expr),
    /// `x.extend(value)`.
    Extend(&'a Expr),
    /// `x.append(value)`, `x.add(value)`, `x.insert(i, value)`.
    Append(&'a Expr),
    /// `x.update(...)`, read as `dict(...)`.
    Update(&'a ast::Arguments),
    /// `x[key] = value`.
    SetItem(&'a Expr, &'a Expr),
    /// `x.setdefault(key, value)`: set when the key is not.
    SetDefault(&'a Expr, &'a Expr),
    /// `x[key] += value`, `x[key].extend(value)`.
    ItemExtend(&'a Expr, &'a Expr),
    /// `x[key].append(value)`, `x.setdefault(key, []).append(value)`.
    ItemAppend(&'a Expr, &'a Expr),
}

/// Resolve an import: the module of the sdist a dotted name, at a
/// relative level, names from the module importing it.
pub(crate) trait Resolve {
    fn resolve(&self, from: usize, level: u32, dotted: &str) -> Option<usize>;
    /// The files of the sdist a dotted name may be, listed and not kept.
    fn pending(&self, from: usize, level: u32, dotted: &str) -> Vec<String>;
}

/// Read a module's body into scopes, its own first.
pub(crate) fn collect<'a>(
    scopes: &mut Vec<Scope<'a>>,
    module: usize,
    body: &'a [Stmt],
    range: TextRange,
    resolve: &dyn Resolve,
) -> usize {
    let id = scopes.len();
    scopes.push(Scope::new(module, None, None));
    let mut collector = Collector {
        scopes,
        resolve,
        block: range,
    };
    collector.body(id, body);
    collector.globals(id);
    id
}

/// The range a block's statements cover.
fn block_range(body: &[Stmt]) -> Option<TextRange> {
    Some(TextRange::new(body.first()?.start(), body.last()?.end()))
}

impl Scope<'_> {
    fn new(module: usize, parent: Option<usize>, params: Option<&ast::Parameters>) -> Scope<'_> {
        Scope {
            module,
            parent,
            params,
            facts: BTreeMap::new(),
            returns: Vec::new(),
            stars: Vec::new(),
            setup_calls: Vec::new(),
        }
    }
}

struct Collector<'s, 'a> {
    scopes: &'s mut Vec<Scope<'a>>,
    resolve: &'s dyn Resolve,
    /// The block of the statement read.
    block: TextRange,
}

impl<'a> Collector<'_, 'a> {
    /// A fact that holds after `at`.
    fn fact_at(&mut self, scope: usize, name: &str, at: TextSize, fact: Fact<'a>) {
        let site = Site {
            at,
            block: self.block,
        };
        self.scopes[scope]
            .facts
            .entry(name.to_string())
            .or_default()
            .push((scope, site, fact));
    }

    /// A fact that holds after the statement read: a growth's site is not
    /// used.
    fn fact(&mut self, scope: usize, name: &str, fact: Fact<'a>) {
        let at = self.block.start();
        self.fact_at(scope, name, at, fact);
    }

    fn body(&mut self, scope: usize, body: &'a [Stmt]) {
        let outer = self.block;
        if let Some(range) = block_range(body) {
            self.block = range;
        }
        for stmt in body {
            self.statement(scope, stmt);
        }
        self.block = outer;
    }

    fn statement(&mut self, scope: usize, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(def) => self.def(scope, def),
            Stmt::ClassDef(class) => {
                let name = class.name.as_str();
                let fact = Fact::Is(Value::unknown(format!("the class `{name}`")));
                self.fact_at(scope, name, class.end(), fact);
            }
            Stmt::Return(ret) => {
                self.scopes[scope].returns.push(ret.value.as_deref());
                self.setup_call(scope, ret.value.as_deref());
            }
            Stmt::Assign(assign) => {
                for target in &assign.targets {
                    self.assign(scope, target, &assign.value, assign.end());
                }
                self.setup_call(scope, Some(&assign.value));
            }
            Stmt::AnnAssign(assign) => {
                if let Some(value) = &assign.value {
                    self.assign(scope, &assign.target, value, assign.end());
                }
            }
            Stmt::AugAssign(aug) => self.aug_assign(scope, aug),
            Stmt::Expr(expr) => {
                self.growth(scope, &expr.value);
                self.setup_call(scope, Some(&expr.value));
            }
            Stmt::Import(import) => self.import(scope, import),
            Stmt::ImportFrom(import) => self.import_from(scope, import),
            _ => self.blocks(scope, stmt),
        }
    }

    /// The blocks of a compound statement, each read, with what a `for`
    /// and a `with` bind.
    fn blocks(&mut self, scope: usize, stmt: &'a Stmt) {
        match stmt {
            Stmt::For(for_) => {
                self.bind(
                    scope,
                    &for_.target,
                    &for_.iter,
                    true,
                    Vec::new(),
                    for_.iter.end(),
                );
                self.body(scope, &for_.body);
                self.body(scope, &for_.orelse);
            }
            Stmt::While(while_) => {
                self.body(scope, &while_.body);
                self.body(scope, &while_.orelse);
            }
            Stmt::If(if_) => {
                self.body(scope, &if_.body);
                for clause in &if_.elif_else_clauses {
                    self.body(scope, &clause.body);
                }
            }
            Stmt::With(with) => {
                for item in &with.items {
                    if let Some(target) = &item.optional_vars {
                        self.bind(
                            scope,
                            target,
                            &item.context_expr,
                            false,
                            Vec::new(),
                            target.end(),
                        );
                    }
                }
                self.body(scope, &with.body);
            }
            Stmt::Try(try_) => {
                self.body(scope, &try_.body);
                for ast::ExceptHandler::ExceptHandler(handler) in &try_.handlers {
                    self.body(scope, &handler.body);
                }
                self.body(scope, &try_.orelse);
                self.body(scope, &try_.finalbody);
            }
            Stmt::Match(match_) => {
                for case in &match_.cases {
                    self.body(scope, &case.body);
                }
            }
            _ => {}
        }
    }

    fn def(&mut self, scope: usize, def: &'a ast::StmtFunctionDef) {
        let module = self.scopes[scope].module;
        let id = self.scopes.len();
        self.scopes
            .push(Scope::new(module, Some(scope), Some(&def.parameters)));
        self.body(id, &def.body);
        self.globals(id);
        self.fact_at(
            scope,
            def.name.as_str(),
            def.end(),
            Fact::Is(Value::Func(id)),
        );
    }

    /// A function's growths of names it does not bind: those of the
    /// module's, moved to the module's scope.
    fn globals(&mut self, id: usize) {
        let Some(parent) = self.scopes[id].parent else {
            return;
        };
        let mut root = parent;
        while let Some(up) = self.scopes[root].parent {
            root = up;
        }
        let params: Vec<String> = self.scopes[id].params.map_or_else(Vec::new, |params| {
            params
                .iter()
                .map(|p| p.name().as_str().to_string())
                .collect()
        });
        let names: Vec<String> = self.scopes[id]
            .facts
            .iter()
            .filter(|(name, facts)| {
                !params.contains(name)
                    && facts
                        .iter()
                        .all(|(_, _, fact)| matches!(fact, Fact::Grow(_)))
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            if let Some(facts) = self.scopes[id].facts.remove(&name) {
                self.scopes[root]
                    .facts
                    .entry(name)
                    .or_default()
                    .extend(facts);
            }
        }
    }

    fn assign(&mut self, scope: usize, target: &'a Expr, value: &'a Expr, end: TextSize) {
        // `x = x + more` grows `x`.
        if let (Expr::Name(name), Expr::BinOp(bin)) = (target, value)
            && matches!(bin.op, Operator::Add | Operator::BitOr)
            && matches!(&*bin.left, Expr::Name(left) if left.id == name.id)
        {
            self.fact(scope, name.id.as_str(), Fact::Grow(Grow::Add(&bin.right)));
            return;
        }
        self.bind(scope, target, value, false, Vec::new(), end);
    }

    /// Bind a target to a value, or to an element of it for a `for`,
    /// from `end` on.
    fn bind(
        &mut self,
        scope: usize,
        target: &'a Expr,
        value: &'a Expr,
        iter: bool,
        path: Vec<usize>,
        end: TextSize,
    ) {
        match target {
            Expr::Name(name) => {
                let fact = if iter {
                    Fact::Iter(value, path)
                } else {
                    Fact::Assign(value, path)
                };
                self.fact_at(scope, name.id.as_str(), end, fact);
            }
            Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. }) => {
                for (index, element) in elts.iter().enumerate() {
                    let mut path = path.clone();
                    path.push(index);
                    self.bind(scope, element, value, iter, path, end);
                }
            }
            Expr::Subscript(sub) if !iter && path.is_empty() => {
                if let Expr::Name(name) = &*sub.value {
                    self.fact(
                        scope,
                        name.id.as_str(),
                        Fact::Grow(Grow::SetItem(&sub.slice, value)),
                    );
                }
            }
            _ => {}
        }
    }

    fn aug_assign(&mut self, scope: usize, aug: &'a ast::StmtAugAssign) {
        if !matches!(aug.op, Operator::Add | Operator::BitOr) {
            return;
        }
        match &*aug.target {
            Expr::Name(name) => {
                self.fact(scope, name.id.as_str(), Fact::Grow(Grow::Add(&aug.value)));
            }
            Expr::Subscript(sub) => {
                if let Expr::Name(name) = &*sub.value {
                    self.fact(
                        scope,
                        name.id.as_str(),
                        Fact::Grow(Grow::ItemExtend(&sub.slice, &aug.value)),
                    );
                }
            }
            _ => {}
        }
    }

    /// A statement that grows a name in place: `x.append(v)`,
    /// `x[k].append(v)`, `x.setdefault(k, d).append(v)`.
    fn growth(&mut self, scope: usize, expr: &'a Expr) {
        let Expr::Call(call) = expr else {
            return;
        };
        let Expr::Attribute(attribute) = &*call.func else {
            return;
        };
        let method = attribute.attr.as_str();
        let args = &call.arguments.args;
        let last = args.last();
        match &*attribute.value {
            Expr::Name(name) => {
                let name = name.id.as_str();
                let grow = match (method, last) {
                    ("append" | "add" | "insert", Some(value)) => Grow::Append(value),
                    ("extend", Some(value)) => Grow::Extend(value),
                    ("update", _) => Grow::Update(&call.arguments),
                    ("setdefault", Some(value)) if args.len() == 2 => {
                        Grow::SetDefault(&args[0], value)
                    }
                    _ => return,
                };
                self.fact(scope, name, Fact::Grow(grow));
            }
            Expr::Subscript(sub) => {
                if let (Expr::Name(name), Some(value)) = (&*sub.value, last) {
                    let grow = match method {
                        "append" | "add" | "insert" => Grow::ItemAppend(&sub.slice, value),
                        "extend" => Grow::ItemExtend(&sub.slice, value),
                        _ => return,
                    };
                    self.fact(scope, name.id.as_str(), Fact::Grow(grow));
                }
            }
            Expr::Call(inner) => self.setdefault_growth(scope, inner, method, last),
            _ => {}
        }
    }

    /// `x.setdefault(k, d).append(v)`: `x[k]` set to `d`, and grown.
    fn setdefault_growth(
        &mut self,
        scope: usize,
        inner: &'a ast::ExprCall,
        method: &str,
        value: Option<&'a Expr>,
    ) {
        let Expr::Attribute(attribute) = &*inner.func else {
            return;
        };
        let (Expr::Name(name), "setdefault", [key, default], Some(value)) = (
            &*attribute.value,
            attribute.attr.as_str(),
            &inner.arguments.args[..],
            value,
        ) else {
            return;
        };
        let grow = match method {
            "append" | "add" | "insert" => Grow::ItemAppend(key, value),
            "extend" => Grow::ItemExtend(key, value),
            _ => return,
        };
        let name = name.id.as_str();
        self.fact(scope, name, Fact::Grow(Grow::SetDefault(key, default)));
        self.fact(scope, name, Fact::Grow(grow));
    }

    /// A call of `setup` or `x.setup`, at a statement's top.
    fn setup_call(&mut self, scope: usize, expr: Option<&'a Expr>) {
        let Some(Expr::Call(call)) = expr else {
            return;
        };
        let named = match &*call.func {
            Expr::Name(name) => name.id.as_str() == "setup",
            Expr::Attribute(attribute) => attribute.attr.as_str() == "setup",
            _ => false,
        };
        if named {
            self.scopes[scope].setup_calls.push(call);
        }
    }

    fn import(&mut self, scope: usize, import: &'a ast::StmtImport) {
        let module = self.scopes[scope].module;
        let end = import.end();
        for alias in &import.names {
            let dotted = alias.name.as_str();
            // `import a.b` binds `a`.
            let (bound, named) = if let Some(asname) = &alias.asname {
                (asname.as_str(), dotted)
            } else {
                let first = dotted.split('.').next().unwrap_or(dotted);
                (first, first)
            };
            let fact = if let Some(local) = self.resolve.resolve(module, 0, named) {
                Fact::Is(Value::Module(local))
            } else {
                let pending = self.resolve.pending(module, 0, named);
                if pending.is_empty() {
                    Fact::Is(Value::Ext(named.to_string()))
                } else {
                    Fact::Pending(pending, named.to_string())
                }
            };
            self.fact_at(scope, bound, end, fact);
        }
    }

    fn import_from(&mut self, scope: usize, import: &'a ast::StmtImportFrom) {
        let module = self.scopes[scope].module;
        let end = import.end();
        let dotted = import.module.as_ref().map_or("", |name| name.as_str());
        let local = self.resolve.resolve(module, import.level, dotted);
        for alias in &import.names {
            let name = alias.name.as_str();
            if name == "*" {
                let star = if let Some(local) = local {
                    Value::Module(local)
                } else {
                    let pending = self.resolve.pending(module, import.level, dotted);
                    if pending.is_empty() {
                        Value::Ext(dotted.to_string())
                    } else {
                        Value::Unknown(pending.join("\n"))
                    }
                };
                self.scopes[scope].stars.push(star);
                continue;
            }
            let bound = alias.asname.as_ref().map_or(name, |asname| asname.as_str());
            let joined = if dotted.is_empty() {
                name.to_string()
            } else {
                format!("{dotted}.{name}")
            };
            let fact = match (local, self.resolve.resolve(module, import.level, &joined)) {
                (Some(local), _) => Fact::FromModule(local, name.to_string()),
                (None, Some(submodule)) => Fact::Is(Value::Module(submodule)),
                (None, None) => {
                    let mut pending = self.resolve.pending(module, import.level, dotted);
                    pending.extend(self.resolve.pending(module, import.level, &joined));
                    if !pending.is_empty() {
                        Fact::Pending(pending, joined)
                    } else if import.level > 0 {
                        Fact::Is(Value::unknown(format!(
                            "`{joined}`, a module not in the sdist"
                        )))
                    } else {
                        Fact::Is(Value::Ext(joined))
                    }
                }
            };
            self.fact_at(scope, bound, end, fact);
        }
    }
}
