//! Resolves a context argument to what a read takes: a worktree, its live or staged files
//! or one commit, a release of a dependency, and a profile.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_history::{GitWorktree, NamedRevision, Repository};
use rift_protocol::context::{AnswerContext, PackageUrl, ReadContext, Worktree};

/// Branch column of a worktree row whose `HEAD` is detached.
const DETACHED: &str = "detached";

/// The tools that take source addresses beside a `context`.
const ADDRESS_TOOLS: [&str; 4] = ["edges", "flows", "sources", "symbols"];

/// Separator between the columns of a worktree row.
const COLUMN_SEPARATOR: &str = "  | ";

/// One checkout a context names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContextWorktree {
    worktree: Worktree,
    root: PathBuf,
    branch: Option<String>,
    head: Option<String>,
    created: Option<std::time::SystemTime>,
    /// Why Git cannot read the checkout's `HEAD`.
    unreadable: Option<String>,
}

impl ContextWorktree {
    pub(crate) fn from_git(worktree: &GitWorktree) -> Self {
        Self {
            worktree: worktree
                .name()
                .map_or(Worktree::Main, |name| Worktree::Name(name.to_owned())),
            root: worktree.root().to_path_buf(),
            branch: worktree.branch().map(str::to_owned),
            head: worktree
                .head()
                .map(rift_history::ResolvedRevision::commit_id),
            created: worktree.created(),
            unreadable: worktree.unreadable().map(str::to_owned),
        }
    }

    /// An unversioned folder: the only checkout, with no branch and no commit.
    fn unversioned(root: PathBuf) -> Self {
        Self {
            worktree: Worktree::Main,
            root,
            branch: None,
            head: None,
            created: None,
            unreadable: None,
        }
    }

    /// The worktree as a context writes it: `.` or the Git worktree name.
    pub(crate) const fn worktree(&self) -> &Worktree {
        &self.worktree
    }

    /// The canonical root folder of the checkout.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The branch the checkout has, such as `main`; `None` when detached or unversioned.
    pub(crate) fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    /// The full commit id `HEAD` names; `None` on an unborn branch or unversioned.
    pub(crate) fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    /// The root folder as an answer or an error prints it.
    fn printed_root(&self) -> String {
        rift_core::without_verbatim_prefix(&self.root)
            .display()
            .to_string()
    }

    fn context_value(&self) -> String {
        ReadContext::default()
            .with_worktree(self.worktree.clone())
            .value()
    }
}

/// The files a context reads in its worktree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ContextReads {
    /// The files on disk, with changes that are not committed.
    Live,
    /// The staged files: the Git index of the worktree, at `index`.
    Staged { index: PathBuf },
    /// One commit, resolved inside the worktree, with the full reference name it names.
    Commit(NamedRevision),
}

/// A profile from `rift.toml`, by its name and canonical root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ContextProfile {
    pub(crate) name: String,
    pub(crate) root: PathBuf,
}

/// A context argument resolved against the repository.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedContext<R = ContextReads> {
    context: ReadContext,
    worktree: ContextWorktree,
    folder: PathBuf,
    reads: R,
    profile: Option<ContextProfile>,
    /// Every checkout of the repository, by its canonical root folder.
    worktrees: Vec<ContextWorktree>,
}

impl<R> ResolvedContext<R> {
    /// Reuse this call's listing for addresses read from the resolved checkout. A project
    /// below it may be a separate repository, so it needs its own lookup.
    pub(crate) fn into_checkouts(self) -> ListedCheckouts {
        let root = self.worktree.root;
        let checkouts = Checkouts {
            project: Some((root.clone(), root.clone())),
            worktrees: self.worktrees,
        };
        ListedCheckouts(BTreeMap::from([(root, Ok(std::sync::Arc::new(checkouts)))]))
    }

    /// The context as an answer writes it: the worktree by `.` or its Git worktree name,
    /// never by a folder.
    pub(crate) const fn context(&self) -> &ReadContext {
        &self.context
    }

    /// The checkout the context names.
    pub(crate) const fn worktree(&self) -> &ContextWorktree {
        &self.worktree
    }

