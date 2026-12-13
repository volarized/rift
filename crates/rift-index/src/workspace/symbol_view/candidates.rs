//! Candidate metadata derived from original provider contributions, before public address grouping.

use rift_core::{Contribution, ContributionKey, ContributionReference, SymbolRecord};
use rift_protocol::{
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress, SymbolFqdn},
    read::{SourceLocation, TextRange},
    symbol_read::SymbolBinding,
};
use rift_provider::{
    CandidateContribution, NormalizedGraph, SymbolAssembler, SymbolCandidateCatalog,
    SymbolCandidateIdentity,
};
use std::{collections::BTreeMap, sync::Arc};

use super::super::{IndexedFile, ProjectPath, WorkspaceIndex, WorkspaceSymbolView};
use rift_error::RiftError;

impl WorkspaceIndex {
    /// Retains every matching contribution before response bounds and source selection.
    ///
    /// # Errors
    /// Returns the original provider or identity failure when candidate metadata cannot be established.
    pub fn symbol_candidates(
        &self,
        address: &SymbolAddress,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let complete = !self.inventory_partial()
            && self
                .symbol_coverage()
                .semantic_language_complete(&address.language());
        catalog(
            self.normalized_graph(),
            &address.language().name,
            Some(address),
            complete,
            &self.files,
        )
    }

    /// Candidates of every symbol in `language`, the targets a static call can reach.
    pub(crate) fn occurrence_candidates(
        &self,
        language: &str,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        catalog(self.normalized_graph(), language, None, false, &self.files)
    }
}

impl WorkspaceSymbolView {
    /// Reads candidate metadata from this immutable publication, without consulting live files.
    ///
    /// # Errors
    /// Returns the provider or identity failure when candidate metadata cannot be established.
    pub fn symbol_candidates(
        &self,
        address: &SymbolAddress,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        catalog(
            self.normalized_graph(),
            &address.language().name,
            Some(address),
            self.identity_complete
                && self
                    .declarations
                    .semantic_language_complete(&address.language()),
            &self.files,
        )
    }
}

fn catalog(
    graph: &NormalizedGraph,
    language: &str,
    address: Option<&SymbolAddress>,
    mut complete: bool,
    files: &BTreeMap<ProjectPath, Arc<IndexedFile>>,
) -> Result<SymbolCandidateCatalog, RiftError> {
    let mut rows = Vec::new();
    for position in 0..graph.record_count() {
        let Some((_, Some(owner))) = graph.record_state(position) else {
            continue;
        };
        if owner.language().name != language {
            continue;
        }
        let public = rift_analysis::PackageAnalyzer::symbol_address(
            &record_namespace(graph, position, owner)?,
            &owner.language(),
            &owner.path(),
        )?;
        if address.is_some_and(|address| &public != address) {
            continue;
        }
        let members = graph
            .record_contributions(position)
            .filter(|row| row.facts().is_some());
        let groups = candidate_groups(owner, members, files)?;
        if groups.is_empty() {
            complete = false;
        }
        for (binding, members) in groups {
            append_group(graph, owner, &public, binding, &members, files, &mut rows)?;
        }
    }
    Ok(SymbolCandidateCatalog::new(rows, complete))
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum CandidateGroup {
    Merged,
    Source(String),
    Member(ContributionReference),
}
type Group<'graph> = ((SymbolBinding, CandidateGroup), Vec<&'graph Contribution>);
fn candidate_groups<'graph>(
    owner: &SymbolFqdn,
    members: impl Iterator<Item = &'graph Contribution>,
    files: &BTreeMap<ProjectPath, Arc<IndexedFile>>,
) -> Result<Vec<Group<'graph>>, RiftError> {
    let members = members.collect::<Vec<_>>();
    // A TypeScript source anchored under a JavaScript owner carries the resolver's
    // established declaration alias. Keep its overloads with that implementation.
    let typescript = owner.language().name == "typescript"
        || members.iter().any(|member| {
            member
                .facts()
                .is_some_and(|facts| source_language(member, facts, files).name == "typescript")
        });
    let mut declarations = BTreeMap::<SymbolBinding, (usize, usize, bool)>::new();
    for member in &members {
        let counts = declarations
            .entry(member.candidate_binding().cloned().unwrap_or_default())
            .or_default();
        match member.facts().map(|facts| facts.kind().0.as_str()) {
            Some("class") => counts.0 += 1,
            Some("enum") => counts.1 += 1,
            Some("function") => counts.2 = true,
            _ => {}
        }
    }
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for member in &members {
        let binding = member.candidate_binding().cloned().unwrap_or_default();
        let kind = member
            .facts()
            .map(|facts| facts.kind().0.as_str())
            .unwrap_or_default();
        let independent = match (owner.language().name.as_str(), kind) {
            ("java", _) => CandidateGroup::Member(member.key().reference().clone()),
            // These declarations share an established TypeScript identity. Type aliases
            // and ordinary values remain independent of that declaration group.
            (_, _) if typescript && typescript_merge(kind, declarations[&binding]) => {
                CandidateGroup::Merged
            }
            _ => CandidateGroup::Source(source_address(member)?.to_string()),
        };
        groups
            .entry((binding, independent))
            .or_default()
            .push(*member);
    }
    Ok(groups.into_iter().collect())
}

