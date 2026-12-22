//! Python's rules against `packaging` 26.4, the reference implementation
//! pip vendors: its answers on a corpus of versions, specifiers, markers
//! and requirements (`tests/fixtures/packaging-26.4/README.md`).

use std::collections::BTreeSet;

use agm_src_pypi::{
    Arch, Environment, Libc, Marker, Platform, Requirement, Specifiers, Tag, Target, Version,
};
use serde_json::Value;

fn cases() -> Value {
    let path = format!(
        "{}/tests/fixtures/packaging-26.4/cases.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    serde_json::from_str(&text).unwrap()
}

/// Each case of `name` as an array.
fn each<'a>(cases: &'a Value, name: &str) -> impl Iterator<Item = &'a Vec<Value>> {
    cases[name]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| case.as_array().unwrap())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// Where `agm` is stricter than `packaging` on purpose: numbers above
/// `u64::MAX`, which no index holds.
fn too_big(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_digit())
        .any(|digits| digits.parse::<u64>().is_err() && !digits.is_empty())
}

#[test]
fn versions_normalize_as_packaging_does() {
    let cases = cases();
    let mut differ = Vec::new();
    for case in each(&cases, "versions") {
        let ours = text(&case[0])
            .parse::<Version>()
            .ok()
            .map(|version| version.to_string());
        let theirs = case[1].as_str().map(str::to_string);
        if ours != theirs && !(ours.is_none() && too_big(text(&case[0]))) {
            differ.push(format!(
                "{:?}: ours {ours:?}, packaging {theirs:?}",
                case[0]
            ));
        }
    }
    assert!(differ.is_empty(), "{differ:#?}");
}

#[test]
fn versions_order_as_packaging_does() {
    let cases = cases();
    let groups: Vec<Vec<Version>> = each(&cases, "order")
        .filter(|group| !group.iter().any(|version| too_big(text(version))))
        .map(|group| {
            group
                .iter()
                .map(|version| text(version).parse().unwrap())
                .collect()
        })
        .collect();
    for (index, group) in groups.iter().enumerate() {
        assert!(group.windows(2).all(|pair| pair[0] == pair[1]), "{group:?}");
        if let Some(next) = groups.get(index + 1) {
            assert!(group[0] < next[0], "{} < {}", group[0], next[0]);
        }
    }
    assert!(groups.len() > 100);
}

#[test]
fn specifiers_hold_as_packaging_says() {
    let cases = cases();
    let mut differ = Vec::new();
    // An empty clause, which `packaging` skips and PEP 508's grammar
    // does not have; one comma may end a set.
    let stricter = |text: &str| text.starts_with(',') || text.contains(",,");
    for case in each(&cases, "specifiers") {
        let ours = text(&case[0]).parse::<Specifiers>().is_ok();
        // Where `agm` is stricter, it refuses what `packaging` takes.
        if ours != (case[1].as_bool().unwrap() && !stricter(text(&case[0]))) {
            differ.push(format!("{:?}: valid ours {ours}", case[0]));
        }
    }
    // Each set against every version of the probe, pre-releases allowed:
    // one digit each, `1` where it holds.
    let probe: Vec<Version> = cases["probe"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|version| !too_big(text(version)))
        .map(|version| text(version).parse().unwrap())
        .collect();
    for case in each(&cases, "contains") {
        if stricter(text(&case[0])) {
            continue;
        }
        let set: Specifiers = text(&case[0]).parse().unwrap();
        let ours: String = probe
            .iter()
            .map(|version| {
                if set.contains(version, Some(true)) {
                    '1'
                } else {
                    '0'
                }
            })
            .collect();
        if ours != text(&case[1]) {
            differ.push(format!(
                "{:?}: ours {ours}, packaging {}",
                case[0],
                text(&case[1])
            ));
        }
    }
    // A resolver's choice: pre-releases only when named or alone.
    for case in each(&cases, "filters") {
        if stricter(text(&case[0])) {
            continue;
        }
        let set: Specifiers = text(&case[0]).parse().unwrap();
        let ours: Vec<String> = set.filter(&probe).iter().map(ToString::to_string).collect();
        let theirs: Vec<&str> = case[1].as_array().unwrap().iter().map(text).collect();
        if ours != theirs {
            differ.push(format!(
                "{:?} filters: ours {ours:?}, packaging {theirs:?}",
                case[0]
            ));
        }
    }
    assert!(differ.is_empty(), "{} differ: {differ:#?}", differ.len());
}

