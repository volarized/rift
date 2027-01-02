//! Edits outside function bodies: the files that asked the edited one for a name the edit
//! reaches are resolved again, and no others.

use super::*;

const BASES: &str = "class Leaf:\n    def leaf(self):\n        return 1\n\n\nclass Base:\n    \
                     def area(self):\n        return 1\n\n    def rest(self):\n        \
                     return self.area()\n";
const LATE: &str = "def run():\n    return 1\n\n\ndef helper():\n    return run()\n";
const OTHER: &str = "def late():\n    return 1\n\n\ndef again():\n    return late()\n";

/// The parts of `app/__init__.py`, in the order they are written. Without the class above it
/// a method belongs to a function or is an error, and that has to be followed as well.
const BLOCKS: &[&str] = &[
    "from .base import Base, Leaf\n",
    "import json\n",
    "from .late import *\n",
    "from .other import late\n",
    "LIMIT = 1\n",
    "ROWS = []\n",
    "__all__ = ['helper', 'Shape']\n",
    "\n\ndef helper():\n    return 1\n",
    "\n\ndef make() -> Leaf:\n    return Leaf()\n",
    "\n\ndef made():\n    leaf = Leaf()\n    return leaf\n",
    "\n\nclass Shape(Base):\n    size: int\n\n    def __init__(self, part: Leaf):\n        \
     self.part = part\n",
    "\n    def area(self):\n        return 1\n",
    "\n    @property\n    def whole(self) -> Leaf:\n        return self.part\n",
    "\n\nclass Shape:\n    def area(self):\n        return 2\n",
    "\n\n# A comment outside every body.\n",
    "\n\ndef fill():\n    ROWS.append(Leaf())\n",
    "\n\ndef hides(type, list, Leaf):\n    return type\n",
    "\n\ndef setup():\n    global helper\n    helper = make\n",
    "\n\nShape = wrap(Shape)\n",
    "\n\nLeaf = Base\n",
    "\n\ntry:\n    from .late import helper\nexcept ImportError:\n    helper = None\n",
    "\n\ndef kind() -> type[Leaf]:\n    return Leaf\n\n\ndef rows() -> list[Leaf]:\n    \
     return ROWS\n",
    "\n\nfrom dataclasses import dataclass\n\n\n@dataclass\nclass Row(Base):\n    size: int\n",
    "\n\ndel helper\n",
];

const AROUND: &[(&str, &str)] = &[
    ("app/base.py", BASES),
    ("app/late.py", LATE),
    ("app/other.py", OTHER),
    (
        "child.py",
        "from app import Row, Shape\n\n\nclass Child(Shape):\n    def run(self):\n        \
         return self.area()\n\n\nclass Wide(Row):\n    more: int\n\n\ndef fill():\n    \
         return Wide(size=1, more=2)\n",
    ),
    (
        "module.py",
        "import app\n\n\ndef run(one: app.Leaf):\n    app.helper()\n    one.leaf()\n    \
         app.LIMIT = 2\n    app.kind()().leaf()\n    for row in app.rows():\n        \
         row.leaf()\n    return app.Row(size=1)\n",
    ),
    (
        "star.py",
        "from app import *\n\n\ndef run():\n    helper()\n    return Shape(1).area()\n",
    ),
    (
        "use.py",
        "from app import Shape, helper, late, made, make\n\n\ndef run():\n    helper()\n    \
         late.run()\n    make().leaf()\n    made().leaf()\n    \
         shape = Shape(make())\n    shape.part.leaf()\n    \
         shape.whole.leaf()\n    return shape.area()\n",
    ),
];

/// `app/__init__.py` with the blocks that `held` names.
fn package(held: &[bool]) -> &'static str {
    let blocks = BLOCKS.iter().zip(held).filter(|(_, held)| **held);
    let text = blocks.map(|(block, _)| *block).collect::<String>();
    text.leak()
}

fn tree_of(package: &'static str) -> Tree {
    let mut tree = Tree::of(AROUND);
    tree.edit(("app/__init__.py", Some(package)));
    tree
}

/// A project that holds `tree`.
fn project_of(tree: &Tree) -> WorkspaceSemantics {
    let files = tree.files.values().collect::<Vec<_>>();
    project_with_metadata(&files, &[], 1, None)
}

