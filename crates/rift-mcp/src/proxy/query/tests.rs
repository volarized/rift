use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rift_protocol::configuration::{ProjectsConfiguration, ServerConfiguration};
use rift_protocol::lock::ProductIdentity;
use rift_protocol::query::{QueryAnswer, QueryResult};
use rmcp::ErrorData;
use rmcp::ServiceExt as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer, RunningService};
use serde_json::{Value, json};

use super::super::{RiftProxy, Upstream, projects::Registrations};
use crate::output::OutputPolicy;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One tool call an upstream received: the tool, then its arguments.
type ReceivedCall = (String, Value);

/// An upstream that records every tool call it receives. It answers a pattern search
/// with one `beacon` hit and a forwarded query with no binding.
#[derive(Clone, Default)]
struct RecordingUpstream {
    received: Arc<Mutex<Vec<ReceivedCall>>>,
    /// The revision its pattern search names, as a served project names its own.
    revision: Option<String>,
    root: String,
    publications: Vec<&'static str>,
    empty: bool,
    symbol: Option<String>,
    /// Answers the revision a call asks for, with a symbol named after it.
    pinned: bool,
}

impl RecordingUpstream {
    fn received(&self) -> Vec<ReceivedCall> {
        self.received
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl RecordingUpstream {
    fn candidate_response(
        &self,
        retrieval: &Value,
        publication: rift_protocol::context::PublicationAgreement,
        call: usize,
    ) -> CallToolResponse {
        let view = rift_protocol::symbol_read::CapturedView {
            id: rift_protocol::symbol_read::CapturedViewId::parse(&format!(
                "project.{}",
                crate::http::mint_token().expect("view token")
            ))
            .expect("view"),
            expires_at: "2099-01-01T00:00:00Z".into(),
        };
        let mut inputs = rift_server::SearchCandidateInputs::default();
        if !self.empty {
            inputs.precise.push(rift_server::SearchCandidateInput {
                kind: rift_ranking::RankingInputKind::Identifier,
                order: vec![rift_server::SearchCandidateItem {
                    hit: serde_json::from_value(retrieval["results"][0].clone()).expect("hit"),
                    ranked: rift_ranking::RankedIdentity::new(
                        rift_ranking::DocumentIdentity::new("beacon").expect("identity"),
                        rift_ranking::FieldSet::of(rift_ranking::SearchableField::Name),
                    ),
                }],
            });
        }
        let global = if let rift_protocol::context::PublicationAgreement::Read(evidence) =
            publication
        {
            let mut global_inputs = inputs.clone();
            for item in global_inputs
                .precise
                .iter_mut()
                .flat_map(|input| &mut input.order)
            {
                if let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &mut item.hit.hit {
                    symbol.fqdn = Some(
                        rift_protocol::identity::SymbolAddress::parse(
                            "rift://symbol/rust/beacon#beacon",
                        )
                        .expect("package identity"),
                    );
                    symbol.registry = Some(
                        rift_protocol::identity::Registry::parse("crates.io").expect("registry"),
                    );
                    symbol.origin = serde_json::from_value(json!({"location":"dependency","source_kind":"authored","package":{"manager":"cargo","registry":"crates.io","name":"beacon","version":"1.0.0"}})).expect("release");
                }
            }
            Some(crate::global::candidates::SearchCandidatePool {
                namespace: None,
                backend: "global".into(),
                root: self.root.clone(),
                view: rift_protocol::symbol_read::CapturedView {
                    id: rift_protocol::symbol_read::CapturedViewId::parse(&format!(
                        "global.read{call}"
                    ))
                    .expect("view"),
                    expires_at: view.expires_at.clone(),
                },
                revision: None,
                publication: Some(evidence),
                inputs: global_inputs,
            })
        } else {
            None
        };
        let response = crate::server::candidates::SearchCandidateResponse {
            root: self.root.clone(),
            namespace: rift_protocol::identity::SymbolNamespace::Local,
            view,
            revision: None,
            inputs,
            ranking: rift_protocol::configuration::RankingConfiguration::default(),

            global,
        };
        let result =
            CallToolResult::structured(serde_json::to_value(response).expect("candidate response"));
        result.into()
    }
}

impl rmcp::ServerHandler for RecordingUpstream {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> {
        let arguments = Value::Object(request.arguments.clone().unwrap_or_default());
        self.received
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((request.name.to_string(), arguments));
        let call = self
            .received()
            .iter()
            .filter(|(tool, _)| tool == request.name.as_ref())
            .count()
            - 1;
        let publication = if self.publications.is_empty() {
            rift_protocol::context::PublicationAgreement::Unread
        } else {
            rift_protocol::context::PublicationAgreement::Read(
                rift_protocol::context::PublicationEvidence::new(
                    "analyzer-v1",
                    self.publications[call.min(self.publications.len() - 1)],
                )
                .expect("publication"),
            )
        };
        let mut retrieval = json!({
            "results": [{"hit":{"target":"symbol", "symbol":{
                "fqdn":"rift://symbol/rust/app/beacon", "language":"rust", "name":"beacon", "kind":"function"
            }}, "path":"lib.rs", "source":"fn beacon() {}", "range":{"start":0,"end":14}, "line":1}],
            "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 10}
        });
        if self.empty {
            retrieval["results"] = json!([]);
            retrieval["pagination"]["pages"] = json!(0);
            retrieval["pagination"]["total"] = json!(0);
        }
        if let Some(symbol) = &self.symbol {
            retrieval["results"][0]["hit"]["symbol"]["fqdn"] = json!(symbol);
        }
        if let Some(revision) = &self.revision {
            retrieval["revision"] = json!(revision);
        }
        if self.pinned
            && let Some(revision) = request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("revision"))
                .and_then(Value::as_str)
        {
            let commit = revision.rsplit('/').next().unwrap_or_default();
            retrieval["revision"] = json!(revision);
            retrieval["results"][0]["hit"]["symbol"]["fqdn"] =
                json!(format!("rift://symbol/rust/app#beacon_{commit}"));
        }
        std::future::ready(match request.name.as_ref() {
            "search_retrieval" => {
                let mut result = CallToolResult::structured(retrieval);
                crate::server::candidates::set_retrieval_publication(&mut result, &publication);
                Ok(result.into())
            }
            "search_candidates" => Ok(self.candidate_response(&retrieval, publication, call)),
            "change" => {
                let side = |name: &str| {
                    let value = request
                        .arguments
                        .as_ref()
                        .and_then(|arguments| arguments.get(name))
                        .cloned()
                        .unwrap_or_else(|| json!("worktree=."));
                    json!({"value": value, "worktree": "/work/example-project"})
                };
                Ok(CallToolResult::structured(json!({
                    "from": side("from"),
                    "to": side("to"),
                    "changes": [{"kind": "added", "after": {
                        "source": "rift://source?namespace=local&path=lib.rs#0-14",
                        "path": "lib.rs"
                    }}],
                    "total": 1,
                    "page": 1,
                    "pages": 1
                }))
                .into())
            }
            "search" => Ok(CallToolResult::structured(json!({
                "answer": {"result":"bindings", "variables":["symbol"], "bindings":[]},
                "total": 0,
                "page": 1,
                "pages": 0
            }))
            .into()),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            )),
        })
    }
}

