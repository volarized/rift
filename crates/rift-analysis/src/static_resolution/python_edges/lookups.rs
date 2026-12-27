//! The bounds of one Python lookup.
//!
//! What a name holds can depend on several others: on each value appended to a list, on each
//! assignment of a name bound more than once, on each write of a member. These can lead to
//! the same names again, so every level would multiply the work of the one below it.

use std::collections::BTreeMap;

use rift_syntax::{ByteRange, StaticBinding};

use super::super::kept_target::KeptTarget;
use super::super::{File, Index, Work};
use super::Value;

/// How many nested lookups one lookup runs in all. Each value appended to a list and each
/// write of a member takes a few of them, so this leaves room for tens of thousands.
pub(in crate::static_resolution) const LOOKUPS_MAX: usize = 1 << 18;

/// What a nested lookup asks about its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Asked {
    /// The class of the value an expression has.
    Class(ByteRange),
    /// What the receiver of a write holds.
    Receiver(ByteRange),
    /// What a binding holds, by the address of the binding.
    Binding(usize),
}

impl Asked {
    pub(super) fn binding(binding: &StaticBinding) -> Self {
        Self::Binding(std::ptr::from_ref(binding) as usize)
    }
}

/// A question: the address of the file's path, what is asked, and the state of `Work` that
/// decides where the lookups below it end. An answer holds only there.
type Question = (usize, Asked, u8, bool);

/// What the outermost lookup has found below it.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct Reads {
    /// The nested lookups so far.
    pub(in crate::static_resolution) run: usize,
    /// How often an expression was refused because its type depends on it.
    pub(in crate::static_resolution) cycles: usize,
    answers: BTreeMap<Question, Option<KeptValue>>,
}

/// A [`Value`] without a borrow of the sources.
#[derive(Debug)]
enum KeptValue {
    Symbol(KeptTarget),
    Instance(KeptTarget),
    Member {
        declaration: KeptTarget,
        assigned: KeptTarget,
    },
    Module(String),
}

impl Value<'_> {
    fn kept(&self) -> Option<KeptValue> {
        Some(match self {
            Self::Symbol(target) => KeptValue::Symbol(target.kept()?),
            Self::Instance(class) => KeptValue::Instance(class.kept()?),
            Self::Member {
                declaration,
                assigned,
            } => KeptValue::Member {
                declaration: declaration.kept()?,
                assigned: assigned.kept()?,
            },
            Self::Module(name) => KeptValue::Module(name.clone()),
        })
    }
}

impl<'source> Index<'source> {
    /// Runs one nested lookup, or repeats what it found before inside the same outermost
    /// lookup.
    ///
    /// An expression refused because its type depends on it is refused only below itself, so
    /// what a lookup finds after such a refusal is not kept.
    pub(super) fn python_once(
        &self,
        file: &File<'source>,
        asked: Asked,
        work: &mut Work,
        lookup: impl FnOnce(&mut Work) -> Option<Value<'source>>,
    ) -> Option<Value<'source>> {
        let question = (
            file.document.path.as_str().as_ptr() as usize,
            asked,
            work.python_depth,
            work.python_comparing,
        );
        if let Some(known) = work.python_reads.answers.get(&question) {
            return self.kept_value(known.as_ref()?);
        }
        let cycles = work.python_reads.cycles;
        let found = work.python_lookup(lookup);
        // The outermost lookup has ended, and all it found with it.
        if work.python_depth == 0 || work.python_reads.cycles != cycles {
            return found;
        }
        let answer = match &found {
            Some(value) => value.kept().map(Some),
            None => Some(None),
        };
        if let Some(answer) = answer {
            work.python_reads.answers.insert(question, answer);
        }
        found
    }

    fn kept_value(&self, kept: &KeptValue) -> Option<Value<'source>> {
        Some(match kept {
            KeptValue::Symbol(target) => Value::Symbol(self.kept_target(target)?),
            KeptValue::Instance(class) => Value::Instance(self.kept_target(class)?),
            KeptValue::Member {
                declaration,
                assigned,
            } => Value::Member {
                declaration: self.kept_target(declaration)?,
                assigned: self.kept_target(assigned)?,
            },
            KeptValue::Module(name) => Value::Module(name.clone()),
        })
    }
}
