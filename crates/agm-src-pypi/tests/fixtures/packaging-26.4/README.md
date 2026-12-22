# `packaging` 26.4's answers, 2026-12-22

What [`packaging`](https://pypi.org/project/packaging/) 26.4, the reference
implementation of Python's rules and the one pip vendors, answers on a
corpus of cases, for `agm-src-pypi`'s `tests/packaging_cases.rs` (H3,
`docs/refs/pypi.md` §5). Written on **2026-12-22** by the scripts beside
them, run by CPython 3.13 with only `packaging` installed:

```
python -I cases.py ../pypi-2026-12-21 cases.json
python -I tags.py tags.json
```

| File | Script | Bytes | SHA-256 |
|---|---|---:|---|
| `cases.json` | `cases.py` | 185,811 | `1004bc800f8e77b920831b4b0cc398c92b59805c7c9b3bddc683eba49528f55b` |
| `tags.json` | `tags.py` | 58,707 | `a2b119d94d8395c7e4976d01b7f1ce59ec9b21f9565b14fd55f6040fde14cd91` |

- `cases.json`: 194 version strings (edge cases and every version of
  the `idna`, `six` and `pluggy` pages) with their normal form or `null`;
  the valid ones in order, equal ones grouped; 61 specifier sets, valid or
  not, each against a probe of 72 versions (`1` where it holds,
  pre-releases allowed) and with `filter`'s choice on the probe; markers
  from 10 fields, 10 operators and 10 values on both sides, evaluated in
  a Linux and a macOS environment (with extras as a set), the evaluations
  `packaging` refuses left out; 27 requirements, valid or not.
- `tags.json`: for 10 targets (CPython 3.7 to 3.13, free-threaded too, on
  glibc and musl Linux, macOS 10.15, 12 and 14, and Windows), whether each
  tag of 13 Python tags × 11 ABI tags × 40 platform tags is supported, as
  `cpython_tags` and `compatible_tags` list them; the glibc and musl
  versions are set by replacing `packaging`'s detection, as the script
  shows.
- The scripts give the same bytes on every run: ties in order are
  broken by the text.
- Where `agm` differs on purpose, the test says so: numbers above
  `u64::MAX`, empty clauses in a set, and comparisons of two strings or
  two fields in a marker are refused.
