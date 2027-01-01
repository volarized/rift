use get_size2::{GetSize, GetSizeTracker};
use rift_protocol::{btree_material_bytes, retained_arc_material, retained_map_material};
use rift_syntax::SyntaxFacts;

use crate::analyzer::module::{CargoManifests, CargoTarget};

use super::PRIMARY_ROWS_HEADER;
use super::{
    Entry, ExternalOccurrence, GraphRead, Overlaid, Primary, PrimaryRows, RustContext, RustTables,
    Source, StaticReplay,
};

impl StaticReplay {
    pub(crate) fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let mut tracker = tracker;
        let publication = self.publication.as_ref().map_or(0, |publication| {
            if publication.strong_count() == 0 && tracker.track(publication.as_ptr().cast::<()>()) {
                std::mem::size_of::<rift_provider::PublicationSet>()
                    + 2 * std::mem::size_of::<usize>()
            } else {
                0
            }
        });
        let (overlaid, tracker) = match &self.overlaid {
            Some(overlaid) => overlaid.retained_size(tracker),
            None => (0, tracker),
        };
        let (sources, tracker) =
            retained_map_material(&self.sources, tracker, |source, tracker| match source {
                Some(source) => retained_arc_material(source, tracker, Source::retained_size),
                None => (0, tracker),
            });
        let (entries, tracker) = retained_map_material(&self.entries, tracker, |entry, tracker| {
            retained_arc_material(entry, tracker, Entry::retained_size)
        });
        let (declarations, tracker) =
            retained_map_material(&self.declarations, tracker, |lookup, tracker| {
                retained_arc_material(lookup, tracker, super::Declarations::retained_size)
            });
        let (scopes, tracker) = retained_map_material(&self.scopes, tracker, |scopes, tracker| {
            retained_arc_material(scopes, tracker, super::Scopes::retained_size)
        });
        let (rust_references, tracker) =
            retained_map_material(&self.rust_references, tracker, |phase, tracker| {
                let (entry, tracker) =
                    retained_arc_material(&phase.result, tracker, Entry::retained_size);
                let late = phase.late.as_ref().map_or(0, super::HeldRustLate::bytes);
                let imports = std::mem::size_of_val(phase.macro_imports.as_ref());
                (entry.saturating_add(imports).saturating_add(late), tracker)
            });
        let (javascript, tracker) = self.javascript_size(tracker);
        let (rust, tracker) = match &self.rust {
            Some(context) => context.retained_size(tracker),
            None => (0, tracker),
        };
        let (rust_tables, tracker) = self.rust_tables.retained_size(tracker);
        let (shared_uses, tracker) = self.shared_uses_size(tracker);
        let (paths, tracker) = self.rust_paths.get_heap_size_with_tracker(tracker);
        let (units, tracker) = self.units.iter().fold(
            (std::mem::size_of_val(self.units.as_ref()), tracker),
            |(bytes, tracker), stamp| {
                let (heap, tracker) = stamp.retained_heap(tracker);
                (bytes.saturating_add(heap), tracker)
            },
        );
        // The entries count the shared probes and paths; the ledgers add their own places.
        let graph_reads = self
            .proofs
            .probes
            .len()
            .saturating_mul(6 * std::mem::size_of::<usize>());
        let (portable, tracker) = self.portable_contexts_size(tracker);
        (
            sources
                .saturating_add(overlaid)
                .saturating_add(entries)
                .saturating_add(javascript)
                .saturating_add(rust)
                .saturating_add(rust_tables)
                .saturating_add(std::mem::size_of_val(self.conditional_paths.as_ref()))
                .saturating_add(shared_uses)
                .saturating_add(paths)
                .saturating_add(graph_reads)
                .saturating_add(
                    self.manifests
                        .as_ref()
                        .map_or(0, super::HeldManifests::bytes),
                )
                .saturating_add(self.askers.bytes())
                .saturating_add(self.settled.len().saturating_mul(super::SETTLED_BYTES))
                .saturating_add(self.answers.bytes())
                .saturating_add(self.jvm.bytes())
                .saturating_add(self.python.as_ref().map_or(0, |python| python.bytes()))
                .saturating_add(units)
                .saturating_add(rust_references)
                .saturating_add(declarations)
                .saturating_add(scopes)
                .saturating_add(publication)
                .saturating_add(portable),
            tracker,
        )
    }

    fn javascript_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (javascript, tracker) = match &self.javascript {
            Some(context) => {
                let (modules, tracker) = retained_arc_material(
                    &context.modules,
                    tracker,
                    super::ModuleContext::retained_size,
                );
                let (packages, tracker) = retained_arc_material(
                    &context.packages,
                    tracker,
                    super::super::external::NpmPackages::retained_size,
                );
                (modules.saturating_add(packages), tracker)
            }
            None => (0, tracker),
        };
        (javascript, tracker)
    }
}

