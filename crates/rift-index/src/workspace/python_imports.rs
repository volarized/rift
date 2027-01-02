//! Capture only the import names, without admitting environment files as project sources.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use rift_dependency::{FileObservation, SitePackages, StaticInputs};

use super::{IndexContents, RiftError, WorkspaceIndexLimits, check_cancelled};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Capture {
    pub(super) projects: Vec<(String, Vec<(String, String)>)>,
    pub(super) observed: BTreeMap<PathBuf, Option<rift_core::FileStat>>,
}

pub(super) fn is_manifest(path: &rift_core::ProjectPath) -> bool {
    path.as_str().rsplit('/').next() == Some("pyproject.toml")
}

pub(super) fn affected(changes: &super::PathChanges) -> bool {
    changes.paths().any(|path| {
        is_manifest(path)
            || path
                .as_str()
                .split('/')
                .any(|part| part == rift_dependency::PROJECT_ENVIRONMENT_DIRECTORY)
    })
}

pub(super) fn capture(
    root: &Path,
    contents: &IndexContents,
    manifests: &super::BuildInputs,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Capture, RiftError> {
    let mut projects = BTreeMap::new();
    let mut inputs = Metadata {
        observed: BTreeMap::new(),
        root,
        limits,
        cancelled,
    };
    for path in manifests.sources.iter().chain(manifests.metadata.iter()) {
        if !is_manifest(path) {
            continue;
        }
        check_cancelled(cancelled)?;
        let Some(text) = contents
            .files
            .get(path)
            .map(|file| file.source())
            .or_else(|| {
                contents
                    .framework_sources
                    .get(path)
                    .or_else(|| contents.text_files.get(path))
                    .or_else(|| contents.shared.texts.get(path))
                    .map(|file| file.content())
            })
        else {
            continue;
        };
        let directory = root.join(path.stored_name());
        let mut names = rift_analysis::python_distributions(text);
        let project = path
            .as_str()
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent)
            .to_owned();
        let mut imports = BTreeSet::new();
        let claims = directory
            .parent()
            .and_then(|parent| SitePackages::observe(parent, &mut inputs))
            .map(|site| site.declared_roots(&names, &mut inputs))
            .unwrap_or_default();
        for (distribution, _, path) in claims {
            let name = if path.contains('/') {
                path.as_str()
            } else {
                rift_syntax::PythonExtension::split(&path).map_or_else(
                    || path.split('.').next().unwrap_or_default(),
                    |(name, _)| name,
                )
            };
            if name
                .split('/')
                .all(rift_protocol::index::python_identifier_is_valid)
            {
                names.remove(&distribution);
                imports.insert((name.to_owned(), distribution));
            }
        }
        imports.extend(names.into_iter().map(|name| (String::new(), name)));
        projects.insert(project, imports.into_iter().collect());
    }
    check_cancelled(cancelled)?;
    Ok(Capture {
        projects: projects.into_iter().collect(),
        observed: inputs.observed,
    })
}

struct Metadata<'a> {
    observed: BTreeMap<PathBuf, Option<rift_core::FileStat>>,
    root: &'a Path,
    limits: WorkspaceIndexLimits,
    cancelled: &'a (dyn Fn() -> bool + Sync),
}

impl Metadata<'_> {
    fn accessible(&mut self, path: &Path) -> bool {
        if let Ok(relative) = path.strip_prefix(self.root) {
            self.observed.insert(
                relative.to_owned(),
                fs::symlink_metadata(path)
                    .ok()
                    .as_ref()
                    .map(rift_core::FileStat::of),
            );
        }
        !(self.cancelled)()
            && path.starts_with(self.root)
            && path
                .ancestors()
                .take_while(|part| *part != self.root)
                .all(|part| fs::symlink_metadata(part).is_ok_and(|stat| !stat.is_symlink()))
    }
}

