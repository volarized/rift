//! Reuses Rust namespace preparation when a workspace changes only ECMAScript source.

use rift_syntax::ShippedLanguage;
use std::sync::{Arc, Weak};

use rift_core::FileDigest;
use rift_syntax::{EcmaScriptExtension, SyntaxFacts};
use sha2::{Digest as _, Sha256};

use crate::{ArchiveMemberKind, IndexedFile, ModulePlacementInput};

use super::{PreparedModule, SelectedFile, finish_context, prepare_partitions, rust};

#[derive(Debug)]
pub(crate) struct RustModuleCache {
    inventory: [u8; 32],
    sources: Vec<SourceWitness>,
    prepared: Arc<PreparedModule>,
}

/// One checked source as a preparation saw it: its identity key, and its bytes and facts
/// while another owner still holds them.
type SourceWitness = (FileDigest, Weak<String>, Weak<SyntaxFacts>);

impl RustModuleCache {
    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = self
            .sources
            .capacity()
            .saturating_mul(std::mem::size_of::<SourceWitness>());
        for (_, source, facts) in &self.sources {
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
        (bytes.saturating_add(prepared), tracker)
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
    let outcome = match reuse_preparation(previous, inventory, documents) {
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
    inventory: [u8; 32],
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
    for (file, (digest, source, facts)) in checked().zip(&previous.sources) {
        let same_bytes = std::ptr::eq(source.as_ptr(), file.source_content().as_ref());
        let same_facts = std::ptr::eq(facts.as_ptr(), file.syntax());
        if same_bytes && same_facts {
            continue;
        }
        reopened = true;
        let shift = if *digest == file.digest() {
            Some(None)
        } else {
            source
                .upgrade()
                .zip(facts.upgrade())
                .and_then(|(old, facts)| facts.body_edit(&old, file.syntax(), file.source()))
                .map(Some)
        };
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
        inventory,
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
                file.digest(),
                Arc::downgrade(file.source_content()),
                Arc::downgrade(file.syntax_facts()),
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

/// The key of every input the preparation reads apart from the checked sources. Context
/// files enter by path and identity key; one the capture names no identity for leaves the
/// preparation uncached. The digest compacts paths and identity keys, never file bytes.
fn inventory_key(input: &ModulePlacementInput<'_>, documents: &[&IndexedFile]) -> Option<[u8; 32]> {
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
    let mut hash = Sha256::new();
    add(&mut hash, &serde_json::to_vec(input.namespace()).ok()?);
    add(&mut hash, input.language().identity_segment().as_bytes());
    add(
        &mut hash,
        input
            .rust_target()
            .map_or("", crate::RustTarget::triple)
            .as_bytes(),
    );
    let syntax = input.syntax();
    for limit in [
        syntax.source_bytes_max(),
        syntax.syntax_depth_max(),
        syntax.syntax_elements_max(),
    ] {
        hash.update(u64::try_from(limit).ok()?.to_le_bytes());
    }
    hash.update(u64::try_from(documents.len()).ok()?.to_le_bytes());
    for file in documents {
        add(&mut hash, file.path().as_str().as_bytes());
        hash.update([u8::from(checks_source(file))]);
    }
    for file in input.files() {
        add(&mut hash, file.path().as_str().as_bytes());
    }
    hash.update(
        u64::try_from(input.context_sources().len())
            .ok()?
            .to_le_bytes(),
    );
    for file in input.context_sources() {
        add(&mut hash, file.path().as_str().as_bytes());
        add(&mut hash, file.identity()?.as_bytes());
    }
    if let Some(paths) = input.build_paths() {
        hash.update([1]);
        for (path, kind) in paths {
            add(&mut hash, path.0.as_bytes());
            hash.update([match kind {
                None => 0,
                Some(ArchiveMemberKind::File) => 1,
                Some(ArchiveMemberKind::Directory) => 2,
                Some(ArchiveMemberKind::Link) => 3,
            }]);
        }
    } else {
        hash.update([0]);
    }
    Some(hash.finalize().into())
}

fn add(hash: &mut Sha256, value: &[u8]) {
    hash.update(value.len().to_le_bytes());
    hash.update(value);
}