impl RustTables {
    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (imports, tracker) = match &self.imports {
            Some(imports) => retained_arc_material(imports, tracker, super::Imports::retained_size),
            None => (0, tracker),
        };
        let (members, tracker) = match &self.member_types {
            Some(members) => {
                retained_arc_material(members, tracker, super::FileTypes::retained_size)
            }
            None => (0, tracker),
        };
        let (landings, tracker) = match &self.landings {
            Some(landings) => {
                retained_arc_material(landings, tracker, super::Landings::retained_size)
            }
            None => (0, tracker),
        };
        let (wrappers, tracker) = match &self.wrappers {
            Some(wrappers) => retained_arc_material(wrappers, tracker, |wrappers, tracker| {
                (wrappers.bytes(), tracker)
            }),
            None => (0, tracker),
        };
        let (crates, tracker) = match &self.crates {
            Some(crates) => {
                retained_arc_material(crates, tracker, |crates, tracker| (crates.bytes(), tracker))
            }
            None => (0, tracker),
        };
        let (modules, tracker) = match &self.modules {
            Some(modules) => {
                let (selection, tracker) = retained_arc_material(
                    &modules.selection,
                    tracker,
                    super::ModuleSelection::retained_size,
                );
                let (targets, tracker) =
                    retained_arc_material(&modules.targets, tracker, |targets, tracker| {
                        let rows = targets.iter().map(|(root, target)| {
                            size_of::<(String, CargoTarget)>()
                                .saturating_add(root.len())
                                .saturating_add(target.heap_bytes())
                        });
                        (rows.fold(0, usize::saturating_add), tracker)
                    });
                let (stated, tracker) = retained_arc_material(
                    &modules.stated,
                    tracker,
                    super::StatedRows::retained_size,
                );
                let (aliases, tracker) = retained_arc_material(
                    &modules.aliases,
                    tracker,
                    super::AliasRows::retained_size,
                );
                (
                    selection
                        .saturating_add(targets)
                        .saturating_add(stated)
                        .saturating_add(aliases),
                    tracker,
                )
            }
            None => (0, tracker),
        };
        (
            imports
                .saturating_add(members)
                .saturating_add(landings)
                .saturating_add(wrappers)
                .saturating_add(crates)
                .saturating_add(modules),
            tracker,
        )
    }
}

impl StaticReplay {
    /// The rows are those of the publication, which counts them. An overlay leaves some of
    /// them to its base, and only this record holds the whole list then.
    fn shared_uses_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self.rust_shared_uses.get() {
            Some(uses) => uses.retained_size(tracker),
            None => (0, tracker),
        }
    }

    fn portable_contexts_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        [self.portable_javascript.get(), self.portable_rust.get()]
            .into_iter()
            .flatten()
            .flatten()
            .fold((0usize, tracker), |(bytes, tracker), context| {
                let (held, tracker) =
                    retained_arc_material(context, tracker, |context, tracker| {
                        retained_arc_material(&context.bytes, tracker, |_, tracker| (0, tracker))
                    });
                (bytes.saturating_add(held), tracker)
            })
    }
}

impl Overlaid {
    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (moved, tracker) = self.moved.get_heap_size_with_tracker(tracker);
        let (states, tracker) = self.states.retained_size(tracker);
        let own = moved.saturating_add(states);
        self.rows.iter().fold(
            (own.saturating_add(vec_bytes(&self.rows)), tracker),
            |(bytes, tracker), rows| {
                let (rows, tracker) = primary_rows_size(rows, tracker);
                (bytes.saturating_add(rows), tracker)
            },
        )
    }
}

