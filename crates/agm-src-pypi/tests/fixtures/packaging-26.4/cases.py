import json, sys, itertools
import packaging
from packaging.version import Version, InvalidVersion
from packaging.specifiers import Specifier, SpecifierSet, InvalidSpecifier
from packaging.markers import Marker, InvalidMarker, UndefinedComparison, UndefinedEnvironmentName
from packaging.requirements import Requirement, InvalidRequirement

fixtures, out = sys.argv[1], sys.argv[2]
real = set()
for p in ("simple-idna.json", "simple-six.json", "simple-pluggy.json"):
    real.update(json.load(open(f"{fixtures}/{p}"))["versions"])
edge = """1.0 1.0.0 v1.0 V1.0 1.1RC1 1.0rc 1.0c1 1.0C 1.0alpha 1.0beta.2 1.0preview-3 1.0pre_4 1.0a. 1.0a- 1.0.a 1.0-a1 1.0_a1 1.0a1-1
1.0a1.post1.dev1 1.0.post.dev 1.0-post 1.0post 1.0.post-1 1.0-r 1.0rev 1.0r1 1.0-1 1.0_1 1.0.1-1 1.0- 1.0-dev 1.0dev 1.0.dev-1 1.0dev.1
1!1.0+local.7-x 1!1 v1!1 0!0 00 09000 0.0 1.0.0.0.0 1.0+1.2.abc 1.0+abc.5 1.0+5 1.0+ABC 1.0+a_b-c.d 1.0+ 1.0+.a 1.0+a. 1..0 1. .1 1.0.*
1.0.dev1.post1 1.0a1b1 1.0dev1dev 1.0post1post2 1.0 a1 a1 1! !1 1.0+é 1,0 18446744073709551615 18446744073709551616 1.0.post18446744073709551616
1.0rc1.dev456 1.0b2.post345.dev456 1.dev0 2013.10 2014.04 1!2.0 1.0.15 1.1.dev1 1.0.post456.dev34 1.0a12 1.0a2.dev456 3.12 3.12.4 3.12.4rc1 3.13.0a1
2.2 2.2.0 2.2.post3 2.2.0.post3 2.3 2.2a1 2.2.0a1 2.2+x 2.2.0+x 2.1.9 3.0 3.0.dev1 1.4.5 1.4.5a4 1.4.5.0 1.4.5.0.1 1.4.6 1.5 1.7 1.7.0 1.7.1 1.7.0.post1 1.7.0.post3 1.7+local 1.7rc1 1.7b1 1.6.post1""".split()
edge += ["1.0 a1", " 1.0\n", "\t1.0\x0b", "", "1.0 "]
versions = []
edge_norm = []
for t in edge:
    try: edge_norm.append(str(Version(t)))
    except InvalidVersion: pass
for text in sorted(set(edge) | real):
    try: versions.append([text, str(Version(text))])
    except InvalidVersion: versions.append([text, None])
valid = sorted({v for _, v in versions if v}, key=lambda v: (Version(v), v))
order = []
for v in valid:
    if order and Version(order[-1][0]) == Version(v): order[-1].append(v)
    else: order.append([v])
specs = """~=2.2 ~=1.4.5 ~=2.2.post3 ~=1.4.5a4 ~=2.2.0 ~=1.4.5.0 ~=1 ~=1.0.* ~=1.0+x ==2.2 ==2.2.0 ==2.2.* ==2.* ==2.2.0.* ==2.2a1 ==2.2a1.* ==2.2.post3.* ==2.2.dev1.* ==2.2+x ==2.2+x.* ==1.7+local
!=2.2 !=2.2.* !=2.2+x !=2.2.post3 >=2.2 >=2.2a1 >=2.2.* >=2.2+x <=2.2 <=2.2.post3 <2.2 <2.2a1 <2.2.post3 >2.2 >2.2.post3 >2.2a1 >1.7 >1.7.post2 <1.7 <1.7rc1 ===2.2 ===2.2.0 ===foobar ===2.2+X
== 2.2 >= 2.2a1 =2.2 =>2.2 == >= ===""".split("\n")
specs = [s for line in specs for s in line.split(" ") if s] + ["== 2.2", ">= 2.2a1", "~= 2.2, != 2.2.3", ">=2.2,", ">=2.2,,<3", ",", ""]
probe = sorted({v for _, v in versions if v and v in set(edge_norm) and all(int(n) < 2**64 for n in __import__("re").findall(r"[0-9]+", v))}, key=lambda v: (Version(v), v))
specifiers, contains, filters = [], [], []
for s in specs:
    try: ss = SpecifierSet(s)
    except InvalidSpecifier:
        specifiers.append([s, False]); continue
    specifiers.append([s, True])
    contains.append([s, "".join("1" if ss.contains(v, prereleases=True) else "0" for v in probe)])
    filters.append([s, [str(v) for v in ss.filter(probe)]])