    /// The canonical folder of the project inside that checkout: its root, or the folder below
    /// it that a project inside a larger repository is read from.
    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    /// The folder that the project at `start`, or its profile `profile`, has in the worktree the
    /// context names. `None` for a project that lies in that worktree itself, and for one of
    /// another repository, which has no such worktree.
    ///
    /// # Errors
    /// Returns `context_project_folder_missing` for a worktree without the folder of the
    /// project, `context_profile_unknown` for one that defines no such profile, and a
    /// configuration refusal when `rift.toml` cannot be read there.
    pub(crate) fn folder_of(
        &self,
        start: &Path,
        profile: Option<&str>,
    ) -> Result<Option<PathBuf>, RiftError> {
        let Ok(project) = canonical(start) else {
            return Ok(None);
        };
        let checkout = project
            .ancestors()
            .find(|folder| folder.join(".git").exists())
            .filter(|folder| **folder != *self.worktree.root)
            .filter(|folder| self.worktrees.iter().any(|other| other.root == **folder));
        let Some(checkout) = checkout else {
            return Ok(None);
        };
        let folder = project_folder(&project, checkout, &self.worktree)?;
        match profile {
            Some(name) => resolve_profile(&folder, name).map(|profile| Some(profile.root)),
            None => Ok(Some(folder)),
        }
    }

    /// The release of a dependency the context names. Absent, the locked version.
    pub(crate) fn package(&self) -> Option<&PackageUrl> {
        self.context.package()
    }

    /// The profile the context names.
    pub(crate) const fn profile(&self) -> Option<&ContextProfile> {
        self.profile.as_ref()
    }
}

impl ResolvedContext {
    /// The files the context reads.
    pub(crate) const fn reads(&self) -> &ContextReads {
        &self.reads
    }

    /// The context as an answer names it: its value, the worktree folder, and the branch
    /// and `HEAD` of live or staged files, or the reference name and commit of a revision.
    pub(crate) fn answer(&self) -> AnswerContext {
        let (branch, head, reference, commit) = match &self.reads {
            ContextReads::Live | ContextReads::Staged { .. } => (
                self.worktree.branch.clone(),
                self.worktree.head.clone(),
                None,
                None,
            ),
            ContextReads::Commit(named) => (
                None,
                None,
                named
                    .reference()
                    .filter(|name| name.starts_with("refs/"))
                    .map(str::to_owned),
                Some(named.revision().commit_id()),
            ),
        };
        AnswerContext {
            value: self.context.clone(),
            worktree: self.worktree.printed_root(),
            branch,
            head,
            reference,
            commit,
        }
    }
}

/// The worktrees of a repository with several, as live addresses of its answers name them.
pub(crate) struct AddressWorktrees {
    /// The worktree that holds the served root, which an address with no worktree reads.
    served: Worktree,
    /// Every checkout of the repository, by its canonical root folder.
    worktrees: Vec<ContextWorktree>,
}

impl AddressWorktrees {
    /// The worktrees of the repository that holds `root`; `None` with one checkout or outside
    /// Git, where live addresses name no worktree.
    pub(crate) fn of(root: &Path) -> Option<Self> {
        ListedCheckouts::default().addresses(root)
    }

    /// The worktree that holds the served root, as a context writes it.
    pub(crate) const fn served(&self) -> &Worktree {
        &self.served
    }

    /// The refusal of a call that reads code and names no context: one row per worktree,
    /// the main worktree first, then the newest first, each with its absolute folder, so an
    /// agent finds the worktree whose folder holds its working directory.
    pub(crate) fn context_required(&self) -> RiftError {
        let mut ordered = self.worktrees.clone();
        ordered.sort_by(|left, right| {
            let main = |worktree: &ContextWorktree| worktree.worktree != Worktree::Main;
            main(left)
                .cmp(&main(right))
                .then_with(|| right.created.cmp(&left.created))
                .then_with(|| left.worktree.as_str().cmp(right.worktree.as_str()))
        });
        errors::server::context_required()
            .worktrees(worktree_rows(&ordered))
            .error()
    }

    fn holding<'a>(worktrees: &'a [ContextWorktree], folder: &Path) -> Option<&'a Worktree> {
        worktrees
            .iter()
            .filter(|worktree| folder.starts_with(&worktree.root))
            .max_by_key(|worktree| worktree.root.components().count())
            .map(|worktree| &worktree.worktree)
    }

    /// `address` with the worktree it reads named as a context writes it, or `None` when it
    /// already names it or reads no live file of this repository. An address with no worktree
    /// or `local` reads the served worktree unless a commit selects it, which every worktree
    /// shares; a folder names the worktree that holds it.
    fn worktree_named(
        &self,
        address: &rift_protocol::identity::SourceAddress,
    ) -> Option<rift_protocol::identity::SourceAddress> {
        use rift_protocol::identity::SourceNamespace;
        if address.namespace() != SourceNamespace::Local
            || address
                .selector("project")
                .is_some_and(|project| project != "local")
        {
            return None;
        }
        let worktree = match address.selector("worktree") {
            None | Some("local") if address.selector("revision").is_none() => &self.served,
            None | Some("local") => return None,
            Some(folder) if Path::new(folder).is_absolute() => {
                Self::holding(&self.worktrees, &resolved(&self.worktrees, folder)?)?
            }
            Some(_) => return None,
        };
        address.with_selector("worktree", worktree.as_str()).ok()
    }
}

