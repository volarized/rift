//! Every read of a linked worktree over its main checkout's index, and of the main checkout
//! over its own last whole index, beside the same read of a whole build of the tree.
//!
//! One small tree per language and a fixed list of edits to it. A test names every edit and
//! read that differ, not the first alone.

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_index::ProviderClaims;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::mcp_edges::EdgesInclude;
use rift_protocol::mcp_flows::FlowsToolParams;
use rift_protocol::read::TraversalDirection;
use rift_protocol::symbol_read::SymbolCandidatesParams;
use serde_json::{Value, json};

use crate::change::local_change;
use crate::overlay_fixture::{Edit, LinkedWorktree};
use crate::read::{ReadService, wire_symbol};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One tree of a language, and the edits a worktree makes to it.
struct Language {
    files: &'static [(&'static str, &'static str)],
    /// The names of two functions a flow is walked between.
    flow: (&'static str, &'static str),
    edits: &'static [(&'static str, &'static [Edit])],
}

/// The crate root of the Rust tree: `$line`s, then the modules no edit touches.
macro_rules! rust_root {
    ($($line:literal),*) => {
        concat!(
            $($line, "\n",)*
            "pub mod fill_a;\npub mod fill_b;\npub mod fill_c;\npub mod fill_d;\npub mod fill_e;\n",
            "pub mod fill_f;\npub mod fill_g;\npub mod fill_h;\npub mod fill_i;\npub mod fill_j;\n",
        )
    };
}

const SHAPE: &str = "/// A shape.\npub struct Shape {\n    pub side: u32,\n}\npub trait Named {\n    fn name(&self) -> u32;\n}\n";
const AREA: &str = "use crate::shape::{Named, Shape};\n/// Measures.\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        self.side * scale()\n    }\n}\nimpl Named for Shape {\n    fn name(&self) -> u32 {\n        self.area()\n    }\n}\npub fn scale() -> u32 {\n    2\n}\n";
const PLAIN: &str = "pub fn plain() -> u32 {\n    crate::area::scale()\n}\n";
const USER: &str = "use crate::shape::Shape;\npub fn user(shape: &Shape) -> u32 {\n    shape.area() + crate::placed::placed()\n}\n";

const RUST: Language = Language {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            rust_root!(
                "pub mod area;",
                "pub mod outer;",
                "#[path = \"odd/place.rs\"]",
                "pub mod placed;",
                "pub mod plain;",
                "pub mod shape;",
                "pub mod user;"
            ),
        ),
        ("src/shape.rs", SHAPE),
        ("src/area.rs", AREA),
        ("src/plain.rs", PLAIN),
        (
            "src/odd/place.rs",
            "pub fn placed() -> u32 {\n    crate::plain::plain()\n}\n",
        ),
        ("src/user.rs", USER),
        ("src/outer.rs", "pub mod inner;\n"),
        (
            "src/outer/inner.rs",
            "pub fn inner() -> u32 {\n    crate::area::scale()\n}\n",
        ),
        ("src/fill_a.rs", "pub fn fill_a() {}\n"),
        ("src/fill_b.rs", "pub fn fill_b() {}\n"),
        ("src/fill_c.rs", "pub fn fill_c() {}\n"),
        ("src/fill_d.rs", "pub fn fill_d() {}\n"),
        ("src/fill_e.rs", "pub fn fill_e() {}\n"),
        ("src/fill_f.rs", "pub fn fill_f() {}\n"),
        ("src/fill_g.rs", "pub fn fill_g() {}\n"),
        ("src/fill_h.rs", "pub fn fill_h() {}\n"),
        ("src/fill_i.rs", "pub fn fill_i() {}\n"),
        ("src/fill_j.rs", "pub fn fill_j() {}\n"),
    ],
    flow: ("user", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "a changed body",
            &[(
                "src/plain.rs",
                Some("pub fn plain() -> u32 {\n    crate::area::scale() + 1\n}\n"),
            )],
        ),
        (
            "an added file",
            &[
                (
                    "src/lib.rs",
                    Some(rust_root!(
                        "pub mod added;",
                        "pub mod area;",
                        "pub mod outer;",
                        "#[path = \"odd/place.rs\"]",
                        "pub mod placed;",
                        "pub mod plain;",
                        "pub mod shape;",
                        "pub mod user;"
                    )),
                ),
                (
                    "src/added.rs",
                    Some("pub fn added() -> u32 {\n    crate::plain::plain()\n}\n"),
                ),
            ],
        ),
        ("a deleted file", &[("src/plain.rs", None)]),
        (
            "a renamed file",
            &[
                (
                    "src/lib.rs",
                    Some(rust_root!(
                        "pub mod area;",
                        "pub mod flat;",
                        "pub mod outer;",
                        "#[path = \"odd/place.rs\"]",
                        "pub mod placed;",
                        "pub mod shape;",
                        "pub mod user;"
                    )),
                ),
                ("src/plain.rs", None),
                ("src/flat.rs", Some(PLAIN)),
            ],
        ),
        (
            "a renamed module over a #[path]",
            &[(
                "src/lib.rs",
                Some(rust_root!(
                    "pub mod area;",
                    "pub mod outer;",
                    "#[path = \"odd/place.rs\"]",
                    "pub mod other;",
                    "pub mod plain;",
                    "pub mod shape;",
                    "pub mod user;"
                )),
            )],
        ),
        (
            "a module line moved to another file",
            &[
                (
                    "src/lib.rs",
                    Some(rust_root!(
                        "pub mod area;",
                        "#[path = \"odd/place.rs\"]",
                        "pub mod placed;",
                        "pub mod plain;",
                        "pub mod shape;",
                        "pub mod user;"
                    )),
                ),
                (
                    "src/fill_a.rs",
                    Some("pub fn fill_a() {}\n#[path = \"outer.rs\"]\npub mod outer;\n"),
                ),
            ],
        ),
        (
            "an implementation of a type of main",
            &[(
                "src/fill_a.rs",
                Some(
                    "/// Doubles.\nimpl crate::shape::Shape {\n    pub fn double(&self) -> u32 {\n        self.area() * 2\n    }\n}\n",
                ),
            )],
        ),
        (
            "a member added to a type and to an implementation of it",
            &[
                (
                    "src/shape.rs",
                    Some(
                        "/// A shape.\npub struct Shape {\n    pub side: u32,\n    pub depth: u32,\n}\npub trait Named {\n    fn name(&self) -> u32;\n}\n",
                    ),
                ),
                (
                    "src/fill_a.rs",
                    Some(
                        "impl crate::shape::Shape {\n    pub fn volume(&self) -> u32 {\n        self.area() * self.depth\n    }\n}\n",
                    ),
                ),
            ],
        ),
        (
            "a type of main that loses its implementations",
            &[("src/area.rs", Some("pub fn scale() -> u32 {\n    2\n}\n"))],
        ),
    ],
};

