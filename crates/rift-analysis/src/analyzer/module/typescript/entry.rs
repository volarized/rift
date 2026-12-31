//! The file a package entry names, decided over captured evidence.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptExtension;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ProjectPath, constants::PROJECT_PATH_BYTES_MAX};
use rift_protocol::read::ProjectPath as ObservationPath;

use super::{
    Loader, PackageMetadata, ResolutionModes, entry_path, expanded_pattern, export_subpath_is_valid,
};
use crate::static_resolution::{
    Spelling, declared_extensions, is_declaration_file, written_typescript,
};
use crate::{ArchiveMemberKind, ModulePlacementInput, PackageSource};

/// The file name of a package or folder manifest.
pub(crate) const PACKAGE_MANIFEST: &str = "package.json";
/// The manifest fields TypeScript reads for a package file, in order: its
/// `loadNodeModuleFromDirectoryWorker` takes `readPackageJsonTypesFields`, then
/// `readPackageJsonMainField`.
const PACKAGE_FILE_FIELDS: [PackageFileField; 3] = [
    PackageFileField::Typings,
    PackageFileField::Types,
    PackageFileField::Main,
];
/// The manifest fields TypeScript's `readPackageJsonTypesFields` reads, in order.
const TYPES_FIELDS: [PackageFileField; 2] = [PackageFileField::Typings, PackageFileField::Types];
/// Node `Module._findPath` / `tryExtensions` uses `Module._extensions`: JS, JSON, native.
pub(super) const RUNTIME_EXTENSIONS: [EcmaScriptExtension; 3] = [
    EcmaScriptExtension::Js,
    EcmaScriptExtension::Json,
    EcmaScriptExtension::Node,
];
/// TypeScript `tryAddingExtensions`, TypeScript | Declaration flags, for no extension.
const TYPES_EXTENSIONS: [EcmaScriptExtension; 3] = [
    EcmaScriptExtension::Ts,
    EcmaScriptExtension::Tsx,
    EcmaScriptExtension::Dts,
];

/// A package manifest as JSON.
#[derive(serde::Deserialize)]
pub(crate) struct Manifest {
    #[serde(rename = "type")]
    pub(crate) module_type: Option<super::ModuleType>,
    #[serde(flatten)]
    fields: serde_json::Map<String, serde_json::Value>,
}

impl Manifest {
    pub(crate) fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.fields.get(key)
    }
}

/// A manifest field TypeScript reads as a package file path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageFileField {
    Typings,
    Types,
    Main,
}

impl PackageFileField {
    /// The field name a manifest writes.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Typings => "typings",
            Self::Types => "types",
            Self::Main => "main",
        }
    }
}

/// The one reader of the package file fields of a manifest, as TypeScript reads them.
pub(crate) trait PackageFileFields {
    /// The field's value when the manifest writes it as a string.
    fn string(&self, field: PackageFileField) -> Option<&str>;

    /// TypeScript's `readPackageJsonPathField`: a field that is no string, or an empty
    /// string, is unset.
    fn path(&self, field: PackageFileField) -> Option<&str> {
        self.string(field).filter(|path| !path.is_empty())
    }

    /// TypeScript's `readPackageJsonTypesFields`: `typings`, then `types`.
    fn declared_types(&self) -> Option<&str> {
        TYPES_FIELDS.into_iter().find_map(|field| self.path(field))
    }

    /// The package file `loadNodeModuleFromDirectoryWorker` loads for types: the types
    /// fields, then `readPackageJsonMainField`.
    fn package_file(&self) -> Option<&str> {
        PACKAGE_FILE_FIELDS
            .into_iter()
            .find_map(|field| self.path(field))
    }
}

impl PackageFileFields for Manifest {
    fn string(&self, field: PackageFileField) -> Option<&str> {
        self.fields.string(field)
    }
}

impl PackageFileFields for serde_json::Map<String, serde_json::Value> {
    fn string(&self, field: PackageFileField) -> Option<&str> {
        self.get(field.name())?.as_str()
    }
}

/// The folder of a manifest path: empty for the root manifest, `None` for any other file.
pub(crate) fn manifest_directory(path: &str) -> Option<&str> {
    match path.strip_suffix(PACKAGE_MANIFEST)? {
        "" => Some(""),
        directory => directory.strip_suffix('/'),
    }
}

/// What an entry of a package resolves to.
pub(super) enum Entry {
    File(ProjectPath),
    /// A path that decides the entry has no captured state.
    Unknown,
    /// Nothing written or established names an entry.
    Absent,
}

/// What is established about one path of the package.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Presence {
    File,
    /// A folder, or a path below a file.
    NoFile,
    Missing,
    Unknown,
}

/// Whether a captured path is a selected source or a context-only file.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CapturedRole {
    Source,
    Context,
}

/// The state of each package path: the captured files, and the path observations whose
/// absent keys stay unknown. A selection without an observation never proves absence.
pub(crate) struct PackageFiles<'input> {
    shared: Option<&'input crate::WorkspaceSemantics>,
    /// An addition can change a lookup of a missing file or a folder above
    /// the new file. Enumerating all paths for an export pattern depends on
    /// the whole inventory, so no addition is independent in that case.
    queried: std::cell::RefCell<Option<BTreeSet<String>>>,
    captured: BTreeSet<(&'input str, CapturedRole)>,
    manifests: BTreeMap<&'input str, &'input str>,
    observed: Option<&'input BTreeMap<ObservationPath, Option<ArchiveMemberKind>>>,
    resolution: std::sync::Arc<ResolutionModes>,
    source_only: bool,
}

impl<'input> PackageFiles<'input> {
    pub(crate) fn captured(input: &ModulePlacementInput<'input>) -> Self {
        Self::of(
            input.files(),
            input.context_sources(),
            input.build_paths(),
            input
                .typescript_resolution()
                .cloned()
                .unwrap_or_else(|| ResolutionModes::publication(input, None)),
        )
    }

    /// The files of `input`, whose configurations were read as `resolution`.
    pub(crate) fn configured(
        input: &ModulePlacementInput<'input>,
        resolution: std::sync::Arc<ResolutionModes>,
    ) -> Self {
        let mut files = Self::of(
            input.files(),
            input.context_sources(),
            input.build_paths(),
            resolution,
        );
        files.shared = input.shared_tree();
        files
    }

    /// Program answers select served source files, while context manifests still name folders.
    pub(super) fn program_inventory(input: &ModulePlacementInput<'input>) -> Self {
        let mut files = Self::configured(input, std::sync::Arc::default());
        files.source_only = true;
        files
    }

