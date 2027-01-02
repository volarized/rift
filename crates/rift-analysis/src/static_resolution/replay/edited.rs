//! Edits of the declarations of a file, and the steps over other files they reach.
//!
//! A step that names a declaration of another file reads that declaration, and what it looks
//! up by name it asks the tables. So it lists the declaration ([`Question::Declaration`])
//! beside its questions, misses included, and not the file. After an edit it runs again when
//! the edit touches a declaration it read or changes an answer: a new name changes the
//! answer of each step that found nothing at that name, in the module or through a glob of
//! it. What the edit only moves keeps its name, so it reaches no step.
//!
//! A step reads another Python file by names, and lists each name it asked for
//! ([`super::record_name`]). A name stands for all the file states of it in any scope, so one
//! that appears, or a second binding of it, reaches the steps that asked for it before.
//!
//! There are no tables of the names an ECMAScript module exports. A step asks the module
//! itself, name by name ([`Question::Export`]), and reads on inside it from the declaration
//! it finds. So an edit of a module is known by the names it reaches ([`ModuleEdit`]): each
//! that leads to an edited statement. Where no name leads to the edit, in a function body
//! that states nothing to others, only the steps that read the syntax tree run again.
//!
//! A module that exports everything of another passes on names its own text does not state.
//! When such a statement comes or goes, the names of the other module decide who runs again
//! ([`Stars`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::{ProjectPath, SourceLocation, SourceUnitId};
use rift_protocol::identity::SymbolAddress;
use rift_syntax::{
    ByteRange, DeclarationEdit, EcmaScriptKeyword, EditShift, ModuleEdit, ShippedLanguage,
    SyntaxFacts, SyntaxSymbol,
};

use super::super::javascript_exports::{Exports, Names};
use super::askers::{Asker, AskerId, Askers, Question, Questions, Step};
use super::lookups::Interned;
use super::{
    File, Index, RustContext, ShiftedFile, Source, Work, admissions_outside, record_placeless_step,
};

/// How many ECMAScript files of one publication are compared name by name, which parses both
/// versions of each. A change of more files than this, as when a branch is checked out, runs
/// most steps in any case.
pub(super) const COMPARED_MODULES_MAX: usize = 64;

/// What an edit changed of a file.
#[derive(Clone, Debug)]
enum Edit {
    /// The text is as it was, and only declarations its aliases name moved.
    Places,
    /// Declarations of a Rust file, names of a Python file.
    Declarations(DeclarationEdit),
    /// A function body of an ECMAScript file, of which no other file reads anything but the
    /// syntax tree, places, and the results of the functions with these qualified names.
    Body(BTreeSet<Box<str>>),
    /// Names of an ECMAScript module.
    Names(ModuleEdit),
}

/// The languages whose changed answers are known beside an edit.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Known {
    pub(super) rust: bool,
    pub(super) python: bool,
    pub(super) ecmascript: bool,
}

/// A changed file whose edit is known by what it touches.
#[derive(Clone, Debug)]
pub(super) struct EditedFile {
    unit: SourceUnitId,
    language: ShippedLanguage,
    edit: Edit,
}

impl EditedFile {
    /// Whether every step that read the file as a whole runs again.
    fn reaches_whole(&self) -> bool {
        match &self.edit {
            Edit::Places => !self.language.is_ecmascript(),
            Edit::Declarations(_) | Edit::Names(_) => true,
            Edit::Body(results) => !results.is_empty(),
        }
    }

    /// Whether every step that read the syntax tree of the file runs again.
    const fn reaches_tree(&self) -> bool {
        matches!(self.edit, Edit::Body(_) | Edit::Names(_))
    }

