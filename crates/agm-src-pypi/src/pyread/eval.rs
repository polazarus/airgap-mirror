//! Expressions read as values, never run (`docs/refs/pypi.md` §2): a
//! name is any value it is given, with its growths; both branches of a
//! condition are taken and its test never read; a function of the sdist
//! is read with its arguments bound. Bounded: a budget of steps, of call
//! depth, and the bounds of [`super::value`].

use std::collections::{BTreeMap, BTreeSet};

use ruff_python_ast::{self as ast, BoolOp, Expr, Number, Operator, UnaryOp};
use ruff_text_size::{Ranged, TextSize};

use super::scope::{Fact, Grow, Scope, Site};
use super::value::{Const, Value, any, elements, join_path, list, map1, map2, parent, string};

/// The most steps one reading takes.
const MAX_STEPS: u32 = 400_000;
/// The deepest calls of the sdist's functions.
const MAX_CALLS: usize = 12;

/// What the reading reads: the scopes of the sdist's modules, and its
/// files.
/// A submodule of a module of the sdist, or the files it may be, listed
/// and not kept.
pub(crate) type Submodule<'a> = dyn Fn(usize, &str) -> Result<usize, Vec<String>> + 'a;

pub(crate) struct Program<'a> {
    pub scopes: Vec<Scope<'a>>,
    /// Each module's path and its own scope.
    pub modules: Vec<(String, usize)>,
    /// The files kept, by path.
    pub texts: &'a BTreeMap<String, String>,
    /// Every file's path.
    pub listed: &'a BTreeSet<String>,
    /// A submodule of a module of the sdist, or the files it may be,
    /// listed and not kept.
    pub submodule: &'a Submodule<'a>,
}

/// Where an expression is read: a scope, the arguments of the call it is
/// in, the variables of the comprehensions around it.
#[derive(Clone)]
pub(crate) struct Frame {
    id: usize,
    scope: usize,
    args: BTreeMap<String, Value>,
    locals: BTreeMap<String, Value>,
}

impl Frame {
    /// A scope's frame outside any call.
    pub(crate) fn bare(scope: usize) -> Frame {
        Frame {
            id: 0,
            scope,
            args: BTreeMap::new(),
            locals: BTreeMap::new(),
        }
    }
}

/// One reading.
pub(crate) struct Eval<'p, 'a> {
    pub program: &'p Program<'a>,
    steps: u32,
    calls: usize,
    frames: usize,
    /// Names read, by scope, name, frame and use.
    memo: BTreeMap<(usize, String, usize, Option<TextSize>), Value>,
    /// Calls read, by function and arguments, and those being read.
    calls_read: Vec<(usize, Args, Option<Value>)>,
    /// The names being read, by scope and frame, with their value so
    /// far while their growths are read.
    busy: Vec<((usize, String, usize), Option<Value>)>,
    /// Files of the sdist the reading would read, not kept.
    pub wants: BTreeSet<String>,
}

impl<'p, 'a> Eval<'p, 'a> {
    pub(crate) fn new(program: &'p Program<'a>) -> Self {
        Eval {
            program,
            steps: 0,
            calls: 0,
            frames: 0,
            memo: BTreeMap::new(),
            calls_read: Vec::new(),
            busy: Vec::new(),
            wants: BTreeSet::new(),
        }
    }