const TYPESCRIPT: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\"}\n",
        ),
        (
            "src/shape.ts",
            "/** A shape. */\nexport interface Shape {\n  side: number;\n}\nexport interface Shape {\n  name: string;\n}\nexport function area(shape: Shape): number {\n  return shape.side * scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
        ),
        (
            "src/index.ts",
            "export * from './shape';\nexport { plain as simple } from './plain';\n",
        ),
        (
            "src/plain.ts",
            "export function plain(): number {\n  return 1;\n}\n",
        ),
        (
            "src/user.ts",
            "import { area, simple } from './index';\nexport function user(): number {\n  return area({ side: 1, name: 'a' }) + simple();\n}\n",
        ),
        (
            "src/fill_a.ts",
            "export function fillA(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_b.ts",
            "export function fillB(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_c.ts",
            "export function fillC(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_d.ts",
            "export function fillD(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_e.ts",
            "export function fillE(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_f.ts",
            "export function fillF(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_g.ts",
            "export function fillG(): number {\n  return 1;\n}\n",
        ),
    ],
    flow: ("user", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "a changed body",
            &[(
                "src/plain.ts",
                Some("export function plain(): number {\n  return 3;\n}\n"),
            )],
        ),
        (
            "an added file",
            &[(
                "src/added.ts",
                Some(
                    "import { scale } from './index';\nexport function added(): number {\n  return scale();\n}\n",
                ),
            )],
        ),
        ("a deleted file", &[("src/plain.ts", None)]),
        (
            "a renamed file",
            &[
                ("src/plain.ts", None),
                (
                    "src/flat.ts",
                    Some("export function plain(): number {\n  return 1;\n}\n"),
                ),
                (
                    "src/index.ts",
                    Some("export * from './shape';\nexport { plain as simple } from './flat';\n"),
                ),
            ],
        ),
        (
            "a re-export of another function under the same name",
            &[(
                "src/index.ts",
                Some("export * from './shape';\nexport { fillA as simple } from './fill_a';\n"),
            )],
        ),
        (
            "a declaration merged into an interface of main",
            &[(
                "src/merged.ts",
                Some(
                    "import './shape';\ndeclare module './shape' {\n  interface Shape {\n    depth: number;\n  }\n}\nexport const merged = 1;\n",
                ),
            )],
        ),
        (
            "one of two merged declarations removed",
            &[(
                "src/shape.ts",
                Some(
                    "export interface Shape {\n  name: string;\n}\nexport function area(shape: Shape): number {\n  return scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
                ),
            )],
        ),
    ],
};