/// A proxy for `root` that registered `registered_root` as `api`.
fn proxy_with_api(root: &Path, registered_root: &Path) -> TestResult<RiftProxy> {
    let mut saved = ProjectsConfiguration::default();
    saved.insert(
        "api".to_owned(),
        registered_root.to_string_lossy().into_owned(),
    );
    let registrations = Registrations::accept(root, &saved, &[], None)?;
    let identity = ProductIdentity {
        version: "0.0.11+b006b8433ba06679f06a3c7f0743d65634d32c34".to_owned(),
    };
    Ok(RiftProxy::with_configuration(
        root,
        identity,
        OutputPolicy::All,
        &ServerConfiguration::default(),
        registrations,
    ))
}

/// A proxy for `root` that registered `registered_root` as `api`, with the profile `docs`
/// that project defines in its own `rift.toml`.
fn proxy_with_api_profile(root: &Path, registered_root: &Path) -> TestResult<RiftProxy> {
    std::fs::create_dir_all(registered_root.join("docs"))?;
    std::fs::write(
        registered_root.join("rift.toml"),
        "[profiles.docs]\nroot = 'docs'\n",
    )?;
    let mut configuration = rift_protocol::configuration::WorkspaceConfiguration::default();
    configuration.projects.insert(
        "api".to_owned(),
        registered_root.to_string_lossy().into_owned(),
    );
    let registrations = Registrations::accept(root, &configuration.projects, &[], None)?
        .with_profiles(root, &configuration)?;
    let identity = ProductIdentity {
        version: "0.0.11+b006b8433ba06679f06a3c7f0743d65634d32c34".to_owned(),
    };
    Ok(RiftProxy::with_configuration(
        root,
        identity,
        OutputPolicy::All,
        &ServerConfiguration::default(),
        registrations,
    ))
}

/// An upstream whose pattern search answers the symbol `rift://symbol/rust/app#<name>`.
fn named_upstream(name: &str) -> RecordingUpstream {
    RecordingUpstream {
        symbol: Some(format!("rift://symbol/rust/app#{name}")),
        ..RecordingUpstream::default()
    }
}

/// A service whose `:context` names a registered project reads the backend of that project,
/// and one that names a profile beside it reads the backend of that project's profile; the
/// served project and the other backends are not read.
#[tokio::test]
async fn a_service_context_reads_the_project_and_the_profile_it_names() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    let (local, _local) = connect_upstream(&proxy, named_upstream("served")).await?;
    let (api, _api) = connect_upstream(&proxy.backends["api"], named_upstream("project")).await?;
    let (docs, _docs) =
        connect_upstream(&proxy.backends["api:docs"], named_upstream("profile")).await?;
    let symbols = |response: CallToolResponse| -> TestResult<Vec<String>> {
        let CallToolResponse::Complete(answer) = response else {
            return Err("the query answers a complete result".into());
        };
        let structured = answer.structured_content.ok_or("typed query result")?;
        Ok(structured["answer"]["bindings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|binding| binding["symbol"]["value"].as_str())
            .map(str::to_owned)
            .collect())
    };

    let project = proxy
        .query_forward(&pattern_search(":context 'project=api';")?)
        .await??;
    assert_eq!(symbols(project)?, ["rift://symbol/rust/app#project"]);
    assert_eq!(retrieval_scopes(&api), [json!("local")]);
    assert_eq!(tools(&docs), Vec::<String>::new());

    let profile = proxy
        .query_forward(&pattern_search(":context 'project=api&profile=docs';")?)
        .await??;
    assert_eq!(symbols(profile)?, ["rift://symbol/rust/app#profile"]);
    assert_eq!(retrieval_scopes(&docs), [json!("local")]);
    assert_eq!(tools(&api), ["search_retrieval"]);
    assert_eq!(
        tools(&local),
        Vec::<String>::new(),
        "the served project is not read"
    );
    Ok(())
}

