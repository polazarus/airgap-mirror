"""Record the closure of pins for H5: the pages and .metadata files the
rule reads, cut, and what the rule selects per target, with packaging.

Usage: record.py <download-dir> <fixture-dir>
"""
import hashlib, json, os, sys, urllib.request
from packaging.requirements import Requirement
from packaging.specifiers import SpecifierSet
from packaging.version import Version, InvalidVersion
from packaging.utils import canonicalize_name, parse_wheel_filename, parse_sdist_filename
from packaging.tags import cpython_tags, compatible_tags
from packaging.metadata import Metadata

DL, OUT = sys.argv[1], sys.argv[2]
PINS = ["requests>=2.31", "click>=8.1"]
DENY = {"all", "dev", "doc", "docs", "test", "tests", "testing"}
# (name, python, platforms for tags, marker environment)
TARGETS = [
    ("cp312-manylinux_2_28_x86_64", (3, 12),
     [f"manylinux_2_{m}_x86_64" for m in range(28, 4, -1)] + ["manylinux2014_x86_64", "manylinux2010_x86_64", "manylinux1_x86_64", "linux_x86_64"],
     dict(os_name="posix", sys_platform="linux", platform_machine="x86_64", platform_system="Linux")),
    ("cp313-macosx_14_0_arm64", (3, 13),
     [f"macosx_{v}_0_{a}" for v in range(14, 10, -1) for a in ("arm64", "universal2")] + [f"macosx_10_{m}_universal2" for m in range(16, 3, -1)],
     dict(os_name="posix", sys_platform="darwin", platform_machine="arm64", platform_system="Darwin")),
    ("cp312-win_amd64", (3, 12), ["win_amd64"],
     dict(os_name="nt", sys_platform="win32", platform_machine="AMD64", platform_system="Windows")),
]


def get(url, name):
    path = os.path.join(DL, name)
    if not os.path.exists(path):
        req = urllib.request.Request(url, headers={"Accept-Encoding": "identity"})
        with urllib.request.urlopen(req) as r, open(path, "wb") as f:
            f.write(r.read())
    return open(path, "rb").read()


pages, metas = {}, {}


def page(project):
    if project not in pages:
        body = get(f"https://pypi.org/simple/{project}/?format=application/vnd.pypi.simple.v1+json", f"page-{project}.json")
        pages[project] = json.loads(body)
    return pages[project]


def file_version(f, project):
    name = f["filename"]
    try:
        if name.endswith(".whl"):
            n, v, _, tags = parse_wheel_filename(name)
            return (v, tags) if n == project else None
        n, v = parse_sdist_filename(name)
        return (v, None) if n == project else None
    except Exception:
        return None


def envs(target):
    _, (major, minor), _, env = target
    for patch in (0, 99):
        e = dict(env, python_version=f"{major}.{minor}", python_full_version=f"{major}.{minor}.{patch}",
                 implementation_name="cpython", implementation_version=f"{major}.{minor}.{patch}",
                 platform_python_implementation="CPython", platform_release="", platform_version="")
        yield e


def holds(marker, target, extras):
    if marker is None:
        return True
    return any(marker.evaluate(dict(e, extra=x)) for e in envs(target) for x in (extras or {""}))


def python_ok(rp, target):
    if not rp:
        return True
    major, minor = target[1]
    spec = SpecifierSet(rp)
    return any(Version(f"{major}.{minor}.{p}") in spec for p in range(41))


def eligible(f, project, target, exact):
    fv = file_version(f, project)
    if fv is None or (f.get("yanked") and not exact):
        return None
    if not python_ok(f.get("requires-python"), target):
        return None
    v, tags = fv
    if tags is not None:
        supported = set(str(t) for t in cpython_tags(target[1], platforms=target[2])) | set(
            str(t) for t in compatible_tags(target[1], f"cp{target[1][0]}{target[1][1]}", target[2]))
        if not any(str(t) in supported for t in tags):
            return None
    return v


