//! Multiple logical module owners backed by the same authored Rust source file.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::SymbolAddress;
use rift_syntax::{ByteRange, RustModulePath};

use super::{ChildModulePath, file_prelude, macros, module_identity, source_is_valid};
use crate::ModulePlacementInput;
use crate::analyzer::module::SelectedFile;

type RouteKey = (String, Vec<String>);
type Route = (String, ByteRange, macros::Scope);
type Inventory<'a> = BTreeMap<&'a str, &'a SelectedFile<'a>>;

/// One logical module projection of a single checked physical source.
#[derive(Clone, Debug)]
pub(crate) struct SharedRustModule {
    module: SymbolAddress,
    provider_suffix: String,
    anchors: BTreeMap<String, SymbolAddress>,
}

impl SharedRustModule {
    /// The module this placement gives its file.
    pub(super) fn module(&self) -> &SymbolAddress {
        &self.module
    }

    #[cfg(test)]
    pub(super) fn anchors(&self) -> &BTreeMap<String, SymbolAddress> {
        &self.anchors
    }

    pub(crate) fn placement(
        self,
        original: &rift_syntax::DocumentPlacement,
    ) -> rift_syntax::DocumentPlacement {
        let provider_path = format!("{}/{}", original.identity_path(), self.provider_suffix);
        rift_syntax::DocumentPlacement::new(
            original.origin().clone(),
            original.unit().clone(),
            provider_path,
        )
        .with_identity_anchors(self.anchors)
        .with_module(Some(self.module))
    }
}

/// The module paths the walk of one target root holds each file at. Cargo compiles each
/// target as its own crate, so module cycles are judged inside one walk; a library and
/// the binary named after its package walk apart.
pub(super) struct Reach {
    held: BTreeMap<String, BTreeSet<Vec<String>>>,
    /// Whether the walk already left a module path out for the spent work of its inventory.
    spent: bool,
}

/// Module files the walks of every inventory may take from their queues.
const WALK_STEPS_BASE: usize = 32_768;
/// Module files the walks of an inventory may take more for each of its files.
const WALK_STEPS_PER_FILE: usize = 64;

/// The module files the walks of one inventory take from their queues, counted together:
/// the read of each target root, every target walk and every pass of the module walk
/// add their steps here. A file takes one step for each module path a walk reaches it
/// at, so includes repeated at several levels multiply the steps, and diamonds of
/// includes double them at each level. The limit bounds that work, not what Cargo
/// builds: it grows with the inventory alone, so module trees that repeat a few files at
/// several levels stay within it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Work {
    steps: usize,
    /// Steps the walks may take before the work is spent.
    max: usize,
    /// Steps the closing pass may take more.
    closing_steps: usize,
    closing: bool,
}

impl Work {
    /// The work of the walks over an inventory of `files` files, none of it spent.
    pub(super) fn of(files: usize) -> Self {
        let max = WALK_STEPS_BASE.saturating_add(files.saturating_mul(WALK_STEPS_PER_FILE));
        Self {
            steps: 0,
            max,
            closing_steps: max,
            closing: false,
        }
    }

    /// Counts one module file a walk took from its queue.
    pub(super) fn step(&mut self) {
        self.steps = self.steps.saturating_add(1);
    }

    /// The module files the walks took from their queues.
    pub(super) fn steps(&self) -> usize {
        self.steps
    }

    /// The steps the walks may take before the work is spent.
    #[cfg(test)]
    pub(super) fn steps_max(&self) -> usize {
        self.max
    }

    /// Whether the walks took every step they may take.
    pub(super) fn spent(&self) -> bool {
        self.steps >= self.max
    }

    /// Whether the closing pass runs: the one pass that follows spent work.
    pub(super) fn closing(&self) -> bool {
        self.closing
    }

    /// Opens the closing pass with the steps it may take. It is the last pass, so the
    /// steps of every pass stay below twice the limit of the inventory, beside the steps
    /// a library takes for the files it places once.
    pub(super) fn close(&mut self) {
        self.closing = true;
        self.max = self
            .max
            .saturating_add(std::mem::take(&mut self.closing_steps));
    }
}

/// Whether a walk took a module path it reached.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reached {
    /// The walk holds the module path.
    Held,
    /// The module path is the first one the walk reached past the spent work.
    Past,
    /// The walk left out a module path before this one.
    PastAgain,
}