impl RustContext {
    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (configuration, tracker) = self.configuration.get_heap_size_with_tracker(tracker);
        let (shared, tracker) = self.shared.iter().fold(
            (vec_bytes(&self.shared), tracker),
            |(bytes, tracker), (path, placement)| {
                let (path, tracker) = path.get_heap_size_with_tracker(tracker);
                let (placement, tracker) = placement.retained_heap(tracker);
                (
                    bytes.saturating_add(path).saturating_add(placement),
                    tracker,
                )
            },
        );
        let (manifests, tracker) =
            retained_arc_material(&self.manifests, tracker, CargoManifests::retained_size);
        (
            manifests
                .saturating_add(shared)
                .saturating_add(configuration)
                .saturating_add(self.owner.capacity()),
            tracker,
        )
    }
}

impl Source {
    fn retained_size<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let released =
            if self.facts.strong_count() == 0 && tracker.track(self.facts.as_ptr().cast::<()>()) {
                std::mem::size_of::<SyntaxFacts>() + 2 * std::mem::size_of::<usize>()
            } else {
                0
            };
        let content = if self.content.strong_count() == 0
            && tracker.track(self.content.as_ptr().cast::<()>())
        {
            std::mem::size_of::<String>() + 2 * std::mem::size_of::<usize>()
        } else {
            0
        };
        let (placement, tracker) = retained_arc_material(
            &self.placement,
            tracker,
            rift_syntax::DocumentPlacement::retained_heap,
        );
        let (identity, tracker) = self.identity.get_heap_size_with_tracker(tracker);
        let bytes = placement
            .saturating_add(identity)
            .saturating_add(self.package_binding_admission.capacity())
            .saturating_add(std::mem::size_of_val(self.conditions.as_ref()))
            .saturating_add(self.predicates.iter().fold(
                std::mem::size_of_val(self.predicates.as_ref()),
                |sum, text| sum.saturating_add(text.len()),
            ))
            .saturating_add(self.chain_modules.iter().fold(
                std::mem::size_of_val(self.chain_modules.as_ref()),
                |bytes, (module, _)| bytes.saturating_add(module.len()),
            ))
            .saturating_add(self.headers.as_ref().map_or(0, |headers| headers.bytes()))
            .saturating_add(released)
            .saturating_add(content)
            .saturating_add(
                self.portable
                    .get()
                    .and_then(Option::as_deref)
                    .map_or(0, |key| key.get().len()),
            );
        (bytes, tracker)
    }
}

impl Entry {
    pub(super) fn measure(&mut self) {
        let (direct, tracker) = self.direct_size(get_size2::StandardTracker::new());
        // Charge the entry, its Arc, and the two directory rows retaining the entry.
        self.direct_bytes = direct
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(128)
            .saturating_add(
                self.primary_rows
                    .as_ref()
                    .map_or(0, super::PrimaryWitness::bytes),
            );
        self.bytes = self.units.iter().fold(
            self.direct_bytes
                .saturating_add(self.probe_size(tracker).0)
                .saturating_add(self.questions.standalone_bytes()),
            |bytes, claim| bytes.saturating_add(claim.shared_bytes()),
        );
    }

    fn direct_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (files, tracker) = self.files.get_heap_size_with_tracker(tracker);
        let (trees, tracker) = self.trees.get_heap_size_with_tracker(tracker);
        let (primary, tracker) =
            retained_arc_material(&self.primary, tracker, Primary::retained_size);
        let slots = std::mem::size_of_val(self.targets.as_ref());
        let units = self.units.iter().fold(
            std::mem::size_of_val(self.units.as_ref()),
            |bytes, claim| bytes.saturating_add(claim.local_bytes()),
        );
        (
            files
                .saturating_add(trees)
                .saturating_add(primary)
                .saturating_add(slots)
                .saturating_add(units)
                // The two counts of `run`, which holds nothing else.
                .saturating_add(2 * std::mem::size_of::<usize>()),
            tracker,
        )
    }

    fn probe_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        self.targets
            .iter()
            .fold((0_usize, tracker), |(bytes, tracker), read| {
                let (target, tracker) =
                    retained_arc_material(read, tracker, GraphRead::retained_size);
                (bytes.saturating_add(target), tracker)
            })
    }

    fn retained_size<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let released = self.primary_rows.as_ref().map_or(0, |anchor| {
            let rows = &anchor.rows;
            if rows.strong_count() == 0 && tracker.track(rows.as_ptr().cast::<()>()) {
                PRIMARY_ROWS_HEADER
            } else {
                0
            }
        });
        let (direct, tracker) = self.direct_size(tracker);
        let (probes, tracker) = self.probe_size(tracker);
        (
            direct.saturating_add(probes).saturating_add(released),
            tracker,
        )
    }
}

