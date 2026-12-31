use super::hooks;
use crate::{
    Agent, Context, Error, Result,
    hex::hex,
    model::SourceRoot,
    paths::{canonical, source_identity},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub(super) struct StoredNamespace {
    pub(super) id: String,
    pub(super) roots_json: String,
}

#[derive(Debug, Clone)]
pub(super) struct Namespaces {
    pub(super) context: String,
    by_agent: BTreeMap<Agent, StoredNamespace>,
}

impl Namespaces {
    pub(super) fn for_agent(&self, agent: Agent) -> &str {
        &self.stored(agent).id
    }

    pub(super) fn stored(&self, agent: Agent) -> &StoredNamespace {
        self.by_agent
            .get(&agent)
            .expect("every Agent::ALL variant has a namespace")
    }

    pub(super) fn metas(&self) -> BTreeMap<&str, &str> {
        self.by_agent
            .values()
            .map(|entry| (entry.id.as_str(), entry.roots_json.as_str()))
            .collect()
    }
}

pub(super) fn io(path: &Path, source: std::io::Error) -> Error {
    Error::Io {
        path: path.into(),
        source,
    }
}

fn legacy_namespace(ctx: &Context) -> Result<StoredNamespace> {
    let mut roots = serde_json::to_value(&ctx.roots)?;
    for value in roots
        .as_object_mut()
        .expect("Roots is an object")
        .values_mut()
    {
        if let Some(path) = value.as_str() {
            *value = serde_json::to_value(source_identity(Path::new(path), &ctx.cwd)?)?;
        }
    }
    let roots_json = serde_json::to_string(&roots)?;
    Ok(StoredNamespace {
        id: hex(Sha256::digest(roots_json.as_bytes())),
        roots_json,
    })
}

pub(super) fn namespaces(
    ctx: &Context,
    resolved: &crate::roots::ResolvedStores,
) -> Result<Namespaces> {
    let legacy = legacy_namespace(ctx)?;
    if ctx.stores.is_empty() {
        let context = legacy.id.clone();
        let by_agent = Agent::ALL
            .into_iter()
            .map(|agent| (agent, legacy.clone()))
            .collect();
        return Ok(Namespaces { context, by_agent });
    }
    let mut by_agent = BTreeMap::new();
    let mut summary = BTreeMap::new();
    for agent in Agent::ALL {
        let entry = if let Some(agent_stores) = resolved.agent(agent) {
            let roots_json = serde_json::to_string(&agent_stores.identity)?;
            StoredNamespace {
                id: hex(Sha256::digest(roots_json.as_bytes())),
                roots_json,
            }
        } else {
            legacy.clone()
        };
        summary.insert(agent, entry.id.clone());
        by_agent.insert(agent, entry);
    }
    let context = hex(Sha256::digest(serde_json::to_vec(&summary)?));
    Ok(Namespaces { context, by_agent })
}

pub(super) fn check_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_file()
                && meta.nlink() == 1
                && meta.permissions().mode() & 0o777 == 0o600 =>
        {
            Ok(true)
        }
        // On Linux, stat can report zero links when another process unlinks the file.
        Ok(meta) if meta.nlink() == 0 => Ok(false),
        Ok(_) => Err(Error::InvalidArgument(
            "index files must be private regular files with mode 0600".into(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io(path, e)),
    }
}

pub(super) fn directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && meta.permissions().mode() & 0o777 == 0o700 => Ok(()),
        Ok(_) => Err(Error::InvalidArgument(
            "index directories must be private directories with mode 0700".into(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent()
                && !parent.exists()
            {
                directory(parent)?;
            }
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => directory(path),
                Err(e) => Err(io(path, e)),
            }
        }
        Err(e) => Err(io(path, e)),
    }
}

pub(super) fn validate(ctx: &Context, resolved: &crate::roots::ResolvedStores) -> Result<PathBuf> {
    validate_destination(ctx, resolved, &ctx.index_dir, "index")
}

pub(super) fn validate_path(
    ctx: &Context,
    resolved: &crate::roots::ResolvedStores,
    destination: &Path,
    label: &str,
) -> Result<PathBuf> {
    if !ctx.cwd.is_absolute() {
        return Err(Error::InvalidArgument(
            "Context.cwd must be absolute".into(),
        ));
    }
    let lexical = if destination.is_absolute() {
        destination.to_path_buf()
    } else {
        ctx.cwd.join(destination)
    };
    if fs::symlink_metadata(&lexical).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(Error::InvalidArgument(format!(
            "{label} directory cannot be a symlink"
        )));
    }
    let index = canonical(&lexical, &ctx.cwd)?;
    for root in resolved.protected_roots(ctx) {
        let paths: Vec<PathBuf> = match root {
            SourceRoot::Directory(path) => vec![path],
            SourceRoot::ParentDirectory(path) => {
                let identity = source_identity(&path, &ctx.cwd)?;
                vec![identity.parent().unwrap_or(&identity).to_path_buf()]
            }
            SourceRoot::FileWithSidecars(path) => crate::sources::sqlite::dependencies(&path),
        };
        for path in paths {
            let root = source_identity(&path, &ctx.cwd)?;
            if index.starts_with(&root) || root.starts_with(&index) {
                return Err(Error::InvalidArgument(format!(
                    "{label} directory overlaps a native source root"
                )));
            }
        }
    }
    Ok(index)
}

