//! What an sdist declares, read and never run (H15, decision 62, DESIGN
//! §7.3, `docs/refs/pypi.md` §2): its dependencies when it states them
//! statically, and what a build of it installs first.
//!
//! [`sdist_files`] streams a `.tar.gz`, `.tgz` or `.tar` and keeps four
//! files of its top directory; [`read_sdist`] reads them:
//!
//! - **Dependencies:** `PKG-INFO` of metadata 2.2 or later whose
//!   `Requires-Dist` and `Provides-Extra` are not `Dynamic` (PEP 643);
//!   else `pyproject.toml`'s `[project]` when its `dependencies` and
//!   `optional-dependencies` are not dynamic (PEP 621); else, for
//!   setuptools, `setup.cfg`'s `install_requires` and
//!   `[options.extras_require]` when `setup.py` names neither (none when
//!   there is no `setup.cfg`); else a note, `setup.py` being H19's.
//! - **Build requirements:** `[build-system].requires`, or
//!   `setuptools>=40.8.0` without it (pip's and uv's default), and what
//!   the backend's `get_requires_for_build_wheel` adds, by the table the
//!   study read in each backend's source; an unknown or in-tree backend is
//!   a note.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use crate::Error;
use crate::metadata::{CoreMetadata, parse_core_metadata};

/// The largest of the four files read.
const MAX_MEMBER: u64 = 4 * 1024 * 1024;
/// The most bytes an archive may unpack to.
const MAX_UNPACKED: u64 = 4 * 1024 * 1024 * 1024;
/// The most entries an archive may have.
const MAX_ENTRIES: usize = 500_000;

/// pip's and uv's build requirement without `[build-system]` (PEP 518).
pub const DEFAULT_BUILD_REQUIRES: &str = "setuptools>=40.8.0";
/// The backend without `build-backend` (PEP 517).
const LEGACY_BACKEND: &str = "setuptools.build_meta:__legacy__";

/// The files of an sdist's top directory this reading uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SdistFiles {
    /// `PKG-INFO`.
    pub pkg_info: Option<String>,
    /// `pyproject.toml`.
    pub pyproject: Option<String>,
    /// `setup.cfg`.
    pub setup_cfg: Option<String>,
    /// `setup.py`.
    pub setup_py: Option<String>,
}

/// What an sdist declares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SdistRead {
    /// Its dependencies, as core metadata, when they are static.
    pub metadata: Option<CoreMetadata>,
    /// What a build of it installs first, as requirements.
    pub build: Vec<String>,
    /// What could not be read, one line each.
    pub notes: Vec<String>,
}

/// Whether an sdist of this name can be read: a `.tar.gz`, `.tgz` or
/// `.tar`. A `.zip`, `.tar.bz2` or `.tar.xz` is reported instead.
#[must_use]
pub fn is_readable_sdist(filename: &str) -> bool {
    tar_stem(filename).is_some()
}

/// A tar sdist's name without its extension, and whether it is gzip.
fn tar_stem(filename: &str) -> Option<(&str, bool)> {
    [(".tar.gz", true), (".tgz", true), (".tar", false)]
        .into_iter()
        .find_map(|(suffix, gzip)| {
            let at = filename.len().checked_sub(suffix.len())?;
            let tail = filename.get(at..)?;
            tail.eq_ignore_ascii_case(suffix)
                .then(|| (&filename[..at], gzip))
        })
}

