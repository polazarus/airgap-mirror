# Arch Linux repositories and the AUR, for `agm`

*Study R100 (2026-12-30), before any Arch code; no phase plans it yet (DESIGN §13). It states what Arch Linux and the Arch User Repository publish, what pacman fetches, and what `agm` would have to do. Every fact below was read live on 2026-12-30, from `geo.mirror.pkgbuild.com` (Arch's own CDN), `archive.archlinux.org` and `aur.archlinux.org`, unless it cites another source. The pacman facts were checked with pacman 7.1.0 (libalpm 16.0.1) from the official bootstrap tarball (`archlinux-bootstrap-x86_64.tar.zst` of 2026-12-01, its SHA-256 checked against `sha256sums.txt`).*

**Status:** studied (R100); not used by `agm`. Last verified 2026-12-30 (§9).

## 1. Official references

- [pacman(8)](https://man.archlinux.org/man/pacman.8), [pacman.conf(5)](https://man.archlinux.org/man/pacman.conf.5) (`SigLevel`, `Server`, `CheckSpace`, `DownloadUser`) and [repo-add(8)](https://man.archlinux.org/man/repo-add.8) (the database format).
- [Arch Linux Archive](https://wiki.archlinux.org/title/Arch_Linux_Archive): every package ever published, and the repositories by date.
- [AUR](https://wiki.archlinux.org/title/Arch_User_Repository) and [aurweb's RPC](https://aur.archlinux.org/rpc/swagger) (version 5).
- [PKGBUILD(5)](https://man.archlinux.org/man/PKGBUILD.5) and [makepkg(8)](https://man.archlinux.org/man/makepkg.8): `source`, checksums, `.SRCINFO`.

## 2. What upstream publishes

### 2.1 The official repositories

- **Layout:** `/<repo>/os/<arch>/` on every mirror.
  - Repositories: `core`, `extra`, `multilib`, each with `-debug`, `-testing` and `-staging` variants, plus `gnome-unstable` and `kde-unstable`.
  - Also `pool/`, `iso/` and `images/`, and `lastupdate` and `lastsync` (Unix times).
  - Only `x86_64` was read here.
- **The database:** `<repo>.db`, a link to `<repo>.db.tar.gz`, is a gzip tar with one `<name>-<version>/desc` per package.
  - Fields used here: `%FILENAME%`, `%CSIZE%`, `%SHA256SUM%`, `%PGPSIG%`, `%ARCH%`, `%DEPENDS%`.
  - `<repo>.files` adds file lists, and `.old` copies sit beside both.
  - Sizes on 2026-12-30: `core.db` 131,663 bytes, `extra.db` 9,201,286, `multilib.db` 86,457.
  - The databases are **not signed**: `<repo>.db.sig` is `404`.
- **Packages:** `<name>-<version>-<arch>.pkg.tar.zst`, with a detached `.sig` beside each.
  - `%SHA256SUM%` is the whole file's SHA-256. Checked on `pacman-7.1.0.r9.g54d9411-4` and `archlinux-keyring-20261204-1`.
  - `%PGPSIG%` is the base64 of the `.sig`, byte for byte.
- **Signatures:** OpenPGP v4, each by its packager's own key. In `core`: 194 EdDSA and 106 RSA.
  - `sqv` with the `archlinux.gpg` keyring of `archlinux-keyring` verified pacman's: signer `3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C`.
  - The keyring trusts packagers through five master keys, a web of trust: `pacman-key --populate archlinux` reported 5 marginally trusted masters and 78 valid keys.
- **Sizes (x86_64, 2026-12-30, the `%CSIZE%` fields):**

  | Repository | Packages | Files |
  |---|---|---|
  | `core` | 300 (258 `x86_64`, 42 `any`) | 1.91 GB |
  | `extra` | 15,376 (10,095 `x86_64`, 5,281 `any`) | 111.71 GB |
  | `multilib` | 184 | 0.38 GB |

- **A rolling release:** no versions, and old packages leave the mirrors at once. `pacman-7.0.0.r6…` was `404`.
  - The [Arch Linux Archive](https://archive.archlinux.org) keeps every package (`/packages/<l>/<name>/`) and a dated copy of the repositories (`/repos/<yyyy>/<mm>/<dd>/`, from 2013 to 2026).
  - Arch supports only full upgrades: a system takes one consistent state of the repositories, never a part of a newer one.

### 2.2 The AUR

- **Recipes, not packages:** the AUR holds PKGBUILDs, one git repository per package base. Nothing is built or signed by Arch, and anyone may upload. On 2026-12-30: 132,242 packages in 124,164 bases.
- **Git:** `https://aur.archlinux.org/<base>.git`, over smart HTTP (`info/refs?service=git-upload-pack` answers `application/x-git-upload-pack-advertisement`) and dumb HTTP (plain `info/refs`).
  - cgit also serves each base as `/cgit/aur.git/snapshot/<base>.tar.gz` (the RPC's `URLPath`) and single files as `/cgit/aur.git/plain/<file>?h=<base>`.
  - One `.SRCINFO` request answered `502` once, then `200` on retry.
- **RPC v5:** `/rpc/v5/info?arg[]=<name>…` answers `multiinfo`.
  - Fields: `Name`, `Version`, `PackageBase`, `URLPath`, `Depends`, `MakeDepends`, `OptDepends`, `Maintainer`, `OutOfDate`, `Popularity`, `LastModified`, and others.
  - `search` exists too.
- **Dumps:** `packages-meta-ext-v1.json.gz` (15,735,146 bytes: every package with its RPC fields) and `packages.gz` (609,062 bytes: the names).
- **Sources come from anywhere:** a PKGBUILD's `source` names URLs that `makepkg` downloads, checked against its `sha256sums` (or `SKIP`).
  - Measured on the 30 most popular bases (one `.SRCINFO` unreadable), 2026-12-30:
    - 69 `https` sources, 3 `git+https` and 32 local files;
    - from 14 hosts: `github.com` 26, `downloads.sourceforge.net` 11, `raw.githubusercontent.com` 10, then vendors' own (`downloads.claude.ai`, `dl.google.com`, `update.code.visualstudio.com`, `zoom.us`, …) and `static.crates.io`.
  - 12 of the 30 are `-bin` packages that repackage a vendor's binary.
  - Builds may download more in `build()`: a Rust package runs cargo, which needs crates.io.

## 3. What clients fetch

### 3.1 pacman 7.1.0

Recorded through a logging TLS relay inside a network namespace with only loopback, with `Server = https://geo.mirror.pkgbuild.com/$repo/os/$arch`:

- **No default mirror:** the bootstrap's `/etc/pacman.d/mirrorlist` has its 425 servers commented out. Each system names its own, often `geo.mirror.pkgbuild.com`.
- **Defaults:** `SigLevel = Required DatabaseOptional`, `ParallelDownloads = 5`, `DownloadUser = alpm`.
- **`pacman -Sy`:** `GET <repo>.db` and `<repo>.db.sig` for each repository. The `.sig` is `404` and optional.
- **`pacman -S`:** each package, then its **`.sig`**, though the database holds the same signature in `%PGPSIG%`. User agent `pacman/7.1.0 (Linux x86_64) libalpm/16.0.1`.
- Conditional requests on the databases were not checked.

### 3.2 What a missing file does

With `oniguruma-6.9.10-3-x86_64.pkg.tar.zst` answered `404` and `pacman -S jq`:

- `error: failed retrieving file … 404`, `failed to commit transaction`, exit 1.
- **Nothing installed:** pacman downloads every package first, as apt and dnf do (`docs/refs/rpm.md` §3.2).

### 3.3 AUR helpers

- yay and paru query the RPC (`info`, `search`), clone `https://aur.archlinux.org/<base>.git`, and run `makepkg`. That fetches the `source` URLs and installs dependencies from the official repositories with pacman. (From their documentation and the RPC's fields; not traced here.)

### 3.4 Trust

- A site's CA appended to `/etc/ca-certificates/extracted/tls-ca-bundle.pem` (which `/etc/ssl/certs/ca-certificates.crt` links to) was enough for pacman. On a real system, `trust anchor` or `/etc/ca-certificates/trust-source/anchors/` with `update-ca-trust` is the supported way; it was not run here.

## 4. What other tools do

- Arch mirrors sync whole repositories by rsync. The Arch Linux Archive keeps dated states; tools such as `pacoloco` or `pacredir` cache packages as clients ask. AUR caches exist (`aurutils` repositories of built packages). None was run here.

## 5. Consequences for `agm`

These are notes for the decision of DESIGN §13; nothing here is built.

### 5.1 The official repositories: close to `apt`, simpler

- **A repository** is a set of Arch repositories (`core`, `extra`, `multilib`), `full` or `subset` closed over `%DEPENDS%` and provides.
- **Integrity:** the databases give each package's whole-file SHA-256. `agm` keys files by it.
- **Trust:**
  - Each package is signed by its packager. Online, `agm` can check each signature against the `archlinux-keyring` keyring, as pacman does; `sqv` already does it here, and rPGP verifies EdDSA and RSA v4.
  - The databases are unsigned. Their only trust online is HTTPS to the mirror, and on a site, the package signatures that pacman checks.
- **Serve the `.sig` files** beside the packages (§3.1). The `.db.sig` that pacman asks for can stay `404`.
- **Snapshot as a whole:** Arch's rolling model means a snapshot must be one state of all three repositories at once, which is what `agm`'s snapshots already are.
  - A site that skips a release takes the newer state whole: no partial upgrade.
  - The Arch Linux Archive's dated repositories would give L2 fixtures.
- **Holes fail cleanly** (§3.2).
- **Hosts:** no default mirror, so the site serves whichever names its clients use. `geo.mirror.pkgbuild.com` is the obvious one, and the setup page would write the `mirrorlist`.
- **Sizes:** `core`, `extra` and `multilib` for x86_64 are 114 GB, and change daily. A subset for some hosts is a few GB.

### 5.2 The AUR: not a repository to mirror

- **A mirror of PKGBUILDs is easy, but useless alone.**
  - The git repositories, the RPC and the dumps are small: the dump is 15.7 MB, a base's repository a few KB.
  - Each build then downloads its sources from arbitrary hosts (§2.2), and often runs a language's package manager.
- **What would make the AUR work offline:**
  1. mirror the chosen bases' git repositories under `aur.archlinux.org`, and answer the RPC from them;
  2. mirror each `source` URL by its `sha256sums`, which is close to `http` repositories (`agm`'s `http` kind) and `github-release`;
  3. mirror what builds fetch: cargo, PyPI and npm, which `agm` has or plans.

  `-git` packages track a branch and cannot be pinned.
- **Nothing is signed or reviewed:** the trust is in each PKGBUILD's author. A site that builds AUR packages runs their code.
- **The better path:** build chosen AUR packages online, sign them with the operator's own key, and carry them as a pacman repository of the operator's. That is a new upstream kind, not a mirror of the AUR.

## 6. Checking against the real thing

- **L1:** none yet.
- **Live, by hand, 2026-12-30:**
  - `curl` for the listings, databases, packages and the AUR's RPC, dumps and cgit;
  - `tar` and Python for the databases;
  - `sqv` 1.3 with `archlinux.gpg` for a package signature;
  - pacman in the bootstrap root, chrooted, in a network namespace with only loopback, behind the logging TLS relay of `docs/refs/rpm.md` §6.
- **L2,** if built: the Arch Linux Archive's `/repos/<date>/`.

## 7. Watch

- [Arch news](https://archlinux.org/news/): keyring changes, manual interventions.
- pacman's releases: signature handling, database signing.
- The AUR's RPC version, and its rate limits.

## 8. Open points

- Conditional requests and ranges by pacman.
- Whether pacman tolerates a `404` `.sig` for a package when the database carries `%PGPSIG%`.
- AUR helpers traced (yay, paru), and how a site would answer the RPC's `search`.
- `.files` databases (`pacman -F`), not traced.

## 9. Verification log

- **2026-12-30, live (R100):**
  - the official repositories read as in §2.1;
  - the AUR as in §2.2, with the source hosts of its 30 most popular bases;
  - pacman 7.1.0 run as in §3;
  - no code follows yet.
