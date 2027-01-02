use get_size2::{GetSize, GetSizeTracker};

use super::{
    ByteRange, PythonOverload, RustModulePath, SyntaxExportBinding, SyntaxFacts, SyntaxSymbol,
};

impl GetSize for ByteRange {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }
}
impl GetSize for PythonOverload {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }
}

impl GetSize for RustModulePath {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self {
            Self::Literal { path, .. } => path.get_heap_size_with_tracker(tracker),
            Self::Conditional { attributes } => (
                attributes
                    .capacity()
                    .saturating_mul(std::mem::size_of::<ByteRange>()),
                tracker,
            ),
            Self::Absent | Self::Unknown => (0, tracker),
        }
    }
}

impl GetSize for SyntaxExportBinding {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        self.container.get_heap_size_with_tracker(tracker)
    }
}

impl GetSize for SyntaxSymbol {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (name, tracker) = self.name.get_heap_size_with_tracker(tracker);
        let (qualified, tracker) = self.qualified_name.get_heap_size_with_tracker(tracker);
        let (container, tracker) = self.container.get_heap_size_with_tracker(tracker);
        let (attributes, tracker) = rift_protocol::retained_arc_material(
            &self.attributes,
            tracker,
            |attributes, tracker| {
                let (kinds, tracker) = attributes.kinds.get_heap_size_with_tracker(tracker);
                let (visibility, tracker) =
                    attributes.visibility.get_heap_size_with_tracker(tracker);
                let (signatures, tracker) =
                    rift_protocol::retained_arc_slice_material(&attributes.signatures, tracker);
                let (documentation, tracker) =
                    rift_protocol::retained_arc_slice_material(&attributes.documentation, tracker);
                let (ranges, tracker) = attributes
                    .documentation_ranges
                    .get_heap_size_with_tracker(tracker);
                let (module, tracker) = attributes.module_path.get_heap_size_with_tracker(tracker);
                let (overload, tracker) = attributes
                    .python_overload
                    .get_heap_size_with_tracker(tracker);
                let bytes = [
                    kinds,
                    visibility,
                    signatures,
                    documentation,
                    ranges,
                    module,
                    overload,
                ]
                .into_iter()
                .fold(0usize, usize::saturating_add);
                (bytes, tracker)
            },
        );
        (
            name.saturating_add(qualified)
                .saturating_add(container)
                .saturating_add(attributes),
            tracker,
        )
    }
}

impl GetSize for SyntaxFacts {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (identity, tracker) = self.source_identity.get_heap_size_with_tracker(tracker);
        let (language, tracker) = self.language.get_heap_size_with_tracker(tracker);
        let syntax_elements = self.syntax_elements.as_ref().map_or(0, |syntax_elements| {
            syntax_elements
                .len()
                .saturating_mul(std::mem::size_of::<super::SyntaxElement>())
        });
        let (symbols, tracker) = rift_protocol::retained_vector_material(&self.symbols, tracker);
        let (retained, tracker) =
            rift_protocol::retained_vector_material(&self.left_out_symbols, tracker);
        let (exports, tracker) = self.export_bindings.get_heap_size_with_tracker(tracker);
        let macros = self.macro_invocations.as_ref().map_or(0, |rows| {
            rows.iter().fold(
                rows.capacity()
                    .saturating_mul(std::mem::size_of::<super::MacroInvocation>()),
                |charge, (_, modules, direct)| {
                    charge
                        .saturating_add(
                            modules
                                .capacity()
                                .saturating_mul(std::mem::size_of::<super::ByteRange>()),
                        )
                        .saturating_add(direct.as_ref().map_or(0, |ranges| {
                            ranges
                                .capacity()
                                .saturating_mul(std::mem::size_of::<super::ByteRange>())
                        }))
                },
            )
        });
        let scope = self.scope.as_ref().map_or(0, |rows| {
            rows.iter().fold(
                rows.capacity()
                    .saturating_mul(std::mem::size_of::<super::Scope>()),
                |charge, (_, children)| {
                    charge.saturating_add(children.as_ref().map_or(0, |ranges| {
                        ranges
                            .capacity()
                            .saturating_mul(std::mem::size_of::<super::ByteRange>())
                    }))
                },
            )
        });
        let (markdown, tracker) = self.markdown_facts.get_heap_size_with_tracker(tracker);
        let static_facts = self
            .static_facts
            .as_ref()
            .map_or(0, crate::StaticFacts::retained_bytes);
        let (body_edit, tracker) = self.kept_body_edit.retained_size(tracker);
        (
            identity
                .saturating_add(language)
                .saturating_add(syntax_elements)
                .saturating_add(self.places.heap_bytes())
                .saturating_add(symbols)
                .saturating_add(retained)
                .saturating_add(exports)
                .saturating_add(macros)
                .saturating_add(scope)
                .saturating_add(static_facts)
                .saturating_add(markdown)
                .saturating_add(self.invalid_declarations.retained_bytes())
                .saturating_add(self.macro_invocation_ranges.retained_bytes())
                .saturating_add(self.inner_attribute_ranges.retained_bytes())
                .saturating_add(body_edit),
            tracker,
        )
    }
}
