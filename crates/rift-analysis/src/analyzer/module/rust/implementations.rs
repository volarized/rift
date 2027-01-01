//! Places implementations written outside their type's module on the type's identity.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, RustSymbolKind, StaticBindingKind, StaticFacts, SyntaxSymbol};

use super::super::{Anchors, PreparedModule, SelectedFile};
use super::{
    ModuleFiles, Modules,
    configuration::Configurations,
    file_rows::{FileAnchors, FileRows, path_key, prefixes, strings},
    macros,
    module_scope::{ModuleScope, import_segments, module_items},
    requested_path, source_identifier,
};

/// What one file declares, imports and implements, in the terms of [`path_key`].
#[derive(Debug)]
pub(super) struct FileTypes {
    /// The module of the file, its admission, and the declarations these rows were read with.
    module: Vec<String>,
    admission: super::configuration::Admission,
    anchors: FileAnchors,
    /// Its modules, the file's own first, with whether the configuration admits each.
    modules: Vec<(String, Option<bool>)>,
    /// Its type declarations that are not inactive.
    declared: Vec<DeclaredType>,
    /// Its modules with a glob import that is not inactive.
    globs: BTreeSet<String>,
    /// The paths its `use` declarations bind, with their target when it is known.
    bindings: Vec<(String, Option<Vec<String>>)>,
    written: Vec<Written>,
    pub(super) repeated: Box<[usize]>,
}

/// One type declaration of a file.
#[derive(Debug)]
struct DeclaredType {
    key: String,
    path: SymbolPath,
    /// Whether it is a struct, enum, or union.
    nominal: bool,
    admitted: bool,
}

/// An implementation name of a file whose every occurrence is an item of a module.
#[derive(Debug)]
struct Written {
    name: String,
    /// The path the file gives the name.
    path: SymbolPath,
    /// The crate path each occurrence writes its type with.
    types: Vec<Option<Vec<String>>>,
}

/// Declarations of the captured library modules that a written type path can name, each
/// path as its [`path_key`].
#[derive(Default)]
pub(super) struct Types<'rows> {
    /// Paths of the type declarations of modules that are not inactive.
    declared: BTreeMap<&'rows str, Declared<'rows>>,
    /// Paths of the modules with whether the configuration admits one declaration of each:
    /// `Some(true)` when it does, `Some(false)` when every one is inactive.
    modules: BTreeMap<&'rows str, Option<bool>>,
    /// Modules with a glob import that is not inactive.
    globs: BTreeSet<&'rows str>,
    /// What a module's `use` declarations bind; `None` when an unknown condition or a
    /// second binding of the name leaves the target open.
    bindings: BTreeMap<&'rows str, Option<&'rows [String]>>,
}

/// The type declarations of one path.
struct Declared<'rows> {
    /// Whether every one of them is a struct, enum, or union.
    nominal: bool,
    /// Whether the configuration admits one of them.
    admitted: bool,
    path: &'rows SymbolPath,
}

