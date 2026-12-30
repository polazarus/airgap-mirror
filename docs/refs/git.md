# Git and Git LFS, for `agm`

**Status:** studied 2026-12-19 (G1); implemented in phase 5, closed by G10 on 2026-12-20: `agm sync` (G2), planning and the bundles of an export (G3), importing them (G4), serving clones and fetches (G5) and from a static tree (G7), Git LFS (G8, G11), and single files at the forges' raw URLs (G9). Used by phase 5 (`git`, DESIGN §8), in the MVP (decision 32). Decisions 56–58 answer the study's questions.

Studied with `git` 2.47.3 and `git-lfs` 3.6.1 on Debian 13, against `github.com` and `gitlab.com` and a local `git http-backend`. The template is in [`README.md`](README.md).

## 1. Official references

- [Protocol v2](https://git-scm.com/docs/gitprotocol-v2) and [the HTTP transport](https://git-scm.com/docs/gitprotocol-http).
- [git-http-backend](https://git-scm.com/docs/git-http-backend), which serves offline; [git-bundle](https://git-scm.com/docs/git-bundle) and [the bundle format](https://git-scm.com/docs/gitformat-bundle), which cross the gap; [git-pack-objects](https://git-scm.com/docs/git-pack-objects), which writes a bundle's pack.
- Git LFS: [the pointer specification](https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md) and [the batch API](https://github.com/git-lfs/git-lfs/blob/main/docs/api/batch.md).

## 2. What upstream publishes

All measured on 2026-12-19.

**Refs** (`git ls-remote`, lines, peeled tags included in the tags):

| Repository | All | Branches | Tags | Pull or merge requests | Other |
|---|---|---|---|---|---|
| `github.com/rust-lang/rust` | 115,354 | 10 | 334 | 114,994 | 15 |
| `github.com/tokio-rs/tokio` | 6,080 | 82 | 419 | 5,577 | 1 |
| `github.com/BurntSushi/ripgrep` | 1,941 | 16 | 550 | 1,374 | 0 |
| `github.com/BurntSushi/memchr` | 291 | 9 | 96 | 185 | 0 |
| `gitlab.com/gitlab-org/gitlab-runner` | 47,928 | 483 | 1,096 | 1,169 | 45,179 |

`git clone --mirror` copies every one of them. For memchr that is 15,660 KiB and 3,134 objects, against 12,588 KiB and 1,911 for branches and tags. Pull-request refs hold commits nobody has reviewed.

**Smart HTTP:** GitHub answers with and without `.git`; GitLab redirects the form without it (`301` to `….git/info/refs`). Both ignore the case of owner and repository (`burntsushi/MEMCHR`). Without a `service`, GitHub answers `403`, and for a push `401`. GitHub's v2 capabilities are `ls-refs=unborn`, `fetch=shallow wait-for-done filter`, `server-option`, `object-format=sha1`. It gives a commit that no ref names when asked by id, with protocol v0 too.

**`raw.githubusercontent.com/<o>/<r>/<ref>/<path>`:** `<ref>` can be a branch (also one with a `/`, `ag/ai-policy`), a tag, `refs/heads/<branch>`, `HEAD`, a full commit id or a short one. A file is `200`, `text/plain; charset=utf-8`, `cache-control: max-age=300`, with a 64-hex `ETag`; a directory is `404`. GitLab's form is `/<path>/-/raw/<ref>/<file>`. Measured again for G9 (2026-12-19):

- **Type:** GitHub tells it from the content, not the name. HTML, CSS and scripts are `text/plain; charset=utf-8`, PNG is `image/png`, SVG `image/svg+xml`, zip `application/zip`; PDF, gzip, xz, zstd and text that is not UTF-8 are `application/octet-stream`. GitLab gives PDF its own type.
- **Headers:** `x-content-type-options: nosniff`, `content-security-policy: default-src 'none'; style-src 'unsafe-inline'; sandbox`, `access-control-allow-origin: *`; ranges work. A symbolic link is a file that holds its target, a submodule a `404`, and `//` in a path a `307` to the plain one (agm: `400`).
- **LFS:** `raw.githubusercontent.com` gives the pointer, `media.githubusercontent.com/media/<o>/<r>/<ref>/<path>` the object (`404` for a file that is no pointer), and `github.com/<o>/<r>/raw/<ref>/<path>` is a `302` to whichever fits. GitLab's `/-/raw/` gives the object.
- **A name that is a tag and a branch** (`v1.1.0` of `gitlab-org/gitlab-test`) is the tag on GitLab, as in git. Not measured on GitHub. GitLab answers `404` for `refs/heads/<branch>`, which agm gives.

**LFS:** `POST <repo>.git/info/lfs/objects/batch` works with no account on both. An unknown object is a per-object `404` inside a `200`. GitHub's `href` is a signed URL on `github-cloud.githubusercontent.com`, valid one hour (`expires_in` 3600), whose query names a key and an actor: never log or store it, as for release assets. GitLab's is `https://gitlab.com/<repo>.git/gitlab-lfs/objects/<oid>`, unsigned. GitHub answers as `application/json`, GitLab as `application/vnd.git-lfs+json`; a repository GitHub does not show is `401`, and an empty list of objects `422` (2026-12-19). The downloads count against the bandwidth quota of the repository's owner.

## 3. What clients fetch

Against `git http-backend` in a small CGI server:

| Client action | Result |
|---|---|
| `git clone`, with and without `.git`, `--depth 1` | works |
| `git fetch <url> <commit id>`, protocol v2 (git's default) | works for any object in the repository, **hidden refs' commits included** |
| the same, protocol v0 | refused (`Server does not allow request for unadvertised object`) unless `uploadpack.allowAnySHA1InWant` is set; GitHub allows it |
| `git clone --filter=blob:none` | the filter is ignored with a warning unless `uploadpack.allowFilter` is set |
| `git push` | `403` |

Requests are a `GET …/info/refs?service=git-upload-pack` and `POST …/git-upload-pack`; larger bodies arrive with `Content-Encoding: gzip`, and the client sends `Git-Protocol: version=2`, which the backend wants as `GIT_PROTOCOL`.

## 4. What other tools do

Not studied: the MVP serves real bare repositories through git's own backend (decision 4), so no other mirror's layout matters to it.

## 5. Consequences for `agm`

- **Refs:** fetch `refs/heads/*` and `refs/tags/*`, not `--mirror` (decision 56).
- **Bundle bytes are not reproducible by default.** `git bundle create` reuses the mirror's own deltas, so the same refs give other bytes from another packing (memchr: `d12d…` and, after a `repack`, `6ee9…`). A full repack with 4 threads gave other bytes on each run. The same bytes came from three packings of tokio only with **all** of: one thread, `--no-reuse-delta --no-reuse-object`, `pack.useBitmaps=false` (a bitmap changes the order of the walk), and the tips in a fixed order. They still depend on git's version. It costs 6.1 s against 0.5 s for tokio (52,914 objects), and the pack is smaller (11.0 MB against 19.4) (decision 57).
- **Cost of packing this way** (2026-12-19, git 2.47.3, 4 cores, 7.6 GB of memory; every branch and tag, by hand with the options of protocol §5.3). "Reused" is the same pack with the mirror's deltas, for comparison:

  | Repository | Objects | Fetch | Reused | Reproducible | Peak memory | Size, reused → reproducible |
  |---|---|---|---|---|---|---|
  | `github.com/git/git` | 426,732 | 34.5 s | 10.5 s | 149.4 s | 685 MiB | 331 MB → 146 MB |
  | `github.com/rust-lang/rust` | 3,654,672 | 176.3 s | 65.9 s | 933.9 s | 2,550 MiB | 1,111 MB → 819 MB |

  The `rust-lang/rust` run shared the machine with builds and tests, so its times are upper bounds.
  An increment is cheap: the last 200 merges of `git/git` took 2.7 s and 130 MiB, for 1.3 MB, and those of `rust-lang/rust` 17.2 s and 661 MiB, for 14 MB. The `git/git` increment packed from a second mirror, repacked with other depth and window and with a bitmap and a commit graph, had the same bytes, `--thin` included.
- **agm writes the bundle's header itself:** `git bundle create` takes none of those options. The header is text (`# v2 git bundle`, `-<id>` per prerequisite, `<id> <ref>` per ref, an empty line) and the pack follows. `git bundle verify` and `git fetch` accept the result.
- **A transition may need no bundle.** When refs only move to commits the base has, or are deleted, `git bundle create` refuses (`Refusing to create empty bundle`, exit 128). Such a transition lists no bundle for that repo, and an import checks the objects, not the bundles (protocol §6.3 step 1).
- **A prerequisite is a commit every base reaches, not one every base names** (G3). `main` moves between two releases, so with two allowed bases no ref of `main` is named by both, and the bundle would carry the whole history again.
- **Force-pushes work:** with the old tips as prerequisites, the bundle of a rewritten memchr branch was 31 KB, and verified against the base.
- **Importing a bundle needs no `git bundle`** (G4): `git index-pack --stdin --fix-thin` takes the pack after the header as a stream, so a bundle is never copied to a file of its own. It does not check connectivity: `git rev-list --objects --quiet --stdin` does, with the tips already checked as `^<id>`.
- **One `update-ref` transaction cannot replace `a` by `a/b`**, or the reverse: `'refs/heads/a' exists; cannot create 'refs/heads/a/b'`, loose or packed (git 2.47.3, 2026-12-19). Two transactions in one `update-ref --stdin`, deletions first, can.
- **`refs/agm/` hiding is tidiness, not access control.** `transfer.hideRefs` keeps the refs out of the advertisement, but protocol v2 gives a hidden commit to a client that knows its id. A commit upstream removed by force-push stays readable on the site until `keep` drops its root, as it does on GitHub. And the dumb `info/refs` file that `git update-server-info` writes **lists** the hidden refs: `http.getanyfile` must be `false` on the smart server, and a static tree must write its own `info/refs`, as `agm static` does (G7).
- **Server settings**, given by `agm serve` on git's command line: `transfer.hideRefs=refs/agm`, `http.getanyfile=false`, `http.receivepack=false`, `uploadpack.allowAnySHA1InWant=true` and `uploadpack.allowFilter=true`, as GitHub does. The last one costs the server CPU.
- **`ls-remote`** lists every ref, pull requests included (7.2 MB for `rust-lang/rust`): only `--heads` and `--tags` filter at the server, and they leave HEAD out. It is one request when nothing moved.
- **Isolation:** git runs with `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_TERMINAL_PROMPT=0` and no hooks, so that no setting of the host changes what it writes.
- **Checks:** `git fsck --strict` passed on memchr, tokio and the LFS sample (0.8 s, 2.3 s, 0.03 s). Old histories elsewhere may fail it, so the check that decides is connectivity (protocol §3.4).
- **Finding LFS pointers:** list the blobs under 1 KiB, then read those. Listing memchr's took 0.03 s.
- **A pointer may have no object, or no filter** (2026-12-19): `gitlab.com/gitlab-org/gitlab-test` has an `.iso` pointer whose object GitLab answers `404` for, and which no `.gitattributes` line names, so `git lfs pull` never asks for it. A missing object is a note, not a failure.
- **`.lfsconfig` is the client's too:** its `lfs.fetchexclude` makes `git lfs pull` skip files (`seeraven/lfs-example`), which `agm` mirrors all the same; its `lfs.url` sends clients to another server, which `agm` mirrors at its own name if the operator allows its host (G11). `github.com/Kitware/VTK-m` names `https://gitlab.kitware.com/vtk/vtk-m.git/info/lfs`, with 205 objects of 88.7 MB at its tips (2026-12-19).

## 6. Checking against the real thing

- **L1:** small repositories built by the tests with fixed names and dates, so their ids are constant; a recorded pointer file and batch answers. No network.
- **L2:** `tests/e2e/git.rs`, real git and cargo against `agm serve`: seeds, increments, force-pushes, lost bundles, protocols v0 and v2, a git dependency and its update, and `git lfs pull` with a hole and an object that is not mirrored. No network.
- **L3 (by hand):** `scripts/refcheck-git.sh` (G6): one small GitHub and one GitLab repository synced, carried, listed against upstream, cloned and fetched from `agm serve`, 17 raw URLs compared with the forges' answers (G9), and a cargo git dependency built. With LFS (G8), `github.com/seeraven/lfs-example` is pulled with the real `git-lfs`, and every object of `gitlab.com/gitlab-org/gitlab-test` that upstream has is fetched; no signed URL may be left in any store. `github.com/Kitware/VTK-m` is pulled through the LFS server it names (G11). The whole check downloads some 150 MB and takes two minutes.

## 7. Watch

- Git's release notes (protocol, bundle URIs, `transfer.hideRefs`, changes to packing, which change bundle bytes); git-lfs's releases (the batch API, its transfer adapters).

## 8. Open points

The study's questions are decided: branches and tags only (56), reproducible bundles that are kept (57), clone and fetch before D5, the rest after (58).

A clone is never served during an activation, since only one process opens the store. A client that read the refs before an import still gets them after it (tested, G6): the fallback root keeps them. Request bodies go to git without a length, whether the client sent one or a chunked body.

## 9. Verification log

- 2026-12-30, L1 (R35): cargo 1.100.1 takes a git dependency from `agm serve` with its own git and with `CARGO_NET_GIT_FETCH_WITH_CLI=true`, which GitHub's runner image sets; `git` there reads the proxy and CA from git's settings, not cargo's (`tests/e2e/git.rs`).
- 2026-12-19, L3 (G11, scripts/refcheck-git.sh): git-lfs 3.6.1 cloned github.com/Kitware/VTK-m from `agm serve` and pulled its 208 LFS files through gitlab.kitware.com, the server its `.lfsconfig` names, answered by the site, with a clean `git lfs fsck`; the checks of G6 to G9 passed again.
- 2026-12-19, L3 (G9, scripts/refcheck-git.sh): 17 raw URLs of the four repositories, on `raw.githubusercontent.com`, `media.githubusercontent.com`, `github.com/…/raw/` and GitLab's `/-/raw/`, gave the status and the bytes of the forges from `agm serve`, and on the raw host the same content type.
- 2026-12-19, cgit 1.2.3 (Debian 13's package) behind nginx 1.26.3 and fcgiwrap, over the bare repositories of that site, with the configuration of `docs/operator.md` §6.3: the list, log, tree, file and refs pages work, for a user who does not own the repositories too (`GIT_TEST_ASSUME_DIFFERENT_OWNER`); no page names a ref of `refs/agm/`, and the clone URLs are the forges'.
- 2026-12-19, L3 (G8, scripts/refcheck-git.sh): git-lfs 3.6.1 pulled the 4 LFS files of github.com/seeraven/lfs-example from `agm serve` with a clean `git lfs fsck`, and fetched the 9 objects of gitlab.com/gitlab-org/gitlab-test that upstream has; the checks of G6 and G7 passed again.
- 2026-12-19, L3 (G7, scripts/refcheck-git.sh): the same two repositories behind nginx 1.26.3 over the static tree: the same 54 branches and tags, the same clones with a clean fsck, and the same cargo build with `net.git-fetch-with-cli`.
- 2026-12-19, "dumb" HTTP measured (G7) with git 2.47.3 and cargo 1.100.1 against a plain file server: clone, `--single-branch`, `-b <tag>`, `--filter` (ignored), submodules and a fetch by id work; `--depth` is refused (`dumb http transport does not support shallow capabilities`); cargo fails with `invalid content-type` (libgit2) unless `net.git-fetch-with-cli` is set. git asks for each object loose before it looks in the packs: a few `404`s a clone, which `agm wishlist --from-log` leaves out.
- 2026-12-19, L3 (G6, scripts/refcheck-git.sh): github.com/SergioBenitez/version_check and gitlab.com/gitlab-org/release-cli synced (1997584 bytes of bare repositories), carried and served; git 2.47.3 listed the same 54 branches and tags as upstream, cloned both, shallow too, with a clean fsck, and fetched their first commits by id; a push is 403 and an unmirrored repository 404; cargo 1.100.1 built a git dependency at d77ef9f27cc3.
- 2026-12-19, G5: `BurntSushi/memchr` and `ripgrep` synced, carried and served by the real binary: one clone of ripgrep in 0.7 s, 24 at once in 6.8 s with none failing and 16 MiB of memory in `agm serve` itself; 12 clones and 12 raw requests killed halfway left no git process.
- 2026-12-19, G4: `tests/e2e/git.rs` runs sync, plan, export, sign and import with the system's git 2.47.3 on both sides.
- 2026-12-19, G3: sync, plan, seed export, `verify --online` and `gc --online` of `github.com/BurntSushi/memchr` and `github.com/rust-lang/.github` with the real binary; two exports were byte-identical, the first in 4.6 s and the second in 0.3 s, without packing. The packing costs of §5.
- 2026-12-19, G2: `agm sync` of `github.com/BurntSushi/memchr` and `gitlab.com/gitlab-org/cli`, 7.4 s, and 1.4 s again with nothing to fetch. For a repository it does not show, GitHub asks for an account rather than answer `404`, so git says `could not read Username`.
- 2026-12-19, G1 study: the measurements above, with public unauthenticated requests. No code changed.
- 2026-12-15: the links of §1 resolve.
