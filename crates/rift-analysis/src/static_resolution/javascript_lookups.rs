//! The questions one pass over an ECMAScript file asks: which declaration a name or a call
//! has.
//!
//! The answer can depend on the ones of other names: a class on the base it extends, a
//! member on the class its receiver constructs, a call on the call that made its receiver.
//! Source can chain these without an end: `const a2 = a1.next(); const a3 = a2.next();`. Every
//! answer is kept until the pass ends, so a link asks for the answer of the one before it.
//!
//! Each unanswered child goes on a work list. Its caller runs again once
//! that child has answered. No partial answer survives a suspended attempt.
//!
//! Source can also write a circle (`class A extends A.B {}`), whose answer would depend on
//! where it is entered. A question that meets one, itself or through another one, is answered
//! from its site until an active question repeats. Which questions these are follows from the
//! source alone, and so no answer depends on the sites before it.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ProjectPath, ReferenceRole};
use rift_syntax::{ByteRange, StaticCall};

use super::kept_target::KeptTarget;
use super::{File, Index, Target, Work};

/// Read bound for one iterative type walk, including any cyclic lookup it enters.
const READ_MAX: usize = 1 << 16;

/// What a question asks for the declaration of.
#[derive(Clone, Copy, Debug)]
pub(super) enum Site {
    Name(ByteRange, ReferenceRole),
    Call(StaticCall),
}

/// A question by the address of the path of its file, its range, and the role of a name. The
/// sources stay in place while the index that reads them lives.
type Question = (usize, ByteRange, Option<u8>);

/// Why the questions that are being answered have to end.
#[derive(Debug)]
enum Stop {
    /// They wait for this one, which has to be answered first.
    Awaits(ProjectPath, Site),
    /// One of them depends on itself, or on a question that does.
    Circle,
}

#[derive(Debug)]
enum Answer {
    Known(Option<KeptTarget>),
    /// The question meets a circle.
    Circle,
}

/// What one pass has read.
#[derive(Debug, Default)]
pub(super) struct Reads {
    answers: BTreeMap<Question, Answer>,
    /// The questions that are being answered or wait for one that is.
    open: BTreeSet<Question>,
    stopped: Option<Stop>,
    circle: CircleReads,
    /// How many questions were read and not taken from the answers.
    pub(super) read: usize,
}

/// What the outermost question that meets a circle has read below it.
#[derive(Debug, Default)]
struct CircleReads {
    read: usize,
    active: BTreeSet<Question>,
    answers: BTreeMap<Question, Option<KeptTarget>>,
}

impl Work {
    /// An iterative type walk shares the read limit of a cyclic lookup. Stop
    /// immediately when the resolver discards this attempt or awaits another site.
    pub(super) fn javascript_walk_step(&mut self, start: usize) -> bool {
        if self.javascript_reads.stopped.is_some() {
            return false;
        }
        if self.javascript_reads.circle.read >= READ_MAX
            || self.used.saturating_sub(start) >= READ_MAX
        {
            // The caller must refuse the unfinished publication, even if a different
            // branch can still supply an answer to the current question.
            let _ = self.scratch.refuse::<()>();
            return false;
        }
        self.charge();
        true
    }
}

impl<'source> Index<'source> {
    /// The declaration a name or a call has. Inside another question, none also stands for an
    /// answer that one has to wait for.
    pub(super) fn javascript_answer(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if !work.javascript_reads.circle.active.is_empty() {
            return self.answer_in_circle(file, site, work);
        }
        let reads = &mut work.javascript_reads;
        if reads.stopped.is_some() {
            return None;
        }
        let question = question(file, site);
        let is_outermost = reads.open.is_empty();
        match reads.answers.get(&question) {
            Some(Answer::Known(known)) => return self.kept_target(known.as_ref()?),
            Some(Answer::Circle) if is_outermost => return self.answer_circle(file, site, work),
            Some(Answer::Circle) => {
                reads.stopped = Some(Stop::Circle);
                return None;
            }
            None if is_outermost => return self.answer_outermost(file, site, work),
            None => {}
        }
        if reads.open.contains(&question) {
            reads.stopped = Some(Stop::Circle);
            return None;
        }
        reads.stopped = Some(Stop::Awaits(file.document.path.clone(), site));
        None
    }

    /// Answers `site`, and before it each question that an attempt stopped for.
    fn answer_outermost(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut waiting = vec![(file, site)];
        while let Some(&(asker, asked)) = waiting.last() {
            work.scratch.take(0)?;
            let found = self.read_answer(asker, asked, work);
            let reads = &mut work.javascript_reads;
            let next = match reads.stopped.take() {
                None => {
                    waiting.pop();
                    if waiting.is_empty() {
                        return found;
                    }
                    continue;
                }
                Some(Stop::Awaits(path, next)) => {
                    let holder = self.files.place(path.as_str());
                    holder.map(|holder| (holder, next))
                }
                Some(Stop::Circle) => None,
            };
            let Some(next) = next else {
                break;
            };
            reads.open.insert(question(asker, asked));
            waiting.push(next);
        }
        let reads = &mut work.javascript_reads;
        reads.open.clear();
        for (asker, asked) in waiting {
            reads.answers.insert(question(asker, asked), Answer::Circle);
        }
        self.answer_circle(file, site, work)
    }

