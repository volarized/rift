mod staged;

use rift_protocol::language::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use rift_error::{RiftError, errors};
use rift_history_store::StoreSnapshots;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::symbol_read::{CapturedView, CapturedViewId, SymbolUnavailableReason};

use super::ReadService;

const VIEW_LIFETIME: Duration = Duration::from_mins(15);
// Released and expired keys stay recognizable up to the largest accepted view count,
// `QUERY_RETAINED_VIEWS_MAX`, so a later read of one answers `view_expired` rather than
// `view_context`. A test pins the two.
const RELEASED_KEYS_MAX: usize = 4096;

/// The stat records of the Git index and configuration of a staged search.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StagedSourceState {
    /// No stat when the repository has no index file yet.
    pub index: Option<rift_protocol::file_identity::FileStat>,
    /// No stat when no readable configuration file exists.
    pub configuration: Option<rift_protocol::file_identity::FileStat>,
}

/// Count and byte bounds on the views one store retains.
///
/// Captures and publications release least recently used views when they exceed a bound.
/// A capture whose own bytes exceed `bytes_max` is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetainedViewLimits {
    views_max: usize,
    bytes_max: usize,
}

impl RetainedViewLimits {
    /// Bounds a store to `views_max` views holding at most `bytes_max` bytes together.
    ///
    /// # Panics
    /// Panics when `views_max` is zero: a store that retains no view cannot answer a capture.
    #[must_use]
    #[track_caller]
    pub fn new(views_max: usize, bytes_max: usize) -> Self {
        assert!(
            views_max > 0,
            "a retained view store must admit at least one view: views_max={views_max}"
        );
        Self {
            views_max,
            bytes_max,
        }
    }

    /// Most views the store retains at once.
    #[must_use]
    pub fn views_max(&self) -> usize {
        self.views_max
    }

    /// Most bytes the views hold together.
    #[must_use]
    pub fn bytes_max(&self) -> usize {
        self.bytes_max
    }
}

impl RetainedViewLimits {
    /// The view count from `search.query` and the memory budget of the serving process.
    #[must_use]
    pub fn for_server(
        configuration: &rift_protocol::query::QueryConfiguration,
        memory: u64,
    ) -> Self {
        Self::new(
            usize::try_from(configuration.retained_views)
                .unwrap_or(usize::MAX)
                .max(1),
            usize::try_from(memory).unwrap_or(usize::MAX),
        )
    }
}

/// One immutable publication an answer reads.
#[derive(Debug)]
pub struct LocalSymbolViewInput {
    material: LocalSymbolMaterial,
    transfer: Weak<()>,
    query: Option<HeldQuery>,
    expires: Option<SystemTime>,
    source_state: Option<StagedSourceState>,
}

/// How much of the selected captured symbol inventory one projection holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InventoryCoverage {
    /// Every source selected for indexing contributed its declarations.
    Complete,
    /// Some selected sources are left out of the index or hold declarations without an
    /// established identity; the captured warnings name them. Every projected fact stands.
    Partial,
}

impl InventoryCoverage {
    /// The coverage of two projections read together.
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Complete, Self::Complete) => Self::Complete,
            _ => Self::Partial,
        }
    }
}

impl LocalSymbolViewInput {
    /// Whether this publication retains more than one declaration contribution for the symbol.
    ///
    /// # Errors
    /// Returns the captured failure to build the declaration directory.
    pub fn has_multiple_contributions(&self, id: &SymbolAddress) -> Result<bool, RiftError> {
        let (_, total) = self.material.index.symbols_by_identity_page(id, 0, 1)?;
        Ok(total > 1)
    }

    /// Projects selected symbols and the complete commit timelines of established addresses.
    ///
    /// # Errors
    /// Refuses unavailable history, a current tree whose selected commits the store does not
    /// hold yet, incomplete timelines, and graph admission failures.
    pub fn project_history(
        &self,
        reads: &ReadService,
        selection: rift_search::sparql::SymbolSelection<'_>,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: std::time::Instant,
    ) -> Result<(), RiftError> {
        self.project_history_with(
            reads,
            &StoreSnapshots::default(),
            selection,
            dataset,
            cancellation,
            deadline,
        )
    }

    /// Projects history with the snapshots shared by the graph's other reads.
    ///
    /// # Errors
    /// Returns the refusals of [`Self::project_history`].
    pub fn project_history_with(
        &self,
        reads: &ReadService,
        snapshots: &StoreSnapshots,
        selection: rift_search::sparql::SymbolSelection<'_>,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: std::time::Instant,
    ) -> Result<(), RiftError> {
        use rift_search::sparql::SymbolNode;

        if self.project_symbols(reads, selection, dataset, cancellation, deadline)?
            == InventoryCoverage::Partial
        {
            rift_tracing::warn!(
                component = "server",
                operation = "graph history acquisition",
                "some declarations lack identity; history is read for established symbols"
            );
        }
        let start = crate::history::TimelineStart::resolve(
            reads.index().root(),
            reads.revision.as_ref(),
            reads.history_configuration(),
            reads.stored_history(),
        )?;
        let check = || check_graph_projection(cancellation, deadline);
        check()?;
        start.read(snapshots, |mut timelines| {
            for (identity, symbol) in selected_objects(&self.material.index, selection) {
                check()?;
                let id = SymbolAddress::parse(identity.as_str())?;
                if !matches_symbol(
                    selection,
                    SymbolNode::Established(&id),
                    symbol?.facts().name(),
                ) {
                    continue;
                }
                let (bindings, _) =
                    self.material
                        .index
                        .symbols_by_identity_page(identity, 0, usize::MAX)?;
                let history = timelines.symbol_timeline(&bindings, id, &check)?;
                dataset.insert_history(&history)?;
            }
            check()
        })
    }

    /// Keep this view in its existing slot while the caller owns the transfer.
    /// Expiry still applies. Dropping the last owner permits eviction again.
    pub fn hold_during_transfer(&mut self, transfer: &Arc<()>) {
        self.transfer = Arc::downgrade(transfer);
    }

    /// Attaches the encoded answer, which the view retains for its later pages.
    ///
    /// The view expires no later than `expires` when supplied.
    #[must_use]
    pub fn with_query(
        mut self,
        key: impl Into<Vec<u8>>,
        bytes: Vec<u8>,
        expires: Option<SystemTime>,
        pagination: &rift_protocol::read::Pagination,
    ) -> Self {
        self.query = Some(HeldQuery {
            key: key.into(),
            bytes: Arc::from(bytes),
            rows: pagination.total,
            keep_pages: pagination.pages > 1,
            parts: Vec::new(),
            witnesses: None,
        });
        self.expires = expires;
        self
    }

    /// Attaches witnesses needed when later pages print engine targets. Their full retained
    /// size is charged to the view's existing byte bound.
    #[must_use]
    pub fn with_query_witnesses<T: std::any::Any + Send + Sync>(
        mut self,
        value: Arc<T>,
        bytes: usize,
    ) -> Self {
        if let Some(query) = &mut self.query {
            query.witnesses = Some(QueryWitnesses { value, bytes });
        }
        self
    }

    /// Adds source bytes from the same request's admitted file selection.
    ///
    /// # Errors
    /// Refuses a different root, owner or captured file identity.
    pub fn with_sources(self, sources: &rift_index::WorkspaceIndex) -> Result<Self, RiftError> {
        Ok(Self {
            transfer: self.transfer,
            query: self.query,
            expires: self.expires,
            source_state: self.source_state,
            ..local_view_input(
                Arc::new(self.material.index.with_sources(sources)?),
                self.material.metadata,
                self.material.blank_names,
            )
        })
    }

    /// Returns the warnings of this immutable input.
    ///
    /// # Errors
    /// Returns the original captured metadata read failure.
    pub fn warnings(&self) -> Result<Vec<rift_protocol::read::ReadWarning>, RiftError> {
        let metadata: CapturedMetadata = serde_json::from_slice(&self.material.metadata)
            .map_err(|error| material_error("decode captured metadata", &error))?;
        Ok(metadata.warnings)
    }

