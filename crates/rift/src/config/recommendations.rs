//! Installed language server recommendations from visible project files.

use std::path::Path;

use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
use rift_error::RiftError;
use rift_index::{WorkspaceIndexLimits, WorkspaceSourcePolicy};
use rift_protocol::configuration::{CONFIGURATION_FILE_BYTES_MAX, WorkspaceConfiguration};
use rift_server::{LspRecommendation, LspRecommendationInputs};

/// The recommendations of one `rift config recommend`.
#[derive(Debug)]
pub(crate) struct Recommendations {
    /// The primary project the recommendations are relative to.
    pub(crate) root: std::path::PathBuf,
    pub(crate) items: Vec<LspRecommendation>,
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
    let recommendations = Recommendations { root, items };
    render(&recommendations)?;
    Ok(recommendations)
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
        )?
        .with_read_bounds(usize::try_from(source.directory_depth).unwrap_or(usize::MAX))?;
    WorkspaceSourcePolicy::build_with_languages(
        root,
        limits,
        &SourceVisibility::from(source),
        &TextFileInclusion::from(configuration),
        &LanguageFileSelections::from(configuration),
    )
}

/// Bound the shared human layout before returning recommendations.
fn render(recommendations: &Recommendations) -> Result<String, RiftError> {
    let style = crate::style::OutputStyle::plain();
    let output =
        crate::style::rendered(&super::recommendation_lines(recommendations, style), style);
    if output.len() as u64 > CONFIGURATION_FILE_BYTES_MAX {
        return Err(super::invalid(
            &recommendations.root.join("rift.toml"),
            "languages",
            "recommendations exceed the configuration byte limit; narrow source.include and retry",
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::configuration::EmbeddedEngine;
    use rift_protocol::read::SearchScope;
    use rift_server::LspRecommendationStatus;

    impl Recommendations {
        fn text(&self) -> Result<String, RiftError> {
            render(self)
        }
    }

    /// Compare complete table rows independently of the column padding.
    fn table_rows(output: &str) -> Vec<String> {
        output
            .lines()
            .skip_while(|line| !line.starts_with("LANGUAGE"))
            .skip(1)
            .take_while(|line| !line.is_empty())
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    fn identities(recommendations: &Recommendations) -> Vec<(&str, &str)> {
        let mut identities: Vec<_> = recommendations
            .items
            .iter()
            .map(|item| (item.language.as_str(), item.root.as_str()))
            .collect();
        identities.sort_unstable();
        identities
    }

    fn render_items(root: &Path, items: Vec<LspRecommendation>) -> Result<String, RiftError> {
        render(&Recommendations {
            root: root.to_owned(),
            items,
        })
    }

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
        super::super::change(&command, root, None, || {})?;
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
        for folder in ["docs", "docs-two"] {
            let project = root.path().join(folder);
            std::fs::create_dir(&project)?;
            std::fs::write(project.join("package.json"), "{}")?;
            std::fs::write(project.join("page.ts"), "export const page = 1;")?;
            markers.push(local_executable(
                &project,
                "node_modules/.bin/typescript-language-server",
            )?);
        }
        let super::super::Change::Done(super::super::ConfigOutcome::Recommendations(output)) =
            super::super::change(
                &super::super::ConfigCommand::Recommend,
                root.path(),
                None,
                || {},
            )?
        else {
            panic!("recommend answers recommendations");
        };
        let output = output.text()?;
        assert!(
            output.contains("server: .venv/bin/pyright-langserver (roots: .)"),
            "{output}"
        );
        assert!(
            output.contains("rift config set profiles.docs-two.root docs-two"),
            "{output}"
        );
        let commands: Vec<_> = output
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("rift config set "))
            .collect();
        assert_eq!(commands.len(), 6, "{output}");
        for command in commands {
            apply_recommendation(root.path(), command)?;
        }
        let primary = rift_server::load_configuration(root.path())?;
        assert_eq!(primary.projects["project-1"], "reserved");
        assert_eq!(primary.profiles["docs"].root, "docs");
        assert_eq!(primary.profiles["docs-two"].root, "docs-two");
        assert!(primary.languages["python"].lsp.is_some());
        assert!(primary.languages["typescript"].lsp.is_some());
        for folder in ["docs", "docs-two"] {
            assert!(
                rift_server::load_configuration(&root.path().join(folder))?.languages["typescript"]
                    .lsp
                    .is_some()
            );
        }
        assert!(markers.iter().all(|marker| !marker.exists()));
        let configured = recommend(root.path())?.text()?;
        assert_eq!(
            table_rows(&configured),
            [
                "python . main.py configured",
                "typescript . main.ts configured",
                "typescript docs docs/page.ts configured",
                "typescript docs-two docs-two/page.ts configured",
            ]
        );
        assert!(!configured.contains("rift config set"), "{configured}");
        Ok(())
    }

    /// An installed server prints the one `rift config set` command, for its one property, that
    /// selects it, and `rift config set` accepts that command.
    #[cfg(unix)]
    #[test]
    fn test_installed_server_prints_its_config_set_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("package.json"), "{}")?;
        std::fs::write(root.path().join("main.ts"), "export const main = 1;")?;
        let marker = local_executable(root.path(), "node_modules/.bin/typescript-language-server")?;
        let output = recommend(root.path())?.text()?;
        let command = "rift config set languages.typescript.lsp.package_manager npm";
        assert_eq!(
            output
                .split_once("💡 Config recommendations:\n")
                .expect("commands")
                .1,
            format!(
                "typescript:\n    server: node_modules/.bin/typescript-language-server (roots: .)\n    {command}\n"
            )
        );
        apply_recommendation(root.path(), command)?;
        assert!(!marker.exists());
        let configured = recommend(root.path())?;
        assert_eq!(configured.items.len(), 1);
        assert!(matches!(
            configured.items[0].status,
            LspRecommendationStatus::Configured
        ));
        assert_eq!(
            table_rows(&configured.text()?),
            ["typescript . main.ts configured"]
        );
        Ok(())
    }

    /// A missing server prints its install command, then one `rift config set` per property
    /// that selects it, a new profile's root first; `rift config set` accepts every printed
    /// command.
    #[cfg(unix)]
    #[test]
    fn test_missing_server_prints_install_then_config_set_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("docs"))?;
        let missing =
            |language: &str, root: &str, origin: &str, install: &str, commands: &[&str]| {
                LspRecommendation {
                    language: language.to_owned(),
                    root: root.to_owned(),
                    origin: origin.to_owned(),
                    settings: Vec::new(),
                    status: LspRecommendationStatus::Missing {
                        program: "typescript-language-server".to_owned(),
                        install: Some(install.to_owned()),
                        commands: commands.iter().map(|&command| command.to_owned()).collect(),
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
        let primary = "rift config set languages.typescript.lsp.package_manager npm";
        let root_command = "rift config set profiles.docs.root docs";
        let profile = "rift config set profiles.docs.languages.typescript.lsp.package_manager bun";
        let output = render_items(
            root.path(),
            vec![
                missing(
                    "typescript",
                    ".",
                    "main.ts",
                    "npm install --ignore-scripts --save-dev typescript-language-server typescript",
                    &[primary],
                ),
                missing(
                    "typescript",
                    "docs",
                    "docs/page.ts",
                    "bun add --ignore-scripts --cwd docs --dev typescript-language-server typescript",
                    &[root_command, profile],
                ),
            ],
        )?;
        assert_eq!(
            output
                .split_once("💡 Config recommendations:\n")
                .expect("commands")
                .1,
            format!(
                "typescript:\n    server: typescript-language-server (roots: ., docs)\n    npm install --ignore-scripts --save-dev typescript-language-server typescript\n    bun add --ignore-scripts --cwd docs --dev typescript-language-server typescript\n    {primary}\n    {root_command}\n    {profile}\n    scope: local:docs (primary source excludes this project folder; roots: docs)\n"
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
        let output = recommend(root.path())?;
        assert_eq!(output.items.len(), 1);
        let item = &output.items[0];
        assert_eq!(
            (&*item.language, &*item.root, &*item.origin),
            ("rust", ".", "crates/app/lib.rs")
        );
        assert!(matches!(item.status, LspRecommendationStatus::Configured));
        assert_eq!(
            table_rows(&output.text()?),
            ["rust . crates/app/lib.rs configured"]
        );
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
        let output = recommend(root.path())?;
        assert_eq!(
            identities(&output),
            vec![("typescript", "."), ("typescript:tsx", "docs")]
        );
        assert!(
            output
                .items
                .iter()
                .any(|item| item.origin == "docs/page.tsx")
        );
        std::fs::write(
            root.path().join("rift.toml"),
            "[languages.typescript]\nenabled = false\n",
        )?;
        let output = recommend(root.path())?;
        assert_eq!(identities(&output), vec![("typescript:tsx", "docs")]);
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
        let output = recommend(root.path())?.text()?;
        assert_eq!(table_rows(&output), ["rust . main.rs configured"]);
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
        let output = recommend(root.path())?;
        assert_eq!(
            identities(&output),
            vec![("typescript", "."), ("typescript", "docs")]
        );
        assert!(
            output
                .items
                .iter()
                .all(|item| !matches!(item.status, LspRecommendationStatus::Overlapping))
        );
        std::fs::write(
            root.path().join("docs/rift.toml"),
            "[languages.typescript]\nenabled = false\n",
        )?;
        let output = recommend(root.path())?;
        assert_eq!(identities(&output), vec![("typescript", ".")]);
        Ok(())
    }

    /// A new profile shared by two languages prints its root command once, and applying the
    /// commands keeps both languages.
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
        let output = recommend(root.path())?.text()?;
        let commands: Vec<_> = output
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("rift config set profiles."))
            .collect();
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.starts_with("rift config set profiles.docs.root "))
                .count(),
            1,
            "{output}"
        );
        assert_eq!(commands.len(), 3, "{output}");
        assert!(
            output.contains("command listed above (roots: docs)"),
            "{output}"
        );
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

    /// A project folder outside the plain set prints the setting lines and no command.
    #[test]
    fn test_hostile_project_folder_prints_settings_and_no_command()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("main.py"), "answer = 1\n")?;
        let output = render_items(
            root.path(),
            vec![rift_server::LspRecommendation {
                language: "python".to_owned(),
                root: "a&b".to_owned(),
                origin: "main.py".to_owned(),
                settings: vec![
                    r#""languages.python.lsp.embedded" = "ty" in project folder "a&b\nc""#
                        .to_owned(),
                ],
                status: LspRecommendationStatus::Embedded {
                    engine: EmbeddedEngine::Ty,
                    commands: Vec::new(),
                    scope: SearchScope::Local,
                },
            }],
        )?;
        assert!(output.contains("set in rift.toml: "), "{output}");
        assert!(!output.contains("rift config set"), "{output}");
        Ok(())
    }

    /// The embedded engine recommendation prints the engine, not an executable to install,
    /// and its command writes `lsp.embedded` through `rift config set`. Regression for
    /// "executable unavailable: ty; install it" beside the engine this build embeds.
    #[test]
    fn test_embedded_engine_recommendation_applies_without_an_executable()
    -> Result<(), Box<dyn std::error::Error>> {
        use clap::Parser as _;
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("main.py"), "answer = 1\n")?;
        let command = "rift config set languages.python.lsp.embedded ty";
        let output = render_items(
            root.path(),
            vec![rift_server::LspRecommendation {
                language: "python".to_owned(),
                root: ".".to_owned(),
                origin: "main.py".to_owned(),
                settings: Vec::new(),
                status: LspRecommendationStatus::Embedded {
                    engine: EmbeddedEngine::Ty,
                    commands: vec![command.to_owned()],
                    scope: SearchScope::Local,
                },
            }],
        )?;
        assert_eq!(
            output
                .split_once("💡 Config recommendations:\n")
                .expect("commands")
                .1,
            format!("python:\n    server: ty (roots: .)\n    {command}\n")
        );
        assert!(!output.contains("unavailable"), "{output}");
        let cli = crate::Cli::try_parse_from(command.split(' '))?;
        let Some(crate::CliCommand::Config { command }) = cli.command else {
            panic!("config set command expected");
        };
        super::super::change(&command, root.path(), None, || {})?;
        let configured = rift_server::load_configuration(root.path())?;
        let Some(rift_protocol::configuration::LanguageLspConfiguration::Inline(lsp)) =
            &configured.languages["python"].lsp
        else {
            panic!("the command writes an inline lsp table");
        };
        assert_eq!(lsp.embedded, Some(EmbeddedEngine::Ty));
        let configured = recommend(root.path())?.text()?;
        assert_eq!(table_rows(&configured), ["python . main.py configured"]);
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
            super::super::change(&command, root.path(), None, || {}).is_err(),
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
        super::super::change(&command, root.path(), None, || {})?;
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
        let output = recommend(root.path())?.text()?;
        assert!(!output.contains("rift config set"), "{output}");
        let setting = output
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("set in rift.toml: "))
            .ok_or("project recommendation missing")?;
        assert!(setting.contains("registered workspace"), "{setting}");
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
        let recommendations = recommend(root.path())?;
        for expected in [
            SearchScope::NamedLocal {
                name: "docs".to_owned(),
            },
            SearchScope::ProfileLocal {
                name: "docs".to_owned(),
            },
        ] {
            assert!(recommendations.items.iter().any(|item| matches!(&item.status, LspRecommendationStatus::Available { scope, .. } if scope == &expected)));
        }
        let output = recommendations.text()?;
        assert_eq!(
            output
                .lines()
                .filter(|line| line.trim_start().starts_with("scope:"))
                .collect::<Vec<_>>(),
            [
                format!(
                    "    scope: local@docs (roots: {})",
                    std::fs::canonicalize(&registered)?.display()
                ),
                "    scope: local:docs (primary source excludes this project folder; roots: docs)"
                    .to_owned(),
            ]
        );
        assert!(!output.contains("--path"), "{output}");
        let setting = output
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("set in rift.toml: "))
            .ok_or("project recommendation missing")?;
        assert!(setting.contains("in project folder"), "{setting}");
        assert!(!setting.contains("&&"), "{setting}");
        assert_eq!(std::fs::read_to_string(primary_path)?, original);
        assert!(!profile.join("rift.toml").exists());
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
        std::fs::write(registered.join("rift.toml"), "[server]\nport = 65536\n")?;
        std::fs::write(
            root.path().join("rift.toml"),
            "[projects]\napp = 'app'\n[source]\nexclude = ['app/**']\n",
        )?;
        assert_eq!(refused_location(root.path())?, "app/rift.toml:2:8");
        Ok(())
    }
}
