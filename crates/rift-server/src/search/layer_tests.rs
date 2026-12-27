//! Symbol searches of a linked worktree served over its main checkout's index.

use rift_protocol::read::SearchParams;
use serde_json::{Value, json};

use super::StoreAnswer;
use crate::overlay_fixture::{LinkedWorktree, TREES};
use crate::read::ReadService;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn declared(service: &ReadService, query: &str) -> TestResult<Vec<Value>> {
    let params: SearchParams =
        serde_json::from_value(json!({"query": query, "target": "symbol", "max_results": 50}))?;
    let answer = service.search(&params, &StoreAnswer::identifier_only())?;
    let hits = answer.results.iter().map(serde_json::to_value);
    Ok(hits.collect::<Result<_, _>>()?)
}

/// `alpha`, `kept` and `held` lie in files every worktree shares with main, `edited` and
/// `added` in the file one of them changes.
#[test]
fn a_symbol_search_of_an_overlay_answers_the_declarations_of_both_layers() -> TestResult {
    for (tree, edits) in TREES {
        let worktree = LinkedWorktree::new(edits)?;
        let (layered, whole) = (worktree.overlay()?, worktree.whole()?);
        for query in ["alpha", "kept", "held", "edited", "added"] {
            let expected = declared(&whole, query)?;
            let absent = query == "added" && *tree != "a changed file";
            assert_eq!(expected.is_empty(), absent, "{tree}: {query}");
            assert_eq!(declared(&layered, query)?, expected, "{tree}: {query}");
        }
    }
    Ok(())
}