/// Accepts every address of the served project in `arguments` of `tool` by the rule of
/// [`accept_address`], for a call that opens the files of `root`.
///
/// # Errors
/// Returns the refusal of [`accept_address`] for the first address that has one.
pub(crate) fn accept_addresses(
    checkouts: &mut ListedCheckouts,
    root: &Path,
    tool: &str,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), RiftError> {
    use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress};

    if !ADDRESS_TOOLS.contains(&tool) {
        return Ok(());
    }
    let values = arguments.values().flat_map(|value| match value {
        serde_json::Value::Array(values) => values.as_slice(),
        value => std::slice::from_ref(value),
    });
    values
        .filter_map(serde_json::Value::as_str)
        .filter(|text| text.starts_with(SOURCE_ADDRESS_PREFIX))
        .filter_map(|text| SourceAddress::parse(text).ok())
        .filter(|address| {
            address
                .selector("project")
                .is_none_or(|name| name == "local")
        })
        .try_for_each(|address| accept_address(checkouts, root, Some(arguments), &address))
}

/// Accepts `address` in a call with `arguments` that opens the files of `root` for it: when it
/// names a worktree, that is the checkout holding `root`. A commit is the same in every
/// checkout, so an address needs no agreement under a context that names one and no
/// worktree, unless the address itself names the staged files or a revision such as `HEAD`.
/// The addresses of one call share `checkouts`.
///
/// # Errors
/// Returns `context_address_worktree` for an address of another worktree, and the refusal of
/// [`resolve_context`] for one that the repository of `root` does not have.
pub(crate) fn accept_address(
    checkouts: &mut ListedCheckouts,
    root: &Path,
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    address: &rift_protocol::identity::SourceAddress,
) -> Result<(), RiftError> {
    let wanted = match address.selector("worktree") {
        None | Some("local") => return Ok(()),
        Some(".") => Worktree::Main,
        Some(path) if Path::new(path).is_absolute() => Worktree::Path(path.to_owned()),
        Some(name) => Worktree::Name(name.to_owned()),
    };
    // A worktree may have finished opening since the route read its HEAD. Confirm
    // a refusal from an earlier listing against the checkout as it stands now.
    let check = |checkouts: &mut ListedCheckouts| {
        let (named, _) = checkouts.checkout(root, &wanted)?;
        let written = arguments
            .and_then(|arguments| arguments.get("context")?.as_str())
            .unwrap_or_default();
        let commit = !ReadContext::names_worktree(written)
            && ReadContext::parse(written).is_ok_and(|context| context.revision().is_some());
        let own_state = address.selector("cached").is_some()
            || address
                .selector("revision")
                .is_some_and(|name| ReadContext::lacks_worktree(&format!("revision={name}")));
        if commit && !own_state {
            return Ok(());
        }
        let opened = Worktree::Path(root.to_string_lossy().into_owned());
        let (opened, _) = checkouts.checkout(root, &opened)?;
        if named.root() == opened.root() {
            return Ok(());
        }
        errors::server::context_address_worktree()
            .address(rift_core::excerpt(address.as_str()))
            .worktree(rift_core::visible(named.worktree().as_str()))
            .context(rift_core::excerpt(if written.is_empty() {
                "worktree=."
            } else {
                written
            }))
            .opened(rift_core::visible(opened.worktree().as_str()))
            .fail()
    };
    let reused = checkouts.0.contains_key(root);
    let result = check(checkouts);
    if reused && result.is_err() {
        checkouts.0.remove(root);
        return check(checkouts);
    }
    result
}

/// The spelling an answer gives a typed address of a live file of the served project: the
/// project is left out unless it is another registered one, and the worktree is left out
/// unless the repository has several checkouts, where it names the worktree that reads the
/// file. `None` when the address already has that spelling or is not a live file of the
/// served project. Input accepts this form and the explicit `project=local&worktree=local`.
fn answer_address(
    worktrees: Option<&AddressWorktrees>,
    address: &rift_protocol::identity::SourceAddress,
) -> Option<rift_protocol::identity::SourceAddress> {
    use rift_protocol::identity::SourceNamespace;
    if address.namespace() != SourceNamespace::Local
        || address
            .selector("project")
            .is_some_and(|project| project != "local")
    {
        return None;
    }
    let mut spelled = worktrees
        .and_then(|worktrees| worktrees.worktree_named(address))
        .unwrap_or_else(|| address.clone());
    for key in ["project", "worktree"] {
        if spelled.selector(key) == Some("local") {
            spelled = spelled.without_selector(key).ok()?;
        }
    }
    (spelled != *address).then_some(spelled)
}

