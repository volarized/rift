//! Reuses primary passes while their observed inputs still answer identically.

mod answers;
pub(super) mod askers;
pub(super) mod changed_rows;
pub(super) mod codec;
mod ecmascript_tier;
mod edited;
pub(super) mod jvm;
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
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;
use rift_provider::{NormalizedGraph, NormalizedTarget, PublicationSet};
use rift_syntax::{
    ByteRange, DocumentPlacement, EditShift, RustSymbolKind, StaticCall, SyntaxFacts, SyntaxLimits,
};

use crate::analyzer::module::{CargoManifests, CargoTargets, ManifestChanges};
use crate::source::body_edit;
use crate::{ModulePlacementInput, RustTarget};

use super::external::PackageOwners;
use super::javascript::ModuleContext;
use super::javascript_scopes::Scopes;
use super::javascript_stages::{EcmaScriptPasses, EcmaScriptStep, valid_steps};
use super::manifest_files::{HeldManifests, ManifestFiles};
use super::occurrence_rows::{PRIMARY_ROWS_HEADER, PrimaryRows, hidden_usage_charge};
use super::places::{Places, States};
use super::python_edges::{PythonPasses, PythonStep};
use super::rust::{
    AliasRows, CrateRows, EditedBodies, FileHeaders, FileTypes, Imports, Landings, ModuleSelection,
    PreparedRust, PriorModules, PriorTables, RustLate, RustLateInputs, StatedRows, WrapperRows,
    lists_members,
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
use edited::{EditedFile, Known, ReadAlike, Readers};
use lookups::{Asking, Interned, QUESTIONS_MAX, TableGroup, TableName};
use occurrences::Occurrences;
use packages::{JavaScriptContext, PackageQuestion};
use probes::Probes;
use serde::{Deserialize, Serialize};
use shared_map::SharedMap;
use units::{UnitClaim, UnitLedger, UnitStamp, Units};

/// An unrecorded pass can still share the first target lookups within its own file.
const SCRATCH_LOCATIONS_MAX: usize = 128;

/// Bound the extra graph states kept for the whole ECMAScript selection.
/// Beyond this, the individual passes still have their ordinary record.
const MOVED_DECLARATIONS_MAX: usize = 8192;
/// Bounds retained per-file replay payloads. Source and context witnesses are bounded
/// separately by the captured file and declaration limits.
const RETAINED_BYTES_MAX: usize = 384 * 1024 * 1024;

/// Declaration tables share the overall retained replay budget. Keep room for the
/// resolution results that save more work per file.
const RETAINED_DECLARATION_BYTES_MAX: usize = 16 * 1024 * 1024;

/// ECMAScript scope tables have their own share of the same replay budget.
const RETAINED_SCOPE_BYTES_MAX: usize = 16 * 1024 * 1024;

/// How many deferred Rust passes run at once before their turns. Their results are not yet
/// charged to the budget, so there is a bound to them.
const RUST_AHEAD_MAX: usize = 128;

/// How many passes in a row that give a held result end the search for the next one that
/// runs again.
const RUST_HELD_BETWEEN_MAX: usize = 128;

/// What one step read. The step itself bounds the record: each declaration in the graph
/// belongs to a reference the step resolves, and each path to a file it looked for. So a step
/// over a large file is recorded like any other, and the retained budget decides whether its
/// result stays ([`Replay::admit`]).
#[derive(Default)]
struct Reads {
    path: String,
    files: BTreeSet<String>,
    /// The files of which the step reads single declarations or names, which its questions
    /// state. None of them is in `files`.
    parts: BTreeSet<String>,
    /// Those of `files` whose syntax tree the step reads beside their facts.
    trees: BTreeSet<String>,
    /// In site order until the pieces join, then in provider order, one per reference.
    targets: Vec<(ContributionReference, Observed)>,
    locations: BTreeMap<(usize, usize), Option<TargetBinding>>,
    location_hits: usize,
    /// The paths selected for this reader's own specifiers, including misses.
    mapped: BTreeMap<Box<str>, Option<ProjectPath>>,
    /// The last Rust module path checked against this step's tables, and its answer.
    checked_module: Option<(usize, bool)>,
    /// The questions put to the tables, which have their own bound.
    asking: Asking,
    /// Whether the step looks for the identity of a module, for which it reads which
    /// declaration of the file has one and nothing of that declaration.
    names_module: bool,
    /// A scan of all files or a refused reservation leaves no complete record.
    uncached: bool,
}

/// The state of a declaration in the graph as a step read it.
struct Observed {
    state: Option<TargetBinding>,
    /// See [`GraphRead::follows`].
    follows: bool,
}

/// Keep the first observation of each reference. Its place must be checked if any
/// site needed that place. A stable sort preserves the order of sites across pieces.
fn order_targets<K: Ord>(targets: &mut Vec<(K, Observed)>) {
    targets.sort_by(|left, right| left.0.cmp(&right.0));
    targets.dedup_by(|(next, read), (first, held)| {
        if next != first {
            return false;
        }
        held.follows &= read.follows;
        true
    });
}

thread_local! {
    // A file pass is synchronous and runs on one worker, or in pieces that each do
    // ([`each_piece`]). Lookups read this collector only inside a pass or a piece, including
    // calls reached through the export resolver.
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
        let (result, mut reads) = Self::piece(initial, resolve);
        order_targets(&mut reads.targets);
        (result, reads)
    }

    fn piece<R>(initial: Reads, resolve: impl FnOnce() -> R) -> (R, Reads) {
        let _recording = Self;
        READS.with_borrow_mut(|slot| {
            debug_assert!(slot.is_none());
            *slot = Some(initial);
        });
        let attempt = crate::resolution_budget::Lookup::start();
        let result = resolve();
        let mut reads = READS.with_borrow_mut(|slot| slot.take().expect("file lookups are scoped"));
        // A piece has its own refusal counters. A refused question needs another lookup.
        reads.uncached |= attempt.out_of_memory();
        // Other pieces start with their own location cache. Only the observations
        // belong to the record, so release the cached bindings before the join.
        reads.locations.clear();
        reads.mapped.clear();
        (result, reads)
    }
}

impl Reads {
    /// An empty record for one piece of the step.
    fn piece(&self) -> Self {
        Self {
            path: self.path.clone(),
            asking: self.asking.piece(),
            uncached: self.uncached,
            ..Self::default()
        }
    }

    /// Adds what the pieces of the step read.
    fn join(&mut self, pieces: Vec<Self>) {
        let mut asked = Vec::with_capacity(pieces.len());
        self.targets
            .reserve(pieces.iter().map(|piece| piece.targets.len()).sum());
        for piece in pieces {
            self.files.extend(piece.files);
            self.parts.extend(piece.parts);
            self.trees.extend(piece.trees);
            self.targets.extend(piece.targets);
            self.location_hits = self.location_hits.saturating_add(piece.location_hits);
            self.uncached |= piece.uncached;
            asked.push(piece.asking);
        }
        // One piece can read a part of a file that another reads as a whole.
        self.parts.retain(|path| !self.files.contains(path));
        self.asking.join(asked);
    }

    fn file(&mut self, path: &str) {
        if path != self.path && !self.files.contains(path) {
            self.files.insert(path.to_owned());
            self.parts.remove(path);
        }
    }

    /// The step reads a declaration or a name of the file at `path`, which its questions
    /// state. A step that fills the tables keeps places of the file in its rows, so it reads
    /// the file.
    fn part(&mut self, path: &str) {
        if self.asking.fills() {
            self.file(path);
        } else if path != self.path && !self.files.contains(path) && !self.parts.contains(path) {
            self.parts.insert(path.to_owned());
        }
    }

    fn tree(&mut self, path: &str) {
        self.file(path);
        if path != self.path && !self.trees.contains(path) {
            self.trees.insert(path.to_owned());
        }
    }

    /// The step asks the module at `path` something that `question` states.
    fn of_module(&mut self, path: &str, question: impl FnOnce(Arc<str>) -> Question) {
        self.part(path);
        if self.parts.contains(path) {
            self.asking.module(question(path.into()));
        }
    }

    fn declaration(&mut self, target: Target<'_>) {
        let path = target.file.path.as_str();
        self.part(path);
        if self.names_module {
            return;
        }
        if self.parts.contains(path) {
            self.asking.declaration(path, target.symbol);
        }
    }

    /// The step asks what the Python file at `path` states of `name`. A qualified name counts
    /// by its last part, and the module itself is no name of the file.
    fn name(&mut self, path: &str, name: &str) {
        if path == self.path || self.files.contains(path) {
            return;
        }
        self.part(path);
        let name = name.rsplit('.').next().map_or("", str::trim);
        if !name.is_empty() && self.parts.contains(path) {
            self.asking.name(path, name);
        }
    }

    /// The step reads a declaration and looks up what the types written there name.
    fn naming(&mut self, target: Target<'_>) {
        self.declaration(target);
        let path = target.file.path.as_str();
        if self.parts.contains(path) {
            self.asking.bindings(path);
        }
    }

    /// Everything the step read, for the index of askers. Without a full list of questions
    /// nothing names what it read of a file, so it counts as a reader of the whole file.
    fn questions(&mut self) -> Questions {
        if !self.asking.is_complete() {
            self.files.append(&mut self.parts);
        }
        let files = self.files.iter().map(|path| path.as_str().into());
        let trees = self.trees.iter().map(|path| path.as_str().into());
        let targets = self
            .targets
            .iter()
            .map(|(reference, read)| (reference, read.state.as_ref()));
        let mut questions = read_questions(files, trees, targets);
        let parts = self.parts.iter().map(|path| path.as_str().into());
        questions.extend(parts.map(Question::Part).map(Arc::new));
        questions.extend(std::mem::take(&mut self.asking).finish());
        questions.into()
    }
}

/// The questions that stand for files, for their trees and for declarations in the graph.
fn read_questions<'read>(
    files: impl Iterator<Item = Arc<str>>,
    trees: impl Iterator<Item = Arc<str>>,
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
    let files = files.map(Question::File).chain(trees.map(Question::Tree));
    files.chain(units).chain(unplaced).map(Arc::new).collect()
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
/// There is no list for a step that went through all files. Such a step runs in every
/// publication.
///
/// The tables must not change while steps of one stage run, and `interned` is that stage's.
pub(super) fn record_step<R>(
    path: &str,
    interned: &Arc<Interned>,
    run: impl FnOnce() -> R,
) -> (R, Option<Questions>) {
    record_table_step(path, Asking::filling(interned), run)
}

/// [`record_step`] for a step whose rows hold no place of another file. It names what it
/// read of one, like a pass, instead of the file.
pub(super) fn record_placeless_step<R>(
    path: &str,
    interned: &Arc<Interned>,
    run: impl FnOnce() -> R,
) -> (R, Option<Questions>) {
    record_table_step(path, Asking::of(Some(interned)), run)
}

