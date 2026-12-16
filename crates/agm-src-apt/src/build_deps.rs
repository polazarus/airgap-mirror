//! The build dependencies of a source package, as `apt-get build-dep`
//! reads them (B29, DESIGN §7.3): the groups of `Build-Depends`,
//! `Build-Depends-Arch` and `Build-Depends-Indep`, each alternative kept
//! only when its restrictions hold for a native build with no build
//! profile active (deb-src-control(5), "Build-Depends"; `BuildProfileSpec`
//! on the Debian wiki):
//!
//! - an architecture restriction `[amd64 arm64]` holds when one of the
//!   architectures matches, `[!i386 !arm64]` when none does; `any`,
//!   `linux-any`, `any-<cpu>` and `linux-<cpu>` match a Linux architecture
//!   of that CPU (every architecture a Debian or Ubuntu suite has);
//! - a restriction formula `<a !b> <c>` holds when one of its lists holds,
//!   a list when each of its terms does; with no profile active, `!p`
//!   holds and `p` does not. So `<!nocheck>` is built, `<stage1>` is not.

use crate::{Error, SourceEntry};

/// The groups of what building `entry` needs on one of `architectures`:
/// for each comma-separated group that keeps an alternative, its text and
/// those alternatives' names, without version, qualifier or restriction.
/// `all` among `architectures` is ignored: nothing is built for it.
///
/// # Errors
/// [`Error::Relation`] when a name, an architecture list or a restriction
/// formula is not well formed.
pub fn build_roots(
    entry: &SourceEntry,
    architectures: &[String],
) -> Result<Vec<(String, Vec<String>)>, Error> {
    let malformed = || Error::Relation {
        package: entry.package.clone(),
        field: "Build-Depends",
        value: entry.build_depends.clone(),
    };
    let built: Vec<&str> = architectures
        .iter()
        .map(String::as_str)
        .filter(|arch| *arch != "all")
        .collect();
    let mut groups = Vec::new();
    for group in entry.build_depends.split(',') {
        let group = group.trim();
        if group.is_empty() {
            continue;
        }
        let mut names = Vec::new();
        for alternative in group.split('|') {
            let (name, arches, profiles) = split(alternative.trim()).ok_or_else(malformed)?;
            let arch_holds = match &arches {
                None => true,
                Some(terms) => built.iter().any(|arch| arch_list_holds(terms, arch)),
            };
            let profile_holds =
                profiles.is_empty() || profiles.iter().any(|list| profile_list_holds(list));
            if arch_holds && profile_holds {
                names.push(name.to_string());
            }
        }
        if !names.is_empty() {
            groups.push((group.to_string(), names));
        }
    }
    Ok(groups)
}

/// One alternative of a build dependency: its name, its architecture
/// terms if it has a list, and its restriction lists.
type Alternative<'a> = (&'a str, Option<Vec<&'a str>>, Vec<Vec<&'a str>>);

/// The name, architecture terms and restriction lists of one alternative,
/// e.g. `python3:native (>= 3) [!i386] <!nocheck> <stage1>`.
fn split(alternative: &str) -> Option<Alternative<'_>> {
    let end = alternative
        .find(|c: char| c.is_whitespace() || matches!(c, '(' | '[' | '<' | ':'))
        .unwrap_or(alternative.len());
    let name = &alternative[..end];
    let valid = name.len() >= 2
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_'));
    if !valid {
        return None;
    }
    let mut rest = &alternative[end..];
    let mut arches = None;
    let mut profiles = Vec::new();
    while let Some(at) = rest.find(['(', '[', '<']) {
        let (open, close) = match rest.as_bytes()[at] {
            b'(' => ('(', ')'),
            b'[' => ('[', ']'),
            _ => ('<', '>'),
        };
        let inner_end = rest[at..].find(close)? + at;
        let inner = &rest[at + 1..inner_end];
        let terms: Vec<&str> = inner.split_whitespace().collect();
        match open {
            '[' if arches.is_none() && !terms.is_empty() => arches = Some(terms),
            '<' if !terms.is_empty() => profiles.push(terms),
            '(' => {}
            _ => return None,
        }
        rest = &rest[inner_end + 1..];
    }
    Some((name, arches, profiles))
}

/// Whether the architecture list `terms` holds for `arch`: all positive or
/// all negated (deb-src-control(5)).
fn arch_list_holds(terms: &[&str], arch: &str) -> bool {
    let negated = terms.iter().all(|term| term.starts_with('!'));
    let matched = terms
        .iter()
        .any(|term| arch_matches(term.trim_start_matches('!'), arch));
    if negated { !matched } else { matched }
}

/// Whether the architecture or wildcard `term` matches the Linux
/// architecture `arch`.
fn arch_matches(term: &str, arch: &str) -> bool {
    term == arch
        || term == "any"
        || term == "linux-any"
        || term.strip_prefix("any-") == Some(arch)
        || term.strip_prefix("linux-") == Some(arch)
}

/// Whether one restriction list holds with no build profile active: every
/// term is negated.
fn profile_list_holds(list: &[&str]) -> bool {
    list.iter().all(|term| term.starts_with('!'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(build_depends: &str) -> SourceEntry {
        SourceEntry {
            package: "curl".to_string(),
            version: "1".to_string(),
            directory: "pool/main/c/curl".to_string(),
            files: Vec::new(),
            build_depends: build_depends.to_string(),
        }
    }

    fn names(build_depends: &str, arches: &[&str]) -> Vec<Vec<String>> {
        let arches: Vec<String> = arches.iter().map(ToString::to_string).collect();
        build_roots(&source(build_depends), &arches)
            .unwrap()
            .into_iter()
            .map(|(_, names)| names)
            .collect()
    }

    #[test]
    fn restrictions_hold_for_a_native_build_with_no_profile() {
        // Debian's curl, in part.
        let curl = "dpkg-dev (>= 1.22.5), libldap2-dev <!pkg.curl.noldap>, \
                    python3:native <!nocheck>, python3-impacket [!alpha !hppa] <!nocheck>, \
                    gnutls-bin [!ppc64el] <!nocheck>, stage-only <stage1>, \
                    either <stage1> <!nocheck>, both-negated <!nocheck !nodoc>, \
                    i386-only [i386], cpu [any-amd64], os [linux-any], hurd [hurd-any], \
                    aa | bb [i386] | cc";
        assert_eq!(
            names(curl, &["amd64", "all"]),
            [
                vec!["dpkg-dev"],
                vec!["libldap2-dev"],
                vec!["python3"],
                vec!["python3-impacket"],
                vec!["gnutls-bin"],
                vec!["either"],
                vec!["both-negated"],
                vec!["cpu"],
                vec!["os"],
                vec!["aa", "cc"],
            ]
        );
        // On i386 alone, `[i386]` holds and `[!i386]`-style lists fail.
        assert_eq!(names("xx [!i386]", &["i386"]), Vec::<Vec<String>>::new());
        assert_eq!(names("xx [i386]", &["amd64", "i386"]), [vec!["xx"]]);
        assert_eq!(names("", &["amd64"]), Vec::<Vec<String>>::new());
    }

    #[test]
    fn malformed_build_depends_are_refused() {
        for bad in ["xx [amd64", "xx <", "!", "xx (>= 1) [y] [z]"] {
            let error = build_roots(&source(bad), &["amd64".to_string()]);
            assert!(error.is_err(), "{bad}");
        }
    }
}
