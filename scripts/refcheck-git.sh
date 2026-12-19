#!/usr/bin/env bash
# G6 to G11: the L3 check of the git reference (docs/refs/git.md §9). Syncs one
# small repository of GitHub and one of GitLab as they are today, carries
# them to a scratch site, and uses them there at their original URLs: real
# git clones, shallow-clones and fetches by id, and real cargo builds a git
# dependency; then the same from the static tree behind nginx, when nginx is
# installed. What the site lists is compared with what upstream lists. Two
# small repositories with Git LFS are synced with them, and git lfs pulls
# their objects from the site. Single files are compared with the forges',
# by every form of their raw URLs.
#
# It downloads some 150 MB from three public forges, so it is run by hand, never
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
for tool in git git-lfs cargo; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done

# A crate without any dependency, and a small project of GitLab's own.
HUB=github.com/SergioBenitez/version_check
LAB=gitlab.com/gitlab-org/release-cli
# With LFS objects: five small files, and GitLab's own test repository.
HUB_LFS=github.com/seeraven/lfs-example
LAB_LFS=gitlab.com/gitlab-org/gitlab-test
# A repository whose .lfsconfig names the LFS server of another forge.
HUB_ELSEWHERE=github.com/Kitware/VTK-m
LFS_HOST=gitlab.kitware.com
cat >"$TMP/online/agm.toml" <<EOT
[repository.git]
kind = "git"
repos = ["$HUB", "$LAB"]

[repository.lfs]
kind = "git"
repos = ["$HUB_LFS", "$LAB_LFS"]
lfs = { "$LAB_LFS" = "all" }

[repository.elsewhere]
kind = "git"
repos = ["$HUB_ELSEWHERE"]
lfs_servers = ["$LFS_HOST"]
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
at_most "the online store" "$(bytes "$TMP/online/store")" 314572800
grep -rqE 'X-Amz-|[?&]actor=' "$TMP/online" "$TMP/site" "$TMP/media" &&
  die "a signed URL was kept"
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

say "pulling the LFS objects of $HUB_LFS from the site"
client git clone -q "https://$HUB_LFS" "$TMP/hub-lfs"
git -C "$TMP/hub-lfs" lfs install --local >/dev/null
# Everything, whatever the repository's .lfsconfig leaves out.
client git -C "$TMP/hub-lfs" lfs pull --include='*' --exclude='' >&2 || die "$HUB_LFS: git lfs pull failed"
git -C "$TMP/hub-lfs" lfs fsck >&2 || die "$HUB_LFS: an LFS object is damaged"
PULLED=$(git -C "$TMP/hub-lfs" lfs ls-files | grep -c ' \* ') || die "$HUB_LFS: no LFS file was pulled"
[ "$PULLED" = "$(git -C "$TMP/hub-lfs" lfs ls-files | wc -l)" ] || die "$HUB_LFS: a pointer is left"

say "fetching every LFS object of $LAB_LFS from the site"
client git clone -q "https://$LAB_LFS" "$TMP/lab-lfs"
# It fails for the objects GitLab lacks too; those it has must all come.
client git -C "$TMP/lab-lfs" lfs fetch --all >"$TMP/lab-lfs.log" 2>&1 || true
python3 -I - "$TMP/online/selection/lfs.json" "$LAB_LFS" >"$TMP/carried" <<'PY'
import json, sys
repos = json.load(open(sys.argv[1]))["repos"]
lfs = next(repo["lfs"] for repo in repos if repo["repo"] == sys.argv[2])
print(*sorted(o["oid"] for o in lfs["objects"] if not o["absent"]), sep="\n")
PY
FETCHED=$(wc -l <"$TMP/carried")
[ "$FETCHED" -gt 1 ] || die "$LAB_LFS: no LFS objects any more; choose another"
find "$TMP/lab-lfs/.git/lfs/objects" -type f -printf '%f\n' | sort | cmp - "$TMP/carried" >&2 ||
  die "$LAB_LFS: the client's LFS objects are not those carried: $(cat "$TMP/lab-lfs.log")"
say "pulling the LFS objects of $HUB_ELSEWHERE from the site, by way of $LFS_HOST"
client git clone -q "https://$HUB_ELSEWHERE" "$TMP/elsewhere"
git -C "$TMP/elsewhere" lfs install --local >/dev/null
[ "$(git -C "$TMP/elsewhere" config --blob HEAD:.lfsconfig lfs.url)" = "https://$LFS_HOST/vtk/vtk-m.git/info/lfs" ] ||
  die "$HUB_ELSEWHERE names another LFS server now; choose another"
