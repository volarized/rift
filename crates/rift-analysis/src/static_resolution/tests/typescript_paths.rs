//! TypeScript configuration selects served source files before package manifests.

use super::{calls, resolution, target};

const PART: &str = "export function part() {}\nexport interface Shape { value: number }\n";

#[test]
fn paths_and_base_url_select_imports_calls_and_types() {
    for (config, specifier, selected) in [
        (
            r#"{"compilerOptions":{"paths":{"@/*":["src/*"]}}}"#,
            "@/lib/part",
            "src/lib/part.ts",
        ),
        (
            r#"{"compilerOptions":{"baseUrl":"src"}}"#,
            "lib/part",
            "src/lib/part.ts",
        ),
        (
            r#"{"compilerOptions":{"paths":{"@/*":["missing/*","src/*"]}}}"#,
            "@/lib/part",
            "src/lib/part.ts",
        ),
        (
            r#"{"compilerOptions":{"paths":{"@/*":["wrong/*"],"@/lib/*":["src/lib/*"]}}}"#,
            "@/lib/part",
            "src/lib/part.ts",
        ),
    ] {
        let source = format!(
            "import {{ part, Shape }} from '{specifier}';\nexport function run(value: Shape) {{ part(); }}\n"
        );
        let result = resolution(
            "typescript",
            &[
                ("main.ts", &source),
                (selected, PART),
                ("wrong/lib/part.ts", PART),
            ],
            &[("tsconfig.json", config)],
        );
        let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
        let stem = selected.strip_suffix(".ts").expect("source extension");
        assert_eq!(found.len(), 1, "{config}: {found:?}");
        assert!(
            found[0].ends_with(&format!("/{stem}#part")),
            "{config}: {found:?}"
        );
        assert!(
            result
                .occurrences
                .iter()
                .any(|used| used.role == rift_core::ReferenceRole::Type
                    && target(used).ends_with(&format!("/{stem}#Shape"))),
            "{config}: a mapped type has a local use"
        );
    }
}

#[test]
fn failed_mappings_fall_back_to_the_workspace_package() {
    for paths in [
        r#"{"@app/tool":["missing"]}"#,
        r#"{"@app/*":["missing/*"]}"#,
    ] {
        let config =
            format!(r#"{{"compilerOptions":{{"moduleResolution":"bundler","paths":{paths}}}}}"#);
        let result = resolution(
            "typescript",
            &[
                (
                    "main.ts",
                    "import { part } from '@app/tool'; export function run() { part(); }",
                ),
                ("packages/tool/index.ts", PART),
            ],
            &[
                ("tsconfig.json", &config),
                (
                    "package.json",
                    r#"{"name":"app","workspaces":["packages/*"],"dependencies":{"@app/tool":"workspace:*"}}"#,
                ),
                (
                    "packages/tool/package.json",
                    r#"{"name":"@app/tool","exports":"./index.ts"}"#,
                ),
            ],
        );
        let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "{paths}: {found:?}");
        assert!(found[0].ends_with("/packages/tool/index#part"));
    }
}

#[test]
fn sibling_programs_resolve_the_same_alias_to_their_own_files() {
    let source = "import { part } from 'tool'; export function run() { part(); }";
    let config = r#"{"compilerOptions":{"paths":{"tool":["part"]}}}"#;
    let result = resolution(
        "typescript",
        &[
            ("left/main.ts", source),
            ("right/main.ts", source),
            ("left/part.ts", PART),
            ("right/part.ts", PART),
        ],
        &[
            ("left/tsconfig.json", config),
            ("right/tsconfig.json", config),
        ],
    );
    for folder in ["left", "right"] {
        let path = format!("{folder}/main.ts");
        let found = calls(&result, &path).map(target).collect::<Vec<_>>();
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with(&format!("/{folder}/part#part")));
    }
}

#[test]
fn an_outside_target_stops_the_mapping_search() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { part } from 'tool'; export function run() { part(); }",
            ),
            ("part.ts", PART),
        ],
        &[(
            "tsconfig.json",
            r#"{"compilerOptions":{"paths":{"tool":["../part","/part","part"]}}}"#,
        )],
    );
    let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert!(
        found.is_empty(),
        "an outside target cannot select a later project target"
    );
}

