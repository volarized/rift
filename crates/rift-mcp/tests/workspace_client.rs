//! Shared scaffolding for served workspace integration suites.
//!
//! Each workspace configures search through `hermetic_search.rs`
//! and drives the read tools through a live rmcp client.

use std::error::Error;
use std::fs;
use std::path::{Component, Path, PathBuf};

use rift_index::WorkspaceIndexLimits;
use rift_mcp::RiftMcp;
use rift_protocol::error::{ErrorCode, RetryDirective};
use rift_protocol::read::ReadWarning;
use rmcp::ServiceExt as _;
use rmcp::model::{CallToolRequestParams, CallToolResult, ReadResourceResult, ResourceContents};
use serde_json::{Value, json};

#[path = "read_diagnostics.rs"]
mod read_diagnostics;
pub(crate) use read_diagnostics::ReadDiagnostics;

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// One served workspace: the directory that holds it, the client speaking
/// to it, and the task serving it.
pub(crate) type ServedWorkspace = (
    tempfile::TempDir,
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
);

/// Reads a discovered symbol address.
pub(crate) fn symbol_request(id: &str) -> TestResult<Value> {
    Ok(json!({"fqdn": rift_protocol::identity::SymbolAddress::parse(id)?}))
}

/// Selects a captured source of `id` in the project or profile `context` names.
pub(crate) fn symbol_source_request(
    id: &str,
    context: &rift_protocol::identity::SymbolNamespace,
    path: &str,
) -> TestResult<Value> {
    use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolNamespace};
    let mut request = symbol_request(id)?;
    request["context"] = json!(context);
    let (project, profile) = match context.clone() {
        SymbolNamespace::Local => ("local".into(), None),
        SymbolNamespace::NamedLocal { name } => (name, None),
        SymbolNamespace::ProfileLocal { name } => ("local".into(), Some(name)),
        SymbolNamespace::NamedProfileLocal { project, name } => (project, Some(name)),
        _ => return Err("a local source owner is required".into()),
    };
    let mut uri = SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path.into()))
        .selector("project", project)
        .selector("worktree", "local");
    if let Some(profile) = profile {
        uri = uri.selector("profile", profile);
    }
    request["source"] = json!(uri.build()?);
    Ok(request)
}

/// Follows a collected package or runtime declaration `id` through `symbols`: its public
/// address with the collected `requested` source. Asserts the one candidate it answers names
/// `id`'s declaration at exactly `range` of the `answered` source, and that `resources/read`
/// returns `text` at that source. Returns the answered candidate.
pub(crate) async fn follow_release_symbol(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    id: &str,
    requested: &rift_protocol::identity::SourceAddress,
    answered: &rift_protocol::identity::SourceAddress,
    range: std::ops::Range<u64>,
    text: &str,
) -> TestResult<Value> {
    let fqdn = symbol_request(id)?["fqdn"].clone();
    let read = call_retrying_acceptance(
        client,
        tool_request("symbols", &json!({"fqdn": fqdn, "source": requested})),
    )
    .await?;
    let answer = &read["symbols"][0];
    assert_eq!(answer["fqdn"], fqdn, "{read}");
    assert_eq!(
        answer["pagination"],
        json!({"page": 1, "pages": 1, "max_results": 10, "total": 1}),
        "{read}"
    );
    let [candidate] = answer["candidates"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    else {
        return Err(format!("one candidate: {read}").into());
    };
    assert_eq!(candidate["symbol"]["fqdn"], fqdn, "{read}");
    let exact = answered.with_range(rift_protocol::read::TextRange {
        start: range.start,
        end: range.end,
    })?;
    assert_eq!(
        candidate["sources"],
        json!([{
            "uri": exact,
            "language": candidate["sources"][0]["language"],
            "origin": candidate["sources"][0]["origin"],
        }]),
        "{read}"
    );
    let resource = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            exact.to_string(),
        ))
        .await?;
    let [
        ResourceContents::TextResourceContents {
            text: read_text, ..
        },
    ] = resource.contents.as_slice()
    else {
        return Err(format!("text bytes at {exact}").into());
    };
    assert_eq!(read_text, text, "{exact}");
    Ok(candidate.clone())
}

