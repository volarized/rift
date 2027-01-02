//! Warm Python publications beside cold builds of the same tree.
//!
//! Every edit is published over the earlier tree and compared with a build without one, then
//! taken back and compared again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::{FileKey, ProjectPath};
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::Language;

use super::{
    OverlaidProject, assert_same_uses, behind_edit, places_in, project_with_metadata, sorted_uses,
    source_file, static_outputs,
};
use crate::{
    ArchiveMemberKind, ExactPackageLimits, IndexedFile, ModulePlacementInput, PackageSource,
    WorkspaceSemantics,
};

mod aliases;
mod names;

/// A file with its new text; `None` takes it out.
type Edit = (&'static str, Option<&'static str>);

const SHAPES: &str = "from .base import Base\n\n\nclass Shape(Base):\n    def name(self):\n        \
                      return 'shape'\n\n\nAlias = Shape\n";
const BASE: &str = "def one():\n    return 1\n\n\nclass Base:\n    def area(self):\n        \
                    return one()\n";
const TOOLS: &str = "def helper():\n    return 1\n\n\ndef other():\n    return helper()\n";
const APP: &str = "from lib import Shape\nfrom lib.tools import helper, stubbed\n\n\n\
                   def run():\n    helper()\n    stubbed()\n    shape = Shape()\n    \
                   return shape.area()\n";
const EXTRA: &str = "def thing():\n    return 1\n";
const EXTRA_USER: &str = "from extra import thing\n\n\ndef use():\n    return thing()\n";

/// Each file has a call or an import, because a pass that did no work is not held.
const TREE: &[(&str, &str)] = &[
    (
        "alone.py",
        "def inner():\n    return 1\n\n\ndef outer():\n    return inner()\n",
    ),
    ("app.py", APP),
    ("lib/__init__.py", "from .shapes import Shape\n"),
    ("lib/base.py", BASE),
    ("lib/shapes.py", SHAPES),
    ("lib/tools.py", TOOLS),
];

const SETUPTOOLS: &str = "[build-system]\nrequires = ['setuptools==80.9.0']\n\
                          build-backend = 'setuptools.build_meta'\n\
                          [tool.setuptools]\npy-modules = ['extra']\n\
                          package-dir = { '' = 'code' }\n";

/// The files of one tree. An untouched file keeps its facts from one publication to the next.
#[derive(Default)]
struct Tree {
    files: BTreeMap<&'static str, IndexedFile>,
    /// The files that edits replaced. The index holds its earlier publication, and so the
    /// facts an edit is compared with, while it builds the next one.
    replaced: Vec<IndexedFile>,
    manifests: BTreeMap<&'static str, (ProjectPath, FileKey, &'static str)>,
    /// The observed build paths; without any, none is known.
    paths: BTreeMap<rift_protocol::read::ProjectPath, Option<ArchiveMemberKind>>,
}

impl Tree {
    fn of(files: &[(&'static str, &'static str)]) -> Self {
        let mut tree = Self::default();
        for (path, text) in files {
            tree.edit((*path, Some(*text)));
        }
        tree
    }

    fn text(&self, path: &str) -> Option<String> {
        let file = self.files.get(path).map(|file| file.source().to_owned());
        let manifest = self.manifests.get(path);
        file.or_else(|| manifest.map(|(_, _, text)| (*text).to_owned()))
    }

    fn edit(&mut self, (path, text): Edit) {
        if std::path::Path::new(path).extension() == Some("toml".as_ref()) {
            self.manifests.remove(path);
            if let Some(text) = text {
                let key = crate::test_capture::static_key(text);
                let named = ProjectPath::new(path).expect("a manifest path");
                self.manifests.insert(path, (named, key, text));
            }
            return;
        }
        self.replaced.extend(self.files.remove(path));
        if let Some(text) = text {
            self.files.insert(path, source_file(path, text));
        }
    }

    fn publish(&self, revision: u64, previous: Option<&WorkspaceSemantics>) -> WorkspaceSemantics {
        let language = Language::from_identity_segment("python").expect("Python");
        let files = self.files.values().collect::<Vec<_>>();
        let sources = files
            .iter()
            .map(|file| {
                PackageSource::new(file.path(), file.source()).with_identity(file.file_key())
            })
            .collect::<Vec<_>>();
        let manifests = self.manifests.values();
        let manifests = manifests
            .map(|(path, key, text)| PackageSource::new(path, text).with_identity(key))
            .collect::<Vec<_>>();
        let input = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &manifests,
            &[],
            ExactPackageLimits::new(256, 1 << 20),
        )
        .expect("a captured tree");
        let input = if self.paths.is_empty() {
            input
        } else {
            input.with_build_paths(&self.paths).expect("observed paths")
        };
        WorkspaceSemantics::prepare_captured_project_facts_after(input, &files, revision, previous)
            .expect("an admitted tree")
            .build(previous.map(WorkspaceSemantics::graph))
            .expect("resolved uses")
            .semantics
    }

    /// Publishes the tree over `previous` and asserts that it equals a cold build.
    fn warm(&self, revision: u64, previous: &WorkspaceSemantics, step: &str) -> WorkspaceSemantics {
        let warm = self.publish(revision, Some(previous));
        assert_equal(&warm, &self.publish(revision, None), step);
        warm
    }
}

/// Asserts that a publication over an earlier one equals a build from nothing.
fn assert_equal(warm: &WorkspaceSemantics, cold: &WorkspaceSemantics, step: &str) {
    assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
    assert_eq!(static_outputs(warm), static_outputs(cold), "{step}");
    assert_same_uses(warm, cold);
}

/// The Python files resolved again, those replayed, and the steps that filled the tables.
fn counts(view: &WorkspaceSemantics) -> (usize, usize, usize) {
    let replay = view.static_resolution.replay.as_deref().expect("a record");
    (
        replay.recomputed_python,
        replay.reused_python,
        replay.python_steps,
    )
}

/// The declarations that one file states uses of, each by its address and its file. Where
/// they stand is left out, because an edit moves what follows it.
fn used_by(view: &WorkspaceSemantics, path: &str) -> BTreeSet<String> {
    let uses = view.static_occurrences();
    uses.filter(|used| used.binding.unit().key().as_str() == path)
        .filter_map(|used| Some((&used.target, used.target_binding.as_ref()?.unit())))
        .map(|(target, unit)| format!("{target:?} in {unit:?}"))
        .collect()
}

/// Publishes `edits` over `tree` and takes them back. `reader` is a file outside the edits
/// that has to state other uses while they hold. Returns the publications of the edits and
/// of the tree they were taken back to.
fn assert_edits(
    tree: &[(&'static str, &'static str)],
    edits: &[Edit],
    reader: Option<&str>,
) -> [WorkspaceSemantics; 2] {
    let mut tree = Tree::of(tree);
    let first = tree.publish(1, None);
    let before = edits
        .iter()
        .map(|(path, _)| (*path, tree.text(path)))
        .collect::<Vec<_>>();
    for edit in edits {
        tree.edit(*edit);
    }
    let edited = tree.warm(2, &first, "the edit");
    if let Some(reader) = reader {
        assert_ne!(
            used_by(&first, reader),
            used_by(&edited, reader),
            "{reader}"
        );
    }
    for (path, text) in before {
        let text = text.map(|text| &*Box::leak(text.into_boxed_str()));
        tree.edit((path, text));
    }
    let back = tree.warm(3, &edited, "the edit taken back");
    assert_eq!(static_outputs(&first), static_outputs(&back));
    [edited, back]
}

