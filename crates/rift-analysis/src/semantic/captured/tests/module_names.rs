//! Edits of ECMAScript modules: the files that asked the edited one for a name the edit
//! reaches are resolved again, and no others.
//!
//! Every edit is published over the earlier tree and compared with a build without one, then
//! taken back and compared again.

mod stars;

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;

use super::{
    OverlaidProject, assert_a_chain_over_a_base_equals_cold_builds, assert_same_uses,
    project_with_metadata, sorted_uses, source_file, static_outputs,
};
use crate::{IndexedFile, PackageSource, WorkspaceSemantics};

/// A file with its new text; `None` takes it out.
type Edit = (&'static str, Option<&'static str>);

const PACKAGE: &str = r##"{"name":"app","imports":{"#shared":"./src/shared.ts"}}"##;

/// The path alias leads to the files below `src`.
const PATHS: &str = r#"{"compilerOptions":{"paths":{"~/*":["./src/*"]}}}"#;

/// The files of one tree, and those that edits replaced. An untouched file keeps its facts
/// from one publication to the next. The index holds its earlier publication, and so the facts
/// an edit is compared with, while it builds the next one.
struct Tree(BTreeMap<&'static str, IndexedFile>, Vec<IndexedFile>);

impl Tree {
    fn of(files: &[(&'static str, &'static str)]) -> Self {
        let files = files.iter();
        Self(
            files
                .map(|&(path, text)| (path, source_file(path, text)))
                .collect(),
            Vec::new(),
        )
    }

    fn edit(&mut self, (path, text): Edit) {
        self.1.extend(self.0.remove(path));
        if let Some(text) = text {
            self.0.insert(path, source_file(path, text));
        }
    }

    fn publish(&self, revision: u64, previous: Option<&WorkspaceSemantics>) -> WorkspaceSemantics {
        let paths = manifests();
        let files = self.0.values().collect::<Vec<_>>();
        let metadata = metadata(&paths);
        project_with_metadata(&files, &metadata, revision, previous)
    }

    /// Publishes the tree over `previous` and asserts that it equals a cold build.
    fn warm(&self, revision: u64, previous: &WorkspaceSemantics, step: &str) -> WorkspaceSemantics {
        let warm = self.publish(revision, Some(previous));
        assert_equal(&warm, &self.publish(revision, None), step);
        warm
    }

    /// The uses of this tree as an overlay over `held`, a project that holds the tree before
    /// the edit of the file at `path`.
    fn uses_over(&self, held: &WorkspaceSemantics, path: &str) -> Vec<String> {
        let paths = manifests();
        let files = self.0.values().collect::<Vec<_>>();
        let changed = BTreeSet::from([ProjectPath::new(path).expect("source path")]);
        OverlaidProject::build(&files, &metadata(&paths), 2, (held, None), &changed).uses(held)
    }

    /// How many files `view`, a publication of this tree, resolved again.
    fn resolved(&self, view: &WorkspaceSemantics) -> usize {
        let replay = view.static_resolution.replay.as_deref().expect("a record");
        self.0.len() - replay.reused
    }
}

fn manifests() -> [ProjectPath; 2] {
    ["package.json", "tsconfig.json"].map(|path| ProjectPath::new(path).expect("manifest path"))
}

fn metadata([package, compiler]: &[ProjectPath; 2]) -> [PackageSource<'_>; 2] {
    [
        PackageSource::new(package, PACKAGE),
        PackageSource::new(compiler, PATHS),
    ]
}

/// Asserts that a publication over an earlier one equals a build from nothing.
fn assert_equal(warm: &WorkspaceSemantics, cold: &WorkspaceSemantics, step: &str) {
    assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
    assert_eq!(static_outputs(warm), static_outputs(cold), "{step}");
    assert_same_uses(warm, cold);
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

/// A tree that edits start from and go back to, with its builds from nothing. Edits of one
/// tree share them.
struct Unedited {
    tree: Tree,
    first: WorkspaceSemantics,
    /// The build that a publication of the edit taken back equals.
    last: WorkspaceSemantics,
}

impl Unedited {
    fn of(files: &[(&'static str, &'static str)]) -> Self {
        let tree = Tree::of(files);
        let first = tree.publish(1, None);
        let last = tree.publish(3, None);
        Self { tree, first, last }
    }

    /// Publishes one edit, in the tree itself and in an overlay, and takes it back. `reader`
    /// is another file that has to state other uses while the edit holds.
    fn assert_edit(&self, edit: Edit, reader: Option<&str>) {
        let (path, _) = edit;
        let step = format!("{path}: {:?}", edit.1);
        let first = &self.first;
        let mut tree = Tree(self.tree.0.clone(), Vec::new());
        let before = tree.0.get(path).map(|file| file.source().to_owned());
        tree.edit(edit);
        let overlaid = tree.uses_over(first, path);
        let edited = tree.publish(2, Some(first));
        let cold = tree.publish(2, None);
        assert_eq!(overlaid, sorted_uses(cold.static_uses()), "{step}");
        assert_equal(&edited, &cold, &step);
        if let Some(reader) = reader {
            assert_ne!(used_by(first, reader), used_by(&edited, reader), "{step}");
        }
        tree.edit((path, before.map(|text| &*text.leak())));
        let back = tree.publish(3, Some(&edited));
        assert_equal(&back, &self.last, &step);
        assert_eq!(static_outputs(first), static_outputs(&back), "{step}");
    }
}

/// Publishes one edit of `tree` and takes it back, as [`Unedited::assert_edit`] does.
fn assert_edit(tree: &[(&'static str, &'static str)], edit: Edit, reader: Option<&str>) {
    Unedited::of(tree).assert_edit(edit, reader);
}

/// The text of the blocks that `held` names, in their order.
fn module(blocks: &[&str], held: &[bool]) -> &'static str {
    let blocks = blocks.iter().zip(held).filter(|(_, held)| **held);
    let text = blocks.map(|(block, _)| *block).collect::<String>();
    text.leak()
}

/// Every block leaves the file at `path` and comes back, beside all the others and alone.
fn assert_each_block(path: &'static str, blocks: &[&str], around: &[(&'static str, &'static str)]) {
    for others in [true, false] {
        let mut tree = around.to_vec();
        tree.push((path, module(blocks, &vec![others; blocks.len()])));
        let unedited = Unedited::of(&tree);
        for at in 0..blocks.len() {
            let mut held = vec![others; blocks.len()];
            held[at] = !others;
            unedited.assert_edit((path, Some(module(blocks, &held))), None);
        }
    }
}

const BASE: &str = "export function base() { return { size: 1 }; }\n\
    export interface Kind { size: number; part: Leaf }\nexport class Leaf { leaf() {} }\n";
const OTHERS: &str = "export function late() {}\nexport function fresh() {}\n\
    export class Store { read() {} }\nexport interface Added { one: number }\n";
const COMMON: &str = "function run() { return 1; }\nmodule.exports = { run };\n";

/// The parts of `src/shared.ts`, in the order they are written.
const SHARED_BLOCKS: &[&str] = &[
    "import { base, Kind, Leaf } from './base';\n",
    "import helper = require('../lib/common');\n",
    "import * as others from './others';\n",
    "import type { Kind as Only } from './base';\n",
    "export * from './others';\n",
    "export * as space from './others';\n",
    "export { late as renamed, fresh } from './others';\n",
    "export type { Kind } from './base';\n",
    "export function early(value: string): Kind;\n",
    "export function early(value?: string): Kind { return base(); }\n",
    "export interface Shape { size: number }\n",
    "export interface Shape { part: Store; run(): Store }\n",
    "export class Store {\n  part = new Inner();\n  read(): Shape { return early(); }\n}\n",
    "class Inner { leaf() {} }\n",
    "export namespace Store { export function open() {} }\n",
    "export class Wide extends Store { more() { return this.read(); } }\n",
    "export const alias = Store;\n",
    "export const api = { run() { return early(); }, early, inner: { run() {} } };\n",
    "export function made() { return { run() {}, early }; }\n",
    "const local = () => 1;\nexport { local as shown };\n",
    "export default Store;\n",
    "export enum Mode { One, Two }\n",
    "declare global { interface Window { shown: Store } }\n",
    "declare module './others' { interface Added { two: Store } }\n",
    "function install(value: () => void) { const Alias = Inner; Alias.prototype.leaf = value; }\n",
    "Store.prototype.read = function () { return null; };\n",
    "export type Plain = Shape['part'];\n",
    "function written() { let inner = 1; inner = 2; return inner; }\n",
    "early = made;\n",
    "// A comment outside every body.\n",
    "export function View(props: Shape) { return props.part.read(); }\n",
    "export = Store;\n",
];

const AROUND: &[(&str, &str)] = &[
    ("lib/common.js", COMMON),
    (
        "src/again.ts",
        "export * from './shared';\nexport { early as again, default as whole } from './shared';\n",
    ),
    (
        "src/aliased.ts",
        "import { early, Store } from '#shared';\n\
         export function run() { early(); new Store().read(); }\n",
    ),
    (
        "src/augments.ts",
        "import { Store } from './shared';\n\
         declare module './shared' { interface Shape { more: Store } }\n\
         export function use(shape: import('./shared').Shape) { shape.more.read(); }\n",
    ),
    ("src/base.ts", BASE),
    (
        "src/far.ts",
        "import Whole, { again, fresh, late, whole } from './again';\n\
         export function run() { again(); fresh(); late(); new whole().read(); new Whole(); }\n",
    ),
    ("src/others.ts", OTHERS),
    (
        "src/space.ts",
        "import * as shared from './shared';\nexport function run() {\n  shared.early();\n  \
         shared.api.run();\n  shared.api.inner.run();\n  new shared.Store().part.leaf();\n  \
         shared.space.late();\n  shared.made().run();\n}\n",
    ),
    (
        "src/types.ts",
        "import type { Kind, Mode, Plain, Shape } from './shared';\n\
         export function run(shape: Shape, plain: Plain, kind: Kind, mode: Mode) {\n  \
         shape.part.read();\n  shape.run().part.leaf();\n  plain.read();\n  kind.part.leaf();\n}\n",
    ),
    (
        "src/use.ts",
        "import Whole, { alias, api, early, fresh, renamed, shown, Store, Wide } from './shared';\n\
         export class Own extends Wide { run() { this.read(); this.more(); } }\n\
         export function run() {\n  early();\n  fresh();\n  renamed();\n  shown();\n  \
         api.early();\n  \
         new alias().read();\n  new Whole().read();\n  new Own().read();\n  Store.open();\n}\n",
    ),
    (
        "src/view.tsx",
        "import { Store, View } from './shared';\n\
         export function Page() { return <View part={new Store()} size={1} />; }\n",
    ),
];

#[test]
fn each_part_of_a_module_reaches_its_importers() {
    assert_each_block("src/shared.ts", SHARED_BLOCKS, AROUND);
}

/// The parts of `lib/common.js`. What a `CommonJS` file exports is one value, which any write
/// can change, so each of these runs every reader of the file.
const COMMON_BLOCKS: &[&str] = &[
    "const base = require('./base');\n",
    "function run() { return 1; }\n",
    "class Store { read() { return run(); } }\n",
    "module.exports = { run, Store };\n",
    "module.exports.late = run;\n",
    "exports.early = function () { return run(); };\n",
    "module.exports = Store;\n",
    "if (process.env.A) {\n  module.exports = require('./base');\n}\n",
    "Object.assign(exports, { run });\n",
    "Store.prototype.read = run;\n",
    "/** @typedef {Store} Held */\n",
    "exports.held = new Store();\n",
    "const held = module;\nheld.exports.extra = run;\n",
    "module.exports = require('./base');\n",
];

#[test]
fn each_part_of_a_commonjs_file_reaches_its_importers() {
    assert_each_block(
        "lib/common.js",
        COMMON_BLOCKS,
        &[
            (
                "lib/base.js",
                "function early() {}\nmodule.exports = { early, late() {} };\n",
            ),
            (
                "lib/through.js",
                "module.exports = require('./common');\nmodule.exports.own = 1;\n",
            ),
            (
                "lib/use.js",
                "const common = require('./common');\nconst { early, run } = require('./common');\n\
                 const { late } = require('./through');\n\
                 function use() {\n  common.run();\n  early();\n  run();\n  late();\n  \
                 new common.Store().read();\n  common.held.read();\n}\nuse();\n",
            ),
            (
                "src/use.mjs",
                "import common, { early, late, run } from '../lib/common.js';\n\
                 export function use() { common.run(); early(); late(); run(); }\n",
            ),
            (
                "src/use.ts",
                "import common = require('../lib/common');\n\
                 export function use() { common.run(); common.late(); }\n",
            ),
        ],
    );
}

/// A module that many files import, a half of them through `src/barrel.ts`.
const WIDE: &str = "import { base } from './base';\n\
    export function early() { return 1; }\n\
    export interface Shape { size: number }\n\
    export class Store { read() { return early(); } }\n\
    export function late(value: number) { return value; }\n\
    export default early;\n";

#[test]
fn an_edit_of_a_widely_imported_module_runs_the_importers_of_the_touched_names() {
    const IMPORTERS: usize = 40;
    let mut files = vec![
        ("src/barrel.ts", "export * from './shared';\n"),
        ("src/base.ts", BASE),
        ("src/shared.ts", WIDE),
    ];
    for number in 0..IMPORTERS {
        let name = if number % 2 == 0 { "early" } else { "late" };
        let from = if number % 4 < 2 { "shared" } else { "barrel" };
        let text = format!(
            "import {{ {name} }} from './{from}';\nexport function use{number}() {{ {name}(1); }}\n"
        );
        let path = format!("src/use{number:02}.ts");
        files.push((&*path.leak(), &*text.leak()));
    }
    // The aliases of `src/barrel.ts` hold the places of the declarations, so it follows each
    // edit that moves them.
    let half = IMPORTERS / 2 + 2;
    let mut tree = Tree::of(&files);
    let first = tree.publish(1, None);
    let mut previous = tree.warm(2, &first, "no edit");
    assert_eq!(tree.resolved(&previous), 0);
    let mut revision = 2;
    for (old, new, resolved_max) in [
        // A local name of `early` is no member of it.
        ("return 1;", "const one = 1; return one;", 2),
        ("return 1;", "const { one } = base(); return 1;", 2),
        ("return 1;", "const one = (all: Shape) => 1; return one;", 2),
        ("return 1;", "return 1 + 1;", 2),
        // A new name in front, which moves all the others.
        (
            "export function early",
            "export function fresh() {}\nexport function early",
            2,
        ),
        ("import { base }", "// A comment.\nimport { base, Kind }", 2),
        ("size: number", "size: string", 2),
        ("default early", "default late", 2),
        ("read() {", "read(all = 1) {", 2),
        ("value: number", "value: string", half),
        ("early() {", "early(value?: number) {", half),
        ("function late", "function later", half),
    ] {
        assert_eq!(WIDE.matches(old).count(), 1, "{old}");
        let edited = &*WIDE.replacen(old, new, 1).leak();
        for text in [edited, WIDE] {
            tree.edit(("src/shared.ts", Some(text)));
            revision += 1;
            previous = tree.warm(revision, &previous, new);
            let resolved = tree.resolved(&previous);
            assert!(resolved <= resolved_max, "{new}: {resolved} files");
        }
    }
    assert_eq!(static_outputs(&first), static_outputs(&previous));
}

/// Another file states other uses after each of these edits, though it is not edited.
#[test]
fn an_edit_of_a_name_reaches_the_files_that_asked_for_it() {
    const USER: &str = "import { fresh } from './shared';\nexport function use() { fresh(); }\n";
    const READER: &str = "import { make } from './shared';\n\
        export function use() { make().leaf(); }\n";
    const CHILD: &str = "import { Child } from './shared';\n\
        export function use() { new Child().run(); }\n";
    const WHOLE: &str = "import whole from './shared';\nexport function use() { whole(); }\n";
    const CLASSES: &str = "export class Leaf { leaf() {} }\nexport class Other { leaf() {} }\n\
        export class Base { run() {} }\nexport class Child extends Base {}\n";
    let two = |rest: &str| &*format!("{CLASSES}{rest}").leak();
    let one = "export function one() {}\nexport function other() {}\n";
    for (user, before, after) in [
        (
            USER,
            one,
            "export function one() {}\nexport function fresh() {}\n",
        ),
        (USER, "export function fresh() {}\n", one),
        (
            USER,
            one,
            "export function one() {}\nexport { one as fresh };\n",
        ),
        (USER, one, "export * from './more';\n"),
        (
            USER,
            "export * from './more';\n",
            "export function fresh() {}\nexport * from './more';\n",
        ),
        (
            WHOLE,
            "function a() {}\nfunction b() {}\nexport default a;\n",
            "function a() {}\nfunction b() {}\nexport default b;\n",
        ),
        (
            READER,
            two("export function make(): Leaf { return new Leaf(); }\n"),
            two("export function make(): Other { return new Other(); }\n"),
        ),
        (
            CHILD,
            two(""),
            &*two("").replacen("Base {}", "Base { run() {} }", 1).leak(),
        ),
        (
            CHILD,
            two(""),
            &*two("").replacen("extends Base ", "", 1).leak(),
        ),
    ] {
        let tree = [
            ("src/more.ts", "export function fresh() {}\n"),
            ("src/shared.ts", before),
            ("src/use.ts", user),
        ];
        assert_edit(&tree, ("src/shared.ts", Some(after)), Some("src/use.ts"));
    }
}

/// A name that comes and goes at the end of a chain of modules, and a file that comes to
/// stand in front of another.
#[test]
fn an_edit_behind_a_chain_of_modules_equals_a_cold_build() {
    let tree = [
        ("src/first.ts", "export * from './second';\n"),
        (
            "src/second.ts",
            "export { leaf, twig as named } from './third';\n",
        ),
        (
            "src/third.ts",
            "export function leaf() {}\nexport function twig() {}\n",
        ),
        (
            "src/tools.js",
            "export function tool() {}\nexport function other() {}\n",
        ),
        (
            "src/use.ts",
            "import { leaf, named } from './first';\nimport { other, tool } from './tools';\n\
             export function use() { leaf(); named(); other(); tool(); }\n",
        ),
        (
            "src/plain.js",
            "import { other, tool } from './tools';\nexport function use() { other(); tool(); }\n",
        ),
    ];
    let edits: [(Edit, Option<&str>); 9] = [
        (
            ("src/third.ts", Some("export function root() {}\n")),
            Some("src/use.ts"),
        ),
        (("src/third.ts", None), Some("src/use.ts")),
        (
            ("src/second.ts", Some("export function leaf() {}\n")),
            Some("src/use.ts"),
        ),
        // A circle of two modules.
        (
            ("src/second.ts", Some("export * from './first';\n")),
            Some("src/use.ts"),
        ),
        (
            ("src/first.ts", Some("export { leaf } from './third';\n")),
            Some("src/use.ts"),
        ),
        (
            ("src/second/index.ts", Some("export function leaf() {}\n")),
            None,
        ),
        (
            (
                "src/tools.d.ts",
                Some("export declare function tool(): void;\n"),
            ),
            None,
        ),
        (("src/tools.ts", Some("export function tool() {}\n")), None),
        (
            ("src/tools.js", Some("export function tool(value) {}\n")),
            None,
        ),
    ];
    for (edit, reader) in edits {
        assert_edit(&tree, edit, reader);
    }
}

/// Members that code of the module writes, by a name that leads to a class of it, and a
/// value written anywhere under the name of a member.
#[test]
fn a_write_reaches_what_its_names_lead_to() {
    const STORE: &str = "export class Store { run() {} }\nexport class Other { run() {} }\n\
        const Alias = Other;\n\
        export function install(value: () => void) {\n  Alias.run = value;\n}\n\
        export const tools = { inner: { run() {} } };\n\
        export function late() { let other = 1; other = 2; return other; }\n";
    let users = [
        (
            "src/tools.ts",
            "import { tools } from './shared';\nexport function use() { tools.inner.run(); }\n",
        ),
        (
            "src/use.ts",
            "import { Other, Store } from './shared';\n\
             export function use() { new Store().run(); new Other().run(); }\n",
        ),
    ];
    for (path, types) in [("src/shared.ts", ": () => void"), ("src/shared.js", "")] {
        for (old, new) in [
            ("Alias = Other", "Alias = Store"),
            ("Alias.run = value", "value"),
            ("Alias.run = value", "Object.assign(Store, { run: value })"),
            (
                "other = 1; other = 2; return other",
                "inner = 1; inner = 2; return inner",
            ),
        ] {
            let source = &*STORE.replace(": () => void", types).leak();
            assert_eq!(source.matches(old).count(), 1, "{old}");
            let mut tree = users.to_vec();
            tree.push((path, source));
            assert_edit(
                &tree,
                (path, Some(source.replacen(old, new, 1).leak())),
                None,
            );
        }
    }
}

/// An edit in a body whose reader is another file: the class behind the receiver of a
/// member write, and the syntax tree of a file whose function a returned object holds.
#[test]
fn a_body_edit_that_another_file_reads_resolves_that_file_again() {
    const STORE: &str = "export class Store { run() {} }\nclass Other { run() {} }\n\
        export function install(value: () => void) {\n  const Alias = Other;\n  \
        Alias.run = value;\n}\n";
    const USER: (&str, &str) = (
        "src/user.ts",
        "import { Store } from './shared';\nexport function use() { new Store().run(); }\n",
    );
    const LEAF: &str = "export function run() {}\n\
        export function other(text) {\n  return text;\n}\n";
    const MAKER: &str = "import { run } from './leaf.js';\n\
        export function make() {\n  const api = { run };\n  return api;\n}\n";
    const CALLER: (&str, &str) = (
        "src/caller.js",
        "import { make } from './maker.js';\n\
         export function use() {\n  const api = make();\n  api.run();\n}\n",
    );
    for (path, source, old, new, others) in [
        (
            "src/shared.ts",
            STORE,
            "Alias = Other",
            "Alias = Store",
            vec![USER],
        ),
        (
            "src/leaf.js",
            LEAF,
            "return text",
            "return (0, eval)(text)",
            vec![CALLER, ("src/maker.js", MAKER)],
        ),
        // The tree of a TypeScript file is read as JavaScript, which has no `!` there.
        (
            "src/leaf.ts",
            LEAF,
            "return text",
            "return text!",
            vec![CALLER, ("src/maker.js", MAKER)],
        ),
        (
            "src/maker.js",
            MAKER,
            "return api",
            "run(api); return api",
            vec![CALLER, ("src/leaf.js", LEAF)],
        ),
        // Outside the bodies, where the names the caller asked for stay as they are.
        (
            "src/leaf.js",
            LEAF,
            "export function other",
            "eval('');\nexport function other",
            vec![CALLER, ("src/maker.js", MAKER)],
        ),
    ] {
        let mut tree = others;
        tree.push((path, source));
        let edited = source.replacen(old, new, 1).leak();
        assert_edit(&tree, (path, Some(edited)), None);
    }
}

/// Whoever asks for a member of a function gets none of its local names, whether they stand
/// there or come, and gets a member that is assigned beside one.
#[test]
fn a_local_name_of_a_function_is_no_member_of_it() {
    const SHARED: &str = "export function make() {\n  return 1;\n}\n\
        export function Old() {\n  this.size = 1;\n}\n\
        export const api = {\n  run: () => {\n    return 2;\n  },\n};\n\
        export const spread = { ...wrap(() => {\n  return 3;\n}) };\n";
    const USERS: &[(&str, &str)] = &[
        (
            "src/use.js",
            "import { api, make, Old, spread } from './shared.js';\nconst old = new Old();\n\
             class Late extends Old { run() { this.one(); } }\n\
             export function use() {\n  make.one();\n  old.one();\n  new Old().one();\n  \
             api.one();\n  new Late().one();\n  spread.one();\n}\n",
        ),
        (
            "src/early.js",
            "import * as shared from './shared.js';\n\
             export function early() { shared.make.one(); shared.spread.one(); }\n",
        ),
    ];
    for old in ["return 1;", "this.size = 1;", "return 2;", "return 3;"] {
        let edited = SHARED.replacen(old, &format!("const one = () => 1;\n  {old}"), 1);
        assert_ne!(edited, SHARED, "{old}");
        let edited = &*edited.leak();
        let mut tree = USERS.to_vec();
        tree.push(("src/shared.js", SHARED));
        assert_edit(&tree, ("src/shared.js", Some(edited)), None);
        let before = Tree::of(&tree).publish(1, None);
        tree.pop();
        tree.push(("src/shared.js", edited));
        let after = Tree::of(&tree).publish(1, None);
        for (user, _) in USERS {
            assert_eq!(used_by(&before, user), used_by(&after, user), "{old}");
        }
        // The member comes beside the local name.
        for member in ["make.one", "Old.prototype.one", "api.one", "spread.one"] {
            let assigned = format!("{edited}{member} = function () {{}};\n");
            assert_edit(&tree, ("src/shared.js", Some(assigned.leak())), None);
        }
    }
}

/// A call has the class that every `return` of the function constructs, so an edit of a
/// `return` reaches the files that call it.
#[test]
fn an_edited_return_reaches_the_callers_of_its_function() {
    const MADE: &str = "export class One { go() {} }\nexport class Two { go() {} }\n\
        export function make() { return new One(); }\n";
    const USE: &str = "import { make } from './made';\n\
        export function use() { const held = make(); held.go(); make().go(); }\n";
    let tree = [("src/made.ts", MADE), ("src/use.ts", USE)];
    for (new, reaches) in [
        ("return new Two();", true),
        ("if (use) return 1; return new One();", true),
        ("return other();", true),
        ("other(); return new One();", false),
    ] {
        let edited = &*MADE.replace("return new One();", new).leak();
        let reader = reaches.then_some("src/use.ts");
        assert_edit(&tree, ("src/made.ts", Some(edited)), reader);
    }
}

/// An edit of a function reaches the files that read a member of what `new` gives, also
/// where it changes a call that a literal goes to.
#[test]
fn an_edited_body_reaches_what_is_constructed() {
    const LIB: &str = "export function f() { later({ go() {} }); }\n";
    const USE: &str = "import { f } from './lib';\nexport function use() { new f().go(); }\n";
    let tree = [("src/lib.js", LIB), ("src/use.js", USE)];
    for new in [
        "later(this, { go() {} });",
        "const later = (from) => Object.assign(this, from); later({ go() {} });",
        "return { go() {} };",
    ] {
        let edited = &*LIB.replace("later({ go() {} });", new).leak();
        assert_edit(&tree, ("src/lib.js", Some(edited)), Some("src/use.js"));
    }
}

/// A literal has the members written in it, and none of what stands in their values: a local
/// name of a function there, or a member of another literal.
#[test]
fn a_literal_has_no_member_that_stands_in_a_value() {
    const OWN: &str = "export const own = {\n  VALUE,\n  call() { this.one(); },\n};\n";
    const MADE: &str = "function made() {\n  return {\n    VALUE,\n  };\n}\n\
        export function use() { const held = made(); held.one(); }\n";
    for text in [OWN, MADE] {
        for value in [
            "run: () => { const NAME = () => 1; return 2; }",
            "inner: { NAME: () => 1 }",
            "...wrap(() => { const NAME = () => 1; return {}; })",
        ] {
            let used = |name: &str, member: &str| {
                let value = format!("{member}{}", value.replace("NAME", name));
                let text = &*text.replace("VALUE", &value).leak();
                let view = Tree::of(&[("src/own.js", text)]).publish(1, None);
                used_by(&view, "src/own.js")
            };
            let without = used("two", "");
            assert_eq!(used("one", ""), without, "{text}: {value}");
            // A spread behind the member could replace it.
            if !value.starts_with("...") {
                assert_ne!(used("two", "one() {}, "), without, "{text}: {value}");
            }
        }
    }
}

/// `api.one = value` writes a member of the literal that `api` holds, wherever it stands
/// outside a method. So does a write through `self` in a function of the literal after
/// `const self = api`. A write through another name, or through another `api`, writes none.
#[test]
fn a_literal_has_the_members_written_through_its_name() {
    const WRITE: &str = "api.one = () => 1;";
    const ARROW: &str = "const other = {};\nexport const api = {\n  \
        init: () => { HERE },\n  run() { this.one(); },\n};\n";
    const METHOD: &str = "export const api = {\n  \
        init() { HERE },\n  run() { this.one(); },\n};\n";
    const BESIDE: &str = "export const api = {\n  run() { this.one(); },\n};\nHERE\n";
    const LATER: &str = "export let api;\napi = {\n  \
        init: () => { HERE },\n  run() { this.one(); },\n};\n";
    const INNER: &str = "export const api = {\n  part: {\n    \
        init: () => { HERE },\n    run() { this.one(); },\n  },\n};\n";
    const PARAMETER: &str = "export const api = {\n  \
        init: (api) => { HERE },\n  run() { this.one(); },\n};\n";
    // A write in a method does not hide the one in an arrow function.
    const BOTH: &str = "export const api = {\n  \
        init: () => { HERE },\n  reset() { api.one = () => 2; },\n  run() { this.one(); },\n};\n";
    let resolved = |text: &str| {
        let view = Tree::of(&[("src/own.js", &*text.to_owned().leak())]).publish(1, None);
        let uses = view.static_occurrences();
        uses.filter(|used| used.binding.unit().key().as_str() == "src/own.js")
            .filter(|used| used.target_binding.is_some())
            .count()
    };
    for (text, write, is_member) in [
        (ARROW, WRITE, true),
        (BOTH, WRITE, true),
        (BESIDE, WRITE, true),
        (LATER, WRITE, true),
        (INNER, WRITE, false),
        (PARAMETER, WRITE, false),
        (ARROW, "other.one = () => 1;", false),
        (ARROW, "const api = {}; api.one = () => 1;", false),
        (LATER, "const api = {}; api.one = () => 1;", false),
        (ARROW, "const self = api; self.one = () => 1;", true),
        (LATER, "const self = api; self.one = () => 1;", true),
        (ARROW, "const self = other; self.one = () => 1;", false),
        (
            ARROW,
            "const self = {}; self.one = () => 1; later(() => { const self = 1; });",
            false,
        ),
        (
            ARROW,
            "const self = api; self.one = () => 1; later(() => { const self = 1; });",
            true,
        ),
        (ARROW, "let self = api; self.one = () => 1;", false),
        (ARROW, "const self = api.part; self.one = () => 1;", false),
        (
            ARROW,
            "const first = api, self = first; self.one = () => 1;",
            false,
        ),
        (
            ARROW,
            "{ const api = {}; const self = api; self.one = () => 1; }",
            false,
        ),
    ] {
        let text = text.replace("HERE", write);
        let (asked, unknown) = (
            resolved(&text),
            resolved(&text.replace("this.one", "this.two")),
        );
        assert_eq!(asked > unknown, is_member, "{text}");
    }
    let user = "import { api } from './own.js';\nexport function use() { api.run(); api.one(); }\n";
    for text in [ARROW, METHOD, BESIDE, LATER, INNER, PARAMETER] {
        // The write comes and goes, gets another target, and is hidden by another `api`.
        for (old, new) in [
            ("", WRITE),
            ("other.one = () => 1;", WRITE),
            (WRITE, "const api = {}; api.one = () => 1;"),
            ("", "const self = api; self.one = () => 1;"),
            (
                "const self = other; self.one = () => 1;",
                "const self = api; self.one = () => 1;",
            ),
            (
                "const self = {}; self.one = () => 1;",
                "const self = api; self.one = () => 1;",
            ),
            (
                "let self = api; self.one = () => 1;",
                "const self = api; self.one = () => 1;",
            ),
        ] {
            // A second `api` beside the first is no valid program.
            if text == BESIDE && new.starts_with("const api") {
                continue;
            }
            let text = |write: &str| &*text.replace("HERE", write).leak();
            let tree = [("src/own.js", text(old)), ("src/use.js", user)];
            assert_edit(&tree, ("src/own.js", Some(text(new))), None);
        }
    }
}

/// A function that is called at once runs before the names behind it are bound.
#[test]
fn a_function_that_comes_to_be_called_at_once_equals_a_cold_build() {
    const SHARED: &str = "export function Board() {\n  \
        later({ go() { return { run }; } });\n  const run = () => 1;\n}\n";
    let tree = [
        ("src/shared.js", SHARED),
        (
            "src/use.js",
            "import { Board } from './shared.js';\nexport function use() {\n  \
             const board = new Board();\n  const held = board.go();\n  held.run();\n}\n",
        ),
    ];
    let edited = SHARED.replacen("} });", "} }).now();", 1);
    assert_ne!(edited, SHARED);
    assert_edit(&tree, ("src/shared.js", Some(edited.leak())), None);
}

/// Whether `self` is a second name of `held` is read from the text in front of it, and the
/// caller of `make` follows the member written through it.
#[test]
fn a_comment_before_a_second_name_reaches_the_importers() {
    const SHARED: &str = "let held;\nexport function make() {\n  return {\n    \
        init: () => { const first = 1, self = held; self.one = () => first; },\n  };\n}\n\
        held = make();\n";
    const USER: &str = "import { make } from './shared.js';\n\
        export function use() {\n  const board = make();\n  board.one();\n}\n";
    let tree = [("src/shared.js", SHARED), ("src/use.js", USER)];
    let edited = SHARED.replacen(", self", ", /* The board. */ self", 1);
    assert_ne!(edited, SHARED);
    let edit = ("src/shared.js", Some(&*edited.leak()));
    assert_edit(&tree, edit, Some("src/use.js"));
}

/// A file that imports through `paths` of a `tsconfig.json`, beside one that names the file.
#[test]
fn a_renamed_export_behind_a_path_alias_equals_a_cold_build() {
    let user = |from: &str| {
        let text = format!(
            "import {{ early, fresh }} from '{from}';\nexport function use() {{ early(); fresh(); }}\n"
        );
        &*text.leak()
    };
    let tree = [
        ("src/aliased.ts", user("~/shared")),
        ("src/shared.ts", WIDE),
        ("src/use.ts", user("./shared")),
    ];
    let renamed = WIDE.replace("early", "fresh");
    let edit = ("src/shared.ts", Some(&*renamed.leak()));
    assert_edit(&tree, edit, Some("src/use.ts"));
    // The declaration keeps its name, so the file states uses of the same one.
    let renamed = WIDE.replacen(
        "export function early",
        "export { early as fresh };\nfunction early",
        1,
    );
    assert_edit(&tree, ("src/shared.ts", Some(renamed.leak())), None);
}

/// What a function that runs at once writes to `exports` depends on its local names.
#[test]
fn an_edit_of_a_local_name_that_is_exported_equals_a_cold_build() {
    const PICKED: &str = "/** @returns {Function} */\nfunction pick() { return () => 1; }\n\
        function many() { return 1; }\n\
        (function () {\n  const run = pick();\n  exports.run = run;\n})();\n";
    const KEYED: &str = "function run() {}\n\
        (function () {\n  const key = Symbol(\"a\");\n  exports[key] = 1;\n  \
        exports.run = run;\n})();\n";
    for (source, old, new) in [
        (PICKED, "run = pick()", "run = many()"),
        (KEYED, "Symbol(", "String("),
        (KEYED, "const key", "let key"),
    ] {
        assert_eq!(source.matches(old).count(), 1, "{old}");
        let tree = [
            ("lib/pick.js", source),
            (
                "lib/use.js",
                "const lib = require('./pick');\nfunction go() { return lib.run(); }\n\
                 exports.go = go;\n",
            ),
        ];
        let edited = &*source.replacen(old, new, 1).leak();
        assert_edit(&tree, ("lib/pick.js", Some(edited)), None);
    }
}

/// A declaration in a function without a name has the qualified name of one at the top, and
/// a lookup counts both.
#[test]
fn a_name_in_a_function_without_a_name_reaches_those_who_asked_for_it() {
    const TYPES: &str = "export interface Shape { options: { run: (value: Leaf) => void } }\n\
        export class Leaf { leaf() {} }\n";
    const WRAPPED: &str = "export default wrap(() => 1);\n";
    const INNER: &str = "export default wrap(() => { const Shape = 1; return Shape; });\n";
    const USER: &str = "import type { Shape } from './types';\ndeclare const any: unknown;\n\
        (any as Shape).options = { run: (value) => { value.leaf(); } };\n";
    for (before, after) in [
        ([TYPES, WRAPPED].concat(), [TYPES, INNER].concat()),
        ([WRAPPED, TYPES].concat(), [INNER, TYPES].concat()),
    ] {
        let tree = [("src/types.ts", &*before.leak()), ("src/use.ts", USER)];
        assert_edit(&tree, ("src/types.ts", Some(after.leak())), None);
    }
}

/// Edits of several modules at once over a base that moves now and then.
#[test]
fn a_chain_of_module_name_edits_over_a_base_equals_a_cold_build_at_every_step() {
    const FILES: &[(&str, &[Option<&str>])] = &[
        (
            "lib/common.js",
            &[Some(COMMON), Some("exports.run = function () {};\n"), None],
        ),
        (
            "src/again.ts",
            &[
                Some("export * from './shared';\nexport { early as again } from './shared';\n"),
                Some("export * from './shared';\nexport * from './others';\n"),
                Some(
                    "import { early } from './shared';\nexport { early as again };\n\
                     export default early;\n",
                ),
            ],
        ),
        (
            "src/base.ts",
            &[
                Some(BASE),
                Some(
                    "export function base() { return { size: 2 }; }\n\
                     export class Leaf { leaf() {} }\n",
                ),
            ],
        ),
        (
            "src/others.ts",
            &[
                Some(OTHERS),
                Some("export function late() {}\nexport class Store { read() {} open() {} }\n"),
                None,
            ],
        ),
        (
            "src/shared.ts",
            &[
                Some(WIDE),
                Some(
                    "export function early() { return 2; }\n\
                     export class Store { read() { return early(); } }\n",
                ),
                Some("export { late as early } from './others';\nexport * from './others';\n"),
                Some(
                    "import { Leaf } from './base';\n\
                  export class Store extends Leaf { read() {} }\n\
                  export function late(value: Store) { value.leaf(); }\nexport default Store;\n",
                ),
                Some("class Store { read() {} }\nexport = Store;\n"),
            ],
        ),
        (
            "src/shared.d.ts",
            &[None, Some("export declare function early(): number;\n")],
        ),
        (
            "src/use.ts",
            &[
                Some(
                    "import Whole, { early, late, Store } from './shared';\n\
                  export function run() { \
                  early(); late(1); new Store().read(); new Whole().read(); }\n",
                ),
                Some(
                    "import * as again from './again';\nimport common = require('../lib/common');\n\
                  export function run() { again.again(); again.late(); common.run(); }\n",
                ),
            ],
        ),
        (
            "src/view.ts",
            &[
                Some(
                    "import { again, Store } from './again';\n\
                  export class View extends Store {\n  \
                  run() { again(); this.read(); this.leaf(); }\n}\n",
                ),
                None,
            ],
        ),
    ];
    const MANIFESTS: &[&str] = &[PACKAGE, r#"{"name":"app","type":"module"}"#];
    assert_a_chain_over_a_base_equals_cold_builds(FILES, ("package.json", MANIFESTS));
}
