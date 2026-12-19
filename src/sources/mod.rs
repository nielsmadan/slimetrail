pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod devin;
pub mod droid;
pub mod jsonl;
pub mod opencode;
pub mod pi;
pub mod sqlite;
mod state;
pub(crate) mod value;

pub use state::*;

use crate::{Agent, Context, Entry, Result, SessionKey};
use std::path::Path;

pub(crate) fn derive_title(
    session: &mut crate::Session,
    role: &str,
    kind: crate::Kind,
    text: &str,
) {
    if session.title.is_none() && role == "user" && kind == crate::Kind::Message {
        session.title = Some(
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(120)
                .collect(),
        );
        session.title_origin = Some(crate::TitleOrigin::Derived);
    }
}

pub(crate) fn under_subagents(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == "subagents")
}

pub trait Source {
    fn agent(&self) -> Agent;
    fn discover(&self, ctx: &Context, previous: &DiscoveryCache) -> Result<Discovery>;
    fn locate(&self, ctx: &Context, _key: &SessionKey) -> Result<Discovery> {
        self.discover(ctx, &DiscoveryCache::default())
    }
    fn parse(
        &self,
        raw: &RawSession,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<ParsedSession>;
    fn transcript<'a>(&self, _raw: &'a RawSession) -> Option<&'a Path> {
        None
    }
    fn drifted(&self, _raw: &RawSession) -> bool {
        false
    }
}

pub fn registry(ctx: &Context) -> Vec<Box<dyn Source>> {
    registry_at(ctx, None)
}

pub fn source_for(ctx: &Context, agent: Agent) -> Option<Box<dyn Source>> {
    source_at(ctx, None, agent)
}

pub(crate) const fn reads_databases(agent: Agent) -> bool {
    match agent {
        Agent::Antigravity | Agent::Cursor | Agent::Devin | Agent::Opencode => true,
        Agent::Claude | Agent::Codex | Agent::Droid | Agent::Pi => false,
    }
}

pub(crate) fn source_at(
    ctx: &Context,
    staging: Option<&Path>,
    agent: Agent,
) -> Option<Box<dyn Source>> {
    registry_at(ctx, staging)
        .into_iter()
        .find(|source| source.agent() == agent)
}

pub(crate) fn registry_in(ctx: &Context, staging: &Path) -> Vec<Box<dyn Source>> {
    registry_at(ctx, Some(staging))
}

fn registry_at(ctx: &Context, staging: Option<&Path>) -> Vec<Box<dyn Source>> {
    let antigravity = staging.map_or_else(
        || antigravity::Antigravity::new(ctx),
        |path| antigravity::Antigravity::with_staging(ctx, path),
    );
    let cursor = staging.map_or_else(
        || cursor::Cursor::new(ctx),
        |path| cursor::Cursor::with_staging(ctx, path),
    );
    let devin = staging.map_or_else(|| devin::Devin::new(ctx), devin::Devin::with_staging);
    let opencode = staging.map_or_else(
        || opencode::Opencode::new(ctx),
        opencode::Opencode::with_staging,
    );
    vec![
        Box::new(antigravity),
        Box::new(claude::Claude::new(ctx)),
        Box::new(codex::Codex::new(ctx)),
        Box::new(cursor),
        Box::new(devin),
        Box::new(droid::Droid::new(ctx)),
        Box::new(opencode),
        Box::new(pi::Pi::new(ctx)),
    ]
}
