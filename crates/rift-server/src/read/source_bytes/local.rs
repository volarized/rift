//! Local source state selection and original-byte slicing.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use rift_core::FileIdentity;
use rift_error::{RiftError, errors};
use rift_history::{GitSourceState, Repository};
use rift_index::{WorkspaceContentCache, WorkspaceSourcePolicy};
use rift_protocol::change::LocalState;
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};

/// The selected source address and its original bytes, before text decoding.
#[derive(Debug)]
pub(super) struct LocalSourceBytes {
    address: SourceAddress,
    root: PathBuf,
    identity: FileIdentity,
    bytes: Arc<Vec<u8>>,
    range: std::ops::Range<usize>,
}

impl LocalSourceBytes {
    /// The resolved address, including full commit and requested worktree selectors.
    #[must_use]
    pub(super) fn address(&self) -> &SourceAddress {
        &self.address
    }

    /// The accepted source root this selection resolved to.
    #[must_use]
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    /// The Git blob or saved-file stat record naming the complete file's bytes.
    #[must_use]
    pub(super) const fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    /// Original bytes of the complete file, before decoding.
    #[must_use]
    pub(super) fn whole_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Original bytes in the validated half-open range.
    #[must_use]
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes[self.range.clone()]
    }
}

/// Resolves original local bytes before decoding or syntax projection.
pub(super) fn local_source_bytes(
    address: &SourceAddress,
    policy: &WorkspaceSourcePolicy,
    cache: &WorkspaceContentCache,
    cancelled: &dyn Fn() -> bool,
) -> Result<LocalSourceBytes, RiftError> {
    LocalSourceBytes::new(resolved_file(address, policy, cache, cancelled)?)
}

#[derive(Debug)]
struct RootPolicy {
    sources: WorkspaceSourcePolicy,
    history: Result<(), RiftError>,
}

fn history_at(root: &Path) -> Result<(), RiftError> {
    crate::require_history(&crate::load_configuration(root)?)
}

/// Reads the files of several source addresses, one after another. The configuration, the
/// checkout and the path policy of each project, profile and worktree they name are read once.
#[derive(Debug)]
pub struct SourceFiles {
    served: WorkspaceSourcePolicy,
    served_history: Option<Result<(), RiftError>>,
    revisions: rift_history::RevisionNames,
    /// The policy of each other root an address named, or why it has none.
    others: Vec<(LocalState, Result<RootPolicy, RiftError>)>,
    /// The pauses left for saved files that are being changed.
    pauses: u32,
}

impl SourceFiles {
    /// A reader for the root of `served`, a policy of [`WorkspaceSourcePolicy::for_sources`],
    /// and for the roots that addresses name from there.
    #[must_use]
    pub fn new(served: WorkspaceSourcePolicy) -> Self {
        Self {
            revisions: rift_history::RevisionNames::default(),
            served,
            served_history: None,
            others: Vec::new(),
            pauses: WorkspaceSourcePolicy::READ_PAUSES_MAX,
        }
    }

