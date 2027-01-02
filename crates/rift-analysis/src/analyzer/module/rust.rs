//! Rust crate namespaces established by captured Cargo metadata: the library of each
//! package, then its binaries, examples, integration tests and benchmarks.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace, SymbolPath};
use rift_protocol::index::python_identifier_is_valid;
use rift_protocol::read::Language;
use rift_protocol::read::ProjectPath as ObservationPath;
use rift_syntax::{
    RustGrammarSyntaxKind as K, RustKeyword, RustSymbolKind, ShippedLanguage, SyntaxFacts,
    SyntaxLimits,
};

use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use self::configuration::Admission;
use self::file_rows::FileRows;
use self::local_declarations::{Bindings, LocalBindings, LocalDeclarations};
use crate::ModulePlacementInput;

pub(super) mod configuration;
pub(super) mod file_rows;
mod implementations;
mod local_declarations;
mod macro_methods;
mod macro_types;
mod macros;
mod manifest_changes;
mod manifests;
mod module_scope;
mod module_sources;
mod namespaces;
mod reexports;
mod shared;
mod thread_locals;

pub(crate) use manifest_changes::{CargoTargets, ManifestChanges};
pub(crate) use manifests::CargoManifests;
pub(crate) use shared::SharedRustModule;

pub(crate) use module_scope::file_scope;

/// The modules the conditional item chains of one file declare, each with whether the
/// configuration admits its branch: admitted when one declaring branch is, inactive when
/// every one is not, unknown otherwise.
pub(crate) fn chain_modules<'a>(
    source: &'a str,
    syntax: &SyntaxFacts,
    configuration: Option<&configuration::Configuration<'_>>,
) -> BTreeMap<&'a str, configuration::Admission> {
    let mut modules = BTreeMap::new();
    let Some(limits) = syntax.syntax_limits() else {
        return modules;
    };
    let registry = configuration.is_some_and(configuration::Configuration::registry_cfg_if)
        && macros::allows_registry_path(syntax);
    for (range, _, _) in syntax.macro_invocations().unwrap_or_default() {
        let Some(tokens) = macros::chain::token_texts(source, *range, limits) else {
            continue;
        };
        let named = if registry {
            macros::chain::registry_path(&tokens)
                .filter(|_| {
                    tokens.starts_with(&[":", ":"]) || !macros::binds_cfg_if(syntax, source, *range)
                })
                .unwrap_or(&tokens)
        } else {
            &tokens
        };
        let Some(chain) = macros::chain::modules(named, limits.syntax_depth_max()) else {
            continue;
        };
        for (name, condition) in chain {
            let admitted = configuration
                .map_or_else(configuration::Admission::default, |configuration| {
                    configuration.conditions(&condition)
                });
            modules
                .entry(name)
                .and_modify(|status: &mut configuration::Admission| {
                    *status = status.either(admitted);
                })
                .or_insert(admitted);
        }
    }
    modules
}

pub(super) fn manifest_path(directory: &str) -> String {
    if directory.is_empty() {
        "Cargo.toml".into()
    } else {
        format!("{directory}/Cargo.toml")
    }
}

/// Establishes the selected library root from captured metadata once per inventory.
pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    selected: &[super::SelectedFile<'_>],
) -> super::PreparedModule {
    prepare_with(input, selected, &mut FileRows::default())
}

