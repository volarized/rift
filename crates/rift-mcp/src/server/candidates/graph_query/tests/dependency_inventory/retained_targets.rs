use super::*;

const HELLO: &str = "rift://symbol/python/app#hello";
const GREET: &str = "rift://symbol/python/greeting/core#greet";

pub(in crate::server::candidates::graph_query) fn workspace(
    root: &Path,
    reexport: bool,
) -> TestResult<std::path::PathBuf> {
    installed_python_workspace(root)?;
    let site = if cfg!(windows) {
        ".venv/Lib/site-packages"
    } else {
        ".venv/lib/python3.12/site-packages"
    };
    let core = root.join(site).join("greeting/core.py");
    std::fs::write(&core, "def greet(value):\n    return value\n")?;
    std::fs::write(
        root.join(site).join("greeting/__init__.py"),
        "from greeting.core import greet\n",
    )?;
    let app = if reexport {
        "from greeting import greet\n\ndef hello():\n    return greet('rift')\n"
    } else {
        "from greeting import core\n\ndef hello():\n    module = core\n    return module.greet('rift')\n"
    };
    std::fs::write(root.join("app.py"), app)?;
    Ok(core)
}

pub(in crate::server::candidates::graph_query) async fn edges(
    server: &RiftMcp,
    address: &str,
    direction: &str,
) -> TestResult<rift_protocol::mcp_edges::EdgesResult> {
    let request = serde_json::from_value(
        json!({"fqdn": address, "direction": direction, "include": {"providers": true}}),
    )?;
    Ok(server.read_edges(request).await?.0)
}

fn has_target(answer: &rift_protocol::mcp_edges::EdgesResult, address: &str) -> bool {
    answer
        .symbols
        .iter()
        .flat_map(|symbol| &symbol.candidates)
        .flat_map(|candidate| &candidate.edges)
        .any(|edge| {
            edge.to.as_str() == address
                || edge
                    .from_symbol
                    .as_ref()
                    .is_some_and(|from| from.as_str() == address)
        })
}

