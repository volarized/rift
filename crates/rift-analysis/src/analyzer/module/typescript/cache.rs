//! Per-file relative-module identities before global conflict and visibility checks.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};

use get_size2::{GetSize as _, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::identity::SymbolNamespace;
use rift_syntax::{ScopedIdentityAnchors, SyntaxFacts};

use super::{
    ExportBinding, PreparedModule, ScopedCheck, SelectedFile, prepare_file, prepare_with,
    scope_prefix,
};
use crate::{IndexedFile, ModulePlacementInput};

#[derive(Debug)]
struct File {
    facts: Weak<SyntaxFacts>,
    module: Arc<FileModuleFacts>,
}

#[derive(Debug)]
struct FileModuleFacts {
    reexport_work: OnceLock<usize>,
    anchors: Arc<BTreeMap<String, SymbolAddress>>,
    scoped: Option<Arc<ScopedIdentityAnchors>>,
    common_scope_end: Option<u16>,
    exports: Vec<ExportBinding>,
    unresolved: bool,
}

impl File {
    fn matches(&self, document: &IndexedFile) -> bool {
        std::ptr::eq(self.facts.as_ptr(), document.syntax())
    }

    fn retained<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = 0usize;
        if self.facts.strong_count() == 0 && tracker.track(self.facts.as_ptr().cast::<()>()) {
            bytes = bytes.saturating_add(
                std::mem::size_of::<SyntaxFacts>() + 2 * std::mem::size_of::<usize>(),
            );
        }
        let (namespace, tracker) =
            rift_protocol::retained_arc_material(&self.module, tracker, FileModuleFacts::retained);
        (bytes.saturating_add(namespace), tracker)
    }
}

impl FileModuleFacts {
    fn capture(input: &ModulePlacementInput<'_>, file: &SelectedFile<'_>) -> Self {
        let mut prepared = PreparedModule::default();
        let module = format!("./{}", file.path.as_str());
        prepare_file(input, file, &module, &mut prepared);
        let anchors = prepared
            .anchors
            .remove(file.path.as_str())
            .unwrap_or_default();
        let common_scope_end = anchors
            .values()
            .next()
            .and_then(scope_prefix)
            .filter(|prefix| anchors.values().all(|id| scope_prefix(id) == Some(*prefix)))
            .and_then(|prefix| u16::try_from(prefix.len()).ok());
        Self {
            reexport_work: OnceLock::new(),
            anchors,
            scoped: prepared.scoped_anchors.remove(file.path.as_str()),
            common_scope_end,
            exports: prepared.exports,
            unresolved: prepared.unresolved_exports,
        }
    }

