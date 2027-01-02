use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rift_protocol::configuration::{ProjectsConfiguration, ServerConfiguration};
use rift_protocol::lock::ProductIdentity;
use rift_protocol::query::{QueryAnswer, QueryResult};
use rmcp::ErrorData;
use rmcp::ServiceExt as _;
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer, RunningService};
use serde_json::{Value, json};

use super::super::{RiftProxy, Upstream, projects::Registrations};
use crate::failure::McpErrorExt as _;
use crate::output::OutputPolicy;
use crate::server::candidates::set_retrieval_publication;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One tool call an upstream received: the tool, then its arguments.
type ReceivedCall = (String, Value);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Retrieval {
    #[default]
    Whole,
    Parts,
    MovingPages,
    MovingHistory,
    Staged,
}

/// An upstream that records every tool call it receives. It answers a pattern search
/// with one `beacon` hit and a forwarded query with no binding.
#[derive(Clone, Default)]
struct RecordingUpstream {
    received: Arc<Mutex<Vec<ReceivedCall>>>,
    /// Take all final query workers as this producer answers.
    hold_workers: Option<(usize, Arc<tokio::sync::Semaphore>)>,
    /// The revision its pattern search names, as a served project names its own.
    revision: Option<String>,
    /// Served tree and indexed text revisions can advance independently.
    revisions: Option<
        Arc<
            Mutex<(
                rift_protocol::revision::Revision,
                rift_protocol::revision::Revision,
            )>,
        >,
    >,
    root: String,
    publications: Vec<&'static str>,
    empty: bool,
    symbol: Option<String>,
    /// Answers the revision a call asks for, with a symbol named after it.
    pinned: bool,
    /// Refuses candidates that do not fit the project budget.
    oversized: bool,
    retrieval: Retrieval,
    moving_parts: usize,
    moving_reason: Option<rift_protocol::symbol_read::SymbolUnavailableReason>,
    moving_staged: Option<std::path::PathBuf>,
    commit_after_first: Option<std::path::PathBuf>,
    staged_moves: usize,
    selected_context: Option<rift_protocol::context::AnswerContext>,
    source_bytes: usize,
    parts: Option<Parts>,
    part_wait: Option<std::time::Duration>,
    inspect_workers: Option<Arc<tokio::sync::Semaphore>>,
    available: Arc<Mutex<Vec<usize>>>,
    cancel_after_first: Option<tokio_util::sync::CancellationToken>,
}

#[derive(Clone, Copy)]
struct Parts {
    limit: usize,
    replace_view: bool,
}

impl RecordingUpstream {
    fn hold_query_workers(&self, call: usize) {
        if let Some((after, workers)) = &self.hold_workers
            && call == *after
        {
            assert_eq!(
                workers.forget_permits(super::QUERY_WORKERS),
                super::QUERY_WORKERS
            );
        }
    }

