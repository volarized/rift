mod blocks;
mod positions;

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use rift_core::{
    Contribution, ContributionKey, ProviderId, ProviderRevision, ProviderSymbolId, SourceRevision,
    SourceUnitId, TreeRevision,
};

pub(crate) use blocks::SourcePart;
use blocks::{Blocks, Rows, SharedSource};
pub use blocks::{SourceBindings, SourceBlock};
use rift_error::{RiftError, errors};

/// Default provider count bound for one publication set.
pub const PROVIDERS_MAX_DEFAULT: usize = 64;
/// Default Contribution count bound for one provider publication.
pub const CONTRIBUTIONS_PER_PROVIDER_MAX_DEFAULT: usize = 100_000;
/// Default Contribution count bound across one publication set.
pub const CONTRIBUTIONS_TOTAL_MAX_DEFAULT: usize = 500_000;

/// Bounds applied while provider publications are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationLimits {
    providers: usize,
    contributions_per_provider: usize,
    contributions_total: usize,
}

impl PublicationLimits {
    /// Constructs non-zero publication bounds.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when any bound is zero.
    pub fn new(
        providers_max: usize,
        contributions_per_provider_max: usize,
        contributions_total_max: usize,
    ) -> Result<Self, RiftError> {
        if [
            providers_max,
            contributions_per_provider_max,
            contributions_total_max,
        ]
        .contains(&0)
        {
            return errors::provider::publication_zero_limit()
                .field("limits")
                .fail();
        }
        Ok(Self {
            providers: providers_max,
            contributions_per_provider: contributions_per_provider_max,
            contributions_total: contributions_total_max,
        })
    }

    /// Returns provider count bound.
    #[must_use]
    pub const fn providers_max(self) -> usize {
        self.providers
    }

    /// Returns per-provider Contribution count bound.
    #[must_use]
    pub const fn contributions_per_provider_max(self) -> usize {
        self.contributions_per_provider
    }

    /// Returns total Contribution count bound.
    #[must_use]
    pub const fn contributions_total_max(self) -> usize {
        self.contributions_total
    }
}

impl Default for PublicationLimits {
    fn default() -> Self {
        Self {
            providers: PROVIDERS_MAX_DEFAULT,
            contributions_per_provider: CONTRIBUTIONS_PER_PROVIDER_MAX_DEFAULT,
            contributions_total: CONTRIBUTIONS_TOTAL_MAX_DEFAULT,
        }
    }
}

type CarriedPositions<'a> = (&'a ProviderPublication, &'a [(Range<usize>, usize)]);

/// One provider's immutable Contribution publication.
#[derive(Debug)]
pub struct ProviderPublication {
    provider: ProviderId,
    revision: ProviderRevision,
    contributions: Rows,
    positions: positions::Positions,
}

impl ProviderPublication {
    /// Validates and constructs one provider publication.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a bound, mismatched key, or duplicate provider symbol.
    pub fn new(
        provider: ProviderId,
        revision: ProviderRevision,
        contributions: Vec<Contribution>,
        limits: PublicationLimits,
    ) -> Result<Self, RiftError> {
        if contributions.len() > limits.contributions_per_provider {
            return errors::provider::publication_provider_contribution_limit()
                .field("contributions")
                .fail();
        }
        let contributions = Rows::Dense(contributions.into_boxed_slice());
        let positions = validate_keys(&provider, revision, &contributions)?;
        Ok(Self {
            provider,
            revision,
            contributions,
            positions,
        })
    }

    /// Builds with a prior ordinal index when ordered ranges carry identical symbol keys.
    /// Each pair identifies a prior row range and its starting ordinal in the new rows.
    /// Unusable ranges take the ordinary checked construction path.
    ///
    /// # Errors
    /// Returns the same publication bounds and key failures as [`Self::new`].
    pub fn new_reusing(
        provider: ProviderId,
        revision: ProviderRevision,
        contributions: Vec<Contribution>,
        limits: PublicationLimits,
        held: &Self,
        carries: &[(std::ops::Range<usize>, usize)],
    ) -> Result<Self, RiftError> {
        Self::from_rows(
            provider,
            revision,
            Rows::Dense(contributions.into_boxed_slice()),
            limits,
            Some((held, carries)),
        )
    }

