# Real PyPI fixtures, 2026-12-21

Upstream files fetched on **2026-12-21 UTC** (H1, H2), for the tests of
`agm-src-pypi`. The URLs are provenance, not addresses tests may contact.
They show what `pypi.org` published that day (`docs/refs/pypi.md` §2, L1).

| Local file | Upstream URL | Bytes | SHA-256 |
|---|---|---:|---|
| `simple-idna.json` | https://pypi.org/simple/idna/ (`Accept: application/vnd.pypi.simple.v1+json`) | 41,102 | `b370bb6a156ff25e6c621cb7b318c6b57b1cfcef969f9014ade4a02976b5f3c0` |
| `simple-idna.html` | https://pypi.org/simple/idna/ (`Accept: text/html`) | 29,957 | `6f605d37d3207f5279cf8c7484ea279bd203b9c8239690382ef3032bc93fd6cd` |
| `simple-pluggy.json` | https://pypi.org/simple/pluggy/ (JSON) | 27,175 | `08c7ddb0bda0c2f857dd88b4b54257b06aee7fab81bd38b55374c4e9ab076610` |
| `simple-pluggy.html` | https://pypi.org/simple/pluggy/ (HTML) | 20,305 | `f045df77853cf8186c63a451b836944d5f27f81feaca29a105a25242902c2e89` |
| `simple-six.json` | https://pypi.org/simple/six/ (JSON) | 24,040 | `2459c9e9cba3dd414db30bcbf3f625b089d89e847ff2573aeb7b342bfe9f5122` |
| `idna-3.10.json` | https://pypi.org/pypi/idna/3.10/json  | 15,197 | `1dbc5d243e0a597b4ecce06281067b115b7149bf0fa9f1f8d30bc8a9f3cfca7b` |
| `idna-3.10-py3-none-any.whl.metadata` | https://files.pythonhosted.org/packages/76/c6/c88e154df9c4e1a2a66ccf0005a88dfb2650c1dffb6f5ce603dfbd452ce3/idna-3.10-py3-none-any.whl.metadata  | 10,158 | `5114796720df4353c2106864628a23a9f8b645ad2d6aedbefa58701b85d27e32` |
| `simple-root-cut.json` | https://pypi.org/simple/ (JSON; **cut**, see below) | 1,410 | `bd9477c89672997d5e2272d95b3d5d05da2939afa1d3f1099a0838067d5f0932` |

- Every file but the cut is unmodified: the body as served, after the
  transfer encoding. `idna` shows both forms of a page; `pluggy` has two
  yanked versions with a reason; `six` has wheels from 2015 with their
  metadata files filled in afterwards, and sdists without.
- `simple-root-cut.json` is the root page, 47.8 MB that day, cut to the
  first 25 projects and `idna`, `pluggy` and `six`: the entries are the
  upstream bytes, in their order, between the upstream `meta` and the
  upstream ending (a newline). The full page re-serializes with
  `json.dumps(separators=(',', ':'), ensure_ascii=False)` plus a newline,
  which is how the cut was checked to keep the form.
- The metadata file's SHA-256 is the one `core-metadata` gives for
  `idna-3.10-py3-none-any.whl` in `simple-idna.json`.
