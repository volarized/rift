//! Candidate metadata derived from original provider contributions, before public address grouping.

use rift_core::{Contribution, ContributionKey, ContributionReference, SymbolRecord};
use rift_protocol::language::ShippedLanguage;
use rift_protocol::{
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    read::{SourceLocation, TextRange},
    symbol_read::{SymbolBinding, SymbolCandidatesParams},
};
use rift_provider::{
    CandidateContribution, NormalizedGraph, SymbolAssembler, SymbolCandidateCatalog,
    SymbolCandidateIdentity,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::super::{IndexedFile, LayeredMap, WorkspaceIndex};
use rift_error::RiftError;

mod directory;
pub(in crate::workspace) use directory::CandidateReads;

#[cfg(test)]
thread_local! {
    /// How often this thread matched the left-out files of an index against its languages.
    pub(in crate::workspace) static COVERAGE_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

impl WorkspaceIndex {
    /// The language family whose declarations can bind one static use.
    pub(crate) fn occurrence_language(
        language: &rift_protocol::read::Language,
    ) -> rift_protocol::read::Language {
        use rift_syntax::ShippedLanguage;
        if ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript) {
            ShippedLanguage::JavaScript.language()
        } else {
            language.clone()
        }
    }

    /// Retains the contributions `request`'s address names and its binding and source
    /// select, before response bounds.
    ///
    /// # Errors
    /// Returns the original provider or identity failure when the metadata of a selected
    /// candidate cannot be established.
    pub fn symbol_candidates(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let address = &request.fqdn;
        // The declaration inventory the publication prepared for its reads carries the
        // coverage; a candidate read never walks the workspace again.
        let complete = !self.inventory_partial()
            && self
                .declarations()?
                .semantic_language_complete(&address.language());
        let (rows, grouped) = self.contributions_of(request)?;
        Ok(SymbolCandidateCatalog::new(rows, complete && grouped))
    }

    /// The contributions [`Self::symbol_candidates`] retains, and whether every record the
    /// address names holds one with facts. Coverage of the whole index is not read here: it
    /// is the same for every address, and matching each left-out file against the language
    /// patterns costs more than the contributions of one symbol.
    fn contributions_of(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<(Vec<CandidateContribution>, bool), RiftError> {
        let (mut rows, grouped) = self.declared_contributions(request)?;
        for row in self.file_module_contributions(&request.fqdn)? {
            if selects_coordinates(request, &row.source().uri)
                && request
                    .binding
                    .as_ref()
                    .is_none_or(|selected| selected == row.identity().binding())
                && !rows.iter().any(|held| {
                    held.identity() == row.identity() && held.source().uri == row.source().uri
                })
            {
                rows.push(row);
            }
        }
        Ok((rows, grouped))
    }

    /// The part of [`Self::contributions_of`] that records declare.
    fn declared_contributions(
        &self,
        request: &SymbolCandidatesParams,
    ) -> Result<(Vec<CandidateContribution>, bool), RiftError> {
        let mut groups = Vec::new();
        let grouped = self.layer_groups(request, &|_| false, &mut groups)?;
        Ok((candidate_rows(request, &groups)?, grouped))
    }

    /// Appends the candidate groups of the records `request`'s address names in this
    /// index's graph, then in its base's, and answers whether every record holds a
    /// contribution with facts. A contribution declared in a `hidden` path belongs to a
    /// layer above and is left out before grouping, so a group weighs visible members
    /// alone.
    fn layer_groups<'index>(
        &'index self,
        request: &SymbolCandidatesParams,
        hidden: &dyn Fn(&str) -> bool,
        groups: &mut Vec<LayerGroup<'index>>,
    ) -> Result<bool, RiftError> {
        let graph = self.normalized_graph();
        let positions = self.candidate_reads.positions(graph, &request.fqdn);
        let mut grouped = record_groups(graph, request, &positions, &self.files, hidden, groups)?;
        if let Some((base, shadowed)) = self.under() {
            grouped &= base.index().layer_groups(
                request,
                &|path| hidden(path) || shadowed.contains(path),
                groups,
            )?;
        }
        Ok(grouped)
    }

    /// Reads the finite file spellings of an ECMAScript module without walking other files.
    fn file_module_contributions(
        &self,
        address: &rift_protocol::identity::SymbolAddress,
    ) -> Result<Vec<CandidateContribution>, RiftError> {
        use rift_syntax::{EcmaScriptExtension as Ext, ShippedLanguage};
        let language = address.language();
        if !address.path().declarations().is_empty()
            || ![ShippedLanguage::JavaScript, ShippedLanguage::TypeScript]
                .iter()
                .any(|shipped| shipped.language() == language)
        {
            return Ok(Vec::new());
        }
        let module = address.path().specifier();
        let origin = rift_core::ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            rift_protocol::read::SourceKind::Authored,
        )?;
        let mut rows = Vec::new();
        for extension in [
            Ext::Dmts,
            Ext::Dcts,
            Ext::Dts,
            Ext::Mts,
            Ext::Cts,
            Ext::Tsx,
            Ext::Ts,
            Ext::Jsx,
            Ext::Mjs,
            Ext::Cjs,
            Ext::Js,
        ] {
            let path = format!("{module}{}", extension.as_str());
            let Some(file) = self.files.get(path.as_str()) else {
                continue;
            };
            if file.syntax().language().name != language.name {
                continue;
            }
            let owner = address.clone();
            let source = SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path))
                .range(TextRange {
                    start: 0,
                    end: file.source().len() as u64,
                })
                .build()?;
            let facts = rift_core::PortableSymbolFacts::new(
                file.syntax().language().clone(),
                &module,
                &module,
                rift_protocol::read::ExactKind("module".into()),
            )
            .kinds(vec![rift_protocol::read::SymbolKind::Module]);
            rows.push(CandidateContribution::new(
                module_identity(&owner)?,
                address.clone(),
                source,
                &facts,
                &origin,
            ));
        }
        Ok(rows)
    }

    /// Candidates of every symbol in `language`, the targets a static use can reach.
    ///
    /// A module that another file declares by `declare module` is that one candidate here: with
    /// its own file as a second one, its uses would name two. [`Self::module_candidates`] holds
    /// the modules no record declares.
    pub(crate) fn occurrence_candidates(
        &self,
        language: ShippedLanguage,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let mut addresses = BTreeSet::new();
        let mut layer = Some(self);
        while let Some(index) = layer {
            let graph = index.normalized_graph();
            for position in 0..graph.record_count() {
                if let Some((_, Some(owner))) = graph.record_state(position)
                    && binds_language(owner, language)
                {
                    addresses.insert(owner.clone());
                }
            }
            layer = index.base().map(|base| base.index().as_ref());
        }
        self.address_candidates(addresses)
    }

    /// The addresses of the `language` symbols the file `unit` declares, in every layer.
    pub(crate) fn unit_addresses(
        &self,
        language: ShippedLanguage,
        unit: &rift_core::SourceUnitId,
    ) -> BTreeSet<SymbolAddress> {
        let mut addresses = BTreeSet::new();
        let mut layer = Some(self);
        while let Some(index) = layer {
            let graph = index.normalized_graph();
            addresses.extend(
                graph
                    .file_record_positions(unit)
                    .iter()
                    .filter_map(|&position| graph.record_state(position)?.1)
                    .filter(|address| binds_language(address, language))
                    .cloned(),
            );
            layer = index.base().map(|base| base.index().as_ref());
        }
        addresses
    }

    /// The addresses of the records that hold the contribution `reference`, one per layer.
    pub(crate) fn contribution_addresses(
        &self,
        reference: &ContributionReference,
    ) -> BTreeSet<SymbolAddress> {
        let mut addresses = BTreeSet::new();
        let mut layer = Some(self);
        while let Some(index) = layer {
            addresses.extend(index.normalized_graph().identity_for(reference).cloned());
            layer = index.base().map(|base| base.index().as_ref());
        }
        addresses
    }

    /// Candidates of those `addresses` of `language` that a record declares: the part of
    /// [`Self::occurrence_candidates`] these addresses name.
    pub(crate) fn declared_candidates(
        &self,
        language: ShippedLanguage,
        addresses: BTreeSet<SymbolAddress>,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        self.address_candidates(
            addresses
                .into_iter()
                .filter(|address| binds_language(address, language) && self.holds_record(address)),
        )
    }

    fn holds_record(&self, address: &SymbolAddress) -> bool {
        !self
            .candidate_reads
            .positions(self.normalized_graph(), address)
            .is_empty()
            || self
                .base()
                .is_some_and(|base| base.index().holds_record(address))
    }

    fn address_candidates(
        &self,
        addresses: impl IntoIterator<Item = SymbolAddress>,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let mut rows = Vec::new();
        for address in addresses {
            let request = SymbolCandidatesParams {
                fqdn: address,
                revision: None,
                source: None,
                binding: None,
                include: BTreeSet::new(),
                max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
                page: 1,
            };
            rows.extend(self.declared_contributions(&request)?.0);
        }
        Ok(SymbolCandidateCatalog::new(rows, false))
    }

    /// Candidates of the file modules of `language` that own a static use and that no
    /// record declares: the module itself, with each file holding its uses as source.
    pub(crate) fn module_candidates(
        &self,
        language: &str,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let language = Self::occurrence_language(&rift_protocol::read::Language {
            name: language.to_owned(),
            dialect: None,
        });
        let mut undeclared = BTreeMap::new();
        let mut modules = BTreeSet::new();
        for row in self.static_uses() {
            let Some(owner) = row.owner else { continue };
            let module = *undeclared
                .entry(owner)
                .or_insert_with(|| self.is_undeclared_module(owner, &language));
            if module {
                modules.insert((owner, row.source.unit().key().as_str().to_owned()));
            }
        }
        self.module_rows(modules)
    }

    /// The part of [`Self::module_candidates`] that `addresses` name.
    pub(crate) fn named_modules(
        &self,
        language: &str,
        addresses: &BTreeSet<SymbolAddress>,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let language = Self::occurrence_language(&rift_protocol::read::Language {
            name: language.to_owned(),
            dialect: None,
        });
        let mut modules = BTreeSet::new();
        for owner in addresses {
            if self.is_undeclared_module(owner, &language) {
                let units = self.units_of_uses(&|directory, units| {
                    units.extend(directory.owned_by(owner).cloned());
                });
                // The directory also names a file whose every such row repeats an earlier use,
                // which `static_uses` drops.
                modules.extend(
                    units
                        .into_iter()
                        .filter(|unit| {
                            self.unit_static_uses(unit)
                                .any(|row| row.owner == Some(owner))
                        })
                        .map(|unit| (owner, unit.key().as_str().to_owned())),
                );
            }
        }
        self.module_rows(modules)
    }

    /// Whether `owner` is a file module of `language` that no record of this index declares,
    /// whichever layer holds the record.
    fn is_undeclared_module(
        &self,
        owner: &SymbolAddress,
        language: &rift_protocol::read::Language,
    ) -> bool {
        owner.path().declarations().is_empty()
            && Self::occurrence_language(&owner.language()) == *language
            && !self.declares(owner)
    }

    fn module_rows(
        &self,
        modules: BTreeSet<(&SymbolAddress, String)>,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let origin = rift_core::ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            rift_protocol::read::SourceKind::Authored,
        )?;
        let mut rows = Vec::with_capacity(modules.len());
        for (owner, path) in modules {
            let Some(file) = self.files.get(path.as_str()) else {
                continue;
            };
            let uri = SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path))
                .range(TextRange {
                    start: 0,
                    end: file.source().len() as u64,
                })
                .build()?;
            let name = owner.path().specifier();
            let facts = rift_core::PortableSymbolFacts::new(
                file.syntax().language().clone(),
                &name,
                &name,
                rift_protocol::read::ExactKind("module".to_owned()),
            )
            .kinds(vec![rift_protocol::read::SymbolKind::Module]);
            rows.push(CandidateContribution::new(
                module_identity(owner)?,
                owner.clone(),
                uri,
                &facts,
                &origin,
            ));
        }
        Ok(SymbolCandidateCatalog::new(rows, false))
    }
}