    /// Publishes checked source blocks in their admitted order.
    ///
    /// # Errors
    /// Returns source, provider, key uniqueness, and capacity errors.
    pub fn from_source_blocks(
        provider: ProviderId,
        scope: (ProviderRevision, SourceRevision, TreeRevision),
        blocks: Vec<SourceBlock>,
        limits: PublicationLimits,
        held: Option<CarriedPositions<'_>>,
    ) -> Result<Self, RiftError> {
        let blocks = Blocks::new(
            &provider,
            scope,
            blocks,
            limits.contributions_per_provider_max(),
        )?;
        Self::from_rows(provider, scope.0, Rows::Captured(blocks), limits, held)
    }

    fn from_rows(
        provider: ProviderId,
        revision: ProviderRevision,
        contributions: Rows,
        limits: PublicationLimits,
        held: Option<CarriedPositions<'_>>,
    ) -> Result<Self, RiftError> {
        if contributions.len() > limits.contributions_per_provider {
            return errors::provider::publication_provider_contribution_limit()
                .field("contributions")
                .fail();
        }
        let reused = held.and_then(|(held, carries)| {
            positions::Positions::reuse(held, &provider, revision, &contributions, carries)
        });
        let positions = match reused {
            Some(positions) => positions,
            None => validate_keys(&provider, revision, &contributions)?,
        };
        Ok(Self {
            provider,
            revision,
            contributions,
            positions,
        })
    }

    /// Borrows source material from the exact previous provider scope. The caller establishes
    /// that the source and its full placement still agree before requesting a new revision.
    #[must_use]
    pub fn carry_source(
        &self,
        range: Range<usize>,
        unit: &SourceUnitId,
        previous: (SourceRevision, TreeRevision),
        next: (ProviderRevision, SourceRevision, TreeRevision),
    ) -> Option<SourceBlock> {
        self.contributions.extract(
            range,
            &self.provider,
            unit,
            (self.revision, previous.0, previous.1),
            next,
        )
    }

    pub(crate) fn len(&self) -> usize {
        self.contributions.len()
    }
    pub(crate) fn at(&self, i: usize) -> Option<&Contribution> {
        self.contributions.at(i)
    }
    pub(crate) fn template(&self, i: usize) -> Option<&Contribution> {
        self.contributions.chunk(i)?.first()
    }
    /// The revision-independent keys and physical bindings of one whole admitted source block.
    #[must_use]
    pub fn source_bindings(
        &self,
        range: Range<usize>,
        unit: &SourceUnitId,
    ) -> Option<SourceBindings<'_>> {
        self.contributions.source_bindings(range, unit)
    }

    pub(crate) fn source_parts(&self) -> Option<impl Iterator<Item = SourcePart<'_>>> {
        self.contributions.source_parts()
    }

    pub(crate) fn shared_source<'a>(
        &'a self,
        i: usize,
        other: &Self,
        j: usize,
    ) -> Option<SharedSource<'a>> {
        self.contributions.shared(i, &other.contributions, j)
    }
    pub(crate) fn exact_sources(&self, scope: (SourceRevision, TreeRevision)) -> bool {
        self.contributions.exact(scope)
    }
    pub(crate) fn relations(&self) -> impl Iterator<Item = &Contribution> {
        let (dense, blocks) = match &self.contributions {
            Rows::Dense(rows) => (Some(rows.as_ref()), None),
            Rows::Captured(blocks) => (None, Some(blocks)),
        };
        dense
            .into_iter()
            .flatten()
            .chain(blocks.into_iter().flat_map(Blocks::relation_templates))
    }
    pub(crate) fn rows(&self) -> impl Iterator<Item = &Contribution> {
        self.contributions.iter_current()
    }
    pub(crate) fn current_key(&self, row: &Contribution) -> ContributionKey {
        let reference = row.key().reference();
        ContributionKey::new(
            reference.provider().clone(),
            self.revision,
            reference.symbol().clone(),
        )
    }

    /// Returns provider identity.
    #[must_use]
    pub const fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Returns publication revision.
    #[must_use]
    pub const fn revision(&self) -> ProviderRevision {
        self.revision
    }

    pub(crate) fn ordinal(&self, symbol: &ProviderSymbolId) -> Option<usize> {
        self.positions.get(symbol)
    }

    /// Number of carried rows materialized under this revision by a point or slice read.
    #[must_use]
    pub fn rebound_source_rows(&self) -> usize {
        self.contributions.rebound_rows()
    }

    /// Returns immutable Contributions in provider order.
    #[must_use]
    pub fn contributions(&self) -> &[Contribution] {
        self.contributions.current()
    }
}