    fn received(&self) -> Vec<ReceivedCall> {
        self.received
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl RecordingUpstream {
    fn candidate_inputs(&self, retrieval: &Value) -> rift_server::SearchCandidateInputs {
        let mut inputs = rift_server::SearchCandidateInputs::default();
        if !self.empty {
            inputs.precise.push(rift_server::SearchCandidateInput {
                kind: rift_ranking::RankingInputKind::Identifier,
                order: vec![rift_server::SearchCandidateItem {
                    hit: Arc::new(
                        serde_json::from_value(retrieval["results"][0].clone()).expect("hit"),
                    ),
                    ranked: rift_ranking::RankedIdentity::new(
                        rift_ranking::DocumentIdentity::new("beacon").expect("identity"),
                        rift_ranking::FieldSet::of(rift_ranking::SearchableField::Name),
                    ),
                }],
            });
        }
        if self.parts.is_some() {
            let first = inputs.precise[0].order[0].clone();
            let mut second = first.clone();
            let hit = Arc::make_mut(&mut second.hit);
            let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &mut hit.hit else {
                unreachable!("symbol fixture");
            };
            symbol.fqdn = Some(
                rift_protocol::identity::SymbolAddress::parse("rift://symbol/rust/app#later")
                    .expect("second symbol"),
            );
            second.ranked = rift_ranking::RankedIdentity::new(
                rift_ranking::DocumentIdentity::new("later").expect("identity"),
                rift_ranking::FieldSet::of(rift_ranking::SearchableField::FileContent),
            );
            inputs.precise.push(rift_server::SearchCandidateInput {
                kind: rift_ranking::RankingInputKind::Lexical,
                order: vec![second, first],
            });
            inputs.broad = inputs.precise.clone();
        }
        inputs
    }

    fn candidate_response(
        &self,
        retrieval: &Value,
        request: &CallToolRequestParams,
        publication: rift_protocol::context::PublicationAgreement,
        call: usize,
    ) -> CallToolResponse {
        let request: crate::server::candidates::SearchCandidateRequest =
            serde_json::from_value(Value::Object(request.arguments.clone().expect("arguments")))
                .expect("candidate request");
        let view = request
            .view
            .unwrap_or_else(|| rift_protocol::symbol_read::CapturedView {
                id: rift_protocol::symbol_read::CapturedViewId::parse(&format!(
                    "project.{}",
                    crate::http::mint_token().expect("view token")
                ))
                .expect("view"),
                expires_at: "2099-01-01T00:00:00Z".into(),
            });
        let inputs = self.candidate_inputs(retrieval);
        let global = if let rift_protocol::context::PublicationAgreement::Read(evidence) =
            publication
        {
            let mut global_inputs = inputs.clone();
            for item in global_inputs
                .precise
                .iter_mut()
                .flat_map(|input| &mut input.order)
            {
                if let rift_protocol::read::SearchHitTarget::Symbol { symbol } =
                    &mut Arc::make_mut(&mut item.hit).hit
                {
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
                text_revision: None,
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
            text_revision: self.text_revision(retrieval),
            root: self.root.clone(),
            namespace: rift_protocol::identity::SymbolNamespace::Local,
            view,
            revision: None,
            inputs,
            ranking: rift_protocol::configuration::RankingConfiguration::default(),

            global,
        };
        let mut view = response.view.clone();
        if self.parts.is_some_and(|parts| parts.replace_view) && request.offset != 0 {
            view.id = rift_protocol::symbol_read::CapturedViewId::parse("changed.view")
                .expect("other view");
        }
        crate::server::candidates::candidate_part(
            &view,
            request.offset,
            &serde_json::to_vec(&response).expect("candidate response"),
            self.parts
                .map_or(crate::transport::ANSWER_BYTES_MAX, |parts| parts.limit),
            &self.root,
        )
        .expect("bounded part")
        .0
        .into()
    }
}

impl RecordingUpstream {
    fn retrieval(&self, request: &CallToolRequestParams) -> Value {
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
        if self.source_bytes > 0 {
            retrieval["results"][0]["source"] = Value::String("x".repeat(self.source_bytes));
        }
        if let Some(revision) = &self.revision {
            retrieval["revision"] = json!(revision);
        }
        if let Some(revisions) = &self.revisions {
            retrieval["revision"] = json!(revisions.lock().expect("revisions").0);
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
        retrieval
    }

    fn text_revision(&self, retrieval: &Value) -> Option<rift_protocol::revision::Revision> {
        match &self.revisions {
            Some(revisions) => Some(revisions.lock().expect("revisions").1.clone()),
            None => retrieval
                .get("revision")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .expect("text revision"),
        }
    }

    fn refused_candidates(&self) -> Result<CallToolResponse, ErrorData> {
        rift_error::errors::mcp::search_hits_too_large()
            .limit(1_usize)
            .searched(format!("the project at `{}`", self.root))
            .mcp()
            .tool_failure(rift_protocol::error::ErrorPhase::Read)
            .into_call_tool_result()
    }
}

impl RecordingUpstream {
    fn recorded_retrieval(
        &self,
        request: &CallToolRequestParams,
        mut retrieval: Value,
        publication: &rift_protocol::context::PublicationAgreement,
        call: usize,
    ) -> CallToolResponse {
        self.hold_query_workers(call);
        if call == 0
            && let Some(root) = &self.commit_after_first
        {
            std::fs::write(root.join("lib.rs"), "pub fn harbor() {}\n").expect("rename function");
            rift_history::fixture::commit_all(root, "rename lantern to harbor");
        }
        let after = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("after"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let moving_capture = self.recorded_staged_capture(&mut retrieval, call);
        let stale = moving_capture.as_ref().is_some_and(|current| {
            request
                .arguments
                .as_ref()
                .and_then(|args| args.get("capture"))
                .and_then(Value::as_str)
                .is_some_and(|held| held != current)
        });
        if stale || (after > 0 && call < self.moving_parts * 2) {
            let reason = self
                .moving_reason
                .unwrap_or(rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext);
            let mut result = CallToolResult::structured(json!({
                "outcome": "unavailable", "reason": reason
            }));
            set_retrieval_publication(&mut result, publication, &[]);
            return result.into();
        }
        if self.retrieval == Retrieval::MovingPages {
            let page = request
                .arguments
                .as_ref()
                .and_then(|args| args.get("page"))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            retrieval["pagination"] =
                json!({"page": page, "pages": 2, "max_results": 10000, "total": 2});
            retrieval["revision"] = json!(format!(
                "0123456789abcdef.{}",
                if call == 0 { 1 } else { 2 }
            ));
        }
        if self.retrieval == Retrieval::Parts {
            retrieval["pagination"]["total"] = json!(2);
            retrieval["results"][0]["hit"]["symbol"]["fqdn"] =
                json!(format!("rift://symbol/rust/app#part_{after}"));
        }
        if matches!(self.retrieval, Retrieval::Staged | Retrieval::MovingPages) {
            let capture = moving_capture.unwrap_or_else(|| {
                request
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("capture"))
                    .and_then(Value::as_str)
                    .map_or_else(|| format!("capture.{call}"), str::to_owned)
            });
            retrieval["view"] = json!({"id": capture, "expires_at": "2099-01-01T00:00:00Z"});
        }
        let generation = usize::from(call > 0);
        if self.retrieval == Retrieval::MovingHistory {
            retrieval["results"] = json!([{"hit":{"target":"commit", "commit":{
                "revision":"a".repeat(40),
                "message": if generation == 0 { "before trim" } else { "after trim" },
                "author":{"name":"Fixture", "email":"fixture@rift.invalid"},
                "timestamp":"2026-01-01T00:00:00Z", "paths":[]
            }}}]);
            retrieval["pagination"]["total"] = json!(1);
        }
        let text_revision = self.text_revision(&retrieval);
        let mut result = CallToolResult::structured(retrieval);
        if self.retrieval == Retrieval::MovingHistory {
            result.meta.get_or_insert_default().insert(
                crate::server::candidates::RETRIEVAL_HISTORY_KEY.to_owned(),
                json!(["primary", generation]),
            );
        }
        if let Some(context) = &self.selected_context {
            result.meta.get_or_insert_default().insert(
                crate::server::candidates::RETRIEVAL_CONTEXT_KEY.to_owned(),
                serde_json::to_value(context).expect("selected context"),
            );
        }

        if self.retrieval == Retrieval::Parts && after == 0 {
            result.meta.get_or_insert_default().insert(
                crate::server::candidates::RETRIEVAL_AFTER_KEY.to_owned(),
                json!(1),
            );
        }
        set_retrieval_publication(&mut result, publication, &[text_revision]);
        result.into()
    }

    fn recorded_staged_capture(&self, retrieval: &mut Value, call: usize) -> Option<String> {
        self.moving_staged.as_ref().map(|root| {
            if call % 2 == 1 && call / 2 < self.staged_moves.max(1) {
                std::fs::write(
                    root.join("lib.rs"),
                    format!("pub fn beacon_second() {{}} // {call}\n"),
                )
                .expect("new staged file");
                rift_history::fixture::git(root, &["add", "lib.rs"]);
            }
            let file = rift_history::Repository::open(root)
                .expect("repository")
                .select_source(rift_history::GitSourceState::Index, None)
                .expect("staged state")
                .file("lib.rs")
                .expect("selected file")
                .expect("staged file");
            let capture = format!("capture.{}", file.blob());
            let source = file.read_bytes(1024).expect("staged source");
            let name = if source == b"pub fn beacon_first() {}\n" {
                "beacon_first"
            } else {
                "beacon_second"
            };
            retrieval["results"][0]["hit"]["symbol"]["fqdn"] =
                json!(format!("rift://symbol/rust/app#{name}"));
            capture
        })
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
        let retrieval = self.retrieval(&request);
        let wait = self.part_wait;
        if call == 1
            && let Some(workers) = &self.inspect_workers
        {
            self.available
                .lock()
                .expect("workers")
                .push(workers.available_permits());
        }
        let cancel = self.cancel_after_first.clone();
        let response = match request.name.as_ref() {
            "search_candidates"
                if request
                    .arguments
                    .as_ref()
                    .is_some_and(|args| args.contains_key("release")) =>
            {
                Ok(CallToolResult::success(Vec::new()).into())
            }
            "search_retrieval" => {
                Ok(self.recorded_retrieval(&request, retrieval, &publication, call))
            }
            "search_candidates" if self.oversized => self.refused_candidates(),
            "search_candidates" => {
                Ok(self.candidate_response(&retrieval, &request, publication, call))
            }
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
        };
        async move {
            if let Some(wait) = wait {
                tokio::time::advance(wait).await;
            }
            if call == 1
                && let Some(cancel) = cancel
            {
                cancel.cancel();
                std::future::pending::<()>().await;
            }
            response
        }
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
        &crate::validation::ConfigurationState::accept(root).server_configuration(),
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
        .query_forward(&pattern_search(
            ":context 'project=api'; :scope 'local@api';",
        )?)
        .await??;
    assert_eq!(symbols(project)?, ["rift://symbol/rust/app#project"]);
    assert_eq!(retrieval_scopes(&api), [json!("local")]);
    assert_eq!(tools(&docs), Vec::<String>::new());

    let profile = proxy
        .query_forward(&pattern_search(
            ":context 'project=api&profile=docs'; :scope 'local@api:docs';",
        )?)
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

/// Contradicting project or profile selectors fail before either project is read.
#[tokio::test]
async fn a_service_refuses_a_scope_that_conflicts_with_its_context() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    for (context, scope) in [
        ("project=api", "local@web"),
        ("project=api&profile=docs", "local@api:other"),
    ] {
        let request = pattern_search(&format!(":context '{context}'; :scope '{scope}';"))?;
        let error = proxy
            .query_forward(&request)
            .await
            .err()
            .ok_or("conflicting selections")?;
        assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
        assert!(error.message().contains(context), "{error}");
        assert!(error.message().contains(scope), "{error}");
    }
    assert!(api.received().is_empty());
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
        assert_eq!(calls[0].1["context"], "package=pkg:cargo/serde@1.0.228");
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

#[tokio::test]
async fn a_local_flow_at_a_commit_reaches_the_server() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    rift_history::fixture::init(primary.path());
    std::fs::write(
        primary.path().join("index.ts"),
        "export function caller() {}\n",
    )?;
    rift_history::fixture::commit_all(primary.path(), "add caller");
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let (local, _connection) = connect_recording_upstream(&proxy).await?;
    let request =
        CallToolRequestParams::new("search").with_arguments(serde_json::from_value(json!({
            "query": "SELECT ?target { SERVICE :flows { ?flow :context 'revision=HEAD'; \
                      :from <rift://symbol/typescript/index#caller>; :steps ?step . \
                      ?step :index ?index; :value ?target } }"
        }))?);
    proxy.query_forward(&request).await??;
    assert_eq!(tools(&local), ["search"]);
    Ok(())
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

    // `HEAD` belongs to one worktree, so the service names which; a branch does not need to.
    let refused = proxy
        .query_forward(&pattern_search(":context 'revision=HEAD~1';")?)
        .await
        .err()
        .ok_or("a service context without worktree is refused")?;
    assert_eq!(refused.slug().as_str(), "rift.server.context_required");
    let response = proxy
        .query_forward(&pattern_search(":context 'revision=agent-a~1';")?)
        .await??;
    assert_eq!(binding_count(response)?, 1);
    let calls = local.received();
    let (_tool, last) = calls.last().ok_or("a forwarded search")?;
    assert_eq!(last["revision"], expected);
    Ok(())
}

/// A pattern search for `beacon` in `context` with one service for each of `services`, their
/// own contexts.
fn services_search(context: &str, services: &[&str]) -> TestResult<CallToolRequestParams> {
    let services = services
        .iter()
        .map(|service| {
            format!(
                "{{ SERVICE :search {{ ?hit :pattern 'beacon'; :context '{service}'; :target 'symbol'; :symbol ?symbol }} }}"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ");
    Ok(
        CallToolRequestParams::new("search").with_arguments(serde_json::from_value(json!({
            "query": format!("SELECT ?symbol {{ {services} }}"),
            "context": context,
        }))?),
    )
}

/// A repository in `root` with one commit, the tag `v1` and a second worktree, `agent-a`.
fn with_second_worktree(root: &Path) -> TestResult {
    rift_history::fixture::init(root);
    std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
    rift_history::fixture::commit_all(root, "baseline");
    rift_history::fixture::git(root, &["tag", "v1"]);
    let agent = root.join("agent-a");
    let folder = agent.to_str().ok_or("worktree path")?;
    rift_history::fixture::git(
        root,
        &["worktree", "add", "-q", "-b", "agent-a", folder, "HEAD"],
    );
    Ok(())
}

/// The own context of each service names a worktree when each one reads its own state, in a
/// query of the served project, of a registered one and of its profile: also when it parses
/// like the context of the call, and when a service before it is complete. The refusal comes
/// before a backend is asked. A branch, a tag and a commit need no worktree.
#[tokio::test]
async fn every_service_context_names_its_worktree_before_a_backend_is_asked() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    with_second_worktree(primary.path())?;
    with_second_worktree(registered.path())?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let (docs, _docs) = connect_recording_upstream(&proxy.backends["api:docs"]).await?;
    let commit = |root: &Path| -> TestResult<String> {
        Ok(rift_history::Repository::open(root)?
            .resolve_named("v1")?
            .revision()
            .commit_id())
    };

    let refused: [(&str, &[&str]); 5] = [
        ("worktree=agent-a", &["revision=HEAD"]),
        ("worktree=agent-a", &["staged=true"]),
        ("worktree=.&revision=HEAD", &["revision=HEAD"]),
        ("worktree=.&staged=true", &["staged=true"]),
        ("worktree=agent-a", &["revision=v1", "revision=HEAD"]),
    ];
    for (owner, root, upstream) in [
        ("", primary.path(), &local),
        ("&project=api", registered.path(), &api),
        ("&project=api&profile=docs", registered.path(), &docs),
    ] {
        for (call, services) in refused {
            let context = format!("{call}{owner}");
            let refusal = proxy
                .query_forward(&services_search(&context, services)?)
                .await
                .err()
                .ok_or("a service context without worktree is refused")?;
            assert_eq!(
                refusal.slug().as_str(),
                "rift.server.context_required",
                "{context} {services:?}"
            );
        }
        assert_eq!(tools(upstream), Vec::<String>::new(), "{owner}");

        let accepted = [
            "revision=agent-a".to_owned(),
            "revision=v1".to_owned(),
            format!("revision={}", commit(root)?),
        ];
        for service in &accepted {
            let context = format!("worktree=.{owner}");
            proxy
                .query_forward(&services_search(&context, &[service])?)
                .await??;
        }
        assert_eq!(tools(upstream).len(), accepted.len(), "{owner}");
    }
    Ok(())
}

/// A service in a query of a registered project or of its profile reads the checkout its own
/// context names, live and staged. The proxy takes a ranked answer only from the folder it
/// routed the read to, so an upstream that answers as `agent-a` proves the route.
#[tokio::test]
async fn a_service_in_a_project_query_reads_the_checkout_it_names() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    std::fs::write(
        registered.path().join("docs/lib.rs"),
        "pub fn beacon() {}\n",
    )?;
    with_second_worktree(registered.path())?;
    let agent = registered.path().join("agent-a").canonicalize()?;
    let folder = |path: &Path| -> TestResult<String> {
        Ok(path.to_str().ok_or("a UTF-8 folder")?.to_owned())
    };

    for (owner, backend, root) in [
        ("project=api", "api", agent.clone()),
        ("project=api&profile=docs", "api:docs", agent.join("docs")),
    ] {
        let recording = RecordingUpstream {
            root: folder(&root)?,
            ..RecordingUpstream::default()
        };
        let (upstream, _connection) = connect_upstream(&proxy.backends[backend], recording).await?;
        let search = |call: &str, service: &str| -> TestResult<CallToolRequestParams> {
            let mut request = services_search(&format!("{call}&{owner}"), &[service])?;
            let arguments = request.arguments.get_or_insert_default();
            let statement = arguments["query"].as_str().ok_or("a statement")?;
            let ranked = statement.replace(":pattern", ":query");
            arguments.insert("query".to_owned(), json!(ranked));
            Ok(request)
        };

        let live = proxy
            .query_forward(&search("worktree=.", "worktree=agent-a")?)
            .await??;
        assert_eq!(binding_count(live)?, 1, "{owner}");
        let staged = proxy
            .query_forward(&search("worktree=.", "worktree=agent-a&staged=true")?)
            .await??;
        assert_eq!(binding_count(staged)?, 1, "{owner}");
        // A search under a package reads the live files of the worktree beside it.
        let package = "worktree=agent-a&package=pkg:cargo/serde@1.0.228";
        let beside = proxy
            .query_forward(&search("worktree=.", package)?)
            .await??;
        assert_eq!(binding_count(beside)?, 1, "{owner}");
        assert_eq!(
            tools(&upstream),
            ["search_candidates", "search_retrieval", "search_retrieval"]
        );
        assert_eq!(upstream.received()[2].1["context"], package, "{owner}");
        let revision = serde_json::to_value(rift_protocol::revision::Revision::staged())?;
        assert_eq!(upstream.received()[1].1["revision"], revision, "{owner}");

        // The checkout of the call, by its name or its folder, stays with the backend.
        let called = format!("worktree={}", folder(&agent)?);
        proxy
            .query_forward(&search(&called, "worktree=agent-a&staged=true")?)
            .await??;
        assert_eq!(tools(&upstream).last().map(String::as_str), Some("search"));
    }
    Ok(())
}

/// A search for `beacon` in `context` with one service for each of `services`, the inputs
/// each one selects.
fn selected_search(context: &str, services: &[&str]) -> TestResult<CallToolRequestParams> {
    let services = services
        .iter()
        .map(|inputs| {
            format!("{{ SERVICE :search {{ ?hit {inputs} :target 'symbol'; :symbol ?symbol }} }}")
        })
        .collect::<Vec<_>>()
        .join(" UNION ");
    Ok(
        CallToolRequestParams::new("search").with_arguments(serde_json::from_value(json!({
            "query": format!("SELECT ?symbol {{ {services} }}"),
            "context": context,
        }))?),
    )
}

/// A service that selects packages keeps them in a query of a registered project whose other
/// service reads another checkout, and so does one that leaves its scope to that project: the
/// backend of the project gets the scope, and the served project is not read.
#[tokio::test]
async fn a_service_in_a_project_query_reads_the_packages_it_selects() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        registered.path().join("rift.toml"),
        "[search]\ndefault_scope = \"all\"\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    with_second_worktree(registered.path())?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let root = registered.path().canonicalize()?;
    let recording = RecordingUpstream {
        root: root.to_str().ok_or("a UTF-8 folder")?.to_owned(),
        ..RecordingUpstream::default()
    };
    let (api, _api) = connect_upstream(&proxy.backends["api"], recording).await?;
    let elsewhere = ":pattern 'lantern'; :scope 'local'; :context 'worktree=agent-a';";

    for (selected, scope) in [
        (":scope 'global';", "global"),
        (":scope 'all';", "all"),
        (":scope 'local';", "local"),
        ("", "all"),
    ] {
        let before = api.received().len();
        let pattern = format!(":pattern 'beacon'; {selected}");
        let ranked = format!(":query 'beacon'; {selected}");
        proxy
            .query_forward(&selected_search(
                "worktree=.&project=api",
                &[&pattern, &ranked, elsewhere],
            )?)
            .await??;
        let calls = api.received().split_off(before);
        let mut read = calls
            .iter()
            .map(|(tool, arguments)| {
                let request = match tool.as_str() {
                    "search_candidates" => &arguments["params"],
                    _ => arguments,
                };
                (
                    tool.as_str(),
                    request["scope"].as_str(),
                    request["pattern"].as_str(),
                )
            })
            .collect::<Vec<_>>();
        // The order in which the services are read says nothing about the answer.
        read.sort_unstable();
        assert_eq!(
            read,
            [
                ("search_candidates", Some(scope), None),
                ("search_retrieval", Some(scope), Some("beacon")),
                ("search_retrieval", Some("local"), Some("lantern")),
            ],
            "{selected}"
        );
    }
    assert_eq!(tools(&local), Vec::<String>::new());
    Ok(())
}

/// A context that names only a package names no worktree for the live files a search reads
/// under it, in the context of the service and in the one of the call. A search of packages
/// alone reads no file and needs none.
#[tokio::test]
async fn a_search_under_a_package_names_its_worktree_unless_it_reads_packages_alone() -> TestResult
{
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    with_second_worktree(primary.path())?;
    with_second_worktree(registered.path())?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let package = "package=pkg:cargo/serde@1.0.228";

    for (owner, upstream) in [("", &local), ("&project=api", &api)] {
        for (call, own) in [
            (
                format!("worktree=agent-a{owner}"),
                format!(":context '{package}';"),
            ),
            (format!("{package}{owner}"), String::new()),
        ] {
            let search = |scope: &str| {
                selected_search(&call, &[&format!(":pattern 'beacon'; {scope} {own}")])
            };
            for scope in ["", ":scope 'local';", ":scope 'all';"] {
                let refusal = proxy
                    .query_forward(&search(scope)?)
                    .await
                    .err()
                    .ok_or("live files of an unnamed worktree are refused")?;
                assert_eq!(
                    refusal.slug().as_str(),
                    "rift.server.context_required",
                    "{call} {own} {scope}"
                );
            }
            let before = tools(upstream).len();
            proxy.query_forward(&search(":scope 'global';")?).await??;
            assert_eq!(tools(upstream).len(), before + 1, "{call} {own}");
        }
        assert_eq!(tools(upstream).len(), 2, "{owner}");
    }
    Ok(())
}

/// A query without a service under only a package names its worktree when it reads the
/// project, as a list of symbols and a walk to callers do. One that follows a symbol of the
/// package outwards reads the release and needs none.
#[tokio::test]
async fn a_query_under_a_package_names_its_worktree_when_it_reads_the_project() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    with_second_worktree(primary.path())?;
    with_second_worktree(registered.path())?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let package = "package=pkg:cargo/serde@1.0.228";
    let symbol = "<rift://symbol/rust/serde#beacon>";

    for (owner, upstream) in [("", &local), ("&project=api", &api)] {
        let search = |worktree: &str, statement: &str| -> TestResult<CallToolRequestParams> {
            let context = format!("{worktree}{package}{owner}");
            let arguments = json!({"query": statement, "context": context});
            Ok(CallToolRequestParams::new("search")
                .with_arguments(serde_json::from_value(arguments)?))
        };
        let listed = "SELECT ?symbol { ?symbol a :Symbol }";
        for statement in [
            listed.to_owned(),
            "SELECT ?from ?to { ?from :calls+ ?to }".to_owned(),
            format!("SELECT ?from {{ ?from :calls {symbol} }}"),
        ] {
            let refusal = proxy
                .query_forward(&search("", &statement)?)
                .await
                .err()
                .ok_or("a query of an unnamed worktree is refused")?;
            assert_eq!(
                refusal.slug().as_str(),
                "rift.server.context_required",
                "{statement}"
            );
            assert!(refusal.to_string().contains("agent-a"), "{refusal}");
        }
        assert_eq!(tools(upstream), Vec::<String>::new(), "{owner}");

        let outwards = format!("SELECT ?to {{ {symbol} :calls ?to }}");
        proxy.query_forward(&search("", &outwards)?).await??;
        let named = search("worktree=.&", listed)?;
        proxy.query_forward(&named).await??;
        assert_eq!(tools(upstream), ["search", "search"], "{owner}");
    }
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

#[tokio::test]
async fn combined_pages_stop_waiting_for_a_worker_after_the_producers_answer() -> TestResult {
    use std::time::Duration;
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope='all'\n[server.timeouts]\nsearch='100ms'\n",
    )?;
    for page in [1, 2] {
        let mut proxy = proxy_with_api(primary.path(), registered.path())?;
        proxy.server = Arc::new(rift_server::load_configuration(primary.path())?.server);
        let workers = Arc::clone(&proxy.query_routes.blocking);
        let revised = |digit: &str| RecordingUpstream {
            revision: Some(format!("{}.1", digit.repeat(16))),
            symbol: Some(format!("rift://symbol/rust/app#beacon_{digit}")),
            ..RecordingUpstream::default()
        };
        let (_local, _local_connection) = connect_upstream(&proxy, revised("a")).await?;
        let mut last = revised("b");
        last.hold_workers = Some((page - 1, workers));
        let (_api, _api_connection) = connect_upstream(&proxy.backends["api"], last).await?;
        let mut arguments = pattern_search("")?.arguments.unwrap_or_default();
        arguments.insert("max_results".into(), json!(1));
        if page == 2 {
            // Let the first page finish, then leave the same answer retained.
            let first = CallToolRequestParams::new("search").with_arguments(arguments.clone());
            proxy.query_forward(&first).await??;
            assert_eq!(proxy.query_routes.retained.lock().expect("pages").len(), 1);
        }
        arguments.insert("page".into(), json!(page));
        let request = CallToolRequestParams::new("search").with_arguments(arguments);
        let error = tokio::time::timeout(Duration::from_secs(1), proxy.query_forward(&request))
            .await?
            .expect_err("the final worker is held");
        let text = error.to_string();
        assert!(
            text.contains("server.timeouts.search") && text.contains("100ms"),
            "{text}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_combined_page_tracks_the_registered_projects_settings() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let root = registered.path();
    rift_history::fixture::init(root);
    std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
    rift_history::fixture::commit_all(root, "first beacon");
    let proxy = proxy_with_api(primary.path(), root)?;
    let recording = RecordingUpstream {
        pinned: true,
        ..RecordingUpstream::default()
    };
    let (_api, _connection) = connect_upstream(&proxy.backends["api"], recording).await?;
    let request = selected_search(
        "worktree=.",
        &[":pattern 'beacon'; :context 'project=api&worktree=.&revision=HEAD';"],
    )?;
    proxy.query_forward(&request).await??;
    let key = || {
        proxy
            .query_routes
            .retained
            .lock()
            .expect("pages")
            .last()
            .expect("a retained search")
            .key
            .clone()
    };
    let first = key();
    proxy.query_forward(&request).await??;
    assert_eq!(first, key());
    std::fs::write(root.join("rift.toml"), "[source]\nexclude = ['other.rs']\n")?;
    proxy.query_forward(&request).await??;
    assert_ne!(first, key());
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

#[tokio::test]
async fn a_history_change_restarts_every_service_of_a_combined_query() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let changing = RecordingUpstream {
        retrieval: Retrieval::MovingHistory,
        ..RecordingUpstream::default()
    };
    let (local, _local_connection) = connect_upstream(&proxy, changing).await?;
    let (_api, _api_connection) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let statement = "SELECT ?message ?symbol {
        { SERVICE :search { ?a :target 'commit'; :query 'first'; :hit ?one .
            ?one :commit ?first . ?first :message ?message } }
        UNION { SERVICE :search { ?b :target 'symbol'; :context 'project=api';
            :pattern 'beacon'; :symbol ?symbol } }
        UNION { SERVICE :search { ?c :target 'commit'; :query 'second'; :hit ?two .
            ?two :commit ?second . ?second :message ?message } }
    }";
    let request = CallToolRequestParams::new("search")
        .with_arguments(serde_json::from_value(json!({"query": statement}))?);
    let CallToolResponse::Complete(result) = proxy.query_forward(&request).await?? else {
        return Err("expected a complete result".into());
    };
    let answer = result.structured_content.ok_or("typed query result")?;
    let bindings = answer["answer"]["bindings"].as_array().ok_or("bindings")?;
    assert_eq!(bindings.len(), 3);
    assert!(!answer.to_string().contains("before trim"));
    assert_eq!(tools(&local), ["search_retrieval"; 4]);
    Ok(())
}

#[tokio::test]
async fn two_services_keep_one_head_until_the_next_query() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let root = registered.path();
    rift_history::fixture::init(root);
    std::fs::write(root.join("lib.rs"), "pub fn lantern() {}\n")?;
    rift_history::fixture::commit_all(root, "add lantern");
    let head = || -> TestResult<String> {
        Ok(rift_history::Repository::open(root)?
            .resolve_named("HEAD")?
            .revision()
            .commit_id())
    };
    let before = head()?;
    let proxy = proxy_with_api(primary.path(), root)?;
    let recording = RecordingUpstream {
        pinned: true,
        commit_after_first: Some(root.to_path_buf()),
        ..RecordingUpstream::default()
    };
    let (api, _connection) = connect_upstream(&proxy.backends["api"], recording).await?;
    let request = selected_search(
        "worktree=.",
        &[
            ":pattern 'lantern'; :context 'project=api&worktree=.&revision=HEAD';",
            ":pattern 'harbor'; :context 'project=api&worktree=.&revision=HEAD';",
        ],
    )?;
    proxy.query_forward(&request).await??;
    let after = head()?;
    assert_ne!(before, after);
    proxy.query_forward(&request).await??;
    assert_eq!(tools(&api), ["search_retrieval"; 4]);
    for ((_, arguments), commit) in api
        .received()
        .iter()
        .zip([&before, &before, &after, &after])
    {
        assert_eq!(
            arguments["revision"],
            serde_json::to_value(rift_protocol::revision::Revision::commit(commit)?)?
        );
    }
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
            contexts: Vec::new(),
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
        "[search.query]\nretained_views = 2\n[server.limits]\nmemory = '2gb'\n",
    )?;
    std::fs::write(
        registered.path().join("rift.toml"),
        "[search.query]\nretained_views = 1\n[server.limits]\nmemory = '512mb'\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    assert_eq!(
        proxy.retention_limits().await?,
        rift_server::RetainedViewLimits::new(2, 2 << 30)
    );
    Ok(())
}

/// While both answers have a place, a query between two pages of another takes none of its
/// rows.
#[tokio::test]
async fn combined_query_reads_a_later_page_after_another_query() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope = 'all'\n[search.query]\nretained_views = 2\n[server.limits]\nmemory = '512mb'\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let revised = |digit: &str| RecordingUpstream {
        revision: Some(format!("{}.1", digit.repeat(16))),
        symbol: Some(format!("rift://symbol/rust/app#beacon_{digit}")),
        ..RecordingUpstream::default()
    };
    let (_local, _local_connection) = connect_upstream(&proxy, revised("a")).await?;
    let (_api, _api_connection) = connect_upstream(&proxy.backends["api"], revised("b")).await?;
    let result = |response: CallToolResponse| -> TestResult<QueryResult> {
        let CallToolResponse::Complete(answer) = response else {
            return Err("the query answers a complete result".into());
        };
        tool_page(answer.structured_content.ok_or("typed query result")?, 1)
    };
    let mut query = pattern_search("")?;
    query
        .arguments
        .get_or_insert_default()
        .insert("max_results".to_owned(), json!(1));
    let mut other = query.clone();
    let arguments = other.arguments.get_or_insert_default();
    let statement = format!(
        "{} ORDER BY ?symbol",
        arguments["query"].as_str().ok_or("statement")?
    );
    arguments.insert("query".to_owned(), json!(statement));

    let first = result(proxy.query_forward(&query).await??)?;
    result(proxy.query_forward(&other).await??)?;
    query
        .arguments
        .get_or_insert_default()
        .insert("page".to_owned(), json!(2));
    let second = result(proxy.query_forward(&query).await??)?;
    let pagination = second.pagination.ok_or("second page pagination")?;
    assert_eq!((pagination.page, pagination.pages), (2, 2));
    assert_ne!(first.answer, second.answer, "pages partition the answer");
    Ok(())
}

#[tokio::test]
async fn combined_query_refuses_a_later_page_of_a_released_answer() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search]\ndefault_scope = 'all'\n[search.query]\nretained_views = 1\n[server.limits]\nmemory = '512mb'\n",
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
    let arguments = first.arguments.get_or_insert_default();
    arguments.insert("page".to_owned(), json!(9));
    let past = proxy.query_forward(&first).await??;
    assert_eq!(binding_count(past)?, 0, "a page past the last is empty");
    assert_eq!(tools(&local), ["search_retrieval"; 4]);
    assert_eq!(tools(&api), ["search_retrieval"; 4]);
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

fn transfer_upstream(proxy: &RiftProxy) -> TestResult<RecordingUpstream> {
    Ok(RecordingUpstream {
        root: proxy
            .call_root()
            .ok_or("root")?
            .to_string_lossy()
            .into_owned(),
        parts: Some(Parts {
            limit: 640,
            replace_view: false,
        }),
        ..named_upstream("main")
    })
}

#[tokio::test]
async fn ranked_transfer_leaves_query_workers_free_between_parts() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let mut producer = transfer_upstream(&proxy)?;
    producer.inspect_workers = Some(Arc::clone(&proxy.query_routes.blocking));
    let (observed, _connection) = connect_upstream(&proxy, producer).await?;
    let params = serde_json::from_value(json!({"query":"beacon","scope":"local"}))?;
    ranked_page(&proxy, &params).await?;
    assert!(observed.received().len() > 1);
    assert_eq!(
        *observed.available.lock().expect("workers"),
        [super::QUERY_WORKERS]
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn ranked_transfer_parts_share_one_forward_deadline() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let mut producer = transfer_upstream(&proxy)?;
    producer.part_wait = Some(super::super::forward_budget(&proxy.server, "search") * 2 / 3);
    let (observed, _connection) = connect_upstream(&proxy, producer).await?;
    let params = serde_json::from_value(json!({"query":"beacon","scope":"local"}))?;
    let answer = proxy.captured_search(&params).await;
    assert!(observed.received().len() >= 2);
    let Err(super::ProducerFailure::Internal(error)) = answer else {
        return Err("the second part outlived the project deadline".into());
    };
    assert_eq!(
        error.slug(),
        rift_error::errors::mcp::forward_unanswered::SLUG
    );
    Ok(())
}

#[tokio::test]
async fn ranked_transfer_cancelling_a_pending_part_returns_the_view() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let mut producer = transfer_upstream(&proxy)?;
    let token = tokio_util::sync::CancellationToken::new();
    producer.cancel_after_first = Some(token.clone());
    let (observed, _connection) = connect_upstream(&proxy, producer).await?;
    let params = serde_json::from_value(json!({"query":"beacon","scope":"local"}))?;
    assert!(
        crate::blocking::answering(token, proxy.captured_search(&params))
            .await
            .is_err()
    );
    for _ in 0..100 {
        if observed.received().len() >= 3 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let calls = observed.received();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].1["release"], calls[1].1["view"]);
    Ok(())
}

