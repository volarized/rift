//! Targets owned by dependencies and standard libraries.

use std::collections::BTreeSet;

use super::resolution;
use crate::static_resolution::StaticResolution;
use rift_core::ReferenceRole;
use rift_protocol::read::EdgeKind;

fn targets(result: &StaticResolution, role: ReferenceRole) -> BTreeSet<&str> {
    result
        .external
        .iter()
        .filter(|occurrence| occurrence.role == role)
        .map(|occurrence| occurrence.target.as_str())
        .collect()
}

const CARGO: &str = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n\
                     [dependencies]\nserde_json = \"1\"\nrenamed = { package = \"real-name\", version = \"1\" }\n\
                     sibling = { path = \"../sibling\" }\n";

#[test]
fn rust_sites_name_registry_crates_and_the_standard_library() {
    let source = "use std::fmt;\nuse serde_json::to_string;\n\
                  pub struct Task;\n\
                  impl fmt::Display for Task {\n    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) }\n}\n\
                  pub fn encode() -> String { to_string(&1).unwrap() }\n\
                  pub fn build() { let _ = Vec::<u8>::new(); let _ = renamed::open(); let _ = sibling::open(); }\n\
                  pub fn value() { serde_json::from_str::<u8>(\"1\").ok(); }\n\
                  pub fn draw(value: u8, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n    fmt::Display::fmt(&value, f)\n}\n";
    let result = resolution("rust", &[("src/lib.rs", source)], &[("Cargo.toml", CARGO)]);
    let calls = targets(&result, ReferenceRole::Call);
    assert!(
        calls.contains("rift://symbol/rust/serde_json#to_string"),
        "{calls:?}"
    );
    assert!(calls.contains("rift://symbol/rust/real_name#open"));
    assert!(calls.contains("rift://symbol/rust/alloc/vec#Vec/new"));
    assert!(calls.contains("rift://symbol/rust/core/result#Result/Ok"));
    assert!(calls.contains("rift://symbol/rust/std/fmt#Display/fmt"));
    assert!(!calls.iter().any(|target| target.contains("sibling")));
    let imports = targets(&result, ReferenceRole::Import);
    assert_eq!(imports, BTreeSet::from(["rift://symbol/rust/std/fmt"]));
    let implemented = result
        .external
        .iter()
        .filter(|occurrence| occurrence.edge_kind == Some(EdgeKind::Implements))
        .map(|occurrence| {
            (
                occurrence
                    .edge_from
                    .as_ref()
                    .map(rift_protocol::identity::SymbolAddress::as_str),
                occurrence.target.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        implemented,
        [(
            Some("rift://symbol/rust/fixture#Task"),
            "rift://symbol/rust/std/fmt#Display"
        )]
    );
    assert!(
        result
            .external
            .iter()
            .all(|occurrence| !occurrence.declared)
    );
}

#[test]
fn rust_root_declared_by_a_selected_source_names_no_dependency() {
    let result = resolution(
        "rust",
        &[
            (
                "src/lib.rs",
                "mod serde_json;\nmod core { pub fn start() {} }\n\
                 pub fn run() { serde_json::missing(); core::absent(); }\n",
            ),
            ("src/serde_json.rs", "pub fn to_string() {}\n"),
        ],
        &[("Cargo.toml", CARGO)],
    );
    assert!(result.external.is_empty(), "{:?}", result.external);
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&2));
}

#[test]
fn python_sites_name_distributions_builtins_and_standard_modules() {
    let source = "import os\nimport json as codec\nfrom greeting.core import greet, Base\n\
                  import unknown_module\nfrom .sibling import near\n\n\
                  class Child(Base):\n    pass\n\n\
                  def hello(items):\n    greet()\n    codec.dumps(items)\n    os.path.join('a', 'b')\n\
                  \x20   unknown_module.run()\n    return len(items)\n";
    let result = resolution(
        "python",
        &[("app/main.py", source), ("app/sibling.py", "near = 1\n")],
        &[(
            "pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"1\"\ndependencies = [\"Greeting>=1.0\", \"local @ file:///x\"]\n",
        )],
    );
    let calls = targets(&result, ReferenceRole::Call);
    assert_eq!(
        calls,
        BTreeSet::from([
            "rift://symbol/python/greeting/core#greet",
            "rift://symbol/python/builtins#len",
            "rift://symbol/python/json#dumps",
            "rift://symbol/python/os/path#join",
        ])
    );
    let imports = targets(&result, ReferenceRole::Import);
    assert!(imports.contains("rift://symbol/python/os"));
    assert!(imports.contains("rift://symbol/python/json"));
    assert!(imports.contains("rift://symbol/python/greeting/core#Base"));
    let extended = result
        .external
        .iter()
        .filter(|occurrence| occurrence.edge_kind == Some(EdgeKind::Extends))
        .map(|occurrence| occurrence.target.as_str())
        .collect::<Vec<_>>();
    assert_eq!(extended, ["rift://symbol/python/greeting/core#Base"]);
}

#[test]
fn test_python_dotted_imports_retain_same_name_alias_targets() {
    let source = "import http.client as http\nimport http.server as server\n\
                  def run(): return http.HTTPConnection('host'), server.HTTPServer()\n";
    let result = resolution("python", &[("app/main.py", source)], &[]);
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from([
            "rift://symbol/python/http/client",
            "rift://symbol/python/http/server",
        ]),
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from([
            "rift://symbol/python/http/client#HTTPConnection",
            "rift://symbol/python/http/server#HTTPServer",
        ]),
    );
}

#[test]
fn test_python_dotted_imports_resolve_authored_external_module_paths() {
    let source = "import http.client\nimport http.cookies\nimport unknown_module.sub\n\
                  def run():\n    http.client.HTTPConnection('host')\n\
                  \x20   http.cookies.SimpleCookie()\n    unknown_module.sub.run()\n\
                  def shadowed(http): return http.client.unknown()\n";
    let result = resolution("python", &[("app/main.py", source)], &[]);
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from([
            "rift://symbol/python/http/client",
            "rift://symbol/python/http/cookies",
        ]),
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from([
            "rift://symbol/python/http/client#HTTPConnection",
            "rift://symbol/python/http/cookies#SimpleCookie",
        ]),
    );
}

