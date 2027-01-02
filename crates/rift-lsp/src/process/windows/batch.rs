//! Batch launchers use cmd.exe while retaining creation-time Job assignment.

use crate::process::batch_path::{in_path, script_in_path};
use crate::session::EngineLaunch;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use windows_spawn::{Child, Command, SpawnOptions};

/// Resolve a bare script only once the caller supplies the child's working directory.
pub(super) struct Launcher<'a> {
    launch: &'a EngineLaunch,
    current: PathBuf,
    environment: Option<&'a BTreeMap<String, String>>,
}

pub(super) fn command(launch: &EngineLaunch) -> io::Result<Launcher<'_>> {
    Ok(Launcher {
        launch,
        current: std::env::current_dir()?,
        environment: None,
    })
}

impl<'a> Launcher<'a> {
    pub(super) fn envs(mut self, environment: &'a BTreeMap<String, String>) -> Self {
        self.environment = Some(environment);
        self
    }

    pub(super) fn current_dir(self, root: &Path) -> EngineCommand {
        EngineCommand(
            resolve(self.launch, root, &self.current).map(|mut command| {
                command
                    .envs(self.environment.into_iter().flatten())
                    .current_dir(root);
                command
            }),
        )
    }
}

/// Keep a lookup error until spawn, before any pipe can reach a child.
pub(super) struct EngineCommand(io::Result<Command>);

impl EngineCommand {
    pub(super) fn stdin(mut self, file: File) -> Self {
        if let Ok(command) = &mut self.0 {
            command.stdin(file);
        }
        self
    }

    pub(super) fn stdout(mut self, file: File) -> Self {
        if let Ok(command) = &mut self.0 {
            command.stdout(file);
        }
        self
    }

    pub(super) fn stderr(mut self, file: File) -> Self {
        if let Ok(command) = &mut self.0 {
            command.stderr(file);
        }
        self
    }

    pub(super) fn spawn_with(self, options: SpawnOptions<'_>) -> io::Result<Child> {
        self.0?.spawn_with(options)
    }
}

fn resolve(launch: &EngineLaunch, root: &Path, current: &Path) -> io::Result<Command> {
    let Some(script) = script(launch, root, current)? else {
        let mut command = Command::new(&launch.program);
        command.args(&launch.arguments);
        return Ok(command);
    };
    let arguments = command_line(&script, &launch.arguments)?;
    let shell = launch_variable(launch, "COMSPEC")
        .or_else(|| std::env::var_os("COMSPEC"))
        .unwrap_or_else(|| OsString::from("cmd.exe"));
    let mut command = Command::new(shell);
    command.raw_arg(arguments);
    Ok(command)
}

/// The value the engine sees: of two spellings of one name the last is set last.
fn launch_variable(launch: &EngineLaunch, wanted: &str) -> Option<OsString> {
    launch
        .environment
        .iter()
        .rfind(|(name, _)| name.eq_ignore_ascii_case(wanted))
        .map(|(_, value)| OsString::from(value))
}

/// The script to run, or nothing when the program is no script. A name without a folder is
/// searched here: cmd.exe would first take a file of that name from the workspace. A name
/// without an ending means a script when PATH holds one and no .exe of that name.
fn script(launch: &EngineLaunch, root: &Path, current: &Path) -> io::Result<Option<String>> {
    let program = &launch.program;
    let name = Path::new(program);
    let batch = name
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    if name.file_name() != Some(name.as_os_str()) {
        return Ok(batch.then(|| program.clone()));
    }
    let paths = [launch_variable(launch, "PATH"), std::env::var_os("PATH")];
    if !batch
        && (program.contains('.') || in_path(&paths, &format!("{program}.exe"), &[]).is_some())
    {
        return Ok(None);
    }
    let excluded = [root.canonicalize()?, current.canonicalize()?];
    let found = if batch {
        let found = in_path(&paths, program, &excluded).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("program not found: {program:?}"),
            )
        })?;
        Some(found)
    } else {
        script_in_path(&paths, program, &excluded)
    };
    found
        .map(|file| file.into_os_string().into_string())
        .transpose()
        .map_err(|_| refusal(program))
}