#[test]
fn custom_conditions_select_exports_and_private_imports_in_manifest_order() {
    for (route, selected) in [
        (
            r#"{"source":"./source.ts","default":"./default.ts"}"#,
            Some("source"),
        ),
        (
            r#"{"default":"./default.ts","source":"./source.ts"}"#,
            Some("default"),
        ),
        (
            r#"{"source":{"types":"./source.ts"},"default":"./default.ts"}"#,
            Some("source"),
        ),
        (
            r#"{"source":[{"types":"./source.ts"}],"default":"./default.ts"}"#,
            Some("source"),
        ),
        (r#"{"source":null,"default":"./default.ts"}"#, None),
    ] {
        let manifest = format!(
            r##"{{"name":"app","type":"module","exports":{{".":{route}}},"imports":{{"#part":{route}}}}}"##
        );
        for specifier in ["app", "#part"] {
            let source = format!(
                "import {{ part }} from '{specifier}'; export function run() {{ part(); }}"
            );
            let result = resolution(
                "typescript",
                &[
                    ("main.ts", &source),
                    ("source.ts", PART),
                    ("default.ts", PART),
                ],
                &[
                    ("package.json", &manifest),
                    (
                        "tsconfig.json",
                        r#"{"compilerOptions":{"moduleResolution":"bundler","customConditions":["source"]}}"#,
                    ),
                ],
            );
            let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
            match selected {
                Some(selected) => {
                    assert_eq!(found.len(), 1, "{manifest}: {found:?}");
                    assert!(
                        found[0].ends_with(&format!("/{selected}#part")),
                        "{manifest}: {found:?}"
                    );
                }
                None => assert!(found.is_empty(), "{manifest}: {found:?}"),
            }
        }
    }
}

#[test]
fn jsconfig_paths_select_javascript_modules() {
    let result = resolution(
        "javascript",
        &[
            (
                "main.js",
                "import { part } from 'tool'; export function run() { part(); }",
            ),
            ("part.js", "export function part() {}"),
        ],
        &[(
            "jsconfig.json",
            r#"{"compilerOptions":{"paths":{"tool":["part.js"]}}}"#,
        )],
    );
    let found = calls(&result, "main.js").map(target).collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert!(found[0].ends_with("/part#part"));
}

#[test]
fn a_matched_key_never_falls_through_to_base_url() {
    for key in ["app/x", "app/*"] {
        let config = format!(
            r#"{{"compilerOptions":{{"baseUrl":".","paths":{{"{key}":["generated/*"]}}}}}}"#
        );
        let result = resolution(
            "typescript",
            &[
                (
                    "main.ts",
                    "import { part } from 'app/x'; export function run() { part(); }",
                ),
                ("app/x.ts", PART),
            ],
            &[("tsconfig.json", &config)],
        );
        assert_eq!(calls(&result, "main.ts").count(), 0, "{key}");
    }
}

#[test]
fn own_paths_resolve_with_an_unread_base_and_an_absolute_key() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { part } from '/tool'; export function run() { part(); }",
            ),
            ("src/tool.ts", PART),
        ],
        &[(
            "tsconfig.json",
            r#"{"extends":"missing-base","compilerOptions":{"paths":{"/*":["src/*"]}}}"#,
        )],
    );
    let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert!(found[0].ends_with("/src/tool#part"));
}

#[test]
fn a_written_mapping_extension_selects_the_written_file() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { part } from 'tool'; export function run() { part(); }",
            ),
            ("tool.js", "export function part() {}"),
            ("tool.d.ts", "export declare function part(): void;"),
        ],
        &[(
            "tsconfig.json",
            r#"{"compilerOptions":{"allowJs":true,"paths":{"tool":["./tool.js"]}}}"#,
        )],
    );
    let found = calls(&result, "main.ts").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert!(
        found[0]
            .target_binding
            .as_ref()
            .is_some_and(|binding| binding.unit().key().as_str() == "tool.js")
    );
}

