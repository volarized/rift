//! Records the files read by dependency discovery, including failed lookups.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_protocol::context::{ResolverInput, ResolverInputs};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rift_protocol::read::ProjectPath;

use crate::reading::{InputReading, InputReadings};
use crate::{FileObservation, StaticInputs};

pub(super) struct ObservedInputs<'input> {
    root: &'input Path,
    input: &'input mut dyn StaticInputs,
    paths: BTreeSet<ProjectPath>,
    observations: BTreeMap<String, ResolverInput>,
    readings: InputReadings,
    complete: bool,
}

/// What the files a context read took were: their paths, the identity or absence of each
/// when all were observed, and the values read from each.
pub(super) struct Observed {
    pub(super) paths: BTreeSet<ProjectPath>,
    pub(super) observations: Option<ResolverInputs>,
    pub(super) readings: InputReadings,
}

impl<'input> ObservedInputs<'input> {
    pub(super) fn new(root: &'input Path, input: &'input mut dyn StaticInputs) -> Self {
        Self {
            root,
            input,
            paths: BTreeSet::new(),
            observations: BTreeMap::new(),
            readings: InputReadings::new(),
            complete: true,
        }
    }

    pub(super) fn finish(self) -> Observed {
        let observations = self
            .complete
            .then(|| ResolverInputs::new(self.observations.into_values().collect()).ok())
            .flatten();
        Observed {
            paths: self.paths,
            observations,
            readings: self.readings,
        }
    }

    fn record(&mut self, path: &Path, observed: &FileObservation) {
        let Some(relative) = path
            .strip_prefix(self.root)
            .ok()
            .and_then(|path| path.to_str())
        else {
            self.complete = false;
            return;
        };
        let relative = relative.replace(std::path::MAIN_SEPARATOR, "/");
        let path = ProjectPath(relative.clone());
        let reading = match observed {
            FileObservation::Absent => Some(InputReading::absent(&path)),
            FileObservation::Bytes { bytes, .. } => {
                InputReading::of(&path, bytes, self.input.collection())
            }
            FileObservation::OverBound { .. } => None,
        };
        if let Some(reading) = reading {
            self.readings.insert(path.clone(), Arc::new(reading));
        }
        self.paths.insert(path);
        let Ok(source) =
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(relative)).build()
        else {
            self.complete = false;
            return;
        };
        let identity = match observed {
            FileObservation::Absent => None,
            FileObservation::Bytes { identity, .. } => Some(*identity),
            FileObservation::OverBound { .. } => {
                self.complete = false;
                return;
            }
        };
        let observation = ResolverInput { source, identity };
        let key = observation.source.to_string();
        if self
            .observations
            .get(&key)
            .is_some_and(|held| held != &observation)
        {
            self.complete = false;
        }
        self.observations.insert(key, observation);
    }
}

impl StaticInputs for ObservedInputs<'_> {
    fn collection(&self) -> rift_protocol::dependencies::DependenciesCollectionConfiguration {
        self.input.collection()
    }

    fn read_file(&mut self, path: &Path, bytes_max: u64) -> FileObservation {
        let observed = self.input.read_file(path, bytes_max);
        self.record(path, &observed);
        observed
    }

    fn canonical_path(&mut self, path: &Path) -> Option<PathBuf> {
        self.input.canonical_path(path)
    }

    fn list_directory(&mut self, path: &Path) -> Vec<String> {
        self.input.list_directory(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::RecordedInspector;
    use crate::{CargoResolver, DependencyContext, DependencyResolver, resolve_context};

    /// A context outlives an edit that moves none of its values and takes the edited file's
    /// new identity; it ends with one that does, and with a file it was not read from.
    #[test]
    fn a_context_outlives_an_edit_to_a_key_no_reader_takes() {
        let root = Path::new("/workspace");
        let path = ProjectPath("Cargo.toml".into());
        let input = |manifest: &str| {
            RecordedInspector::default().with_file(root.join("Cargo.toml"), manifest)
        };
        let read = |manifest: &str| {
            resolve_context(
                root,
                std::slice::from_ref(&path),
                &[&CargoResolver as &dyn DependencyResolver],
                &mut input(manifest),
                &[],
            )
        };
        let manifest = "[package]\nname='beacon'\n[dependencies]\nserde='1'\n";
        let alike =
            "[package]\nname='beacon'\n[features]\n[dependencies]\nserde='1' # A comment.\n";
        let context = read(manifest);
        let after = |paths: &[ProjectPath], manifest: &str| {
            context.after_edits_to(root, paths, &mut input(manifest))
        };
        let edited = std::slice::from_ref(&path);
        assert_eq!(after(edited, alike), Some(read(alike)));
        assert_eq!(after(edited, &manifest.replace("'1'", "'2'")), None);
        assert_eq!(after(edited, "[package\n"), None);
        let other = ProjectPath("tool/Cargo.toml".into());
        assert_eq!(after(&[path.clone(), other], alike), None);
    }

    #[test]
    fn failed_lockfile_and_registry_lookups_remain_context_inputs() {
        let root = Path::new("/workspace");
        let manifest = "[package]\nname='beacon'\nversion='1.0.0'\n[dependencies]\nserde='1'\n";
        let resolve = |lock: Option<&str>| {
            let mut input =
                RecordedInspector::default().with_file(root.join("Cargo.toml"), manifest);
            if let Some(lock) = lock {
                input = input.with_file(root.join("Cargo.lock"), lock);
            }
            resolve_context(
                root,
                &[ProjectPath("Cargo.toml".into())],
                &[&CargoResolver as &dyn DependencyResolver],
                &mut input,
                &[],
            )
        };
        let before = resolve(None);
        assert!(before.depends_on(&ProjectPath("Cargo.lock".into())));
        let before_inputs = before.resolver_inputs().expect("bounded observations");
        assert!(before_inputs.inputs().any(|input| input.source.selector("revision").is_none()
            && matches!(input.source.target(), SourceTarget::Path(path) if path == "Cargo.lock") && input.identity.is_none()));
        let after = resolve(Some(
            "version=4\n[[package]]\nname='serde'\nversion='1.0.228'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n",
        ));
        assert!(before.invalidates_occurrence(&after, Some(before_inputs)));
        assert!(before.invalidates_occurrence(&after, None));
        assert!(!before.invalidates_occurrence(&before, None));
        assert!(
            !before.invalidates_occurrence(&resolve(None), Some(before_inputs)),
            "an input read again under the same identity keeps the occurrence"
        );
        assert!(
            DependencyContext::default()
                .invalidates_occurrence(&DependencyContext::default(), None)
        );
    }

    #[test]
    fn inconsistent_unreadable_or_excessive_observations_cannot_validate_reuse() {
        let root = Path::new("/workspace");
        let mut input = RecordedInspector::default().with_file(root.join("a"), "first");
        let mut observed = ObservedInputs::new(root, &mut input);
        assert_eq!(
            observed.collection(),
            rift_protocol::dependencies::DependenciesCollectionConfiguration::default()
        );
        let path = root.join("a");
        let _ = observed.read_file(&path, 100);
        observed.record(&path, &FileObservation::Absent);
        assert!(observed.finish().observations.is_none());
        let mut observed = ObservedInputs::new(root, &mut input);
        observed.record(
            &root.join("large"),
            &FileObservation::OverBound { bytes: 100 },
        );
        assert!(observed.finish().observations.is_none());
        let mut observed = ObservedInputs::new(root, &mut input);
        observed.record(Path::new("/outside/input"), &FileObservation::Absent);
        assert!(observed.finish().observations.is_none());
    }
}