/// [`prepare`] with the rows of each file `rows` still holds from the publication before.
pub(super) fn prepare_with(
    input: &ModulePlacementInput<'_>,
    selected: &[super::SelectedFile<'_>],
    rows: &mut FileRows<'_>,
) -> super::PreparedModule {
    let Some(inventory) = selected_inventory(selected) else {
        return super::PreparedModule::default();
    };
    let originals = original_sources(input);
    let targets = if input.namespace().is_local()
        || matches!(input.namespace(), SymbolNamespace::Package { manager, .. } if manager == "cargo")
    {
        cargo_targets(input, &inventory)
    } else {
        CargoTargets::default()
    };
    let mut configurations = configuration::Configurations::new(input);
    let Some((assigned, pending, targets, crate_preludes, walks)) =
        library_roots_pending(input, &inventory, &mut configurations, targets)
    else {
        return super::PreparedModule::default();
    };
    let walk = walked(
        input,
        (&inventory, &originals),
        (&configurations, &crate_preludes),
        (assigned, pending, targets, walks),
        rows,
    );
    let ModuleWalk {
        assigned,
        projected,
        mut walks,
        mut files,
        declaring,
        doubts,
        mut binding_dependents,
        ..
    } = walk;
    let admitted = module_admission(&declaring, &doubts.mixed, assigned.len());
    let shared_rust_modules = projections(
        input,
        projected,
        (&inventory, &originals),
        (&configurations, &crate_preludes),
        (&mut files, &mut *rows),
    );
    configurations.primary = std::sync::Arc::new(files.packages);
    let covered = covered(&assigned, &shared_rust_modules);
    let kept = kept_placements(input, &assigned, &shared_rust_modules);
    let rust_modules = place_implementations(
        input,
        selected,
        &assigned,
        &configurations,
        &admitted,
        (&shared_rust_modules, &kept),
        (&mut files.anchors, &mut *rows),
    );
    walks.manifest_dependents(covered.keys(), &mut binding_dependents);
    let mut prepared = super::PreparedModule {
        binding_dependents: std::sync::Arc::new(binding_dependents),
        outside_modules: walks.outside_modules(input, (&inventory, &originals), &covered, rows),
        rust_crates: walks.charged(file_crates(&assigned, &shared_rust_modules, &kept)),
        anchors: files.anchors,
        rust_macro_items: files.macro_items,
        rust_macro_expansions: files.expansions,
        rust_replaced_scopes: files.replaced,
        rust_modules,
        rust_packages: std::sync::Arc::clone(&configurations.primary),
        shared_rust_modules,
        ..Default::default()
    };
    thread_locals::retain_public(&mut prepared);
    module_sources::retain(input, &inventory, &declaring, &admitted, &mut prepared);
    macro_methods::retain(input, selected, &configurations, &admitted, &mut prepared);
    let exports = crate::resolution_budget::Lookup::start();
    local_exports(
        input,
        selected,
        (&files.requested, &files.globs),
        (&assigned, &admitted, &configurations),
        &mut prepared,
        rows,
    );
    prepared.limited_exports = exports.out_of_memory();
    for (path, namespace) in &assigned {
        if namespace.len() == 1 {
            retain_root_anchor(input, path, &inventory, namespace, &mut prepared);
        }
    }
    namespaces::separate(selected, &mut prepared, rows);
    prepared
}

#[cfg(test)]
thread_local! {
    /// The passes and the steps of the last module walk of this thread.
    static WALK_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// What the closing pass of the last module walk on this thread saw of its journals.
    static WALK_JOURNAL: std::cell::Cell<JournalSeen> = const {
        std::cell::Cell::new(JournalSeen {
            targets: 0,
            refused: 0,
            added: 0,
            taken: 0,
            before: 0,
            after: 0,
        })
    };
    /// The work the globs of the last preparation took, and the re-export requests it read.
    static EXPORT_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// The entries the walk held before the target root the closing pass follows.
    static WALK_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The module walk of the inventory without the targets whose module trees are refused.
/// One pass finds every target it refuses, and the next walks every other crate without
/// them, so nothing a refused walk placed remains. A pass without a refused target may
/// follow modules that target kept from the others, and refuse more: each pass leaves
/// out only the targets it refused. The read of the target roots and every pass count
/// their steps as one work of the inventory. Once it is spent, one closing pass follows
/// and ends the walk: it takes back what each target it refuses placed, so the targets
/// it walked whole keep their addresses, and it leaves out the targets it has no step
/// left for. The module tree of a library is never refused: it leaves out a circular
/// `mod` item alone.
fn walked(
    input: &ModulePlacementInput<'_>,
    (inventory, originals): (&BTreeMap<&str, &super::SelectedFile<'_>>, &Originals<'_>),
    (configurations, crate_preludes): (
        &configuration::Configurations<'_>,
        &BTreeMap<String, rift_syntax::RustPreludeMacros>,
    ),
    (assigned, pending, mut targets, walks): (
        BTreeMap<String, Vec<String>>,
        Pending,
        Pending,
        PackageWalks,
    ),
    rows: &mut FileRows<'_>,
) -> ModuleWalk {
    let mut work = shared::Work::of(inventory.len());
    let mut passes = 0_usize;
    #[cfg(test)]
    WALK_JOURNAL.set(JournalSeen::default());
    loop {
        passes = passes.saturating_add(1);
        let closing = work.closing();
        let contested = contested_modules(
            input,
            (inventory, originals, configurations),
            &mut targets,
            &mut work,
            rows,
        );
        if !closing && work.spent() {
            work.close();
            continue;
        }
        let mut walk = ModuleWalk::new(
            assigned.clone(),
            (pending.clone(), targets.clone()),
            (contested, work),
            walks.clone(),
        );
        walk.run(
            input,
            (inventory, originals),
            (configurations, crate_preludes),
            rows,
        );
        work = walk.work;
        if closing || (walk.refused.is_empty() && !work.spent()) {
            rift_tracing::info!(
                component = "analysis",
                operation = "analysis.rust_prepare_walk",
                passes = passes,
                steps = work.steps(),
                "Walked the Rust module trees of every crate"
            );
            #[cfg(test)]
            WALK_WORK.set((passes, work.steps()));
            rows.spent = closing;
            return walk;
        }
        targets.retain(|(root, ..)| !walk.refused.contains(root));
        if work.spent() {
            work.close();
        }
    }
}

/// One entry the walk of a target root added to the state of the module walk.
enum WalkAdded {
    /// The walk moved on to a target root; whether it had moved on to the targets before.
    Target(bool),
    /// A file assigned to a crate namespace.
    Assigned(String),
    /// A module path a file is projected at.
    Projected(String, Vec<String>),
    /// One more parent that declares a module file.
    Declaring(String),
    /// A child module file of a parent file.
    Dependent(String, String),
}

/// What the closing pass saw of its journals, for the tests of the module walk.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
struct JournalSeen {
    /// Target roots the closing pass kept a journal for.
    targets: usize,
    /// Target roots the closing pass refused.
    refused: usize,
    /// Journal entries the refused targets added.
    added: usize,
    /// Journal entries the closing pass took back.
    taken: usize,
    /// Entries the walk held before each refused target, summed.
    before: usize,
    /// Entries the walk held once each refused target was taken back, summed.
    after: usize,
}

/// The module walk over every selected library root, then over the roots of the other
/// Cargo targets, and what it accumulates.
struct ModuleWalk {
    /// The crate namespace of each file a walk reached.
    assigned: BTreeMap<String, Vec<String>>,
    pending: Pending,
    /// Roots of the Cargo targets other than a library, walked once every library walk
    /// ends, so a module a library reaches keeps its library namespace.
    targets: Pending,
    /// Files a walk reached at a module path another walk placed them at: the walk
    /// follows their module declarations for its own cycles, and places nothing.
    retraced: Pending,
    /// Files the module trees of several targets reach under different module paths, with
    /// those paths: no target walk assigns them a single namespace.
    contested: Contested,
    /// The module paths and textual scopes the target walks reached each contested file
    /// under, one projection each.
    projected: Projected,
    /// Whether the walk has moved on to the targets.
    in_targets: bool,
    /// The target root whose module tree the walk follows.
    target: Option<String>,
    /// The target roots whose module trees the walk refused.
    refused: std::collections::BTreeSet<String>,
    /// The work of the inventory, with the module files this walk took from its queues.
    work: shared::Work,
    /// What the walk of the target root it follows added here, kept by the closing pass
    /// beside the journals of `routes` and `files`: a refused module tree takes back
    /// those entries alone.
    journal: shared::Journal<WalkAdded>,
    walks: PackageWalks,
    routes: shared::Routes,
    files: FileProducts,
    declaring: BTreeMap<String, Vec<(String, Declaring)>>,
    doubts: Doubts,
    binding_dependents: BTreeMap<String, std::collections::BTreeSet<String>>,
}

/// Module files the library walks place under a condition the configuration does not
/// establish.
#[derive(Default)]
struct Doubts {
    /// Files whose assigned module path stands under such a condition.
    assigned: std::collections::BTreeSet<String>,
    /// Those of them another module path places without one. Which of the two a crate has
    /// is not known, so neither supplies edges.
    mixed: std::collections::BTreeSet<String>,
}

impl ModuleWalk {
    /// The walk before its first step: the library roots assigned and queued, the roots
    /// of the other targets queued behind them.
    fn new(
        assigned: BTreeMap<String, Vec<String>>,
        (pending, targets): (Pending, Pending),
        (contested, work): (Contested, shared::Work),
        walks: PackageWalks,
    ) -> Self {
        Self {
            assigned,
            pending,
            targets,
            retraced: Pending::new(),
            contested,
            projected: BTreeMap::new(),
            in_targets: false,
            target: None,
            refused: std::collections::BTreeSet::new(),
            work,
            journal: shared::Journal::new(),
            walks,
            routes: shared::Routes::new(),
            files: FileProducts::new(),
            declaring: BTreeMap::new(),
            doubts: Doubts::default(),
            binding_dependents: BTreeMap::new(),
        }
    }

    /// The next target root no walk has reached yet, assigned to its crate namespace
    /// unless several targets reach it. Answers `None` once the work of the inventory is
    /// spent: the closing pass leaves the other targets out, an earlier pass leaves them
    /// to the closing one.
    fn next_target(&mut self) -> Option<PendingRoot> {
        if self.work.spent() {
            if self.work.closing() && !self.targets.is_empty() {
                rift_tracing::warn!(
                    component = "analysis",
                    operation = "analysis.rust_prepare_walk",
                    targets = self.targets.len(),
                    "Left out the Rust targets the spent work of the module walks did not reach"
                );
                self.targets.clear();
            }
            return None;
        }
        while let Some(target) = self.targets.pop_front() {
            if self.assigned.get(&target.0) == Some(&target.1) {
                continue;
            }
            if self.work.closing() {
                self.begin();
            }
            // A root a library reaches keeps its library namespace; the target walk
            // projects it under the target's own name.
            if !self.contested.contains_key(&target.0) && !self.assigned.contains_key(&target.0) {
                self.journal.add(|| WalkAdded::Assigned(target.0.clone()));
                self.assigned.insert(target.0.clone(), target.1.clone());
            }
            let in_targets = std::mem::replace(&mut self.in_targets, true);
            self.journal.add(|| WalkAdded::Target(in_targets));
            self.target = Some(target.0.clone());
            return Some(target);
        }
        None
    }

    /// Starts the journals of the next target root: each one keeps what the walk of that
    /// root adds, and none copies what the walk holds.
    fn begin(&mut self) {
        #[cfg(test)]
        {
            let mut seen = WALK_JOURNAL.get();
            seen.targets += 1;
            WALK_JOURNAL.set(seen);
            WALK_ENTRIES.set(self.entries());
            shared::JOURNAL_ADDED.set(0);
        }
        self.journal.begin();
        self.routes.begin();
        self.files.begin();
    }

    /// Ends the journals: the walk keeps what it added for the target root it follows.
    fn keep(&mut self) {
        self.journal.end();
        self.routes.keep();
        self.files.keep();
    }

    /// Takes back every entry of the journals, newest first, and answers their count.
    /// A walk that keeps no journal takes nothing back.
    fn take_back(&mut self) -> usize {
        let mut taken = self.files.take_back() + self.routes.take_back();
        for added in self.journal.take() {
            taken += 1;
            match added {
                WalkAdded::Target(in_targets) => self.in_targets = in_targets,
                WalkAdded::Assigned(path) => {
                    self.assigned.remove(&path);
                    self.files.packages.remove(&path);
                }
                WalkAdded::Projected(path, namespace) => {
                    if let Some(projections) = self.projected.get_mut(&path) {
                        projections.remove(&namespace);
                        if projections.is_empty() {
                            self.projected.remove(&path);
                        }
                    }
                }
                WalkAdded::Declaring(child) => {
                    if let Some(parents) = self.declaring.get_mut(&child) {
                        parents.pop();
                        if parents.is_empty() {
                            self.declaring.remove(&child);
                        }
                    }
                }
                WalkAdded::Dependent(path, child) => {
                    if let Some(children) = self.binding_dependents.get_mut(&path) {
                        children.remove(&child);
                        if children.is_empty() {
                            self.binding_dependents.remove(&path);
                        }
                    }
                }
            }
        }
        taken
    }

    /// The entries the walk holds beside its queues.
    #[cfg(test)]
    fn entries(&self) -> usize {
        self.assigned.len()
            + self.projected.values().map(BTreeMap::len).sum::<usize>()
            + self.declaring.values().map(Vec::len).sum::<usize>()
            + self
                .binding_dependents
                .values()
                .map(std::collections::BTreeSet::len)
                .sum::<usize>()
            + self.routes.entries()
            + self.files.entries()
    }

    /// Records that the file at `path` declares each of `children`.
    fn depend(&mut self, path: &str, children: &[macros::Child]) {
        for (ModuleFile { path: child, .. }, ..) in children {
            let dependents = self.binding_dependents.entry(path.to_owned()).or_default();
            if !dependents.contains(child) {
                self.journal
                    .add(|| WalkAdded::Dependent(path.to_owned(), child.clone()));
                dependents.insert(child.clone());
            }
        }
    }

    /// Whether a walk reaches `path` at `namespace` beside the namespace it holds: a
    /// target walk, or a walk below a second module path, reaching a contested file or
    /// one another walk assigned to a different module path.
    fn projects(&self, path: &str, namespace: &[String]) -> bool {
        (self.in_targets || self.routes.projecting(path, namespace))
            && (self.contested.contains_key(path)
                || self
                    .assigned
                    .get(path)
                    .is_some_and(|assigned| assigned.as_slice() != namespace))
    }

    /// Records the projection of `path` at `namespace`, and answers whether the walk
    /// reaches it there for the first time. A target walk projects a contested file only
    /// at the module paths the targets reach it under; a library walk below a second
    /// module path projects it at its own.
    fn project(
        &mut self,
        path: &str,
        namespace: &[String],
        (directory, scope): (&str, &macros::Scope),
        library: bool,
        walk: usize,
    ) -> bool {
        if self.in_targets
            && self
                .contested
                .get(path)
                .is_some_and(|modules| !modules.contains(namespace))
        {
            return false;
        }
        let projections = self.projected.entry(path.to_owned()).or_default();
        if projections.contains_key(namespace) {
            return false;
        }
        let placed = (directory.to_owned(), scope.clone(), library, walk);
        projections.insert(namespace.to_vec(), placed);
        self.journal
            .add(|| WalkAdded::Projected(path.to_owned(), namespace.to_vec()));
        true
    }

    /// Follows the module declarations of a file its walk reached at a module path another
    /// walk placed it at. Cargo compiles each target as its own crate, so the walk judges
    /// its cycles below the file as well; the placement stays the other walk's.
    /// Answers `false` when the module tree of the walk is refused.
    fn retrace(
        &mut self,
        input: &ModulePlacementInput<'_>,
        (inventory, originals, configurations): (
            &BTreeMap<&str, &super::SelectedFile<'_>>,
            &Originals<'_>,
            &configuration::Configurations<'_>,
        ),
        (path, namespace, directory, scope, library, walk): PendingRoot,
        rows: &mut FileRows<'_>,
    ) -> bool {
        let Some(file) = original_file(inventory, originals, &path) else {
            return true;
        };
        let read = rows.module(
            (file, &namespace),
            (&directory, &scope, library, true),
            (inventory, originals, configurations),
            input.syntax(),
        );
        let language = file.syntax.language();
        let contested = self.in_targets;
        self.queue(
            (input.namespace(), language),
            (&path, &namespace),
            (library, walk, contested),
            &read,
        )
    }

    /// Queues the module files `read` names for the file at `path` and module `namespace`,
    /// with the files of `contested` module paths apart when asked. A `mod` item a library
    /// leaves out as circular declares nothing. Answers `false` when the module tree of
    /// the target the walk follows is refused.
    fn queue(
        &mut self,
        (owner, language): (&SymbolNamespace, &Language),
        (path, namespace): (&str, &[String]),
        (library, walk, contested): (bool, usize, bool),
        read: &file_rows::ModuleRows,
    ) -> bool {
        let circular = queue_module_children(
            owner,
            language,
            namespace,
            (
                library,
                (walk, self.in_targets, self.work.spent()),
                contested.then_some(&self.contested),
            ),
            (path, read),
            (
                &mut self.assigned,
                &mut self.routes,
                &mut self.journal,
                &mut self.doubts,
            ),
            (&mut self.pending, &mut self.retraced),
        );
        let Some(circular) = circular else {
            return false;
        };
        for child in circular {
            if let Some(parents) = self.declaring.get_mut(&child) {
                parents.retain(|(parent, _)| parent != path);
                if parents.is_empty() {
                    self.declaring.remove(&child);
                }
            }
        }
        true
    }

    /// Ends the walk of the target root whose module tree is refused: the root joins
    /// `refused`, and what its walk queued is left unread. The closing pass takes back
    /// the entries of its journals, so nothing the refused walk placed remains.
    fn refuse(&mut self) {
        let Some(target) = self.target.take() else {
            return;
        };
        #[cfg(test)]
        let added = shared::JOURNAL_ADDED.get();
        let taken = self.take_back();
        #[cfg(test)]
        if self.work.closing() {
            let mut seen = WALK_JOURNAL.get();
            seen.refused += 1;
            seen.added += added;
            seen.taken += taken;
            seen.before += WALK_ENTRIES.get();
            seen.after += self.entries();
            WALK_JOURNAL.set(seen);
        }
        if taken > 0 {
            rift_tracing::debug!(
                component = "analysis",
                operation = "analysis.rust_prepare_walk",
                path = %target,
                entries = taken,
                "Took back what the walk of a refused Rust target added"
            );
        }
        self.pending.clear();
        self.retraced.clear();
        self.refused.insert(target);
    }

    /// Walks the module tree of each queued root in queue order, then of each target
    /// root. A refused module tree of a target ends the walk of that target alone, and
    /// the walk goes on with the next one.
    #[rift_tracing::timed("analysis.rust_prepare_walk", component = "analysis")]
    fn run(
        &mut self,
        input: &ModulePlacementInput<'_>,
        (inventory, originals): (&BTreeMap<&str, &super::SelectedFile<'_>>, &Originals<'_>),
        (configurations, crate_preludes): (
            &configuration::Configurations<'_>,
            &BTreeMap<String, rift_syntax::RustPreludeMacros>,
        ),
        rows: &mut FileRows<'_>,
    ) {
        rows.times = WalkSteps::default();
        loop {
            let (next, retraced) = match self.pending.pop_front() {
                Some(next) => (Some(next), false),
                None => match self.retraced.pop_front() {
                    Some(next) => (Some(next), true),
                    None => (self.next_target(), false),
                },
            };
            let Some((path, namespace, directory, scope, library, walk)) = next else {
                break;
            };
            self.work.step();
            if self.target.is_some() && self.work.spent() {
                rift_tracing::warn!(
                    component = "analysis",
                    operation = "analysis.rust_prepare_walk",
                    path = %path,
                    "Refused a Rust module tree whose walk spent the work of the module walks"
                );
                self.refuse();
                continue;
            }
            let scoped = configurations.for_walk(walk);
            let configurations = &scoped;
            self.routes.enter(walk, &path, &namespace);
            if retraced {
                if !self.retrace(
                    input,
                    (inventory, originals, configurations),
                    (path, namespace, directory, scope, library, walk),
                    rows,
                ) {
                    self.refuse();
                }
                continue;
            }
            let original = WalkSteps::time(&mut rows.times.original_file, || {
                original_file(inventory, originals, &path)
            });
            // Only a library walk decides whether its package may hide library items.
            let Some(file) = original else {
                if !self.in_targets {
                    self.walks.open(&path);
                }
                continue;
            };
            if self.projects(&path, &namespace) {
                // The queue stops module cycles and bounds the module paths of each file;
                // the syntax depth bounds how deep one projection reaches.
                let depth_max = file
                    .syntax
                    .syntax_limits()
                    .map_or(0, rift_syntax::SyntaxLimits::syntax_depth_max);
                if namespace.len() > depth_max
                    || !self.project(&path, &namespace, (&directory, &scope), library, walk)
                {
                    continue;
                }
                let read = rows.module(
                    (file, &namespace),
                    (&directory, &scope, library, true),
                    (inventory, originals, configurations),
                    input.syntax(),
                );
                self.depend(&path, &read.children);
                if !self.queue(
                    (input.namespace(), file.syntax.language()),
                    (&path, &namespace),
                    (library, walk, true),
                    &read,
                ) {
                    self.refuse();
                }
                continue;
            }
            rows.times.files += 1;
            let read = rows.module(
                (file, &namespace),
                (&directory, &scope, library, true),
                (inventory, originals, configurations),
                input.syntax(),
            );
            if !self.in_targets {
                WalkSteps::time(&mut rows.times.traversal, || {
                    let closed = read.closed(file, input.syntax());
                    self.walks.record(&path, closed, &read.children);
                });
            }
            self.files.request(&namespace, &read.exports);
            record_module_declarations(&mut self.declaring, &mut self.journal, &path, &read);
            let declarations = rows.declarations(
                input,
                file,
                (
                    &namespace,
                    &read,
                    crate_prelude(crate_preludes, &namespace).union(read.prelude),
                ),
                configurations,
            );
            if let Some(package) = configurations.package() {
                self.files.packages.insert(path.clone(), package.to_owned());
            }
            self.files.retain(&path, &declarations);
            self.depend(&path, &read.children);
            let queued = WalkSteps::time(&mut rows.times.queue, || {
                self.queue(
                    (input.namespace(), file.syntax.language()),
                    (&path, &namespace),
                    (library, walk, self.in_targets),
                    &read,
                )
            });
            if !queued {
                self.refuse();
            }
        }
        self.keep();
        rows.times.report();
    }
}

/// Time the module walk spent in each step it runs per file, summed over its files. The
/// rows a file holds from the publication before take none.
#[derive(Default)]
struct WalkSteps {
    files: usize,
    module_children: Duration,
    thread_locals: Duration,
    macro_children: Duration,
    declarations: Duration,
    original_file: Duration,
    traversal: Duration,
    queue: Duration,
}

impl WalkSteps {
    fn time<R>(total: &mut Duration, step: impl FnOnce() -> R) -> R {
        let started = Instant::now();
        let result = step();
        *total = total.saturating_add(started.elapsed());
        result
    }

    fn report(&self) {
        let micros = |step: Duration| u64::try_from(step.as_micros()).unwrap_or(u64::MAX);
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.rust_prepare_walk",
            files = self.files,
            module_children_us = micros(self.module_children),
            thread_locals_us = micros(self.thread_locals),
            macro_children_us = micros(self.macro_children),
            declarations_us = micros(self.declarations),
            original_file_us = micros(self.original_file),
            traversal_us = micros(self.traversal),
            queue_us = micros(self.queue),
            "Walked the Rust module trees"
        );
    }
}

/// The crate of each file one library namespace reaches: the first component of its
/// module path. A file several crates share has no single crate and stays out, unless it
/// keeps the placement a walk assigned it.
fn file_crates(
    assigned: &BTreeMap<String, Vec<String>>,
    shared: &BTreeMap<String, Vec<SharedRustModule>>,
    kept: &std::collections::BTreeSet<String>,
) -> BTreeMap<String, String> {
    assigned
        .iter()
        .filter(|(path, _)| kept.contains(*path) || !shared.contains_key(path.as_str()))
        .filter_map(|(path, namespace)| Some((path.clone(), namespace.first()?.clone())))
        .collect()
}

/// Validates the path inventory before any namespace traversal can retain declarations.
fn selected_inventory<'a, 'source>(
    selected: &'a [super::SelectedFile<'source>],
) -> Option<BTreeMap<&'a str, &'a super::SelectedFile<'source>>> {
    let inventory = selected
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect::<BTreeMap<_, _>>();
    (inventory.len() == selected.len()).then_some(inventory)
}

/// Selects only a file whose syntax still describes the captured original bytes.
fn original_file<'a, 'source>(
    inventory: &BTreeMap<&str, &'a super::SelectedFile<'source>>,
    originals: &Originals<'_>,
    path: &str,
) -> Option<&'a super::SelectedFile<'source>> {
    inventory
        .get(path)
        .copied()
        .filter(|file| original_source_is_valid(file, originals))
}

/// One entry the walk of a target root added to the file products.
enum FileAdded {
    /// The requests and public glob imports held before the target root.
    Held {
        requested: usize,
        globs: usize,
    },
    /// The declarations of a file, with those its path held before.
    Anchors(
        String,
        Option<std::sync::Arc<BTreeMap<String, SymbolAddress>>>,
    ),
    /// Macro items a file gained, by their count.
    MacroItems(String, usize),
    /// An expansion, with the one its address held before.
    Expansion(SymbolAddress, Option<super::RustMacroExpansion>),
    /// The replaced scopes of a file, with those its path held before.
    Replaced(String, Option<rift_syntax::RustReplacedScopes>),
    Shadow(reexports::Shadow),
}

/// What the module walk collects from each file it reaches.
struct FileProducts {
    packages: BTreeMap<String, String>,
    anchors: super::Anchors,
    macro_items: BTreeMap<String, Vec<rift_syntax::SyntaxSymbol>>,
    expansions: BTreeMap<SymbolAddress, super::RustMacroExpansion>,
    /// Scopes of each file where its crate replaces a prelude attribute macro.
    replaced: BTreeMap<String, rift_syntax::RustReplacedScopes>,
    requested: Vec<(Vec<String>, macros::Export)>,
    globs: reexports::Globs,
    journal: shared::Journal<FileAdded>,
}

impl FileProducts {
    /// The products of a walk that reached no file.
    fn new() -> Self {
        Self {
            packages: BTreeMap::new(),
            anchors: super::Anchors::new(),
            macro_items: BTreeMap::new(),
            expansions: BTreeMap::new(),
            replaced: BTreeMap::new(),
            requested: Vec::new(),
            globs: reexports::Globs::default(),
            journal: shared::Journal::new(),
        }
    }

    /// Starts the journal of the next target root.
    fn begin(&mut self) {
        self.journal.begin();
        let (requested, globs) = (self.requested.len(), self.globs.members());
        self.journal.add(|| FileAdded::Held { requested, globs });
    }

    /// Ends the journal: the walk keeps the products it added.
    fn keep(&mut self) {
        self.journal.end();
    }

    /// Takes back every entry of the journal, newest first, and answers their count.
    fn take_back(&mut self) -> usize {
        let mut taken = 0_usize;
        for added in self.journal.take() {
            taken += 1;
            match added {
                FileAdded::Held { requested, globs } => {
                    self.requested.truncate(requested);
                    self.globs.truncate(globs);
                }
                FileAdded::Anchors(path, Some(previous)) => {
                    self.anchors.insert(path, previous);
                }
                FileAdded::Anchors(path, None) => {
                    self.anchors.remove(&path);
                }
                FileAdded::MacroItems(path, count) => {
                    if let Some(items) = self.macro_items.get_mut(&path) {
                        items.truncate(items.len().saturating_sub(count));
                        if items.is_empty() {
                            self.macro_items.remove(&path);
                        }
                    }
                }
                FileAdded::Expansion(identity, Some(previous)) => {
                    self.expansions.insert(identity, previous);
                }
                FileAdded::Expansion(identity, None) => {
                    self.expansions.remove(&identity);
                }
                FileAdded::Replaced(path, Some(previous)) => {
                    self.replaced.insert(path, previous);
                }
                FileAdded::Replaced(path, None) => {
                    self.replaced.remove(&path);
                }
                FileAdded::Shadow(shadow) => self.globs.forget(&shadow),
            }
        }
        taken
    }

