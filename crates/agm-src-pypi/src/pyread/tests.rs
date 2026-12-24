//! The study's patterns (`docs/refs/pypi.md` §2), each in the form a
//! project of the study writes it.

use std::collections::{BTreeMap, BTreeSet};

use super::*;

struct Files {
    texts: BTreeMap<String, String>,
    listed: BTreeSet<String>,
}

impl Files {
    fn new(files: &[(&str, &str)]) -> Files {
        Files {
            texts: files
                .iter()
                .map(|(path, text)| ((*path).to_string(), (*text).to_string()))
                .collect(),
            listed: files.iter().map(|(path, _)| (*path).to_string()).collect(),
        }
    }

    fn tree(&self) -> Tree<'_> {
        Tree {
            texts: &self.texts,
            listed: &self.listed,
        }
    }
}

fn setup(files: &[(&str, &str)]) -> (SetupPy, Reading) {
    let files = Files::new(files);
    let mut reading = Reading::default();
    let read = read_setup_py(files.tree(), &mut reading).unwrap();
    (read, reading)
}

#[allow(clippy::unnecessary_wraps, reason = "the fields compared are options")]
fn strings(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|item| (*item).to_string()).collect())
}

#[test]
fn a_list_built_in_steps_under_a_condition() {
    // uvloop, asyncpg.
    let (read, reading) = setup(&[(
        "setup.py",
        "import os\nfrom setuptools import setup\nCYTHON_DEPENDENCY = 'Cython~=3.1'\n\
         setup_requires = []\nif not os.path.exists('uvloop/loop.c'):\n    setup_requires.append(CYTHON_DEPENDENCY)\n\
         setup(name='x', setup_requires=setup_requires, install_requires=['a>=1'])\n",
    )]);
    assert_eq!(read.setup_requires, strings(&["Cython~=3.1"]));
    assert_eq!(read.install_requires, strings(&["a>=1"]));
    assert_eq!(read.extras_require, None);
    assert!(reading.notes.is_empty(), "{:?}", reading.notes);
}

#[test]
fn sums_dicts_and_comprehensions() {
    // lz4, funasr.
    let (read, reading) = setup(&[(
        "setup.py",
        "import sys\nfrom setuptools import setup\n\
         pytest_runner = ['pytest-runner'] if {'pytest', 'test'}.intersection(sys.argv) else []\n\
         requirements = {'install': ['numpy>=1.20', 'scipy'], 'setup': ['setuptools_scm'] + [], 'test': ['pytest']}\n\
         requirements['all'] = requirements['install'] + ['torch']\n\
         requirements['setup'].append('pkgconfig')\n\
         setup(setup_requires=requirements['setup'] + pytest_runner,\n\
               install_requires=requirements['install'],\n\
               extras_require={k: v for k, v in requirements.items() if k not in ['install', 'setup']})\n",
    )]);
    assert_eq!(
        read.setup_requires,
        strings(&["setuptools_scm", "pkgconfig", "pytest-runner"])
    );
    assert_eq!(read.install_requires, strings(&["numpy>=1.20", "scipy"]));
    let extras = read.extras_require.unwrap();
    let names: Vec<&str> = extras.iter().map(|(name, _)| name.as_str()).collect();
    // The filter is a test, not read: every key is an extra.
    assert!(
        names.contains(&"test") && names.contains(&"all"),
        "{names:?}"
    );
    let all = &extras.iter().find(|(name, _)| name == "all").unwrap().1;
    assert_eq!(all, &["numpy>=1.20", "scipy", "torch"]);
    assert!(reading.notes.is_empty(), "{:?}", reading.notes);
}

