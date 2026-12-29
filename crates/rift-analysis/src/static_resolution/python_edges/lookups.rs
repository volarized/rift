//! The bounds of one Python lookup.
//!
//! What a name holds can depend on several others: on each value appended to a list, on each
//! assignment of a name bound more than once, on each write of a member. These can lead to
//! the same names again, so every level would multiply the work of the one below it.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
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
    /// What a written name holds.
    Name(ByteRange),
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

/// How deep in one lookup a name is still read where it is asked for. Below that it is read
/// on its own, and the names that wait for it are read again once it is known. So a chain of
/// names, each one following from the one before it, takes no more stack the longer it gets.
const NAMES_DEPTH_MAX: u8 = 16;

/// What is asked, by the address of the file's path, and whether the assignments of an
/// attribute are being compared, which ends some of the lookups below.
type Question = (usize, Asked, bool);

fn question(file: &File<'_>, asked: Asked, work: &Work) -> Question {
    let path = file.document.path.as_str().as_ptr() as usize;
    (path, asked, work.python_comparing)
}

/// How often lookups ended without an answer because of the place they were asked from. What
/// is found above such an end can differ from what another place finds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::static_resolution) struct Refusals {
    /// An expression whose type depends on it. It is refused only below itself.
    pub(in crate::static_resolution) cycles: usize,
    /// A lookup past the bounds.
    pub(in crate::static_resolution) cuts: usize,
}

/// A name that has to be read on its own.
#[derive(Debug)]
struct Awaited {
    path: ProjectPath,
    range: ByteRange,
    question: Question,
}

/// What the lookups of one file pass have found.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct Reads {
    /// The names that hold wherever the pass asks for them.
    names: BTreeMap<Question, Option<KeptValue>>,
    /// The nested lookups of the outermost lookup so far.
    pub(in crate::static_resolution) run: usize,
    pub(in crate::static_resolution) refusals: Refusals,
    /// The other answers below the outermost lookup. One above a cut has the depth it was
    /// asked at, and holds there alone.
    answers: BTreeMap<(Question, Option<u8>), Option<KeptValue>>,
    /// The outermost name and the ones it waits for, each before the one it waits for.
    open: BTreeSet<Question>,
    /// The awaited names above a refusal, which hold until the outermost name is read.
    awaited_answers: BTreeMap<Question, (Option<KeptValue>, Refusals)>,
    /// The name every lookup up to the outermost name waits for.
    awaited: Option<Awaited>,
}

impl Reads {
    /// Whether the lookup that runs has to end, since it waits for a name.
    pub(in crate::static_resolution) const fn waits(&self) -> bool {
        self.awaited.is_some()
    }

    /// Forgets what holds inside the outermost lookup only, which has ended.
    pub(in crate::static_resolution) fn end(&mut self) {
        let names = std::mem::take(&mut self.names);
        *self = Self {
            names,
            ..Self::default()
        };
    }

    /// The answer to `question` at `depth`, when there is one. The inner `None` is an answer:
    /// the question has no value.
    #[allow(clippy::option_option)]
    fn known(&mut self, question: Question, depth: u8) -> Option<Option<KeptValue>> {
        let clean = self
            .names
            .get(&question)
            .or_else(|| self.answers.get(&(question, None)));
        if let Some(known) = clean {
            return Some(known.clone());
        }
        if let Some(known) = self.answers.get(&(question, Some(depth))) {
            self.refusals.cuts += 1;
            return Some(known.clone());
        }
        let (known, refused) = self.awaited_answers.get(&question)?;
        self.refusals.cycles += refused.cycles;
        self.refusals.cuts += refused.cuts;
        Some(known.clone())
    }

    /// Keeps an answer found at `depth` since the refusals were `before`.
    fn keep(&mut self, question: Question, depth: u8, before: Refusals, answer: Option<KeptValue>) {
        if self.refusals.cycles != before.cycles {
            return;
        }
        if self.refusals.cuts != before.cuts {
            self.answers.insert((question, Some(depth)), answer);
        } else if let (_, Asked::Name(_), _) = question {
            self.names.insert(question, answer);
        } else {
            self.answers.insert((question, None), answer);
        }
    }

    /// Keeps the answer of an awaited name, whatever was refused below it: without one, the
    /// names that wait for it would ask for it again.
    fn keep_awaited(&mut self, question: Question, before: Refusals, answer: Option<KeptValue>) {
        let refused = Refusals {
            cycles: self.refusals.cycles - before.cycles,
            cuts: self.refusals.cuts - before.cuts,
        };
        if refused == Refusals::default() {
            self.names.insert(question, answer);
        } else {
            self.awaited_answers.insert(question, (answer, refused));
        }
    }
}

