//! `agm status` for apt (B14, `docs/refs/apt.md` §2.3 and §4.6): the
//! `Date` and `Valid-Until` of each suite's live `InRelease`.
//!
//! An offline site serves a snapshot older than a `-security` suite's
//! seven days, so its clients need `Valid-Until-Min` in their sources:
//! apt takes `max(Valid-Until, Date + Min)`. The status says when
//! `Valid-Until` has passed, and the least `Min` that covers today.

use std::path::Path;

use agm_core::root::{Kind, Root};
use agm_import::ImportStore;
use jiff::Timestamp;

/// A day in seconds: apt's `Valid-Until-Min` is a number of seconds.
const DAY: i64 = 86_400;

/// One suite of a live apt snapshot, as its `Release` dates it.
#[derive(Debug, PartialEq, Eq)]
pub struct Suite {
    /// The suite's URL, as the snapshot names it.
    pub url: String,
    /// `Date`, when the `Release` has one that parses.
    pub date: Option<Timestamp>,
    /// `Valid-Until`, when it has one.
    pub valid_until: Option<Timestamp>,
}

/// The suites of the live snapshot of `repository` at `store_dir`;
/// empty when it is not apt or has no live snapshot.
///
/// # Errors
/// Returns [`Error::Import`](crate::Error::Import) when the state, the root or a `Release`
/// cannot be read, or a date does not parse.
pub fn suites(store_dir: &Path, repository: &str) -> Result<Vec<Suite>, crate::Error> {
    suites_text(store_dir, repository).map_err(crate::Error::Import)
}

/// [`suites`], its errors as text.
fn suites_text(store_dir: &Path, repository: &str) -> Result<Vec<Suite>, String> {
    let site = ImportStore::open(store_dir).map_err(|error| error.to_string())?;
    let Some(root) = site
        .state(repository)
        .map_err(|error| error.to_string())?
        .and_then(|state| state.live)
    else {
        return Ok(Vec::new());
    };
    let store = site.store();
    let bytes = store
        .get(&root)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{repository}: the live root {root} is not in the store"))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{repository}: the root is not UTF-8"))?;
    let document = Root::from_cjson(text).map_err(|error| format!("{repository}: {error}"))?;
    let (Kind::Apt, Some(view)) = (document.kind, &document.view) else {
        return Ok(Vec::new());
    };
    let mut leaves = Vec::new();
    crate::static_tree::walk(store, document.tree, &mut leaves, &mut Vec::new())?;
    let mut suites = Vec::new();
    for url in &view.suites {
        let base = url
            .split_once("://")
            .map_or(url.as_str(), |(_, rest)| rest)
            .trim_end_matches('/');
        let leaf = |name: &str| {
            let path = format!("{base}/{name}");
            leaves
                .iter()
                .find(|(leaf, _, _)| *leaf == path)
                .map(|(_, hash, _)| *hash)
        };
        let release = match (leaf("InRelease"), leaf("Release")) {
            (Some(hash), _) => {
                let bytes = read(store, &hash, url)?;
                let text = String::from_utf8(bytes).map_err(|_| format!("{url}: not UTF-8"))?;
                agm_src_apt::cleartext_body(&text)
                    .ok_or_else(|| format!("{url}: InRelease is not cleartext-signed"))?
            }
            (None, Some(hash)) => String::from_utf8(read(store, &hash, url)?)
                .map_err(|_| format!("{url}: not UTF-8"))?,
            (None, None) => {
                return Err(format!("{url}: the live snapshot has no Release"));
            }
        };
        suites.push(Suite {
            url: url.clone(),
            date: field_time(&release, "Date").map_err(|error| format!("{url}: {error}"))?,
            valid_until: field_time(&release, "Valid-Until")
                .map_err(|error| format!("{url}: {error}"))?,
        });
    }
    Ok(suites)
}

/// The blob `hash` of the store.
fn read(
    store: &agm_core::store::Store,
    hash: &agm_core::store::Hash,
    url: &str,
) -> Result<Vec<u8>, String> {
    store
        .get(hash)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{url}: its Release is not in the store; run `agm verify`"))
}

