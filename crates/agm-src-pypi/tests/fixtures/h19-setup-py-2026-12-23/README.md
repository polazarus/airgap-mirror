# setup.py read and never run (H19)

Recorded 2026-12-23 for `tests/sdists.rs`, as H15's fixture was (`../h15-sdists-2026-12-22/README.md`), with its `record.py` and `cut.py`.

- **Pins:** `googlemaps==4.10.0`, `hdfs==2.7.3`, `promise==2.3`, `protobuf3-to-dict==0.1.5`, `rouge-score==0.1.2`, `dkimpy==1.1.8`, `kfp-server-api==2.18.3` and `pytest-dependency==0.6.1`, each closed apart, for CPython 3.13 on `manylinux_2_41_x86_64`, no extras. Each publishes only an sdist whose `PKG-INFO` is older than 2.2 and has no `[project]`. Only its `setup.py` states what it needs:
  - in literals (`hdfs`, `promise`, `protobuf3-to-dict`, `rouge-score`);
  - in a name given once (`googlemaps`'s `requirements`, both `setup_requires` and `install_requires`; `kfp-server-api`'s `REQUIRES`, with markers);
  - in a dict filled in both branches of a `try` (`dkimpy`'s `kw`, passed as `**kw`).
- **`uv/<project>.txt`**: from uv 0.13.9's log (`RUST_LOG=uv_build_frontend=debug,uv_dispatch=debug uv pip install --dry-run --no-cache`), what it would install (` + `) and the build requirements it installed. uv builds nothing in a dry run for `kfp-server-api`, whose `PKG-INFO` 2.4 has its dependencies but whose wheel needs a build. So that log's first line, `setuptools==84.2.1`, is from a real install. uv runs `setup.py` to get this; `agm` runs nothing.
- **What the test reads**, recorded round by round (`AGM_SDIST_RECORD=1 AGM_SDIST_ARCHIVES=<archives> cargo test -p agm-src-pypi --test sdists a_setup_py -- --nocapture`, its `MISSING` lines piped to `record.py <this directory> <archives>`, which keeps each sdist whole in `<archives>`; then `cut.py <this directory> py3dns==4.0.2`):
  - `pages/` and `metadata/`, as in H15;
  - `sdists/<file>/`: the files `agm` keeps of each sdist over its passes. Those are its `PKG-INFO`, `pyproject.toml`, `setup.cfg` and `setup.py`, and what reading `setup.py` asked for (`docopt.py`, `_meta.py`). With `AGM_SDIST_ARCHIVES` set, the test reads each archive in `<archives>` with `read_sdist_passes` and writes them here again.

The closure of each pin is what uv installed and built with, and has no note. The one difference is `dkimpy`, which also brings `py3dns`: its `setup.py` tries `import DNS` and gives `Py3DNS` if that works, `dnspython>=2.0.0` if not. `agm` reads both branches of a `try` and never its test (decision 62), so it takes both. uv, building where `DNS` is not installed, took the second.

## The H1 sample, against Python's own parser

H15's sample, downloaded again with its `sample.py` (261 sdists, the list of 2026-12-01). `ast_reference.py`, written apart with Python's `ast`, finds in each `setup.py` the requirement strings of `setup_requires` and `install_requires`. It follows the keyword's expression, `**` dicts, and every assignment, `append`, `extend`, `insert` and `+=` of the names it uses, anywhere in the file. It does not follow files, other modules, f-strings or `.format()`, so what it finds is a floor: `agm` is to find each of them.

```
python3 -I ../h15-sdists-2026-12-22/reference.py <sample> reference.json
python3 -I ast_reference.py <sample> ast_reference.json
AGM_SDIST_SAMPLE=<sample> AGM_SDIST_REFERENCE=reference.json AGM_SETUP_PY_REFERENCE=ast_reference.json \
  cargo test --release -p agm-src-pypi --test sdists -- --ignored --nocapture
```

On 2026-12-23, `ast` read 96 `setup.py` files. Of these, 3 have `setup_requires` and 17 have `install_requires` it can see. `agm` found every one of them, in every sdist whose dependencies are not static.

Where H15's reference reads the dependencies (228), `agm` reads the same, and its build requirements include H15's. Of the 33 others, `agm` now reads 30 from `setup.py` or an in-tree backend, and 447 build requirements in all (H15: 438). 11 notes remain:
- `ruamel.yaml`'s class (2 notes);
- `pypdfium2`'s `**` of a call;
- `hatchling.ouroboros`'s `ast.literal_eval`;
- `pyyaml`'s backend, which has no hook;
- two flit and poetry projects whose dependencies are dynamic;
- four backends outside the table.
