mod blocks;
mod positions;

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use rift_core::{
    Contribution, ContributionKey, ProviderId, ProviderRevision, ProviderSymbolId, SourceRevision,
    SourceUnitId, TreeRevision,
};

pub(crate) use blocks::SourcePart;
use blocks::{Blocks, Rows, SharedSource};
pub use blocks::{SourceBindings, SourceBlock};
use rift_error::{RiftError, errors};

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
    /// Returns [`RiftError`] for a mismatched key or duplicate provider symbol.
    pub fn new(
        provider: ProviderId,
        revision: ProviderRevision,
        contributions: Vec<Contribution>,
    ) -> Result<Self, RiftError> {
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
    /// Returns the same key failures as [`Self::new`].
    pub fn new_reusing(
        provider: ProviderId,
        revision: ProviderRevision,
        contributions: Vec<Contribution>,
        held: &Self,
        carries: &[(std::ops::Range<usize>, usize)],
    ) -> Result<Self, RiftError> {
        Self::from_rows(
            provider,
            revision,
            Rows::Dense(contributions.into_boxed_slice()),
            Some((held, carries)),
        )
    }

    /// Publishes checked source blocks in their admitted order.
    ///
    /// # Errors
    /// Returns source, provider, and key uniqueness errors.
    pub fn from_source_blocks(
        provider: ProviderId,
        scope: (ProviderRevision, SourceRevision, TreeRevision),
        blocks: Vec<SourceBlock>,
        held: Option<CarriedPositions<'_>>,
    ) -> Result<Self, RiftError> {
        let blocks = Blocks::new(&provider, scope, blocks)?;
        Self::from_rows(provider, scope.0, Rows::Captured(blocks), held)
    }

    fn from_rows(
        provider: ProviderId,
        revision: ProviderRevision,
        contributions: Rows,
        held: Option<CarriedPositions<'_>>,
    ) -> Result<Self, RiftError> {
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

    /// The provider's stored key. A directory can share its text without
    /// materializing the contribution under the current revision.
    #[must_use]
    pub fn symbol_key(&self, symbol: &ProviderSymbolId) -> Option<&ProviderSymbolId> {
        let contribution = self.template(self.ordinal(symbol)?)?;
        Some(contribution.key().reference().symbol())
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
    publications: BTreeMap<ProviderId, Arc<ProviderPublication>>,
    contribution_count: usize,
}

impl PublicationSet {
    /// Constructs an empty publication set.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            publications: BTreeMap::new(),
            contribution_count: 0,
        }
    }

    /// Returns another set with one provider publication replaced.
    ///
    /// Existing provider publications remain shared with the old set.
    #[must_use]
    pub fn replaced(&self, publication: ProviderPublication) -> Self {
        let old_count = self
            .publications
            .get(publication.provider())
            .map_or(0, |current| current.contributions.len());
        let contribution_count =
            self.contribution_count - old_count + publication.contributions.len();
        let mut publications = self.publications.clone();
        publications.insert(publication.provider.clone(), Arc::new(publication));
        Self {
            publications,
            contribution_count,
        }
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
    use std::sync::Arc;

    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, ExactKind, Language,
        PortableSymbolFacts, ProviderId, ProviderRevision, ProviderSymbolId, SourceApplicability,
        SourceKind,
    };

    use super::{ProviderPublication, PublicationSet};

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
        )
        .expect_err("duplicate provider symbol");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_duplicate_symbol"
        );
    }

    #[test]
    fn publication_keys_and_accessors_are_enforced() {
        let publication = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("syntax", 1, "Beacon")],
        )
        .expect("publication");
        assert_eq!(publication.provider(), &provider("syntax"));
        assert_eq!(publication.revision(), revision(1));
        assert_eq!(publication.contributions().len(), 1);

        let error = ProviderPublication::new(
            provider("syntax"),
            revision(1),
            vec![contribution("docs", 1, "Beacon")],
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
        )
        .expect_err("revision mismatch");
        assert_eq!(
            error.slug().as_str(),
            "rift.provider.publication_revision_mismatch"
        );
    }

    #[test]
    fn replacing_one_provider_keeps_the_earlier_set_and_counts_the_delta() {
        let first = PublicationSet::empty().replaced(
            ProviderPublication::new(
                provider("syntax"),
                revision(1),
                vec![contribution("syntax", 1, "Beacon")],
            )
            .expect("first publication"),
        );
        let second = first.replaced(
            ProviderPublication::new(
                provider("syntax"),
                revision(2),
                vec![
                    contribution("syntax", 2, "Beacon"),
                    contribution("syntax", 2, "Other"),
                ],
            )
            .expect("second publication"),
        );

        assert_eq!(
            first
                .provider(&provider("syntax"))
                .map(ProviderPublication::revision),
            Some(revision(1))
        );
        assert_eq!(
            second
                .provider(&provider("syntax"))
                .map(ProviderPublication::revision),
            Some(revision(2))
        );
        assert_eq!(second.provider_count(), 1);
        assert_eq!(second.contribution_count(), 2);
    }

    #[test]
    fn positions_are_charged_once_across_shared_publications() {
        use get_size2::{GetSize, StandardTracker};

        for count in [8, 80] {
            let rows = (0..count)
                .map(|position| contribution("syntax", 1, &format!("item{position}")))
                .collect();
            let mut publication = ProviderPublication::new(provider("syntax"), revision(1), rows)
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
            let first = PublicationSet::empty().replaced(publication);
            let docs = ProviderPublication::new(provider("docs"), revision(2), Vec::new())
                .expect("second provider");
            let second = first.replaced(docs);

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
        let publication =
            ProviderPublication::new(provider("syntax"), revision(1), vec![contribution])
                .expect("publication");
        assert_eq!(publication.get_size(), usize::MAX);
        let publications = Arc::new(PublicationSet::empty().replaced(publication));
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
        let publication =
            ProviderPublication::new(provider("syntax"), revision(1), vec![contribution])
                .expect("publication");
        let set = PublicationSet::empty().replaced(publication);
        assert_ne!(set.get_size(), usize::MAX);
        assert!(
            !set.publications().next().expect("provider").contributions()[0]
                .namespaced()
                .is_empty()
        );
    }
}