/// Components that own a template file, that hold one inline and that none owns: an edit of
/// a component changes how a template it did not touch is read.
const ANGULAR: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\"}\n",
        ),
        (
            "src/page.ts",
            "import { Component } from '@angular/core';\nimport { scale } from './scale';\n@Component({ selector: 'app-page', templateUrl: './page.html' })\nexport class Page {\n  title = 'page';\n  size(): number {\n    return scale();\n  }\n}\n",
        ),
        ("src/page.html", "<h1 (click)=\"size()\">{{ title }}</h1>\n"),
        (
            "src/card.ts",
            "import { Component } from '@angular/core';\n@Component({ selector: 'app-card', template: '<b>{{ label }}</b>' })\nexport class Card {\n  label = 'card';\n}\n",
        ),
        ("src/loose.html", "<p>{{ note }}</p>\n"),
        (
            "src/scale.ts",
            "export function scale(): number {\n  return 2;\n}\n",
        ),
        (
            "src/user.ts",
            "import { scale } from './scale';\nexport function user(): number {\n  return scale();\n}\n",
        ),
        (
            "other/fill_a.ts",
            "export function fillA(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_b.ts",
            "export function fillB(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_c.ts",
            "export function fillC(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_d.ts",
            "export function fillD(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_e.ts",
            "export function fillE(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_f.ts",
            "export function fillF(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_g.ts",
            "export function fillG(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_h.ts",
            "export function fillH(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_i.ts",
            "export function fillI(): number {\n  return 1;\n}\n",
        ),
        (
            "other/fill_j.ts",
            "export function fillJ(): number {\n  return 1;\n}\n",
        ),
    ],
    flow: ("user", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "a changed body in another file",
            &[(
                "src/scale.ts",
                Some("export function scale(): number {\n  return 3;\n}\n"),
            )],
        ),
        (
            "a component that stops owning an unchanged template",
            &[(
                "src/page.ts",
                Some(
                    "import { Component } from '@angular/core';\n@Component({ selector: 'app-page', template: '<i>{{ title }}</i>' })\nexport class Page {\n  title = 'page';\n}\n",
                ),
            )],
        ),
        (
            "a component that starts owning an unchanged template",
            &[(
                "src/loose.ts",
                Some(
                    "import { Component } from '@angular/core';\n@Component({ selector: 'app-loose', templateUrl: './loose.html' })\nexport class Loose {\n  note = 'loose';\n}\n",
                ),
            )],
        ),
        (
            "a changed template",
            &[("src/page.html", Some("<h2>{{ title }}</h2>\n"))],
        ),
        ("a removed template", &[("src/page.html", None)]),
        (
            "a package manifest between a component and the root",
            &[(
                "src/package.json",
                Some("{\"name\": \"inner\", \"version\": \"1.0.0\"}\n"),
            )],
        ),
    ],
};

const PYTHON: Language = Language {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        ("beacon/__init__.py", "from .shape import Shape, area\n"),
        (
            "beacon/shape.py",
            "class Shape:\n    \"\"\"A shape.\"\"\"\n\n    def side(self):\n        return scale()\n\n\ndef area():\n    return scale()\n\n\ndef scale():\n    return 2\n",
        ),
        ("beacon/plain.py", "def plain():\n    return 1\n"),
        ("beacon/extra/more.py", "def more():\n    return 1\n"),
        ("beacon/tools/__init__.py", ""),
        (
            "beacon/tools/ready.py",
            "from beacon.extra import ready\n\n\ndef use_ready():\n    return ready()\n",
        ),
        (
            "beacon/tools/run.py",
            "from beacon import area\nfrom beacon.plain import plain\n\n\ndef run():\n    return area() + plain()\n",
        ),
        ("other/__init__.py", ""),
        ("other/fill_a.py", "def fill_a():\n    return 1\n"),
        ("other/fill_b.py", "def fill_b():\n    return 1\n"),
        ("other/fill_c.py", "def fill_c():\n    return 1\n"),
        ("other/fill_d.py", "def fill_d():\n    return 1\n"),
        ("other/fill_e.py", "def fill_e():\n    return 1\n"),
        ("other/fill_f.py", "def fill_f():\n    return 1\n"),
    ],
    flow: ("run", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "a changed body",
            &[("beacon/plain.py", Some("def plain():\n    return 3\n"))],
        ),
        (
            "an added file",
            &[(
                "beacon/added.py",
                Some(
                    "from beacon.shape import Shape\n\n\nclass Square(Shape):\n    def side(self):\n        return 1\n",
                ),
            )],
        ),
        ("a deleted file", &[("beacon/plain.py", None)]),
        (
            "a renamed file",
            &[
                ("beacon/plain.py", None),
                ("beacon/flat.py", Some("def plain():\n    return 1\n")),
            ],
        ),
        (
            "a package that imports another name",
            &[(
                "beacon/__init__.py",
                Some("from .shape import Shape\nfrom .plain import plain as area\n"),
            )],
        ),
        (
            "a project file added below the root",
            &[(
                "beacon/tools/pyproject.toml",
                Some("[project]\nname = \"tools\"\nversion = \"1.0.0\"\n"),
            )],
        ),
        (
            "a class removed that an unchanged package imports",
            &[(
                "beacon/shape.py",
                Some("def area():\n    return scale()\n\n\ndef scale():\n    return 2\n"),
            )],
        ),
        (
            "a folder that stops being a package",
            &[("beacon/tools/__init__.py", None)],
        ),
        (
            "a folder that becomes a package and declares a name imported before",
            &[(
                "beacon/extra/__init__.py",
                Some("def ready():\n    return 1\n"),
            )],
        ),
        (
            "a member added to a class",
            &[(
                "beacon/shape.py",
                Some(
                    "class Shape:\n    \"\"\"A shape.\"\"\"\n\n    def side(self):\n        return scale()\n\n    def depth(self):\n        return area()\n\n\ndef area():\n    return scale()\n\n\ndef scale():\n    return 2\n",
                ),
            )],
        ),
    ],
};

