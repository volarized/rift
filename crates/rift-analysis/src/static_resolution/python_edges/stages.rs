//! The Python passes that follow the calls, heritage and imports of a file.
//!
//! One file runs all of them in one go, so a record of its lookups covers them all. Their
//! rows join the publication stage by stage: every file's rows of one stage precede every
//! row of the next one.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::vec::IntoIter;

use rift_core::SourceUnitId;
use rift_protocol::read::EdgeKind;

use super::super::{
    DeferredReferences, ExternalOccurrence, File, Index, StaticOccurrence, StaticResolution, Work,
};
use super::PythonImportQualifier;
use super::initializers::{InitializerCalls, InitializerLibrary};
use super::names::{ReassignedLocalRead, SupplementalLocalBinding};
use super::references::{AnnotationModule, PythonNameSites};

/// The stages in the order their rows join a publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::static_resolution) enum PythonStage {
    Names,
    Qualifiers,
    Locals,
    Parameters,
    Reassignments,
    Captures,
    Receivers,
    /// The last stage that takes its turn among the deferred references of other languages.
    Variadics,
    AttrsKeywords,
    QuotedTypes,
    OverloadReads,
    Comprehensions,
    ValueQualifiers,
    PropertyReceivers,
    NestedAnnotations,
    DirectAnnotations,
    WildcardModules,
    LegacyAnnotations,
    /// The legacy annotations among the quoted types, which follow those of every file.
    QuotedLegacyAnnotations,
    LoopReads,
    DataclassKeywords,
    AssignmentExpressions,
    LambdaParameters,
    /// References the selected sources do not answer. Each row takes back one site counted
    /// without a target.
    ExternalReferences,
    ScopedAliases,
}

/// How much one stage of a file adds.
#[derive(Debug, Clone)]
pub(in crate::static_resolution) struct PythonStep {
    stage: PythonStage,
    rows: usize,
    external: usize,
    unresolved: usize,
    omitted: Box<[(EdgeKind, u64)]>,
}

impl PythonStep {
    pub(in crate::static_resolution) fn heap_bytes(&self) -> usize {
        std::mem::size_of_val(self.omitted.as_ref())
    }
}

/// What the stages of one file add and have not added yet.
#[derive(Debug)]
pub(crate) struct PythonPasses {
    unit: SourceUnitId,
    steps: IntoIter<PythonStep>,
    rows: IntoIter<StaticOccurrence>,
    /// The external rows of each step that has any.
    external: IntoIter<Arc<Vec<ExternalOccurrence>>>,
}

impl PythonPasses {
    pub(in crate::static_resolution) fn new(
        unit: SourceUnitId,
        steps: Vec<PythonStep>,
        rows: Vec<StaticOccurrence>,
        external: Vec<Arc<Vec<ExternalOccurrence>>>,
    ) -> Self {
        Self {
            unit,
            steps: steps.into_iter(),
            rows: rows.into_iter(),
            external: external.into_iter(),
        }
    }

    pub(in crate::static_resolution) fn steps(&self) -> &[PythonStep] {
        self.steps.as_slice()
    }

    pub(in crate::static_resolution) fn rows(&self) -> &[StaticOccurrence] {
        self.rows.as_slice()
    }

    pub(in crate::static_resolution) fn external(&self) -> &[Arc<Vec<ExternalOccurrence>>] {
        self.external.as_slice()
    }

    /// The next stage, when it takes its turn among the deferred references.
    pub(in crate::static_resolution) fn queued(&self) -> Option<PythonStage> {
        let next = self.steps.as_slice().first()?.stage;
        (next <= PythonStage::Variadics).then_some(next)
    }
}

