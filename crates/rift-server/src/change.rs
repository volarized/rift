//! One contribution comparison for the local tool, search and retained history.

use crate::{
    file_lines::OrderedLines,
    read::{CommitRules, ReadService, page},
    search::{HitPayloads, SearchRows, build_symbol_hit, validate_search},
};
use rift_core::{
    Contribution, ContributionReference, FileIdentity, GitBlobId, LanguageFileSelections,
    ProjectPath, SourceRange, SourceVisibility, TextFileInclusion,
};
use rift_error::{RiftError, errors};
use rift_history::{GitSourceSelection, GitSourceState, Repository};
use rift_index::{SymbolMatch, WorkspaceIndex, WorkspaceIndexLimits};
use rift_protocol::{
    change::{
        ChangeIdentity, ChangeKind, ChangeResult, ChangeSelection, ContributionChange, LocalState,
    },
    configuration::WorkspaceConfiguration,
    identity::SymbolAddress,
    read::{MatchedField, Pagination, SearchHit, SearchParams, SearchResult},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

mod files;
mod reexports;
mod sparse;
mod stored_forms;
mod submodules;
mod unreadable;

use reexports::{NameAddresses, NameChange};
use unreadable::Unreadable;

/// Checks the history setting for a revision read or a side of a comparison.
///
/// # Errors
/// Returns `read_unsupported` when the selected checkout has history disabled.
pub fn require_history(configuration: &WorkspaceConfiguration) -> Result<(), RiftError> {
    if !configuration.providers.history.enabled {
        return errors::server::read_unsupported()
            .capability("revision reads (providers.history disabled)")
            .fail();
    }
    Ok(())
}

/// Accepts the settings of each checkout a comparison selects, in side order.
///
/// # Errors
/// Returns the refusal of either selector or configuration.
pub fn comparison_settings(
    root: &Path,
    change: &ChangeSelection,
) -> Result<[(PathBuf, WorkspaceConfiguration); 2], RiftError> {
    let mut configurations = BTreeMap::new();
    let mut configured = |folder: &Path| {
        configurations
            .entry(folder.to_path_buf())
            .or_insert_with(|| crate::load_configuration(folder))
            .clone()
    };
    captured_settings(root, change, &mut configured)
}

fn captured_settings(
    root: &Path,
    change: &ChangeSelection,
    configured: &mut dyn FnMut(&Path) -> Result<WorkspaceConfiguration, RiftError>,
) -> Result<[(PathBuf, WorkspaceConfiguration); 2], RiftError> {
    crate::search::validate_change_sides(change)?;
    let mut select = |side: &LocalState| {
        let selected = crate::configuration::captured_source_root(root, side, configured)?;
        require_history(&selected.1)?;
        Ok::<_, RiftError>(selected)
    };
    Ok([select(&change.from)?, select(&change.to)?])
}

/// Pins the raw revision selectors of a comparison before discovery or a retry.
///
/// # Errors
/// Returns the refusal of either selection or revision.
pub fn pin_comparison(root: &Path, change: &mut ChangeSelection) -> Result<(), RiftError> {
    let settings = comparison_settings(root, change)?;
    pin_sides(change, &settings)
}

fn pin_sides(
    change: &mut ChangeSelection,
    settings: &[(PathBuf, WorkspaceConfiguration); 2],
) -> Result<(), RiftError> {
    let names = rift_history::RevisionNames::default();
    for (side, (folder, _)) in [&mut change.from, &mut change.to].into_iter().zip(settings) {
        if let Some(name) = &mut side.revision {
            let repository = Repository::open(folder)?;
            *name = names
                .resolve(folder, &repository, name)?
                .revision()
                .commit_id();
        }
    }
    Ok(())
}

/// The state one checkout published, and the configuration it was captured under.
#[derive(Clone, Debug)]
pub struct ComparedCheckout {
    /// The published state.
    pub reads: std::sync::Arc<ReadService>,
    /// The configuration that state was captured under.
    pub configuration: WorkspaceConfiguration,
}

/// Additional bytes needed and bytes returned, applied together.
type Charge<'a> = dyn Fn(usize, usize) -> Result<(), RiftError> + Sync + 'a;

/// The published states a comparison reads saved files from: the one of the checkout that
/// answers, which reads the commits too, and those of the other checkouts it compares.
#[derive(Clone, Copy)]
pub struct ComparedReads<'a> {
    current: &'a ReadService,
    /// The configuration of `current`, when the caller holds it.
    configuration: Option<&'a WorkspaceConfiguration>,
    others: &'a [ComparedCheckout],
    listing: Option<&'a Charge<'a>>,
    /// When the question was asked, before the published states were taken.
    asked: SystemTime,
}

impl<'a> From<&'a ReadService> for ComparedReads<'a> {
    fn from(current: &'a ReadService) -> Self {
        Self {
            current,
            configuration: None,
            others: &[],
            listing: None,
            asked: SystemTime::now(),
        }
    }
}

impl std::fmt::Debug for ComparedReads<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComparedReads")
            .field("asked", &self.asked)
            .finish_non_exhaustive()
    }
}

impl<'a> ComparedReads<'a> {
    fn charge_listing(&self, bytes: usize, cancelled: &dyn Fn() -> bool) -> Result<(), RiftError> {
        go_on(cancelled)?;
        if bytes != 0
            && let Some(charge) = self.listing
        {
            charge(bytes, 0)?;
        }
        Ok(())
    }

    /// Charges staged listings and declaration matching to the same reservation.
    #[must_use]
    pub fn with_listing(mut self, charge: &'a Charge<'a>) -> Self {
        self.listing = Some(charge);
        self
    }

    /// The state of the checkout that answers beside those of `others`, for a question that was
    /// `asked` before they were taken. The saved files of a checkout that is not among them are
    /// read from the disk.
    #[must_use]
    pub fn beside(
        current: &'a ComparedCheckout,
        others: &'a [ComparedCheckout],
        asked: SystemTime,
    ) -> Self {
        Self {
            current: &current.reads,
            configuration: Some(&current.configuration),
            others,
            listing: None,
            asked,
        }
    }

    /// The configuration the published state of the checkout at `root` was captured under. The
    /// file on the disk can be a later one.
    fn configuration(self, root: &Path) -> Option<WorkspaceConfiguration> {
        if self.current.index().root() == root {
            return self.configuration.cloned();
        }
        let mut others = self.others.iter();
        let other = others.find(|other| other.reads.index().root() == root)?;
        Some(other.configuration.clone())
    }

    /// The published state of the checkout at `root`.
    fn of(self, root: &Path) -> Option<&'a ReadService> {
        std::iter::once(self.current)
            .chain(self.others.iter().map(|other| other.reads.as_ref()))
            .find(|reads| reads.index().root() == root)
    }
}

#[derive(Debug)]
enum SideIndex<'a> {
    Published(&'a WorkspaceIndex),
    Selected(Box<WorkspaceIndex>),
    /// A commit read from the index in memory: every file of it, whatever is compared.
    Held(std::sync::Arc<WorkspaceIndex>),
}
impl SideIndex<'_> {
    fn index(&self) -> &WorkspaceIndex {
        match self {
            Self::Published(index) => index,
            Self::Selected(index) => index,
            Self::Held(index) => index,
        }
    }
}

struct Side<'a> {
    index: SideIndex<'a>,
    selector: LocalState,
    repository: PathBuf,
    policy: Option<std::sync::Arc<rift_index::WorkspaceSourcePolicy>>,
    /// The files whose declarations are compared.
    paths: std::collections::BTreeSet<String>,
    /// Whether `paths` gained a template that `index` was not asked for.
    lacks_template: bool,
    selected: Option<std::rc::Rc<GitSourceSelection>>,
    git_coverage: std::cell::RefCell<BTreeMap<ProjectPath, bool>>,
    /// The files the selected Git state names; empty for saved files.
    files: std::rc::Rc<BTreeMap<String, rift_history::TreeFile>>,
    visible: rift_index::RevisionPaths,
    working: BTreeMap<String, Option<WorkingFile>>,
}

struct SelectedSide {
    /// Saved files whose directory entry differs from the served address.
    saved_names: BTreeMap<String, String>,
    root: PathBuf,
    selector: LocalState,
    selected: Option<std::rc::Rc<GitSourceSelection>>,
    policy: Option<std::sync::Arc<rift_index::WorkspaceSourcePolicy>>,
    visibility: SourceVisibility,
    inclusion: TextFileInclusion,
    languages: LanguageFileSelections,
    repository: PathBuf,
    identities: BTreeMap<String, Stamp>,
    /// The folders of the saved files that this process cannot read: none of the files there is
    /// among `identities`.
    closed: std::collections::BTreeSet<String>,
    /// The submodules the selected Git state records, or Git's index beside the saved files
    /// where their folders are there. None of the files inside is one of this side.
    submodules: rift_history::RecordedSubmodules,
    /// The saved files inside those submodules that the checkout knows.
    inside: BTreeMap<String, Stamp>,
    /// Git's index beside the saved files; none for a commit or the staged files.
    snapshot: Option<rift_history::GitIndexSnapshot>,
    files: std::rc::Rc<BTreeMap<String, rift_history::TreeFile>>,
    /// The selected commit read from the index in memory, when that tells of all its files.
    held: Option<std::sync::Arc<WorkspaceIndex>>,
    /// When the question was asked.
    asked: SystemTime,
}

impl SelectedSide {
    fn visibility(
        root: &Path,
        configuration: &WorkspaceConfiguration,
        selector: &LocalState,
    ) -> Result<SourceVisibility, RiftError> {
        let mut visibility = SourceVisibility::from(&configuration.source);
        if let Some(child) = &selector.submodule {
            // The patterns name paths of the workspace, inside its submodules too. One they
            // leave out is refused before anything of it is read.
            rift_index::RevisionPaths::build(root, &visibility)?.below(child)?;
            visibility = visibility.with_pattern_root(root.to_owned());
        }
        Ok(visibility)
    }

