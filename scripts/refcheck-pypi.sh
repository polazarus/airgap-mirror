#!/usr/bin/env bash
# H11: the L3 check of the PyPI reference (docs/refs/pypi.md §6). Locks a
# small project (requests) with uv against today's PyPI; syncs that
# `uv.lock` and a pin (six) for this machine's Python 3.10 and 3.13 from
# pypi.org; carries them to a scratch site; then installs from it, with no
# index setting, as users do: pip (the newest and 22.0.2), `uv pip
# install`, `uv sync --frozen` and `poetry install`, and pip again from the
# static tree behind nginx when nginx is installed. A project not mirrored
# fails.
#
# It reads PyPI's root (about 50 MB) and makes its clients from PyPI with
# uv (pip, pip 22.0.2 on a Python 3.10 uv downloads, Poetry), so it is run
# by hand, never in CI; it fails above 150 MiB synced or 30 MiB sent to the
# clients. Progress goes to stderr; the line for the verification log to
# stdout, only after every check passes.
#
# Usage: scripts/refcheck-pypi.sh (refcheck-lib.sh: AGM_BIN,
# AGM_REFCHECK_KEEP). Needs uv.

set -euo pipefail
NAME=pypi
# shellcheck source=scripts/refcheck-lib.sh
. "$(dirname -- "$0")/refcheck-lib.sh"
start "$@"

[ "$(uname -sm)" = "Linux x86_64" ] || die "the check installs x86_64 Linux wheels"
UV=$(command -v uv) || die "uv is not installed"
GLIBC=$(python3 -c 'import platform; print(platform.libc_ver()[1])')
[[ "$GLIBC" =~ ^2\.[0-9]+$ ]] || die "no glibc version: $GLIBC"
PLATFORM="manylinux_${GLIBC/./_}_x86_64"

# The clients and the lock, from today's PyPI, before anything reaches the
# site.
say "making the clients and locking the project against pypi.org"
export UV_CACHE_DIR="$TMP/tool-cache" UV_NO_CONFIG=1
TOOLS="$TMP/tools"
"$UV" venv -q -p 3.13 "$TOOLS/cur" >&2
"$UV" pip install -q -p "$TOOLS/cur/bin/python" pip >&2
"$UV" venv -q -p 3.10 "$TOOLS/old" >&2
"$UV" pip install -q -p "$TOOLS/old/bin/python" pip==22.0.2 >&2
"$UV" venv -q -p 3.13 "$TOOLS/poetry" >&2
"$UV" pip install -q -p "$TOOLS/poetry/bin/python" poetry >&2
mkdir -p "$TMP/project" "$TMP/online/inputs"
cat >"$TMP/project/pyproject.toml" <<'EOT'
[project]
name = "demo"
version = "0.1.0"
requires-python = ">=3.10"
dependencies = ["requests"]
EOT
(cd "$TMP/project" && "$UV" lock -q) >&2
cp "$TMP/project/uv.lock" "$TMP/online/inputs/uv.lock"
unset UV_CACHE_DIR UV_NO_CONFIG

cat >"$TMP/online/agm.toml" <<EOT
[repository.pypi]
kind = "pypi"
targets = [{ python = ["3.10", "3.13"], platform = ["$PLATFORM"] }]
requirements = ["inputs/uv.lock"]
pins = ["six"]
EOT
sync_and_serve
SYNCED=$(bytes "$TMP/online/store")
at_most "the online store" "$SYNCED" $((150 * 1024 * 1024))

# py COMMAND...: with a home of its own, only the site's CA, and no index,
# mirror or configuration variable.
py() {
  client env -u PIP_INDEX_URL -u PIP_EXTRA_INDEX_URL -u UV_INDEX_URL -u UV_DEFAULT_INDEX \
    -u UV_INDEX -u UV_EXTRA_INDEX_URL -u VIRTUAL_ENV -u UV_PYTHON \
    HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/home/config" XDG_CACHE_HOME="$TMP/home/cache" \
    PIP_CONFIG_FILE=/dev/null PIP_NO_CACHE_DIR=1 PIP_DISABLE_PIP_VERSION_CHECK=1 PIP_CERT="$CA" \
    REQUESTS_CA_BUNDLE="$CA" UV_NO_CONFIG=1 UV_CACHE_DIR="$TMP/home/uv-cache" \
    UV_PYTHON_DOWNLOADS=never POETRY_CACHE_DIR="$TMP/home/poetry-cache" \
    POETRY_CONFIG_DIR="$TMP/home/poetry-config" POETRY_VIRTUALENVS_IN_PROJECT=true \
    POETRY_NO_INTERACTION=1 "$@"
}
mkdir -p "$TMP/home" "$TMP/clients"
C="$TMP/clients"

