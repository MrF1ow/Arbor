//! The search group: the full-text index of a library.
//!
//! A search opens its own connection to the library's database and closes it before it returns.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::api::paths;
use crate::api::{call, typed, REINDEX_KNOWLEDGE, SEARCH_KNOWLEDGE};
use crate::error::ApiError;
use crate::python::rules::worker_deadline;
use crate::search::search_documents;
pub use crate::search::SearchHit;
use crate::Core;

/// How many hits a search gives when it is not asked for a number.
pub const DEFAULT_LIMIT: u32 = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchKnowledgeArgs {
    pub root: String,
    pub query: String,
    pub limit: Option<u32>,
}

/// The best hits for `query` in the library, as one phrase over title and body. A query of
/// nothing, or of nothing but spaces and `"`, has none and opens nothing.
///
/// Errors: `Io` with the database's own text when it is corrupt or locked.
pub fn search_knowledge(
    core: &Core,
    args: SearchKnowledgeArgs,
) -> Result<Vec<SearchHit>, ApiError> {
    call(core, &SEARCH_KNOWLEDGE, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        search_documents(
            &root,
            core.log(),
            &args.query,
            args.limit.unwrap_or(DEFAULT_LIMIT),
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReindexKnowledgeArgs {
    pub root: String,
}

/// What the indexer did.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Reindexed {
    /// How many documents each class has in the index now.
    pub indexed_courses: BTreeMap<String, u64>,
    /// All of them.
    pub documents: u64,
}

/// Builds the index again, with the worker.
pub fn reindex_knowledge(core: &Core, args: ReindexKnowledgeArgs) -> Result<Reindexed, ApiError> {
    call(core, &REINDEX_KNOWLEDGE, args, |core, args| {
        let root = paths::existing_library(&args.root)?;
        // The worker opens the database, not Core: so the check that `with_connection` makes for
        // every connection of Core's own is made here, before the worker is asked.
        crate::db::stays_inside(&root)?;
        paths::worker_may_index(&root)?;
        let sub = vec![
            "reindex".to_string(),
            "--root".to_string(),
            root.to_string_lossy().into_owned(),
        ];
        typed(core.bridge().run_json(&sub, worker_deadline(&sub))?)
    })
}
