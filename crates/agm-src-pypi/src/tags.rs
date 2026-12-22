//! Wheel file names and their compatibility tags (the binary distribution
//! format and platform compatibility tags specifications, PEP 427, PEP
//! 425, PEP 600, PEP 656), and which a target installs (DESIGN §7.3).

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use crate::Error;
use crate::marker::Environment;
use crate::name::is_valid_name;
use crate::version::Version;

/// One compatibility tag: `py3-none-any`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tag {
    /// The Python tag: `py3`, `cp312`.
    pub python: String,
    /// The ABI tag: `none`, `abi3`, `cp312`.
    pub abi: String,
    /// The platform tag: `any`, `manylinux_2_17_x86_64`.
    pub platform: String,
}

impl fmt::Display for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}-{}", self.python, self.abi, self.platform)
    }
}

/// What a wheel's file name says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WheelName {
    /// The project's name, as in the file name.
    pub name: String,
    /// Its version.
    pub version: Version,
    /// The build tag: its leading number and the rest.
    pub build: Option<(u64, String)>,
    /// Its tags, the compressed sets expanded, sorted, each once.
    pub tags: Vec<Tag>,
}

impl FromStr for WheelName {
    type Err = Error;

    /// Parse `{name}-{version}(-{build})?-{python}-{abi}-{platform}.whl`.
    /// The name may have `.` and capitals, which older wheels have; the
    /// build tag starts with a digit; each tag part is a `.`-separated set
    /// of ASCII letters, digits and `_`, read in lowercase.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for another file name.
    fn from_str(filename: &str) -> Result<Self, Error> {
        let wrong = |what| Error::syntax("wheel file name", filename, what);
        let stem = filename
            .strip_suffix(".whl")
            .ok_or_else(|| wrong("expected a name ending with .whl"))?;
        let parts: Vec<&str> = stem.split('-').collect();
        let (name, version, build, tags) = match parts[..] {
            [name, version, python, abi, platform] => {
                (name, version, None, [python, abi, platform])
            }
            [name, version, build, python, abi, platform] => {
                (name, version, Some(build), [python, abi, platform])
            }
            _ => return Err(wrong("expected 5 or 6 parts separated by '-'")),
        };
        if !is_valid_name(name) {
            return Err(wrong("expected a project name"));
        }
        let version = version.parse().map_err(|_| wrong("expected a version"))?;
        let build = match build {
            None => None,
            Some(build) => {
                let digits = build.bytes().take_while(u8::is_ascii_digit).count();
                let number = build[..digits]
                    .parse()
                    .map_err(|_| wrong("expected a build tag starting with a digit"))?;
                Some((number, build[digits..].to_string()))
            }
        };
        let mut sets: Vec<Vec<String>> = Vec::with_capacity(3);
        for part in tags {
            let set: Vec<String> = part.split('.').map(str::to_ascii_lowercase).collect();
            let valid = |tag: &String| {
                !tag.is_empty()
                    && tag
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            };
            if !set.iter().all(valid) {
                return Err(wrong("expected tags of letters, digits and '_'"));
            }
            sets.push(set);
        }
        let mut expanded = BTreeSet::new();
        for python in &sets[0] {
            for abi in &sets[1] {
                for platform in &sets[2] {
                    expanded.insert(Tag {
                        python: python.clone(),
                        abi: abi.clone(),
                        platform: platform.clone(),
                    });
                }
            }
        }
        Ok(WheelName {
            name: name.to_string(),
            version,
            build,
            tags: expanded.into_iter().collect(),
        })
    }
}

/// A processor architecture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Arch {
    /// `x86_64`; `amd64` on Windows.
    X86_64,
    /// `aarch64`; `arm64` on macOS and Windows.
    Aarch64,
    /// `i686`; `win32` on Windows.
    I686,
    /// `armv7l`.
    Armv7l,
    /// `ppc64le`.
    Ppc64le,
    /// `s390x`.
    S390x,
    /// `riscv64`.
    Riscv64,
}

