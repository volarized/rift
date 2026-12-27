//! Edits of the declarations of a file, and the steps over other files they reach.
//!
//! A step that names a declaration of another file reads that declaration, and what it looks
//! up by name it asks the tables. So it lists the declaration ([`Question::Declaration`])
//! beside its questions, misses included, and not the file. After an edit it runs again when
//! the edit touches a declaration it read, moves a place it asked a table for, or changes an
//! answer: a new name changes the answer of each step that found nothing at that name, in
//! the module or through a glob of it.
//!
//! A step reads another Python file by names, and lists each name it asked for
//! ([`super::record_name`]). A name stands for all the file states of it in any scope, so one
//! that appears, or a second binding of it, reaches the steps that asked for it before.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::{ProjectPath, SourceUnitId};
use rift_syntax::{ByteRange, DeclarationEdit, EditShift, ShippedLanguage, SyntaxFacts};

use super::askers::{AskerId, Askers, Question};
use super::{File, RustContext, ShiftedFile, Source};

/// A changed file whose edit is known by what it touches: declarations of a Rust file, names
/// of a Python file.
#[derive(Clone, Debug)]
pub(super) struct EditedFile {
    unit: SourceUnitId,
    is_python: bool,
    /// `None` when the text is as it was, and only declarations its aliases name moved.
    edit: Option<DeclarationEdit>,
}

impl EditedFile {
    /// Whether a step with these `questions` read something of the file at `path` that is
    /// not as it was: a declaration the edit touches, or a table at a place it can have
    /// moved. A step without a full list may have.
    fn reaches(&self, path: &str, questions: &[Arc<Question>]) -> bool {
        let Some(edit) = &self.edit else {
            return false;
        };
        let start = edit.shift().prefix();
        questions.iter().any(|question| match question.as_ref() {
            Question::Declaration(file, name, ordinal) => {
                file.as_ref() == path && edit.touches(name, *ordinal)
            }
            Question::Row(_, key) | Question::Present(_, key) => key
                .site()
                .is_some_and(|(file, range)| file == path && range.end >= start),
            Question::Unlisted(_) => true,
            _ => false,
        })
    }
}

impl Source {
    /// What the edit from the source this was captured from to `file` touches, when `file`
    /// stands at the same place in the crate, and the configuration admits of every other
    /// declaration what it admitted. The earlier facts and text must still be held.
    pub(super) fn edited(&self, file: &File<'_>) -> Option<EditedFile> {
        let unit = file.document.placement.unit().clone();
        if self.moved_aliases(file) {
            return Some(EditedFile {
                unit,
                is_python: false,
                edit: None,
            });
        }
        let (held, placement) = (&self.placement, file.document.placement);
        let is_placed_alike = held.origin() == placement.origin()
            && held.unit() == placement.unit()
            && held.identity_path() == placement.identity_path()
            && held.module() == placement.module()
            && held.module_path() == placement.module_path();
        if !is_placed_alike || !self.same_chain_modules(file) {
            return None;
        }
        let (facts, old) = self.facts.upgrade().zip(self.content.upgrade())?;
        let edit = facts.declaration_edit(&old, file.document.facts, file.document.source)?;
        conditions_follow(&self.conditions, &file.conditions.items, edit.shift()).then_some(
            EditedFile {
                unit,
                is_python: false,
                edit: Some(edit),
            },
        )
    }

    /// The names the edit from the source this was captured from to the Python file `file`
    /// reaches, when `file` stands for the same module. The graph has to admit of each
    /// parameter and local name of another name what it admitted.
    pub(super) fn edited_python(&self, file: &File<'_>) -> Option<EditedFile> {
        let placement = file.document.placement;
        if file.language != Some(ShippedLanguage::Python)
            || self.placement.unit() != placement.unit()
            || self.placement.logical_identity(".") != placement.logical_identity(".")
            || !self.same_conditions(file)
        {
            return None;
        }
        let (facts, old) = self.facts.upgrade().zip(self.content.upgrade())?;
        let edit = facts.python_name_edit(&old, file.document.facts, file.document.source)?;
        let held = admissions_beside(&facts, &self.package_binding_admission, &edit)?;
        let now = &file.package_binding_admission;
        let now = admissions_beside(file.document.facts, now, &edit)?;
        (held == now).then(|| EditedFile {
            unit: placement.unit().clone(),
            is_python: true,
            edit: Some(edit),
        })
    }
}

