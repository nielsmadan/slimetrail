use crate::{
    AppendState, Fingerprint, SessionKey,
    sources::{ConversationLinks, DiscoveryLookup, KnownSource, PrefixCheck},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
};
pub(super) struct Resume {
    pub state: AppendState,
    pub check: PrefixCheck,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "Stored once per source; the shared interface keeps AppendState inline"
)]
pub enum SourceState {
    Append(AppendState),
    Content { sha256: String },
    PartialAntigravity { reader: u32 },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSource {
    pub key: SessionKey,
    pub dependencies: Vec<PathBuf>,
    pub fingerprint: Fingerprint,
    pub state: Option<SourceState>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryCache {
    pub by_source: BTreeMap<String, CachedSource>,
    pub verify: bool,
}

impl DiscoveryLookup for DiscoveryCache {
    fn known(&self, source: &str) -> Option<KnownSource> {
        self.by_source.get(source).map(|cached| KnownSource {
            key: cached.key.clone(),
            dependencies: cached.dependencies.clone(),
            fingerprint: cached.fingerprint.clone(),
        })
    }
    fn reuse_snapshot(&self, source: &str, candidate: &KnownSource) -> bool {
        self.by_source.get(source).is_some_and(|cached| {
            cached.key == candidate.key
                && cached.dependencies == candidate.dependencies
                && cached.fingerprint == candidate.fingerprint
        })
    }
    fn wants_content_verify(&self) -> bool {
        self.verify
    }
    fn verify_content(&self, source: &str, content_hash: &str) -> bool {
        matches!(self.by_source.get(source).and_then(|cached|cached.state.as_ref()),Some(SourceState::Content{sha256}) if sha256==content_hash)
    }
}

/// A `DiscoveryCache` together with the stored conversation links.
pub(super) struct Lookup<'a> {
    cache: &'a DiscoveryCache,
    links: &'a BTreeMap<PathBuf, ConversationLinks>,
    new: Option<RefCell<Vec<ConversationLinks>>>,
}

impl<'a> Lookup<'a> {
    pub(super) const fn new(
        cache: &'a DiscoveryCache,
        links: &'a BTreeMap<PathBuf, ConversationLinks>,
    ) -> Self {
        Self {
            cache,
            links,
            new: None,
        }
    }

    pub(super) fn collecting(self) -> Self {
        Self {
            new: Some(RefCell::default()),
            ..self
        }
    }

    pub(super) fn into_new_links(self) -> Vec<ConversationLinks> {
        self.new.map(RefCell::into_inner).unwrap_or_default()
    }
}

impl DiscoveryLookup for Lookup<'_> {
    fn known(&self, source: &str) -> Option<KnownSource> {
        self.cache.known(source)
    }
    fn reuse_snapshot(&self, source: &str, candidate: &KnownSource) -> bool {
        self.cache.reuse_snapshot(source, candidate)
    }
    fn wants_content_verify(&self) -> bool {
        self.cache.wants_content_verify()
    }
    fn verify_content(&self, source: &str, content_hash: &str) -> bool {
        self.cache.verify_content(source, content_hash)
    }
    fn known_links(&self, database: &Path) -> Option<ConversationLinks> {
        self.links.get(database).cloned()
    }
    fn wants_links(&self) -> bool {
        self.new.is_some()
    }
    fn save_links(&self, links: ConversationLinks) {
        if let Some(new) = &self.new {
            new.borrow_mut().push(links);
        }
    }
}
