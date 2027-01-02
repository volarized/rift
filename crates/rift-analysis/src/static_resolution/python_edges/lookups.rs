//! Memoized questions and cycle detection for Python lookups.
//!
//! What a name holds can depend on several others: on each value appended to a list, on each
//! assignment of a name bound more than once, on each write of a member. These can lead to
//! the same names again, so every level would multiply the work of the one below it.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_syntax::{ByteRange, StaticBinding};

use super::super::kept_target::KeptTarget;
use super::super::{File, Index, Target, Work};
use super::Value;

/// What a nested lookup asks about its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Asked {
    /// What a lookup can wait for.
    Step(Step),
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

    const fn range(self) -> Option<ByteRange> {
        match self {
            Self::Step(
                Step::Name(range)
                | Step::Called(range)
                | Step::Returned(range)
                | Step::Integer(range),
            )
            | Self::Class(range)
            | Self::Receiver(range) => Some(range),
            Self::Binding(_) => None,
        }
    }
}

/// One link of the chains that can get long, each one following from the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Step {
    /// Whether an index expression is certainly an integer.
    Integer(ByteRange),
    /// What a written name holds.
    Name(ByteRange),
    /// What the receiver of a call holds.
    Called(ByteRange),
    /// The class of what a function without a return annotation returns, by its name.
    Returned(ByteRange),
}

/// A file by the address of its path, and a declaration in it by its range.
pub(super) type Place = (usize, ByteRange);

pub(super) fn place(target: Target<'_>) -> Place {
    let path = target.file.path.as_str().as_ptr() as usize;
    (path, target.symbol.item_range)
}

/// The object a method is called on, where its class is not the one that declares the method.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::static_resolution) struct Receiver {
    method: Place,
    /// The method, or the outermost function around its class, whose names it can read.
    within: Place,
    /// `None` when the call does not tell it.
    class: Option<Place>,
}

impl Receiver {
    /// Whether `target` is the method or stands where it can read the names of the method.
    pub(super) fn is_around(self, target: Target<'_>) -> bool {
        let (path, range) = place(target);
        self.holds(path, range)
    }

    fn holds(self, path: usize, range: ByteRange) -> bool {
        self.within.0 == path && self.within.1.encloses(range)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Question {
    /// The address of the file's path.
    path: usize,
    asked: Asked,
    /// Whether the assignments of an attribute are being compared, which ends some of the
    /// lookups below.
    comparing: bool,
    importing: bool,
    /// What the method around the question is called on.
    receiver: Option<Receiver>,
    /// Whether only written types count.
    written: bool,
}

fn question(file: &File<'_>, asked: Asked, work: &Work) -> Question {
    let path = file.document.path.as_str().as_ptr() as usize;
    let holds = |receiver: &Receiver| {
        let range = asked.range();
        range.is_none_or(|range| receiver.holds(path, range))
    };
    Question {
        path,
        asked,
        comparing: work.python_comparing,
        importing: work.python_importing,
        receiver: work.python_called.filter(holds),
        written: work.python_written,
    }
}

/// How often lookups ended without an answer because of the place they were asked from. What
/// is found above such an end can differ from what another place finds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::static_resolution) struct Refusals {
    /// An expression whose type depends on it. It is refused only below itself.
    pub(in crate::static_resolution) cycles: usize,
    /// An incomplete class order cannot answer a later lookup.
    pub(in crate::static_resolution) cuts: usize,
}

/// A step that has to be read on its own.
#[derive(Debug)]
struct Awaited {
    path: ProjectPath,
    step: Step,
    question: Question,
}

const ANSWER_BYTES: usize = 2 * size_of::<(Question, Option<KeptValue>)>();

/// What the lookups of one file pass have found.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct Reads {
    /// The steps that hold wherever the pass asks for them.
    steps: BTreeMap<Question, Option<KeptValue>>,
    /// The classes that methods are called on.
    classes: BTreeMap<Place, KeptTarget>,
    /// Questions on this branch, including bindings and receiver lookups.
    active: BTreeSet<Question>,
    pub(super) order_steps: usize,
    pub(in crate::static_resolution) refusals: Refusals,
    /// Other answers below this outermost lookup.
    answers: BTreeMap<Question, Option<KeptValue>>,
    /// The outermost step and the ones it waits for, each before the one it waits for.
    open: BTreeSet<Question>,
    /// The awaited steps above a refusal, which hold until the outermost step is read.
    awaited_answers: BTreeMap<Question, (Option<KeptValue>, Refusals)>,
    /// The step every lookup up to the outermost step waits for.
    awaited: Option<Awaited>,
}