    /// The entries the products hold.
    #[cfg(test)]
    fn entries(&self) -> usize {
        self.anchors.len()
            + self.macro_items.values().map(Vec::len).sum::<usize>()
            + self.expansions.len()
            + self.replaced.len()
            + self.requested.len()
            + self.globs.entries()
    }

    /// Queues the macro exports a file of `namespace` asks its crate to re-export.
    fn request(&mut self, namespace: &[String], exports: &[macros::Export]) {
        self.requested
            .extend(reexports::qualify(namespace, exports));
    }

    /// Retains what the file at `path` declares and imports at its module path.
    fn retain(&mut self, path: &str, declarations: &file_rows::Declarations) {
        self.generate(path, declarations);
        if !declarations.replaced.is_empty() {
            let previous = self
                .replaced
                .insert(path.to_owned(), declarations.replaced.clone());
            self.journal
                .add(|| FileAdded::Replaced(path.to_owned(), previous));
        }
        let imports = &declarations.imports;
        self.requested.extend(imports.requested.iter().cloned());
        let journal = &mut self.journal;
        self.globs.join(imports, |shadow| {
            journal.add(|| FileAdded::Shadow(shadow.clone()));
        });
        let declared = std::sync::Arc::clone(&declarations.declared);
        let previous = self.anchors.insert(path.to_owned(), declared);
        self.journal
            .add(|| FileAdded::Anchors(path.to_owned(), previous));
    }

    /// Retains the declarations macros generate in the file at `path`, each once, and
    /// their expansions.
    fn generate(&mut self, path: &str, declarations: &file_rows::Declarations) {
        for (identity, expansion) in &declarations.expansions {
            let previous = self.expansions.insert(identity.clone(), expansion.clone());
            self.journal
                .add(|| FileAdded::Expansion(identity.clone(), previous));
        }
        if declarations.generated.is_empty() {
            return;
        }
        let items = self.macro_items.entry(path.to_owned()).or_default();
        let held = items.len();
        let mut names = items
            .iter()
            .map(|item| item.qualified_name.clone())
            .collect::<std::collections::BTreeSet<_>>();
        for symbol in &declarations.generated {
            if names.insert(symbol.qualified_name.clone()) {
                items.push(symbol.clone());
            }
        }
        let gained = items.len() - held;
        if gained > 0 {
            self.journal
                .add(|| FileAdded::MacroItems(path.to_owned(), gained));
        }
    }
}

/// The addresses of one file's ordinary declarations and of those it generates through
/// `thread_local!` and verified `macro_rules!` items at module `namespace`, the scopes
/// where its crate replaces a prelude attribute macro, the generated declarations, and
/// the expansion each one comes from.
fn file_declarations(
    (input, file, namespace, (admitted, prelude)): (
        &ModulePlacementInput<'_>,
        &super::SelectedFile<'_>,
        &[String],
        (
            &std::collections::BTreeSet<rift_syntax::ByteRange>,
            rift_syntax::RustPreludeMacros,
        ),
    ),
    statics: Vec<rift_syntax::SyntaxSymbol>,
    configuration: &configuration::Configuration<'_>,
) -> (
    BTreeMap<String, SymbolAddress>,
    rift_syntax::RustReplacedScopes,
    Vec<rift_syntax::SyntaxSymbol>,
    BTreeMap<SymbolAddress, super::RustMacroExpansion>,
) {
    let replaced = shadowed_scopes(file.syntax, prelude);
    let declared = file_anchors(
        input,
        file.syntax,
        namespace,
        (admitted, replaced.all()),
        configuration.global_paths_are_crate_rooted(),
    );
    let mut declared = super::retain_valid_declarations(input, file, declared);
    let mut generated = thread_locals::retain(input, namespace, file, statics, &mut declared);
    let types = macro_types::collect(file, configuration, input.syntax());
    let mut expansions = BTreeMap::new();
    generated.extend(macro_types::retain(
        input,
        namespace,
        file,
        types,
        (&mut declared, &mut expansions),
    ));
    (declared, replaced, generated, expansions)
}

fn record_module_declarations(
    declaring: &mut BTreeMap<String, Vec<(String, Declaring)>>,
    journal: &mut shared::Journal<WalkAdded>,
    path: &str,
    read: &file_rows::ModuleRows,
) {
    let ordinary = read
        .ordinary
        .iter()
        .zip(&read.admission)
        .map(|((child, _, item), admitted)| (&child.path, Declaring::Item(*item, *admitted)));
    let conditioned = read
        .conditioned
        .iter()
        .map(|(child, admitted)| (child, Declaring::Known(*admitted)));
    for (child, item) in ordinary.chain(conditioned) {
        journal.add(|| WalkAdded::Declaring(child.clone()));
        declaring
            .entry(child.clone())
            .or_default()
            .push((path.to_owned(), item));
    }
}

/// Drops an inactive alias when two ordinary routes compete for the same source file.
fn retain_selected_module_routes(
    file: &super::SelectedFile<'_>,
    configuration: &configuration::Configuration<'_>,
    children: &mut Vec<ChildModulePath>,
) {
    let mut routes = BTreeMap::<_, Vec<_>>::new();
    for (child, scope, item) in children.iter() {
        routes
            .entry(child.path.as_str())
            .or_default()
            .push((scope, *item));
    }
    let mut inactive = std::collections::BTreeSet::new();
    for candidates in routes.values() {
        let [(left_scope, left), (right_scope, right)] = candidates.as_slice() else {
            continue;
        };
        if left_scope == right_scope {
            continue;
        }
        let left_active = configuration.admitted(file.syntax, file.source, *left);
        let right_active = configuration.admitted(file.syntax, file.source, *right);
        match (left_active, right_active) {
            (Some(true), Some(false)) => inactive.insert(*right),
            (Some(false), Some(true)) => inactive.insert(*left),
            _ => continue,
        };
    }
    children.retain(|(_, _, item)| !inactive.contains(item));
}

#[rift_tracing::timed("analysis.rust_prepare_implementations", component = "analysis")]
fn place_implementations(
    input: &ModulePlacementInput<'_>,
    selected: &[super::SelectedFile<'_>],
    assigned: &BTreeMap<String, Vec<String>>,
    configurations: &configuration::Configurations<'_>,
    admitted: &BTreeMap<String, Admission>,
    (shared, kept): (
        &BTreeMap<String, Vec<SharedRustModule>>,
        &std::collections::BTreeSet<String>,
    ),
    (anchors, rows): (&mut super::Anchors, &mut FileRows<'_>),
) -> BTreeMap<String, SymbolAddress> {
    let modules = Modules {
        configurations,
        admitted,
    };
    for path in shared.keys().filter(|path| !kept.contains(*path)) {
        anchors.remove(path);
    }
    implementations::place(selected, assigned, &modules, configurations, anchors, rows);
    assigned
        .iter()
        .filter(|(path, _)| anchors.contains_key(*path))
        .filter_map(|(path, module)| Some((path.clone(), module_identity(input, module)?)))
        .collect()
}

/// Queues the child modules `read` finds in the file at `path`, those with valid namespaces.
/// Answers the files a library walk leaves out as circular modules, and `None` when the
/// module tree of a target is refused.
///
/// A library walk projects a file at a second module path too. Within one crate an
/// uncertain second path leaves the first one alone.
///
/// A target walk queues a contested file at every module path without assigning it, and
/// leaves a file another walk assigned to its first namespace. A file another walk placed
/// at the same module path joins `retraced`, so each walk follows its own module tree.
fn queue_module_children(
    owner: &SymbolNamespace,
    language: &Language,
    parent: &[String],
    (library, (walk, in_targets, spent), contested): (
        bool,
        (usize, bool, bool),
        Option<&Contested>,
    ),
    (path, read): (&str, &file_rows::ModuleRows),
    assignments: (
        &mut BTreeMap<String, Vec<String>>,
        &mut shared::Routes,
        &mut shared::Journal<WalkAdded>,
        &mut Doubts,
    ),
    (pending, retraced): (&mut Pending, &mut Pending),
) -> Option<Vec<String>> {
    let (assigned, routes, journal, doubts) = assignments;
    let mut circular = Vec::new();
    let established = read.established();
    let doubtful = doubts.assigned.contains(path);
    for (child, local, child_scope) in read.children.iter().cloned() {
        let certain = in_targets || (!doubtful && established.contains(&child.path, &local));
        let child_directory = child.directory().to_owned();
        let child = child.path;
        let mut child_namespace = parent.to_vec();
        child_namespace.extend(local);
        if crate::PackageAnalyzer::symbol_address(
            &(owner.clone()),
            language,
            &SymbolPath::from_module(child_namespace.clone()),
        )
        .is_err()
        {
            continue;
        }
        // The walk judges its own cycles and the spent work before any walk's placement of the
        // file at this module path ends the step: another target may already hold it there.
        let placed = assigned.get(&child) == Some(&child_namespace)
            || routes.reached(&child, &child_namespace);
        let held = routes.holds(walk, &child, &child_namespace);
        // A module path below one the walk of this crate root already holds the file at
        // is a module cycle; rustc refuses it as circular modules, and reads the other
        // items of the crate. Another target may hold the file above this path: its
        // module tree is a separate crate.
        if routes.cycles(walk, &child, &child_namespace) {
            report_circular_module(&child, in_targets);
            if in_targets {
                return None;
            }
            circular.push(child);
            continue;
        }
        let assigned_apart = assigned
            .get(&child)
            .filter(|previous| previous.as_slice() != child_namespace);
        // An uncertain route competes with an earlier one only within its crate.
        if !certain && assigned_apart.is_some_and(|previous| routes.holds(walk, &child, previous)) {
            continue;
        }
        match reach_child(routes, (walk, in_targets, spent), &child, &child_namespace) {
            Some(true) => {}
            Some(false) => continue,
            None => return None,
        }
        if placed {
            // Another walk placed the file here; this walk still follows the module
            // declarations below it once, for its own cycles.
            if !held {
                retraced.push_back((
                    child,
                    child_namespace,
                    child_directory,
                    child_scope,
                    library,
                    walk,
                ));
            }
            continue;
        }
        if contested.is_some_and(|contested| contested.contains_key(&child))
            && !assigned.contains_key(&child)
        {
            pending.push_back((
                child,
                child_namespace,
                child_directory,
                child_scope,
                library,
                walk,
            ));
            continue;
        }
        if assigned_apart.is_some() {
            if !in_targets && certain && doubts.assigned.contains(&child) {
                doubts.mixed.insert(child.clone());
            }
            // The walk projects the file at this module path too, and its children below.
            routes.project(&child, &child_namespace);
            pending.push_back((
                child,
                child_namespace,
                child_directory,
                child_scope,
                library,
                walk,
            ));
            continue;
        }
        if !certain {
            doubts.assigned.insert(child.clone());
        }
        journal.add(|| WalkAdded::Assigned(child.clone()));
        assigned.insert(child.clone(), child_namespace.clone());
        pending.push_back((
            child,
            child_namespace,
            child_directory,
            child_scope,
            library,
            walk,
        ));
    }
    Some(circular)
}

/// Reports that the module `child` is circular: a target walk refuses its module tree, and
/// a library walk leaves the module out.
fn report_circular_module(child: &str, in_targets: bool) {
    if in_targets {
        rift_tracing::warn!(
            component = "analysis",
            operation = "analysis.rust_prepare_walk",
            path = %child,
            "Refused a Rust module tree whose modules are circular"
        );
        return;
    }
    rift_tracing::warn!(
        component = "analysis",
        operation = "analysis.rust_prepare_walk",
        path = %child,
        "Left out a circular module of a Rust library"
    );
}

/// Records that `walk` reaches `child` at module `namespace`, and answers whether the
/// walk holds it there. rustc refuses no crate for the module paths it repeats, so the
/// work of the inventory bounds the walks alone: once it is `spent` a library keeps
/// every module path its walk already holds and leaves `child` out at a repeated one,
/// and a target answers `None`, which refuses its module tree.
fn reach_child(
    routes: &mut shared::Routes,
    (walk, in_targets, spent): (usize, bool, bool),
    child: &str,
    namespace: &[String],
) -> Option<bool> {
    match routes.reach(walk, child, namespace, spent) {
        shared::Reached::Held => Some(true),
        _ if in_targets => {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.rust_prepare_walk",
                path = %child,
                "Refused a Rust module tree whose walk spent the work of the module walks"
            );
            None
        }
        shared::Reached::Past => {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.rust_prepare_walk",
                path = %child,
                "Left out the module paths a Rust library repeats past the work of the module walks"
            );
            Some(false)
        }
        shared::Reached::PastAgain => Some(false),
    }
}

fn module_identity(input: &ModulePlacementInput<'_>, module: &[String]) -> Option<SymbolAddress> {
    crate::PackageAnalyzer::symbol_address(
        &(input.namespace().clone()),
        &ShippedLanguage::Rust.language(),
        &SymbolPath::from_module(module.to_vec()),
    )
    .ok()
}

/// Retains the accepted Cargo root namespace for package imports.
fn retain_root_anchor(
    input: &ModulePlacementInput<'_>,
    path: &str,
    inventory: &BTreeMap<&str, &super::SelectedFile<'_>>,
    namespace: &[String],
    prepared: &mut super::PreparedModule,
) {
    if let Some(file) = inventory.get(path)
        && file.syntax.left_out_declaration_count() == 0
        && prepared.anchors.contains_key(path)
        && let Ok(identity) = crate::PackageAnalyzer::symbol_address(
            &(input.namespace().clone()),
            file.syntax.language(),
            &SymbolPath::from_module(namespace.to_vec()),
        )
    {
        prepared
            .rust_package_roots
            .insert(path.to_owned(), identity);
    }
}

