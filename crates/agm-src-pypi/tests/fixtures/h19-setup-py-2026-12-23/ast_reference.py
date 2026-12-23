"""What setup.py states of setup_requires and install_requires, found with
Python's own parser (`ast`), never running it (H19).

Written apart from agm's reader, and simpler: in each `setup()` call, the
keyword's expression, a `**` dict literal or `dict(...)` of it, and for each
name it uses every assignment, `append`, `extend`, `insert` and `+=` of
that name anywhere in the file, each dict entry by its key, and the returns
of a function of the file it calls; the strings found there that look like
requirements. Tests, f-strings, `.format()`, files and other modules are
not followed, so agm's reading is to find a superset of this.

Writes {filename: {setup_requires, install_requires, static}}, `static`
when PKG-INFO 2.2 or later or [project] states the dependencies first.
"""
import ast, email.parser, json, os, re, sys, tarfile, tomllib

KEYWORDS = ('setup_requires', 'install_requires')
REQUIREMENT = re.compile(r'^[A-Za-z0-9][A-Za-z0-9._-]*\s*(\[[^\]]*\])?\s*([<>=!~;@ (].*)?$')


def top_files(path):
    stem = os.path.basename(path)[:-7]
    t = tarfile.open(path)
    found = {}
    for m in t.getmembers():
        parts = [p for p in m.name.split('/') if p not in ('', '.')]
        if m.isfile() and len(parts) == 2 and parts[1] in ('PKG-INFO', 'pyproject.toml', 'setup.py'):
            found.setdefault(parts[0], {})[parts[1]] = t.extractfile(m).read().decode('utf-8', 'replace')
    if stem in found:
        return found[stem]
    return next(iter(found.values())) if len(found) == 1 else {}


class Reader:
    def __init__(self, tree):
        self.assigned, self.grown, self.items, self.functions = {}, {}, {}, {}
        for node in ast.walk(tree):
            if isinstance(node, (ast.Assign, ast.AnnAssign)):
                targets = node.targets if isinstance(node, ast.Assign) else [node.target]
                for target in targets:
                    if node.value is None:
                        continue
                    if isinstance(target, ast.Name):
                        self.assigned.setdefault(target.id, []).append(node.value)
                    elif isinstance(target, ast.Subscript) and isinstance(target.value, ast.Name):
                        self.items.setdefault(target.value.id, []).append((target.slice, node.value))
            elif isinstance(node, ast.AugAssign) and isinstance(node.target, ast.Name):
                self.grown.setdefault(node.target.id, []).append(node.value)
            elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) \
                    and isinstance(node.func.value, ast.Name) and node.args \
                    and node.func.attr in ('append', 'extend', 'insert'):
                self.grown.setdefault(node.func.value.id, []).append(node.args[-1])
            elif isinstance(node, ast.FunctionDef):
                self.functions[node.name] = [n.value for n in ast.walk(node)
                                             if isinstance(n, ast.Return) and n.value is not None]

    def strings(self, node, seen):
        """The requirement-like strings an expression may give."""
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            return [node.value] if REQUIREMENT.match(node.value.strip()) else []
        if isinstance(node, (ast.List, ast.Tuple, ast.Set)):
            return [s for e in node.elts for s in self.strings(e, seen)]
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
            return self.strings(node.left, seen) + self.strings(node.right, seen)
        if isinstance(node, ast.IfExp):
            return self.strings(node.body, seen) + self.strings(node.orelse, seen)
        if isinstance(node, ast.Starred):
            return self.strings(node.value, seen)
        if isinstance(node, ast.Name):
            if node.id in seen:
                return []
            seen = seen | {node.id}
            values = self.assigned.get(node.id, []) + self.grown.get(node.id, [])
            return [s for v in values for s in self.strings(v, seen)]
        if isinstance(node, ast.Subscript) and isinstance(node.value, ast.Name) \
                and isinstance(node.slice, ast.Constant):
            return self.entry(node.value.id, node.slice.value, seen)
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id in self.functions:
            if node.func.id in seen:
                return []
            seen = seen | {node.func.id}
            return [s for r in self.functions[node.func.id] for s in self.strings(r, seen)]
        return []

    def entry(self, name, key, seen):
        """A dict's entry: from its literal, `dict(...)` or an item set."""
        found = []
        for value in self.assigned.get(name, []):
            for k, v in self.pairs(value):
                if k == key:
                    found += self.strings(v, seen | {name})
        for k, v in self.items.get(name, []):
            if isinstance(k, ast.Constant) and k.value == key:
                found += self.strings(v, seen | {name})
        return found

    def pairs(self, node):
        if isinstance(node, ast.Dict):
            return [(k.value, v) for k, v in zip(node.keys, node.values)
                    if isinstance(k, ast.Constant)]
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == 'dict':
            return [(k.arg, k.value) for k in node.keywords if k.arg]
        return []

    def setup_keywords(self, tree):
        found = {key: [] for key in KEYWORDS}
        for node in ast.walk(tree):
            if not (isinstance(node, ast.Call) and (
                    (isinstance(node.func, ast.Name) and node.func.id == 'setup')
                    or (isinstance(node.func, ast.Attribute) and node.func.attr == 'setup'))):
                continue
            for keyword in node.keywords:
                if keyword.arg in KEYWORDS:
                    found[keyword.arg] += self.strings(keyword.value, frozenset())
                elif keyword.arg is None:
                    for key in KEYWORDS:
                        if isinstance(keyword.value, ast.Name):
                            found[key] += self.entry(keyword.value.id, key, frozenset())
                        for k, v in self.pairs(keyword.value):
                            if k == key:
                                found[key] += self.strings(v, frozenset())
        return found


def static(files):
    if 'PKG-INFO' in files:
        pkg = email.parser.Parser().parsestr(files['PKG-INFO'])
        version = tuple(int(x) for x in (pkg['Metadata-Version'] or '0.0').split('.')[:2])
        dynamic = {d.lower() for d in (pkg.get_all('Dynamic') or [])}
        if version >= (2, 2) and not dynamic & {'requires-dist', 'provides-extra'}:
            return True
    try:
        project = tomllib.loads(files.get('pyproject.toml', '')).get('project')
    except tomllib.TOMLDecodeError:
        project = None
    return project is not None and 'dependencies' not in project.get('dynamic', [])


out = {}
for name in sorted(os.listdir(sys.argv[1])):
    files = top_files(os.path.join(sys.argv[1], name))
    if 'setup.py' not in files:
        continue
    try:
        tree = ast.parse(files['setup.py'])
    except SyntaxError:
        continue
    found = Reader(tree).setup_keywords(tree)
    found = {key: sorted(set(values)) for key, values in found.items()}
    found['static'] = static(files)
    out[name] = found
json.dump(out, open(sys.argv[2], 'w'), indent=1, sort_keys=True)
print(len(out), 'setup.py read;',
      sum(1 for r in out.values() if r['setup_requires']), 'with setup_requires,',
      sum(1 for r in out.values() if r['install_requires']), 'with install_requires')
