import json, sys, urllib.request, concurrent.futures as cf, os
top = json.load(open(sys.argv[1]))['rows'][:300]
out = sys.argv[2]
def newest_sdist(p):
    url = f'https://pypi.org/simple/{p}/?format=application/vnd.pypi.simple.v1+json'
    try:
        with urllib.request.urlopen(url, timeout=60) as r:
            d = json.load(r)
    except Exception:
        return p, None
    by = {}
    for f in d['files']:
        if f['filename'].endswith('.tar.gz') and not f.get('yanked'):
            v = f['filename'][:-7].rsplit('-', 1)[-1]
            by[v] = f
    for v in reversed(d.get('versions', [])):
        if v in by:
            return p, by[v]
    return p, None
def fetch(item):
    p, f = item
    if not f or f.get('size', 0) > 3_000_000:
        return p, 'skip'
    path = os.path.join(out, f['filename'])
    if not os.path.exists(path):
        with urllib.request.urlopen(f['url'], timeout=120) as r:
            open(path, 'wb').write(r.read())
    return p, f['filename']
with cf.ThreadPoolExecutor(8) as ex:
    found = list(ex.map(newest_sdist, [row['project'] for row in top]))
    got = list(ex.map(fetch, found))
print(sum(1 for _, f in got if f != 'skip'), 'sdists')
