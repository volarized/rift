//! Installed language server recommendations from visible project files.

use std::fmt::Write as _;
use std::path::Path;

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_error::RiftError;
use rift_index::{WorkspaceIndexLimits, WorkspaceSourcePolicy};
use rift_protocol::configuration::{
    CONFIGURATION_FILE_BYTES_MAX, EmbeddedEngine, WorkspaceConfiguration,
};
use rift_protocol::read::SearchScope;
use rift_server::{LspRecommendation, LspRecommendationInputs, LspRecommendationStatus};

/// The recommendations of one `rift config recommend`, with the blocks a pipe reads.
#[derive(Debug)]
pub(crate) struct Recommendations {
    /// The primary project the recommendations are relative to.
    pub(crate) root: std::path::PathBuf,
    pub(crate) items: Vec<LspRecommendation>,
    /// One indented block per language, as agents copy the `rift config set` lines.
    pub(crate) blocks: String,
}

pub(super) fn recommend(root: &Path) -> Result<Recommendations, RiftError> {
    let root = std::fs::canonicalize(root).map_err(|error| super::write_failure(root, error))?;
    let configuration = rift_server::load_configuration(&root)?;
    let mut inputs = LspRecommendationInputs::new(&root, configuration.clone())?;
    include_project(&mut inputs, &root, &configuration)?;
    // Only the primary document registers projects; their own registrations are not followed.
    let registrations: Vec<_> = inputs
        .registered_projects()
        .iter()
        .map(|(name, project)| (name.clone(), project.clone()))
        .collect();
    for (name, project) in registrations {
        // A profile lies below the root, so only a saved registration's text can name it.
        let written = configuration
            .projects
            .get(&name)
            .map_or_else(|| rift_server::home_relative(&project), Clone::clone);
        let configuration = rift_server::load_configuration_within(
            rift_server::ProjectOrigin {
                workspace: &root,
                written: &written,
            },
            &project,
        )?;
        include_project(&mut inputs, &project, &configuration)?;
    }
    let items = inputs.finish()?;
    let blocks = render(&root, items.clone())?;
    Ok(Recommendations {
        root,
        items,
        blocks,
    })
}

fn include_project(
    inputs: &mut LspRecommendationInputs,
    root: &Path,
    configuration: &WorkspaceConfiguration,
) -> Result<(), RiftError> {
    let policy = policy(root, configuration)?;
    let paths = policy.visible_paths()?;
    inputs.include_project(root, &paths, &policy)
}

fn policy(
    root: &Path,
    configuration: &WorkspaceConfiguration,
) -> Result<WorkspaceSourcePolicy, RiftError> {
    let source = &configuration.source;
    let limits = WorkspaceIndexLimits::default();
    let limits = limits
        .with_workspace_bounds(
            usize::try_from(source.files).unwrap_or(usize::MAX),
            usize::try_from(source.workspace_size.bytes()).unwrap_or(usize::MAX),
            usize::try_from(source.declarations).unwrap_or(usize::MAX),
        )?
        .with_read_bounds(
            usize::try_from(source.directory_depth).unwrap_or(usize::MAX),
            limits.results_max(),
        )?;
    WorkspaceSourcePolicy::build_with_languages(
        root,
        limits,
        &SourceVisibility::from(source),
        &TextFileInclusion::from(configuration),
        &LanguageFileSelections::from(configuration),
    )
}

