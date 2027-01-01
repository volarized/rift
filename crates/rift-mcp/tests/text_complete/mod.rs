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
        "sources" => sources_text_states(text, structured),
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

/// Checks a `sources` answer: each source opens with its address, its lines and its page, then
/// the context line, an empty line and the text of the page. An address that could not be read
/// says so in its first line and gives the reason in place of the text. A page past the last names
/// its address and page, then the context line.
fn sources_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let sources = structured["sources"].as_array().ok_or("$.sources")?;
    let shared = context_line(structured)?;
    let mut lines = text.lines();
    for (index, source) in sources.iter().enumerate() {
        if index > 0 && lines.next() != Some("") {
            return Err("an empty line must separate two sources".to_owned());
        }
        let context = context_line(source)?.or_else(|| shared.clone());
        let address = source["source"].as_str().ok_or("$.sources[].source")?;
        if source.get("code").is_none() && source.get("first_line").is_none() {
            let title = format!("{address} | page {}/{}", source["page"], source["pages"]);
            for expected in std::iter::once(title.as_str()).chain(context.as_deref()) {
                if lines.next() != Some(expected) {
                    return Err(format!(
                        "missing the line `{expected}` of a page past the last"
                    ));
                }
            }
            continue;
        }
        let (title, body) = match source["code"].as_str() {
            Some(code) => {
                let verdict = if code == "resource_not_found" {
                    "does not exist."
                } else {
                    "could not be read."
                };
                (format!("{address} {verdict}"), &source["message"])
            }
            None => (
                format!(
                    "{address} | lines {}-{} | page {}/{}",
                    source["first_line"], source["last_line"], source["page"], source["pages"],
                ),
                &source["text"],
            ),
        };
        if lines.next() != Some(title.as_str()) {
            return Err(format!("missing the title `{title}`"));
        }
        element_context(&mut lines, context.as_deref(), &title)?;
        for expected in body.as_str().ok_or("$.sources[].text")?.split('\n') {
            if lines.next() != Some(expected) {
                return Err(format!("missing the line `{expected}` of `{title}`"));
            }
        }
    }
    Ok(())
}

/// Checks a `change` answer: the title counts the changes shown and names the page, a `from:`
/// and a `to:` line name the states, then each change opens a head with its kind and symbol
/// address and lists a `before` and an `after` side line with the source that reads it.
fn change_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let changes = structured["changes"].as_array().ok_or("$.changes")?;
    let (page, pages, total) = (
        structured["page"].as_u64().ok_or("$.page")?,
        structured["pages"].as_u64().ok_or("$.pages")?,
        structured["total"].as_u64().ok_or("$.total")?,
    );
    let pagination = rift_protocol::read::Pagination {
        page,
        pages,
        max_results: page_size(page, pages, total, changes.len() as u64),
        total,
    };
    let mut lines = text.lines();
    let shown = changes.len();
    let noun = if shown == 1 { "change" } else { "changes" };
    let late = pagination.pages > 1 || pagination.page != 1;
    let title = if pagination.total == 0 {
        let mut title = format!("{shown} {noun}");
        if late {
            write!(title, " | page {}/{}", pagination.page, pagination.pages)
                .map_err(|error| error.to_string())?;
        }
        title
    } else {
        let first = pagination.offset() + 1;
        let last = pagination.offset() + shown;
        let range = match (shown, pagination.total) {
            (0, total) => format!("0 changes of {total}"),
            (1, 1) => "change 1".to_owned(),
            (1, total) => format!("change {first} of {total}"),
            (_, total) => format!("changes {first}-{last} of {total}"),
        };
        format!("{range} | page {}/{}", pagination.page, pagination.pages)
    };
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
        let head = lines.next().ok_or("missing change head")?;
        let kind = change["kind"].as_str().ok_or("$.changes[].kind")?;
        let side = change["after"]
            .as_object()
            .or_else(|| change["before"].as_object())
            .ok_or("$.changes[] names no side")?;
        let address = change
            .get("symbol")
            .or_else(|| side.get("source"))
            .and_then(serde_json::Value::as_str)
            .ok_or("$.changes[].symbol")?;
        if head.starts_with('\t') || !head.starts_with(kind) || !head.contains(address) {
            return Err(format!(
                "change head `{head}` differs from structured output"
            ));
        }
        for label in ["before", "after"] {
            let Some(side) = change.get(label).filter(|side| !side.is_null()) else {
                continue;
            };
            let source = side["source"].as_str().ok_or("$.changes[].side.source")?;
            let line = lines.next().ok_or("missing side line")?;
            if !line.starts_with('\t') || !line.contains(label) || !line.contains(source) {
                return Err(format!("side line `{line}` differs from structured output"));
            }
        }
    }
    if lines.next().is_some() {
        return Err("unexpected change line".to_owned());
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

/// Checks an `edges` answer: each entry opens with its address, or states that the address does
/// not exist, then each edge of each direction is a row led by its kind and naming the symbol at
/// its other end.
fn edges_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let entries = structured["symbols"].as_array().ok_or("$.symbols")?;
    let mut lines = text.lines().map(str::trim);
    for entry in entries {
        let id = entry["symbol"].as_str().ok_or("$.symbols[].symbol")?;
        if entry.get("closest").is_some() {
            let missing = format!("{id} does not exist");
            if !lines.any(|line| line.starts_with(&missing)) {
                return Err(format!("missing the absence of {id}"));
            }
            continue;
        }
        if entry.get("library").is_some() {
            if !lines.any(|line| line.starts_with(id) && line.contains("standard library")) {
                return Err(format!("missing the library of {id}"));
            }
            continue;
        }
        if !lines.any(|line| line == id) {
            return Err(format!("missing the block of {id}"));
        }
        for direction in ["in", "out"] {
            let items = entry["edges"][direction]["items"]
                .as_array()
                .into_iter()
                .flatten();
            for edge in items {
                let kind = edge["kind"].as_str().ok_or("$.edges.items[].kind")?;
                let other = edge["symbol"].as_str().ok_or("$.edges.items[].symbol")?;
                if !lines.any(|line| line.starts_with(kind) && line.contains(other)) {
                    return Err(format!("missing the edge `{kind} {other}` of {id}"));
                }
            }
        }
    }
    Ok(())
}

