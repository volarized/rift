//! The JavaScript and TypeScript passes that follow the calls, heritage and imports of a file.
//!
//! One file runs all of them in one go, so a record of its lookups covers them all. Their
//! rows join the publication stage by stage: every file's rows of one stage precede every
//! row of the next one.

use std::sync::Arc;
use std::vec::IntoIter;

use rift_syntax::ShippedLanguage;

use super::javascript_parameters::{ParameterReads, ScopedParameterReads};
use super::typescript_property_selectors::KeyofMemberCache;
use super::{
    DeferredReferences, ExternalOccurrence, File, Index, StaticOccurrence, StaticResolution, Work,
};

/// The stages in the order the passes of one file run.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(super) enum EcmaScriptStage {
    Parameters,
    MethodParameters,
    ModuleSpecifiers,
    ModuleQualifiers,
    /// The last stage that takes its turn among the deferred references. Its rows wait for
    /// those of the same class in every other file.
    ScopedParameters(ScopedParameterReads),
    LiteralContainment,
    ScopedLexical,
    UnionProperties,
    AliasCalls,
    AssignedMembers,
    LocalExports,
    CommonJsExportImports,
    IncompleteLocalExports,
    ImportedExportSelectors,
    InlineImportTypes,
    CommonJsArgumentImports,
    InlineImportModules,
    NamespaceTypeUses,
    WrappedArrowReads,
    EnumQualifiers,
    CallObjectSelectors,
    NamespaceLocalExports,
    PropertySelectors,
    KeyofMembers,
    ConditionalKeyofMembers,
    ReturnedLocalCalls,
}

impl EcmaScriptStage {
    const fn takes_turn(self) -> bool {
        matches!(
            self,
            Self::Parameters
                | Self::MethodParameters
                | Self::ModuleSpecifiers
                | Self::ModuleQualifiers
                | Self::ScopedParameters(_)
        )
    }
}

/// How many rows one stage of a file adds.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EcmaScriptStep {
    stage: EcmaScriptStage,
    rows: usize,
}

/// What the stages of one file add and have not added yet.
#[derive(Debug)]
pub(crate) struct EcmaScriptPasses {
    steps: IntoIter<EcmaScriptStep>,
    rows: IntoIter<StaticOccurrence>,
    /// References the selected sources do not answer. They join after the `keyof` members.
    external: Arc<Vec<ExternalOccurrence>>,
}

impl EcmaScriptPasses {
    pub(super) fn new(
        steps: Vec<EcmaScriptStep>,
        rows: Vec<StaticOccurrence>,
        external: Arc<Vec<ExternalOccurrence>>,
    ) -> Self {
        Self {
            steps: steps.into_iter(),
            rows: rows.into_iter(),
            external,
        }
    }

    pub(super) fn steps(&self) -> &[EcmaScriptStep] {
        self.steps.as_slice()
    }

    pub(super) fn rows(&self) -> &[StaticOccurrence] {
        self.rows.as_slice()
    }

    pub(super) fn external(&self) -> &Arc<Vec<ExternalOccurrence>> {
        &self.external
    }

    /// The next stage, when it takes its turn among the deferred references.
    pub(super) fn queued(&self) -> Option<EcmaScriptStage> {
        let next = self.steps.as_slice().first()?.stage;
        next.takes_turn().then_some(next)
    }

    /// Whether every stage has joined.
    pub(super) fn joined(&self) -> bool {
        self.steps.as_slice().is_empty()
            && self.rows.as_slice().is_empty()
            && self.external.is_empty()
    }

    /// The rows of `stage`, when it is the next one.
    fn next_rows(&mut self, stage: EcmaScriptStage) -> impl Iterator<Item = StaticOccurrence> {
        let next = self.steps.as_slice().first().copied();
        let rows = next
            .filter(|next| next.stage == stage)
            .map(|step| step.rows);
        if rows.is_some() {
            self.steps.next();
        }
        self.rows.by_ref().take(rows.unwrap_or_default())
    }
}

/// Whether `steps` are the steps of one file that adds `rows` rows after its primary ones.
pub(super) fn valid_steps(steps: &[EcmaScriptStep], rows: usize) -> bool {
    steps.is_sorted_by(|left, right| left.stage < right.stage)
        && steps
            .iter()
            .try_fold(0_usize, |total, step| total.checked_add(step.rows))
            == Some(rows)
}

/// Collects the rows of one file by stage.
#[derive(Default)]
struct Stages {
    steps: Vec<EcmaScriptStep>,
    rows: Vec<StaticOccurrence>,
}

impl Stages {
    fn add(&mut self, stage: EcmaScriptStage, mut rows: Vec<StaticOccurrence>) {
        // A deferred reference pass takes its turn even when it adds nothing.
        if stage.takes_turn() || !rows.is_empty() {
            self.steps.push(EcmaScriptStep {
                stage,
                rows: rows.len(),
            });
        }
        self.rows.append(&mut rows);
    }

