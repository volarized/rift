//! The Rust passes that follow the calls, imports and deferred references of a file.
//!
//! One file runs all of them in one go, so one record of its lookups covers them all. Their
//! rows join the publication stage by stage: every file's rows of one stage precede every
//! row of the next one.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use rift_core::SourceUnitId;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;
use rift_syntax::{ByteRange, ShippedLanguage, StaticCall, StaticReference};

use super::super::occurrence_rows::{PRIMARY_ROWS_HEADER, PrimaryRows, hidden_usage_charge};
use super::super::replay::lookups::{Cell, Row, Table, TableName};
use super::super::replay::{MovedTarget, following_rows, unobserved};
use super::super::{ExternalOccurrence, File, Index, StaticResolution, Target, Work};
use super::path_cells;
use crate::analyzer::module::RustConfigurations;

/// The stages in the order their rows join a publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::static_resolution) enum RustStage {
    /// External rows of this stage and argument values join together.
    ExternAliases,
    Receivers,
    Generics,
    LibraryRoot,
    CratePaths,
    CrateVisibility,
    ArgumentValues,
    ImportQualifiers,
    Shorthand,
    CrateContexts,
    ParentModules,
}

/// What the earlier passes of a file leave for the late ones.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::static_resolution) struct RustLateInputs {
    /// Call sites without a target, in a file with authored extern bindings.
    pub(in crate::static_resolution) extern_candidates: Vec<StaticCall>,
    /// Parent module sites the qualified calls resolved already.
    pub(in crate::static_resolution) call_parent_sites: BTreeSet<ByteRange>,
    /// References no selected source answers.
    pub(in crate::static_resolution) external_references: Vec<StaticReference>,
}

impl RustLateInputs {
    /// Takes the inputs of `file` out of `resolution`.
    pub(in crate::static_resolution) fn take(
        file: &File<'_>,
        resolution: &mut StaticResolution,
    ) -> Self {
        let unit = file.document.placement.unit();
        let candidates = resolution.rust_extern_candidates.remove(unit);
        let sites = resolution.rust_call_parent_sites.remove(unit);
        let references = resolution.external_references.remove(file.document.path);
        Self {
            extern_candidates: candidates.unwrap_or_default(),
            call_parent_sites: sites.unwrap_or_default(),
            external_references: references.unwrap_or_default(),
        }
    }

    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        std::mem::size_of_val(self.extern_candidates.as_slice())
            .saturating_add(std::mem::size_of_val(self.external_references.as_slice()))
            .saturating_add(
                self.call_parent_sites
                    .len()
                    .saturating_mul(2 * std::mem::size_of::<ByteRange>()),
            )
    }
}

/// What the late passes of one file add.
#[derive(Debug)]
pub(in crate::static_resolution) struct RustLate {
    unit: SourceUnitId,
    /// The stages with rows, in their order.
    rows: Vec<(RustStage, PrimaryRows)>,
    external: Arc<Vec<ExternalOccurrence>>,
    /// Call sites the extern bindings gave a target after they were counted without one.
    recovered: BTreeSet<ByteRange>,
    pattern_locals: BTreeSet<SymbolAddress>,
    omitted: BTreeMap<EdgeKind, u64>,
    unresolved_sites: usize,
    limited: bool,
    used: usize,
    bytes: usize,
}

impl RustLate {
    pub(in crate::static_resolution) const fn work(&self) -> usize {
        self.used
    }

    /// These results with the present places of the declarations that `moved`; `None` when
    /// no row names one.
    pub(in crate::static_resolution) fn following(
        &self,
        moved: &[MovedTarget<'_>],
    ) -> Option<Self> {
        let mut follows = false;
        let mut rows = Vec::with_capacity(self.rows.len());
        for (stage, held) in &self.rows {
            let following = following_rows(held, moved);
            follows |= following.is_some();
            rows.push((*stage, following.unwrap_or_else(|| Arc::clone(held))));
        }
        follows.then(|| Self {
            unit: self.unit.clone(),
            rows,
            external: std::sync::Arc::clone(&self.external),
            recovered: self.recovered.clone(),
            pattern_locals: self.pattern_locals.clone(),
            omitted: self.omitted.clone(),
            unresolved_sites: self.unresolved_sites,
            limited: self.limited,
            used: self.used,
            bytes: self.bytes,
        })
    }

    /// The bytes held beside the usage rows, which every publication holds itself.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes
    }