    #[cfg(test)]
    fn from_sources(
        sources: &[PackageSource<'input>],
        context: &[PackageSource<'input>],
        observed: Option<&'input BTreeMap<ObservationPath, Option<ArchiveMemberKind>>>,
    ) -> Self {
        let resolution = ResolutionModes::captured(sources.iter().chain(context).copied());
        Self::of(sources, context, observed, std::sync::Arc::new(resolution))
    }

    fn of(
        sources: &[PackageSource<'input>],
        context: &[PackageSource<'input>],
        observed: Option<&'input BTreeMap<ObservationPath, Option<ArchiveMemberKind>>>,
        resolution: std::sync::Arc<ResolutionModes>,
    ) -> Self {
        Self {
            shared: None,
            queried: std::cell::RefCell::default(),
            captured: sources
                .iter()
                .map(|source| (source.path().as_str(), CapturedRole::Source))
                .chain(
                    context
                        .iter()
                        .map(|source| (source.path().as_str(), CapturedRole::Context)),
                )
                .collect(),
            manifests: sources
                .iter()
                .chain(context)
                .filter(|source| {
                    source.path().as_str().rsplit('/').next() == Some(PACKAGE_MANIFEST)
                })
                .map(|source| (source.path().as_str(), source.text()))
                .collect(),
            observed,
            resolution,
            source_only: false,
        }
    }

    /// Record the paths read while placing the local modules. Nested
    /// runtime entries are read separately when resolving re-exports.
    pub(super) fn observe_placement(&mut self, input: &ModulePlacementInput<'_>) {
        if input.build_paths().is_some()
            && input.namespace().is_local()
            && input.modules().is_empty()
        {
            let paths = input
                .files()
                .iter()
                .chain(input.context_sources())
                .filter(|file| {
                    manifest_directory(file.path().as_str())
                        .is_some_and(|folder| !folder.is_empty())
                })
                .filter_map(|file| build_paths(*file, input.syntax().source_bytes_max()))
                .flatten()
                .map(|path| path.0)
                .collect();
            *self.queried.get_mut() = Some(paths);
        }
    }

    pub(super) fn placement_queries(self) -> Option<BTreeSet<String>> {
        self.queried.into_inner()
    }

    /// Context-only files establish presence, but cannot supply a selected source's bytes.
    pub(super) fn contains_source(&self, path: &ProjectPath) -> bool {
        self.captured
            .contains(&(path.as_str(), CapturedRole::Source))
    }

    /// Physical files available to expand an export target pattern.
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        *self.queried.borrow_mut() = None;
        self.captured.iter().map(|(path, _)| *path)
    }

    fn presence(&self, path: &str) -> Presence {
        if self
            .captured
            .range((path, CapturedRole::Source)..)
            .next()
            .is_some_and(|(candidate, _)| *candidate == path)
        {
            return Presence::File;
        }
        // A body edit preserves the selected paths. The original source
        // directory already knows the files under nested package entries.
        if let Some(file) = self.shared.and_then(|tree| tree.held_source_at(path)) {
            return if file {
                Presence::File
            } else {
                Presence::NoFile
            };
        }
        if let Some(queried) = self.queried.borrow_mut().as_mut() {
            queried.insert(path.to_owned());
        }
        let folder = format!("{path}/");
        if self
            .captured
            .range((folder.as_str(), CapturedRole::Source)..)
            .next()
            .is_some_and(|(captured, _)| captured.starts_with(&folder))
        {
            return Presence::NoFile;
        }
        let Some(observed) = self.observed else {
            return Presence::Unknown;
        };
        // A path below a missing folder is missing, and one below a file names no file.
        for (end, _) in path.match_indices('/') {
            match observed.get(&ObservationPath(path[..end].to_owned())) {
                Some(None) => return Presence::Missing,
                Some(Some(ArchiveMemberKind::File)) => return Presence::NoFile,
                _ => {}
            }
        }
        match observed.get(&ObservationPath(path.to_owned())) {
            Some(None) => Presence::Missing,
            Some(Some(ArchiveMemberKind::File)) => Presence::File,
            Some(Some(ArchiveMemberKind::Directory)) => Presence::NoFile,
            // A link's target is not captured.
            Some(Some(_)) | None => Presence::Unknown,
        }
    }

    /// The first candidate that is a file, when every earlier one is established not to be.
    fn first(&self, candidates: impl IntoIterator<Item = String>) -> Entry {
        for candidate in candidates {
            match self.presence(&candidate) {
                Presence::File => {
                    if self.source_only
                        && !self
                            .captured
                            .contains(&(candidate.as_str(), CapturedRole::Source))
                    {
                        continue;
                    }
                    return ProjectPath::new(candidate).map_or(Entry::Absent, Entry::File);
                }
                Presence::NoFile | Presence::Missing => {}
                Presence::Unknown if self.source_only => {}
                Presence::Unknown => return Entry::Unknown,
            }
        }
        Entry::Absent
    }

    /// The entry `main` names for Node. `module` is no Node field: without a written `main` it
    /// names the entry when Node's index is established missing, or when its state is not
    /// captured. The captured `module` file is then the one entry the manifest spells.
    pub(super) fn runtime(&self, main: Option<&str>, module: Option<&str>) -> Entry {
        let entry = match runtime_candidates(main, "") {
            Some(candidates) => self.first(candidates),
            None => return Entry::Absent,
        };
        let written = main.is_some_and(|main| !main.is_empty());
        match (entry, module) {
            (Entry::Absent | Entry::Unknown, Some(module)) if !written => {
                match normalized(module) {
                    Some(module) if self.presence(&module) == Presence::File => {
                        ProjectPath::new(module).map_or(Entry::Absent, Entry::File)
                    }
                    _ => Entry::Unknown,
                }
            }
            (entry, _) => entry,
        }
    }

    /// The first file a written nested main reaches, including files outside the source selection.
    pub(crate) fn observed_folder_entry(&self, candidates: Vec<String>) -> Option<ProjectPath> {
        match self.first(candidates) {
            Entry::File(path) => Some(path),
            Entry::Unknown | Entry::Absent => None,
        }
    }

    /// Whether a file wins before the directory for a specifier without a trailing slash.
    /// Returns `None` when no file was observed and at least one candidate remains unknown.
    pub(crate) fn file_before_folder(&self, directory: &str) -> Option<bool> {
        let mut unknown = false;
        for candidate in runtime_file_candidates(directory) {
            match self.presence(&candidate) {
                Presence::File => return Some(true),
                Presence::Unknown => unknown = true,
                Presence::NoFile | Presence::Missing => {}
            }
        }
        (!unknown).then_some(false)
    }

    /// Whether captured paths establish a TypeScript file for a runtime spelling.
    pub(super) fn has_type_substitution(&self, runtime: &str) -> bool {
        type_substitutions(runtime).is_some_and(|mut candidates| {
            candidates.any(|path| self.presence(&path) == Presence::File)
        })
    }

    /// The checked declaration beside a runtime file named by a direct package export.
    pub(super) fn runtime_declaration(&self, runtime: &str) -> Option<ProjectPath> {
        if !export_subpath_is_valid(runtime) || self.presence(runtime) != Presence::File {
            return None;
        }
        self.unique_declaration(type_substitutions(runtime)?)
    }

    /// The first captured TypeScript substitution for an export, even without runtime code.
    pub(super) fn export_type_root(&self, runtime: &str) -> Option<ProjectPath> {
        type_substitutions(runtime)?
            .find(|path| self.presence(path) == Presence::File)
            .and_then(|path| ProjectPath::new(path).ok())
    }

    /// The declaration chosen by a relative import, when no source candidate precedes it.
    pub(super) fn relative_declaration(
        &self,
        from: &ProjectPath,
        specifier: &str,
    ) -> Option<ProjectPath> {
        self.relative_type_module(from, specifier)
            .filter(|path| is_declaration_file(path.as_str()))
    }

    /// Relative reference-types directives probe declaration candidates for files; a folder's
    /// own manifest step also tries sources, as TypeScript does.
    pub(super) fn reference_types(
        &self,
        from: &ProjectPath,
        specifier: &str,
    ) -> Option<ProjectPath> {
        self.relative_module(from, specifier, true)
    }

    /// The first captured TypeScript source loaded by a relative import or re-export.
    pub(super) fn relative_type_module(
        &self,
        from: &ProjectPath,
        specifier: &str,
    ) -> Option<ProjectPath> {
        self.relative_module(from, specifier, false)
    }

    fn relative_module(
        &self,
        from: &ProjectPath,
        specifier: &str,
        declarations_only: bool,
    ) -> Option<ProjectPath> {
        if !(specifier.starts_with("./") || specifier.starts_with("../"))
            || specifier.contains(['%', '?', '#'])
            || specifier.contains("//")
            || specifier.ends_with('/')
        {
            return None;
        }
        let folder = from
            .as_str()
            .rsplit_once('/')
            .map_or("", |(folder, _)| folder);
        let path = folder_path(folder, specifier)?;
        if !export_subpath_is_valid(&path) {
            return None;
        }
        self.program_path(
            &path,
            self.resolution.mode(from.as_str()),
            declarations_only,
        )
    }

    pub(super) fn program_file(
        &self,
        path: &str,
        loader: Loader,
        written_extension: bool,
    ) -> Option<ProjectPath> {
        if written_extension && let Entry::File(found) = self.first(vec![path.to_owned()]) {
            return Some(found);
        }
        self.program_path(path, loader, false).or_else(|| {
            let candidates = if loader == Loader::Module {
                vec![path.to_owned()]
            } else {
                runtime_candidates(Some(path), path)?
            };
            match self.first(candidates) {
                Entry::File(path) => Some(path),
                _ => None,
            }
        })
    }

    pub(super) fn program_path(
        &self,
        path: &str,
        loader: Loader,
        declarations_only: bool,
    ) -> Option<ProjectPath> {
        if let Some(file) =
            self.first_type_file(type_file_candidates(path, loader), declarations_only)
        {
            return Some(file);
        }
        if loader == Loader::Module {
            return None;
        }
        // A folder's own manifest names one package file; the folder index follows when that
        // file is not found or the manifest names none.
        let manifest = format!("{path}/{PACKAGE_MANIFEST}");
        if self.presence(&manifest) == Presence::File
            && let Ok(metadata) =
                serde_json::from_str::<Manifest>(self.manifests.get(manifest.as_str())?)
            && let Some(file) = metadata.package_file()
            && let Some(target) = folder_path(path, file)
            && let Some(found) = self.first_type_file(
                package_file_candidates(&target, declarations_only, loader),
                false,
            )
        {
            return Some(found);
        }
        self.first_type_file(
            TYPES_EXTENSIONS.map(|extension| format!("{path}/index{}", extension.as_str())),
            declarations_only,
        )
    }

    fn first_type_file(
        &self,
        candidates: impl IntoIterator<Item = String>,
        declarations_only: bool,
    ) -> Option<ProjectPath> {
        candidates
            .into_iter()
            .filter(|path| !declarations_only || is_declaration_file(path))
            .filter(|path| {
                !self.source_only
                    || self
                        .captured
                        .contains(&(path.as_str(), CapturedRole::Source))
            })
            .find(|path| self.presence(path) == Presence::File)
            .and_then(|path| ProjectPath::new(path).ok())
    }

    /// A reference-path directive probes supported extensions when none is written.
    pub(super) fn reference_path(
        &self,
        from: &ProjectPath,
        reference: &str,
    ) -> Option<ProjectPath> {
        let folder = from
            .as_str()
            .rsplit_once('/')
            .map_or("", |(folder, _)| folder);
        let path = folder_path(folder, reference)?;
        // TypeScript's hasExtension checks for any dot in the base name, including a leading dot.
        let candidates = if path.rsplit('/').next()?.contains('.') {
            vec![path]
        } else {
            TYPES_EXTENSIONS
                .map(|extension| format!("{path}{}", extension.as_str()))
                .to_vec()
        };
        candidates
            .into_iter()
            .find(|candidate| self.presence(candidate) == Presence::File)
            .and_then(|path| ProjectPath::new(path).ok())
    }

    /// Resolves a captured runtime file at a written relative specifier. A `CommonJS`
    /// extensionless request can name a single captured JavaScript file or its directory index.
    pub(super) fn relative_runtime(
        &self,
        from: &ProjectPath,
        specifier: &str,
        loader: Loader,
    ) -> Option<ProjectPath> {
        if !(specifier.starts_with("./") || specifier.starts_with("../"))
            || specifier.contains(['%', '?', '#'])
            || specifier.contains("//")
            || specifier.ends_with('/')
        {
            return None;
        }
        let directory = from
            .as_str()
            .rsplit_once('/')
            .map_or("", |(directory, _)| directory);
        let path = folder_path(directory, specifier)?;
        if !export_subpath_is_valid(&path) {
            return None;
        }
        if self.presence(&path) == Presence::File {
            return ProjectPath::new(path).ok();
        }
        if loader != Loader::CommonJs || std::path::Path::new(&path).extension().is_some() {
            return None;
        }
        if self.observed.is_some_and(|observed| {
            matches!(
                observed.get(&ObservationPath(path.clone())),
                Some(Some(ArchiveMemberKind::Link))
            )
        }) {
            return None;
        }
        // Node `Module._findPath` tries the extensions of a file before the folder of its name,
        // and `tryPackage` reads the manifest of a folder before its index.
        for extension in RUNTIME_EXTENSIONS {
            let file = format!("{path}{}", extension.as_str());
            if self.presence(&file) == Presence::File {
                return (extension == EcmaScriptExtension::Js)
                    .then(|| ProjectPath::new(file).ok())
                    .flatten();
            }
        }
        if self.presence(&format!("{path}/{PACKAGE_MANIFEST}")) == Presence::File {
            return None;
        }
        let index = format!("{path}/index{}", EcmaScriptExtension::Js.as_str());
        (self.presence(&index) == Presence::File)
            .then(|| ProjectPath::new(index).ok())
            .flatten()
    }

    fn unique_declaration(
        &self,
        candidates: impl IntoIterator<Item = String>,
    ) -> Option<ProjectPath> {
        let mut existing = candidates
            .into_iter()
            .filter(|path| self.presence(path) == Presence::File);
        let first = existing.next()?;
        (is_declaration_file(&first) && existing.next().is_none())
            .then(|| ProjectPath::new(first).ok())
            .flatten()
    }

    pub(super) fn types(&self, metadata: &PackageMetadata) -> Entry {
        if metadata.types_versions.is_some() {
            return Entry::Absent;
        }
        self.unversioned_types(metadata)
    }

    /// Captured redirects of the types entry across compiler-version ranges.
    /// No compiler version is selected, so each range can load augmentations.
    pub(super) fn versioned_types(
        &self,
        metadata: &PackageMetadata,
        entry: &ProjectPath,
        loader: Loader,
    ) -> Vec<ProjectPath> {
        let Some(versions) = metadata
            .types_versions
            .as_ref()
            .and_then(serde_json::Value::as_object)
        else {
            return Vec::new();
        };
        versions
            .values()
            .filter_map(|version| {
                let paths = version.as_object()?;
                let (targets, matched) = if let Some(targets) = paths.get(entry.as_str()) {
                    (targets, "")
                } else {
                    paths
                        .iter()
                        .filter_map(|(pattern, targets)| {
                            let (prefix, suffix) = pattern.split_once('*')?;
                            let matched =
                                entry.as_str().strip_prefix(prefix)?.strip_suffix(suffix)?;
                            (!suffix.contains('*')).then_some((
                                prefix.len(),
                                suffix.len(),
                                targets,
                                matched,
                            ))
                        })
                        .max_by_key(|(prefix, suffix, _, _)| (*prefix, *suffix))
                        .map(|(_, _, targets, matched)| (targets, matched))?
                };
                targets
                    .as_array()?
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .find_map(|target| {
                        // Dot segments of the target can shorten the path once more.
                        let bytes_max = target.len().saturating_add(PROJECT_PATH_BYTES_MAX);
                        let target = expanded_pattern(target, matched, bytes_max)?;
                        let candidates = written_file_candidates(&normalized(&target)?, loader);
                        match self.first(candidates) {
                            Entry::File(path) => Some(path),
                            Entry::Absent | Entry::Unknown => None,
                        }
                    })
            })
            .collect()
    }

    /// Each versioned subpath can be imported even when exports is not consulted.
    pub(super) fn versioned_type_roots(
        &self,
        metadata: &PackageMetadata,
        loader: Loader,
    ) -> BTreeSet<ProjectPath> {
        let mut requests = BTreeSet::new();
        let mut roots = BTreeSet::new();
        if let Some(versions) = metadata
            .types_versions
            .as_ref()
            .and_then(serde_json::Value::as_object)
        {
            for mappings in versions.values().filter_map(serde_json::Value::as_object) {
                for (key, targets) in mappings {
                    if !key.contains('*') {
                        requests.insert(key.clone());
                        continue;
                    }
                    for target in targets
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(serde_json::Value::as_str)
                    {
                        let target = target.strip_prefix("./").unwrap_or(target);
                        if !target.contains('*') {
                            if let Some(path) = normalized(target)
                                && let Entry::File(path) =
                                    self.first(written_file_candidates(&path, loader))
                            {
                                roots.insert(path);
                                break;
                            }
                            continue;
                        }
                        for path in self.paths() {
                            if let Some(capture) = super::target_pattern_match(target, path) {
                                requests.extend(expanded_pattern(
                                    key,
                                    capture,
                                    PROJECT_PATH_BYTES_MAX,
                                ));
                            }
                        }
                    }
                }
            }
        }
        roots.extend(
            requests
                .into_iter()
                .filter_map(|path| ProjectPath::new(path).ok())
                .flat_map(|entry| self.versioned_types(metadata, &entry, loader)),
        );
        roots
    }

    /// `CommonJS` candidates include every ESM candidate for this package inventory.
    pub(super) fn unversioned_types(&self, metadata: &PackageMetadata) -> Entry {
        self.types_for_loader(metadata, Loader::CommonJs)
    }

    fn types_for_loader(&self, metadata: &PackageMetadata, loader: Loader) -> Entry {
        package_types_candidates(metadata.package_file(), loader, metadata.package_loader())
            .map_or(Entry::Absent, |candidates| self.first(candidates))
    }
}

/// The entry of a package for one language. `exports` names its file exactly.
pub(super) fn resolve(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    language: ShippedLanguage,
) -> Entry {
    if metadata.exports.is_some() {
        return entry_path(metadata, language).map_or(Entry::Absent, Entry::File);
    }
    match language {
        ShippedLanguage::TypeScript => files.types(metadata),
        ShippedLanguage::JavaScript => files.runtime(metadata.main(), metadata.module.as_deref()),
        _ => Entry::Absent,
    }
}

/// The TypeScript files tried for a runtime spelling in a package target.
pub(super) fn type_substitutions(path: &str) -> Option<impl Iterator<Item = String> + '_> {
    substitutions(path, Spelling::PackageTarget)
}

fn substitutions(path: &str, spelling: Spelling) -> Option<impl Iterator<Item = String> + '_> {
    let (stem, sources, declarations) = declared_extensions(path, spelling)?;
    Some(
        sources
            .iter()
            .chain(declarations)
            .map(move |extension| format!("{stem}{}", extension.as_str())),
    )
}

/// TypeScript's `loadModuleFromFile`: substitute the written extension, then append
/// supported extensions in `CommonJS` mode.
fn type_file_candidates(path: &str, loader: Loader) -> Vec<String> {
    let mut candidates = substitutions(path, Spelling::Relative)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    if loader == Loader::CommonJs {
        candidates
            .extend(TYPES_EXTENSIONS.map(|extension| format!("{path}{}", extension.as_str())));
    }
    candidates
}

/// TypeScript's order for a package's types: the package file its manifest names, then the
/// package's index in `CommonJS` mode, as `loadNodeModuleFromDirectoryWorker` tries them.
/// A `CommonJS` package permits extension and folder lookup for its manifest path in either
/// consumer mode. An ESM import of the package root still tries `index.js`, substituted, when
/// the manifest has no `exports` (moduleNameResolver.ts:3121). The `Module` branch assumes a
/// manifest without `exports`. `None` for a target outside the package.
fn package_types_candidates(
    file: Option<&str>,
    loader: Loader,
    package: Loader,
) -> Option<Vec<String>> {
    let mut candidates = match file {
        Some(file) => written_file_candidates(
            &normalized(file)?,
            if package == Loader::Module {
                loader
            } else {
                Loader::CommonJs
            },
        ),
        None => Vec::new(),
    };
    if loader == Loader::CommonJs {
        candidates.extend(TYPES_EXTENSIONS.map(|extension| format!("index{}", extension.as_str())));
    } else {
        candidates.extend(
            substitutions(
                &format!("index{}", EcmaScriptExtension::Js.as_str()),
                Spelling::Relative,
            )
            .into_iter()
            .flatten(),
        );
    }
    Some(candidates)
}

/// TypeScript's loader for a package path a manifest writes. The package folder itself names
/// only its index.
fn written_file_candidates(path: &str, loader: Loader) -> Vec<String> {
    if path.is_empty() {
        if loader == Loader::Module {
            return Vec::new();
        }
        return TYPES_EXTENSIONS
            .map(|extension| format!("index{}", extension.as_str()))
            .to_vec();
    }
    package_file_candidates(path, false, loader)
}

/// TypeScript's loader for a manifest's package file (`loadFileNameFromPackageJsonField`, then
/// `nodeLoadModuleByRelativeName` with `tryFile` probing). The file is first read as
/// written: exactly with a TypeScript extension, else substituted, keeping declarations for a
/// declarations-only lookup. `CommonJS` mode also tries appended extensions and the file's index.
pub(crate) fn package_file_candidates(
    file: &str,
    declarations_only: bool,
    loader: Loader,
) -> Vec<String> {
    let mut candidates = Vec::new();
    if written_typescript(file) && (is_declaration_file(file) || !declarations_only) {
        candidates.push(file.to_owned());
    } else {
        candidates.extend(
            substitutions(file, Spelling::Relative)
                .into_iter()
                .flatten()
                .filter(|path| !declarations_only || is_declaration_file(path)),
        );
    }
    candidates.extend(type_file_candidates(file, loader));
    if loader == Loader::CommonJs {
        candidates.extend(
            TYPES_EXTENSIONS.map(|extension| format!("{file}/index{}", extension.as_str())),
        );
    }
    candidates
}

/// Node's `LOAD_AS_DIRECTORY` order for a written `main`, or the package's index without
/// one. `None` for a target outside the package.
fn runtime_candidates(main: Option<&str>, directory: &str) -> Option<Vec<String>> {
    let mut candidates = Vec::new();
    if let Some(main) = main.filter(|main| !main.is_empty()) {
        let path = normalized(main)?;
        if !path.is_empty() {
            candidates.extend(runtime_file_candidates(&path));
            candidates.extend(
                RUNTIME_EXTENSIONS.map(|extension| format!("{path}/index{}", extension.as_str())),
            );
        }
    }
    let index = if directory.is_empty() {
        "index".to_owned()
    } else {
        format!("{directory}/index")
    };
    candidates.extend(RUNTIME_EXTENSIONS.map(|extension| format!("{index}{}", extension.as_str())));
    Some(candidates)
}

fn runtime_file_candidates(path: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::once(path.to_owned()).chain(
        RUNTIME_EXTENSIONS
            .into_iter()
            .map(move |extension| format!("{path}{}", extension.as_str())),
    )
}

/// Runtime candidates for a written nested main.
pub(crate) struct NestedRuntimeCandidates {
    pub(crate) paths: Vec<String>,
    pub(crate) explicit_script: bool,
}

/// The nested entries whose runtime choice can use captured path observations.
pub(crate) fn nested_runtime_candidates(
    main: &str,
    directory: &str,
) -> Option<NestedRuntimeCandidates> {
    if main.is_empty() {
        return None;
    }
    let path = folder_path(directory, main)?;
    let explicit_script = match std::path::Path::new(&path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some(extension)
            if [
                EcmaScriptExtension::Js,
                EcmaScriptExtension::Cjs,
                EcmaScriptExtension::Mjs,
            ]
            .iter()
            .any(|known| extension == &known.as_str()[1..]) =>
        {
            true
        }
        None => false,
        Some(_) => return None,
    };
    Some(NestedRuntimeCandidates {
        paths: runtime_candidates(Some(&path), directory)?,
        explicit_script,
    })
}

/// A written path as Node joins it to the package folder: empty and `.` segments vanish and
/// `..` removes the segment before it. `None` when it leaves the package or is absolute.
fn normalized(target: &str) -> Option<String> {
    folder_path("", target)
}

/// A written path joined to its folder, bounded by the selected package or workspace.
pub(crate) fn folder_path(directory: &str, target: &str) -> Option<String> {
    if target.starts_with('/') || target.contains('\\') {
        return None;
    }
    let mut segments = directory
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

/// The paths whose state decides the entry a package manifest names, for the caller to
/// observe. `exports` names its files exactly and requests nothing.
pub(in crate::analyzer) fn build_paths(
    manifest: PackageSource<'_>,
    source_bytes_max: usize,
) -> Option<Vec<ObservationPath>> {
    if manifest.text().len() > source_bytes_max {
        return None;
    }
    let path = manifest.path().as_str();
    let directory = manifest_directory(path)?;
    if !directory.is_empty() {
        let metadata: Manifest = serde_json::from_str(manifest.text()).ok()?;
        let main = metadata.path(PackageFileField::Main)?;
        let candidates = nested_runtime_candidates(main, directory)?;
        return Some(requested_paths(
            candidates
                .paths
                .into_iter()
                .chain(runtime_file_candidates(directory)),
        ));
    }
    let metadata = PackageMetadata::parse(manifest.text())?;
    if metadata.exports.is_some() {
        return None;
    }
    let declared = package_types_candidates(
        metadata.package_file(),
        Loader::CommonJs,
        metadata.package_loader(),
    )
    .unwrap_or_default();
    Some(requested_paths(
        runtime_candidates(metadata.main(), "")
            .unwrap_or_default()
            .into_iter()
            .chain(declared),
    ))
}

fn requested_paths(paths: impl Iterator<Item = String>) -> Vec<ObservationPath> {
    paths
        .filter(|path| ProjectPath::new(path.as_str()).is_ok())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(ObservationPath)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{PackageFiles, PackageSource, Presence, ProjectPath};

    #[test]
    fn manifest_1738_non_string_type_keeps_package_fields() {
        for value in ["1", "true", "[]", "{}", r#""unknown""#] {
            let text = format!(
                r#"{{"type":{value},"name":"fixture","version":"1.0.0","main":"main.js","exports":"./main.js","workspaces":["packages/*"]}}"#
            );
            let manifest: super::Manifest = serde_json::from_str(&text).expect("manifest");
            assert_eq!(manifest.module_type, Some(super::super::ModuleType::Other));
            assert_eq!(
                super::PackageFileFields::package_file(&manifest),
                Some("main.js")
            );
            assert_eq!(
                manifest.get("name").and_then(serde_json::Value::as_str),
                Some("fixture")
            );
            assert_eq!(
                manifest.get("exports").and_then(serde_json::Value::as_str),
                Some("./main.js")
            );
            assert_eq!(
                manifest.get("workspaces"),
                Some(&serde_json::json!(["packages/*"]))
            );
            assert!(super::PackageMetadata::parse(&text).is_some());
        }
    }

    #[test]
    fn package_files_1738_follow_the_importer_and_package_modes() {
        use super::{Entry, Loader, package_types_candidates};
        let paths = ["lib/entry.ts", "lib/entry/index.d.ts", "index.d.ts"]
            .map(|path| ProjectPath::new(path).expect("candidate path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        let observed =
            package_types_candidates(Some("lib/entry"), Loader::CommonJs, Loader::Module)
                .expect("candidates")
                .into_iter()
                .map(|path| (super::ObservationPath(path), None))
                .collect();
        let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
        for (importer, package, expected) in [
            // The ESM package file is not found, so the root `index.js` substitution applies.
            (Loader::Module, Loader::Module, &paths[2]),
            (Loader::Module, Loader::CommonJs, &paths[0]),
            (Loader::CommonJs, Loader::Module, &paths[0]),
            (Loader::CommonJs, Loader::CommonJs, &paths[0]),
        ] {
            let module_type = if package == Loader::Module {
                "module"
            } else {
                "commonjs"
            };
            let metadata = super::PackageMetadata::parse(&format!(r#"{{"name":"fixture","version":"1.0.0","type":"{module_type}","main":"lib/entry"}}"#)).expect("manifest");
            let Entry::File(found) = files.types_for_loader(&metadata, importer) else {
                panic!("importer {importer:?}, package {package:?}")
            };
            assert_eq!(
                &found, expected,
                "importer {importer:?}, package {package:?}"
            );
        }
        for package in [Loader::Module, Loader::CommonJs] {
            for file in [None, Some("missing")] {
                let observed = package_types_candidates(file, Loader::CommonJs, package)
                    .expect("candidates")
                    .into_iter()
                    .map(|path| (super::ObservationPath(path), None))
                    .collect();
                let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
                for loader in [Loader::Module, Loader::CommonJs] {
                    let Entry::File(found) = files.first(
                        package_types_candidates(file, loader, package).expect("candidates"),
                    ) else {
                        panic!("{file:?}, {loader:?}, {package:?}")
                    };
                    assert_eq!(found, paths[2], "{file:?}, {loader:?}, {package:?}");
                }
            }
        }
        assert_eq!(
            package_types_candidates(None, Loader::Module, Loader::Module).expect("candidates"),
            ["index.ts", "index.tsx", "index.d.ts"]
        );
    }

    #[test]
    fn package_files_1738_keep_exact_types_and_extension_substitution_in_esm() {
        use super::{Loader, package_file_candidates};
        for (written, available, expected) in [
            (
                "lib/entry.ts",
                &["lib/entry.ts", "lib/entry.tsx"][..],
                Some("lib/entry.ts"),
            ),
            (
                "lib/entry.js",
                &["lib/entry.d.ts", "lib/entry.js.ts"][..],
                Some("lib/entry.d.ts"),
            ),
            (
                "lib/entry",
                &["lib/entry.ts", "lib/entry/index.d.ts"][..],
                None,
            ),
            (
                "lib/entry.js",
                &["lib/entry.js.ts", "lib/entry.js/index.d.ts"][..],
                None,
            ),
        ] {
            let paths = available
                .iter()
                .map(|path| ProjectPath::new(*path).expect("path"))
                .collect::<Vec<_>>();
            let sources = paths
                .iter()
                .map(|path| PackageSource::new(path, ""))
                .collect::<Vec<_>>();
            let files = PackageFiles::from_sources(&sources, &[], None);
            assert_eq!(
                files
                    .first_type_file(
                        package_file_candidates(written, false, Loader::Module),
                        false
                    )
                    .as_ref()
                    .map(ProjectPath::as_str),
                expected,
                "{written}"
            );
        }
    }

    #[test]
    fn versioned_types_1738_keep_the_importer_loader() {
        use super::{Loader, PackageMetadata};
        let paths =
            ["target/index.d.ts", "exact.d.ts"].map(|path| ProjectPath::new(path).expect("path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        let observed = super::written_file_candidates("target", Loader::CommonJs)
            .into_iter()
            .map(|path| (super::ObservationPath(path), None))
            .collect();
        let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
        for mapping in [
            r#""feature":["target","exact.d.ts"]"#,
            r#""*":["target","exact.d.ts"]"#,
        ] {
            let metadata = PackageMetadata::parse(&format!(
                r#"{{"name":"fixture","version":"1.0.0","type":"module","typesVersions":{{"*":{{{mapping}}}}}}}"#
            )).expect("metadata");
            let entry = ProjectPath::new("feature").expect("entry");
            for (loader, expected) in [(Loader::Module, &paths[1]), (Loader::CommonJs, &paths[0])] {
                assert_eq!(
                    files.versioned_types(&metadata, &entry, loader).as_slice(),
                    std::slice::from_ref(expected)
                );
                assert_eq!(
                    files.versioned_type_roots(&metadata, loader),
                    std::collections::BTreeSet::from([expected.clone()])
                );
            }
        }
    }

    #[test]
    fn versioned_types_pass_over_a_pattern_past_the_path_bound() {
        use super::{Loader, PackageMetadata};
        let path = ProjectPath::new("types/a.d.ts").expect("path");
        let sources = [PackageSource::new(&path, "")];
        let observed = std::collections::BTreeMap::new();
        let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
        let long = "*".repeat(100_000);
        for mapping in [
            r#""lib/*":["types/*"]"#.to_owned(),
            format!(r#""lib/*":["{long}","types/*"]"#),
            format!(r#""{long}":["*"],"lib/*":["types/*"]"#),
        ] {
            let metadata = PackageMetadata::parse(&format!(
                r#"{{"name":"fixture","version":"1.0.0","typesVersions":{{"*":{{{mapping}}}}}}}"#
            ))
            .expect("metadata");
            assert_eq!(
                files.versioned_type_roots(&metadata, Loader::CommonJs),
                std::collections::BTreeSet::from([path.clone()]),
                "{} bytes",
                mapping.len()
            );
        }
    }

    #[test]
    fn root_redirects_1738_keep_the_importer_mode_in_module_packages() {
        use super::Loader;
        let paths = ["index.d.ts", "target/index.d.ts", "exact.d.ts"]
            .map(|path| ProjectPath::new(path).expect("path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        let observed = super::written_file_candidates("target", Loader::CommonJs)
            .into_iter()
            .map(|path| (super::ObservationPath(path), None))
            .collect();
        let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
        for (kind, expected) in [
            ("module", &[&paths[1], &paths[2]][..]),
            ("commonjs", &[&paths[1]][..]),
        ] {
            let metadata = super::PackageMetadata::parse(&format!(
                r#"{{"name":"fixture","version":"1.0.0","type":"{kind}","types":"index.d.ts","typesVersions":{{"*":{{"index.d.ts":["target","exact.d.ts"]}}}}}}"#
            )).expect("metadata");
            let super::Entry::File(entry) = files.unversioned_types(&metadata) else {
                panic!("types entry")
            };
            let found = metadata
                .root_redirect_loaders()
                .iter()
                .flat_map(|loader| files.versioned_types(&metadata, &entry, *loader))
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(found, expected.iter().copied().cloned().collect(), "{kind}");
        }
    }

    #[test]
    fn relative_directories_1738_follow_the_importer_mode() {
        let manifest = ProjectPath::new("package.json").expect("manifest");
        let config = ProjectPath::new("tsconfig.json").expect("config");
        let nested_manifest = ProjectPath::new("folder/package.json").expect("folder manifest");
        let paths = [
            "folder/main.d.ts",
            "folder/index.d.ts",
            "file.d.mts",
            "bare/index.d.ts",
        ]
        .map(|path| ProjectPath::new(path).expect("source path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        for (options, importer, package, expected) in [
            (
                r#"{"moduleResolution":"node16"}"#,
                "main.d.ts",
                "module",
                None,
            ),
            (
                r#"{"moduleResolution":"nodenext"}"#,
                "main.d.mts",
                "commonjs",
                None,
            ),
            (r#"{"module":"NodeNext"}"#, "main.d.ts", "module", None),
            (
                r#"{"moduleResolution":"node16"}"#,
                "main.d.cts",
                "module",
                Some(&paths[0]),
            ),
            (
                r#"{"moduleResolution":"nodenext"}"#,
                "main.d.ts",
                "commonjs",
                Some(&paths[0]),
            ),
            (
                r#"{"moduleResolution":"bundler","module":"nodenext"}"#,
                "main.d.mts",
                "module",
                Some(&paths[0]),
            ),
            (
                r#"{"moduleResolution":"node10"}"#,
                "main.d.mts",
                "module",
                Some(&paths[0]),
            ),
        ] {
            let manifest_text = format!(r#"{{"type":"{package}"}}"#);
            let config_text = format!(r#"{{"compilerOptions":{options}}}"#);
            let context = [
                PackageSource::new(&manifest, &manifest_text),
                PackageSource::new(&config, &config_text),
                PackageSource::new(
                    &nested_manifest,
                    r#"{"type":"commonjs","types":"main.d.ts"}"#,
                ),
            ];
            let files = PackageFiles::from_sources(&sources, &context, None);
            let from = ProjectPath::new(importer).expect("importer");
            assert_eq!(
                files.relative_type_module(&from, "./folder").as_ref(),
                expected,
                "{options}, {importer}, {package}"
            );
            assert_eq!(
                files.relative_type_module(&from, "./file.mjs").as_ref(),
                Some(&paths[2])
            );
            assert_eq!(
                files.relative_type_module(&from, "./bare").as_ref(),
                expected.map(|_| &paths[3]),
                "implicit index: {options}, {importer}, {package}"
            );
        }
    }

    #[test]
    fn indexed_sources_are_the_selected_paths_and_context_only_establishes_presence() {
        let path = ProjectPath::new("lib/file.ts").expect("source path");
        let metadata = ProjectPath::new("lib/package.json").expect("metadata path");
        let missing = ProjectPath::new("lib/other.ts").expect("missing path");
        let sources = [PackageSource::new(&path, "one")];
        let context = [PackageSource::new(&metadata, "{}")];
        let files = PackageFiles::from_sources(&sources, &context, None);
        assert!(
            files.contains_source(&path),
            "a selected source is captured"
        );
        assert!(
            !files.contains_source(&metadata),
            "a context-only file supplies no selected source"
        );
        assert!(
            !files.contains_source(&missing),
            "an absent path is no source"
        );
        assert!(matches!(files.presence(metadata.as_str()), Presence::File));
        assert!(matches!(files.presence("lib"), Presence::NoFile));
        assert!(matches!(
            files.presence(missing.as_str()),
            Presence::Unknown
        ));
    }

    #[test]
    fn a_nested_main_names_runtime_candidates_only_when_it_is_written() {
        assert!(super::nested_runtime_candidates("", "lib").is_none());
        assert!(super::nested_runtime_candidates("main.ts", "lib").is_none());
        let script = super::nested_runtime_candidates("main.js", "lib").expect("written script");
        assert!(script.explicit_script);
        assert_eq!(
            script.paths.first().map(String::as_str),
            Some("lib/main.js")
        );
        let folder = super::nested_runtime_candidates("dist", "lib").expect("written folder");
        assert!(!folder.explicit_script);
        assert!(folder.paths.iter().any(|path| path == "lib/dist/index.js"));
        assert_eq!(
            folder.paths.last().map(String::as_str),
            Some("lib/index.node")
        );
    }
    #[test]
    fn relative_folder_1721_follows_typescript_manifest_order() {
        let from = ProjectPath::new("index.d.ts").expect("entry path");
        let manifest_path = ProjectPath::new("g/package.json").expect("manifest path");
        let paths = [
            "g/index.d.ts",
            "g/lib.d.ts",
            "g/main.d.ts",
            "g/sub/index.d.ts",
        ]
        .map(|path| ProjectPath::new(path).expect("candidate path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        for (manifest, expected) in [
            ("{}", &paths[0]),
            ("invalid json", &paths[0]),
            (r#"{"types":"missing.d.ts"}"#, &paths[0]),
            (r#"{"main":"missing.js"}"#, &paths[0]),
            (r#"{"types":"missing.d.ts","main":"main.js"}"#, &paths[0]),
            (r#"{"types":"lib.ts"}"#, &paths[1]),
            (r#"{"types":"lib.d.ts","main":"main.js"}"#, &paths[1]),
            (r#"{"typings":"lib.d.ts"}"#, &paths[1]),
            (r#"{"types":"main.d.ts","typings":"lib.d.ts"}"#, &paths[1]),
            (r#"{"typings":"","types":"lib.d.ts"}"#, &paths[1]),
            (r#"{"types":"","main":"main.js"}"#, &paths[2]),
            (r#"{"types":1,"main":"main.js"}"#, &paths[2]),
            (r#"{"main":"main.js"}"#, &paths[2]),
            (r#"{"main":"sub"}"#, &paths[3]),
            (r#"{"types":"sub"}"#, &paths[3]),
        ] {
            let context = [PackageSource::new(&manifest_path, manifest)];
            let files = PackageFiles::from_sources(&sources, &context, None);
            for declarations_only in [true, false] {
                assert_eq!(
                    files
                        .relative_module(&from, "./g", declarations_only)
                        .as_ref(),
                    Some(expected),
                    "{manifest}, declarations only: {declarations_only}"
                );
            }
        }
        let files = PackageFiles::from_sources(&sources, &[], None);
        assert_eq!(
            files.reference_types(&from, "./g").as_ref(),
            Some(&paths[0])
        );
    }

    #[test]
    fn reference_path_1721_probes_extensions_without_exact_name_or_directory() {
        let from = ProjectPath::new("index.d.ts").expect("entry path");
        let paths = [
            "g",
            "g.ts",
            "g.tsx",
            "g.d.ts",
            "g/index.d.ts",
            ".hidden.ts",
            "folder/index.d.ts",
        ]
        .map(|path| ProjectPath::new(path).expect("candidate path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        let files = PackageFiles::from_sources(&sources, &[], None);
        assert_eq!(files.reference_path(&from, "g").as_ref(), Some(&paths[1]));
        assert!(files.reference_path(&from, ".hidden").is_none());
        assert!(files.reference_path(&from, "folder").is_none());
        assert_eq!(
            files.reference_path(&from, "g.d.ts").as_ref(),
            Some(&paths[3])
        );
    }

    #[test]
    fn package_types_1723_follow_typescript_field_order() {
        let paths = [
            "lib/entry/index.d.ts",
            "main.d.ts",
            "typings.d.ts",
            "types.d.ts",
        ]
        .map(|path| ProjectPath::new(path).expect("candidate path"));
        let sources = paths.each_ref().map(|path| PackageSource::new(path, ""));
        let files = PackageFiles::from_sources(&sources, &[], None);
        for (fields, expected) in [
            (
                r#""typings":"typings.d.ts","types":"types.d.ts""#,
                "typings.d.ts",
            ),
            (
                r#""types":"types.d.ts","typings":"typings.d.ts""#,
                "typings.d.ts",
            ),
            (r#""typings":"","types":"types.d.ts""#, "types.d.ts"),
            (r#""typings":1,"types":"types.d.ts""#, "types.d.ts"),
            (r#""types":1,"main":"main.d.ts""#, "main.d.ts"),
            (
                r#""typings":null,"types":"","main":"main.d.ts""#,
                "main.d.ts",
            ),
        ] {
            let manifest = format!(r#"{{"name":"beacon","version":"1.0.0",{fields}}}"#);
            let metadata = super::PackageMetadata::parse(&manifest).expect("captured metadata");
            let super::Entry::File(path) = files.unversioned_types(&metadata) else {
                panic!("{manifest} names no types entry");
            };
            assert_eq!(path.as_str(), expected, "{manifest}");
            let reader: super::Manifest = serde_json::from_str(&manifest).expect("manifest");
            assert_eq!(
                super::PackageFileFields::package_file(&reader),
                Some(expected),
                "{manifest}"
            );
            assert_eq!(
                super::PackageFileFields::package_file(&metadata),
                Some(expected),
                "{manifest}"
            );
        }
    }

    #[test]
    fn package_types_1723_probe_an_extensionless_file_in_typescript_order() {
        assert_eq!(
            super::package_types_candidates(
                Some("./lib/entry"),
                super::Loader::CommonJs,
                super::Loader::CommonJs
            )
            .expect("package path"),
            [
                "lib/entry.ts",
                "lib/entry.tsx",
                "lib/entry.d.ts",
                "lib/entry/index.ts",
                "lib/entry/index.tsx",
                "lib/entry/index.d.ts",
                "index.ts",
                "index.tsx",
                "index.d.ts",
            ]
        );
        let path = ProjectPath::new("lib/entry/index.d.ts").expect("candidate path");
        let sources = [PackageSource::new(&path, "")];
        let observed = [
            "lib/entry.ts",
            "lib/entry.tsx",
            "lib/entry.d.ts",
            "lib/entry/index.ts",
            "lib/entry/index.tsx",
        ]
        .map(|missing| (super::ObservationPath(missing.to_owned()), None))
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
        let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
        let metadata = super::PackageMetadata::parse(
            r#"{"name":"beacon","version":"1.0.0","typings":"lib/entry"}"#,
        )
        .expect("captured metadata");
        assert!(matches!(
            files.unversioned_types(&metadata),
            super::Entry::File(found) if found == path
        ));
    }

    #[test]
    fn package_types_1723_load_a_runtime_main_with_extension_substitution() {
        let declaration = ProjectPath::new("index.d.ts").expect("declaration path");
        let sources = [PackageSource::new(&declaration, "")];
        let observed = ["index.ts", "index.tsx"]
            .map(|missing| (super::ObservationPath(missing.to_owned()), None))
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        let files = PackageFiles::from_sources(&sources, &[], Some(&observed));
        let metadata = super::PackageMetadata::parse(
            r#"{"name":"beacon","version":"1.0.0","main":"index.js"}"#,
        )
        .expect("captured metadata");
        assert!(matches!(
            files.unversioned_types(&metadata),
            super::Entry::File(found) if found == declaration
        ));
    }
}
