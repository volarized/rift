//! The package or runtime release a symbol read's source selects.

use rift_error::{RiftError, errors};
use rift_protocol::identity::{
    Registry, SourceAddress, SourceNamespace, SymbolAddressNamespace, SymbolNamespace,
};
use rift_protocol::language::ShippedLanguage;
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

/// Refuses the first package target of a flow read that the global index does not serve: the
/// context owner, the owner a release revision names, and the owner of each endpoint source.
/// The answer is the one of a library no reader holds.
///
/// # Errors
/// Returns that answer for an unserved owner.
pub(super) fn served_flow(
    params: &rift_protocol::mcp_flows::FlowsToolParams,
    dependencies: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<(), crate::server::ToolFailure> {
    let selected = select_registry(params.registry.map(Into::into), params.context.registry())
        .ok()
        .flatten();
    let context = params.context.address_namespace();
    let named = !params.context.is_local();
    let release = params
        .revision
        .as_ref()
        .filter(|revision| revision.release_version().is_some());
    let mut targets = Vec::new();
    if named {
        targets.push((context.clone(), selected.clone(), release));
    }
    if let Some(owner) = release.and_then(Revision::owner)
        && owner != context
    {
        targets.push((owner, None, release));
    }
    for source in [&params.from, &params.to]
        .into_iter()
        .filter_map(|endpoint| endpoint.source())
    {
        let Ok(Some(owner)) = release_owner(source) else {
            continue;
        };
        let registry = source
            .selector("registry")
            .and_then(|registry| Registry::parse(registry).ok())
            .or_else(|| {
                (owner == context || !named)
                    .then(|| selected.clone())
                    .flatten()
            });
        targets.push((owner, registry, None));
    }
    for (owner, registry, revision) in targets {
        rift_server::require_runtime_version(dependencies, &owner).map_err(super::read_failure)?;
        crate::global::served_release(
            dependencies,
            &owner,
            registry.as_ref(),
            revision.filter(|revision| revision.owner().as_ref() == Some(&owner)),
            registries,
        )
        .map_err(|_| super::unserved_target(&owner))?;
    }
    for endpoint in [&params.from, &params.to] {
        let symbol = match endpoint {
            rift_protocol::mcp_flows::FlowEndpoint::Symbol(symbol) => symbol,
            rift_protocol::mcp_flows::FlowEndpoint::Selection(selection) => &selection.fqdn,
            rift_protocol::mcp_flows::FlowEndpoint::Source(_) => continue,
        };
        served_symbol(symbol, dependencies, registries)?;
    }
    Ok(())
}

/// Refuses a symbol address in a package the global index does not serve.
fn served_symbol(
    symbol: &rift_protocol::identity::SymbolAddress,
    dependencies: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<(), crate::server::ToolFailure> {
    unserved_package(symbol, dependencies, registries)
        .map_or(Ok(()), |owner| Err(super::unserved_target(&owner)))
}

/// The package a symbol address names that the dependency context records as not canonical or
/// at a registry the global index does not serve. A bare address names no registry, so every
/// recorded package whose name opens its module path is checked. Where the language of the
/// address has a package manager, only the packages of that manager are.
pub(in crate::server::candidates) fn unserved_package(
    symbol: &rift_protocol::identity::SymbolAddress,
    dependencies: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Option<rift_protocol::identity::SymbolAddressNamespace> {
    let manager =
        ShippedLanguage::of(&symbol.language()).and_then(ShippedLanguage::package_manager);
    dependencies
        .entries()
        .iter()
        .filter(|entry| manager.is_none_or(|manager| entry.manager == manager))
        .filter(|entry| in_package(symbol, &entry.name))
        .map(|entry| SymbolNamespace::Package {
            manager: entry.manager.clone(),
            registry: (),
            name: entry.name.clone(),
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .find(|owner| crate::global::served_entries(dependencies, owner, None, registries).is_err())
}

/// Whether the module path of `symbol` opens with the package `name`.
pub(in crate::server::candidates) fn in_package(
    symbol: &rift_protocol::identity::SymbolAddress,
    name: &str,
) -> bool {
    let module = symbol
        .as_str()
        .strip_prefix("rift://symbol/")
        .and_then(|rest| rest.split_once('/').map(|(_, path)| path))
        .map_or("", |path| path.split('#').next().unwrap_or(path));
    let (module, name) = (module_key(module), module_key(name));
    !name.is_empty()
        && module
            .strip_prefix(&name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '.']))
}

/// The spelling under which a package name and a module path compare: lower case, with `-`
/// and `::` read as the separators of the module path.
fn module_key(value: &str) -> String {
    value.to_lowercase().replace("::", "/").replace('-', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// crates.io serves `semver`; the npm package of that name sits at a private registry.
    #[test]
    fn a_package_of_another_manager_does_not_refuse_an_address()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::dependencies::{
            PackageAvailability, PackageContextEntry, PackageSelector,
        };

        let entry = |manager: &str, registry: &str, availability| {
            let version = PackageSelector::Version("1.0.0".to_owned());
            let mut entry = PackageContextEntry::new(manager, "semver", version, availability);
            entry.registry = Some(registry.to_owned());
            entry
        };
        let mut context = rift_dependency::DependencyContext::default();
        context.add_standard_libraries(rift_dependency::StandardLibraryAnswer {
            entries: vec![
                entry("cargo", "crates.io", PackageAvailability::Canonical),
                entry(
                    "npm",
                    "npm.private.example.test",
                    PackageAvailability::PrivateRegistry,
                ),
            ],
            ..rift_dependency::StandardLibraryAnswer::default()
        });
        let registries = rift_protocol::configuration::RegistryConfiguration::default();
        let npm = SymbolNamespace::Package {
            manager: "npm".to_owned(),
            registry: (),
            name: "semver".to_owned(),
        };
        for (address, refused) in [
            ("rift://symbol/rust/semver#Version", None),
            ("rift://symbol/typescript/semver#SemVer", Some(&npm)),
            ("rift://symbol/javascript/semver#SemVer", Some(&npm)),
        ] {
            let address = rift_protocol::identity::SymbolAddress::parse(address)?;
            assert_eq!(
                unserved_package(&address, &context, &registries).as_ref(),
                refused,
                "{address}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_flow_reports_the_failed_version_command() -> Result<(), Box<dyn std::error::Error>> {
        for (library, command) in [
            (rift_dependency::StandardLibrary::Rust, "rustc --version"),
            (rift_dependency::StandardLibrary::Node, "node --version"),
        ] {
            let mut context = rift_dependency::DependencyContext::default();
            context.add_standard_libraries(rift_dependency::StandardLibraryAnswer {
                failed_versions: vec![(library, format!("{command}: toolchain missing"))],
                ..Default::default()
            });
            let request = serde_json::from_value(serde_json::json!({
                "context": library.symbol_namespace(),
                "from": "rift://symbol/rust/demo#parse",
                "to": "rift://symbol/rust/demo#entry"
            }))?;
            let failure = super::served_flow(
                &request,
                &context,
                &rift_protocol::configuration::RegistryConfiguration::default(),
            )
            .expect_err("the flow needs the selected runtime");
            let message = rmcp::ErrorData::from(failure).message;
            assert!(
                message.contains(command)
                    && message.contains("toolchain missing")
                    && message.contains("Fix the toolchain"),
                "{message}"
            );
        }
        Ok(())
    }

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
