//! A registered project that is a folder inside a larger repository, through the binary MCP
//! proxy.

use rmcp::service::{RoleClient, RunningService};
use serde_json::json;

use crate::workspace_client::query;

use crate::harness::{
    StopOnDrop, TestResult, await_workspace_ready, in_worktree, laid_out_workspace, proxied_call,
    proxied_result, proxy_client, tool_failure,
};

const MANIFEST: &str =
    "[package]\nname=\"folder_fixture\"\nversion=\"1.0.0\"\n[lib]\npath=\"lib.rs\"\n";

/// The caller of `beacon` that the project declares in one worktree alone.
const TOTAL: &str = "pub fn total() -> u32 { beacon() }";
/// The address of the project's package, as [`write_packages`] names it.
const WEB: &str = "rift://symbol/rust/web_fixture";

/// The declaration every folder of the fixture has, told apart by the `number` it returns.
fn beacon(number: u32) -> String {
    format!("pub fn beacon() -> u32 {{ {number} }}")
}

/// Saves `live` in `checkout` with `staged` in its index.
fn edit(checkout: &std::path::Path, staged: u32, live: u32) -> TestResult {
    let file = "packages/web/lib.rs";
    std::fs::write(checkout.join(file), format!("{}\n", beacon(staged)))?;
    rift_history::fixture::git(checkout, &["add", file]);
    std::fs::write(checkout.join(file), format!("{}\n", beacon(live)))?;
    Ok(())
}

/// Asserts that `search`, the search service and `sources` read `source` in `context`.
async fn assert_reads(
    client: &RunningService<RoleClient, ()>,
    context: &str,
    source: &str,
) -> TestResult {
    let service = |named: &str| {
        format!(
            "SELECT ?source {{ SERVICE :search {{ ?hit :query 'beacon'; {named} :target 'symbol'; :source ?source }} }}"
        )
    };
    for request in [
        json!({"context": context, "query": service("")}),
        json!({"query": service(&format!(":context '{context}';"))}),
    ] {
        let answer = proxied_call(client, "search", &request).await?;
        let [row] = query::rows(&answer)? else {
            return Err(format!("{request}: one declaration: {answer}").into());
        };
        assert_eq!(query::literal(row, "source")?, source, "{request}");
    }
    let request = json!({
        "context": context,
        "source": "rift://source?namespace=local&project=web&path=lib.rs",
    });
    let answer = proxied_call(client, "sources", &request).await?;
    assert_eq!(answer["sources"][0]["text"], source, "{request}: {answer}");
    Ok(())
}

/// The root of the repository and the project's folder declare the same symbol, and so does
/// each worktree, so an answer from another folder shows another number.
#[tokio::test]
async fn a_project_folder_of_a_repository_is_read_in_each_worktree() -> TestResult {
    let repository = laid_out_workspace(
        &[("Cargo.toml", MANIFEST), ("lib.rs", &beacon(1))],
        "[profiles.web]\nroot = 'packages/web'\n",
    )?;
    let main = repository.path().canonicalize()?;
    let web = main.join("packages").join("web");
    rift_history::fixture::init(&main);
    rift_history::fixture::commit_all(&main, "add the root");
    std::fs::create_dir_all(&web)?;
    std::fs::write(web.join("Cargo.toml"), MANIFEST)?;
    std::fs::write(web.join("lib.rs"), format!("{}\n", beacon(2)))?;
    rift_history::fixture::commit_all(&main, "add the project");
    let linked = tempfile::tempdir()?;
    let linked = linked.path().canonicalize()?;
    for (name, revision) in [("agent-a", "HEAD"), ("before", "HEAD~1")] {
        let folder = linked.join(name);
        let folder = folder.to_str().ok_or("a UTF-8 worktree folder")?;
        let arguments = ["worktree", "add", "-q", "--detach", folder, revision];
        rift_history::fixture::git(&main, &arguments);
    }
    edit(&main, 2200, 22)?;
    edit(&linked.join("agent-a"), 4400, 44)?;

    let registration = format!("[projects]\nweb = '{}'\n", web.to_string_lossy());
    let primary = laid_out_workspace(
        &[("Cargo.toml", MANIFEST), ("lib.rs", &beacon(3))],
        &registration,
    )?;
    let _primary_stop = StopOnDrop::new(primary.path());
    let _repository_stop = StopOnDrop::new(&main);
    let client = proxy_client(primary.path()).await?;
    await_workspace_ready(&client).await?;

    for (context, number) in [
        ("project=web&worktree=.", 22),
        ("project=web&worktree=.&staged=true", 2200),
        ("project=web&worktree=.&revision=HEAD", 2),
        ("project=web&worktree=agent-a", 44),
        ("project=web&worktree=agent-a&staged=true", 4400),
    ] {
        assert_reads(&client, context, &beacon(number)).await?;
    }

    let sides = json!({
        "from": "project=web&worktree=.&revision=HEAD",
        "to": "project=web&worktree=agent-a",
    });
    let change = proxied_call(&client, "change", &sides).await?;
    let changes = change["changes"].as_array().ok_or("changes")?;
    assert!(!changes.is_empty(), "{change}");
    for entry in changes {
        let after = entry["after"]["source"].as_str();
        let after = after.ok_or("a changed source")?;
        assert!(after.contains("path=lib.rs"), "{change}");
    }

    for (tool, arguments) in [
        (
            "search",
            json!({"context": "project=web&worktree=before", "query": "ASK { ?s a :Symbol }"}),
        ),
        (
            "change",
            json!({"from": "project=web&worktree=before", "to": "project=web&worktree=."}),
        ),
    ] {
        let refused = proxied_result(&client, tool, &arguments).await?;
        let refusal = tool_failure(&refused)?.text;
        assert!(
            refusal.contains("worktree before has no folder"),
            "{tool}: {refusal}"
        );
    }
    client.cancel().await?;
    Ok(())
}

