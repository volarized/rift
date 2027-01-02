mod jvm;

use std::collections::BTreeMap;

use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace, SymbolPath};
use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

use super::{PreparedModule, SelectedFile, prepare_context};
use crate::{ModulePlacementInput, PackageSource};

fn prepared(files: &[(&str, &str)], metadata: &[(&str, &str)]) -> PreparedModule {
    prepared_with_paths(files, metadata, &BTreeMap::new())
}

fn prepared_with_paths(
    files: &[(&str, &str)],
    metadata: &[(&str, &str)],
    build_paths: &BTreeMap<rift_protocol::read::ProjectPath, Option<crate::ArchiveMemberKind>>,
) -> PreparedModule {
    let paths = files
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("source path"))
        .collect::<Vec<_>>();
    let source_keys = files
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let sources = paths
        .iter()
        .zip(files)
        .zip(&source_keys)
        .map(|((path, (_, text)), key)| PackageSource::new(path, text).with_identity(key))
        .collect::<Vec<_>>();
    let metadata_paths = metadata
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("metadata path"))
        .collect::<Vec<_>>();
    let metadata_keys = metadata
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let context = metadata_paths
        .iter()
        .zip(metadata)
        .zip(&metadata_keys)
        .map(|((path, (_, text)), key)| PackageSource::new(path, text).with_identity(key))
        .collect::<Vec<_>>();
    let facts = sources
        .iter()
        .map(|source| {
            let extension = source
                .path()
                .as_str()
                .rsplit_once('.')
                .expect("extension")
                .1;
            registry::provider_for_extension(extension)
                .expect("shipped language")
                .analyze(
                    SyntaxSource {
                        path: source.path(),
                        text: source.text(),
                        identity: source.identity(),
                    },
                    SyntaxLimits::DEFAULT,
                )
                .expect("syntax facts")
                .into_facts()
        })
        .collect::<Vec<_>>();
    let selected = sources
        .iter()
        .zip(&facts)
        .map(|(source, syntax)| SelectedFile {
            path: source.path(),
            source: source.text(),
            syntax,
            identity: source.identity().expect("captured source").clone(),
        })
        .collect::<Vec<_>>();
    let owner = SymbolNamespace::Local;
    let language = facts[0].language();
    let input = ModulePlacementInput::workspace(
        &owner,
        language,
        &sources,
        &context,
        &[],
        (64, 1024 * 1024, SyntaxLimits::DEFAULT),
    )
    .expect("local namespace")
    .with_build_paths(build_paths)
    .expect("captured paths");
    prepare_context(&input, &selected)
}

fn identity(found: &PreparedModule, path: &str, name: &str) -> SymbolAddress {
    let anchors = found.anchors.get(path).expect("file anchors");
    let id = anchors
        .get(name)
        .unwrap_or_else(|| panic!("declaration {name} at {path}: {anchors:?}"));
    SymbolAddress::parse(id.as_str()).expect("canonical identity")
}

#[test]
fn typescript_local_files_and_tsx_use_relative_modules() {
    for (path, address) in [
        ("src/main.ts", "rift://symbol/typescript/src/main#beacon"),
        ("src/main.tsx", "rift://symbol/typescript/src/main#beacon"),
    ] {
        let found = prepared(
            &[(path, "export function beacon(): number { return 1; }")],
            &[],
        );
        let id = identity(&found, path, "beacon");
        assert_eq!(
            id.path(),
            SymbolAddress::parse(address)
                .expect("public address")
                .path()
        );
        assert_eq!(found.anchors[path]["beacon"].as_str(), address);
        let public = crate::PackageAnalyzer::symbol_address(
            &SymbolNamespace::Local,
            &id.language(),
            &id.path(),
        )
        .expect("public symbol address");
        assert_eq!(public.as_str(), "rift://symbol/typescript/src/main#beacon");
    }
}

#[test]
fn python_local_layouts_do_not_depend_on_build_backend() {
    for (backend, requirement) in [
        ("hatchling.build", "hatchling"),
        ("poetry.core.masonry.api", "poetry-core>=2.0"),
        ("setuptools.build_meta", "setuptools>=61"),
        ("setuptools.build_meta", "setuptools==80.9.0"),
        ("setuptools.build_meta", "setuptools"),
        ("flit_core.buildapi", "flit_core>=3.2,<4"),
    ] {
        let metadata =
            format!("[build-system]\nrequires=['{requirement}']\nbuild-backend='{backend}'\n");
        for context in [vec![], vec![("pyproject.toml", metadata.as_str())]] {
            assert_python_layouts(&context);
        }
    }
}