/// Whether a static use of `language` can bind the declarations of `address`.
fn binds_language(address: &SymbolAddress, language: ShippedLanguage) -> bool {
    ShippedLanguage::of(&address.language())
        .is_some_and(|owner| owner == language || owner.is_ecmascript() && language.is_ecmascript())
}

/// The candidate of a file module no record declares: the module is its own member.
pub(crate) fn module_identity(
    module: &SymbolAddress,
) -> Result<SymbolCandidateIdentity, RiftError> {
    let member = ContributionReference::new(
        rift_core::ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)?,
        rift_core::ProviderSymbolId::for_symbol(module.as_str())?,
    );
    Ok(SymbolCandidateIdentity::new(
        module.clone(),
        SymbolBinding::default(),
        member,
    ))
}

/// The members of one candidate group in one layer's graph, before its rows are written.
struct LayerGroup<'graph> {
    graph: &'graph NormalizedGraph,
    files: &'graph LayeredMap<Arc<IndexedFile>>,
    owner: &'graph SymbolAddress,
    key: (SymbolBinding, CandidateGroup),
    members: Vec<&'graph Contribution>,
    /// Whether a layer above took members of the group's record.
    partial: bool,
}

impl LayerGroup<'_> {
    /// The member whose facts lead the candidate: a declaration before an implementation
    /// block, then the least provider key.
    fn lead(&self) -> Option<(bool, &ContributionKey)> {
        self.members
            .iter()
            .map(|member| {
                let implementation = member
                    .facts()
                    .is_some_and(|facts| facts.kind().0 == "impl_item");
                (implementation, member.key())
            })
            .min()
    }

    /// Whether a provider anchored a member at the address. Normalization makes one record of
    /// the declarations anchored at one address with one binding.
    fn anchored(&self) -> bool {
        self.members
            .iter()
            .any(|member| member.identity_anchor() == Some(self.owner))
    }
}

