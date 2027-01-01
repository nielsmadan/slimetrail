use super::{COVERAGE_REBUILD_PENDING, IndexSession, REFRESH_IN_PROGRESS, lock, scrub};
use crate::{
    Agent, Context, Coverage, Error, Exclusions, RefreshOptions, Result, Roots, Timestamp,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File, TryLockError},
    io::Write,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) const LEASE: &str = "search-refresh.lock";
pub(super) const QUEUE_LOCK: &str = "search-refresh-queue.lock";
pub(super) const QUEUE: &str = "search-refresh-queue.json";
const SUBMIT_WAIT: Duration = Duration::from_millis(100);
const WORKER_WAIT: Duration = Duration::from_secs(5);
/// Without an answer the caller has to clear the index itself, which can take minutes.
const REQUEST_WAIT: Duration = Duration::from_secs(2);
/// Outlasts a query that is clearing the index, so that the worker goes on when it is stopped.
const CLEARING_WAIT: Duration = Duration::from_secs(300);
const CLEARING_LIMIT: Duration = Duration::from_secs(3600);
/// Clearing can fail without having waited, for as long as another program reads the database.
const CLEARING_PAUSE: Duration = Duration::from_secs(5);
/// After so many workers that did not finish, the query clears the index itself. Some environments
/// kill every process that a command leaves behind.
const CLEARING_WORKERS: u32 = 3;

#[derive(Default, Deserialize, Serialize)]
struct Pending {
    generation: u64,
    jobs: BTreeMap<String, Job>,
    /// The workers started to clear the index since it was last clear. One that failed uses up all.
    #[serde(default)]
    clearing_workers: u32,
}

#[derive(Clone, Deserialize, Serialize)]
struct Job {
    roots: Roots,
    #[serde(default, skip_serializing_if = "crate::config::Stores::is_empty")]
    stores: crate::config::Stores,
    cwd: Vec<u8>,
    now_ms: Timestamp,
    time_zone: String,
    coverage: Coverage,
    coverage_explicit: bool,
    agents: BTreeMap<Agent, u64>,
    exclusions: Exclusions,
    /// Counts up when a clearing is requested, so that one asked for meanwhile is not taken for done.
    #[serde(default)]
    clearing: u64,
}

#[derive(PartialEq, Eq)]
enum JobOutcome {
    Done,
    Superseded,
}

impl Job {
    /// Whether the queue still asks for this job with the same exclusions.
    fn current(&self, directory: &Path, namespace: &str) -> Result<bool> {
        Ok(Queue::open(directory, WORKER_WAIT)?
            .pending
            .jobs
            .get(namespace)
            .is_some_and(|job| job.exclusions == self.exclusions))
    }

    fn refresh(&self, directory: &Path, namespace: &str, clearing: Duration) -> Result<JobOutcome> {
        let cwd = OsString::from_vec(self.cwd.clone()).into();
        let context = Context::new(
            self.roots.clone(),
            directory.into(),
            cwd,
            self.now_ms,
            self.time_zone.clone(),
        )
        .with_coverage(self.coverage, self.coverage_explicit)
        .with_exclusions(self.exclusions.clone())
        .with_stores(self.stores.clone());
        let agents: BTreeSet<_> = self.agents.keys().copied().collect();
        let mut index = IndexSession::open_with_timeout(&context, clearing)?;
        // Exclusions are added to queued jobs while no index session is open. That keeps this answer true
        // until the last row is written.
        index.keep_lease();
        if !self.current(directory, namespace)? {
            return Ok(JobOutcome::Superseded);
        }
        // A refresh takes an empty set for all agents.
        if agents.is_empty() {
            return Ok(JobOutcome::Done);
        }
        let outcome = index.refresh(
            &agents,
            &RefreshOptions {
                wait: WORKER_WAIT,
                ..RefreshOptions::QUERY
            },
        )?;
        if outcome.diagnostics.iter().any(|d| {
            matches!(
                d.code.as_str(),
                REFRESH_IN_PROGRESS | COVERAGE_REBUILD_PENDING
            )
        }) {
            return Err(Error::IndexBusy);
        }
        Ok(JobOutcome::Done)
    }
}

