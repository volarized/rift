//! Every read of a linked worktree over its main checkout's index, and of the main checkout
//! over its own last whole index, beside the same read of a whole build of the tree.
//!
//! One small tree per language and a fixed list of edits to it. A test names every edit and
//! read that differ, not the first alone. A long list is divided among several tests, see
//! [`Part`].

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use rift_core::{ProjectPath, SourceVisibility};
use rift_index::repository_generation::RepositoryLexicalBounds;
use rift_index::{
    LexicalIndexLimits, LexicalStamp, ProviderClaims, WorkspaceIndex, WorkspaceRevision,
};
use rift_protocol::configuration::RankingConfiguration;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::mcp_edges::EdgesInclude;
use rift_protocol::mcp_flows::FlowsToolParams;
use rift_protocol::read::{SearchParams, TraversalDirection};
use rift_protocol::symbol_read::SymbolCandidatesParams;
use rift_provider::NormalizedTarget;
use rift_ranking::{
    BodyTerms, FileRowFrequencies, ParsedQuery, QueryPhase, RankingInput, RankingWeights,
};
use rift_search::{RevisionScoped, SearchIndex};
use serde_json::{Value, json};

use crate::change::local_change;
use crate::overlay_fixture::{Edit, LinkedWorktree};
use crate::read::{ReadService, wire_symbol};
use crate::search::StoreAnswer;

/// Divides a comparison among tests: a module of its name with one test for each part. The parts
/// share out whatever edits the tree has, so an edit added to a tree is compared as well.
macro_rules! in_parts {
    ($($name:ident: $compare:ident(&$tree:ident) in $($part:ident)+;)+) => {
        $(mod $name {
            const PARTS: &[&str] = &[$(stringify!($part)),+];
            $(
                #[test]
                fn $part() -> super::TestResult {
                    let part = super::Part::named(stringify!($part), PARTS)?;
                    super::$compare(&super::$tree, part)
                }
            )+
        })+
    };
}

mod commits;
mod lost_names;
mod manifests;
mod parted_types;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// One of the tests a comparison is divided into. It makes every edit before its own ones too,
/// so each publication follows the ones it follows in the undivided comparison, and every name
/// declared before is searched. It compares its own edits alone. [`compare_large_edits`] makes
/// fewer of the edits before.
#[derive(Clone, Copy)]
struct Part {
    position: u32,
    of: u32,
}

impl Part {
    /// The undivided comparison.
    const WHOLE: Self = Self { position: 0, of: 1 };

    /// The part called `name` among `parts`.
    fn named(name: &str, parts: &[&str]) -> TestResult<Self> {
        let position = parts.iter().position(|part| *part == name);
        Ok(Self {
            position: u32::try_from(position.ok_or("the part is one of the list")?)?,
            of: u32::try_from(parts.len())?,
        })
    }

    /// The positions this part compares of `count` edits. No edit is left between two parts,
    /// and the part that costs most costs as little as this number of parts allows. The edit at
    /// `folded` is compared once more over the fold that follows it.
    fn compared(self, count: usize, folded: Option<usize>) -> Range<usize> {
        // Tenths of what one compared edit costs, taken from measured parts: an edit that is
        // made and not compared, the comparison over a fold, and the one with every edit taken
        // back, which the last part makes.
        const COMPARED: usize = 10;
        const MADE: usize = 1;
        const OVER_A_FOLD: usize = 6;
        const TAKEN_BACK: usize = 6;
        let index = |part: u32| usize::try_from(part).expect("a tree has few parts");
        let of = index(self.of);
        let cost = |start: usize, end: usize| {
            let over_a_fold = folded.is_some_and(|at| (start..end).contains(&at));
            MADE * start
                + COMPARED * (end - start)
                + OVER_A_FOLD * usize::from(over_a_fold)
                + TAKEN_BACK * usize::from(end == count)
        };
        // The parts when none costs more than `most`. Each one has an edit while there are
        // enough, so a part leaves one for each part after it.
        let shared = |most: usize| {
            let mut parts = Vec::new();
            let mut start = 0;
            for part in 0..of {
                let last = (count + part + 1).saturating_sub(of).max(start);
                let mut end = (start + 1).min(last);
                while end < last && cost(start, end + 1) <= most {
                    end += 1;
                }
                if cost(start, end) > most {
                    return None;
                }
                parts.push(start..end);
                start = end;
            }
            (start == count).then_some(parts)
        };
        let parts = (0..).find_map(shared);
        parts.expect("a part can hold every edit")[index(self.position)].clone()
    }

    /// The positions this part compares of `count` edits when it does not make every edit
    /// before them: as many as any other part, give or take one.
    fn compared_evenly(self, count: usize) -> Range<usize> {
        let part = |part: u32| usize::try_from(part).expect("a tree has few parts");
        let start = |position: u32| count * part(position) / part(self.of);
        start(self.position)..start(self.position + 1)
    }

    fn is_last(self) -> bool {
        self.position + 1 == self.of
    }
}

#[test]
fn the_parts_of_a_comparison_share_out_every_edit() {
    for of in 1..=13 {
        for count in 0..=40 {
            let parts = (0..of).map(|position| Part { position, of });
            for folded in [None, Some(count / 2)] {
                let shares = parts.clone().map(|part| part.compared(count, folded));
                let shares = shares.collect::<Vec<_>>();
                let empty = shares.iter().filter(|share| share.is_empty()).count();
                let of = shares.len();
                assert_eq!(
                    empty,
                    of.saturating_sub(count),
                    "{count} edits in {of} parts"
                );
                let compared = shares.into_iter().flatten();
                assert!(compared.eq(0..count), "{count} edits in {of} parts");
            }
            let compared = parts.flat_map(|part| part.compared_evenly(count));
            assert!(compared.eq(0..count), "{count} edits in {of} even parts");
        }
    }
}

/// One tree of a language, and the edits a worktree makes to it.
struct Language {
    files: &'static [(&'static str, &'static str)],
    /// The names of two functions a flow is walked between.
    flow: (&'static str, &'static str),
    edits: &'static [(&'static str, &'static [Edit])],
}

/// Pages every tree holds beside its sources: text a search ranks and no provider reads.
const TEXTS: &[(&str, &str)] = &[
    ("README.md", "# Beacon\n\nA lantern measures the harbour.\n"),
    (
        "docs/guide.md",
        "# Guide\n\nThe lantern has a shape and an area.\n",
    ),
];

/// The edits every tree has after the ones of its language.
const TEXT_EDITS: &[(&str, &[Edit])] = &[
    (
        "an edited page",
        &[(
            "README.md",
            Some("# Beacon\n\nA lighthouse measures the harbour and its shape.\n"),
        )],
    ),
    (
        "an added page",
        &[(
            "docs/more.md",
            Some("# More\n\nThe harbour holds a second lantern.\n"),
        )],
    ),
    ("a removed page", &[("docs/guide.md", None)]),
];

