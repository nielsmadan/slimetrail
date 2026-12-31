use slimetrail::{
    Agent, Context, Result,
    index::search_refresh::{self, ClearingRequest},
};
use std::{
    collections::BTreeSet,
    fs::File,
    os::{fd::AsFd, unix::process::CommandExt},
    path::Path,
    process::{Command, Stdio},
};

pub(super) fn schedule(ctx: &Context, agents: &BTreeSet<Agent>) {
    if let Ok(Some(lease)) = search_refresh::submit(ctx, agents) {
        start(ctx, lease);
    }
}

/// Returns whether a worker clears the index.
pub(super) fn clear(ctx: &Context) -> bool {
    match search_refresh::request_clearing(ctx) {
        Ok(ClearingRequest::Running) => true,
        Ok(ClearingRequest::Start(lease)) => start(ctx, lease),
        Ok(ClearingRequest::Declined) | Err(_) => false,
    }
}

fn start(ctx: &Context, lease: File) -> bool {
    std::env::current_exe().is_ok_and(|exe| {
        Command::new(exe)
            .arg("refresh-search-index")
            .arg(&ctx.index_dir)
            .process_group(0)
            .stdin(Stdio::from(lease))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    })
}

pub(super) fn run(directory: &Path) -> Result<()> {
    let lease = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(super::output_error)?;
    search_refresh::run(directory, &File::from(lease))
}