/// Publishes one edit of a tree over `held`, a project that holds the tree before it.
fn assert_overlaid(
    held: &WorkspaceSemantics,
    tree: &Tree,
    (path, text): (&'static str, &str),
    step: &str,
) {
    let mut files = tree.files.values().collect::<Vec<_>>();
    let after = source_file(path, text);
    let changed = BTreeSet::from([after.path().clone()]);
    let edited = |file: &&IndexedFile| file.path() == after.path();
    let at = files.iter().position(edited).expect("the edited file");
    files[at] = &after;
    let warm = OverlaidProject::build(&files, &[], 2, (held, None), &changed);
    let cold = project_with_metadata(&files, &[], 2, None);
    assert_eq!(warm.uses(held), sorted_uses(cold.static_uses()), "{step}");
}

/// Every block changes sides in the package file and goes back, where all the others are
/// held or none is. The edits share the builds of the tree they start from and go back to.
fn assert_each_block(others: bool) {
    let before = package(&[others; BLOCKS.len()]);
    let unedited = tree_of(before);
    let project = project_of(&unedited);
    let first = unedited.publish(1, None);
    let last = unedited.publish(3, None);
    for at in 0..BLOCKS.len() {
        let mut held = [others; BLOCKS.len()];
        held[at] = !others;
        let after = package(&held);
        let step = format!("block {at} beside {others}");
        assert_overlaid(&project, &unedited, ("app/__init__.py", after), &step);
        let mut tree = Tree {
            files: unedited.files.clone(),
            ..Tree::default()
        };
        tree.edit(("app/__init__.py", Some(after)));
        let edited = tree.warm(2, &first, &step);
        tree.edit(("app/__init__.py", Some(before)));
        let back = tree.publish(3, Some(&edited));
        assert_equal(&back, &last, &step);
        assert_eq!(static_outputs(&first), static_outputs(&back), "{step}");
    }
}

#[test]
fn each_part_of_a_package_file_reaches_its_importers() {
    assert_each_block(true);
}

#[test]
fn each_part_alone_in_a_package_file_reaches_its_importers() {
    assert_each_block(false);
}

/// A file that kept its result is read again many edits later, and the edits meet in every
/// combination.
#[test]
fn a_chain_of_edits_outside_bodies_equals_a_cold_build_at_every_step() {
    // A fixed sequence, so a failure names a step that can be run again.
    let mut state = 0x9e37_79b9_u32;
    let mut draw = |below: usize| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        usize::try_from(state).expect("a word") % below
    };
    let mut held = vec![true; BLOCKS.len()];
    let mut tree = tree_of(package(&held));
    let mut previous = tree.publish(1, None);
    for step in 0..120_u64 {
        let mut toggled = Vec::new();
        for _ in 0..=draw(3) {
            let at = draw(BLOCKS.len());
            held[at] = !held[at];
            toggled.push(at);
        }
        tree.edit(("app/__init__.py", Some(package(&held))));
        previous = tree.warm(step + 2, &previous, &format!("step {step}: {toggled:?}"));
    }
}