#[test]
fn typescript_sites_name_packages_and_node_modules() {
    let source = "import { z, ZodType } from \"zod\";\nimport * as fs from \"node:fs\";\n\
                  import parse from \"@scope/parser/sub\";\nimport { near } from \"./near\";\n\
                  import { hidden } from \"undeclared\";\nimport { other } from \"aliased\";\n\
                  export class Shape implements ZodType {}\n\
                  export function build() { z.string(); fs.readFileSync(\"a\"); parse(); hidden(); other(); near(); }\n";
    let result = resolution(
        "typescript",
        &[
            ("src/app.ts", source),
            ("src/near.ts", "export function near() {}\n"),
        ],
        &[(
            "package.json",
            "{\"name\":\"app\",\"dependencies\":{\"zod\":\"^4\",\"@scope/parser\":\"1.0.0\",\
             \"aliased\":\"npm:real@^2\",\"linked\":\"workspace:*\"}}",
        )],
    );
    let calls = targets(&result, ReferenceRole::Call);
    assert_eq!(
        calls,
        BTreeSet::from([
            "rift://symbol/javascript/@scope/parser/sub#default",
            "rift://symbol/javascript/real#other",
            "rift://symbol/javascript/zod#z/string",
            "rift://symbol/javascript/fs#readFileSync",
        ])
    );
    let imports = targets(&result, ReferenceRole::Import);
    assert!(imports.contains("rift://symbol/javascript/zod#ZodType"));
    assert!(!imports.iter().any(|target| target.contains("undeclared")));
    let implemented = result
        .external
        .iter()
        .filter(|occurrence| occurrence.edge_kind == Some(EdgeKind::Implements))
        .map(|occurrence| occurrence.target.as_str())
        .collect::<Vec<_>>();
    assert_eq!(implemented, ["rift://symbol/javascript/zod#ZodType"]);
    assert!(
        result
            .omitted
            .get(&EdgeKind::Calls)
            .is_some_and(|count| *count >= 1)
    );
}

#[test]
fn typescript_type_uses_name_external_imports_after_local_resolution() {
    let source = r#"import type { ZodType as Imported } from "shape";
import type * as node from "node:util";
import type * as sibling from "./near";
import type { Missing } from "undeclared";
import type { Linked } from "linked";
import type { ZodType as Contested } from "shape";
import type { Missing as Contested } from "undeclared";
export type Schema = Imported;
export type Encoder = node.TextEncoder;
export type Neighbor = sibling.Local;
export type Unknown = Missing | Linked;
export type Ambiguous = Contested;
export type ValueQuery = typeof Imported;
export function scoped<Imported>(value: Imported): Imported { return value; }
"#;
    let sources = [
        ("index.ts", source),
        ("near.ts", "export interface Local {}\n"),
    ];
    let metadata = [(
        "package.json",
        r#"{"name":"app","dependencies":{"shape":"npm:zod@^4","linked":"workspace:*"}}"#,
    )];
    let result = resolution("typescript", &sources, &metadata);
    let external = result
        .external
        .iter()
        .filter(|occurrence| occurrence.role == ReferenceRole::Type)
        .map(|occurrence| {
            let range = occurrence.binding.range();
            let start = usize::try_from(range.start()).expect("type use start");
            let end = usize::try_from(range.end()).expect("type use end");
            (start, &source[start..end], occurrence.target.as_str())
        })
        .collect::<BTreeSet<_>>();
    let schema = source.find("= Imported;").expect("schema type") + 2;
    let encoder = source.find("node.TextEncoder").expect("namespace type");
    assert_eq!(
        external,
        BTreeSet::from([
            (schema, "Imported", "rift://symbol/javascript/zod#ZodType",),
            (
                encoder,
                "node.TextEncoder",
                "rift://symbol/javascript/util#TextEncoder",
            ),
        ])
    );
    assert!(result.occurrences.iter().any(|occurrence| {
        occurrence.role == ReferenceRole::Type
            && matches!(&occurrence.target, rift_provider::NormalizedTarget::Symbol(id)
                if id.as_str() == "rift://symbol/typescript/near#Local")
    }));
    // `Missing`, `Linked`, and the ambiguous `Contested` name no owner.
    assert_eq!(result.omitted.get(&EdgeKind::HasType), Some(&3));
}

#[test]
fn python_annotation_sites_name_owned_types_without_crossing_generic_bindings() {
    let source = "from greeting import Base, T\nimport greeting as pkg\nclass Holder:\n    item: Base\n    other: pkg.Base\n\ndef generic[T](value: T) -> T:\n    pass\n";
    let result = resolution(
        "python",
        &[("app.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['greeting']\n",
        )],
    );
    let types = targets(&result, ReferenceRole::Type);
    assert!(
        types.contains("rift://symbol/python/greeting#Base"),
        "{types:?}"
    );
    assert!(
        !types.contains("rift://symbol/python/greeting#T"),
        "{types:?}"
    );
}

/// Targets of one role with the source text of each site.
fn sites<'a>(
    result: &'a StaticResolution,
    role: ReferenceRole,
    source: &'a str,
) -> BTreeSet<(&'a str, &'a str)> {
    result
        .external
        .iter()
        .filter(|occurrence| occurrence.role == role)
        .filter_map(|occurrence| {
            let range = occurrence.binding.range();
            let start = usize::try_from(range.start()).ok()?;
            let end = usize::try_from(range.end()).ok()?;
            Some((source.get(start..end)?, occurrence.target.as_str()))
        })
        .collect()
}

const ZOD: &str = "{\"name\":\"app\",\"dependencies\":{\"zod\":\"^4\"}}";

#[test]
fn ecmascript_module_imports_and_reexports_name_the_package_module() {
    let source = "import * as z from \"zod\";\nimport * as lost from \"undeclared\";\n\
                  export * from \"zod\";\nexport { ZodError as Failure } from \"zod\";\n\
                  export * as all from \"zod\";\nexport { gone } from \"undeclared\";\n";
    let result = resolution(
        "typescript",
        &[("src/app.ts", source)],
        &[("package.json", ZOD)],
    );
    let module = "rift://symbol/javascript/zod";
    assert_eq!(
        sites(&result, ReferenceRole::Import, source),
        BTreeSet::from([
            ("z", module),
            ("export * from \"zod\";", module),
            ("export { ZodError as Failure } from \"zod\";", module),
            ("ZodError", "rift://symbol/javascript/zod#ZodError"),
            ("export * as all from \"zod\";", module),
        ])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Imports), Some(&2));
    assert!(result.external.iter().all(|occurrence| {
        occurrence
            .edge_from
            .as_ref()
            .is_some_and(|from| from.as_str() == "rift://symbol/typescript/src/app")
    }));
}