    /// Adds caller-owned warnings before the immutable material is admitted.
    ///
    /// # Errors
    /// Returns the original captured metadata read or encoding failure.
    pub fn with_warnings(
        self,
        warnings: Vec<rift_protocol::read::ReadWarning>,
    ) -> Result<Self, RiftError> {
        if warnings.is_empty() {
            return Ok(self);
        }
        let mut metadata: CapturedMetadata = serde_json::from_slice(&self.material.metadata)
            .map_err(|error| material_error("decode captured metadata", &error))?;
        metadata.warnings.extend(warnings);
        let metadata = serde_json::to_vec(&metadata)
            .map_err(|error| material_error("capture read metadata", &error))?;
        Ok(Self {
            transfer: self.transfer,
            query: self.query,
            expires: self.expires,
            source_state: self.source_state,
            ..local_view_input(
                Arc::clone(&self.material.index),
                metadata,
                self.material.blank_names,
            )
        })
    }

    /// Reads the exact bytes of a physical occurrence in this publication.
    #[must_use]
    pub fn occurrence_source(&self, source: &rift_protocol::read::SourceUnitSpan) -> Option<&str> {
        use rift_protocol::identity::{SourceNamespace, SourceTarget};
        let (SourceNamespace::Local, SourceTarget::Path(path)) =
            (source.unit.namespace(), source.unit.target())
        else {
            return None;
        };
        let path = rift_core::ProjectPath::new(path).ok()?;
        let file = self.material.index.file(&path)?;
        let range = file.decoded_range(&source.range)?;
        let start = usize::try_from(range.start).ok()?;
        let end = usize::try_from(range.end).ok()?;
        file.source().get(start..end)
    }

    /// Collects every canonical declaration with a source name for an engine read, with the
    /// coverage of the inventory they come from.
    ///
    /// # Errors
    /// Returns the captured publication failure.
    pub fn semantic_seeds(
        &self,
    ) -> Result<(Vec<rift_protocol::read::SymbolAddress>, InventoryCoverage), RiftError> {
        let index = &self.material.index;
        // A Python file module has no source name token for an engine request.
        // Its declaration remains in the captured symbol inventory.
        let file_module = |facts: &rift_core::PortableSymbolFacts| {
            ShippedLanguage::of(facts.language()) == Some(ShippedLanguage::Python)
                && facts.kind().0 == "module"
        };
        let mut modules = BTreeSet::new();
        for (id, object) in index.objects_matching(|_, facts| file_module(facts)) {
            if file_module(object?.facts()) {
                modules.insert(id);
            }
        }
        let seeds = index
            .established_identities()
            .filter(|id| !modules.contains(id))
            .cloned()
            .collect();
        Ok((seeds, self.inventory_coverage()))
    }

    fn inventory_coverage(&self) -> InventoryCoverage {
        if self.material.index.objects_complete() {
            InventoryCoverage::Complete
        } else {
            InventoryCoverage::Partial
        }
    }

    /// Collects every established canonical declaration for a captured inventory read,
    /// with the coverage of the inventory they come from.
    ///
    /// A source left out of the index makes the inventory partial. Objects without
    /// identities stay outside this selection; callers report their omission.
    ///
    /// # Errors
    /// Returns the captured publication failure.
    pub fn inventory_seeds(
        &self,
    ) -> Result<(Vec<rift_protocol::read::SymbolAddress>, InventoryCoverage), RiftError> {
        let index = &self.material.index;
        // An object that cannot be read fails the inventory; the others need no assembly.
        for (_, object) in index.objects_matching(|_, _| false) {
            object?;
        }
        let seeds = index
            .established_identities()
            .map(|id| SymbolAddress::parse(id.as_str()))
            .collect::<Result<_, _>>()?;
        Ok((seeds, self.inventory_coverage()))
    }

    /// The established symbols that carry one of `names`; `None` when a declaration without
    /// an address carries one.
    pub(super) fn named_symbols(
        &self,
        reads: &ReadService,
        names: &BTreeSet<String>,
    ) -> Result<Option<BTreeSet<SymbolAddress>>, RiftError> {
        let index = &self.material.index;
        let mut found = BTreeSet::new();
        let is_module = |address: &SymbolAddress| !address.as_str().contains('#');
        // Every declaration of a symbol is asked for its name, so the ones the loop finds by
        // the name of a single declaration are among these.
        let selected = names.iter().map(String::as_str).collect::<Vec<_>>();
        let possible = index.objects_matching_names(&selected, None, |address, facts| {
            names.contains(facts.name())
                || (is_module(address) && names.contains(&address.path().specifier()))
        });
        for (address, symbol) in possible {
            let symbol = symbol?;
            let name = symbol.facts().name();
            let mut carries = names.contains(name);
            // The declarations at one address share the name it ends in. A module can also be
            // named by its specifier, and an address that ends in another name than its
            // symbol, such as `default`, can hold declarations of several names. So can the
            // address of a JavaScript value that a declaration file types under another name.
            if !carries && is_module(address) {
                carries = names.contains(&address.path().specifier());
            }
            if !carries
                && symbol.assembled().contributions().len() > 1
                && (ShippedLanguage::of(&address.language()) == Some(ShippedLanguage::JavaScript)
                    || address.path().declarations().last().map(String::as_str) != Some(name))
            {
                carries = symbol_contributions(reads, address)?
                    .contributions()
                    .any(|row| names.contains(&row.symbol().name));
            }
            if carries {
                found.insert(address.clone());
            }
        }
        for name in names {
            found.extend(reads.index().undeclared_file_modules_named(name));
        }
        for symbol in index.unestablished_declarations(Some(&selected), None) {
            if names.contains(symbol?.facts().name()) {
                return Ok(None);
            }
        }
        Ok(Some(found))
    }

    /// Projects captured symbol facts for a query whose algebra requires only symbols.
    ///
    /// An identified symbol without a declaration here projects no facts, also where the
    /// coverage of its language leaves its absence open. A walk asks for every symbol it
    /// reaches, those of libraries too, so that is a debug record and no warning. A named or
    /// whole inventory projects every captured object and reports
    /// [`InventoryCoverage::Partial`] when some selected source is left out of the index.
    ///
    /// # Errors
    /// Returns the captured publication failure or a graph admission refusal.
    pub fn project_symbols(
        &self,
        reads: &ReadService,
        selection: rift_search::sparql::SymbolSelection<'_>,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: std::time::Instant,
    ) -> Result<InventoryCoverage, RiftError> {
        self.project_symbol_rows(reads, selection, None, dataset, cancellation, deadline)?;
        Ok(
            if matches!(
                selection,
                rift_search::sparql::SymbolSelection::Identified(_)
                    | rift_search::sparql::SymbolSelection::AnyIdentified(_)
            ) {
                InventoryCoverage::Complete
            } else {
                self.inventory_coverage()
            },
        )
    }

