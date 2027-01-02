//! Source-local ordinals for complete calls and member callee ranges.

use crate::{ByteRange, StaticCall, StaticCallee};

/// Calls with the same captured range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticCallMatch<'source> {
    /// No call has that range.
    Missing,
    /// Exactly one call has that range.
    Unique(&'source StaticCall),
    /// More than one call has that range.
    Ambiguous,
}

impl<'source> StaticCallMatch<'source> {
    /// The captured call when its range selects exactly one.
    #[must_use]
    pub const fn unique(self) -> Option<&'source StaticCall> {
        match self {
            Self::Unique(call) => Some(call),
            _ => None,
        }
    }
}

/// Range lookups in one immutable collection of static calls.
#[derive(Debug, Clone, Copy)]
pub struct StaticCallLookup<'source> {
    pub(super) calls: &'source [StaticCall],
    pub(super) positions: &'source Positions,
}

impl<'source> StaticCallLookup<'source> {
    /// Finds calls by their complete invocation range.
    #[must_use]
    pub fn invocation(self, range: ByteRange) -> StaticCallMatch<'source> {
        self.positions.find(self.calls, range, false)
    }

    /// The call that uses precisely this expression as its receiver.
    #[must_use]
    pub fn on_receiver(self, receiver: ByteRange) -> Option<&'source StaticCall> {
        fn find<'s, T: Copy>(
            calls: &'s [StaticCall],
            rows: &[T],
            receiver: ByteRange,
            index: fn(T) -> usize,
        ) -> Option<&'s StaticCall> {
            let at =
                rows.partition_point(|&row| calls[index(row)].callee_range.start < receiver.start);
            let mut matching = rows[at..].iter().map(|&row| &calls[index(row)])
                .take_while(|call| call.callee_range.start == receiver.start)
                .filter(|call| matches!(call.callee, StaticCallee::Member { receiver: held, .. } if held == receiver));
            let call = matching.next()?;
            matching.next().is_none().then_some(call)
        }
        let start = self.positions.members_start;
        match &self.positions.ordinals {
            Ordinals::Compact(rows) => find(self.calls, &rows[start..], receiver, |i| i as usize),
            Ordinals::Wide(rows) => find(self.calls, &rows[start..], receiver, |i| i),
        }
    }

    /// Finds member calls by their complete callee range.
    #[must_use]
    pub fn member(self, range: ByteRange) -> StaticCallMatch<'source> {
        self.positions.find(self.calls, range, true)
    }
}

#[derive(Debug)]
enum Ordinals {
    Compact(Box<[u32]>),
    Wide(Box<[usize]>),
}

#[derive(Debug)]
pub(super) struct Positions {
    ordinals: Ordinals,
    members_start: usize,
}

impl Positions {
    pub(super) fn new(calls: &[StaticCall]) -> Self {
        let count = calls.len();
        let ordinals = if let Ok(count) = u32::try_from(count) {
            Ordinals::Compact(ordered(calls, 0..count, |i| i as usize))
        } else {
            Ordinals::Wide(ordered(calls, 0..count, |i| i))
        };
        Self {
            ordinals,
            members_start: count,
        }
    }

    fn find<'source>(
        &self,
        calls: &'source [StaticCall],
        range: ByteRange,
        member: bool,
    ) -> StaticCallMatch<'source> {
        let key = |call: &StaticCall| {
            if member {
                call.callee_range
            } else {
                call.range
            }
        };
        match &self.ordinals {
            Ordinals::Compact(rows) => {
                matching(calls, rows, self.members_start, member, range, key, |i| {
                    i as usize
                })
            }
            Ordinals::Wide(rows) => {
                matching(calls, rows, self.members_start, member, range, key, |i| i)
            }
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(match &self.ordinals {
            Ordinals::Compact(rows) => std::mem::size_of_val(rows.as_ref()),
            Ordinals::Wide(rows) => std::mem::size_of_val(rows.as_ref()),
        })
    }
}

fn ordered<T: Copy>(
    calls: &[StaticCall],
    indices: impl Iterator<Item = T> + Clone,
    position: fn(T) -> usize,
) -> Box<[T]> {
    let mut result = indices.clone().collect::<Vec<_>>();
    result.sort_unstable_by_key(|&i| calls[position(i)].range);
    result.extend(
        indices.filter(|&i| matches!(calls[position(i)].callee, StaticCallee::Member { .. })),
    );
    result[calls.len()..].sort_unstable_by_key(|&i| calls[position(i)].callee_range);
    result.into_boxed_slice()
}

