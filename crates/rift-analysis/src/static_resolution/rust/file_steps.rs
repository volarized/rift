//! The steps that find what single files add to a table, and what each of them asked.
//!
//! The result of a step is held by its file. After an edit only the steps run again that can
//! find something else: those of the files that differ, those that read one of these files,
//! and those that asked for a changed row. A miss is a question too.

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_syntax::ShippedLanguage;

use super::super::each_position;
use super::super::replay::askers::{Asker, AskerId, Askers, Form, Question, Questions, Step};
use super::super::replay::changed_rows::ChangedRows;
use super::super::replay::lookups::Interned;
use super::super::replay::record_step;
use super::stated_rows::STATED;
use super::{Namespaces, touched};

/// What the steps of one table asked. One publication hands it to the next.
#[derive(Clone, Debug, Default)]
pub(super) struct FileSteps {
    askers: Askers,
    /// The files whose steps run in every publication: those without a list of what they
    /// read, and those whose results found no room.
    unlisted: BTreeSet<ProjectPath>,
    unlisted_bytes: usize,
}

/// The step of the file at `path`.
fn asker(path: &ProjectPath) -> Asker {
    Asker {
        path: path.clone(),
        step: Step::Table(STATED),
    }
}

/// Whether the changed rows name every row a step can ask this about. A step with another
/// question runs in every publication, and so does one with more questions than a list
/// holds: which tables it asked is not known.
fn is_listed(question: &Question, listed: &BTreeSet<Form>) -> bool {
    matches!(question, Question::File(_))
        || question.form().is_some_and(|form| listed.contains(&form))
}

/// The bytes of one name among the files whose steps run in every publication.
fn unlisted_bytes_of(path: &ProjectPath) -> usize {
    size_of::<ProjectPath>().saturating_add(path.as_str().len())
}

impl FileSteps {
    /// The files whose steps can find something else: those of `changed`, the files that
    /// read one of these or a row of `rows`, and those whose step has no list.
    pub(super) fn concerned(
        &self,
        changed: BTreeSet<ProjectPath>,
        rows: &ChangedRows,
    ) -> BTreeSet<ProjectPath> {
        let mut due = changed;
        let mut readers = self.readers(due.iter().map(ProjectPath::as_str));
        let asked = self.askers.of_rows(rows, |_, _| None);
        readers.extend(asked.into_iter().filter_map(|asker| self.path(asker)));
        due.extend(readers);
        due.extend(self.unlisted.iter().cloned());
        due
    }

    /// The files whose steps read anything of one of the files at `paths`.
    pub(super) fn readers<'path>(
        &self,
        paths: impl IntoIterator<Item = &'path str>,
    ) -> BTreeSet<ProjectPath> {
        let readers = self.askers.of_files(paths).into_iter();
        readers.filter_map(|asker| self.path(asker)).collect()
    }

    fn path(&self, number: AskerId) -> Option<ProjectPath> {
        self.askers.name(number).map(|asker| asker.path.clone())
    }

    /// Runs `step` for each file of `due`, and gives the results in the same order. With
    /// `capture` each comes with the list of what the step read, unless it went through all
    /// files.
    pub(super) fn run<R: Send>(
        &self,
        due: &[ProjectPath],
        (capture, is_in_pass): (bool, bool),
        step: impl Fn(&str) -> R + Send + Sync,
    ) -> Vec<(R, Option<Questions>)> {
        let interned = Arc::new(Interned::beside(&self.askers));
        let run = |at: usize| {
            let path = due[at].as_str();
            if capture {
                record_step(path, &interned, || step(path))
            } else {
                (step(path), None)
            }
        };
        // A worker that waits for others inside a pass can take up another pass, which
        // waits for these tables.
        if is_in_pass {
            (0..due.len()).map(run).collect()
        } else {
            each_position(due.len(), run)
        }
    }

    /// Takes over what the step of the file at `path` asked. Without a list, or with a
    /// question about a table whose changed rows are not `listed`, the step runs in every
    /// publication.
    pub(super) fn register(
        &mut self,
        path: &ProjectPath,
        questions: Option<Questions>,
        listed: &BTreeSet<Form>,
    ) {
        let questions = questions.filter(|questions| {
            let mut asked = questions.as_slice().iter();
            asked.all(|question| is_listed(question, listed))
        });
        if let Some(questions) = questions {
            self.list(path);
            self.askers.register(&asker(path), questions);
        } else {
            self.run_always(path);
        }
    }

    /// Lets the step of the file at `path` run in every publication.
    pub(super) fn run_always(&mut self, path: &ProjectPath) {
        self.askers.forget(&asker(path));
        if self.unlisted.insert(path.clone()) {
            self.unlisted_bytes = self.unlisted_bytes.saturating_add(unlisted_bytes_of(path));
        }
    }

    /// Takes the step of a file that is gone out.
    pub(super) fn remove(&mut self, path: &ProjectPath) {
        self.list(path);
        self.askers.forget(&asker(path));
    }

    fn list(&mut self, path: &ProjectPath) {
        if self.unlisted.remove(path) {
            self.unlisted_bytes = self.unlisted_bytes.saturating_sub(unlisted_bytes_of(path));
        }
    }

    /// Whether the step of the file at `path` runs in every publication.
    pub(super) fn is_unlisted(&self, path: &ProjectPath) -> bool {
        self.unlisted.contains(path)
    }

    /// How many steps run in every publication.
    pub(super) fn unlisted(&self) -> usize {
        self.unlisted.len()
    }

    /// The bytes of the list of what the step of the file at `path` asked.
    pub(super) fn list_bytes(&self, path: &ProjectPath) -> usize {
        size_of_val(self.askers.questions(&asker(path)))
    }

    /// The bytes a publication is charged for what the steps asked and for the names of the
    /// files without a list.
    pub(super) const fn bytes(&self) -> usize {
        self.askers.bytes().saturating_add(self.unlisted_bytes)
    }
}

impl Namespaces<'_> {
    pub(super) fn is_rust_file(&self, path: &ProjectPath) -> bool {
        let file = self.source_files.0.get(path.as_str());
        file.is_some_and(|file| file.language == Some(ShippedLanguage::Rust))
    }

    /// Every Rust file, whose steps all run when nothing is held.
    pub(super) fn rust_paths(&self) -> Vec<ProjectPath> {
        let files = self.source_files.0.values();
        files
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
            .map(|file| file.document.path.clone())
            .collect()
    }

    /// The files of `changed`, with those that have other crate keys or another admission.
    pub(super) fn touched_files(&self, changed: &[ProjectPath]) -> BTreeSet<ProjectPath> {
        match &self.reselected {
            Some(reselected) => touched(changed, reselected),
            None => changed.iter().cloned().collect(),
        }
    }
}