    /// Projects symbol details until enough subjects prove the query's outer slice.
    /// Without a scan proof, every selected symbol is projected.
    ///
    /// # Errors
    /// Returns the captured publication failure or a graph admission refusal.
    pub fn project_symbol_rows(
        &self,
        reads: &ReadService,
        selection: rift_search::sparql::SymbolSelection<'_>,
        scan: Option<&rift_search::sparql::SymbolScan<'_>>,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: std::time::Instant,
    ) -> Result<(), RiftError> {
        use rift_search::sparql::{GraphFact, RevisionIri, SymbolNode, SymbolSelection};

        let metadata: CapturedMetadata = serde_json::from_slice(&self.material.metadata)
            .map_err(|error| material_error("decode captured metadata", &error))?;
        let revision = RevisionIri::of(&metadata.revision)?;
        let index = &self.material.index;
        let check = || check_graph_projection(cancellation, deadline);
        check()?;
        let mut remaining = scan.map_or(u64::MAX, |scan| scan.rows);
        if remaining == 0 {
            return Ok(());
        }
        let mut write =
            |id: &SymbolAddress| project_symbol_address(reads, id, &revision, scan, dataset);

        let mut identified = |selected: &str| {
            let identity = rift_protocol::identity::SymbolAddress::parse(selected)?;
            // The module of a JavaScript or TypeScript file can have no declaration of its own.
            let module = identity.path().declarations().is_empty();
            if index.object_by_identity(&identity)?.is_some() || module {
                write(&identity)?;
            } else if !index.exact_coverage_complete(&identity) {
                rift_tracing::debug!(
                    component = "server",
                    operation = "graph symbols",
                    fqdn = identity.as_str(),
                    "no declaration found, and declarations of this language lack identity"
                );
            }
            check()
        };
        match selection {
            SymbolSelection::Identified(selected) => {
                identified(selected)?;
                return Ok(());
            }
            SymbolSelection::AnyIdentified(addresses) => {
                for address in addresses {
                    identified(address)?;
                }
                return Ok(());
            }
            _ => {}
        }
        for (identity, symbol) in selected_objects(index, selection) {
            check()?;
            // A symbol is selected by the name of any of its declarations.
            symbol?;
            if write(identity)? {
                remaining -= 1;
                if remaining == 0 {
                    return check();
                }
            }
        }
        for module in selected_modules(reads.index(), selection, check) {
            check()?;
            let module = module?;
            if matches_symbol(
                selection,
                SymbolNode::Established(&module),
                &module.path().specifier(),
            ) && write(&module)?
            {
                remaining -= 1;
                if remaining == 0 {
                    return check();
                }
            }
        }
        let mut blanks = BTreeSet::new();
        for symbol in selected_unestablished(index, selection) {
            check()?;
            let symbol = symbol?;
            let contribution = symbol.assembled().contributions().first().ok_or_else(|| {
                errors::server::search_coverage_unavailable()
                    .operation("graph query acquisition")
                    .error()
            })?;
            let address = SymbolNode::Unestablished(contribution.reference());
            let facts = symbol.facts();
            if matches_symbol(selection, address, facts.name()) {
                dataset.insert(GraphFact::SymbolDetails {
                    address,
                    name: facts.name(),
                    kind: &facts.kind().0,
                    language: facts.language(),
                    revision: &revision,
                })?;
                let reference = contribution.reference();
                if scan.is_some_and(|scan| {
                    scan.matches(facts.name(), &facts.kind().0, facts.language())
                }) && blanks.insert((
                    reference.provider().as_str().to_owned(),
                    reference.symbol().as_str().to_owned(),
                )) {
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
        check()
    }

    /// Projects a name window in RDF term order. Unresolved candidates still go through
    /// the evaluator, even beyond the page. A sole candidate has no choice to resolve.
    ///
    /// # Errors
    /// Returns the same candidate, source and graph failures as [`Self::project_symbols`].
    pub fn project_name_window(
        &self,
        reads: &ReadService,
        window: &mut rift_search::sparql::NameWindow,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: std::time::Instant,
    ) -> Result<(), RiftError> {
        use rift_search::sparql::{GraphFact, RevisionIri, SymbolNode, SymbolSelection};
        let revision = RevisionIri::of(&reads.served_revision()?)?;
        let check = || check_graph_projection(cancellation, deadline);
        let name = window.name.clone();
        let selection = SymbolSelection::Named(&name);
        if !window.descending {
            self.project_blank_names(window, dataset, &revision, check)?;
        }
        reads.index().visit_symbol_names(
            &name,
            window.descending,
            |id, stated| matches_symbol(selection, SymbolNode::Established(id), stated),
            check,
            |count, at, candidate| {
                let page = window.project_blanks(count, |range| {
                    // The run counter charges the blank_node envelope. Each IRI
                    // uses seven fewer bytes in the retained JSON answer.
                    let (first, through) = at(range.start);
                    let bytes = at(range.end - 1).1 - through + first.as_str().len();
                    bytes - range.len() * ("blank_node".len() - "iri".len())
                });
                for i in page {
                    check()?;
                    dataset.insert(GraphFact::SymbolName {
                        symbol: &at(i).0,
                        name: &name,
                    })?;
                }
                let Some(id) = candidate else {
                    return Ok(());
                };
                let catalog = symbol_contributions(reads, id)?;
                let Some(first) = catalog.contributions().next() else {
                    return Ok(());
                };
                // A name common to all candidates with at least one unconditional
                // candidate is settled by GraphDatasetBuilder::settle_common_facts.
                let shared = catalog
                    .contributions()
                    .any(|row| row.identity() != first.identity());
                let settled = !shared
                    || (catalog
                        .contributions()
                        .all(|row| row.symbol().name == first.symbol().name)
                        && catalog
                            .contributions()
                            .any(|row| row.identity().binding().is_empty()));
                let matches = catalog.contributions().any(|row| row.symbol().name == name);
                let project = if matches {
                    window.project(id.as_str(), false, !settled)
                } else {
                    // Resolver bindings may also constrain another subject.
                    !settled
                };
                if project {
                    project_catalog(id, &catalog, &revision, None, dataset)?;
                }
                Ok(())
            },
        )?;
        if window.descending {
            self.project_blank_names(window, dataset, &revision, check)?;
        }
        check()
    }

    /// Project only this page, accounting for the widths of all other labels.
    fn project_blank_names(
        &self,
        window: &mut rift_search::sparql::NameWindow,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        revision: &rift_search::sparql::RevisionIri,
        check: impl Fn() -> Result<(), RiftError>,
    ) -> Result<(), RiftError> {
        use rift_search::sparql::{GraphFact, SymbolNode};
        let group = self
            .material
            .blank_names
            .group(&self.material.index, &window.name, &check)?;
        window.blank_prefix = window.blank_prefix.max(group.prefix);
        let count = group.rows.len();
        let descending = window.descending;
        let page = window.project_blanks(count, |range| {
            let range = if descending {
                count - range.end..count - range.start
            } else {
                range
            };
            let through = |end: usize| {
                end.checked_sub(1)
                    .map_or(0, |i| group.rows[i].bytes_through)
            };
            through(range.end) - through(range.start)
        });
        for i in page {
            check()?;
            let row = &group.rows[if descending { count - 1 - i } else { i }];
            dataset.insert(GraphFact::SymbolDetails {
                address: SymbolNode::Unestablished(&row.reference),
                name: &window.name,
                kind: &row.kind,
                language: &row.language,
                revision,
            })?;
        }
        Ok(())
    }

    /// Projects the source syntax of each contribution of the selected canonical symbols, read
    /// once per file from the bytes the served publication holds.
    ///
    /// # Errors
    /// Returns a source read or graph admission refusal before completing the projection.
    pub fn project_syntax_elements(
        &self,
        reads: &ReadService,
        selection: rift_search::sparql::SyntaxSelection<'_>,
        dataset: &mut rift_search::sparql::GraphDatasetBuilder,
        cancellation: &rift_search::sparql::QueryCancellation,
        deadline: std::time::Instant,
    ) -> Result<(), RiftError> {
        use rift_protocol::identity::SourceTarget;
        use rift_protocol::occurrence::OccurrenceCandidate;
        use rift_protocol::read::TextRange;
        use rift_search::sparql::{RevisionIri, SyntaxLocation};

        let unit = match selection.unit {
            Some(iri) => {
                let Ok(unit) = rift_protocol::identity::SourceAddress::parse(iri) else {
                    return Ok(());
                };
                Some(unit)
            }
            None => None,
        };
        let revision = RevisionIri::of(&reads.served_revision()?)?;
        let context = reads.local_context()?;
        let mut files = BTreeMap::<
            rift_core::ProjectPath,
            Vec<(&SymbolAddress, TextRange, OccurrenceCandidate)>,
        >::new();
        let symbols = self.syntax_symbols(reads, selection.symbols, unit.as_ref())?;
        for id in &symbols {
            check_graph_projection(cancellation, deadline)?;
            let catalog = symbol_contributions(reads, id)?;
            // A unit can also contain declarations without their own syntax subtree.
            // Apply the name to the whole identity before requesting any of its syntax.
            if !catalog.contributions().any(|row| {
                matches_symbol(
                    selection.symbols,
                    rift_search::sparql::SymbolNode::Established(id),
                    &row.symbol().name,
                )
            }) {
                continue;
            }
            if !catalog.is_complete() {
                rift_tracing::warn!(
                    component = "server",
                    operation = "source syntax",
                    fqdn = id.as_str(),
                    "declarations of this language lack identity, so other candidates may exist"
                );
            }
            project_catalog(id, &catalog, &revision, None, dataset)?;
            for contribution in catalog.contributions() {
                // A different file can supply the language or kind of this same candidate.
                if rift_index::WorkspaceIndex::is_file_module(contribution)
                    || unit
                        .as_ref()
                        .is_some_and(|unit| unit.target() != contribution.source().uri.target())
                {
                    continue;
                }
                let source = context
                    .qualify_source(&contribution.source().uri)
                    .map_err(|_| {
                        errors::server::read_unavailable()
                            .operation("source syntax")
                            .detail("selected source context is unavailable")
                            .error()
                    })?;
                if let (SourceTarget::Path(path), Some(range)) = (source.target(), source.range()) {
                    files
                        .entry(rift_core::ProjectPath::new(path)?)
                        .or_default()
                        .push((
                            id,
                            range.clone(),
                            OccurrenceCandidate::from(contribution.identity()),
                        ));
                }
            }
        }
        for (path, contributions) in &files {
            check_graph_projection(cancellation, deadline)?;
            let unit = super::file_id(path);
            let ranges = contributions.iter().map(|(_, range, _)| range.clone());
            for ((id, range, candidate), mut read) in contributions
                .iter()
                .zip(reads.publication_sources(path, ranges)?)
            {
                attach_crate_syntax(id, range, &mut read)?;
                dataset.insert_under(BTreeSet::from([candidate.clone()]), |dataset| {
                    dataset.insert_contribution_syntax(
                        id,
                        &revision,
                        SyntaxLocation { unit: &unit, range },
                        &read,
                        selection.source,
                    )
                })?;
            }
        }
        Ok(())
    }

    /// A required unit selects the file first. Each selected identity can have
    /// contributions in other files, including its matching name, kind or language.
    fn syntax_symbols(
        &self,
        reads: &ReadService,
        selection: rift_search::sparql::SymbolSelection<'_>,
        unit: Option<&rift_protocol::identity::SourceAddress>,
    ) -> Result<Vec<SymbolAddress>, RiftError> {
        use rift_protocol::identity::{SourceNamespace, SourceTarget};
        use rift_search::sparql::SymbolSelection;
        let index = &self.material.index;
        if let Some(unit) = unit {
            let (SourceNamespace::Local, SourceTarget::Path(path)) =
                (unit.namespace(), unit.target())
            else {
                return Ok(Vec::new());
            };
            let path = rift_core::ProjectPath::new(path)?;
            let mut selected = BTreeSet::new();
            let source = rift_core::SourceUnitId::for_project(&path)?;
            // An implicit module has no syntax subtree. Include it only when
            // this file also contributes a declaration under that address.
            let module = reads.index().file_module_at(&path);
            for layer in reads
                .index()
                .graph_layers()
                .filter(|layer| layer.holds(&path))
            {
                for &position in layer.graph().file_record_positions(&source).iter() {
                    let Some((_, Some(id))) = layer.graph().record_state(position) else {
                        continue;
                    };
                    if let SymbolSelection::Identified(address) = selection {
                        if id.as_str() == address {
                            return Ok(vec![id.clone()]);
                        }
                    } else if module.as_ref() == Some(id)
                        || index.established_identity(id).is_some()
                    {
                        selected.insert(id.clone());
                    }
                }
            }
            // The file holds only qualified addresses for a field and method
            // of the same name. A bare address must still be refused.
            if let SymbolSelection::Identified(address) = selection {
                reads
                    .index()
                    .check_symbol_namespace(&SymbolAddress::parse(address)?)?;
            }
            return Ok(selected.into_iter().collect());
        }
        if let SymbolSelection::Identified(selected) = selection {
            return Ok(vec![SymbolAddress::parse(selected)?]);
        }
        let mut selected = Vec::new();
        for (id, symbol) in selected_objects(index, selection) {
            if matches_symbol(
                selection,
                rift_search::sparql::SymbolNode::Established(id),
                symbol?.facts().name(),
            ) {
                selected.push(id.clone());
            }
        }
        Ok(selected)
    }

    /// Root of the immutable publication admitted by this input.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.material.index.root()
    }

    /// Fixed owner of the immutable publication admitted by this input.
    #[must_use]
    pub fn namespace(&self) -> &SymbolNamespace {
        self.material.index.namespace()
    }
}

/// Every admitted contribution of the address, with original candidate membership.
pub(super) fn symbol_contributions(
    reads: &ReadService,
    id: &SymbolAddress,
) -> Result<rift_provider::SymbolCandidateCatalog, RiftError> {
    reads.symbol_candidate_catalog(&rift_protocol::symbol_read::SymbolCandidatesParams {
        fqdn: id.clone(),
        revision: Some(reads.served_revision()?),
        source: None,
        binding: None,
        include: BTreeSet::new(),
        page: 1,
        max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
    })
}

/// One row per distinct structural label. The index owns the reference strings.
#[derive(Debug)]
struct BlankRow {
    reference: rift_core::ContributionReference,
    bytes_through: usize,
    kind: Box<str>,
    language: rift_protocol::read::Language,
}

#[derive(Debug, Default)]
struct BlankGroup {
    prefix: usize,
    rows: Vec<BlankRow>,
}

/// Only names present in this publication take space. Never hold the lock
/// across a scan or publish a partial group after cancellation.
#[derive(Debug, Default)]
pub(super) struct BlankNames(Mutex<BTreeMap<String, Arc<BlankGroup>>>);

impl BlankNames {
    fn group(
        &self,
        index: &rift_index::WorkspaceSymbolView,
        name: &str,
        check: &impl Fn() -> Result<(), RiftError>,
    ) -> Result<Arc<BlankGroup>, RiftError> {
        let groups = || {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some(group) = groups().get(name) {
            return Ok(Arc::clone(group));
        }
        let mut labels = BTreeMap::new();
        for symbol in index.unestablished_declarations(Some(&[name]), None) {
            check()?;
            let symbol = symbol?;
            let contribution = symbol.assembled().contributions().first().ok_or_else(|| {
                errors::server::search_coverage_unavailable()
                    .operation("graph query acquisition")
                    .error()
            })?;
            let facts = symbol.facts();
            if facts.name() == name {
                let reference = contribution.reference();
                let label = rift_search::sparql::SymbolNode::blank(reference);
                labels.insert(
                    label.as_str().to_owned(),
                    BlankRow {
                        reference: reference.clone(),
                        bytes_through: 0,
                        kind: facts.kind().0.as_str().into(),
                        language: facts.language().clone(),
                    },
                );
            }
        }
        let mut group = BlankGroup {
            prefix: 0,
            rows: Vec::with_capacity(labels.len()),
        };
        let mut previous: Option<String> = None;
        let mut bytes = 0;
        for (label, mut row) in labels {
            check()?;
            bytes += label.len();
            row.bytes_through = bytes;
            if let Some(last) = previous {
                let common = label
                    .bytes()
                    .zip(last.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                group.prefix = group.prefix.max(common + 1);
            }
            group.rows.push(row);
            previous = Some(label);
        }
        if group.rows.is_empty() {
            return Ok(Arc::default());
        }
        Ok(Arc::clone(
            groups()
                .entry(name.to_owned())
                .or_insert_with(|| Arc::new(group)),
        ))
    }
}

#[derive(Debug)]
struct LocalSymbolMaterial {
    index: Arc<rift_index::WorkspaceSymbolView>,
    blank_names: Arc<BlankNames>,
    metadata: Vec<u8>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CapturedMetadata {
    revision: rift_protocol::revision::Revision,
    warnings: Vec<rift_protocol::read::ReadWarning>,
}

/// The view, encoded answer and byte range of one retained query part.
type QueryPart = (CapturedView, Arc<[u8]>, std::ops::Range<usize>);

#[derive(Debug)]
struct HeldQuery {
    key: Vec<u8>,
    bytes: Arc<[u8]>,
    rows: u64,
    /// A reader can still ask for a later page or a part of this view.
    keep_pages: bool,
    parts: Vec<(u64, std::ops::Range<usize>)>,
    witnesses: Option<QueryWitnesses>,
}

type QueryCapture<T> = (CapturedView, Arc<[u8]>, Option<Arc<T>>);

struct QueryWitnesses {
    value: Arc<dyn std::any::Any + Send + Sync>,
    bytes: usize,
}

impl std::fmt::Debug for QueryWitnesses {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QueryWitnesses")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl HeldQuery {
    // Pages follow the latest answer for a key. Retrieval parts belong to a
    // specific view, even when two readers sent the same query.
    fn page_key(&self) -> Option<&[u8]> {
        self.parts.is_empty().then_some(self.key.as_slice())
    }
}

/// What a later page of one answer reads: whose view it is, until when, and the encoded
/// answer. A staged retrieval retains its input stat records and first revision.
#[derive(Debug)]
struct HeldView {
    transfer: Weak<()>,
    root: PathBuf,
    namespace: SymbolNamespace,
    view: CapturedView,
    expires: SystemTime,
    query: Option<HeldQuery>,
    source_state: Option<StagedSourceState>,
    source_revision: Option<rift_index::WorkspaceRevision>,
    /// Position of the last capture or read of this view in the store's use order.
    used: u64,
}

impl HeldView {
    /// Bytes this view holds under a key of `key_bytes`, beside its place in the map.
    fn bytes(&self, key_bytes: usize) -> usize {
        use get_size2::GetSize;
        let query = self.query.as_ref().map_or(0, |query| {
            query
                .key
                .capacity()
                .saturating_add(query.bytes.len())
                .saturating_add(query.witnesses.as_ref().map_or(0, |held| held.bytes))
                .saturating_add(
                    query.parts.capacity() * std::mem::size_of::<(u64, std::ops::Range<usize>)>(),
                )
                .saturating_add(2 * std::mem::size_of::<usize>())
        });
        key_bytes
            .saturating_add(self.root.capacity())
            .saturating_add(self.namespace.get_heap_size())
            .saturating_add(self.view.id.get_heap_size())
            .saturating_add(self.view.expires_at.capacity())
            .saturating_add(query)
    }
}

#[derive(Debug, Default)]
struct State {
    views: BTreeMap<String, Box<HeldView>>,
    expired: BTreeSet<String>,
    serial: u64,
    uses: u64,
    current_limits: Option<RetainedViewLimits>,
    /// Bytes the views and the released keys hold, kept with each one that comes or goes,
    /// so that no capture and no publication counts them again.
    held_bytes: usize,
}

impl State {
    fn expire(&mut self, now: SystemTime) {
        let expired: Vec<_> = self
            .views
            .iter()
            .filter(|(_, held)| now >= held.expires)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.release(&key);
        }
    }

    fn insert(&mut self, key: String, held: HeldView) {
        self.held_bytes = self.held_bytes.saturating_add(held.bytes(key.capacity()));
        let previous = self.views.insert(key, Box::new(held));
        debug_assert!(previous.is_none(), "a view key is issued once");
    }

    /// Takes a view out without remembering its key, answering with the key.
    fn remove(&mut self, key: &str) -> Option<String> {
        let (key, held) = self.views.remove_entry(key)?;
        self.held_bytes = self.held_bytes.saturating_sub(held.bytes(key.capacity()));
        Some(key)
    }

    /// Takes a view out and keeps its key recognizable, up to the bound on released keys.
    fn release(&mut self, key: &str) {
        let Some(key) = self.remove(key) else {
            return;
        };
        let bytes = key.capacity();
        if self.expired.insert(key) {
            self.held_bytes = self.held_bytes.saturating_add(bytes);
        }
        while self.expired.len() > RELEASED_KEYS_MAX {
            let Some(oldest) = self.expired.pop_first() else {
                return;
            };
            self.held_bytes = self.held_bytes.saturating_sub(oldest.capacity());
        }
    }

    /// Advances the use order; the counter saturates, which only ties the newest uses.
    fn next_use(&mut self) -> u64 {
        self.uses = self.uses.saturating_add(1);
        self.uses
    }

    /// Releases the least recently used eligible view outside a transfer.
    ///
    /// One call scans every retained view once, at most `views_max` entries.
    fn release_least_recent(&mut self, eligible: impl Fn(&str, &HeldView) -> bool) -> bool {
        let Some(key) = self
            .views
            .iter()
            .filter(|(key, held)| held.transfer.strong_count() == 0 && eligible(key, held))
            .min_by_key(|(_, held)| held.used)
            .map(|(key, _)| key.clone())
        else {
            return false;
        };
        self.release(&key);
        true
    }

    /// Bytes the store holds: the views, the released keys, and the two maps.
    fn retained_bytes(&self) -> usize {
        map_bytes(self.views.len())
            .saturating_add(rift_protocol::btree_material_bytes::<String, ()>(
                self.expired.len(),
            ))
            .saturating_add(self.held_bytes)
    }
}

/// Bytes the map of `views` views holds beside what they hold themselves.
fn map_bytes(views: usize) -> usize {
    // Reserve pointer slots in the tree and charge one allocation per live view.
    rift_protocol::btree_material_bytes::<String, Box<HeldView>>(views)
        .saturating_add(views.saturating_mul(std::mem::size_of::<HeldView>()))
}

/// Retains exact local read authority and continuations under count, byte and expiry bounds.
///
/// A view holds its answer, never the publication that answer was read from: an index that
/// an edit replaced leaves with the last read of it.
///
/// A capture past the count or byte bound releases the least recently used views; a later
/// read of a released view answers `view_expired`, and a later query page is refused.
#[derive(Debug)]
pub struct LocalSymbolViews {
    service_identity: [u8; 32],
    state: Mutex<State>,
}

impl LocalSymbolViews {
    /// Releases the oldest answer that no later page needs under memory pressure.
    #[must_use]
    pub fn release_oldest(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Taking a worker for one page can reclaim memory while other readers
        // are between pages. Only expiry and the store bounds can cut them off.
        let now = SystemTime::now();
        state.release_least_recent(|_, held| {
            held.expires <= now || !held.query.as_ref().is_some_and(|query| query.keep_pages)
        })
    }

    /// The server budget in effect for the publication.
    #[must_use]
    pub fn limits_for(
        &self,
        query: &rift_protocol::query::QueryConfiguration,
    ) -> RetainedViewLimits {
        let current = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_limits;
        RetainedViewLimits::for_server(
            query,
            current.map_or(
                rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
                |limits| limits.bytes_max as u64,
            ),
        )
    }

    /// Creates a service-local authority store; each capture states its own bounds.
    #[must_use]
    pub fn new(service_identity: [u8; 32]) -> Self {
        Self {
            service_identity,
            state: Mutex::new(State::default()),
        }
    }

    /// Applies the bounds the current publication accepts, and releases the views that
    /// expired or are past them. Without `limits` the bounds accepted before stay.
    pub fn accept_limits(&self, limits: Option<RetainedViewLimits>) {
        self.accept_limits_at(limits, SystemTime::now());
    }

    fn accept_limits_at(&self, limits: Option<RetainedViewLimits>, now: SystemTime) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.expire(now);
        state.current_limits = limits.or(state.current_limits);
        if let Some(limits) = state.current_limits {
            while (state.views.len() > limits.views_max
                || state.retained_bytes() > limits.bytes_max)
                && state.release_least_recent(|_, _| true)
            {}
        }
    }

    /// Retains the answer read from one exact publication under `limits`, releasing least
    /// recently used views. The publication itself is not retained.
    ///
    /// Refuses a capture whose own bytes pass the configured bound before releasing
    /// existing views.
    ///
    /// # Errors
    /// Returns a registered read failure if the service-issued key cannot be constructed.
    pub fn capture(
        &self,
        input: LocalSymbolViewInput,
        limits: RetainedViewLimits,
    ) -> Result<Option<CapturedView>, RiftError> {
        self.capture_at(input, limits, SystemTime::now())
    }

    /// Captures a view only when the caller also admits its bounded response.
    ///
    /// The callback runs after the view is admitted while the store is locked. It
    /// must not call this store. Refusal removes only the newly captured view; views
    /// released to admit it stay released.
    ///
    /// # Errors
    /// Returns a registered read failure or the callback's registered error.
    pub fn capture_with(
        &self,
        input: LocalSymbolViewInput,
        limits: RetainedViewLimits,
        admit: impl FnOnce(&CapturedView) -> Result<bool, RiftError>,
    ) -> Result<Option<CapturedView>, RiftError> {
        self.capture_with_at(input, limits, SystemTime::now(), admit)
    }

    fn capture_at(
        &self,
        input: LocalSymbolViewInput,
        limits: RetainedViewLimits,
        now: SystemTime,
    ) -> Result<Option<CapturedView>, RiftError> {
        self.capture_with_at(input, limits, now, |_| Ok(true))
    }

    fn capture_with_at(
        &self,
        input: LocalSymbolViewInput,
        limits: RetainedViewLimits,
        now: SystemTime,
        admit: impl FnOnce(&CapturedView) -> Result<bool, RiftError>,
    ) -> Result<Option<CapturedView>, RiftError> {
        let root = input.root().to_owned();
        let namespace = input.namespace().clone();
        self.capture_query_with_at(
            (root, namespace),
            (input.query, input.transfer),
            (input.source_state, input.expires),
            limits,
            now,
            admit,
        )
    }

    fn capture_query_with_at(
        &self,
        (root, namespace): (PathBuf, SymbolNamespace),
        (query, transfer): (Option<HeldQuery>, Weak<()>),
        (source_state, expires): (Option<StagedSourceState>, Option<SystemTime>),
        limits: RetainedViewLimits,
        now: SystemTime,
        admit: impl FnOnce(&CapturedView) -> Result<bool, RiftError>,
    ) -> Result<Option<CapturedView>, RiftError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.expire(now);
        let limits = state
            .current_limits
            .map_or(limits, |current| RetainedViewLimits {
                views_max: limits.views_max.min(current.views_max),
                bytes_max: limits.bytes_max.min(current.bytes_max),
            });
        let id = self.next_key(&mut state)?;
        let expires_at = now
            .checked_add(VIEW_LIFETIME)
            .ok_or_else(|| invalid("view", "view expiry exceeds the clock bound"))?;
        let expires = expires.map_or(expires_at, |provider| expires_at.min(provider));
        let view = CapturedView {
            id: CapturedViewId::parse(&id)?,
            expires_at: chrono::DateTime::<chrono::Utc>::from(expires).to_rfc3339(),
        };
        let mut held = HeldView {
            root,
            namespace,
            view: view.clone(),
            expires,
            transfer,
            query,
            source_state,
            source_revision: None,
            used: state.next_use(),
        };
        // Include the same two map charges as State::retained_bytes. The stored
        // key is copied from the slice, without the format buffer's spare capacity.
        let alone = map_bytes(1)
            .saturating_add(rift_protocol::btree_material_bytes::<String, ()>(0))
            .saturating_add(held.bytes(id.len()));
        if alone > limits.bytes_max {
            if held
                .query
                .as_ref()
                .is_some_and(|query| !query.parts.is_empty())
            {
                return Err(retrieval_limit(limits.bytes_max));
            }
            refuse_view(&state, limits, alone);
            return Ok(None);
        }
        // Later pages follow the latest page 1 for the key, even when another
        // reader asks for more rows per page. Protect only that answer, and
        // leave the previous one protected if the new response fails.
        let previous = held.query.as_mut().and_then(|next| {
            let page_key = next.page_key()?;
            let (key, _) = state.views.iter().find(|(_, view)| {
                view.query
                    .as_ref()
                    .is_some_and(|old| old.keep_pages && old.page_key() == Some(page_key))
            })?;
            next.keep_pages = true;
            Some(key.clone())
        });
        let (released, fits) = Self::admit(&mut state, &id, held, limits);
        if !fits {
            // A transfer can still occupy a slot or the remaining bytes.
            state.remove(&id);
            refuse_view(&state, limits, alone);
            return Ok(None);
        }
        if released > 0 {
            rift_tracing::debug!(
                component = "server",
                released,
                rows = state.views.len(),
                views_max = limits.views_max,
                bytes_max = limits.bytes_max,
                "retained views released to admit a new view"
            );
        }
        match admit(&view) {
            Ok(true) => {}
            Ok(false) => {
                state.remove(&id);
                return Ok(None);
            }
            Err(error) => {
                state.remove(&id);
                return Err(error);
            }
        }
        if let Some(previous) = previous
            && let Some(old) = state
                .views
                .get_mut(&previous)
                .and_then(|held| held.query.as_mut())
        {
            old.keep_pages = false;
        }
        Ok(Some(view))
    }

    /// Retains encoded retrieval parts without building or retaining a symbol inventory.
    ///
    /// # Errors
    /// Returns the view-key failure or refusal of a page past the retained byte bound.
    pub fn capture_query_parts(
        &self,
        (root, namespace): (PathBuf, SymbolNamespace),
        key: Vec<u8>,
        parts: Vec<(u64, Vec<u8>)>,
        (source_state, expires): (Option<StagedSourceState>, Option<SystemTime>),
        limits: RetainedViewLimits,
    ) -> Result<CapturedView, RiftError> {
        let query = encoded_query_parts(key, parts);
        let view = self
            .capture_query_with_at(
                (root, namespace),
                (Some(query), Weak::new()),
                (source_state, expires),
                limits,
                SystemTime::now(),
                |_| Ok(true),
            )?
            .ok_or_else(|| retrieval_limit(limits.bytes_max))?;
        Ok(view)
    }

    /// Replaces the sent parts of a staged capture without taking another view slot.
    ///
    /// # Errors
    /// Refuses another root or owner, an expired view, or parts past the byte bound.
    pub fn replace_query_parts(
        &self,
        id: &CapturedViewId,
        (root, owner): (&Path, &SymbolNamespace),
        key: Vec<u8>,
        parts: Vec<(u64, Vec<u8>)>,
        limits: RetainedViewLimits,
    ) -> Result<Result<CapturedView, SymbolUnavailableReason>, RiftError> {
        let view = match self.captured_view_at(id, root, owner, SystemTime::now()) {
            Ok(view) => view,
            Err(reason) => return Ok(Err(reason)),
        };
        let query = encoded_query_parts(key, parts);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes_max = state.current_limits.map_or(limits.bytes_max, |current| {
            current.bytes_max.min(limits.bytes_max)
        });
        let Some(key_bytes) = state
            .views
            .get_key_value(id.as_str())
            .map(|(key, _)| key.capacity())
        else {
            return Ok(Err(SymbolUnavailableReason::ViewExpired));
        };
        let (before, after) = {
            let Some(held) = state
                .views
                .get_mut(id.as_str())
                .filter(|held| held.source_state.is_some())
            else {
                return Ok(Err(SymbolUnavailableReason::ViewExpired));
            };
            let before = held.bytes(0);
            let previous = held.query.replace(query);
            let after = held.bytes(0);
            if map_bytes(1).saturating_add(after).saturating_add(key_bytes) > bytes_max {
                held.query = previous;
                return Err(retrieval_limit(bytes_max));
            }
            (before, after)
        };
        state.held_bytes = state
            .held_bytes
            .saturating_sub(before)
            .saturating_add(after);
        while state.retained_bytes() > bytes_max
            && state.release_least_recent(|key, _| key != id.as_str())
        {}
        if state.retained_bytes() > bytes_max {
            state.release(id.as_str());
            return Err(retrieval_limit(bytes_max));
        }
        Ok(Ok(view))
    }

    /// Reads only the encoded part at `after` under the original retrieval key.
    ///
    /// # Errors
    /// Returns the view refusal, including a different query or part offset.
    pub fn query_part_in_view(
        &self,
        id: &CapturedViewId,
        root: &Path,
        owner: &SymbolNamespace,
        key: &[u8],
        after: u64,
    ) -> Result<QueryPart, SymbolUnavailableReason> {
        let view = self.captured_view_at(id, root, owner, SystemTime::now())?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let query = state
            .views
            .get(id.as_str())
            .and_then(|held| held.query.as_ref())
            .filter(|query| query.key == key)
            .ok_or(SymbolUnavailableReason::ViewContext)?;
        let position = query
            .parts
            .binary_search_by_key(&after, |(offset, _)| *offset)
            .map_err(|_| SymbolUnavailableReason::ViewContext)?;
        let range = query.parts[position].1.clone();
        Ok((view, Arc::clone(&query.bytes), range))
    }

    /// Reads the current answer and keeps it if the requested page size leaves more pages.
    #[must_use]
    pub fn query(&self, key: &[u8], max_results: u64) -> Option<(CapturedView, Arc<[u8]>)> {
        self.query_at(key, max_results, SystemTime::now())
    }

    /// Releases the view and its encoded parts after an error or cancellation.
    pub fn release(&self, id: &CapturedViewId) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release(id.as_str());
    }

    /// Releases encoded parts after their last response. A staged capture keeps the input stat records
    /// and first revision for the other services in the answer.
    pub fn finish_query_parts(&self, id: &CapturedViewId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(held) = state.views.get_mut(id.as_str()) else {
            return;
        };
        if held.source_state.is_none() {
            state.release(id.as_str());
            return;
        }
        let before = held.bytes(0);
        held.query = None;
        let after = held.bytes(0);
        state.held_bytes = state
            .held_bytes
            .saturating_sub(before)
            .saturating_add(after);
    }

    /// Takes the answer and its witnesses under the same lock. Eviction after
    /// this lookup does not affect a page already being decoded.
    #[must_use]
    pub fn query_with_witnesses<T: std::any::Any + Send + Sync>(
        &self,
        key: &[u8],
        max_results: u64,
    ) -> Option<QueryCapture<T>> {
        self.lookup_query(key, max_results, SystemTime::now())
    }

    fn query_at(
        &self,
        key: &[u8],
        max_results: u64,
        now: SystemTime,
    ) -> Option<(CapturedView, Arc<[u8]>)> {
        self.lookup_query::<()>(key, max_results, now)
            .map(|(view, bytes, _)| (view, bytes))
    }

    fn lookup_query<T: std::any::Any + Send + Sync>(
        &self,
        key: &[u8],
        max_results: u64,
        now: SystemTime,
    ) -> Option<QueryCapture<T>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.expire(now);
        let used = state.next_use();
        // The configured view bound caps this lookup at `retained_views` entries.
        // Looking up a superseded view by ID can make it more recent. A page
        // still belongs to the answer kept for this query.
        let held = state
            .views
            .values_mut()
            .filter(|held| held.query.as_ref().and_then(HeldQuery::page_key) == Some(key))
            .max_by_key(|held| {
                (
                    held.query.as_ref().is_some_and(|query| query.keep_pages),
                    held.used,
                )
            })?;
        held.used = used;
        let query = held.query.as_mut()?;
        query.keep_pages |= query.rows > max_results;
        let witnesses = query
            .witnesses
            .as_ref()
            .and_then(|held| Arc::clone(&held.value).downcast().ok());
        Some((held.view.clone(), Arc::clone(&query.bytes), witnesses))
    }

