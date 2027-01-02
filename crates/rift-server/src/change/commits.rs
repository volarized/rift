//! Files, declarations and warnings of a pair of commits. Changed gitlinks
//! need the live visibility rules of each request, even on a stored page.

use super::{
    ChangeResult, ChangeSelection, ComparedCheckout, ComparedReads, Comparison, ContributionChange,
    LanguageFileSelections, LocalState, Repository, RiftError, SelectedSide, SideIndex, Unreadable,
    WorkspaceConfiguration, change_warnings, go_on, submodules, unavailable,
};
use rift_history::RecordedSubmodules;
use rift_protocol::read::{Pagination, ReadWarning};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

struct Input {
    root: PathBuf,
    configuration: WorkspaceConfiguration,
    state: LocalState,
}

/// The exact selections used by both the lookup and the comparison.
pub struct CommitPair {
    inputs: [Input; 2],
    checkout: ComparedCheckout,
    asked: SystemTime,
    /// Ordered repository scopes, commits and comparison settings.
    pub key: Arc<[u8]>,
    /// Configuration files consulted while resolving the selections.
    pub configurations: Vec<(PathBuf, Option<rift_protocol::file_identity::FileStat>)>,
    /// A comparison using a live index must run again on every request.
    pub reusable: bool,
}

/// The comparison before the caller selects a page.
#[derive(Debug, Default)]
pub struct CommitComparison {
    /// Changes in file order.
    pub changes: Vec<ContributionChange>,
    /// Warnings for this comparison only.
    pub warnings: Vec<ReadWarning>,
    /// Every declaration was covered.
    pub complete: bool,
    /// Changed gitlinks by side, before applying the live visibility rules.
    pub submodules: [RecordedSubmodules; 2],
}

/// A page of changes before the current submodule changes.
pub struct CommitPage {
    /// The requested window and the number of changes before submodules.
    pub pagination: Pagination,
    /// Warnings apply to every page, even one beyond the end.
    pub warnings: Vec<ReadWarning>,
    /// Changed gitlinks whose visibility must be checked for this page.
    pub submodules: [RecordedSubmodules; 2],
    /// Only the changes on this page.
    pub changes: Vec<ContributionChange>,
}

impl CommitPage {
    /// # Errors
    /// Refuses an invalid change page.
    pub fn change(params: &ChangeSelection) -> Result<Self, RiftError> {
        crate::read::accept_page(params.page)?;
        let limit = crate::read::accepted_limit(
            params
                .max_results
                .unwrap_or(rift_protocol::read::MAX_RESULTS_DEFAULT),
        )?;
        Ok(Self {
            pagination: Pagination::new(params.page, limit as u64, 0),
            changes: Vec::new(),
            warnings: Vec::new(),
            submodules: Default::default(),
        })
    }

    /// Selects from a freshly completed comparison.
    pub fn select(&mut self, answer: &CommitComparison) {
        self.warnings.clone_from(&answer.warnings);
        self.submodules.clone_from(&answer.submodules);
        self.pagination.total = answer.changes.len() as u64;
        self.changes = answer
            .changes
            .iter()
            .skip(self.pagination.offset())
            .take(usize::try_from(self.pagination.max_results).unwrap_or(usize::MAX))
            .cloned()
            .collect();
    }

    /// Appends just the submodule rows that belong on this page.
    #[must_use]
    pub fn finish(mut self, children: Vec<ContributionChange>) -> ChangeResult {
        let page = self.pagination;
        let total = page.total + children.len() as u64;
        for (position, child) in (page.total..).zip(children) {
            if position >= page.offset() as u64 && (self.changes.len() as u64) < page.max_results {
                self.changes.push(child);
            }
        }
        ChangeResult {
            pagination: Pagination::new(page.page, page.max_results, total),
            changes: self.changes,
            from: None,
            to: None,
            warnings: change_warnings(self.warnings),
        }
    }
}

fn stat(path: &Path) -> Option<rift_protocol::file_identity::FileStat> {
    path.metadata()
        .ok()
        .map(|data| rift_protocol::file_identity::FileStat::of(&data))
}

impl CommitPair {
    /// Whether both selections still use the captured configuration files.
    #[must_use]
    pub fn current(&self) -> bool {
        self.configurations
            .iter()
            .all(|(path, file)| stat(path) == *file)
    }

