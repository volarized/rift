//! Statements that export everything of another module. One that comes or goes concerns the
//! files that asked for a name of that module, and no others.

use super::{Edit, Tree, assert_a_chain_over_a_base_equals_cold_builds, assert_edit, used_by};

/// Exports nothing that any of these files imports.
const NONE: &str = "export const none = 1;\n";

#[test]
fn a_star_runs_the_importers_of_the_names_it_brings_or_takes() {
    const OF_ONE_KIND: usize = 10;
    const BARREL: &str = "export * from './early';\nexport class Own { run() {} }\n";
    const LATE: &str = "export function late() {}\nexport class Own { run() {} }\n\
        export default late;\n";
    let mut files = vec![
        ("src/barrel.ts", BARREL),
        ("src/early.ts", "export function early() {}\n"),
        ("src/late.ts", LATE),
        ("src/none.ts", NONE),
    ];
    for (kind, import, code) in [
        ("early", "{ early }", "early()"),
        ("late", "{ late }", "late()"),
        ("own", "{ Own }", "new Own().run()"),
        ("whole", "whole", "whole()"),
    ] {
        for number in 0..OF_ONE_KIND {
            let text = format!(
                "import {import} from './barrel';\nexport function use{number}() {{ {code}; }}\n"
            );
            let path = format!("src/{kind}{number}.ts");
            files.push((&*path.leak(), &*text.leak()));
        }
    }
    let with = |stars: &str| Some(&*format!("{BARREL}{stars}").leak());
    let mut tree = Tree::of(&files);
    let first = tree.publish(1, None);
    let mut previous = tree.warm(2, &first, "no edit");
    assert_eq!(tree.resolved(&previous), 0);
    let none = with("export * from './none';\n");
    let late = with("export * from './late';\n");
    let both = with("export * from './late';\nexport * from './none';\n");
    let types = with("export type * from './late';\n");
    let types_otherwise = with("export type * from \"./late\"; // Types.\n");
    let missing = with("export * from './missing';\n");
    let late_and_early = Some("export function late() {}\nexport function early() {}\n");
    // The edited file, and one that passes its names on.
    let few = 2;
    let steps: [(Edit, usize); 11] = [
        (("src/barrel.ts", none), few),
        // `Own` as well: whether the file exports it itself can depend on the use.
        (("src/barrel.ts", late), 2 * OF_ONE_KIND + few),
        // The files that import `early` did not run, and are reached all the same.
        (("src/late.ts", late_and_early), 2 * OF_ONE_KIND + few),
        (("src/late.ts", Some(LATE)), 2 * OF_ONE_KIND + few),
        (("src/barrel.ts", both), few),
        // The files that import `Own` never came to the module that goes.
        (("src/barrel.ts", none), OF_ONE_KIND + few),
        (("src/barrel.ts", both), 2 * OF_ONE_KIND + few),
        (("src/barrel.ts", types), 2 * OF_ONE_KIND + few),
        // Written otherwise, the statement states the same.
        (("src/barrel.ts", types_otherwise), few),
        (("src/barrel.ts", Some(BARREL)), OF_ONE_KIND + few),
        // No file has this name, so what comes from there is not known.
        (("src/barrel.ts", missing), 3 * OF_ONE_KIND + few),
    ];
    for (revision, (edit, resolved_max)) in (3..).zip(steps) {
        let step = format!("{revision}: {edit:?}");
        tree.edit(edit);
        previous = tree.warm(revision, &previous, &step);
        let resolved = tree.resolved(&previous);
        assert!(resolved <= resolved_max, "{step}: {resolved} files");
    }
}

/// The files around `src/barrel.ts`.
const AROUND: &[(&str, &str)] = &[
    // A circle: `src/link.ts` exports everything of the barrel.
    ("src/chain.ts", "export * from './link';\n"),
    ("src/leaf.ts", "export function leaf() {}\n"),
    (
        "src/link.ts",
        "export * from './barrel';\nexport * from './leaf';\n",
    ),
    (
        "src/one.ts",
        "export function shared() {}\nexport function one() {}\nexport default one;\n\
         export interface Kind { part: One }\nexport class One { run() {} }\n",
    ),
    (
        "src/open.ts",
        "export * from './missing';\nexport function open() {}\n",
    ),
    // It imports from the barrel what the barrel may have from it.
    (
        "src/own.ts",
        "import { again, own } from './barrel';\nexport function own() {}\n\
         export { own as again };\nexport function call() { own(); again(); }\n",
    ),
    (
        "src/two.ts",
        "export function shared() {}\nexport function two() {}\n",
    ),
    (
        "src/typed.d.ts",
        "export declare function typed(): void;\nexport declare function shared(): void;\n",
    ),
    (
        "src/typed.js",
        "export function typed() {}\nexport function plain() {}\n",
    ),
    (
        "src/use.js",
        "import { leaf, one, plain, shared, typed } from './chain';\n\
         export function use() { leaf(); one(); plain(); shared(); typed(); }\n",
    ),
    (
        "src/use.ts",
        "import whole, { leaf, one, open, own, plain, shared, two, typed } from './barrel';\n\
         import type { Kind } from './barrel';\nimport * as all from './barrel';\n\
         export function use(kind: Kind) {\n  whole();\n  leaf();\n  one();\n  open();\n  \
         own();\n  plain();\n  shared();\n  two();\n  typed();\n  kind.part.run();\n  \
         all.one();\n  all.shared();\n}\n",
    ),
];