/// Whether the configuration admits each module file: its declaring `mod` items and every
/// ancestor's. A file several alternative items declare is admitted when one of them is;
/// a file reached only through inactive items is not; anything else unknown stays unknown,
/// and so does a `mixed` file.
/// Files no ordinary `mod` item or conditional item chain declares (crate roots, other
/// macro-produced modules) keep the admission of their own items.
#[rift_tracing::timed("analysis.rust_prepare_admission", component = "analysis")]
fn module_admission(
    declaring: &BTreeMap<String, Vec<(String, Declaring)>>,
    mixed: &std::collections::BTreeSet<String>,
    depth_max: usize,
) -> BTreeMap<String, Admission> {
    let mut admitted = BTreeMap::<String, Admission>::new();
    // Each pass settles at least one more module depth; module files bound the passes.
    for _ in 0..=depth_max {
        let mut changed = false;
        for (child, items) in declaring {
            let mut status = Admission::both(Some(false));
            for (parent, item) in items {
                let parent_status = if declaring.contains_key(parent) {
                    let Some(parent_status) = admitted.get(parent) else {
                        status = status.either(Admission::default());
                        continue;
                    };
                    *parent_status
                } else {
                    Admission::both(Some(true))
                };
                let (Declaring::Item(_, item_status) | Declaring::Known(item_status)) = *item;
                status = status.either(item_status.inside(parent_status));
            }
            if mixed.contains(child) {
                status = status.inside(Admission::default());
            }
            if admitted.get(child) != Some(&status) {
                admitted.insert(child.clone(), status);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    admitted
}

/// What declares a module file in its parent, with whether the configuration admits it: an
/// ordinary `mod` item, or a conditional item chain branch.
enum Declaring {
    Item(rift_syntax::ByteRange, Admission),
    Known(Admission),
}

/// Whether this file leaves no module source hidden from the library walk.
fn module_traversal_is_closed(
    file: &super::SelectedFile<'_>,
    children: &[ChildModulePath],
    admitted: &std::collections::BTreeSet<rift_syntax::ByteRange>,
    limits: SyntaxLimits,
) -> bool {
    if file.syntax.has_errors() || file.syntax.left_out_declaration_count() != 0 {
        return false;
    }
    let modules_resolved = file.syntax.symbols().iter().all(|symbol| {
        !RustSymbolKind::Module.matches(symbol.kind)
            || if symbol.body_range.is_some() {
                module_has_default_path(symbol)
            } else {
                children
                    .iter()
                    .any(|(_, _, item)| *item == symbol.item_range)
            }
    });
    if !modules_resolved {
        return false;
    }
    if !file.source.contains('!') {
        return true;
    }
    // Retained invocations cover crate-level items only. Check nested invocations too:
    // include! and unexpanded macros can introduce modules in any library scope.
    file.syntax
        .rust_macro_invocation_ranges(file.source, limits.syntax_elements_max())
        .is_some_and(|invocations| invocations.iter().all(|range| admitted.contains(range)))
}

/// The Cargo packages of a workspace and whether each one's library walk is closed.
///
/// Cargo closes each package's targets over its own module tree, so a file no target of a
/// package reaches can hold a library item of that package only while that package's own
/// walk leaves module source unresolved. A file under no package can be reached from any
/// library, so it follows every walk.
#[derive(Clone, Debug)]
struct PackageWalks {
    /// Directories of the manifests that declare a package.
    packages: std::collections::BTreeSet<String>,
    /// The library crate each package directory's manifest declares.
    crates: BTreeMap<String, String>,
    /// Package directories whose library walk leaves module source unresolved.
    open: std::collections::BTreeSet<String>,
    /// Whether a walk left module source unresolved in a file under no package.
    unpackaged_open: bool,
    /// Files no library reaches, not exempt, by the library of their package.
    charged: BTreeMap<String, String>,
}

impl PackageWalks {
    /// The packages of the captured manifests, with every package whose declared library
    /// no walk of `roots` covers already open: a duplicate library name, a shared root, or a
    /// root the inventory does not hold leaves its library items unestablished.
    fn of(input: &ModulePlacementInput<'_>, roots: &BTreeMap<String, Vec<String>>) -> Self {
        let (packages, crates) = package_directories(input);
        let mut walks = Self {
            packages,
            crates,
            open: std::collections::BTreeSet::new(),
            unpackaged_open: false,
            charged: BTreeMap::new(),
        };
        let walked = roots
            .keys()
            .filter_map(|root| walks.package(root))
            .map(str::to_owned)
            .collect::<std::collections::BTreeSet<_>>();
        walks.open = walks
            .crates
            .keys()
            .filter(|package| !walked.contains(*package))
            .cloned()
            .collect();
        walks
    }

    /// The directory of the innermost package manifest above `path`.
    fn package(&self, path: &str) -> Option<&str> {
        let mut directory = path;
        while let Some((parent, _)) = directory.rsplit_once('/') {
            directory = parent;
            if let Some(package) = self.packages.get(directory) {
                return Some(package);
            }
        }
        self.packages.get("").map(String::as_str)
    }

    /// Records that the walk through `path` leaves module source unresolved.
    fn open(&mut self, path: &str) {
        match self.package(path).map(str::to_owned) {
            Some(package) => {
                self.open.insert(package);
            }
            None => self.unpackaged_open = true,
        }
    }

    /// Records the walk through `path`: it is open when the file is not `closed`, so it
    /// leaves module source unresolved, or declares one of `children` outside its own
    /// package, as a `#[path]` attribute can place it.
    fn record(&mut self, path: &str, closed: bool, children: &[macros::Child]) {
        let package = self.package(path);
        if !closed
            || children
                .iter()
                .any(|(child, ..)| self.package(&child.path) != package)
        {
            self.open(path);
        }
    }

    /// Whether every walk that could reach `path` is closed.
    fn closed_for(&self, path: &str) -> bool {
        match self.package(path) {
            Some(package) => !self.open.contains(package),
            None => self.open.is_empty() && !self.unpackaged_open,
        }
    }

    /// Records each covered file as a dependent of its package manifest.
    fn manifest_dependents<'a>(
        &self,
        covered: impl Iterator<Item = &'a String>,
        dependents: &mut BTreeMap<String, std::collections::BTreeSet<String>>,
    ) {
        for path in covered {
            if let Some(package) = self.package(path) {
                let manifest = if package.is_empty() {
                    "Cargo.toml".to_owned()
                } else {
                    format!("{package}/Cargo.toml")
                };
                dependents.entry(manifest).or_default().insert(path.clone());
            }
        }
    }

    /// The files exempt from identity coverage, as [`target_paths`] selects them. Each
    /// other Rust file no library reaches is charged to the library of the package that
    /// contains it.
    fn outside_modules(
        &mut self,
        input: &ModulePlacementInput<'_>,
        (inventory, originals): (&BTreeMap<&str, &super::SelectedFile<'_>>, &Originals<'_>),
        assigned: &BTreeMap<String, Vec<String>>,
        rows: &mut FileRows<'_>,
    ) -> std::collections::BTreeSet<String> {
        let exempt = target_paths(input, (inventory, originals), assigned, self, rows);
        self.charged = inventory
            .iter()
            .filter(|(path, file)| {
                *file.syntax.language() == ShippedLanguage::Rust.language()
                    && !assigned.contains_key(**path)
                    && !exempt.contains(**path)
            })
            .filter_map(|(path, _)| {
                let name = self.crates.get(self.package(path)?)?;
                Some(((*path).to_owned(), name.clone()))
            })
            .collect();
        exempt
    }

    /// The crate of each file one library reaches, with the unreached files charged to
    /// their package's library.
    fn charged(&mut self, mut crates: BTreeMap<String, String>) -> BTreeMap<String, String> {
        crates.append(&mut self.charged);
        crates
    }
}

/// Directories of the captured manifests that declare a package, and the library crate
/// of each one with a library target: a `[lib]` table, or a captured inferred root.
fn package_directories(
    input: &ModulePlacementInput<'_>,
) -> (std::collections::BTreeSet<String>, BTreeMap<String, String>) {
    let mut packages = std::collections::BTreeSet::new();
    let mut crates = BTreeMap::new();
    let captured = std::cell::OnceCell::new();
    for manifest in input.cargo_manifests().iter() {
        let parent = manifest.directory();
        let Some(metadata) = manifest
            .metadata()
            .filter(|metadata| metadata.package.is_some())
        else {
            continue;
        };
        packages.insert(parent.to_owned());
        let Some((_, name, Some(root))) = library_target(parent, metadata) else {
            continue;
        };
        // A `[lib]` table declares a library whether or not its root was captured. Cargo
        // infers one only from a root that exists: a captured root, or a root the observed
        // build paths report as a file. Without observations the capture is the whole
        // release, so an uncaptured root is absent; an unobserved root may exist.
        let exists = metadata.lib.is_some()
            || captured
                .get_or_init(|| original_sources(input))
                .contains_key(root.as_str())
            || input.build_paths().is_some_and(|observed| {
                !matches!(
                    observed.get(&ObservationPath(root.clone())),
                    Some(None | Some(crate::ArchiveMemberKind::Directory))
                )
            });
        if exists {
            crates.insert(parent.to_owned(), name);
        }
    }
    (packages, crates)
}

/// Original paths of the Cargo targets other than a library, and of the modules they
/// declare, that no namespace reaches.
///
/// A target walk assigns the files its module tree reaches, so what remains here are the
/// build scripts, targets without a valid crate name, and modules several targets reach.
/// A file no target reaches is exempt only when every walk that could reach it is closed:
/// its package's own, or every walk for a file under no package. Otherwise its
/// declarations may belong to a library module hidden by unresolved source.
fn target_paths(
    input: &ModulePlacementInput<'_>,
    (inventory, originals): (&BTreeMap<&str, &super::SelectedFile<'_>>, &Originals<'_>),
    assigned: &BTreeMap<String, Vec<String>>,
    walks: &PackageWalks,
    rows: &mut FileRows<'_>,
) -> std::collections::BTreeSet<String> {
    let unreached = inventory
        .iter()
        .filter(|(path, file)| {
            !assigned.contains_key(**path)
                && walks.closed_for(path)
                && original_source_is_valid(file, originals)
        })
        .map(|(path, _)| (*path).to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    if walks.open.is_empty() && !walks.unpackaged_open {
        return unreached;
    }
    let configurations = configuration::Configurations::new(input);
    let mut reached = reached_files(
        input,
        (inventory, originals, &configurations),
        cargo_targets(input, inventory)
            .into_iter()
            .map(|(path, target)| (path, target.package)),
        rows,
    );
    reached.retain(|path| !assigned.contains_key(path));
    reached.extend(unreached);
    reached
}

/// The folder the `mod` items of the crate root `root` are read in.
fn root_directory(root: &str) -> String {
    folder(root).to_owned()
}

/// The files the module trees of `roots` reach through `mod` items. Each file is read
/// once per folder its `mod` items are read in, and a file whose source is not valid ends
/// its branch.
fn reached_files(
    input: &ModulePlacementInput<'_>,
    (inventory, originals, configurations): (
        &BTreeMap<&str, &super::SelectedFile<'_>>,
        &Originals<'_>,
        &configuration::Configurations<'_>,
    ),
    roots: impl IntoIterator<Item = (String, String)>,
    rows: &mut FileRows<'_>,
) -> std::collections::BTreeSet<String> {
    let mut read = std::collections::BTreeSet::new();
    let mut pending = roots
        .into_iter()
        .map(|(root, package)| {
            let directory = root_directory(&root);
            (root, directory, package)
        })
        .collect::<VecDeque<_>>();
    while let Some((path, directory, package)) = pending.pop_front() {
        let Some(file) = inventory.get(path.as_str()) else {
            continue;
        };
        if !read.insert((path.clone(), directory.clone(), package.clone()))
            || !original_source_is_valid(file, originals)
        {
            continue;
        }
        for (child, ..) in rows.module_files(
            (file, &directory),
            inventory,
            input.syntax(),
            &configurations.in_package(&package),
        ) {
            let child_directory = child.directory().to_owned();
            pending.push_back((child.path, child_directory, package.clone()));
        }
    }
    read.into_iter().map(|(path, ..)| path).collect()
}

/// The files the module tree of the target root `root` reaches through `mod` items, read
/// in its own folder at its own module path, and every module path that reaches each
/// file. Answers `None` when the tree is refused: its read spends the work of the
/// inventory, or it reaches a file below a module path it already holds the file at,
/// which rustc refuses as circular modules. A file whose source is not valid ends its
/// branch.
fn reached_modules(
    input: &ModulePlacementInput<'_>,
    (inventory, originals, configurations): (
        &BTreeMap<&str, &super::SelectedFile<'_>>,
        &Originals<'_>,
        &configuration::Configurations<'_>,
    ),
    (root, module): (&str, &[String]),
    work: &mut shared::Work,
    rows: &mut FileRows<'_>,
) -> Option<Contested> {
    let mut reach = shared::Reach::new();
    let mut pending = VecDeque::from([(root.to_owned(), root_directory(root), module.to_vec())]);
    while let Some((path, directory, module)) = pending.pop_front() {
        let Some(file) = inventory.get(path.as_str()) else {
            continue;
        };
        work.step();
        if work.spent() {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.rust_prepare_walk",
                path = %path,
                "Refused a Rust module tree whose walk spent the work of the module walks"
            );
            return None;
        }
        if reach.holds(&path, &module) {
            continue;
        }
        if reach.cycles(&path, &module) {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.rust_prepare_walk",
                path = %path,
                "Refused a Rust module tree whose modules are circular"
            );
            return None;
        }
        reach.hold(&path, &module);
        if !original_source_is_valid(file, originals) {
            continue;
        }
        for (child, local, _) in rows.module_files(
            (file, &directory),
            inventory,
            input.syntax(),
            configurations,
        ) {
            let child_directory = child.directory().to_owned();
            let child_module = module.iter().chain(&local).cloned().collect();
            pending.push_back((child.path, child_directory, child_module));
        }
    }
    Some(reach.into_held())
}

/// Files the module trees of two or more target roots reach under different module paths,
/// such as a module two integration tests declare. Cargo compiles such a file once per
/// target, so no single crate namespace holds it. Targets that reach a file under one
/// module path, such as two targets of one crate name, share its namespace. A target
/// whose module tree is refused leaves `targets`: rustc refuses that crate alone. Once
/// the work of the inventory is spent no further root is read: the closing pass leaves
/// those targets out, an earlier pass leaves them to the closing one.
fn contested_modules(
    input: &ModulePlacementInput<'_>,
    (inventory, originals, configurations): (
        &BTreeMap<&str, &super::SelectedFile<'_>>,
        &Originals<'_>,
        &configuration::Configurations<'_>,
    ),
    targets: &mut Pending,
    work: &mut shared::Work,
    rows: &mut FileRows<'_>,
) -> Contested {
    let mut modules = Contested::new();
    targets.retain(|(root, namespace, _, _, _, walk)| {
        if work.spent() {
            return !work.closing();
        }
        let reached = reached_modules(
            input,
            (inventory, originals, &configurations.for_walk(*walk)),
            (root, namespace),
            work,
            rows,
        );
        for (path, reached) in reached.iter().flatten() {
            modules
                .entry(path.clone())
                .or_default()
                .extend(reached.iter().cloned());
        }
        reached.is_some()
    });
    modules.retain(|_, modules| modules.len() > 1);
    modules
}

/// The files a namespace covers: those assigned one, and those projected at several.
fn covered<'a>(
    assigned: &'a BTreeMap<String, Vec<String>>,
    projected: &BTreeMap<String, Vec<SharedRustModule>>,
) -> std::borrow::Cow<'a, BTreeMap<String, Vec<String>>> {
    if projected.is_empty() {
        return std::borrow::Cow::Borrowed(assigned);
    }
    let mut covered = assigned.clone();
    covered.extend(projected.keys().map(|path| (path.clone(), Vec::new())));
    std::borrow::Cow::Owned(covered)
}

/// The projected files a walk assigned whose placements leave out the assigned module:
/// each keeps that placement, and its projections add the others.
fn kept_placements(
    input: &ModulePlacementInput<'_>,
    assigned: &BTreeMap<String, Vec<String>>,
    shared: &BTreeMap<String, Vec<SharedRustModule>>,
) -> std::collections::BTreeSet<String> {
    shared
        .iter()
        .filter(|(path, placements)| {
            assigned.get(*path).is_some_and(|namespace| {
                let module = module_identity(input, namespace);
                !placements
                    .iter()
                    .any(|placement| Some(placement.module()) == module.as_ref())
            })
        })
        .map(|(path, _)| path.clone())
        .collect()
}

/// Files reached under several module paths, with those paths.
type Contested = BTreeMap<String, std::collections::BTreeSet<Vec<String>>>;