impl Reads {
    /// Whether the lookup that runs has to end, since it waits for a step.
    pub(in crate::static_resolution) const fn waits(&self) -> bool {
        self.awaited.is_some()
    }

    /// Forgets what holds inside the outermost lookup only, which has ended.
    pub(in crate::static_resolution) fn end(
        &mut self,
        scratch: &mut crate::resolution_budget::Scratch,
    ) {
        let temporary = self.answers.len();
        let steps = std::mem::take(&mut self.steps);
        let classes = std::mem::take(&mut self.classes);
        *self = Self {
            steps,
            classes,
            ..Self::default()
        };
        scratch.release(temporary * ANSWER_BYTES);
    }

    /// Restart the outermost lookup with its receiver and cycle guard intact.
    pub(in crate::static_resolution) fn discard(&mut self) {
        let classes = std::mem::take(&mut self.classes);
        let active = std::mem::take(&mut self.active);
        *self = Self {
            classes,
            active,
            ..Self::default()
        };
    }

    /// `method` called on an instance of `class`, or on what the call does not tell.
    pub(super) fn receiver(
        &mut self,
        method: Target<'_>,
        within: Target<'_>,
        class: Option<Target<'_>>,
    ) -> Receiver {
        let class = class.and_then(|class| {
            let at = place(class);
            if let Entry::Vacant(entry) = self.classes.entry(at) {
                entry.insert(class.kept()?);
            }
            Some(at)
        });
        Receiver {
            method: place(method),
            within: place(within),
            class,
        }
    }

    /// The inner `None` is an answer with no value.
    #[allow(clippy::option_option)]
    fn known(&mut self, question: Question) -> Option<Option<KeptValue>> {
        if let Some(known) = self
            .steps
            .get(&question)
            .or_else(|| self.answers.get(&question))
        {
            return Some(known.clone());
        }
        let (known, refused) = self.awaited_answers.get(&question)?;
        self.refusals.cycles += refused.cycles;
        self.refusals.cuts += refused.cuts;
        Some(known.clone())
    }

    /// Only answers independent of an active question hold elsewhere.
    fn keep(&mut self, question: Question, answer: Option<KeptValue>) {
        if let Asked::Step(_) = question.asked {
            self.steps.insert(question, answer);
        } else {
            self.answers.insert(question, answer);
        }
    }

    /// Keeps the answer of an awaited step, whatever was refused below it: without one, the
    /// steps that wait for it would ask for it again.
    fn keep_awaited(&mut self, question: Question, before: Refusals, answer: Option<KeptValue>) {
        let refused = Refusals {
            cycles: self.refusals.cycles - before.cycles,
            cuts: self.refusals.cuts - before.cuts,
        };
        if refused == Refusals::default() {
            self.steps.insert(question, answer);
        } else {
            self.awaited_answers.insert(question, (answer, refused));
        }
    }
}

/// A [`Value`] without a borrow of the sources.
#[derive(Clone, Debug)]
enum KeptValue {
    NoClass,
    Symbol(KeptTarget),
    Instance(KeptTarget),
    Checked {
        class: KeptTarget,
        checked: Vec<KeptTarget>,
    },
    Member {
        declaration: KeptTarget,
        assigned: KeptTarget,
        class: Option<KeptTarget>,
    },
    Module(String),
}

