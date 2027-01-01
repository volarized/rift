//! Who asked what: from each question to the steps of the resolution that asked it.
//!
//! A step is one file at one place of the resolution: its first pass, a pass that follows,
//! a late pass, or one stage that fills the tables. Each step is recorded the same way
//! (`super::record`), and its questions are registered here with [`Askers::register`]. After
//! an edit, the changed files, the moved units and the [`ChangedRows`] name the steps to run
//! again, and only those are looked at.
//!
//! One publication hands the index to the next as a clone, which shares everything that
//! stays (`super::shared_map`). A question is found by its key alone; no answer is hashed.

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_core::{ContributionReference, ProjectPath, SourceUnitId};
use rift_protocol::identity::SymbolAddress;

use super::super::RustReferencePass;
use super::changed_rows::ChangedRows;
use super::lookups::{Key, TableGroup, TableName};
use super::packages::PackageQuestion;
use super::shared_map::SharedMap;

/// A stage by its number. The module that runs the stages names them as constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) struct Stage(pub(in crate::static_resolution) u8);

impl Stage {
    /// The tables as every stage has left them, which the passes read.
    pub(in crate::static_resolution) const FINISHED: Self = Self(u8::MAX);
}

/// One table in the form it has at a stage. A table that is filled in stages answers one
/// key differently before and after each, so a question names the form it was put to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) struct Form {
    pub(in crate::static_resolution) table: TableName,
    pub(in crate::static_resolution) stage: Stage,
}

impl From<TableName> for Form {
    fn from(table: TableName) -> Self {
        Self {
            table,
            stage: Stage::FINISHED,
        }
    }
}

/// What one step of the resolution of a file does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) enum Step {
    /// The first pass over the file.
    Primary,
    /// A Rust pass that follows the first.
    Rust(RustReferencePass),
    /// What the file adds to the tables at a stage.
    Table(Stage),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) struct Asker {
    pub(in crate::static_resolution) path: ProjectPath,
    pub(in crate::static_resolution) step: Step,
}

/// The number of an asker in one [`Askers`] and the clones made of it. It stays while the
/// asker is registered, also when the asker asks something else, and is not given again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) struct AskerId(u32);

/// One thing a step reads.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) enum Question {
    /// The row at a key, also when the table has none there.
    Row(Form, Key),
    /// Whether the table has a row at a key.
    Present(Form, Key),
    /// Whether any path of the table starts with this one.
    Below(Form, Vec<String>),
    /// Every row of the table.
    Whole(Form),
    /// What the package manifests and the compiler options state for ECMAScript files.
    Package(PackageQuestion),
    /// Anything of a file: its text, its facts, a position, or that it exists.
    File(Arc<str>),
    /// Single declarations or names of a file and nothing else of it. The other questions of
    /// the step state them, such as [`Self::Declaration`].
    Part(Arc<str>),
    /// The syntax tree of an ECMAScript file, which its facts do not state in full. Every
    /// edit of the file can answer it differently.
    Tree(Arc<str>),
    /// What the ECMAScript module at a path exports under a name, or that it exports nothing
    /// under it.
    Export(Arc<str>, Box<str>),
    /// What the function with a qualified name in the ECMAScript file at a path returns
    /// besides literals: instances of which classes, or any other value.
    Result(Arc<str>, Box<str>),
    /// The identity of the ECMAScript module at a path, with the one it had.
    Module(Arc<str>, Option<SymbolAddress>),
    /// A declaration of the file at a path, by its qualified name and its ordinal there. Of
    /// a Python file it is all the file states of an unqualified name in any scope, also that
    /// it states nothing, and the ordinal is 0.
    Declaration(Arc<str>, Box<str>, usize),
    /// What the type paths in the Rust file at a path find among its `use` items and its other
    /// bindings. The declarations with these paths stand beside it.
    Bindings(Arc<str>),
    /// Anything of a file but its syntax tree, asked by a pass without a record. It stands
    /// for every such question about the file or a part of it, so each change of what other
    /// files read of it concerns the pass ([`Questions::in_brief`]).
    Any(Arc<str>),
    /// The place or the identity of a declaration of this unit in the graph.
    Unit(SourceUnitId),
    /// A declaration the graph gave no place or no single identity. No unit names it, so
    /// each of these is looked up in every publication ([`Askers::unplaced`]).
    Unplaced(ContributionReference),
    /// More of these tables than a list holds, or a result from a store that keeps no list.
    /// The step runs again after a change of any row of theirs.
    Unlisted(TableGroup),
}

