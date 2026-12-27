use std::path::Path;

use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rmcp::ServiceExt as _;
use rmcp::model::{GetExtensions as _, ReadResourceRequestParams, ResourceContents};

use super::super::{RiftProxy, Upstream, projects};
use crate::output::OutputPolicy;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn proxy(root: &Path, other: &Path) -> RiftProxy {
    let mut saved = rift_protocol::configuration::ProjectsConfiguration::default();
    saved.insert("sample".into(), other.to_string_lossy().into_owned());
    let configuration = rift_server::load_configuration(root).expect("source configuration");
    let registrations = projects::Registrations::accept(root, &saved, &[], None)
        .expect("registrations")
        .with_profiles(root, &configuration)
        .expect("profiles");
    RiftProxy::with_configuration(
        root,
        rift_protocol::lock::ProductIdentity {
            version: "0.0.125".into(),
        },
        OutputPolicy::All,
        &rift_protocol::configuration::ServerConfiguration::default(),
        registrations,
    )
}

fn address(selectors: &[(&str, &str)]) -> SourceAddress {
    selectors
        .iter()
        .fold(
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path("file".into())),
            |builder, (key, value)| builder.selector(*key, *value),
        )
        .build()
        .expect("address")
}

/// A forwarded resource read carries the policy its proxy selects the answer by.
#[test]
fn a_forwarded_resource_read_carries_the_output_policy() -> TestResult {
    let root = tempfile::tempdir()?;
    for output in [OutputPolicy::Text, OutputPolicy::All] {
        let proxy = RiftProxy::new(
            root.path(),
            rift_protocol::lock::ProductIdentity {
                version: "0.0.125".into(),
            },
            output,
        );
        let request = proxy.resource_request(ReadResourceRequestParams::new("rift://map"));
        assert_eq!(request.extensions().get::<OutputPolicy>(), Some(&output));
    }
    Ok(())
}

#[test]
fn selectors_choose_only_registered_roots_and_must_agree() -> TestResult {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let proxy = proxy(first.path(), second.path());
    let root = second.path().canonicalize()?;
    let root = root.to_str().ok_or("root text")?;
    assert!(std::ptr::eq(
        proxy.source_backend(&address(&[]))?,
        &raw const proxy
    ));
    assert!(std::ptr::eq(
        proxy.source_backend(&address(&[("project", "local"), ("worktree", "local")]))?,
        &raw const proxy
    ));
    let selected = proxy.source_backend(&address(&[("project", "sample")]))?;
    assert_eq!(selected.source_root(), Some(root));
    assert!(std::ptr::eq(
        selected,
        proxy.source_backend(&address(&[("project", "sample"), ("worktree", "local")]))?
    ));
    assert!(std::ptr::eq(
        selected,
        proxy.source_backend(&address(&[("worktree", root)]))?
    ));
    assert!(
        proxy
            .source_backend(&address(&[("project", "missing")]))
            .is_err()
    );
    assert!(
        proxy
            .source_backend(&address(&[("project", "local"), ("worktree", root)]))
            .is_err()
    );
    let request = rmcp::model::CallToolRequestParams::new("symbols");
    for selectors in [
        vec![("worktree", root)],
        vec![("project", "sample"), ("worktree", root)],
    ] {
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(serde_json::json!({
                "symbol":"rift://symbol/rust/app#load", "source":address(&selectors)
            }))?;
        assert!(std::ptr::eq(
            selected,
            proxy.source_selected_backend(&request, params.source.as_ref())?
        ));
    }
    assert!(
        proxy
            .source_backend(&address(&[("profile", "missing")]))
            .is_err()
    );
    assert!(
        proxy
            .source_backend(&address(&[("worktree", "/unserved")]))
            .is_err()
    );
    assert!(
        proxy
            .source_backend(&address(&[
                ("project", "sample"),
                ("worktree", "/unserved")
            ]))
            .is_err()
    );
    Ok(())
}

