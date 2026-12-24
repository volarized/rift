//! Checks of the compact text of a tool result against its structured content.
//!
//! The text is a curated layout that leaves the normal state implicit, so [`layout`] checks
//! what the layout promises for each tool: `search`, `symbols`, `edges`, and `flows`. The layout
//! rules live in `crates/rift-mcp/src/output/render.rs` and `render/*.rs`.

mod layout;

use std::fmt::Write as _;

use rmcp::model::CallToolResult;
use unicode_width::UnicodeWidthStr as _;

use layout::Tool;

/// Name of the tool whose answer the layout check handles first.
const SEARCH_TOOL: &str = "search";
/// Name of the tool whose answer the layout check handles second.
const SYMBOLS_TOOL: &str = "symbols";
/// Name of the tool whose answer the layout check handles fourth.
const EDGES_TOOL: &str = "edges";
/// Name of the tool whose answer the layout check handles fifth.
const FLOWS_TOOL: &str = "flows";

/// Panics unless the text of a successful `tool` result states what its form promises.
///
/// # Panics
///
/// Panics with the JSON path of the first fact the text does not state, and the text.
pub(crate) fn assert_text_states(tool: &str, result: &CallToolResult) {
    if let Err(failure) = text_states(tool, result) {
        panic!("{tool}: {failure}");
    }
}

/// The check behind [`assert_text_states`], returning the failure instead of panicking.
///
/// The failure names the JSON path of the missing fact and prints the text.
fn text_states(tool: &str, result: &CallToolResult) -> Result<(), String> {
    let [block] = result.content.as_slice() else {
        return Err(format!(
            "content must be one block, got {:?}",
            result.content
        ));
    };
    let text = block
        .as_text()
        .map(|text| text.text.as_str())
        .ok_or("the content block must be text")?;
    let structured = result
        .structured_content
        .as_ref()
        .ok_or("the result must carry structured content")?;
    let verdict = match tool {
        SEARCH_TOOL
            if structured.get("answer").is_some() || structured["outcome"] == "unavailable" =>
        {
            query_text_states(text, structured)
        }
        SEARCH_TOOL => layout::text_states(Tool::Search, text, structured),
        SYMBOLS_TOOL => symbols_text_states(text, structured),
        EDGES_TOOL => edges_text_states(text, structured),
        FLOWS_TOOL => flows_text_states(text, structured),
        "change" => change_text_states(text, structured),
        other => Err(format!("no text check for the tool `{other}`")),
    };
    verdict.map_err(|failure| format!("{failure}\n--- text ---\n{text}"))
}

/// The context line under the first line of each element, when the answer names a context:
/// `context: <value>`, with ` (main worktree)` after a value that names the main worktree.
fn context_line(structured: &serde_json::Value) -> Result<Option<String>, String> {
    let Some(context) = structured.get("context") else {
        return Ok(None);
    };
    let value = context["value"].as_str().ok_or("$.context.value")?;
    let value =
        rift_protocol::context::ReadContext::parse(value).map_err(|error| error.to_string())?;
    Ok(Some(format!("context: {value}")))
}

/// Takes the context line and the empty line under an element's first line from `lines`.
fn element_context(
    lines: &mut std::str::Lines<'_>,
    context: Option<&str>,
    element: &str,
) -> Result<(), String> {
    if let Some(context) = context
        && (lines.next() != Some(context) || lines.next() != Some(""))
    {
        return Err(format!(
            "missing `{context}` and an empty line under `{element}`"
        ));
    }
    Ok(())
}

