# Upstream signature fixtures (check C4, B2)

Real files, fetched on 2026-12-14, verified by `agm_sign::upstream`'s tests and, for comparison, by `sqv` 1.3 (apt's verifier on Debian 13).

| File | From |
|---|---|
| `debian-trixie.InRelease` | `deb.debian.org/debian/dists/trixie/InRelease` |
| `debian-trixie-security.{InRelease,Release,Release.gpg}` | `deb.debian.org/debian-security/dists/trixie-security/`, all three of one publication (`Date: Mon, 14 Dec 2026 21:28:00 UTC`) |
| `ubuntu-resolute-security.InRelease` | `security.ubuntu.com/ubuntu/dists/resolute-security/InRelease` |
| `vscode.InRelease` | `packages.microsoft.com/repos/code/dists/stable/InRelease` |
| `docker-trixie.InRelease` | `download.docker.com/linux/debian/dists/trixie/InRelease` |
| `debian-archive-keyring.pgp` | `/usr/share/keyrings/` of the `debian:trixie-slim` image (package `debian-archive-keyring`) |
| `ubuntu-archive-keyring.gpg` | `/usr/share/keyrings/` of the `ubuntu:26.04` image; a GnuPG keyring, with trust packets |
| `microsoft.asc` | `packages.microsoft.com/keys/microsoft.asc` |
| `docker.asc` | `download.docker.com/linux/debian/gpg` |
| `rust-key.asc` | `static.rust-lang.org/rust-key.gpg.ascii` |
| `channel-rust-1.8.0.toml{,.asc}` | `static.rust-lang.org/dist/`: the smallest signed manifest, for the refusal of Rust's SHA-1 key |
