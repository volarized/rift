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

/// The release owner selected by the request context and optional source.
pub(super) fn selected_owner(
    context: &SymbolNamespace,
    source: Option<&SourceAddress>,
) -> Result<Option<SymbolAddressNamespace>, RiftError> {
    let source = source.map(release_owner).transpose()?.flatten();
    let selected = matches!(
        context,
        SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
    )
    .then(|| context.address_namespace());
    if selected
        .as_ref()
        .zip(source.as_ref())
        .is_some_and(|(selected, source)| selected != source)
    {
        return Err(source_invalid(
            "the context and source select different owners",
        ));
    }
    Ok(selected.or(source))
}

/// Selects one registry after checking that source and context agree.
pub(super) fn select_registry(
    source: Option<Registry>,
    context: Option<Registry>,
) -> Result<Option<Registry>, RiftError> {
    if source
        .as_ref()
        .zip(context.as_ref())
        .is_some_and(|(source, context)| source != context)
    {
        return Err(source_invalid(
            "the context and source select different registries",
        ));
    }
    Ok(source.or(context))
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

/// Checks registry selectors for the flow's selected owner; other endpoint owners keep their
/// own registries.
pub(super) fn validate_flow_registries(
    params: &rift_protocol::mcp_flows::FlowsToolParams,
) -> Result<(), RiftError> {
    let context = select_registry(params.registry.map(Into::into), params.context.registry())?;
    for source in [&params.from, &params.to]
        .into_iter()
        .filter_map(|endpoint| endpoint.source())
    {
        if release_owner(source)?.is_some_and(|owner| owner == params.context.address_namespace())
            || params.context.is_local()
        {
            let registry = source
                .selector("registry")
                .map(Registry::parse)
                .transpose()?;
            select_registry(registry, context.clone())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_flow_source_and_context_registries_must_agree()
    -> Result<(), Box<dyn std::error::Error>> {
        for (registry, accepted) in [("crates.io", true), ("registry.example", false)] {
            let request = serde_json::from_value(serde_json::json!({
                "context": SymbolNamespace::registry_package("cargo", "crates.io", "demo")?,
                "from": {"fqdn": "rift://symbol/rust/demo#parse", "source": format!("rift://source?namespace=cargo&registry={registry}&package=demo&revision=1.0.0&artifact=demo.crate&path=src/lib.rs")},
                "to": "rift://symbol/rust/demo#entry"
            }))?;
            assert_eq!(validate_flow_registries(&request).is_ok(), accepted);
        }
        Ok(())
    }
}
