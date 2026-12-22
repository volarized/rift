//! Reuses primary passes while their observed inputs still answer identically.

pub(super) mod codec;
mod ecmascript_tier;
mod occurrences;
mod probes;
mod retained_size;
mod rust_late;
mod units;

pub(super) use rust_late::{
    AfterExtern as LateAfterExtern, Before as LateBefore, Recovered, RustLate,
};

use rift_syntax::ShippedLanguage;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, OnceLock, Weak};

use rift_core::{ContributionReference, DeclarationBinding, FileKey, ProjectPath, SourceUnitId};
use rift_protocol::read::EdgeKind;
use rift_provider::{NormalizedGraph, NormalizedTarget, PublicationSet};
use rift_syntax::{ByteRange, DocumentPlacement, StaticCall, SyntaxFacts, SyntaxLimits};

use crate::{ModulePlacementInput, RustTarget};

use super::javascript::{AssignedMemberSite, ModuleContext};
use super::javascript_parameters::ParameterReads;
use super::javascript_scopes::Scopes;
use super::occurrence_rows::{PRIMARY_ROWS_HEADER, PrimaryRows, hidden_usage_charge, shrink_spare};
use super::rust::{
    Emissions, FileEmissions, Imports, PreparedMembers, PreparedReturns, PreparedRust,
};
use super::{
    Declarations, DeferredReferences, EdgeCallCoverage, ExternalOccurrence, File, FileResolution,
    Index, RustReferencePass, StaticOccurrence, StaticResolution, StaticSource, Target, Work,
    binding_matches,
};
pub(crate) use crate::StaticReplaySource;
use ecmascript_tier::EcmascriptTier;
use occurrences::Occurrences;
use probes::Probes;
use serde::{Deserialize, Serialize};
use units::{UnitClaim, UnitLedger, UnitStamp, Units};

/// One file can own this many distinct lookups. A longer read set is resolved normally.
const READS_MAX: usize = 4096;

/// An unrecorded pass can still share the first target lookups within its own file.
const SCRATCH_LOCATIONS_MAX: usize = 128;
/// Bounds retained per-file replay payloads. Source and context witnesses are bounded
/// separately by the captured file and declaration limits.
const RETAINED_BYTES_MAX: usize = 384 * 1024 * 1024;

/// Declaration tables share the overall retained replay budget. Keep room for the
/// resolution results that save more work per file.
const RETAINED_DECLARATION_BYTES_MAX: usize = 16 * 1024 * 1024;

/// ECMAScript scope tables have their own share of the same replay budget.
const RETAINED_SCOPE_BYTES_MAX: usize = 16 * 1024 * 1024;

/// The Rust import tables share the overall replay budget.
const RETAINED_RUST_IMPORT_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Sparse member rewrites and nominal field owners share the overall replay budget.
const RETAINED_RUST_MEMBER_BYTES_MAX: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Reads {
    path: String,
    files: BTreeSet<String>,
    targets: BTreeMap<ContributionReference, Option<(NormalizedTarget, DeclarationBinding)>>,
    locations: BTreeMap<(usize, usize), Option<TargetBinding>>,
    location_hits: usize,
    uncached: bool,
}

thread_local! {
    // The primary file pass is synchronous and runs on one worker. Lookups read this
    // collector only inside that pass, including calls reached through the export resolver.
    static READS: RefCell<Option<Reads>> = const { RefCell::new(None) };
}

struct Recording;

impl Drop for Recording {
    fn drop(&mut self) {
        READS.with_borrow_mut(|slot| *slot = None);
    }
}

impl Recording {
    fn run<R>(initial: Reads, resolve: impl FnOnce() -> R) -> (R, Reads) {
        let _recording = Self;
        READS.with_borrow_mut(|slot| {
            debug_assert!(slot.is_none());
            *slot = Some(initial);
        });
        let result = resolve();
        let reads = READS.with_borrow_mut(|slot| slot.take().expect("file lookups are scoped"));
        (result, reads)
    }
}

fn record<R>(path: &str, resolve: impl FnOnce() -> R) -> (R, Reads) {
    Recording::run(
        Reads {
            path: path.to_owned(),
            ..Reads::default()
        },
        resolve,
    )
}

fn unrecorded<R>(resolve: impl FnOnce() -> R) -> (R, usize) {
    let (result, reads) = Recording::run(
        Reads {
            uncached: true,
            ..Reads::default()
        },
        resolve,
    );
    (result, reads.location_hits)
}

fn reads(update: impl FnOnce(&mut Reads)) {
    READS.with_borrow_mut(|slot| {
        if let Some(reads) = slot.as_mut().filter(|reads| !reads.uncached) {
            update(reads);
            reads.uncached |= reads.files.len().saturating_add(reads.targets.len()) > READS_MAX;
        }
    });
}

pub(super) fn record_file(path: &str) {
    reads(|reads| {
        if path != reads.path && !reads.files.contains(path) {
            reads.files.insert(path.to_owned());
        }
    });
}

type TargetBinding = (NormalizedTarget, DeclarationBinding);

/// Resolves a physical location once during a file pass. Location addresses are valid only
/// during this synchronous pass; the retained proof keeps provider keys and binding values.
pub(super) fn occurrence_target(index: &Index<'_>, target: Target<'_>) -> Option<TargetBinding> {
    let validate = |state: Option<(NormalizedTarget, &DeclarationBinding)>| {
        state
            .filter(|(_, binding)| binding_matches(binding, target))
            .map(|(identity, binding)| (identity, binding.clone()))
    };
    READS.with_borrow_mut(|slot| {
        let Some(reads) = slot.as_mut() else {
            let (_, state) = index.observe_target(target)?;
            return validate(state);
        };
        let location = (
            std::ptr::from_ref(target.file).addr(),
            std::ptr::from_ref(target.symbol).addr(),
        );
        if let Some(binding) = reads.locations.get(&location) {
            reads.location_hits = reads.location_hits.saturating_add(1);
            return binding.clone();
        }
        let path = target.file.path.as_str();
        if !reads.uncached && path != reads.path && !reads.files.contains(path) {
            reads.files.insert(path.to_owned());
        }
        let binding = index.observe_target(target).and_then(|(reference, state)| {
            if !reads.uncached {
                reads
                    .targets
                    .entry(reference.into_owned())
                    .or_insert_with(|| {
                        state
                            .as_ref()
                            .map(|(identity, binding)| (identity.clone(), (*binding).clone()))
                    });
            }
            validate(state)
        });
        reads.uncached |= reads.files.len().saturating_add(reads.targets.len()) > READS_MAX;
        let limit = if reads.uncached {
            SCRATCH_LOCATIONS_MAX
        } else {
            READS_MAX
        };
        if reads.locations.len() < limit {
            reads.locations.insert(location, binding.clone());
        }
        binding
    })
}

#[cfg(test)]
pub(super) fn recorded_source_targets(
    index: &Index<'_>,
    file: &super::StaticSource<'_>,
) -> BTreeMap<ContributionReference, Option<TargetBinding>> {
    let ((), reads) = record(file.path.as_str(), || {
        for symbol in file.facts.symbols() {
            let _ = occurrence_target(index, Target { file, symbol });
        }
    });
    reads.targets
}

/// The same path lookups used by the freshly evaluated pass, including misses.
#[derive(Default)]
pub(super) struct Files<'source>(pub(super) Arc<BTreeMap<&'source str, File<'source>>>);

impl<'source> Files<'source> {
    pub(super) fn get(&self, path: &str) -> Option<&File<'source>> {
        record_file(path);
        self.0.get(path)
    }

    pub(super) fn values(&self) -> impl ExactSizeIterator<Item = &File<'source>> {
        // A scan may depend on any earlier path or a new member of the selection.
        // Decline replay for these passes rather than retaining a tree-wide read set.
        reads(|reads| reads.uncached = true);
        self.0.values()
    }
}

/// The captured file's content key, and its shared text while the index holds it.
///
/// The key is the index's file identity key: a Git blob or the stat record a read proved.
/// Equal keys name equal bytes, so replay compares keys and never reads the bytes again.
#[derive(Debug)]
struct Source {
    facts: Weak<SyntaxFacts>,
    content: Weak<String>,
    placement: Arc<DocumentPlacement>,
    package_binding_admission: Vec<bool>,
    identity: Option<FileKey>,
    portable: OnceLock<Option<Box<serde_json::value::RawValue>>>,
}

fn capture_key(document: &StaticSource<'_>) -> FileKey {
    document
        .capture_identity
        .filter(|identity| Some(*identity) != document.identity.capture_identity())
        .map_or_else(
            || document.identity.clone(),
            |identity| FileKey::captured(std::path::Path::new(document.path.as_str()), identity),
        )
}

impl Source {
    fn of(file: &File<'_>) -> Option<Self> {
        let document = file.document;
        let facts = document
            .replay_facts
            .filter(|facts| std::ptr::eq(facts.as_ref(), document.facts))?;
        let content = document
            .replay_content
            .filter(|source| std::ptr::eq(source.as_str(), document.source))?;
        let placement = document
            .replay_placement
            .filter(|placement| std::ptr::eq(placement.as_ref(), document.placement))
            .map_or_else(|| Arc::new(document.placement.clone()), Arc::clone);
        Some(Self {
            facts: Arc::downgrade(facts),
            content: Arc::downgrade(content),
            placement,
            package_binding_admission: file.package_binding_admission.clone(),
            identity: Some(capture_key(document)),
            portable: OnceLock::new(),
        })
    }

    fn recaptured(self: &Arc<Self>, identity: Option<FileKey>) -> Arc<Self> {
        if self.identity == identity {
            Arc::clone(self)
        } else {
            Arc::new(Self {
                identity,
                facts: Weak::clone(&self.facts),
                content: Weak::clone(&self.content),
                placement: Arc::clone(&self.placement),
                package_binding_admission: self.package_binding_admission.clone(),
                portable: OnceLock::new(),
            })
        }
    }

    fn same_syntax_and_content(&self, document: &StaticSource<'_>) -> bool {
        std::ptr::eq(self.facts.as_ptr(), document.facts)
            && document
                .replay_facts
                .is_some_and(|facts| std::ptr::eq(facts.as_ref(), document.facts))
            && document.replay_content.is_some_and(|source| {
                std::ptr::eq(self.content.as_ptr(), Arc::as_ptr(source))
                    && std::ptr::eq(source.as_str(), document.source)
            })
    }

    /// Whether `file` differs from the source this was captured from by a body edit
    /// (`SyntaxFacts::body_edit`) under the same package binding admissions. The earlier
    /// facts and the earlier shared text must still be held.
    fn body_edit(&self, file: &File<'_>) -> bool {
        self.package_binding_admission == file.package_binding_admission
            && self
                .facts
                .upgrade()
                .zip(self.content.upgrade())
                .is_some_and(|(facts, old)| {
                    facts
                        .body_edit(&old, file.document.facts, file.document.source)
                        .is_some()
                })
    }

