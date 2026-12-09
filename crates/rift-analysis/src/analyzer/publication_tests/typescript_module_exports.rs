//! An ECMAScript module exports only what it names, in JavaScript and TypeScript alike: a
//! top-level binding with no `export` stays private to the module. A TypeScript script, a
//! file with no import or export statement, declares in the global scope, so its top-level
//! declarations stay public.

use super::internal_modules::{analyze, public};
use rift_protocol::read::{EdgeKind, SymbolKind};
use std::collections::BTreeSet;

#[test]
fn typescript_function_locals_are_private_in_a_types_entry() {
    let source = "function hidden(): void { const local = { a: 1 } }\nexport function shown(): void { const local = { a: 1 }; }\n";
    for extension in ["ts", "tsx"] {
        let entry = format!("index.{extension}");
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","types":"{entry}"}}"#);
        let found = analyze(&manifest, &[(entry.as_str(), source)]);
        let language = if extension == "tsx" {
            "typescript:tsx"
        } else {
            "typescript"
        };
        let module = format!("rift://symbol/npm/beacon/~/{language}/beacon");
        let public = found
            .publication()
            .declarations
            .iter()
            .filter(|row| row.public)
            .map(|row| row.symbol.as_str().to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            public,
            BTreeSet::from([module.clone(), format!("{module}#shown")])
        );
    }
}