    /// The value of an expression.
    pub(crate) fn eval(&mut self, expr: &Expr, frame: &Frame) -> Value {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Value::unknown("too long to read");
        }
        match expr {
            Expr::StringLiteral(literal) => Value::Str(literal.value.to_str().to_string()),
            Expr::FString(fstring) => self.fstring(fstring, frame),
            Expr::NumberLiteral(number) => match &number.value {
                Number::Int(int) => int
                    .as_i64()
                    .map_or_else(|| Value::unknown("a large number"), Value::Int),
                _ => Value::unknown("a number that is not an integer"),
            },
            Expr::BooleanLiteral(boolean) => Value::Const(if boolean.value {
                Const::True
            } else {
                Const::False
            }),
            Expr::NoneLiteral(_) => Value::Const(Const::None),
            Expr::Name(name) => self.name_at(name.id.as_str(), frame, Some(name.start())),
            Expr::Attribute(attribute) => {
                let base = self.eval(&attribute.value, frame);
                self.attribute(&base, attribute.attr.as_str())
            }
            Expr::Call(call) => self.call_expr(call, frame),
            Expr::Subscript(sub) => self.subscript(sub, frame),
            Expr::BinOp(bin) => {
                let left = self.eval(&bin.left, frame);
                let right = self.eval(&bin.right, frame);
                map2(&left, &right, |left, right| binary(left, bin.op, right))
            }
            Expr::UnaryOp(unary) => match (unary.op, self.eval(&unary.operand, frame)) {
                (UnaryOp::USub, Value::Int(number)) => Value::Int(-number),
                (UnaryOp::Not, _) => Value::unknown("a test"),
                _ => Value::unknown("an operation"),
            },
            Expr::BoolOp(bool_op) => self.bool_op(bool_op, frame),
            Expr::If(if_) => any([self.eval(&if_.body, frame), self.eval(&if_.orelse, frame)]),
            Expr::Compare(_) => Value::unknown("a comparison"),
            Expr::List(ast::ExprList { elts, .. })
            | Expr::Tuple(ast::ExprTuple { elts, .. })
            | Expr::Set(ast::ExprSet { elts, .. }) => self.items(elts, frame),
            Expr::Dict(dict) => self.dict(dict, frame),
            Expr::ListComp(comp) => {
                list(self.comprehension(&comp.elt, None, &comp.generators, frame))
            }
            Expr::SetComp(comp) => {
                list(self.comprehension(&comp.elt, None, &comp.generators, frame))
            }
            Expr::Generator(comp) => {
                list(self.comprehension(&comp.elt, None, &comp.generators, frame))
            }
            Expr::DictComp(comp) => self.dict_comprehension(comp, frame),
            Expr::Named(named) => self.eval(&named.value, frame),
            Expr::Starred(starred) => self.eval(&starred.value, frame),
            Expr::Lambda(_) => Value::unknown("a lambda"),
            _ => Value::unknown("an expression not read"),
        }
    }

    /// An f-string: its parts joined, each alternative.
    fn fstring(&mut self, fstring: &ast::ExprFString, frame: &Frame) -> Value {
        let mut out = Value::Str(String::new());
        for part in &fstring.value {
            match part {
                ast::FStringPartRef::Literal(literal) => {
                    out = concat(&out, &Value::Str(literal.value.to_string()));
                }
                ast::FStringPartRef::FString(inner) => {
                    for element in &inner.elements {
                        let more = match element {
                            ast::InterpolatedStringElement::Literal(literal) => {
                                Value::Str(literal.value.to_string())
                            }
                            ast::InterpolatedStringElement::Interpolation(interpolation) => {
                                let value = self.eval(&interpolation.expression, frame);
                                map1(&value, |value| match value {
                                    Value::Unknown(_) => value.clone(),
                                    other => text(other).map_or_else(
                                        || Value::unknown("an f-string of a value not known"),
                                        Value::Str,
                                    ),
                                })
                            }
                        };
                        out = concat(&out, &more);
                    }
                }
            }
        }
        out
    }

    /// `a or b`: the alternatives of each that may be true, until one
    /// surely is; the last one's all. `a and b`: the last one's.
    fn bool_op(&mut self, bool_op: &ast::ExprBoolOp, frame: &Frame) -> Value {
        let values: Vec<Value> = bool_op
            .values
            .iter()
            .map(|value| self.eval(value, frame))
            .collect();
        if bool_op.op == BoolOp::And {
            return values.last().cloned().unwrap_or(Value::Const(Const::None));
        }
        let mut found = Vec::new();
        let count = values.len();
        for (index, value) in values.into_iter().enumerate() {
            if index + 1 == count {
                found.push(value);
                break;
            }
            let alternatives = value.alternatives().to_vec();
            let surely = alternatives.iter().all(is_truthy);
            found.extend(alternatives.into_iter().filter(is_truthy));
            if surely {
                break;
            }
        }
        any(found)
    }

    /// The items of a list, tuple or set, starred ones spread.
    fn items(&mut self, elts: &[Expr], frame: &Frame) -> Value {
        let mut items = Vec::new();
        for elt in elts {
            if let Expr::Starred(starred) = elt {
                let value = self.eval(&starred.value, frame);
                let spread = elements(&value, &|path| self.lines(path));
                match spread {
                    Value::List(more) => items.extend(more),
                    other => items.push(other),
                }
            } else {
                items.push(self.eval(elt, frame));
            }
        }
        list(items)
    }

    fn dict(&mut self, dict: &ast::ExprDict, frame: &Frame) -> Value {
        let mut entries = Vec::new();
        for item in &dict.items {
            let value = self.eval(&item.value, frame);
            match &item.key {
                Some(key) => entries.push((self.eval(key, frame), value)),
                None => merge_into(&mut entries, &value),
            }
        }
        Value::Dict(entries)
    }

    /// The values of a comprehension's element, or its key and value as
    /// pairs, for each element of its iterables; its filters are tests,
    /// not read.
    fn comprehension(
        &mut self,
        elt: &Expr,
        value: Option<&Expr>,
        generators: &[ast::Comprehension],
        frame: &Frame,
    ) -> Vec<Value> {
        let Some((first, rest)) = generators.split_first() else {
            let elt = self.eval(elt, frame);
            return vec![match value {
                Some(value) => list(vec![elt, self.eval(value, frame)]),
                None => elt,
            }];
        };
        let iterable = self.eval(&first.iter, frame);
        let elements = elements(&iterable, &|path| self.lines(path));
        let mut out = Vec::new();
        for alternative in elements.alternatives() {
            let items = match alternative {
                Value::List(items) => items.clone(),
                other => vec![other.clone()],
            };
            for item in items {
                let mut inner = frame.clone();
                bind_locals(&mut inner.locals, &first.target, &item);
                out.extend(self.comprehension(elt, value, rest, &inner));
                if self.steps > MAX_STEPS {
                    return out;
                }
            }
        }
        out
    }

    fn dict_comprehension(&mut self, comp: &ast::ExprDictComp, frame: &Frame) -> Value {
        let Some(key) = &comp.key else {
            return Value::unknown("a dict comprehension of `**`");
        };
        let pairs = self.comprehension(key, Some(&comp.value), &comp.generators, frame);
        let mut entries = Vec::new();
        for pair in pairs {
            if let Value::List(mut pair) = pair
                && pair.len() == 2
            {
                let value = pair.pop().unwrap_or(Value::Const(Const::None));
                let key = pair.pop().unwrap_or(Value::Const(Const::None));
                entries.push((key, value));
            }
        }
        Value::Dict(entries)
    }

    fn subscript(&mut self, sub: &ast::ExprSubscript, frame: &Frame) -> Value {
        let base = self.eval(&sub.value, frame);
        if let Expr::Slice(_) = &*sub.slice {
            // A slice of a list is some of its items.
            return map1(&base, |base| match base {
                Value::List(_) | Value::Unknown(_) => base.clone(),
                _ => Value::unknown("a slice"),
            });
        }
        let index = self.eval(&sub.slice, frame);
        map2(&base, &index, item)
    }

    /// A name, in a frame: a comprehension's variable, else what the
    /// scope's facts and the call's argument give, else the enclosing
    /// scope's, else Python's own names and those `import *` brings.
    pub(crate) fn name(&mut self, name: &str, frame: &Frame) -> Value {
        self.name_at(name, frame, None)
    }

    /// A name, used at `at`: the bindings of its scope that reach the use,
    /// when some come before it.
    fn name_at(&mut self, name: &str, frame: &Frame, at: Option<TextSize>) -> Value {
        if let Some(value) = frame.locals.get(name) {
            return value.clone();
        }
        let program = self.program;
        let scope = &program.scopes[frame.scope];
        let arg = frame.args.get(name);
        let Some(facts) = scope.facts.get(name) else {
            if let Some(arg) = arg {
                return arg.clone();
            }
            return match scope.parent {
                Some(parent) => self.name(name, &Frame::bare(parent)),
                None => self.global(name, frame.scope),
            };
        };
        let memo = (frame.scope, name.to_string(), frame.id, at);
        if let Some(value) = self.memo.get(&memo) {
            return value.clone();
        }
        let busy = (frame.scope, name.to_string(), frame.id);
        if let Some((_, so_far)) = self.busy.iter().rev().find(|(key, _)| *key == busy) {
            return so_far
                .clone()
                .or_else(|| arg.cloned())
                .unwrap_or_else(|| Value::unknown(format!("`{name}` defined by itself")));
        }
        self.busy.push((busy, None));
        // A statement does not see a comprehension's variables.
        let mut outer = frame.clone();
        outer.locals.clear();
        let reaching = reaching(facts, frame.scope, at);
        let value = self.facts(name, &reaching, arg, &outer);
        self.busy.pop();
        self.memo.insert(memo, value.clone());
        value
    }

    /// What a name's facts give: any of its values, each grown by every
    /// growth.
    fn facts(
        &mut self,
        name: &str,
        facts: &[&(usize, Site, Fact<'a>)],
        arg: Option<&Value>,
        frame: &Frame,
    ) -> Value {
        let mut bases: Vec<Value> = arg.cloned().into_iter().collect();
        let mut grows = Vec::new();
        for (origin, _, fact) in facts.iter().copied() {
            let at = if *origin == frame.scope {
                frame.clone()
            } else {
                Frame::bare(*origin)
            };
            match fact {
                Fact::Assign(expr, path) => {
                    let value = self.eval(expr, &at);
                    bases.push(unpack(&value, path));
                }
                Fact::Iter(expr, path) => {
                    let value = self.eval(expr, &at);
                    let elements = elements(&value, &|path| self.lines(path));
                    let element = map1(&elements, |elements| match elements {
                        Value::List(items) => any(items.clone()),
                        other => other.clone(),
                    });
                    bases.push(unpack(&element, path));
                }
                Fact::Is(value) => bases.push(value.clone()),
                Fact::FromModule(module, attr) => bases.push(self.module_attribute(*module, attr)),
                Fact::Grow(grow) => grows.push((at, grow)),
                Fact::Pending(files, dotted) => {
                    self.wants.extend(files.iter().cloned());
                    bases.push(Value::unknown(format!("`{dotted}`, not yet read")));
                }
            }
        }
        if bases.is_empty() {
            bases.push(match self.program.scopes[frame.scope].parent {
                Some(parent) => self.name(name, &Frame::bare(parent)),
                None => self.global(name, frame.scope),
            });
        }
        let base = any(bases);
        if grows.is_empty() {
            return base;
        }
        map1(&base, |base| {
            let mut value = base.clone();
            for (at, grow) in &grows {
                // What the growth reads of the name is its value so far.
                if let Some((_, so_far)) = self.busy.last_mut() {
                    *so_far = Some(value.clone());
                }
                value = self.grow(value, grow, at);
            }
            value
        })
    }

    /// A value grown in place.
    fn grow(&mut self, value: Value, grow: &Grow<'a>, frame: &Frame) -> Value {
        match grow {
            Grow::Add(expr) => {
                let more = self.eval(expr, frame);
                map2(&value, &more, |left, right| {
                    binary(left, Operator::Add, right)
                })
            }
            Grow::Extend(expr) => {
                let more = self.eval(expr, frame);
                let more = elements(&more, &|path| self.lines(path));
                map2(&value, &more, |left, right| {
                    binary(left, Operator::Add, right)
                })
            }
            Grow::Append(expr) => {
                let more = self.eval(expr, frame);
                binary(&value, Operator::Add, &list(vec![more]))
            }
            Grow::Update(arguments) => {
                let more = self.call_args(arguments, frame);
                let more = super::calls::dict_of(&more);
                map2(&value, &more, |left, right| {
                    binary(left, Operator::BitOr, right)
                })
            }
            Grow::SetItem(key, item) | Grow::SetDefault(key, item) => {
                let key = self.eval(key, frame);
                let item = self.eval(item, frame);
                let only_new = matches!(grow, Grow::SetDefault(..));
                with_entry(value, key, item, only_new)
            }
            Grow::ItemExtend(key, item) | Grow::ItemAppend(key, item) => {
                let key = self.eval(key, frame);
                let mut item = self.eval(item, frame);
                if matches!(grow, Grow::ItemAppend(..)) {
                    item = list(vec![item]);
                } else {
                    item = elements(&item, &|path| self.lines(path));
                }
                grow_entry(value, &key, &item)
            }
        }
    }

    /// Names no scope binds: `__file__`, those `import *` brings, else
    /// Python's own.
    fn global(&mut self, name: &str, scope: usize) -> Value {
        let program = self.program;
        let module = program.scopes[scope].module;
        match name {
            "__file__" => return Value::Path(program.modules[module].0.clone()),
            "__name__" => return Value::Str("__main__".to_string()),
            _ => {}
        }
        let mut root = scope;
        while let Some(parent) = program.scopes[root].parent {
            root = parent;
        }
        for star in &program.scopes[root].stars {
            match star {
                Value::Module(other) => {
                    let scope = program.modules[*other].1;
                    if program.scopes[scope].facts.contains_key(name) {
                        return self.name(name, &Frame::bare(scope));
                    }
                }
                Value::Ext(dotted) => return Value::Ext(format!("{dotted}.{name}")),
                // A module not yet kept: its files, a line each.
                Value::Unknown(files) => {
                    self.wants.extend(files.lines().map(str::to_string));
                    return Value::unknown(format!("`{name}`, from a module not yet read"));
                }
                _ => {}
            }
        }
        Value::Ext(format!("builtins.{name}"))
    }

    /// An attribute of a value.
    pub(crate) fn attribute(&mut self, base: &Value, attr: &str) -> Value {
        map1(base, |base| match base {
            Value::Ext(dotted) => Value::Ext(format!("{dotted}.{attr}")),
            Value::Module(module) => self.module_attribute(*module, attr),
            Value::Path(path) => match attr {
                "parent" => Value::Path(parent(path)),
                "name" => Value::Str(path.rsplit('/').next().unwrap_or_default().to_string()),
                _ => Value::Method(Box::new(base.clone()), attr.to_string()),
            },
            Value::Unknown(_) => base.clone(),
            _ => Value::Method(Box::new(base.clone()), attr.to_string()),
        })
    }

    /// A name of a module of the sdist, or its submodule.
    fn module_attribute(&mut self, module: usize, attr: &str) -> Value {
        let program = self.program;
        let scope = program.modules[module].1;
        if program.scopes[scope].facts.contains_key(attr) || !program.scopes[scope].stars.is_empty()
        {
            return self.name(attr, &Frame::bare(scope));
        }
        match (program.submodule)(module, attr) {
            Ok(submodule) => Value::Module(submodule),
            Err(pending) if !pending.is_empty() => {
                self.wants.extend(pending);
                Value::unknown(format!("`{attr}`, a module not yet read"))
            }
            Err(_) => Value::unknown(format!("`{attr}` of a module of the sdist")),
        }
    }

    fn call_expr(&mut self, call: &ast::ExprCall, frame: &Frame) -> Value {
        let func = self.eval(&call.func, frame);
        let args = self.call_args(&call.arguments, frame);
        map1(&func, |func| self.call(func, &args))
    }

    /// A call's arguments: positional ones, starred ones spread, and
    /// keywords, `**` ones as a dict without a name.
    pub(crate) fn call_args(&mut self, arguments: &ast::Arguments, frame: &Frame) -> Args {
        let mut args = Args::default();
        for arg in &arguments.args {
            if let Expr::Starred(starred) = arg {
                let value = self.eval(&starred.value, frame);
                match elements(&value, &|path| self.lines(path)) {
                    Value::List(items) => args.positional.extend(items),
                    other => args.positional.push(other),
                }
            } else {
                args.positional.push(self.eval(arg, frame));
            }
        }
        for keyword in &arguments.keywords {
            let value = self.eval(&keyword.value, frame);
            args.keywords.push((
                keyword.arg.as_ref().map(|arg| arg.as_str().to_string()),
                value,
            ));
        }
        args
    }

    /// A call of a function of the sdist: its returns, its parameters
    /// bound to the arguments.
    pub(crate) fn call_function(&mut self, scope: usize, args: &Args) -> Value {
        if let Some((_, _, read)) = self
            .calls_read
            .iter()
            .find(|(function, known, _)| *function == scope && known == args)
        {
            return read
                .clone()
                .unwrap_or_else(|| Value::unknown("a function that calls itself"));
        }
        if self.calls >= MAX_CALLS {
            return Value::unknown("calls too deep");
        }
        self.calls_read.push((scope, args.clone(), None));
        let at = self.calls_read.len() - 1;
        let value = self.read_call(scope, args);
        self.calls_read[at].2 = Some(value.clone());
        value
    }

    /// A call's returns, read.
    fn read_call(&mut self, scope: usize, args: &Args) -> Value {
        let program = self.program;
        let function = &program.scopes[scope];
        let mut frame = Frame::bare(scope);
        self.frames += 1;
        frame.id = self.frames;
        if let Some(params) = function.params {
            let defaults = Frame::bare(function.parent.unwrap_or(scope));
            frame.args = self.bind_params(params, args, &defaults);
        }
        self.calls += 1;
        let returns: Vec<Value> = function
            .returns
            .iter()
            .map(|ret| ret.map_or(Value::Const(Const::None), |expr| self.eval(expr, &frame)))
            .collect();
        self.calls -= 1;
        if returns.is_empty() {
            Value::Const(Const::None)
        } else {
            any(returns)
        }
    }

    /// Parameters bound: positional arguments in order, the rest to
    /// `*args`, keywords by name, the rest to `**kwargs`, else defaults.
    fn bind_params(
        &mut self,
        params: &ast::Parameters,
        args: &Args,
        defaults: &Frame,
    ) -> BTreeMap<String, Value> {
        let mut bound = BTreeMap::new();
        let mut positional = args.positional.iter();
        for param in params.posonlyargs.iter().chain(&params.args) {
            if let Some(value) = positional.next() {
                bound.insert(param.parameter.name.as_str().to_string(), value.clone());
            }
        }
        if let Some(vararg) = &params.vararg {
            bound.insert(
                vararg.name.as_str().to_string(),
                list(positional.cloned().collect()),
            );
        }
        let mut rest = Vec::new();
        for (name, value) in &args.keywords {
            match name {
                Some(name) if params.find(name).is_some() => {
                    bound.insert(name.clone(), value.clone());
                }
                Some(name) => rest.push((Value::Str(name.clone()), value.clone())),
                None => merge_into(&mut rest, value),
            }
        }
        if let Some(kwarg) = &params.kwarg {
            bound.insert(kwarg.name.as_str().to_string(), Value::Dict(rest));
        }
        for param in params.iter_non_variadic_params() {
            let name = param.parameter.name.as_str();
            if !bound.contains_key(name) {
                let value = param.default.as_deref().map_or_else(
                    || Value::unknown(format!("no argument for `{name}`")),
                    |default| self.eval(default, defaults),
                );
                bound.insert(name.to_string(), value);
            }
        }
        bound
    }

    /// A file of the sdist, opened: one kept, or one to keep in another
    /// pass, or none.
    pub(crate) fn open(&mut self, path: &str) -> Value {
        if self.program.texts.contains_key(path) {
            Value::File(path.to_string())
        } else if self.program.listed.contains(path) {
            self.wants.insert(path.to_string());
            Value::unknown(format!("`{path}`, not yet read"))
        } else {
            Value::unknown(format!("no file `{path}` in the sdist"))
        }
    }

    /// A kept file's text.
    pub(crate) fn text(&self, path: &str) -> Option<&'a str> {
        self.program.texts.get(path).map(String::as_str)
    }

    /// A kept file's lines, with their ends, as iterating over it gives.
    pub(crate) fn lines(&self, path: &str) -> Value {
        match self.text(path) {
            Some(text) => list(
                text.split_inclusive('\n')
                    .map(|line| Value::Str(line.to_string()))
                    .collect(),
            ),
            None => Value::unknown(format!("`{path}` not read")),
        }
    }
}

