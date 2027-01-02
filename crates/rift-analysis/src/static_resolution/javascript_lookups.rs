//! The questions one pass over an ECMAScript file asks: which declaration a name or a call
//! has.
//!
//! The answer can depend on the ones of other names: a class on the base it extends, a
//! member on the class its receiver constructs, a call on the call that made its receiver.
//! Source can chain these without an end: `const a2 = a1.next(); const a3 = a2.next();`. Every
//! answer is kept until the pass ends, so a link asks for the answer of the one before it.
//!
//! The stack holds a bounded part of a chain and not all of it. The question that does not
//! fit ends the ones that wait for it, is answered on its own, and they are asked again. None
//! of them keeps an answer from the attempt that ended.
//!
//! Source can also write a circle (`class A extends A.B {}`), whose answer would depend on
//! where it is entered. A question that meets one, itself or through another one, is answered
//! from its site within fixed bounds each time. Which questions these are follows from the
//! source alone, and so no answer depends on the sites before it.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ProjectPath, ReferenceRole};
use rift_syntax::{ByteRange, StaticCall};

use super::kept_target::KeptTarget;
use super::{File, Index, Target, Work};

/// How many questions and lookups run inside one another before the next question is answered
/// on its own. It bounds the stack and not the chain.
const LEVELS_MAX: usize = 48;

/// How many names and calls a question that meets a circle follows into each other. The
/// sixteen levels of `Work::javascript_lookup` each hold at most a call, its callee and a
/// type, so this ends only chains that have no such level.
const NESTED_MAX: usize = 48;

/// How many names and calls a question that meets a circle reads in all. The most a written
/// source needs is one for each write of a member in its file.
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

/// A nested question of a circle, and how deep it lies. The last two decide where the reads
/// below it end, so an answer holds only there.
type CircleRead = (Question, usize, u8);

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
    /// How many questions and lookups run around the innermost question.
    levels: usize,
    stopped: Option<Stop>,
    circle: CircleReads,
    /// How many questions were read and not taken from the answers.
    pub(super) read: usize,
}

/// What the outermost question that meets a circle has read below it.
#[derive(Debug, Default)]
struct CircleReads {
    nested: usize,
    read: usize,
    answers: BTreeMap<CircleRead, Option<KeptTarget>>,
}

impl Work {
    /// An iterative type walk shares the read limit of a cyclic lookup. Stop
    /// immediately when the resolver discards this attempt or awaits another site.
    pub(super) fn javascript_walk_step(&mut self, start: usize) -> bool {
        if self.javascript_reads.stopped.is_some()
            || self.javascript_reads.circle.read >= READ_MAX
            || self.used.saturating_sub(start) >= READ_MAX
        {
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
        if work.javascript_reads.circle.nested > 0 {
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
        if reads.levels + usize::from(work.javascript_depth) >= LEVELS_MAX {
            reads.stopped = Some(Stop::Awaits(file.document.path.clone(), site));
            return None;
        }
        self.read_answer(file, site, work)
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
        // The lookups around the question count for the stack and not for the question.
        let depth = std::mem::take(&mut work.javascript_depth);
        let reads = &mut work.javascript_reads;
        let levels = reads.levels;
        reads.levels += usize::from(depth) + 1;
        reads.read += 1;
        let read = reads.read;
        reads.open.insert(question);
        let found = self.read_site(file, site, work);
        work.javascript_depth = depth;
        let reads = &mut work.javascript_reads;
        reads.levels = levels;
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
        // An answer that follows from no other one is as fast to read again as to find.
        if !reads.open.is_empty() || reads.read > read {
            let answer = Answer::Known(kept.flatten());
            reads.answers.insert(question, answer);
        }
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
        work.javascript_reads.circle.nested = 1;
        work.javascript_reads.read += 1;
        let found = self.read_site(file, site, work);
        let circle = std::mem::take(&mut work.javascript_reads.circle);
        // A write of a member that was not read would count as no write of it, so a question
        // that used up its reads has no answer.
        found.filter(|_| circle.read < READ_MAX)
    }

    /// Answers a question below one that meets a circle. Each runs once at its depth, and one
    /// past the bounds has no answer.
    fn answer_in_circle(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let circle = &mut work.javascript_reads.circle;
        let nested = circle.nested;
        let read = (question(file, site), nested, work.javascript_depth);
        if let Some(known) = circle.answers.get(&read) {
            return self.kept_target(known.as_ref()?);
        }
        if nested >= NESTED_MAX || circle.read >= READ_MAX {
            return None;
        }
        circle.nested += 1;
        circle.read += 1;
        work.javascript_reads.read += 1;
        let found = self.read_site(file, site, work);
        let circle = &mut work.javascript_reads.circle;
        circle.nested = nested;
        let answer = match found {
            Some(target) => target.kept().map(Some),
            None => Some(None),
        };
        if let Some(answer) = answer {
            circle.answers.insert(read, answer);
        }
        found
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