def choose(req, target):
    project = canonicalize_name(req.name)
    exact = any(s.operator in ("==", "===") for s in req.specifier) and len(req.specifier) == 1
    files = [f for f in page(project)["files"]]
    candidates = sorted({v for f in files if (v := eligible(f, project, target, exact)) is not None})
    matched = list(req.specifier.filter(candidates))
    if not matched:
        return project, None, []
    v = max(matched)
    fits = [f for f in files if eligible(f, project, target, exact) == v]
    return project, v, fits


def metadata(project, v, fits):
    wheels = [f for f in fits if f["filename"].endswith(".whl") and f.get("core-metadata")]
    if not wheels:
        wheels = [f for f in page(project)["files"] if f["filename"].endswith(".whl") and f.get("core-metadata")
                  and file_version(f, project) and file_version(f, project)[0] == v]
    if not wheels:
        return None
    f = wheels[0]
    sha = f["core-metadata"]["sha256"]
    body = get(f["url"] + ".metadata", f"meta-{sha}")
    assert hashlib.sha256(body).hexdigest() == sha
    metas[sha] = body
    return Metadata.from_email(body, validate=False)


def closure(target):
    selected, notes = {}, []
    nodes = {}
    queue = [(Requirement(p), set()) for p in PINS]
    while queue:
        req, parent_extras = queue.pop(0)
        if not holds(req.marker, target, parent_extras):
            continue
        project, v, fits = choose(req, target)
        if v is None:
            notes.append(f"no version of {req} fits")
            continue
        selected.setdefault(project, set()).add(str(v))
        md = metadata(project, v, fits)
        provided = {canonicalize_name(x) for x in (md.provides_extra or [])} if md else set()
        extras = (provided - DENY) | {canonicalize_name(x) for x in req.extras}
        key = (project, str(v))
        if key in nodes and extras <= nodes[key]:
            continue
        nodes[key] = nodes.get(key, set()) | extras
        if md is None:
            notes.append(f"{project} {v}: no wheel metadata")
            continue
        for dep in md.requires_dist or []:
            queue.append((dep, nodes[key]))
    return {p: sorted(vs, key=Version) for p, vs in sorted(selected.items())}, notes


expected = {}
for target in TARGETS:
    sel, notes = closure(target)
    expected[target[0]] = {"selected": sel, "notes": notes}

os.makedirs(os.path.join(OUT, "pages"), exist_ok=True)
os.makedirs(os.path.join(OUT, "metadata"), exist_ok=True)
chosen = {}
for t in expected.values():
    for p, vs in t["selected"].items():
        chosen.setdefault(p, set()).update(Version(v) for v in vs)
for project, data in sorted(pages.items()):
    versions = sorted({fv[0] for f in data["files"] if (fv := file_version(f, project))})
    low = min(chosen.get(project, {versions[-1]}))
    keep = {v for v in versions if v >= low} | set([v for v in versions if v < low][-2:])
    files, others = [], {}
    for f in data["files"]:
        fv = file_version(f, project)
        if not fv or fv[0] not in keep:
            continue
        fitting = fv[1] is None or any(eligible(f, project, t, True) is not None for t in TARGETS)
        if not fitting:
            others[fv[0]] = others.get(fv[0], 0) + 1
            if others[fv[0]] > 2:
                continue
        files.append(f)
    data = dict(data, files=files)
    with open(os.path.join(OUT, "pages", f"{project}.json"), "w") as f:
        json.dump(data, f, separators=(",", ":"), sort_keys=True)
for sha, body in sorted(metas.items()):
    with open(os.path.join(OUT, "metadata", sha), "wb") as f:
        f.write(body)
with open(os.path.join(OUT, "expected.json"), "w") as f:
    json.dump({"pins": PINS, "deny": sorted(DENY), "targets": expected}, f, indent=1, sort_keys=True)
    f.write("\n")
print(json.dumps(expected, indent=1))
