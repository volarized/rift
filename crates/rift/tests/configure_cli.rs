//! Real-binary contract of `rift configure skill` and `rift configure mcp`: the
//! default locations, each agent's locations, `--path`, the create-or-update of
//! the `rift` entry that keeps every other key, and refusals that write nothing.

use crate::test_case;

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Output;

use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn rift(root: &Path, arguments: &[&str]) -> TestResult<Output> {
    let mut command = std::process::Command::new(
        std::env::var_os("CARGO_BIN_EXE_rift")
            .ok_or("test runner must provide CARGO_BIN_EXE_rift")?,
    );
    test_case::with_test_case_name(&mut command);
    Ok(command.args(arguments).current_dir(root).output()?)
}

fn require_success(output: &Output, what: &str) -> TestResult {
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{what} must succeed: status {:?}, stdout {:?}, stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
    .into())
}

fn read_json(path: &Path) -> TestResult<Value> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

fn generated() -> TestResult<rift_mcp::skill::GeneratedSkill> {
    Ok(rift_mcp::skill::generate(
        &rift_mcp::schema::tool_listing(),
        rift_mcp::skill::SkillForm::Installed,
    )?)
}

fn assert_skill(root: &Path) -> TestResult {
    let generated = generated()?;
    assert_eq!(
        fs::read_to_string(root.join("SKILL.md"))?,
        generated.skill_md,
        "{} must carry the generated SKILL.md",
        root.display()
    );
    assert_eq!(
        fs::read_to_string(root.join("references").join("tools.md"))?,
        generated.tools_md
    );
    Ok(())
}

fn mcp_json_entry() -> Value {
    json!({"type": "stdio", "command": "rift", "args": ["mcp"]})
}

fn rift_hook_group() -> Value {
    json!({"matcher": "mcp__rift__.*", "hooks": [{"type": "command", "command": "rift mcp hook"}]})
}

#[test]
fn configure_skill_defaults_to_agents_skills_and_touches_nothing_else() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let output = rift(root, &["configure", "skill"])?;
    require_success(&output, "configure skill")?;
    assert!(String::from_utf8(output.stdout)?.contains("wrote the rift skill to"));
    assert_skill(&root.join(".agents/skills/rift"))?;
    let entries: Vec<_> = fs::read_dir(root)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        entries,
        [".agents"],
        "configure skill writes no MCP configuration"
    );
    Ok(())
}

#[test]
fn configure_skill_writes_each_agents_folder_once() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let output = rift(
        root,
        &[
            "--json",
            "configure",
            "skill",
            "--agent",
            "claude,codex,zed,copilot,omnigent,opencode",
        ],
    )?;
    require_success(&output, "configure skill --agent")?;
    for folder in [
        ".claude/skills/rift",
        ".agents/skills/rift",
        ".github/skills/rift",
        ".opencode/skills/rift",
    ] {
        assert_skill(&root.join(folder))?;
    }
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        document["roots"],
        json!([
            ".claude/skills/rift",
            ".agents/skills/rift",
            ".github/skills/rift",
            ".opencode/skills/rift"
        ]),
        "codex, zed and omnigent share .agents/skills: {document}"
    );
    Ok(())
}

#[test]
fn configure_skill_path_writes_and_remove_deletes_only_the_rift_folder() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let neighbor = root.join("skills").join("other");
    fs::create_dir_all(&neighbor)?;
    fs::write(neighbor.join("SKILL.md"), "other skill")?;
    require_success(
        &rift(root, &["configure", "skill", "--path", "skills"])?,
        "configure skill --path",
    )?;
    assert_skill(&root.join("skills/rift"))?;
    require_success(
        &rift(
            root,
            &["configure", "skill", "--path", "skills", "--remove"],
        )?,
        "configure skill --remove",
    )?;
    assert!(!root.join("skills/rift").exists());
    assert_eq!(
        fs::read_to_string(neighbor.join("SKILL.md"))?,
        "other skill"
    );
    Ok(())
}

#[test]
fn configure_refuses_agent_with_path() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    for arguments in [
        &[
            "configure",
            "skill",
            "--agent",
            "claude",
            "--path",
            "skills",
        ][..],
        &["configure", "mcp", "--agent", "claude", "--path", "a.json"][..],
    ] {
        let output = rift(root, arguments)?;
        assert!(!output.status.success(), "{arguments:?} must be refused");
    }
    assert_eq!(fs::read_dir(root)?.count(), 0, "a refusal writes nothing");
    Ok(())
}

