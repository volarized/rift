//! Carries Rust namespace preparation from one publication of a workspace to the next.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_syntax::{ShippedLanguage, SyntaxFacts};

use crate::source::body_edit;
use crate::{ArchiveMemberKind, IndexedFile, ModulePlacementInput};

use super::{
    CapturedWorkspace, CargoManifests, PreparedModule, PythonModuleCache, SelectedFile,
    TypeScriptModuleCache, finish_context, prepare_partitions,
    rust::{
        self,
        file_rows::{FileRows, HeldRows, SourceWitness, witness},
    },
};

#[derive(Debug)]
pub(crate) struct RustModuleCache {
    inventory: Arc<Inventory>,
    sources: Vec<SourceWitness>,
    prepared: Arc<PreparedModule>,
    /// What each file gave the last preparation that read files.
    rows: Arc<HeldRows>,
}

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
        let (rows, tracker) =
            rift_protocol::retained_arc_material(&self.rows, tracker, HeldRows::retained_size);
        (
            [prepared, inventory, rows]
                .into_iter()
                .fold(bytes, usize::saturating_add),
            tracker,
        )
    }

    /// An added file must be outside Rust and every path Cargo, modules
    /// and macros sought. A spent walk can change with the file count.
    fn keeps_walk(&self, next: &Inventory, input: &ModulePlacementInput<'_>) -> bool {
        let old = &self.inventory;
        if self.rows.spent
            || !old.reads_alike(next)
            || old.manifests != next.manifests
            || old.build_paths != next.build_paths
            || old.documents.len() >= next.documents.len()
        {
            return false;
        }
        let mut held = old.documents.iter().peekable();
        let mut added = BTreeMap::new();
        for entry @ (path, rust) in &next.documents {
            if held.next_if_eq(&entry).is_none() {
                let name = path.as_str();
                let implicit_target = name.strip_suffix(".rs").is_some();
                if *rust || implicit_target || self.rows.reads_foreign(name) {
                    return false;
                }
                added.insert(name, path);
            }
        }
        let mut roots = next.manifests.iter().filter_map(|m| m.library()?.2);
        held.next().is_none()
            && rust::cargo_targets(input, &added).is_empty()
            && !roots.any(|root| added.contains_key(root.as_str()))
    }

    pub(crate) fn shares_preparation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.prepared, &other.prepared)
    }

    /// Whether `prepared` gives the file at `path` the same rows beside its placement: the
    /// declarations macros make in it, and its other module paths.
    pub(crate) fn adds_alike(&self, prepared: &PreparedModule, path: &str) -> bool {
        let held = &self.prepared;
        held.rust_packages.get(path) == prepared.rust_packages.get(path)
            && held.rust_package_roots.get(path) == prepared.rust_package_roots.get(path)
            && held.rust_macro_items.get(path) == prepared.rust_macro_items.get(path)
            && held.shared_rust_modules.get(path) == prepared.shared_rust_modules.get(path)
    }

    /// The other module paths of each file that several crates or paths reach.
    pub(crate) fn shared_modules(&self) -> &BTreeMap<String, Vec<rust::SharedRustModule>> {
        &self.prepared.shared_rust_modules
    }

    #[cfg(test)]
    pub(crate) fn prepared(&self) -> &PreparedModule {
        &self.prepared
    }

    /// Whether this preparation keeps the anchors of every file of `other`, which it does
    /// when no file was read again.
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

    /// The files whose rows this preparation does not take from `held`, sorted.
    #[cfg(test)]
    pub(crate) fn read_again(&self, held: &Self) -> Vec<&str> {
        self.rows.read_again(&held.rows)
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
        let (scoped, tracker) = prepared.scoped_anchors.get_heap_size_with_tracker(tracker);
        let (shared, tracker) = prepared
            .shared_rust_modules
            .get_heap_size_with_tracker(tracker);
        // Captured scopes hold only the inherited names, with no local ranges.
        let (inherited, tracker) = rift_protocol::retained_map_material(
            &prepared.rust_replaced_scopes,
            tracker,
            |_, tracker| (0, tracker),
        );
        let (packages, tracker) = prepared.rust_packages.get_heap_size_with_tracker(tracker);
        let (modules, tracker) = prepared.rust_modules.get_heap_size_with_tracker(tracker);
        let (roots, tracker) = prepared
            .rust_package_roots
            .get_heap_size_with_tracker(tracker);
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
                anchors, scoped, shared, modules, roots, packages, inherited, outside, crates,
                bindings, aliases, exports,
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
    /// The preparations of several captures, the nearest one first.
    pub(crate) rust: &'a [&'a Arc<RustModuleCache>],
    pub(crate) typescript: Option<&'a TypeScriptModuleCache>,
    /// The publication that places every ECMAScript file of the tree as this build would. Its
    /// preparation of them is kept, and no name of these files is prepared.
    pub(crate) ecmascript_kept: Option<&'a crate::WorkspaceSemantics>,
    pub(crate) python: Option<&'a PythonModuleCache>,
    pub(crate) documents: &'a super::HeldDocumentAnchors<'a>,
}