fn change_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let changes = structured["changes"].as_array().ok_or("$.changes")?;
    let mut lines = text.lines();
    let noun = if changes.len() == 1 {
        "result"
    } else {
        "results"
    };
    let mut title = format!("{} {noun}", changes.len());
    let page = structured["pagination"]["page"]
        .as_u64()
        .ok_or("$.pagination.page")?;
    let pages = structured["pagination"]["pages"]
        .as_u64()
        .ok_or("$.pagination.pages")?;
    if pages > 1 || page != 1 {
        let total = structured["pagination"]["total"]
            .as_u64()
            .ok_or("$.pagination.total")?;
        write!(title, " | page {page}/{pages}, total {total} results")
            .map_err(|error| error.to_string())?;
    }
    if lines.next() != Some(title.as_str()) {
        return Err("change count or page differs from structured output".to_owned());
    }
    // The contexts the comparison read, one `label: value` line each, then an empty line.
    let mut named = false;
    for label in ["from", "to"] {
        let Some(context) = structured.get(label) else {
            continue;
        };
        let value = context["value"]
            .as_str()
            .ok_or_else(|| format!("$.{label}.value"))?;
        let value =
            rift_protocol::context::ReadContext::parse(value).map_err(|error| error.to_string())?;
        let line = format!("{label}: {value}");
        if lines.next() != Some(line.as_str()) {
            return Err(format!("missing `{line}`"));
        }
        named = true;
    }
    if named && !matches!(lines.next(), Some("") | None) {
        return Err("missing the empty line under the contexts".to_owned());
    }
    for change in changes {
        let line = lines.next().ok_or("missing contribution change")?;
        let rendered: serde_json::Value =
            serde_json::from_str(line).map_err(|error| error.to_string())?;
        if &rendered != change {
            return Err("contribution change differs from structured output".to_owned());
        }
    }
    if lines.next().is_some() {
        return Err("unexpected contribution change".to_owned());
    }
    Ok(())
}

/// Checks a `flows` answer: each flow opens its numbered block counting its hops, lists its first
/// step, then each further step led by `↳` and the exact kind of the edge that reaches it, each
/// step followed by the path and line of its declaration when the answer names them.
fn flows_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let context = context_line(structured)?;
    let mut lines = text.lines();
    for (index, flow) in structured["flows"]
        .as_array()
        .ok_or("$.flows")?
        .iter()
        .enumerate()
    {
        let steps = flow["steps"].as_array().ok_or("$.flows[].steps")?;
        let hops = steps.len().saturating_sub(1);
        let plural = if hops == 1 { "" } else { "s" };
        let title = format!("flow {} ({hops} hop{plural}):", index + 1);
        if !lines.any(|line| line == title) {
            return Err(format!("missing `{title}`"));
        }
        element_context(&mut lines, context.as_deref(), &title)?;
        for step in steps {
            let symbol = step["symbol"].as_str().ok_or("$.flows[].steps[].symbol")?;
            let mut cells = Vec::with_capacity(3);
            if let Some(kind) = step.get("kind") {
                let kind = kind.as_str().ok_or("$.flows[].steps[].kind")?;
                cells.push(format!("↳ {kind}"));
            }
            cells.push(symbol.to_owned());
            if let Some(path) = step.get("path").and_then(serde_json::Value::as_str) {
                cells.push(match step.get("line").and_then(serde_json::Value::as_u64) {
                    Some(line) => format!("{path}:{line}"),
                    None => path.to_owned(),
                });
            }
            let line_text = cells.join(" | ");
            if !lines.any(|line| line.trim() == line_text) {
                return Err(format!("missing the step `{line_text}` of `{title}`"));
            }
        }
    }
    Ok(())
}

