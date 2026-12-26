//! What the Rust tables answered to the recorded questions, for the tables that every
//! publication builds anew.
//!
//! Such a table cannot name the rows an edit changed. After an edit of a declaration each
//! asked key is therefore looked up once in the new tables and compared with the answer
//! held here, which takes time with the number of asked keys. A table whose update names
//! its changed rows (`ChangedRows::covers`) is left out.
//!
//! The answers stand beside the parts of the index of askers, each at the position of its
//! question there, so nothing is hashed to find them.

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_core::ProjectPath;

use super::askers::{AskerId, Askers, Form, Question, Stage};
use super::changed_rows::ChangedRows;
use super::lookups::{Answering, Cell, TableName, written_out};
use super::shared_map::position;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    /// The step did not read a Rust table, or no table was there to ask again.
    Unknown,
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

    fn bytes(&self) -> usize {
        let heap = match self {
            Self::Unknown | Self::Nothing => 0,
            Self::Found(cells) => cells
                .iter()
                .fold(std::mem::size_of_val(cells.as_ref()), |bytes, cell| {
                    bytes.saturating_add(cell.heap_bytes())
                }),
        };
        heap.saturating_add(std::mem::size_of::<Self>())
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
    answers: Vec<Answer>,
    bytes: usize,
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

impl Differing {
    /// Adds the questions of `asked` that name a position in a file of `changed`. Another
    /// row can stand there now. The steps that asked them read the file, so they run again
    /// already.
    pub(super) fn add_moved(
        &mut self,
        askers: &Askers,
        asked: &[Arc<Question>],
        changed: &BTreeSet<ProjectPath>,
    ) {
        for question in asked {
            let (Question::Row(_, key) | Question::Present(_, key)) = question.as_ref() else {
                continue;
            };
            if key.placed_in().is_some_and(|path| changed.contains(path)) {
                self.parts.insert(askers.asked().part_of(&**question));
                self.questions.insert(address(question));
            }
        }
    }
}

fn address(question: &Arc<Question>) -> usize {
    Arc::as_ptr(question).addr()
}

/// The answers to every question of one index of askers.
#[derive(Clone, Debug, Default)]
pub(super) struct Answers {
    parts: Box<[Arc<Part>]>,
    bytes: usize,
    /// The forms whose rows a list named in the last comparison. Their answers were not
    /// followed, so what is held for them says nothing.
    unheld: BTreeSet<Form>,
    /// How many questions there were when their answers alone exceeded the budget. No answer
    /// is held then, and the next edit of a declaration runs every Rust pass again.
    given_up: Option<usize>,
}

impl Answers {
    /// Puts each question of `askers` that no list of `rows` covers to `tables` again.
    /// `self` holds the answers to the questions of the same index.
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
            for (position, (_, question, numbers)) in parts[at].iter().enumerate() {
                let Some(form) = question.form().filter(|form| !rows.covers(*form)) else {
                    continue;
                };
                let Some(now) = answer(question, &tables) else {
                    continue;
                };
                let held = held.filter(|_| !self.unheld.contains(&form));
                if held.and_then(|held| held.answers.get(position)) != Some(&now) {
                    differing.push((at, address(question), numbers.as_slice()));
                }
            }
            differing
        };
        let mut found = Differing {
            covered: Some(rows.covered().clone()),
            ..Differing::default()
        };
        for (at, question, steps) in each_part(parts.len(), compare).into_iter().flatten() {
            found.parts.insert(at);
            found.questions.insert(question);
            found.steps.extend(steps);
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
                let answer = held?.answers.get(position)?;
                (*answer != Answer::Unknown).then(|| answer.clone())
            };
            let answers = now[at]
                .iter()
                .map(|(hash, question, _)| {
                    if question.form().is_none_or(|form| unheld.contains(&form)) {
                        return Answer::Unknown;
                    }
                    kept(*hash, question)
                        .or_else(|| answer(question, &tables))
                        .unwrap_or(Answer::Unknown)
                })
                .collect::<Vec<_>>();
            if answers.iter().all(|answer| *answer == Answer::Unknown) {
                return Arc::clone(&unasked);
            }
            let bytes = answers.iter().fold(0_usize, |bytes, answer| {
                bytes.saturating_add(answer.bytes())
            });
            Arc::new(Part { answers, bytes })
        };
        let parts = each_part(now.len(), follow);
        let bytes = parts
            .iter()
            .fold(0_usize, |bytes, part| bytes.saturating_add(part.bytes));
        Self {
            parts: parts.into_boxed_slice(),
            bytes,
            unheld: unheld.clone(),
            given_up: None,
        }
    }

    /// No answers, because those to `questions` leave no room for the results of the passes.
    pub(super) fn given_up(questions: usize) -> Self {
        Self {
            given_up: Some(questions),
            ..Self::default()
        }
    }

    /// Nothing held, for passes that all run again. Answers that were given up stay so.
    pub(super) fn emptied(&self) -> Self {
        Self {
            given_up: self.given_up,
            ..Self::default()
        }
    }

    /// Whether answers are held at all.
    pub(super) const fn are_held(&self) -> bool {
        self.given_up.is_none()
    }

    /// Lets answers that were given up be held again, once there are clearly fewer than
    /// `questions` then.
    pub(super) fn reconsider(&mut self, questions: usize) {
        if self.given_up.is_some_and(|then| questions < then / 4 * 3) {
            self.given_up = None;
        }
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
        (0..count)
            .into_par_iter()
            .with_min_len(16)
            .map(run)
            .collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        (0..count).map(run).collect()
    }
}

#[cfg(test)]
mod tests {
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
}
