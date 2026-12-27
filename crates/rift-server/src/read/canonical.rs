use rift_protocol::language::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::symbol_read::{CapturedView, CapturedViewId, SymbolUnavailableReason};

use super::ReadService;

const VIEW_LIFETIME: Duration = Duration::from_mins(15);
// Released and expired keys stay recognizable up to the largest accepted view count,
// `QUERY_RETAINED_VIEWS_MAX`, so a later read of one answers `view_expired` rather than
// `view_context`. A test pins the two.
const RELEASED_KEYS_MAX: usize = 4096;

/// Count and material bounds on the views one store retains.
///
/// Captures and publications release least recently used views when they exceed a bound.
/// A capture whose own additional material exceeds `bytes_max` is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetainedViewLimits {
    views_max: usize,
    bytes_max: usize,
}

impl RetainedViewLimits {
    /// Bounds a store to `views_max` views holding at most `bytes_max` material together.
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

    /// Most material the views hold beyond the current publication.
    #[must_use]
    pub fn bytes_max(&self) -> usize {
        self.bytes_max
    }
}

impl From<&rift_protocol::query::QueryConfiguration> for RetainedViewLimits {
    /// Reads the accepted `[search.query]` bounds; a bound past this platform's address
    /// space saturates, since no allocation can reach it.
    fn from(configuration: &rift_protocol::query::QueryConfiguration) -> Self {
        let views_max = usize::try_from(configuration.retained_views)
            .unwrap_or(usize::MAX)
            .max(1);
        let bytes_max = usize::try_from(configuration.retained_size.bytes()).unwrap_or(usize::MAX);
        Self::new(views_max, bytes_max)
    }
}

/// One immutable publication and its measured retained material.
#[derive(Debug)]
pub struct LocalSymbolViewInput {
    material: Arc<LocalSymbolMaterial>,
    /// Owning material charge, including retained source, facts and admitted caches.
    retained_bytes: usize,
    query: Option<HeldQuery>,
    expires: Option<SystemTime>,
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

    /// Projects selected symbols and their complete commit timelines.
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
        use rift_search::sparql::SymbolNode;