#[test]
fn configure_mcp_defaults_to_mcp_json_and_is_idempotent() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let output = rift(root, &["configure", "mcp"])?;
    require_success(&output, "configure mcp")?;
    assert!(String::from_utf8(output.stdout)?.contains("wrote the rift MCP server entry to"));
    let path = root.join(".mcp.json");
    assert_eq!(
        read_json(&path)?,
        json!({"mcpServers": {"rift": mcp_json_entry()}})
    );
    let first = fs::read(&path)?;
    let rerun = rift(root, &["configure", "mcp"])?;
    require_success(&rerun, "repeated configure mcp")?;
    assert!(String::from_utf8(rerun.stdout)?.contains("is current in"));
    assert_eq!(
        fs::read(&path)?,
        first,
        "a current entry leaves the file byte-identical"
    );
    Ok(())
}

#[test]
fn configure_mcp_updates_a_stale_entry_and_keeps_other_keys_in_order() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let path = root.join(".mcp.json");
    fs::write(
        &path,
        r#"{"zeta": true, "mcpServers": {"docs": {"command": "docs"}, "rift": {"command": "old", "args": []}}, "alpha": 1}"#,
    )?;
    require_success(&rift(root, &["configure", "mcp"])?, "configure mcp")?;
    let text = fs::read_to_string(&path)?;
    let document: serde_json::Map<String, Value> = serde_json::from_str(&text)?;
    assert_eq!(
        document.keys().collect::<Vec<_>>(),
        ["zeta", "mcpServers", "alpha"]
    );
    assert_eq!(
        document["mcpServers"],
        json!({"docs": {"command": "docs"}, "rift": mcp_json_entry()})
    );
    require_success(
        &rift(root, &["configure", "mcp", "--remove"])?,
        "configure mcp --remove",
    )?;
    assert_eq!(
        read_json(&path)?,
        json!({"zeta": true, "mcpServers": {"docs": {"command": "docs"}}, "alpha": 1})
    );
    Ok(())
}

#[test]
fn configure_mcp_writes_each_agents_configuration() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("config.yaml"), "name: agent\n")?;
    fs::create_dir_all(root.join(".codex"))?;
    fs::write(
        root.join(".codex/config.toml"),
        "# keep\nmodel = \"o3\"\n\n[mcp_servers.docs]\ncommand = \"docs\"\n",
    )?;
    fs::write(
        root.join("opencode.json"),
        "{\"$schema\": \"https://opencode.ai/config.json\", \"mcp\": {\"servers\": {\"rift\": {\"type\": \"remote\"}}}}",
    )?;
    let output = rift(
        root,
        &[
            "--json",
            "configure",
            "mcp",
            "--agent",
            "claude,codex,zed,copilot,omnigent,opencode",
        ],
    )?;
    require_success(&output, "configure mcp --agent")?;
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        document["files"],
        json!([
            {"path": ".mcp.json", "entry": "server", "action": "created"},
            {"path": ".claude/settings.json", "entry": "hook", "action": "created"},
            {"path": ".codex/config.toml", "entry": "server", "action": "created"},
            {"path": ".zed/settings.json", "entry": "server", "action": "created"},
            {"path": "tools/mcp/rift.yaml", "entry": "server", "action": "created"},
            {"path": "opencode.json", "entry": "server", "action": "updated"},
        ]),
        "claude and copilot share .mcp.json: {document}"
    );
    assert_eq!(
        read_json(&root.join(".claude/settings.json"))?,
        json!({"hooks": {"PreToolUse": [rift_hook_group()]}})
    );
    assert_eq!(
        fs::read_to_string(root.join("tools/mcp/rift.yaml"))?,
        "name: rift\ntransport: stdio\ncommand: rift\nargs:\n  - mcp\n"
    );
    assert_eq!(
        read_json(&root.join(".mcp.json"))?,
        json!({"mcpServers": {"rift": mcp_json_entry()}})
    );
    assert_eq!(
        read_json(&root.join(".zed/settings.json"))?,
        json!({"context_servers": {"rift": {"command": "rift", "args": ["mcp"], "env": {}}}})
    );
    assert_eq!(
        read_json(&root.join("opencode.json"))?,
        json!({"$schema": "https://opencode.ai/config.json", "mcp": {"servers": {"rift": {"type": "local", "command": ["rift", "mcp"]}}}})
    );
    let codex = fs::read_to_string(root.join(".codex/config.toml"))?;
    assert!(
        codex.starts_with("# keep\nmodel = \"o3\"\n\n[mcp_servers.docs]\ncommand = \"docs\"\n"),
        "{codex}"
    );
    assert!(
        codex.ends_with("[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n"),
        "{codex}"
    );
    Ok(())
}