fn record_table_step<R>(
    path: &str,
    asking: Asking,
    run: impl FnOnce() -> R,
) -> (R, Option<Questions>) {
    let (result, mut reads) = Recording::run(
        Reads {
            path: path.to_owned(),
            asking,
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

/// The record of the step on this thread, which comes back when this is dropped.
struct Held(Option<Reads>);

impl Held {
    fn take() -> Self {
        Self(READS.with_borrow_mut(Option::take))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        READS.with_borrow_mut(|slot| *slot = self.0.take());
    }
}

/// Runs work that belongs to the whole index inside a file pass, without recording it there.
pub(super) fn unobserved<R>(prepare: impl FnOnce() -> R) -> R {
    let _held = Held::take();
    prepare()
}

/// Runs `run` for each of the `count` pieces of the step on this thread, on several workers
/// where there are any, and adds what the pieces read to the record of the step.
///
/// While this thread waits for the others it can run another step, which has a record of its
/// own. So the record of this one is off the thread until every piece has ended.
pub(super) fn each_piece<R: Send>(count: usize, run: impl Fn(usize) -> R + Send + Sync) -> Vec<R> {
    let mut held = Held::take();
    let step = held.0.as_ref();
    let pieces = each_position(count, |at| match step {
        Some(step) => {
            let (result, reads) = Recording::piece(step.piece(), || run(at));
            (result, Some(reads))
        }
        None => (run(at), None),
    });
    let (results, reads): (Vec<_>, Vec<_>) = pieces.into_iter().unzip();
    if let Some(step) = &mut held.0 {
        step.join(reads.into_iter().flatten().collect());
    }
    results
}

fn reads(update: impl FnOnce(&mut Reads)) {
    READS.with_borrow_mut(|slot| {
        if let Some(reads) = slot.as_mut().filter(|reads| !reads.uncached) {
            update(reads);
        }
    });
}

pub(super) fn record_file(path: &str) {
    reads(|reads| reads.file(path));
}

/// The first probe records the configuration and every candidate file. Share its
/// answer only within that recording, never with another importer or another piece.
pub(super) fn mapped_file<'index, 'source>(
    files: &'index dyn super::javascript_exports::ExportFiles<'source>,
    from: &str,
    specifier: &str,
    probe: impl FnOnce() -> Option<&'index File<'source>>,
) -> Option<&'index File<'source>> {
    let previous = READS.with_borrow(|slot| {
        let step = slot.as_ref().filter(|step| step.path == from)?;
        step.mapped.get(specifier).cloned()
    });
    if let Some(selected) = previous {
        return selected.and_then(|path| files.get(path.as_str()));
    }
    let selected = probe();
    reads(|step| {
        if step.path == from && step.asking.is_complete() {
            let path = selected.map(|file| file.document.path.clone());
            step.mapped.insert(specifier.into(), path);
        }
    });
    selected
}

/// Consecutive sites in a module ask about the same prefixes. The first lookup records
/// every dependency in this step. The nonempty paths belong to the immutable module
/// tables, with distinct allocations for inline modules and placements.
pub(super) fn module_available(path: &[String], check: impl FnOnce() -> bool) -> bool {
    let address = path.as_ptr().addr();
    let previous = READS.with_borrow(|slot| slot.as_ref()?.checked_module);
    if let Some((held, answer)) = previous
        && held == address
    {
        return answer;
    }
    let answer = check();
    READS.with_borrow_mut(|slot| {
        if let Some(reads) = slot {
            reads.checked_module = Some((address, answer));
        }
    });
    answer
}

/// Records that the step asks what the Python file at `path` states of `name`, in whatever
/// scope, and that it can state nothing.
///
/// An edit of the file runs the step again when it reaches the name
/// (`SyntaxFacts::python_name_edit`), and always when it is not known what it reaches.
pub(super) fn record_name(path: &str, name: &str) {
    reads(|reads| reads.name(path, name));
}

/// Records that the step reads the syntax tree of the file at `path`, which its facts do
/// not state in full: every edit can answer it differently.
pub(super) fn record_tree(path: &str) {
    reads(|reads| reads.tree(path));
}

/// Records that the step asks the ECMAScript module at `path` what it exports as `name`,
/// and gets an answer or none from the statements of that module alone. What it reads of
/// another module that these lead to, it records there.
///
/// An edit of the file runs the step again when it reaches the name
/// (`SyntaxFacts::module_edit`), and always when it is not known what it reaches.
pub(super) fn record_export(path: &str, name: &str) {
    reads(|reads| reads.of_module(path, |path| Question::Export(path, name.into())));
}

/// Records that the step reads what the function `name` of the ECMAScript file at `path`
/// returns besides literals. An edited `return` runs it again when that is another class, or
/// a value where there was none.
pub(super) fn record_result(path: &str, name: &str) {
    reads(|reads| reads.of_module(path, |path| Question::Result(path, name.into())));
}

/// Records that the step reads whether the statements of the JavaScript file at `path` make it
/// a module. An edit of a function body, or one known by the names it reaches, keeps that.
pub(super) fn record_module_form(path: &str) {
    reads(|reads| reads.part(path));
}

/// Runs `find`, which looks for the identity of the ECMAScript module at `path`, and records
/// the answer in place of what `find` reads of that file.
pub(super) fn module_name(
    path: &str,
    find: impl FnOnce() -> Option<SymbolAddress>,
) -> Option<SymbolAddress> {
    reads(|reads| reads.names_module = true);
    let name = find();
    reads(|reads| {
        reads.names_module = false;
        reads.of_module(path, |path| Question::Module(path, name.clone()));
    });
    name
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
        let language = target.file.facts.shipped_language();
        // A target found before may have been found for the name of its module.
        if !reads.uncached && language.is_some_and(ShippedLanguage::is_ecmascript) {
            reads.declaration(target);
        }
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
            follows = bound.is_some() && (is_rust_module(target) || jvm::is_jvm(language));
            if !reads.uncached {
                reads.targets.push((
                    reference.into_owned(),
                    Observed {
                        state: state.map(|(identity, binding)| (identity, binding.clone())),
                        follows,
                    },
                ));
            }
            bound
        });
        if !reads.uncached && !follows {
            let path = target.file.path.as_str();
            match language {
                Some(ShippedLanguage::Rust) => reads.declaration(target),
                Some(ShippedLanguage::Python) => reads.name(path, &target.symbol.qualified_name),
                Some(language) if language.is_ecmascript() => {}
                language if jvm::is_jvm(language) => {}
                // The steps over the other languages read what they name through the whole file.
                _ => reads.file(path),
            }
        }
        if !reads.uncached || reads.locations.len() < SCRATCH_LOCATIONS_MAX {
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

    /// The Python file at `path`, for a step that reads it by names: its tables list which
    /// ([`super::Named`]), and a place in it comes from a row one of them gave. A step that
    /// goes through rows of the file, or reads what it states as a whole, takes it from
    /// [`Self::get`].
    pub(super) fn names(&self, path: &str) -> Option<&File<'source>> {
        let file = self.0.get(path);
        if file.is_none_or(|file| file.language == Some(ShippedLanguage::Python)) {
            reads(|reads| reads.part(path));
        } else {
            record_file(path);
        }
        file
    }

    /// The Python file that declares `target`, of which the step reads what is stated of the
    /// name of `target` and of the names that leads to.
    pub(super) fn declaring(&self, target: Target<'_>) -> Option<&File<'source>> {
        let path = target.file.path.as_str();
        let file = self.names(path)?;
        record_name(path, &target.symbol.qualified_name);
        Some(file)
    }

    /// The file at `path` for a step that records by itself what it reads of it: which names
    /// it asks an ECMAScript module for, a declaration, or the name of the module. That there
    /// is no file is recorded as such, so one that comes there runs the step again.
    pub(super) fn place(&self, path: &str) -> Option<&File<'source>> {
        let file = self.0.get(path);
        match file {
            Some(_) => reads(|reads| reads.part(path)),
            None => record_file(path),
        }
        file
    }

    /// The file of `target`, of which the step reads this declaration and the headers around
    /// it. In an ECMAScript file it reads on from there by the names the declaration leads to.
    pub(super) fn of(&self, target: Target<'_>) -> Option<&File<'source>> {
        reads(|reads| reads.declaration(target));
        self.0.get(target.file.path.as_str())
    }

    /// The Rust file of `target`, for a step that also looks up what the types written in
    /// this declaration and in the headers around it name.
    pub(super) fn naming(&self, target: Target<'_>) -> Option<&File<'source>> {
        lookups::record_naming(target);
        self.0.get(target.file.path.as_str())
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
pub(super) struct Source {
    facts: Weak<SyntaxFacts>,
    content: Weak<String>,
    placement: Arc<DocumentPlacement>,
    pub(super) package_binding_admission: Vec<bool>,
    /// The work of building the lookup tables of the file.
    pub(super) prepared: usize,
    /// Whether the file stands for an admitted library root.
    pub(super) library_root: bool,
    /// The work of building the function scopes of an ECMAScript file.
    pub(super) scopes: usize,
    /// What the features, target and flags admit of the conditional items of a Rust file.
    pub(super) conditions: Box<[(ByteRange, super::ItemCondition)]>,
    predicates: Box<[Box<str>]>,
    chain_modules: Box<[(Box<str>, crate::analyzer::module::RustAdmission)]>,
    /// The headers of a Rust file, when the publication read them.
    pub(super) headers: Option<Arc<FileHeaders>>,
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
    fn of(file: &File<'_>, scopes: Option<&Arc<Scopes>>) -> Option<Self> {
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
            prepared: file.prepared,
            library_root: file.library_root().is_some(),
            scopes: scopes.map_or(0, |scopes| scopes.used),
            conditions: file.conditions.as_slice().into(),
            predicates: file.condition_texts().map(Box::from).collect(),
            chain_modules: file
                .chain_modules
                .iter()
                .map(|(&module, &admitted)| (module.into(), admitted))
                .collect(),
            headers: file.ready_headers().map(Arc::clone),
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
                prepared: self.prepared,
                library_root: self.library_root,
                scopes: self.scopes,
                conditions: self.conditions.clone(),
                predicates: self.predicates.clone(),
                chain_modules: self.chain_modules.clone(),
                headers: self.headers.clone(),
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

    /// Whether `file` differs from the source this was captured from only in where the
    /// declarations its aliases name lie in their sources. An edit above such a
    /// declaration moves it, though this file stays as it is.
    fn moved_aliases(&self, file: &File<'_>) -> bool {
        self.same_syntax_and_content(file.document)
            && self.package_binding_admission == file.package_binding_admission
            && self
                .placement
                .agrees_beside_alias_places(file.document.placement)
            && self.same_conditions(file)
    }

    /// The shift, when `file` differs from the source this was captured from by a body edit
    /// (`SyntaxFacts::body_edit`) under the same package binding admissions. The earlier
    /// facts and the earlier shared text must still be held.
    fn body_edit(&self, file: &File<'_>) -> Option<EditShift> {
        if self.package_binding_admission != file.package_binding_admission {
            return None;
        }
        let (facts, old) = self.facts.upgrade().zip(self.content.upgrade())?;
        let now = (file.document.facts, file.document.source);
        body_edit((&facts, old.as_str()), now)
    }

    /// The shift, when the Python file `file` differs from the source this was captured from
    /// by an edit of a function body that no other file reads
    /// (`SyntaxFacts::python_body_edit`) and stands for the same module. The admissions of
    /// the parameters and local names in that body are read by the passes of the file alone.
    fn python_body_edit(&self, file: &File<'_>) -> Option<EditShift> {
        let placement = file.document.placement;
        if self.placement.unit() != placement.unit()
            || self.placement.logical_identity(".") != placement.logical_identity(".")
            || !self.same_conditions(file)
        {
            return None;
        }
        let (facts, old) = self.facts.upgrade().zip(self.content.upgrade())?;
        let edit = facts.python_body_edit(&old, file.document.facts, file.document.source)?;
        let (before, after) = edit.bodies();
        let held = admissions_outside(&facts, &self.package_binding_admission, before)?;
        let now = &file.package_binding_admission;
        let now = admissions_outside(file.document.facts, now, after)?;
        (held == now).then_some(edit.shift())
    }

    /// How the Rust or Python file `file` moved against the source this was captured from,
    /// when nothing else differs that a pass over another file reads of it.
    fn shifted(&self, file: &File<'_>) -> Option<ShiftedFile> {
        let is_python = file.language == Some(ShippedLanguage::Python);
        let edit = if self.moved_aliases(file) {
            None
        } else if is_python {
            Some(self.python_body_edit(file)?)
        } else {
            Some(self.body_edit(file)?)
        };
        let has_item = |edit: EditShift| item_beside(file.document.facts, edit.new_inside());
        Some(ShiftedFile {
            unit: file.document.placement.unit().clone(),
            has_item: !is_python && edit.is_some_and(has_item),
            is_python,
        })
    }

    fn same_placement(&self, document: &StaticSource<'_>) -> bool {
        document.replay_placement.is_some_and(|placement| {
            std::ptr::eq(placement.as_ref(), document.placement)
                && Arc::ptr_eq(&self.placement, placement)
        }) || self.placement.as_ref() == document.placement
    }

    /// Whether every declaration of `document` that was not admitted is one its placement
    /// gives no identity. No publication states such a declaration. `document` has the facts
    /// and the placement this was captured with.
    fn leaves_out_the_unplaced_only(&self, document: &StaticSource<'_>) -> bool {
        if !self.package_binding_admission.contains(&false) {
            return true;
        }
        let symbols = document.facts.symbols().iter();
        symbols
            .filter(|symbol| symbol.is_package_binding())
            .zip(&self.package_binding_admission)
            .all(|(symbol, admitted)| {
                *admitted
                    || document
                        .placement
                        .logical_identity_for_symbol(symbol)
                        .is_none()
            })
    }

    fn matches(&self, file: &File<'_>) -> bool {
        let carried = file.carried.as_ref();
        if carried.is_some_and(|carried| std::ptr::eq(Arc::as_ptr(&carried.source), self)) {
            return true;
        }
        self.same_syntax_and_content(file.document)
            && self.same_placement(file.document)
            && self.package_binding_admission == file.package_binding_admission
            && self.same_conditions(file)
    }

    /// Whether the configuration admits the same conditional items of `file` as before. A
    /// manifest edit that leaves them alone changes nothing a pass reads of the file.
    fn same_conditions(&self, file: &File<'_>) -> bool {
        self.conditions.as_ref() == file.conditions.as_slice()
            && self
                .predicates
                .iter()
                .map(AsRef::as_ref)
                .eq(file.condition_texts())
            && self.same_chain_modules(file)
    }

    fn same_chain_modules(&self, file: &File<'_>) -> bool {
        self.chain_modules.len() == file.chain_modules.len()
            && self
                .chain_modules
                .iter()
                .zip(&file.chain_modules)
                .all(|((held, before), (&module, now))| **held == *module && before == now)
    }
}

/// What the graph admits of the parameters and local names of `facts` outside `body`.
fn admissions_outside(
    facts: &SyntaxFacts,
    admitted: &[bool],
    body: ByteRange,
) -> Option<Vec<bool>> {
    let symbols = facts.symbols().iter();
    let bindings = symbols
        .filter(|symbol| symbol.is_package_binding())
        .collect::<Vec<_>>();
    if bindings.len() != admitted.len() {
        return None;
    }
    let outside = bindings.iter().zip(admitted);
    let outside = outside.filter(|(symbol, _)| !body.encloses(symbol.item_range));
    Some(outside.map(|(_, admitted)| *admitted).collect())
}

/// A changed Rust or Python file that declares what it declared, each declaration at most at
/// another place.
#[derive(Clone, Debug)]
pub(super) struct ShiftedFile {
    unit: SourceUnitId,
    /// Whether the edited body holds an item. The text of the item can differ, and an
    /// implementation there gives its type the same methods in every file.
    has_item: bool,
    is_python: bool,
}

/// Whether a function whose body encloses `inside` holds an item in that body.
fn item_beside(facts: &SyntaxFacts, inside: ByteRange) -> bool {
    let items = || {
        let symbols = facts.symbols().iter();
        symbols.filter(|symbol| !symbol.is_rust_local_binding())
    };
    let functions = items().filter(|symbol| RustSymbolKind::Function.matches(symbol.kind));
    functions
        .filter_map(|function| function.body_range)
        .filter(|body| body.encloses(inside))
        .any(|body| items().any(|item| body.encloses(item.item_range)))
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

    /// Whether the file at `path` has the other placements among `shared` that it had, but
    /// for places in a source: those of the declarations its aliases name, and with an
    /// `edited` body also those of its own scopes and declarations.
    fn keeps_placements(
        &self,
        shared: &[StaticSource<'_>],
        path: &ProjectPath,
        edited: bool,
    ) -> bool {
        let held = self.shared.iter().filter(|(held, _)| held == path);
        let held = held.map(|(_, placement)| placement).collect::<Vec<_>>();
        let current = shared.iter().filter(|source| source.path == path);
        let current = current.map(|source| source.placement).collect::<Vec<_>>();
        held.len() == current.len()
            && held.iter().zip(&current).all(|(held, current)| {
                if edited {
                    held.unit() == current.unit()
                        && held.module() == current.module()
                        && held.module_path() == current.module_path()
                        && held.rust_inherited_macros() == current.rust_inherited_macros()
                        && held.rust_package() == current.rust_package()
                } else {
                    held.agrees_beside_alias_places(current)
                }
            })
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

/// A declaration a pass claimed with the unit of an edited file.
#[derive(Debug)]
struct OpenedRead {
    /// The place it had, with its target.
    before: TargetBinding,
    now: Arc<GraphRead>,
}

impl OpenedRead {
    fn has_moved(&self) -> bool {
        self.now.expected.as_ref() != Some(&self.before)
    }
}

impl GraphRead {
    /// Whether the same declaration merely has another place in its unit now. A pass takes
    /// the place of a declaration it follows, and of any in a unit of `shifted`.
    fn moved(
        &self,
        observed: Option<&(NormalizedTarget, &DeclarationBinding)>,
        shifted: &BTreeSet<&SourceUnitId>,
    ) -> bool {
        observed.zip(self.expected.as_ref()).is_some_and(
            |((target, binding), (expected_target, expected_binding))| {
                (self.follows || shifted.contains(expected_binding.unit()))
                    && target == expected_target
                    && binding.unit() == expected_binding.unit()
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
    /// Those of `files` whose syntax tree the pass read.
    trees: Box<[Arc<str>]>,
    targets: Box<[Arc<GraphRead>]>,
    primary: Arc<Primary>,
    /// Names the run of the pass this is the result of. A result that takes the present places
    /// of what it names stays one of the same run.
    #[serde(skip)]
    run: Arc<()>,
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
        if reads.uncached || result.resolution.limited {
            return None;
        }
        let questions = reads.questions();
        // A stored pass keeps no questions, so it names each file it read anything of.
        let mut files = std::mem::take(&mut reads.files);
        files.append(&mut reads.parts);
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
            files: files.into_iter().map(Arc::from).collect(),
            trees: reads.trees.into_iter().map(Arc::from).collect(),
            targets,
            primary,
            run: Arc::default(),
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
                Question::File(_)
                | Question::Part(_)
                | Question::Tree(_)
                | Question::Declaration(..)
                | Question::Bindings(_)
                | Question::Any(_)
                | Question::Export(..)
                | Question::Result(..)
                | Question::Module(..)
                | Question::Unit(_)
                | Question::Unplaced(_) => {}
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
        let trees = self.trees.iter().map(Arc::clone);
        let targets = self
            .targets
            .iter()
            .map(|read| (&read.reference, read.expected.as_ref()));
        let mut questions = read_questions(files, trees, targets);
        if let Some(packages) = packages {
            questions.extend(packages.into_iter().map(Question::Package).map(Arc::new));
        } else {
            let group = language.and_then(TableGroup::of);
            questions.extend(group.map(|group| Arc::new(Question::Unlisted(group))));
        }
        self.questions = questions.into();
    }

    /// Whether both are results of one run, so that their rows are the same but for places.
    fn is_same_run(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.run, &other.run)
    }

    fn following_pass(&self) -> Following {
        Following(self.primary.deferred.as_ref().map(|deferred| deferred.pass))
    }

    /// The external rows of the pass, as every publication that holds it shares them.
    pub(super) fn external_rows(&self) -> &Arc<Vec<ExternalOccurrence>> {
        &self.primary.external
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
        let shared = |path: &Arc<str>| {
            let whole = askers.held(&Question::File(Arc::clone(path)));
            let held = whole.or_else(|| askers.held(&Question::Part(Arc::clone(path))));
            match held.map(|held| &**held) {
                Some(Question::File(held) | Question::Part(held)) => Arc::clone(held),
                _ => Arc::clone(path),
            }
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
            rows.shrink_to_fit();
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
        let mut held = std::mem::take(&mut entry.units).into_vec();
        held.extend(claims);
        entry.units = held.into_boxed_slice();
        entry.measure();
    }

    /// Adds `reads` to the declarations the pass names one by one. `None` when it names one
    /// of them already.
    fn name_each(&mut self, reads: Vec<Arc<GraphRead>>) -> Option<()> {
        let mut targets = self.targets.to_vec();
        targets.extend(reads);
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
        Arc::make_mut(&mut self.primary)
            .occurrences
            .remap_tail_probes(&translated);
        self.targets = targets.into_boxed_slice();
        Some(())
    }

    /// Puts the `opened` declarations in place of the claims they were opened from: under
    /// the present keys of their units, or one by one where a unit has none to claim.
    fn claim_again(&mut self, opened: &[OpenedRead], units: &Units<'_, '_>) -> Option<()> {
        if opened.is_empty() {
            return Some(());
        }
        let reopened = opened
            .iter()
            .map(|read| read.before.1.unit())
            .collect::<BTreeSet<_>>();
        let reads = opened
            .iter()
            .map(|read| Arc::clone(&read.now))
            .collect::<Vec<_>>();
        let (named, _, claims) = units.partition(&reads, &vec![false; reads.len()]);
        if !named.is_empty() {
            self.name_each(named)?;
        }
        let mut held = std::mem::take(&mut self.units).into_vec();
        held.retain(|claim| !reopened.contains(claim.unit()));
        held.extend(claims);
        self.units = held.into_boxed_slice();
        self.measure();
        Some(())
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
            let mut opened = Vec::new();
            for claim in &self.units {
                claim.open(replay, graph, &mut opened)?;
            }
            entry.name_each(opened)?;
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

    /// Compares every declaration the pass read with the state it has now. Where `units`
    /// tells which moved, only those in one of these can have another. What it claimed with a
    /// unit is read from `stamped` ([`Units::stamped`]).
    fn compare(
        &self,
        index: &Index<'_>,
        stamped: &StaticReplay,
        units: &DifferingUnits<'_>,
    ) -> Compared<'_> {
        let mut compared = 0;
        let mut follower = Follower::default();
        for read in &self.targets {
            let kept = units.moved.is_some_and(|moved| {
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
            if !read.moved(observed.as_ref(), &units.shifted) {
                return Compared {
                    follower: None,
                    differing: Some(&read.reference),
                    count: compared,
                };
            }
            follower.moved.push(read.as_ref());
        }
        for claim in &self.units {
            let unit = claim.unit();
            if !units.invalid.contains(unit) {
                continue;
            }
            // An edited unit has another key, though the declarations claimed in it may be
            // as they were.
            let opened = if units.shifted.contains(unit) {
                claim.opened(stamped, index)
            } else {
                None
            };
            let Some(opened) = opened else {
                return Compared {
                    follower: None,
                    differing: None,
                    count: compared,
                };
            };
            follower.opened.extend(opened);
        }
        Compared {
            follower: follower.tells_apart(&self.targets).then_some(follower),
            differing: None,
            count: compared,
        }
    }

    /// This pass with `more` questions, which leave its result as it is. A stored pass keeps
    /// no questions, so it names their files too. `None` beyond what one pass can ask.
    fn asking(&self, more: Vec<Arc<Question>>) -> Option<Self> {
        let named = more.iter().filter_map(|question| match question.as_ref() {
            Question::File(path) | Question::Part(path) => Some(Arc::clone(path)),
            _ => None,
        });
        let files = self.files.iter().cloned().chain(named);
        let files = files.collect::<BTreeSet<_>>();
        let asked = self.questions.as_slice().iter().cloned();
        let questions = Questions::from(asked.chain(more).collect::<Vec<_>>());
        if questions.as_slice().len() > QUESTIONS_MAX {
            return None;
        }
        let mut entry = Self {
            files: files.into_iter().collect(),
            questions,
            ..self.clone()
        };
        entry.measure();
        Some(entry)
    }

    /// This pass with the present places of the declarations that `moved`, and its primary
    /// rows where one of them names such a declaration.
    fn following(&self, moved: &[MovedTarget<'_>]) -> (Self, Option<PrimaryRows>) {
        let mut entry = self.clone();
        for target in moved {
            let reference = &target.now.reference;
            let found = entry
                .targets
                .binary_search_by(|read| read.reference.cmp(reference));
            if let Ok(position) = found {
                entry.targets[position] = Arc::clone(target.now);
            }
        }
        let rows = entry.primary_rows.as_mut().and_then(|anchor| {
            let rows = following_rows(&anchor.rows.upgrade()?, moved)?;
            anchor.rows = Arc::downgrade(&rows);
            Some(rows)
        });
        (entry, rows)
    }
}

/// The units a pass has to be compared in.
struct DifferingUnits<'units> {
    /// The units where a declaration can have moved, when they are known.
    moved: Option<&'units BTreeSet<SourceUnitId>>,
    /// The claimed units that are not as they were.
    invalid: BTreeSet<&'units SourceUnitId>,
    /// The units of the files a pass over another file reads the same of as before, but for
    /// places, unless the edit reaches it.
    shifted: BTreeSet<&'units SourceUnitId>,
}

/// What a pass that does not run again takes from the present graph.
#[derive(Default)]
struct Follower<'entry> {
    /// The declarations it names one by one that have another place.
    moved: Vec<&'entry GraphRead>,
    /// The declarations it claimed with the unit of a shifted file.
    opened: Vec<OpenedRead>,
}

impl Follower<'_> {
    const fn is_empty(&self) -> bool {
        self.moved.is_empty() && self.opened.is_empty()
    }

    /// Whether the rows of the pass tell the moved declarations apart. A row states the
    /// identity and the place of its target. When two declarations have both in common, it
    /// does not tell which of them it names.
    fn tells_apart(&self, targets: &[Arc<GraphRead>]) -> bool {
        if self.is_empty() {
            return true;
        }
        let named = targets.iter().filter_map(|read| read.expected.as_ref());
        let named = named.chain(self.opened.iter().map(|read| &read.before));
        let mut placed = BTreeMap::<_, Vec<_>>::new();
        for state in named {
            placed.entry(span(&state.1)).or_default().push(state);
        }
        let named_once = |state: &TargetBinding| {
            let there = placed.get(&span(&state.1)).into_iter().flatten();
            there.filter(|named| **named == state).count() == 1
        };
        let moved = self.moved.iter().filter_map(|read| read.expected.as_ref());
        let opened = self.opened.iter().filter(|read| read.has_moved());
        moved.chain(opened.map(|read| &read.before)).all(named_once)
    }
}

/// How the declarations one pass read stand against the graph now.
struct Compared<'entry> {
    /// What the pass takes from the graph when it does not run again.
    follower: Option<Follower<'entry>>,
    /// The first declaration with another state, when it is named by itself.
    differing: Option<&'entry ContributionReference>,
    /// The declarations looked at.
    count: usize,
}

/// A declaration that has another place in its file than when a pass named it.
pub(super) struct MovedTarget<'read> {
    before: &'read TargetBinding,
    now: &'read Arc<GraphRead>,
}

/// Where a declaration lies in its source, to find it among others.
const fn span(binding: &DeclarationBinding) -> (u64, u64) {
    (binding.range().start(), binding.range().end())
}

/// `rows` with the present places of the declarations that `moved`; `None` when no row names
/// one.
pub(super) fn following_rows(
    rows: &[StaticOccurrence],
    moved: &[MovedTarget<'_>],
) -> Option<PrimaryRows> {
    let mut placed = BTreeMap::<_, Vec<_>>::new();
    for target in moved {
        placed
            .entry(span(&target.before.1))
            .or_default()
            .push(target);
    }
    let place = |row: &StaticOccurrence| {
        let binding = row.target_binding.as_ref()?;
        let target = placed
            .get(&span(binding))?
            .iter()
            .find(|target| target.before.1 == *binding && target.before.0 == row.target)?;
        target.now.expected.as_ref().map(|(_, binding)| binding)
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

/// What one deferred Rust pass gave, before it is added in its turn.
struct RustPassRun {
    apart: FileResolution,
    /// For the macro import pass: its rows, each with the work charged through it. They are
    /// admitted one by one instead of `apart`.
    found: Vec<(StaticOccurrence, usize)>,
    /// What is held of the pass, unless it can keep no record.
    entry: Option<Arc<Entry>>,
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

/// What is kept of a pass whose record gave way, beside its questions in brief, which the
/// index of askers holds. As long as an edit concerns none of them, its rows are those of the
/// publication that ran it, or those of the base for a pass of an overlay.
#[derive(Clone, Copy, Debug)]
struct Settled {
    next: Following,
    /// Only rows from the base can be relocated by [`Places::between`].
    from_overlay: bool,
    /// What it added to the charge.
    bytes: usize,
}

/// The Rust pass that follows another over the same file, if any does.
#[derive(Clone, Copy, Debug)]
struct Following(Option<RustReferencePass>);

/// The place of one [`Settled`].
const SETTLED_BYTES: usize = std::mem::size_of::<(u64, Asker, Settled)>();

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
    /// How many files had their `use` items read, or are gone.
    import_steps: usize,
    /// How many files looked up the types their declarations name.
    member_steps: usize,
    module_files: usize,
    module_bytes: usize,
}

impl RustReuse {
    fn of(index: &Index<'_>, carried: &RustTables) -> Self {
        if let Some(rust) = index.rust_namespaces.get() {
            Self {
                import_steps: rust.import_steps,
                member_steps: rust.member_steps,
                module_files: rust.reused_module_files,
                module_bytes: rust.stated.bytes(),
            }
        } else {
            let stated = carried.modules.as_ref().map(|modules| &modules.stated);
            Self {
                import_steps: 0,
                member_steps: 0,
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
    aliases: Arc<AliasRows>,
}

impl RustModules {
    /// The earlier modules for an update over the files of `changed`.
    fn prior(&self, changed: Vec<ProjectPath>, manifests: ManifestChanges) -> PriorModules<'_> {
        PriorModules {
            selection: &self.selection,
            targets: &self.targets,
            stated: &self.stated,
            aliases: &self.aliases,
            changed,
            manifests,
        }
    }

    fn bytes(&self) -> usize {
        self.selection
            .bytes()
            .saturating_add(self.stated.bytes())
            .saturating_add(self.aliases.bytes())
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct RustTables {
    modules: Option<RustModules>,
    imports: Option<Arc<Imports>>,
    crates: Option<Arc<CrateRows>>,
    member_types: Option<Arc<FileTypes>>,
    landings: Option<Arc<Landings>>,
    wrappers: Option<Arc<WrapperRows>>,
}

impl RustTables {
    /// The earlier preparations for a Rust selection equal to the one they were built from.
    /// A file pass asks for them.
    pub(super) fn prepared(&self) -> PreparedRust<'_> {
        PreparedRust {
            modules: self
                .modules
                .as_ref()
                .map(|modules| modules.prior(Vec::new(), ManifestChanges::default())),
            tables: Some(self.prior(Vec::new(), EditedBodies::default())),
            is_in_pass: true,
        }
    }

    /// These tables for an update over the files of `changed` and the edited `bodies`.
    fn prior(&self, changed: Vec<ProjectPath>, bodies: EditedBodies) -> PriorTables<'_> {
        PriorTables {
            crates: self.crates.as_ref(),
            imports: self.imports.as_ref(),
            member_types: self.member_types.as_ref(),
            landings: self.landings.as_ref(),
            wrappers: self.wrappers.as_ref(),
            changed,
            bodies,
        }
    }

    /// The bytes a publication is charged for the tables it retains.
    fn retained_bytes(&self) -> usize {
        let imports = self.imports.as_ref().map_or(0, |imports| imports.bytes());
        let members = self.member_types.as_ref().map_or(0, |types| types.bytes());
        let landings = self
            .landings
            .as_ref()
            .map_or(0, |landings| landings.bytes());
        let wrappers = self
            .wrappers
            .as_ref()
            .map_or(0, |wrappers| wrappers.bytes());
        let crates = self.crates.as_ref().map_or(0, |crates| crates.bytes());
        let modules = self.modules.as_ref().map_or(0, RustModules::bytes);
        imports
            .saturating_add(modules)
            .saturating_add(crates)
            .saturating_add(landings)
            .saturating_add(wrappers)
            .saturating_add(members)
    }
}

/// Finds the files that are as a previous publication captured them.
pub(super) struct Carrier<'replay> {
    replay: &'replay StaticReplay,
    /// The units outside which every declaration kept its normalized target, and so whether
    /// it is established.
    moved: Cow<'replay, BTreeSet<SourceUnitId>>,
    /// Whether the features, target and flags of every Rust file are the same.
    same_configuration: bool,
    manifests: Option<Arc<CargoManifests>>,
}

impl<'replay> Carrier<'replay> {
    /// The source `document` was captured from before, when its lookup tables cannot
    /// differ: the text, the facts, the placement, the admitted declarations and what the
    /// configuration admits are the same.
    ///
    /// A declaration that was admitted is admitted still while nothing moved in its unit. One
    /// that was not is known to be left out still only when its placement gives it no
    /// identity, as for the parameters and locals of a project.
    pub(super) fn source(
        &self,
        document: &StaticSource<'_>,
    ) -> Option<(&'replay Arc<Source>, Option<&'replay Arc<Declarations>>)> {
        let source = self.replay.sources.get(document.path)?.as_ref()?;
        let admitted = !source.package_binding_admission.contains(&true)
            || !self.moved.contains(document.placement.unit());
        let configured = document.language() != Some(ShippedLanguage::Rust)
            || (self.same_configuration
                && source.chain_modules.is_empty()
                && self
                    .replay
                    .rust
                    .as_ref()
                    .zip(self.manifests.as_ref())
                    .is_some_and(|(held, now)| {
                        document.placement.rust_package().map_or_else(
                            || Arc::ptr_eq(&held.manifests, now),
                            |directory| held.manifests.same_package_configuration(now, directory),
                        )
                    }));
        (admitted
            && configured
            && source.same_syntax_and_content(document)
            && source.same_placement(document)
            && source.leaves_out_the_unplaced_only(document))
        .then(|| (source, self.replay.declarations.get(document.path)))
    }
}

/// How the publication of an overlay's tree stands to the one of its base.
#[derive(Debug)]
struct Overlaid {
    /// The publication of the base.
    base: Weak<PublicationSet>,
    /// The units where a declaration moved between the base and this publication, when that
    /// is known.
    moved: Option<BTreeSet<SourceUnitId>>,
    /// What this publication records of the declarations in those of `moved` that a settled
    /// pass asked about. The next build of the overlay finds the same units moved.
    states: States,
    /// The primary rows of the passes the base does not hold. A pass names rows that live in
    /// a publication, and an overlay keeps those of the files it answers for alone.
    rows: Vec<PrimaryRows>,
}

impl Overlaid {
    fn over(base: &StaticReplay, graph: &NormalizedGraph) -> Option<Self> {
        let base = base.publication.as_ref()?;
        Some(Self {
            base: Weak::clone(base),
            moved: graph.carried_units_from(base).cloned(),
            states: States::default(),
            rows: Vec::new(),
        })
    }
}

/// The recorded passes of the base, when the input is the tree of an overlay.
fn base_of<'index>(index: &'index Index<'_>) -> Option<&'index StaticReplay> {
    index.rust_input.overlaid()?.base.static_replay()
}

/// The uses that the sources several crates compile state in their other crates. They follow
/// from the Rust files, their placements and the Rust context alone.
#[derive(Debug, Clone)]
pub(super) struct SharedUses {
    /// The very rows of the publication, not a copy.
    pub(super) rows: PrimaryRows,
    pub(super) external: Arc<Vec<ExternalOccurrence>>,
    pub(super) used: usize,
}

/// What a publication takes over that leaves every Rust input as it was.
pub(super) struct RustCarry {
    /// The work of the earlier Rust namespaces.
    pub(super) used: usize,
    pub(super) shared_uses: Option<SharedUses>,
}

/// Results retained from one immutable workspace snapshot.
#[derive(Debug, Default)]
pub(crate) struct StaticReplay {
    pub(in crate::static_resolution) jvm: jvm::Names,
    publication: Option<Weak<PublicationSet>>,
    /// Set when this is the publication of an overlay's tree.
    overlaid: Option<Overlaid>,
    javascript: Option<JavaScriptContext>,
    /// Together with the matching sources this rules out a removed module.
    javascript_files: usize,
    rust: Option<RustContext>,
    rust_paths: Vec<ProjectPath>,
    /// External publications can replace a spelled name after the file passes.
    has_dependencies: bool,
    rust_tables: RustTables,
    /// Set once the late passes ran, when several crates compile a source.
    rust_shared_uses: OnceLock<SharedUses>,
    /// Room left after the file passes. An overlay can leave the record holding
    /// the entire allocation even when the publication retains only a few rows.
    shared_room: usize,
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
    /// What the manifests of this publication state.
    manifests: Option<HeldManifests>,
    /// How many of those steps this publication ran.
    pub(crate) python_steps: usize,
    /// How many of their rows differ from the previous publication.
    python_rows: usize,
    /// The claimed units of this publication. An overlay claims those of its base alone, and
    /// its next build reads them there.
    units: Box<[UnitStamp]>,
    rust_references: BTreeMap<(ProjectPath, RustReferencePass), RustPathEntry>,
    /// The passes without a record whose rows are known to stand. None of them is held.
    settled: SharedMap<Asker, Settled>,
    /// The charge of all of them when each came in.
    settled_bytes: usize,
    /// The charge of the held passes beside what they share.
    direct_bytes: usize,
    /// The work the Rust namespaces of this selection charge.
    pub(crate) rust_namespace_used: Option<usize>,
    bytes: usize,
    portable_javascript: OnceLock<Option<Arc<crate::StaticReplayContext>>>,
    portable_rust: OnceLock<Option<Arc<crate::StaticReplayContext>>>,
    #[cfg(test)]
    pub(crate) reused: usize,
    /// How many files this publication resolved, with or without a record.
    #[cfg(test)]
    pub(crate) recomputed: usize,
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
    /// How many files had lookup tables once every pass that is recorded had run.
    #[cfg(test)]
    pub(crate) built_file_tables: usize,
    /// How many files had their Rust imports by place by then.
    #[cfg(test)]
    pub(crate) built_rust_imports: usize,
    #[cfg(test)]
    pub(super) rust_import_steps: usize,
    #[cfg(test)]
    pub(super) rust_member_steps: usize,
    #[cfg(test)]
    pub(crate) reused_rust_module_files: usize,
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
    pub(super) rust_passes_ahead: usize,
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
    /// The passes of the base, when this is the build of an overlay's tree. `previous` is
    /// then the base's record or the one of the overlay's last build over it.
    base: Option<&'index StaticReplay>,
    changed: BTreeSet<ProjectPath>,
    /// How many of the changed files differ by a body edit alone, beside the Python ones.
    shifted: usize,
    shifted_python: usize,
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
    /// What deferred Rust passes gave that ran before their turn.
    rust_ahead: BTreeMap<(&'source ProjectPath, RustReferencePass), RustPassRun>,
    rust_ahead_max: usize,
    /// How many of them there were.
    rust_passes_ahead: usize,
    reused_rust_late: usize,
    recomputed_rust_late: usize,
    /// The files whose rows stay with an earlier publication, and those of them with rows that
    /// take present places.
    left: (usize, usize),
    /// The files with a held pass that took something from the present graph.
    following: BTreeSet<ProjectPath>,
    /// The primary rows written for them, until the join holds them.
    following_rows: Vec<PrimaryRows>,
    /// Evaluated deferred Rust passes, by pass.
    recomputed: usize,
    reused_work: usize,
    recomputed_work: usize,
    /// The largest count of files and graph targets one evaluated file pass recorded,
    /// before its positive reads are compacted.
    recorded_file_reads_max: usize,
    primary: PrimaryLanguages,
    index: &'index Index<'source>,
    artifacts: Option<&'index StaticReplaySource<'index>>,
    /// The held passes by merit, from the first time they exceed the budget.
    ranked: Option<BTreeSet<Rank>>,
    /// Whether everything of the previous publication is taken over, so that what is held
    /// now is what this one states.
    resolves: bool,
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
    /// (`SyntaxFacts::body_edit`, `SyntaxFacts::python_body_edit`) or by places of their
    /// aliases. They are still in
    /// `changed`, so their own passes run again. They keep the Rust context shared
    /// (`StaticReplay::shares_rust_context`), and with it the passes over other files that
    /// read them.
    pub(super) shifted: BTreeMap<ProjectPath, ShiftedFile>,
    /// The changed files whose edit is known by what it touches: Rust files by declarations,
    /// those of `shifted` among them, the Python files that are not in `shifted` by names, and
    /// ECMAScript files by the names it reaches.
    edited: BTreeMap<ProjectPath, EditedFile>,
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
        let claimed = self.units.acquire(&entry.units);
        if claimed.is_none() {
            self.probes.release(&entry.targets);
        }
        claimed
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
    /// The steps that keep their results but take something from the present graph.
    followers: Vec<(AskerId, Follower<'index>)>,
    /// What steps that keep their results ask from now on beside what they asked.
    asking: BTreeMap<AskerId, Vec<Arc<Question>>>,
    /// Declarations found in another state than a step read.
    invalid_reads: usize,
    invalid_units: usize,
    carried_graph_reads: usize,
}

impl<'index, 'source> GraphChecks<'index, 'source> {
    /// The steps of `previous` that read a changed file or another state of a declaration
    /// are added to `stale`.
    ///
    /// When the graph follows that of `previous`, or both follow that of one base, the units
    /// where a binding moved or the membership changed are known. Every other bound
    /// declaration kept its state, so only the steps that read one of those units are
    /// compared, and of their reads only those there. A declaration without a place is in no
    /// unit; each is looked up.
    ///
    /// A step that read a file of `alike` keeps its result when it can take the present
    /// places from the graph. That needs a graph that continues the earlier one.
    fn new(
        index: &'index Index<'source>,
        previous: Option<&'index StaticReplay>,
        (changed, alike): (&BTreeSet<ProjectPath>, &ReadAlike<'_>),
        stale: &mut BTreeSet<AskerId>,
    ) -> Self {
        let units = Units::new(index, previous);
        let Some(previous) = previous else {
            return Self::empty(units);
        };
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_graph_check",
            {
                let askers = &previous.askers;
                let moved = previous.moved_units(index.graph);
                let moved = moved.as_deref();
                let none = ReadAlike::default();
                let alike = if moved.is_some() { alike } else { &none };
                let Readers { again, asking } = alike.readers(Some(index), askers, changed);
                stale.extend(again);
                // Only an overlay takes rows over with other places ([`Replay::moved_since_base`]).
                let overlaid = index.rust_input.overlaid();
                let placed = overlaid.map(|_| alike.placed()).unwrap_or_default();
                let others = changed.iter().filter(|path| !placed.contains_key(path));
                stale.extend(askers.of_any(others.map(ProjectPath::as_str)));
                let mut differing = BTreeSet::new();
                for reference in askers.unplaced() {
                    if index.target_state(reference).is_some() {
                        differing.insert(reference);
                        stale.extend(askers.of(&Question::Unplaced(reference.clone())));
                    }
                }
                let differing_units = DifferingUnits {
                    moved,
                    invalid: units.invalid(previous),
                    shifted: alike.units(),
                };
                let invalid = &differing_units.invalid;
                let candidates = match moved {
                    Some(moved) => askers.of_units(moved.iter().chain(invalid.iter().copied())),
                    None => askers.every().collect(),
                };
                let standing = previous.standing_units(index.graph, |unit| {
                    moved.is_some()
                        && !changed.contains(unit.key().as_str())
                        && !invalid.contains(unit)
                });
                let placed = placed.into_values().collect::<BTreeSet<_>>();
                let differs = |unit: &SourceUnitId, from_overlay: bool| {
                    // A body edit may keep every answer except its position.
                    // Only the base has a map to the present positions. With
                    // just the questions of an overlay pass, ask them again.
                    let is_moved = moved.is_none_or(|moved| moved.contains(unit));
                    (is_moved || invalid.contains(unit))
                        && !standing.contains(unit)
                        && (from_overlay || !placed.contains(unit))
                };
                let candidates = previous.recorded(&candidates, differs, stale);
                let stamped = units.stamped().unwrap_or(previous);
                let budget = crate::ResolutionBudget::current();
                let compare = |number: AskerId| {
                    budget.ready()?;
                    let entry = askers
                        .name(number)
                        .and_then(|asker| previous.held_entry(asker))?;
                    Some((number, entry.compare(index, stamped, &differing_units)))
                };
                #[cfg(feature = "parallel")]
                let compared = {
                    use rayon::prelude::{IntoParallelIterator, ParallelIterator};
                    candidates
                        .into_par_iter()
                        .filter_map(|number| budget.enter(|| compare(number)))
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
                    match found.follower {
                        Some(follower) if follower.is_empty() => {}
                        Some(follower) => followers.push((number, follower)),
                        None => {
                            stale.insert(number);
                        }
                    }
                }
                let (claims, _) = previous.proofs.probes.claims();
                let invalid_units = invalid.len();
                Self {
                    invalid_reads: differing.len(),
                    invalid_units,
                    carried_graph_reads: moved.map_or(0, |_| claims.saturating_sub(reads)),
                    followers,
                    asking,
                    units,
                }
            }
        )
    }

    fn empty(units: Units<'index, 'source>) -> Self {
        Self {
            units,
            followers: Vec::new(),
            asking: BTreeMap::new(),
            invalid_reads: 0,
            invalid_units: 0,
            carried_graph_reads: 0,
        }
    }
}

/// The `shifted` files a pass over another file reads as before, but for places: the Python
/// ones when `python_matches`, the others when `rust_matches`. A Rust file with an item in the
/// edited body is none, and neither is a source several crates compile: its declarations
/// stand at other placements too.
fn read_alike<'files>(
    shifted: &'files BTreeMap<ProjectPath, ShiftedFile>,
    rust: Option<&RustContext>,
    (rust_matches, python_matches): (bool, bool),
) -> BTreeMap<&'files ProjectPath, &'files ShiftedFile> {
    let shared = rust.map_or(&[][..], |rust| rust.shared.as_slice());
    let shared = shared.iter().map(|(path, _)| path).collect::<BTreeSet<_>>();
    let alike = |(path, file): &(&ProjectPath, &ShiftedFile)| {
        if file.is_python {
            python_matches
        } else {
            rust_matches && !file.has_item && !shared.contains(path)
        }
    };
    shifted.iter().filter(alike).collect()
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
            edited,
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
        let mut javascript_files = 0;
        let sources = index
            .files
            .0
            .iter()
            .map(|(&path, file)| {
                if file.language == Some(ShippedLanguage::Rust) {
                    rust_paths.push(file.document.path.clone());
                } else if file.language.is_some_and(ShippedLanguage::is_ecmascript) {
                    javascript_files += 1;
                }
                let prior = previous
                    .filter(|_| !changed.contains(path))
                    .and_then(|previous| previous.sources.get(path))
                    .and_then(Option::as_ref);
                let source = if let Some(prior) = prior {
                    Some(prior.recaptured(Some(capture_key(file.document))))
                } else {
                    let scopes = index.javascript.scopes.get(path);
                    Source::of(file, scopes.and_then(OnceLock::get)).map(Arc::new)
                };
                reused_declarations += usize::from(file.reuses_declarations());
                if source.is_some()
                    && Declarations::reusable(file.document, file.facts)
                    && let Some(lookup) = file.ready_declarations()
                {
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
        #[cfg(not(test))]
        let retained_bytes_max = RETAINED_BYTES_MAX;
        #[cfg(test)]
        let retained_bytes_max = namespace.retained_bytes_max().unwrap_or(RETAINED_BYTES_MAX);
        let room = retained_bytes_max
            .saturating_sub(declaration_bytes)
            .saturating_sub(scope_bytes);
        let (rust_tables, table_bytes) =
            StaticReplay::retain_rust_tables(index, rust.as_ref(), previous, room);
        let base = base_of(index);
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
                        && lists_members(&rows)
                        && previous.has_rust_inputs(rust.as_ref());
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
        // With no row but those of moved declarations the list can still name one of which
        // it is not known what it was.
        if rust_matches && let Some(previous) = previous {
            stale.extend(previous.askers.of_rows(&rows, |_, _| None));
        }
        // A Rust row that differs after all is a declaration that is another now. The steps
        // that asked for a Python row that differs are stale by themselves.
        let matches = (rust_matches && rows.len() == 0, python_matches);
        let read_alike = read_alike(&shifted, rust.as_ref(), matches);
        let before = previous.and_then(|previous| previous.rust.as_ref());
        let read_alike = ReadAlike::new(
            read_alike,
            &edited,
            Known {
                rust: rust_replays && !rust_matches,
                python: python_matches,
                ecmascript: javascript_replays,
            },
            (before, rust.as_ref()),
        );
        let shifted_python = shifted.values().filter(|file| file.is_python).count();
        let checks = GraphChecks::new(
            index,
            previous.filter(|_| {
                javascript_replays || rust_replays || python_matches || !index.jvm.is_empty()
            }),
            (&changed, &read_alike),
            &mut stale,
        );
        if let Some(previous) = previous {
            stale.extend(previous.askers.of_rows(&index.jvm.changed, |_, _| None));
        }
        if let (Some(previous), Some(rows)) = (previous, python_rows) {
            stale.extend(previous.askers.of_rows(rows, |_, _| None));
        }
        let changed_inputs = changed
            .len()
            .saturating_add(checks.invalid_reads)
            .saturating_add(checks.invalid_units);
        let reuse_primary_selection = previous.is_some_and(|previous| {
            let files = index.files.0.len();
            previous.can_reuse_primary_selection(files, changed_inputs, retained_bytes_max)
        });
        let manifests = index.manifest_files.as_ref().map(|files| HeldManifests {
            files: Arc::clone(files),
            modules_used: index.javascript.manifest_work,
            owners: Arc::clone(&index.owners.packages),
        });
        let base_bytes = declaration_bytes
            .saturating_add(manifests.as_ref().map_or(0, HeldManifests::bytes))
            .saturating_add(scope_bytes)
            .saturating_add(table_bytes)
            .saturating_add(index.jvm.bytes())
            .saturating_add(python.as_ref().map_or(0, |python| python.tables.bytes()))
            .saturating_add(2 * std::mem::size_of::<usize>());
        let interned = Arc::new(Interned::beside(&askers));
        let mut replay = Self {
            previous,
            base,
            changed,
            shifted: shifted.len() - shifted_python,
            shifted_python,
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
                overlaid: base.and_then(|base| Overlaid::over(base, index.graph)),
                javascript: Some(javascript),
                javascript_files,
                rust,
                rust_paths,
                has_dependencies: !namespace.dependencies().is_empty(),
                rust_tables,
                jvm: index.jvm.clone(),
                rust_namespace_used: index.rust_namespace_used,
                sources,
                declarations,
                scopes,
                askers,
                python_steps: python.as_ref().map_or(0, |python| python.steps),
                python_rows: python_rows.map_or(0, changed_rows::ChangedRows::len),
                python: python.map(|python| python.tables),
                manifests,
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
            rust_ahead: BTreeMap::new(),
            rust_ahead_max: RUST_AHEAD_MAX,
            rust_passes_ahead: 0,
            reused_rust_late: 0,
            recomputed_rust_late: 0,
            left: (0, 0),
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
            resolves: false,
            interned,
            base_bytes,
            ecmascript_tier: EcmascriptTier::default(),
            reserved_evictions: 0,
            retained_bytes_max,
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
        self.current.settled = previous.settled.clone();
        self.current.settled_bytes = previous.settled_bytes;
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
            let settled = previous.settled_askers();
            again.extend(settled.filter(|asker| differs(&asker.path)).cloned());
        }
        for asker in again {
            let pass = match asker.step {
                Step::Primary => Pass::Primary,
                Step::Rust(pass) => Pass::Rust(pass),
                Step::Table(_) => continue,
            };
            let was_held = self.current.take(&asker.path, pass).is_some();
            if was_held || self.current.unsettle(&asker) {
                self.pending.insert(asker);
            }
        }
        self.follow(previous);
        self.ask_more(previous);
        // When this publication leaves the results less room, they give way together with
        // their answers, not one by one to each new result.
        self.trim();
        self.resolves = true;
    }

    /// Lists the held passes with what they ask from now on beside what they asked. One that
    /// asks more than a pass can hold runs again.
    #[rift_tracing::timed("analysis.static_replay_ask_more", component = "analysis")]
    fn ask_more(&mut self, previous: &StaticReplay) {
        for (number, more) in std::mem::take(&mut self.checks.asking) {
            // The passes taken out above run again and state themselves what they ask.
            let asker = previous.askers.name(number);
            let Some(asker) = asker.filter(|asker| asker.step == Step::Primary) else {
                continue;
            };
            let Some(held) = self.current.take(&asker.path, Pass::Primary) else {
                continue;
            };
            let entry = held.entry().asking(more).map(Arc::new);
            let is_held =
                entry.is_some_and(|entry| self.current.hold(&asker.path, HeldPass::Primary(entry)));
            if !is_held {
                self.pending.insert(asker.clone());
            }
        }
    }

    /// Gives the held passes that name a declaration with another place now its present
    /// place, in what they read and in their rows, and claims the declarations of edited
    /// units again. What the passes asked stays the same.
    #[rift_tracing::timed("analysis.static_replay_follow", component = "analysis")]
    fn follow(&mut self, previous: &'index StaticReplay) {
        let index = self.index;
        let mut followers = std::mem::take(&mut self.checks.followers);
        // The passes taken out above run again and state the present places themselves.
        followers.retain(|(number, _)| {
            let asker = previous.askers.name(*number);
            asker.is_some_and(|asker| self.current.held_entry(asker).is_some())
        });
        let mut present = BTreeMap::<&ContributionReference, Arc<GraphRead>>::new();
        for read in followers.iter().flat_map(|(_, follower)| &follower.moved) {
            present.entry(&read.reference).or_insert_with(|| {
                let state = index.target_state(&read.reference);
                Arc::new(GraphRead {
                    reference: read.reference.clone(),
                    expected: state.map(|(identity, binding)| (identity, binding.clone())),
                    follows: read.follows,
                })
            });
        }
        // Every held pass that names one of these declarations is among the followers.
        for read in present.values() {
            self.current.proofs.probes.replace(read);
        }
        let units = &self.checks.units;
        let follow = |at: usize| {
            let (number, follower) = &followers[at];
            let asker = previous.askers.name(*number)?;
            let named = follower.moved.iter().filter_map(|read| {
                Some(MovedTarget {
                    before: read.expected.as_ref()?,
                    now: present.get(&read.reference)?,
                })
            });
            let opened = follower.opened.iter().filter(|read| read.has_moved());
            let opened = opened.map(|read| MovedTarget {
                before: &read.before,
                now: &read.now,
            });
            let moved = named.chain(opened).collect::<Vec<_>>();
            let (mut entry, rows) = previous.held_entry(asker)?.following(&moved);
            let entry = entry
                .claim_again(&follower.opened, units)
                .map(|()| Arc::new(entry));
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
        // A unit is claimed under one key, so every pass with a claim under the earlier one
        // is taken out before the first is held again.
        let mut taken = Vec::with_capacity(followers.len());
        for (asker, entry, rows, late) in
            each_position(followers.len(), follow).into_iter().flatten()
        {
            let pass = match asker.step {
                Step::Primary => Pass::Primary,
                Step::Rust(pass) => Pass::Rust(pass),
                Step::Table(_) => continue,
            };
            if let Some(held) = self.current.take(&asker.path, pass) {
                taken.push((asker, held, entry, rows, late));
            }
        }
        for (asker, mut held, entry, rows, late) in taken {
            let is_held = entry.is_some_and(|entry| {
                *held.entry_mut() = entry;
                if let (HeldPass::Rust(_, held), Some(late)) = (&mut held, late)
                    && let Some(held) = &mut held.late
                {
                    held.output = Arc::new(late);
                }
                self.current.hold(&asker.path, held)
            });
            if is_held {
                self.following_rows.extend(rows);
                self.following.insert(asker.path.clone());
            } else {
                self.pending.insert(asker.clone());
            }
        }
        // No other pass has a claim on these units. One that has it all the same runs again,
        // since nothing proves what it read there.
        let opened = followers.iter().flat_map(|(_, follower)| &follower.opened);
        let unproven = opened
            .map(|read| read.before.1.unit())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|unit| {
                let ledger = &self.current.proofs.units;
                self.checks.units.is_unproven(ledger, unit)
            })
            .collect::<Vec<_>>();
        let unproven = self.take_unproven(&previous.askers, &unproven);
        self.pending.extend(unproven);
    }

    /// Takes out the passes with a claim on one of these units, which do not have the key
    /// they are claimed under, and names them. There are none unless the ledger is wrong.
    fn take_unproven(&mut self, askers: &Askers, units: &[&SourceUnitId]) -> Vec<Asker> {
        debug_assert!(units.is_empty(), "claims under an earlier key: {units:?}");
        if units.is_empty() {
            return Vec::new();
        }
        let mut taken = Vec::new();
        for number in askers.of_units(units.iter().copied()) {
            let Some(asker) = askers.name(number) else {
                continue;
            };
            let pass = match asker.step {
                Step::Primary => Pass::Primary,
                Step::Rust(pass) => Pass::Rust(pass),
                Step::Table(_) => continue,
            };
            let claims = self.current.held_entry(asker).is_some_and(|entry| {
                let mut claimed = entry.units.iter().map(UnitClaim::unit);
                claimed.any(|unit| units.contains(&unit))
            });
            if claims {
                self.replace(&asker.path, pass);
                taken.push(asker.clone());
            }
        }
        rift_tracing::error!(
            component = "analysis",
            operation = "analysis.static_replay_units",
            units = units.len(),
            passes = taken.len(),
            "Took out held passes with claims under an earlier key of a unit"
        );
        taken
    }

    /// States the units this publication proves the held passes with. A pass with a claim
    /// that is not proven leaves, and the next publication resolves its file again.
    fn stamp_units(&mut self) {
        let (stamps, unproven) = self.checks.units.stamps(&self.current.proofs.units);
        self.current.units = stamps;
        if unproven.is_empty() {
            return;
        }
        let askers = self.current.askers.clone();
        for asker in self.take_unproven(&askers, &unproven.iter().collect::<Vec<_>>()) {
            self.current.forget(&asker);
        }
        self.answer_questions();
    }

    /// The files with a settled pass where any pass names a declaration of a unit that moved
    /// since the base, and the present places of these declarations. Without the places nothing
    /// tells what moved.
    ///
    /// The rows of all passes of a file are read from one publication, so a held pass counts
    /// beside a settled one of its file.
    pub(super) fn moved_since_base(&self) -> (BTreeSet<&ProjectPath>, Option<Places>) {
        let Some(overlaid) = self.index.rust_input.overlaid() else {
            return (BTreeSet::new(), None);
        };
        let (before, now) = (overlaid.base.graph(), self.index.graph);
        let askers = &self.current.askers;
        let moved = now.carried_units_from(&Arc::downgrade(before.publications()));
        let Some(moved) = moved else {
            let settled = self.current.settled_askers();
            return (settled.map(|asker| &asker.path).collect(), None);
        };
        let naming = askers.of_units(moved);
        let naming = naming
            .into_iter()
            .filter_map(|number| askers.name(number))
            .filter(|asker| !matches!(asker.step, Step::Table(_)))
            .filter(|asker| self.current.has_settled(&asker.path));
        let (mut files, mut units) = (BTreeSet::new(), BTreeSet::new());
        for asker in naming {
            files.insert(&asker.path);
            let asked = askers.questions(asker).iter();
            units.extend(asked.filter_map(|question| match question.as_ref() {
                Question::Unit(unit) if moved.contains(unit) => Some(unit),
                _ => None,
            }));
        }
        (files, Some(Places::between(before, now, units)))
    }

    /// Holds what this publication records of the declarations in the files of `places`, for
    /// the next build of the overlay, and how many files are `left` to an earlier publication
    /// and how many of those take present places.
    pub(super) fn keep_states(&mut self, places: &Places, left: (usize, usize)) {
        self.left = left;
        if let Some(overlaid) = &mut self.current.overlaid {
            // Even a file without room for a record can use the whole selection
            // proof next time. Remember the declarations that the base cannot
            // vouch for, just as for readers of moved declarations.
            let moved = overlaid.moved.iter().flatten().filter(|unit| {
                self.index
                    .files
                    .0
                    .get(unit.key().as_str())
                    .is_some_and(|file| file.language.is_some_and(ShippedLanguage::is_ecmascript))
            });
            let mut remaining = MOVED_DECLARATIONS_MAX;
            let moved = moved.take_while(|unit| {
                let records = self.index.graph.file_record_positions(unit).len();
                let Some(room) = remaining.checked_sub(records.saturating_add(1)) else {
                    return false;
                };
                remaining = room;
                true
            });
            let units = places.units().chain(moved).collect::<BTreeSet<_>>();
            overlaid.states = States::of(self.index.graph, units);
        }
    }

    /// Whether the rows the base states of the file at `path` can be taken over with the
    /// present `places` of what they name.
    fn takes_places(&self, path: &ProjectPath, places: Option<&Places>) -> bool {
        let overlaid = self.index.rust_input.overlaid().zip(places);
        overlaid
            .zip(SourceUnitId::for_project(path).ok())
            .is_some_and(|((overlaid, places), unit)| overlaid.base.states_placed(&unit, places))
    }

    /// An overlay can keep all the Rust rows when every input still agrees.
    /// Compare with the base itself, even when the last overlay had a Rust edit.
    /// The base holds the finished rows, including those of shared sources, even
    /// when the replay budget had no room for their separate pass.
    fn leaves_all_rust(&self, moved: &BTreeSet<ProjectPath>) -> bool {
        let (Some(base), Some(context)) = (self.base, self.current.rust.as_ref()) else {
            return false;
        };
        !base.rust_paths.is_empty()
            && self
                .index
                .rust_input
                .overlaid()
                .is_some_and(|overlay| !overlay.base.has_limited_rust_lookups())
            && !base.is_overlaid()
            && !base.has_dependencies
            && !self.current.has_dependencies
            // The overlay can name a possible reader of a new module in
            // another language. The base can restate even a named file
            // once the complete Rust inputs and target locations agree.
            && base.rust_paths.iter().all(|path| !moved.contains(path))
            && base.same_rust_inputs(self.index.graph, &self.index.files.0, context)
    }

    /// A commit can keep Rust inputs that differ from the checkout's. When
    /// `rust_carry_for` proved all of them against the preceding overlay, its
    /// published rows survive even for passes that did not fit the replay budget.
    fn earlier_rust(
        &self,
        moved: &BTreeSet<ProjectPath>,
    ) -> Option<&'source crate::WorkspaceSemantics> {
        let overlay = self.index.rust_input.overlaid()?;
        let earlier = overlay.earlier?;
        let previous = self.previous?;
        (self.index.rust_carried
            && !previous.rust_paths.is_empty()
            && !previous.has_dependencies
            && !self.current.has_dependencies
            && !earlier.has_limited_rust_lookups()
            && earlier.overlay_answers().is_some()
            && std::ptr::eq(earlier.static_replay()?, previous)
            && previous.lies_over(overlay.base.graph().publications())
            && previous.rust_paths.iter().all(|path| !moved.contains(path)))
        .then_some(earlier)
    }

    /// The publication that actually supplied the replay record. An earlier
    /// overlay answers for its own files only, always over this very base.
    fn javascript_publication(&self) -> Option<&'source crate::WorkspaceSemantics> {
        let overlay = self.index.rust_input.overlaid()?;
        let previous = self.previous?;
        let view = if std::ptr::eq(previous, self.base?) {
            overlay.base
        } else {
            let earlier = overlay.earlier?;
            earlier.overlay_answers()?;
            if !previous.lies_over(overlay.base.graph().publications())
                || !std::ptr::eq(previous, earlier.static_replay()?)
            {
                return None;
            }
            earlier
        };
        (self.javascript_replays
            && !previous.has_dependencies
            && !self.current.has_dependencies
            && !view.has_limited_lookups()
            && !overlay.base.has_limited_lookups())
        .then_some(view)
    }

    /// The selection proof also covers passes whose questions did not fit.
    /// Succession compared each source, placement and admission. Check both
    /// module contexts and every declaration that moved relative to the base.
    fn same_javascript_inputs(&self) -> bool {
        let Some(previous) = self.previous else {
            return false;
        };
        if previous.javascript_files != self.current.javascript_files
            || previous.javascript != self.current.javascript
        {
            return false;
        }
        let Some(moved) = previous.moved_units(self.index.graph) else {
            return false;
        };
        let standing = previous.standing_units(self.index.graph, |unit| moved.contains(unit));
        self.index
            .files
            .0
            .values()
            .filter(|file| file.language.is_some_and(ShippedLanguage::is_ecmascript))
            .all(|file| {
                let unit = file.document.placement.unit();
                let path = file.document.path;
                !self.changed.contains(path)
                    && !self.pending.contains(&Pass::Primary.of(path))
                    && !self.following.contains(path)
                    && (!moved.contains(unit) || standing.contains(unit))
            })
    }

    /// A pass that survived the file, package and graph checks still answers
    /// exactly as it did in the last publication. A relocated target needs
    /// the pass's updated rows instead.
    fn keeps_javascript_pass(&self, path: &ProjectPath) -> bool {
        self.previous.is_some_and(|previous| {
            !self.following.contains(path)
                && self
                    .current
                    .follows_as_in(previous, path, Pass::Primary)
                    .is_some()
        })
    }

    /// The files the input leaves to the publication of the base: those outside its
    /// resolution paths whose passes are the very ones the base states, held or settled. The
    /// passes that read something else were taken out, and one that ran again in any build of
    /// the overlay, or names a module with another place, is held anew. So the rows of such a
    /// file are the base's, however many builds of the overlay came between.
    ///
    /// Without an overlay the base is the previous publication.
    ///
    /// The input names the readers of each changed file. One of them with a settled pass
    /// reads nothing that changed, so it is left out too. A file of `moved` is when the base's
    /// rows can take the present `places`.
    ///
    /// Unless the entire Rust selection stays with the base, each publication states
    /// the uses of shared sources itself.
    pub(super) fn left_to_base(
        &self,
        moved: &BTreeSet<ProjectPath>,
        places: Option<&Places>,
    ) -> super::LeftToBase<'source> {
        let Some(base) = self.base.or(self.previous) else {
            return super::LeftToBase::default();
        };
        let javascript = self.javascript_publication();
        let same_javascript = javascript.is_some() && self.same_javascript_inputs();
        let earlier_javascript = javascript.filter(|view| view.overlay_answers().is_some());
        let mut javascript_from_base = BTreeSet::new();
        let all_rust = self.leaves_all_rust(moved);
        let earlier_rust = if all_rust {
            None
        } else {
            self.earlier_rust(moved)
        };
        let shared = [&self.current.rust, &base.rust]
            .into_iter()
            .flatten()
            .flat_map(|rust| &rust.shared)
            .map(|(path, _)| path)
            .collect::<BTreeSet<_>>();
        let paths = self
            .index
            .files
            .0
            .iter()
            .filter(|(_, file)| {
                let path = file.document.path;
                let is_named = self.index.rust_input.resolves(path);
                let held = match file.language {
                    Some(ShippedLanguage::Rust) if all_rust || earlier_rust.is_some() => true,
                    Some(ShippedLanguage::Rust) => {
                        (!is_named || self.base.is_some() && self.current.has_settled(path))
                            && !shared.contains(path)
                            && self.current.stands_as_in(base, path, moved.contains(path))
                    }
                    Some(language) if language.is_ecmascript() && self.base.is_some() => {
                        if same_javascript {
                            return true;
                        }
                        if javascript.is_none() {
                            return false;
                        }
                        if let Some(pass) = self.current.settled.get(&Pass::Primary.of(path))
                            && !pass.from_overlay
                        {
                            // Even an earlier overlay that answered for this
                            // file may have moved its targets. Use the base
                            // rows together with the base's relocation map.
                            if earlier_javascript
                                .and_then(crate::WorkspaceSemantics::overlay_answers)
                                .is_some_and(|answered| answered.contains(path.as_str()))
                            {
                                javascript_from_base.insert(path.as_str());
                            }
                            return !moved.contains(path) || self.takes_places(path, places);
                        }
                        return self.keeps_javascript_pass(path);
                    }
                    // One pass states every row of a file in the other languages.
                    Some(language)
                        if language == ShippedLanguage::Python || language.is_ecmascript() =>
                    {
                        let primary = Pass::Primary;
                        let is_settled = self.current.is_settled(&primary.of(path));
                        (!is_named || self.base.is_some() && is_settled)
                            && self.current.follows_as_in(base, path, primary).is_some()
                    }
                    _ => false,
                };
                held && (!moved.contains(path) || self.takes_places(path, places))
            })
            .map(|(&path, _)| path)
            .collect();
        super::LeftToBase {
            paths,
            all_rust,
            earlier_rust,
            earlier_javascript,
            javascript_from_base,
        }
    }

    /// Goes on as a publication that had this budget from its start.
    #[cfg(test)]
    pub(super) fn set_retained_bytes_max(&mut self, maximum: usize) {
        self.retained_bytes_max = maximum;
        self.trim();
    }

    /// Runs at most `maximum` deferred Rust passes before their turns. With one, each runs in
    /// its turn.
    #[cfg(test)]
    pub(super) fn set_rust_ahead_max(&mut self, maximum: usize) {
        self.rust_ahead_max = maximum;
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
            language if jvm::is_jvm(language) => Some(true),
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
            // Each later build of an overlay would resolve the file again without a record.
            && self.base.is_none()
            && self.current.is_settled(&Pass::Primary.of(path))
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
        let run = || self.index.resolve_file_apart(file, edge_calls);
        let (result, location_hits) = unrecorded(run);
        FileOutput::Computed(result, None, location_hits)
    }

    /// Counts which computed files produced rows without collecting per-file traces.
    pub(super) fn observe_primary(&mut self, file: &File<'_>, output: &FileOutput) {
        if let FileOutput::Computed(apart, _, _) = output
            && apart.resolution.limited
        {
            // Even a pass without a retained entry may have a settled record.
            self.drop_pass(file.document.path, Pass::Primary);
        }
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

    /// Runs the deferred Rust pass whose `turn` it is on several workers, together with the
    /// next ones in `queued` that have to run again too. Each result waits for the turn of
    /// its pass, so everything is added, counted and held in the order of the turns.
    ///
    /// A pass alone runs in its turn, and so does one that nothing is recorded of.
    pub(super) fn run_rust_ahead<'queued>(
        &mut self,
        turn: (&'queued File<'source>, &'queued DeferredReferences),
        queued: impl Iterator<Item = &'queued (&'queued File<'source>, DeferredReferences)>,
    ) {
        // A held pass that gave way since the last group can come due among the waiting ones.
        let room = self.rust_ahead_max.saturating_sub(self.rust_ahead.len());
        let mut due = Vec::new();
        let mut held = 0;
        let queued = queued.map(|(file, sites)| (*file, sites));
        for (file, sites) in std::iter::once(turn).chain(queued) {
            let DeferredReferences::Rust {
                pass,
                macro_imports,
            } = sites
            else {
                continue;
            };
            if self.is_rust_pass_due(file, *pass, macro_imports) {
                due.push((file, *pass, macro_imports.as_slice()));
                held = 0;
            } else if due.is_empty() {
                return;
            } else {
                held += 1;
            }
            if due.len() >= room || held == RUST_HELD_BETWEEN_MAX {
                break;
            }
        }
        if due.len() < 2 {
            return;
        }
        // Built here, so that no worker waits for another to build them.
        self.index.rust();
        let replay = &*self;
        let runs = each_position(due.len(), |at| {
            let (file, pass, macro_imports) = due[at];
            replay.run_rust_pass(file, pass, macro_imports)
        });
        self.rust_passes_ahead += runs.len();
        let turns = due
            .iter()
            .map(|(file, pass, _)| (file.document.path, *pass));
        self.rust_ahead.extend(turns.zip(runs));
        debug_assert!(self.rust_ahead.len() <= self.rust_ahead_max);
    }

    /// Whether the pass runs in its turn or before it, instead of giving a held result again.
    fn is_rust_pass_due(
        &self,
        file: &File<'source>,
        pass: RustReferencePass,
        macro_imports: &[ByteRange],
    ) -> bool {
        let path = file.document.path;
        self.records_rust_passes(path)
            && !self.rust_ahead.contains_key(&(path, pass))
            && self.held_rust_pass(path, pass, macro_imports).is_none()
    }

    fn records_rust_passes(&self, path: &ProjectPath) -> bool {
        let source = self.current.sources.get(path);
        self.current.rust.is_some() && source.is_some_and(Option::is_some)
    }

    /// What is held of a pass here replays: the passes that read something else were taken
    /// out.
    fn held_rust_pass(
        &self,
        path: &ProjectPath,
        pass: RustReferencePass,
        macro_imports: &[ByteRange],
    ) -> Option<&RustPathEntry> {
        let held = self.current.rust_references.get(&(path.clone(), pass));
        held.filter(|held| held.macro_imports.as_ref() == macro_imports)
    }

    /// Runs one deferred Rust pass with a result of its own and records what it read. The
    /// macro import pass gives its rows with the work charged through each.
    fn run_rust_pass(
        &self,
        file: &File<'source>,
        pass: RustReferencePass,
        macro_imports: &[ByteRange],
    ) -> RustPassRun {
        let index = self.index;
        let path = file.document.path.as_str();
        let mut work = Work::new();
        let mut found = Vec::new();
        let (apart, reads) = record(path, Some(&self.interned), || {
            let mut resolution = StaticResolution::default();
            let next = if pass == RustReferencePass::MacroImports {
                found = index.rust_macro_import_rows(file, macro_imports, &mut work);
                for (row, _) in &found {
                    resolution.occurrences.push(row.clone());
                }
                pass.following(file, macro_imports)
            } else {
                index.resolve_deferred_rust(file, pass, macro_imports, &mut work, &mut resolution)
            };
            FileResolution {
                resolution,
                deferred_references: next.map(|pass| DeferredReferences::Rust {
                    pass,
                    macro_imports: macro_imports.to_vec(),
                }),
                used: work.used,
            }
        });
        let entry = Entry::capture(file, &apart, reads);
        RustPassRun {
            apart,
            found,
            entry,
        }
    }

    /// Resolves one deferred Rust reference pass, replaying the earlier result while its
    /// reads still hold. The macro import pass lowers the counts of the whole pass, so its
    /// rows are admitted here, in its turn.
    pub(super) fn resolve_rust_pass(
        &mut self,
        file: &File<'source>,
        pass: RustReferencePass,
        macro_imports: Vec<ByteRange>,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) -> Option<DeferredReferences> {
        let path = file.document.path;
        if !self.records_rust_passes(path) {
            return self
                .index
                .resolve_deferred_rust(file, pass, &macro_imports, work, resolution)
                .map(|pass| DeferredReferences::Rust {
                    pass,
                    macro_imports,
                });
        }
        let prior = self.held_rust_pass(path, pass, &macro_imports).cloned();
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
        let ahead = self.rust_ahead.remove(&(path, pass));
        let RustPassRun {
            apart,
            found,
            entry,
        } = ahead.unwrap_or_else(|| self.run_rust_pass(file, pass, &macro_imports));
        work.used = work.used.saturating_add(apart.used);
        if let Some(result) = entry {
            self.retain_rust_pass(
                path,
                pass,
                RustPathEntry {
                    macro_imports: macro_imports.into_boxed_slice(),
                    result,
                    import_charges: found.iter().map(|&(_, charged)| charged).collect(),
                    late: None,
                },
            );
        } else {
            self.drop_pass(path, Pass::Rust(pass));
        }
        if pass != RustReferencePass::MacroImports {
            resolution.join(file, apart.resolution);
        } else if let Some(left) = super::rust::admit_macro_imports(resolution, found) {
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
        let pass = RustReferencePass::Late;
        let entry = self.current.rust_references.get(&(path.clone(), pass))?;
        let held = entry.late.as_ref()?;
        if self.rust_again.contains(path) && *held.inputs != *inputs {
            return None;
        }
        Some(Arc::clone(&held.output))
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
            if !self.records_rust_passes(path) {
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
            // A settled pass that ran again without a record states what it stated before.
            let is_settled = self.current.is_settled(&Pass::Primary.of(path));
            let is_known = self.current.entries.contains_key(path) || !self.pending.is_empty();
            if !is_settled && is_known {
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
            .saturating_add(self.current.settled.len().saturating_mul(SETTLED_BYTES))
            .saturating_add(self.current.answers.bytes())
    }

    /// Holds what the Rust tables answer to the questions of the steps held now. The answers
    /// count toward the budget like the results.
    #[rift_tracing::timed("analysis.static_rust_answers", component = "analysis")]
    fn answer_questions(&mut self) {
        // Without a Rust file no table is there to ask.
        if self.current.rust.is_none() {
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
        self.current.forget(&asker);
    }

    /// Takes out and returns what is held for a pass whose new result follows.
    fn replace(&mut self, path: &ProjectPath, pass: Pass) -> Option<HeldPass> {
        let held = self.current.take(path, pass)?;
        if let Some(ranked) = &mut self.ranked {
            for reserved in [false, true] {
                ranked.remove(&held.rank(path, reserved));
            }
        }
        Some(held)
    }

    /// Whether this is an overlay whose base has no such result, so that no other publication
    /// states its rows.
    fn is_own(&self, path: &ProjectPath, held: &HeldPass) -> bool {
        self.base
            .is_some_and(|base| !base.has_result(path, held.pass(), held.entry()))
    }

    /// Keeps of a pass without room what it asked, in brief. So a later publication knows
    /// whether an edit concerns the file, and resolves it again only then.
    ///
    /// The rows of the pass must still be readable. An ECMAScript pass can
    /// also read from the previous overlay. During takeover only an unchanged
    /// result can still be found there.
    fn give_way(&mut self, path: &ProjectPath, held: &HeldPass) {
        let asker = held.pass().of(path);
        self.pending.remove(&asker);
        let stated = match self.base {
            None if self.resolves => None,
            base => base.or(self.previous),
        };
        let overlay_rows = self.base.is_some()
            && self
                .index
                .files
                .0
                .get(path.as_str())
                .and_then(|file| file.language)
                .is_some_and(ShippedLanguage::is_ecmascript)
            && (self.resolves
                || self
                    .previous
                    .is_some_and(|previous| previous.has_result(path, held.pass(), held.entry())));
        if !overlay_rows
            && stated.is_some_and(|stated| !stated.has_result(path, held.pass(), held.entry()))
        {
            self.current.forget(&asker);
            return;
        }
        // What is kept in brief may add up to half of the room. That is no share of the
        // records: a question a record asks as well does not count here, and it stays when the
        // record leaves. So passes with many questions in common can take the whole room.
        // They run again only when an edit concerns them, so none is forgotten for a record.
        // The budget itself holds: `trim` forgets them when no record is left to give way.
        let beside = self.base_bytes.saturating_add(self.current.answers.bytes());
        let room = self.retained_bytes_max.saturating_sub(beside) / 2;
        let from_overlay = self.is_own(path, held);
        self.current
            .settle(&asker, held.entry(), room, from_overlay);
    }

    /// Holds a new result in place of the earlier one of the same pass. Beyond the budget
    /// it displaces results of less merit, or is declined.
    fn admit(&mut self, path: &ProjectPath, held: HeldPass, reserved: bool) -> bool {
        let pass = held.pass();
        self.replace(path, pass);
        // A result only this overlay states would run again in each of its later builds.
        let rank = held.rank(path, reserved || self.is_own(path, &held));
        let direct = held.direct_bytes();
        let weakest = self.ranked.as_ref().and_then(BTreeSet::first);
        // An unchanged JVM interface can have declarations but no references.
        // Keep its primary pass so an edit of a subinterface can reuse it.
        let declined = (held.entry().used == 0
            && !jvm::is_jvm(self.index.files.0[path.as_str()].language))
            || direct > self.retained_bytes_max
            || self.charged().saturating_add(direct) > self.retained_bytes_max
                && weakest.is_some_and(|weakest| *weakest >= rank);
        if declined {
            self.give_way(path, &held);
            return false;
        }
        if !self.current.hold(path, held) {
            self.drop_pass(path, pass);
            return false;
        }
        if self.charged() > self.retained_bytes_max && self.ranked.is_none() {
            self.rank_held();
        }
        if let Some(ranked) = &mut self.ranked {
            // The new result was ranked with the others when this is the first excess.
            ranked.remove(&rank.ordinary());
            ranked.insert(rank.clone());
        }
        if !self.displace_for(&rank) {
            if let Some(held) = self.replace(path, pass) {
                self.give_way(path, &held);
            }
            return false;
        }
        self.pending.remove(&pass.of(path));
        true
    }

    /// Ranks every held pass, and offers the ECMAScript ones to their reserved share. Below
    /// the budget no order is needed, and above it one is made once.
    #[rift_tracing::timed("analysis.static_replay_rank", component = "analysis")]
    fn rank_held(&mut self) {
        let base = self.base;
        let is_own = |path: &ProjectPath, pass, entry: &Arc<Entry>| {
            base.is_some_and(|base| !base.has_result(path, pass, entry))
        };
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
            let reserved = is_own(path, Pass::Primary, entry);
            Rank::new(path, Pass::Primary, entry.used, entry.bytes, reserved)
        });
        let deferred = self.current.rust_references.iter();
        let deferred = deferred.map(|((path, pass), held)| {
            let bytes = held.result.bytes.saturating_add(held.extra_bytes());
            let pass = Pass::Rust(*pass);
            let reserved = is_own(path, pass, &held.result);
            Rank::new(path, pass, held.result.used, bytes, reserved)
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
                    let is_held = self.current.hold(&prior.path, held);
                    debug_assert!(is_held, "retained graph proofs agree");
                    if is_held {
                        self.ranked.get_or_insert_default().insert(prior);
                    }
                }
                return false;
            };
            let held = self
                .current
                .take(&weakest.path, weakest.pass)
                .expect("a ranked pass is held");
            self.give_way(&weakest.path, &held);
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
    /// for half of the excess. When the answers alone leave no room, those to the questions
    /// about single tables go instead, until the passes have half of the room.
    fn trim(&mut self) {
        let maximum = self.retained_bytes_max;
        if self.charged() <= maximum {
            return;
        }
        let beside_passes = self.base_bytes.saturating_add(self.current.answers.bytes());
        if beside_passes > maximum {
            let room = maximum.saturating_sub(self.base_bytes);
            let files = self.index.files.0.len();
            self.current
                .answers
                .give_up(&self.answered, room / 2, files);
        }
        if self.ranked.is_none() {
            self.rank_held();
        }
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
                    self.forget_settled();
                    self.answer_questions();
                    return;
                };
                if let Some(held) = self.current.take(&weakest.path, weakest.pass) {
                    self.give_way(&weakest.path, &held);
                }
            }
            self.answer_questions();
        }
    }

    /// Forgets settled passes until the budget holds, when no record is left to give way.
    fn forget_settled(&mut self) {
        let mut settled = self.current.settled_askers().cloned().collect::<Vec<_>>();
        settled.sort_unstable();
        for asker in settled {
            if self.charged() <= self.retained_bytes_max {
                return;
            }
            self.current.forget(&asker);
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
        debug_assert!(self.rust_ahead.is_empty(), "every queued pass had its turn");
        // A step that ran again without a result to hold, or that no longer runs.
        for asker in std::mem::take(&mut self.pending) {
            self.current.forget(&asker);
        }
        let room = self.retained_bytes_max.saturating_sub(self.base_bytes);
        let files = self.index.files.0.len();
        self.current.answers.reconsider(room, files);
        self.answer_questions();
        self.trim();
        // An overlay reserves its room for what its base has not.
        let (reserved_ecmascript_files, reserved_ecmascript_bytes) = if self.base.is_some() {
            (0, 0)
        } else {
            self.promote_ecmascript()
        };
        // The promoted passes can have displaced others, of which something is kept.
        self.answer_questions();
        self.trim();
        if let Some(base) = self.base {
            let rows = self.current.rows_beside(base);
            if let Some(overlaid) = &mut self.current.overlaid {
                overlaid.rows = rows;
            }
        } else {
            self.stamp_units();
        }
        self.current.bytes = self.charged();
        self.current.shared_room = self.retained_bytes_max.saturating_sub(self.current.bytes);
        // A skipped late pass cannot hand on the shared files. Take them
        // from the publication that supplied their rows, within the same budget.
        let held = self.index.left_to_base.get().and_then(|left| {
            if left.all_rust {
                self.base
            } else {
                left.earlier_rust?.static_replay()
            }
        });
        if let Some(uses) = held.and_then(|held| held.rust_shared_uses.get()) {
            self.current.hold_shared_uses(uses.clone());
        }
        let (retained_edge_only_rows, retained_edge_only_bytes, omitted_packed_primary_bytes) =
            self.count_retained_primary();
        let files = self.index.files.0.values();
        let built_file_tables = files.filter(|file| file.tables.get().is_some()).count();
        let probes = &self.current.proofs.probes;
        let (graph_probes, probe_bytes) = (probes.len(), probes.bytes());
        let (probe_slots, unshared_probe_bytes) = probes.claims();
        let unit_bytes = self.current.proofs.units.bytes();
        let compressed_positive_reads = self.current.proofs.units.positive_reads();
        let standalone_bytes = self.current.standalone_charge();
        let rust = RustReuse::of(self.index, &self.current.rust_tables);
        let imports = self.current.rust_tables.imports.as_ref();
        let member_types = self.current.rust_tables.member_types.as_ref();
        let landings = self.current.rust_tables.landings.as_ref();
        let (held_members, unheld_members) = member_types.map_or((0, 0), |types| types.counts());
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
            built_file_tables,
            retained_declaration_files = self.current.declarations.len(),
            reused_scope_files = self.index.javascript.reused_scopes,
            retained_scope_files = self.current.scopes.len(),
            rust_import_steps = rust.import_steps,
            unheld_rust_import_files = imports.map_or(0, |imports| imports.unlisted()),
            retained_rust_import_bytes = imports.map_or(0, |imports| imports.bytes()),
            rust_member_steps = rust.member_steps,
            held_rust_member_files = held_members,
            unheld_rust_member_files = unheld_members,
            retained_rust_member_types = self.current.rust_tables.member_types.is_some(),
            retained_rust_member_bytes = member_types.map_or(0, |types| types.bytes()),
            retained_rust_landing_bytes = landings.map_or(0, |landings| landings.bytes()),
            rust_module_files_reused = rust.module_files,
            rust_module_bytes = rust.module_bytes,
            rust_namespaces_built = self.index.rust_namespaces.get().is_some(),
            recomputed_rust_files = self.rust_recomputed,
            shifted_rust_files = self.shifted,
            shifted_python_files = self.shifted_python,
            reused_rust_passes = self.reused_rust_passes,
            rust_passes_ahead = self.rust_passes_ahead,
            reused_rust_late_files = self.reused_rust_late,
            recomputed_rust_late_files = self.recomputed_rust_late,
            following_files = self.following.len(),
            left_files = self.left.0,
            placed_files = self.left.1,
            rust_carried = self.index.rust_carried,
            rust_left_to_base = self.index.leaves_rust_to_base(),
            retained_rust_path_files = self.current.rust_references.len(),
            recomputed_files = self.recomputed,
            reused_work = self.reused_work,
            recomputed_work = self.recomputed_work,
            recorded_file_reads_max = self.recorded_file_reads_max,
            retained_files = self.current.entries.len(),
            settled_passes = self.current.settled.len(),
            settled_bytes = self.current.settled_bytes,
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
            rust_answers_held = self.current.answers.forms_given_up() == 0,
            rust_forms_given_up = self.current.answers.forms_given_up(),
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
            recomputed: self.recomputed,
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
            built_file_tables,
            #[cfg(test)]
            built_rust_imports: {
                let files = self.index.files.0.values();
                files
                    .filter(|file| file.rust_imports.get().is_some())
                    .count()
            },
            #[cfg(test)]
            rust_import_steps: rust.import_steps,
            #[cfg(test)]
            rust_member_steps: rust.member_steps,
            #[cfg(test)]
            reused_rust_module_files: rust.module_files,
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
            rust_passes_ahead: self.rust_passes_ahead,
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
        numbers.extend(self.askers.of_any(paths.iter().copied()));
        numbers.extend(self.askers.of_units(&units));
        numbers
            .into_iter()
            .filter_map(|number| self.askers.name(number))
            .map(|asker| &asker.path)
            .collect::<BTreeSet<_>>()
            .into_iter()
    }

    /// Whether a later build of the same overlay can take over what this publication holds.
    pub(crate) const fn is_overlaid(&self) -> bool {
        self.overlaid.is_some()
    }

    /// Whether this is the publication of an overlay over the one that holds `base`.
    pub(crate) fn lies_over(&self, base: &Arc<PublicationSet>) -> bool {
        self.overlaid
            .as_ref()
            .is_some_and(|overlaid| std::ptr::eq(overlaid.base.as_ptr(), Arc::as_ptr(base)))
    }

    /// The units where a declaration can have moved between this publication and `graph`, or
    /// `None` when that is not known.
    ///
    /// Two builds of an overlay both follow the base. A unit that moved in neither of them
    /// has its declarations as the base has them in both.
    fn moved_units<'graph>(
        &self,
        graph: &'graph NormalizedGraph,
    ) -> Option<Cow<'graph, BTreeSet<SourceUnitId>>> {
        let publication = self.publication.as_ref()?;
        if let Some(moved) = graph.carried_units_from(publication) {
            return Some(Cow::Borrowed(moved));
        }
        let overlaid = self.overlaid.as_ref()?;
        let before = overlaid.moved.as_ref()?;
        let now = graph.carried_units_from(&overlaid.base)?;
        Some(Cow::Owned(before.union(now).cloned().collect()))
    }

    /// The units this overlay found moved and whose declarations `graph` has as they are
    /// here, among those `asked` holds for. A changed file is judged by its edit instead.
    fn standing_units(
        &self,
        graph: &NormalizedGraph,
        asked: impl Fn(&SourceUnitId) -> bool,
    ) -> BTreeSet<&SourceUnitId> {
        let overlaid = self.overlaid.as_ref();
        overlaid.map_or_else(BTreeSet::new, |held| held.states.standing_in(graph, asked))
    }

    /// The primary rows of the held passes that are not those of `base`.
    fn rows_beside(&self, base: &Self) -> Vec<PrimaryRows> {
        self.entries
            .iter()
            .filter(|(path, _)| !self.holds_primary_of(base, path))
            .filter_map(|(_, entry)| entry.primary_rows.as_ref()?.rows.upgrade())
            .collect()
    }

    /// Whether this publication holds the very primary pass `base` holds of `path`.
    pub(crate) fn holds_primary_of(&self, base: &Self, path: &ProjectPath) -> bool {
        self.entries
            .get(path)
            .zip(base.entries.get(path))
            .is_some_and(|(held, base)| Arc::ptr_eq(held, base))
    }

    /// The result held of a pass over the file at `path`.
    fn result(&self, path: &ProjectPath, pass: Pass) -> Option<&Arc<Entry>> {
        match pass {
            Pass::Primary => self.entries.get(path),
            Pass::Rust(pass) => {
                let held = self.rust_references.get(&(path.clone(), pass))?;
                Some(&held.result)
            }
        }
    }

    /// Whether the very result `entry` is held here for a pass over the file at `path`. A
    /// new result of a pass is always a new allocation.
    fn has_result(&self, path: &ProjectPath, pass: Pass, entry: &Arc<Entry>) -> bool {
        self.result(path, pass)
            .is_some_and(|held| Arc::ptr_eq(held, entry))
    }

    /// What follows `pass` over the file at `path`, when the rows of `pass` are those `base`
    /// states: both hold the same result, or its record gave way here or there and nothing it
    /// asked has another answer since. `None` when that is not known.
    fn follows_as_in(&self, base: &Self, path: &ProjectPath, pass: Pass) -> Option<Following> {
        if let Some(settled) = self.settled.get(&pass.of(path)) {
            return (!settled.from_overlay || base.is_overlaid()).then_some(settled.next);
        }
        let held = self.result(path, pass)?;
        base.has_result(path, pass, held)
            .then(|| held.following_pass())
    }

    /// Whether the rows of every pass of the Rust file at `path` are those `base` states, but
    /// for the places of what they name when the file `is_moved`. A pass that went through all
    /// files leaves nothing that tells.
    fn stands_as_in(&self, base: &Self, path: &ProjectPath, is_moved: bool) -> bool {
        let follows = |pass| {
            self.follows_as_in(base, path, pass).or_else(|| {
                let held = self.result(path, pass).filter(|_| is_moved)?;
                held.is_same_run(base.result(path, pass)?)
                    .then(|| held.following_pass())
            })
        };
        let mut reached = None;
        let mut pass = Pass::Primary;
        while let Some(Following(next)) = follows(pass) {
            let Some(next) = next else {
                return follows(Pass::Rust(RustReferencePass::Late)).is_some();
            };
            // The passes of one file run in their declared order.
            if reached.is_some_and(|reached| next <= reached) {
                return false;
            }
            reached = Some(next);
            pass = Pass::Rust(next);
        }
        false
    }

    /// The passes without a record whose rows are known to stand.
    fn settled_askers(&self) -> impl Iterator<Item = &Asker> {
        let parts = self.settled.parts().iter();
        parts.flat_map(|part| part.iter().map(|(_, asker, _)| asker))
    }

    fn is_settled(&self, asker: &Asker) -> bool {
        self.settled.get(asker).is_some()
    }

    /// Whether a pass over the file at `path` has no record though its rows are known to stand.
    fn has_settled(&self, path: &ProjectPath) -> bool {
        std::iter::once(Pass::Primary)
            .chain(RustReferencePass::ALL.map(Pass::Rust))
            .any(|pass| self.is_settled(&pass.of(path)))
    }

    /// Those of `candidates` whose record tells whether they run again. A pass without one
    /// does when it read a unit that `differs`, and is added to `stale`.
    fn recorded(
        &self,
        candidates: &BTreeSet<AskerId>,
        differs: impl Fn(&SourceUnitId, bool) -> bool,
        stale: &mut BTreeSet<AskerId>,
    ) -> Vec<AskerId> {
        let is_settled = |number: &AskerId| {
            let asker = self.askers.name(*number);
            asker.is_some_and(|asker| self.is_settled(asker))
        };
        let (settled, recorded): (Vec<_>, Vec<_>) =
            candidates.difference(stale).copied().partition(is_settled);
        stale.extend(settled.into_iter().filter(|number| {
            let asker = self.askers.name(*number).expect("a settled asker");
            let pass = self.settled.get(asker).expect("a settled pass");
            self.askers
                .questions(asker)
                .iter()
                .any(|question| match question.as_ref() {
                    Question::Unit(unit) => differs(unit, pass.from_overlay),
                    _ => false,
                })
        }));
        recorded
    }

    /// Keeps in brief what the pass with the result `entry` asked, while everything kept
    /// this way added at most `room` bytes to the charge when it came in.
    fn settle(&mut self, asker: &Asker, entry: &Entry, room: usize, from_overlay: bool) {
        self.forget(asker);
        let before = self.askers.bytes();
        self.askers.register(asker, entry.questions.in_brief());
        let added = self.askers.bytes().saturating_sub(before);
        let bytes = added.saturating_add(SETTLED_BYTES);
        let total = self.settled_bytes.saturating_add(bytes);
        if total > room {
            self.askers.forget(asker);
            return;
        }
        self.settled_bytes = total;
        let next = entry.following_pass();
        self.settled.insert(
            asker.clone(),
            Settled {
                next,
                from_overlay,
                bytes,
            },
        );
    }

    /// Takes out what is kept of a pass without a record; whether there was anything. What
    /// it asked stays registered.
    fn unsettle(&mut self, asker: &Asker) -> bool {
        let Some(settled) = self.settled.remove(asker) else {
            return false;
        };
        self.settled_bytes = self.settled_bytes.saturating_sub(settled.bytes);
        true
    }

    /// Forgets a pass that is not held, with what it asked.
    fn forget(&mut self, asker: &Asker) {
        self.unsettle(asker);
        self.askers.forget(asker);
    }

    /// The held and the settled passes over the file at `path`.
    fn steps_of(&self, path: &ProjectPath) -> impl Iterator<Item = Asker> {
        let primary = self.entries.contains_key(path).then_some(Pass::Primary);
        let first = (path.clone(), RustReferencePass::Paths);
        let deferred = self
            .rust_references
            .range(first..)
            .take_while(move |((held, _), _)| held == path)
            .map(|((_, pass), _)| Pass::Rust(*pass));
        let settled = std::iter::once(Pass::Primary)
            .chain(RustReferencePass::ALL.map(Pass::Rust))
            .map(move |pass| pass.of(path))
            .filter(move |asker| self.is_settled(asker));
        primary
            .into_iter()
            .chain(deferred)
            .map(move |pass| pass.of(path))
            .chain(settled)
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
        let asker = pass.of(path);
        self.unsettle(&asker);
        let entry = held.entry_mut();
        self.proofs.probes.canonicalize(entry);
        let questions = self.askers.register(&asker, entry.questions.clone());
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
        room: usize,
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

        tables.imports = Some(Arc::clone(&rust.imports));
        tables.crates = Some(Arc::clone(&rust.crate_rows));
        tables.landings = Some(Arc::clone(&rust.landings));
        tables.wrappers = Some(Arc::clone(&rust.wrapper_rows));
        tables.modules = Some(RustModules {
            selection: Arc::clone(&rust.module_selection),
            targets: Arc::clone(&rust.cargo_targets),
            stated: Arc::clone(&rust.stated),
            aliases: Arc::clone(&rust.aliases),
        });
        let room = room.saturating_sub(tables.retained_bytes());
        tables.member_types = rust.held_types().map(|types| types.within(room));
        let bytes = tables.retained_bytes();
        (tables, bytes)
    }

    /// The imports of a file and the types its declarations name are kept by file, whatever
    /// was edited. The module selection and the stated rows are updated from the files that
    /// differ in these or have other placements among the `shared` sources: a manifest that
    /// gives its package other features changes the files whose conditional items it admits
    /// otherwise ([`Source::matches`]).
    pub(super) fn rust_tables_for(
        &self,
        graph: &NormalizedGraph,
        files: &BTreeMap<&str, File<'_>>,
        (namespace, shared): (&ModulePlacementInput<'_>, &[StaticSource<'_>]),
    ) -> Option<PreparedRust<'_>> {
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
        let moved = self.moved_units(graph);
        let mut replaced = held.replaced_placements(shared, moved.as_deref());
        let same_manifests = held.manifests == context.manifests;
        if !same_manifests {
            for source in shared {
                if source.placement.rust_package().is_none_or(|directory| {
                    !held
                        .manifests
                        .same_package_configuration(&context.manifests, directory)
                }) {
                    replaced.insert(source.path.clone());
                }
            }
        }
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
            .chain(replaced)
            .collect::<BTreeSet<_>>();
        // The crates and their dependencies follow from every manifest, and so do the items
        // of a file that its features admit.
        let (others, bodies) = if same_manifests {
            self.split_changes(files, (held, shared), &changed)
        } else {
            (changed.iter().cloned().collect(), EditedBodies::default())
        };
        Some(PreparedRust {
            modules: self
                .rust_tables
                .modules
                .as_ref()
                .map(|modules| modules.prior(changed.into_iter().collect(), manifests)),
            tables: Some(self.rust_tables.prior(others, bodies)),
            is_in_pass: false,
        })
    }

    /// Tells the files of `changed` with an edited function body from the other ones. A file
    /// in neither part declares what it declared at the same places, and at most the
    /// declarations moved that its aliases name.
    ///
    /// A file whose earlier facts are gone, or that has other placements, does not count as
    /// one with an edited body.
    fn split_changes(
        &self,
        files: &BTreeMap<&str, File<'_>>,
        (held, shared): (&RustContext, &[StaticSource<'_>]),
        changed: &BTreeSet<ProjectPath>,
    ) -> (Vec<ProjectPath>, EditedBodies) {
        let mut others = Vec::new();
        let mut bodies = EditedBodies::default();
        for path in changed {
            let source = self.sources.get(path).and_then(Option::as_ref);
            let Some((file, source)) = files.get(path.as_str()).zip(source) else {
                others.push(path.clone());
                continue;
            };
            let edit = source.body_edit(file);
            let before = edit.and_then(|_| source.facts.upgrade());
            let is_alike = before.is_some() || source.matches(file) || source.moved_aliases(file);
            if !is_alike || !held.keeps_placements(shared, path, before.is_some()) {
                others.push(path.clone());
            } else if let Some(before) = before {
                bodies.insert(path.clone(), &before, file.document.facts);
            }
        }
        (others, bodies)
    }

    /// The tables a namespace build on first use reuses.
    pub(super) fn carried_rust_tables(&self) -> RustTables {
        self.rust_tables.clone()
    }

    /// What is taken over when the next publication may carry every Rust result: the same
    /// Rust paths with the same syntax, content, placement and package admissions, the same
    /// Rust context, and graph rows of every Rust unit carried unmoved.
    ///
    /// The context names the other placements of each source several crates compile. Such a
    /// source has the facts and the text of the file at its path, which is compared itself.
    pub(super) fn rust_carry_for(
        &self,
        graph: &NormalizedGraph,
        files: &BTreeMap<&str, File<'_>>,
        (namespace, shared): (&ModulePlacementInput<'_>, &[StaticSource<'_>]),
    ) -> Option<RustCarry> {
        let used = self.rust_namespace_used?;
        let shared_uses = self.rust_shared_uses.get().cloned();
        if shared_uses.is_none() && !shared.is_empty() {
            return None;
        }
        let context = RustContext::captured(namespace, shared)?;
        self.same_rust_inputs(graph, files, &context)
            .then_some(RustCarry { used, shared_uses })
    }

    fn same_rust_inputs(
        &self,
        graph: &NormalizedGraph,
        files: &BTreeMap<&str, File<'_>>,
        context: &RustContext,
    ) -> bool {
        if self.rust.as_ref() != Some(context) {
            return false;
        }
        let Some(moved) = self.moved_units(graph) else {
            return false;
        };
        let mut units = context.shared.iter().map(|(_, placement)| placement.unit());
        if units.any(|unit| moved.contains(unit)) {
            return false;
        }
        let mut prior = self.rust_paths.iter();
        files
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
            && prior.next().is_none()
    }

    /// Holds the uses of the sources several crates compile for the next publication.
    pub(super) fn hold_shared_uses(&self, uses: SharedUses) {
        let slots = uses
            .rows
            .capacity()
            .saturating_mul(size_of::<StaticOccurrence>())
            .saturating_add(
                uses.external
                    .capacity()
                    .saturating_mul(size_of::<ExternalOccurrence>()),
            );
        if slots <= self.shared_room
            && uses.retained_size(get_size2::StandardTracker::new()).0 <= self.shared_room
        {
            let _ = self.rust_shared_uses.set(uses);
        }
    }

    fn retain_scopes(
        index: &Index<'_>,
        sources: &BTreeMap<ProjectPath, Option<Arc<Source>>>,
    ) -> (BTreeMap<ProjectPath, Arc<Scopes>>, usize) {
        let mut scopes = BTreeMap::new();
        let mut bytes = 0_usize;
        for (&path, scope) in &index.javascript.scopes {
            let Some(scope) = scope.get() else {
                continue;
            };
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
            || (file.carried.is_none()
                && !self
                    .sources
                    .get(path)?
                    .as_ref()?
                    .same_syntax_and_content(file.document))
        {
            return None;
        }
        work.used = work.used.saturating_add(scopes.used);
        Some(scopes)
    }

    pub(super) fn manifest_files(&self) -> Option<&Arc<ManifestFiles>> {
        self.manifests.as_ref().map(|held| &held.files)
    }

    /// What this publication holds of the manifests, when it read them from `files`.
    fn manifests_of(&self, files: &Arc<ManifestFiles>) -> Option<&HeldManifests> {
        let held = self.manifests.as_ref();
        held.filter(|held| Arc::ptr_eq(&held.files, files))
    }

    pub(super) fn previous_module_context(&self) -> Option<&Arc<ModuleContext>> {
        Some(&self.javascript.as_ref()?.modules)
    }

    /// The ECMAScript context read from `files`, and the work of reading it.
    pub(super) fn module_context(
        &self,
        files: &Arc<ManifestFiles>,
    ) -> Option<(&Arc<ModuleContext>, usize)> {
        let held = self.manifests_of(files)?;
        let context = self.javascript.as_ref()?;
        Some((&context.modules, held.modules_used))
    }

    /// The npm and Python dependency owners read from `files`.
    pub(super) fn package_owners(&self, files: &Arc<ManifestFiles>) -> Option<&Arc<PackageOwners>> {
        let held = self.manifests.as_ref()?;
        held.files.same_owners(files).then_some(&held.owners)
    }

    /// Tells which files of a publication over `graph` are as this one captured them. `None`
    /// when `graph` does not continue the graph of this publication.
    pub(super) fn carrier<'replay>(
        &'replay self,
        graph: &'replay NormalizedGraph,
        namespace: &ModulePlacementInput<'_>,
    ) -> Option<Carrier<'replay>> {
        let moved = self.moved_units(graph)?;
        let context = RustContext::captured(namespace, &[]);
        let same_configuration = self
            .rust
            .as_ref()
            .zip(context.as_ref())
            .is_some_and(|(held, now)| held.agrees_beside_files(now));
        Some(Carrier {
            replay: self,
            moved,
            same_configuration,
            manifests: context.map(|context| context.manifests),
        })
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

    /// What a publication of `index` with the `shared` sources takes over from this one.
    ///
    /// A file that several crates compile counts as changed when its other placements
    /// differ, though its text may not: a crate joined or left it. A step reads such a
    /// placement only through a row of the namespace tables that names the file, or in the
    /// file itself, so the steps of the file and those that read it are all it reaches.
    #[rift_tracing::timed("analysis.static_replay_changes", component = "analysis")]
    pub(super) fn succession(&self, index: &Index<'_>, shared: &[StaticSource<'_>]) -> Succession {
        let files = index.files.0.as_ref();
        let mut changed = BTreeSet::new();
        let mut shifted = BTreeMap::new();
        let mut edited = BTreeMap::new();
        let mut modules = Vec::new();
        for (path, file) in files {
            let held = self.sources.get(*path).and_then(Option::as_ref);
            if held.is_some_and(|held| held.matches(file)) {
                continue;
            }
            let is_ecmascript = file.language.is_some_and(ShippedLanguage::is_ecmascript);
            let shift = held.filter(|_| !is_ecmascript);
            let shift = shift.and_then(|held| held.shifted(file));
            let edit = match file.language {
                Some(ShippedLanguage::Rust) => held.and_then(|held| held.edited(file)),
                Some(ShippedLanguage::Python) if shift.is_none() => {
                    held.and_then(|held| held.edited_python(file))
                }
                _ => None,
            };
            if let Some(shift) = shift {
                shifted.insert(file.document.path.clone(), shift);
            }
            if let Some(edit) = edit {
                edited.insert(file.document.path.clone(), edit);
            }
            if is_ecmascript
                && let Some(held) = held
                && !self.askers.of_files([*path]).is_empty()
            {
                modules.push((held, file));
            }
            changed.insert(file.document.path.clone());
        }
        let compares_names = modules.len() <= edited::COMPARED_MODULES_MAX;
        for (held, file) in modules {
            if let Some(edit) = held.edited_module(file, compares_names) {
                edited.insert(file.document.path.clone(), edit);
            }
        }
        let removed = self.sources.keys();
        changed.extend(
            removed
                .filter(|path| !files.contains_key(path.as_str()))
                .cloned(),
        );
        if let Some(held) = &self.rust {
            // A declaration the graph admits otherwise is read with its unit, which the
            // steps claim.
            changed.extend(held.replaced_placements(shared, Some(&BTreeSet::new())));
        }
        Succession {
            changed,
            shifted,
            edited,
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
    /// changed path, shifted or not, stays in `changed`, so its own passes run again. A pass
    /// over another file reads of a shifted one what lies outside its function bodies, which
    /// is the same but for places: it takes the present ones (`GraphChecks::new`).
    fn shares_rust_context(
        &self,
        context: Option<&RustContext>,
        paths: &[ProjectPath],
        changed: &BTreeSet<ProjectPath>,
        shifted: &BTreeMap<ProjectPath, ShiftedFile>,
    ) -> bool {
        context.is_some()
            && self.rust.as_ref() == context
            && self.rust_paths == paths
            && !paths
                .iter()
                .any(|path| changed.contains(path) && !shifted.contains_key(path))
    }

    /// Whether the Rust tables were built from the same configuration and target. Then only
    /// Rust files, their other placements and manifests differ, and a pass whose files,
    /// graph reads and questions all have their earlier answers reads what it read before:
    /// what a manifest states reaches it through its questions and through the conditions
    /// of the files it read ([`Source::matches`]), and another placement through the file
    /// ([`Self::succession`]).
    fn has_rust_inputs(&self, context: Option<&RustContext>) -> bool {
        self.rust
            .as_ref()
            .zip(context)
            .is_some_and(|(held, context)| held.agrees_beside_files(context))
    }

    /// A full cache already selected the most useful passes from this inventory.
    /// The omitted files are resolved again but need no new recording while the
    /// selection is stable. Changed files and invalid graph probes reopen admission
    /// when they exceed a share of the inventory. Held entries still validate every input.
    fn can_reuse_primary_selection(
        &self,
        files: usize,
        changed_inputs: usize,
        maximum: usize,
    ) -> bool {
        const INPUTS_PER_CHANGE: usize = 32;
        self.bytes >= maximum - maximum / 16 && changed_inputs <= (files / INPUTS_PER_CHANGE).max(1)
    }

    /// How many Rust files had their `use` items read, or are gone.
    #[cfg(test)]
    pub(crate) const fn rust_import_steps(&self) -> usize {
        self.rust_import_steps
    }

    /// How many Rust files looked up the types their declarations name.
    #[cfg(test)]
    pub(crate) const fn rust_member_steps(&self) -> usize {
        self.rust_member_steps
    }

    /// How many Rust files have these types held, and how many look them up in every
    /// publication.
    #[cfg(test)]
    pub(crate) fn rust_member_files(&self) -> (usize, usize) {
        let types = self.rust_tables.member_types.as_ref();
        types.map_or((0, 0), |types| types.counts())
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

    /// Fills the budget, with the primary pass of the file at `path` settled.
    #[cfg(test)]
    pub(crate) fn saturate_without(&mut self, path: &str) {
        let path = ProjectPath::new(path).expect("a path");
        let held = self.take(&path, Pass::Primary).expect("a held pass");
        self.settle(
            &Pass::Primary.of(&path),
            held.entry(),
            RETAINED_BYTES_MAX,
            self.is_overlaid(),
        );
        self.bytes = RETAINED_BYTES_MAX;
    }

    /// The budget of a publication that holds only the primary passes of `paths` beside
    /// everything this one holds without a pass. The other passes held here are settled.
    #[cfg(test)]
    pub(super) fn limit_for_primary(&self, paths: &[&str]) -> usize {
        let mut held = Self::default();
        for (path, entry) in &self.entries {
            if paths.contains(&path.as_str()) {
                let entry = HeldPass::Primary(Arc::clone(entry));
                assert!(held.hold(path, entry), "same graph");
            } else {
                held.settle(&Pass::Primary.of(path), entry, usize::MAX, false);
            }
        }
        let (_, _, base) = self.charges();
        base.saturating_add(held.direct_bytes)
            .saturating_add(held.proofs.bytes())
            .saturating_add(held.askers.bytes())
            .saturating_add(held.settled.len().saturating_mul(SETTLED_BYTES))
    }

    /// The charge of the held passes with what they asked, of the Rust answers, and of
    /// everything else.
    #[cfg(test)]
    pub(crate) fn charges(&self) -> (usize, usize, usize) {
        let passes = self
            .direct_bytes
            .saturating_add(self.proofs.bytes())
            .saturating_add(self.askers.bytes());
        let answers = self.answers.bytes();
        let base = self.bytes.saturating_sub(passes).saturating_sub(answers);
        (passes, answers, base)
    }

    /// The charge of the held passes with what they asked, without what the settled ones did.
    #[cfg(test)]
    pub(super) fn record_bytes(&self) -> usize {
        let mut askers = self.askers.clone();
        for asker in self.settled_askers() {
            askers.forget(asker);
        }
        self.direct_bytes
            .saturating_add(self.proofs.bytes())
            .saturating_add(askers.bytes())
    }

    /// Whether the Rust answers are those to the questions held here, part by part.
    #[cfg(test)]
    pub(crate) fn answers_what_it_asks(&self) -> bool {
        self.answers.stand_beside(&self.askers)
    }

    #[cfg(test)]
    pub(super) fn holds_rust_answers(&self) -> bool {
        self.answers.forms_given_up() == 0
    }

    #[cfg(test)]
    pub(crate) fn held_passes(&self) -> usize {
        self.entries.len() + self.rust_references.len()
    }

    #[cfg(test)]
    pub(crate) const fn settled_passes(&self) -> usize {
        self.settled.len()
    }

    /// The passes over the file at `path` by their order: those with a record, and those
    /// without one whose rows are known to stand.
    #[cfg(test)]
    pub(crate) fn passes_over(&self, path: &ProjectPath) -> (Vec<usize>, Vec<usize>) {
        let later = RustReferencePass::ALL.map(Pass::Rust);
        let passes = [Pass::Primary].into_iter().chain(later).enumerate();
        let (mut held, mut settled) = (Vec::new(), Vec::new());
        for (number, pass) in passes {
            if self.result(path, pass).is_some() {
                held.push(number);
            } else if self.is_settled(&pass.of(path)) {
                settled.push(number);
            }
        }
        (held, settled)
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

    /// Whether this publication took over the uses that `previous` held of the sources several
    /// crates compile.
    #[cfg(test)]
    pub(crate) fn takes_shared_uses_from(&self, previous: &Self) -> bool {
        let held = [self, previous].map(|replay| replay.rust_shared_uses.get());
        matches!(held, [Some(now), Some(before)] if Arc::ptr_eq(&now.rows, &before.rows))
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

    /// The questions of the held primary pass over the file at `path`. Those about a part of
    /// a file it reads as a whole are left out: whether it asks them depends on its order.
    #[cfg(test)]
    pub(super) fn primary_questions(&self, path: &str) -> Vec<Arc<Question>> {
        let questions = self.entries[path].questions.as_slice();
        let whole = questions.iter().filter_map(|question| match &**question {
            Question::File(path) => Some(path),
            _ => None,
        });
        let whole = whole.collect::<BTreeSet<_>>();
        let asked = questions.iter().filter(|question| match &***question {
            Question::Part(path)
            | Question::Export(path, _)
            | Question::Result(path, _)
            | Question::Module(path, _)
            | Question::Declaration(path, ..)
            | Question::Bindings(path) => !whole.contains(path),
            _ => true,
        });
        asked.cloned().collect()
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
    rust_pattern_locals: BTreeSet<SymbolAddress>,
    #[serde(with = "codec::shared_rows")]
    external: Arc<Vec<ExternalOccurrence>>,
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
    /// The external rows of each step that has any.
    external: Vec<Arc<Vec<ExternalOccurrence>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EcmaScriptLater {
    steps: Vec<EcmaScriptStep>,
    #[serde(with = "codec::shared_rows")]
    external: Arc<Vec<ExternalOccurrence>>,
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
                    external: Arc::clone(passes.external()),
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
            external: Arc::new(resolution.external.unsealed().to_vec()),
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
                    rift_syntax::StaticCallee::JvmObject { owner, member } => {
                        range(owner) && range(member)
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
        resolution.external.append_shared(&self.external);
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
                Arc::clone(&ecmascript.external),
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
    fn ordered_declarations_take_linear_comparisons_across_pieces() {
        use std::cmp::Ordering;
        use std::fmt::Write as _;

        std::thread_local! {
            static COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }

        #[derive(Clone, Copy, Eq)]
        struct Name<'a>(&'a str);

        impl Ord for Name<'_> {
            fn cmp(&self, other: &Self) -> Ordering {
                COMPARISONS.set(COMPARISONS.get() + 1);
                self.0.cmp(other.0)
            }
        }

        impl PartialOrd for Name<'_> {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }

        impl PartialEq for Name<'_> {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other).is_eq()
            }
        }

        const COUNT: usize = 12_000;
        let mut source = String::new();
        for at in 0..COUNT {
            writeln!(source, "function item{at:05}() {{}}").expect("write declaration");
        }
        let document = crate::static_resolution::tests::syntax("declarations.js", &source);
        let names = document
            .symbols()
            .iter()
            .filter(|symbol| symbol.name.starts_with("item"))
            .map(|symbol| Name(&symbol.qualified_name));
        let mut targets = names
            .map(|name| {
                (
                    name,
                    Observed {
                        state: None,
                        follows: false,
                    },
                )
            })
            .collect::<Vec<_>>();
        // Count the comparisons made by inserting each piece's observations into
        // one ordered map, on the same keys and in the same order.
        let mut tree = BTreeMap::new();
        COMPARISONS.set(0);
        for (name, read) in &targets {
            tree.entry(*name).or_insert(read.follows);
        }
        let inserted = COMPARISONS.replace(0);
        order_targets(&mut targets);
        let compared = COMPARISONS.get();
        assert_eq!(targets.len(), COUNT);
        assert!(targets.iter().map(|(key, _)| key).eq(tree.keys()));
        assert!(
            compared <= 3 * COUNT && inserted > 3 * COUNT,
            "{compared} comparisons, {inserted} by insertion"
        );
    }

    #[test]
    fn a_step_in_pieces_records_what_it_reads_in_one() {
        let paths = ["a.py", "b.py", "own.py", "c.py"];
        let read = |at: usize| {
            record_name(paths[at % 4], ["first", "second", "third"][at % 3]);
            // From here on the step reads one file as a whole and the tree of another.
            if at == 7 {
                record_file("b.py");
                record_tree("d.py");
            }
            at
        };
        let interned = Arc::default();
        let run = |pieces: bool| {
            record("own.py", Some(&interned), || {
                if pieces {
                    each_piece(24, read)
                } else {
                    (0..24).map(read).collect()
                }
            })
        };
        let ((whole, mut reads), (joined, mut pieces)) = (run(false), run(true));
        assert_eq!(joined, whole);
        assert_eq!(pieces.files, reads.files);
        assert_eq!(pieces.parts, reads.parts);
        assert_eq!(pieces.trees, reads.trees);
        let asked = pieces.questions();
        for question in reads.questions().as_slice() {
            assert!(asked.as_slice().contains(question), "{question:?}");
        }
    }

    /// Each piece reads declarations of the graph and asks the tables for rows, for keys they
    /// do not have and for paths below a prefix. Some of it another piece reads as well.
    #[test]
    fn a_step_in_pieces_keeps_the_targets_and_the_questions_of_each() {
        let key = |text: &str| text.split("::").map(str::to_owned).collect::<Vec<_>>();
        let target = |name: &str| {
            let provider = rift_core::ProviderId::new("syntax").expect("a provider");
            let symbol = rift_core::ProviderSymbolId::new(name).expect("a symbol");
            ContributionReference::new(provider, symbol)
        };
        let path = ProjectPath::new("src/placed.rs").expect("a path");
        let unit = SourceUnitId::for_project(&path).expect("a unit");
        let range = rift_core::SourceRange::new(0, 4).expect("a range");
        let placed = (
            NormalizedTarget::Contribution(target("placed")),
            DeclarationBinding::new(unit.clone(), range),
        );
        let observe = |name: &str, state: Option<TargetBinding>, follows: bool| {
            reads(|reads| {
                reads
                    .targets
                    .push((target(name), Observed { state, follows }));
            });
        };
        let mut table = lookups::Table::new(TableName::Types);
        table.insert(key("app::First"), "row");
        table.insert(key("app::Last"), "row");
        let form = table.form();
        // The second piece alone reads the place of the target too, so no row follows it.
        let read = |at: usize| match at {
            0 => {
                observe("placed", Some(placed.clone()), true);
                assert!(table.get(&key("app::First")).is_some());
                assert!(table.get(&key("app::Lost")).is_none());
            }
            1 => {
                observe("placed", Some(placed.clone()), false);
                lookups::record_below(form, &key("app::first"));
            }
            2 => {
                observe("placed", Some(placed.clone()), true);
                assert!(table.get(&key("app::Lost")).is_none());
                lookups::record_below(form, &key("app::first"));
            }
            _ => {
                observe("unplaced", None, false);
                assert!(table.contains_key(&key("app::Last")));
                assert!(!table.contains_key(&key("app::Absent")));
            }
        };
        let interned = Arc::default();
        let run = |pieces: bool| {
            let ((), reads) = record("src/own.rs", Some(&interned), || {
                if pieces {
                    each_piece(4, read);
                } else {
                    (0..4).for_each(read);
                }
            });
            reads
        };
        let (mut whole, mut pieces) = (run(false), run(true));
        for reads in [&whole, &pieces] {
            let targets = reads.targets.iter();
            let targets = targets.map(|(name, read)| (name, read.state.as_ref(), read.follows));
            assert_eq!(
                targets.collect::<Vec<_>>(),
                [
                    (&target("placed"), Some(&placed), false),
                    (&target("unplaced"), None, false),
                ]
            );
        }
        let row = |name: &str| Question::Row(form, lookups::Key::Path(key(name)));
        let expected = Questions::from(
            [
                Question::Unit(unit),
                Question::Unplaced(target("unplaced")),
                row("app::First"),
                row("app::Lost"),
                row("app::Absent"),
                Question::Present(form, lookups::Key::Path(key("app::Last"))),
                Question::Below(form, key("app::first")),
            ]
            .map(Arc::new)
            .to_vec(),
        );
        assert_eq!(whole.questions().as_slice(), expected.as_slice());
        assert_eq!(pieces.questions().as_slice(), expected.as_slice());
    }

    /// One piece alone asks more than the list holds, or goes through all files. The step then
    /// has no list of questions, or no record at all, as when it runs in one.
    #[test]
    fn a_step_in_pieces_keeps_that_one_of_them_has_no_list_or_no_record() {
        let interned = Arc::default();
        let run = |pieces: bool, read: &(dyn Fn(usize) + Sync)| {
            let ((), reads) = record("own.py", Some(&interned), || {
                if pieces {
                    each_piece(2, read);
                } else {
                    (0..2).for_each(read);
                }
            });
            reads
        };
        // The other piece reads a part of a file and lists nothing for it.
        let many = |at: usize| match at {
            0 => record_name("part.py", ""),
            _ => {
                for number in 0..=QUESTIONS_MAX {
                    let key = || lookups::Key::Path(vec![format!("a{number}")]);
                    lookups::record_answer(TableName::Types, key);
                }
            }
        };
        let expected = Questions::from(vec![
            Arc::new(Question::File("part.py".into())),
            Arc::new(Question::Unlisted(TableGroup::Rust)),
        ]);
        let through_all = |at: usize| {
            if at == 1 {
                assert_eq!(Files::default().values().len(), 0);
            }
        };
        for pieces in [false, true] {
            let mut reads = run(pieces, &many);
            assert!(!reads.uncached, "in pieces: {pieces}");
            assert_eq!(reads.questions().as_slice(), expected.as_slice());
            assert!(run(pieces, &through_all).uncached, "in pieces: {pieces}");
        }
    }

    #[test]
    fn shared_uses_count_where_no_publication_counts_them() {
        const ROWS: usize = 4;
        let replay = StaticReplay {
            shared_room: RETAINED_BYTES_MAX,
            ..StaticReplay::default()
        };
        let (empty, _) = replay.retained_size(get_size2::StandardTracker::new());
        let rows = Arc::new(Vec::with_capacity(ROWS));
        replay.hold_shared_uses(SharedUses {
            rows,
            external: Arc::default(),
            used: 0,
        });
        let (held, tracker) = replay.retained_size(get_size2::StandardTracker::new());
        assert!(held >= empty + ROWS * size_of::<StaticOccurrence>());
        // Rows that are counted already are not counted again.
        let (again, _) = replay.retained_size(tracker);
        assert!(again <= empty);
    }

    #[test]
    fn rust_dependency_publications_are_outside_local_replay() {
        crate::input::with_dependency_fixture(|dependency, input| {
            assert!(RustContext::captured(&input, &[]).is_none());
            let dependencies = [dependency];
            let package = input
                .with_dependencies(&dependencies)
                .expect("package witness");
            assert!(RustContext::captured(&package, &[]).is_none());
            let local = ModulePlacementInput::project(
                &rift_protocol::identity::SymbolNamespace::Local,
                input.language(),
                input.files(),
                input.context_sources(),
                &[],
                crate::ExactPackageLimits::new(8, 1_048_576),
            )
            .expect("local project");
            assert!(local.with_dependencies(&dependencies).is_err());
        });
    }

    #[test]
    fn rust_replay_context_holds_manifests_wherever_the_input_lists_them()
    -> Result<(), rift_error::RiftError> {
        let path = ProjectPath::new("Cargo.toml")?;
        let language = ShippedLanguage::Rust.language();
        let namespace = rift_protocol::identity::SymbolNamespace::Local;
        let captured = |text: &str, among_files: bool| {
            let file_key = crate::test_capture::captured_key(text);
            let sources = [crate::PackageSource::new(&path, text).with_identity(&file_key)];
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
