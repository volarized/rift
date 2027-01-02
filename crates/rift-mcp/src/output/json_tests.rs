use rift_protocol::error::{ErrorCode, ErrorData as WireErrorData, ErrorPhase, RetryDirective};
use rift_protocol::read::{Pagination, ReadWarning};
use rift_protocol::search::SearchResult;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{CallToolResponse, CallToolResult};
use serde::ser::Error as _;
use serde::{Serialize, Serializer};

use super::render::{Render, text_of};
use super::text::{TextError, TextWriter};
use super::{AnswerFault, Json, answer_error, resource_text};
use crate::failure::{McpErrorExt as _, WireFailure as _};

fn search_answer() -> SearchResult {
    SearchResult {
        text_revisions: Vec::new(),
        view: None,
        revision: None,
        results: Vec::new(),
        pagination: Pagination::new(1, 10, 0),
        warnings: vec![ReadWarning::GlobalAccessDisabled],
    }
}

/// An answer whose text writer fails with the given error.
struct RefusedText(TextError);

impl Render for RefusedText {
    fn render(&self, _out: &mut TextWriter) -> Result<(), TextError> {
        Err(self.0.clone())
    }
}

impl Serialize for RefusedText {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit()
    }
}

/// An answer whose text renders and whose structured form fails.
struct RefusedStructure;

impl Render for RefusedStructure {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        out.raw_line(0, "rows")
    }
}

impl Serialize for RefusedStructure {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(S::Error::custom("no structured form"))
    }
}

/// The completed error result an answer that cannot be served ends in.
fn failure_of<T: Render + Serialize>(answer: T) -> CallToolResult {
    let Ok(CallToolResponse::Complete(result)) = Json(answer).into_call_tool_result() else {
        panic!("the answer must end in a completed error result");
    };
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.structured_content, None);
    result
}

/// The only text block of a completed error result.
fn text_of_failure(result: &CallToolResult) -> &str {
    assert_eq!(result.content.len(), 1, "one text block");
    &result.content[0].as_text().expect("a text block").text
}