impl Arch {
    /// Its name in Linux platform tags and `platform.machine()` there.
    fn linux(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Aarch64 => "aarch64",
            Arch::I686 => "i686",
            Arch::Armv7l => "armv7l",
            Arch::Ppc64le => "ppc64le",
            Arch::S390x => "s390x",
            Arch::Riscv64 => "riscv64",
        }
    }
}

/// The C library of a Linux target, with its version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Libc {
    /// glibc `major.minor`: `manylinux` wheels (PEP 600).
    Glibc(u32, u32),
    /// musl `major.minor`: `musllinux` wheels (PEP 656).
    Musl(u32, u32),
}

/// The platform of a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Platform {
    /// Linux, with its C library.
    Linux(Arch, Libc),
    /// macOS `major.minor` or later.
    MacOs(Arch, u32, u32),
    /// Windows.
    Windows(Arch),
}

/// One target of the matrix: a `CPython` version on a platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    /// The Python version: `(3, 12)`.
    pub python: (u32, u32),
    /// Whether the interpreter is free-threaded (`cp313t`).
    pub free_threaded: bool,
    /// The platform.
    pub platform: Platform,
}

impl Target {
    /// Whether a wheel of these tags installs on the target: one of them
    /// does.
    #[must_use]
    pub fn installs(&self, wheel: &WheelName) -> bool {
        wheel.tags.iter().any(|tag| self.supports(tag))
    }

    /// Whether the target supports `tag`, as `packaging.tags.sys_tags`
    /// lists them for `CPython`: its own ABI, `abi3` of this version or an
    /// earlier 3.2 or later (not when free-threaded), or `none`, with
    /// `cpXY`, `pyXY` of this or an earlier minor version, or `pyX`, on
    /// a platform of the target or, with `none`, `any`.
    #[must_use]
    pub fn supports(&self, tag: &Tag) -> bool {
        let (major, minor) = self.python;
        let own = format!("cp{major}{minor}");
        let earlier = |prefix: &str, low: u32| {
            tag.python
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix(&major.to_string()))
                .and_then(|rest| rest.parse::<u32>().ok())
                .is_some_and(|tagged| (low..=minor).contains(&tagged))
        };
        let platform = tag.platform == "any" || self.platform_supports(&tag.platform);
        let platform_only = tag.platform != "any" && platform;
        match tag.abi.as_str() {
            "none" => {
                platform
                    && (tag.python == own || tag.python == format!("py{major}") || earlier("py", 0))
            }
            // The stable ABI, and its free-threaded form (PEP 803), from
            // 3.2 on.
            "abi3" => !self.free_threaded && platform_only && earlier("cp", 2) && major == 3,
            "abi3t" => self.free_threaded && platform_only && earlier("cp", 2) && major == 3,
            abi => {
                let suffix = match (self.free_threaded, (major, minor) <= (3, 7)) {
                    (true, _) => "t",
                    (false, true) => "m",
                    (false, false) => "",
                };
                platform_only && tag.python == own && abi == format!("{own}{suffix}")
            }
        }
    }

    /// Whether `platform`, a tag other than `any`, is one of the target,
    /// as `packaging` 26.4 lists them, but for macOS 11 and later, where
    /// it lists `x_0` alone and any `x_y` up to the target's is taken.
    fn platform_supports(&self, platform: &str) -> bool {
        match self.platform {
            Platform::Linux(arch, libc) => linux_supports(arch, libc, platform),
            Platform::MacOs(arch, major, minor) => {
                let Some((tag_major, tag_minor, format)) =
                    platform.strip_prefix("macosx_").and_then(versioned)
                else {
                    return false;
                };
                let modern = major >= 11;
                // Before 11, each release was a minor version of 10; from
                // 11 on, a release takes every 10.x from 10.4.
                let fits = if tag_major == 10 {
                    (4..=if modern { 16 } else { minor }).contains(&tag_minor)
                } else {
                    modern && tag_major >= 11 && (tag_major, tag_minor) <= (major, minor)
                };
                let formats: &[&str] = match arch {
                    Arch::X86_64 => &[
                        "x86_64",
                        "intel",
                        "fat64",
                        "fat3",
                        "universal2",
                        "universal",
                    ],
                    // arm64 came with macOS 11; universal2 may say less.
                    Arch::Aarch64 if tag_major >= 11 => &["arm64", "universal2"],
                    Arch::Aarch64 => &["universal2"],
                    _ => &[],
                };
                fits && formats.contains(&format)
            }
            Platform::Windows(arch) => match arch {
                Arch::X86_64 => platform == "win_amd64",
                Arch::I686 => platform == "win32",
                Arch::Aarch64 => platform == "win_arm64",
                _ => false,
            },
        }
    }

    /// The marker values of the target; what it leaves open, such as the
    /// patch version or the kernel's release, is unknown.
    #[must_use]
    pub fn environment(&self) -> Environment {
        let (os, platform, system, machine) = match self.platform {
            Platform::Linux(arch, _) => ("posix", "linux", "Linux", arch.linux()),
            Platform::MacOs(arch, ..) => (
                "posix",
                "darwin",
                "Darwin",
                if arch == Arch::Aarch64 {
                    "arm64"
                } else {
                    arch.linux()
                },
            ),
            Platform::Windows(arch) => (
                "nt",
                "win32",
                "Windows",
                match arch {
                    Arch::X86_64 => "AMD64",
                    Arch::Aarch64 => "ARM64",
                    Arch::I686 => "x86",
                    other => other.linux(),
                },
            ),
        };
        Environment {
            os_name: Some(os.to_string()),
            sys_platform: Some(platform.to_string()),
            platform_machine: Some(machine.to_string()),
            platform_python_implementation: Some("CPython".to_string()),
            platform_system: Some(system.to_string()),
            python_version: Some(format!("{}.{}", self.python.0, self.python.1)),
            implementation_name: Some("cpython".to_string()),
            ..Environment::default()
        }
    }
}