    /// Reads the answer of one question and keeps it, unless the read had to stop.
    fn read_answer(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let question = question(file, site);
        let reads = &mut work.javascript_reads;
        work.scratch.take(
            3 * size_of::<(Question, Answer)>()
                + size_of::<Site>()
                + file.document.path.as_str().len(),
        )?;
        reads.read += 1;
        reads.open.insert(question);
        let found = self.read_site(file, site, work);
        let reads = &mut work.javascript_reads;
        reads.open.remove(&question);
        // A target without a place among its symbols cannot be kept.
        let kept = found.map(Target::kept);
        if matches!(kept, Some(None)) && reads.stopped.is_none() {
            reads.stopped = Some(Stop::Circle);
        }
        match reads.stopped {
            Some(Stop::Awaits(..)) => return None,
            Some(Stop::Circle) => {
                reads.answers.insert(question, Answer::Circle);
                return None;
            }
            None => {}
        }
        reads
            .answers
            .insert(question, Answer::Known(kept.flatten()));
        found
    }

    fn read_site(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        match site {
            Site::Name(range, role) => self.read_javascript_target(file, range, role, work),
            Site::Call(call) => self.read_javascript_call(file, &call, work),
        }
    }

    /// Answers a question that meets a circle, from its site. What it reads ends with it, so
    /// the answer depends on the site alone.
    fn answer_circle(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut pending = vec![(file, site)];
        let mut scratch = crate::resolution_budget::Scratch::new();
        let result = loop {
            let &(holder, asked) = pending.last()?;
            if scratch.take(0).is_none() {
                break None;
            }
            let key = question(holder, asked);
            work.javascript_reads.circle.active.insert(key);
            work.javascript_reads.circle.read += 1;
            work.javascript_reads.read += 1;
            let found = self.read_site(holder, asked, work);
            let reads = &mut work.javascript_reads;
            if let Some(Stop::Awaits(path, child)) = reads.stopped.take() {
                let Some(next) = self.files.names(path.as_str()) else {
                    break scratch.refuse();
                };
                if scratch
                    .take(
                        4 * size_of::<(Question, Answer)>()
                            + size_of::<Site>()
                            + path.as_str().len(),
                    )
                    .is_none()
                {
                    break None;
                }
                pending.push((next, child));
                continue;
            }
            reads.circle.active.remove(&key);
            pending.pop();
            if pending.is_empty() {
                break found;
            }
            let answer = match found {
                None => None,
                Some(target) => match target.kept() {
                    Some(kept) => Some(kept),
                    None => break scratch.refuse(),
                },
            };
            reads.circle.answers.insert(key, answer);
        };
        work.javascript_reads.circle = CircleReads::default();
        result
    }

    /// A back edge closes this branch. Other branches can still establish a target.
    fn answer_in_circle(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let reads = &mut work.javascript_reads;
        let key = question(file, site);
        if let Some(answer) = reads.circle.answers.get(&key) {
            return self.kept_target(answer.as_ref()?);
        }
        if !reads.circle.active.contains(&key) && reads.stopped.is_none() {
            reads.stopped = Some(Stop::Awaits(file.document.path.clone(), site));
        }
        None
    }
}

fn question(file: &File<'_>, site: Site) -> Question {
    let (range, role) = match site {
        Site::Name(range, role) => (range, Some(role as u8)),
        Site::Call(call) => (call.range, None),
    };
    (file.document.path.as_str().as_ptr() as usize, range, role)
}

#[cfg(test)]
mod tests {
    use super::{READ_MAX, Stop, Work};

    #[test]
    fn unfinished_alias_walk_refuses_the_publication() {
        let budget = crate::ResolutionBudget::new(1024, || false);
        let result = budget.checked(|| {
            let mut work = Work::new();
            work.javascript_reads.circle.read = READ_MAX;
            assert!(!work.javascript_walk_step(0));
        });
        assert_eq!(
            result.expect_err("unfinished walk").slug(),
            rift_error::errors::core::server_memory_limit::SLUG
        );
    }

    #[test]
    fn alias_walk_obeys_the_question_limit_and_stops_with_its_lookup() {
        let mut work = Work::new();
        work.used = READ_MAX - 1;
        assert!(work.javascript_walk_step(0));
        assert!(!work.javascript_walk_step(0));
        let next = work.used;
        assert!(work.javascript_walk_step(next));
        work.javascript_reads.stopped = Some(Stop::Circle);
        assert!(!work.javascript_walk_step(next));
    }
}
