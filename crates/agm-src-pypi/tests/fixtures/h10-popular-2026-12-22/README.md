# A popularity view of recorded pages (H10)

Recorded 2026-12-22 for `tests/popular.rs`.

- **`top-pypi-packages-cut.json`**: `https://hugovk.dev/top-pypi-packages/top-pypi-packages.min.json` as served on 2026-12-22 (787,638 bytes, `last_update` `2026-12-01 06:58:41`, 15,000 rows), every key kept, `rows` cut to the 13 projects whose pages and metadata [`../h5-closure-2026-12-22/`](../h5-closure-2026-12-22/README.md) recorded, in the list's order: `certifi` (4th), `idna` (5th), `urllib3` (6th), `charset-normalizer` (7th), `requests` (8th), `click` (19th), `hpack` (172nd), `h2` (173rd), `hyperframe` (175th), `chardet` (206th), `brotli` (271st), `backports-zstd` (434th), `pysocks` (517th). Cut with Python's `json`, `separators=(',', ':')` as the original.
- **The pages and metadata** are H5's: the roots are its 13 projects, and with the `latest` policy and H5's three targets every root's closure stays among them.

What the test finds: with no budget, the 13 roots select 13 versions, 24,683,018 bytes of files, what the closure of every root together selects. With half of that, 9 roots are taken (11,518,600 bytes) and `urllib3`, `requests`, `brotli` and `backports-zstd` are cut: `urllib3`'s extras bring `brotli` and `backports-zstd`, whose wheels for three targets are most of the bytes, and `requests` needs `urllib3`.
