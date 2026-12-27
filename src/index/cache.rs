use crate::{
    AppendState, Fingerprint, SessionKey,
    sources::{DiscoveryLookup, KnownSource, PrefixCheck},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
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
