use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rift_collect::Error;
use rift_core::{FileDigest, FileIdentity, FileStat, SourceUnitId};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::process::Command;

use crate::read_bounded;

const GRADLE_TIMEOUT: Duration = Duration::from_secs(180);
const REPORT_BYTES_MAX: u64 = 8 << 20;
const BUILD_INPUTS_MAX: usize = 16_384;
const INIT_SCRIPT: &str = include_str!("gradle.init.gradle");

#[derive(Serialize, Deserialize)]
struct Export {
    root: PathBuf,
    sources: Vec<Source>,
    inputs: BTreeMap<PathBuf, Option<[u8; 32]>>,
    epoch: [u8; 32],
    revision: u64,
    report: serde_json::Value,
}

fn identity(path: &Path) -> Result<Option<[u8; 32]>, Error> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(
            FileDigest::of_identity(FileIdentity::Stat(FileStat::of(&metadata)))
                .as_bytes()
                .to_owned(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Source {
    unit: String,
    path: PathBuf,
    selected: bool,
}

#[derive(Default)]
pub(super) struct GradleSources(BTreeMap<SourceUnitId, Source>);

impl GradleSources {
    pub(super) fn add(&mut self, unit: SourceUnitId, path: PathBuf, selected: bool) {
        let source = Source {
            unit: unit.to_string(),
            path,
            selected,
        };
        self.0.insert(unit, source);
    }

    pub(super) async fn export(
        self,
        root: &Path,
        cache: &Path,
        context: FileDigest,
        arguments: &mut Vec<OsString>,
    ) -> Result<(TempDir, Vec<u8>), Error> {
        if arguments.iter().any(|argument| argument == "--jvm-context") {
            return Err(Error::Input(
                "--gradle-root supplies the Gradle context to the collector".into(),
            ));
        }
        let root = root.canonicalize()?;
        let inventory = self.0.into_values().collect::<Vec<_>>();
        let directory = tempfile::tempdir()?;
        let report = directory.path().join("context.json");
        let mut retained_path = cache.as_os_str().to_os_string();
        retained_path.push(".gradle.json");
        let retained_path = PathBuf::from(retained_path);
        let retained: Option<Export> = match read_bounded(&retained_path, REPORT_BYTES_MAX) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let reusable = retained.as_ref().filter(|previous| {
            previous.root == root
                && previous.sources == inventory
                && previous
                    .inputs
                    .iter()
                    .all(|(path, stat)| identity(path).is_ok_and(|current| current == *stat))
        });
        let revision = if let Some(previous) = reusable {
            serde_json::to_writer(File::create(&report)?, &previous.report)?;
            (previous.epoch, previous.revision)
        } else {
            let model = export_report(&root, directory.path(), &inventory, &report).await?;
            let paths: Vec<PathBuf> =
                serde_json::from_value(model.get("build_inputs").cloned().ok_or_else(|| {
                    Error::Input("Gradle export requires build input paths".into())
                })?)?;
            if paths.is_empty() || paths.len() > BUILD_INPUTS_MAX {
                return Err(Error::Input(
                    "Gradle build input path bound exceeded".into(),
                ));
            }
            let inputs = paths
                .into_iter()
                .map(|path| identity(&path).map(|stat| (path, stat)))
                .collect::<Result<_, _>>()?;
            let revision = retained
                .as_ref()
                .map_or(Some(1), |previous| previous.revision.checked_add(1))
                .ok_or_else(|| Error::Input("Gradle export revision exhausted".into()))?;
            let mut temporary = tempfile::NamedTempFile::new_in(crate::manifest_root(cache))?;
            let epoch = retained.as_ref().map_or_else(
                || {
                    temporary.as_file().metadata().map(|metadata| {
                        FileDigest::of_identity(FileIdentity::Stat(FileStat::of(&metadata)))
                            .as_bytes()
                            .to_owned()
                    })
                },
                |previous| Ok(previous.epoch),
            )?;
            let current = Export {
                root,
                sources: inventory,
                inputs,
                epoch,
                revision,
                report: model,
            };
            let bytes = serde_json::to_vec(&current)?;
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > REPORT_BYTES_MAX {
                return Err(Error::Input(
                    "retained Gradle export exceeds its byte bound".into(),
                ));
            }
            std::io::Write::write_all(temporary.as_file_mut(), &bytes)?;
            temporary
                .persist(&retained_path)
                .map_err(|error| error.error)?;
            (epoch, revision)
        };
        let mut selectors = context.as_bytes().to_vec();
        selectors.extend_from_slice(&revision.0);
        selectors.extend_from_slice(&revision.1.to_le_bytes());
        arguments.extend(["--jvm-context".into(), report.into_os_string()]);
        Ok((directory, selectors))
    }
}

async fn export_report(
    root: &Path,
    directory: &Path,
    inventory: &[Source],
    report: &Path,
) -> Result<serde_json::Value, Error> {
    let init = directory.join("rift.init.gradle");
    let sources = directory.join("sources.json");
    std::fs::write(&init, INIT_SCRIPT)?;
    serde_json::to_writer(File::create(&sources)?, inventory)?;

    let wrapper = if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    };
    let wrapper = root.join(wrapper);
    let mut command = Command::new(if wrapper.is_file() {
        wrapper.into_os_string()
    } else {
        "gradle".into()
    });
    command
        .current_dir(root)
        .args([
            "--no-daemon",
            "--console=plain",
            "-q",
            "-Dorg.gradle.configuration-cache=false",
            "-I",
        ])
        .arg(init)
        .arg(":riftCollectContext")
        .env("RIFT_GRADLE_SOURCES", sources)
        .env("RIFT_GRADLE_CONTEXT", report)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .kill_on_drop(true);
    let status = tokio::time::timeout(GRADLE_TIMEOUT, command.status())
        .await
        .map_err(|_| Error::Input("Gradle context export exceeded its deadline".into()))??;
    if !status.success() {
        return Err(Error::Input(format!(
            "Gradle context export exited with {status}"
        )));
    }

    serde_json::from_slice(&read_bounded(report, REPORT_BYTES_MAX)?).map_err(Error::from)
}
