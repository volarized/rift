//! Specifiers that name a package of the project: the package of the file itself, a workspace
//! package it depends on, a path below one, and a private import of its manifest.

use super::{calls, resolution, target};

/// One manifest of the package `@app/tool` and what a file that depends on it reaches.
struct Case {
    name: &'static str,
    manifest: &'static str,
    specifier: &'static str,
    /// The files of the package, each with its own `run`.
    files: &'static [&'static str],
    /// The module of the `run` the call reaches, for a TypeScript and a JavaScript file.
    typescript: Option<&'static str>,
    javascript: Option<&'static str>,
}

pub(super) const ROOT: &str =
    r#"{"name":"app","private":true,"type":"module","workspaces":["packages/*"]}"#;
pub(super) const WEB: &str =
    r#"{"name":"@app/web","type":"module","dependencies":{"@app/tool":"workspace:*"}}"#;

pub(super) const BUNDLER: &str = r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#;

const CASES: &[Case] = &[
    Case {
        name: "exports with conditions",
        manifest: r#"{"name":"@app/tool","type":"module","exports":{".":{"types":"./types.ts","default":"./index.js"}}}"#,
        specifier: "@app/tool",
        files: &["types.ts", "index.js"],
        typescript: Some("types"),
        javascript: Some("index"),
    },
    Case {
        name: "an exported subpath",
        manifest: r#"{"name":"@app/tool","type":"module","exports":{".":"./index.js","./near":"./lib/near.js"}}"#,
        specifier: "@app/tool/near",
        files: &["index.js", "lib/near.js", "near.js"],
        typescript: Some("lib/near"),
        javascript: Some("lib/near"),
    },
    Case {
        name: "a pattern of exported subpaths",
        manifest: r#"{"name":"@app/tool","type":"module","exports":{"./*":"./lib/*.js"}}"#,
        specifier: "@app/tool/deep/near",
        files: &["lib/deep/near.js"],
        typescript: Some("lib/deep/near"),
        javascript: Some("lib/deep/near"),
    },
    Case {
        name: "a subpath that is not exported",
        manifest: r#"{"name":"@app/tool","type":"module","exports":{".":"./index.js"}}"#,
        specifier: "@app/tool/near.js",
        files: &["index.js", "near.js"],
        typescript: None,
        javascript: None,
    },
    Case {
        name: "exports before main",
        manifest: r#"{"name":"@app/tool","type":"module","main":"./index.js","exports":"./near.js"}"#,
        specifier: "@app/tool",
        files: &["index.js", "near.js"],
        typescript: Some("near"),
        javascript: Some("near"),
    },
    Case {
        name: "typings before types before main",
        manifest: r#"{"name":"@app/tool","type":"module","typings":"./first.ts","types":"./second.ts","main":"./index.js"}"#,
        specifier: "@app/tool",
        files: &["first.ts", "second.ts", "index.js"],
        typescript: Some("first"),
        javascript: Some("index"),
    },
    Case {
        name: "main alone",
        manifest: r#"{"name":"@app/tool","type":"module","main":"./lib/start.js"}"#,
        specifier: "@app/tool",
        files: &["lib/start.js", "index.js"],
        typescript: Some("lib/start"),
        javascript: Some("lib/start"),
    },
    Case {
        name: "a main whose folder holds an index",
        manifest: r#"{"name":"@app/tool","type":"module","main":"lib"}"#,
        specifier: "@app/tool",
        files: &["lib/index.js"],
        typescript: Some("lib/index"),
        javascript: Some("lib/index"),
    },
    Case {
        name: "the index of a package without an entry",
        manifest: r#"{"name":"@app/tool","type":"module"}"#,
        specifier: "@app/tool",
        files: &["index.js", "main.js"],
        typescript: Some("index"),
        javascript: Some("index"),
    },
    Case {
        name: "a main that is not there",
        manifest: r#"{"name":"@app/tool","type":"module","main":"./dist/start.js"}"#,
        specifier: "@app/tool",
        files: &["index.js"],
        typescript: Some("index"),
        javascript: None,
    },
    Case {
        name: "a path below a package without exports",
        manifest: r#"{"name":"@app/tool","type":"module"}"#,
        specifier: "@app/tool/lib/near.js",
        files: &["lib/near.js"],
        typescript: Some("lib/near"),
        javascript: Some("lib/near"),
    },
];

