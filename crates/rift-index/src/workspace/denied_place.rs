//! Which file or folder that the process may not read an address points into.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_protocol::language::ShippedLanguage;

use super::{WorkspaceIndex, WorkspaceIndexWarning};
use crate::change_set::FileRecord;

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
thread_local! {
    /// How often this thread read a manifest for the modules of closed places.
    static MANIFESTS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A file or folder left out for want of permission.
#[derive(Clone, Debug)]
pub(super) struct DeniedPlace {
    /// Its position among the warnings of the index.
    warning: usize,
    modules: DeniedModules,
}

/// The modules of a file or folder that nobody read, as far as its path tells them.
#[derive(Clone, Debug)]
enum DeniedModules {
    /// The language of one file, without a dialect, and its module.
    File(ShippedLanguage, Vec<String>),
    /// What the modules of all files in a folder begin with.
    Folder {
        /// In JavaScript and TypeScript. A file beside the folder, not one in it, has this module
        /// itself.
        script: Vec<String>,
        /// In Python, unless the folder adds nothing to them, as `src` does.
        python: Option<Vec<String>>,
    },
}

impl DeniedModules {
    /// Whether `module` of `language` is among them.
    fn hold(&self, language: ShippedLanguage, module: &[String]) -> bool {
        match self {
            Self::File(own, held) => *own == language && held == module,
            Self::Folder { script, .. } if language.is_ecmascript() => {
                module.len() > script.len() && module.starts_with(script)
            }
            Self::Folder { python, .. } => {
                let mut python = python.iter();
                language == ShippedLanguage::Python && python.any(|held| module.starts_with(held))
            }
        }
    }
}

/// What a `pyproject.toml` tells about the modules of the files below it.
#[derive(Clone, Copy, Debug)]
enum PythonManifest {
    /// It does not exist.
    Absent,
    /// Their places decide them.
    ByPlace,
    /// It selects them itself, or cannot be read.
    Undecided,
}

impl WorkspaceIndex {
    /// The file or folder that was left out for want of permission and that the module of
    /// `address` names, if no file of this index holds a part of the same module.
    ///
    /// `None` where the module does not follow from the path of a file: in any language but
    /// JavaScript, TypeScript and Python, for a file that the root `package.json` names as an
    /// entry, and in a Python project whose manifest selects its modules.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub fn denied_place_of(
        &self,
        address: &SymbolAddress,
    ) -> Result<Option<&WorkspaceIndexWarning>, RiftError> {
        let Some(language) = ShippedLanguage::of(&address.language()) else {
            return Ok(None);
        };
        let path = address.path();
        let places = &self.left_out_reads.denied_places;
        let mut places = places.get_or_init(|| self.find_denied_places()).iter();
        let place = places.find(|place| place.modules.hold(language, path.module()));
        let Some(place) = place else {
            return Ok(None);
        };
        let is_open = self.symbol_view()?.declares_module(address)?;
        Ok(self.warnings.get(place.warning).filter(|_| !is_open))
    }

    /// Unreadable manifests that can hide this crate. A missing line indicates
    /// that the process had no permission to read the file.
    #[must_use]
    pub fn unnamed_rust_manifests(
        &self,
        address: &SymbolAddress,
    ) -> Option<&BTreeMap<ProjectPath, Option<usize>>> {
        if ShippedLanguage::of(&address.language()) != Some(ShippedLanguage::Rust) {
            return None;
        }
        let path = address.path();
        if self.semantics.knows_rust_crate(path.module().first()?) {
            return None;
        }
        let possible = self.left_out_reads.rust_manifests.get_or_init(|| {
            let mut possible = BTreeMap::new();
            for warning in &self.warnings {
                if let WorkspaceIndexWarning::UnreadableSource(file) = warning
                    && file.as_str().rsplit('/').next() == Some("Cargo.toml")
                {
                    possible.insert(file.clone(), None);
                }
            }
            for (file, line, unnamed) in self.semantics.rust_manifest_errors() {
                if unnamed {
                    possible.insert(file.clone(), Some(line));
                }
            }
            possible
        });
        (!possible.is_empty()).then_some(possible)
    }

    /// The paths and first error lines of damaged Cargo manifests in this index.
    pub fn rust_manifest_errors(&self) -> impl Iterator<Item = (&ProjectPath, usize)> {
        self.semantics
            .rust_manifest_errors()
            .map(|(path, line, _)| (path, line))
    }

    /// The file or folder left out for want of permission that is at `path` or holds it.
    #[must_use]
    pub fn denied_place_at(&self, path: &ProjectPath) -> Option<&WorkspaceIndexWarning> {
        self.warnings().iter().find(|warning| match warning {
            WorkspaceIndexWarning::UnreadableSource(file) => file == path,
            WorkspaceIndexWarning::UnreadableFolder(folder) => {
                Path::new(path.as_str()).starts_with(folder.as_str())
            }
            _ => false,
        })
    }

    /// The files and folders left out for want of permission whose modules follow from their
    /// paths. Each manifest above them is read once.
    fn find_denied_places(&self) -> Vec<DeniedPlace> {
        let mut manifests = BTreeMap::new();
        let mut places = Vec::new();
        for (warning, left_out) in self.warnings.iter().enumerate() {
            let modules = match left_out {
                WorkspaceIndexWarning::UnreadableSource(file) => {
                    self.module_by_path(file, &mut manifests)
                }
                WorkspaceIndexWarning::UnreadableFolder(folder) => {
                    Some(self.folder_modules(folder, &mut manifests))
                }
                _ => None,
            };
            places.extend(modules.map(|modules| DeniedPlace { warning, modules }));
        }
        places
    }

    /// The module of the file at `path`, if its path tells it.
    fn module_by_path(
        &self,
        path: &ProjectPath,
        manifests: &mut BTreeMap<String, PythonManifest>,
    ) -> Option<DeniedModules> {
        let provider = self.language.syntax_provider_for(Path::new(path.as_str()));
        let language = provider.ok()??.language();
        let shipped = ShippedLanguage::of(language)?.without_dialect();
        if shipped == ShippedLanguage::Python {
            let module = self.python_module_by_path(path.as_str(), manifests)?;
            return Some(DeniedModules::File(shipped, module));
        }
        if !shipped.is_ecmascript() {
            return None;
        }
        let file = SymbolPath::file(path.as_str(), Vec::new());
        let module = rift_analysis::PackageAnalyzer::symbol_address(&self.owner, language, &file);
        let module = module.ok()?.path().module().to_vec();
        Some(DeniedModules::File(shipped, module))
    }

    /// What the modules of all files in `folder` begin with.
    fn folder_modules(
        &self,
        folder: &ProjectPath,
        manifests: &mut BTreeMap<String, PythonManifest>,
    ) -> DeniedModules {
        let inside = format!("{}/file.py", folder.as_str());
        let mut python = self.python_module_by_path(&inside, manifests);
        if let Some(module) = &mut python {
            module.pop();
        }
        DeniedModules::Folder {
            script: folder.as_str().split('/').map(str::to_owned).collect(),
            python: python.filter(|module| !module.is_empty()),
        }
    }

    /// The module of the Python file at `path`, which its place in its project decides. `None`
    /// where a manifest above it selects modules, or cannot be read itself.
    fn python_module_by_path(
        &self,
        path: &str,
        manifests: &mut BTreeMap<String, PythonManifest>,
    ) -> Option<Vec<String>> {
        let mut projects = BTreeSet::new();
        let paths = rift_analysis::module_context_paths(path);
        for manifest in &paths {
            let Some(folder) = manifest.strip_suffix("pyproject.toml") else {
                continue;
            };
            let known = manifests
                .entry(manifest.clone())
                .or_insert_with(|| self.python_manifest(manifest));
            match known {
                PythonManifest::Absent => {}
                PythonManifest::ByPlace => {
                    projects.insert(folder.strip_suffix('/').unwrap_or(folder));
                }
                PythonManifest::Undecided => return None,
            }
        }
        rift_analysis::python_module_by_place(&projects, path)
    }

    /// Reads the manifest at `path` from this index.
    fn python_manifest(&self, path: &str) -> PythonManifest {
        #[cfg(test)]
        MANIFESTS_READ.set(MANIFESTS_READ.get() + 1);
        let Ok(path) = ProjectPath::new(path.to_owned()) else {
            return PythonManifest::Undecided;
        };
        if matches!(self.record(&path), Some(FileRecord::LeftOut(_))) {
            return PythonManifest::Undecided;
        }
        let held = [&self.text_files, &self.framework_sources];
        let Some(text) = held.iter().find_map(|files| files.get(&path)) else {
            return PythonManifest::Absent;
        };
        let source = rift_analysis::PackageSource::new(&path, text.content());
        match rift_analysis::BuildPathRequest::read(source, self.limits.syntax()) {
            Some(_) => PythonManifest::Undecided,
            None => PythonManifest::ByPlace,
        }
    }
}
