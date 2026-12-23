"""Cut the recorded pages to the selected versions, two before, and the files that matter."""
import json, os, re, sys
here = sys.argv[1]
selected = {}
# Pins the closure selects that uv's logs do not name, as name==version.
for pin in sys.argv[2:]:
    name, version = pin.split('==')
    selected.setdefault(name, set()).add(version)
for f in os.listdir(f'{here}/uv'):
    for line in open(f'{here}/uv/{f}'):
        for m in re.finditer(r'([A-Za-z0-9_.-]+)==([^\s,]+)', line):
            name = re.sub(r'[-_.]+', '-', m.group(1)).lower()
            selected.setdefault(name, set()).add(m.group(2))
def file_version(name, project):
    if name.endswith('.whl'):
        return name.split('-')[1]
    stem = re.sub(r'\.(tar\.gz|zip|tar\.bz2|tgz|tar)$', '', name)
    return stem.rsplit('-', 1)[-1]
for page in sorted(os.listdir(f'{here}/pages')):
    project = page[:-5]
    d = json.load(open(f'{here}/pages/{page}'))
    versions = d['versions']
    lowest = min(versions.index(v) for v in selected[project])
    keep = set(versions[max(0, lowest - 2):])
    files, others = [], {}
    for f in d['files']:
        n = f['filename']
        v = file_version(n, project)
        if v not in keep:
            continue
        fits = (not n.endswith('.whl')) or n.endswith('-none-any.whl') or ('manylinux' in n and 'x86_64' in n)
        if fits:
            files.append(f)
        elif others.get(v, 0) < 2:
            others[v] = others.get(v, 0) + 1
            files.append(f)
    before = len(d['files'])
    d['files'] = files
    open(f'{here}/pages/{page}', 'w').write(json.dumps(d, indent=1, sort_keys=True) + '\n')
    print(project, before, '->', len(files))