    #[rift_tracing::timed("change.select", component = "change")]
    fn configured(
        root: PathBuf,
        configuration: &WorkspaceConfiguration,
        selector: &LocalState,
        reads: ComparedReads<'_>,
        limits: WorkspaceIndexLimits,
        recorded: Option<rift_history::RecordedSubmodules>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, RiftError> {
        go_on(cancelled)?;
        require_history(configuration)?;
        let visibility = Self::visibility(&root, configuration, selector)?;
        let inclusion = TextFileInclusion::from(configuration);
        let languages = LanguageFileSelections::from(configuration);
        let repository = Repository::open(&root)?;
        let in_main_checkout =
            repository.main_worktree_root().as_deref() == Some(repository.worktree_root());
        let mut selector = selector.clone();
        if selector.worktree.is_some() {
            selector.worktree = Some(
                repository
                    .worktree_root()
                    .to_str()
                    .ok_or_else(|| unavailable("worktree"))?
                    .to_owned(),
            );
        }
        let selected = selected_state(repository, &mut selector)?;
        // A commit is the same in every checkout, so its addresses name the main one no more
        // than they do where that checkout answers.
        if selector.revision.is_some() && in_main_checkout {
            selector.worktree = None;
        }
        let root = if let Some(selected) = &selected {
            selected.repository().root().to_path_buf()
        } else if let Some(child) = &selector.submodule {
            rift_history::validate_saved_submodule(&root, child)?;
            Repository::open(&root.join(child))?.root().to_path_buf()
        } else {
            root
        };
        let repository = Repository::open(&root)?;
        let repository_id = repository.common_directory().to_path_buf();
        let visible = rift_index::RevisionPaths::build(&root, &visibility)?;
        let mut saved_names = BTreeMap::new();
        let mut identities = BTreeMap::new();
        let mut closed = std::collections::BTreeSet::new();
        let mut files = BTreeMap::new();
        let mut snapshot = None;
        let mut submodules;
        let mut inside = BTreeMap::new();
        let policy = if let Some(links) = recorded {
            // A completed comparison needs only the changed gitlinks to check visibility.
            submodules = links;
            None
        } else if let Some(selected) = &selected {
            let (listed, recorded) = selected
                .inventory_with(&|path| visible.includes(path), &|bytes| {
                    reads.charge_listing(bytes, cancelled)
                })?;
            submodules = recorded;
            files = listed
                .into_iter()
                .map(|file| (file.path().to_owned(), file))
                .collect();
            for file in files.values() {
                identities.insert(file.path().to_owned(), Stamp::Blob(file.blob()));
            }
            None
        } else {
            let published = reads.of(&root);
            let rules = (&visibility, &inclusion, &languages);
            let policy = saved_policy(&root, published, limits, rules)?;
            snapshot =
                rift_history::GitIndexSource::open(&root).and_then(|source| source.snapshot());
            submodules = repository.live_submodules(snapshot.as_ref());
            (identities, closed) = saved_identities(
                &root,
                published,
                &policy,
                snapshot.as_ref(),
                &mut saved_names,
            )?;
            if !submodules.is_empty() {
                (inside, identities) = identities
                    .into_iter()
                    .partition(|(path, _)| submodules::is_below(path, &submodules));
                submodules.retain(|path, _| rift_history::is_saved_folder(&root, path));
            }
            Some(policy)
        };
        Ok(Self {
            saved_names,
            root,
            selector,
            selected: selected.map(std::rc::Rc::new),
            policy,
            visibility,
            inclusion,
            languages,
            repository: repository_id,
            identities,
            closed,
            submodules,
            inside,
            snapshot,
            files: std::rc::Rc::new(files),
            held: None,
            asked: reads.asked,
        })
    }

    /// Whether Git leaves an absent file outside this side's sparse checkout.
    fn outside_sparse_checkout(
        &self,
        path: &str,
        other: &Self,
        missing: &mut sparse::MissingFolders<'_>,
    ) -> bool {
        let name = other.stored_name(path);
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.skips_worktree_in(name, &missing.repository))
            && missing.absent(name)
    }

    /// A saved file present only under Git's spelling has no live symbol address.
    /// Its bytes can still be compared if the checkout rules show the composed path.
    fn omit_symbols(&self, path: &str, other: &Self, omitted: &mut Omitted) -> bool {
        let Some(policy) = &self.policy else {
            return false;
        };
        if self.identities.contains_key(path) {
            return false;
        }
        let visible = policy.visible(&self.root.join(path));
        let stored = other.stored_name(path);
        let ignored = ignored_saved_file(path, stored, visible, |name| {
            std::fs::symlink_metadata(self.root.join(name))
                .ok()
                .map(|m| m.file_type())
        });
        if !ignored {
            return false;
        }
        // An alternate spelling cannot bring a file under a link or in a
        // submodule into the parent repository's file comparison.
        if stored != path
            && (submodules::is_below(path, &self.submodules)
                || stored
                    .rsplit_once('/')
                    .is_some_and(|(folder, _)| !rift_history::is_saved_folder(&self.root, folder)))
        {
            return true;
        }
        if !self.holds_unedited(path, other) {
            if visible {
                omitted.files_only.insert(path.to_owned());
            } else {
                omitted.ignored.insert(path.to_owned());
            }
        }
        true
    }

    /// Whether this side and `other` are the same live files.
    fn is_same_live(&self, other: &Self) -> bool {
        self.selected.is_none() && other.selected.is_none() && self.root == other.root
    }

    /// The name this side stores the file at `path` under.
    fn stored_name<'path>(&'path self, path: &'path str) -> &'path str {
        let file = self.files.get(path);
        file.map_or_else(
            || self.saved_names.get(path).map_or(path, String::as_str),
            rift_history::TreeFile::stored_path,
        )
    }

    /// Whether this side holds a file stored as `name` that is another one than its file at
    /// `path`. Where the file system finds one file by both names, there is no other.
    fn holds_beside(&self, name: &str, path: &str) -> Result<bool, RiftError> {
        if let Some(selected) = &self.selected {
            return selected.holds(name);
        }
        let served = self.root.join(self.stored_name(path));
        Ok(std::fs::canonicalize(self.root.join(name))
            .is_ok_and(|file| std::fs::canonicalize(served).ok() != Some(file)))
    }

    /// Whether the saved file at `path` holds what `other` holds there. Git's index tells that
    /// from the stat of the file, which is not read.
    fn holds_unedited(&self, path: &str, other: &Self) -> bool {
        let Some(snapshot) = &self.snapshot else {
            return false;
        };
        let name = other.stored_name(path);
        std::fs::File::open(self.root.join(self.stored_name(path)))
            .ok()
            .and_then(|file| snapshot.blob(name, &file))
            .is_some_and(|proven| other.identities.get(path) == Some(&Stamp::from(proven)))
    }

    /// Whether this side is read from memory or from saved files: a commit is when the
    /// checkout `current` serves, or its main checkout, stands on it.
    fn is_at_hand(&self, current: &ReadService) -> Result<bool, RiftError> {
        match (&self.selected, &self.selector.revision) {
            (None, _) => Ok(true),
            (Some(selected), Some(commit)) => current.stands_on(selected.repository(), commit),
            (Some(_), None) => Ok(false),
        }
    }

    /// Reads the commit of this side from the index in memory. Answers whether the side is
    /// read so, or is one of saved files.
    fn hold(
        &mut self,
        current: &ReadService,
        limits: WorkspaceIndexLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<bool, RiftError> {
        let (Some(selected), Some(commit)) = (&self.selected, &self.selector.revision) else {
            return Ok(self.selected.is_none());
        };
        let rules = CommitRules {
            limits,
            visibility: self.visibility.clone(),
            inclusion: self.inclusion.clone(),
            languages: self.languages.clone(),
        };
        let files = || Ok(self.files.values().cloned().collect());
        self.held = current.commit_index_until((selected, commit), &rules, &files, cancelled)?;
        if self.held.is_some() {
            current.expect_comparisons(rules);
        }
        Ok(self.held.is_some())
    }

    fn read<'a>(
        &self,
        reads: ComparedReads<'a>,
        limits: WorkspaceIndexLimits,
        paths: &std::collections::BTreeSet<String>,
        repository_form: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Side<'a>, RiftError> {
        let current = reads.current;
        let own = match self.selected {
            Some(_) => current,
            None => reads.of(&self.root).unwrap_or(current),
        };
        self.read_with(
            limits,
            paths,
            repository_form,
            Some(own.index()),
            current.index().content_cache(),
            cancelled,
        )
    }