#[test]
fn an_answer_records_warnings_and_serves_only_result_facts() {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("capture MCP logs");
    let answer = search_answer();
    let expected_text = text_of(&answer).expect("answer renders");
    let mut expected = answer.clone();
    expected.warnings.clear();
    let expected_value = serde_json::to_value(&expected).expect("answer serializes");
    let Ok(CallToolResponse::Complete(result)) = Json(answer).into_call_tool_result() else {
        panic!("a rendered answer completes the call");
    };
    assert_eq!(result.content.len(), 1, "one text block");
    let block = result.content[0].as_text().expect("a text block");
    assert_eq!(block.text, "0 results\n");
    assert_eq!(block.text, expected_text);
    assert_eq!(result.structured_content, Some(expected_value));
    assert_eq!(result.is_error, Some(false));
    let records = drain.queued_records();
    let record = records
        .iter()
        .find(|record| record.message() == "read warning")
        .expect("warning is logged");
    let fields: serde_json::Value = serde_json::from_str(record.fields()).expect("log fields");
    assert_eq!(fields["warning_code"], "global_access_disabled");
    assert_eq!(fields["evidence"], r#"{"code":"global_access_disabled"}"#);
}

#[test]
fn query_diagnostics_are_logged_and_absent_from_both_representations() {
    use rift_protocol::query::{QueryAnswer, QueryReadResult, QueryResult};

    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("capture MCP logs");
    let details = [
        "static analysis left 16 sites without a target",
        "captured objects without established identities: 2",
    ];
    let query = QueryReadResult::Results(Box::new(QueryResult {
        contexts: Vec::new(),
        context: None,
        answer: QueryAnswer::Boolean { value: true },
        view: None,
        pagination: None,
        revision: None,
        warnings: details
            .iter()
            .map(|detail| ReadWarning::EdgeCoverageMissing {
                kinds: Vec::new(),
                detail: (*detail).to_owned(),
            })
            .collect(),
    }));
    let Ok(CallToolResponse::Complete(result)) =
        Json(super::QueryOutput::from(query)).into_call_tool_result()
    else {
        panic!("the query completes the call");
    };
    let structured = result.structured_content.expect("structured result");
    assert!(structured.get("warnings").is_none());
    assert_eq!(
        result.content[0].as_text().expect("text").text,
        "row 1 | page 1/1\n\n| result |\n| ------ |\n| true   |\n"
    );
    let evidence: Vec<serde_json::Value> = drain
        .queued_records()
        .iter()
        .filter(|record| record.message() == "read warning")
        .map(|record| {
            let fields: serde_json::Value =
                serde_json::from_str(record.fields()).expect("log fields");
            let evidence = fields["evidence"].as_str().expect("warning evidence");
            serde_json::from_str(evidence).expect("typed warning")
        })
        .collect();
    assert_eq!(evidence.len(), details.len());
    for (warning, detail) in evidence.iter().zip(details) {
        assert_eq!(warning["code"], "edge_coverage_missing");
        assert_eq!(warning["detail"], detail);
    }
}

#[test]
fn another_render_failure_is_internal_error_with_the_writer_error_as_cause() {
    let result = failure_of(RefusedText(TextError::Unsupported("bytes")));
    assert_eq!(
        text_of_failure(&result),
        "error - internal error\nanswer text could not be written: \
         unsupported shape in text: bytes; report this internal failure with its full context\n\
         cause - internal error\nunsupported shape in text: bytes\n"
    );
}

#[test]
fn a_serialization_failure_is_internal_error_with_the_serde_error_as_cause() {
    let result = failure_of(RefusedStructure);
    assert_eq!(
        text_of_failure(&result),
        "error - internal error\nanswer could not be serialized into \
         structured content: no structured form; report this internal failure with its full \
         context\ncause - internal error\nno structured form\n"
    );
}

#[test]
fn the_error_text_is_the_rendering_of_the_registered_error_as_wire_data_with_its_identity() {
    let fault = AnswerFault::Text(TextError::Custom("boom".to_owned()));
    let error = answer_error(fault);
    let identity = error.slug().as_str();
    let wire: WireErrorData = error.mcp().wire_error(ErrorPhase::Read);
    let expected = text_of(&wire).expect("the registered failure renders");
    let result = failure_of(RefusedText(TextError::Custom("boom".to_owned())));
    assert_eq!(text_of_failure(&result), expected);
    assert_eq!(
        result.meta.expect("client evidence").0["rift/error"]["identity"],
        identity
    );
    assert_eq!(wire.retry, RetryDirective::SameRequest);
    assert_eq!(wire.phase, ErrorPhase::Read);
    assert_eq!(wire.code, ErrorCode::InternalError);
}

#[test]
fn a_resource_text_is_the_rendering_of_the_answer() {
    let answer = search_answer();
    let expected = text_of(&answer).expect("answer renders");
    assert_eq!(resource_text(&answer).expect("text renders"), expected);
}

#[test]
fn a_refused_resource_text_is_the_registered_failure_as_a_json_rpc_error() {
    let unsupported = TextError::Unsupported("bytes");
    let error = resource_text(&RefusedText(unsupported.clone())).expect_err("the text is refused");
    let expected = answer_error(AnswerFault::Text(unsupported))
        .mcp()
        .tool_error(ErrorPhase::Read);
    assert_eq!(error, expected);
    assert_eq!(error.code, crate::failure::RIFT_ERROR_CODE);
    let data: WireErrorData =
        serde_json::from_value(error.data.expect("the error carries wire data"))
            .expect("the data is the typed wire error");
    assert_eq!(data.code, ErrorCode::InternalError);
    assert_eq!(data.phase, ErrorPhase::Read);
}

#[test]
fn a_definite_symbol_miss_has_text_and_a_typed_body() {
    let id = "rift://symbol/rust/app/a#A";
    let structured = serde_json::json!({"symbols":[{"symbol":id,"sources":[],"closest":[]}]});
    let answer: rift_protocol::mcp_symbol::SymbolsResult =
        serde_json::from_value(structured.clone()).expect("a typed miss");
    let Ok(CallToolResponse::Complete(result)) = Json(answer).into_call_tool_result() else {
        panic!("a definite miss completes successfully");
    };
    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.structured_content, Some(structured));
    let content = result.content[0].as_text().expect("a miss has text");
    assert_eq!(
        content.text.lines().next(),
        Some(format!("{id} does not exist.").as_str())
    );
}