/// The facts of a name that reach a use at `at` in `scope`: its growths,
/// and of its bindings there the latest before the use, and those before
/// it while it is in a block that does not hold the use; all of them when
/// none comes before, or the use is not placed.
fn reaching<'f, 'a>(
    facts: &'f [(usize, Site, Fact<'a>)],
    scope: usize,
    at: Option<TextSize>,
) -> Vec<&'f (usize, Site, Fact<'a>)> {
    let is_binding = |fact: &Fact<'_>| !matches!(fact, Fact::Grow(_));
    let Some(at) = at else {
        return facts.iter().collect();
    };
    let mut before: Vec<&(usize, Site, Fact<'a>)> = facts
        .iter()
        .filter(|(origin, site, fact)| *origin == scope && is_binding(fact) && site.at <= at)
        .collect();
    if before.is_empty() {
        return facts.iter().collect();
    }
    before.sort_by_key(|(_, site, _)| std::cmp::Reverse(site.at));
    let mut reaching = Vec::new();
    for fact in before {
        reaching.push(fact);
        if fact.1.dominates(at) {
            break;
        }
    }
    reaching.extend(facts.iter().filter(|(_, _, fact)| !is_binding(fact)));
    reaching
}

/// A call's arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Args {
    pub positional: Vec<Value>,
    /// Keywords; `None` for `**value`.
    pub keywords: Vec<(Option<String>, Value)>,
}

