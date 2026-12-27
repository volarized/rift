//! Profiles a registered project defines in its own `rift.toml`, through the binary MCP proxy.

use std::collections::BTreeMap;

use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::workspace_client::query;

use crate::harness::{
    StopOnDrop, TestResult, await_workspace_ready, laid_out_workspace, proxied_call,
    proxied_result, proxy_client, tool_failure, within,
};

/// The context string that names the profile `docs` of the registered project `other`.
const PROFILE_CONTEXT: &str = "project=other&profile=docs";

const PRIMARY_SOURCE: &str = "pub fn beacon() -> u32 { 11 }";
const PROJECT_SOURCE: &str = "pub fn beacon() -> u32 { 22 }";
const PROFILE_SOURCE: &str = "pub fn beacon() -> u32 { 33 }";
const PROJECT_STAGED: &str = "pub fn beacon() -> u32 { 4400 }";
const PROFILE_STAGED: &str = "pub fn beacon() -> u32 { 5500 }";
const MANIFEST: &str =
    "[package]\nname=\"profile_fixture\"\nversion=\"1.0.0\"\n[lib]\npath=\"lib.rs\"\n";

/// Each `beacon` hit a search answers, keyed by its owner's local scope.
async fn beacons(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    scope: &str,
) -> TestResult<BTreeMap<String, (String, Option<String>)>> {
    let parameters = serde_json::from_value(json!({
        "query":"beacon", "target":"symbol", "scope":scope,
        "paths":{"include":["lib.rs"]}, "include":{"source": true}, "max_results":10,
    }))?;
    let arguments = query::retrieval(&parameters)?;
    let answer = crate::workspace_client::query_after_population(client, &arguments).await?;
    let mut hits = BTreeMap::new();
    for hit in query::rows(&answer)? {
        let id = query::iri(hit, "symbol")?;
        SymbolAddress::parse(id)?;
        let owner = rift_protocol::identity::parse_local_scope(scope)?.local_scope()?;
        let source = query::literal(hit, "source").ok().map(str::to_owned);
        let previous = hits.insert(owner, (id.to_owned(), source));
        assert!(previous.is_none(), "each project answers once: {answer}");
    }
    Ok(hits)
}

/// Asserts that `scope` is refused with the accepted scopes of the connection.
async fn require_unregistered_scope(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    scope: &str,
) -> TestResult {
    let scope = oxrdf::Literal::from(scope);
    let arguments = json!({"query": format!(
        "SELECT ?hit {{ SERVICE :search {{ ?hit :query 'beacon'; :target 'symbol'; :scope {scope}; :index ?index }} }}"
    )});
    let response = within(
        "unregistered profile scope",
        client.call_tool(crate::workspace_client::tool_request("search", &arguments)),
    )
    .await?;
    let failure = tool_failure(&response?)?;
    assert!(
        failure
            .message
            .contains("accepted local@other, local@other:docs, field scope"),
        "{scope}: {failure:?}"
    );
    Ok(())
}