#[tokio::test]
async fn ranked_transfer_shares_server_memory_and_uses_the_selected_view_count() -> TestResult {
    use rift_server::RetainedViewLimits;

    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    with_second_worktree(primary.path())?;
    let selected = primary.path().join("agent-a").canonicalize()?;
    std::fs::write(
        primary.path().join("rift.toml"),
        "[search.query]\nretained_views = 2\n[server.limits]\nmemory = '2gb'\n",
    )?;
    std::fs::write(
        selected.join("rift.toml"),
        "[search.query]\nretained_views = 1\n[server.limits]\nmemory = '512mb'\n",
    )?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let route = super::super::CallRoute {
        forwarded_by: Some(Arc::clone(&proxy.root)),
        route: super::super::WorktreeRoute::for_root(&selected)?,
        projects: Vec::new(),
        checkouts: crate::context::ListedCheckouts::default(),
    };
    assert_eq!(
        proxy.retention_limits().await?,
        RetainedViewLimits::new(2, 2 << 30)
    );
    let routed = super::super::CALL_ROUTE
        .scope(route, proxy.retention_limits())
        .await?;
    assert_eq!(routed, RetainedViewLimits::new(1, 2 << 30));
    let linked = proxy_with_api(&selected, registered.path())?;
    assert_eq!(linked.retention_limits().await?, routed);
    Ok(())
}

