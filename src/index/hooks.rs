/// Lets a test replace a limit.
#[cfg(feature = "test-hooks")]
pub(super) fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

#[cfg(not(feature = "test-hooks"))]
pub(super) const fn number(_: &str) -> Option<u64> {
    None
}

/// Lets a test hold the process at a stage, as `stage:path`, for as long as the file exists. A file
/// with `.held` added to its name shows that it stands there.
#[cfg(feature = "test-hooks")]
fn hold(stage: &str) {
    let wanted = std::env::var("SLIMETRAIL_TEST_HOLD_AT").unwrap_or_default();
    if let Some((_, file)) = wanted.split_once(':').filter(|(name, _)| *name == stage) {
        let _ = std::fs::write(format!("{file}.held"), "");
        let started = std::time::Instant::now();
        while std::path::Path::new(file).exists() {
            assert!(started.elapsed().as_secs() < 60, "still held at {stage}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// Lets a test kill the process at a stage of a refresh or a clearing: `stage` or `stage:count`.
#[cfg(feature = "test-hooks")]
pub(super) fn reached(stage: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN: AtomicU64 = AtomicU64::new(0);
    hold(stage);
    let Ok(wanted) = std::env::var("SLIMETRAIL_TEST_KILL_AT") else {
        return;
    };
    if let Ok(ppid) = std::env::var("SLIMETRAIL_TEST_KILL_PPID") {
        let actual = rustix::process::getppid().map_or(0, |pid| pid.as_raw_nonzero().get());
        if ppid.parse::<i32>().ok() != Some(actual) {
            return;
        }
    }
    let (name, count) = wanted.split_once(':').unwrap_or((&wanted, "1"));
    if name == stage && SEEN.fetch_add(1, Ordering::Relaxed) + 1 == count.parse().unwrap_or(1) {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
}

#[cfg(not(feature = "test-hooks"))]
pub(super) const fn reached(_: &str) {}