/// The steps that asked one question, by ascending number.
#[derive(Clone, Debug)]
pub(super) enum Numbers {
    One(AskerId),
    Many(Arc<Vec<AskerId>>),
}

impl Numbers {
    pub(super) fn as_slice(&self) -> &[AskerId] {
        match self {
            Self::One(number) => std::slice::from_ref(number),
            Self::Many(numbers) => numbers,
        }
    }

    fn insert(&mut self, number: AskerId) {
        match self {
            Self::One(held) if *held == number => {}
            Self::One(held) => {
                let mut numbers = vec![*held, number];
                numbers.sort_unstable();
                *self = Self::Many(Arc::new(numbers));
            }
            Self::Many(numbers) => {
                if let Err(at) = numbers.binary_search(&number) {
                    Arc::make_mut(numbers).insert(at, number);
                }
            }
        }
    }

    /// Takes `number` out; whether no other asker is left.
    fn remove(&mut self, number: AskerId) -> bool {
        match self {
            Self::One(held) => *held == number,
            Self::Many(numbers) => {
                if let Ok(at) = numbers.binary_search(&number) {
                    Arc::make_mut(numbers).remove(at);
                }
                numbers.is_empty()
            }
        }
    }
}

/// The questions of one step, in ascending order and each once. Clones share the list.
#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct Questions(Arc<[Arc<Question>]>);

impl From<Vec<Arc<Question>>> for Questions {
    fn from(mut questions: Vec<Arc<Question>>) -> Self {
        questions.sort_unstable();
        questions.dedup();
        Self(questions.into())
    }
}

impl Questions {
    pub(in crate::static_resolution) fn as_slice(&self) -> &[Arc<Question>] {
        &self.0
    }

    /// These questions with one for each file in place of all about the file and its parts,
    /// but for the one about its syntax tree, which an edit of a function body concerns too.
    /// The list is far shorter, and whatever concerns a step with the full one concerns it
    /// with this one.
    pub(super) fn in_brief(&self) -> Self {
        let brief = self.0.iter().map(|question| match question.as_ref() {
            Question::File(path)
            | Question::Part(path)
            | Question::Export(path, _)
            | Question::Result(path, _)
            | Question::Module(path, _)
            | Question::Declaration(path, ..)
            | Question::Bindings(path) => Arc::new(Question::Any(Arc::clone(path))),
            // Every publication lists the changes to the crate layout. A pass
            // without a record can ask for each of these tables once, whatever
            // the number of paths it follows through the modules.
            Question::Row(form, _) | Question::Present(form, _) | Question::Below(form, _)
                if matches!(
                    form.table,
                    TableName::Files
                        | TableName::Bases
                        | TableName::Modules
                        | TableName::ModuleAdmission
                        | TableName::CrateContexts
                        | TableName::CrateKeys
                ) =>
            {
                Arc::new(Question::Whole(*form))
            }
            _ => Arc::clone(question),
        });
        brief.collect::<Vec<_>>().into()
    }

    /// Whether both are the very same list.
    pub(super) fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The bytes the questions take in an index that holds none of them yet.
    pub(super) fn standalone_bytes(&self) -> usize {
        self.0.iter().fold(asker_bytes(&self.0), |bytes, question| {
            bytes.saturating_add(question.bytes())
        })
    }
}

#[derive(Clone, Debug)]
struct Registered {
    number: AskerId,
    questions: Questions,
}

/// The index from questions to askers, with the questions of each asker.
#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct Askers {
    questions: SharedMap<Arc<Question>, Numbers>,
    registered: SharedMap<Asker, Registered>,
    names: SharedMap<AskerId, Asker>,
    unplaced: BTreeSet<ContributionReference>,
    next: u32,
    bytes: usize,
}