/// What the graph admits of the parameters and local names of `facts` whose name `edit` does
/// not reach.
fn admissions_beside(
    facts: &SyntaxFacts,
    admitted: &[bool],
    edit: &DeclarationEdit,
) -> Option<Vec<bool>> {
    let symbols = facts.symbols().iter();
    let bindings = symbols
        .filter(|symbol| symbol.is_package_binding())
        .collect::<Vec<_>>();
    if bindings.len() != admitted.len() {
        return None;
    }
    let beside = bindings.iter().zip(admitted);
    let beside = beside.filter(|(symbol, _)| !edit.touches(&symbol.name, 0));
    Some(beside.map(|(_, admitted)| *admitted).collect())
}

/// Whether the configuration admits each conditional item outside the edit as before. An
/// item inside it came or went, or is touched.
fn conditions_follow(
    before: &[(ByteRange, Option<bool>)],
    now: &[(ByteRange, Option<bool>)],
    shift: EditShift,
) -> bool {
    let (gone, came) = (shift.old_inside(), shift.new_inside());
    let mut before = before.iter().filter(|(item, _)| !gone.encloses(*item));
    let mut now = now.iter().filter(|(item, _)| !came.encloses(*item));
    loop {
        match (before.next(), now.next()) {
            (None, None) => return true,
            (Some((old, held)), Some((new, admitted)))
                if held == admitted && shift.moves(*old, *new) => {}
            _ => return false,
        }
    }
}

/// The changed files of which a pass over another file can have read the same as before, but
/// for places.
#[derive(Default)]
pub(super) struct ReadAlike<'files> {
    /// Python files with a body edit, and Rust files with one while nothing but bodies
    /// changed in Rust files.
    shifted: BTreeMap<&'files ProjectPath, &'files ShiftedFile>,
    /// Files with any other edit that is known. The changed answers of the tables are known
    /// beside them.
    edited: BTreeMap<&'files ProjectPath, &'files EditedFile>,
}

impl<'files> ReadAlike<'files> {
    /// `shifted`, and the `edited` files of a language whose tables tell which answers
    /// changed: of Rust, of Python. A Rust source several crates compile is left out, in the
    /// context `before` or `now`: its declarations stand at other placements too.
    pub(super) fn new(
        shifted: BTreeMap<&'files ProjectPath, &'files ShiftedFile>,
        edited: &'files BTreeMap<ProjectPath, EditedFile>,
        (is_rust_known, is_python_known): (bool, bool),
        (before, now): (Option<&RustContext>, Option<&RustContext>),
    ) -> Self {
        let shared = before.into_iter().chain(now).flat_map(|rust| &rust.shared);
        let shared = shared.map(|(path, _)| path).collect::<BTreeSet<_>>();
        let edited = edited.iter().filter(|(path, file)| {
            if file.is_python {
                is_python_known
            } else {
                is_rust_known && !shared.contains(path)
            }
        });
        Self {
            shifted,
            edited: edited.collect(),
        }
    }

    /// The Python files among the changed ones, for the steps that fill the Python tables.
    pub(super) fn python(
        shifted: &'files BTreeMap<ProjectPath, ShiftedFile>,
        edited: &'files BTreeMap<ProjectPath, EditedFile>,
    ) -> Self {
        let shifted = shifted.iter().filter(|(_, file)| file.is_python);
        Self::new(shifted.collect(), edited, (false, true), (None, None))
    }

    pub(super) fn units(&self) -> BTreeSet<&'files SourceUnitId> {
        let shifted = self.shifted.values().map(|file| &file.unit);
        shifted
            .chain(self.edited.values().map(|file| &file.unit))
            .collect()
    }

    /// The steps that read one of the `changed` files and have to run again: all but those
    /// that read of it only what is as it was.
    pub(super) fn readers<'changed>(
        &self,
        askers: &Askers,
        changed: impl IntoIterator<Item = &'changed ProjectPath>,
    ) -> BTreeSet<AskerId> {
        let is_alike =
            |path: &&ProjectPath| self.shifted.contains_key(path) || self.edited.contains_key(path);
        let others = changed.into_iter().filter(|path| !is_alike(path));
        let mut found = askers.of_files(others.map(ProjectPath::as_str));
        for (path, file) in &self.shifted {
            let path = path.as_str();
            found.extend(askers.of_files([path]).into_iter().filter(|number| {
                let asker = askers.name(*number);
                asker.is_none_or(|asker| file.reaches(path, askers.questions(asker)))
            }));
        }
        for (path, file) in &self.edited {
            let path = path.as_str();
            found.extend(askers.of(&Question::File(path.into())));
            let parts = askers.of(&Question::Part(path.into())).iter();
            found.extend(parts.copied().filter(|number| {
                let asker = askers.name(*number);
                asker.is_none_or(|asker| file.reaches(path, askers.questions(asker)))
            }));
        }
        found
    }
}
