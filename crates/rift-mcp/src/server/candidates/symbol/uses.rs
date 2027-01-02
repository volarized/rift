//! What the selected project uses at addresses without declarations.

use std::collections::{BTreeMap, BTreeSet};

use rift_error::{RiftError, errors};
use rift_protocol::dependencies::PackageSelector;
use rift_protocol::identity::{SourceAddress, SymbolAddress, SymbolNamespace};
use rift_protocol::mcp_symbol::SymbolsRequest;
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SymbolCandidatesResult, SymbolLibrary, UnreadablePlace};
use rift_server::ReadService;

#[derive(Default)]
pub(super) struct Uses {
    pub(super) unreadable: Option<UnreadablePlace>,
    owners: BTreeSet<(SymbolNamespace, Option<PackageSelector>)>,
}

impl Uses {
    /// Several releases of one package agree on the name alone. A package and a runtime
    /// can share an address, in which case neither name describes all the uses.
    pub(super) fn package(&self) -> Option<SymbolLibrary> {
        let (owner, selector) = self.owners.first()?;
        let SymbolNamespace::Package { name, .. } = owner else {
            return None;
        };
        if &self.owners.last()?.0 != owner {
            return None;
        }
        let version = match selector {
            Some(PackageSelector::Version(value) | PackageSelector::Requirement(value))
                if self.owners.len() == 1 =>
            {
                Some(value.clone())
            }
            _ => None,
        };
        Some(SymbolLibrary {
            name: name.clone(),
            version,
        })
    }
}

/// Look up the ranges of the requested addresses in the usage index. Include only claims
/// checked against this publication. A closed file or folder takes precedence over a package.
pub(super) fn lookup<'a>(
    reads: &ReadService,
    addresses: impl Iterator<Item = &'a SymbolAddress>,
    claims: impl Iterator<
        Item = (
            &'a SymbolAddress,
            Option<&'a SourceAddress>,
            Option<&'a Revision>,
        ),
    >,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BTreeMap<SymbolAddress, Uses>, RiftError> {
    let mut found = BTreeMap::new();
    let mut selectors = BTreeMap::new();
    for address in addresses {
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let mut uses = Uses {
            unreadable: reads.unreadable_place(address)?,
            ..Uses::default()
        };
        if uses.unreadable.is_none() {
            for usage in reads.workspace_index().static_usage_evidence(address) {
                if cancelled() {
                    return errors::server::read_cancelled().fail();
                }
                let owner = usage.target_owner.cloned().unwrap_or_default();
                let selector = if let Some(version) =
                    usage.target_revision.and_then(Revision::release_version)
                {
                    Some(PackageSelector::Version(version.to_owned()))
                } else {
                    let caller = usage.binding.unit().key().as_str();
                    selectors
                        .entry((owner.clone(), caller))
                        .or_insert_with(|| {
                            reads.dependency_context().selector_for_use(&owner, caller)
                        })
                        .clone()
                };
                uses.owners.insert((owner, selector));
            }
        }
        found.insert(address.clone(), uses);
    }
    if found.is_empty() {
        return Ok(found);
    }
    for (address, source, revision) in claims {
        if cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let Some(uses) = found
            .get_mut(address)
            .filter(|uses| uses.unreadable.is_none())
        else {
            continue;
        };
        let owner = source.and_then(|source| super::remote_edges::source_owner(source).ok());
        let version = revision
            .and_then(Revision::release_version)
            .map(|value| PackageSelector::Version(value.to_owned()));
        uses.owners.insert((owner.unwrap_or_default(), version));
    }
    Ok(found)
}

pub(super) fn explain(
    reads: &ReadService,
    params: &SymbolsRequest,
    answers: &mut [SymbolCandidatesResult],
    claims: &rift_index::ProviderClaims,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), RiftError> {
    let missing = answers.iter().filter(|answer| answer.pagination.total == 0);
    let retained = claims.rows.iter().map(|row| {
        (
            &row.to,
            row.target_source.as_ref().map(|span| &span.unit),
            row.target_revision.as_ref(),
        )
    });
    let mut found = lookup(
        reads,
        missing.map(|answer| &answer.fqdn),
        retained,
        cancelled,
    )?;
    for answer in answers {
        let Some(mut uses) = found.remove(&answer.fqdn) else {
            continue;
        };
        if params.context.is_package() {
            // A requested release alone does not establish that the caller uses that release.
            uses.owners.retain(|(owner, selector)| {
                owner == &params.context && matches!(selector, Some(PackageSelector::Version(version))
                    if params.revision.as_ref().and_then(Revision::release_version) == Some(version.as_str()))
            });
        } else if uses.unreadable.is_some() {
            answer.unreadable = uses.unreadable;
            continue;
        }
        if uses.owners.is_empty()
            || (uses
                .owners
                .iter()
                .all(|(owner, _)| matches!(owner, SymbolNamespace::Runtime { .. }))
                && rift_analysis::standard_library_of(&answer.fqdn).is_some())
        {
            continue;
        }
        answer.undeclared = true;
        answer.library = uses.package();
        answer.closest.clear();
    }
    Ok(())
}