/// Writes the packages of `checkout`, each with a `beacon` of its own number. The project
/// folder also declares `caller`, when it is given.
fn write_packages(
    checkout: &std::path::Path,
    packages: &[(&str, &str, u32)],
    caller: &str,
) -> TestResult {
    for (folder, name, number) in packages {
        let folder = checkout.join(folder);
        std::fs::create_dir_all(&folder)?;
        let manifest = MANIFEST.replace("folder_fixture", name);
        std::fs::write(folder.join("Cargo.toml"), manifest)?;
        let caller = if *name == "web_fixture" { caller } else { "" };
        let text = format!("{}\n{caller}", beacon(*number));
        std::fs::write(folder.join("lib.rs"), text)?;
    }
    Ok(())
}

/// A context that names a worktree reads the profiles and the projects of the repository in
/// that worktree too: the scopes of a search, and an address that names a project. The
/// number each folder returns differs between the worktrees, and `total` is declared in
/// `agent-a` alone.
#[tokio::test]
async fn a_worktree_of_the_context_holds_for_every_project_of_its_repository() -> TestResult {
    let repository = laid_out_workspace(
        &[],
        "[projects]\nweb = 'packages/web'\n[profiles.docs]\nroot = 'docs'\n",
    )?;
    let main = repository.path().canonicalize()?;
    let packages = |first: u32| {
        [
            ("", "root_fixture", first),
            ("docs", "docs_fixture", first + 1),
            ("packages/web", "web_fixture", first + 2),
        ]
    };
    rift_history::fixture::init(&main);
    write_packages(&main, &packages(11)[..2], "")?;
    rift_history::fixture::commit_all(&main, "add the root and its docs");
    write_packages(&main, &packages(11), "")?;
    rift_history::fixture::commit_all(&main, "add the project");
    let linked = tempfile::tempdir()?;
    let linked = linked.path().canonicalize()?;
    for (name, revision) in [("agent-a", "HEAD"), ("before", "HEAD~1")] {
        let folder = linked.join(name);
        let folder = folder.to_str().ok_or("a UTF-8 worktree folder")?;
        let arguments = ["worktree", "add", "-q", "--detach", folder, revision];
        rift_history::fixture::git(&main, &arguments);
    }
    write_packages(
        &linked.join("agent-a"),
        &packages(41),
        &format!("{TOTAL}\n"),
    )?;

    let (docs, web) = (main.join("docs"), main.join("packages/web"));
    let _stops = [&main, &docs, &web].map(|root| StopOnDrop::new(root));
    let client = proxy_client(&main).await?;
    in_worktree(&main, await_workspace_ready(&client)).await?;
    assert_scopes_read_their_worktree(&client).await?;
    assert_addresses_read_their_worktree(&client).await?;
    client.cancel().await?;
    Ok(())
}