/// Writes every typed address of a live file in `structured`, the structured content of
/// an answer, in the one spelling answers use (see [`answer_address`]), and says whether
/// any changed. A typed address is a string value that is one whole address. Documentation, signatures, the source text of
/// a read and a search hit, previews, the spelling of a type and every RDF term of a query row but an IRI hold
/// authored bytes and keep them.
pub(crate) fn name_typed(
    worktrees: Option<&AddressWorktrees>,
    structured: &mut serde_json::Value,
) -> bool {
    /// Fields that hold authored bytes: an address inside them is content.
    const AUTHORED_FIELDS: [&str; 4] = ["documentation", "signatures", "text", "preview"];
    /// The `type` of each RDF term whose `value` is not an address: a literal's lexical
    /// form and a blank node's label.
    const AUTHORED_TERMS: [&str; 3] = ["literal", "language_literal", "blank_node"];

    match structured {
        serde_json::Value::String(text)
            if text.starts_with(rift_protocol::identity::SOURCE_ADDRESS_PREFIX) =>
        {
            let named = rift_protocol::identity::SourceAddress::parse(text)
                .ok()
                .and_then(|address| answer_address(worktrees, &address));
            named.is_some_and(|named| {
                named.as_str().clone_into(text);
                true
            })
        }
        serde_json::Value::Array(values) => values.iter_mut().fold(false, |changed, value| {
            name_typed(worktrees, value) | changed
        }),
        serde_json::Value::Object(fields) => {
            let term = fields.get("type").and_then(serde_json::Value::as_str);
            let authored_term = term.is_some_and(|term| AUTHORED_TERMS.contains(&term));
            // `source` is source text beside the `hit` of a search hit and the spelling
            // of a type beside its `language`; elsewhere it is a typed address.
            let authored_source = fields.contains_key("hit") || fields.contains_key("language");
            fields.iter_mut().fold(false, |changed, (key, value)| {
                // A query row names its terms by variable, whatever the variable is.
                let term = value.get("type").and_then(serde_json::Value::as_str) == Some("iri");
                let authored = (authored_term && key == "value")
                    || (authored_source && key == "source")
                    || (AUTHORED_FIELDS.contains(&key.as_str()) && !term);
                (!authored && name_typed(worktrees, value)) | changed
            })
        }
        _ => false,
    }
}

/// The folder of the worktree named `name`, by `.` or its Git worktree name, in the
/// repository that holds `start`; `None` when the repository has no such worktree.
pub(crate) fn worktree_folder(start: &Path, name: &str) -> Option<PathBuf> {
    listed_folder(&mut ListedCheckouts::default(), start, name)
}

/// As [`worktree_folder`], from `checkouts`.
fn listed_folder(checkouts: &mut ListedCheckouts, start: &Path, name: &str) -> Option<PathBuf> {
    let wanted = match name {
        "." => Worktree::Main,
        name => Worktree::Name(name.to_owned()),
    };
    let (worktree, _) = checkouts.checkout(start, &wanted).ok()?;
    Some(worktree.root)
}

/// `value` with every live address that names a worktree by `.` or its Git worktree name,
/// as an answer writes it, rewritten to the folder of that worktree, which a read of the
/// repository that holds `start` takes. An address the repository cannot resolve stays as it
/// is, and the read refuses it.
pub(crate) fn address_folders(
    checkouts: &mut ListedCheckouts,
    start: &Path,
    value: &mut serde_json::Value,
) {
    use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};

    match value {
        serde_json::Value::String(text) if text.starts_with(SOURCE_ADDRESS_PREFIX) => {
            let Ok(address) = SourceAddress::parse(text) else {
                return;
            };
            let Some(name) = address
                .selector("worktree")
                .filter(|name| *name != "local" && !Path::new(name).is_absolute())
            else {
                return;
            };
            if address.namespace() != SourceNamespace::Local
                || address
                    .selector("project")
                    .is_some_and(|project| project != "local")
            {
                return;
            }
            let Some(folder) = listed_folder(checkouts, start, name) else {
                return;
            };
            let Some(folder) = folder.to_str() else {
                return;
            };
            if let Ok(address) = address.with_selector("worktree", folder) {
                address.as_str().clone_into(text);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                address_folders(checkouts, start, value);
            }
        }
        serde_json::Value::Object(fields) => {
            for value in fields.values_mut() {
                address_folders(checkouts, start, value);
            }
        }
        _ => {}
    }
}