/// A project whose manifest names the folder its packages are imported from, for as long as
/// no setup script or other setting can say otherwise. Such a setting moves every Python file,
/// so most files are of another language and a worktree of the tree stays an overlay.
const PYTHON_ROOT: Language = Language {
    files: &[
        (
            "pyproject.toml",
            "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"beacon\"]\npy-modules = []\npackage-dir = { \"\" = \"lib\" }\n",
        ),
        ("lib/beacon/__init__.py", ""),
        ("lib/beacon/shape.py", "def scale():\n    return 2\n"),
        (
            "lib/beacon/run.py",
            "from beacon.shape import scale\n\n\ndef run():\n    return scale()\n",
        ),
        ("lib/beacon/fill_a.py", "def fill_a():\n    return 1\n"),
        ("lib/beacon/fill_b.py", "def fill_b():\n    return 1\n"),
        ("lib/beacon/fill_c.py", "def fill_c():\n    return 1\n"),
        ("lib/beacon/fill_d.py", "def fill_d():\n    return 1\n"),
        ("data/fill_a.json", "{\"fill\": 1}\n"),
        ("data/fill_b.json", "{\"fill\": 1}\n"),
        ("data/fill_c.json", "{\"fill\": 1}\n"),
        ("data/fill_d.json", "{\"fill\": 1}\n"),
        ("data/fill_e.json", "{\"fill\": 1}\n"),
        ("data/fill_f.json", "{\"fill\": 1}\n"),
        ("data/fill_g.json", "{\"fill\": 1}\n"),
        ("data/fill_h.json", "{\"fill\": 1}\n"),
        ("data/fill_i.json", "{\"fill\": 1}\n"),
        ("data/fill_j.json", "{\"fill\": 1}\n"),
        ("data/fill_k.json", "{\"fill\": 1}\n"),
        ("data/fill_l.json", "{\"fill\": 1}\n"),
    ],
    flow: ("run", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "a changed body",
            &[("lib/beacon/shape.py", Some("def scale():\n    return 3\n"))],
        ),
        (
            "a setup script added",
            &[(
                "setup.py",
                Some("from setuptools import setup\n\nsetup()\n"),
            )],
        ),
        (
            "a setup configuration added",
            &[("setup.cfg", Some("[metadata]\nname = beacon\n"))],
        ),
    ],
};

