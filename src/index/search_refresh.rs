use super::{COVERAGE_REBUILD_PENDING, IndexSession, REFRESH_IN_PROGRESS, lock};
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
    time::Duration,
};

pub(super) const LEASE: &str = "search-refresh.lock";
pub(super) const QUEUE_LOCK: &str = "search-refresh-queue.lock";
pub(super) const QUEUE: &str = "search-refresh-queue.json";
const SUBMIT_WAIT: Duration = Duration::from_millis(100);
const WORKER_WAIT: Duration = Duration::from_secs(5);
/// Outlasts a query that is clearing the index, so that the worker goes on when it is stopped.
const CLEARING_WAIT: Duration = Duration::from_secs(300);

#[derive(Default, Deserialize, Serialize)]
struct Pending {
    generation: u64,
    jobs: BTreeMap<String, Job>,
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
        let (mut queued, exclusions) = self
            .pending
            .jobs
            .remove(&namespace)
            .map_or_else(Default::default, |job| (job.agents, job.exclusions));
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

    fn complete(&mut self, namespace: &str, completed: &Job) -> Result<()> {
        if let Some(job) = self.pending.jobs.get_mut(namespace) {
            job.agents
                .retain(|agent, generation| Some(&*generation) != completed.agents.get(agent));
            if job.agents.is_empty() && job.exclusions == completed.exclusions {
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

/// Without agents the worker only clears the index of excluded sessions.
pub fn submit(ctx: &Context, agents: &BTreeSet<Agent>) -> Result<Option<File>> {
    let resolved = crate::roots::ResolvedStores::resolve(ctx)?;
    let directory = lock::validate(ctx, &resolved)?;
    let namespace = lock::namespaces(ctx, &resolved)?.context;
    let mut queue = Queue::open(&directory, SUBMIT_WAIT)?;
    queue.submit(namespace, ctx, agents)?;
    lock::exclusive(&directory.join(LEASE), Duration::ZERO)
}

pub fn run(directory: &Path, lease: &File) -> Result<()> {
    run_within(directory, lease, CLEARING_WAIT)
}

fn run_within(directory: &Path, lease: &File, clearing: Duration) -> Result<()> {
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
    let mut completed: Option<(String, Job)> = None;
    let mut retry_later = false;
    loop {
        let mut queue = Queue::open(directory, WORKER_WAIT)?;
        if let Some((namespace, job)) = completed.take() {
            queue.complete(&namespace, &job)?;
        }
        let Some((namespace, job)) = queue.next().filter(|_| !retry_later) else {
            // Release under the queue lock so a concurrent submitter can elect the next worker.
            return lease.unlock().map_err(|error| lock::io(&path, error));
        };
        drop(queue);
        match job.refresh(directory, &namespace, clearing) {
            Ok(JobOutcome::Superseded) => {}
            Err(Error::IndexBusy | Error::ExclusionsBusy) => retry_later = true,
            _ => completed = Some((namespace, job)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_millis(300);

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
        run_within(&index, &lease, WAIT).unwrap();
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
        run_within(&index, &lease, WAIT).unwrap();
        submit(&ctx, &agents).unwrap();
        let alone = |wait| lock::exclusive(&index.join(lock::LIFECYCLE), wait).unwrap();
        let writer = lock::exclusive(&index.join(lock::WRITER), WAIT).unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| run_within(&index, &lease, lock::WAIT).unwrap());
            while alone(Duration::ZERO).is_some() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(alone(WAIT * 2).is_none());
            drop(writer);
            worker.join().unwrap();
        });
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
        run_within(&index, &lease, WAIT).unwrap();
        assert_eq!(queued().agents.len(), 1);
        reader.unlock().unwrap();
        run_within(&index, &lease, WAIT).unwrap();
        assert!(
            Queue::open(&index, Duration::ZERO)
                .unwrap()
                .next()
                .is_none()
        );
    }
}