struct Queue {
    path: PathBuf,
    pending: Pending,
    _lock: File,
}

impl Queue {
    fn open(directory: &Path, timeout: Duration) -> Result<Self> {
        let lock =
            lock::exclusive(&directory.join(QUEUE_LOCK), timeout)?.ok_or(Error::IndexBusy)?;
        let path = directory.join(QUEUE);
        let pending = if lock::check_file(&path)? {
            let bytes = fs::read(&path).map_err(|error| lock::io(&path, error))?;
            // Older versions queue jobs without exclusions. Search finds what a dropped job would index.
            serde_json::from_slice(&bytes).unwrap_or_default()
        } else {
            Pending::default()
        };
        Ok(Self {
            path,
            pending,
            _lock: lock,
        })
    }

    fn save(&self) -> Result<()> {
        let temporary = self.path.with_extension("tmp");
        let bytes = serde_json::to_vec(&self.pending)?;
        let mut file = lock::lock_file(&temporary)?;
        file.set_len(0)
            .and_then(|()| file.write_all(&bytes))
            .and_then(|()| fs::rename(&temporary, &self.path))
            .map_err(|error| lock::io(&temporary, error))
    }

    fn submit(&mut self, namespace: String, ctx: &Context, agents: &BTreeSet<Agent>) -> Result<()> {
        let generation = self.pending.generation.checked_add(1).ok_or_else(|| {
            Error::InvalidArgument("search refresh request count exceeds its limit".into())
        })?;
        self.pending.generation = generation;
        let (mut queued, exclusions, clearing) = self
            .pending
            .jobs
            .remove(&namespace)
            .map_or_else(Default::default, |job| {
                (job.agents, job.exclusions, job.clearing)
            });
        queued.extend(agents.iter().map(|&agent| (agent, generation)));
        self.pending.jobs.insert(
            namespace,
            Job {
                roots: ctx.roots.clone(),
                stores: ctx.stores.clone(),
                cwd: ctx.cwd.as_os_str().as_bytes().to_vec(),
                now_ms: ctx.now_ms,
                time_zone: ctx.time_zone.clone(),
                coverage: ctx.coverage,
                coverage_explicit: ctx.coverage_explicit,
                agents: queued,
                exclusions: exclusions.union(ctx.exclusions.clone()),
                clearing: if agents.is_empty() {
                    generation
                } else {
                    clearing
                },
            },
        );
        self.save()
    }

    fn next(&self) -> Option<(String, Job)> {
        self.pending
            .jobs
            .iter()
            .min_by_key(|(_, job)| job.agents.values().min())
            .map(|(namespace, job)| (namespace.clone(), job.clone()))
    }

    /// After a job found the index busy, only clearings that were requested since. The rest waits for
    /// the next worker, but a clearing was promised to a query.
    fn next_beside(&self, tried: &BTreeMap<String, u64>) -> Option<(String, Job)> {
        if tried.is_empty() {
            return self.next();
        }
        self.pending
            .jobs
            .iter()
            .find(|(namespace, job)| {
                job.clearing != 0 && tried.get(*namespace) != Some(&job.clearing)
            })
            .map(|(namespace, job)| (namespace.clone(), job.clone()))
    }

    fn complete(&mut self, namespace: &str, completed: &Job) -> Result<()> {
        if let Some(job) = self.pending.jobs.get_mut(namespace) {
            job.agents
                .retain(|agent, generation| Some(&*generation) != completed.agents.get(agent));
            if job.agents.is_empty()
                && job.exclusions == completed.exclusions
                && job.clearing == completed.clearing
            {
                self.pending.jobs.remove(namespace);
            }
        }
        self.save()
    }
}

/// The caller must be the only process using the index.
pub(super) fn restrict(directory: &Path, exclusions: &Exclusions) -> Result<()> {
    if !lock::check_file(&directory.join(QUEUE))? {
        return Ok(());
    }
    let mut queue = Queue::open(directory, WORKER_WAIT)?;
    for job in queue.pending.jobs.values_mut() {
        job.exclusions = std::mem::take(&mut job.exclusions).union(exclusions.clone());
    }
    queue.save()
}