/// The checkouts of the repository that holds one folder, as one listing found them.
#[derive(Clone, Debug)]
pub(crate) struct Checkouts {
    /// The folder of the project and the root of the checkout that holds it; `None` outside Git.
    project: Option<(PathBuf, PathBuf)>,
    worktrees: Vec<ContextWorktree>,
}

impl Checkouts {
    fn served(&self) -> Option<&Worktree> {
        if self.worktrees.len() < 2 {
            return None;
        }
        let (project, _) = self.project.as_ref()?;
        AddressWorktrees::holding(&self.worktrees, project)
    }

    pub(crate) fn of(start: &Path) -> Result<Self, RiftError> {
        let repository = match Repository::open(start) {
            Ok(repository) => repository,
            Err(error) if rift_history::is_live_only(&error) => {
                return Ok(Self {
                    project: None,
                    worktrees: vec![ContextWorktree::unversioned(canonical(start)?)],
                });
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            project: Some((
                repository.root().to_path_buf(),
                repository.worktree_root().to_path_buf(),
            )),
            worktrees: repository
                .worktrees()?
                .iter()
                .map(ContextWorktree::from_git)
                .collect(),
        })
    }

    /// Compares the canonical folder of a candidate with the one that was listed.
    pub(crate) fn serves(&self, root: &Path) -> bool {
        match &self.project {
            Some((project, _)) => project == root,
            None => self
                .worktrees
                .first()
                .is_some_and(|tree| tree.root() == root),
        }
    }

    pub(crate) fn package_worktrees(&self, context: &ReadContext, unnamed: bool) -> Vec<Worktree> {
        if !unnamed {
            return vec![context.worktree().clone()];
        }
        let mut names = self
            .worktrees
            .iter()
            .map(|tree| tree.worktree.clone())
            .collect::<Vec<_>>();
        names.sort_by(|left, right| {
            (left != &Worktree::Main)
                .cmp(&(right != &Worktree::Main))
                .then_with(|| left.as_str().cmp(right.as_str()))
        });
        names
    }

    /// The checkout `wanted` names, and the folder of the project in it.
    fn checkout(&self, wanted: &Worktree) -> Result<(ContextWorktree, PathBuf), RiftError> {
        let worktree = select_worktree(&self.worktrees, wanted)?.clone();
        if let Some(cause) = &worktree.unreadable {
            return errors::history::storage()
                .operation(format!("read HEAD of {}", worktree.context_value()))
                .detail(cause)
                .fail();
        }
        let folder = match &self.project {
            Some((project, checkout)) => project_folder(project, checkout, &worktree)?,
            None => worktree.root.clone(),
        };
        Ok((worktree, folder))
    }
}

/// The checkouts that the addresses of one call name. Each repository is opened, and its
/// worktrees are listed, for the first address that needs them.
#[derive(Clone, Debug, Default)]
pub(crate) struct ListedCheckouts(BTreeMap<PathBuf, Result<std::sync::Arc<Checkouts>, RiftError>>);

impl ListedCheckouts {
    /// Reuse the listing that checks a call's addresses to name its answers.
    pub(crate) fn addresses(&mut self, root: &Path) -> Option<AddressWorktrees> {
        let listed = self.list(root).ok()?;
        let served = listed.served()?.clone();
        let worktrees = listed.worktrees.clone();
        Some(AddressWorktrees { served, worktrees })
    }

    /// The worktree a live address names when this call already listed several.
    pub(crate) fn served(&self, root: &Path) -> Option<&Worktree> {
        self.0.get(root)?.as_ref().ok()?.served()
    }

    fn list(&mut self, start: &Path) -> Result<&Checkouts, RiftError> {
        self.0
            .entry(start.to_path_buf())
            .or_insert_with(|| Checkouts::of(start).map(std::sync::Arc::new))
            .as_deref()
            .map_err(Clone::clone)
    }

    /// The checkout `wanted` names in the repository that holds `start`, and the folder of the
    /// project in it.
    fn checkout(
        &mut self,
        start: &Path,
        wanted: &Worktree,
    ) -> Result<(ContextWorktree, PathBuf), RiftError> {
        self.list(start)?.checkout(wanted)
    }
}