/// A search whose context names a registered project beside a package goes to the backend
/// of that project, which reads the release; the project is left out of the context it
/// receives and the package stays.
#[tokio::test]
async fn a_project_context_with_a_package_reads_the_backend_of_the_project() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let (docs, _docs) = connect_recording_upstream(&proxy.backends["api:docs"]).await?;
    let search = |context: &str| -> TestResult<CallToolRequestParams> {
        let mut arguments = pattern_search("")?.arguments.unwrap_or_default();
        arguments.insert("context".to_owned(), json!(context));
        Ok(CallToolRequestParams::new("search").with_arguments(arguments))
    };

    proxy
        .query_forward(&search("project=api&package=pkg:cargo/serde@1.0.228")?)
        .await??;
    proxy
        .query_forward(&search(
            "project=api&profile=docs&package=pkg:cargo/serde@1.0.228",
        )?)
        .await??;
    for upstream in [&api, &docs] {
        let calls = upstream.received();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "search");
        assert_eq!(
            calls[0].1["context"],
            "worktree=.&package=pkg:cargo/serde@1.0.228"
        );
    }
    assert_eq!(tools(&local), Vec::<String>::new());
    Ok(())
}

/// A change whose contexts name a registered project is compared by the backend of that
/// project, which receives them without the project; the answer names the project in both
/// contexts and in each source. A side left out reads the same project, two different
/// projects are refused, and so is a project no registration names.
#[tokio::test]
async fn a_change_reads_the_registered_project_its_contexts_name() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let change = |arguments: Value| -> TestResult<CallToolRequestParams> {
        Ok(CallToolRequestParams::new("change").with_arguments(serde_json::from_value(arguments)?))
    };

    let CallToolResponse::Complete(answer) = proxy
        .routed_read(&change(json!({"from": "project=api&revision=HEAD"}))?)
        .await?
        .ok_or("a change in a registered project is routed")??
    else {
        return Err("the change answers a complete result".into());
    };
    let calls = api.received();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "change");
    assert_eq!(calls[0].1["from"], "worktree=.&revision=HEAD");
    assert_eq!(calls[0].1.get("to"), None);
    let structured = answer.structured_content.ok_or("typed change result")?;
    assert_eq!(
        structured["from"]["value"],
        "worktree=.&revision=HEAD&project=api"
    );
    assert_eq!(structured["to"]["value"], "worktree=.&project=api");
    assert_eq!(
        structured["changes"][0]["after"]["source"],
        "rift://source?namespace=local&project=api&path=lib.rs#0-14"
    );
    let text = &answer.content[0].as_text().ok_or("text answer")?.text;
    assert!(
        text.contains("worktree=.&revision=HEAD&project=api"),
        "{text}"
    );

    proxy
        .routed_read(&change(
            json!({"from": "project=api&revision=HEAD", "to": "project=api&profile=docs"}),
        )?)
        .await?
        .ok_or("both sides name the project")??;
    assert_eq!(api.received()[1].1["to"], "worktree=.&profile=docs");

    let mixed = proxy
        .routed_read(&change(
            json!({"from": "project=api&revision=HEAD", "to": "revision=main"}),
        )?)
        .await
        .err()
        .ok_or("two projects are refused")?;
    assert_eq!(mixed.slug().as_str(), "rift.server.read_invalid");
    let unknown = proxy
        .routed_read(&change(json!({"to": "project=web"}))?)
        .await
        .err()
        .ok_or("an unknown project is refused")?;
    assert_eq!(
        unknown.slug().as_str(),
        "rift.server.context_project_unknown"
    );
    assert!(
        unknown.message().contains("context: project=api"),
        "{}",
        unknown.message()
    );
    assert!(
        proxy
            .routed_read(&change(json!({"from": "revision=HEAD"}))?)
            .await?
            .is_none(),
        "a change in the served project stays with the next route"
    );
    assert_eq!(api.received().len(), 2);
    assert_eq!(tools(&local), Vec::<String>::new());
    Ok(())
}

/// Connects `backend` to a [`RecordingUpstream`] and returns that upstream with its
/// connection, which the caller holds for the life of the test.
async fn connect_recording_upstream(
    backend: &RiftProxy,
) -> TestResult<(
    RecordingUpstream,
    RunningService<RoleServer, RecordingUpstream>,
)> {
    connect_upstream(backend, RecordingUpstream::default()).await
}

