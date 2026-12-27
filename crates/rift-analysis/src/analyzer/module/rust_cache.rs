//! Reuses Rust namespace preparation when a workspace changes only ECMAScript source.

use std::sync::{Arc, Weak};

use rift_core::FileKey;
use rift_syntax::{EcmaScriptExtension, ShippedLanguage, SyntaxFacts};

use crate::{ArchiveMemberKind, IndexedFile, ModulePlacementInput};

use super::{
    CapturedWorkspace, CargoManifests, PreparedModule, PythonModuleCache, SelectedFile,
    TypeScriptModuleCache, finish_context, manifest_directory, prepare_partitions, rust,
};

#[derive(Debug)]
pub(crate) struct RustModuleCache {
    inventory: Arc<Inventory>,
    sources: Vec<SourceWitness>,
    prepared: Arc<PreparedModule>,
}

/// Shared source and provider facts selected by the captured file's identity.
type SourceWitness = (Weak<String>, Weak<SyntaxFacts>);

impl RustModuleCache {
    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = self
            .sources
            .capacity()
            .saturating_mul(std::mem::size_of::<SourceWitness>());
        for (source, facts) in &self.sources {
            if source.strong_count() == 0 && tracker.track(source.as_ptr().cast::<()>()) {
                bytes = bytes.saturating_add(
                    std::mem::size_of::<String>() + 2 * std::mem::size_of::<usize>(),
                );
            }
            if facts.strong_count() == 0 && tracker.track(facts.as_ptr().cast::<()>()) {
                bytes = bytes.saturating_add(
                    std::mem::size_of::<SyntaxFacts>() + 2 * std::mem::size_of::<usize>(),
                );
            }
        }
        let (prepared, tracker) = rift_protocol::retained_arc_material(
            &self.prepared,
            tracker,
            Self::retained_preparation,
        );
        let (inventory, tracker) = rift_protocol::retained_arc_material(
            &self.inventory,
            tracker,
            Inventory::retained_size,
        );
        (
            bytes.saturating_add(prepared).saturating_add(inventory),
            tracker,
        )
    }

    pub(crate) fn shares_preparation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.prepared, &other.prepared)
    }

    #[cfg(test)]
    pub(crate) fn prepared(&self) -> &PreparedModule {
        &self.prepared
    }

    /// Whether this preparation was kept from `other` rather than rebuilt: a rebuild
    /// allocates the anchors of each file afresh, a kept one shares them.
    #[cfg(test)]
    pub(crate) fn shares_anchors(&self, other: &Self) -> bool {
        let (mine, theirs) = (&self.prepared.anchors, &other.prepared.anchors);
        !mine.is_empty()
            && mine.len() == theirs.len()
            && mine
                .iter()
                .zip(theirs)
                .all(|((path, anchors), (other, kept))| path == other && Arc::ptr_eq(anchors, kept))
    }

    fn retained_preparation<T: get_size2::GetSizeTracker>(
        prepared: &PreparedModule,
        tracker: T,
    ) -> (usize, T) {
        use get_size2::GetSize as _;
        let (anchors, tracker) =
            rift_protocol::retained_map_material(&prepared.anchors, tracker, |anchors, tracker| {
                rift_protocol::retained_arc_material(anchors, tracker, |anchors, tracker| {
                    rift_protocol::retained_map_material(
                        anchors,
                        tracker,
                        get_size2::GetSize::get_heap_size_with_tracker,
                    )
                })
            });
        let (modules, tracker) = prepared.rust_modules.get_heap_size_with_tracker(tracker);
        let (outside, tracker) = prepared.outside_modules.get_heap_size_with_tracker(tracker);
        let (crates, tracker) = prepared.rust_crates.get_heap_size_with_tracker(tracker);
        let (bindings, tracker) = prepared
            .binding_dependents
            .get_heap_size_with_tracker(tracker);
        let (aliases, tracker) = prepared
            .alias_visibilities
            .get_heap_size_with_tracker(tracker);
        let mut tracker = tracker;
        let mut exports = prepared
            .exports
            .capacity()
            .saturating_mul(std::mem::size_of::<super::ExportBinding>());
        for row in &prepared.exports {
            let (identity, next) = row.identity.get_heap_size_with_tracker(tracker);
            let (target, next) = row.target.get_heap_size_with_tracker(next);
            tracker = next;
            for material in [
                identity,
                target,
                row.path.capacity(),
                row.target_path.capacity(),
                row.target_qualified_name.capacity(),
                row.name.capacity(),
                row.qualified_name.capacity(),
                row.binding.container.as_ref().map_or(0, String::capacity),
            ] {
                exports = exports.saturating_add(material);
            }
        }
        (
            [
                anchors, modules, outside, crates, bindings, aliases, exports,
            ]
            .into_iter()
            .fold(0, usize::saturating_add),
            tracker,
        )
    }
}