#[test]
fn a_python_body_edit_resolves_the_edited_file_only() {
    let mut tree = Tree::of(TREE);
    let first = tree.publish(1, None);
    assert_eq!(counts(&first).0, TREE.len());
    tree.edit((
        "lib/tools.py",
        Some(
            "def helper():\n    done = 1\n    return done\n\n\ndef other():\n    return helper()\n",
        ),
    ));
    let edited = tree.warm(2, &first, "a body edit");
    let (recomputed, reused, steps) = counts(&edited);
    // `app.py` calls into the edited file, and reads nothing of the body.
    assert_eq!((recomputed, reused), (1, TREE.len() - 1));
    assert!(steps <= 2 * 3, "two files, three chains: {steps}");
    let again = tree.warm(3, &edited, "no edit");
    assert_eq!(counts(&again), (0, TREE.len(), 0));
}

/// Half of the files import from the package file and half from the module it re-exports.
/// What they name lies behind the edited body, so it stands at another place.
#[test]
fn a_body_edit_of_a_widely_imported_file_runs_none_of_its_importers() {
    const IMPORTERS: usize = 40;
    const PACKAGE: &str = "from .shapes import Shape\n\n\ndef setup():\n    return 1\n\n\n\
                           def make():\n    return Shape()\n";
    const MODULE: &str = "def early():\n    return 1\n\n\nclass Shape:\n    \
                          def __init__(self, part):\n        self.part = part\n\n    \
                          def area(self):\n        return early()\n\n\nAlias = Shape\n";
    let mut files = vec![("web/__init__.py", PACKAGE), ("web/shapes.py", MODULE)];
    for number in 0..IMPORTERS {
        let from = if number % 2 == 0 { "web" } else { "web.shapes" };
        let name = if number % 2 == 0 { "make" } else { "early" };
        let text = format!(
            "from {from} import Shape, {name}\n\n\ndef use{number}():\n    {name}()\n    \
             shape = Shape(1)\n    shape.part\n    return shape.area()\n"
        );
        let path = format!("use{number:02}.py");
        files.push((&*path.leak(), &*text.leak()));
    }
    let mut tree = Tree::of(&files);
    let first = tree.publish(1, None);
    let mut previous = tree.warm(2, &first, "no edit");
    let mut revision = 2;
    for (path, source, edited) in [
        (
            "web/__init__.py",
            PACKAGE,
            "def setup():\n    found = 2\n    return found\n",
        ),
        (
            "web/shapes.py",
            MODULE,
            "def early():\n    found = 2\n    return found\n",
        ),
    ] {
        let start = edited.split_once(':').expect("a function").0;
        let written = format!("{start}:\n    return 1\n");
        assert_eq!(source.matches(&written).count(), 1);
        let after = &*source.replacen(&written, edited, 1).leak();
        for text in [after, source] {
            tree.edit((path, Some(text)));
            revision += 1;
            previous = tree.warm(revision, &previous, path);
            assert_eq!(counts(&previous).0, 1, "{path}");
        }
    }
    assert_eq!(static_outputs(&first), static_outputs(&previous));
}

/// What a body makes visible outside: each edit gives `use.py` other uses, though it lies in
/// a function body of `shapes.py`.
#[test]
fn a_body_edit_that_other_files_read_reaches_them() {
    const PARTS: &str = "class One:\n    def leaf(self):\n        return 1\n\n\n\
                         class Two:\n    def leaf(self):\n        return 2\n";
    const HOLDS: &str = "from parts import One, Two\n\n\nclass Shape:\n    \
                         def __init__(self):\n        self.part = One()\n";
    const USES: &str = "from shapes import Shape\n\n\ndef use(shape: Shape):\n    \
                        return shape.part.leaf()\n";
    const THROUGH: &str = "from parts import One, Two\n\n\nclass Shape:\n    \
                           def __init__(self):\n        held = One()\n        \
                           self.part = held\n";
    let tree =
        |shapes: &'static str| [("parts.py", PARTS), ("shapes.py", shapes), ("use.py", USES)];
    let member = HOLDS.replacen("self.part = One()", "self.part = Two()", 1);
    let member = &*member.leak();
    assert_edits(&tree(HOLDS), &[("shapes.py", Some(member))], Some("use.py"));
    let gone = HOLDS.replacen("self.part = One()", "part = One()", 1);
    let gone = &*gone.leak();
    assert_edits(&tree(HOLDS), &[("shapes.py", Some(gone))], Some("use.py"));
    // The member holds what a local name of the method holds.
    let local = THROUGH.replacen("held = One()", "held = Two()", 1);
    let local = &*local.leak();
    assert_edits(
        &tree(THROUGH),
        &[("shapes.py", Some(local))],
        Some("use.py"),
    );
}

/// The decorator of a class in a body says which arguments construct that class.
#[test]
fn a_decorator_bound_in_a_body_reaches_the_importers() {
    const SHAPES: &str = "class Shape:\n    def __init__(self):\n        \
                          from dataclasses import dataclass\n\n        @dataclass\n        \
                          class Inner:\n            size: int\n\n        self.kind = Inner\n";
    const USES: &str = "from shapes import Shape\n\n\ndef use(shape: Shape):\n    \
                        return shape.kind(size=1)\n";
    let other = SHAPES.replacen(
        "from dataclasses import dataclass",
        "from functools import cache as dataclass",
        1,
    );
    let tree = [("shapes.py", SHAPES), ("use.py", USES)];
    assert_edits(&tree, &[("shapes.py", Some(other.leak()))], Some("use.py"));
}

/// `inner` binds the name that `__init__` checks before it writes the member. A name of its
/// own leaves the importer as it is, and `nonlocal` makes it the checked one.
#[test]
fn a_name_bound_behind_its_check_reaches_the_importers() {
    const SHAPES: &str = "class One:\n    def leaf(self):\n        return 1\n\n\n\
                          class Shape:\n    def __init__(self, part):\n        \
                          if not isinstance(part, One):\n            return\n\n        \
                          def inner():\n            return 2\n\n        self.part = part\n";
    const USES: &str = "from shapes import Shape\n\n\ndef use(shape: Shape):\n    \
                        return shape.part.leaf()\n";
    let tree = [("shapes.py", SHAPES), ("use.py", USES)];
    let own = SHAPES.replacen("return 2", "part = 2\n            return part", 1);
    for view in assert_edits(&tree, &[("shapes.py", Some(own.leak()))], None) {
        assert_eq!(counts(&view).0, 1);
        let used = used_by(&view, "use.py");
        assert!(
            used.iter().any(|used| used.contains("#One/leaf")),
            "{used:?}"
        );
    }
    let bound = SHAPES.replacen("return 2", "nonlocal part\n            part = 2", 1);
    assert_edits(&tree, &[("shapes.py", Some(bound.leak()))], Some("use.py"));
}

