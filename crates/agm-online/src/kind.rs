//! One interface per repository kind (R59): what `agm sync` and `agm plan`
//! call for an upstream and its views, whatever its kind.
//!
//! Each kind implements [`UpstreamSync`] once, in its own module (`http`,
//! `apt`, `cargo`, …), and [`adapter`] is the one place that maps a kind of
//! configuration to it. The sync loop ([`crate::sync::run`]) and the plan
//! ([`crate::release::plan`]) only order upstreams and views and call it.

use std::future::Future;
use std::pin::Pin;

use crate::config::{Config, Repository};
use crate::dir::Online;
use crate::error::Error;
use crate::release::Built;
use crate::sync::{Fetch, SyncReport};

/// A future that borrows for `'a`: what a method of [`UpstreamSync`]
/// returns, so the trait can be an object.
pub(crate) type Local<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// One upstream of one kind and its views, through both phases of a sync
/// (B23) and the plan (R59).
pub(crate) trait UpstreamSync {
    /// The metadata phase, once for all the views (B19): what the views
    /// will fetch, with nothing of the data phase fetched yet.
    ///
    /// # Errors
    /// Returns an error when the upstream cannot be synced at all; it is a
    /// failure in the report, and the upstream has no data phase.
    fn metadata<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        now: jiff::Timestamp,
    ) -> Local<'a, Result<(), Error>>;

    /// What the data phase still needs that the store lacks, for the space
    /// check.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read.
    fn missing(&self, online: &Online) -> Result<Missing, Error>;

    /// The data phase of the view `view`, which then saves its selection.
    ///
    /// # Errors
    /// Returns an error when the store cannot be read or a state file
    /// written; a view that fails is in the report instead.
    fn data<'a>(
        &'a mut self,
        online: &'a Online,
        fetch: &'a Fetch<'a>,
        view: &'a str,
    ) -> Local<'a, Result<(), Error>>;

    /// Add what the sync did to `report`, once every view had its data
    /// phase.
    fn finish(self: Box<Self>, report: &mut SyncReport);

    /// The next snapshot of the view `view`, from what the syncs saved.
    ///
    /// # Errors
    /// Returns an error when a state file or the store cannot be read.
    fn plan(&self, online: &Online, view: &str) -> Result<Built, Error>;

    /// The planner's report of the view `view` (`agm plan --dry-run`), or
    /// why `package` is in or out (`--explain`), from what the syncs
    /// saved (DESIGN §6); `None` for a kind without a planner.
    ///
    /// # Errors
    /// Returns an error when a state file or the store cannot be read.
    fn explain(
        &self,
        _online: &Online,
        _view: &str,
        _package: Option<&str>,
    ) -> Result<Option<String>, Error> {
        Ok(None)
    }
}

/// What the data phase still needs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Missing {
    /// The bytes of the files whose size the metadata gives.
    pub bytes: u64,
    /// How many more files there are whose size it does not give.
    pub unknown: u64,
}

/// The upstreams of a configuration, each with its kind's adapter, and
/// every view in the order the configuration declares them.
pub(crate) struct Upstreams<'a> {
    /// The upstreams, in the order their first view comes.
    pub upstreams: Vec<Box<dyn UpstreamSync + 'a>>,
    /// Every view, in configuration order.
    pub views: Vec<ViewOf>,
}

/// One view, and the upstream it is a view of.
pub(crate) struct ViewOf {
    /// The index of its upstream in [`Upstreams::upstreams`].
    pub upstream: usize,
    /// The repository id.
    pub id: String,
    /// Whether it is a subset, whose data phase comes before the full
    /// views' (B23).
    pub subset: bool,
}

impl<'a> Upstreams<'a> {
    /// The upstreams of `config`: an apt or cargo repository is a view of
    /// its upstream (decision 38), and an `http` repository is its own.
    pub(crate) fn of(config: &'a Config) -> Self {
        let mut groups: Vec<(Option<&str>, Vec<&Repository>)> = Vec::new();
        let mut views = Vec::new();
        for id in &config.order {
            let repository = &config.repositories[id];
            let upstream = repository.upstream();
            let found = groups
                .iter()
                .position(|(name, _)| upstream.is_some() && *name == upstream);
            let at = found.unwrap_or_else(|| {
                groups.push((upstream, Vec::new()));
                groups.len() - 1
            });
            groups[at].1.push(repository);
            views.push(ViewOf {
                upstream: at,
                id: id.clone(),
                subset: repository.is_subset(),
            });
        }
        Self {
            upstreams: groups
                .into_iter()
                .map(|(name, members)| adapter(name.unwrap_or_default(), &members))
                .collect(),
            views,
        }
    }
}

/// The adapter of the upstream `name` whose views are `views`, all of one
/// kind and at least one: the one arm per kind.
fn adapter<'a>(name: &'a str, views: &[&'a Repository]) -> Box<dyn UpstreamSync + 'a> {
    // [`Upstreams::of`] makes no upstream without a view.
    match views[0] {
        Repository::Apt(_) => Box::new(crate::apt::Adapter::new(
            name,
            views.iter().filter_map(|view| view.apt()).collect(),
        )),
        Repository::Cargo(_) => Box::new(crate::cargo::Adapter::new(
            views.iter().filter_map(|view| view.cargo()).collect(),
        )),
        Repository::Http(http) => Box::new(crate::http::Adapter::new(http)),
        Repository::GithubRelease(github) => Box::new(crate::github_release::Adapter::new(github)),
        Repository::Rustup(rustup) => Box::new(crate::rustup::Adapter::new(rustup)),
        Repository::Pypi(pypi) => Box::new(crate::pypi::Adapter::new(pypi)),
        Repository::Uv(uv) => Box::new(crate::uv::Adapter::new(uv)),
        Repository::Git(git) => Box::new(crate::git::Adapter::new(git)),
    }
}