/// Stream an sdist and keep the files [`read_sdist`] reads, from its top
/// directory: the one its name gives, or else its only one.
///
/// # Errors
/// [`Error::Archive`] for an archive that is not one, unpacks beyond 4
/// GiB or 500,000 entries, has one of those files over 4 MiB or not UTF-8,
/// or several top directories and none its name's.
pub fn sdist_files(filename: &str, reader: impl Read) -> Result<SdistFiles, Error> {
    let Some((stem, gzip)) = tar_stem(filename) else {
        return Err(Error::archive(format!("{filename}: not a tar sdist")));
    };
    let bounded = reader.take(MAX_UNPACKED + 1);
    let found = if gzip {
        members(tar::Archive::new(flate2::read::GzDecoder::new(bounded)))?
    } else {
        members(tar::Archive::new(bounded))?
    };
    let top = if found.contains_key(stem) {
        stem.to_string()
    } else {
        let mut tops = found.keys();
        match (tops.next(), tops.next()) {
            (Some(only), None) => only.clone(),
            (None, _) => return Ok(SdistFiles::default()),
            _ => {
                return Err(Error::archive(format!(
                    "{filename}: several top directories, none `{stem}`"
                )));
            }
        }
    };
    let mut files = found.get(&top).cloned().unwrap_or_default();
    Ok(SdistFiles {
        pkg_info: files.remove("PKG-INFO"),
        pyproject: files.remove("pyproject.toml"),
        setup_cfg: files.remove("setup.cfg"),
        setup_py: files.remove("setup.py"),
    })
}