#[test]
fn commonjs_requires_name_the_package_module_and_its_members() {
    let source = "const zod = require(\"zod\");\nconst { parse } = require(\"zod\");\n\
                  function run() { zod.object(parse(1)); }\n";
    let result = resolution(
        "javascript",
        &[("src/app.cjs", source)],
        &[("package.json", ZOD)],
    );
    let prefix = "rift://symbol/javascript/zod";
    assert_eq!(
        sites(&result, ReferenceRole::Import, source),
        BTreeSet::from([
            ("zod", prefix),
            ("parse", format!("{prefix}#parse").as_str()),
        ])
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from([
            format!("{prefix}#object").as_str(),
            format!("{prefix}#parse").as_str(),
        ])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Imports), None);
}

#[test]
fn value_accesses_of_imports_name_dependency_declarations() {
    let source = "import { limit, schema } from \"zod\";\nimport { lost } from \"undeclared\";\n\
                  export function run(local) { const held = limit; return [schema.shape, lost, local, undefined]; }\n";
    let result = resolution(
        "javascript",
        &[("src/app.mjs", source)],
        &[("package.json", ZOD)],
    );
    let prefix = "rift://symbol/javascript/zod";
    let reads = sites(&result, ReferenceRole::Read, source);
    assert!(reads.contains(&("limit", format!("{prefix}#limit").as_str())));
    assert!(reads.contains(&("schema.shape", format!("{prefix}#schema/shape").as_str())));
    assert_eq!(
        result.omitted.get(&EdgeKind::Reads),
        Some(&1),
        "only the import without an owner is left out: {reads:?}"
    );

    let source = "import settings\nimport greeting.core\nfrom greeting import core as alias\n\n\
                  def run(value):\n    greeting.core.state = alias.LIMIT\n    return settings.DEBUG\n";
    let result = resolution(
        "python",
        &[("app.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['greeting']\n",
        )],
    );
    let prefix = "rift://symbol/python/greeting/core";
    let reads = sites(&result, ReferenceRole::Read, source);
    assert!(reads.contains(&("alias.LIMIT", format!("{prefix}#LIMIT").as_str())));
    assert!(
        sites(&result, ReferenceRole::Write, source)
            .contains(&("greeting.core.state", format!("{prefix}#state").as_str()))
    );
    assert_eq!(result.omitted.get(&EdgeKind::Reads), Some(&1));
    assert!(
        result
            .external
            .iter()
            .filter(|occurrence| occurrence.role != ReferenceRole::Import)
            .all(|occurrence| occurrence
                .edge_from
                .as_ref()
                .is_some_and(|from| from.as_str() == "rift://symbol/python/app#run"))
    );
}

#[test]
fn python_dotted_and_repeated_imports_spell_one_root() {
    let source = "import os\nimport os.path\nimport xml.dom\nimport json\nimport greeting as json\n\n\
                  def run():\n    os.path.join('a', 'b')\n    xml.dom.minidom()\n    json.dumps()\n";
    let result = resolution(
        "python",
        &[("app.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['greeting']\n",
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from([
            "rift://symbol/python/os/path#join",
            "rift://symbol/python/xml/dom#minidom",
        ])
    );
    assert!(targets(&result, ReferenceRole::Import).contains("rift://symbol/python/xml/dom"));
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&1));
}

/// The call targets of one module of a project that depends on `greeting`.
fn python_calls(source: &str) -> Vec<String> {
    let result = resolution(
        "python",
        &[("app.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['greeting']\n",
        )],
    );
    targets(&result, ReferenceRole::Call)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[test]
fn python_literal_calls_keep_the_builtin_receiver_when_str_is_shadowed() {
    assert_eq!(
        python_calls("def show(str, parts):\n    return '{}'.format(\".\".join(parts))\n"),
        [
            "rift://symbol/python/builtins#str/format",
            "rift://symbol/python/builtins#str/join"
        ]
    );
    for call in [
        "b''.join(parts)",
        "''.missing()",
        "''.factory().join(parts)",
    ] {
        assert!(python_calls(call).is_empty(), "{call}");
    }
}

#[test]
fn python_members_below_a_standard_module_are_called() {
    for (source, expected) in [
        ("import os\nos.path.join('a')\n", "os/path#join"),
        ("import os\nos.environ.get('a')\n", "os#environ/get"),
        ("import sys\nsys.stdout.write('a')\n", "sys#stdout/write"),
        (
            "import sys\nsys.platform.startswith('a')\n",
            "sys#platform/startswith",
        ),
        // The same member through its own import has the same address.
        (
            "from os import environ\nenviron.get('a')\n",
            "os#environ/get",
        ),
        ("import os.path\nos.environ.get('a')\n", "os#environ/get"),
        (
            "import os as system\nsystem.path.join('a')\n",
            "os/path#join",
        ),
        (
            "try: import os\nexcept ImportError: import os\nos.environ.get('a')\n",
            "os#environ/get",
        ),
        (
            "import datetime\ndatetime.datetime.now()\n",
            "datetime#datetime/now",
        ),
        (
            "import sys\nsys.stdout.buffer.write(b'a')\n",
            "sys#stdout/buffer/write",
        ),
        // Every import form reaches the functions of `os.path` at one address.
        ("from os import path\npath.join('a')\n", "os/path#join"),
        ("from os import path as p\np.join('a')\n", "os/path#join"),
        ("import os.path as p\np.join('a')\n", "os/path#join"),
        (
            "from os import path\npath.sep.join('a')\n",
            "os/path#sep/join",
        ),
    ] {
        assert_eq!(
            python_calls(source),
            [format!("rift://symbol/python/{expected}")],
            "{source}"
        );
    }
}

#[test]
fn python_names_below_a_package_need_an_import_of_the_module() {
    for source in [
        // A distribution and a standard package can hold a module of the name.
        "import greeting\ngreeting.core.greet()\n",
        "import xml\nxml.dom.parse()\n",
        "import json\njson.decoder.JSONDecoder()\n",
        // The parameter hides the module.
        "import os\ndef run(os): os.path.join('a')\n",
    ] {
        assert_eq!(python_calls(source), Vec::<String>::new(), "{source}");
    }
    assert_eq!(
        python_calls("import xml.dom\nxml.dom.parse()\n"),
        ["rift://symbol/python/xml/dom#parse"]
    );
}

#[test]
fn python_root_declared_by_a_selected_source_names_no_runtime() {
    let result = resolution(
        "python",
        &[
            (
                "app.py",
                "import types\nimport email\n\ndef run():\n    types.absent()\n    email.absent()\n",
            ),
            ("types.py", "present = 1\n"),
            ("email/__init__.py", ""),
            ("email/inner.py", "value = 1\n"),
        ],
        &[],
    );
    assert!(result.external.is_empty(), "{:?}", result.external);
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&2));
}

