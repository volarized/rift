//! Leaves out extracted fields the publication would refuse.

use std::collections::{BTreeMap, BTreeSet};

use rift_error::{RiftError, errors};
use rift_protocol::documentation::{
    DocumentationDigest, DocumentationFieldsOmitted, DocumentationHeading, DocumentationLink,
    DocumentationReferenceCandidate, DocumentationWarningKind,
};
use rift_protocol::read::TextRange;

use super::{Collected, CollectedBlock, DocumentationInput, warn};
use crate::documentation::input::slice;
use crate::documentation::publication::{contains, contains_link_range, valid_text};

/// Leaves out fields whose ranges or identities cannot be placed in their block.
///
/// # Errors
///
/// Refuses a link or reference candidate whose range does not address the source bytes.
pub(super) fn leave_out_refused_fields(
    input: &DocumentationInput<'_>,
    facts: &mut Collected,
) -> Result<(), RiftError> {
    for link in facts.links.iter().chain(&facts.unresolved_links) {
        addresses_source(input, &link.range, "link")?;
    }
    for candidate in &facts.candidates {
        addresses_source(input, &candidate.range, "reference.range")?;
    }
    let mut omissions = FieldOmissions::default();
    for block in &mut facts.blocks {
        omissions.admit_headings(block);
        omissions.admit_language(block);
    }
    let blocks: BTreeMap<_, _> = facts
        .blocks
        .iter()
        .map(|block| (&block.identity, &block.range))
        .collect();
    let mut addresses = BTreeSet::new();
    for links in [&mut facts.links, &mut facts.unresolved_links] {
        links.retain(|link| omissions.admits_link(link, &blocks, &mut addresses));
    }
    facts
        .candidates
        .retain(|candidate| omissions.admits_candidate(candidate, &blocks));
    let omitted = omissions.counted();
    facts.fields_omitted = omitted;
    warn(
        input,
        facts,
        DocumentationWarningKind::OmittedRange,
        omitted.omitted_range,
    );
    Ok(())
}

fn addresses_source(
    input: &DocumentationInput<'_>,
    range: &TextRange,
    field: &str,
) -> Result<(), RiftError> {
    slice(input.text(), range).map(|_| ()).map_err(|_| {
        errors::analysis::documentation_range_invalid()
            .field(field)
            .error()
    })
}

type BlockRanges<'facts> = BTreeMap<&'facts DocumentationDigest, &'facts TextRange>;
type LinkAddresses = BTreeSet<(DocumentationDigest, u64, u64)>;

/// Fields left out of one source, by reason.
#[derive(Default)]
struct FieldOmissions {
    counts: DocumentationFieldsOmitted,
    /// Each left out heading once, however many blocks stand under it.
    headings: BTreeSet<(u32, String)>,
}

impl FieldOmissions {
    fn counted(self) -> DocumentationFieldsOmitted {
        let mut counts = self.counts;
        counts.omitted_range += self.headings.len() as u64;
        counts
    }

    fn admit_headings(&mut self, block: &mut CollectedBlock) {
        let mut previous_level = 0;
        block.heading_path.retain(|heading| {
            let DocumentationHeading { level, name } = heading;
            let placed = *level > previous_level && !name.is_empty();
            if !placed {
                self.headings.insert((*level, name.clone()));
                return false;
            }
            previous_level = *level;
            true
        });
    }

    fn admit_language(&mut self, block: &mut CollectedBlock) {
        let refused = block.language.take_if(|language| !valid_text(language));
        if refused.is_some() {
            self.counts.omitted_range += 1;
        }
    }

    fn admits_link(
        &mut self,
        link: &DocumentationLink,
        blocks: &BlockRanges<'_>,
        addresses: &mut LinkAddresses,
    ) -> bool {
        let placed = blocks
            .get(&link.block)
            .is_some_and(|block| contains_link_range(block, &link.range))
            && addresses.insert((link.block.clone(), link.range.start, link.range.end));
        self.admits(placed)
    }

    fn admits_candidate(
        &mut self,
        candidate: &DocumentationReferenceCandidate,
        blocks: &BlockRanges<'_>,
    ) -> bool {
        let placed = blocks
            .get(&candidate.block)
            .is_some_and(|block| contains(block, &candidate.range));
        self.admits(placed)
    }