#[test]
fn functions_keywords_and_format() {
    // awxkit, optree, numba, ruamel-yaml, os.getenv's default.
    let (read, reading) = setup(&[(
        "setup.py",
        "import os, sys\nfrom setuptools import setup\n\
         def setup_requires():\n    if 'x' in sys.argv:\n        return []\n    else:\n        return ['setuptools_scm>=1.2']\n\
         extra_setup_args = {}\n\
         extra_setup_args.update(dict(setup_requires=setup_requires()))\n\
         min_numpy_build_version = '2.0.0rc1'\nmax_numpy_run_version = '2.6'\n\
         build_requires = ['numpy >={},<{}'.format(min_numpy_build_version, max_numpy_run_version)]\n\
         TORCH = os.getenv('TORCH_SPEC') or 'torch>=2.0'\n\
         def main():\n    kw = dict(name='x', install_requires=build_requires + [f'pybind11>={min_numpy_build_version[:1]}2.12', TORCH])\n\
         \x20   kw.setdefault('setup_requires', []).append('ruamel.yaml.clib>=0.2.7 ; platform_python_implementation==\"CPython\"')\n\
         \x20   setup(**kw, **extra_setup_args)\n\
         main()\n",
    )]);
    assert_eq!(
        read.setup_requires,
        strings(&[
            "ruamel.yaml.clib>=0.2.7 ; platform_python_implementation==\"CPython\"",
            "setuptools_scm>=1.2"
        ])
    );
    // A slice of a string is not read: its f-string is noted.
    assert_eq!(
        read.install_requires,
        strings(&["numpy >=2.0.0rc1,<2.6", "torch>=2.0"])
    );
    assert_eq!(reading.notes, ["setup.py's install_requires: a slice"]);
}

#[test]
fn requirement_files_and_modules_beside_it() {
    // pyhcl, grpcio-health-checking, a `-r`, `here` and pathlib.
    let (read, reading) = setup(&[
        (
            "setup.py",
            "import os\nfrom pathlib import Path\nfrom setuptools import setup\nimport grpc_version\n\
             here = os.path.abspath(os.path.dirname(__file__))\n\
             def read(name):\n    with open(os.path.join(here, name)) as f:\n        return [l.strip() for l in f.readlines() if l.strip() and not l.startswith('#')]\n\
             try:\n    import grpc_tools\n    SETUP_REQUIRES = ('grpcio-tools=={version}'.format(version=grpc_version.VERSION),)\n\
             except ImportError:\n    SETUP_REQUIRES = ()\n\
             setup(setup_requires=SETUP_REQUIRES, install_requires=read('requirements.txt'),\n\
             \x20     extras_require={'docs:python_version>=\"3.9\"': (Path(here) / 'docs' / 'requirements.txt').read_text().splitlines(),\n\
             \x20                     ':sys_platform == \"win32\"': ['colorama']})\n",
        ),
        ("grpc_version.py", "# generated\nVERSION = '1.84.5'\n"),
        (
            "requirements.txt",
            "# runtime\nply>=3.4,<4  # parser\n-r more.txt\n--index-url https://example.org\n",
        ),
        ("more.txt", "six\n"),
        (
            "docs/requirements.txt",
            "sphinx; python_version < \"3.14\"\n",
        ),
    ]);
    assert_eq!(read.setup_requires, strings(&["grpcio-tools==1.84.5"]));
    assert_eq!(
        read.install_requires,
        strings(&["ply>=3.4,<4", "six", "colorama; sys_platform == \"win32\""])
    );
    assert_eq!(
        read.extras_require,
        Some(vec![(
            "docs".to_string(),
            vec!["sphinx; (python_version < \"3.14\") and (python_version>=\"3.9\")".to_string()]
        )])
    );
    assert!(reading.notes.is_empty(), "{:?}", reading.notes);
}