/// Half of the files import from the package file and half from the module it re-exports.
#[test]
fn an_edit_outside_bodies_runs_the_importers_that_asked_for_its_names_only() {
    const IMPORTERS: usize = 40;
    const PACKAGE: &str = "from .shapes import Shape\n\n\ndef setup():\n    return 1\n\n\n\
                           def make():\n    return Shape()\n";
    const MODULE: &str = "def early():\n    return 1\n\n\ndef spare():\n    return early()\n\n\n\
                          class Shape:\n    def __init__(self, part):\n        \
                          self.part = part\n\n    def area(self):\n        return early()\n";
    let mut files = vec![("web/__init__.py", PACKAGE), ("web/shapes.py", MODULE)];
    for number in 0..IMPORTERS {
        let (from, name) = match number % 2 {
            0 => ("web", "make"),
            _ => ("web.shapes", "early"),
        };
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
    let half = 1 + IMPORTERS / 2;
    for (path, written, edited, resolved) in [
        (
            "web/__init__.py",
            "\n\n\ndef make",
            "\n\n\ndef fresh():\n    return 1\n\n\ndef make",
            1,
        ),
        (
            "web/__init__.py",
            "import Shape\n",
            "import Shape\nimport json\n",
            1,
        ),
        (
            "web/__init__.py",
            "def setup():",
            "def setup(count: int = 1) -> int:",
            1,
        ),
        (
            "web/__init__.py",
            "\n\n\ndef make",
            "\n\n\n# Makes one.\n\n\ndef make",
            1,
        ),
        ("web/__init__.py", "def setup():", "def renamed():", 1),
        ("web/__init__.py", "def make():", "def make(count=1):", half),
        ("web/shapes.py", "def early", "LIMIT = 1\n\n\ndef early", 1),
        ("web/shapes.py", "def spare():", "def spare(count):", 1),
        ("web/shapes.py", "def early():", "def early(count=1):", half),
    ] {
        let source = if path == "web/shapes.py" {
            MODULE
        } else {
            PACKAGE
        };
        assert_eq!(source.matches(written).count(), 1, "{written}");
        let after = &*source.replacen(written, edited, 1).leak();
        for text in [after, source] {
            tree.edit((path, Some(text)));
            revision += 1;
            previous = tree.warm(revision, &previous, edited);
            assert_eq!(counts(&previous).0, resolved, "{edited}");
        }
    }
    assert_eq!(static_outputs(&first), static_outputs(&previous));
}

/// What `use.py` finds in the package file, or beside it where that states nothing. Each
/// edit gives it other uses.
#[test]
fn a_name_that_comes_or_goes_reaches_the_files_that_asked_for_it() {
    const LATE_USER: &str = "from app import late\n\n\ndef run():\n    return late.run()\n";
    const FRESH_USER: &str = "from app import fresh\n\n\ndef run():\n    return fresh()\n";
    const STAR_USER: &str = "from app import *\n\n\ndef run():\n    return fresh()\n";
    const AREA_USER: &str = "from app import Shape\n\n\ndef run():\n    return Shape().area()\n";
    const LEAF_USER: &str = "from app import make\n\n\ndef run():\n    return make().leaf()\n";
    const FRESH: &str = "def one():\n    return 1\n\n\ndef fresh():\n    return one()\n";
    const LISTED: &str = "__all__ = ['one']\n\n\ndef one():\n    return 1\n\n\n\
                          def fresh():\n    return one()\n";
    const ONE: &str = "def one():\n    return 1\n";
    const OWN: &str = "from .base import Base\n\n\nclass Shape(Base):\n    size = 1\n";
    for (user, before, after) in [
        // A submodule gives way to a declaration of its name.
        (
            LATE_USER,
            ONE,
            "def one():\n    return 1\n\n\ndef late():\n    return one()\n",
        ),
        (FRESH_USER, ONE, FRESH),
        (FRESH_USER, FRESH, ""),
        (
            FRESH_USER,
            FRESH,
            "from .late import run as fresh\n\n\ndef one():\n    return 1\n",
        ),
        (STAR_USER, ONE, FRESH),
        (STAR_USER, FRESH, LISTED),
        // The member of the class stands before the one of its base.
        (
            AREA_USER,
            OWN,
            "from .base import Base\n\n\nclass Shape(Base):\n    size = 1\n\n    \
             def area(self):\n        return 2\n",
        ),
        (
            AREA_USER,
            OWN,
            "from .base import Base\n\n\nclass Shape:\n    size = 1\n",
        ),
        (
            LEAF_USER,
            "from .base import Base, Leaf\n\n\ndef make() -> Leaf:\n    return Leaf()\n",
            "from .base import Base, Leaf\n\n\ndef make() -> Base:\n    return Leaf()\n",
        ),
        // What a function without a return annotation returns.
        (
            LEAF_USER,
            "from .base import Base, Leaf\n\n\ndef make():\n    one = Leaf()\n    return one\n",
            "from .base import Base, Leaf\n\n\ndef make():\n    one = Base()\n    return one\n",
        ),
        (
            LEAF_USER,
            "from .base import Leaf\n\n\ndef make():\n    return Leaf()\n",
            "from .base import Leaf\n\n\ndef make():\n    yield 1\n    return Leaf()\n",
        ),
    ] {
        let tree = [
            ("app/__init__.py", before),
            ("app/base.py", BASES),
            ("app/late.py", LATE),
            ("use.py", user),
        ];
        assert_edits(&tree, &[("app/__init__.py", Some(after))], Some("use.py"));
        let tree = Tree::of(&tree);
        let edit = ("app/__init__.py", after);
        assert_overlaid(&project_of(&tree), &tree, edit, after);
    }
}

#[test]
fn a_changed_link_in_a_chain_of_reexports_reaches_its_end() {
    let tree = [
        ("app/__init__.py", "from .first import Leaf\n"),
        ("app/first.py", "from .second import Leaf\n"),
        ("app/second.py", "from .base import Leaf\n"),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Leaf\n\n\ndef run():\n    return Leaf().leaf()\n",
        ),
    ];
    for middle in [
        "from .base import Base as Leaf\n",
        "Leaf = None\n",
        "import json\n",
        // A circle of the two modules.
        "from . import Leaf\n",
    ] {
        assert_edits(&tree, &[("app/second.py", Some(middle))], Some("use.py"));
    }
    // The name leaves one file and appears in another at once.
    let moved = [
        ("app/first.py", Some("import json\n")),
        ("app/__init__.py", Some("from .second import Leaf\n")),
    ];
    assert_edits(&tree, &moved, None);
}

