use super::{COVERAGE_REBUILD_PENDING, IndexSession, REFRESH_IN_PROGRESS, lock};
use crate::{Agent, Context, Coverage, Error, RefreshOptions, Result, Roots, Timestamp};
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

const LEASE: &str = "search-refresh.lock";
const SUBMIT_WAIT: Duration = Duration::from_millis(100);
const WORKER_WAIT: Duration = Duration::from_secs(5);

#[derive(Default, Deserialize, Serialize)]
struct Pending {
    generation: u64,
    jobs: BTreeMap<String, Job>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Job {
    roots: Roots,
    cwd: Vec<u8>,
    now_ms: Timestamp,
    time_zone: String,
    coverage: Coverage,
    coverage_explicit: bool,
    agents: BTreeMap<Agent, u64>,
}

impl Job {
    fn refresh(&self, directory: &Path) -> Result<()> {
        let cwd = OsString::from_vec(self.cwd.clone()).into();
        let context = Context::new(
            self.roots.clone(),
            directory.into(),
            cwd,
            self.now_ms,
            self.time_zone.clone(),
        )
        .with_coverage(self.coverage, self.coverage_explicit);
        let agents = self.agents.keys().copied().collect();
        let outcome = IndexSession::open_with_timeout(&context, WORKER_WAIT)?.refresh(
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
        Ok(())
    }
}

struct Queue {
    path: PathBuf,
    pending: Pending,
    _lock: File,
}

impl Queue {
    fn open(directory: &Path, timeout: Duration) -> Result<Self> {
        let lock = lock::exclusive(&directory.join("search-refresh-queue.lock"), timeout)?
            .ok_or(Error::IndexBusy)?;
        let path = directory.join("search-refresh-queue.json");
        let pending = if lock::check_file(&path)? {
            serde_json::from_slice(&fs::read(&path).map_err(|error| lock::io(&path, error))?)?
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
        let mut queued = self
            .pending
            .jobs
            .remove(&namespace)
            .map_or_else(BTreeMap::new, |job| job.agents);
        queued.extend(agents.iter().map(|&agent| (agent, generation)));
        self.pending.jobs.insert(
            namespace,
            Job {
                roots: ctx.roots.clone(),
                cwd: ctx.cwd.as_os_str().as_bytes().to_vec(),
                now_ms: ctx.now_ms,
                time_zone: ctx.time_zone.clone(),
                coverage: ctx.coverage,
                coverage_explicit: ctx.coverage_explicit,
                agents: queued,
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
            if job.agents.is_empty() {
                self.pending.jobs.remove(namespace);
            }
        }
        self.save()
    }
}

pub fn submit(ctx: &Context, agents: &BTreeSet<Agent>) -> Result<Option<File>> {
    if agents.is_empty() {
        return Ok(None);
    }
    let directory = lock::validate(ctx)?;
    let (namespace, _) = lock::namespace(ctx)?;
    let mut queue = Queue::open(&directory, SUBMIT_WAIT)?;
    queue.submit(namespace, ctx, agents)?;
    lock::exclusive(&directory.join(LEASE), Duration::ZERO)
}

pub fn run(directory: &Path, lease: &File) -> Result<()> {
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
        match job.refresh(directory) {
            Err(Error::IndexBusy) => retry_later = true,
            _ => completed = Some((namespace, job)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (first_namespace, _) = lock::namespace(&first).unwrap();
        let (second_namespace, _) = lock::namespace(&second).unwrap();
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
}