#[test]
fn dot_specifiers_stay_relative_below_base_url() {
    for options in [r#"{"baseUrl":"src"}"#, r#"{"paths":{"*":["src/*"]}}"#] {
        let config = format!(r#"{{"compilerOptions":{options}}}"#);
        for (specifier, selected) in [(".", "src/a/b/index"), ("..", "src/a/index")] {
            let source = format!(
                "import {{ part }} from '{specifier}'; export function run() {{ part(); }}"
            );
            let result = resolution(
                "typescript",
                &[
                    ("src/a/b/main.ts", &source),
                    ("src/index.ts", PART),
                    ("src/a/index.ts", PART),
                    ("src/a/b/index.ts", PART),
                ],
                &[("tsconfig.json", &config)],
            );
            let found = calls(&result, "src/a/b/main.ts")
                .map(target)
                .collect::<Vec<_>>();
            assert_eq!(found.len(), 1, "{specifier}: {options}");
            assert!(
                found[0].ends_with(&format!("/{selected}#part")),
                "{found:?}"
            );
        }
    }
}

#[test]
fn an_extension_from_the_specifier_still_prefers_typescript() {
    for (options, specifier) in [
        (r#"{"paths":{"@/*":["src/*"]}}"#, "@/tool.js"),
        (r#"{"paths":{"@/*":["src/*","src/tool.js"]}}"#, "@/tool.js"),
        (r#"{"baseUrl":"src"}"#, "tool.js"),
    ] {
        let source =
            format!("import {{ part }} from '{specifier}'; export function run() {{ part(); }}");
        let config = format!(r#"{{"compilerOptions":{options}}}"#);
        let result = resolution(
            "typescript",
            &[
                ("main.ts", &source),
                ("src/tool.ts", PART),
                ("src/tool.js", PART),
            ],
            &[("tsconfig.json", &config)],
        );
        let found = calls(&result, "main.ts").collect::<Vec<_>>();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0]
                .target_binding
                .as_ref()
                .expect("binding")
                .unit()
                .key()
                .as_str(),
            "src/tool.ts"
        );
    }
}

#[test]
fn a_jsconfig_selects_javascript_below_a_typescript_root() {
    let result = resolution(
        "javascript",
        &[
            (
                "web/main.js",
                "import { part } from 'tool'; export function run() { part(); }",
            ),
            ("web/part.js", "export function part() {}"),
            ("wrong.js", "export function part() {}"),
        ],
        &[
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"paths":{"tool":["wrong.js"]}}}"#,
            ),
            (
                "web/jsconfig.json",
                r#"{"compilerOptions":{"paths":{"tool":["part.js"]}}}"#,
            ),
        ],
    );
    let found = calls(&result, "web/main.js").collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0]
            .target_binding
            .as_ref()
            .expect("binding")
            .unit()
            .key()
            .as_str(),
        "web/part.js"
    );
}

#[test]
fn a_base_url_outside_the_project_does_not_rebase_paths() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { part } from 'tool'; export function run() { part(); }",
            ),
            ("part.ts", PART),
        ],
        &[(
            "tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":"..","paths":{"tool":["part"]}}}"#,
        )],
    );
    assert_eq!(calls(&result, "main.ts").count(), 0);
}

#[test]
fn a_javascript_configuration_respects_explicit_allow_js() {
    for (name, allow_js, expected) in [("jsconfig.json", false, 0), ("tsconfig.json", true, 1)] {
        let config = format!(
            r#"{{"compilerOptions":{{"allowJs":{allow_js},"paths":{{"tool":["part.js"]}}}}}}"#
        );
        let result = resolution(
            "javascript",
            &[
                (
                    "main.js",
                    "import { part } from 'tool'; export function run() { part(); }",
                ),
                ("part.js", "export function part() {}"),
            ],
            &[(name, &config)],
        );
        assert_eq!(
            calls(&result, "main.js").count(),
            expected,
            "{name}: {allow_js}"
        );
    }
}

