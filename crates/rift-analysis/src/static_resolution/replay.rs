//! Reuses primary passes while their observed inputs still answer identically.

mod answers;
pub(super) mod askers;
pub(super) mod changed_rows;
pub(super) mod codec;
mod ecmascript_tier;
pub(super) mod lookups;
mod occurrences;
pub(super) mod packages;
mod probes;
pub(super) mod python;
mod retained_size;
mod shared_map;
mod units;

use rift_syntax::ShippedLanguage;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, Weak};

use rift_core::{ContributionReference, DeclarationBinding, FileKey, ProjectPath, SourceUnitId};
use rift_protocol::read::EdgeKind;
use rift_provider::{NormalizedGraph, NormalizedTarget, PublicationSet};
use rift_syntax::{
    ByteRange, DocumentPlacement, RustSymbolKind, StaticCall, SyntaxFacts, SyntaxLimits,
};

use crate::analyzer::module::{CargoManifests, CargoTargets, ManifestChanges};
use crate::{ModulePlacementInput, RustTarget};

use super::javascript::ModuleContext;
use super::javascript_scopes::Scopes;
use super::javascript_stages::{EcmaScriptPasses, EcmaScriptStep, valid_steps};
use super::occurrence_rows::{PRIMARY_ROWS_HEADER, PrimaryRows, hidden_usage_charge, shrink_spare};
use super::python_edges::{PythonPasses, PythonStep};
use super::rust::{
    Imports, ModuleSelection, PreparedMembers, PreparedReturns, PreparedRust, PriorModules,
    RustLate, RustLateInputs, StatedRows,
};
use super::{
    Declarations, DeferredReferences, EdgeCallCoverage, ExternalOccurrence, File, FileResolution,
    Index, RustReferencePass, StaticOccurrence, StaticResolution, StaticSource, Target, Work,
    binding_matches, each_position,
};
pub(crate) use crate::StaticReplaySource;
use answers::{Answers, Differing};
use askers::{Asker, AskerId, Askers, Question, Questions, Step};
use changed_rows::ChangedRows;
use ecmascript_tier::EcmascriptTier;
use lookups::{Asking, Interned, TableGroup, TableName};
use occurrences::Occurrences;
use packages::{JavaScriptContext, PackageQuestion};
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
    targets: BTreeMap<ContributionReference, Observed>,
    locations: BTreeMap<(usize, usize), Option<TargetBinding>>,
    location_hits: usize,
    /// The questions put to the tables, which have their own bound.
    asking: Asking,
    uncached: bool,
}

/// The state of a declaration in the graph as a step read it.
struct Observed {
    state: Option<TargetBinding>,
    /// See [`GraphRead::follows`].
    follows: bool,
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

impl Reads {
    fn file(&mut self, path: &str) {
        if path != self.path && !self.files.contains(path) {
            self.files.insert(path.to_owned());
        }
    }

    /// Everything the step read, for the index of askers.
    fn questions(&mut self) -> Questions {
        let files = self.files.iter().map(|path| path.as_str().into());
        let targets = self
            .targets
            .iter()
            .map(|(reference, read)| (reference, read.state.as_ref()));
        let mut questions = read_questions(files, targets);
        questions.extend(std::mem::take(&mut self.asking).finish());
        questions.into()
    }
}

/// The questions that stand for files and for declarations in the graph.
fn read_questions<'read>(
    files: impl Iterator<Item = Arc<str>>,
    targets: impl Iterator<Item = (&'read ContributionReference, Option<&'read TargetBinding>)>,
) -> Vec<Arc<Question>> {
    let mut units = BTreeSet::new();
    let mut unplaced = Vec::new();
    for (reference, state) in targets {
        match state {
            Some((_, binding)) => {
                units.insert(binding.unit());
            }
            None => unplaced.push(Question::Unplaced(reference.clone())),
        }
    }
    let units = units.into_iter().map(|unit| Question::Unit(unit.clone()));
    let questions = files.map(Question::File).chain(units).chain(unplaced);
    questions.map(Arc::new).collect()
}

fn record<R>(
    path: &str,
    interned: Option<&Arc<Interned>>,
    resolve: impl FnOnce() -> R,
) -> (R, Reads) {
    Recording::run(
        Reads {
            path: path.to_owned(),
            asking: Asking::of(interned),
            ..Reads::default()
        },
        resolve,
    )
}

/// Runs what the file at `path` adds to the tables at one stage, and lists what it read
/// for `Askers::register`: every question put to a table, misses included, and every file
/// it read or whose declaration a row it got names. The file at `path` itself is left out,
/// since each of its steps runs again after an edit of it.
///
/// There is no list for a step that went through all files or read more files than one
/// step can list. Such a step runs in every publication.
///
/// The tables must not change while steps of one stage run, and `interned` is that stage's.
pub(super) fn record_step<R>(
    path: &str,
    interned: &Arc<Interned>,
    run: impl FnOnce() -> R,
) -> (R, Option<Questions>) {
    let (result, mut reads) = Recording::run(
        Reads {
            path: path.to_owned(),
            asking: Asking::filling(interned),
            ..Reads::default()
        },
        run,
    );
    let questions = (!reads.uncached).then(|| reads.questions());
    (result, questions)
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

/// Runs work that belongs to the whole index inside a file pass, without recording it there.
pub(super) fn unobserved<R>(prepare: impl FnOnce() -> R) -> R {
    struct Held(Option<Reads>);

    impl Drop for Held {
        fn drop(&mut self) {
            READS.with_borrow_mut(|slot| *slot = self.0.take());
        }
    }

    let _held = Held(READS.with_borrow_mut(Option::take));
    prepare()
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
    reads(|reads| reads.file(path));
}

type TargetBinding = (NormalizedTarget, DeclarationBinding);

/// Whether `target` is a Rust module, the root of a library included. Most files of a crate
/// name its root and the modules there, whose places change with every edit of the root. A
/// pass reads which module it names and what [`lookups::record_module`] lists, but nothing
/// of the place, so its rows can take the present one ([`GraphRead::follows`]).
pub(super) fn is_rust_module(target: Target<'_>) -> bool {
    target.file.facts.shipped_language() == Some(ShippedLanguage::Rust)
        && RustSymbolKind::Module.matches(target.symbol.kind)
}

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
        let mut follows = false;
        let binding = index.observe_target(target).and_then(|(reference, state)| {
            let bound = validate(state.clone());
            follows = bound.is_some() && is_rust_module(target);
            if !reads.uncached {
                reads
                    .targets
                    .entry(reference.into_owned())
                    .and_modify(|read| read.follows &= follows)
                    .or_insert_with(|| Observed {
                        state: state.map(|(identity, binding)| (identity, binding.clone())),
                        follows,
                    });
            }
            bound
        });
        if !reads.uncached && !follows {
            reads.file(target.file.path.as_str());
        }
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
    let ((), reads) = record(file.path.as_str(), None, || {
        for symbol in file.facts.symbols() {
            let _ = occurrence_target(index, Target { file, symbol });
        }
    });
    let targets = reads.targets.into_iter();
    targets
        .map(|(reference, read)| (reference, read.state))
        .collect()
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
    /// What the features, target and flags admit of the conditional items of a Rust file.
    conditions: Box<[(ByteRange, Option<bool>)]>,
    chain_modules: Box<[(Box<str>, Option<bool>)]>,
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
            conditions: file.conditions.items.as_slice().into(),
            chain_modules: file
                .chain_modules
                .iter()
                .map(|(&module, &admitted)| (module.into(), admitted))
                .collect(),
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
                conditions: self.conditions.clone(),
                chain_modules: self.chain_modules.clone(),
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
            && self.same_conditions(file)
    }

    /// Whether the configuration admits the same conditional items of `file` as before. A
    /// manifest edit that leaves them alone changes nothing a pass reads of the file.
    fn same_conditions(&self, file: &File<'_>) -> bool {
        self.conditions.as_ref() == file.conditions.items.as_slice()
            && self.chain_modules.len() == file.chain_modules.len()
            && self
                .chain_modules
                .iter()
                .zip(&file.chain_modules)
                .all(|((held, before), (&module, now))| **held == *module && before == now)
    }
}

/// Rust resolution indexes crate names and members across the selected Rust files. Reuse
/// requires the same complete selection for those namespace lookups.
#[derive(Debug, PartialEq)]
struct RustContext {
    /// Compared by what they state.
    manifests: Arc<CargoManifests>,
    configuration: Option<(ProjectPath, Vec<String>)>,
    target: Option<RustTarget>,
    syntax: SyntaxLimits,
    owner: String,
    /// The other placements of each source several crates compile, in input order. The
    /// namespaces index the declarations of such a source at each of them.
    shared: Vec<(ProjectPath, DocumentPlacement)>,
}