/// Files whose own rows follow a file they only name: a crate root and a module that publish
/// a module's names in a chain, two that publish each other's, an implementation of another
/// module's type, and the use of another module's macro.
const RUST_FOLLOWERS: Language = Language {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            rust_root!(
                "#[macro_use]",
                "mod tools;",
                "pub mod expand;",
                "pub mod kept;",
                "pub mod outer;",
                "pub mod ring_a;",
                "pub mod ring_b;",
                "pub mod shape;",
                "pub mod twin;",
                "pub mod user;",
                "pub use outer::*;",
                "pub use ring_a::*;",
                "pub use twin::*;"
            ),
        ),
        ("src/outer.rs", "pub use crate::shape::*;\n"),
        ("src/shape.rs", FOLLOWED),
        (
            "src/kept.rs",
            "use crate::shape::Thing;\nimpl Thing {\n    pub fn go(&self) -> u32 {\n        crate::scale()\n    }\n}\n",
        ),
        (
            "src/tools.rs",
            "macro_rules! items {\n    () => {\n        pub fn made() -> u32 {\n            1\n        }\n    };\n}\n",
        ),
        ("src/expand.rs", "items!();\n"),
        ("src/twin.rs", "pub fn twin() -> u32 {\n    3\n}\n"),
        (
            "src/ring_a.rs",
            "pub use crate::ring_b::*;\npub fn first() -> u32 {\n    1\n}\n",
        ),
        (
            "src/ring_b.rs",
            "pub use crate::ring_a::*;\npub fn second() -> u32 {\n    2\n}\n",
        ),
        (
            "src/user.rs",
            "pub fn user(thing: &crate::Thing) -> u32 {\n    crate::scale() + crate::added() + crate::third() + thing.go()\n}\n",
        ),
        ("src/fill_a.rs", "pub fn fill_a() {}\n"),
        ("src/fill_b.rs", "pub fn fill_b() {}\n"),
        ("src/fill_c.rs", "pub fn fill_c() {}\n"),
        ("src/fill_d.rs", "pub fn fill_d() {}\n"),
        ("src/fill_e.rs", "pub fn fill_e() {}\n"),
        ("src/fill_f.rs", "pub fn fill_f() {}\n"),
        ("src/fill_g.rs", "pub fn fill_g() {}\n"),
        ("src/fill_h.rs", "pub fn fill_h() {}\n"),
        ("src/fill_i.rs", "pub fn fill_i() {}\n"),
        ("src/fill_j.rs", "pub fn fill_j() {}\n"),
    ],
    flow: ("user", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "a published name added above the others",
            &[(
                "src/shape.rs",
                Some(
                    "pub fn added() -> u32 {\n    scale()\n}\npub struct Thing {\n    pub side: u32,\n}\npub fn area() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    2\n}\n",
                ),
            )],
        ),
        (
            "a published name removed",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Thing {\n    pub side: u32,\n}\npub fn area() -> u32 {\n    1\n}\n",
                ),
            )],
        ),
        (
            "a published name renamed",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Thing {\n    pub side: u32,\n}\npub fn extent() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    2\n}\n",
                ),
            )],
        ),
        (
            "a name a second glob publishes too",
            &[(
                "src/twin.rs",
                Some("pub fn twin() -> u32 {\n    3\n}\npub fn scale() -> u32 {\n    4\n}\n"),
            )],
        ),
        (
            "a name added to a ring of modules",
            &[(
                "src/ring_b.rs",
                Some(
                    "pub use crate::ring_a::*;\npub fn second() -> u32 {\n    2\n}\npub fn third() -> u32 {\n    3\n}\n",
                ),
            )],
        ),
        (
            "a type renamed below its implementation in another file",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Gadget {\n    pub side: u32,\n}\npub fn area() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    2\n}\n",
                ),
            )],
        ),
        (
            "a type that becomes the alias of another",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Gadget {\n    pub side: u32,\n}\npub use self::Gadget as Thing;\npub fn area() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    2\n}\n",
                ),
            )],
        ),
        (
            "a macro that makes another item",
            &[(
                "src/tools.rs",
                Some(
                    "macro_rules! items {\n    () => {\n        pub fn made() -> u32 {\n            1\n        }\n        pub fn also() -> u32 {\n            2\n        }\n    };\n}\n",
                ),
            )],
        ),
        (
            "the middle of a chain that publishes another module",
            &[("src/outer.rs", Some("pub use crate::fill_a::*;\n"))],
        ),
        ("a published module that goes", &[("src/shape.rs", None)]),
    ],
};

const FOLLOWED: &str = "pub struct Thing {\n    pub side: u32,\n}\npub fn area() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    2\n}\n";

/// Modules that export another one's names in a chain, and two that export each other's.
const TYPESCRIPT_FOLLOWERS: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\"}\n",
        ),
        (
            "src/index.ts",
            "export * from './outer';\nexport * from './ringA';\nexport * from './twin';\n",
        ),
        ("src/outer.ts", "export * from './shape';\n"),
        (
            "src/shape.ts",
            "export function area(): number {\n  return scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
        ),
        (
            "src/twin.ts",
            "export function twin(): number {\n  return 3;\n}\n",
        ),
        (
            "src/ringA.ts",
            "export * from './ringB';\nexport function first(): number {\n  return 1;\n}\n",
        ),
        (
            "src/ringB.ts",
            "export * from './ringA';\nexport function second(): number {\n  return 2;\n}\n",
        ),
        (
            "src/user.ts",
            "import { added, scale, third } from './index';\nexport function user(): number {\n  return scale() + added() + third();\n}\n",
        ),
        (
            "src/fill_a.ts",
            "export function fillA(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_b.ts",
            "export function fillB(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_c.ts",
            "export function fillC(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_d.ts",
            "export function fillD(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_e.ts",
            "export function fillE(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_f.ts",
            "export function fillF(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_g.ts",
            "export function fillG(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_h.ts",
            "export function fillH(): number {\n  return 1;\n}\n",
        ),
    ],
    flow: ("user", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "an exported name added above the others",
            &[(
                "src/shape.ts",
                Some(
                    "export function added(): number {\n  return scale();\n}\nexport function area(): number {\n  return scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
                ),
            )],
        ),
        (
            "an exported name removed",
            &[(
                "src/shape.ts",
                Some("export function area(): number {\n  return 1;\n}\n"),
            )],
        ),
        (
            "an exported name renamed",
            &[(
                "src/shape.ts",
                Some(
                    "export function extent(): number {\n  return scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
                ),
            )],
        ),
        (
            "a name a second module exports too",
            &[(
                "src/twin.ts",
                Some(
                    "export function twin(): number {\n  return 3;\n}\nexport function scale(): number {\n  return 4;\n}\n",
                ),
            )],
        ),
        (
            "a name added to a ring of modules",
            &[(
                "src/ringB.ts",
                Some(
                    "export * from './ringA';\nexport function second(): number {\n  return 2;\n}\nexport function third(): number {\n  return 3;\n}\n",
                ),
            )],
        ),
        (
            "the middle of a chain that exports another module",
            &[("src/outer.ts", Some("export * from './fill_a';\n"))],
        ),
        ("an exported module that goes", &[("src/shape.ts", None)]),
    ],
};