/// Appends the candidate groups of the records at `positions` of one graph, and answers
/// whether every record holds at least one contribution with facts. A record whose
/// members all lie in `hidden` paths has no group.
fn record_groups<'graph>(
    graph: &'graph NormalizedGraph,
    request: &SymbolCandidatesParams,
    positions: &[usize],
    files: &'graph LayeredMap<Arc<IndexedFile>>,
    hidden: &dyn Fn(&str) -> bool,
    groups: &mut Vec<LayerGroup<'graph>>,
) -> Result<bool, RiftError> {
    let mut complete = true;
    for &position in positions {
        let Some((_, Some(owner))) = graph.record_state(position) else {
            continue;
        };
        // A package owner names exactly one registry among its contributions.
        single_registry(graph, position)?;
        let held = graph
            .record_contributions(position)
            .filter(|row| row.facts().is_some())
            .collect::<Vec<_>>();
        if held.is_empty() {
            complete = false;
            continue;
        }
        let members = held
            .iter()
            .copied()
            .filter(|member| {
                !member
                    .source()
                    .is_some_and(|source| hidden(source.unit().key().as_str()))
            })
            .collect::<Vec<_>>();
        let partial = members.len() < held.len();
        for (key, members) in candidate_groups(owner, &members, files, request) {
            groups.push(LayerGroup {
                graph,
                files,
                owner,
                key,
                members,
                partial,
            });
        }
    }
    Ok(complete)
}