impl Value<'_> {
    fn kept(&self) -> Option<KeptValue> {
        Some(match self {
            Self::NoClass => KeptValue::NoClass,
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
                class,
            } => KeptValue::Member {
                declaration: declaration.kept()?,
                assigned: assigned.kept()?,
                class: match class {
                    Some(class) => Some(class.kept()?),
                    None => None,
                },
            },
            Self::Module(name) => KeptValue::Module(name.clone()),
        })
    }
}

impl<'source> Index<'source> {
    /// Runs one nested lookup, or repeats what it found before.
    ///
    /// Inside a step, none also stands for a lookup that waits for another step
    /// ([`Reads::waits`]).
    pub(super) fn python_once(
        &self,
        file: &File<'source>,
        asked: Asked,
        work: &mut Work,
        lookup: impl FnMut(&mut Work) -> Option<Value<'source>>,
    ) -> Option<Value<'source>> {
        if work.python_reads.waits() {
            return None;
        }
        let question = question(file, asked, work);
        if let Some(known) = work.python_reads.known(question) {
            return self.kept_value(&known?);
        }
        if work.python_reads.open.contains(&question) || !work.python_reads.active.insert(question)
        {
            work.python_reads.refusals.cycles += 1;
            return None;
        }
        let before = work.python_reads.refusals;
        if work.scratch.ready().is_none() {
            work.python_reads.active.remove(&question);
            return None;
        }
        let attempt = crate::resolution_budget::Lookup::start();
        let found = work.python_lookup(lookup);
        work.python_reads.active.remove(&question);
        // The outermost lookup has ended, and what it found with it.
        if work.python_depth == 0
            || work.python_reads.waits()
            || work.python_reads.refusals != before
            || attempt.refused()
        {
            return found;
        }
        let answer = match &found {
            Some(value) => value.kept().map(Some),
            None => Some(None),
        };
        if let Some(answer) = answer {
            let name = asked
                .range()
                .and_then(|at| file.text(at))
                .unwrap_or("binding");
            work.scratch
                .reserve(ANSWER_BYTES, file.document.path.as_str(), name)?;
            work.python_reads.keep(question, answer);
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
        self.python_step(file, Step::Name(range), work)
    }