/// Packages that import the names of a module, one of them through the other, and a name no
/// module has yet.
const PYTHON_FOLLOWERS: Language = Language {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        (
            "beacon/__init__.py",
            "from .inner import added, area, scale\n",
        ),
        (
            "beacon/inner/__init__.py",
            "from .shape import added, area, scale\n",
        ),
        (
            "beacon/inner/shape.py",
            "__all__ = [\"area\", \"scale\"]\n\n\ndef area():\n    return scale()\n\n\ndef scale():\n    return 2\n",
        ),
        ("beacon/every.py", "from .inner.shape import *\n"),
        (
            "beacon/user.py",
            "from beacon import added, scale\nfrom beacon.every import area\n\n\ndef user():\n    return scale() + added() + area()\n",
        ),
        ("pkg/__init__.py", "from .a import f\n"),
        (
            "pkg/a.py",
            "def f():\n    return 1\n\n\ndef g():\n    return 2\n",
        ),
        ("other/__init__.py", ""),
        ("other/fill_a.py", "def fill_a():\n    return 1\n"),
        ("other/fill_b.py", "def fill_b():\n    return 1\n"),
        ("other/fill_c.py", "def fill_c():\n    return 1\n"),
        ("other/fill_d.py", "def fill_d():\n    return 1\n"),
        ("other/fill_e.py", "def fill_e():\n    return 1\n"),
        ("other/fill_f.py", "def fill_f():\n    return 1\n"),
        ("other/fill_g.py", "def fill_g():\n    return 1\n"),
        ("other/fill_h.py", "def fill_h():\n    return 1\n"),
    ],
    flow: ("user", "scale"),
    edits: &[
        ("no edit", &[]),
        (
            "an imported name added",
            &[(
                "beacon/inner/shape.py",
                Some(
                    "__all__ = [\"added\", \"area\", \"scale\"]\n\n\ndef added():\n    return scale()\n\n\ndef area():\n    return scale()\n\n\ndef scale():\n    return 2\n",
                ),
            )],
        ),
        (
            "an imported name removed",
            &[(
                "beacon/inner/shape.py",
                Some("__all__ = [\"area\"]\n\n\ndef area():\n    return 1\n"),
            )],
        ),
        (
            "an imported name renamed",
            &[(
                "pkg/a.py",
                Some("def h():\n    return 1\n\n\ndef g():\n    return 2\n"),
            )],
        ),
        (
            "a package edited alone",
            &[("pkg/__init__.py", Some("from .a import f, g\n"))],
        ),
        (
            "an imported module that goes",
            &[("beacon/inner/shape.py", None)],
        ),
    ],
};

/// What one tree answers, by the name of the read: each answer as rows two builds of one
/// tree agree on.
fn answers(
    service: &ReadService,
    flow: (&str, &str),
) -> TestResult<Vec<(&'static str, Vec<String>)>> {
    let index = service.index();
    let mut declarations = Vec::new();
    let mut addresses = BTreeSet::new();
    let mut endpoints = (None, None);
    for file in index.files() {
        for (position, symbol) in file.syntax().symbols().iter().enumerate() {
            let matched = rift_index::SymbolMatch {
                file,
                symbol,
                rank: rift_ranking::IdentifierMatchClass::Substring.into(),
            };
            let address = index.symbol_fqdn_at(file.path(), position)?;
            let (wire, warning) = wire_symbol(index, matched)?;
            declarations.push(serde_json::to_string(&json!([
                file.path().as_str(),
                symbol.name,
                address,
                wire,
                warning
            ]))?);
            if symbol.name == flow.0 {
                endpoints.0.clone_from(&address);
            }
            if symbol.name == flow.1 {
                endpoints.1.clone_from(&address);
            }
            addresses.extend(address);
        }
    }
    // A name a file publishes of another one is a row of that file and none of its syntax.
    for layer in index.graph_layers() {
        addresses.extend(
            layer
                .records()
                .filter_map(|position| layer.graph().record_state(position)?.1.cloned()),
        );
    }
    let count = vec![index.symbol_count().to_string()];
    let mut map = serde_json::to_value(service.workspace_map())?;
    map.as_object_mut()
        .ok_or("the map is an object")?
        .remove("revision");
    let map = map
        .as_object()
        .into_iter()
        .flatten()
        .map(|(member, value)| format!("{member}: {value}"))
        .collect();
    let mut symbols = Vec::new();
    let mut edges = [Vec::new(), Vec::new()];
    for address in &addresses {
        symbols.push(symbol_row(service, address)?);
        for (direction, rows) in [TraversalDirection::In, TraversalDirection::Out]
            .into_iter()
            .zip(&mut edges)
        {
            rows.push(edge_row(service, address, direction)?);
        }
    }
    let [incoming, outgoing] = edges;
    let flows = match endpoints {
        (Some(from), Some(to)) => vec![flow_row(service, &from, &to)?],
        ends => vec![format!("{ends:?}")],
    };
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
    let change = local_change(
        index.root(),
        &selection,
        service,
        service.workspace_limits(),
    )?;
    let change = match serde_json::to_value(change)? {
        Value::Object(members) => members
            .into_iter()
            .map(|(member, value)| format!("{member}: {value}"))
            .collect(),
        other => vec![other.to_string()],
    };
    Ok(vec![
        ("symbol_count", count),
        ("map", map),
        ("declarations", declarations),
        ("symbols", symbols),
        ("edges in", incoming),
        ("edges out", outgoing),
        ("flows", flows),
        ("change", change),
    ])
}