/// The caller must be the only process using the index. If this fails, the next query with a list
/// clears the index itself once more.
pub(super) fn reset_workers(directory: &Path) {
    if lock::check_file(&directory.join(QUEUE)).unwrap_or(false)
        && let Ok(mut queue) = Queue::open(directory, WORKER_WAIT)
        && std::mem::take(&mut queue.pending.clearing_workers) != 0
    {
        let _ = queue.save();
    }
}

/// Without agents the worker only clears the index of excluded sessions.
pub fn submit(ctx: &Context, agents: &BTreeSet<Agent>) -> Result<Option<File>> {
    let resolved = crate::roots::ResolvedStores::resolve(ctx)?;
    let directory = lock::validate(ctx, &resolved)?;
    let namespace = lock::namespaces(ctx, &resolved)?.context;
    let mut queue = Queue::open(&directory, SUBMIT_WAIT)?;
    queue.submit(namespace, ctx, agents)?;
    lock::exclusive(&directory.join(LEASE), Duration::ZERO)
}

#[derive(Debug)]
pub enum ClearingRequest {
    /// Nobody works on the queue. The caller starts a worker with this lease.
    Start(File),
    Running,
    /// Workers did not get it done. The caller clears the index itself, which shows any error.
    Declined,
}

/// Queues the clearing of dropped sessions, unless earlier workers did not get it done.
pub fn request_clearing(ctx: &Context) -> Result<ClearingRequest> {
    let resolved = crate::roots::ResolvedStores::resolve(ctx)?;
    let directory = lock::validate(ctx, &resolved)?;
    let namespace = lock::namespaces(ctx, &resolved)?.context;
    let mut queue = Queue::open(&directory, REQUEST_WAIT)?;
    let lease = lock::exclusive(&directory.join(LEASE), Duration::ZERO)?;
    if lease.is_some() {
        if queue.pending.clearing_workers >= CLEARING_WORKERS {
            return Ok(ClearingRequest::Declined);
        }
        queue.pending.clearing_workers += 1;
    }
    queue.submit(namespace, ctx, &BTreeSet::new())?;
    Ok(lease.map_or(ClearingRequest::Running, ClearingRequest::Start))
}

/// How patient a worker is with an index that others use.
struct Patience {
    wait: Duration,
    pause: Duration,
    limit: Duration,
}

pub fn run(directory: &Path, lease: &File) -> Result<()> {
    let patience = Patience {
        wait: CLEARING_WAIT,
        pause: CLEARING_PAUSE,
        limit: CLEARING_LIMIT,
    };
    run_within(directory, lease, &patience)
}

fn is_clear(job: &Job, directory: &Path) -> bool {
    lock::Lease::shared(directory, WORKER_WAIT)
        .and_then(|_lease| scrub::standing(&job.exclusions, directory))
        .is_ok_and(|standing| standing == scrub::Standing::Clear)
}

/// How many workers count as started once `job` is done, if that changes.
fn workers_after(job: &Job, clear: bool, failed: bool) -> Option<u32> {
    match (clear, failed) {
        (true, _) => (job.clearing != 0).then_some(0),
        (false, true) => Some(CLEARING_WORKERS),
        (false, false) => None,
    }
}