/// Checks each symbol, its sources and the metadata `include` asked for, in result order.
fn symbols_text_states(text: &str, structured: &serde_json::Value) -> Result<(), String> {
    let entries = structured["symbols"].as_array().ok_or("$.symbols")?;
    if structured.get("warnings").is_some() {
        return Err("symbol diagnostics in the response".into());
    }
    let mut lines = text.lines();
    for entry in entries {
        let address = entry["symbol"].as_str().ok_or("$.symbols[].symbol")?;
        if entry.get("library").is_some() {
            if !lines.any(|line| line.starts_with(address) && line.contains("standard library")) {
                return Err(format!("missing the library of {address}"));
            }
            continue;
        }
        if entry.get("page").is_none() {
            let missing = format!("{address} does not exist");
            if !lines.any(|line| line.starts_with(&missing)) {
                return Err(format!("missing the absence of {address}"));
            }
            continue;
        }
        if !lines.any(|line| line == address) {
            return Err(format!("missing the block of {address}"));
        }
        let heading = format!("sources ({}/{}):", entry["page"], entry["pages"]);
        if !lines.any(|line| line == heading) {
            return Err(format!("missing `{heading}` of {address}"));
        }
        for source in entry["sources"].as_array().ok_or("$.symbols[].sources")? {
            let source = source["source"].as_str().ok_or("$.sources[].source")?;
            if !lines.any(|line| line.trim() == format!("{source} :")) {
                return Err(format!("missing the source `{source}` of {address}"));
            }
        }
        let block = |field: &str| -> Result<(), String> {
            for source in entry["sources"].as_array().into_iter().flatten() {
                for line in source[field].as_str().into_iter().flat_map(str::lines) {
                    if !line.is_empty() && !text.contains(line) {
                        return Err(format!("$.sources[].{field}: missing `{line}`"));
                    }
                }
            }
            Ok(())
        };
        block("documentation")?;
        block("preview")?;
        for source in entry["sources"].as_array().into_iter().flatten() {
            for direction in ["in", "out"] {
                let items = source["edges"][direction]["items"]
                    .as_array()
                    .into_iter()
                    .flatten();
                for edge in items {
                    let other = edge["symbol"].as_str().ok_or("$.edges.items[].symbol")?;
                    if !text.contains(other) {
                        return Err(format!("missing the edge symbol `{other}`"));
                    }
                }
            }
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

/// Rows on each page but the last, from the counts an answer states: every page before the
/// last is full, so the size is the rows shown, or what the earlier pages share.
fn page_size(page: u64, pages: u64, total: u64, shown: u64) -> u64 {
    if page < pages || pages <= 1 {
        shown.max(1)
    } else {
        (total.saturating_sub(shown) / (pages - 1)).max(1)
    }
}

fn query_heading(
    lines: &mut std::str::Lines<'_>,
    structured: &serde_json::Value,
) -> Result<bool, String> {
    if let Some(contexts) = structured.get("contexts") {
        for selected in contexts.as_array().ok_or("query service contexts")? {
            let service = selected["service"].as_u64().ok_or("query service number")?;
            let heading = format!("service {service}");
            if lines.next() != Some(heading.as_str()) {
                return Err("query service heading differs".into());
            }
            let context = context_line(selected)?.ok_or("missing query service context")?;
            element_context(lines, Some(&context), &heading)?;
        }
    }
    let answer = &structured["answer"];
    let rows = match answer["result"].as_str() {
        Some("boolean") => 1,
        Some("bindings") => answer["bindings"].as_array().ok_or("binding rows")?.len() as u64,
        Some("graph") => answer["triples"].as_array().ok_or("query triples")?.len() as u64,
        _ => return Err("unknown query result".into()),
    };
    let (total, page, pages, offset) = if structured.get("total").is_some() {
        let page = structured["page"].as_u64().ok_or("query page")?;
        let total = structured["total"].as_u64().ok_or("query total")?;
        let pages = structured["pages"].as_u64().ok_or("query total pages")?;
        let size = page_size(page, pages, total, rows);
        (
            total,
            page,
            pages,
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
            "total": 1,
            "page": 1,
            "pages": 1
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
            "rift://symbol/rust/app#beacon does not exist.\n",
            json!({"symbols": [{
                "symbol": "rift://symbol/rust/app#beacon", "sources": []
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
    fn query_text_names_each_service_and_its_checkout_before_the_rows() {
        let structured = json!({
            "contexts": [{"service": 1, "context": {"value": "worktree=.&revision=main"}}],
            "answer": { "result": "boolean", "value": true }
        });
        let text =
            format!("service 1\ncontext: worktree=.&revision=main (main worktree)\n\n{ASK_TRUE}");
        let check = |text: &str| text_states(SEARCH_TOOL, &result_of(text, structured.clone()));
        assert_eq!(check(&text), Ok(()));
        assert!(check(&text.replace("service 1", "service 2")).is_err());
        assert!(check(&text.replace("revision=main", "revision=other")).is_err());
        assert!(check(ASK_TRUE).is_err());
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