/// One deferred reference pass, with what the earlier passes of its file left for it.
enum PythonPass<'source> {
    Names {
        names: Option<PythonNameSites>,
        imports: Vec<PythonImportQualifier<'source>>,
    },
    Qualifiers {
        imports: Vec<PythonImportQualifier<'source>>,
        names: Vec<(rift_syntax::ByteRange, bool)>,
    },
    Locals,
    Parameters(Vec<ReassignedLocalRead<'source>>),
    Reassignments(Vec<ReassignedLocalRead<'source>>),
    Captures,
    Receivers,
    Variadics,
}

impl PythonPass<'_> {
    const fn stage(&self) -> PythonStage {
        match self {
            Self::Names { .. } => PythonStage::Names,
            Self::Qualifiers { .. } => PythonStage::Qualifiers,
            Self::Locals => PythonStage::Locals,
            Self::Parameters(_) => PythonStage::Parameters,
            Self::Reassignments(_) => PythonStage::Reassignments,
            Self::Captures => PythonStage::Captures,
            Self::Receivers => PythonStage::Receivers,
            Self::Variadics => PythonStage::Variadics,
        }
    }
}

/// Collects the rows of one file by stage.
#[derive(Default)]
struct Stages {
    steps: Vec<PythonStep>,
    rows: Vec<StaticOccurrence>,
    external: Vec<Arc<Vec<ExternalOccurrence>>>,
}

impl Stages {
    /// Takes what the passes since the last call left in `apart` as the step of `stage`.
    fn close(&mut self, stage: PythonStage, apart: &mut StaticResolution) {
        let rows = self.rows.len();
        let external = std::mem::take(&mut apart.external).into_unsealed();
        self.rows
            .append(&mut std::mem::take(&mut apart.occurrences).into_unsealed());
        let step = PythonStep {
            stage,
            rows: self.rows.len() - rows,
            external: external.len(),
            unresolved: std::mem::take(&mut apart.unresolved_sites),
            omitted: std::mem::take(&mut apart.omitted).into_iter().collect(),
        };
        if !external.is_empty() {
            self.external.push(Arc::new(external));
        }
        // A deferred reference pass takes its turn even when it adds nothing.
        let empty =
            step.rows == 0 && step.external == 0 && step.unresolved == 0 && step.omitted.is_empty();
        if stage <= PythonStage::Variadics || !empty {
            self.steps.push(step);
        }
    }
}

impl<'source> Index<'source> {
    /// Runs every pass of `file` after the ones that gave `primary`. `None` when none of them
    /// adds anything.
    pub(in crate::static_resolution) fn python_passes(
        &self,
        file: &File<'source>,
        names: Option<PythonNameSites>,
        imports: Vec<PythonImportQualifier<'source>>,
        work: &mut Work,
        primary: &mut StaticResolution,
    ) -> Option<PythonPasses> {
        let mut stages = Stages::default();
        let mut apart = StaticResolution::default();
        let mut next = (names.is_some()
            || !imports.is_empty()
            || file.has_python_local_reads()
            || file.python_after_local_pass().is_some())
        .then_some(PythonPass::Names { names, imports });
        while let Some(pass) = next {
            let stage = pass.stage();
            next = self.python_pass(file, pass, work, &mut apart);
            stages.close(stage, &mut apart);
        }
        self.python_late_passes(file, primary, work, &mut stages, &mut apart);
        (!stages.steps.is_empty()).then(|| {
            PythonPasses::new(
                file.document.placement.unit().clone(),
                stages.steps,
                stages.rows,
                stages.external,
            )
        })
    }

