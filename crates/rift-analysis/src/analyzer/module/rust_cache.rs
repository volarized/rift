//! Reuses Rust namespace preparation when a workspace changes only ECMAScript source.

use std::sync::{Arc, Weak};

use rift_protocol::file_identity::FileIdentity;
use rift_syntax::{EcmaScriptExtension, ShippedLanguage, SyntaxFacts};

use crate::{ArchiveMemberKind, IndexedFile, ModulePlacementInput};

use super::{PreparedModule, SelectedFile, finish_context, prepare_partitions, rust};

type SourceWitness = (Weak<String>, Weak<SyntaxFacts>, Option<FileIdentity>);

#[derive(Debug)]
pub(crate) struct RustModuleCache {
    inventory: String,
    sources: Vec<SourceWitness>,
    prepared: Arc<PreparedModule>,
}

impl RustModuleCache {
    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = self
            .sources
            .capacity()
            .saturating_mul(std::mem::size_of::<SourceWitness>());
        for (source, facts, _) in &self.sources {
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
        (
            bytes
                .saturating_add(prepared)
                .saturating_add(self.inventory.capacity()),
            tracker,
        )
    }

    #[cfg(test)]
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
    pub(crate) typescript: Option<Arc<super::TypeScriptModuleCache>>,
}

pub(crate) fn prepare_captured_context(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    documents: &[&IndexedFile],
    previous: Option<&Arc<RustModuleCache>>,
    previous_typescript: Option<&super::TypeScriptModuleCache>,
    held_documents: &super::HeldDocumentAnchors<'_>,
) -> CapturedModules {
    let ((prepared, typescript), (rust, held, outcome)) = prepare_partitions(
        || {
            super::typescript::cache::prepare_captured(
                input,
                selected,
                documents,
                previous_typescript,
            )
        },
        || prepare_rust(input, selected, documents, previous),
    );
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.rust_module_cache",
        reused = outcome == "reused",
        outcome,
        "Prepared captured Rust namespaces"
    );
    CapturedModules {
        prepared: finish_context(input, selected, prepared, rust, held_documents),
        rust: held,
        typescript,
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
    // The captured workspace places Rust anchors, modules and aliases. Package
    // projection uses the other products and still takes the ordinary namespace path.
    let cached = PreparedModule {
        anchors: prepared.anchors.clone(),
        rust_modules: prepared.rust_modules.clone(),
        outside_modules: prepared.outside_modules.clone(),
        rust_crates: prepared.rust_crates.clone(),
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
/// A source is the one the preparation was built from when its identity key, the Git blob
/// or stat record the index read it under, is unchanged. Only a source whose identity moved
/// has its bytes compared, by the body-edit check.
fn reuse_preparation(
    previous: Option<&Arc<RustModuleCache>>,
    inventory: &str,
    documents: &[&IndexedFile],
) -> Result<Arc<RustModuleCache>, &'static str> {
    let previous = previous.ok_or("initial")?;
    if previous.inventory != inventory {
        return Err("inventory");
    }
    let checked = || documents.iter().filter(|file| checks_source(file));
    if checked().count() != previous.sources.len() {
        return Err("count");
    }
    let mut reopened = false;
    let mut shifts = Vec::new();
    for (file, (source, facts, identity)) in checked().zip(&previous.sources) {
        let same_bytes = std::ptr::eq(source.as_ptr(), file.source_content().as_ref());
        let same_facts = std::ptr::eq(facts.as_ptr(), file.syntax());
        if same_bytes && same_facts {
            continue;
        }
        reopened = true;
        // A witness equal by pointer is alive, so both upgrade whenever the old file is held.
        let shift = source
            .upgrade()
            .zip(facts.upgrade())
            .and_then(|(old, facts)| {
                if identity.is_some()
                    && *identity == file.capture_identity()
                    && facts.as_ref() == file.syntax()
                {
                    Some(None)
                } else {
                    facts
                        .body_edit(&old, file.syntax(), file.source())
                        .map(Some)
                }
            });
        match shift {
            Some(None) => {}
            Some(Some(shift)) => shifts.push((file.path().as_str(), shift)),
            None => {
                rift_tracing::info!(
                    component = "analysis",
                    operation = "analysis.rust_module_cache",
                    path = file.path().as_str(),
                    "Rust namespace source witness changed"
                );
                return Err("source");
            }
        }
    }
    if !reopened {
        return Ok(Arc::clone(previous));
    }
    let prepared = if shifts.is_empty() {
        Arc::clone(&previous.prepared)
    } else {
        let mut prepared = previous.prepared.as_ref().clone();
        for (path, shift) in shifts {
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
        inventory: inventory.to_owned(),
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
                file.capture_identity(),
            )
        })
        .collect()
}

/// An ECMAScript source can occupy a probed Rust module path. Its presence still enters
/// the key. The resolver validates the Rust language before reading that source as Rust.
/// Cargo configuration and every other context input are checked in full.
fn checks_source(file: &IndexedFile) -> bool {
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

fn inventory_key(input: &ModulePlacementInput<'_>, documents: &[&IndexedFile]) -> Option<String> {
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
    let contexts = input
        .context_sources()
        .iter()
        .map(|file| Some((file.path().as_str(), file.capture_identity()?)))
        .collect::<Option<Vec<_>>>()?;
    let build_paths = input.build_paths().map(|paths| {
        paths
            .iter()
            .map(|(path, kind)| {
                (
                    path.0.as_str(),
                    match kind {
                        None => 0,
                        Some(ArchiveMemberKind::File) => 1,
                        Some(ArchiveMemberKind::Directory) => 2,
                        Some(ArchiveMemberKind::Link) => 3,
                    },
                )
            })
            .collect::<Vec<_>>()
    });
    serde_json::to_string(&(
        input.namespace(),
        input.language(),
        input.rust_target().map(crate::RustTarget::triple),
        (
            syntax.source_bytes_max(),
            syntax.syntax_depth_max(),
            syntax.syntax_elements_max(),
        ),
        documents
            .iter()
            .map(|file| (file.path().as_str(), checks_source(file)))
            .collect::<Vec<_>>(),
        input
            .files()
            .iter()
            .map(|file| file.path().as_str())
            .collect::<Vec<_>>(),
        contexts,
        build_paths,
    ))
    .ok()
}