    fn common_scope<'a>(
        &'a self,
        current: &Arc<BTreeMap<String, SymbolAddress>>,
    ) -> Option<&'a str> {
        if !Arc::ptr_eq(&self.anchors, current) {
            return None;
        }
        self.anchors
            .values()
            .next()?
            .as_str()
            .get(..usize::from(self.common_scope_end?))
    }

    fn append(&self, path: &ProjectPath, prepared: &mut PreparedModule) {
        prepared
            .anchors
            .insert(path.as_str().to_owned(), Arc::clone(&self.anchors));
        if let Some(scoped) = &self.scoped {
            prepared
                .scoped_anchors
                .insert(path.as_str().to_owned(), Arc::clone(scoped));
        }
        prepared.exports.extend_from_slice(&self.exports);
        prepared.unresolved_exports |= self.unresolved;
    }

    fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (anchors, tracker) = retained_anchors(&self.anchors, tracker);
        let (scoped, tracker) = match &self.scoped {
            Some(scoped) => retained_scopes(scoped, tracker),
            None => (0, tracker),
        };
        let (exports, tracker) = rift_protocol::retained_sequence_material(
            self.exports.iter(),
            self.exports
                .capacity()
                .saturating_mul(std::mem::size_of::<ExportBinding>()),
            tracker,
            |row, tracker| {
                let (identity, tracker) = row.identity.get_heap_size_with_tracker(tracker);
                let (target, tracker) = row.target.get_heap_size_with_tracker(tracker);
                let (binding, tracker) = row.binding.get_heap_size_with_tracker(tracker);
                (
                    [
                        identity,
                        target,
                        binding,
                        row.path.capacity(),
                        row.target_path.capacity(),
                        row.target_qualified_name.capacity(),
                        row.name.capacity(),
                        row.qualified_name.capacity(),
                    ]
                    .into_iter()
                    .fold(0usize, usize::saturating_add),
                    tracker,
                )
            },
        );
        (
            [anchors, scoped, exports]
                .into_iter()
                .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

fn retained_anchors<T: GetSizeTracker>(
    anchors: &Arc<BTreeMap<String, SymbolAddress>>,
    tracker: T,
) -> (usize, T) {
    rift_protocol::retained_arc_material(anchors, tracker, |anchors, tracker| {
        rift_protocol::retained_map_material(
            anchors,
            tracker,
            get_size2::GetSize::get_heap_size_with_tracker,
        )
    })
}

fn retained_scopes<T: GetSizeTracker>(
    scoped: &Arc<ScopedIdentityAnchors>,
    tracker: T,
) -> (usize, T) {
    rift_protocol::retained_arc_material(scoped, tracker, |scoped, tracker| {
        rift_protocol::retained_map_material(scoped, tracker, |ranges, tracker| {
            rift_protocol::retained_map_material(
                ranges,
                tracker,
                get_size2::GetSize::get_heap_size_with_tracker,
            )
        })
    })
}

impl ScopedCheck {
    fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (anchors, tracker) =
            rift_protocol::retained_map_material(&self.anchors, tracker, retained_anchors);
        let (scoped, tracker) =
            rift_protocol::retained_map_material(&self.scoped, tracker, retained_scopes);
        let (exported, tracker) = self.exported.get_heap_size_with_tracker(tracker);
        let (refused, tracker) = rift_protocol::retained_map_material(
            &self.refused,
            tracker,
            get_size2::GetSize::get_heap_size_with_tracker,
        );
        (
            [anchors, scoped, exported, refused]
                .into_iter()
                .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

#[derive(Debug)]
pub(crate) struct TypeScriptModuleCache {
    owner: SymbolNamespace,
    files: BTreeMap<ProjectPath, File>,
    scoped: Arc<ScopedCheck>,
}

impl TypeScriptModuleCache {
    /// A successful lookup-table charge for this path and its captured provider facts.
    pub(crate) fn reexport_work(
        &self,
        path: &ProjectPath,
        facts: &Arc<SyntaxFacts>,
    ) -> Option<&OnceLock<usize>> {
        let file = self.files.get(path)?;
        (file.facts.as_ptr() == Arc::as_ptr(facts)).then_some(&file.module.reexport_work)
    }

    /// The one scope of every name of the file at `path`, while `anchors` are the names that
    /// were prepared from the file alone.
    pub(crate) fn scope_of(
        &self,
        path: &str,
        anchors: &Arc<BTreeMap<String, SymbolAddress>>,
    ) -> Option<&str> {
        self.files.get(path)?.module.common_scope(anchors)
    }

    pub(crate) fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (owner, tracker) = self.owner.get_heap_size_with_tracker(tracker);
        let (files, tracker) =
            rift_protocol::retained_map_material(&self.files, tracker, File::retained);
        let (scoped, tracker) =
            rift_protocol::retained_arc_material(&self.scoped, tracker, ScopedCheck::retained);
        (
            [owner, files, scoped]
                .into_iter()
                .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

#[rift_tracing::timed("analysis.typescript_namespace", component = "analysis")]
pub(in crate::analyzer::module) fn prepare_captured(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    documents: &[&IndexedFile],
    previous: Option<&TypeScriptModuleCache>,
) -> (PreparedModule, Option<Arc<TypeScriptModuleCache>>) {
    let prior = previous.filter(|prior| &prior.owner == input.namespace());
    let mut files = BTreeMap::new();
    let mut reused = 0usize;
    let mut prepared = prepare_with(input, selected, |position, selected, prepared| {
        let Some(document) = documents.get(position).filter(|document| {
            document.path() == selected.path
                && std::ptr::eq(document.syntax(), selected.syntax)
                && std::ptr::eq(document.source(), selected.source)
        }) else {
            let module = format!("./{}", selected.path.as_str());
            prepare_file(input, selected, &module, prepared);
            return;
        };
        let file = if let Some(file) = prior
            .and_then(|prior| prior.files.get(selected.path))
            .filter(|file| file.matches(document))
        {
            reused += 1;
            Arc::clone(&file.module)
        } else {
            Arc::new(FileModuleFacts::capture(input, selected))
        };
        file.append(selected.path, prepared);
        files.insert(
            selected.path.clone(),
            File {
                facts: Arc::downgrade(document.syntax_facts()),
                module: file,
            },
        );
    });
    let held = prior
        .map(|prior| &prior.scoped)
        .filter(|check| check.holds_for(&prepared));
    let scoped = held.map_or_else(
        || {
            Arc::new(ScopedCheck::of(&prepared, |path, anchors, candidates| {
                files
                    .get(path)
                    .and_then(|file: &File| file.module.common_scope(anchors))
                    .is_none_or(|prefix| candidates.contains(prefix))
            }))
        },
        Arc::clone,
    );
    scoped.apply(&mut prepared);
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.typescript_namespace_cache",
        files = files.len(),
        reused,
        scoped_identities_checked = held.is_none(),
        "local TypeScript and JavaScript namespaces prepared"
    );
    let cached = (!files.is_empty()).then(|| {
        Arc::new(TypeScriptModuleCache {
            owner: input.namespace().clone(),
            files,
            scoped,
        })
    });
    (prepared, cached)
}

#[cfg(test)]
mod tests;