fn refusal(program: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("cannot safely quote batch language server {program:?}"),
    )
}

fn command_line(program: &str, arguments: &[String]) -> io::Result<String> {
    // A script name is quoted, but unlike an argument cannot use the percent
    // escape: cmd.exe must locate that exact file before expanding arguments.
    if program.contains(['\0', '\r', '\n', '"', '%']) || program.ends_with('\\') {
        return Err(refusal(program));
    }
    let mut line = format!("/e:ON /v:OFF /d /c \"\"{program}\"");
    for argument in arguments {
        if argument.contains(['\0', '\r', '\n']) {
            return Err(refusal(program));
        }
        line.push(' ');
        append_argument(&mut line, argument);
    }
    line.push('"');
    Ok(line)
}

// Matches std's append_bat_arg for UTF-8 arguments. Extension expansion is on;
// delayed expansion and AutoRun are off in the enclosing cmd.exe invocation.
fn append_argument(line: &mut String, argument: &str) {
    let quote = argument.is_empty()
        || argument.ends_with('\\')
        || argument.chars().any(|c| {
            c.is_control()
                || (c.is_ascii() && !(c.is_ascii_alphanumeric() || r"#$*+-./:?@\_".contains(c)))
        });
    if quote {
        line.push('"');
    }
    let mut backslashes = 0;
    for c in argument.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            if c == '"' {
                line.extend(std::iter::repeat_n('\\', backslashes));
                line.push('"');
            } else if c == '%' {
                line.push_str("%%cd:~,");
            }
            backslashes = 0;
        }
        line.push(c);
    }
    if quote {
        line.extend(std::iter::repeat_n('\\', backslashes));
        line.push('"');
    }
}

#[cfg(test)]
mod tests {
    use super::{append_argument, command_line, in_path, script};
    use crate::session::EngineLaunch;
    use std::collections::BTreeMap;
    use std::io::ErrorKind;
    use std::path::Path;
    use std::time::Duration;

    fn launch(program: &str, path: &str) -> EngineLaunch {
        EngineLaunch {
            program: program.to_owned(),
            arguments: Vec::new(),
            environment: BTreeMap::from([("Path".to_owned(), path.to_owned())]),
            initialization_options: None,
            startup_timeout: Duration::ZERO,
            request_timeout: Duration::ZERO,
            settle_delay: Duration::ZERO,
            stderr_capture_bytes: 0,
        }
    }