impl Reach {
    /// A walk that holds nothing.
    pub(super) fn new() -> Self {
        Self {
            held: BTreeMap::new(),
            spent: false,
        }
    }

    /// Records that the walk holds `path` at module `namespace`, as it holds its root.
    /// Answers whether the walk did not hold it there before.
    pub(super) fn hold(&mut self, path: &str, namespace: &[String]) -> bool {
        self.held
            .entry(path.to_owned())
            .or_default()
            .insert(namespace.to_vec())
    }

    /// Takes back that the walk holds `path` at module `namespace`.
    fn release(&mut self, path: &str, namespace: &[String]) {
        if let Some(held) = self.held.get_mut(path) {
            held.remove(namespace);
            if held.is_empty() {
                self.held.remove(path);
            }
        }
    }

    /// Whether the walk holds `path` at module `namespace`.
    pub(super) fn holds(&self, path: &str, namespace: &[String]) -> bool {
        self.held
            .get(path)
            .is_some_and(|held| held.contains(namespace))
    }

    /// Whether `namespace` lies below a module path the walk holds `path` at: a module
    /// cycle through `#[path]` or `mod` declarations, which rustc refuses as circular
    /// modules.
    pub(super) fn cycles(&self, path: &str, namespace: &[String]) -> bool {
        // Only the module paths above `namespace` can answer, and it has few. The walk may
        // hold the file at thousands.
        self.held
            .get(path)
            .is_some_and(|held| (0..namespace.len()).any(|end| held.contains(&namespace[..end])))
    }

    /// Every module path the walk holds each file at.
    pub(super) fn into_held(self) -> BTreeMap<String, BTreeSet<Vec<String>>> {
        self.held
    }