#[tokio::test]
async fn ranked_transfer_charges_both_projects_to_the_server_memory_limit() -> TestResult {
    use rift_protocol::configuration::ByteSize;

    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let mut proxy = proxy_with_api(primary.path(), registered.path())?;
    let mut connections = Vec::new();
    for (name, backend) in [("main", &proxy), ("api", &proxy.backends["api"])] {
        let producer = RecordingUpstream {
            root: backend
                .call_root()
                .ok_or("root")?
                .to_string_lossy()
                .into_owned(),
            source_bytes: 600 << 10,
            ..named_upstream(name)
        };
        connections.push(connect_upstream(backend, producer).await?);
    }
    let params = serde_json::from_value(json!({"query":"beacon","scope":"all"}))?;
    Arc::make_mut(&mut proxy.server).limits.memory = ByteSize::from_bytes(1 << 20);
    let Err(super::ProducerFailure::Internal(error)) = proxy.captured_search(&params).await else {
        return Err("the combined hits exceed the server budget".into());
    };
    assert_eq!(
        error.slug(),
        rift_error::errors::mcp::search_hits_too_large::SLUG
    );
    assert!(
        error.to_string().contains("all searched projects together"),
        "{error}"
    );
    assert!(error.to_string().contains("1048576"), "{error}");
    Arc::make_mut(&mut proxy.server).limits.memory = ByteSize::from_bytes(2 << 20);
    let page = ranked_page(&proxy, &params).await?;
    assert_eq!(page.pagination.total, 2);
    assert_eq!(page.results.len(), 2);
    Ok(())
}