/// A check in a body gives the member it is written to its class, or no longer does.
#[test]
fn a_check_around_a_written_member_reaches_the_importers() {
    const SHAPES: &str = "class One:\n    def leaf(self):\n        return 1\n\n\n\
                          class Shape:\n    def __init__(self, part):\n        \
                          if part:\n            self.part = part\n";
    const USES: &str = "from shapes import Shape\n\n\ndef use(shape: Shape):\n    \
                        return shape.part.leaf()\n";
    let tree = [("shapes.py", SHAPES), ("use.py", USES)];
    let checked = SHAPES.replacen("if part:", "if isinstance(part, One):", 1);
    assert_edits(
        &tree,
        &[("shapes.py", Some(checked.leak()))],
        Some("use.py"),
    );
}

/// Bodies of `early` whose changes no other file reads.
const INSIDE: &[&str] = &[
    "    return 2\n",
    "    'Runs early.'\n    return 1\n",
    "    found = 2\n    return found\n",
];

/// Bodies of `early` that name something the module binds or declares.
const VISIBLE: &[&str] = &[
    "    global LIMIT\n    LIMIT = Two\n    return 1\n",
    "    global fresh\n    fresh = Two\n    return 1\n",
    "    global __all__\n    __all__ = ['make']\n    return 1\n",
    "    ROWS.append(Two())\n    return 1\n",
    "    LIMIT = Two\n    return LIMIT\n",
    "    Shape.area = None\n    return 1\n",
    "    make = Two\n    return make\n",
    "    del LIMIT\n    return 1\n",
    "    from other import Two as Alias\n    return Alias\n",
    "    def make():\n        return Two()\n\n    return make\n",
    "    class Shape:\n        def area(self):\n            return 1\n\n    return Shape\n",
    "    type = One\n    return type\n",
    "    return [LIMIT for LIMIT in ROWS]\n",
    "    return lambda make: make()\n",
    "    if (made := make()):\n        return made\n    return 1\n",
    "    for early in ROWS:\n        early()\n    return 1\n",
];

/// Edits of one body, each against a cold build, forwards and back. The first ones stay
/// inside it, and the others are visible through a name of the module or a declaration.
#[test]
fn body_edits_of_every_kind_equal_a_cold_build() {
    const MODULE: &str = "from other import One, Two\n\nLIMIT = One\nROWS = []\n\n\n\
                          def early():\n    return 1\n\n\ndef make():\n    \
                          return One()\n\n\nclass Shape:\n    def area(self):\n        \
                          return early()\n\n\nAlias = Shape\nmade = make()\n";
    // `app/late.py` and `other.py` read nothing of the edited file. Each has a call, because
    // a pass that did no work is not held.
    const TREE: &[(&str, &str)] = &[
        ("app/__init__.py", "from .module import Alias, make\n"),
        ("app/module.py", MODULE),
        (
            "app/late.py",
            "def start():\n    return 1\n\n\ndef run():\n    return start()\n",
        ),
        (
            "other.py",
            "class One:\n    pass\n\n\nclass Two:\n    pass\n\n\n\
             def both():\n    return One(), Two()\n",
        ),
        (
            "star.py",
            "from app.module import *\n\n\ndef use():\n    make()\n    return LIMIT()\n",
        ),
        (
            "use.py",
            "from app import Alias, make\nfrom app.module import LIMIT, ROWS, early, made\n\n\n\
             def use():\n    early()\n    LIMIT()\n    make()\n    ROWS[0]\n    \
             made\n    return Alias().area()\n",
        ),
    ];
    let states = |view: &WorkspaceSemantics, path: &str, names: &[&str]| {
        let used = used_by(view, path);
        for name in names {
            assert!(
                used.iter().any(|used| used.contains(name)),
                "{name}: {used:?}"
            );
        }
    };
    let first = Tree::of(TREE).publish(1, None);
    states(&first, "use.py", &["#early", "#make", "#Shape/area"]);
    states(&first, "star.py", &["#make"]);
    let inside = INSIDE.iter().map(|early| (early, true));
    let visible = VISIBLE.iter().map(|early| (early, false));
    for (early, is_inside) in inside.chain(visible) {
        let after = MODULE.replacen("    return 1\n", early, 1);
        let views = assert_edits(TREE, &[("app/module.py", Some(after.leak()))], None);
        for view in &views {
            let (recomputed, reused, _) = counts(view);
            assert_eq!(recomputed + reused, TREE.len(), "{early}");
            if is_inside {
                assert_eq!(recomputed, 1, "{early}");
            } else {
                assert!(reused >= 2, "{early}: {reused}");
            }
            states(view, "use.py", &["#early"]);
        }
    }
}

/// A local name of a function is no name of its module. The importer finds the module of
/// that name, whether the function binds it or not.
#[test]
fn a_local_name_does_not_hide_a_module_of_its_name() {
    const PACKAGE: &str = "def setup():\n    late = 1\n    return late\n";
    const WITHOUT: &str = "def setup():\n    return 1\n";
    const LATE: &str = "def run():\n    return 1\n";
    const USES: &str = "from app import late\n\n\ndef use():\n    return late.run()\n";
    let mut tree = Tree::of(&[("app/__init__.py", PACKAGE), ("use.py", USES)]);
    let first = tree.publish(1, None);
    tree.edit(("app/__init__.py", Some(WITHOUT)));
    let without = tree.warm(2, &first, "the local name left");
    tree.edit(("app/late.py", Some(LATE)));
    let with = tree.warm(3, &without, "a module of that name");
    assert_ne!(used_by(&without, "use.py"), used_by(&with, "use.py"));
    tree.edit(("app/__init__.py", Some(PACKAGE)));
    let hidden = tree.warm(4, &with, "the local name is back");
    assert_eq!(used_by(&with, "use.py"), used_by(&hidden, "use.py"));
}

/// A base from outside the sources leaves the methods of the class known, also when a star
/// import re-exports it. A local name of the re-exporting module changes nothing.
#[test]
fn a_local_name_changes_no_base_another_module_re_exports() {
    const WRITER: &str = "class Other:\n    def __init__(self):\n        self.reached = 1\n";
    const STAR: &str = "from .bases import *\n\n\ndef setup():\n    return 1\n";
    const LISTED: &str = "__all__ = ['json']\n\n\ndef setup():\n    return 1\n";
    const BASES: &str = "from json import JSONEncoder\n";
    const CLASS: &str = "    def run(self):\n        return self.reached()\n\n    \
                         def reached(self):\n        return 1\n";
    let star = format!("from app import JSONEncoder\n\n\nclass Own(JSONEncoder):\n{CLASS}");
    let listed = format!("from app import *\n\n\nclass Own(json.JSONEncoder):\n{CLASS}");
    let (star, listed) = (&*star.leak(), &*listed.leak());
    for (package, module, uses, local) in [
        (
            STAR,
            "app/bases.py",
            star,
            "    JSONEncoder = 1\n    return 1\n",
        ),
        (
            LISTED,
            "app/json.py",
            listed,
            "    import json\n    return 1\n",
        ),
    ] {
        let mut tree = Tree::of(&[
            ("app/__init__.py", package),
            (module, BASES),
            ("writer.py", WRITER),
            ("use.py", uses),
        ]);
        let first = tree.publish(1, None);
        let after = package.replacen("    return 1\n", local, 1);
        tree.edit(("app/__init__.py", Some(after.leak())));
        let edited = tree.warm(2, &first, "a local name");
        assert_eq!(used_by(&first, "use.py"), used_by(&edited, "use.py"));
        if package == STAR {
            let used = used_by(&edited, "use.py");
            assert!(used.iter().any(|used| used.contains("reached")), "{used:?}");
        }
    }
}