    /// Whether a step with these `questions` read something of the file at `path` that is
    /// not as it was: a declaration the edit touches, the bindings around a type written
    /// there, a name it reaches, or an identity of the module other than `module`. A step
    /// without a full list may have.
    fn reaches(
        &self,
        path: &str,
        questions: &[Arc<Question>],
        module: Option<&SymbolAddress>,
    ) -> bool {
        let mut questions = questions.iter().map(Arc::as_ref);
        match &self.edit {
            Edit::Places => false,
            Edit::Body(results) => {
                !results.is_empty()
                    && questions.any(|question| match question {
                        Question::Result(file, name) => {
                            file.as_ref() == path && results.contains(name)
                        }
                        Question::Unlisted(_) => true,
                        _ => false,
                    })
            }
            Edit::Declarations(edit) => questions.any(|question| match question {
                Question::Declaration(file, name, ordinal) => {
                    file.as_ref() == path && edit.touches(name, *ordinal)
                }
                Question::Bindings(file) => file.as_ref() == path && !edit.keeps_bindings(),
                Question::Unlisted(_) => true,
                _ => false,
            }),
            Edit::Names(edit) => questions.any(|question| match question {
                Question::Export(file, name) => file.as_ref() == path && edit.reaches_export(name),
                Question::Declaration(file, name, _) | Question::Result(file, name) => {
                    file.as_ref() == path && edit.reaches_declaration(name)
                }
                Question::Module(file, held) => file.as_ref() == path && held.as_ref() != module,
                Question::Unlisted(_) => true,
                _ => false,
            }),
        }
    }
}

/// A module that an edited one no longer exports everything of.
struct GoneStar<'source> {
    path: Arc<str>,
    /// What it exports now; `None` when that is open.
    names: Option<Names<'source>>,
}

/// The modules an edited module exports everything of since the edit, or no longer does, as
/// they are in the present publication.
///
/// A step that looks for a name goes through these modules when the edited one does not
/// export the name itself, and asks each for it. So one that left concerns the steps that
/// asked it for a name it has. What it had and lost with this publication reaches these
/// steps through the edit of the file that had it.
///
/// A module that came concerns every step that asks for a name it has. The others find
/// nothing there, so their results stay. But they would ask that module now, and a name that
/// comes there later has to reach them: they are listed with these questions.
enum Stars<'source> {
    Same,
    /// One of the modules is not found, or it is open what it exports.
    Open,
    Known {
        gone: Vec<GoneStar<'source>>,
        /// The names of the modules that came.
        names: Names<'source>,
        /// The files that state them.
        modules: Vec<Arc<str>>,
        /// What a step reads on the way through these files, but for the name.
        way: Questions,
    },
}

impl<'source> Stars<'source> {
    /// Those of the file at `path`. Without an `index` every one that differs is open.
    fn of(index: Option<&Index<'source>>, askers: &Askers, path: &str, edit: &Edit) -> Self {
        let Edit::Names(edit) = edit else {
            return Self::Same;
        };
        if edit.stars_gone().chain(edit.stars_came()).next().is_none() {
            return Self::Same;
        }
        let known = index.and_then(|index| Self::known(index, askers, path, edit));
        known.unwrap_or(Self::Open)
    }

    fn known(
        index: &Index<'source>,
        askers: &Askers,
        path: &str,
        edit: &ModuleEdit,
    ) -> Option<Self> {
        let file = index.files.0.get(path)?;
        let exports = Exports {
            files: &index.files,
            modes: &index.javascript,
            names: None,
        };
        let mut gone = Vec::new();
        for module in edit.stars_gone() {
            let found = exports.imported_module(file, module, &mut Work::new())?;
            let module = std::iter::once(module);
            let names = exports.star_names(file, module, &mut Work::new());
            gone.push(GoneStar {
                path: found.document.path.as_str().into(),
                names: names.map(|(names, _)| names),
            });
        }
        let interned = Arc::new(Interned::beside(askers));
        let (came, way) = record_placeless_step("", &interned, || {
            exports.star_names(file, edit.stars_came(), &mut Work::new())
        });
        let (names, modules) = came?;
        Some(Self::Known {
            gone,
            names,
            modules: modules.into_iter().map(Arc::from).collect(),
            way: way?,
        })
    }