/// One project registration serves its primary tree and each of its own profiles.
#[tokio::test]
async fn project_profiles_serve_distinct_scopes_through_one_connection() -> TestResult {
    let registered = laid_out_workspace(
        &[
            ("Cargo.toml", MANIFEST),
            ("lib.rs", &format!("{PROJECT_SOURCE}\n")),
            ("docs/Cargo.toml", MANIFEST),
            ("docs/lib.rs", &format!("{PROFILE_SOURCE}\n")),
        ],
        "[profiles.docs]\nroot = 'docs'\n",
    )?;
    let registered_root = registered.path().canonicalize()?;
    let docs = registered_root.join("docs");
    // A change compares states of a repository.
    rift_history::fixture::init(&registered_root);
    rift_history::fixture::commit_all(&registered_root, "add the project");
    for (path, staged, saved) in [
        ("lib.rs", PROJECT_STAGED, PROJECT_SOURCE),
        ("docs/lib.rs", PROFILE_STAGED, PROFILE_SOURCE),
    ] {
        std::fs::write(registered_root.join(path), format!("{staged}\n"))?;
        rift_history::fixture::git(&registered_root, &["add", path]);
        std::fs::write(registered_root.join(path), format!("{saved}\n"))?;
    }
    let registration = format!(
        "[projects]\nother = '{}'\n",
        registered_root.to_string_lossy()
    );
    let primary = laid_out_workspace(
        &[
            ("Cargo.toml", MANIFEST),
            ("lib.rs", &format!("{PRIMARY_SOURCE}\n")),
        ],
        &registration,
    )?;
    let root = primary.path();
    let _primary_stop = StopOnDrop::new(root);
    let _registered_stop = StopOnDrop::new(&registered_root);
    let _docs_stop = StopOnDrop::new(&docs);
    for project in [&registered_root, &docs] {
        let warm = proxy_client(project).await?;
        await_workspace_ready(&warm).await?;
        warm.cancel().await?;
    }
    let client = proxy_client(root).await?;
    await_workspace_ready(&client).await?;

    let project_hits = beacons(&client, "local@other").await?;
    assert_eq!(
        project_hits.keys().collect::<Vec<_>>(),
        ["local@other"],
        "the registered project leaves its profile folder to the profile"
    );
    assert_eq!(
        project_hits["local@other"].1.as_deref(),
        Some(PROJECT_SOURCE)
    );
    let profile_hits = beacons(&client, "local@other:docs").await?;
    let (profile_id, profile_source) = &profile_hits["local@other:docs"];
    assert_eq!(profile_hits.len(), 1);
    assert_eq!(profile_source.as_deref(), Some(PROFILE_SOURCE));
    assert!(profile_id.starts_with("rift://symbol/"), "{profile_id}");
    let primary_hits = beacons(&client, "local").await?;
    assert_eq!(primary_hits["local"].1.as_deref(), Some(PRIMARY_SOURCE));
    let all = crate::workspace_client::query_after_population(&client, &rift_protocol::query::QueryParams {
            context: rift_protocol::identity::SymbolNamespace::Local,
            include: rift_protocol::query::QueryInclude::default(),
        query: "SELECT (COUNT(?hit) AS ?count) { SERVICE :search { ?hit :query 'beacon'; :target 'file'; :scope 'all' } }".to_owned(),
        language: rift_protocol::query::QueryLanguage::Sparql,
    ..Default::default()
    }).await?;
    let [count] = query::rows(&all)? else {
        return Err(format!("one all-scope count: {all}").into());
    };
    assert_eq!(query::literal(count, "count")?, "3");

    assert_exact_profile_reads(&client, profile_id).await?;
    assert_project_context_reads(&client, profile_id, &project_hits["local@other"].0).await?;
    assert_reads_across_projects(&client, &primary_hits["local"].0, profile_id).await?;
    for scope in ["local@other:api", "local:docs"] {
        require_unregistered_scope(&client, scope).await?;
    }
    let linked = tempfile::tempdir()?;
    assert_services_read_their_worktree(&client, &registered_root, linked.path()).await?;
    client.cancel().await?;
    Ok(())
}

/// Each project's source selector routes public symbol and edge addresses to that project.
async fn assert_reads_across_projects(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    primary_id: &str,
    profile_id: &str,
) -> TestResult {
    for (context, id) in [
        (
            rift_protocol::identity::SymbolNamespace::NamedProfileLocal {
                project: "other".into(),
                name: "docs".into(),
            },
            profile_id,
        ),
        (rift_protocol::identity::SymbolNamespace::Local, primary_id),
    ] {
        let request = crate::workspace_client::symbol_source_request(id, &context, "lib.rs")?;
        let answer = proxied_call(client, "edges", &request).await?;
        let entry = &answer["symbols"][0];
        assert_eq!(entry["symbol"], request["symbol"], "{answer}");
        let symbols = proxied_call(client, "symbols", &request).await?;
        assert_eq!(symbols["symbol"], request["symbol"]);
        let selected = rift_protocol::identity::SourceAddress::parse(
            request["source"].as_str().ok_or("selected source")?,
        )?;
        let uri = rift_protocol::identity::SourceAddress::parse(
            symbols["sources"][0]["source"]
                .as_str()
                .ok_or("symbol source")?,
        )?;
        // An answer leaves out `project=local`, the served project.
        let owner = |address: &rift_protocol::identity::SourceAddress, key: &str| {
            address
                .selector(key)
                .filter(|value| key != "project" || *value != "local")
                .map(str::to_owned)
        };
        for key in ["project", "profile"] {
            assert_eq!(owner(&uri, key), owner(&selected, key), "{answer}");
        }
        for direction in ["in", "out"] {
            let items = entry["edges"][direction]["items"].as_array();
            for at in items
                .into_iter()
                .flatten()
                .flat_map(|item| item["at"].as_array().into_iter().flatten())
            {
                let place = rift_protocol::identity::SourceAddress::parse(
                    at["source"].as_str().ok_or("edge source")?,
                )?;
                for key in ["project", "profile"] {
                    assert_eq!(owner(&place, key), owner(&selected, key), "{answer}");
                }
            }
        }
    }
    Ok(())
}

