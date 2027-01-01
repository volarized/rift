//! Per-file configuration and mapping answers. Ownership depends only on selection and
//! configuration options; an import edit queues only the file that contains it.

use super::super::relative_specifier;
use super::{
    Arc, BTreeMap, BTreeSet, EcmaScriptExtension, JSCONFIG, Loader, PackageLookup, Predecessor,
    ResolutionModes, ShippedLanguage, TSCONFIG,
};
use crate::IndexedFile;
use crate::static_resolution::SortedMap;
use rift_syntax::StaticBindingKind;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct Programs {
    files: SortedMap<String, Arc<Imports>>,
    configurations: SortedMap<String, Arc<BTreeSet<String>>>,
    candidates: Users,
    folders: Users,
    questions: Users,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
enum Owner {
    #[default]
    Unknown,
    Known(String),
    Conflicting,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
struct Imports {
    modules: BTreeSet<String>,
    owner: Owner,
    mapped: BTreeMap<String, Option<String>>,
    candidates: BTreeSet<String>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static PROGRAM_WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) };
}

fn modules(file: &IndexedFile) -> BTreeSet<String> {
    let Some(facts) = file.syntax().static_facts() else {
        return BTreeSet::new();
    };
    let mut ranges = BTreeSet::new();
    for binding in facts.bindings() {
        let (StaticBindingKind::JavaScriptImport { module, .. }
        | StaticBindingKind::JavaScriptTypeImport { module, .. }
        | StaticBindingKind::JavaScriptEdgeNamespace { module }
        | StaticBindingKind::JavaScriptRequire { module, .. }) = binding.kind
        else {
            continue;
        };
        ranges.insert((module.start, module.end));
    }
    ranges.extend(
        facts
            .javascript_dynamic_imports()
            .iter()
            .map(|range| (range.start, range.end)),
    );
    for binding in file.syntax().export_bindings().unwrap_or_default() {
        if let Some(range) = binding.source {
            ranges.insert((range.start + 1, range.end.saturating_sub(1)));
        }
    }
    ranges
        .into_iter()
        .filter_map(|(start, end)| {
            file.source()
                .get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
                .map(str::to_owned)
        })
        .collect()
}

fn candidates(path: &str) -> Vec<String> {
    let mut found = vec![path.to_owned()];
    let extension = [
        EcmaScriptExtension::Dts,
        EcmaScriptExtension::Dmts,
        EcmaScriptExtension::Dcts,
    ]
    .into_iter()
    .find(|extension| path.ends_with(extension.as_str()))
    .or_else(|| {
        path.rfind('.')
            .and_then(|at| EcmaScriptExtension::parse(&path[at..]))
    });
    if let Some(extension) = extension {
        let stem = path.strip_suffix(extension.as_str()).unwrap_or(path);
        found.push(stem.to_owned());
        if let Some(folder) = stem.strip_suffix("/index") {
            found.push(folder.to_owned());
        }
    }
    found
}

type Users = SortedMap<String, Arc<BTreeSet<String>>>;

#[derive(Default)]
struct Changes(BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)>);