pub(super) fn validate_destination(
    ctx: &Context,
    resolved: &crate::roots::ResolvedStores,
    destination: &Path,
    label: &str,
) -> Result<PathBuf> {
    let index = validate_path(ctx, resolved, destination, label)?;
    directory(&index)?;
    Ok(index)
}

pub(super) fn lock_file(path: &Path) -> Result<File> {
    let existed = check_file(path)?;
    if existed {
        OpenOptions::new().read(true).write(true).open(path)
    } else {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                check_file(path)?;
                OpenOptions::new().read(true).write(true).open(path)
            }
            result => result,
        }
    }
    .map_err(|e| io(path, e))
}

enum Mode {
    Exclusive,
    Shared,
}

fn poll(file: &File, path: &Path, mode: &Mode, timeout: Duration) -> Result<bool> {
    let started = Instant::now();
    loop {
        let attempt = match mode {
            Mode::Exclusive => file.try_lock(),
            Mode::Shared => file.try_lock_shared(),
        };
        match attempt {
            Ok(()) => return Ok(true),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < timeout => {
                std::thread::sleep(
                    Duration::from_millis(10).min(timeout.saturating_sub(started.elapsed())),
                );
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
            Err(std::fs::TryLockError::Error(e)) => return Err(io(path, e)),
        }
    }
}

pub(super) fn exclusive(path: &Path, timeout: Duration) -> Result<Option<File>> {
    let file = lock_file(path)?;
    Ok(poll(&file, path, &Mode::Exclusive, timeout)?.then_some(file))
}

pub(super) enum ExistingLock {
    Missing,
    Acquired(File),
    Busy,
}

pub(super) fn try_shared_existing(path: &Path, timeout: Duration) -> Result<ExistingLock> {
    if !check_file(path)? {
        return Ok(ExistingLock::Missing);
    }
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ExistingLock::Missing),
        Err(e) => return Err(io(path, e)),
    };
    if poll(&file, path, &Mode::Shared, timeout)? {
        Ok(ExistingLock::Acquired(file))
    } else {
        Ok(ExistingLock::Busy)
    }
}

pub(super) const LIFECYCLE: &str = "lifecycle.lock";
pub(crate) const WAIT: Duration = Duration::from_secs(60);

pub(crate) fn default_wait() -> Duration {
    hooks::number("SLIMETRAIL_TEST_LOCK_WAIT_MS").map_or(WAIT, Duration::from_millis)
}

pub(super) struct Lease {
    file: File,
}

impl Lease {
    pub(super) fn shared(directory: &Path, timeout: Duration) -> Result<Self> {
        let path = directory.join(LIFECYCLE);
        Self::share(lock_file(&path)?, &path, timeout)
    }

    fn share(file: File, path: &Path, timeout: Duration) -> Result<Self> {
        if poll(&file, path, &Mode::Shared, timeout)? {
            Ok(Self { file })
        } else {
            Err(Error::IndexBusy)
        }
    }

    /// Runs `work` with the lock held exclusively. A timeout returns `None`. The lease is unlocked
    /// afterwards, also after an error.
    pub(super) fn exclusively<T>(
        &self,
        directory: &Path,
        timeout: Duration,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<Option<T>> {
        let path = directory.join(LIFECYCLE);
        self.release(directory)?;
        if !poll(&self.file, &path, &Mode::Exclusive, timeout)? {
            return Ok(None);
        }
        let done = work();
        self.release(directory)?;
        done.map(Some)
    }

    pub(super) fn release(&self, directory: &Path) -> Result<()> {
        self.file
            .unlock()
            .map_err(|e| io(&directory.join(LIFECYCLE), e))
    }

    pub(super) fn resume(&self, directory: &Path, timeout: Duration) -> Result<()> {
        if poll(
            &self.file,
            &directory.join(LIFECYCLE),
            &Mode::Shared,
            timeout,
        )? {
            Ok(())
        } else {
            Err(Error::IndexBusy)
        }
    }

    pub(super) fn acquire(
        directory: &Path,
        timeout: Duration,
        alone: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        let path = directory.join(LIFECYCLE);
        let file = lock_file(&path)?;
        if poll(&file, &path, &Mode::Exclusive, Duration::ZERO)? {
            let cleaned = alone();
            file.unlock().map_err(|e| io(&path, e))?;
            cleaned?;
        }
        Self::share(file, &path, timeout)
    }
}

pub(super) const WRITER: &str = "writer.lock";

pub(super) fn writer(
    directory: &Path,
    timeout: Duration,
    waiting: impl FnOnce(),
) -> Result<Option<File>> {
    let path = directory.join(WRITER);
    let file = lock_file(&path)?;
    if poll(&file, &path, &Mode::Exclusive, Duration::ZERO)? {
        return Ok(Some(file));
    }
    waiting();
    Ok(poll(&file, &path, &Mode::Exclusive, timeout)?.then_some(file))
}

fn private_entry(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| io(path, e))?;
    if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 {
        return Err(Error::InvalidArgument(
            "unsafe index snapshot staging entry".into(),
        ));
    }
    Ok(())
}

fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io(path, e)),
        _ => Ok(()),
    }
}

fn entries(staging: &Path, prefix: &str) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(staging).map_err(|e| io(staging, e))? {
        let entry = entry.map_err(|e| io(staging, e))?;
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

pub(super) fn cleanup(staging: &Path) -> Result<()> {
    directory(staging)?;
    for prefix in ["slugline-snapshot-", "slimetrail-snapshot-", "tmp-"] {
        for path in entries(staging, prefix)? {
            private_entry(&path)?;
            remove_tree(&path)?;
        }
    }
    Ok(())
}

/// The caller must be the only process using the index.
pub(super) fn clear(staging: &Path, own: Option<&Path>) -> Result<()> {
    directory(staging)?;
    for path in entries(staging, "")? {
        if Some(path.as_path()) == own {
            continue;
        }
        private_entry(&path)?;
        remove_tree(&path)?;
    }
    Ok(())
}

pub(super) fn sweep_existing(staging: &Path) -> Result<()> {
    if fs::symlink_metadata(staging).is_ok() {
        directory(staging)?;
        sweep(staging, staging)?;
    }
    Ok(())
}

pub(super) fn sweep(staging: &Path, own: &Path) -> Result<()> {
    sweep_listed(entries(staging, "proc-")?, own)
}

fn sweep_listed(listed: Vec<PathBuf>, own: &Path) -> Result<()> {
    for path in listed {
        if path == own {
            continue;
        }
        match private_entry(&path) {
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            other => other?,
        }
        let owner = path.join(OWNER);
        let file = match check_file(&owner) {
            Ok(true) => match OpenOptions::new().read(true).write(true).open(&owner) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io(&owner, e)),
            },
            Ok(false) => continue,
            Err(e) => return Err(e),
        };
        if poll(&file, &owner, &Mode::Exclusive, Duration::ZERO)? {
            remove_tree(&path)?;
        }
    }
    Ok(())
}

pub(super) fn workspace(staging: &Path) -> Result<tempfile::TempDir> {
    let created = tempfile::Builder::new()
        .prefix("tmp-")
        .rand_bytes(16)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(staging)
        .map_err(|e| io(staging, e))?;
    fs::set_permissions(created.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| io(created.path(), e))?;
    Ok(created)
}

const OWNER: &str = "owner.lock";

pub(super) struct Staging {
    pub(super) path: PathBuf,
    owner: File,
}

impl Staging {
    pub(super) fn create(staging: &Path) -> Result<Self> {
        directory(staging)?;
        let temporary = workspace(staging)?;
        let owner = temporary.path().join(OWNER);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&owner)
            .map_err(|e| io(&owner, e))?;
        if !poll(&file, &owner, &Mode::Exclusive, Duration::ZERO)? {
            return Err(Error::InvalidArgument(
                "new snapshot staging owner lock is already held".into(),
            ));
        }
        let suffix = temporary
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("tmp-"))
            .ok_or_else(|| {
                Error::InvalidArgument("snapshot staging name is not valid UTF-8".into())
            })?
            .to_owned();
        let path = staging.join(format!("proc-{}-{suffix}", std::process::id()));
        let temporary = temporary.keep();
        fs::rename(&temporary, &path).map_err(|e| io(&path, e))?;
        Ok(Self { path, owner: file })
    }

    /// Puts the directory back after another process has cleared it.
    pub(super) fn restore(&mut self, staging: &Path) -> Result<()> {
        if fs::symlink_metadata(&self.path).is_ok() {
            return Ok(());
        }
        let mut fresh = Self::create(staging)?;
        fs::rename(&fresh.path, &self.path).map_err(|e| io(&self.path, e))?;
        std::mem::swap(&mut self.owner, &mut fresh.owner);
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let Ok(entries) = fs::read_dir(&self.path) else {
            return;
        };
        let only_owner = entries
            .filter_map(std::result::Result::ok)
            .all(|entry| entry.file_name() == OWNER);
        if only_owner {
            let _ = fs::remove_file(self.path.join(OWNER));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Staging, clear, sweep, sweep_listed};
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn sweep_skips_a_listed_directory_that_vanished() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let gone = root.join("proc-1-gone");
        let dead = root.join("proc-2-dead");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dead)
            .unwrap();
        std::fs::write(dead.join("owner.lock"), b"").unwrap();
        std::fs::set_permissions(
            dead.join("owner.lock"),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let own = root.join("proc-3-own");
        sweep_listed(vec![gone, dead.clone()], &own).unwrap();
        assert!(!dead.exists());
    }

    #[test]
    fn a_restored_folder_still_belongs_to_its_process() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let mut own = Staging::create(&staging).unwrap();
        clear(&staging, None).unwrap();
        own.restore(&staging).unwrap();
        sweep(&staging, &staging).unwrap();
        assert!(own.path.is_dir());
    }
}
