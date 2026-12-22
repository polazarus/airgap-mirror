# A closure of pins (H5)

Recorded 2026-12-22 for `tests/closure.rs`, by `record.py` with `packaging` 26.4 (Python 3.13, `python -I record.py <downloads> <here>`).

- **Pins:** `requests>=2.31` and `click>=8.1`, for three targets: CPython 3.12 on `manylinux_2_28_x86_64`, 3.13 on `macosx_14_0_arm64`, 3.12 on `win_amd64`; extras all but `all`, `dev`, `doc`, `docs`, `test`, `tests`, `testing`.
- **`record.py`** follows the rule of `src/closure.rs`, written apart with `packaging`: for each target, each requirement whose marker holds takes the newest version that matches it with a file the target installs (Python by `requires-python` over its patch releases, wheels by `packaging.tags`), and the `Requires-Dist` of the `.metadata` of its first such wheel. It recorded what it read:
  - `pages/<project>.json`: the PEP 691 page of each of the 13 projects reached, cut: the versions from the lowest selected on, and two before it; in those, the sdists, the wheels that fit a target, and at most two other wheels each. `versions` is whole.
  - `metadata/<sha256>`: each `.metadata` file read, named by its SHA-256 (16).
  - `expected.json`: what it selected for each target.
- **`uv-<target>.txt`**: `uv pip compile --no-header --no-annotate --python-version <v> --python-platform <p>` of the two pins (uv 0.13.9), the platforms `x86_64-manylinux_2_28`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`: six versions, the same on each target. uv follows no extra.
