//! Incoming Python references through the embedded and external ty engines.

use crate::live_engine_gate;
use crate::workspace_client;

use serde_json::json;
use workspace_client::{
    TestResult, call_retrying_acceptance, served_relative_workspace, tool_request,
};

const SERVICE: &str = "def serve(port: int) -> int:\n    return port\n";
const CALLER: &str = "from service import serve\n\ndef caller() -> int:\n    return serve(8080)\n";
const PYPROJECT: &str = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['service','main']\n";
const CONFIGURATION: &str = "\
[languages.python.lsp]\nembedded = \"ty\"\n\
retry = { attempts = 2, delay = \"1ms\", delay_limit = \"1ms\" }\n";
const EXTERNAL_CONFIGURATION: &str = "\
[languages.python.lsp]\ncommand = [\"uvx\", \"ty@0.0.103\", \"server\"]\n";

#[tokio::test]
async fn incoming_references_resolve_cross_file_callers_without_writes() -> TestResult {
    incoming_references(CONFIGURATION, "engine").await
}

#[tokio::test]
async fn live_external_ty_resolves_the_same_cross_file_callers() -> TestResult {
    if !live_engine_gate::engine_live() {
        return Ok(());
    }
    incoming_references(EXTERNAL_CONFIGURATION, "lsp").await
}