impl FromStr for Platform {
    type Err = Error;

    /// Parse the platform tag of a target, as a configuration names it:
    /// `manylinux_2_28_x86_64` (or `manylinux1`, `manylinux2010`,
    /// `manylinux2014` with an arch), `musllinux_1_2_aarch64`,
    /// `macosx_14_0_arm64` (`x86_64` or `arm64`), `win_amd64`, `win32`,
    /// `win_arm64`.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for another text.
    fn from_str(text: &str) -> Result<Self, Error> {
        let wrong = || {
            Error::syntax(
                "target platform",
                text,
                "expected a platform tag such as manylinux_2_28_x86_64, musllinux_1_2_x86_64, macosx_14_0_arm64 or win_amd64",
            )
        };
        let linux_arch = |name: &str| {
            [
                Arch::X86_64,
                Arch::Aarch64,
                Arch::I686,
                Arch::Armv7l,
                Arch::Ppc64le,
                Arch::S390x,
                Arch::Riscv64,
            ]
            .into_iter()
            .find(|arch| arch.linux() == name)
        };
        match text {
            "win_amd64" => return Ok(Platform::Windows(Arch::X86_64)),
            "win32" => return Ok(Platform::Windows(Arch::I686)),
            "win_arm64" => return Ok(Platform::Windows(Arch::Aarch64)),
            _ => {}
        }
        if let Some(rest) = text.strip_prefix("manylinux_") {
            let (major, minor, arch) = versioned(rest).ok_or_else(wrong)?;
            let arch = linux_arch(arch).ok_or_else(wrong)?;
            return Ok(Platform::Linux(arch, Libc::Glibc(major, minor)));
        }
        if let Some(rest) = text.strip_prefix("musllinux_") {
            let (major, minor, arch) = versioned(rest).ok_or_else(wrong)?;
            let arch = linux_arch(arch).ok_or_else(wrong)?;
            return Ok(Platform::Linux(arch, Libc::Musl(major, minor)));
        }
        if let Some(rest) = text.strip_prefix("macosx_") {
            let (major, minor, arch) = versioned(rest).ok_or_else(wrong)?;
            let arch = match arch {
                "x86_64" => Arch::X86_64,
                "arm64" => Arch::Aarch64,
                _ => return Err(wrong()),
            };
            return Ok(Platform::MacOs(arch, major, minor));
        }
        let (legacy, arch) = text.split_once('_').ok_or_else(wrong)?;
        let glibc = match legacy {
            "manylinux1" => 5,
            "manylinux2010" => 12,
            "manylinux2014" => 17,
            _ => return Err(wrong()),
        };
        let arch = linux_arch(arch).ok_or_else(wrong)?;
        Ok(Platform::Linux(arch, Libc::Glibc(2, glibc)))
    }
}