#[test]
fn typescript_public_names_exclude_function_implementations() {
    let declarations = "function shown() { const local = { a: 1 }; function nested() {} class Inner { method() {} } }\n\
        const arrow = () => { const captured = { b: 2 }; const inner = () => { const nested = 1; }; interface Local { value: number } };\n\
        class Client { run() { const result = { c: 3 }; } }\n\
        namespace Space { export function api() { const value = { d: 4 }; } }\n\
        [1].map(() => { const callbackLocal = { e: 5 }; });\n";
    for extension in ["ts", "tsx"] {
        for module in [false, true] {
            let source = if module {
                declarations
                    .lines()
                    .map(|line| {
                        if line.starts_with('[') {
                            line.to_owned()
                        } else {
                            format!("export {line}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                declarations.to_owned()
            };
            let entry = format!("index.{extension}");
            let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","types":"{entry}"}}"#);
            let found = analyze(&manifest, &[(entry.as_str(), source.as_str())]);
            let file = found.files()[0].file();
            let public = crate::analyzer::public_qualified_names(
                file.syntax().language(),
                &entry,
                &source,
                file.syntax(),
            );
            assert_eq!(
                public,
                [
                    "Client",
                    "Client.run",
                    "Space",
                    "Space.api",
                    "arrow",
                    "shown"
                ]
                .map(str::to_owned)
                .into(),
                "{entry}, module: {module}"
            );
        }
    }
}

#[test]
fn typescript_export_selectors_publish_only_the_selected_function() {
    let declarations = "function hidden() { const local = { a: 1 }; }\nfunction shown() { const local = { b: 2 }; }\n";
    for extension in ["ts", "tsx"] {
        for export in [
            "export { shown };",
            "export default shown;",
            "export = shown;",
            "import './other'; export { shown };",
        ] {
            let source = format!("{declarations}{export}\n");
            let entry = format!("index.{extension}");
            let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","types":"{entry}"}}"#);
            let found = analyze(&manifest, &[(entry.as_str(), source.as_str())]);
            let file = found.files()[0].file();
            assert_eq!(
                crate::analyzer::public_qualified_names(
                    file.syntax().language(),
                    &entry,
                    &source,
                    file.syntax(),
                ),
                BTreeSet::from(["shown".to_owned()]),
                "{entry}: {export}"
            );
        }
    }
}

#[test]
fn typescript_import_only_modules_keep_all_declarations_private() {
    assert_published(
        &Placement::all(&["ts", "tsx"]),
        "import './other';\nconst hidden = 1;\nfunction helper() {}\n",
        &[
            ("#hidden", "hidden = 1", false),
            ("#helper", "function helper() {}", false),
        ],
        &[],
    );
}

#[test]
fn typescript_mts_and_cts_are_modules_without_import_or_export_statements() {
    assert_published(
        &Placement::all(&["mts", "cts"]),
        "const hidden = 1;\nfunction helper() {}\n",
        &[
            ("#hidden", "hidden = 1", false),
            ("#helper", "function helper() {}", false),
        ],
        &[],
    );
}

#[test]
fn typescript_renamed_exports_publish_the_original_declaration() {
    let source = "const hidden = 1;\nconst unused = 2;\nexport { hidden as shown };\n";
    for placement in Placement::all(&["ts", "tsx", "mts", "cts"]) {
        let (declarations, _) = placement.publish(source, &BTreeSet::from(["hidden".to_owned()]));
        assert_eq!(
            declarations,
            expected(
                source,
                &[
                    ("#hidden", "hidden = 1", placement.entry),
                    ("#unused", "unused = 2", false),
                    ("#shown", "export { hidden as shown };", placement.entry),
                ],
            ),
            "{placement:?}"
        );
    }
}

#[test]
fn typescript_anonymous_defaults_and_ambient_functions_keep_locals_private() {
    for (source, expected) in [
        (
            "const hidden = 1;\nexport default function () {}\n",
            BTreeSet::from(["default".to_owned()]),
        ),
        (
            "declare module \"m\" { function api(): void; interface Shape { value: number } }\n",
            ["\"m\"", "\"m\".api", "\"m\".Shape", "\"m\".Shape.value"]
                .map(str::to_owned)
                .into(),
        ),
        (
            "export function api() { const local = { value: 1 }; function nested() {} }\n",
            BTreeSet::from(["api".to_owned()]),
        ),
    ] {
        for extension in ["ts", "tsx", "mts", "cts"] {
            let entry = format!("index.{extension}");
            let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","types":"{entry}"}}"#);
            let found = analyze(&manifest, &[(entry.as_str(), source)]);
            let file = found.files()[0].file();
            assert_eq!(
                crate::analyzer::public_qualified_names(
                    file.syntax().language(),
                    &entry,
                    source,
                    file.syntax(),
                ),
                expected,
                "{entry}: {source}"
            );
        }
    }
}

#[test]
fn typescript_global_augmentations_keep_their_ambient_members_public() {
    let source = "export {};\ndeclare global { interface Global { value: number } }\n";
    for extension in ["ts", "tsx", "d.ts"] {
        let entry = format!("index.{extension}");
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","types":"{entry}"}}"#);
        let found = analyze(&manifest, &[(entry.as_str(), source)]);
        let file = found.files()[0].file();
        assert_eq!(
            crate::analyzer::public_qualified_names(
                file.syntax().language(),
                &entry,
                source,
                file.syntax(),
            ),
            ["global.Global", "global.Global.value"]
                .map(str::to_owned)
                .into(),
            "{entry}"
        );
    }
}

/// Exported and local bindings in each export form TypeScript writes.
const TYPESCRIPT_MODULE: &str = "const plain = 8;
export const shown = 1;
const listed = 2;
export { listed };
function helper() { return plain; }
export default function main() { return helper(); }
namespace Hidden { export const inner = 1; }
export namespace Shown { export const member = 1; const secret = 2; }
declare const ambient: number;
export declare const announced: number;
";
/// The same bindings JavaScript can write.
const JAVASCRIPT_MODULE: &str = "const plain = 8;
export const shown = 1;
const listed = 2;
export { listed };
function helper() { return plain; }
export default function main() { return helper(); }
";
/// No import or export statement: a script whose declarations are global.
const TYPESCRIPT_SCRIPT: &str = "const plain = 8;
function helper() { return plain; }
namespace Global { export const member = 1; const secret = 2; }
";
/// `module` with an identifier name declares a namespace, not an ambient module.
const IDENTIFIER_MODULE: &str = "module M { var value = 1; export var shown = 2; }
export {};
";
/// Ambient namespaces in a module: their members are exported implicitly, so each is as public
/// as its namespace.
const AMBIENT_MODULE: &str = "export declare namespace Shown { const member: number; }
declare namespace Hidden { const inner: number; }
export {};
";
/// An ambient namespace in a script is global, and so are its members.
const AMBIENT_SCRIPT: &str = "declare namespace D { const m: number; }
";
/// Ambient modules named by strings: a body with no export list exports every member, one
/// with an export list only what it exports.
const AMBIENT_STRING_MODULES: &str =
    "declare module \"m\" { export const x: number; const y: number; }
declare module \"n\" { export const p: number; const q: number; export {}; }
export {};
";
/// The #1678 fixture: a callback local inside a namespace body.
const NAMESPACE_CALLBACK: &str =
    "namespace N { var value = 1; [1].map(() => { const value = 2; void value; }); }
export {};
";

/// One published declaration: identity after the module, public flag, range start and end.
type Declaration = (String, bool, u64, u64);

/// Where a fixture is published: its file extension, and whether it is the package entry or an
/// internal module no entry reaches.
#[derive(Clone, Copy, Debug)]
struct Placement {
    extension: &'static str,
    entry: bool,
}

impl Placement {
    fn all(extensions: &[&'static str]) -> Vec<Self> {
        extensions
            .iter()
            .flat_map(|extension| [true, false].map(|entry| Self { extension, entry }))
            .collect()
    }

    /// The declarations and `Contains` owners the fixture publishes.
    fn publish(
        self,
        source: &str,
        exports: &BTreeSet<String>,
    ) -> (Vec<Declaration>, BTreeSet<(String, String)>) {
        let entry = format!("index.{}", self.extension);
        let internal = format!("lib/n.{}", self.extension);
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","exports":"./{entry}"}}"#);
        let files = if self.entry {
            vec![(entry.as_str(), source)]
        } else {
            vec![
                (entry.as_str(), "export {};\n"),
                (internal.as_str(), source),
            ]
        };
        let found = analyze(&manifest, &files);
        let path = if self.entry { &entry } else { &internal };
        let file = found
            .files()
            .iter()
            .find(|file| file.file().path().as_str() == path)
            .expect("fixture file")
            .file();
        assert_eq!(
            crate::analyzer::public_qualified_names(
                file.syntax().language(),
                path,
                source,
                file.syntax(),
            ),
            *exports,
            "source exports of {self:?}",
        );
        let publication = found.publication();
        publication.validate_facts().expect("valid module facts");
        let language = match self.extension {
            "ts" | "mts" | "cts" | "d.ts" | "d.mts" | "d.cts" => "typescript",
            "tsx" => "typescript:tsx",
            _ => "javascript",
        };
        let module = if self.entry {
            format!("rift://symbol/npm/beacon/~/{language}/beacon")
        } else {
            format!("rift://symbol/npm/beacon/~/{language}/beacon/{internal}")
        };
        let local = |symbol: &str| symbol.strip_prefix(&module).map(str::to_owned);
        let mut declarations = publication
            .declarations
            .iter()
            .filter_map(|row| {
                Some((
                    local(row.symbol.as_str())?,
                    row.public,
                    row.range.start,
                    row.range.end,
                ))
            })
            .filter(|(identity, ..)| !identity.is_empty())
            .collect::<Vec<_>>();
        declarations.sort();
        let owners = publication
            .edges
            .iter()
            .filter(|edge| edge.kinds.contains(&EdgeKind::Contains))
            .filter_map(|edge| Some((local(edge.from.as_str())?, local(edge.to.as_str())?)))
            .collect();
        (declarations, owners)
    }
}

/// The declarations a fixture should publish, each located by its unique written source.
fn expected(source: &str, rows: &[(&str, &str, bool)]) -> Vec<Declaration> {
    let mut declarations = rows
        .iter()
        .map(|(identity, written, public)| {
            let start = source.find(written).expect("written declaration");
            assert_eq!(source.matches(written).count(), 1, "unique: {written}");
            (
                (*identity).to_owned(),
                *public,
                u64::try_from(start).expect("source offset"),
                u64::try_from(start + written.len()).expect("source offset"),
            )
        })
        .collect::<Vec<_>>();
    declarations.sort();
    declarations
}

fn owners(rows: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    rows.iter()
        .map(|(owner, member)| ((*owner).to_owned(), (*member).to_owned()))
        .collect()
}

/// Asserts each placement publishes `rows`; an internal module publishes every row private.
fn assert_published(
    placements: &[Placement],
    source: &str,
    rows: &[(&str, &str, bool)],
    contained: &[(&str, &str)],
) {
    let exports = rows
        .iter()
        .filter(|(_, _, public)| *public)
        .map(|(identity, _, _)| {
            identity
                .strip_prefix('#')
                .expect("local declaration")
                .replace('/', ".")
        })
        .collect();
    for placement in placements {
        let (declarations, published_owners) = placement.publish(source, &exports);
        let rows = rows
            .iter()
            .map(|(identity, written, public)| (*identity, *written, *public && placement.entry))
            .collect::<Vec<_>>();
        assert_eq!(
            declarations,
            expected(source, &rows),
            "declarations of {placement:?}"
        );
        assert_eq!(
            published_owners,
            owners(contained),
            "owners of {placement:?}"
        );
    }
}

#[test]
fn a_typescript_module_keeps_its_unexported_bindings_private() {
    assert_published(
        &Placement::all(&["ts", "tsx"]),
        TYPESCRIPT_MODULE,
        &[
            ("#plain", "plain = 8", false),
            ("#shown", "shown = 1", true),
            ("#listed", "listed = 2", true),
            ("#helper", "function helper() { return plain; }", false),
            ("#main", "function main() { return helper(); }", true),
            (
                "#Hidden",
                "namespace Hidden { export const inner = 1; }",
                false,
            ),
            ("#Hidden/inner", "inner = 1", false),
            (
                "#Shown",
                "namespace Shown { export const member = 1; const secret = 2; }",
                true,
            ),
            ("#Shown/member", "member = 1", true),
            ("#Shown/secret", "secret = 2", false),
            ("#ambient", "ambient: number", false),
            ("#announced", "announced: number", true),
        ],
        &[
            ("#Hidden", "#Hidden/inner"),
            ("#Shown", "#Shown/member"),
            ("#Shown", "#Shown/secret"),
        ],
    );
}

#[test]
fn a_javascript_module_keeps_its_unexported_bindings_private() {
    assert_published(
        &Placement::all(&["js"]),
        JAVASCRIPT_MODULE,
        &[
            ("#plain", "plain = 8", false),
            ("#shown", "shown = 1", true),
            ("#listed", "listed = 2", true),
            ("#helper", "function helper() { return plain; }", false),
            ("#main", "function main() { return helper(); }", true),
        ],
        &[],
    );
}

/// A script's declarations are global: every top-level one, and a namespace's exported
/// member, stays public in the entry, while a namespace's own local stays private to its body.
#[test]
fn a_typescript_script_keeps_its_global_declarations_public() {
    let entries = Placement::all(&["ts", "tsx"])
        .into_iter()
        .filter(|placement| placement.entry)
        .collect::<Vec<_>>();
    assert_published(
        &entries,
        TYPESCRIPT_SCRIPT,
        &[
            ("#plain", "plain = 8", true),
            ("#helper", "function helper() { return plain; }", true),
            (
                "#Global",
                "namespace Global { export const member = 1; const secret = 2; }",
                true,
            ),
            ("#Global/member", "member = 1", true),
            ("#Global/secret", "secret = 2", false),
        ],
        &[("#Global", "#Global/member"), ("#Global", "#Global/secret")],
    );
}

#[test]
fn a_callback_local_in_a_namespace_body_stays_private() {
    assert_published(
        &Placement::all(&["ts", "tsx"]),
        NAMESPACE_CALLBACK,
        &[
            (
                "#N",
                "namespace N { var value = 1; [1].map(() => { const value = 2; void value; }); }",
                false,
            ),
            ("#N/value%230", "value = 1", false),
            ("#N/value%231", "value = 2", false),
        ],
        &[("#N", "#N/value%230"), ("#N", "#N/value%231")],
    );
}

#[test]
fn an_identifier_module_follows_the_namespace_rules() {
    assert_published(
        &Placement::all(&["ts", "tsx"]),
        IDENTIFIER_MODULE,
        &[
            (
                "#M",
                "module M { var value = 1; export var shown = 2; }",
                false,
            ),
            ("#M/value", "value = 1", false),
            ("#M/shown", "shown = 2", false),
        ],
        &[("#M", "#M/value"), ("#M", "#M/shown")],
    );
}

#[test]
fn an_ambient_namespace_member_is_as_public_as_its_namespace() {
    assert_published(
        &Placement::all(&["ts", "tsx", "mts", "cts"]),
        AMBIENT_MODULE,
        &[
            ("#Shown", "namespace Shown { const member: number; }", true),
            ("#Shown/member", "member: number", true),
            (
                "#Hidden",
                "namespace Hidden { const inner: number; }",
                false,
            ),
            ("#Hidden/inner", "inner: number", false),
        ],
        &[("#Shown", "#Shown/member"), ("#Hidden", "#Hidden/inner")],
    );
}

#[test]
fn an_ambient_namespace_in_a_script_keeps_its_members_public() {
    let entries = Placement::all(&["ts", "tsx"])
        .into_iter()
        .filter(|placement| placement.entry)
        .collect::<Vec<_>>();
    assert_published(
        &entries,
        AMBIENT_SCRIPT,
        &[
            ("#D", "namespace D { const m: number; }", true),
            ("#D/m", "m: number", true),
        ],
        &[("#D", "#D/m")],
    );
}

/// A loaded augmentation is published under its own specifier. Without an export list
/// `y` is exported implicitly; with one, `q` is not. Unreached augmentations stay private.
#[test]
fn an_ambient_module_with_an_export_list_exports_only_what_it_names() {
    for placement in Placement::all(&["ts", "tsx"]) {
        let entry = format!("index.{}", placement.extension);
        let internal = format!("lib/n.{}", placement.extension);
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","exports":"./{entry}"}}"#);
        let files = if placement.entry {
            vec![(entry.as_str(), AMBIENT_STRING_MODULES)]
        } else {
            vec![
                (entry.as_str(), "export {};\n"),
                (internal.as_str(), AMBIENT_STRING_MODULES),
            ]
        };
        let found = analyze(&manifest, &files);
        let language = if placement.extension == "ts" {
            "typescript"
        } else {
            "typescript:tsx"
        };
        let prefix = format!("rift://symbol/npm/beacon/~/{language}/");
        let mut declarations = found
            .publication()
            .declarations
            .iter()
            .filter_map(|row| {
                let identity = row.symbol.as_str().strip_prefix(&prefix)?;
                ["m", "n"]
                    .iter()
                    .any(|module| {
                        identity == *module
                            || identity
                                .strip_prefix(module)
                                .is_some_and(|rest| rest.starts_with('#'))
                    })
                    .then(|| {
                        (
                            identity.to_owned(),
                            row.public,
                            row.range.start,
                            row.range.end,
                        )
                    })
            })
            .collect::<Vec<_>>();
        declarations.sort();
        assert_eq!(
            declarations,
            expected(
                AMBIENT_STRING_MODULES,
                &[
                    (
                        "m",
                        "module \"m\" { export const x: number; const y: number; }",
                        placement.entry
                    ),
                    ("m#x", "x: number", placement.entry),
                    ("m#y", "y: number", placement.entry),
                    (
                        "n",
                        "module \"n\" { export const p: number; const q: number; export {}; }",
                        placement.entry
                    ),
                    ("n#p", "p: number", placement.entry),
                    ("n#q", "q: number", false),
                ]
            ),
            "declarations of {placement:?}"
        );
    }
}

#[test]
fn a_declaration_file_namespace_uses_its_body_export_rule() {
    for declare in ["declare ", ""] {
        for (export, b_public) in [
            (" export { a };", false),
            (" export type { a };", false),
            ("", true),
        ] {
            let namespace = format!("namespace N {{ const a: number; const b: number;{export} }}");
            let source = format!("{declare}{namespace}\nconst top: number;\nexport {{ N }};\n");
            assert_published(
                &Placement::all(&["d.ts", "d.mts", "d.cts"]),
                &source,
                &[
                    ("#N", &namespace, true),
                    ("#N/a", "a: number", true),
                    ("#N/b", "b: number", b_public),
                    ("#top", "top: number", false),
                ],
                &[("#N", "#N/a"), ("#N", "#N/b")],
            );
        }
    }
}

#[test]
fn an_ambient_namespace_export_alias_keeps_the_local_and_alias_public() {
    let namespace = "namespace N { const a: number; const b: number; export { a as c }; }";
    for (extension, prefix) in [("d.ts", "declare "), ("ts", "export declare ")] {
        let source = format!("{prefix}{namespace}\n");
        let exports = BTreeSet::from(["N".to_owned(), "N.a".to_owned()]);
        let placement = Placement {
            extension,
            entry: true,
        };
        let (declarations, published_owners) = placement.publish(&source, &exports);
        assert_eq!(
            declarations,
            expected(
                &source,
                &[
                    ("#N", namespace, placement.entry),
                    ("#N/a", "a: number", placement.entry),
                    ("#N/b", "b: number", false),
                    ("#N/c", "export { a as c };", placement.entry),
                ],
            ),
            "declarations of {placement:?}"
        );
        assert_eq!(
            published_owners,
            owners(&[("#N", "#N/a"), ("#N", "#N/b")]),
            "owners of {placement:?}"
        );
        let entry = format!("index.{extension}");
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","exports":"./{entry}"}}"#);
        let found = analyze(&manifest, &[(entry.as_str(), source.as_str())]);
        let alias = found
            .publication()
            .objects
            .iter()
            .find(|object| {
                object
                    .fqdn
                    .as_ref()
                    .is_some_and(|name| name.as_str().ends_with("#N/c"))
            })
            .expect("namespace export alias");
        assert!(alias.kinds.contains(&SymbolKind::Alias));
    }
}

#[test]
fn an_ambient_export_import_keeps_implicit_exports() {
    let namespace = "namespace N { export import A = B.C; const a: number; const b: number; }";
    for (extensions, prefix) in [
        (["ts", "tsx"].as_slice(), "export declare "),
        (["d.ts", "d.mts", "d.cts"].as_slice(), "declare "),
        (["d.ts", "d.mts", "d.cts"].as_slice(), ""),
    ] {
        let source = format!("{prefix}{namespace}\nexport {{ N }};\n");
        assert_published(
            &Placement::all(extensions),
            &source,
            &[
                ("#N", namespace, true),
                ("#N/a", "a: number", true),
                ("#N/b", "b: number", true),
            ],
            &[("#N", "#N/a"), ("#N", "#N/b")],
        );
    }
}

#[test]
fn ambient_namespace_export_lists_keep_names_in_their_body() {
    let n = "namespace N { const a: number; const b: number; export { a }; }";
    let m = "namespace M { const a: string; const b: string; export { b }; }";
    let source = format!("export declare {n}\nexport declare {m}\n");
    assert_published(
        &Placement::all(&["ts", "tsx", "d.ts"]),
        &source,
        &[
            ("#N", n, true),
            ("#N/a", "a: number", true),
            ("#N/b", "b: number", false),
            ("#M", m, true),
            ("#M/a", "a: string", false),
            ("#M/b", "b: string", true),
        ],
        &[
            ("#N", "#N/a"),
            ("#N", "#N/b"),
            ("#M", "#M/a"),
            ("#M", "#M/b"),
        ],
    );
}

#[test]
fn a_declaration_file_top_level_export_list_exports_only_what_it_names() {
    for export in ["export { a };", "export type { a };"] {
        let source = format!("declare const a: number;\ndeclare const b: number;\n{export}\n");
        assert_published(
            &Placement::all(&["d.ts", "d.mts", "d.cts"]),
            &source,
            &[("#a", "a: number", true), ("#b", "b: number", false)],
            &[],
        );
    }
}

#[test]
fn a_declaration_file_top_level_empty_export_list_keeps_everything_private() {
    for export in ["export {};", "export type {};"] {
        let source = format!("declare const a: number;\ndeclare const b: number;\n{export}\n");
        assert_published(
            &Placement::all(&["d.ts", "d.mts", "d.cts"]),
            &source,
            &[("#a", "a: number", false), ("#b", "b: number", false)],
            &[],
        );
    }
}

#[test]
fn a_declaration_file_top_level_export_alias_keeps_the_local_and_alias_public() {
    let source = "declare const a: number;\ndeclare const b: number;\nexport { a as c };\n";
    for placement in Placement::all(&["d.ts", "d.mts", "d.cts"]) {
        let exports = BTreeSet::from(["a".to_owned()]);
        let (declarations, published_owners) = placement.publish(source, &exports);
        assert_eq!(
            declarations,
            expected(
                source,
                &[
                    ("#a", "a: number", placement.entry),
                    ("#b", "b: number", false),
                    ("#c", "export { a as c };", placement.entry),
                ]
            ),
            "declarations of {placement:?}",
        );
        assert_eq!(published_owners, owners(&[]));
    }
}

#[test]
fn a_declaration_file_top_level_export_assignment_exports_only_what_it_names() {
    let source = "declare const a: number;\ndeclare const b: number;\nexport = a;\n";
    assert_published(
        &Placement::all(&["d.ts", "d.mts", "d.cts"]),
        source,
        &[("#a", "a: number", true), ("#b", "b: number", false)],
        &[],
    );
}

#[test]
fn a_declaration_file_namespace_export_keeps_implicit_exports() {
    let source =
        "export as namespace Lib;\nexport declare function f(): void;\ndeclare const x: number;\n";
    assert_published(
        &Placement::all(&["d.ts", "d.mts", "d.cts"]),
        source,
        &[
            ("#f", "function f(): void;", true),
            ("#x", "x: number", true),
        ],
        &[],
    );
}

#[test]
fn a_declaration_file_namespace_export_does_not_override_an_export_assignment() {
    let source = "export as namespace Lib;\ndeclare const a: number;\ndeclare const b: number;\nexport = a;\n";
    assert_published(
        &Placement::all(&["d.ts", "d.mts", "d.cts"]),
        source,
        &[("#a", "a: number", true), ("#b", "b: number", false)],
        &[],
    );
}

#[test]
fn a_declaration_file_top_level_default_export_exports_only_what_it_names() {
    let source = "declare const a: number;\ndeclare const b: number;\nexport default a;\n";
    assert_published(
        &Placement::all(&["d.ts", "d.mts", "d.cts"]),
        source,
        &[("#a", "a: number", true), ("#b", "b: number", false)],
        &[],
    );
}

#[test]
fn a_declaration_file_default_function_keeps_implicit_exports() {
    let source = "export default function f(): void;\ndeclare const x: number;\n";
    assert_published(
        &Placement::all(&["d.ts", "d.mts", "d.cts"]),
        source,
        &[
            ("#f", "function f(): void;", true),
            ("#x", "x: number", true),
        ],
        &[],
    );
}

#[test]
fn a_declaration_file_top_level_without_an_export_list_exports_everything() {
    let source =
        "declare const a: number;\ndeclare const b: number;\nexport declare const c: number;\n";
    assert_published(
        &Placement::all(&["d.ts", "d.mts", "d.cts"]),
        source,
        &[
            ("#a", "a: number", true),
            ("#b", "b: number", true),
            ("#c", "c: number", true),
        ],
        &[],
    );
}

#[test]
fn a_declaration_file_named_namespace_export_publishes_its_members() {
    for declare in ["declare ", ""] {
        let source = format!("{declare}namespace N {{ const a: number; }}\nexport {{ N }};\n");
        assert_published(
            &Placement::all(&["d.ts", "d.mts", "d.cts"]),
            &source,
            &[
                ("#N", "namespace N { const a: number; }", true),
                ("#N/a", "a: number", true),
            ],
            &[("#N", "#N/a")],
        );
    }
}

#[test]
fn a_declaration_file_named_namespace_alias_publishes_its_members() {
    for declare in ["declare ", ""] {
        let source = format!("{declare}namespace N {{ const a: number; }}\nexport {{ N as M }};\n");
        for placement in Placement::all(&["d.ts", "d.mts", "d.cts"]) {
            let exports = BTreeSet::from(["N".to_owned(), "N.a".to_owned()]);
            let (declarations, published_owners) = placement.publish(&source, &exports);
            assert_eq!(
                declarations,
                expected(
                    &source,
                    &[
                        ("#N", "namespace N { const a: number; }", placement.entry),
                        ("#N/a", "a: number", placement.entry),
                        ("#M", "export { N as M };", placement.entry),
                    ]
                ),
                "declarations of {placement:?}",
            );
            assert_eq!(published_owners, owners(&[("#N", "#N/a")]));
        }
    }
}

#[test]
fn an_unreached_typescript_augmentation_has_no_public_declarations() {
    for (manifest, module_public) in [
        (
            r#"{"name":"beacon","version":"1.0.0","exports":{".":{"types":"./index.d.ts"}}}"#,
            false,
        ),
        (
            r#"{"name":"beacon","version":"1.0.0","types":"index.d.ts"}"#,
            true,
        ),
    ] {
        let found = analyze(
            manifest,
            &[
                ("index.d.ts", "export {};\n"),
                (
                    "tests/augmentation.test.ts",
                    "import 'beacon';\ndeclare module \"beacon\" { interface X { m(): string } }\n",
                ),
            ],
        );
        found
            .publication()
            .validate_facts()
            .expect("valid augmentation facts");
        assert_eq!(
            public(
                &found,
                &["beacon/tests/augmentation.test.ts"],
                "tests/augmentation.test.ts",
            ),
            Some(module_public),
        );
        for name in [&["beacon"][..], &["beacon", "X"], &["beacon", "X", "m"]] {
            assert_eq!(
                public(&found, name, "tests/augmentation.test.ts"),
                Some(false),
                "the original augmentation declaration stays private: {name:?}"
            );
        }
    }
}

#[test]
fn an_entry_imported_typescript_augmentation_stays_public() {
    let manifest =
        r#"{"name":"beacon","version":"1.0.0","exports":{".":{"types":"./index.d.ts"}}}"#;
    for (entry, augmentation) in [
        ("import './augmentation';\n", "augmentation.d.ts"),
        ("import './bridge';\n", "augmentation.d.ts"),
        ("import './augmentation';\n", "augmentation.ts"),
    ] {
        let found = analyze(
            manifest,
            &[
                ("index.d.ts", entry),
                ("bridge.d.ts", "import './augmentation';\n"),
                (
                    augmentation,
                    "import 'beacon/sub';\ndeclare module \"beacon/sub\" { interface X { m(): string } }\n",
                ),
            ],
        );
        found
            .publication()
            .validate_facts()
            .expect("valid augmentation facts");
        for name in [
            &["beacon/sub"][..],
            &["beacon/sub", "X"],
            &["beacon/sub", "X", "m"],
        ] {
            assert_eq!(
                public(&found, name, augmentation),
                Some(true),
                "entry {entry:?} reaches {name:?}"
            );
        }
    }
}

#[test]
fn augmentation_1715_every_export_condition_is_a_root() {
    for (exports, first, second) in [
        (
            r#"{".":{"import":{"types":"./esm.d.ts"},"require":{"types":"./cjs.d.ts"}}}"#,
            "esm.d.ts",
            "cjs.d.ts",
        ),
        (
            r#"{"./*":{"import":{"types":"./esm/*.d.ts"},"require":{"types":"./cjs/*.d.ts"}}}"#,
            "esm/sub.d.ts",
            "cjs/sub.d.ts",
        ),
        (
            r#"{"./*":{"import":{"types":"./esm.d.ts"},"require":{"types":"./cjs.d.ts"}}}"#,
            "esm.d.ts",
            "cjs.d.ts",
        ),
        (
            r#"{"./sub":{"browser":{"types":"./esm.d.ts"},"default":"./cjs.d.ts"}}"#,
            "esm.d.ts",
            "cjs.d.ts",
        ),
        (
            r#"{"./sub":{"browser":{"types":"./esm.d.ts"},"default":"./cjs.d.ts"}}"#,
            "cjs.d.ts",
            "esm.d.ts",
        ),
    ] {
        let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","exports":{exports}}}"#);
        let found = analyze(
            &manifest,
            &[
                (first, "export {};\n"),
                (second, "import './augmentation';\n"),
                (
                    "augmentation.d.ts",
                    "export {}; declare module 'beacon/sub' { interface X {} }\n",
                ),
                (
                    "cjs/augmentation.d.ts",
                    "export {}; declare module 'beacon/sub' { interface X {} }\n",
                ),
            ],
        );
        let augmentation = if second.contains('/') {
            "cjs/augmentation.d.ts"
        } else {
            "augmentation.d.ts"
        };
        assert_eq!(
            public(&found, &["beacon/sub", "X"], augmentation),
            Some(true),
            "{manifest}"
        );
    }
}

#[test]
fn augmentation_1715_reference_paths_are_edges() {
    for directive in [
        "/// <reference path=\"bridge.d.ts\" />\n",
        "/// <reference path = 'bridge.d.ts'/>\n",
    ] {
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":{".":"./index.d.ts"}}"#,
            &[
                ("index.d.ts", directive),
                (
                    "bridge.d.ts",
                    "/// <reference path=\"./index.d.ts\" />\n/// <reference path=\"./augmentation.d.ts\" />\n",
                ),
                (
                    "augmentation.d.ts",
                    "export {}; declare module 'beacon/sub' { interface X {} }\n",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "X"], "augmentation.d.ts"),
            Some(true),
            "{directive}"
        );
    }
}

#[test]
fn augmentation_1715_relative_reference_types_are_edges() {
    for (reference, path) in [
        ("./globals", "entry/globals.d.ts"),
        ("./globals", "entry/globals/index.d.ts"),
        ("./globals.d.ts", "entry/globals.d.ts"),
        ("./globals.js", "entry/globals.d.ts"),
        ("../globals", "globals.d.ts"),
    ] {
        let directive = format!("/// <reference types=\"{reference}\" />\n");
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":"./entry/index.d.ts"}"#,
            &[
                ("entry/index.d.ts", &directive),
                (
                    path,
                    "export {}; declare module 'beacon/sub' { interface X {} }",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "X"], path),
            Some(true),
            "{reference} -> {path}"
        );
    }
}

#[test]
fn augmentation_1715_bare_reference_types_are_not_relative() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
        &[
            ("index.d.ts", "/// <reference types=\"globals\" />\n"),
            (
                "globals.d.ts",
                "export {}; declare module 'beacon/sub' { interface X {} }",
            ),
        ],
    );
    assert_eq!(
        public(&found, &["beacon/sub", "X"], "globals.d.ts"),
        Some(false)
    );
}

#[test]
fn augmentation_1715_extensionless_reference_path_is_an_edge() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
        &[
            ("index.d.ts", "/// <reference path=\"globals\" />\n"),
            (
                "globals.d.ts",
                "export {}; declare module 'beacon/sub' { interface X {} }",
            ),
        ],
    );
    assert_eq!(
        public(&found, &["beacon/sub", "X"], "globals.d.ts"),
        Some(true)
    );
}

