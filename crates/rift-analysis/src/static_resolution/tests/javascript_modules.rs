//! Which file a relative path leads to where several have the name.

use rift_core::ReferenceRole;

use super::{calls, resolution, target};

const RUN: &str = "export function run() {}\n";
const TYPES: &str = "export declare function run(): void;\n";

/// TypeScript takes the source of a name, then its declaration file, then the JavaScript
/// file. A JavaScript importer loads the JavaScript file.
#[test]
fn a_declaration_file_stands_before_the_javascript_beside_it() {
    let both: &[_] = &["lib.d.ts", "lib.js"];
    let script: &[_] = &["lib.js"];
    let index: &[_] = &["lib/index.d.ts", "lib/index.js"];
    for (files, specifier, typescript, javascript) in [
        (both, "./lib.js", "lib.d.ts", "lib.js"),
        (both, "./lib", "lib.d.ts", "lib.js"),
        (script, "./lib.js", "lib.js", "lib.js"),
        (script, "./lib", "lib.js", "lib.js"),
        (
            &["lib.ts", "lib.d.ts", "lib.js"],
            "./lib.js",
            "lib.ts",
            "lib.js",
        ),
        (
            &["lib.d.mts", "lib.mjs"],
            "./lib.mjs",
            "lib.d.mts",
            "lib.mjs",
        ),
        (index, "./lib", "lib/index.d.ts", "lib/index.js"),
        (index, "./lib/", "lib/index.d.ts", "lib/index.js"),
    ] {
        let source =
            format!("import {{ run }} from '{specifier}';\nexport function start() {{ run(); }}\n");
        for (language, importer, expected) in [
            ("typescript", "main.ts", typescript),
            ("javascript", "main.js", javascript),
        ] {
            for options in ["", r#""moduleResolution":"bundler""#, r#""allowJs":true"#] {
                let configuration = format!(r#"{{"compilerOptions":{{{options}}}}}"#);
                let mut sources = files
                    .iter()
                    .map(|&path| (path, if path.contains(".d.") { TYPES } else { RUN }))
                    .collect::<Vec<_>>();
                sources.push((importer, source.as_str()));
                let result = resolution(
                    language,
                    &sources,
                    &[
                        ("package.json", r#"{"type":"module"}"#),
                        ("tsconfig.json", configuration.as_str()),
                    ],
                );
                let reached = calls(&result, importer)
                    .filter_map(|call| Some(call.target_binding.as_ref()?.unit().key().as_str()))
                    .collect::<Vec<_>>();
                assert_eq!(reached, [expected], "{importer}, {specifier}, {options}");
            }
        }
    }
}

/// TypeScript looks for types in the file and the folder before any JavaScript with node10.
/// Every other lookup takes a file of any kind before the folder, also the default of
/// version 6.
#[test]
fn the_options_decide_between_a_javascript_file_and_a_folder_with_types() {
    let source = "import { run } from './lib';\nexport function start() { run(); }\n";
    for (options, expected) in [
        ("", "lib.js"),
        (r#""allowJs":true"#, "lib.js"),
        (r#""module":"commonjs""#, "lib.js"),
        (r#""moduleResolution":"node10""#, "lib/index.d.ts"),
        (r#""moduleResolution":"bundler""#, "lib.js"),
        (r#""module":"es2022""#, "lib.js"),
        (r#""target":"es2022""#, "lib.js"),
    ] {
        let configuration = format!(r#"{{"compilerOptions":{{{options}}}}}"#);
        let result = resolution(
            "typescript",
            &[
                ("lib.js", RUN),
                ("lib/index.d.ts", TYPES),
                ("main.ts", source),
            ],
            &[("tsconfig.json", configuration.as_str())],
        );
        let reached = calls(&result, "main.ts")
            .filter_map(|call| Some(call.target_binding.as_ref()?.unit().key().as_str()))
            .collect::<Vec<_>>();
        assert_eq!(reached, [expected], "{options}");
    }
}

/// A declaration file reads the types of a module as every TypeScript file does.
#[test]
fn a_declaration_file_imports_the_declaration_file_of_a_module() {
    let result = resolution(
        "typescript",
        &[
            ("lib.js", "export class Kind {}\n"),
            ("lib.d.ts", "export declare class Kind {}\n"),
            (
                "main.d.ts",
                "import { Kind } from './lib.js';\nexport interface Held { kind: Kind }\n",
            ),
        ],
        &[("package.json", r#"{"type":"module"}"#)],
    );
    let found = result
        .occurrences
        .iter()
        .filter(|edge| {
            edge.role == ReferenceRole::Import && edge.binding.unit().key().as_str() == "main.d.ts"
        })
        .map(target)
        .collect::<Vec<_>>();
    assert!(
        found.contains(&"rift://symbol/typescript/lib#Kind"),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|target| target.contains("/javascript/")),
        "{found:?}"
    );
}

/// A qualified type reads the namespace that an imported module exports beside a type of the
/// same name.
#[test]
fn a_qualified_type_reads_an_imported_namespace_beside_its_type() {
    const SPACE: &str = "export namespace Sheet { export interface Options { a: number } }";
    const USE: &str = "import { Sheet } from './sheet';\n\
        export function open(options: Sheet.Options): void {}\n";
    for typed in [
        "export class Sheet { rows = 0 }",
        "export interface Sheet { rows: number }",
        "export enum Sheet { One }",
    ] {
        for text in [format!("{typed}\n{SPACE}\n"), format!("{SPACE}\n{typed}\n")] {
            let result = resolution(
                "typescript",
                &[("sheet.ts", text.as_str()), ("main.ts", USE)],
                &[],
            );
            let found = result.occurrences.iter().any(|row| {
                row.role == ReferenceRole::Type && target(row).ends_with("#Sheet/Options")
            });
            assert!(found, "{text}");
        }
    }
}

#[test]
fn a_missing_manifest_uses_node_default_and_manifest_edits_reach_readers() {
    use super::{parse_sources, resolution_from_parsed, resolve_unshared};
    const SOURCES: &[(&str, &str)] = &[
        (
            "nested/main.js",
            "const { free } = require('./k');\nfunction a() { free(); }\n\
             const all = require('./k'); function b() { all.free(); }",
        ),
        (
            "nested/k.js",
            "function free() {} module.exports = { free };",
        ),
    ];
    const MODULE: (&str, &str) = ("package.json", r#"{"type":"module"}"#);
    let parsed = parse_sources(SOURCES);
    let mut previous: Option<super::StaticResolution> = None;
    for (metadata, expected) in [
        (vec![], 2),
        (vec![MODULE], 0),
        (vec![MODULE, ("nested/package.json", "{}")], 2),
        (vec![MODULE], 0),
        (vec![], 2),
        (vec![("package.json", "{}")], 2),
    ] {
        let mut cold =
            resolution_from_parsed("javascript", SOURCES, &metadata, &parsed, &resolve_unshared);
        let mut answer = resolution_from_parsed(
            "javascript",
            SOURCES,
            &metadata,
            &parsed,
            &|graph, documents, namespace| {
                crate::static_resolution::resolve_reusing(
                    graph,
                    documents,
                    &[],
                    namespace,
                    previous.as_ref().and_then(|prior| prior.replay.as_deref()),
                )
            },
        );
        let replay = answer.replay.take();
        cold.replay = None;
        assert_eq!(format!("{answer:?}"), format!("{cold:?}"));
        let found = calls(&answer, "nested/main.js")
            .map(target)
            .collect::<Vec<_>>();
        assert_eq!(found.len(), expected, "{metadata:?}: {found:?}");
        assert!(
            found
                .iter()
                .all(|target| target.ends_with("/nested/k#free"))
        );
        // Replay borrows the rows of the previous publication.
        answer.replay = replay;
        previous = Some(answer);
    }
    // A manifest without a `type` states what no manifest does.
    let last = previous
        .and_then(|answer| answer.replay)
        .expect("replay of the last manifest");
    assert_eq!(last.reused, SOURCES.len());
}

#[test]
fn a_type_in_a_comment_follows_the_format_of_the_file_it_names() {
    let paths = (
        "jsconfig.json",
        r#"{"compilerOptions":{"paths":{"@/*":["./*"]}}}"#,
    );
    let manifest = ("package.json", "{}");
    for (folder, metadata) in [
        (".", vec![]),
        (".", vec![manifest]),
        ("@", vec![paths]),
        ("@", vec![paths, manifest]),
    ] {
        let comment = format!(
            "/** @param {{import('{folder}/esm.js').K}} k
              * @param {{import('{folder}/plain.js').P}} p */
            function run(k, p) {{ k.go(); p.go(); }}\n"
        );
        let commonjs = format!("{comment}module.exports = {{ run }};");
        let module = format!("{comment}export {{ run }};");
        let sources = [
            ("main.js", commonjs.as_str()),
            ("legacy.cjs", commonjs.as_str()),
            ("module.js", module.as_str()),
            ("esm.js", "export class K { go() {} }"),
            ("plain.js", "class P { go() {} }\nexports.P = P;"),
        ];
        let result = resolution("javascript", &sources, &metadata);
        for path in ["main.js", "legacy.cjs", "module.js"] {
            let mut found = calls(&result, path).map(target).collect::<Vec<_>>();
            found.sort_unstable();
            assert_eq!(
                found,
                [
                    "rift://symbol/javascript/esm#K/go",
                    "rift://symbol/javascript/plain#P/go"
                ],
                "{path}: {metadata:?}"
            );
        }
    }
}

#[test]
fn a_dynamic_import_obeys_the_target_package_format() {
    let sources = [
        (
            "main.js",
            "import('./leaf.js').then(run);\nfunction run() {}",
        ),
        ("leaf.js", "export const value = 1;"),
    ];
    let leaf = Some("rift://symbol/javascript/leaf");
    for (metadata, expected) in [
        (vec![], leaf),
        (vec![("package.json", r#"{"name":"app"}"#)], leaf),
        (vec![("package.json", r#"{"type":"commonjs"}"#)], None),
    ] {
        let result = resolution("javascript", &sources, &metadata);
        let mut found = result.occurrences.iter().filter(|edge| {
            edge.role == ReferenceRole::Import && edge.binding.unit().key().as_str() == "main.js"
        });
        assert_eq!(found.next().map(target), expected, "{metadata:?}");
    }
}

#[test]
fn ambient_star_reexport_names_the_declaring_and_imported_modules() {
    let source = r#"declare module "tools" { export function run(): void; }
declare module "api" { export * from "tools"; }"#;
    let result = resolution("typescript", &[("types.d.ts", source)], &[]);
    assert!(
        result.occurrences.iter().any(|edge| {
            edge.role == ReferenceRole::Import
                && edge
                    .edge_from
                    .as_ref()
                    .is_some_and(|id| id.as_str() == "rift://symbol/typescript/api")
                && target(edge) == "rift://symbol/typescript/tools"
        }),
        "{:?}",
        result.occurrences
    );
}

#[test]
fn comment_and_dynamic_imports_in_commonjs_reach_the_module_beside_require() {
    let source = "/** @param {import('./leaf.mjs').Leaf} leaf */
        function read(leaf) { leaf.go(); }
        async function run() { const m = await import('./leaf.mjs'); m.start(); }
        const other = require('./leaf.mjs'); other.start();";
    let result = resolution(
        "javascript",
        &[
            ("main.cjs", source),
            (
                "leaf.mjs",
                "export class Leaf { go() {} } export function start() {}",
            ),
        ],
        &[],
    );
    let mut found = calls(&result, "main.cjs").map(target).collect::<Vec<_>>();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            "rift://symbol/javascript/leaf#Leaf/go",
            "rift://symbol/javascript/leaf#start"
        ]
    );
}

#[test]
fn dynamic_import_accepts_explicit_esm_and_valid_commonjs() {
    for (file, source) in [
        ("leaf.mjs", "export const value = 1;"),
        ("leaf.js", "exports.value = 1;"),
    ] {
        let importer = format!("import('./{file}');");
        let result = resolution(
            "javascript",
            &[("main.cjs", &importer), (file, source)],
            &[("package.json", r#"{"type":"commonjs"}"#)],
        );
        assert!(
            result
                .occurrences
                .iter()
                .any(|edge| edge.role == ReferenceRole::Import && target(edge).ends_with("/leaf")),
            "{result:?}"
        );
    }
}