    /// Reads the files at `paths`. Parsing and graph construction check the same
    /// stop signal as the caller, including when both sides are commits.
    #[rift_tracing::timed("change.read", component = "change")]
    fn read_with<'a>(
        &self,
        limits: WorkspaceIndexLimits,
        paths: &std::collections::BTreeSet<String>,
        repository_form: bool,
        published: Option<&'a WorkspaceIndex>,
        cache: &rift_index::WorkspaceContentCache,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Side<'a>, RiftError> {
        let visible = rift_index::RevisionPaths::build(&self.root, &self.visibility)?;
        // A checkout can be empty or have entirely different component owners.
        // On a committed side of a Git comparison discover owners in that tree.
        // Only the changed paths themselves enter the comparison.
        let committed = repository_form && self.selector.revision.is_some();
        let published = published.filter(|_| !committed);
        let mut asked = paths.clone();
        if committed && self.held.is_none() {
            asked.extend(
                rift_analysis::FrameworkContext::template_inputs(
                    paths.iter().map(String::as_str),
                    self.files.keys().map(String::as_str),
                )
                .map(str::to_owned),
            );
        } else if let Some(index) = published {
            asked.extend(
                index
                    .component_templates()
                    .filter(|(_, template)| paths.contains(template.as_str()))
                    .map(|(component, _)| component.as_str().to_owned())
                    .filter(|component| visible.includes(component)),
            );
        }
        let forms = (repository_form && self.selected.is_none())
            .then(|| {
                stored_forms::StoredForms::of(
                    (&self.root, self.asked),
                    paths.iter().map(|path| self.stored_name(path)),
                )
            })
            .transpose()?;
        let index = if let Some(held) = &self.held {
            SideIndex::Held(std::sync::Arc::clone(held))
        } else if let Some(selected) = &self.selected {
            let files = asked
                .iter()
                .filter_map(|path| {
                    self.files
                        .get(path.as_str())
                        .map(|file| Ok(file.clone()))
                        .or_else(|| comparison_entry(selected, path).transpose())
                })
                .collect::<Result<Vec<_>, _>>()?;
            git_index(
                selected,
                limits,
                (&files, &self.visibility),
                &self.inclusion,
                &self.languages,
                (cache, (cancelled, cancelled)),
                &|path| asked.contains(path),
            )?
        } else if let Some(index) = published.filter(|index| self.root == index.root()) {
            SideIndex::Published(index)
        } else {
            SideIndex::Selected(self.read_saved(limits, &asked, (cache, cancelled))?)
        };
        let working = if let (Some(forms), Some(policy)) = (&forms, &self.policy) {
            let saved = stored_forms::SavedFiles {
                index: index.index(),
                policy,
                is_published: matches!(index, SideIndex::Published(_)),
            };
            forms.read(saved, paths, self.snapshot.as_ref())?
        } else {
            BTreeMap::new()
        };
        let known = published.filter(|known| !std::ptr::eq(*known, index.index()));
        let templates = templates_by_component(std::iter::once(index.index()).chain(known));
        let mut lacks_template = false;
        let mut selected_paths = paths.clone();
        let mut pending = paths.iter().cloned().collect::<Vec<_>>();
        while let Some(path) = pending.pop() {
            for dependent in index.index().binding_dependents(&path) {
                if selected_paths.insert(dependent.to_owned()) {
                    pending.push(dependent.to_owned());
                }
            }
            for template in templates.get(&path).into_iter().flatten() {
                // A component can name a file that the source policy leaves out.
                if visible.includes(template) && selected_paths.insert(template.clone()) {
                    lacks_template |= matches!(index, SideIndex::Selected(_));
                    pending.push(template.clone());
                }
            }
        }
        Ok(Side {
            index,
            working,
            selector: self.selector.clone(),
            repository: self.repository.clone(),
            policy: self.policy.clone(),
            paths: selected_paths,
            lacks_template,
            selected: self.selected.clone(),
            git_coverage: std::cell::RefCell::default(),
            files: std::rc::Rc::clone(&self.files),
            visible,
        })
    }
    /// The pattern that names the file at `path` below this side's root. A glob character in
    /// the path stands for itself.
    fn pattern(&self, path: &str) -> String {
        let below = self
            .root
            .strip_prefix(self.visibility.pattern_root(&self.root))
            .unwrap_or(Path::new(""));
        let mut names = below
            .iter()
            .map(|name| name.to_string_lossy())
            .collect::<Vec<_>>();
        names.push(path.into());
        let mut pattern = String::new();
        for character in names.join("/").chars() {
            if r"\*?[]{}!#".contains(character) {
                pattern.push('\\');
            }
            pattern.push(character);
        }
        pattern
    }

    fn read_saved(
        &self,
        limits: WorkspaceIndexLimits,
        paths: &std::collections::BTreeSet<String>,
        (cache, cancelled): (
            &rift_index::WorkspaceContentCache,
            &(dyn Fn() -> bool + Sync),
        ),
    ) -> Result<Box<WorkspaceIndex>, RiftError> {
        let selected = paths
            .iter()
            .map(|path| ProjectPath::new(path.clone()))
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        let visible = rift_index::RevisionPaths::build(&self.root, &self.visibility)?;
        let mut includes = paths.clone();
        includes.extend(
            paths
                .iter()
                .flat_map(|path| rift_index::module_context_paths(path))
                .filter(|path| visible.includes(path)),
        );
        loop {
            let includes_below = includes.iter().map(|path| self.pattern(path)).collect();
            let visibility = self.visibility.clone().with_include(includes_below);
            let index = WorkspaceIndex::build_declarations(
                &self.root,
                limits,
                &visibility,
                &self.inclusion,
                &self.languages,
                (cache, cancelled),
            )?;
            let requested = index.selected_module_sources(
                &selected,
                (
                    &|path| {
                        visible.includes(path) && self.root.join(self.stored_name(path)).is_file()
                    },
                    &|folder| saved_names(self, folder, cancelled),
                ),
            )?;
            let previous = includes.len();
            includes.extend(requested.iter().map(|path| path.as_str().to_owned()));
            if previous == includes.len() {
                break Ok(Box::new(index));
            }
        }
    }
}

/// Names of the files and folders directly in `folder` below `root`: none when no folder is
/// there. A folder closed to this process has none either: an index of `root` holds none of its
/// files, and its warning names the folder.
fn saved_names(
    side: &SelectedSide,
    folder: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<String>, RiftError> {
    use std::io::ErrorKind::{NotADirectory, NotFound, PermissionDenied};
    let unread = |error: std::io::Error| {
        errors::server::read_storage()
            .operation("list source folder")
            .path(folder)
            .io(error)
            .error()
    };
    let mut folders = std::collections::BTreeSet::from([folder]);
    if !folder.is_ascii() {
        let prefix = format!("{folder}/");
        for (path, stored) in side
            .saved_names
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
        {
            if cancelled() {
                return errors::server::read_cancelled().fail();
            }
            let depth = path[folder.len()..].matches('/').count();
            if let Some((parent, _)) = stored.rsplit_once('/') {
                folders.insert(stored.rsplitn(depth + 1, '/').last().unwrap_or(parent));
            }
        }
    }
    let mut names = Vec::new();
    for stored in folders {
        let entries = match std::fs::read_dir(side.root.join(stored)) {
            Ok(entries) => entries,
            Err(error) if matches!(error.kind(), NotFound | NotADirectory | PermissionDenied) => {
                continue;
            }
            Err(error) => return Err(unread(error)),
        };
        for entry in entries {
            if cancelled() {
                return errors::server::read_cancelled().fail();
            }
            names.extend(
                entry
                    .map_err(unread)?
                    .file_name()
                    .into_string()
                    .ok()
                    .map(|name| rift_history::served_form(&name).unwrap_or(name)),
            );
        }
    }
    Ok(names)
}

/// Each Angular component of `indexes` with the template files it names.
fn templates_by_component<'index>(
    indexes: impl Iterator<Item = &'index WorkspaceIndex>,
) -> BTreeMap<String, std::collections::BTreeSet<String>> {
    let mut templates = BTreeMap::<String, std::collections::BTreeSet<String>>::new();
    for (component, template) in indexes.flat_map(WorkspaceIndex::component_templates) {
        templates
            .entry(component.as_str().to_owned())
            .or_default()
            .insert(template.as_str().to_owned());
    }
    templates
}

/// The commit or the staged files that `selector` names, and none for saved files. A revision
/// becomes the id of its commit.
fn selected_state(
    repository: Repository,
    selector: &mut LocalState,
) -> Result<Option<GitSourceSelection>, RiftError> {
    let state = if let Some(revision) = selector.revision.as_deref() {
        let revision = repository.resolve(revision)?;
        selector.revision = Some(revision.commit_id());
        GitSourceState::Commit(revision)
    } else if selector.cached {
        GitSourceState::Index
    } else {
        return Ok(None);
    };
    let selected = repository.select_source(state, selector.submodule.as_deref())?;
    Ok(Some(selected))
}

/// The rules that show the saved files below `root`: those that `published` was built with, if
/// this checkout is served.
fn saved_policy(
    root: &Path,
    published: Option<&ReadService>,
    limits: WorkspaceIndexLimits,
    (visibility, inclusion, languages): (
        &SourceVisibility,
        &TextFileInclusion,
        &LanguageFileSelections,
    ),
) -> Result<std::sync::Arc<rift_index::WorkspaceSourcePolicy>, RiftError> {
    if let Some(published) = published {
        return published
            .source_policy_handle()
            .ok_or_else(|| unavailable("saved source policy"));
    }
    let policy = rift_index::WorkspaceSourcePolicy::build_with_languages(
        root, limits, visibility, inclusion, languages,
    )?;
    Ok(std::sync::Arc::new(policy))
}

/// The stamp of each saved file below `root` that `policy` shows, and the folders there that this
/// process cannot read.
fn saved_identities(
    root: &Path,
    published: Option<&ReadService>,
    policy: &rift_index::WorkspaceSourcePolicy,
    snapshot: Option<&rift_history::GitIndexSnapshot>,
    saved_names: &mut BTreeMap<String, String>,
) -> Result<(BTreeMap<String, Stamp>, std::collections::BTreeSet<String>), RiftError> {
    let mut identities = BTreeMap::new();
    let index = published.map(ReadService::index);
    let (paths, folders) = if let Some(index) = index {
        let folders = index.warnings().iter().filter_map(|warning| match warning {
            rift_index::WorkspaceIndexWarning::UnreadableFolder(folder) => Some(folder.clone()),
            _ => None,
        });
        // A dependency input can be held without being searchable. Omitting its
        // record here would report a tracked file as deleted on every comparison.
        let paths = index
            .held_record_paths()
            .cloned()
            .chain(
                index
                    .warnings()
                    .iter()
                    .map(|warning| warning.path().clone()),
            )
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        (paths, folders.collect())
    } else {
        policy.visible_paths_and_closed_folders()?
    };
    let mut closed = folders
        .iter()
        .map(|folder| {
            closed_folder_of(root, folder.stored_name())
                .unwrap_or_else(|| folder.as_str().to_owned())
        })
        .collect::<std::collections::BTreeSet<_>>();
    for project_path in paths {
        let path = project_path.as_str().to_owned();
        let held = index.and_then(|index| index.captured_file_identity(&project_path));
        // Captured files already passed this publication's source policy.
        if held.is_none() && !policy.visible(&root.join(project_path.stored_name())) {
            continue;
        }
        let stamp = match held {
            Some(identity) => Some(Stamp::from(identity)),
            None => saved_stamp(root, project_path.stored_name(), snapshot),
        };
        match stamp {
            Some(stamp) => {
                if path != project_path.stored_name() {
                    saved_names.insert(path.clone(), project_path.stored_name().to_owned());
                }
                identities.insert(path, stamp);
            }
            None => closed.extend(closed_folder_of(root, project_path.stored_name())),
        }
    }
    Ok((identities, closed))
}

/// The outermost folder above the saved `path` that lets this process look at nothing in it, also
/// where that folder still names its files.
fn closed_folder_of(root: &Path, path: &str) -> Option<String> {
    let is_denied = |path: &str| {
        std::fs::symlink_metadata(root.join(path))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
    };
    let (mut entry, mut closed) = (path, None);
    while is_denied(entry)
        && let Some((folder, _)) = entry.rsplit_once('/')
    {
        closed = Some(folder);
        entry = folder;
    }
    closed.map(|name| rift_history::served_form(name).unwrap_or_else(|| name.to_owned()))
}