/// The files read, by top directory and name.
fn members<R: Read>(
    mut archive: tar::Archive<R>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, Error> {
    let broken = |error: std::io::Error| Error::archive(format!("not a tar archive: {error}"));
    let mut found: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut unpacked: u64 = 0;
    for (count, entry) in archive.entries().map_err(broken)?.enumerate() {
        if count >= MAX_ENTRIES {
            return Err(Error::archive(format!("more than {MAX_ENTRIES} entries")));
        }
        let entry = entry.map_err(broken)?;
        unpacked = unpacked.saturating_add(entry.size());
        if unpacked > MAX_UNPACKED {
            return Err(Error::archive("unpacks to more than 4 GiB".to_string()));
        }
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path().map_err(broken)?.into_owned();
        let parts: Vec<&str> = path
            .components()
            .filter_map(|part| match part {
                std::path::Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        let [top, name] = parts.as_slice() else {
            continue;
        };
        if !["PKG-INFO", "pyproject.toml", "setup.cfg", "setup.py"].contains(name) {
            continue;
        }
        if entry.size() > MAX_MEMBER {
            return Err(Error::archive(format!("{top}/{name}: over 4 MiB")));
        }
        let (top, name) = ((*top).to_string(), (*name).to_string());
        let mut bytes = Vec::new();
        entry
            .take(MAX_MEMBER)
            .read_to_end(&mut bytes)
            .map_err(broken)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::archive(format!("{top}/{name}: not UTF-8")))?;
        found.entry(top).or_default().insert(name, text);
    }
    Ok(found)
}

/// What an sdist declares: its dependencies when static, its build
/// requirements, and notes for what is not read.
#[must_use]
pub fn read_sdist(files: &SdistFiles) -> SdistRead {
    let mut read = SdistRead::default();
    let pyproject = match files.pyproject.as_deref().map(str::parse::<toml::Table>) {
        None => toml::Table::new(),
        Some(Ok(table)) => table,
        Some(Err(error)) => {
            read.notes.push(format!(
                "pyproject.toml is not TOML: {}",
                first_line(&error.to_string())
            ));
            toml::Table::new()
        }
    };
    let setup_cfg = match files.setup_cfg.as_deref().map(parse_ini) {
        None => Ini::new(),
        Some(Ok(ini)) => ini,
        Some(Err(error)) => {
            read.notes.push(format!("setup.cfg: {error}"));
            Ini::new()
        }
    };
    let build_system = pyproject
        .get("build-system")
        .and_then(toml::Value::as_table);
    let backend = match build_system {
        Some(table) => table
            .get("build-backend")
            .and_then(toml::Value::as_str)
            .unwrap_or(LEGACY_BACKEND),
        None => LEGACY_BACKEND,
    };
    let sources = Sources {
        files,
        pyproject: &pyproject,
        setup_cfg: &setup_cfg,
        backend,
    };
    read.metadata = sources.metadata(&mut read.notes);
    read.build = sources.build(build_system, &mut read.notes);
    read
}

/// The first line of a message.
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// The parsed files of one sdist.
struct Sources<'a> {
    files: &'a SdistFiles,
    pyproject: &'a toml::Table,
    setup_cfg: &'a Ini,
    backend: &'a str,
}

impl Sources<'_> {
    /// The backend's module, without its object.
    fn module(&self) -> &str {
        self.backend
            .split_once(':')
            .map_or(self.backend, |(module, _)| module)
            .trim()
    }

    /// Whether the backend is setuptools'.
    fn is_setuptools(&self) -> bool {
        self.module() == "setuptools.build_meta"
    }

    /// `[project]`, when there is one.
    fn project(&self) -> Option<&toml::Table> {
        self.pyproject
            .get("project")
            .and_then(toml::Value::as_table)
    }

    /// The fields `[project].dynamic` names.
    fn dynamic(&self) -> BTreeSet<String> {
        strings(self.project().and_then(|project| project.get("dynamic")))
            .into_iter()
            .collect()
    }

    /// Whether `setup.py` names a word, outside its comments.
    fn setup_py_names(&self, word: &str) -> bool {
        self.files.setup_py.as_deref().is_some_and(|text| {
            text.lines()
                .map(|line| line.split_once('#').map_or(line, |(code, _)| code))
                .any(|code| code.contains(word))
        })
    }

    /// The dependencies, by the first source that states them.
    fn metadata(&self, notes: &mut Vec<String>) -> Option<CoreMetadata> {
        let pkg_info = self
            .files
            .pkg_info
            .as_deref()
            .and_then(|text| parse_core_metadata(text).ok());
        if let Some(metadata) = &pkg_info
            && at_least_2_2(&metadata.metadata_version)
            && !metadata.dynamic.iter().any(|field| {
                let field = field.to_ascii_lowercase();
                field == "requires-dist" || field == "provides-extra"
            })
        {
            return Some(metadata.clone());
        }
        let mut base = pkg_info.unwrap_or_else(|| CoreMetadata {
            metadata_version: String::new(),
            name: String::new(),
            version: String::new(),
            requires_python: None,
            requires_dist: Vec::new(),
            provides_extra: Vec::new(),
            dynamic: Vec::new(),
        });
        base.dynamic.clear();
        let dynamic = self.dynamic();
        if let Some(project) = self.project()
            && !dynamic.contains("dependencies")
            && !dynamic.contains("optional-dependencies")
        {
            base.requires_dist = strings(project.get("dependencies"));
            base.provides_extra.clear();
            if let Some(optional) = project
                .get("optional-dependencies")
                .and_then(toml::Value::as_table)
            {
                for (extra, dependencies) in optional {
                    base.provides_extra.push(extra.clone());
                    for dependency in strings(Some(dependencies)) {
                        base.requires_dist.push(with_extra(&dependency, extra));
                    }
                }
            }
            return Some(base);
        }
        if self.is_setuptools()
            && !self.setup_py_names("install_requires")
            && !self.setup_py_names("extras_require")
            && !dynamic.contains("dependencies")
            && !dynamic.contains("optional-dependencies")
        {
            match self.setup_cfg_dependencies() {
                Ok((requires_dist, provides_extra)) => {
                    base.requires_dist = requires_dist;
                    base.provides_extra = provides_extra;
                    return Some(base);
                }
                Err(note) => notes.push(note),
            }
        }
        notes.push(format!(
            "its dependencies are not stated statically (backend {})",
            self.backend
        ));
        None
    }

    /// `install_requires` and `[options.extras_require]` of `setup.cfg`.
    fn setup_cfg_dependencies(&self) -> Result<(Vec<String>, Vec<String>), String> {
        let mut requires_dist = match self.setup_cfg.get("options", "install_requires") {
            Some(value) => list_semi("install_requires", value)?,
            None => Vec::new(),
        };
        let mut provides_extra = Vec::new();
        if let Some(extras) = self.setup_cfg.sections.get("options.extras_require") {
            for (extra, value) in extras {
                provides_extra.push(extra.clone());
                for dependency in list_semi(extra, value)? {
                    requires_dist.push(with_extra(&dependency, extra));
                }
            }
        }
        Ok((requires_dist, provides_extra))
    }

    /// `[build-system].requires` and what the backend adds.
    fn build(&self, build_system: Option<&toml::Table>, notes: &mut Vec<String>) -> Vec<String> {
        let mut build = match build_system {
            None => vec![DEFAULT_BUILD_REQUIRES.to_string()],
            Some(table) => {
                if table.get("requires").is_none() {
                    notes.push("[build-system] has no `requires`".to_string());
                }
                strings(table.get("requires"))
            }
        };
        if let Some(paths) = build_system.and_then(|table| table.get("backend-path")) {
            notes.push(format!(
                "in-tree backend {} at {}: what it adds is not read (H19)",
                self.backend,
                strings(Some(paths)).join(", ")
            ));
            return build;
        }
        self.backend_additions(&mut build, notes);
        build
    }

    /// What the backend's `get_requires_for_build_wheel` adds
    /// (`docs/refs/pypi.md` §2).
    fn backend_additions(&self, build: &mut Vec<String>, notes: &mut Vec<String>) {
        let tool = |path: &[&str]| {
            lookup(self.pyproject, &["tool"]).and_then(|tool| lookup_in(tool, path))
        };
        match self.module() {
            "setuptools.build_meta" | "pbr.build" => {
                if let Some(value) = self.setup_cfg.get("options", "setup_requires") {
                    match list_semi("setup_requires", value) {
                        Ok(more) => build.extend(more),
                        Err(note) => notes.push(note),
                    }
                }
                if self.setup_py_names("setup_requires") {
                    notes.push("setup.py's setup_requires is not read (H19)".to_string());
                }
            }
            "hatchling.build" => self.hatch_additions(build),
            "flit_core.buildapi" | "flit.buildapi" => {
                let dynamic = self.dynamic();
                if dynamic.contains("version") || dynamic.contains("description") {
                    build.extend(strings(
                        self.project()
                            .and_then(|project| project.get("dependencies")),
                    ));
                }
            }
            "maturin" => {
                build.push("puccinialin".to_string());
                if tool(&["maturin", "bindings"]).and_then(toml::Value::as_str) == Some("cffi") {
                    build.push("cffi".to_string());
                }
            }
            "mesonpy" => {
                build.push("ninja".to_string());
                build.push("patchelf; sys_platform == \"linux\"".to_string());
            }
            "scikit_build_core.build" | "py_build_cmake.build" => {
                build.push("cmake".to_string());
                build.push("ninja".to_string());
            }
            "pdm.backend" => {
                if tool(&["pdm", "build", "run-setuptools"]).and_then(toml::Value::as_bool)
                    == Some(true)
                {
                    build.push(DEFAULT_BUILD_REQUIRES.to_string());
                }
            }
            "poetry.core.masonry.api" | "uv_build" | "flot.buildapi" => {}
            other => notes.push(format!("build backend {other}: what it adds is not known")),
        }
    }

    /// hatchling's: the `dependencies` of the build, of its wheel target
    /// and of each hook, the project's dependencies and features a hook or
    /// the target requires, and `cmake` and `ninja` for scikit-build's
    /// hook.
    fn hatch_additions(&self, build: &mut Vec<String>) {
        let hatch = lookup(self.pyproject, &["tool", "hatch", "build"]);
        let mut tables: Vec<&toml::Table> = Vec::new();
        let mut hooks: Vec<(&String, &toml::Table)> = Vec::new();
        for path in [&[][..], &["targets", "wheel"][..]] {
            let Some(table) = hatch
                .and_then(|hatch| lookup_in(hatch, path))
                .and_then(toml::Value::as_table)
            else {
                continue;
            };
            tables.push(table);
            if let Some(found) = table.get("hooks").and_then(toml::Value::as_table) {
                hooks.extend(
                    found
                        .iter()
                        .filter_map(|(name, hook)| Some((name, hook.as_table()?))),
                );
            }
        }
        tables.extend(hooks.iter().map(|(_, hook)| *hook));
        let project = self.project();
        for table in tables {
            build.extend(strings(table.get("dependencies")));
            if table
                .get("require-runtime-dependencies")
                .and_then(toml::Value::as_bool)
                == Some(true)
            {
                build.extend(strings(
                    project.and_then(|project| project.get("dependencies")),
                ));
            }
            for feature in strings(table.get("require-runtime-features")) {
                build.extend(strings(
                    project
                        .and_then(|project| project.get("optional-dependencies"))
                        .and_then(toml::Value::as_table)
                        .and_then(|optional| optional.get(&feature)),
                ));
            }
        }
        if hooks
            .iter()
            .any(|(name, _)| name.as_str() == "scikit-build")
        {
            build.push("cmake".to_string());
            build.push("ninja".to_string());
        }
    }
}