impl Args {
    /// A keyword's value.
    pub(crate) fn keyword(&self, name: &str) -> Option<&Value> {
        self.keywords
            .iter()
            .find(|(key, _)| key.as_deref() == Some(name))
            .map(|(_, value)| value)
    }

    /// The `index`th positional argument, or the keyword `name`.
    pub(crate) fn get(&self, index: usize, name: &str) -> Option<&Value> {
        self.positional.get(index).or_else(|| self.keyword(name))
    }
}

/// Whether a value may be true.
fn is_truthy(value: &Value) -> bool {
    !value.is_falsy() && !matches!(value, Value::Unknown(_) | Value::Const(Const::None))
}

/// A value's text, when it is a string or a number.
pub(crate) fn text(value: &Value) -> Option<String> {
    match value {
        Value::Str(text) => Some(text.clone()),
        Value::Int(number) => Some(number.to_string()),
        Value::Path(path) => Some(path.clone()),
        Value::Const(Const::None) => Some("None".to_string()),
        Value::Const(Const::True) => Some("True".to_string()),
        Value::Const(Const::False) => Some("False".to_string()),
        _ => None,
    }
}

/// Two strings joined, each alternative.
fn concat(left: &Value, right: &Value) -> Value {
    map2(left, right, |left, right| match (left, right) {
        (Value::Str(left), Value::Str(right)) => string(format!("{left}{right}")),
        (Value::Unknown(_), _) => left.clone(),
        (_, Value::Unknown(_)) => right.clone(),
        _ => Value::unknown("a string of values not known"),
    })
}

