# Sdists read and never run (H15)

Recorded 2026-12-22 for `tests/sdists.rs`.

- **Pins:** `python-ldap==3.4.8`, `pgpy==0.6.0`, `avro-python3==1.10.2`, `titlecase==2.4.1` and `docopt==0.6.2`, each closed apart, for CPython 3.13 on `manylinux_2_41_x86_64` (this machine), no extras. Each publishes only an sdist (58 projects of the 3,000 most downloaded publish only an sdist for their newest version, 2026-12-22), and each states what it needs in another way: `PKG-INFO` 2.4 (`python-ldap`), `setup.cfg`'s `install_requires` (`PGPy`), `setup.cfg`'s `setup_requires` (`avro-python3`), `[build-system]` with `setuptools_scm[toml]` (`titlecase`), and nothing but a `setup.py` that names no dependency (`docopt`).
- **`uv/<project>.txt`**: from uv 0.13.9's log (`RUST_LOG=uv_build_frontend=debug,uv_dispatch=debug uv pip install --dry-run --no-cache`), what it would install (` + `) and the build requirements it installed (`Installing build requirement`). uv reads `python-ldap`'s static `PKG-INFO` and builds nothing in a dry run, so its build requirements are from a real install, which failed afterwards in C for want of headers. uv runs the sdists' `setup.py` to get this; `agm` runs nothing.
- **What the test reads**, recorded round by round by `record.py` from what the closure asked (`AGM_SDIST_RECORD=1 cargo test -p agm-src-pypi --test sdists -- --nocapture`, its `MISSING` lines on standard input):
  - `pages/<project>.json`: the PEP 691 pages, cut by `cut.py` to the versions from the lowest selected on and two before it, and in those to the sdists, the wheels that may fit (`none-any`, manylinux x86_64) and two other wheels each; `versions` is whole.
  - `metadata/<sha256>`: the `.metadata` files read.
  - `sdists/<file>/`: `PKG-INFO`, `pyproject.toml`, `setup.cfg` and `setup.py` of each sdist's top directory, as `agm` keeps them.

The closure of each pin is exactly what uv installed and built with, and has no note. `cryptography` 51.0.1 requires `typing-extensions` with `python_full_version < '3.11'`: the marker code first let it hold on 3.13, the patch release being open, and now holds it only when some patch release of 3.13 does.

## The H1 sample, read again

`sample.py` downloads the newest `.tar.gz` sdist of each of the 300 most downloaded projects (the list of 2026-12-01), those under 3 MB: 261, as H1 had. `reference.py`, written apart with `tarfile`, `email`, `tomllib` and `configparser` by the rules of DESIGN §7.3, reads each; the ignored test compares `agm`'s reading with it:

```
python3 -I sample.py top-pypi-packages.min.json <sample>
python3 -I reference.py <sample> reference.json
AGM_SDIST_SAMPLE=<sample> AGM_SDIST_REFERENCE=reference.json \
  cargo test -p agm-src-pypi --test sdists -- --ignored --nocapture
```

On 2026-12-22 every one of the 261 agreed, dependencies in any order (`configparser` keeps a section's order, `agm` sorts): 228 state their dependencies statically, 438 build requirements in all; 33 do not (H19 reads `setup.py`), 4 name `setup_requires` in `setup.py`, 7 have an in-tree backend and 4 a backend outside the table (`python_sbom_backend` 3, `flit_scm` 1).
