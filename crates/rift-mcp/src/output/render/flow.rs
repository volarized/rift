//! The lines of one flow: a numbered title that counts its hops, the context line of the
//! answer and one empty line, then each step in call order from the left margin.
//!
//! The first step is one line. Each further step is one line led by `↳ [kind]`, the wire name of
//! the kind of the edge that leads to it from the step before, or `↳ [edge]` when the answer
//! names no kind for that edge.

use super::layout;
use crate::output::text::{TextError, TextWriter, visible};

/// Label of a hop whose edge kind the answer does not name.
const UNNAMED_EDGE: &str = "edge";

/// Writes flow `number` read in `context` from `first` through `hops`, each hop the kind of the
/// edge that reaches a step, when known, and that step.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn chain<'a, I>(
    out: &mut TextWriter,
    number: usize,
    context: Option<&rift_protocol::context::AnswerContext>,
    first: &str,
    hops: I,
) -> Result<(), TextError>
where
    I: ExactSizeIterator<Item = (Option<&'a str>, &'a str)>,
{
    layout::element(
        out,
        &format!("flow {number} ({}):", layout::counted(hops.len(), "hop")),
        &layout::context_label(context),
    )?;
    out.raw_line(0, &visible(first))?;
    for (kind, step) in hops {
        let kind = kind.unwrap_or(UNNAMED_EDGE);
        out.raw_line(0, &visible(&format!("↳ [{kind}] {step}")))?;
    }
    Ok(())
}

/// Writes candidate flow `number`: each step is its symbol, then its source when the answer
/// names one.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn candidate(
    out: &mut TextWriter,
    number: usize,
    context: Option<&rift_protocol::context::AnswerContext>,
    flow: &rift_protocol::mcp_flows::CandidateFlow,
) -> Result<(), TextError> {
    let labels = flow
        .steps
        .iter()
        .map(|step| match &step.source {
            Some(source) => format!("{} {source}", step.symbol.as_str()),
            None => step.symbol.as_str().to_owned(),
        })
        .collect::<Vec<_>>();
    let Some((first, rest)) = labels.split_first() else {
        return Ok(());
    };
    let hops = flow.steps.iter().skip(1).zip(rest).map(|(step, label)| {
        (
            step.kind.as_ref().map(|kind| kind.0.as_str()),
            label.as_str(),
        )
    });
    chain(out, number, context, first, hops)
}

/// The text of one requested endpoint: its address, or its symbol address and source.
pub(super) fn endpoint(endpoint: &rift_protocol::mcp_flows::FlowEndpoint) -> String {
    use rift_protocol::mcp_flows::FlowEndpoint;
    match endpoint {
        FlowEndpoint::Symbol(symbol) => symbol.as_str().to_owned(),
        FlowEndpoint::Source(source) => source.to_string(),
        FlowEndpoint::Selection(selection) => match &selection.source {
            Some(source) => format!("{} {source}", selection.fqdn.as_str()),
            None => selection.fqdn.as_str().to_owned(),
        },
    }
}