/// Connects `backend` to `recording`, as [`connect_recording_upstream`] does.
async fn connect_upstream(
    backend: &RiftProxy,
    recording: RecordingUpstream,
) -> TestResult<(
    RecordingUpstream,
    RunningService<RoleServer, RecordingUpstream>,
)> {
    let (client_half, server_half) = tokio::io::duplex(64 * 1024);
    let (running, upstream) = tokio::join!(
        Box::pin(().serve(client_half)),
        Box::pin(recording.clone().serve(server_half))
    );
    let mut slot = backend.upstream.lock().await;
    slot.connected = Some(Upstream {
        running: running?,
        generation: 0,
    });
    slot.generation_next = 1;
    Ok((recording, upstream?))
}

/// A pattern search for `beacon` whose service carries `scope_input`, such as
/// `:scope 'local';`, or nothing.
fn pattern_search(scope_input: &str) -> TestResult<CallToolRequestParams> {
    let statement = format!(
        "SELECT ?symbol {{ SERVICE :search {{ ?hit :pattern 'beacon'; {scope_input} :target 'symbol'; :symbol ?symbol }} }}"
    );
    Ok(CallToolRequestParams::new("search")
        .with_arguments(serde_json::from_value(json!({"query": statement}))?))
}

/// A query over several projects reads through its searches alone: each other part is refused
/// by name before a project is asked.
#[tokio::test]
async fn a_query_over_several_projects_names_the_part_it_does_not_serve() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let (local, _local_connection) = connect_recording_upstream(&proxy).await?;
    let (api, _api_connection) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let search = "SERVICE :search { ?hit :pattern 'beacon'; :scope 'all'; :target 'symbol'; :symbol ?symbol }";
    for (statement, named) in [
        (
            format!("SELECT ?name {{ {search} ?symbol :name ?name }}"),
            "graph patterns outside SERVICE :search",
        ),
        (
            format!(
                "SELECT ?flow {{ {search} SERVICE :flows {{ ?flow :query 'beacon'; \
                 :steps ?step . ?step :value ?symbol }} }}"
            ),
            "SERVICE :flows",
        ),
    ] {
        let request = CallToolRequestParams::new("search")
            .with_arguments(serde_json::from_value(json!({"query": statement}))?);
        let error = proxy
            .query_forward(&request)
            .await
            .err()
            .ok_or("the combination is refused")?;
        assert_eq!(error.slug().as_str(), "rift.server.read_unsupported");
        assert!(error.message().contains(named), "{}", error.message());
    }
    assert!(local.received().is_empty());
    assert!(api.received().is_empty());
    Ok(())
}

#[tokio::test]
async fn service_context_resolves_a_worktree_revision_before_forwarding() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    rift_history::fixture::init(primary.path());
    std::fs::write(primary.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    rift_history::fixture::commit_all(primary.path(), "baseline");
    let expected = rift_history::Repository::open(primary.path())?
        .resolve_named("HEAD")?
        .revision()
        .commit_id();
    std::fs::write(primary.path().join("lib.rs"), "pub fn beacon() { }\n")?;
    rift_history::fixture::commit_all(primary.path(), "head");
    let agent = primary.path().join("agent-a");
    rift_history::fixture::git(
        primary.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent-a",
            agent.to_str().ok_or("worktree path")?,
            "HEAD",
        ],
    );
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let (local, _connection) = connect_recording_upstream(&proxy).await?;
    let response = proxy
        .query_forward(&pattern_search(
            ":context 'worktree=agent-a&revision=HEAD~1';",
        )?)
        .await??;
    assert_eq!(binding_count(response)?, 1);
    let calls = local.received();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "search_retrieval");
    assert_eq!(calls[0].1["revision"], expected);
    Ok(())
}

/// The page the search tool answered, read back with `max_results` rows a page.
fn tool_page(structured: Value, max_results: u64) -> TestResult<QueryResult> {
    match serde_json::from_value::<rift_protocol::query::QueryToolResult>(structured)?
        .into_result(max_results)
    {
        rift_protocol::query::QueryReadResult::Results(result) => Ok(*result),
        rift_protocol::query::QueryReadResult::Unavailable(_) => Err("a page".into()),
    }
}

/// The bindings one completed query answer carries.
fn binding_count(response: CallToolResponse) -> TestResult<usize> {
    let CallToolResponse::Complete(answer) = response else {
        return Err("the query answers a complete result".into());
    };
    let result: rift_protocol::query::QueryToolResult =
        serde_json::from_value(answer.structured_content.ok_or("typed query result")?)?;
    let rift_protocol::query::QueryToolResult::Page(result) = result else {
        return Err("the query answers a page".into());
    };
    let QueryAnswer::Bindings { bindings, .. } = result.answer else {
        return Err("the query answers bindings".into());
    };
    Ok(bindings.len())
}

/// The scope each `search_retrieval` call an upstream received names.
fn retrieval_scopes(upstream: &RecordingUpstream) -> Vec<Value> {
    upstream
        .received()
        .into_iter()
        .filter(|(tool, _)| tool == "search_retrieval")
        .map(|(_, arguments)| arguments["scope"].clone())
        .collect()
}

/// The tools an upstream was called with, in arrival order.
fn tools(upstream: &RecordingUpstream) -> Vec<String> {
    upstream
        .received()
        .into_iter()
        .map(|(tool, _)| tool)
        .collect()
}