/// Builds one workspace of `files`, optionally with LSP configuration, and
/// serves it to one client.
pub(crate) async fn served_workspace(
    files: &[(&str, &str)],
    lsp_configuration: Option<String>,
) -> TestResult<ServedWorkspace> {
    let directory = laid_out_workspace(files, lsp_configuration)?;
    let (client, server_task) = served_root(directory.path()).await?;
    Ok((directory, client, server_task))
}

/// Builds one workspace of `files`, runs `prepare` over its directory, and serves it to
/// one client: a suite installing the packages its engine runs from does it here, so the
/// server's first capture already holds them.
pub(crate) async fn served_prepared_workspace(
    files: &[(&str, &str)],
    lsp_configuration: Option<String>,
    prepare: impl FnOnce(&Path),
) -> TestResult<ServedWorkspace> {
    let directory = laid_out_workspace(files, lsp_configuration)?;
    prepare(directory.path());
    let (client, server_task) = served_root(directory.path()).await?;
    Ok((directory, client, server_task))
}

/// The same workspace, served under a root spelled relative to the process
/// working directory.
///
/// This is the spelling the CLI hands the server: `rift mcp` and
/// `rift server start` both serve the working directory, which they name
/// `.`. Every read below the root resolves against that directory
/// either way, so only the engine tier can tell the two spellings apart -
/// it is addressed in `file://` URIs, which carry no working directory.
/// A test cannot change the process directory without disturbing the
/// suites running beside it, so it spells the same relative form the long
/// way, as `..` segments down to the filesystem root and back up.
pub(crate) async fn served_relative_workspace(
    files: &[(&str, &str)],
    lsp_configuration: Option<String>,
) -> TestResult<ServedWorkspace> {
    let directory = laid_out_workspace_in(&relative_workspace_parent()?, files, lsp_configuration)?;
    let (client, server_task) = served_root(&relative_spelling(directory.path())?).await?;
    Ok((directory, client, server_task))
}

/// The directory a relative-root workspace is created in: the system temporary
/// directory when it shares the working directory's volume, and that volume's root
/// otherwise.
///
/// A relative spelling cannot leave its volume. A Windows runner checks the repository
/// out on `D:` while its temporary directory is on `C:`, and no `..` chain from the
/// test's working directory reaches `C:`. The volume root stays outside the checkout,
/// whose ignore rules the embedded `ty` engine would apply to a workspace below it.
fn relative_workspace_parent() -> TestResult<PathBuf> {
    let volume_root = |path: &Path| -> PathBuf {
        path.components()
            .take_while(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
            .collect()
    };
    let current = std::env::current_dir()?;
    let temporary = std::env::temp_dir();
    if volume_root(&current) == volume_root(&temporary) {
        Ok(temporary)
    } else {
        Ok(volume_root(&current))
    }
}

/// One temporary workspace holding `files` and a `rift.toml`: manifest-pinned
/// dependency resolution, then the LSP configuration when the suite drives one.
///
/// A table header ends where the next one begins, so the LSP configuration follows
/// unchanged and each suite still proves whatever its own table carries.
fn laid_out_workspace(
    files: &[(&str, &str)],
    lsp_configuration: Option<String>,
) -> TestResult<tempfile::TempDir> {
    laid_out_workspace_in(&std::env::temp_dir(), files, lsp_configuration)
}

/// [`laid_out_workspace`] below `parent`.
fn laid_out_workspace_in(
    parent: &Path,
    files: &[(&str, &str)],
    lsp_configuration: Option<String>,
) -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir_in(parent)?;
    for (name, source) in files {
        let path = directory.path().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, source)?;
    }
    let mut configuration = crate::hermetic_search::HERMETIC_TABLES.to_owned();
    if !lsp_configuration
        .as_deref()
        .is_some_and(|value| value.contains("[global]"))
    {
        configuration.push_str("\n[global]\nenabled = false\n");
    }
    if let Some(lsp_configuration) = lsp_configuration {
        configuration.push('\n');
        configuration.push_str(&lsp_configuration);
    }
    fs::write(directory.path().join("rift.toml"), configuration)?;
    Ok(directory)
}

/// Serves the workspace at `root` to one client over an in-process duplex.
pub(crate) async fn served_root(
    root: &Path,
) -> TestResult<(
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    let (client, server_task) = served_root_unsettled(root).await?;
    await_workspace_ready(&client).await?;
    Ok((client, server_task))
}