pub(crate) struct CapturedModules {
    pub(crate) prepared: PreparedModule,
    pub(crate) rust: Option<Arc<RustModuleCache>>,
    pub(crate) typescript: Option<Arc<TypeScriptModuleCache>>,
    pub(crate) python: Option<Arc<PythonModuleCache>>,
}

/// What earlier captures of the workspace prepared, by language.
pub(crate) struct HeldModules<'a> {
    pub(crate) rust: Option<&'a Arc<RustModuleCache>>,
    pub(crate) typescript: Option<&'a TypeScriptModuleCache>,
    pub(crate) python: Option<&'a PythonModuleCache>,
    pub(crate) documents: &'a super::HeldDocumentAnchors<'a>,
}

pub(crate) fn prepare_captured_context(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    documents: &[&IndexedFile],
    held: &HeldModules<'_>,
) -> CapturedModules {
    let (held_rust, held_typescript) = (held.rust, held.typescript);
    let ((prepared, typescript), (rust, rust_cache, outcome)) = prepare_partitions(
        || super::typescript::cache::prepare_captured(input, selected, documents, held_typescript),
        || prepare_rust(input, selected, documents, held_rust),
    );
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.rust_module_cache",
        reused = outcome == "reused",
        outcome,
        "Prepared captured Rust namespaces"
    );
    let workspace = CapturedWorkspace {
        documents,
        python: held.python,
        anchors: held.documents,
    };
    let (prepared, python) = finish_context(input, selected, prepared, rust, Some(&workspace));
    CapturedModules {
        prepared,
        rust: rust_cache,
        typescript,
        python,
    }
}

fn prepare_rust(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    documents: &[&IndexedFile],
    previous: Option<&Arc<RustModuleCache>>,
) -> (PreparedModule, Option<Arc<RustModuleCache>>, &'static str) {
    let Some(inventory) = inventory_key(input, documents) else {
        return (rust::prepare(input, selected), None, "scope");
    };
    let outcome = match reuse_preparation(previous, &inventory, documents) {
        Ok(held) => return (held.prepared.as_ref().clone(), Some(held), "reused"),
        Err(outcome) => outcome,
    };
    let prepared = rust::prepare(input, selected);
    // The captured workspace places Rust anchors, modules, the placements of files several
    // crates reach, the declarations macros generate, and aliases. Package projection uses
    // the other products and still takes the ordinary namespace path.
    let cached = PreparedModule {
        anchors: prepared.anchors.clone(),
        rust_modules: prepared.rust_modules.clone(),
        outside_modules: prepared.outside_modules.clone(),
        rust_crates: prepared.rust_crates.clone(),
        shared_rust_modules: prepared.shared_rust_modules.clone(),
        rust_macro_items: prepared.rust_macro_items.clone(),
        binding_dependents: Arc::clone(&prepared.binding_dependents),
        alias_visibilities: prepared.alias_visibilities.clone(),
        exports: prepared.exports.clone(),
        unresolved_exports: prepared.unresolved_exports,
        ..PreparedModule::default()
    };
    let held = Arc::new(RustModuleCache {
        inventory,
        sources: source_witnesses(documents),
        prepared: Arc::new(cached),
    });
    (prepared, Some(held), outcome)
}

