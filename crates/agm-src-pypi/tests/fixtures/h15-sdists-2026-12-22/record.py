"""Fetch what tests/sdists.rs reports missing, into the fixture; with a
second argument, sdists are saved whole there, for the test to keep what
agm keeps of them (AGM_SDIST_ARCHIVES)."""
import io, json, os, sys, tarfile, urllib.request, hashlib
here = sys.argv[1]
archives = sys.argv[2] if len(sys.argv) > 2 else None
def get(url):
    with urllib.request.urlopen(url, timeout=60) as r:
        return r.read()
for line in sys.stdin:
    parts = line.split()
    if not parts: continue
    kind = parts[0]
    if kind == 'page':
        p = parts[1]
        body = get(f'https://pypi.org/simple/{p}/?format=application/vnd.pypi.simple.v1+json')
        os.makedirs(f'{here}/pages', exist_ok=True)
        open(f'{here}/pages/{p}.json', 'wb').write(body)
    elif kind == 'metadata':
        url, sha = parts[1], parts[2]
        body = get(url)
        assert hashlib.sha256(body).hexdigest() == sha, url
        os.makedirs(f'{here}/metadata', exist_ok=True)
        open(f'{here}/metadata/{sha}', 'wb').write(body)
    elif kind == 'sdist':
        url, name = parts[1], parts[2]
        body = get(url)
        if archives:
            os.makedirs(archives, exist_ok=True)
            open(os.path.join(archives, name), 'wb').write(body)
            print('recorded', kind, parts[1], file=sys.stderr)
            continue
        t = tarfile.open(fileobj=io.BytesIO(body))
        root = name[:-7] if name.endswith('.tar.gz') else name.rsplit('.', 1)[0]
        tops = {m.name.split('/')[0] for m in t.getmembers()}
        if root not in tops and len(tops) == 1: root = tops.pop()
        out = f'{here}/sdists/{name}'
        os.makedirs(out, exist_ok=True)
        for f in ['PKG-INFO', 'pyproject.toml', 'setup.cfg', 'setup.py']:
            try:
                m = t.getmember(f'{root}/{f}')
            except KeyError:
                continue
            if m.isfile():
                open(f'{out}/{f}', 'wb').write(t.extractfile(m).read())
    print('recorded', kind, parts[1], file=sys.stderr)