    /// Takes the rows the passes since the last call left in `result` as those of `stage`.
    fn close(&mut self, stage: EcmaScriptStage, result: &mut StaticResolution) {
        self.add(
            stage,
            std::mem::take(&mut result.occurrences).into_unsealed(),
        );
    }
}

impl<'source> Index<'source> {
    /// Runs every pass of `file` after the ones that gave `result`. The rows are returned by
    /// stage; the counts and the call coverage in `result` include them. `None` when no pass
    /// adds a row or takes a turn.
    pub(super) fn ecmascript_passes(
        &self,
        file: &File<'source>,
        mut reads: ParameterReads,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> Option<EcmaScriptPasses> {
        let primary = std::mem::take(&mut result.occurrences);
        let external = result.external.len();
        let mut stages = Stages::default();
        let mut next = self
            .takes_ecmascript_turn(file, &reads)
            .then_some(EcmaScriptStage::Parameters);
        while let Some(stage) = next {
            next = self.ecmascript_turn(file, stage, &mut reads, work, result);
            stages.close(stage, result);
        }
        for (stage, rows) in [
            (
                EcmaScriptStage::LiteralContainment,
                &mut result.deferred_literal_containment,
            ),
            (
                EcmaScriptStage::ScopedLexical,
                &mut result.deferred_scoped_javascript_lexical,
            ),
            (
                EcmaScriptStage::UnionProperties,
                &mut result.deferred_typescript_union_properties,
            ),
        ] {
            stages.add(stage, std::mem::take(rows));
        }
        self.ecmascript_late_passes(file, work, &mut stages, result);
        result.occurrences = primary;
        let external = result.external.split_tail(external);
        (!stages.steps.is_empty() || !external.is_empty())
            .then(|| EcmaScriptPasses::new(stages.steps, stages.rows, Arc::new(external)))
    }

    /// Whether `file` has sites for a deferred reference pass.
    fn takes_ecmascript_turn(&self, file: &File<'source>, reads: &ParameterReads) -> bool {
        self.javascript_has_file_module(file)
            || !reads.functions.is_empty()
            || !reads.methods.is_empty()
            || file.scoped_parameter_pass_without_file_module().is_some()
    }

    /// Runs one deferred reference pass and returns the next one the file has sites for.
    fn ecmascript_turn(
        &self,
        file: &File<'source>,
        stage: EcmaScriptStage,
        reads: &mut ParameterReads,
        work: &mut Work,
        result: &mut StaticResolution,
    ) -> Option<EcmaScriptStage> {
        match stage {
            EcmaScriptStage::Parameters => {
                let sites = std::mem::take(&mut reads.functions);
                let parameters = &file.ecmascript_parameters;
                self.ecmascript_parameter_reads(file, sites, parameters, work, result);
                if reads.methods.is_empty() {
                    self.ecmascript_stage_after_parameters(file)
                } else {
                    Some(EcmaScriptStage::MethodParameters)
                }
            }
            EcmaScriptStage::MethodParameters => {
                let sites = std::mem::take(&mut reads.methods);
                let parameters = &file.typescript_method_parameters;
                self.ecmascript_parameter_reads(file, sites, parameters, work, result);
                self.ecmascript_stage_after_parameters(file)
            }
            EcmaScriptStage::ModuleSpecifiers => {
                self.javascript_module_specifiers(file, work, result);
                Some(EcmaScriptStage::ModuleQualifiers)
            }
            EcmaScriptStage::ModuleQualifiers => {
                self.javascript_module_qualifiers(file, work, result);
                file.scoped_parameter_pass(None)
                    .map(EcmaScriptStage::ScopedParameters)
            }
            EcmaScriptStage::ScopedParameters(class) => {
                self.ecmascript_scoped_parameter_reads(file, class, work, result);
                file.scoped_parameter_pass(Some(class))
                    .map(EcmaScriptStage::ScopedParameters)
            }
            _ => None,
        }
    }

    fn ecmascript_stage_after_parameters(&self, file: &File<'source>) -> Option<EcmaScriptStage> {
        if self.javascript_has_file_module(file) {
            return Some(EcmaScriptStage::ModuleSpecifiers);
        }
        file.scoped_parameter_pass_without_file_module()
            .map(EcmaScriptStage::ScopedParameters)
    }

    /// Runs the passes after the deferred references, in the order of their stages.
    fn ecmascript_late_passes(
        &self,
        file: &File<'source>,
        work: &mut Work,
        stages: &mut Stages,
        result: &mut StaticResolution,
    ) {
        self.javascript_lexical_alias_calls(file, work, result);
        stages.close(EcmaScriptStage::AliasCalls, result);
        self.javascript_assigned_members(file, work, result);
        stages.close(EcmaScriptStage::AssignedMembers, result);
        self.typescript_local_exports(file, work, result);
        stages.close(EcmaScriptStage::LocalExports, result);
        self.commonjs_export_imports(file, work, result);
        stages.close(EcmaScriptStage::CommonJsExportImports, result);
        self.incomplete_typescript_local_exports(file, work, result);
        stages.close(EcmaScriptStage::IncompleteLocalExports, result);
        self.typescript_imported_export_selectors(file, work, result);
        stages.close(EcmaScriptStage::ImportedExportSelectors, result);
        let modules = self.typescript_inline_import_types(file, work, result);
        stages.close(EcmaScriptStage::InlineImportTypes, result);
        self.commonjs_argument_imports(file, work, result);
        stages.close(EcmaScriptStage::CommonJsArgumentImports, result);
        stages.add(EcmaScriptStage::InlineImportModules, modules);
        self.typescript_namespace_type_uses(file, work, result);
        stages.close(EcmaScriptStage::NamespaceTypeUses, result);
        self.javascript_wrapped_arrow_reads(file, work, result);
        stages.close(EcmaScriptStage::WrappedArrowReads, result);
        self.typescript_enum_qualifiers(file, work, result);
        stages.close(EcmaScriptStage::EnumQualifiers, result);
        self.javascript_call_object_selectors(file, work, result);
        stages.close(EcmaScriptStage::CallObjectSelectors, result);
        self.typescript_namespace_local_exports(file, work, result);
        stages.close(EcmaScriptStage::NamespaceLocalExports, result);
        let keyof = self.typescript_property_selectors(file, work, result);
        stages.close(EcmaScriptStage::PropertySelectors, result);
        let mut members = KeyofMemberCache::new();
        self.typescript_keyof_members(file, keyof.parameters, &mut members, work, result);
        stages.close(EcmaScriptStage::KeyofMembers, result);
        self.typescript_keyof_members(file, keyof.conditional, &mut members, work, result);
        stages.close(EcmaScriptStage::ConditionalKeyofMembers, result);
        let references = result.external_references.remove(file.document.path);
        for reference in references.into_iter().flatten() {
            work.charge();
            self.resolve_external_reference(file, &reference, work, result);
        }
        self.javascript_returned_local_calls(file, work, result);
        stages.close(EcmaScriptStage::ReturnedLocalCalls, result);
    }
}

impl StaticResolution {
    /// Adds the next step of `passes` and returns them while another one waits its turn.
    /// Afterwards they are held for the later stages.
    pub(super) fn append_ecmascript_turn(
        &mut self,
        file: &File<'_>,
        mut passes: EcmaScriptPasses,
    ) -> Option<DeferredReferences> {
        let position = self.occurrences.len();
        match passes.queued() {
            Some(stage @ EcmaScriptStage::ScopedParameters(class)) => {
                let rows = passes.next_rows(stage);
                self.scoped_parameter_rows(class).extend(rows);
            }
            Some(stage) => {
                match stage {
                    EcmaScriptStage::ModuleSpecifiers => {
                        self.file_module_start.get_or_insert(position);
                    }
                    EcmaScriptStage::ModuleQualifiers => {
                        self.file_module_qualifier_start.get_or_insert(position);
                    }
                    _ => {}
                }
                self.occurrences.extend(passes.next_rows(stage));
            }
            None => {}
        }
        self.queue_or_hold_ecmascript(file, passes)
    }