#[test]
fn configure_mcp_claude_writes_the_hook_once_and_remove_deletes_only_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join(".claude"))?;
    let lint = json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "lint"}]});
    let audit = json!({"type": "command", "command": "audit"});
    let settings = json!({
        "permissions": {"allow": ["Bash(just:*)"]},
        "hooks": {
            "PreToolUse": [lint, {"matcher": "mcp__rift__.*", "hooks": [audit]}],
            "Stop": [{"hooks": [{"type": "command", "command": "notify"}]}],
        },
    });
    let path = root.join(".claude/settings.json");
    fs::write(&path, format!("{settings:#}\n"))?;

    let output = rift(root, &["configure", "mcp", "--agent", "claude"])?;
    require_success(&output, "configure mcp --agent claude")?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("wrote the rift hook to"), "{stdout}");
    let mut written = settings.clone();
    written["hooks"]["PreToolUse"] = json!([
        lint,
        {"matcher": "mcp__rift__.*", "hooks": [audit]},
        rift_hook_group(),
    ]);
    assert_eq!(read_json(&path)?, written);
    assert_eq!(
        read_json(&root.join(".mcp.json"))?,
        json!({"mcpServers": {"rift": mcp_json_entry()}})
    );

    let first = fs::read(&path)?;
    let rerun = rift(root, &["--json", "configure", "mcp", "--agent", "claude"])?;
    require_success(&rerun, "a second configure mcp --agent claude")?;
    let document: Value = serde_json::from_slice(&rerun.stdout)?;
    assert_eq!(
        document["files"],
        json!([
            {"path": ".mcp.json", "entry": "server", "action": "unchanged"},
            {"path": ".claude/settings.json", "entry": "hook", "action": "unchanged"},
        ])
    );
    assert_eq!(fs::read(&path)?, first, "a second run changes nothing");

    let removed = rift(
        root,
        &[
            "--json",
            "configure",
            "mcp",
            "--agent",
            "claude",
            "--remove",
        ],
    )?;
    require_success(&removed, "configure mcp --agent claude --remove")?;
    let document: Value = serde_json::from_slice(&removed.stdout)?;
    assert_eq!(
        document["files"],
        json!([
            {"path": ".mcp.json", "entry": "server", "action": "removed"},
            {"path": ".claude/settings.json", "entry": "hook", "action": "removed"},
        ])
    );
    assert_eq!(read_json(&path)?, settings, "only the Rift hook goes");
    Ok(())
}

#[test]
fn configure_mcp_claude_replaces_a_stale_rift_hook() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join(".claude"))?;
    let stale = json!({"hooks": {"PreToolUse": [{"matcher": "mcp__rift", "hooks": [
        {"type": "command", "command": "rift mcp hook", "timeout": 5},
    ]}]}});
    let path = root.join(".claude/settings.json");
    fs::write(&path, stale.to_string())?;
    let output = rift(root, &["--json", "configure", "mcp", "--agent", "claude"])?;
    require_success(&output, "configure mcp --agent claude")?;
    let document: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(document["files"][1]["action"], "updated");
    assert_eq!(
        read_json(&path)?,
        json!({"hooks": {"PreToolUse": [rift_hook_group()]}})
    );
    let removed = rift(root, &["configure", "mcp", "--agent", "claude", "--remove"])?;
    require_success(&removed, "configure mcp --agent claude --remove")?;
    assert_eq!(read_json(&path)?, json!({}));
    Ok(())
}

#[test]
fn configure_opencode_writes_and_removes_only_its_entries() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(
        root.join("opencode.json"),
        "{\n  // keep the model\n  \"model\": \"m\",\n  \"mcp\": {\"servers\": {\"docs\": {\"type\": \"local\", \"command\": [\"docs\"]}}},\n}\n",
    )?;
    for command in ["skill", "mcp"] {
        require_success(
            &rift(root, &["configure", command, "--agent", "opencode"])?,
            "configure --agent opencode",
        )?;
    }
    assert_skill(&root.join(".opencode/skills/rift"))?;
    let docs = json!({"type": "local", "command": ["docs"]});
    assert_eq!(
        read_json(&root.join("opencode.json"))?,
        json!({"model": "m", "mcp": {"servers": {"docs": docs, "rift": {"type": "local", "command": ["rift", "mcp"]}}}})
    );
    for command in ["skill", "mcp"] {
        require_success(
            &rift(
                root,
                &["configure", command, "--agent", "opencode", "--remove"],
            )?,
            "configure --agent opencode --remove",
        )?;
    }
    assert!(!root.join(".opencode/skills/rift").exists());
    assert_eq!(
        read_json(&root.join("opencode.json"))?,
        json!({"model": "m", "mcp": {"servers": {"docs": docs}}})
    );
    Ok(())
}

