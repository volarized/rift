use crate::workspace_client::{TestResult, served_workspace};
use rift_mcp::skill::{SKILL_DESCRIPTION, SKILL_NAME, SkillForm, generate};
use rmcp::ServiceExt as _;
use rmcp::model::{ErrorCode, GetSkillRequestParams, ReadResourceRequestParams, SkillResources};
use serde_json::json;
use sha2::{Digest as _, Sha256};

#[tokio::test]
async fn skills_extension_serves_generated_files_and_refuses_unknown_skills() -> TestResult {
    let (directory, client, server_task) = served_workspace(&[], None).await?;
    let info = client.peer_info().ok_or("server initialized")?;
    let capabilities = serde_json::to_value(&info.capabilities)?;
    assert_eq!(
        capabilities["extensions"]["io.modelcontextprotocol/skills"],
        json!({})
    );
    assert!(capabilities["resources"].is_object());

    client.cancel().await?;
    server_task.await?;
    let (client, server_task) = Box::pin(modern_client(directory.path())).await?;

    let listed = client
        .list_skills(Some(rmcp::model::PaginatedRequestParams::default()))
        .await?;
    assert_eq!(client.list_skills(None).await?.skills, listed.skills);
    assert_eq!(serde_json::to_value(&listed)?["resultType"], "complete");
    assert!(listed.next_cursor.is_none());
    let [skill] = listed.skills.as_slice() else {
        return Err("one rift skill".into());
    };
    assert_eq!(skill.uri, "skill://rift/SKILL.md");
    assert_eq!(
        serde_json::to_value(&skill.frontmatter)?,
        json!({"name": SKILL_NAME, "description": SKILL_DESCRIPTION})
    );
    let got = client
        .get_skill(GetSkillRequestParams::new(&skill.uri))
        .await?;
    assert_eq!(got.skill, *skill);
    assert_eq!(serde_json::to_value(&got)?["resultType"], "complete");

    let generated = generate(&rift_mcp::schema::tool_listing(), SkillForm::Installed)?;
    assert!(generated.skill_md.starts_with(&format!(
        "---\nname: {}\ndescription: {}\n---\n",
        skill.frontmatter.name,
        json!(skill.frontmatter.description),
    )));
    let SkillResources::Files(files) = &skill.resources else {
        return Err("static skill files".into());
    };
    assert_eq!(files.len(), 2);
    for (file, (uri, expected)) in files.iter().zip([
        ("skill://rift/SKILL.md", generated.skill_md),
        ("skill://rift/references/tools.md", generated.tools_md),
    ]) {
        assert_eq!(file.uri, uri);
        verify_file(&client, file, &expected).await?;
    }
    for uri in [
        "skill://missing/SKILL.md",
        "skill://rift/references/tools.md",
        "skill://rift/../SKILL.md",
    ] {
        let refused = client
            .get_skill(GetSkillRequestParams::new(uri))
            .await
            .expect_err("unknown skill");
        let rmcp::ServiceError::McpError(error) = refused else {
            return Err(format!("expected MCP error: {refused:?}").into());
        };
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    }
    for uri in [
        "skill://rift/../SKILL.md",
        "skill://rift/SKILL.md?raw=1",
        "skill://rift/other.md",
    ] {
        let error = client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await
            .expect_err("unknown resource");
        let rmcp::ServiceError::McpError(error) = error else {
            return Err("expected MCP error".into());
        };
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    }
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

async fn verify_file(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    file: &rmcp::model::SkillResource,
    expected: &str,
) -> TestResult {
    assert_eq!(file.size, expected.len() as u64);
    assert_eq!(
        file.digest,
        format!(
            "sha256:{}",
            data_encoding::HEXLOWER.encode(&Sha256::digest(expected.as_bytes()))
        )
    );
    let answer = client
        .read_resource(ReadResourceRequestParams::new(&file.uri))
        .await?;
    assert_eq!(serde_json::to_value(&answer)?["resultType"], "complete");
    assert_eq!(answer.contents.len(), 1);
    let rmcp::model::ResourceContents::TextResourceContents {
        text, mime_type, ..
    } = &answer.contents[0]
    else {
        return Err("markdown text".into());
    };
    assert_eq!(text, expected);
    assert_eq!(mime_type.as_deref(), Some("text/markdown"));
    Ok(())
}

async fn modern_client(
    root: &std::path::Path,
) -> TestResult<(
    rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tokio::task::JoinHandle<()>,
)> {
    crate::global_api::configure_empty(root)?;
    let server =
        rift_mcp::RiftMcp::build(root, rift_index::WorkspaceIndexLimits::default()).await?;
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move {
        let held = server.clone();
        let service = server.serve(server_transport).await.expect("server starts");
        service.waiting().await.expect("server stops");
        held.engine_pool().await.shutdown().await;
    });
    let client = rmcp::serve_client_with_lifecycle(
        (),
        client_transport,
        rmcp::ClientLifecycleMode::Discover {
            preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        },
    )
    .await?;
    Ok((client, task))
}
