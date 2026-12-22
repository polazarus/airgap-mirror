"""An independent reading of sdists' declarations, by the rules of DESIGN §7.3 (H15).

Parses only: tarfile, email, tomllib, configparser. Writes {filename: {build, deps, readable}}.
"""
import configparser, email.parser, json, os, re, sys, tarfile, tomllib

DEFAULT = 'setuptools>=40.8.0'

def members(path):
    name = os.path.basename(path)
    stem = name[:-7]
    t = tarfile.open(path)
    found = {}
    for m in t.getmembers():
        parts = [p for p in m.name.split('/') if p not in ('', '.')]
        if m.isfile() and len(parts) == 2 and parts[1] in ('PKG-INFO', 'pyproject.toml', 'setup.cfg', 'setup.py'):
            found.setdefault(parts[0], {})[parts[1]] = t.extractfile(m).read().decode('utf-8')
    if stem in found:
        return found[stem]
    if len(found) == 1:
        return next(iter(found.values()))
    if not found:
        return {}
    raise ValueError('several tops')

def code_names(text, word):
    return any(word in line.split('#', 1)[0] for line in (text or '').splitlines())

def list_semi(value):
    if value.strip().startswith('file:'):
        raise ValueError('file:')
    items = value.splitlines() if '\n' in value else value.split(';')
    return [i.strip() for i in items if i.strip() and not i.strip().startswith('#')]

def with_extra(req, extra):
    if ';' in req and req.split(';', 1)[1].strip():
        r, m = req.split(';', 1)
        return f'{r.strip()}; ({m.strip()}) and extra == "{extra}"'
    return f'{req.rstrip("; ")}; extra == "{extra}"'

def read(files):
    try:
        pp = tomllib.loads(files['pyproject.toml']) if 'pyproject.toml' in files else {}
    except tomllib.TOMLDecodeError:
        pp = {}
    cfg = configparser.ConfigParser()
    try:
        if 'setup.cfg' in files:
            cfg.read_string(files['setup.cfg'])
    except configparser.Error:
        cfg = configparser.ConfigParser()
    bs = pp.get('build-system')
    backend = (bs or {}).get('build-backend', 'setuptools.build_meta:__legacy__')
    module = backend.split(':')[0].strip()
    project = pp.get('project')
    dynamic = set((project or {}).get('dynamic', []))
    spy = files.get('setup.py')
    # dependencies
    deps = None
    pkg = email.parser.Parser().parsestr(files['PKG-INFO']) if 'PKG-INFO' in files else None
    mv = tuple(int(x) for x in (pkg['Metadata-Version'] or '0.0').split('.')[:2]) if pkg else (0, 0)
    dyn = {d.lower() for d in (pkg.get_all('Dynamic') or [])} if pkg else set()
    if pkg and mv >= (2, 2) and not dyn & {'requires-dist', 'provides-extra'}:
        deps = pkg.get_all('Requires-Dist') or []
    elif project is not None and not dynamic & {'dependencies', 'optional-dependencies'}:
        deps = list(project.get('dependencies', []))
        for extra, reqs in project.get('optional-dependencies', {}).items():
            deps += [with_extra(r, extra) for r in reqs]
    elif (module == 'setuptools.build_meta' and not code_names(spy, 'install_requires')
          and not code_names(spy, 'extras_require') and not dynamic & {'dependencies', 'optional-dependencies'}):
        try:
            deps = list_semi(cfg.get('options', 'install_requires')) if cfg.has_option('options', 'install_requires') else []
            if cfg.has_section('options.extras_require'):
                for extra, value in cfg.items('options.extras_require'):
                    deps += [with_extra(r, extra) for r in list_semi(value)]
        except ValueError:
            deps = None
    # build requirements
    build = list(bs.get('requires', [])) if bs is not None else [DEFAULT]
    if bs is None or 'backend-path' not in bs:
        tool = pp.get('tool', {})
        if module in ('setuptools.build_meta', 'pbr.build'):
            if cfg.has_option('options', 'setup_requires'):
                try:
                    build += list_semi(cfg.get('options', 'setup_requires'))
                except ValueError:
                    pass
        elif module == 'hatchling.build':
            hb = tool.get('hatch', {}).get('build', {})
            tables, hooks = [], []
            for t in (hb, hb.get('targets', {}).get('wheel')):
                if isinstance(t, dict):
                    tables.append(t)
                    hooks += [(k, v) for k, v in t.get('hooks', {}).items() if isinstance(v, dict)]
            tables += [v for _, v in hooks]
            for t in tables:
                build += t.get('dependencies', [])
                if t.get('require-runtime-dependencies') is True:
                    build += (project or {}).get('dependencies', [])
                for feature in t.get('require-runtime-features', []):
                    build += (project or {}).get('optional-dependencies', {}).get(feature, [])
            if any(k == 'scikit-build' for k, _ in hooks):
                build += ['cmake', 'ninja']
        elif module in ('flit_core.buildapi', 'flit.buildapi'):
            if dynamic & {'version', 'description'}:
                build += (project or {}).get('dependencies', [])
        elif module == 'maturin':
            build += ['puccinialin'] + (['cffi'] if tool.get('maturin', {}).get('bindings') == 'cffi' else [])
        elif module == 'mesonpy':
            build += ['ninja', 'patchelf; sys_platform == "linux"']
        elif module in ('scikit_build_core.build', 'py_build_cmake.build'):
            build += ['cmake', 'ninja']
        elif module == 'pdm.backend':
            if tool.get('pdm', {}).get('build', {}).get('run-setuptools') is True:
                build.append(DEFAULT)
    return {'backend': backend, 'build': build, 'deps': deps}

out = {}
for name in sorted(os.listdir(sys.argv[1])):
    try:
        out[name] = read(members(os.path.join(sys.argv[1], name)))
    except Exception as error:
        out[name] = {'error': str(error)}
json.dump(out, open(sys.argv[2], 'w'), indent=1, sort_keys=True)
backends = {}
for r in out.values():
    backends[r.get('backend', 'error')] = backends.get(r.get('backend', 'error'), 0) + 1
print(len(out), 'read;', sum(1 for r in out.values() if r.get('deps') is not None), 'with static dependencies')
print(sorted(backends.items(), key=lambda x: -x[1]))
