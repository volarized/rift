//! What each captured Python file declares and re-exports at its module, kept with the facts
//! it was prepared from: an edit prepares the edited files, and every other file whose
//! module stands keeps its own.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use get_size2::{GetSize as _, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_syntax::{SyntaxFacts, SyntaxLimits};

use super::super::{CapturedWorkspace, SelectedFile, python_anchors};
use super::exports::{Reexport, established_module, requests};
use crate::{ModulePlacementInput, PackageSource};

/// One Python file prepared as one module. It follows from the file's syntax facts, its
/// module and the syntax bounds alone, never from another file.
#[derive(Debug)]
pub(in crate::analyzer::module) struct FileModule {
    /// The module the file was placed at, or its script path.
    module: Vec<String>,
    anchors: Arc<BTreeMap<String, SymbolAddress>>,
    /// The module Python imports can name the file by.
    established: Option<Vec<String>>,
    reexports: Vec<Reexport>,
    /// Whether a relative import climbs past the top level of its package.
    unresolved: bool,
}

impl FileModule {
    fn capture(
        input: &ModulePlacementInput<'_>,
        file: &SelectedFile<'_>,
        source: PackageSource<'_>,
        module: Vec<String>,
        earlier: Option<&Self>,
    ) -> Self {
        let known = earlier
            .filter(|earlier| earlier.module == module)
            .map(|earlier| earlier.anchors.as_ref());
        let anchors = python_anchors(input, file.syntax, source, &module, known);
        let established = established_module(file, source, &anchors);
        let mut unresolved = false;
        let reexports = established.as_deref().map_or_else(Vec::new, |module| {
            requests(input, file, module, &mut unresolved)
        });
        Self {
            module,
            anchors: Arc::new(anchors),
            established,
            reexports,
            unresolved,
        }
    }

    pub(in crate::analyzer::module) fn module(&self) -> &[String] {
        &self.module
    }

    pub(in crate::analyzer::module) const fn anchors(
        &self,
    ) -> &Arc<BTreeMap<String, SymbolAddress>> {
        &self.anchors
    }

    pub(in crate::analyzer::module) fn established(&self) -> Option<&[String]> {
        self.established.as_deref()
    }

    pub(in crate::analyzer::module) fn reexports(&self) -> &[Reexport] {
        &self.reexports
    }

    pub(in crate::analyzer::module) const fn unresolved(&self) -> bool {
        self.unresolved
    }

    fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (module, tracker) = self.module.get_heap_size_with_tracker(tracker);
        let (established, tracker) = self.established.get_heap_size_with_tracker(tracker);
        let (anchors, tracker) =
            rift_protocol::retained_arc_material(&self.anchors, tracker, |anchors, tracker| {
                rift_protocol::retained_map_material(
                    anchors,
                    tracker,
                    get_size2::GetSize::get_heap_size_with_tracker,
                )
            });
        let (reexports, tracker) = rift_protocol::retained_sequence_material(
            self.reexports.iter(),
            self.reexports
                .capacity()
                .saturating_mul(std::mem::size_of::<Reexport>()),
            tracker,
            Reexport::retained,
        );
        (
            [module, established, anchors, reexports]
                .into_iter()
                .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

#[derive(Debug)]
struct File {
    facts: Weak<SyntaxFacts>,
    module: Arc<FileModule>,
}

impl File {
    fn retained<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = 0usize;
        if self.facts.strong_count() == 0 && tracker.track(self.facts.as_ptr().cast::<()>()) {
            bytes = bytes.saturating_add(
                std::mem::size_of::<SyntaxFacts>() + 2 * std::mem::size_of::<usize>(),
            );
        }
        let (module, tracker) =
            rift_protocol::retained_arc_material(&self.module, tracker, FileModule::retained);
        (bytes.saturating_add(module), tracker)
    }
}

/// The prepared Python files of one captured workspace.
#[derive(Debug)]
pub(crate) struct PythonModuleCache {
    owner: SymbolNamespace,
    /// The bounds a file with syntax errors was validated under.
    limits: SyntaxLimits,
    files: BTreeMap<ProjectPath, File>,
}

impl PythonModuleCache {
    /// Recheck only the edited module, under the same package and imports.
    pub(crate) fn unchanged_module(
        &self,
        input: &ModulePlacementInput<'_>,
        file: &SelectedFile<'_>,
    ) -> bool {
        let Some(old) = self.files.get(file.path).map(|row| row.module.as_ref()) else {
            return false;
        };
        if !old.reexports.is_empty() {
            return false;
        }
        let now = FileModule::capture(
            input,
            file,
            PackageSource::new(file.path, file.source),
            old.module.clone(),
            Some(old),
        );
        now.reexports.is_empty()
            && old.unresolved == now.unresolved
            && old.established == now.established
            && old.anchors == now.anchors
    }

