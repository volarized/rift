//! Text of a failed tool call. Machine metadata stays with the result.

use rift_protocol::error::{ErrorCause, ErrorCode, ErrorData, LimitEvidence};
use rift_protocol::read::{Diagnostic, DiagnosticContext};

use super::facts::wire_name;
use crate::output::text::{TextError, TextWriter, visible};

/// Prefix of the source unit of a project file a diagnostic span names; the text writes the
/// project path after it.
/// Writes one actionable failure with any accompanying evidence.
pub(super) fn answer(out: &mut TextWriter, error: &ErrorData) -> Result<(), TextError> {
    head_line(out, "error", error.code)?;
    // A message that lists choices, such as the worktrees a context may name, prints one
    // line per row; each line keeps its own control characters visible.
    if !error.message.is_empty() {
        for line in error.message.split('\n') {
            out.raw_line(0, &visible(line))?;
        }
    }
    if let Some(LimitEvidence {
        field,
        limit,
        required,
    }) = &error.limit
    {
        out.raw_line(
            0,
            &visible(&format!("limit {field}: {required} over {limit}")),
        )?;
    }
    for context in &error.diagnostics {
        out.raw_line(0, &visible(&diagnostic_line(context)?))?;
    }
    for ErrorCause { code, message, .. } in &error.causes {
        head_line(out, "cause", *code)?;
        out.raw_line(0, &visible(message))?;
    }
    Ok(())
}

fn head_line(out: &mut TextWriter, noun: &str, code: ErrorCode) -> Result<(), TextError> {
    let code = wire_name(&code)?.replace('_', " ");
    out.raw_line(0, &format!("{noun} - {code}"))
}

/// `severity[code] file:line:column: message`, each part only when the diagnostic has it.
fn diagnostic_line(context: &DiagnosticContext) -> Result<String, TextError> {
    let DiagnosticContext {
        source: _,
        diagnostic,
        line,
        column,
        excerpt: _,
    } = context;
    let Diagnostic {
        severity,
        code,
        message,
        span,
        related: _,
        tags: _,
        reliability: _,
        continuation: _,
        extensions: _,
        language: _,
    } = diagnostic;
    let code = code.as_ref().map(|code| format!("[{code}]"));
    let place = span.as_ref().map(|span| {
        let unit = span.unit.as_str();
        let positions: Vec<String> = [line, column]
            .into_iter()
            .flatten()
            .map(u64::to_string)
            .collect();
        let at = if positions.is_empty() {
            String::new()
        } else {
            format!(":{}", positions.join(":"))
        };
        format!(" {}{at}", span.unit.local_path().unwrap_or(unit))
    });
    Ok(format!(
        "{}{}{}: {message}",
        wire_name(severity)?,
        code.unwrap_or_default(),
        place.unwrap_or_default()
    ))
}
