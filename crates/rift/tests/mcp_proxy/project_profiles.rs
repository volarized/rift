//! Profiles a registered project defines in its own `rift.toml`, through the binary MCP proxy.

use std::collections::BTreeMap;

use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::symbol_read::SymbolCandidatesResult;
use serde_json::json;

use crate::workspace_client::query;

use crate::harness::{
    StopOnDrop, TestResult, await_workspace_ready, laid_out_workspace, proxied_call, proxy_client,
    within,
};

const PRIMARY_SOURCE: &str = "pub fn beacon() -> u32 { 11 }";
const PROJECT_SOURCE: &str = "pub fn beacon() -> u32 { 22 }";
const PROFILE_SOURCE: &str = "pub fn beacon() -> u32 { 33 }";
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
        let owner = SymbolFqdn::parse(id)?
            .namespace()
            .with_registry(None)?
            .local_scope()?;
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
    let Err(rmcp::ServiceError::McpError(failure)) = response else {
        return Err(format!("expected unregistered scope refusal: {response:?}").into());
    };
    assert!(
        failure.message.contains("local@other"),
        "{scope}: {failure:?}"
    );
    assert!(
        failure.message.contains("local@other:docs"),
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
    assert!(
        profile_id.starts_with("rift://symbol/local@other:docs/~/"),
        "{profile_id}"
    );
    let primary_hits = beacons(&client, "local").await?;
    assert_eq!(primary_hits["local"].1.as_deref(), Some(PRIMARY_SOURCE));
    let all = crate::workspace_client::query_after_population(&client, &rift_protocol::query::QueryParams {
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
    assert_list_reads_across_projects(&client, &primary_hits["local"].0, profile_id).await?;
    for scope in ["local@other:api", "local:docs"] {
        require_unregistered_scope(&client, scope).await?;
    }
    client.cancel().await?;
    Ok(())
}

/// A list naming symbols of two projects goes to each project once and answers the entries
/// in request order, each with its own owner.
async fn assert_list_reads_across_projects(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    primary_id: &str,
    profile_id: &str,
) -> TestResult {
    for tool in ["edges"] {
        let result = crate::harness::proxied_result(
            client,
            tool,
            &json!({ "fqdn": [profile_id, primary_id] }),
        )
        .await?;
        let answer = result
            .structured_content
            .ok_or_else(|| format!("{tool}: a structured answer"))?;
        let entries = answer["symbols"]
            .as_array()
            .ok_or_else(|| format!("{tool}: {answer}"))?;
        let ids = entries
            .iter()
            .map(|entry| {
                entry["symbol"]["fqdn"]
                    .as_str()
                    .or_else(|| entry["fqdn"].as_str())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, [profile_id, primary_id], "{tool}: {answer}");
    }
    let mut projects = Vec::new();
    for id in [profile_id, primary_id] {
        let request = crate::workspace_client::symbol_source_request(id, "lib.rs")?;
        let answer = proxied_call(client, "symbols", &request).await?;
        assert_eq!(answer["fqdn"], request["fqdn"]);
        let uri = rift_protocol::identity::SourceAddress::parse(
            answer["candidates"][0]["sources"][0]["uri"]
                .as_str()
                .ok_or("candidate source")?,
        )?;
        projects.push((
            uri.selector("project").ok_or("project")?.to_owned(),
            uri.selector("profile").map(str::to_owned),
        ));
    }
    assert_eq!(
        projects,
        [
            ("other".into(), Some("docs".into())),
            ("local".into(), None)
        ]
    );
    let query = format!(
        "SELECT DISTINCT ?symbol ?order {{ VALUES (?symbol ?order) {{ (<{profile_id}> 0) (<{primary_id}> 1) }} ?element a :SyntaxElement; :of ?symbol; :index 0 }} ORDER BY ?order"
    );
    let answer = proxied_call(client, "search", &json!({"query":query})).await?;
    assert_eq!(answer["outcome"], "unavailable", "{answer}");
    assert_eq!(answer["reason"], "insufficient_coverage", "{answer}");
    // Each syntax read selects one project's publication; a VALUES list does not
    // select a combined graph of registered projects.
    let mut rows = Vec::new();
    for id in [profile_id, primary_id] {
        rows.extend(
            crate::workspace_client::syntax_rows(client, id, None)
                .await?
                .into_iter()
                .filter(|row| row["index"]["value"] == "0"),
        );
    }
    let ids = rows
        .iter()
        .map(|row| crate::workspace_client::query::iri(row, "symbol"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(ids, [profile_id, primary_id], "{answer}");

    Ok(())
}

async fn assert_exact_profile_reads(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    profile_id: &str,
) -> TestResult {
    let request = crate::workspace_client::symbol_source_request(profile_id, "lib.rs")?;
    let found = proxied_call(client, "symbols", &request).await?;
    let found: SymbolCandidatesResult = serde_json::from_value(found)?;
    let SymbolCandidatesResult::Candidates {
        fqdn, candidates, ..
    } = found
    else {
        return Err("project profile symbol unavailable".into());
    };
    assert_eq!(
        fqdn.as_str(),
        request["fqdn"].as_str().ok_or("public address")?
    );
    assert_eq!(
        SymbolFqdn::parse(profile_id)?.namespace(),
        SymbolNamespace::NamedProfileLocal {
            project: "other".into(),
            name: "docs".into()
        }
    );
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].sources.len(), 1);
    assert_eq!(
        candidates[0].sources[0].uri.selector("project"),
        Some("other")
    );
    assert_eq!(
        candidates[0].sources[0].uri.selector("profile"),
        Some("docs")
    );

    let syntax = crate::workspace_client::syntax_rows(client, profile_id, None).await?;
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