impl RustContext {
    /// The files whose other placements are not those of `shared`, or whose declarations
    /// the graph can admit otherwise there: those of a unit in `moved`, or of every one
    /// when it is not known which moved.
    fn replaced_placements(
        &self,
        shared: &[StaticSource<'_>],
        moved: Option<&BTreeSet<SourceUnitId>>,
    ) -> BTreeSet<ProjectPath> {
        let mut held = BTreeMap::<_, Vec<_>>::new();
        for (path, placement) in &self.shared {
            held.entry(path).or_default().push(placement);
        }
        let mut current = BTreeMap::<_, Vec<_>>::new();
        for source in shared {
            let placements = current.entry(source.path).or_default();
            placements.push(source.placement);
        }
        let differing = current.iter().filter(|(path, placements)| {
            let unmoved = moved.is_some_and(|moved| {
                let mut units = placements.iter().map(|placement| placement.unit());
                units.all(|unit| !moved.contains(unit))
            });
            !unmoved || held.get(*path) != Some(*placements)
        });
        let gone = held.keys().filter(|path| !current.contains_key(*path));
        let differing = differing.map(|(&path, _)| path);
        differing.chain(gone.copied()).cloned().collect()
    }

    /// Whether both differ at most in their manifests and their shared sources.
    fn agrees_beside_files(&self, other: &Self) -> bool {
        self.configuration == other.configuration
            && self.target == other.target
            && self.syntax == other.syntax
            && self.owner == other.owner
    }

    fn captured(namespace: &ModulePlacementInput<'_>, shared: &[StaticSource<'_>]) -> Option<Self> {
        let owner = namespace.namespace().local_scope().ok()?;
        let manifests = namespace.cargo_manifests();
        if manifests
            .iter()
            .any(|manifest| manifest.identity().is_none())
        {
            return None;
        }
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
            shared: shared
                .iter()
                .map(|source| (source.path.clone(), source.placement.clone()))
                .collect(),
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
    /// Whether the pass read which declaration this is and nothing of its place. When the
    /// declaration moves, the rows that name it take the new place and the pass does not run
    /// again.
    follows: bool,
}

impl GraphRead {
    /// Whether the same declaration merely has another place in its unit now.
    fn moved(&self, observed: Option<&(NormalizedTarget, &DeclarationBinding)>) -> bool {
        self.follows
            && observed.zip(self.expected.as_ref()).is_some_and(
                |((target, binding), (expected_target, expected_binding))| {
                    target == expected_target && binding.unit() == expected_binding.unit()
                },
            )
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
    /// What the pass read, as the index of askers lists it.
    #[serde(skip)]
    questions: Questions,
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
    fn capture(file: &File<'_>, result: &FileResolution, mut reads: Reads) -> Option<Arc<Self>> {
        if reads.uncached {
            return None;
        }
        let questions = reads.questions();
        let targets = reads
            .targets
            .into_iter()
            .map(|(reference, read)| {
                Arc::new(GraphRead {
                    reference,
                    expected: read.state,
                    follows: read.follows,
                })
            })
            .collect::<Box<_>>();
        let primary = Arc::new(Primary::capture(file, result, &targets)?);
        let mut entry = Self {
            files: reads.files.into_iter().map(Arc::from).collect(),
            targets,
            primary,
            used: result.used,
            questions,
            bytes: 0,
            direct_bytes: 0,
            primary_rows: None,
            units: Box::default(),
        };
        entry.measure();
        Some(Arc::new(entry))
    }

    /// What the pass asked the package manifests; `None` when it also asked a table, whose
    /// questions are not stored, or keeps no list.
    fn package_questions(&self) -> Option<Vec<PackageQuestion>> {
        let mut asked = Vec::new();
        for question in self.questions.as_slice() {
            match question.as_ref() {
                Question::Package(question) => asked.push(question.clone()),
                Question::File(_) | Question::Unit(_) | Question::Unplaced(_) => {}
                Question::Row(..)
                | Question::Present(..)
                | Question::Below(..)
                | Question::Whole(_)
                | Question::Unlisted(_) => return None,
            }
        }
        Some(asked)
    }

    /// Lists what a restored pass read, with the stored questions to the package manifests.
    /// Without these the pass asked the tables of its language something that is not stored.
    fn list_restored(
        &mut self,
        packages: Option<Vec<PackageQuestion>>,
        language: Option<ShippedLanguage>,
    ) {
        let files = self.files.iter().map(Arc::clone);
        let targets = self
            .targets
            .iter()
            .map(|read| (&read.reference, read.expected.as_ref()));
        let mut questions = read_questions(files, targets);
        if let Some(packages) = packages {
            questions.extend(packages.into_iter().map(Question::Package).map(Arc::new));
        } else {
            let group = language.and_then(TableGroup::of);
            questions.extend(group.map(|group| Arc::new(Question::Unlisted(group))));
        }
        self.questions = questions.into();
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
            [Some(&mut rows), None],
        );
        Some(HeldPrimary {
            rows: (!rows.is_empty()).then(|| Arc::new(rows)),
            shared: false,
        })
    }

    /// Shares the list of questions and the paths with the index of askers.
    fn adopt(entry: &mut Arc<Self>, questions: Questions, askers: &Askers) {
        let shared = |path: &Arc<str>| match askers.held(&Question::File(Arc::clone(path))) {
            Some(held) => match held.as_ref() {
                Question::File(held) => Arc::clone(held),
                _ => Arc::clone(path),
            },
            None => Arc::clone(path),
        };
        let files = entry.files.iter().map(shared).collect::<Box<[_]>>();
        let same = files
            .iter()
            .zip(&entry.files)
            .all(|(held, path)| Arc::ptr_eq(held, path));
        if same && entry.questions.shares(&questions) {
            return;
        }
        let entry = Arc::make_mut(entry);
        entry.files = files;
        entry.questions = questions;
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

    pub(super) fn append_after_primary(
        &self,
        file: &File<'_>,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences> {
        self.primary
            .append_into(file, &self.targets, resolution, false)
    }

    fn append_into(
        &self,
        file: &File<'_>,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences> {
        self.primary
            .append_into(file, &self.targets, resolution, true)
    }

    /// Compares every declaration the pass read with the state it has now. With `moved`,
    /// only those in one of these units can have another.
    fn compare(
        &self,
        index: &Index<'_>,
        moved: Option<&BTreeSet<SourceUnitId>>,
        invalid: &BTreeSet<&SourceUnitId>,
    ) -> Compared<'_> {
        let mut compared = 0;
        let mut moved_modules = Vec::new();
        for read in &self.targets {
            let kept = moved.is_some_and(|moved| {
                read.expected
                    .as_ref()
                    .is_none_or(|(_, binding)| !moved.contains(binding.unit()))
            });
            if kept {
                continue;
            }
            compared += 1;
            let observed = index.target_state(&read.reference);
            if read.agrees(observed.as_ref()) {
                continue;
            }
            if !read.moved(observed.as_ref()) {
                return Compared {
                    agrees: false,
                    differing: Some(&read.reference),
                    count: compared,
                    moved_modules: Vec::new(),
                };
            }
            moved_modules.push(read.as_ref());
        }
        // A row states the identity and the place of its target. When two declarations have
        // both in common, it does not tell which of them it names.
        let told_apart = moved_modules.iter().all(|moved| {
            let same = |read: &&Arc<GraphRead>| read.expected == moved.expected;
            self.targets.iter().filter(same).count() == 1
        });
        Compared {
            agrees: told_apart
                && self
                    .units
                    .iter()
                    .all(|claim| !invalid.contains(claim.unit())),
            differing: None,
            count: compared,
            moved_modules,
        }
    }

    /// This pass with the present places of the modules that `moved`, and its primary rows
    /// where one of them names such a module.
    fn following(&self, moved: &[MovedModule<'_>]) -> (Arc<Self>, Option<PrimaryRows>) {
        let mut entry = self.clone();
        for module in moved {
            let reference = &module.now.reference;
            let found = entry
                .targets
                .binary_search_by(|read| read.reference.cmp(reference));
            if let Ok(position) = found {
                entry.targets[position] = Arc::clone(module.now);
            }
        }
        let rows = entry.primary_rows.as_mut().and_then(|anchor| {
            let rows = following_rows(&anchor.rows.upgrade()?, moved)?;
            anchor.rows = Arc::downgrade(&rows);
            Some(rows)
        });
        (Arc::new(entry), rows)
    }
}

/// How the declarations one pass read stand against the graph now.
struct Compared<'entry> {
    agrees: bool,
    /// The first declaration with another state, when it is named by itself.
    differing: Option<&'entry ContributionReference>,
    /// The declarations looked at.
    count: usize,
    /// The modules that have another place. A pass that agrees otherwise follows them.
    moved_modules: Vec<&'entry GraphRead>,
}

/// A Rust module that has another place in its file than when a pass named it.
pub(super) struct MovedModule<'read> {
    before: &'read TargetBinding,
    now: &'read Arc<GraphRead>,
}