fn render(root: &Path, recommendations: Vec<LspRecommendation>) -> Result<String, RiftError> {
    let mut output = String::new();
    for recommendation in recommendations {
        let LspRecommendation {
            language,
            root: relative,
            origin,
            status,
        } = recommendation;
        let _ = writeln!(output, "{language} in {relative}\n  origin: {origin}");
        match status {
            LspRecommendationStatus::Configured => {
                output.push_str("  language server already configured\n");
            }
            LspRecommendationStatus::Overlapping => {
                output.push_str("  profile roots overlap; use separate project folders before applying a recommendation\n");
            }
            LspRecommendationStatus::Unavailable { program } => {
                let _ = writeln!(
                    output,
                    "  executable unavailable: {program}; install it for this project and rerun rift config recommend"
                );
            }
            LspRecommendationStatus::Available {
                program,
                command,
                scope,
            } => {
                let _ = writeln!(output, "  executable: {program}\n  {command}");
                write_scope(&mut output, &scope);
            }
            LspRecommendationStatus::Embedded {
                engine,
                command,
                scope,
            } => {
                let engine = match engine {
                    EmbeddedEngine::Ty => "ty",
                };
                let _ = writeln!(output, "  embedded engine: {engine}\n  {command}");
                write_scope(&mut output, &scope);
            }
            LspRecommendationStatus::Missing {
                program,
                install,
                command,
                scope,
            } => {
                let _ = writeln!(
                    output,
                    "  executable missing: {program}\n  {install}\n  {command}"
                );
                write_scope(&mut output, &scope);
            }
        }
        if output.len() as u64 > CONFIGURATION_FILE_BYTES_MAX {
            return Err(super::invalid(
                &root.join("rift.toml"),
                "languages",
                "recommendations exceed the configuration byte limit; narrow source.include and retry",
            ));
        }
    }
    if output.is_empty() {
        output.push_str("no supported language server recommendations for visible project files");
    }
    Ok(output)
}