#[test]
fn configure_mcp_remove_deletes_only_omnigents_rift_server_file() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("config.yaml"), "name: agent\n")?;
    let servers = root.join("tools/mcp");
    fs::create_dir_all(&servers)?;
    fs::write(servers.join("docs.yaml"), "name: docs\n")?;
    fs::write(servers.join("rift.yaml"), "name: rift\ntransport: http\n")?;
    let updated = rift(root, &["--json", "configure", "mcp", "--agent", "omnigent"])?;
    require_success(&updated, "configure mcp --agent omnigent")?;
    let document: Value = serde_json::from_slice(&updated.stdout)?;
    assert_eq!(
        document["files"],
        json!([{"path": "tools/mcp/rift.yaml", "entry": "server", "action": "updated"}])
    );
    let removed = rift(
        root,
        &[
            "--json",
            "configure",
            "mcp",
            "--agent",
            "omnigent",
            "--remove",
        ],
    )?;
    require_success(&removed, "configure mcp --agent omnigent --remove")?;
    let document: Value = serde_json::from_slice(&removed.stdout)?;
    assert_eq!(
        document["files"],
        json!([{"path": "tools/mcp/rift.yaml", "entry": "server", "action": "removed"}])
    );
    assert!(!servers.join("rift.yaml").exists());
    assert_eq!(
        fs::read_to_string(servers.join("docs.yaml"))?,
        "name: docs\n"
    );
    let absent = rift(
        root,
        &[
            "--json",
            "configure",
            "mcp",
            "--agent",
            "omnigent",
            "--remove",
        ],
    )?;
    require_success(&absent, "a second --remove")?;
    let document: Value = serde_json::from_slice(&absent.stdout)?;
    assert_eq!(
        document["files"],
        json!([{"path": "tools/mcp/rift.yaml", "entry": "server", "action": "absent"}])
    );
    Ok(())
}

#[test]
fn configure_mcp_omnigent_refuses_a_folder_without_its_agent_config() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let output = rift(root, &["configure", "mcp", "--agent", "claude,omnigent"])?;
    assert!(!output.status.success(), "no config.yaml must be refused");
    assert!(
        String::from_utf8(output.stderr)?.contains("configure_mcp_agent_folder_missing"),
        "the refusal names its code"
    );
    assert!(!root.join("tools").exists());
    assert!(!root.join(".mcp.json").exists(), "no target is written");
    require_success(
        &rift(
            root,
            &["configure", "mcp", "--agent", "omnigent", "--remove"],
        )?,
        "--remove needs no agent folder",
    )?;
    Ok(())
}