#[test]
fn project_and_profile_selectors_keep_distinct_accepted_roots() -> TestResult {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    for root in [first.path(), second.path()] {
        std::fs::create_dir(root.join("docs"))?;
        std::fs::write(root.join("rift.toml"), "[profiles.docs]\nroot = 'docs'\n")?;
    }
    let proxy = proxy(first.path(), second.path());
    let primary = proxy.source_backend(&address(&[("profile", "docs")]))?;
    let project = proxy.source_backend(&address(&[("project", "sample"), ("profile", "docs")]))?;
    assert_ne!(primary.source_root(), project.source_root());
    assert_eq!(
        primary.source_root(),
        first.path().join("docs").canonicalize()?.to_str()
    );
    assert_eq!(
        project.source_root(),
        second.path().join("docs").canonicalize()?.to_str()
    );
    let requested = address(&[("project", "sample"), ("profile", "docs")]);
    let forwarded = super::source_address(&requested, None)?;
    assert_eq!(forwarded.selector("project"), None);
    assert_eq!(forwarded.selector("profile"), None);
    let qualified = super::source_address(&forwarded, Some(&requested))?;
    assert_eq!(qualified, requested);
    Ok(())
}

#[tokio::test]
async fn project_resource_reads_keep_resolved_selection_and_blob_through_rmcp() -> TestResult {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    std::fs::write(first.path().join("file"), "primary")?;
    std::fs::write(second.path().join("file"), b"\xff\0")?;
    let proxy = proxy(first.path(), second.path());
    let upstream =
        crate::RiftMcp::build_settled(second.path(), rift_index::WorkspaceIndexLimits::default())
            .await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), upstream.serve(b));
    let mut slot = proxy.backends["sample"].upstream.lock().await;
    slot.connected = Some(Upstream {
        running: client?,
        generation: 0,
    });
    slot.generation_next = 1;
    drop(slot);
    let server = server?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, served_proxy) = tokio::join!(().serve(a), proxy.serve(b));
    let client = client?;
    let served_proxy = served_proxy?;
    let selected_root = second.path().canonicalize()?;
    let selected = address(&[
        ("project", "sample"),
        ("worktree", selected_root.to_str().ok_or("root text")?),
    ]);
    let response = client
        .read_resource(ReadResourceRequestParams::new(selected.to_string()))
        .await?;
    let [ResourceContents::BlobResourceContents { uri, blob, .. }] = response.contents.as_slice()
    else {
        return Err("blob source answer".into());
    };
    assert_eq!(data_encoding::BASE64.decode(blob.as_bytes())?, b"\xff\0");
    let resolved = SourceAddress::parse(uri)?;
    assert_eq!(resolved.selector("project"), Some("sample"));
    assert_eq!(
        resolved.selector("worktree"),
        second.path().canonicalize()?.to_str()
    );
    assert_eq!(
        client
            .read_resource(ReadResourceRequestParams::new(uri.clone()))
            .await?
            .contents,
        response.contents
    );
    let local = address(&[("project", "sample"), ("worktree", "local")]);
    let response = client
        .read_resource(ReadResourceRequestParams::new(local.to_string()))
        .await?;
    let [ResourceContents::BlobResourceContents { uri, blob, .. }] = response.contents.as_slice()
    else {
        return Err("blob source answer".into());
    };
    assert_eq!(data_encoding::BASE64.decode(blob.as_bytes())?, b"\xff\0");
    assert_eq!(SourceAddress::parse(uri)?, local);
    client.cancel().await?;
    served_proxy.cancel().await?;
    server.cancel().await?;
    Ok(())
}

/// The canonical root of a repository in `directory`, whose main worktree and linked worktree
/// `agent-a` both hold `lib.rs`.
fn two_checkouts(
    directory: &tempfile::TempDir,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    let root = directory.path().canonicalize()?;
    rift_history::fixture::init(&root);
    std::fs::write(root.join("lib.rs"), "pub fn amber() {}\n")?;
    rift_history::fixture::commit_all(&root, "add library");
    let arguments = [
        "worktree",
        "add",
        "-q",
        "--detach",
        ".claude/worktrees/agent-a",
    ];
    rift_history::fixture::git(&root, &arguments);
    Ok(root)
}

/// The call of `tool` under `context` for the source address with `selectors`.
fn addressed_call(
    tool: &'static str,
    context: &str,
    selectors: &str,
) -> rmcp::model::CallToolRequestParams {
    let address = format!("rift://source?namespace=local&{selectors}&path=lib.rs");
    let symbol = "rift://symbol/rust/app#amber";
    let arguments = match tool {
        "sources" => serde_json::json!({"context": context, "source": address}),
        "flows" => serde_json::json!({"context": context, "from": address, "to": symbol}),
        _ => serde_json::json!({"context": context, "symbol": symbol, "source": address}),
    };
    rmcp::model::CallToolRequestParams::new(tool)
        .with_arguments(arguments.as_object().cloned().unwrap_or_default())
}