fn write_scope(output: &mut String, scope: &SearchScope) {
    match scope {
        SearchScope::ProfileLocal { name } => {
            let _ = writeln!(
                output,
                "  scope: local:{name}\n  primary source excludes this project folder"
            );
        }
        SearchScope::NamedLocal { name } => {
            let _ = writeln!(output, "  scope: local@{name}");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::path::PathBuf;

    #[cfg(unix)]
    fn local_executable(
        root: &Path,
        relative: &str,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let executable = root.join(relative);
        std::fs::create_dir_all(
            executable
                .parent()
                .expect("fixture executable has a parent"),
        )?;
        let marker = root.join("engine-executed");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf invoked > '{}'\nexit 91\n",
                marker.display()
            ),
        )?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        Ok(marker)
    }

    #[cfg(unix)]
    fn apply_recommendation(root: &Path, command: &str) -> Result<(), Box<dyn std::error::Error>> {
        use clap::Parser as _;
        let parsed = std::process::Command::new("sh")
            .args(["-c", &format!("set -- {command}; printf '%s\\0' \"$@\"")])
            .output()?;
        assert!(parsed.status.success(), "{parsed:?}");
        let arguments = String::from_utf8(parsed.stdout)?;
        let cli =
            crate::Cli::try_parse_from(arguments.split('\0').filter(|value| !value.is_empty()))?;
        let Some(crate::CliCommand::Config { command }) = cli.command else {
            panic!("the recommendation must parse as config set");
        };
        super::super::run(&command, root, None)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_installed_recommendations_apply_profiles_without_launching_engines()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("package.json"), "{}")?;
        std::fs::write(root.path().join("main.ts"), "export const main = 1;")?;
        std::fs::write(root.path().join("pyproject.toml"), "")?;
        std::fs::write(root.path().join("main.py"), "answer = 1\n")?;
        std::fs::create_dir(root.path().join("reserved"))?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[projects]\nproject-1 = 'reserved'\n",
        )?;
        let mut markers = vec![
            local_executable(root.path(), "node_modules/.bin/typescript-language-server")?,
            local_executable(root.path(), ".venv/bin/pyright-langserver")?,
        ];
        for folder in ["docs", "docs space"] {
            let project = root.path().join(folder);
            std::fs::create_dir(&project)?;
            std::fs::write(project.join("package.json"), "{}")?;
            std::fs::write(project.join("page.ts"), "export const page = 1;")?;
            markers.push(local_executable(
                &project,
                "node_modules/.bin/typescript-language-server",
            )?);
        }
        let super::super::ConfigOutcome::Recommendations(output) =
            super::super::run(&super::super::ConfigCommand::Recommend, root.path(), None)?
        else {
            panic!("recommend answers recommendations");
        };
        let output = output.blocks;
        assert!(output.contains("python in ."), "{output}");
        assert!(
            output.contains("executable: .venv/bin/pyright-langserver"),
            "{output}"
        );
        assert!(output.contains("scope: local:docs"), "{output}");
        assert!(output.contains("scope: local:project-1"), "{output}");
        assert!(output.contains(r"root = '\''docs space'\''"), "{output}");
        let commands: Vec<_> = output
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("rift config set "))
            .collect();
        assert_eq!(commands.len(), 4, "{output}");
        for command in commands {
            apply_recommendation(root.path(), command)?;
        }
        let primary = rift_server::load_configuration(root.path())?;
        assert_eq!(primary.projects["project-1"], "reserved");
        assert_eq!(primary.profiles["docs"].root, "docs");
        assert_eq!(primary.profiles["project-1"].root, "docs space");
        assert!(primary.languages["python"].lsp.is_some());
        assert!(primary.languages["typescript"].lsp.is_some());
        for folder in ["docs", "docs space"] {
            assert!(
                rift_server::load_configuration(&root.path().join(folder))?.languages["typescript"]
                    .lsp
                    .is_some()
            );
        }
        assert!(markers.iter().all(|marker| !marker.exists()));
        let configured = recommend(root.path())?.blocks;
        assert!(configured.contains("already configured"), "{configured}");
        assert!(!configured.contains("rift config set"), "{configured}");
        Ok(())
    }

    /// An installed server prints the one `rift config set` command that selects it, and
    /// `rift config set` accepts that command.
    #[cfg(unix)]
    #[test]
    fn test_installed_server_prints_its_config_set_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("package.json"), "{}")?;
        std::fs::write(root.path().join("main.ts"), "export const main = 1;")?;
        let marker = local_executable(root.path(), "node_modules/.bin/typescript-language-server")?;
        let output = recommend(root.path())?.blocks;
        let command =
            r"rift config set 'languages.typescript.lsp' '{ package_manager = '\''npm'\'' }'";
        assert_eq!(
            output,
            format!(
                "typescript in .\n  origin: main.ts\n  executable: node_modules/.bin/typescript-language-server\n  {command}\n"
            )
        );
        apply_recommendation(root.path(), command)?;
        assert!(!marker.exists());
        assert_eq!(
            recommend(root.path())?.blocks,
            "typescript in .\n  origin: main.ts\n  language server already configured\n"
        );
        Ok(())
    }

    /// A missing server prints its install command, then the `rift config set` command that
    /// selects it; `rift config set` accepts every printed command.
    #[cfg(unix)]
    #[test]
    fn test_missing_server_prints_install_then_config_set_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        let missing = |language: &str, root: &str, origin: &str, install: &str, command: &str| {
            LspRecommendation {
                language: language.to_owned(),
                root: root.to_owned(),
                origin: origin.to_owned(),
                status: LspRecommendationStatus::Missing {
                    program: "typescript-language-server".to_owned(),
                    install: install.to_owned(),
                    command: command.to_owned(),
                    scope: if root == "." {
                        SearchScope::Local
                    } else {
                        SearchScope::ProfileLocal {
                            name: root.to_owned(),
                        }
                    },
                },
            }
        };
        let primary =
            r"rift config set 'languages.typescript.lsp' '{ package_manager = '\''npm'\'' }'";
        let profile = r"rift config set 'profiles.docs' '{ root = '\''docs'\'', languages = { '\''typescript'\'' = { lsp = { package_manager = '\''bun'\'' } } } }'";
        let output = render(
            root.path(),
            vec![
                missing(
                    "typescript",
                    ".",
                    "main.ts",
                    "npm install --ignore-scripts --save-dev typescript-language-server typescript",
                    primary,
                ),
                missing(
                    "typescript",
                    "docs",
                    "docs/page.ts",
                    "bun add --ignore-scripts --cwd 'docs' --dev typescript-language-server typescript",
                    profile,
                ),
            ],
        )?;
        assert_eq!(
            output,
            format!(
                "typescript in .\n  origin: main.ts\n  executable missing: typescript-language-server\n  npm install --ignore-scripts --save-dev typescript-language-server typescript\n  {primary}\ntypescript in docs\n  origin: docs/page.ts\n  executable missing: typescript-language-server\n  bun add --ignore-scripts --cwd 'docs' --dev typescript-language-server typescript\n  {profile}\n  scope: local:docs\n  primary source excludes this project folder\n"
            )
        );
        for command in output
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("rift config set "))
        {
            apply_recommendation(root.path(), command)?;
        }
        let package_manager = |folder: &Path| -> Result<_, Box<dyn std::error::Error>> {
            let configuration = rift_server::load_configuration(folder)?;
            let Some(rift_protocol::configuration::LanguageLspConfiguration::Inline(lsp)) =
                &configuration.languages["typescript"].lsp
            else {
                return Err("the command writes an inline lsp table".into());
            };
            Ok(lsp.package_manager)
        };
        assert_eq!(
            package_manager(root.path())?,
            Some(rift_protocol::configuration::LspPackageManager::Npm)
        );
        assert_eq!(
            rift_server::load_configuration(root.path())?.profiles["docs"].root,
            "docs"
        );
        assert_eq!(
            package_manager(&root.path().join("docs"))?,
            Some(rift_protocol::configuration::LspPackageManager::Bun)
        );
        Ok(())
    }

    #[test]
    fn test_cargo_workspace_recommendation_selects_primary_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("crates/app"))?;
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nmembers = ['crates/app']\n",
        )?;
        std::fs::write(
            root.path().join("crates/app/Cargo.toml"),
            "[package]\nname = 'app'\nversion = '1.0.0'\n[lib]\npath = 'lib.rs'\n",
        )?;
        std::fs::write(
            root.path().join("crates/app/lib.rs"),
            "pub fn member() {}\n",
        )?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[languages.rust]\nlsp.command = 'selected-server'\n",
        )?;
        let output = recommend(root.path())?.blocks;
        assert!(output.contains("rust in .\n"), "{output}");
        assert!(output.contains("origin: crates/app/lib.rs"), "{output}");
        assert!(
            output.contains("language server already configured"),
            "{output}"
        );
        assert!(!output.contains("rust in crates/app"), "{output}");
        assert!(!output.contains("rift config set"), "{output}");
        Ok(())
    }

    #[test]
    fn test_recommendations_use_nearest_manifest_and_existing_language_policy()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        std::fs::write(root.path().join("package.json"), "{}")?;
        std::fs::write(root.path().join("main.ts"), "export const main = 1;")?;
        std::fs::write(root.path().join("docs/package.json"), "{}")?;
        std::fs::write(root.path().join("docs/page.tsx"), "export const Page = 1;")?;
        let output = recommend(root.path())?.blocks;
        assert!(output.contains("typescript in ."));
        assert!(output.contains("typescript:tsx in docs"));
        assert!(output.contains("origin: docs/page.tsx"));
        std::fs::write(
            root.path().join("rift.toml"),
            "[languages.typescript]\nenabled = false\n",
        )?;
        let output = recommend(root.path())?.blocks;
        assert!(!output.contains("typescript in ."));
        assert!(output.contains("typescript:tsx in docs"));
        Ok(())
    }

    #[test]
    fn test_explicit_language_server_selection_has_no_replacement_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("main.rs"), "fn main() {}")?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[languages.rust]\nlsp.command = 'selected-server'\n",
        )?;
        let output = recommend(root.path())?.blocks;
        assert!(output.contains("already configured"));
        assert!(!output.contains("rift config set"));
        Ok(())
    }

    #[test]
    fn test_registered_projects_scan_own_files_and_disabled_languages()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("docs/api"))?;
        std::fs::write(root.path().join("main.ts"), "export const main = 1;")?;
        std::fs::write(root.path().join("docs/page.ts"), "export const page = 1;")?;
        std::fs::write(root.path().join("docs/api/package.json"), "{}")?;
        std::fs::write(
            root.path().join("docs/api/route.ts"),
            "export const route = 1;",
        )?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[projects]\ndocs = './docs'\n[source]\nexclude = ['docs/**']\n",
        )?;
        let output = recommend(root.path())?.blocks;
        assert!(output.contains("typescript in ."), "{output}");
        assert!(output.contains("typescript in docs"), "{output}");
        assert!(!output.contains("typescript in docs/api"), "{output}");
        assert!(!output.contains("profile roots overlap"), "{output}");
        std::fs::write(
            root.path().join("docs/rift.toml"),
            "[languages.typescript]\nenabled = false\n",
        )?;
        let output = recommend(root.path())?.blocks;
        assert!(!output.contains("typescript in docs"), "{output}");
        Ok(())
    }

    /// A new profile with two recommended languages prints the same profile command on both
    /// rows, so applying every printed command keeps both languages.
    #[cfg(unix)]
    #[test]
    fn test_new_profile_with_two_languages_applies_both() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let docs = root.path().join("docs");
        std::fs::create_dir(&docs)?;
        std::fs::write(docs.join("package.json"), "{}")?;
        std::fs::write(docs.join("page.ts"), "export const page = 1;")?;
        std::fs::write(docs.join("pyproject.toml"), "")?;
        std::fs::write(docs.join("main.py"), "answer = 1\n")?;
        let _marker = local_executable(&docs, "node_modules/.bin/typescript-language-server")?;
        let output = recommend(root.path())?.blocks;
        let commands: Vec<_> = output
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("rift config set 'profiles."))
            .collect();
        assert_eq!(commands.len(), 2, "{output}");
        assert_eq!(commands[0], commands[1], "{output}");
        for command in commands {
            apply_recommendation(root.path(), command)?;
        }
        let profile = rift_server::load_configuration(&docs)?;
        for language in ["python", "typescript"] {
            assert!(
                profile
                    .languages
                    .get(language)
                    .is_some_and(|entry| entry.lsp.is_some()),
                "{language}: {output}"
            );
        }
        Ok(())
    }

    /// The embedded engine recommendation prints the engine, not an executable to install,
    /// and its command writes `embedded` through `rift config set`. Regression for
    /// "executable unavailable: ty; install it" beside the engine this build embeds.
    #[test]
    fn test_embedded_engine_recommendation_applies_without_an_executable()
    -> Result<(), Box<dyn std::error::Error>> {
        use clap::Parser as _;
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("main.py"), "answer = 1\n")?;
        let command = r"rift config set 'languages.python.lsp' '{ embedded = '\''ty'\'' }'";
        let output = render(
            root.path(),
            vec![rift_server::LspRecommendation {
                language: "python".to_owned(),
                root: ".".to_owned(),
                origin: "main.py".to_owned(),
                status: LspRecommendationStatus::Embedded {
                    engine: EmbeddedEngine::Ty,
                    command: command.to_owned(),
                    scope: SearchScope::Local,
                },
            }],
        )?;
        assert_eq!(
            output,
            format!("python in .\n  origin: main.py\n  embedded engine: ty\n  {command}\n")
        );
        assert!(!output.contains("unavailable"), "{output}");
        let cli = crate::Cli::try_parse_from([
            "rift",
            "config",
            "set",
            "languages.python.lsp",
            "{ embedded = \"ty\" }",
        ])?;
        let Some(crate::CliCommand::Config { command }) = cli.command else {
            panic!("config set command expected");
        };
        super::super::run(&command, root.path(), None)?;
        let configured = rift_server::load_configuration(root.path())?;
        let Some(rift_protocol::configuration::LanguageLspConfiguration::Inline(lsp)) =
            &configured.languages["python"].lsp
        else {
            panic!("the command writes an inline lsp table");
        };
        assert_eq!(lsp.embedded, Some(EmbeddedEngine::Ty));
        let configured = recommend(root.path())?.blocks;
        assert!(
            configured.contains("language server already configured"),
            "{configured}"
        );
        assert!(
            crate::Cli::try_parse_from([
                "rift",
                "config",
                "set",
                "--language=python",
                "--lsp-embedded=ty",
            ])
            .is_err(),
            "per-feature options are gone"
        );
        let cli = crate::Cli::try_parse_from([
            "rift",
            "config",
            "set",
            "languages.python.lsp",
            "{ embedded = \"ty\", package_manager = \"uv\" }",
        ])?;
        let Some(crate::CliCommand::Config { command }) = cli.command else {
            panic!("config set command expected");
        };
        let before = std::fs::read_to_string(root.path().join("rift.toml"))?;
        assert!(
            super::super::run(&command, root.path(), None).is_err(),
            "one selection per language"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("rift.toml"))?,
            before
        );
        Ok(())
    }

    #[test]
    fn test_apply_arguments_pass_command_parser_and_configuration_acceptance()
    -> Result<(), Box<dyn std::error::Error>> {
        use clap::Parser as _;
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        let arguments = [
            "profiles.docs",
            "{ root = \"docs\", languages = { typescript = { lsp = { command = [\"node_modules/.bin/typescript-language-server\", \"--stdio\", \"argument's value\"] } } } }",
        ]
        .map(str::to_owned);
        let cli = crate::Cli::try_parse_from(
            ["rift".to_owned(), "config".to_owned(), "set".to_owned()]
                .into_iter()
                .chain(arguments),
        )?;
        let Some(crate::CliCommand::Config { command }) = cli.command else {
            panic!("config set command expected");
        };
        super::super::run(&command, root.path(), None)?;
        let primary = rift_server::load_configuration(root.path())?;
        assert_eq!(primary.profiles["docs"].root, "docs");
        assert!(
            rift_server::load_configuration(&root.path().join("docs"))?.languages["typescript"]
                .lsp
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn test_project_recommendation_names_folder_without_shell_chaining()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        let registered = external.path().join("registered workspace");
        std::fs::create_dir(&registered)?;
        std::fs::write(registered.join("pyproject.toml"), "")?;
        std::fs::write(registered.join("main.py"), "answer = 1\n")?;
        let registered = std::fs::canonicalize(registered)?;
        let saved = toml_edit::Value::from(registered.to_string_lossy().as_ref());
        std::fs::write(
            root.path().join("rift.toml"),
            format!("[projects]\nregistered = {saved}\n"),
        )?;
        let output = recommend(root.path())?.blocks;
        let command = output
            .lines()
            .map(str::trim)
            .find(|line| line.contains("rift config set"))
            .ok_or("project recommendation missing")?;
        assert!(!command.contains("&&"), "{command}");
        assert!(!command.contains("cd "), "{command}");
        assert!(
            command.contains(registered.to_string_lossy().as_ref()),
            "{command}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_same_name_project_and_profile_recommendations_keep_owners_and_write_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        let registered = external.path().join("registered ' workspace");
        let profile = root.path().join("docs");
        for project in [&profile, &registered] {
            std::fs::create_dir(project)?;
            std::fs::write(project.join("package.json"), "{}")?;
            std::fs::write(project.join("page.ts"), "export const page = 1;")?;
            local_executable(project, "node_modules/.bin/typescript-language-server")?;
        }
        let saved = toml_edit::Value::from(registered.to_string_lossy().as_ref());
        let primary_path = root.path().join("rift.toml");
        let original = format!("[projects]\ndocs = {saved}\n[profiles.docs]\nroot = 'docs'\n");
        std::fs::write(&primary_path, &original)?;
        let output = recommend(root.path())?.blocks;
        assert!(output.contains("scope: local@docs"), "{output}");
        assert!(output.contains("scope: local:docs"), "{output}");
        let command = output
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("rift config set") && line.contains("--path"))
            .ok_or("project recommendation missing")?;
        assert!(!command.contains("profiles."), "{command}");
        assert!(!command.contains("&&"), "{command}");
        assert!(!command.contains("cd "), "{command}");
        apply_recommendation(root.path(), command)?;
        assert_eq!(std::fs::read_to_string(primary_path)?, original);
        assert!(!profile.join("rift.toml").exists());
        assert!(
            rift_server::load_configuration(&registered)?.languages["typescript"]
                .lsp
                .is_some()
        );
        assert!(
            rift_server::load_configuration(root.path())?.profiles["docs"]
                .languages
                .is_empty()
        );
        Ok(())
    }

    fn refused_location(root: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let error = recommend(root).expect_err("the nested configuration is refused");
        assert_eq!(
            error.slug(),
            rift_error::errors::core::configuration_malformed::SLUG
        );
        Ok(error
            .context()
            .find(|(key, _)| *key == "location")
            .map(|(_, value)| value)
            .ok_or("refusal without location")?)
    }

    /// A refused nested `rift.toml` is named by its path below the workspace root.
    #[test]
    fn test_a_refused_nested_configuration_names_its_file() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[telemetry]\ndisabled = true\n",
        )?;
        let nested = root.path().join("tools/site");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("package.json"), "{}")?;
        std::fs::write(nested.join("main.ts"), "export const main = 1;")?;
        std::fs::write(
            nested.join("rift.toml"),
            "[telemetry]\ndisabled = true\n\n[search.vector]\ndisabled = false\n",
        )?;
        assert_eq!(refused_location(root.path())?, "tools/site/rift.toml:4:9");
        Ok(())
    }

    /// A refused registered project's `rift.toml` is named by its path below the
    /// workspace root.
    #[test]
    fn test_a_refused_registered_configuration_names_its_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let registered = root.path().join("app");
        std::fs::create_dir_all(registered.join(".git"))?;
        std::fs::write(registered.join("rift.toml"), "[search]\nresults = false\n")?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[projects]\napp = 'app'\n[source]\nexclude = ['app/**']\n",
        )?;
        assert_eq!(refused_location(root.path())?, "app/rift.toml:2:11");
        Ok(())
    }
}