/// Serves `root` without waiting for initial file preparation.
pub(crate) async fn served_root_unsettled(
    root: &Path,
) -> TestResult<(
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    let server = RiftMcp::build(root, WorkspaceIndexLimits::default()).await?;
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let held = server.clone();
        let service = server
            .serve(server_transport)
            .await
            .expect("server must initialize");
        let stopped = service.waiting().await;
        held.engine_pool().await.shutdown().await;
        stopped.expect("server must stop cleanly");
    });
    let client = ().serve(client_transport).await?;
    Ok((client, server_task))
}

/// MIME type of the compact text content a resource read returns first.
const RESOURCE_TEXT_MIME: &str = "text/plain";
/// MIME type of the JSON body a resource read returns second.
const RESOURCE_JSON_MIME: &str = "application/json";

/// The `(mime type, text)` of every content of a resource read; each must be text and carry
/// the requested `uri`.
fn resource_texts<'a>(
    answer: &'a ReadResourceResult,
    uri: &str,
) -> TestResult<Vec<(&'a str, &'a str)>> {
    let mut texts = Vec::with_capacity(answer.contents.len());
    for content in &answer.contents {
        let ResourceContents::TextResourceContents {
            uri: found,
            mime_type,
            text,
            ..
        } = content
        else {
            return Err(format!("{uri}: every content must be text: {content:?}").into());
        };
        if found != uri {
            return Err(format!("{uri}: a content carries uri {found}").into());
        }
        texts.push((mime_type.as_deref().unwrap_or_default(), text.as_str()));
    }
    Ok(texts)
}

/// The JSON body of a resource read.
///
/// Requires exactly one `application/json` content; when two contents arrive, the other is
/// `text/plain`. Every content carries `uri`.
pub(crate) fn resource_json(answer: &ReadResourceResult, uri: &str) -> TestResult<Value> {
    let texts = resource_texts(answer, uri)?;
    let (json, others): (Vec<_>, Vec<_>) = texts
        .iter()
        .partition(|(mime, _)| *mime == RESOURCE_JSON_MIME);
    let [(_, body)] = json.as_slice() else {
        return Err(
            format!("{uri}: want exactly one {RESOURCE_JSON_MIME} content: {texts:?}").into(),
        );
    };
    if others.len() > 1 || others.iter().any(|(mime, _)| *mime != RESOURCE_TEXT_MIME) {
        return Err(
            format!("{uri}: the other content must be {RESOURCE_TEXT_MIME}: {texts:?}").into(),
        );
    }
    Ok(serde_json::from_str(body)?)
}

/// The compact text of a resource read: its first content, which must be non-empty
/// `text/plain` carrying `uri`.
pub(crate) fn resource_text<'a>(answer: &'a ReadResourceResult, uri: &str) -> TestResult<&'a str> {
    match resource_texts(answer, uri)?.first() {
        Some((mime, text)) if *mime == RESOURCE_TEXT_MIME && !text.is_empty() => Ok(*text),
        other => Err(format!(
            "{uri}: the first content must be non-empty {RESOURCE_TEXT_MIME}: {other:?}"
        )
        .into()),
    }
}