impl Askers {
    /// States what `asker` asked in its last run, in place of what it asked before, and
    /// returns the list as it is held here. Only the questions that differ are touched.
    pub(in crate::static_resolution) fn register(
        &mut self,
        asker: &Asker,
        questions: impl Into<Questions>,
    ) -> Questions {
        let mut questions = questions.into();
        let held = self.registered.get(asker).cloned();
        let number = held.as_ref().map_or(AskerId(self.next), |held| held.number);
        let prior = held.map(|held| held.questions).unwrap_or_default();
        let mut left = prior.as_slice().iter().peekable();
        // The held allocation of each question that came in another one.
        let mut other = Vec::new();
        for (at, question) in questions.as_slice().iter().enumerate() {
            let mut kept = left.next_if(|kept| *kept == question);
            if kept.is_none() {
                while let Some(gone) = left.next_if(|gone| *gone < question) {
                    self.withdraw(gone, number);
                }
                kept = left.next_if(|kept| *kept == question);
            }
            let held = match kept {
                Some(kept) => Arc::clone(kept),
                None => self.ask(question, number),
            };
            if !Arc::ptr_eq(&held, question) {
                other.push((at, held));
            }
        }
        for gone in left {
            self.withdraw(gone, number);
        }
        if !other.is_empty() {
            let mut list = questions.as_slice().to_vec();
            for (at, held) in other {
                list[at] = held;
            }
            questions = Questions(list.into());
        }
        self.bytes = self
            .bytes
            .saturating_sub(asker_bytes(prior.as_slice()))
            .saturating_add(asker_bytes(questions.as_slice()));
        let registered = Registered {
            number,
            questions: questions.clone(),
        };
        if self.registered.insert(asker.clone(), registered).is_none() {
            self.next = self.next.checked_add(1).expect("fewer askers than numbers");
            self.names.insert(number, asker.clone());
            self.bytes = self.bytes.saturating_add(NAME_BYTES);
        }
        questions
    }

    /// Takes out a step that no longer runs or whose result is not held.
    pub(in crate::static_resolution) fn forget(&mut self, asker: &Asker) {
        let Some(held) = self.registered.remove(asker) else {
            return;
        };
        for question in held.questions.as_slice() {
            self.withdraw(question, held.number);
        }
        self.names.remove(&held.number);
        self.bytes = self
            .bytes
            .saturating_sub(asker_bytes(held.questions.as_slice()))
            .saturating_sub(NAME_BYTES);
    }

    /// Adds `number` to the askers of `question` and returns the allocation held here.
    fn ask(&mut self, question: &Arc<Question>, number: AskerId) -> Arc<Question> {
        if let Some((held, _)) = self.questions.get_key_value(question.as_ref()) {
            let held = Arc::clone(held);
            self.questions
                .get_mut(held.as_ref())
                .expect("a held question")
                .insert(number);
            return held;
        }
        self.bytes = self.bytes.saturating_add(question.bytes());
        if let Question::Unplaced(reference) = question.as_ref() {
            self.unplaced.insert(reference.clone());
        }
        self.questions
            .insert(Arc::clone(question), Numbers::One(number));
        Arc::clone(question)
    }

    fn withdraw(&mut self, question: &Question, number: AskerId) {
        let unasked = self
            .questions
            .get_mut(question)
            .is_some_and(|numbers| numbers.remove(number));
        if unasked {
            self.questions.remove(question);
            if let Question::Unplaced(reference) = question {
                self.unplaced.remove(reference);
            }
            self.bytes = self.bytes.saturating_sub(question.bytes());
        }
    }

    /// The steps that asked `question`.
    pub(in crate::static_resolution) fn of(&self, question: &Question) -> &[AskerId] {
        self.questions.get(question).map_or(&[], Numbers::as_slice)
    }

