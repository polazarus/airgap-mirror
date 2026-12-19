//! The planner's registry from crates.io index files (A4, DESIGN §7.3).
//!
//! [`registry`] turns parsed index entries into the planner's [`Registry`]:
//! every version, yanked ones included (known, but not chosen), with the
//! dependencies DESIGN §7.3 follows.
//!
//! A dependency is followed by the name it is really on: a rename
//! (`foo = { package = "bar" }`) is `bar` here, not the alias `foo`. Every
//! target is followed — the index's `target` is a `cfg(...)` expression or
//! a triple, and phase 2a takes the union over targets. Optional
//! dependencies are always followed, because the enabled features are
//! unknown (DESIGN §7.3): that is conservative and it makes closures much
//! larger than a real build's. Development dependencies are followed only
//! when the repository says `dev_deps`.
//!
//! The sparse index gives no sizes, so every version's `size` is zero here;
//! a popularity or full view fills the sizes in from the popularity list
//! (E6, E7).

use agm_plan::{Cargo, Dep, Ecosystem, PkgVer, PkgVersionInfo, Registry};

use crate::{CrateEntry, Error, Lockfile};

/// The planner's registry from the index entries of some crates.
///
/// `dev_deps` follows development dependencies; normal and build ones, and
/// every optional one, are always followed.
///
/// # Errors
/// Returns [`Error::Entry`] for a version that is not semver, a dependency
/// kind the index does not define, a renamed dependency whose crate name is
/// invalid, or a requirement Cargo cannot parse.
pub fn registry(entries: &[CrateEntry], dev_deps: bool) -> Result<Registry<Cargo>, Error> {
    let mut registry = Registry::new();
    for entry in entries {
        let wrong = |what: String| Error::Entry {
            name: entry.name.clone(),
            version: entry.version.clone(),
            what,
        };
        let Some(version) = Cargo::parse_version(&entry.version) else {
            return Err(wrong(format!(
                "{:?} is not a semver version",
                entry.version
            )));
        };
        let mut deps = Vec::with_capacity(entry.deps.len());
        for dep in &entry.deps {
            match dep.kind.as_deref() {
                Some("dev") if !dev_deps => continue,
                Some("dev" | "normal" | "build") | None => {}
                Some(other) => {
                    return Err(wrong(format!(
                        "dependency {:?}: kind {other:?} is not normal, build or dev",
                        dep.name
                    )));
                }
            }
            // A renamed dependency is on the crate behind the alias.
            let name = dep.package.as_deref().unwrap_or(&dep.name);
            if !crate::is_valid_crate_name(name) {
                return Err(wrong(format!(
                    "dependency {:?}: {name:?} is not a crate name",
                    dep.name
                )));
            }
            let Some(req) = Cargo::parse_req(&dep.req) else {
                return Err(wrong(format!(
                    "dependency {name:?}: {:?} is not a Cargo requirement",
                    dep.req
                )));
            };
            let planned = Dep::new(name, req);
            deps.push(if dep.optional {
                planned.optional()
            } else {
                planned
            });
        }
        registry.insert(PkgVersionInfo {
            ver: PkgVer::new(entry.name.clone(), version),
            deps,
            yanked: entry.yanked,
            size: 0,
        });
    }
    Ok(registry)
}

/// The exact entries a lockfile pins, as mandatory dependencies (A4).
///
/// Each is `=version`, which [`Registry::resolve_mandatory`] also accepts
/// for a version yanked since the lockfile was written (DESIGN §7.3).
///
/// # Errors
/// Returns [`Error::Entry`] for a version Cargo's requirement syntax
/// cannot take. [`parse_lockfile`](crate::parse_lockfile) has already
/// checked that every version is semver, so this is a guard rather than a
/// way to lose an entry.
pub fn lockfile_deps(lockfile: &Lockfile) -> Result<Vec<Dep<Cargo>>, Error> {
    lockfile
        .crates
        .iter()
        .map(|package| {
            let req =
                Cargo::parse_req(&format!("={}", package.version)).ok_or_else(|| Error::Entry {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    what: "is not a Cargo requirement when pinned".to_string(),
                })?;
            Ok(Dep::new(package.name.clone(), req))
        })
        .collect()
}