/// Waits for the first captured workspace through the public search route.
pub(crate) async fn await_workspace_ready(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let probe = tool_request("search", &json!({"query": "ASK {}"}));
    loop {
        let body =
            tokio::time::timeout_at(deadline, call_retrying_acceptance(client, probe.clone()))
                .await??;
        if body["reason"] != "index_preparing" {
            assert!(
                body["answer"]["value"] == true,
                "graph readiness probe: {body}"
            );
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("workspace graph remained in preparation: {body}").into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Calls `search` until the lexical population pass has landed.
///
/// Workspace map readiness covers local file preparation. The lexical lane commits its
/// initial write behind that publication, so a search can still return identifier matches
/// with `lexical_ranking_unavailable` or `stale_index` while the store catches up.
///
/// # Errors
///
/// Returns an error containing the last answer after 60 polling delays and up to 60
/// follow-up requests if the store does not rank the answer. The 50 ms delays total at
/// most three seconds; request time is additional. Each request allows up to eight
/// attempts for acceptance refusals and has no elapsed-time deadline.
pub(crate) async fn search_after_population(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    arguments: &Value,
) -> TestResult<Value> {
    populated_answer(client, "search_retrieval", arguments)
        .await
        .map(|(answer, _warnings)| answer)
}

/// Retries the public SPARQL query while its selected corpus is still preparing.
pub(crate) async fn query_after_population(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    arguments: &rift_protocol::query::QueryParams,
) -> TestResult<Value> {
    populated_answer(client, "search", &serde_json::to_value(arguments)?)
        .await
        .map(|(answer, _warnings)| answer)
}

/// The settled answer and its request warnings from the server log.
///
/// Retries while the answer reports `index_preparing` or the request logs a warning of a
/// store still catching up: the lexical lane, the pattern index, or the background
/// history store fill that commit search reads.
pub(crate) async fn populated_answer(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tool: &'static str,
    arguments: &Value,
) -> TestResult<(Value, Vec<Value>)> {
    const ATTEMPTS: usize = 60;
    const DELAY: std::time::Duration = std::time::Duration::from_millis(50);
    let mut diagnostics = ReadDiagnostics::capture()?;
    let mut answer = call_retrying_acceptance(client, tool_request(tool, arguments)).await?;
    let mut warnings = diagnostics.take()?;
    for _attempt in 0..ATTEMPTS {
        assert!(answer.get("warnings").is_none(), "{answer:#}");
        let mut pending = answer["reason"] == "index_preparing";
        for warning in &warnings {
            pending |= matches!(
                serde_json::from_value::<ReadWarning>(warning.clone())?,
                ReadWarning::LexicalRankingUnavailable { .. }
                    | ReadWarning::StaleIndex { .. }
                    | ReadWarning::PatternIndexPreparing { .. }
                    | ReadWarning::HistoryStoreFilling { .. }
            );
        }
        if !pending {
            return Ok((answer, warnings));
        }
        tokio::time::sleep(DELAY).await;
        answer = call_retrying_acceptance(client, tool_request(tool, arguments)).await?;
        warnings = diagnostics.take()?;
    }
    Err(format!(
        "{tool} population did not settle: request {arguments}; last answer {answer}; \
         last warnings {warnings:?}"
    )
    .into())
}

/// The path from the process working directory to `target`, as one `..`
/// segment per directory above the working directory followed by the
/// target's own segments.
fn relative_spelling(target: &Path) -> TestResult<PathBuf> {
    let named = |component: &Component<'_>| matches!(component, Component::Normal(_));
    let current = std::env::current_dir()?;
    let mut spelling = PathBuf::new();
    for _ in current.components().filter(named) {
        spelling.push("..");
    }
    spelling.extend(target.components().filter(named));
    Ok(spelling)
}

/// One tool call's request parameters from a JSON argument object.
pub(crate) fn tool_request(name: &'static str, arguments: &Value) -> CallToolRequestParams {
    let arguments = arguments
        .as_object()
        .cloned()
        .expect("tool arguments are an object");
    CallToolRequestParams::new(name).with_arguments(arguments)
}

/// Most attempts one request retries before giving up on acceptance.
const ACCEPTANCE_ATTEMPTS_MAX: usize = 8;

/// Calls the tool, retrying the failure the server advertises as
/// `retry: same_request`: a write to the served workspace while the server
/// runs can move the index between one request's snapshot and its acceptance.
///
/// A request refused on every attempt fails with the last failure's text, so the
/// failure names the code and the cause the server kept giving.
pub(crate) async fn call_retrying_acceptance(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    params: CallToolRequestParams,
) -> TestResult<Value> {
    Box::pin(async move {
        let mut refused = None;
        for _attempt in 0..ACCEPTANCE_ATTEMPTS_MAX {
            let result = client.call_tool(params.clone()).await?;
            if result.is_error != Some(true) {
                return result
                    .structured_content
                    .ok_or_else(|| "the tool must return structured content".into());
            }
            let failure = tool_failure(&result)?;
            if failure.retry != RetryDirective::SameRequest {
                return Err(format!("the tool failed: {}", failure.text).into());
            }
            refused = Some(failure.text);
        }
        Err(format!(
            "the server kept refusing a retryable request through {ACCEPTANCE_ATTEMPTS_MAX} \
         attempts; the last refusal: {}",
            refused.unwrap_or_default()
        )
        .into())
    })
    .await
}

/// The facts of one failed tool call, read from its error text.
#[derive(Debug)]
pub(crate) struct ToolFailure {
    /// The code of the first entry head.
    pub(crate) code: ErrorCode,
    /// Line 3 as written, without its indent. The text writes control characters as
    /// `\n`, `\r`, `\t` and `\u{HEX}` and leaves backslash as it is, so a Windows path such
    /// as `C:\Users\runneradmin` holds the same `\r`: the line cannot be turned back.
    pub(crate) message: String,
    /// The retry directive of the first entry head.
    pub(crate) retry: RetryDirective,
    /// The whole text block, for assertions on `limit`, cause entry and diagnostic lines.
    pub(crate) text: String,
}

/// The failure a call completed with: the call must return `Ok` with an error result.
pub(crate) fn failed_call(
    outcome: Result<CallToolResult, rmcp::ServiceError>,
) -> TestResult<ToolFailure> {
    match outcome {
        Ok(result) => tool_failure(&result),
        Err(error) => Err(format!("the call must complete with an error result: {error:?}").into()),
    }
}

/// Reads the failure of an error result.
///
/// Requires `is_error == Some(true)`, no structured content, and exactly one text block.
/// Client metadata carries the code and retry directive. For older responses,
/// line 1 is `N error(s)`; line 2 is the first entry head `  <code> | retry <directive>`;
/// line 3 is its message at 4 spaces, on one line.
pub(crate) fn tool_failure(result: &CallToolResult) -> TestResult<ToolFailure> {
    if result.is_error != Some(true) {
        return Err(format!("is_error must be Some(true), got {:?}", result.is_error).into());
    }
    if result.structured_content.is_some() {
        return Err("an error result must carry no structured content".into());
    }
    let [block] = result.content.as_slice() else {
        return Err(format!("content must be one block, got {:?}", result.content).into());
    };
    let text = block
        .as_text()
        .ok_or("the content block must be text")?
        .text
        .clone();
    if let Some(metadata) = result
        .meta
        .as_ref()
        .and_then(|meta| meta.0.get("rift/error"))
    {
        let code = serde_json::from_value(metadata["code"].clone())?;
        let retry = serde_json::from_value(metadata["retry"].clone())?;
        let message = text
            .lines()
            .nth(1)
            .ok_or("the failure has no message")?
            .to_owned();
        return Ok(ToolFailure {
            code,
            message,
            retry,
            text,
        });
    }
    let mut lines = text.lines();
    let title = lines.next().ok_or("the error text is empty")?;
    if !failure_title(title) {
        return Err(format!("line 1 must be `N error(s)`: {title}").into());
    }
    let head = lines
        .next()
        .ok_or_else(|| format!("the error text has no entry head: {text}"))?;
    let message = lines
        .next()
        .and_then(|line| line.strip_prefix(FAILURE_LINE_INDENT))
        .ok_or_else(|| format!("line 3 must be the message at two levels: {text}"))?;
    let (code, retry) = failure_head(head)?;
    Ok(ToolFailure {
        code,
        message: message.to_owned(),
        retry,
        text,
    })
}

/// Text of one indent level of an answer text.
const INDENT_UNIT: &str = "\t";
/// Indent of the lines under an entry head of a failure text: two levels.
const FAILURE_LINE_INDENT: &str = "\t\t";

/// Whether `line` is the title of a failure: `N error` or `N errors`.
fn failure_title(line: &str) -> bool {
    line.strip_suffix(" errors")
        .or_else(|| line.strip_suffix(" error"))
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The code and retry directive of the entry head `<code> | retry <directive>`, one level deep.
fn failure_head(line: &str) -> TestResult<(ErrorCode, RetryDirective)> {
    let (code, retry) = line
        .strip_prefix(INDENT_UNIT)
        .filter(|rest| !rest.starts_with(INDENT_UNIT))
        .and_then(|rest| rest.split_once(" | retry "))
        .ok_or_else(|| {
            format!("line 2 must be `<code> | retry <directive>` at one level: {line}")
        })?;
    Ok((
        serde_json::from_value(Value::String(code.to_owned()))?,
        serde_json::from_value(Value::String(retry.to_owned()))?,
    ))
}

#[path = "query/mod.rs"]
pub(crate) mod query;

/// Selects one symbol from captured declarations before a canonical read or engine walk.
pub(crate) async fn captured_seed(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    path: &str,
) -> TestResult<String> {
    let request = query::declaration(name, path);
    let answer = call_retrying_acceptance(
        client,
        tool_request("search", &serde_json::to_value(request)?),
    )
    .await?;
    let rows = query::rows(&answer)?;
    let mut selected = rows
        .iter()
        .filter(|row| query::literal(row, "name").ok() == Some(name))
        .filter(|row| {
            query::literal(row, "language").ok() != Some("python")
                || query::literal(row, "kind").ok() != Some("module")
        });
    let row = selected
        .next()
        .ok_or_else(|| format!("original declaration {name} at {path}: {answer}"))?;
    let symbol = query::iri(row, "symbol")?;
    assert!(
        selected.all(|row| query::iri(row, "symbol").is_ok_and(|identity| identity == symbol)),
        "one symbol {name} at {path}: {answer}"
    );
    assert!(
        !query::literal(row, "kind")?.is_empty(),
        "original kind: {row}"
    );
    assert!(
        !query::literal(row, "source")?.is_empty(),
        "original source: {row}"
    );
    let start = query::literal(row, "start")?.parse::<u64>()?;
    let end = query::literal(row, "end")?.parse::<u64>()?;
    assert!(start < end, "original byte range: {row}");
    let identity = query::iri(row, "symbol")?;
    let parsed = rift_protocol::identity::SymbolAddress::parse(identity)?;
    assert_eq!(parsed.as_str(), identity);
    assert!(
        answer["view"]["id"].is_string(),
        "captured query selection: {answer}"
    );
    Ok(identity.to_owned())
}

/// Selects the internal local owner used by the legacy traversal producer.
pub(crate) async fn captured_owner(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
    path: &str,
) -> TestResult<String> {
    let answer = call_retrying_acceptance(
        client,
        tool_request(
            "search_retrieval",
            &json!({"query": name, "target": "symbol", "paths": {"include": [path]}}),
        ),
    )
    .await?;
    let rows = answer["results"]
        .as_array()
        .ok_or("captured producer results")?;
    let identity = rows
        .iter()
        .find(|row| row["hit"]["symbol"]["name"] == name && row["path"] == path)
        .and_then(|row| row["hit"]["symbol"]["fqdn"].as_str())
        .ok_or_else(|| format!("captured owner {name} at {path}: {answer}"))?;
    Ok(rift_protocol::identity::SymbolAddress::parse(identity)?
        .as_str()
        .to_owned())
}

/// Reads syntax metadata and exact source text through the supported query surface.
pub(crate) async fn syntax_rows(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    id: &str,
    revision: Option<&str>,
) -> TestResult<Vec<Value>> {
    let mut params = rift_protocol::query::QueryParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
        query: format!(
            "SELECT (<{id}> AS ?symbol) ?index ?kind ?language ?source ?unit ?start ?end ?parent {{ ?element a :SyntaxElement; :of <{id}>; :index ?index; :kind ?kind; :language ?language; :source ?source; :range [ :unit ?unit; :start ?start; :end ?end ] OPTIONAL {{ ?element :parent ?parent_element . ?parent_element :index ?parent }} }} ORDER BY ?unit ?start ?index"
        ),
        max_results: rift_protocol::query::QUERY_MAX_RESULTS,
        ..Default::default()
    };
    params.revision = revision
        .map(rift_protocol::revision::Revision::parse)
        .transpose()?;
    if let Some(owner) = params
        .revision
        .as_ref()
        .and_then(rift_protocol::revision::Revision::owner)
    {
        use rift_protocol::identity::SymbolNamespace;
        params.context = match &owner {
            SymbolNamespace::Package { manager, name, .. } => SymbolNamespace::registry_package(
                manager,
                SymbolNamespace::default_registry(manager).ok_or("fixture package registry")?,
                name,
            )?,
            _ => owner.with_registry(None)?,
        };
    }
    let mut rows = Vec::new();
    let mut pages = None;
    loop {
        let answer = query_after_population(client, &params).await?;
        let page = answer["pagination"]["page"].as_u64().ok_or("syntax page")?;
        let total_pages = answer["pagination"]["pages"]
            .as_u64()
            .ok_or("syntax pages")?;
        assert_eq!(page, params.page, "syntax page preserves selection");
        if let Some(expected) = pages {
            assert_eq!(total_pages, expected, "syntax page count is stable");
        }
        pages = Some(total_pages);
        rows.extend_from_slice(query::rows(&answer)?);
        if page >= total_pages {
            return Ok(rows);
        }
        params.page += 1;
        let revision = answer["revision"].as_str().ok_or("syntax revision")?;
        if let Some(selected) = &params.revision {
            assert_eq!(
                selected.to_string(),
                revision,
                "syntax pages preserve state"
            );
        }
        params.revision = Some(rift_protocol::revision::Revision::parse(revision)?);
    }
}