    /// The steps that read anything of one of these files.
    pub(in crate::static_resolution) fn of_files<'path>(
        &self,
        paths: impl IntoIterator<Item = &'path str>,
    ) -> BTreeSet<AskerId> {
        let mut found = BTreeSet::new();
        for path in paths {
            let path = Arc::<str>::from(path);
            found.extend(self.of(&Question::File(Arc::clone(&path))));
            found.extend(self.of(&Question::Part(path)));
        }
        found
    }

    /// The passes without a record that read anything of one of these files.
    pub(super) fn of_any<'path>(
        &self,
        paths: impl IntoIterator<Item = &'path str>,
    ) -> BTreeSet<AskerId> {
        let mut found = BTreeSet::new();
        for path in paths {
            found.extend(self.of(&Question::Any(path.into())));
        }
        found
    }

    /// The steps that read a declaration of one of these units in the graph. Their graph
    /// reads decide whether they run again.
    pub(in crate::static_resolution) fn of_units<'unit>(
        &self,
        units: impl IntoIterator<Item = &'unit SourceUnitId>,
    ) -> BTreeSet<AskerId> {
        units
            .into_iter()
            .flat_map(|unit| self.of(&Question::Unit(unit.clone())))
            .copied()
            .collect()
    }

    /// The declarations without a place that steps asked for, each once.
    pub(in crate::static_resolution) const fn unplaced(&self) -> &BTreeSet<ContributionReference> {
        &self.unplaced
    }

    /// The steps that get another answer from the tables: those that asked for a changed
    /// row, for the presence of a key that appeared or left, for a path above one, or for
    /// a whole table with a changed row.
    ///
    /// `holds_below` tells whether a form has a path below the given one now, and whether
    /// it had one before; `None` where this is not known, which counts as a change.
    pub(in crate::static_resolution) fn of_rows(
        &self,
        changed: &ChangedRows,
        holds_below: impl Fn(Form, &[String]) -> Option<(bool, bool)>,
    ) -> BTreeSet<AskerId> {
        let mut found = BTreeSet::new();
        let mut above = BTreeSet::new();
        let groups = changed.forms().map(|form| form.table.group());
        for group in groups.collect::<BTreeSet<_>>() {
            found.extend(self.of(&Question::Unlisted(group)));
        }
        for (form, key, row) in changed.rows() {
            found.extend(self.of(&Question::Row(form, key.clone())));
            found.extend(self.of(&Question::Whole(form)));
            if !row.changes_presence() {
                continue;
            }
            found.extend(self.of(&Question::Present(form, key.clone())));
            if let Key::Path(path) = key {
                above.extend((0..=path.len()).map(|len| (form, &path[..len])));
            }
        }
        for (form, prefix) in above {
            let askers = self.of(&Question::Below(form, prefix.to_vec()));
            if !askers.is_empty()
                && holds_below(form, prefix).is_none_or(|(now, before)| now != before)
            {
                found.extend(askers);
            }
        }
        found
    }

    /// The step with this number, while it is registered.
    pub(in crate::static_resolution) fn name(&self, number: AskerId) -> Option<&Asker> {
        self.names.get(&number)
    }

    /// Every registered step.
    pub(super) fn every(&self) -> impl Iterator<Item = AskerId> {
        let names = self.names.parts().iter();
        names.flat_map(|part| part.iter().map(|(_, number, _)| *number))
    }

    /// The allocation this index holds for `question`.
    pub(super) fn held(&self, question: &Question) -> Option<&Arc<Question>> {
        self.questions.get_key_value(question).map(|(held, _)| held)
    }

    /// What `asker` asked in its last run.
    pub(in crate::static_resolution) fn questions(&self, asker: &Asker) -> &[Arc<Question>] {
        self.registered
            .get(asker)
            .map_or(&[], |held| held.questions.as_slice())
    }

    /// Every question with an asker, in parts several workers can walk.
    pub(super) fn asked(&self) -> &SharedMap<Arc<Question>, Numbers> {
        &self.questions
    }

    /// How many distinct questions are held.
    pub(in crate::static_resolution) const fn len(&self) -> usize {
        self.questions.len()
    }

    /// The bytes a publication is charged for the index.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Two maps hold an asker, one of them with its list.
const NAME_BYTES: usize = 2 * std::mem::size_of::<Asker>()
    + std::mem::size_of::<Registered>()
    + std::mem::size_of::<AskerId>();

/// The list of an asker, and its number at each question.
fn asker_bytes(questions: &[Arc<Question>]) -> usize {
    std::mem::size_of_val(questions).saturating_add(
        questions
            .len()
            .saturating_mul(std::mem::size_of::<AskerId>()),
    )
}

impl Question {
    /// The form of the table the question is put to.
    pub(in crate::static_resolution) const fn form(&self) -> Option<Form> {
        match self {
            Self::Row(form, _)
            | Self::Present(form, _)
            | Self::Below(form, _)
            | Self::Whole(form) => Some(*form),
            Self::Package(_)
            | Self::File(_)
            | Self::Part(_)
            | Self::Tree(_)
            | Self::Export(..)
            | Self::Result(..)
            | Self::Module(..)
            | Self::Declaration(..)
            | Self::Bindings(_)
            | Self::Any(_)
            | Self::Unit(_)
            | Self::Unplaced(_)
            | Self::Unlisted(_) => None,
        }
    }

