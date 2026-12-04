//! Dependency owners that workspace manifests, requirement extras and bare runtime
//! module names establish.

use std::collections::BTreeSet;

use super::{WORK_MAX, resolution};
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
        WORK_MAX,
    );
    let targets = external_targets(&result);
    assert!(
        targets.contains("rift://symbol/cargo/serde_json/~/rust/serde_json#to_string"),
        "{targets:?}"
    );
    assert!(targets.contains("rift://symbol/cargo/real-name/~/rust/real_name#open"));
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
        WORK_MAX,
    );
    assert!(
        external_targets(&result).contains("rift://symbol/stdlib/rust/~/rust/test#black_box"),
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
        WORK_MAX,
    );
    let targets = external_targets(&result);
    assert!(
        targets.contains("rift://symbol/pypi/httpx/~/python/httpx#get"),
        "{targets:?}"
    );
    // A direct reference names no registry distribution.
    assert!(!targets.iter().any(|target| target.contains("direct")));
}

#[test]
fn typescript_bare_node_module_names_select_the_node_runtime() {
    let source = "import { readFileSync } from \"fs\";\nimport { join } from \"path/posix\";\n\
                  export function run() { readFileSync(\"a\"); join(\"a\", \"b\"); }\n";
    let result = resolution("typescript", &[("src/app.ts", source)], &[], WORK_MAX);
    let targets = external_targets(&result);
    assert!(
        targets.contains("rift://symbol/stdlib/node/~/javascript/fs#readFileSync"),
        "{targets:?}"
    );
    assert!(targets.contains("rift://symbol/stdlib/node/~/javascript/path/posix#join"));
}
