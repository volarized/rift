//! The bounds of one ECMAScript lookup.
//!
//! The declaration a name or a call has can depend on the ones of other names: a class on
//! the base it extends, a member on the class its receiver constructs, a call on the call
//! that made its receiver. Source can chain these without an end (`class A extends A.B {}`),
//! and can ask for one of them on several paths, which would double the work of each link.

use std::collections::BTreeMap;

use rift_core::ReferenceRole;
use rift_syntax::ByteRange;

use super::kept_target::KeptTarget;
use super::{File, Index, Target, Work};

/// How many names and calls one lookup follows into each other. The sixteen levels of
/// `Work::javascript_lookup` each hold at most a call, its callee and a type, so this ends
/// only chains that have no such level.
const NESTED_MAX: usize = 48;

/// How many names and calls one lookup reads in all. The most a written source needs is one
/// for each write of a member in its file.
const READ_MAX: usize = 1 << 16;

/// The range a lookup reads, with the role of a name, or none for a call.
type Site = (ByteRange, Option<ReferenceRole>);

/// A nested read: its file by the address of its path, its range, its role, and how deep it
/// lies. The last two decide where the reads below it end, so an answer holds only there.
type Read = (usize, ByteRange, Option<u8>, usize, u8);

/// What the outermost lookup of a name or a call has read below it.
#[derive(Debug, Default)]
pub(super) struct Reads {
    nested: usize,
    read: usize,
    /// The declaration each read found, or none.
    answers: BTreeMap<Read, Option<KeptTarget>>,
}

impl<'source> Index<'source> {
    /// Runs one lookup of a name or a call, inside the lookup that asked for it. Each nested
    /// one runs once, and one past the bounds finds nothing. What a lookup has read ends
    /// with it, so its answer depends on its site alone and not on the lookups before it.
    pub(super) fn javascript_nested(
        &self,
        file: &File<'source>,
        (range, role): Site,
        work: &mut Work,
        read: impl FnOnce(&mut Work) -> Option<Target<'source>>,
    ) -> Option<Target<'source>> {
        let nested = work.javascript_reads.nested;
        if nested == 0 {
            work.javascript_reads.nested = 1;
            let found = read(work);
            // A write of a member that was not read would count as no write of it, so a
            // lookup that used up its reads finds nothing.
            let is_cut = work.javascript_reads.read >= READ_MAX;
            work.javascript_reads = Reads::default();
            return found.filter(|_| !is_cut);
        }
        let key = (
            file.document.path.as_str().as_ptr() as usize,
            range,
            role.map(|role| role as u8),
            nested,
            work.javascript_depth,
        );
        if let Some(known) = work.javascript_reads.answers.get(&key) {
            return self.kept_target(known.as_ref()?);
        }
        if nested >= NESTED_MAX || work.javascript_reads.read >= READ_MAX {
            return None;
        }
        work.javascript_reads.nested += 1;
        work.javascript_reads.read += 1;
        let found = read(work);
        work.javascript_reads.nested = nested;
        let answer = match found {
            Some(target) => target.kept().map(Some),
            None => Some(None),
        };
        if let Some(answer) = answer {
            work.javascript_reads.answers.insert(key, answer);
        }
        found
    }
}