impl Target {
    /// The target of a `CPython` version, as a configuration names it
    /// (`3.12`, or `3.13t` when free-threaded), on `platform`.
    ///
    /// # Errors
    /// Returns [`Error::Syntax`] for a version that is not `3.<minor>`,
    /// with an optional `t`.
    pub fn new(python: &str, platform: Platform) -> Result<Self, Error> {
        let wrong = || Error::syntax("target Python", python, "expected 3.<minor>, or 3.<minor>t");
        let (version, free_threaded) = python
            .strip_suffix('t')
            .map_or((python, false), |version| (version, true));
        let minor = version.strip_prefix("3.").ok_or_else(wrong)?;
        if minor.is_empty() || !minor.bytes().all(|byte| byte.is_ascii_digit()) || minor.len() > 3 {
            return Err(wrong());
        }
        let minor = minor.parse().map_err(|_| wrong())?;
        Ok(Target {
            python: (3, minor),
            free_threaded,
            platform,
        })
    }
}

/// Whether a Linux target supports `platform`: `linux_<arch>`, and the
/// `manylinux` (glibc) or `musllinux` (musl) tags of its C library's
/// version or an earlier one. `manylinux` goes down to glibc 2.5 on x86
/// and 2.17 elsewhere; its names before PEP 600 mean glibc 2.5
/// (`manylinux1`), 2.12 (`manylinux2010`) and 2.17 (`manylinux2014`).
fn linux_supports(arch: Arch, libc: Libc, platform: &str) -> bool {
    let name = arch.linux();
    if platform.strip_prefix("linux_") == Some(name) {
        return true;
    }
    match libc {
        Libc::Musl(major, minor) => platform
            .strip_prefix("musllinux_")
            .and_then(versioned)
            .is_some_and(|(tag_major, tag_minor, tag_arch)| {
                tag_arch == name && tag_major == major && tag_minor <= minor
            }),
        Libc::Glibc(major, minor) => {
            let least = if matches!(arch, Arch::X86_64 | Arch::I686) {
                5
            } else {
                17
            };
            let glibc = if let Some((tag_major, tag_minor, tag_arch)) =
                platform.strip_prefix("manylinux_").and_then(versioned)
            {
                (tag_arch == name && tag_major == 2).then_some(tag_minor)
            } else {
                match platform.split_once('_') {
                    Some(("manylinux1", tag_arch)) if tag_arch == name => Some(5),
                    Some(("manylinux2010", tag_arch)) if tag_arch == name => Some(12),
                    Some(("manylinux2014", tag_arch)) if tag_arch == name => Some(17),
                    _ => None,
                }
            };
            major == 2 && glibc.is_some_and(|glibc| (least..=minor).contains(&glibc))
        }
    }
}