/// The same in a worktree: the importers keep their passes and take the present places.
#[test]
fn a_body_edit_in_an_overlay_runs_none_of_the_importers() {
    let base = Tree::of(TREE);
    let files = base.files.values().collect::<Vec<_>>();
    let held = project_with_metadata(&files, &[], 1, None);
    let tools = ProjectPath::new("lib/tools.py").expect("source path");
    let changed = BTreeSet::from([tools.clone()]);
    let text = TOOLS.replacen("    return 1\n", "    done = 1\n    return done\n", 1);
    let after = source_file("lib/tools.py", &text);
    let replaced = |file: &&IndexedFile| *file.path() == tools;
    let at = files.iter().position(replaced).expect("the module");
    let mut files = files;
    files[at] = &after;
    let warm = OverlaidProject::build(&files, &[], 2, (&held, None), &changed);
    let cold = project_with_metadata(&files, &[], 2, None);
    assert_eq!(warm.uses(&held), sorted_uses(cold.static_uses()));
    let replay = warm.semantics.static_resolution.replay.as_deref();
    assert_eq!(replay.expect("a record").recomputed_python, 1);
}

/// A module whose first body is edited, above one declaration of every kind that
/// [`PLACED_READERS`] name.
const PLACED: &str = "from dataclasses import dataclass\n\n\ndef early():\n    return 1\n\n\n\
                      LIMIT = 1\n\n\ndef helper(part):\n    return part\n\n\nclass Leaf:\n    \
                      def leaf(self):\n        return 1\n\n\nclass Shape:\n    \
                      def __init__(self):\n        self.part = Leaf()\n\n    \
                      def area(self):\n        return 1\n\n\n@dataclass\nclass Row:\n    \
                      size: int\n";

/// The body of `early` as it is, after one edit, and after another one.
const PLACED_BODIES: [&str; 3] = [
    "    return 1\n",
    "    done = 1\n    return done\n",
    "    done = 1\n    more = done\n    return more\n",
];

/// The files that read [`PLACED`], each with the declarations its rows name there.
const PLACED_READERS: [(&str, &str, &[&str]); 7] = [
    (
        "app/__init__.py",
        "from .module import helper\n",
        &["#helper"],
    ),
    (
        "calls.py",
        "from app.module import helper\n\n\ndef use():\n    return helper(1)\n",
        &["#helper"],
    ),
    (
        "fields.py",
        "from app.module import Row\n\n\ndef use():\n    return Row(size=1)\n",
        &["#Row", "#Row/size"],
    ),
    (
        "members.py",
        "from app.module import Shape\n\n\ndef use(shape: Shape):\n    shape.area()\n    \
         return shape.part.leaf()\n",
        &["#Shape", "#Shape/area", "#Shape/part", "#Leaf/leaf"],
    ),
    (
        "reexported.py",
        "from app import helper\n\n\ndef use():\n    return helper(1)\n",
        &["#helper"],
    ),
    (
        "values.py",
        "from app.module import LIMIT\n\n\ndef use():\n    return LIMIT\n",
        &["#LIMIT"],
    ),
    (
        "whole.py",
        "from app import module\n\n\ndef use():\n    return module.helper(module.LIMIT)\n",
        &["#helper", "#LIMIT"],
    ),
];

const PLACED_PATH: &str = "app/module.py";

fn placed_text(body: usize) -> &'static str {
    let text = PLACED.replacen(PLACED_BODIES[0], PLACED_BODIES[body], 1);
    Box::leak(text.into_boxed_str())
}

fn placed_tree() -> Tree {
    let readers = PLACED_READERS.iter().map(|(path, text, _)| (*path, *text));
    let files = readers.chain([(PLACED_PATH, PLACED)]).collect::<Vec<_>>();
    Tree::of(&files)
}

/// The files that import from a module are kept over an edit of a body above everything they
/// name there, and each of their rows states where its target stands now.
#[test]
fn a_kept_importer_states_the_present_place_of_each_target() {
    let mut tree = placed_tree();
    let mut held = tree.publish(1, None);
    for (path, _, names) in PLACED_READERS {
        let places = places_in(&held, path, PLACED_PATH);
        for name in names {
            let is_named = places.iter().any(|(target, ..)| {
                let end = target.find(name).map(|at| at + name.len());
                end.is_some_and(|end| !target[end..].starts_with(['/', '_']))
            });
            assert!(is_named, "{path} names {name}: {places:?}");
        }
    }
    let at = PLACED.find(PLACED_BODIES[0]).expect("the body");
    // Two edits in a row, then both taken back one by one.
    for (revision, (before, after)) in (2..).zip([(0, 1), (1, 2), (2, 1), (1, 0)]) {
        let step = format!("body {before} to {after}");
        tree.edit((PLACED_PATH, Some(placed_text(after))));
        let warm = tree.warm(revision, &held, &step);
        let (recomputed, reused, _) = counts(&warm);
        assert_eq!((recomputed, reused), (1, PLACED_READERS.len()), "{step}");
        let lengths = (placed_text(before).len(), placed_text(after).len());
        for (path, ..) in PLACED_READERS {
            let expected = behind_edit(places_in(&held, path, PLACED_PATH), at, lengths);
            assert_eq!(
                places_in(&warm, path, PLACED_PATH),
                expected,
                "{path}: {step}"
            );
        }
        held = warm;
    }
}

/// The same in a worktree, for one edit and for a second one after it.
#[test]
fn a_kept_importer_in_an_overlay_states_the_present_place_of_each_target() {
    let tree = placed_tree();
    let files = tree.files.values().collect::<Vec<_>>();
    let base = project_with_metadata(&files, &[], 1, None);
    let module = ProjectPath::new(PLACED_PATH).expect("source path");
    let at = files.iter().position(|file| *file.path() == module);
    let at = at.expect("the module");
    let changed = BTreeSet::from([module]);
    let edited = [1, 2].map(|body| source_file(PLACED_PATH, placed_text(body)));
    let mut earlier: Option<OverlaidProject> = None;
    for (revision, after) in (2..).zip(&edited) {
        let mut files = files.clone();
        files[at] = after;
        let follows = (&base, earlier.as_ref());
        let warm = OverlaidProject::build(&files, &[], revision, follows, &changed);
        let cold = project_with_metadata(&files, &[], revision, None);
        assert_eq!(
            warm.uses(&base),
            sorted_uses(cold.static_uses()),
            "{revision}"
        );
        for (path, ..) in PLACED_READERS {
            let places = places_in(&cold, path, PLACED_PATH);
            assert!(!places.is_empty(), "{path}");
            assert_ne!(places, places_in(&base, path, PLACED_PATH), "{path}");
        }
        let replay = warm.semantics.static_resolution.replay.as_deref();
        let recomputed = replay.expect("a record").recomputed_python;
        assert_eq!(recomputed, 1, "{revision}");
        earlier = Some(warm);
    }
}

