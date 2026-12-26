//! Local source state selection and original-byte slicing.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use rift_core::FileIdentity;
use rift_error::{RiftError, errors};
use rift_history::{GitSourceState, Repository};
use rift_index::{WorkspaceContentCache, WorkspaceSourcePolicy};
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
) -> Result<LocalSourceBytes, RiftError> {
    LocalSourceBytes::new(resolved_file(address, policy, cache)?)
}

/// The resolved address of `address` and the original bytes of its whole file, whatever range
/// it selects. The file is bounded by the per-file byte limit of `policy`.
pub(super) fn local_file_bytes(
    address: &SourceAddress,
    policy: &WorkspaceSourcePolicy,
    cache: &WorkspaceContentCache,
) -> Result<(SourceAddress, Arc<Vec<u8>>), RiftError> {
    let file = resolved_file(address, policy, cache)?;
    Ok((file.address, file.bytes))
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
) -> Result<ResolvedFile, RiftError> {
    if address.namespace() != SourceNamespace::Local {
        return Err(unavailable(address));
    }
    let SourceTarget::Path(path) = address.target() else {
        return Err(unavailable(address));
    };
    let selection = rift_protocol::change::LocalState {
        project: address.selector("project").map(str::to_owned),
        worktree: address.selector("worktree").map(str::to_owned),
        profile: address.selector("profile").map(str::to_owned),
        ..Default::default()
    };
    let selected;
    let policy = if selection
        .project
        .as_deref()
        .is_some_and(|project| project != "local")
        || selection.profile.is_some()
        || selection.worktree.as_deref().is_some_and(|worktree| {
            worktree != "local" && Path::new(worktree) != policy.source_root()
        }) {
        let (root, configuration) = crate::local_source_root(policy.source_root(), &selection)?;
        let relative = address
            .selector("submodule")
            .map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
        selected = WorkspaceSourcePolicy::for_source(
            &root,
            policy.source_limits(),
            &rift_core::SourceVisibility::from(&configuration.source),
            &rift_core::TextFileInclusion::from(&configuration),
            &relative,
        )?;
        &selected
    } else {
        policy
    };
    let root = policy.source_root();
    let selected_root = root.to_str().ok_or_else(|| unavailable(address))?;
    let submodule = address.selector("submodule");
    let relative = submodule.map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
    if !policy.visible(&root.join(&relative)) {
        return Err(unavailable(address));
    }
    let git = |file: &rift_history::GitSourceFile| -> Result<_, RiftError> {
        let bytes = cache.git_source_bytes(file, policy.source_limits())?;
        let identity = FileIdentity::Blob {
            id: file.blob(),
            length: bytes.len() as u64,
        };
        Ok((bytes, identity))
    };
    let ((bytes, identity), revision) = match address.selector("revision") {
        Some(revision) => {
            let repository = Repository::open(root)?;
            let revision = repository.resolve(revision)?;
            let id = revision.commit_id();
            let file = repository
                .select_source(GitSourceState::Commit(revision), submodule)?
                .file(path)?
                .ok_or_else(|| not_found(address))?;
            (git(&file)?, Some(id))
        }
        None if address.selector("cached").is_some() => {
            let file = Repository::open(root)?
                .select_source(GitSourceState::Index, submodule)?
                .file(path)?
                .ok_or_else(|| not_found(address))?;
            (git(&file)?, None)
        }
        None => {
            if let Some(submodule) = submodule {
                rift_history::validate_saved_submodule(root, submodule)?;
            }
            let (bytes, stat) = policy.source_bytes(&relative).map_err(|error| {
                if absent(&root.join(&relative)) {
                    not_found(address)
                } else {
                    error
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

/// Whether nothing exists at `path`.
fn absent(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    })
}

fn not_found(address: &SourceAddress) -> RiftError {
    errors::server::read_not_found()
        .path(address.to_string())
        .error()
}

fn unavailable(address: &SourceAddress) -> RiftError {
    errors::server::read_source_unavailable()
        .path(address.to_string())
        .error()
}

#[cfg(test)]
mod tests;