    /// The group of languages whose tables or manifests the question is about.
    pub(super) const fn group(&self) -> Option<TableGroup> {
        match self {
            Self::Package(_) => Some(TableGroup::EcmaScript),
            Self::Unlisted(group) => Some(*group),
            _ => match self.form() {
                Some(form) => Some(form.table.group()),
                None => None,
            },
        }
    }

    /// The bytes of one question with its allocation and its place in the index.
    pub(super) fn bytes(&self) -> usize {
        let heap = match self {
            Self::Row(_, key) | Self::Present(_, key) => key.heap_bytes(),
            Self::Below(_, path) => super::lookups::path_bytes(path),
            Self::Package(question) => question.heap_bytes(),
            Self::File(path)
            | Self::Part(path)
            | Self::Tree(path)
            | Self::Bindings(path)
            | Self::Any(path) => path.len(),
            Self::Module(path, name) => {
                let name = name.as_ref().map_or(0, |name| name.as_str().len());
                path.len().saturating_add(name)
            }
            Self::Export(path, name)
            | Self::Result(path, name)
            | Self::Declaration(path, name, _) => path.len().saturating_add(name.len()),
            Self::Unit(unit) => unit.key().as_str().len(),
            // The reference stands in the set of its kind as well.
            Self::Unplaced(reference) => {
                2 * (reference.symbol().as_str().len() + std::mem::size_of_val(reference))
            }
            Self::Whole(_) | Self::Unlisted(_) => 0,
        };
        heap.saturating_add(std::mem::size_of::<Self>())
            .saturating_add(4 * std::mem::size_of::<usize>())
            .saturating_add(std::mem::size_of::<Numbers>())
    }
}

#[cfg(test)]
mod tests {
    use rift_core::{ProviderId, ProviderSymbolId};

    use super::super::lookups::Cell;
    use super::*;

    fn asker(path: &str) -> Asker {
        Asker {
            path: ProjectPath::new(path).expect("a path"),
            step: Step::Primary,
        }
    }

    fn path(name: &str) -> Key {
        Key::Path(vec!["app".to_owned(), name.to_owned()])
    }

    fn row(name: &str) -> Arc<Question> {
        Arc::new(Question::Row(TableName::Types.into(), path(name)))
    }

    fn present(name: &str) -> Arc<Question> {
        Arc::new(Question::Present(TableName::Types.into(), path(name)))
    }