/// Keeps the previous preparation when every checked source is the one it was built from,
/// or differs from it by a body edit (`SyntaxFacts::body_edit`): one change inside one
/// function body that moves every row the namespace pass reads without changing it. The
/// export positions of a body-edited file then move through its shift.
///
/// The index carries shared provider facts forward for an unchanged captured identity.
/// Facts under a changed identity run the body-edit check before preparation is retained.
fn reuse_preparation(
    previous: Option<&Arc<RustModuleCache>>,
    inventory: &Arc<Inventory>,
    documents: &[&IndexedFile],
) -> Result<Arc<RustModuleCache>, &'static str> {
    let previous = previous.ok_or("initial")?;
    if previous.inventory != *inventory {
        return Err("inventory");
    }
    let checked = || documents.iter().filter(|file| checks_source(file));
    if checked().count() != previous.sources.len() {
        return Err("count");
    }
    let mut reopened = false;
    let mut shifts = Vec::new();
    for (file, (source, facts)) in checked().zip(&previous.sources) {
        let same_source = std::ptr::eq(source.as_ptr(), file.source_content().as_ref());
        let same_facts = std::ptr::eq(facts.as_ptr(), file.syntax());
        if same_facts {
            reopened |= !same_source;
            continue;
        }
        reopened = true;
        let prior_facts = facts.upgrade().ok_or("source")?;
        if prior_facts
            .source_identity()
            .is_some_and(|identity| file.syntax().source_identity() == Some(identity))
        {
            continue;
        }
        // A file read again under another identity key holds the bytes it held: the
        // preparation read the same text under the same limits, so it read the same rows.
        if source
            .upgrade()
            .is_some_and(|old| old.as_str() == file.source())
        {
            continue;
        }
        let Some(shift) = source
            .upgrade()
            .and_then(|old| prior_facts.body_edit(&old, file.syntax(), file.source()))
        else {
            rift_tracing::info!(
                component = "analysis",
                operation = "analysis.rust_module_cache",
                path = file.path().as_str(),
                "Rust namespace source witness changed"
            );
            return Err("source");
        };
        shifts.push((file.path().as_str(), shift));
    }
    if !reopened {
        return Ok(Arc::clone(previous));
    }
    let prepared = if shifts.is_empty() {
        Arc::clone(&previous.prepared)
    } else {
        let mut prepared = previous.prepared.as_ref().clone();
        for (path, shift) in shifts {
            // Generated declarations hold positions of their own; a body edit in their
            // file prepares the namespace again.
            if prepared.rust_macro_items.contains_key(path) {
                return Err("source");
            }
            if !prepared
                .exports
                .iter_mut()
                .all(|row| row.shift(path, shift))
            {
                rift_tracing::info!(
                    component = "analysis",
                    operation = "analysis.rust_module_cache",
                    path,
                    "Rust export position lies inside a body edit"
                );
                return Err("source");
            }
        }
        Arc::new(prepared)
    };
    Ok(Arc::new(RustModuleCache {
        inventory: Arc::clone(inventory),
        sources: source_witnesses(documents),
        prepared,
    }))
}

fn source_witnesses(documents: &[&IndexedFile]) -> Vec<SourceWitness> {
    documents
        .iter()
        .filter(|file| checks_source(file))
        .map(|file| {
            (
                Arc::downgrade(file.source_content()),
                Arc::downgrade(file.syntax_facts()),
            )
        })
        .collect()
}

/// An ECMAScript source can occupy a probed Rust module path. Its presence still enters
/// the key. The resolver validates the Rust language before reading that source as Rust.
/// The inventory compares the Cargo manifests by what they state. Every other context input
/// is checked in full.
fn checks_source(file: &IndexedFile) -> bool {
    if manifest_directory(file.path().as_str()).is_some() {
        return false;
    }
    let ecmascript =
        ShippedLanguage::of(file.syntax().language()).is_some_and(ShippedLanguage::is_ecmascript);
    let extension = file
        .path()
        .as_str()
        .rsplit_once('.')
        .map(|(_, extension)| extension);
    !(ecmascript
        && matches!(
            extension,
            Some(extension) if [
                EcmaScriptExtension::Js, EcmaScriptExtension::Mjs, EcmaScriptExtension::Cjs,
                EcmaScriptExtension::Jsx, EcmaScriptExtension::Ts, EcmaScriptExtension::Mts,
                EcmaScriptExtension::Cts, EcmaScriptExtension::Tsx,
            ].iter().any(|known| extension == &known.as_str()[1..])
        ))
}