#[test]
fn wildcard_imports_name_their_module_and_leave_names_under_them_unnamed() {
    let source = "from greeting import *\n\ndef run(items):\n    return len(items)\n";
    let result = resolution(
        "python",
        &[("app.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['greeting']\n",
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from(["rift://symbol/python/greeting"])
    );
    assert!(targets(&result, ReferenceRole::Call).is_empty());
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&1));

    let source = "use serde_json::*;\nuse absent::*;\npub fn run() { to_string(&1); }\n";
    let result = resolution("rust", &[("src/lib.rs", source)], &[("Cargo.toml", CARGO)]);
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from(["rift://symbol/rust/serde_json"])
    );
    assert!(targets(&result, ReferenceRole::Call).is_empty());
    assert_eq!(result.omitted.get(&EdgeKind::Imports), Some(&1));
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&1));
}

#[test]
fn one_target_has_one_language_in_every_file_that_spells_it() {
    let source = "import { parse } from \"zod\";\nimport { plain } from \"plain\";\n\
                  import { typed } from \"typed\";\n\
                  import { readFileSync } from \"node:fs\";\nimport fs, * as all from \"fs\";\n\
                  export function run() { parse(); plain(); typed(); readFileSync(\"a\"); fs.readFileSync(\"a\"); all.readFileSync(\"a\"); }\n";
    let result = resolution(
        "typescript",
        &[("src/app.ts", source), ("src/other.mjs", source)],
        &[
            (
                "package.json",
                "{\"name\":\"app\",\"dependencies\":{\"zod\":\"^4\",\"plain\":\"^1\",\"typed\":\"^1\"}}",
            ),
            (
                "node_modules/zod/package.json",
                "{\"name\":\"zod\",\"exports\":{\".\":{\"types\":\"./index.d.mts\",\"import\":[\"./index.mts\"]}}}",
            ),
            // Declarations describe types alone: the JavaScript entry decides the target.
            (
                "node_modules/typed/package.json",
                "{\"name\":\"typed\",\"types\":\"./index.d.ts\",\"main\":\"./index.js\"}",
            ),
            (
                "node_modules/plain/package.json",
                "{\"name\":\"plain\",\"main\":\"index.js\"}",
            ),
        ],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from([
            "rift://symbol/javascript/plain#plain",
            "rift://symbol/javascript/typed#typed",
            "rift://symbol/javascript/zod#parse",
            "rift://symbol/javascript/fs#readFileSync",
        ])
    );
}

