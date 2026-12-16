# Third-party apt repositories (task B15)

Real files, fetched 2026-12-16 over HTTPS from the publishers, for `tests/third_party.rs` (`docs/refs/apt.md` §6). Each `Packages` matches the size and SHA-256 its `InRelease` lists, and each `InRelease` verifies against `key.asc`.

| Directory | Files and their URLs |
|---|---|
| `docker/` | `https://download.docker.com/linux/debian/dists/trixie/InRelease`; `…/trixie/stable/binary-amd64/Packages.gz` (328 packages, every `Filename` below `dists/trixie/pool/`); `key.asc`, Docker's key, as in `agm-sign`'s fixtures (`https://download.docker.com/linux/debian/gpg`). Its `Release` has no `Codename`. |
| `virtualbox/` | `https://download.virtualbox.org/virtualbox/debian/dists/trixie/InRelease`; `…/trixie/contrib/binary-amd64/Packages.gz` (2 packages); `key.asc` from `https://www.virtualbox.org/download/oracle_vbox_2016.asc`. Its `Release` has no `Suite`. |
| `deadsnakes/` | `https://ppa.launchpadcontent.net/deadsnakes/ppa/ubuntu/dists/noble/InRelease`; `…/noble/main/binary-amd64/Packages.xz` (184 packages); `key.asc` from `keyserver.ubuntu.com`, fingerprint `F23C5A6CF475977595C89F51BA6932366A755776`. |

The selection takes the first of xz, gz and bz2 that `Release` lists (`docs/refs/apt.md` §4.3): gz for Docker and VirtualBox, xz for the PPA, so those are the files kept.