/// The projections of each file at the module paths the walks reached it under beside the
/// one it is assigned. A file the walks reached under no path, or whose projections are not valid
/// identities, has none.
fn projections(
    input: &ModulePlacementInput<'_>,
    projected: Projected,
    (inventory, originals): (&BTreeMap<&str, &super::SelectedFile<'_>>, &Originals<'_>),
    preludes: (
        &configuration::Configurations<'_>,
        &BTreeMap<String, rift_syntax::RustPreludeMacros>,
    ),
    (files, rows): (&mut FileProducts, &mut FileRows<'_>),
) -> BTreeMap<String, Vec<SharedRustModule>> {
    projected
        .into_iter()
        .filter_map(|(path, scopes)| {
            let file = inventory.get(path.as_str())?;
            let placed = scopes
                .into_iter()
                .map(|(scope, (directory, textual, library, walk))| {
                    shared::project(
                        input,
                        (file, &path, &scope, (&directory, textual), library),
                        (inventory, originals),
                        (&preludes.0.for_walk(walk), preludes.1),
                        (&mut *files, &mut *rows),
                    )
                })
                .collect::<Option<Vec<_>>>()?;
            Some((path, placed))
        })
        .collect()
}

/// The module paths each projected file is reached under, with the folder its `mod` items
/// are read in, the textual scope and the library flag of the walk that reached it there.
type Projected = BTreeMap<String, BTreeMap<Vec<String>, (String, macros::Scope, bool, usize)>>;

/// Kinds of Cargo targets other than a library and the build script: the manifest array
/// that declares them, the folder Cargo discovers them in, and the package key that turns
/// that discovery off.
const TARGET_KINDS: [(&str, &str, &str); 4] = [
    ("bin", "src/bin", "autobins"),
    ("example", "examples", "autoexamples"),
    ("test", "tests", "autotests"),
    ("bench", "benches", "autobenches"),
];

/// Crate roots of the captured Cargo targets other than a library, each with the crate
/// name Cargo gives to the target: its name with `-` written `_`. A binary Cargo infers
/// from `src/main.rs` is named after its package, one from `src/bin/tool.rs` or
/// `src/bin/tool/main.rs` is named `tool`, and examples, integration tests and benchmarks
/// follow their own folders. Discovery follows Cargo for each kind: an `auto*` key decides
/// when the manifest sets it; otherwise a package of edition 2015 that declares a target of
/// that kind discovers none, and a later edition discovers them. A root several targets
/// name differently has each of their names; the build script and a target without a
/// valid crate name have none.
pub(crate) fn cargo_targets<File>(
    input: &ModulePlacementInput<'_>,
    inventory: &BTreeMap<&str, File>,
) -> CargoTargets {
    let manifests = input.cargo_manifests();
    let mut targets = BTreeMap::new();
    for manifest in manifests.iter() {
        let parent = manifest.directory();
        let Some(metadata) = manifest.table() else {
            continue;
        };
        let Some(package) = metadata.get("package").and_then(toml::Value::as_table) else {
            continue;
        };
        let (_, edition) = configuration::Configurations::workspace_edition(
            parent,
            package,
            &manifests,
            &mut || {},
        );
        // Cargo reads a manifest that names no edition as edition 2015.
        let edition_2015 = !package.contains_key("edition") || edition == Some("2015");
        let package_name = package.get("name").and_then(toml::Value::as_str);
        let joined = |relative: &str| target_path(parent, relative);
        let is_unread = |value: Option<&toml::Value>| value.is_some_and(manifests::is_unread);
        for (section, directory, discovery) in TARGET_KINDS {
            let mut named = std::collections::BTreeSet::new();
            let mut rooted = std::collections::BTreeSet::new();
            let declared = metadata.get(section).and_then(toml::Value::as_array);
            // A part that cannot be read can name each file that would be discovered.
            let mut is_known = !is_unread(metadata.get(section))
                && !is_unread(package.get(discovery))
                && (declared.is_none() || !is_unread(package.get("edition")));
            for target in declared.into_iter().flatten() {
                is_known &= !is_unread(target.get("name"));
                if is_unread(target.get("path")) {
                    is_known = false;
                    continue;
                }
                let name = target.get("name").and_then(toml::Value::as_str);
                let root = match target.get("path").and_then(toml::Value::as_str) {
                    Some(path) => joined(path),
                    None => name.and_then(|name| {
                        let main = (section == "bin" && Some(name) == package_name)
                            .then_some("src/main.rs".to_owned());
                        main.into_iter()
                            .chain([
                                format!("{directory}/{name}.rs"),
                                format!("{directory}/{name}/main.rs"),
                            ])
                            .filter_map(|relative| joined(&relative))
                            .find(|root| inventory.contains_key(root.as_str()))
                    }),
                };
                named.extend(name);
                rooted.extend(root.clone());
                let name = name.and_then(target_crate_name);
                claim_target(&mut targets, (parent, section), root, name);
            }
            let discovers = package
                .get(discovery)
                .and_then(toml::Value::as_bool)
                .unwrap_or(declared.is_none() || !edition_2015);
            if !(is_known && discovers) {
                continue;
            }
            let main = (section == "bin")
                .then(|| Some((joined("src/main.rs")?, package_name?.to_owned())))
                .flatten();
            let Some(folder) = joined(directory) else {
                continue;
            };
            let prefix = format!("{folder}/");
            let discovered = inventory
                .range(prefix.as_str()..)
                .map(|(path, _)| *path)
                .take_while(|path| path.starts_with(&prefix))
                .filter_map(|path| {
                    let relative = &path[prefix.len()..];
                    let name = [
                        relative.strip_suffix("/main.rs"),
                        relative.strip_suffix(".rs"),
                    ]
                    .into_iter()
                    .flatten()
                    .find(|stem| !stem.contains('/'))?;
                    Some((path.to_owned(), name.to_owned()))
                });
            for (root, name) in main.into_iter().chain(discovered) {
                if named.contains(name.as_str()) || rooted.contains(&root) {
                    continue;
                }
                let name = target_crate_name(&name);
                claim_target(&mut targets, (parent, section), Some(root), name);
            }
        }
        // A root another target names keeps that target's namespace.
        for build in build_scripts(package).into_iter().filter_map(joined) {
            claim_target(&mut targets, (parent, "build"), Some(build), None);
        }
    }
    targets.retain(|root, _| inventory.contains_key(root.as_str()));
    targets
}

/// The build scripts of `package`: `build.rs` unless `package.build` turns the build script
/// off or names other paths.
fn build_scripts(package: &toml::Table) -> Vec<&str> {
    match package.get("build") {
        None | Some(toml::Value::Boolean(true)) => vec!["build.rs"],
        Some(toml::Value::String(path)) => vec![path.as_str()],
        Some(toml::Value::Array(paths)) => paths.iter().filter_map(toml::Value::as_str).collect(),
        Some(_) => Vec::new(),
    }
}

/// A crate root of a Cargo target other than a library.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CargoTarget {
    /// Folder of the manifest that first declares the target.
    pub(crate) package: String,
    /// The crate names of every target with this root.
    pub(crate) crates: std::collections::BTreeSet<String>,
    /// Whether an example, a test or a benchmark has this root: Cargo links the
    /// `[dev-dependencies]` of the package into those.
    pub(crate) development: bool,
}

impl CargoTarget {
    /// The bytes of its names.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.crates.iter().fold(self.package.len(), |bytes, name| {
            bytes
                .saturating_add(size_of::<String>())
                .saturating_add(name.len())
        })
    }
}

/// Records that a target of the package in `package`, declared in the manifest section
/// `section`, with crate name `name` has its root at `root`. A root keeps the names of
/// every target that names it.
fn claim_target(
    targets: &mut BTreeMap<String, CargoTarget>,
    (package, section): (&str, &str),
    root: Option<String>,
    name: Option<String>,
) {
    if let Some(root) = root {
        let target = targets.entry(root).or_insert_with(|| CargoTarget {
            package: package.to_owned(),
            ..CargoTarget::default()
        });
        target.crates.extend(name);
        target.development |= matches!(section, "example" | "test" | "bench");
    }
}

/// The crate name Cargo gives to a target named `name`.
fn target_crate_name(name: &str) -> Option<String> {
    let name = name.replace('-', "_");
    crate_name_is_valid(&name).then_some(name)
}

/// A file queued for the module walk: its path, module path, folder, textual scope,
/// whether a library reaches it, and the ordinal of the target root whose walk reaches it.
type PendingRoot = (String, Vec<String>, String, macros::Scope, bool, usize);
type Pending = VecDeque<PendingRoot>;
type LibraryRoots = (
    BTreeMap<String, Vec<String>>,
    Pending,
    Pending,
    BTreeMap<String, rift_syntax::RustPreludeMacros>,
    PackageWalks,
);

/// Prelude macros that the crate root's `extern crate` items replace in every file of
/// the crate that `namespace` belongs to.
fn crate_prelude(
    preludes: &BTreeMap<String, rift_syntax::RustPreludeMacros>,
    namespace: &[String],
) -> rift_syntax::RustPreludeMacros {
    namespace
        .first()
        .and_then(|name| preludes.get(name))
        .copied()
        .unwrap_or(rift_syntax::RustPreludeMacros::NONE)
}

/// The selected library roots, assigned to their crate namespaces and queued for the
/// module walk, and the roots of the other Cargo targets of a project, queued for the walk
/// that follows. Two library roots of one path refuse the whole inventory.
#[rift_tracing::timed("analysis.rust_prepare_roots", component = "analysis")]
fn library_roots_pending(
    input: &ModulePlacementInput<'_>,
    inventory: &BTreeMap<&str, &super::SelectedFile<'_>>,
    configurations: &mut configuration::Configurations<'_>,
    targets: CargoTargets,
) -> Option<LibraryRoots> {
    let mut assigned = BTreeMap::new();
    let mut pending = VecDeque::new();
    let mut preludes = BTreeMap::<String, rift_syntax::RustPreludeMacros>::new();
    let libraries = input
        .cargo_manifests()
        .iter()
        .filter_map(|manifest| {
            let (_, _, root) = manifest.library()?;
            Some((root?, manifest.directory().to_owned()))
        })
        .collect::<BTreeMap<_, _>>();
    let mut queued = |root: String,
                      name: String,
                      walk: usize,
                      package: Option<&str>,
                      preludes: &mut BTreeMap<_, _>| {
        if let Some(directory) = package {
            configurations.register(walk, directory);
        }
        let (namespace, directory, library) = crate_root(input, &root, name)?;
        let file = inventory.get(root.as_str());
        let scope = file.map_or_else(macros::Scope::default, |file| {
            macros::Scope::crate_root(file, &configurations.for_walk(walk).file(root.as_str()))
        });
        if let Some(facts) = file.and_then(|file| file.syntax.static_facts())
            && let Some(name) = namespace.first()
        {
            let prelude: &mut rift_syntax::RustPreludeMacros =
                preludes.entry(name.clone()).or_default();
            *prelude = prelude.union(facts.rust_crate_prelude());
        }
        Some((root, namespace, directory, scope, library, walk))
    };
    // Each root starts its own walk; the ordinal tells the walks apart.
    let mut walk = 0;
    for (root, name) in selected_libraries(input, inventory) {
        walk += 1;
        let package = libraries.get(&root).map(String::as_str);
        let Some(root) = queued(root, name, walk, package, &mut preludes) else {
            continue;
        };
        if assigned.insert(root.0.clone(), root.1.clone()).is_some() {
            return None;
        }
        pending.push_back(root);
    }
    let mut pending_targets = Pending::new();
    for (root, target) in targets {
        for name in target.crates {
            walk += 1;
            if let Some(entry) = queued(
                root.clone(),
                name,
                walk,
                Some(&target.package),
                &mut preludes,
            ) {
                pending_targets.push_back(entry);
            }
        }
    }
    let walks = PackageWalks::of(input, &assigned);
    Some((assigned, pending, pending_targets, preludes, walks))
}

/// The roots of the Cargo targets other than a library that establish a namespace, with
/// their crate names: including tests and examples.
fn selected_targets(targets: CargoTargets) -> Vec<(String, String)> {
    targets
        .into_iter()
        .flat_map(|(root, target)| {
            target
                .crates
                .into_iter()
                .map(move |name| (root.clone(), name))
        })
        .collect()
}

/// The roots [`selected_targets`] finds in the tree of a request, which holds the files
/// `contains` admits. Only the target folders that `owns` admits are listed.
fn target_roots(
    input: &ModulePlacementInput<'_>,
    (contains, names): (&dyn Fn(&str) -> bool, &crate::FolderNames<'_>),
    owns: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, String)>, rift_error::RiftError> {
    if !input.namespace().is_local() {
        return Ok(Vec::new());
    }
    let mut paths = std::collections::BTreeSet::new();
    for manifest in input.cargo_manifests().iter() {
        let Some(metadata) = manifest.table() else {
            continue;
        };
        let mut relative = vec!["src/main.rs".to_owned()];
        for (section, directory, _) in TARGET_KINDS {
            let declared = metadata.get(section).and_then(toml::Value::as_array);
            let written = declared
                .into_iter()
                .flatten()
                .filter_map(|target| target.get("path")?.as_str());
            relative.extend(written.map(str::to_owned));
            let folder = target_path(manifest.directory(), directory);
            let Some(folder) = folder.filter(|folder| owns(folder)) else {
                continue;
            };
            for name in names(&folder)? {
                relative.push(format!("{directory}/{name}/main.rs"));
                relative.push(format!("{directory}/{name}"));
            }
        }
        let joined = relative
            .iter()
            .filter_map(|relative| target_path(manifest.directory(), relative));
        paths.extend(joined.filter(|path| contains(path)));
    }
    let inventory = paths
        .iter()
        .map(|path| (path.as_str(), path))
        .collect::<BTreeMap<_, _>>();
    Ok(selected_targets(cargo_targets(input, &inventory)))
}

fn crate_root(
    input: &ModulePlacementInput<'_>,
    root: &str,
    name: String,
) -> Option<(Vec<String>, String, bool)> {
    let namespace = vec![name];
    if crate::PackageAnalyzer::symbol_address(
        &(input.namespace().clone()),
        &ShippedLanguage::Rust.language(),
        &SymbolPath::from_module(namespace.clone()),
    )
    .is_err()
    {
        return None;
    }
    let directory = root
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent)
        .to_owned();
    let library = input
        .library()
        .is_some_and(|(_, selected)| selected.path().as_str() == root);
    Some((namespace, directory, library))
}

/// One input file's text and identity key.
#[derive(Debug, Clone)]
pub(super) struct Original<'a> {
    pub(super) text: &'a str,
    identity: rift_core::FileKey,
}

impl Original<'_> {
    /// Whether `file` is this input file: the same identity key.
    pub(super) fn holds(&self, file: &super::SelectedFile<'_>) -> bool {
        file.identity == self.identity
    }
}

/// Input files by path.
pub(super) type Originals<'a> = BTreeMap<&'a str, Original<'a>>;

fn original_sources<'a>(input: &ModulePlacementInput<'a>) -> Originals<'a> {
    input
        .files()
        .iter()
        .map(|file| {
            (
                file.path().as_str(),
                Original {
                    text: file.text(),
                    identity: input.source_identity(*file),
                },
            )
        })
        .collect()
}

fn selected_libraries(
    input: &ModulePlacementInput<'_>,
    inventory: &BTreeMap<&str, &super::SelectedFile<'_>>,
) -> Vec<(String, String)> {
    match input.namespace() {
        SymbolNamespace::Package { .. } => library(input).into_iter().collect(),
        SymbolNamespace::Runtime { runtime, .. }
            if ShippedLanguage::from_identity_segment(runtime) == Some(ShippedLanguage::Rust) =>
        {
            libraries(input, inventory)
        }
        SymbolNamespace::Local
        | SymbolNamespace::NamedLocal { .. }
        | SymbolNamespace::ProfileLocal { .. }
        | SymbolNamespace::NamedProfileLocal { .. } => libraries(input, inventory),
        SymbolNamespace::Runtime { .. } => Vec::new(),
    }
}