/// A repository of two worktrees, served from the linked one, which Git names `agent-a`.
fn agent_worktrees()
-> Result<(tempfile::TempDir, crate::context::AddressWorktrees), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let main = std::fs::canonicalize(directory.path())?.join("main");
    std::fs::create_dir(&main)?;
    std::fs::write(main.join("a.rs"), "pub fn a() {}\n")?;
    rift_history::fixture::init(&main);
    rift_history::fixture::commit_all(&main, "add a");
    let agent = main.with_file_name("agent-a");
    let agent_folder = agent.to_str().ok_or("temporary path is UTF-8")?;
    rift_history::fixture::git(
        &main,
        &["worktree", "add", "-q", "--detach", agent_folder, "HEAD"],
    );
    let worktrees =
        crate::context::AddressWorktrees::of(&agent).ok_or("a repository of two worktrees")?;
    Ok((directory, worktrees))
}

/// The completed result of `answer`, encoded inside a tool call that names `worktrees`.
async fn named_result<T: Render + Serialize>(
    worktrees: crate::context::AddressWorktrees,
    answer: T,
) -> Result<CallToolResult, Box<dyn std::error::Error>> {
    let response = super::naming_worktrees(Some(worktrees), async {
        Json(answer).into_call_tool_result()
    })
    .await?;
    let CallToolResponse::Complete(result) = response else {
        return Err("the answer completes".into());
    };
    Ok(result)
}

fn text_of_result(result: &CallToolResult) -> Option<&str> {
    result
        .content
        .first()
        .and_then(|block| block.as_text())
        .map(|block| block.text.as_str())
}

const LIVE: &str = "rift://source?namespace=local&path=a.rs";
const NAMED: &str = "rift://source?namespace=local&worktree=agent-a&path=a.rs";

/// A search hit placed by a typed address names its worktree in the structured content and
/// in its place line. Documentation, a signature and source text that are that same bare
/// address keep their bytes in both, and so do a commit address and an address of another
/// form.
#[tokio::test]
async fn typed_addresses_name_their_worktree_and_authored_bytes_stay()
-> Result<(), Box<dyn std::error::Error>> {
    let (_directory, worktrees) = agent_worktrees()?;
    let bare = format!("{LIVE}#0-4");
    let commit =
        "rift://source?namespace=local&revision=5b0e1c7d4a92f3860c1de7745a0b9e2f61c8d304&path=a.rs";
    let hit = |unit: &str, line: u64| {
        serde_json::json!({
            "hit": {"target": "symbol", "symbol": {
                "language": "rust", "name": "a", "kind": "function", "kinds": ["callable"],
                "origin": {"location": "project", "source_kind": "authored"},
                "signatures": [{"display": bare, "language": "rust"}],
                "documentation": [{"format": "markdown", "text": bare}],
            }},
            "source": bare,
            "line": line,
            "unit": unit,
        })
    };
    let answer: SearchResult = serde_json::from_value(serde_json::json!({
        "results": [hit(LIVE, 1), hit(commit, 2)],
        "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 2},
    }))?;
    let mut expected = serde_json::to_value(&answer)?;
    assert_eq!(expected["results"][0]["unit"], LIVE);
    expected["results"][0]["unit"] = NAMED.into();
    let authored_lines = text_of(&answer)?
        .lines()
        .filter(|line| line.contains(bare.as_str()))
        .count();

    let result = named_result(worktrees, answer).await?;

    assert_eq!(result.structured_content, Some(expected));
    let text = text_of_result(&result).ok_or("answer text")?;
    assert!(authored_lines >= 4, "{text}");
    assert_eq!(
        text.lines()
            .filter(|line| line.contains(bare.as_str()))
            .count(),
        authored_lines,
        "{text}"
    );
    let named = text
        .lines()
        .filter(|line| line.contains(NAMED))
        .collect::<Vec<_>>();
    assert_eq!(named.len(), 1, "{text}");
    assert!(
        named[0].trim_start().starts_with(&format!("{NAMED}:1")),
        "{text}"
    );
    assert!(text.contains(&format!("{commit}:2")), "{text}");
    Ok(())
}