    fn measure(&self) -> usize {
        let rows = self.rows.iter().fold(
            std::mem::size_of_val(self.rows.as_slice()),
            |bytes, (_, rows)| {
                bytes
                    .saturating_add(PRIMARY_ROWS_HEADER)
                    .saturating_add(hidden_usage_charge(rows).1)
            },
        );
        let patterns = self.pattern_locals.iter().fold(0_usize, |bytes, local| {
            bytes
                .saturating_add(local.as_str().len())
                .saturating_add(std::mem::size_of::<SymbolAddress>())
        });
        std::mem::size_of::<Self>()
            .saturating_add(rows)
            .saturating_add(std::mem::size_of_val(self.external.as_slice()))
            .saturating_add(patterns)
            .saturating_add(
                self.recovered
                    .len()
                    .saturating_mul(2 * std::mem::size_of::<ByteRange>()),
            )
            .saturating_add(
                self.omitted
                    .len()
                    .saturating_mul(2 * std::mem::size_of::<(EdgeKind, u64)>()),
            )
    }

    fn rows(&self, stage: RustStage) -> Option<&PrimaryRows> {
        let mut rows = self.rows.iter();
        rows.find_map(|(held, rows)| (*held == stage).then_some(rows))
    }

    /// Adds the counts of these passes. The sites that got a target leave them first.
    fn count_into(&self, resolution: &mut StaticResolution) {
        if self.limited {
            resolution.note_limited_rust();
        }
        let mut coverage = resolution.edge_calls.get_mut(&self.unit);
        let recovered = self.recovered.len();
        if recovered != 0 {
            if let Some(coverage) = &mut coverage {
                coverage
                    .unresolved
                    .retain(|range| !self.recovered.contains(range));
                coverage.recover(EdgeKind::Calls, recovered);
            }
            if let Some(remaining) = resolution.omitted.get_mut(&EdgeKind::Calls) {
                let recovered = u64::try_from(recovered).unwrap_or(u64::MAX);
                *remaining = remaining.saturating_sub(recovered);
                if *remaining == 0 {
                    resolution.omitted.remove(&EdgeKind::Calls);
                }
            }
            resolution.unresolved_sites = resolution.unresolved_sites.saturating_sub(recovered);
        }
        for (&kind, &count) in &self.omitted {
            if let Some(coverage) = &mut coverage {
                coverage.add_omission(kind, count);
            }
            let total = resolution.omitted.entry(kind).or_default();
            *total = total.saturating_add(count);
        }
        resolution.unresolved_sites += self.unresolved_sites;
        resolution
            .rust_pattern_locals
            .extend(self.pattern_locals.iter().cloned());
    }
}

/// Collects the rows of one file by stage.
#[derive(Default)]
struct Stages(Vec<(RustStage, PrimaryRows)>);

impl Stages {
    /// Takes the rows the passes since the last call left in `apart` as those of `stage`.
    fn close(&mut self, stage: RustStage, apart: &mut StaticResolution) {
        let rows = apart.occurrences.take_unsealed();
        if !rows.is_empty() {
            self.0.push((stage, Arc::new(rows)));
        }
    }
}

/// The first root of each crate in file order.
pub(in crate::static_resolution) type RustLibraryRoot<'source> = Table<String, Root<'source>>;

/// Only a change of file or module changes this answer. A step using the
/// declaration also asks the graph for it at its current position.
#[derive(Debug)]
pub(in crate::static_resolution) struct Root<'source>(Target<'source>);

impl Row for Root<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::text(self.0.file.path.as_str()));
        path_cells(self.0.file.placement.module_path(), cells);
    }
}