#[test]
fn augmentation_1715_types_only_export_substitution_is_a_root() {
    for (runtime, declaration) in [
        ("index.js", "index.d.ts"),
        ("index.mjs", "index.d.mts"),
        ("index.cjs", "index.d.cts"),
    ] {
        for exports in [
            format!(r#"{{".":{{"import":"./{runtime}"}}}}"#),
            format!(r#"{{"./*":{{"import":"./dist/*{}"}}}}"#, &runtime[5..]),
        ] {
            let path = if exports.contains("dist/") {
                format!("dist/{declaration}")
            } else {
                declaration.to_owned()
            };
            let manifest = format!(r#"{{"name":"beacon","version":"1.0.0","exports":{exports}}}"#);
            let found = analyze(
                &manifest,
                &[(
                    &path,
                    "export {}; declare module 'beacon/sub' { interface X {} }",
                )],
            );
            assert_eq!(
                public(&found, &["beacon/sub", "X"], &path),
                Some(true),
                "{manifest}"
            );
        }
    }
}

#[test]
fn augmentation_1715_export_substitution_uses_extension_order() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","exports":{".":{"import":"./entry.js"}}}"#,
        &[
            (
                "entry.ts",
                "export {}; declare module 'beacon/sub' { interface First {} }",
            ),
            (
                "entry.tsx",
                "export {}; declare module 'beacon/sub' { interface Second {} }",
            ),
            (
                "entry.d.ts",
                "export {}; declare module 'beacon/sub' { interface Third {} }",
            ),
        ],
    );
    assert_eq!(
        public(&found, &["beacon/sub", "First"], "entry.ts"),
        Some(true)
    );
    assert_eq!(
        public(&found, &["beacon/sub", "Second"], "entry.tsx"),
        Some(false)
    );
    assert_eq!(
        public(&found, &["beacon/sub", "Third"], "entry.d.ts"),
        Some(false)
    );
}

#[test]
fn augmentation_1715_types_versions_missing_target_tries_later_pattern() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","exports":"./modern.d.ts","typesVersions":{"*":{"feature/*":["missing.d.ts","legacy/*.d.ts"]}}}"#,
        &[
            ("modern.d.ts", "export {};"),
            (
                "legacy/sub.d.ts",
                "export {}; declare module 'beacon/sub' { interface X {} }",
            ),
        ],
    );
    assert_eq!(
        public(&found, &["beacon/sub", "X"], "legacy/sub.d.ts"),
        Some(true)
    );
}

#[test]
fn augmentation_1715_reference_paths_require_leading_comments() {
    for source in [
        "export {};\n/// <reference path=\"augmentation.d.ts\" />\n",
        "const text = '/// <reference path=\"augmentation.d.ts\" />';\nexport {};\n",
        "/* /// <reference path=\"augmentation.d.ts\" /> */\nexport {};\n",
        "/// <reference path=\"../augmentation.d.ts\" />\n",
    ] {
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
            &[
                ("index.d.ts", source),
                (
                    "augmentation.d.ts",
                    "export {}; declare module 'beacon/sub' { interface X {} }",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "X"], "augmentation.d.ts"),
            Some(false),
            "{source}"
        );
    }
}

