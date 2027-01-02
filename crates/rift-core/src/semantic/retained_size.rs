use super::{
    Contribution, ContributionEdge, ContributionKey, ContributionLocation, ContributionOrigin,
    ContributionReference, DeclarationBinding, EquivalenceEvidence, PortableSymbolFacts,
    RecordMembers, SemanticReference, SymbolRecord,
};
use get_size2::{GetSize, GetSizeTracker};

macro_rules! heap_fields {
    ($kind:ty; $($field:ident),+ $(,)?) => {
        impl GetSize for $kind {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

            fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
                let mut bytes = 0_usize;
                $(
                    let (field, next) = self.$field.get_heap_size_with_tracker(tracker);
                    bytes = bytes.saturating_add(field);
                    tracker = next;
                )+
                (bytes, tracker)
            }
        }
    };
}

heap_fields!(ContributionReference; provider, symbol);
heap_fields!(ContributionKey; reference);
heap_fields!(DeclarationBinding; unit);
heap_fields!(ContributionOrigin; location);
heap_fields!(SemanticReference; source, targets);
heap_fields!(ContributionEdge; target, occurrence, target_source);
heap_fields!(SymbolRecord; identity, contributions);

impl GetSize for ContributionLocation {
    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self {
            Self::Missing | Self::Project => (0, tracker),
            Self::Other(location) => location.get_heap_size_with_tracker(tracker),
        }
    }
}

impl GetSize for RecordMembers {
    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self {
            Self::One(key) => key.get_heap_size_with_tracker(tracker),
            Self::Many(keys) => keys.get_heap_size_with_tracker(tracker),
        }
    }
}
impl GetSize for Contribution {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (key_bytes, tracker) = self.key.get_heap_size_with_tracker(tracker);
        let (material_bytes, tracker) =
            rift_protocol::retained_arc_material(&self.material, tracker, |material, tracker| {
                let (facts, tracker) = material.facts.get_heap_size_with_tracker(tracker);
                let (origin, tracker) = material.origin.get_heap_size_with_tracker(tracker);
                let (source, tracker) = material.source.get_heap_size_with_tracker(tracker);
                let (identity, tracker) =
                    material.identity_anchor.get_heap_size_with_tracker(tracker);
                let (binding, tracker) = material
                    .candidate_binding
                    .get_heap_size_with_tracker(tracker);
                let extra = material.additional();
                let (equivalence, tracker) = extra.equivalence.get_heap_size_with_tracker(tracker);
                let (references, tracker) = extra.references.get_heap_size_with_tracker(tracker);
                let (edges, tracker) = extra.edges.get_heap_size_with_tracker(tracker);
                let total = [
                    facts,
                    origin,
                    source,
                    identity,
                    binding,
                    equivalence,
                    references,
                    edges,
                    material
                        .additional
                        .as_deref()
                        .map_or(0, std::mem::size_of_val),
                    extra.namespaced_material_bytes,
                ]
                .into_iter()
                .fold(0usize, usize::saturating_add);
                (total, tracker)
            });
        (key_bytes.saturating_add(material_bytes), tracker)
    }
}

impl GetSize for PortableSymbolFacts {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let (container, next) = self.container.get_heap_size_with_tracker(tracker);
        let (class, next) =
            rift_protocol::retained_arc_material(&self.class, next, |class, tracker| {
                let (language, tracker) = class.language.get_heap_size_with_tracker(tracker);
                let (kind, tracker) = class.kind.get_heap_size_with_tracker(tracker);
                let (kinds, tracker) = class.kinds.get_heap_size_with_tracker(tracker);
                let (modifiers, tracker) = class.modifiers.get_heap_size_with_tracker(tracker);
                let (types, tracker) =
                    rift_protocol::retained_vector_material(&class.types, tracker);
                (
                    [language, kind, kinds, modifiers, types]
                        .into_iter()
                        .fold(0usize, usize::saturating_add),
                    tracker,
                )
            });
        let mut bytes = container.saturating_add(class);
        tracker = next;
        let (field, next) =
            rift_protocol::retained_arc_material(&self.material, tracker, |material, tracker| {
                let (name, tracker) = material.name.get_heap_size_with_tracker(tracker);
                let (qualified, tracker) =
                    material.qualified_name.get_heap_size_with_tracker(tracker);
                let (visibility, tracker) = material.visibility.get_heap_size_with_tracker(tracker);
                let total = [name, qualified, visibility]
                    .into_iter()
                    .fold(0usize, usize::saturating_add);
                (total, tracker)
            });
        bytes = bytes.saturating_add(field);
        tracker = next;
        if let Some(text) = &self.text {
            let (field, next) =
                rift_protocol::retained_arc_material(text, tracker, |text, tracker| {
                    let (signatures, tracker) =
                        rift_protocol::retained_arc_slice_material(&text.signatures, tracker);
                    let (documentation, tracker) =
                        rift_protocol::retained_arc_slice_material(&text.documentation, tracker);
                    (signatures.saturating_add(documentation), tracker)
                });
            bytes = bytes.saturating_add(field);
            tracker = next;
        }
        (bytes, tracker)
    }
}

impl GetSize for EquivalenceEvidence {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self {
            Self::Declaration(binding) => binding.get_heap_size_with_tracker(tracker),
            Self::Explicit(reference) | Self::Candidate(reference) => {
                reference.get_heap_size_with_tracker(tracker)
            }
        }
    }
}
