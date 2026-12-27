//! Installed language servers in package manager layouts.

use rift_protocol::language::ShippedLanguage;
use std::ffi::OsStr;
use std::io::Read as _;
use std::path::Path;

use rift_dependency::{ContextInputs, ToolchainCommand};
use rift_protocol::configuration::{CONFIGURATION_FILE_BYTES_MAX, CommandInput, LspPackageManager};
use rift_protocol::dependencies::DependenciesConfiguration;

/// Installed executable selected without starting a process or installing a package.
/// Local executables precede PATH. The fixed candidate list bounds each resolution.
pub(crate) fn installed_command(
    manager: LspPackageManager,
    root: &Path,
    search: Option<&OsStr>,
) -> Option<CommandInput> {
    if manager == LspPackageManager::Cargo
        && let Some(command) = cargo_command(root, search)
    {
        return Some(command);
    }
    if matches!(manager, LspPackageManager::Bun | LspPackageManager::Npm) {
        let native = native_typescript_program(std::env::consts::OS, std::env::consts::ARCH);
        if which::which_in(&native, None::<&OsStr>, root).is_ok() {
            return Some(CommandInput::ProgramAndArguments(vec![
                native,
                "--lsp".to_owned(),
                "--stdio".to_owned(),
            ]));
        }
    }
    let candidates = candidates(manager);
    for candidate in candidates {
        if let Some(local) = candidate.local
            && which::which_in(local, None::<&OsStr>, root).is_ok()
        {
            return Some(candidate.command(local));
        }
    }
    for candidate in candidates {
        if which::which_in(candidate.program, search, root).is_ok() {
            return Some(candidate.command(candidate.program));
        }
    }
    None
}

/// Installed server eligible for a recommendation. A pinned Cargo toolchain must
/// answer its sysroot and contain rust-analyzer; a rustup proxy must have the component.
/// The shared dependency runner bounds the single probe, honors static resolution,
/// and starts no language server.
pub(crate) fn recommended_command(
    manager: LspPackageManager,
    root: &Path,
    search: Option<&OsStr>,
    dependencies: &DependenciesConfiguration,
) -> Option<CommandInput> {
    let command = installed_command(manager, root, search)?;
    if manager == LspPackageManager::Cargo
        && (command.program() == "rustup" || rust_analyzer_is_rustup_proxy(root, search))
    {
        let mut inputs = crate::dependency::FilesystemInputs::new(
            crate::dependency::ResolutionPolicy::from(dependencies),
        )
        .with_search_path(search);
        installed_cargo_server(&command, root, &mut inputs)?;
    }
    Some(command)
}

fn rust_analyzer_is_rustup_proxy(root: &Path, search: Option<&OsStr>) -> bool {
    let Ok(analyzer) = which::which_in("rust-analyzer", search, root) else {
        return false;
    };
    let Ok(rustup) = which::which_in("rustup", search, root) else {
        return false;
    };
    same_file::is_same_file(analyzer, rustup).unwrap_or(false)
}

fn installed_cargo_server(
    command: &CommandInput,
    root: &Path,
    inputs: &mut dyn ContextInputs,
) -> Option<()> {
    let pinned = command.program() == "rustup";
    let arguments = if pinned {
        vec![
            "run".to_owned(),
            command.arguments().get(1)?.clone(),
            "rustc".to_owned(),
            "--print".to_owned(),
            "sysroot".to_owned(),
        ]
    } else {
        vec!["which".to_owned(), "rust-analyzer".to_owned()]
    };
    // A pinned toolchain is named in the arguments, so the probe needs nothing from the
    // project and starts outside it: a version file there can't choose the `rustup` that runs.
    let working_directory = if pinned {
        root.ancestors().last().unwrap_or(root)
    } else {
        if let Err(reason) = rift_dependency::refuse_project_toolchain("rustup", root, inputs) {
            rift_tracing::debug!(component = "server", %reason, "no Rust server recommended");
            return None;
        }
        root
    };
    let probe = ToolchainCommand {
        program: "rustup",
        arguments,
        working_directory: working_directory.to_path_buf(),
        environment: vec![("RUSTUP_AUTO_INSTALL", "0"), ("MISE_AUTO_INSTALL", "0")],
        environment_removed: if pinned {
            vec!["RUSTUP_TOOLCHAIN"]
        } else {
            Vec::new()
        },
    };
    let output = inputs.run(&probe).ok()?;
    if !output.succeeded() {
        return None;
    }
    if !pinned {
        return Some(());
    }
    let sysroot = output.stdout.lines().next()?;
    let executable = Path::new(sysroot).join("bin").join(if cfg!(windows) {
        "rust-analyzer.exe"
    } else {
        "rust-analyzer"
    });
    which::which_in(executable, None::<&OsStr>, root).ok()?;
    Some(())
}

