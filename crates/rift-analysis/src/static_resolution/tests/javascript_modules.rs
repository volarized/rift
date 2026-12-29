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
