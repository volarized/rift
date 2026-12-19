//! Multiple logical module owners backed by the same authored Rust source file.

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

/// What the walk of one target root holds of each file: the module paths it reaches the
/// file at, and the declarations that reach it. Cargo compiles each target as its own
/// crate, so module cycles and the placement budget are judged inside one walk; a library
/// and the binary named after its package walk apart.
#[derive(Default)]
pub(super) struct Reach {
    held: BTreeMap<String, BTreeSet<Vec<String>>>,
    /// The declaring file and the module name it gives, for plain `mod` items, `#[path]`
    /// items and modules a macro declares.
    declared: BTreeMap<String, BTreeSet<(String, Vec<String>)>>,
}

/// Module paths one walk may reach one file at per declaration on a chain to the file.
const PLACEMENTS_PER_ROUTE: usize = 4;

impl Reach {
    /// Records that the walk holds `path` at module `namespace`, as it holds its root.
    pub(super) fn hold(&mut self, path: &str, namespace: &[String]) {
        self.held
            .entry(path.to_owned())
            .or_default()
            .insert(namespace.to_vec());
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
        self.held.get(path).is_some_and(|held| {
            held.iter()
                .any(|module| module.len() < namespace.len() && namespace.starts_with(module))
        })
    }

    /// Every module path the walk holds each file at.
    pub(super) fn into_held(self) -> BTreeMap<String, BTreeSet<Vec<String>>> {
        self.held
    }

    /// Records the declaration in `parent` that gives `child` the module name `local`.
    pub(super) fn declare(&mut self, parent: &str, child: &str, local: &[String]) {
        self.declared
            .entry(child.to_owned())
            .or_default()
            .insert((parent.to_owned(), local.to_vec()));
    }

    /// Records that the walk reaches `path` at module `namespace`. Answers `false` once
    /// the walk reaches the file at more module paths than its budget allows: four for
    /// each declaration on a chain of declarations from the root to the file. A file
    /// several parents include keeps every module path of the modules it declares, and
    /// diamonds of includes, which double the module paths at each level, cannot grow
    /// the placements without end.
    pub(super) fn reach(&mut self, path: &str, namespace: &[String]) -> bool {
        self.hold(path, namespace);
        let held = self.held.get(path).map_or(0, BTreeSet::len);
        let direct = self.declared.get(path).map_or(0, BTreeSet::len);
        held <= direct.max(1).saturating_mul(PLACEMENTS_PER_ROUTE)
            || held <= self.routes(path).saturating_mul(PLACEMENTS_PER_ROUTE)
    }

    /// The declarations on every chain of declarations that reaches `path`: its own, and
    /// those that reach each declaring file.
    fn routes(&self, path: &str) -> usize {
        let mut routes = 0_usize;
        let mut seen = BTreeSet::from([path]);
        let mut pending = vec![path];
        while let Some(file) = pending.pop() {
            for (parent, _) in self.declared.get(file).into_iter().flatten() {
                routes += 1;
                if seen.insert(parent.as_str()) {
                    pending.push(parent.as_str());
                }
            }
        }
        routes
    }
}

/// Direct literal declarations are the only supported authority for projecting a unit twice.
#[derive(Default)]
pub(super) struct Routes {
    literals: BTreeMap<RouteKey, Option<Route>>,
    alternatives: BTreeMap<String, BTreeSet<Vec<String>>>,
    /// Files with the module paths a walk projects them at beside their assigned one.
    projecting: BTreeSet<RouteKey>,
    /// Every module path each file is reached at by any walk.
    reached: BTreeSet<RouteKey>,
    /// What each target-root walk holds, by the ordinal of its root.
    walks: BTreeMap<usize, Reach>,
}

impl Routes {
    /// Records that `walk` holds its root `path` at module `namespace`.
    pub(super) fn enter(&mut self, walk: usize, path: &str, namespace: &[String]) {
        self.walks.entry(walk).or_default().hold(path, namespace);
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

    /// Records the declarations of `parent` that reach each of `children` in `walk`.
    pub(super) fn declare(
        &mut self,
        walk: usize,
        parent: &str,
        children: &[(String, Vec<String>, macros::Scope)],
    ) {
        let reach = self.walks.entry(walk).or_default();
        for (child, local, _) in children {
            reach.declare(parent, child, local);
        }
    }

    /// Records that `walk` reaches `path` at module `namespace`, and answers whether that
    /// stays within the budget of the walk.
    pub(super) fn reach(&mut self, walk: usize, path: &str, namespace: &[String]) -> bool {
        self.reached.insert((path.to_owned(), namespace.to_vec()));
        self.walks.entry(walk).or_default().reach(path, namespace)
    }

    /// Whether any walk already reached `path` at module `namespace`.
    pub(super) fn reached(&self, path: &str, namespace: &[String]) -> bool {
        self.reached
            .contains(&(path.to_owned(), namespace.to_vec()))
    }

    /// Records that a walk projects `path` at module `namespace`.
    pub(super) fn project(&mut self, path: &str, namespace: &[String]) {
        self.projecting
            .insert((path.to_owned(), namespace.to_vec()));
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
            self.literals
                .entry((path.clone(), logical))
                .and_modify(|previous| *previous = None)
                .or_insert_with(|| Some((file.path.as_str().to_owned(), *item, scope.clone())));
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
        alternatives.insert(former.1);
        alternatives.insert(latter.1);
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