/// The targets of the calls in `path`.
pub(super) fn targets(
    language: &str,
    files: &[(&str, &str)],
    metadata: &[(&str, &str)],
    path: &str,
) -> Vec<String> {
    let result = resolution(language, files, metadata);
    calls(&result, path)
        .map(|call| target(call).to_owned())
        .collect()
}

/// The `run` of a module of the package, whatever language the module has.
fn reaches(found: &[String], module: Option<&str>) -> bool {
    match (found, module) {
        ([], None) => true,
        ([found], Some(module)) => found.ends_with(&format!("/packages/tool/{module}#run")),
        _ => false,
    }
}

pub(super) const RUN: &str = "export function run() {}\n";

#[test]
fn workspace_packages_are_read_by_their_manifests() {
    for case in CASES {
        let source = format!(
            "import {{ run }} from '{}';\nexport function start() {{ run(); }}\n",
            case.specifier
        );
        let paths = case
            .files
            .iter()
            .map(|file| format!("packages/tool/{file}"))
            .collect::<Vec<_>>();
        for (language, importer, expected) in [
            ("typescript", "packages/web/main.ts", case.typescript),
            ("javascript", "packages/web/main.js", case.javascript),
        ] {
            let mut files = paths
                .iter()
                .map(|path| (path.as_str(), RUN))
                .collect::<Vec<_>>();
            files.push((importer, &source));
            let metadata = [
                ("package.json", ROOT),
                ("tsconfig.json", BUNDLER),
                ("packages/tool/package.json", case.manifest),
                ("packages/web/package.json", WEB),
            ];
            let found = targets(language, &files, &metadata, importer);
            assert!(
                reaches(&found, expected),
                "{}, {language}: {found:?}",
                case.name
            );
        }
    }
}

/// A package reaches itself by its name when it writes `exports`, and only what they name.
#[test]
fn a_package_reaches_its_own_exports_by_its_name() {
    let exporting = r#"{"name":"@app/tool","type":"module","exports":{".":"./index.js","./near":"./lib/near.js"}}"#;
    let plain = r#"{"name":"@app/tool","type":"module","main":"./index.js"}"#;
    for (manifest, specifier, expected) in [
        (exporting, "@app/tool", Some("index")),
        (exporting, "@app/tool/near", Some("lib/near")),
        (exporting, "@app/tool/lib/near.js", None),
        (plain, "@app/tool", None),
    ] {
        let source =
            format!("import {{ run }} from '{specifier}';\nexport function start() {{ run(); }}\n");
        for (language, importer) in [
            ("typescript", "packages/tool/test/main.ts"),
            ("javascript", "packages/tool/test/main.js"),
        ] {
            let found = targets(
                language,
                &[
                    ("packages/tool/index.js", RUN),
                    ("packages/tool/lib/near.js", RUN),
                    (importer, &source),
                ],
                &[
                    ("package.json", ROOT),
                    ("packages/tool/package.json", manifest),
                ],
                importer,
            );
            assert!(
                reaches(&found, expected),
                "{specifier}, {language}, {manifest}: {found:?}"
            );
        }
    }
}

/// A private import is read in the nearest manifest, also when a manifest further up writes
/// the same key.
#[test]
fn private_imports_are_read_in_the_nearest_manifest() {
    let root = r##"{"name":"app","type":"module","workspaces":["packages/*"],"imports":{"#near":"./near.js"}}"##;
    let importing = r##"{"name":"@app/tool","type":"module","imports":{"#near":"./lib/near.js","#lib/*":"./lib/*.js"}}"##;
    let plain = r#"{"name":"@app/tool","type":"module"}"#;
    for (manifest, specifier, expected) in [
        (importing, "#near", Some("lib/near")),
        (importing, "#lib/near", Some("lib/near")),
        (plain, "#near", None),
    ] {
        let source =
            format!("import {{ run }} from '{specifier}';\nexport function start() {{ run(); }}\n");
        for (language, importer) in [
            ("typescript", "packages/tool/src/main.ts"),
            ("javascript", "packages/tool/src/main.js"),
        ] {
            let found = targets(
                language,
                &[
                    ("near.js", RUN),
                    ("packages/tool/lib/near.js", RUN),
                    (importer, &source),
                ],
                &[
                    ("package.json", root),
                    ("packages/tool/package.json", manifest),
                ],
                importer,
            );
            assert!(
                reaches(&found, expected),
                "{specifier}, {language}, {manifest}: {found:?}"
            );
        }
    }
}

