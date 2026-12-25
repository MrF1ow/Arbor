//! A database made by the real Python indexer opens here and gives the hits its own rows say, and
//! a search from here leaves it as the indexer can use it again.
//!
//! The worker is the real one (`reindex` through the bridge, under a scratch `HOME` with
//! stand-ins for the provider CLIs); `reindex` starts no provider CLI, which the stand-ins would
//! show.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use arbor_core::db::db_path;
use arbor_core::db::with_connection;
use arbor_core::python::PythonBridge;
use arbor_core::search::search_documents;
use arbor_core::ApiError;
use common::fds::open_descriptors_of;
use common::real::{Home, COURSE};
use common::{assert_library_is_scratch, capture_log};

const PROMPT: Duration = Duration::from_secs(120);

#[test]
fn a_database_made_by_the_real_indexer_gives_the_hits_its_rows_say_and_can_be_reindexed() {
    let home = Home::new();
    let library = home.library();
    assert_library_is_scratch(&home.scratch, &library.root);
    let bridge = PythonBridge::for_test(&home.home).without_serve();
    let indexed = bridge
        .run_json(&["reindex".into(), "--root".into(), library.root()], PROMPT)
        .expect("the indexer runs");
    assert!(indexed["documents"].as_u64().unwrap() >= 1, "{indexed}");

    let log = capture_log().0;
    // Every row the indexer wrote, read straight from its table.
    let rows: BTreeSet<(String, String, String)> = with_connection(&library.root, &log, |conn| {
        let mut stmt = conn
            .prepare("SELECT course, path, title FROM search_index")
            .map_err(|e| ApiError::io(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| ApiError::io(e.to_string()))?;
        Ok(rows.map(|r| r.unwrap()).collect())
    })
    .unwrap();
    assert!(
        rows.iter()
            .any(|(course, path, _)| course == COURSE && path.ends_with("digests/x.md")),
        "the digest was not indexed: {rows:?}"
    );

    // The digest's title is "Lecture": the search finds that row, with the indexer's own path.
    let hits = search_documents(&library.root, &log, "Lecture", 20).unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].course, COURSE);
    assert_eq!(hits[0].kind, "digest");
    assert_eq!(hits[0].title, "Lecture");
    assert!(rows.iter().any(|(_, path, _)| *path == hits[0].path));
    assert_eq!(hits[0].item_id, None);

    // The indexer, a second process, writes the same file: the next search sees the rebuilt rows.
    bridge
        .run_json(&["reindex".into(), "--root".into(), library.root()], PROMPT)
        .expect("the indexer runs again");
    let again = search_documents(&library.root, &log, "Lecture", 20).unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(open_descriptors_of(&db_path(&library.root)), 0);
    assert!(home.cli_calls().is_empty(), "{:?}", home.cli_calls());
}