    /// Inserts `held` under `id`, releasing least recently used views past either bound.
    ///
    /// The new view fits alone. Discard old expiry keys too if necessary. Returns the released
    /// count and whether the view fits beside the views that a transfer still holds.
    fn admit(
        state: &mut State,
        id: &str,
        held: HeldView,
        limits: RetainedViewLimits,
    ) -> (usize, bool) {
        let mut released = 0;
        while state.views.len() >= limits.views_max {
            if !state.release_least_recent(|_, _| true) {
                return (released, false);
            }
            released += 1;
        }
        state.insert(id.to_owned(), held);
        while state.retained_bytes() > limits.bytes_max {
            if state.release_least_recent(|key, _| key != id) {
                released += 1;
            } else if let Some(key) = state.expired.pop_first() {
                state.held_bytes = state.held_bytes.saturating_sub(key.capacity());
            } else {
                return (released, false);
            }
        }
        (released, true)
    }

    fn next_key(&self, state: &mut State) -> Result<String, RiftError> {
        state.serial = state
            .serial
            .checked_add(1)
            .ok_or_else(|| invalid("view", "view key count exceeds its bound"))?;
        Ok(format!(
            "{}.{}",
            data_encoding::HEXLOWER.encode(&self.service_identity),
            state.serial
        ))
    }

