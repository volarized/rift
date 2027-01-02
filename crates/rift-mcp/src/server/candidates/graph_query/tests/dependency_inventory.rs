use super::*;
use std::path::Path;

mod retained_index;
mod retained_interfaces;
mod retained_releases;
pub(in crate::server::candidates::graph_query) mod retained_targets;

fn installed_python_workspace(root: &Path) -> TestResult {
    reverse_graph_workspace(root, "127.0.0.1:9".parse()?)?;
    crate::server::hermetic_workspace(
        root,
        "[source]\nexclude=['.venv/**']\n[languages.toml]\nenabled=false\n[languages.python]\nstdlib=false\n[languages.python.lsp]\nembedded='ty'\n[global]\nenabled=false\n",
    )?;
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    std::fs::write(
        root.join(site).join("greeting/core.py"),
        "class Base:\n    pass\n\nclass Client:\n    def get(self, value: str) -> str:\n        return value\n",
    )?;
    std::fs::write(
        root.join(site).join("greeting/api.py"),
        "from greeting.core import Base, Client\n",
    )?;
    std::fs::write(
        root.join("app.py"),
        "from greeting.api import Base, Client\n\nclass Child(Base):\n    client: Client\n    def __init__(self):\n        self.client = Client()\n    def fetch(self):\n        return self.client.get('rift')\n\ndef hello():\n    client = Client()\n    return client.get('rift')\n",
    )?;
    Ok(())
}

async fn query(
    server: &RiftMcp,
    query: String,
) -> Result<rift_protocol::query::QueryResult, Box<dyn std::error::Error + Send + Sync>> {
    let answer = server
        .graph_query(QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            query: query.clone(),
            max_results: 100,
            ..Default::default()
        })
        .await
        .map_err(|error| format!("{error:?}"))?
        .0
        .result;
    let QueryReadResult::Results(result) = answer else {
        return Err(format!("expected inventory rows for {query}: {answer:?}").into());
    };
    Ok(*result)
}

async fn targets(
    server: &RiftMcp,
    kind: &str,
    provider: &str,
) -> Result<std::collections::BTreeSet<String>, Box<dyn std::error::Error + Send + Sync>> {
    let predicate = if kind == "has_type" { "hasType" } else { kind };
    let result = query(server, format!("SELECT DISTINCT ?target {{ ?caller :{predicate} ?target . ?edge a :Edge; :from ?caller; :to ?target; :kinds :{kind}; :provider '{provider}' }}")).await?;
    let QueryAnswer::Bindings { bindings, .. } = result.answer else {
        return Err("bindings".into());
    };
    Ok(bindings
        .into_iter()
        .filter_map(|row| match row.get("target") {
            Some(rift_protocol::query::RdfTerm::Iri { value }) => Some(value.clone()),
            _ => None,
        })
        .collect())
}