/// Each query keeps the first meaning of a name in a project and checkout.
/// Only the revision is shared. Each service still selects its own profile and files.
#[derive(Clone, Default)]
pub(crate) struct QueryRevisions(pub(crate) rift_history::RevisionNames);

tokio::task_local! {
    static QUERY_REVISIONS: QueryRevisions;
}

impl QueryRevisions {
    pub(crate) async fn scope<T>(query: impl Future<Output = T>) -> T {
        QUERY_REVISIONS.scope(Self::default(), query).await
    }

    /// Capture before dispatching to a worker, which has no task-local state.
    pub(crate) fn current() -> Self {
        QUERY_REVISIONS.try_with(Clone::clone).unwrap_or_default()
    }

    pub(crate) fn resolve(
        &self,
        start: &Path,
        context: &ReadContext,
    ) -> Result<ResolvedContext, RiftError> {
        self.resolve_in(&Checkouts::of(start)?, context)
    }

    pub(crate) fn resolve_in(
        &self,
        checkouts: &Checkouts,
        context: &ReadContext,
    ) -> Result<ResolvedContext, RiftError> {
        resolve_with(checkouts, context, |folder, root| {
            self.reads(folder, root, context)
        })
    }

    pub(crate) fn resolve_sources(
        &self,
        start: &Path,
        context: &ReadContext,
    ) -> Result<ResolvedContext, RiftError> {
        resolve_with(&Checkouts::of(start)?, context, |folder, root| {
            if context.revision().is_some() {
                rift_server::require_history(&rift_server::load_configuration(folder)?)?;
            }
            self.reads(folder, root, context)
        })
    }

    fn reads(
        &self,
        folder: &Path,
        root: &Path,
        context: &ReadContext,
    ) -> Result<ContextReads, RiftError> {
        match (context.revision(), context.staged()) {
            (None, false) => Ok(ContextReads::Live),
            (None, true) => Ok(ContextReads::Staged {
                index: Repository::open(root)?.index_path(),
            }),
            (Some(name), _) => self
                .0
                .resolve(folder, &Repository::open(root)?, name)
                .map(ContextReads::Commit),
        }
    }
}

/// A query can be forwarded to one server or run here across several.
/// Leave revision selection to the one that plans its services.
pub(crate) fn route_context(
    start: &Path,
    context: &ReadContext,
    defer_revision: bool,
) -> Result<ResolvedContext<()>, RiftError> {
    resolve_with(&Checkouts::of(start)?, context, |folder, root| {
        if !defer_revision {
            QueryRevisions::default().reads(folder, root, context)?;
        }
        Ok(())
    })
}

/// Resolves `context` in the repository that holds `start`.
///
/// The worktree is found by its Git worktree name, by `.` for the main worktree, or by an
/// absolute file or folder inside it, which names the deepest worktree root that holds it. A
/// revision resolves inside that worktree as Git resolves it, so `HEAD` is the worktree's
/// own and a tag wins over a branch of the same name. A folder outside Git has one
/// checkout, `.`. A `start` below the root of its checkout is a project inside a larger
/// repository, and the context reads the same folder of the worktree it names.
///
/// # Errors
/// Returns `context_invalid` naming `project` for a context that names a registered project,
/// which the proxy that registers it resolves in that project's repository,
/// `context_worktree_unknown` with one row per worktree for a worktree the
/// repository does not have, `context_project_folder_missing` for a worktree without the
/// folder of the project, `context_profile_unknown` for a profile `rift.toml` does not
/// define, a history refusal for a revision that names no commit or for `revision` or
/// `staged` outside Git, and a storage or configuration refusal when the repository, the
/// `HEAD` of the worktree the context names, or `rift.toml` cannot be read.
pub(crate) fn resolve_context(
    start: &Path,
    context: &ReadContext,
) -> Result<ResolvedContext, RiftError> {
    resolve_context_in(&Checkouts::of(start)?, context)
}

pub(crate) fn resolve_context_in(
    checkouts: &Checkouts,
    context: &ReadContext,
) -> Result<ResolvedContext, RiftError> {
    QueryRevisions::default().resolve_in(checkouts, context)
}