#[test]
fn packages_of_the_selection_and_other_sources_name_no_registry() {
    let source = "import { known } from \"member\";\nimport buffer from \"buffer/\";\n\
                  export function run() { known(); buffer(); }\n";
    let result = resolution(
        "typescript",
        &[("src/app.ts", source)],
        &[
            (
                "package.json",
                "{\"name\":\"app\",\"dependencies\":{\"member\":\"1.0.0\",\"buffer\":\"6.0.0\"}}",
            ),
            (
                "packages/member/package.json",
                "{\"name\":\"member\",\"version\":\"1.0.0\"}",
            ),
        ],
    );
    assert!(result.external.is_empty(), "{:?}", result.external);
    assert_eq!(result.omitted.get(&EdgeKind::Imports), Some(&2));

    let source = "import sourced\nimport private\nimport listed\nimport plain\n";
    let result = resolution(
        "python",
        &[("app.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['sourced', 'plain']\n\
             [tool.uv.sources]\nsourced = { git = 'https://example.com/sourced' }\n\
             [tool.poetry.dependencies]\nprivate = { version = '1', source = 'internal' }\n\
             listed = [{ version = '1' }, { path = '../listed' }]\n",
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from(["rift://symbol/python/plain"])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Imports), Some(&3));
}

#[test]
fn cargo_uses_the_package_name_as_published() {
    let result = resolution(
        "rust",
        &[(
            "src/lib.rs",
            "pub fn run() { Inflector::to_plural(\"a\"); }\n",
        )],
        &[(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n[dependencies]\nInflector = \"0.11\"\n",
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from(["rift://symbol/rust/Inflector#to_plural"])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Calls), None);
}

#[test]
fn omissions_are_counted_for_each_unit_and_kind() {
    let result = resolution(
        "rust",
        &[
            (
                "src/lib.rs",
                "pub mod other;\npub struct Held;\nimpl Held { pub fn own(&self) -> Self { Held } }\n\
                 pub fn generic<T>(value: T) -> T { value }\npub fn known(held: &Held) { absent::run(); }\n",
            ),
            (
                "src/other.rs",
                "pub struct Wrapped(pub absent::Kind);\npub fn read(wrapped: &Wrapped) -> u8 { absent::make().field }\n",
            ),
        ],
        &[("Cargo.toml", CARGO)],
    );
    let by_unit = result
        .edge_calls
        .iter()
        .map(|(unit, coverage)| (unit.key().as_str(), coverage.omitted.clone()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(
        by_unit["src/lib.rs"],
        [(EdgeKind::Calls, 1)].into_iter().collect()
    );
    assert_eq!(
        by_unit["src/other.rs"],
        [
            (EdgeKind::Calls, 1),
            (EdgeKind::HasType, 1),
            (EdgeKind::Reads, 1)
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn python_names_a_star_import_reexports_from_a_library_name_its_declarations() {
    let pyproject = "[project]\nname='pkg'\nversion='1.0.0'\ndependencies=['pyasn1']\n";
    let calls = |types: &str, head: &str| {
        let api = format!("{head}\n\ndef make():\n    return univ.Integer(1)\n");
        let result = resolution(
            "python",
            &[
                ("pkg/__init__.py", ""),
                ("pkg/_types.py", types),
                ("pkg/api.py", &api),
            ],
            &[("pyproject.toml", pyproject)],
        );
        result
            .external
            .iter()
            .filter(|occurrence| occurrence.role == ReferenceRole::Call)
            .map(|occurrence| {
                (
                    occurrence.target.as_str().to_owned(),
                    occurrence
                        .edge_from
                        .as_ref()
                        .map(|from| from.as_str().to_owned()),
                )
            })
            .collect::<Vec<_>>()
    };
    let direct = calls("", "from pyasn1.type import univ");
    assert_eq!(
        direct,
        [(
            "rift://symbol/python/pyasn1/type#univ/Integer".to_owned(),
            Some("rift://symbol/python/pkg/api#make".to_owned()),
        )]
    );
    assert_eq!(
        calls("from pyasn1.type import univ\n", "from ._types import *"),
        direct
    );
    assert_eq!(
        calls(
            "from pyasn1.type import univ\n__all__ = ['other']\nother = 1\n",
            "from ._types import *",
        ),
        []
    );
}

#[test]
fn typescript_type_uses_of_declared_values_are_counted_as_type_uses() {
    let source = "const plain = 1;\nexport type Held = plain;\n";
    let result = resolution("typescript", &[("index.ts", source)], &[]);
    assert_eq!(result.omitted.get(&EdgeKind::HasType), Some(&1));
    let counted = result
        .edge_calls
        .values()
        .filter_map(|coverage| coverage.omitted.get(&EdgeKind::HasType))
        .sum::<u64>();
    assert_eq!(counted, 1, "the unit counts the site as well");
}

#[test]
fn typescript_type_parameters_shadow_outer_declarations_of_their_name() {
    for outer in ["type T = number;", "const T = 1;"] {
        let source = format!("{outer}\nexport function g<T>(x: T): T {{ return x; }}\n");
        let result = resolution("typescript", &[("index.ts", &source)], &[]);
        assert_eq!(
            result.omitted.get(&EdgeKind::HasType),
            None,
            "the type parameter, not `{outer}`, binds `T`"
        );
    }
}

#[test]
fn typescript_type_uses_the_namespace_pass_resolves_are_not_counted() {
    let source = "interface Shape { size: number }\nnamespace Shape { export const unit = 1; }\n\
                  export type Held = Shape;\n";
    let result = resolution("typescript", &[("index.ts", source)], &[]);
    let held = source.rfind("Shape").expect("type use");
    assert!(
        result.occurrences.iter().any(|occurrence| {
            occurrence.role == ReferenceRole::Type
                && usize::try_from(occurrence.binding.range().start()).ok() == Some(held)
        }),
        "the namespace pass resolves the type use"
    );
    assert_eq!(result.omitted.get(&EdgeKind::HasType), None);
    assert!(
        result
            .edge_calls
            .values()
            .all(|coverage| !coverage.omitted.contains_key(&EdgeKind::HasType))
    );
}

#[test]
fn python_annotations_of_declared_values_are_counted_once() {
    // Python annotations never reach the declared-site count: `python_references` records
    // them apart and `named_type_references` alone counts the ones left without a target.
    let source = "plain = 1\n\ndef run(value: plain, other: Missing) -> None:\n    return None\n";
    let result = resolution("python", &[("app.py", source)], &[]);
    let plain = source.rfind("plain").expect("annotation");
    assert!(result.occurrences.iter().any(|occurrence| {
        occurrence.role == ReferenceRole::Type
            && usize::try_from(occurrence.binding.range().start()).ok() == Some(plain)
    }));
    assert_eq!(result.omitted.get(&EdgeKind::HasType), Some(&1));
}

#[test]
fn javascript_jsdoc_types_name_external_require_bindings() {
    let source = "const { Thing } = require('x');\n/** @param {Thing} value */\nexports.use = function(value) {};\n";
    let result = resolution(
        "javascript",
        &[("main.cjs", source)],
        &[(
            "package.json",
            r#"{"name":"app","dependencies":{"x":"1.0.0"}}"#,
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Type),
        BTreeSet::from(["rift://symbol/javascript/x#Thing"])
    );
}

#[test]
fn javascript_jsdoc_import_types_name_external_exports() {
    let source = "/** @type {import('x').T} */\nexports.value = undefined;\n";
    let result = resolution(
        "javascript",
        &[("main.cjs", source)],
        &[(
            "package.json",
            r#"{"name":"app","dependencies":{"x":"1.0.0"}}"#,
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Type),
        BTreeSet::from(["rift://symbol/javascript/x#T"])
    );
}

#[test]
fn javascript_jsdoc_required_alias_uses_property_and_namespace_names_no_type() {
    let source = "const { Thing: Alias } = require('x');\nconst ns = require('x');\n/** @param {Alias} value */\nexports.use = function(value) {};\n/** @type {ns} */\nexports.value = undefined;\n";
    let result = resolution(
        "javascript",
        &[("main.cjs", source)],
        &[(
            "package.json",
            r#"{"name":"app","dependencies":{"x":"1.0.0"}}"#,
        )],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Type),
        BTreeSet::from(["rift://symbol/javascript/x#Thing"])
    );
}

#[test]
fn npm_aliases_and_node_defaults_have_one_target() {
    let source = r#"import { run } from "alias/sub";
        import fs, * as all from "node:fs";
        import { promises } from "fs";
        import * as p from "fs/promises";
        import E, { EventEmitter } from "events";
        export function go() {
            run(); fs.readFileSync(); all.default.readFileSync();
            promises.readFile(); p.readFile(); new E(); new EventEmitter();
        }"#;
    let app = (
        "package.json",
        r#"{"name":"app","dependencies":{"alias":"npm:real@1"}}"#,
    );
    for metadata in [
        vec![app],
        vec![
            app,
            (
                "node_modules/alias/package.json",
                r#"{"name":"real","main":"index.js"}"#,
            ),
            (
                "node_modules/real/package.json",
                r#"{"name":"real","main":"index.ts"}"#,
            ),
        ],
    ] {
        for (language, path) in [("javascript", "app.mjs"), ("typescript", "app.mts")] {
            let result = resolution(language, &[(path, source)], &metadata);
            let calls = targets(&result, ReferenceRole::Call);
            for target in ["real/sub#run", "fs#readFileSync", "fs/promises#readFile"] {
                assert!(
                    calls.contains(format!("rift://symbol/javascript/{target}").as_str()),
                    "{calls:?}"
                );
            }
            let imports = targets(&result, ReferenceRole::Import);
            assert!(imports.contains("rift://symbol/javascript/events#EventEmitter"));
            assert!(!imports.contains("rift://symbol/javascript/events"));
            assert_eq!(
                result
                    .external
                    .iter()
                    .filter(|site| site.role == ReferenceRole::Call
                        && site.target.as_str().ends_with("/fs/promises#readFile"))
                    .count(),
                2
            );
        }
    }
}

#[test]
fn npm_subpaths_keep_the_registry_language_across_implementation_languages() {
    let source = "import { x } from 'local'; import { y } from 'local/tools/a'; x(); y();";
    let metadata = [
        ("package.json", r#"{"dependencies":{"local":"npm:real@1"}}"#),
        (
            "node_modules/local/package.json",
            r#"{"name":"real","main":"./old.ts","exports":{
            ".":{"custom":"./src/index.ts","types":"./index.d.ts","default":"./index.js"},
            "./tools/*":{"import":"./tools/*.mts","require":"./tools/*.cjs"}
        }}"#,
        ),
    ];
    for (language, path) in [("javascript", "app.mjs"), ("typescript", "app.mts")] {
        let result = resolution(language, &[(path, source)], &metadata);
        assert_eq!(
            targets(&result, ReferenceRole::Call),
            BTreeSet::from([
                "rift://symbol/javascript/real#x",
                "rift://symbol/javascript/real/tools/a#y"
            ])
        );
    }
}

#[test]
fn builtin_default_is_selected_once_at_each_site() {
    for (binding, call, count) in [
        ("import fs from 'node:fs';", "fs.readFileSync()", 1),
        (
            "import * as fs from 'node:fs';",
            "fs.default.readFileSync()",
            1,
        ),
        ("import fs from 'node:fs';", "fs.default.readFileSync()", 0),
        (
            "import * as fs from 'node:fs';",
            "fs.default.default.readFileSync()",
            0,
        ),
    ] {
        let source = format!("{binding} {call};");
        let result = resolution("javascript", &[("app.mjs", &source)], &[]);
        assert_eq!(
            result
                .external
                .iter()
                .filter(|site| site.role == ReferenceRole::Call
                    && site.target.as_str().ends_with("/fs#readFileSync"))
                .count(),
            count,
            "{source}"
        );
    }
}

#[test]
fn installed_exports_follow_the_site_loader_even_for_shared_imports() {
    let source = "require('pkg/other'); import('pkg/other');";
    for (require, count) in [(r#""./other.cjs""#, 2), ("null", 1)] {
        let manifest = format!(
            r#"{{"exports":{{".":{{"import":"./esm.mjs","require":"./main.cjs"}},"./other":{{"import":"./esm.mjs","require":{require}}}}}}}"#
        );
        let result = resolution(
            "javascript",
            &[("app.cjs", source)],
            &[
                ("package.json", r#"{"dependencies":{"pkg":"1"}}"#),
                ("node_modules/pkg/package.json", &manifest),
            ],
        );
        assert_eq!(
            result
                .external
                .iter()
                .filter(|site| site.role == ReferenceRole::Import
                    && site.target.as_str().ends_with("/pkg/other"))
                .count(),
            count,
            "{require}"
        );
    }
}

#[test]
fn alternate_registry_calls_are_counted_beside_public_calls() {
    let source = "pub fn run() { kit::open(); bolt::open(); good::open(); }";
    let manifest = "[package]\nname='fixture'\nversion='1.0.0'\n[dependencies]\nkit={version='1',registry-index='https://example.test'}\nbolt='1'\ngood='1'\n[patch.crates-io]\nbolt={git='https://example.test/bolt'}\n";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", manifest)],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Call),
        BTreeSet::from(["rift://symbol/rust/good#open"])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Calls), Some(&2));

    let source = "import kit\nimport plain\n";
    for index in [
        "[[tool.uv.index]]\nname='private'\nurl='https://example.test/simple'\ndefault=true",
        "[[tool.poetry.source]]\nname='private'\npriority='primary'\nurl='https://example.test/simple'",
    ] {
        let project = format!(
            "[project]\nname='app'\nversion='1.0.0'\ndependencies=['kit','plain']\n{index}\n"
        );
        let result = resolution(
            "python",
            &[("app.py", source)],
            &[("pyproject.toml", &project)],
        );
        assert_eq!(result.omitted.get(&EdgeKind::Imports), Some(&2));
    }
}

#[test]
fn the_alias_folder_selects_the_export_and_the_registry_names_it() {
    let source = "import { run } from 'local'; run();";
    let app = ("package.json", r#"{"dependencies":{"local":"npm:real@1"}}"#);
    let unrelated = (
        "node_modules/real/package.json",
        r#"{"name":"real","exports":{".":null}}"#,
    );
    for (installed, admitted) in [
        (None, true),
        (Some(r#"{"name":"real","exports":"./entry.ts"}"#), true),
        (Some(r#"{"name":"real","exports":{".":null}}"#), false),
    ] {
        let mut metadata = vec![app, unrelated];
        if let Some(manifest) = installed {
            metadata.push(("node_modules/local/package.json", manifest));
        }
        for (language, path) in [("javascript", "app.mjs"), ("typescript", "app.mts")] {
            let result = resolution(language, &[(path, source)], &metadata);
            assert_eq!(
                targets(&result, ReferenceRole::Call).contains("rift://symbol/javascript/real#run"),
                admitted,
                "{language} {installed:?}"
            );
        }
    }
}

#[test]
fn runtime_builtins_keep_commonjs_imports_and_calls() {
    let source = r"
        const { push, ondrain, text } = require('stream/iter');
        const { kOutHeaders, kHighWaterMark } = require('node:_http_outgoing');
        function write() { const writer = push(); ondrain(writer); return text(writer); }
    ";
    let result = resolution("javascript", &[("app.cjs", source)], &[]);
    let calls = BTreeSet::from([
        "rift://symbol/javascript/stream/iter#push",
        "rift://symbol/javascript/stream/iter#ondrain",
        "rift://symbol/javascript/stream/iter#text",
    ]);
    assert_eq!(targets(&result, ReferenceRole::Call), calls);
    let mut imports = calls;
    imports.extend([
        "rift://symbol/javascript/_http_outgoing#kOutHeaders",
        "rift://symbol/javascript/_http_outgoing#kHighWaterMark",
    ]);
    assert_eq!(targets(&result, ReferenceRole::Import), imports);
}

#[test]
fn runtime_builtins_keep_their_prefix_rules_and_package_owners() {
    let source = r"
        import '_stream_passthrough'; import 'node:_tls_wrap'; import 'node:zlib/iter';
        import 'node:bench'; import 'node:bench/reporters'; import 'node:dtls';
        import 'node:quic'; import 'node:ffi'; import 'node:vfs';
        import 'ffi'; import 'quic'; import 'ws'; import 'node-fetch';
    ";
    let result = resolution(
        "typescript",
        &[("app.mts", source)],
        &[(
            "package.json",
            r#"{"dependencies":{"ffi":"1","quic":"1","ws":"1","node-fetch":"workspace:*"}}"#,
        )],
    );
    let mut modules = BTreeSet::new();
    let mut packages = BTreeSet::new();
    for site in result
        .external
        .iter()
        .filter(|site| site.role == ReferenceRole::Import)
    {
        match &site.target_owner {
            rift_protocol::identity::SymbolNamespace::Runtime { runtime } if runtime == "node" => {
                modules.insert(site.target.path().specifier());
            }
            rift_protocol::identity::SymbolNamespace::Package { name, .. } => {
                packages.insert(name.as_str());
            }
            other => panic!("unexpected owner {other:?}"),
        }
    }
    assert_eq!(packages, BTreeSet::from(["ffi", "quic", "ws"]));
    assert_eq!(
        modules,
        BTreeSet::from(
            [
                "_stream_passthrough",
                "_tls_wrap",
                "zlib/iter",
                "bench",
                "bench/reporters",
                "dtls",
                "quic",
                "ffi",
                "vfs",
            ]
            .map(str::to_owned)
        )
    );
}

#[test]
fn runtime_precedence_keeps_mapped_and_declared_modules_ahead_of_optional_builtins() {
    for specifier in ["stream/iter", "zlib/iter", "ws"] {
        let config =
            format!(r#"{{"compilerOptions":{{"paths":{{"{specifier}":["./local.ts"]}}}}}}"#);
        let source = format!("import {{ pick }} from '{specifier}'; pick();");
        let result = resolution(
            "typescript",
            &[
                ("main.ts", &source),
                ("local.ts", "export function pick() {}"),
            ],
            &[("tsconfig.json", &config)],
        );
        assert_eq!(
            super::calls(&result, "main.ts")
                .map(super::target)
                .collect::<Vec<_>>(),
            ["rift://symbol/typescript/local#pick"],
            "{specifier}"
        );
        assert!(result.external.is_empty(), "{:?}", result.external);
    }

    let result = resolution(
        "javascript",
        &[(
            "main.mjs",
            "import 'stream/iter'; import 'node:stream/iter'; import 'zlib/iter';",
        )],
        &[
            (
                "package.json",
                r#"{"dependencies":{"stream":"npm:streams@1","zlib":"1"}}"#,
            ),
            (
                "node_modules/zlib/package.json",
                r#"{"name":"zlib","exports":{"./iter":"./iter.js"}}"#,
            ),
        ],
    );
    let owners = result
        .external
        .iter()
        .filter(|row| row.role == ReferenceRole::Import)
        .map(|row| match &row.target_owner {
            rift_protocol::identity::SymbolNamespace::Package { name, .. } => {
                (name.as_str(), row.target.as_str())
            }
            rift_protocol::identity::SymbolNamespace::Runtime { runtime } => {
                (runtime.as_str(), row.target.as_str())
            }
            other => panic!("unexpected owner {other:?}"),
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        owners,
        BTreeSet::from([
            ("streams", "rift://symbol/javascript/streams/iter"),
            ("node", "rift://symbol/javascript/stream/iter"),
            ("zlib", "rift://symbol/javascript/zlib/iter"),
        ])
    );
}

#[test]
fn runtime_precedence_uses_an_installed_parent_package_without_a_declaration() {
    let source = [("sub/a.cjs", "require('undici'); require('stream/iter');")];
    let result = resolution(
        "javascript",
        &source,
        &[
            ("sub/package.json", "{}"),
            (
                "node_modules/undici/package.json",
                r#"{"name":"undici","main":"index.js"}"#,
            ),
            ("node_modules/stream/package.json", r#"{"name":"streams"}"#),
        ],
    );
    let imports = result
        .external
        .iter()
        .filter(|row| row.role == ReferenceRole::Import)
        .map(|row| {
            let rift_protocol::identity::SymbolNamespace::Package { name, .. } = &row.target_owner
            else {
                panic!("unexpected owner {:?}", row.target_owner);
            };
            (name.as_str(), row.target.as_str())
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        imports,
        BTreeSet::from([
            ("undici", "rift://symbol/javascript/undici"),
            ("streams", "rift://symbol/javascript/streams/iter"),
        ])
    );

    let unknown = resolution(
        "javascript",
        &[("sub/a.cjs", "require('undici'); require('bun:sqlite');")],
        &[("sub/package.json", "{}")],
    );
    assert_eq!(
        targets(&unknown, ReferenceRole::Import),
        BTreeSet::from(["rift://symbol/javascript/bun:sqlite"])
    );
    assert_eq!(unknown.omitted.get(&EdgeKind::Imports), Some(&1));
}

#[test]
fn runtime_builtins_keep_bun_modules_separate_from_node() {
    let result = super::resolution_by(
        "javascript",
        &[(
            "app.mjs",
            "import 'bun'; import 'bun:test'; import 'bun:sqlite'; import 'node:test';
             import 'ffi'; import 'ws'; import 'undici'; import 'abort-controller/polyfill';",
        )],
        &[],
        &|graph, documents, input| {
            // Bare package names can only select Bun once the competing
            // installation is known to be absent.
            let paths = std::collections::BTreeMap::from([(
                rift_protocol::read::ProjectPath("node_modules".to_owned()),
                None,
            )]);
            let input = input.with_build_paths(&paths).expect("observed folder");
            super::resolve_unshared(graph, documents, &input)
        },
    );
    let owners = result
        .external
        .iter()
        .filter(|site| site.role == ReferenceRole::Import)
        .map(|site| {
            let rift_protocol::identity::SymbolNamespace::Runtime { runtime } = &site.target_owner
            else {
                panic!("unexpected owner {:?}", site.target_owner);
            };
            (runtime.as_str(), site.target.as_str())
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        owners,
        BTreeSet::from([
            ("bun", "rift://symbol/javascript/abort-controller"),
            ("bun", "rift://symbol/javascript/bun"),
            ("bun", "rift://symbol/javascript/bun:ffi"),
            ("bun", "rift://symbol/javascript/undici"),
            ("bun", "rift://symbol/javascript/ws"),
            ("bun", "rift://symbol/javascript/bun:test"),
            ("bun", "rift://symbol/javascript/bun:sqlite"),
            ("node", "rift://symbol/javascript/test"),
        ])
    );
}

#[test]
fn prefix_only_builtins_do_not_claim_bare_packages() {
    let result = resolution(
        "javascript",
        &[(
            "app.mjs",
            "import 'node:sqlite'; import 'sqlite'; import 'node:unknown';",
        )],
        &[],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from(["rift://symbol/javascript/sqlite"])
    );
    assert_eq!(
        result.omitted.get(&rift_protocol::read::EdgeKind::Imports),
        Some(&2)
    );
}

#[test]
fn rust_reads_external_values_at_the_written_terminal() {
    let source = r"
use std::f64::consts::PI as circle;
use serde_json::to_string as encode;
pub fn run() {
    let _ = circle;
    let _ = std::f64::consts::PI;
    let _ = encode;
    let _ = renamed::FLAG;
    let _ = Some;
    let _ = std::mem::drop;
    take(core::cmp::Ordering::Less);
    let _ = encode(&1);
}
fn take(_: core::cmp::Ordering) {}
fn shadowed(encode: u8) { let _ = encode; let circle = 1; let _ = circle; }
";
    let result = resolution("rust", &[("src/lib.rs", source)], &[("Cargo.toml", CARGO)]);
    let reads = result
        .external
        .iter()
        .filter(|row| row.role == ReferenceRole::Read)
        .map(|row| {
            let range = row.binding.range();
            let start = usize::try_from(range.start()).expect("read start");
            let end = usize::try_from(range.end()).expect("read end");
            (&source[start..end], row.target.as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reads,
        [
            ("circle", "rift://symbol/rust/std/f64/consts#PI"),
            ("PI", "rift://symbol/rust/std/f64/consts#PI"),
            ("Some", "rift://symbol/rust/core/option#Option/Some"),
            // The token is written through std, but core defines the function.
            ("drop", "rift://symbol/rust/core/mem#drop"),
            ("Less", "rift://symbol/rust/core/cmp#Ordering/Less"),
        ]
    );
    // Manifest selectors alone cannot establish encode or FLAG as values.
    assert_eq!(result.omitted.get(&EdgeKind::Reads), Some(&2));
    assert!(
        targets(&result, ReferenceRole::Call).contains("rift://symbol/rust/serde_json#to_string")
    );
}

#[test]
fn rust_external_patterns_and_unproved_value_paths_are_counted_once() {
    let source = r"
pub fn check(v: Option<u8>) {
    match v { Option::Some(_) => (), None => () }
    let _ = missing::VALUE;
    let _ = serde_json::Value::Null;
    let _ = std::unknown::nested::VALUE;
}
pub fn glob() { use renamed::*; let _ = FLAG; }
";
    let result = resolution("rust", &[("src/lib.rs", source)], &[("Cargo.toml", CARGO)]);
    assert_eq!(
        targets(&result, ReferenceRole::Read),
        BTreeSet::from([
            "rift://symbol/rust/core/option#Option/Some",
            "rift://symbol/rust/core/option#Option/None",
        ])
    );
    // No publication establishes where the module path of serde_json::Value::Null ends.
    assert_eq!(result.omitted.get(&EdgeKind::Reads), Some(&4));
}

#[test]
fn rust_runtime_reads_require_the_terminal() {
    let source = "fn read() { let _ = std::f64::consts::PI; let _ = std::f64::consts::MISSING; let _ = renamed::DOES_NOT_EXIST; let _ = std::mem::MISSING; }";
    let result = resolution("rust", &[("src/lib.rs", source)], &[("Cargo.toml", CARGO)]);
    assert_eq!(
        targets(&result, ReferenceRole::Read),
        BTreeSet::from(["rift://symbol/rust/std/f64/consts#PI"])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Reads), Some(&3));
}

#[test]
fn poetry_groups_and_python_sources_are_local_to_the_project() {
    let result = resolution(
        "python",
        &[
            ("one/app.py", "import kit\n"),
            ("two/app.py", "import kit\n"),
        ],
        &[
            (
                "one/pyproject.toml",
                "[tool.poetry.group.dev.dependencies]\nkit={version='1',source='PyPI'}\n",
            ),
            (
                "two/pyproject.toml",
                "[project]\ndependencies=['kit']\n[tool.uv.sources]\nkit={index='private'}\n",
            ),
        ],
    );
    assert_eq!(
        targets(&result, ReferenceRole::Import),
        BTreeSet::from(["rift://symbol/python/kit"])
    );
    assert_eq!(result.omitted.get(&EdgeKind::Imports), Some(&1));
}

#[test]
fn uv_resolves_pins_and_the_first_eligible_index() {
    for (flags, public) in [("", false), ("explicit=true", true), ("default=true", true)] {
        let project = format!(
            "[project]\ndependencies=['kit','plain','blocked']\n[tool.uv.sources]\nkit={{index='public'}}\nblocked={{index='private'}}\n[[tool.uv.index]]\nname='private'\nurl='https://example.test/simple'\n{flags}\n[[tool.uv.index]]\nname='public'\nurl='https://pypi.org/simple/'"
        );
        let result = resolution(
            "python",
            &[("app.py", "import kit\nimport plain\nimport blocked\n")],
            &[("pyproject.toml", &project)],
        );
        let mut expected = BTreeSet::from(["rift://symbol/python/kit"]);
        if public {
            expected.insert("rift://symbol/python/plain");
        }
        assert_eq!(targets(&result, ReferenceRole::Import), expected);
        assert_eq!(
            result.omitted.get(&EdgeKind::Imports),
            Some(&(if public { 1 } else { 2 }))
        );
    }
}

#[test]
fn npm_workspace_members_follow_the_root_scope_only_inside_its_globs() {
    let source = "import {open} from '@acme/kit'; export function run() { open(); }";
    for (glob, public) in [("packages/*", false), ("other/*", true)] {
        let root = format!(r#"{{"workspaces":["{glob}"]}}"#);
        let result = resolution(
            "typescript",
            &[("packages/a/app.ts", source)],
            &[
                ("package.json", &root),
                (".npmrc", "@acme:registry=https://example.test/"),
                (
                    "packages/a/package.json",
                    r#"{"name":"a","dependencies":{"@acme/kit":"1.0.0"}}"#,
                ),
            ],
        );
        assert_eq!(
            targets(&result, ReferenceRole::Call).len(),
            usize::from(public)
        );
        assert_eq!(
            result
                .omitted
                .get(&EdgeKind::Calls)
                .copied()
                .unwrap_or_default(),
            u64::from(!public)
        );
    }
}
