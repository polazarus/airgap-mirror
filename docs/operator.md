# Operator guide

How to run `agm`: what to run on which machine, and in what order. It covers what `agm` does today: crates.io from lockfiles, pins, popularity views and full mirrors, apt repositories, GitHub release assets, rustup repositories and git repositories (DESIGN §11.3, the MVP of decision 32), and PyPI and uv with the Python builds it installs (phase 4), in mode 0: channels, nothing sent back (`docs/modes.md`). Each command's `--help` has the details. Where this guide and a command disagree, the command is right and this guide has a bug.

## 1. Machines

| Machine | Network | Runs |
|---|---|---|
| **Online host** | internet | `sync`, `plan`, `export`, `sign`, `bootstrap`, `gc --online`, `verify --online` |
| **Fetch host** (split layout) | internet | `candidate`: no key |
| **Sign host** (split layout) | none | `check-candidate`, `export`, `sign`: the key |
| **Media station** | none, or the online side's LAN | `copy`, `iso`, `join`: writing and checking transfer media |
| **Site** | air-gapped | `init`, `trust`, `import`, `status`, `holes`, `verify`, `gc`, `backup`, `static` |
| **Server** | air-gapped, near the clients | `agm serve`, or a web server over the static tree |

- **Small deployment:** one online host, which also signs and writes media, and one offline machine that is the site and the server. `agm` is the site's CA.
- **Larger deployment:** the server is its own machine, run by whoever runs web servers, serving the static tree (§6.2). A media station and a scanner can sit between the media and the site (`docs/modes.md` §3.3). Splitting signing from fetching (protocol §9.5, §2.5 here) is being built in phase 7: the fetch host's candidate (J3, §2.5) and the sign host's check (J4, §2.6) are done; volumes written from the check come with J5.

Every machine runs the same `agm` binary: one static file for x86_64 Linux, with no dynamic libraries, so it runs on any Linux distribution, including RHEL 9 and Debian 12. Nothing else is installed, apart from `git` (2.29 or later) where git repositories are mirrored, on the online host, the site and the server (§3.2), and, for ISO images, `xorriso`. Every command below runs as root, or as the user that owns `/srv/agm-*`.

## 2. The online host

### 2.1 Set it up

No release is published yet: from the repository root, build `agm` from its source, with a current stable Rust (tested with 1.100), the `x86_64-unknown-linux-musl` target and `musl-gcc` (Debian and Ubuntu: the `musl-tools` package; `ring`'s C is compiled with it), and install the static binary:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --bin agm --target x86_64-unknown-linux-musl
install -m 0755 target/x86_64-unknown-linux-musl/release/agm /usr/local/bin/agm
mkdir -p /srv/agm-online/inputs && cd /srv/agm-online
```

With a distribution's Rust instead of rustup, install its musl standard-library package; if your musl compiler is not `musl-gcc`, set `CC_x86_64_unknown_linux_musl` to it. `file /usr/local/bin/agm` says `statically linked`, and `agm bootstrap` ships this binary when no `--binary` is given (§3.1). The repository's `.cargo/config.toml` links a plain static executable (not a static PIE) for the musl target and names `musl-gcc` for `ring`.

`agm.toml`, in the online directory (`--online`, default `./agm-online`):

```toml
[repository.crates-io]
kind      = "cargo"
lockfiles = ["inputs/**/Cargo.lock"]   # the projects to support, exactly
pins      = []                         # crates to carry with their whole closure

[channel.weekly]
cadence = "weekly"
overlap = 4            # a site up to 3 releases behind still applies the next one
seed    = "quarterly"
```

- **Lockfiles** are the way to say what a site needs. Copy each project's `Cargo.lock` under `inputs/`. Each entry is mirrored exactly as named; nothing else is added (decision 30). A project the site later changes needs its new lockfile here.
- **Pins** (`"tokio@1.40"`, `"serde@=1.0.210"`) carry a crate with every dependency it could need, optional ones included. That is large: one pin can bring hundreds of crates (DESIGN §7.3). Prefer lockfiles. An optional dependency that cannot be met is left out with a note, never cutting the crate.
- **Holds, removals and other fields:** `hold = ["tokio@1.40"]` allows only versions matching the requirement for that crate wherever it is selected (it does not force the crate in); `drop = ["windows-sys"]` removes every version of a crate at once, overriding `stick`; `dev_deps = true` also follows development dependencies. `base_url` (default `https://static.crates.io`) changes the host of `.crate` files, and `names_refresh` (default `7d`) sets how often the database dump is read; both belong to an upstream, or to a repository without `from`, which is its own upstream. The snapshot still carries upstream's `config.json`, whose `dl` names `static.crates.io`; a client of a custom `base_url` must override that download URL or map `static.crates.io` to the site.
- **Popularity views** carry the crates most people use, for sites whose projects are not known in advance (DESIGN §6, decision 42):

  ```toml
  [repository.crates-top]
  kind     = "cargo"
  roots    = [{ rank = "recent", top = 5000 }]        # the top 5,000 by 90-day downloads
  versions = { policy = "cover-recent", threshold = 0.8, max = 4 }
  budget   = "10GiB"                                  # the roots' size at most; mandatory entries may exceed it
  stick    = 26                                       # new snapshots a version stays once dropped
  exclude  = ["windows-*"]                            # never a root; still a dependency
  ```

  - Every field but `roots` may be left out: `top` is 5,000 and `versions` covers 80 % of each crate's recent downloads with at most 4 versions, about 4 GB on 2026-12-17 (DESIGN §11.3). `rank = "all-time"` ranks by all downloads; both rankings may be listed, each once. `budget` and `stick` may also be set on a view without `roots` (`budget` bounds the roots, so it has no effect without them; `stick` ages every cargo view's versions).
  - `versions` takes `policy = "latest"`, `"latest-per-major"` (with `max` lines; every line if left out), `"latest-n"` (with `n`) or `"cover-recent"` (with `threshold`, a share up to 1, 0.8 if left out, and `max` versions; no bound if left out).
  - A view with `roots` makes `agm sync` read the crates.io dump for the popularity list, at once if the last read did not keep it; it notes how many versions the dump lists that no `.crate` URL can carry. `pins`, `lockfiles`, `hold` and `drop` work as above beside the roots. `agm config show` prints the roots, the policy, the budget and `stick` as parsed.