/// `left op right`, for alternatives that are not unions.
pub(crate) fn binary(left: &Value, op: Operator, right: &Value) -> Value {
    match (op, left, right) {
        (Operator::Add, Value::Str(_), Value::Str(_)) => concat(left, right),
        (Operator::Add, Value::Int(a), Value::Int(b)) => a
            .checked_add(*b)
            .map_or_else(|| Value::unknown("a large number"), Value::Int),
        (Operator::Add | Operator::BitOr, Value::List(a), Value::List(b)) => {
            list(a.iter().chain(b).cloned().collect())
        }
        // What is not known, or a backend's hook, stays an item.
        (
            Operator::Add | Operator::BitOr,
            Value::List(a),
            other @ (Value::Unknown(_) | Value::Backend(_)),
        ) => list(a.iter().cloned().chain([other.clone()]).collect()),
        (
            Operator::Add | Operator::BitOr,
            other @ (Value::Unknown(_) | Value::Backend(_)),
            Value::List(b),
        ) => list(
            [other.clone()]
                .into_iter()
                .chain(b.iter().cloned())
                .collect(),
        ),
        (Operator::BitOr | Operator::Add, Value::Dict(a), Value::Dict(b)) => {
            Value::Dict(a.iter().chain(b).cloned().collect())
        }
        (Operator::Div, Value::Path(base), Value::Str(more) | Value::Path(more)) => {
            join_path(base, more)
                .map_or_else(|| Value::unknown("a path outside the sdist"), Value::Path)
        }
        (Operator::Mod, Value::Str(format), args) => super::calls::percent(format, args),
        (Operator::Mult, Value::List(_), Value::Int(_)) | (_, Value::Unknown(_), _) => left.clone(),
        (_, _, Value::Unknown(_)) => right.clone(),
        _ => Value::unknown("an operation not read"),
    }
}

