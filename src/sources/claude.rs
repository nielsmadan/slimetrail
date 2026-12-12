use super::{
    Source,
    jsonl::{self, FileReader},
};
use crate::{
    Agent, Context, Discovery, DiscoveryCache, Entry, ParsedSession, RawSession, Result, SessionKey,
};
use std::path::Path;

pub struct Claude(FileReader);

impl Claude {
    pub fn new(ctx: &Context) -> Self {
        Self(FileReader::new(Agent::Claude, ctx))
    }
}

impl Source for Claude {
    fn agent(&self) -> Agent {
        Agent::Claude
    }
    fn discover(&self, ctx: &Context, previous: &DiscoveryCache) -> Result<Discovery> {
        self.0.discover(ctx, previous)
    }
    fn locate(&self, ctx: &Context, key: &SessionKey) -> Result<Discovery> {
        self.0.locate(ctx, key)
    }
    fn parse(
        &self,
        raw: &RawSession,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<ParsedSession> {
        self.0.parse(raw, emit)
    }
    fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
        jsonl::transcript(raw)
    }
    fn drifted(&self, raw: &RawSession) -> bool {
        jsonl::drifted(raw)
    }
}
