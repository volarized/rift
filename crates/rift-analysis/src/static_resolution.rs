//! Resolves captured call and import sites against admitted source declarations.

mod captured_rows;
mod conditional_rust;
mod declarations;
mod external;
pub(crate) use external::{node_builtin_address, patched_crates, registry_crates};
pub use external::{python_distributions, rust_standard_definition, standard_library_of};
mod javascript;
mod javascript_callbacks;
mod javascript_class_checks;
mod javascript_dynamic_imports;
mod javascript_edges;
pub(crate) use javascript_edges::commonjs_literal_require;
mod javascript_exports;
mod javascript_generics;
mod javascript_lookups;
mod javascript_member_callbacks;
mod javascript_members;
mod javascript_modules;
mod javascript_parameters;
mod javascript_reexports;
mod javascript_scopes;
mod javascript_stages;
mod javascript_values;
mod javascript_workspaces;
mod jvm;
mod kept_target;
mod manifest_files;
mod occurrence_rows;
mod places;
mod preparation;
mod python_edges;
mod replay;
mod rust;
#[cfg(test)]
mod tests;
mod typescript_inline_imports;
mod typescript_property_selectors;

pub(crate) use rust::sorted_map::SortedMap;
#[cfg(test)]
pub(crate) use tests::PRIMARY_VISITED;

#[cfg(test)]
std::thread_local! {
    pub(crate) static ANSWERING_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use declarations::Declarations;
use javascript_parameters::{ParameterReads, ScopedParameterReads};
use javascript_stages::{EcmaScriptPasses, EcmaScriptStage};
use python_edges::{PythonPasses, PythonStage};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(feature = "parallel")]
use rayon::prelude::{IndexedParallelIterator, IntoParallelRefIterator, ParallelIterator};
use rift_core::{
    ContributionReference, DeclarationBinding, FileKey, ProjectPath, ProviderId, ProviderSymbolId,
    ReferenceRole, SourceRange,
};
use rift_protocol::read::SymbolKind;
use rift_provider::{NormalizedGraph, NormalizedTarget};
use rift_syntax::{
    ByteRange, DocumentPlacement, PythonClassCheck, PythonDeletion, PythonOperation,
    RustSymbolKind, SYNTAX_PROVIDER_ID, ShippedLanguage, StaticBinding, StaticBindingKind,
    StaticCall, StaticFacts, StaticParameter, SyntaxFacts, SyntaxSymbol,
};
use rift_syntax::{EcmaScriptKeyword, EcmaScriptNodeKind, EcmaScriptSymbolKind};

pub(crate) use captured_rows::{CapturedRows, ProjectSymbolOrdinals};
pub(crate) use external::ExternalOccurrence;
#[cfg(test)]
pub(crate) use javascript::MANIFEST_READS;
#[cfg(test)]
pub(crate) use javascript_exports::STARS_ASKED;
pub(crate) use javascript_exports::{
    Spelling, declared_extensions, is_declaration_file, written_typescript,
};
#[cfg(test)]
pub(crate) use javascript_reexports::CLAIMS_READ;
pub(crate) use occurrence_rows::{OccurrenceRange, OccurrenceRows, UsageOrder};
pub(crate) use places::Places;
use replay::lookups::{Answering, TableName};
pub(crate) use replay::{StaticReplay, StaticReplaySource};

use crate::{EnclosingDefinitions, ModulePlacementInput};

/// One file from the same selection as the normalized graph.
#[derive(Debug, Clone)]
pub(crate) struct StaticSource<'source> {
    pub(crate) path: &'source ProjectPath,
    pub(crate) source: &'source str,
    pub(crate) facts: &'source SyntaxFacts,
    pub(crate) captured: Option<CapturedRows<'source>>,
    pub(crate) replay_facts: Option<&'source Arc<SyntaxFacts>>,
    pub(crate) replay_content: Option<&'source Arc<String>>,
    pub(crate) placement: &'source DocumentPlacement,
    pub(crate) replay_placement: Option<&'source Arc<DocumentPlacement>>,
    /// Identity key of the file `source` is.
    pub(crate) identity: rift_core::FileKey,
    pub(crate) capture_identity: Option<rift_protocol::file_identity::FileIdentity>,
}

impl StaticSource<'_> {
    /// The file's source under its identity key.
    pub(crate) const fn syntax_source(&self) -> rift_syntax::SyntaxSource<'_> {
        rift_syntax::SyntaxSource {
            path: self.path,
            text: self.source,
            identity: Some(&self.identity),
        }
    }
}

impl StaticSource<'_> {
    /// The shipped language whose resolver semantics this file follows.
    pub(crate) fn language(&self) -> Option<ShippedLanguage> {
        ShippedLanguage::of(self.facts.language())
    }
}

/// A source occurrence and its established declaration target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StaticOccurrence {
    pub(crate) binding: DeclarationBinding,
    pub(crate) target: NormalizedTarget,
    pub(crate) target_binding: Option<DeclarationBinding>,
    pub(crate) source_identity: FileKey,
    pub(crate) callee_range: ByteRange,
    pub(crate) role: ReferenceRole,
    pub(crate) edge_from: Option<rift_protocol::identity::SymbolAddress>,
    pub(crate) edge_kind: Option<rift_protocol::read::EdgeKind>,
}

/// Observations with the coverage of the bounded pass that produced them.
#[derive(Debug, Default)]
pub(crate) struct StaticResolution {
    /// A stopped pass must never become part of a publication.
    pub(crate) cancelled: bool,
    /// Publish this pass, but ask its unanswered questions again at the next build.
    pub(crate) limited: bool,
    /// An overlay may take all Rust rows from the base only if those lookups finished.
    pub(crate) rust_limited: bool,
    pub(crate) occurrences: OccurrenceRows,
    /// Syntactic local candidates proved to be imported constant patterns.
    pub(crate) rust_pattern_locals: BTreeSet<rift_protocol::identity::SymbolAddress>,
    /// First internal and external occurrence from a pass that uses the capacity left by primary edges.
    pub(crate) supplemental_start: Option<(usize, usize)>,
    /// First internal occurrence added after the earlier supplemental passes.
    pub(crate) late_supplemental_start: Option<usize>,
    /// First reassigned local read, after all earlier reference passes.
    pub(crate) python_reassignment_start: Option<usize>,
    /// First captured local read, after the same-function reads.
    pub(crate) python_capture_start: Option<usize>,
    /// First method receiver read, after earlier local and captured reads.
    pub(crate) python_receiver_start: Option<usize>,
    /// First variadic parameter read, after the earlier parameter reads.
    pub(crate) python_variadic_start: Option<usize>,
    /// First generated initializer keyword reference, after earlier references.
    pub(crate) python_initializer_start: Option<usize>,
    /// First keyword reference to a generated dataclass field.
    pub(crate) python_dataclass_initializer_start: Option<usize>,
    /// First Read of a target written in a Python assignment expression.
    pub(crate) python_assignment_expression_start: Option<usize>,
    /// First Read of a parameter declared by a Python lambda.
    pub(crate) python_lambda_parameter_start: Option<usize>,
    /// First reference inside a compound Python string annotation.
    pub(crate) python_quoted_type_start: Option<usize>,
    pub(crate) python_overload_parameter_start: Option<usize>,
    /// First reference to an authored file module from an ECMAScript module pass.
    pub(crate) file_module_start: Option<usize>,
    /// First qualifier reference after the file module specifiers.
    pub(crate) file_module_qualifier_start: Option<usize>,
    /// First import in a checked `CommonJS` default export object.
    pub(crate) commonjs_export_import_start: Option<usize>,
    /// First import written as a `CommonJS` call argument, after established edges.
    pub(crate) commonjs_argument_import_start: Option<usize>,
    /// First checked selector reference to a declaration in a relative imported module.
    pub(crate) typescript_imported_export_start: Option<usize>,
    /// First type use of a declaration merged with a namespace, after established edges.
    pub(crate) typescript_namespace_type_start: Option<usize>,
    /// Unresolved plain type names of one file that can have two checked declarations.
    pub(crate) typescript_namespace_type_sites: Vec<ByteRange>,
    /// First containment edge of a physically scoped literal declaration.
    pub(crate) literal_start: Option<usize>,
    /// Containment awaiting the capacity left by existing references.
    pub(crate) deferred_literal_containment: Vec<StaticOccurrence>,
    /// First callback parameter reference after the previously admitted edge classes.
    pub(crate) callback_parameter_start: Option<usize>,
    /// Callback parameter reads awaiting their place after containment.
    pub(crate) deferred_callback_parameters: Vec<StaticOccurrence>,
    /// First Read of a JavaScript callback pattern binding after established facts.
    pub(crate) javascript_callback_pattern_start: Option<usize>,
    /// Reads of authored callback pattern bindings awaiting remaining capacity.
    pub(crate) deferred_javascript_callback_patterns: Vec<StaticOccurrence>,
    /// First Call through an unchanged lexical alias, after established edges.
    pub(crate) javascript_lexical_alias_call_start: Option<usize>,
    /// Unresolved direct calls of one ECMAScript file, available for its alias pass.
    pub(crate) javascript_lexical_alias_candidates: Vec<StaticCall>,
    /// First member reference through a checked call-result assignment.
    pub(crate) javascript_assigned_member_start: Option<usize>,
    /// First Call through a checked returned local object.
    pub(crate) javascript_returned_local_call_start: Option<usize>,
    /// First Read of a Python context manager or exception alias in its suite.
    pub(crate) python_scoped_alias_start: Option<usize>,
    /// First read of a property selected from a returned JavaScript object.
    pub(crate) javascript_call_object_selector_start: Option<usize>,
    /// Member sites of one file that the ordinary pass could not place.
    pub(crate) javascript_assigned_members: Vec<javascript::AssignedMemberSite>,
    /// First TypeScript overload parameter read after callback parameter reads.
    pub(crate) overload_parameter_start: Option<usize>,
    /// Overload parameter reads awaiting capacity after earlier package edges.
    pub(crate) deferred_overload_parameters: Vec<StaticOccurrence>,
    /// First internal and external occurrence resolved through authored Rust extern crate aliases.
    pub(crate) rust_extern_alias_start: Option<(usize, usize)>,
    /// First occurrence resolved to a Rust receiver parameter.
    pub(crate) rust_receiver_start: Option<usize>,
    /// First occurrence resolved to an authored Rust generic parameter.
    pub(crate) rust_generic_start: Option<usize>,
    /// First occurrence derived from the physical Cargo library root.
    pub(crate) rust_library_root_start: Option<usize>,
    /// First path occurrence resolved to the physical Cargo library root.
    pub(crate) rust_crate_paths_start: Option<usize>,
    /// First restricted visibility occurrence resolved to the Cargo library root.
    pub(crate) rust_crate_visibility_start: Option<usize>,
    /// First occurrence resolved from a Rust argument value.
    pub(crate) rust_argument_value_start: Option<usize>,
    /// First use-path qualifier resolved to a Rust module or type.
    pub(crate) rust_import_qualifier_start: Option<usize>,
    /// First occurrence that reads a checked Rust shorthand pattern binding.
    pub(crate) rust_shorthand_start: Option<usize>,
    /// First occurrence resolved in an explicitly placed shared Rust source.
    pub(crate) rust_shared_start: Option<usize>,
    /// First reference to an authored parent module after existing Rust references.
    pub(crate) rust_parent_module_start: Option<usize>,
    /// First reference from a written TypeScript export selector to a local declaration.
    pub(crate) typescript_local_export_start: Option<usize>,
    /// First checked local export selector inside a declaration namespace.
    pub(crate) typescript_namespace_local_export_start: Option<usize>,
    /// First internal and external Read of an established Python call receiver.
    pub(crate) python_value_qualifier_start: Option<(usize, usize)>,
    /// What the passes of each Python file add in the stages still to come.
    pub(crate) python_passes: BTreeMap<ProjectPath, python_edges::PythonPasses>,
    /// What the passes of each JavaScript or TypeScript file add in the stages still to come.
    pub(crate) ecmascript_passes: BTreeMap<ProjectPath, EcmaScriptPasses>,
    /// Class qualifier Reads of one Python file, set aside for their stage.
    pub(crate) deferred_python_class_qualifiers: Vec<StaticOccurrence>,
    /// Imported qualifier Reads of one Python file, set aside for their stage.
    pub(crate) deferred_python_import_qualifiers: Vec<ExternalOccurrence>,
    /// First direct Read of a receiver added for a checked property family.
    pub(crate) python_property_receiver_start: Option<usize>,
    /// First module root reference of a checked Python annotation or base.
    pub(crate) python_annotation_qualifier_start: Option<usize>,
    /// First checked simple module alias Read in an annotation or base.
    pub(crate) python_direct_annotation_qualifier_start: Option<usize>,
    /// First module selector of a checked Python wildcard import.
    pub(crate) python_wildcard_module_start: Option<usize>,
    /// First qualifier backed by an established legacy alias type occurrence.
    pub(crate) python_legacy_annotation_qualifier_start: Option<usize>,
    pub(crate) python_loop_read_start: Option<usize>,
    /// First independently checked local selector in an incomplete declaration file.
    pub(crate) typescript_incomplete_local_export_start: Option<usize>,
    /// First checked type occurrence at a relative inline import qualifier.
    pub(crate) typescript_inline_import_type_start: Option<usize>,
    /// First appended written TypeScript declaration property selector.
    pub(crate) typescript_property_selector_start: Option<usize>,
    /// First references emitted by a checked closed object selector.
    pub(crate) typescript_keyof_member_start: Option<usize>,
    /// First references emitted from a checked conditional true branch.
    pub(crate) typescript_conditional_keyof_member_start: Option<usize>,
    /// First module edge at a checked inline import specifier.
    pub(crate) typescript_inline_import_module_start: Option<usize>,
    /// First checked reference at a TypeScript enum qualifier.
    pub(crate) typescript_enum_qualifier_start: Option<usize>,
    pub(crate) python_comprehension_start: Option<usize>,
    /// Authored parent-module sites already resolved by the qualified-call pass.
    pub(crate) rust_call_parent_sites: BTreeMap<rift_core::SourceUnitId, BTreeSet<ByteRange>>,
    /// Existing call sites left unresolved in files with authored extern bindings.
    pub(crate) rust_extern_candidates: BTreeMap<rift_core::SourceUnitId, Vec<StaticCall>>,
    /// What the late Rust passes of each file add, in path order, until their stages join.
    rust_late: Vec<Arc<rust::RustLate>>,
    /// First JavaScript method parameter read after earlier parameter reads.
    pub(crate) javascript_method_parameter_start: Option<usize>,
    /// JavaScript method parameter reads awaiting capacity after earlier facts.
    pub(crate) deferred_javascript_method_parameters: Vec<StaticOccurrence>,
    /// First parameter read from a separately anchored JavaScript function.
    pub(crate) scoped_javascript_function_start: Option<usize>,
    /// Reads of scoped JavaScript parameters awaiting capacity after earlier facts.
    pub(crate) deferred_scoped_javascript_parameters: Vec<StaticOccurrence>,
    /// First occurrence of a private binding with only a physical scope anchor.
    pub(crate) scoped_javascript_lexical_start: Option<usize>,
    /// Occurrences of separately anchored private bindings after earlier facts.
    pub(crate) deferred_scoped_javascript_lexical: Vec<StaticOccurrence>,
    /// First occurrence of a written TypeScript type parameter after earlier facts.
    pub(crate) typescript_type_parameter_start: Option<usize>,
    /// Type uses awaiting the capacity left by earlier package edges.
    pub(crate) deferred_typescript_type_parameters: Vec<StaticOccurrence>,
    /// First Read of a JavaScript parameter that shares a name with a shorthand property.
    pub(crate) javascript_shorthand_parameter_start: Option<usize>,
    /// Shorthand parameter Reads awaiting capacity after earlier package edges.
    pub(crate) deferred_javascript_shorthand_parameters: Vec<StaticOccurrence>,
    /// First Read of a named JavaScript defaulted or rest parameter.
    pub(crate) javascript_wrapped_parameter_start: Option<usize>,
    /// Defaulted and rest parameter Reads behind earlier package edges.
    pub(crate) deferred_javascript_wrapped_parameters: Vec<StaticOccurrence>,
    /// First Read of a named JavaScript object or array parameter binding.
    pub(crate) javascript_destructured_parameter_start: Option<usize>,
    /// Pattern binding Reads after earlier package edges.
    pub(crate) deferred_javascript_destructured_parameters: Vec<StaticOccurrence>,
    /// First containment edge of a property in a physical TypeScript union branch.
    pub(crate) typescript_union_property_start: Option<usize>,
    /// Union properties awaiting the capacity left by earlier package facts.
    pub(crate) deferred_typescript_union_properties: Vec<StaticOccurrence>,
    /// First use of a TypeScript method type parameter after earlier edges.
    pub(crate) typescript_method_type_parameter_start: Option<usize>,
    /// Type parameter uses awaiting capacity after earlier package facts.
    pub(crate) deferred_typescript_method_type_parameters: Vec<StaticOccurrence>,
    /// First use of a TypeScript function type parameter after earlier edges.
    pub(crate) typescript_function_type_parameter_start: Option<usize>,
    /// Type parameter uses awaiting capacity after earlier package facts.
    pub(crate) deferred_typescript_function_type_parameters: Vec<StaticOccurrence>,
    /// First Read of a TypeScript parameter pattern binding after earlier edges.
    pub(crate) typescript_destructured_parameter_start: Option<usize>,
    /// Pattern binding Reads awaiting capacity after earlier package facts.
    pub(crate) deferred_typescript_destructured_parameters: Vec<StaticOccurrence>,
    /// First use of an anonymous TypeScript signature's type parameter.
    pub(crate) typescript_signature_type_parameter_start: Option<usize>,
    /// Signature type uses awaiting the capacity left by earlier references.
    pub(crate) deferred_typescript_signature_type_parameters: Vec<StaticOccurrence>,
    /// First reference to a type parameter written in a named function signature.
    pub(crate) typescript_declared_signature_type_parameter_start: Option<usize>,
    /// Type uses of declared signatures awaiting remaining edge capacity.
    pub(crate) deferred_typescript_declared_signature_type_parameters: Vec<StaticOccurrence>,
    /// First appended type use of a conditional inference parameter.
    pub(crate) typescript_inference_parameter_start: Option<usize>,
    pub(crate) deferred_typescript_inference_parameters: Vec<StaticOccurrence>,
    /// First checked body Read of a defaulted or rest parameter in a JavaScript arrow.
    pub(crate) javascript_wrapped_arrow_read_start: Option<usize>,
    /// Occurrences whose target a dependency or a standard library owns.
    pub(crate) external: OccurrenceRows<ExternalOccurrence>,
    /// Unanswered authored references, resolved after the established passes.
    pub(crate) external_references: BTreeMap<ProjectPath, Vec<rift_syntax::StaticReference>>,
    /// First new external site after all earlier edge batches.
    pub(crate) late_external_start: Option<usize>,
    /// Edge kinds of sites left without a target.
    pub(crate) omitted: BTreeMap<rift_protocol::read::EdgeKind, u64>,
    pub(crate) analyzed_sources: usize,
    pub(crate) unavailable_sources: usize,
    pub(crate) unresolved_sites: usize,
    pub(crate) edge_calls: BTreeMap<rift_core::SourceUnitId, EdgeCallCoverage>,
    pub(crate) replay: Option<Arc<StaticReplay>>,
    /// The files this pass did not resolve: their rows are the earlier publication's.
    pub(crate) left_to_base: BTreeSet<ProjectPath>,
    /// Files whose rows were taken from the previous overlay. These must stay
    /// in this overlay even when they have no rows and the base does.
    pub(crate) from_overlay: BTreeSet<ProjectPath>,
    /// Those of [`Self::left_to_base`] whose rows name a declaration that moved since.
    pub(crate) placed_again: BTreeSet<ProjectPath>,
    /// The present places of these declarations.
    pub(crate) places: Places,
    /// The batch boundaries over the rows [`Self::retain_units`] kept. The starts above
    /// name positions of the rows before it.
    retained_boundaries: Option<BatchBoundaries>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct EdgeCallCoverage {
    pub(crate) language: rift_protocol::read::Language,
    pub(crate) unavailable: bool,
    pub(crate) unresolved: Vec<ByteRange>,
    /// Edge kinds of this unit's sites left without a target.
    pub(crate) omitted: BTreeMap<rift_protocol::read::EdgeKind, u64>,
}

impl EdgeCallCoverage {
    fn add_omission(&mut self, kind: rift_protocol::read::EdgeKind, count: u64) {
        let total = self.omitted.entry(kind).or_default();
        *total = total.saturating_add(count);
    }

    fn recover(&mut self, kind: rift_protocol::read::EdgeKind, count: usize) {
        if let Some(remaining) = self.omitted.get_mut(&kind) {
            *remaining = remaining.saturating_sub(u64::try_from(count).unwrap_or(u64::MAX));
            if *remaining == 0 {
                self.omitted.remove(&kind);
            }
        }
    }

    fn captured(document: &StaticSource<'_>) -> Self {
        let mut coverage = Self {
            language: document.facts.language().clone(),
            unavailable: admitted_facts(document).is_none(),
            unresolved: Vec::new(),
            omitted: BTreeMap::new(),
        };
        if document.facts.has_errors()
            && document.language().is_some_and(|language| {
                language.is_ecmascript() || language == ShippedLanguage::Python
            })
        {
            if let Ok(end) = u64::try_from(document.source.len()) {
                coverage.unresolved.push(ByteRange { start: 0, end });
            } else {
                coverage.unavailable = true;
            }
        }
        coverage
    }
}

/// Captured local documents at their initial project placements, before namespace aliases.
#[derive(Clone, Copy)]
pub(crate) struct ReexportCapture<'a> {
    pub(crate) documents: &'a [&'a crate::IndexedFile],
    pub(crate) previous: Option<&'a StaticReplay>,
    pub(crate) namespace: Option<&'a crate::analyzer::module::TypeScriptModuleCache>,
    /// Whether the files keep the re-exports of an earlier publication, so none is prepared.
    pub(crate) kept: bool,
}

