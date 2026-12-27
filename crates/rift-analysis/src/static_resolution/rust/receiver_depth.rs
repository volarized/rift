//! The bounds of one receiver lookup.

use std::cell::RefCell;
use std::collections::BTreeMap;

use rift_syntax::ByteRange;

use super::RECEIVER_DEPTH_MAX;
use super::references::ReceiverOwner;

/// How many owners one lookup reads. A chain without branches ends at `RECEIVER_DEPTH_MAX`
/// owners, so this leaves room for sixteen branches of that length.
const OWNERS_MAX: usize = 16 * RECEIVER_DEPTH_MAX;

/// The owners one receiver lookup has read, a missing owner included, each by its range and
/// the depth left there.
///
/// A receiver is asked for more than once: by `clone` and by the method lookup, or by a
/// closure's callee and by its argument. Without the first answer, each link of a chain would
/// double the work. The lookup stays in the file of its call and ends with it, so what it
/// answers depends on that call alone.
#[derive(Default)]
pub(super) struct ReceiverLookup<'source> {
    owners: RefCell<BTreeMap<(ByteRange, usize), Option<ReceiverOwner<'source>>>>,
}

impl<'source> ReceiverLookup<'source> {
    pub(super) const fn start(&self) -> ReceiverDepth<'_, 'source> {
        ReceiverDepth {
            left: RECEIVER_DEPTH_MAX,
            lookup: self,
        }
    }
}

/// The depth left at one step of a receiver lookup.
#[derive(Clone, Copy)]
pub(super) struct ReceiverDepth<'lookup, 'source> {
    left: usize,
    lookup: &'lookup ReceiverLookup<'source>,
}

impl<'source> ReceiverDepth<'_, 'source> {
    pub(super) const fn left(self) -> usize {
        self.left
    }

    pub(super) const fn is_spent(self) -> bool {
        self.left == 0
    }

    /// The depth one step further.
    pub(super) const fn deeper(self) -> Self {
        Self {
            left: self.left.saturating_sub(1),
            lookup: self.lookup,
        }
    }

    /// The owner of the receiver at `range`, which `read` finds the first time. A lookup that
    /// has read `OWNERS_MAX` owners finds no other.
    pub(super) fn owner(
        self,
        range: ByteRange,
        read: impl FnOnce() -> Option<ReceiverOwner<'source>>,
    ) -> Option<ReceiverOwner<'source>> {
        let key = (range, self.left);
        let known = self.lookup.owners.borrow().get(&key).copied();
        if let Some(owner) = known {
            return owner;
        }
        if self.is_spent() || self.lookup.owners.borrow().len() >= OWNERS_MAX {
            return None;
        }
        let owner = read();
        self.lookup.owners.borrow_mut().insert(key, owner);
        owner
    }
}
