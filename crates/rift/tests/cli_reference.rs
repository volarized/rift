//! The CLI reference: the command tree's checks, and the ignored test `cargo xtask
//! cli-reference` runs to write or check `docs/public/cli.json` and
//! `docs/public/cli.schema.json`.

use std::collections::BTreeSet;
use std::path::PathBuf;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// `docs/public` of this checkout.
fn public() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/public")
}

/// Every command path and argument id in clap's built tree, globals and `help` left out.
fn clap_tree() -> (BTreeSet<String>, BTreeSet<(String, String)>) {
    fn walk(
        command: &clap::Command,
        path: &[String],
        commands: &mut BTreeSet<String>,
        arguments: &mut BTreeSet<(String, String)>,
    ) {
        commands.insert(path.join(" "));
        for arg in command.get_arguments() {
            let global = arg.is_global_set() || matches!(arg.get_id().as_str(), "help" | "version");
            if !global {
                arguments.insert((path.join(" "), arg.get_id().to_string()));
            }
        }
        for subcommand in command.get_subcommands() {
            if subcommand.get_name() != "help" {
                let mut child = path.to_vec();
                child.push(subcommand.get_name().to_owned());
                walk(subcommand, &child, commands, arguments);
            }
        }
    }
    let mut command = rift::command();
    command.build();
    let mut commands = BTreeSet::new();
    let mut arguments = BTreeSet::new();
    walk(&command, &[], &mut commands, &mut arguments);
    (commands, arguments)
}

#[test]
fn every_command_and_argument_appears_once() {
    let reference = rift::reference::reference().expect("valid command schemas");
    let (commands, arguments) = clap_tree();
    let listed: Vec<String> = reference
        .commands
        .iter()
        .map(|command| command.path.join(" "))
        .collect();
    assert_eq!(
        listed.iter().cloned().collect::<BTreeSet<_>>(),
        commands,
        "the reference lists every command"
    );
    assert_eq!(
        listed.len(),
        commands.len(),
        "each command once: {listed:?}"
    );
    let listed_arguments: Vec<(String, String)> = reference
        .commands
        .iter()
        .flat_map(|command| {
            command
                .arguments
                .iter()
                .map(|argument| (command.path.join(" "), argument.id.clone()))
        })
        .collect();
    assert_eq!(
        listed_arguments.iter().cloned().collect::<BTreeSet<_>>(),
        arguments
    );
    assert_eq!(listed_arguments.len(), arguments.len());
    let globals: Vec<&str> = reference
        .global_arguments
        .iter()
        .map(|argument| argument.id.as_str())
        .collect();
    for global in ["color", "json", "quiet", "verbose", "help", "version"] {
        assert!(globals.contains(&global), "{global} in {globals:?}");
    }
}

#[test]
fn config_recommend_has_one_description() {
    let reference = rift::reference::reference().expect("valid command schemas");
    let command = reference
        .commands
        .iter()
        .find(|command| command.path == ["config", "recommend"])
        .expect("config recommend");
    assert_eq!(
        command.about,
        "Print the commands that install and select a language server for each detected language"
    );
    assert!(command.long_about.is_none());
}

#[test]
fn config_set_documents_how_to_defer_the_restart() {
    let reference = rift::reference::reference().expect("valid command schemas");
    let command = reference
        .commands
        .iter()
        .find(|command| command.path == ["config", "set"])
        .expect("config set");
    let flag = command
        .arguments
        .iter()
        .find(|argument| argument.long.as_deref() == Some("no-restart"))
        .expect("config set --no-restart");
    assert_eq!(
        flag.help,
        "Write the file only: a running server keeps the value it started with until `rift server restart`"
    );
    assert!(command.usage.contains("[OPTIONS]"), "{}", command.usage);
}

#[test]
fn the_reference_lists_commands_arguments_and_descriptions_only() -> TestResult {
    let document =
        serde_json::to_value(rift::reference::reference().expect("valid command schemas"))?;
    for member in ["glyphs", "roles", "exit_codes"] {
        assert!(
            document.get(member).is_none(),
            "the reference holds `{member}`"
        );
    }
    for command in document["commands"].as_array().ok_or("a command list")? {
        let members: Vec<&str> = command
            .as_object()
            .ok_or("a command object")?
            .keys()
            .map(String::as_str)
            .collect();
        for member in &members {
            assert!(
                [
                    "path",
                    "about",
                    "long_about",
                    "usage",
                    "hidden",
                    "group",
                    "arguments",
                    "outcome_schema",
                ]
                .contains(member),
                "`rift {}` holds `{member}`",
                command["path"]
            );
        }
    }
    let page = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/content/docs/cli.mdx"),
    )?;
    for component in ["<CliGlyphs", "<CliExitCodes"] {
        assert!(!page.contains(component), "cli.mdx renders {component}");
    }
    Ok(())
}

#[test]
fn the_reference_validates_against_its_schema() -> TestResult {
    let schema = serde_json::to_value(rift::reference::schema())?;
    let document =
        serde_json::to_value(rift::reference::reference().expect("valid command schemas"))?;
    let validator = jsonschema::validator_for(&schema)?;
    let errors: Vec<String> = validator
        .iter_errors(&document)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    Ok(())
}

