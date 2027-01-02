//! Candidate metadata derived from original provider contributions, before public address grouping.

use rift_core::{Contribution, ContributionReference};
use rift_protocol::language::ShippedLanguage;
use rift_protocol::{
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    read::{SourceLocation, TextRange},
    symbol_read::{SymbolBinding, SymbolCandidatesParams},
};
use rift_provider::{
    CandidateContribution, RankedMember, SymbolAssembler, SymbolCandidateCatalog,
    SymbolCandidateIdentity,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::super::{IndexedFile, LayeredMap, WorkspaceIndex};
use rift_error::RiftError;

/// Candidate filenames for a canonical module specifier.
fn module_paths(name: &str) -> impl Iterator<Item = String> + '_ {
    use rift_syntax::EcmaScriptExtension as Ext;
    const EXTENSIONS: [Ext; 11] = [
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
    ];
    let extensions = EXTENSIONS.iter().map(|extension| extension.as_str());
    std::iter::once("")
        .chain(extensions)
        .map(move |suffix| format!("{name}{suffix}"))
}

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

    /// Checks the address before a file filter can hide a namespace conflict.
    ///
    /// # Errors
    /// Refuses a bare Rust address shared by several qualified declarations.
    pub fn check_symbol_namespace(&self, address: &SymbolAddress) -> Result<(), RiftError> {
        if self.declarations()?.rust_namespace_ambiguous(address) {
            return rift_error::errors::server::read_unavailable()
                .operation("symbols")
                .detail("ambiguous Rust address requires a namespace or trait qualifier")
                .fail();
        }
        Ok(())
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
        #[cfg(any(test, feature = "fixtures"))]
        super::ROWS.set(super::ROWS.get() + 1);
        let address = &request.fqdn;
        self.check_symbol_namespace(address)?;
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
    /// is the same for every address.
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
        let address = &request.fqdn;
        let mut rows = Vec::new();
        let mut grouped = true;
        for record in self.tree_records(address) {
            let members = self.tree_members(&record);
            grouped &= append_candidates((request, address), &members, &self.files, &mut rows)?;
        }
        Ok((rows, grouped))
    }

    /// Reads the finite file spellings of an ECMAScript module without walking other files.
    fn file_module_contributions(
        &self,
        address: &rift_protocol::identity::SymbolAddress,
    ) -> Result<Vec<CandidateContribution>, RiftError> {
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
        for path in module_paths(&module) {
            let Some(file) = self.files.get(path.as_str()) else {
                continue;
            };
            if self.file_module(&path, file).as_ref() != Some(address) {
                continue;
            }
            let owner = address.clone();
            let source = SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path))
                .range(TextRange {
                    start: 0,
                    end: file.original_len(),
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

    /// The modules of JavaScript and TypeScript files that no record declares.
    ///
    /// Walk files on demand, checking cancellation even for files that yield no module.
    /// Two extensions can denote the same module, so return each address only once.
    pub fn undeclared_file_modules(
        &self,
        mut check: impl FnMut() -> Result<(), RiftError>,
    ) -> impl Iterator<Item = Result<SymbolAddress, RiftError>> {
        let mut seen = BTreeSet::new();
        self.files.iter().filter_map(move |(path, file)| {
            if let Err(error) = check() {
                return Some(Err(error));
            }
            let module = self.file_module(path.as_str(), file)?;
            (!self.declares(&module) && seen.insert(module.clone())).then_some(Ok(module))
        })
    }

    /// All file modules with this canonical name, including distinct languages.
    #[must_use]
    pub fn undeclared_file_modules_named(&self, name: &str) -> BTreeSet<SymbolAddress> {
        module_paths(name)
            .filter_map(|path| self.file_module(&path, self.files.get(path.as_str())?))
            .filter(|module| module.path().specifier() == name && !self.declares(module))
            .collect()
    }

    /// The implicit module of one served file, even if another file also declares it.
    #[must_use]
    pub fn file_module_at(&self, path: &rift_core::ProjectPath) -> Option<SymbolAddress> {
        self.file_module(path.as_str(), self.file(path)?)
    }

    /// An implicit module names a file, with no declaration subtree of its own.
    #[must_use]
    pub fn is_file_module(row: &CandidateContribution) -> bool {
        let owner = row.identity().owner();
        !owner.as_str().contains('#')
            && module_identity(owner).is_ok_and(|identity| &identity == row.identity())
    }

    /// The implicit module of a JavaScript or TypeScript file. Component files already
    /// declare their modules in the index.
    fn file_module(&self, path: &str, file: &IndexedFile) -> Option<SymbolAddress> {
        let language = file.syntax().language();
        if !ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript) {
            return None;
        }
        let path = rift_protocol::identity::SymbolPath::file(path, Vec::new());
        rift_analysis::PackageAnalyzer::symbol_address(&self.owner, language, &path).ok()
    }

    /// Candidates of every symbol in `language`, the targets a static use can reach.
    pub(crate) fn occurrence_candidates(
        &self,
        language: ShippedLanguage,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let mut addresses = BTreeSet::new();
        for layer in self.graph_layers() {
            for position in layer.records() {
                if let Some((_, Some(owner))) = layer.graph().record_state(position)
                    && binds_language(owner, language)
                {
                    addresses.insert(owner.clone());
                }
            }
        }
        self.address_candidates(addresses)
    }

    /// Reads the declarations of the requested files in address order. A record
    /// position suffices when it holds the whole address. A shared address needs
    /// every record, including those in other files and layers.
    pub(crate) fn unit_candidates(
        &self,
        language: ShippedLanguage,
        units: &[rift_core::SourceUnitId],
        read: &BTreeSet<SymbolAddress>,
    ) -> Result<(BTreeSet<SymbolAddress>, SymbolCandidateCatalog), RiftError> {
        let mut positions = BTreeMap::new();
        let mut layer = Some(self);
        while let Some(index) = layer {
            let graph = index.own_graph();
            for unit in units {
                for &position in graph.file_record_positions(unit).iter() {
                    if let Some((_, Some(owner))) = graph.record_state(position)
                        && !read.contains(owner)
                        && binds_language(owner, language)
                    {
                        positions.insert(owner, position);
                    }
                }
            }
            layer = index.base().map(|base| base.index().as_ref());
        }
        let graph = self.own_graph();
        let shared = self
            .base()
            .is_none()
            .then(|| self.candidate_reads.shared(graph))
            .flatten();
        let mut rows = Vec::with_capacity(positions.len());
        let mut addresses = BTreeSet::new();
        for (owner, position) in positions {
            addresses.insert(owner.clone());
            if shared.is_some_and(|shared| !shared.contains(owner)) {
                let mut members = graph.record_contributions(position);
                if let (Some(member), None) = (members.next(), members.next()) {
                    // A single declaration supplies its own binding, identity and facts.
                    if let Some(facts) = member.facts() {
                        let identity = SymbolCandidateIdentity::new(
                            owner.clone(),
                            member.candidate_binding().cloned().unwrap_or_default(),
                            member.key().reference().clone(),
                        );
                        rows.push(
                            CandidateContribution::new(
                                identity,
                                owner.clone(),
                                source_address(member.source(), member.origin(), &self.files)?,
                                facts,
                                member.origin(),
                            )
                            .with_language(source_language(member, facts, &self.files).clone()),
                        );
                    }
                    continue;
                }
            }
            self.append_address(owner, &mut rows)?;
        }
        Ok((addresses, SymbolCandidateCatalog::new(rows, false)))
    }

    /// The addresses of the records that hold the contribution `reference`, one per layer.
    pub(crate) fn contribution_addresses(
        &self,
        reference: &ContributionReference,
    ) -> BTreeSet<SymbolAddress> {
        let mut addresses = BTreeSet::new();
        let mut layer = Some(self);
        while let Some(index) = layer {
            addresses.extend(index.own_graph().identity_for(reference).cloned());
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
                .filter(|address| binds_language(address, language)),
        )
    }

    /// The candidates the records of `addresses` declare. A module that another file declares
    /// by `declare module` is that one candidate here: with its own file as a second one, its
    /// uses would name two. [`Self::module_candidates`] also holds file-local owners.
    fn address_candidates(
        &self,
        addresses: impl IntoIterator<Item = SymbolAddress>,
    ) -> Result<SymbolCandidateCatalog, RiftError> {
        let mut rows = Vec::new();
        for address in addresses {
            self.append_address(&address, &mut rows)?;
        }
        Ok(SymbolCandidateCatalog::new(rows, false))
    }

    fn append_address(
        &self,
        address: &SymbolAddress,
        rows: &mut Vec<CandidateContribution>,
    ) -> Result<(), RiftError> {
        let request = SymbolCandidatesParams {
            fqdn: address.clone(),
            revision: None,
            source: None,
            binding: None,
            include: BTreeSet::new(),
            max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
            page: 1,
        };
        rows.extend(self.declared_contributions(&request)?.0);
        Ok(())
    }

    /// File modules of `language` that own a static use, with the file as source.
    /// Declared ECMAScript modules also need a file-local owner.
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
                .or_insert_with(|| self.is_use_module(owner, &language));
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
            if self.is_use_module(owner, &language) {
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

    /// Whether `owner` needs a file module row for its uses. ECMAScript keeps a
    /// file-local owner even when another file declares that module.
    fn is_use_module(
        &self,
        owner: &SymbolAddress,
        language: &rift_protocol::read::Language,
    ) -> bool {
        owner.path().declarations().is_empty()
            && Self::occurrence_language(&owner.language()) == *language
            && (ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript)
                || !self.declares(owner))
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
            // An augmentation can own uses under a different file's module
            // address even when a worktree has no declaration for that address.
            if ShippedLanguage::of(file.syntax().language())
                .is_some_and(ShippedLanguage::is_ecmascript)
                && self.file_module(&path, file).as_ref() != Some(owner)
            {
                continue;
            }
            let uri = SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path))
                .range(TextRange {
                    start: 0,
                    end: file.original_len(),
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

/// Appends the rows of the candidates that `members`, the declarations of one record of
/// `owner`, make, and answers whether one of them holds facts.
///
/// The members of an overlay's record can lie in both of its layers. They are grouped
/// together, because a declaration in one file decides how the ones in another are read.
fn append_candidates(
    (request, owner): (&SymbolCandidatesParams, &SymbolAddress),
    members: &[RankedMember<'_>],
    files: &LayeredMap<Arc<IndexedFile>>,
    rows: &mut Vec<CandidateContribution>,
) -> Result<bool, RiftError> {
    // A package owner names exactly one registry among its contributions.
    single_registry(members)?;
    let members = members
        .iter()
        .copied()
        .filter(|member| member.contribution.facts().is_some())
        .collect::<Vec<_>>();
    for ((binding, _), group) in candidate_groups(owner, &members, files, request) {
        append_group((request, owner, binding), &group, files, rows)?;
    }
    Ok(!members.is_empty())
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

type Group<'graph> = ((SymbolBinding, CandidateGroup), Vec<RankedMember<'graph>>);

/// Groups the members `request`'s binding selects. A record's members are one candidate,
/// the membership its providers established, except where the language makes declarations
/// at one address independent: Java overloads, Rust fields and methods, and TypeScript
/// declarations outside a declaration merge. Grouping weighs every member, so a selected
/// candidate keeps the identity an unselected read gives it.
fn candidate_groups<'graph>(
    owner: &SymbolAddress,
    ranked: &[RankedMember<'graph>],
    files: &LayeredMap<Arc<IndexedFile>>,
    request: &SymbolCandidatesParams,
) -> Vec<Group<'graph>> {
    let members = &ranked
        .iter()
        .map(|member| member.contribution)
        .collect::<Vec<_>>();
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
    let rust = ShippedLanguage::of(&owner.language()) == Some(ShippedLanguage::Rust);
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
    for (member, held) in members.iter().zip(ranked) {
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
        } else if java || typescript || (rust && kind == "field_declaration") {
            CandidateGroup::Declaration(DeclarationKey::described(member, members))
        } else {
            CandidateGroup::Record
        };
        groups
            .entry((binding, independent))
            .or_default()
            .push(*held);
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

/// Appends the rows of one candidate of `owner`, the declarations `members`.
fn append_group(
    (request, owner, binding): (&SymbolCandidatesParams, &SymbolAddress, SymbolBinding),
    members: &[RankedMember<'_>],
    files: &LayeredMap<Arc<IndexedFile>>,
    rows: &mut Vec<CandidateContribution>,
) -> Result<(), RiftError> {
    let mut sources = Vec::new();
    for member in members.iter().map(|member| member.contribution) {
        let Some(source_facts) = member.facts() else {
            continue;
        };
        let uri = match source_address(member.source(), member.origin(), files) {
            Ok(uri) if selects_coordinates(request, &uri) => uri,
            Ok(_) => continue,
            // A source-selected read cannot select a source without an address.
            Err(_) if request.source.is_some() => continue,
            Err(error) => return Err(error),
        };
        sources.push((member, source_facts, uri));
    }
    // The identity and facts weigh every member of the candidate, selected or not.
    let representative = members.iter().map(|member| member.contribution.key()).min();
    let Some(representative) = representative.filter(|_| !sources.is_empty()) else {
        return Ok(());
    };
    let identity =
        SymbolCandidateIdentity::new(owner.clone(), binding, representative.reference().clone());
    let facts = SymbolAssembler::assemble_member_facts(members.to_vec(), &[])
        .ok_or_else(|| rift_error::errors::index::workspace_provider().error())?;
    for (member, source_facts, uri) in sources {
        rows.push(
            CandidateContribution::new(
                identity.clone(),
                request.fqdn.clone(),
                uri,
                source_facts,
                member.origin(),
            )
            .with_member(member.key().reference().clone())
            .with_language(source_language(member, source_facts, files).clone())
            .with_symbol(&facts),
        );
    }
    Ok(())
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

/// The source address derived from a declaration binding and origin.
pub(super) fn source_address(
    binding: Option<&rift_core::DeclarationBinding>,
    origin: &rift_core::ContributionOrigin,
    files: &LayeredMap<Arc<IndexedFile>>,
) -> Result<SourceAddress, RiftError> {
    let target = match binding {
        Some(source) => SourceTarget::Path(source.unit().key().as_str().to_owned()),
        None => {
            return rift_error::errors::server::read_unavailable()
                .operation("symbols")
                .detail("the provider has not established a fileless source origin")
                .fail();
        }
    };
    let mut builder = match origin.location() {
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
    if let Some(source) = binding {
        let mut range = TextRange {
            start: source.range().start(),
            end: source.range().end(),
        };
        if let Some(file) = files.get(source.unit().key().as_str()) {
            range = file.original_range(range);
        }
        builder = builder.range(range);
    }
    builder.build()
}

fn single_registry(members: &[RankedMember<'_>]) -> Result<(), RiftError> {
    let registries = members
        .iter()
        .filter_map(|member| match member.contribution.origin().location() {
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