/// `[search] default_scope = "all"` in the primary project's `rift.toml` sends a service
/// naming no `:scope` to every accepted project: the primary reads `all` and the registered
/// project reads its own tree.
#[tokio::test]
async fn test_default_scope_all_routes_an_unnamed_scope_to_every_accepted_project() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope = \"all\"\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let (local, _local_connection) = connect_recording_upstream(&proxy).await?;
    let (api, _api_connection) = connect_recording_upstream(&proxy.backends["api"]).await?;

    let answer = proxy.query_forward(&pattern_search("")?).await??;

    assert_eq!(binding_count(answer)?, 2, "one hit from each project");
    assert_eq!(tools(&local), ["search_retrieval"]);
    assert_eq!(retrieval_scopes(&local), [json!("all")]);
    assert_eq!(tools(&api), ["search_retrieval"]);
    assert_eq!(retrieval_scopes(&api), [json!("local")]);
    Ok(())
}

/// A service naming `:scope` keeps it under a configured default: the proxy forwards the
/// statement to the primary project unchanged and asks no other project.
#[tokio::test]
async fn test_default_scope_all_leaves_a_named_scope_with_the_primary_project() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope = \"all\"\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let (local, _local_connection) = connect_recording_upstream(&proxy).await?;
    let (api, _api_connection) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let request = pattern_search(":scope 'local';")?;

    let answer = proxy.query_forward(&request).await??;

    assert_eq!(binding_count(answer)?, 0);
    let forwarded = Value::Object(request.arguments.clone().unwrap_or_default());
    assert_eq!(local.received(), [("search".to_owned(), forwarded)]);
    assert!(api.received().is_empty(), "{:?}", api.received());
    Ok(())
}

/// With no `default_scope` configured, a service naming no `:scope` reads the primary
/// project alone.
#[tokio::test]
async fn test_an_unnamed_scope_stays_with_the_primary_project_by_default() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let (local, _local_connection) = connect_recording_upstream(&proxy).await?;
    let (api, _api_connection) = connect_recording_upstream(&proxy.backends["api"]).await?;

    let answer = proxy.query_forward(&pattern_search("")?).await??;

    assert_eq!(binding_count(answer)?, 0);
    assert_eq!(tools(&local), ["search"]);
    assert!(api.received().is_empty(), "{:?}", api.received());
    Ok(())
}

/// A combined query names its context under the heading. Every page reads that context.
#[tokio::test]
async fn test_a_combined_query_pages_in_its_context() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope = \"all\"\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let revised = |digit: &str| RecordingUpstream {
        revision: Some(format!("{}.1", digit.repeat(16))),
        symbol: Some(format!("rift://symbol/rust/app#beacon_{digit}")),
        ..RecordingUpstream::default()
    };
    let (local, _local_connection) = connect_upstream(&proxy, revised("a")).await?;
    let (api, _api_connection) = connect_upstream(&proxy.backends["api"], revised("b")).await?;
    let paged = |page: u64| -> TestResult<CallToolRequestParams> {
        let mut arguments = pattern_search("")?.arguments.unwrap_or_default();
        arguments.insert("page".to_owned(), json!(page));
        arguments.insert("max_results".to_owned(), json!(1));
        Ok(CallToolRequestParams::new("search").with_arguments(arguments))
    };
    let result = |response: CallToolResponse| -> TestResult<QueryResult> {
        let CallToolResponse::Complete(answer) = response else {
            return Err("the query answers a complete result".into());
        };
        tool_page(answer.structured_content.ok_or("typed query result")?, 1)
    };

    let CallToolResponse::Complete(answered) = proxy.query_forward(&paged(1)?).await?? else {
        return Err("the query answers a complete result".into());
    };
    let text = &answered.content[0].as_text().ok_or("text answer")?.text;
    let line = "context: worktree=. (main worktree)";
    assert_eq!(text.lines().nth(1), Some(line), "{text}");
    assert_eq!(text.lines().nth(2), Some(""), "{text}");
    let first = result(CallToolResponse::Complete(answered))?;
    let main = rift_history::fixture::printed_folder(primary.path());
    let named = |answer: &QueryResult| {
        answer
            .context
            .as_ref()
            .map(|context| (format!("context: {context}"), context.worktree.clone()))
    };
    assert_eq!(named(&first), Some((line.to_owned(), main.clone())));
    let pagination = first.pagination.ok_or("first page pagination")?;
    assert_eq!((pagination.page, pagination.pages), (1, 2));

    let retained_view = proxy
        .query_routes
        .retained
        .lock()
        .expect("retained answers")[0]
        .view
        .id
        .clone();
    let second = result(proxy.query_forward(&paged(2)?).await??)?;
    assert_eq!(named(&second), Some((line.to_owned(), main)));
    let pagination = second.pagination.ok_or("second page pagination")?;
    assert_eq!((pagination.page, pagination.pages), (2, 2));
    assert_ne!(first.answer, second.answer, "pages partition the answer");
    let retained = proxy
        .query_routes
        .retained
        .lock()
        .expect("retained answers");
    assert_eq!(retained.len(), 1, "both pages use one evaluated answer");
    assert_eq!(
        retained[0].view.id, retained_view,
        "paging reuses the evaluated answer"
    );
    drop(retained);
    assert_eq!(
        tools(&local),
        ["search_retrieval"; 2],
        "each page reads the project"
    );
    assert_eq!(tools(&api), ["search_retrieval"; 2]);

    Ok(())
}