/// Every version of the named packages, for the planner's `drop`.
///
/// The configuration names crates, not versions, so dropping a crate
/// removes all of them; a name the registry does not know contributes
/// nothing.
#[must_use]
pub fn drop_versions(registry: &Registry<Cargo>, names: &[String]) -> Vec<PkgVer<Cargo>> {
    names
        .iter()
        .filter_map(|name| registry.package(name))
        .flatten()
        .map(|info| info.ver.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use agm_plan::{PlanConfig, PlanInput, plan};

    use super::*;
    use crate::{parse_index_file, parse_lockfile};

    /// A fixture file from `tests/fixtures/cargo`.
    fn fixture(name: &str) -> String {
        let path = format!(
            "{}/../../tests/fixtures/cargo/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
    }

    /// The entries of a fixture index file.
    fn entries(name: &str) -> Vec<CrateEntry> {
        parse_index_file(&fixture(&format!("{name}.json"))).expect("the fixture parses")
    }

    /// `syn`'s closure: the four crates it reaches without its dev
    /// dependencies.
    fn syn_closure_registry() -> Registry<Cargo> {
        let mut all = Vec::new();
        for name in ["syn", "proc-macro2", "quote", "unicode-ident"] {
            all.extend(entries(name));
        }
        registry(&all, false).expect("a registry")
    }

    /// Plan with only mandatory entries: no roots, no previous snapshot.
    ///
    /// Every selected `(name, version)` is returned, not one version per
    /// name: Cargo allows two versions of a crate side by side, and a
    /// lockfile entry beside a newer resolution is exactly that (DESIGN
    /// §7.3).
    fn closure(
        registry: Registry<Cargo>,
        mandatory: Vec<Dep<Cargo>>,
        drop: Vec<PkgVer<Cargo>>,
    ) -> Vec<(String, String)> {
        let outcome = plan(&PlanInput {
            registry,
            roots: Vec::new(),
            mandatory,
            previous: Vec::new(),
            drop,
            config: PlanConfig::default(),
            new_snapshot: false,
        });
        assert!(outcome.unresolved.is_empty(), "{:?}", outcome.unresolved);
        outcome
            .selected
            .keys()
            .map(|ver| (ver.name.clone(), ver.version_text()))
            .collect()
    }

    /// The single version of `name` in a closure, panicking on two.
    fn one(closure: &[(String, String)], name: &str) -> String {
        let found: Vec<&String> = closure
            .iter()
            .filter(|(crate_name, _)| crate_name == name)
            .map(|(_, version)| version)
            .collect();
        assert_eq!(found.len(), 1, "{name}: {closure:?}");
        found[0].clone()
    }

    fn pin(name: &str, req: &str) -> Dep<Cargo> {
        Dep::parse(name, req).expect("a valid requirement")
    }

    #[test]
    fn a_renamed_dependency_is_followed_under_its_package_name() {
        let registry = registry(&entries("openssl"), false).expect("a registry");
        let newest = registry
            .package("openssl")
            .expect("openssl is known")
            .last()
            .expect("a version");
        let names: Vec<&str> = newest.deps.iter().map(|dep| dep.name.as_str()).collect();
        assert!(names.contains(&"openssl-sys"), "{names:?}");
        // The alias the index lists (`ffi`) is not a crate of its own.
        assert!(!names.contains(&"ffi"), "{names:?}");
    }

    #[test]
    fn optional_and_target_dependencies_are_followed_and_dev_ones_only_when_asked() {
        let entries = entries("syn");
        let without = registry(&entries, false).expect("a registry");
        let with = registry(&entries, true).expect("a registry");
        let newest = without
            .package("syn")
            .expect("syn is known")
            .last()
            .expect("a version");
        let names: Vec<&str> = newest.deps.iter().map(|dep| dep.name.as_str()).collect();
        // `quote` is optional in the index and is followed anyway.
        assert!(names.contains(&"quote"), "{names:?}");
        assert!(!names.contains(&"anyhow"), "a dev dependency: {names:?}");
        assert!(!names.contains(&"flate2"), "a dev dependency: {names:?}");
        let newest = with
            .package("syn")
            .expect("syn is known")
            .last()
            .expect("a version");
        let names: Vec<&str> = newest.deps.iter().map(|dep| dep.name.as_str()).collect();
        assert!(
            names.contains(&"anyhow") && names.contains(&"flate2"),
            "{names:?}"
        );
    }

    #[test]
    fn the_closure_of_a_pin_on_syn() {
        // With every optional dependency followed, syn reaches exactly
        // these four crates (A4; syn 3.0.10, the newest in the fixture).
        let closure = closure(syn_closure_registry(), vec![pin("syn", "3")], Vec::new());
        assert_eq!(
            closure,
            vec![
                ("proc-macro2".to_string(), "1.0.107".to_string()),
                ("quote".to_string(), "1.0.47".to_string()),
                ("syn".to_string(), "3.0.10".to_string()),
                ("unicode-ident".to_string(), "1.0.27".to_string()),
            ]
        );
    }

    #[test]
    fn a_hold_allows_exactly_one_version() {
        // Without the hold the closure takes the newest proc-macro2.
        let plain = closure(syn_closure_registry(), vec![pin("syn", "3")], Vec::new());
        assert_eq!(one(&plain, "proc-macro2"), "1.0.107");
        let mut registry = syn_closure_registry();
        assert!(registry.restrict_to(&pin("proc-macro2", "=1.0.106")));
        let held = closure(registry, vec![pin("syn", "3")], Vec::new());
        assert_eq!(one(&held, "proc-macro2"), "1.0.106");
        // A hold that matches nothing empties the package, which the
        // planner reports as an unresolved dependency.
        let mut registry = syn_closure_registry();
        assert!(!registry.restrict_to(&pin("proc-macro2", "=9.9.9")));
        assert!(registry.package("proc-macro2").is_some_and(<[_]>::is_empty));
    }

    #[test]
    fn a_yanked_version_is_kept_for_a_lockfile_and_skipped_without_one() {
        // The closure's registry, so the yanked version's dependencies
        // resolve too.
        let registry = syn_closure_registry();
        let yanked = registry
            .package("syn")
            .expect("syn is known")
            .iter()
            // The newest yanked version: syn 2.0.19, whose dependencies
            // are all in the fixture set.
            .rfind(|info| info.yanked)
            .expect("the fixture has a yanked version")
            .ver
            .clone();
        // Resolution without a pin takes the newest and never a yanked one.
        assert_eq!(
            registry
                .resolve(&pin("syn", "*"))
                .expect("a version")
                .ver
                .version_text(),
            "3.0.10"
        );
        // A lockfile entry is `=version`, and keeps the yanked version.
        let lockfile = format!(
            "version = 4\n[[package]]\nname = \"syn\"\nversion = \"{}\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n",
            yanked.version_text(),
            agm_core::store::Hash::of(b"syn").to_hex()
        );
        let lockfile = parse_lockfile(&lockfile).expect("a lockfile");
        let closed = closure(
            registry,
            lockfile_deps(&lockfile).expect("deps"),
            Vec::new(),
        );
        assert_eq!(one(&closed, "syn"), yanked.version_text());
    }

    #[test]
    fn the_newest_version_yanked_resolves_to_the_newest_one_that_is_not() {
        // No A1 fixture has a yanked newest version: serde's, syn's and the
        // others' yanked versions are older than their newest (A1). So the
        // shape is synthetic, beside the real files.
        let line = |version: &str, yanked: bool| {
            format!(
                "{{\"name\":\"demo\",\"vers\":\"{version}\",\"deps\":[],\"cksum\":\"{}\",\"yanked\":{yanked},\"features\":{{}}}}",
                agm_core::store::Hash::of(version.as_bytes()).to_hex()
            )
        };
        let text = format!("{}\n{}\n", line("2.0.0", true), line("1.9.0", false));
        let entries = parse_index_file(&text).expect("two entries");
        let registry = registry(&entries, false).expect("a registry");
        assert_eq!(
            registry
                .resolve(&pin("demo", "*"))
                .expect("a version")
                .ver
                .version_text(),
            "1.9.0"
        );
        // A pin on the yanked newest still takes it.
        assert_eq!(
            registry
                .resolve_mandatory(&pin("demo", "=2.0.0"))
                .expect("the yanked newest")
                .ver
                .version_text(),
            "2.0.0"
        );
    }

    #[test]
    fn pins_holds_and_a_lockfile_close_together() {
        // The composition A4 delivers: a pin, a lockfile entry and a hold,
        // closed in one run.
        let mut registry = syn_closure_registry();
        assert!(registry.restrict_to(&pin("unicode-ident", "=1.0.26")));
        let lockfile = format!(
            "version = 4\n[[package]]\nname = \"quote\"\nversion = \"1.0.46\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"{}\"\n",
            agm_core::store::Hash::of(b"quote").to_hex()
        );
        let lockfile = parse_lockfile(&lockfile).expect("a lockfile");
        let mut mandatory = vec![pin("syn", "3")];
        mandatory.extend(lockfile_deps(&lockfile).expect("deps"));
        let closure = closure(registry, mandatory, Vec::new());
        // The lockfile's quote 1.0.46 and the newest one syn's requirement
        // allows, side by side: a lockfile entry pins what it names, and the
        // closure takes the newest for everything else (DESIGN §7.3).
        assert_eq!(
            closure,
            vec![
                ("proc-macro2".to_string(), "1.0.107".to_string()),
                ("quote".to_string(), "1.0.46".to_string()),
                ("quote".to_string(), "1.0.47".to_string()),
                ("syn".to_string(), "3.0.10".to_string()),
                // The hold's version, and the only one.
                ("unicode-ident".to_string(), "1.0.26".to_string()),
            ]
        );
    }

    #[test]
    fn dropping_a_crate_removes_every_version_of_it() {
        let registry = syn_closure_registry();
        let dropped = drop_versions(&registry, &["proc-macro2".to_string()]);
        assert!(dropped.len() > 1);
        assert!(dropped.iter().all(|ver| ver.name == "proc-macro2"));
        // The closure then cannot be met, so the plan reports it.
        let outcome = plan(&PlanInput {
            registry: syn_closure_registry(),
            roots: Vec::new(),
            mandatory: vec![pin("syn", "3")],
            previous: Vec::new(),
            drop: drop_versions(&syn_closure_registry(), &["proc-macro2".to_string()]),
            config: PlanConfig::default(),
            new_snapshot: false,
        });
        assert!(!outcome.unresolved.is_empty(), "{outcome:?}");
        assert!(!outcome.selected.keys().any(|ver| ver.name == "proc-macro2"));
    }

    #[test]
    fn an_entry_the_registry_cannot_take_is_refused() {
        let mut entry = entries("syn").remove(0);
        entry.version = "not-semver".to_string();
        let error = registry(&[entry], false).expect_err("a bad version");
        assert!(matches!(error, Error::Entry { .. }), "{error}");
        assert!(error.to_string().contains("semver"), "{error}");

        let mut entry = entries("syn").remove(0);
        entry.deps[0].kind = Some("weak".to_string());
        let error = registry(&[entry], false).expect_err("a bad kind");
        assert!(
            error.to_string().contains("normal, build or dev"),
            "{error}"
        );

        let mut entry = entries("syn").remove(0);
        entry.deps[0].package = Some("bad/name".to_string());
        let error = registry(&[entry], false).expect_err("a bad rename");
        assert!(error.to_string().contains("not a crate name"), "{error}");

        let mut entry = entries("syn").remove(0);
        entry.deps[0].req = "1.0 || nope".to_string();
        let error = registry(&[entry], false).expect_err("a bad requirement");
        assert!(error.to_string().contains("Cargo requirement"), "{error}");
    }
}