/// A [`Value`] without a borrow of the sources.
#[derive(Clone, Debug)]
enum KeptValue {
    Symbol(KeptTarget),
    Instance(KeptTarget),
    Checked {
        class: KeptTarget,
        checked: Vec<KeptTarget>,
    },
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
            Self::Checked { class, checked } => KeptValue::Checked {
                class: class.kept()?,
                checked: checked
                    .iter()
                    .map(|class| class.kept())
                    .collect::<Option<_>>()?,
            },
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
    /// Runs one nested lookup, or repeats what it found before.
    ///
    /// Inside a name, none also stands for a lookup that waits for another name
    /// ([`Reads::waits`]).
    pub(super) fn python_once(
        &self,
        file: &File<'source>,
        asked: Asked,
        work: &mut Work,
        lookup: impl FnOnce(&mut Work) -> Option<Value<'source>>,
    ) -> Option<Value<'source>> {
        if work.python_reads.waits() {
            return None;
        }
        let question = question(file, asked, work);
        let depth = work.python_depth;
        if let Some(known) = work.python_reads.known(question, depth) {
            return self.kept_value(&known?);
        }
        let before = work.python_reads.refusals;
        let found = work.python_lookup(lookup);
        // The outermost lookup has ended, and what it found with it.
        if work.python_depth == 0 || work.python_reads.waits() {
            return found;
        }
        let answer = match &found {
            Some(value) => value.kept().map(Some),
            None => Some(None),
        };
        if let Some(answer) = answer {
            work.python_reads.keep(question, depth, before, answer);
        }
        found
    }

    /// What the name written at `range` holds.
    pub(super) fn python_name_value(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let asked = Asked::Name(range);
        self.python_once(file, asked, work, |work| {
            let question = question(file, asked, work);
            let reads = &mut work.python_reads;
            if reads.open.is_empty() {
                return self.python_outermost_name(file, range, work);
            }
            // A name that waits already depends on itself. It is read in place, down to the
            // bound of the lookup.
            if work.python_depth > NAMES_DEPTH_MAX && !reads.open.contains(&question) {
                reads.awaited = Some(Awaited {
                    path: file.document.path.clone(),
                    range,
                    question,
                });
                return None;
            }
            self.python_name(file, range, work)
        })
    }

    /// Reads a name inside no other one, and before it each name that a read stopped for.
    fn python_outermost_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let name = question(file, Asked::Name(range), work);
        work.python_reads.open.insert(name);
        let mut found = self.python_name(file, range, work);
        while let Some(awaited) = work.python_reads.awaited.take() {
            self.python_awaited_names(awaited, work);
            found = self.python_name(file, range, work);
        }
        work.python_reads.open.clear();
        work.python_reads.awaited_answers.clear();
        found
    }

    /// Reads `awaited`, and before it each name it waits for in turn. No name is awaited
    /// while it is open, and each gets an answer, so this ends.
    fn python_awaited_names(&self, awaited: Awaited, work: &mut Work) {
        let comparing = work.python_comparing;
        work.python_reads.open.insert(awaited.question);
        let mut open = vec![awaited];
        while let Some(next) = open.last() {
            let before = work.python_reads.refusals;
            (_, _, work.python_comparing) = next.question;
            let found = self
                .files
                .names(next.path.as_str())
                .and_then(|file| self.python_name(file, next.range, work));
            if let Some(awaited) = work.python_reads.awaited.take() {
                work.python_reads.open.insert(awaited.question);
                open.push(awaited);
                continue;
            }
            let answer = found.and_then(|value| value.kept());
            let reads = &mut work.python_reads;
            reads.keep_awaited(next.question, before, answer);
            reads.open.remove(&next.question);
            open.pop();
        }
        work.python_comparing = comparing;
    }

    fn kept_value(&self, kept: &KeptValue) -> Option<Value<'source>> {
        Some(match kept {
            KeptValue::Symbol(target) => Value::Symbol(self.kept_target(target)?),
            KeptValue::Instance(class) => Value::Instance(self.kept_target(class)?),
            KeptValue::Checked { class, checked } => Value::Checked {
                class: self.kept_target(class)?,
                checked: checked
                    .iter()
                    .map(|class| self.kept_target(class))
                    .collect::<Option<_>>()?,
            },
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
