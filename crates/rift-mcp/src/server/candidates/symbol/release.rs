//! The package or runtime release a symbol read's source selects.

use rift_error::{RiftError, errors};
use rift_protocol::identity::{
    Registry, SourceAddress, SourceNamespace, SymbolAddressNamespace, SymbolNamespace,
};
use rift_protocol::revision::Revision;

/// The package or runtime owner a collected source names, or `None` for a source another
/// reader serves.
///
/// # Errors
/// Refuses a package source without its package, or a standard-library source without its
/// runtime.
pub(super) fn release_owner(
    source: &SourceAddress,
) -> Result<Option<SymbolAddressNamespace>, RiftError> {
    let manager = match source.namespace() {
        SourceNamespace::Cargo => "cargo",
        SourceNamespace::Npm => "npm",
        SourceNamespace::Pypi => "pypi",
        SourceNamespace::Maven => "maven",
        SourceNamespace::Stdlib => {
            let runtime = source
                .selector("runtime")
                .ok_or_else(|| source_invalid("a standard-library source names its runtime"))?;
            return Ok(Some(SymbolNamespace::Runtime {
                runtime: runtime.to_owned(),
            }));
        }
        SourceNamespace::Local | SourceNamespace::Git | SourceNamespace::Url => return Ok(None),
    };
    let name = source
        .selector("package")
        .ok_or_else(|| source_invalid("a package source names its package"))?;
    Ok(Some(SymbolNamespace::Package {
        manager: manager.to_owned(),
        registry: (),
        name: name.to_owned(),
    }))
}

/// The registry and release `source` pins for `owner`, before the workspace's defaults and
/// dependency pins fill what it leaves open. A request `revision` must agree with the
/// source's version.
///
/// # Errors
/// Refuses an invalid registry or version, or a request revision naming another release.
pub(super) fn source_release(
    owner: &SymbolAddressNamespace,
    source: &SourceAddress,
    requested: Option<&Revision>,
) -> Result<(Option<Registry>, Option<Revision>), RiftError> {
    let registry = source
        .selector("registry")
        .map(Registry::parse)
        .transpose()?;
    let pinned = source
        .selector("revision")
        .map(|version| {
            let bound = match owner {
                SymbolNamespace::Package { manager, name, .. } => {
                    let registry = registry.as_ref().map_or_else(
                        || SymbolNamespace::default_registry(manager).unwrap_or_default(),
                        Registry::as_str,
                    );
                    SymbolNamespace::registry_package(manager, registry, name)?
                }
                _ => owner.with_registry(None)?,
            };
            Revision::release(&bound, version)
        })
        .transpose()?;
    match (pinned, requested) {
        (Some(pinned), Some(requested)) if &pinned != requested => Err(source_invalid(
            "the source and the request name different releases",
        )),
        (Some(pinned), _) => Ok((registry, Some(pinned))),
        (None, requested) => Ok((registry, requested.cloned())),
    }
}

fn source_invalid(violation: &str) -> RiftError {
    errors::server::read_invalid()
        .field("source")
        .violation(violation)
        .error()
}