/// The stamp of the saved file at `path`, and none when no file is found there. Nothing is
/// known of a file that this process cannot open, so it is compared and named.
fn saved_stamp(
    root: &Path,
    path: &str,
    snapshot: Option<&rift_history::GitIndexSnapshot>,
) -> Option<Stamp> {
    let absolute = root.join(path);
    let Ok(file) = std::fs::File::open(&absolute) else {
        // Nothing is found in a folder closed to this process, which is named itself.
        let metadata = std::fs::symlink_metadata(&absolute).ok()?;
        return metadata.is_file().then_some(Stamp::Unknown);
    };
    if let Some(proven) = snapshot.and_then(|snapshot| snapshot.blob(path, &file)) {
        return Some(Stamp::from(proven));
    }
    Some(file.metadata().map_or(Stamp::Unknown, |metadata| {
        Stamp::Stat(rift_core::FileStat::of(&metadata))
    }))
}

struct WorkingFile {
    text: String,
    /// Declaration and item range in `text` of each declaration of the indexed file.
    ranges: BTreeMap<(u64, u64), (rift_syntax::ByteRange, rift_syntax::ByteRange)>,
}
impl WorkingFile {
    /// The text of `bytes`, with the declarations of `file` where its language is known.
    fn parse(
        index: &WorkspaceIndex,
        file: Option<&rift_index::IndexedFile>,
        bytes: Vec<u8>,
    ) -> Option<Self> {
        let text = String::from_utf8(bytes).ok()?;
        let Some(file) = file else {
            let ranges = BTreeMap::new();
            return Some(Self { text, ranges });
        };
        let provider = index
            .language_policy()
            .syntax_provider_for(Path::new(file.path().as_str()))
            .ok()??;
        let document = provider
            .analyze(
                rift_syntax::SyntaxSource {
                    path: file.path(),
                    text: &text,
                    identity: Some(file.file_key()),
                },
                index.limits().syntax(),
            )
            .ok()?;
        let converted = document
            .symbols()
            .iter()
            .map(|symbol| {
                (
                    (
                        symbol.qualified_name.as_str(),
                        symbol.declaration_ordinal,
                        symbol.kind,
                    ),
                    (symbol.range, symbol.item_range),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let ranges = file
            .syntax()
            .symbols()
            .iter()
            .map(|symbol| {
                let range = converted.get(&(
                    symbol.qualified_name.as_str(),
                    symbol.declaration_ordinal,
                    symbol.kind,
                ))?;
                Some(((symbol.range.start, symbol.range.end), *range))
            })
            .collect::<Option<BTreeMap<_, _>>>()?;
        Some(Self { text, ranges })
    }
}

impl Side<'_> {
    /// Compares no file that this side and `other` read from one index in memory: its
    /// declarations are the same ones on both sides, so none of them changed or moved.
    fn leave_out_shared(&mut self, other: &mut Self) {
        let shared = self
            .paths
            .iter()
            .filter(|path| self.shares(other, path))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        self.paths.retain(|path| !shared.contains(path));
        other.paths.retain(|path| !shared.contains(path));
    }

    /// Whether this side and `other` read the file at `path` from one index in memory. A file
    /// of which Git stores other bytes than a side holds is not shared.
    fn shares(&self, other: &Self, path: &str) -> bool {
        !self.working.contains_key(path)
            && !other.working.contains_key(path)
            && ProjectPath::new(path)
                .is_ok_and(|path| self.index.index().shares_file(other.index.index(), &path))
    }

    /// The compared paths below `folder`.
    fn paths_below(&self, folder: &ProjectPath) -> impl Iterator<Item = &String> {
        let prefix = format!("{}/", folder.as_str());
        self.paths
            .range(prefix.clone()..)
            .take_while(move |path| path.starts_with(&prefix))
    }

    /// Whether `warning` names a compared path, or a closed folder that holds one.
    fn warns_of_compared(&self, warning: &rift_index::WorkspaceIndexWarning) -> bool {
        self.paths.contains(warning.path().as_str())
            || matches!(
                warning,
                rift_index::WorkspaceIndexWarning::UnreadableFolder(folder)
                    if self.paths_below(folder).next().is_some()
            )
    }

    /// Whether the rules of this side leave the file at `path` out.
    fn leaves_out(&self, path: &ProjectPath) -> bool {
        !self.visible.includes(path.as_str())
            || self.policy.as_ref().is_some_and(|policy| {
                let index = self.index.index();
                let path = index.text_file(path).map_or(path, |file| file.path());
                let file = index.root().join(path.stored_name());
                !policy.visible(&file)
            })
    }

    /// Share only Git's answer. File and declaration warnings are distinct.
    fn git_covers(&self, path: &ProjectPath) -> bool {
        self.selected.as_ref().is_none_or(|selected| {
            *self
                .git_coverage
                .borrow_mut()
                .entry(path.clone())
                .or_insert_with(|| selected.covers(path.as_str()))
        })
    }

    /// Whether this side knows all that the file at `path` declares.
    fn covers(&self, path: &ProjectPath, coverage: &Coverage) -> bool {
        !coverage.unknown
            && !self.leaves_out(path)
            && self.git_covers(path)
            && !coverage.paths.contains(path)
    }

    /// The compared files that this side holds with a known language.
    fn files(&self) -> impl Iterator<Item = &rift_index::IndexedFile> {
        let index = self.index.index();
        self.paths
            .iter()
            .filter_map(|path| ProjectPath::new(path.clone()).ok())
            .filter_map(|path| index.file(&path))
    }

    fn declaration_text<'a>(
        &'a self,
        file: &'a rift_index::IndexedFile,
        range: rift_syntax::ByteRange,
    ) -> Option<&'a str> {
        let (text, range) = match self.working.get(file.path().as_str()) {
            Some(Some(working)) => (
                working.text.as_str(),
                working.ranges.get(&(range.start, range.end))?.0,
            ),
            Some(None) => return None,
            None => (file.source(), range),
        };
        text.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
    }

    /// The text and item offset that determine a declaration's line.
    fn declaration_start<'a>(
        &'a self,
        file: &'a rift_index::IndexedFile,
        symbol: &rift_syntax::SyntaxSymbol,
    ) -> Option<(&'a str, u64)> {
        let (text, start) = match self.working.get(file.path().as_str()) {
            Some(Some(working)) => (
                working.text.as_str(),
                working
                    .ranges
                    .get(&(symbol.range.start, symbol.range.end))?
                    .1
                    .start,
            ),
            Some(None) => return None,
            None => (file.source(), symbol.item_range.start),
        };
        Some((text, start))
    }

    #[rift_tracing::timed("change.rows", component = "change")]
    fn rows(&self, cancelled: &dyn Fn() -> bool) -> Result<SideRows<'_>, RiftError> {
        let index = self.index.index();
        let mut addresses = NameAddresses::default();
        let mut sources = BTreeMap::new();
        // A file whose framework context is unresolved still holds every declaration.
        let mut coverage = Coverage {
            paths: index
                .warnings()
                .iter()
                .filter(|warning| warning.leaves_declarations_out())
                .filter(|warning| self.paths.contains(warning.path().as_str()))
                .map(|warning| warning.path().clone())
                .collect(),
            unknown: false,
        };
        // A closed folder is named itself, and none of its files is known to be gone.
        coverage.paths.extend(
            index
                .denied_paths()
                .flat_map(|folder| self.paths_below(folder))
                .map(|path| ProjectPath::new(path.clone()))
                .collect::<Result<Vec<_>, _>>()?,
        );
        if let Some(selected) = &self.selected {
            coverage.paths.extend(
                selected
                    .uncovered_paths()
                    .into_iter()
                    .filter(|path| self.paths.contains(path))
                    .map(ProjectPath::new)
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        let files = self.files().collect::<Vec<_>>();
        let count = files.iter().map(|file| file.syntax().symbols().len()).sum();
        let mut rows = Vec::with_capacity(count);
        let mut symbols = Vec::with_capacity(count);
        for file in &files {
            for symbol in file.syntax().symbols() {
                let range = symbol.item_range;
                symbols.push(((file.path().as_str(), range.start, range.end), symbol));
            }
        }
        // The last symbol at an identical range supplies the declaration.
        symbols.sort_by_key(|&(key, _)| key);
        for layer in index.graph_layers() {
            let graph = layer.graph();
            let mut records = Vec::with_capacity(count);
            for file in &files {
                records.extend(layer.file_records(file.path()));
            }
            records.sort_unstable();
            records.dedup();
            for position in records {
                go_on(cancelled)?;
                let Some((_, owner)) = graph.record_state(position) else {
                    continue;
                };
                for member in graph
                    .record_contributions(position)
                    .filter(|member| member.facts().is_some())
                {
                    let Some(source) = member.source() else {
                        coverage.unknown = true;
                        continue;
                    };
                    if !layer.answers(source.unit()) {
                        continue;
                    }
                    let path = ProjectPath::new(source.unit().key().as_str().to_owned())?;
                    if !self.paths.contains(path.as_str()) {
                        continue;
                    }
                    let Some(file) = index.file(&path) else {
                        coverage.paths.insert(path);
                        continue;
                    };
                    let key = (path.as_str(), source.range().start(), source.range().end());
                    let end = symbols.partition_point(|&(found, _)| found <= key);
                    let Some(&(_, symbol)) =
                        symbols[..end].last().filter(|(found, _)| *found == key)
                    else {
                        if !addresses.note(&path, member, owner) {
                            coverage.paths.insert(path);
                        }
                        continue;
                    };
                    let identity = match self.files.get(path.as_str()) {
                        Some(file) => Stamp::Blob(file.blob()),
                        None => index
                            .captured_file_identity(&path)
                            .map_or(Stamp::Unknown, Stamp::from),
                    };
                    let address = match sources.entry(file.path()) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(std::rc::Rc::new(self.selector.source(path.as_str())?))
                        }
                    };
                    let range = symbol.range;
                    let text = self.declaration_text(file, range);
                    if text.is_none() {
                        coverage.paths.insert(path.clone());
                    }
                    rows.push(Row {
                        text,
                        owner,
                        member,
                        stamp: identity,
                        matched: SymbolMatch {
                            file,
                            symbol,
                            rank: rift_ranking::IdentifierMatchClass::Substring.into(),
                        },
                        source: std::rc::Rc::clone(address),
                        range: file.original_range(rift_protocol::read::TextRange {
                            start: source.range().start(),
                            end: source.range().end(),
                        }),
                        line: None,
                    });
                }
            }
        }
        drop(symbols);
        // The graph is in record order. Visit only the requested offsets
        // in source order without disturbing the order used to break ties.
        let mut positions = rows
            .iter_mut()
            .filter_map(|row| {
                let SymbolMatch { file, symbol, .. } = row.matched;
                let (text, start) = self.declaration_start(file, symbol)?;
                Some((file.path(), start, text, &mut row.line))
            })
            .collect::<Vec<_>>();
        positions.sort_unstable_by_key(|&(path, start, ..)| (path, start));
        let mut lines = OrderedLines::default();
        for (path, start, text, line) in positions {
            *line = Some(lines.line(path.as_str(), text, start));
        }
        Ok(SideRows {
            rows,
            addresses,
            coverage,
        })
    }
}

