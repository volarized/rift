//! Ordinary reexports retain the scope where their use declaration was authored.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolAddress;
use rift_syntax::{ByteRange, RustKeyword, StaticRustUse};

use super::{
    file_rows::strings,
    local_declarations::{Bindings, LocalDeclarations},
    macros,
    module_scope::{ModuleScope, import_segments},
    requested_path,
};
use crate::analyzer::module::SelectedFile;

type Request = (Vec<String>, macros::Export);

#[derive(Clone, Debug)]
pub(super) struct Glob {
    namespace: Vec<String>,
    file: ProjectPath,
    range: ByteRange,
    target: Vec<String>,
    visibility: Option<ByteRange>,
}

/// Public glob imports, and the names private imports bind in the modules those globs
/// write: an explicit import shadows a glob member of the same name.
#[derive(Default)]
pub(super) struct Globs {
    members: Vec<Glob>,
    shadows: BTreeSet<Shadow>,
}

/// The public imports of one file, and the names its private ones bind beside its globs.
#[derive(Debug, Default)]
pub(super) struct Imports {
    pub(super) requested: Vec<Request>,
    globs: Vec<Glob>,
    shadows: BTreeSet<Shadow>,
}

impl Imports {
    pub(super) fn heap_bytes(&self) -> usize {
        let requested = self
            .requested
            .iter()
            .map(|(module, (_, _, name, target, _))| {
                strings(module.iter().chain(target)) + name.len() + size_of::<Request>()
            });
        let globs = self
            .globs
            .iter()
            .map(|glob| strings(glob.namespace.iter().chain(&glob.target)) + size_of::<Glob>());
        let shadows = self.shadows.iter().map(|(module, name, target)| {
            strings(module.iter().chain(target)) + name.len() + size_of::<Shadow>()
        });
        requested
            .chain(globs)
            .chain(shadows)
            .fold(0, usize::saturating_add)
    }
}

/// The module, bound name and path of a private import beside a glob.
pub(super) type Shadow = (Vec<String>, String, Vec<String>);

impl Globs {
    pub(super) const fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// The public glob imports held.
    pub(super) const fn members(&self) -> usize {
        self.members.len()
    }

    /// Adds the glob imports of a file. `shadowed` hears each name a private import binds
    /// that was not held.
    pub(super) fn join(&mut self, imports: &Imports, mut shadowed: impl FnMut(&Shadow)) {
        self.members.extend(imports.globs.iter().cloned());
        for shadow in &imports.shadows {
            if !self.shadows.contains(shadow) {
                shadowed(shadow);
                self.shadows.insert(shadow.clone());
            }
        }
    }

    /// Takes back the public glob imports added past the first `members`.
    pub(super) fn truncate(&mut self, members: usize) {
        self.members.truncate(members);
    }

    /// Takes back the name a private import binds.
    pub(super) fn forget(&mut self, shadow: &Shadow) {
        self.shadows.remove(shadow);
    }

    /// The entries held.
    #[cfg(test)]
    pub(super) fn entries(&self) -> usize {
        self.members.len() + self.shadows.len()
    }
}