pub(crate) fn prepare_captured_context(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    documents: &[&IndexedFile],
    held: &HeldModules<'_>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<CapturedModules, rift_error::RiftError> {
    let (held_rust, held_typescript) = (held.rust, held.typescript);
    let kept = held.ecmascript_kept;
    let ((prepared, typescript), (rust, rust_cache, outcome)) = prepare_partitions(
        || {
            kept.map_or_else(
                || {
                    let held = held_typescript;
                    super::typescript::cache::prepare_captured(input, selected, documents, held)
                },
                |kept| kept.kept_ecmascript(documents),
            )
        },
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
    let (prepared, python) =
        finish_context(input, selected, prepared, rust, Some(&workspace), cancelled)?;
    Ok(CapturedModules {
        prepared,
        rust: rust_cache,
        typescript,
        python,
    })
}

#[rift_tracing::timed("analysis.rust_namespace", component = "analysis")]
fn prepare_rust(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    documents: &[&IndexedFile],
    previous: &[&Arc<RustModuleCache>],
) -> (PreparedModule, Option<Arc<RustModuleCache>>, &'static str) {
    let Some(inventory) = inventory_key(input, documents) else {
        return (rust::prepare(input, selected), None, "scope");
    };
    let mut outcome = "initial";
    for held in previous {
        match reuse_preparation(held, &inventory, documents, input) {
            Ok(held) => {
                #[cfg(test)]
                assert_eq!(
                    format!("{:?}", held.prepared),
                    format!("{:?}", captured_products(&rust::prepare(input, selected))),
                    "a kept preparation is what a whole preparation answers"
                );
                return (held.prepared.as_ref().clone(), Some(held), "reused");
            }
            Err(refused) => outcome = refused,
        }
    }
    let mut rows = FileRows::after(
        previous
            .iter()
            .find(|previous| previous.inventory.reads_alike(&inventory))
            .map(|previous| previous.rows.as_ref()),
        documents,
        &inventory.manifests,
    );
    let prepared = rust::prepare_with(input, selected, &mut rows);
    #[cfg(test)]
    assert_eq!(
        format!("{prepared:?}"),
        format!("{:?}", rust::prepare(input, selected)),
        "an update prepares what a whole preparation does"
    );
    if prepared.limited_exports {
        return (prepared, None, "memory");
    }
    let rows = Arc::new(rows.into_held(documents, &inventory.manifests));
    let held = Arc::new(RustModuleCache {
        sources: source_witnesses(documents, &rows),
        inventory,
        prepared: Arc::new(captured_products(&prepared)),
        rows,
    });
    (prepared, Some(held), outcome)
}

/// What a captured workspace takes of a preparation: Rust anchors, modules, the placements
/// of files several crates reach, the declarations macros generate, and aliases. Package
/// projection uses the other products and still takes the ordinary namespace path.
fn captured_products(prepared: &PreparedModule) -> PreparedModule {
    PreparedModule {
        anchors: prepared.anchors.clone(),
        scoped_anchors: prepared.scoped_anchors.clone(),
        rust_modules: prepared.rust_modules.clone(),
        rust_package_roots: prepared.rust_package_roots.clone(),
        rust_packages: Arc::clone(&prepared.rust_packages),
        rust_replaced_scopes: prepared
            .rust_replaced_scopes
            .iter()
            .map(|(path, scopes)| (path.clone(), scopes.inherited()))
            .filter(|(_, scopes)| !scopes.is_empty())
            .collect(),
        outside_modules: prepared.outside_modules.clone(),
        rust_crates: prepared.rust_crates.clone(),
        shared_rust_modules: prepared.shared_rust_modules.clone(),
        rust_macro_items: prepared.rust_macro_items.clone(),
        binding_dependents: Arc::clone(&prepared.binding_dependents),
        alias_visibilities: prepared.alias_visibilities.clone(),
        exports: prepared.exports.clone(),
        unresolved_exports: prepared.unresolved_exports,
        ..PreparedModule::default()
    }
}

/// Keeps the previous preparation when every checked source is the one it was built from,
/// or differs from it by a body edit (`SyntaxFacts::body_edit`): one change inside one
/// function body that moves every row the namespace pass reads without changing it. The
/// export positions of a body-edited file then move through its shift.
///
/// The index carries shared provider facts forward for an unchanged captured identity.
/// Facts under a changed identity run the body-edit check before preparation is retained.
fn reuse_preparation(
    previous: &Arc<RustModuleCache>,
    inventory: &Arc<Inventory>,
    documents: &[&IndexedFile],
    input: &ModulePlacementInput<'_>,
) -> Result<Arc<RustModuleCache>, &'static str> {
    if previous.inventory != *inventory && !previous.keeps_walk(inventory, input) {
        return Err("inventory");
    }
    let checked = || {
        documents
            .iter()
            .filter(|file| checks_source(file, &previous.rows))
    };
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
        let edit = source.upgrade().and_then(|old| {
            let before = (&prior_facts, old.as_str());
            body_edit(before, (file.syntax(), file.source()))
        });
        let Some(shift) = edit else {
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
        sources: source_witnesses(documents, &previous.rows),
        prepared,
        rows: Arc::clone(&previous.rows),
    }))
}