fn matching<'source, T: Copy>(
    calls: &'source [StaticCall],
    rows: &[T],
    members_start: usize,
    member: bool,
    range: ByteRange,
    key: impl Fn(&StaticCall) -> ByteRange,
    position: fn(T) -> usize,
) -> StaticCallMatch<'source> {
    let rows = if member {
        &rows[members_start..]
    } else {
        &rows[..members_start]
    };
    let start = rows.partition_point(|&index| key(&calls[position(index)]) < range);
    let mut matching = rows[start..]
        .iter()
        .map(|&i| &calls[position(i)])
        .take_while(|call| key(call) == range);
    match (matching.next(), matching.next()) {
        (Some(call), None) => StaticCallMatch::Unique(call),
        (Some(_), Some(_)) => StaticCallMatch::Ambiguous,
        _ => StaticCallMatch::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::{Positions, StaticCallMatch};
    use crate::{ByteRange, StaticCall, StaticCallee, StaticFacts, StaticFactsParts, SyntaxLimits};

    #[test]
    fn unsorted_duplicate_calls_keep_distinct_invocation_and_member_answers() {
        let range = |start, end| ByteRange { start, end };
        let a = range(0, 3);
        let b = range(0, 9);
        let c = range(0, 15);
        let missing = range(16, 17);
        let member = StaticCallee::Member {
            receiver: range(0, 1),
            member: range(2, 3),
        };
        let call = |range, callee_range, callee| StaticCall {
            range,
            callee_range,
            callee,
        };
        let calls = vec![
            call(c, b, member),
            call(a, a, member),
            call(c, b, member),
            call(b, a, StaticCallee::Direct),
        ];
        let facts = StaticFacts::from_parts(
            "0123456789abcdefg",
            SyntaxLimits::default(),
            StaticFactsParts {
                calls,
                ..StaticFactsParts::default()
            },
        )
        .expect("valid fixture facts");
        let calls = facts.calls();
        let lookup = facts.call_lookup();
        assert_eq!(lookup.invocation(c), StaticCallMatch::Ambiguous);
        assert_eq!(lookup.invocation(b), StaticCallMatch::Unique(&calls[3]));
        assert_eq!(lookup.member(b), StaticCallMatch::Ambiguous);
        assert_eq!(lookup.member(a), StaticCallMatch::Unique(&calls[1]));
        assert_eq!(lookup.member(c), StaticCallMatch::Missing);
        assert_eq!(lookup.invocation(missing), StaticCallMatch::Missing);
        assert_eq!(
            lookup.positions.retained_bytes() - std::mem::size_of::<Positions>(),
            7 * std::mem::size_of::<u32>()
        );
    }

    #[test]
    fn prepared_ordinals_are_shared_and_transparent_to_serialization() {
        let range = ByteRange { start: 0, end: 1 };
        let parts = StaticFactsParts {
            calls: vec![StaticCall {
                range,
                callee_range: range,
                callee: StaticCallee::Direct,
            }],
            ..StaticFactsParts::default()
        };
        let wire = serde_json::to_value(&parts).expect("encoded static facts parts");
        let facts = StaticFacts::from_parts("x", SyntaxLimits::default(), parts)
            .expect("valid fixture facts");
        let before = facts.retained_bytes();
        let first = facts.call_lookup();
        let second = facts.call_lookup();
        assert!(std::ptr::eq(first.positions, second.positions));
        assert_eq!(
            facts.retained_bytes() - before,
            first.positions.retained_bytes()
        );
        assert_eq!(
            serde_json::to_value(&facts).expect("encoded static facts"),
            wire
        );
        let restored = StaticFacts::from_parts(
            "x",
            SyntaxLimits::default(),
            serde_json::from_value(wire).expect("static facts parts"),
        )
        .expect("valid fixture facts");
        assert_eq!(facts, restored);
        assert_eq!(restored.retained_bytes(), before);
        assert_eq!(
            restored.call_lookup().invocation(range),
            first.invocation(range)
        );
    }
}