pub(crate) fn prepare_javascript_reexports(
    input: &ModulePlacementInput<'_>,
    prepared: &mut crate::analyzer::module::PreparedModule,
    selected: &[crate::analyzer::module::SelectedFile<'_>],
    placements: &[&DocumentPlacement],
    captured: Option<ReexportCapture<'_>>,
) {
    if captured.is_none_or(|capture| !capture.kept) {
        javascript_reexports::prepare(input, prepared, selected, placements, captured);
    }
}

/// The coverage of a selection whose static pass has not run: no occurrence, and every
/// supported unit reports unavailable call coverage.
pub(crate) fn deferred(documents: &[StaticSource<'_>]) -> StaticResolution {
    let edge_calls: BTreeMap<_, _> = documents
        .iter()
        .filter(|document| supported_language(document.facts))
        .map(|document| {
            let mut coverage = EdgeCallCoverage::captured(document);
            coverage.unavailable = true;
            (document.placement.unit().clone(), coverage)
        })
        .collect();
    StaticResolution {
        unavailable_sources: edge_calls.len(),
        edge_calls,
        ..StaticResolution::default()
    }
}

/// Runs one static pass over a captured source selection.
pub(crate) fn resolve(
    graph: &NormalizedGraph,
    documents: &[StaticSource<'_>],
    shared: &[StaticSource<'_>],
    namespace: &ModulePlacementInput<'_>,
) -> StaticResolution {
    resolve_by(graph, (documents, shared), namespace, Index::resolve_files)
}

/// Runs a static pass using owned file results from an earlier captured workspace.
pub(crate) fn resolve_reusing(
    graph: &NormalizedGraph,
    documents: &[StaticSource<'_>],
    shared: &[StaticSource<'_>],
    namespace: &ModulePlacementInput<'_>,
    previous: Option<&StaticReplay>,
) -> StaticResolution {
    resolve_reusing_from(graph, documents, shared, namespace, previous, None)
}

/// Runs a primary pass from in-memory results and optional immutable replay rows.
pub(crate) fn resolve_reusing_with_artifacts(
    graph: &NormalizedGraph,
    documents: &[StaticSource<'_>],
    shared: &[StaticSource<'_>],
    namespace: &ModulePlacementInput<'_>,
    previous: Option<&StaticReplay>,
    artifacts: &StaticReplaySource<'_>,
) -> StaticResolution {
    resolve_reusing_from(
        graph,
        documents,
        shared,
        namespace,
        previous,
        Some(artifacts),
    )
}

fn resolve_reusing_from(
    graph: &NormalizedGraph,
    documents: &[StaticSource<'_>],
    shared: &[StaticSource<'_>],
    namespace: &ModulePlacementInput<'_>,
    previous: Option<&StaticReplay>,
    artifacts: Option<&StaticReplaySource<'_>>,
) -> StaticResolution {
    if !documents
        .iter()
        .any(|document| document.replay_facts.is_some())
    {
        return resolve(graph, documents, shared, namespace);
    }
    resolve_by_prepared(
        graph,
        (documents, shared),
        namespace,
        previous,
        |index, work, resolution, succession| {
            let replay =
                replay::Replay::new(index, namespace, shared, previous, artifacts, succession);
            index.resolve_files_using(work, resolution, Some(replay));
        },
    )
}

/// Runs one static pass whose files `files` resolves against the built index.
fn resolve_by<'source>(
    graph: &'source NormalizedGraph,
    documents: (
        &'source [StaticSource<'source>],
        &'source [StaticSource<'source>],
    ),
    namespace: &ModulePlacementInput<'source>,
    files: impl FnOnce(&Index<'source>, &mut Work, &mut StaticResolution),
) -> StaticResolution {
    resolve_by_prepared(
        graph,
        documents,
        namespace,
        None,
        |index, work, resolution, _| files(index, work, resolution),
    )
}

fn resolve_by_prepared<'source>(
    graph: &'source NormalizedGraph,
    documents: (
        &'source [StaticSource<'source>],
        &'source [StaticSource<'source>],
    ),
    namespace: &ModulePlacementInput<'source>,
    previous: Option<&StaticReplay>,
    files: impl FnOnce(&Index<'source>, &mut Work, &mut StaticResolution, replay::Succession),
) -> StaticResolution {
    let mut edge_calls: BTreeMap<_, _> = documents
        .0
        .iter()
        .filter(|document| supported_language(document.facts))
        .map(|document| {
            (
                document.placement.unit().clone(),
                EdgeCallCoverage::captured(document),
            )
        })
        .collect();
    let mut work = Work::new();
    let Some((index, succession)) = rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.static_prepare",
        { Index::new_prepared(graph, documents, namespace, &mut work, previous) }
    ) else {
        let cancelled = namespace.cancelled();
        if !cancelled && !edge_calls.is_empty() {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.static_prepare",
                files = edge_calls.len(),
                "Could not prepare static analysis. No static edges are available for these files"
            );
        }
        for coverage in edge_calls.values_mut() {
            coverage.unavailable = true;
        }
        let unavailable = StaticResolution {
            cancelled,
            edge_calls,
            ..StaticResolution::default()
        };
        return unavailable;
    };
    let mut resolution = StaticResolution {
        limited: index.python.limited,
        unavailable_sources: index.unavailable_sources,
        edge_calls,
        ..StaticResolution::default()
    };
    rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.static_primary",
        {
            files(&index, &mut work, &mut resolution, succession);
        }
    );
    if resolution.cancelled {
        return StaticResolution {
            cancelled: true,
            ..StaticResolution::default()
        };
    }
    rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.static_late",
        { resolve_late(&index, documents.1, namespace, work, resolution) }
    )
}

fn resolve_late<'source>(
    index: &Index<'source>,
    shared: &'source [StaticSource<'source>],
    namespace: &ModulePlacementInput<'_>,
    mut work: Work,
    mut resolution: StaticResolution,
) -> StaticResolution {
    append_deferred_ecmascript(&mut resolution);
    let earlier = index.left_to_base.get().and_then(|left| left.earlier_rust);
    if earlier.is_none() && !index.leaves_rust_to_base() {
        resolve_rust_late(index, shared, namespace, &mut work, &mut resolution);
    }
    external::admit_declared(&index.owners, &mut resolution.external);
    resolution.python_comprehension_start =
        resolution.append_python_rows(PythonStage::Comprehensions);
    resolution.javascript_callback_pattern_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_javascript_callback_patterns,
    );
    let mut resolution = resolve_late_after_rust(index, work, resolution);
    if let Some(left) = index.left_to_base.get()
        && let Some(overlay) = earlier.or(left.earlier_javascript)
    {
        let files = index.files.values().filter(|file| match file.language {
            Some(ShippedLanguage::Rust) => earlier.is_some(),
            Some(language) if language.is_ecmascript() => {
                left.earlier_javascript.is_some()
                    && !left
                        .javascript_from_base
                        .contains(file.document.path.as_str())
            }
            _ => false,
        });
        overlay.restate_overlay_rows(&mut resolution, files.map(|file| file.document.path));
    }
    resolution
}

/// Adds the late Rust passes of every file, and the uses of the sources several crates
/// compile.
fn resolve_rust_late<'source>(
    index: &Index<'source>,
    shared: &'source [StaticSource<'source>],
    namespace: &ModulePlacementInput<'_>,
    work: &mut Work,
    resolution: &mut StaticResolution,
) {
    let late = std::mem::take(&mut resolution.rust_late);
    for late in &late {
        work.used = work.used.saturating_add(late.work());
    }
    resolution.append_rust_late(&late);
    index.resolve_rust_shared_sources(shared, namespace, work, resolution);
    resolution.append_rust_parent_modules(&late);
}

/// The late passes after the Rust and first Python passes, in their fixed order.
fn resolve_late_after_rust(
    index: &Index<'_>,
    mut work: Work,
    mut resolution: StaticResolution,
) -> StaticResolution {
    resolution.javascript_lexical_alias_call_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::AliasCalls);
    resolution.javascript_assigned_member_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::AssignedMembers);
    resolution.typescript_signature_type_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_signature_type_parameters,
    );
    resolution.typescript_local_export_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::LocalExports);
    resolution.python_value_qualifier_start =
        resolution.append_python_stage(PythonStage::ValueQualifiers);
    resolution.typescript_declared_signature_type_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_declared_signature_type_parameters,
    );
    resolution.typescript_inference_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_inference_parameters,
    );
    append_python_annotation_stages(&mut resolution);
    append_ecmascript_module_stages(&mut resolution);
    resolution.python_dataclass_initializer_start =
        resolution.append_python_rows(PythonStage::DataclassKeywords);
    resolution.python_assignment_expression_start =
        resolution.append_python_rows(PythonStage::AssignmentExpressions);
    resolution.typescript_property_selector_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::PropertySelectors);
    resolution.python_lambda_parameter_start =
        resolution.append_python_rows(PythonStage::LambdaParameters);
    resolution.typescript_keyof_member_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::KeyofMembers);
    resolution.typescript_conditional_keyof_member_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::ConditionalKeyofMembers);
    index.resolve_external_references(&mut work, &mut resolution);
    resolution.javascript_returned_local_call_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::ReturnedLocalCalls);
    resolution.python_scoped_alias_start =
        resolution.append_python_rows(PythonStage::ScopedAliases);
    let passes = std::mem::take(&mut resolution.ecmascript_passes);
    debug_assert!(
        passes.values().all(EcmaScriptPasses::joined),
        "every JavaScript and TypeScript stage has joined"
    );
    let passes = std::mem::take(&mut resolution.python_passes);
    debug_assert!(
        passes.values().all(|passes| passes.steps().is_empty()),
        "every Python stage has joined"
    );
    resolution
}

/// Adds the stages of the imports, exports and named members of every JavaScript and
/// TypeScript file.
fn append_ecmascript_module_stages(resolution: &mut StaticResolution) {
    resolution.commonjs_export_import_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::CommonJsExportImports);
    resolution.typescript_incomplete_local_export_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::IncompleteLocalExports);
    resolution.typescript_imported_export_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::ImportedExportSelectors);
    resolution.typescript_inline_import_type_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::InlineImportTypes);
    resolution.commonjs_argument_import_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::CommonJsArgumentImports);
    resolution.typescript_inline_import_module_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::InlineImportModules);
    resolution.typescript_namespace_type_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::NamespaceTypeUses);
    resolution.javascript_wrapped_arrow_read_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::WrappedArrowReads);
    resolution.typescript_enum_qualifier_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::EnumQualifiers);
    resolution.javascript_call_object_selector_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::CallObjectSelectors);
    resolution.typescript_namespace_local_export_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::NamespaceLocalExports);
}

/// Adds the property receivers and the annotation stages of every Python file.
fn append_python_annotation_stages(resolution: &mut StaticResolution) {
    resolution.python_property_receiver_start =
        resolution.append_python_rows(PythonStage::PropertyReceivers);
    resolution.python_annotation_qualifier_start =
        resolution.append_python_rows(PythonStage::NestedAnnotations);
    resolution.python_direct_annotation_qualifier_start =
        resolution.append_python_rows(PythonStage::DirectAnnotations);
    resolution.python_wildcard_module_start =
        resolution.append_python_rows(PythonStage::WildcardModules);
    let written = resolution.append_python_rows(PythonStage::LegacyAnnotations);
    let quoted = resolution.append_python_rows(PythonStage::QuotedLegacyAnnotations);
    resolution.python_legacy_annotation_qualifier_start = written.or(quoted);
    resolution.python_loop_read_start = resolution.append_python_rows(PythonStage::LoopReads);
}

fn report_static_file_pass(total: Duration, evaluation: Duration) {
    // Ordered time includes scheduling, reserving output, and joining runs in path order.
    let ordered = total.saturating_sub(evaluation);
    rift_tracing::info!(
        component = "analysis",
        operation = "analysis.static_file_pass",
        evaluation_us = u64::try_from(evaluation.as_micros()).unwrap_or(u64::MAX),
        ordered_us = u64::try_from(ordered.as_micros()).unwrap_or(u64::MAX),
        "Evaluated and joined captured static files"
    );
}

fn append_deferred_ecmascript(resolution: &mut StaticResolution) {
    resolution.literal_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::LiteralContainment);
    resolution.callback_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_callback_parameters,
    );
    resolution.overload_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_overload_parameters,
    );
    resolution.javascript_method_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_javascript_method_parameters,
    );
    resolution.scoped_javascript_function_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_scoped_javascript_parameters,
    );
    resolution.scoped_javascript_lexical_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::ScopedLexical);
    resolution.typescript_type_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_type_parameters,
    );
    resolution.javascript_shorthand_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_javascript_shorthand_parameters,
    );
    resolution.javascript_wrapped_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_javascript_wrapped_parameters,
    );
    resolution.javascript_destructured_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_javascript_destructured_parameters,
    );
    resolution.typescript_union_property_start =
        resolution.append_ecmascript_stage(EcmaScriptStage::UnionProperties);
    resolution.typescript_method_type_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_method_type_parameters,
    );
    resolution.typescript_function_type_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_function_type_parameters,
    );
    resolution.typescript_destructured_parameter_start = append_late_occurrences(
        &mut resolution.occurrences,
        &mut resolution.deferred_typescript_destructured_parameters,
    );
}

fn append_late_occurrences(
    occurrences: &mut OccurrenceRows,
    pending: &mut Vec<StaticOccurrence>,
) -> Option<usize> {
    if pending.is_empty() {
        return None;
    }
    let start = occurrences.len();
    occurrences.extend(std::mem::take(pending));
    Some(start)
}

/// What one file's pass adds, held apart until the files join in path order.
struct FileResolution {
    resolution: StaticResolution,
    deferred_references: Option<DeferredReferences>,
    /// Work counted for replay retention.
    used: usize,
}

enum DeferredReferences {
    /// Every pass of a Python file, resolved already and joining stage by stage.
    Python(PythonPasses),
    /// Every pass of a JavaScript or TypeScript file, resolved already as well.
    EcmaScript(EcmaScriptPasses),
    Rust {
        pass: RustReferencePass,
        macro_imports: Vec<ByteRange>,
    },
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
enum RustReferencePass {
    Paths,
    RootMacros,
    TextualMacros,
    MacroImports,
    LocalBindings,
    /// Every pass after the queued ones ([`rust::RustLate`]).
    Late,
}

impl get_size2::GetSize for RustReferencePass {}

impl RustReferencePass {
    const ALL: [Self; 6] = [
        Self::Paths,
        Self::RootMacros,
        Self::TextualMacros,
        Self::MacroImports,
        Self::LocalBindings,
        Self::Late,
    ];

    /// The next class after this one that has source evidence in `file`.
    fn following(self, file: &File<'_>, macro_imports: &[ByteRange]) -> Option<Self> {
        let imports = !macro_imports.is_empty();
        let textual = imports || !file.facts.rust_textual_macro_calls().is_empty();
        let root = textual || !file.facts.rust_root_macro_calls().is_empty();
        let locals = (file.rust_local_count != 0).then_some(Self::LocalBindings);
        match self {
            Self::Paths => root.then_some(Self::RootMacros).or(locals),
            Self::RootMacros => textual.then_some(Self::TextualMacros).or(locals),
            Self::TextualMacros => imports.then_some(Self::MacroImports).or(locals),
            Self::MacroImports => locals,
            Self::LocalBindings | Self::Late => None,
        }
    }
}

struct DeferredImports<'source> {
    python_qualifiers: Vec<python_edges::PythonImportQualifier<'source>>,
    rust_macros: Vec<ByteRange>,
}

/// The `append` calls on one Python list, each with its appended expression.
type PythonAppends = Vec<(ByteRange, ByteRange)>;

#[derive(Debug)]
struct Work {
    used: usize,
    scratch: crate::resolution_budget::Scratch,
    python_depth: usize,
    python_importing: bool,
    /// Python expressions whose stated type is being read, by file and range.
    python_expressions: BTreeSet<(usize, ByteRange)>,
    /// The `append` calls read for each Python list, by file and name.
    python_appends: BTreeMap<(usize, ByteRange), Option<PythonAppends>>,
    /// Whether the assignments of one Python attribute are being compared.
    python_comparing: bool,
    /// What the Python method whose values are being read is called on.
    python_called: Option<python_edges::lookups::Receiver>,
    /// Whether a function without a return annotation gives no class.
    python_written: bool,
    python_reads: python_edges::lookups::Reads,
    /// Active type and value questions, by lookup site, source path and expression.
    javascript_active: BTreeSet<(&'static str, u32, usize, ByteRange)>,
    javascript_reads: javascript_lookups::Reads,
    rust_owners: rust::ReceiverOwners,
    jvm: jvm::Guard,
}

impl crate::resolution_budget::Scratch {
    fn at(&mut self, bytes: usize, file: &File<'_>, range: ByteRange) -> Option<()> {
        self.reserve(
            bytes,
            file.document.path.as_str(),
            file.text(range).unwrap_or_default(),
        )
    }
}

impl Work {
    fn new() -> Self {
        Self {
            used: 0,
            scratch: crate::resolution_budget::Scratch::new(),
            python_depth: 0,
            python_importing: false,
            python_expressions: BTreeSet::new(),
            python_appends: BTreeMap::new(),
            python_comparing: false,
            python_called: None,
            python_written: false,
            python_reads: python_edges::lookups::Reads::default(),
            javascript_active: BTreeSet::new(),
            javascript_reads: javascript_lookups::Reads::default(),
            rust_owners: rust::ReceiverOwners::default(),
            jvm: jvm::Guard::default(),
        }
    }

    /// Follows a chain of expression ranges without nesting calls. Active
    /// sites stay indexed until the entire chain has answered.
    #[track_caller]
    fn javascript_chain<T>(
        &mut self,
        file: &File<'_>,
        mut range: ByteRange,
        mut read: impl FnMut(&mut Self, ByteRange, &mut Option<ByteRange>) -> Option<T>,
    ) -> Option<T> {
        let caller = std::panic::Location::caller();
        let mut keys = Vec::new();
        let mut scratch = crate::resolution_budget::Scratch::new();
        let found = loop {
            let key = (
                caller.file(),
                caller.line(),
                file.document.path.as_str().as_ptr() as usize,
                range,
            );
            if scratch
                .at(5 * std::mem::size_of_val(&key), file, range)
                .is_none()
                || !self.javascript_active.insert(key)
            {
                break None;
            }
            keys.push(key);
            let mut next = None;
            let answer = read(self, range, &mut next);
            let Some(at) = next else {
                break answer;
            };
            range = at;
        };
        for key in keys {
            self.javascript_active.remove(&key);
        }
        found
    }

    /// Re-entering the same operation on the same expression is a cycle.
    /// The caller distinguishes, for example, reading a type from reading a value.
    #[track_caller]
    fn javascript_lookup<T>(
        &mut self,
        file: &File<'_>,
        range: ByteRange,
        lookup: impl FnOnce(&mut Self) -> Option<T>,
    ) -> Option<T> {
        let caller = std::panic::Location::caller();
        let key = (
            caller.file(),
            caller.line(),
            file.document.path.as_str().as_ptr() as usize,
            range,
        );
        self.scratch.ready()?;
        if !self.javascript_active.insert(key) {
            return None;
        }
        let result = lookup(self);
        self.javascript_active.remove(&key);
        result
    }

    /// Only start a retry at an outer question, where no suspended caller
    /// depends on a cached answer to make progress.
    fn with_cached_answers<T>(&mut self, mut read: impl FnMut(&mut Self) -> T) -> T {
        if !self.scratch.is_empty() {
            if let Some(result) = crate::resolution_budget::Lookup::try_cached(|| read(self)) {
                return result;
            }
            self.discard_answers();
        }
        read(self)
    }

    fn discard_answers(&mut self) {
        self.javascript_reads = javascript_lookups::Reads::default();
        self.python_reads.discard();
        self.scratch = crate::resolution_budget::Scratch::new();
    }

    fn python_lookup<T>(&mut self, mut lookup: impl FnMut(&mut Self) -> Option<T>) -> Option<T> {
        if self.python_reads.waits() {
            return None;
        }
        self.scratch.ready()?;
        let attempt = crate::resolution_budget::Lookup::start();
        self.python_depth += 1;
        let result = if self.python_depth == 1 {
            self.with_cached_answers(lookup)
        } else {
            lookup(self)
        };
        self.python_depth -= 1;
        if attempt.refused() {
            if self.python_depth == 0 {
                self.discard_answers();
            }
            return None;
        }
        if self.python_depth == 0 {
            let incomplete = self.python_reads.refusals.cuts != 0;
            self.python_reads.end(&mut self.scratch);
            if incomplete {
                return None;
            }
        }
        result
    }

    /// Reads the type an expression of one file states. An expression whose own type depends
    /// on it states none.
    fn python_expression<T>(
        &mut self,
        file: &File<'_>,
        range: ByteRange,
        mut lookup: impl FnMut(&mut Self, ByteRange, &mut Option<ByteRange>) -> Option<T>,
    ) -> Option<T> {
        // Keep aliases active until the last expression answers. A long chain
        // spends scratch space, without a stack frame per assignment.
        self.python_lookup(|work| {
            let mut range = range;
            let mut active = Vec::new();
            let mut scratch = crate::resolution_budget::Scratch::new();
            let result = loop {
                let key = (file.document.path.as_str().as_ptr() as usize, range);
                if scratch
                    .at(5 * std::mem::size_of_val(&key), file, range)
                    .is_none()
                {
                    break None;
                }
                if !work.python_expressions.insert(key) {
                    work.python_reads.refusals.cycles += 1;
                    break None;
                }
                active.push(key);
                let mut next = None;
                let found = lookup(work, range, &mut next);
                let Some(alias) = next else {
                    break found;
                };
                if work.python_reads.waits() {
                    break None;
                }
                range = alias;
            };
            for key in active {
                work.python_expressions.remove(&key);
            }
            result
        })
    }

    /// Compares the assignments of one Python attribute. The attributes their values read are
    /// not compared in turn.
    fn python_comparison(&mut self, compare: impl FnOnce(&mut Self) -> bool) -> bool {
        if self.python_comparing {
            return false;
        }
        self.python_comparing = true;
        let result = compare(self);
        self.python_comparing = false;
        result
    }

