#!/usr/bin/env bash
# F7: the L3 check of the rustup reference (docs/refs/rustup.md §9). Syncs
# `stable` and its version number, profile minimal, with one cross target,
# from today's static.rust-lang.org; carries them to a scratch site; then
# does there what a new user does: the script of sh.rustup.rs, piped to sh,
# installs rustup and the toolchain, which compiles for both targets.
#
# It downloads over 100 MB, so it is run by hand, never in CI; it fails
# above 200 MiB synced or 180 MiB sent to the client. Progress goes to
# stderr; the line for the verification log to stdout, only after every
# check passes.
#
# Usage: scripts/refcheck-rustup.sh (refcheck-lib.sh: AGM_BIN,
# AGM_REFCHECK_KEEP)

set -euo pipefail
NAME=rustup
# shellcheck source=scripts/refcheck-lib.sh
. "$(dirname -- "$0")/refcheck-lib.sh"
start "$@"

HOST=x86_64-unknown-linux-gnu
TARGET=wasm32-unknown-unknown
[ "$(uname -sm)" = "Linux x86_64" ] || die "the check runs $HOST binaries"

# The version `stable` names today: both names share their archives.
VERSION=$(curl -fsS --max-time 60 https://static.rust-lang.org/dist/channel-rust-stable.toml |
  awk -F'"' '/^\[pkg\.rust\]$/ { found = 1 } found && /^version = / { split($2, part, " "); print part[1]; found = 0 }')
[[ "$VERSION" =~ ^1\.[0-9]+\.[0-9]+$ ]] || die "no version in today's stable manifest: $VERSION"
cat >"$TMP/online/agm.toml" <<EOT
[repository.rust]
kind = "rustup"
toolchains = ["stable", "$VERSION"]
hosts = ["$HOST"]
targets = ["$TARGET"]
profile = "minimal"
EOT
sync_and_serve
SYNCED=$(bytes "$TMP/online/store")
at_most "the online store" "$SYNCED" $((200 * 1024 * 1024))

# rust COMMAND...: with a home of its own, and no mirror variable.
rust() {
  client env -u RUSTUP_DIST_SERVER -u RUSTUP_DIST_ROOT -u RUSTUP_UPDATE_ROOT -u RUSTUP_TOOLCHAIN \
    HOME="$TMP/home" CARGO_HOME="$TMP/home/.cargo" RUSTUP_HOME="$TMP/home/.rustup" \
    RUSTUP_INIT_SKIP_PATH_CHECK=yes "$@"
}
mkdir -p "$TMP/home"
BIN="$TMP/home/.cargo/bin"

say "installing rustup and the toolchain from the site with its script"
rust sh -c "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs/ |
  sh -s -- -y --no-modify-path --default-toolchain stable --profile minimal" >&2
rust "$BIN/rustup" target add "$TARGET" >&2
# The installed version is the one the site advertises: nothing to fetch.
rust "$BIN/rustup" self update >&2

say "compiling with it"
printf 'fn main() { println!("built by {}", "the mirrored toolchain"); }\n' >"$TMP/main.rs"
rust "$BIN/rustc" -o "$TMP/main" "$TMP/main.rs"
[ "$("$TMP/main")" = "built by the mirrored toolchain" ] || die "the program is wrong"
printf 'pub fn one() -> u32 { 1 }\n' >"$TMP/lib.rs"
rust "$BIN/rustc" --target "$TARGET" --crate-type rlib -o "$TMP/lib.rlib" "$TMP/lib.rs"
RUSTC=$(rust "$BIN/rustc" --version)
case $RUSTC in "rustc $VERSION "*) ;; *) die "$RUSTC is not $VERSION" ;; esac
RUSTUP=$(rust "$BIN/rustup" --version 2>/dev/null | awk '{ print $2 }')

say "checking the pinned name, and one not mirrored"
for name in stable "$VERSION"; do
  client curl -q -fsS --max-time 60 -o "$TMP/$name.toml" "https://static.rust-lang.org/dist/channel-rust-$name.toml"
done
cmp "$TMP/stable.toml" "$TMP/$VERSION.toml" || die "stable and $VERSION differ on the site"
if rust "$BIN/rustup" toolchain install 1.0.0 --profile minimal --no-self-update >"$TMP/unmirrored.log" 2>&1; then
  die "a toolchain that is not mirrored installed"
fi

read -r CONNECTIONS CLIENT < <(received)
at_most "the client" "$CLIENT" $((180 * 1024 * 1024))
printf '%s, L3 (F7, scripts/refcheck-rustup.sh): stable and %s (minimal, %s, with %s) synced into an online store of %s bytes; from the site, the sh.rustup.rs script installed rustup %s and the toolchain, target add and self update passed, and %s compiled for both targets; the client received %s bytes over %s connections, TLS included; 1.0.0, not mirrored, failed.\n' \
  "$DATE" "$VERSION" "$HOST" "$TARGET" "$SYNCED" "$RUSTUP" "$RUSTC" "$CLIENT" "$CONNECTIONS"
