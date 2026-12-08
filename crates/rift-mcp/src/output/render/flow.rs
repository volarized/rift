//! The lines of one flow: a numbered title that counts its hops, then each step in call order.
//!
//! The first step is one entry. Each further step is one entry led by `↳ [kind]`, the wire name of
//! the kind of the edge that leads to it from the step before, or `↳ [edge]` when the answer
//! names no kind for that edge.

use rift_protocol::read::EdgeKind;

use super::layout;
use crate::output::text::{TextError, TextWriter};

/// Label of a hop whose edge kind the answer does not name.
const UNNAMED_EDGE: &str = "edge";

/// Writes flow `number` from `first` through `hops`, each hop the kind of the edge that reaches a
/// step, when known, and that step.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn chain<'a, I>(
    out: &mut TextWriter,
    number: usize,
    first: &str,
    hops: I,
) -> Result<(), TextError>
where
    I: ExactSizeIterator<Item = (Option<EdgeKind>, &'a str)>,
{
    out.raw_line(
        0,
        &format!("flow {number} ({}):", layout::counted(hops.len(), "hop")),
    )?;
    layout::entry(out, 0, first)?;
    for (kind, step) in hops {
        let kind = kind.as_ref().map_or(UNNAMED_EDGE, AsRef::as_ref);
        layout::entry(out, 0, &format!("↳ [{kind}] {step}"))?;
    }
    Ok(())
}