/// Writes the rows of `groups`. Groups of one candidate in several layers are one
/// candidate: a record a layer above took members from joins the groups of the layer that
/// holds those members now, and so do records anchored at one address and a declaration group
/// that both layers key alike.
fn candidate_rows(
    request: &SymbolCandidatesParams,
    groups: &[LayerGroup<'_>],
) -> Result<Vec<CandidateContribution>, RiftError> {
    let mut units = Vec::<Vec<&LayerGroup<'_>>>::new();
    for group in groups {
        let joined = units.iter_mut().find(|unit| {
            unit.iter().any(|held| {
                held.key == group.key
                    && !std::ptr::eq(held.graph, group.graph)
                    && (held.partial
                        || group.partial
                        || (held.anchored() && group.anchored())
                        || !matches!(group.key.1, CandidateGroup::Record))
            })
        });
        match joined {
            Some(unit) => unit.push(group),
            None => units.push(vec![group]),
        }
    }
    let mut rows = Vec::new();
    for unit in units {
        append_unit(request, &unit, &mut rows)?;
    }
    Ok(rows)
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum CandidateGroup {
    /// The members of one normalized record, the membership its providers established.
    Record,
    /// A TypeScript declaration merge within its source dialect.
    Merged(Option<String>),
    /// One independent declaration: every member describing it, from any provider.
    Declaration(DeclarationKey),
}

/// The declaration one contribution describes: its declaration binding, or its own
/// provider reference when it binds no source.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum DeclarationKey {
    Bound(String, u64, u64),
    Unbound(ContributionReference),
}

impl DeclarationKey {
    fn of(binding: &rift_core::DeclarationBinding) -> Self {
        Self::Bound(
            binding.unit().to_string(),
            binding.range().start(),
            binding.range().end(),
        )
    }

    /// The declaration `member` describes. Equivalence evidence naming another member's
    /// declaration, or stating it describes another member, takes that declaration, so
    /// evidence of one declaration from several providers stays one declaration.
    fn described(member: &Contribution, members: &[&Contribution]) -> Self {
        let stated = member
            .equivalence()
            .iter()
            .find_map(|evidence| match evidence {
                rift_core::EquivalenceEvidence::Declaration(binding) => Some(Self::of(binding)),
                rift_core::EquivalenceEvidence::Explicit(target) => members
                    .iter()
                    .find(|other| other.key().reference() == target)
                    .and_then(|other| other.source())
                    .map(Self::of),
                rift_core::EquivalenceEvidence::Candidate(_) => None,
            });
        stated
            .or_else(|| member.source().map(Self::of))
            .unwrap_or_else(|| Self::Unbound(member.key().reference().clone()))
    }
}

type Group<'graph> = ((SymbolBinding, CandidateGroup), Vec<&'graph Contribution>);
/// Groups the members `request`'s binding selects. A record's members are one candidate,
/// the membership its providers established, except where the language makes declarations
/// at one address independent: Java overloads and TypeScript declarations outside a
/// declaration merge. Grouping weighs every member, so a selected candidate keeps the
/// identity an unselected read gives it.
fn candidate_groups<'graph>(
    owner: &SymbolAddress,
    members: &[&'graph Contribution],
    files: &LayeredMap<Arc<IndexedFile>>,
    request: &SymbolCandidatesParams,
) -> Vec<Group<'graph>> {
    // A TypeScript source anchored under a JavaScript owner carries the resolver's
    // established declaration alias. Keep its overloads with that implementation.
    let typescript = ShippedLanguage::of(&owner.language())
        .is_some_and(ShippedLanguage::is_typescript)
        || members.iter().any(|member| {
            member.facts().is_some_and(|facts| {
                ShippedLanguage::of(source_language(member, facts, files))
                    .is_some_and(ShippedLanguage::is_typescript)
            })
        });
    let java = ShippedLanguage::of(&owner.language()) == Some(ShippedLanguage::Java);
    let merge_dialect = |member: &Contribution| {
        member
            .facts()
            .filter(|_| {
                ShippedLanguage::of(&owner.language()).is_some_and(ShippedLanguage::is_typescript)
            })
            .and_then(|facts| source_language(member, facts, files).dialect.clone())
    };
    let mut declarations = BTreeMap::<_, (usize, usize, bool)>::new();
    for member in members {
        let counts = declarations
            .entry((
                member.candidate_binding().cloned().unwrap_or_default(),
                merge_dialect(member),
            ))
            .or_default();
        match member.facts().map(|facts| facts.kind().0.as_str()) {
            Some("class") => counts.0 += 1,
            Some("enum") => counts.1 += 1,
            Some("function") => counts.2 = true,
            _ => {}
        }
    }
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for member in members {
        let binding = member.candidate_binding().cloned().unwrap_or_default();
        if request
            .binding
            .as_ref()
            .is_some_and(|selected| selected != &binding)
        {
            continue;
        }
        let kind = member
            .facts()
            .map(|facts| facts.kind().0.as_str())
            .unwrap_or_default();
        let dialect = merge_dialect(member);
        let independent = if typescript
            && typescript_merge(kind, declarations[&(binding.clone(), dialect.clone())])
        {
            // These declarations share an established TypeScript identity. Type aliases
            // and ordinary values remain independent of that declaration group.
            CandidateGroup::Merged(dialect)
        } else if java || typescript {
            CandidateGroup::Declaration(DeclarationKey::described(member, members))
        } else {
            CandidateGroup::Record
        };
        groups
            .entry((binding, independent))
            .or_default()
            .push(*member);
    }
    groups.into_iter().collect()
}