#[tokio::test]
async fn ranked_transfer_pages_the_original_scores_after_a_real_producer_changes() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let root = primary.path().canonicalize()?;
    crate::server::hermetic_workspace(&root, "[search.query]\nretained_views = 1\n")?;
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='beacons'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )?;
    let source = root.join("lib.rs");
    std::fs::write(
        &source,
        "pub fn beacon_first() {}\npub fn beacon_second() {}\n",
    )?;
    let proxy = proxy_with_api(&root, registered.path())?;
    let server =
        crate::server::RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default())
            .await?;
    let (client_half, server_half) = tokio::io::duplex(64 * 1024);
    let (running, upstream) = tokio::join!(
        Box::pin(().serve(client_half)),
        Box::pin(server.serve(server_half))
    );
    let _connection = upstream?;
    proxy.upstream.lock().await.connected = Some(Upstream {
        running: running?,
        generation: 0,
    });
    let mut params: rift_protocol::read::SearchParams = serde_json::from_value(json!({
        "query":"beacon","scope":"local","target":"symbol","max_results":2,"include":{"score":true}
    }))?;
    let original = ranked_page(&proxy, &params).await?;
    assert_eq!(original.results.len(), 2);
    assert!(original.results.iter().all(|hit| hit.score.is_some()));
    params.max_results = Some(1);
    let first = ranked_page(&proxy, &params).await?;
    assert_eq!(first.results, original.results[..1]);
    std::fs::write(&source, "pub fn beacon_replacement() {}\n")?;
    let mut other = proxy.clone();
    other.candidate_views = Arc::default();
    let changed = ranked_page(&other, &params).await?;
    assert_ne!(first.results, changed.results);
    assert_eq!(changed.pagination.total, 1);
    params.view = Some(first.view.as_ref().ok_or("first view")?.id.clone());
    params.page = 2;
    let second = ranked_page(&proxy, &params).await?;
    assert_eq!(second.results, original.results[1..]);
    assert_eq!(second.view, first.view);
    Ok(())
}