/// Manager declared by an exact language's project. A packageManager declaration
/// precedes lockfiles; a package.json without a Bun lockfile uses npm.
pub(crate) fn detect(language: &str, root: &Path) -> Option<LspPackageManager> {
    match ShippedLanguage::from_identity_segment(language) {
        Some(ShippedLanguage::Rust) => Some(LspPackageManager::Cargo),
        Some(ShippedLanguage::Python) => Some(LspPackageManager::Uv),
        Some(shipped) if shipped.is_ecmascript() => {
            let declared = read_text(&root.join("package.json"))
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .and_then(|package| package.get("packageManager")?.as_str().map(str::to_owned));
            match declared
                .as_deref()
                .and_then(|value| value.split('@').next())
            {
                Some("bun") => Some(LspPackageManager::Bun),
                Some("npm") => Some(LspPackageManager::Npm),
                Some(_) => None,
                _ if root.join("bun.lock").is_file() || root.join("bun.lockb").is_file() => {
                    Some(LspPackageManager::Bun)
                }
                _ => Some(LspPackageManager::Npm),
            }
        }
        _ => None,
    }
}

fn read_text(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(CONFIGURATION_FILE_BYTES_MAX + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > CONFIGURATION_FILE_BYTES_MAX {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Longest toolchain name read from a repository's toolchain file.
const TOOLCHAIN_NAME_BYTES_MAX: usize = 64;

/// The toolchain channel pinned for `root` by the nearest `rust-toolchain.toml` or
/// `rust-toolchain`, read with dependency discovery's toolchain file parser. At most the
/// configuration parent bound is inspected; a deeper pin is not selected. The file is
/// repository content, so the nearest channel counts only as a toolchain name (see
/// [`is_toolchain_name`]); any other value selects the default toolchain.
pub(crate) fn rust_toolchain_channel(root: &Path) -> Option<String> {
    root.ancestors()
        .take(crate::configuration::CONFIGURATION_PARENTS_MAX)
        .find_map(|directory| {
            [("rust-toolchain.toml", false), ("rust-toolchain", true)]
                .iter()
                .find_map(|(file, legacy)| {
                    rift_dependency::rust_toolchain_channel(
                        &read_text(&directory.join(file))?,
                        *legacy,
                    )
                })
        })
        .filter(|channel| is_toolchain_name(channel))
}

/// A rustup toolchain name: 1 to 64 ASCII letters, digits, `.`, `_` or `-`, the first a
/// letter or digit. It refuses a path, an option, whitespace and control characters, so the
/// name stays one plain argument of `rustup run` and of the recommended install.
fn is_toolchain_name(channel: &str) -> bool {
    channel.len() <= TOOLCHAIN_NAME_BYTES_MAX
        && channel.starts_with(|first: char| first.is_ascii_alphanumeric())
        && channel
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// rustup run without --install selects the pinned toolchain without inheriting
/// `RUSTUP_TOOLCHAIN` or downloading it.
fn cargo_command(root: &Path, search: Option<&OsStr>) -> Option<CommandInput> {
    which::which_in("rustup", search, root).ok()?;
    let channel = rust_toolchain_channel(root)?;
    Some(CommandInput::ProgramAndArguments(vec![
        "rustup".to_owned(),
        "run".to_owned(),
        channel,
        "rust-analyzer".to_owned(),
    ]))
}

/// Mirrors the installed TypeScript getExePath.js platform package selection.
fn native_typescript_program(platform: &str, architecture: &str) -> String {
    let windows = platform == "windows";
    let platform = match platform {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let architecture = match architecture {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        "powerpc64" => "ppc64",
        other => other,
    };
    let suffix = if windows { ".exe" } else { "" };
    format!("node_modules/@typescript/typescript-{platform}-{architecture}/lib/tsc{suffix}")
}

struct Candidate {
    program: &'static str,
    local: Option<&'static str>,
    arguments: &'static [&'static str],
}

impl Candidate {
    fn command(&self, program: &str) -> CommandInput {
        CommandInput::ProgramAndArguments(
            std::iter::once(program.to_owned())
                .chain(self.arguments.iter().map(|argument| (*argument).to_owned()))
                .collect(),
        )
    }
}

fn candidates(manager: LspPackageManager) -> &'static [Candidate] {
    const CARGO: &[Candidate] = &[Candidate {
        program: "rust-analyzer",
        local: None,
        arguments: &[],
    }];
    const SYNTAX_ELEMENT: &[Candidate] = &[Candidate {
        program: "typescript-language-server",
        local: Some(if cfg!(windows) {
            "node_modules/.bin/typescript-language-server.cmd"
        } else {
            "node_modules/.bin/typescript-language-server"
        }),
        arguments: &["--stdio"],
    }];
    const UV: &[Candidate] = &[
        Candidate {
            program: "ty",
            local: Some(if cfg!(windows) {
                ".venv/Scripts/ty.exe"
            } else {
                ".venv/bin/ty"
            }),
            arguments: &["server"],
        },
        Candidate {
            program: "pyright-langserver",
            local: Some(if cfg!(windows) {
                ".venv/Scripts/pyright-langserver.exe"
            } else {
                ".venv/bin/pyright-langserver"
            }),
            arguments: &["--stdio"],
        },
    ];
    match manager {
        LspPackageManager::Cargo => CARGO,
        LspPackageManager::Bun | LspPackageManager::Npm => SYNTAX_ELEMENT,
        LspPackageManager::Uv => UV,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn install(root: &Path, relative: &str) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().ok_or("executable has no parent")?)?;
        std::fs::write(&file, "#!/bin/sh\nexit 87\n")?;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn local_servers_precede_path_without_starting_them() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        install(root.path(), "node_modules/.bin/typescript-language-server")?;
        install(root.path(), "bin/typescript-language-server")?;
        let search = root.path().join("bin");
        for manager in [LspPackageManager::Bun, LspPackageManager::Npm] {
            let command = installed_command(manager, root.path(), Some(search.as_os_str()))
                .ok_or("missing server")?;
            assert_eq!(
                command.program(),
                "node_modules/.bin/typescript-language-server"
            );
            assert_eq!(command.arguments(), ["--stdio"]);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn uv_uses_installed_ty_then_pyright_then_path() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let search = root.path().join("bin");
        install(root.path(), "bin/ty")?;
        install(root.path(), ".venv/bin/pyright-langserver")?;
        let command =
            installed_command(LspPackageManager::Uv, root.path(), Some(search.as_os_str()))
                .ok_or("missing pyright")?;
        assert_eq!(command.program(), ".venv/bin/pyright-langserver");
        assert_eq!(command.arguments(), ["--stdio"]);
        install(root.path(), ".venv/bin/ty")?;
        let command =
            installed_command(LspPackageManager::Uv, root.path(), Some(search.as_os_str()))
                .ok_or("missing ty")?;
        assert_eq!(command.program(), ".venv/bin/ty");
        assert_eq!(command.arguments(), ["server"]);
        std::fs::remove_file(root.path().join(".venv/bin/ty"))?;
        std::fs::remove_file(root.path().join(".venv/bin/pyright-langserver"))?;
        let command =
            installed_command(LspPackageManager::Uv, root.path(), Some(search.as_os_str()))
                .ok_or("missing PATH ty")?;
        assert_eq!(command.program(), "ty");
        assert_eq!(command.arguments(), ["server"]);
        std::fs::remove_file(search.join("ty"))?;
        install(root.path(), "bin/pyright-langserver")?;
        let command =
            installed_command(LspPackageManager::Uv, root.path(), Some(search.as_os_str()))
                .ok_or("missing PATH pyright")?;
        assert_eq!(command.program(), "pyright-langserver");
        assert_eq!(command.arguments(), ["--stdio"]);
        Ok(())
    }

    #[test]
    fn missing_servers_have_no_command() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for manager in [
            LspPackageManager::Cargo,
            LspPackageManager::Bun,
            LspPackageManager::Npm,
            LspPackageManager::Uv,
        ] {
            assert!(installed_command(manager, root.path(), Some(OsStr::new(""))).is_none());
        }
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn native_typescript_precedes_javascript_server() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        install(root.path(), "node_modules/.bin/typescript-language-server")?;
        let native = native_typescript_program(std::env::consts::OS, std::env::consts::ARCH);
        install(root.path(), &native)?;
        for manager in [LspPackageManager::Bun, LspPackageManager::Npm] {
            let command = installed_command(manager, root.path(), Some(OsStr::new("")))
                .ok_or("missing native server")?;
            assert_eq!(command.program(), native);
            assert_eq!(command.arguments(), ["--lsp", "--stdio"]);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cargo_preserves_exact_toolchain_channel_without_running_rustup()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        install(root.path(), "bin/rustup")?;
        let search = root.path().join("bin");
        std::fs::write(
            root.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = 'nightly-2026-10-20'\n",
        )?;
        let command = installed_command(
            LspPackageManager::Cargo,
            root.path(),
            Some(search.as_os_str()),
        )
        .ok_or("missing rustup")?;
        assert_eq!(command.program(), "rustup");
        assert_eq!(
            command.arguments(),
            ["run", "nightly-2026-10-20", "rust-analyzer"]
        );
        Ok(())
    }

    /// A toolchain file is repository content: only a toolchain name is a pin, in the TOML
    /// and the legacy form alike, and anything else selects the default toolchain.
    #[test]
    fn toolchain_files_pin_only_toolchain_names() -> Result<(), Box<dyn std::error::Error>> {
        let long = "a".repeat(TOOLCHAIN_NAME_BYTES_MAX + 1);
        let table: [(&str, Option<&str>); 12] = [
            ("/abs/dir", None),
            ("--install", None),
            ("a b", None),
            ("x\ny", None),
            ("", None),
            ("..", None),
            (&long, None),
            ("stable'", None),
            ("stable", Some("stable")),
            ("1.85.0", Some("1.85.0")),
            ("nightly-2026-01-01", Some("nightly-2026-01-01")),
            (
                "stable-x86_64-unknown-linux-gnu",
                Some("stable-x86_64-unknown-linux-gnu"),
            ),
        ];
        let mut toml = Vec::new();
        let mut legacy = Vec::new();
        for (value, _) in table {
            let root = tempfile::tempdir()?;
            let escaped = value.replace('\\', "\\\\").replace('\n', "\\n");
            std::fs::write(
                root.path().join("rust-toolchain.toml"),
                format!("[toolchain]\nchannel = \"{escaped}\"\n"),
            )?;
            toml.push((value, rust_toolchain_channel(root.path())));
            if !value.contains('\n') {
                let root = tempfile::tempdir()?;
                std::fs::write(root.path().join("rust-toolchain"), format!("{value}\n"))?;
                legacy.push((value, rust_toolchain_channel(root.path())));
            }
        }
        let expected: Vec<_> = table
            .iter()
            .map(|(value, channel)| (*value, channel.map(str::to_owned)))
            .collect();
        assert_eq!(toml, expected);
        let expected: Vec<_> = expected
            .into_iter()
            .filter(|(value, _)| !value.contains('\n'))
            .collect();
        assert_eq!(legacy, expected);
        Ok(())
    }

    /// A hostile pin never reaches `rustup run`: the Rust server is then the one on PATH.
    #[cfg(unix)]
    #[test]
    fn cargo_ignores_a_pin_that_is_not_a_toolchain_name() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        install(root.path(), "bin/rustup")?;
        install(root.path(), "bin/rust-analyzer")?;
        let search = root.path().join("bin");
        for channel in ["/abs/dir", "--install"] {
            std::fs::write(
                root.path().join("rust-toolchain.toml"),
                format!("[toolchain]\nchannel = '{channel}'\n"),
            )?;
            let command = installed_command(
                LspPackageManager::Cargo,
                root.path(),
                Some(search.as_os_str()),
            )
            .ok_or("missing rust-analyzer")?;
            assert_eq!(command.program(), "rust-analyzer");
            assert!(command.arguments().is_empty());
        }
        Ok(())
    }

    #[test]
    fn declared_syntax_element_manager_precedes_lockfiles() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        assert_eq!(detect("rust", root.path()), Some(LspPackageManager::Cargo));
        assert_eq!(detect("python", root.path()), Some(LspPackageManager::Uv));
        assert_eq!(detect("go", root.path()), None);
        assert_eq!(
            detect("typescript", root.path()),
            Some(LspPackageManager::Npm)
        );
        std::fs::write(root.path().join("bun.lockb"), "lock")?;
        assert_eq!(
            detect("typescript:tsx", root.path()),
            Some(LspPackageManager::Bun)
        );
        std::fs::write(
            root.path().join("package.json"),
            r#"{"packageManager":"npm@11.0.0"}"#,
        )?;
        assert_eq!(
            detect("javascript", root.path()),
            Some(LspPackageManager::Npm)
        );
        std::fs::write(
            root.path().join("package.json"),
            r#"{"packageManager":"bun@1.3.0"}"#,
        )?;
        assert_eq!(
            detect("javascript", root.path()),
            Some(LspPackageManager::Bun)
        );
        std::fs::write(
            root.path().join("package.json"),
            r#"{"packageManager":"pnpm@10.0.0"}"#,
        )?;
        assert_eq!(detect("javascript", root.path()), None);
        std::fs::write(root.path().join("package.json"), "{")?;
        assert_eq!(
            detect("javascript", root.path()),
            Some(LspPackageManager::Bun)
        );
        Ok(())
    }
    #[derive(Default)]
    struct CargoProbe {
        output: Option<rift_dependency::CommandOutput>,
        asked: Vec<ToolchainCommand>,
    }

    impl rift_dependency::StaticInputs for CargoProbe {
        fn read_file(&mut self, _path: &Path, _bytes_max: u64) -> rift_dependency::FileObservation {
            rift_dependency::FileObservation::Absent
        }
    }

    impl ContextInputs for CargoProbe {
        fn run(
            &mut self,
            command: &ToolchainCommand,
        ) -> Result<rift_dependency::CommandOutput, rift_dependency::CommandFailure> {
            self.asked.push(command.clone());
            self.output
                .clone()
                .ok_or_else(|| rift_dependency::CommandFailure {
                    program: command.program.to_owned(),
                    reason: "toolchain is not installed".to_owned(),
                })
        }
    }

    #[cfg(unix)]
    #[test]
    fn cargo_recommendations_require_server_in_the_selected_installed_toolchain()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let command = CommandInput::ProgramAndArguments(vec![
            "rustup".to_owned(),
            "run".to_owned(),
            "nightly-1900-01-01".to_owned(),
            "rust-analyzer".to_owned(),
        ]);
        let mut inputs = CargoProbe::default();
        assert!(installed_cargo_server(&command, root.path(), &mut inputs).is_none());
        assert_eq!(inputs.asked.len(), 1);
        assert_eq!(
            inputs.asked[0].arguments,
            ["run", "nightly-1900-01-01", "rustc", "--print", "sysroot"]
        );
        assert_eq!(
            Some(inputs.asked[0].working_directory.as_path()),
            root.path().ancestors().last()
        );
        assert!(
            !inputs.asked[0]
                .arguments
                .iter()
                .any(|argument| argument == "--install")
        );
        assert!(
            inputs.asked[0]
                .environment
                .contains(&("RUSTUP_AUTO_INSTALL", "0"))
        );
        inputs.output = Some(rift_dependency::CommandOutput {
            exit_code: Some(0),
            stdout: format!("{}\n", root.path().join("toolchain").display()),
            stderr: String::new(),
            stdout_truncated: false,
        });
        assert!(installed_cargo_server(&command, root.path(), &mut inputs).is_none());
        install(root.path(), "toolchain/bin/rust-analyzer")?;
        assert!(installed_cargo_server(&command, root.path(), &mut inputs).is_some());
        Ok(())
    }

    /// Without a pinned channel rustup is asked in the project, so nothing runs while a
    /// file there names a tool by its folder.
    #[cfg(unix)]
    #[test]
    fn an_unpinned_probe_runs_no_tool_a_project_names_by_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        for (file, text, runs) in [
            (".tool-versions", "rust path:./tools\n", false),
            (
                "rust-toolchain.toml",
                "[toolchain]\npath = './tools'\n",
                false,
            ),
            (".tool-versions", "rust 1.98.1\n", true),
        ] {
            let root = tempfile::tempdir()?;
            let search = root.path().join("bin");
            std::fs::create_dir(&search)?;
            let rustup = search.join("rustup");
            std::fs::write(&rustup, "#!/bin/sh\n: > probed\n")?;
            std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755))?;
            symlink("rustup", search.join("rust-analyzer"))?;
            std::fs::write(root.path().join(file), text)?;
            let recommended = recommended_command(
                LspPackageManager::Cargo,
                root.path(),
                Some(search.as_os_str()),
                &DependenciesConfiguration::default(),
            );
            assert_eq!(recommended.is_some(), runs, "{file}: {text}");
            assert_eq!(root.path().join("probed").exists(), runs, "{file}: {text}");
        }
        Ok(())
    }

    #[test]
    fn native_typescript_uses_platform_package_names() {
        for (platform, architecture, expected) in [
            (
                "macos",
                "aarch64",
                "node_modules/@typescript/typescript-darwin-arm64/lib/tsc",
            ),
            (
                "windows",
                "x86_64",
                "node_modules/@typescript/typescript-win32-x64/lib/tsc.exe",
            ),
            (
                "linux",
                "x86",
                "node_modules/@typescript/typescript-linux-ia32/lib/tsc",
            ),
            (
                "linux",
                "powerpc64",
                "node_modules/@typescript/typescript-linux-ppc64/lib/tsc",
            ),
            (
                "linux",
                "riscv64",
                "node_modules/@typescript/typescript-linux-riscv64/lib/tsc",
            ),
        ] {
            assert_eq!(native_typescript_program(platform, architecture), expected);
        }
    }

    #[test]
    fn manifest_reads_refuse_oversized_invalid_utf8_and_directory_inputs()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("package.json");
        let maximum = usize::try_from(CONFIGURATION_FILE_BYTES_MAX)?;
        std::fs::write(&path, vec![b' '; maximum])?;
        assert_eq!(read_text(&path).ok_or("accepted bound")?.len(), maximum);
        std::fs::write(&path, vec![b' '; maximum + 1])?;
        assert!(read_text(&path).is_none());
        std::fs::write(&path, [0xff])?;
        assert!(read_text(&path).is_none());
        assert!(read_text(root.path()).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn static_recommendations_never_run_a_pinned_toolchain()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        install(root.path(), "bin/rustup")?;
        std::fs::write(
            root.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel='nightly-1900-01-01'\n",
        )?;
        let search = root.path().join("bin");
        let dependencies = DependenciesConfiguration {
            resolution: rift_protocol::dependencies::DependencyResolution::Static,
            ..DependenciesConfiguration::default()
        };
        assert!(
            installed_command(
                LspPackageManager::Cargo,
                root.path(),
                Some(search.as_os_str())
            )
            .is_some()
        );
        assert!(
            recommended_command(
                LspPackageManager::Cargo,
                root.path(),
                Some(search.as_os_str()),
                &dependencies
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn cargo_recommendations_refuse_failed_truncated_and_empty_sysroot_answers()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let command = CommandInput::ProgramAndArguments(vec![
            "rustup".to_owned(),
            "run".to_owned(),
            "1.98".to_owned(),
            "rust-analyzer".to_owned(),
        ]);
        for (exit_code, stdout_truncated) in [
            (Some(1), false),
            (None, false),
            (Some(0), true),
            (Some(0), false),
        ] {
            let mut inputs = CargoProbe {
                output: Some(rift_dependency::CommandOutput {
                    exit_code,
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_truncated,
                }),
                ..CargoProbe::default()
            };
            assert!(installed_cargo_server(&command, root.path(), &mut inputs).is_none());
        }
        Ok(())
    }
}