async fn incoming_references(configuration: &str, provider: &str) -> TestResult {
    let (directory, client, server_task) = served_relative_workspace(
        &[
            ("service.py", SERVICE),
            ("main.py", CALLER),
            ("pyproject.toml", PYPROJECT),
        ],
        Some(configuration.to_owned()),
    )
    .await?;
    let seed = workspace_client::captured_owner(&client, "serve", "service.py").await?;
    let answer = call_retrying_acceptance(
        &client,
        tool_request(
            "search_retrieval",
            &json!({"target":"symbol", "traversal":{
                "seed":seed, "direction":"in", "kinds":["references"]
            }, "include": {"providers": true}}),
        ),
    )
    .await?;
    let results = answer["results"]
        .as_array()
        .ok_or("search must return results")?;
    assert_eq!(results.len(), 2, "{answer:#}");
    assert_eq!(results[0]["hit"]["symbol"]["name"], "main", "{answer:#}");
    let hit = &results[1];
    assert_eq!(hit["path"], json!("main.py"), "{answer:#}");
    assert_eq!(hit["hit"]["symbol"]["name"], json!("caller"), "{answer:#}");
    let path = hit["traversal_path"]
        .as_array()
        .ok_or("caller must carry its traversal path")?;
    assert_eq!(path.len(), 1, "{answer:#}");
    assert_eq!(path[0]["direction"], json!("in"), "{answer:#}");
    let edge = &path[0]["edge"];
    assert_eq!(edge["from"], hit["hit"]["symbol"]["fqdn"], "{answer:#}");
    assert_eq!(edge["to"], json!(seed), "{answer:#}");
    assert_eq!(edge["kinds"], json!(["references"]), "{answer:#}");
    assert_eq!(edge["providers"], json!([provider]), "{answer:#}");
    assert_eq!(edge["derivation"], json!("resolution"), "{answer:#}");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("service.py"))?,
        SERVICE
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("main.py"))?,
        CALLER
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn embedded_standard_library_edges_follow_the_selected_environment() -> TestResult {
    const HELLO: &str = "rift://symbol/python/app#hello";
    const DUMPS: &str = "rift://symbol/python/json#dumps";
    let marker = |root: &std::path::Path, version: &str| {
        std::fs::write(
            root.join(".venv/pyvenv.cfg"),
            format!(
                "home = {}\nimplementation = CPython\nversion_info = {version}\n",
                root.join("base/bin").display()
            ),
        )
    };
    let (directory, client, task) = workspace_client::served_prepared_workspace(
        &[
            (
                "app.py",
                "import json\n\ndef hello():\n    module = json\n    return module.dumps({})\n",
            ),
            (
                "pyproject.toml",
                "[project]\nname='app'\nversion='0.1.0'\n[tool.ty.environment]\npython='.venv'\n",
            ),
            ("base/bin/python3.12", ""),
        ],
        Some(format!(
            "[source]\nexclude=['.venv/**','base/**']\n{CONFIGURATION}"
        )),
        |root| {
            for path in [
                "base/lib/python3.12",
                "base/Lib",
                "base/bin/Lib",
                ".venv/lib/python3.12/site-packages",
                ".venv/Lib/site-packages",
            ] {
                std::fs::create_dir_all(root.join(path)).expect("Python environment");
            }
            marker(root, "3.12.3").expect("runtime marker");
        },
    )
    .await?;
    let edges = |symbol: &str, direction: &str| {
        tool_request("edges", &json!({"symbol":symbol, "direction":direction}))
    };
    let out = call_retrying_acceptance(&client, edges(HELLO, "out")).await?;
    assert!(
        out["symbols"][0]["edges"]["out"]["items"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["symbol"] == DUMPS && item["kind"] == "calls")),
        "{out}"
    );
    let incoming = call_retrying_acceptance(&client, edges(DUMPS, "in")).await?;
    let caller = &incoming["symbols"][0]["edges"]["in"]["items"][0];
    assert_eq!(caller["symbol"], HELLO, "{incoming}");
    assert_eq!(caller["path"], "app.py", "{incoming}");
    assert_eq!(caller["at"][0]["line"], 5, "{incoming}");
    let wrong =
        call_retrying_acceptance(&client, edges("rift://symbol/python/json#dumsp", "in")).await?;
    assert!(
        wrong["symbols"][0]["closest"]
            .as_array()
            .is_some_and(|names| !names.is_empty()),
        "{wrong}"
    );
    marker(directory.path(), "3.12.3")?;
    let unchanged = call_retrying_acceptance(&client, edges(DUMPS, "in")).await?;
    assert_eq!(
        unchanged["symbols"][0]["edges"]["in"]["items"][0]["symbol"], HELLO,
        "{unchanged}"
    );
    marker(directory.path(), "3.12.4")?;
    let changed = call_retrying_acceptance(&client, edges(DUMPS, "in")).await?;
    assert!(
        !changed["symbols"][0]["edges"]["in"]["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["symbol"] == HELLO)),
        "{changed}"
    );
    assert!(!changed.to_string().contains("3.12.3"), "{changed}");
    client.cancel().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn timed_out_python_request_releases_the_tree_for_the_next_child() -> TestResult {
    use rift_server::{EnginePool, LspProcessKey};
    use std::collections::BTreeMap;
    use std::time::Duration;
    use tokio::time::Instant;

    let directory = tempfile::tempdir()?;
    let file = directory.path().join("app.py");
    std::fs::write(&file, "answer: int = 'wrong'\n")?;
    std::fs::write(directory.path().join("slow-start"), "")?;
    std::fs::write(directory.path().join("stall-once"), "")?;
    let key = LspProcessKey::named("python");
    let config =
        serde_json::from_value(json!({"embedded":"ty","timeouts":{"start":"30s","request":"2s"}}))?;
    let pool = EnginePool::new(
        directory.path(),
        BTreeMap::from([(key.clone(), config)]),
        BTreeMap::from([("python".to_owned(), key.clone())]),
    );
    let slot = pool.engine_by_key(&key).expect("Python");
    for blocked in [true, false] {
        let path = rift_core::ProjectPath::new("app.py")?;
        let answer = slot
            .request(
                move |session| {
                    let path = path.clone();
                    Box::pin(async move {
                        let started = Instant::now();
                        let result = session.pull_diagnostics(&path).await;
                        if blocked {
                            assert!(session.is_ended());
                            assert!(
                                started.elapsed() < Duration::from_secs(4),
                                "reaping must not hold the slot"
                            );
                        }
                        result.map(|items| items.len())
                    })
                },
                Instant::now() + Duration::from_secs(40),
            )
            .await;
        if blocked {
            assert!(directory.path().join("prepared").exists());
            assert!(
                directory.path().join("entered").exists(),
                "the child reached the blocked diagnostic"
            );
            assert_eq!(
                answer.expect_err("the request expires").slug(),
                rift_error::errors::lsp::engine_timed_out::SLUG
            );
        } else {
            assert!(answer? > 0);
        }
    }
    #[cfg(unix)]
    assert_child_gone(directory.path())?;
    pool.shutdown().await;
    Ok(())
}

#[cfg(unix)]
fn assert_child_gone(root: &std::path::Path) -> TestResult {
    use std::process::{Command, Stdio};
    let pid = std::fs::read_to_string(root.join("child-pid"))?.parse::<u32>()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .status()?
        .success()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "Python child {pid} survived"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
#[ignore = "parent process of the blocked Python child"]
fn parent_of_blocked_python_child() -> TestResult {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    if std::env::var_os("RIFT_PARENT_PROBE").is_none() {
        return Ok(());
    }
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "internal_python_engine::serve",
            "--ignored",
            "--nocapture",
        ])
        .env("RIFT_INTERNAL_ENGINE_TEST", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let pipe = child.stdin.as_mut().expect("stdin");
    for (id, method) in [(1, "initialize"), (2, "textDocument/diagnostic")] {
        let message = json!({"jsonrpc":"2.0","method":method,"id":id,"params":{}}).to_string();
        write!(pipe, "Content-Length: {}\r\n\r\n{}", message.len(), message)?;
    }
    std::thread::sleep(std::time::Duration::from_secs(45));
    drop(child.stdin.take());
    child.wait()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn parent_death_ends_a_child_blocked_inside_a_request() -> TestResult {
    use std::process::{Command, Stdio};
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("stall-once"), "")?;
    let mut parent = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "embedded_python::parent_of_blocked_python_child",
            "--ignored",
            "--nocapture",
        ])
        .env("RIFT_PARENT_PROBE", "1")
        .current_dir(directory.path())
        .stdout(Stdio::null())
        .spawn()?;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < until
        && !std::fs::read_to_string(directory.path().join("child-pid"))
            .is_ok_and(|pid| pid.parse::<u32>().is_ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    parent.kill()?;
    parent.wait()?;
    assert_child_gone(directory.path())
}