#[test]
fn augmentation_1715_types_versions_with_exports_are_roots() {
    for (mapping, entry) in [
        (r#"{"*":["ts5.6/*"]}"#, "ts5.6/index.d.ts"),
        (
            r#"{"feature":["ts5.6/feature.d.ts"]}"#,
            "ts5.6/feature.d.ts",
        ),
        (
            r#"{"*":["ts5.6/fixed.d.ts"],"index.d.ts":["ts5.6/special.d.ts"]}"#,
            "ts5.6/fixed.d.ts",
        ),
    ] {
        let manifest = format!(
            r#"{{"name":"beacon","version":"1.0.0","exports":{{".":{{"types":"./modern.d.ts"}}}},"types":"index.d.ts","typesVersions":{{"<=5.6":{mapping}}}}}"#
        );
        let found = analyze(
            &manifest,
            &[
                ("modern.d.ts", "export {};\n"),
                (entry, "import './augmentation';\n"),
                (
                    "ts5.6/augmentation.d.ts",
                    "export {}; declare module 'beacon/sub' { interface X {} }\n",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "X"], "ts5.6/augmentation.d.ts"),
            Some(true),
            "{manifest}"
        );
    }
}

#[test]
fn augmentation_1715_observation_filtered_entries_are_roots() {
    use super::fixture;
    use crate::{ExactPackageInput, ExactPackageLimits, ModuleObservation, PackageSource};
    use rift_core::ProjectPath;
    let mut package = fixture::identity();
    package.manager = "npm".to_owned();
    package.registry = "registry.npmjs.org".to_owned();
    let owner = package.namespace().expect("owner");
    let origin = fixture::origin(&package);
    let texts = [
        (
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","exports":{".":{"import":{"types":"./static.d.ts","default":"./entry.js"},"require":{"types":"./observed.d.ts","default":"./entry.cjs"}}}}"#,
        ),
        (
            "static.d.ts",
            "import './augmentation'; export declare function load(): void;",
        ),
        ("observed.d.ts", "export declare function load(): void;"),
        ("entry.js", "export function load() {}"),
        ("entry.cjs", "exports.load = function () {};"),
        (
            "augmentation.d.ts",
            "export {}; declare module 'beacon/sub' { interface X {} }",
        ),
    ];
    let paths = texts
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("path"))
        .collect::<Vec<_>>();
    let sources = paths
        .iter()
        .zip(texts)
        .map(|(path, (_, text))| PackageSource::new(path, text))
        .collect::<Vec<_>>();
    let declarations = [sources[2]];
    let conditions = [
        rift_syntax::EcmaScriptPackageCondition::Node.as_str(),
        rift_syntax::EcmaScriptPackageCondition::Require.as_str(),
    ];
    let observations = [ModuleObservation::new(
        "beacon",
        sources[4],
        &declarations,
        &conditions,
    )];
    let language = rift_syntax::ShippedLanguage::JavaScript.language();
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(20, 16384),
    )
    .expect("input")
    .with_modules(&observations)
    .expect("observations");
    let found = super::PackageAnalyzer::analyze(input, 1).expect("analysis");
    assert_eq!(
        public(&found, &["beacon/sub", "X"], "augmentation.d.ts"),
        Some(true)
    );
}

