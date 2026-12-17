//! The engine: one runtime, one fetcher, and two limits.
//!
//! A sync makes one [`Engine`] and sends every request through it. The
//! fetcher keeps its connections per host from one request to the next,
//! for the whole sync. A batch of jobs runs at once within two limits:
//! `per_host` jobs per host, and the engine's cap over all hosts, each a
//! semaphore that lives as long as the engine, so the limits hold across
//! batches too. The results come back in the order of the batch, whatever
//! order the responses came in, so a caller's outputs do not depend on
//! timing (decision 15).

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use agm_src_http::{BoxBody, FetchError, FetchSpec, Fetcher, Headers};
use tokio::sync::Semaphore;

/// The most requests in flight at once over all hosts, by default.
pub const MAX_IN_FLIGHT: usize = 64;

/// The fetch engine: a runtime, a fetcher, and the limits on what is in
/// flight.
pub struct Engine<F> {
    /// The runtime every request runs on.
    runtime: tokio::runtime::Runtime,
    /// The fetcher, shared by every request.
    fetcher: F,
    /// The most jobs in flight over all hosts.
    cap: usize,
    /// One permit per job in flight, over all hosts.
    all: Semaphore,
    /// One permit per job in flight, per host and port.
    hosts: Mutex<BTreeMap<String, Arc<Semaphore>>>,
}

impl<F: Fetcher> Engine<F> {
    /// An engine for `fetcher`, with at most [`MAX_IN_FLIGHT`] requests in
    /// flight over all hosts.
    ///
    /// # Errors
    /// Returns the error of the runtime when it cannot start.
    pub fn new(fetcher: F) -> io::Result<Self> {
        Self::with_cap(fetcher, MAX_IN_FLIGHT)
    }

    /// An engine for `fetcher`, with at most `cap` requests in flight over
    /// all hosts (at least one).
    ///
    /// # Errors
    /// Returns the error of the runtime when it cannot start.
    pub fn with_cap(fetcher: F, cap: usize) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("agm-fetch")
            .build()?;
        let cap = cap.max(1);
        Ok(Self {
            runtime,
            fetcher,
            cap,
            all: Semaphore::new(cap),
            hosts: Mutex::new(BTreeMap::new()),
        })
    }

    /// The fetcher.
    pub fn fetcher(&self) -> &F {
        &self.fetcher
    }

    /// Run `future` on the engine's runtime, from outside it.
    pub fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// Run `run` on each of `jobs`, whose host `host` names, at most
    /// `per_host` at once per host (at least one) and the engine's cap
    /// over all: the results in the order of `jobs`.
    ///
    /// Jobs start in their order within a host, the hosts taking turns in
    /// name order, and no more are started than may be in flight, so a
    /// batch of many jobs holds few at once. A host's limit is the
    /// `per_host` of the first batch that names it.
    pub async fn batch<'j, J, T, Fut>(
        &self,
        jobs: &'j [J],
        per_host: usize,
        host: impl Fn(&'j J) -> &'j str,
        run: impl Fn(&'j J) -> Fut,
    ) -> Vec<T>
    where
        Fut: Future<Output = T>,
    {
        let per_host = per_host.max(1);
        let mut queues: BTreeMap<&str, VecDeque<usize>> = BTreeMap::new();
        for (at, job) in jobs.iter().enumerate() {
            queues.entry(host(job)).or_default().push_back(at);
        }
        let mut started: BTreeMap<&str, usize> = BTreeMap::new();
        let mut active: Vec<(usize, &str, Started<'_, T>)> = Vec::new();
        let mut results: Vec<Option<T>> = jobs.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            loop {
                // Start what the limits allow, one job per host per turn.
                loop {
                    let mut more = false;
                    for (name, queue) in &mut queues {
                        let running = started.entry(name).or_default();
                        if active.len() >= self.cap || *running >= per_host {
                            continue;
                        }
                        if let Some(at) = queue.pop_front() {
                            *running += 1;
                            let semaphore = self.host(name, per_host);
                            let job = run(&jobs[at]);
                            active.push((
                                at,
                                name,
                                Box::pin(async move {
                                    // Never closed: a permit is always given.
                                    let _host = semaphore.acquire().await.ok();
                                    let _all = self.all.acquire().await.ok();
                                    job.await
                                }),
                            ));
                            more = true;
                        }
                    }
                    if !more {
                        break;
                    }
                }
                let mut finished = false;
                active.retain_mut(|(at, name, future)| match future.as_mut().poll(cx) {
                    Poll::Ready(result) => {
                        results[*at] = Some(result);
                        if let Some(running) = started.get_mut(*name) {
                            *running -= 1;
                        }
                        finished = true;
                        false
                    }
                    Poll::Pending => true,
                });
                if active.is_empty() && queues.values().all(VecDeque::is_empty) {
                    return Poll::Ready(());
                }
                if !finished {
                    return Poll::Pending;
                }
            }
        })
        .await;
        // Every job finished, so every result is there.
        results.into_iter().flatten().collect()
    }

    /// Send one request outside any batch and read its body as a blocking
    /// reader: for a consumer that is itself blocking, such as the parser
    /// of the crates.io dump, which streams it and never stores it.
    ///
    /// # Errors
    /// Returns the error of the fetcher.
    pub fn stream(&self, spec: &FetchSpec) -> Result<(Headers, Stream<'_>), FetchError> {
        let (headers, body) = self.runtime.block_on(self.fetcher.get(spec))?;
        Ok((
            headers,
            Stream {
                runtime: &self.runtime,
                body,
            },
        ))
    }

    /// The semaphore of `host`, made with `per_host` permits the first
    /// time the host is asked.
    fn host(&self, host: &str, per_host: usize) -> Arc<Semaphore> {
        let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            hosts
                .entry(host.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(per_host))),
        )
    }
}