    /// Returns the retained view selected by a complete service-issued key.
    ///
    /// The inner result carries an unavailable reason for expired views, changed
    /// contexts, or an index that is preparing. Success preserves the original expiry.
    ///
    /// # Errors
    /// Returns the registered read error when the view key is malformed or oversized.
    pub fn captured_view(
        &self,
        id: &str,
        root: &Path,
        owner: &SymbolNamespace,
    ) -> Result<Result<CapturedView, SymbolUnavailableReason>, RiftError> {
        let id = CapturedViewId::parse(id)?;
        Ok(self.captured_view_at(&id, root, owner, SystemTime::now()))
    }

    /// Returns the retained view `id` names as of `now`.
    ///
    /// # Errors
    /// Returns `view_expired` for a view that expired by `now`, `view_context` for an unknown
    /// view or another root or owner.
    pub fn captured_view_at(
        &self,
        id: &CapturedViewId,
        root: &Path,
        owner: &SymbolNamespace,
        now: SystemTime,
    ) -> Result<CapturedView, SymbolUnavailableReason> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.expire(now);
        let used = state.next_use();
        let Some(held) = state.views.get_mut(id.as_str()) else {
            return Err(if state.expired.contains(id.as_str()) {
                SymbolUnavailableReason::ViewExpired
            } else {
                SymbolUnavailableReason::ViewContext
            });
        };
        if held.root != root || held.namespace != *owner {
            return Err(SymbolUnavailableReason::ViewContext);
        }
        held.used = used;
        Ok(held.view.clone())
    }
}

