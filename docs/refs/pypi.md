# PyPI, for `agm`

**Status:** skeleton. Used by phase 4 (`pypi`, DESIGN §11.3, protocol §3.3), after the MVP. The study that fills it opens the phase. The template is in [`README.md`](README.md).

## 1. Official references

- [Simple repository API](https://packaging.python.org/en/latest/specifications/simple-repository-api/) (PyPA specification), from [PEP 503](https://peps.python.org/pep-0503/) (HTML), [PEP 691](https://peps.python.org/pep-0691/) (JSON), [PEP 700](https://peps.python.org/pep-0700/) (versions, sizes, upload times), [PEP 658](https://peps.python.org/pep-0658/) and [PEP 714](https://peps.python.org/pep-0714/) (metadata files).
- [Platform compatibility tags](https://packaging.python.org/en/latest/specifications/platform-compatibility-tags/), for the target matrix.
- [PyPI's JSON API](https://docs.pypi.org/api/json/).
- Other tools: [bandersnatch](https://github.com/pypa/bandersnatch), PyPA's mirror.

## 2. What upstream publishes

Not yet studied. What `agm` plans to carry is in protocol §3.3 (`pypi`): the JSON API pages, `simple/<p>/` pages, distribution files, `.metadata` files and `.agm-names`. A distribution file has a strong `ETag` and ranges ([`http.md`](http.md) §2).

## 3. What clients fetch

To study.

## 4. What other tools do

To study.

## 5. Consequences for `agm`

To study; the plan is in DESIGN.

## 6. Checking against the real thing

Planned:

- **L1, L2:** for the study (real simple and JSON pages of a few projects; there is no dated archive of PyPI).
- **L3:** `pip install` and `uv pip install` against `agm serve`, with no index URL set.

## 7. Watch

- PEPs on the simple API and metadata; pip's and uv's changelogs (which API version they ask for).

## 8. Open points

The study's questions.

## 9. Verification log

- 2026-12-15: the links of §1 resolve.