    /// Resolves each state once. Profiles retain their own effective settings.
    ///
    /// # Errors
    /// Returns the refusal of either repository, configuration or revision.
    pub fn capture(
        root: &Path,
        selection: ChangeSelection,
        checkout: ComparedCheckout,
        asked: SystemTime,
    ) -> Result<Self, RiftError> {
        let limits = checkout.reads.workspace_limits();
        let mut files = BTreeMap::new();
        let mut configs = BTreeMap::from([(root.to_owned(), checkout.configuration.clone())]);
        let mut configured = |path: &Path| {
            let file = crate::configuration_file(path);
            files.entry(file.clone()).or_insert_with(|| stat(&file));
            if let Some(known) = configs.get(path) {
                return Ok(known.clone());
            }
            let loaded = crate::load_configuration(path)?;
            configs.insert(path.to_owned(), loaded.clone());
            Ok(loaded)
        };
        let [first, second] = super::captured_settings(root, &selection, &mut configured)?;
        let names = rift_history::RevisionNames::default();
        let mut both_held = true;
        let mut keys = vec![];
        let mut side = |mut state: LocalState,
                        (folder, settings): (PathBuf, WorkspaceConfiguration)|
         -> Result<Input, RiftError> {
            let repository = Repository::open(&folder)?;
            let name = state
                .revision
                .as_deref()
                .ok_or_else(|| unavailable("revision"))?;
            // resolve checks the reference format before a stored page can answer.
            let commit = names
                .resolve(&folder, &repository, name)?
                .revision()
                .commit_id();
            both_held = both_held
                && (state.submodule.is_some() || checkout.reads.stands_on(&repository, &commit)?);
            state.revision = Some(commit);
            keys.push(serde_json::json!([
                repository.common_directory().as_os_str().as_encoded_bytes(),
                folder.as_os_str().as_encoded_bytes(),
                repository.worktree_root().as_os_str().as_encoded_bytes(),
                repository.main_worktree_root().as_deref() == Some(repository.worktree_root()),
                state,
                settings.source,
                settings.search.text,
                settings.documentation,
                format!("{:?}", LanguageFileSelections::from(&settings)),
                settings.providers.syntax,
                settings.providers.history,
                settings.dependencies
            ]));
            Ok(Input {
                root: folder,
                configuration: settings,
                state,
            })
        };
        let inputs = [side(selection.from, first)?, side(selection.to, second)?];
        let key = serde_json::to_vec(&(
            env!("CARGO_PKG_VERSION"),
            rift_analysis::analyzer_revision().0,
            keys,
            format!("{limits:?}"),
        ))
        .map_err(|_| unavailable("comparison settings"))?;
        // Sparse and ignored saved files are only consulted for live sides.
        // An explicit child selection must also establish the child repository.
        let reusable = inputs.iter().all(|input| input.state.submodule.is_none())
            && !both_held
            && checkout
                .reads
                .index()
                .component_templates()
                .next()
                .is_none();
        Ok(Self {
            inputs,
            checkout,
            asked,
            key: key.into(),
            configurations: files.into_iter().collect(),
            reusable,
        })
    }

    fn reads(&self) -> ComparedReads<'_> {
        ComparedReads::beside(&self.checkout, &[], self.asked)
    }

    fn sides(
        &self,
        recorded: Option<[RecordedSubmodules; 2]>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<[SelectedSide; 2], RiftError> {
        let side = |input: &Input, links| {
            go_on(cancelled)?;
            SelectedSide::configured(
                input.root.clone(),
                &input.configuration,
                &input.state,
                self.reads(),
                self.checkout.reads.workspace_limits(),
                links,
                cancelled,
            )
        };
        let [left, right] = recorded.map_or([None, None], |links| links.map(Some));
        Ok([side(&self.inputs[0], left)?, side(&self.inputs[1], right)?])
    }

    /// # Errors
    /// Returns selection, comparison and cancellation failures.
    pub fn build(
        &self,
        charge: &super::Charge<'_>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<CommitComparison, RiftError> {
        let compared = Comparison::compare(
            self.sides(None, cancelled)?,
            self.reads().with_listing(charge),
            self.checkout.reads.workspace_limits(),
            cancelled,
        )?;
        let mut answer = compared.answer(
            self.checkout.reads.workspace_limits().file_bytes_max(),
            cancelled,
        )?;
        answer.complete &= self.reusable
            && [&compared.before, &compared.after].iter().all(|side| {
                side.index.index().warnings().is_empty()
                    && matches!(side.index, SideIndex::Selected(_))
            });
        let [before, after] = compared.states;
        let mut right = after.submodules;
        for (path, commit) in before.submodules {
            go_on(cancelled)?;
            if right.get(&path) == Some(&commit) {
                right.remove(&path);
            } else {
                answer.submodules[0].insert(path, commit);
            }
        }
        answer.submodules[1] = right;
        Ok(answer)
    }

    /// Checks the live visibility of changed gitlinks, even beyond the last page.
    ///
    /// # Errors
    /// Refuses unavailable child repositories, visibility rules or cancellation.
    pub fn submodules(
        &self,
        recorded: [RecordedSubmodules; 2],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<ContributionChange>, RiftError> {
        submodules::compare(
            &self.sides(Some(recorded), cancelled)?,
            &Unreadable::default(),
            self.reads(),
            self.checkout.reads.workspace_limits(),
            cancelled,
        )
    }
}
