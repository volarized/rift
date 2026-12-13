use std::path::Path;

use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rmcp::ServiceExt as _;
use rmcp::model::{ReadResourceRequestParams, ResourceContents};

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
            schema_digest: "a".repeat(64),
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
                "fqdn":"rift://symbol/rust/app#load", "source":address(&selectors)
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