    /// The class of the instance that `method`, which `class` declares, is running for.
    pub(super) fn python_own_receiver(
        &self,
        class: Target<'source>,
        method: Target<'source>,
        work: &Work,
    ) -> Option<Target<'source>> {
        match work.python_called {
            Some(receiver) if receiver.method == place(method) => {
                self.kept_target(work.python_reads.classes.get(&receiver.class?)?)
            }
            // The call of a method does not tell what a method around its class is called on.
            Some(receiver) if receiver.is_around(method) => None,
            _ => Some(class),
        }
    }

    pub(super) fn python_step(
        &self,
        file: &File<'source>,
        step: Step,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let asked = Asked::Step(step);
        self.python_once(file, asked, work, |work| {
            let question = question(file, asked, work);
            let reads = &mut work.python_reads;
            if reads.open.is_empty() {
                return self.python_outermost_step(file, step, work);
            }
            reads.awaited = Some(Awaited {
                path: file.document.path.clone(),
                step,
                question,
            });
            None
        })
    }

    fn python_read_step(
        &self,
        file: &File<'source>,
        step: Step,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        match step {
            Step::Integer(range) => self.python_integer_value(file, range, work),
            Step::Name(range) => self.python_name(file, range, work),
            Step::Called(receiver) => self.python_expression_value(file, receiver, work),
            Step::Returned(function) => self.python_returned(file, function, work),
        }
    }

    /// Reads a step inside no other one, and before it each step that a read stopped for.
    fn python_outermost_step(
        &self,
        file: &File<'source>,
        step: Step,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let attempt = crate::resolution_budget::Lookup::start();
        let outermost = question(file, Asked::Step(step), work);
        work.python_reads.open.insert(outermost);
        let mut found = self.python_read_step(file, step, work);
        while let Some(awaited) = work.python_reads.awaited.take() {
            work.scratch.ready()?;
            if attempt.refused() {
                return None;
            }
            self.python_awaited_steps(awaited, work);
            if attempt.refused() {
                return None;
            }
            work.scratch.ready()?;
            found = self.python_read_step(file, step, work);
        }
        work.python_reads.open.clear();
        let temporary = work.python_reads.awaited_answers.len();
        work.python_reads.awaited_answers.clear();
        work.scratch.release(temporary * ANSWER_BYTES);
        found
    }

    /// Reads `awaited`, and before it each step it waits for in turn. No step is awaited
    /// while it is open, and each gets an answer, so this ends.
    fn python_awaited_steps(&self, awaited: Awaited, work: &mut Work) {
        let around = (
            work.python_comparing,
            work.python_importing,
            work.python_called,
            work.python_written,
        );
        let attempt = crate::resolution_budget::Lookup::start();
        let mut open = vec![awaited];
        while let Some(next) = open.last() {
            if work.python_reads.open.insert(next.question) {
                let bytes = ANSWER_BYTES + size_of::<Awaited>() + next.path.as_str().len();
                let path = next.path.as_str();
                let name = next
                    .question
                    .asked
                    .range()
                    .and_then(|range| self.files.0.get(path)?.text(range))
                    .unwrap_or("binding");
                if work.scratch.reserve(bytes, path, name).is_none() {
                    break;
                }
            } else if work.scratch.ready().is_none() {
                break;
            }
            let before = work.python_reads.refusals;
            work.python_comparing = next.question.comparing;
            work.python_importing = next.question.importing;
            work.python_called = next.question.receiver;
            work.python_written = next.question.written;
            let found = self
                .files
                .names(next.path.as_str())
                .and_then(|file| self.python_read_step(file, next.step, work));
            if attempt.refused() {
                break;
            }
            if let Some(awaited) = work.python_reads.awaited.take() {
                open.push(awaited);
                continue;
            }
            let answer = found.and_then(|value| value.kept());
            let reads = &mut work.python_reads;
            reads.keep_awaited(next.question, before, answer);
            reads.open.remove(&next.question);
            let frame = size_of::<Awaited>() + next.path.as_str().len();
            open.pop();
            work.scratch.release(frame);
        }
        (
            work.python_comparing,
            work.python_importing,
            work.python_called,
            work.python_written,
        ) = around;
    }

    fn kept_value(&self, kept: &KeptValue) -> Option<Value<'source>> {
        Some(match kept {
            KeptValue::NoClass => Value::NoClass,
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
                class,
            } => Value::Member {
                declaration: self.kept_target(declaration)?,
                assigned: self.kept_target(assigned)?,
                class: match class {
                    Some(class) => Some(self.kept_target(class)?),
                    None => None,
                },
            },
            KeptValue::Module(name) => Value::Module(name.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Asked, KeptValue, Question, Value, Work};
    use crate::static_resolution::{resolve_by, tests::resolution_by};

    #[test]
    fn finished_python_lookups_release_their_temporary_answers() {
        resolution_by(
            "python",
            &[("app.py", "leaf()\n")],
            &[],
            &|graph, files, input| {
                resolve_by(graph, (files, &[]), input, |index, _, _| {
                    let file = index.files.get("app.py").expect("caller");
                    let asked = Asked::Class(file.facts.calls()[0].callee_range);
                    let bytes = 2 * size_of::<(Question, Option<KeptValue>)>();
                    crate::ResolutionBudget::new(bytes, || false).enter(|| {
                        let mut work = Work::new();
                        for _ in 0..3 {
                            let found = work.python_lookup(|work| {
                                index.python_once(file, asked, work, |_| Some(Value::NoClass))
                            });
                            assert!(matches!(found, Some(Value::NoClass)));
                            assert!(work.python_reads.answers.is_empty());
                            crate::resolution_budget::Scratch::new()
                                .reserve(bytes, "other.py", "leaf")
                                .expect("the next worker can use the whole reservation");
                        }
                    });
                })
            },
        );
    }
}