/// What one side holds of the compared files.
#[derive(Default)]
struct SideRows<'a> {
    rows: Vec<Row<'a>>,
    addresses: NameAddresses,
    coverage: Coverage,
}

#[derive(Default)]
struct Coverage {
    paths: std::collections::BTreeSet<ProjectPath>,
    unknown: bool,
}
impl Coverage {
    fn complete(&self) -> bool {
        !self.unknown && self.paths.is_empty()
    }
}

fn comparison_entry(
    selected: &GitSourceSelection,
    path: &str,
) -> Result<Option<rift_history::TreeFile>, RiftError> {
    match selected.entry(path) {
        Err(error)
            if [
                errors::server::read_source_conflict::SLUG,
                errors::server::read_source_unavailable::SLUG,
            ]
            .contains(&error.slug()) =>
        {
            Ok(None)
        }
        entry => entry,
    }
}

/// Refuses the comparison once nobody waits for its answer.
fn go_on(cancelled: &dyn Fn() -> bool) -> Result<(), RiftError> {
    if cancelled() {
        return errors::server::read_cancelled().fail();
    }
    Ok(())
}

fn unavailable(path: &str) -> RiftError {
    errors::server::read_source_unavailable().path(path).error()
}

fn git_index<'a>(
    selected: &GitSourceSelection,
    limits: WorkspaceIndexLimits,
    inventory: (&[rift_history::TreeFile], &SourceVisibility),
    inclusion: &TextFileInclusion,
    languages: &LanguageFileSelections,
    (cache, signals): (
        &rift_index::WorkspaceContentCache,
        rift_index::BuildSignals<'_>,
    ),
    selection: &dyn Fn(&str) -> bool,
) -> Result<SideIndex<'a>, RiftError> {
    rift_tracing::traced!(component = "change", operation = "change.index", {
        let cache = cache.clone();
        let index = WorkspaceIndex::at_source_selection(
            selected,
            limits,
            inventory,
            (inclusion, languages),
            cache,
            selection,
            signals,
        )?;
        Ok(SideIndex::Selected(Box::new(index)))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stamp {
    Blob(GitBlobId),
    Stat(rift_core::FileStat),
    Unknown,
}
impl Stamp {
    /// Whether two sides hold the same file: none on both, or one known to be the same.
    fn is_same(before: Option<&Self>, after: Option<&Self>) -> bool {
        before == after && before != Some(&Self::Unknown)
    }
}
impl From<FileIdentity> for Stamp {
    fn from(identity: FileIdentity) -> Self {
        match identity {
            FileIdentity::Blob { id, .. } => Self::Blob(id),
            FileIdentity::Stat(stat) => Self::Stat(stat),
        }
    }
}
struct Row<'a> {
    owner: Option<&'a SymbolAddress>,
    member: &'a Contribution,
    stamp: Stamp,
    text: Option<&'a str>,
    matched: SymbolMatch<'a>,
    source: std::rc::Rc<rift_protocol::read::SourceAddress>,
    range: rift_protocol::read::TextRange,
    line: Option<u64>,
}
impl<'a> Row<'a> {
    /// The file and the position this declaration begins at.
    fn place(&self) -> (&'a ProjectPath, u64) {
        (self.matched.file.path(), self.matched.symbol.range.start)
    }

    fn order_key(&self) -> impl Ord + '_ {
        (
            self.matched.file.path(),
            self.matched.symbol.range.start,
            self.matched.symbol.range.end,
            &self.matched.symbol.name,
            self.owner,
            self.reference(),
        )
    }

    /// The ranged spelling, the path and selectors it owns, and a copied
    /// binding. The public symbol name stays shared.
    fn identity_bytes(&self) -> usize {
        let source = self
            .source
            .unit_str()
            .len()
            .saturating_mul(2)
            .saturating_add(self.source.selectors().count() * size_of::<(String, String)>())
            // The two byte offsets, the '#' and the '-' in the ranged spelling.
            .saturating_add(2 * (u64::MAX.ilog10() as usize + 1) + 2);
        source.saturating_add(
            self.member
                .candidate_binding()
                .map_or(0, get_size2::GetSize::get_heap_size),
        )
    }

    /// Only changes need an owned binding and a ranged address.
    fn identity(&self) -> Result<ChangeIdentity, RiftError> {
        Ok(ChangeIdentity {
            fqdn: self.owner.cloned(),
            source: self.source.with_range(self.range.clone())?,
            line: self.line,
            binding: self.member.candidate_binding().cloned(),
        })
    }

    fn reference(&self) -> &'a ContributionReference {
        self.member.key().reference()
    }
    fn bytes(&self) -> Option<&'a str> {
        self.text
    }
    fn symbol_key(&self) -> Option<(&'a SymbolAddress, &'a rift_core::ProviderId)> {
        Some((self.owner?, self.reference().provider()))
    }
    fn blob_key(&self) -> Option<(GitBlobId, SourceRange, &'a rift_core::ProviderId)> {
        let blob = match self.stamp {
            Stamp::Blob(blob) => blob,
            Stamp::Stat(_) | Stamp::Unknown => return None,
        };
        Some((
            blob,
            self.member.source()?.range(),
            self.reference().provider(),
        ))
    }
    fn differs(&self, next: &Self) -> Option<bool> {
        let same_bytes = (self.stamp != Stamp::Unknown && self.stamp == next.stamp)
            || self.bytes()? == next.bytes()?;
        Some(
            !same_bytes
                || self.owner != next.owner
                || self.member.candidate_binding() != next.member.candidate_binding()
                || self.member.facts() != next.member.facts()
                || self.matched.file.path() != next.matched.file.path(),
        )
    }
}

struct Compared {
    before: Option<usize>,
    after: Option<usize>,
    kind: Option<ChangeKind>,
}
fn compare<'a>(
    (before, after): (&[Row<'a>], &[Row<'a>]),
    same_repository: bool,
    before_covered: impl Fn(&Row<'a>) -> bool,
    after_covered: impl Fn(&Row<'a>) -> bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Compared>, RiftError> {
    rift_tracing::traced!(component = "change", operation = "change.compare", {
        let mut pairs = Pairs {
            before: vec![None; before.len()],
            after: vec![false; after.len()],
        };
        if same_repository {
            let mut runs = Runs {
                before,
                after,
                left: (0..before.len()).collect(),
                right: (0..after.len()).collect(),
            };
            runs.pair(|row| Some(row.reference()), unique, &mut pairs);
            go_on(cancelled)?;
            runs.pair(Row::symbol_key, unique, &mut pairs);
            go_on(cancelled)?;
            runs.pair(Row::blob_key, unique, &mut pairs);
            go_on(cancelled)?;
            // For moves between changed blobs, compare the captured slices in place.
            runs.pair(
                |row| Some((row.bytes()?, row.reference().provider())),
                unique,
                &mut pairs,
            );
            go_on(cancelled)?;
            runs.pair_parts(&mut pairs);
        }
        // Coverage reads the opposite Git tree. It is the same for every
        // unmatched declaration in the file, including an unknown result.
        let mut covered = BTreeMap::new();
        let mut changes = Vec::with_capacity(before.len() + after.len());
        for (position, row) in before.iter().enumerate() {
            go_on(cancelled)?;
            if let Some(next) = pairs.before[position] {
                let kind = match row.differs(&after[next]) {
                    Some(false) => continue,
                    Some(true) => Some(ChangeKind::Modified),
                    None => None,
                };
                changes.push(Compared {
                    before: Some(position),
                    after: Some(next),
                    kind,
                });
            } else {
                changes.push(Compared {
                    before: Some(position),
                    after: None,
                    kind: covered
                        .entry(row.place().0)
                        .or_insert_with(|| after_covered(row))
                        .then_some(ChangeKind::Removed),
                });
            }
        }
        covered.clear();
        for (position, row) in after
            .iter()
            .enumerate()
            .filter(|(position, _)| !pairs.after[*position])
        {
            go_on(cancelled)?;
            changes.push(Compared {
                before: None,
                after: Some(position),
                kind: covered
                    .entry(row.place().0)
                    .or_insert_with(|| before_covered(row))
                    .then_some(ChangeKind::Added),
            });
        }
        changes.sort_by_key(|change| {
            change
                .after
                .map(|position| &after[position])
                .or_else(|| change.before.map(|position| &before[position]))
                .map(Row::order_key)
        });
        Ok(changes)
    })
}

struct Pairs {
    before: Vec<Option<usize>>,
    after: Vec<bool>,
}

/// Two reusable runs of positions. Keys borrow the declarations, including
/// nested source ranges which can overlap almost completely.
struct Runs<'rows, 'a> {
    before: &'rows [Row<'a>],
    after: &'rows [Row<'a>],
    left: Vec<usize>,
    right: Vec<usize>,
}

fn unique(left: &mut [usize], right: &mut [usize]) -> bool {
    left.len() == 1 && right.len() == 1
}