/// Whether a `Metadata-Version` is 2.2 or later.
fn at_least_2_2(version: &str) -> bool {
    let mut parts = version.trim().split('.').map(str::parse::<u32>);
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (2, 2),
        (Some(Ok(major)), None) => major > 2,
        _ => false,
    }
}

/// A value at a path of tables.
fn lookup<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    lookup_in(table.get(*first)?, rest)
}

/// A value at a path below a value.
fn lookup_in<'a>(value: &'a toml::Value, path: &[&str]) -> Option<&'a toml::Value> {
    path.iter()
        .try_fold(value, |value, key| value.as_table()?.get(*key))
}

/// The strings of an array; nothing for another value.
fn strings(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map_or_else(Vec::new, |array| {
            array
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
}

/// A requirement of an extra: its own marker, if any, and
/// `extra == "<name>"`.
fn with_extra(requirement: &str, extra: &str) -> String {
    match requirement.split_once(';') {
        Some((requirement, marker)) if !marker.trim().is_empty() => format!(
            "{}; ({}) and extra == \"{extra}\"",
            requirement.trim(),
            marker.trim()
        ),
        _ => format!(
            "{}; extra == \"{extra}\"",
            requirement.trim_end_matches([';', ' '])
        ),
    }
}

/// setuptools' `list-semi`: one item a line, or on one line separated by
/// `;`; comments and empty items dropped. `file:` is not read.
fn list_semi(key: &str, value: &str) -> Result<Vec<String>, String> {
    if value.trim_start().starts_with("file:") {
        return Err(format!("setup.cfg's {key} names a file, which is not read"));
    }
    let items: Vec<&str> = if value.contains('\n') {
        value.lines().collect()
    } else {
        value.split(';').collect()
    };
    Ok(items
        .into_iter()
        .map(str::trim)
        .filter(|item| !item.is_empty() && !item.starts_with('#'))
        .map(str::to_string)
        .collect())
}

/// An INI file as `configparser` reads it for setuptools.
#[derive(Debug, Default)]
struct Ini {
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl Ini {
    fn new() -> Self {
        Self::default()
    }

    fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections.get(section)?.get(key).map(String::as_str)
    }
}

/// Read an INI file as Python's `configparser` does with its defaults:
/// `[section]` headers; `key = value` or `key: value`, the key lowered;
/// indented lines continue a value; lines whose first character, past
/// blanks, is `#` or `;` are comments; a repeated section or key is an
/// error (`strict`).
fn parse_ini(text: &str) -> Result<Ini, String> {
    let mut ini = Ini::new();
    let mut section: Option<String> = None;
    let mut key: Option<String> = None;
    for (number, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.is_empty() {
            if let (Some(section), Some(key)) = (&section, &key)
                && let Some(value) = ini
                    .sections
                    .get_mut(section)
                    .and_then(|keys| keys.get_mut(key))
            {
                value.push('\n');
            }
            continue;
        }
        let continues = line.starts_with([' ', '\t']);
        if continues && let (Some(section), Some(key)) = (&section, &key) {
            let value = ini
                .sections
                .get_mut(section)
                .and_then(|keys| keys.get_mut(key))
                .ok_or_else(|| format!("line {}: a continuation of nothing", number + 1))?;
            value.push('\n');
            value.push_str(trimmed);
            continue;
        }
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            if ini.sections.contains_key(name) {
                return Err(format!("line {}: section [{name}] again", number + 1));
            }
            ini.sections.insert(name.to_string(), BTreeMap::new());
            section = Some(name.to_string());
            key = None;
            continue;
        }
        let Some(current) = &section else {
            return Err(format!("line {}: a key before any section", number + 1));
        };
        let at = trimmed
            .find(['=', ':'])
            .ok_or_else(|| format!("line {}: not `key = value`", number + 1))?;
        let name = trimmed[..at].trim().to_lowercase();
        let value = trimmed[at + 1..].trim().to_string();
        let keys = ini.sections.entry(current.clone()).or_default();
        if keys.insert(name.clone(), value).is_some() {
            return Err(format!("line {}: [{current}] {name} again", number + 1));
        }
        key = Some(name);
    }
    for keys in ini.sections.values_mut() {
        for value in keys.values_mut() {
            *value = value.trim_end().to_string();
        }
    }
    Ok(ini)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `.tar.gz` of these files.
    fn tar_gz(files: &[(&str, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, text) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, text.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn files(
        pkg_info: Option<&str>,
        pyproject: Option<&str>,
        setup_cfg: Option<&str>,
        setup_py: Option<&str>,
    ) -> SdistFiles {
        SdistFiles {
            pkg_info: pkg_info.map(str::to_string),
            pyproject: pyproject.map(str::to_string),
            setup_cfg: setup_cfg.map(str::to_string),
            setup_py: setup_py.map(str::to_string),
        }
    }

    #[test]
    fn the_top_directory_files_are_kept_and_no_others() {
        let bytes = tar_gz(&[
            (
                "demo-1.0/PKG-INFO",
                "Metadata-Version: 2.4\nName: demo\nVersion: 1.0\n",
            ),
            ("demo-1.0/demo.egg-info/PKG-INFO", "nested"),
            (
                "demo-1.0/setup.py",
                "from setuptools import setup\nsetup()\n",
            ),
            ("demo-1.0/src/pyproject.toml", "nested"),
        ]);
        let found = sdist_files("demo-1.0.tar.gz", bytes.as_slice()).unwrap();
        assert!(found.pkg_info.unwrap().starts_with("Metadata-Version: 2.4"));
        assert!(found.setup_py.is_some());
        assert_eq!((found.pyproject, found.setup_cfg), (None, None));
        // An old sdist whose directory is not its name's, the only one.
        let bytes = tar_gz(&[("Demo-1.0/setup.cfg", "[metadata]\nname = demo\n")]);
        let found = sdist_files("demo-1.0.tar.gz", bytes.as_slice()).unwrap();
        assert!(found.setup_cfg.is_some());
        // A `.tgz` is gzip too.
        let found = sdist_files("Demo-1.0.TGZ", bytes.as_slice()).unwrap();
        assert!(found.setup_cfg.is_some());
        let bytes = tar_gz(&[("a/setup.cfg", "x"), ("b/setup.cfg", "y")]);
        assert!(sdist_files("demo-1.0.tar.gz", bytes.as_slice()).is_err());
        assert!(sdist_files("demo-1.0.tar.gz", &b"not gzip"[..]).is_err());
        assert!(sdist_files("demo-1.0.zip", &b""[..]).is_err());
        assert!(is_readable_sdist("Demo-1.0.TAR.GZ") && is_readable_sdist("demo-1.0.tgz"));
        assert!(!is_readable_sdist("demo-1.0.zip") && !is_readable_sdist("demo-1.0.tar.bz2"));
    }

    #[test]
    fn dependencies_come_from_the_first_static_source() {
        // PKG-INFO 2.2 and later, Requires-Dist not dynamic.
        let pkg_info = "Metadata-Version: 2.4\nName: demo\nVersion: 1.0\nRequires-Dist: idna>=3\nDynamic: license-file\n";
        let read = read_sdist(&files(
            Some(pkg_info),
            None,
            None,
            Some("setup(install_requires=x)"),
        ));
        assert_eq!(read.metadata.unwrap().requires_dist, ["idna>=3"]);
        // Dynamic there: [project] states them.
        let pkg_info = "Metadata-Version: 2.2\nName: demo\nVersion: 1.0\nDynamic: Requires-Dist\n";
        let pyproject = "[project]\nname = \"demo\"\ndependencies = [\"six\"]\n\
                         [project.optional-dependencies]\nfast = [\"ujson; os_name == 'posix'\"]\n";
        let read = read_sdist(&files(Some(pkg_info), Some(pyproject), None, None));
        let metadata = read.metadata.unwrap();
        assert_eq!(
            metadata.requires_dist,
            ["six", "ujson; (os_name == 'posix') and extra == \"fast\""]
        );
        assert_eq!(metadata.provides_extra, ["fast"]);
        // Metadata 2.1 says nothing; setup.cfg does, setup.py names neither.
        let pkg_info = "Metadata-Version: 2.1\nName: demo\nVersion: 1.0\n";
        let setup_cfg = "[metadata]\nname = demo\n\n[options]\ninstall_requires =\n    cryptography>=3.3.2\n    # a comment\n    pyasn1\n\
                         setup_requires = isort; pycodestyle\n\n[options.extras_require]\nsnappy = python-snappy\nold =\n    enum34; python_version<\"3\"\n";
        let read = read_sdist(&files(
            Some(pkg_info),
            None,
            Some(setup_cfg),
            Some("setup()"),
        ));
        let metadata = read.metadata.unwrap();
        assert_eq!(
            metadata.requires_dist,
            [
                "cryptography>=3.3.2",
                "pyasn1",
                "enum34; (python_version<\"3\") and extra == \"old\"",
                "python-snappy; extra == \"snappy\"",
            ]
        );
        assert_eq!(metadata.provides_extra, ["old", "snappy"]);
        assert_eq!(read.build, ["setuptools>=40.8.0", "isort", "pycodestyle"]);
        assert!(read.notes.is_empty(), "{:?}", read.notes);
        // No setup.cfg and a setup.py that names neither: none.
        let read = read_sdist(&files(
            Some(pkg_info),
            None,
            None,
            Some("setup(name='demo')  # install_requires"),
        ));
        assert_eq!(read.metadata.unwrap().requires_dist, Vec::<String>::new());
        // setup.py names them: not read here.
        let read = read_sdist(&files(
            Some(pkg_info),
            None,
            None,
            Some("setup(install_requires=['six'])"),
        ));
        assert_eq!(read.metadata, None);
        assert_eq!(read.notes.len(), 1, "{:?}", read.notes);
        // Another backend without static dependencies: not read.
        let pyproject =
            "[build-system]\nrequires = [\"flit_core\"]\nbuild-backend = \"flit_core.buildapi\"\n";
        assert_eq!(
            read_sdist(&files(Some(pkg_info), Some(pyproject), None, None)).metadata,
            None
        );
    }

    #[test]
    fn build_requirements_follow_the_backend_table() {
        let build = |pyproject: &str| {
            let read = read_sdist(&files(None, Some(pyproject), None, None));
            let notes: Vec<String> = read
                .notes
                .into_iter()
                .filter(|note| !note.starts_with("its dependencies"))
                .collect();
            (read.build, notes)
        };
        let system = |requires: &str, backend: &str| {
            format!("[build-system]\nrequires = [{requires}]\nbuild-backend = \"{backend}\"\n")
        };
        assert_eq!(build("").0, ["setuptools>=40.8.0"]);
        assert_eq!(
            build(&system("\"setuptools>=61\"", "setuptools.build_meta")).0,
            ["setuptools>=61"]
        );
        assert_eq!(
            build(&format!(
                "{}[tool.maturin]\nbindings = \"cffi\"\n",
                system("\"maturin>=1\"", "maturin")
            ))
            .0,
            ["maturin>=1", "puccinialin", "cffi"]
        );
        assert_eq!(
            build(&system("\"meson-python\"", "mesonpy")).0,
            [
                "meson-python",
                "ninja",
                "patchelf; sys_platform == \"linux\""
            ]
        );
        assert_eq!(
            build(&system("\"scikit-build-core\"", "scikit_build_core.build")).0,
            ["scikit-build-core", "cmake", "ninja"]
        );
        assert_eq!(
            build(&format!(
                "{}[tool.pdm.build]\nrun-setuptools = true\n",
                system("\"pdm-backend\"", "pdm.backend")
            ))
            .0,
            ["pdm-backend", "setuptools>=40.8.0"]
        );
        let flit = format!(
            "{}[project]\nname = \"demo\"\ndynamic = [\"version\", \"description\"]\ndependencies = [\"six\"]\n",
            system("\"flit_core>=3.2\"", "flit_core.buildapi")
        );
        assert_eq!(build(&flit).0, ["flit_core>=3.2", "six"]);
        let hatch = format!(
            "{}[project]\nname = \"demo\"\ndependencies = [\"six\"]\n\
             [project.optional-dependencies]\nfast = [\"ujson\"]\n\
             [tool.hatch.build.targets.wheel]\ndependencies = [\"a\"]\nrequire-runtime-features = [\"fast\"]\n\
             [tool.hatch.build.hooks.scikit-build]\ndependencies = [\"b\"]\n\
             [tool.hatch.build.targets.wheel.hooks.custom]\nrequire-runtime-dependencies = true\n",
            system("\"hatchling\"", "hatchling.build")
        );
        // The build's, its wheel target's, then each hook's.
        assert_eq!(
            build(&hatch).0,
            ["hatchling", "a", "ujson", "b", "six", "cmake", "ninja"]
        );
        for quiet in ["poetry.core.masonry.api", "uv_build", "flot.buildapi"] {
            assert_eq!(
                build(&system("\"x\"", quiet)),
                (vec!["x".to_string()], vec![])
            );
        }
        let (requires, notes) = build(&system("\"cmeel\"", "cmeel.build"));
        assert_eq!(
            (requires.as_slice(), notes.len()),
            (&["cmeel".to_string()][..], 1)
        );
        let in_tree = format!(
            "{}backend-path = [\"_build\"]\n",
            system("\"packaging>=24\"", "_dbt_sa_build")
        );
        let (requires, notes) = build(&in_tree);
        assert_eq!(requires, ["packaging>=24"]);
        assert!(
            notes[0].contains("in-tree backend _dbt_sa_build at _build"),
            "{notes:?}"
        );
        let read = read_sdist(&files(
            None,
            None,
            None,
            Some("setup(setup_requires=['cython'])"),
        ));
        assert_eq!(read.build, ["setuptools>=40.8.0"]);
        assert!(
            read.notes
                .iter()
                .any(|note| note.contains("setup_requires")),
            "{:?}",
            read.notes
        );
    }

    #[test]
    fn setup_cfg_is_read_as_configparser_reads_it() {
        let ini =
            parse_ini("; comment\n[Options]\nKey: one\n  two\n\n  three\nother = x\n").unwrap();
        assert_eq!(ini.get("Options", "key"), Some("one\ntwo\n\nthree"));
        assert_eq!(ini.get("Options", "other"), Some("x"));
        assert!(parse_ini("[a]\n[a]\n").is_err());
        assert!(parse_ini("[a]\nk = 1\nk = 2\n").is_err());
        assert!(parse_ini("k = 1\n").is_err());
        assert_eq!(list_semi("k", "a; b ;").unwrap(), ["a", "b"]);
        assert!(list_semi("k", "file: requirements.txt").is_err());
    }
}