fn typescript_merge(kind: &str, (classes, enums, functions): (usize, usize, bool)) -> bool {
    match (classes, enums, functions) {
        (0, 0, _) => matches!(kind, "interface" | "function" | "method" | "namespace"),
        (1, 0, false) => matches!(kind, "class" | "interface" | "namespace"),
        (0, 1.., false) => matches!(kind, "enum" | "namespace"),
        _ => false,
    }
}

fn append_unit(
    request: &SymbolCandidatesParams,
    unit: &[&LayerGroup<'_>],
    rows: &mut Vec<CandidateContribution>,
) -> Result<(), RiftError> {
    let mut sources = Vec::new();
    for group in unit {
        for member in &group.members {
            let Some(source_facts) = member.facts() else {
                continue;
            };
            let uri = match source_address(member) {
                Ok(uri) if selects_coordinates(request, &uri) => uri,
                Ok(_) => continue,
                // A source-selected read cannot select a source without an address.
                Err(_) if request.source.is_some() => continue,
                Err(error) => return Err(error),
            };
            sources.push((*group, *member, source_facts, uri));
        }
    }
    if sources.is_empty() {
        return Ok(());
    }
    // The members of a candidate are listed in the order one graph holds them.
    sources.sort_by(|(_, one, ..), (_, other, ..)| one.key().cmp(other.key()));
    // The identity and facts weigh every member of the candidate, selected or not. The
    // facts are assembled in the graph of the layer that holds the leading member.
    let Some(lead) = unit
        .iter()
        .filter(|group| group.lead().is_some())
        .min_by_key(|group| group.lead())
    else {
        return Ok(());
    };
    let Some(representative) = unit
        .iter()
        .flat_map(|group| group.members.iter().map(|member| member.key()))
        .min()
    else {
        return Ok(());
    };
    let identity = SymbolCandidateIdentity::new(
        lead.owner.clone(),
        lead.key.0.clone(),
        representative.reference().clone(),
    );
    // Each layer assembles its members in its own graph. The leading layer names the
    // candidate, and every layer adds the categories its members establish.
    let mut facts = group_facts(lead)?;
    let mut kinds = facts.symbol_kinds().to_vec();
    for group in unit.iter().filter(|group| !std::ptr::eq(**group, *lead)) {
        for kind in group_facts(group)?.symbol_kinds() {
            if !kinds.contains(kind) {
                kinds.push(*kind);
            }
        }
    }
    facts = facts.kinds(kinds);
    let facts = &facts;
    for (group, member, source_facts, uri) in sources {
        rows.push(
            CandidateContribution::new(
                identity.clone(),
                request.fqdn.clone(),
                uri,
                source_facts,
                member.origin(),
            )
            .with_member(member.key().reference().clone())
            .with_language(source_language(member, source_facts, group.files).clone())
            .with_symbol(facts),
        );
    }
    Ok(())
}

/// The presentation facts of one group's members, assembled in the group's graph.
fn group_facts(group: &LayerGroup<'_>) -> Result<rift_core::PortableSymbolFacts, RiftError> {
    let mut keys = group
        .members
        .iter()
        .map(|member| member.key().clone())
        .collect::<Vec<ContributionKey>>();
    keys.sort();
    let record = SymbolRecord::new(
        group.graph.index_revision(),
        Some(group.owner.clone()),
        rift_core::SymbolResolution::Established,
        keys,
    )?;
    SymbolAssembler::assemble_declaration_facts(group.graph, &record, &[])
        .and_then(|assembled| assembled.facts().cloned())
        .ok_or_else(|| rift_error::errors::index::workspace_provider().error())
}

/// Whether `uri` names the namespace, target and range `request`'s source selects. The
/// catalog checks the context selectors a local source gains once it is read in context.
fn selects_coordinates(request: &SymbolCandidatesParams, uri: &SourceAddress) -> bool {
    request.source.as_ref().is_none_or(|selected| {
        selected.namespace() == uri.namespace()
            && selected.target() == uri.target()
            && selected
                .range()
                .is_none_or(|range| uri.range() == Some(range))
    })
}

fn source_language<'source>(
    member: &Contribution,
    facts: &'source rift_core::PortableSymbolFacts,
    files: &'source LayeredMap<Arc<IndexedFile>>,
) -> &'source rift_protocol::read::Language {
    member
        .source()
        .and_then(|source| files.get(source.unit().key().as_str()))
        .map_or_else(|| facts.language(), |file| file.syntax().language())
}

/// The source address of `member`, derived from its declaration binding and origin.
fn source_address(member: &Contribution) -> Result<SourceAddress, RiftError> {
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

fn single_registry(graph: &NormalizedGraph, position: usize) -> Result<(), RiftError> {
    let registries = graph
        .record_contributions(position)
        .filter_map(|member| match member.origin().location() {
            Some(SourceLocation::Dependency { package }) => Some(package.registry.as_str()),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>();
    if registries.len() > 1 {
        return rift_error::errors::analysis::package_input_identity_invalid().fail();
    }
    Ok(())
}

#[cfg(test)]
mod tests;