fn assert_python_layouts(context: &[(&str, &str)]) {
    for path in ["pkg/models.py", "src/pkg/models.py", "pkg/space/models.py"] {
        let found = prepared(&[(path, "class Model:\n    pass\n")], context);
        // Only a project's build backend imports from its `src` directory.
        let expected = path
            .strip_prefix("src/")
            .filter(|_| !context.is_empty())
            .unwrap_or(path)
            .strip_suffix(".py")
            .expect("module");
        let namespace = expected.split('/').map(str::to_owned).collect();
        assert_eq!(
            identity(&found, path, "Model").path(),
            SymbolPath::declaration(namespace, vec!["Model".to_owned()])
        );
    }
}

#[test]
fn python_nested_projects_and_package_initializers_keep_module_names() {
    let found = prepared(
        &[("nested/src/pkg/__init__.py", "def beacon():\n    pass\n")],
        &[("nested/pyproject.toml", "[project]\nname='pkg'\n")],
    );
    assert_eq!(
        identity(&found, "nested/src/pkg/__init__.py", "beacon")
            .as_str()
            .to_owned(),
        "rift://symbol/python/pkg#beacon"
    );
}

#[test]
fn valid_declarations_keep_ids_beside_parse_errors() {
    for (path, text, metadata) in [
        (
            "pkg/bad.py",
            "def ok():\n    pass\ndef broken(: pass\nclass Fine:\n    pass\n",
            vec![],
        ),
        (
            "bad.ts",
            "function ok() {}\nfunction broken(,) {}\nclass Fine {}",
            vec![],
        ),
        (
            "bad.js",
            "function ok() {}\nfunction broken(,) {}\nclass Fine {}",
            vec![],
        ),
        (
            "src/lib.rs",
            "pub fn ok() {}\nconst broken: = ;\npub struct Fine;",
            vec![("Cargo.toml", "[package]\nname='beacon'\nversion='1.0.0'\n")],
        ),
    ] {
        let found = prepared(&[(path, text)], &metadata);
        identity(&found, path, "ok");
        identity(&found, path, "Fine");
        // The name and parameter boundaries survive an error inside a closed list.
        if matches!(path, "bad.js" | "bad.ts") {
            identity(&found, path, "broken");
        } else {
            assert!(!found.anchors[path].contains_key("broken"), "{path}");
        }
    }
}

#[test]
fn python_module_keeps_id_with_broken_function() {
    let path = "pkg/bad.py";
    for text in ["def broken(: pass\n", "def broken(: pass"] {
        let found = prepared(&[(path, text)], &[]);
        assert_eq!(
            identity(&found, path, ".").as_str().to_owned(),
            "rift://symbol/python/pkg/bad"
        );
        assert!(!found.anchors[path].contains_key("broken"));
    }
}

#[test]
fn python_class_keeps_id_and_valid_methods_with_broken_method() {
    let path = "pkg/bad.py";
    let text = "class Container:\n    def ok(self):\n        pass\n    def broken(self,: pass\n    def fine(self):\n        pass\n";
    let found = prepared(&[(path, text)], &[]);
    for name in [".", "Container", "Container.ok", "Container.fine"] {
        identity(&found, path, name);
    }
    assert!(!found.anchors[path].contains_key("Container.broken"));
}

#[test]
fn python_declaration_inside_error_subtree_loses_id() {
    let path = "pkg/bad.py";
    let text = "else:\n    def broken():\n        pass\n";
    let found = prepared(&[(path, text)], &[]);
    identity(&found, path, ".");
    assert!(!found.anchors[path].contains_key("broken"));
}

#[test]
fn missing_container_token_keeps_valid_member_identity() {
    let found = prepared(&[("main.ts", "class Container { method() {}\n")], &[]);
    assert_eq!(
        identity(&found, "main.ts", "method").as_str().to_owned(),
        "rift://symbol/typescript/main#method"
    );
    assert!(!found.anchors["main.ts"].contains_key("Container"));
}

#[test]
fn document_declarations_use_original_paths_and_qualified_names() {
    for (language, path, source, name) in [
        ("markdown", "README.md", "# Install\n\nText.\n", "Install"),
        ("json", "settings.json", "{\"port\": 8080}", "port"),
        ("yaml", "settings.yaml", "port: 8080\n", "port"),
        ("toml", "settings.toml", "port = 8080\n", "port"),
    ] {
        let other = format!("nested/{path}");
        let found = prepared(&[(path, source), (&other, source)], &[]);
        for path in [path, other.as_str()] {
            assert_eq!(
                identity(&found, path, name).path(),
                SymbolPath::declaration(
                    path.split('/').map(str::to_owned).collect(),
                    vec![name.to_owned()]
                )
            );
            assert_eq!(
                found.anchors[path][name].as_str(),
                format!("rift://symbol/{language}/{path}#{name}")
            );
        }
    }
}