/// The environment of `name`, every field known.
fn environment(cases: &Value, name: &str) -> Environment {
    let values = &cases["environments"][name];
    let field = |key: &str| Some(text(&values[key]).to_string());
    Environment {
        os_name: field("os_name"),
        sys_platform: field("sys_platform"),
        platform_machine: field("platform_machine"),
        platform_python_implementation: field("platform_python_implementation"),
        platform_release: field("platform_release"),
        platform_system: field("platform_system"),
        platform_version: field("platform_version"),
        python_version: field("python_version"),
        python_full_version: field("python_full_version"),
        implementation_name: field("implementation_name"),
        implementation_version: field("implementation_version"),
        extras: values["extra"]
            .as_array()
            .unwrap()
            .iter()
            .map(|extra| text(extra).to_string())
            .collect::<BTreeSet<_>>(),
        dependency_groups: BTreeSet::new(),
    }
}

#[test]
fn markers_evaluate_as_packaging_says() {
    let cases = cases();
    let mut differ = Vec::new();
    for case in each(&cases, "markers") {
        let marker = text(&case[0]).parse::<Marker>();
        match (&marker, &case[1]) {
            (Err(_), Value::Null) => {}
            (Ok(_), Value::Null) => differ.push(format!("{:?}: valid ours", case[0])),
            (Err(error), _) => differ.push(format!("{:?}: {error}", case[0])),
            (Ok(marker), name) => {
                if let Some(theirs) = case[2].as_bool() {
                    let ours = marker.evaluate(&environment(&cases, text(name)));
                    if ours != theirs {
                        differ.push(format!("{:?} on {name}: ours {ours}", case[0]));
                    }
                }
            }
        }
    }
    assert!(differ.is_empty(), "{} differ: {differ:#?}", differ.len());
}

#[test]
fn requirements_parse_as_packaging_says() {
    let cases = cases();
    let mut differ = Vec::new();
    // Comparisons of two strings or two fields, which the grammar allows
    // and the specification lets tools refuse: `packaging` fails on the
    // first when it evaluates it, and reads the second field's name as a
    // string.
    let stricter = ["name; 'a' == 'b'", "name; os_name == sys_platform"];
    for case in each(&cases, "requirements") {
        let ours = text(&case[0]).parse::<Requirement>().is_ok();
        if ours != (case[1].as_bool().unwrap() && !stricter.contains(&text(&case[0]))) {
            differ.push(format!("{:?}: valid ours {ours}", case[0]));
        }
    }
    assert!(differ.is_empty(), "{differ:#?}");
}

/// A target of the tag table, from its name: `cp312 linux x86_64 glibc
/// 2.28`, `cp312 macos 14.0 arm64`, `cp311 windows amd64`.
fn target(name: &str) -> Target {
    let words: Vec<&str> = name.split(' ').collect();
    let python = words[0].strip_prefix("cp3").unwrap();
    let free_threaded = python.ends_with('t');
    let minor = python.trim_end_matches('t').parse().unwrap();
    let arch = |word: &str| match word {
        "x86_64" | "amd64" => Arch::X86_64,
        "aarch64" | "arm64" => Arch::Aarch64,
        "x86" => Arch::I686,
        other => panic!("{other}"),
    };
    let numbers = |word: &str| {
        let (major, minor) = word.split_once('.').unwrap();
        (major.parse().unwrap(), minor.parse().unwrap())
    };
    let platform = match words[1] {
        "linux" => {
            let (major, minor) = numbers(words[4]);
            let libc = if words[3] == "glibc" {
                Libc::Glibc(major, minor)
            } else {
                Libc::Musl(major, minor)
            };
            Platform::Linux(arch(words[2]), libc)
        }
        "macos" => {
            let (major, minor) = numbers(words[2]);
            Platform::MacOs(arch(words[3]), major, minor)
        }
        _ => Platform::Windows(arch(words[2])),
    };
    Target {
        python: (3, minor),
        free_threaded,
        platform,
    }
}

/// For each target, every tag of a cross product of Python, ABI and
/// platform tags: supported or not, as `packaging.tags` lists them.
#[test]
fn targets_support_the_tags_packaging_lists() {
    let path = format!(
        "{}/tests/fixtures/packaging-26.4/tags.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let table: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let list = |key: &str| -> Vec<String> {
        table[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| text(item).to_string())
            .collect()
    };
    let (pythons, abis, platforms) = (list("pythons"), list("abis"), list("platforms"));
    let mut differ = Vec::new();
    for case in table["targets"].as_array().unwrap() {
        let target = target(text(&case[0]));
        let mut bits = text(&case[1]).chars();
        for python in &pythons {
            for abi in &abis {
                for platform in &platforms {
                    let tag = Tag {
                        python: python.clone(),
                        abi: abi.clone(),
                        platform: platform.clone(),
                    };
                    let theirs = bits.next() == Some('1');
                    if target.supports(&tag) != theirs {
                        differ.push(format!("{} on {}: packaging {theirs}", tag, case[0]));
                    }
                }
            }
        }
        assert_eq!(bits.next(), None);
    }
    assert!(differ.is_empty(), "{} differ: {differ:#?}", differ.len());
}