fn candidates_of(address: &SymbolAddress) -> TestResult<SymbolCandidatesParams> {
    Ok(serde_json::from_value(
        json!({"fqdn": address, "max_results": 1000}),
    )?)
}

/// The object, the declarations and the candidates of one symbol, or its refusal.
fn symbol_row(service: &ReadService, address: &SymbolAddress) -> TestResult<String> {
    let index = service.index();
    let object = match index.object_by_identity(address) {
        Ok(object) => json!(object.map(|object| object.to_protocol_symbol())),
        Err(refusal) => json!(refusal.to_string()),
    };
    let (page, total) = index.symbols_by_identity_page(address, 0, 1000)?;
    let declared = page
        .iter()
        .map(|matched| {
            json!([
                matched.file.path().as_str(),
                matched.symbol.range.start,
                matched.symbol.range.end
            ])
        })
        .collect::<Vec<_>>();
    let catalog = index.symbol_candidates(&candidates_of(address)?)?;
    let mut candidates = catalog
        .contributions()
        .map(|row| {
            format!(
                "{:?} {:?} {:?} {:?}",
                row.identity(),
                row.member(),
                row.symbol(),
                row.source()
            )
        })
        .collect::<Vec<_>>();
    candidates.sort();
    let complete = catalog.is_complete();
    Ok(format!(
        "{} {}",
        address.as_str(),
        json!([object, declared, total, candidates, complete])
    ))
}

fn edge_row(
    service: &ReadService,
    address: &SymbolAddress,
    direction: TraversalDirection,
) -> TestResult<String> {
    let read = service.symbol_edges_in_context(
        &candidates_of(address)?,
        &[direction],
        EdgesInclude { providers: true },
        None,
        &service.local_context()?,
        &ProviderClaims::default(),
    );
    let row = match read {
        Ok(read) => json!([read.candidates, read.closest]),
        Err(refusal) => json!(refusal.to_string()),
    };
    Ok(format!("{} {row}", address.as_str()))
}

fn flow_row(service: &ReadService, from: &SymbolAddress, to: &SymbolAddress) -> TestResult<String> {
    let request: FlowsToolParams = serde_json::from_value(json!({"from": from, "to": to}))?;
    let context = service.local_context()?;
    let walked = service.flows_in_context(
        &request,
        &context,
        &ProviderClaims::default(),
        |record| record,
        None,
    );
    Ok(match walked {
        Ok(flows) => serde_json::to_string(&flows)?,
        Err(refusal) => refusal.to_string(),
    })
}

/// Compares every read of every edit of `language`, over one worktree and one index of the
/// main checkout.
fn compare(language: &Language) -> TestResult {
    let worktree = LinkedWorktree::of(&[("main", language.files)])?;
    let main = worktree.main_index()?;
    let mut differing = Vec::new();
    for (edit, edits) in language.edits {
        worktree.edit(edits)?;
        let layered = answers(&worktree.overlay_on(Arc::clone(&main))?, language.flow)?;
        let whole = answers(&worktree.whole()?, language.flow)?;
        worktree.restore(language.files, edits)?;
        differing.extend(differences(edit, &layered, &whole));
    }
    assert_none_differ(&differing);
    Ok(())
}