#[test]
fn the_docs_page_documents_every_visible_leaf_and_names_no_other() -> TestResult {
    let page = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/content/docs/cli.mdx"),
    )?;
    let pattern = regex::Regex::new(r#"<CliCommand path="([^"]*)" />"#)?;
    let documented: BTreeSet<String> = pattern
        .captures_iter(&page)
        .map(|captures| captures[1].to_owned())
        .collect();
    let reference = rift::reference::reference().expect("valid command schemas");
    let commands: BTreeSet<String> = reference
        .commands
        .iter()
        .map(|command| command.path.join(" "))
        .collect();
    for path in &documented {
        assert!(commands.contains(path), "cli.mdx names no command `{path}`");
    }
    for command in &reference.commands {
        let leaf = !command.group && !command.path.is_empty() && !command.hidden;
        let path = command.path.join(" ");
        assert!(
            !leaf || documented.contains(&path),
            "cli.mdx has no <CliCommand path=\"{path}\" />"
        );
    }
    Ok(())
}

#[test]
fn public_leaves_carry_an_outcome_schema_except_mcp() {
    let reference = rift::reference::reference().expect("valid command schemas");
    for command in &reference.commands {
        let public_leaf = !command.group && !command.path.is_empty() && !command.hidden;
        let path = command.path.join(" ");
        let expected = public_leaf && path != "mcp";
        assert_eq!(command.outcome_schema.is_some(), expected, "{path}");
    }
}

/// Writes or checks `docs/public/cli.json` and `docs/public/cli.schema.json`; `cargo
/// xtask cli-reference <generate|check>` runs it with `RIFT_CLI_REFERENCE` set.
#[test]
#[ignore = "run by cargo xtask cli-reference"]
fn capture_cli_reference() -> TestResult {
    let mode = std::env::var("RIFT_CLI_REFERENCE")?;
    let reference = rift::reference::reference()?;
    let generated = rift::reference::document(&reference)?;
    let schema = rift::reference::document(&rift::reference::schema())?;
    assert!(
        !format!("{generated}{schema}")
            .chars()
            .any(|character| matches!(u32::from(character), 0x00B7 | 0x2013 | 0x2014)),
        "the CLI reference uses a non-ASCII separator"
    );
    let public = public();
    match mode.as_str() {
        "generate" => rift::reference::write(&public, &reference)?,
        "check" => {
            let current = std::fs::read_to_string(public.join("cli.json"))?;
            let current_schema = std::fs::read_to_string(public.join("cli.schema.json"))?;
            if current != generated || current_schema != schema {
                let differs = if current_schema == schema {
                    first_difference(&current, &generated)
                } else {
                    "cli.schema.json".to_owned()
                };
                return Err(format!(
                    "docs/public differs from this checkout's capture at {differs}. Both files \
                     are generated and ignored by Git, so one written on another branch stays \
                     until regenerated. Run cargo xtask cli-reference generate"
                )
                .into());
            }
        }
        _ => return Err("expected RIFT_CLI_REFERENCE=generate or check".into()),
    }
    Ok(())
}

/// Where the reference `current` holds first parts from `generated`: the first command whose
/// entry differs, or the first top-level member.
fn first_difference(current: &str, generated: &str) -> String {
    let (Ok(current), Ok(generated)) = (
        serde_json::from_str::<serde_json::Value>(current),
        serde_json::from_str::<serde_json::Value>(generated),
    ) else {
        return "cli.json, which is not a JSON document".to_owned();
    };
    let commands = |value: &serde_json::Value| value["commands"].as_array().cloned();
    if let (Some(current), Some(generated)) = (commands(&current), commands(&generated)) {
        let differing = current
            .iter()
            .zip(&generated)
            .find(|(current, generated)| current != generated)
            .map(|(_, generated)| generated);
        if let Some(command) = differing.or_else(|| generated.get(current.len())) {
            let path: Vec<&str> = command["path"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            return format!("`rift {}`", path.join(" "));
        }
        if current.len() > generated.len() {
            return "a command this checkout no longer has".to_owned();
        }
    }
    generated
        .as_object()
        .into_iter()
        .flatten()
        .find(|(key, value)| current.get(key.as_str()) != Some(*value))
        .map_or_else(
            || "its formatting".to_owned(),
            |(key, _)| format!("`{key}`"),
        )
}

#[test]
fn a_stale_reference_names_the_first_command_that_differs() {
    let generated = r#"{"commands":[{"path":["index"]},{"path":["server","list"]}]}"#;
    let older = r#"{"commands":[{"path":["index"]}]}"#;
    assert_eq!(first_difference(older, generated), "`rift server list`");
    let changed = r#"{"commands":[{"path":["index"],"about":"x"},{"path":["server","list"]}]}"#;
    assert_eq!(first_difference(changed, generated), "`rift index`");
    assert_eq!(
        first_difference("{", generated),
        "cli.json, which is not a JSON document"
    );
}