    pub(crate) fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (owner, tracker) = self.owner.get_heap_size_with_tracker(tracker);
        let (files, tracker) =
            rift_protocol::retained_map_material(&self.files, tracker, File::retained);
        (owner.saturating_add(files), tracker)
    }

    /// Whether both hold the one preparation of the file at `path`.
    #[cfg(test)]
    pub(crate) fn shares_file(&self, other: &Self, path: &ProjectPath) -> bool {
        self.files
            .get(path)
            .zip(other.files.get(path))
            .is_some_and(|(mine, theirs)| Arc::ptr_eq(&mine.module, &theirs.module))
    }

    /// The addresses of the file at `path`, and how many of them `earlier` made.
    #[cfg(test)]
    pub(crate) fn addresses(
        &self,
        earlier: &Self,
        path: &ProjectPath,
    ) -> (&BTreeMap<String, SymbolAddress>, usize) {
        let own = self.files[path].module.anchors.as_ref();
        let taken = earlier.files.get(path).map_or(0, |held| {
            own.iter()
                .filter(|(name, address)| {
                    held.module.anchors.get(*name).is_some_and(|held| {
                        std::ptr::eq(held.as_str().as_ptr(), address.as_str().as_ptr())
                    })
                })
                .count()
        });
        (own, taken)
    }
}

/// One pass over the Python files of a package or a captured workspace.
pub(in crate::analyzer::module) struct Preparation<'a> {
    workspace: Option<&'a CapturedWorkspace<'a>>,
    prior: Option<&'a PythonModuleCache>,
    next: PythonModuleCache,
    reused: usize,
}

impl<'a> Preparation<'a> {
    pub(in crate::analyzer::module) fn new(
        input: &ModulePlacementInput<'_>,
        workspace: Option<&'a CapturedWorkspace<'a>>,
    ) -> Self {
        let next = PythonModuleCache {
            owner: input.namespace().clone(),
            limits: input.syntax(),
            files: BTreeMap::new(),
        };
        Self {
            workspace,
            prior: workspace
                .and_then(|workspace| workspace.python)
                .filter(|prior| prior.owner == next.owner && prior.limits == next.limits),
            next,
            reused: 0,
        }
    }

    /// The selected file at `position` prepared as `module`.
    pub(in crate::analyzer::module) fn file(
        &mut self,
        input: &ModulePlacementInput<'_>,
        (position, file): (usize, &SelectedFile<'_>),
        source: PackageSource<'_>,
        module: Vec<String>,
    ) -> Arc<FileModule> {
        // A source with a physical unit of its own is no file of the workspace.
        let document = self
            .workspace
            .and_then(|workspace| workspace.documents.get(position))
            .filter(|document| {
                source.source_unit().is_none()
                    && document.path() == file.path
                    && std::ptr::eq(document.syntax(), file.syntax)
            });
        let Some(document) = document else {
            return Arc::new(FileModule::capture(input, file, source, module, None));
        };
        let earlier = self.prior.and_then(|prior| prior.files.get(file.path));
        let held = earlier.filter(|held| {
            std::ptr::eq(held.facts.as_ptr(), file.syntax) && held.module.module == module
        });
        let prepared = if let Some(held) = held {
            self.reused += 1;
            Arc::clone(&held.module)
        } else {
            let earlier = earlier.map(|earlier| earlier.module.as_ref());
            Arc::new(FileModule::capture(input, file, source, module, earlier))
        };
        self.next.files.insert(
            file.path.clone(),
            File {
                facts: Arc::downgrade(document.syntax_facts()),
                module: Arc::clone(&prepared),
            },
        );
        prepared
    }

    /// What a later capture of the workspace takes unchanged files from.
    pub(in crate::analyzer::module) fn finish(self) -> Option<Arc<PythonModuleCache>> {
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.python_namespace_cache",
            files = self.next.files.len(),
            reused = self.reused,
            "local Python namespaces prepared"
        );
        (!self.next.files.is_empty()).then(|| Arc::new(self.next))
    }
}