/// A stub answers for the names its module does not state.
#[test]
fn a_name_the_module_states_comes_before_its_stub() {
    let tree = [
        ("lib/__init__.py", "import json\n"),
        ("lib/tools.py", "def other():\n    return 1\n"),
        ("lib/tools.pyi", "def helper() -> int: ...\n"),
        (
            "use.py",
            "from lib.tools import helper\n\n\ndef run():\n    return helper()\n",
        ),
    ];
    let own = "def other():\n    return 1\n\n\ndef helper():\n    return other()\n";
    assert_edits(&tree, &[("lib/tools.py", Some(own))], Some("use.py"));
    let broken = "def other(:\n    return 1\n";
    assert_edits(&tree, &[("lib/tools.py", Some(broken))], None);
}

/// An importer that comes after an edit, and one that was kept over several.
#[test]
fn an_importer_follows_the_places_of_the_last_edit() {
    const USER: &str = "from app import helper\n\n\ndef run():\n    return helper()\n";
    const APP: &str = "def helper():\n    return 1\n\n\ndef other():\n    return helper()\n";
    let mut tree = Tree::of(&[("app/__init__.py", APP), ("use.py", USER)]);
    let mut previous = tree.publish(1, None);
    let mut text = APP.to_owned();
    for step in 0..4_u64 {
        text = format!("import json\n\n\ndef new{step}():\n    return 1\n\n\n{text}");
        tree.edit(("app/__init__.py", Some(text.clone().leak())));
        previous = tree.warm(step + 2, &previous, "a new name above");
        assert_eq!(counts(&previous).0, 1, "{step}");
    }
    tree.edit(("late.py", Some(USER)));
    previous = tree.warm(6, &previous, "a new importer");
    let renamed = text.replace("helper", "renamed");
    tree.edit(("app/__init__.py", Some(renamed.leak())));
    let renamed = tree.warm(7, &previous, "the name goes");
    for user in ["use.py", "late.py"] {
        assert_ne!(used_by(&previous, user), used_by(&renamed, user), "{user}");
    }
    tree.edit(("app/__init__.py", None));
    let gone = tree.warm(8, &renamed, "the file goes");
    tree.edit(("app/__init__.py", Some(APP)));
    tree.warm(9, &gone, "the file is back");
}

/// The importers of a package read a module it star imports by the names they ask for.
#[test]
fn a_name_a_package_star_imports_follows_the_module_that_declares_it() {
    const LISTED: &str = "__all__ = ['run', 'helper']\n\n\ndef run():\n    return 1\n\n\n\
                          def helper():\n    return run()\n";
    const UNLISTED: &str = "__all__ = ['run']\n\n\ndef run():\n    return 1\n\n\n\
                            def helper():\n    return run()\n";
    let tree = |module| {
        [
            ("app/__init__.py", "from .late import *\n"),
            ("app/late.py", module),
            (
                "use.py",
                "from app import helper\n\n\ndef use():\n    return helper()\n",
            ),
        ]
    };
    for (before, after) in [
        (LATE, "def run():\n    return 1\n"),
        (LATE, "from .other import *\n"),
        (LISTED, UNLISTED),
    ] {
        assert_edits(
            &tree(before),
            &[("app/late.py", Some(after))],
            Some("use.py"),
        );
    }
    // The list decides whether the star import replaces the name imported before it.
    let [_, late, user] = tree(LISTED);
    let replaced = [
        (
            "app/__init__.py",
            "from .old import helper\nfrom .late import *\n",
        ),
        ("app/old.py", LATE),
        late,
        user,
    ];
    let edit = ("app/late.py", Some(UNLISTED));
    assert_edits(&replaced, &[edit], Some("use.py"));
    let mut tree = Tree::of(&tree(LATE));
    let first = tree.publish(1, None);
    let more = "def run():\n    return 1\n\n\ndef helper():\n    return run()\n\n\n\
                def more():\n    return helper()\n";
    tree.edit(("app/late.py", Some(more)));
    let edited = tree.warm(2, &first, "a name nobody asked for");
    assert_eq!(counts(&edited).0, 1);
}