/// What a search is asked beside the declared names: words of pages, comments and
/// documentation, a phrase, and the prefix of names that match equally well.
const WORDS: &[&str] = &[
    "a shape",
    "\"a shape\"",
    "fill",
    "harbour",
    "lantern",
    "lighthouse measures",
    "measures",
    "note",
];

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
        (
            "a module line that goes while its file stays",
            &[(
                "src/lib.rs",
                Some(rust_root!(
                    "pub mod area;",
                    "pub mod outer;",
                    "#[path = \"odd/place.rs\"]",
                    "pub mod placed;",
                    "pub mod shape;",
                    "pub mod user;"
                )),
            )],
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

/// The crate root of the tree whose unchanged files follow an edit, below `$line`s.
macro_rules! follower_root {
    ($($line:literal),*) => {
        rust_root!(
            $($line,)*
            "#[macro_use]",
            "mod tools;",
            "pub mod direct;",
            "pub mod expand;",
            "pub mod kept;",
            "pub mod named;",
            "pub mod outer;",
            "pub mod ring_a;",
            "pub mod ring_b;",
            "pub mod shape;",
            "pub mod twin;",
            "pub mod user;",
            "pub use outer::*;",
            "pub use ring_a::*;",
            "pub use twin::*;"
        )
    };
}

/// Files whose own rows follow a file they only name: a crate root and a module that publish
/// a module's names in a chain, two that publish each other's, an implementation of another
/// module's type, and the use of another module's macro.
const RUST_FOLLOWERS: Language = Language {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", follower_root!()),
        ("src/outer.rs", "pub use crate::shape::*;\n"),
        ("src/named.rs", "pub use crate::shape::{area, scale};\n"),
        (
            "src/direct.rs",
            "use crate::shape::scale;\npub fn direct() -> u32 {\n    scale()\n}\n",
        ),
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
        (
            "a comment above the declarations others name",
            &[(
                "src/shape.rs",
                Some(
                    "// A comment longer than any declaration below it, so that each stands where another one was.\npub struct Thing {\n    pub side: u32,\n}\npub fn area() -> u32 {\n    scale()\n}\npub fn scale() -> u32 {\n    2\n}\n",
                ),
            )],
        ),
        (
            "a comment above the names a module publishes",
            &[(
                "src/named.rs",
                Some(
                    "// A comment longer than any declaration below it, so that each stands where another one was.\npub use crate::shape::{area, scale};\n",
                ),
            )],
        ),
        (
            "a comment above a glob that publishes a module",
            &[(
                "src/outer.rs",
                Some(
                    "// A comment longer than any declaration below it, so that each stands where another one was.\npub use crate::shape::*;\n",
                ),
            )],
        ),
        (
            "a comment above the crate root",
            &[(
                "src/lib.rs",
                Some(follower_root!("// The root of the crate.")),
            )],
        ),
        (
            "a name its module no longer publishes",
            &[("src/named.rs", Some("pub use crate::shape::area;\n"))],
        ),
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
        ("src/named.ts", "export { area, scale } from './shape';\n"),
        (
            "src/direct.ts",
            "import { scale } from './shape';\nexport function direct(): number {\n  return scale();\n}\n",
        ),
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
        (
            "a comment above the declarations others name",
            &[(
                "src/shape.ts",
                Some(
                    "// A comment longer than any declaration below it, so that each stands where another one was.\nexport function area(): number {\n  return scale();\n}\nexport function scale(): number {\n  return 2;\n}\n",
                ),
            )],
        ),
        (
            "a comment above the names a module exports of another",
            &[(
                "src/named.ts",
                Some(
                    "// A comment longer than any declaration below it, so that each stands where another one was.\nexport { area, scale } from './shape';\n",
                ),
            )],
        ),
        (
            "a comment above an export of every name",
            &[(
                "src/outer.ts",
                Some(
                    "// A comment longer than any declaration below it, so that each stands where another one was.\nexport * from './shape';\n",
                ),
            )],
        ),
        (
            "a name its module no longer exports",
            &[("src/named.ts", Some("export { area } from './shape';\n"))],
        ),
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
            "beacon/direct.py",
            "from beacon.inner.shape import scale\n\n\ndef direct():\n    return scale()\n",
        ),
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
        (
            "a comment above the declarations others name",
            &[(
                "beacon/inner/shape.py",
                Some(
                    "# A comment longer than any declaration below it, so that each stands where another one was.\n__all__ = [\"area\", \"scale\"]\n\n\ndef area():\n    return scale()\n\n\ndef scale():\n    return 2\n",
                ),
            )],
        ),
        (
            "a comment above the names a package imports",
            &[(
                "beacon/inner/__init__.py",
                Some(
                    "# A comment longer than any declaration below it, so that each stands where another one was.\nfrom .shape import added, area, scale\n",
                ),
            )],
        ),
        (
            "a comment above an import of every name",
            &[(
                "beacon/every.py",
                Some(
                    "# A comment longer than any declaration below it, so that each stands where another one was.\nfrom .inner.shape import *\n",
                ),
            )],
        ),
        (
            "a name its package no longer imports",
            &[(
                "beacon/inner/__init__.py",
                Some("from .shape import added, area\n"),
            )],
        ),
    ],
};

/// Modules that publish a function over one, two and three others, under other names, as a
/// namespace and in a ring. The edits change bodies alone: no module publishes another name,
/// and the function stands elsewhere in its file.
const TYPESCRIPT_REEXPORTS: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"main\": \"src/index.ts\"}\n",
        ),
        (
            "src/shape.ts",
            "export class Shape {\n  area(): number {\n    return 1;\n  }\n  side(): number {\n    unit();\n    return 2;\n  }\n}\nexport function unit(): Shape {\n  return new Shape();\n}\n",
        ),
        ("src/one.ts", "export * from './shape';\n"),
        ("src/two.ts", "export * from './one';\n"),
        ("src/three.ts", "export * from './two';\n"),
        ("src/named.ts", "export { unit as made } from './one';\n"),
        (
            "src/renamed.ts",
            "export { made as again } from './named';\n",
        ),
        ("src/space.ts", "export * as shapes from './one';\n"),
        ("src/spaces.ts", "export * from './space';\n"),
        (
            "src/ringA.ts",
            "export * from './ringB';\nexport * from './shape';\n",
        ),
        ("src/ringB.ts", "export * from './ringA';\n"),
        (
            "src/index.ts",
            "export * from './three';\nexport * from './renamed';\nexport * from './spaces';\n",
        ),
        (
            "src/user.ts",
            "import { again, shapes, unit } from './index';\nimport { unit as ringed } from './ringB';\nexport function user(): number {\n  return unit().area() + again().side() + shapes.unit().area() + ringed().side();\n}\n",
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
        (
            "src/fill_i.ts",
            "export function fillI(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_j.ts",
            "export function fillJ(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_k.ts",
            "export function fillK(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_l.ts",
            "export function fillL(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_m.ts",
            "export function fillM(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_n.ts",
            "export function fillN(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_o.ts",
            "export function fillO(): number {\n  return 1;\n}\n",
        ),
        (
            "src/fill_p.ts",
            "export function fillP(): number {\n  return 1;\n}\n",
        ),
    ],
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        (
            "a call added above the function others publish",
            &[(
                "src/shape.ts",
                Some(
                    "export class Shape {\n  area(): number {\n    const probe = unit();\n    return 1;\n  }\n  side(): number {\n    unit();\n    return 2;\n  }\n}\nexport function unit(): Shape {\n  return new Shape();\n}\n",
                ),
            )],
        ),
        (
            "a call taken out above it",
            &[(
                "src/shape.ts",
                Some(
                    "export class Shape {\n  area(): number {\n    return 1;\n  }\n  side(): number {\n    return 2;\n  }\n}\nexport function unit(): Shape {\n  return new Shape();\n}\n",
                ),
            )],
        ),
        (
            "a comment above it",
            &[(
                "src/shape.ts",
                Some(
                    "export class Shape {\n  // A note.\n  area(): number {\n    return 1;\n  }\n  side(): number {\n    unit();\n    return 2;\n  }\n}\nexport function unit(): Shape {\n  return new Shape();\n}\n",
                ),
            )],
        ),
        (
            "its own body",
            &[(
                "src/shape.ts",
                Some(
                    "export class Shape {\n  area(): number {\n    return 1;\n  }\n  side(): number {\n    unit();\n    return 2;\n  }\n}\nexport function unit(): Shape {\n  const made = new Shape();\n  return made;\n}\n",
                ),
            )],
        ),
    ],
};