/// An unchanged file gets its lookup tables when a pass reads one of them.
#[test]
fn an_edit_builds_the_tables_of_the_files_it_reads_only() {
    let built = |view: &WorkspaceSemantics| {
        let replay = view.static_resolution.replay.as_deref().expect("a record");
        replay.built_file_tables
    };
    let mut tree = Tree::of(TREE);
    let first = tree.publish(1, None);
    assert_eq!(built(&first), TREE.len());
    let again = tree.warm(2, &first, "no edit");
    assert_eq!(built(&again), 0);
    // No other file reads this one, and it reads no other.
    tree.edit((
        "alone.py",
        Some("def inner():\n    return 2\n\n\ndef outer():\n    return inner()\n"),
    ));
    let edited = tree.warm(3, &again, "a body edit");
    assert_eq!(built(&edited), 1);
}

/// Uses of a library keep their order by target when no file changed, and take in the rows of
/// a changed file.
#[test]
fn library_uses_of_unchanged_files_keep_their_order() {
    let mut tree = Tree::of(&[
        ("a.py", "import os\n\n\ndef a():\n    return os.getcwd()\n"),
        ("b.py", "import os\n\n\ndef b():\n    return os.getcwd()\n"),
        ("c.py", "import os\n\n\ndef c():\n    return os.getpid()\n"),
    ]);
    let first = tree.publish(1, None);
    let uses = first.static_resolution.external.len();
    assert_ne!(uses, 0);
    let again = tree.warm(2, &first, "no edit");
    assert!(Arc::ptr_eq(
        &first.external_occurrence_order,
        &again.external_occurrence_order
    ));
    tree.edit((
        "b.py",
        Some("import os\n\n\ndef b():\n    os.getpid()\n    return os.getcwd()\n"),
    ));
    let edited = tree.warm(3, &again, "one more use");
    assert!(edited.static_resolution.external.len() > uses);
    tree.edit(("b.py", None));
    tree.warm(4, &edited, "a removed file");
}

#[test]
fn an_edit_of_another_language_selects_no_python_step() {
    let mut tree = Tree::of(TREE);
    tree.edit(("index.ts", Some("export function initial() {}\n")));
    tree.edit(("src/lib.rs", Some("pub fn initial() {}\n")));
    tree.edit(("Main.java", Some("class Main {}\n")));
    let first = tree.publish(1, None);
    tree.edit(("index.ts", Some("export function updated() {}\n")));
    let script = tree.warm(2, &first, "a TypeScript edit");
    assert_eq!(counts(&script), (0, TREE.len(), 0));
    tree.edit(("src/lib.rs", Some("pub fn updated() {}\npub struct New;\n")));
    let native = tree.warm(3, &script, "a Rust edit");
    assert_eq!(counts(&native), (0, TREE.len(), 0));
    tree.edit(("Main.java", Some("class Main {\n    void run() {}\n}\n")));
    let native = tree.warm(4, &native, "a Java edit");
    assert_eq!(counts(&native), (0, TREE.len(), 0));
    tree.edit(("index.ts", None));
    let removed = tree.warm(5, &native, "a removed TypeScript file");
    assert_eq!(counts(&removed), (0, TREE.len(), 0));
}

#[test]
fn a_declaration_edit_reaches_the_files_that_use_it() {
    let app = Some("app.py");
    // A rename, which also removes one declaration and adds another.
    let renamed = "def renamed():\n    return 1\n";
    assert_edits(TREE, &[("lib/tools.py", Some(renamed))], app);
    // A second declaration of the name.
    let twice = "def helper():\n    return 1\n\n\ndef helper():\n    return 2\n";
    assert_edits(TREE, &[("lib/tools.py", Some(twice))], None);
    // A name that is bound in a new place of the same file.
    let moved = "def other():\n    return helper()\n\n\ndef helper():\n    return 1\n";
    assert_edits(TREE, &[("lib/tools.py", Some(moved))], None);
}

#[test]
fn a_changed_import_or_reexport_reaches_the_files_behind_it() {
    let app = Some("app.py");
    let other = "from .tools import helper as Shape\n";
    assert_edits(TREE, &[("lib/__init__.py", Some(other))], app);
    // One more link in the chain, through a new file.
    let chained = [
        ("lib/__init__.py", Some("from .through import Shape\n")),
        ("lib/through.py", Some("from .shapes import Shape\n")),
    ];
    assert_edits(TREE, &chained, None);
    // The importing file itself.
    let direct = "from lib.shapes import Shape\n\n\ndef run():\n    return Shape()\n";
    assert_edits(TREE, &[("app.py", Some(direct))], None);
}

/// `app.py` lies outside the folder and imports a name the package file declares. While that
/// file is missing, the lookups that found nothing have to be known.
#[test]
fn an_added_or_removed_package_file_reaches_importers_outside_the_folder() {
    assert_edits(TREE, &[("lib/__init__.py", None)], Some("app.py"));
    let without = TREE
        .iter()
        .filter(|(path, _)| *path != "lib/__init__.py")
        .copied()
        .collect::<Vec<_>>();
    let declares = "class Shape:\n    def area(self):\n        return 1\n";
    assert_edits(
        &without,
        &[("lib/__init__.py", Some(declares))],
        Some("app.py"),
    );
}

#[test]
fn a_module_that_shadows_another_reaches_its_importers() {
    let app = Some("app.py");
    // A package comes before a module file of the same name.
    let package = "def helper():\n    return 2\n";
    assert_edits(TREE, &[("lib/tools/__init__.py", Some(package))], app);
    // A second import root holds the module too, and nothing orders the two.
    let project = "[project]\nname = 'service'\nversion = '1.0.0'\n";
    let rooted = [
        ("service/pyproject.toml", Some(project)),
        ("service/src/lib/tools.py", Some(package)),
    ];
    assert_edits(TREE, &rooted, app);
}

#[test]
fn a_stub_that_appears_or_vanishes_reaches_the_importers() {
    let stub = "def stubbed() -> int: ...\n";
    assert_edits(TREE, &[("lib/tools.pyi", Some(stub))], Some("app.py"));
    let both = [("lib/tools.pyi", Some(stub)), ("lib/tools.py", None)];
    assert_edits(TREE, &both, None);
}

#[test]
fn exported_names_and_star_imports_follow_their_module() {
    const NAMES: &str = "def visible():\n    return 1\n\n\ndef hidden():\n    return 2\n";
    let mut tree = TREE.to_vec();
    tree.push(("lib/names.py", NAMES));
    tree.push((
        "star.py",
        "from lib.names import *\nfrom lib.names import visible\n\n\ndef read():\n    \
         return visible() + hidden()\n",
    ));
    for names in [
        "__all__ = ['hidden']\n\n\ndef visible():\n    return 1\n\n\ndef hidden():\n    return 2\n",
        "__all__ = []\n",
        "from .tools import *\n",
        "def visible():\n    return 1\n",
    ] {
        assert_edits(&tree, &[("lib/names.py", Some(names))], None);
    }
}