/// A job of a batch, started: it waits for its permits, then runs.
type Started<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// A response body read as a blocking reader ([`Engine::stream`]).
pub struct Stream<'a> {
    /// The runtime the connection runs on.
    runtime: &'a tokio::runtime::Runtime,
    /// The body.
    body: BoxBody<'a>,
}

impl io::Read for Stream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.runtime
            .block_on(agm_src_http::read_body(&mut self.body, buf))
    }
}

/// The host of `url`, with its port: what the per-host limit counts.
#[must_use]
pub fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use agm_src_http::ReadBody;

    use super::*;

    /// A fetcher no test here calls.
    struct Unused;

    impl Fetcher for Unused {
        fn get(
            &self,
            _: &FetchSpec,
        ) -> impl Future<Output = Result<(Headers, BoxBody<'_>), FetchError>> {
            std::future::ready(Ok((
                Headers {
                    etag: None,
                    last_modified: None,
                    content_length: Some(0),
                    range_start: None,
                    status: 200,
                },
                Box::pin(ReadBody(Cursor::new(Vec::new()))) as BoxBody<'_>,
            )))
        }
    }

    /// What is in flight, per host and over all, and the most seen.
    #[derive(Default)]
    struct Count {
        now: Mutex<BTreeMap<String, usize>>,
        most: Mutex<BTreeMap<String, usize>>,
        all: AtomicUsize,
        most_all: AtomicUsize,
    }

    impl Count {
        async fn hold(&self, host: &str, millis: u64) {
            {
                let mut now = self.now.lock().unwrap();
                let here = now.entry(host.to_string()).or_default();
                *here += 1;
                let mut most = self.most.lock().unwrap();
                let top = most.entry(host.to_string()).or_default();
                *top = (*top).max(*here);
            }
            let all = self.all.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_all.fetch_max(all, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(millis)).await;
            self.all.fetch_sub(1, Ordering::SeqCst);
            *self.now.lock().unwrap().get_mut(host).unwrap() -= 1;
        }
    }

    #[test]
    fn a_batch_keeps_both_limits_and_the_job_order() {
        let engine = Engine::with_cap(Unused, 5).unwrap();
        // Six hosts, forty jobs each; later jobs finish first.
        let jobs: Vec<(String, u64)> = (0..240u64)
            .map(|n| {
                (
                    format!("https://h{}.test/pool/{n}", n % 6),
                    1 + (240 - n) % 7,
                )
            })
            .collect();
        let count = Count::default();
        let results = engine.block_on(engine.batch(
            &jobs,
            2,
            |(url, _)| host_of(url),
            |(url, millis)| {
                let count = &count;
                async move {
                    count.hold(host_of(url), *millis).await;
                    url.clone()
                }
            },
        ));
        let urls: Vec<String> = jobs.iter().map(|(url, _)| url.clone()).collect();
        assert_eq!(results, urls, "in the order of the jobs");
        assert_eq!(count.most_all.load(Ordering::SeqCst), 5, "the cap");
        let most = count.most.lock().unwrap();
        assert_eq!(most.len(), 6);
        assert!(most.values().all(|&top| top <= 2), "{most:?}");
    }

    #[test]
    fn the_limits_hold_across_batches_run_at_once() {
        let engine = Engine::with_cap(Unused, 3).unwrap();
        let jobs: Vec<String> = (0..30)
            .map(|n| format!("https://h{}.test/{n}", n % 2))
            .collect();
        let count = Count::default();
        let one = || {
            engine.batch(
                &jobs,
                2,
                |url| host_of(url),
                |url| {
                    let count = &count;
                    async move { count.hold(host_of(url), 2).await }
                },
            )
        };
        engine.block_on(async { tokio::join!(one(), one()) });
        assert_eq!(count.most_all.load(Ordering::SeqCst), 3);
        assert!(count.most.lock().unwrap().values().all(|&top| top <= 2));
    }

    #[test]
    fn hosts_are_counted_with_their_port() {
        assert_eq!(host_of("https://a.test/x?y"), "a.test");
        assert_eq!(host_of("https://a.test:8443/x"), "a.test:8443");
        assert_eq!(host_of("https://a.test"), "a.test");
    }
}