/// A changed result reaches the files that read it, and leaves those that only call.
#[test]
fn an_edit_of_a_returned_value_runs_the_readers_of_the_result_only() {
    const APP: &str = "from .base import Base, Leaf\n\n\ndef make():\n    return Leaf()\n";
    let mut tree = Tree::of(&[
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "calls.py",
            "from app import make\n\n\ndef run():\n    make()\n",
        ),
        (
            "reads.py",
            "from app import make\n\n\ndef run():\n    return make().leaf()\n",
        ),
    ]);
    let first = tree.publish(1, None);
    let leaf = used_by(&first, "reads.py");
    assert!(
        leaf.iter().any(|used| used.contains("#Leaf/leaf")),
        "{leaf:?}"
    );
    let other = APP.replacen("return Leaf()", "return Base()", 1);
    tree.edit(("app/__init__.py", Some(other.leak())));
    let edited = tree.warm(2, &first, "another class");
    assert_eq!(counts(&edited).0, 2);
    assert_ne!(used_by(&edited, "reads.py"), leaf);
}

/// The `yield` in a body tells whether a call of an `async` function can be iterated.
#[test]
fn an_edit_that_makes_a_coroutine_reaches_the_readers_of_the_result() {
    const APP: &str = "from typing import Iterator\nfrom .base import Leaf\n\n\n\
                       async def make() -> Iterator[Leaf]:\n    yield Leaf()\n";
    let tree = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import make\n\n\nasync def run():\n    async for one in make():\n        \
             one.leaf()\n",
        ),
    ];
    let other = APP.replacen("yield Leaf()", "return Leaf()", 1);
    assert_edits(
        &tree,
        &[("app/__init__.py", Some(other.leak()))],
        Some("use.py"),
    );
}

/// `with` and `async with` enter a context by other methods, though the item is the same.
#[test]
fn an_edit_that_makes_a_with_async_reaches_the_files_that_read_its_name() {
    const APP: &str = "from .base import Base, Leaf\n\n\nclass Opens:\n    \
                       def __enter__(self) -> Leaf: ...\n    \
                       async def __aenter__(self) -> Base: ...\n\n\nclass Shape:\n    \
                       async def open(self):\n        with Opens() as part:\n            \
                       self.part = part\n";
    let tree = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Shape\n\n\ndef run(shape: Shape):\n    shape.part.leaf()\n",
        ),
    ];
    let other = APP.replacen("with Opens", "async with Opens", 1);
    assert_edits(
        &tree,
        &[("app/__init__.py", Some(other.leak()))],
        Some("use.py"),
    );
}

/// What `with` gives follows the method that enters the context, also when it states no type.
#[test]
fn an_edit_of_what_a_context_gives_reaches_the_files_that_enter_it() {
    const APP: &str = "from .base import Base, Leaf\n\n\nclass Opens:\n    \
                       def __enter__(self):\n        return Leaf()\n";
    let tree = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Opens\n\n\ndef run():\n    with Opens() as made:\n        \
             made.leaf()\n",
        ),
    ];
    for (old, new) in [("return Leaf()", "return Base()"), ("__enter__", "enter")] {
        let other = APP.replacen(old, new, 1);
        assert_edits(
            &tree,
            &[("app/__init__.py", Some(other.leak()))],
            Some("use.py"),
        );
    }
}

/// What a method of a generic class gives follows the type parameters the class states.
#[test]
fn an_edit_of_the_type_parameters_reaches_the_files_that_give_arguments() {
    const APP: &str = "from .base import Base, Leaf\n\n\nclass Pair[T, U]:\n    \
                       def get(self) -> T:\n        return self.one\n";
    let tree = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Base, Leaf, Pair\n\n\ndef run(pair: Pair[Leaf, Base]):\n    \
             pair.get().leaf()\n",
        ),
    ];
    for (old, new) in [("[T, U]", "[U, T]"), ("-> T", "-> U")] {
        let other = APP.replacen(old, new, 1);
        assert_edits(
            &tree,
            &[("app/__init__.py", Some(other.leak()))],
            Some("use.py"),
        );
    }
}