/// An item of a value: a dict's entries of a key, a list's item.
fn item(base: &Value, index: &Value) -> Value {
    match (base, index) {
        (Value::Dict(entries), Value::Str(_) | Value::Int(_)) => {
            let found: Vec<Value> = entries
                .iter()
                .filter(|(key, _)| key == index)
                .map(|(_, value)| value.clone())
                .collect();
            if found.is_empty() {
                Value::unknown(format!(
                    "no key {} in a dict",
                    super::value::describe(index)
                ))
            } else {
                any(found)
            }
        }
        (Value::List(items), Value::Int(number)) => {
            let at = if *number < 0 {
                usize::try_from(number.unsigned_abs())
                    .ok()
                    .and_then(|back| items.len().checked_sub(back))
            } else {
                usize::try_from(*number).ok()
            };
            at.and_then(|at| items.get(at))
                .cloned()
                .unwrap_or_else(|| Value::unknown("an index out of a list"))
        }
        (Value::Dict(entries), Value::Unknown(_)) => any(entries
            .iter()
            .map(|(_, value)| value.clone())
            .collect::<Vec<_>>()),
        (Value::List(items), Value::Unknown(_)) => any(items.clone()),
        (Value::Unknown(_), _) => base.clone(),
        (_, Value::Unknown(_)) => index.clone(),
        _ => Value::unknown("an item not read"),
    }
}