impl<'a> Runs<'_, 'a> {
    /// Match equal runs of the still unpaired positions. Keep rows without
    /// a key for later passes, but never pair two missing keys.
    fn pair<Key: Ord>(
        &mut self,
        key: impl Fn(&Row<'a>) -> Option<Key>,
        accept: impl Fn(&mut [usize], &mut [usize]) -> bool,
        pairs: &mut Pairs,
    ) {
        self.left.retain(|&i| pairs.before[i].is_none());
        self.right.retain(|&i| !pairs.after[i]);
        if self.left.is_empty() || self.right.is_empty() {
            return;
        }
        let left = |i: usize| key(&self.before[i]);
        let right = |i: usize| key(&self.after[i]);
        // Position breaks ties in the original declaration order.
        self.left.sort_unstable_by_key(|&i| (left(i), i));
        self.right.sort_unstable_by_key(|&i| (right(i), i));
        let mut next = self
            .right
            .chunk_by_mut(|&a, &b| right(a) == right(b))
            .peekable();
        for group in self.left.chunk_by_mut(|&a, &b| left(a) == left(b)) {
            let Some(wanted) = left(group[0]) else {
                continue;
            };
            while next
                .peek()
                .is_some_and(|run| right(run[0]).as_ref() < Some(&wanted))
            {
                next.next();
            }
            if let Some(found) = next.next_if(|run| right(run[0]).as_ref() == Some(&wanted))
                && accept(group, found)
            {
                for (&from, &to) in group.iter().zip(found.iter()) {
                    pairs.before[from] = Some(to);
                    pairs.after[to] = true;
                }
            }
        }
    }

    /// Pair parts of a symbol in source order only when they moved together
    /// and did not join parts already present in the destination file.
    fn pair_parts(&mut self, pairs: &mut Pairs) {
        let (before, after) = (self.before, self.after);
        if pairs.before.iter().all(Option::is_some) || pairs.after.iter().all(|&taken| taken) {
            return;
        }
        let mut held = before
            .iter()
            .filter_map(|row| Some((row.owner?, row.matched.file.path())))
            .collect::<Vec<_>>();
        held.sort_unstable();
        self.pair(
            Row::symbol_key,
            |left, right| {
                let (Some(from), Some(to)) = (one_file(before, left), one_file(after, right))
                else {
                    return false;
                };
                if from != to
                    && before[left[0]]
                        .owner
                        .is_some_and(|owner| held.binary_search(&(owner, to)).is_ok())
                {
                    return false;
                }
                left.sort_unstable_by_key(|&i| (before[i].order_key(), i));
                right.sort_unstable_by_key(|&i| (after[i].order_key(), i));
                true
            },
            pairs,
        );
    }
}

/// The file all rows at `positions` lie in: none when they lie in several, or are none.
fn one_file<'row>(rows: &'row [Row<'_>], positions: &[usize]) -> Option<&'row ProjectPath> {
    let mut paths = positions
        .iter()
        .map(|&position| rows[position].matched.file.path());
    let first = paths.next()?;
    paths.all(|path| path == first).then_some(first)
}

/// The declarations of both sides, and those of them that differ.
struct ComparedRows<'a> {
    before: SideRows<'a>,
    after: SideRows<'a>,
    changes: Vec<Compared>,
}

impl ComparedRows<'_> {
    fn identity_bytes(&self, change: &Compared) -> usize {
        let before = change
            .before
            .map_or(0, |i| self.before.rows[i].identity_bytes());
        let after = change
            .after
            .map_or(0, |i| self.after.rows[i].identity_bytes());
        before.saturating_add(after)
    }

    /// Unknown changes affect completeness but occupy no answer rows.
    fn reserve_answer(
        &self,
        charge: Option<&Charge<'_>>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<usize, RiftError> {
        let mut count = 0;
        let mut bytes = 0_usize;
        for change in self.changes.iter().filter(|change| change.kind.is_some()) {
            count += 1;
            if charge.is_some() {
                go_on(cancelled)?;
                bytes = bytes
                    .saturating_add(size_of::<rift_history_store::ContributionRecord>())
                    .saturating_add(self.identity_bytes(change));
            }
        }
        if bytes > 0
            && let Some(charge) = charge
        {
            charge(bytes, 0)?;
            go_on(cancelled)?;
        }
        Ok(count)
    }

    fn wire(&self, change: &Compared) -> Result<Option<ContributionChange>, RiftError> {
        change.wire(&self.before.rows, &self.after.rows)
    }

    /// The row a change is listed at: that of the side compared to, where it has one.
    fn shown(&self, change: &Compared) -> Option<&Row<'_>> {
        change
            .after
            .map(|position| &self.after.rows[position])
            .or_else(|| change.before.map(|position| &self.before.rows[position]))
    }

    /// Whether each change is known. A comparison names the first file it could not read.
    /// History compares declarations alone and reports the paths with the index warnings.
    fn settle(&self, names: Option<&[NameChange<'_>]>) -> bool {
        let (before, after) = (&self.before.coverage, &self.after.coverage);
        let complete = before.complete()
            && after.complete()
            && self.changes.iter().all(|change| change.kind.is_some())
            && names.is_none_or(|names| names.iter().all(|change| change.kind.is_some()));
        if !complete {
            let files = before.paths.union(&after.paths);
            let files = files.collect::<std::collections::BTreeSet<_>>();
            rift_tracing::warn!(
                component = "change",
                operation = "change.compare",
                files = files.len(),
                example = names.and_then(|_| files.first().map(|path| path.as_str())),
                "selected source evidence cannot establish every contribution change"
            );
        }
        complete
    }
}

/// Paths left out of the declaration comparison that may have changed.
#[derive(Default)]
struct Omitted {
    sparse: std::collections::BTreeSet<String>,
    ignored: std::collections::BTreeSet<String>,
    files_only: std::collections::BTreeSet<String>,
}

struct Comparison<'a> {
    charge: Option<&'a Charge<'a>>,
    files_only: std::collections::BTreeSet<String>,
    before: Side<'a>,
    after: Side<'a>,
    /// The two states the sides were read from.
    states: [SelectedSide; 2],
    unreadable: Unreadable,
}
impl<'a> Comparison<'a> {
    fn open(
        root: &Path,
        selection: &ChangeSelection,
        reads: ComparedReads<'a>,
        limits: WorkspaceIndexLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        go_on(cancelled)?;
        let settings = captured_settings(root, selection, &mut |folder| {
            reads
                .configuration(folder)
                .map_or_else(|| crate::load_configuration(folder), Ok)
        })?;
        let mut selection = selection.clone();
        pin_sides(&mut selection, &settings)?;
        let [(first, from), (second, to)] = settings;
        let before = SelectedSide::configured(
            first,
            &from,
            &selection.from,
            reads,
            limits,
            None,
            cancelled,
        )?;
        let after =
            SelectedSide::configured(second, &to, &selection.to, reads, limits, None, cancelled)?;
        Self::compare([before, after], reads, limits, cancelled)
    }