/// The reads of one edit that differ between the layered index and the whole build.
fn differences(
    edit: &str,
    layered: &[(&'static str, Vec<String>)],
    whole: &[(&'static str, Vec<String>)],
) -> Vec<String> {
    let row = |rows: &[String], others: &[String]| {
        let differs = rows.iter().find(|row| !others.contains(row));
        differs.map_or_else(|| "the same rows in another order".to_owned(), Clone::clone)
    };
    layered
        .iter()
        .zip(whole)
        .filter(|((_, layered), (_, whole))| layered != whole)
        .map(|((read, layered), (_, whole))| {
            format!(
                "{edit}: {read}\n  layered: {}\n  whole:   {}",
                row(layered, whole),
                row(whole, layered)
            )
        })
        .collect()
}

fn assert_none_differ(differing: &[String]) {
    assert!(
        differing.is_empty(),
        "{} reads of a layered index differ from a whole build of its tree:\n{}",
        differing.len(),
        differing.join("\n")
    );
}

/// Compares every read of the main checkout while the edits of `language` are made to it one
/// after the other, each taken back before the next, and each publication is built from the
/// one before.
///
/// The edit in the middle is folded into a whole index as the background fold does: the
/// worktree, which made no edit, is read over it, and the edit is taken back before the main
/// checkout lies over it, as an edit that lands while a fold runs.
fn compare_main(language: &Language) -> TestResult {
    let checkouts = LinkedWorktree::of(&[("main", language.files)])?;
    let mut current = checkouts.whole_main()?;
    let mut differing = Vec::new();
    for (position, (edit, edits)) in language.edits.iter().enumerate() {
        checkouts.edit_main(edits)?;
        current = checkouts.edited_main(&current)?;
        let layered = answers(&current, language.flow)?;
        let whole = answers(&checkouts.whole_main()?, language.flow)?;
        differing.extend(differences(edit, &layered, &whole));

        let folded = if position == language.edits.len() / 2 {
            let folded = Arc::new(current.index().folded(&|| false)?);
            let layered = answers(&checkouts.overlay_on(Arc::clone(&folded))?, language.flow)?;
            let whole = answers(&checkouts.whole()?, language.flow)?;
            let name = format!("a worktree over main with {edit}");
            differing.extend(differences(&name, &layered, &whole));
            Some(folded)
        } else {
            None
        };
        checkouts.restore_main(language.files, edits)?;
        current = checkouts.edited_main(&current)?;
        if let Some(folded) = folded {
            current = checkouts.rebased_main(&current, &folded)?;
        }
    }
    let layered = answers(&current, language.flow)?;
    let whole = answers(&checkouts.whole_main()?, language.flow)?;
    differing.extend(differences("every edit taken back", &layered, &whole));
    assert_none_differ(&differing);
    Ok(())
}

#[test]
fn a_rust_worktree_reads_as_a_whole_build() -> TestResult {
    compare(&RUST)
}

#[test]
fn a_python_worktree_of_a_named_import_root_reads_as_a_whole_build() -> TestResult {
    compare(&PYTHON_ROOT)
}

#[test]
fn a_typescript_worktree_reads_as_a_whole_build() -> TestResult {
    compare(&TYPESCRIPT)
}

#[test]
fn an_angular_worktree_reads_as_a_whole_build() -> TestResult {
    compare(&ANGULAR)
}

#[test]
fn an_edited_angular_main_checkout_reads_as_a_whole_build() -> TestResult {
    compare_main(&ANGULAR)
}

#[test]
fn a_python_worktree_reads_as_a_whole_build() -> TestResult {
    compare(&PYTHON)
}

#[test]
fn an_edited_rust_main_checkout_reads_as_a_whole_build() -> TestResult {
    compare_main(&RUST)
}

#[test]
fn an_edited_typescript_main_checkout_reads_as_a_whole_build() -> TestResult {
    compare_main(&TYPESCRIPT)
}

#[test]
fn an_edited_python_main_checkout_reads_as_a_whole_build() -> TestResult {
    compare_main(&PYTHON)
}

#[test]
fn a_rust_worktree_whose_unchanged_files_follow_an_edit_reads_as_a_whole_build() -> TestResult {
    compare(&RUST_FOLLOWERS)
}

#[test]
fn an_edited_rust_main_checkout_whose_unchanged_files_follow_an_edit_reads_as_a_whole_build()
-> TestResult {
    compare_main(&RUST_FOLLOWERS)
}

#[test]
fn a_typescript_worktree_whose_unchanged_files_follow_an_edit_reads_as_a_whole_build() -> TestResult
{
    compare(&TYPESCRIPT_FOLLOWERS)
}

#[test]
fn an_edited_typescript_main_checkout_whose_unchanged_files_follow_an_edit_reads_as_a_whole_build()
-> TestResult {
    compare_main(&TYPESCRIPT_FOLLOWERS)
}

#[test]
fn a_python_worktree_whose_unchanged_files_follow_an_edit_reads_as_a_whole_build() -> TestResult {
    compare(&PYTHON_FOLLOWERS)
}

#[test]
fn an_edited_python_main_checkout_whose_unchanged_files_follow_an_edit_reads_as_a_whole_build()
-> TestResult {
    compare_main(&PYTHON_FOLLOWERS)
}