/// The same for packages and modules that import every name of another one.
const PYTHON_REEXPORTS: Language = Language {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        ("beacon/__init__.py", "from .two import *\n"),
        ("beacon/two.py", "from .one import *\n"),
        ("beacon/one.py", "from .shape import *\n"),
        (
            "beacon/shape.py",
            "class Shape:\n    def area(self):\n        return 1\n\n    def side(self):\n        unit()\n        return 2\n\n\ndef unit():\n    return Shape()\n",
        ),
        ("beacon/named.py", "from .one import unit as made\n"),
        ("beacon/renamed.py", "from .named import made as again\n"),
        ("beacon/space.py", "from . import one as shapes\n"),
        (
            "beacon/ring_a.py",
            "from .ring_b import *\nfrom .shape import *\n",
        ),
        ("beacon/ring_b.py", "from .ring_a import *\n"),
        (
            "beacon/user.py",
            "from beacon import unit\nfrom beacon.renamed import again\nfrom beacon.ring_b import unit as ringed\nfrom beacon.space import shapes\n\n\ndef user():\n    return unit().area() + again().side() + ringed().area() + shapes.unit().side()\n",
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
        ("other/fill_i.py", "def fill_i():\n    return 1\n"),
        ("other/fill_j.py", "def fill_j():\n    return 1\n"),
        ("other/fill_k.py", "def fill_k():\n    return 1\n"),
        ("other/fill_l.py", "def fill_l():\n    return 1\n"),
        ("other/fill_m.py", "def fill_m():\n    return 1\n"),
        ("other/fill_n.py", "def fill_n():\n    return 1\n"),
    ],
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        (
            "a call added above the function others publish",
            &[(
                "beacon/shape.py",
                Some(
                    "class Shape:\n    def area(self):\n        unit()\n        return 1\n\n    def side(self):\n        unit()\n        return 2\n\n\ndef unit():\n    return Shape()\n",
                ),
            )],
        ),
        (
            "a call taken out above it",
            &[(
                "beacon/shape.py",
                Some(
                    "class Shape:\n    def area(self):\n        return 1\n\n    def side(self):\n        return 2\n\n\ndef unit():\n    return Shape()\n",
                ),
            )],
        ),
        (
            "a comment above it",
            &[(
                "beacon/shape.py",
                Some(
                    "class Shape:\n    # A note.\n    def area(self):\n        return 1\n\n    def side(self):\n        unit()\n        return 2\n\n\ndef unit():\n    return Shape()\n",
                ),
            )],
        ),
        (
            "its own body",
            &[(
                "beacon/shape.py",
                Some(
                    "class Shape:\n    def area(self):\n        return 1\n\n    def side(self):\n        unit()\n        return 2\n\n\ndef unit():\n    made = Shape()\n    return made\n",
                ),
            )],
        ),
    ],
};

/// The same for modules that publish what others declare.
const RUST_REEXPORTS: Language = Language {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            rust_root!(
                "pub mod named;",
                "pub mod one;",
                "pub mod renamed;",
                "pub mod ring_a;",
                "pub mod ring_b;",
                "pub mod shape;",
                "pub mod three;",
                "pub mod two;",
                "pub mod user;",
                "pub use renamed::again;",
                "pub use three::*;"
            ),
        ),
        (
            "src/shape.rs",
            "pub struct Shape;\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        1\n    }\n    pub fn side(&self) -> u32 {\n        unit();\n        2\n    }\n}\npub fn unit() -> Shape {\n    Shape\n}\n",
        ),
        ("src/one.rs", "pub use crate::shape::*;\n"),
        ("src/two.rs", "pub use crate::one::*;\n"),
        ("src/three.rs", "pub use crate::two::*;\n"),
        ("src/named.rs", "pub use crate::one::unit as made;\n"),
        ("src/renamed.rs", "pub use crate::named::made as again;\n"),
        (
            "src/ring_a.rs",
            "pub use crate::ring_b::*;\npub use crate::shape::*;\n",
        ),
        ("src/ring_b.rs", "pub use crate::ring_a::*;\n"),
        (
            "src/user.rs",
            "pub fn user() -> u32 {\n    crate::unit().area() + crate::again().side() + crate::ring_b::unit().area()\n}\n",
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
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        (
            "a call added above the function others publish",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Shape;\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        unit();\n        1\n    }\n    pub fn side(&self) -> u32 {\n        unit();\n        2\n    }\n}\npub fn unit() -> Shape {\n    Shape\n}\n",
                ),
            )],
        ),
        (
            "a call taken out above it",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Shape;\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        1\n    }\n    pub fn side(&self) -> u32 {\n        2\n    }\n}\npub fn unit() -> Shape {\n    Shape\n}\n",
                ),
            )],
        ),
        (
            "a comment above it",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Shape;\nimpl Shape {\n    // A note.\n    pub fn area(&self) -> u32 {\n        1\n    }\n    pub fn side(&self) -> u32 {\n        unit();\n        2\n    }\n}\npub fn unit() -> Shape {\n    Shape\n}\n",
                ),
            )],
        ),
        (
            "its own body",
            &[(
                "src/shape.rs",
                Some(
                    "pub struct Shape;\nimpl Shape {\n    pub fn area(&self) -> u32 {\n        1\n    }\n    pub fn side(&self) -> u32 {\n        unit();\n        2\n    }\n}\npub fn unit() -> Shape {\n    let made = Shape;\n    made\n}\n",
                ),
            )],
        ),
    ],
};