fn original_source_is_valid(file: &super::SelectedFile<'_>, originals: &Originals<'_>) -> bool {
    originals
        .get(file.path.as_str())
        .is_some_and(|original| original.holds(file))
        && source_is_valid(file)
}

/// Whether `file` holds Rust facts parsed from it under its identity key.
fn source_is_valid(file: &super::SelectedFile<'_>) -> bool {
    ShippedLanguage::of(file.syntax.language()) == Some(ShippedLanguage::Rust)
        && file.syntax.parsed_from(file.syntax_source())
}

fn module_has_default_path(symbol: &rift_syntax::SyntaxSymbol) -> bool {
    RustSymbolKind::Module.matches(symbol.kind)
        && matches!(symbol.syntax_element_kind, None | Some(K::MOD_ITEM))
        && symbol.module_path == Some(rift_syntax::RustModulePath::Absent)
}

type ChildModulePath = (ModuleFile, Vec<String>, rift_syntax::ByteRange);

/// The file of a child module.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ModuleFile {
    path: String,
    /// Whether a `#[path]` attribute names the file.
    written: bool,
}

impl ModuleFile {
    /// The file at `path` the name of a `mod` item selects.
    const fn named(path: String) -> Self {
        Self {
            path,
            written: false,
        }
    }

    /// The folder the `mod` items of the file are read in. rustc reads a file a `#[path]`
    /// attribute names like a `mod.rs`: its modules lie beside it.
    fn directory(&self) -> &str {
        if self.written {
            folder(&self.path)
        } else {
            macros::child_directory(&self.path)
        }
    }
}

/// The folder of the file at `path`.
fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Child module files with their logical names and the declaring `mod` item's range.
///
/// Alternative declarations of one module, such as `#[cfg]`-selected `#[path]` files,
/// each keep their own entry.
fn module_paths(
    file: &super::SelectedFile<'_>,
    directory: &str,
    contains: &dyn Fn(&str) -> bool,
    limits: SyntaxLimits,
    configuration: &configuration::Configuration<'_>,
) -> Vec<ChildModulePath> {
    let Some(invalid) = super::errors::invalid_declarations(file, limits) else {
        return Vec::new();
    };
    let syntax = file.syntax;
    let symbols = syntax
        .symbols()
        .iter()
        .map(|symbol| (symbol.qualified_name.as_str(), symbol))
        .collect::<BTreeMap<_, _>>();
    let mut children = Vec::new();
    for symbol in syntax.symbols() {
        if !RustSymbolKind::Module.matches(symbol.kind)
            || invalid.contains(&symbol.item_range)
            || !matches!(symbol.syntax_element_kind, None | Some(K::MOD_ITEM))
            || symbol.body_range.is_some()
            || !source_identifier(&symbol.name).is_some_and(|name| crate_name_is_valid(&name))
        {
            continue;
        }
        let path = match &symbol.module_path {
            Some(rift_syntax::RustModulePath::Absent) => None,
            Some(rift_syntax::RustModulePath::Literal { path, .. }) => Some(path.clone()),
            Some(rift_syntax::RustModulePath::Conditional { attributes }) => {
                match configuration.module_path(file.source, attributes) {
                    Some(configuration::SelectedModulePath::Default) => None,
                    Some(configuration::SelectedModulePath::Literal(path)) => Some(path),
                    None => continue,
                }
            }
            Some(rift_syntax::RustModulePath::Unknown) | None => continue,
        };
        let mut local = symbol
            .container
            .as_deref()
            .map_or_else(Vec::new, |container| {
                container.split("::").map(str::to_owned).collect()
            });
        let mut prefix = String::new();
        if local.iter().any(|name| {
            if !prefix.is_empty() {
                prefix.push_str("::");
            }
            prefix.push_str(name);
            source_identifier(name).is_none()
                || !symbols.get(prefix.as_str()).is_some_and(|parent| {
                    !invalid.contains(&parent.item_range)
                        && module_has_default_path(parent)
                        && parent.body_range.is_some()
                })
        }) {
            continue;
        }
        local.push(symbol.name.clone());
        if symbol.qualified_name != local.join("::") {
            continue;
        }
        let Some(local) = local
            .iter()
            .map(|name| source_identifier(name))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let written = path.is_some();
        let candidates = module_candidates(file.path.as_str(), directory, &local, path);
        let admitted = candidates
            .iter()
            .filter(|path| ProjectPath::new(path.as_str()).is_ok() && contains(path.as_str()))
            .collect::<Vec<_>>();
        if let [child] = admitted.as_slice() {
            let child = ModuleFile {
                path: (*child).clone(),
                written,
            };
            children.push((child, local, symbol.item_range));
        }
    }
    children
}

fn module_candidates(
    file: &str,
    directory: &str,
    local: &[String],
    path: Option<String>,
) -> Vec<String> {
    if let Some(path) = path {
        let parent = if local.len() == 1 {
            folder(file).to_owned()
        } else {
            let inline = local[..local.len() - 1].join("/");
            if directory.is_empty() {
                inline
            } else {
                format!("{directory}/{inline}")
            }
        };
        rift_syntax::RustModulePath::source_file(&parent, &path)
            .map(|path| path.as_str().to_owned())
            .into_iter()
            .collect()
    } else {
        let relative = local.join("/");
        let stem = if directory.is_empty() {
            relative
        } else {
            format!("{directory}/{relative}")
        };
        vec![format!("{stem}.rs"), format!("{stem}/mod.rs")]
    }
}

/// Scopes of `syntax` where an attribute whose prelude macro `prelude` replaces expands
/// like any other attribute macro.
fn shadowed_scopes(
    syntax: &SyntaxFacts,
    prelude: rift_syntax::RustPreludeMacros,
) -> rift_syntax::RustReplacedScopes {
    let facts = syntax.static_facts();
    let inherited = prelude;
    // The file's own imports and definitions replace a prelude macro like the crate's.
    let prelude = facts.map_or(prelude, |facts| prelude.union(facts.rust_file_prelude()));
    let barriers = facts
        .into_iter()
        .flat_map(rift_syntax::StaticFacts::rust_macro_barriers)
        .filter(|barrier| !barrier.expands && barrier.prelude.intersects(prelude));
    // The file scope encloses every range of the file.
    rift_syntax::RustReplacedScopes::new(barriers.map(|barrier| {
        let scope = match barrier.scope {
            rift_syntax::ScopeRange::File => rift_syntax::ByteRange {
                start: 0,
                end: u64::MAX,
            },
            rift_syntax::ScopeRange::Inner(range) => range,
        };
        (scope, barrier.block)
    }))
    .with_prelude(inherited)
}

/// Whether one of the sorted disjoint `scopes` encloses `range`.
fn encloses(scopes: &[rift_syntax::ByteRange], range: rift_syntax::ByteRange) -> bool {
    scopes
        .partition_point(|scope| scope.start <= range.start)
        .checked_sub(1)
        .and_then(|index| scopes.get(index))
        .is_some_and(|scope| scope.encloses(range))
}

/// Path components of a file's local bindings under the crate's prelude shadowing.
///
/// Macros from other files of the crate can replace a prelude attribute macro, which
/// then expands like any other attribute macro: locals in its scope are unproved.
/// Syntax analysis names a file's locals without its crate, so `let mut` locals carry
/// the plain identity. As in a file that holds the macro itself, they keep their
/// explicit identity there, numbered per owner and name, and the others are dropped.
struct LocalComponents<'syntax> {
    shadowed: &'syntax [rift_syntax::ByteRange],
    mutable: &'syntax [rift_syntax::ByteRange],
    explicit: BTreeMap<(&'syntax str, &'syntax str), usize>,
}

impl<'syntax> LocalComponents<'syntax> {
    /// `shadowed` holds the scopes of `syntax` that [`shadowed_scopes`] finds.
    fn new(syntax: &'syntax SyntaxFacts, shadowed: &'syntax [rift_syntax::ByteRange]) -> Self {
        let mutable = syntax
            .static_facts()
            .filter(|_| !shadowed.is_empty())
            .map_or(&[][..], rift_syntax::StaticFacts::rust_mutable_locals);
        Self {
            shadowed,
            mutable,
            explicit: BTreeMap::new(),
        }
    }

    /// The published component of `symbol`, a local binding; `None` when it is unproved.
    fn component(&mut self, symbol: &'syntax rift_syntax::SyntaxSymbol) -> Option<String> {
        let ordinal = match symbol.container.as_deref() {
            Some(owner) if self.mutable.binary_search(&symbol.item_range).is_ok() => {
                let next = self.explicit.entry((owner, &symbol.name)).or_insert(0);
                *next += 1;
                Some(*next - 1)
            }
            _ => None,
        };
        if symbol.is_rust_receiver_binding()
            || symbol.is_rust_generic_parameter()
            || symbol.is_rust_explicit_local_binding()
            || !encloses(self.shadowed, symbol.item_range)
        {
            return symbol.rust_local_binding_component().map(str::to_owned);
        }
        symbol.rust_explicit_local_component(ordinal?)
    }
}

/// The anchors of one file's declarations. With `crate_rooted_globals`, as edition 2015
/// reads paths, an owner written with a leading `::` starts at the crate root as `crate::`
/// spells it; otherwise that owner names an extern crate and anchors nothing.
fn file_anchors(
    input: &ModulePlacementInput<'_>,
    syntax: &SyntaxFacts,
    namespace: &[String],
    (admitted, shadowed): (
        &std::collections::BTreeSet<rift_syntax::ByteRange>,
        &[rift_syntax::ByteRange],
    ),
    crate_rooted_globals: bool,
) -> BTreeMap<String, SymbolAddress> {
    let written_owner =
        |base: &str, owners: &BTreeMap<String, Vec<String>>| match base.strip_prefix("::") {
            Some(rooted) if crate_rooted_globals => owner_path(
                &format!("{}::{rooted}", RustKeyword::Crate.as_str()),
                owners,
            ),
            _ => owner_path(base, owners),
        };
    let mut locals = LocalComponents::new(syntax, shadowed);
    let supported = |symbol: &rift_syntax::SyntaxSymbol| {
        let Some(invocations) = syntax.macro_invocations() else {
            return true;
        };
        let index =
            invocations.partition_point(|(range, _, _)| range.start <= symbol.item_range.start);
        index
            .checked_sub(1)
            .and_then(|index| invocations.get(index))
            .is_none_or(|(range, _, _)| {
                symbol.item_range.end > range.end || admitted.contains(range)
            })
    };
    let mut anchors = BTreeMap::new();
    let mut owners = BTreeMap::<String, Vec<String>>::new();
    let mut modules = std::collections::BTreeSet::new();
    for symbol in syntax.symbols().iter().filter(|symbol| supported(symbol)) {
        if symbol.is_rust_local_binding() {
            let Some(component) = locals.component(symbol) else {
                continue;
            };
            let Some(mut names) = symbol
                .container
                .as_deref()
                .and_then(|owner| written_owner(owner, &owners))
            else {
                continue;
            };
            if input.release_version().is_none()
                || !matches!(
                    input.namespace(),
                    rift_protocol::identity::SymbolNamespace::Package { .. }
                )
            {
                continue;
            }
            names.push(component);
            let path = rust_symbol_path(namespace, &modules, &names);
            if let Ok(identity) = crate::PackageAnalyzer::symbol_address(
                &(input.namespace().clone()),
                syntax.language(),
                &path,
            ) {
                anchors.insert(symbol.qualified_name.clone(), identity);
            }
            continue;
        }
        let base = match symbol.container.as_deref() {
            Some(container) => format!("{container}::{}", symbol.name),
            None => symbol.name.clone(),
        };
        if symbol.qualified_name != base {
            continue;
        }
        // A bound can contain a qualified path. Keep the whole implementation
        // header in one component, as for a structural self type.
        let structural = symbol.is_rust_structural_impl()
            || (RustSymbolKind::Impl.matches(symbol.kind)
                && (symbol.name.starts_with("impl<") || symbol.name.starts_with("impl ")));
        let names = if structural {
            let mut names = match symbol.container.as_deref() {
                Some(container) => written_owner(container, &owners),
                None => Some(Vec::new()),
            };
            if let Some(names) = &mut names {
                names.push(symbol.name.nfc().collect());
            }
            names
        } else {
            written_owner(&base, &owners)
        };
        let Some(names) = names else {
            continue;
        };
        if structural {
            owners.insert(base, names.clone());
        }
        if RustSymbolKind::Module.matches(symbol.kind) {
            modules.insert(names.clone());
        }
        let path = rust_symbol_path(namespace, &modules, &names);
        let Ok(identity) = crate::PackageAnalyzer::symbol_address(
            &(input.namespace().clone()),
            syntax.language(),
            &path,
        ) else {
            continue;
        };
        anchors.insert(symbol.qualified_name.clone(), identity);
    }
    anchors
}

fn rust_symbol_path(
    namespace: &[String],
    modules: &std::collections::BTreeSet<Vec<String>>,
    names: &[String],
) -> SymbolPath {
    let depth = (1..=names.len())
        .rev()
        .find(|depth| modules.contains(&names[..*depth]))
        .unwrap_or(0);
    let mut namespace = namespace.to_vec();
    namespace.extend_from_slice(&names[..depth]);
    SymbolPath::declaration(namespace, names[depth..].to_vec())
}

fn owner_component(name: &str) -> Option<String> {
    if name
        .strip_prefix("@block")
        .is_some_and(|offset| offset.parse::<u64>().is_ok())
    {
        Some(name.to_owned())
    } else {
        source_identifier(name)
    }
}

fn owner_path(base: &str, owners: &BTreeMap<String, Vec<String>>) -> Option<Vec<String>> {
    let mut prefix = base;
    // Each step removes a path component; structural owners stay one component.
    loop {
        if let Some(owner) = owners.get(prefix) {
            let mut names = owner.clone();
            if let Some(suffix) = base.get(prefix.len()..)?.strip_prefix("::") {
                names.extend(
                    suffix
                        .split("::")
                        .map(owner_component)
                        .collect::<Option<Vec<_>>>()?,
                );
            }
            return Some(names);
        }
        let Some((parent, _)) = prefix.rsplit_once("::") else {
            return base.split("::").map(owner_component).collect();
        };
        prefix = parent;
    }
}

pub(super) fn library(input: &ModulePlacementInput<'_>) -> Option<(String, String)> {
    let SymbolNamespace::Package { manager, name, .. } = input.namespace() else {
        return None;
    };
    let version = input.release_version()?;
    if manager != "cargo" {
        return None;
    }
    let mut library = None;
    for source in input.files().iter().chain(input.context_sources()) {
        let manifest = source.path().as_str();
        let parent = if manifest == "Cargo.toml" {
            ""
        } else if let Some(parent) = manifest.strip_suffix("/Cargo.toml") {
            parent
        } else {
            continue;
        };
        if source.text().len() > input.syntax().source_bytes_max() {
            return None;
        }
        let metadata: CargoMetadata = toml::from_str(source.text()).ok()?;
        let package = metadata
            .package
            .or_else(|| metadata.project?.try_into().ok())?;
        if package.name != *name || package.version != *version {
            continue;
        }
        if package.autolib == Some(false) && metadata.lib.is_none() {
            continue;
        }
        let explicit = metadata.lib.unwrap_or_default();
        let relative = explicit.path.as_deref().unwrap_or("src/lib.rs");
        let root = target_path(parent, relative)?;
        let name = crate_name(package.name, explicit.name);
        if !crate_name_is_valid(&name) || library.replace((root, name)).is_some() {
            return None;
        }
    }
    library
}

