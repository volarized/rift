//! The opening line of an answer that cannot establish presence or absence.

use rift_protocol::symbol_read::SymbolUnavailableReason;

pub(crate) const INDEXING_MESSAGE: &str =
    "Indexing in progress, please try again in several seconds.";

/// The opening line of an unavailable answer.
pub(super) fn line(reason: SymbolUnavailableReason) -> String {
    match reason {
        SymbolUnavailableReason::IndexPreparing => INDEXING_MESSAGE.to_owned(),
        SymbolUnavailableReason::NoResultsFound => "unavailable | no_results_found".to_owned(),
        _ => format!("unavailable | {reason:?}"),
    }
}