    /// What `asker` asks more than its `questions`, when it can keep its result; `None` when
    /// a name it asked the module at `path` for can lead elsewhere now.
    fn met_by(
        &self,
        path: &str,
        asker: &Asker,
        questions: &[Arc<Question>],
    ) -> Option<Vec<Arc<Question>>> {
        if matches!(self, Self::Same) {
            return Some(Vec::new());
        }
        // No module passes on the default export of another this way.
        let exports = questions
            .iter()
            .filter_map(|question| match question.as_ref() {
                Question::Export(file, name)
                    if file.as_ref() == path && !EcmaScriptKeyword::Default.matches(name) =>
                {
                    Some(name)
                }
                _ => None,
            });
        let exports = exports.collect::<Vec<_>>();
        if exports.is_empty() {
            return Some(Vec::new());
        }
        let Self::Known {
            gone,
            names,
            modules,
            way,
        } = self
        else {
            return None;
        };
        let holds = |question: &Question| {
            let found = questions.binary_search_by(|held| (**held).cmp(question));
            found.is_ok()
        };
        // A step lists nothing it reads of its own file, and no single name of a file it
        // reads as a whole.
        let own = asker.path.as_str();
        let came_to = |module: &Arc<str>, name: &str| {
            module.as_ref() == own
                || holds(&Question::File(Arc::clone(module)))
                || holds(&Question::Export(Arc::clone(module), name.into()))
        };
        let is_reached = |name: &str| {
            names.has(name)
                || gone.iter().any(|star| {
                    let has_name = star.names.as_ref().is_none_or(|names| names.has(name));
                    has_name && came_to(&star.path, name)
                })
        };
        if exports.iter().any(|name| is_reached(name)) || asker.step != Step::Primary {
            return None;
        }
        let is_own = |question: &Question| match question {
            Question::File(file) | Question::Part(file) => file.as_ref() == own,
            _ => false,
        };
        let way = way.as_slice().iter();
        let way = way.filter(|question| !is_own(question));
        let others = modules.iter().filter(|module| module.as_ref() != own);
        let of_names = others.flat_map(|module| {
            let names = exports.iter();
            names.map(move |name| Question::Export(Arc::clone(module), (*name).clone()))
        });
        let more = way.cloned().chain(of_names.map(Arc::new));
        Some(more.filter(|question| !holds(question)).collect())
    }
}