async fn large_ranked_search(query: bool) -> TestResult {
    const SOURCE_BYTES: usize = 6 << 20;
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(primary.path(), registered.path())?;
    let mut connections = Vec::new();
    for (name, backend) in [
        ("main", &proxy),
        ("api", &proxy.backends["api"]),
        ("docs", &proxy.backends["api:docs"]),
    ] {
        let recording = RecordingUpstream {
            root: backend
                .call_root()
                .ok_or("project root")?
                .to_string_lossy()
                .into_owned(),
            source_bytes: SOURCE_BYTES,
            ..named_upstream(name)
        };
        connections.push(connect_upstream(backend, recording).await?);
    }
    assert!(connections.len() * SOURCE_BYTES > crate::transport::INBOUND_FRAME_BYTES_MAX);
    if query {
        let statement = "SELECT ?symbol { SERVICE :search { ?hit :query 'beacon'; :scope 'all'; :target 'symbol'; :symbol ?symbol } }";
        let request = CallToolRequestParams::new("search").with_arguments(serde_json::from_value(
            json!({"query":statement,"max_results":1}),
        )?);
        assert_eq!(binding_count(proxy.query_forward(&request).await??)?, 1);
        return Ok(());
    }
    let mut params = serde_json::from_value(
        json!({"query":"beacon","scope":"all","max_results":1,"include":{"source":true,"score":true}}),
    )?;
    let first = ranked_page(&proxy, &params).await?;
    assert_eq!(first.pagination.total, u64::try_from(connections.len())?);
    assert_eq!(first.results.len(), 1);
    assert_eq!(
        first.results[0].source.as_ref().ok_or("source")?.len(),
        SOURCE_BYTES
    );
    params.view = Some(first.view.ok_or("first view")?.id);
    params.page = 2;
    let second = ranked_page(&proxy, &params).await?;
    assert_eq!(second.results.len(), 1);
    assert_ne!(second.results[0].hit, first.results[0].hit);
    assert_eq!(
        second.view.ok_or("same view")?.id,
        params.view.ok_or("view")?
    );
    Ok(())
}

#[tokio::test]
async fn ranked_search_pages_hits_larger_than_one_frame_across_projects() -> TestResult {
    large_ranked_search(false).await
}

#[tokio::test]
async fn ranked_search_query_pages_hits_larger_than_one_frame_across_projects() -> TestResult {
    large_ranked_search(true).await
}

async fn ranked_page(
    proxy: &RiftProxy,
    params: &rift_protocol::read::SearchParams,
) -> TestResult<Box<rift_protocol::read::SearchResult>> {
    let (rift_protocol::search_read::SearchReadResult::Results(page), _) = proxy
        .captured_search(params)
        .await
        .map_err(|error| format!("{error:?}"))?
    else {
        return Err("expected ranked hits".into());
    };
    Ok(page)
}

#[tokio::test]
async fn ranked_search_in_parts_keeps_the_same_hits_order_and_scores_on_later_pages() -> TestResult
{
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let mut answers = Vec::new();
    for limit in [crate::transport::ANSWER_BYTES_MAX, 640] {
        let proxy = proxy_with_api(primary.path(), registered.path())?;
        let mut connections = Vec::new();
        for (name, backend) in [("main", &proxy), ("api", &proxy.backends["api"])] {
            let recording = RecordingUpstream {
                root: backend
                    .call_root()
                    .ok_or("project root")?
                    .to_string_lossy()
                    .into_owned(),
                parts: Some(Parts {
                    limit,
                    replace_view: false,
                }),
                ..named_upstream(name)
            };
            connections.push(connect_upstream(backend, recording).await?);
        }
        let mut params: rift_protocol::read::SearchParams = serde_json::from_value(json!({
            "query":"beacon","scope":"all","max_results":2,"include":{"score":true}
        }))?;
        let first = ranked_page(&proxy, &params).await?;
        assert_eq!(first.pagination.total, 4);
        params.view = Some(first.view.ok_or("first view")?.id);
        params.page = 2;
        let before: Vec<_> = connections
            .iter()
            .map(|(producer, _)| producer.received())
            .collect();
        let second = ranked_page(&proxy, &params).await?;
        for ((producer, _), calls) in connections.iter().zip(before) {
            assert_eq!(
                producer.received(),
                calls,
                "the held ranking answers page two"
            );
        }
        let hits: Vec<_> = first.results.into_iter().chain(second.results).collect();
        assert_eq!(hits.len(), 4);
        assert!(hits.iter().all(|hit| hit.score.is_some()));
        assert_ne!(hits[0].score, hits[3].score);
        answers.push(hits);
        for (upstream, _) in connections {
            let calls = upstream.received();
            assert_eq!(calls.len() == 1, limit > 640);
            assert!(calls[0].1.get("view").is_none());
            if calls.len() == 1 {
                continue;
            }
            let view = &calls[1].1["view"];
            assert!(view["id"].is_string());
            assert!(
                calls
                    .iter()
                    .skip(1)
                    .all(|(_, arguments)| &arguments["view"] == view)
            );
        }
    }
    assert_eq!(answers[0], answers[1]);
    Ok(())
}

#[tokio::test]
async fn ranked_search_rejects_a_part_from_another_view() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let recording = RecordingUpstream {
        root: primary
            .path()
            .canonicalize()?
            .to_string_lossy()
            .into_owned(),
        parts: Some(Parts {
            limit: 640,
            replace_view: true,
        }),
        ..named_upstream("main")
    };
    let (upstream, _connection) = connect_upstream(&proxy, recording).await?;
    let params = serde_json::from_value(json!({"query":"beacon","scope":"local"}))?;
    let Err(super::ProducerFailure::Internal(error)) = proxy.captured_search(&params).await else {
        return Err("a different view must fail".into());
    };
    assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
    assert!(error.to_string().contains("another view"), "{error}");
    assert_eq!(upstream.received().len(), 2);
    Ok(())
}

/// The combined search forwards the project refusal and does not retry.
#[tokio::test]
async fn a_project_whose_hits_exceed_its_budget_is_asked_once() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let upstream = |root: &Path, oversized| -> TestResult<RecordingUpstream> {
        Ok(RecordingUpstream {
            root: root.canonicalize()?.to_string_lossy().into_owned(),
            oversized,
            ..Default::default()
        })
    };
    let (local, _local_connection) =
        connect_upstream(&proxy, upstream(primary.path(), false)?).await?;
    let (api, _api_connection) =
        connect_upstream(&proxy.backends["api"], upstream(registered.path(), true)?).await?;
    let statement = "SELECT ?hit { SERVICE :search { ?hit :query 'beacon'; :scope 'all' } }";
    let request = CallToolRequestParams::new("search")
        .with_arguments(serde_json::from_value(json!({"query": statement}))?);

    let CallToolResponse::Complete(refused) = proxy.query_forward(&request).await?? else {
        return Err("the search must complete".into());
    };

    let (error, identity) =
        crate::output::completed_failure(&refused).ok_or("the project refuses its hits")?;
    assert_eq!(
        identity,
        rift_error::errors::mcp::search_hits_too_large::SLUG.as_str()
    );
    assert!(error.message.contains(&api.root), "{}", error.message);
    assert_eq!(tools(&local), ["search_candidates"]);
    assert_eq!(tools(&api), ["search_candidates"]);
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
    let selected = [result];
    let cancellation = QueryCancellation::new();
    let (dataset, _) = super::retrieval_dataset(&query, &selected, limits, &cancellation)?;
    assert!(dataset.triple_count() > 0);

    cancellation.cancel();
    let error = super::retrieval_dataset(&query, &selected, limits, &cancellation)
        .expect_err("nobody waits for the query");
    assert_eq!(error.slug(), errors::search::query_cancelled::SLUG);
    Ok(())
}