fn refuse_view(state: &State, limits: RetainedViewLimits, view_bytes: usize) {
    rift_tracing::warn!(
        component = "server",
        rows = state.views.len(),
        views_max = limits.views_max,
        view_bytes,
        bytes_max = limits.bytes_max,
        "an answer exceeds server.limits.memory"
    );
}

fn retrieval_limit(bytes_max: usize) -> RiftError {
    errors::server::read_invalid().field("query").violation(format!("the retrieval page exceeds the byte bound on retained views ({bytes_max} bytes from server.limits.memory). Use fewer results or narrower path filters")).error()
}

fn encoded_query_parts(key: Vec<u8>, parts: Vec<(u64, Vec<u8>)>) -> HeldQuery {
    let mut bytes = Vec::new();
    let mut ranges = Vec::with_capacity(parts.len());
    for (after, part) in parts {
        let start = bytes.len();
        bytes.extend_from_slice(&part);
        ranges.push((after, start..bytes.len()));
    }
    HeldQuery {
        key,
        bytes: Arc::from(bytes),
        rows: 0,
        keep_pages: !ranges.is_empty(),
        parts: ranges,
        witnesses: None,
    }
}

fn invalid(field: &'static str, violation: &'static str) -> RiftError {
    errors::server::read_invalid()
        .field(field)
        .violation(violation)
        .error()
}