/// The class of an element follows the annotation of its container in another file.
#[test]
fn an_edit_of_a_container_type_reaches_the_files_that_index_it() {
    const APP: &str = "from .base import Base, Leaf\n\n\nclass Holder:\n    \
                       rows: list[Base]\n    named: dict[str, Leaf]\n";
    let tree = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Holder\n\n\ndef run(holder: Holder):\n    \
             holder.rows[0].area()\n    holder.named.get(\"a\").leaf()\n",
        ),
    ];
    for (old, new) in [("list[Base]", "set[Base]"), ("str, Leaf", "str, Base")] {
        let other = APP.replacen(old, new, 1);
        assert_edits(
            &tree,
            &[("app/__init__.py", Some(other.leak()))],
            Some("use.py"),
        );
    }
}

/// Only the call of an `async` function can be awaited.
#[test]
fn an_edit_that_makes_a_coroutine_reaches_the_files_that_await_it() {
    const APP: &str = "from .base import Base, Leaf\n\n\nasync def make() -> Leaf:\n    \
                       return Leaf()\n";
    let tree = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import make\n\n\nasync def run():\n    made = await make()\n    \
             made.leaf()\n    return (await make()).leaf()\n",
        ),
    ];
    for (old, new) in [("async def", "def"), ("-> Leaf", "-> Base")] {
        let other = APP.replacen(old, new, 1);
        assert_edits(
            &tree,
            &[("app/__init__.py", Some(other.leak()))],
            Some("use.py"),
        );
    }
}

/// A result follows the last function of a chain through several files, and the class a
/// method is called on.
#[test]
fn a_returned_value_at_the_end_of_a_chain_reaches_the_reader() {
    const PARENT: &str = "from .base import Base, Leaf\n\n\nclass Parent:\n    \
                          def fresh(self):\n        return self.new()\n\n    \
                          def new(self):\n        return Leaf()\n";
    const CHILD: &str = "from .late import Parent\n\n\nclass Child(Parent):\n    size = 1\n";
    const FORWARD: &str = "from .late import made\n\n\ndef make():\n    return made()\n";
    const MADE: &str = "from .base import Base, Leaf\n\n\ndef made():\n    return Leaf()\n";
    const USER: &str = "from app import make\n\n\ndef run():\n    return make().leaf()\n";
    let tree = [
        ("app/__init__.py", FORWARD),
        ("app/base.py", BASES),
        ("app/late.py", MADE),
        ("use.py", USER),
    ];
    for made in [
        "from .base import Base, Leaf\n\n\ndef made():\n    return Base()\n",
        "from .base import Leaf\n\n\ndef made():\n    Leaf()\n",
        "from .base import Leaf\n\n\nasync def made():\n    return Leaf()\n",
        "from .base import Leaf\n\n\n@print\ndef made():\n    return Leaf()\n",
        "from .base import Leaf\n\n\ndef made():\n    def inner(value=(yield 1)):\n        \
         return value\n\n    return Leaf()\n",
        "from .base import Leaf\n\n\ndef made():\n    try:\n        return Leaf()\n    \
         finally:\n        return\n",
    ] {
        assert_edits(&tree, &[("app/late.py", Some(made))], Some("use.py"));
    }

    let tree = [
        ("app/__init__.py", CHILD),
        ("app/base.py", BASES),
        ("app/late.py", PARENT),
        (
            "use.py",
            "from app import Child\n\n\ndef run():\n    return Child().fresh().leaf()\n",
        ),
    ];
    let other = "from .base import Base\nfrom .late import Parent\n\n\n\
                 class Child(Parent):\n    size = 1\n\n    \
                 def new(self):\n        return Base()\n";
    assert_edits(&tree, &[("app/__init__.py", Some(other))], Some("use.py"));
    let other = PARENT.replacen("return Leaf()", "return Base()", 1);
    assert_edits(
        &tree,
        &[("app/late.py", Some(other.leak()))],
        Some("use.py"),
    );
}

