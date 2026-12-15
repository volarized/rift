//! Candidates of package and runtime symbols, read from the release a source selects.

use rift_error::{RiftError, errors};
use rift_protocol::identity::{
    Registry, ReleaseOrigin, SourceAddress, SourceNamespace, SymbolAddress, SymbolAddressNamespace,
    SymbolNamespace,
};
use rift_protocol::read::{Symbol, SymbolInclude};
use rift_protocol::revision::Revision;
use rift_protocol::source_bytes::selected_source_address;
use rift_protocol::symbol_read::{
    CandidateSymbol, ExactSymbolResult, ExactSymbolsParams, SYMBOL_MAX_RESULTS, SymbolBinding,
    SymbolCandidate, SymbolCandidatesParams, SymbolCandidatesResult, SymbolContribution,
    SymbolFqdns, SymbolSource, SymbolSourceInclude, SymbolUnavailableReason,
};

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

/// The first page of the exact read of each requested address at one release.
///
/// # Errors
/// Refuses an invalid address list or registry.
pub(super) fn exact_request(
    addresses: &[SymbolAddress],
    owner: &SymbolAddressNamespace,
    registry: Option<Registry>,
    revision: Option<Revision>,
) -> Result<ExactSymbolsParams, RiftError> {
    let context = owner.with_registry(registry.as_ref())?;
    let fqdn = SymbolFqdns::new(addresses.to_vec()).map_err(|violation| {
        errors::server::read_invalid()
            .field("fqdn")
            .violation(violation.to_string())
            .error()
    })?;
    Ok(ExactSymbolsParams {
        context,
        fqdn,
        registry,
        include: SymbolInclude::default(),
        revision,
        page: 1,
        max_results: SYMBOL_MAX_RESULTS,
    })
}

/// Page `page` of the exact read of one found `identity`, pinned to the `revision` its
/// first page established.
pub(super) fn exact_page(
    first: &ExactSymbolsParams,
    identity: &SymbolAddress,
    revision: &Revision,
    page: u64,
) -> ExactSymbolsParams {
    ExactSymbolsParams {
        fqdn: SymbolFqdns::one(identity.clone()),
        revision: Some(revision.clone()),
        page,
        ..first.clone()
    }
}

pub(super) fn accept_page(
    answer: &ExactSymbolResult,
    identity: &SymbolAddress,
    revision: &Revision,
    expected: &rift_protocol::read::Pagination,
) -> Result<u64, RiftError> {
    match answer {
        ExactSymbolResult::Found {
            symbol,
            revision: actual,
            pagination,
            declarations,
            ..
        } if symbol.fqdn.as_ref() == Some(identity)
            && actual == revision
            && pagination == expected =>
        {
            Ok(declarations.len() as u64)
        }
        _ => Err(invalid_page()),
    }
}

pub(super) fn invalid_page() -> RiftError {
    errors::client::response_invalid()
        .operation("symbols")
        .field("pagination")
        .violation("expected all declaration pages for the same symbol and pinned revision")
        .error()
}

/// The candidates `request` selects from every page of one exact release answer: the
/// declarations whose source addresses the request's source selects, as one candidate,
/// paged by source.
pub(super) fn candidates(
    request: &SymbolCandidatesParams,
    pages: Vec<ExactSymbolResult>,
) -> Result<SymbolCandidatesResult, RiftError> {
    Ok(match contributions(request, pages)? {
        Ok(candidates) => SymbolCandidatesResult::source_page(request, candidates),
        Err(reason) => SymbolCandidatesResult::unavailable(request, reason),
    })
}

pub(super) fn contributions(
    request: &SymbolCandidatesParams,
    pages: Vec<ExactSymbolResult>,
) -> Result<Result<Vec<SymbolCandidate>, SymbolUnavailableReason>, RiftError> {
    let mut found = None;
    let mut sources = Vec::new();
    for page in pages {
        let (symbol, revision, declarations) = match page {
            ExactSymbolResult::Found {
                symbol,
                revision,
                declarations,
                ..
            } => (symbol, revision, declarations),
            ExactSymbolResult::Missing { .. } => {
                return Ok(Ok(Vec::new()));
            }
            ExactSymbolResult::Unavailable { reason, .. } => {
                return Ok(Err(reason));
            }
        };
        let origin = symbol.registry.clone().map(ReleaseOrigin::from);
        for declaration in &declarations {
            let Some(span) = declaration.span() else {
                continue;
            };
            let uri = selected_source_address(&span, &revision, origin.as_ref())?;
            if request.accepts_source(&uri) {
                sources.push(source(request, &symbol, declaration, uri));
            }
        }
        found.get_or_insert(symbol);
    }
    let Some(symbol) = found else {
        return Ok(Ok(Vec::new()));
    };
    let unbound = request.binding.as_ref().is_none_or(SymbolBinding::is_empty);
    if sources.is_empty() || !unbound {
        return Ok(Err(SymbolUnavailableReason::Selection));
    }
    let candidate = SymbolCandidate {
        symbol: CandidateSymbol {
            fqdn: request.fqdn.clone(),
            name: symbol.name.clone(),
            kind: symbol.kind.clone(),
            kinds: symbol.kinds.clone(),
        },
        binding: None,
        sources,
    };
    Ok(Ok(vec![candidate]))
}

/// One released declaration as a candidate source with the metadata `request` includes.
fn source(
    request: &SymbolCandidatesParams,
    symbol: &Symbol,
    declaration: &SymbolContribution,
    uri: SourceAddress,
) -> SymbolSource {
    let indexed = |indices: &[u64], include: SymbolSourceInclude| {
        indices
            .iter()
            .filter(|_| request.include.contains(&include))
            .filter_map(|index| usize::try_from(*index).ok())
            .collect::<Vec<_>>()
    };
    SymbolSource {
        uri,
        language: symbol.language.clone(),
        origin: declaration.origin.clone(),
        signatures: indexed(
            &declaration.signature_indices,
            SymbolSourceInclude::Signatures,
        )
        .into_iter()
        .filter_map(|index| symbol.signatures.get(index).cloned())
        .collect(),
        documentation: indexed(
            &declaration.documentation_indices,
            SymbolSourceInclude::Documentation,
        )
        .into_iter()
        .filter_map(|index| symbol.documentation.get(index).cloned())
        .collect(),
    }
}

fn source_invalid(violation: &str) -> RiftError {
    errors::server::read_invalid()
        .field("source")
        .violation(violation)
        .error()
}

#[cfg(test)]
mod tests;