/// Ordinary imports use the same authored module scopes as declarations.
pub(super) fn imports(
    file: &SelectedFile<'_>,
    namespace: &[String],
    anchors: &BTreeMap<String, SymbolAddress>,
    configuration: &super::configuration::Configuration<'_>,
) -> Imports {
    let mut imports = Imports::default();
    let Some(facts) = file.syntax.static_facts() else {
        return imports;
    };
    let Some(scopes) = file.syntax.scope() else {
        return imports;
    };
    let module_scope = ModuleScope::new(file, namespace, anchors);
    // Items in a module scope that a macro can replace; blocks never hold a module's use. An
    // attribute that expands to nothing, like `deprecated`, `expect`, `rustfmt::skip` or a
    // conditional `doc`, leaves the item as written. A `cfg` it holds decides the item later.
    let barriers = facts
        .rust_macro_barriers()
        .iter()
        .filter(|barrier| {
            barrier.expands
                || barrier
                    .prelude
                    .intersects(rift_syntax::RustPreludeMacros::ALL)
        })
        .filter(|barrier| module_scope.module_of(barrier.scope).is_some())
        .map(|barrier| barrier.item)
        .collect::<Vec<_>>();
    let items = scopes
        .iter()
        .filter_map(|(scope, children)| Some((*scope, children.as_deref()?)))
        .collect::<BTreeMap<_, _>>();
    // Only imports that can bind a name take precedence over a glob.
    let inactive = |imported: &StaticRustUse| {
        configuration.admitted(file.syntax, file.source, imported.range) == Some(false)
    };
    let mut glob_modules = BTreeSet::new();
    for imported in facts.rust_uses() {
        let Some(visibility) = imported.visibility else {
            continue;
        };
        let Some(module) = module_scope.module_of(imported.scope) else {
            continue;
        };
        let Some(range) = written_item(&barriers, items.get(&imported.scope), imported) else {
            continue;
        };
        if inactive(imported) {
            continue;
        }
        let Some(target) = import_segments(file, &imported.path) else {
            continue;
        };
        let target = target.segments;
        let restriction = macros::text_range(file.source, visibility)
            .filter(|text| !RustKeyword::Pub.matches(text))
            .map(|_| visibility);
        if imported.glob {
            glob_modules.insert(imported.scope);
            imports.globs.push(Glob {
                namespace: module.to_vec(),
                file: file.path.clone(),
                range: *range,
                target,
                visibility: restriction,
            });
        } else if let Some(name) = module_scope.name(file.source, imported) {
            if RustKeyword::Placeholder.matches(&name) {
                continue;
            }
            imports.requested.push((
                module.to_vec(),
                (file.path.clone(), *range, name, target, restriction),
            ));
        }
    }
    // A module's private imports live in the file that writes its globs.
    for imported in facts.rust_uses() {
        if imported.visibility.is_some()
            || imported.glob
            || !glob_modules.contains(&imported.scope)
            || inactive(imported)
        {
            continue;
        }
        if let (Some(module), Some(name)) = (
            module_scope.module_of(imported.scope),
            module_scope.name(file.source, imported),
        ) {
            let target = import_segments(file, &imported.path)
                .map(|path| path.segments)
                .unwrap_or_default();
            imports.shadows.insert((module.to_vec(), name, target));
        }
    }
    imports
}

/// The module item that writes `imported`, unless macro expansion may change it.
fn written_item<'a>(
    barriers: &[ByteRange],
    children: Option<&&'a [ByteRange]>,
    imported: &StaticRustUse,
) -> Option<&'a ByteRange> {
    let (start, end) = (imported.visibility?.start, imported.range.end);
    if barriers
        .iter()
        .any(|barrier| barrier.start <= imported.range.start && end <= barrier.end)
    {
        return None;
    }
    // Items are source-ordered siblings: the first ending at or after the leaf holds it.
    let children = *children?;
    children
        .get(children.partition_point(|range| range.end < end))
        .filter(|range| range.start <= start)
}

/// Reserve the request, its conflict and wake-up entries, and the binding
/// before allocating any of their owned paths. Trees and growing vectors
/// can hold spare slots alongside the occupied ones.
fn reserve(
    scratch: &mut crate::resolution_budget::Scratch,
    namespace: &[String],
    path: &ProjectPath,
    name: &str,
    target: &[String],
) -> Option<()> {
    let text = strings(namespace.iter().chain(target))
        .saturating_add(path.as_str().len())
        .saturating_add(name.len());
    let row = size_of::<super::Requested<'_>>()
        + size_of::<super::super::ExportBinding>()
        + size_of::<Shadow>();
    scratch.reserve(
        row.saturating_mul(3)
            .saturating_add(text.saturating_mul(12)),
        path.as_str(),
        name,
    )
}

type NamedImports<'a> = BTreeMap<(&'a [String], &'a str), Option<&'a [String]>>;

fn named_imports<'a>(globs: &'a Globs, requests: &'a [Request]) -> NamedImports<'a> {
    let mut imports = NamedImports::new();
    let private = globs
        .shadows
        .iter()
        .map(|(module, name, target)| (module, name, target));
    let public = requests
        .iter()
        .map(|(module, (_, _, name, target, _))| (module, name, target));
    for (module, name, target) in private.chain(public) {
        imports
            .entry((module, name))
            .and_modify(|held| *held = None)
            .or_insert(Some(target));
    }
    imports
}

/// A named import excludes a glob member only in a namespace it binds.
/// An unknown target cannot prove that the names are independent.
fn disjoint(
    declarations: &mut LocalDeclarations<'_, '_, '_>,
    from: (&[String], &[String]),
    member: (&[String], &str),
    work: &mut usize,
) -> Option<()> {
    let source = requested_path(from.0, from.1)?;
    let mut other = member.0.to_vec();
    other.push(member.1.to_owned());
    let mut names = Bindings::default();
    for path in [source, other] {
        let found = declarations.named(&path, work)?;
        if found.is_empty()
            || found
                .into_iter()
                .any(|(file, symbol, _)| !names.insert(Bindings::of(symbol, file.source)))
        {
            return None;
        }
    }
    Some(())
}