/// Every page names the worktree its context selects.
#[tokio::test]
async fn test_combined_query_pages_read_the_context_they_name() -> TestResult {
    let primary = tempfile::tempdir()?;
    let main = primary.path().canonicalize()?;
    rift_history::fixture::init(&main);
    std::fs::write(
        main.join("rift.toml"),
        "[search]\ndefault_scope = \"all\"\n",
    )?;
    rift_history::fixture::commit_all(&main, "add configuration");
    let linked_parent = tempfile::tempdir()?;
    let agent = linked_parent.path().join("agent-a");
    rift_history::fixture::git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            agent.to_str().ok_or("temporary path is UTF-8")?,
            "HEAD",
        ],
    );
    let agent = agent.canonicalize()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(&main, registered.path())?;
    let revised = |digit: &str| RecordingUpstream {
        revision: Some(format!("{}.1", digit.repeat(16))),
        symbol: Some(format!("rift://symbol/rust/app#beacon_{digit}")),
        ..RecordingUpstream::default()
    };
    let (local, _local_connection) = connect_upstream(&proxy, revised("a")).await?;
    let (api, _api_connection) = connect_upstream(&proxy.backends["api"], revised("b")).await?;
    let paged = |page: u64, context: Option<&str>| -> TestResult<CallToolRequestParams> {
        let mut arguments = pattern_search("")?.arguments.unwrap_or_default();
        arguments.insert("page".to_owned(), json!(page));
        arguments.insert("max_results".to_owned(), json!(1));
        if let Some(context) = context {
            arguments.insert("context".to_owned(), json!(context));
        }
        Ok(CallToolRequestParams::new("search").with_arguments(arguments))
    };
    let result = |response: CallToolResponse| -> TestResult<QueryResult> {
        let CallToolResponse::Complete(answer) = response else {
            return Err("the query answers a complete result".into());
        };
        tool_page(answer.structured_content.ok_or("typed query result")?, 10)
    };
    let worktree = |answer: &QueryResult| {
        answer
            .context
            .as_ref()
            .map(|context| (context.value.to_string(), context.worktree.clone()))
    };

    let first = result(proxy.query_forward(&paged(1, None)?).await??)?;
    assert_eq!(
        worktree(&first),
        Some((
            "worktree=. (main worktree)".to_owned(),
            rift_history::fixture::printed_folder(&main)
        ))
    );
    let second = result(
        proxy
            .query_forward(&paged(1, Some("worktree=agent-a"))?)
            .await??,
    )?;
    assert_eq!(
        worktree(&second),
        Some((
            "worktree=agent-a".to_owned(),
            rift_history::fixture::printed_folder(&agent)
        ))
    );
    assert_eq!(
        tools(&local),
        ["search_retrieval"; 2],
        "another context reads the projects again"
    );
    assert_eq!(tools(&api), ["search_retrieval"; 2]);
    Ok(())
}

/// Two services that exchange their contexts read the same producer revisions in another
/// order, and the answer follows the order.
#[tokio::test]
async fn test_services_that_swap_contexts_read_their_new_rows() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    rift_history::fixture::init(primary.path());
    std::fs::write(primary.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    rift_history::fixture::commit_all(primary.path(), "baseline");
    std::fs::write(primary.path().join("lib.rs"), "pub fn beacon() { }\n")?;
    rift_history::fixture::commit_all(primary.path(), "head");
    let repository = rift_history::Repository::open(primary.path())?;
    let commit = |name: &str| -> TestResult<String> {
        Ok(repository.resolve_named(name)?.revision().commit_id())
    };
    let (head, parent) = (commit("HEAD")?, commit("HEAD~1")?);
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let pinned = RecordingUpstream {
        pinned: true,
        ..RecordingUpstream::default()
    };
    let (local, _connection) = connect_upstream(&proxy, pinned).await?;
    let statement = |first: &str, second: &str| -> TestResult<CallToolRequestParams> {
        let service = |context: &str, variable: &str| {
            format!(
                "{{ SERVICE :search {{ ?hit :pattern 'beacon'; :context 'revision={context}'; :target 'symbol'; :symbol ?{variable} }} }}"
            )
        };
        let statement = format!(
            "SELECT ?first ?second {{ {} UNION {} }}",
            service(first, "first"),
            service(second, "second")
        );
        Ok(CallToolRequestParams::new("search")
            .with_arguments(serde_json::from_value(json!({"query": statement}))?))
    };
    let answered = |response: CallToolResponse| -> TestResult<String> {
        let CallToolResponse::Complete(answer) = response else {
            return Err("the query answers a complete result".into());
        };
        let structured = answer.structured_content.ok_or("typed query result")?;
        let first = structured["answer"]["bindings"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|binding| binding["first"]["value"].as_str())
            .ok_or("the first service binds a symbol")?
            .to_owned();
        Ok(first)
    };
    let symbol = |commit: &str| format!("rift://symbol/rust/app#beacon_{commit}");

    let ordered_first = answered(proxy.query_forward(&statement("HEAD~1", "HEAD")?).await??)?;
    let swapped_first = answered(proxy.query_forward(&statement("HEAD", "HEAD~1")?).await??)?;
    assert_eq!(ordered_first, symbol(&parent));
    assert_eq!(swapped_first, symbol(&head));
    assert_eq!(tools(&local), ["search_retrieval"; 4]);
    Ok(())
}

