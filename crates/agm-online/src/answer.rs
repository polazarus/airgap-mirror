//! `agm answer FILE... --to DIR` (decision 66, I15): the online reply to
//! one site, at one reference time.
//!
//! The input is what the site sent: state and repair lines, a report, a
//! have list ([`crate::catch_up::parse_files`]). The answer:
//!
//! 1. checks the whole input first, so a refused input fetches nothing;
//! 2. maps the report's wishlist and scan to the repositories the input
//!    names ([`crate::wishes::asked`]), adds the alternatives, and takes
//!    them for this run ([`Online::take_asked`]): the widened settings and
//!    the requests live in memory only;
//! 3. syncs and plans the repositories these touch, and only those: their
//!    new snapshots are shared by every subscriber (protocol §10);
//! 4. exports, for each repository the input names, its catch-up to the
//!    latest snapshot, with its retries, alternatives and recovery.
//!
//! What it could not serve and what needs the operator's approval come
//! back as lines. Nothing of the input is written: only the snapshots the
//! plan records, and the catch-ups if `keep_catchups` says so.

use std::collections::BTreeSet;
use std::path::Path;

use agm_export::BuiltVolume;
use agm_export::media::Media;
use agm_fetch::Engine;
use agm_src_http::Fetcher;
use jiff::Timestamp;

use crate::Error;
use crate::catch_up::Input;
use crate::dir::Online;
use crate::release::ExportKind;
use crate::sync::SyncReport;

/// What an answer did, for the operator.
#[derive(Debug, Default)]
pub struct Answered {
    /// What to look at before the volumes leave (protocol §4.5).
    pub warnings: Vec<String>,
    /// The pins and alternatives taken for the run, one line each (I18).
    pub pinned: Vec<String>,
    /// The settings widened for the run, one line each.
    pub widened: Vec<String>,
    /// What no repository serves, or needs approval: one line each.
    pub unserved: Vec<String>,
    /// The repositories synced and planned.
    pub touched: BTreeSet<String>,
    /// The sync of those, when there was one.
    pub sync: Option<SyncReport>,
    /// The plan's lines.
    pub planned: Vec<String>,
    /// The catch-up volumes, to sign.
    pub volumes: Vec<BuiltVolume>,
}

/// Answer `input` at `now` into `to` (decision 66).
///
/// # Errors
/// Returns an error for an input the catch-up refuses (nothing is fetched
/// then), a widened value that does not parse, or a sync, plan or export
/// that fails as a whole. A URL or a view that fails is in the sync report
/// instead, and the export goes on from the snapshots there are.
pub fn answer(
    online: &mut Online,
    input: Input,
    engine: &Engine<impl Fetcher>,
    now: Timestamp,
    to: &Path,
    volume_size: u64,
    media: Option<Media>,
) -> Result<Answered, Error> {
    let time = now
        .round(jiff::Unit::Second)
        .map_err(|error| Error::Config(error.to_string()))?
        .to_string();
    let mut answered = Answered {
        warnings: crate::catch_up::warnings(online, &input)?,
        ..Answered::default()
    };
    let unavailable = crate::catch_up::alternatives(online, &input)?;
    let named = named(&input);
    let (wishlist, scan) = input
        .report
        .as_ref()
        .map_or_else(Default::default, |report| {
            (report.wishlist.as_slice(), report.scan.clone())
        });
    let mut asked = crate::wishes::asked(&online.config, &named, wishlist, &scan);
    asked.unavailable = unavailable;
    answered.touched = asked.repositories();
    answered.unserved = std::mem::take(&mut asked.unserved);
    answered.pinned = asked.pinned();
    answered.widened = online.take_asked(asked)?;
    if !answered.touched.is_empty() {
        // Only the touched repositories are synced and planned: the others
        // stay as their last plan left them.
        let all = online.config.repositories.clone();
        online
            .config
            .repositories
            .retain(|id, _| answered.touched.contains(id));
        let ran = crate::sync::sync(online, now, engine)
            .and_then(|report| Ok((report, crate::release::plan(online, &time)?)));
        online.config.repositories = all;
        let (report, planned) = ran?;
        answered.sync = Some(report);
        answered.planned = planned;
    }
    answered.volumes = crate::release::export_to(
        online,
        &ExportKind::CatchUp(input),
        to,
        &time,
        volume_size,
        media,
    )?;
    online.asked = crate::wishes::Asked::default();
    Ok(answered)
}

/// The repositories `input` names: by its state lines, repair lines and
/// report.
fn named(input: &Input) -> BTreeSet<String> {
    input
        .states
        .iter()
        .map(|line| line.repository.clone())
        .chain(input.repairs.iter().map(|line| line.repository.clone()))
        .chain(
            input
                .report
                .iter()
                .flat_map(|report| report.repositories.keys().cloned()),
        )
        .collect()
}