#[test]
fn unreached_typescript_ambient_scripts_keep_their_public_declarations() {
    for manifest in [
        r#"{"name":"beacon","version":"1.0.0","types":"index.d.ts"}"#,
        r#"{"name":"beacon","version":"1.0.0","types":"index.d.ts","typesVersions":{"<=5.6":{"*":["ts5.6/*"]}}}"#,
    ] {
        let found = analyze(
            manifest,
            &[
                (
                    "index.d.ts",
                    "// Ambient declarations are supplied in separate files.\n",
                ),
                (
                    "ambient.d.ts",
                    "declare module \"beacon/sub\" { interface X { m(): string } }\n",
                ),
                (
                    "ts5.6/ambient.d.ts",
                    "declare module \"beacon/versioned\" { interface Y { n(): number } }\n",
                ),
            ],
        );
        found
            .publication()
            .validate_facts()
            .expect("valid ambient facts");
        for (module, interface, method, file) in [
            ("beacon/sub", "X", "m", "ambient.d.ts"),
            ("beacon/versioned", "Y", "n", "ts5.6/ambient.d.ts"),
        ] {
            for name in [
                vec![module],
                vec![module, interface],
                vec![module, interface, method],
            ] {
                assert_eq!(
                    public(&found, &name, file),
                    Some(true),
                    "{manifest} keeps {name:?} public"
                );
            }
        }
        assert_eq!(
            found
                .publication()
                .declarations
                .iter()
                .filter(|row| row.public)
                .count(),
            6
        );
    }
}