    fn unplaced(name: &str) -> Arc<Question> {
        Arc::new(Question::Unplaced(ContributionReference::new(
            ProviderId::new("syntax").expect("a provider"),
            ProviderSymbolId::new(name).expect("a symbol"),
        )))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "a side of a changed row that is there, as the tables state it"
    )]
    fn cells(text: &str) -> Option<Box<[Cell]>> {
        Some(Box::from([Cell::text(text)]))
    }

    fn named(askers: &Askers, numbers: &BTreeSet<AskerId>) -> Vec<String> {
        numbers
            .iter()
            .map(|number| askers.name(*number).expect("registered").path.to_string())
            .collect()
    }

    #[test]
    fn a_file_finds_the_steps_that_read_a_part_of_it() {
        let mut askers = Askers::default();
        let of_api = |question: fn(Arc<str>) -> Question| Arc::new(question("src/api.rs".into()));
        askers.register(&asker("src/part.rs"), vec![of_api(Question::Part)]);
        askers.register(&asker("src/whole.rs"), vec![of_api(Question::File)]);
        askers.register(&asker("src/other.rs"), vec![row("Other")]);
        let found = askers.of_files(["src/api.rs"]);
        assert_eq!(named(&askers, &found), ["src/part.rs", "src/whole.rs"]);
    }

    #[test]
    fn questions_in_brief_name_each_file_once_and_keep_the_rest() {
        let api = || Arc::<str>::from("web/api.ts");
        let full = Questions::from(vec![
            Arc::new(Question::Part(api())),
            Arc::new(Question::Export(api(), "run".into())),
            Arc::new(Question::Export(api(), "stop".into())),
            Arc::new(Question::Tree("web/tree.ts".into())),
            row("a"),
            unplaced("lost"),
        ]);
        let brief = full.in_brief();
        assert_eq!(brief.as_slice().len(), 4);
        let tree = Question::Tree("web/tree.ts".into());

        let mut askers = Askers::default();
        askers.register(&asker("web/full.ts"), full);
        askers.register(&asker("web/brief.ts"), brief);
        assert_eq!(
            named(&askers, &askers.of_any(["web/api.ts"])),
            ["web/brief.ts"]
        );
        assert_eq!(askers.of(&tree).len(), 2);
        assert_eq!(askers.of(&row("a")).len(), 2);
        assert_eq!(askers.of(&unplaced("lost")).len(), 2);
        assert!(askers.of_any(["web/full.ts"]).is_empty());
    }

    #[test]
    fn a_changed_row_finds_the_steps_that_asked_for_it() {
        let table = TableName::Types;
        let early = Form {
            table,
            stage: Stage(0),
        };
        let mut askers = Askers::default();
        askers.register(&asker("row.rs"), vec![row("a")]);
        askers.register(&asker("present.rs"), vec![present("a")]);
        askers.register(
            &asker("whole.rs"),
            vec![Arc::new(Question::Whole(table.into()))],
        );
        askers.register(
            &asker("below.rs"),
            vec![Arc::new(Question::Below(
                table.into(),
                vec!["app".to_owned()],
            ))],
        );
        for (name, group) in [
            ("unlisted.rs", TableGroup::Rust),
            ("unlisted.py", TableGroup::Python),
        ] {
            askers.register(&asker(name), vec![Arc::new(Question::Unlisted(group))]);
        }
        askers.register(
            &asker("early.rs"),
            vec![Arc::new(Question::Row(early, path("a")))],
        );

        let mut stated = ChangedRows::default();
        stated.state_cells(table, path("a"), cells("one"), cells("two"));
        let found = askers.of_rows(&stated, |_, _| None);
        assert_eq!(
            named(&askers, &found),
            ["row.rs", "whole.rs", "unlisted.rs"]
        );

        let mut appeared = ChangedRows::default();
        appeared.state_cells(table, path("a"), None, cells("two"));
        let found = askers.of_rows(&appeared, |_, _| Some((true, true)));
        assert_eq!(
            named(&askers, &found),
            ["row.rs", "present.rs", "whole.rs", "unlisted.rs"]
        );
        let found = askers.of_rows(&appeared, |_, _| Some((true, false)));
        assert_eq!(
            named(&askers, &found),
            [
                "row.rs",
                "present.rs",
                "whole.rs",
                "below.rs",
                "unlisted.rs"
            ]
        );

        let mut removed = ChangedRows::default();
        removed.state_cells(early, path("a"), cells("one"), None);
        let found = askers.of_rows(&removed, |_, _| None);
        assert_eq!(named(&askers, &found), ["unlisted.rs", "early.rs"]);

        // A step without a list runs again for the tables of its own language only.
        let mut other = ChangedRows::default();
        other.state_cells(TableName::PythonAliases, path("a"), None, cells("two"));
        let found = askers.of_rows(&other, |_, _| None);
        assert_eq!(named(&askers, &found), ["unlisted.py"]);
    }

    #[test]
    fn an_index_forgets_what_nobody_asks_and_leaves_its_clone_alone() {
        let mut askers = Askers::default();
        askers.register(&asker("a.rs"), vec![row("a"), row("b"), row("a")]);
        askers.register(&asker("b.rs"), vec![row("b")]);
        askers.register(&asker("c.rs"), vec![unplaced("lost")]);
        assert_eq!(askers.unplaced().len(), 1);
        askers.register(&asker("c.rs"), Questions::default());
        assert!(askers.unplaced().is_empty());
        askers.forget(&asker("c.rs"));
        let (numbers, bytes) = (askers.of(&row("b")).to_vec(), askers.bytes());
        assert_eq!((numbers.len(), askers.len()), (2, 2));

        let mut next = askers.clone();
        next.register(&asker("a.rs"), vec![row("b"), row("c")]);
        assert_eq!(next.of(&row("b")), numbers);
        assert!(next.of(&row("a")).is_empty());
        assert_eq!(next.of(&row("c")), [numbers[0]]);
        assert_eq!(next.bytes(), bytes);
        next.forget(&asker("a.rs"));
        assert_eq!(next.of(&row("b")), [numbers[1]]);
        next.forget(&asker("b.rs"));
        assert_eq!((next.len(), next.bytes()), (0, 0));

        assert_eq!(askers.of(&row("a")), [numbers[0]]);
        assert_eq!((askers.len(), askers.bytes()), (2, bytes));
    }
}