#[tokio::test]
async fn live_memory_refusal_stops_a_blocked_python_child() -> TestResult {
    use rift_server::{EnginePool, LspProcessKey};
    use std::collections::BTreeMap;
    use std::time::Duration;
    use tokio::time::{Instant, timeout};

    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("app.py"), "x = 1\n")?;
    std::fs::write(directory.path().join("stall-once"), "")?;
    let key = LspProcessKey::named("python");
    let config = serde_json::from_value(
        json!({"embedded":"ty","timeouts":{"start":"30s","request":"30s"}}),
    )?;
    let pool = EnginePool::new(
        directory.path(),
        BTreeMap::from([(key.clone(), config)]),
        BTreeMap::from([("python".to_owned(), key.clone())]),
    );
    let marker = directory.path().join("child-pid");
    pool.set_python_budget(move |bytes| {
        assert!(bytes > 0);
        if marker.exists() {
            return rift_error::errors::core::server_memory_limit().fail();
        }
        let marker = marker.clone();
        Ok(Box::new(move || !marker.exists()))
    });
    let path = rift_core::ProjectPath::new("app.py")?;
    let request = pool.engine_by_key(&key).expect("Python").request(
        move |session| {
            let path = path.clone();
            Box::pin(async move { session.pull_diagnostics(&path).await })
        },
        Instant::now() + Duration::from_secs(40),
    );
    assert!(timeout(Duration::from_secs(15), request).await?.is_err());
    assert!(directory.path().join("child-pid").exists());
    #[cfg(unix)]
    assert_child_gone(directory.path())?;
    pool.shutdown().await;
    Ok(())
}
