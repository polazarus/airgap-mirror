#!/usr/bin/env bash
# G6, G7: the L3 check of the git reference (docs/refs/git.md §9). Syncs one
# small repository of GitHub and one of GitLab as they are today, carries
# them to a scratch site, and uses them there at their original URLs: real
# git clones, shallow-clones and fetches by id, and real cargo builds a git
# dependency; then the same from the static tree behind nginx, when nginx is
# installed. What the site lists is compared with what upstream lists.
#
# It downloads a few MB from two public forges, so it is run by hand, never
# in CI; it fails above 100 MiB synced. Progress goes to stderr; the line
# for the verification log to stdout, only after every check passes.
#
# Usage: scripts/refcheck-git.sh (refcheck-lib.sh: AGM_BIN,
# AGM_REFCHECK_KEEP)

set -euo pipefail
NAME=git
# shellcheck source=scripts/refcheck-lib.sh
. "$(dirname -- "$0")/refcheck-lib.sh"
start "$@"
for tool in git cargo; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done

# A crate without any dependency, and a small project of GitLab's own.
HUB=github.com/SergioBenitez/version_check
LAB=gitlab.com/gitlab-org/release-cli
cat >"$TMP/online/agm.toml" <<EOT
[repository.git]
kind = "git"
repos = ["$HUB", "$LAB"]
EOT

# git without the host's configuration: upstream's, or with `client` the site's.
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
# list REPO: its branches and tags, peeled tags included.
list() { git ls-remote --heads --tags "https://$1"; }

list "$HUB" >"$TMP/hub.before"
list "$LAB" >"$TMP/lab.before"
sync_and_serve
SYNCED=$(bytes "$TMP/online/git")
at_most "the online repositories" "$SYNCED" 104857600
export GIT_SSL_CAINFO=$CA

for side in hub lab; do
  case $side in hub) repo=$HUB ;; *) repo=$LAB ;; esac
  say "listing and cloning $repo from the site"
  client git ls-remote --heads --tags "https://$repo" >"$TMP/$side.site"
  cmp "$TMP/$side.before" "$TMP/$side.site" ||
    die "$repo: the site's refs are not upstream's (if upstream just moved, run it again)"
  client git ls-remote "https://$repo" | grep -q refs/agm && die "$repo: refs/agm/ is listed"
  client git clone -q "https://$repo" "$TMP/$side"
  client git clone -q --depth=1 "https://$repo.git" "$TMP/$side.shallow"
  git -C "$TMP/$side" fsck --strict --no-dangling >&2 || die "$repo: the clone is damaged"
  ID=$(git -C "$TMP/$side" rev-list --max-parents=0 HEAD | tail -n 1)
  client git -C "$TMP/$side.shallow" fetch -q origin "$ID" || die "$repo: no fetch by id"
done
REFS=$(($(grep -vc '\^{}$' "$TMP/hub.site") + $(grep -vc '\^{}$' "$TMP/lab.site")))

say "refusing a push and an unmirrored repository"
if client git -C "$TMP/hub" push -q origin HEAD:refs/heads/agm-refcheck 2>"$TMP/push"; then
  die "the site took a push"
fi
grep -q 403 "$TMP/push" || die "a push is not a 403: $(cat "$TMP/push")"
if client git ls-remote https://github.com/BurntSushi/memchr 2>"$TMP/unknown"; then
  die "a repository that is not mirrored is listed"
fi
grep -q 'not found' "$TMP/unknown" || die "not a 404: $(cat "$TMP/unknown")"

COMMIT=$(git -C "$TMP/hub" rev-parse HEAD)
# build WHAT [VARIABLE=VALUE]: a project with a git dependency, from nothing.
build() {
  say "building a cargo git dependency from $1"
  rm -rf "$TMP/app" "$TMP/cargo" "$TMP/target"
  mkdir -p "$TMP/app/src" "$TMP/cargo"
  cat >"$TMP/app/Cargo.toml" <<EOT
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
version_check = { git = "https://$HUB" }

[workspace]
EOT
  printf 'fn main() { println!("{}", version_check::is_min_version("1.0.0").unwrap()) }\n' >"$TMP/app/src/main.rs"
  local toolchain out
  toolchain=$(rustup show active-toolchain 2>/dev/null | cut -d' ' -f1 || true)
  out=$(cd "$TMP/app" && client env CARGO_HOME="$TMP/cargo" CARGO_TARGET_DIR="$TMP/target" \
    ${toolchain:+RUSTUP_TOOLCHAIN="$toolchain"} CARGO_HTTP_CAINFO="$CA" CARGO_HTTP_PROXY="$PROXY" "${@:2}" cargo run -q)
  [ "$out" = true ] || die "the program with the git dependency printed $out"
  grep -q "$COMMIT" "$TMP/app/Cargo.lock" || die "cargo did not lock $COMMIT"
}
build "agm serve"

STATIC="nginx is not installed, so the static tree was not checked"
NGINX=$(PATH="$PATH:/usr/sbin" command -v nginx || true)
if [ -n "$NGINX" ]; then
  say "cloning from the static tree behind nginx"
  serve_static "$NGINX"
  for side in hub lab; do
    case $side in hub) repo=$HUB ;; *) repo=$LAB ;; esac
    client git ls-remote --heads --tags "https://$repo" >"$TMP/$side.static"
    cmp "$TMP/$side.before" "$TMP/$side.static" || die "$repo: the static tree lists other refs"
    client git clone -q "https://$repo" "$TMP/$side.www"
    client git clone -q "https://$repo.git" "$TMP/$side.www.git"
    git -C "$TMP/$side.www" fsck --strict --no-dangling >&2 || die "$repo: the static clone is damaged"
    [ "$(git -C "$TMP/$side.www" rev-parse HEAD)" = "$(git -C "$TMP/$side" rev-parse HEAD)" ] || die "$repo: another HEAD"
  done
  if client git clone -q --depth=1 "https://$HUB" "$TMP/depth" 2>"$TMP/depth.log"; then
    die "a shallow clone from plain files worked: docs/refs/git.md says it cannot"
  fi
  build "the static tree" CARGO_NET_GIT_FETCH_WITH_CLI=true
  STATIC="$("$NGINX" -v 2>&1 | sed 's/.*: //') over the static tree (G7) listed the same refs, gave the same clones, and the same build with cargo's net.git-fetch-with-cli"
fi

printf '%s, L3 (G6, scripts/refcheck-git.sh): %s and %s synced (%s bytes of bare repositories), carried and served; git %s listed the same %s branches and tags as upstream, cloned both, shallow too, with a clean fsck, and fetched their first commits by id; a push is 403 and an unmirrored repository 404; %s built a git dependency at %s; %s.\n' \
  "$DATE" "$HUB" "$LAB" "$SYNCED" "$(git --version | awk '{ print $3 }')" "$REFS" \
  "$(cargo --version | cut -d' ' -f1,2)" "${COMMIT:0:12}" "$STATIC"