/// Rewrites the anchors of each implementation, and of its members, whose written type
/// names one package-local struct, enum, or union declared in another module.
///
/// An implementation keeps the identity under its own module when the type comes from a
/// glob import, a dependency, a type alias, a type parameter, or an import whose condition
/// is unknown, when two bindings compete, when an import or a glob competes with a type or a
/// module whose own condition is unknown, or when it sits in a block. The implementation's own
/// condition does not move it: an inactive one belongs to the type its imports name.
/// A written type with a leading `::` starts at the crate root only in a package of edition
/// 2015; later editions name an extern crate there, which owns no local type.
pub(super) fn place(
    selected: &[SelectedFile<'_>],
    file_modules: &BTreeMap<String, Vec<String>>,
    modules: &Modules<'_, '_>,
    configurations: &Configurations<'_>,
    anchors: &mut Anchors,
    rows: &mut FileRows<'_>,
) {
    let mut files = Vec::new();
    for file in selected {
        let path = file.path.as_str();
        if let Some(facts) = file.syntax.static_facts()
            && let Some(module) = file_modules.get(path)
            && let Some(anchors) = anchors.get(path)
            && ShippedLanguage::of(file.syntax.language()) == Some(ShippedLanguage::Rust)
        {
            let admission = modules.reached(path);
            let types = rows.types(
                path,
                |held| {
                    std::sync::Arc::ptr_eq(&held.anchors, anchors)
                        && held.admission == admission
                        && held.module == *module
                },
                || FileTypes::read((file, facts), (module, anchors), modules, configurations),
            );
            files.push((path, types));
        }
    }
    let mut types = Types::default();
    for (_, file) in &files {
        types.join(file);
    }
    for (path, file) in &files {
        let owners = file.owners(&types);
        if owners.is_empty() {
            continue;
        }
        if let Some(anchors) = anchors.get_mut(*path) {
            *anchors = rows.moved(path, &file.anchors, owners, place_file);
        }
    }
}

/// The files of `children` that can declare or import a type the implementations of the
/// `asked` files write.
///
/// `children` holds the module files the `held` ones declare and that are not among them. A
/// file named here can import the type from a next one, so a caller asks again once it
/// holds it.
pub(super) fn type_sources(
    (held, asked): (&[SelectedFile<'_>], &BTreeSet<&str>),
    prepared: &PreparedModule,
    configurations: &Configurations<'_>,
    children: &ModuleFiles,
) -> BTreeSet<String> {
    let mut missing = BTreeMap::<String, Vec<&str>>::new();
    for (parent, files) in children {
        let Some(module) = prepared.rust_modules.get(parent) else {
            continue;
        };
        for (child, local) in files {
            let mut path = module.qualified_path();
            path.extend(local.iter().filter_map(|name| source_identifier(name)));
            missing.entry(path_key(&path)).or_default().push(child);
        }
    }
    if missing.is_empty() {
        return BTreeSet::new();
    }
    let mut scoped = configurations.clone();
    scoped.primary = std::sync::Arc::clone(&prepared.rust_packages);
    let configurations = &scoped;
    let admitted = BTreeMap::new();
    let modules = Modules {
        configurations,
        admitted: &admitted,
    };
    let mut files = Vec::new();
    for file in held {
        let path = file.path.as_str();
        if let Some(facts) = file.syntax.static_facts()
            && let Some(module) = prepared.rust_modules.get(path)
            && let Some(anchors) = prepared.anchors.get(path)
        {
            let module = module.qualified_path();
            let types =
                FileTypes::read((file, facts), (&module, anchors), &modules, configurations);
            files.push((path, types));
        }
    }
    let mut types = Types::default();
    for (_, file) in &files {
        types.join(file);
    }
    let mut sources = BTreeSet::new();
    for (_, file) in files.iter().filter(|(path, _)| asked.contains(path)) {
        let written = file.written.iter().flat_map(|written| &written.types);
        for path in written.flatten().flat_map(|path| types.followed(path)) {
            for module in std::iter::once(path.as_str()).chain(prefixes(&path)) {
                let named = missing.get(module).into_iter().flatten();
                sources.extend(named.map(|source| (*source).to_owned()));
            }
        }
    }
    sources
}

/// The declarations of a file with each implementation of `owners` and its members at the
/// path of its type, and the [`path_key`] of each one that moved.
fn place_file(
    from: &FileAnchors,
    owners: &[(String, SymbolPath)],
) -> (FileAnchors, BTreeSet<String>) {
    let (mut anchors, mut paths) = (FileAnchors::clone(from), BTreeSet::new());
    for (name, owner) in owners {
        if let Some(moved) = moved_anchors(&anchors, name, owner) {
            paths.extend(
                moved
                    .iter()
                    .map(|(_, identity)| path_key(&identity.qualified_path())),
            );
            std::sync::Arc::make_mut(&mut anchors).extend(moved);
        }
    }
    (anchors, paths)
}

/// The identities of `name` and its members under `owner`, or none when one is invalid.
fn moved_anchors(
    anchors: &BTreeMap<String, SymbolAddress>,
    name: &str,
    owner: &SymbolPath,
) -> Option<Vec<(String, SymbolAddress)>> {
    let implementation = SymbolAddress::parse(anchors.get(name)?.as_str()).ok()?;
    let depth = implementation.path().declarations().len();
    let member = format!("{name}::");
    std::iter::once(name)
        .chain(
            anchors
                .range(member.clone()..)
                .map(|(key, _)| key.as_str())
                .take_while(|key| key.starts_with(&member)),
        )
        .map(|key| {
            let previous = SymbolAddress::parse(anchors.get(key)?.as_str()).ok()?;
            let mut declarations = owner.declarations().to_vec();
            declarations.extend_from_slice(previous.path().declarations().get(depth..)?);
            let identity = previous
                .with_path(&owner.with_declarations(declarations))
                .ok()?;
            Some((
                key.to_owned(),
                SymbolAddress::parse(identity.as_str()).ok()?,
            ))
        })
        .collect()
}

/// The types one file's implementations write, by implementation range.
struct WrittenOwners<'source> {
    module: &'source [String],
    /// Whether a leading `::` names the crate root, as edition 2015 reads it.
    crate_rooted_globals: bool,
    implementations: BTreeMap<ByteRange, ByteRange>,
    parameters: BTreeSet<(ByteRange, &'source str)>,
    inline_modules: BTreeSet<&'source str>,
}

impl<'source> WrittenOwners<'source> {
    fn new(
        file: &SelectedFile<'source>,
        facts: &'source StaticFacts,
        module: &'source [String],
        crate_rooted_globals: bool,
    ) -> Self {
        let mut owners = Self {
            module,
            crate_rooted_globals,
            implementations: BTreeMap::new(),
            parameters: BTreeSet::new(),
            inline_modules: BTreeSet::new(),
        };
        for implementation in facts.inherent_impls() {
            owners
                .implementations
                .insert(implementation.range, implementation.type_path);
        }
        for binding in facts.bindings() {
            if binding.kind == StaticBindingKind::RustTypeParameter
                && let Some(name) = macros::text_range(file.source, binding.name)
            {
                owners.parameters.insert((binding.scope, name));
            }
        }
        for symbol in file.syntax.symbols() {
            if RustSymbolKind::Module.matches(symbol.kind) {
                owners.inline_modules.insert(&symbol.qualified_name);
            }
        }
        owners
    }

    /// The crate path an implementation's written type spells from its module.
    fn path(
        &self,
        file: &SelectedFile<'_>,
        anchors: &BTreeMap<String, SymbolAddress>,
        symbol: &SyntaxSymbol,
    ) -> Option<Vec<String>> {
        let range = symbol.item_range;
        let written = macros::text_range(file.source, *self.implementations.get(&range)?)?;
        let mut segments = written
            .split("::")
            .map(|segment| segment.trim().to_owned())
            .collect::<Vec<_>>();
        if self
            .parameters
            .contains(&(range, segments.first()?.as_str()))
        {
            return None;
        }
        let anchored;
        let module = match symbol.container.as_deref() {
            None => self.module,
            Some(container) if self.inline_modules.contains(container) => {
                anchored = anchored_path(anchors, container)?;
                anchored.as_slice()
            }
            Some(container) if container.contains("@block") => {
                let mut local = container;
                let facts = file.syntax.static_facts()?;
                let scopes = ModuleScope::new(file, self.module, anchors);
                let mut imported_path = None;
                loop {
                    if super::is_path_keyword(&segments) || segments[0].is_empty() {
                        break;
                    }
                    let Some(block) = local.rsplit("::").next()?.strip_prefix("@block") else {
                        break;
                    };
                    let start = block.parse::<u64>().ok()?;
                    let key = format!("{local}::{}", segments[0]);
                    if file.syntax.symbols().iter().any(|candidate| {
                        candidate.qualified_name == key && RustSymbolKind::nominal(candidate.kind)
                    }) {
                        return anchored_path(anchors, &key);
                    }
                    let mut glob = false;
                    for imported in facts.rust_uses() {
                        if !matches!(imported.scope, rift_syntax::ScopeRange::Inner(scope) if scope.start == start && scope.encloses(range))
                        {
                            continue;
                        }
                        glob |= imported.glob;
                        if scopes.name(file.source, imported).as_ref() == segments.first() {
                            if imported_path.is_some() {
                                return None;
                            }
                            let mut path = import_segments(file, &imported.path)?;
                            if path.global && !self.crate_rooted_globals {
                                return None;
                            }
                            if path.global {
                                path.segments.insert(0, "crate".into());
                            }
                            path.segments.extend_from_slice(&segments[1..]);
                            imported_path = Some(path.segments);
                        }
                    }
                    if imported_path.is_some() {
                        break;
                    }
                    if glob {
                        return None;
                    }
                    let Some((parent, _)) = local.rsplit_once("::") else {
                        break;
                    };
                    local = parent;
                }
                if let Some(target) = imported_path {
                    segments = target;
                }
                let mut prefix = container;
                loop {
                    if self.inline_modules.contains(prefix) {
                        anchored = anchored_path(anchors, prefix)?;
                        break anchored.as_slice();
                    }
                    let Some((parent, _)) = prefix.rsplit_once("::") else {
                        break self.module;
                    };
                    prefix = parent;
                }
            }
            Some(_) => return None,
        };
        match segments.split_first() {
            // A leading `::` names the crate root in edition 2015 and an extern crate in
            // later editions, never a type relative to the current module.
            Some((head, tail)) if head.is_empty() => self
                .crate_rooted_globals
                .then(|| requested_path(module.get(..1)?, tail))
                .flatten(),
            _ => requested_path(module, &segments),
        }
    }
}

impl FileTypes {
    fn read(
        (file, facts): (&SelectedFile<'_>, &StaticFacts),
        (module, anchors): (&[String], &FileAnchors),
        modules: &Modules<'_, '_>,
        configurations: &Configurations<'_>,
    ) -> Self {
        let mut types = Self {
            module: module.to_vec(),
            admission: modules.reached(file.path.as_str()),
            anchors: std::sync::Arc::clone(anchors),
            modules: vec![(path_key(module), modules.file(file))],
            declared: Vec::new(),
            globs: BTreeSet::new(),
            bindings: Vec::new(),
            written: Vec::new(),
            repeated: super::namespaces::repeated(file.syntax.symbols(), anchors)
                .into_boxed_slice(),
        };
        types.declare(file, anchors, modules);
        types.import((file, facts), (module, anchors), modules);
        types.implement((file, facts), (module, anchors), configurations);
        types
    }

    /// Reads the modules and the types `file` declares.
    fn declare(
        &mut self,
        file: &SelectedFile<'_>,
        anchors: &BTreeMap<String, SymbolAddress>,
        modules: &Modules<'_, '_>,
    ) {
        let locals = file.syntax.symbols().iter().filter(|symbol| {
            RustSymbolKind::nominal(symbol.kind)
                && symbol
                    .container
                    .as_deref()
                    .is_some_and(|parent| parent.contains("@block"))
        });
        for symbol in module_items(file).chain(locals) {
            let module = RustSymbolKind::Module.matches(symbol.kind);
            if !module
                && (RustSymbolKind::Impl.matches(symbol.kind)
                    || !symbol.kinds.contains(&SymbolKind::Type))
            {
                continue;
            }
            let Some(identity) = anchors.get(&symbol.qualified_name) else {
                continue;
            };
            let key = path_key(&identity.qualified_path());
            if module {
                self.modules.push((key, modules.module(file, symbol)));
                continue;
            }
            let admitted = modules.declared(file, symbol.item_range);
            if admitted == Some(false) {
                continue;
            }
            self.declared.push(DeclaredType {
                key,
                path: identity.path(),
                nominal: RustSymbolKind::nominal(symbol.kind),
                admitted: admitted == Some(true),
            });
        }
    }

    /// Reads what the `use` declarations of `file` bind in its modules.
    fn import(
        &mut self,
        (file, facts): (&SelectedFile<'_>, &StaticFacts),
        (module, anchors): (&[String], &BTreeMap<String, SymbolAddress>),
        modules: &Modules<'_, '_>,
    ) {
        let scopes = ModuleScope::new(file, module, anchors);
        for imported in facts.rust_uses() {
            let admitted = modules.admitted(file, imported.range);
            if admitted == Some(false) {
                continue;
            }
            let Some(module) = scopes.module_of(imported.scope) else {
                continue;
            };
            if imported.glob {
                self.globs.insert(path_key(module));
                continue;
            }
            let Some(name) = scopes.name(file.source, imported) else {
                continue;
            };
            let target = (admitted == Some(true))
                .then(|| {
                    let path = import_segments(file, &imported.path)?;
                    // Global paths name extern crates (or the root in edition 2015),
                    // never a type relative to the current module.
                    if path.global {
                        return None;
                    }
                    requested_path(module, &path.segments)
                })
                .flatten();
            let mut path = module.to_vec();
            path.push(name);
            self.bindings.push((path_key(&path), target));
        }
    }

    /// Reads the type each implementation of `file` writes.
    fn implement(
        &mut self,
        (file, facts): (&SelectedFile<'_>, &StaticFacts),
        (module, anchors): (&[String], &BTreeMap<String, SymbolAddress>),
        configurations: &Configurations<'_>,
    ) {
        let implements = |symbol: &SyntaxSymbol| RustSymbolKind::Impl.matches(symbol.kind);
        if !file.syntax.symbols().iter().any(implements) {
            return;
        }
        let crate_rooted_globals = configurations
            .file(file.path.as_str())
            .global_paths_are_crate_rooted();
        let written = WrittenOwners::new(file, facts, module, crate_rooted_globals);
        let items = module_items(file)
            .map(|symbol| symbol.item_range)
            .collect::<BTreeSet<_>>();
        let mut names = BTreeMap::<&str, Option<Vec<Option<Vec<String>>>>>::new();
        for symbol in file.syntax.symbols() {
            let name = symbol.qualified_name.as_str();
            if !implements(symbol)
                || (!items.contains(&symbol.item_range)
                    && !symbol
                        .container
                        .as_deref()
                        .is_some_and(|scope| scope.contains("@block")))
            {
                // A declaration of the name in this file owns it already, and an
                // implementation in a block reads the block's own names.
                names.insert(name, None);
                continue;
            }
            if let Some(types) = names.entry(name).or_insert_with(|| Some(Vec::new())) {
                types.push(written.path(file, anchors, symbol));
            }
        }
        self.written = names
            .into_iter()
            .filter_map(|(name, types)| {
                Some(Written {
                    name: name.to_owned(),
                    types: types?,
                    path: anchors.get(name)?.path(),
                })
            })
            .collect();
    }

    /// Each implementation name whose occurrences all name one type of another module,
    /// with the path of that type.
    fn owners(&self, types: &Types<'_>) -> Vec<(String, SymbolPath)> {
        let owner = |written: &Written| {
            let mut named = written
                .types
                .iter()
                .map(|path| types.named(path.as_deref()?));
            let first = named.next()??;
            (*first != written.path && named.all(|owner| owner == Some(first)))
                .then(|| first.clone())
        };
        self.written
            .iter()
            .filter_map(|written| Some((written.name.clone(), owner(written)?)))
            .collect()
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let paths = self
            .modules
            .iter()
            .map(|(key, _)| key)
            .chain(self.declared.iter().map(|declared| &declared.key))
            .chain(&self.globs)
            .chain(self.bindings.iter().map(|(key, _)| key))
            .chain(self.written.iter().map(|written| &written.name));
        let targets = self
            .bindings
            .iter()
            .filter_map(|(_, target)| target.as_ref())
            .chain(
                self.written
                    .iter()
                    .flat_map(|written| written.types.iter().flatten()),
            );
        let symbol_paths = (self.declared.len() + self.written.len()) * size_of::<SymbolPath>();
        targets
            .map(strings)
            .fold(strings(paths), usize::saturating_add)
            .saturating_add(strings(&self.module))
            .saturating_add(symbol_paths)
            .saturating_add(std::mem::size_of_val(self.repeated.as_ref()))
    }
}

impl<'rows> Types<'rows> {
    /// Resolve a trait from the module of its implementation, following local imports.
    pub(super) fn trait_name(&self, module: &[String], name: &str) -> Option<String> {
        let segments = name
            .split("::")
            .map(|part| part.trim().to_owned())
            .collect::<Vec<_>>();
        let requested = requested_path(module, &segments)?;
        let followed = self.followed(&requested);
        let path = followed.last()?;
        let (_, relative) = path.split_once(super::file_rows::SEPARATOR)?;
        Some(relative.replace(super::file_rows::SEPARATOR, "::"))
    }

    pub(super) fn join(&mut self, file: &'rows FileTypes) {
        for (path, admitted) in &file.modules {
            self.declare_module(path, *admitted);
        }
        for row in &file.declared {
            let declared = self.declared.entry(&row.key).or_insert(Declared {
                nominal: row.nominal,
                admitted: false,
                path: &row.path,
            });
            declared.nominal &= row.nominal && *declared.path == row.path;
            declared.admitted |= row.admitted;
        }
        self.globs.extend(file.globs.iter().map(String::as_str));
        for (path, target) in &file.bindings {
            let target = target.as_deref();
            self.bindings
                .entry(path)
                .and_modify(|previous| {
                    if *previous != target {
                        *previous = None;
                    }
                })
                .or_insert(target);
        }
    }

    fn declare_module(&mut self, path: &'rows str, admitted: Option<bool>) {
        self.modules
            .entry(path)
            .and_modify(|status| {
                *status = match (*status, admitted) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                }
            })
            .or_insert(admitted);
    }

    /// The longest bound prefix of `path`: the innermost module that imports the next name.
    /// An import that shares the name of an admitted module binds another namespace.
    fn bound<'path>(&self, path: &'path str) -> Option<&'path str> {
        std::iter::once(path)
            .chain(prefixes(path).rev())
            .find(|prefix| {
                self.bindings.contains_key(*prefix)
                    && self.modules.get(*prefix) != Some(&Some(true))
            })
    }

    /// Every path the search for the type `path` names goes through, whether it ends at a
    /// type or not.
    fn followed(&self, path: &[String]) -> Vec<String> {
        let mut paths = vec![path_key(path)];
        let mut followed = BTreeSet::new();
        while let Some(path) = paths.last()
            && let Some(bound) = self.bound(path)
            && followed.insert(bound.to_owned())
            && let Some(Some(target)) = self.bindings.get(bound)
        {
            let next = path_key(target) + &path[bound.len()..];
            paths.push(next);
        }
        paths
    }

    /// The path of the one type `path` names, followed through the modules' import bindings.
    /// A chain that resolves follows each binding once at most, so a repeated one is a cycle.
    fn named(&self, path: &[String]) -> Option<&'rows SymbolPath> {
        let mut path = path_key(path);
        let mut followed = BTreeSet::new();
        loop {
            let bound = self.bound(&path);
            if let Some(declared) = self.declared.get(path.as_str()) {
                // Beside a declaration with an unknown condition an import or a glob can be
                // the type of the other configuration.
                let competes = !declared.admitted
                    && (bound.is_some()
                        || prefixes(&path).any(|prefix| self.globs.contains(prefix)));
                return (declared.nominal && !competes).then_some(declared.path);
            }
            let bound = bound?;
            if self.modules.get(bound) == Some(&None) || !followed.insert(bound.to_owned()) {
                return None;
            }
            let mut next = path_key((*self.bindings.get(bound)?)?);
            next.push_str(&path[bound.len()..]);
            path = next;
        }
    }
}

fn anchored_path(anchors: &BTreeMap<String, SymbolAddress>, name: &str) -> Option<Vec<String>> {
    let identity = SymbolAddress::parse(anchors.get(name)?.as_str()).ok()?;
    Some(identity.qualified_path().clone())
}
