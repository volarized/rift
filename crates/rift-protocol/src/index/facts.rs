//! Validation of published occurrence coordinates and target evidence.

use std::collections::BTreeMap;

use rift_error::{RiftError, errors};

use super::{PackageOccurrence, PackagePublication, PackageSourceUnit};
use crate::edge_projection::valid_target_evidence;

/// Reason a publication's facts are invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FactViolation {
    /// An occurrence names a unit the publication does not carry.
    Unit,
    /// An occurrence's range falls outside its unit's source.
    Range,
    /// Exact target coordinates are invalid for their target symbol.
    Target,
    /// Occurrences are not in strict stored order.
    Order,
}

impl FactViolation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Unit => "unit",
            Self::Range => "range",
            Self::Target => "target",
            Self::Order => "order",
        }
    }

    fn error(self, field: &str) -> RiftError {
        errors::analysis::producer_fact_invalid()
            .field(field)
            .violation(self.as_str())
            .error()
    }
}

impl PackagePublication {
    /// Checks occurrence ranges and ordering, and exact target evidence for every fact.
    /// Work is linear in the facts and units the publication holds.
    ///
    /// # Errors
    /// Returns `producer_fact_invalid` naming the field and the rule it breaks.
    pub fn validate_facts(&self) -> Result<(), RiftError> {
        for edge in &self.edges {
            if !valid_target_evidence(
                &edge.to,
                edge.target_source.as_ref(),
                edge.target_revision.as_ref(),
            ) {
                return Err(FactViolation::Target.error("edges.target"));
            }
        }
        let units = self
            .units
            .iter()
            .map(|unit| (&unit.unit, unit))
            .collect::<BTreeMap<_, _>>();
        for pair in self.occurrences.windows(2) {
            if !pair[0].stored_order(&pair[1]).is_lt() {
                return Err(FactViolation::Order.error("occurrences"));
            }
        }
        for occurrence in &self.occurrences {
            let unit = units
                .get(&occurrence.unit)
                .ok_or_else(|| FactViolation::Unit.error("occurrences.unit"))?;
            if !range_inside(unit, occurrence) {
                return Err(FactViolation::Range.error("occurrences.range"));
            }
            if !valid_target_evidence(
                &occurrence.symbol,
                occurrence.target_source.as_ref(),
                occurrence.target_revision.as_ref(),
            ) {
                return Err(FactViolation::Target.error("occurrences.target"));
            }
        }
        Ok(())
    }
}

impl PackageOccurrence {
    /// Orders occurrences by their source position, symbol, producer and selected target.
    #[must_use]
    pub fn stored_order(&self, other: &Self) -> std::cmp::Ordering {
        (
            &self.unit,
            &self.range,
            &self.symbol,
            &self.producer,
            &self.target_revision,
            &self.target_source,
        )
            .cmp(&(
                &other.unit,
                &other.range,
                &other.symbol,
                &other.producer,
                &other.target_revision,
                &other.target_source,
            ))
    }
}

/// Whether the occurrence's range is ordered and inside its unit. A unit whose retained
/// source was cut bounds the range by the bytes it kept.
fn range_inside(unit: &PackageSourceUnit, occurrence: &PackageOccurrence) -> bool {
    let range = &occurrence.range;
    let length = u64::try_from(unit.source.len()).unwrap_or(u64::MAX);
    range.start <= range.end && range.end <= length
}