/// The steps that read a changed file, by what becomes of them.
#[derive(Default)]
pub(super) struct Readers {
    /// Those that run again.
    pub(super) again: BTreeSet<AskerId>,
    /// What others ask from now on beside what they asked, with the result they have.
    pub(super) asking: BTreeMap<AskerId, Vec<Arc<Question>>>,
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
                language: ShippedLanguage::Rust,
                edit: Edit::Places,
            });
        }
        let (held, placement) = (&self.placement, file.document.placement);
        let is_placed_alike = held.origin() == placement.origin()
            && held.unit() == placement.unit()
            && held.identity_path() == placement.identity_path()
            && held.module() == placement.module()
            && held.module_path() == placement.module_path()
            && held.rust_inherited_macros() == placement.rust_inherited_macros()
            && held.rust_package() == placement.rust_package();
        if !is_placed_alike
            || !self.same_chain_modules(file)
            || !self
                .predicates
                .iter()
                .map(AsRef::as_ref)
                .eq(file.condition_texts())
        {
            return None;
        }
        let (facts, old) = self.facts.upgrade().zip(self.content.upgrade())?;
        let edit = facts.declaration_edit(&old, file.document.facts, file.document.source)?;
        conditions_follow(&self.conditions, &file.conditions, edit.shift()).then_some(EditedFile {
            unit,
            language: ShippedLanguage::Rust,
            edit: Edit::Declarations(edit),
        })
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
            language: ShippedLanguage::Python,
            edit: Edit::Declarations(edit),
        })
    }

    /// What the edit from the source this was captured from to the ECMAScript file `file`
    /// reaches, when `file` stands for the same module of the project, and the graph admits
    /// the parameters and local names of every other statement as before. The earlier facts
    /// and text must still be held. Without `compares_names` only an edit that reaches no
    /// name is known.
    pub(super) fn edited_module(
        &self,
        file: &File<'_>,
        compares_names: bool,
    ) -> Option<EditedFile> {
        let language = file.language?;
        let (held, placement) = (&self.placement, file.document.placement);
        let edited = |edit| EditedFile {
            unit: placement.unit().clone(),
            language,
            edit,
        };
        if self.moved_aliases(file) {
            return Some(edited(Edit::Places));
        }
        // Of a dependency other files read which identity its placement gives a name.
        let is_dependency = matches!(
            placement.origin().location(),
            Some(SourceLocation::Dependency { .. })
        );
        let is_placed_alike = held.origin() == placement.origin()
            && held.unit() == placement.unit()
            && held.identity_path() == placement.identity_path()
            && held.module() == placement.module()
            && held.module_path() == placement.module_path()
            && held.rust_inherited_macros() == placement.rust_inherited_macros()
            && held.rust_package() == placement.rust_package()
            && held.logical_identity(".") == placement.logical_identity(".");
        if is_dependency || !is_placed_alike || !self.same_conditions(file) {
            return None;
        }
        let (facts, old) = self.facts.upgrade().zip(self.content.upgrade())?;
        let (now, source) = (file.document.facts, file.document.source);
        let (before, admitted) = (
            &self.package_binding_admission,
            &file.package_binding_admission,
        );
        if let Some(edit) = facts.ecmascript_body_edit(&old, now, source)
            && admissions_outside(&facts, before, edit.shift.old_inside())?
                == admissions_outside(now, admitted, edit.shift.new_inside())?
        {
            return Some(edited(Edit::Body(edit.results)));
        }
        if !compares_names {
            return None;
        }
        let edit = facts.module_edit(&old, now, source)?;
        let (old_kept, new_kept) = edit.kept().iter().copied().unzip::<_, _, Vec<_>, Vec<_>>();
        let before = admissions_in(&facts, before, &old_kept)?;
        let after = admissions_in(now, admitted, &new_kept)?;
        (before == after).then(|| edited(Edit::Names(edit)))
    }
}

/// What the graph admits of the parameters and local names of `facts` whose name `edit` does
/// not reach.
fn admissions_beside(
    facts: &SyntaxFacts,
    admitted: &[bool],
    edit: &DeclarationEdit,
) -> Option<Vec<bool>> {
    admissions_where(facts, admitted, |symbol| !edit.touches(&symbol.name, 0))
}

/// What the graph admits of those parameters and local names of `facts` that `is_read`
/// selects; `None` when it states another number of them.
fn admissions_where(
    facts: &SyntaxFacts,
    admitted: &[bool],
    is_read: impl Fn(&SyntaxSymbol) -> bool,
) -> Option<Vec<bool>> {
    let symbols = facts.symbols().iter();
    let bindings = symbols
        .filter(|symbol| symbol.is_package_binding())
        .collect::<Vec<_>>();
    if bindings.len() != admitted.len() {
        return None;
    }
    let read = bindings.iter().zip(admitted);
    let read = read.filter(|(symbol, _)| is_read(symbol));
    Some(read.map(|(_, admitted)| *admitted).collect())
}

/// What the graph admits of the parameters and local names of `facts` in the `statements`,
/// which are in order and do not overlap.
fn admissions_in(
    facts: &SyntaxFacts,
    admitted: &[bool],
    statements: &[ByteRange],
) -> Option<Vec<bool>> {
    let is_inside = |place: ByteRange| {
        let at = statements.partition_point(|statement| statement.end <= place.start);
        statements
            .get(at)
            .is_some_and(|statement| statement.encloses(place))
    };
    admissions_where(facts, admitted, |symbol| is_inside(symbol.item_range))
}