/// The refusal of a call, by its identity, before any project is asked.
async fn refusal(
    proxy: &RiftProxy,
    mut call: rmcp::model::CallToolRequestParams,
) -> Result<rift_error::ErrorSlug, Box<dyn std::error::Error>> {
    let route = proxy
        .call_route(&mut call, &serde_json::Map::new())
        .await?
        .ok_or("the context names a route")?;
    let answered = super::super::CALL_ROUTE
        .scope(route, Box::pin(proxy.routed_read(&call)))
        .await;
    Ok(answered.err().ok_or("the read is refused")?.slug())
}

/// The checkout an address names is the one its read opens, whichever project the address and
/// the context name; each tool refuses any other.
#[tokio::test]
async fn an_address_of_another_checkout_than_its_read_opens_is_refused() -> TestResult {
    use rift_error::errors::server::{context_address_worktree, context_worktree_unknown};

    let (served, sample) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let (served, sample) = (&two_checkouts(&served)?, &two_checkouts(&sample)?);
    let several = proxy(served, sample);
    for (context, selectors) in [
        ("worktree=.", "worktree=agent-a"),
        // The staged files differ between checkouts, also under a commit.
        ("revision=main", "worktree=agent-a&cached=true"),
        // The other project is read in its registered folder.
        ("worktree=.", "project=sample&worktree=agent-a"),
        ("worktree=agent-a", "project=sample&worktree=agent-a"),
    ] {
        for tool in ["edges", "flows", "sources", "symbols"] {
            let refused = refusal(&several, addressed_call(tool, context, selectors)).await?;
            assert_eq!(
                refused,
                context_address_worktree::SLUG,
                "{tool} {context} {selectors}"
            );
        }
    }
    // An address without a project is read in the project of the context, which has other
    // worktrees than the served project, or none.
    let folder = tempfile::tempdir()?;
    let single = proxy(served, &folder.path().canonicalize()?);
    for (proxy, context, expected) in [
        (
            &several,
            "project=sample&worktree=.",
            context_address_worktree::SLUG,
        ),
        (&single, "project=sample", context_worktree_unknown::SLUG),
    ] {
        for tool in ["edges", "sources", "symbols"] {
            let call = addressed_call(tool, context, "worktree=agent-a");
            assert_eq!(refusal(proxy, call).await?, expected, "{tool} {context}");
        }
    }
    let call = addressed_call("sources", "worktree=.", "project=sample&worktree=agent-a");
    refusal(&single, call).await?;
    Ok(())
}

/// An address is accepted under the context of its own answer, and for its own checkout in
/// another project.
#[tokio::test]
async fn an_address_is_read_in_the_checkout_it_names() -> TestResult {
    let (served, sample) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let (served, sample) = (&two_checkouts(&served)?, &two_checkouts(&sample)?);
    let proxy = proxy(served, sample);
    for (context, selectors) in [
        ("worktree=agent-a", "worktree=agent-a"),
        ("revision=main", "worktree=agent-a"),
        ("revision=main", "worktree=.&cached=true"),
        ("worktree=agent-a", "project=sample&worktree=."),
        ("project=sample&worktree=agent-a", "worktree=agent-a"),
        (
            "project=sample&worktree=agent-a",
            "project=sample&worktree=agent-a",
        ),
    ] {
        let mut call = addressed_call("symbols", context, selectors);
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(call.arguments.clone().unwrap_or_default().into())?;
        let owner = super::super::candidates::candidate_route(params.context.as_ref())?;
        let route = proxy
            .call_route(&mut call, &serde_json::Map::new())
            .await?
            .ok_or("the context names a route")?;
        super::super::CALL_ROUTE
            .scope(route, async {
                proxy
                    .candidate_backend(&call, &owner, params.source.as_ref())
                    .map(|_| ())
            })
            .await
            .map_err(|error| format!("{context} {selectors}: {error}"))?;
    }
    Ok(())
}