#[test]
fn a_changed_base_class_changes_the_members_of_its_subclasses() {
    let app = Some("app.py");
    // `app.py` calls `area` on a subclass; the base declares it in a third file.
    let renamed = "class Base:\n    def size(self):\n        return 1\n";
    assert_edits(TREE, &[("lib/base.py", Some(renamed))], app);
    // The base gets a base of its own that declares the member.
    let deeper = [
        (
            "lib/base.py",
            Some("from .root import Root\n\n\nclass Base(Root):\n    pass\n"),
        ),
        (
            "lib/root.py",
            Some("class Root:\n    def area(self):\n        return 1\n"),
        ),
    ];
    assert_edits(TREE, &deeper, app);
    // The subclass drops its base, and gets another one.
    let bare = "class Shape:\n    def name(self):\n        return 'shape'\n";
    assert_edits(TREE, &[("lib/shapes.py", Some(bare))], app);
    let outside = "from somewhere import Base\n\n\nclass Shape(Base):\n    pass\n";
    assert_edits(TREE, &[("lib/shapes.py", Some(outside))], app);
}

#[test]
fn a_member_that_another_file_writes_reaches_its_readers() {
    let writer = "import lib.tools\nfrom lib.base import Base\n\nlib.tools.helper = None\n\
                  Base.area = None\n";
    assert_edits(TREE, &[("writer.py", Some(writer))], None);
    // The write moves within its file, and changes its receiver.
    let mut tree = TREE.to_vec();
    tree.push(("writer.py", writer));
    let moved = "import lib.shapes\nfrom lib.shapes import Shape\n\n\nShape.area = None\n";
    assert_edits(&tree, &[("writer.py", Some(moved))], None);
}

/// The member shares its name with an import that many files have. No instance holds what a
/// module binds, so none of them runs again.
#[test]
fn a_write_to_the_own_instance_wakes_no_reader_of_an_equal_import() {
    const READER: &str = "from api import path\n\n\ndef read():\n    return path()\n";
    const STORE: &str = "class Store:\n    def __init__(self):\n        self.root = open\n";
    let mut tree = Tree::of(&[
        ("api.py", "def path():\n    return path\n"),
        ("one.py", READER),
        ("store.py", STORE),
        ("three.py", READER),
        ("two.py", READER),
    ]);
    let first = tree.publish(1, None);
    let writes = "class Store:\n    def __init__(self):\n        self.root = open\n        \
                  self.path = ''\n";
    let mut previous = first;
    for (revision, text) in [(2, writes), (3, STORE)] {
        tree.edit(("store.py", Some(text)));
        previous = tree.warm(revision, &previous, "a write to the own instance");
        let (recomputed, _, steps) = counts(&previous);
        assert!(recomputed <= 1, "only the edited file: {recomputed}");
        assert!(steps <= 3, "one file, three chains: {steps}");
    }
}

/// `use.py` calls the member on both classes, so a write in the base reaches both calls and
/// one in the subclass only the second.
#[test]
fn a_write_that_moves_to_a_subclass_reaches_the_readers() {
    const BASE_WRITES: &str = "class First:\n    def area(self):\n        return 1\n\n    \
                               def hide(self):\n        self.area = None\n\n\n\
                               class Second(First):\n    def show(self):\n        return 1\n";
    const SUBCLASS_WRITES: &str = "class First:\n    def area(self):\n        return 1\n\n    \
                                   def hide(self):\n        return 1\n\n\n\
                                   class Second(First):\n    def show(self):\n        \
                                   self.area = None\n";
    let tree = [
        ("shapes.py", BASE_WRITES),
        (
            "use.py",
            "from shapes import First, Second\n\n\ndef first():\n    \
             return First().area()\n\n\ndef second():\n    return Second().area()\n",
        ),
    ];
    assert_edits(
        &tree,
        &[("shapes.py", Some(SUBCLASS_WRITES))],
        Some("use.py"),
    );
}

/// `Other` writes the member and is no ancestor of `Shape`. Once `shape.py` cannot tell what
/// `Base` is, it can be one, and `use.py` states no use of the method.
#[test]
fn an_ancestor_that_an_edit_makes_unknown_reaches_the_readers() {
    let tree = [
        (
            "base.py",
            "class Base:\n    def side(self):\n        return 1\n",
        ),
        (
            "other.py",
            "class Other:\n    def hide(self):\n        self.area = None\n",
        ),
        (
            "shape.py",
            "from base import Base\n\n\nclass Shape(Base):\n    def area(self):\n        \
             return 1\n",
        ),
        (
            "use.py",
            "from shape import Shape\n\n\ndef read():\n    return Shape().area()\n",
        ),
    ];
    let renamed = "class Moved:\n    def side(self):\n        return 1\n";
    assert_edits(&tree, &[("base.py", Some(renamed))], Some("use.py"));
    assert_edits(&tree, &[("base.py", None)], None);
}

#[test]
fn only_the_receiver_a_method_leaves_alone_states_its_class() {
    let writes = |body: &str| {
        let text = format!(
            "from other import make\n\n\nclass Shape:\n    def area(self):\n        \
             return make()\n\n{body}"
        );
        let text = &*text.leak();
        let tree = Tree::of(&[
            ("other.py", "def make():\n    return 1\n"),
            ("shape.py", text),
        ]);
        let view = tree.publish(1, None);
        let replay = view.static_resolution.replay.as_deref().expect("a record");
        replay.python_member_writes("shape.py").expect("its rows")
    };
    let instance = "    def hide(self):\n        self.area = None\n        self.area = 1\n";
    assert_eq!(writes(instance), (0, 1));
    for looked_up in [
        "    def hide(self):\n        self = make()\n        self.area = None\n",
        "    def hide(self):\n        del self\n        self.area = None\n",
        "    def hide(self, other):\n        other.area = None\n",
        "    def hide(self):\n        self.other.area = None\n",
        "    @staticmethod\n    def hide(self):\n        self.area = None\n",
        "    @classmethod\n    def hide(cls):\n        cls.area = None\n",
    ] {
        assert_eq!(writes(looked_up), (1, 0), "{looked_up}");
    }
}

#[test]
fn new_removed_and_moved_files_equal_a_cold_build() {
    let app = Some("app.py");
    assert_edits(TREE, &[("lib/tools.py", None)], app);
    assert_edits(TREE, &[("extra.py", Some(EXTRA_USER))], None);
    let moved = [
        ("lib/tools.py", None),
        ("lib/moved.py", Some(TOOLS)),
        ("lib/base.py", None),
        ("base.py", Some(BASE)),
    ];
    assert_edits(TREE, &moved, app);
}