fn retained_answer(serial: u64, bytes: usize) -> super::RetainedAnswer {
    let mut key = [0; 32];
    key[..8].copy_from_slice(&serial.to_le_bytes());
    super::RetainedAnswer {
        key: key.to_vec(),
        view: rift_protocol::symbol_read::CapturedView {
            id: rift_protocol::symbol_read::CapturedViewId::parse(&format!("proxy.answer{serial}"))
                .expect("view"),
            expires_at: "2030-01-01T00:00:00Z".to_owned(),
        },
        expires: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2_000_000_000),
        bytes: vec![0; bytes].into(),
    }
}

#[test]
fn query_retention_uses_configured_count_and_lru() {
    let store = super::QueryRoutes::default();
    let limits = rift_server::RetainedViewLimits::new(2, 100);
    let now = std::time::SystemTime::UNIX_EPOCH;
    let first = retained_answer(0, 4).key;
    let second = retained_answer(1, 4).key;
    store.retain(retained_answer(0, 4), limits, now);
    store.retain(retained_answer(1, 4), limits, now);
    assert!(store.retained(&first, now).is_some());
    store.retain(retained_answer(2, 4), limits, now);
    assert!(store.retained(&first, now).is_some());
    assert!(store.retained(&second, now).is_none());
    assert!(store.retained(&retained_answer(2, 4).key, now).is_some());
}

#[test]
fn query_retention_accepts_more_than_the_default_count() {
    let store = super::QueryRoutes::default();
    let limits = rift_server::RetainedViewLimits::new(257, 1 << 20);
    let now = std::time::SystemTime::UNIX_EPOCH;
    for serial in 0..257 {
        store.retain(retained_answer(serial, 1), limits, now);
    }
    assert!(store.retained(&retained_answer(0, 1).key, now).is_some());
    assert!(store.retained(&retained_answer(256, 1).key, now).is_some());
}

#[test]
fn query_retention_uses_configured_bytes_and_preserves_views_on_refusal() {
    let store = super::QueryRoutes::default();
    let limits = rift_server::RetainedViewLimits::new(256, 72);
    let now = std::time::SystemTime::UNIX_EPOCH;
    store.retain(retained_answer(0, 4), limits, now);
    store.retain(retained_answer(1, 4), limits, now);
    assert!(store.retained(&retained_answer(0, 4).key, now).is_some());
    store.retain(retained_answer(2, 4), limits, now);
    assert!(store.retained(&retained_answer(1, 4).key, now).is_none());
    assert!(!store.retain(retained_answer(3, 73), limits, now));
    assert!(store.retained(&retained_answer(0, 4).key, now).is_some());
    assert!(store.retained(&retained_answer(2, 4).key, now).is_some());
    assert!(store.retained(&retained_answer(3, 73).key, now).is_none());
}

/// An answer over the byte bound is refused when it has a later page, which nothing could
/// answer, and stands when its one page is all of it.
#[test]
fn an_answer_too_large_to_keep_is_refused_only_with_later_pages() {
    let store = super::QueryRoutes::default();
    let limits = rift_server::RetainedViewLimits::new(2, 72);
    let page = |total| {
        rift_protocol::query::QueryReadResult::Results(Box::new(QueryResult {
            context: None,
            answer: rift_protocol::query::QueryAnswer::Bindings {
                variables: Vec::new(),
                bindings: Vec::new(),
            },
            view: None,
            revision: None,
            pagination: Some(rift_protocol::read::Pagination::new(1, 10, total)),
            warnings: Vec::new(),
        }))
    };
    let refused = store
        .keep(&page(11), retained_answer(0, 73), limits)
        .expect_err("the second page has no answer to read");
    assert!(
        refused.to_string().contains("too large to page"),
        "{refused}"
    );
    assert!(
        store
            .keep(&page(10), retained_answer(0, 73), limits)
            .is_ok()
    );
    assert!(store.keep(&page(11), retained_answer(0, 4), limits).is_ok());
}

#[test]
fn query_retention_accepts_more_than_the_old_aggregate_byte_bound() {
    let store = super::QueryRoutes::default();
    let limits = rift_server::RetainedViewLimits::new(2, 64 << 20);
    let now = std::time::SystemTime::UNIX_EPOCH;
    store.retain(retained_answer(0, 9 << 20), limits, now);
    store.retain(retained_answer(1, 9 << 20), limits, now);
    assert!(store.retained(&retained_answer(0, 0).key, now).is_some());
    assert!(store.retained(&retained_answer(1, 0).key, now).is_some());
}

#[tokio::test]
async fn proxy_retention_uses_the_primary_project_configuration() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search.query]\nretained_views = 2\nretained_size = '32mb'\n",
    )?;
    std::fs::write(
        registered.path().join("rift.toml"),
        "[search.query]\nretained_views = 1\nretained_size = '1mb'\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    assert_eq!(
        proxy.retention_limits().await?,
        rift_server::RetainedViewLimits::new(2, 32 << 20)
    );
    Ok(())
}