/// Checks an `edges` answer: each entry opens with its address, and each candidate lists
/// its sources, then each edge as `kind | from | to` with
/// every occurrence of that edge below it.
fn edges_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let entries = structured["symbols"].as_array().ok_or("$.symbols")?;
    let mut lines = text.lines().map(str::trim);
    for entry in entries {
        let id = entry["fqdn"].as_str().ok_or("$.symbols[].fqdn")?;
        if !lines.any(|line| line == id) {
            return Err(format!("missing the block of {id}"));
        }
        let candidates = entry["candidates"]
            .as_array()
            .ok_or("$.symbols[].candidates")?;
        for candidate in candidates {
            for source in candidate["sources"]
                .as_array()
                .ok_or("$.candidates[].sources")?
            {
                let source = source.as_str().ok_or("$.candidates[].sources[]")?;
                if !lines.any(|line| line == source) {
                    return Err(format!("missing the source `{source}` of {id}"));
                }
            }
            for edge in candidate["edges"].as_array().into_iter().flatten() {
                let from = edge["from_symbol"]
                    .as_str()
                    .or_else(|| edge["from"].as_str())
                    .ok_or("$.edges[].from")?;
                let line = format!(
                    "{} | {from} | {}",
                    edge["kind"].as_str().ok_or("$.edges[].kind")?,
                    edge["to"].as_str().ok_or("$.edges[].to")?
                );
                if !lines.any(|text| text.starts_with(&line)) {
                    return Err(format!("missing the edge `{line}` of {id}"));
                }
                for occurrence in edge["entries"].as_array().ok_or("$.edges[].entries")? {
                    let place = match occurrence["range"].as_object() {
                        Some(range) => format!("{}-{}", range["start"], range["end"]),
                        None => occurrence["source"]
                            .as_str()
                            .ok_or("$.entries[].source")?
                            .to_owned(),
                    };
                    if !lines.any(|text| text.starts_with(&place)) {
                        return Err(format!("missing the occurrence `{place}` of {id}"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Checks each public address, candidate source and requested metadata in result order.
fn symbols_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let entries = structured["symbols"].as_array().ok_or("$.symbols")?;
    let mut lines = text.lines();
    for entry in entries {
        let address = entry["fqdn"].as_str().ok_or("$.symbols[].fqdn")?;
        if !lines.any(|line| line == address) {
            return Err(format!("missing the block of {address}"));
        }
        canonical_text_states(text, entry)?;
    }
    Ok(())
}

/// Checks source addresses, language and metadata, including fileless sources.
fn canonical_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    token(text, &structured["fqdn"], "$.fqdn")?;
    if structured.get("warnings").is_some() {
        return Err("symbol diagnostics in the response".into());
    }
    if structured["outcome"] == "unavailable" {
        if !structured["reason"].is_string()
            || (!text.contains("unavailable") && !text.contains("Indexing in progress,"))
        {
            return Err("missing typed symbol unavailability".into());
        }
        return Ok(());
    }
    let candidates = structured["candidates"].as_array().ok_or("$.candidates")?;
    for candidate in candidates {
        if let Some(binding) = candidate["binding"].as_object() {
            for (key, value) in binding {
                token(text, value, key)?;
            }
        }
        for source in candidate["sources"]
            .as_array()
            .ok_or("$.candidates[].sources")?
        {
            token(text, &source["uri"], "$.candidates[].sources[].uri")?;
            token(
                text,
                &source["language"],
                "$.candidates[].sources[].language",
            )?;
            for signature in source["signatures"].as_array().into_iter().flatten() {
                source_lines(text, &signature["display"], "\t\t")?;
            }
            for block in source["documentation"].as_array().into_iter().flatten() {
                source_lines(text, &block["text"], "\t\t")?;
            }
        }
    }
    Ok(())
}

fn token(text: &str, value: &serde_json::Value, at: &str) -> Result<(), String> {
    let value = value.as_str().ok_or_else(|| at.to_owned())?;
    if !text.contains(value) {
        return Err(format!("{at}: missing {value}"));
    }
    Ok(())
}

fn source_lines(text: &str, value: &serde_json::Value, indent: &str) -> Result<(), String> {
    let source = value.as_str().ok_or("source string")?;
    for line in source.lines() {
        if !text.lines().any(|actual| {
            actual.strip_prefix(indent) == Some(line) || (line.is_empty() && actual.is_empty())
        }) {
            return Err(format!("original source line: {line}"));
        }
    }
    Ok(())
}

fn query_continuation_text(text: &str, _structured: &serde_json::Value) -> Result<(), String> {
    let continuations: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("next query | "))
        .collect();
    if !continuations.is_empty() {
        return Err("query continuation differs".into());
    }
    Ok(())
}

fn query_term(
    term: &serde_json::Value,
    blank_width: usize,
    column: Option<&str>,
) -> Result<String, String> {
    let value = term["value"].as_str().ok_or("query term value")?;
    let quoted = |value: &str| serde_json::to_string(value).map_err(|error| error.to_string());
    match term["type"].as_str() {
        Some("iri") => Ok(query_iri(value)),
        Some("blank_node") => {
            let mut display = format!(
                "_:{}",
                &value[..value.ceil_char_boundary(blank_width.max(12))]
            );
            if let Some(providers) = term["providers"]
                .as_array()
                .filter(|values| !values.is_empty())
            {
                let providers = providers
                    .iter()
                    .map(|value| value.as_str().ok_or("query provider"))
                    .collect::<Result<Vec<_>, _>>()?;
                display.push_str(" (providers: ");
                display.push_str(&providers.join(", "));
                display.push(')');
            }
            Ok(display)
        }
        Some("language_literal") => Ok(format!(
            "{}@{}",
            quoted(value)?,
            term["language"].as_str().ok_or("term language")?
        )),
        Some("literal") => {
            let datatype = term["datatype"].as_str().ok_or("term datatype")?;
            match datatype {
                "http://www.w3.org/2001/XMLSchema#string"
                    if column == Some("revision")
                        && rift_protocol::revision::is_commit_id(value) =>
                {
                    quoted(&value[..8])
                }
                "http://www.w3.org/2001/XMLSchema#string" => quoted(value),
                "http://www.w3.org/2001/XMLSchema#integer" if value.parse::<i128>().is_ok() => {
                    Ok(value.to_owned())
                }
                "http://www.w3.org/2001/XMLSchema#boolean" if matches!(value, "true" | "false") => {
                    Ok(value.to_owned())
                }
                _ => Ok(format!("{}^^{}", quoted(value)?, query_iri(datatype))),
            }
        }
        _ => Err("unknown RDF term".into()),
    }
}

fn query_iri(value: &str) -> String {
    for (namespace, prefix) in [
        ("urn:rift:vocabulary:", ":"),
        ("http://www.w3.org/2001/XMLSchema#", "xsd:"),
        ("http://www.w3.org/1999/02/22-rdf-syntax-ns#", "rdf:"),
        ("http://www.w3.org/2000/01/rdf-schema#", "rdfs:"),
    ] {
        if let Some(local) = value.strip_prefix(namespace) {
            return format!("{prefix}{local}");
        }
    }
    format!("<{value}>")
}

fn query_cells(line: Option<&str>) -> Result<Vec<String>, String> {
    let body = line
        .and_then(|line| line.strip_prefix("| "))
        .and_then(|line| line.strip_suffix(" |"))
        .ok_or("query table row")?;
    Ok(body
        .split(" | ")
        .map(|cell| cell.trim_ascii().to_owned())
        .collect())
}

/// Aligned column boundaries distinguish a literal pipe in a cell from a separator.
fn aligned_query_cells(line: Option<&str>, widths: &[usize]) -> Option<Vec<String>> {
    let mut body = line?.strip_prefix("| ")?;
    let mut cells = Vec::with_capacity(widths.len());
    for width in widths {
        let (separator, _) = body
            .match_indices(" |")
            .find(|(index, _)| body[..*index].width() == *width)?;
        cells.push(body[..separator].trim_ascii().to_owned());
        let tail = &body[separator..];
        body = if tail == " |" {
            ""
        } else {
            tail.strip_prefix(" | ")?
        };
    }
    body.is_empty().then_some(cells)
}

fn query_rdf_row<'a>(
    line: Option<&str>,
    widths: &[usize],
    terms: impl IntoIterator<Item = (Option<&'a str>, Option<&'a serde_json::Value>)>,
) -> Result<(), String> {
    let cells = aligned_query_cells(line, widths).map_or_else(|| query_cells(line), Ok)?;
    let mut cells = cells.iter();
    for (column, term) in terms {
        let actual = cells.next().ok_or("missing query cell")?;
        let blank_width = actual
            .strip_prefix("_:")
            .and_then(|label| label.split_ascii_whitespace().next())
            .map_or(12, str::len);
        let expected = term.map_or_else(
            || Ok(String::new()),
            |term| query_term(term, blank_width, column),
        )?;
        if *actual != expected {
            return Err(format!(
                "query cell differs: expected {expected}, got {actual}"
            ));
        }
    }
    if cells.next().is_some() {
        return Err("unexpected query cell".into());
    }
    Ok(())
}

fn query_heading(
    lines: &mut std::str::Lines<'_>,
    structured: &serde_json::Value,
) -> Result<bool, String> {
    let answer = &structured["answer"];
    let rows = match answer["result"].as_str() {
        Some("boolean") => 1,
        Some("bindings") => answer["bindings"].as_array().ok_or("binding rows")?.len() as u64,
        Some("graph") => answer["triples"].as_array().ok_or("query triples")?.len() as u64,
        _ => return Err("unknown query result".into()),
    };
    let (total, page, pages, offset) = if let Some(pagination) = structured.get("pagination") {
        let page = pagination["page"].as_u64().ok_or("query page")?;
        let size = pagination["max_results"]
            .as_u64()
            .ok_or("query results per page")?;
        (
            pagination["total"].as_u64().ok_or("query total")?,
            page,
            pagination["pages"].as_u64().ok_or("query total pages")?,
            page.saturating_sub(1).saturating_mul(size),
        )
    } else {
        (rows, 1, 1, 0)
    };
    let context = context_line(structured)?;
    if total == 0 {
        let report =
            "No results were found. Please check the query examples to build it correctly.";
        if lines.next() != Some(report) {
            return Err("empty query report differs".into());
        }
        element_context(lines, context.as_deref(), report)?;
        if lines.next().is_some() {
            return Err("empty query report differs".into());
        }
        return Ok(false);
    }
    let range = match rows {
        0 => format!("0 rows of {total}"),
        1 if total == 1 => "row 1".to_owned(),
        1 => format!("row {} of {total}", offset.saturating_add(1)),
        _ => format!(
            "rows {}-{} of {total}",
            offset.saturating_add(1),
            offset.saturating_add(rows)
        ),
    };
    let heading = format!("{range} | page {page}/{pages}");
    if lines.next() != Some(heading.as_str()) {
        return Err("query heading differs".into());
    }
    if context.is_some() {
        element_context(lines, context.as_deref(), &heading)?;
    } else if lines.next() != Some("") {
        return Err("query heading differs".into());
    }
    Ok(true)
}

fn query_columns(
    lines: &mut std::str::Lines<'_>,
    headers: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<usize>, String> {
    let found = query_cells(lines.next())?;
    let expected = headers
        .into_iter()
        .map(|header| header.as_ref().to_owned())
        .collect::<Vec<_>>();
    let divider = query_cells(lines.next())?;
    if found != expected
        || divider.len() != found.len()
        || divider
            .iter()
            .any(|cell| cell.len() < 3 || !cell.bytes().all(|byte| byte == b'-'))
    {
        return Err("query table header differs".into());
    }
    Ok(divider.iter().map(String::len).collect())
}

fn bindings_text(
    answer: &serde_json::Value,
    lines: &mut std::str::Lines<'_>,
) -> Result<(), String> {
    let variables = answer["variables"]
        .as_array()
        .ok_or("query variables")?
        .iter()
        .map(|value| value.as_str().ok_or("query variable"))
        .collect::<Result<Vec<_>, _>>()?;
    let rows = answer["bindings"].as_array().ok_or("binding rows")?;
    if variables.is_empty() {
        let widths = query_columns(lines, ["result"])?;
        for _ in rows {
            query_rdf_row(lines.next(), &widths, [(None, None)])?;
        }
    } else {
        let widths = query_columns(lines, variables.iter().map(|name| format!("?{name}")))?;
        for row in rows {
            query_rdf_row(
                lines.next(),
                &widths,
                variables.iter().map(|name| (Some(*name), row.get(*name))),
            )?;
        }
    }
    Ok(())
}

fn query_table(lines: &mut std::str::Lines<'_>, answer: &serde_json::Value) -> Result<(), String> {
    match answer["result"].as_str() {
        Some("bindings") => bindings_text(answer, lines)?,
        Some("boolean") => {
            query_columns(lines, ["result"])?;
            let value = answer["value"].as_bool().ok_or("query boolean value")?;
            if query_cells(lines.next())? != [value.to_string()] {
                return Err("query boolean differs".into());
            }
        }
        Some("graph") => {
            let columns = ["subject", "predicate", "object"];
            let widths = query_columns(lines, columns)?;
            for triple in answer["triples"].as_array().ok_or("query triples")? {
                query_rdf_row(
                    lines.next(),
                    &widths,
                    columns.map(|column| (None, triple.get(column))),
                )?;
            }
        }
        _ => return Err("unknown query result".into()),
    }
    if lines.next().is_some() {
        return Err("text after the query table".into());
    }
    Ok(())
}

fn query_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    if structured["outcome"] == "unavailable" {
        if !text.contains("unavailable") {
            return Err("missing unavailable outcome".into());
        }
    } else {
        let mut lines = text.lines();
        if query_heading(&mut lines, structured)? {
            query_table(&mut lines, &structured["answer"])?;
        }
    }
    query_continuation_text(text, structured)?;
    if text.lines().any(|line| line.starts_with("view ")) {
        return Err("routine view in query text".into());
    }
    if structured.get("warnings").is_some()
        || text.lines().any(|line| line.starts_with("warning | "))
    {
        return Err("read warnings belong in the logs".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rmcp::model::ContentBlock;
    use serde_json::{Value, json};

    use super::*;

    const ASK_TRUE: &str = concat!(
        "row 1 | page 1/1\n\n",
        "| result |\n| ------ |\n| true   |\n",
    );

    /// A successful result holding `text` and `structured`.
    fn result_of(text: &str, structured: Value) -> CallToolResult {
        let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
        result.structured_content = Some(structured);
        result
    }

    #[test]
    fn query_provider_sets_are_present_in_text_only_when_projected() {
        let answer = json!({
            "answer": {"result": "bindings", "variables": ["edge"], "bindings": [{
                "edge": {"type": "blank_node", "value": "edge", "providers": ["engine", "lsp", "static"]}
            }]},
            "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1}
        });
        let text = concat!(
            "row 1 | page 1/1\n\n",
            "| ?edge                                   |\n| --------------------------------------- |\n| _:edge (providers: engine, lsp, static) |\n",
        );
        let included = result_of(text, answer.clone());
        assert_eq!(text_states(SEARCH_TOOL, &included), Ok(()));
        let missing = result_of(
            &text.replace(" (providers: engine, lsp, static)", ""),
            answer,
        );
        assert!(text_states(SEARCH_TOOL, &missing).is_err());
    }

    #[test]
    fn canonical_declaration_source_keeps_two_layout_tabs_and_original_bytes() {
        let source = json!("pub fn beacon() {\n\tlet original = 1;\n\n}\n");
        let text = "\t\tpub fn beacon() {\n\t\t\tlet original = 1;\n\n\t\t}\n";
        assert_eq!(source_lines(text, &source, "\t\t"), Ok(()));
        assert!(source_lines(&text.replace("original", "changed"), &source, "\t\t").is_err());
        assert!(source_lines(&text.replacen("\t\tpub", "\tpub", 1), &source, "\t\t").is_err());
    }

    #[test]
    fn a_result_without_structured_content_or_text_is_refused() {
        let no_structured =
            CallToolResult::success(vec![ContentBlock::text("0 syntax elements\n")]);
        let no_content = CallToolResult::success(Vec::new());
        assert!(text_states(SYMBOLS_TOOL, &no_structured).is_err());
        assert!(text_states(SYMBOLS_TOOL, &no_content).is_err());
    }

    #[test]
    fn a_non_text_block_is_refused() {
        let mut result = CallToolResult::success(vec![ContentBlock::image("AAAA", "image/png")]);
        result.structured_content = Some(json!({ "kinds": [], "source": [] }));
        assert!(text_states(SYMBOLS_TOOL, &result).is_err());
    }

    #[test]
    fn each_tool_takes_its_layout_check_and_an_unknown_tool_is_refused() {
        let search = result_of(
            "0 results\n",
            json!({
                "results": [],
                "pagination": {"page": 1, "pages": 0, "max_results": 10, "total": 0}
            }),
        );
        assert_eq!(text_states(SEARCH_TOOL, &search), Ok(()));
        assert!(text_states("other", &search).is_err());
        assert!(text_states(SYMBOLS_TOOL, &search).is_err());
        assert!(text_states(EDGES_TOOL, &search).is_err());
        let syntax_elements = result_of(
            "rift://symbol/rust/app#beacon\n",
            json!({"symbols": [{
                "fqdn": "rift://symbol/rust/app#beacon", "candidates": []
            }]}),
        );
        assert_eq!(text_states(SYMBOLS_TOOL, &syntax_elements), Ok(()));
        let answer = result_of(
            ASK_TRUE,
            json!({
                "answer": { "result": "boolean", "value": true }
            }),
        );
        assert!(text_states(SYMBOLS_TOOL, &answer).is_err());
        assert_eq!(text_states(SEARCH_TOOL, &answer), Ok(()));
    }

    #[test]
    fn query_text_omits_routine_view_metadata() {
        let structured = json!({
            "answer": { "result": "boolean", "value": true },
            "view": { "id": "claims.syntax_elements", "expires_at": "2030-01-01T00:15:00Z" }
        });
        assert_eq!(
            text_states(SEARCH_TOOL, &result_of(ASK_TRUE, structured.clone())),
            Ok(())
        );
        let with_view =
            format!("{ASK_TRUE}view claims.syntax_elements | expires 2030-01-01T00:15:00Z\n");
        assert!(text_states(SEARCH_TOOL, &result_of(&with_view, structured)).is_err());
    }

    #[test]
    fn query_answers_refuse_diagnostics_in_either_representation() {
        let structured = json!({
            "answer": { "result": "boolean", "value": true },
            "warnings": [{ "code": "engine_analysis_unavailable", "detail": "language engine unavailable" }]
        });
        assert!(text_states(SEARCH_TOOL, &result_of(ASK_TRUE, structured.clone())).is_err());
        let mut without_warnings = structured;
        without_warnings
            .as_object_mut()
            .expect("query result")
            .remove("warnings");
        let warned = format!("{ASK_TRUE}warning | language engine unavailable\n");
        assert!(text_states(SEARCH_TOOL, &result_of(&warned, without_warnings)).is_err());
    }
}