fn resolve_with<R>(
    checkouts: &Checkouts,
    context: &ReadContext,
    read: impl FnOnce(&Path, &Path) -> Result<R, RiftError>,
) -> Result<ResolvedContext<R>, RiftError> {
    if context.project().is_some() {
        return errors::server::context_invalid()
            .key("project")
            .violation("a registered project is read through the connection that registers it")
            .fail();
    }
    // A branch, tag or commit has the same meaning in each checkout. Without a main
    // checkout, prefer the one holding the project: another may lack its folder or HEAD.
    let independent_commit = context
        .revision()
        .is_some_and(|revision| !ReadContext::lacks_worktree(&format!("revision={revision}")));
    let wanted = if context.reads_main_worktree()
        && independent_commit
        && !checkouts
            .worktrees
            .iter()
            .any(|worktree| worktree.worktree == Worktree::Main)
    {
        checkouts
            .project
            .as_ref()
            .and_then(|(_, root)| {
                checkouts
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.root() == root)
            })
            .or_else(|| checkouts.worktrees.first())
            .map_or(context.worktree(), |worktree| &worktree.worktree)
    } else {
        context.worktree()
    };
    let (worktree, folder) = checkouts.checkout(wanted)?;
    let reads = read(&folder, worktree.root())?;
    let profile = context
        .profile()
        .map(|name| resolve_profile(&folder, name))
        .transpose()?;
    Ok(ResolvedContext {
        context: context.clone().with_worktree(worktree.worktree.clone()),
        worktree,
        folder,
        reads,
        profile,
        worktrees: checkouts.worktrees.clone(),
    })
}

/// Checks both contexts before resolving either revision to the Source selectors
/// one comparison reads and the `from` and `to` contexts its answer names.
///
/// # Errors
/// Returns the refusal of [`resolve_context`] for either side, and `read_invalid` naming
/// the side for a context with `package`, which names no state of the repository.
pub(crate) fn change_selection(
    start: &Path,
    params: rift_protocol::change::ChangeParams,
) -> Result<
    (
        rift_protocol::change::ChangeSelection,
        AnswerContext,
        AnswerContext,
    ),
    RiftError,
> {
    let checkouts = Checkouts::of(start)?;
    let names = QueryRevisions::current();
    let select = |field: &str, context: Option<ReadContext>| {
        let context = context.unwrap_or_default();
        if context.package().is_some() {
            return errors::server::read_invalid()
                .field(field)
                .violation("a change compares states of the repository, not a package release")
                .fail();
        }
        let selected = resolve_with(&checkouts, &context, |folder, _| {
            rift_server::require_history(&rift_server::load_configuration(folder)?)
        })?;
        Ok((selected, context.reads_main_worktree()))
    };
    let from = select("from", params.from)?;
    let to = select("to", params.to)?;
    let side =
        |field: &str, (selected, main): (ResolvedContext<()>, bool)| -> Result<_, RiftError> {
            let reads = names.reads(
                selected.folder(),
                selected.worktree().root(),
                selected.context(),
            )?;
            let resolved = ResolvedContext {
                reads,
                context: selected.context,
                worktree: selected.worktree,
                folder: selected.folder,
                profile: selected.profile,
                worktrees: selected.worktrees,
            };
            let mut state = rift_protocol::change::LocalState {
                profile: resolved.profile().map(|profile| profile.name.clone()),
                ..rift_protocol::change::LocalState::default()
            };
            // Without a folder the comparison reads the worktree that holds `start`.
            let elsewhere = checkouts
                .served()
                .is_some_and(|served| served != resolved.worktree().worktree());
            if elsewhere || !main {
                state.worktree = Some(
                    resolved
                        .worktree()
                        .root()
                        .to_str()
                        .ok_or_else(|| {
                            errors::server::read_invalid()
                                .field(field)
                                .violation("the worktree folder is not UTF-8")
                                .error()
                        })?
                        .to_owned(),
                );
            }
            match resolved.reads() {
                ContextReads::Live => {}
                ContextReads::Staged { .. } => state.cached = true,
                ContextReads::Commit(commit) => {
                    state.revision = Some(commit.revision().commit_id());
                }
            }
            Ok((state, resolved.answer()))
        };
    let (from, from_context) = side("from", from)?;
    let (to, to_context) = side("to", to)?;
    let selection = rift_protocol::change::ChangeSelection {
        from,
        to,
        max_results: params.max_results,
        page: params.page,
    };
    Ok((selection, from_context, to_context))
}