/// Whether the configuration admits each conditional item outside the edit as before. An
/// item inside it came or went, or is touched.
fn conditions_follow(
    before: &[(ByteRange, crate::analyzer::module::RustAdmission)],
    now: &[(ByteRange, crate::analyzer::module::RustAdmission)],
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
    /// changed. A Rust source several crates compile is left out, in the context `before` or
    /// `now`: its declarations stand at other placements too.
    pub(super) fn new(
        shifted: BTreeMap<&'files ProjectPath, &'files ShiftedFile>,
        edited: &'files BTreeMap<ProjectPath, EditedFile>,
        known: Known,
        (before, now): (Option<&RustContext>, Option<&RustContext>),
    ) -> Self {
        let shared = before.into_iter().chain(now).flat_map(|rust| &rust.shared);
        let shared = shared.map(|(path, _)| path).collect::<BTreeSet<_>>();
        let edited = edited.iter().filter(|(path, file)| match file.language {
            ShippedLanguage::Rust => known.rust && !shared.contains(path),
            ShippedLanguage::Python => known.python,
            _ => known.ecmascript,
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
        let known = Known {
            python: true,
            ..Known::default()
        };
        Self::new(shifted.collect(), edited, known, (None, None))
    }

    /// The changed files that keep all but places, with their units: every step over another
    /// file reads there what it read before, unless it read the syntax tree.
    pub(super) fn placed(&self) -> BTreeMap<&'files ProjectPath, &'files SourceUnitId> {
        let shifted = self.shifted.iter().map(|(path, file)| (*path, &file.unit));
        let edited = self.edited.iter().filter(|(_, file)| !file.reaches_whole());
        shifted
            .chain(edited.map(|(path, file)| (*path, &file.unit)))
            .collect()
    }

    pub(super) fn units(&self) -> BTreeSet<&'files SourceUnitId> {
        let shifted = self.shifted.values().map(|file| &file.unit);
        shifted
            .chain(self.edited.values().map(|file| &file.unit))
            .collect()
    }

    /// The steps that read one of the `changed` files and have to run again: all but those
    /// that read of it only what is as it was, as every step does of a file in `shifted`.
    /// The steps that ask for the identity of an ECMAScript module compare it with the one in
    /// `index`, and the modules such a file exports everything of are looked up there; no
    /// other step needs it.
    pub(super) fn readers<'changed>(
        &self,
        index: Option<&Index<'_>>,
        askers: &Askers,
        changed: impl IntoIterator<Item = &'changed ProjectPath>,
    ) -> Readers {
        let is_alike =
            |path: &&ProjectPath| self.shifted.contains_key(path) || self.edited.contains_key(path);
        let others = changed.into_iter().filter(|path| !is_alike(path));
        let mut found = askers.of_files(others.map(ProjectPath::as_str));
        let mut asking = BTreeMap::<_, Vec<_>>::new();
        for (path, file) in &self.edited {
            let path = path.as_str();
            if file.reaches_whole() {
                found.extend(askers.of(&Question::File(path.into())));
            }
            if file.reaches_tree() {
                found.extend(askers.of(&Question::Tree(path.into())));
            }
            let parts = askers.of(&Question::Part(path.into())).iter();
            let mut parts = parts.copied().peekable();
            if parts.peek().is_none() {
                continue;
            }
            let module = index.filter(|_| file.language.is_ecmascript());
            let module = module.and_then(|index| {
                let file = index.files.0.get(path)?;
                index.javascript_module_identity(file, &mut Work::new())
            });
            let stars = Stars::of(index, askers, path, &file.edit);
            for number in parts {
                let more = askers.name(number).and_then(|asker| {
                    let questions = askers.questions(asker);
                    let is_reached = file.reaches(path, questions, module.as_ref());
                    (!is_reached).then(|| stars.met_by(path, asker, questions))?
                });
                match more {
                    Some(more) if more.is_empty() => {}
                    Some(more) => asking.entry(number).or_default().extend(more),
                    None => {
                        found.insert(number);
                    }
                }
            }
        }
        Readers {
            again: found,
            asking,
        }
    }
}