fn typescript_merge(kind: &str, (classes, enums, functions): (usize, usize, bool)) -> bool {
    match (classes, enums, functions) {
        (0, 0, _) => matches!(kind, "interface" | "function" | "method" | "namespace"),
        (1, 0, false) => matches!(kind, "class" | "interface" | "namespace"),
        (0, 1.., false) => matches!(kind, "enum" | "namespace"),
        _ => false,
    }
}

fn append_group(
    graph: &NormalizedGraph,
    owner: &SymbolFqdn,
    address: &SymbolAddress,
    (binding, _): (SymbolBinding, CandidateGroup),
    members: &[&Contribution],
    files: &BTreeMap<ProjectPath, Arc<IndexedFile>>,
    rows: &mut Vec<CandidateContribution>,
) -> Result<(), RiftError> {
    let mut keys = members
        .iter()
        .map(|member| member.key().clone())
        .collect::<Vec<ContributionKey>>();
    keys.sort();
    let Some(representative) = keys.first() else {
        return Ok(());
    };
    let identity =
        SymbolCandidateIdentity::new(owner.clone(), binding, representative.reference().clone());
    let record = SymbolRecord::new(
        graph.index_revision(),
        Some(owner.clone()),
        rift_core::SymbolResolution::Established,
        keys,
    )?;
    let assembled = SymbolAssembler::assemble_declaration_facts(graph, &record, &[])
        .ok_or_else(|| rift_error::errors::index::workspace_provider().error())?;
    let facts = assembled
        .facts()
        .ok_or_else(|| rift_error::errors::index::workspace_provider().error())?;
    for member in members {
        let Some(source_facts) = member.facts() else {
            continue;
        };
        let uri = source_address(member)?;
        rows.push(
            CandidateContribution::new(
                identity.clone(),
                address.clone(),
                uri,
                source_facts,
                member.origin(),
            )
            .with_member(member.key().reference().clone())
            .with_language(source_language(member, source_facts, files).clone())
            .with_symbol(facts),
        );
    }
    Ok(())
}

fn source_language<'source>(
    member: &Contribution,
    facts: &'source rift_core::PortableSymbolFacts,
    files: &'source BTreeMap<ProjectPath, Arc<IndexedFile>>,
) -> &'source rift_protocol::read::Language {
    member
        .source()
        .and_then(|source| files.get(source.unit().key().as_str()))
        .map_or_else(|| facts.language(), |file| file.syntax().language())
}

fn source_address(member: &Contribution) -> Result<SourceAddress, RiftError> {
    if let Some(address) = member.source_address() {
        return Ok(address.clone());
    }
    let target = match member.source() {
        Some(source) => SourceTarget::Path(source.unit().key().as_str().to_owned()),
        None => {
            return rift_error::errors::server::read_unavailable()
                .operation("symbols")
                .detail("the provider has not established a fileless source origin")
                .fail();
        }
    };
    let mut builder = match member.origin().location() {
        Some(SourceLocation::Dependency { package }) => {
            let namespace = match package.manager.as_str() {
                "cargo" => SourceNamespace::Cargo,
                "npm" => SourceNamespace::Npm,
                "pypi" => SourceNamespace::Pypi,
                "maven" => SourceNamespace::Maven,
                _ => return rift_error::errors::analysis::package_input_identity_invalid().fail(),
            };
            SourceAddress::builder(namespace, target)
                .selector("registry", &package.registry)
                .selector("package", &package.name)
                .selector("revision", &package.version)
        }
        Some(SourceLocation::Stdlib {
            runtime: Some(runtime),
        }) => SourceAddress::builder(SourceNamespace::Stdlib, target)
            .selector("runtime", &runtime.runtime)
            .selector("revision", &runtime.version),
        Some(SourceLocation::Project { .. }) | None => {
            SourceAddress::builder(SourceNamespace::Local, target)
        }
        Some(SourceLocation::Stdlib { runtime: None } | SourceLocation::External {}) => {
            return rift_error::errors::server::read_unavailable()
                .operation("symbols")
                .detail("the provider has not established the source origin")
                .fail();
        }
    };
    if let Some(source) = member.source() {
        builder = builder.range(TextRange {
            start: source.range().start(),
            end: source.range().end(),
        });
    }
    builder.build()
}

fn record_namespace(
    graph: &NormalizedGraph,
    position: usize,
    owner: &SymbolFqdn,
) -> Result<rift_protocol::identity::SymbolNamespace, RiftError> {
    let namespace = owner.namespace();
    if !namespace.is_package() {
        return namespace.with_registry(None);
    }
    let registries = graph
        .record_contributions(position)
        .filter_map(|member| match member.origin().location() {
            Some(SourceLocation::Dependency { package }) => Some(package.registry.as_str()),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>();
    if registries.len() != 1 {
        return rift_error::errors::analysis::package_input_identity_invalid().fail();
    }
    let registry = registries
        .into_iter()
        .next()
        .map(rift_protocol::identity::Registry::parse)
        .transpose()?;
    namespace.with_registry(registry.as_ref())
}

#[cfg(test)]
mod tests;
