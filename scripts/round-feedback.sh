#!/bin/sh
# I16 (DESIGN §11.3, phase 6): a round of feedback modes 1 and 2 by the
# operator guide, with the agm binary, live pypi.org online, and the site
# (`agm serve`) and pip in a user and network namespace with only loopback,
# pypi.org and files.pythonhosted.org pointed at the site.
#
#   AGM=target/debug/agm AGM_PIP=/path/to/python-with-pip scripts/round-feedback.sh
#
# Needs unprivileged user namespaces, python3 and network access to
# pypi.org. AGM_CA_FILE adds a root certificate for the sync (a proxy's).
# Exits non-zero at the first step that fails.
set -eu
A=$(realpath "${AGM:-target/debug/agm}")
PY=${AGM_PIP:?set AGM_PIP to a Python that has pip}
W=$(mktemp -d "${TMPDIR:-/tmp}/agm-round.XXXXXX")
CA_ARG=${AGM_CA_FILE:+--ca-file $AGM_CA_FILE}
echo "working in $W"
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }
step() { printf '\n=== %s\n' "$*"; }
printf '127.0.0.1 localhost pypi.org files.pythonhosted.org\n' > "$W/hosts"
cat > "$W/lo_up.py" <<'LO'
import fcntl, socket, struct
SIOCGIFFLAGS, SIOCSIFFLAGS, IFF_UP = 0x8913, 0x8914, 0x1
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
req = struct.pack("16sh", b"lo", 0)
flags = struct.unpack("16sh", fcntl.ioctl(s, SIOCGIFFLAGS, req))[1]
fcntl.ioctl(s, SIOCSIFFLAGS, struct.pack("16sh", b"lo", flags | IFF_UP))
LO
# The scanner on the way in: remove every payload entry ending in $2.
scanner() {
  cp -r "$1" "$3"
  python3 -I - "$3" "$2" <<'PY'
import sys, zipfile, pathlib, io
root, name = pathlib.Path(sys.argv[1]), sys.argv[2]
for path in root.rglob("payload/*.zip"):
    out = io.BytesIO()
    with zipfile.ZipFile(path) as zin, zipfile.ZipFile(out, "w") as zout:
        for info in zin.infolist():
            if info.filename.endswith(name):
                print("scanner removed", info.filename)
                continue
            zout.writestr(info, zin.read(info))
    path.write_bytes(out.getvalue())
PY
}

# Run $1 in the site's namespace, with agm serve up.
on_site() {
  unshare -rnm sh -c "
    mount --bind $W/hosts /etc/hosts && python3 -I $W/lo_up.py
    $A serve --store $W/store --listen 127.0.0.1:443 --listen-http 127.0.0.1:80 --wishlist >$W/serve.log 2>&1 &
    server=\$!
    sleep 1
    $1
    status=\$?
    kill \$server; wait \$server
    exit \$status"
}

pip_install() {
  echo "env -i HOME=$W/home PATH=/usr/bin:/bin PIP_CERT=$W/store/ca/ca.pem PIP_CONFIG_FILE=/dev/null PIP_NO_CACHE_DIR=1 PIP_DISABLE_PIP_VERSION_CHECK=1 $PY -m pip install --target $W/client/\$\$ $*"
}

mkdir -p "$W/online" "$W/keys" "$W/home" "$W/proj"
cd "$W"
step "online: key and seed"
$A keygen --user-id "Lab signer <lab@example.invalid>" --secret keys/signer.key --certificate keys/signer.pgp
cat > online/agm.toml <<'TOML'
[repository.pypi]
kind = "pypi"
targets = [{ python = ["3.13"], platform = ["manylinux_2_41_x86_64"] }]
pins = ["six"]
TOML
$A sync --online online $CA_ARG
$A plan --online online
$A export --online online --seed --to out1
$A sign --key keys/signer.key --at "$(now)" out1
scanner out1 six-1.17.0-py2.py3-none-any.whl in1

step "site: init, trust, import the scanned seed"
$A init --site lab --store store
$A trust add --store store --label signer --at "$(now)" keys/signer.pgp
$A import --store store in1/*
$A status --store store
$A holes --store store pypi

step "mode 1, online: the configuration gains packaging, #2"
sed -i 's/pins = \["six"\]/pins = ["six", "packaging"]/' online/agm.toml
$A sync --online online $CA_ARG
$A plan --online online

step "mode 1, site: the state line, typed on paper"
$A status --store store | sed -n 's/^ *state line: //p' | tr 'A-Z' 'a-z' > lines.txt
cat lines.txt
$A status --store store --review lines.txt

step "mode 1, online: the catch-up"
$A export --online online --catch-up lines.txt --to out2
$A sign --key keys/signer.key --at "$(now)" out2
$A import --store store out2/*

step "mode 1, client: pip install packaging; certifi is a miss"
on_site "$(pip_install packaging) && ! $(pip_install certifi) >/dev/null 2>&1"
cat store/logs/wishlist.log

step "mode 2, site: a report with the wish, a scan and the retry"
printf 'idna==3.10\n' > proj/requirements.txt
$A status --store store --report report.json pypi --repairs retry --scan proj
$A status --store store --review report.json

step "mode 2, online: agm answer"
$A answer report.json --to out3 --online online $CA_ARG
$A sign --key keys/signer.key --at "$(now)" out3
$A import --store store out3/*
$A status --store store
$A holes --store store pypi

step "mode 2, client: six, idna 3.10 and certifi install"
on_site "$(pip_install six idna==3.10 certifi)"
grep -l 'certifi\|idna' online/agm.toml || echo "agm.toml unchanged: no certifi, no idna"
ls online
step "round done"