/// No import statement can name these files, so each is addressed by its path.
#[test]
fn python_files_without_a_module_path_are_addressed_by_their_path() {
    const BEACON: &str = "def beacon():\n    pass\n";
    for (path, metadata, module) in [
        ("scripts/run-tests.py", None, "scripts/run-tests.py"),
        ("2to3.py", None, "2to3.py"),
        ("scripts/my script.py", None, "scripts/my%20script.py"),
        ("invalid-dir/main.py", None, "invalid-dir/main.py"),
        ("invalid-dir/main.pyi", None, "invalid-dir/main.pyi"),
        // The project starts here, so nothing names its root as a package.
        (
            "lib/__init__.py",
            Some("lib/pyproject.toml"),
            "lib/__init__.py",
        ),
    ] {
        let metadata = metadata.map(|path| (path, "[project]\nname = 'lib'\n"));
        let found = prepared(&[(path, BEACON)], metadata.as_slice());
        let module = format!("rift://symbol/python/{module}");
        assert_eq!(identity(&found, path, ".").as_str(), module);
        assert_eq!(
            identity(&found, path, "beacon").as_str(),
            format!("{module}#beacon")
        );
    }
}

#[test]
fn python_local_package_fallback_keeps_captured_roots_for_other_packages() {
    use crate::ArchiveMemberKind::{Directory, File};
    let paths = [
        ("pdm", Some(Directory)),
        ("pdm/pyproject.toml", Some(File)),
        ("pdm/pdm_build.py", None),
        ("pdm/src", None),
        ("pdm/pkg", Some(Directory)),
        ("pdm/pkg/__init__.py", Some(File)),
    ]
    .into_iter()
    .map(|(path, kind)| (rift_protocol::read::ProjectPath(path.to_owned()), kind))
    .collect();
    let found = prepared_with_paths(
        &[
            ("pdm/pkg/__init__.py", "def pdm_beacon():\n    pass\n"),
            ("other/src/pkg/main.py", "def beacon():\n    pass\n"),
        ],
        &[
            (
                "pdm/pyproject.toml",
                "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n",
            ),
            (
                "other/pyproject.toml",
                "[build-system]\nrequires=['hatchling']\nbuild-backend='hatchling.build'\n",
            ),
        ],
        &paths,
    );
    assert_eq!(
        identity(&found, "pdm/pkg/__init__.py", "pdm_beacon")
            .as_str()
            .to_owned(),
        "rift://symbol/python/pkg#pdm_beacon"
    );
    assert_eq!(
        identity(&found, "other/src/pkg/main.py", "beacon")
            .as_str()
            .to_owned(),
        "rift://symbol/python/pkg/main#beacon"
    );
}

#[test]
fn python_project_files_outside_distribution_keep_local_identity() {
    let found = prepared(
        &[("docs_src/tutorial.py", "class Item:\n    pass\n")],
        &[(
            "pyproject.toml",
            "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n[tool.pdm.build]\nsource-includes=['docs_src/']\n",
        )],
    );
    assert_eq!(
        identity(&found, "docs_src/tutorial.py", "Item")
            .as_str()
            .to_owned(),
        "rift://symbol/python/docs_src/tutorial#Item"
    );
}

#[test]
fn public_addresses_follow_captured_python_and_rust_module_placement() {
    for (path, source, metadata, name, expected) in [
        (
            "demo.py",
            "def ﬀ():\n    return 1\n",
            vec![],
            "ﬀ",
            "rift://symbol/python/demo#ff",
        ),
        (
            "src/lib.rs",
            "pub fn beacon() {}",
            vec![("Cargo.toml", "[package]\nname='demo'\nversion='1.0.0'\n")],
            "beacon",
            "rift://symbol/rust/demo#beacon",
        ),
    ] {
        let found = prepared(&[(path, source)], &metadata);
        let lookup = identity(&found, path, name);
        let address = crate::PackageAnalyzer::symbol_address(
            &SymbolNamespace::Local,
            &lookup.language(),
            &lookup.path(),
        )
        .expect("public symbol address");
        assert_eq!(address.as_str(), expected);
    }
}
