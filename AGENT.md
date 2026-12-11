# AGENT.md

`agm`: a Rust tool that mirrors package repositories, toolchains and git for air-gapped networks.

## Read first

- `docs/protocol.md`: normative spec for everything that crosses the gap. It wins over `DESIGN.md` on details.
- `DESIGN.md`: model, reasons, phases (§11.3), decisions (§12), open questions (§13).
- `docs/modes.md`: operating modes by security level.
- Reviews write their tasks to `docs/tasks.md`. Pick from there, and tick a task in the same change that does it.

## Rules

- **Docs first:** a design or format change goes into the docs, in the same change as the code.
- **Plan:** work follows the phases in `DESIGN.md` §11.3. Run each check (C1–C4) when its phase says, and record the outcome there.
- **Minimal dependencies:** pure Rust, no C, except `ring` (vendored C and assembly for TLS and certificates, DESIGN §11.1); no other crate that builds C or links a system library. Discuss every new crate (DESIGN §11.1). The only external binaries are `git` and, optionally, `xorriso`.
- **Determinism:** online outputs depend only on inputs, configuration, histories and the reference time. No clock reads, no randomness, sorted iteration.
- **No site state online:** never store or log what a site sends after its planning run.
- **Times:** use `jiff` (`Timestamp`, `SignedDuration`) for every date, time and duration; no raw seconds in APIs, no hand-rolled calendar code. Convert at the edge where a dependency wants another type.
- **Strict parsing:** unknown fields are errors. Bound every read from transfer media.
- **Tests:** golden tests for every format, against the spec.
- **Lints:** clippy `pedantic` is on for the whole workspace. Every crate sets `[lints] workspace = true`. Allow a lint locally, with a reason, rather than globally.

## Commands

```
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check
```

## Git

Commit only when asked.
