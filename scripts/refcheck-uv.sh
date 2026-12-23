#!/usr/bin/env bash
# H11: the L3 check of the uv reference (docs/refs/uv.md §6). Syncs uv's
# latest release for x86_64 Linux and the CPython 3.13 its list names from
# GitHub; carries them to a scratch site; then does there what a new user
# does: uv's installer, piped to sh, installs uv, and that uv installs
# Python 3.13, which runs. A Python not mirrored fails.
#
# It asks GitHub's API a few times, within agm's unauthenticated budget
# (GITHUB_TOKEN is used when set), and downloads about 60 MB, so it is run
# by hand, never in CI; it fails above 150 MiB synced or 120 MiB sent to
# the client. Progress goes to stderr; the line for the verification log to
# stdout, only after every check passes.
#
# Usage: scripts/refcheck-uv.sh (refcheck-lib.sh: AGM_BIN,
# AGM_REFCHECK_KEEP)

set -euo pipefail
NAME=uv
# shellcheck source=scripts/refcheck-lib.sh
. "$(dirname -- "$0")/refcheck-lib.sh"
start "$@"

TRIPLE=x86_64-unknown-linux-gnu
[ "$(uname -sm)" = "Linux x86_64" ] || die "the check runs $TRIPLE binaries"
cat >"$TMP/online/agm.toml" <<EOT
[repository.uv]
kind = "uv"
versions = "latest"
pythons = ["3.13"]
triples = ["$TRIPLE"]
EOT
sync_and_serve
SYNCED=$(bytes "$TMP/online/store")
at_most "the online store" "$SYNCED" $((150 * 1024 * 1024))

# home COMMAND...: with a home of its own, only the site's CA, and no
# mirror variable.
home() {
  client env -u UV_PYTHON_INSTALL_MIRROR -u UV_PYTHON_DOWNLOADS_JSON_URL \
    -u UV_INSTALLER_GITHUB_BASE_URL -u UV_INSTALLER_GHE_BASE_URL -u UV_DOWNLOAD_URL \
    -u UV_PYTHON -u UV_PYTHON_DOWNLOADS -u VIRTUAL_ENV \
    HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/home/config" XDG_CACHE_HOME="$TMP/home/cache" \
    XDG_DATA_HOME="$TMP/home/data" XDG_BIN_HOME="$TMP/home/bin" UV_NO_CONFIG=1 \
    UV_CACHE_DIR="$TMP/home/uv-cache" UV_PYTHON_INSTALL_DIR="$TMP/home/pythons" \
    UV_PYTHON_BIN_DIR="$TMP/home/bin" UV_NO_MODIFY_PATH=1 "$@"
}
mkdir -p "$TMP/home"

say "installing uv from the site with its installer"
home sh -c 'curl -LsSf https://astral.sh/uv/install.sh | sh' >&2
UV="$TMP/home/bin/uv"
VERSION=$("$UV" --version | awk '{ print $2 }')

say "installing Python 3.13 with it"
home "$UV" python install 3.13 >&2
PYTHON=$(home "$UV" python find --managed-python 3.13)
RAN=$("$PYTHON" -c 'import platform; print(platform.python_version())')
case $RAN in 3.13.*) ;; *) die "Python $RAN is not 3.13" ;; esac

say "a Python not mirrored"
if home "$UV" python install 3.11 >"$TMP/unmirrored.log" 2>&1; then
  die "Python 3.11, not mirrored, installed"
fi

read -r CONNECTIONS CLIENT < <(received)
at_most "the client" "$CLIENT" $((120 * 1024 * 1024))
printf '%s, L3 (H11, scripts/refcheck-uv.sh): uv %s and CPython 3.13 for %s synced from GitHub into an online store of %s bytes; from the site, the installer of astral.sh/uv/install.sh installed uv %s, which installed CPython %s, and it ran; 3.11, not mirrored, failed; the client received %s bytes over %s connections, TLS included.\n' \
  "$DATE" "$VERSION" "$TRIPLE" "$SYNCED" "$VERSION" "$RAN" "$CLIENT" "$CONNECTIONS"
