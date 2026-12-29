//! The text of a flows answer.
//!
//! ```text
//! flow 1 (2 hops):
//! context: worktree=. (main worktree)
//!
//! rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17
//! ↳ calls | rift://symbol/rust/example_project/config#load_config | src/config.rs:11
//! ↳ calls | rift://symbol/rust/example_project/config#parse_config | src/config.rs:21
//! ```
//!
//! Each flow opens with a numbered title that counts its hops and the context line, then an
//! empty line and its steps from the left margin. The first step is its address and place. Each
//! further step leads with `↳` and the kind of the edge that reaches it; the kinds, addresses
//! and places of one flow's hops are aligned in columns, the start line is not. A place is the path and
//! line of the step's declaration. A blank line separates two flows.
//!
//! An answer without a flow names the requested pair. When calls the walk met have several
//! possible targets, one sentence per calling symbol says so.

use rift_protocol::mcp_flows::{CandidateFlow, CandidateFlowStep, FlowEndpoint, SeveralTargets};

use super::layout;
use crate::output::text::{TextError, TextWriter, visible};

/// Label of a hop whose edge kind the answer does not name.
const UNNAMED_EDGE: &str = "edge";
/// Mark that leads each hop.
const HOP_MARK: &str = "↳";
/// Separator between the cells of the start line.
const CELL_SEPARATOR: &str = " | ";

/// Writes flow `number`: its title, the context line, an empty line, then its steps.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn flow(
    out: &mut TextWriter,
    number: usize,
    context: Option<&rift_protocol::context::AnswerContext>,
    flow: &CandidateFlow,
) -> Result<(), TextError> {
    let hops = flow.steps.len().saturating_sub(1);
    layout::element(
        out,
        &format!("flow {number} ({}):", layout::counted(hops, "hop")),
        &layout::context_label(context),
    )?;
    let Some((start, hops)) = flow.steps.split_first() else {
        return Ok(());
    };
    let mut cells = vec![start.symbol.as_str().to_owned()];
    cells.extend(place(start));
    out.raw_line(0, &visible(&cells.join(CELL_SEPARATOR)))?;
    let rows = hops
        .iter()
        .map(|step| {
            let kind = step
                .kind
                .as_ref()
                .map_or(UNNAMED_EDGE, |kind| kind.0.as_str());
            vec![
                Some(format!("{HOP_MARK} {kind}")),
                Some(step.symbol.as_str().to_owned()),
                place(step),
            ]
        })
        .collect::<Vec<_>>();
    for line in layout::aligned_rows(&rows) {
        out.raw_line(0, &line)?;
    }
    Ok(())
}

/// `path:line` of the step's declaration, the path alone without a line, or nothing. A
/// declaration in a release adds `in release`.
fn place(step: &CandidateFlowStep) -> Option<String> {
    let path = step.path.as_ref()?;
    let place = match step.line {
        Some(line) => format!("{}:{line}", path.0),
        None => path.0.clone(),
    };
    Some(match &step.release {
        Some(release) => format!("{place} in {release}"),
        None => place,
    })
}

/// The title of an answer without a flow: the requested pair, and the page when it lies past
/// the last. A page past the last flow counts the flows there are.
pub(super) fn no_flow(
    (from, to): (&str, &str),
    total: Option<u64>,
    (page, pages): (u64, Option<u64>),
) -> String {
    let past = layout::past_end(page, pages.unwrap_or(0));
    match total {
        Some(total) if total > 0 => format!("0 flows of {total} from {from} to {to}{past}"),
        _ => format!("no flow from {from} to {to}{past}"),
    }
}

/// Writes the sentence for each symbol whose calls have several possible targets.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn several_targets(
    out: &mut TextWriter,
    several: &[SeveralTargets],
) -> Result<(), TextError> {
    for SeveralTargets { symbol, calls } in several {
        let verb = if *calls == 1 { "has" } else { "have" };
        out.raw_line(
            0,
            &format!(
                "{} in {} {verb} several possible targets. Read its edges to see them.",
                layout::counted(*calls, "call"),
                symbol.as_str()
            ),
        )?;
    }
    Ok(())
}

/// The text of one requested endpoint: its address, or its symbol address and source.
pub(super) fn endpoint(endpoint: &FlowEndpoint) -> String {
    match endpoint {
        FlowEndpoint::Symbol(symbol) => symbol.as_str().to_owned(),
        FlowEndpoint::Source(source) => source.to_string(),
        FlowEndpoint::Selection(selection) => match &selection.source {
            Some(source) => format!("{} {source}", selection.fqdn.as_str()),
            None => selection.fqdn.as_str().to_owned(),
        },
    }
}
