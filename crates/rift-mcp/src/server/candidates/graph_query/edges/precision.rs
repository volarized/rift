//! Evidence that makes a use's exact target coordinates necessary.

use std::collections::{BTreeMap, BTreeSet};

use rift_dependency::{DependencyContext, STANDARD_LIBRARY_MANAGER, StandardLibrary};
use rift_error::RiftError;
use rift_protocol::dependencies::PackageAvailability;
use rift_protocol::identity::{SymbolAddress, SymbolAddressNamespace, SymbolNamespace};
use rift_protocol::read::{Edge, PackageIdentity, RuntimeIdentity, SourceUnitSpan};
use rift_protocol::revision::Revision;
use rift_search::sparql::{EdgeReification, GraphDatasetBuilder, SymbolRelation};
use rift_server::LocalSymbolViewInput;

use super::AcquiredAdjacency;

#[derive(Default)]
pub(super) struct TargetAmbiguity {
    contributions: BTreeMap<(SymbolAddress, Option<Revision>), Option<SourceUnitSpan>>,
    versions: BTreeMap<SymbolAddressNamespace, Option<String>>,
    multiple_contributions: BTreeSet<(SymbolAddress, Option<Revision>)>,
}

impl TargetAmbiguity {
    pub(super) fn from_context(context: &DependencyContext) -> Self {
        let mut ambiguity = Self::default();
        for entry in context.entries() {
            if entry.availability != PackageAvailability::Canonical {
                continue;
            }
            let Some(version) = &entry.version else {
                continue;
            };
            let namespace = if entry.manager == STANDARD_LIBRARY_MANAGER {
                let Some(library) = StandardLibrary::from_name(&entry.name) else {
                    continue;
                };
                SymbolNamespace::Runtime {
                    runtime: library.runtime().to_owned(),
                }
            } else {
                SymbolNamespace::Package {
                    manager: entry.manager.clone(),
                    registry: (),
                    name: entry.name.clone(),
                }
            };
            observe(&mut ambiguity.versions, namespace, version);
        }
        ambiguity
    }

    pub(super) fn from_acquisition(
        context: &DependencyContext,
        acquired: &AcquiredAdjacency,
    ) -> Self {
        let mut ambiguity = Self::from_context(context);
        for edge in &acquired.edge_facts {
            ambiguity.observe(
                &edge.to,
                edge.target_source.as_ref(),
                edge.target_revision.as_ref(),
            );
        }
        for (page, _) in &acquired.pages {
            for item in &page.symbols {
                if item.declarations.len() > 1
                    && let Some(id) = &item.symbol.fqdn
                {
                    let origin = &item.symbol.origin;
                    let release = origin
                        .package
                        .as_ref()
                        .map(PackageIdentity::release)
                        .or_else(|| origin.runtime.as_ref().map(RuntimeIdentity::release));
                    if let Some(Ok(revision)) = release {
                        ambiguity
                            .multiple_contributions
                            .insert((id.clone(), Some(revision)));
                    }
                }
            }
            for record in page.groups.iter().flat_map(|group| &group.edges) {
                let edge = &record.edge;
                ambiguity.observe(
                    &edge.to,
                    edge.target_source.as_ref(),
                    edge.target_revision.as_ref(),
                );
            }
        }
        for target in acquired
            .installed
            .values()
            .chain(&acquired.installed_witnesses)
        {
            if target.multiple_contributions
                && let Some(id) = &target.symbol.fqdn
            {
                ambiguity
                    .multiple_contributions
                    .insert((id.clone(), Some(target.revision.clone())));
            }
        }
        ambiguity
    }

    fn observe(
        &mut self,
        id: &SymbolAddress,
        contribution: Option<&SourceUnitSpan>,
        revision: Option<&Revision>,
    ) {
        if let Some(contribution) = contribution {
            observe(
                &mut self.contributions,
                (id.clone(), revision.cloned()),
                contribution,
            );
        }
        if let Some((owner, version)) =
            revision.and_then(|revision| Some((revision.owner()?, revision.release_version()?)))
        {
            observe(&mut self.versions, owner, &version.to_owned());
        }
    }

    pub(super) fn project(
        &self,
        edge: &Edge,
        relation: SymbolRelation,
        selection: EdgeReification,
        input: &LocalSymbolViewInput,
        dataset: &mut GraphDatasetBuilder,
    ) -> Result<(), RiftError> {
        if edge.occurrence.is_none() {
            return Ok(());
        }
        let namespace = edge.target_revision.as_ref().and_then(Revision::owner);
        let key = (edge.to.clone(), edge.target_revision.clone());
        let contribution = if let Some(contribution) = &edge.target_source
            && (self.multiple_contributions.contains(&key)
                || self.contributions.get(&key).is_some_and(Option::is_none)
                || namespace
                    .as_ref()
                    .is_none_or(rift_protocol::identity::SymbolNamespace::is_local)
                    && input.has_multiple_contributions(&edge.to)?)
        {
            Some(contribution)
        } else {
            None
        };
        let revision = edge.target_revision.as_ref().filter(|_| {
            namespace
                .as_ref()
                .and_then(|owner| self.versions.get(owner))
                .is_some_and(Option::is_none)
        });
        if contribution.is_some() || revision.is_some() {
            dataset.insert_reified_edge(edge, relation, selection, (contribution, revision))?;
        }
        Ok(())
    }
}

fn observe<K: Ord, T: Clone + Eq>(map: &mut BTreeMap<K, Option<T>>, key: K, value: &T) {
    let held = map.entry(key).or_insert_with(|| Some(value.clone()));
    if held.as_ref() != Some(value) {
        *held = None;
    }
}