#[test]
fn comments_unknowns_and_files_not_kept() {
    // crontab: only a comment names setup_requires.
    let (read, _) = setup(&[(
        "setup.py",
        "from setuptools import setup\nsetup(name='crontab')  # setup_requires=['wheel']\n",
    )]);
    assert_eq!(
        read,
        SetupPy {
            calls: 1,
            ..SetupPy::default()
        }
    );
    // A call not known is noted; what is known is kept.
    let (read, reading) = setup(&[(
        "setup.py",
        "import subprocess\nfrom setuptools import setup\nsetup(install_requires=['a'] + subprocess.check_output(['x']).split())\n",
    )]);
    assert_eq!(read.install_requires, strings(&["a"]));
    assert_eq!(
        reading.notes,
        ["setup.py's install_requires: a call of `subprocess.check_output`"]
    );
    // A file listed but not kept is asked for.
    let files = Files {
        texts: [("setup.py".to_string(), "from setuptools import setup\nimport _version, _unused\nsetup(install_requires=open('requirements.txt').read().splitlines() + _version.EXTRA)\n".to_string())].into(),
        listed: ["setup.py", "requirements.txt", "_version.py", "_unused.py"].into_iter().map(str::to_string).collect(),
    };
    let mut reading = Reading::default();
    read_setup_py(files.tree(), &mut reading).unwrap();
    assert_eq!(
        reading.wants,
        ["_version.py", "requirements.txt"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    // No setup() call.
    let (_, reading) = setup(&[("setup.py", "print 'python 2'\n")]);
    assert_eq!(reading.notes.len(), 1);
    assert!(
        reading.notes[0].starts_with("setup.py: no `setup()` call is read ("),
        "{:?}",
        reading.notes
    );
}

#[test]
fn a_use_sees_the_bindings_that_reach_it() {
    // jsonpatch: `f` bound three times, each read where it stands.
    let (read, reading) = setup(&[
        (
            "setup.py",
            "from setuptools import setup\n\
             with open('jsonpatch.py') as f:\n    src = f.read()\n\
             with open('requirements.txt') as f:\n    REQUIREMENTS = [line.strip() for line in f if line.strip()]\n\
             with open('README.md') as f:\n    LONG_DESCRIPTION = f.read()\n\
             setup(install_requires=REQUIREMENTS)\n",
        ),
        ("jsonpatch.py", "pass\nTrue\n"),
        ("requirements.txt", "jsonpointer>=1.9\n"),
        ("README.md", "readme\n"),
    ]);
    assert_eq!(read.install_requires, strings(&["jsonpointer>=1.9"]));
    assert!(reading.notes.is_empty(), "{:?}", reading.notes);
    // A binding in a branch or a `try` reaches with the ones before it;
    // one after the use does not, unless none comes before.
    let (read, _) = setup(&[(
        "setup.py",
        "from setuptools import setup\nreqs = ['a']\nif x:\n    reqs = ['b']\ntry:\n    import y\n    reqs = ['c']\nexcept ImportError:\n    pass\n\
         setup(install_requires=reqs, setup_requires=later)\nreqs = ['d']\nlater = ['e']\n",
    )]);
    assert_eq!(read.install_requires, strings(&["c", "b", "a"]));
    assert_eq!(read.setup_requires, strings(&["e"]));
}

#[test]
fn deep_nesting_is_refused_before_parsing() {
    let deep = format!("x = {}1{}\n", "(".repeat(5000), ")".repeat(5000));
    assert!(guard(&deep).unwrap_err().contains("brackets"));
    let chain = format!("x = {}1\n", "-".repeat(5000));
    assert!(guard(&chain).unwrap_err().contains("operators"));
    let fstrings = (0..300).fold("1".to_string(), |inner, i| {
        let quote = if i % 2 == 0 { '"' } else { '\'' };
        format!("f{quote}{{{inner}}}{quote}")
    });
    assert!(guard(&format!("x = {fstrings}\n")).is_err());
    let (_, reading) = setup(&[("setup.py", &deep)]);
    assert_eq!(
        reading.notes,
        ["setup.py: nests deeper than 200 brackets, not read"]
    );
    // A long flat list is fine.
    let flat = format!("x = [{}]\n", "'a', None, -1, ".repeat(3000));
    assert!(guard(&flat).is_err(), "3,000 minus signs");
    let flat = format!("x = [{}]\n", "'a', None, ".repeat(30_000));
    assert!(guard(&flat).is_ok());
}

fn hook_of(files: &[(&str, &str)], roots: &[&str], backend: &str) -> (Option<Hook>, Reading) {
    let files = Files::new(files);
    let mut reading = Reading::default();
    let roots: Vec<String> = roots.iter().map(|root| (*root).to_string()).collect();
    let hook = read_hook(files.tree(), &roots, backend, &mut reading);
    (hook, reading)
}

#[test]
fn in_tree_backends() {
    // h5py: setuptools' hook, extended under a test.
    let (hook, reading) = hook_of(
        &[(
            "_custom_build/backend.py",
            "import os\nfrom setuptools import build_meta as _orig\nfrom setuptools.build_meta import *\n\
             def get_requires_for_build_wheel(config_settings=None):\n    requires = _orig.get_requires_for_build_wheel(config_settings)\n\
             \x20   if os.getenv('HDF5_MPI') == 'ON':\n        requires.extend(['mpi4py ==4.0.1'])\n    return requires\n",
        )],
        &["_custom_build"],
        "backend",
    );
    assert_eq!(
        hook,
        Some(Hook {
            requires: vec!["mpi4py ==4.0.1".to_string()],
            backends: vec!["setuptools.build_meta".to_string()],
        })
    );
    assert!(reading.notes.is_empty(), "{:?}", reading.notes);
    // yarl: a package re-exporting a sibling's hook, which adds to
    // setuptools'.
    let (hook, reading) = hook_of(
        &[
            ("packaging/pep517_backend/__init__.py", ""),
            (
                "packaging/pep517_backend/hooks.py",
                "from setuptools.build_meta import *\nfrom ._backend import (\n    build_wheel,\n    get_requires_for_build_wheel,\n)\n",
            ),
            (
                "packaging/pep517_backend/_backend.py",
                "from setuptools.build_meta import get_requires_for_build_wheel as _setuptools_get_requires_for_build_wheel\n\
                 def get_requires_for_build_wheel(config_settings=None):\n    is_pure = _make_pure_python(config_settings)\n\
                 \x20   c_ext_build_deps = [] if is_pure else ['Cython >= 3.1.2']\n\
                 \x20   return _setuptools_get_requires_for_build_wheel(config_settings=config_settings) + c_ext_build_deps\n",
            ),
        ],
        &["packaging"],
        "pep517_backend.hooks",
    );
    assert_eq!(
        hook,
        Some(Hook {
            requires: vec!["Cython >= 3.1.2".to_string()],
            backends: vec!["setuptools.build_meta".to_string()],
        })
    );
    assert!(reading.notes.is_empty(), "{:?}", reading.notes);
    // whenever: a function of the module; dbt: an empty list.
    let (hook, _) = hook_of(
        &[(
            "_custom_pybuild/backend.py",
            "import os, platform\ndef _build_deps():\n    if os.getenv('X') or platform.python_implementation() in ('PyPy',):\n        return []\n    return ['setuptools-rust']\n\
             def get_requires_for_build_wheel(config_settings=None):\n    _apply(config_settings)\n    return _build_deps()\n",
        )],
        &["_custom_pybuild"],
        "backend",
    );
    assert_eq!(hook.unwrap().requires, ["setuptools-rust"]);
    // pyyaml: hooks set by `setattr`, not read.
    let (hook, reading) = hook_of(
        &[(
            "packaging/_pyyaml_pep517.py",
            "def _bridge():\n    pass\n_bridge()\n",
        )],
        &["packaging"],
        "_pyyaml_pep517",
    );
    assert_eq!(hook, None);
    assert_eq!(
        reading.notes,
        [
            "in-tree backend _pyyaml_pep517: it defines no `get_requires_for_build_wheel` that is read"
        ]
    );
    // A module not in the sdist.
    let (hook, reading) = hook_of(&[("pyproject.toml", "")], &["."], "_dbt_sa_build");
    assert_eq!(hook, None);
    assert_eq!(
        reading.notes,
        ["in-tree backend _dbt_sa_build: its module is not in the sdist"]
    );
}

/// R89: a reading that panics, as a bug of the parser on one sdist's file
/// would, is a note and reads nothing, and the caller goes on; a reading
/// that ends keeps its notes and wants.
#[test]
fn a_reading_that_panics_is_a_note() {
    let mut reading = Reading::default();
    let read: SetupPy = super::guarded("setup.py", &mut reading, |reading| {
        reading.notes.push("partial".to_string());
        panic!("a parser bug");
    });
    assert_eq!(read, SetupPy::default());
    assert_eq!(
        reading.notes,
        ["setup.py: its reading failed (a panic), not read"]
    );
    let read: Option<Hook> = super::guarded("backend", &mut reading, |reading| {
        reading.wants.insert("backend.py".to_string());
        Some(Hook::default())
    });
    assert_eq!(read, Some(Hook::default()));
    assert!(reading.wants.contains("backend.py"));
}
