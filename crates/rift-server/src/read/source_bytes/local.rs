//! Local source state selection and original-byte slicing.

use std::sync::Arc;

use rift_core::FileIdentity;
use rift_error::{RiftError, errors};
use rift_history::{GitSourceState, Repository};
use rift_index::{WorkspaceContentCache, WorkspaceSourcePolicy};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};

/// The selected source address and its original bytes, before text decoding.
#[derive(Debug)]
pub(super) struct LocalSourceBytes {
    address: SourceAddress,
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
    let root = policy.source_root();
    let SourceTarget::Path(path) = address.target() else {
        return Err(unavailable(address));
    };
    let selected_root = root.to_str().ok_or_else(|| unavailable(address))?;
    if address.selector("project").is_some()
        || address.selector("profile").is_some()
        || address.namespace() != SourceNamespace::Local
        || address
            .selector("worktree")
            .is_some_and(|value| value != selected_root)
    {
        return Err(unavailable(address));
    }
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
            let file = repository.source_file(GitSourceState::Commit(revision), submodule, path)?;
            (git(&file)?, Some(id))
        }
        None if address.selector("cached").is_some() => {
            let file =
                Repository::open(root)?.source_file(GitSourceState::Index, submodule, path)?;
            (git(&file)?, None)
        }
        None => {
            if let Some(submodule) = submodule {
                saved_child(root, submodule)?;
            }
            let (bytes, stat) = policy.source_bytes(&relative)?;
            ((Arc::new(bytes), FileIdentity::Stat(stat)), None)
        }
    };
    let address = resolved_address(address, selected_root, revision.as_deref())?;
    LocalSourceBytes::new(address, identity, bytes)
}

impl LocalSourceBytes {
    fn new(
        address: SourceAddress,
        identity: FileIdentity,
        bytes: Arc<Vec<u8>>,
    ) -> Result<Self, RiftError> {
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
    for key in ["submodule", "cached"] {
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

fn saved_child(root: &std::path::Path, submodule: &str) -> Result<(), RiftError> {
    // Each directory prefix may be an ordinary directory or an initialized child checkout.
    // At least the final prefix must be a child, rather than discovery finding its parent.
    let mut child = root.to_path_buf();
    for component in submodule.split('/') {
        child.push(component);
        let metadata = std::fs::symlink_metadata(&child).map_err(|error| {
            errors::server::read_storage()
                .operation("read child checkout")
                .path(submodule)
                .io(error)
                .error()
        })?;
        if !metadata.is_dir() {
            return errors::server::read_source_unavailable()
                .path(submodule)
                .fail();
        }
    }
    let repository = Repository::open(&child)?;
    if repository.worktree_root() != repository.root() {
        return errors::server::read_source_unavailable()
            .path(submodule)
            .fail();
    }
    Ok(())
}

fn unavailable(address: &SourceAddress) -> RiftError {
    errors::server::read_source_unavailable()
        .path(address.to_string())
        .error()
}

#[cfg(test)]
mod tests;