/// A module that passes on what a workspace package exports is followed to the declaration.
#[test]
fn re_exports_of_a_workspace_package_reach_its_declaration() {
    for forward in [
        "export * from '@app/tool';\n",
        "export { run } from '@app/tool';\n",
    ] {
        let found = targets(
            "typescript",
            &[
                ("packages/tool/index.ts", RUN),
                ("packages/web/forward.ts", forward),
                (
                    "packages/web/main.ts",
                    "import { run } from './forward';\nexport function start() { run(); }\n",
                ),
            ],
            &[
                ("package.json", ROOT),
                (
                    "packages/tool/package.json",
                    r#"{"name":"@app/tool","type":"module","types":"./index.ts"}"#,
                ),
                ("packages/web/package.json", WEB),
            ],
            "packages/web/main.ts",
        );
        assert!(reaches(&found, Some("index")), "{forward}: {found:?}");
    }
}

/// How the options of `tsconfig.json` decide which file of a package TypeScript takes.
fn compiler_manifest_cases() -> impl IntoIterator<
    Item = (
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
    ),
> {
    let both = r#""types":"./old.ts","exports":{".":{"node":"./node.ts","default":"./new.ts"}}"#;
    let same = r#""types":"./new.ts","exports":"./new.ts""#;
    let entry = r#""types":"./old.ts","exports":"./new.ts""#;
    let added = r#""exports":{".":{"source":"./old.ts","default":"./new.ts"}}"#;
    let subpath = r#""exports":{"./old":"./new.ts"}"#;
    [
        (
            r#""moduleResolution":"bundler""#,
            both,
            "@app/tool",
            Some("new"),
        ),
        (r#""module":"esnext""#, both, "@app/tool", Some("new")),
        (r#""module":"nodenext""#, both, "@app/tool", Some("node")),
        (
            r#""moduleResolution":"node10""#,
            both,
            "@app/tool",
            Some("old"),
        ),
        (r#""moduleResolution":"classic""#, both, "@app/tool", None),
        (r#""module":"commonjs""#, both, "@app/tool", None),
        (r#""module":"commonjs""#, same, "@app/tool", Some("new")),
        // Version 6 reads `exports` where the options say nothing of packages.
        (r#""module":"commonjs""#, entry, "@app/tool", Some("new")),
        (r#""strict":true"#, entry, "@app/tool", Some("new")),
        (r#""target":"es2022""#, entry, "@app/tool", Some("new")),
        (
            r#""moduleResolution":"node10""#,
            entry,
            "@app/tool",
            Some("old"),
        ),
        (r#""module":"commonjs""#, subpath, "@app/tool/old", None),
        (
            r#""moduleResolution":"node10""#,
            subpath,
            "@app/tool/old",
            Some("old"),
        ),
        (
            r#""moduleResolution":"bundler""#,
            subpath,
            "@app/tool/old",
            Some("new"),
        ),
        (
            r#""moduleResolution":"bundler""#,
            added,
            "@app/tool",
            Some("new"),
        ),
        (
            r#""moduleResolution":"bundler","customConditions":["source"]"#,
            added,
            "@app/tool",
            Some("old"),
        ),
        // TypeScript tries `paths` and `baseUrl` before a package.
        (
            r#""moduleResolution":"bundler","paths":{"@app/tool":["./packages/tool/old.ts"]}"#,
            same,
            "@app/tool",
            Some("old"),
        ),
        (
            r#""moduleResolution":"bundler","paths":{"@app/tool":["./packages/tool/new.ts"]}"#,
            same,
            "@app/tool",
            Some("new"),
        ),
        (
            r#""moduleResolution":"bundler","paths":{"@app/tool":["./dist/tool.d.ts"]}"#,
            same,
            "@app/tool",
            Some("new"),
        ),
        (
            r#""moduleResolution":"bundler","paths":{"@app/*":["./src/*"]}"#,
            same,
            "@app/tool",
            Some("new"),
        ),
    ]
}

#[test]
fn compiler_options_decide_what_typescript_reads_of_a_manifest() {
    for (options, manifest, specifier, expected) in compiler_manifest_cases() {
        let source =
            format!("import {{ run }} from '{specifier}';\nexport function start() {{ run(); }}\n");
        let manifest = format!(r#"{{"name":"@app/tool","type":"module",{manifest}}}"#);
        let configuration = format!(r#"{{"compilerOptions":{{{options}}}}}"#);
        let found = targets(
            "typescript",
            &[
                ("packages/tool/old.ts", RUN),
                ("packages/tool/new.ts", RUN),
                ("packages/tool/node.ts", RUN),
                ("packages/web/main.ts", &source),
            ],
            &[
                ("package.json", ROOT),
                ("tsconfig.json", &configuration),
                ("packages/tool/package.json", &manifest),
                ("packages/web/package.json", WEB),
            ],
            "packages/web/main.ts",
        );
        assert!(
            reaches(&found, expected),
            "{options}, {manifest}: {found:?}"
        );
    }
}

/// Private imports take the same conditions as packages.
#[test]
fn compiler_options_decide_what_a_private_import_names() {
    let manifest = r##"{"name":"app","type":"module","imports":{"#db":{"node":"./packages/tool/node.ts","default":"./packages/tool/new.ts"}}}"##;
    for (options, expected) in [
        (r#""moduleResolution":"bundler""#, Some("new")),
        (r#""moduleResolution":"nodenext""#, Some("node")),
        (r#""moduleResolution":"node10""#, None),
        // No version takes the target of `node` by default.
        (r#""module":"commonjs""#, None),
        (
            r##""moduleResolution":"bundler","paths":{"#db":["./gen/db.ts"]}"##,
            Some("new"),
        ),
    ] {
        let configuration = format!(r#"{{"compilerOptions":{{{options}}}}}"#);
        let found = targets(
            "typescript",
            &[
                ("packages/tool/node.ts", RUN),
                ("packages/tool/new.ts", RUN),
                (
                    "main.ts",
                    "import { run } from '#db';\nexport function start() { run(); }\n",
                ),
            ],
            &[
                ("package.json", manifest),
                ("tsconfig.json", &configuration),
            ],
            "main.ts",
        );
        assert!(reaches(&found, expected), "{options}: {found:?}");
    }
}

/// A configuration that is not there can ask for the lookup of Node, unless the options
/// beside it exclude that.
#[test]
fn a_missing_configuration_leaves_the_private_imports_of_node() {
    let root = r##"{"name":"app","type":"module","imports":{"#db":{"node":"./packages/tool/node.ts","default":"./packages/tool/new.ts"}}}"##;
    let web = r##"{"name":"web","type":"module","imports":{"#db":{"node":"./node.ts","default":"./new.ts"}}}"##;
    let source = "import { run } from '#db';\nexport function start() { run(); }\n";
    let bundler = r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#;
    for (configuration, importer, expected) in [
        (r#"{"extends":"@tools/config"}"#, "main.ts", Some("node")),
        // The later of two configurations decides.
        (
            r#"{"extends":["./base.json","@tools/config"]}"#,
            "main.ts",
            Some("node"),
        ),
        (
            r#"{"extends":["@tools/config","./base.json"]}"#,
            "main.ts",
            Some("new"),
        ),
        (r#"{"extends":"./base.json"}"#, "main.ts", Some("new")),
        (
            r#"{"extends":"@tools/config","compilerOptions":{"module":"commonjs"}}"#,
            "main.ts",
            None,
        ),
        // Below the root only the options that are there count.
        (r#"{"extends":"@tools/config"}"#, "web/main.ts", None),
    ] {
        let found = targets(
            "typescript",
            &[
                ("packages/tool/node.ts", RUN),
                ("packages/tool/new.ts", RUN),
                ("web/node.ts", RUN),
                ("web/new.ts", RUN),
                (importer, source),
            ],
            &[
                ("package.json", root),
                ("web/package.json", web),
                ("base.json", bundler),
                ("tsconfig.json", configuration),
            ],
            importer,
        );
        assert!(
            reaches(&found, expected),
            "{configuration}, {importer}: {found:?}"
        );
    }
}

/// A package manager links a package of the workspace only for some of the ways a manifest
/// can write the dependency.
#[test]
fn a_dependency_leads_to_the_package_that_its_manager_links() {
    let globs = r#""workspaces":["packages/*"]"#;
    let folders = ("pnpm-workspace.yaml", "packages:\n  - packages/*\n");
    let linking = (
        "pnpm-workspace.yaml",
        "packages: ['packages/*']\nlinkWorkspacePackages: true\n",
    );
    for (root, beside, version, written, is_linked) in [
        (globs, None, "1.2.0", "workspace:*", true),
        (globs, None, "1.2.0", "workspace:^1.0.0", true),
        (globs, None, "1.2.0", "workspace:^2.0.0", false),
        (globs, None, "1.2.0", "*", true),
        (globs, None, "1.2.0", "^1.0.0", true),
        (globs, None, "1.2.0", "1.2.0", true),
        (globs, None, "1.2.0", "1.1.0", false),
        (globs, None, "1.2.0", "^2.0.0", false),
        (globs, None, "1.2.0", "latest", false),
        (globs, None, "1.2.0", "npm:other@^1.0.0", false),
        (globs, None, "1.2.0", "file:../tool", true),
        (globs, None, "1.2.0", "link:../tool", true),
        (globs, None, "1.2.0", "../tool", true),
        (globs, None, "1.2.0", "file:../other", false),
        // Only npm takes a prerelease for any version.
        (globs, None, "1.2.0-next.1", "*", false),
        (
            r#""workspaces":["packages/*"],"packageManager":"npm@11.0.0""#,
            None,
            "1.2.0-next.1",
            "*",
            true,
        ),
        (
            globs,
            Some(("package-lock.json", "{}")),
            "1.2.0-next.1",
            "*",
            true,
        ),
        // Without a workspace, a range names a published package.
        (r#""private":true"#, None, "1.2.0", "^1.0.0", false),
        (r#""private":true"#, None, "1.2.0", "file:../tool", true),
        // pnpm reads its own file, and links a range only where it is told to.
        (
            r#""private":true"#,
            Some(folders),
            "1.2.0",
            "workspace:*",
            true,
        ),
        (r#""private":true"#, Some(folders), "1.2.0", "^1.0.0", false),
        (r#""private":true"#, Some(linking), "1.2.0", "^1.0.0", true),
        (
            r#""packageManager":"pnpm@8.15.0""#,
            Some(folders),
            "1.2.0",
            "^1.0.0",
            true,
        ),
        (
            r#""packageManager":"pnpm@9.1.0""#,
            Some(folders),
            "1.2.0",
            "^1.0.0",
            false,
        ),
    ] {
        let root = format!(r#"{{"name":"app","type":"module",{root}}}"#);
        let tool = format!(
            r#"{{"name":"@app/tool","version":"{version}","type":"module","exports":"./index.js"}}"#
        );
        let web = format!(
            r#"{{"name":"@app/web","type":"module","dependencies":{{"@app/tool":"{written}"}}}}"#
        );
        let mut metadata = vec![
            ("package.json", root.as_str()),
            ("packages/tool/package.json", tool.as_str()),
            ("packages/web/package.json", web.as_str()),
        ];
        metadata.extend(beside);
        for (language, importer) in [
            ("typescript", "packages/web/main.ts"),
            ("javascript", "packages/web/main.js"),
        ] {
            let found = targets(
                language,
                &[
                    ("packages/tool/index.js", RUN),
                    (
                        importer,
                        "import { run } from '@app/tool';\nexport function start() { run(); }\n",
                    ),
                ],
                &metadata,
                importer,
            );
            let expected = is_linked.then_some("index");
            assert!(
                reaches(&found, expected),
                "{language}, {root}, {version}, {written}: {found:?}"
            );
        }
    }
}

/// Node takes its own module for a name that a package of the project has too.
#[test]
fn a_package_named_like_a_node_module_is_not_reached_by_its_name() {
    let source = "import { run } from 'events';\nexport function start() { run(); }\n";
    let found = targets(
        "javascript",
        &[("events/index.js", RUN), ("events/main.js", source)],
        &[(
            "events/package.json",
            r#"{"name":"events","type":"module","exports":"./index.js"}"#,
        )],
        "events/main.js",
    );
    assert!(
        !found.iter().any(|target| target.contains("events/index")),
        "{found:?}"
    );
}