#[test]
fn cycles_of_imports_bases_and_aliases_end_as_in_a_cold_build() {
    let imports = [
        (
            "one.py",
            Some("from two import x\n\n\ndef a():\n    return x()\n"),
        ),
        ("two.py", Some("from three import x\n")),
        ("three.py", Some("from two import x\n")),
    ];
    assert_edits(TREE, &imports, None);
    let bases = [
        (
            "lib/base.py",
            Some("from .shapes import Shape\n\n\nclass Base(Shape):\n    pass\n"),
        ),
        ("lib/shapes.py", Some(SHAPES)),
    ];
    assert_edits(TREE, &bases, Some("app.py"));
    let aliases = [
        ("one.py", Some("from two import Two\nOne = Two\n")),
        ("two.py", Some("from one import One\nTwo = One\n")),
    ];
    assert_edits(TREE, &aliases, None);
}

/// A manifest that appears moves the import root: `service/src/extra.py` is the module
/// `extra` with it, and `service.src.extra` without.
#[test]
fn an_import_root_that_appears_or_vanishes_reaches_the_importers() {
    let mut tree = TREE.to_vec();
    tree.push(("service/src/extra.py", EXTRA));
    tree.push(("user.py", EXTRA_USER));
    let project = "[project]\nname = 'service'\nversion = '1.0.0'\n";
    assert_edits(
        &tree,
        &[("service/pyproject.toml", Some(project))],
        Some("user.py"),
    );
}

/// The manifest roots its modules in `code/`. A `setup.py` or `setup.cfg` can say
/// otherwise, so while one exists every module of the project has another address.
#[test]
fn setup_files_and_a_package_directory_readdress_the_modules_of_a_project() {
    let observe = |path: &str| rift_protocol::read::ProjectPath(path.to_owned());
    let mut tree = Tree::of(&[
        ("pyproject.toml", SETUPTOOLS),
        ("code/extra.py", EXTRA),
        ("user.py", EXTRA_USER),
    ]);
    for (path, kind) in [
        ("", Some(ArchiveMemberKind::Directory)),
        ("code", Some(ArchiveMemberKind::Directory)),
        ("code/extra.py", Some(ArchiveMemberKind::File)),
        ("pyproject.toml", Some(ArchiveMemberKind::File)),
        ("setup.py", None),
        ("setup.cfg", None),
    ] {
        tree.paths.insert(observe(path), kind);
    }
    let first = tree.publish(1, None);
    let mut previous = tree.warm(2, &first, "no edit");
    let mut revision = 2;
    for path in ["setup.py", "setup.cfg"] {
        for kind in [Some(ArchiveMemberKind::File), None] {
            tree.paths.insert(observe(path), kind);
            revision += 1;
            previous = tree.warm(revision, &previous, path);
        }
    }
    for package_dir in ["package-dir = { '' = 'other' }", ""] {
        let manifest = SETUPTOOLS.replace("package-dir = { '' = 'code' }", package_dir);
        tree.edit(("pyproject.toml", Some(manifest.leak())));
        revision += 1;
        previous = tree.warm(revision, &previous, package_dir);
    }
    tree.edit(("pyproject.toml", Some(SETUPTOOLS)));
    let back = tree.warm(revision + 1, &previous, "the first manifest");
    assert_eq!(static_outputs(&first), static_outputs(&back));
}

#[test]
fn a_dependency_in_a_manifest_reaches_the_files_that_import_it() {
    let mut tree = TREE.to_vec();
    tree.push((
        "client.py",
        "import requests\n\n\ndef fetch():\n    return requests.get('x')\n",
    ));
    let without = "[project]\nname = 'tree'\nversion = '1.0.0'\ndependencies = []\n";
    tree.push(("pyproject.toml", without));
    let with = "[project]\nname = 'tree'\nversion = '1.0.0'\ndependencies = ['requests']\n";
    assert_edits(&tree, &[("pyproject.toml", Some(with))], None);

    let mut warm = Tree::of(&tree);
    let first = warm.publish(1, None);
    warm.edit(("pyproject.toml", Some(with)));
    let second = warm.warm(2, &first, "a new dependency");
    let (recomputed, reused, _) = counts(&second);
    assert!(recomputed >= 1, "`client.py` asked for the distribution");
    assert!(
        reused >= 1,
        "`alone.py` asks for none: {recomputed}, {reused}"
    );
}

/// A file asks which distributions a manifest names. The version of the project and the range
/// of a requirement answer no question of a file.
#[test]
fn a_version_edit_in_a_manifest_resolves_no_python_file_again() {
    let mut texts = TREE.to_vec();
    texts.push((
        "client.py",
        "import requests\n\n\ndef fetch():\n    return requests.get('x')\n",
    ));
    let files = texts.len();
    texts.push((
        "pyproject.toml",
        "[project]\nname = 'tree'\nversion = '1.0.0'\ndependencies = ['requests>=2']\n",
    ));
    let mut tree = Tree::of(&texts);
    let first = tree.publish(1, None);
    let edited = "[project]\nname = 'tree'\nversion = '2.0.0'\ndependencies = ['requests>=3']\n";
    tree.edit(("pyproject.toml", Some(edited)));
    let second = tree.warm(2, &first, "another version");
    let (recomputed, reused, _) = counts(&second);
    assert_eq!((recomputed, reused), (0, files));
    assert_eq!(static_outputs(&first), static_outputs(&second));
}

/// The shape of a web framework: one module of error classes with an outside base that
/// nearly every other file imports.
#[test]
fn an_edit_of_a_widely_imported_module_equals_a_cold_build() {
    const EXCEPTIONS: &str = "from starlette.exceptions import HTTPException as Outer\n\n\n\
                              class HTTPException(Outer):\n    def __init__(self, status):\n        \
                              self.status = status\n\n    def detail(self):\n        return 1\n\n\n\
                              class RequestError(HTTPException):\n    pass\n";
    const USER: &str = "from .exceptions import RequestError\n\n\ndef fail():\n    \
                        error = RequestError(1)\n    error.detail()\n    raise error\n";
    let mut tree = Tree::of(&[
        ("web/__init__.py", "from .exceptions import HTTPException\n"),
        ("web/exceptions.py", EXCEPTIONS),
        ("web/routing.py", USER),
        ("web/params.py", USER),
        ("web/security.py", USER),
        (
            "web/plain.py",
            "def inner():\n    return 1\n\n\ndef plain():\n    return inner()\n",
        ),
    ]);
    let first = tree.publish(1, None);
    let body = EXCEPTIONS.replace("return 1", "return 2 + 3");
    tree.edit(("web/exceptions.py", Some(body.leak())));
    let body = tree.warm(2, &first, "a body edit");
    let (_, reused, _) = counts(&body);
    assert!(reused >= 1, "`plain.py` reads none of it");
    let member = EXCEPTIONS.replace("def detail", "def text");
    tree.edit(("web/exceptions.py", Some(member.leak())));
    let member = tree.warm(3, &body, "a renamed member of the base");
    assert_ne!(
        used_by(&body, "web/routing.py"),
        used_by(&member, "web/routing.py")
    );
    let inner = EXCEPTIONS.replace("(Outer)", "");
    tree.edit(("web/exceptions.py", Some(inner.leak())));
    tree.warm(4, &member, "the outside base left");
}