/// The time of the field `name` of `release`, in the RFC 2822 form apt
/// reads, with `UTC` for the zone as the archives write it.
fn field_time(release: &str, name: &str) -> Result<Option<Timestamp>, String> {
    let Some(value) = release.lines().find_map(|line| {
        line.strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(str::trim)
    }) else {
        return Ok(None);
    };
    let normal = value
        .strip_suffix(" UTC")
        .map_or_else(|| value.to_string(), |rest| format!("{rest} +0000"));
    jiff::fmt::rfc2822::parse(&normal)
        .map(|zoned| Some(zoned.timestamp()))
        .map_err(|error| format!("{name}: {value:?}: {error}"))
}

/// The status lines of `suites` at `now`: one per suite, then a warning
/// for each whose `Valid-Until` has passed, with the least
/// `Valid-Until-Min`, in whole days, that its clients need today.
#[must_use]
pub fn lines(suites: &[Suite], now: Timestamp) -> Vec<String> {
    let mut lines = Vec::new();
    let show = |time: Option<Timestamp>| {
        time.map_or_else(
            || "none".to_string(),
            |time| time.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        )
    };
    for suite in suites {
        lines.push(format!(
            "  {} date={} valid-until={}",
            suite.url,
            show(suite.date),
            show(suite.valid_until)
        ));
    }
    for suite in suites {
        let (Some(date), Some(valid_until)) = (suite.date, suite.valid_until) else {
            continue;
        };
        if valid_until > now {
            continue;
        }
        let age = now.duration_since(date).as_secs();
        let days = (age + DAY - 1) / DAY;
        lines.push(format!(
            "warning: {} expired at {}: apt clients fail `apt update` without \
             `Valid-Until-Min: {}` ({days} days) or more in their sources",
            suite.url,
            show(Some(valid_until)),
            days * DAY,
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_dates_parse() {
        let release = "Origin: Debian\nDate: Sun, 13 Dec 2026 22:15:18 UTC\n\
                       Valid-Until: Sun, 20 Dec 2026 22:15:18 UTC\n";
        assert_eq!(
            field_time(release, "Date").unwrap(),
            Some("2026-12-13T22:15:18Z".parse().unwrap())
        );
        assert_eq!(
            field_time(release, "Valid-Until").unwrap(),
            Some("2026-12-20T22:15:18Z".parse().unwrap())
        );
        assert_eq!(field_time("Origin: x\n", "Date").unwrap(), None);
        assert!(field_time("Date: yesterday\n", "Date").is_err());
    }

    /// An expired suite says so, with the `Valid-Until-Min` its clients
    /// need today; one without `Valid-Until` never expires.
    #[test]
    fn an_expired_suite_says_so_and_what_its_clients_need() {
        let suites = [
            Suite {
                url: "https://deb.debian.org/debian/dists/trixie".to_string(),
                date: Some("2026-12-13T22:15:18Z".parse().unwrap()),
                valid_until: None,
            },
            Suite {
                url: "https://deb.debian.org/debian-security/dists/trixie-security".to_string(),
                date: Some("2026-12-13T22:15:18Z".parse().unwrap()),
                valid_until: Some("2026-12-20T22:15:18Z".parse().unwrap()),
            },
        ];
        let before = lines(&suites, "2026-12-16T00:00:00Z".parse().unwrap());
        assert_eq!(
            before,
            [
                "  https://deb.debian.org/debian/dists/trixie date=2026-12-13T22:15:18Z valid-until=none",
                "  https://deb.debian.org/debian-security/dists/trixie-security \
                 date=2026-12-13T22:15:18Z valid-until=2026-12-20T22:15:18Z",
            ]
        );
        let after = lines(&suites, "2027-01-10T00:00:00Z".parse().unwrap());
        assert_eq!(after.len(), 3);
        assert_eq!(
            after[2],
            "warning: https://deb.debian.org/debian-security/dists/trixie-security expired at \
             2026-12-20T22:15:18Z: apt clients fail `apt update` without \
             `Valid-Until-Min: 2419200` (28 days) or more in their sources"
        );
    }
}