fn initial_names(
    requested: &[Request],
    scratch: &mut crate::resolution_budget::Scratch,
) -> Option<BTreeMap<Vec<String>, BTreeSet<String>>> {
    let mut gained = BTreeMap::<Vec<String>, BTreeSet<String>>::new();
    for (module, (path, _, name, _, _)) in requested {
        scratch.reserve(
            strings(module) + name.len() + 3 * size_of::<Shadow>(),
            path.as_str(),
            name,
        )?;
        gained
            .entry(module.clone())
            .or_default()
            .insert(name.clone());
    }
    Some(gained)
}

/// Expand local globs into ordinary requests so visibility, admission and ambiguity
/// checks remain identical for explicit and glob reexports.
#[rift_tracing::timed("analysis.rust_expand_globs", component = "analysis")]
pub(super) fn expand(
    globs: &Globs,
    declarations: &mut LocalDeclarations<'_, '_, '_>,
    requested: &[Request],
    scratch: &mut crate::resolution_budget::Scratch,
    mut emit: impl FnMut(&Request, bool, bool),
    work: &mut usize,
) -> Option<()> {
    for request in requested {
        let (namespace, (path, _, name, target, _)) = request;
        scratch.ready()?;
        let fits = reserve(scratch, namespace, path, name, target).is_some();
        emit(request, fits, false);
    }
    if globs.is_empty() {
        return Some(());
    }
    // A glob is a question about a complete set. Never let a prefix
    // establish a unique export when its other source was unread.
    let mut expanded = Vec::new();
    for glob in &globs.members {
        scratch.reserve(
            strings(glob.namespace.iter().chain(&glob.target)) + 3 * size_of::<Glob>(),
            glob.file.as_str(),
            "*",
        )?;
    }
    let explicit = named_imports(globs, requested);
    // The names each module gained since its globs were visited last.
    let mut gained = initial_names(requested, scratch)?;
    let targets = globs
        .members
        .iter()
        .map(|glob| requested_path(&glob.namespace, &glob.target))
        .collect::<Vec<_>>();
    let mut naming = BTreeMap::<&[String], Vec<usize>>::new();
    for (index, target) in targets.iter().enumerate() {
        if let Some(target) = target {
            naming.entry(target).or_default().push(index);
        }
    }
    // Every glob takes the declarations of its module once. After that only a module that
    // gained a name has something new for the globs that name it, and each glob takes a
    // name once, so a cycle of globs ends.
    let mut visited = naming.values().flatten().copied().collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    let mut first = true;
    while !visited.is_empty() {
        let mut added = BTreeMap::<Vec<String>, BTreeSet<String>>::new();
        for index in visited {
            let (Some(glob), Some(Some(module))) = (globs.members.get(index), targets.get(index))
            else {
                continue;
            };
            let gained = gained.get(module);
            LocalDeclarations::charge(work, gained.map_or(0, BTreeSet::len).checked_add(1)?)?;
            let mut batch = crate::resolution_budget::Scratch::new();
            let mut names = if first {
                declarations.members(module, &glob.namespace, work, &mut batch)?
            } else {
                BTreeSet::new()
            };
            for name in gained.into_iter().flatten() {
                batch.reserve(
                    3 * size_of::<String>() + name.len(),
                    glob.file.as_str(),
                    name,
                )?;
                names.insert(name.clone());
            }
            for name in names {
                scratch.ready()?;
                if seen.contains(&(index, name.clone())) {
                    continue;
                }
                let key = (glob.namespace.as_slice(), name.as_str());
                if let Some(target) = explicit.get(&key)
                    && target
                        .and_then(|path| {
                            disjoint(declarations, (key.0, path), (module, &name), work)
                        })
                        .is_none()
                {
                    continue;
                }
                reserve(scratch, &glob.namespace, &glob.file, &name, &glob.target)?;
                seen.insert((index, name.clone()));
                let mut target = glob.target.clone();
                target.push(name.clone());
                added
                    .entry(glob.namespace.clone())
                    .or_default()
                    .insert(name.clone());
                expanded.push((
                    glob.namespace.clone(),
                    (glob.file.clone(), glob.range, name, target, glob.visibility),
                ));
            }
        }
        visited = added
            .keys()
            .filter_map(|module| naming.get(module.as_slice()))
            .flatten()
            .copied()
            .collect();
        gained = added;
        first = false;
    }
    for request in &expanded {
        emit(request, true, true);
    }
    Some(())
}

/// Qualifies literal macro exports at the file module where they were requested.
pub(super) fn qualify(
    namespace: &[String],
    exports: &[macros::Export],
) -> impl Iterator<Item = Request> {
    exports
        .iter()
        .map(|export| (namespace.to_vec(), export.clone()))
}