impl StaticInputs for Metadata<'_> {
    fn collection(&self) -> rift_protocol::dependencies::DependenciesCollectionConfiguration {
        rift_protocol::dependencies::DependenciesCollectionConfiguration {
            record_size: self.limits.record_size,
            ..Default::default()
        }
    }

    fn list_directory(&mut self, path: &Path) -> Vec<String> {
        if !self.accessible(path) {
            return Vec::new();
        }
        let mut entries = Vec::new();
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            if entries.len() >= self.limits.files_max() || (self.cancelled)() {
                return Vec::new();
            }
            if let Ok(name) = entry.file_name().into_string() {
                entries.push(name);
            }
        }
        entries.sort();
        entries
    }

    fn read_file(&mut self, path: &Path, maximum: u64) -> FileObservation {
        if !self.accessible(path) || !fs::metadata(path).is_ok_and(|stat| stat.is_file()) {
            return FileObservation::Absent;
        }
        let Ok(file) = fs::File::open(path) else {
            return FileObservation::Absent;
        };
        let Ok(stat) = file.metadata() else {
            return FileObservation::Absent;
        };
        let mut bytes = Vec::new();
        if file
            .take(maximum.saturating_add(1))
            .read_to_end(&mut bytes)
            .is_err()
        {
            return FileObservation::Absent;
        }
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > maximum {
            return FileObservation::OverBound { bytes: stat.len() };
        }
        FileObservation::Bytes {
            bytes,
            identity: rift_core::FileIdentity::Stat(rift_core::FileStat::of(&stat)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkspaceIndex;
    use rift_protocol::identity::{SymbolAddress, SymbolNamespace};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn install(project: &Path, distribution: &str, record: &str) -> std::io::Result<()> {
        let info = project.join(format!(
            ".venv/lib/python3.12/site-packages/{distribution}-6.dist-info"
        ));
        fs::create_dir_all(&info)?;
        fs::write(info.join("RECORD"), record)
    }

    fn build(root: &Path) -> Result<WorkspaceIndex, RiftError> {
        WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
    }

    fn assert_owner(index: &WorkspaceIndex, target: &str, package: Option<&str>) {
        let target =
            SymbolAddress::parse(&format!("rift://symbol/python/{target}")).expect("target");
        let expected = package.map(|name| {
            SymbolNamespace::registry_package("pypi", "pypi.org", name).expect("package")
        });
        assert_eq!(
            index.external_target_owner(&target),
            expected.as_ref(),
            "{target:?}"
        );
    }

    #[test]
    fn namespace_portions_keep_their_own_import_and_call_targets() -> TestResult {
        let root = tempfile::tempdir()?;
        let project = root.path();
        fs::write(
            project.join("pyproject.toml"),
            "[project]\ndependencies=['protobuf', 'cloud-kit']\n",
        )?;
        fs::write(
            project.join("app.py"),
            "import google.protobuf as pb\nimport google.cloud as cloud\nimport google\nimport google.shared\ndef run():\n    pb.load()\n    cloud.connect()\n",
        )?;
        fs::write(
            project.join("consumer.py"),
            "from google import protobuf as wire\ndef read(): return wire.load()\n",
        )?;
        install(
            project,
            "protobuf",
            "google/protobuf/__init__.py,,\ngoogle/shared/__init__.py,,\n",
        )?;
        install(
            project,
            "cloud_kit",
            "google/cloud/__init__.py,,\ngoogle/shared/__init__.py,,\n",
        )?;
        let index = build(project)?;
        for (root, call, owner) in [
            ("google/protobuf", "load", "protobuf"),
            ("google/cloud", "connect", "cloud-kit"),
        ] {
            assert_owner(&index, root, Some(owner));
            assert_owner(&index, &format!("{root}#{call}"), Some(owner));
        }
        assert_owner(&index, "google#protobuf", Some("protobuf"));
        assert_owner(&index, "google#protobuf/load", Some("protobuf"));
        assert_owner(&index, "google", None);
        assert_owner(&index, "google/shared", None);
        Ok(())
    }

    fn yaml_project(project: &Path) -> std::io::Result<()> {
        fs::create_dir_all(project)?;
        fs::write(
            project.join("pyproject.toml"),
            "[project]\ndependencies=['PyYAML>=6']\n",
        )?;
        fs::write(
            project.join("app.py"),
            "import yaml\ndef run(): return yaml.safe_load('a')\n",
        )?;
        install(project, "PyYAML", "yaml/__init__.py,,\n")
    }

    #[test]
    fn decomposed_project_observes_the_stored_python_environment() -> TestResult {
        let root = tempfile::tempdir()?;
        let stored = "cafe\u{301}";
        yaml_project(&root.path().join(stored))?;
        let index = build(root.path())?;
        // Even on a normalizing file system, the watched path must be the one listed.
        assert!(
            index
                .python_inputs()
                .keys()
                .any(|path| path.starts_with(stored) && path.ends_with("RECORD"))
        );
        assert_owner(&index, "yaml", Some("pyyaml"));
        assert_owner(&index, "yaml#safe_load", Some("pyyaml"));
        Ok(())
    }

    #[test]
    fn rust_edits_share_python_metadata_until_a_manifest_changes() -> TestResult {
        use std::sync::Arc;
        let root = tempfile::tempdir()?;
        let project = root.path();
        yaml_project(project)?;
        fs::write(project.join("lib.rs"), "pub fn a() {}")?;
        let original = Arc::new(build(project)?);
        assert_owner(&original, "yaml#safe_load", Some("pyyaml"));
        let changes = |index: &WorkspaceIndex| {
            crate::capture_changes(
                project,
                index.limits(),
                &rift_core::SourceVisibility::default(),
                index,
            )
            .map(crate::TreeCapture::into_changes)
        };
        fs::write(project.join("lib.rs"), "pub fn different() {}")?;
        let rust = changes(&original)?;
        assert_eq!(rust.len(), 1);
        let rebuilt = original.rebuilt(&rust)?;
        let edited = Arc::new(original.edited_cancellable(&rust, &|| false)?);
        for index in [&rebuilt, edited.as_ref()] {
            assert!(std::ptr::eq(
                original.python_inputs(),
                index.python_inputs()
            ));
            assert_owner(index, "yaml#safe_load", Some("pyyaml"));
        }
        fs::remove_file(project.join("pyproject.toml"))?;
        let removed = edited.edited_cancellable(&changes(&edited)?, &|| false)?;
        assert!(removed.python_inputs().is_empty());
        assert_owner(&removed, "yaml#safe_load", None);
        Ok(())
    }
}