/// `{major}_{minor}_{rest}`, the numbers parsed.
fn versioned(text: &str) -> Option<(u32, u32, &str)> {
    let (major, rest) = text.split_once('_')?;
    let (minor, rest) = rest.split_once('_')?;
    let number = |digits: &str| {
        (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    };
    Some((number(major)?, number(minor)?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wheel(filename: &str) -> WheelName {
        filename
            .parse()
            .unwrap_or_else(|error| panic!("{filename}: {error}"))
    }

    fn tag(text: &str) -> Tag {
        let mut parts = text.split('-');
        let mut next = || parts.next().unwrap().to_string();
        Tag {
            python: next(),
            abi: next(),
            platform: next(),
        }
    }

    #[test]
    fn file_names_give_their_parts_and_tags() {
        let name = wheel("distribution-1.0-1-py27-none-any.whl");
        assert_eq!(name.name, "distribution");
        assert_eq!(name.version.to_string(), "1.0");
        assert_eq!(name.build, Some((1, String::new())));
        assert_eq!(name.tags, [tag("py27-none-any")]);
        let name = wheel("six-1.16.0-py2.py3-none-any.whl");
        assert_eq!(name.tags, [tag("py2-none-any"), tag("py3-none-any")]);
        let name =
            wheel("Foo.Bar-2.0-12abc-CP312-cp312-MANYLINUX_2_17_x86_64.manylinux2014_x86_64.whl");
        assert_eq!(name.build, Some((12, "abc".to_string())));
        assert_eq!(
            name.tags,
            [
                tag("cp312-cp312-manylinux2014_x86_64"),
                tag("cp312-cp312-manylinux_2_17_x86_64")
            ]
        );
    }

    #[test]
    fn other_file_names_are_refused() {
        for filename in [
            "six-1.16.0-py2.py3-none-any.tar.gz",
            "six-1.16.0-none-any.whl",
            "six-1.16.0-1-2-py3-none-any.whl",
            "six-1.16.0-x1-py3-none-any.whl",
            "six-1.16.0-py3..py2-none-any.whl",
            "six-one-py3-none-any.whl",
            "_six-1.0-py3-none-any.whl",
            "six-1.0-py3-none-any+x.whl",
        ] {
            assert!(filename.parse::<WheelName>().is_err(), "{filename}");
        }
    }

    /// The specification's list for `CPython` 3.3 on `linux_x86_64`, and
    /// tags that are not on it.
    #[test]
    fn the_specification_list_of_supported_tags() {
        let target = Target {
            python: (3, 3),
            free_threaded: false,
            platform: Platform::Linux(Arch::X86_64, Libc::Glibc(2, 17)),
        };
        // Its `cp33m` is its own ABI, written `cp33m` for 3.7 and earlier.
        for supported in [
            "cp33-cp33m-linux_x86_64",
            "cp33-abi3-linux_x86_64",
            "cp33-none-linux_x86_64",
            "py33-none-linux_x86_64",
            "py3-none-linux_x86_64",
            "cp33-none-any",
            "py33-none-any",
            "py3-none-any",
            "py32-none-any",
            "py31-none-any",
            "py30-none-any",
            "cp32-abi3-linux_x86_64",
            "cp33-cp33m-manylinux_2_17_x86_64",
            "cp33-cp33m-manylinux2014_x86_64",
            "cp33-cp33m-manylinux1_x86_64",
        ] {
            assert!(target.supports(&tag(supported)), "{supported}");
        }
        for unsupported in [
            "cp33-cp33-linux_x86_64",
            "cp34-none-any",
            "py34-none-any",
            "py2-none-any",
            "cp32-none-any",
            "cp32-cp32m-linux_x86_64",
            "cp34-abi3-linux_x86_64",
            "cp33-abi3-any",
            "cp33-cp33m-any",
            "cp33-cp33m-manylinux_2_18_x86_64",
            "cp33-cp33m-manylinux_2_17_aarch64",
            "cp33-cp33m-musllinux_1_1_x86_64",
            "cp33-cp33m-win_amd64",
            "pp33-pypy33_pp73-linux_x86_64",
        ] {
            assert!(!target.supports(&tag(unsupported)), "{unsupported}");
        }
    }

    #[test]
    fn targets_of_each_platform() {
        let musl = Target {
            python: (3, 13),
            free_threaded: true,
            platform: Platform::Linux(Arch::Aarch64, Libc::Musl(1, 2)),
        };
        assert!(musl.supports(&tag("cp313-cp313t-musllinux_1_1_aarch64")));
        assert!(!musl.supports(&tag("cp313-cp313-musllinux_1_1_aarch64")));
        assert!(!musl.supports(&tag("cp312-abi3-musllinux_1_1_aarch64")));
        assert!(!musl.supports(&tag("cp313-cp313t-manylinux_2_17_aarch64")));
        let mac = Target {
            python: (3, 12),
            free_threaded: false,
            platform: Platform::MacOs(Arch::Aarch64, 14, 0),
        };
        for supported in [
            "cp312-cp312-macosx_11_0_arm64",
            "cp312-cp312-macosx_14_0_arm64",
            "cp312-cp312-macosx_10_9_universal2",
            "cp38-abi3-macosx_10_9_universal2",
        ] {
            assert!(mac.supports(&tag(supported)), "{supported}");
        }
        for unsupported in [
            "cp312-cp312-macosx_15_0_arm64",
            "cp312-cp312-macosx_10_9_x86_64",
            "cp312-cp312-macosx_10_16_arm64",
        ] {
            assert!(!mac.supports(&tag(unsupported)), "{unsupported}");
        }
        let intel = Target {
            python: (3, 12),
            free_threaded: false,
            platform: Platform::MacOs(Arch::X86_64, 10, 15),
        };
        assert!(intel.supports(&tag("cp312-cp312-macosx_10_9_x86_64")));
        assert!(!intel.supports(&tag("cp312-cp312-macosx_11_0_x86_64")));
        let windows = Target {
            python: (3, 12),
            free_threaded: false,
            platform: Platform::Windows(Arch::X86_64),
        };
        assert!(windows.supports(&tag("cp312-cp312-win_amd64")));
        assert!(!windows.supports(&tag("cp312-cp312-win32")));
        assert!(windows.installs(&wheel("numpy-2.0.0-cp312-cp312-win_amd64.whl")));
        assert!(!windows.installs(&wheel(
            "numpy-2.0.0-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
        )));
    }

    #[test]
    fn a_target_gives_its_marker_values() {
        let environment = Target {
            python: (3, 12),
            free_threaded: false,
            platform: Platform::Windows(Arch::X86_64),
        }
        .environment();
        assert_eq!(environment.sys_platform.as_deref(), Some("win32"));
        assert_eq!(environment.platform_machine.as_deref(), Some("AMD64"));
        assert_eq!(environment.python_version.as_deref(), Some("3.12"));
        assert_eq!(environment.python_full_version, None);
    }

    #[test]
    fn configured_targets_parse() {
        let platform = |text: &str| text.parse::<Platform>().unwrap();
        assert_eq!(
            platform("manylinux_2_28_x86_64"),
            Platform::Linux(Arch::X86_64, Libc::Glibc(2, 28))
        );
        assert_eq!(
            platform("manylinux2014_aarch64"),
            Platform::Linux(Arch::Aarch64, Libc::Glibc(2, 17))
        );
        assert_eq!(
            platform("musllinux_1_2_x86_64"),
            Platform::Linux(Arch::X86_64, Libc::Musl(1, 2))
        );
        assert_eq!(
            platform("macosx_14_0_arm64"),
            Platform::MacOs(Arch::Aarch64, 14, 0)
        );
        assert_eq!(platform("win_amd64"), Platform::Windows(Arch::X86_64));
        assert_eq!(platform("win32"), Platform::Windows(Arch::I686));
        for text in [
            "any",
            "linux_x86_64",
            "manylinux_2_28_amd64",
            "macosx_14_0_aarch64",
            "manylinux_2_x86_64",
            "win64",
        ] {
            assert!(text.parse::<Platform>().is_err(), "{text}");
        }
        let linux = platform("manylinux_2_28_x86_64");
        let target = Target::new("3.13t", linux).unwrap();
        assert_eq!((target.python, target.free_threaded), ((3, 13), true));
        assert_eq!(Target::new("3.12", linux).unwrap().python, (3, 12));
        for text in ["3", "3.", "2.7", "3.12.1", "3.x", "3.12tt"] {
            assert!(Target::new(text, linux).is_err(), "{text}");
        }
    }
}