impl<'source> Index<'source> {
    /// Preparing the table reads every crate key. A step asks only about its own crate.
    pub(in crate::static_resolution) fn rust_library_root(&self) -> &RustLibraryRoot<'source> {
        self.rust_library_root.get_or_init(|| {
            unobserved(|| {
                let mut roots = Table::new(TableName::LibraryRoot);
                for file in self.files.0.values() {
                    let Some(symbol) = file.library_root() else {
                        continue;
                    };
                    let Some(name) = self.rust_root_key(
                        file.document.path.as_str(),
                        file.document.placement.module_path(),
                        None,
                    ) else {
                        continue;
                    };
                    roots.entry(name.to_owned()).or_insert(Root(Target {
                        file: file.document,
                        symbol,
                    }));
                }
                roots
            })
        })
    }

    pub(super) fn rust_root_key<'a>(
        &'a self,
        path: &str,
        visible: &'a [String],
        context: Option<usize>,
    ) -> Option<&'a str> {
        let key = self
            .rust()
            .crate_keys
            .get(path)
            .and_then(|keys| keys.get(context.map_or(0, |n| n + 1)))
            .or_else(|| visible.first())?;
        Some(key.strip_suffix(super::test_build::TEST).unwrap_or(key))
    }

    /// The same for a step, which lists that it asked.
    pub(super) fn rust_library_root_target(&self, file: &File<'source>) -> Option<Target<'source>> {
        if let Some(symbol) = file.library_root() {
            return Some(Target {
                file: file.document,
                symbol,
            });
        }
        let name = self
            .rust_root_key(
                file.document.path.as_str(),
                file.document.placement.module_path(),
                file.rust_crate_context,
            )?
            .to_owned();
        self.rust_library_root().get(&name).map(|root| root.0)
    }

    /// The files whose late Rust passes this publication runs or repeats.
    pub(in crate::static_resolution) fn rust_late_files(
        &self,
    ) -> impl Iterator<Item = &File<'source>> {
        self.resolution_files()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
    }

    /// Runs every late pass of `file`, which read the index and `inputs` alone.
    pub(in crate::static_resolution) fn rust_late(
        &self,
        file: &File<'source>,
        inputs: &RustLateInputs,
        configurations: &OnceLock<RustConfigurations<'source>>,
    ) -> RustLate {
        let work = &mut Work::new();
        let apart = &mut StaticResolution::default();
        let mut stages = Stages::default();
        let recovered = self.rust_extern_aliases(file, &inputs.extern_candidates, work, apart);
        stages.close(RustStage::ExternAliases, apart);
        self.rust_receivers(file, work, apart);
        stages.close(RustStage::Receivers, apart);
        self.rust_generic_uses(file, work, apart);
        stages.close(RustStage::Generics, apart);
        self.rust_library_root_items(file, work, apart);
        stages.close(RustStage::LibraryRoot, apart);
        self.rust_crate_references(file, file.facts.rust_crate_paths(), work, apart);
        stages.close(RustStage::CratePaths, apart);
        self.rust_crate_references(file, file.facts.rust_crate_visibility(), work, apart);
        stages.close(RustStage::CrateVisibility, apart);
        self.rust_argument_values(file, work, apart);
        stages.close(RustStage::ArgumentValues, apart);
        self.rust_import_qualifier_reads(file, work, apart);
        stages.close(RustStage::ImportQualifiers, apart);
        if file.rust_shorthand {
            self.rust_local_bindings(file, true, work, apart);
        }
        stages.close(RustStage::Shorthand, apart);
        self.rust_crate_context_calls(file, configurations, work, apart);
        stages.close(RustStage::CrateContexts, apart);
        self.rust_parent_modules(file, &inputs.call_parent_sites, work, apart);
        stages.close(RustStage::ParentModules, apart);
        // These add no Rust row; they count the names another package declares.
        for reference in &inputs.external_references {
            work.charge();
            self.resolve_external_reference(file, reference, work, apart);
        }
        let mut late = RustLate {
            unit: file.document.placement.unit().clone(),
            rows: stages.0,
            external: Arc::new(apart.external.take_unsealed()),
            recovered,
            pattern_locals: std::mem::take(&mut apart.rust_pattern_locals),
            omitted: std::mem::take(&mut apart.omitted),
            unresolved_sites: apart.unresolved_sites,
            limited: apart.limited,
            used: work.used,
            bytes: 0,
        };
        late.bytes = late.measure();
        late
    }
}

impl StaticResolution {
    /// Adds the rows of one stage, file by file, and answers where they start.
    fn append_rust_stage(&mut self, late: &[Arc<RustLate>], stage: RustStage) -> Option<usize> {
        self.occurrences.seal();
        let start = self.occurrences.len();
        for rows in late.iter().filter_map(|late| late.rows(stage)) {
            self.occurrences.append_chunk(Arc::clone(rows));
        }
        (self.occurrences.len() != start).then_some(start)
    }

    /// Adds the late Rust passes of every file up to those of the crates that share it.
    pub(in crate::static_resolution) fn append_rust_late(&mut self, late: &[Arc<RustLate>]) {
        for late in late {
            late.count_into(self);
        }
        let start = (self.occurrences.len(), self.external.len());
        let aliases = self.append_rust_stage(late, RustStage::ExternAliases);
        for late in late {
            self.external.append_shared(&late.external);
        }
        self.rust_extern_alias_start =
            (aliases.is_some() || self.external.len() != start.1).then_some(start);
        self.rust_receiver_start = self.append_rust_stage(late, RustStage::Receivers);
        self.rust_generic_start = self.append_rust_stage(late, RustStage::Generics);
        self.rust_library_root_start = self.append_rust_stage(late, RustStage::LibraryRoot);
        self.rust_crate_paths_start = self.append_rust_stage(late, RustStage::CratePaths);
        self.rust_crate_visibility_start = self.append_rust_stage(late, RustStage::CrateVisibility);
        self.rust_argument_value_start = self.append_rust_stage(late, RustStage::ArgumentValues);
        self.rust_import_qualifier_start =
            self.append_rust_stage(late, RustStage::ImportQualifiers);
        self.rust_shorthand_start = self.append_rust_stage(late, RustStage::Shorthand);
        self.rust_shared_start = self.append_rust_stage(late, RustStage::CrateContexts);
    }

    /// Adds the parent modules, which follow the sources several crates compile.
    pub(in crate::static_resolution) fn append_rust_parent_modules(
        &mut self,
        late: &[Arc<RustLate>],
    ) {
        self.rust_parent_module_start = self.append_rust_stage(late, RustStage::ParentModules);
    }
}