#[tokio::test]
async fn combined_query_refuses_a_later_page_of_a_released_answer() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope = 'all'\n[search.query]\nretained_views = 1\nretained_size = '1mb'\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let revised = |digit: &str| RecordingUpstream {
        revision: Some(format!("{}.1", digit.repeat(16))),
        ..RecordingUpstream::default()
    };
    let (local, _local_connection) = connect_upstream(&proxy, revised("a")).await?;
    let (api, _api_connection) = connect_upstream(&proxy.backends["api"], revised("b")).await?;
    let mut first = pattern_search("")?;
    first
        .arguments
        .get_or_insert_default()
        .insert("max_results".to_owned(), json!(1));
    assert_eq!(binding_count(proxy.query_forward(&first).await??)?, 1);
    let mut other = first.clone();
    let arguments = other.arguments.get_or_insert_default();
    let statement = format!(
        "{} ORDER BY ?symbol",
        arguments["query"].as_str().ok_or("statement")?
    );
    arguments.insert("query".to_owned(), json!(statement));
    assert_eq!(binding_count(proxy.query_forward(&other).await??)?, 1);
    let arguments = first.arguments.get_or_insert_default();
    arguments.insert("page".to_owned(), json!(2));
    let refused = proxy
        .query_forward(&first)
        .await
        .expect_err("another answer took the only place");
    assert!(
        refused.to_string().contains("read page 1 again"),
        "{refused}"
    );
    assert_eq!(tools(&local), ["search_retrieval"; 3]);
    assert_eq!(tools(&api), ["search_retrieval"; 3]);
    Ok(())
}

#[tokio::test]
async fn combined_graph_retrieval_requires_matching_publications_including_empty_results()
-> TestResult {
    for pattern in [false, true] {
        for empty in [false, true] {
            for changed in [false, true] {
                let primary = tempfile::tempdir()?;
                let registered = tempfile::tempdir()?;
                let proxy = proxy_with_api(primary.path(), registered.path())?;
                let local = RecordingUpstream {
                    root: primary
                        .path()
                        .canonicalize()?
                        .to_string_lossy()
                        .into_owned(),
                    publications: vec![
                        "corpus-v1",
                        if changed { "corpus-v2" } else { "corpus-v1" },
                    ],
                    empty,
                    ..Default::default()
                };
                let api = RecordingUpstream {
                    root: registered
                        .path()
                        .canonicalize()?
                        .to_string_lossy()
                        .into_owned(),
                    empty,
                    ..Default::default()
                };
                let (local, _local_connection) = connect_upstream(&proxy, local).await?;
                let (api, _api_connection) = connect_upstream(&proxy.backends["api"], api).await?;
                let field = if pattern { "pattern" } else { "query" };
                let statement = format!(
                    "SELECT ?symbol {{ SERVICE :search {{ ?one :{field} 'beacon'; :scope 'all'; :target 'symbol'; :symbol ?symbol }} SERVICE :search {{ ?two :{field} 'other'; :scope 'all'; :target 'symbol'; :symbol ?symbol }} }}"
                );
                let request = CallToolRequestParams::new("search")
                    .with_arguments(serde_json::from_value(json!({"query":statement}))?);
                let answer = proxy.query_forward(&request).await??;
                if changed {
                    let CallToolResponse::Complete(result) = answer else {
                        return Err("complete answer".into());
                    };
                    let result: rift_protocol::query::QueryToolResult =
                        serde_json::from_value(result.structured_content.ok_or("typed result")?)?;
                    assert!(matches!(result, rift_protocol::query::QueryToolResult::Unavailable(
                        rift_protocol::search_read::SearchUnavailable::Unavailable {
                            reason: rift_protocol::symbol_read::SymbolUnavailableReason::ReadFailed, ..
                        })), "pattern={pattern}, empty={empty}: {result:?}");
                } else {
                    // Both projects hold the same local address, one fact each, so each
                    // service binds it twice and the join pairs all four; the candidate
                    // read adds the raw fact without an address.
                    assert_eq!(
                        binding_count(answer)?,
                        if empty {
                            0
                        } else if pattern {
                            4
                        } else {
                            5
                        }
                    );
                }
                let tool = if pattern {
                    "search_retrieval"
                } else {
                    "search_candidates"
                };
                assert_eq!(tools(&local), [tool; 2]);
                assert_eq!(tools(&api), [tool; 2]);
            }
        }
    }
    Ok(())
}

/// The combined answer of several projects stops with its request while it writes their hits.
#[test]
fn a_cancelled_query_writes_no_hits_of_its_producers() -> TestResult {
    use rift_error::errors;
    use rift_search::sparql::{GraphLimits, GraphQuery, QueryCancellation};

    let limits = GraphLimits::default();
    let query = GraphQuery::parse(
        "SELECT ?hit { SERVICE :search { ?hit :pattern 'beacon' } }",
        &limits,
    )?;
    let result: rift_protocol::read::SearchResult = serde_json::from_value(json!({
        "results": [{"hit": {"target": "file", "size": 1}, "path": "a.rs"}],
        "pagination": {"page": 1, "pages": 1, "max_results": 1, "total": 1},
    }))?;
    let selected = [Box::new(result)];
    let cancellation = QueryCancellation::new();
    let (dataset, _) = super::retrieval_dataset(&query, &selected, limits, &cancellation)?;
    assert!(dataset.triple_count() > 0);

    cancellation.cancel();
    let error = super::retrieval_dataset(&query, &selected, limits, &cancellation)
        .expect_err("nobody waits for the query");
    assert_eq!(error.slug(), errors::search::query_cancelled::SLUG);
    Ok(())
}