    /// Shares the revision names and accepted settings of this call.
    #[must_use]
    pub fn with_context(
        mut self,
        names: rift_history::RevisionNames,
        settings: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> Self {
        self.revisions = names;
        self.served_history = Some(crate::require_history(settings));
        self
    }

    /// Reads the whole file of `address` from saved files, stage 0 or a resolved commit, whatever
    /// range it selects: the file's address as this reader resolves it, and its original bytes,
    /// at most the per-file byte limit of the served policy.
    ///
    /// # Errors
    /// Refuses what [`ReadService::read_source`](crate::ReadService::read_source) refuses,
    /// without its bound on the bytes of one read. A file that does not exist is
    /// `read_not_found`, and one that this process may not open is `read_permission_denied`.
    pub fn read(
        &mut self,
        address: &SourceAddress,
        cache: &WorkspaceContentCache,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(SourceAddress, Arc<Vec<u8>>), RiftError> {
        let relative = relative_path(address, local_path(address)?);
        self.served
            .select_source(&relative)
            .map_err(|error| source_refusal(address, error))?;
        let committed = address.selector("revision").is_some();
        let policy: &WorkspaceSourcePolicy = match other_root(address, &self.served) {
            None => {
                if committed {
                    self.served_history
                        .get_or_insert_with(|| history_at(self.served.source_root()))
                        .clone()?;
                }
                &self.served
            }
            Some(state) => {
                let known = self.others.iter().position(|(other, _)| *other == state);
                let position = known.unwrap_or_else(|| {
                    let policy = root_policy(&self.served, &state);
                    self.others.push((state, policy));
                    self.others.len() - 1
                });
                let policy = self.others[position]
                    .1
                    .as_mut()
                    .map_err(|error| error.clone())?;
                if committed {
                    policy.history.clone()?;
                }
                policy
                    .sources
                    .select_source(&relative)
                    .map_err(|error| source_refusal(address, error))?;
                &policy.sources
            }
        };
        let file = selected_file(
            address,
            policy,
            cache,
            cancelled,
            &mut self.pauses,
            &self.revisions,
        )?;
        Ok((file.address.without_range(), file.bytes))
    }
}

/// One selected file: its resolved address, accepted root, identity and original bytes.
struct ResolvedFile {
    address: SourceAddress,
    root: PathBuf,
    identity: FileIdentity,
    bytes: Arc<Vec<u8>>,
}

fn resolved_file(
    address: &SourceAddress,
    policy: &WorkspaceSourcePolicy,
    cache: &WorkspaceContentCache,
    cancelled: &dyn Fn() -> bool,
) -> Result<ResolvedFile, RiftError> {
    let relative = relative_path(address, local_path(address)?);
    let mut pauses = WorkspaceSourcePolicy::READ_PAUSES_MAX;
    let names = rift_history::RevisionNames::default();
    let committed = address.selector("revision").is_some();
    let Some(state) = other_root(address, policy) else {
        if committed {
            history_at(policy.source_root())?;
        }
        return selected_file(address, policy, cache, cancelled, &mut pauses, &names);
    };
    let RootPolicy {
        mut sources,
        history,
    } = root_policy(policy, &state)?;
    if committed {
        history?;
    }
    sources
        .select_source(&relative)
        .map_err(|error| source_refusal(address, error))?;
    selected_file(address, &sources, cache, cancelled, &mut pauses, &names)
}

/// The path of the file `address` names in its project, profile or submodule.
fn local_path(address: &SourceAddress) -> Result<&str, RiftError> {
    match address.target() {
        SourceTarget::Path(path) if address.namespace() == SourceNamespace::Local => Ok(path),
        _ => Err(unavailable(address)),
    }
}

/// `path` of `address` from the source root that holds it.
fn relative_path(address: &SourceAddress, path: &str) -> String {
    address
        .selector("submodule")
        .map_or_else(|| path.to_owned(), |child| format!("{child}/{path}"))
}

/// The project, profile and worktree of `address`, when they name another root than `policy`
/// reads.
fn other_root(address: &SourceAddress, policy: &WorkspaceSourcePolicy) -> Option<LocalState> {
    let state = LocalState {
        project: address.selector("project").map(str::to_owned),
        worktree: address.selector("worktree").map(str::to_owned),
        profile: address.selector("profile").map(str::to_owned),
        ..Default::default()
    };
    let other = state
        .project
        .as_deref()
        .is_some_and(|project| project != "local")
        || state.profile.is_some()
        || state.worktree.as_deref().is_some_and(|worktree| {
            worktree != "local" && Path::new(worktree) != policy.source_root()
        });
    other.then_some(state)
}

/// The policy that reads sources of the root `state` names from the root of `policy`.
fn root_policy(
    policy: &WorkspaceSourcePolicy,
    state: &LocalState,
) -> Result<RootPolicy, RiftError> {
    let (root, configuration) = crate::local_source_root(policy.source_root(), state)?;
    let sources = WorkspaceSourcePolicy::for_sources(
        &root,
        policy.source_limits(),
        &rift_core::SourceVisibility::from(&configuration.source),
        &rift_core::TextFileInclusion::from(&configuration),
    )?;
    Ok(RootPolicy {
        sources,
        history: crate::require_history(&configuration),
    })
}

/// Reads the file of `address` below the root of `policy`, which makes it visible. A saved file
/// that is being changed takes from `pauses` until it rests.
fn selected_file(
    address: &SourceAddress,
    policy: &WorkspaceSourcePolicy,
    cache: &WorkspaceContentCache,
    cancelled: &dyn Fn() -> bool,
    pauses: &mut u32,
    names: &rift_history::RevisionNames,
) -> Result<ResolvedFile, RiftError> {
    let path = local_path(address)?;
    let root = policy.source_root();
    let selected_root = root.to_str().ok_or_else(|| unavailable(address))?;
    let submodule = address.selector("submodule");
    let relative = relative_path(address, path);
    let absolute = root.join(&relative);
    if (address.selector("revision").is_some() || address.selector("cached").is_some())
        && !policy.visible(&absolute)
    {
        return Err(source_refusal(address, policy.hidden_refusal(&relative)));
    }
    // The rules for files show a folder that those for folders hide: it answers as a missing one.
    let hides_folder = !policy.may_include_descendant(&absolute);
    let git = |file: &rift_history::GitSourceFile| -> Result<_, RiftError> {
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let bytes = cache.git_source_bytes(file, policy.source_limits())?;
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let identity = FileIdentity::Blob {
            id: file.blob(),
            length: bytes.len() as u64,
        };
        Ok((bytes, identity))
    };
    let stored = |selection: rift_history::GitSourceSelection| match selection.file(path) {
        Ok(Some(file)) => git(&file),
        Ok(None) => Err(not_found(address)),
        Err(error)
            if hides_folder && error.slug() == errors::server::read_source_unavailable::SLUG =>
        {
            Err(not_found(address))
        }
        Err(error) => Err(error),
    };
    let ((bytes, identity), revision) = match address.selector("revision") {
        Some(revision) => {
            let repository = Repository::open(root)?;
            let revision = names
                .resolve(root, &repository, revision)?
                .revision()
                .clone();
            let id = revision.commit_id();
            let selection =
                repository.select_source(GitSourceState::Commit(revision), submodule)?;
            (stored(selection)?, Some(id))
        }
        None if address.selector("cached").is_some() => {
            let repository = Repository::open(root)?;
            let selection = repository.select_source(GitSourceState::Index, submodule)?;
            (stored(selection)?, None)
        }
        None => {
            policy.check_folders().map_err(|error| {
                if !policy.visible(&absolute) {
                    source_refusal(address, policy.hidden_refusal(&relative))
                } else if error.slug() == errors::server::read_not_found::SLUG {
                    not_found(address)
                } else {
                    error
                }
            })?;
            if let Some(submodule) = submodule {
                rift_history::validate_saved_submodule(root, submodule)?;
            }
            let end = address.range().map_or(0, |range| range.end);
            let read = policy.settled_source_bytes(&relative, end, pauses, cancelled);
            let (bytes, stat) = read.map_err(|error| {
                if (error.slug() == errors::server::read_storage::SLUG && absent(&absolute))
                    || (hides_folder && absolute.is_dir())
                {
                    not_found(address)
                } else {
                    source_refusal(address, error)
                }
            })?;
            ((Arc::new(bytes), FileIdentity::Stat(stat)), None)
        }
    };
    let worktree = address
        .selector("worktree")
        .filter(|value| *value != "local")
        .map(std::fs::canonicalize)
        .transpose()
        .map_err(|_| unavailable(address))?;
    let worktree = worktree
        .as_deref()
        .map_or(Some(selected_root), |path| path.to_str())
        .ok_or_else(|| unavailable(address))?;
    let address = resolved_address(address, worktree, revision.as_deref())?;
    Ok(ResolvedFile {
        address,
        root: root.to_path_buf(),
        identity,
        bytes,
    })
}

impl LocalSourceBytes {
    fn new(file: ResolvedFile) -> Result<Self, RiftError> {
        let ResolvedFile {
            address,
            root,
            identity,
            bytes,
        } = file;
        let range = match address.range() {
            Some(range) => {
                let start = usize::try_from(range.start).map_err(|_| unavailable(&address))?;
                let end = usize::try_from(range.end).map_err(|_| unavailable(&address))?;
                if bytes.get(start..end).is_none() {
                    return Err(unavailable(&address));
                }
                start..end
            }
            None => 0..bytes.len(),
        };
        if range.len() as u64 > rift_protocol::read::SOURCE_READ_BYTES_MAX {
            return Err(unavailable(&address));
        }
        Ok(Self {
            address,
            root,
            identity,
            bytes,
            range,
        })
    }
}

fn resolved_address(
    address: &SourceAddress,
    root: &str,
    revision: Option<&str>,
) -> Result<SourceAddress, RiftError> {
    let mut builder = SourceAddress::builder(SourceNamespace::Local, address.target().clone());
    for key in ["project", "profile", "submodule", "cached"] {
        if let Some(value) = address.selector(key) {
            builder = builder.selector(key, value);
        }
    }
    if address.selector("worktree").is_some() {
        builder = builder.selector("worktree", root);
    }
    if let Some(revision) = revision {
        builder = builder.selector("revision", revision);
    }
    if let Some(range) = address.range() {
        builder = builder.range(range.clone());
    }
    builder.build()
}

/// Whether nothing exists at `path`, also because no file there can have its name.
fn absent(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::NotADirectory
                | std::io::ErrorKind::InvalidFilename
        )
    })
}

/// The refusal of `address` for `error`, which a source policy gave its path. A
/// `read_not_found` names the address, as it does for a path where nothing exists.
#[must_use]
pub fn source_refusal(address: &SourceAddress, error: RiftError) -> RiftError {
    if error.slug() == errors::server::read_not_found::SLUG {
        not_found(address)
    } else {
        error
    }
}

fn not_found(address: &SourceAddress) -> RiftError {
    errors::server::read_not_found()
        .path(rift_core::excerpt(&address.to_string()))
        .error()
}

fn unavailable(address: &SourceAddress) -> RiftError {
    errors::server::read_source_unavailable()
        .path(rift_core::excerpt(&address.to_string()))
        .error()
}

#[cfg(test)]
mod tests;