/// Retains the selected owner while captured Cargo targets establish individual crate roots.
fn libraries(
    input: &ModulePlacementInput<'_>,
    selected: &BTreeMap<&str, &super::SelectedFile<'_>>,
) -> Vec<(String, String)> {
    library_roots(input, &|path| selected.contains_key(path))
}

fn library_roots(
    input: &ModulePlacementInput<'_>,
    contains: &dyn Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let mut libraries = BTreeMap::new();
    for manifest in input.cargo_manifests().iter() {
        let Some((_, name, root)) = manifest.library() else {
            continue;
        };
        let root = root.filter(|root| contains(root));
        match libraries.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(root);
            }
            Entry::Occupied(mut entry) => {
                entry.insert(None);
            }
        }
    }
    let mut roots = BTreeMap::new();
    for root in libraries.values().flatten() {
        *roots.entry(root.clone()).or_insert(0_usize) += 1;
    }
    libraries
        .into_iter()
        .filter_map(|(name, root)| {
            let root = root?;
            (roots.get(&root) == Some(&1)).then_some((root, name))
        })
        .collect()
}

/// The package name, library crate name, and library root path a parsed manifest in
/// `directory` declares.
fn library_target(
    directory: &str,
    metadata: &RuntimeCargoMetadata,
) -> Option<(String, String, Option<String>)> {
    let package = metadata.package.as_ref()?;
    let enabled = package.autolib != Some(false) || metadata.lib.is_some();
    let library = metadata.lib.as_ref();
    let name = crate_name(
        package.name.clone(),
        library.and_then(|library| library.name.clone()),
    );
    if !crate_name_is_valid(&name) {
        return None;
    }
    let path = enabled
        .then(|| {
            library
                .and_then(|library| library.path.as_deref())
                .unwrap_or("src/lib.rs")
        })
        .and_then(|path| target_path(directory, path));
    Some((package.name.clone(), name, path))
}

/// Requests the inferred library root of a Cargo package manifest, so its existence is
/// observed rather than read from selected-file absence.
pub(super) fn build_paths(
    metadata: crate::PackageSource<'_>,
    source_bytes_max: usize,
) -> Option<Vec<ObservationPath>> {
    let manifest = metadata.path().as_str();
    let parent = if manifest == "Cargo.toml" {
        ""
    } else {
        manifest.strip_suffix("/Cargo.toml")?
    };
    if metadata.text().len() > source_bytes_max {
        return None;
    }
    let parsed = manifests::metadata_of(metadata.text())?;
    if parsed.lib.is_some() {
        return None;
    }
    let (_, _, root) = library_target(parent, &parsed)?;
    Some(vec![ObservationPath(root?)])
}

fn source_identifier(name: &str) -> Option<String> {
    let name = if let Some(raw) = name.strip_prefix("r#") {
        if matches!(
            RustKeyword::parse(raw),
            Some(
                RustKeyword::Placeholder
                    | RustKeyword::Crate
                    | RustKeyword::SelfValue
                    | RustKeyword::SelfType
                    | RustKeyword::Super
            )
        ) {
            return None;
        }
        raw
    } else {
        name
    };
    if name
        .chars()
        .any(|character| matches!(character, '\u{200c}' | '\u{200d}'))
    {
        return None;
    }
    let name = name.nfc().collect::<String>();
    python_identifier_is_valid(&name).then_some(name)
}