    #[test]
    fn both_paths_exclude_absolute_workspace_and_current_folder_for_scripts() {
        let folders = tempfile::tempdir().expect("folders");
        let root = folders.path().join("project");
        let current = folders.path().join("current");
        let tools = folders.path().join("tools");
        let file = "rift-test-installed.cmd";
        for folder in [&root, &current, &tools] {
            std::fs::create_dir(folder).expect("folder");
            std::fs::write(folder.join(file), "").expect("script");
        }
        let excluded = [
            root.canonicalize().expect("root"),
            current.canonicalize().expect("current"),
        ];
        let path = std::env::join_paths([tools.join("..").join("project"), current.clone()])
            .expect("path");
        let safe = Some(tools.clone().into_os_string());
        for paths in [[Some(path.clone()), safe], [None, Some(path.clone())]] {
            let expected = paths[0].is_some().then(|| tools.join(file));
            assert_eq!(in_path(&paths, file, &excluded), expected);
        }
        let lookup = launch("rift-test-installed", path.to_str().expect("path"));
        assert_eq!(script(&lookup, &root, &current).expect("bare name"), None);
        let explicit = launch(file, path.to_str().expect("path"));
        let error = script(&explicit, &root, &current).expect_err("no safe script");
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn launcher_checks_the_child_directory_before_passing_a_script_to_cmd() {
        let project = tempfile::tempdir().expect("project");
        let file = "rift-test-project.cmd";
        std::fs::write(project.path().join(file), "").expect("script");
        let launch = launch(file, project.path().to_str().expect("path"));
        let prepared = super::command(&launch)
            .expect("launcher")
            .envs(&launch.environment)
            .current_dir(project.path());
        assert_eq!(
            prepared.0.expect_err("workspace script").kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn script_names_are_searched_in_absolute_path_entries_only() {
        let current = Path::new(".");
        let paths = |path: &str| [Some(path.into()), std::env::var_os("PATH")];
        // Cargo.toml and src/lib.rs exist relative to the folder this test runs in.
        for (file, path) in [
            ("Cargo.toml", ""),
            ("Cargo.toml", ".;;\"\""),
            ("lib.rs", "src"),
            ("lib.rs", "\"src\""),
        ] {
            assert_eq!(in_path(&paths(path), file, &[]), None, "{path:?}");
        }
        let workspace = tempfile::tempdir().expect("workspace");
        let folder = workspace.path().join("one;two");
        std::fs::create_dir(&folder).expect("quoted folder");
        let path = format!("src;\"{}\"", folder.display());
        let error =
            script(&launch("engine.cmd", &path), workspace.path(), current).expect_err("no script");
        assert_eq!(error.kind(), ErrorKind::NotFound);
        let file = folder.join("engine.cmd");
        std::fs::write(&file, "").expect("script");
        let found =
            script(&launch("engine.cmd", &path), workspace.path(), current).expect("quoted entry");
        assert_eq!(found.as_deref().map(Path::new), Some(&*file));
        // The system's cmd.exe stands in Rift's own PATH, which is read last.
        let file = folder.join("cmd.exe");
        let system = in_path(&paths(&path), "cmd.exe", &[]).expect("Rift's own PATH");
        assert_ne!(system, file);
        std::fs::write(&file, "").expect("program");
        assert_eq!(in_path(&paths(&path), "cmd.exe", &[]), Some(file));
        let given = script(&launch("bin/engine.cmd", &path), workspace.path(), current)
            .expect("name with a folder");
        assert_eq!(given.as_deref(), Some("bin/engine.cmd"));
    }

    #[test]
    fn name_without_an_ending_starts_the_script_unless_an_exe_exists() {
        let folder = tempfile::tempdir().expect("folder");
        let file = folder.path().join("rift-test-engine.cmd");
        std::fs::write(&file, "").expect("script");
        let later = tempfile::tempdir().expect("later folder");
        std::fs::write(later.path().join("rift-test-engine.bat"), "").expect("later script");
        let path = std::env::join_paths([folder.path(), later.path()]).expect("search path");
        let launch = launch("rift-test-engine", path.to_str().expect("folder names"));
        let current = Path::new(".");
        let found = script(&launch, current, current).expect("installed script");
        assert_eq!(found.as_deref().map(Path::new), Some(&*file));
        std::fs::write(file.with_extension("exe"), "").expect("program");
        assert_eq!(
            script(&launch, current, current).expect("installed program"),
            None
        );
    }

    #[test]
    fn batch_arguments_follow_standard_library_quoting() {
        for (argument, expected) in [
            ("", "\"\""),
            ("--stdio", "--stdio"),
            ("two words", "\"two words\""),
            ("x&y|z", "\"x&y|z\""),
            ("x\\", "\"x\\\\\""),
            ("x\\\"y", "\"x\\\\\"\"y\""),
            ("%PATH%!", "\"%%cd:~,%PATH%%cd:~,%!\""),
            ("λ", "λ"),
        ] {
            let mut line = String::new();
            append_argument(&mut line, argument);
            assert_eq!(line, expected, "{argument:?}");
        }
        assert_eq!(
            command_line("engine shim.cmd", &["--stdio".to_owned()]).expect("batch line"),
            "/e:ON /v:OFF /d /c \"\"engine shim.cmd\" --stdio\""
        );
    }

    #[test]
    fn unsafe_batch_arguments_refuse_and_name_the_program() {
        for argument in ["line\nfeed", "carriage\rreturn", "nul\0byte"] {
            let error = command_line("engine.cmd", &[argument.to_owned()]).expect_err("refused");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("engine.cmd"));
        }
        for program in ["bad\".cmd", "%PATH%.cmd", "bad\n.cmd", "bad\0.cmd", "bad\\"] {
            assert!(command_line(program, &[]).is_err());
        }
    }
}
