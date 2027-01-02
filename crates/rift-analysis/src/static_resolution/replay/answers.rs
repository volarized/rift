//! What the Rust tables answered to the recorded questions, for the tables that every
//! publication builds anew.
//!
//! Such a table cannot name the rows an edit changed. After an edit of a declaration each
//! asked key is therefore looked up once in the new tables and compared with the answer
//! held here, which takes time with the number of asked keys. A table whose update names
//! its changed rows (`ChangedRows::covers`) is left out.
//!
//! The answers stand beside the parts of the index of askers, each with the position of its
//! question there, so nothing is hashed to find them. A question without an answer takes no
//! room: how the questions fall into parts differs from one index to the next, and what the
//! answers cost must not.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::askers::{AskerId, Askers, Form, Question, Stage};
use super::changed_rows::ChangedRows;
use super::lookups::{Answering, Cell, TableName, written_out};
use super::shared_map::position;
use crate::static_resolution::rust::always_listed;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    /// No row at the key, or no path below the prefix.
    Nothing,
    /// The row, every row, or no cells where only the presence was asked.
    Found(Arc<[Cell]>),
}

impl Answer {
    fn presence(found: bool) -> Self {
        if found {
            Self::Found(Arc::default())
        } else {
            Self::Nothing
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Nothing => 0,
            Self::Found(cells) => cells
                .iter()
                .fold(std::mem::size_of_val(cells.as_ref()), |bytes, cell| {
                    bytes.saturating_add(cell.heap_bytes())
                }),
        }
    }
}

/// The answer of the finished tables; `None` when `tables` does not have the one asked.
fn answer<'table>(
    question: &Question,
    tables: &impl Fn(TableName) -> Option<&'table dyn Answering>,
) -> Option<Answer> {
    let form = question
        .form()
        .filter(|form| form.stage == Stage::FINISHED)?;
    let table = tables(form.table)?;
    Some(match question {
        Question::Row(_, key) => table.row_at(key).map_or(Answer::Nothing, |row| {
            Answer::Found(written_out(row).into())
        }),
        Question::Present(_, key) => Answer::presence(table.row_at(key).is_some()),
        Question::Below(_, prefix) => Answer::presence(table.below(prefix)),
        Question::Whole(_) => Answer::Found(table.every_row().into()),
        Question::Package(_)
        | Question::File(_)
        | Question::Part(_)
        | Question::Tree(_)
        | Question::Export(..)
        | Question::Result(..)
        | Question::Module(..)
        | Question::Declaration(..)
        | Question::Bindings(_)
        | Question::Any(_)
        | Question::Unit(_)
        | Question::Unplaced(_)
        | Question::Unlisted(_) => {
            return None;
        }
    })
}

/// The answers to the questions of one part of the index, or none when no question of the
/// part was put to a Rust table.
#[derive(Debug, Default)]
struct Part {
    /// By ascending position of the question in the part of the index. A question is missing
    /// when it is not about a Rust table, or when no table was there to ask again.
    answers: Box<[(usize, Answer)]>,
    bytes: usize,
}

impl Part {
    /// `unasked` stands for every part without an answer.
    fn new(answers: Box<[(usize, Answer)]>, unasked: &Arc<Self>) -> Arc<Self> {
        if answers.is_empty() {
            return Arc::clone(unasked);
        }
        let bytes = answers.iter().fold(
            std::mem::size_of_val(answers.as_ref()),
            |bytes, (_, answer)| bytes.saturating_add(answer.heap_bytes()),
        );
        Arc::new(Self { answers, bytes })
    }

    /// The answer to the question at `position` in the part of the index.
    fn get(&self, position: usize) -> Option<&Answer> {
        let found = self.answers.binary_search_by_key(&position, |(at, _)| *at);
        found.ok().map(|found| &self.answers[found].1)
    }
}

/// The questions the tables answer differently from the publication before.
#[derive(Debug, Default)]
pub(super) struct Differing {
    /// The steps that asked them.
    pub(super) steps: BTreeSet<AskerId>,
    parts: BTreeSet<usize>,
    /// The addresses of the questions in the earlier index.
    questions: BTreeSet<usize>,
    /// The forms that were left out, when the tables were compared at all.
    covered: Option<BTreeSet<Form>>,
}

