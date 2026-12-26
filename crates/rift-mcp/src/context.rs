//! Resolves a context argument to what a read takes: a worktree, its live or staged files
//! or one commit, a release of a dependency, and a profile.

use std::path::{Path, PathBuf};

use rift_error::{RiftError, errors};
use rift_history::{GitWorktree, NamedRevision, Repository};
use rift_protocol::context::{AnswerContext, PackageUrl, ReadContext, Worktree};

/// Branch column of a worktree row whose `HEAD` is detached.
const DETACHED: &str = "detached";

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
    fn from_git(worktree: &GitWorktree) -> Self {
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
pub(crate) struct ResolvedContext {
    context: ReadContext,
    worktree: ContextWorktree,
    reads: ContextReads,
    profile: Option<ContextProfile>,
}

impl ResolvedContext {
    /// The context as an answer writes it: the worktree by `.` or its Git worktree name,
    /// never by a folder.
    pub(crate) const fn context(&self) -> &ReadContext {
        &self.context
    }

    /// The checkout the context names.
    pub(crate) const fn worktree(&self) -> &ContextWorktree {
        &self.worktree
    }

    /// The files the context reads.
    pub(crate) const fn reads(&self) -> &ContextReads {
        &self.reads
    }

    /// The release of a dependency the context names. Absent, the locked version.
    pub(crate) fn package(&self) -> Option<&PackageUrl> {
        self.context.package()
    }

    /// The profile the context names.
    pub(crate) const fn profile(&self) -> Option<&ContextProfile> {
        self.profile.as_ref()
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
        let worktrees: Vec<ContextWorktree> = Repository::open(root)
            .ok()?
            .worktrees()
            .ok()?
            .iter()
            .map(ContextWorktree::from_git)
            .collect();
        if worktrees.len() < 2 {
            return None;
        }
        let served = Self::holding(&worktrees, &std::fs::canonicalize(root).ok()?)?.clone();
        Some(Self { served, worktrees })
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
                Self::holding(&self.worktrees, &std::fs::canonicalize(folder).ok()?)?
            }
            Some(_) => return None,
        };
        address.with_selector("worktree", worktree.as_str()).ok()
    }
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
    let context = ReadContext::parse(&format!("worktree={name}")).ok()?;
    let resolved = resolve_context(start, &context).ok()?;
    Some(resolved.worktree().root().to_path_buf())
}

/// `value` with every live address that names a worktree by `.` or its Git worktree name,
/// as an answer writes it, rewritten to the folder of that worktree, which a read of the
/// repository that holds `start` takes. An address the repository cannot resolve stays as it
/// is, and the read refuses it.
pub(crate) fn address_folders(start: &Path, value: &mut serde_json::Value) {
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
            let Some(folder) = worktree_folder(start, name) else {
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
                address_folders(start, value);
            }
        }
        serde_json::Value::Object(fields) => {
            for value in fields.values_mut() {
                address_folders(start, value);
            }
        }
        _ => {}
    }
}

/// Resolves `context` in the repository that holds `start`.
///
/// The worktree is found by its Git worktree name, by `.` for the main worktree, or by an
/// absolute file or folder inside it, which names the deepest worktree root that holds it. A
/// revision resolves inside that worktree as Git resolves it, so `HEAD` is the worktree's
/// own and a tag wins over a branch of the same name. A folder outside Git has one
/// checkout, `.`.
///
/// # Errors
/// Returns `context_invalid` naming `project` for a context that names a registered project,
/// which the proxy that registers it resolves in that project's repository,
/// `context_worktree_unknown` with one row per worktree for a worktree the
/// repository does not have, `context_profile_unknown` for a profile `rift.toml` does not
/// define, a history refusal for a revision that names no commit or for `revision` or
/// `staged` outside Git, and a storage or configuration refusal when the repository, the
/// `HEAD` of the worktree the context names, or `rift.toml` cannot be read.
pub(crate) fn resolve_context(
    start: &Path,
    context: &ReadContext,
) -> Result<ResolvedContext, RiftError> {
    if context.project().is_some() {
        return errors::server::context_invalid()
            .key("project")
            .violation("a registered project is read through the connection that registers it")
            .fail();
    }
    let repository = Repository::open(start);
    let worktrees = match &repository {
        Ok(repository) => repository
            .worktrees()?
            .iter()
            .map(ContextWorktree::from_git)
            .collect(),
        Err(_) => vec![ContextWorktree::unversioned(canonical(start)?)],
    };
    let worktree = select_worktree(&worktrees, context.worktree())?.clone();
    if let Some(cause) = &worktree.unreadable {
        return errors::history::storage()
            .operation(format!("read HEAD of {}", worktree.context_value()))
            .detail(cause)
            .fail();
    }
    let reads = match (context.revision(), context.staged()) {
        (None, false) => ContextReads::Live,
        (None, true) => ContextReads::Staged {
            index: Repository::open(worktree.root())?.index_path(),
        },
        (Some(revision), _) => {
            ContextReads::Commit(Repository::open(worktree.root())?.resolve_named(revision)?)
        }
    };
    let profile = context
        .profile()
        .map(|name| resolve_profile(worktree.root(), name))
        .transpose()?;
    Ok(ResolvedContext {
        context: context.clone().with_worktree(worktree.worktree.clone()),
        worktree,
        reads,
        profile,
    })
}

/// Resolves the two contexts of a change call, each on its own, to the Source selectors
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
    let side = |field: &str, context: Option<ReadContext>| {
        let context = context.unwrap_or_default();
        if context.package().is_some() {
            return errors::server::read_invalid()
                .field(field)
                .violation("a change compares states of the repository, not a package release")
                .fail();
        }
        let resolved = resolve_context(start, &context)?;
        let mut state = rift_protocol::change::LocalState {
            profile: resolved.profile().map(|profile| profile.name.clone()),
            ..rift_protocol::change::LocalState::default()
        };
        if !context.reads_main_worktree() {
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
            ContextReads::Commit(named) => {
                state.revision = Some(named.revision().commit_id());
            }
        }
        Ok((state, resolved.answer()))
    };
    let (from, from_context) = side("from", params.from)?;
    let (to, to_context) = side("to", params.to)?;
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
pub(crate) fn worktree_rows(worktrees: &[ContextWorktree]) -> String {
    let cells: Vec<(String, String, &str)> = worktrees
        .iter()
        .map(|worktree| {
            (
                format!("context: {}", worktree.context_value()),
                worktree.printed_root(),
                worktree.branch().unwrap_or(DETACHED),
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

fn select_worktree<'a>(
    worktrees: &'a [ContextWorktree],
    wanted: &Worktree,
) -> Result<&'a ContextWorktree, RiftError> {
    let found = match wanted {
        Worktree::Main | Worktree::Name(_) => worktrees
            .iter()
            .find(|worktree| worktree.worktree == *wanted),
        Worktree::Path(path) => Path::new(path)
            .is_absolute()
            .then(|| std::fs::canonicalize(path).ok())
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
            .worktree(name)
            .worktrees(worktree_rows(worktrees))
            .error()
    })
}

fn resolve_profile(root: &Path, name: &str) -> Result<ContextProfile, RiftError> {
    let configuration = rift_server::load_configuration(root)?;
    let roots = rift_server::profile_roots(root, &configuration)?;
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