    fn compare(
        [mut before, mut after]: [SelectedSide; 2],
        reads: ComparedReads<'a>,
        limits: WorkspaceIndexLimits,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Self, RiftError> {
        go_on(cancelled)?;
        let current = reads.current;
        let same_profile = before.selector.profile == after.selector.profile;
        let same_repository = before.repository == after.repository;
        let mut paths = before
            .identities
            .keys()
            .chain(after.identities.keys())
            .filter(|path| {
                let (before, after) = (before.identities.get(*path), after.identities.get(*path));
                !same_repository || !Stamp::is_same(before, after)
            })
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        if !same_profile {
            paths.extend(
                before
                    .identities
                    .keys()
                    .chain(after.identities.keys())
                    .cloned(),
            );
        }
        let mut omitted = Omitted::default();
        leave_out_ignored(&mut paths, (&before, &after), &mut omitted);
        let [left_kept, right_kept] = kept_under_another_name(&paths, (&before, &after))?;
        // A commit in memory is placed by what the checkout holds beside its files, build
        // outputs for one, as saved files are. One built from the repository is not, so two
        // commits are both read from memory or both built. Without a file to compare, neither
        // is needed.
        if !paths.is_empty()
            && before.is_at_hand(current)?
            && after.is_at_hand(current)?
            && !(before.hold(current, limits, cancelled)?
                && after.hold(current, limits, cancelled)?)
        {
            before.held = None;
            after.held = None;
        }
        let before_repository_form = after.selected.is_some();
        let after_repository_form = before.selected.is_some();
        let read_before =
            |paths: &_| before.read(reads, limits, paths, before_repository_form, cancelled);
        let read_after =
            |paths: &_| after.read(reads, limits, paths, after_repository_form, cancelled);
        let mut left = read_before(&paths)?;
        let mut right = read_after(&paths)?;
        // Both sides compare the same files, and each index was asked for all of them.
        loop {
            go_on(cancelled)?;
            paths.extend(left.paths.iter().chain(right.paths.iter()).cloned());
            let is_settled = |side: &Side<'_>| side.paths == paths && !side.lacks_template;
            let (is_left_settled, is_right_settled) = (is_settled(&left), is_settled(&right));
            if is_left_settled && is_right_settled {
                // A compared file can bring in an ignored one that depends on it.
                leave_out_ignored(&mut left.paths, (&before, &after), &mut omitted);
                right.paths.clone_from(&left.paths);
                let unreadable = Unreadable::of(&left.paths, [&before, &after], [&left, &right]);
                // A folder of files can have become a submodule, or the other way round.
                let is_left_out = |path: &str, state: &SelectedSide| {
                    submodules::is_below(path, &state.submodules)
                };
                left.paths
                    .retain(|path| !left_kept.contains(path) && !is_left_out(path, &before));
                right
                    .paths
                    .retain(|path| !right_kept.contains(path) && !is_left_out(path, &after));
                warn_ignored(&omitted.ignored);
                warn_sparse(&omitted.sparse);
                if same_repository && same_profile {
                    left.leave_out_shared(&mut right);
                }
                break Ok(Self {
                    charge: reads.listing,
                    before: left,
                    after: right,
                    files_only: omitted.files_only,
                    states: [before, after],
                    unreadable,
                });
            }
            if !is_left_settled {
                left = read_before(&paths)?;
            }
            if !is_right_settled {
                right = read_after(&paths)?;
            }
        }
    }

    fn warnings(&self) -> Result<Vec<rift_protocol::read::ReadWarning>, RiftError> {
        let folders = self.unreadable.folder_warnings()?;
        let mut warnings = crate::read::selected_source_warnings(folders.iter());
        for side in [&self.before, &self.after] {
            warnings.extend(crate::read::selected_source_warnings(
                side.index
                    .index()
                    .warnings()
                    .iter()
                    .filter(|warning| !self.unreadable.names(warning.path().as_str()))
                    .filter(|warning| side.warns_of_compared(warning)),
            ));
        }
        Ok(warnings)
    }

    /// All changes before the live submodule checks and pagination.
    fn answer(
        &self,
        bytes_max: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CommitComparison, RiftError> {
        let (rows, names) = self.changes(cancelled)?;
        let complete = rows.settle(Some(&names));
        let count = rows.reserve_answer(self.charge, cancelled)?;
        if let Ok(result) = COMMIT_HITS.try_with(|hits| {
            let positions = hit_positions(&rows, &names, cancelled)?;
            self.hits(&rows, in_file_order(positions), true, cancelled)
                .map(|rows| hits.set(rows))
        }) {
            result?;
        }
        let files = files::changed(self, (&rows, &names), bytes_max, cancelled)?;
        let mut warnings = self.warnings()?;
        let files = files
            .iter()
            .map(|(path, change)| ((path, 0), change.clone()));
        let names = names
            .iter()
            .filter_map(|change| Some((change.place()?, change.wire()?)));
        let mut changes = Vec::with_capacity(files.len() + count);
        changes.extend(files);
        for change in &rows.changes {
            if let (Some(row), Some(wire)) = (rows.shown(change), rows.wire(change)?) {
                changes.push((row.place(), wire));
            }
        }
        changes.extend(names);
        // A changed TOML table may cover the whole edit. Its path still
        // needs a warning even when it replaces the separate file entry.
        let manifests = [&self.before, &self.after]
            .into_iter()
            .flat_map(|side| side.index.index().rust_manifest_errors())
            .filter(|(path, _)| changes.iter().any(|((changed, _), _)| changed == path))
            .collect::<std::collections::BTreeSet<_>>();
        warnings.extend(manifests.into_iter().map(|(path, line)| {
            rift_protocol::read::ReadWarning::ManifestSyntax {
                path: path.as_str().to_owned(),
                line: line as u64,
            }
        }));
        // The entry of a file comes before those of its symbols.
        let mut changes = in_file_order(changes);
        changes.extend(self.unreadable.changes(self, &rows)?);
        go_on(cancelled)?;
        Ok(CommitComparison {
            changes,
            warnings,
            complete,
            submodules: Default::default(),
        })
    }

    /// The declarations that differ, and the re-exported names that do.
    fn changes(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(ComparedRows<'_>, Vec<NameChange<'_>>), RiftError> {
        let rows = compare_sides(Some(&self.before), &self.after, self.charge, cancelled)?;
        go_on(cancelled)?;
        let names = reexports::changed(
            (&self.before, &rows.before),
            (&self.after, &rows.after),
            cancelled,
        )?;
        Ok((rows, names))
    }
}

fn compare_sides<'a>(
    before_side: Option<&'a Side<'_>>,
    after_side: &'a Side<'_>,
    charge: Option<&Charge<'_>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<ComparedRows<'a>, RiftError> {
    let mut estimate = 0_usize;
    if let Some(charge) = charge {
        // Count only the selected files. The temporary symbol positions
        // are gone by the time the sorted runs and change positions coexist.
        for side in before_side.into_iter().chain([after_side]) {
            for file in side.files() {
                go_on(cancelled)?;
                let slots = file.syntax().symbols().len();
                let per_row = size_of::<Row<'_>>()
                    + size_of::<Option<usize>>()
                    + size_of::<usize>()
                    + 2 * size_of::<Compared>();
                estimate = estimate.saturating_add(slots.saturating_mul(per_row));
            }
        }
        if estimate != 0 {
            charge(estimate, 0)?;
            go_on(cancelled)?;
        }
    }
    let after = after_side.rows(cancelled)?;
    let before = before_side
        .map(|side| side.rows(cancelled))
        .transpose()?
        .unwrap_or_default();
    let mut changes = compare(
        (&before.rows, &after.rows),
        before_side.is_none_or(|side| side.repository == after_side.repository),
        |row| before_side.is_none_or(|side| side.covers(row.place().0, &before.coverage)),
        |row| after_side.covers(row.place().0, &after.coverage),
        cancelled,
    )?;
    // Losing the crate name changes the address, even for an untouched declaration.
    // Keep actual source edits and renames of readable crates.
    changes.retain(|change| {
        let (Some(left), Some(right), Some(prior)) = (change.before, change.after, before_side)
        else {
            return true;
        };
        let (was, now) = (&before.rows[left], &after.rows[right]);
        if was.place() != now.place() || was.bytes().is_none() || was.bytes() != now.bytes() {
            return true;
        }
        match (was.owner, now.owner) {
            (Some(id), None) => after_side
                .index
                .index()
                .unnamed_rust_manifests(id)
                .is_none(),
            (None, Some(id)) => prior.index.index().unnamed_rust_manifests(id).is_none(),
            _ => true,
        }
    });
    // The pair vectors and sort workspace have been dropped. Only the
    // declaration rows and change positions survive into the next phase.
    changes.shrink_to_fit();
    if let Some(charge) = charge {
        let retained = (before.rows.capacity() + after.rows.capacity())
            .saturating_mul(size_of::<Row<'_>>())
            .saturating_add(changes.capacity().saturating_mul(size_of::<Compared>()));
        if retained != estimate {
            charge(
                retained.saturating_sub(estimate),
                estimate.saturating_sub(retained),
            )?;
        }
    }
    Ok(ComparedRows {
        before,
        after,
        changes,
    })
}

impl Compared {
    fn wire(
        &self,
        before: &[Row<'_>],
        after: &[Row<'_>],
    ) -> Result<Option<ContributionChange>, RiftError> {
        let Some(kind) = self.kind else {
            return Ok(None);
        };
        Ok(Some(ContributionChange {
            submodule: None,
            unreadable_file: None,
            unreadable_folder: None,
            kind,
            before: self.before.map(|i| before[i].identity()).transpose()?,
            after: self.after.map(|i| after[i].identity()).transpose()?,
        }))
    }
}

/// Compares captured committed contributions through the same kernel as local reads.
///
/// `cancelled` is asked before each compared file is read and before the comparison.
///
/// # Errors
///
/// Returns [`RiftError`] when the repository cannot be read, and the cancelled index build
/// once `cancelled` answers true.
pub(crate) fn committed_changes(
    root: &Path,
    comparison: (
        Option<&rift_history::ResolvedRevision>,
        &rift_history::ResolvedRevision,
        &[rift_history::ChangedBlob],
    ),
    limits: WorkspaceIndexLimits,
    policy: (
        &SourceVisibility,
        &TextFileInclusion,
        &LanguageFileSelections,
    ),
    cache: &rift_index::WorkspaceContentCache,
    charge: &Charge<'_>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<rift_history_store::ContributionRecord>, bool, u64), RiftError> {
    let (before, after, blobs) = comparison;
    let paths = blobs
        .iter()
        .map(|blob| blob.path().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let (visibility, inclusion, languages) = policy;
    let side = |revision: &rift_history::ResolvedRevision| -> Result<SelectedSide, RiftError> {
        let repository = Repository::open(root)?;
        let repository_id = repository.common_directory().to_path_buf();
        let selected = repository.select_source(GitSourceState::Commit(revision.clone()), None)?;
        let files = paths
            .iter()
            .filter_map(|path| comparison_entry(&selected, path).transpose())
            .map(|file| file.map(|file| (file.path().to_owned(), file)))
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        Ok(SelectedSide {
            saved_names: BTreeMap::new(),
            root: selected.repository().root().to_path_buf(),
            selected: Some(std::rc::Rc::new(selected)),
            repository: repository_id,
            policy: None,
            visibility: visibility.clone(),
            inclusion: inclusion.clone(),
            languages: languages.clone(),
            identities: BTreeMap::new(),
            closed: std::collections::BTreeSet::new(),
            submodules: BTreeMap::new(),
            inside: BTreeMap::new(),
            snapshot: None,
            files: std::rc::Rc::new(files),
            held: None,
            asked: SystemTime::now(),
            selector: LocalState {
                revision: Some(revision.commit_id()),
                ..LocalState::default()
            },
        })
    };
    let after_selection = side(after)?;
    let before_selection = before.map(side).transpose()?;
    let read_sides = |paths: &std::collections::BTreeSet<String>| {
        let after = after_selection.read_with(limits, paths, false, None, cache, cancelled)?;
        let before = before_selection
            .as_ref()
            .map(|side| side.read_with(limits, paths, false, None, cache, cancelled))
            .transpose()?;
        Ok::<_, RiftError>((before, after))
    };
    let (before_side, after_side) = read_sides(&paths)?;
    let mut expanded = paths.clone();
    expanded.extend(
        after_side
            .paths
            .iter()
            .chain(before_side.iter().flat_map(|side| side.paths.iter()))
            .cloned(),
    );
    let (before_side, after_side) = if expanded == paths {
        (before_side, after_side)
    } else {
        drop((before_side, after_side));
        #[cfg(test)]
        check_expansion(&after_selection, before_selection.as_ref());
        read_sides(&expanded)?
    };
    let compared = compare_sides(before_side.as_ref(), &after_side, Some(charge), cancelled)?;
    let complete = compared.settle(None);
    let bytes = after_side
        .index
        .index()
        .text_files()
        .map(|file| file.content().len() as u64)
        .sum::<u64>()
        + before_side.as_ref().map_or(0, |side| {
            side.index
                .index()
                .text_files()
                .map(|file| file.content().len() as u64)
                .sum::<u64>()
        });
    let (before_rows, after_rows) = (&compared.before.rows, &compared.after.rows);
    let mut records = Vec::with_capacity(compared.reserve_answer(Some(charge), cancelled)?);
    for change in &compared.changes {
        if let Some(wire) = compared.wire(change)? {
            records.push(rift_history_store::ContributionRecord {
                before: change.before.and_then(|i| before_rows[i].owner.cloned()),
                after: change.after.and_then(|i| after_rows[i].owner.cloned()),
                change: wire,
            });
        }
    }
    Ok((records, complete, bytes))
}

fn change_warnings(
    mut warnings: Vec<rift_protocol::read::ReadWarning>,
) -> Vec<rift_protocol::read::ReadWarning> {
    use rift_protocol::read::ReadWarning;
    warnings.retain(|warning| {
        matches!(
            warning,
            ReadWarning::SourceChanging { .. } | ReadWarning::ManifestSyntax { .. }
        )
    });
    warnings
}

mod commits;
pub use commits::{CommitComparison, CommitPage, CommitPair};

/// Compares independently selected local states using stored contribution bindings.
///
/// `cancelled` is asked while a side is read and before the two are compared.
///
/// # Errors
/// Refuses invalid selectors, unavailable repositories and exhausted source bounds, and
/// returns an error once `cancelled` answers true.
pub fn local_change(
    root: &Path,
    params: &ChangeSelection,
    reads: ComparedReads<'_>,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<ChangeResult, RiftError> {
    crate::read::accept_page(params.page)?;
    let limit = crate::read::accepted_limit(
        params
            .max_results
            .unwrap_or(rift_protocol::read::MAX_RESULTS_DEFAULT),
    )?;
    let compared = Comparison::open(root, params, reads, limits, cancelled)?;
    let CommitComparison {
        mut changes,
        warnings,
        ..
    } = compared.answer(limits.file_bytes_max(), cancelled)?;
    changes.extend(submodules::compare(
        &compared.states,
        &compared.unreadable,
        reads,
        limits,
        cancelled,
    )?);
    let (changes, pagination) = page(changes, params.page, limit);
    Ok(ChangeResult {
        warnings: change_warnings(warnings),
        from: None,
        to: None,
        changes,
        pagination,
    })
}

/// A page position. Only selected hits need owned symbols and source.
enum ChangeHit<'a> {
    Declaration(&'a Compared),
    Name(&'a NameChange<'a>),
}

impl ChangeHit<'_> {
    fn bytes(&self, rows: &ComparedRows<'_>, source: bool) -> usize {
        let mut bytes =
            size_of::<rift_protocol::read::SearchHit>() + size_of::<rift_protocol::read::Symbol>();
        let range = match self {
            Self::Declaration(change) => {
                bytes = bytes.saturating_add(rows.identity_bytes(change));
                rows.shown(change).map(|row| row.matched.symbol.range)
            }
            Self::Name(name) => {
                let [before, after] = name.ranges();
                after.or(before).map(|(_, range)| range)
            }
        };
        if source && let Some(range) = range {
            bytes = bytes
                .saturating_add(usize::try_from(range.end - range.start).unwrap_or(usize::MAX));
        }
        bytes
    }
}

/// Projects the shared contribution comparison into the search producer's rows, those
/// `rows` selects. `cancelled` is asked as in [`local_change`].
///
/// # Errors
/// Refuses invalid selection, source, result or page bounds, and returns an error once
/// `cancelled` answers true.
pub fn search_change(
    root: &Path,
    (params, rows): (&SearchParams, SearchRows),
    selection: &ChangeSelection,
    reads: ComparedReads<'_>,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<SearchResult, RiftError> {
    validate_search(params)?;
    let limit = rows.limit(params)?;
    let compared = Comparison::open(root, selection, reads, limits, cancelled)?;
    let (rows, names) = compared.changes(cancelled)?;
    rows.settle(Some(&names));
    let requested = crate::search::path_matcher(root, params.paths.as_ref())?;
    let mut positions = hit_positions(&rows, &names, cancelled)?;
    if let Some(requested) = requested {
        positions.retain(|((path, _), _)| requested.includes(&root.join(path.as_str())));
    }
    let (selected, pagination) = page(in_file_order(positions), params.page, limit);
    let results = compared.hits(&rows, selected, params.include.source, cancelled)?;
    go_on(cancelled)?;
    Ok(SearchResult {
        text_revisions: Vec::new(),
        view: None,
        revision: None,
        results,
        pagination,
        warnings: compared.warnings()?,
    })
}

type PositionedHit<'a> = ((&'a ProjectPath, u64), ChangeHit<'a>);

fn hit_positions<'a>(
    rows: &'a ComparedRows<'_>,
    names: &'a [NameChange<'a>],
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<PositionedHit<'a>>, RiftError> {
    let mut positions = Vec::new();
    for change in &rows.changes {
        go_on(cancelled)?;
        if change.kind.is_some()
            && let Some(row) = rows.shown(change)
        {
            positions.push((row.place(), ChangeHit::Declaration(change)));
        }
    }
    for name in names {
        go_on(cancelled)?;
        if name.kind.is_some()
            && let Some(place) = name.place()
        {
            positions.push((place, ChangeHit::Name(name)));
        }
    }
    Ok(positions)
}

impl Comparison<'_> {
    /// Live searches materialize just their page. A stored comparison keeps all
    /// hits with source so later requests can select different paths and pages.
    fn hits(
        &self,
        rows: &ComparedRows<'_>,
        selected: Vec<ChangeHit<'_>>,
        source: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<SearchHit>, RiftError> {
        if let Some(charge) = self.charge.filter(|_| !selected.is_empty()) {
            let bytes = selected.iter().fold(0_usize, |total, hit| {
                total.saturating_add(hit.bytes(rows, source))
            });
            charge(bytes, 0)?;
        }
        let payloads = HitPayloads::change(source);
        let mut results = Vec::with_capacity(selected.len());
        let (mut before_lines, mut after_lines) =
            (OrderedLines::default(), OrderedLines::default());
        for hit in selected {
            go_on(cancelled)?;
            let change = match hit {
                ChangeHit::Name(name) => {
                    results.extend(name.hit(payloads)?);
                    continue;
                }
                ChangeHit::Declaration(change) => change,
            };
            let (Some(wire), Some(row)) = (rows.wire(change)?, rows.shown(change)) else {
                continue;
            };
            let (side, lines) = if change.after.is_some() {
                (&self.after, &mut after_lines)
            } else {
                (&self.before, &mut before_lines)
            };
            let mut hit = build_symbol_hit(
                side.index.index(),
                row.matched,
                None,
                vec![MatchedField::Change],
                payloads,
            )?;
            // The hits come from the compared revisions' own indexes, not the published one.
            let SymbolMatch { file, symbol, .. } = row.matched;
            hit.line = Some(lines.line(file.path().as_str(), file.source(), symbol.range.start));
            hit.change = Some(wire);
            results.push(hit);
        }
        Ok(results)
    }
}

tokio::task_local! {
    // Capture only the rows of this synchronous comparison, before its indexes are released.
    static COMMIT_HITS: std::cell::Cell<Vec<SearchHit>>;
}

impl CommitPair {
    /// Collect both tools' rows in one pass through the two selected trees.
    ///
    /// # Errors
    /// Returns comparison, symbol and cancellation failures.
    pub fn build_with_hits(
        &self,
        charge: &Charge<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(CommitComparison, Vec<SearchHit>), RiftError> {
        COMMIT_HITS.sync_scope(std::cell::Cell::default(), || {
            Ok((
                self.build(charge, cancelled)?,
                COMMIT_HITS.with(std::cell::Cell::take),
            ))
        })
    }
}

impl CommitPage {
    /// The search window and paths to select from a comparison of commits.
    ///
    /// # Errors
    /// Returns the same selection and paging refusals as [`search_change`].
    pub fn search(
        root: &Path,
        params: &SearchParams,
        rows: SearchRows,
    ) -> Result<(Pagination, Option<rift_analysis::PathMatcher>), RiftError> {
        validate_search(params)?;
        let limit = rows.limit(params)?;
        let paths = crate::search::path_matcher(root, params.paths.as_ref())?;
        Ok((Pagination::new(params.page, limit as u64, 0), paths))
    }
}

/// The changes in the order of their files and of their positions there.
fn in_file_order<Change>(mut changes: Vec<((&ProjectPath, u64), Change)>) -> Vec<Change> {
    changes.sort_by_key(|(place, _)| *place);
    changes.into_iter().map(|(_, change)| change).collect()
}

#[cfg(test)]
fn check_expansion(after: &SelectedSide, before: Option<&SelectedSide>) {
    for selection in std::iter::once(after).chain(before) {
        assert_eq!(
            std::rc::Rc::strong_count(&selection.files),
            1,
            "release both initial sides before reading the expanded paths"
        );
    }
    EXPANDED_COMPARISONS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
thread_local! {
    static EXPANDED_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;

/// The policy checks the composed path even when the checkout keeps the two spellings
/// apart. A file still present only under its stored spelling has no live address.
fn ignored_saved_file(
    path: &str,
    stored: &str,
    visible: bool,
    entry: impl Fn(&str) -> Option<std::fs::FileType>,
) -> bool {
    if path == stored {
        return !visible && entry(path).is_some();
    }
    if entry(path).is_some() {
        return !visible;
    }
    entry(stored).is_some_and(|kind| kind.is_file())
}

/// Keep files without a live symbol address out of both sides' declaration rows.
fn leave_out_ignored(
    paths: &mut std::collections::BTreeSet<String>,
    (before, after): (&SelectedSide, &SelectedSide),
    omitted: &mut Omitted,
) {
    let mut left = sparse::MissingFolders::new(&before.root);
    let mut right = sparse::MissingFolders::new(&after.root);
    paths.retain(|path| {
        if before.outside_sparse_checkout(path, after, &mut left)
            || after.outside_sparse_checkout(path, before, &mut right)
        {
            if before.selected.is_none() && after.selected.is_none() && before.root != after.root {
                omitted.sparse.insert(path.clone());
            }
            return false;
        }
        !omitted.files_only.contains(path)
            && !before.omit_symbols(path, after, omitted)
            && !after.omit_symbols(path, before, omitted)
    });
}

/// Names sparse files omitted from a comparison between live worktrees.
fn warn_sparse(paths: &std::collections::BTreeSet<String>) {
    if let Some(example) = paths.first() {
        rift_tracing::warn!(
            component = "change",
            operation = "change.compare",
            files = paths.len(),
            example = example.as_str(),
            "files outside sparse checkouts are not compared between live worktrees"
        );
    }
}

/// The paths at which one side alone is compared, for `before` and for `after` those where the
/// other side holds the same file under its stored name.
///
/// Two spellings stand for one file, unless a side holds both: they are two files then, and the
/// one that both sides hold is not compared with the other, which came or went. Where the other
/// is served, an edit of the first has no address to be listed at.
fn kept_under_another_name(
    paths: &std::collections::BTreeSet<String>,
    (before, after): (&SelectedSide, &SelectedSide),
) -> Result<[std::collections::BTreeSet<String>; 2], RiftError> {
    let [mut left_kept, mut right_kept] = [const { std::collections::BTreeSet::new() }; 2];
    let on_both = |path: &&String| {
        before.identities.contains_key(*path) && after.identities.contains_key(*path)
    };
    for path in paths.iter().filter(on_both) {
        let (was, is) = (before.stored_name(path), after.stored_name(path));
        if was == is {
            continue;
        }
        if after.holds_beside(was, path)? {
            left_kept.insert(path.clone());
        }
        if before.holds_beside(is, path)? {
            right_kept.insert(path.clone());
        }
    }
    Ok([left_kept, right_kept])
}

/// Names the edited files that [`leave_out_ignored`] took out: the answer says nothing of them.
fn warn_ignored(edited: &std::collections::BTreeSet<String>) {
    if let Some(example) = edited.first() {
        rift_tracing::warn!(
            component = "change",
            operation = "change.compare",
            files = edited.len(),
            example = example.as_str(),
            "edited files that the rules of the checkout ignore are not compared"
        );
    }
}