fn run_within(directory: &Path, lease: &File, patience: &Patience) -> Result<()> {
    let path = directory.join(LEASE);
    if !lock::check_file(&path)? {
        return Err(Error::InvalidArgument(
            "search refresh lease is missing".into(),
        ));
    }
    lock::directory(directory)?;
    let expected = fs::metadata(&path).map_err(|error| lock::io(&path, error))?;
    let actual = lease.metadata().map_err(|error| lock::io(&path, error))?;
    if (expected.dev(), expected.ino()) != (actual.dev(), actual.ino()) {
        return Err(Error::InvalidArgument(
            "search refresh did not inherit its lease".into(),
        ));
    }
    match lease.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(Error::IndexBusy),
        Err(TryLockError::Error(error)) => return Err(lock::io(&path, error)),
    }
    let started = Instant::now();
    let mut completed: Option<(String, Job, Option<u32>)> = None;
    let mut busy: BTreeMap<String, u64> = BTreeMap::new();
    loop {
        let mut queue = Queue::open(directory, WORKER_WAIT)?;
        if let Some((namespace, job, workers)) = completed.take() {
            if let Some(workers) = workers {
                queue.pending.clearing_workers = workers;
            }
            queue.complete(&namespace, &job)?;
        }
        let Some((namespace, job)) = queue.next_beside(&busy) else {
            // Release under the queue lock so a concurrent submitter can elect the next worker.
            return lease.unlock().map_err(|error| lock::io(&path, error));
        };
        drop(queue);
        match job.refresh(directory, &namespace, patience.wait) {
            Ok(JobOutcome::Superseded) => {}
            Err(Error::ExclusionsBusy) if started.elapsed() < patience.limit => {
                std::thread::sleep(patience.pause);
            }
            Err(Error::IndexBusy | Error::ExclusionsBusy) => {
                busy.insert(namespace, job.clearing);
            }
            outcome => {
                let clear = is_clear(&job, directory);
                let workers = workers_after(&job, clear, outcome.is_err());
                completed = Some((namespace, job, workers));
                busy.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_millis(300);

    const fn patience(limit: Duration) -> Patience {
        Patience {
            wait: WAIT,
            pause: Duration::from_millis(5),
            limit,
        }
    }

    fn context(home: &Path, index: &Path) -> Context {
        Context::new(
            crate::resolve_roots(home, &BTreeMap::new()).unwrap(),
            index.into(),
            home.into(),
            0,
            "UTC".into(),
        )
    }

    #[test]
    fn overlapping_jobs_share_one_lease_and_keep_requests_received_during_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let first = context(&directory.path().join("first"), &index);
        let second = context(&directory.path().join("second"), &index);
        let first_namespace = lock::namespaces(
            &first,
            &crate::roots::ResolvedStores::resolve(&first).unwrap(),
        )
        .unwrap()
        .context;
        let second_namespace = lock::namespaces(
            &second,
            &crate::roots::ResolvedStores::resolve(&second).unwrap(),
        )
        .unwrap()
        .context;
        let claude_codex = BTreeSet::from([Agent::Claude, Agent::Codex]);
        let codex_pi = BTreeSet::from([Agent::Codex, Agent::Pi]);
        let droid = BTreeSet::from([Agent::Droid]);
        let lease = submit(&first, &claude_codex).unwrap().unwrap();
        let active = Queue::open(&index, Duration::ZERO).unwrap().next().unwrap();
        assert_eq!(active.0, first_namespace);

        assert!(submit(&first, &codex_pi).unwrap().is_none());
        assert!(submit(&second, &droid).unwrap().is_none());
        let mut queue = Queue::open(&index, Duration::ZERO).unwrap();
        queue.complete(&active.0, &active.1).unwrap();
        assert_eq!(
            queue.pending.jobs[&first_namespace]
                .agents
                .keys()
                .copied()
                .collect::<BTreeSet<_>>(),
            codex_pi
        );
        let other = &queue.pending.jobs[&second_namespace];
        assert_eq!(other.agents.keys().copied().collect::<BTreeSet<_>>(), droid);
        assert_eq!(other.roots, second.roots);
        drop(queue);

        drop(lease);
        let recovered = submit(&second, &droid).unwrap().unwrap();
        assert_eq!(
            Queue::open(&index, Duration::ZERO)
                .unwrap()
                .next()
                .unwrap()
                .0,
            first_namespace
        );
        run(&index, &recovered).unwrap();
        assert!(
            Queue::open(&index, Duration::ZERO)
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn a_job_queued_without_exclusions_is_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        submit(&ctx, &BTreeSet::from([Agent::Claude])).unwrap();
        let queue = index.join(QUEUE);
        let text = fs::read_to_string(&queue).unwrap();
        let exclusions = serde_json::to_string(&Exclusions::default()).unwrap();
        let older = text.replace(&format!(",\"exclusions\":{exclusions}"), "");
        assert_ne!(older, text);
        fs::write(&queue, older).unwrap();
        let queued = Queue::open(&index, Duration::ZERO).unwrap();
        assert!(queued.next().is_none());
    }

    #[test]
    fn forget_adds_its_list_to_queued_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        drop(submit(&ctx, &BTreeSet::from([Agent::Claude])).unwrap());
        let list = br#"{"version": 1, "sessions": ["claude:one"], "paths": []}"#;
        let exclusions = Exclusions::parse(list).unwrap();
        let options = crate::ForgetOptions {
            wait: WORKER_WAIT,
            observer: None,
        };
        let forgotten =
            crate::index::forget(&ctx.with_exclusions(exclusions.clone()), &options).unwrap();
        assert_eq!(forgotten.unrecognized_files, [] as [String; 0]);
        let queue = Queue::open(&index, Duration::ZERO).unwrap();
        assert_eq!(queue.next().unwrap().1.exclusions, exclusions);
    }

    #[test]
    fn a_job_without_agents_indexes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let lease = submit(&ctx, &BTreeSet::new()).unwrap().unwrap();
        run_within(&index, &lease, &patience(WAIT * 12)).unwrap();
        assert!(
            Queue::open(&index, Duration::ZERO)
                .unwrap()
                .next()
                .is_none()
        );
        assert!(super::super::schema::existing(&index).unwrap().is_none());
    }

    #[test]
    fn a_list_cannot_join_a_job_that_waits_to_write() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let agents = BTreeSet::from([Agent::Claude]);
        let lease = submit(&ctx, &agents).unwrap().unwrap();
        run_within(&index, &lease, &patience(WAIT * 12)).unwrap();
        submit(&ctx, &agents).unwrap();
        let alone = |wait| lock::exclusive(&index.join(lock::LIFECYCLE), wait).unwrap();
        let writer = lock::exclusive(&index.join(lock::WRITER), WAIT).unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                run_within(
                    &index,
                    &lease,
                    &Patience {
                        wait: lock::WAIT,
                        ..patience(WAIT)
                    },
                )
                .unwrap();
            });
            while alone(Duration::ZERO).is_some() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(alone(WAIT * 2).is_none());
            drop(writer);
            worker.join().unwrap();
        });
    }

    #[test]
    fn a_clearing_requested_while_the_worker_ends_one_stays_queued() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let _lease = request_clearing(&ctx).unwrap();
        let taken = Queue::open(&index, Duration::ZERO).unwrap().next().unwrap();
        assert!(matches!(
            request_clearing(&ctx).unwrap(),
            ClearingRequest::Running
        ));
        let mut queue = Queue::open(&index, Duration::ZERO).unwrap();
        queue.complete(&taken.0, &taken.1).unwrap();
        let (namespace, again) = queue.next().unwrap();
        queue.complete(&namespace, &again).unwrap();
        assert!(queue.next().is_none());
    }

    #[test]
    fn workers_that_do_not_finish_are_not_replaced_for_ever() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let start = || matches!(request_clearing(&ctx).unwrap(), ClearingRequest::Start(_));
        assert_eq!(
            [start(), start(), start(), start()],
            [true, true, true, false]
        );
        reset_workers(&index);
        assert!(start());
    }

    #[test]
    fn only_a_clear_index_resets_the_worker_count() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let job = || Queue::open(&index, WAIT).unwrap().next().unwrap().1;
        submit(&ctx, &BTreeSet::from([Agent::Claude])).unwrap();
        let refresh = job();
        request_clearing(&ctx).unwrap();
        let clearing = job();
        let cases = [
            ("cleared", &clearing, true, false, Some(0)),
            ("cleared, then failed", &clearing, true, true, Some(0)),
            ("failed", &clearing, false, true, Some(CLEARING_WORKERS)),
            ("refresh without a list", &refresh, true, false, None),
            ("drops of another list left", &refresh, false, false, None),
        ];
        let found =
            cases.map(|(name, job, clear, failed, _)| (name, workers_after(job, clear, failed)));
        assert_eq!(found, cases.map(|(name, .., workers)| (name, workers)));
    }

    #[test]
    fn a_worker_that_found_the_index_busy_serves_later_requests_only() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let _lease = request_clearing(&ctx).unwrap();
        let queue = || Queue::open(&index, Duration::ZERO).unwrap();
        let (namespace, job) = queue().next().unwrap();
        let tried = BTreeMap::from([(namespace, job.clearing)]);
        assert!(queue().next_beside(&tried).is_none());
        submit(&ctx, &BTreeSet::from([Agent::Claude])).unwrap();
        assert!(queue().next_beside(&tried).is_none());
        request_clearing(&ctx).unwrap();
        assert!(queue().next_beside(&tried).is_some());
    }

    #[test]
    fn a_worker_keeps_trying_to_clear_a_busy_index() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let list = br#"{"version": 1, "sessions": ["claude:one"], "paths": []}"#;
        let exclusions = Exclusions::parse(list).unwrap();
        let ctx = context(directory.path(), &index).with_exclusions(exclusions.clone());
        let ClearingRequest::Start(lease) = request_clearing(&ctx).unwrap() else {
            panic!("a worker runs already");
        };
        let reader = lock::lock_file(&index.join(lock::LIFECYCLE)).unwrap();
        reader.lock_shared().unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| run_within(&index, &lease, &patience(WAIT * 12)));
            std::thread::sleep(WAIT * 3);
            assert!(!worker.is_finished());
            reader.unlock().unwrap();
            worker.join().unwrap().unwrap();
        });
        let standing = scrub::standing(&exclusions, &index).unwrap();
        assert_eq!(standing, scrub::Standing::Clear);
    }

    #[test]
    fn a_list_that_arrives_while_the_worker_clears_stays_queued() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let listing = |id: &str| {
            let list = serde_json::json!({"version": 1, "sessions": [id], "paths": []});
            Exclusions::parse(list.to_string().as_bytes()).unwrap()
        };
        let (one, two) = (listing("claude:one"), listing("claude:two"));
        let submit_for = |list: &Exclusions| {
            submit(&ctx.clone().with_exclusions(list.clone()), &BTreeSet::new()).unwrap()
        };
        let _lease = submit_for(&one);
        let taken = Queue::open(&index, Duration::ZERO).unwrap().next().unwrap();
        submit_for(&two);
        let mut queue = Queue::open(&index, Duration::ZERO).unwrap();
        queue.complete(&taken.0, &taken.1).unwrap();
        assert_eq!(queue.next().unwrap().1.exclusions, one.union(two));
    }

    #[test]
    fn exclusions_reach_jobs_that_were_queued_without_them() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("index");
        let ctx = context(directory.path(), &index);
        let exclusions = |id: &str| {
            let list = serde_json::json!({"version": 1, "sessions": [id], "paths": []});
            Exclusions::parse(list.to_string().as_bytes()).unwrap()
        };
        let namespace =
            lock::namespaces(&ctx, &crate::roots::ResolvedStores::resolve(&ctx).unwrap())
                .unwrap()
                .context;
        let agents = BTreeSet::from([Agent::Claude]);
        let queued = || {
            Queue::open(&index, Duration::ZERO)
                .unwrap()
                .next()
                .unwrap()
                .1
        };

        let lease = submit(&ctx, &agents).unwrap().unwrap();
        let taken = queued();
        assert!(taken.current(&index, &namespace).unwrap());
        restrict(&index, &exclusions("claude:one")).unwrap();
        assert!(taken.refresh(&index, &namespace, WAIT).unwrap() == JobOutcome::Superseded);
        assert_eq!(queued().exclusions, exclusions("claude:one"));

        let second = ctx.with_exclusions(exclusions("claude:two"));
        assert!(submit(&second, &agents).unwrap().is_none());
        assert_eq!(
            queued().exclusions,
            exclusions("claude:one").union(exclusions("claude:two"))
        );

        let reader = File::open(index.join("lifecycle.lock")).unwrap();
        reader.lock_shared().unwrap();
        run_within(&index, &lease, &patience(Duration::ZERO)).unwrap();
        assert_eq!(queued().agents.len(), 1);
        reader.unlock().unwrap();
        run_within(&index, &lease, &patience(WAIT * 12)).unwrap();
        assert!(
            Queue::open(&index, Duration::ZERO)
                .unwrap()
                .next()
                .is_none()
        );
    }
}