    /// Runs one deferred reference pass and returns the next one the file has sites for.
    fn python_pass(
        &self,
        file: &File<'source>,
        pass: PythonPass<'source>,
        work: &mut Work,
        apart: &mut StaticResolution,
    ) -> Option<PythonPass<'source>> {
        match pass {
            PythonPass::Names { names, imports } => {
                let names = names.map_or_else(Vec::new, |sites| {
                    self.python_name_references(file, sites, work, apart)
                });
                (!names.is_empty() || !imports.is_empty())
                    .then_some(PythonPass::Qualifiers { imports, names })
                    .or_else(|| file.python_local_pass())
            }
            PythonPass::Qualifiers { imports, names } => {
                self.python_module_qualifiers(file, imports, names, work, apart);
                file.python_local_pass()
            }
            PythonPass::Locals => {
                let reassigned = self.python_local_reads(file, work, apart, false);
                if file.python_parameters.values().any(Option::is_some) {
                    Some(PythonPass::Parameters(reassigned))
                } else {
                    file.python_reassignment_pass(reassigned)
                }
            }
            PythonPass::Parameters(reassigned) => {
                let _ = self.python_local_reads(file, work, apart, true);
                file.python_reassignment_pass(reassigned)
            }
            PythonPass::Reassignments(reassigned) => {
                self.python_reassigned_local_reads(file, reassigned, work, apart);
                file.python_after_local_pass()
            }
            PythonPass::Captures => {
                self.python_captured_local_reads(file, work, apart);
                file.python_after_captures_pass()
            }
            PythonPass::Receivers => {
                self.python_receiver_reads(file, work, apart);
                file.python_variadic_pass()
            }
            PythonPass::Variadics => {
                self.python_variadic_reads(file, work, apart);
                None
            }
        }
    }

    /// Runs the passes after the deferred references, in the order of their stages.
    fn python_late_passes(
        &self,
        file: &File<'source>,
        primary: &mut StaticResolution,
        work: &mut Work,
        stages: &mut Stages,
        apart: &mut StaticResolution,
    ) {
        let calls = InitializerCalls::capture(file, primary);
        let keywords = |library, work: &mut Work, apart: &mut StaticResolution| {
            if let Some(calls) = &calls {
                self.python_initializer_keywords(file, calls, library, work, apart);
            }
        };
        keywords(InitializerLibrary::Attrs, work, apart);
        stages.close(PythonStage::AttrsKeywords, apart);
        let quoted = stages.rows.len();
        self.python_quoted_type_references(file, work, apart);
        stages.close(PythonStage::QuotedTypes, apart);
        let quoted = quoted..stages.rows.len();
        self.python_overload_parameter_reads(file, work, apart);
        stages.close(PythonStage::OverloadReads, apart);
        self.python_comprehension_reads(file, work, apart);
        stages.close(PythonStage::Comprehensions, apart);
        // The qualifier pass set these aside.
        let mut classes = std::mem::take(&mut apart.deferred_python_class_qualifiers);
        apart.occurrences.append(&mut classes);
        let mut imports = std::mem::take(&mut apart.deferred_python_import_qualifiers);
        apart.external.append(&mut imports);
        stages.close(PythonStage::ValueQualifiers, apart);
        self.python_property_receiver_reads(file, work, apart);
        stages.close(PythonStage::PropertyReceivers, apart);
        self.python_annotation_module_reads(file, AnnotationModule::Nested, work, apart);
        stages.close(PythonStage::NestedAnnotations, apart);
        self.python_annotation_module_reads(file, AnnotationModule::Direct, work, apart);
        stages.close(PythonStage::DirectAnnotations, apart);
        self.python_wildcard_modules(file, work, apart);
        stages.close(PythonStage::WildcardModules, apart);
        let mut added = BTreeSet::new();
        let known = primary.occurrences.unsealed();
        self.python_legacy_annotation_reads(file, known, &mut added, work, apart);
        stages.close(PythonStage::LegacyAnnotations, apart);
        let known = &stages.rows[quoted];
        self.python_legacy_annotation_reads(file, known, &mut added, work, apart);
        stages.close(PythonStage::QuotedLegacyAnnotations, apart);
        self.python_supplemental_local_reads(file, SupplementalLocalBinding::Loop, work, apart);
        stages.close(PythonStage::LoopReads, apart);
        keywords(InitializerLibrary::Dataclasses, work, apart);
        stages.close(PythonStage::DataclassKeywords, apart);
        let assigned = SupplementalLocalBinding::AssignmentExpression;
        self.python_supplemental_local_reads(file, assigned, work, apart);
        stages.close(PythonStage::AssignmentExpressions, apart);
        let lambda = SupplementalLocalBinding::LambdaParameter;
        self.python_supplemental_local_reads(file, lambda, work, apart);
        stages.close(PythonStage::LambdaParameters, apart);
        let references = primary.external_references.remove(file.document.path);
        for reference in references.into_iter().flatten() {
            work.charge();
            self.resolve_external_reference(file, &reference, work, apart);
        }
        stages.close(PythonStage::ExternalReferences, apart);
        let aliases = SupplementalLocalBinding::ScopedAlias;
        self.python_supplemental_local_reads(file, aliases, work, apart);
        stages.close(PythonStage::ScopedAliases, apart);
    }
}

