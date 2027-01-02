//! Declarations shared by builds reached from the same public name.
use super::{
    EntryCandidate, ModulePlacementInput, PackageFiles, PackageMetadata, PreparedModule,
    SelectedFile, entry, export_subpath_is_valid, internal_modules, observations,
    selected_source_is_valid, target_pattern_match,
};
use internal_modules::private_imports;
use rift_core::{LoopBudget, ProjectPath};
use rift_syntax::{EcmaScriptExtension as Ext, LogicalDeclaration, ShippedLanguage};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const DECLARATIONS: [Ext; 3] = [Ext::Dts, Ext::Dmts, Ext::Dcts];

/// Keep the entire relative directory in the key. Never fold a platform suffix.
fn stem(path: &str) -> Option<(&str, bool, usize)> {
    for (index, extension) in DECLARATIONS
        .into_iter()
        .chain([Ext::Js, Ext::Mjs, Ext::Cjs])
        .enumerate()
    {
        if let Some(base) = path.strip_suffix(extension.as_str()) {
            return Some((base, index < DECLARATIONS.len(), index));
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Route {
    Types,
    PatternTypes,
    Adjacent,
}

type Paths = BTreeMap<ProjectPath, Route>;
type Captures = Arc<BTreeSet<String>>;

pub(super) struct Walk<'a> {
    roots: BTreeMap<String, Paths>,
    patterns: BTreeMap<(String, bool), Captures>,
    budget: LoopBudget,
    input: &'a ModulePlacementInput<'a>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(input: &'a ModulePlacementInput<'a>) -> Self {
        Self {
            roots: BTreeMap::new(),
            patterns: BTreeMap::new(),
            budget: LoopBudget::new(input.syntax().syntax_elements_max()),
            input,
        }
    }

    pub(super) fn step(&mut self) -> Option<()> {
        if self.input.cancelled() {
            return None;
        }
        self.budget.consume().ok()
    }

    pub(super) fn record(&mut self, entry: &EntryCandidate, path: ProjectPath) {
        let rank = if entry.pattern {
            Route::PatternTypes
        } else {
            Route::Types
        };
        self.roots
            .entry(entry.key.clone())
            .or_default()
            .insert(path, rank);
    }

    /// The inventory depends on the target pattern and extension substitutions,
    /// not on which export key or condition reached the target.
    pub(super) fn captures(
        &mut self,
        files: &PackageFiles<'_>,
        pattern: &str,
        language: ShippedLanguage,
    ) -> Option<Captures> {
        let types = language == ShippedLanguage::TypeScript;
        let key = (pattern.to_owned(), types);
        if let Some(known) = self.patterns.get(&key) {
            return Some(Arc::clone(known));
        }
        let mut patterns = vec![pattern.to_owned()];
        if types {
            patterns.extend(entry::type_substitutions(pattern).into_iter().flatten());
            patterns.sort_by_key(|pattern| std::cmp::Reverse(pattern.len()));
        }
        let mut captures = BTreeSet::new();
        for path in files.paths() {
            self.step()?;
            if !export_subpath_is_valid(path) {
                continue;
            }
            let spelled = format!("./{path}");
            if let Some(matched) = patterns
                .iter()
                .find_map(|pattern| target_pattern_match(pattern, &spelled))
            {
                captures.insert(matched.to_owned());
            }
        }
        let captures = Arc::new(captures);
        self.patterns.insert(key, Arc::clone(&captures));
        Some(captures)
    }

    fn distinct_roots(&mut self) -> BTreeSet<Paths> {
        std::mem::take(&mut self.roots)
            .into_values()
            .filter(|paths| paths.len() > 1)
            .collect()
    }

    pub(super) fn discover(
        mut self,
        input: &ModulePlacementInput<'_>,
        files: &PackageFiles<'_>,
        metadata: &PackageMetadata,
        selected: &[SelectedFile<'_>],
    ) -> Option<Groups> {
        let mut groups = Groups::default();
        let routes = self.distinct_roots();
        if routes.is_empty() {
            return Some(groups);
        }
        let foreign = internal_modules::foreign_directories(input, &metadata.name);
        let scopes = private_imports::package_scopes(input);
        let mut available = BTreeMap::new();
        for file in selected {
            self.step()?;
            if stem(file.path.as_str()).is_some()
                && !internal_modules::is_foreign(file.path.as_str(), &foreign)
                && file.syntax.declaration_syntax_complete()
                && selected_source_is_valid(files, file)
            {
                available.insert(file.path, file);
            }
        }
        // Every admitted physical file has a single source mode in its nearest
        // package scope. Resolve its outgoing loads once, even across roots.
        let mut links = BTreeMap::new();
        let mut closures = BTreeMap::<ProjectPath, BTreeSet<ProjectPath>>::new();
        for roots in routes {
            let mut reached = BTreeMap::<String, Paths>::new();
            let mut origins = BTreeMap::<String, BTreeSet<&ProjectPath>>::new();
            for (root, rank) in &roots {
                self.step()?;
                if !closures.contains_key(root) {
                    let mut pending = vec![root.clone()];
                    let mut seen = BTreeSet::new();
                    while let Some(path) = pending.pop() {
                        self.step()?;
                        let Some(file) = available.get(&path) else {
                            continue;
                        };
                        if !seen.insert(path.clone()) {
                            continue;
                        }
                        let targets = links.entry(path).or_insert_with(|| {
                            if crate::static_resolution::is_declaration_file(file.path.as_str()) {
                                internal_modules::module_specifiers(file)
                                    .filter_map(|range| {
                                        let specifier =
                                            observations::literal_module_name(file.source, range)?;
                                        files.relative_declaration(file.path, &specifier)
                                    })
                                    .collect::<BTreeSet<_>>()
                            } else {
                                private_imports::relative_targets(files, file, metadata, &scopes)
                            }
                        });
                        pending.extend(targets.iter().cloned());
                    }
                    closures.insert(root.clone(), seen);
                }
                for path in &closures[root] {
                    self.step()?;
                    let (base, _, _) = stem(path.as_str())?;
                    origins.entry(base.to_owned()).or_default().insert(root);
                    let route = if root == path { *rank } else { Route::Adjacent };
                    reached
                        .entry(base.to_owned())
                        .or_default()
                        .entry(path.clone())
                        .and_modify(|held| *held = (*held).min(route))
                        .or_insert(route);
                }
            }
            for (base, paths) in reached {
                self.step()?;
                if paths.len() < 2 || origins[&base].len() < 2 {
                    continue;
                }
                let group = groups.variants.entry(base).or_default();
                for (path, rank) in paths {
                    group
                        .entry(path)
                        .and_modify(|held| *held = (*held).min(rank))
                        .or_insert(rank);
                }
            }
        }
        for (base, paths) in &mut groups.variants {
            self.step()?;
            for extension in DECLARATIONS {
                if let Ok(path) = ProjectPath::new(format!("{base}{}", extension.as_str()))
                    && available.contains_key(&path)
                {
                    paths.entry(path).or_insert(Route::Adjacent);
                }
            }
        }
        Some(groups)
    }
}

#[derive(Default)]
pub(super) struct Groups {
    variants: BTreeMap<String, Paths>,
}

impl Groups {
    /// The file chosen by extension substitution need not be the best declaration
    /// holder. Move the module, including its aliases, before preparing anchors.
    pub(super) fn choose_declarations(
        &self,
        entries: &mut BTreeMap<ProjectPath, Option<String>>,
        aliases: &mut BTreeMap<(ShippedLanguage, ProjectPath), Vec<String>>,
    ) {
        for paths in self.variants.values() {
            let Some(holder) = preferred(paths) else {
                continue;
            };
            if entries.contains_key(holder) {
                continue;
            }
            let mut candidates = paths.keys().filter(|path| entries.contains_key(*path));
            if let Some(previous) = candidates.next()
                && candidates.next().is_none()
                && let Some(module) = entries.remove(previous)
            {
                entries.insert(holder.clone(), module);
                let language = ShippedLanguage::TypeScript;
                if let Some(names) = aliases.remove(&(language, previous.clone())) {
                    aliases.insert((language, holder.clone()), names);
                }
            }
        }
    }

    pub(super) fn place(&self, selected: &[SelectedFile<'_>], prepared: &mut PreparedModule) {
        if self.variants.is_empty() {
            return;
        }
        let files = selected
            .iter()
            .map(|file| (file.path, file))
            .collect::<BTreeMap<_, _>>();

        for paths in self.variants.values() {
            let Some(holder) = preferred(paths) else {
                continue;
            };
            let Some(anchors) = prepared.anchors.get(holder.as_str()) else {
                continue;
            };
            let source = files[holder];
            let names = kinds(source);
            for path in paths.keys() {
                if path == holder || !crate::static_resolution::is_declaration_file(path.as_str()) {
                    continue;
                }
                let Some(other) = prepared.anchors.get(path.as_str()) else {
                    continue;
                };
                for (name, kind) in kinds(files[path]) {
                    if kind.len() != 1
                        || names.get(name) != Some(&kind)
                        || !other.contains_key(name)
                        || [holder, path].iter().any(|file| {
                            prepared
                                .scoped_anchors
                                .get(file.as_str())
                                .is_some_and(|scopes| scopes.contains_key(name))
                        })
                    {
                        continue;
                    }
                    let Some(target) = anchors.get(name) else {
                        continue;
                    };
                    // The holder may itself have a checked implementation join.
                    // Keep the other implementation's path and its outgoing edges.
                    let mapping = prepared
                        .mappings
                        .get(holder.as_str())
                        .and_then(|names| names.get(name))
                        .cloned()
                        .unwrap_or_else(|| LogicalDeclaration {
                            identity: target.clone(),
                            language: source.syntax.language().clone(),
                        });
                    prepared
                        .mappings
                        .entry(path.as_str().to_owned())
                        .or_default()
                        .insert(name.to_owned(), mapping);
                }
            }
        }
    }
}

fn preferred(paths: &Paths) -> Option<&ProjectPath> {
    paths
        .iter()
        .filter_map(|(path, route)| {
            let (_, types, index) = stem(path.as_str())?;
            types.then_some((route, index, path))
        })
        .min()
        .map(|(_, _, path)| path)
}

/// A repeated spelling with different kinds cannot be mapped as one name.
fn kinds<'a>(file: &'a SelectedFile<'_>) -> BTreeMap<&'a str, BTreeSet<&'static str>> {
    let mut names = BTreeMap::<_, BTreeSet<_>>::new();
    for symbol in file.syntax.symbols() {
        names
            .entry(symbol.qualified_name.as_str())
            .or_default()
            .insert(symbol.kind);
    }
    names
}

#[test]
fn aliases_reuse_roots_and_pattern_inventory_within_the_walk_budget() {
    let path = ProjectPath::new("a.js").expect("path");
    let files = [crate::PackageSource::new(&path, "export const a=1;")];
    let language = ShippedLanguage::JavaScript.language();
    let input = ModulePlacementInput::project(
        &rift_protocol::identity::SymbolNamespace::Local,
        &language,
        &files,
        &[],
        &[],
        crate::ExactPackageLimits::new(4, 4096),
    )
    .expect("input");
    let inventory = PackageFiles::captured(&input);
    let mut walk = Walk::new(&input);
    let pair = Paths::from([
        (path.clone(), Route::Types),
        (ProjectPath::new("a.cjs").expect("path"), Route::Types),
    ]);
    for n in 0..1000 {
        walk.roots.insert(format!("./key{n}"), pair.clone());
    }
    let mut different = pair;
    different.insert(ProjectPath::new("a.d.ts").expect("path"), Route::Types);
    walk.roots.insert("./other".into(), different);
    assert_eq!(walk.distinct_roots().len(), 2);
    walk.budget = LoopBudget::new(1);
    let captures = walk
        .captures(&inventory, "./*.js", ShippedLanguage::JavaScript)
        .expect("one scan");
    assert!(captures.contains("a"));
    assert!(Arc::ptr_eq(
        &captures,
        &walk
            .captures(&inventory, "./*.js", ShippedLanguage::JavaScript)
            .expect("cached")
    ));
    assert!(
        walk.captures(&inventory, "./*.cjs", ShippedLanguage::JavaScript)
            .is_none()
    );
}