async fn selected_syntax_rows(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    id: &str,
    context: &str,
) -> TestResult<Vec<serde_json::Value>> {
    let answer = proxied_call(client, "search", &json!({
        "context":context,
        "query":format!("SELECT (<{id}> AS ?symbol) ?index ?source {{ ?element a :SyntaxElement; :of <{id}>; :index ?index; :source ?source }} ORDER BY ?index")
    })).await?;
    Ok(query::rows(&answer)?.to_vec())
}

async fn assert_exact_profile_reads(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    profile_id: &str,
) -> TestResult {
    let context = SymbolNamespace::NamedProfileLocal {
        project: "other".into(),
        name: "docs".into(),
    };
    let found = proxied_call(
        client,
        "symbols",
        &crate::workspace_client::symbol_source_request(profile_id, &context, "lib.rs")?,
    )
    .await?;
    assert_eq!(found["symbol"], profile_id);
    let sources = found["sources"].as_array().ok_or("sources")?;
    assert_eq!(sources.len(), 1);
    let source = rift_protocol::identity::SourceAddress::parse(
        sources[0]["source"].as_str().ok_or("source address")?,
    )?;
    assert_eq!(source.selector("project"), Some("other"));
    assert_eq!(source.selector("profile"), Some("docs"));

    let syntax = selected_syntax_rows(client, profile_id, PROFILE_CONTEXT).await?;
    let item = syntax
        .iter()
        .find(|row| row["index"]["value"] == "0")
        .ok_or("profile syntax root")?;
    assert_eq!(
        crate::workspace_client::query::iri(item, "symbol")?,
        profile_id
    );
    assert_eq!(crate::workspace_client::query::literal(item, "index")?, "0");
    assert_eq!(
        crate::workspace_client::query::literal(item, "source")?,
        PROFILE_SOURCE
    );

    Ok(())
}

/// The first source of the one symbol a `symbols` answer names, and the context it read.
fn answered_source(answer: &CallToolResult) -> TestResult<(serde_json::Value, String)> {
    let structured = answer
        .structured_content
        .as_ref()
        .ok_or("symbols returns structured content")?;
    let context = structured["context"]["value"]
        .as_str()
        .ok_or_else(|| format!("the answer names its context: {structured}"))?
        .to_owned();
    Ok((structured["symbols"][0].clone(), context))
}

/// The `:context` of a `SERVICE :search` reads the live or the staged files of the registered
/// project and the profile it names, over the pages of one query too.
async fn assert_service_context_reads(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
) -> TestResult {
    // A service names its own context, beside a call that names none.
    for (selector, context, source) in [
        (":pattern", PROFILE_CONTEXT, PROFILE_SOURCE),
        (":pattern", "project=other", PROJECT_SOURCE),
        (":query", "project=other&staged=true", PROJECT_STAGED),
    ] {
        let answer = proxied_call(client, "search", &json!({"query": format!(
            "SELECT ?source {{ SERVICE :search {{ ?hit {selector} 'beacon'; :context '{context}'; :target 'symbol'; :source ?source }} }}"
        )}))
        .await?;
        let sources = query::rows(&answer)?
            .iter()
            .map(|row| query::literal(row, "source").map(str::to_owned))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(sources, [source], "{context}: {answer}");
    }

    // Each page reads the staged files anew, and the second continues the first.
    let staged = |context: &str| {
        format!(
            "{{ SERVICE :search {{ ?hit :query 'beacon'; :context '{context}&staged=true'; :target 'symbol'; :source ?source }} }}"
        )
    };
    let statement = format!(
        "SELECT ?source {{ {} UNION {} }} ORDER BY ?source",
        staged("project=other"),
        staged(PROFILE_CONTEXT)
    );
    for (page, source) in [(1, PROJECT_STAGED), (2, PROFILE_STAGED)] {
        let request = json!({"query": statement, "page": page, "max_results": 1});
        let answer = proxied_call(client, "search", &request).await?;
        let [row] = query::rows(&answer)? else {
            return Err(format!("one declaration on a page: {answer}").into());
        };
        assert_eq!(query::literal(row, "source")?, source, "page {page}");
    }
    Ok(())
}