say "pip, the newest and 22.0.2"
py "$TOOLS/cur/bin/python" -m pip install -q --target "$C/pip" requests six >&2
PYTHONPATH="$C/pip" "$TOOLS/cur/bin/python" -c 'import requests, six'
py "$TOOLS/old/bin/python" -m pip install -q --target "$C/old" requests six >&2
PYTHONPATH="$C/old" "$TOOLS/old/bin/python" -c 'import requests, six'
PIP=$("$TOOLS/cur/bin/python" -m pip --version | awk '{ print $2 }')

say "uv pip install and uv sync --frozen"
py "$UV" pip install -q --python "$TOOLS/cur/bin/python" --target "$C/uv" requests six >&2
PYTHONPATH="$C/uv" "$TOOLS/cur/bin/python" -c 'import requests, six'
cp -r "$TMP/project" "$C/sync"
(cd "$C/sync" && py "$UV" sync -q --frozen --python "$TOOLS/cur/bin/python") >&2
"$C/sync/.venv/bin/python" -c 'import requests'
UVV=$("$UV" --version | awk '{ print $2 }')

say "poetry install"
mkdir -p "$C/poetry"
cat >"$C/poetry/pyproject.toml" <<'EOT'
[project]
name = "demo"
version = "0.1.0"
requires-python = ">=3.13"
dependencies = ["requests", "six"]

[tool.poetry]
package-mode = false
EOT
(cd "$C/poetry" && py "$TOOLS/poetry/bin/poetry" install -q) >&2
"$C/poetry/.venv/bin/python" -c 'import requests, six'
POETRY=$("$TOOLS/poetry/bin/poetry" --version | sed 's/.*version \([^)]*\).*/\1/')

say "a project not mirrored"
if py "$TOOLS/cur/bin/python" -m pip install --target "$C/none" flask >"$TMP/none.log" 2>&1; then
  die "flask, not mirrored, installed"
fi
grep -q 'No matching distribution' "$TMP/none.log" || die "flask failed otherwise: $(tail -n 3 "$TMP/none.log")"

read -r CONNECTIONS CLIENT < <(received)
at_most "the clients" "$CLIENT" $((30 * 1024 * 1024))

STATIC="nginx is not installed, so the static tree was not checked"
NGINX=$(PATH="$PATH:/usr/sbin" command -v nginx || true)
if [ -n "$NGINX" ]; then
  say "pip from the static tree behind nginx"
  serve_static "$NGINX"
  py "$TOOLS/cur/bin/python" -m pip install -q --target "$C/static" requests six >&2
  PYTHONPATH="$C/static" "$TOOLS/cur/bin/python" -c 'import requests, six'
  STATIC="pip from the static tree behind $("$NGINX" -v 2>&1 | sed 's/.*: //') installed the same"
fi

REQUESTS=$(awk '/^name = "requests"$/ { getline; split($0, part, "\""); print part[2]; exit }' "$TMP/project/uv.lock")
printf '%s, L3 (H11, scripts/refcheck-pypi.sh): a uv.lock of requests %s and the pin six, for Python 3.10 and 3.13 on %s, synced from pypi.org into an online store of %s bytes; from the site, with no index setting, pip %s and pip 22.0.2 installed requests and six, uv %s installed them with uv pip install and the lock with uv sync --frozen, and Poetry %s locked and installed them; flask, not mirrored, failed; the clients received %s bytes over %s connections, TLS included; %s.\n' \
  "$DATE" "$REQUESTS" "$PLATFORM" "$SYNCED" "$PIP" "$UVV" "$POETRY" "$CLIENT" "$CONNECTIONS" "$STATIC"