/// The exact address printed by an engine-only use accepts the next incoming question.
#[tokio::test]
async fn an_engine_only_printed_target_accepts_incoming_edges() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let printed = edges(&server, HELLO, "out").await?;
    assert!(has_target(&printed, GREET), "{printed:#?}");
    let target_edges = printed
        .symbols
        .iter()
        .flat_map(|symbol| &symbol.candidates)
        .flat_map(|candidate| &candidate.edges)
        .filter(|edge| edge.to.as_str() == GREET)
        .collect::<Vec<_>>();
    assert!(
        target_edges.iter().any(|edge| edge
            .providers
            .contains(&rift_protocol::read::EdgeProvider::Engine)),
        "{printed:#?}"
    );
    assert!(
        target_edges.iter().all(|edge| !edge
            .providers
            .contains(&rift_protocol::read::EdgeProvider::Static)),
        "the fixture must require the engine: {printed:#?}"
    );
    let incoming = edges(&server, GREET, "in").await?;
    assert!(has_target(&incoming, HELLO), "{incoming:#?}");
    let wrong = edges(&server, "rift://symbol/python/greeting/core#grete", "in").await?;
    assert_eq!(wrong.symbols[0].pagination.total, 0, "{wrong:#?}");
    assert!(!wrong.symbols[0].closest.is_empty(), "{wrong:#?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A question that begins before the dependency context is known keeps what it printed for
/// the next question as well.
#[tokio::test]
async fn a_target_printed_while_the_context_is_read_accepts_incoming_edges() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let mut assembled = RiftMcp::assemble(
        root,
        rift_index::WorkspaceIndexLimits::default(),
        None,
        crate::identity::BuildCheckout::Unversioned,
        crate::validation::unwatched,
        crate::validation::LexicalLane::spawn,
        None,
    )
    .await?;
    let read = std::sync::Arc::new(tokio::sync::Notify::new());
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let reader = crate::validation::workspace_context_reader();
    assembled.context.context_reader = std::sync::Arc::new({
        let read = std::sync::Arc::clone(&read);
        move |root, policy, dependencies, cancelled| {
            let context = reader(root, policy, dependencies, cancelled);
            read.notify_one();
            // Returns when the test drops the sender.
            let _released = held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv();
            context
        }
    });
    crate::validation::prepare_initial_workspace(&assembled.context).await?;
    let server = assembled.supervised().await;
    read.notified().await;
    let publish = async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(release);
    };
    let (printed, ()) = tokio::join!(edges(&server, HELLO, "out"), publish);
    let printed = printed?;
    assert!(has_target(&printed, GREET), "{printed:#?}");
    let incoming = edges(&server, GREET, "in").await?;
    assert!(has_target(&incoming, HELLO), "{incoming:#?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// An edited manifest changes no installed file, so the declarations stay.
#[tokio::test]
async fn a_manifest_edit_keeps_the_printed_declarations() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    edges(&server, HELLO, "out").await?;
    let manifest = root.join("pyproject.toml");
    let text = std::fs::read_to_string(&manifest)?;
    std::fs::write(&manifest, format!("# reviewed\n{text}"))?;
    for context in ["after the edit", "with the context read again"] {
        let params = serde_json::from_value(json!({"fqdn": GREET}))?;
        let answer = server.read_symbols(params).await?.0;
        assert_eq!(
            answer.symbols[0].pagination.total, 1,
            "{context}: {answer:#?}"
        );
        server.known_dependency_context().await;
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Both the printed declaration and the reexport remain valid flow endpoints.
#[tokio::test]
async fn retained_declarations_and_reexports_accept_flow_questions() -> TestResult {
    use rift_protocol::mcp_flows::FlowsToolResult;
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, true)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    edges(&server, HELLO, "out").await?;
    for address in [GREET, "rift://symbol/python/greeting#greet"] {
        let request = serde_json::from_value(json!({"from": HELLO, "to": address}))?;
        let answer = server.read_flows(request).await?.0;
        let FlowsToolResult::Flows { flows, .. } = &answer else {
            return Err(format!("{answer:#?}").into());
        };
        assert!(
            flows.iter().any(|flow| flow
                .steps
                .last()
                .is_some_and(|step| step.symbol.as_str() == address)),
            "{answer:#?}"
        );
    }
    let request = serde_json::from_value(json!({"from": GREET, "to": HELLO}))?;
    let answer = server.read_flows(request).await?.0;
    assert!(
        matches!(answer, FlowsToolResult::Flows { .. }),
        "{answer:#?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Symbols use the declaration already kept; its printed source reads without the index.
#[tokio::test]
async fn retained_declarations_read_symbols_and_sources_without_an_engine() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let mut server =
        RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    edges(&server, HELLO, "out").await?;
    server.installed_analyses = std::sync::Arc::default();
    let params = serde_json::from_value(json!({"fqdn": GREET}))?;
    let answer = crate::server::ANSWER_READS
        .scope(crate::server::AnswerReads::default(), async {
            let answer = server.read_symbols(params).await?;
            let asked = crate::server::ANSWER_READS.with(|reads| {
                reads
                    .asked_engine
                    .load(std::sync::atomic::Ordering::Relaxed)
            });
            assert!(
                !asked,
                "symbols must use the kept declaration without asking an engine"
            );
            Ok::<_, crate::server::ToolFailure>(answer)
        })
        .await?
        .0;
    let candidate = answer.symbols[0]
        .candidates
        .first()
        .ok_or("kept declaration")?;
    assert_eq!(candidate.symbol.name, "greet");
    let source = &candidate.sources[0].uri;
    let request =
        serde_json::from_value(json!({"fqdn": GREET, "source": source, "direction": "in"}))?;
    let incoming = server.read_edges(request).await?.0;
    assert!(has_target(&incoming, HELLO), "{incoming:#?}");
    for to in [json!(source), json!({"fqdn": GREET, "source": source})] {
        let request = serde_json::from_value(json!({"from": HELLO, "to": to}))?;
        let flow = server.read_flows(request).await?.0;
        assert!(
            matches!(flow, rift_protocol::mcp_flows::FlowsToolResult::Flows { ref flows, .. } if !flows.is_empty()),
            "{flow:#?}"
        );
    }
    let request = serde_json::from_value(json!({"fqdn": GREET, "source": source}))?;
    assert_eq!(
        server.read_symbols(request).await?.0.symbols[0]
            .pagination
            .total,
        1
    );
    let params = serde_json::from_value(json!({"source": source}))?;
    let answer = server.read_sources(&params, (None, false), &root).await?;
    let text = serde_json::to_string(&answer)?;
    assert!(text.contains("def greet"), "{text}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Editing the installed file invalidates its declaration and its incoming claims together.
#[tokio::test]
async fn an_edit_between_print_and_question_rejects_the_kept_capture() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let core = workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    edges(&server, HELLO, "out").await?;
    let params = serde_json::from_value(json!({"fqdn": GREET}))?;
    let before = server.read_symbols(params).await?.0;
    assert_eq!(before.symbols[0].pagination.total, 1);
    std::fs::write(core, "def renamed(value):\n    return value + 'changed'\n")?;
    let params = serde_json::from_value(json!({"fqdn": GREET}))?;
    let after = server.read_symbols(params).await?.0;
    assert_eq!(after.symbols[0].pagination.total, 0, "{after:#?}");
    let incoming = edges(&server, GREET, "in").await?;
    assert!(!has_target(&incoming, HELLO), "{incoming:#?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Reads `symbol` through the `edges` tool in both directions, as a call that names none does.
pub(super) async fn tool_edges(
    server: &RiftMcp,
    symbol: &str,
) -> TestResult<rift_protocol::mcp_edges::SymbolEdges> {
    let params: rift_protocol::mcp_edges::EdgesParams =
        serde_json::from_value(json!({"symbol": symbol}))?;
    let answer = Box::pin(server.edges_answer(params.request(None)?, &params)).await?;
    Ok(answer.symbols.into_iter().next().ok_or("one symbol")?)
}

/// A printed target answers a call that names no direction with its caller. It stays a known
/// symbol after an edit removed that caller; a misspelled address does not become one.
#[tokio::test]
async fn a_printed_target_stays_a_known_symbol_in_both_directions() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    tool_edges(&server, HELLO).await?;
    let before = tool_edges(&server, GREET).await?;
    assert!(before.closest.is_none(), "{before:#?}");
    let incoming = before.edges.incoming.as_ref().ok_or("incoming edges")?;
    assert!(
        incoming
            .items
            .iter()
            .any(|edge| edge.symbol.as_str() == HELLO),
        "{before:#?}"
    );
    std::fs::write(root.join("app.py"), "def hello():\n    return 'changed'\n")?;
    let after = tool_edges(&server, GREET).await?;
    assert!(after.closest.is_none(), "{after:#?}");
    let incoming = after.edges.incoming.as_ref().ok_or("incoming edges")?;
    assert_eq!(incoming.total, 0, "{after:#?}");
    let wrong = tool_edges(&server, "rift://symbol/python/greeting/core#grete").await?;
    assert!(wrong.closest.is_some(), "{wrong:#?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// A printed target stays an endpoint of a flow after an edit removed its caller: no flow leads
/// there. A misspelled address at the other end does not exist.
#[tokio::test]
async fn a_printed_target_without_a_caller_stays_a_flow_endpoint() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    edges(&server, HELLO, "out").await?;
    let params = serde_json::from_value(json!({"fqdn": GREET}))?;
    let answer = server.read_symbols(params).await?.0;
    let source = &answer.symbols[0].candidates[0].sources[0].uri;
    std::fs::write(root.join("app.py"), "def hello():\n    return 'changed'\n")?;
    let selected = json!({"fqdn": GREET, "source": source});
    for (from, to) in [
        (json!(GREET), json!(HELLO)),
        (json!(source), json!(HELLO)),
        (selected.clone(), json!(HELLO)),
        (json!(HELLO), json!(GREET)),
        (json!(HELLO), json!(source)),
        (json!(HELLO), selected),
    ] {
        let request = serde_json::from_value(json!({"from": from, "to": to}))?;
        let answer = server.read_flows(request).await?.0;
        assert!(
            matches!(
                answer,
                rift_protocol::mcp_flows::FlowsToolResult::Flows { ref flows, total: Some(0), .. }
                    if flows.is_empty()
            ),
            "{from} to {to}: {answer:#?}"
        );
    }
    for (from, to) in [
        (GREET, "rift://symbol/python/app#hallo"),
        ("rift://symbol/python/app#hallo", GREET),
        ("rift://symbol/python/greeting/core#grete", HELLO),
    ] {
        let request = serde_json::from_value(json!({"from": from, "to": to}))?;
        assert!(server.read_flows(request).await.is_err(), "{from} to {to}");
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Different installed declarations sharing a name retain their own incoming callers.
#[tokio::test]
async fn competing_engine_targets_keep_their_own_callers() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let core = workspace(&root, false)?;
    std::fs::write(
        core.with_file_name("other.py"),
        "def greet(value):\n    return value.upper()\n",
    )?;
    std::fs::write(
        root.join("app.py"),
        "from greeting import core, other\n\ndef hello():\n    module = core\n    return module.greet('rift')\n\ndef second():\n    module = other\n    return module.greet('rift')\n",
    )?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    let second = "rift://symbol/python/app#second";
    let other = "rift://symbol/python/greeting/other#greet";
    let first_out = edges(&server, HELLO, "out").await?;
    assert!(has_target(&first_out, GREET), "{first_out:#?}");
    let second_out = edges(&server, second, "out").await?;
    assert!(has_target(&second_out, other), "{second_out:#?}");
    let first_in = edges(&server, GREET, "in").await?;
    assert!(has_target(&first_in, HELLO), "{first_in:#?}");
    assert!(!has_target(&first_in, second), "{first_in:#?}");
    let second_in = edges(&server, other, "in").await?;
    assert!(has_target(&second_in, second), "{second_in:#?}");
    assert!(!has_target(&second_in, HELLO), "{second_in:#?}");
    server.engine_pool().await.shutdown().await;
    Ok(())
}

/// Project edits invalidate incoming claims, while unchanged installed declarations survive.
#[tokio::test]
async fn project_edits_keep_declarations_and_discard_incoming_claims() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    workspace(&root, false)?;
    let server = RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
    edges(&server, HELLO, "out").await?;
    let before = edges(&server, GREET, "in").await?;
    assert!(has_target(&before, HELLO), "{before:#?}");
    std::fs::write(root.join("app.py"), "def hello():\n    return 'changed'\n")?;
    let after = edges(&server, GREET, "in").await?;
    assert_ne!(before.revision, after.revision);
    assert!(!has_target(&after, HELLO), "{after:#?}");
    let answer = server
        .read_symbols(serde_json::from_value(json!({"fqdn": GREET}))?)
        .await?
        .0;
    assert_eq!(answer.symbols[0].pagination.total, 1, "{answer:#?}");
    let source = &answer.symbols[0].candidates[0].sources[0].uri;
    let params = serde_json::from_value(json!({"source": source}))?;
    let answer = server.read_sources(&params, (None, false), &root).await?;
    assert!(
        serde_json::to_string(&answer)?.contains("def greet"),
        "{answer:#?}"
    );
    server.engine_pool().await.shutdown().await;
    Ok(())
}