        if self.project_symbols(reads, selection, dataset, cancellation, deadline)?
            == InventoryCoverage::Partial
        {
            return errors::server::search_coverage_unavailable()
                .operation("graph history acquisition")
                .fail();
        }
        for symbol in self.material.index.unestablished_objects() {
            check_graph_projection(cancellation, deadline)?;
            let selected = match selection {
                rift_search::sparql::SymbolSelection::All => true,
                rift_search::sparql::SymbolSelection::Named(name) => symbol?.facts().name() == name,
                rift_search::sparql::SymbolSelection::Identified(_) => false,
            };
            if selected {
                return errors::server::search_coverage_unavailable()
                    .operation("graph history identity acquisition")
                    .fail();
            }
        }
        let mut timelines = reads.symbol_timelines()?;
        // A commit made after the caller's wait leaves the timelines without their start.
        if reads.revision.is_none()
            && let Some(stored) = reads.stored_history()
        {
            stored.require_ready(&stored.connect()?, reads.index().root())?;
        }
        for (identity, symbol) in self.material.index.objects() {
            check_graph_projection(cancellation, deadline)?;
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
            let history = timelines.symbol_timeline(&bindings, id)?;
            dataset.insert_history(&history)?;
        }
        check_graph_projection(cancellation, deadline)
    }

    /// Attaches encoded query material to the existing view and byte bounds.
    ///
    /// The view expires no later than `expires` when supplied.
    #[must_use]
    pub fn with_query(
        mut self,
        key: impl Into<Vec<u8>>,
        bytes: Vec<u8>,
        expires: Option<SystemTime>,
    ) -> Self {
        self.query = Some(HeldQuery {
            key: key.into(),
            bytes: Arc::from(bytes),
        });
        self.expires = expires;
        self
    }

    /// Retains source bytes from the same request's admitted file selection.
    ///
    /// # Errors
    /// Refuses a different root, owner or captured file identity.
    pub fn with_sources(self, sources: &rift_index::WorkspaceIndex) -> Result<Self, RiftError> {
        Ok(Self {
            query: self.query,
            expires: self.expires,
            ..local_view_input(
                Arc::new(self.material.index.with_sources(sources)?),
                self.material.metadata.to_vec(),
            )
        })
    }

    /// Returns the warnings retained by this immutable input.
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
            query: self.query,
            expires: self.expires,
            ..local_view_input(Arc::clone(&self.material.index), metadata)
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
        let start = usize::try_from(source.range.start).ok()?;
        let end = usize::try_from(source.range.end).ok()?;
        self.material.index.file(&path)?.source().get(start..end)
    }

    /// Collects every canonical declaration with a source name for an engine read.
    ///
    /// # Errors
    /// Refuses incomplete source coverage.
    pub fn semantic_seeds(&self) -> Result<Vec<rift_protocol::read::SymbolAddress>, RiftError> {
        let index = &self.material.index;
        if !index.objects_complete() {
            return errors::server::search_coverage_unavailable()
                .operation("local semantic inventory")
                .fail();
        }
        let mut seeds = Vec::new();
        for (id, object) in index.objects() {
            let object = object?;
            // A Python file module has no source name token for an engine request.
            // Its declaration remains in the captured symbol inventory.
            let facts = object.facts();
            if ShippedLanguage::of(facts.language()) == Some(ShippedLanguage::Python)
                && facts.kind().0 == "module"
            {
                continue;
            }
            seeds.push(id.clone());
        }
        Ok(seeds)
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
        let coverage = if index.objects_complete() {
            InventoryCoverage::Complete
        } else {
            InventoryCoverage::Partial
        };
        let mut seeds = Vec::new();
        for (id, object) in index.objects() {
            object?;
            seeds.push(SymbolAddress::parse(id.as_str())?);
        }
        Ok((seeds, coverage))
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
        for (address, symbol) in index.objects() {
            let symbol = symbol?;
            let name = symbol.facts().name();
            let mut carries = names.contains(name);
            // The declarations at one address share the name it ends in. A module can also be
            // named by its specifier, and an address that ends in another name than its
            // symbol, such as `default`, can hold declarations of several names. So can the
            // address of a JavaScript value that a declaration file types under another name.
            if !carries && !address.as_str().contains('#') {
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
        for symbol in index.unestablished_objects() {
            if names.contains(symbol?.facts().name()) {
                return Ok(None);
            }
        }
        Ok(Some(found))
    }

    /// Projects captured symbol facts for a query whose algebra requires only symbols.
    ///
    /// An identified symbol answers exactly or refuses: its absence is a claim only complete
    /// coverage of its language makes. A named or whole inventory projects every captured
    /// object and reports [`InventoryCoverage::Partial`] when some selected source is left
    /// out of the index.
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
        use rift_search::sparql::{GraphFact, RevisionIri, SymbolNode, SymbolSelection};

        let metadata: CapturedMetadata = serde_json::from_slice(&self.material.metadata)
            .map_err(|error| material_error("decode captured metadata", &error))?;
        let revision = RevisionIri::of(&metadata.revision)?;
        let index = &self.material.index;
        let check = || check_graph_projection(cancellation, deadline);
        let mut write = |symbol: &rift_index::ReadableSymbol, address: SymbolNode<'_>| {
            let facts = symbol.facts();
            if !matches_symbol(selection, address, facts.name()) {
                return Ok(());
            }
            if let SymbolNode::Established(id) = address {
                for contribution in symbol_contributions(reads, id)?.contributions() {
                    let candidate = rift_protocol::occurrence::OccurrenceCandidate::from(
                        contribution.identity(),
                    );
                    let facts = contribution.symbol();
                    dataset.insert_under(BTreeSet::from([candidate]), |dataset| {
                        dataset.insert(GraphFact::SymbolDetails {
                            address: SymbolNode::Established(contribution.identity().owner()),
                            name: &facts.name,
                            kind: &facts.kind.0,
                            language: &contribution.source().language,
                            revision: &revision,
                        })
                    })?;
                }
                return Ok(());
            }
            dataset.insert(GraphFact::SymbolDetails {
                address,
                name: facts.name(),
                kind: &facts.kind().0,
                language: facts.language(),
                revision: &revision,
            })
        };

        if let SymbolSelection::Identified(selected) = selection {
            let identity = rift_protocol::identity::SymbolAddress::parse(selected)?;
            if let Some(symbol) = index.object_by_identity(&identity)? {
                write(&symbol, SymbolNode::Established(&identity))?;
            } else if !index.exact_coverage_complete(&identity) {
                return errors::server::search_coverage_unavailable()
                    .operation("graph symbol acquisition")
                    .fail();
            }
            check()?;
            return Ok(InventoryCoverage::Complete);
        }
        let coverage = if index.objects_complete() {
            InventoryCoverage::Complete
        } else {
            InventoryCoverage::Partial
        };
        for (identity, symbol) in index.objects() {
            check()?;
            write(symbol?, SymbolNode::Established(identity))?;
        }
        for symbol in index.unestablished_objects() {
            check()?;
            let symbol = symbol?;
            let contribution = symbol.assembled().contributions().first().ok_or_else(|| {
                errors::server::search_coverage_unavailable()
                    .operation("graph query acquisition")
                    .error()
            })?;
            write(&symbol, SymbolNode::Unestablished(contribution.reference()))?;
        }
        check()?;
        Ok(coverage)
    }

    /// Projects the source syntax of each contribution of the selected canonical symbols, read
    /// once per file from the bytes the served publication holds, with the coverage [`Self::project_symbols`]
    /// reports for the selected symbols.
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
    ) -> Result<InventoryCoverage, RiftError> {
        use rift_protocol::identity::SourceTarget;
        use rift_protocol::occurrence::OccurrenceCandidate;
        use rift_protocol::read::TextRange;
        use rift_search::sparql::{RevisionIri, SyntaxLocation};

        let coverage =
            self.project_symbols(reads, selection.symbols, dataset, cancellation, deadline)?;
        let revision = RevisionIri::of(&reads.served_revision()?)?;
        let context = reads.local_context()?;
        let mut files = BTreeMap::<
            rift_core::ProjectPath,
            Vec<(&SymbolAddress, TextRange, OccurrenceCandidate)>,
        >::new();
        let symbols = self.syntax_symbols(selection.symbols)?;
        for id in &symbols {
            let catalog = symbol_contributions(reads, id)?;
            if !catalog.is_complete() {
                if catalog.contributions().next().is_none() {
                    return Err(super::symbol::incomplete_analysis("source syntax", id));
                }
                rift_tracing::warn!(
                    component = "server",
                    operation = "source syntax",
                    fqdn = id.as_str(),
                    "declarations of this language lack identity, so other candidates may exist"
                );
            }
            for contribution in catalog.contributions() {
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
            for ((id, range, candidate), read) in contributions
                .iter()
                .zip(reads.publication_sources(path, ranges)?)
            {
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
        Ok(coverage)
    }

    /// The established symbols a syntax projection reads: the identified symbol by direct
    /// lookup, or every captured symbol a name or whole inventory selects.
    fn syntax_symbols(
        &self,
        selection: rift_search::sparql::SymbolSelection<'_>,
    ) -> Result<Vec<SymbolAddress>, RiftError> {
        use rift_search::sparql::{SymbolNode, SymbolSelection};
        let index = &self.material.index;
        if let SymbolSelection::Identified(selected) = selection {
            let identity = SymbolAddress::parse(selected)?;
            return Ok(vec![identity]);
        }
        let mut selected = Vec::new();
        for (id, symbol) in index.objects() {
            if matches_symbol(
                selection,
                SymbolNode::Established(id),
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

#[derive(Debug)]
struct LocalSymbolMaterial {
    index: Arc<rift_index::WorkspaceSymbolView>,
    metadata: Arc<[u8]>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CapturedMetadata {
    revision: rift_protocol::revision::Revision,
    warnings: Vec<rift_protocol::read::ReadWarning>,
}

#[derive(Debug, Clone)]
struct HeldQuery {
    key: Vec<u8>,
    bytes: Arc<[u8]>,
}

#[derive(Debug, Clone)]
struct HeldView {
    material: Arc<LocalSymbolMaterial>,
    retained_bytes: usize,
    view: CapturedView,
    expires: SystemTime,
    query: Option<HeldQuery>,
    /// Position of the last capture or read of this view in the store's use order.
    used: u64,
}

#[derive(Debug, Default)]
struct State {
    views: BTreeMap<String, HeldView>,
    expired: BTreeSet<String>,
    serial: u64,
    uses: u64,
    current: Weak<ReadService>,
    current_limits: Option<RetainedViewLimits>,
    /// Snapshots of committed source that answers in progress read.
    source_states: Vec<SourceStateCharge>,
}

/// A snapshot of committed source, charged while an answer holds it.
#[derive(Debug)]
struct SourceStateCharge {
    reads: Weak<ReadService>,
    /// Bytes of its source text, the charge until a read builds the measured symbol view.
    source_bytes: usize,
}

impl State {
    /// Material of the snapshots that answers in progress hold beyond the retained views.
    fn source_state_bytes(&mut self) -> usize {
        self.source_states
            .retain(|state| state.reads.strong_count() > 0);
        self.source_states
            .iter()
            .filter_map(|state| Some((state.reads.upgrade()?, state.source_bytes)))
            .map(
                |(reads, source_bytes)| match reads.index().cached_symbol_view() {
                    Some(view)
                        if self
                            .views
                            .values()
                            .any(|held| Arc::ptr_eq(&held.material.index, view)) =>
                    {
                        0
                    }
                    Some(view) => view.retained_material_bytes(),
                    None => source_bytes,
                },
            )
            .fold(0, usize::saturating_add)
    }

    /// Releases least recently used views until the rest fits `bytes_max` together with the
    /// snapshots that answers in progress hold.
    fn release_to_fit(&mut self, bytes_max: usize) {
        let bytes_max = bytes_max.saturating_sub(self.source_state_bytes());
        let (_, settled) = self.release_measured(None, bytes_max);
        if !settled {
            while self.exceeds(bytes_max) && self.release_least_recent(None) {}
        }
    }

    fn expire(&mut self, now: SystemTime) {
        let expired: Vec<_> = self
            .views
            .iter()
            .filter(|(_, held)| now >= held.expires)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.views.remove(&key);
            self.expired.insert(key);
        }
        self.bound_released_keys();
    }

    fn bound_released_keys(&mut self) {
        while self.expired.len() > RELEASED_KEYS_MAX {
            self.expired.pop_first();
        }
    }

    /// Advances the use order; the counter saturates, which only ties the newest uses.
    fn next_use(&mut self) -> u64 {
        self.uses = self.uses.saturating_add(1);
        self.uses
    }

    /// Releases the least recently used view other than `kept`, answering whether one was.
    ///
    /// One call scans every retained view once, at most `views_max` entries.
    fn release_least_recent(&mut self, kept: Option<&str>) -> bool {
        let Some(key) = self
            .views
            .iter()
            .filter(|(key, _)| Some(key.as_str()) != kept)
            .min_by_key(|(_, held)| held.used)
            .map(|(key, _)| key.clone())
        else {
            return false;
        };
        self.views.remove(&key);
        self.expired.insert(key);
        self.bound_released_keys();
        true
    }

    /// Material one view charges when it is the only one retained.
    fn single_view_bytes(&self, key: &str, held: &HeldView, bytes_max: usize) -> usize {
        let mut alone = Self {
            current: Weak::clone(&self.current),
            ..Self::default()
        };
        alone.views.insert(key.to_owned(), held.clone());
        alone.admitted_material_bytes(bytes_max)
    }

    fn exceeds(&self, bytes_max: usize) -> bool {
        let bytes = self.admitted_material_bytes(bytes_max);
        bytes == usize::MAX || bytes > bytes_max
    }

    fn material_bytes(&self) -> usize {
        self.material_bytes_with_shared_indexes(false)
    }

    fn admitted_material_bytes(&self, bytes_max: usize) -> usize {
        let cached = self.material_bytes();
        if self.current.strong_count() == 0 && cached != usize::MAX && cached > bytes_max {
            self.material_bytes_with_shared_indexes(true)
        } else {
            cached
        }
    }

    fn material_bytes_with_shared_indexes(&self, shared: bool) -> usize {
        let (publication, charged) = self.published_allocations();
        self.held_bytes(shared || publication.is_some(), charged)
    }

    fn held_bytes(&self, shared: bool, mut charged: get_size2::StandardTracker) -> usize {
        let mut total = self.store_bytes(self.views.len());
        for (key, held) in &self.views {
            let (bytes, next) = Self::view_bytes(key.capacity(), held, shared, charged);
            charged = next;
            total = total.saturating_add(bytes);
        }
        total
    }

    /// Counts each distinct retired index at its cached standalone size. Distinct indexes
    /// can share allocations, so this can prove a fit but cannot decide a release.
    fn cached_upper_bytes(&self, current: &ReadService) -> usize {
        use get_size2::GetSizeTracker;
        let mut charged = get_size2::StandardTracker::default();
        if let Some(view) = current.index().cached_symbol_view() {
            charged.track(Arc::as_ptr(view));
        }
        self.held_bytes(false, charged)
    }

    /// Starts an exact shared measure with the allocations the current publication owns.
    /// Keeps that publication alive for the duration of the measure.
    fn published_allocations(&self) -> (Option<Arc<ReadService>>, get_size2::StandardTracker) {
        use get_size2::GetSizeTracker;

        let mut indexes = self.views.values().map(|held| &held.material.index);
        let mut charged = get_size2::StandardTracker::default();
        let Some((first, current)) = indexes.next().zip(self.current.upgrade()) else {
            return (None, charged);
        };
        let index = current.index();
        if let Some(view) = index.cached_symbol_view()
            && Arc::ptr_eq(first, view)
            && indexes.all(|held| Arc::ptr_eq(held, view))
        {
            charged.track(Arc::as_ptr(view));
        } else {
            #[cfg(test)]
            tests::PUBLICATION_WALKS.set(tests::PUBLICATION_WALKS.get() + 1);
            charged = index.retained_view_baseline();
        }
        (Some(current), charged)
    }

    /// Material the store itself charges while it holds `views` views: the two maps and
    /// the released keys.
    fn store_bytes(&self, views: usize) -> usize {
        let maps = rift_protocol::btree_material_bytes::<String, HeldView>(views).saturating_add(
            rift_protocol::btree_material_bytes::<String, ()>(self.expired.len()),
        );
        self.expired
            .iter()
            .fold(maps, |bytes, key| bytes.saturating_add(key.capacity()))
    }

    /// Material one view adds to the views `charged` has seen. With `shared`, an index
    /// is measured against every allocation already charged; without, by its own cached
    /// charge.
    fn view_bytes(
        key_bytes: usize,
        held: &HeldView,
        shared: bool,
        mut charged: get_size2::StandardTracker,
    ) -> (usize, get_size2::StandardTracker) {
        use get_size2::{GetSize, GetSizeTracker};
        let mut total = key_bytes
            .saturating_add(std::mem::size_of::<HeldView>())
            .saturating_add(held.view.id.get_heap_size())
            .saturating_add(held.view.expires_at.capacity());
        if let Some(query) = &held.query {
            total = total
                .saturating_add(query.key.capacity())
                .saturating_add(query.bytes.len())
                .saturating_add(2 * std::mem::size_of::<usize>());
        }
        if charged.track(Arc::as_ptr(&held.material.index)) {
            let bytes = if shared {
                let (bytes, next) = held.material.index.as_ref().get_size_with_tracker(charged);
                charged = next;
                bytes
            } else {
                held.material.index.retained_material_bytes()
            };
            total = total
                .saturating_add(bytes)
                .saturating_add(2 * std::mem::size_of::<usize>());
        }
        if charged.track(Arc::as_ptr(&held.material)) {
            total = total.saturating_add(held.retained_bytes);
        }
        (total, charged)
    }

    /// Releases the least recently used views other than `kept` that the shared measure
    /// shows cannot stay under `bytes_max`, answering how many it released and whether
    /// the measure it took settles that the views left fit.
    ///
    /// A finite cached upper bound can prove every view fits. A larger bound needs a
    /// shared measure before it can release a view.
    /// The shared measure runs most recently used view first. Each view adds what the views
    /// before it do not already hold, so the views that fit are a prefix of that order
    /// and the rest are the least recently used. Measuring stops at the first view that
    /// passes the bound. Measuring every remaining view again after each release answered
    /// the same and walked each retained index once per release.
    ///
    /// The views left after the releases are the ones measured to fit, so their material
    /// is known; the releases changed only the released keys the store charges. The
    /// measure settles when that sum fits, with no second walk.
    fn release_measured(&mut self, kept: Option<&str>, bytes_max: usize) -> (usize, bool) {
        if let Some(current) = self.current.upgrade() {
            let upper = self.cached_upper_bytes(&current);
            let fits = upper != usize::MAX && upper <= bytes_max;
            if kept.is_none() {
                rift_tracing::debug!(
                    component = "server",
                    rows = self.views.len(),
                    upper_bytes = upper,
                    bytes_max,
                    exact = !fits,
                    "checking retained views at publication"
                );
            }
            if fits {
                return (0, true);
            }
        } else {
            let cached = self.material_bytes();
            if cached == usize::MAX || cached <= bytes_max {
                return (0, false);
            }
        }
        let mut order = self.views.iter().collect::<Vec<_>>();
        order.sort_by_key(|(key, held)| (Some(key.as_str()) != kept, std::cmp::Reverse(held.used)));
        let (_publication, mut charged) = self.published_allocations();
        let mut views_bytes = 0_usize;
        let mut fits = 0_usize;
        let mut fit_bytes = 0_usize;
        for (position, (key, held)) in order.iter().enumerate() {
            let (bytes, next) = Self::view_bytes(key.capacity(), held, true, charged);
            charged = next;
            views_bytes = views_bytes.saturating_add(bytes);
            let total = self.store_bytes(position + 1).saturating_add(views_bytes);
            if (position > 0 || kept.is_none()) && (total == usize::MAX || total > bytes_max) {
                break;
            }
            fits = position + 1;
            fit_bytes = views_bytes;
        }
        let released = self.views.len() - fits.max(usize::from(kept.is_some()));
        for _ in 0..released {
            self.release_least_recent(kept);
        }
        // With nothing released the measure is the one `exceeds` takes. A release grows
        // the released keys by a few bytes: the views left are charged what the walk
        // measured for them, and the store is charged again with the keys it now holds.
        // Only when those few bytes pass the bound does the caller measure once more.
        let left = self.store_bytes(self.views.len()).saturating_add(fit_bytes);
        (released, left != usize::MAX && left <= bytes_max)
    }
}

/// Retains exact local read authority and continuations under count, byte and expiry bounds.
///
/// A capture past the count or byte bound releases the least recently used views; a later
/// read of a released view answers `view_expired`, and a later query page evaluates again.
#[derive(Debug)]
pub struct LocalSymbolViews {
    service_identity: [u8; 32],
    state: Mutex<State>,
}

impl LocalSymbolViews {
    /// Creates a service-local authority store; each capture states its own bounds.
    #[must_use]
    pub fn new(service_identity: [u8; 32]) -> Self {
        Self {
            service_identity,
            state: Mutex::new(State::default()),
        }
    }

    /// Sets the current publication and charges the material this store now retains.
    ///
    /// The store keeps only a weak reference to the publication. A newly retired view
    /// may exceed the retained bound, so publication can release older views even when
    /// no request has captured a new one.
    pub fn publish_current(&self, reads: &Arc<ReadService>, limits: Option<RetainedViewLimits>) {
        self.publish_current_at(reads, limits, SystemTime::now());
    }

    fn publish_current_at(
        &self,
        reads: &Arc<ReadService>,
        limits: Option<RetainedViewLimits>,
        now: SystemTime,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let publication = Arc::downgrade(reads);
        let limits = limits.or(state.current_limits);
        if Weak::ptr_eq(&state.current, &publication) && limits == state.current_limits {
            return;
        }
        state.current = publication;
        state.current_limits = limits;
        if let Some(limits) = limits {
            state.expire(now);
            while state.views.len() > limits.views_max && state.release_least_recent(None) {}
            rift_tracing::traced!(
                component = "server",
                operation = "retained_views.publish",
                {
                    state.release_to_fit(limits.bytes_max);
                }
            );
        }
    }

    /// Charges a snapshot of committed source to the retained bound while an answer holds
    /// it: least recently used views make room for it. The snapshot itself is not refused,
    /// because the answer in progress reads it.
    pub fn charge_source_state(&self, reads: &Arc<ReadService>) {
        let source_bytes = reads.index().files().map(|file| file.source().len()).sum();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.source_states.push(SourceStateCharge {
            reads: Arc::downgrade(reads),
            source_bytes,
        });
        if let Some(limits) = state.current_limits {
            state.release_to_fit(limits.bytes_max);
        }
    }

    /// Captures one exact publication under `limits`, releasing least recently used views.
    ///
    /// Refuses a capture whose own additional material passes the configured bound before
    /// releasing existing views.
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
    /// The callback runs after material admission while the store is locked. It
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
        let retained_bytes = input.retained_bytes;
        let index_bytes = input.material.index.retained_material_bytes();
        if retained_bytes == 0 {
            refuse_material(&state, limits, retained_bytes, index_bytes, 0);
            return Ok(None);
        }
        let id = self.next_key(&mut state)?;
        let expires = now
            .checked_add(VIEW_LIFETIME)
            .ok_or_else(|| invalid("view", "view expiry exceeds the clock bound"))?;
        let expires = input
            .expires
            .map_or(expires, |provider| expires.min(provider));
        let view = CapturedView {
            id: CapturedViewId::parse(&id)?,
            expires_at: chrono::DateTime::<chrono::Utc>::from(expires).to_rfc3339(),
        };
        let held = HeldView {
            material: input.material,
            retained_bytes,
            view: view.clone(),
            expires,
            query: input.query,
            used: state.next_use(),
        };
        let alone = state.single_view_bytes(&id, &held, limits.bytes_max);
        if alone == usize::MAX || alone > limits.bytes_max {
            refuse_material(&state, limits, retained_bytes, index_bytes, alone);
            return Ok(None);
        }
        let (released, fits) = Self::admit_material(&mut state, &id, held, limits);
        if !fits {
            // Every other view is released; the released keys alone push past the bound.
            state.views.remove(&id);
            refuse_material(&state, limits, retained_bytes, index_bytes, alone);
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
                state.views.remove(&id);
                return Ok(None);
            }
            Err(error) => {
                state.views.remove(&id);
                return Err(error);
            }
        }
        Ok(Some(view))
    }

    /// Reads encoded query material while its original view remains retained.
    #[must_use]
    pub fn query(&self, key: &[u8]) -> Option<(CapturedView, Arc<[u8]>)> {
        self.query_at(key, SystemTime::now())
    }

    fn query_at(&self, key: &[u8], now: SystemTime) -> Option<(CapturedView, Arc<[u8]>)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.expire(now);
        let used = state.next_use();
        // The configured view bound caps this lookup at `retained_views` entries.
        state.views.values_mut().find_map(|held| {
            let query = held.query.as_ref()?;
            let selected = query.key == key;
            selected.then(|| {
                held.used = used;
                (held.view.clone(), Arc::clone(&query.bytes))
            })
        })
    }

    /// Inserts `held` under `id`, releasing least recently used views past either bound.
    ///
    /// Returns the released count and whether the result fits the bound. At most every
    /// previous view is released, so the loops run at most `views_max` times.
    fn admit_material(
        state: &mut State,
        id: &str,
        held: HeldView,
        limits: RetainedViewLimits,
    ) -> (usize, bool) {
        let mut released = 0;
        while state.views.len() >= limits.views_max && state.release_least_recent(None) {
            released += 1;
        }
        state.views.insert(id.to_owned(), held);
        let bytes_max = limits.bytes_max.saturating_sub(state.source_state_bytes());
        let (measured, settled) = state.release_measured(Some(id), bytes_max);
        released += measured;
        if settled {
            return (released, true);
        }
        while state.exceeds(bytes_max) {
            if !state.release_least_recent(Some(id)) {
                // The snapshots answers in progress hold release other views, but refuse none:
                // a view that fits alone is kept beside them.
                return (released, !state.exceeds(limits.bytes_max));
            }
            released += 1;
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
        self.held_view_at(id, root, owner, now)
            .map(|held| held.view)
    }

    fn held_view_at(
        &self,
        id: &CapturedViewId,
        root: &Path,
        owner: &SymbolNamespace,
        now: SystemTime,
    ) -> Result<HeldView, SymbolUnavailableReason> {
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
        if held.material.index.root() != root || held.material.index.namespace() != owner {
            return Err(SymbolUnavailableReason::ViewContext);
        }
        held.used = used;
        Ok(held.clone())
    }
}

fn refuse_material(
    state: &State,
    limits: RetainedViewLimits,
    incoming_bytes: usize,
    index_bytes: usize,
    view_bytes: usize,
) {
    rift_tracing::warn!(
        component = "server",
        rows = state.views.len(),
        views_max = limits.views_max,
        view_bytes,
        incoming_bytes,
        index_bytes,
        bytes_max = limits.bytes_max,
        "retained read material exceeds the byte bound"
    );
}

fn invalid(field: &'static str, violation: &'static str) -> RiftError {
    errors::server::read_invalid()
        .field(field)
        .violation(violation)
        .error()
}

fn matches_symbol(
    selection: rift_search::sparql::SymbolSelection<'_>,
    address: rift_search::sparql::SymbolNode<'_>,
    name: &str,
) -> bool {
    use rift_search::sparql::{SymbolNode, SymbolSelection};
    match selection {
        SymbolSelection::All => true,
        SymbolSelection::Named(selected) => selected == name,
        SymbolSelection::Identified(selected) => {
            matches!(address, SymbolNode::Established(id) if selected == id.as_str())
        }
    }
}

fn check_graph_projection(
    cancellation: &rift_search::sparql::QueryCancellation,
    deadline: std::time::Instant,
) -> Result<(), RiftError> {
    if cancellation.is_cancelled() {
        return errors::search::query_cancelled().fail();
    }
    if std::time::Instant::now() >= deadline {
        return errors::search::query_deadline_exceeded()
            .timeout_ms(
                u64::try_from(rift_search::sparql::EVALUATION_TIMEOUT.as_millis())
                    .unwrap_or(u64::MAX),
            )
            .fail();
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
        Ok(local_view_input(index, metadata))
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
) -> LocalSymbolViewInput {
    let material = Arc::new(LocalSymbolMaterial {
        index,
        metadata: Arc::from(metadata),
    });
    let retained_bytes = std::mem::size_of::<LocalSymbolMaterial>()
        .saturating_add(4 * std::mem::size_of::<usize>())
        .saturating_add(material.metadata.len());
    LocalSymbolViewInput {
        material,
        retained_bytes,
        query: None,
        expires: None,
    }
}

#[cfg(test)]
mod tests;