/// Writes every contribution before deciding whether the address guarantees a row.
fn project_symbol_address(
    reads: &ReadService,
    id: &SymbolAddress,
    revision: &rift_search::sparql::RevisionIri,
    scan: Option<&rift_search::sparql::SymbolScan<'_>>,
    dataset: &mut rift_search::sparql::GraphDatasetBuilder,
) -> Result<bool, RiftError> {
    let catalog = symbol_contributions(reads, id)?;
    project_catalog(id, &catalog, revision, scan, dataset)
}

fn project_catalog(
    id: &SymbolAddress,
    catalog: &rift_provider::SymbolCandidateCatalog,
    revision: &rift_search::sparql::RevisionIri,
    scan: Option<&rift_search::sparql::SymbolScan<'_>>,
    dataset: &mut rift_search::sparql::GraphDatasetBuilder,
) -> Result<bool, RiftError> {
    use rift_search::sparql::{GraphFact, SymbolNode};
    let first = catalog.contributions().next();
    let mut sole = true;
    let mut unconditional = false;
    let mut proven = first.is_some() && scan.is_some();
    // A Rust field and method can be present at once. Selecting one for a
    // source read does not make the other disappear from a name search.
    let field_and_method = ShippedLanguage::of(&id.language()) == Some(ShippedLanguage::Rust)
        && catalog
            .contributions()
            .any(|row| row.symbol().kind.0 == "field_declaration")
        && catalog
            .contributions()
            .any(|row| row.symbol().kind.0 == "function");
    for contribution in catalog.contributions() {
        let candidate =
            rift_protocol::occurrence::OccurrenceCandidate::from(contribution.identity());
        let facts = contribution.symbol();
        sole &= first.is_some_and(|row| row.identity() == contribution.identity());
        unconditional |= candidate.binding.is_empty();
        proven = proven
            && scan.is_some_and(|scan| {
                scan.matches(&facts.name, &facts.kind.0, &contribution.source().language)
            });
        let details = GraphFact::SymbolDetails {
            address: SymbolNode::Established(contribution.identity().owner()),
            name: &facts.name,
            kind: &facts.kind.0,
            language: &contribution.source().language,
            revision,
        };
        if field_and_method && candidate.binding.is_empty() {
            dataset.insert(details)?;
        } else {
            dataset.insert_under(BTreeSet::from([candidate]), |dataset| {
                dataset.insert(details)
            })?;
        }
    }
    // As in the dataset's candidate settlement, an address with several choices
    // can disappear if every choice requires resolver facts. Count each address
    // at most once and only when every remaining choice satisfies the pattern.
    Ok(proven && (sole || unconditional))
}