fn source_witnesses(documents: &[&IndexedFile], rows: &HeldRows) -> Vec<SourceWitness> {
    documents
        .iter()
        .filter(|file| checks_source(file, rows))
        .map(|file| witness(file))
        .collect()
}

/// Whether preparation reads the text of `file`: a Rust source, or a file of another
/// language that a Rust module names and `rows` read. Any other file enters the key by its
/// path, which a module declaration can name. Cargo manifests are compared by what they
/// state (`CargoManifests`).
fn checks_source(file: &IndexedFile, rows: &HeldRows) -> bool {
    is_rust(file) || rows.reads_foreign(file.path().as_str())
}

fn is_rust(file: &IndexedFile) -> bool {
    ShippedLanguage::of(file.syntax().language()) == Some(ShippedLanguage::Rust)
}

#[derive(Debug, PartialEq)]
struct Inventory {
    namespace: rift_protocol::identity::SymbolNamespace,
    target: Option<&'static str>,
    limits: [usize; 3],
    /// The path of each document and whether it is Rust.
    documents: Vec<(rift_core::ProjectPath, bool)>,
    files: Vec<rift_core::ProjectPath>,
    /// Compared by what they state, wherever the input lists them.
    manifests: Arc<CargoManifests>,
    build_paths: Option<Vec<(String, Option<ArchiveMemberKind>)>>,
}

impl Inventory {
    /// Whether the rows of a file read under `other` read the same here: the paths and the
    /// manifests are compared for each row.
    fn reads_alike(&self, other: &Self) -> bool {
        self.namespace == other.namespace
            && self.target == other.target
            && self.limits == other.limits
    }

    fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (namespace, tracker) = self.namespace.get_heap_size_with_tracker(tracker);
        let (documents, tracker) = self.documents.get_heap_size_with_tracker(tracker);
        let (files, tracker) = self.files.get_heap_size_with_tracker(tracker);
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
                documents,
                files,
                manifests,
                paths,
            ]
            .into_iter()
            .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

/// Inputs read by preparation apart from the checked sources. Preparation reads the Cargo
/// manifests of the context alone, which are compared by what they state.
fn inventory_key(
    input: &ModulePlacementInput<'_>,
    documents: &[&IndexedFile],
) -> Option<Arc<Inventory>> {
    if !input.namespace().is_local()
        || input.rust_configuration().is_some()
        || input.library().is_some()
        || input.release_version().is_some()
        || !input.dependencies().is_empty()
        || !input.modules().is_empty()
        || input.files().len() != documents.len()
        || !documents.iter().any(|file| is_rust(file))
    {
        return None;
    }
    let syntax = input.syntax();
    Some(Arc::new(Inventory {
        namespace: input.namespace().clone(),
        target: input.rust_target().map(crate::RustTarget::triple),
        limits: [
            syntax.source_bytes_max(),
            syntax.syntax_depth_max(),
            syntax.syntax_elements_max(),
        ],
        documents: documents
            .iter()
            .map(|file| (file.path().clone(), is_rust(file)))
            .collect(),
        files: input
            .files()
            .iter()
            .map(|file| file.path().clone())
            .collect(),
        manifests: input.cargo_manifests(),
        build_paths: input.build_paths().map(|paths| {
            paths
                .iter()
                .map(|(path, kind)| (path.0.clone(), *kind))
                .collect()
        }),
    }))
}