#[test]
fn types_versions_entries_load_their_typescript_augmentations() {
    let manifest = r#"{"name":"beacon","version":"1.0.0","types":"index.d.ts","typesVersions":{"<=5.6":{"*":["ts5.6/*"]}}}"#;
    let found = analyze(
        manifest,
        &[
            ("index.d.ts", "import './aug';\n"),
            (
                "aug.d.ts",
                "export {}; declare module \"beacon/sub\" { interface X {} }\n",
            ),
            ("ts5.6/index.d.ts", "import './aug';\n"),
            (
                "ts5.6/aug.d.ts",
                "export {}; declare module \"beacon/versioned\" { interface Y {} }\n",
            ),
        ],
    );
    found
        .publication()
        .validate_facts()
        .expect("valid augmentation facts");
    for (module, name, file) in [
        ("beacon/sub", "X", "aug.d.ts"),
        ("beacon/versioned", "Y", "ts5.6/aug.d.ts"),
    ] {
        assert_eq!(public(&found, &[module, name], file), Some(true), "{file}");
    }
}

#[test]
fn an_unreached_augmentation_keeps_the_files_own_exports_public() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","types":"index.d.ts"}"#,
        &[
            ("index.d.ts", "export {};\n"),
            (
                "lib/x.d.ts",
                concat!(
                    "export interface Foo {}\n",
                    "export { Foo as Bar };\n",
                    "export { Y as Z } from './y';\n",
                    "declare module \"beacon/sub\" { interface X { m(): string } type A = X; }\n",
                ),
            ),
            ("lib/y.d.ts", "export interface Y {}\n"),
        ],
    );
    found
        .publication()
        .validate_facts()
        .expect("valid mixed module facts");
    let names = [
        vec!["beacon/lib/x.d.ts"],
        vec!["beacon/lib/x.d.ts", "Foo"],
        vec!["beacon/lib/x.d.ts", "Bar"],
        vec!["beacon/lib/x.d.ts", "Z"],
        vec!["beacon/sub"],
        vec!["beacon/sub", "X"],
        vec!["beacon/sub", "X", "m"],
        vec!["beacon/sub", "A"],
    ];
    assert_eq!(
        names.map(|name| public(&found, &name, "lib/x.d.ts")),
        [
            Some(true),
            Some(true),
            Some(true),
            Some(true),
            Some(false),
            Some(false),
            Some(false),
            Some(false),
        ],
    );
}