    /// Records that the walk reaches `path` at module `namespace`, unless the work of
    /// the inventory is `spent` and the walk holds the file at another module path
    /// already: the walk does not hold that repeated one. A module tree that places
    /// each file once keeps every file whatever work is spent.
    fn reach(&mut self, path: &str, namespace: &[String], spent: bool) -> Reached {
        let first = self.held.get(path).is_none_or(BTreeSet::is_empty);
        if first || !spent || self.holds(path, namespace) {
            self.hold(path, namespace);
            return Reached::Held;
        }
        if std::mem::replace(&mut self.spent, true) {
            Reached::PastAgain
        } else {
            Reached::Past
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Entries the journals of this thread kept, counted as each one is added.
    pub(super) static JOURNAL_ADDED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What a walk added to one part of its state for the target root it follows, oldest
/// first. The closing pass keeps these entries, so a refused module tree takes back what
/// it added and nothing else; an earlier pass keeps none. The entries grow with what the
/// walk of one target adds, never with the state the walks before it built.
pub(super) struct Journal<Added> {
    added: Option<Vec<Added>>,
}

impl<Added> Journal<Added> {
    /// A journal that keeps no entry.
    pub(super) const fn new() -> Self {
        Self { added: None }
    }

    /// Starts the entries of the next target root and drops those of the one before.
    pub(super) fn begin(&mut self) {
        self.added = Some(Vec::new());
    }

    /// Keeps the entry `added` builds, when the journal keeps entries.
    pub(super) fn add(&mut self, added: impl FnOnce() -> Added) {
        if let Some(entries) = &mut self.added {
            entries.push(added());
            #[cfg(test)]
            JOURNAL_ADDED.set(JOURNAL_ADDED.get() + 1);
        }
    }

    /// Ends the journal: what the walk added stays.
    pub(super) fn end(&mut self) {
        self.added = None;
    }

    /// Ends the journal and answers its entries, newest first.
    pub(super) fn take(&mut self) -> std::iter::Rev<std::vec::IntoIter<Added>> {
        self.added.take().unwrap_or_default().into_iter().rev()
    }
}

/// One entry the walk of a target root added to the routes.
enum RouteAdded {
    /// The first module path of a walk.
    Walk(usize),
    /// A module path a walk holds a file at.
    Held(usize, String, Vec<String>),
    /// The first module path a walk left out for the spent work.
    Spent(usize),
    Reached(RouteKey),
    Projecting(RouteKey),
    /// The first literal route of a module path.
    Literal(RouteKey),
    /// One more literal route of a module path, with what the path held before.
    Repeated(RouteKey, Option<Route>),
    Alternative(String, Vec<String>),
}

/// Direct literal declarations are the only supported authority for projecting a unit twice.
pub(super) struct Routes {
    literals: BTreeMap<RouteKey, Option<Route>>,
    alternatives: BTreeMap<String, BTreeSet<Vec<String>>>,
    /// Files with the module paths a walk projects them at beside their assigned one.
    projecting: BTreeSet<RouteKey>,
    /// Every module path each file is reached at by any walk.
    reached: BTreeSet<RouteKey>,
    /// What each target-root walk holds, by the ordinal of its root.
    walks: BTreeMap<usize, Reach>,
    journal: Journal<RouteAdded>,
}

impl Routes {
    /// Routes of walks that hold nothing.
    pub(super) fn new() -> Self {
        Self {
            literals: BTreeMap::new(),
            alternatives: BTreeMap::new(),
            projecting: BTreeSet::new(),
            reached: BTreeSet::new(),
            walks: BTreeMap::new(),
            journal: Journal::new(),
        }
    }

    /// Starts the journal of the next target root.
    pub(super) fn begin(&mut self) {
        self.journal.begin();
    }

    /// Ends the journal: the walks keep what they added.
    pub(super) fn keep(&mut self) {
        self.journal.end();
    }

    /// Takes back every entry of the journal, newest first, and answers their count.
    pub(super) fn take_back(&mut self) -> usize {
        let mut taken = 0_usize;
        for added in self.journal.take() {
            taken += 1;
            match added {
                RouteAdded::Walk(walk) => {
                    self.walks.remove(&walk);
                }
                RouteAdded::Held(walk, path, namespace) => {
                    if let Some(reach) = self.walks.get_mut(&walk) {
                        reach.release(&path, &namespace);
                    }
                }
                RouteAdded::Spent(walk) => {
                    if let Some(reach) = self.walks.get_mut(&walk) {
                        reach.spent = false;
                    }
                }
                RouteAdded::Reached(key) => {
                    self.reached.remove(&key);
                }
                RouteAdded::Projecting(key) => {
                    self.projecting.remove(&key);
                }
                RouteAdded::Literal(key) => {
                    self.literals.remove(&key);
                }
                RouteAdded::Repeated(key, previous) => {
                    self.literals.insert(key, previous);
                }
                RouteAdded::Alternative(path, namespace) => {
                    if let Some(alternatives) = self.alternatives.get_mut(&path) {
                        alternatives.remove(&namespace);
                        if alternatives.is_empty() {
                            self.alternatives.remove(&path);
                        }
                    }
                }
            }
        }
        taken
    }

    /// The entries the routes hold.
    #[cfg(test)]
    pub(super) fn entries(&self) -> usize {
        let held = |reach: &Reach| 1 + reach.held.values().map(BTreeSet::len).sum::<usize>();
        self.literals.len()
            + self.alternatives.values().map(BTreeSet::len).sum::<usize>()
            + self.projecting.len()
            + self.reached.len()
            + self.walks.values().map(held).sum::<usize>()
    }

    /// What `walk` holds.
    fn walk(&mut self, walk: usize) -> &mut Reach {
        self.walks.entry(walk).or_insert_with(|| {
            self.journal.add(|| RouteAdded::Walk(walk));
            Reach::new()
        })
    }

    /// Records that `walk` holds its root `path` at module `namespace`.
    pub(super) fn enter(&mut self, walk: usize, path: &str, namespace: &[String]) {
        if self.walk(walk).hold(path, namespace) {
            self.journal
                .add(|| RouteAdded::Held(walk, path.to_owned(), namespace.to_vec()));
        }
    }

    /// Whether `walk` reaches `path` at `namespace` below a module path it already holds
    /// the file at.
    pub(super) fn cycles(&self, walk: usize, path: &str, namespace: &[String]) -> bool {
        self.walks
            .get(&walk)
            .is_some_and(|reach| reach.cycles(path, namespace))
    }

    /// Whether `walk` holds `path` at module `namespace`.
    pub(super) fn holds(&self, walk: usize, path: &str, namespace: &[String]) -> bool {
        self.walks
            .get(&walk)
            .is_some_and(|reach| reach.holds(path, namespace))
    }

    /// Records that `walk` reaches `path` at module `namespace`, unless the work of the
    /// inventory is `spent` and the module path is a repeated one.
    pub(super) fn reach(
        &mut self,
        walk: usize,
        path: &str,
        namespace: &[String],
        spent: bool,
    ) -> Reached {
        let reach = self.walk(walk);
        let held = reach.holds(path, namespace);
        let reached = reach.reach(path, namespace, spent);
        match reached {
            Reached::Held => {
                if !held {
                    self.journal
                        .add(|| RouteAdded::Held(walk, path.to_owned(), namespace.to_vec()));
                }
                let key = (path.to_owned(), namespace.to_vec());
                if !self.reached.contains(&key) {
                    self.journal.add(|| RouteAdded::Reached(key.clone()));
                    self.reached.insert(key);
                }
            }
            Reached::Past => self.journal.add(|| RouteAdded::Spent(walk)),
            Reached::PastAgain => {}
        }
        reached
    }

    /// Whether any walk already reached `path` at module `namespace`.
    pub(super) fn reached(&self, path: &str, namespace: &[String]) -> bool {
        self.reached
            .contains(&(path.to_owned(), namespace.to_vec()))
    }

    /// Records that a walk projects `path` at module `namespace`.
    pub(super) fn project(&mut self, path: &str, namespace: &[String]) {
        let key = (path.to_owned(), namespace.to_vec());
        if !self.projecting.contains(&key) {
            self.journal.add(|| RouteAdded::Projecting(key.clone()));
            self.projecting.insert(key);
        }
    }

    /// Whether a walk projects `path` at module `namespace`.
    pub(super) fn projecting(&self, path: &str, namespace: &[String]) -> bool {
        self.projecting
            .contains(&(path.to_owned(), namespace.to_vec()))
    }

    pub(super) fn record(
        &mut self,
        file: &SelectedFile<'_>,
        module: &[String],
        ordinary: &[ChildModulePath],
        children: &[(String, Vec<String>, macros::Scope)],
    ) {
        let literal_items = file
            .syntax
            .symbols()
            .iter()
            .filter(|symbol| matches!(symbol.module_path, Some(RustModulePath::Literal { .. })))
            .map(|symbol| symbol.item_range)
            .collect::<BTreeSet<_>>();
        for (path, name, item) in ordinary {
            if name.len() != 1 || !literal_items.contains(item) {
                continue;
            }
            let Some((_, _, scope)) = children
                .iter()
                .find(|(child, local, _)| child == path && local == name)
            else {
                continue;
            };
            let logical = module.iter().chain(name).cloned().collect::<Vec<_>>();
            match self.literals.entry((path.clone(), logical)) {
                Entry::Occupied(mut literal) => {
                    let previous = literal.get_mut().take();
                    self.journal
                        .add(|| RouteAdded::Repeated(literal.key().clone(), previous));
                }
                Entry::Vacant(literal) => {
                    self.journal
                        .add(|| RouteAdded::Literal(literal.key().clone()));
                    literal.insert(Some((file.path.as_str().to_owned(), *item, scope.clone())));
                }
            }
        }
    }

    pub(super) fn record_shared(
        &mut self,
        path: &str,
        previous: &[String],
        next: &[String],
    ) -> bool {
        let former = (path.to_owned(), previous.to_vec());
        let latter = (path.to_owned(), next.to_vec());
        if self
            .literals
            .get(&former)
            .and_then(Option::as_ref)
            .is_none()
            || self
                .literals
                .get(&latter)
                .and_then(Option::as_ref)
                .is_none()
        {
            return false;
        }
        let alternatives = self.alternatives.entry(path.to_owned()).or_default();
        for (_, namespace) in [former, latter] {
            if !alternatives.contains(&namespace) {
                self.journal
                    .add(|| RouteAdded::Alternative(path.to_owned(), namespace.clone()));
                alternatives.insert(namespace);
            }
        }
        true
    }

    #[rift_tracing::timed("analysis.rust_prepare_projections", component = "analysis")]
    pub(super) fn projections(
        self,
        input: &ModulePlacementInput<'_>,
        context: (
            &Inventory<'_>,
            &super::Originals<'_>,
            &BTreeMap<String, Vec<String>>,
        ),
        (configurations, crate_preludes): (
            &super::configuration::Configurations<'_>,
            &BTreeMap<String, rift_syntax::RustPreludeMacros>,
        ),
        admitted: &BTreeMap<String, Option<bool>>,
        files: &mut super::FileProducts,
    ) -> Option<BTreeMap<String, Vec<SharedRustModule>>> {
        if self.alternatives.is_empty() {
            return Some(BTreeMap::new());
        }
        let (inventory, originals, assigned) = context;
        let mut scopes = BTreeMap::new();
        for (path, scope) in assigned {
            scopes
                .entry(scope.clone())
                .and_modify(|previous| *previous = None)
                .or_insert_with(|| Some(path.clone()));
        }
        let mut projections = BTreeMap::new();
        for (path, alternatives) in self.alternatives {
            let file = inventory.get(path.as_str())?;
            if !originals
                .get(path.as_str())
                .is_some_and(|original| original.holds(file))
                || !complete(file)
            {
                return None;
            }
            let mut placed = Vec::new();
            for scope in alternatives {
                let (parent, item, textual) = self
                    .literals
                    .get(&(path.clone(), scope.clone()))?
                    .as_ref()?;
                if scopes
                    .entry(scope.clone())
                    .or_insert_with(|| Some(path.clone()))
                    .as_deref()
                    != Some(path.as_str())
                {
                    return None;
                }
                let parent_file = inventory.get(parent.as_str())?;
                if admitted.get(parent).copied().unwrap_or(Some(true)) != Some(true)
                    || configurations.file(parent).admitted(
                        parent_file.syntax,
                        parent_file.source,
                        *item,
                    ) != Some(true)
                {
                    return None;
                }
                placed.push(project(
                    input,
                    (file, &path, &scope, textual.clone(), false),
                    (inventory, originals),
                    (configurations, crate_preludes),
                    files,
                )?);
            }
            projections.insert(path, placed);
        }
        Some(projections)
    }
}

/// The projection of `file` at module `scope` of one of its crates, with the textual macro
/// scope its declaring parent gives it. The projection keeps what the module walk keeps
/// for a file it assigns: ordinary declarations, and the items `thread_local!` and
/// verified `macro_rules!` invocations generate, which join `files`.
pub(super) fn project(
    input: &ModulePlacementInput<'_>,
    (file, path, scope, textual, library): (
        &SelectedFile<'_>,
        &str,
        &[String],
        macros::Scope,
        bool,
    ),
    (inventory, originals): (&Inventory<'_>, &super::Originals<'_>),
    (configurations, crate_preludes): (
        &super::configuration::Configurations<'_>,
        &BTreeMap<String, rift_syntax::RustPreludeMacros>,
    ),
    files: &mut super::FileProducts,
) -> Option<SharedRustModule> {
    let configuration = configurations.file(path);
    let statics =
        super::thread_locals::collect(file, &configuration, &textual, library, input.syntax());
    // Each declaration inherits its own textual scope. Reuse the primary walk for this
    // file's definitions before forming the placement's union.
    let prelude_macros = textual.prelude_macros();
    let mut admitted = BTreeSet::new();
    let (_, defined) = macros::children(
        file,
        macros::child_directory(path),
        inventory,
        originals,
        (textual, &mut admitted, &mut Vec::new(), &mut Vec::new()),
        input.syntax(),
        (library, &[], configurations),
    );
    let prelude = file_prelude(crate_preludes, scope, prelude_macros, defined);
    let (anchors, _) = super::file_declarations(
        (input, file, scope, (&admitted, prelude)),
        statics,
        &configuration,
        files,
    );
    Some(SharedRustModule {
        module: module_identity(input, scope)?,
        provider_suffix: scope.join("::"),
        anchors,
    })
}

/// Whether `file` parses whole, so each placement holds every declaration it writes.
/// Child modules take their own placements through the walk below the second route, and
/// generated module items join each placement through the module walk's collection.
fn complete(file: &SelectedFile<'_>) -> bool {
    source_is_valid(file)
        && !file.syntax.has_errors()
        && file.syntax.left_out_declaration_count() == 0
        && file.syntax.static_facts().is_some()
}