/// A file whose rows read alike. Each edit moves, copies or renames one, or changes a part of
/// it that its words do not show.
const PYTHON_LIKE_ROWS: Language = Language {
    files: &[
        (
            "rows.py",
            "def first():\n    \"\"\"A note.\"\"\"\n    return 1\n\n\ndef twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
        ),
        ("other.py", "def last():\n    return first\n"),
    ],
    flow: ("kept", "last"),
    edits: &[
        (
            "lines above every row",
            &[(
                "rows.py",
                Some(
                    "# one\n\n# two\n\ndef first():\n    \"\"\"A note.\"\"\"\n    return 1\n\n\ndef twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                ),
            )],
        ),
        (
            "one of two equal functions removed",
            &[(
                "rows.py",
                Some(
                    "def first():\n    \"\"\"A note.\"\"\"\n    return 1\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                ),
            )],
        ),
        (
            "a third equal function above the others",
            &[(
                "rows.py",
                Some(
                    "def twin():\n    return 2\n\n\ndef first():\n    \"\"\"A note.\"\"\"\n    return 1\n\n\ndef twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                ),
            )],
        ),
        (
            "a function moved to the end",
            &[(
                "rows.py",
                Some(
                    "def twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n\n\ndef first():\n    \"\"\"A note.\"\"\"\n    return 1\n",
                ),
            )],
        ),
        (
            "a function that becomes a class",
            &[(
                "rows.py",
                Some(
                    "class first():\n    \"\"\"A note.\"\"\"\n    size = 1\n\n\ndef twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                ),
            )],
        ),
        (
            "a method moved out of its class",
            &[(
                "rows.py",
                Some(
                    "def first():\n    \"\"\"A note.\"\"\"\n    return 1\n\n\ndef twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    pass\n\n\ndef kept(self):\n    return 3\n",
                ),
            )],
        ),
        (
            "a documentation that moves to the next function",
            &[(
                "rows.py",
                Some(
                    "def first():\n    return 1\n\n\ndef twin():\n    \"\"\"A note.\"\"\"\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                ),
            )],
        ),
        (
            "a function moved to another file",
            &[
                (
                    "rows.py",
                    Some(
                        "def twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                    ),
                ),
                (
                    "other.py",
                    Some(
                        "def last():\n    return first\n\n\ndef first():\n    \"\"\"A note.\"\"\"\n    return 1\n",
                    ),
                ),
            ],
        ),
        (
            "two files that trade their texts",
            &[
                ("rows.py", Some("def last():\n    return first\n")),
                (
                    "other.py",
                    Some(
                        "def first():\n    \"\"\"A note.\"\"\"\n    return 1\n\n\ndef twin():\n    return 2\n\n\ndef twin():\n    return 2\n\n\nclass Holder:\n    def kept(self):\n        return 3\n",
                    ),
                ),
            ],
        ),
        (
            "a file under another name",
            &[
                ("other.py", None),
                ("later.py", Some("def last():\n    return first\n")),
            ],
        ),
    ],
};

/// Words every tree holds in a page, whichever edit it had: a search for them that finds
/// nothing compares nothing.
const HELD: &[&str] = &["harbour", "lantern"];

/// The search store one checkout keeps for itself, filled and asked as a server without a Git
/// repository does. [`share`] writes the store the checkouts of a repository share.
struct Searches {
    store: SearchIndex,
    runtime: tokio::runtime::Runtime,
    _directory: tempfile::TempDir,
}

impl Searches {
    fn new() -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let limits = LexicalIndexLimits::default();
        let store = runtime.block_on(SearchIndex::open(directory.path(), limits))?;
        Ok(Self {
            store,
            runtime,
            _directory: directory,
        })
    }

    /// Fills the store with every document of `service`.
    fn publish(&self, service: &ReadService) -> TestResult {
        let documents = service.index_documents();
        let written = self
            .store
            .replace_lexical(&documents, service.tree_revision());
        Ok(self.runtime.block_on(written)?)
    }

    /// Writes the documents `edits` moved, those of files that are read otherwise since
    /// included, and leaves every other row as an earlier publication wrote it.
    fn apply(&self, service: &ReadService, edits: &[Edit]) -> TestResult {
        let change = service.lexical_change_for(&moved_paths(service, edits)?);
        let stamp = LexicalStamp::published(service.tree_revision(), "");
        Ok(self
            .runtime
            .block_on(self.store.apply_lexical(&change, &stamp))?)
    }

    /// What [`searched`] answers for each of `queries`.
    fn rows(&self, service: &ReadService, queries: &BTreeSet<String>) -> TestResult<Vec<String>> {
        queries
            .iter()
            .map(|query| {
                let stored = self.runtime.block_on(self.stored(service, query))?;
                searched(service, query, stored)
            })
            .collect()
    }

    /// The rows the store ranks for `query`.
    async fn stored(&self, service: &ReadService, query: &str) -> TestResult<Stored> {
        let query = ParsedQuery::parse(query)?;
        let precise = self.phase(service, &query, QueryPhase::Precise).await?;
        let broad = if query.has_broad_phase() {
            self.phase(service, &query, QueryPhase::Broad).await?
        } else {
            Vec::new()
        };
        let terms = BodyTerms::of(&query);
        let RevisionScoped::Matched(frequencies) = self
            .store
            .file_row_frequencies(service.tree_revision(), &terms)
            .await?
        else {
            return Err("the store holds the published revision".into());
        };
        Ok(Stored {
            precise,
            broad,
            frequencies,
        })
    }

    async fn phase(
        &self,
        service: &ReadService,
        query: &ParsedQuery,
        phase: QueryPhase,
    ) -> TestResult<Vec<RankingInput>> {
        let ranked = self
            .store
            .rank(service.tree_revision(), query, phase)
            .await?;
        let RevisionScoped::Matched(ranking) = ranked else {
            return Err("the store holds the published revision".into());
        };
        Ok(ranking.into_inputs())
    }

    /// Stops the worker of the store.
    fn close(self) -> TestResult {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        Ok(self.runtime.block_on(self.store.shutdown(deadline))?)
    }
}

/// What a store holds for one query: the ranking of each phase, and in how many file rows the
/// words of the query stand.
struct Stored {
    precise: Vec<RankingInput>,
    broad: Vec<RankingInput>,
    frequencies: FileRowFrequencies,
}

/// The whole answer of a search of `service` for `query`, its hits in the order a caller reads
/// them, and the stored rows it was made of. A search leaves out the rows whose declaration the
/// tree lost, so the answer alone does not tell that a store kept one. The revision is left
/// out: it counts builds.
fn searched(service: &ReadService, query: &str, stored: Stored) -> TestResult<String> {
    let rows = stored
        .precise
        .iter()
        .chain(&stored.broad)
        .flat_map(rift_ranking::RankingInput::order)
        .map(|ranked| ranked.identity().as_str().to_owned())
        .collect::<Vec<_>>();
    let shares = RankingConfiguration::default();
    let weights = RankingWeights::new(shares.identifier_weight, shares.lexical_weight, 0.0)?;
    let answer = StoreAnswer::new(stored.precise, stored.broad, weights)
        .with_file_rows(Some(stored.frequencies));
    let params: SearchParams =
        serde_json::from_value(json!({"query": query, "max_results": 1000}))?;
    let found = service.search(&params, &answer)?;
    if HELD.contains(&query) && found.results.is_empty() {
        return Err(format!("a search for {query} finds no page").into());
    }
    let found = serde_json::to_string(&found)?.replace(service.tree_revision(), "served");
    Ok(format!("{query}: {found} of the rows {rows:?}"))
}

/// The paths of `edits`, and those of the files `service` reads otherwise since.
fn moved_paths(service: &ReadService, edits: &[Edit]) -> TestResult<BTreeSet<ProjectPath>> {
    let mut paths = service
        .index()
        .lexical_projection_changes()
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    for (path, _) in edits {
        paths.insert(ProjectPath::new(*path)?);
    }
    Ok(paths)
}

/// The policy the publications of a checkout are written under one after the other.
const KEPT: &str = "followed";

/// The policy a whole build of each edited tree is written under. The store keeps the rows of
/// two policies apart, so no read of one meets a row of the other. Both checkouts are compared
/// with the build of the tree they have after the same edit, see
/// [`compare_builds`].
const BUILT: &str = "built";

/// The policy a whole build of the unedited tree is written under. Nothing replaces it there,
/// so one build answers whenever the edits are taken back.
const UNEDITED: &str = "unedited";

/// Writes `service` under `policy` in the store the checkouts of its repository share, which a
/// server of a Git repository ranks from. `moved` names the revision written before and the
/// paths that moved since. A whole build writes every file again.
fn share(
    service: &ReadService,
    policy: &str,
    moved: Option<(&WorkspaceRevision, &BTreeSet<ProjectPath>)>,
) -> TestResult {
    let bounds = RepositoryLexicalBounds {
        unit_bytes_max: usize::try_from(LexicalIndexLimits::default().unit_bytes_max())?,
    };
    let written = service.publish_repository_generation(
        policy,
        bounds,
        policy != KEPT,
        moved,
        (&SourceVisibility::default(), 1),
        &|| false,
    )?;
    if written {
        Ok(())
    } else {
        Err("a checkout of a repository writes the shared store".into())
    }
}

/// What [`searched`] answers for each of `queries` from the shared store.
fn shared_rows(
    service: &ReadService,
    policy: &str,
    queries: &BTreeSet<String>,
) -> TestResult<Vec<String>> {
    let view = service
        .repository_generation(policy)?
        .ok_or("the shared store holds the published revision")?;
    queries
        .iter()
        .map(|asked| {
            let query = ParsedQuery::parse(asked)?;
            let mut matches = Vec::new();
            let mut ranked = |phase| -> TestResult<Vec<RankingInput>> {
                let lexical = view.search_lexical(&query, phase, None)?;
                matches.push(format!("{phase:?}: {:?}", lexical.matches()));
                Ok(SearchIndex::rank_with_lexical(&query, lexical).into_inputs())
            };
            let stored = Stored {
                precise: ranked(QueryPhase::Precise)?,
                broad: if query.has_broad_phase() {
                    ranked(QueryPhase::Broad)?
                } else {
                    Vec::new()
                },
                frequencies: view.lexical_frequencies(&BodyTerms::of(&query))?,
            };
            let answer = searched(service, asked, stored)?;
            // Rank, columns, kind and place of each row: an answer shows its order alone.
            Ok(format!("{answer} stored as {matches:?}"))
        })
        .collect()
}

/// A whole build in the shared store, which the publications of a checkout are compared with.
struct Built {
    service: ReadService,
    policy: &'static str,
    /// The answer to each query asked so far.
    rows: BTreeMap<String, String>,
}

impl Built {
    fn new(service: ReadService, policy: &'static str) -> TestResult<Self> {
        share(&service, policy, None)?;
        Ok(Self {
            service,
            policy,
            rows: BTreeMap::new(),
        })
    }

    /// What [`shared_rows`] answers for `queries`. Each query is asked once: neither the build
    /// nor its rows in the store change.
    fn rows(&mut self, queries: &BTreeSet<String>) -> TestResult<Vec<String>> {
        let unasked = queries
            .iter()
            .filter(|query| !self.rows.contains_key(*query))
            .cloned()
            .collect::<BTreeSet<_>>();
        let answered = shared_rows(&self.service, self.policy, &unasked)?;
        self.rows.extend(unasked.into_iter().zip(answered));
        Ok(queries
            .iter()
            .map(|query| self.rows[query].clone())
            .collect())
    }
}

/// One checkout whose publications are written in the shared store one after the other, each
/// as the paths that moved since the one before.
struct Followed {
    current: ReadService,
}

impl Followed {
    fn new(current: ReadService) -> TestResult<Self> {
        share(&current, KEPT, None)?;
        Ok(Self { current })
    }

    /// Takes `next`, the publication after `edits`.
    fn follow(&mut self, next: ReadService, edits: &[Edit]) -> TestResult {
        let paths = moved_paths(&next, edits)?;
        let written = Some((self.current.workspace_revision(), &paths));
        share(&next, KEPT, written)?;
        self.current = next;
        Ok(())
    }

    /// Takes `next`, the same tree over another base.
    fn rebase(&mut self, next: ReadService) -> TestResult {
        share(&next, KEPT, None)?;
        self.current = next;
        Ok(())
    }

    /// The searches of the shared store that differ between this checkout and `whole`, a build
    /// of the same tree.
    fn differences(
        &self,
        state: &str,
        whole: &mut Built,
        queries: &mut Queries,
    ) -> TestResult<Vec<String>> {
        queries.learn(&self.current);
        queries.learn(&whole.service);
        let followed = shared_rows(&self.current, KEPT, &queries.0)?;
        let built = whole.rows(&queries.0)?;
        Ok(differences(
            state,
            &[("search of the shared store", followed)],
            &[("search of the shared store", built)],
        ))
    }
}

/// What a search is asked: [`WORDS`], and every name a build of the tree declared so far
/// with its first letters. A name an edit removed stays, because a search for it must stop
/// finding it.
struct Queries(BTreeSet<String>);

impl Queries {
    fn new() -> Self {
        Self(WORDS.iter().map(|word| (*word).to_owned()).collect())
    }

    /// Adds the names `service` declares. The names of the filler files say nothing more.
    fn learn(&mut self, service: &ReadService) {
        let files = service.index().files();
        let names = files.flat_map(|file| file.syntax().symbols());
        for name in names.map(|symbol| symbol.name.as_str()) {
            let plain = name
                .chars()
                .all(|letter| letter.is_alphanumeric() || letter == '_');
            if plain && !name.is_empty() && !name.starts_with("fill") {
                self.0.insert(name.to_owned());
                self.0.insert(name.chars().take(3).collect());
            }
        }
    }
}

type Answers = Vec<(&'static str, Vec<String>)>;

/// The reads of `layered` that differ from those of `whole`, a build of the same tree. The
/// search store of `layered` is `kept` when an earlier publication filled it, and is filled
/// from its documents otherwise.
fn compared(
    (edit, flow): (&str, (&str, &str)),
    (layered, kept): (&ReadService, Option<&Searches>),
    whole: &ReadService,
    (fresh, queries): (&Searches, &mut Queries),
) -> TestResult<Vec<String>> {
    queries.learn(layered);
    queries.learn(whole);
    let over = if let Some(kept) = kept {
        every_answer(layered, flow, kept, queries)?
    } else {
        fresh.publish(layered)?;
        every_answer(layered, flow, fresh, queries)?
    };
    fresh.publish(whole)?;
    let whole = every_answer(whole, flow, fresh, queries)?;
    Ok(differences(edit, &over, &whole))
}

/// What `service` answers to every read, with its searches from the store of `searches`.
fn every_answer(
    service: &ReadService,
    flow: (&str, &str),
    searches: &Searches,
    queries: &Queries,
) -> TestResult<Answers> {
    let mut answers = answers(service, flow)?;
    answers.push(("search", searches.rows(service, &queries.0)?));
    Ok(answers)
}

/// The files of `language` and the pages beside them.
fn tree_of(language: &Language) -> Vec<(&'static str, &'static str)> {
    [language.files, TEXTS].concat()
}

/// What one tree answers, by the name of the read: each answer as rows two builds of one
/// tree agree on.
fn answers(service: &ReadService, flow: (&str, &str)) -> TestResult<Answers> {
    let mut answers = tree_answers(service, flow)?;
    let selection = serde_json::from_value(json!({"from": {"revision": "HEAD"}, "to": {}}))?;
    let change = local_change(
        service.index().root(),
        &selection,
        service.into(),
        service.workspace_limits(),
        &|| false,
    )?;
    let change = match serde_json::to_value(change)? {
        Value::Object(members) => members
            .into_iter()
            .map(|(member, value)| format!("{member}: {value}"))
            .collect(),
        other => vec![other.to_string()],
    };
    answers.push(("change", change));
    Ok(answers)
}

/// What one tree answers without another one to compare it with, as [`answers`] states it.
fn tree_answers(service: &ReadService, flow: (&str, &str)) -> TestResult<Answers> {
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
    // A file module that no line declares is the owner or the target of a use alone.
    for used in index.static_uses() {
        addresses.extend(used.owner.cloned());
        if let NormalizedTarget::Symbol(target) = used.target
            && used.target_owner.is_none()
        {
            addresses.insert(target);
        }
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
    Ok(vec![
        ("symbol_count", count),
        ("files read under another key", foreign_syntax(index)),
        ("modules", module_rows(index)?),
        ("map", map),
        ("declarations", declarations),
        ("symbols", symbols),
        ("edges in", incoming),
        ("edges out", outgoing),
        ("uses", use_rows(service)?),
        ("flows", flows),
    ])
}

/// The files whose syntax `index` read under another file key than the one it holds them
/// under. Such a file loses its modules, references and documentation without a failure.
fn foreign_syntax(index: &WorkspaceIndex) -> Vec<String> {
    let files = index.files();
    files
        .filter(|file| file.syntax().source_identity() != Some(file.file_key()))
        .map(|file| file.path().as_str().to_owned())
        .collect()
}

/// Where each file is placed: the address of every declaration in it, or that it has none,
/// and the files whose module follows from it.
fn module_rows(index: &WorkspaceIndex) -> TestResult<Vec<String>> {
    let mut rows = Vec::new();
    for file in index.files() {
        let path = file.path();
        let mut addresses = Vec::new();
        for position in 0..file.syntax().symbols().len() {
            addresses.push(index.symbol_fqdn_at(path, position)?);
        }
        let dependents = index.binding_dependents(path.as_str());
        let dependents = dependents.collect::<BTreeSet<_>>();
        rows.push(json!([path.as_str(), addresses, dependents]).to_string());
    }
    Ok(rows)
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
    // The page in the order a caller reads its candidates and their sources.
    let request: SymbolCandidatesParams = serde_json::from_value(json!({
        "fqdn": address,
        "include": ["signatures", "documentation"],
        "max_results": 1000,
    }))?;
    let answered = match service.symbol_candidates(&request, &service.local_context()?) {
        Ok(answered) => json!(answered),
        Err(refusal) => json!(refusal.to_string()),
    };
    Ok(format!(
        "{} {}",
        address.as_str(),
        json!([object, declared, total, candidates, complete, answered])
    ))
}

/// Every use with the candidates its owner and its target are bound to, as a graph query reads
/// them. Two candidates of one symbol part the uses that a graph query joins at it.
fn use_rows(service: &ReadService) -> TestResult<Vec<String>> {
    let records = match service.occurrence_records()? {
        Ok(records) => records,
        Err(reason) => return Ok(vec![format!("{reason:?}")]),
    };
    let mut rows = Vec::with_capacity(records.len());
    for record in records {
        let mut row = serde_json::to_value(record)?;
        // The count of the publications this index made, not a part of the tree.
        row.as_object_mut()
            .ok_or("a use is an object")?
            .remove("provider_revision");
        rows.push(row.to_string());
    }
    rows.sort();
    Ok(rows)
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

/// How often `rows` hold `row`.
fn times(rows: &[String], row: &str) -> usize {
    rows.iter().filter(|held| held.as_str() == row).count()
}

/// The reads of one edit that differ between the layered index and the whole build.
fn differences(
    edit: &str,
    layered: &[(&'static str, Vec<String>)],
    whole: &[(&'static str, Vec<String>)],
) -> Vec<String> {
    // A row can also differ in how often it is there. When neither side holds one more often,
    // the order differs.
    let row = |rows: &[String], others: &[String]| {
        let differs = rows
            .iter()
            .find(|row| times(rows, row) > times(others, row));
        differs.map_or_else(
            || "no row the other one lacks".to_owned(),
            |row| format!("{} times {row}", times(rows, row)),
        )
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

/// Compares every read of a worktree and of the main checkout with one whole build of the tree,
/// which both have after the same edit.
///
/// Each edit of `language` is made to the worktree, which is laid over the index of the
/// unedited main checkout, and to the main checkout. There the edits are made one after the
/// other, each taken back before the next, and each publication is built from the one before.
///
/// The edit in the middle is folded into a whole index as the background fold does: the
/// worktree, whose edit is taken back by then, is read over it, and the edit is taken back in
/// the main checkout before that lies over it, as an edit that lands while a fold runs.
///
/// The main checkout makes every edit up to the last one of `part`, and the ones of `part` are
/// compared. The last part also compares the checkout with every edit taken back.
fn compare(language: &Language, part: Part) -> TestResult {
    let files = tree_of(language);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let mut current = checkouts.whole_main()?;
    let base = current.workspace_index_handle();
    let (kept, fresh, mut queries) = (Searches::new()?, Searches::new()?, Queries::new());
    kept.publish(&current)?;
    let mut differing = Vec::new();
    let count = language.edits.len() + TEXT_EDITS.len();
    let own = part.compared(count, Some(language.edits.len() / 2));
    let every = language.edits.iter().chain(TEXT_EDITS).enumerate();
    for (position, (edit, edits)) in every.take(own.end) {
        let is_own = own.contains(&position);
        let over = if is_own {
            checkouts.edit(edits)?;
            Some((checkouts.overlay_on(Arc::clone(&base))?, checkouts.whole()?))
        } else {
            None
        };
        checkouts.edit_main(edits)?;
        current = checkouts.edited_main(&current)?;
        kept.apply(&current, edits)?;
        queries.learn(&current);
        if let Some((layered, whole)) = over {
            queries.learn(&layered);
            queries.learn(&whole);
            fresh.publish(&whole)?;
            let whole = every_answer(&whole, language.flow, &fresh, &queries)?;
            fresh.publish(&layered)?;
            let layered = every_answer(&layered, language.flow, &fresh, &queries)?;
            let edited = every_answer(&current, language.flow, &kept, &queries)?;
            let state = format!("a worktree with {edit}");
            differing.extend(differences(&state, &layered, &whole));
            let state = format!("main with {edit}");
            differing.extend(differences(&state, &edited, &whole));
            checkouts.restore(&files, edits)?;
        }

        let folded = if position == language.edits.len() / 2 {
            let folded = Arc::new(current.index().folded(&|| false)?);
            if is_own {
                differing.extend(compared(
                    (&format!("a worktree over main with {edit}"), language.flow),
                    (&checkouts.overlay_on(Arc::clone(&folded))?, None),
                    &checkouts.whole()?,
                    (&fresh, &mut queries),
                )?);
            }
            Some(folded)
        } else {
            None
        };
        checkouts.restore_main(&files, edits)?;
        current = checkouts.edited_main(&current)?;
        kept.apply(&current, edits)?;
        if let Some(folded) = folded {
            current = checkouts.rebased_main(&current, &folded)?;
            kept.apply(&current, &[])?;
        }
    }
    if part.is_last() {
        differing.extend(compared(
            ("every edit taken back", language.flow),
            (&current, Some(&kept)),
            &checkouts.whole_main()?,
            (&fresh, &mut queries),
        )?);
    }
    kept.close()?;
    fresh.close()?;
    assert_none_differ(&differing);
    Ok(())
}

/// Compares the searches of the store a main checkout and its worktree share, while the edits
/// of `language` are made to the worktree and then to the main checkout, and taken back in the
/// same order. Every publication is built from the one before and writes the paths that moved.
///
/// After each edit the checkout that made it is compared with a whole build of its tree, and
/// so is the other one, whose rows the write must leave alone. The other reads of the worktree
/// are compared as well, because its index too is built from edit to edit. The edit in the
/// middle is folded, and both checkouts go on over the fold.
///
/// Every edit up to the last one of `part` is made, and the ones of `part` are compared. The last
/// part also compares the main checkout with every edit taken back.
fn compare_shared(language: &Language, part: Part) -> TestResult {
    let count = language.edits.len() + TEXT_EDITS.len();
    let own = part.compared(count, Some(language.edits.len() / 2));
    let made = (0..own.end).collect();
    compare_shared_edits(language, (&made, &own), part.is_last(), Queries::new())
}

/// Makes the edits at the positions `made` as [`compare_shared`] describes, and compares the
/// ones of `own` among them. `queries` is what is searched beside the names these edits declare.
/// The tree after an edit is built whole once for both checkouts, and so is the unedited tree.
fn compare_shared_edits(
    language: &Language,
    (made, own): (&BTreeSet<usize>, &Range<usize>),
    is_last: bool,
    mut queries: Queries,
) -> TestResult {
    let files = tree_of(language);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let mut main = Followed::new(checkouts.whole_main()?)?;
    let over = main.current.workspace_index_handle();
    let mut worktree = Followed::new(checkouts.overlay_on(over)?)?;
    let mut unedited = Built::new(checkouts.whole()?, UNEDITED)?;
    let mut differing = Vec::new();
    let every = language.edits.iter().chain(TEXT_EDITS).enumerate();
    for (position, (edit, edits)) in every.filter(|(position, _)| made.contains(position)) {
        let is_own = own.contains(&position);
        checkouts.edit(edits)?;
        worktree.follow(checkouts.edited(&worktree.current)?, edits)?;
        let mut built = None;
        if is_own {
            let whole = checkouts.whole()?;
            let state = format!("a worktree with {edit}");
            differing.extend(differences(
                &state,
                &answers(&worktree.current, language.flow)?,
                &answers(&whole, language.flow)?,
            ));
            let whole = built.insert(Built::new(whole, BUILT)?);
            differing.extend(worktree.differences(&state, whole, &mut queries)?);
            let state = format!("main beside a worktree with {edit}");
            differing.extend(main.differences(&state, &mut unedited, &mut queries)?);
        } else {
            queries.learn(&worktree.current);
        }

        checkouts.edit_main(edits)?;
        main.follow(checkouts.edited_main(&main.current)?, edits)?;
        if let Some(whole) = &mut built {
            let state = format!("main with {edit}");
            differing.extend(main.differences(&state, whole, &mut queries)?);
        } else {
            queries.learn(&main.current);
        }
        let folded = if position == language.edits.len() / 2 {
            let folded = Arc::new(main.current.index().folded(&|| false)?);
            worktree.rebase(checkouts.rebased(&worktree.current, &folded)?)?;
            Some(folded)
        } else {
            None
        };

        checkouts.restore(&files, edits)?;
        worktree.follow(checkouts.edited(&worktree.current)?, edits)?;
        if is_own {
            let state = format!("a worktree beside main with {edit}");
            differing.extend(worktree.differences(&state, &mut unedited, &mut queries)?);
        }
        checkouts.restore_main(&files, edits)?;
        main.follow(checkouts.edited_main(&main.current)?, edits)?;
        if let Some(folded) = folded {
            main.rebase(checkouts.rebased_main(&main.current, &folded)?)?;
        }
    }
    if is_last {
        let state = "main with every edit taken back";
        differing.extend(main.differences(state, &mut unedited, &mut queries)?);
    }
    assert_none_differ(&differing);
    Ok(())
}

/// Asserts that each module of the Rust tree has an edge to the function its file declares.
/// Its declaration is a line of `src/lib.rs`, whichever layer holds the two files.
fn assert_modules_hold_their_functions(service: &ReadService, state: &str) -> TestResult {
    for (module, function) in [("plain", "plain"), ("area", "scale"), ("user", "user")] {
        let module = SymbolAddress::parse(&format!("rift://symbol/rust/beacon/{module}"))?;
        let function = format!("{}#{function}", module.as_str());
        let outgoing = edge_row(service, &module, TraversalDirection::Out)?;
        assert!(outgoing.contains(&function), "{state}: {outgoing}");
        let incoming = edge_row(
            service,
            &SymbolAddress::parse(&function)?,
            TraversalDirection::In,
        )?;
        assert!(
            incoming.contains("path=src/lib.rs"),
            "{state}: the source of the edge is the line that declares the module: {incoming}"
        );
    }
    Ok(())
}

#[test]
fn a_module_keeps_its_edges_when_its_file_or_another_is_edited() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("main", RUST.files)])?;
    let main = checkouts.main_index()?;
    assert_modules_hold_their_functions(
        &checkouts.overlay_on(Arc::clone(&main))?,
        "an untouched worktree",
    )?;
    let mut current = checkouts.whole_main()?;
    // The body of a module's file, then the file that declares every module.
    for (_, edits) in &RUST.edits[1..3] {
        checkouts.edit(edits)?;
        let worktree = checkouts.overlay_on(Arc::clone(&main))?;
        assert_modules_hold_their_functions(&worktree, "an edited worktree")?;
        checkouts.restore(RUST.files, edits)?;

        checkouts.edit_main(edits)?;
        current = checkouts.edited_main(&current)?;
        assert_modules_hold_their_functions(&current, "an edited main checkout")?;
        checkouts.restore_main(RUST.files, edits)?;
        current = checkouts.edited_main(&current)?;
        assert_modules_hold_their_functions(&current, "a main checkout with its edit taken back")?;
    }
    Ok(())
}

/// `language` with each Python file followed by comment lines, so that it is a large file.
/// Every tenth line is a statement, because the parser reads each run of comments again from
/// every line in it, and its number tells it from the others. The process keeps the texts until
/// it ends.
fn with_large_files(language: &Language) -> Language {
    const LINES: usize = 30_000;
    const RUN: usize = 10;
    let large = |path: &str, text: &'static str| -> &'static str {
        let is_python = std::path::Path::new(path)
            .extension()
            .is_some_and(|extension| extension == "py");
        if is_python {
            let comments = "# padding\n".repeat(RUN - 1);
            let runs = (0..LINES / RUN).map(|run| format!("{comments}pass #{run:04}\n"));
            format!("{text}{}", runs.collect::<Vec<_>>().concat()).leak()
        } else {
            text
        }
    };
    let files = language.files.iter();
    let files = files.map(|(path, text)| (*path, large(path, text)));
    let edits = language.edits.iter().map(|(name, edits)| {
        let edits = edits
            .iter()
            .map(|(path, text)| (*path, text.map(|text| large(path, text))));
        (*name, &*edits.collect::<Vec<Edit>>().leak())
    });
    Language {
        files: files.collect::<Vec<_>>().leak(),
        flow: language.flow,
        edits: edits.collect::<Vec<_>>().leak(),
    }
}

/// As [`compare_shared`], with large files. To make an edit takes long with them, so a part
/// does not make every edit before its own ones: only the one right before, whose rows must be
/// gone again when the first own edit is compared, and what [`compare_large_edits`] adds.
/// [`compare_shared_large_chain`] makes more of them.
fn compare_shared_large(language: &Language, part: Part) -> TestResult {
    let own = part.compared_evenly(language.edits.len() + TEXT_EDITS.len());
    let before = own.start.saturating_sub(1)..own.start;
    compare_large_edits(language, before, own, part.is_last())
}

/// Makes several edits of large files one after the other and compares the last one alone, for
/// what goes wrong only after more than one. The edit a part ends with is the first one of the
/// next part, so every two neighbouring edits follow each other in one part.
fn compare_shared_large_chain(language: &Language, part: Part) -> TestResult {
    let count = language.edits.len() + TEXT_EDITS.len();
    let before = part.compared_evenly(count - 1);
    let (last, next) = (before.end, before.end + 1);
    compare_large_edits(language, before, last..next, part.is_last())
}

/// Makes the edits of `before` and compares the ones of `own` after them, with large files. The
/// edit that is folded is made as well when it comes before `own`, because every later
/// publication lies over the fold. The names the edits left out declare are searched too.
fn compare_large_edits(
    language: &Language,
    before: Range<usize>,
    own: Range<usize>,
    is_last: bool,
) -> TestResult {
    let folded = Some(language.edits.len() / 2).filter(|at| *at < own.start);
    let made = before.chain(folded).chain(own.clone());
    let made = made.collect::<BTreeSet<_>>();
    let mut queries = Queries::new();
    if (0..own.start).any(|at| !made.contains(&at)) {
        // The names are those of the small files: the lines that make them large declare none.
        let files = tree_of(language);
        let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
        let every = language.edits.iter().chain(TEXT_EDITS).enumerate();
        for (_, (_, edits)) in every.take(own.start).filter(|(at, _)| !made.contains(at)) {
            checkouts.edit(edits)?;
            queries.learn(&checkouts.whole()?);
            checkouts.restore(&files, edits)?;
        }
    }
    let large = with_large_files(language);
    compare_shared_edits(&large, (&made, &own), is_last, queries)
}

/// Compares every read of a whole build of the worktree with one of the main checkout, after
/// each of `edits` is made to both. One whole build stands for the tree of both checkouts in
/// the comparisons here, so nothing it answers may come from the checkout it was built in.
fn compare_builds(language: &Language, edits: &[(&str, &[Edit])]) -> TestResult {
    let files = tree_of(language);
    let checkouts = LinkedWorktree::of(&[("main", files.as_slice())])?;
    let (fresh, mut queries) = (Searches::new()?, Queries::new());
    let mut differing = Vec::new();
    for (edit, edits) in edits {
        checkouts.edit(edits)?;
        checkouts.edit_main(edits)?;
        let (worktree, main) = (checkouts.whole()?, checkouts.whole_main()?);
        differing.extend(compared(
            (edit, language.flow),
            (&main, None),
            &worktree,
            (&fresh, &mut queries),
        )?);
        let mut worktree = Built::new(worktree, BUILT)?;
        let mut main = Built::new(main, BUILT)?;
        differing.extend(differences(
            edit,
            &[("search of the shared store", main.rows(&queries.0)?)],
            &[("search of the shared store", worktree.rows(&queries.0)?)],
        ));
        checkouts.restore(&files, edits)?;
        checkouts.restore_main(&files, edits)?;
    }
    fresh.close()?;
    assert_none_differ(&differing);
    Ok(())
}

/// [`compare_builds`] with the edits `part` has of `language`.
fn compare_every_build(language: &Language, part: Part) -> TestResult {
    let every = [language.edits, TEXT_EDITS].concat();
    compare_builds(language, &every[part.compared(every.len(), None)])
}

in_parts! {
    a_whole_build_answers_the_same_from_either_checkout_after_every_edit:
        compare_every_build(&RUST) in first second third fourth fifth;
    a_shared_store_follows_the_edits_of_rust_checkouts:
        compare_shared(&RUST) in first second third fourth fifth;
    a_shared_store_follows_rust_files_that_follow_an_edit:
        compare_shared(&RUST_FOLLOWERS) in first second third fourth fifth sixth seventh eighth
            ninth tenth;
    a_shared_store_follows_typescript_files_that_follow_an_edit:
        compare_shared(&TYPESCRIPT_FOLLOWERS) in first second third fourth fifth;
    a_shared_store_follows_python_files_that_follow_an_edit:
        compare_shared(&PYTHON_FOLLOWERS) in first second third fourth fifth;
    a_shared_store_follows_rows_that_read_alike:
        compare_shared(&PYTHON_LIKE_ROWS) in first second third fourth fifth;
    a_shared_store_follows_the_rows_of_large_files:
        compare_shared_large(&PYTHON_LIKE_ROWS) in first second third fourth fifth sixth seventh
            eighth ninth tenth eleventh twelfth thirteenth;
    a_shared_store_follows_several_edits_of_large_files:
        compare_shared_large_chain(&PYTHON_LIKE_ROWS) in first second third;
    a_shared_store_follows_the_edits_of_angular_checkouts:
        compare_shared(&ANGULAR) in first second third fourth;
    rust_checkouts_read_as_a_whole_build:
        compare(&RUST) in first second third fourth fifth sixth seventh;
    python_checkouts_read_as_a_whole_build:
        compare(&PYTHON) in first second third fourth fifth;
    python_checkouts_of_a_named_import_root_read_as_a_whole_build:
        compare(&PYTHON_ROOT) in first second third;
    typescript_checkouts_read_as_a_whole_build:
        compare(&TYPESCRIPT) in first second third fourth;
    angular_checkouts_read_as_a_whole_build:
        compare(&ANGULAR) in first second third fourth;
    rust_checkouts_whose_unchanged_files_follow_an_edit_read_as_a_whole_build:
        compare(&RUST_FOLLOWERS) in first second third fourth fifth sixth seventh eighth ninth;
    typescript_checkouts_whose_unchanged_files_follow_an_edit_read_as_a_whole_build:
        compare(&TYPESCRIPT_FOLLOWERS) in first second third fourth fifth;
    python_checkouts_whose_unchanged_files_follow_an_edit_read_as_a_whole_build:
        compare(&PYTHON_FOLLOWERS) in first second third fourth fifth;
    rust_checkouts_keep_the_names_of_a_moved_function:
        compare(&RUST_REEXPORTS) in first second third fourth;
    typescript_checkouts_keep_the_names_of_a_moved_function:
        compare(&TYPESCRIPT_REEXPORTS) in first second third fourth;
    python_checkouts_keep_the_names_of_a_moved_function:
        compare(&PYTHON_REEXPORTS) in first second third;
}

/// The first edit of these trees that changes a file. [`RUST`] is compared with every edit.
#[test]
fn a_whole_build_answers_the_same_from_either_checkout() -> TestResult {
    for language in [&TYPESCRIPT, &ANGULAR, &PYTHON, &PYTHON_ROOT] {
        compare_builds(language, &language.edits[1..2])?;
    }
    Ok(())
}

/// Asserts that the use of `unit` by every module that exports it is found from `unit`, over
/// any number of modules between them.
fn assert_exports_reach_the_function(service: &ReadService, state: &str) -> TestResult {
    let index = service.index();
    let mut function = None;
    for file in index.files() {
        for (position, symbol) in file.syntax().symbols().iter().enumerate() {
            if file.path().as_str() == "src/shape.ts" && symbol.name == "unit" {
                function = index.symbol_fqdn_at(file.path(), position)?;
            }
        }
    }
    let function = function.ok_or("the function has an address")?;
    let incoming = edge_row(service, &function, TraversalDirection::In)?;
    for exporter in [
        "one", "two", "three", "index", "named", "renamed", "ringA", "ringB",
    ] {
        assert!(
            incoming.contains(&format!("path=src/{exporter}.ts")),
            "{state}: {exporter} exports the function: {incoming}"
        );
    }
    Ok(())
}

#[test]
fn every_export_of_a_function_survives_an_edit_above_it() -> TestResult {
    let checkouts = LinkedWorktree::of(&[("main", TYPESCRIPT_REEXPORTS.files)])?;
    let main = checkouts.main_index()?;
    assert_exports_reach_the_function(
        &checkouts.overlay_on(Arc::clone(&main))?,
        "an untouched worktree",
    )?;
    let mut current = checkouts.whole_main()?;
    for (edit, edits) in TYPESCRIPT_REEXPORTS.edits {
        checkouts.edit(edits)?;
        let worktree = checkouts.overlay_on(Arc::clone(&main))?;
        assert_exports_reach_the_function(&worktree, edit)?;
        checkouts.restore(TYPESCRIPT_REEXPORTS.files, edits)?;

        checkouts.edit_main(edits)?;
        current = checkouts.edited_main(&current)?;
        assert_exports_reach_the_function(&current, edit)?;
        checkouts.restore_main(TYPESCRIPT_REEXPORTS.files, edits)?;
        current = checkouts.edited_main(&current)?;
        assert_exports_reach_the_function(&current, "an edit taken back")?;
    }
    Ok(())
}
