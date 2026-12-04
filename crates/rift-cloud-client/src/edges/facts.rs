//! Exact projections supplied by the same bounded raw edge pages.

use std::collections::{BTreeMap, BTreeSet};

use rift_error::RiftError;
use rift_protocol::edge_read::{EdgeSearchPage, EdgeSearchRequest, QuerySource};
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace, parse_source_unit_identity};
use rift_protocol::read::{PAGE_LIMIT_MAX, SourceKind, SourceUnitId};

use super::invalid;

pub(super) fn validate_page(
    request: &EdgeSearchRequest,
    page: &EdgeSearchPage,
    source_bytes_max: usize,
    symbols_max: usize,
    sources_max: usize,
) -> Result<(), RiftError> {
    if page.symbols.len() > symbols_max || page.sources.len() > sources_max {
        return Err(invalid("edge fact projections exceed their page bound"));
    }
    let mut versions = BTreeMap::new();
    for package in &request.packages {
        versions.insert(package.namespace()?, package.version.as_str());
    }
    for runtime in &request.runtimes {
        versions.insert(runtime.namespace()?, runtime.version.as_str());
    }
    for symbol in &page.symbols {
        let id = symbol
            .symbol
            .fqdn
            .clone()
            .ok_or_else(|| invalid("edge symbol FQDN is absent"))?;
        let identity = SymbolFqdn::parse(id.as_str())?;
        let origin = &symbol.symbol.origin;
        let package = origin.package.as_ref();
        let runtime = origin.runtime.as_ref();
        let origin_owner = package
            .map(rift_protocol::read::PackageIdentity::namespace)
            .or_else(|| runtime.map(rift_protocol::read::RuntimeIdentity::namespace))
            .transpose()?;
        let explicit_owner = origin_owner.or_else(|| {
            identity
                .namespace()
                .with_registry(symbol.symbol.registry.as_ref())
                .ok()
        });
        let mut candidates = versions
            .keys()
            .filter(|owner| identity.matches_namespace(owner));
        let owner = explicit_owner
            .or_else(|| {
                let first = candidates.next()?;
                candidates.next().is_none().then(|| first.clone())
            })
            .filter(|owner| identity.matches_namespace(owner))
            .ok_or_else(|| invalid("edge symbol has no unique defining owner"))?;
        let version = versions
            .get(&owner)
            .copied()
            .or_else(|| package.map(|package| package.version.as_str()))
            .or_else(|| runtime.map(|runtime| runtime.version.as_str()));
        let synthetic = symbol.declarations.is_empty()
            && origin.source_kind == SourceKind::Synthetic
            && origin.location.is_none()
            && package.is_none()
            && runtime.is_none();
        if identity.language() != symbol.symbol.language
            || !(synthetic || crate::symbol::valid_origin(origin, &owner, version))
            || u64::try_from(symbol.declarations.len()).map_or(true, |len| len > PAGE_LIMIT_MAX)
            || !symbol.declarations.iter().all(|declaration| {
                declaration.is_valid_for(&symbol.symbol)
                    && crate::symbol::valid_origin(&declaration.origin, &owner, version)
                    && declaration.unit.as_ref().is_some_and(|unit| {
                        parse_source_unit_identity(unit.as_str()).is_ok_and(|(physical, _)| {
                            physical.as_ref() == Some(&owner.address_namespace())
                        })
                    })
            })
        {
            return Err(invalid(
                "edge symbol projections differ from their selected identity or source owner",
            ));
        }
    }
    for source in &page.sources {
        if source.text.as_ref().is_some_and(|text| {
            source.digest.as_str()
                != data_encoding::HEXLOWER
                    .encode(rift_core::FileDigest::of(text.as_bytes()).as_bytes())
        }) {
            return Err(invalid(
                "edge source bytes differ from their selected full digest",
            ));
        }
        let (owner, _) = parse_source_unit_identity(source.unit.as_str())?;
        if !owner.is_some_and(|owner| {
            matches!(
                owner,
                SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
            )
        }) || source
            .text
            .as_ref()
            .is_some_and(|text| !request.include.source || text.len() > source_bytes_max)
        {
            return Err(invalid(
                "edge source projections differ from their released owner or accepted byte bound",
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_complete(
    request: &EdgeSearchRequest,
    page: &EdgeSearchPage,
) -> Result<(), RiftError> {
    let symbols = page
        .symbols
        .iter()
        .filter_map(|symbol| symbol.symbol.fqdn.as_ref())
        .collect::<BTreeSet<_>>();
    let sources = page
        .sources
        .iter()
        .map(|source| (&source.unit, source))
        .collect::<BTreeMap<_, _>>();
    for seed in &request.edges.fqdn {
        require_symbol(seed, &symbols)?;
    }
    for group in &page.groups {
        for record in &group.edges {
            require_symbol(&record.edge.from, &symbols)?;
            require_symbol(&record.edge.to, &symbols)?;
            if let Some(source) = &record.edge.occurrence {
                require_source(&source.unit, &source.range, &sources, request)?;
            }
        }
        for record in &group.occurrences {
            let occurrence = &record.occurrence;
            require_symbol(&occurrence.target, &symbols)?;
            if let Some(enclosing) = &occurrence.enclosing {
                require_symbol(enclosing, &symbols)?;
            }
            require_source(
                &occurrence.source.unit,
                &occurrence.source.range,
                &sources,
                request,
            )?;
        }
    }
    for symbol in &page.symbols {
        for declaration in &symbol.declarations {
            if let Some(unit) = &declaration.unit {
                require_source(unit, &declaration.range, &sources, request)?;
            }
        }
    }
    Ok(())
}

fn require_symbol(id: &SymbolFqdn, symbols: &BTreeSet<&SymbolFqdn>) -> Result<(), RiftError> {
    if matches!(
        SymbolFqdn::parse(id.as_str())?.namespace(),
        SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. }
    ) && !symbols.contains(id)
    {
        return Err(invalid(
            "complete edge pages omitted a required reached symbol",
        ));
    }
    Ok(())
}

fn require_source(
    unit: &SourceUnitId,
    range: &rift_protocol::read::TextRange,
    sources: &BTreeMap<&SourceUnitId, &QuerySource>,
    request: &EdgeSearchRequest,
) -> Result<(), RiftError> {
    if range.start > range.end || range.end > 9_007_199_254_740_991 {
        return Err(invalid("edge range exceeds the accepted byte range"));
    }
    let source = sources
        .get(unit)
        .ok_or_else(|| invalid("complete edge pages omitted a required physical source"))?;
    match source.text.as_deref() {
        Some(text) => {
            let start = usize::try_from(range.start)
                .map_err(|_| invalid("source range exceeds the platform bound"))?;
            let end = usize::try_from(range.end)
                .map_err(|_| invalid("source range exceeds the platform bound"))?;
            if text.get(start..end).is_none() {
                return Err(invalid(
                    "edge range does not select complete captured UTF-8 bytes",
                ));
            }
        }
        None if request.include.source => {
            return Err(invalid(
                "complete edge pages omitted requested source bytes",
            ));
        }
        None => {}
    }
    Ok(())
}