#[test]
fn augmentation_1721_relative_import_uses_first_candidate() {
    for (specifier, first, second) in [
        ("./g", "g.ts", "g.d.ts"),
        ("./g", "g.d.ts", "g/index.d.ts"),
        ("./g.jsx", "g.tsx", "g.ts"),
        ("./g.js", "g.ts", "g.tsx"),
        ("./g.mjs", "g.mts", "g.d.mts"),
        ("./g.cjs", "g.cts", "g.d.cts"),
    ] {
        let source = format!("import '{specifier}';");
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
            &[
                ("index.d.ts", &source),
                (
                    first,
                    "export {}; declare module 'beacon/sub' { interface First {} }",
                ),
                (
                    second,
                    "export {}; declare module 'beacon/sub' { interface Second {} }",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "First"], first),
            Some(true),
            "{specifier}"
        );
        assert_eq!(
            public(&found, &["beacon/sub", "Second"], second),
            Some(false),
            "{specifier}"
        );
    }
}

#[test]
fn augmentation_1721_reference_types_uses_first_declaration() {
    for second in ["g.ts", "g/index.d.ts", "g/package.json"] {
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
            &[
                ("index.d.ts", "/// <reference types=\"./g\" />\n"),
                (
                    "g.d.ts",
                    "export {}; declare module 'beacon/sub' { interface First {} }",
                ),
                (
                    second,
                    if second == "g/package.json" {
                        "{}"
                    } else {
                        "export {}; declare module 'beacon/sub' { interface Second {} }"
                    },
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "First"], "g.d.ts"),
            Some(true),
            "{second}"
        );
        if second != "g/package.json" {
            assert_eq!(
                public(&found, &["beacon/sub", "Second"], second),
                Some(false),
                "{second}"
            );
        }
    }
}