/// A dict with one more entry, or with none when `only_new` and it has
/// the key; another value is not grown.
fn with_entry(value: Value, key: Value, item: Value, only_new: bool) -> Value {
    match value {
        Value::Dict(mut entries) => {
            if !(only_new && entries.iter().any(|(found, _)| *found == key)) {
                entries.push((key, item));
            }
            Value::Dict(entries)
        }
        other => other,
    }
}

/// A dict whose entries of a key are grown by `item`, or that has a new
/// one; another value is not grown.
fn grow_entry(value: Value, key: &Value, item: &Value) -> Value {
    match value {
        Value::Dict(mut entries) => {
            let mut found = false;
            for (_, entry) in entries.iter_mut().filter(|(found, _)| found == key) {
                found = true;
                *entry = map2(entry, item, |left, right| {
                    binary(left, Operator::Add, right)
                });
            }
            if !found {
                entries.push((key.clone(), item.clone()));
            }
            Value::Dict(entries)
        }
        other => other,
    }
}

/// A dict's entries merged into others; a value not a dict is an entry
/// not known.
pub(crate) fn merge_into(entries: &mut Vec<(Value, Value)>, value: &Value) {
    for alternative in value.alternatives() {
        match alternative {
            Value::Dict(more) => entries.extend(more.iter().cloned()),
            other => entries.push((Value::unknown("`**` of a value not known"), other.clone())),
        }
    }
}

/// The item of a value at `path`, for an unpacking assignment.
fn unpack(value: &Value, path: &[usize]) -> Value {
    path.iter().fold(value.clone(), |value, index| {
        map1(&value, |value| match value {
            Value::List(items) => items
                .get(*index)
                .cloned()
                .unwrap_or_else(|| Value::unknown("unpacking")),
            Value::Unknown(_) => value.clone(),
            _ => Value::unknown("unpacking a value not read"),
        })
    })
}

/// A comprehension's variables bound to an element.
fn bind_locals(locals: &mut BTreeMap<String, Value>, target: &Expr, value: &Value) {
    match target {
        Expr::Name(name) => {
            locals.insert(name.id.as_str().to_string(), value.clone());
        }
        Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. }) => {
            for (index, elt) in elts.iter().enumerate() {
                bind_locals(locals, elt, &unpack(value, &[index]));
            }
        }
        _ => {}
    }
}
