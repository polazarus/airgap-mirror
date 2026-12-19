#!/usr/bin/env bash
# F7: the L3 check of the GitHub release reference
# (docs/refs/github-release.md §9). Syncs one 109-byte asset of
# BurntSushi/ripgrep 16.0.0 from today's GitHub, carries it to a scratch
# site, and downloads it there with real curl from its original URL.
#
# It spends the fetch host's real GitHub API allowance (60 calls an hour
# without a token), so it is run by hand, never in CI: it needs 10 calls
# left, and fails above 3 calls or 1 MiB. GITHUB_TOKEN is not used.
# Progress goes to stderr; the line for the verification log to stdout,
# only after every check passes.
#
# Usage: scripts/refcheck-github-release.sh (refcheck-lib.sh: AGM_BIN,
# AGM_REFCHECK_KEEP)

set -euo pipefail
NAME=github-release
# shellcheck source=scripts/refcheck-lib.sh
. "$(dirname -- "$0")/refcheck-lib.sh"
unset GITHUB_TOKEN
start "$@"

ASSET_NAME=ripgrep-16.0.0-aarch64-apple-darwin.tar.gz.sha256
BASE=https://github.com/BurntSushi/ripgrep/releases/download/16.0.0

# The calls left. Reading /rate_limit is not counted by GitHub.
remaining() {
  curl -fsS --max-time 30 https://api.github.com/rate_limit |
    python3 -I -c 'import json,sys; print(json.load(sys.stdin)["resources"]["core"]["remaining"])'
}

BEFORE=$(remaining)
[ "$BEFORE" -ge 10 ] || die "only $BEFORE GitHub API calls are left this hour; 10 are needed"
cat >"$TMP/online/agm.toml" <<EOT
[repository.assets]
kind = "github-release"
assets = { "BurntSushi/ripgrep" = { tags = "16.0.0", files = ["$ASSET_NAME"] } }
EOT
sync_and_serve
CALLS=$((BEFORE - $(remaining)))
[ "$CALLS" -le 3 ] || die "the sync used $CALLS API calls, over the budget of 3"

# get URL FILE: the status and the number of redirects.
get() { client curl -q -sS -L --max-time 30 -o "$2" -w '%{http_code} %{num_redirects}' "$1"; }

say "downloading the asset from the site"
[ "$(get "$BASE/$ASSET_NAME" "$TMP/asset")" = "200 0" ] || die "the asset is not a direct 200"
[ "$(get "$BASE/$ASSET_NAME.missing" "$TMP/missing")" = "404 0" ] || die "an unlisted asset is not a 404"
[ "$(get https://api.github.com/rate_limit "$TMP/api")" = "404 0" ] || die "the API is answered by the site"
say "comparing it with GitHub's own"
curl -fsSL --max-time 60 -o "$TMP/upstream" "$BASE/$ASSET_NAME"
cmp "$TMP/asset" "$TMP/upstream" || die "the site's asset is not GitHub's"
SIZE=$(bytes "$TMP/asset")
at_most "the asset" "$SIZE" 1048576

printf '%s, L3 (F7, scripts/refcheck-github-release.sh): ripgrep 16.0.0 synced with %s API call(s) counted by GitHub (%s left before); curl %s got %s (%s bytes, SHA-256 %s) from the site at its original URL, with no redirect and the same bytes as GitHub; an unlisted asset and api.github.com are 404.\n' \
  "$DATE" "$CALLS" "$BEFORE" "$(curl --version | awk 'NR == 1 { print $2 }')" \
  "$ASSET_NAME" "$SIZE" "$(sha256sum "$TMP/asset" | cut -d' ' -f1)"