#[derive(Debug, PartialEq)]
struct Inventory {
    namespace: rift_protocol::identity::SymbolNamespace,
    language: rift_protocol::read::Language,
    target: Option<&'static str>,
    limits: [usize; 3],
    documents: Vec<(rift_core::ProjectPath, bool)>,
    files: Vec<rift_core::ProjectPath>,
    /// The context files other than Cargo manifests.
    context: Vec<(rift_core::ProjectPath, FileKey)>,
    /// Compared by what they state, wherever the input lists them.
    manifests: Arc<CargoManifests>,
    build_paths: Option<Vec<(String, Option<ArchiveMemberKind>)>>,
}

impl Inventory {
    fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (namespace, tracker) = self.namespace.get_heap_size_with_tracker(tracker);
        let (language, tracker) = self.language.get_heap_size_with_tracker(tracker);
        let (documents, tracker) = self.documents.get_heap_size_with_tracker(tracker);
        let (files, tracker) = self.files.get_heap_size_with_tracker(tracker);
        let (context, tracker) = self.context.iter().fold(
            (
                self.context
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(rift_core::ProjectPath, FileKey)>()),
                tracker,
            ),
            |(bytes, tracker), (path, key)| {
                let (heap, tracker) = path.get_heap_size_with_tracker(tracker);
                let (identity, tracker) = key.get_heap_size_with_tracker(tracker);
                (bytes.saturating_add(heap).saturating_add(identity), tracker)
            },
        );
        let (manifests, tracker) = rift_protocol::retained_arc_material(
            &self.manifests,
            tracker,
            CargoManifests::retained_size,
        );
        let paths = self.build_paths.as_ref().map_or(0, |paths| {
            paths.iter().fold(
                paths
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(String, Option<ArchiveMemberKind>)>()),
                |bytes, (path, _)| bytes.saturating_add(path.capacity()),
            )
        });
        (
            [
                std::mem::size_of::<Self>(),
                namespace,
                language,
                documents,
                files,
                context,
                manifests,
                paths,
            ]
            .into_iter()
            .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

/// Inputs read by preparation apart from the checked sources. Context files enter by
/// path and captured identity, and Cargo manifests by what they state; a missing identity declines reuse.
fn inventory_key(
    input: &ModulePlacementInput<'_>,
    documents: &[&IndexedFile],
) -> Option<Arc<Inventory>> {
    if !input.namespace().is_local()
        || input.rust_configuration().is_some()
        || input.library().is_some()
        || input.release_version().is_some()
        || !input.dependencies().is_empty()
        || !input.import_roots().is_empty()
        || !input.modules().is_empty()
        || input.files().len() != documents.len()
        || !documents.iter().any(|file| {
            ShippedLanguage::of(file.syntax().language()) == Some(ShippedLanguage::Rust)
        })
    {
        return None;
    }
    let syntax = input.syntax();
    Some(Arc::new(Inventory {
        namespace: input.namespace().clone(),
        language: input.language().clone(),
        target: input.rust_target().map(crate::RustTarget::triple),
        limits: [
            syntax.source_bytes_max(),
            syntax.syntax_depth_max(),
            syntax.syntax_elements_max(),
        ],
        documents: documents
            .iter()
            .map(|file| (file.path().clone(), checks_source(file)))
            .collect(),
        files: input
            .files()
            .iter()
            .map(|file| file.path().clone())
            .collect(),
        context: input
            .context_sources()
            .iter()
            .filter(|file| manifest_directory(file.path().as_str()).is_none())
            .map(|file| Some((file.path().clone(), file.identity()?.clone())))
            .collect::<Option<_>>()?,
        manifests: input.cargo_manifests(),
        build_paths: input.build_paths().map(|paths| {
            paths
                .iter()
                .map(|(path, kind)| (path.0.clone(), *kind))
                .collect()
        }),
    }))
}
