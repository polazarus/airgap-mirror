# Real uv 0.14.0 fixtures, 2026-12-21

Cuts of upstream files fetched on **2026-12-21 UTC** (H2), for the tests of
`agm-src-uv`. The URLs are provenance, not addresses tests may contact
(`docs/refs/uv.md` §2, L1).

| Local file | Upstream URL | Bytes | SHA-256 |
|---|---|---:|---|
| `download-metadata-cut.json` | https://raw.githubusercontent.com/astral-sh/uv/0.14.0/crates/uv-python-managed/download-metadata.json | 4,705 | `757e4ba5933aeb6ec5795d8d2da2584a82d70dd63de5e329640347e273907bed` |
| `SHA256SUMS-20261215-cut` | https://github.com/astral-sh/python-build-standalone/releases/download/20261215/SHA256SUMS | 886 | `b2ea6f18b55b4f16b6686595603bbdcbbf58b9ba30066055b9eec9781a22f6b8` |

- `download-metadata-cut.json` keeps 9 of the 7,056 builds of uv 0.14.0's
  list (3,978,648 bytes): CPython 3.12.16 of build 20261215 for x86_64 and
  aarch64 Linux with glibc, musl, `x86_64_v2` and Windows, a free-threaded
  3.14.11, a PyPy, a GraalPy, and the Pyodide build without a SHA-256. The
  entries are upstream's, in their order; the whole file re-serializes as
  `json.dumps(indent=2)` plus a newline, which the cut was written with.
- `SHA256SUMS-20261215-cut` keeps the 6 lines (of 990) of the
  python-build-standalone builds in the list cut, byte for byte; each hash
  equals the list's. The file was the same from `releases.astral.sh`.