/// Every project of an `all` search must be readable before any producer is asked.
/// A missing folder refuses the whole answer with its registration and a way out (#2019).
#[tokio::test]
async fn all_scope_refuses_a_missing_folder_before_reading_any_project() -> TestResult {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let registered = directory.path().join("api");
    std::fs::create_dir(&primary)?;
    std::fs::create_dir(&registered)?;
    let proxy = proxy_with_api(&primary, &registered)?;
    let (local, _local) = connect_recording_upstream(&proxy).await?;
    let (api, _api) = connect_recording_upstream(&proxy.backends["api"]).await?;
    let absolute = rift_core::without_verbatim_prefix(&registered.canonicalize()?)
        .display()
        .to_string();
    std::fs::rename(&registered, directory.path().join("parked"))?;
    let request = pattern_search(":scope 'all';")?;
    let error = proxy
        .query_forward(&request)
        .await
        .expect_err("the entire search is refused");
    assert_eq!(
        error.slug(),
        rift_error::errors::core::configuration_invalid::SLUG
    );
    let text = error.to_string();
    for detail in [
        "api",
        &absolute,
        "restore the folder",
        "one available project",
        "own scope",
    ] {
        assert!(text.contains(detail), "{text}");
    }
    assert!(local.received().is_empty());
    assert!(api.received().is_empty());
    Ok(())
}

/// The producer's tree can move without changing its indexed text (#2022).
#[tokio::test]
async fn tree_revision_alone_does_not_invalidate_combined_pages() -> TestResult {
    use rift_protocol::revision::Revision;

    for (predicate, scope) in [
        ("pattern", "local"),
        ("query", "local"),
        ("pattern", "all"),
        ("query", "all"),
    ] {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = proxy_with_api(primary.path(), registered.path())?;
        let initial = Revision::tree("aaaaaaaaaaaaaaaa.1")?;
        let revisions = Arc::new(Mutex::new((initial.clone(), initial.clone())));
        let local = RecordingUpstream {
            root: primary
                .path()
                .canonicalize()?
                .to_string_lossy()
                .into_owned(),
            revisions: Some(Arc::clone(&revisions)),
            symbol: Some("rift://symbol/rust/app#beacon_a".into()),
            ..RecordingUpstream::default()
        };
        let api = RecordingUpstream {
            root: registered
                .path()
                .canonicalize()?
                .to_string_lossy()
                .into_owned(),
            revision: Some("bbbbbbbbbbbbbbbb.1".into()),
            symbol: Some("rift://symbol/rust/app#beacon_b".into()),
            ..RecordingUpstream::default()
        };
        let (_local, _local_connection) = connect_upstream(&proxy, local).await?;
        let (_api, _api_connection) = connect_upstream(&proxy.backends["api"], api).await?;
        let service = |context: &str| {
            format!(
                "{{ SERVICE :search {{ ?hit :{predicate} 'beacon'; :scope '{scope}'; {context} :target 'symbol'; :symbol ?symbol }} }}"
            )
        };
        let statement = format!(
            "SELECT ?symbol {{ {} UNION {} }}",
            service(""),
            service(":context 'project=api';")
        );
        let mut request = CallToolRequestParams::new("search").with_arguments(
            serde_json::from_value(json!({"query": statement, "max_results": 1}))?,
        );
        assert_eq!(binding_count(proxy.query_forward(&request).await??)?, 1);
        let view = proxy.query_routes.retained.lock().expect("answers")[0]
            .view
            .id
            .clone();
        revisions.lock().expect("revisions").0 = Revision::tree("aaaaaaaaaaaaaaaa.2")?;
        request
            .arguments
            .get_or_insert_default()
            .insert("page".into(), json!(2));
        assert_eq!(binding_count(proxy.query_forward(&request).await??)?, 1);
        assert_eq!(
            proxy.query_routes.retained.lock().expect("answers")[0]
                .view
                .id,
            view
        );

        let edited = Revision::tree("aaaaaaaaaaaaaaaa.3")?;
        *revisions.lock().expect("revisions") = (edited.clone(), edited);
        let refusal = proxy
            .query_forward(&request)
            .await
            .expect_err("indexed text changed");
        assert!(
            refusal.to_string().contains("read page 1 again"),
            "{refusal}"
        );
    }
    Ok(())
}

#[test]
fn staged_transport_offsets_can_pass_the_logical_page_bound() -> TestResult {
    let page: rift_protocol::read::SearchResult = serde_json::from_value(json!({
        "results":[{"hit":{"target":"file","size":1},"path":"lib.rs"}],
        "pagination":{"page":1,"pages":1,"max_results":u64::MAX,"total":10001}
    }))?;
    assert!(super::accept_producer_offset(&page, 10000, Some(10001), true).is_ok());
    assert!(super::accept_producer_offset(&page, 10000, Some(10001), false).is_err());
    Ok(())
}

#[tokio::test]
async fn retrieval_reads_the_first_unsent_row_before_finishing_a_page() -> TestResult {
    let directory = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(directory.path(), registered.path())?;
    let upstream = RecordingUpstream {
        retrieval: Retrieval::Parts,
        revision: Some("0123456789abcdef.1".to_owned()),
        ..RecordingUpstream::default()
    };
    let (_recording, _connection) = connect_upstream(&proxy, upstream.clone()).await?;
    let request = serde_json::from_value(json!({"pattern": "beacon", "target": "symbol"}))?;
    let (answer, _) = proxy
        .direct_producer(request)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let super::SearchReadResult::Results(page) = answer else {
        return Err("rows expected".into());
    };
    assert_eq!(page.results.len(), 2);
    assert_eq!(page.pagination.total, 2);
    let calls = upstream.received();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1["after"], json!(1));
    Ok(())
}