#[test]
fn augmentation_1721_jsx_export_uses_tsx_before_ts() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","exports":"./g.jsx"}"#,
        &[
            (
                "g.tsx",
                "export {}; declare module 'beacon/sub' { interface First {} }",
            ),
            (
                "g.ts",
                "export {}; declare module 'beacon/sub' { interface Second {} }",
            ),
        ],
    );
    assert_eq!(
        public(&found, &["beacon/sub", "First"], "g.tsx"),
        Some(true)
    );
    assert_eq!(
        public(&found, &["beacon/sub", "Second"], "g.ts"),
        Some(false)
    );
}

#[test]
fn augmentation_1721_reference_types_prefers_file_to_directory() {
    let found = analyze(
        r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
        &[
            ("index.d.ts", "/// <reference types=\"./g\" />\n"),
            (
                "g.d.ts",
                "export {}; declare module 'beacon/sub' { interface First {} }",
            ),
            (
                "g/index.d.ts",
                "export {}; declare module 'beacon/sub' { interface Second {} }",
            ),
        ],
    );
    assert_eq!(
        public(&found, &["beacon/sub", "First"], "g.d.ts"),
        Some(true)
    );
    assert_eq!(
        public(&found, &["beacon/sub", "Second"], "g/index.d.ts"),
        Some(false)
    );
}

#[test]
fn augmentation_1721_folder_manifest_precedes_index() {
    for directive in ["/// <reference types=\"./g\" />\n", "import './g';"] {
        for (manifest, target) in [
            (r#"{"types":"lib.d.ts"}"#, "g/lib.d.ts"),
            (r#"{"typings":"lib.d.ts"}"#, "g/lib.d.ts"),
            (r#"{"main":"lib.js"}"#, "g/lib.d.ts"),
            (r#"{"main":"lib.mjs"}"#, "g/lib.d.mts"),
            (r#"{"main":"lib.cjs"}"#, "g/lib.d.cts"),
        ] {
            let found = analyze(
                r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
                &[
                    ("index.d.ts", directive),
                    ("g/package.json", manifest),
                    (
                        target,
                        "export {}; declare module 'beacon/sub' { interface First {} }",
                    ),
                    (
                        "g/index.d.ts",
                        "export {}; declare module 'beacon/sub' { interface Second {} }",
                    ),
                ],
            );
            assert_eq!(
                public(&found, &["beacon/sub", "First"], target),
                Some(true),
                "{directive}: {manifest}"
            );
            assert_eq!(
                public(&found, &["beacon/sub", "Second"], "g/index.d.ts"),
                Some(false),
                "{directive}: {manifest}"
            );
        }
    }
}

#[test]
fn augmentation_1721_reference_types_substitutes_written_typescript_extension() {
    for (specifier, target) in [
        ("./g.ts", "g.d.ts"),
        ("./g.tsx", "g.d.ts"),
        ("./g.mts", "g.d.mts"),
        ("./g.cts", "g.d.cts"),
    ] {
        let source = format!("/// <reference types=\"{specifier}\" />\n");
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
            &[
                ("index.d.ts", &source),
                (
                    target,
                    "export {}; declare module 'beacon/sub' { interface First {} }",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "First"], target),
            Some(true),
            "{specifier}"
        );
    }
}

#[test]
fn augmentation_1721_import_substitutes_written_declaration_extension() {
    for (specifier, first, second) in [
        ("./g.d.ts", "g.ts", "g.d.ts"),
        ("./g.ts", "g.tsx", "g.d.ts"),
        ("./g.tsx", "g.tsx", "g.ts"),
        ("./g.d.mts", "g.mts", "g.d.mts"),
        ("./g.d.cts", "g.cts", "g.d.cts"),
    ] {
        let source = format!("import '{specifier}';");
        let found = analyze(
            r#"{"name":"beacon","version":"1.0.0","exports":"./index.d.ts"}"#,
            &[
                ("index.d.ts", &source),
                (
                    first,
                    "export {}; declare module 'beacon/sub' { interface First {} }",
                ),
                (
                    second,
                    "export {}; declare module 'beacon/sub' { interface Second {} }",
                ),
            ],
        );
        assert_eq!(
            public(&found, &["beacon/sub", "First"], first),
            Some(true),
            "{specifier}"
        );
        assert_eq!(
            public(&found, &["beacon/sub", "Second"], second),
            Some(false),
            "{specifier}"
        );
    }
}
