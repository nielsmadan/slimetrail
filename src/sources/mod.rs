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

use crate::{Agent, Context, Entry, Result, SessionKey, exclude::Guard};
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

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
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
    let readers = readers(ctx, staging);
    if ctx.exclusions.is_empty() {
        return readers;
    }
    readers
        .into_iter()
        .map(|reader| -> Box<dyn Source> {
            Box::new(Guarded {
                reader,
                guard: Guard::of(ctx),
            })
        })
        .collect()
}

/// Drops excluded sessions a reader still found, before anything parses them.
struct Guarded {
    reader: Box<dyn Source>,
    guard: Guard,
}

impl Guarded {
    fn withhold(&self, mut found: Discovery) -> Discovery {
        let count = found.sessions.len();
        found
            .sessions
            .retain(|raw| !self.guard.excludes(&raw.key, &raw.dependencies));
        found.excluded |= found.sessions.len() < count;
        found.matches.add(&self.guard.met());
        found
    }
}

impl Source for Guarded {
    fn agent(&self) -> Agent {
        self.reader.agent()
    }

    fn discover(&self, ctx: &Context, previous: &DiscoveryCache) -> Result<Discovery> {
        self.reader
            .discover(ctx, previous)
            .map(|found| self.withhold(found))
    }

    fn locate(&self, ctx: &Context, key: &SessionKey) -> Result<Discovery> {
        self.reader
            .locate(ctx, key)
            .map(|found| self.withhold(found))
    }

    fn parse(
        &self,
        raw: &RawSession,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<ParsedSession> {
        self.reader.parse(raw, emit)
    }

    fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
        self.reader.transcript(raw)
    }

    fn drifted(&self, raw: &RawSession) -> bool {
        self.reader.drifted(raw)
    }
}

fn readers(ctx: &Context, staging: Option<&Path>) -> Vec<Box<dyn Source>> {
    let antigravity = staging.map_or_else(
        || antigravity::Antigravity::new(ctx),
        |path| antigravity::Antigravity::with_staging(ctx, path),
    );
    let cursor = staging.map_or_else(
        || cursor::Cursor::new(ctx),
        |path| cursor::Cursor::with_staging(ctx, path),
    );
    let devin = staging.map_or_else(
        || devin::Devin::new(ctx),
        |path| devin::Devin::with_staging(ctx, path),
    );
    let opencode = staging.map_or_else(
        || opencode::Opencode::new(ctx),
        |path| opencode::Opencode::with_staging(ctx, path),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Exclusions, testing::context};
    use std::path::PathBuf;

    struct Forgetful;

    impl Source for Forgetful {
        fn agent(&self) -> Agent {
            Agent::Pi
        }

        fn discover(&self, _: &Context, _: &DiscoveryCache) -> Result<Discovery> {
            let sessions = [
                ("listed", "/fixture/a"),
                ("companion", "/fixture/b"),
                ("open", "/fixture/c"),
            ]
            .map(|(id, dependency)| RawSession {
                key: SessionKey {
                    agent: Agent::Pi,
                    id: id.into(),
                },
                source: id.into(),
                dependencies: vec![PathBuf::from(dependency)],
                fingerprint: Fingerprint {
                    signature: String::new(),
                    title_mark: None,
                },
                snapshot: None,
                antigravity_metadata: None,
                resume: None,
            });
            Ok(Discovery {
                sessions: sessions.into(),
                ..Discovery::default()
            })
        }

        fn parse(
            &self,
            _: &RawSession,
            _: &mut dyn FnMut(Entry) -> Result<()>,
        ) -> Result<ParsedSession> {
            unreachable!()
        }
    }

    #[test]
    fn excluded_sessions_a_reader_still_finds_are_dropped() {
        let ctx = context(Path::new("/fixture/home"));
        let list = br#"{"version": 1, "sessions": ["pi:listed"], "paths": ["/fixture/b"]}"#;
        let ctx = ctx.with_exclusions(Exclusions::parse(list).unwrap());
        let reader = Guarded {
            reader: Box::new(Forgetful),
            guard: Guard::of(&ctx),
        };
        let key = SessionKey {
            agent: Agent::Pi,
            id: "open".into(),
        };
        for found in [
            reader.discover(&ctx, &DiscoveryCache::default()).unwrap(),
            reader.locate(&ctx, &key).unwrap(),
        ] {
            assert!(found.excluded);
            let kept: Vec<_> = found.sessions.into_iter().map(|raw| raw.key).collect();
            assert_eq!(kept, std::slice::from_ref(&key));
        }
    }
}