/// The original path of a target a manifest in `parent` names, where `.` names the folder it
/// stands in.
fn target_path(parent: &str, relative: &str) -> Option<String> {
    let relative = relative
        .split('/')
        .filter(|part| *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    let relative = ProjectPath::new(relative).ok()?;
    match (parent, relative.as_str()) {
        (_, "") => None,
        ("", relative) => Some(relative.to_owned()),
        (parent, relative) => {
            let path = ProjectPath::new(format!("{parent}/{relative}")).ok()?;
            Some(path.as_str().to_owned())
        }
    }
}

/// The crate name Cargo derives from a library target, which is named after its package when
/// the manifest names none.
///
/// Manifests published before RFC 940 spell a library name with hyphens.
fn crate_name(package: String, library: Option<String>) -> String {
    library.unwrap_or(package).replace('-', "_")
}

fn crate_name_is_valid(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[derive(Deserialize)]
struct CargoMetadata {
    package: Option<CargoPackage>,
    // Cargo reads the legacy project section only when the manifest has no package section.
    project: Option<toml::Table>,
    lib: Option<CargoLibrary>,
}

#[derive(Debug, Deserialize)]
struct RuntimeCargoMetadata {
    package: Option<RuntimeCargoPackage>,
    lib: Option<CargoLibrary>,
}

#[derive(Debug, Deserialize)]
struct RuntimeCargoPackage {
    name: String,
    autolib: Option<bool>,
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
    version: String,
    autolib: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct CargoLibrary {
    name: Option<String>,
    path: Option<String>,
}

type AssignedModules = BTreeMap<String, Vec<String>>;
type AdmittedModules = BTreeMap<String, Admission>;

// Resolves only original public bindings against this inventory's admitted declarations.
#[rift_tracing::timed("analysis.rust_prepare_exports", component = "analysis")]
fn local_exports(
    input: &ModulePlacementInput<'_>,
    selected: &[super::SelectedFile<'_>],
    (requested, globs): (&[(Vec<String>, macros::Export)], &reexports::Globs),
    (assigned, admitted, configurations): (
        &AssignedModules,
        &AdmittedModules,
        &configuration::Configurations<'_>,
    ),
    prepared: &mut super::PreparedModule,
    rows: &mut FileRows<'_>,
) {
    prepared.unresolved_exports |= !globs.is_empty();
    let mut work = 0usize;
    let files = selected
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect::<BTreeMap<_, _>>();
    let modules = Modules {
        configurations,
        admitted,
    };
    if requested.is_empty() && globs.is_empty() {
        return;
    }
    let mut declarations = LocalDeclarations::new(
        selected,
        (&prepared.anchors, assigned, &prepared.shared_rust_modules),
        &modules,
        rows,
    );
    // A later glob can contribute another namespace or invalidate a binding.
    // Wait until all the requests are known before choosing alias addresses.
    let mut scratch = crate::resolution_budget::Scratch::new();
    let mut pending = Vec::<Requested<'_>>::new();
    let mut refused = std::collections::BTreeSet::new();
    if reexports::expand(
        globs,
        &mut declarations,
        requested,
        &mut scratch,
        |request, fits, glob| {
            let (namespace, (path, range, name, _, _)) = request;
            let Some(identity) = export_identity(input, namespace, name) else {
                return;
            };
            let Some(file) = files.get(path.as_str()).copied() else {
                return;
            };
            let admitted = modules.admitted(file, *range);
            if admitted != Some(false) && (!fits || admitted.is_none()) {
                refused.insert(identity.clone());
            }
            if fits {
                pending.push((request.clone(), identity, file, admitted, glob));
            }
        },
        &mut work,
    )
    .is_none()
    {
        prepared.unresolved_exports = true;
    }
    #[cfg(test)]
    EXPORT_WORK.set((work, 0));
    prepared.unresolved_exports |= pending.iter().any(|row| row.3 == Some(true));
    let mut paths = ExportRequests::default();
    if paths
        .resolve(
            input,
            &mut declarations,
            &modules,
            (&pending, &refused),
            &mut scratch,
            &mut work,
        )
        .is_some()
    {
        paths.publish(&pending, prepared, &mut work);
    }
    let conflicts = super::typescript::conflicting_export_identities(&prepared.exports);
    prepared
        .exports
        .retain(|export| !conflicts.contains(export.identity.as_str()));
}

/// Configuration admission of captured items, including their module file's admission.
struct Modules<'configuration, 'input> {
    configurations: &'configuration configuration::Configurations<'input>,
    admitted: &'configuration BTreeMap<String, Admission>,
}

/// The first byte of `range`, which no item inside it starts before.
const fn first(range: rift_syntax::ByteRange) -> rift_syntax::ByteRange {
    rift_syntax::ByteRange {
        start: range.start,
        end: range.start + 1,
    }
}

impl<'configuration> Modules<'configuration, '_> {
    fn configuration(
        &self,
        file: &super::SelectedFile<'_>,
    ) -> configuration::Configuration<'configuration> {
        let path = file.path.as_str();
        self.configurations.file(path)
    }

    /// The admission of the declarations that reach the module file at `path`; a file no
    /// ordinary item declares is admitted.
    fn reached(&self, path: &str) -> Admission {
        self.admitted
            .get(path)
            .copied()
            .unwrap_or(Admission::both(Some(true)))
    }

    /// The admission of a module file itself; a file no ordinary item declares is admitted.
    fn file(&self, file: &super::SelectedFile<'_>) -> Option<bool> {
        self.admitted(file, first(file_scope(file.source)?))
    }

    /// Inner attributes on a function or inline module apply to the item.
    /// A conditional statement or field starts after the opening brace.
    fn item(
        &self,
        file: &super::SelectedFile<'_>,
        symbol: &rift_syntax::SyntaxSymbol,
    ) -> Option<bool> {
        let configuration = self.configuration(file);
        let declared = |range| configuration.admission(file.syntax, file.source, first(range));
        let mut item = declared(symbol.item_range).inside(self.reached(file.path.as_str()));
        if (RustSymbolKind::Module.matches(symbol.kind)
            || RustSymbolKind::Function.matches(symbol.kind))
            && let Some(body) = symbol.body_range
        {
            item = item.inside(declared(body));
        }
        item.admitted()
    }

    /// The admission of a declaration itself, whatever the conditions of its contents.
    fn declared(
        &self,
        file: &super::SelectedFile<'_>,
        range: rift_syntax::ByteRange,
    ) -> Option<bool> {
        self.admitted(file, first(range))
    }

    fn admitted(
        &self,
        file: &super::SelectedFile<'_>,
        range: rift_syntax::ByteRange,
    ) -> Option<bool> {
        self.configuration(file)
            .admission(file.syntax, file.source, range)
            .inside(self.reached(file.path.as_str()))
            .admitted()
    }
}

/// The target address, file, qualified name, owner and physical declaration ordinal.
type ExportTarget = (
    SymbolAddress,
    String,
    String,
    rift_protocol::identity::SymbolAddressNamespace,
    usize,
);

fn export_binding(
    request: &(Vec<String>, macros::Export),
    identity: SymbolAddress,
    target: ExportTarget,
) -> super::ExportBinding {
    let (_, (path, range, name, _, _)) = request;
    let (target, target_path, target_qualified_name, target_owner, target_ordinal) = target;
    super::ExportBinding {
        target_owner,
        target_ordinal,
        target_range: None,
        path: path.as_str().to_owned(),
        binding: rift_syntax::SyntaxExportBinding {
            kind: rift_syntax::SyntaxExportKind::Named,
            range: *range,
            local: None,
            exported: None,
            source: None,
            container: None,
            type_only: false,
        },
        identity,
        target,
        target_path,
        target_qualified_name,
        name: name.clone(),
        qualified_name: name.clone(),
    }
}

/// The first export binding at each qualified path, in the order the bindings were added.
///
/// Keep the cost of looking up each published binding in source order without
/// rescanning the earlier bindings. Only new paths need to join the index.
#[derive(Default)]
struct ExportPaths {
    first: BTreeMap<Vec<String>, usize>,
    indexed: usize,
}

impl ExportPaths {
    /// The first binding at `path` and the bindings a scan in order reads to answer:
    /// through the match, or all bindings when none matches.
    fn first(
        &mut self,
        exports: &[super::ExportBinding],
        path: &[String],
    ) -> (Option<usize>, usize) {
        for (index, export) in exports.iter().enumerate().skip(self.indexed) {
            // Later uses spell the imported name without its namespace suffix.
            let mut path = export.identity.qualified_path();
            if let Some(name) = path.last_mut() {
                name.clone_from(&export.name);
            }
            self.first.entry(path).or_insert(index);
        }
        self.indexed = exports.len();
        let found = self.first.get(path).copied();
        (
            found,
            found.map_or(exports.len(), |index| index.saturating_add(1)),
        )
    }
}

/// Each request reads the declarations of its target once. A later re-export
/// can add another namespace to that path, even if the request already found
/// a declaration. Forward only the new binding to the requests waiting for it.
#[derive(Default)]
struct ExportRequests {
    /// Each source binding, in the order it reached its destination.
    found: Vec<(usize, Bindings, ExportTarget)>,
    /// Occupied namespaces at the destination, including local declarations.
    occupied: BTreeMap<SymbolAddress, LocalBindings>,
    /// Requests by the spelling of their source (without an address suffix).
    readers: BTreeMap<Vec<String>, Vec<usize>>,
}

impl ExportRequests {
    fn resolve(
        &mut self,
        input: &ModulePlacementInput<'_>,
        declarations: &mut LocalDeclarations<'_, '_, '_>,
        modules: &Modules<'_, '_>,
        (requests, refused): (&[Requested<'_>], &std::collections::BTreeSet<SymbolAddress>),
        scratch: &mut crate::resolution_budget::Scratch,
        work: &mut usize,
    ) -> Option<()> {
        let mut direct = BTreeMap::new();
        let mut claims = BTreeMap::<_, Bindings>::new();
        let mut ambiguous = std::collections::BTreeSet::new();
        for (index, (request, identity, file, admitted, _)) in requests.iter().enumerate() {
            scratch.ready()?;
            if refused.contains(identity) || *admitted != Some(true) {
                continue;
            }
            #[cfg(test)]
            EXPORT_WORK.set((EXPORT_WORK.get().0, EXPORT_WORK.get().1 + 1));
            let (namespace, (_, _, _, target, restriction)) = request;
            let visibility = restriction.and_then(|range| macros::text_range(file.source, range));
            let mut targets = Vec::new();
            if let Some(path) = requested_path(namespace, target) {
                targets = local_targets(
                    input,
                    declarations,
                    modules,
                    (&path, namespace, visibility),
                    work,
                );
                self.readers.entry(path).or_default().push(index);
            }
            if targets.is_empty()
                && !is_path_keyword(target)
                && !local_export_head(
                    input,
                    (namespace, target),
                    &self.occupied,
                    declarations,
                    work,
                )
                && let Some(target) = external_target(input, target, work)
            {
                targets.push((Bindings::ALL, target));
            }
            // An unproved or competing import still rules out a unique answer.
            let claimed = claims.entry(identity).or_default();
            if targets.is_empty() {
                if !claimed.insert(Bindings::ALL) {
                    ambiguous.insert(identity);
                }
            } else {
                if targets.iter().any(|(names, _)| !claimed.insert(*names)) {
                    ambiguous.insert(identity);
                }
                direct.insert((0, index), targets);
            }
            let names = declarations.bindings(identity, work)?;
            self.occupied.entry(identity.clone()).or_insert(names);
        }
        // Keep the original request order. A binding reaching a reader whose
        // turn has passed belongs to the next round, including in a glob cycle.
        while let Some(((round, index), targets)) = direct.pop_first() {
            let identity = &requests[index].1;
            if ambiguous.contains(identity) {
                continue;
            }
            for (names, target) in targets {
                let taken = self.occupied.get_mut(identity)?;
                if identity == &target.0 {
                    continue;
                }
                let Some(names) = taken.claim(names, requests[index].4) else {
                    continue;
                };
                for &reader in self
                    .readers
                    .get(&identity.qualified_path())
                    .into_iter()
                    .flatten()
                {
                    scratch.ready()?;
                    if !can_forward(&requests[index], &requests[reader]) {
                        continue;
                    }
                    #[cfg(test)]
                    EXPORT_WORK.set((EXPORT_WORK.get().0, EXPORT_WORK.get().1 + 1));
                    let turn = round + usize::from(reader <= index);
                    direct
                        .entry((turn, reader))
                        .or_default()
                        .push((names, target.clone()));
                }
                self.found.push((index, names, target));
            }
        }
        Some(())
    }

    fn publish(
        self,
        requests: &[Requested<'_>],
        prepared: &mut super::PreparedModule,
        work: &mut usize,
    ) {
        let mut paths = ExportPaths::default();
        for (index, names, target) in self.found {
            let (request, identity, file, _, _) = &requests[index];
            // Charge the same prefix of the bindings as a lookup in source order.
            if let Some(path) = requested_path(&request.0, &request.1.3) {
                let (_, read) = paths.first(&prepared.exports, &path);
                *work = work.saturating_add(read);
            }
            let alias = if self.occupied[identity].items == names {
                identity.clone()
            } else if let Some(alias) = names.separate(identity) {
                alias
            } else {
                continue;
            };
            if let Some(range) = request.1.4 {
                let Some(visibility) = macros::text_range(file.source, range) else {
                    continue;
                };
                prepared
                    .alias_visibilities
                    .insert(alias.clone(), visibility.to_owned());
            }
            prepared
                .exports
                .push(export_binding(request, alias, target));
        }
    }
}

/// A second use cannot make a restricted binding more visible.
fn can_forward(from: &Requested<'_>, to: &Requested<'_>) -> bool {
    let ((module, (_, _, _, _, restriction)), _, source, ..) = from;
    let Some(range) = restriction else {
        return true;
    };
    let Some(declared) = macros::text_range(source.source, *range) else {
        return false;
    };
    let ((namespace, (_, _, _, _, visibility)), _, file, ..) = to;
    let written = visibility.and_then(|range| macros::text_range(file.source, range));
    reexport_allowed(Some(declared), module, namespace, written)
}

/// Whether the first name of `target` names a declaration or a re-export of the module at
/// `namespace`, or cannot be told to name none.
fn local_export_head(
    input: &ModulePlacementInput<'_>,
    (namespace, target): (&[String], &[String]),
    completed: &BTreeMap<SymbolAddress, LocalBindings>,
    declarations: &mut LocalDeclarations<'_, '_, '_>,
    work: &mut usize,
) -> bool {
    let Some(identity) = target
        .first()
        .and_then(|name| export_identity(input, namespace, name))
    else {
        return true;
    };
    completed.contains_key(&identity) || declarations.declares(&identity, work) != Some(false)
}

fn export_identity(
    input: &ModulePlacementInput<'_>,
    namespace: &[String],
    name: &str,
) -> Option<SymbolAddress> {
    let path = SymbolPath::declaration(namespace.to_vec(), vec![name.to_owned()]);
    crate::PackageAnalyzer::symbol_address(
        &(input.namespace().clone()),
        &ShippedLanguage::Rust.language(),
        &path,
    )
    .ok()
}

/// A re-export request with the address it gives its name, its file, and whether the
/// configuration admits its item, and whether it came from a glob.
type Requested<'input> = (
    (Vec<String>, macros::Export),
    SymbolAddress,
    &'input super::SelectedFile<'input>,
    Option<bool>,
    bool,
);

fn external_target(
    input: &ModulePlacementInput<'_>,
    path: &[String],
    work: &mut usize,
) -> Option<ExportTarget> {
    let mut found = None;
    for dependency in input.dependencies() {
        *work = work.checked_add(1)?;
        let Some((identity, declaration, unit)) = dependency.target(
            path,
            &ShippedLanguage::Rust.language(),
            crate::input::DependencyUse::Import,
            work,
        ) else {
            continue;
        };
        let name = SymbolAddress::parse(identity.as_str())
            .ok()?
            .qualified_path()
            .last()?
            .clone();
        if found
            .replace((
                identity,
                unit.path.0.clone(),
                name,
                dependency.publication().namespace.address_namespace(),
                0,
            ))
            .is_some()
            || declaration.unit != unit.unit
        {
            return None;
        }
    }
    found
}

/// The crate-local path a `use` target names from the module at
/// `namespace`: `crate::`, `self::`, and `super::` read as written, and a
/// path starting at any other name starts in the current module, where a
/// child module or an item of that name resolves it before an external
/// crate does.
fn requested_path(namespace: &[String], target: &[String]) -> Option<Vec<String>> {
    let (head, tail) = target.split_first()?;
    let (mut path, mut remaining) = match RustKeyword::parse(head) {
        Some(RustKeyword::Crate) => (vec![namespace.first()?.clone()], tail),
        Some(RustKeyword::SelfValue) => (namespace.to_vec(), tail),
        _ => (namespace.to_vec(), target),
    };
    while let Some((head, tail)) = remaining.split_first() {
        if !RustKeyword::Super.matches(head) {
            break;
        }
        path.pop()?;
        if path.is_empty() {
            return None;
        }
        remaining = tail;
    }
    for segment in remaining {
        path.push(source_identifier(segment)?);
    }
    Some(path)
}

/// Whether a `use` target starts with a path keyword, which never names an
/// external crate.
fn is_path_keyword(target: &[String]) -> bool {
    target.first().is_some_and(|head| {
        matches!(
            RustKeyword::parse(head),
            Some(RustKeyword::Crate | RustKeyword::SelfValue | RustKeyword::Super)
        )
    })
}

/// The visible, active declarations of a name, with their physical ordinals.
fn local_targets(
    input: &ModulePlacementInput<'_>,
    declarations: &mut LocalDeclarations<'_, '_, '_>,
    modules: &Modules<'_, '_>,
    (path, namespace, visibility): (&[String], &[String], Option<&str>),
    work: &mut usize,
) -> Vec<(Bindings, ExportTarget)> {
    let Some((_, module)) = path.split_last() else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    let Some(found) = declarations.named(path, work) else {
        return targets;
    };
    for (file, symbol, identity) in found {
        if LocalDeclarations::charge(work, 1).is_none() {
            return Vec::new();
        }
        if modules.item(file, symbol) == Some(true)
            && reexport_allowed(symbol.visibility.as_deref(), module, namespace, visibility)
            && macros::text_range(file.source, symbol.range).is_some()
        {
            targets.push((
                Bindings::of(symbol, file.source),
                (
                    identity.clone(),
                    file.path.as_str().to_owned(),
                    symbol.qualified_name.clone(),
                    input.namespace().address_namespace(),
                    symbol.declaration_ordinal,
                ),
            ));
        }
    }
    targets
}

/// Whether a re-export written in `namespace` at `reexport` (`None` for `pub`) may name an
/// item of `module` declared at `declared`: the re-exporting module sees the item, and the
/// re-export is visible nowhere the item is not. A public item allows every re-export.
fn reexport_allowed(
    declared: Option<&str>,
    module: &[String],
    namespace: &[String],
    reexport: Option<&str>,
) -> bool {
    if declared == Some(RustKeyword::PUB) {
        return true;
    }
    let Some(reexport) = reexport else {
        return false;
    };
    let (Some(item), Some(written)) = (
        visible_within(declared, module),
        visible_within(Some(reexport), namespace),
    ) else {
        return false;
    };
    namespace.starts_with(&item) && written.starts_with(&item)
}

/// The module whose descendants see an item of `module` declared at `visibility`.
fn visible_within(visibility: Option<&str>, module: &[String]) -> Option<Vec<String>> {
    let spelled = visibility.map(|visibility| {
        visibility
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>()
    });
    // An item without a visibility modifier is visible as if it were `pub(self)`.
    let spelled = spelled.as_deref().unwrap_or(RustKeyword::PubSelf.as_str());
    match spelled {
        _ if RustKeyword::PubSelf.matches(spelled) => Some(module.to_vec()),
        _ if RustKeyword::PubCrate.matches(spelled) => Some(vec![module.first()?.clone()]),
        _ if RustKeyword::PubSuper.matches(spelled) => Some(module.split_last()?.1.to_vec()),
        _ => {
            // Whitespace is gone from the spelling, so the prefix drops its trailing space.
            let path = spelled
                .strip_prefix(RustKeyword::PubIn.as_str().trim_end())?
                .strip_suffix(')')?;
            let segments = path.split("::").map(str::to_owned).collect::<Vec<_>>();
            let resolved = requested_path(module, &segments)?;
            // The path names an ancestor of the item's module, or the module itself.
            module.starts_with(&resolved).then_some(resolved)
        }
    }
}

#[cfg(test)]
mod tests;

/// The files of the modules each file declares, by the declaring file, with the path of the
/// module below it.
type ModuleFiles = BTreeMap<String, Vec<(String, Vec<String>)>>;

pub(super) fn module_source_paths(
    input: &ModulePlacementInput<'_>,
    documents: &[&crate::IndexedFile],
    (contains, names): (&dyn Fn(&str) -> bool, &crate::FolderNames<'_>),
    (selected, requested): (
        &std::collections::BTreeSet<ProjectPath>,
        crate::RequestedSources,
    ),
    files_max: usize,
) -> Result<std::collections::BTreeSet<ProjectPath>, rift_error::RiftError> {
    let mut paths = std::collections::BTreeSet::new();
    let reaches = |path: &str, directory: &str| {
        selected.iter().any(|selected| {
            selected.as_str() == path
                || directory.is_empty()
                || selected
                    .as_str()
                    .strip_prefix(directory)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
    };
    let mut insert = |path: String| -> Result<(), rift_error::RiftError> {
        let Ok(path) = ProjectPath::new(path) else {
            return Ok(());
        };
        if !paths.contains(&path) && paths.len() >= files_max {
            return rift_error::errors::analysis::package_input_too_many_files()
                .field("package_files_max")
                .bound(u64::try_from(files_max).unwrap_or(u64::MAX))
                .observed(u64::try_from(paths.len().saturating_add(1)).unwrap_or(u64::MAX))
                .fail();
        }
        paths.insert(path);
        Ok(())
    };
    let metadata_changed = names_cargo_manifest(input, selected);
    let owns = |folder: &str| metadata_changed || reaches("", folder);
    let mut roots = library_roots(input, contains);
    roots.extend(target_roots(input, (contains, names), &owns)?);
    let configurations = configuration::Configurations::new(input);
    let root_paths = roots
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let mut affected = selected
        .iter()
        .map(|path| path.as_str().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    for (path, _) in &roots {
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        if reaches(path, directory) || metadata_changed {
            insert(path.clone())?;
        }
        if metadata_changed {
            affected.insert(path.clone());
        }
    }
    let mut children = ModuleFiles::new();
    let declared = declared_modules(documents, &root_paths, |document, directory| {
        let configuration = configurations.file(document.path().as_str());
        let file = selected_file(document);
        module_paths(&file, directory, contains, input.syntax(), &configuration)
    });
    for (declaring, (child, local, _)) in declared {
        children
            .entry(declaring.to_owned())
            .or_default()
            .push((child.path.clone(), local));
        if reaches(&child.path, child.directory()) {
            insert(child.path)?;
        }
    }
    let mut pending = affected.iter().cloned().collect::<Vec<_>>();
    while let Some(parent) = pending.pop() {
        for (path, _) in children.get(&parent).into_iter().flatten() {
            if affected.insert(path.clone()) {
                pending.push(path.clone());
            }
            insert(path.clone())?;
        }
    }
    // A changed manifest asked for every module file above, the files of the types among them.
    if requested == crate::RequestedSources::ModulesAndTypes && !metadata_changed {
        let sources = type_sources(input, documents, &affected, (&configurations, children));
        paths.extend(sources);
    }
    Ok(paths)
}

/// The child modules `read` finds in each Rust file of `documents`, by the declaring file. A
/// file a `#[path]` attribute of another one names is read in its own folder too, so no file
/// is read more than twice.
fn declared_modules<'documents>(
    documents: &[&'documents crate::IndexedFile],
    roots: &std::collections::BTreeSet<&str>,
    read: impl Fn(&crate::IndexedFile, &str) -> Vec<ChildModulePath>,
) -> Vec<(&'documents str, ChildModulePath)> {
    let rust = documents.iter().copied().filter(|document| {
        ShippedLanguage::of(document.syntax().language()) == Some(ShippedLanguage::Rust)
    });
    let mut pending = rust
        .map(|document| {
            let path = document.path().as_str();
            let directory = if roots.contains(path) {
                folder(path)
            } else {
                macros::child_directory(path)
            };
            (document, directory)
        })
        .collect::<Vec<_>>();
    let by_path = std::cell::OnceCell::new();
    let mut beside = std::collections::BTreeSet::new();
    let mut below = std::collections::BTreeSet::new();
    let mut declared = Vec::new();
    while let Some((document, directory)) = pending.pop() {
        for child in read(document, directory) {
            let path = child.0.path.as_str();
            let is_read = if child.0.written {
                roots.contains(path) || beside.contains(path)
            } else {
                !roots.contains(path) || below.contains(path)
            };
            let named = (!is_read).then(|| {
                let by_path = by_path.get_or_init(|| {
                    let paths = documents.iter().map(|file| (file.path().as_str(), *file));
                    paths.collect::<BTreeMap<_, _>>()
                });
                by_path.get(path).copied()
            });
            if let Some(named) = named.flatten() {
                let path = named.path().as_str();
                let directory = if child.0.written {
                    beside.insert(path);
                    folder(path)
                } else {
                    below.insert(path);
                    macros::child_directory(path)
                };
                let initial = if roots.contains(path) {
                    folder(path)
                } else {
                    macros::child_directory(path)
                };
                if directory != initial {
                    pending.push((named, directory));
                }
            }
            declared.push((document.path().as_str(), child));
        }
    }
    declared
}

/// Whether one of the `selected` files is a Cargo manifest of `input`.
fn names_cargo_manifest(
    input: &ModulePlacementInput<'_>,
    selected: &std::collections::BTreeSet<ProjectPath>,
) -> bool {
    let mut sources = input.files().iter().chain(input.context_sources());
    sources.any(|metadata| {
        selected.contains(metadata.path())
            && metadata.path().as_str().rsplit('/').next() == Some("Cargo.toml")
    })
}

/// The files beside `documents` that place the implementations of the `affected` ones at the
/// types they name. The module files below a selected file are affected too: they are compared
/// with it.
///
/// `missing` comes with every module file the documents declare. The modules are placed only
/// when `documents` lacks one of them that is not affected, since those are asked for anyway,
/// and an affected file holds an implementation.
fn type_sources(
    input: &ModulePlacementInput<'_>,
    documents: &[&crate::IndexedFile],
    affected: &std::collections::BTreeSet<String>,
    (configurations, mut missing): (&configuration::Configurations<'_>, ModuleFiles),
) -> Vec<ProjectPath> {
    let files = documents
        .iter()
        .map(|document| selected_file(document))
        .collect::<Vec<_>>();
    let held = files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    missing.retain(|_, children| {
        children.retain(|(path, _)| !held.contains(path.as_str()) && !affected.contains(path));
        !children.is_empty()
    });
    if missing.is_empty() {
        return Vec::new();
    }
    let asked = files
        .iter()
        .filter(|file| {
            let mut symbols = file.syntax.symbols().iter();
            affected.contains(file.path.as_str())
                && symbols.any(|symbol| RustSymbolKind::Impl.matches(symbol.kind))
        })
        .map(|file| file.path.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if asked.is_empty() {
        return Vec::new();
    }
    let prepared = prepare(input, &files);
    implementations::type_sources((&files, &asked), &prepared, configurations, &missing)
        .into_iter()
        .filter_map(|path| ProjectPath::new(path).ok())
        .collect()
}

/// One indexed document as module placement reads it.
fn selected_file(document: &crate::IndexedFile) -> super::SelectedFile<'_> {
    super::SelectedFile {
        path: document.path(),
        source: document.source(),
        syntax: document.syntax(),
        identity: document.file_key().clone(),
    }
}