#[test]
fn every_kind_of_star_equals_a_cold_build() {
    // The text of the barrel, and whether `src/use.ts` finds a name there.
    let barrels = [
        ("export * from './one';\n", true),
        // Both supply `shared`, so none does.
        ("export * from './one';\nexport * from './two';\n", true),
        ("export * from './two';\n", true),
        // The barrel exports the name itself.
        (
            "export function shared() {}\nexport * from './one';\nexport * from './two';\n",
            true,
        ),
        ("export function shared() {}\n", true),
        ("export type * from './one';\n", true),
        (
            "export * from './one';\nexport { default } from './one';\n",
            true,
        ),
        ("export * from './chain';\n", true),
        ("export * from './open';\n", true),
        ("export * from './missing';\n", false),
        ("export * from 'package';\n", false),
        ("export * from './own';\n", true),
        ("export * from './typed';\n", true),
        ("export * from './typed';\nexport * from './one';\n", true),
    ];
    let edit = |before: &'static str, after: &'static str, reader: Option<&str>| {
        let mut tree = AROUND.to_vec();
        tree.push(("src/barrel.ts", before));
        assert_edit(&tree, ("src/barrel.ts", Some(after)), reader);
    };
    for (barrel, is_read) in barrels {
        edit(NONE, barrel, is_read.then_some("src/use.ts"));
    }
    for pair in barrels.windows(2) {
        edit(pair[0].0, pair[1].0, None);
    }
}

/// A file that kept its result when a module came behind the one it imports from asks that
/// module too from then on.
#[test]
fn a_name_that_comes_behind_a_star_reaches_the_files_that_did_not_run_for_it() {
    const NAMED: &str = "export function fresh() {}\n";
    const USER: &str = "src/use.ts";
    let mut tree = Tree::of(&[
        ("src/barrel.ts", NONE),
        ("src/far.ts", NONE),
        ("src/three/index.ts", NONE),
        ("src/two.ts", NONE),
        (
            USER,
            "import { fresh } from './barrel';\nexport function use() { fresh(); }\n",
        ),
        ("src/zero.ts", NONE),
    ]);
    let star = |module: &str| Some(&*format!("export * from './{module}';\n").leak());
    let two_and_three = Some("export * from './two';\nexport * from './three';\n");
    // Each edit, and whether the file that imports `fresh` states other uses then.
    let steps: [(Edit, bool); 15] = [
        (("src/barrel.ts", star("two")), false),
        (("src/two.ts", Some(NAMED)), true),
        (("src/two.ts", Some(NONE)), true),
        (("src/barrel.ts", star("zero")), false),
        (("src/barrel.ts", two_and_three), false),
        // A star behind the star.
        (("src/two.ts", star("far")), false),
        (("src/far.ts", Some(NAMED)), true),
        // The same name twice.
        (("src/three/index.ts", Some(NAMED)), true),
        (("src/far.ts", None), true),
        (("src/three/index.ts", Some(NONE)), true),
        // It comes to stand in front of `src/three/index.ts`.
        (("src/three.ts", Some(NAMED)), true),
        (("src/three.ts", None), true),
        (("src/barrel.ts", star("three")), false),
        (("src/barrel.ts", star("late")), false),
        (("src/late.ts", Some(NAMED)), true),
    ];
    let mut previous = tree.publish(1, None);
    for (revision, (edit, is_reached)) in (2..).zip(steps) {
        let step = format!("{revision}: {edit:?}");
        tree.edit(edit);
        let next = tree.warm(revision, &previous, &step);
        let has_other_uses = used_by(&previous, USER) != used_by(&next, USER);
        assert_eq!(has_other_uses, is_reached, "{step}");
        previous = next;
    }
}

/// The versions of each file in the chain of edits below.
const CHAIN: &[(&str, &[Option<&str>])] = &[
    (
        "src/barrel.ts",
        &[
            Some("export * from './one';\n"),
            Some("export * from './one';\nexport * from './two';\n"),
            Some("export * from './two';\nexport function late() {}\n"),
            Some("export type * from './one';\nexport * from './link';\n"),
            Some("export { early as late } from './one';\n"),
        ],
    ),
    (
        "src/link.ts",
        &[
            Some("export * from './barrel';\n"),
            Some("export * from './two';\nexport * from './barrel';\n"),
            Some("export * from './two.js';\n"),
            None,
        ],
    ),
    (
        "src/one.ts",
        &[
            Some("export function early() {}\n"),
            Some("export function early() {}\nexport class Store { read() {} }\n"),
            Some("export function late() {}\nexport default late;\n"),
        ],
    ),
    (
        "src/two.d.ts",
        &[
            None,
            Some("export declare function late(): void;\n"),
            Some("export * from './one';\n"),
        ],
    ),
    (
        "src/two.ts",
        &[
            Some("export function late() {}\n"),
            Some("export function early() {}\nexport interface Store { read(): void }\n"),
            Some("export * from './one';\nexport class Store { read() {} }\n"),
            None,
        ],
    ),
    (
        "src/use.ts",
        &[
            Some(
                "import whole, { early, late, Store } from './barrel';\n\
                 export function use(store: Store) { whole(); early(); late(); store.read(); }\n",
            ),
            Some(
                "import * as all from './link';\n\
                 export function use() { all.early(); all.late(); new all.Store().read(); }\n",
            ),
        ],
    ),
    (
        "src/user.ts",
        &[
            Some(
                "import { late, Store } from './link';\n\
                 export function user() { late(); new Store().read(); }\n",
            ),
            None,
        ],
    ),
];

#[test]
fn a_chain_of_star_edits_over_a_base_equals_a_cold_build_at_every_step() {
    const MANIFESTS: &[&str] = &[r#"{"name":"app"}"#, r#"{"name":"app","type":"module"}"#];
    assert_a_chain_over_a_base_equals_cold_builds(CHAIN, ("package.json", MANIFESTS));
}