fn validate_keys(
    provider: &ProviderId,
    revision: ProviderRevision,
    contributions: &Rows,
) -> Result<positions::Positions, RiftError> {
    let mut positions = BTreeMap::new();
    let mut key_bytes = 0usize;
    for (position, contribution) in contributions.templates(0..contributions.len()).enumerate() {
        let key = contribution.key();
        if key.reference().provider() != provider {
            return errors::provider::publication_provider_mismatch()
                .field("contribution.provider")
                .fail();
        }
        if matches!(contributions, Rows::Dense(_)) && key.publication() != revision {
            return errors::provider::publication_revision_mismatch()
                .field("contribution.publication")
                .fail();
        }
        key_bytes = key_bytes.saturating_add(positions::key_bytes(key.reference().symbol()));
        if positions
            .insert(key.reference().symbol().clone(), position)
            .is_some()
        {
            return errors::provider::publication_duplicate_symbol()
                .field("contribution.provider_symbol")
                .fail();
        }
    }
    Ok(positions::Positions::full(positions, key_bytes))
}

/// One immutable set of captured provider publications.
#[derive(Debug)]
pub struct PublicationSet {
    limits: PublicationLimits,
    publications: BTreeMap<ProviderId, Arc<ProviderPublication>>,
    contribution_count: usize,
}

impl PublicationSet {
    /// Constructs an empty publication set.
    #[must_use]
    pub const fn empty(limits: PublicationLimits) -> Self {
        Self {
            limits,
            publications: BTreeMap::new(),
            contribution_count: 0,
        }
    }

    /// Returns another set with one provider publication replaced.
    ///
    /// Existing provider publications remain shared with the old set.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when provider or total Contribution bound is crossed.
    pub fn replaced(&self, publication: ProviderPublication) -> Result<Self, RiftError> {
        let replacing = self.publications.contains_key(publication.provider());
        if !replacing && self.publications.len() >= self.limits.providers {
            return errors::provider::publication_provider_limit()
                .field("providers")
                .fail();
        }
        let old_count = self
            .publications
            .get(publication.provider())
            .map_or(0, |current| current.contributions.len());
        let without_old = self
            .contribution_count
            .checked_sub(old_count)
            .ok_or_else(|| {
                errors::provider::publication_contribution_limit()
                    .field("contributions")
                    .error()
            })?;
        let next_count = without_old
            .checked_add(publication.contributions.len())
            .ok_or_else(|| {
                errors::provider::publication_contribution_limit()
                    .field("contributions")
                    .error()
            })?;
        if next_count > self.limits.contributions_total {
            return errors::provider::publication_contribution_limit()
                .field("contributions")
                .fail();
        }
        let mut publications = self.publications.clone();
        publications.insert(publication.provider.clone(), Arc::new(publication));
        Ok(Self {
            limits: self.limits,
            publications,
            contribution_count: next_count,
        })
    }

    /// Returns provider publication.
    #[must_use]
    pub fn provider(&self, provider: &ProviderId) -> Option<&ProviderPublication> {
        self.publications.get(provider).map(Arc::as_ref)
    }

    /// Resolves a key in the provider publication that admitted it.
    pub(crate) fn contribution(&self, key: &ContributionKey) -> Option<&Contribution> {
        let reference = key.reference();
        let publication = self.provider(reference.provider())?;
        if publication.revision != key.publication() {
            return None;
        }
        let position = publication.positions.get(reference.symbol())?;
        publication.at(position)
    }

    /// Returns publications in provider identity order.
    pub fn publications(&self) -> impl ExactSizeIterator<Item = &ProviderPublication> {
        self.publications.values().map(Arc::as_ref)
    }

    /// Returns provider count.
    #[must_use]
    pub fn provider_count(&self) -> usize {
        self.publications.len()
    }

    /// Returns total Contribution count.
    #[must_use]
    pub const fn contribution_count(&self) -> usize {
        self.contribution_count
    }
}

/// Atomically published provider Contribution sets.
#[derive(Debug)]
pub struct PublicationStore {
    current: RwLock<Arc<PublicationSet>>,
}

impl PublicationStore {
    /// Constructs store over an empty publication set.
    #[must_use]
    pub fn new(limits: PublicationLimits) -> Self {
        Self {
            current: RwLock::new(Arc::new(PublicationSet::empty(limits))),
        }
    }

    /// Captures one immutable publication set.
    #[must_use]
    pub fn snapshot(&self) -> Arc<PublicationSet> {
        Arc::clone(&read_current(&self.current))
    }

