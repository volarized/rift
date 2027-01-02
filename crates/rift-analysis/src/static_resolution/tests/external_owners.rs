//! Dependency owners that workspace manifests, requirement extras and bare runtime
//! module names establish.

use std::collections::BTreeSet;

use super::resolution;
use crate::static_resolution::StaticResolution;

fn external_targets(result: &StaticResolution) -> BTreeSet<&str> {
    result
        .external
        .iter()
        .map(|occurrence| occurrence.target.as_str())
        .collect()
}

#[test]
fn rust_members_inherit_workspace_dependencies_by_their_library_name() {
    let source = "pub fn run() { serde_json::to_string(&1).ok(); real::open(); local::open(); }\n";
    let result = resolution(
        "rust",
        &[("app/src/lib.rs", source)],
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\n\
                 serde_json = \"1\"\nreal = { package = \"real-name\", version = \"1\" }\n\
                 local = { path = \"../local\" }\n",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\nserde_json.workspace = true\nreal = { workspace = true }\n\
                 local.workspace = true\nmissing.workspace = true\n",
            ),
        ],
    );
    let targets = external_targets(&result);
    assert!(
        targets.contains("rift://symbol/rust/serde_json#to_string"),
        "{targets:?}"
    );
    assert!(targets.contains("rift://symbol/rust/real_name#open"));
    // A path dependency selects no registry package.
    assert!(!targets.iter().any(|target| target.contains("local")));
}

#[test]
fn rust_two_segment_runtime_calls_name_the_crate_root_declaration() {
    let source = "extern crate test;\npub fn run() -> u8 { test::black_box(1) }\n";
    let result = resolution(
        "rust",
        &[("src/lib.rs", source)],
        &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
    );
    assert!(
        external_targets(&result).contains("rift://symbol/rust/test#black_box"),
        "{:?}",
        external_targets(&result)
    );
}

#[test]
fn python_requirements_with_extras_name_their_distribution() {
    let source =
        "import httpx\nimport direct\n\ndef run():\n    httpx.get('a')\n    direct.load()\n";
    let result = resolution(
        "python",
        &[("app/main.py", source)],
        &[(
            "pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"1\"\n\
             dependencies = [\"HTTPX[http2] >= 0.27\", \"direct[extra] @ https://example.invalid/d.whl\"]\n",
        )],
    );
    let targets = external_targets(&result);
    assert!(
        targets.contains("rift://symbol/python/httpx#get"),
        "{targets:?}"
    );
    // A direct reference names no registry distribution.
    assert!(!targets.iter().any(|target| target.contains("direct")));
}

#[test]
fn typescript_bare_node_module_names_select_the_node_runtime() {
    let source = "import { readFileSync } from \"fs\";\nimport { join } from \"path/posix\";\n\
                  export function run() { readFileSync(\"a\"); join(\"a\", \"b\"); }\n";
    let result = resolution("typescript", &[("src/app.ts", source)], &[]);
    let targets = external_targets(&result);
    assert!(
        targets.contains("rift://symbol/javascript/fs#readFileSync"),
        "{targets:?}"
    );
    assert!(targets.contains("rift://symbol/javascript/path/posix#join"));
}

#[test]
fn python_imports_use_the_installed_distribution_or_count_a_conflict() {
    let capture = |imports: &[(String, String)]| {
        super::resolution_by(
            "python",
            &[(
                "app.py",
                "import yaml\ndef load(text): return yaml.safe_load(text)\n",
            )],
            &[(
                "pyproject.toml",
                "[project]\ndependencies=['PyYAML', 'second']\n",
            )],
            &|graph, documents, input| {
                super::resolve_unshared(
                    graph,
                    documents,
                    &input.with_python_imports(&[(String::new(), imports.to_vec())]),
                )
            },
        )
    };
    let owners = [
        ("yaml".to_owned(), "pyyaml".to_owned()),
        ("yaml".to_owned(), "second".to_owned()),
    ];
    let unique = capture(&owners[..1]);
    let owner =
        rift_protocol::identity::SymbolNamespace::registry_package("pypi", "pypi.org", "pyyaml")
            .expect("distribution");
    for target in [
        "rift://symbol/python/yaml",
        "rift://symbol/python/yaml#safe_load",
    ] {
        assert!(
            unique
                .external
                .iter()
                .any(|row| row.target.as_str() == target && row.target_owner == owner)
        );
    }
    for imports in [&owners[..], &[][..]] {
        let missing = capture(imports);
        assert!(
            missing
                .external
                .iter()
                .all(|row| !row.target.as_str().contains("/yaml"))
        );
        assert!(missing.unresolved_sites > unique.unresolved_sites);
    }
}

#[test]
fn installed_owners_are_local_to_the_importer_and_rule_out_an_unlisted_name() {
    let source = "import yaml\nimport pyyaml\n";
    let environments = [
        (
            "a".to_owned(),
            vec![("yaml".to_owned(), "pyyaml".to_owned())],
        ),
        (
            "b".to_owned(),
            vec![
                ("yaml".to_owned(), "second".to_owned()),
                (String::new(), "pyyaml".to_owned()),
            ],
        ),
    ];
    let result = super::resolution_by(
        "python",
        &[("a/app.py", source), ("b/other.py", source)],
        &[],
        &|graph, documents, input| {
            super::resolve_unshared(graph, documents, &input.with_python_imports(&environments))
        },
    );
    for (name, count) in [("pyyaml", 2), ("second", 1)] {
        let owner =
            rift_protocol::identity::SymbolNamespace::registry_package("pypi", "pypi.org", name)
                .expect("owner");
        assert_eq!(
            result
                .external
                .iter()
                .filter(|row| row.target_owner == owner)
                .count(),
            count
        );
    }
    assert_eq!(
        result
            .external
            .iter()
            .filter(|row| row.target.as_str().ends_with("/pyyaml"))
            .count(),
        1
    );
}

#[test]
fn rust_prelude_reexports_name_the_same_constructor() {
    for name in [
        "Vec",
        "std::vec::Vec",
        "alloc::vec::Vec",
        "std::prelude::v1::Vec",
    ] {
        let source = format!("extern crate alloc; pub fn run() {{ let _ = {name}::<u8>::new(); }}");
        let result = resolution(
            "rust",
            &[("src/lib.rs", &source)],
            &[("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n")],
        );
        assert!(
            external_targets(&result).contains("rift://symbol/rust/alloc/vec#Vec/new"),
            "{name}: {:?}",
            external_targets(&result)
        );
    }
}