impl<'source> File<'source> {
    fn python_local_pass(&self) -> Option<PythonPass<'source>> {
        self.has_python_local_reads()
            .then_some(PythonPass::Locals)
            .or_else(|| self.python_after_local_pass())
    }

    fn python_reassignment_pass(
        &self,
        reassigned: Vec<ReassignedLocalRead<'source>>,
    ) -> Option<PythonPass<'source>> {
        (!reassigned.is_empty())
            .then_some(PythonPass::Reassignments(reassigned))
            .or_else(|| self.python_after_local_pass())
    }

    fn python_after_local_pass(&self) -> Option<PythonPass<'source>> {
        (!self.facts.python_captured_local_reads().is_empty())
            .then_some(PythonPass::Captures)
            .or_else(|| self.python_after_captures_pass())
    }

    fn python_after_captures_pass(&self) -> Option<PythonPass<'source>> {
        self.facts
            .python_receiver_reads()
            .iter()
            .any(|(_, name)| matches!(self.python_parameters.get(name), Some(Some(_))))
            .then_some(PythonPass::Receivers)
            .or_else(|| self.python_variadic_pass())
    }

    fn python_variadic_pass(&self) -> Option<PythonPass<'source>> {
        self.facts
            .python_variadic_reads()
            .iter()
            .any(|(_, name)| matches!(self.python_parameters.get(name), Some(Some(_))))
            .then_some(PythonPass::Variadics)
    }
}

impl StaticResolution {
    /// Adds the next step of `passes` and returns them while another one waits its turn.
    /// Afterwards they are held for the later stages.
    pub(in crate::static_resolution) fn append_queued_python_step(
        &mut self,
        file: &File<'_>,
        mut passes: PythonPasses,
    ) -> Option<DeferredReferences> {
        if let Some(stage) = passes.queued() {
            self.append_python_step(&mut passes, stage);
        }
        self.queue_or_hold_python(file, passes)
    }

    /// Returns `passes` while a step waits its turn, and otherwise holds them for the later
    /// stages.
    pub(in crate::static_resolution) fn queue_or_hold_python(
        &mut self,
        file: &File<'_>,
        passes: PythonPasses,
    ) -> Option<DeferredReferences> {
        if passes.queued().is_some() {
            return Some(DeferredReferences::Python(passes));
        }
        if !passes.steps().is_empty() {
            self.python_passes
                .insert(file.document.path.clone(), passes);
        }
        None
    }

    /// Adds what every file has for `stage`, in path order. Returns the first internal and
    /// external row, when there is any.
    pub(in crate::static_resolution) fn append_python_stage(
        &mut self,
        stage: PythonStage,
    ) -> Option<(usize, usize)> {
        let start = (self.occurrences.len(), self.external.len());
        let mut held = std::mem::take(&mut self.python_passes);
        for passes in held.values_mut() {
            self.append_python_step(passes, stage);
        }
        self.python_passes = held;
        (start != (self.occurrences.len(), self.external.len())).then_some(start)
    }

    /// The same for a stage without external rows.
    pub(in crate::static_resolution) fn append_python_rows(
        &mut self,
        stage: PythonStage,
    ) -> Option<usize> {
        self.append_python_stage(stage).map(|(start, _)| start)
    }

    pub(in crate::static_resolution) fn append_python_step(
        &mut self,
        passes: &mut PythonPasses,
        stage: PythonStage,
    ) {
        if passes
            .steps()
            .first()
            .is_none_or(|next| next.stage != stage)
        {
            return;
        }
        let Some(step) = passes.steps.next() else {
            return;
        };
        self.occurrences
            .extend(passes.rows.by_ref().take(step.rows));
        if step.external > 0
            && let Some(rows) = passes.external.next()
        {
            self.external.append_shared(&rows);
        }
        if stage == PythonStage::ExternalReferences {
            self.unresolved_sites = self.unresolved_sites.saturating_sub(step.external);
        }
        if let Some(coverage) = self.edge_calls.get_mut(&passes.unit) {
            for &(kind, count) in &step.omitted {
                coverage.add_omission(kind, count);
            }
        }
        self.add_file_counts(step.omitted, 0, step.unresolved);
    }
}