/// One row per worktree, as an error that lists them writes it:
/// `context: worktree=agent-a  | /work/example-project/.claude/worktrees/agent-a  | main`.
/// Hidden characters of a folder or branch stand as escapes, so each worktree keeps one row.
pub(crate) fn worktree_rows(worktrees: &[ContextWorktree]) -> String {
    let cells: Vec<(String, String, String)> = worktrees
        .iter()
        .map(|worktree| {
            (
                format!("context: {}", worktree.context_value()),
                rift_core::visible(&worktree.printed_root()).into_owned(),
                rift_core::visible(worktree.branch().unwrap_or(DETACHED)).into_owned(),
            )
        })
        .collect();
    let context_width = cells.iter().map(|cell| cell.0.len()).max().unwrap_or(0);
    let root_width = cells.iter().map(|cell| cell.1.len()).max().unwrap_or(0);
    cells
        .iter()
        .map(|(context, root, branch)| {
            format!(
                "{context:<context_width$}{COLUMN_SEPARATOR}{root:<root_width$}{COLUMN_SEPARATOR}{branch}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The canonical form of `path`, which a request names. `None` when nothing is there, or when
/// `path` may not be resolved beside `worktrees`; see [`rift_core::may_resolve`].
fn resolved(worktrees: &[ContextWorktree], path: &str) -> Option<PathBuf> {
    let roots = worktrees.iter().map(|worktree| worktree.root.as_path());
    if !rift_core::may_resolve(Path::new(path), roots) {
        return None;
    }
    std::fs::canonicalize(path).ok()
}

fn select_worktree<'a>(
    worktrees: &'a [ContextWorktree],
    wanted: &Worktree,
) -> Result<&'a ContextWorktree, RiftError> {
    // A backslash can be part of a Git name even when the argument parser
    // recognizes a path spelling used on another platform.
    if let Worktree::Path(path) = wanted
        && let Some(listed) = worktrees
            .iter()
            .find(|tree| matches!(&tree.worktree, Worktree::Name(name) if name == path))
    {
        return Ok(listed);
    }
    let found = match (wanted, worktrees) {
        (Worktree::Main, [only]) => Some(only),
        (Worktree::Main | Worktree::Name(_), _) => worktrees
            .iter()
            .find(|worktree| worktree.worktree == *wanted),
        (Worktree::Path(path), _) => Path::new(path)
            .is_absolute()
            .then(|| resolved(worktrees, path))
            .flatten()
            .and_then(|folder| {
                worktrees
                    .iter()
                    .filter(|worktree| folder.starts_with(&worktree.root))
                    .max_by_key(|worktree| worktree.root.components().count())
            }),
    };
    found.ok_or_else(|| {
        let name = match wanted {
            Worktree::Main => ".",
            Worktree::Name(name) | Worktree::Path(name) => name,
        };
        errors::server::context_worktree_unknown()
            .worktree(rift_core::excerpt(name))
            .worktrees(worktree_rows(worktrees))
            .error()
    })
}

/// The folder in `worktree` of the project at `project`, at the path it has below the root
/// of its own `checkout`.
fn project_folder(
    project: &Path,
    checkout: &Path,
    worktree: &ContextWorktree,
) -> Result<PathBuf, RiftError> {
    // A project outside its checkout keeps its absolute path, which no worktree holds.
    let relative = project.strip_prefix(checkout).unwrap_or(project);
    if relative.as_os_str().is_empty() {
        return Ok(worktree.root.clone());
    }
    std::fs::canonicalize(worktree.root.join(relative))
        .ok()
        .filter(|folder| folder.is_dir() && folder.starts_with(&worktree.root))
        .ok_or_else(|| {
            errors::server::context_project_folder_missing()
                .worktree(rift_core::visible(worktree.worktree.as_str()))
                .folder(relative)
                .error()
        })
}

/// The profile `name` of the project at `folder`. The project whose `rift.toml` governs
/// `folder` has every profile that file defines; a folder below it has only the one it is
/// the root of.
fn resolve_profile(folder: &Path, name: &str) -> Result<ContextProfile, RiftError> {
    let file = rift_server::configuration_file(folder);
    let root = file.parent().unwrap_or(folder);
    let configuration = rift_server::load_configuration(root)?;
    let mut roots = rift_server::profile_roots(root, &configuration)?;
    if root != folder {
        roots.retain(|_, profile| profile.as_path() == folder);
    }
    let Some(profile_root) = roots.get(name) else {
        let profiles = if roots.is_empty() {
            "none".to_owned()
        } else {
            roots.keys().cloned().collect::<Vec<_>>().join(", ")
        };
        return Err(errors::server::context_profile_unknown()
            .profile(name)
            .profiles(profiles)
            .error());
    };
    Ok(ContextProfile {
        name: name.to_owned(),
        root: profile_root.clone(),
    })
}

fn canonical(path: &Path) -> Result<PathBuf, RiftError> {
    std::fs::canonicalize(path).map_err(|error| {
        errors::history::storage()
            .operation("canonicalize workspace root")
            .detail(&error)
            .error()
    })
}

#[cfg(test)]
mod tests;
