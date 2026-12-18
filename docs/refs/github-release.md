# GitHub release assets, for `agm`

**Status:** skeleton. Used by phase 3 (`github-release`, DESIGN §8.2, §9.4), and by `uv` and git LFS binaries. The study that fills it opens phase 3. The template is in [`README.md`](README.md).

## 1. Official references

- [REST API: releases](https://docs.github.com/en/rest/releases/releases) and [release assets](https://docs.github.com/en/rest/releases/assets): listing tags and assets, the asset download redirect, the asset metadata (whether it gives a digest is for the study).

## 2. What upstream publishes

As DESIGN §9.4 has it, not yet verified by a study:

- per repository, tags and assets; an asset is downloaded at `github.com/<o>/<r>/releases/download/<tag>/<file>`, which redirects to a storage host;
- verified: the asset served after the redirect has a strong `ETag` and ranges ([`http.md`](http.md) §2);
- `/archive/` tarballs are not guaranteed byte-stable (DESIGN §8.2).

## 3. What clients fetch

To study.

## 4. What other tools do

To study.

## 5. Consequences for `agm`

To study; the plan is in DESIGN. Already decided:

- **Reading the release JSON** (R76, `agm-src-ghrel` `parse_release`, `agm-src-uv` `parse_github_release`): `tag_name` and `assets` are read with `serde_json`, and of each asset `name`, `browser_download_url`, and `size` and `digest`, which are none when absent or `null`. Every other field is skipped, whatever it holds. GitHub adds response fields without a new API version: "Any additive (non-breaking) changes will be available in all supported API versions", and its list of additive changes includes "Adding a response field" ([Breaking changes](https://docs.github.com/en/rest/about-the-rest-api/breaking-changes), read 2026-12-18). A document that is not an object is refused, and so is one where a field `agm` reads is missing, repeated or of the wrong type. The test `unknown_fields_are_ignored_floats_included` checks this.

## 6. Checking against the real thing

Planned:

- **L1:** a recorded API answer and one small asset, from the study.
- **L3:** `curl` and the clients that download assets (uv's installer, git-lfs's) against `agm serve`, with no redirect.

## 7. Watch

- GitHub's REST API changelog: asset metadata, rate limits for unauthenticated listing, the storage hosts of the redirect.

## 8. Open points

The study's questions.

## 9. Verification log

- 2026-12-15: the links of §1 resolve; an asset's headers measured ([`http.md`](http.md)).