    fn matches(&self, file: &File<'_>) -> bool {
        self.same_syntax_and_content(file.document)
            && (file.document.replay_placement.is_some_and(|placement| {
                std::ptr::eq(placement.as_ref(), file.document.placement)
                    && Arc::ptr_eq(&self.placement, placement)
            }) || self.placement.as_ref() == file.document.placement)
            && self.package_binding_admission == file.package_binding_admission
    }
}

#[derive(Debug, PartialEq, Eq)]
struct JavaScriptContext {
    modules: ModuleContext,
    owners: super::external::JavaScriptOwners,
}

/// Rust resolution indexes crate names and members across the selected Rust files. Reuse
/// requires the same complete selection for those namespace lookups.
#[derive(Debug, PartialEq, Eq)]
struct RustContext {
    manifests: Vec<(ProjectPath, FileKey)>,
    configuration: Option<(ProjectPath, Vec<String>)>,
    target: Option<RustTarget>,
    syntax: SyntaxLimits,
    owner: String,
}

impl RustContext {
    fn captured(namespace: &ModulePlacementInput<'_>) -> Option<Self> {
        let owner = namespace.namespace().local_scope().ok()?;
        let manifests = namespace
            .files()
            .iter()
            .chain(namespace.context_sources())
            .filter(|source| {
                let path = source.path().as_str();
                path == "Cargo.toml" || path.ends_with("/Cargo.toml")
            })
            .map(|source| Some((source.path().clone(), source.identity()?.clone())))
            .collect::<Option<Vec<_>>>()?;
        let configuration = namespace.rust_configuration().map(|(manifest, flags)| {
            (
                manifest.clone(),
                flags.iter().map(|flag| (*flag).to_owned()).collect(),
            )
        });
        Some(Self {
            manifests,
            configuration,
            target: namespace.rust_target(),
            syntax: namespace.syntax(),
            owner,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphRead {
    #[serde(with = "codec::contribution_reference")]
    reference: ContributionReference,
    #[serde(with = "codec::graph_read")]
    expected: Option<(NormalizedTarget, DeclarationBinding)>,
}

impl GraphRead {
    fn matches(&self, index: &Index<'_>) -> bool {
        self.agrees(index.target_state(&self.reference).as_ref())
    }

    fn rebind(&mut self, index: &Index<'_>) -> bool {
        let observed = index.target_state(&self.reference);
        if !self.agrees(observed.as_ref()) {
            return false;
        }
        // Use the graph's allocations after checking the exact serialized witness.
        self.expected = observed.map(|(target, binding)| (target, binding.clone()));
        true
    }

    fn agrees(&self, observed: Option<&(NormalizedTarget, &DeclarationBinding)>) -> bool {
        match (observed, &self.expected) {
            (None, None) => true,
            (Some((target, binding)), Some((expected_target, expected_binding))) => {
                target == expected_target && *binding == expected_binding
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    files: Box<[Arc<str>]>,
    targets: Box<[Arc<GraphRead>]>,
    primary: Arc<Primary>,
    used: usize,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    direct_bytes: usize,
    #[serde(skip)]
    primary_rows: Option<PrimaryWitness>,
    #[serde(skip)]
    units: Box<[UnitClaim]>,
}

#[derive(Debug, Clone)]
struct PrimaryWitness {
    rows: Weak<Vec<StaticOccurrence>>,
    hidden_rows: usize,
    hidden_bytes: usize,
    omitted_packed_bytes: usize,
}

impl PrimaryWitness {
    fn bytes(&self) -> usize {
        PRIMARY_ROWS_HEADER.saturating_add(self.hidden_bytes)
    }
}

impl Entry {
    fn capture(file: &File<'_>, result: &FileResolution<'_>, reads: Reads) -> Option<Arc<Self>> {
        if reads.uncached {
            return None;
        }
        let targets = reads
            .targets
            .into_iter()
            .map(|(reference, expected)| {
                Arc::new(GraphRead {
                    reference,
                    expected,
                })
            })
            .collect::<Box<_>>();
        let primary = Arc::new(Primary::capture(file, result, &targets)?);
        let mut entry = Self {
            files: reads.files.into_iter().map(Arc::from).collect(),
            targets,
            primary,
            used: result.used,
            bytes: 0,
            direct_bytes: 0,
            primary_rows: None,
            units: Box::default(),
        };
        entry.measure();
        Some(Arc::new(entry))
    }

    fn primary_chunk(&self, file: &File<'_>) -> Option<HeldPrimary> {
        if let Some(anchor) = &self.primary_rows {
            return Some(HeldPrimary {
                rows: Some(anchor.rows.upgrade()?),
                shared: true,
            });
        }
        let mut rows = Vec::with_capacity(self.primary.occurrences.primary_len());
        self.primary.occurrences.append(
            file.document.placement.unit(),
            &self.primary.source_identity,
            &self.targets,
            [Some(&mut rows), None, None, None],
        );
        Some(HeldPrimary {
            rows: (!rows.is_empty()).then(|| Arc::new(rows)),
            shared: false,
        })
    }

    fn anchor_primary(entry: &mut Arc<Self>, rows: &mut PrimaryRows) -> bool {
        if entry
            .primary_rows
            .as_ref()
            .is_some_and(|prior| std::ptr::eq(prior.rows.as_ptr(), Arc::as_ptr(rows)))
        {
            return false;
        }
        if let Some(rows) = Arc::get_mut(rows) {
            shrink_spare(rows);
        }
        let entry = Arc::make_mut(entry);
        let prior = entry.primary_rows.as_ref().map_or(0, PrimaryWitness::bytes);
        let (hidden_rows, hidden_bytes) = hidden_usage_charge(rows);
        // Only subtract the packed array's definite storage. Its nested identity
        // references may share allocations with the other groups or graph probes.
        let omitted = Arc::make_mut(&mut entry.primary).occurrences.omit_primary();
        let anchor = PrimaryWitness {
            rows: Arc::downgrade(rows),
            hidden_rows,
            hidden_bytes,
            omitted_packed_bytes: omitted,
        };
        let charge = anchor.bytes();
        let replaced = prior.saturating_add(omitted);
        entry.bytes = entry.bytes.saturating_sub(replaced).saturating_add(charge);
        entry.direct_bytes = entry
            .direct_bytes
            .saturating_sub(replaced)
            .saturating_add(charge);
        entry.primary_rows = Some(anchor);
        true
    }

    fn compact_units(entry: &mut Arc<Self>, units: &Units<'_, '_>) {
        let kept = entry.primary.occurrences.tail_probes(entry.targets.len());
        let (targets, translated, claims) = units.partition(&entry.targets, &kept);
        if claims.is_empty() {
            return;
        }
        let entry = Arc::make_mut(entry);
        Arc::make_mut(&mut entry.primary)
            .occurrences
            .remap_tail_probes(&translated);
        entry.targets = targets.into_boxed_slice();
        entry.units = claims;
        entry.measure();
    }

    pub(super) fn portable(
        &self,
        unit: &SourceUnitId,
        replay: &StaticReplay,
        graph: Option<&NormalizedGraph>,
    ) -> Option<Cow<'_, Self>> {
        let Some(anchor) = &self.primary_rows else {
            return Some(Cow::Borrowed(self));
        };
        let rows = anchor.rows.upgrade()?;
        let mut entry = self.clone();
        if !self.units.is_empty() {
            let graph = graph?;
            let mut targets = self.targets.to_vec();
            for claim in &self.units {
                claim.open(replay, graph, &mut targets)?;
            }
            targets.sort_unstable_by(|left, right| left.reference.cmp(&right.reference));
            if targets
                .windows(2)
                .any(|pair| pair[0].reference == pair[1].reference)
            {
                return None;
            }
            let translated = self
                .targets
                .iter()
                .map(|read| {
                    targets
                        .binary_search_by(|target| target.reference.cmp(&read.reference))
                        .ok()
                })
                .collect::<Option<Vec<_>>>()?;
            Arc::make_mut(&mut entry.primary)
                .occurrences
                .remap_tail_probes(&translated);
            entry.targets = targets.into_boxed_slice();
        }
        let primary = Arc::make_mut(&mut entry.primary);
        primary.occurrences.repack_primary(
            &rows,
            unit,
            &primary.source_identity,
            &entry.targets,
        )?;
        Some(Cow::Owned(entry))
    }

    pub(super) fn append_after_primary<'source>(
        &self,
        file: &File<'source>,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences<'source>> {
        self.primary
            .append_into(file, &self.targets, resolution, false)
    }

    fn append_into<'source>(
        &self,
        file: &File<'source>,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences<'source>> {
        self.primary
            .append_into(file, &self.targets, resolution, true)
    }

    /// Whether this pass read a path of `paths`: as a file, as the unit a graph
    /// declaration it read lives in, or as a syntax unit it proved against.
    fn reads_any(&self, paths: &BTreeSet<&str>) -> bool {
        let named = |unit: &SourceUnitId| {
            unit.resolver().as_str() == "project" && paths.contains(unit.key().as_str())
        };
        self.files.iter().any(|path| paths.contains(path.as_ref()))
            || self.targets.iter().any(|read| {
                read.expected
                    .as_ref()
                    .is_some_and(|(_, binding)| named(binding.unit()))
            })
            || self.units.iter().any(|claim| named(claim.unit()))
    }

    fn matches(&self, changed: &BTreeSet<&str>, checks: &GraphChecks<'_, '_>) -> bool {
        // A pass that ended early can only be reproduced at the same bound. A complete
        // pass can also be replayed at any bound covering the same charged work.
        !self
            .files
            .iter()
            .any(|path| changed.contains(path.as_ref()))
            && !self
                .targets
                .iter()
                .any(|read| checks.invalid_targets.contains(&read.reference))
            && !self
                .units
                .iter()
                .any(|claim| checks.invalid_units.contains(claim.unit()))
    }
}

#[derive(Debug, Clone)]
struct RustPathEntry {
    macro_imports: Box<[ByteRange]>,
    result: Arc<Entry>,
    /// For the macro import pass: the work charged through each resolved import.
    import_charges: Box<[usize]>,
}

impl RustPathEntry {
    fn extra_bytes(&self) -> usize {
        std::mem::size_of_val(self.macro_imports.as_ref())
            .saturating_add(std::mem::size_of_val(self.import_charges.as_ref()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pass {
    Primary,
    Rust(RustReferencePass),
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    reserved: bool,
    work_per_byte: u128,
    used: usize,
    path: ProjectPath,
    pass: Pass,
}

impl Rank {
    fn new(path: &ProjectPath, pass: Pass, used: usize, bytes: usize, reserved: bool) -> Self {
        Self {
            reserved,
            work_per_byte: (used as u128 * 1024) / bytes as u128,
            used,
            path: path.clone(),
            pass,
        }
    }

    fn ordinary(&self) -> Self {
        Self {
            reserved: false,
            ..self.clone()
        }
    }
}

/// Which Rust preparations this publication reused. Carried namespaces reuse every
/// table the earlier publication retained.
struct RustReuse {
    imports: bool,
    member_types: bool,
    returns: bool,
    module_files: usize,
    module_bytes: usize,
}

impl RustReuse {
    fn of(index: &Index<'_>, carried: &RustTables) -> Self {
        match index.rust_namespaces.get() {
            Some(rust) => Self {
                imports: rust.reused_imports,
                member_types: rust.reused_member_types,
                returns: rust.reused_returns,
                module_files: rust.emissions.reused,
                module_bytes: rust.emissions.bytes(),
            },
            None => Self {
                imports: carried.imports.is_some(),
                member_types: carried.member_types.is_some(),
                returns: carried.returns.is_some(),
                module_files: carried.emissions.as_ref().map_or(0, |held| held.len()),
                module_bytes: carried.emissions.as_ref().map_or(0, |held| held.bytes()),
            },
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct RustTables {
    emissions: Option<Arc<Emissions>>,
    imports: Option<Arc<Imports>>,
    member_types: Option<Arc<PreparedMembers>>,
    returns: Option<Arc<PreparedReturns>>,
    import_bytes: usize,
    member_bytes: usize,
}

impl RustTables {
    /// The earlier preparations for a Rust selection equal to the one they were built from.
    pub(super) fn prepared(&self) -> PreparedRust<'_> {
        PreparedRust {
            emissions: self
                .emissions
                .as_deref()
                .map(super::rust::PriorEmissions::Complete),
            imports: self.imports.as_ref(),
            member_types: self.member_types.as_ref(),
            returns: self.returns.as_ref(),
        }
    }

    /// The bytes a publication is charged for the tables it retains.
    fn retained_bytes(&self) -> usize {
        let imports = self.imports.as_ref().map_or(0, |_| self.import_bytes);
        let members = self.member_types.as_ref().map_or(0, |_| self.member_bytes);
        let returns = self
            .returns
            .as_ref()
            .map_or(0, |returns| returns.measured_size());
        let emissions = self.emissions.as_ref().map_or(0, |held| held.bytes());
        imports
            .saturating_add(members)
            .saturating_add(returns)
            .saturating_add(emissions)
    }
}

/// Results retained from one immutable workspace snapshot.
#[derive(Debug, Default)]
#[cfg_attr(
    test,
    expect(
        clippy::struct_excessive_bools,
        reason = "test builds also count which Rust preparations a publication reused"
    )
)]
pub(crate) struct StaticReplay {
    publication: Option<Weak<PublicationSet>>,
    javascript: Option<JavaScriptContext>,
    rust: Option<RustContext>,
    rust_paths: Vec<ProjectPath>,
    rust_tables: RustTables,
    sources: BTreeMap<ProjectPath, Option<Arc<Source>>>,
    declarations: BTreeMap<ProjectPath, Arc<Declarations>>,
    scopes: BTreeMap<ProjectPath, Arc<Scopes>>,
    entries: BTreeMap<ProjectPath, Arc<Entry>>,
    graph_reads: Arc<[Arc<GraphRead>]>,
    units: Box<[UnitStamp]>,
    rust_references: BTreeMap<(ProjectPath, RustReferencePass), RustPathEntry>,
    /// The work the Rust namespaces of this selection charge.
    rust_namespace_used: Option<usize>,
    /// The late Rust passes over this selection.
    pub(super) rust_late: Option<Arc<RustLate>>,
    /// Whether this publication has the Rust selection, configuration and graph units of
    /// the previous one, so the late Rust output held there may repeat here.
    pub(super) rust_settled: bool,
    bytes: usize,
    portable_javascript: OnceLock<Option<Arc<crate::StaticReplayContext>>>,
    portable_rust: OnceLock<Option<Arc<crate::StaticReplayContext>>>,
    #[cfg(test)]
    pub(super) reused: usize,
    #[cfg(test)]
    pub(super) reused_rust: usize,
    #[cfg(test)]
    pub(crate) restored: usize,
    #[cfg(test)]
    pub(super) reused_rust_paths: usize,
    #[cfg(test)]
    pub(super) reused_declarations: usize,
    #[cfg(test)]
    pub(super) reused_scopes: usize,
    #[cfg(test)]
    pub(super) reused_rust_imports: bool,
    #[cfg(test)]
    pub(super) reused_rust_member_types: bool,
    #[cfg(test)]
    pub(super) reused_rust_module_files: usize,
    #[cfg(test)]
    pub(super) reused_rust_returns: bool,
    #[cfg(test)]
    pub(super) unrecorded_typescript_location_hits: usize,
    #[cfg(test)]
    pub(super) carried_graph_reads: usize,
    #[cfg(test)]
    pub(super) reserved_ecmascript_files: usize,
    #[cfg(test)]
    pub(crate) built_rust_namespaces: bool,
    #[cfg(test)]
    pub(super) reused_rust_passes: usize,
    #[cfg(test)]
    pub(super) recomputed_rust: usize,
    #[cfg(test)]
    pub(super) shifted_rust: usize,
}

pub(super) struct Replay<'index, 'source> {
    previous: Option<&'index StaticReplay>,
    changed: BTreeSet<&'index str>,
    /// The changed paths that differ from their previous source by a body edit
    /// (`SyntaxFacts::body_edit`). They are still in `changed`; they only keep the Rust
    /// context shared (`StaticReplay::shares_rust_context`).
    shifted: BTreeSet<&'index str>,
    checks: GraphChecks<'index, 'source>,
    javascript_matches: bool,
    rust_matches: bool,
    reuse_primary_selection: bool,
    reused_declarations: usize,
    current: StaticReplay,
    reused: usize,
    reused_rust: usize,
    restored: usize,
    reused_rust_paths: usize,
    /// Rust primary passes evaluated in this publication.
    rust_recomputed: usize,
    /// Deferred Rust passes added from the previous publication.
    reused_rust_passes: usize,
    /// Evaluated deferred Rust passes, by pass.
    recomputed: usize,
    reused_work: usize,
    recomputed_work: usize,
    /// The largest count of files and graph targets one evaluated file pass recorded,
    /// before its positive reads are compacted. Bounded by `READS_MAX`.
    recorded_file_reads_max: usize,
    primary: PrimaryLanguages,
    index: &'index Index<'source>,
    artifacts: Option<&'index StaticReplaySource<'index>>,
    ranked: BTreeSet<Rank>,
    proofs: Proofs,
    ecmascript_tier: EcmascriptTier,
    reserved_evictions: usize,
    retained_bytes_max: usize,
}

#[derive(Default)]
struct Proofs {
    probes: Probes,
    units: UnitLedger,
}

impl Proofs {
    fn acquire(&mut self, entry: &Entry) -> Option<usize> {
        let probes = self.probes.acquire(&entry.targets)?;
        Some(probes.saturating_add(self.units.acquire(&entry.units)))
    }

    fn release(&mut self, entry: &Entry) -> usize {
        self.probes
            .release(&entry.targets)
            .saturating_add(self.units.release(&entry.units))
    }
}

struct GraphChecks<'index, 'source> {
    invalid_targets: BTreeSet<&'index ContributionReference>,
    invalid_units: BTreeSet<&'index SourceUnitId>,
    carried_graph_reads: usize,
    units: Units<'index, 'source>,
}

impl<'index, 'source> GraphChecks<'index, 'source> {
    fn new(
        index: &'index Index<'source>,
        previous: Option<&'index StaticReplay>,
        changed: &BTreeSet<&str>,
    ) -> Self {
        let (invalid_targets, carried_graph_reads) = validate_graph_reads(index, previous, changed);
        let units = Units::new(index, previous);
        let invalid_units = previous
            .map(|previous| units.invalid(previous))
            .unwrap_or_default();
        Self {
            invalid_targets,
            invalid_units,
            carried_graph_reads,
            units,
        }
    }

    fn invalid_count(&self) -> usize {
        self.invalid_targets
            .len()
            .saturating_add(self.invalid_units.len())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileWorkOrigin {
    Computed,
    Replayed,
    Restored,
}

/// A replay worker returns its immutable payload for the ordered join to expand.
/// Keep the computed run's existing inline storage to avoid one allocation per cold file.
#[allow(clippy::large_enum_variant)]
pub(super) enum FileOutput<'source> {
    Computed(FileResolution<'source>, Option<Arc<Entry>>, usize),
    Held(Arc<Entry>, FileWorkOrigin, HeldPrimary),
}

pub(super) struct HeldPrimary {
    pub(super) rows: Option<PrimaryRows>,
    shared: bool,
}

impl FileOutput<'_> {
    fn held(entry: Arc<Entry>, origin: FileWorkOrigin, file: &File<'_>) -> Option<Self> {
        let rows = entry.primary_chunk(file)?;
        Some(Self::Held(entry, origin, rows))
    }

    pub(super) fn work(&self) -> usize {
        match self {
            Self::Computed(apart, _, _) => apart.used,
            Self::Held(entry, _, _) => entry.used,
        }
    }
}

#[derive(Debug, Default)]
struct PrimaryMeasurements {
    replayed: usize,
    restored: usize,
    retained: usize,
    shared_primary_rows: usize,
    recorded: usize,
    unrecorded: usize,
    emitted: usize,
    deferred: usize,
    without_rows_or_deferrals: usize,
    unrecorded_location_hits: usize,
    offered_bytes: usize,
    offered_at_most_2_kib: usize,
    offered_2_to_4_kib: usize,
    offered_4_to_8_kib: usize,
    offered_over_8_kib: usize,
}

impl PrimaryMeasurements {
    fn offer(&mut self, bytes: usize) {
        self.recorded += 1;
        self.offered_bytes = self.offered_bytes.saturating_add(bytes);
        let count = match bytes {
            0..=2048 => &mut self.offered_at_most_2_kib,
            2049..=4096 => &mut self.offered_2_to_4_kib,
            4097..=8192 => &mut self.offered_4_to_8_kib,
            _ => &mut self.offered_over_8_kib,
        };
        *count += 1;
    }
}

#[derive(Debug, Default)]
struct PrimaryLanguages {
    javascript: PrimaryMeasurements,
    typescript: PrimaryMeasurements,
    rust: PrimaryMeasurements,
    python: PrimaryMeasurements,
}

impl PrimaryLanguages {
    fn for_language(
        &mut self,
        language: Option<ShippedLanguage>,
    ) -> Option<&mut PrimaryMeasurements> {
        match language? {
            ShippedLanguage::JavaScript => Some(&mut self.javascript),
            ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx => {
                Some(&mut self.typescript)
            }
            ShippedLanguage::Rust => Some(&mut self.rust),
            ShippedLanguage::Python => Some(&mut self.python),
            _ => None,
        }
    }
}

impl<'index, 'source> Replay<'index, 'source> {
    #[rift_tracing::timed("analysis.static_replay_setup", component = "analysis")]
    pub(super) fn new(
        index: &'index Index<'source>,
        namespace: &ModulePlacementInput<'_>,
        no_shared_sources: bool,
        previous: Option<&'index StaticReplay>,
        artifacts: Option<&'index StaticReplaySource<'index>>,
    ) -> Self {
        let javascript = JavaScriptContext {
            modules: index.javascript.context(),
            owners: index.owners.javascript_owners(),
        };
        let rust = no_shared_sources
            .then(|| RustContext::captured(namespace))
            .flatten();
        let mut declarations = BTreeMap::new();
        let mut declaration_bytes = 0_usize;
        let mut reused_declarations = 0_usize;
        let mut rust_paths = Vec::new();
        let mut changed = BTreeSet::new();
        let mut shifted = BTreeSet::new();
        let sources = index
            .files
            .0
            .iter()
            .map(|(&path, file)| {
                if file.language == Some(ShippedLanguage::Rust) {
                    rust_paths.push(file.document.path.clone());
                }
                let held = previous
                    .and_then(|previous| previous.sources.get(path))
                    .and_then(Option::as_ref);
                let prior = held.filter(|prior| prior.matches(file));
                let source = if let Some(prior) = prior {
                    Some(prior.recaptured(Some(capture_key(file.document))))
                } else {
                    changed.insert(path);
                    if held.is_some_and(|held| held.body_edit(file)) {
                        shifted.insert(path);
                    }
                    Source::of(file).map(Arc::new)
                };
                reused_declarations += usize::from(file.reused_declarations);
                if source.is_some() && Declarations::reusable(file.document, file.facts) {
                    let lookup = file.declarations();
                    let total = declaration_bytes.saturating_add(lookup.bytes());
                    if total <= RETAINED_DECLARATION_BYTES_MAX {
                        declaration_bytes = total;
                        declarations.insert(file.document.path.clone(), Arc::clone(lookup));
                    }
                }
                (file.document.path.clone(), source)
            })
            .collect();
        let (scopes, scope_bytes) = StaticReplay::retain_scopes(index, &sources);
        let (rust_tables, table_bytes) =
            StaticReplay::retain_rust_tables(index, rust.as_ref(), previous);
        if let Some(previous) = previous {
            previous.note_removed_sources(&index.files, &mut changed);
        }
        let javascript_matches =
            previous.is_some_and(|previous| previous.javascript.as_ref() == Some(&javascript));
        let rust_matches = previous.is_some_and(|previous| {
            previous.shares_rust_context(rust.as_ref(), &rust_paths, &changed, &shifted)
        });
        let checks = GraphChecks::new(
            index,
            previous.filter(|_| javascript_matches || rust_matches),
            &changed,
        );
        let changed_inputs = changed.len().saturating_add(checks.invalid_count());
        let reuse_primary_selection = previous.is_some_and(|previous| {
            previous.can_reuse_primary_selection(index.files.0.len(), changed_inputs)
        });
        Self {
            previous,
            changed,
            shifted,
            checks,
            javascript_matches,
            rust_matches,
            reuse_primary_selection,
            reused_declarations,
            current: StaticReplay {
                publication: Some(Arc::downgrade(index.graph.publications())),
                javascript: Some(javascript),
                rust,
                rust_paths,
                rust_tables,
                rust_namespace_used: index.rust_namespace_used,
                sources,
                declarations,
                scopes,
                bytes: declaration_bytes
                    .saturating_add(scope_bytes)
                    .saturating_add(table_bytes)
                    .saturating_add(2 * std::mem::size_of::<usize>()),
                ..StaticReplay::default()
            },
            reused: 0,
            reused_rust: 0,
            restored: 0,
            reused_rust_paths: 0,
            rust_recomputed: 0,
            reused_rust_passes: 0,
            recomputed: 0,
            reused_work: 0,
            recomputed_work: 0,
            recorded_file_reads_max: 0,
            primary: PrimaryLanguages::default(),
            index,
            artifacts,
            ranked: BTreeSet::new(),
            proofs: Proofs::default(),
            ecmascript_tier: EcmascriptTier::default(),
            reserved_evictions: 0,
            retained_bytes_max: RETAINED_BYTES_MAX,
        }
    }

    #[cfg(test)]
    pub(super) fn set_retained_bytes_max(&mut self, maximum: usize) {
        self.retained_bytes_max = maximum;
    }

    pub(super) fn file(
        &self,
        file: &File<'source>,
        edge_calls: &BTreeMap<rift_core::SourceUnitId, EdgeCallCoverage>,
    ) -> FileOutput<'source> {
        let path = file.document.path;
        let context_matches = match file.language {
            Some(language) if language.is_ecmascript() => Some(self.javascript_matches),
            Some(ShippedLanguage::Rust) if self.current.rust.is_some() => Some(self.rust_matches),
            _ => None,
        };
        let Some(context_matches) =
            context_matches.filter(|_| self.current.sources.get(path).is_some_and(Option::is_some))
        else {
            return self.compute_unrecorded(file, edge_calls);
        };
        if context_matches && !self.changed.contains(path.as_str()) {
            let prior = self
                .previous
                .and_then(|previous| previous.entries.get(path));
            match prior {
                Some(prior) if prior.matches(&self.changed, &self.checks) => {
                    if let Some(output) =
                        FileOutput::held(Arc::clone(prior), FileWorkOrigin::Replayed, file)
                    {
                        return output;
                    }
                }
                None if self.reuse_primary_selection && self.artifacts.is_none() => {
                    return self.compute_unrecorded(file, edge_calls);
                }
                _ => {}
            }
        }
        if let Some(bytes) = self.artifacts.and_then(|load| {
            let context = self
                .current
                .portable_context(file.document.facts.shipped_language())?;
            load(path, &context)
        }) && let Some(entry) = codec::restore(&bytes, &self.current, self.index, file)
            && let Some(output) = FileOutput::held(entry, FileWorkOrigin::Restored, file)
        {
            return output;
        }
        let (result, reads) = record(path.as_str(), || {
            self.index.resolve_file_apart(file, edge_calls)
        });
        let location_hits = reads.location_hits;
        let entry = Entry::capture(file, &result, reads);
        FileOutput::Computed(result, entry, location_hits)
    }

    fn compute_unrecorded(
        &self,
        file: &File<'source>,
        edge_calls: &BTreeMap<rift_core::SourceUnitId, EdgeCallCoverage>,
    ) -> FileOutput<'source> {
        let (result, location_hits) =
            unrecorded(|| self.index.resolve_file_apart(file, edge_calls));
        FileOutput::Computed(result, None, location_hits)
    }

    /// Counts which computed files produced rows without collecting per-file traces.
    pub(super) fn observe_primary(&mut self, file: &File<'_>, output: &FileOutput<'_>) {
        let Some(measures) = self.primary.for_language(file.language) else {
            return;
        };
        match output {
            FileOutput::Held(_, origin, primary) => {
                if *origin == FileWorkOrigin::Restored {
                    measures.restored += 1;
                } else {
                    measures.replayed += 1;
                }
                if primary.shared {
                    measures.shared_primary_rows = measures
                        .shared_primary_rows
                        .saturating_add(primary.rows.as_ref().map_or(0, |rows| rows.len()));
                }
            }
            FileOutput::Computed(apart, entry, hits) => {
                if let Some(entry) = entry {
                    measures.offer(entry.bytes);
                } else {
                    measures.unrecorded += 1;
                    measures.unrecorded_location_hits =
                        measures.unrecorded_location_hits.saturating_add(*hits);
                }
                let output = &apart.resolution;
                let emitted = !output.occurrences.is_empty()
                    || !output.external.is_empty()
                    || !output.deferred_literal_containment.is_empty()
                    || !output.deferred_scoped_javascript_lexical.is_empty()
                    || !output.deferred_typescript_union_properties.is_empty();
                let deferred = apart.deferred_references.is_some()
                    || !output.rust_call_parent_sites.is_empty()
                    || !output.deferred_python_class_qualifiers.is_empty()
                    || !output.deferred_python_import_qualifiers.is_empty()
                    || !output.rust_extern_candidates.is_empty()
                    || !output.javascript_lexical_alias_candidates.is_empty()
                    || !output.javascript_assigned_members.is_empty()
                    || !output.typescript_namespace_type_sites.is_empty();
                measures.emitted += usize::from(emitted);
                measures.deferred += usize::from(deferred);
                measures.without_rows_or_deferrals += usize::from(!emitted && !deferred);
            }
        }
    }

    /// Resolves one deferred Rust reference pass, replaying the earlier result while its
    /// reads still hold. The macro import pass lowers the counts of the whole pass, so it
    /// always runs in place.
    pub(super) fn resolve_rust_pass(
        &mut self,
        file: &File<'source>,
        pass: RustReferencePass,
        macro_imports: Vec<ByteRange>,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences<'source>> {
        let path = file.document.path;
        let before = work.used;
        let index = self.index;
        if self.current.rust.is_none() || self.current.sources.get(path).is_none_or(Option::is_none)
        {
            return index
                .resolve_deferred_rust(file, pass, &macro_imports, work, resolution)
                .map(|pass| DeferredReferences::Rust {
                    pass,
                    macro_imports,
                });
        }
        // A pass records the files it reads other than its own, so a body edit that keeps the
        // file in `rust_matches` still runs the file's own passes again.
        let prior = self
            .previous
            .filter(|_| self.rust_matches && !self.changed.contains(path.as_str()))
            .and_then(|previous| previous.rust_references.get(&(path.clone(), pass)))
            .filter(|prior| {
                prior.macro_imports.as_ref() == macro_imports.as_slice()
                    && prior.result.matches(&self.changed, &self.checks)
            })
            .cloned();
        if let Some(prior) = prior {
            let entry = &prior.result;
            work.used = work.used.saturating_add(entry.used);
            self.reused_rust_paths += usize::from(pass == RustReferencePass::Paths);
            self.reused_rust_passes += 1;
            let next = if pass == RustReferencePass::MacroImports {
                let mut rows = Vec::with_capacity(prior.import_charges.len());
                entry.primary.occurrences.append(
                    file.document.placement.unit(),
                    &entry.primary.source_identity,
                    &entry.targets,
                    [Some(&mut rows), None, None, None],
                );
                let found = rows
                    .into_iter()
                    .zip(&prior.import_charges)
                    .map(|(row, &charged)| (row, charged));
                if let Some(left) = super::rust::admit_macro_imports(resolution, found) {
                    work.used = work.used.saturating_add(left);
                }
                entry.primary.deferred.clone().map(Deferred::replay)
            } else {
                entry.append_into(file, resolution)
            };
            self.retain_rust_pass(path, pass, prior);
            return next;
        }
        if pass == RustReferencePass::MacroImports {
            return self.resolve_macro_imports(file, macro_imports, work, resolution);
        }

        let (apart, reads) = record(path.as_str(), || {
            let mut apart = StaticResolution::default();
            let next = index.resolve_deferred_rust(file, pass, &macro_imports, work, &mut apart);
            FileResolution {
                resolution: apart,
                deferred_references: next.map(|pass| DeferredReferences::Rust {
                    pass,
                    macro_imports: macro_imports.clone(),
                }),
                used: work.used.saturating_sub(before),
            }
        });
        if let Some(result) = Entry::capture(file, &apart, reads) {
            self.retain_rust_pass(
                path,
                pass,
                RustPathEntry {
                    macro_imports: macro_imports.into_boxed_slice(),
                    result,
                    import_charges: Box::default(),
                },
            );
        }
        resolution.join(file, apart.resolution);
        apart.deferred_references
    }

    /// Resolves every named macro import of one file apart, records the work charged
    /// through each, and then adds them as the pass in place would.
    fn resolve_macro_imports(
        &mut self,
        file: &File<'source>,
        macro_imports: Vec<ByteRange>,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences<'source>> {
        let path = file.document.path;
        let pass = RustReferencePass::MacroImports;
        let before = work.used;
        let index = self.index;
        let (found, reads) = record(path.as_str(), || {
            index.rust_macro_import_rows(file, &macro_imports, work)
        });
        let next = pass.following(file, &macro_imports);
        let mut apart = StaticResolution::default();
        for (row, _) in &found {
            apart.occurrences.push(row.clone());
        }
        let apart = FileResolution {
            resolution: apart,
            deferred_references: next.map(|pass| DeferredReferences::Rust {
                pass,
                macro_imports: macro_imports.clone(),
            }),
            used: work.used.saturating_sub(before),
        };
        let import_charges = found
            .iter()
            .map(|&(_, used)| used.saturating_sub(before))
            .collect::<Box<_>>();
        if let Some(result) = Entry::capture(file, &apart, reads) {
            self.retain_rust_pass(
                path,
                pass,
                RustPathEntry {
                    macro_imports: macro_imports.into_boxed_slice(),
                    result,
                    import_charges,
                },
            );
        }
        if let Some(left) = super::rust::admit_macro_imports(resolution, found) {
            work.used = work.used.saturating_add(left);
        }
        apart.deferred_references
    }

    fn retain_rust_pass(
        &mut self,
        path: &ProjectPath,
        pass: RustReferencePass,
        mut entry: RustPathEntry,
    ) {
        let extra = entry.extra_bytes();
        if self.admit(path, Pass::Rust(pass), &mut entry.result, extra, false) {
            self.current
                .rust_references
                .insert((path.clone(), pass), entry);
        }
    }

    pub(super) fn retain(
        &mut self,
        file: &File<'_>,
        entry: Option<Arc<Entry>>,
        origin: FileWorkOrigin,
        used: usize,
        rows: Option<&mut PrimaryRows>,
    ) {
        let path = file.document.path;
        let reused = origin != FileWorkOrigin::Computed;
        self.restored += usize::from(origin == FileWorkOrigin::Restored);
        if reused {
            self.reused_work = self.reused_work.saturating_add(used);
        } else {
            self.recomputed_work = self.recomputed_work.saturating_add(used);
        }
        let rust = file.language == Some(ShippedLanguage::Rust);
        self.reused_rust += usize::from(reused && rust);
        self.rust_recomputed += usize::from(!reused && rust);
        self.reused += usize::from(reused);
        self.recomputed += usize::from(!reused);
        if let Some(mut entry) = entry {
            if !reused {
                self.recorded_file_reads_max = self
                    .recorded_file_reads_max
                    .max(entry.files.len().saturating_add(entry.targets.len()));
            }
            if let Some(rows) = rows
                && Entry::anchor_primary(&mut entry, rows)
            {
                Entry::compact_units(&mut entry, &self.checks.units);
            }
            if file
                .document
                .language()
                .is_some_and(ShippedLanguage::is_ecmascript)
            {
                self.ecmascript_tier.offer(path, &entry);
            }
            if self.admit(path, Pass::Primary, &mut entry, 0, false) {
                self.current.entries.insert(path.clone(), entry);
            }
        }
    }

    fn admit(
        &mut self,
        path: &ProjectPath,
        pass: Pass,
        entry: &mut Arc<Entry>,
        extra: usize,
        reserved: bool,
    ) -> bool {
        let standalone = entry.bytes.saturating_add(extra);
        let direct = entry.direct_bytes.saturating_add(extra);
        let used = entry.used;
        if used == 0 || direct > self.retained_bytes_max {
            return false;
        }
        // Rank by each pass's standalone charge so sharing changes capacity
        // without making the order depend on which other passes are already held.
        let rank = Rank::new(path, pass, used, standalone, reserved);
        if self.current.bytes.saturating_add(direct) > self.retained_bytes_max
            && self.ranked.first().is_none_or(|lowest| lowest >= &rank)
        {
            return false;
        }
        let Some(proof_bytes) = self.proofs.acquire(entry) else {
            return false;
        };
        let wanted = self
            .current
            .bytes
            .saturating_add(direct)
            .saturating_add(proof_bytes);
        let reclaim = wanted.saturating_sub(self.retained_bytes_max);
        if reclaim != 0 {
            let mut evict = 0;
            let mut released = 0_usize;
            for prior in self.ranked.range(..&rank) {
                let (prior, extra) = self.current.ranked_entry(&prior.path, prior.pass);
                released = released
                    .saturating_add(prior.direct_bytes)
                    .saturating_add(extra)
                    .saturating_add(self.proofs.release(prior));
                evict += 1;
                if released >= reclaim {
                    break;
                }
            }
            if released < reclaim {
                // Restore all claims before declining the candidate. The entry
                // directory still owns the same Arc for each temporarily released probe.
                for prior in self.ranked.range(..&rank).take(evict) {
                    let (prior, _) = self.current.ranked_entry(&prior.path, prior.pass);
                    self.proofs
                        .acquire(prior)
                        .expect("retained graph proofs agree");
                }
                self.proofs.release(entry);
                return false;
            }
            for _ in 0..evict {
                let prior = self.ranked.pop_first().expect("counted weaker entry");
                self.reserved_evictions += usize::from(reserved && !prior.reserved);
                match prior.pass {
                    Pass::Primary => {
                        self.current
                            .entries
                            .remove(&prior.path)
                            .expect("ranked primary entry");
                    }
                    Pass::Rust(pass) => {
                        self.current
                            .rust_references
                            .remove(&(prior.path.clone(), pass))
                            .expect("ranked Rust pass entry");
                    }
                }
            }
            self.current.bytes = wanted.saturating_sub(released);
        } else {
            self.current.bytes = wanted;
        }
        self.proofs.probes.canonicalize(entry);
        self.ranked.insert(rank);
        true
    }

    fn promote_ecmascript(&mut self) -> (usize, usize) {
        let tier = std::mem::take(&mut self.ecmascript_tier);
        // Protect already admitted choices before any other reserved entry can displace them.
        for rank in tier.ranks() {
            if self.ranked.remove(&rank.ordinary()) {
                self.ranked.insert(rank.clone());
            }
        }
        let mut admitted = 0;
        let mut bytes = 0usize;
        for (rank, mut candidate, charge) in tier.into_ranked() {
            if !self.current.entries.contains_key(&rank.path)
                && self.admit(&rank.path, Pass::Primary, &mut candidate, 0, true)
            {
                self.current.entries.insert(rank.path.clone(), candidate);
            }
            if self.current.entries.contains_key(&rank.path) {
                admitted += 1;
                bytes = bytes.saturating_add(charge);
            }
        }
        (admitted, bytes)
    }

    fn count_retained_primary(&mut self) -> (usize, usize, usize) {
        let mut hidden_rows = 0_usize;
        let mut hidden_bytes = 0_usize;
        let mut omitted_packed_bytes = 0_usize;
        for (path, entry) in &self.current.entries {
            let file = &self.index.files.0[path.as_str()];
            if let Some(measures) = self.primary.for_language(file.language) {
                measures.retained += 1;
            }
            if let Some(anchor) = &entry.primary_rows {
                hidden_rows = hidden_rows.saturating_add(anchor.hidden_rows);
                hidden_bytes = hidden_bytes.saturating_add(anchor.hidden_bytes);
                omitted_packed_bytes =
                    omitted_packed_bytes.saturating_add(anchor.omitted_packed_bytes);
            }
        }
        (hidden_rows, hidden_bytes, omitted_packed_bytes)
    }

    fn retain_units(&mut self) -> usize {
        let mut slots = 0_usize;
        let mut units = BTreeMap::new();
        for entry in self.current.entries.values() {
            for claim in &entry.units {
                units.entry(claim.unit()).or_insert_with(|| {
                    self.checks
                        .units
                        .stamp(claim)
                        .expect("retained normalized unit was checked")
                });
                slots = slots.saturating_add(claim.count());
            }
        }
        self.current.units = units.into_values().collect();
        slots
    }

    #[rift_tracing::timed("analysis.static_replay_finish", component = "analysis")]
    pub(super) fn finish(mut self) -> Arc<StaticReplay> {
        let (reserved_ecmascript_files, reserved_ecmascript_bytes) = self.promote_ecmascript();
        let compressed_positive_reads = self.retain_units();
        let (retained_edge_only_rows, retained_edge_only_bytes, omitted_packed_primary_bytes) =
            self.count_retained_primary();
        let shared = self
            .previous
            .filter(|previous| self.current.same_entries(previous));
        let (probe_slots, probe_bytes, unshared_probe_bytes) = self.proofs.probes.measurements();
        let unit_bytes = self.proofs.units.bytes();
        let standalone_bytes = self
            .current
            .standalone_charge(probe_bytes.saturating_add(unit_bytes));
        if let Some(previous) = shared {
            self.current.graph_reads = Arc::clone(&previous.graph_reads);
        } else {
            self.current.intern_paths(self.previous);
            self.current.graph_reads = self.proofs.probes.into_ordered();
        }
        // The late Rust passes read the Rust files, the Rust namespaces and graph rows of
        // Rust units, which are unchanged when the namespaces are carried. They also read
        // call parent sites and extern candidates, which the held output compares itself.
        self.current.rust_settled = self.index.rust_carried && self.rust_matches;
        let rust = RustReuse::of(self.index, &self.current.rust_tables);
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.static_replay",
            reused_files = self.reused,
            reused_rust_files = self.reused_rust,
            restored_files = self.restored,
            reused_rust_path_files = self.reused_rust_paths,
            reused_declaration_files = self.reused_declarations,
            retained_declaration_files = self.current.declarations.len(),
            reused_scope_files = self.index.javascript.reused_scopes,
            retained_scope_files = self.current.scopes.len(),
            reused_rust_imports = rust.imports,
            retained_rust_imports = self.current.rust_tables.imports.is_some(),
            offered_rust_import_bytes = self.current.rust_tables.import_bytes,
            reused_rust_member_types = rust.member_types,
            retained_rust_member_types = self.current.rust_tables.member_types.is_some(),
            offered_rust_member_bytes = self.current.rust_tables.member_bytes,
            rust_module_files_reused = rust.module_files,
            rust_module_bytes = rust.module_bytes,
            reused_rust_returns = rust.returns,
            rust_namespaces_built = self.index.rust_namespaces.get().is_some(),
            recomputed_rust_files = self.rust_recomputed,
            shifted_rust_files = self.shifted.len(),
            reused_rust_passes = self.reused_rust_passes,
            rust_settled = self.current.rust_settled,
            rust_carried = self.index.rust_carried,
            retained_rust_return_bytes = self.current.rust_tables.returns.as_ref().map_or(0, |returns| returns.measured_size()),
            retained_rust_path_files = self.current.rust_references.len(),
            recomputed_files = self.recomputed,
            reused_work = self.reused_work,
            recomputed_work = self.recomputed_work,
            recorded_file_reads_max = self.recorded_file_reads_max,
            retained_files = self.current.entries.len(),
            reserved_ecmascript_files,
            reserved_ecmascript_bytes,
            reserved_ecmascript_evictions = self.reserved_evictions,
            retained_edge_only_rows,
            retained_edge_only_bytes,
            omitted_packed_primary_bytes,
            retained_bytes = self.current.bytes,
            standalone_entry_bytes = standalone_bytes,
            graph_reads = self.current.graph_reads.len(),
            graph_probe_slots = probe_slots,
            retained_graph_probe_bytes = probe_bytes,
            unshared_graph_probe_bytes = unshared_probe_bytes,
            shared_graph_reads = shared.is_some(),
            invalid_graph_reads = self.checks.invalid_targets.len(),
            invalid_graph_units = self.checks.invalid_units.len(),
            compressed_positive_reads,
            retained_positive_units = self.current.units.len(),
            retained_positive_unit_bytes = unit_bytes,
            carried_graph_reads = self.checks.carried_graph_reads,
            reused_primary_selection = self.reuse_primary_selection,
            primary = ?self.primary,
            "Resolved captured static sources"
        );
        Arc::new(StaticReplay {
            #[cfg(test)]
            reused: self.reused,
            #[cfg(test)]
            reused_rust: self.reused_rust,
            #[cfg(test)]
            restored: self.restored,
            #[cfg(test)]
            reused_rust_paths: self.reused_rust_paths,
            #[cfg(test)]
            reused_declarations: self.reused_declarations,
            #[cfg(test)]
            reused_scopes: self.index.javascript.reused_scopes,
            #[cfg(test)]
            reused_rust_imports: rust.imports,
            #[cfg(test)]
            reused_rust_member_types: rust.member_types,
            #[cfg(test)]
            reused_rust_module_files: rust.module_files,
            #[cfg(test)]
            reused_rust_returns: rust.returns,
            #[cfg(test)]
            unrecorded_typescript_location_hits: self.primary.typescript.unrecorded_location_hits,
            #[cfg(test)]
            carried_graph_reads: self.checks.carried_graph_reads,
            #[cfg(test)]
            reserved_ecmascript_files,
            #[cfg(test)]
            built_rust_namespaces: self.index.rust_namespaces.get().is_some(),
            #[cfg(test)]
            reused_rust_passes: self.reused_rust_passes,
            #[cfg(test)]
            recomputed_rust: self.rust_recomputed,
            #[cfg(test)]
            shifted_rust: self.shifted.len(),
            ..self.current
        })
    }
}

impl StaticReplay {
    /// The files whose recorded passes read any of `paths`: the primary pass and the
    /// deferred Rust passes each record the files, the graph declarations and the syntax
    /// units they read, and a reuse is checked against them before it is taken.
    pub(crate) fn readers_of<'a>(
        &'a self,
        paths: &'a BTreeSet<&str>,
    ) -> impl Iterator<Item = &'a ProjectPath> + 'a {
        let primary = self.entries.iter();
        let deferred = self
            .rust_references
            .iter()
            .map(|((path, _), held)| (path, &held.result));
        primary
            .chain(deferred)
            .filter_map(move |(path, entry)| entry.reads_any(paths).then_some(path))
    }

    /// Whether this publication records the Rust context its late Rust passes read.
    pub(super) fn records_rust(&self) -> bool {
        self.rust.is_some()
    }

    fn unit_stamp(&self, unit: &SourceUnitId) -> Option<&UnitStamp> {
        let position = self
            .units
            .binary_search_by(|stamp| stamp.unit().cmp(unit))
            .ok()?;
        self.units.get(position)
    }

    fn retain_rust_tables(
        index: &Index<'_>,
        context: Option<&RustContext>,
        previous: Option<&Self>,
    ) -> (RustTables, usize) {
        let mut tables = RustTables::default();
        if context.is_none() {
            return (tables, 0);
        }
        let Some(rust) = index.rust_namespaces.get() else {
            // The carried namespaces equal the earlier ones, and so do their tables.
            return previous.map_or((tables, 0), |previous| {
                let tables = previous.rust_tables.clone();
                let bytes = tables.retained_bytes();
                (tables, bytes)
            });
        };

        if let Some(size) = rust.imports.measured_size() {
            tables.import_bytes = size;
            if size <= RETAINED_RUST_IMPORT_BYTES_MAX {
                tables.imports = Some(Arc::clone(&rust.imports));
            }
        }
        if let Some(members) = &rust.member_types {
            tables.member_bytes = members.measured_size();
            if tables.member_bytes <= RETAINED_RUST_MEMBER_BYTES_MAX {
                tables.member_types = Some(Arc::clone(members));
            }
        }
        tables.returns = rust.returns.as_ref().map(Arc::clone);
        if !rust.emissions.is_empty() {
            tables.emissions = Some(Arc::clone(&rust.emissions));
        }
        let bytes = tables.retained_bytes();
        (tables, bytes)
    }

    /// The import, member and return tables depend on the complete Rust set plus its
    /// placement, manifest conditions and package binding admissions.
    pub(super) fn rust_tables_for(
        &self,
        files: &BTreeMap<&str, File<'_>>,
        namespace: &ModulePlacementInput<'_>,
    ) -> Option<PreparedRust<'_>> {
        let imports = self.rust_tables.imports.as_ref();
        let member_types = self.rust_tables.member_types.as_ref();
        let returns = self.rust_tables.returns.as_ref();
        let context = RustContext::captured(namespace)?;
        if self.rust.as_ref() != Some(&context) {
            return None;
        }
        let mut prior = self.rust_paths.iter();
        let complete = files
            .values()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
            .all(|file| {
                prior.next().is_some_and(|path| {
                    path == file.document.path
                        && self
                            .sources
                            .get(path)
                            .and_then(Option::as_ref)
                            .is_some_and(|held| held.matches(file))
                })
            })
            && prior.next().is_none();
        Some(PreparedRust {
            emissions: self.rust_tables.emissions.as_deref().map(|emissions| {
                if complete {
                    super::rust::PriorEmissions::Complete(emissions)
                } else {
                    super::rust::PriorEmissions::PerFile(self)
                }
            }),
            imports: complete.then_some(imports).flatten(),
            member_types: complete.then_some(member_types).flatten(),
            returns: complete.then_some(returns).flatten(),
        })
    }

    /// The tables a namespace build on first use reuses.
    pub(super) fn carried_rust_tables(&self) -> RustTables {
        self.rust_tables.clone()
    }

    /// The work of the earlier Rust namespaces when this publication may carry every Rust
    /// result: the same Rust paths with the same syntax, content, placement and package
    /// admissions, the same Rust context, graph rows of every Rust unit carried unmoved,
    /// and recorded late Rust passes.
    pub(super) fn rust_carry_for(
        &self,
        graph: &NormalizedGraph,
        files: &BTreeMap<&str, File<'_>>,
        namespace: &ModulePlacementInput<'_>,
    ) -> Option<usize> {
        let used = self.rust_namespace_used?;
        self.rust_late.as_ref()?;
        let context = RustContext::captured(namespace)?;
        if self.rust.as_ref() != Some(&context) {
            return None;
        }
        let moved = graph.carried_units_from(self.publication.as_ref()?)?;
        let mut prior = self.rust_paths.iter();
        let complete = files
            .values()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
            .all(|file| {
                prior.next().is_some_and(|path| {
                    path == file.document.path
                        && !moved.contains(file.document.placement.unit())
                        && self
                            .sources
                            .get(path)
                            .and_then(Option::as_ref)
                            .is_some_and(|held| held.matches(file))
                })
            })
            && prior.next().is_none();
        complete.then_some(used)
    }

    pub(super) fn rust_emissions_for(&self, file: &File<'_>) -> Option<&Arc<FileEmissions>> {
        let emissions = self
            .rust_tables
            .emissions
            .as_ref()?
            .file(file.document.path)?;
        self.sources
            .get(file.document.path)?
            .as_ref()?
            .matches(file)
            .then_some(emissions)
    }

    fn retain_scopes(
        index: &Index<'_>,
        sources: &BTreeMap<ProjectPath, Option<Arc<Source>>>,
    ) -> (BTreeMap<ProjectPath, Arc<Scopes>>, usize) {
        let mut scopes = BTreeMap::new();
        let mut bytes = 0_usize;
        for (&path, scope) in &index.javascript.scopes {
            if sources.get(path).is_some_and(Option::is_some)
                && let Some(file) = index
                    .files
                    .0
                    .get(path)
                    .filter(|file| Scopes::reusable(file))
            {
                let total = bytes.saturating_add(scope.bytes());
                if total <= RETAINED_SCOPE_BYTES_MAX {
                    bytes = total;
                    scopes.insert(file.document.path.clone(), Arc::clone(scope));
                }
            }
        }
        (scopes, bytes)
    }

    pub(super) fn scopes_for(&self, file: &File<'_>, work: &mut Work) -> Option<&Arc<Scopes>> {
        let path = file.document.path;
        let scopes = self.scopes.get(path)?;
        if !Scopes::reusable(file)
            || !self
                .sources
                .get(path)?
                .as_ref()?
                .same_syntax_and_content(file.document)
        {
            return None;
        }
        work.used = work.used.saturating_add(scopes.used);
        Some(scopes)
    }

    pub(super) fn declarations_for(
        &self,
        document: &StaticSource<'_>,
    ) -> Option<&Arc<Declarations>> {
        let lookup = self.declarations.get(document.path)?;
        let prior = self.sources.get(document.path)?.as_ref()?;
        let current = document.replay_facts?;
        (std::ptr::eq(prior.facts.as_ptr(), document.facts)
            && std::ptr::eq(current.as_ref(), document.facts))
        .then_some(lookup)
    }

    fn note_removed_sources<'snapshot>(
        &'snapshot self,
        files: &Files<'_>,
        changed: &mut BTreeSet<&'snapshot str>,
    ) {
        changed.extend(
            self.sources
                .keys()
                .map(ProjectPath::as_str)
                .filter(|path| !files.0.contains_key(path)),
        );
    }

    /// Whether the Rust namespace lookups, which the passes do not record, answer as they did
    /// for this publication: the same Rust context and paths, and no Rust path changed but by a
    /// body edit. A body edit adds, removes or changes no declaration, `use`, macro or scope
    /// row apart from its position, so no namespace key answers with another declaration. Each
    /// changed path, shifted or not, stays in `changed`: its own passes run again, and every
    /// entry that read it is refused through its recorded files, unit claims and graph reads.
    fn shares_rust_context(
        &self,
        context: Option<&RustContext>,
        paths: &[ProjectPath],
        changed: &BTreeSet<&str>,
        shifted: &BTreeSet<&str>,
    ) -> bool {
        context.is_some()
            && self.rust.as_ref() == context
            && self.rust_paths == paths
            && !paths
                .iter()
                .any(|path| changed.contains(path.as_str()) && !shifted.contains(path.as_str()))
    }

    /// A full cache already selected the most useful passes from this inventory.
    /// The omitted files are resolved again but need no new recording while the
    /// selection is stable. Changed files and invalid graph probes reopen admission
    /// when they exceed a share of the inventory. Held entries still validate every input.
    fn can_reuse_primary_selection(&self, files: usize, changed_inputs: usize) -> bool {
        const HEADROOM: usize = RETAINED_BYTES_MAX / 16;
        const INPUTS_PER_CHANGE: usize = 32;
        self.bytes >= RETAINED_BYTES_MAX - HEADROOM
            && changed_inputs <= (files / INPUTS_PER_CHANGE).max(1)
    }

    /// Every retained probe is held by a primary or deferred Rust entry. Identical entry
    /// Arcs therefore carry the complete shared probe slice to the next publication.
    fn same_entries(&self, previous: &Self) -> bool {
        self.entries.len() == previous.entries.len()
            && self
                .entries
                .iter()
                .zip(&previous.entries)
                .all(|((path, entry), (old_path, old))| path == old_path && Arc::ptr_eq(entry, old))
            && self.rust_references.len() == previous.rust_references.len()
            && self
                .rust_references
                .iter()
                .zip(&previous.rust_references)
                .all(|((path, entry), (old_path, old))| {
                    path == old_path && Arc::ptr_eq(&entry.result, &old.result)
                })
    }

    #[cfg(test)]
    pub(crate) fn saturate_without(&mut self, path: &str) {
        assert!(self.entries.remove(path).is_some());
        self.bytes = RETAINED_BYTES_MAX;
    }

    #[cfg(test)]
    pub(super) fn limit_for_primary(&self, paths: &[&str]) -> usize {
        let mut proofs = Proofs::default();
        paths
            .iter()
            .fold(2 * std::mem::size_of::<usize>(), |bytes, path| {
                let entry = &self.entries[*path];
                bytes + entry.direct_bytes + proofs.acquire(entry).expect("same graph")
            })
    }

    #[cfg(test)]
    pub(super) fn shares_probe(&self, first: &str, second: &str) -> bool {
        self.entries[first].targets.iter().any(|first| {
            self.entries[second]
                .targets
                .iter()
                .any(|second| Arc::ptr_eq(first, second))
        })
    }

    #[cfg(test)]
    pub(super) fn has_live_primary_rows(&self, path: &str) -> bool {
        self.entries[path]
            .primary_rows
            .as_ref()
            .is_some_and(|anchor| anchor.rows.strong_count() != 0)
    }

    #[cfg(test)]
    pub(crate) fn compacted_positive_reads_for(&self, path: &str) -> usize {
        self.entries[path].units.iter().map(UnitClaim::count).sum()
    }

    #[cfg(test)]
    pub(super) fn references_probe_target(&self, path: &str) -> bool {
        let unit = self.sources[path]
            .as_ref()
            .expect("recorded source")
            .placement
            .unit();
        self.entries[path]
            .portable(unit, self, None)
            .is_some_and(|entry| entry.primary.occurrences.references_probe_target())
    }

    /// Whether this publication added the late Rust output held by `previous`.
    #[cfg(test)]
    pub(crate) fn carries_rust_late_from(&self, previous: &Self) -> bool {
        self.rust_late
            .as_ref()
            .zip(previous.rust_late.as_ref())
            .is_some_and(|(current, previous)| Arc::ptr_eq(current, previous))
    }

    #[cfg(test)]
    pub(super) fn holds_primary(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    /// Whether this publication holds the very primary entry `previous` held for `path`.
    #[cfg(test)]
    pub(super) fn holds_same_primary(&self, previous: &Self, path: &str) -> bool {
        self.entries
            .get(path)
            .zip(previous.entries.get(path))
            .is_some_and(|(current, previous)| Arc::ptr_eq(current, previous))
    }

    /// The retained size, the retained size once every held declaration table is already
    /// counted elsewhere, and the number of those tables.
    #[cfg(test)]
    pub(super) fn retained_beside_declarations(&self) -> (usize, usize, usize) {
        let (total, _) = self.retained_size(get_size2::StandardTracker::new());
        let mut tracker = get_size2::StandardTracker::new();
        for lookup in self.declarations.values() {
            get_size2::GetSizeTracker::track(&mut tracker, Arc::as_ptr(lookup).cast::<()>());
        }
        let (rest, _) = self.retained_size(tracker);
        (total, rest, self.declarations.len())
    }

    /// Offers, in order, the primary pass of each held source to an empty ECMAScript tier
    /// under the path beside it, and answers the paths the tier keeps with their charged
    /// bytes.
    #[cfg(test)]
    pub(super) fn ecmascript_tier_keeps(
        &self,
        offered: &[(ProjectPath, &str)],
    ) -> (Vec<ProjectPath>, usize) {
        let mut tier = EcmascriptTier::default();
        for (path, source) in offered {
            tier.offer(path, &self.entries[*source]);
        }
        let kept = tier.ranks().map(|rank| rank.path.clone()).collect();
        (kept, tier.charged_bytes())
    }

    #[cfg(test)]
    pub(super) fn shares_graph_reads(&self, previous: &Self) -> bool {
        Arc::ptr_eq(&self.graph_reads, &previous.graph_reads)
    }

    fn ranked_entry(&self, path: &ProjectPath, pass: Pass) -> (&Entry, usize) {
        match pass {
            Pass::Primary => (&self.entries[path], 0),
            Pass::Rust(pass) => {
                let entry = &self.rust_references[&(path.clone(), pass)];
                (&entry.result, entry.extra_bytes())
            }
        }
    }

    fn standalone_charge(&self, probe_bytes: usize) -> usize {
        let (direct, standalone) = self
            .entries
            .values()
            .chain(self.rust_references.values().map(|phase| &phase.result))
            .fold((0_usize, 0_usize), |(direct, standalone), entry| {
                (
                    direct.saturating_add(entry.direct_bytes),
                    standalone.saturating_add(entry.bytes),
                )
            });
        self.bytes
            .saturating_sub(direct)
            .saturating_sub(probe_bytes)
            .saturating_add(standalone)
    }

    /// Shares one path allocation per path across the held entries. The paths of entries
    /// carried unchanged from `previous` go first, so a carried entry keeps its allocation
    /// rather than being copied to adopt the path of a recomputed one.
    #[rift_tracing::timed("analysis.static_replay_intern_paths", component = "analysis")]
    fn intern_paths(&mut self, previous: Option<&Self>) {
        let mut paths = BTreeSet::<Arc<str>>::new();
        if let Some(previous) = previous {
            let carried = self
                .entries
                .iter()
                .filter(|(path, entry)| {
                    previous
                        .entries
                        .get(*path)
                        .is_some_and(|old| Arc::ptr_eq(old, entry))
                })
                .map(|(_, entry)| entry)
                .chain(
                    self.rust_references
                        .iter()
                        .filter(|(key, entry)| {
                            previous
                                .rust_references
                                .get(*key)
                                .is_some_and(|old| Arc::ptr_eq(&old.result, &entry.result))
                        })
                        .map(|(_, entry)| &entry.result),
                );
            for entry in carried {
                for path in &entry.files {
                    paths.insert(Arc::clone(path));
                }
            }
        }
        let rust_entries = self
            .rust_references
            .values_mut()
            .map(|entry| &mut entry.result);
        for entry in self.entries.values_mut().chain(rust_entries) {
            let files = entry
                .files
                .iter()
                .map(|path| {
                    if let Some(held) = paths.get(path.as_ref()) {
                        Arc::clone(held)
                    } else {
                        paths.insert(Arc::clone(path));
                        Arc::clone(path)
                    }
                })
                .collect::<Box<_>>();
            if !files
                .iter()
                .zip(&entry.files)
                .all(|(left, right)| Arc::ptr_eq(left, right))
            {
                Arc::make_mut(entry).files = files;
            }
        }
    }
}

fn validate_graph_reads<'index>(
    index: &Index<'_>,
    previous: Option<&'index StaticReplay>,
    changed: &BTreeSet<&str>,
) -> (BTreeSet<&'index ContributionReference>, usize) {
    let Some(previous) = previous else {
        return (BTreeSet::new(), 0);
    };
    rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.static_graph_check",
        {
            let stable_units = previous
                .publication
                .as_ref()
                .and_then(|publication| index.graph.carried_units_from(publication))
                .map(|moved| {
                    index
                        .files
                        .0
                        .values()
                        .filter_map(|file| {
                            let path = file.document.path.as_str();
                            let unit = file.document.placement.unit();
                            (unit.resolver().as_str() == "project"
                                && unit.key().as_str() == path
                                && !changed.contains(path)
                                && !moved.contains(unit))
                            .then_some(unit)
                        })
                        .collect::<HashSet<_>>()
                });
            let classify = |read: &'index Arc<GraphRead>| {
                if stable_units.as_ref().is_some_and(|units| {
                    read.expected
                        .as_ref()
                        .is_some_and(|(_, binding)| units.contains(binding.unit()))
                }) {
                    return (None, 1);
                }
                ((!read.matches(index)).then_some(&read.reference), 0)
            };
            let fold = |(mut invalid, count): (Vec<&'index ContributionReference>, usize),
                        (reference, carried)| {
                invalid.extend(reference);
                (invalid, count + carried)
            };
            #[cfg(feature = "parallel")]
            let (invalid, carried) = {
                use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
                previous
                    .graph_reads
                    .par_iter()
                    .map(classify)
                    .fold(|| (Vec::new(), 0), fold)
                    .reduce(
                        || (Vec::new(), 0),
                        |(mut first, first_count), (second, second_count)| {
                            first.extend(second);
                            (first, first_count + second_count)
                        },
                    )
            };
            #[cfg(not(feature = "parallel"))]
            let (invalid, carried) = previous
                .graph_reads
                .iter()
                .map(classify)
                .fold((Vec::new(), 0), fold);
            (invalid.into_iter().collect(), carried)
        }
    )
}

/// The owned portion of a primary file pass, before the ordered supplemental passes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Primary {
    source_identity: FileKey,
    occurrences: Occurrences,
    rust_pattern_locals: BTreeSet<rift_protocol::identity::SymbolAddress>,
    external: Vec<ExternalOccurrence>,
    external_references: Option<Vec<rift_syntax::StaticReference>>,
    lexical_alias_candidates: Option<Vec<StaticCall>>,
    assigned_members: Option<Vec<AssignedMemberSite>>,
    namespace_type_sites: Option<Vec<ByteRange>>,
    extern_candidates: Option<Vec<StaticCall>>,
    call_parent_sites: Option<BTreeSet<ByteRange>>,
    edge_calls: Option<EdgeCallCoverage>,
    omitted: BTreeMap<EdgeKind, u64>,
    analyzed_sources: usize,
    unresolved_sites: usize,
    deferred: Option<Deferred>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Deferred {
    JavaScript {
        reads: ParameterReads,
        file_module: bool,
    },
    Rust {
        pass: RustReferencePass,
        macro_imports: Vec<ByteRange>,
    },
}

impl Deferred {
    fn replay<'source>(self) -> DeferredReferences<'source> {
        match self {
            Self::JavaScript { reads, file_module } => {
                DeferredReferences::EcmaScriptParameters { reads, file_module }
            }
            Self::Rust {
                pass,
                macro_imports,
            } => DeferredReferences::Rust {
                pass,
                macro_imports,
            },
        }
    }
}

impl Primary {
    fn capture(
        file: &File<'_>,
        result: &FileResolution<'_>,
        probes: &[Arc<GraphRead>],
    ) -> Option<Self> {
        let deferred = match &result.deferred_references {
            Some(DeferredReferences::EcmaScriptParameters { reads, file_module }) => {
                Some(Deferred::JavaScript {
                    reads: reads.clone(),
                    file_module: *file_module,
                })
            }
            Some(DeferredReferences::Rust {
                pass,
                macro_imports,
            }) => Some(Deferred::Rust {
                pass: *pass,
                macro_imports: macro_imports.clone(),
            }),
            None => None,
            _ => return None,
        };
        let resolution = &result.resolution;
        let unit = file.document.placement.unit();
        let source_identity = file.document.facts.source_identity()?.clone();
        let occurrences = Occurrences::capture(
            [
                resolution.occurrences.unsealed(),
                &resolution.deferred_literal_containment,
                &resolution.deferred_scoped_javascript_lexical,
                &resolution.deferred_typescript_union_properties,
            ],
            unit,
            &source_identity,
            probes,
        )?;
        Some(Self {
            source_identity,
            occurrences,
            rust_pattern_locals: resolution.rust_pattern_locals.clone(),
            external: resolution.external.clone(),
            external_references: one_unit(&resolution.external_references, file.document.path)
                .ok()?,
            lexical_alias_candidates: one_unit(
                &resolution.javascript_lexical_alias_candidates,
                unit,
            )
            .ok()?,
            assigned_members: one_unit(&resolution.javascript_assigned_members, unit).ok()?,
            namespace_type_sites: one_unit(&resolution.typescript_namespace_type_sites, unit)
                .ok()?,
            extern_candidates: one_unit(&resolution.rust_extern_candidates, unit).ok()?,
            call_parent_sites: one_unit(&resolution.rust_call_parent_sites, unit).ok()?,
            edge_calls: one_unit(&resolution.edge_calls, unit).ok()?,
            omitted: resolution.omitted.clone(),
            analyzed_sources: resolution.analyzed_sources,
            unresolved_sites: resolution.unresolved_sites,
            deferred,
        })
    }

    fn valid(&self, source: &str, unit: &SourceUnitId, probes: &[Arc<GraphRead>]) -> bool {
        let range = |range: &ByteRange| codec::valid_range(source, range.start, range.end);
        let call = |call: &StaticCall| {
            range(&call.range)
                && range(&call.callee_range)
                && match &call.callee {
                    rift_syntax::StaticCallee::Member { receiver, member } => {
                        range(receiver) && range(member)
                    }
                    _ => true,
                }
        };
        self.occurrences.valid(source, probes)
            && self.external.iter().all(|external| {
                let span = external.binding.range();
                external.binding.unit() == unit
                    && external.source_identity == self.source_identity
                    && codec::valid_range(source, span.start(), span.end())
                    && range(&external.callee_range)
            })
            && self
                .external_references
                .iter()
                .flatten()
                .all(|reference| range(&reference.target))
            && self.lexical_alias_candidates.iter().flatten().all(call)
            && self.extern_candidates.iter().flatten().all(call)
            && self
                .assigned_members
                .iter()
                .flatten()
                .all(|site| match site {
                    AssignedMemberSite::Call(site) => call(site),
                    AssignedMemberSite::Read(site) => range(site),
                })
            && self.namespace_type_sites.iter().flatten().all(range)
            && self.call_parent_sites.iter().flatten().all(range)
            && self
                .edge_calls
                .as_ref()
                .is_none_or(|coverage| coverage.unresolved.iter().all(range))
            && self
                .deferred
                .as_ref()
                .is_none_or(|deferred| match deferred {
                    Deferred::JavaScript { reads, .. } => {
                        reads.functions.iter().chain(&reads.methods).all(range)
                    }
                    Deferred::Rust { macro_imports, .. } => macro_imports.iter().all(range),
                })
    }

    fn append_into<'source>(
        &self,
        file: &File<'source>,
        probes: &[Arc<GraphRead>],
        resolution: &mut StaticResolution,
        include_primary: bool,
    ) -> Option<DeferredReferences<'source>> {
        let unit = file.document.placement.unit();
        let mut primary = Vec::with_capacity(if include_primary {
            self.occurrences.primary_len()
        } else {
            0
        });
        self.occurrences.append(
            unit,
            &self.source_identity,
            probes,
            [
                include_primary.then_some(&mut primary),
                Some(&mut resolution.deferred_literal_containment),
                Some(&mut resolution.deferred_scoped_javascript_lexical),
                Some(&mut resolution.deferred_typescript_union_properties),
            ],
        );
        if include_primary {
            resolution.occurrences.append(&mut primary);
        }
        resolution
            .rust_pattern_locals
            .extend(self.rust_pattern_locals.iter().cloned());
        resolution.external.extend_from_slice(&self.external);
        append_unit(
            &mut resolution.external_references,
            file.document.path,
            self.external_references.as_ref(),
        );
        append_unit(
            &mut resolution.javascript_lexical_alias_candidates,
            unit,
            self.lexical_alias_candidates.as_ref(),
        );
        append_unit(
            &mut resolution.javascript_assigned_members,
            unit,
            self.assigned_members.as_ref(),
        );
        append_unit(
            &mut resolution.typescript_namespace_type_sites,
            unit,
            self.namespace_type_sites.as_ref(),
        );
        append_unit(
            &mut resolution.rust_extern_candidates,
            unit,
            self.extern_candidates.as_ref(),
        );
        append_unit(
            &mut resolution.rust_call_parent_sites,
            unit,
            self.call_parent_sites.as_ref(),
        );
        resolution.add_file_counts(
            self.omitted.iter().map(|(&kind, &count)| (kind, count)),
            self.analyzed_sources,
            self.unresolved_sites,
        );
        if let Some(coverage) = resolution.edge_calls.get_mut(unit) {
            if let Some(held) = &self.edge_calls {
                coverage.unresolved.extend_from_slice(&held.unresolved);
            }
            for (&kind, &count) in &self.omitted {
                coverage.add_omission(kind, count);
            }
        }
        self.deferred.clone().map(Deferred::replay)
    }
}

/// A primary projection names only the current unit. A pass creating another unit is
/// resolved normally, preserving that unit's participation in the ordered joins.
fn one_unit<K: Ord, V: Clone>(values: &BTreeMap<K, V>, unit: &K) -> Result<Option<V>, ()> {
    match values.len() {
        0 => Ok(None),
        1 => values.get(unit).cloned().map(Some).ok_or(()),
        _ => Err(()),
    }
}

fn append_unit<K: Clone + Ord, V: Clone>(map: &mut BTreeMap<K, V>, unit: &K, value: Option<&V>) {
    if let Some(value) = value {
        map.insert(unit.clone(), value.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_replay_context_keys_manifests_by_captured_identity() -> Result<(), rift_error::RiftError>
    {
        let path = ProjectPath::new("Cargo.toml")?;
        let language = ShippedLanguage::Rust.language();
        let namespace = rift_protocol::identity::SymbolNamespace::Local;
        let source = crate::PackageSource::new(&path, "[package]\nname='app'\nversion='0.1.0'\n");
        let digest = crate::test_capture::digest(source.text());
        let files = [source.with_identity(&digest)];
        let input = ModulePlacementInput::project(
            &namespace,
            &language,
            &files,
            &[],
            &[],
            crate::ExactPackageLimits::new(10, 1024),
        )?;
        let context = RustContext::captured(&input).expect("captured manifest");
        assert_eq!(context.manifests, [(path.clone(), digest.clone())]);
        let input = ModulePlacementInput::project(
            &namespace,
            &language,
            &[],
            &files,
            &[],
            crate::ExactPackageLimits::new(10, 1024),
        )?;
        assert_eq!(
            RustContext::captured(&input)
                .expect("context manifest")
                .manifests,
            [(path, digest)]
        );
        Ok(())
    }
}