fn address(question: &Arc<Question>) -> usize {
    Arc::as_ptr(question).addr()
}

/// The forms whose answers left the results of the passes too little room.
#[derive(Clone, Debug)]
struct GivenUp {
    /// The bytes the answers of each form took.
    forms: BTreeMap<Form, usize>,
    /// The bytes of the other answers then.
    others: usize,
    /// How many files the publication had then.
    files: usize,
}

/// The answers to every question of one index of askers.
#[derive(Clone, Debug)]
pub(super) struct Answers {
    parts: Box<[Arc<Part>]>,
    bytes: usize,
    /// The forms whose rows a list named in the last comparison, and before the first one
    /// those that every list names. Their answers were not followed, so what is held for
    /// them says nothing.
    unheld: BTreeSet<Form>,
    /// The forms without answers for lack of room. After an edit of a declaration each step
    /// that asked one of them runs again.
    given_up: Option<GivenUp>,
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            parts: Box::default(),
            bytes: 0,
            unheld: always_listed(),
            given_up: None,
        }
    }
}

impl Answers {
    /// Puts each question of `askers` that no list of `rows` covers to `tables` again.
    /// `self` holds the answers to the questions of the same index. A question of a form
    /// that was given up counts as answered differently.
    #[rift_tracing::timed("analysis.static_rust_lookup_check", component = "analysis")]
    pub(super) fn compare<'table>(
        &self,
        askers: &Askers,
        rows: &ChangedRows,
        tables: impl Fn(TableName) -> Option<&'table dyn Answering> + Sync,
    ) -> Differing {
        let parts = askers.asked().parts();
        let compare = |at: usize| {
            let held = self.parts.get(at);
            let mut differing = Vec::new();
            let mut unknown = BTreeSet::<AskerId>::new();
            for (position, (_, question, numbers)) in parts[at].iter().enumerate() {
                let Some(form) = question.form().filter(|form| !rows.covers(*form)) else {
                    continue;
                };
                if self.gave_up(form) {
                    unknown.extend(numbers.as_slice());
                    continue;
                }
                let Some(now) = answer(question, &tables) else {
                    continue;
                };
                let held = held.filter(|_| !self.unheld.contains(&form));
                if held.and_then(|held| held.get(position)) != Some(&now) {
                    differing.push((at, address(question), numbers.as_slice()));
                }
            }
            (differing, unknown)
        };
        let mut found = Differing {
            covered: Some(rows.covered().clone()),
            ..Differing::default()
        };
        for (differing, unknown) in each_part(parts.len(), compare) {
            found.steps.extend(unknown);
            for (at, question, steps) in differing {
                found.parts.insert(at);
                found.questions.insert(question);
                found.steps.extend(steps);
            }
        }
        found
    }

    /// The answers to the questions of `askers`, which follows the index `earlier` that
    /// `self` belongs to. Only parts with other questions or with one of `differing` are
    /// gone through, and only new and differing questions are put to `tables`.
    pub(super) fn following<'table>(
        &self,
        earlier: &Askers,
        askers: &Askers,
        differing: &Differing,
        tables: impl Fn(TableName) -> Option<&'table dyn Answering> + Sync,
    ) -> Self {
        let unheld = differing.covered.as_ref().unwrap_or(&self.unheld);
        let (before, now) = (earlier.asked().parts(), askers.asked().parts());
        let unasked = Arc::new(Part::default());
        let follow = |at: usize| {
            let held = self.parts.get(at);
            if let Some(held) = held
                && Arc::ptr_eq(&before[at], &now[at])
                && !differing.parts.contains(&at)
            {
                return Arc::clone(held);
            }
            let kept = |hash: u64, question: &Arc<Question>| {
                let position = position(&before[at], hash, &**question)?;
                let (_, earlier, _) = &before[at][position];
                if differing.questions.contains(&address(earlier)) {
                    return None;
                }
                held?.get(position).cloned()
            };
            let answers = now[at]
                .iter()
                .enumerate()
                .filter_map(|(position, (hash, question, _))| {
                    let form = question.form()?;
                    if unheld.contains(&form) || self.gave_up(form) {
                        return None;
                    }
                    let found = kept(*hash, question).or_else(|| answer(question, &tables))?;
                    Some((position, found))
                })
                .collect();
            Part::new(answers, &unasked)
        };
        let mut following = Self {
            unheld: unheld.clone(),
            given_up: self.given_up.clone(),
            ..Self::default()
        };
        following.set_parts(each_part(now.len(), follow));
        following
    }

    fn set_parts(&mut self, parts: Vec<Arc<Part>>) {
        self.bytes = parts
            .iter()
            .fold(0_usize, |bytes, part| bytes.saturating_add(part.bytes));
        self.parts = parts.into_boxed_slice();
    }

    fn gave_up(&self, form: Form) -> bool {
        let given_up = self.given_up.as_ref();
        given_up.is_some_and(|given_up| given_up.forms.contains_key(&form))
    }

    /// Gives up the answers of single forms, those that take the most first, until the rest
    /// takes at most `maximum` bytes. `askers` is the index `self` belongs to, and `files`
    /// how many files the publication has.
    ///
    /// This walks every answer, but only in a publication whose answers left no room.
    pub(super) fn give_up(&mut self, askers: &Askers, maximum: usize, files: usize) {
        let asked = askers.asked().parts();
        let mut held = BTreeMap::<Form, usize>::new();
        for (part, asked) in self.parts.iter().zip(asked) {
            for (position, answer) in &part.answers {
                let (_, question, _) = &asked[*position];
                if let Some(form) = question.form() {
                    let bytes = held.entry(form).or_default();
                    *bytes = bytes.saturating_add(answer.heap_bytes());
                }
            }
        }
        let mut largest = held.into_iter().collect::<Vec<_>>();
        largest.sort_unstable_by_key(|&(form, bytes)| (Reverse(bytes), form));
        let earlier = self.given_up.take();
        let mut forms = earlier.map_or_else(BTreeMap::new, |earlier| earlier.forms);
        let mut others = self.bytes;
        for (form, bytes) in largest {
            if others <= maximum {
                break;
            }
            others = others.saturating_sub(bytes);
            forms.insert(form, bytes);
        }
        self.given_up = (!forms.is_empty()).then_some(GivenUp {
            forms,
            others,
            files,
        });
        let unasked = Arc::new(Part::default());
        let without = |at: usize| {
            let answers = self.parts[at].answers.iter().filter(|(position, _)| {
                let (_, question, _) = &asked[at][*position];
                question.form().is_some_and(|form| !self.gave_up(form))
            });
            Part::new(answers.cloned().collect(), &unasked)
        };
        let parts = each_part(self.parts.len(), without);
        self.set_parts(parts);
    }

    /// Nothing held, for passes that all run again. Forms that were given up stay so.
    pub(super) fn emptied(&self) -> Self {
        Self {
            given_up: self.given_up.clone(),
            ..Self::default()
        }
    }

    /// How many forms are without answers for lack of room.
    pub(super) fn forms_given_up(&self) -> usize {
        let given_up = self.given_up.as_ref();
        given_up.map_or(0, |given_up| given_up.forms.len())
    }

    /// Lets the forms that were given up be held again, once all answers together would
    /// clearly fit in `maximum` bytes with as many as the publication's `files` need.
    ///
    /// The number of questions would not tell: it falls with every pass that finds no room.
    pub(super) fn reconsider(&mut self, maximum: usize, files: usize) {
        let fits = self.given_up.as_ref().is_some_and(|then| {
            let bytes = then
                .forms
                .values()
                .fold(then.others, |bytes, form| bytes.saturating_add(*form));
            let expected = bytes.saturating_mul(files) / then.files.max(1);
            expected <= maximum - maximum / 8
        });
        if fits {
            self.given_up = None;
            // A part that stays the same is not asked again, so none may stay.
            self.parts = Box::default();
            self.bytes = 0;
        }
    }

    /// Whether each answer is at the position of a question about a table in its part of
    /// `askers`.
    #[cfg(test)]
    pub(super) fn stand_beside(&self, askers: &Askers) -> bool {
        let asked = askers.asked().parts();
        self.parts.iter().enumerate().all(|(at, part)| {
            part.answers.iter().all(|(position, _)| {
                let asked = asked.get(at).and_then(|asked| asked.get(*position));
                asked.is_some_and(|(_, question, _)| question.form().is_some())
            })
        })
    }

    /// The bytes a publication is charged for the answers.
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Runs `run` for each of `count` parts, on several workers where there are any.
pub(super) fn each_part<R: Send>(count: usize, run: impl Fn(usize) -> R + Send + Sync) -> Vec<R> {
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::{IndexedParallelIterator, IntoParallelIterator, ParallelIterator};
        let budget = crate::ResolutionBudget::current();
        (0..count)
            .into_par_iter()
            .with_min_len(16)
            .map(|at| budget.enter(|| run(at)))
            .collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        (0..count).map(run).collect()
    }
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;

    use super::super::askers::{Asker, Step};
    use super::super::lookups::{Key, Table};
    use super::*;

    type Values = Table<Vec<String>, &'static str>;

    fn path(name: &str) -> Vec<String> {
        vec!["app".to_owned(), name.to_owned()]
    }

    fn values(rows: &[(&str, &'static str)]) -> Values {
        let mut table = Table::new(TableName::Values);
        for (name, row) in rows {
            table.insert(path(name), *row);
        }
        table
    }

    fn asker(file: &str) -> Asker {
        Asker {
            path: ProjectPath::new(file).expect("a path"),
            step: Step::Primary,
        }
    }

    /// One step for each name, which asked for the row there.
    fn asked(names: &[&str]) -> Askers {
        let mut askers = Askers::default();
        for name in names {
            let question = Question::Row(TableName::Values.into(), Key::Path(path(name)));
            askers.register(&asker(&format!("src/{name}.rs")), vec![Arc::new(question)]);
        }
        askers
    }

    fn only<'table>(
        table: &'table Values,
    ) -> impl Fn(TableName) -> Option<&'table dyn Answering> + Sync {
        move |name| (name == TableName::Values).then_some(table as &dyn Answering)
    }

    fn differing_files(differing: &Differing, askers: &Askers) -> Vec<String> {
        let names = differing.steps.iter().filter_map(|step| askers.name(*step));
        names.map(|asker| asker.path.as_str().to_owned()).collect()
    }

    #[test]
    fn a_step_differs_once_the_row_it_missed_appears_or_its_row_changes() {
        let askers = asked(&["a", "b", "c"]);
        let none = ChangedRows::default();
        let first = values(&[("a", "one"), ("b", "one")]);
        let answers = Answers::default().following(
            &Askers::default(),
            &askers,
            &Differing::default(),
            only(&first),
        );
        let same = answers.compare(&askers, &none, only(&first));
        assert_eq!(differing_files(&same, &askers), Vec::<String>::new());

        let second = values(&[("a", "one"), ("b", "two"), ("c", "one")]);
        let differing = answers.compare(&askers, &none, only(&second));
        let mut files = differing_files(&differing, &askers);
        files.sort_unstable();
        assert_eq!(files, ["src/b.rs", "src/c.rs"]);
        let answers = answers.following(&askers, &askers, &differing, only(&second));
        let same = answers.compare(&askers, &none, only(&second));
        assert_eq!(differing_files(&same, &askers), Vec::<String>::new());
    }

    /// The list named the row that changed, so the answer from before it must not count
    /// when the row changes back without a list.
    #[test]
    fn an_answer_from_before_a_list_does_not_hold_after_it() {
        let askers = asked(&["a"]);
        let first = values(&[("a", "one")]);
        let answers = Answers::default().following(
            &Askers::default(),
            &askers,
            &Differing::default(),
            only(&first),
        );
        let second = values(&[("a", "two")]);
        let mut listed = ChangedRows::default();
        listed.cover(TableName::Values);
        let differing = answers.compare(&askers, &listed, only(&second));
        assert_eq!(differing_files(&differing, &askers), Vec::<String>::new());
        let answers = answers.following(&askers, &askers, &differing, only(&second));

        let differing = answers.compare(&askers, &ChangedRows::default(), only(&first));
        assert_eq!(differing_files(&differing, &askers), ["src/a.rs"]);
        let answers = answers.following(&askers, &askers, &differing, only(&first));
        let same = answers.compare(&askers, &ChangedRows::default(), only(&first));
        assert_eq!(differing_files(&same, &askers), Vec::<String>::new());
    }

    /// Each index spreads its questions over the parts in its own way. Those without an answer
    /// must not cost anything where they share a part with one that has an answer.
    #[test]
    fn the_same_answers_cost_the_same_in_every_index() {
        let names = (0..512)
            .map(|name| format!("name{name}"))
            .collect::<Vec<_>>();
        let rows = names.iter().map(|name| (name.as_str(), "one"));
        let table = values(&rows.collect::<Vec<_>>());
        let charge = || {
            let mut askers = Askers::default();
            for name in &names {
                let ask = |table: TableName| Question::Row(table.into(), Key::Path(path(name)));
                // No table is there to answer the second question.
                let questions = [TableName::Values, TableName::Types].map(ask).map(Arc::new);
                askers.register(&asker(&format!("src/{name}.rs")), questions.to_vec());
            }
            let answers = Answers::default().following(
                &Askers::default(),
                &askers,
                &Differing::default(),
                only(&table),
            );
            assert!(answers.stand_beside(&askers));
            answers.bytes()
        };
        let first = charge();
        assert!(first > 0);
        for _ in 0..4 {
            assert_eq!(charge(), first);
        }
    }

    /// Only the steps that asked a form without answers count as answered differently, and
    /// only while the answers would not fit.
    #[test]
    fn a_form_without_room_is_given_up_alone_until_it_fits_again() {
        const FILES: usize = 4;
        let question = |table: TableName, name: &str| {
            let question = Question::Row(table.into(), Key::Path(path(name)));
            vec![Arc::new(question)]
        };
        let mut askers = Askers::default();
        askers.register(&asker("src/a.rs"), question(TableName::Values, "a"));
        askers.register(&asker("src/b.rs"), question(TableName::Values, "b"));
        askers.register(&asker("src/c.rs"), question(TableName::Types, "c"));
        let large = values(&[("a", "one, much longer than the other"), ("b", "two")]);
        let mut small = Table::<_, &'static str>::new(TableName::Types);
        small.insert(path("c"), "one");
        let tables = |name: TableName| match name {
            TableName::Values => Some(&large as &dyn Answering),
            TableName::Types => Some(&small as &dyn Answering),
            _ => None,
        };
        let none = ChangedRows::default();
        let follow =
            |answers: &Answers| answers.following(&askers, &askers, &Differing::default(), tables);
        let mut answers = Answers::default().following(
            &Askers::default(),
            &askers,
            &Differing::default(),
            tables,
        );
        let full = answers.bytes();

        answers.give_up(&askers, full - 1, FILES);
        assert_eq!(answers.forms_given_up(), 1);
        assert!(answers.bytes() < full);
        for answers in [answers.clone(), follow(&answers)] {
            let mut files = differing_files(&answers.compare(&askers, &none, tables), &askers);
            files.sort_unstable();
            assert_eq!(files, ["src/a.rs", "src/b.rs"]);
        }

        answers.reconsider(full, FILES);
        assert_eq!(answers.forms_given_up(), 1, "as large as before");
        for (maximum, files) in [(full, FILES / 2), (2 * full, FILES)] {
            let mut answers = answers.clone();
            answers.reconsider(maximum, files);
            assert_eq!(answers.forms_given_up(), 0);
            let answers = follow(&answers);
            assert_eq!(answers.bytes(), full);
            let same = answers.compare(&askers, &none, tables);
            assert_eq!(differing_files(&same, &askers), Vec::<String>::new());
        }
    }
}
