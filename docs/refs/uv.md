# uv and Python builds, for `agm`

**Status:** skeleton. Used by phase 3 (`uv`, DESIGN §9.3), after the MVP. The study that fills it opens the phase. The template is in [`README.md`](README.md).

## 1. Official references

- [uv's documentation](https://docs.astral.sh/uv/), and its [environment variables](https://docs.astral.sh/uv/reference/environment/) (the Python install mirror, the download metadata).
- [uv's releases](https://github.com/astral-sh/uv/releases).
- [python-build-standalone](https://github.com/astral-sh/python-build-standalone), the Python builds `uv python install` downloads.
- Release assets: [`github-release.md`](github-release.md).

## 2. What upstream publishes

As DESIGN §9.3 had it before this page, not yet verified by a study:

- the uv binary: `github.com/astral-sh/uv/releases/download/<ver>/uv-<triple>.tar.gz`, and the installer script `astral.sh/uv/install.sh`; uv is also on PyPI;
- Python builds: `github.com/astral-sh/python-build-standalone/releases/download/<date>/cpython-<ver>+<date>-<triple>-<flavor>.tar.gz`; uv knows their URLs and SHA-256s from download metadata embedded in each uv release;
- **to verify first:** whether recent uv versions fetch that metadata at run time rather than embedding it; if they do, its URL is mirrored too.

## 3. What clients fetch

To study.

## 4. What other tools do

To study.

## 5. Consequences for `agm`

To study; the plan is in DESIGN. Already decided:

- uv's release JSON is read as [`github-release.md`](github-release.md) §5 says (R76): the fields `agm` uses, every other one skipped.

## 6. Checking against the real thing

Planned:

- **L1, L2:** for the study to choose (a uv release's metadata and one build per flavor).
- **L3:** `uv python install <version>` and the installer script against `agm serve`.

## 7. Watch

- uv's releases: the download metadata, the install mirror variables, new flavors; python-build-standalone's release naming.

## 8. Open points

The study's questions.

## 9. Verification log

- 2026-12-15: the links of §1 resolve.
