use slimetrail::{Agent, Context, Result, index::search_refresh};
use std::{
    collections::BTreeSet,
    fs::File,
    os::{fd::AsFd, unix::process::CommandExt},
    path::Path,
    process::{Command, Stdio},
};

pub(super) fn schedule(ctx: &Context, agents: &BTreeSet<Agent>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(Some(lease)) = search_refresh::submit(ctx, agents) else {
        return;
    };
    let _ = Command::new(exe)
        .arg("refresh-search-index")
        .arg(&ctx.index_dir)
        .process_group(0)
        .stdin(Stdio::from(lease))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

pub(super) fn run(directory: &Path) -> Result<()> {
    let lease = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(super::output_error)?;
    search_refresh::run(directory, &File::from(lease))
}