#[tokio::test]
async fn named_calls_match_the_engine_inventory_without_assembling_the_project() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    std::fs::write(
        root.join("local.py"),
        "def target():\n    return 1\n\ndef caller():\n    return target()\n\ndef other():\n    return target()\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let selected = query(
        &server,
        "SELECT ?a ?b { ?a a :Symbol; :name 'caller'; :calls ?b . ?b :name 'target' }".into(),
    )
    .await?;
    let reads = Arc::clone(&server.published.read().await.current.reads);
    assert!(!reads.holds_edges(), "the two named ends suffice");
    let full = query(&server, "SELECT ?a ?b { ?a a :Symbol; :name ?n; :calls ?b . ?b :name 'target' FILTER (?n = 'caller') }".into()).await?;
    assert_eq!(selected.answer, full.answer);
    let QueryAnswer::Bindings { bindings, .. } = selected.answer else {
        return Err("expected caller and target".into());
    };
    assert_eq!(bindings.len(), 1);
    let incoming = query(
        &server,
        "SELECT DISTINCT ?a { ?a :calls ?b . ?b :name 'target' }".into(),
    )
    .await?;
    let QueryAnswer::Bindings { bindings, .. } = incoming.answer else {
        return Err("expected both callers".into());
    };
    assert_eq!(bindings.len(), 2);
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn python_inventory_names_dependency_calls_heritage_references_and_types() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    for (kind, suffix) in [
        ("calls", "Client/get"),
        ("extends", "Base"),
        ("references", "Client"),
        ("has_type", "Client"),
    ] {
        let ids = targets(&server, kind, "engine").await?;
        let expected = format!("rift://symbol/python/greeting/core#{suffix}");
        assert!(ids.contains(&expected), "{kind}: {ids:?}");
        assert!(
            ids.iter().all(|id| !id.contains("local/python/greeting")),
            "{ids:?}"
        );
    }
    let all = query(
        &server,
        "SELECT DISTINCT ?target { <rift://symbol/python/app#Child> :extends ?target }".to_owned(),
    )
    .await?;
    let QueryAnswer::Bindings { bindings, .. } = all.answer else {
        return Err("bindings".into());
    };
    let ids = bindings
        .iter()
        .filter_map(|row| match &row["target"] {
            rift_protocol::query::RdfTerm::Iri { value } => Some(value.as_str()),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        ids.contains("rift://symbol/python/greeting/api#Base"),
        "{ids:?}"
    );
    assert!(
        ids.contains("rift://symbol/python/greeting/core#Base"),
        "{ids:?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

pub(super) fn observed_python_environment(root: &Path) -> TestResult {
    let home = root.join("base/bin");
    std::fs::create_dir_all(&home)?;
    std::fs::write(home.join("python3.12"), "")?;
    for path in [
        "base/lib/python3.12",
        "base/Lib",
        "base/bin/Lib",
        ".venv/lib/python3.12/site-packages",
        ".venv/Lib/site-packages",
    ] {
        std::fs::create_dir_all(root.join(path))?;
    }
    std::fs::write(
        root.join(".venv/pyvenv.cfg"),
        format!(
            "home = {}\nimplementation = CPython\nversion_info = 3.12.3\n",
            home.display()
        ),
    )?;
    let project = root.join("pyproject.toml");
    std::fs::write(
        &project,
        format!(
            "{}\n[tool.ty.environment]\npython = '.venv'\n",
            std::fs::read_to_string(&project)?
        ),
    )?;
    Ok(())
}

#[tokio::test]
async fn python_inventory_names_observed_standard_library_targets() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    observed_python_environment(&root)?;
    std::fs::write(
        root.join("app.py"),
        "class Buffer(list):\n    pass\n\ndef size():\n    return len([])\n\ndef numbers(value: list[int]) -> list[int]:\n    return value\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    for (kind, name) in [
        ("calls", "len"),
        ("references", "len"),
        ("extends", "list"),
        ("has_type", "list"),
    ] {
        let ids = targets(&server, kind, "engine").await?;
        let expected = format!("rift://symbol/python/builtins#{name}");
        assert!(ids.contains(&expected), "{kind}: {ids:?}");
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[cfg(unix)]
pub(in crate::server::candidates::graph_query) fn recorded_rust_workspace(
    root: &Path,
    cache: &Path,
    missing: bool,
) -> TestResult {
    let package = cache.join("registry/src/index.crates.io-1949cf8c6b5b557f/serde_json-1.0.0");
    std::fs::create_dir_all(package.join("src"))?;
    std::fs::write(
        package.join("Cargo.toml"),
        "[package]\nname='serde_json'\nversion='1.0.0'\n",
    )?;
    std::fs::write(
        package.join("src/lib.rs"),
        "pub mod ser;\npub use ser::to_string;\n",
    )?;
    std::fs::write(
        package.join("src/ser.rs"),
        "pub fn to_string(value: &i32) -> String { helper() }\npub fn helper() -> String { String::new() }\n",
    )?;
    let uri = |path: &str| -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        Ok(reqwest::Url::from_file_path(package.join(path))
            .map_err(|()| "package URI")?
            .to_string())
    };
    let script = root.join("engine.py");
    std::fs::write(&script, include_str!("definition_fixture.py"))?;
    let command = serde_json::to_string(&vec![
        "python3".to_owned(),
        script.to_string_lossy().into_owned(),
        uri("src/ser.rs")?,
        uri("src/missing.rs")?,
    ])?;
    let home = serde_json::to_string(&cache.to_string_lossy())?;
    crate::server::hermetic_workspace(
        root,
        &format!(
            "[source]\nexclude=['engine.py']\n[languages.toml]\nenabled=false\n[languages.rust]\nstdlib=false\n[languages.rust.lsp]\ncommand={command}\nenvironment={{CARGO_HOME={home}}}\n[global]\nenabled=false\n"
        ),
    )?;
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n[dependencies]\nserde_json='=1.0.0'\n",
    )?;
    std::fs::write(
        root.join("Cargo.lock"),
        "version=4\n[[package]]\nname='fixture'\nversion='0.1.0'\ndependencies=['serde_json']\n[[package]]\nname='serde_json'\nversion='1.0.0'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n",
    )?;
    let extra = if missing {
        " serde_json::unknown();"
    } else {
        ""
    };
    std::fs::write(
        root.join("lib.rs"),
        format!(
            "pub fn local() {{}}\npub fn encode() {{ serde_json::to_string(&1); local();{extra} }}\n"
        ),
    )?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rust_inventory_uses_the_definition_for_both_call_providers() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let named = targets(&server, "calls", "lsp").await?;
    assert!(
        named.contains("rift://symbol/rust/serde_json/ser#to_string"),
        "{named:?}"
    );
    assert!(
        named.contains("rift://symbol/rust/fixture#local"),
        "{named:?}"
    );
    let spelled = targets(&server, "calls", "static").await?;
    assert!(
        spelled.contains("rift://symbol/rust/serde_json/ser#to_string"),
        "{spelled:?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn inventory_keeps_named_calls_when_another_engine_target_has_no_source() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), true)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let result = query(&server, "SELECT DISTINCT ?target { ?caller :calls ?target . ?edge a :Edge; :from ?caller; :to ?target; :kinds :calls; :provider 'lsp' }".to_owned()).await?;
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| matches!(warning, ReadWarning::CalleesDropped { callees: 1, .. })),
        "{:?}",
        result.warnings
    );
    let QueryAnswer::Bindings { bindings, .. } = result.answer else {
        return Err("bindings".into());
    };
    assert!(bindings.iter().any(|row| matches!(&row["target"], rift_protocol::query::RdfTerm::Iri { value } if value.ends_with("/ser#to_string"))), "{bindings:?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn seeded_call_walk_reads_the_installed_source_of_a_dependency_target() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    // With global access off, the second step reads `to_string` from its installed source
    // instead of sending it to the remote steps, which refuse.
    let result = query(
        &server,
        "SELECT DISTINCT ?target { <rift://symbol/rust/fixture#encode> :calls/:calls ?target }"
            .to_owned(),
    )
    .await?;
    let QueryAnswer::Bindings { bindings, .. } = result.answer else {
        return Err("bindings".into());
    };
    assert!(
        bindings.iter().any(|row| matches!(
            &row["target"],
            rift_protocol::query::RdfTerm::Iri { value }
                if value == "rift://symbol/rust/serde_json/ser#helper"
        )),
        "the installed callee's own callee: {bindings:?}"
    );
    assert!(
        !result.warnings.iter().any(|warning| matches!(
            warning, ReadWarning::EdgeCoverageMissing { kinds, .. }
                if kinds.contains(&rift_protocol::read::EdgeKind::Calls)
        )),
        "{:?}",
        result.warnings
    );
    let direct = query(
        &server,
        "SELECT DISTINCT ?target { <rift://symbol/rust/fixture#encode> :calls ?target }".to_owned(),
    )
    .await?;
    let QueryAnswer::Bindings { bindings, .. } = direct.answer else {
        return Err("direct calls".into());
    };
    assert_eq!(
        bindings.len(),
        2,
        "one local and one dependency call: {bindings:?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// The folder [`recorded_rust_workspace`] installs its dependency in.
#[cfg(unix)]
pub(in crate::server::candidates::graph_query) fn recorded_rust_package(
    cache: &Path,
) -> std::path::PathBuf {
    cache.join("registry/src/index.crates.io-1949cf8c6b5b557f/serde_json-1.0.0")
}

/// An installed file that changes while a query reads it costs the query no row of the
/// project. It reads again once. When the file then changes again, the query logs that and
/// leaves out the call between two symbols of the dependency, whose position may be of the
/// earlier text.
#[cfg(unix)]
#[tokio::test]
async fn a_dependency_file_that_changes_under_a_query_costs_no_row() -> TestResult {
    for (edits, kept) in [(1, 0), (1000, 1)] {
        let directory = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        recorded_rust_workspace(&root, cache.path(), false)?;
        std::fs::write(
            recorded_rust_package(cache.path()).join("edits"),
            edits.to_string(),
        )?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;

        // Half of the time is enough for the first read on a slow machine too.
        let deadline =
            crate::server::RequestDeadline::starting(std::time::Duration::from_secs(120));
        let statement =
            "SELECT DISTINCT ?target { <rift://symbol/rust/fixture#encode> :calls+ ?target }";
        let result = crate::server::LIST_DEADLINE
            .scope(deadline, query(&server, statement.to_owned()))
            .await?;

        let QueryAnswer::Bindings { bindings, .. } = result.answer else {
            return Err("bindings".into());
        };
        for (target, found) in [
            ("rift://symbol/rust/fixture#local", true),
            ("rift://symbol/rust/serde_json/ser#to_string", true),
            ("rift://symbol/rust/serde_json/ser#helper", kept == 0),
        ] {
            let reached = bindings.iter().any(|row| {
                matches!(
                    &row["target"],
                    rift_protocol::query::RdfTerm::Iri { value } if value == target
                )
            });
            assert_eq!(reached, found, "{edits}: {target} in {bindings:?}");
        }
        let logged = drain
            .queued_records()
            .into_iter()
            .filter(|record| {
                record
                    .message()
                    .starts_with("installed dependency files changed")
            })
            .map(|record| record.fields().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(logged.len(), kept, "{edits}: {logged:?}");
        assert!(
            logged
                .iter()
                .all(|fields| fields.contains("cargo/serde_json@1.0.0")),
            "{logged:?}"
        );
        server.engine_pool().await.shutdown().await;
    }
    Ok(())
}

/// A walk that reads the source of what it reaches keeps the rows whose source is at hand when
/// a dependency symbol beside them has none: the re-exported path is no declaration.
#[cfg(unix)]
#[tokio::test]
async fn a_dependency_symbol_without_a_source_costs_no_other_row() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    recorded_rust_workspace(&root, cache.path(), false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let params = QueryParams {
        context: SymbolNamespace::Local,
        query: "SELECT DISTINCT ?target ?source { <rift://symbol/rust/fixture#encode> :calls \
                ?target . ?element :of ?target ; :index 0 ; :source ?source }"
            .to_owned(),
        max_results: 100,
        ..Default::default()
    };
    let limits = GraphLimits::default();
    let deadline = server.request_deadline().await;
    let (resolved, queries) =
        Box::pin(server.resolved_graph_queries(&params, None, limits, deadline))
            .await
            .map_err(|failure| format!("{failure:?}"))?
            .map_err(|reason| format!("{reason:?}"))?;
    let key = query_key(
        &queries[0],
        QueryLanguage::Sparql,
        &resolved.published.reads.served_revision()?,
        resolved.published.epoch,
        &params.context,
    )?;
    let graphs = Box::pin(server.prepare_graphs(&resolved, queries, limits, deadline, &params))
        .await
        .map_err(|failure| format!("{failure:?}"))?
        .map_err(|reason| format!("{reason:?}"))?;
    // A recorder hears its own thread alone, and a request evaluates on a worker thread.
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let output = AcquiredGraph::evaluate(
        graphs,
        (deadline, Arc::default()),
        &QueryCancellation::new(),
        &server.local_views,
        (params.page, params.max_results, params.include.clone()),
        key,
        edges::retained::QuerySources::default(),
    )?;
    let QueryReadResult::Results(result) = output.result else {
        return Err(format!("expected rows: {:?}", output.result).into());
    };
    let logged = drain
        .queued_records()
        .into_iter()
        .filter(|record| {
            record
                .message()
                .starts_with("dependency symbols of a query have no source")
        })
        .map(|record| serde_json::from_str::<Value>(record.fields()))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0]["symbols"], "1", "{logged:?}");
    assert_eq!(
        logged[0]["first"],
        "rift://symbol/rust/serde_json#to_string"
    );
    let QueryAnswer::Bindings { bindings, .. } = result.answer else {
        return Err("bindings".into());
    };
    let rows = bindings
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    for (target, source) in [
        ("rift://symbol/rust/fixture#local", "pub fn local() {}"),
        (
            "rift://symbol/rust/serde_json/ser#to_string",
            "pub fn to_string(value: &i32) -> String { helper() }",
        ),
    ] {
        assert!(
            rows.iter().any(|row| {
                row["target"]["value"] == target && row["source"]["value"] == source
            }),
            "{target}: {rows:?}"
        );
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A Python workspace whose engine places standard-library targets in the bundled stubs,
/// with no observed runtime to name their release.
fn unobserved_python_workspace(root: &Path, source: &str) -> TestResult {
    crate::server::hermetic_workspace(
        root,
        "[languages.toml]\nenabled=false\n[languages.python]\nstdlib=false\n[languages.python.lsp]\nembedded='ty'\n[global]\nenabled=false\n",
    )?;
    std::fs::write(
        root.join("pyproject.toml"),
        "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['service']\n",
    )?;
    std::fs::write(root.join("service.py"), source)?;
    Ok(())
}

fn reference_pairs(
    result: &rift_protocol::query::QueryResult,
) -> Result<std::collections::BTreeSet<(String, String)>, Box<dyn std::error::Error + Send + Sync>>
{
    let QueryAnswer::Bindings { bindings, .. } = &result.answer else {
        return Err("bindings".into());
    };
    let iri = |row: &std::collections::BTreeMap<String, rift_protocol::query::RdfTerm>,
               name: &str| match row.get(name) {
        Some(rift_protocol::query::RdfTerm::Iri { value }) => Some(value.clone()),
        _ => None,
    };
    Ok(bindings
        .iter()
        .filter_map(|row| Some((iri(row, "caller")?, iri(row, "target")?)))
        .collect())
}

#[tokio::test]
async fn inventory_names_engine_targets_at_sites_static_named_externally() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    unobserved_python_workspace(
        &root,
        "def serve(port: int) -> int:\n    return port\n\n\ndef caller() -> int:\n    return serve(8080)\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let result = query(
        &server,
        "SELECT ?caller ?target { ?caller :references ?target }".to_owned(),
    )
    .await?;
    assert!(
        result.warnings.is_empty(),
        "engine targets at statically named sites count as unnamed: {:?}",
        result.warnings
    );
    let serve = "rift://symbol/python/service#serve";
    let caller = "rift://symbol/python/service#caller";
    let int = "rift://symbol/python/builtins#int";
    let expected = [(caller, serve), (caller, int), (serve, int)]
        .into_iter()
        .map(|(from, to)| (from.to_owned(), to.to_owned()))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(reference_pairs(&result)?, expected);
    let ids = targets(&server, "references", "engine").await?;
    assert!(
        ids.contains(int),
        "the engine target takes the static name: {ids:?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn inventory_reports_engine_targets_static_did_not_name() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    // `_typeshed` exists only in the bundled stubs: no runtime module the static pass admits.
    unobserved_python_workspace(
        &root,
        "from _typeshed import SupportsRead\n\n\ndef reader() -> SupportsRead[str]:\n    raise NotImplementedError\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let result = query(
        &server,
        "SELECT ?caller ?target { ?caller :references ?target }".to_owned(),
    )
    .await?;
    assert!(
        result.warnings.iter().any(|warning| matches!(
            warning,
            ReadWarning::EdgeCoverageMissing { kinds, detail }
                if kinds == &[rift_protocol::read::EdgeKind::References]
                    && detail.contains("engine targets for references could not be named")
        )),
        "an engine target neither static nor its release names stays unnamed: {:?}",
        result.warnings
    );
    assert!(
        reference_pairs(&result)?
            .iter()
            .all(|(_, target)| !target.contains("_typeshed")),
        "{result:?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn inventory_analyzes_each_captured_stub_once_per_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    observed_python_environment(&root)?;
    std::fs::write(
        root.join("app.py"),
        "def size(values: list[int]) -> int:\n    return len(values) + abs(-1)\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let ids = targets(&server, "references", "engine").await?;
    for name in ["list", "int", "len", "abs"] {
        let expected = format!("rift://symbol/python/builtins#{name}");
        assert!(ids.contains(&expected), "{name}: {ids:?}");
    }
    assert_eq!(
        super::super::installed::runs::count(&root, "vendored://stdlib/builtins.pyi"),
        1,
        "every target in one stub is served from one analysis of that stub"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A question that names installed declarations analyzes their files once for all questions,
/// and again after one has changed.
#[tokio::test]
async fn installed_files_are_analyzed_again_only_after_a_change() -> TestResult {
    use super::super::installed::runs;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let get = "rift://symbol/python/greeting/core#Client/get".to_owned();
    let first = targets(&server, "calls", "engine").await?;
    assert!(first.contains(&get), "{first:?}");
    let analyzed = runs::total(&root);
    assert!(analyzed > 0);

    assert_eq!(targets(&server, "calls", "engine").await?, first);
    assert_eq!(runs::total(&root), analyzed, "nothing changed");

    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let core = root.join(site).join("greeting/core.py");
    let text = std::fs::read_to_string(&core)?;
    std::fs::write(&core, format!("{text}\n\ndef added():\n    pass\n"))?;
    assert_eq!(targets(&server, "calls", "engine").await?, first);
    assert!(runs::total(&root) > analyzed, "a file changed");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Stamps the file or folder at `place` as last changed long ago.
fn stamp_early(place: &std::path::Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(not(windows))]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        /// The right to write the times of a file or folder, `FILE_WRITE_ATTRIBUTES`.
        const WRITE_ATTRIBUTES: u32 = 0x100;
        /// What opens a folder too, `FILE_FLAG_BACKUP_SEMANTICS`.
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.access_mode(WRITE_ATTRIBUTES);
        options.custom_flags(BACKUP_SEMANTICS);
    }
    let early = std::time::Duration::from_secs(1_000_000_000);
    let place = options.open(place)?;
    place.set_modified(std::time::SystemTime::UNIX_EPOCH + early)
}

/// A question whose answer is not remembered as a whole, because it names installed
/// declarations, leaves what the language server said for the next one.
#[tokio::test]
async fn a_language_server_is_asked_again_only_after_an_installed_file_changed() -> TestResult {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::edges::FILES_ASKED;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let ask = async |text: &str| {
        let asked = Arc::new(AtomicUsize::new(0));
        let answer = Box::pin(query(&server, text.to_owned()));
        let result = FILES_ASKED.scope(Arc::clone(&asked), answer).await?;
        let answer = serde_json::to_value(&result.answer)?;
        TestResult::Ok((answer, asked.load(Ordering::Relaxed)))
    };
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    // An answer is kept once the last installation is long over.
    for place in [".venv/pyvenv.cfg", site] {
        stamp_early(&root.join(place))?;
    }
    let core = root.join(site).join("greeting/core.py");
    let base = "rift://symbol/python/greeting/core#Base";
    // The second question is about a type of the project, so its answer leaves out the edge
    // that leads to the installed file.
    for (text, names_base) in [
        (
            "SELECT DISTINCT ?target { ?source :extends ?target } ORDER BY ?target",
            true,
        ),
        (
            "SELECT ?source { ?source :extends <rift://symbol/python/app#Child> } ORDER BY ?source",
            false,
        ),
    ] {
        let (first, asked) = ask(text).await?;
        assert_eq!(first.to_string().contains(base), names_base, "{first}");
        assert!(asked > 0, "{text}");
        assert_eq!(
            ask(text).await?,
            (first.clone(), 0),
            "nothing changed: {text}"
        );

        let source = std::fs::read_to_string(&core)?;
        std::fs::write(&core, format!("{source}\n\ndef added():\n    pass\n"))?;
        let (last, asked) = ask(text).await?;
        assert_eq!(last, first);
        assert!(asked > 0, "an installed file changed: {text}");
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// An answer names the class a package leads to now, though it was kept before the package was
/// changed in place, and though it leads to another file than the changed one.
#[tokio::test]
async fn an_answer_follows_an_installed_python_file_changed_in_place() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    // An answer is kept once the last installation is long over.
    for place in [".venv/pyvenv.cfg", site] {
        stamp_early(&root.join(place))?;
    }
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let base = |module: &str| format!("rift://symbol/python/greeting/{module}#Base");
    let first = targets(&server, "extends", "engine").await?;
    assert!(first.contains(&base("core")), "{first:?}");

    std::fs::write(
        root.join(site).join("greeting/api.py"),
        "from greeting.core import Client\n\nclass Base:\n    pass\n",
    )?;
    let last = targets(&server, "extends", "engine").await?;
    assert!(last.contains(&base("api")), "{last:?}");
    assert!(!last.contains(&base("core")), "{last:?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_package_source_over_the_file_bound_is_reported_by_its_publication() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    let configuration = root.join("rift.toml");
    std::fs::write(
        &configuration,
        format!(
            "{}\n[providers.syntax]\nmax_file='4kb'\n",
            std::fs::read_to_string(&configuration)?
        ),
    )?;
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let core = root.join(site).join("greeting/core.py");
    std::fs::write(
        &core,
        format!(
            "{}\n# {}\n",
            std::fs::read_to_string(&core)?,
            "x".repeat(8192)
        ),
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    targets(&server, "calls", "engine").await?;
    let current = Arc::clone(&server.published.read().await.current);
    let refused = current.engine_inventory.refusals.packages();
    assert!(
        refused
            .iter()
            .any(|package| package.starts_with("pypi/greeting@")),
        "{refused:?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A workspace whose members `old` and `new` each use `serde_json::Value` of their own release
/// of the package, with an engine that finds each in the installed folder of its release.
#[cfg(unix)]
pub(in crate::server::candidates::graph_query) fn two_release_workspace(
    root: &Path,
    cache: &Path,
    global: &str,
) -> TestResult {
    use std::fmt::Write as _;

    const RELEASES: [(&str, &str); 2] = [("old", "0.9.0"), ("new", "1.0.0")];
    let script = root.join("engine.py");
    std::fs::write(&script, include_str!("definition_fixture.py"))?;
    let mut command = vec!["python3".to_owned(), script.to_string_lossy().into_owned()];
    command.extend(["file:///unused".to_owned(), "file:///unused".to_owned()]);
    let mut locked = String::from("version=4\n");
    for (member, version) in RELEASES {
        let package = cache.join(format!(
            "registry/src/index.crates.io-1949cf8c6b5b557f/serde_json-{version}"
        ));
        std::fs::create_dir_all(package.join("src"))?;
        std::fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname='serde_json'\nversion='{version}'\n"),
        )?;
        std::fs::write(
            package.join("src/lib.rs"),
            "pub mod value;\npub use value::Value;\n",
        )?;
        std::fs::write(package.join("src/value.rs"), "pub struct Value;\n")?;
        let declared = reqwest::Url::from_file_path(package.join("src/value.rs"));
        command.push(declared.map_err(|()| "package URI")?.to_string());

        std::fs::create_dir_all(root.join(member))?;
        std::fs::write(
            root.join(member).join("Cargo.toml"),
            format!(
                "[package]\nname='{member}'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n[dependencies]\nserde_json='={version}'\n"
            ),
        )?;
        std::fs::write(
            root.join(member).join("lib.rs"),
            "pub fn keep(value: serde_json::Value) -> serde_json::Value { value }\n",
        )?;
        writeln!(
            locked,
            "[[package]]\nname='{member}'\nversion='0.1.0'\ndependencies=['serde_json {version}']\n\
             [[package]]\nname='serde_json'\nversion='{version}'\nsource='registry+https://github.com/rust-lang/crates.io-index'"
        )?;
    }
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['old', 'new']\n",
    )?;
    std::fs::write(root.join("Cargo.lock"), locked)?;
    let command = serde_json::to_string(&command)?;
    let home = serde_json::to_string(&cache.to_string_lossy())?;
    crate::server::hermetic_workspace(
        root,
        &format!(
            "[source]\nexclude=['engine.py']\n[languages.toml]\nenabled=false\n[languages.rust]\nstdlib=false\n[languages.rust.lsp]\ncommand={command}\nenvironment={{CARGO_HOME={home}}}\n[global]\n{global}\n"
        ),
    )?;
    Ok(())
}

/// The project uses two releases of a package, so the name it writes says no release. That name
/// and what the engine found stay two rows, and no row depends on the global index.
#[cfg(unix)]
#[tokio::test]
async fn a_package_in_two_releases_keeps_the_written_and_the_found_target() -> TestResult {
    // It takes connections and answers none of them.
    let silent = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let silent_endpoint = format!("endpoint='http://{}/rift'", silent.local_addr()?);
    for global in [
        "enabled=false",
        "endpoint='http://127.0.0.1:1/rift'\nattempts=1",
        silent_endpoint.as_str(),
    ] {
        let directory = tempfile::tempdir()?;
        let cache = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        two_release_workspace(&root, cache.path(), global)?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(json!({
            "symbol": ["rift://symbol/rust/old#keep", "rift://symbol/rust/new#keep"],
            "direction": "out",
            "include": ["providers"],
        }))?;
        let answer = Box::pin(server.edges_answer(params.request(None)?, &params))
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        assert_eq!(answer.symbols.len(), 2, "{answer:#?}");
        for entry in &answer.symbols {
            let listed = entry.edges.outgoing.as_ref().ok_or("outgoing edges")?;
            let mut types = listed
                .items
                .iter()
                .filter(|item| item.kind == "has_type")
                .map(|item| json!([item.symbol, item.at.len(), item.providers]))
                .collect::<Vec<_>>();
            types.sort_by_key(ToString::to_string);
            assert_eq!(
                types,
                [
                    json!(["rift://symbol/rust/serde_json#Value", 2, ["static"]]),
                    json!(["rift://symbol/rust/serde_json/value#Value", 2, ["lsp"]]),
                ],
                "{global}: {entry:#?}"
            );
        }
        server.engine_pool().await.shutdown().await;
    }
    Ok(())
}

/// The engine's declaring module must not hide the endpoint written by the project (#2026).
#[tokio::test]
async fn flows_to_a_reexport_follow_the_engine_declaration() -> TestResult {
    use rift_protocol::mcp_flows::FlowsToolResult;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    installed_python_workspace(&root)?;
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let core = root.join(site).join("greeting/core.py");
    let exports = root.join(site).join("greeting/__init__.py");
    std::fs::write(
        core,
        "def greet(value):\n    return value\n\ndef direct(value):\n    return value\n",
    )?;
    std::fs::write(exports, "from greeting.core import greet\n")?;
    std::fs::write(
        root.join("app.py"),
        "from greeting import greet\nfrom greeting.core import direct\n\ndef hello():\n    return direct(greet('rift'))\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    for target in [
        "greeting#greet",
        "greeting/core#greet",
        "greeting/core#direct",
    ] {
        let address = format!("rift://symbol/python/{target}");
        let params = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/python/app#hello",
            "to": address,
        }))?;
        let answer = server.read_flows(params).await?.0;
        let FlowsToolResult::Flows { flows, .. } = &answer else {
            return Err(format!("expected a flow: {answer:?}").into());
        };
        assert!(
            flows.iter().any(|flow| {
                flow.steps
                    .first()
                    .is_some_and(|step| step.symbol.as_str() == "rift://symbol/python/app#hello")
                    && flow
                        .steps
                        .last()
                        .is_some_and(|step| step.symbol.as_str() == address)
            }),
            "{target}: {answer:?}"
        );
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}
