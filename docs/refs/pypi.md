# PyPI, for `agm`

**Status:** studied 2026-12-21 (H1), before any phase 4 code but the parsers written ahead (`agm-src-pypi`). Used by phase 4 (`pypi`, DESIGN §11.3, protocol §3.3). Studied with pip 26.3.1 and 22.0.2, uv 0.13.9 and Poetry 2.0.0 and 2.5.3, on Debian 13, against `pypi.org` and `files.pythonhosted.org`. The template is in [`README.md`](README.md).

## 1. Official references

- [Simple repository API](https://packaging.python.org/en/latest/specifications/simple-repository-api/) (PyPA specification), from [PEP 503](https://peps.python.org/pep-0503/) (HTML), [PEP 691](https://peps.python.org/pep-0691/) (JSON), [PEP 700](https://peps.python.org/pep-0700/) (versions, sizes, upload times), [PEP 658](https://peps.python.org/pep-0658/) and [PEP 714](https://peps.python.org/pep-0714/) (metadata files), [PEP 592](https://peps.python.org/pep-0592/) (yanked files), [PEP 740](https://peps.python.org/pep-0740/) (provenance) and [PEP 792](https://peps.python.org/pep-0792/) (project status, API version 1.4).
- [Version specifiers](https://packaging.python.org/en/latest/specifications/version-specifiers/) (PEP 440), [dependency specifiers](https://packaging.python.org/en/latest/specifications/dependency-specifiers/) (PEP 508, with markers), [core metadata](https://packaging.python.org/en/latest/specifications/core-metadata/), [platform compatibility tags](https://packaging.python.org/en/latest/specifications/platform-compatibility-tags/), for the target matrix, and [`pylock.toml`](https://packaging.python.org/en/latest/specifications/pylock-toml/) (PEP 751).
- [PyPI's JSON API](https://docs.pypi.org/api/json/) and [its statistics](https://docs.pypi.org/api/stats/).
- Clients: pip's [`index/collector.py`](https://github.com/pypa/pip/blob/main/src/pip/_internal/index/collector.py) (its `Accept` header); uv's [`uv.lock`](https://docs.astral.sh/uv/concepts/projects/layout/#the-lockfile).
- Popularity: [top-pypi-packages](https://hugovk.dev/top-pypi-packages/), monthly, from PyPI's BigQuery dataset.
- Other tools: [bandersnatch](https://github.com/pypa/bandersnatch), PyPA's mirror.

## 2. What upstream publishes

Measured 2026-12-21, unless said otherwise.

- **Two hosts.** `pypi.org` has the pages, `files.pythonhosted.org` the files. A page's file URLs are absolute, on the second host.
- **The simple page** `https://pypi.org/simple/<name>/`, `<name>` normalized (lower case, runs of `-_.` as one `-`): `/simple/IDNA/` and `/simple/idna` are `301` to `/simple/idna/`. It is JSON (`application/vnd.pypi.simple.v1+json`) or HTML (`text/html`) by the request's `Accept`, or by `?format=`; `Vary: Accept, Accept-Encoding`, `Cache-Control: max-age=600, public`, an `ETag` that differs by form, and `X-PyPI-Last-Serial`.
  - **JSON:** `meta` (`api-version` `1.4`, `_last-serial`), `name`, `versions` (PEP 700), `project-status` (PEP 792, `{"status": "active"}`), and `files`, each with `filename`, `url`, `hashes` (`sha256`), `requires-python`, `size`, `upload-time`, `yanked` (`false` or a reason), `core-metadata` and its old name `data-dist-info-metadata` (`false` or `{"sha256": …}`), and `provenance` (a URL or `null`). `idna`: 79 files, 44 versions, 41,102 bytes.
  - **HTML:** the same files as anchors, `href` with `#sha256=`, `data-requires-python`, `data-dist-info-metadata`, `data-core-metadata`, `data-yanked`, `data-provenance`, and `<meta name="pypi:repository-version" content="1.4">` and `pypi:project-status`. `idna`: 29,957 bytes.
  - **Large pages:** `numpy` lists 4,438 files in 2,862 KiB of JSON, `torch` 1,015 files.
- **The root** `https://pypi.org/simple/` lists every project: 973,377, 47.8 MB of JSON (10.6 MB compressed), each with its display name (861,024 already normalized; some are not valid PEP 508 names, as `0-._.-._.-._.-._.-._.-._.-0`) and its own `_last-serial`. A sync learns from this one page which projects changed since its last run.
- **Metadata files** `<file URL>.metadata` (PEP 658): the core metadata of a wheel, `Metadata-Version` 2.5 for `idna` 3.22, 7,159 bytes, its SHA-256 the one `core-metadata` gives. Every wheel of `django` (392), `numpy` (4,246), `pyyaml` (669) and `six` (19) has one, those uploaded before 2020 too: PyPI has filled them in. `torch` lacks 3 of 1,015. **No sdist has one** (`idna`: 0 of 44; `.metadata` of an sdist is `404`), so an sdist's dependencies are known only by unpacking it.
- **Build systems of sdists** (the newest sdist of each of the 150 most downloaded projects, those under 3 MB: 135, 2026-12-21): 119 have a `pyproject.toml` with `[build-system]` (PEP 518); 5 have a `pyproject.toml` without it and a `setup.py` (`boto3`, `h11`); 11 have only a `setup.py` (`six`, `protobuf`, `pytz`). The backends: setuptools 45, hatchling 31, flit 19, maturin 6, then Poetry, PDM, `uv_build` and others. Without `[build-system]`, PEP 518 has clients build with setuptools; what a `setup.py` asks for as it runs (`setup_requires`), or a backend adds through `get_requires_for_build_wheel`, is not written anywhere.
- **`setup_requires`** (the newest sdist of each of the 300 most downloaded projects, 261 under 3 MB, 2026-12-21): 145 build with setuptools, and 8 of them name `setup_requires`: 4 in `setup.cfg` (`asttokens`, `stack-data`, `pyasn1-modules`), 3 as a list literal in `setup.py` (`uvloop`, `asyncpg`, `trove-classifiers`), 1 computed in `setup.py` (`ruamel-yaml`). setuptools' backend returns it from `get_requires_for_build_wheel`, so a client installs it before building.
- **Build requirements found while building** (the newest sdist of each of the 10,000 most downloaded projects, 8,937 read, 2026-12-21; the 1,063 others are over 4 MB or have no sdist). A backend's `get_requires_for_build_wheel` may add requirements to `[build-system].requires`; each backend's was read in its newest wheel:
  - **setuptools** (5,643 sdists, and pbr): `setup_requires`. 357 sdists have one: in `setup.cfg`, as a literal list, a name built in steps (`x = []` then `x.append(CONSTANT)` under a condition, `uvloop`), a sum of lists (`[...] + pytest_runner`, `lz4`), a dict entry (`requirements["setup"]`, `funasr`), a function of the same file that returns literals (`awxkit`, `pyrender`), an f-string or `.format()` of constants (`optree`, `numba`: `numpy >=2.0.0rc1,<2.6`), `kw.setdefault('setup_requires', []).append(…)` (`ruamel-yaml`), a requirements file (`pyhcl`), or a version from a module beside `setup.py` (`grpcio-health-checking`: `grpcio-tools=={version}`, `grpc_version.py` holding `VERSION = '1.84.5'`). Some mentions are only comments (`#setup_requires=['wheel']`, `crontab`).
  - **hatchling** (1,606): the `dependencies` of `[tool.hatch.build]`, of its wheel target and of each hook, and the project's dependencies under `require-runtime-dependencies`; and a hook plugin's own `dependencies()`. Of the 10 hooks met, only scikit-build-core's has one (`cmake`, `ninja`); `hatch-mypyc`, `hatch-jupyter-builder`, `hatch-cython`, `hatch-protobuf`, `hatch-ziglang`, `hatch-js`, `hatch-deps-selector`, `hatch-reflex-pyi` and `winrt-table-compiler` have none.
  - **maturin** (263): `puccinialin` when `cargo` is missing, and `cffi` for `bindings = "cffi"`. **meson-python** (22): `ninja` and, on Linux, `patchelf` when missing. **scikit-build-core** (80) and **py-build-cmake**: `cmake` and `ninja` when missing. **pdm-backend** (83): `setuptools>=40.8.0` with `run-setuptools`. **flit** (330): the project's dependencies when a dynamic version or description cannot be read without importing it (161). **poetry-core** (518), **uv_build** (255), **flot**: nothing. **python-sbom-backend**: `python-sbom` when enabled.
  - **In-tree backends** (44, `backend-path`): wrappers of one of the above that add literals, mostly under a condition: `Cython >= 3.1.1` (`yarl`, `frozenlist`, `propcache`), `mpi4py` (`h5py`, `netcdf4`), `numpy` (`stringzilla`), `apache-tvm-ffi` (`torch-c-dlpack-ext`), `setuptools-rust` (`whenever`). `psycopg-c` returns a table of its own `pyproject.toml`; `lief` reads a file whose path it computes; `ninja` removes one.
- **Distribution files** `https://files.pythonhosted.org/packages/<2>/<2>/<60>/<filename>`, the three parts the file's **BLAKE2b-256**, not its SHA-256 (checked on `idna-3.22-py3-none-any.whl`): a path cannot be made from the SHA-256 the page gives, so it is kept as published. `Cache-Control: max-age=365000000, immutable`, `Accept-Ranges: bytes` (`206` for a range), `Last-Modified`, an `ETag` that is not the SHA-256, `Content-Type: binary/octet-stream`, and `X-PyPI-File-*` headers. The legacy path `/packages/<python>/<letter>/<project>/<file>` is a `302` to it. Files never change; a project may delete one, and yank a release.
- **The JSON API** `https://pypi.org/pypi/<name>/json` (68,712 bytes for `idna`; `info` of 30 keys, `releases`, `urls`, `vulnerabilities`, `ownership`, `last_serial`) and `https://pypi.org/pypi/<name>/<version>/json` (15,197 bytes for `idna` 3.10; its `info`, with `requires_dist`, and the files of that version only). `IDNA` is `200` there, not a redirect. `Cache-Control: max-age=900`.
- **Provenance** `https://pypi.org/integrity/<name>/<version>/<file>/provenance` (PEP 740): `application/vnd.pypi.integrity.v1+json`, 9,444 bytes for `idna-3.22.tar.gz`. No client below fetched it.
- **Size:** 55.3 TB in all (`https://pypi.org/stats/`, `total_packages_size`). `numpy` alone is 54 GiB of files, `torch` 284 GiB, `django` 6.4 GiB.
- **Popularity:** `top-pypi-packages.min.json` moved to `hugovk.dev` (`hugovk.github.io` is a `301`): the 15,000 most downloaded projects over 30 days, refreshed monthly (`last_update` 2026-12-01), 787,638 bytes, with `download_count` (`boto3` 2,441,414,355).

## 3. What clients fetch

Each logged against `pypi.org` and against a loopback index that answers `404` (2026-12-21).

- **pip 26.3.1** (`pip download requests==2.32.3 numpy`): `GET /simple/<name>/` for each project, then `<wheel>.metadata`, then the wheel. It also asks `/simple/pip/`, its own version check, unless `--disable-pip-version-check`. `Accept: application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01`.
- **pip 22.0.2** (Ubuntu 22.04's): `Accept: text/html` only. Given a JSON page anyway, it says `Skipping page … because the GET request got Content-Type: application/vnd.pypi.simple.v1+json. The only supported Content-Type is text/html` and finds no version.
- **uv 0.13.9** (`uv pip install`): the same simple pages, `.metadata` and files. `Accept: application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html;q=0.2, text/html;q=0.01`. **`uv sync --frozen`** fetches only the files, by the URL and SHA-256 that `uv.lock` holds: no page at all.
- **`uv.lock`** names, for each package from an index, `source = { registry = "https://pypi.org/simple" }`, the sdist and every wheel, each `url`, `hash` (`sha256:`) and `size`, for every platform: it is a lockfile in the sense of `Cargo.lock`.
- **Poetry 2.0.0 and 2.5.3** (`poetry lock`): `GET /simple/<name>/`, then **`/pypi/<name>/<version>/json`** for each version it considers, for its dependencies. Neither pip nor uv asks for a JSON API page.
- **A missing page** is "no matching distribution" for pip and uv; a missing file or `.metadata` is an error of that one install.

## 4. What other tools do

- **bandersnatch**, by its documentation (not run here): all of PyPI or a filtered part, by PyPI's serials, into a static tree, with filters by project name, version, platform tag and size; it writes the simple pages and, if asked, the JSON API pages.
- **devpi** and **Artifactory** proxy PyPI on demand, with a cache: not for an air gap.

## 5. Consequences for `agm`

- **Served pages are derived.** A page that lists a file the site lacks makes pip and uv pick it and fail (DESIGN §7.2): the simple page, in both forms, is computed offline from the raw page and the store, with `versions` and `files` cut to what is present. `provenance` is dropped (the site does not carry it); `core-metadata` stays where the `.metadata` file is there.
- **Negotiation:** `agm serve` must answer JSON or HTML by `Accept`, as `pypi.org` does: pip before 22.2 reads HTML alone. A static tree cannot negotiate; HTML is the form every client measured reads.
- **Metadata files** of every wheel travel with it: small, and what pip and uv read first. An sdist has none.
- **The JSON API** is needed by Poetry, per version only. The project page lists every release, so it would need filtering too; no measured client reads it.
- **File paths** are kept as each page publishes them (BLAKE2b-256 in the path).
- **Incremental sync:** one root page (10.6 MB compressed) gives every project's serial; only the pages of changed projects are fetched again.
- **Exact inputs:** `uv.lock`, `pylock.toml` and pip's `--require-hashes` requirements name files and their SHA-256s, as `Cargo.lock` does (decision 30).
- **Reading the pages** (R76, H2, `agm-src-pypi`): a PEP 691 page is read for `meta.api-version` (major version 1 only, PEP 629), `meta._last-serial`, `name`, `versions`, `project-status` and each file's `filename`, `url`, `hashes.sha256`, `requires-python`, `size`, `upload-time`, `yanked` and `core-metadata` (or `data-dist-info-metadata`); from API 1.1 on `versions` and `size` are required (PEP 700). The HTML form gives the same of each file but `size` and `upload-time`, from its `data-` attributes, with character references decoded; `<meta>` tags give the version and status, and the final `<!--SERIAL n-->` the serial. The root gives each project's name and serial, a version's JSON API page its `info.name`, `info.version`, `info.requires_dist`, `info.requires_python` and `urls`, and a `.metadata` file its `Metadata-Version` (major 1 or 2), `Name`, `Version`, `Requires-Python`, `Requires-Dist`, `Provides-Extra` and `Dynamic`. Every other key is skipped, whatever it holds, as PEP 691 asks of clients: "Additional keys may be added to any dictionary objects in the API responses and clients MUST ignore keys that they don't understand" ([PEP 691](https://peps.python.org/pep-0691/), "JSON Serialization", read 2026-12-18). A key `agm` reads that is missing where required, repeated or of the wrong type is refused. The tests `unknown_keys_are_skipped_floats_included` and `crates/agm-src-pypi/tests/real_fixtures.rs` check this.
- The choices this left are decided: decisions 59, 60 and 62 (DESIGN §12).

## 6. Checking against the real thing

- **L1:** [`crates/agm-src-pypi/tests/fixtures/pypi-2026-12-21/`](../../crates/agm-src-pypi/tests/fixtures/pypi-2026-12-21/README.md) (H2): the simple pages of `idna` (both forms), `pluggy` (both, yanked files) and `six`, `idna` 3.10's JSON API page and a wheel's `.metadata`, and a cut of the root; both forms of `idna`'s page give the same 79 files, field for field. There is no dated archive of PyPI, so no L2.
- **L3:** `pip install` (a current pip and 22.0.2), `uv pip install`, `uv sync --frozen` and `poetry install` against `agm serve`, with no index URL set, and pip from the static tree.
- **Build requirements, again:** take the newest sdist of the most downloaded projects, keep `pyproject.toml`, `setup.cfg`, `setup.py` and `requirements*.txt` from its top directory, read `setup_requires` with Python's `ast` (parsing only, never running) and compare with what `agm` reads; read each backend's `get_requires_for_build_wheel` in its newest wheel.
- **Again, by hand:** the headers and forms of §2 with `curl -sS -D - -H 'Accept: …' https://pypi.org/simple/<name>/`; a client's requests with `pip download -vvv` (urllib3's lines), `RUST_LOG=uv_client=debug uv pip install`, `poetry lock -vvv`; its `Accept` from a loopback index that logs headers.

## 7. Watch

- The simple API's version (`meta.api-version`, 1.4 on 2026-12-21) and new PEPs on it; PEP 658 coverage; pip's and uv's `Accept` and changelogs; the popularity list's host and form.

## 8. Open points

The study's questions are decided (DESIGN §12, decisions 59–62).

## 9. Verification log

- 2026-12-21, L1 (H2): the fixtures of §6 recorded and read by `agm-src-pypi`'s tests.
- 2026-12-21, L1 by hand (H1): the forms, headers and sizes of §2 from `pypi.org` and `files.pythonhosted.org`; pip 26.3.1, pip 22.0.2, uv 0.13.9 and Poetry 2.0.0 and 2.5.3 logged against PyPI and a loopback index (§3).
- 2026-12-15: the links of §1 resolve.