    /// Reads the object's result before falling back to the declaring class's written type.
    /// A known refusal never takes that fallback.
    fn python_written_first<T>(
        &mut self,
        called: Option<python_edges::lookups::Receiver>,
        lookup: impl Fn(&mut Self) -> python_edges::Lookup<T>,
    ) -> python_edges::Lookup<T> {
        use python_edges::Lookup;
        let around = std::mem::replace(&mut self.python_called, called);
        let stated = self.python_written_only(&lookup);
        let found = match stated {
            Lookup::Unknown if !self.python_written && !self.python_reads.waits() => lookup(self),
            stated => stated,
        };
        let found = if matches!(found, Lookup::Unknown)
            && !self.python_written
            && !self.python_reads.waits()
        {
            self.python_called = None;
            self.python_written_only(&lookup)
        } else {
            found
        };
        self.python_called = around;
        found
    }

    /// Reads a value by written types alone, retaining the object of the method.
    fn python_written_only<T>(&mut self, lookup: impl FnOnce(&mut Self) -> T) -> T {
        let around = std::mem::replace(&mut self.python_written, true);
        let stated = lookup(self);
        self.python_written = around;
        stated
    }

    fn jvm_lookup<'source, T: jvm::Answer<'source>>(
        &mut self,
        index: &Index<'source>,
        question: &jvm::Question,
        lookup: impl FnOnce(&mut Self) -> Option<T>,
    ) -> Option<T> {
        if let Some(answer) = self.jvm.closed.get(question) {
            return answer.as_ref().and_then(|answer| T::restore(index, answer));
        }
        if !self.jvm.enter(question) {
            return None;
        }
        let result = lookup(self);
        self.jvm
            .closed
            .insert(question.clone(), result.as_ref().map(T::remember));
        self.jvm.leave(question).then_some(result).flatten()
    }

    fn charge(&mut self) {
        self.used = self.used.saturating_add(1);
    }
}

#[derive(Debug, Clone, Copy)]
struct Target<'source> {
    file: &'source StaticSource<'source>,
    symbol: &'source SyntaxSymbol,
}

impl Target<'_> {
    fn callable(self) -> Option<Self> {
        self.symbol
            .kinds
            .contains(&SymbolKind::Callable)
            .then_some(self)
    }

    fn admitted_path(self) -> Option<Vec<String>> {
        // Namespace suffixes select a physical declaration after Rust name lookup.
        if ShippedLanguage::of(self.file.facts.language()) == Some(ShippedLanguage::Rust)
            && let Some(anchor) = self
                .file
                .placement
                .logical_identity(&self.symbol.qualified_name)
        {
            return Some(anchor.path().as_components().to_vec());
        }
        Some(self.admitted_identity()?.path().as_components().to_vec())
    }

    fn admitted_identity(self) -> Option<rift_protocol::identity::SymbolAddress> {
        let anchor = self
            .file
            .placement
            .logical_identity_for_symbol(self.symbol)?;
        rift_protocol::identity::SymbolAddress::parse(anchor.as_str()).ok()
    }
}

type Bindings<'source> = BTreeMap<&'source str, Vec<&'source StaticBinding>>;

/// Bindings of one name by scope, each scope's bindings in declaration order.
type ScopedBindings<'source> = EnclosingDefinitions<Vec<&'source StaticBinding>>;

/// Bindings of one name a lookup still reads in declaration order. A longer list is read
/// through its scopes, so a lookup costs the scopes around the position.
const SCANNED_BINDINGS_MAX: usize = 16;

/// Keep the selected configuration separate from the builds in which the item can occur.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ItemCondition {
    selected: crate::analyzer::module::RustAdmission,
    builds: crate::analyzer::module::RustAdmission,
}

/// The contribution that stands for a member declared several times (D38): one declaration
/// beside members assigned to its class (`on: Handler` and `this.on = ...`), or members
/// assigned only. Any other repetition, such as overloads, stays ambiguous.
fn member_contribution<'source>(
    mut candidates: impl Iterator<Item = &'source SyntaxSymbol> + Clone,
) -> Option<&'source SyntaxSymbol> {
    let assigned = |symbol: &SyntaxSymbol| {
        symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
    };
    if !candidates.clone().any(assigned)
        || !candidates.clone().all(|symbol| {
            matches!(
                EcmaScriptSymbolKind::parse(symbol.kind),
                Some(EcmaScriptSymbolKind::Method | EcmaScriptSymbolKind::Property)
            )
        })
    {
        return None;
    }
    let mut declared = candidates.clone().filter(|symbol| !assigned(symbol));
    match (declared.next(), declared.next()) {
        (Some(symbol), None) => Some(symbol),
        (None, _) => candidates.next(),
        (Some(_), Some(_)) => None,
    }
}

struct EcmaScriptParameter<'source> {
    symbol: &'source SyntaxSymbol,
    site: &'source StaticParameter,
}

type EcmaScriptParameters<'source> =
    BTreeMap<&'source str, BTreeMap<ByteRange, EcmaScriptParameter<'source>>>;

/// One captured file, and the tables its lookups read.
struct File<'source> {
    document: &'source StaticSource<'source>,
    /// The shipped language of `document`, read once for every lookup in the file.
    language: Option<ShippedLanguage>,
    facts: &'source StaticFacts,
    /// The nearest package directory, borrowed from the importing path. A fresh
    /// selection starts empty even when it carries the previous file's facts.
    javascript_package: OnceLock<Option<&'source str>>,
    /// The other crate, by its position among the file's crate keys after the first, whose
    /// module tree this reading of a Rust file follows; `None` reads it in its own crate.
    rust_crate_context: Option<usize>,
    /// The builds that select this module file.
    rust_placement: OnceLock<crate::analyzer::module::RustAdmission>,
    /// Effective conditions by boundary, also for carried files without lookup tables.
    rust_admissions: OnceLock<rust::Admissions>,
    /// The conditions around written sites, including the module declaring this file.
    rust_guards: OnceLock<Box<conditional_rust::Scopes>>,
    /// Rust modules this file's conditional item chains declare, with their admission.
    chain_modules: BTreeMap<&'source str, crate::analyzer::module::RustAdmission>,
    /// Ordered textual macro definitions, scope changes and opaque arguments.
    rust_macro_scopes: OnceLock<rust::MacroScopes<'source>>,
    /// The Rust implementations around a position, each by its place in the file. Built by
    /// the first lookup; a file nobody looks into has none.
    implementations: OnceLock<EnclosingDefinitions<usize>>,
    /// The Rust imports of the file by their place. Built by the first lookup, like
    /// `implementations`, and without the tables.
    rust_imports: OnceLock<rust::RustImports<'source>>,
    /// The headers of a Rust file, read by the steps that go through every one. `None` in it
    /// when a place they name is not in the text.
    rust_headers: OnceLock<Option<Arc<rust::FileHeaders>>>,
    /// The work of building the tables.
    prepared: usize,
    /// Set for a file that is as the previous publication captured it. Its tables are built
    /// when a lookup reads one of them.
    carried: Option<Carried>,
    // Most carried files need no lookups. Keep the table storage out of
    // both the parallel preparation results and the ordered file map.
    tables: OnceLock<Box<FileTables<'source>>>,
}

/// What an unchanged file takes over instead of its tables.
struct Carried {
    source: Arc<replay::Source>,
    declarations: Option<Arc<Declarations>>,
}

impl<'source> std::ops::Deref for File<'source> {
    type Target = FileTables<'source>;

    fn deref(&self) -> &Self::Target {
        self.tables.get_or_init(|| self.carried_tables())
    }
}

impl std::ops::DerefMut for File<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if self.tables.get().is_none() {
            self.tables = OnceLock::from(self.carried_tables());
        }
        self.tables.get_mut().expect("file tables just built")
    }
}

/// The rows of one file by the name they are about.
///
/// A file reads another Python module by names alone. So each lookup in the table of a Python
/// file tells the step that runs which name it asked for, also when there is no row.
struct Named<'source, V> {
    rows: BTreeMap<&'source str, V>,
    /// The path of a Python file. The steps over other languages read whole files.
    path: Option<&'source str>,
}

impl<'source, V> Named<'source, V> {
    const fn new(path: Option<&'source str>) -> Self {
        Self {
            rows: BTreeMap::new(),
            path,
        }
    }

    fn record(&self, name: &str) {
        if let Some(path) = self.path {
            replay::record_name(path, name);
        }
    }

    fn get(&self, name: &str) -> Option<&V> {
        self.record(name);
        self.rows.get(name)
    }

    fn contains_key(&self, name: &str) -> bool {
        self.record(name);
        self.rows.contains_key(name)
    }
}

/// The lookup tables of one file. They follow from the file and from what the
/// configuration and the graph admit of it.
struct FileTables<'source> {
    by_name: Named<'source, Vec<&'source StaticBinding>>,
    /// Extern crate aliases are resolved after existing name, call and publication work.
    rust_extern_aliases: Vec<&'source StaticBinding>,
    jvm_stars: Vec<&'source StaticBinding>,
    /// Authored bindings that can shadow an implicit runtime spelling.
    rust_runtime_aliases: BTreeMap<&'source str, EnclosingDefinitions<&'source StaticBinding>>,
    /// Exact class initializer bodies, by the stable variable's physical name.
    javascript_class_bodies: BTreeMap<ByteRange, ByteRange>,
    /// The names with more than [`SCANNED_BINDINGS_MAX`] bindings whose scopes nest.
    by_scope: Named<'source, ScopedBindings<'source>>,
    declarations: OnceLock<Arc<Declarations>>,
    reused_declarations: bool,
    /// The reference prefix and declaration count before additional Rust bindings.
    primary_reference_count: usize,
    rust_local_count: usize,
    rust_shorthand: bool,
    rust_receivers: Vec<&'source SyntaxSymbol>,
    rust_call_owners: rust::CallOwners,
    rust_generics: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    rust_library_root: Option<&'source SyntaxSymbol>,
    package_binding_count: usize,
    package_binding_admission: Vec<bool>,
    ecmascript_parameters: EcmaScriptParameters<'source>,
    typescript_method_parameters: EcmaScriptParameters<'source>,
    javascript_callback_parameters: BTreeMap<ByteRange, EcmaScriptParameter<'source>>,
    javascript_callback_patterns: BTreeMap<ByteRange, EcmaScriptParameter<'source>>,
    typescript_overload_parameters: BTreeMap<ByteRange, EcmaScriptParameter<'source>>,
    javascript_method_parameters: BTreeMap<ByteRange, EcmaScriptParameter<'source>>,
    scoped_javascript_parameters: BTreeMap<ByteRange, EcmaScriptParameter<'source>>,
    typescript_type_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    javascript_wrapped_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    javascript_arrow_wrapped_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    javascript_destructured_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    typescript_destructured_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    typescript_function_type_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    typescript_signature_type_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    typescript_declared_signature_type_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    typescript_inference_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    typescript_method_type_parameters: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    javascript_shorthand_parameters: BTreeMap<ByteRange, EcmaScriptParameter<'source>>,
    /// Supplemental parameter witnesses do not participate in primary binding lookup.
    python_parameters: BTreeMap<ByteRange, Option<&'source SyntaxSymbol>>,
    python_lambda_parameters: BTreeMap<ByteRange, Option<&'source SyntaxSymbol>>,
    python_scoped_aliases: BTreeMap<ByteRange, Option<&'source SyntaxSymbol>>,
    python_loop_bindings: BTreeMap<ByteRange, Option<&'source SyntaxSymbol>>,
    python_assignment_expression_bindings: BTreeMap<ByteRange, Option<&'source SyntaxSymbol>>,
    has_python_property_receiver: bool,
    python_comprehension_bindings: BTreeMap<ByteRange, &'source SyntaxSymbol>,
    classes: EnclosingDefinitions<&'source SyntaxSymbol>,
    class_scopes: BTreeSet<ByteRange>,
    assignments: AssignmentTargets<'source>,
    python_values: BTreeMap<u64, StaticBindingKind>,
    python_whole: python_edges::WholeFile,
    /// Deleted Python names, by spelling and function. A lookup records
    /// the name itself ([`Named::record`]).
    python_deletions: BTreeMap<(&'source str, ByteRange), Vec<&'source PythonDeletion>>,
    /// The end of each part that the enclosing scope evaluates, by scope and start.
    python_evaluated_outside: BTreeMap<(ByteRange, u64), u64>,
    /// Python assignment targets, including the whole left side of a chain.
    python_targets: EnclosingDefinitions<ByteRange>,
    /// The Python lambdas, comprehensions and generator expressions around a position.
    python_expressions: EnclosingDefinitions<ByteRange>,
    /// The unread ranges of a Rust file, or of a Python file with an error, around a position.
    unread_ranges: EnclosingDefinitions<ByteRange>,
    /// The Python, JavaScript and TypeScript loop statements around a position.
    python_loops: EnclosingDefinitions<ByteRange>,
    /// The star imports of a Python file, the last one first.
    python_stars: Vec<&'source StaticBinding>,
    /// The Python `isinstance` checks that hold around a position.
    python_class_checks: EnclosingDefinitions<&'source PythonClassCheck>,
    /// The bindings of each Python name in the scopes that declare it `global`.
    python_globals: Named<'source, Vec<&'source StaticBinding>>,
    /// Python annotation ranges by start, which can be evaluated after later statements.
    python_annotations: BTreeMap<u64, u64>,
    /// Python names with a non-None check and the branch it admits.
    python_non_none: Named<'source, Vec<(ByteRange, ByteRange)>>,
    /// The receiver parameters of the methods of a Python file, by the method's range.
    python_receivers: BTreeMap<ByteRange, Vec<&'source StaticBinding>>,
    /// The calls of a Python file by their first byte, the shortest first.
    python_calls: BTreeMap<u64, Vec<&'source StaticCall>>,
    /// The operations of a Python file by their first byte, the shortest first.
    python_operations: BTreeMap<u64, Vec<&'source PythonOperation>>,
    declared_types: BTreeMap<ByteRange, Option<ByteRange>>,
    /// Declaration name to the named element type its written array type states.
    element_types: BTreeMap<ByteRange, Option<ByteRange>>,
    /// Declaration name to the name its object literal initializer spreads last.
    spread_values: BTreeMap<ByteRange, ByteRange>,
    /// Start offsets of plain name writes whose value is a function written in place.
    function_writes: BTreeSet<u64>,
    type_signatures: BTreeSet<(ByteRange, bool)>,
    callbacks: javascript_callbacks::Callbacks<'source>,
    members: BTreeMap<ByteRange, Option<&'source rift_syntax::StaticMember>>,
    values: OnceLock<BTreeMap<ByteRange, &'source rift_syntax::StaticValue>>,
    javascript_checks: OnceLock<javascript_class_checks::ClassChecks<'source>>,
    /// The symbols by the name of their container, listed when a check compares two types.
    javascript_members: OnceLock<BTreeMap<&'source str, Vec<&'source SyntaxSymbol>>>,
    export_writes: BTreeMap<javascript_exports::ExportSlot<'source>, Option<u64>>,
    commonjs_class_initializations:
        BTreeMap<&'source str, &'source rift_syntax::SyntaxExportBinding>,
    /// The writes of `module.exports` and what they leave the module with.
    module_value: javascript_exports::ModuleValues<'source>,
    /// Names written as computed keys of the module's exports: `name` and its position in
    /// `module.exports[name] = value`.
    export_keys: Vec<(&'source str, u64)>,
    /// The file's export bindings by exported name; absent for facts without bindings.
    exports: Option<javascript_exports::ExportBindings<'source>>,
    member_writes: MemberWrites<'source>,
    unknown_member_writes: BTreeSet<Option<&'source str>>,
    conditions: Vec<(ByteRange, ItemCondition)>,
    /// The places of the heritage edges in the file, in the order of the declarations the
    /// edges start at. Built by the first lookup, like `implementations`.
    heritage: OnceLock<Vec<usize>>,
}

/// A computed key has no name. Literal keys use the same property value as calls.
type MemberWrites<'source> =
    BTreeMap<(ByteRange, Option<std::borrow::Cow<'source, str>>), Option<u64>>;

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct WriteTarget<'source> {
    /// A constructor or prototype write can replace any property.
    property: Option<&'source str>,
    /// Start of the only possible declaration, or a receiver that needs resolution.
    owner: Option<u64>,
}

#[derive(Default)]
struct AssignmentTargets<'source> {
    names: BTreeSet<&'source str>,
    /// Start offsets of the writes to each plain name.
    name_writes: BTreeMap<&'source str, Vec<u64>>,
    members: BTreeSet<(&'source str, std::borrow::Cow<'source, str>)>,
    /// Assignment ordinals in source order within each target.
    member_writes: Vec<(WriteTarget<'source>, usize)>,
    unknown: bool,
}

impl<'source> AssignmentTargets<'source> {
    fn add(
        &mut self,
        target: &'source str,
        start: u64,
        ordinal: usize,
        owner: impl FnOnce(&str) -> Option<u64>,
    ) {
        let target = target.trim();
        if target.starts_with('(') || target.contains(['[', ']', '\\', '/']) {
            self.unknown = true;
        }
        if let Some((receiver, Some(property))) = written_member(target) {
            use rift_syntax::EcmaScriptWellKnownName::{Constructor, Prototype};
            let specific = property != Constructor.as_str() && property != Prototype.as_str();
            let key = WriteTarget {
                property: specific.then_some(property),
                owner: owner(receiver),
            };
            self.member_writes.push((key, ordinal));
        }
        let Some((receiver, path)) = target.split_once('.') else {
            self.names.insert(target);
            self.name_writes.entry(target).or_default().push(start);
            return;
        };
        if let Some(first) = path.split('.').map(str::trim).next() {
            self.members
                .insert((receiver.trim(), std::borrow::Cow::Borrowed(first)));
        }
    }

    /// A write can apply to one property or all of them, and to one receiver
    /// or several. Merge the four runs by ordinal so resolution asks the same
    /// questions in the same order up to the first replacement.
    fn writes_to(&self, member: &str, owner: u64) -> impl Iterator<Item = usize> + '_ {
        let rows = &self.member_writes;
        let mut runs = [
            (None, None),
            (None, Some(owner)),
            (Some(member), None),
            (Some(member), Some(owner)),
        ]
        .map(|(property, owner)| {
            let target = WriteTarget { property, owner };
            let start = rows.partition_point(|(key, _)| *key < target);
            let rest = &rows[start..];
            let count = rest.partition_point(|(key, _)| *key == target);
            &rest[..count]
        });
        std::iter::from_fn(move || {
            let run = runs
                .iter_mut()
                .filter(|run| !run.is_empty())
                .min_by_key(|run| run[0].1)?;
            let (&(_, ordinal), rest) = run.split_first()?;
            *run = rest;
            Some(ordinal)
        })
    }
}