/// `rows` with the present places of the modules that `moved`; `None` when no row names one.
pub(super) fn following_rows(
    rows: &[StaticOccurrence],
    moved: &[MovedModule<'_>],
) -> Option<PrimaryRows> {
    let place = |row: &StaticOccurrence| {
        let binding = row.target_binding.as_ref()?;
        let module = moved
            .iter()
            .find(|module| module.before.1 == *binding && module.before.0 == row.target)?;
        module.now.expected.as_ref().map(|(_, binding)| binding)
    };
    let first = rows.iter().position(|row| place(row).is_some())?;
    let mut rows = rows.to_vec();
    for row in &mut rows[first..] {
        if let Some(binding) = place(row) {
            row.target_binding = Some(binding.clone());
        }
    }
    Some(Arc::new(rows))
}

/// One held pass, taken out of or on its way into the replay.
enum HeldPass {
    Primary(Arc<Entry>),
    Rust(RustReferencePass, RustPathEntry),
}

impl HeldPass {
    const fn pass(&self) -> Pass {
        match self {
            Self::Primary(_) => Pass::Primary,
            Self::Rust(pass, _) => Pass::Rust(*pass),
        }
    }

    const fn entry(&self) -> &Arc<Entry> {
        match self {
            Self::Primary(entry) => entry,
            Self::Rust(_, held) => &held.result,
        }
    }

    const fn entry_mut(&mut self) -> &mut Arc<Entry> {
        match self {
            Self::Primary(entry) => entry,
            Self::Rust(_, held) => &mut held.result,
        }
    }

    fn extra_bytes(&self) -> usize {
        match self {
            Self::Primary(_) => 0,
            Self::Rust(_, held) => held.extra_bytes(),
        }
    }

    /// The charge of the pass beside what it shares with others.
    fn direct_bytes(&self) -> usize {
        self.entry().direct_bytes.saturating_add(self.extra_bytes())
    }

    /// Ranks by the pass's standalone charge, so sharing changes capacity without making
    /// the order depend on which other passes are already held.
    fn rank(&self, path: &ProjectPath, reserved: bool) -> Rank {
        let entry = self.entry();
        let bytes = entry.bytes.saturating_add(self.extra_bytes());
        Rank::new(path, self.pass(), entry.used, bytes, reserved)
    }
}

#[derive(Debug, Clone)]
struct RustPathEntry {
    macro_imports: Box<[ByteRange]>,
    result: Arc<Entry>,
    /// For the macro import pass: the work charged through each resolved import.
    import_charges: Box<[usize]>,
    /// For the late passes: their output. `result` then states only what they read.
    late: Option<HeldRustLate>,
}

/// The output of the late Rust passes of one file, and what they took from the earlier
/// passes of the file.
#[derive(Debug, Clone)]
struct HeldRustLate {
    inputs: Arc<RustLateInputs>,
    output: Arc<RustLate>,
}

impl HeldRustLate {
    fn bytes(&self) -> usize {
        self.inputs.bytes().saturating_add(self.output.bytes())
    }
}

impl RustPathEntry {
    fn extra_bytes(&self) -> usize {
        std::mem::size_of_val(self.macro_imports.as_ref())
            .saturating_add(std::mem::size_of_val(self.import_charges.as_ref()))
            .saturating_add(self.late.as_ref().map_or(0, HeldRustLate::bytes))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pass {
    Primary,
    Rust(RustReferencePass),
}

impl Pass {
    fn of(self, path: &ProjectPath) -> Asker {
        Asker {
            path: path.clone(),
            step: match self {
                Self::Primary => Step::Primary,
                Self::Rust(pass) => Step::Rust(pass),
            },
        }
    }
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
        if let Some(rust) = index.rust_namespaces.get() {
            Self {
                imports: rust.reused_imports,
                member_types: rust.reused_member_types,
                returns: rust.reused_returns,
                module_files: rust.reused_module_files,
                module_bytes: rust.stated.bytes(),
            }
        } else {
            let stated = carried.modules.as_ref().map(|modules| &modules.stated);
            Self {
                imports: carried.imports.is_some(),
                member_types: carried.member_types.is_some(),
                returns: carried.returns.is_some(),
                module_files: stated.map_or(0, |stated| stated.file_count()),
                module_bytes: stated.map_or(0, |stated| stated.bytes()),
            }
        }
    }
}

/// What the Rust files state about their modules and by themselves.
#[derive(Debug, Clone)]
struct RustModules {
    selection: Arc<ModuleSelection>,
    /// The Cargo targets the selection was built from.
    targets: Arc<CargoTargets>,
    stated: Arc<StatedRows>,
}

impl RustModules {
    /// The earlier modules for an update over the files of `changed`.
    fn prior(&self, changed: Vec<ProjectPath>, manifests: ManifestChanges) -> PriorModules<'_> {
        PriorModules {
            selection: &self.selection,
            targets: &self.targets,
            stated: &self.stated,
            changed,
            manifests,
        }
    }

    fn bytes(&self) -> usize {
        self.selection.bytes().saturating_add(self.stated.bytes())
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct RustTables {
    modules: Option<RustModules>,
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
            modules: self
                .modules
                .as_ref()
                .map(|modules| modules.prior(Vec::new(), ManifestChanges::default())),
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
        let modules = self.modules.as_ref().map_or(0, RustModules::bytes);
        imports
            .saturating_add(modules)
            .saturating_add(members)
            .saturating_add(returns)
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
    /// What the held passes claim of the graph.
    proofs: Proofs,
    /// What each recorded step asked, for every language. A step keeps its number from one
    /// publication to the next.
    pub(super) askers: Askers,
    /// What the Rust tables answered to the questions in `askers`.
    answers: Answers,
    /// The Python tables of this publication. Its steps that fill them are in `askers`.
    python: Option<Arc<python::PythonTables>>,
    /// How many of those steps this publication ran.
    pub(crate) python_steps: usize,
    /// How many of their rows differ from the previous publication.
    python_rows: usize,
    units: Box<[UnitStamp]>,
    rust_references: BTreeMap<(ProjectPath, RustReferencePass), RustPathEntry>,
    /// The charge of the held passes beside what they share.
    direct_bytes: usize,
    /// The work the Rust namespaces of this selection charge.
    rust_namespace_used: Option<usize>,
    bytes: usize,
    portable_javascript: OnceLock<Option<Arc<crate::StaticReplayContext>>>,
    portable_rust: OnceLock<Option<Arc<crate::StaticReplayContext>>>,
    #[cfg(test)]
    pub(crate) reused: usize,
    #[cfg(test)]
    pub(crate) reused_rust: usize,
    #[cfg(test)]
    pub(crate) reused_python: usize,
    #[cfg(test)]
    pub(crate) recomputed_python: usize,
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
    pub(crate) reused_rust_module_files: usize,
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
    pub(crate) recomputed_rust: usize,
    #[cfg(test)]
    pub(super) shifted_rust: usize,
    /// The Rust files whose late passes this publication ran.
    #[cfg(test)]
    pub(crate) recomputed_rust_late: usize,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each states whether one independent part of the previous record holds"
)]
pub(super) struct Replay<'index, 'source> {
    previous: Option<&'index StaticReplay>,
    changed: BTreeSet<ProjectPath>,
    /// How many of the changed files differ by a body edit alone.
    shifted: usize,
    /// The steps that run again. Each keeps its number when its new result is held.
    pending: BTreeSet<Asker>,
    checks: GraphChecks<'index, 'source>,
    /// Whether a held ECMAScript pass can give its result again: the package manifests
    /// answer as before, or the steps they answer differently are known.
    javascript_replays: bool,
    /// How many steps get another answer from the package manifests.
    differing_packages: usize,
    /// Whether a held Rust pass can give its result again: the tables answer as before, or
    /// `differing` names every question they answer differently.
    rust_replays: bool,
    differing: Differing,
    differing_steps: usize,
    /// The index whose questions the answers of `current` belong to.
    answered: Askers,
    /// Whether the Python tables come from those of the previous publication, so that every
    /// row that differs is known.
    python_matches: bool,
    reuse_primary_selection: bool,
    reused_declarations: usize,
    current: StaticReplay,
    reused: usize,
    reused_rust: usize,
    reused_python: usize,
    recomputed_python: usize,
    restored: usize,
    reused_rust_paths: usize,
    /// Rust primary passes evaluated in this publication.
    rust_recomputed: usize,
    /// Deferred Rust passes added from the previous publication.
    reused_rust_passes: usize,
    /// The Rust files an earlier pass ran for in this publication. The late passes read what
    /// those left.
    rust_again: BTreeSet<&'source ProjectPath>,
    reused_rust_late: usize,
    recomputed_rust_late: usize,
    /// The Rust files with a held pass whose rows took another place of a module.
    following: BTreeSet<ProjectPath>,
    /// The primary rows written for them, until the join holds them.
    following_rows: Vec<PrimaryRows>,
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
    /// The held passes by merit, from the first time they exceed the budget.
    ranked: Option<BTreeSet<Rank>>,
    interned: Arc<Interned>,
    /// The charge of everything but the held passes.
    base_bytes: usize,
    ecmascript_tier: EcmascriptTier,
    reserved_evictions: usize,
    retained_bytes_max: usize,
}

/// What one publication takes over from the one before it, before its tables are built.
#[derive(Debug, Default)]
pub(super) struct Succession {
    /// The files that came, went or differ, whatever differs in them.
    pub(super) changed: BTreeSet<ProjectPath>,
    /// The changed files that differ from their previous source by a body edit
    /// (`SyntaxFacts::body_edit`). They are still in `changed`; they only keep the Rust
    /// context shared (`StaticReplay::shares_rust_context`).
    pub(super) shifted: BTreeSet<ProjectPath>,
    /// The index of the previous publication. A step that fills the tables registers here
    /// what it asked.
    pub(super) askers: Askers,
    /// The rows that differ in the tables updated from the previous publication, and which
    /// tables these are.
    pub(super) rows: Arc<ChangedRows>,
    /// The Python tables, built with the steps that `askers` lists.
    pub(super) python: Option<python::PythonSuccession>,
}

#[derive(Clone, Debug, Default)]
struct Proofs {
    probes: Probes,
    units: UnitLedger,
}

impl Proofs {
    fn acquire(&mut self, entry: &Entry) -> Option<()> {
        self.probes.acquire(&entry.targets)?;
        self.units.acquire(&entry.units);
        Some(())
    }

    fn release(&mut self, entry: &Entry) {
        self.probes.release(&entry.targets);
        self.units.release(&entry.units);
    }

    const fn bytes(&self) -> usize {
        self.probes.bytes().saturating_add(self.units.bytes())
    }
}

/// The graph units of this publication, and what checking the earlier reads against them
/// found.
struct GraphChecks<'index, 'source> {
    units: Units<'index, 'source>,
    /// The steps that keep their results but name modules with another place now, each with
    /// its reads of these modules.
    followers: Vec<(AskerId, Vec<&'index GraphRead>)>,
    /// Declarations found in another state than a step read.
    invalid_reads: usize,
    invalid_units: usize,
    carried_graph_reads: usize,
}

impl<'index, 'source> GraphChecks<'index, 'source> {
    /// The steps of `previous` that read a changed file or another state of a declaration
    /// are added to `stale`.
    ///
    /// When the graph follows that of `previous`, it names the units where a binding moved
    /// or the membership changed. Every other bound declaration kept its state, so only the
    /// steps that read one of those units are compared, and of their reads only those
    /// there. A declaration without a place is in no unit; each is looked up.
    fn new(
        index: &'index Index<'source>,
        previous: Option<&'index StaticReplay>,
        changed: &BTreeSet<ProjectPath>,
        stale: &mut BTreeSet<AskerId>,
    ) -> Self {
        let units = Units::new(index, previous);
        let Some(previous) = previous else {
            return Self {
                units,
                followers: Vec::new(),
                invalid_reads: 0,
                invalid_units: 0,
                carried_graph_reads: 0,
            };
        };
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_graph_check",
            {
                let askers = &previous.askers;
                stale.extend(askers.of_files(changed.iter().map(ProjectPath::as_str)));
                let mut differing = BTreeSet::new();
                for reference in askers.unplaced() {
                    if index.target_state(reference).is_some() {
                        differing.insert(reference);
                        stale.extend(askers.of(&Question::Unplaced(reference.clone())));
                    }
                }
                let invalid = units.invalid(previous);
                let moved = previous
                    .publication
                    .as_ref()
                    .and_then(|publication| index.graph.carried_units_from(publication));
                let candidates = match moved {
                    Some(moved) => askers.of_units(moved.iter().chain(invalid.iter().copied())),
                    None => askers.every().collect(),
                };
                let candidates = candidates.difference(stale).copied().collect::<Vec<_>>();
                let compare = |number: AskerId| {
                    let entry = askers
                        .name(number)
                        .and_then(|asker| previous.held_entry(asker))?;
                    Some((number, entry.compare(index, moved, &invalid)))
                };
                #[cfg(feature = "parallel")]
                let compared = {
                    use rayon::prelude::{IntoParallelIterator, ParallelIterator};
                    candidates
                        .into_par_iter()
                        .filter_map(compare)
                        .collect::<Vec<_>>()
                };
                #[cfg(not(feature = "parallel"))]
                let compared = candidates
                    .into_iter()
                    .filter_map(compare)
                    .collect::<Vec<_>>();
                let mut reads = 0_usize;
                let mut followers = Vec::new();
                for (number, found) in compared {
                    reads = reads.saturating_add(found.count);
                    differing.extend(found.differing);
                    if !found.agrees {
                        stale.insert(number);
                    } else if !found.moved_modules.is_empty() {
                        followers.push((number, found.moved_modules));
                    }
                }
                let (claims, _) = previous.proofs.probes.claims();
                let invalid_units = invalid.len();
                Self {
                    invalid_reads: differing.len(),
                    invalid_units,
                    carried_graph_reads: moved.map_or(0, |_| claims.saturating_sub(reads)),
                    followers,
                    units,
                }
            }
        )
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
pub(super) enum FileOutput {
    Computed(FileResolution, Option<Arc<Entry>>, usize),
    Held(Arc<Entry>, FileWorkOrigin, HeldPrimary),
}

pub(super) struct HeldPrimary {
    pub(super) rows: Option<PrimaryRows>,
    shared: bool,
}

impl FileOutput {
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
        shared: &[StaticSource<'_>],
        previous: Option<&'index StaticReplay>,
        artifacts: Option<&'index StaticReplaySource<'index>>,
        succession: Succession,
    ) -> Self {
        let Succession {
            changed,
            shifted,
            askers,
            rows,
            python,
        } = succession;
        let javascript = JavaScriptContext {
            modules: index.javascript.context(),
            packages: index.owners.npm_packages(),
        };
        let rust = RustContext::captured(namespace, shared);
        let mut declarations = BTreeMap::new();
        let mut declaration_bytes = 0_usize;
        let mut reused_declarations = 0_usize;
        let mut rust_paths = Vec::new();
        let sources = index
            .files
            .0
            .iter()
            .map(|(&path, file)| {
                if file.language == Some(ShippedLanguage::Rust) {
                    rust_paths.push(file.document.path.clone());
                }
                let prior = previous
                    .filter(|_| !changed.contains(path))
                    .and_then(|previous| previous.sources.get(path))
                    .and_then(Option::as_ref);
                let source = match prior {
                    Some(prior) => Some(prior.recaptured(Some(capture_key(file.document)))),
                    None => Source::of(file).map(Arc::new),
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
        let differing_packages = previous.and_then(|previous| {
            let earlier = previous.javascript.as_ref()?;
            earlier.differing(&javascript, &previous.askers)
        });
        let javascript_replays = differing_packages.is_some();
        let rust_matches = previous.is_some_and(|previous| {
            previous.shares_rust_context(rust.as_ref(), &rust_paths, &changed, &shifted)
        });
        let python_rows = python.as_ref().and_then(|python| python.changed.as_ref());
        let python_matches = python_rows.is_some();
        let mut stale = differing_packages.unwrap_or_default();
        let differing_packages = stale.len();
        let mut differing = Differing::default();
        let rust_replays = rust_matches
            || previous
                .filter(|_| index.rust_namespaces.get().is_some())
                .is_some_and(|previous| {
                    // The rows the files state are read without a table that could answer
                    // again, so only their list tells which of them differ.
                    let comparable = rows.covers(TableName::Files)
                        && previous.has_rust_inputs(rust.as_ref())
                        && previous.answers.are_held();
                    if comparable {
                        differing = previous
                            .answers
                            .compare(&previous.askers, &rows, |name| index.rust_table(name));
                        stale.extend(&differing.steps);
                        let unlisted = Question::Unlisted(TableGroup::Rust);
                        stale.extend(previous.askers.of(&unlisted));
                        stale.extend(previous.askers.of_rows(&rows, |_, _| None));
                    }
                    comparable
                });
        let checks = GraphChecks::new(
            index,
            previous.filter(|_| javascript_replays || rust_replays || python_matches),
            &changed,
            &mut stale,
        );
        if let (Some(previous), Some(rows)) = (previous, python_rows) {
            stale.extend(previous.askers.of_rows(rows, |_, _| None));
        }
        let changed_inputs = changed
            .len()
            .saturating_add(checks.invalid_reads)
            .saturating_add(checks.invalid_units);
        let reuse_primary_selection = previous.is_some_and(|previous| {
            previous.can_reuse_primary_selection(index.files.0.len(), changed_inputs)
        });
        let base_bytes = declaration_bytes
            .saturating_add(scope_bytes)
            .saturating_add(table_bytes)
            .saturating_add(python.as_ref().map_or(0, |python| python.tables.bytes()))
            .saturating_add(2 * std::mem::size_of::<usize>());
        let interned = Arc::new(Interned::beside(&askers));
        let mut replay = Self {
            previous,
            changed,
            shifted: shifted.len(),
            pending: BTreeSet::new(),
            checks,
            javascript_replays,
            differing_packages,
            rust_replays,
            differing_steps: differing.steps.len(),
            differing,
            answered: Askers::default(),
            python_matches,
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
                askers,
                python_steps: python.as_ref().map_or(0, |python| python.steps),
                python_rows: python_rows.map_or(0, changed_rows::ChangedRows::len),
                python: python.map(|python| python.tables),
                ..StaticReplay::default()
            },
            reused: 0,
            reused_rust: 0,
            reused_python: 0,
            recomputed_python: 0,
            restored: 0,
            reused_rust_paths: 0,
            rust_recomputed: 0,
            reused_rust_passes: 0,
            rust_again: BTreeSet::new(),
            reused_rust_late: 0,
            recomputed_rust_late: 0,
            following: BTreeSet::new(),
            following_rows: Vec::new(),
            recomputed: 0,
            reused_work: 0,
            recomputed_work: 0,
            recorded_file_reads_max: 0,
            primary: PrimaryLanguages::default(),
            index,
            artifacts,
            ranked: None,
            interned,
            base_bytes,
            ecmascript_tier: EcmascriptTier::default(),
            reserved_evictions: 0,
            retained_bytes_max: RETAINED_BYTES_MAX,
        };
        replay.take_over(&stale);
        replay
    }

    /// Holds every pass of the previous publication but those that run again: the `stale`
    /// ones, those of a changed file, and those of a language whose context differs.
    #[rift_tracing::timed("analysis.static_replay_take_over", component = "analysis")]
    fn take_over(&mut self, stale: &BTreeSet<AskerId>) {
        let Some(previous) = self.previous else {
            return;
        };
        self.current.entries = previous.entries.clone();
        self.current.rust_references = previous.rust_references.clone();
        self.current.proofs = previous.proofs.clone();
        self.current.direct_bytes = previous.direct_bytes;
        if self.rust_replays {
            self.current.answers = previous.answers.clone();
            self.answered = previous.askers.clone();
        } else {
            self.current.answers = previous.answers.emptied();
        }
        let mut again = stale
            .iter()
            .filter_map(|number| previous.askers.name(*number))
            .cloned()
            .collect::<BTreeSet<_>>();
        for path in &self.changed {
            again.extend(previous.steps_of(path));
        }
        if !self.javascript_replays || !self.rust_replays || !self.python_matches {
            let differs = |path: &ProjectPath| {
                let file = self.index.files.0.get(path.as_str());
                file.and_then(|file| file.language)
                    .is_none_or(|language| match language {
                        language if language.is_ecmascript() => !self.javascript_replays,
                        ShippedLanguage::Rust => !self.rust_replays,
                        ShippedLanguage::Python => !self.python_matches,
                        _ => false,
                    })
            };
            let primary = previous.entries.keys().map(|path| (path, Pass::Primary));
            let deferred = previous.rust_references.keys();
            let deferred = deferred.map(|(path, pass)| (path, Pass::Rust(*pass)));
            again.extend(
                primary
                    .chain(deferred)
                    .filter(|(path, _)| differs(path))
                    .map(|(path, pass)| pass.of(path)),
            );
        }
        for asker in again {
            let pass = match asker.step {
                Step::Primary => Pass::Primary,
                Step::Rust(pass) => Pass::Rust(pass),
                Step::Table(_) => continue,
            };
            if self.current.take(&asker.path, pass).is_some() {
                let asked = previous.askers.questions(&asker);
                self.differing
                    .add_moved(&previous.askers, asked, &self.changed);
                self.pending.insert(asker);
            }
        }
        self.follow_modules(previous);
        // When this publication leaves the results less room, they give way together with
        // their answers, not one by one to each new result.
        self.trim();
    }

    /// Gives the held passes that name a module with another place now its present place, in
    /// what they read and in their rows. What they asked stays the same.
    #[rift_tracing::timed("analysis.static_replay_follow", component = "analysis")]
    fn follow_modules(&mut self, previous: &'index StaticReplay) {
        let index = self.index;
        let mut followers = std::mem::take(&mut self.checks.followers);
        // The passes taken out above run again and state the present places themselves.
        followers.retain(|(number, _)| {
            let asker = previous.askers.name(*number);
            asker.is_some_and(|asker| self.current.held_entry(asker).is_some())
        });
        let mut modules = BTreeMap::<&ContributionReference, Arc<GraphRead>>::new();
        for read in followers.iter().flat_map(|(_, reads)| reads) {
            modules.entry(&read.reference).or_insert_with(|| {
                let state = index.target_state(&read.reference);
                Arc::new(GraphRead {
                    reference: read.reference.clone(),
                    expected: state.map(|(identity, binding)| (identity, binding.clone())),
                    follows: true,
                })
            });
        }
        // Every held pass that names one of these modules is among the followers.
        for read in modules.values() {
            self.current.proofs.probes.replace(read);
        }
        let follow = |at: usize| {
            let (number, reads) = &followers[at];
            let asker = previous.askers.name(*number)?;
            let moved = reads
                .iter()
                .filter_map(|read| {
                    Some(MovedModule {
                        before: read.expected.as_ref()?,
                        now: modules.get(&read.reference)?,
                    })
                })
                .collect::<Vec<_>>();
            let (entry, rows) = previous.held_entry(asker)?.following(&moved);
            let late = match asker.step {
                Step::Rust(pass) => {
                    let held = previous.rust_references.get(&(asker.path.clone(), pass));
                    let late = held.and_then(|held| held.late.as_ref());
                    late.and_then(|late| late.output.following(&moved))
                }
                Step::Primary | Step::Table(_) => None,
            };
            Some((asker, entry, rows, late))
        };
        for (asker, entry, rows, late) in
            each_position(followers.len(), follow).into_iter().flatten()
        {
            match asker.step {
                Step::Primary => {
                    self.current.entries.insert(asker.path.clone(), entry);
                }
                Step::Rust(pass) => {
                    let pass = (asker.path.clone(), pass);
                    if let Some(held) = self.current.rust_references.get_mut(&pass) {
                        held.result = entry;
                        if let Some((held, late)) = held.late.as_mut().zip(late) {
                            held.output = Arc::new(late);
                        }
                    }
                }
                Step::Table(_) => continue,
            }
            self.following_rows.extend(rows);
            self.following.insert(asker.path.clone());
        }
    }

    /// The Rust and Python files the input leaves to the previous publication: those outside
    /// its resolution paths whose recorded passes all replay with the rows they had there. No
    /// Python file when the Python tables were built anew.
    ///
    /// `previous` is the publication of the base here, never an earlier one of the overlay:
    /// a file that differs since the overlay's first edit would count as left to the base.
    ///
    /// A source several crates compile is never left out: its uses in the other crates come
    /// from a pass that keeps no record and runs for every publication. Neither is a file
    /// that names a module with another place now: its rows differ in that place.
    pub(super) fn left_to_base(&self) -> BTreeSet<&'source str> {
        if self.previous.is_none() || !(self.rust_replays || self.python_matches) {
            return BTreeSet::new();
        }
        let shared = self
            .current
            .rust
            .iter()
            .flat_map(|rust| &rust.shared)
            .map(|(path, _)| path)
            .collect::<BTreeSet<_>>();
        self.index
            .files
            .0
            .iter()
            .filter(|(_, file)| {
                let path = file.document.path;
                let held = match file.language {
                    Some(ShippedLanguage::Rust) => {
                        self.rust_replays && !shared.contains(path) && self.current.holds_rust(path)
                    }
                    // One entry holds every pass of a Python file.
                    Some(ShippedLanguage::Python) => {
                        self.python_matches && self.current.entries.contains_key(path)
                    }
                    _ => false,
                };
                held && !self.index.rust_input.resolves(path)
                    && !self.changed.contains(path.as_str())
                    && !self.following.contains(path)
            })
            .map(|(&path, _)| path)
            .collect()
    }

    /// Goes on as a publication that had this budget from its start.
    #[cfg(test)]
    pub(super) fn set_retained_bytes_max(&mut self, maximum: usize) {
        self.retained_bytes_max = maximum;
        self.trim();
    }

    pub(super) fn file(
        &self,
        file: &File<'source>,
        edge_calls: &BTreeMap<rift_core::SourceUnitId, EdgeCallCoverage>,
    ) -> FileOutput {
        let path = file.document.path;
        let context_matches = match file.language {
            Some(language) if language.is_ecmascript() => Some(self.javascript_replays),
            Some(ShippedLanguage::Rust) if self.current.rust.is_some() => Some(self.rust_replays),
            Some(ShippedLanguage::Python) => Some(self.python_matches),
            _ => None,
        };
        let Some(context_matches) =
            context_matches.filter(|_| self.current.sources.get(path).is_some_and(Option::is_some))
        else {
            return self.compute_unrecorded(file, edge_calls);
        };
        if let Some(prior) = self.current.entries.get(path) {
            if let Some(output) =
                FileOutput::held(Arc::clone(prior), FileWorkOrigin::Replayed, file)
            {
                return output;
            }
        } else if context_matches
            && self.reuse_primary_selection
            && self.artifacts.is_none()
            && !self.changed.contains(path)
            && self
                .previous
                .is_some_and(|previous| !previous.entries.contains_key(path))
        {
            return self.compute_unrecorded(file, edge_calls);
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
        let (result, reads) = record(path.as_str(), Some(&self.interned), || {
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
    ) -> FileOutput {
        let (result, location_hits) =
            unrecorded(|| self.index.resolve_file_apart(file, edge_calls));
        FileOutput::Computed(result, None, location_hits)
    }

    /// Counts which computed files produced rows without collecting per-file traces.
    pub(super) fn observe_primary(&mut self, file: &File<'_>, output: &FileOutput) {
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
                let emitted = !output.occurrences.is_empty() || !output.external.is_empty();
                let deferred = apart.deferred_references.is_some()
                    || !output.rust_call_parent_sites.is_empty()
                    || !output.rust_extern_candidates.is_empty();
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
    ) -> Option<DeferredReferences> {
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
        // What is held here replays: the passes that read something else were taken out.
        let prior = self
            .current
            .rust_references
            .get(&(path.clone(), pass))
            .filter(|prior| prior.macro_imports.as_ref() == macro_imports.as_slice())
            .cloned();
        if let Some(prior) = prior {
            let entry = &prior.result;
            work.used = work.used.saturating_add(entry.used);
            self.reused_rust_paths += usize::from(pass == RustReferencePass::Paths);
            self.reused_rust_passes += 1;
            if pass != RustReferencePass::MacroImports {
                return entry.append_into(file, resolution);
            }
            let mut rows = Vec::with_capacity(prior.import_charges.len());
            entry.primary.occurrences.append(
                file.document.placement.unit(),
                &entry.primary.source_identity,
                &entry.targets,
                [Some(&mut rows), None],
            );
            let found = rows
                .into_iter()
                .zip(&prior.import_charges)
                .map(|(row, &charged)| (row, charged));
            if let Some(left) = super::rust::admit_macro_imports(resolution, found) {
                work.used = work.used.saturating_add(left);
            }
            return entry.primary.deferred.clone().map(Deferred::replay);
        }
        self.rust_again.insert(path);
        if pass == RustReferencePass::MacroImports {
            return self.resolve_macro_imports(file, macro_imports, work, resolution);
        }

        let (apart, reads) = record(path.as_str(), Some(&self.interned), || {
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
                    late: None,
                },
            );
        } else {
            self.drop_pass(path, Pass::Rust(pass));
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
    ) -> Option<DeferredReferences> {
        let path = file.document.path;
        let pass = RustReferencePass::MacroImports;
        let before = work.used;
        let index = self.index;
        let (found, reads) = record(path.as_str(), Some(&self.interned), || {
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
                    late: None,
                },
            );
        } else {
            self.drop_pass(path, Pass::Rust(pass));
        }
        if let Some(left) = super::rust::admit_macro_imports(resolution, found) {
            work.used = work.used.saturating_add(left);
        }
        apart.deferred_references
    }

    /// What is held of the late passes of `file`, when `inputs` is what they read then.
    /// These follow from the earlier passes of the file, so they are compared only after one
    /// of those ran.
    fn held_rust_late(
        &self,
        file: &File<'source>,
        inputs: &RustLateInputs,
    ) -> Option<Arc<RustLate>> {
        let path = file.document.path;
        let held = self
            .current
            .rust_references
            .get(&(path.clone(), RustReferencePass::Late))?
            .late
            .as_ref()?;
        (!self.rust_again.contains(path) || *held.inputs == *inputs)
            .then(|| Arc::clone(&held.output))
    }

    /// The late Rust passes of `files`, in their order. They run for a file only when one of
    /// them asked for something that answers differently now, or when the earlier passes of
    /// the file left other `inputs`.
    pub(super) fn resolve_rust_late(
        &mut self,
        files: &[&File<'source>],
        inputs: Vec<RustLateInputs>,
    ) -> Vec<Arc<RustLate>> {
        let index = self.index;
        let held = files
            .iter()
            .zip(&inputs)
            .map(|(file, inputs)| self.held_rust_late(file, inputs))
            .collect::<Vec<_>>();
        let again = held
            .iter()
            .enumerate()
            .filter_map(|(at, held)| held.is_none().then_some(at))
            .collect::<Vec<_>>();
        self.reused_rust_late = files.len() - again.len();
        self.recomputed_rust_late = again.len();
        if !again.is_empty() {
            // Built here, so that no worker waits for another to build them.
            index.rust();
        }
        let configurations = OnceLock::new();
        let run = |at: usize| {
            let (file, inputs) = (files[again[at]], &inputs[again[at]]);
            let path = file.document.path;
            let passes = || Arc::new(index.rust_late(file, inputs, &configurations));
            let sources = &self.current.sources;
            if self.current.rust.is_none() || sources.get(path).is_none_or(Option::is_none) {
                return (passes(), None);
            }
            let (late, reads) = record(path.as_str(), Some(&self.interned), passes);
            let read = FileResolution {
                resolution: StaticResolution::default(),
                deferred_references: None,
                // Passes that found nothing to do still asked what they had to know.
                used: late.work().max(1),
            };
            let entry = Entry::capture(file, &read, reads);
            (late, entry)
        };
        let mut computed = each_position(again.len(), run).into_iter();
        let mut results = Vec::with_capacity(files.len());
        for ((file, inputs), held) in files.iter().zip(inputs).zip(held) {
            let late = held.or_else(|| {
                let (late, entry) = computed.next()?;
                self.retain_rust_late(file, inputs, &late, entry);
                Some(late)
            });
            results.extend(late);
        }
        results
    }

    fn retain_rust_late(
        &mut self,
        file: &File<'source>,
        inputs: RustLateInputs,
        output: &Arc<RustLate>,
        entry: Option<Arc<Entry>>,
    ) {
        let (path, pass) = (file.document.path, RustReferencePass::Late);
        let Some(result) = entry else {
            self.drop_pass(path, Pass::Rust(pass));
            return;
        };
        let held = RustPathEntry {
            macro_imports: Box::default(),
            result,
            import_charges: Box::default(),
            late: Some(HeldRustLate {
                inputs: Arc::new(inputs),
                output: Arc::clone(output),
            }),
        };
        self.retain_rust_pass(path, pass, held);
    }

    fn retain_rust_pass(
        &mut self,
        path: &ProjectPath,
        pass: RustReferencePass,
        entry: RustPathEntry,
    ) {
        self.admit(path, HeldPass::Rust(pass, entry), false);
    }

    pub(super) fn retain(
        &mut self,
        file: &File<'source>,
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
        if rust && origin != FileWorkOrigin::Replayed {
            self.rust_again.insert(path);
        }
        self.reused_rust += usize::from(reused && rust);
        self.rust_recomputed += usize::from(!reused && rust);
        let python = file.language == Some(ShippedLanguage::Python);
        self.reused_python += usize::from(reused && python);
        self.recomputed_python += usize::from(!reused && python);
        self.reused += usize::from(reused);
        self.recomputed += usize::from(!reused);
        let Some(mut entry) = entry else {
            if self.current.entries.contains_key(path) || !self.pending.is_empty() {
                self.drop_pass(path, Pass::Primary);
            }
            return;
        };
        if !reused {
            self.recorded_file_reads_max = self
                .recorded_file_reads_max
                .max(entry.files.len().saturating_add(entry.targets.len()));
        }
        let held = self.current.entries.get(path);
        let held = held.is_some_and(|held| Arc::ptr_eq(held, &entry));
        let anchored = rows.is_some_and(|rows| Entry::anchor_primary(&mut entry, rows));
        if held && !anchored {
            return;
        }
        if anchored {
            Entry::compact_units(&mut entry, &self.checks.units);
        }
        if self.ranked.is_some()
            && file
                .document
                .language()
                .is_some_and(ShippedLanguage::is_ecmascript)
        {
            self.ecmascript_tier.offer(path, &entry);
        }
        self.admit(path, HeldPass::Primary(entry), false);
    }

    /// The bytes this publication is charged so far.
    const fn charged(&self) -> usize {
        self.base_bytes
            .saturating_add(self.current.direct_bytes)
            .saturating_add(self.current.proofs.bytes())
            .saturating_add(self.current.askers.bytes())
            .saturating_add(self.current.answers.bytes())
    }

    /// Holds what the Rust tables answer to the questions of the steps held now. The answers
    /// count toward the budget like the results.
    #[rift_tracing::timed("analysis.static_rust_answers", component = "analysis")]
    fn answer_questions(&mut self) {
        if !self.current.answers.are_held() {
            return;
        }
        let index = self.index;
        let differing = std::mem::take(&mut self.differing);
        self.current.answers = self.current.answers.following(
            &self.answered,
            &self.current.askers,
            &differing,
            |name| index.rust_table(name),
        );
        self.answered = self.current.askers.clone();
    }

    /// Takes out what is held for a pass, and forgets what it asked.
    fn drop_pass(&mut self, path: &ProjectPath, pass: Pass) {
        self.replace(path, pass);
        let asker = pass.of(path);
        self.pending.remove(&asker);
        self.current.askers.forget(&asker);
    }

    /// Takes out what is held for a pass whose new result follows.
    fn replace(&mut self, path: &ProjectPath, pass: Pass) {
        if let Some(held) = self.current.take(path, pass)
            && let Some(ranked) = &mut self.ranked
        {
            ranked.remove(&held.rank(path, false));
        }
    }

    /// Holds a new result in place of the earlier one of the same pass. Beyond the budget
    /// it displaces results of less merit, or is declined.
    fn admit(&mut self, path: &ProjectPath, held: HeldPass, reserved: bool) -> bool {
        let pass = held.pass();
        self.replace(path, pass);
        let rank = held.rank(path, reserved);
        let direct = held.direct_bytes();
        let weakest = self.ranked.as_ref().and_then(BTreeSet::first);
        let declined = held.entry().used == 0
            || direct > self.retained_bytes_max
            || self.charged().saturating_add(direct) > self.retained_bytes_max
                && weakest.is_some_and(|weakest| *weakest >= rank);
        if declined || !self.current.hold(path, held) {
            self.drop_pass(path, pass);
            return false;
        }
        if self.charged() > self.retained_bytes_max {
            self.rank_held();
        }
        if let Some(ranked) = &mut self.ranked {
            // The new result was ranked with the others when this is the first excess.
            ranked.remove(&rank.ordinary());
            ranked.insert(rank.clone());
        }
        if !self.displace_for(&rank) {
            self.drop_pass(path, pass);
            if let Some(ranked) = &mut self.ranked {
                ranked.remove(&rank);
            }
            return false;
        }
        self.pending.remove(&pass.of(path));
        true
    }

    /// Ranks every held pass, and offers the ECMAScript ones to their reserved share. Below
    /// the budget no order is needed.
    #[rift_tracing::timed("analysis.static_replay_rank", component = "analysis")]
    fn rank_held(&mut self) {
        if self.ranked.is_some() {
            return;
        }
        let primary = self.current.entries.iter().map(|(path, entry)| {
            let ecmascript = self
                .index
                .files
                .0
                .get(path.as_str())
                .and_then(|file| file.document.language())
                .is_some_and(ShippedLanguage::is_ecmascript);
            if ecmascript {
                self.ecmascript_tier.offer(path, entry);
            }
            Rank::new(path, Pass::Primary, entry.used, entry.bytes, false)
        });
        let deferred = self.current.rust_references.iter();
        let deferred = deferred.map(|((path, pass), held)| {
            let bytes = held.result.bytes.saturating_add(held.extra_bytes());
            Rank::new(path, Pass::Rust(*pass), held.result.used, bytes, false)
        });
        self.ranked = Some(primary.chain(deferred).collect());
    }

    /// Takes out results of less merit than `rank` until the budget holds. When they do
    /// not suffice, all of them stay.
    fn displace_for(&mut self, rank: &Rank) -> bool {
        let mut displaced = Vec::<(Rank, HeldPass)>::new();
        while self.charged() > self.retained_bytes_max {
            let weakest = self
                .ranked
                .as_mut()
                .and_then(|ranked| {
                    ranked
                        .first()
                        .is_some_and(|held| held < rank)
                        .then_some(ranked)
                })
                .and_then(BTreeSet::pop_first);
            let Some(weakest) = weakest else {
                for (prior, held) in displaced {
                    assert!(
                        self.current.hold(&prior.path, held),
                        "retained graph proofs agree"
                    );
                    self.ranked.get_or_insert_default().insert(prior);
                }
                return false;
            };
            let held = self
                .current
                .take(&weakest.path, weakest.pass)
                .expect("a ranked pass is held");
            self.current.askers.forget(&weakest.pass.of(&weakest.path));
            displaced.push((weakest, held));
        }
        let ordinary = displaced
            .iter()
            .filter(|(prior, _)| !prior.reserved)
            .count();
        self.reserved_evictions += if rank.reserved { ordinary } else { 0 };
        true
    }

    /// Takes out the results of least merit until the budget holds. What the passes share
    /// with this publication can grow without any pass coming in.
    ///
    /// The answers only those passes asked for go with them, so they leave in rounds, each
    /// for half of the excess. When the answers alone leave no room, these go instead.
    fn trim(&mut self) {
        let maximum = self.retained_bytes_max;
        if self.charged() <= maximum {
            return;
        }
        let beside_passes = self.base_bytes.saturating_add(self.current.answers.bytes());
        if beside_passes > maximum {
            self.current.answers = Answers::given_up(self.current.askers.len());
        }
        self.rank_held();
        while self.charged() > maximum {
            let excess = self.charged() - maximum;
            let share = if excess > maximum / 64 {
                excess.div_ceil(2)
            } else {
                excess
            };
            let goal = self.charged() - share;
            while self.charged() > goal {
                let Some(weakest) = self.ranked.as_mut().and_then(BTreeSet::pop_first) else {
                    return;
                };
                self.current.take(&weakest.path, weakest.pass);
                self.current.askers.forget(&weakest.pass.of(&weakest.path));
            }
            self.answer_questions();
        }
    }

    fn promote_ecmascript(&mut self) -> (usize, usize) {
        let tier = std::mem::take(&mut self.ecmascript_tier);
        // Protect already admitted choices before any other reserved entry can displace them.
        if let Some(ranked) = &mut self.ranked {
            for rank in tier.ranks() {
                if ranked.remove(&rank.ordinary()) {
                    ranked.insert(rank.clone());
                }
            }
        }
        let mut admitted = 0;
        let mut bytes = 0usize;
        for (rank, candidate, charge) in tier.into_ranked() {
            let held = self.current.entries.contains_key(&rank.path)
                || self.admit(&rank.path, HeldPass::Primary(candidate), true);
            if held {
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

    #[rift_tracing::timed("analysis.static_replay_finish", component = "analysis")]
    pub(super) fn finish(mut self) -> Arc<StaticReplay> {
        // A step that ran again without a result to hold, or that no longer runs.
        for asker in std::mem::take(&mut self.pending) {
            self.current.askers.forget(&asker);
        }
        let questions = self.current.askers.len();
        self.current.answers.reconsider(questions);
        self.answer_questions();
        self.trim();
        let (reserved_ecmascript_files, reserved_ecmascript_bytes) = self.promote_ecmascript();
        // The promoted passes can have displaced others.
        self.answer_questions();
        self.current.units = self.checks.units.stamps(&self.current.proofs.units);
        self.current.bytes = self.charged();
        let (retained_edge_only_rows, retained_edge_only_bytes, omitted_packed_primary_bytes) =
            self.count_retained_primary();
        let probes = &self.current.proofs.probes;
        let (graph_probes, probe_bytes) = (probes.len(), probes.bytes());
        let (probe_slots, unshared_probe_bytes) = probes.claims();
        let unit_bytes = self.current.proofs.units.bytes();
        let compressed_positive_reads = self.current.proofs.units.positive_reads();
        let standalone_bytes = self.current.standalone_charge();
        let rust = RustReuse::of(self.index, &self.current.rust_tables);
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.static_replay",
            reused_files = self.reused,
            reused_rust_files = self.reused_rust,
            reused_python_files = self.reused_python,
            recomputed_python_files = self.recomputed_python,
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
            shifted_rust_files = self.shifted,
            reused_rust_passes = self.reused_rust_passes,
            reused_rust_late_files = self.reused_rust_late,
            recomputed_rust_late_files = self.recomputed_rust_late,
            following_rust_files = self.following.len(),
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
            graph_reads = graph_probes,
            graph_probe_slots = probe_slots,
            retained_graph_probe_bytes = probe_bytes,
            unshared_graph_probe_bytes = unshared_probe_bytes,
            invalid_graph_reads = self.checks.invalid_reads,
            invalid_graph_units = self.checks.invalid_units,
            compressed_positive_reads,
            retained_positive_units = self.current.units.len(),
            retained_positive_unit_bytes = unit_bytes,
            questions = self.current.askers.len(),
            retained_question_bytes = self.current.askers.bytes(),
            retained_answer_bytes = self.current.answers.bytes(),
            rust_replays = self.rust_replays,
            rust_answers_held = self.current.answers.are_held(),
            differing_steps = self.differing_steps,
            differing_package_steps = self.differing_packages,
            unplaced_declarations = self.current.askers.unplaced().len(),
            carried_graph_reads = self.checks.carried_graph_reads,
            reused_primary_selection = self.reuse_primary_selection,
            python_table_steps = self.current.python_steps,
            changed_python_rows = self.current.python_rows,
            retained_python_table_bytes = self.current.python.as_ref().map_or(0, |python| python.bytes()),
            primary = ?self.primary,
            "Resolved captured static sources"
        );
        Arc::new(StaticReplay {
            #[cfg(test)]
            reused: self.reused,
            #[cfg(test)]
            reused_rust: self.reused_rust,
            #[cfg(test)]
            reused_python: self.reused_python,
            #[cfg(test)]
            recomputed_python: self.recomputed_python,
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
            shifted_rust: self.shifted,
            #[cfg(test)]
            recomputed_rust_late: self.recomputed_rust_late,
            ..self.current
        })
    }
}

impl StaticReplay {
    /// The files with a recorded step that read any of `paths`: as a file, or as the unit of
    /// a declaration in the graph.
    pub(crate) fn readers_of(&self, paths: &BTreeSet<&str>) -> impl Iterator<Item = &ProjectPath> {
        let units = paths
            .iter()
            .filter_map(|path| SourceUnitId::for_project(&ProjectPath::new(*path).ok()?).ok())
            .collect::<Vec<_>>();
        let mut numbers = self.askers.of_files(paths.iter().copied());
        numbers.extend(self.askers.of_units(&units));
        numbers
            .into_iter()
            .filter_map(|number| self.askers.name(number))
            .map(|asker| &asker.path)
            .collect::<BTreeSet<_>>()
            .into_iter()
    }

    /// Whether this publication holds the primary pass of the Rust file at `path`, every
    /// deferred pass that follows it, and the late ones. A pass that read too much, or that
    /// the retained bytes did not admit, is not held.
    fn holds_rust(&self, path: &ProjectPath) -> bool {
        let Some(mut entry) = self.entries.get(path) else {
            return false;
        };
        let mut reached = None;
        while let Some(Deferred { pass, .. }) = &entry.primary.deferred {
            // The passes of one file run in their declared order.
            if reached.is_some_and(|reached| *pass <= reached) {
                return false;
            }
            reached = Some(*pass);
            let Some(next) = self.rust_references.get(&(path.clone(), *pass)) else {
                return false;
            };
            entry = &next.result;
        }
        let late = (path.clone(), RustReferencePass::Late);
        self.rust_references.contains_key(&late)
    }

    /// The held passes over the file at `path`.
    fn steps_of(&self, path: &ProjectPath) -> impl Iterator<Item = Asker> {
        let primary = self.entries.contains_key(path).then_some(Pass::Primary);
        let first = (path.clone(), RustReferencePass::Paths);
        let deferred = self
            .rust_references
            .range(first..)
            .take_while(move |((held, _), _)| held == path)
            .map(|((_, pass), _)| Pass::Rust(*pass));
        primary
            .into_iter()
            .chain(deferred)
            .map(move |pass| pass.of(path))
    }

    fn held_entry(&self, asker: &Asker) -> Option<&Entry> {
        match asker.step {
            Step::Primary => self.entries.get(&asker.path).map(Arc::as_ref),
            Step::Rust(pass) => {
                let held = self.rust_references.get(&(asker.path.clone(), pass))?;
                Some(&held.result)
            }
            Step::Table(_) => None,
        }
    }

    /// Takes a pass out with its claims on the graph. What it asked stays registered.
    fn take(&mut self, path: &ProjectPath, pass: Pass) -> Option<HeldPass> {
        let held = match pass {
            Pass::Primary => HeldPass::Primary(self.entries.remove(path)?),
            Pass::Rust(pass) => {
                HeldPass::Rust(pass, self.rust_references.remove(&(path.clone(), pass))?)
            }
        };
        self.direct_bytes = self.direct_bytes.saturating_sub(held.direct_bytes());
        self.proofs.release(held.entry());
        Some(held)
    }

    /// Puts a pass in with its claims on the graph and what it asked. Nothing is held when
    /// the graph states another observation of one of its declarations.
    fn hold(&mut self, path: &ProjectPath, mut held: HeldPass) -> bool {
        if self.proofs.acquire(held.entry()).is_none() {
            return false;
        }
        let pass = held.pass();
        self.direct_bytes = self.direct_bytes.saturating_add(held.direct_bytes());
        let entry = held.entry_mut();
        self.proofs.probes.canonicalize(entry);
        let questions = self
            .askers
            .register(&pass.of(path), entry.questions.clone());
        Entry::adopt(entry, questions, &self.askers);
        match held {
            HeldPass::Primary(entry) => {
                self.entries.insert(path.clone(), entry);
            }
            HeldPass::Rust(pass, held) => {
                self.rust_references.insert((path.clone(), pass), held);
            }
        }
        true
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

        // The imports, members and returns of a tree with a shared source hold what that
        // source adds, which nothing here tells apart.
        let complete = context.is_some_and(|context| context.shared.is_empty());
        if let Some(size) = rust.imports.measured_size().filter(|_| complete) {
            tables.import_bytes = size;
            if size <= RETAINED_RUST_IMPORT_BYTES_MAX {
                tables.imports = Some(Arc::clone(&rust.imports));
            }
        }
        if let Some(members) = rust.member_types.as_ref().filter(|_| complete) {
            tables.member_bytes = members.measured_size();
            if tables.member_bytes <= RETAINED_RUST_MEMBER_BYTES_MAX {
                tables.member_types = Some(Arc::clone(members));
            }
        }
        tables.modules = Some(RustModules {
            selection: Arc::clone(&rust.module_selection),
            targets: Arc::clone(&rust.cargo_targets),
            stated: Arc::clone(&rust.stated),
        });
        tables.returns = rust.returns.as_ref().filter(|_| complete).map(Arc::clone);
        let bytes = tables.retained_bytes();
        (tables, bytes)
    }

    /// The import, member and return tables depend on the complete Rust set plus its
    /// placement, manifests and package binding admissions, and are not held beside `shared`
    /// sources. The module selection and the stated rows are updated from the files that
    /// differ in these or have other placements among the `shared` sources: a manifest that gives its package other
    /// features changes the files whose conditional items it admits otherwise
    /// ([`Source::matches`]).
    pub(super) fn rust_tables_for(
        &self,
        graph: &NormalizedGraph,
        files: &BTreeMap<&str, File<'_>>,
        (namespace, shared): (&ModulePlacementInput<'_>, &[StaticSource<'_>]),
    ) -> Option<PreparedRust<'_>> {
        let imports = self.rust_tables.imports.as_ref();
        let member_types = self.rust_tables.member_types.as_ref();
        let returns = self.rust_tables.returns.as_ref();
        let context = RustContext::captured(namespace, &[])?;
        let held = self
            .rust
            .as_ref()
            .filter(|held| held.agrees_beside_files(&context))?;
        let manifests = ManifestChanges::between(&held.manifests, &context.manifests);
        let rust = |file: &File<'_>| file.language == Some(ShippedLanguage::Rust);
        let removed = self
            .rust_paths
            .iter()
            .filter(|path| !files.get(path.as_str()).is_some_and(rust));
        let moved = self
            .publication
            .as_ref()
            .and_then(|publication| graph.carried_units_from(publication));
        let changed = files
            .values()
            .filter(|file| rust(file))
            .filter(|file| {
                self.sources
                    .get(file.document.path)
                    .and_then(Option::as_ref)
                    .is_none_or(|held| !held.matches(file))
            })
            .map(|file| file.document.path)
            .chain(removed)
            .cloned()
            .chain(held.replaced_placements(shared, moved))
            .collect::<BTreeSet<_>>();
        // The crates and their dependencies follow from every manifest.
        let complete = shared.is_empty()
            && held.shared.is_empty()
            && changed.is_empty()
            && held.manifests == context.manifests;
        Some(PreparedRust {
            modules: self
                .rust_tables
                .modules
                .as_ref()
                .map(|modules| modules.prior(changed.into_iter().collect(), manifests)),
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
    /// admissions, the same Rust context, and graph rows of every Rust unit carried unmoved.
    pub(super) fn rust_carry_for(
        &self,
        graph: &NormalizedGraph,
        files: &BTreeMap<&str, File<'_>>,
        namespace: &ModulePlacementInput<'_>,
    ) -> Option<usize> {
        let used = self.rust_namespace_used?;
        let context = RustContext::captured(namespace, &[])?;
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

    /// What a publication of `files` takes over from this one.
    #[rift_tracing::timed("analysis.static_replay_changes", component = "analysis")]
    pub(super) fn succession(&self, index: &Index<'_>) -> Succession {
        let files = index.files.0.as_ref();
        let mut changed = BTreeSet::new();
        let mut shifted = BTreeSet::new();
        for (path, file) in files {
            let held = self.sources.get(*path).and_then(Option::as_ref);
            if held.is_some_and(|held| held.matches(file)) {
                continue;
            }
            if held.is_some_and(|held| held.body_edit(file)) {
                shifted.insert(file.document.path.clone());
            }
            changed.insert(file.document.path.clone());
        }
        let removed = self.sources.keys();
        changed.extend(
            removed
                .filter(|path| !files.contains_key(path.as_str()))
                .cloned(),
        );
        Succession {
            changed,
            shifted,
            askers: self.askers.clone(),
            rows: index
                .rust_namespaces
                .get()
                .map(|namespaces| Arc::clone(&namespaces.changed_rows))
                .unwrap_or_default(),
            python: None,
        }
    }

    /// Whether the Rust namespace lookups, which the passes do not record, answer as they did
    /// for this publication: the same Rust context and paths, and no Rust path changed but by a
    /// body edit. The context names each placement of a source several crates compile, and the
    /// namespaces index the declarations of that same source there. A body edit adds, removes
    /// or changes no declaration, `use`, macro or scope row apart from its position, so no
    /// namespace key answers with another declaration. Each
    /// changed path, shifted or not, stays in `changed`: its own passes run again, and every
    /// entry that read it is refused through its recorded files, unit claims and graph reads.
    fn shares_rust_context(
        &self,
        context: Option<&RustContext>,
        paths: &[ProjectPath],
        changed: &BTreeSet<ProjectPath>,
        shifted: &BTreeSet<ProjectPath>,
    ) -> bool {
        context.is_some()
            && self.rust.as_ref() == context
            && self.rust_paths == paths
            && !paths
                .iter()
                .any(|path| changed.contains(path) && !shifted.contains(path))
    }

    /// Whether the Rust tables were built from the same configuration, target and shared
    /// sources. Then only Rust files and manifests differ, and a pass whose files, graph
    /// reads and questions all have their earlier answers reads what it read before: what a
    /// manifest states reaches it through its questions and through the conditions of the
    /// files it read ([`Source::matches`]).
    fn has_rust_inputs(&self, context: Option<&RustContext>) -> bool {
        self.rust
            .as_ref()
            .zip(context)
            .is_some_and(|(held, context)| {
                held.shared == context.shared && held.agrees_beside_files(context)
            })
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

    /// How many member writes of a file have a receiver to look up, and how many members its
    /// classes write through their own receiver.
    #[cfg(test)]
    pub(crate) fn python_member_writes(&self, path: &str) -> Option<(usize, usize)> {
        self.python.as_ref()?.member_writes(path)
    }

    /// Leaves the next publication without Python tables to start from.
    #[cfg(test)]
    pub(crate) fn forget_python_tables(&mut self) {
        self.python = None;
    }

    #[cfg(test)]
    pub(crate) fn saturate_without(&mut self, path: &str) {
        let path = ProjectPath::new(path).expect("a path");
        assert!(self.take(&path, Pass::Primary).is_some());
        self.askers.forget(&Pass::Primary.of(&path));
        self.bytes = RETAINED_BYTES_MAX;
    }

    /// The budget of a publication that holds only the primary passes of `paths` beside
    /// everything this one holds without a pass.
    #[cfg(test)]
    pub(super) fn limit_for_primary(&self, paths: &[&str]) -> usize {
        let mut held = Self::default();
        for path in paths {
            let path = ProjectPath::new(*path).expect("a path");
            let entry = HeldPass::Primary(Arc::clone(&self.entries[&path]));
            assert!(held.hold(&path, entry), "same graph");
        }
        let (_, _, base) = self.charges();
        base.saturating_add(held.direct_bytes)
            .saturating_add(held.proofs.bytes())
            .saturating_add(held.askers.bytes())
    }

    /// The charge of the held passes with what they asked, of the Rust answers, and of
    /// everything else.
    #[cfg(test)]
    pub(super) fn charges(&self) -> (usize, usize, usize) {
        let passes = self
            .direct_bytes
            .saturating_add(self.proofs.bytes())
            .saturating_add(self.askers.bytes());
        let answers = self.answers.bytes();
        let base = self.bytes.saturating_sub(passes).saturating_sub(answers);
        (passes, answers, base)
    }

    #[cfg(test)]
    pub(super) fn holds_rust_answers(&self) -> bool {
        self.answers.are_held()
    }

    #[cfg(test)]
    pub(super) fn held_passes(&self) -> usize {
        self.entries.len() + self.rust_references.len()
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

    /// Whether this publication holds late Rust output, and all of it is what `previous`
    /// held.
    #[cfg(test)]
    pub(crate) fn carries_rust_late_from(&self, previous: &Self) -> bool {
        let outputs = |replay: &Self| {
            let held = replay.rust_references.iter();
            held.filter_map(|((path, _), held)| {
                let output = Arc::as_ptr(&held.late.as_ref()?.output);
                Some((path.clone(), output))
            })
            .collect::<BTreeMap<_, _>>()
        };
        let (current, previous) = (outputs(self), outputs(previous));
        !current.is_empty()
            && current
                .iter()
                .all(|(path, output)| previous.get(path) == Some(output))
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
        self.proofs
            .probes
            .shares_every_part(&previous.proofs.probes)
    }

    /// The charge this publication had if its passes shared nothing.
    fn standalone_charge(&self) -> usize {
        let shared = self
            .direct_bytes
            .saturating_add(self.proofs.bytes())
            .saturating_add(self.askers.bytes())
            .saturating_add(self.answers.bytes());
        self.entries
            .values()
            .chain(self.rust_references.values().map(|phase| &phase.result))
            .fold(self.bytes.saturating_sub(shared), |bytes, entry| {
                bytes.saturating_add(entry.bytes)
            })
    }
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
    extern_candidates: Option<Vec<StaticCall>>,
    call_parent_sites: Option<BTreeSet<ByteRange>>,
    edge_calls: Option<EdgeCallCoverage>,
    omitted: BTreeMap<EdgeKind, u64>,
    analyzed_sources: usize,
    unresolved_sites: usize,
    deferred: Option<Deferred>,
    /// The later stages of a JavaScript or TypeScript file. Their rows are the second group
    /// of `occurrences`.
    ecmascript: Option<EcmaScriptLater>,
    /// The later stages of a Python file. Their rows are the second group of `occurrences`.
    /// No artifact holds a Python file.
    #[serde(skip)]
    python: Option<PythonLater>,
}

#[derive(Debug, Clone)]
struct PythonLater {
    steps: Vec<PythonStep>,
    external: Vec<ExternalOccurrence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EcmaScriptLater {
    steps: Vec<EcmaScriptStep>,
    external: Vec<ExternalOccurrence>,
}

/// The first deferred reference pass of a Rust file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deferred {
    pass: RustReferencePass,
    macro_imports: Vec<ByteRange>,
}

impl Deferred {
    fn replay(self) -> DeferredReferences {
        DeferredReferences::Rust {
            pass: self.pass,
            macro_imports: self.macro_imports,
        }
    }
}

impl Primary {
    fn capture(
        file: &File<'_>,
        result: &FileResolution,
        probes: &[Arc<GraphRead>],
    ) -> Option<Self> {
        let (mut deferred, mut ecmascript, mut python) = (None, None, None);
        let later: &[StaticOccurrence] = match &result.deferred_references {
            Some(DeferredReferences::EcmaScript(passes)) => {
                ecmascript = Some(EcmaScriptLater {
                    steps: passes.steps().to_vec(),
                    external: passes.external().to_vec(),
                });
                passes.rows()
            }
            Some(DeferredReferences::Python(passes)) => {
                python = Some(PythonLater {
                    steps: passes.steps().to_vec(),
                    external: passes.external().to_vec(),
                });
                passes.rows()
            }
            Some(DeferredReferences::Rust {
                pass,
                macro_imports,
            }) => {
                deferred = Some(Deferred {
                    pass: *pass,
                    macro_imports: macro_imports.clone(),
                });
                &[]
            }
            None => &[],
        };
        let resolution = &result.resolution;
        let unit = file.document.placement.unit();
        let source_identity = file.document.facts.source_identity()?.clone();
        let occurrences = Occurrences::capture(
            [resolution.occurrences.unsealed(), later],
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
            extern_candidates: one_unit(&resolution.rust_extern_candidates, unit).ok()?,
            call_parent_sites: one_unit(&resolution.rust_call_parent_sites, unit).ok()?,
            edge_calls: one_unit(&resolution.edge_calls, unit).ok()?,
            omitted: resolution.omitted.clone(),
            analyzed_sources: resolution.analyzed_sources,
            unresolved_sites: resolution.unresolved_sites,
            deferred,
            ecmascript,
            python,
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
        let external = |external: &ExternalOccurrence| {
            let span = external.binding.range();
            external.binding.unit() == unit
                && external.source_identity == self.source_identity
                && codec::valid_range(source, span.start(), span.end())
                && range(&external.callee_range)
        };
        self.occurrences.valid(source, probes)
            && self.external.iter().all(external)
            && self
                .ecmascript
                .as_ref()
                .map_or(self.occurrences.later_len() == 0, |later| {
                    valid_steps(&later.steps, self.occurrences.later_len())
                        && later.external.iter().all(external)
                })
            && self
                .external_references
                .iter()
                .flatten()
                .all(|reference| range(&reference.target))
            && self.extern_candidates.iter().flatten().all(call)
            && self.call_parent_sites.iter().flatten().all(range)
            && self
                .edge_calls
                .as_ref()
                .is_none_or(|coverage| coverage.unresolved.iter().all(range))
            && self
                .deferred
                .as_ref()
                .is_none_or(|deferred| deferred.macro_imports.iter().all(range))
    }

    fn append_into(
        &self,
        file: &File<'_>,
        probes: &[Arc<GraphRead>],
        resolution: &mut StaticResolution,
        include_primary: bool,
    ) -> Option<DeferredReferences> {
        let unit = file.document.placement.unit();
        let mut primary = Vec::with_capacity(if include_primary {
            self.occurrences.primary_len()
        } else {
            0
        });
        let mut later = Vec::new();
        self.occurrences.append(
            unit,
            &self.source_identity,
            probes,
            [include_primary.then_some(&mut primary), Some(&mut later)],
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
        if let Some(ecmascript) = &self.ecmascript {
            return Some(DeferredReferences::EcmaScript(EcmaScriptPasses::new(
                ecmascript.steps.clone(),
                later,
                ecmascript.external.clone(),
            )));
        }
        if let Some(python) = &self.python {
            return Some(DeferredReferences::Python(PythonPasses::new(
                unit.clone(),
                python.steps.clone(),
                later,
                python.external.clone(),
            )));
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
    fn rust_replay_context_holds_manifests_wherever_the_input_lists_them()
    -> Result<(), rift_error::RiftError> {
        let path = ProjectPath::new("Cargo.toml")?;
        let language = ShippedLanguage::Rust.language();
        let namespace = rift_protocol::identity::SymbolNamespace::Local;
        let captured = |text: &str, among_files: bool| {
            let digest = crate::test_capture::digest(text);
            let sources = [crate::PackageSource::new(&path, text).with_identity(&digest)];
            let (files, context) = if among_files {
                (sources.as_slice(), [].as_slice())
            } else {
                ([].as_slice(), sources.as_slice())
            };
            let input = ModulePlacementInput::project(
                &namespace,
                &language,
                files,
                context,
                &[],
                crate::ExactPackageLimits::new(10, 1024),
            )?;
            Ok::<_, rift_error::RiftError>(
                RustContext::captured(&input, &[]).expect("captured manifest"),
            )
        };
        let text = "[package]\nname='app'\nversion='0.1.0'\n";
        let context = captured(text, true)?;
        assert_eq!(context.manifests.iter().count(), 1);
        assert_eq!(context, captured(text, false)?);
        assert_eq!(context, captured(&format!("# A comment.\n{text}"), false)?);
        assert_ne!(
            context,
            captured(&format!("{text}edition='2021'\n"), false)?
        );
        Ok(())
    }
}