#[tokio::test]
async fn moved_retrieval_parts_restart_from_the_first_row_at_most_twice() -> TestResult {
    for (moves, count, reason) in [
        (
            1,
            4,
            rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
        ),
        (
            1,
            4,
            rift_protocol::symbol_read::SymbolUnavailableReason::ViewExpired,
        ),
        (
            3,
            6,
            rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
        ),
    ] {
        let directory = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = proxy_with_api(directory.path(), registered.path())?;
        let upstream = RecordingUpstream {
            retrieval: Retrieval::Parts,
            moving_parts: moves,
            moving_reason: Some(reason),
            ..RecordingUpstream::default()
        };
        let (_, _connection) = connect_upstream(&proxy, upstream.clone()).await?;
        let request = serde_json::from_value(json!({"pattern": "beacon", "target": "symbol"}))?;
        let (answer, _) = proxy
            .direct_producer(request)
            .await
            .map_err(|error| format!("{error:?}"))?;
        if moves == 1 {
            let super::SearchReadResult::Results(page) = answer else {
                return Err("retrieval rows".into());
            };
            assert_eq!(page.results.len(), 2);
        } else {
            assert!(matches!(answer, super::SearchReadResult::Unavailable(_)));
        }
        let calls = upstream.received();
        assert_eq!(calls.len(), count);
        for (index, (_, arguments)) in calls.iter().enumerate() {
            assert_eq!(
                arguments.get("after").and_then(Value::as_u64).unwrap_or(0),
                (index % 2) as u64
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn staged_producers_share_one_capture_only_within_the_answer() -> TestResult {
    let directory = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(directory.path(), registered.path())?;
    let upstream = RecordingUpstream {
        retrieval: Retrieval::Staged,
        ..RecordingUpstream::default()
    };
    let (_, _connection) = connect_upstream(&proxy, upstream.clone()).await?;
    let request: super::SearchParams = serde_json::from_value(json!({
        "query": "beacon", "target": "symbol", "revision": rift_protocol::revision::Revision::staged()
    }))?;
    let result = super::STAGED_CAPTURES
        .scope(std::cell::RefCell::default(), async {
            proxy.direct_producer(request.clone()).await?;
            proxy.direct_producer(request.clone()).await
        })
        .await;
    result.map_err(|error| format!("{error:?}"))?;
    proxy
        .direct_producer(request)
        .await
        .map_err(|error| format!("{error:?}"))?;
    let calls = upstream.received();
    assert!(calls[0].1.get("capture").is_none());
    assert_eq!(calls[1].1["capture"], json!("capture.0"));
    assert!(calls[2].1.get("capture").is_none());
    Ok(())
}

#[tokio::test]
async fn a_combined_search_restarts_after_a_move_between_two_pages() -> TestResult {
    let directory = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(directory.path(), registered.path())?;
    let upstream = RecordingUpstream {
        retrieval: Retrieval::MovingPages,
        ..Default::default()
    };
    let (_, _connection) = connect_upstream(&proxy, upstream.clone()).await?;
    let request = serde_json::from_value(json!({"pattern": "beacon", "target": "symbol"}))?;
    let answer = crate::server::candidates::collect_retrieval(
        request,
        0,
        super::ProducerFailure::from,
        |request| proxy.direct_producer(request),
    )
    .await
    .map_err(|error| format!("{error:?}"))?
    .map_err(|error| format!("{error:?}"))?;
    assert_eq!(answer.0.results.len(), 2);
    assert!(answer.0.view.is_none());
    let pages: Vec<_> = upstream
        .received()
        .iter()
        .map(|(_, arguments)| arguments["page"].as_u64().unwrap_or(1))
        .collect();
    assert_eq!(pages, [1, 2, 1, 2]);
    Ok(())
}

#[tokio::test]
async fn a_changed_index_restarts_both_staged_services_from_the_first() -> TestResult {
    for moves in [1, 3] {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn beacon_first() {}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "first declaration");
        let registered = tempfile::tempdir()?;
        let proxy = proxy_with_api(directory.path(), registered.path())?;
        let upstream = RecordingUpstream {
            staged_moves: moves,
            retrieval: Retrieval::Staged,
            moving_staged: Some(directory.path().to_path_buf()),
            ..Default::default()
        };
        let (_, _connection) = connect_upstream(&proxy, upstream.clone()).await?;
        let query = super::GraphQuery::parse(
            "SELECT ?symbol { \
            SERVICE :search { ?a :pattern 'first'; :context 'worktree=.&staged=true'; :target 'symbol'; :symbol ?symbol } \
            SERVICE :search { ?b :pattern 'second'; :context 'worktree=.&staged=true'; :target 'symbol'; :symbol ?symbol } \
        }",
            &super::GraphLimits::default(),
        )?;
        let rows = proxy.collect_producers(&query).await;
        if moves == 3 {
            let error = rows.expect_err("every attempt sees another index");
            assert!(
                error
                    .to_string()
                    .contains("the staged files kept changing while the search was read")
            );
            assert_eq!(upstream.received().len(), 6);
            continue;
        }
        let rows = rows?;
        let (rows, _, _, _) = rows.map_err(|error| format!("{error:?}"))?;
        assert_eq!(rows.len(), 2);
        for service in rows {
            let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &service.results[0].hit
            else {
                return Err("staged symbol".into());
            };
            assert_eq!(
                symbol
                    .fqdn
                    .as_ref()
                    .map(rift_protocol::identity::SymbolAddress::as_str),
                Some("rift://symbol/rust/app#beacon_second")
            );
        }
        let calls = upstream.received();
        assert_eq!(calls.len(), 4);
        assert_eq!(
            calls
                .iter()
                .map(|(_, args)| args["pattern"].as_str().unwrap_or_default())
                .collect::<Vec<_>>(),
            ["first", "second", "first", "second"]
        );
        assert!(calls[0].1.get("capture").is_none());
        assert!(calls[2].1.get("capture").is_none());
        assert_ne!(calls[1].1["capture"], calls[3].1["capture"]);
    }
    Ok(())
}

#[tokio::test]
async fn staged_folders_compare_the_same_git_index() -> TestResult {
    let directory = tempfile::tempdir()?;
    rift_history::fixture::init(directory.path());
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api_profile(directory.path(), registered.path())?;
    std::fs::create_dir(directory.path().join("docs"))?;
    std::fs::write(
        directory.path().join("lib.rs"),
        "pub fn beacon_first() {}\n",
    )?;
    rift_history::fixture::commit_all(directory.path(), "first declaration");
    let linked = directory.path().join("agent-a");
    rift_history::fixture::git(
        directory.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent-a",
            linked.to_str().ok_or("linked path")?,
            "HEAD",
        ],
    );
    super::STAGED_INDEX_STATES
        .scope(std::cell::RefCell::default(), async {
            proxy
                .accept_staged_index(directory.path())
                .await
                .map_err(|error| format!("{error:?}"))?;
            std::fs::write(
                directory.path().join("lib.rs"),
                "pub fn beacon_second() {}\n",
            )?;
            rift_history::fixture::git(directory.path(), &["add", "lib.rs"]);
            proxy
                .accept_staged_index(&linked)
                .await
                .map_err(|error| format!("{error:?}"))?;
            assert!(matches!(
                proxy
                    .accept_staged_index(&directory.path().join("docs"))
                    .await,
                Err(super::ProducerFailure::RestartStaged)
            ));
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn package_queries_forward_the_written_selection_to_the_repository() -> TestResult {
    let directory = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(directory.path(), registered.path())?;
    let upstream = RecordingUpstream::default();
    let (_, _connection) = connect_upstream(&proxy, upstream.clone()).await?;
    for context in [
        "package=pkg:cargo/demo@2.0.0",
        "worktree=.&package=pkg:cargo/demo@2.0.0",
    ] {
        let request = CallToolRequestParams::new("search").with_arguments(serde_json::from_value(json!({
            "query": "SELECT ?to { <rift://symbol/rust/demo#beacon> :calls+ ?to }", "context": context
        }))?);
        proxy.query_forward(&request).await??;
    }
    let calls = upstream.received();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].1["context"], json!("package=pkg:cargo/demo@2.0.0"));
    assert_eq!(
        calls[1].1["context"],
        json!("worktree=.&package=pkg:cargo/demo@2.0.0")
    );
    Ok(())
}

/// Another project does not know the worktree and the release of a package context, so a
/// search over all projects asks it without them, and keeps its rows.
#[tokio::test]
async fn a_package_search_over_all_projects_reads_each_of_them() -> TestResult {
    for (field, tool) in [
        ("pattern", "search_retrieval"),
        ("query", "search_candidates"),
    ] {
        let primary = tempfile::tempdir()?;
        let registered = tempfile::tempdir()?;
        let proxy = proxy_with_api(primary.path(), registered.path())?;
        let upstream = |root: &Path| -> TestResult<RecordingUpstream> {
            Ok(RecordingUpstream {
                root: root.canonicalize()?.to_string_lossy().into_owned(),
                ..Default::default()
            })
        };
        let (_, _connection) = connect_upstream(&proxy, upstream(primary.path())?).await?;
        let (api, _registered_connection) =
            connect_upstream(&proxy.backends["api"], upstream(registered.path())?).await?;
        let request = CallToolRequestParams::new("search").with_arguments(serde_json::from_value(
            json!({ "query": format!(
                "SELECT ?symbol {{ SERVICE :search {{ ?hit :{field} 'beacon'; :scope 'all'; :target 'symbol'; :context 'worktree=.&package=pkg:cargo/demo@2.0.0'; :symbol ?symbol }} }}"
            )}),
        )?);
        proxy.query_forward(&request).await??;
        let calls = api.received();
        assert_eq!(calls.len(), 1, "{field}: {calls:?}");
        assert_eq!(calls[0].0, tool);
        assert_eq!(calls[0].1["context"], Value::Null);
    }
    Ok(())
}

#[tokio::test]
async fn a_package_service_keeps_its_context_when_another_project_is_read() -> TestResult {
    let primary = tempfile::tempdir()?;
    let registered = tempfile::tempdir()?;
    let proxy = proxy_with_api(primary.path(), registered.path())?;
    let context = rift_protocol::context::ReadContext::parse("package=pkg:cargo/demo@2.0.0")?;
    let selected = crate::context::resolve_context(registered.path(), &context)?.answer();
    let (api, _connection) = connect_upstream(
        &proxy.backends["api"],
        RecordingUpstream {
            selected_context: Some(selected),
            ..Default::default()
        },
    )
    .await?;
    let request =
        pattern_search(":scope 'global'; :context 'project=api&package=pkg:cargo/demo@2.0.0';")?;
    let response = proxy.query_forward(&request).await??;
    let CallToolResponse::Complete(result) = response else {
        return Err("complete answer".into());
    };
    let result = result.structured_content.ok_or("query rows")?;
    let context = result["contexts"][0]["context"]["value"]
        .as_str()
        .ok_or("selected service context")?;
    assert!(context.contains("project=api"));
    assert!(context.contains("package=pkg:cargo/demo@2.0.0"));
    let calls = api.received();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1["context"], json!("package=pkg:cargo/demo@2.0.0"));
    Ok(())
}