#[cfg(test)]
thread_local! {
    static SUBSCRIPT_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The object expression and the property one assignment target writes.
///
/// Syntax capture splits a destructuring pattern into its member and name targets, so a
/// target is a name, a member expression or a subscript. A quoted literal
/// key names its property like a dotted one. Skip keys that cannot be
/// literals before walking back through nested subscript expressions.
fn written_member(target: &str) -> Option<(&str, Option<&str>)> {
    let target = target.trim();
    if let Some(inner) = target.strip_suffix(']') {
        if !inner.trim_end().ends_with(['\'', '"', '`']) {
            return None;
        }
        let mut depth = 0_usize;
        let mut open = None;
        for (index, character) in inner.char_indices().rev() {
            #[cfg(test)]
            SUBSCRIPT_STEPS.set(SUBSCRIPT_STEPS.get() + 1);
            match character {
                ']' => depth += 1,
                '[' if depth == 0 => {
                    open = Some(index);
                    break;
                }
                '[' => depth -= 1,
                _ => {}
            }
        }
        let open = open?;
        let receiver = inner[..open].trim().trim_end_matches("?.").trim();
        if receiver.is_empty() {
            return None;
        }
        let key = inner[open + 1..].trim();
        let literal = ['\'', '"', '`'].into_iter().find_map(|quote| {
            key.strip_prefix(quote)?
                .strip_suffix(quote)
                .filter(|name| !name.contains([quote, '\\', '$']))
        });
        return Some((receiver, literal));
    }
    let (receiver, property) = target.rsplit_once('.')?;
    let receiver = receiver.trim().trim_end_matches('?').trim();
    let property = property.trim();
    let named = !property.is_empty()
        && property
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$' | '#'));
    named.then_some((receiver, Some(property)))
}

/// Whether the assignment after `target` stores the member itself, bound to its receiver.
///
/// `this.run = this.run.bind(this)` keeps the declared member: the value is that member
/// with a fixed receiver, not another function.
fn rebinds_itself(source: &str, target: &str, receiver: &str, end: u64) -> bool {
    let rebound = || {
        let rest = source.get(usize::try_from(end).ok()?..)?.trim_start();
        let rest = rest.strip_prefix('=')?.trim_start();
        let rest = rest.strip_prefix(target)?.strip_prefix(".bind(")?;
        let rest = rest.strip_prefix(receiver)?.strip_prefix(')')?;
        Some(
            rest.trim_start_matches([' ', '\t'])
                .starts_with([';', '\n', '\r', '}', ',', ')']),
        )
    };
    rebound().unwrap_or(false)
}

impl<'source> FileTables<'source> {
    /// The tables of a file without rows; `python` is the path of a Python file.
    fn empty(primary_reference_count: usize, python: Option<&'source str>) -> Self {
        Self {
            by_name: Named::new(python),
            rust_extern_aliases: Vec::new(),
            jvm_stars: Vec::new(),
            rust_runtime_aliases: BTreeMap::new(),
            javascript_class_bodies: BTreeMap::new(),
            by_scope: Named::new(python),
            declarations: OnceLock::new(),
            reused_declarations: false,
            primary_reference_count,
            rust_local_count: 0,
            rust_shorthand: false,
            rust_receivers: Vec::new(),
            rust_call_owners: rust::CallOwners::default(),
            rust_generics: BTreeMap::new(),
            rust_library_root: None,
            package_binding_count: 0,
            package_binding_admission: Vec::new(),
            ecmascript_parameters: BTreeMap::new(),
            typescript_method_parameters: BTreeMap::new(),
            javascript_callback_parameters: BTreeMap::new(),
            javascript_callback_patterns: BTreeMap::new(),
            typescript_overload_parameters: BTreeMap::new(),
            javascript_method_parameters: BTreeMap::new(),
            scoped_javascript_parameters: BTreeMap::new(),
            typescript_type_parameters: BTreeMap::new(),
            javascript_wrapped_parameters: BTreeMap::new(),
            javascript_arrow_wrapped_parameters: BTreeMap::new(),
            javascript_destructured_parameters: BTreeMap::new(),
            typescript_destructured_parameters: BTreeMap::new(),
            typescript_function_type_parameters: BTreeMap::new(),
            typescript_signature_type_parameters: BTreeMap::new(),
            typescript_declared_signature_type_parameters: BTreeMap::new(),
            typescript_inference_parameters: BTreeMap::new(),
            typescript_method_type_parameters: BTreeMap::new(),
            javascript_shorthand_parameters: BTreeMap::new(),
            python_parameters: BTreeMap::new(),
            python_lambda_parameters: BTreeMap::new(),
            python_scoped_aliases: BTreeMap::new(),
            python_loop_bindings: BTreeMap::new(),
            python_assignment_expression_bindings: BTreeMap::new(),
            has_python_property_receiver: false,
            python_comprehension_bindings: BTreeMap::new(),
            classes: EnclosingDefinitions::new([]),
            class_scopes: BTreeSet::new(),
            assignments: AssignmentTargets::default(),
            python_values: BTreeMap::new(),
            python_whole: python_edges::WholeFile::Module,
            python_deletions: BTreeMap::new(),
            python_evaluated_outside: BTreeMap::new(),
            python_targets: EnclosingDefinitions::new([]),
            python_expressions: EnclosingDefinitions::new([]),
            unread_ranges: EnclosingDefinitions::new([]),
            python_loops: EnclosingDefinitions::new([]),
            python_stars: Vec::new(),
            python_class_checks: EnclosingDefinitions::new([]),
            python_globals: Named::new(python),
            python_annotations: BTreeMap::new(),
            python_non_none: Named::new(python),
            python_receivers: BTreeMap::new(),
            python_calls: BTreeMap::new(),
            python_operations: BTreeMap::new(),
            declared_types: BTreeMap::new(),
            element_types: BTreeMap::new(),
            spread_values: BTreeMap::new(),
            function_writes: BTreeSet::new(),
            type_signatures: BTreeSet::new(),
            callbacks: javascript_callbacks::Callbacks::default(),
            members: BTreeMap::new(),
            values: OnceLock::new(),
            javascript_checks: OnceLock::new(),
            javascript_members: OnceLock::new(),
            export_writes: BTreeMap::new(),
            commonjs_class_initializations: BTreeMap::new(),
            module_value: javascript_exports::ModuleValues::default(),
            export_keys: Vec::new(),
            exports: None,
            member_writes: BTreeMap::new(),
            unknown_member_writes: BTreeSet::new(),
            conditions: Vec::new(),
            heritage: OnceLock::new(),
        }
    }
}

impl<'source> File<'source> {
    /// Index value ranges only when a lookup reads this file's values.
    fn javascript_values(&self) -> &BTreeMap<ByteRange, &'source rift_syntax::StaticValue> {
        self.values.get_or_init(|| {
            self.facts
                .values()
                .iter()
                .map(|row| (row.range, row))
                .collect()
        })
    }

    fn new(
        document: &'source StaticSource<'source>,
        facts: &'source StaticFacts,
        configuration: Option<&crate::analyzer::module::RustConfiguration<'_>>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
    ) -> Option<Self> {
        Self::with_declarations(document, facts, configuration, admitted_binding, work, None)
    }

    fn with_declarations(
        document: &'source StaticSource<'source>,
        facts: &'source StaticFacts,
        configuration: Option<&crate::analyzer::module::RustConfiguration<'_>>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<&Arc<Declarations>>,
    ) -> Option<Self> {
        let before = work.used;
        let mut file = Self::unread(document, facts);
        if file.language == Some(ShippedLanguage::Rust) {
            // The step each implementation takes in `File::implementations`, and each import
            // in `File::rust_imports`, whichever lookup comes first.
            work.used = work
                .used
                .saturating_add(facts.inherent_impls().len())
                .saturating_add(facts.rust_uses().len());
            file.chain_modules = crate::analyzer::module::rust_chain_modules(
                document.source,
                document.facts,
                configuration,
            );
        }
        work.used = work.used.saturating_add(facts.conditional_items().len());
        file.conditions = file.read_conditions(configuration);
        file.index(admitted_binding, work, previous)?;
        file.prepared = work.used.saturating_sub(before);
        Some(file)
    }

    fn read_conditions(
        &self,
        configuration: Option<&crate::analyzer::module::RustConfiguration<'_>>,
    ) -> Vec<(ByteRange, ItemCondition)> {
        let mut conditions = Vec::new();
        for item in self.facts.conditional_items() {
            conditions.push((
                item.range,
                self.text(item.attribute)
                    .zip(configuration)
                    .map(|(text, configuration)| ItemCondition {
                        selected: configuration.readings(text),
                        builds: configuration.possible_builds(text),
                    })
                    .unwrap_or_default(),
            ));
        }
        conditions
    }

    /// A file that is as `source`, captured for the previous publication, describes it.
    fn carried(
        document: &'source StaticSource<'source>,
        facts: &'source StaticFacts,
        source: &Arc<replay::Source>,
        declarations: Option<&Arc<Declarations>>,
    ) -> Self {
        Self {
            document,
            language: document.language(),
            facts,
            javascript_package: OnceLock::new(),
            rust_crate_context: None,
            rust_placement: OnceLock::new(),
            rust_admissions: OnceLock::new(),
            rust_guards: OnceLock::new(),
            chain_modules: BTreeMap::new(),
            rust_macro_scopes: OnceLock::new(),
            implementations: OnceLock::new(),
            rust_imports: OnceLock::new(),
            rust_headers: OnceLock::new(),
            prepared: source.prepared,
            carried: Some(Carried {
                source: Arc::clone(source),
                declarations: declarations.map(Arc::clone),
            }),
            tables: OnceLock::new(),
        }
    }

    /// A file with empty tables.
    fn unread(document: &'source StaticSource<'source>, facts: &'source StaticFacts) -> Self {
        let language = document.language();
        let primary_reference_count = if language == Some(ShippedLanguage::Rust) {
            facts.rust_local_reference_start(document.source)
        } else {
            facts.references().len()
        };
        let python = (language == Some(ShippedLanguage::Python)).then(|| document.path.as_str());
        Self {
            document,
            language,
            facts,
            javascript_package: OnceLock::new(),
            rust_crate_context: None,
            rust_placement: OnceLock::new(),
            rust_admissions: OnceLock::new(),
            rust_guards: OnceLock::new(),
            chain_modules: BTreeMap::new(),
            rust_macro_scopes: OnceLock::new(),
            implementations: OnceLock::new(),
            rust_imports: OnceLock::new(),
            rust_headers: OnceLock::new(),
            prepared: 0,
            carried: None,
            tables: OnceLock::from(Box::new(FileTables::empty(primary_reference_count, python))),
        }
    }

    /// The tables of a carried file. They are those the previous publication built, because
    /// the text, the facts and everything admitted of the file are the same.
    fn carried_tables(&self) -> Box<FileTables<'source>> {
        let carried = self.carried.as_ref();
        let carried = carried.expect("the tables of any other file are built with it");
        // The declarations are admitted one by one in source order, as they were before.
        let admissions = &carried.source.package_binding_admission;
        let next = std::cell::Cell::new(0_usize);
        let admitted = |_: Target<'source>| {
            let at = next.get();
            next.set(at + 1);
            admissions.get(at).copied().unwrap_or(false)
        };
        let mut file = Self::unread(self.document, self.facts);
        file.conditions = carried.source.conditions.to_vec();
        file.index(&admitted, &mut Work::new(), carried.declarations.as_ref())
            .expect("the same text and facts gave tables before");
        file.tables.into_inner().expect("file tables just built")
    }

    fn index(
        &mut self,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<&Arc<Declarations>>,
    ) -> Option<()> {
        self.index_python_deletions(work)?;
        self.index_bindings(work)?;
        self.index_symbols(admitted_binding, work, previous)?;
        self.index_written_types(work)?;
        self.index_javascript_members(work)?;
        self.callbacks = javascript_callbacks::Callbacks::index(self.facts, work);
        Some(())
    }

    /// The admitted library root the file stands for, read without the tables of a file that
    /// has none.
    fn library_root(&self) -> Option<&'source SyntaxSymbol> {
        let carried = self.carried.as_ref();
        if carried.is_some_and(|carried| !carried.source.library_root) {
            return None;
        }
        self.rust_library_root
    }

    /// Whether the declarations come from the previous publication.
    fn reuses_declarations(&self) -> bool {
        match &self.carried {
            Some(carried) => carried.declarations.is_some(),
            None => self.reused_declarations,
        }
    }

    /// The declarations of the file, unless its tables would have to be built for them.
    fn ready_declarations(&self) -> Option<&Arc<Declarations>> {
        let carried = self.carried.as_ref();
        carried
            .and_then(|carried| carried.declarations.as_ref())
            .or_else(|| self.tables.get()?.declarations.get())
    }

    fn index_python_deletions(&mut self, work: &mut Work) -> Option<()> {
        for deletion in self.facts.python_deletions() {
            work.charge();
            let name = self.text(deletion.name)?;
            self.python_deletions
                .entry((name, deletion.function))
                .or_default()
                .push(deletion);
        }
        Some(())
    }

    /// Python guards, scopes, expressions and loops, indexed for lookup by position.
    fn index_python_flow(&mut self, work: &mut Work) -> Option<()> {
        for &(name, body) in self.facts.non_none_guards() {
            work.charge();
            let written = self.text(name)?;
            self.python_non_none
                .rows
                .entry(written)
                .or_default()
                .push((name, body));
        }
        for &(scope, part) in self.facts.evaluated_outside() {
            work.charge();
            self.python_evaluated_outside
                .insert((scope, part.start), part.end);
        }
        let mut expressions = Vec::new();
        for &range in self.facts.expression_scopes() {
            work.charge();
            expressions.push((range.start, range.end, range));
        }
        self.python_expressions = EnclosingDefinitions::new(expressions);
        let mut loops = Vec::new();
        for &range in self.facts.loops() {
            work.charge();
            loops.push((range.start, range.end, range));
        }
        self.python_loops = EnclosingDefinitions::new(loops);
        let mut checks = Vec::new();
        for check in self.facts.class_checks() {
            work.charge();
            checks.push((check.holds.start, check.holds.end, check));
        }
        self.python_class_checks = EnclosingDefinitions::new(checks);
        Some(())
    }

    fn index_bindings(&mut self, work: &mut Work) -> Option<()> {
        self.index_python_flow(work)?;
        let mut runtime_aliases = Bindings::new();
        let mut has_python_global = false;
        for binding in self.facts.bindings() {
            if matches!(
                binding.kind,
                StaticBindingKind::JvmImport { star: true, .. }
            ) {
                self.jvm_stars.push(binding);
            }
            if matches!(binding.kind, StaticBindingKind::RustExternCrate { .. }) {
                self.rust_extern_aliases.push(binding);
                if let Some(name) = self.text(binding.name)
                    && external::RUST_RUNTIME_CRATES.contains(&name)
                {
                    runtime_aliases.entry(name).or_default().push(binding);
                }
                continue;
            }
            work.charge();
            if self.skip_site(binding.name) {
                continue;
            }
            let name = self.text(binding.name)?;
            if let StaticBindingKind::JavaScriptClassValue { body } = binding.kind {
                self.javascript_class_bodies.insert(binding.name, body);
            }
            if matches!(binding.kind, StaticBindingKind::PythonMemberWrite { .. }) {
                continue;
            }
            self.by_name.rows.entry(name).or_default().push(binding);
            has_python_global |= binding.kind == StaticBindingKind::PythonGlobal;
            match binding.kind {
                StaticBindingKind::PythonReceiver { .. } => {
                    self.python_receivers
                        .entry(binding.scope)
                        .or_default()
                        .push(binding);
                }
                StaticBindingKind::PythonAnnotation { .. }
                | StaticBindingKind::PythonFunction { .. }
                | StaticBindingKind::PythonAlias { .. }
                | StaticBindingKind::PythonElement { .. }
                | StaticBindingKind::PythonUnpacked { .. }
                | StaticBindingKind::PythonInstance { .. } => {
                    self.python_values.insert(binding.name.end, binding.kind);
                }
                _ => {}
            }
            if let StaticBindingKind::PythonAnnotation { annotation }
            | StaticBindingKind::PythonFunction { annotation, .. } = binding.kind
            {
                self.python_annotations
                    .insert(annotation.start, annotation.end);
            }
        }
        self.index_rust_runtime_aliases(runtime_aliases);
        self.index_python_stars();
        self.index_unread_ranges();
        if has_python_global {
            self.index_python_globals(work);
        }
        let tables: &mut FileTables<'source> = self;
        for (name, bindings) in &tables.by_name.rows {
            if bindings.len() <= SCANNED_BINDINGS_MAX {
                continue;
            }
            let mut scopes = BTreeMap::<ByteRange, Vec<&StaticBinding>>::new();
            for &binding in bindings {
                work.charge();
                scopes.entry(binding.scope).or_default().push(binding);
            }
            tables.by_scope.rows.insert(
                name,
                EnclosingDefinitions::new(
                    scopes
                        .into_iter()
                        .map(|(scope, bindings)| (scope.start, scope.end, bindings)),
                ),
            );
        }
        if self.language == Some(ShippedLanguage::Python) {
            for call in self.facts.calls() {
                work.charge();
                if call.range == call.callee_range {
                    // A bare decorator application is no call expression inside a receiver.
                    continue;
                }
                self.python_calls
                    .entry(call.range.start)
                    .or_default()
                    .push(call);
            }
            for calls in self.python_calls.values_mut() {
                calls.sort_by_key(|call| call.range.end);
            }
            self.index_python_operations(work);
        }
        Some(())
    }

    fn index_python_operations(&mut self, work: &mut Work) {
        for operation in self.facts.python_operations() {
            work.charge();
            self.python_operations
                .entry(operation.range.start)
                .or_default()
                .push(operation);
        }
        for operations in self.python_operations.values_mut() {
            operations.sort_by_key(|operation| operation.range.end);
        }
    }

    /// The bindings that a `global` statement gives to the module.
    fn index_python_globals(&mut self, work: &mut Work) {
        let tables: &mut FileTables<'source> = self;
        for (name, bindings) in &tables.by_name.rows {
            let global = bindings
                .iter()
                .filter(|binding| binding.kind == StaticBindingKind::PythonGlobal)
                .map(|binding| binding.scope)
                .collect::<BTreeSet<_>>();
            if global.is_empty() {
                continue;
            }
            for &binding in bindings {
                work.charge();
                if binding.kind != StaticBindingKind::PythonGlobal
                    && global.contains(&binding.scope)
                {
                    let rows = &mut tables.python_globals.rows;
                    rows.entry(name).or_default().push(binding);
                }
            }
        }
    }

    /// Declared and element types, function writes, spread values, type signatures and
    /// assignment targets of the file, indexed for lookup by position.
    fn index_written_types(&mut self, work: &mut Work) -> Option<()> {
        for &(name, annotation) in self.facts.declared_types() {
            work.charge();
            self.declared_types
                .entry(name)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(annotation));
        }
        for &(name, element) in self.facts.element_types() {
            work.charge();
            self.element_types
                .entry(name)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(element));
        }
        for range in self.facts.function_writes() {
            work.charge();
            self.function_writes.insert(range.start);
        }
        for &(name, spread) in self.facts.spread_values() {
            work.charge();
            self.spread_values.insert(name, spread);
        }
        for &signature in self.facts.type_signatures() {
            work.charge();
            self.type_signatures.insert(signature);
        }
        if self.language == Some(ShippedLanguage::Python) {
            let mut targets = Vec::new();
            for &range in self.facts.assignments() {
                work.charge();
                targets.push((range.start, range.end, range));
            }
            self.python_targets = EnclosingDefinitions::new(targets);
            return Some(());
        }
        let mut assignments = AssignmentTargets::default();
        for (ordinal, range) in self.facts.assignments().iter().enumerate() {
            work.charge();
            let target = self.text(*range)?;
            assignments.add(target, range.start, ordinal, |receiver| {
                self.javascript_write_owner(receiver)
            });
        }
        assignments.member_writes.sort_unstable();
        self.assignments = assignments;
        Some(())
    }

    fn index_python_package_binding(
        &mut self,
        symbol: &'source SyntaxSymbol,
        name: ByteRange,
        admitted: bool,
    ) -> bool {
        if symbol.is_python_lambda_parameter() {
            self.python_lambda_parameters
                .insert(name, admitted.then_some(symbol));
        } else if self.language == Some(ShippedLanguage::Python) && symbol.is_python_parameter() {
            self.has_python_property_receiver |= admitted && symbol.is_python_property_receiver();
            self.python_parameters
                .insert(name, admitted.then_some(symbol));
        } else if symbol.is_python_loop_binding() {
            self.python_loop_bindings
                .insert(name, admitted.then_some(symbol));
        } else if symbol.is_python_assignment_expression_binding() {
            self.python_assignment_expression_bindings
                .insert(name, admitted.then_some(symbol));
        } else if crate::analyzer::module::python::is_scoped_alias(symbol) {
            self.python_scoped_aliases
                .insert(name, admitted.then_some(symbol));
        } else if symbol.is_python_comprehension_binding() {
            self.python_comprehension_bindings
                .extend(admitted.then_some((name, symbol)));
        } else {
            return false;
        }
        true
    }

    fn index_package_binding(
        &mut self,
        symbol: &'source SyntaxSymbol,
        site: Option<&'source rift_syntax::StaticParameter>,
        methods: &BTreeSet<&str>,
        admitted: bool,
    ) {
        self.package_binding_count += 1;
        if symbol.is_rust_library_root() {
            self.rust_library_root = admitted.then_some(symbol);
        } else if symbol.is_rust_receiver_binding() {
            self.rust_receivers.extend(admitted.then_some(symbol));
        } else if symbol.is_rust_generic_parameter() {
            if let Some(name) = symbol.name_range.filter(|_| admitted) {
                self.rust_generics.insert(name, symbol);
            }
        } else if symbol.is_rust_shorthand_binding() {
            self.rust_shorthand |= admitted;
        } else if symbol.is_rust_local_binding() {
            self.rust_local_count +=
                usize::from(admitted && !symbol.is_rust_explicit_local_binding());
        } else if let Some(name) = symbol.name_range {
            if self.index_python_package_binding(symbol, name, admitted) {
                return;
            }
            if admitted && symbol.is_typescript_type_parameter() {
                self.typescript_type_parameters.insert(name, symbol);
            } else if admitted && symbol.is_javascript_wrapped_parameter() {
                self.javascript_wrapped_parameters.insert(name, symbol);
            } else if admitted && symbol.is_javascript_arrow_wrapped_parameter() {
                self.javascript_arrow_wrapped_parameters
                    .insert(name, symbol);
            } else if admitted && symbol.is_javascript_destructured_parameter() {
                self.javascript_destructured_parameters.insert(name, symbol);
            } else if admitted && symbol.is_typescript_method_type_parameter() {
                self.typescript_method_type_parameters.insert(name, symbol);
            } else if admitted && symbol.is_typescript_function_type_parameter() {
                self.typescript_function_type_parameters
                    .insert(name, symbol);
            } else if admitted && symbol.is_typescript_signature_type_parameter() {
                self.typescript_signature_type_parameters
                    .insert(name, symbol);
            } else if admitted && symbol.is_typescript_declared_signature_type_parameter() {
                self.typescript_declared_signature_type_parameters
                    .insert(name, symbol);
            } else if admitted && symbol.is_typescript_inference_parameter() {
                self.typescript_inference_parameters.insert(name, symbol);
            } else if admitted && symbol.is_typescript_destructured_parameter() {
                self.typescript_destructured_parameters.insert(name, symbol);
            } else if admitted && let Some(site) = site {
                if symbol.is_typescript_signature_parameter()
                    || symbol.is_typescript_callable_type_parameter()
                    || symbol.is_typescript_index_signature_parameter()
                {
                    return;
                }
                let parameter = EcmaScriptParameter { symbol, site };
                if symbol.is_ecmascript_callback_parameter() {
                    self.javascript_callback_parameters.insert(name, parameter);
                    return;
                }
                if symbol.is_javascript_callback_pattern_parameter() {
                    self.javascript_callback_patterns.insert(name, parameter);
                    return;
                }
                if symbol.is_ecmascript_overload_parameter() {
                    self.typescript_overload_parameters.insert(name, parameter);
                    return;
                }
                if symbol.is_javascript_method_parameter() {
                    self.javascript_method_parameters.insert(name, parameter);
                    return;
                }
                if symbol.is_javascript_scoped_function_parameter() {
                    self.scoped_javascript_parameters.insert(name, parameter);
                    return;
                }
                if symbol.is_javascript_shorthand_parameter() {
                    self.javascript_shorthand_parameters.insert(name, parameter);
                    return;
                }
                let parameters = if symbol
                    .container
                    .as_deref()
                    .is_some_and(|owner| methods.contains(owner))
                {
                    &mut self.typescript_method_parameters
                } else {
                    &mut self.ecmascript_parameters
                };
                parameters
                    .entry(symbol.name.as_str())
                    .or_default()
                    .insert(name, parameter);
            }
        }
    }

    fn index_symbols(
        &mut self,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<&Arc<Declarations>>,
    ) -> Option<()> {
        let parameters = javascript_parameters::parameter_sites(self.document.facts, self.facts);
        let methods = self.document.facts.typescript_method_names();
        let symbols = self.document.facts.symbols();
        let tables = if let Some(previous) = previous {
            for &ordinal in &previous.package_bindings {
                let symbol = &symbols[ordinal];
                let site = symbol
                    .name_range
                    .and_then(|range| parameters.get(&range).copied());
                self.admit_package_symbol(symbol, site, &methods, admitted_binding);
            }
            work.used = work.used.saturating_add(previous.used);
            self.reused_declarations = true;
            Arc::clone(previous)
        } else {
            Arc::new(self.collect_declarations(&parameters, &methods, admitted_binding, work))
        };
        self.declarations.set(tables).ok()
    }

    fn admit_package_symbol(
        &mut self,
        symbol: &'source SyntaxSymbol,
        site: Option<&'source StaticParameter>,
        methods: &BTreeSet<&str>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
    ) {
        let admitted = admitted_binding(Target {
            file: self.document,
            symbol,
        });
        self.package_binding_admission.push(admitted);
        self.index_package_binding(symbol, site, methods, admitted);
    }

    fn collect_declarations(
        &mut self,
        parameters: &BTreeMap<ByteRange, &'source StaticParameter>,
        methods: &BTreeSet<&str>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
    ) -> Declarations {
        let before = work.used;
        let mut callables = Vec::new();
        let mut names = BTreeMap::<&str, Vec<usize>>::new();
        let mut ranges = BTreeMap::new();
        let mut package_bindings = Vec::new();
        let mut classes = Vec::new();
        let python = self.language == Some(ShippedLanguage::Python);
        if python
            && self
                .facts
                .expression_scopes()
                .iter()
                .any(|scope| self.python_whole_range() == Some(*scope))
        {
            self.python_whole = python_edges::WholeFile::Expression;
        }
        let symbols = self.document.facts.symbols();
        for (ordinal, symbol) in symbols.iter().enumerate() {
            if symbol.is_package_binding() {
                let site = symbol
                    .name_range
                    .and_then(|range| parameters.get(&range).copied());
                self.admit_package_symbol(symbol, site, methods, admitted_binding);
                package_bindings.push(ordinal);
                continue;
            }
            if self.skip_site(symbol.item_range) {
                continue;
            }
            work.charge();
            let candidates = names.entry(symbol.qualified_name.as_str()).or_default();
            match (self.language, symbol.kind) {
                (Some(ShippedLanguage::Rust), RustSymbolKind::IMPL) if !candidates.is_empty() => {}
                (Some(ShippedLanguage::Rust), _)
                    if candidates.first().is_some_and(|&candidate| {
                        RustSymbolKind::Impl.matches(symbols[candidate].kind)
                    }) =>
                {
                    candidates.clear();
                    candidates.push(ordinal);
                }
                _ => candidates.push(ordinal),
            }
            if symbol.name == EcmaScriptKeyword::Default.as_str()
                && symbol.name_range != Some(symbol.item_range)
            {
                ranges
                    .entry(symbol.item_range)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(ordinal));
            }
            if python
                && symbol.container.is_none()
                && self.python_whole_range() == Some(symbol.item_range)
                && let Some(name) = symbol.name_range
                && (symbol.kinds.contains(&SymbolKind::Constructible)
                    || symbol.kinds.contains(&SymbolKind::Callable))
            {
                self.python_whole = python_edges::WholeFile::Definition(name);
            }
            if python && symbol.kinds.contains(&SymbolKind::Constructible) {
                self.class_scopes.insert(symbol.item_range);
                classes.push((symbol.range.start, symbol.range.end, symbol));
            } else if replay::jvm::is_jvm(self.language)
                && symbol.kinds.contains(&SymbolKind::MemberContainer)
            {
                classes.push((symbol.range.start, symbol.range.end, symbol));
            }
            if symbol.kinds.contains(&SymbolKind::Callable) {
                callables.push((symbol.range.start, symbol.range.end, ordinal));
            }
            if let Some(range) = symbol.name_range {
                ranges
                    .entry(range)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(ordinal));
            }
        }
        self.classes = EnclosingDefinitions::new(classes);
        Declarations {
            names: names.into_values().flatten().collect(),
            ranges: ranges.into_iter().collect(),
            callables: EnclosingDefinitions::new(callables),
            documentation: Declarations::documentation(self.document, self.facts),
            package_bindings: package_bindings.into_boxed_slice(),
            used: work.used.saturating_sub(before),
            bytes: OnceLock::new(),
        }
    }

    fn scoped_parameter_pass(
        &self,
        earlier: Option<ScopedParameterReads>,
    ) -> Option<ScopedParameterReads> {
        [
            (
                ScopedParameterReads::Callback,
                !self.javascript_callback_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::Overload,
                !self.typescript_overload_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptMethod,
                !self.javascript_method_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptScopedFunction,
                !self.scoped_javascript_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptType,
                !self.typescript_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptShorthand,
                !self.javascript_shorthand_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptWrapped,
                !self.javascript_wrapped_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptDestructured,
                !self.javascript_destructured_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptMethodType,
                !self.typescript_method_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptFunctionType,
                !self.typescript_function_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptDestructured,
                !self.typescript_destructured_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptCallbackPattern,
                !self.javascript_callback_patterns.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptSignatureType,
                !self.typescript_signature_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptDeclaredSignatureType,
                !self
                    .typescript_declared_signature_type_parameters
                    .is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptInference,
                !self.typescript_inference_parameters.is_empty(),
            ),
        ]
        .into_iter()
        .skip(earlier.map_or(0, |class| class as usize + 1))
        .find_map(|(class, present)| present.then_some(class))
    }

    /// The first class with sites in a file that is no module of a package. Every later class
    /// follows by [`Self::scoped_parameter_pass`].
    fn scoped_parameter_pass_without_file_module(&self) -> Option<ScopedParameterReads> {
        [
            (
                ScopedParameterReads::TypeScriptType,
                !self.typescript_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptWrapped,
                !self.javascript_wrapped_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::JavaScriptDestructured,
                !self.javascript_destructured_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptMethodType,
                !self.typescript_method_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptFunctionType,
                !self.typescript_function_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptDestructured,
                !self.typescript_destructured_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptSignatureType,
                !self.typescript_signature_type_parameters.is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptDeclaredSignatureType,
                !self
                    .typescript_declared_signature_type_parameters
                    .is_empty(),
            ),
            (
                ScopedParameterReads::TypeScriptInference,
                !self.typescript_inference_parameters.is_empty(),
            ),
        ]
        .into_iter()
        .find_map(|(class, present)| present.then_some(class))
    }

    fn has_python_local_reads(&self) -> bool {
        self.facts.python_local_reads().iter().any(|(_, name)| {
            if self.python_loop_bindings.contains_key(name)
                || self.python_lambda_parameters.contains_key(name)
                || self.python_scoped_aliases.contains_key(name)
                || self
                    .python_assignment_expression_bindings
                    .contains_key(name)
            {
                return false;
            }
            match self.python_parameters.get(name) {
                Some(Some(symbol)) => {
                    !symbol.is_python_overload_parameter() && !symbol.is_python_property_receiver()
                }
                Some(None) => false,
                None => true,
            }
        })
    }

    fn callable_at(&self, start: u64, end: u64) -> Option<&'source SyntaxSymbol> {
        let ordinal = *self.declarations().callables.resolve(start, end)?;
        self.document.facts.symbols().get(ordinal)
    }

    fn callables_containing(
        &self,
        start: u64,
        end: u64,
    ) -> Option<impl Iterator<Item = &'source SyntaxSymbol> + '_> {
        let symbols = self.document.facts.symbols();
        Some(
            self.declarations()
                .callables
                .containing(start, end)?
                .map(move |&ordinal| &symbols[ordinal]),
        )
    }

    // A call in an unplaced method must not fall through to its module.
    fn unidentified_rust_caller(&self, role: ReferenceRole, range: ByteRange) -> bool {
        role == ReferenceRole::Call
            && self.language == Some(ShippedLanguage::Rust)
            && self.enclosing_callable(range).is_some_and(|caller| {
                caller
                    .file
                    .placement
                    .logical_identity_for_symbol(caller.symbol)
                    .is_none()
            })
    }

    fn enclosing_callable(&self, range: ByteRange) -> Option<Target<'source>> {
        Some(Target {
            file: self.document,
            symbol: self.callable_at(range.start, range.end)?,
        })
    }

    /// The range a Python module's bindings have as their scope.
    fn python_whole_range(&self) -> Option<ByteRange> {
        Some(ByteRange {
            start: 0,
            end: u64::try_from(self.document.source.len()).ok()?,
        })
    }

    /// Whether a Python binding belongs to the module. One definition or expression may cover
    /// the whole file too, and then the range alone does not tell.
    fn python_module_binding(&self, binding: &StaticBinding) -> bool {
        self.python_whole_range() == Some(binding.scope)
            && match self.python_whole {
                python_edges::WholeFile::Module => true,
                python_edges::WholeFile::Definition(name) => binding.name == name,
                python_edges::WholeFile::Expression => false,
            }
    }

    /// The callable, class or module a Python call runs in.
    fn python_caller(&self, range: ByteRange) -> Option<Target<'source>> {
        self.enclosing_callable(range).or_else(|| {
            self.classes
                .resolve(range.start, range.end)
                .map(|symbol| Target {
                    file: self.document,
                    symbol,
                })
                .or_else(|| self.qualified_target("."))
        })
    }

    fn parent_callable(&self, symbol: &SyntaxSymbol) -> Option<Target<'source>> {
        self.enclosing_callable(ByteRange {
            start: symbol.range.start.checked_sub(1)?,
            end: symbol.range.end,
        })
        .filter(|parent| Some(parent.symbol.qualified_name.as_str()) == symbol.container.as_deref())
    }

    fn text(&self, range: ByteRange) -> Option<&'source str> {
        source_text(self.document.source, range)
    }

    fn declarations(&self) -> &Arc<Declarations> {
        let carried = self.carried.as_ref();
        carried
            .and_then(|carried| carried.declarations.as_ref())
            .or_else(|| self.declarations.get())
            .expect("file declaration tables prepared")
    }

    fn declaration_at(&self, range: ByteRange) -> bool {
        self.declarations().contains(range)
    }

    /// The declarations with a qualified name. A Python file lists that the step asked for it.
    fn named<'file>(
        &'file self,
        name: &str,
    ) -> impl ExactSizeIterator<Item = &'source SyntaxSymbol> + Clone + use<'file, 'source> {
        if self.language == Some(ShippedLanguage::Python) {
            replay::record_name(self.document.path.as_str(), name);
        }
        let symbols = self.document.facts.symbols();
        self.declarations()
            .names(name, symbols)
            .iter()
            .map(move |&ordinal| &symbols[ordinal])
    }

    fn symbols_in_range(
        &self,
        bounds: std::ops::Range<ByteRange>,
    ) -> impl Iterator<Item = &'source SyntaxSymbol> + '_ {
        let symbols = self.document.facts.symbols();
        self.declarations()
            .in_range(bounds)
            .iter()
            .filter_map(move |&(_, ordinal)| Some(&symbols[ordinal?]))
    }

    fn target_at(&self, range: ByteRange) -> Option<Target<'source>> {
        let ordinal = self.declarations().at(range)?;
        Some(Target {
            file: self.document,
            symbol: &self.document.facts.symbols()[ordinal],
        })
    }

    fn qualified_target(&self, name: &str) -> Option<Target<'source>> {
        let mut candidates = self.named(name);
        let language = self.language;
        let symbol = if language == Some(ShippedLanguage::Rust) {
            let mut declarations = candidates
                .clone()
                .filter(|symbol| !RustSymbolKind::Impl.matches(symbol.kind));
            let selected = declarations.next().or_else(|| candidates.next())?;
            if declarations.next().is_some() {
                let mut owners = candidates.filter(|symbol| {
                    RustSymbolKind::Module.matches(symbol.kind)
                        || (!RustSymbolKind::Impl.matches(symbol.kind)
                            && symbol.kinds.contains(&SymbolKind::Type))
                });
                let owner = owners.next()?;
                if owners.next().is_some() {
                    return None;
                }
                owner
            } else {
                selected
            }
        } else if language != Some(ShippedLanguage::Python) && candidates.len() != 1 {
            member_contribution(candidates)?
        } else {
            candidates.next()?
        };
        Some(Target {
            file: self.document,
            symbol,
        })
    }

    /// Whether `position` lies in a Python parameter, variable or return annotation.
    fn in_python_annotation(&self, position: u64) -> bool {
        self.python_annotations
            .range(..=position)
            .next_back()
            .is_some_and(|(_, end)| position < *end)
    }

    fn blocked(&self, position: u64) -> bool {
        self.blocked_at(position, None)
    }

    /// Only the textual macro lookup can read the name of its own invocation.
    fn blocked_at(&self, position: u64, invocation: Option<ByteRange>) -> bool {
        if self.unread_ranges.is_empty() {
            return self.unsupported().any(|scope| scope.contains(position));
        }
        self.unread_around(position, position.saturating_add(1))
            .any(|scope| {
                !self.python_inner_scope(scope, position)
                    && !self.rust_macro_site(scope, position, invocation)
            })
    }

    /// Indexes the unread ranges, so a lookup in a file with many of them does not read each.
    fn index_unread_ranges(&mut self) {
        let indexed = match self.language {
            Some(ShippedLanguage::Python) => self.document.facts.has_errors(),
            Some(ShippedLanguage::Rust) => true,
            _ => false,
        };
        if indexed {
            let unread = self
                .unsupported()
                .map(|range| (range.start, range.end, *range))
                .collect::<Vec<_>>();
            self.unread_ranges = EnclosingDefinitions::new(unread);
        }
    }

    /// The unread ranges around `start..end` in a file that has an index of them; none for
    /// any other file.
    fn unread_around(&self, start: u64, end: u64) -> impl Iterator<Item = ByteRange> {
        let nested = self.unread_ranges.containing(start, end);
        let every = nested.is_none().then(|| {
            self.unsupported()
                .copied()
                .filter(move |range| range.start <= start && end <= range.end)
        });
        let nested = nested.into_iter().flatten().copied();
        nested.chain(every.into_iter().flatten())
    }

    /// The bindings of `name` whose scope encloses `range`, each scope's in declaration
    /// order, and with few bindings of the name every other one too.
    fn bindings_around(
        &self,
        name: &str,
        range: ByteRange,
    ) -> impl Iterator<Item = &'source StaticBinding> + Clone + use<'source> {
        let scopes = self
            .by_scope
            .get(name)
            .and_then(|scopes| scopes.containing(range.start, range.end));
        match scopes {
            Some(scopes) => scopes.flatten().copied().collect::<Vec<_>>(),
            None => self.by_name.get(name).cloned().unwrap_or_default(),
        }
        .into_iter()
    }

    /// Reads the bindings of `name` in the smallest scope that holds `position` and a
    /// binding `admits`, in declaration order. `read` receives each with whether it is the
    /// first of its scope; a scope read before a smaller one is found starts over there.
    ///
    /// A name with few bindings is read in declaration order. A name with many is read
    /// through its scopes, the smallest first, so a file that binds one short name in
    /// thousands of functions pays the scopes around the position for each lookup.
    /// Returns false when the file binds no such name.
    fn innermost_bindings(
        &self,
        name: &str,
        position: u64,
        work: &mut Work,
        admits: impl Fn(&'source StaticBinding) -> bool,
        mut read: impl FnMut(&'source StaticBinding, bool),
    ) -> bool {
        let Some(bindings) = self.by_name.get(name) else {
            return false;
        };
        let scopes = self
            .by_scope
            .get(name)
            .and_then(|scopes| scopes.containing(position, position.checked_add(1)?));
        if let Some(scopes) = scopes {
            for scope in scopes {
                let mut first = true;
                for &binding in scope {
                    work.charge();
                    if admits(binding) {
                        read(binding, first);
                        first = false;
                    }
                }
                if !first {
                    break;
                }
            }
            return true;
        }
        let mut innermost: Option<ByteRange> = None;
        for &binding in bindings {
            work.charge();
            if !binding.scope.contains(position) || !admits(binding) {
                continue;
            }
            match innermost {
                Some(scope) if scope == binding.scope => read(binding, false),
                Some(scope) if !scope.encloses(binding.scope) => {}
                _ => {
                    innermost = Some(binding.scope);
                    read(binding, true);
                }
            }
        }
        true
    }

    fn binding(
        &self,
        name: &str,
        position: u64,
        accepts: impl Fn(StaticBindingKind) -> bool,
        work: &mut Work,
    ) -> Binding<'source> {
        self.binding_where(name, position, |binding| accepts(binding.kind), work)
    }

    fn binding_where(
        &self,
        name: &str,
        position: u64,
        accepts: impl Fn(&StaticBinding) -> bool,
        work: &mut Work,
    ) -> Binding<'source> {
        let rust = self.language == Some(ShippedLanguage::Rust);
        let mut best: Option<&StaticBinding> = None;
        let mut ambiguous = false;
        let found = self.innermost_bindings(
            name,
            position,
            work,
            |binding| {
                accepts(binding)
                    && !(rust
                        && (binding.available_from > position
                            || !self.visible_from(binding.name, position)))
            },
            |binding, first| match best {
                Some(current)
                    if !first && rust && binding.available_from > current.available_from =>
                {
                    best = Some(binding);
                    ambiguous = false;
                }
                Some(current)
                    if !first && rust && binding.available_from < current.available_from => {}
                Some(_) if !first => ambiguous = true,
                _ => {
                    best = Some(binding);
                    ambiguous = false;
                }
            },
        );
        if !found {
            return Binding::Missing;
        }
        match best {
            None => Binding::Missing,
            Some(binding) if !ambiguous && binding.available_from <= position => {
                Binding::Found(binding)
            }
            Some(_) => Binding::Blocked,
        }
    }
}