    /// Atomically replaces one provider publication and returns new set.
    ///
    /// A reader retaining an earlier snapshot continues to read that complete set.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when new set crosses a configured bound.
    pub fn replace(
        &self,
        publication: ProviderPublication,
    ) -> Result<Arc<PublicationSet>, RiftError> {
        let mut current = write_current(&self.current);
        let next = Arc::new(current.replaced(publication)?);
        *current = Arc::clone(&next);
        Ok(next)
    }
}

fn read_current(lock: &RwLock<Arc<PublicationSet>>) -> RwLockReadGuard<'_, Arc<PublicationSet>> {
    match lock.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn write_current(lock: &RwLock<Arc<PublicationSet>>) -> RwLockWriteGuard<'_, Arc<PublicationSet>> {
    match lock.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

impl get_size2::GetSize for ProviderPublication {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes: usize = 0;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.provider, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = self.contributions.retained(tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (positions, tracker) = self.positions.retained(tracker);
        (bytes.saturating_add(positions), tracker)
    }
}

impl get_size2::GetSize for PublicationSet {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes =
            rift_protocol::btree_material_bytes::<ProviderId, Arc<ProviderPublication>>(
                self.publications.len(),
            )
            .saturating_add(
                self.publications
                    .len()
                    .saturating_mul(2 * std::mem::size_of::<usize>()),
            );
        let (field, next) = rift_protocol::retained_map_material(
            &self.publications,
            tracker,
            |publication, tracker| {
                rift_protocol::retained_arc_material(
                    publication,
                    tracker,
                    get_size2::GetSize::get_heap_size_with_tracker,
                )
            },
        );
        bytes = bytes.saturating_add(field);
        tracker = next;
        (bytes, tracker)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, ExactKind, Language,
        PortableSymbolFacts, ProviderId, ProviderRevision, ProviderSymbolId, SourceApplicability,
        SourceKind,
    };

    use super::{ProviderPublication, PublicationLimits, PublicationStore};

    fn provider(value: &str) -> ProviderId {
        ProviderId::new(value).expect("provider")
    }

    fn revision(value: u64) -> ProviderRevision {
        ProviderRevision::new(value).expect("revision")
    }

    fn contribution(provider_id: &str, revision_id: u64, symbol: &str) -> Contribution {
        Contribution::builder(
            ContributionKey::new(
                provider(provider_id),
                revision(revision_id),
                ProviderSymbolId::new(symbol).expect("provider symbol"),
            ),
            SourceApplicability::Independent,
            PortableSymbolFacts::new(
                Language {
                    name: "rust".to_owned(),
                    dialect: None,
                },
                symbol,
                symbol,
                ExactKind("struct".to_owned()),
            ),
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
        )
        .build()
        .expect("contribution")
    }

    #[test]
    fn publication_refuses_duplicate_provider_symbols() {
        let error = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![
                contribution("syntax", 1, "Beacon"),
                contribution("syntax", 1, "Beacon"),
            ],
            PublicationLimits::default(),
        )
        .expect_err("duplicate provider symbol");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_duplicate_symbol"
        );
    }

    #[test]
    fn publication_limits_keys_and_accessors_are_enforced() {
        let error = PublicationLimits::new(0, 1, 1).expect_err("zero limit");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_zero_limit"
        );
        assert_eq!(error.context().next().map(|(key, _)| key), Some("field"));
        assert!(error.to_string().contains("limits"));

        let limits = PublicationLimits::new(1, 1, 2).expect("limits");
        assert_eq!(limits.providers_max(), 1);
        assert_eq!(limits.contributions_per_provider_max(), 1);
        assert_eq!(limits.contributions_total_max(), 2);

        let publication = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("syntax", 1, "Beacon")],
            limits,
        )
        .expect("publication");
        assert_eq!(publication.provider(), &provider("syntax"));
        assert_eq!(publication.revision(), revision(1));
        assert_eq!(publication.contributions().len(), 1);

        let error = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![
                contribution("syntax", 1, "Beacon"),
                contribution("syntax", 1, "Other"),
            ],
            limits,
        )
        .expect_err("provider contribution bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_provider_contribution_limit"
        );

        let error = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("docs", 1, "Beacon")],
            limits,
        )
        .expect_err("provider mismatch");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_provider_mismatch"
        );

        let error = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("syntax", 2, "Beacon")],
            limits,
        )
        .expect_err("revision mismatch");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_revision_mismatch"
        );
    }

    #[test]
    fn publication_set_exposes_order_and_enforces_provider_bound() {
        let limits = PublicationLimits::new(1, 1, 2).expect("limits");
        let store = PublicationStore::new(limits);
        let empty = store.snapshot();
        assert_eq!(empty.provider_count(), 0);
        assert_eq!(empty.publications().count(), 0);
        assert!(empty.provider(&provider("syntax")).is_none());

        let publication = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("syntax", 1, "Beacon")],
            limits,
        )
        .expect("publication");
        let current = store.replace(publication).expect("replacement");
        assert_eq!(current.provider_count(), 1);
        assert_eq!(current.publications().count(), 1);

        let second = ProviderPublication::new(
            provider("docs"),
            revision(1),
            vec![contribution("docs", 1, "Other")],
            limits,
        )
        .expect("second publication");
        let error = store.replace(second).expect_err("provider bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_provider_limit"
        );
    }

    #[test]
    fn poisoned_publication_lock_recovers_current_value() {
        let limits = PublicationLimits::default();
        let initial = Arc::new(super::PublicationSet::empty(limits));
        let lock = Arc::new(RwLock::new(initial));
        let poisoned = Arc::clone(&lock);
        std::thread::spawn(move || {
            let _guard = poisoned.write().expect("write");
            panic!("poison publication lock");
        })
        .join()
        .expect_err("thread panic");
        assert_eq!(super::read_current(&lock).provider_count(), 0);
        *super::write_current(&lock) = Arc::new(super::PublicationSet::empty(limits));
        assert_eq!(super::read_current(&lock).contribution_count(), 0);
    }

    #[test]
    fn store_replaces_one_provider_without_changing_retained_snapshot() {
        let store = PublicationStore::new(PublicationLimits::default());
        let first = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("syntax", 1, "Beacon")],
            PublicationLimits::default(),
        )
        .expect("first publication");
        let first_snapshot = store.replace(first).expect("first replacement");
        let second = ProviderPublication::new(
            provider("syntax"),
            revision(2),
            vec![contribution("syntax", 2, "Other")],
            PublicationLimits::default(),
        )
        .expect("second publication");
        let second_snapshot = store.replace(second).expect("second replacement");

        assert_eq!(
            first_snapshot
                .provider(&provider("syntax"))
                .map(ProviderPublication::revision),
            Some(revision(1))
        );
        assert_eq!(
            second_snapshot
                .provider(&provider("syntax"))
                .map(ProviderPublication::revision),
            Some(revision(2))
        );
        assert_eq!(store.snapshot().contribution_count(), 1);
    }

    #[test]
    fn total_contribution_bound_counts_replacement_delta() {
        let limits = PublicationLimits::new(2, 2, 2).expect("limits");
        let store = PublicationStore::new(limits);
        let syntax = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("syntax", 1, "A")],
            limits,
        )
        .expect("syntax");
        store.replace(syntax).expect("syntax replacement");
        let docs = ProviderPublication::new(
            provider("docs"),
            revision(1),
            vec![contribution("docs", 1, "B")],
            limits,
        )
        .expect("docs");
        store.replace(docs).expect("docs replacement");
        let replacement = ProviderPublication::new(
            provider("syntax"),
            revision(2),
            vec![
                contribution("syntax", 2, "A"),
                contribution("syntax", 2, "C"),
            ],
            limits,
        )
        .expect("replacement");
        let error = store
            .replace(replacement)
            .expect_err("replacement must cross total bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_contribution_limit"
        );
        assert_eq!(store.snapshot().contribution_count(), 2);
    }

    #[test]
    fn positions_are_charged_once_across_shared_publications() {
        use get_size2::{GetSize, StandardTracker};

        let limits = PublicationLimits::default();
        for count in [8, 80] {
            let rows = (0..count)
                .map(|position| contribution("syntax", 1, &format!("item{position}")))
                .collect();
            let mut publication =
                ProviderPublication::new(provider("syntax"), revision(1), rows, limits)
                    .expect("valid publication");
            let charged = publication
                .get_heap_size_with_tracker(StandardTracker::new())
                .0;
            let positions = std::mem::replace(
                &mut publication.positions,
                super::positions::Positions::full(std::collections::BTreeMap::new(), 0),
            );
            let without = publication
                .get_heap_size_with_tracker(StandardTracker::new())
                .0;
            assert_eq!(
                charged - without,
                rift_protocol::btree_material_bytes::<ProviderSymbolId, usize>(count)
                    - rift_protocol::btree_material_bytes::<ProviderSymbolId, usize>(0)
            );
            publication.positions = positions;
            let first = super::PublicationSet::empty(limits)
                .replaced(publication)
                .expect("first set");
            let docs = ProviderPublication::new(provider("docs"), revision(2), Vec::new(), limits)
                .expect("second provider");
            let second = first.replaced(docs).expect("second set");

            let shared_key = provider("syntax");
            let first_owner = &first.publications[&shared_key];
            let second_owner = &second.publications[&shared_key];
            assert!(Arc::ptr_eq(first_owner, second_owner));
            let (_, seen) = first.get_heap_size_with_tracker(StandardTracker::new());
            assert_eq!(
                rift_protocol::retained_arc_material(
                    second_owner,
                    seen,
                    GetSize::get_heap_size_with_tracker,
                )
                .0,
                0
            );
        }
    }

    #[test]
    fn retained_publication_and_graph_refuse_unmeasured_signature_material() {
        use get_size2::GetSize;
        use rift_core::{IndexRevision, SourceRevision, TreeRevision};
        use rift_protocol::read::{ExtensionKey, ExtensionValue, Extensions, Signature};

        let language = Language {
            name: "rust".to_owned(),
            dialect: None,
        };
        let signature = Signature {
            display: "pub fn kept()".to_owned(),
            links: Vec::new(),
            language: language.clone(),
            receiver: None,
            parameters: Vec::new(),
            returns: Vec::new(),
            type_parameters: Vec::new(),
            throws: Vec::new(),
            effects: Vec::new(),
            extensions: Extensions(std::collections::BTreeMap::from([(
                ExtensionKey("example.org.fact".to_owned()),
                ExtensionValue {
                    version: 1,
                    data: serde_json::json!({"held": "value"}),
                },
            )])),
        };
        let facts =
            PortableSymbolFacts::new(language, "kept", "kept", ExactKind("function".to_owned()))
                .signatures(vec![signature]);
        let contribution = Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                revision(1),
                ProviderSymbolId::new("kept").expect("key"),
            ),
            SourceApplicability::Independent,
            facts,
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
        )
        .build()
        .expect("admitted facts");
        assert_eq!(contribution.get_size(), usize::MAX);
        let limits = PublicationLimits::default();
        let publication =
            ProviderPublication::new(provider("syntax"), revision(1), vec![contribution], limits)
                .expect("publication");
        assert_eq!(publication.get_size(), usize::MAX);
        let publications = Arc::new(
            super::PublicationSet::empty(limits)
                .replaced(publication)
                .expect("set"),
        );
        assert_eq!(publications.get_heap_size(), usize::MAX);
        let graph = crate::Normalizer::normalize(
            IndexRevision::new(1).expect("revision"),
            SourceRevision::new(1).expect("source"),
            TreeRevision::new(1).expect("tree"),
            &publications,
            None,
        )
        .expect("normalized graph");
        assert_eq!(graph.get_size(), usize::MAX);
        assert_eq!(
            graph.records().len(),
            1,
            "unmeasured material does not discard facts"
        );
    }

    #[test]
    fn retained_publication_measures_compacted_nonempty_json_material() {
        use get_size2::GetSize;
        use rift_protocol::read::{ExtensionKey, ExtensionValue, Extensions};

        let namespaced = Extensions(std::collections::BTreeMap::from([(
            ExtensionKey("example.org.fact".to_owned()),
            ExtensionValue {
                version: 1,
                data: serde_json::json!({"first": {"nested": ["held", 1]}, "last": true}),
            },
        )]));
        let contribution = Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                revision(1),
                ProviderSymbolId::new("kept").expect("key"),
            ),
            SourceApplicability::Independent,
            PortableSymbolFacts::new(
                Language {
                    name: "rust".to_owned(),
                    dialect: None,
                },
                "kept",
                "kept",
                ExactKind("struct".to_owned()),
            ),
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
        )
        .namespaced(namespaced.clone())
        .build()
        .expect("compacted contribution");
        assert_eq!(contribution.namespaced(), &namespaced);
        assert_ne!(contribution.get_size(), usize::MAX);
        assert_ne!(contribution.clone().get_size(), usize::MAX);
        let limits = PublicationLimits::default();
        let publication =
            ProviderPublication::new(provider("syntax"), revision(1), vec![contribution], limits)
                .expect("publication");
        let set = super::PublicationSet::empty(limits)
            .replaced(publication)
            .expect("set");
        assert_ne!(set.get_size(), usize::MAX);
        assert!(
            !set.publications().next().expect("provider").contributions()[0]
                .namespaced()
                .is_empty()
        );
    }
}
