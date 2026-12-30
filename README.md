# airgap-mirror (`agm`)

Mirror package repositories, toolchains and git for air-gapped networks.

An online host syncs what you select from upstream, builds snapshots and exports signed, incremental volumes. You carry them across the gap on removable media. On the air-gapped site, `agm` checks and imports them, then serves everything under the original domain names over HTTPS. Clients keep their default configuration: `cargo`, `pip`, `uv`, `apt`, `rustup` and `git clone https://github.com/...` work unchanged once they trust the site's CA.

- **What it mirrors:** crates.io (from lockfiles, pins, by popularity, or all of it), Debian and Ubuntu apt repositories (third-party ones and PPAs included), Rust toolchains through rustup, GitHub release assets, git repositories with Git LFS, PyPI, and uv with its Python builds.
- **Incremental:** each volume carries only what changed since the site's last release. Files a scanner removes on the way in become holes, which the site lists and the next medium fills.
- **Nothing goes back by default.** When a site needs something, a few lines on paper or a reviewed report go back, and `agm answer` replies with only what is missing ([`docs/modes.md`](docs/modes.md)).
- **Signed:** volumes are signed with OpenPGP v6 keys (ML-DSA-65 + Ed25519); sites check them against their own trust policy.
- **One static binary,** pure Rust except `ring`. It calls `git` and, optionally, `xorriso`.

## Status

No release yet: version 0.1.0, formats may still change. Every kind above has been through tests with real clients, and the minimum viable product (cargo, apt, rustup and git) through dry runs by the operator guide on systems with no route out. It has not yet been used in a real deployment.

## Documentation

- [`docs/operator.md`](docs/operator.md): how to run it, machine by machine.
- [`docs/modes.md`](docs/modes.md): operating modes by security level.
- [`docs/protocol.md`](docs/protocol.md): the normative spec of everything that crosses the gap.
- [`DESIGN.md`](DESIGN.md): the model, the reasons, the plan and the decisions.
- [`docs/refs/`](docs/refs/): one reference per repository kind.

## Building

```sh
cargo build --release
cargo test --workspace
```

[`docs/operator.md`](docs/operator.md) §2.1 builds the static binary a site installs.

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