/// The record a captured declaration's exact source binding admits.
fn syntax_record_position(
    graph: &NormalizedGraph,
    provider: &ProviderId,
    publication: rift_core::ProviderRevision,
    target: Target<'_>,
) -> Option<usize> {
    let (_, found) = syntax_lookup(graph, provider, publication, target)?;
    let (position, binding) = found?;
    binding_matches(binding, target).then_some(position)
}

type SyntaxLookup<'a, V> = (
    std::borrow::Cow<'a, ContributionReference>,
    Option<(V, &'a DeclarationBinding)>,
);

fn syntax_lookup<'a>(
    graph: &'a NormalizedGraph,
    provider: &ProviderId,
    publication: rift_core::ProviderRevision,
    target: Target<'a>,
) -> Option<SyntaxLookup<'a, usize>> {
    if let Some((reference, position, binding)) = target
        .file
        .captured
        .and_then(|captured| captured.lookup(graph, provider, publication, target))
    {
        return Some((
            std::borrow::Cow::Borrowed(reference),
            Some((position, binding)),
        ));
    }
    let reference = syntax_reference(provider, target)?;
    let found = graph.bound_record_position(&reference, publication);
    Some((std::borrow::Cow::Owned(reference), found))
}

fn syntax_reference(provider: &ProviderId, target: Target<'_>) -> Option<ContributionReference> {
    let address = target.symbol.provider_address(
        &target.file.facts.language().identity_segment(),
        target.file.placement.identity_path(),
    );
    Some(ContributionReference::new(
        provider.clone(),
        ProviderSymbolId::for_symbol(&address).ok()?,
    ))
}

fn binding_matches(binding: &DeclarationBinding, target: Target<'_>) -> bool {
    binding.unit() == target.file.placement.unit()
        && binding.range().start() == target.symbol.item_range.start
        && binding.range().end() == target.symbol.item_range.end
}

enum Binding<'source> {
    Found(&'source StaticBinding),
    Missing,
    Blocked,
}

struct Index<'source> {
    jvm: replay::jvm::Names,
    graph: &'source NormalizedGraph,
    provider: ProviderId,
    files: replay::Files<'source>,
    /// The root of the selected library, found on first use.
    rust_library_root: OnceLock<rust::RustLibraryRoot<'source>>,
    /// Built in preparation, or on first use when an earlier publication carries the
    /// Rust results.
    rust_namespaces: OnceLock<rust::Namespaces<'source>>,
    /// The input a namespace build on first use reads.
    rust_input: ModulePlacementInput<'source>,
    /// The files whose rows the caller reads from the earlier publication, set before
    /// the first file is resolved. Unset, every file is resolved.
    left_to_base: OnceLock<LeftToBase<'source>>,
    /// The earlier tables a namespace build on first use reuses.
    rust_prior: replay::RustTables,
    /// The work charged while preparing Rust namespaces.
    rust_namespace_used: Option<usize>,
    /// Whether an earlier publication over the same Rust selection, configuration and
    /// graph units carries the Rust results.
    rust_carried: bool,
    /// The other placements of the sources several crates compile, for a namespace build on
    /// first use.
    rust_shared: &'source [StaticSource<'source>],
    /// The uses such sources state in their other crates, as the earlier publication holds
    /// them. Unset, their pass runs.
    rust_shared_uses: Option<replay::SharedUses>,
    /// Set when a namespace build on first use did not fit its recorded work. The pass
    /// that read those namespaces is then resolved again without its carry.
    javascript: javascript::PackageModes<'source>,
    /// The files the package modes and owners were read from, when each has an identity.
    manifest_files: Option<Arc<manifest_files::ManifestFiles>>,
    owners: external::Owners<'source>,
    /// The Python tables. Their lookups are recorded.
    python: Arc<replay::python::PythonTables>,
    /// The class orders this publication derived from them.
    python_orders: python_edges::ClassOrders,
    syntax_publication: rift_core::ProviderRevision,
    unavailable_sources: usize,
    /// Work every file pass performed, joined or not.
    #[cfg(test)]
    performed: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct LeftToBase<'source> {
    paths: BTreeSet<&'source str>,
    /// Leave shared Rust sources to the base as well.
    all_rust: bool,
    /// When the Rust inputs match the preceding overlay instead, that overlay
    /// supplies the files for which it answered, and the base supplies the rest.
    earlier_rust: Option<&'source crate::WorkspaceSemantics>,
    /// The overlay that supplied the ECMAScript passes left out of this build.
    earlier_javascript: Option<&'source crate::WorkspaceSemantics>,
    /// Settled passes whose positions come from the base, even after an overlay.
    javascript_from_base: BTreeSet<&'source str>,
}

/// The Rust namespaces of one preparation, built now or deferred to first use.
struct RustPreparation<'source> {
    namespaces: OnceLock<rust::Namespaces<'source>>,
    prior: replay::RustTables,
    used: Option<usize>,
    carried: bool,
    shared_uses: Option<replay::SharedUses>,
}