    /// Returns `passes` while a step waits its turn, and otherwise holds them for the later
    /// stages.
    pub(super) fn queue_or_hold_ecmascript(
        &mut self,
        file: &File<'_>,
        passes: EcmaScriptPasses,
    ) -> Option<DeferredReferences> {
        if passes.queued().is_some() {
            return Some(DeferredReferences::EcmaScript(passes));
        }
        if !passes.joined() {
            self.ecmascript_passes
                .insert(file.document.path.clone(), passes);
        }
        None
    }

    /// Adds what every file has for `stage`, in path order. Returns the position of the
    /// first row, when there is any.
    pub(super) fn append_ecmascript_stage(&mut self, stage: EcmaScriptStage) -> Option<usize> {
        let start = self.occurrences.len();
        for passes in self.ecmascript_passes.values_mut() {
            self.occurrences.extend(passes.next_rows(stage));
        }
        (self.occurrences.len() != start).then_some(start)
    }

    /// Adds the external rows of one file. Each takes back a site counted without a target,
    /// which the counts of the file include already.
    pub(super) fn append_ecmascript_external(&mut self, passes: &mut EcmaScriptPasses) {
        self.external
            .append_shared(&std::mem::take(&mut passes.external));
    }

    /// Whether the passes after the ordinary ones can answer calls of `file`.
    pub(super) fn answers_late_calls(&self, file: &File<'_>) -> bool {
        let facts = file.document.facts;
        file.language.is_some_and(ShippedLanguage::is_ecmascript)
            && !facts.has_errors()
            && facts.left_out_declaration_count() == 0
            && self
                .edge_calls
                .get(file.document.placement.unit())
                .is_some_and(|coverage| !coverage.unavailable)
    }
}
