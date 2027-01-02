//! Package service contexts forwarded to the repository request plan.
use rift_protocol::context::ReadContext;
tokio::task_local! {
    /// The package context the producer of one service reads; `None` for the search of
    /// another project beside it, which does not know the worktree the context names.
    pub(super) static PRODUCER_CONTEXT: Option<String>;
    /// The checkout the server chose for the service being read.
    pub(super) static SELECTED_CONTEXT: std::cell::RefCell<Option<rift_protocol::context::AnswerContext>>;
}

pub(super) fn written_context(context: &ReadContext, lacks_worktree: bool) -> String {
    let value = context.value();
    if lacks_worktree && context.package().is_some() {
        value
            .split_once('&')
            .map_or_else(|| value.clone(), |(_, rest)| rest.to_owned())
    } else {
        value
    }
}