/// Asserts that each scope reads the numbers of the worktree the context names, and that
/// `all` leaves the project out where the worktree has no folder of it. A search of the project
/// at a commit that has the folder reads it whatever the worktree has.
async fn assert_scopes_read_their_worktree(client: &RunningService<RoleClient, ()>) -> TestResult {
    for (context, scope, numbers) in [
        ("worktree=agent-a", "local:docs", &[42][..]),
        ("worktree=agent-a", "local@web", &[43][..]),
        ("worktree=agent-a", "all", &[41, 42, 43][..]),
        ("worktree=.", "all", &[11, 12, 13][..]),
        ("worktree=before", "all", &[11, 12][..]),
        ("worktree=before&revision=main", "local@web", &[13][..]),
    ] {
        let request = json!({
            "context": context,
            "query": format!(
                "SELECT ?source {{ SERVICE :search {{ ?hit :query 'beacon'; :scope '{scope}'; :target 'symbol'; :source ?source }} }} ORDER BY ?source"
            ),
        });
        let answer = proxied_call(client, "search", &request).await?;
        let mut sources = query::rows(&answer)?
            .iter()
            .map(|row| query::literal(row, "source"))
            .collect::<Result<Vec<_>, _>>()?;
        // The search also finds the caller of `beacon`.
        sources.retain(|source| *source != TOTAL);
        let expected: Vec<_> = numbers.iter().map(|number| beacon(*number)).collect();
        assert_eq!(sources, expected, "{request}: {answer}");
    }
    Ok(())
}

/// Asserts that an address of the project reads the worktree the context names in each tool.
async fn assert_addresses_read_their_worktree(
    client: &RunningService<RoleClient, ()>,
) -> TestResult {
    let context = "worktree=agent-a";
    let file = "rift://source?namespace=local&project=web&path=lib.rs";
    let request = json!({"context": context, "source": file});
    let answer = proxied_call(client, "sources", &request).await?;
    let text = answer["sources"][0]["text"].as_str().ok_or("the file")?;
    assert!(text.contains(&beacon(43)), "{answer}");
    let request = json!({"context": context, "symbol": format!("{WEB}#total"), "source": file});
    let answer = proxied_call(client, "symbols", &request).await?;
    let sources = answer["sources"].as_array().ok_or("the declaration")?;
    assert_eq!(sources.len(), 1, "{answer}");
    let answer = proxied_call(client, "edges", &request).await?;
    let calls = answer["symbols"][0]["edges"]["out"].to_string();
    assert!(calls.contains(&format!("{WEB}#beacon")), "{answer}");
    let start = beacon(43).len() + 1;
    let end = start + TOTAL.len();
    let request = json!({
        "context": context, "from": format!("{file}#{start}-{end}"), "to": format!("{WEB}#beacon"),
    });
    let answer = proxied_call(client, "flows", &request).await?;
    let flows = answer["flows"].as_array().ok_or("the flows")?;
    assert_eq!(flows.len(), 1, "{answer}");

    let request = json!({"context": "worktree=before", "source": file});
    let refused = proxied_result(client, "sources", &request).await?;
    let refusal = tool_failure(&refused)?.text;
    assert!(
        refusal.contains("worktree before has no folder"),
        "{refusal}"
    );
    Ok(())
}

#[tokio::test]
async fn each_registered_project_reads_its_own_current_file_during_a_root_rebuild() -> TestResult {
    let extra =
        |number| laid_out_workspace(&[("Cargo.toml", MANIFEST), ("lib.rs", &beacon(number))], "");
    let web = extra(2)?;
    let other = extra(3)?;
    let projects = format!(
        "[projects]\nweb = '{}'\nother = '{}'\n",
        web.path().display(),
        other.path().display(),
    );
    let root = laid_out_workspace(
        &[("Cargo.toml", MANIFEST), ("lib.rs", &beacon(1))],
        &projects,
    )?;
    let _stops = [&root, &web, &other].map(|project| StopOnDrop::new(project.path()));
    let client = proxy_client(root.path()).await?;
    await_workspace_ready(&client).await?;
    let request = |project: &str| {
        json!({
            "context": format!("project={project}"),
            "source": format!("rift://source?namespace=local&project={project}&path=lib.rs")
        })
    };
    let web_request = request("web");
    let other_request = request("other");
    let before = proxied_call(&client, "sources", &web_request).await?;
    assert_eq!(before["sources"][0]["text"], beacon(2));
    let before = proxied_call(&client, "sources", &other_request).await?;
    assert_eq!(before["sources"][0]["text"], beacon(3));

    std::fs::write(root.path().join("lib.rs"), "pub fn changed() {}\n")?;
    std::fs::write(other.path().join("lib.rs"), beacon(4))?;
    let query = json!({"query":"ASK { ?s a :Symbol; :name 'changed' }"});
    let (root_answer, unchanged, edited) = tokio::join!(
        proxied_call(&client, "search", &query),
        proxied_call(&client, "sources", &web_request),
        proxied_call(&client, "sources", &other_request),
    );
    assert_eq!(unchanged?["sources"][0]["text"], beacon(2));
    assert_eq!(edited?["sources"][0]["text"], beacon(4));
    assert_eq!(root_answer?["answer"]["value"], true);
    client.cancel().await?;
    Ok(())
}
