# AGENTS.md

`agm`: a Rust tool that mirrors package repositories, toolchains and git for air-gapped networks.

## Read first

- `docs/protocol.md`: normative spec for everything that crosses the gap. It wins over `DESIGN.md` on details.
- `DESIGN.md`: model, reasons, phases (§11.3), decisions (§12), open questions (§13).
- `docs/modes.md`: operating modes by security level.
- `docs/operator.md`: how to run it, machine by machine. A change to a command's use goes there too.
- `docs/refs/`: one reference per repository kind: what upstream publishes, what clients fetch, the official references, and how to check them against the real thing.
- `docs/tasks.md`: the work, as tasks (below).

## Rules

- **Docs first:** a design or format change goes into the docs, in the same change as the code. Plans and designs are written in the repository, not only in chat.
- **References:** a change to how `agm` handles a kind updates its page in `docs/refs/` in the same change. A fact about an upstream or a client goes in with its source or its check, and a measurement with its date (`docs/refs/README.md`).
- **Plan:** work follows the phases in `DESIGN.md` §11.3. Run each check (C1–C5, §13) when its phase says, and record the outcome there.
- **Minimal dependencies:** pure Rust, no C, except `ring` (vendored C and assembly for TLS and certificates, DESIGN §11.1); no other crate that builds C or links a system library. Discuss every new crate (DESIGN §11.1). The only external binaries are `git` and, optionally, `xorriso`. Interop tests use `sqv` and real clients when installed; `AGM_REQUIRE_INTEROP=1` (CI) makes a missing one fail.
- **Determinism:** online outputs depend only on inputs, configuration, histories and the reference time. No clock reads, no randomness, sorted iteration.
- **No site state online:** never store or log what a site sends after its planning run.
- **Times:** use `jiff` (`Timestamp`, `SignedDuration`) for every date, time and duration; no raw seconds in APIs, no hand-rolled calendar code. Convert at the edge where a dependency wants another type.
- **Strict parsing:** unknown fields are errors. Bound every read from transfer media.
- **Formats at version 1 until the first release** (decision 64): change a format in place, keeping its tag and the store's format at 1; no reader or migration of an earlier shape. Compatibility starts between releases.
- **Tests:** golden tests for every format, against the spec.
- **Lints:** clippy `pedantic` is on for the whole workspace, and `unsafe_code` is forbidden there: no `unsafe` in agm's own code. Every crate sets `[lints] workspace = true`. Allow a lint locally, with a reason, rather than globally.

## Tasks

`docs/tasks.md` holds every piece of work: open tasks first, grouped by what they come before, then a one-line log of done ones.

- **Ids:** a letter per series, numbered in order, never reused or renumbered: `R` reviews and infrastructure, `P` phase 1, `A` phase 2a, `B` phase 2b, `D` the first deployment, `E` phase 2c, `F` phase 3, `G` phase 5, `H` phase 4, `I` phase 6, `J` phase 7 (`C` is taken by the checks C1–C5). A new phase takes the next letter.
- **Form:** `- [ ] **A5. Title.** What and why, with DESIGN and protocol references. *Done when* <a check someone else can run>.`
- **Before a phase starts:** break its §11.3 entry into tasks. The last task closes the phase: read the docs against the code, record the status in §11.3.
- **Doing one:** one task per commit, message `A5: <what changed>`, with its tests and docs. In that commit, move it to the Done log as one line. Measurements and outcomes go into DESIGN, not the task list.
- **Scope:** what you find on the way becomes a new task, unless it blocks the current one. A task done in part says so and opens a follow-up.
- **Keep the list true:** when a decision or a finding changes the plan, edit or delete the open tasks it touches in the same commit. Work that waits for a deployment stays in DESIGN §11.3, "When a deployment asks", not here.
- **Not yours to decide:** a task marked *Needs the owner's decision* waits for the owner.

## Commands

```
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check
cargo test --release --test e2e scale_check -- --ignored --nocapture   # C5, sized by AGM_SCALE_*
cargo test --release --test e2e the_shrunk_suites -- --ignored          # B9, needs AGM_APT_FIXTURES
cargo test --release --test e2e shrunk_suite_pipeline -- --ignored --nocapture   # B11, the same
cargo test --release --test e2e real_apt_build_dep -- --ignored --nocapture      # B29, the same, and apt
cargo test --release --test e2e cargo_full_pipeline -- --ignored --nocapture     # E8, needs AGM_CRATES_INDEX and AGM_POPULARITY
cargo test --release --test e2e real_uv_python_install -- --ignored               # H8, H9, needs AGM_UV_FIXTURES, curl
```

## Git

Commit only when asked. No attribution lines in commit messages.