fn selected_modules<'view>(
    index: &'view rift_index::WorkspaceIndex,
    selection: rift_search::sparql::SymbolSelection<'view>,
    check: impl FnMut() -> Result<(), RiftError> + 'view,
) -> Box<dyn Iterator<Item = Result<SymbolAddress, RiftError>> + 'view> {
    let Some(names) = selected_names(selection) else {
        return Box::new(index.undeclared_file_modules(check));
    };
    let language = selected_language(selection);
    Box::new(names.into_iter().flat_map(move |name| {
        index
            .undeclared_file_modules_named(name)
            .into_iter()
            .filter(move |module| {
                language.is_none_or(|value| module.language().identity_segment() == value)
            })
            .map(Ok)
    }))
}

/// The established objects `selection` can name, for [`matches_symbol`] to compare. One
/// without a declaration that matches is not assembled.
fn selected_objects<'view>(
    index: &'view rift_index::WorkspaceSymbolView,
    selection: rift_search::sparql::SymbolSelection<'view>,
) -> impl Iterator<
    Item = (
        &'view SymbolAddress,
        Result<&'view rift_index::ReadableSymbol, RiftError>,
    ),
> {
    use rift_search::sparql::SymbolNode;
    let select = move |id: &SymbolAddress, facts: &rift_core::PortableSymbolFacts| {
        matches_symbol(selection, SymbolNode::Established(id), facts.name())
    };
    let language = selected_language(selection);
    let objects: Box<dyn Iterator<Item = _> + 'view> = match selected_names(selection) {
        Some(names) => Box::new(index.objects_matching_names(&names, language, select)),
        None => Box::new(index.objects_matching(select)),
    };
    objects
}

/// A record can combine declarations in different languages. The blank node
/// states the language of its assembled facts alone.
fn selected_unestablished<'view>(
    index: &'view rift_index::WorkspaceSymbolView,
    selection: rift_search::sparql::SymbolSelection<'view>,
) -> impl Iterator<Item = Result<rift_index::ReadableSymbol, RiftError>> + 'view {
    let names = selected_names(selection);
    let language = selected_language(selection);
    index
        .unestablished_declarations(names.as_deref(), language)
        .filter(move |symbol| match symbol {
            Ok(symbol) => {
                language.is_none_or(|value| symbol.facts().language().identity_segment() == value)
            }
            Err(_) => true,
        })
}

fn selected_language(selection: rift_search::sparql::SymbolSelection<'_>) -> Option<&str> {
    match selection {
        rift_search::sparql::SymbolSelection::NamedIn(_, language) => Some(language),
        _ => None,
    }
}

fn selected_names(selection: rift_search::sparql::SymbolSelection<'_>) -> Option<Vec<&str>> {
    use rift_search::sparql::SymbolSelection;
    match selection {
        SymbolSelection::Named(name) => Some(vec![name]),
        SymbolSelection::AnyNamed(names) | SymbolSelection::NamedIn(names, _) => {
            Some(names.iter().map(String::as_str).collect())
        }
        _ => None,
    }
}

/// Whether `selection` asks for the symbol at `address`, of which one declaration states `name`.
///
/// A file module also has the name of its file, which none of its declarations has to state:
/// another file can add to the module under the name it imports it by.
fn matches_symbol(
    selection: rift_search::sparql::SymbolSelection<'_>,
    address: rift_search::sparql::SymbolNode<'_>,
    name: &str,
) -> bool {
    use rift_search::sparql::{SymbolNode, SymbolSelection};
    #[cfg(test)]
    tests::VISITED.set(tests::VISITED.get() + 1);
    let named = |carries: &dyn Fn(&str) -> bool| {
        carries(name)
            || matches!(address, SymbolNode::Established(id)
                if !id.as_str().contains('#') && carries(&id.path().specifier()))
    };
    match selection {
        SymbolSelection::All => true,
        SymbolSelection::Named(selected) => named(&|name| name == selected),
        SymbolSelection::AnyNamed(selected) | SymbolSelection::NamedIn(selected, _) => {
            named(&|name| selected.contains(name))
        }
        SymbolSelection::Identified(selected) => {
            matches!(address, SymbolNode::Established(id) if selected == id.as_str())
        }
        SymbolSelection::AnyIdentified(selected) => {
            matches!(address, SymbolNode::Established(id) if selected.contains(id.as_str()))
        }
    }
}

/// Cargo establishes the crate after parsing. It owns the root file's syntax
/// outside the parsed declarations, as in package placement.
fn attach_crate_syntax(
    id: &SymbolAddress,
    range: &rift_protocol::read::TextRange,
    read: &mut rift_protocol::source_bytes::SourceRead,
) -> Result<(), RiftError> {
    if ShippedLanguage::of(&id.language()) == Some(ShippedLanguage::Rust)
        && id.path().declarations().is_empty()
        && id.path().module().len() == 1
        && let Some(elements) = read.syntax.as_mut()
    {
        elements.retain(|element| element.contribution.is_none());
        for element in elements {
            element.contribution = Some(element.unit.with_range(range.clone())?);
            if element.index == 0 {
                element.range = range.clone();
            }
        }
    }
    Ok(())
}

fn check_graph_projection(
    cancellation: &rift_search::sparql::QueryCancellation,
    deadline: std::time::Instant,
) -> Result<(), RiftError> {
    if cancellation.is_cancelled() || std::time::Instant::now() >= deadline {
        return errors::search::query_cancelled().fail();
    }
    Ok(())
}

impl ReadService {
    /// Captures immutable search, source, graph and documentation material without history.
    ///
    /// # Errors
    /// Returns the original captured index or read failure.
    pub fn local_search_view_input(&self) -> Result<LocalSymbolViewInput, RiftError> {
        let (index, metadata) = self.local_view_material()?;
        Ok(local_view_input(
            index,
            metadata,
            Arc::clone(&self.blank_names),
        ))
    }

    fn local_view_material(
        &self,
    ) -> Result<(Arc<rift_index::WorkspaceSymbolView>, Vec<u8>), RiftError> {
        let index = self.index.symbol_view()?;
        let metadata = serde_json::to_vec(&CapturedMetadata {
            revision: self.served_revision()?,
            warnings: self.warnings(),
        })
        .map_err(|error| material_error("capture read metadata", &error))?;
        Ok((index, metadata))
    }
}

fn material_error(operation: &str, error: &impl std::fmt::Display) -> RiftError {
    errors::server::read_unavailable()
        .operation(operation)
        .detail(error.to_string())
        .error()
}

fn local_view_input(
    index: Arc<rift_index::WorkspaceSymbolView>,
    metadata: Vec<u8>,
    blank_names: Arc<BlankNames>,
) -> LocalSymbolViewInput {
    LocalSymbolViewInput {
        material: LocalSymbolMaterial {
            index,
            blank_names,
            metadata,
        },
        transfer: Weak::new(),
        query: None,
        expires: None,
        source_state: None,
    }
}

#[cfg(test)]
mod tests;
