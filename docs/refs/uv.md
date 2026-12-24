# uv and Python builds, for `agm`

**Status:** studied 2026-12-21 (H1), with check C3; the `uv` repository implemented 2026-12-22 (H8): `agm-src-uv` reads a release's list and chooses its builds, `agm-online/src/uv.rs` syncs and plans. Used by phase 4 (`uv`, DESIGN §9.3, after the MVP, decision 32). Studied with uv 0.13.9 on Debian 13 (x86_64), against `releases.astral.sh`, `astral.sh` and `github.com`; uv 0.14.0 was the newest release. The template is in [`README.md`](README.md).

## 1. Official references

- [uv's documentation](https://docs.astral.sh/uv/), its [environment variables](https://docs.astral.sh/uv/reference/environment/) (`UV_PYTHON_INSTALL_MIRROR`, `UV_PYTHON_DOWNLOADS_JSON_URL`) and [Python installs](https://docs.astral.sh/uv/concepts/python-versions/).
- uv's source at a tag: [`crates/uv-python-managed/download-metadata.json`](https://github.com/astral-sh/uv/blob/0.13.9/crates/uv-python-managed/download-metadata.json), the list of Python builds compiled into uv, and [`crates/uv-python-managed/src/downloads.rs`](https://github.com/astral-sh/uv/blob/0.13.9/crates/uv-python-managed/src/downloads.rs), `download_urls_with_astral_mirror`, which picks the URLs a build is downloaded from.
- [uv's releases](https://github.com/astral-sh/uv/releases) and [python-build-standalone](https://github.com/astral-sh/python-build-standalone) with its releases.
- Release assets: [`github-release.md`](github-release.md).

## 2. What upstream publishes

Measured 2026-12-21.

- **The uv binary:** `github.com/astral-sh/uv/releases/download/<version>/uv-<triple>.tar.gz` (a release asset, [`github-release.md`](github-release.md)), and the same path below `https://releases.astral.sh/github/uv/releases/download/`, Astral's mirror. uv is on PyPI too.
- **The installer:** `https://astral.sh/uv/install.sh` is a `301` to `https://releases.astral.sh/installers/uv/latest/uv-installer.sh` (71,300 bytes, `Cache-Control: public, max-age=300`, uv 0.14.0). `https://astral.sh/uv/<version>/install.sh` is a `301` to `releases.astral.sh/github/uv/releases/download/<version>/uv-installer.sh`, which is also a release asset on GitHub. The script holds each archive's SHA-256, and its `ARTIFACT_DOWNLOAD_URLS` are `releases.astral.sh` first, then `github.com`.
- **Python builds:** `github.com/astral-sh/python-build-standalone/releases/download/<build>/cpython-<version>+<build>-<triple>-<flavor>.tar.gz`, and the same below `https://releases.astral.sh/github/python-build-standalone/releases/download/`. Both give the same bytes: the `SHA256SUMS` of build `20261110` is the same from both (990 lines, 200 of them `install_only_stripped`). `cpython-3.10.22`, `install_only_stripped`, x86_64 Linux: 28.0 MiB; `cpython-3.12.16`: 33.1 MiB.
- **The list of builds (check C3):** uv carries it, compiled in from `download-metadata.json` at its tag: 6,816 builds in 0.13.9 (3,841,164 bytes; 6,743 CPython, 50 PyPy, 23 GraalPy), 7,056 in 0.14.0. Each names its URL and its `sha256` (5 have none): python-build-standalone's on `github.com` for CPython (6,978 in 0.14.0), `oracle/graalpython`'s releases for GraalPy (23), `pyodide/pyodide`'s for the 5 Emscripten builds, and `downloads.python.org/pypy/` for PyPy (50). uv's mirror, `releases.astral.sh`, stands only for the first, with `os`, `arch`, `libc`, version, `variant` and `build`. 68 are CPython 3.12 for x86_64 Linux with glibc, across builds; each uv picks the newest of a minor version that it knows. **uv fetches no list at run time** unless `UV_PYTHON_DOWNLOADS_JSON_URL` names one.

## 3. What clients fetch

- **`uv python install 3.10`** (uv 0.13.9, `RUST_LOG=uv_python=debug,uv_client=debug`): no request but the build, from `https://releases.astral.sh/github/python-build-standalone/releases/download/20261009/cpython-3.10.22%2B20261009-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz`.
- **With `releases.astral.sh` refused** (a CONNECT proxy answering `403`): uv warns `Failed to fetch … from https://releases.astral.sh/…`, then downloads the same path from `github.com` (redirected to `release-assets.githubusercontent.com`) and installs. `downloads.rs` gives that order, the mirror then GitHub, unless `UV_PYTHON_INSTALL_MIRROR` (or `--mirror`) is set: then that URL alone, the GitHub prefix replaced.
- **The installer** downloads the archive for the host from `releases.astral.sh`, else `github.com`, and checks its SHA-256. Run with `UV_UNMANAGED_INSTALL=<dir>` it installs there and touches no shell file (H8's test).
- **Certificates** (uv 0.13.9 and 0.14.0, H13, 2026-12-23): uv trusts its bundled roots, not the system's store, unless `UV_SYSTEM_CERTS=1` (`--system-certs`; 0.14.0 also has `--tls-ca-store system`); `SSL_CERT_FILE` names a bundle it reads instead. With the site's CA only in the system's store, `uv python install` fails with `invalid peer certificate: UnknownIssuer`; the installer, on curl, succeeds.
- **`uv self update`** works only for a uv installed by the installer; not measured here (this uv was installed otherwise).

## 4. What other tools do

- uv's own mirror options (`UV_PYTHON_INSTALL_MIRROR`, a JSON list) are how a company proxy is meant to serve builds; they need a setting on each client. Not otherwise studied.

## 5. Consequences for `agm`

- **No list to mirror** (C3): the builds a uv wants are known from its tag's `download-metadata.json`, read online, never served; their SHA-256 is checked by `agm` online and by uv on the site.
- **Two names for the same files:** a site that serves the original `github.com` paths alone works, with uv's warning on each install. Serving `releases.astral.sh` too, for the same blobs, removes it, and serves the installer, whose own name is `astral.sh` and `releases.astral.sh` (decision 61).
- **Beside a `github-release`** (decision 65): one that takes `astral-sh/uv` or `astral-sh/python-build-standalone` serves the same `github.com` paths, with the same files; a site serves both, the `uv` repository's first, and `agm plan` warns of a path the two hold with different content.
- **uv's release JSON** is read as [`github-release.md`](github-release.md) §5 says (R76): the fields `agm` uses, every other one skipped.

## 6. Checking against the real thing

- **L1:** [`crates/agm-src-uv/tests/fixtures/uv-0.14.0/`](../../crates/agm-src-uv/tests/fixtures/uv-0.14.0/README.md) (H2): uv 0.14.0's `download-metadata.json` cut to 9 builds of every kind, and the matching lines of python-build-standalone 20261215's `SHA256SUMS`, whose hashes equal the list's.
- **L2 (H8):** `tests/e2e/uv.rs`, `a_uv_snapshot_serves_assets_and_builds_at_github_and_astral`: a recorded GitHub API answer, a list served only at the older place, small assets and a build named with `%2B`, through sync, plan, export, import and serve; both hosts and the installer's names give the same bytes, and without the payload each is a `410`.
- **L3 (H8, H9):** `real_uv_python_install_and_installer_from_a_site` (ignored; `AGM_UV_FIXTURES` names a directory with uv 0.13.9's `release.json`, the API's answer for its tag, its `download-metadata.json`, the x86_64 Linux assets and the CPython 3.12.16 build its list names, each by its file name, 54 MB): the real files through the pipeline; then, from the site's setup page alone, its `curl -LsSf https://astral.sh/uv/install.sh | sh` installs uv 0.13.9 and that uv runs its `uv python install 3.12`, against `agm serve` through a CONNECT proxy, with only the site's CA in the variables the page names (`SSL_CERT_FILE`, `CURL_CA_BUNDLE`) and no uv setting.
- **Again, by hand:** the list of a tag from `raw.githubusercontent.com/astral-sh/uv/<tag>/crates/uv-python-managed/download-metadata.json`; uv's requests with `RUST_LOG=uv_python=debug,uv_client=debug`; the fallback with a CONNECT proxy that refuses `releases.astral.sh`.

- **L3 by hand (H11):** `scripts/refcheck-uv.sh` syncs uv's latest release for x86_64 Linux and the CPython 3.13 its list names from GitHub, carries them to a scratch site, and there uv's installer installs uv and that uv installs Python; a Python not mirrored fails.

## 7. Watch

- uv's releases: where the list lives in the source (it moved from `crates/uv-python/`), the mirror's name and fallback order, new environment variables; python-build-standalone's names, flavors and triples.

## 8. Open points

The study's questions are decided (DESIGN §12, decisions 59–62).

## 9. Verification log

- 2026-12-23, L3 (H13, DESIGN §11.3): the guide followed on fresh Debian 13 systems: with the CA in the system's store and `UV_SYSTEM_CERTS=1`, the installer installed uv 0.14.0 and `uv python install 3.13` CPython 3.13.18 from a site with no route out; without the variable uv refused the site's certificate.
- 2026-12-23, L3 (H11, scripts/refcheck-uv.sh): uv 0.14.0 and CPython 3.13 for x86_64-unknown-linux-gnu synced from GitHub into an online store of 53184897 bytes; from the site, the installer of astral.sh/uv/install.sh installed uv 0.14.0, which installed CPython 3.13.18, and it ran; 3.11, not mirrored, failed; the client received 49184029 bytes over 5 connections, TLS included.
- 2026-12-22, L3 (H9): the setup page's two commands, run as shown: the installer installed uv 0.13.9 from the site, and that uv installed CPython 3.12.16 from it.
- 2026-12-22, L3 (H8): `uv python install 3.12` (uv 0.13.9) installed CPython 3.12.16 from a site, and uv's installer, fetched from the site's `astral.sh/uv/install.sh`, installed uv 0.13.9 from it; the same install through a proxy that refuses connections fails, so uv reached nothing but the site. The real files were downloaded from `github.com` on 2026-12-22 and matched the release's digests and the list's SHA-256.
- 2026-12-21, L1 (H2): the fixtures of §6 recorded and read by `agm-src-uv`'s tests.
- 2026-12-21, L1 by hand (H1, check C3): uv 0.13.9 installed CPython 3.10 and 3.12 from `releases.astral.sh`, and from `github.com` with that host refused; the lists of 0.13.9 and 0.14.0 read; the installer's redirects and download URLs read; one release's `SHA256SUMS` identical on both hosts.
- 2026-12-15: the links of §1 resolve.
