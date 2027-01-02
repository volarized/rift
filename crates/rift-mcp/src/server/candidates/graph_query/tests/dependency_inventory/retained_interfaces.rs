use super::*;

fn interface_workspace(root: &Path) -> TestResult {
    let package = root.join("node_modules/greeting");
    std::fs::create_dir_all(&package)?;
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"app","version":"1.0.0","dependencies":{"greeting":"1.0.0"}}"#,
    )?;
    std::fs::write(
        root.join(".npmrc"),
        "registry=https://registry.npmjs.org/\n",
    )?;
    std::fs::write(
        root.join("package-lock.json"),
        r#"{"name":"app","lockfileVersion":3,"packages":{"":{"name":"app","version":"1.0.0","dependencies":{"greeting":"1.0.0"}},"node_modules/greeting":{"name":"greeting","version":"1.0.0"}}}"#,
    )?;
    std::fs::write(
        package.join("package.json"),
        r#"{"name":"greeting","version":"1.0.0","types":"first.d.ts"}"#,
    )?;
    for (name, field) in [("first", "one"), ("second", "two")] {
        std::fs::write(
            package.join(format!("{name}.d.ts")),
            format!(
                "declare module 'greeting' {{\n    export interface Shared {{ {field}: string }}\n    export interface Twice {{ {field}: string }}\n    export interface Twice {{ other: string }}\n}}\n"
            ),
        )?;
        std::fs::write(
            root.join(format!("{name}.ts")),
            "import type { Shared, Twice } from 'greeting';\nexport function keep(value: Shared): Shared { return value; }\nexport function hold(value: Twice): Twice { return value; }\n",
        )?;
    }
    let script = root.join("engine.py");
    std::fs::write(&script, include_str!("../definition_fixture.py"))?;
    let mut command = vec![
        "python3".to_owned(),
        script.to_string_lossy().into_owned(),
        "file:///unused".to_owned(),
        "file:///unused".to_owned(),
    ];
    for name in ["first", "second"] {
        command.push(
            reqwest::Url::from_file_path(package.join(format!("{name}.d.ts")))
                .map_err(|()| "source URI")?
                .to_string(),
        );
    }
    crate::server::hermetic_workspace(
        root,
        &format!(
            "[source]\nexclude=['engine.py','node_modules/**']\n[languages.typescript]\nstdlib=false\n[languages.typescript.lsp]\ncommand={}\n[global]\nenabled=false\n",
            serde_json::to_string(&command)?
        ),
    )?;
    Ok(())
}

#[tokio::test]
async fn an_interface_in_two_installed_files_keeps_both_declarations() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    interface_workspace(&root)?;
    let callers = [
        "rift://symbol/typescript/first#keep",
        "rift://symbol/typescript/second#keep",
    ];
    each_declaration_answers(&root, "rift://symbol/typescript/greeting#Shared", callers).await
}

#[tokio::test]
async fn an_interface_twice_in_one_installed_file_keeps_both_declarations() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    interface_workspace(&root)?;
    let callers = [
        "rift://symbol/typescript/first#hold",
        "rift://symbol/typescript/second#hold",
    ];
    each_declaration_answers(&root, "rift://symbol/typescript/greeting#Twice", callers).await
}

/// Each caller names its own declaration of `target`, and the source an answer printed for it
/// selects that declaration alone.
async fn each_declaration_answers(root: &Path, target: &str, callers: [&str; 2]) -> TestResult {
    let server = RiftMcp::build_settled(root, rift_index::WorkspaceIndexLimits::default()).await?;
    let printed = server
        .read_edges(serde_json::from_value(
            json!({"fqdn":callers,"direction":"out"}),
        )?)
        .await?
        .0;
    let mut sources = Vec::new();
    for caller in callers {
        let source = printed
            .symbols
            .iter()
            .filter(|symbol| symbol.fqdn.as_str() == caller)
            .flat_map(|symbol| &symbol.candidates)
            .flat_map(|candidate| &candidate.edges)
            .filter(|edge| edge.to.as_str() == target)
            .flat_map(|edge| &edge.entries)
            .find_map(|entry| entry.target_source.clone())
            .ok_or("target source")?;
        sources.push(source);
    }
    assert_ne!(sources[0], sources[1]);
    for (number, source) in sources.iter().enumerate() {
        let selected = server
            .read_symbols(serde_json::from_value(
                json!({"fqdn":target,"source":source}),
            )?)
            .await?
            .0;
        assert_eq!(selected.symbols[0].pagination.total, 1, "{selected:#?}");
        let incoming = server
            .read_edges(serde_json::from_value(
                json!({"fqdn":target,"source":source,"direction":"in"}),
            )?)
            .await?
            .0;
        let text = serde_json::to_string(&incoming)?;
        assert!(text.contains(callers[number]), "{incoming:#?}");
        assert!(!text.contains(callers[1 - number]), "{incoming:#?}");
        let params = serde_json::from_value(json!({"source":source}))?;
        let text = server.read_sources(&params, (None, false), root).await?;
        assert!(serde_json::to_string(&text)?.contains("interface "));
    }
    server.engine_pool().await.shutdown().await;
    Ok(())
}