/// With a second worktree of the registered project, added in `folder`, a service reads the
/// checkout it names beside a call that names the other one, live and staged.
async fn assert_services_read_their_worktree(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    registered: &std::path::Path,
    folder: &std::path::Path,
) -> TestResult {
    let agent = folder.join("agent-a");
    let path = agent.to_str().ok_or("a UTF-8 worktree folder")?;
    rift_history::fixture::git(
        registered,
        &["worktree", "add", "-q", "-b", "agent-a", path, "HEAD"],
    );
    let returning = |number: u32| format!("pub fn beacon() -> u32 {{ {number} }}");
    for (owner, file, main, main_staged, live, staged) in [
        (
            "project=other",
            "lib.rs",
            PROJECT_SOURCE,
            PROJECT_STAGED,
            returning(66),
            returning(6600),
        ),
        (
            PROFILE_CONTEXT,
            "docs/lib.rs",
            PROFILE_SOURCE,
            PROFILE_STAGED,
            returning(77),
            returning(7700),
        ),
    ] {
        std::fs::write(agent.join(file), format!("{staged}\n"))?;
        rift_history::fixture::git(&agent, &["add", file]);
        std::fs::write(agent.join(file), format!("{live}\n"))?;
        for (call, service, source) in [
            ("worktree=.", "worktree=agent-a", live.as_str()),
            (
                "worktree=.",
                "worktree=agent-a&staged=true",
                staged.as_str(),
            ),
            ("worktree=agent-a", "worktree=.", main),
            ("worktree=agent-a", "worktree=.&staged=true", main_staged),
        ] {
            let request = json!({"context": format!("{call}&{owner}"), "query": format!(
                "SELECT ?source {{ SERVICE :search {{ ?hit :query 'beacon'; :context '{service}'; :target 'symbol'; :source ?source }} }}"
            )});
            let answer = proxied_call(client, "search", &request).await?;
            let [row] = query::rows(&answer)? else {
                return Err(format!("{owner} {service}: one declaration: {answer}").into());
            };
            assert_eq!(query::literal(row, "source")?, source, "{owner} {service}");
        }
    }
    Ok(())
}

/// The `project` key of a context reads the registered project it names, alone and with
/// that project's profile; the answer names the project in its context, that context read
/// again answers the same rows, and a project no registration names is refused with the
/// registered ones.
async fn assert_project_context_reads(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    profile_id: &str,
    project_id: &str,
) -> TestResult {
    for (context, id, written, profile, source) in [
        (
            PROFILE_CONTEXT,
            profile_id,
            "worktree=.&project=other&profile=docs",
            Some("docs"),
            PROFILE_SOURCE,
        ),
        (
            "project=other",
            project_id,
            "worktree=.&project=other",
            None,
            PROJECT_SOURCE,
        ),
        (
            "project=other&profile=docs&staged=true",
            profile_id,
            "worktree=.&staged=true&project=other&profile=docs",
            Some("docs"),
            PROFILE_STAGED,
        ),
        (
            "project=other&staged=true",
            project_id,
            "worktree=.&staged=true&project=other",
            None,
            PROJECT_STAGED,
        ),
    ] {
        let request = json!({"symbol": id, "context": context});
        let answer = proxied_result(client, "symbols", &request).await?;
        assert_ne!(answer.is_error, Some(true), "{context}: {answer:?}");
        let (entry, answered) = answered_source(&answer)?;
        assert_eq!(answered, written, "{context}");
        let text = answer
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .map(|text| text.text.as_str())
            .collect::<String>();
        assert!(
            text.contains(&format!("context: {written} (main worktree)")),
            "{context}: {text}"
        );
        let address = entry.to_string();
        assert!(address.contains("project=other"), "{context}: {entry}");
        assert_eq!(
            address.contains("profile=docs"),
            profile.is_some(),
            "{context}: {entry}"
        );

        let copied = format!("context: {written} (main worktree)");
        let again =
            proxied_result(client, "symbols", &json!({"symbol": id, "context": copied})).await?;
        let (replayed, replayed_context) = answered_source(&again)?;
        assert_eq!(replayed_context, written, "{context}");
        assert_eq!(replayed, entry, "a copied context line reads the same rows");

        let syntax = selected_syntax_rows(client, id, &copied).await?;
        let item = syntax
            .iter()
            .find(|row| row["index"]["value"] == "0")
            .ok_or("project syntax root")?;
        assert_eq!(query::literal(item, "source")?, source, "{context}");
    }

    assert_service_context_reads(client).await?;

    // A change names the project in both contexts of its answer.
    let change = proxied_call(
        client,
        "change",
        &json!({"from": "project=other&revision=HEAD"}),
    )
    .await?;
    assert_eq!(
        change["from"]["value"], "worktree=.&revision=HEAD&project=other",
        "{change}"
    );
    assert_eq!(
        change["to"]["value"], "worktree=.&project=other",
        "{change}"
    );

    let arguments = json!({"symbol": profile_id, "context": "project=missing&profile=docs"});
    let response = within(
        "unknown project context",
        client.call_tool(crate::workspace_client::tool_request("symbols", &arguments)),
    )
    .await?;
    let refusal = tool_failure(&response?)?.text;
    assert!(
        refusal.contains("There is no project missing registered in rift.toml"),
        "{refusal}"
    );
    assert!(refusal.contains("context: project=other"), "{refusal}");
    Ok(())
}