#[test]
fn node_modules_keep_their_owner_before_configured_paths() {
    for options in [
        r#"{"baseUrl":"src"}"#,
        r#"{"paths":{"*":["src/*"]}}"#,
        r#"{"paths":{"events":["src/events"],"node:events":["src/events"],"fs/promises":["src/fs/promises"],"util/types":["src/util/types"]}}"#,
    ] {
        for specifier in ["events", "fs/promises", "util/types", "node:events"] {
            let source = format!(
                "import {{ part }} from '{specifier}'; export function run() {{ part(); }}"
            );
            let config = format!(r#"{{"compilerOptions":{options}}}"#);
            let module = specifier.strip_prefix("node:").unwrap_or(specifier);
            let path = format!("src/{module}/index.ts");
            let result = resolution(
                "typescript",
                &[("main.ts", &source), (&path, PART)],
                &[("tsconfig.json", &config)],
            );
            let expected = format!("rift://symbol/javascript/{module}#part");
            assert!(
                result
                    .external
                    .iter()
                    .any(|edge| edge.role == rift_core::ReferenceRole::Call
                        && edge.target.as_str() == expected),
                "{specifier}: {options}"
            );
        }
    }
}

#[test]
fn a_non_node_subpath_uses_base_url() {
    let result = resolution(
        "typescript",
        &[
            (
                "main.ts",
                "import { part } from 'util/format'; export function run() { part(); }",
            ),
            ("src/util/format.ts", PART),
        ],
        &[("tsconfig.json", r#"{"compilerOptions":{"baseUrl":"src"}}"#)],
    );
    let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
    assert_eq!(found.len(), 1);
    assert!(found[0].ends_with("/src/util/format#part"));
}

#[test]
fn node10_tries_typed_mapping_targets_before_javascript() {
    for (mode, selected) in [("node10", "second"), ("bundler", "first")] {
        let config = format!(
            r#"{{"compilerOptions":{{"moduleResolution":"{mode}","allowJs":true,"paths":{{"tool":["first","second"]}}}}}}"#
        );
        let result = resolution(
            "typescript",
            &[
                (
                    "main.ts",
                    "import { part } from 'tool'; export function run() { part(); }",
                ),
                ("first.js", PART),
                ("second.ts", PART),
            ],
            &[("tsconfig.json", &config)],
        );
        let found = calls(&result, "main.ts").map(target).collect::<Vec<_>>();
        assert_eq!(found.len(), 1);
        assert!(
            found[0].ends_with(&format!("/{selected}#part")),
            "{mode}: {found:?}"
        );
    }
}

#[test]
fn configuration_witness_bytes_are_counted_for_eleven_thousand_files() {
    use crate::analyzer::module::typescript::ResolutionModes;
    use crate::static_resolution::replay::packages::PackageQuestion;
    let path = rift_core::ProjectPath::new("tsconfig.json").expect("configuration path");
    let config = r#"{"compilerOptions":{"paths":{"tool":["part"]}}}"#;
    let modes =
        ResolutionModes::captured(std::iter::once(crate::PackageSource::new(&path, config)));
    let mut bytes = 0;
    for number in 0..11_000 {
        let from = format!("src/file{number:05}.ts");
        let owner = serde_json::to_value(modes.file_options(&from)).expect("owner answer");
        assert_eq!(serde_json::to_vec(&owner).expect("owner bytes").len(), 74);
        let witnesses = vec![
            (PackageQuestion::Configuration(from.as_str().into()), owner),
            (
                PackageQuestion::Mapped(from.as_str().into(), "tool".into()),
                serde_json::json!("part.ts"),
            ),
        ];
        let encoded = serde_json::to_vec(&witnesses).expect("question bytes");
        assert_eq!(encoded.len(), 166);
        bytes += encoded.len();
    }
    assert_eq!(bytes, 1_826_000);
}

#[test]
fn typescript_mappings_are_probed_once_per_reader_and_recorded_again_on_the_next_pass() {
    use crate::static_resolution::javascript_exports::{MAPPING_READS, mapped_file};
    use crate::static_resolution::replay::{askers::Question, record_placeless_step};
    use crate::static_resolution::{Index, Work};

    super::resolution_by(
        "typescript",
        &[("main.ts", "export const entry = 1"), ("src/part.ts", PART)],
        &[("tsconfig.json", r#"{"compilerOptions":{"baseUrl":"src"}}"#)],
        &|graph, documents, input| {
            let index =
                Index::new(graph, (documents, &[]), input, &mut Work::new()).expect("index");
            let from = index.files.get("main.ts").expect("importer");
            MAPPING_READS.set(0);
            for _ in 0..2 {
                let ((), questions) =
                    record_placeless_step("main.ts", &std::sync::Arc::default(), || {
                        let mapped = |name| {
                            mapped_file(&index.files, &index.javascript, from, name)
                                .map(|file| file.document.path.as_str())
                        };
                        for _ in 0..16 {
                            assert_eq!(mapped("absent"), None);
                            assert_eq!(mapped("part"), Some("src/part.ts"));
                        }
                    });
                let questions = questions.expect("recorded");
                assert!(questions.as_slice().iter().any(|q| matches!(q.as_ref(), Question::File(path) if path.as_ref() == "src/absent.ts")));
                assert!(questions.as_slice().iter().any(
                    |q| matches!(q.as_ref(), Question::Part(path) if path.as_ref() == "src/part.ts")
                ));
            }
            assert_eq!(MAPPING_READS.get(), 4);
            super::resolve_unshared(graph, documents, input)
        },
    );
}