#[test]
fn configure_mcp_omnigent_refuses_a_file_naming_another_server() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("config.yaml"), "name: agent\n")?;
    fs::create_dir_all(root.join("tools/mcp"))?;
    let foreign = "name: github\ntransport: http\nurl: https://example.com/mcp\n";
    fs::write(root.join("tools/mcp/rift.yaml"), foreign)?;
    for remove in [false, true] {
        let mut arguments = vec!["configure", "mcp", "--agent", "omnigent"];
        if remove {
            arguments.push("--remove");
        }
        let output = rift(root, &arguments)?;
        assert!(!output.status.success(), "remove {remove}: must be refused");
        assert!(
            String::from_utf8(output.stderr)?.contains("configure_mcp_unparsable"),
            "remove {remove}: the refusal names its code"
        );
        assert_eq!(
            fs::read_to_string(root.join("tools/mcp/rift.yaml"))?,
            foreign
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_mcp_omnigent_refuses_a_link_to_another_file() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("config.yaml"), "name: agent\n")?;
    fs::write(root.join("README.md"), "# Read me\n")?;
    fs::create_dir_all(root.join("tools/mcp"))?;
    std::os::unix::fs::symlink("../../README.md", root.join("tools/mcp/rift.yaml"))?;
    for remove in [false, true] {
        let mut arguments = vec!["configure", "mcp", "--agent", "omnigent"];
        if remove {
            arguments.push("--remove");
        }
        let output = rift(root, &arguments)?;
        assert!(!output.status.success(), "remove {remove}: must be refused");
        assert_eq!(fs::read_to_string(root.join("README.md"))?, "# Read me\n");
        assert!(fs::symlink_metadata(root.join("tools/mcp/rift.yaml"))?.is_symlink());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_mcp_omnigent_remove_deletes_a_link_and_keeps_its_target() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let entry = "name: rift\ntransport: stdio\ncommand: rift\nargs:\n  - mcp\n";
    fs::write(root.join("shared.yaml"), entry)?;
    fs::create_dir_all(root.join("tools/mcp"))?;
    std::os::unix::fs::symlink("../../shared.yaml", root.join("tools/mcp/rift.yaml"))?;
    require_success(
        &rift(
            root,
            &["configure", "mcp", "--agent", "omnigent", "--remove"],
        )?,
        "configure mcp --agent omnigent --remove",
    )?;
    assert!(fs::symlink_metadata(root.join("tools/mcp/rift.yaml")).is_err());
    assert_eq!(fs::read_to_string(root.join("shared.yaml"))?, entry);
    Ok(())
}

#[test]
fn configure_mcp_path_follows_the_extension() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    require_success(
        &rift(root, &["configure", "mcp", "--path", "conf/servers.json"])?,
        "configure mcp --path json",
    )?;
    assert_eq!(
        read_json(&root.join("conf/servers.json"))?,
        json!({"mcpServers": {"rift": mcp_json_entry()}})
    );
    require_success(
        &rift(root, &["configure", "mcp", "--path", "codex.toml"])?,
        "configure mcp --path toml",
    )?;
    assert_eq!(
        fs::read_to_string(root.join("codex.toml"))?,
        "[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n"
    );
    require_success(
        &rift(root, &["configure", "mcp", "--path", "conf/opencode.jsonc"])?,
        "configure mcp --path opencode.jsonc",
    )?;
    assert_eq!(
        read_json(&root.join("conf/opencode.jsonc"))?,
        json!({"mcp": {"servers": {"rift": {"type": "local", "command": ["rift", "mcp"]}}}})
    );
    let refused = rift(
        root,
        &["--json", "configure", "mcp", "--path", "servers.ini"],
    )?;
    assert!(!refused.status.success());
    assert!(
        String::from_utf8(refused.stderr)?.contains("configure_mcp_path_unsupported"),
        "an unsupported extension is refused by code"
    );
    assert!(!root.join("servers.ini").exists());
    require_success(
        &rift(
            root,
            &["configure", "mcp", "--path", "agent/tools/mcp/rift.yaml"],
        )?,
        "configure mcp --path yaml",
    )?;
    assert_eq!(
        fs::read_to_string(root.join("agent/tools/mcp/rift.yaml"))?,
        "name: rift\ntransport: stdio\ncommand: rift\nargs:\n  - mcp\n"
    );
    Ok(())
}