impl<'source> RustPreparation<'source> {
    /// An earlier publication over the same Rust selection carries every Rust result
    /// whose observations still hold. The namespaces are then built only on first use,
    /// and this pass charges the work the earlier build used.
    fn new(
        graph: &NormalizedGraph,
        (files, shared): (
            &Arc<BTreeMap<&'source str, File<'source>>>,
            &'source [StaticSource<'source>],
        ),
        namespace: &ModulePlacementInput<'_>,
        admitted_binding: &(impl Fn(Target<'source>) -> bool + Sync),
        work: &mut Work,
        previous: Option<&StaticReplay>,
    ) -> Option<Self> {
        let carried = previous
            .and_then(|previous| previous.rust_carry_for(graph, files, (namespace, shared)));
        if let Some(replay::RustCarry { used, shared_uses }) = carried {
            work.used = work.used.saturating_add(used);
            return Some(Self {
                namespaces: OnceLock::new(),
                prior: previous
                    .map(StaticReplay::carried_rust_tables)
                    .unwrap_or_default(),
                used: Some(used),
                carried: true,
                shared_uses,
            });
        }
        let before = work.used;
        let built = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_namespaces",
            {
                let previous = rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_changes",
                    {
                        previous
                            .and_then(|previous| {
                                previous.rust_tables_for(graph, files, (namespace, shared))
                            })
                            .unwrap_or_default()
                    }
                );
                rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_file_tables",
                    { Self::read_headers(files, previous.keeps_files()) }
                );
                rust::Namespaces::new(files, shared, namespace, admitted_binding, work, previous)
            }
        )?;
        Some(Self {
            namespaces: OnceLock::from(built),
            prior: replay::RustTables::default(),
            used: Some(work.used - before),
            carried: false,
            shared_uses: None,
        })
    }

    /// Reads the headers of the Rust files, and builds the tables of the unchanged files the
    /// namespaces read. They read one file after the other, so what is left to them would all
    /// be done on one worker.
    ///
    /// When the files keep what the earlier publication read of them (`keeps_files`), these are
    /// the files with a header that names a type; else all with members.
    fn read_headers(files: &BTreeMap<&'source str, File<'source>>, keeps_files: bool) {
        let rust = files
            .values()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
            .collect::<Vec<_>>();
        let built = each_position(rust.len(), |at| {
            let file = rust[at];
            if file.tables.get().is_some() {
                file.headers();
                return 0;
            }
            let names_types = file.headers().is_some_and(|headers| headers.names_types());
            if names_types || !keeps_files && file.has_members() {
                let _ = file.tables.get_or_init(|| file.carried_tables());
            }
            usize::from(file.tables.get().is_some())
        });
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.static_rust_file_tables",
            files = built.into_iter().sum::<usize>(),
            "Built the tables of unchanged Rust files"
        );
    }
}