- **A full cargo mirror** (`mode = "full"`) carries every version of every crate, yanked ones included: 910 GB on 2026-12-14, growing about 11 GB a week (DESIGN §11.3). It takes `drop` only, plus `base_url` and `names_refresh` on its upstream (or on a repository without `from`); the fields that select are refused. The crates and sizes are the dump's, so the first sync reads it (keeping the popularity list), and the space check counts the bytes before any `.crate` file is fetched. A version whose text no `.crate` URL can carry is left out with a note.
- **Configure the channel before the first export.** Releases are numbered per channel; the first one carries everything.
- **Upstreams and views** (DESIGN §10). To serve two selections of one source, such as Debian in full for large sites and a subset for small ones, declare the source once as `[upstream.<id>]` and each selection as a `[repository.<id>]` with `from = "<id>"`. A view only narrows its upstream: `agm` refuses anything the upstream lacks. It downloads once per upstream, and an index two upstreams list once. A repository without `from`, as above, is its own upstream.
- **apt repositories** (Debian, Ubuntu, a vendor's, a PPA). Declare the archive once as an upstream, then the views sites receive:

  ```toml
  [upstream.debian]
  kind       = "apt"
  releases   = ["trixie"]
  archives   = [
    { url = "https://deb.debian.org/debian", suites = ["{release}", "{release}-updates"] },
    { url = "https://deb.debian.org/debian-security", suites = ["{release}-security"],
      also = ["https://security.debian.org/debian-security"] },
  ]
  components = ["main"]
  arch       = ["amd64"]                 # `all` is always added
  indexes    = ["sources"]               # beyond the defaults; also "contents", "icons", "installer"
  keyring    = "/usr/share/keyrings/debian-archive-keyring.pgp"

  [repository.debian-13]                 # the whole suite (mode "full", the default)
  from = "debian"

  [repository.debian-13-dev]             # a subset: the pins with what they need
  from       = "debian"
  mode       = "subset"
  pins       = ["build-essential", "git", "curl"]
  build_deps = true                      # and what `apt-get build-dep` needs for their sources

  [repository.vscode]                    # a vendor's archive that keeps every version
  kind       = "apt"
  mode       = "newest"
  versions   = 3
  archives   = [{ url = "https://packages.microsoft.com/repos/code", suites = ["stable"] }]
  components = ["main"]
  arch       = ["amd64"]
  keyring    = "inputs/microsoft.asc"    # the vendor's key, fetched once and checked by hand
  ```

  - Archives are fetched over `https://`; `{release}` expands to each of `releases`. `also` names the other hosts clients reach the same archive under. The `keyring` checks every `InRelease` on this host and travels to the site with the snapshot.
  - **`full`** serves the suite as upstream signs it: 100–150 GB for Debian main amd64 (§10). **`subset`** carries the closure of `pins` (`Pre-Depends`, `Depends`, `Recommends`, every alternative and provider, and every `Essential` and `required` package), and still serves upstream's indexes: a package left out fails at download. With `sources`, it carries the source of each package, and `build_deps = true` adds what building those sources needs. **`newest`** with `versions = N` carries the newest N versions of each package, for vendors whose index lists every release they ever made.
  - `agm sync` reports what a subset's closure could not satisfy, and the sources no `Sources` lists. A vendor's dependencies on the distribution (Docker's on `iptables`) are not in its own archive: pin them in the distribution's repository.
- **`github-release` repositories** mirror selected release assets from one or more GitHub repositories (F2, decisions 44–47):

  ```toml
  [repository.release-assets]
  kind = "github-release"
  assets = { "BurntSushi/ripgrep" = { tags = "latest", files = ["*x86_64-unknown-linux-musl*"] },
             "git-lfs/git-lfs" = { tags = "latest-n:2", files = ["*linux-amd64*", "*linux-arm64*"] },
             "example/project" = { tags = ["v2-*", "v1.0.0-rc1"], files = ["*"] } }
  ```

  Each map value strictly takes `tags`, `files` and optional `n`; normalized duplicate keys such as `o/r` and `https://github.com/o/r` are errors rather than silently replacing one another. defaults are `tags = "latest"` and `files = ["*"]`. Use `latest-n:N` or `latest-n` with `n = N`, an explicit tag, or `*`/`?`/`[...]` tag and asset globs. `latest`, `latest-n` and tag globs skip drafts and prereleases; an explicit tag may select a prerelease, and draft visibility is GitHub's response. Every glob must match something. An empty match or a listed asset's `404` fails that view as a selection/upstream-moved error and leaves its previous selection intact. Owner/repository segments and tags/asset names are limited to `[A-Za-z0-9._+-]` (100/100/255 bytes); `/`, non-ASCII, `%`, spaces and `.agm-` segments are refused, including in snapshot roots. `/archive/` is not mirrored.

  Without a token, all GitHub views on this fetch host share `github-api-budget.json`: at most 20 unauthenticated core API calls in the hour from the first call, recorded before each request, reserving 40 of GitHub's 60 for urgent fixes. Call 21 is refused before network I/O. The budget file records which auth class owns the last remote `remaining`/`reset`; switching between tokened and untokened syncs clears those remote headers before preflight but never resets the shared unauthenticated counter/window, so one class cannot block or authorize the other. To use GitHub's authenticated limit instead, set `GITHUB_TOKEN` in the fetch host's environment for `agm sync`. The token is read once, kept only in memory and sent only on the initial `api.github.com` request—never to asset downloads, redirects or storage hosts, and never written to state or logs. `403`/`429` fails once with its reset/`Retry-After`; `agm` does not retry. API metadata redirects are refused before rate-limit recording or parsing, so no redirect target is requested and only the initial allowance/auth class is used; asset redirects still work. API metadata is cached with ETags/Links. Every selected asset's exact canonical GitHub URL is validated before download. Published digest/size is checked before storage and against the known index entry on a 304 (null digests are hashed on arrival). Fetch-index changes remain staged until the whole selection succeeds, so a listed-asset 404 leaves the old selection and index usable together.

  After `plan`/`export`/`import`, clients fetch the original `https://github.com/<owner>/<repo>/releases/download/<tag>/<asset>` through the site's DNS and CA. The site answers the bytes directly with `200`, not a redirect; an unknown path is `404` and a payload hole is `410`. No `api.github.com` or signed storage hostname is served. The setup page lists every URL (§5).
- **`rustup` repositories** (F3). Configure exactly one independent repository; `from`/upstream views are not accepted:

  ```toml
  [repository.rust-toolchains]
  kind       = "rustup"
  toolchains = ["1.100.1", "nightly-2026-12-17", "stable",
                { beta = "latest-n", n = 2 }]
  hosts      = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]
  targets    = ["wasm32-unknown-unknown"]
  profile    = "default"
  components = ["rust-src", "clippy"]
  formats    = ["xz"]
  ```

  - **One repository, explicit hosts:** online configuration refuses a second rustup repository. Every two distinct rustup roots overlap on `static.rust-lang.org`/`sh.rustup.rs`, even with disjoint leaves, so a site subscribes to at most one (decision 52). `toolchains` and `hosts` are required, non-empty and distinct (1–1,024 each); there is **no native-host default**. `targets` and `components` default to `[]` and take at most 1,024 distinct names; inline `latest-n` takes 1–1,024. Unknown fields and duplicates are errors.
  - **Selectors and aliases:** toolchains may be explicit versions, dated `stable`/`beta`/`nightly` channels, tracking channels, or `latest-n`. Only exact `https://static.rust-lang.org/manifests.txt` resolves `latest-n`, online only; it is never served. Point releases count separately. Every selected tracking/latest-N release carries dated and versioned manifests, with only the newest selected release per channel also carrying the canonical tracking alias; explicit/dated-only selections carry only their own path. **Every required alias and its own `.sha256` and `.asc` is mandatory** (decisions 48, 55). The `.sha256` is checked before the manifest, then the `.asc` is carried unchecked; aliases of one release must have identical manifest bytes/hash. Explicit partial versions and unspecified-beta aliases are allowed only when major/minor match and any requested patch/numeric beta suffix matches the manifest's actual release; channels never cross.
  - **Profiles, components and failures:** `profile` defaults to `default` and accepts `minimal`/`default`/`complete`; `formats` defaults to `["xz"]`. Extra components use rustup names, with manifest renames and wildcard targets applied; `targets` add `rust-std`. Global profile entries inapplicable to a host are skipped, but **every unavailable explicit or applicable component/target fails before payload download with all names reported** (decision 53). Rustup deprecates `complete` and it commonly fails (on the studied stable host, `miri` and `rustc-codegen-cranelift`); there is no force-like override (decision 51). A selected target advertising zst is refused rather than silently downgraded (decision 54).
  - **Compression:** `["xz", "gz"]` carries xz and also gzip when that pair is advertised (both when both exist). `["gz"]` is refused when xz exists because rustup prefers xz. When xz is absent, gzip's `else url` fallback is carried even with the default `["xz"]`, so the raw manifest remains installable (decision 49).
  - **Installers and preflight:** every host always carries both current and `release-stable.toml`-named archive `rustup-init[.exe]` binaries and their mandatory verified sidecars, plus `release-stable.toml` and `sh.rustup.rs/`; no older archive is selected (decision 50). Real Linux sidecars use named `*./`; the recorded current/archive Windows sidecars are identical bare 64-hex hashes plus LF. Manifests publish no component byte sizes, so there is **no byte-size preflight guarantee**: unknown-length payloads are counted as files, and actual hashes/sizes are checked on arrival and recorded in the authoritative online selection.
- **`git` repositories** (phase 5): clients clone and fetch them from their own URLs, through `agm serve`, or with some limits from a static tree (§5). A repository is a group of git repos that update together:

  ```toml
  [repository.git-rust]
  kind  = "git"
  repos = ["github.com/tokio-rs/tokio", "gitlab.com/gitlab-org/cli"]
  ```

  - Write each repo without `https://` and without `.git`; 1 to 1,024 of them. Every branch and tag is mirrored with its full history, and pull requests are not (decision 56).
  - `agm` uses the host's `git` (2.29 or later), without its configuration and without credentials: public repositories only. Behind a proxy that has its own CA, set `GIT_SSL_CAINFO`.
  - **Cost of an export:** the first export of a repo packs its whole history on one thread, so that its bytes are reproducible: 2.5 minutes and 0.7 GiB of memory for `git/git`, 16 minutes and 2.5 GiB for `rust-lang/rust` (`docs/refs/git.md` §5). Later releases pack only what is new, in seconds. The bundle stays in the store as long as the release that carried it is in the history, so plan for twice the size of each repo. A bundle is never split between volumes: `--volume-size` must hold the largest.
  - **On the site:** `git` 2.29 or later must be installed (its `http-backend` included, which some distributions package apart), and the bare repositories are in `git/` of the store. If a git bundle is lost or damaged on the way, the import says `payload-missing`, counts the transition as `waiting` and leaves the group at its previous release: import an intact copy, or the next release. If `agm verify` reports a bare repository, remove that directory and import a newer seed.
  - **Git LFS:** `lfs` says which objects come with the repos: `"tips"`, the default, those of the files at the tip of each branch; `"tags"`, those and the files of each tag; `"all"`, those of the whole history; `"none"`. One value for the group, or one per repo:

    ```toml
    lfs = { default = "tips", "github.com/example/datasets" = "all" }
    ```

    The space check counts them. Their downloads use the bandwidth quota of the repo's owner on GitHub, so choose `"all"` with care. `agm sync` notes the objects that upstream lacks itself, and leaves them out. A repo may keep its objects on another server, which its `.lfsconfig` names. `agm sync` then says so and takes none, until you allow that host, after a look at whose it is:

    ```toml
    lfs_servers = ["gitlab.kitware.com"]     # for github.com/Kitware/VTK-m
    ```

    From the next release on, the sites serve that name too: clients must resolve it, and the setup page lists it. If such a server fails or wants an account, the whole group keeps its previous selection; `lfs = { "<repo>" = "none" }` goes on without its objects. An object lost on the way is a hole, listed by `agm holes`.
  - If one repo of the group fails, the group keeps its previous selection; the next sync fetches only what is missing. The sync cannot know the size of a repo before it fetches it, so the space check does not count it, only its LFS objects.
- **`pypi` repositories** (phase 4): projects of PyPI from the operator's exact inputs, their pins, and the most downloaded projects under a budget, for a matrix of targets. At most one per online directory.

  ```toml
  [repository.pypi]
  kind         = "pypi"
  targets      = [{ python = ["3.12", "3.13"], platform = ["manylinux_2_28_x86_64"] },
                  { python = ["3.12"], platform = ["macosx_14_0_arm64", "win_amd64"] }]
  requirements = ["inputs/**/uv.lock", "inputs/**/pylock*.toml", "inputs/**/requirements*.txt"]
  pins         = ["django>=4.2,<5", "requests[socks]"]
  extras       = { default = "all", deny = ["all", "dev", "doc", "docs", "test", "tests", "testing"] }
  ```

  - **Targets:** each entry is every CPython version of `python` (`3.13`, or `3.13t` when free-threaded) on every platform of `platform`, written as a wheel's platform tag: `manylinux_<glibc>_<arch>` (or `manylinux2014_<arch>`), `musllinux_<musl>_<arch>`, `macosx_<version>_<x86_64|arm64>`, `win_amd64`, `win32`, `win_arm64`. Give the oldest glibc or macOS the clients run: a target takes the wheels of its version and earlier ones. To read a client's, run `python -m pip debug --verbose` on it: under `Compatible tags`, its first `manylinux_<glibc>_<arch>`, `macosx_<version>_<arch>` or `win_<arch>` tag is the platform, and `cp3NN` the Python (pip 26.3.1 on Debian 13 lists `manylinux_2_41_x86_64` and `cp313`, 2026-12-23). `ldd --version` gives the glibc alone. Each target adds its wheels: one Linux, one macOS and one Windows target cost about three times one.
  - **Inputs** are files placed in the online directory, by glob, read by their name: `uv.lock`; `pylock.toml` or `pylock.<name>.toml` (PEP 751); anything else as a requirement file in which every requirement is `name==version` with its `--hash=sha256:` options, as `uv pip compile --generate-hashes` or `uv export` writes one. A requirement without hashes is a pin; one with hashes must be `name==version`. Each is read for the targets: a package whose markers hold for no target (a Windows-only one, for Linux targets) is left out, and of each version only the wheels a target installs are taken, with its sdist. What an input takes from elsewhere than PyPI (git, a path, another index) is printed as a note and not mirrored.
  - **Making the inputs**, with uv, in each project the site's users build, then copied under `inputs/` (one directory per project keeps their names apart):

    ```sh
    uv lock                                                   # uv.lock, read as it is
    uv export --format pylock.toml -o pylock.toml             # or a PEP 751 lock
    uv export --format requirements-txt --no-emit-project -o requirements.txt
    cp uv.lock /srv/agm-online/inputs/<project>/uv.lock
    ```

    `uv.lock` is the simplest: `agm` follows its workspace. A requirement file must hold requirements only: without `--no-emit-project`, uv writes `-e .` for a project with a build system, an option `agm` refuses, and the repository keeps its previous selection. `uv pip compile --generate-hashes requirements.in` writes one too. A lock made for other platforms is fine: each entry is read for the targets.
  - **Pins** (`pins`, and requirements without hashes) are closed over their dependencies: for each target, the newest version of each requirement that has a file the target installs, then what its wheel's `.metadata` requires, with every extra but the denied ones (`extras`; `default = "none"` follows only those a requirement names). A version with no wheel metadata takes its dependencies from its sdist, read and never run: its `PKG-INFO` (metadata 2.2 or later), `pyproject.toml`, `setup.py` or `setup.cfg`. `setup.py` is parsed and never run: both branches of each condition are taken, so a version may bring a dependency only one environment would. Where no wheel of a version fits a target, its build requirements are taken too (`[build-system]`, what its build backend adds, `setup_requires`, an in-tree backend's). What that reading cannot follow (a class, a call it does not know, a file outside the sdist), and a `.zip` sdist, are printed as notes naming it. Each requirement takes its own newest version, so two requirements of one project may bring two versions.
  - **By popularity:** `roots = [{ rank = "recent", top = 500 }]` takes the 500 most downloaded projects of the last 30 days, from [top-pypi-packages](https://hugovk.dev/top-pypi-packages/) (15,000 projects, refreshed monthly), less those `exclude` matches (`exclude = ["types-*"]`; such a project still comes in as a dependency). `versions` says which versions of each: `{ policy = "latest-per-major", max = 2 }` (the default: the newest of each of the last two major lines, `0.<minor>` counting as a line below 1.0), `{ policy = "latest" }` or `{ policy = "latest-n", n = 3 }`; `cover-recent` is refused, the list having no downloads per version. Each version is closed over its dependencies as a pin is. `budget = "50GiB"` bounds the files: the inputs' and the pins' come first, then the projects by downloads per byte they add, each whole or not at all. The sync's notes say how many projects were taken and cut, and the bytes. What the sync read only to plan, such as a cut project's page, does not travel, and is not asked again while its serial stays. `rank = "all-time"` is refused: the list ranks by 30 days alone.
  - **Stickiness and removal**, on any `pypi` repository: a version no input, pin or root chooses any more stays for `stick` new snapshots (26 by default), with what it needs, as a cargo version does; one whose files are all yanked, or that its page no longer lists, leaves at the next new snapshot. `drop = ["types-six"]` names projects never selected, not even as a dependency; an input or pin that names one is skipped, and the sync notes ``drop` wins over <it>``. The sync fetches what both plans need (the one that ages nothing and the one that ages), and `agm plan` records one of them and writes `ages/<id>.json`.
  - **What a sync asks:** the root of `pypi.org/simple/` (48 MB, every project's serial), then, with `roots`, the popularity list (800 KB), then the page of each project an input names or a root is, the sdists the closure reads (they travel anyway), the JSON API page of each version, and the files, each wheel's `.metadata` too. A project whose serial has not moved since the last sync is not asked again; a file the store holds by its hash is not asked either. A locked file must be on its project's page with the same hash, or the repository keeps its previous selection.
  - **What a snapshot holds:** `agm plan` takes every leaf of the selection, as the store holds it, and `pypi.org/.agm-names`, the name of every project of the root the sync read. The pages travel with the tree; the files and `.metadata` files are payload, so a scanner that removes one leaves a hole the site answers with `410`.
  - **Costs:** each sync reads PyPI's root, about 48 MB uncompressed, as it changes all the time. A lock of requests with its four dependencies and the pin six, for Python 3.10 and 3.13 on one Linux platform, made an online store of 67 MB, the root included, and the clients installing from the site received 3 MB (2026-12-23, `scripts/refcheck-pypi.sh`). A popularity view costs its budget, plus each root's pages and metadata, which stay online.
  - **What a site serves:** at `pypi.org`, each project's page cut to the files the site holds, as JSON or HTML by what the client asks, and the JSON API page of each version; the files at `files.pythonhosted.org`. A file that is a hole is left off its project's page, so pip and uv pick another or report that no version fits; a project the site does not have is a `404`, on the wishlist. pip, uv and Poetry need no index setting: only the site's CA (`PIP_CERT` or `--cert` for pip, `REQUESTS_CA_BUNDLE` for Poetry, or the system's trust store; for uv, `SSL_CERT_FILE`, or `UV_SYSTEM_CERTS=1` with the CA in the system's store, §5) and names that resolve to the site.
- **A `uv` repository** (phase 4): uv's releases and the Python builds they install, for some triples. At most one per online directory.

  ```toml
  [repository.uv]
  kind     = "uv"
  versions = "latest-n:3"
  pythons  = ["3.12", "3.13", "3.13t"]
  triples  = ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"]
  ```

  - **`versions`** chooses uv's releases as a `github-release` repository chooses tags: `"latest"` (the default), `"latest-n:N"`, a tag, a glob, or a list of them, through the same GitHub API calls, budget and `GITHUB_TOKEN`.
  - **`pythons`**: `3.N` is the newest patch release of that minor version each uv knows; `3.N.P` that release; a `t` asks for the free-threaded build. CPython only.
  - **`triples`**: `x86_64`, `aarch64` or `i686` Linux with glibc (`-unknown-linux-gnu`), `x86_64` or `aarch64` with musl, `x86_64` or `aarch64` macOS (`-apple-darwin`) and Windows (`-pc-windows-msvc`), `i686` Windows.
  - **What a sync asks:** each release's assets for the triples, both installers and the release's sums; its list of builds, `download-metadata.json` at the tag on `raw.githubusercontent.com`; and the builds the list names, from python-build-standalone's releases, about 30 MB each. A Python a uv does not know, an older uv and a newer Python, is a note.
  - **What a site serves:** the same files at `github.com`, at `releases.astral.sh`, where uv and its installer look first, and the installer at `astral.sh/uv/install.sh` and `astral.sh/uv/<version>/install.sh`. `uv python install` and `curl -LsSf https://astral.sh/uv/install.sh | sh` work with no setting: only the site's CA (for uv, `SSL_CERT_FILE`, or `UV_SYSTEM_CERTS=1` with the CA in the system's store; for curl, the system's store or `CURL_CA_BUNDLE`; §5) and names that resolve to the site. A uv newer than the ones mirrored asks for builds the site may not have: mirror the uv your clients run.
  - **Costs:** a uv release is about 20 MB for one triple, and each Python build about 30 MB per triple: uv 0.14.0 and CPython 3.13 for `x86_64-unknown-linux-gnu` made an online store of 53 MB, and a client installing both received 49 MB (2026-12-23, `scripts/refcheck-uv.sh`). `versions = "latest-n:3"` with three Pythons and three triples is about 3 × 3 × 20 MB plus up to 3 × 3 × 30 MB, less what releases share. Its GitHub API calls count against the shared budget of `github-release` above, or use `GITHUB_TOKEN`.
  - **With a `github-release` of uv:** a `github-release` repository may take `astral-sh/uv` or `astral-sh/python-build-standalone` too. Sites serve both, and the `uv` repository's file where both hold one path; a shared asset is stored once, and fetched once where GitHub gives its digest. If upstream replaced an asset between the two syncs, `agm plan` prints `warning: <path>: uv and <repository> hold different files; sites serve uv's`: nothing to do, unless clients of the other repository need its copy (decision 65).
- **`[sync] fetch_concurrency`** (default 8, 1 to 64) is how many requests `agm sync` sends at once to one host, for indexes and files alike; over all hosts it sends at most 64 at once. Lower it if an upstream or a proxy in between refuses many connections; 1 sends one at a time to each host.
- **Check the configuration** with `agm config show --online /srv/agm-online`: it reads `agm.toml` alone, and prints each upstream's suites as its `{release}` templates expand, then what each repository keeps of them.

The signing key. It signs every volume, so it decides what every site accepts:

```sh
mkdir -m 0700 /srv/agm-keys
agm keygen --user-id "Mirror signing <ops@example.org>" \
    --secret /srv/agm-keys/signer.key --certificate /srv/agm-keys/signer.pgp
```

It prints the key's fingerprint. Write it down: each site confirms it on paper (§3.1). Keep `signer.key` readable only by the operator (`agm` writes it mode 0600), and keep a copy offline, in a safe. A lost key means new trust on every site; a stolen key means revoking it on every site (`agm trust revoke`).

### 2.2 Each release

```sh
agm sync   --online /srv/agm-online
agm plan   --online /srv/agm-online
agm export --online /srv/agm-online --channel weekly --to /media/out --media iso:dvd
agm sign   --key /srv/agm-keys/signer.key --at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" /media/out
```

- **`sync`** fetches what the selection needs: the index files, the `.crate` files and, once every `names_refresh` (7 days) or at once for a view that needs it, the crates.io database dump for the list of crate names (and the popularity list for a popularity or full view). The dump is a 2.5 GB download, read as it streams and never stored. Later syncs ask only for what changed, and never for a file already stored under the hash upstream publishes for it (an apt index, a `.crate`).
  - It syncs each upstream once for all its views, and prints a line per upstream (`upstream debian: …`), then one per view.
  - It works in two phases. First the metadata of every upstream (signatures, indexes, closures), then the data: the subset views first, then the full ones (and `http` repositories), each in the order `agm.toml` declares them. A view's selection is saved as soon as its own files are in, so the small sites' views are ready early. When the bytes still to download do not fit in the store, it stops before the data phase and says how many: a full Debian `trixie` with its security pocket, main and amd64 only, is about 150 GB of `.deb` files, about 255 GB with `indexes = ["sources"]`, a subset a few hundred MB. A cargo index gives no sizes: a popularity or full view takes them from the crates.io dump, and an explicit one counts files only (`data phase: N files whose size the metadata does not give`); a version published after the dump also counts as a file of unknown size.
  - A file that upstream dropped between the two phases (`404 … upstream moved since its index file was read`) fails its view only, which keeps its previous selection; the next sync reads the new indexes.
  - A view fails, and keeps its previous selection, when a lockfile entry or a pin cannot be selected, and the sync lists what is missing; the other views still sync. A dependency deeper in a pin's closure that cannot be met (usually behind a yanked crate) is left out with a note.
  - **pypi** writes `selection/<repository>.json` (`pypi-selection/1`) last and whole, after the fetch index: a sync that fails keeps the previous one, which `agm gc --online` keeps with every file it names.
  - **Rustup commits an authoritative online generation.** Sync verifies each alias sidecar-first and all current/archive installer sidecars before their binaries, stages fetch-index changes as a revalidation cache, saves that index first, then atomically renames `selection/<repository>.json` (`rustup-selection/1`) last. The selection records actual URL/path/hash/size for served leaves and URL/hash/size for online-only inputs, with `upstream_point` exactly `rustup <64hex>`; it is bounded to 64 MiB, 1,000,000 leaves and 16 online inputs. A failed view keeps the previous whole selection. A failure of the machine itself (the disk, the store, a damaged state file) is not a view's: `agm sync` stops with that error, whatever the kind.
- **`plan`** builds the snapshot. It prints `unchanged` when nothing moved. A cargo version no view chooses any more (a root that left the top N, a pin or lockfile entry removed) stays for `stick` new snapshots (26 by default) before it leaves; `drop` removes it at once. Only a new snapshot counts, so a pause of the online side expires nothing. `agm plan --dry-run` prints, for each cargo and `pypi` repository, what the next plan would select, its size, and the roots cut and why, and records nothing (other kinds say they have no planner report); `agm plan --explain <crate>` says why a crate, or a PyPI project, is in (`root <name>`, `pinned`, `locked`, `sticky`, or `full` for a full view, with its age) or out (`cut: does-not-fit`, `cut: unresolved`, `dropped: <version>` or `dropped: <crate>` for a full view, `dropped` for a PyPI project, `unresolved: <text>`, `conflict: <name> <version>`). A `pypi` view's report reads the plans its last sync recorded, so sync before it to see upstream's news. Both start with `next plan: unchanged` or `next plan: a new snapshot` (or say the selection is empty, or `nothing synced yet` before the first sync); a version the dump does not list shows as 0 bytes in the report (the sync reports it as a file of unknown size). An apt view's snapshot serves its suites under the archive's base URL and every `also` name, with the indexes' `by-hash` names and the `pool/` files of its last complete sync. **A rustup plan reads only the last authoritative selection, never the possibly newer fetch index**, checks every selected blob's presence and actual size, and leaves `manifests.txt` and artifacts out of the snapshot. Thus a crash after the index save but before the selection rename leaves the old whole generation plannable.
- **`export`** writes one or more volumes, `agm-<time>-<id>-v<n>`. `--media` checks them against the medium (`exfat`, `ntfs`, `iso:cd`, `iso:dvd`, `iso:bd25`, …); `--volume-size` splits a large export. It writes nothing when nothing changed since the channel's last release.
- **`sign`** signs each volume it is given; a directory, such as the medium, stands for the volumes in it. Export each release to an empty medium, so only its volumes are signed. `--at` is the signing time, which every site checks against its trust policy. It prints a digest (`TMJYX-M7TNG-CTFTA-8KAEM`): a site that checks digests on paper (`docs/modes.md` §3.1) imports with `--expect-digest`, one volume at a time.

A seed, for a new site or one that fell further behind than the overlap, is the same with `--seed` instead of `--channel weekly`. A site can start from a seed or from the channel's first release.

A **catch-up**, for a site in feedback mode (`docs/modes.md` mode 1) that sent the state lines of the repositories it is behind on, is the same with `--catch-up <file>` instead of `--channel weekly`. Type the lines into the file as written, one per line; case, extra spaces, Crockford look-alikes (`O` for `0`, `I` or `L` for `1`), blank lines and `#` comments are accepted. Each repository goes from the snapshot its line names straight to the latest. A line is refused, and nothing is written, when its check does not match (re-check the paper), when it names no snapshot of the history, or when it is older than the history: that site needs a seed, or recovery with a have list. The file is read and nothing of it is kept, the volumes excepted; the export enters the history only with `keep_catchups = true` (`[history]`, protocol §4.0). The same file takes the site's repair lines, each with its repository's state line: a retry (`R`) carries the files again, inside that repository's catch-up, or as a carry at the latest snapshot for a site already there. A line asking for alternatives (`A`) is refused here: alternatives need a sync without the named files first, which `agm answer` runs (decision 66); they are taken for cargo and PyPI repositories only, whose selection then picks other versions of what needed those files. A line is refused when it names a transition the history does not hold (a catch-up, unless `keep_catchups`), or a file outside it; more files than `[feedback] max_repair` (500) refuse the run. `export` warns on stderr when the lines retry more than 100 files, or a file scanners rarely remove (text and metadata, such as `.json` or `.txt`): repairs are a covert channel (protocol §4.5), so look at what they name before the volumes leave. `--catch-up report.json` takes a site's report instead (protocol §4.3): each repository it names is a state line with its full root, and each hash under `retry` is carried again once a kept root of that repository reaches it; a hash none reaches is refused, and so is a report from a site whose `agm` reads none of what the export writes. `agm export` does not use its wishlist and scan: `agm answer` does (§7.1). A site older than the history, or whose store was changed by hand, recovers a repository with a **have list**: offline, `agm status --report report.json --have have.sha256 <repository>` writes both (one repository, no `--repairs`); online, `--catch-up report.json have.sha256` checks the list against everything this side ever built for that repository and refuses it, writing nothing, when it holds a hash none accounts for, is malformed or unsorted, or keeps a root it does not list. The catch-up then goes from nothing to the latest snapshot and carries only what the site lacks; once imported, `agm gc` on the site removes the rest. Delete the files once the volumes are signed.

### 2.3 Media

- **Copy to a filesystem:** `agm copy <volume-dir> <medium>` copies and checks the copy.
- **An ISO image:** `agm iso <volume-dir>` writes `<volume-dir>.iso` through `xorriso`, to burn on write-once media; one image per volume. `--bootstrap <dir>` puts a bootstrap directory beside the volume, for a new site's first disc (§3.1). A file of 4 GiB or more is cut into parts on ISO; import joins them, and `agm join` does it beforehand for a scanner that wants whole files.

In mode 0, media travel one way: a medium that comes back is an outbound channel. Burn write-once discs, or use media that never return.

### 2.4 Keep it healthy

- `agm verify --online /srv/agm-online` re-hashes every blob, walks the kept snapshots, and fetches damaged `http` blobs again while their URL still serves them; a damaged cargo or apt blob is reported for restore from a backup. For rustup and `pypi` it also requires every authoritative selection leaf and online input, checks their recorded sizes, and repairs damage only from that selection's exact URL/hash/size—never from a newer fetch-index generation or its validators. A size-only selection/store mismatch is reported without deleting intact content. A repair that this machine cannot write (a full disk, the store) ends `verify` with that error, instead of counting as one more URL that failed.
- `agm gc --online /srv/agm-online` applies the `[history]` retention and removes what nothing needs. For rustup it roots every leaf and online input of the authoritative selection planning would use, including the old selection left by a crash before replacement; a newer fetch index alone does not retain rustup blobs. An unreadable selection stops GC before anything is removed.
- `agm debug fetch-index <upstream> --online /srv/agm-online` prints what the online side knows of each URL of an upstream, or of an `http` repository: one CJSON line per URL, with its hash, size and validators. The fetch index lives in the store, so this is the way to read it.
- Back up the online directory and the key. The online side keeps no site state, but its history numbers the snapshots every site follows, and a site ignores a snapshot numbered below its own: an online directory started afresh would begin again at #1, which no existing site applies.

### 2.5 A fetch host (split layout)

In the split layout (`docs/modes.md` §3.2), the internet-connected **fetch host** holds no key. It has an online directory like the online host's, with the same `agm.toml`, keyrings and lockfiles, and it writes a **candidate** for the sign hosts instead of volumes:

```
agm candidate --online /srv/agm-online --channel weekly --to /media/out
agm candidate --online /srv/agm-online --seed --to /media/out
```

It syncs, recording what each request gave, plans, and writes `candidate-<id>/` in `--to`: `candidate.json`, with the reference time, the digests of the configuration and of the state it started from, the requests and the proposed transitions, and `blobs/` with each body and payload file they need, by hash (protocol §9.5). It prints the sync's failures and notes, the plan, one `proposed <repository> -> <seq>` line per transition, and the candidate's path, request count, blob count and bytes. It fails when part of the sync failed, after writing the candidate: the sign host sees the same failures.

- **Time:** `--reference-time` fixes the time; now when absent. The sign host's operator confirms it (decision 72).
- **What it keeps:** the fetch host records its own snapshots when it plans, but no transition and no release: the sign host exports, and its state comes back to the fetch host (J13).
- **Size:** a candidate holds the indexes and payload of the run, so it is about the size of the volumes it proposes, plus the upstream indexes; a cargo popularity list is there as its derived lists, never the 2.5 GB dump (decision 69).
- **Secrets:** it holds no credential: a GitHub token is read from the environment and never written, and no signed URL is recorded.

### 2.6 A sign host (split layout)

A **sign host** has no internet access and holds the key. Its online directory has the same `agm.toml`, keyrings and lockfiles as the fetch host's, and its own state, which is the reference. When a candidate arrives:

```
agm check-candidate /media/in/candidate-<id> --at 2027-01-08T06:00:00Z --online /srv/agm-online
```

- **`--at`** is the candidate's reference time, which the operator reads from the fetch host's output and confirms: a different time is refused, and so is one earlier than this host's last run (decision 72).
- **What it checks** (protocol §9.5 steps 1–4): the same configuration and the same starting state, by digest; each base one it exported before; each blob its own hash; then it replays the fetch host's sync from the recorded requests, with the upstream signatures and hashes checked again, plans, and requires the same transitions, and exactly the blobs they and the requests need.
- **Refused:** it prints `candidate refused:` and what differs, and leaves its state as it was. `state diverged: … differ` means the fetch host did not start from this host's state: it takes it back first (J13). A check cut short is undone by the next one.
- **Accepted:** it prints the plan and `accepted: <n> transitions, …`, and keeps the rebuild: its snapshots are now the candidate's.
- **Volumes:** with `--to` (and `--volume-size` or `--media`, as for `agm export`), it also writes the volumes of the accepted candidate, from the blobs it checked, and records them as an export does. Then sign them: `agm sign <volume-dir> --key … --at …`.
- **A second signer** (a two-signer policy, protocol §9.2) runs its own sign host, with the same configuration and state, and gets the candidate and the volumes:

  ```
  agm cosign /media/in/agm-<bundle>-v1 --key b.pgp --at 2027-01-08T09:00:00Z \
    --candidate /media/in/candidate-<id> --reference-time 2027-01-08T06:00:00Z --online /srv/agm-online
  ```

  It rebuilds the candidate as `check-candidate` does, requires every volume of the bundle to be its own rebuild (the same transitions, kept roots and files), records them as its own, and only then adds its signature. It prints `rebuilt: …` before signing. Without `--candidate`, `agm cosign` signs as it always did, with no rebuild: for two keys on one online host.
- **Not yet:** a configuration with a `git` repository is refused (J14).

## 3. A new site

### 3.1 The first medium

The first medium carries a bootstrap directory beside the volumes:

```sh
agm bootstrap --to /media/out --key /srv/agm-keys/signer.key
```

On a disc, put it on the image of the first volume: `agm iso /media/out/agm-<…>-v1 --bootstrap /media/out/bootstrap`. It holds the static `agm` binary (`--binary x86_64-linux=<path>` for other platforms), the signer's certificate, their `SHA256SUMS`, signed, and a `README.txt` with the steps below. It prints the binary's SHA-256 and the fingerprint. **Send both to the site out of band**, by phone or on paper: the medium alone proves nothing.

### 3.2 On the site

From the root of the first medium, mounted at `/media/in` (a disc may be mounted elsewhere, such as `/media/cdrom`):

```sh
cd /media/in
sha256sum bootstrap/agm-x86_64-linux          # must be the value received out of band
install -m 0755 bootstrap/agm-x86_64-linux /usr/local/bin/agm
agm init  --site lab --store /srv/agm-store
agm trust add --store /srv/agm-store --label signer \
    --at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" bootstrap/signer.pgp   # confirm the printed fingerprint
agm import --store /srv/agm-store /media/in
agm status --store /srv/agm-store
```

- `init` creates the store and the site's CA, in `<store>/ca/`: `ca.pem`, `ca.key` (never leaves the site) and `trust-setup.txt`, the client instructions (§5). It prints the CA's fingerprint (`ca sha256 …`): write it down for the clients' administrators.
- The first volume subscribes the site to its repositories; `agm subscribe` and `agm unsubscribe` change that later.
  - A site takes one view of a suite (DESIGN §10): `debian-12` beside `debian-13`, never `debian-13` beside `debian-13-dev`. It takes at most one cargo repository, whatever upstreams they come from, and at most one rustup repository (every two distinct rustup roots overlap, even with disjoint leaves). `agm.toml` accepts two upstreams or views that name one suite: the check is the site's. When a seed carries several views of one suite, the site starts the first and notes the others (`not started: view-overlap`). To choose another, run `agm subscribe <view>` before the first import. Two subscribed views that overlap fail the import, naming both: unsubscribe one.
- `import` checks the signatures against the trust policy, stages the files, and applies every transition whose base the site has. One that waits for another (`waiting 1`) applies when that one arrives; `status` shows each repository's sequence number and live root.
- **git repositories need `git` on the site.** Without it, `import` applies every other repository and reports `git-error: running git …` for these. Install it, from the site's own installation media or from the mirror itself if it carries the distribution's `git`: start `agm serve` (§6.1), point the apt hosts at `127.0.0.1` in the site's `/etc/hosts`, and run `apt update` and `apt install git`. Stop the server and import the same medium again: only the missing repositories apply. A web server for the static tree (§6.2) installs the same way, while `agm serve` runs.
- With an `sqv` that knows ML-DSA (1.6 or later), the rest of `bootstrap/` can be checked too: `sqv --keyring signer.pgp SHA256SUMS.sig SHA256SUMS && sha256sum -c SHA256SUMS`.

## 4. Each release, on the site

```sh
agm import --store /srv/agm-store /media/in
```

- `import` takes volume directories, or directories that hold them, such as the medium. Import the volumes in any order, in one run or several: each waits for its base. One that fails does not stop the others. A volume the site already has, or an older one, is ignored, never rolled back to.
- **One process opens the store at a time.** Stop `agm serve` around an import and start it again: seconds of downtime. A site that cannot afford them serves the static tree (§6.2), which does not hold the store.
- `agm import --watch <dir>` imports volumes as they land, from a one-way link (`--once` for a timer).
- **A volume's `volume.json` is read up to 4 GiB** and refused unread past that, as a `parse-error`: a file on a medium is never trusted to be small. 4 GiB holds about 25 million files; `--max-manifest 8GiB` raises it, for a seed that lists more. The import copies it into the site's staging once, then checks the digest, the signatures and the content of that copy: the medium can be removed or change after the copy without effect. The copy takes the manifest's size on the site's disk while the volume is staged.
- **Holes:** a file a scanner removed, or a damaged one, becomes a hole. The snapshot still goes live; cargo's index hides the versions that need a hole, and a request for one gets `410 Gone`. `agm holes` lists them; for apt, `agm holes <repository> --affected` lists the packages they remove and every package that needs one, so clients can avoid them. For rustup, the same command lists the removed files, then the toolchains that no longer install (by name, host and profile), the components and targets that can no longer be added, and the installers concerned; a gzip archive whose xz copy is there breaks nothing. A late, intact copy of the same volume, imported again, fills them.
- Then refresh what serves: restart `agm serve`, or write a new static generation (§6.2).

## 5. Clients

Clients use their default configuration, and set themselves up from the site's setup page (decision 34):

- **Names:** the mirrored hosts (`index.crates.io`, `static.crates.io`, `deb.debian.org`, …) resolve to the server. `agm serve --store /srv/agm-store --print-dns <hosts|dnsmasq|unbound|bind> --address <server-ip>` prints them for an existing DNS server, or for `/etc/hosts`; the setup page also lists them.
- **Trust:** open the setup page at `https://<any mirrored host>/.agm/` (or `http://<any mirrored host>/.agm/`; `http://<server-address>/` or any name the site does not serve over HTTPS answers the same `index.html` at `/`). It publishes `index.html`, `ca.pem` (the site CA), `trust-setup.txt` (the certificate and one line per platform: `update-ca-certificates` on Debian and Ubuntu, the macOS keychain, the Windows store, Firefox, and the variables of tools that keep their own list: `CARGO_HTTP_CAINFO`, `PIP_CERT`, `REQUESTS_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS`, and uv's `UV_SYSTEM_CERTS=1` or `SSL_CERT_FILE`) and the CA's SHA-256 fingerprint. Check the fingerprint shown on the page and in `trust-setup.txt` against the one `agm init` printed, received out of band, before trusting `ca.pem`. The same files are in `<store>/ca/`, and `agm static` writes them into the static tree too (§6.2).

A fresh Debian or Ubuntu has neither `curl` nor `ca-certificates`, which these steps use. Once the names resolve, its own `http://` sources reach the site, before any trust in the CA, and apt checks them with the distribution's keyring. If the site carries these packages:

```sh
apt -o Acquire::Min-ValidTime=2678400 update      # the site's suites may be past their Valid-Until (below)
apt install ca-certificates curl
```

Per repository the page links its client files, in the order to follow:

- **cargo:** the mirrored host names and the CA; no cargo configuration file is needed. With the CA trusted (step 1), `cargo fetch` and `cargo build` work unchanged. A crate that is not mirrored fails with Cargo's own "no matching package named …".
- **rustup:** no configuration file, and no `RUSTUP_DIST_SERVER` or `RUSTUP_UPDATE_ROOT`: the site owns `static.rust-lang.org` and `sh.rustup.rs`, and rustup uses its default URLs. The page shows the commands to install rustup (`curl https://sh.rustup.rs/ | sh`, or the `rustup-init[.exe]` of each host) and a toolchain, with a `--profile` the site carries, and lists each toolchain by every name that installs it, with its profiles per host and its targets. Ask for nothing else: rustup's default profile is `default`, so a site that mirrors `minimal` only needs `--profile minimal`. A self-update works, as the snapshot carries the installers of the version `release-stable.toml` names; `--no-self-update` skips it.
- **GitHub release assets:** no configuration. Each asset downloads from its own `https://github.com/<owner>/<repo>/releases/download/<tag>/<asset>` URL, directly and with no redirect. GitHub's pages and API are not mirrored, so the page publishes `<repository>.assets.txt`, the URL of every asset carried, one a line. One that is not listed is a `404`, a hole a `410`.
- **PyPI:** clients resolve `pypi.org` and `files.pythonhosted.org` to the site. No index setting: pip, uv and Poetry use `https://pypi.org/simple/` as they do by default, so leave `PIP_INDEX_URL`, `UV_INDEX_URL` and `UV_DEFAULT_INDEX` unset. Where the CA is not in the system's store, name it to each tool: `PIP_CERT` for pip, `REQUESTS_CA_BUNDLE` for Poetry. uv reads its own list even when the CA is in the system's store: set `UV_SYSTEM_CERTS=1` then, or `SSL_CERT_FILE` to the CA (uv 0.13.9 and 0.14.0; without either, uv fails with `invalid peer certificate: UnknownIssuer`). The page shows `python -m pip install <project>` and `uv pip install <project>` with the first project, and publishes `<repository>.projects.txt`, every project and its versions in version order, one project a line. Only those versions are there, and of each only the files for the configured targets; a project not listed is a `404`, as one PyPI lacks.
- **uv:** clients resolve `astral.sh`, `releases.astral.sh` and `github.com` to the site. No configuration, and no `UV_PYTHON_INSTALL_MIRROR` or `UV_INSTALLER_GITHUB_BASE_URL`: the site owns `releases.astral.sh`, `astral.sh` and the `github.com` paths, and uv and its installer use their defaults. The installer runs on curl, which reads the system's store; uv itself does not: set `UV_SYSTEM_CERTS=1` once the CA is there (`export UV_SYSTEM_CERTS=1` before `uv python install`), or name the CA in `SSL_CERT_FILE`. Where the CA is not in the system's store, name it in `CURL_CA_BUNDLE` for curl and the installer, and in `SSL_CERT_FILE` for uv. The page shows `curl -LsSf https://astral.sh/uv/install.sh | sh` for the newest uv carried, its PowerShell installer for Windows, and `uv python install 3.N` with the newest Python carried; then each uv version with its triples, and each Python with its triples (`t`: free-threaded). Each uv installs the builds its own version knows: a uv newer than those carried asks for builds the site may not have.
- **git:** no configuration. `git clone https://<host>/<owner>/<repo>`, with or without `.git`, and fetches work unchanged. Nothing can be pushed, and a repo that is not mirrored is `not found`. With `git-lfs` installed, `git lfs pull` gets the LFS objects the site has, and names each one it lacks: `blocked in transfer`, or `not mirrored`. Single files are at their raw URLs, such as `https://raw.githubusercontent.com/<owner>/<repo>/<branch, tag or commit>/<path>` or GitLab's `/-/raw/`; for GitHub's, clients must also resolve `raw.githubusercontent.com` and `media.githubusercontent.com`, which the setup page and `agm serve --print-dns` list. The forges' web pages are not there: for those, see §6.3. From a static tree (§6.2), which a plain web server gives as files:
  - a shallow clone (`--depth`) fails with `dumb http transport does not support shallow capabilities`: clone in full;
  - cargo needs `CARGO_NET_GIT_FETCH_WITH_CLI=true`, or `git-fetch-with-cli = true` under `[net]` in its `config.toml`, and `git` installed, for git dependencies;
  - write the repo's name in the case of the setup page;
  - `git lfs pull` fails, as plain files cannot answer its API, and the raw URLs are not there;
  - a fetch after a release downloads the repo's whole pack again. Use `agm serve` for CI and large repos.
- **apt:** a deb822 `<repository>.sources` file and the archive keyring `<repository>.keyring`, taken from the live snapshot's `<archive>/.agm-keyring`. Save the keyring as `/etc/apt/keyrings/agm-<repository>.keyring` and the sources file as `/etc/apt/sources.list.d/agm-<repository>.sources` (the page shows the commands), then run `apt update`. First turn off the files that already name the same archives, the distribution's own `debian.sources` or `sources.list` among them: apt refuses to run at all when two entries name one archive with another `Signed-By`, `http://` and `https://` counting as the same (`Conflicting values set for option Signed-By`). The page's first command renames them to `*.disabled`. `Signed-By` names that keyring, and the `https://` URIs use the site CA from step 1. When the snapshot carries only some `Translation-*` languages, the page also publishes `<repository>.apt.conf`, to save as `/etc/apt/apt.conf.d/agm-<repository>.conf`, which sets `Acquire::Languages` to the languages the site carries.

apt suites expire: Debian's and Ubuntu's `-security` and `-updates` `Release` files carry a `Valid-Until` a week after their `Date`, and a site's snapshot is older than that. The setup page writes `Valid-Until-Min: 2678400` (31 days) on every source whose live `Release` carries `Valid-Until`, the weekly channel with `overlap = 4` and three days in transit; the site has no channel configuration to derive it from, so raise it in the `.sources` file if the channel's cadence times its overlap window plus transit is longer. Never `Check-Valid-Until: no`, which also accepts a replayed old suite forever. `agm status` prints each apt suite's `Date` and `Valid-Until`, and for one already expired, a warning with the least `Valid-Until-Min` its clients need today (§8). A site whose clock runs behind upstream's `Date` gets "not valid yet" from apt: keep it right.

The setup page's apt sources use `https://`, so they need the CA. apt's own default `http://` sources also work against the site with only `Signed-By` changed: the apt hosts are answered on plain HTTP as well, and apt checks them with its keyring (§6.1).

## 6. Serving

### 6.1 `agm serve`

```sh
agm serve --store /srv/agm-store --listen 0.0.0.0:443 --listen-http 0.0.0.0:80
```

It answers every mirrored host over HTTPS, issuing each host's certificate from the site CA, and records requests for holes in `<store>/logs/blocked.log`. It also records there, as `not-carried <kind>`, requests for apt indexes the suite lists but the repository does not carry: add that kind to the repository's `indexes`, or turn it off on the clients (`Targets-Remove: Contents-deb` in their `.sources` stanza, or `[Contents-deb=no]` on a one-line `deb` entry), or their `apt update` fails. The static tree cannot record them: a web server answers a plain `404`. An apt client that has not run `apt update` since the last import still gets the `.deb` files its lists name, from the previous snapshot, until the next import replaces it (the grace period).

The setup page (§5) is answered on every served name at `/.agm/` over HTTPS and plain HTTP, and at `/` on any name the site does not serve (its own address): `index.html`, `ca.pem`, `trust-setup.txt`, and per repository the client files. On plain HTTP, any name other than an apt host gets the setup page at `/` too. The apt hosts are answered on plain HTTP as well, on `--listen-http` (default `0.0.0.0:80`), so Debian's and Ubuntu's default `http://` sources work unchanged: only those hosts answer apt content, only `GET` and `HEAD`; apt checks what it gets against the upstream `InRelease`. Every other host stays HTTPS only for its content. `--no-http` turns plain HTTP off; otherwise the port opens for every site, a cargo-only site serving its setup page there too. With `--wishlist`, it also records what clients asked for on a mirrored host and did not find, in `<store>/logs/wishlist.log` (§7); without it, no wishlist is kept.

### 6.2 The static tree and a web server

```sh
agm static --store /srv/agm-store --to /srv/agm-www --keep 2
agm static web-config --nginx --store /srv/agm-store --to /srv/agm-www \
    --certs /etc/agm/certs --access-log /var/log/nginx/agm-access.log \
    --listen 443 --listen-http 80 > /etc/nginx/agm.conf
nginx -s reload
```

- `agm static` writes what `agm serve` answers as plain files, the setup page included: each served host gets `.agm/index.html`, `.agm/ca.pem`, `.agm/trust-setup.txt` and its repositories' client files, and the generation's `.agm/setup/` holds the same setup page for `/` and `/.agm/` on names the site does not serve. A new generation is written, then `current` switched to it. Run it after each import; `--keep` removes older generations.
- Git repos are copied into the tree: count their size once more on disk, and twice for a repo that changed while `--keep 2` holds the older generation.
- `web-config --nginx` writes the server blocks for nginx's `http` block, one per host, naming the generation, so `nginx -s reload` is the switch. A host without `<host>.pem` and `<host>.key` in `--certs` gets them issued by the site CA. Hosts the site does not mirror are refused at the TLS handshake (where `agm serve` issues a leaf and answers the setup page at `/`). The apt hosts also get a plain-HTTP `listen` on `--listen-http` (default `80`, `--no-http` to leave it out), as with `agm serve`; every other name on plain HTTP gets the setup page at `/` and `/.agm/` from `.agm/setup/`, and the apt hosts answer their content there. The list of apt hosts comes from the static tree (`.agm/http-hosts.txt`): a tree written by an older `agm` lacks it, so run `agm static` again. The setup files live under each host's `.agm/` directory; the generation's internal `.agm/` metadata lists stay outside the hosts' roots, and `.agm-` names remain hidden.
- Include it from nginx's `http` block. A minimal `nginx.conf` for a machine that serves only the mirror:

```nginx
events {}
http {
    access_log off;    # the generated servers log to --access-log
    include /etc/nginx/agm.conf;
}
```

- For a wishlist (§7), feed it the web server's log: `agm wishlist --store /srv/agm-store --from-log /var/log/nginx/agm-access.log`. Without `--access-log`, and without this, none is kept.

### 6.3 Browsing git repositories

`agm` has no web pages for git repos. cgit (or gitweb) shows them, from the bare repositories in `<store>/git`, behind a web server and under a name of your own. On Debian, `apt install cgit nginx fcgiwrap`, then `/etc/cgitrc`:

```
virtual-root=/
css=/cgit-css/cgit.css
logo=/cgit-css/cgit.png
root-title=Git repositories
# The clone URLs shown are the original ones, which agm serves.
clone-prefix=https:/
enable-http-clone=0
remove-suffix=1
# Last: the settings above apply to the repositories it finds.
scan-path=/srv/agm-store/git
```

and in nginx's `http` block:

```nginx
server {
    listen 8080;
    server_name git.example.org;
    location /cgit-css/ { alias /usr/share/cgit/; }
    location / {
        include fastcgi_params;
        fastcgi_param SCRIPT_FILENAME /usr/lib/cgit/cgit.cgi;
        fastcgi_param PATH_INFO $uri;
        fastcgi_pass unix:/run/fcgiwrap.socket;
    }
}
```

- `https://github.com/<owner>/<repo>` is then at `http://git.example.org:8080/github.com/<owner>/<repo>/`.
- The viewer's user (`www-data`) needs to read `<store>/git`, and nothing else of the store. It can run beside `agm serve` and during an import.
- To use HTTPS, give nginx a certificate of your own: the site CA issues them only for the mirrored names.
- A repo that the configuration dropped stays in `<store>/git`, and in the viewer, as long as a kept release has it.

## 7. What a site wants

In mode 0 nothing goes back digitally. The wishlist is optional and off by default: it records which public packages the site's users looked for, so keep one only if someone will read it (`agm serve --wishlist`, or `agm wishlist --from-log`). `<store>/logs/wishlist.log` then lists the URLs clients missed, only those that name something public: a crate, PyPI project or Debian package that the registry lists (its name list, or the `Packages` indexes the site holds), or a rustup file, a release asset or a git repository on a mirrored host. A name only your network knows, such as an internal crate asked of crates.io by mistake, is never recorded, and neither is a miss on an `http` repository's host. To keep more out, list patterns in `<store>/redact.txt`, one per line (`#` comments): `acme-*` drops every name starting `acme-`, `github.com/acme/**` every URL below it; `*` and `?` stay within a path segment, `**` spans segments. The patterns are read when `agm serve` or `agm wishlist` starts. `agm status --scan <dir>...` prints what the projects below those directories pin, under the same rules: the crates and PyPI projects of `Cargo.lock`, `uv.lock` and `requirements*.txt` files that the mirror's name lists know, the toolchain of `rust-toolchain.toml` and the versions of `.python-version`; a git dependency only when its URL matches a pattern of `<store>/scan-allow.txt` (none by default, so none leaves) on a host the site serves. It prints no path; stderr says how many entries it left out and which files it could not read. A person reads the list and decides, and the request reaches the online side the way the organisation allows (on paper, for instance): a lockfile to add under `inputs/`, or a pin. The next release carries it. In modes 1 and 2 the site's requests travel instead, and `agm answer` takes them for one run (§7.1).

### 7.1 Answering a site (modes 1 and 2)

One round, for one site (`docs/modes.md`):

1. **On the site,** choose what goes out, and review it before it leaves:
   - **mode 1, paper:** `agm status --store /srv/agm-store` prints a state line per repository; copy those of the repositories that are behind. For files a scanner removed, `agm status --repairs retry` (carry them again) or `--repairs alternatives` (pick other versions of what needed them; cargo and PyPI only) prints repair lines: copy those you want handled, each with its repository's state line. `agm status --review lines.txt` shows what the typed sheet reveals.
   - **mode 2, a report:** `agm status --report report.json REPOSITORY... [--repairs retry|alternatives] [--scan DIR...]` writes the report, with the wishlist's misses and the scan. A site older than the history, or whose store was changed by hand, adds `--have have.sha256` for one repository (no `--repairs`): recovery. `agm status --review report.json` shows it in full.
2. **Online,** `agm answer FILE... --to /media/out` with what came in (the typed lines, the report, the have list), and `--volume-size` or `--media` as for `agm export`. It refuses the whole input, fetching nothing, when a line does not check, a repair names a file it cannot find, a report is from an `agm` that reads none of what an export writes, or a have list does not pass (protocol §4.5). Then, at one reference time:
   - the wishes and scan entries of the repositories the input names become requests of this run: a crate, a PyPI project or an apt package of a subset repository is pinned; a rustup toolchain, target or component, a uv Python or release, a release asset of a listed repository widen that repository's setting; a mirrored git repository mirrors all its LFS objects. Each pin (`for this run: pypi: pin certifi`, with `@=<version>` or `==<version>` when one is named), each repository's alternatives and each widening prints as `for this run: …`, before the snapshot that every site following the repository will get. Your `agm.toml` is not changed: the next plan without the site's input is as configured;
   - the alternatives leave out the versions their files belong to;
   - the repositories these touch are synced and planned, and only those; their new snapshots are shared, so every site that follows them gets them at the next release;
   - each repository the input names gets its catch-up, from the site's snapshot to the latest, with its retries; a recovery goes from nothing and carries only what the site lacks.

   What no repository serves, or needs your approval (a git repository nobody mirrors, a release of a repository no view lists, a crate upstream does not have), prints as `for the operator: …`: add it to `agm.toml` if you approve, and the next release carries it. A sync failure prints on stderr and fails the command, after writing what it could. Warnings on stderr name retries to look at before anything leaves (protocol §4.5).
3. **Sign** the volumes (`agm sign`, §2.2), carry them in, `agm import` on the site. Delete the input files: nothing of them is kept online, the catch-ups enter the history only with `keep_catchups = true`.

`agm export --catch-up FILE...` remains for state lines, retries and recovery alone, without a sync: it refuses alternatives, which need the sync `agm answer` runs.

## 8. Keeping the site healthy

- `agm verify --store /srv/agm-store` checks the store's invariant and the closure rule of each served index.
- `agm gc --store /srv/agm-store` removes what no kept snapshot needs. `agm import`, and each pass of `--watch` that imports, does the same at its end when it applied a transition, and says on stderr how many blobs it removed; run `agm gc` by hand after `agm unsubscribe`.
- `agm backup --store /srv/agm-store --to <dir>` makes a consistent copy while nothing else has the store open.
- Keep the site's clock roughly right: the certificates it issues and apt's `Valid-Until` check depend on it.
- `agm status --store /srv/agm-store` reads the store, so it runs while `agm serve` is stopped, like an import. Under each repository with a snapshot it prints its state line (`state line: crates-top5000 41-QK`, protocol §4.2.1): in feedback mode, copy onto paper only the lines of the repositories that are behind, one sheet per repository if even the set of them should not travel together; the two check characters catch a copying mistake. `agm status --repairs retry` (or `alternatives`) prints instead one repair line per transition that left holes (`crates-top5000 42 7KQ2M9XA R: 118, 4021-4023 /AQ`): copy only those of the files you want handled, after `agm holes` shows which they are. A line naming a catch-up resolves online only where `keep_catchups` is set; past 50 lines or 500 files it warns, and the repairs go in a report instead (§7.1). `agm status --report report.json crates-top5000 --repairs retry --scan /srv/projects` writes that report (protocol §4.3), for the repositories named only: their snapshots, the volumes imported since the last report, staged volumes and held roots, the holes in the list `--repairs` names, the wishlist's counted misses on their hosts and the scan. Writing it forgets the imports it lists. Before anything leaves, `agm status --review report.json` shows it in full, each repaired file with its path; `agm status --review lines.txt` does the same for the lines copied for paper (state and repair lines, one per line), so the person approving sees exactly what they reveal. For each apt suite it prints `date=` and `valid-until=`, and a warning on stderr for an expired one, naming the `Valid-Until-Min` clients need (§5): raise theirs, or bring a newer release.
- `<store>/logs/blocked.log` and, if kept, `wishlist.log` only grow. Read them, then empty them (`: > <file>`, which works while `agm serve` holds them open), or rotate them with `logrotate`'s `copytruncate`.

## 9. Updating `agm`

- **Online:** replace the binary; the stores carry a format version, and a store of another format is refused rather than misread. Before the first release every format is at version 1 and changes in place (DESIGN decision 64): the state of an earlier build is not supported, and the online directory is made afresh with `agm sync`.
- **On a site:** a new `agm` travels as an ordinary `http` repository named `agm` that mirrors the release binaries (`agm-<arch>-<os>`); `agm self-update --store /srv/agm-store` installs the one for its platform from the live snapshot. Without that repository, a new bootstrap medium does the same, checked the same way (§3.1). Before the first release, a site of an earlier build is set up again from a bootstrap medium.

## 10. Disk

- **Online:** the store holds every blob of the kept history. For a lockfile-driven repository, that is the `.crate` files the lockfiles name plus their index files: tens to hundreds of MB for a project of a few hundred crates. Pins can add far more (§2.1). A full cargo mirror is about 910 GB of `.crate` files (2026-12-14, decision 36) plus about 11 GB of index and metadata extrapolated from the 1-in-10 sample (DESIGN §11.3).
- **A volume:** what changed since the oldest release of the overlap window; the first release and seeds carry everything.
- **A site:** its store, plus staging while an import runs: each blob is copied into staging, checked, then copied into the store, and `agm import` drops the staging copies of what it applied before it exits. Count the store plus the largest release, and a volume that waits for its base (`waiting-for-base`) keeps its copy in staging until it applies or `--pending-retention` drops it. For a full Debian `trixie` with its security pocket, main and amd64 (71,531 `.deb` files, about 150 GB), that is about 150 GB for the online store, as much for each volume that carries it all (the first release, a seed), and up to 300 GB on the site during the first import, 150 GB after it. The counts cost little: the same suite with tiny files runs every step in seconds (DESIGN §11.3, B11). A full cargo mirror has the same three copies: about 910 GB of `.crate` files plus about 11 GB of index and metadata online, as much for a full volume, and up to about twice that on a site during the first import. PyPI from a few projects' locks is tens of MB online, about 50 MB of it PyPI's root, which `agm plan` does not carry; uv is about 20 MB a release and 30 MB a Python build, per triple (§2.1). The static tree, if used, adds a second copy of the served files in its pool; generations link to the pool (`--link hardlink`), so each new generation costs little.

## 11. Development and verification

Normal push/PR CI (`.github/workflows/ci.yml`) is hermetic: tests use committed real metadata/excerpts, generated artificial payloads and loopback servers, with **no `AGM_*_FIXTURES` and no external upstream/API requests**. Action, Rust-toolchain and build-tool downloads are separate from test traffic. It includes a one-package real apt smoke, run with the other apt client tests in a `debian:trixie` container job, since Debian 13's apt verifies with `sqv` and the Ubuntu runner's with `gpgv`, which does not read their v6 test keys (R65), and, when rustup is installed, a tiny artificial toolchain install/target-add with `--no-self-update`, no `RUSTUP_DIST_SERVER`/`RUSTUP_UPDATE_ROOT`, and the loopback CONNECT proxy/site CA preventing escape to upstream; `AGM_REQUIRE_INTEROP=1` makes a missing required client fail rather than silently skip it.

Pinned apt L2 and the ignored B9/B11/B29 scale/client checks run only by choosing **Heavyweight apt L2 (manual)** (`.github/workflows/heavyweight-apt.yml`, `workflow_dispatch`), in a `debian:trixie` container for the same reason. The workflow fetches `crates/agm-src-apt/tests/fixtures/fetch.sh`'s pinned cache, keys that cache on `fetch.sh`, `fetch-lib.sh` and both Debian/Ubuntu `subset-curl.txt` files, runs the non-ignored real metadata/client tests, then runs B9, B11 and B29 serially in release with the static-binary environment. Its proposed thresholds are **500,000,000 reported bytes, 1,000 curl calls + redirects, 8 GiB scratch, 4 GiB RAM and 60 minutes**. The byte/request thresholds are **AFTER-THE-FACT TRIPWIRES, not hard caps**: one response/redirect chain may cross one. Failure status/metadata is logged before failure; retries are disabled and the count is not packet-level wire accounting. Job/step timeouts bound time, and the final step prints actual scratch/RAM/disk use; scratch and RAM are not cgroup-enforced. A local same-workspace rerun skips size/hash-correct files, but a fresh hosted rerun starts empty unless a complete cache was saved and restored—`actions/cache` saves only successful jobs, not a failed job's partial directory. The roughly 360 MB download is an earlier 2026-12-14 measurement. Do not turn this workflow into a push/PR or scheduled trigger without reviewing quota and runner cost. Actual GitHub execution/actionlint remains R35/R65.

Live L3 reference scripts are hand-run, never in either workflow. In particular, `scripts/refcheck-cargo.sh` downloads the roughly 2.5 GB crates.io names dump and now exits unless invoked as:

```sh
AGM_ALLOW_HEAVY_REFCHECK=1 scripts/refcheck-cargo.sh

# Optional, after a successful run, to inspect its scratch directory:
AGM_ALLOW_HEAVY_REFCHECK=1 AGM_REFCHECK_KEEP=1 scripts/refcheck-cargo.sh
```

The opt-in is an acknowledgement of bandwidth and scratch cost, not a budget measurement. The script prints actual online/site scratch bytes and cargo's download count, and notes that `agm` does not expose its upstream HTTP request count. `scripts/refcheck-apt.sh` likewise needs live network and is never CI; it prints actual apt scratch/stale-`.deb` bytes and notes that its relay log cannot provide a reliable total HTTP request count. See `docs/refs/README.md` for the L1/L2/L3 split and the measured tiny-fixture sizes; proposed limits for future git/PyPI/uv checks must be measured and capped before those checks are added.