#[cfg(test)]
thread_local! {
    static COPIED_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Changes {
    fn update(&mut self, before: &BTreeSet<String>, after: &BTreeSet<String>, user: &str) {
        for key in before.difference(after) {
            self.0
                .entry(key.clone())
                .or_default()
                .0
                .insert(user.to_owned());
        }
        for key in after.difference(before) {
            self.0
                .entry(key.clone())
                .or_default()
                .1
                .insert(user.to_owned());
        }
    }

    /// Each shared set is copied at most once per publication, before applying its changes.
    fn apply(self, index: &mut Users) {
        for (key, (removed, added)) in self.0 {
            let mut users = index.remove(&key).unwrap_or_default();
            #[cfg(test)]
            if Arc::strong_count(&users) > 1 {
                COPIED_ENTRIES.set(COPIED_ENTRIES.get() + users.len());
            }
            let users_mut = Arc::make_mut(&mut users);
            for path in removed {
                users_mut.remove(&path);
            }
            users_mut.extend(added);
            if !users.is_empty() {
                index.insert(key, users);
            }
        }
    }
}

#[derive(Default)]
struct IndexChanges {
    candidates: Changes,
    folders: Changes,
    touched: BTreeSet<String>,
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

impl Programs {
    pub(super) fn contains(&self, path: &str) -> bool {
        self.files.get(path).is_some()
    }

    pub(super) fn owner(&self, path: &str) -> Option<&str> {
        match &self.files.get(path)?.owner {
            Owner::Known(owner) => Some(owner),
            Owner::Unknown | Owner::Conflicting => None,
        }
    }

    /// What the paths of the configuration give for `specifier` in `from`: `None` when that is
    /// not known, `Some(None)` when they give no file.
    #[allow(clippy::option_option)]
    pub(super) fn mapped_answer(&self, from: &str, specifier: &str) -> Option<Option<&str>> {
        Some(self.files.get(from)?.mapped.get(specifier)?.as_deref())
    }

    fn replace(&mut self, path: &str, old: &Imports, now: Imports, changes: &mut IndexChanges) {
        changes
            .candidates
            .update(&old.candidates, &now.candidates, path);
        changes.touched.insert(directory(path).to_owned());
        if old != &now {
            self.files.insert(path.to_owned(), Arc::new(now));
        }
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (files, tracker) = self.files.retained_size(tracker, |path, imports, tracker| {
            let (path, tracker) = path.get_heap_size_with_tracker(tracker);
            let (held, tracker) =
                rift_protocol::retained_arc_material(imports, tracker, |imports, tracker| {
                    let (modules, tracker) = imports.modules.get_heap_size_with_tracker(tracker);
                    let (owner, tracker) = match &imports.owner {
                        Owner::Known(owner) => owner.get_heap_size_with_tracker(tracker),
                        _ => (0, tracker),
                    };
                    let (mapped, tracker) = imports.mapped.get_heap_size_with_tracker(tracker);
                    let (candidates, tracker) =
                        imports.candidates.get_heap_size_with_tracker(tracker);
                    (
                        [modules, owner, mapped, candidates]
                            .into_iter()
                            .fold(0_usize, usize::saturating_add),
                        tracker,
                    )
                });
            (path.saturating_add(held), tracker)
        });
        let mut bytes = files;
        let mut tracker = tracker;
        for users in [
            &self.configurations,
            &self.candidates,
            &self.folders,
            &self.questions,
        ] {
            let (size, next) = users.retained_size(tracker, |key, value, tracker| {
                let (key, tracker) = key.get_heap_size_with_tracker(tracker);
                let (value, tracker) = value.get_heap_size_with_tracker(tracker);
                (key.saturating_add(value), tracker)
            });
            bytes = bytes.saturating_add(size);
            tracker = next;
        }
        (bytes, tracker)
    }
}

impl ResolutionModes {
    pub(crate) fn with_program_files(
        resolution: Arc<Self>,
        input: &crate::ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        previous: Option<&Arc<Self>>,
    ) -> Arc<Self> {
        // Removed roots still need to invalidate their earlier per-file answers.
        if resolution.roots.is_empty() && resolution.programs.files.is_empty() {
            return resolution;
        }
        let same = previous.is_some_and(|previous| Arc::ptr_eq(previous, &resolution));
        let (changed, count, added) = resolution.source_edits(documents);
        let removed = count < resolution.source_count + added;
        let mut pending = resolution.pending_configurations(same);
        if changed.is_empty() && !removed && pending.is_empty() {
            return resolution;
        }
        let mut modes = resolution.as_ref().clone();
        modes.predecessor = Predecessor(previous.map(Arc::downgrade).unwrap_or_default());
        modes.changed = Arc::default();
        let old_count = modes.source_count;
        let mut indexes = IndexChanges::default();
        modes.sync_sources(&changed, &mut pending, &mut indexes);
        if count < old_count + added {
            modes.remove_missing_sources(documents, &mut pending, &mut indexes);
        }
        if !pending.is_empty() {
            modes.resolve_pending(input, documents, pending, &mut indexes);
        }
        modes.apply_indexes(indexes);
        Arc::new(modes)
    }

    fn source_edits<'files>(
        &self,
        documents: &[&'files IndexedFile],
    ) -> (Vec<&'files IndexedFile>, usize, usize) {
        let changed = documents
            .iter()
            .filter(|file| {
                ShippedLanguage::of(file.syntax().language())
                    .is_some_and(rift_syntax::ShippedLanguage::is_ecmascript)
                    && self.source_identities.get(file.path().as_str()) != Some(file.file_key())
            })
            .copied()
            .collect::<Vec<_>>();
        let count = documents
            .iter()
            .filter(|file| {
                ShippedLanguage::of(file.syntax().language())
                    .is_some_and(rift_syntax::ShippedLanguage::is_ecmascript)
            })
            .count();
        let added = changed
            .iter()
            .filter(|file| self.source_identities.get(file.path().as_str()).is_none())
            .count();
        (changed, count, added)
    }

    fn pending_configurations(&self, same: bool) -> BTreeSet<String> {
        let mut pending = BTreeSet::new();
        if !same {
            for path in self.changed.iter() {
                for folder in self
                    .programs
                    .configurations
                    .get(path)
                    .into_iter()
                    .flat_map(|users| users.iter())
                {
                    pending.extend(
                        self.programs
                            .folders
                            .get(folder)
                            .into_iter()
                            .flat_map(|users| users.iter())
                            .cloned(),
                    );
                }
            }
        }
        pending
    }

    fn remove_missing_sources(
        &mut self,
        documents: &[&IndexedFile],
        pending: &mut BTreeSet<String>,
        indexes: &mut IndexChanges,
    ) {
        let current = documents
            .iter()
            .map(|file| file.path().as_str())
            .collect::<BTreeSet<_>>();
        let gone = self
            .source_identities
            .iter()
            .filter(|(path, _)| !current.contains(path.as_str()))
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        for path in gone {
            self.remove_source(&path, pending, indexes);
        }
    }

    fn resolve_pending(
        &mut self,
        input: &crate::ModulePlacementInput<'_>,
        documents: &[&IndexedFile],
        pending: BTreeSet<String>,
        indexes: &mut IndexChanges,
    ) {
        #[cfg(test)]
        PROGRAM_WORK.set({
            let (lookups, resolved, owners) = PROGRAM_WORK.get();
            (lookups + 1, resolved, owners)
        });
        let files = documents
            .iter()
            .map(|file| (file.path().as_str(), *file))
            .collect::<BTreeMap<_, _>>();
        let lookup = super::super::PackageFiles::program_inventory(input);
        for path in pending {
            let Some(file) = files.get(path.as_str()) else {
                continue;
            };
            self.resolve_program(&path, file, &lookup, indexes);
        }
    }

    fn sync_sources(
        &mut self,
        changed: &[&IndexedFile],
        pending: &mut BTreeSet<String>,
        indexes: &mut IndexChanges,
    ) {
        for file in changed {
            let path = file.path().as_str();
            let added = self.source_identities.get(path).is_none();
            self.source_identities
                .insert(path.to_owned(), file.file_key().clone());
            if added {
                self.source_count += 1;
            }
            let written = modules(file);
            let old = self.programs.files.get(path);
            if old.is_none_or(|old| old.modules != written) {
                let mut now = old.map(|old| old.as_ref().clone()).unwrap_or_default();
                now.modules = written;
                self.programs.files.insert(path.to_owned(), Arc::new(now));
                pending.insert(path.to_owned());
            }
            if added {
                self.queue_candidates(path, pending);
                indexes.folders.update(
                    &BTreeSet::new(),
                    &BTreeSet::from([directory(path).to_owned()]),
                    path,
                );
                indexes.touched.insert(directory(path).to_owned());
            }
        }
    }

    fn queue_candidates(&self, path: &str, pending: &mut BTreeSet<String>) {
        for candidate in candidates(path) {
            pending.extend(
                self.programs
                    .candidates
                    .get(&candidate)
                    .into_iter()
                    .flat_map(|users| users.iter())
                    .cloned(),
            );
        }
    }

    fn remove_source(
        &mut self,
        path: &str,
        pending: &mut BTreeSet<String>,
        indexes: &mut IndexChanges,
    ) {
        self.queue_candidates(path, pending);
        if self.source_identities.remove(path).is_some() {
            self.source_count = self.source_count.saturating_sub(1);
        }
        if let Some(old) = self.programs.files.remove(path) {
            indexes
                .candidates
                .update(&old.candidates, &BTreeSet::new(), path);
            indexes.folders.update(
                &BTreeSet::from([directory(path).to_owned()]),
                &BTreeSet::new(),
                path,
            );
            indexes.touched.insert(directory(path).to_owned());
        }
        Arc::make_mut(&mut self.changed).insert(path.to_owned());
    }

    fn resolve_program(
        &mut self,
        path: &str,
        file: &IndexedFile,
        lookup: &super::super::PackageFiles<'_>,
        indexes: &mut IndexChanges,
    ) {
        let Some(old) = self.programs.files.get(path).cloned() else {
            return;
        };
        #[cfg(test)]
        PROGRAM_WORK.set({
            let (lookups, resolved, owners) = PROGRAM_WORK.get();
            (lookups, resolved + 1, owners + 1)
        });
        let mut now = old.as_ref().clone();
        let (owner, conflicting) = self.configuration_owner(path);
        now.owner = if conflicting {
            Owner::Conflicting
        } else {
            owner.map_or(Owner::Unknown, |owner| Owner::Known(owner.to_owned()))
        };
        now.mapped.clear();
        now.candidates.clear();
        self.program_targets(file, lookup, &mut now);
        self.programs.replace(path, &old, now, indexes);
        Arc::make_mut(&mut self.changed).insert(path.to_owned());
    }

    fn apply_indexes(&mut self, indexes: IndexChanges) {
        indexes.candidates.apply(&mut self.programs.candidates);
        indexes.folders.apply(&mut self.programs.folders);
        let mut configurations = Changes::default();
        for folder in indexes.touched {
            let before = self
                .programs
                .questions
                .get(&folder)
                .cloned()
                .unwrap_or_default();
            let mut after = BTreeSet::new();
            if self.programs.folders.get(&folder).is_some() {
                let mut ancestor = folder.as_str();
                loop {
                    let prefix = if ancestor.is_empty() {
                        String::new()
                    } else {
                        format!("{ancestor}/")
                    };
                    after.insert(format!("{prefix}{TSCONFIG}"));
                    after.insert(format!("{prefix}{JSCONFIG}"));
                    if let Some(root) = self.roots.get(ancestor) {
                        after.extend(self.projects.get(root).into_iter().flatten().cloned());
                    }
                    if ancestor.is_empty() {
                        break;
                    }
                    ancestor = directory(ancestor);
                }
            }
            if before.as_ref() == &after {
                continue;
            }
            configurations.update(&before, &after, &folder);
            if after.is_empty() {
                self.programs.questions.remove(&folder);
            } else {
                self.programs.questions.insert(folder, Arc::new(after));
            }
        }
        configurations.apply(&mut self.programs.configurations);
    }

    fn program_targets(
        &self,
        file: &IndexedFile,
        lookup: &super::super::PackageFiles<'_>,
        now: &mut Imports,
    ) {
        let options = match &now.owner {
            Owner::Known(owner) => self.configs.get(owner).filter(|options| {
                options.selectable
                    && (options.javascript
                        || ShippedLanguage::of(file.syntax().language())
                            .is_some_and(ShippedLanguage::is_typescript))
            }),
            Owner::Unknown | Owner::Conflicting => None,
        };
        for module in &now.modules {
            if relative_specifier(module) {
                continue;
            }
            let mapped = options
                .map(|options| options.mapped(module))
                .unwrap_or_default();
            now.candidates
                .extend(mapped.paths.iter().flat_map(|path| candidates(path)));
            let typed = options
                .filter(|options| options.lookup == PackageLookup::Folders)
                .and_then(|_| {
                    mapped
                        .paths
                        .iter()
                        .zip(&mapped.written_extensions)
                        .find_map(|(path, written_extension)| {
                            if *written_extension {
                                lookup.program_file(path, Loader::CommonJs, true)
                            } else {
                                lookup.program_path(path, Loader::CommonJs, false)
                            }
                        })
                });
            let selected = typed.or_else(|| {
                mapped
                    .paths
                    .iter()
                    .zip(&mapped.written_extensions)
                    .find_map(|(path, written_extension)| {
                        lookup.program_file(path, Loader::CommonJs, *written_extension)
                    })
            });
            now.mapped.insert(
                module.clone(),
                selected.as_ref().map(|target| target.as_str().to_owned()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed(count: usize) -> ResolutionModes {
        let mut modes = ResolutionModes::default();
        let mut changes = IndexChanges::default();
        for number in 0..count {
            let path = format!("src/file{number:05}.ts");
            changes
                .folders
                .update(&BTreeSet::new(), &BTreeSet::from(["src".to_owned()]), &path);
            let now = Imports {
                candidates: BTreeSet::from(["generated".to_owned()]),
                ..Imports::default()
            };
            modes
                .programs
                .replace(&path, &Imports::default(), now, &mut changes);
        }
        modes.apply_indexes(changes);
        modes
    }

    #[test]
    fn reverse_indexes_copy_entries_once_per_pass() {
        for count in [11_000, 22_000] {
            COPIED_ENTRIES.take();
            let mut modes = indexed(count);
            assert_eq!(COPIED_ENTRIES.take(), 0, "first index: {count}");
            assert_eq!(modes.programs.questions.iter().count(), 1);
            assert_eq!(
                modes
                    .programs
                    .configurations
                    .iter()
                    .map(|(_, users)| users.len())
                    .sum::<usize>(),
                4
            );
            let previous = modes.clone();
            let mut changes = IndexChanges::default();
            for (path, old) in previous.programs.files.iter() {
                modes
                    .programs
                    .replace(path, old, old.as_ref().clone(), &mut changes);
            }
            modes.apply_indexes(changes);
            assert_eq!(COPIED_ENTRIES.take(), 0, "unchanged questions: {count}");
            assert!(Arc::ptr_eq(
                modes
                    .programs
                    .files
                    .get("src/file00000.ts")
                    .expect("current row"),
                previous
                    .programs
                    .files
                    .get("src/file00000.ts")
                    .expect("previous row"),
            ));
            let mut changes = IndexChanges::default();
            for (path, old) in previous.programs.files.iter() {
                let mut now = old.as_ref().clone();
                now.candidates = BTreeSet::from(["replacement".to_owned()]);
                modes.programs.replace(path, old, now, &mut changes);
            }
            modes.apply_indexes(changes);
            assert_eq!(COPIED_ENTRIES.take(), count, "one shared set: {count}");
            assert_eq!(
                previous
                    .programs
                    .candidates
                    .get("generated")
                    .expect("previous users")
                    .len(),
                count
            );
            assert_eq!(
                modes
                    .programs
                    .candidates
                    .get("replacement")
                    .expect("current users")
                    .len(),
                count
            );
            let held = modes.clone();
            let mut changes = IndexChanges::default();
            let path = "src/file00000.ts";
            changes
                .folders
                .update(&BTreeSet::from(["src".to_owned()]), &BTreeSet::new(), path);
            changes.touched.insert("src".to_owned());
            modes.apply_indexes(changes);
            assert_eq!(COPIED_ENTRIES.take(), count, "folder removal copies once");
            assert_eq!(
                modes.programs.folders.get("src").expect("folder").len(),
                count - 1
            );
            assert_eq!(
                held.programs
                    .folders
                    .get("src")
                    .expect("previous folder")
                    .len(),
                count
            );
        }
    }
}