/// A query row names the worktree in an address IRI alone: a literal and a language-tagged
/// literal with the same spelling keep their lexical value in the structured content and in
/// the row the text prints.
#[tokio::test]
async fn a_query_row_names_the_worktree_of_an_iri_and_keeps_its_literals()
-> Result<(), Box<dyn std::error::Error>> {
    const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
    let (_directory, worktrees) = agent_worktrees()?;
    let row = |unit: &str| {
        serde_json::json!({
            "answer": {
                "result": "bindings",
                "variables": ["unit", "documentation", "spelled", "tagged"],
                "bindings": [{
                    "unit": {"type": "iri", "value": unit},
                    "documentation": {"type": "iri", "value": unit},
                    "spelled": {"type": "literal", "value": LIVE, "datatype": XSD_STRING},
                    "tagged": {"type": "language_literal", "value": LIVE, "language": "en"},
                }],
            },
            "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1},
        })
    };
    let output = |unit: &str| {
        serde_json::from_value::<rift_protocol::query::QueryReadResult>(row(unit))
            .map(super::QueryOutput::from)
    };
    // The text a server writes when the rows hold the named address from the start.
    let expected_text = text_of(&output(NAMED)?)?;

    let result = named_result(worktrees, output(LIVE)?).await?;

    let mut wire = row(NAMED);
    wire.as_object_mut()
        .ok_or("answer object")?
        .remove("pagination");
    wire["total"] = 1.into();
    wire["page"] = 1.into();
    wire["pages"] = 1.into();
    assert_eq!(result.structured_content, Some(wire));
    let text = text_of_result(&result).ok_or("answer text")?;
    assert_eq!(text, expected_text);
    assert_eq!(text.matches(NAMED).count(), 2, "{text}");
    assert_eq!(text.matches(&format!("\"{LIVE}\"")).count(), 2, "{text}");
    assert!(text.contains(&format!("\"{LIVE}\"@en")), "{text}");
    Ok(())
}

/// A search answer whose one hit is placed by `unit`.
fn answer_placed_by(unit: &str) -> Result<SearchResult, serde_json::Error> {
    serde_json::from_value(serde_json::json!({
        "results": [{
            "hit": {"target": "symbol", "symbol": {
                "language": "rust", "name": "a", "kind": "function", "kinds": ["callable"],
                "origin": {"location": "project", "source_kind": "authored"},
            }},
            "source": "pub fn a() {}",
            "line": 1,
            "unit": unit,
        }],
        "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1},
    }))
}

/// The structured `unit` of the one hit of `answer`, encoded inside a tool call that names
/// `worktrees`.
async fn placed_unit(
    worktrees: Option<crate::context::AddressWorktrees>,
    unit: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let answer = answer_placed_by(unit)?;
    let response =
        super::naming_worktrees(worktrees, async { Json(answer).into_call_tool_result() }).await?;
    let CallToolResponse::Complete(result) = response else {
        return Err("the answer completes".into());
    };
    let structured = result.structured_content.ok_or("structured answer")?;
    Ok(structured["results"][0]["unit"]
        .as_str()
        .ok_or("unit address")?
        .to_owned())
}

const EXPLICIT: &str = "rift://source?namespace=local&project=local&worktree=local&path=a.rs";

/// With one checkout an address names neither the served project nor its worktree, whether
/// the reader wrote the explicit form or not; another registered project stays named.
#[tokio::test]
async fn one_checkout_writes_the_short_address() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(placed_unit(None, EXPLICIT).await?, LIVE);
    assert_eq!(placed_unit(None, LIVE).await?, LIVE);
    let other = "rift://source?namespace=local&project=sample&worktree=local&path=a.rs";
    assert_eq!(placed_unit(None, other).await?, other);
    let commit = "rift://source?namespace=local&project=local&worktree=local&revision=5b0e1c7d4a92f3860c1de7745a0b9e2f61c8d304&path=a.rs";
    assert_eq!(
        placed_unit(None, commit).await?,
        "rift://source?namespace=local&revision=5b0e1c7d4a92f3860c1de7745a0b9e2f61c8d304&path=a.rs"
    );
    Ok(())
}

/// With several checkouts an address names the worktree that reads the file and never the
/// served project, from the explicit form as from the short one.
#[tokio::test]
async fn several_checkouts_write_the_worktree_form() -> Result<(), Box<dyn std::error::Error>> {
    let (_directory, worktrees) = agent_worktrees()?;
    assert_eq!(placed_unit(Some(worktrees), EXPLICIT).await?, NAMED);
    let (_directory, worktrees) = agent_worktrees()?;
    assert_eq!(placed_unit(Some(worktrees), LIVE).await?, NAMED);
    Ok(())
}