impl<'source> Index<'source> {
    #[cfg(test)]
    fn new(
        graph: &'source NormalizedGraph,
        documents: (
            &'source [StaticSource<'source>],
            &'source [StaticSource<'source>],
        ),
        namespace: &ModulePlacementInput<'source>,
        work: &mut Work,
    ) -> Option<Self> {
        let (index, _) = Self::new_prepared(graph, documents, namespace, work, None)?;
        Some(index)
    }

    /// Builds the index, and states what the replay of `previous` takes over with it.
    fn new_prepared(
        graph: &'source NormalizedGraph,
        documents: (
            &'source [StaticSource<'source>],
            &'source [StaticSource<'source>],
        ),
        namespace: &ModulePlacementInput<'source>,
        work: &mut Work,
        previous: Option<&StaticReplay>,
    ) -> Option<(Self, replay::Succession)> {
        let provider = ProviderId::new(SYNTAX_PROVIDER_ID).ok();
        let syntax_publication = provider
            .as_ref()
            .and_then(|provider| graph.publications().provider(provider))
            .map(rift_provider::ProviderPublication::revision);
        let admitted_binding = |target| {
            Self::admitted_binding(graph, provider.as_ref().zip(syntax_publication), target)
        };
        let configurations = crate::analyzer::module::RustConfigurations::new(namespace);
        let carrier = previous.and_then(|previous| previous.carrier(graph, namespace));
        let preparation::PreparedFiles {
            files,
            unavailable_sources,
            ..
        } = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_files",
            {
                preparation::PreparedFiles::new(
                    documents.0,
                    &configurations,
                    &admitted_binding,
                    work,
                    (previous, carrier.as_ref()),
                )
            }
        )?;
        let files = Arc::new(files);
        let rust = RustPreparation::new(
            graph,
            (&files, documents.1),
            namespace,
            &admitted_binding,
            work,
            previous,
        )?;
        let held = previous.and_then(StaticReplay::manifest_files);
        let manifest_files = manifest_files::ManifestFiles::captured(namespace, held);
        let javascript = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_javascript_namespaces",
            {
                javascript::PackageModes::new(
                    namespace,
                    &files,
                    work,
                    previous,
                    manifest_files.as_ref(),
                )
            }
        );
        let held = previous.zip(manifest_files.as_ref());
        let held = held.and_then(|(previous, files)| previous.package_owners(files));
        let owners = external::Owners::new(namespace, work, held)?;
        let mut index = Self {
            graph,
            jvm: replay::jvm::Names::default(),
            provider: provider?,
            files: replay::Files(files),
            rust_library_root: OnceLock::new(),
            rust_namespaces: rust.namespaces,
            rust_input: *namespace,
            left_to_base: OnceLock::new(),
            rust_prior: rust.prior,
            rust_namespace_used: rust.used,
            rust_carried: rust.carried,
            rust_shared: documents.1,
            rust_shared_uses: rust.shared_uses,
            javascript,
            owners,
            manifest_files,
            python: Arc::default(),
            python_orders: python_edges::ClassOrders::default(),
            syntax_publication: syntax_publication?,
            unavailable_sources,
            #[cfg(test)]
            performed: std::sync::atomic::AtomicUsize::new(0),
        };
        let succession = index.prepare_replay(previous, work)?;
        Some((index, succession))
    }

    fn prepare_replay(
        &mut self,
        previous: Option<&StaticReplay>,
        work: &mut Work,
    ) -> Option<replay::Succession> {
        let mut succession = previous
            .map(|previous| previous.succession(self, self.rust_shared))
            .unwrap_or_default();
        self.jvm = replay::jvm::Names::prepare(self, previous);
        let namespace = self.rust_input;
        replay::python::prepare(self, previous, &mut succession, work, &|| {
            namespace.cancelled()
        });
        (!namespace.cancelled()).then_some(succession)
    }

    fn admitted_binding(
        graph: &NormalizedGraph,
        syntax: Option<(&ProviderId, rift_core::ProviderRevision)>,
        target: Target<'_>,
    ) -> bool {
        syntax
            .and_then(|(provider, publication)| {
                syntax_record_position(graph, provider, publication, target)
            })
            .and_then(|position| graph.record_state(position))
            .is_some_and(|(state, _)| state == rift_core::SymbolResolution::Established)
    }

    /// The finished table of this name that the recorded Rust questions were put to.
    fn rust_table(&self, name: TableName) -> Option<&dyn Answering> {
        if name == TableName::CargoPackages {
            return Some(self.owners.cargo_packages());
        }
        if name == TableName::LibraryRoot {
            return Some(self.rust_library_root());
        }
        self.rust_namespaces.get()?.table(name)
    }

    /// The Rust namespaces of this selection. A carried preparation builds them here on
    /// first use, recording the same preparation work as the earlier build.
    fn rust(&self) -> &rust::Namespaces<'source> {
        self.rust_namespaces.get_or_init(|| {
            let admitted = |target| {
                Self::admitted_binding(
                    self.graph,
                    Some((&self.provider, self.syntax_publication)),
                    target,
                )
            };
            let mut work = Work::new();
            let built = rift_tracing::traced!(
                component = "analysis",
                operation = "analysis.static_rust_namespaces",
                {
                    replay::unobserved(|| {
                        rust::Namespaces::new(
                            &self.files.0,
                            self.rust_shared,
                            &self.rust_input,
                            &admitted,
                            &mut work,
                            self.rust_prior.prepared(),
                        )
                    })
                }
            );
            built.unwrap_or_default()
        })
    }

    /// The site of an import whose declaration a dependency or the standard library owns.
    fn external_import_occurrence(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ExternalOccurrence> {
        let target = self.external_import(file, binding, work)?;
        let range = match binding.kind {
            StaticBindingKind::PythonImport {
                module,
                export: None,
            } if file.text(binding.name) == Some("*") => module,
            _ => range,
        };
        self.external_occurrence(file, range, range, ReferenceRole::Import, target, work)
    }

    /// Resolves every file and joins the results in path order.
    ///
    /// One file's pass reads the index and that file alone. The worker pool runs all
    /// selected passes with the `parallel` feature; results join in source order.
    fn resolve_files(&self, work: &mut Work, resolution: &mut StaticResolution) {
        self.resolve_files_using(work, resolution, None);
    }

    /// Files whose rows this publication resolves; all files remain lookup context.
    fn resolution_files(&self) -> impl Iterator<Item = &File<'source>> {
        self.files
            .values()
            .filter(|file| !self.leaves_to_base(file.document.path))
    }

    /// Whether this publication leaves the rows of the file at `path` to the earlier one.
    fn leaves_to_base(&self, path: &ProjectPath) -> bool {
        self.left_to_base
            .get()
            .is_some_and(|left| left.paths.contains(path.as_str()))
    }

    fn leaves_rust_to_base(&self) -> bool {
        self.left_to_base.get().is_some_and(|left| left.all_rust)
    }

    /// Settles which files stay with the base, and which of them take the present places of
    /// what they name.
    fn leave_files_to_base(
        &self,
        replay: &mut replay::Replay<'_, 'source>,
        resolution: &mut StaticResolution,
    ) {
        let (settled, places) = replay.moved_since_base();
        let settled = settled.into_iter().cloned().collect::<BTreeSet<_>>();
        let left = self
            .left_to_base
            .get_or_init(|| replay.left_to_base(&settled, places.as_ref()));
        resolution.left_to_base = self
            .files
            .values()
            .map(|file| file.document.path)
            .filter(|path| left.paths.contains(path.as_str()))
            .cloned()
            .collect();
        let placed_again = settled.intersection(&resolution.left_to_base);
        resolution.placed_again = placed_again.cloned().collect();
        resolution.places = places.unwrap_or_default();
        let left = (resolution.left_to_base.len(), resolution.placed_again.len());
        replay.keep_states(&resolution.places, left);
    }

    fn resolve_primary_group(
        &self,
        run: &[&File<'source>],
        replay: Option<&replay::Replay<'_, 'source>>,
        edge_calls: &BTreeMap<rift_core::SourceUnitId, EdgeCallCoverage>,
    ) -> Option<Vec<replay::FileOutput>> {
        let budget = crate::ResolutionBudget::current();
        let resolve = |file: &&File<'source>| {
            budget.ready()?;
            Some(budget.enter(|| {
                if let Some(replay) = replay {
                    replay.file(file, edge_calls)
                } else {
                    let apart = self.resolve_file_apart(file, edge_calls);
                    replay::FileOutput::Computed(apart, None, 0)
                }
            }))
        };
        // Most files give a held result at once, and the others often lie side by side, so
        // a piece of several files would leave most of the work to one worker.
        #[cfg(feature = "parallel")]
        {
            run.par_iter().with_max_len(1).map(resolve).collect()
        }
        #[cfg(not(feature = "parallel"))]
        {
            run.iter().map(resolve).collect()
        }
    }

    fn resolve_files_using(
        &self,
        work: &mut Work,
        resolution: &mut StaticResolution,
        mut replay: Option<replay::Replay<'_, 'source>>,
    ) {
        let files_started = Instant::now();
        let mut evaluation = Duration::ZERO;
        if let Some(replay) = &mut replay {
            self.leave_files_to_base(replay, resolution);
        }
        let files = self.resolution_files().collect::<Vec<_>>();
        let mut deferred_references = Vec::new();
        let mut rust_qualifiers = Vec::new();
        // Each result owns its file's references and occurrences until the ordered
        // join. Drain consecutive runs so the first files can release their scratch
        // space while later files are still waiting for a worker.
        for run in files.chunks(128) {
            if self.rust_input.cancelled() {
                resolution.cancelled = true;
                return;
            }
            let started = Instant::now();
            let Some(resolved) =
                self.resolve_primary_group(run, replay.as_ref(), &resolution.edge_calls)
            else {
                return;
            };
            evaluation += started.elapsed();
            #[cfg(test)]
            tests::PRIMARY_BATCH.set(tests::PRIMARY_BATCH.get().max(resolved.len()));
            #[cfg(test)]
            tests::PRIMARY_VISITED.set(tests::PRIMARY_VISITED.get() + resolved.len());
            for (file, output) in run.iter().zip(resolved) {
                if self.rust_input.cancelled() {
                    resolution.cancelled = true;
                    return;
                }
                if crate::ResolutionBudget::current().ready().is_none() {
                    return;
                }
                work.charge();
                if let Some(replay) = &mut replay {
                    replay.observe_primary(file, &output);
                }
                let used = output.work();
                work.used = work.used.saturating_add(used);
                let (sites, entry, origin, rows) = match output {
                    replay::FileOutput::Computed(apart, entry, _) => {
                        resolution.join(file, apart.resolution);
                        let external = entry.as_ref().map(|entry| entry.external_rows());
                        resolution.external.seal_as(external);
                        (
                            apart.deferred_references,
                            entry,
                            replay::FileWorkOrigin::Computed,
                            resolution.occurrences.seal(),
                        )
                    }
                    replay::FileOutput::Held(entry, origin, rows) => {
                        let sites = entry.append_after_primary(file, resolution);
                        let rows = rows
                            .rows
                            .map(|rows| resolution.occurrences.append_chunk(rows));
                        (sites, Some(entry), origin, rows)
                    }
                };
                if let Some(replay) = &mut replay {
                    replay.retain(file, entry, origin, used, rows);
                }
                let sites = match sites {
                    Some(DeferredReferences::Python(passes)) => {
                        resolution.queue_or_hold_python(file, passes)
                    }
                    Some(DeferredReferences::EcmaScript(passes)) => {
                        resolution.queue_or_hold_ecmascript(file, passes)
                    }
                    sites => sites,
                };
                if let Some(sites) = sites {
                    let queue = if matches!(sites, DeferredReferences::Rust { .. }) {
                        &mut rust_qualifiers
                    } else {
                        &mut deferred_references
                    };
                    queue.push((*file, sites));
                }
            }
        }
        if self.rust_input.cancelled() {
            resolution.cancelled = true;
            return;
        }
        report_static_file_pass(files_started.elapsed(), evaluation);
        {
            deferred_references.extend(rust_qualifiers);
            self.resolve_deferred_references(
                deferred_references,
                work,
                resolution,
                replay.as_mut(),
            );
        }
        resolution.rust_late = self.rust_late_passes(resolution, replay.as_mut());
        resolution.replay = replay.map(replay::Replay::finish);
    }

    /// Runs the late Rust passes of every file apart, or repeats what `replay` holds of them.
    #[rift_tracing::timed("analysis.static_rust_late", component = "analysis")]
    fn rust_late_passes(
        &self,
        resolution: &mut StaticResolution,
        replay: Option<&mut replay::Replay<'_, 'source>>,
    ) -> Vec<Arc<rust::RustLate>> {
        let files = self.rust_late_files().collect::<Vec<_>>();
        let inputs = files
            .iter()
            .map(|file| rust::RustLateInputs::take(file, resolution))
            .collect::<Vec<_>>();
        if let Some(replay) = replay {
            return replay.resolve_rust_late(&files, inputs);
        }
        if files.is_empty() {
            return Vec::new();
        }
        // Built here, so that no worker waits for another to build them.
        self.rust();
        let configurations = OnceLock::new();
        each_position(files.len(), |at| {
            Arc::new(self.rust_late(files[at], &inputs[at], &configurations))
        })
    }

    /// Reads additional references after resolving calls, member accesses, and types in every file.
    /// A cut here affects the static pass, but it cannot make a file's call coverage unavailable.
    #[rift_tracing::timed("analysis.static_deferred_references", component = "analysis")]
    fn resolve_deferred_references(
        &self,
        references: Vec<(&File<'source>, DeferredReferences)>,
        work: &mut Work,
        resolution: &mut StaticResolution,
        mut replay: Option<&mut replay::Replay<'_, 'source>>,
    ) {
        if !references.is_empty() {
            resolution.supplemental_start =
                Some((resolution.occurrences.len(), resolution.external.len()));
        }
        let (ecmascript_parameter_sites, mut existing): (VecDeque<_>, VecDeque<_>) = references
            .into_iter()
            .partition(|(_, sites)| matches!(sites, DeferredReferences::EcmaScript(_)));
        let (mut javascript_parameter_sites, mut typescript_parameter_sites): (
            VecDeque<_>,
            VecDeque<_>,
        ) = ecmascript_parameter_sites
            .into_iter()
            .partition(|(file, _)| {
                file.document.facts.shipped_language() == Some(ShippedLanguage::JavaScript)
            });
        let mut macro_sites = VecDeque::new();
        let mut rust_local_sites = VecDeque::new();
        let mut python_local_sites = VecDeque::new();
        let mut python_parameter_sites = VecDeque::new();
        let mut typescript_method_sites = VecDeque::new();
        let mut python_reassigned_sites = VecDeque::new();
        let mut python_captured_sites = VecDeque::new();
        let mut python_receiver_sites = VecDeque::new();
        let mut python_variadic_sites = VecDeque::new();
        let mut python_tail = true;
        let mut module_specifiers = VecDeque::new();
        let mut module_qualifiers = VecDeque::new();
        let mut scoped_parameters: [_; ScopedParameterReads::COUNT] =
            std::array::from_fn(|_| VecDeque::new());
        while let Some((file, sites)) = existing
            .pop_front()
            .or_else(|| macro_sites.pop_front())
            .or_else(|| rust_local_sites.pop_front())
            .or_else(|| python_local_sites.pop_front())
            .or_else(|| python_parameter_sites.pop_front())
            .or_else(|| typescript_parameter_sites.pop_front())
            .or_else(|| javascript_parameter_sites.pop_front())
            .or_else(|| typescript_method_sites.pop_front())
            .or_else(|| python_reassigned_sites.pop_front())
            .or_else(|| python_captured_sites.pop_front())
            .or_else(|| python_receiver_sites.pop_front())
            .or_else(|| python_variadic_sites.pop_front())
            .or_else(|| {
                if std::mem::take(&mut python_tail) {
                    resolution.append_python_tail();
                }
                None
            })
            .or_else(|| module_specifiers.pop_front())
            .or_else(|| module_qualifiers.pop_front())
            .or_else(|| scoped_parameters.iter_mut().find_map(VecDeque::pop_front))
        {
            resolution.mark_late_admission(&sites);
            if let (DeferredReferences::Rust { pass, .. }, Some(replay)) = (&sites, &mut replay) {
                let is_local = *pass == RustReferencePass::LocalBindings;
                let later = if is_local {
                    &rust_local_sites
                } else {
                    &macro_sites
                };
                replay.run_rust_ahead((file, &sites), existing.iter().chain(later));
            }
            let mut deferred = Work::new();
            let replay = replay.as_deref_mut();
            let next = self.resolve_queued(file, sites, &mut deferred, resolution, replay);
            let used = deferred.used;
            #[cfg(test)]
            self.performed
                .fetch_add(used, std::sync::atomic::Ordering::Relaxed);
            work.used = work.used.saturating_add(used);
            if let Some(next) = next {
                let queue = match next {
                    DeferredReferences::Python(ref passes) => match passes.queued() {
                        Some(PythonStage::Locals) => &mut python_local_sites,
                        Some(PythonStage::Parameters) => &mut python_parameter_sites,
                        Some(PythonStage::Reassignments) => &mut python_reassigned_sites,
                        Some(PythonStage::Captures) => &mut python_captured_sites,
                        Some(PythonStage::Receivers) => &mut python_receiver_sites,
                        Some(PythonStage::Variadics) => &mut python_variadic_sites,
                        _ => &mut existing,
                    },
                    DeferredReferences::EcmaScript(ref passes) => match passes.queued() {
                        Some(EcmaScriptStage::MethodParameters) => &mut typescript_method_sites,
                        Some(EcmaScriptStage::ModuleSpecifiers) => &mut module_specifiers,
                        Some(EcmaScriptStage::ModuleQualifiers) => &mut module_qualifiers,
                        Some(EcmaScriptStage::ScopedParameters(class)) => {
                            &mut scoped_parameters[class as usize]
                        }
                        // The turn of the parameters is the first one and never comes back.
                        _ => &mut existing,
                    },
                    DeferredReferences::Rust {
                        pass: RustReferencePass::LocalBindings,
                        ..
                    } => &mut rust_local_sites,
                    DeferredReferences::Rust { .. } => &mut macro_sites,
                };
                queue.push_back((file, next));
            }
        }
    }

    fn resolve_queued(
        &self,
        file: &File<'source>,
        sites: DeferredReferences,
        work: &mut Work,
        resolution: &mut StaticResolution,
        replay: Option<&mut replay::Replay<'_, 'source>>,
    ) -> Option<DeferredReferences> {
        match (sites, replay) {
            (
                DeferredReferences::Rust {
                    pass,
                    macro_imports,
                },
                Some(replay),
            ) => replay.resolve_rust_pass(file, pass, macro_imports, work, resolution),
            (sites, _) => self.resolve_deferred_sites(file, sites, work, resolution),
        }
    }

    fn resolve_deferred_sites(
        &self,
        file: &File<'source>,
        sites: DeferredReferences,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences> {
        match sites {
            DeferredReferences::Python(passes) => {
                resolution.append_queued_python_step(file, passes)
            }
            DeferredReferences::EcmaScript(passes) => {
                resolution.append_ecmascript_turn(file, passes)
            }
            DeferredReferences::Rust {
                pass,
                macro_imports,
            } => self
                .resolve_deferred_rust(file, pass, &macro_imports, work, resolution)
                .map(|pass| DeferredReferences::Rust {
                    pass,
                    macro_imports,
                }),
        }
    }

    /// Records one Rust reference class and returns the next class that has source evidence.
    fn resolve_deferred_rust(
        &self,
        file: &File<'source>,
        pass: RustReferencePass,
        macro_imports: &[ByteRange],
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) -> Option<RustReferencePass> {
        match pass {
            RustReferencePass::Paths => {
                self.rust_call_qualifiers(file, work, resolution);
                self.rust_value_reads(file, work, resolution);
                self.rust_field_sites(file, work, resolution);
            }
            RustReferencePass::RootMacros => self.rust_root_macro_calls(file, work, resolution),
            RustReferencePass::TextualMacros => {
                self.rust_textual_macro_calls(file, work, resolution);
            }
            RustReferencePass::MacroImports => {
                self.rust_macro_imports(file, macro_imports, work, resolution);
            }
            RustReferencePass::LocalBindings => {
                self.rust_local_bindings(file, false, work, resolution);
            }
            // Runs apart, once every queued pass has joined.
            RustReferencePass::Late => {}
        }
        pass.following(file, macro_imports)
    }

    /// One file's pass with a result of its own.
    fn resolve_file_apart(
        &self,
        file: &File<'source>,
        edge_calls: &BTreeMap<rift_core::SourceUnitId, EdgeCallCoverage>,
    ) -> FileResolution {
        let mut work = Work::new();
        let mut resolution = StaticResolution::default();
        let unit = file.document.placement.unit();
        if let Some(coverage) = edge_calls.get(unit) {
            resolution.edge_calls.insert(
                unit.clone(),
                EdgeCallCoverage {
                    language: coverage.language.clone(),
                    unavailable: coverage.unavailable,
                    unresolved: Vec::new(),
                    omitted: BTreeMap::new(),
                },
            );
        }
        let attempt = crate::resolution_budget::Lookup::start();
        let deferred_references = self.resolve_file(file, &mut work, &mut resolution);
        resolution.limited |= attempt.out_of_memory();
        let used = work.used;
        #[cfg(test)]
        self.performed
            .fetch_add(used, std::sync::atomic::Ordering::Relaxed);
        FileResolution {
            resolution,
            deferred_references,
            used,
        }
    }

    /// Resolves every captured call in one file.
    fn resolve_file_calls(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let calls = file.facts.calls();
        let found = each_site(file, calls.len(), work, |at, work| {
            let call = &calls[at];
            if file.skip_site(call.range) {
                return None;
            }
            work.charge();
            if replay::jvm::is_jvm(file.language)
                && let Some((occurrence, further)) = self.jvm_call_occurrences(file, call, work)
            {
                return Some(Ok((Some(occurrence), further, None)));
            }
            let attempt = crate::resolution_budget::Lookup::start();
            let mut occurrence = self.call_occurrence(file, call, work);
            if file
                .document
                .language()
                .is_some_and(ShippedLanguage::is_ecmascript)
                && let Some(occurrence) = &mut occurrence
            {
                occurrence.edge_from = self.javascript_call_from(file, call.range, work);
            }
            if attempt.refused() {
                return Some(Err(attempt.out_of_memory()));
            }
            if occurrence.is_some() {
                return Some(Ok((occurrence, Vec::new(), None)));
            }
            let external = self.external_call(file, call, work).and_then(|target| {
                self.external_occurrence(
                    file,
                    call.range,
                    call.callee_range,
                    ReferenceRole::Call,
                    target,
                    work,
                )
            });
            Some(if attempt.refused() {
                Err(attempt.out_of_memory())
            } else {
                Ok((None, Vec::new(), external))
            })
        });
        if file.language == Some(ShippedLanguage::Rust) {
            file.rust_call_owners.finish();
        }
        let mut test = None;
        for (call, found) in calls.iter().zip(found) {
            let Some(found) = found else {
                continue;
            };
            let (occurrence, further, external) = match found {
                Ok(found) => found,
                Err(retry) => {
                    // A parallel piece has its own refusal counters.
                    result.limited |= retry;
                    let unit = file.document.placement.unit();
                    if let Some(coverage) = result.edge_calls.get_mut(unit) {
                        coverage.unresolved.push(call.range);
                    }
                    result.record_unit_kind(unit, None, EdgeKind::Calls);
                    continue;
                }
            };
            if let Some(external) = external {
                result.external.push(external);
                continue;
            }
            if occurrence.is_none() {
                result.defer_call(file, call);
            }
            if !occurrence
                .iter()
                .chain(&further)
                .any(|occurrence| matches!(occurrence.target, NormalizedTarget::Symbol(_)))
                && let Some(coverage) = result.edge_calls.get_mut(file.document.placement.unit())
            {
                coverage.unresolved.push(call.range);
            }
            let other = occurrence
                .as_ref()
                .and_then(|first| self.test_call(file, call, first, &mut test));
            result.record_kind(occurrence, rift_protocol::read::EdgeKind::Calls);
            for occurrence in further {
                result.record(Some(occurrence));
            }
            if other.is_some() {
                result.record_kind(other, rift_protocol::read::EdgeKind::Calls);
            }
        }
        if let Some((_, test_work)) = test {
            work.used = work.used.saturating_add(test_work.used);
        }
    }

    fn resolve_file(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> Option<DeferredReferences> {
        for range in file.unsupported() {
            if file.skip_site(*range) {
                continue;
            }
            work.charge();
            if let Some(coverage) = result.edge_calls.get_mut(file.document.placement.unit()) {
                coverage.unresolved.push(*range);
            }
        }
        self.resolve_file_calls(file, work, result);
        for edge in file.facts.heritage_edges() {
            if file.skip_site(edge.from) {
                continue;
            }
            work.charge();
            let attempt = crate::resolution_budget::Lookup::start();
            let occurrence =
                work.with_cached_answers(|work| self.edge_heritage_occurrence(file, edge, work));
            if attempt.refused() {
                result.record_kind(None, edge.kind);
                continue;
            }
            if occurrence.is_none()
                && let Some(external) = self.external_heritage(file, edge, work)
            {
                result.external.push(external);
                continue;
            }
            result.record_kind(occurrence, edge.kind);
        }
        let DeferredImports {
            python_qualifiers: imports,
            rust_macros,
        } = self.resolve_imports(file, work, result);
        let mut parameter_reads = ParameterReads::default();
        if file
            .document
            .language()
            .is_some_and(ShippedLanguage::is_ecmascript)
        {
            self.javascript_edges(file, work, result, &mut parameter_reads);
        }
        let deferred = match file.language {
            Some(language) if language.is_ecmascript() => self
                .ecmascript_passes(file, parameter_reads, work, result)
                .map(DeferredReferences::EcmaScript),
            Some(ShippedLanguage::Python) => {
                let names = self.python_references(file, work, result);
                self.python_passes(file, names, imports, work, result)
                    .map(DeferredReferences::Python)
            }
            Some(ShippedLanguage::Rust) => {
                self.rust_references(file, work, result);
                (!file.facts.calls().is_empty()
                    || !file.facts.rust_value_reads().is_empty()
                    || file.rust_macro_statics().next().is_some()
                    || !file.facts.rust_field_sites().is_empty()
                    || !file.facts.rust_root_macro_calls().is_empty()
                    || !file.facts.rust_textual_macro_calls().is_empty()
                    || !rust_macros.is_empty()
                    || file.rust_local_count != 0)
                    .then_some(DeferredReferences::Rust {
                        pass: RustReferencePass::Paths,
                        macro_imports: rust_macros,
                    })
            }
            _ => None,
        };

        result.analyzed_sources += 1;

        deferred
    }

    fn resolve_imports(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> DeferredImports<'source> {
        let mut written_python_imports = BTreeSet::new();
        let mut qualifiers = Vec::new();
        let mut rust_macros = Vec::new();
        for binding in file.facts.bindings() {
            if matches!(binding.kind, StaticBindingKind::RustExternCrate { .. }) {
                continue;
            }
            if file.skip_site(binding.name) {
                continue;
            }
            work.charge();
            let attempt = crate::resolution_budget::Lookup::start();
            let imported = self.import_target(file, binding, work);
            if attempt.refused() {
                result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Imports);
                continue;
            }
            if let Some((range, target)) = imported {
                let mut written = None;
                let occurrence = target.and_then(|target| {
                    if file.language == Some(ShippedLanguage::Rust) {
                        if let Some(also) =
                            self.rust().type_beside_import(file, range, target, work)
                            && let Some(row) = self.rust_import_occurrence(file, range, also, work)
                        {
                            result.record(Some(row));
                        }
                        return self.rust_import_occurrence(file, range, target, work);
                    }
                    let mut occurrence =
                        self.occurrence(file, range, range, ReferenceRole::Import, target)?;
                    if file.language == Some(ShippedLanguage::Python) {
                        occurrence.edge_from =
                            Some(self.python_identity(file, range, file.qualified_target(".")?)?);
                        written = self.python_written_import(file, binding, target, &occurrence);
                        if written.is_none()
                            && let Some(qualifier) =
                                python_edges::PythonImportQualifier::from_import(
                                    binding,
                                    target,
                                    &occurrence,
                                )
                        {
                            qualifiers.push(qualifier);
                        }
                    } else if file
                        .document
                        .language()
                        .is_some_and(ShippedLanguage::is_ecmascript)
                    {
                        occurrence.edge_from = self.javascript_module_from(file, range, work);
                    }
                    Some(occurrence)
                });
                if occurrence.is_none()
                    && let Some(external) =
                        self.external_import_occurrence(file, binding, range, work)
                {
                    result.external.push(external);
                    continue;
                }
                if occurrence.is_none() && matches!(binding.kind, StaticBindingKind::RustUse { .. })
                {
                    rust_macros.push(range);
                }
                result.record_kind(occurrence, rift_protocol::read::EdgeKind::Imports);
                if let Some(written) = written
                    && written_python_imports.insert(written.callee_range)
                {
                    result.record_kind(Some(written), rift_protocol::read::EdgeKind::Imports);
                }
            }
        }
        qualifiers.retain(|site| !written_python_imports.contains(&site.module));
        DeferredImports {
            python_qualifiers: qualifiers,
            rust_macros,
        }
    }

    fn call_occurrence(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let target = self.call_target(file, call, work)?;
        self.call_occurrence_of(file, call, target)
    }

    /// The first declaration that a Java or Kotlin call can mean, and the further ones.
    fn jvm_call_occurrences(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<(StaticOccurrence, Vec<StaticOccurrence>)> {
        if file.blocked(call.range.start) {
            return None;
        }
        let mut occurrences = self
            .jvm_call(file, call, work)?
            .into_iter()
            .map(|target| self.call_occurrence_of(file, call, target));
        let first = occurrences.next()??;
        Some((first, occurrences.collect::<Option<_>>()?))
    }

    fn call_occurrence_of(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        target: Target<'source>,
    ) -> Option<StaticOccurrence> {
        let mut occurrence = self.occurrence(
            file,
            call.range,
            call.callee_range,
            ReferenceRole::Call,
            target,
        )?;
        if replay::jvm::is_jvm(file.language)
            && let Some(caller) = file.enclosing_callable(call.range)
            && let Some(address) = caller.admitted_identity()
        {
            occurrence.edge_from = Some(address);
        }
        if file.language == Some(ShippedLanguage::Python)
            && let Some(caller) = file.python_caller(call.range)
        {
            let caller = self.occurrence(
                file,
                call.range,
                call.callee_range,
                ReferenceRole::Call,
                caller,
            )?;
            let NormalizedTarget::Symbol(caller) = caller.target else {
                return None;
            };
            occurrence.edge_from = Some(caller);
        }
        Some(occurrence)
    }

    fn edge_heritage_occurrence(
        &self,
        file: &File<'source>,
        edge: &rift_syntax::HeritageEdge,
        work: &mut Work,
    ) -> Option<StaticOccurrence> {
        let target = match file.language {
            Some(ShippedLanguage::Python) => self.edge_python_base(file, edge.target, work),
            Some(language) if language.is_ecmascript() => {
                self.javascript_heritage_target(file, edge, work)
            }
            _ => self.edge_type_target(file, edge.target, work),
        }?;
        let mut occurrence =
            self.occurrence(file, edge.target, edge.target, ReferenceRole::Type, target)?;
        if let NormalizedTarget::Symbol(from) = self.heritage_source(file, edge, work)? {
            occurrence.edge_from = Some(from);
        }
        occurrence.edge_kind = Some(
            if matches!(
                file.language,
                Some(ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript)
            ) && target.symbol.kinds.contains(&SymbolKind::Implementable)
                && !file
                    .target_at(edge.from)
                    .is_some_and(|source| source.symbol.kinds.contains(&SymbolKind::Implementable))
            {
                rift_protocol::read::EdgeKind::Implements
            } else {
                edge.kind
            },
        );
        Some(occurrence)
    }

    /// The selected declaration a heritage header belongs to.
    fn heritage_source(
        &self,
        file: &File<'source>,
        edge: &rift_syntax::HeritageEdge,
        work: &mut Work,
    ) -> Option<NormalizedTarget> {
        let from = if file.language == Some(ShippedLanguage::Rust)
            && edge.kind == rift_protocol::read::EdgeKind::Implements
        {
            self.rust_implementation_source(file, edge.from, work)?
        } else if file.language == Some(ShippedLanguage::Rust) {
            self.edge_type_target(file, edge.from, work)?
        } else {
            file.target_at(edge.from)
                .or_else(|| self.edge_type_target(file, edge.from, work))?
        };
        let from = self.occurrence(file, edge.from, edge.from, ReferenceRole::Type, from)?;
        Some(from.target)
    }

    /// A heritage header from a selected declaration to a dependency or standard-library
    /// type.
    fn external_heritage(
        &self,
        file: &File<'source>,
        edge: &rift_syntax::HeritageEdge,
        work: &mut Work,
    ) -> Option<ExternalOccurrence> {
        let NormalizedTarget::Symbol(from) = self.heritage_source(file, edge, work)? else {
            return None;
        };
        let target = self.external_type(file, edge.target, work)?;
        let mut occurrence =
            Self::external_site(file, edge.target, edge.target, ReferenceRole::Type, target)?;
        occurrence.edge_from = Some(from);
        occurrence.edge_kind = Some(edge.kind);
        Some(occurrence)
    }

    fn external_site(
        file: &File<'source>,
        range: ByteRange,
        callee_range: ByteRange,
        role: ReferenceRole,
        target: external::ExternalTarget,
    ) -> Option<ExternalOccurrence> {
        if file.unidentified_rust_caller(role, range) {
            return None;
        }
        file.text(range)?;
        file.text(callee_range)?;
        let range = SourceRange::new(range.start, range.end).ok()?;
        file.document.facts.source_identity()?;
        let (target_binding, target_revision) = target.pin.map(|pin| *pin).unzip();
        let declared = target_binding.is_some();
        Some(ExternalOccurrence {
            target_binding,
            target_revision,
            binding: DeclarationBinding::new(file.document.placement.unit().clone(), range),
            target: target.address,
            target_owner: target.owner,
            source_identity: file.document.facts.source_identity()?.clone(),
            callee_range,
            role,
            edge_from: None,
            edge_kind: None,
            declared,
        })
    }

    /// Python annotation sites without a local target that name a dependency or
    /// standard-library type. Local annotation targets are recorded by `python_references`.
    fn named_type_references(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        for reference in file
            .facts
            .references()
            .iter()
            .filter(|reference| reference.role == ReferenceRole::Type)
        {
            work.charge();
            if self
                .edge_type_target(file, reference.target, work)
                .is_some()
            {
                continue;
            }
            if let Some(target) = self.external_type(file, reference.target, work)
                && let Some(external) = Self::external_site(
                    file,
                    reference.target,
                    reference.target,
                    reference.role,
                    target,
                )
            {
                result.external.push(external);
                continue;
            }
            let count = result
                .omitted
                .entry(rift_protocol::read::EdgeKind::HasType)
                .or_default();
            *count = count.saturating_add(1);
        }
    }

    fn edge_type_target(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        match file.language {
            Some(language) if language.is_ecmascript() => {
                self.edge_javascript_target(file, range, work)
            }
            language if replay::jvm::is_jvm(language) => self.jvm_type(file, range, work),
            Some(ShippedLanguage::Python) => self.python_type(file, range, work),
            Some(ShippedLanguage::Rust) => self.rust().edge_type_target(file, range, work),
            _ => None,
        }
    }

    fn call_target(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.blocked(call.range.start) {
            return None;
        }
        match file.language {
            Some(language) if language.is_ecmascript() => self.javascript_call(file, call, work),
            Some(ShippedLanguage::Rust) => {
                #[cfg(test)]
                work.scratch.charge_call(
                    file.document.path.as_str(),
                    file.text(call.callee_range).unwrap_or_default(),
                )?;
                self.rust().call(file, call, work)
            }
            Some(ShippedLanguage::Python) => self.edge_python_call(file, call, work),
            _ => None,
        }
    }

    fn import_target(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<(ByteRange, Option<Target<'source>>)> {
        match binding.kind {
            StaticBindingKind::JavaScriptImport { .. }
            | StaticBindingKind::JavaScriptRequire {
                export: Some(_), ..
            } => Some((binding.name, self.javascript_import(file, binding, work))),
            StaticBindingKind::RustUse { path } => {
                Some((path, self.rust().import(file, path, work)))
            }
            StaticBindingKind::PythonImport { .. } | StaticBindingKind::PythonModule { .. } => {
                Some((
                    binding.name,
                    work.with_cached_answers(|work| {
                        self.edge_python_binding_target(file, binding, work)
                    }),
                ))
            }
            _ => None,
        }
    }

    /// Resolve the name in the type namespace before classifying its use.
    fn occurrence_role(
        &self,
        file: &File<'source>,
        range: ByteRange,
        role: ReferenceRole,
    ) -> ReferenceRole {
        if role == ReferenceRole::Type
            && file.language.is_some_and(ShippedLanguage::is_ecmascript)
            && self
                .javascript
                .scopes_of(file)
                .is_some_and(|scopes| scopes.expression_type(file, range))
        {
            ReferenceRole::Unknown
        } else {
            role
        }
    }

    fn occurrence(
        &self,
        file: &File<'source>,
        range: ByteRange,
        callee_range: ByteRange,
        role: ReferenceRole,
        target: Target<'source>,
    ) -> Option<StaticOccurrence> {
        if file.unidentified_rust_caller(role, range)
            || (role != ReferenceRole::Unknown
                && !self.permits_reference(file, range.start, target))
        {
            return None;
        }
        file.text(range)?;
        file.text(callee_range)?;
        let role = self.occurrence_role(file, range, role);
        let range = SourceRange::new(range.start, range.end).ok()?;
        let (normalized, target_binding) = replay::occurrence_target(self, target)?;
        Some(StaticOccurrence {
            binding: DeclarationBinding::new(file.document.placement.unit().clone(), range),
            target: normalized,
            target_binding: Some(target_binding),
            source_identity: file.document.facts.source_identity()?.clone(),
            callee_range,
            role,
            edge_from: None,
            edge_kind: None,
        })
    }

    fn observe_target<'a>(
        &'a self,
        target: Target<'a>,
    ) -> Option<SyntaxLookup<'a, NormalizedTarget>> {
        let (reference, record) =
            syntax_lookup(self.graph, &self.provider, self.syntax_publication, target)?;
        let state = record.and_then(|(position, binding)| {
            Some((self.normalize_target(&reference, position)?, binding))
        });
        Some((reference, state))
    }

    fn target_state(
        &self,
        reference: &ContributionReference,
    ) -> Option<(NormalizedTarget, &DeclarationBinding)> {
        let (position, binding) = self
            .graph
            .bound_record_position(reference, self.syntax_publication)?;
        Some((self.normalize_target(reference, position)?, binding))
    }

    fn normalize_target(
        &self,
        reference: &ContributionReference,
        position: usize,
    ) -> Option<NormalizedTarget> {
        let (state, identity) = self.graph.record_state(position)?;
        let target = match state {
            rift_core::SymbolResolution::Established => NormalizedTarget::Symbol(identity?.clone()),
            rift_core::SymbolResolution::Unresolved => {
                NormalizedTarget::Contribution(reference.clone())
            }
            rift_core::SymbolResolution::Conflicting => return None,
        };
        Some(target)
    }
}

impl StaticResolution {
    /// Keep candidates that a later pass can answer once it has seen the other files.
    fn defer_call(&mut self, file: &File<'_>, call: &StaticCall) {
        if call.callee == rift_syntax::StaticCallee::Direct
            && file
                .document
                .language()
                .is_some_and(ShippedLanguage::is_ecmascript)
        {
            self.javascript_lexical_alias_candidates.push(*call);
        }
        if !file.facts.assigned_calls().is_empty()
            && matches!(call.callee, rift_syntax::StaticCallee::Member { .. })
        {
            self.javascript_assigned_members
                .push(javascript::AssignedMemberSite::Call(*call));
        }
        if !file.rust_extern_aliases.is_empty()
            && call.callee == rift_syntax::StaticCallee::Qualified
        {
            self.rust_extern_candidates
                .entry(file.document.placement.unit().clone())
                .or_default()
                .push(*call);
        }
    }

    /// Adds the Python stages between the deferred references and the module specifiers.
    fn append_python_tail(&mut self) {
        self.python_initializer_start = self.append_python_rows(PythonStage::AttrsKeywords);
        self.python_quoted_type_start = self.append_python_rows(PythonStage::QuotedTypes);
        self.python_overload_parameter_start = self.append_python_rows(PythonStage::OverloadReads);
    }

    fn mark_late_admission(&mut self, sites: &DeferredReferences) {
        let python = match sites {
            DeferredReferences::Python(passes) => passes.queued(),
            _ => None,
        };
        let start = match python {
            Some(PythonStage::Locals | PythonStage::Parameters) => {
                Some(&mut self.late_supplemental_start)
            }
            Some(PythonStage::Reassignments) => Some(&mut self.python_reassignment_start),
            Some(PythonStage::Captures) => Some(&mut self.python_capture_start),
            Some(PythonStage::Receivers) => Some(&mut self.python_receiver_start),
            Some(PythonStage::Variadics) => Some(&mut self.python_variadic_start),
            _ => None,
        };
        if let Some(start) = start {
            start.get_or_insert(self.occurrences.len());
        }
        if matches!(
            sites,
            DeferredReferences::Rust {
                pass: RustReferencePass::LocalBindings,
                ..
            }
        ) || matches!(
            sites,
            DeferredReferences::EcmaScript(passes) if matches!(
                passes.queued(),
                Some(
                    EcmaScriptStage::Parameters
                        | EcmaScriptStage::MethodParameters
                        | EcmaScriptStage::ModuleSpecifiers
                )
            )
        ) {
            self.late_supplemental_start
                .get_or_insert(self.occurrences.len());
        }
    }

    pub(crate) fn note_limited_rust(&mut self) {
        self.limited = true;
        self.rust_limited = true;
    }

    /// Adds one file's full result after the results of the files before it.
    fn join(&mut self, file: &File<'_>, mut apart: Self) {
        self.limited |= apart.limited;
        self.rust_limited |= apart.limited && file.language == Some(ShippedLanguage::Rust);
        self.occurrences.append_unsealed(&mut apart.occurrences);
        self.rust_pattern_locals
            .append(&mut apart.rust_pattern_locals);
        self.rust_call_parent_sites
            .append(&mut apart.rust_call_parent_sites);
        self.external.append_unsealed(&mut apart.external);
        self.external_references
            .append(&mut apart.external_references);
        self.rust_extern_candidates
            .append(&mut apart.rust_extern_candidates);
        self.add_file_counts(
            apart.omitted.iter().map(|(&kind, &count)| (kind, count)),
            apart.analyzed_sources,
            apart.unresolved_sites,
        );
        let unit = file.document.placement.unit();
        if let Some(coverage) = self.edge_calls.get_mut(unit) {
            if let Some(held) = apart.edge_calls.get_mut(unit) {
                coverage.unresolved.append(&mut held.unresolved);
            }
            for (kind, count) in apart.omitted {
                coverage.add_omission(kind, count);
            }
        }
    }

    fn add_file_counts(
        &mut self,
        omitted: impl IntoIterator<Item = (rift_protocol::read::EdgeKind, u64)>,
        analyzed_sources: usize,
        unresolved_sites: usize,
    ) {
        for (kind, count) in omitted {
            let total = self.omitted.entry(kind).or_default();
            *total = total.saturating_add(count);
        }
        self.analyzed_sources += analyzed_sources;
        self.unresolved_sites += unresolved_sites;
    }

    /// Records one site of `kind`, counting it as left out when it has no target.
    fn record_kind(
        &mut self,
        occurrence: Option<StaticOccurrence>,
        kind: rift_protocol::read::EdgeKind,
    ) {
        if occurrence.is_none() {
            let count = self.omitted.entry(kind).or_default();
            *count = count.saturating_add(1);
        }
        self.record(occurrence);
    }

    /// Counts a site in the source unit when a deferred pass joins it directly.
    fn record_unit_kind(
        &mut self,
        unit: &rift_core::SourceUnitId,
        occurrence: Option<StaticOccurrence>,
        kind: rift_protocol::read::EdgeKind,
    ) {
        if occurrence.is_none() {
            self.record_unit_omission(unit, kind);
        }
        self.record(occurrence);
    }

    fn record_unit_omission(
        &mut self,
        unit: &rift_core::SourceUnitId,
        kind: rift_protocol::read::EdgeKind,
    ) {
        if let Some(coverage) = self.edge_calls.get_mut(unit) {
            coverage.add_omission(kind, 1);
        }
        let count = self.omitted.entry(kind).or_default();
        *count = count.saturating_add(1);
    }

    /// Takes back one site of `kind` a later pass gave a target after it was counted.
    fn recover_unit_omission(
        &mut self,
        unit: &rift_core::SourceUnitId,
        kind: rift_protocol::read::EdgeKind,
    ) {
        if let Some(coverage) = self.edge_calls.get_mut(unit) {
            coverage.recover(kind, 1);
        }
        if let Some(count) = self.omitted.get_mut(&kind) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.omitted.remove(&kind);
            }
        }
    }

    /// Takes back the calls at `ranges`, which were counted without a target before a later
    /// pass gave them one.
    fn recover_calls(&mut self, unit: &rift_core::SourceUnitId, ranges: &BTreeSet<ByteRange>) {
        if ranges.is_empty() {
            return;
        }
        if let Some(coverage) = self.edge_calls.get_mut(unit) {
            coverage.unresolved.retain(|range| !ranges.contains(range));
            coverage.recover(EdgeKind::Calls, ranges.len());
        }
        if let Some(count) = self.omitted.get_mut(&EdgeKind::Calls) {
            *count = count.saturating_sub(u64::try_from(ranges.len()).unwrap_or(u64::MAX));
            if *count == 0 {
                self.omitted.remove(&EdgeKind::Calls);
            }
        }
    }

    fn record(&mut self, occurrence: Option<StaticOccurrence>) {
        match occurrence {
            Some(occurrence) => self.occurrences.push(occurrence),
            None => self.unresolved_sites += 1,
        }
    }
}