    fn admits(&mut self, placed: bool) -> bool {
        if !placed {
            self.counts.omitted_range += 1;
        }
        placed
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::documentation::{
        DocumentationBlockKind, DocumentationHeading, DocumentationLink,
        DocumentationLinkResolution, DocumentationReferenceCandidate,
        DocumentationUnresolvedReason, DocumentationWarningKind,
    };
    use rift_protocol::read::TextRange;

    use super::super::{BlockDraft, Collected, append_block};
    use super::leave_out_refused_fields;
    use crate::documentation::collect_tests::input;
    use crate::documentation::failure::{context_value, violation};
    use crate::documentation::{DocumentationViolation, content_digest};

    #[test]
    fn fields_without_a_place_are_left_out_and_counted() {
        let text = "prose and other prose";
        let input = input("guide.md", text);
        let mut facts = Collected::default();
        let heading = |level, name: &str| DocumentationHeading {
            level,
            name: name.to_owned(),
        };
        let block = append_block(
            &input,
            &mut facts,
            BlockDraft {
                range: TextRange { start: 0, end: 9 },
                line: 1,
                kind: DocumentationBlockKind::Code,
                structure: "code",
                headings: vec![heading(2, "Kept"), heading(2, "Level"), heading(3, "")],
                language: Some(String::new()),
                symbol: None,
            },
            &mut std::collections::BTreeMap::new(),
        )
        .expect("block");
        let link = |start, end| DocumentationLink {
            block: block.clone(),
            authored: "next.md".to_owned(),
            range: TextRange { start, end },
            resolution: DocumentationLinkResolution::Unresolved {
                reason: DocumentationUnresolvedReason::Missing,
            },
        };
        let mut missing_block = link(0, 5);
        missing_block.block = content_digest(b"missing");
        facts.links = vec![link(0, 5), link(6, 10), missing_block];
        facts.unresolved_links = vec![link(0, 5), link(6, 9)];
        let candidate = |start, end| DocumentationReferenceCandidate {
            block: block.clone(),
            range: TextRange { start, end },
            authored: "prose".to_owned(),
            language: None,
            reason: DocumentationUnresolvedReason::Missing,
        };
        facts.candidates = vec![candidate(0, 5), candidate(10, 15), candidate(3, 3)];

        leave_out_refused_fields(&input, &mut facts).expect("ranges address the source");

        assert_eq!(facts.blocks.len(), 1);
        assert_eq!(facts.blocks[0].heading_path, [heading(2, "Kept")]);
        assert_eq!(facts.blocks[0].language, None);
        assert_eq!(facts.links, [link(0, 5)]);
        assert_eq!(facts.unresolved_links, [link(6, 9)]);
        assert_eq!(facts.candidates, [candidate(0, 5)]);
        let warnings: Vec<_> = facts
            .warnings
            .iter()
            .map(|warning| (warning.kind, warning.count))
            .collect();
        assert_eq!(facts.fields_omitted.omitted_range, 8);
        // Two headings, one language, three links, two candidates.
        assert_eq!(warnings, [(DocumentationWarningKind::OmittedRange, 8)]);
    }

    #[test]
    fn a_range_that_does_not_address_the_source_bytes_refuses() {
        let text = "pr\u{f3}se";
        let input = input("guide.md", text);
        let block = content_digest(b"block");
        let length = text.len() as u64;
        for (start, end) in [(0, length + 1), (length + 1, length + 2), (3, 2), (0, 3)] {
            let range = TextRange { start, end };
            let link = DocumentationLink {
                block: block.clone(),
                authored: "next.md".to_owned(),
                range: range.clone(),
                resolution: DocumentationLinkResolution::Unresolved {
                    reason: DocumentationUnresolvedReason::Missing,
                },
            };
            let candidate = DocumentationReferenceCandidate {
                block: block.clone(),
                range,
                authored: "prose".to_owned(),
                language: None,
                reason: DocumentationUnresolvedReason::Missing,
            };
            let mut resolvable = Collected::default();
            resolvable.links.push(link.clone());
            let mut fixed = Collected::default();
            fixed.unresolved_links.push(link);
            let mut candidates = Collected::default();
            candidates.candidates.push(candidate);
            for (mut facts, field) in [
                (resolvable, "link"),
                (fixed, "link"),
                (candidates, "reference.range"),
            ] {
                let error = leave_out_refused_fields(&input, &mut facts)
                    .expect_err("range outside the source bytes");
                assert_eq!(violation(&error), DocumentationViolation::Range);
                assert_eq!(context_value(&error, "field").as_deref(), Some(field));
            }
        }
    }
}
