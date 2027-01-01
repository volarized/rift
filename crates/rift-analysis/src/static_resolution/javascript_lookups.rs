//! The questions one pass over an ECMAScript file asks: which declaration a name or a call
//! has.
//!
//! The answer can depend on the ones of other names: a class on the base it extends, a
//! member on the class its receiver constructs, a call on the call that made its receiver.
//! Source can chain these without an end: `const a2 = a1.next(); const a3 = a2.next();`. A
//! link keeps the answer of the one before it. Standalone reads and writes with no children
//! need no retained answer.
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
use crate::resolution_budget::{Lookup, Scratch};

/// Read bound for one iterative type walk, including any cyclic lookup it enters.
const READ_MAX: usize = 1 << 16;

/// What a question asks for the declaration of.
#[derive(Clone, Copy, Debug)]
pub(super) enum Site {
    Name(ByteRange, ReferenceRole),
    Call(StaticCall),
}

impl Site {
    fn name(self, file: &File<'_>) -> ByteRange {
        let range = match self {
            Self::Name(range, _) => range,
            Self::Call(call) => match call.callee {
                rift_syntax::StaticCallee::Member { member, .. } => return member,
                _ => call.callee_range,
            },
        };
        file.members
            .get(&range)
            .copied()
            .flatten()
            .and_then(|member| member.member)
            .unwrap_or(range)
    }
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
    pub(super) fn javascript_walk_step(&mut self, start: usize, path: &str, name: &str) -> bool {
        if self.javascript_reads.stopped.is_some() {
            return false;
        }
        if self.javascript_reads.circle.read >= READ_MAX
            || self.used.saturating_sub(start) >= READ_MAX
        {
            self.scratch.refuse(path, name, READ_MAX, "steps");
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
        let attempt = Lookup::start();
        let circle = match reads.answers.get(&question) {
            Some(Answer::Known(known)) => return self.kept_target(known.as_ref()?),
            Some(Answer::Circle) if is_outermost => true,
            Some(Answer::Circle) => {
                reads.stopped = Some(Stop::Circle);
                return None;
            }
            None if is_outermost => false,
            None => {
                reads.stopped = Some(if reads.open.contains(&question) {
                    Stop::Circle
                } else {
                    Stop::Awaits(file.document.path.clone(), site)
                });
                return None;
            }
        };
        let answer = work.with_cached_answers(|work| {
            if circle && work.javascript_reads.answers.contains_key(&question) {
                self.answer_circle(file, site, work)
            } else {
                self.answer_outermost(file, site, work)
            }
        });
        if attempt.refused() {
            // Neither a suspended parent nor an answer obtained after one
            // of its children failed is valid for the next lookup.
            work.discard_answers();
            return None;
        }
        answer
    }

    /// Answers `site`, and before it each question that an attempt stopped for.
    fn answer_outermost(
        &self,
        file: &File<'source>,
        site: Site,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let attempt = Lookup::start();
        let mut waiting = vec![(file, site)];
        while let Some(&(asker, asked)) = waiting.last() {
            work.scratch.ready()?;
            let found = self.read_answer(asker, asked, work);
            if attempt.refused() {
                return None;
            }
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
        let fresh = reads.open.insert(question);
        let leaf = fresh
            && reads.open.len() == 1
            && matches!(
                site,
                Site::Name(_, ReferenceRole::Read | ReferenceRole::Write)
            );
        let bytes = 3 * size_of::<(Question, Answer)>()
            + size_of::<Site>()
            + file.document.path.as_str().len();
        // A suspended parent has paid for its slot already.
        if fresh && !leaf {
            work.scratch.at(bytes, file, site.name(file))?;
        }
        reads.read += 1;
        let found = self.read_site(file, site, work);
        let reads = &mut work.javascript_reads;
        reads.open.remove(&question);
        if leaf {
            // No pending question can use this answer. In particular a
            // loop update has a read and a write at every distinct site.
            if reads.stopped.is_none() {
                return found;
            }
            work.scratch.at(bytes, file, site.name(file))?;
        }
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
        let attempt = Lookup::start();
        let mut pending = vec![(file, site)];
        let mut scratch = Scratch::new();
        let result = loop {
            let &(holder, asked) = pending.last()?;
            if scratch.ready().is_none() {
                break None;
            }
            let key = question(holder, asked);
            work.javascript_reads.circle.active.insert(key);
            work.javascript_reads.circle.read += 1;
            work.javascript_reads.read += 1;
            let found = self.read_site(holder, asked, work);
            if attempt.refused() {
                break None;
            }
            let reads = &mut work.javascript_reads;
            if let Some(Stop::Awaits(path, child)) = reads.stopped.take() {
                let Some(next) = self.files.names(path.as_str()) else {
                    break None;
                };
                if scratch
                    .at(
                        4 * size_of::<(Question, Answer)>()
                            + size_of::<Site>()
                            + path.as_str().len(),
                        next,
                        child.name(next),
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
                    None => break None,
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
    use crate::static_resolution::{resolve_by, tests::resolution_by};

    #[test]
    fn unfinished_alias_walk_only_refuses_its_own_question() {
        let budget = crate::ResolutionBudget::new(1024, || false);
        budget
            .checked(|| {
                let mut work = Work::new();
                let attempt = super::Lookup::start();
                work.javascript_reads.circle.read = READ_MAX;
                assert!(!work.javascript_walk_step(0, "a.ts", "A"));
                assert!(attempt.refused());
                work.javascript_reads.circle.read = 0;
                let next = super::Lookup::start();
                assert!(work.javascript_walk_step(0, "a.ts", "B"));
                assert!(!next.refused());
            })
            .expect("publish other questions");
    }

    #[test]
    fn alias_walk_obeys_the_question_limit_and_stops_with_its_lookup() {
        let mut work = Work::new();
        work.used = READ_MAX - 1;
        assert!(work.javascript_walk_step(0, "a.ts", "A"));
        assert!(!work.javascript_walk_step(0, "a.ts", "A"));
        let next = work.used;
        assert!(work.javascript_walk_step(next, "a.ts", "A"));
        work.javascript_reads.stopped = Some(Stop::Circle);
        assert!(!work.javascript_walk_step(next, "a.ts", "A"));
    }

    #[test]
    fn loop_updates_need_no_retained_answers_per_iteration() {
        let code = "for (let i = 0; i < 1; i++) {}\n".repeat(256);
        resolution_by(
            "javascript",
            &[("src/index.js", &code)],
            &[],
            &|graph, files, input| {
                resolve_by(graph, (files, &[]), input, |index, _, _| {
                    let file = index.files.get("src/index.js").expect("loop file");
                    let budget = crate::ResolutionBudget::new(1, || false);
                    budget
                        .checked(|| {
                            let mut work = Work::new();
                            let attempt = super::Lookup::start();
                            let mut count = 0;
                            for reference in file.facts.references() {
                                if file.text(reference.target) == Some("i") {
                                    count += 1;
                                    index.javascript_target(
                                        file,
                                        reference.target,
                                        reference.role,
                                        &mut work,
                                    );
                                }
                            }
                            assert_eq!(count, 3 * 256);
                            assert!(!attempt.refused());
                            assert!(work.javascript_reads.answers.is_empty());
                        })
                        .expect("independent names fit");
                })
            },
        );
    }

    #[test]
    fn a_refused_child_does_not_block_the_next_call_in_the_same_file() {
        let source =
            "function first() {} function second() {} export function run() { first(); second(); }";
        resolution_by(
            "javascript",
            &[("src/index.js", source)],
            &[],
            &|graph, files, input| {
                resolve_by(graph, (files, &[]), input, |index, _, _| {
                    let file = index.files.get("src/index.js").expect("caller");
                    let calls = file.facts.calls();
                    let budget = crate::ResolutionBudget::new(4096, || false);
                    budget
                        .checked(|| {
                            let mut work = Work::new();
                            let mut busy = super::Scratch::new();
                            let one = 3 * size_of::<(super::Question, super::Answer)>()
                                + size_of::<super::Site>()
                                + file.document.path.as_str().len();
                            busy.reserve(4096 - one, "other.js", "busy")
                                .expect("leave space for the parent");
                            let attempt = super::Lookup::start();
                            assert!(index.javascript_call(file, &calls[0], &mut work).is_none());
                            assert!(attempt.refused());
                            assert!(work.javascript_reads.open.is_empty());
                            assert!(work.javascript_reads.answers.is_empty());
                            drop(busy);
                            let target = index
                                .javascript_call(file, &calls[1], &mut work)
                                .expect("second call");
                            assert_eq!(target.symbol.name, "second");
                        })
                        .expect("publish other calls");
                })
            },
        );
    }

    #[test]
    fn finished_javascript_lookups_make_room_for_the_next_call() {
        let source =
            "function first() {} function second() {} export function run() { first(); second(); }";
        resolution_by(
            "javascript",
            &[("src/index.js", source)],
            &[],
            &|graph, files, input| {
                resolve_by(graph, (files, &[]), input, |index, _, _| {
                    let file = index.files.get("src/index.js").expect("caller");
                    let one = 3 * size_of::<(super::Question, super::Answer)>()
                        + size_of::<super::Site>()
                        + file.document.path.as_str().len();
                    crate::ResolutionBudget::new(2 * one, || false).enter(|| {
                        let mut work = Work::new();
                        let attempt = super::Lookup::start();
                        let names = file
                            .facts
                            .calls()
                            .iter()
                            .map(|call| {
                                index
                                    .javascript_call(file, call, &mut work)
                                    .expect("one call and its callee fit")
                                    .symbol
                                    .name
                                    .as_str()
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(names, ["first", "second"]);
                        assert!(!attempt.refused());
                    });
                })
            },
        );
    }

    #[test]
    fn refused_lookup_warns_once_per_javascript_member() {
        let source = "export function run(obj) { obj/*1*/.go(); obj/*2*/.go(); }";
        resolution_by(
            "javascript",
            &[("src/index.js", source)],
            &[],
            &|graph, files, input| {
                resolve_by(graph, (files, &[]), input, |index, _, _| {
                    let file = index.files.get("src/index.js").expect("caller");
                    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
                        .capture("warn")
                        .install()
                        .expect("capture warnings");
                    crate::ResolutionBudget::new(1, || false).enter(|| {
                        let mut work = Work::new();
                        assert_eq!(file.facts.calls().len(), 2);
                        for call in file.facts.calls() {
                            assert!(index.javascript_call(file, call, &mut work).is_none());
                            assert!(
                                index
                                    .javascript_target(
                                        file,
                                        call.callee_range,
                                        rift_core::ReferenceRole::Call,
                                        &mut work
                                    )
                                    .is_none()
                            );
                        }
                    });
                    let warnings = drain.queued_records();
                    assert_eq!(warnings.len(), 1, "{warnings:?}");
                    assert_eq!(warnings[0].operation(), "analysis.lookup_limit");
                    let fields: serde_json::Value =
                        serde_json::from_str(warnings[0].fields()).expect("fields");
                    assert_eq!(fields["name"], "go");
                })
            },
        );
    }

    #[test]
    fn a_circle_past_the_type_walk_bound_can_still_answer_a_call() {
        let source = "function leaf() {} export function run() { leaf(); }";
        resolution_by(
            "javascript",
            &[("src/index.js", source)],
            &[],
            &|graph, files, input| {
                resolve_by(graph, (files, &[]), input, |index, _, _| {
                    let file = index.files.get("src/index.js").expect("caller");
                    let site = super::Site::Call(file.facts.calls()[0]);
                    let mut work = Work::new();
                    // Only type walks count these reads. The call itself has room.
                    work.javascript_reads.circle.read = READ_MAX;
                    let attempt = super::Lookup::start();
                    let target = index.answer_circle(file, site, &mut work).expect("callee");
                    assert_eq!(target.symbol.name, "leaf");
                    assert!(!attempt.refused());
                })
            },
        );
    }
}