client git -C "$TMP/elsewhere" lfs pull >&2 || die "$HUB_ELSEWHERE: git lfs pull failed"
git -C "$TMP/elsewhere" lfs fsck >&2 || die "$HUB_ELSEWHERE: an LFS object is damaged"
ELSEWHERE=$(git -C "$TMP/elsewhere" lfs ls-files | grep -c ' \* ') || die "$HUB_ELSEWHERE: no LFS file was pulled"

LFS="$PULLED LFS files of $HUB_LFS and fetched the $FETCHED objects of $LAB_LFS that upstream has, and the $ELSEWHERE LFS files of $HUB_ELSEWHERE through $LFS_HOST (G11)"

say "comparing single files with the forges'"
BRANCH=$(git -C "$TMP/hub" symbolic-ref --short HEAD)
TAG=$(git -C "$TMP/hub" tag | tail -n 1)
HEAD_ID=$(git -C "$TMP/hub" rev-parse HEAD)
LAB_BRANCH=$(git -C "$TMP/lab" symbolic-ref --short HEAD)
LFS_FILE=$(git -C "$TMP/hub-lfs" lfs ls-files -n | awk 'NR == 1')
RAW=https://raw.githubusercontent.com/${HUB#*/}
RAW_LFS=${HUB_LFS#*/}/HEAD/$LFS_FILE
FORMS=0
# An image's type is the LFS object's own business; GitLab adds its own.
for url in "$RAW/$BRANCH/Cargo.toml" "$RAW/refs/heads/$BRANCH/Cargo.toml" "$RAW/HEAD/src/lib.rs" \
  "$RAW/$TAG/Cargo.toml" "$RAW/refs/tags/$TAG/Cargo.toml" "$RAW/$HEAD_ID/Cargo.toml" \
  "$RAW/${HEAD_ID:0:9}/Cargo.toml" "$RAW/$BRANCH/src" "$RAW/$BRANCH/no-such-file" \
  "https://$HUB/raw/$BRANCH/Cargo.toml" "https://raw.githubusercontent.com/$RAW_LFS" \
  "https://media.githubusercontent.com/media/$RAW_LFS" "https://github.com/${RAW_LFS/HEAD/raw\/HEAD}" \
  "https://media.githubusercontent.com/media/${HUB#*/}/HEAD/Cargo.toml" \
  "https://$LAB/-/raw/$LAB_BRANCH/README.md" "https://$LAB/-/raw/HEAD/README.md" \
  "https://$LAB_LFS/-/raw/lock-detection/files/locked/bar.lfs"; do
  UPSTREAM=$(curl -sSL -m 60 -o "$TMP/raw.upstream" -w '%{http_code} %{content_type}' "$url")
  SITE=$(client curl -sSL -m 60 -o "$TMP/raw.site" -w '%{http_code} %{content_type}' "$url")
  [ "${UPSTREAM%% *}" = "${SITE%% *}" ] || die "$url: $SITE, upstream $UPSTREAM"
  if [ "${SITE%% *}" = 200 ]; then
    cmp "$TMP/raw.upstream" "$TMP/raw.site" || die "$url: other bytes than upstream's"
    case $url in "$RAW"/*) [ "$UPSTREAM" = "$SITE" ] || die "$url: $SITE, upstream $UPSTREAM" ;; esac
  fi
  FORMS=$((FORMS + 1))
done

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

printf '%s, L3 (G6, scripts/refcheck-git.sh): %s and %s synced (%s bytes of bare repositories), carried and served; git %s listed the same %s branches and tags as upstream, cloned both, shallow too, with a clean fsck, and fetched their first commits by id; a push is 403 and an unmirrored repository 404; git-lfs %s pulled %s; %s raw URLs (G9) gave the status and the bytes of the forges; %s built a git dependency at %s; %s.\n' \
  "$DATE" "$HUB" "$LAB" "$SYNCED" "$(git --version | awk '{ print $3 }')" "$REFS" \
  "$(git lfs version | sed 's,git-lfs/\([^ ]*\).*,\1,')" "$LFS" "$FORMS" \
  "$(cargo --version | cut -d' ' -f1,2)" "${COMMIT:0:12}" "$STATIC"
