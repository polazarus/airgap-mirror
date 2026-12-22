import json, sys
import packaging
from packaging import tags, _manylinux, _musllinux

out = sys.argv[1]
pythons = ["cp32", "cp36", "cp37", "cp39", "cp311", "cp312", "cp313", "py2", "py3", "py30", "py312", "py314", "pp310"]
abis = ["none", "abi3", "abi3t", "cp37", "cp37m", "cp311", "cp312", "cp312d", "cp313", "cp313t", "pypy310_pp73"]
platforms = ["any", "linux_x86_64", "linux_aarch64", "manylinux1_x86_64", "manylinux2010_x86_64", "manylinux2014_x86_64",
    "manylinux_2_4_x86_64", "manylinux_2_5_x86_64", "manylinux_2_17_x86_64", "manylinux_2_28_x86_64", "manylinux_2_29_x86_64",
    "manylinux2010_aarch64", "manylinux2014_aarch64", "manylinux_2_16_aarch64", "manylinux_2_17_aarch64", "manylinux_2_31_aarch64", "manylinux_2_32_aarch64",
    "musllinux_1_1_x86_64", "musllinux_1_1_aarch64", "musllinux_1_2_aarch64", "musllinux_1_3_aarch64",
    "macosx_10_3_x86_64", "macosx_10_9_x86_64", "macosx_10_9_intel", "macosx_10_9_fat3", "macosx_10_9_fat32", "macosx_10_9_universal",
    "macosx_10_9_universal2", "macosx_10_9_arm64", "macosx_10_15_x86_64", "macosx_10_16_x86_64", "macosx_11_0_x86_64", "macosx_11_0_arm64",
    "macosx_12_0_x86_64", "macosx_14_0_arm64", "macosx_15_0_arm64", "win_amd64", "win32", "win_arm64", "ios_13_0_arm64_iphoneos"]
_manylinux._have_compatible_abi = lambda executable, archs: True
_manylinux._get_manylinux_module = lambda: None

def linux(arch, libc, major, minor):
    if libc == "glibc":
        _manylinux._get_glibc_version = lambda: (major, minor)
        plats = list(_manylinux.platform_tags([arch]))
    else:
        _musllinux._get_musl_version = lambda executable: _musllinux._MuslVersion(major, minor)
        plats = list(_musllinux.platform_tags([arch]))
    return plats + [f"linux_{arch}"]

targets = [
    ("cp312 linux x86_64 glibc 2.28", (3, 12), "cp312", linux("x86_64", "glibc", 2, 28)),
    ("cp37 linux x86_64 glibc 2.17", (3, 7), "cp37m", linux("x86_64", "glibc", 2, 17)),
    ("cp311 linux aarch64 glibc 2.31", (3, 11), "cp311", linux("aarch64", "glibc", 2, 31)),
    ("cp313t linux aarch64 musl 1.2", (3, 13), "cp313t", linux("aarch64", "musl", 1, 2)),
    ("cp39 macos 10.15 x86_64", (3, 9), "cp39", list(tags.mac_platforms((10, 15), "x86_64"))),
    ("cp312 macos 12.0 x86_64", (3, 12), "cp312", list(tags.mac_platforms((12, 0), "x86_64"))),
    ("cp312 macos 14.0 arm64", (3, 12), "cp312", list(tags.mac_platforms((14, 0), "arm64"))),
    ("cp311 windows amd64", (3, 11), "cp311", ["win_amd64"]),
    ("cp312 windows arm64", (3, 12), "cp312", ["win_arm64"]),
    ("cp313 windows x86", (3, 13), "cp313", ["win32"]),
]
results = []
for name, version, abi, plats in targets:
    supported = {str(t) for t in tags.cpython_tags(version, [abi], plats)}
    supported |= {str(t) for t in tags.compatible_tags(version, f"cp{version[0]}{version[1]}", plats)}
    bits = "".join("1" if f"{p}-{a}-{q}" in supported else "0" for p in pythons for a in abis for q in platforms)
    results.append([name, bits])
doc = dict(packaging=packaging.__version__, pythons=pythons, abis=abis, platforms=platforms)
with open(out, "w") as f:
    f.write("{\n" + ",\n".join(f"{json.dumps(k)}: {json.dumps(v)}" for k, v in doc.items()))
    f.write(',\n"targets": [\n' + ",\n".join(json.dumps(r) for r in results) + "\n]\n}\n")
print(len(pythons) * len(abis) * len(platforms))
