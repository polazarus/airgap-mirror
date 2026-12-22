# Exact inputs and a loopback PyPI (H4)

Recorded 2026-12-22 for `tests/lockfiles.rs` and `tests/e2e/pypi.rs`.

- `pyproject.toml`: a project needing `markupsafe==3.0.3`, `six==1.17.0` and, on Windows only, `colorama==0.4.6`.
- `uv.lock`: written by `uv lock --python 3.13` (uv 0.13.9, `UV_NO_CONFIG=1`).
- `pylock.toml` and `requirements.txt`: exported from it by `uv export --frozen --format pylock.toml` and `--format requirements-txt`.
- `uv-sync-downloads.txt`: the files `uv sync --frozen --python 3.13` downloaded with an empty cache on Debian 13, x86_64, glibc 2.41, logged with `RUST_LOG=uv_client=debug`: no page, no `.metadata`, nothing of `colorama`.
- `upstream/`: what the loopback PyPI serves, at the paths `served.txt` gives:
  - `root.json`: the root of `https://pypi.org/simple/?format=application/vnd.pypi.simple.v1+json`, cut to five projects (the real one listed 974,809 in 47,872,179 bytes); their serials are the real ones.
  - `simple-six.json`: six's simple page in JSON, whole. `simple-markupsafe.json`: markupsafe's, its `files` cut to version 3.0.3 (89 of 1,024; `versions` whole).
  - `json-six-1.17.0.json`: `https://pypi.org/pypi/six/1.17.0/json`, whole. `json-markupsafe-3.0.3.json`: markupsafe's, its `urls` cut to the three files below.
  - The files a sync for CPython 3.13 on `manylinux_2_41_x86_64` and 3.12 on `macosx_14_0_arm64` takes: markupsafe's sdist and its two wheels for those targets, six's sdist and wheel, and the `.metadata` of the three wheels, each checked against the SHA-256 its page gives (the two of markupsafe are the same bytes).

SHA-256 of the files:

```
883910e2c2c838e343846615f9192c2535e0ee4b247e90b13693e39c5cceef2f  pyproject.toml
e87a3a2a9d89bad726edbc5a65d73f257dc8a0f6aaedd852b1b9f9430193cba6  uv.lock
69f7ab6f3998eb98cd0527d2de145c31eaacff1e057df8ce3c5e9fd5260dbe2f  pylock.toml
c4c8d89f63731b23f38fe7d92417f885484e3754e16c6663898748359057b4a3  requirements.txt
0bd78fb6d9101e20c7d44df5524aee4fa2caf2115d81c11887c83c25501b726d  uv-sync-downloads.txt
147e7ecd83ea5b224d43595dde5ac29064295452a01c2f2611fd27aa53f79b72  upstream/json-markupsafe-3.0.3.json
d8de39dd52b73048d81a8fd78022ee2bc72f8b568bcf0d88e5d5069c302b1208  upstream/json-six-1.17.0.json
1872df69a4de6aead3491198eaf13810b565bdbeec3ae2dc8780f14458ec73ce  upstream/markupsafe-3.0.3-cp312-cp312-macosx_11_0_arm64.whl
12b4cc61a7fa288cf7667ee3f213786d9619db57fb33ff6f934afbcb5c12ec81  upstream/markupsafe-3.0.3-cp312-cp312-macosx_11_0_arm64.whl.metadata
ccfcd093f13f0f0b7fdd0f198b90053bf7b2f02a3927a30e63f3ccc9df56b676  upstream/markupsafe-3.0.3-cp313-cp313-manylinux2014_x86_64.manylinux_2_17_x86_64.manylinux_2_28_x86_64.whl
12b4cc61a7fa288cf7667ee3f213786d9619db57fb33ff6f934afbcb5c12ec81  upstream/markupsafe-3.0.3-cp313-cp313-manylinux2014_x86_64.manylinux_2_17_x86_64.manylinux_2_28_x86_64.whl.metadata
722695808f4b6457b320fdc131280796bdceb04ab50fe1795cd540799ebe1698  upstream/markupsafe-3.0.3.tar.gz
250bea1b4922b2865a16f7a64706bf2386748515ad566def7853d524f2abe6c8  upstream/root.json
c9ef0480877d05abd18803258448e3e48adf43200166d824359348d8f5af3de3  upstream/served.txt
9b64d801491ed52753881356c58debf442419d7d2210264188924118fd1008ab  upstream/simple-markupsafe.json
2459c9e9cba3dd414db30bcbf3f625b089d89e847ff2573aeb7b342bfe9f5122  upstream/simple-six.json
4721f391ed90541fddacab5acf947aa0d3dc7d27b2e1e8eda2be8970586c3274  upstream/six-1.17.0-py2.py3-none-any.whl
562042078c2752549f6d8a7c86dbc5dd708088a7be6d80672ec7b07100b72468  upstream/six-1.17.0-py2.py3-none-any.whl.metadata
ff70335d468e7eb6ec65b95b99d3a2836546063f63acc5171de367e834932a81  upstream/six-1.17.0.tar.gz
```
