/// Lets a test replace a limit.
#[cfg(feature = "test-hooks")]
pub(super) fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

#[cfg(not(feature = "test-hooks"))]
pub(super) const fn number(_: &str) -> Option<u64> {
    None
}

/// Lets a test kill the process at a stage of clearing: `stage` or `stage:count`.
#[cfg(feature = "test-hooks")]
pub(super) fn reached(stage: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let Ok(wanted) = std::env::var("SLIMETRAIL_TEST_KILL_AT") else {
        return;
    };
    let (name, count) = wanted.split_once(':').unwrap_or((&wanted, "1"));
    if name == stage && SEEN.fetch_add(1, Ordering::Relaxed) + 1 == count.parse().unwrap_or(1) {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
}

#[cfg(not(feature = "test-hooks"))]
pub(super) const fn reached(_: &str) {}
