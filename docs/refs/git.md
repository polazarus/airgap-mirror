# Git and Git LFS, for `agm`

**Status:** skeleton. Used by phase 5 (`git`, DESIGN §8), in the MVP (decision 32). The study that fills it opens phase 5. The template is in [`README.md`](README.md).

## 1. Official references

- [Protocol v2](https://git-scm.com/docs/gitprotocol-v2) and [the HTTP transport](https://git-scm.com/docs/gitprotocol-http).
- [git-http-backend](https://git-scm.com/docs/git-http-backend), which serves offline, and [git-bundle](https://git-scm.com/docs/git-bundle), which crosses the gap.
- Git LFS: [the pointer specification](https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md) and [the batch API](https://github.com/git-lfs/git-lfs/blob/main/docs/api/batch.md).

## 2. What upstream publishes

Not yet studied. The plan is DESIGN §8: full history by `git clone --mirror`, bundles across the gap, smart HTTP offline, LFS objects found from pointer blobs and fetched through the batch API.

## 3. What clients fetch

To study.

## 4. What other tools do

To study.

## 5. Consequences for `agm`

To study; the plan is in DESIGN.

## 6. Checking against the real thing

Planned:

- **L1:** small real repositories and LFS pointers, from the study.
- **L3:** `git clone`, `git fetch` and `git lfs pull` against `agm serve`, on GitHub and GitLab URLs.

## 7. Watch

- Git's release notes (protocol, bundle URIs, `transfer.hideRefs`); git-lfs's releases (the batch API, its transfer adapters).

## 8. Open points

The study's questions.

## 9. Verification log

- 2026-12-15: the links of §1 resolve.