/// What the files of the chain of edits can say. `None` stands for a missing file.
const VARIANTS: &[(&str, &[Option<&str>])] = &[
    (
        "app.py",
        &[
            Some(APP),
            Some("import lib\n\n\ndef run():\n    return lib.Shape().area()\n"),
            Some("from lib import *\n\n\ndef run():\n    return Shape()\n"),
        ],
    ),
    (
        "lib/__init__.py",
        &[
            Some("from .shapes import Shape\n"),
            Some("from .shapes import Alias as Shape\n"),
            Some("from .shapes import *\n__all__ = ['Shape']\n"),
            Some("from .tools import helper as Shape\n"),
            None,
        ],
    ),
    (
        "lib/base.py",
        &[
            Some(BASE),
            Some("class Base:\n    area = None\n"),
            Some("from .shapes import Shape\n\n\nclass Base(Shape):\n    pass\n"),
            Some("from outside import Root\n\n\nclass Base(Root):\n    pass\n"),
            None,
        ],
    ),
    (
        "lib/shapes.py",
        &[
            Some(SHAPES),
            Some("class Shape:\n    def area(self):\n        return 2\n\n\nAlias = Shape\n"),
            Some("from .base import Base\nShape = Base\nAlias = Shape\n"),
            Some("from .base import Base as Shape\n"),
        ],
    ),
    (
        "lib/tools.py",
        &[
            Some(TOOLS),
            Some("\n\ndef helper():\n    return 1\n"),
            Some("from .base import Base as helper\n"),
            None,
        ],
    ),
    (
        "lib/tools.pyi",
        &[
            None,
            Some("def helper() -> int: ...\n"),
            Some("def stubbed() -> int: ...\n"),
        ],
    ),
    (
        "lib/tools/__init__.py",
        &[None, Some("def helper():\n    return 3\n")],
    ),
    (
        "writer.py",
        &[
            None,
            Some("from lib.base import Base\n\nBase.area = None\n"),
            Some("import lib.tools\n\n\nlib.tools.helper = None\n"),
        ],
    ),
    (
        "service/src/lib/tools.py",
        &[None, Some("def helper():\n    return 4\n")],
    ),
    (
        "service/pyproject.toml",
        &[
            None,
            Some("[project]\nname = 'service'\nversion = '1.0.0'\n"),
            Some("[project]\nname = 'service'\nversion = '1.0.0'\ndependencies = ['outside']\n"),
        ],
    ),
    (
        "index.ts",
        &[Some("export const a = 1;\n"), Some("export const b = 2;\n")],
    ),
];

#[test]
fn a_chain_of_python_edits_equals_a_cold_build_at_every_step() {
    let mut tree = Tree::of(TREE);
    let mut previous = tree.publish(1, None);
    // A fixed sequence, so a failure names a step that can be run again.
    let mut state = 0x2545_f491_u32;
    let mut draw = |below: usize| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        usize::try_from(state).expect("a word") % below
    };
    for step in 0..120_u64 {
        let mut edits = Vec::new();
        for _ in 0..=draw(3) {
            let (path, variants) = VARIANTS[draw(VARIANTS.len())];
            let variant = draw(variants.len());
            tree.edit((path, variants[variant]));
            edits.push((path, variant));
        }
        previous = tree.warm(step + 2, &previous, &format!("step {step}: {edits:?}"));
    }
}

/// The tables of a publication that shares nothing with the one before it are not taken for
/// a list without changes: every Python file is resolved again.
#[test]
fn a_publication_without_earlier_python_tables_replays_no_python_file() {
    let tree = Tree::of(TREE);
    let mut first = tree.publish(1, None);
    let replay = first.static_resolution.replay.as_mut().expect("a record");
    Arc::get_mut(replay)
        .expect("an unshared record")
        .forget_python_tables();
    let warm = tree.warm(2, &first, "no tables");
    assert_eq!(counts(&warm).0, TREE.len());
}

#[test]
fn import_call_changes_wake_the_base_but_unrelated_edits_reuse_calls() {
    let mut tree = Tree::of(&[
        ("base.py", "class Base: pass\n"),
        ("child.py", "import base\nclass Child(base.Base): pass\n"),
        ("writer.py", "import base\ndef inject(): base.Base=None\n"),
        ("run.py", "from writer import inject\nsaved=inject\n"),
        ("other.py", TOOLS),
    ]);
    let first = tree.publish(1, None);
    tree.edit((
        "other.py",
        Some("def helper(): return 2\ndef other(): return helper()\n"),
    ));
    let next = tree.warm(2, &first, "unrelated edit");
    assert!(counts(&next).2 <= 4);
    tree.edit(("run.py", Some("from writer import inject\ninject()\n")));
    let active = tree.warm(3, &next, "invoke");
    assert_ne!(used_by(&active, "child.py"), used_by(&next, "child.py"));
    tree.edit(("run.py", Some("from writer import inject\nsaved=inject\n")));
    let restored = tree.warm(4, &active, "store");
    assert_eq!(used_by(&restored, "child.py"), used_by(&next, "child.py"));
}

#[test]
fn refused_lookup_of_a_python_base_is_retried_on_a_caller_edit() {
    let mut tree = Tree::of(TREE);
    let first = crate::ResolutionBudget::new(1, || false)
        .checked(|| tree.publish(1, None))
        .expect("publish without the inherited method");
    let uses_area = |view| {
        used_by(view, "app.py")
            .iter()
            .any(|target| target.contains("#Base/area"))
    };
    assert!(!uses_area(&first));
    tree.edit((
        "app.py",
        Some("from lib import Shape\n\ndef run():\n    shape = Shape()\n    return shape.area()\n"),
    ));
    let next = tree.warm(2, &first, "only the caller changed");
    assert!(uses_area(&next));
}

#[test]
fn a_repeated_python_table_shortage_retries_only_the_affected_files() {
    let exercise = |extra: usize| {
        let mut tree = Tree::of(&[
            ("base.py", "class Base:\n    pass\n"),
            (
                "shapes.py",
                "from base import Base\nclass Shape(Base): pass\n",
            ),
            ("edited.py", "import base\n"),
        ]);
        for i in 0..extra {
            tree.edit((format!("extra{i}.py").leak(), Some("import base\n")));
        }
        let small = crate::ResolutionBudget::new(1, || false);
        let first = small.enter(|| tree.publish(1, None));
        assert!(first.has_limited_lookups());
        tree.edit(("edited.py", Some("import base as origin\n")));
        let edited = small.enter(|| tree.warm(2, &first, "unrelated edit"));
        assert!(edited.has_limited_lookups());
        let again = tree.warm(3, &edited, "no edit, room for the base");
        assert!(!again.has_limited_lookups());
        assert!(
            used_by(&again, "shapes.py")
                .iter()
                .any(|target| target.contains("#Base"))
        );
        let (resolved, reused, _) = counts(&edited);
        assert_eq!(resolved + reused, extra + 3);
        (resolved, counts(&again).0)
    };
    let few = exercise(2);
    assert_eq!(few, exercise(48));
    assert_eq!(few, (2, 1), "only the edit and the refused file run again");
}