/// Changing an override's return annotation changes an inherited attribute (#2075).
#[test]
fn an_edit_of_an_override_reaches_the_readers_of_inherited_attributes() {
    const APP: &str = "from .base import Base, Leaf\n\nclass Maker:\n    \
                       def __init__(self): self.part = self.make()\n    \
                       def make(self) -> Base: return Base()\n\n\
                       class Child(Maker):\n    def make(self) -> Leaf: return Leaf()\n";
    let files = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Child\n\ndef run():\n    Child().part.leaf()\n",
        ),
    ];
    let first = Tree::of(&files).publish(1, None);
    assert!(
        used_by(&first, "use.py")
            .iter()
            .any(|used| used.contains("#Leaf/leaf"))
    );
    let other = APP.replacen("make(self) -> Leaf", "make(self) -> Base", 1);
    assert_edits(
        &files,
        &[("app/__init__.py", Some(other.leak()))],
        Some("use.py"),
    );
}

/// Another value without a class in the body of an override leaves its readers as they are.
#[test]
fn an_edit_of_a_number_in_an_override_equals_a_cold_build() {
    const APP: &str = "from .base import Base\n\nclass Maker:\n    \
                       def __init__(self): self.part = self.make()\n    \
                       def make(self) -> Base: return Base()\n\n\
                       class Child(Maker):\n    def make(self):\n        done = 1\n        \
                       return done\n";
    let files = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Child\n\ndef run():\n    Child().part.area()\n",
        ),
    ];
    for value in ["'a'", "1 + 2", "Base()"] {
        let other = APP.replace("done = 1", &format!("done = {value}"));
        assert_edits(&files, &[("app/__init__.py", Some(other.leak()))], None);
    }
}

/// Changing or removing a class updates stored super results in readers.
#[test]
fn edits_of_super_bases_names_and_files_reach_readers() {
    const APP: &str = "from .base import Base, Leaf\n\nclass Root:\n    \
        def new(self): return Base()\nclass Left(Root):\n    \
        def __init__(self): self.part = super().new()\nclass Right(Root):\n    \
        def new(self): return Leaf()\nclass Child(Left, Right): pass\n";
    let files = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        (
            "use.py",
            "from app import Child\n\ndef run(): Child().part.leaf()\n",
        ),
    ];
    let first = Tree::of(&files).publish(1, None);
    assert!(
        used_by(&first, "use.py")
            .iter()
            .any(|used| used.contains("#Leaf/leaf"))
    );
    for other in [
        Some(APP.replace("Left, Right", "Left")),
        Some(APP.replace("class Child", "class Renamed")),
        None,
    ] {
        let edited = other.map(|source| &*source.leak());
        assert_edits(&files, &[("app/__init__.py", edited)], Some("use.py"));
    }
}

/// Changing an integer to a slice, and shifting its row, changes only the proper readers.
#[test]
fn an_edit_of_a_number_index_equals_a_cold_build() {
    const APP: &str = "from .base import Leaf\n\ndef use(values: list[Leaf]):\n    \
        index = 0\n    values[index].leaf()\n";
    let files = [("app/__init__.py", APP), ("app/base.py", BASES)];
    let first = Tree::of(&files).publish(1, None);
    assert!(
        used_by(&first, "app/__init__.py")
            .iter()
            .any(|used| used.contains("#Leaf/leaf"))
    );
    for other in [
        APP.replace("index = 0", "index = slice(1)"),
        APP.replace("index = 0", "pass\n    index = 1"),
    ] {
        assert_edits(&files, &[("app/__init__.py", Some(other.leak()))], None);
    }
}

/// A module that reads a number of another one follows an edit of that number.
#[test]
fn an_edit_of_an_imported_number_reaches_the_index_that_reads_it() {
    const APP: &str = "from .base import Leaf\nfrom .number import INDEX\n\n\
                       def use(values: list[Leaf]):\n    values[INDEX].leaf()\n";
    let files = [
        ("app/__init__.py", APP),
        ("app/base.py", BASES),
        ("app/number.py", "INDEX = 0\n"),
        ("app/other.py", "INDEX = slice(1)\n"),
    ];
    for other in [
        "INDEX = slice(1)\n",
        "INDEX = 0\nINDEX = slice(1)\n",
        "INDEX = 0\nfrom .other import *\n",
    ] {
        assert_edits(
            &files,
            &[("app/number.py", Some(other))],
            Some("app/__init__.py"),
        );
    }
}