envs = {
 "linux": dict(implementation_name="cpython", implementation_version="3.12.4", os_name="posix", platform_machine="x86_64", platform_release="6.12.0-amd64", platform_system="Linux", platform_version="#1 SMP PREEMPT_DYNAMIC Debian 6.12.1-1", python_full_version="3.12.4", platform_python_implementation="CPython", python_version="3.12", sys_platform="linux", extra=["security"]),
 "mac": dict(implementation_name="cpython", implementation_version="3.9.6", os_name="posix", platform_machine="arm64", platform_release="23.5.0", platform_system="Darwin", platform_version="Darwin Kernel Version 23.5.0: Wed May  1 20:12:58 PDT 2024; root:xnu-10063.121.3~5/RELEASE_ARM64_T6000", python_full_version="3.9.6", platform_python_implementation="CPython", python_version="3.9", sys_platform="darwin", extra=[]),
}
fields = ["os.name", "python_implementation", "python_version", "python_full_version", "platform_release", "platform_version", "sys_platform", "platform_machine", "implementation_version", "extra"]
ops = ["==", "!=", "<", "<=", ">", ">=", "~=", "===", "in", "not in"]
values = ["3.9", "3.12.*", "3", "3.12.4rc1", "linux", "23.5.0", "SMP", "Security", "", "CPython"]
markers = []
for f, o, v in itertools.product(fields, ops, values):
    for text in (f'{f} {o} "{v}"', f'"{v}" {o} {f}'):
        try: m = Marker(text)
        except InvalidMarker:
            markers.append([text, None, None]); continue
        for name, env in envs.items():
            try: markers.append([text, name, bool(m.evaluate(dict(env, extra=frozenset(env["extra"]))))])
            except (UndefinedComparison, UndefinedEnvironmentName, InvalidVersion) as e: pass
reqs = []
for text in ["A", "A.B-C_D", "name>=3,", "name@http://foo.com", "name [fred,bar] @ http://foo.com ; python_version=='2.7'", "name[quux, strange];python_version<'2.7' and platform_version=='2'",
  "name (>=1.0, <2)", "name[]", "name[a,]", "name @ foo.com", "name @ http://foo.com;os_name=='a'", "name>=1.0;os_name=='a'", "name ; ", "na me", "name ~= 1", "-name", "name==1.0;", "name; os.name == 'posix'",
  "name; python_implementation == 'CPython'", "name; '3.4' < python_version < '3.9'", "name; 'a' == 'b'", "name; os_name == sys_platform", "name===foo", "name ==1.0.*", "name==1.0.dev1.*", "name>=1.0+x", "name>=1.0 extra"]:
    try: Requirement(text); reqs.append([text, True])
    except InvalidRequirement: reqs.append([text, False])
doc = dict(packaging=packaging.__version__, environments=envs, probe=probe, versions=versions, order=order, specifiers=specifiers, contains=contains, filters=filters, markers=markers, requirements=reqs)
with open(out, "w") as f:
    f.write("{\n")
    keys = list(doc)
    for i, k in enumerate(keys):
        v = doc[k]
        f.write(json.dumps(k) + ": ")
        if isinstance(v, list):
            f.write("[\n" + ",\n".join(json.dumps(x, ensure_ascii=True) for x in v) + "\n]")
        else:
            f.write(json.dumps(v, ensure_ascii=True))
        f.write(",\n" if i + 1 < len(keys) else "\n")
    f.write("}\n")
print(len(versions), len(order), len(specifiers), len(contains), len(markers), len(reqs))