impl GraphRead {
    pub(super) fn allocation_bytes(&self) -> usize {
        // Overcharge any subordinate allocations shared with another payload.
        // The live table charges this GraphRead, its Arc, and its place in that table once.
        let (heap, _) = self.retained_size(get_size2::NoTracker::new(true));
        heap.saturating_add(std::mem::size_of::<Self>())
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(std::mem::size_of::<std::sync::Arc<Self>>())
    }

    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (reference, tracker) = self.reference.get_heap_size_with_tracker(tracker);
        let (value, tracker) = self.expected.get_heap_size_with_tracker(tracker);
        (reference.saturating_add(value), tracker)
    }
}

impl super::SharedUses {
    pub(super) fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (local, tracker) = primary_rows_size(&self.rows, tracker);
        let (external, tracker) = retained_arc_material(&self.external, tracker, external_rows);
        (local.saturating_add(external), tracker)
    }
}

fn external_rows<T: GetSizeTracker>(rows: &Vec<ExternalOccurrence>, tracker: T) -> (usize, T) {
    rows.iter()
        .fold((vec_bytes(rows), tracker), |(bytes, tracker), row| {
            let (row, tracker) = row.retained_heap(tracker);
            (bytes.saturating_add(row), tracker)
        })
}

impl Primary {
    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (mut bytes, mut tracker) = self.occurrences.retained_size(tracker);
        if let Some(coverage) = &self.edge_calls {
            let (language, next) = coverage.language.get_heap_size_with_tracker(tracker);
            bytes = bytes
                .saturating_add(language)
                .saturating_add(vec_bytes(&coverage.unresolved))
                .saturating_add(btree_material_bytes::<rift_protocol::read::EdgeKind, u64>(
                    coverage.omitted.len(),
                ));
            tracker = next;
        }
        let later = self.python.as_ref();
        let ecmascript = self.ecmascript.as_ref();
        bytes = bytes
            .saturating_add(later.map_or(0, |later| {
                later.steps.iter().fold(
                    vec_bytes(&later.steps).saturating_add(vec_bytes(&later.external)),
                    |bytes, step| bytes.saturating_add(step.heap_bytes()),
                )
            }))
            .saturating_add(ecmascript.map_or(0, |later| vec_bytes(&later.steps)));
        let (patterns, next) = self.rust_pattern_locals.get_heap_size_with_tracker(tracker);
        bytes = bytes.saturating_add(patterns);
        tracker = next;
        let external = later.into_iter().flat_map(|later| &later.external);
        let ecmascript = ecmascript.map(|later| &later.external);
        for rows in external.chain(ecmascript).chain([&self.external]) {
            let (external, next) = retained_arc_material(rows, tracker, external_rows);
            bytes = bytes.saturating_add(external);
            tracker = next;
        }
        let external_references = self.external_references.as_ref().map_or(0, vec_bytes);
        let externs = self.extern_candidates.as_ref().map_or(0, vec_bytes);
        let parents = self.call_parent_sites.as_ref().map_or(0, |ranges| {
            btree_material_bytes::<rift_syntax::ByteRange, ()>(ranges.len())
        });
        let macros = self
            .deferred
            .as_ref()
            .map_or(0, |deferred| vec_bytes(&deferred.macro_imports));
        let omitted = if self.omitted.is_empty() {
            0
        } else {
            btree_material_bytes::<rift_protocol::read::EdgeKind, u64>(self.omitted.len())
        };
        let bytes = bytes
            .saturating_add(external_references)
            .saturating_add(macros)
            .saturating_add(externs)
            .saturating_add(parents)
            .saturating_add(omitted);
        (bytes, tracker)
    }
}

fn primary_rows_size<T: GetSizeTracker>(rows: &PrimaryRows, tracker: T) -> (usize, T) {
    retained_arc_material(rows, tracker, |rows, tracker| {
        rows.iter()
            .fold((vec_bytes(rows), tracker), |(bytes, tracker), row| {
                let (row, tracker) = row.retained_heap(tracker);
                (bytes.saturating_add(row), tracker)
            })
    })
}

fn vec_bytes<V>(values: &Vec<V>) -> usize {
    values.capacity().saturating_mul(std::mem::size_of::<V>())
}
