pub mod config;
pub mod dto;
pub mod error;
pub mod exclude;
pub mod index;
mod model;
mod paths;
pub mod roots;

pub use config::{CodexStore, Stores};
pub use error::{Error, Result};
pub use exclude::Exclusions;
pub use model::*;
pub use roots::resolve_roots;
pub mod api;
mod hex;
mod read;
mod search;
pub use slugline::sources;
#[cfg(test)]
mod testing;
mod timeline;
pub use api::{
    entries, forget, forget_check, read, refresh, search, search_each, sessions, tail, tail_with,
    timeline,
};
pub(crate) use index::{CachedSource, DiscoveryCache, SourceState};
#[cfg(test)]
use sources::PrivateSnapshot;
pub(crate) use sources::{AppendState, Discovery, Fingerprint, ParsedSession, RawSession};