/// Runs `run` for each of `count` positions, on several workers where there are any.
pub(crate) fn each_position<R: Send>(
    count: usize,
    run: impl Fn(usize) -> R + Send + Sync,
) -> Vec<R> {
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::IntoParallelIterator;
        let budget = crate::ResolutionBudget::current();
        (0..count)
            .into_par_iter()
            .map(|at| budget.enter(|| run(at)))
            .collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        (0..count).map(run).collect()
    }
}

/// The fewest sites per piece where several workers share a file, except for the last piece.
const PIECE_SITES: usize = 64;

/// Each piece starts with no answers and can follow a chain back to its first call.
/// Keep the number of such walks independent of the length of the chain.
const ECMASCRIPT_PIECES_MAX: usize = 8;

/// The sites of a file, those of every kind together, up to which one worker resolves them
/// all. Each piece of a file looks up again most of what the others found, which a smaller
/// file does not repay.
pub(crate) const WHOLE_SITES_MAX: usize = 1_024;

/// What `resolve` finds at each of the `count` sites of one kind in `file`, in their order.
///
/// The sites of a Rust, JavaScript or TypeScript file do not depend on each other, so several
/// workers share those of a large one. The lookups of Python take state over from one site to
/// the next in their work.
fn each_site<R: Send>(
    file: &File<'_>,
    count: usize,
    work: &mut Work,
    resolve: impl Fn(usize, &mut Work) -> R + Send + Sync,
) -> Vec<R> {
    let is_large = || {
        let sites = file.facts.calls().len()
            + file.primary_reference_count
            + file.document.facts.symbols().len()
            + file.facts.rust_uses().len();
        sites > WHOLE_SITES_MAX
    };
    if file.language == Some(ShippedLanguage::Python) || count <= PIECE_SITES || !is_large() {
        return (0..count).map(|at| resolve(at, work)).collect();
    }
    let size = if file.language.is_some_and(ShippedLanguage::is_ecmascript) {
        PIECE_SITES.max(count.div_ceil(ECMASCRIPT_PIECES_MAX))
    } else {
        PIECE_SITES
    };
    let rust_owners = &work.rust_owners;
    let pieces = replay::each_piece(count.div_ceil(size), |piece| {
        let first = piece * size;
        let sites = first..count.min(first + size);
        let mut work = Work::new();
        work.rust_owners = rust_owners.piece();
        let found = sites.map(|at| resolve(at, &mut work)).collect::<Vec<_>>();
        (found, work.used)
    });
    let mut found = Vec::with_capacity(count);
    for (sites, used) in pieces {
        work.used = work.used.saturating_add(used);
        found.extend(sites);
    }
    found
}

fn admitted_facts<'source>(
    document: &'source StaticSource<'source>,
) -> Option<&'source StaticFacts> {
    if document.facts.source_identity().is_none()
        || (document.facts.has_errors()
            && (document.facts.symbols().is_empty()
                || !document.language().is_some_and(|language| {
                    language.is_ecmascript()
                        || matches!(language, ShippedLanguage::Rust | ShippedLanguage::Python)
                })))
    {
        return None;
    }
    document.facts.static_facts()
}

fn supported_language(facts: &SyntaxFacts) -> bool {
    ShippedLanguage::of(facts.language()).is_some_and(|language| {
        language.is_ecmascript()
            || matches!(
                language,
                ShippedLanguage::Rust
                    | ShippedLanguage::Python
                    | ShippedLanguage::Java
                    | ShippedLanguage::Kotlin
                    | ShippedLanguage::KotlinScript
            )
    })
}

fn source_text(source: &str, range: ByteRange) -> Option<&str> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    source.get(start..end).filter(|text| !text.is_empty())
}

use crate::semantic::FileModuleUse;
use rift_protocol::read::EdgeKind;
/// Maps a reference role to its wire edge kind. A role without a more specific kind
/// uses `References`, the general-mention kind.
pub(crate) const fn role_kind(role: ReferenceRole) -> EdgeKind {
    match role {
        ReferenceRole::Definition => EdgeKind::Declares,
        ReferenceRole::Read => EdgeKind::Reads,
        ReferenceRole::Write => EdgeKind::Writes,
        ReferenceRole::Import => EdgeKind::Imports,
        ReferenceRole::Call => EdgeKind::Calls,
        ReferenceRole::Type => EdgeKind::HasType,
        ReferenceRole::Unknown => EdgeKind::References,
    }
}

fn static_tail_starts(
    resolution: &StaticResolution,
    alias: Option<usize>,
    value_qualifier: Option<usize>,
) -> [Option<usize>; 67] {
    [
        resolution.late_supplemental_start,
        resolution.python_reassignment_start,
        resolution.python_capture_start,
        resolution.python_receiver_start,
        resolution.python_variadic_start,
        resolution.python_initializer_start,
        resolution.python_quoted_type_start,
        resolution.python_overload_parameter_start,
        resolution.file_module_start,
        resolution.file_module_qualifier_start,
        resolution.literal_start,
        resolution.callback_parameter_start,
        resolution.overload_parameter_start,
        resolution.javascript_method_parameter_start,
        resolution.scoped_javascript_function_start,
        resolution.scoped_javascript_lexical_start,
        resolution.typescript_type_parameter_start,
        resolution.javascript_shorthand_parameter_start,
        resolution.javascript_wrapped_parameter_start,
        resolution.javascript_destructured_parameter_start,
        resolution.typescript_union_property_start,
        resolution.typescript_method_type_parameter_start,
        resolution.typescript_function_type_parameter_start,
        resolution.typescript_destructured_parameter_start,
        alias,
        resolution.rust_receiver_start,
        resolution.rust_generic_start,
        resolution.rust_library_root_start,
        resolution.rust_crate_paths_start,
        resolution.rust_crate_visibility_start,
        resolution.rust_argument_value_start,
        resolution.rust_import_qualifier_start,
        resolution.rust_shorthand_start,
        resolution.rust_shared_start,
        resolution.rust_parent_module_start,
        resolution.python_comprehension_start,
        resolution.javascript_callback_pattern_start,
        resolution.javascript_lexical_alias_call_start,
        resolution.javascript_assigned_member_start,
        resolution.typescript_signature_type_parameter_start,
        resolution.typescript_local_export_start,
        value_qualifier,
        resolution.typescript_declared_signature_type_parameter_start,
        resolution.typescript_inference_parameter_start,
        resolution.python_property_receiver_start,
        resolution.python_annotation_qualifier_start,
        resolution.python_direct_annotation_qualifier_start,
        resolution.python_wildcard_module_start,
        resolution.python_legacy_annotation_qualifier_start,
        resolution.python_loop_read_start,
        resolution.commonjs_export_import_start,
        resolution.typescript_incomplete_local_export_start,
        resolution.typescript_imported_export_start,
        resolution.typescript_inline_import_type_start,
        resolution.commonjs_argument_import_start,
        resolution.typescript_inline_import_module_start,
        resolution.typescript_namespace_type_start,
        resolution.javascript_wrapped_arrow_read_start,
        resolution.typescript_enum_qualifier_start,
        resolution.javascript_call_object_selector_start,
        resolution.typescript_namespace_local_export_start,
        resolution.python_dataclass_initializer_start,
        resolution.python_assignment_expression_start,
        resolution.typescript_property_selector_start,
        resolution.python_lambda_parameter_start,
        resolution.typescript_keyof_member_start,
        resolution.typescript_conditional_keyof_member_start,
    ]
}

#[derive(Clone, Copy)]
pub(crate) struct StaticBatch<'a> {
    pub(crate) internal: OccurrenceRange<'a>,
    pub(crate) external: OccurrenceRange<'a, ExternalOccurrence>,
    pub(crate) mode: FileModuleUse,
}

pub(crate) const STATIC_BATCHES: usize = 72;

type Replacement<'a, T> = Option<&'a dyn Fn(&T) -> Option<T>>;

/// The `own` rows with those of `base` at the positions `taken`, batch by batch, and where
/// each batch starts then. Rows come with the starts of their batches and the end of the last.
/// Within a batch the rows are joined in the order of their files; the order inside a file
/// stays.
fn joined<T: Clone, const BOUNDS: usize>(
    (own, own_starts): (&OccurrenceRows<T>, &[usize; BOUNDS]),
    (base, base_starts): (&OccurrenceRows<T>, &[usize; BOUNDS]),
    taken: &[Range<usize>],
    unit: impl Fn(&T) -> &rift_core::SourceUnitId,
    replacement: Replacement<'_, T>,
) -> (OccurrenceRows<T>, [usize; BOUNDS]) {
    // Split the borrowed file runs at batch boundaries. Building a second
    // array of every occurrence here held three copies during a comparison.
    let mut batches = vec![Vec::new(); BOUNDS];
    for run in taken {
        let mut start = run.start;
        while start < run.end {
            let next = base_starts.partition_point(|bound| *bound <= start);
            let end = run
                .end
                .min(base_starts.get(next).copied().unwrap_or(run.end));
            batches[next.saturating_sub(1)].push(start..end);
            start = end;
        }
    }
    let mut rows = OccurrenceRows::default();
    let mut starts = [0; BOUNDS];
    for (batch, taken) in batches.into_iter().enumerate() {
        starts[batch] = rows.len();
        let start = own_starts[batch];
        let end = own_starts.get(batch + 1).copied().unwrap_or(start);
        let mut held = own.range(start..end).iter().peekable();
        let mut next = start;
        for run in taken {
            let path = unit(&base[run.start]).key().as_str();
            let first = next;
            while held
                .next_if(|held| unit(held).key().as_str() < path)
                .is_some()
            {
                next += 1;
            }
            rows.append_range(own.range(first..next), None);
            rows.append_range(base.range(run), replacement);
        }
        rows.append_range(own.range(next..end), None);
        rows.seal();
    }
    (rows, starts)
}

/// Where the resolution batches start and end among the static and the external rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BatchBoundaries {
    internal: [usize; STATIC_BATCHES + 1],
    /// The first supplemental, extern alias, value qualifier and late external row.
    external: [usize; 4],
}

impl BatchBoundaries {
    pub(crate) fn order(&self, external: bool, position: usize) -> usize {
        let starts: &[usize] = if external {
            &self.external
        } else {
            &self.internal
        };
        starts.partition_point(|start| *start <= position)
    }
}

impl StaticResolution {
    /// Drops the rows of every file `keep` refuses. Each kept row stays in its batch.
    pub(crate) fn retain_units(&mut self, keep: impl Fn(&rift_core::SourceUnitId) -> bool) {
        #[cfg(test)]
        ANSWERING_ROWS.set(ANSWERING_ROWS.get() + self.occurrences.len() + self.external.len());
        let boundaries = self.batch_boundaries();
        let internal = self.occurrences.retain(|row| keep(row.binding.unit()));
        let external = self.external.retain(|row| keep(row.binding.unit()));
        self.retained_boundaries = Some(BatchBoundaries {
            internal: boundaries.internal.map(|position| internal[position]),
            external: boundaries.external.map(|position| external[position]),
        });
    }

    /// The file directory already names every run to discard.
    pub(crate) fn omit_runs(&mut self, internal: Vec<Range<usize>>, external: Vec<Range<usize>>) {
        let mut bounds = self.batch_boundaries();
        self.occurrences.omit(internal, &mut bounds.internal);
        self.external.omit(external, &mut bounds.external);
        self.retained_boundaries = Some(bounds);
    }

    /// Adds the rows `base` states of the files `units`, at its positions `internal` and
    /// `external`, each to its batch and with the present place of what it names. Their calls
    /// are covered as in `base`.
    pub(crate) fn state_rows_of(
        &mut self,
        base: &Self,
        units: &[rift_core::SourceUnitId],
        (internal, external): (&[Range<usize>], &[Range<usize>]),
    ) {
        let places = std::mem::take(&mut self.places);
        let (own, held) = (self.batch_boundaries(), base.batch_boundaries());
        let place = |row: &StaticOccurrence| places.replacement(row);
        let replacements: Replacement<'_, StaticOccurrence> = if places.units().next().is_some() {
            Some(&place)
        } else {
            None
        };
        let (occurrences, starts) = joined(
            (&self.occurrences, &own.internal),
            (&base.occurrences, &held.internal),
            internal,
            |row| row.binding.unit(),
            replacements,
        );
        let bounds = |boundaries: &BatchBoundaries, end| {
            let [supplemental, alias, qualifier, late] = boundaries.external;
            [0, supplemental, alias, qualifier, late, end]
        };
        let (external, external_starts) = joined(
            (&self.external, &bounds(&own, self.external.len())),
            (&base.external, &bounds(&held, base.external.len())),
            external,
            |row| row.binding.unit(),
            None,
        );
        let [_, supplemental, alias, qualifier, late, _] = external_starts;
        self.occurrences = occurrences;
        self.external = external;
        self.retained_boundaries = Some(BatchBoundaries {
            internal: starts,
            external: [supplemental, alias, qualifier, late],
        });
        for unit in units {
            if let Some(coverage) = base.edge_calls.get(unit) {
                self.edge_calls.insert(unit.clone(), coverage.clone());
            }
        }
    }

    pub(crate) fn batch_boundaries(&self) -> BatchBoundaries {
        if let Some(retained) = self.retained_boundaries {
            return retained;
        }
        let resolution = self;
        let late_external_start = resolution
            .late_external_start
            .unwrap_or(resolution.external.len());
        let supplemental_start = resolution.supplemental_start;
        let (value_qualifier, value_qualifier_external) = resolution
            .python_value_qualifier_start
            .map_or((None, late_external_start), |(internal, external)| {
                (Some(internal), external)
            });
        let (alias, alias_external) = resolution
            .rust_extern_alias_start
            .map_or((None, value_qualifier_external), |(internal, external)| {
                (Some(internal), external)
            });
        let tail_starts = static_tail_starts(resolution, alias, value_qualifier);
        let mut boundaries = [0; STATIC_BATCHES + 1];
        let end = resolution.occurrences.len();
        let scoped_alias = resolution.python_scoped_alias_start.unwrap_or(end);
        let mut next = resolution
            .javascript_returned_local_call_start
            .unwrap_or(scoped_alias);
        boundaries[STATIC_BATCHES] = end;
        boundaries[STATIC_BATCHES - 1] = scoped_alias;
        boundaries[STATIC_BATCHES - 2] = next;
        boundaries[STATIC_BATCHES - 3] = next;
        for (boundary, start) in boundaries[2..STATIC_BATCHES - 3]
            .iter_mut()
            .zip(tail_starts)
            .rev()
        {
            next = start.unwrap_or(next);
            *boundary = next;
        }
        let (internal, external) = supplemental_start.unwrap_or((boundaries[2], alias_external));
        boundaries[1] = internal;
        BatchBoundaries {
            internal: boundaries,
            external: [
                external,
                alias_external,
                value_qualifier_external,
                late_external_start,
            ],
        }
    }

    pub(crate) fn batches(&self) -> [StaticBatch<'_>; STATIC_BATCHES] {
        let resolution = self;
        let BatchBoundaries {
            internal: boundaries,
            external:
                [
                    external,
                    alias_external,
                    value_qualifier_external,
                    late_external_start,
                ],
        } = self.batch_boundaries();
        let mut batches = std::array::from_fn(|index| {
            let rows = resolution
                .occurrences
                .range(boundaries[index]..boundaries[index + 1]);
            StaticBatch {
                internal: rows,
                external: resolution.external.range(0..0),
                mode: match index {
                    10 => FileModuleUse::Specifier,
                    11 | 42 => FileModuleUse::Binding,
                    52 => FileModuleUse::CommonJsExportImport,
                    53 => FileModuleUse::IncompleteLocalExport,
                    54 => FileModuleUse::ImportedExportSelector,
                    55 => FileModuleUse::InlineImportType,
                    56 => FileModuleUse::CommonJsArgumentImport,
                    57 => FileModuleUse::InlineImportModule,
                    _ => FileModuleUse::None,
                },
            }
        });
        for (batch, rows) in [
            (0, 0..external),
            (1, external..alias_external),
            (26, alias_external..value_qualifier_external),
            (43, value_qualifier_external..late_external_start),
            (
                STATIC_BATCHES - 3,
                late_external_start..resolution.external.len(),
            ),
        ] {
            batches[batch].external = resolution.external.range(rows);
        }
        // New ECMAScript references use the capacity left by the earlier stages.
        batches[15..36].rotate_left(11);
        // Preserve the established Rust and ECMAScript order ahead of newer Rust sites.
        batches[10..22].rotate_left(5);
        batches
    }
}

/// The portable kind of a provider contribution edge.
#[must_use]
pub fn edge_kind(kind: rift_core::EdgeKind) -> rift_protocol::read::EdgeKind {
    match kind {
        rift_core::EdgeKind::Reference => rift_protocol::read::EdgeKind::References,
        rift_core::EdgeKind::Definition => rift_protocol::read::EdgeKind::Declares,
        rift_core::EdgeKind::Implementation => rift_protocol::read::EdgeKind::Implements,
        rift_core::EdgeKind::TypeDefinition => rift_protocol::read::EdgeKind::HasType,
        rift_core::EdgeKind::Alias => rift_protocol::read::EdgeKind::Aliases,
    }
}