#[test]
fn configure_mcp_refuses_malformed_json_without_writing_any_file() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let malformed = "{\"mcpServers\": ";
    fs::write(root.join(".mcp.json"), malformed)?;
    let output = rift(
        root,
        &["--json", "configure", "mcp", "--agent", "codex,claude"],
    )?;
    assert!(
        !output.status.success(),
        "malformed .mcp.json must be refused"
    );
    assert!(
        String::from_utf8(output.stderr)?.contains("configure_mcp_unparsable"),
        "the refusal names its code"
    );
    assert_eq!(fs::read_to_string(root.join(".mcp.json"))?, malformed);
    assert!(
        !root.join(".codex").exists(),
        "every target is planned before any is written"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_mcp_writes_through_a_symlinked_configuration() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join("shared"))?;
    fs::write(root.join("shared/mcp.json"), r#"{"mcpServers": {}}"#)?;
    std::os::unix::fs::symlink("shared/mcp.json", root.join(".mcp.json"))?;
    fs::write(root.join("shared/config.toml"), "model = \"o3\"\n")?;
    fs::create_dir_all(root.join(".codex"))?;
    std::os::unix::fs::symlink("../shared/config.toml", root.join(".codex/config.toml"))?;

    require_success(
        &rift(root, &["configure", "mcp", "--agent", "claude,codex"])?,
        "configure mcp through symlinks",
    )?;

    for link in [".mcp.json", ".codex/config.toml"] {
        assert!(
            fs::symlink_metadata(root.join(link))?.is_symlink(),
            "{link} must stay a symlink"
        );
    }
    assert_eq!(
        read_json(&root.join("shared/mcp.json"))?,
        json!({"mcpServers": {"rift": mcp_json_entry()}})
    );
    assert!(
        fs::read_to_string(root.join("shared/config.toml"))?
            .ends_with("[mcp_servers.rift]\ncommand = \"rift\"\nargs = [\"mcp\"]\n")
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_mcp_refuses_a_link_outside_the_workspace_and_writes_nothing() -> TestResult {
    let outside = tempfile::tempdir()?;
    let config = outside.path().join("config.json");
    let original = "{\"mcpServers\": {\"docs\": {\"command\": \"docs\"}}}\n";
    fs::write(&config, original)?;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join(".zed"))?;
    std::os::unix::fs::symlink(&config, root.join(".zed/settings.json"))?;

    let output = rift(
        root,
        &["--json", "configure", "mcp", "--agent", "claude,zed"],
    )?;
    assert!(
        !output.status.success(),
        "a link outside the workspace must be refused"
    );
    assert!(
        String::from_utf8(output.stderr)?.contains("configure_link_outside"),
        "the refusal names its code"
    );
    assert_eq!(
        fs::read_to_string(&config)?,
        original,
        "the outside file is untouched"
    );
    assert!(!root.join(".mcp.json").exists(), "no target is written");

    let skills = outside.path().join("skills");
    fs::create_dir_all(&skills)?;
    std::os::unix::fs::symlink(&skills, root.join(".agents"))?;
    let output = rift(root, &["configure", "skill"])?;
    assert!(
        !output.status.success(),
        "a skills link outside the workspace must be refused"
    );
    assert_eq!(fs::read_dir(&skills)?.count(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_mcp_refuses_a_dangling_link_before_writing_any_target() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join(".codex"))?;
    std::os::unix::fs::symlink("missing/config.toml", root.join(".codex/config.toml"))?;
    let output = rift(root, &["configure", "mcp", "--agent", "claude,codex"])?;
    assert!(!output.status.success(), "a dangling link must be refused");
    assert!(!root.join(".mcp.json").exists(), "no target is written");
    assert!(!root.join(".codex/missing").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_mcp_keeps_the_permissions_of_a_rewritten_file() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let path = root.join(".mcp.json");
    fs::write(&path, "{}")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
    require_success(&rift(root, &["configure", "mcp"])?, "configure mcp")?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o640);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    fs::write(&path, "{\"mcpServers\": {\"rift\": {}}}")?;
    require_success(&rift(root, &["configure", "mcp"])?, "configure mcp update")?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_skill_refuses_a_link_below_the_rift_folder_and_writes_nothing() -> TestResult {
    let outside = tempfile::tempdir()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let skill = root.join(".agents/skills/rift");
    fs::create_dir_all(&skill)?;
    std::os::unix::fs::symlink(outside.path(), skill.join("references"))?;

    let output = rift(root, &["--json", "configure", "skill"])?;
    assert!(
        !output.status.success(),
        "a references link outside must be refused"
    );
    assert!(
        String::from_utf8(output.stderr)?.contains("configure_link_outside"),
        "the refusal names its code"
    );
    assert_eq!(
        fs::read_dir(outside.path())?.count(),
        0,
        "the outside folder stays empty"
    );
    assert!(!skill.join("SKILL.md").exists(), "nothing is written");
    Ok(())
}

#[cfg(unix)]
#[test]
fn configure_skill_remove_deletes_a_rift_link_that_points_outside_or_dangles() -> TestResult {
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("SKILL.md"), "outside")?;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let skills = root.join(".agents/skills");
    fs::create_dir_all(&skills)?;
    std::os::unix::fs::symlink(outside.path(), skills.join("rift"))?;
    require_success(
        &rift(root, &["configure", "skill", "--remove"])?,
        "configure skill --remove through an outside link",
    )?;
    assert!(
        fs::symlink_metadata(skills.join("rift")).is_err(),
        "the link is gone"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("SKILL.md"))?,
        "outside"
    );

    std::os::unix::fs::symlink("missing", skills.join("rift"))?;
    require_success(
        &rift(root, &["configure", "skill", "--remove"])?,
        "configure skill --remove of a dangling link",
    )?;
    assert!(
        fs::symlink_metadata(skills.join("rift")).is_err(),
        "the dangling link is gone"
    );
    Ok(())
}
