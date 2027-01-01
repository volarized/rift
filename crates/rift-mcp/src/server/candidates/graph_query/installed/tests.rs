use rift_analysis::{
    ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageImportRoot, PackageSource,
};
use rift_core::{ContributionOrigin, PackageIdentity, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::read::RuntimeIdentity;

use super::{InstalledDeclaration, InstalledRefusals, SourcePackage, coverage_failure};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn declaration_at(
    analysis: &rift_analysis::PackageAnalysis,
    path: &ProjectPath,
    offset: u64,
) -> Result<InstalledDeclaration, rift_error::RiftError> {
    let file = analysis
        .files()
        .iter()
        .find(|file| file.file().path() == path)
        .ok_or_else(coverage_failure)?;
    let declarations = &analysis.publication().declarations;
    let declarations: Vec<_> = declarations.iter().map(InstalledDeclaration::of).collect();
    super::declaration_at(file, &declarations, offset).cloned()
}

fn installed_package(
    manager: &str,
    registry: &str,
    name: &str,
) -> Result<
    (rift_protocol::identity::SymbolNamespace, ContributionOrigin),
    Box<dyn std::error::Error>,
> {
    let package = PackageIdentity {
        manager: manager.to_owned(),
        registry: registry.to_owned(),
        name: name.to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace()?;
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )?;
    Ok((owner, origin))
}

#[test]
fn installed_declarations_use_original_namespace_and_engine_position() -> TestResult {
    let cases = [
        (
            "cargo",
            "crates.io",
            "example-crate",
            "rust",
            "src/lib.rs",
            "pub struct Item;\nimpl Item { pub fn push(&self) {} }\n",
            "push",
            "example_crate#Item/push",
            "[package]\nname='example-crate'\nversion='1.0.0'\n",
        ),
        (
            "pypi",
            "pypi.org",
            "greeting",
            "python",
            "greeting/core.pyi",
            "class Base:\n    def get(self) -> str: ...\n",
            "get",
            "greeting/core#Base/get",
            "",
        ),
        (
            "pypi",
            "pypi.org",
            "greeting",
            "python",
            "greeting/core.pyi",
            "# coding: latin-1\n# café\nclass Base:\n    def get(self) -> str: ...\n",
            "get",
            "greeting/core#Base/get",
            "",
        ),
        (
            "npm",
            "npmjs.org",
            "greeting",
            "typescript",
            "index.d.ts",
            "export declare class Base { get(): string; }\n",
            "get",
            "greeting#Base/get",
            r#"{"name":"greeting","version":"1.0.0","types":"index.d.ts"}"#,
        ),
    ];
    for (manager, registry, name, language, path, text, target, suffix, manifest) in cases {
        let (owner, origin) = installed_package(manager, registry, name)?;
        let language = rift_protocol::read::Language {
            name: language.to_owned(),
            dialect: None,
        };
        let path = ProjectPath::new(path)?;
        let files = [PackageSource::new(&path, text)];
        let manifest_path = ProjectPath::new(if manager == "cargo" {
            "Cargo.toml"
        } else {
            "package.json"
        })?;
        let context = if manifest.is_empty() {
            Vec::new()
        } else {
            vec![PackageSource::new(&manifest_path, manifest)]
        };
        let import_roots = if manager == "pypi" {
            vec![super::python_import_root(&ProjectPath::new("greeting")?)?]
        } else {
            Vec::new()
        };
        let input = ExactPackageInput::new(
            &owner,
            &language,
            &origin,
            &files,
            ExactPackageLimits::new(16, 65536),
        )?
        .with_framework_context(&context, &[])?
        .with_import_roots(&import_roots)?;
        let analysis = PackageAnalyzer::analyze(input, 1)?;
        let offset = u64::try_from(text.find(target).ok_or("target position")?)?;
        let selected = declaration_at(&analysis, &path, offset)?;
        assert_eq!(analysis.publication().namespace, owner);
        assert_eq!(
            selected.symbol.as_str(),
            format!("rift://symbol/{}/{suffix}", language.name)
        );
        assert!(selected.range.start <= offset && offset < selected.range.end);
        let file = analysis
            .files()
            .iter()
            .find(|file| file.file().path() == &path)
            .expect("file")
            .file();
        let original = file.original_range(selected.range.clone());
        let delta = u64::from(!text.is_ascii());
        assert_eq!(original.start + delta, selected.range.start);
        assert_eq!(original.end + delta, selected.range.end);
        assert_eq!(file.decoded_range(&original), Some(selected.range));
    }
    Ok(())
}

#[test]
fn captured_runtime_stub_uses_exact_runtime_owner() -> TestResult {
    let runtime = RuntimeIdentity {
        runtime: "cpython".to_owned(),
        version: "3.14.7".to_owned(),
    };
    let owner = runtime.namespace()?;
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Stdlib {
            runtime: Some(runtime),
        }),
        SourceKind::Authored,
    )?;
    let language = rift_protocol::read::Language {
        name: "python".to_owned(),
        dialect: None,
    };
    let path = ProjectPath::new("builtins.pyi")?;
    let text = "class list:\n    def append(self, value: object) -> None: ...\n";
    let files = [PackageSource::new(&path, text)];
    let roots = [PackageImportRoot::runtime(owner.clone(), None)?];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(4, 4096),
    )?
    .with_import_roots(&roots)?;
    let analysis = PackageAnalyzer::analyze(input, 1)?;
    let selected = declaration_at(
        &analysis,
        &path,
        u64::try_from(text.find("append").ok_or("append")?)?,
    )?;
    assert_eq!(
        selected.symbol.as_str(),
        "rift://symbol/python/builtins#list/append"
    );
    assert_eq!(
        analysis.publication().namespace,
        SymbolNamespace::Runtime {
            runtime: "cpython".to_owned()
        }
    );
    Ok(())
}

#[test]
fn an_unnamed_declaration_never_selects_the_named_enclosing_module() -> TestResult {
    let package = PackageIdentity {
        manager: "npm".to_owned(),
        registry: "npmjs.org".to_owned(),
        name: "greeting".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace()?;
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )?;
    let language = rift_protocol::read::Language {
        name: "typescript".to_owned(),
        dialect: None,
    };
    let path = ProjectPath::new("internal.d.ts")?;
    // The non-entry file is a named module, even when a position names no declaration.
    let cases: [(_, _, &[_]); 4] = [
        (
            "export declare class Hidden { get(): string; }\n",
            true,
            &[Some("greeting/internal.d.ts/Hidden/get")],
        ),
        (
            "export declare class Hidden { static get(): string; get(): string; }\n",
            true,
            &[
                Some("greeting/internal.d.ts/Hidden/get"),
                Some("greeting/internal.d.ts/Hidden/get#1"),
            ],
        ),
        (
            "export declare class Hidden { [get: string]: number; }\n",
            true,
            &[None],
        ),
        ("declare class Hidden { get(): string; }\n", false, &[None]),
    ];
    for (text, has_module, expected) in cases {
        let files = [PackageSource::new(&path, text)];
        let manifest = ProjectPath::new("package.json")?;
        let context = [PackageSource::new(
            &manifest,
            r#"{"name":"greeting","version":"1.0.0","types":"index.d.ts"}"#,
        )];
        let input = ExactPackageInput::new(
            &owner,
            &language,
            &origin,
            &files,
            ExactPackageLimits::new(4, 4096),
        )?
        .with_framework_context(&context, &[])?;
        let analysis = PackageAnalyzer::analyze(input, 1)?;
        assert_eq!(
            analysis.publication().declarations.iter().any(|item| {
                item.symbol.as_str() == "rift://symbol/typescript/greeting/internal.d.ts"
            }),
            has_module,
            "{text}",
        );
        let offsets: Vec<_> = text
            .match_indices("get")
            .map(|(offset, _)| offset)
            .collect();
        assert_eq!(offsets.len(), expected.len(), "{text}");
        for (offset, expected) in offsets.into_iter().zip(expected) {
            let selected = declaration_at(&analysis, &path, u64::try_from(offset)?)
                .ok()
                .map(|found| {
                    SymbolAddress::parse(found.symbol.as_str())
                        .map(|identity| identity.qualified_path().join("/"))
                })
                .transpose()?;
            assert_eq!(selected.as_deref(), *expected, "{text} at {offset}");
        }
    }
    Ok(())
}

#[test]
fn an_unknown_position_inside_a_named_module_names_no_target() -> TestResult {
    let package = PackageIdentity {
        manager: "pypi".to_owned(),
        registry: "pypi.org".to_owned(),
        name: "greeting".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace()?;
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )?;
    let language = rift_protocol::read::Language {
        name: "python".to_owned(),
        dialect: None,
    };
    let path = ProjectPath::new("greeting/core.py")?;
    let text = "def valid(): pass\n\n# no declaration at this position\n";
    let files = [PackageSource::new(&path, text)];
    let roots = [super::python_import_root(&ProjectPath::new("greeting")?)?];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(4, 4096),
    )?
    .with_import_roots(&roots)?;
    let analysis = PackageAnalyzer::analyze(input, 1)?;
    let offset = u64::try_from(text.find("no declaration").ok_or("comment")?)?;
    assert!(
        analysis
            .publication()
            .declarations
            .iter()
            .any(|declaration| declaration.range.start <= offset && offset < declaration.range.end)
    );
    assert!(declaration_at(&analysis, &path, offset).is_err());
    Ok(())
}

#[test]
fn a_refused_package_is_logged_once_with_its_file_and_bound() -> TestResult {
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let package = |name: &str| {
        SourcePackage::Installed(PackageIdentity {
            manager: "npm".to_owned(),
            registry: "npmjs.org".to_owned(),
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
        })
    };
    let first = ProjectPath::new("dist/index.d.ts")?;
    let second = ProjectPath::new("dist/other.d.ts")?;
    let error = rift_error::errors::syntax::too_deep()
        .path(first.as_str())
        .syntax_depth_max(512_u32)
        .error();

    let refusals = InstalledRefusals::default();
    refusals.log(&package("greeting"), &first, &error);
    refusals.log(&package("greeting"), &first, &error);
    refusals.log(&package("greeting"), &second, &error);
    refusals.log(&package("farewell"), &first, &error);
    // Another publication reports the package again.
    InstalledRefusals::default().log(&package("greeting"), &first, &error);

    let records = drain
        .queued_records()
        .into_iter()
        .filter(|record| record.level() == "warn")
        .map(|record| record.fields().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 3, "{records:?}");
    for (record, name) in records.iter().zip(["greeting", "farewell", "greeting"]) {
        let package = format!("npm/{name}@1.0.0");
        for expected in [package.as_str(), first.as_str(), "512"] {
            assert!(record.contains(expected), "{expected}: {record}");
        }
    }
    Ok(())
}

#[test]
fn node_runtime_definition_uses_the_static_javascript_address() -> TestResult {
    let runtime = RuntimeIdentity {
        runtime: "node".to_owned(),
        version: "22.14.0".to_owned(),
    };
    let owner = runtime.namespace()?;
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Stdlib {
            runtime: Some(runtime),
        }),
        SourceKind::Authored,
    )?;
    let language = rift_protocol::language::ShippedLanguage::JavaScript.language();
    for (module, name) in [
        ("fs", "readFileSync"),
        ("fs", "writeFileSync"),
        ("sqlite", "DatabaseSync"),
    ] {
        let path = ProjectPath::new(format!("{module}.d.ts"))?;
        let text = format!(
            r#"declare module "node:{module}" {{ export function {name}(path: string): string; }}"#
        );
        let files = [PackageSource::new(&path, &text)];
        let input = ExactPackageInput::new(
            &owner,
            &language,
            &origin,
            &files,
            ExactPackageLimits::new(4, 4096),
        )?;
        let analysis = PackageAnalyzer::analyze(input, 1)?;
        let selected = declaration_at(
            &analysis,
            &path,
            u64::try_from(text.find(name).ok_or("name")?)?,
        )?;
        assert_eq!(
            selected.symbol.as_str(),
            format!("rift://symbol/javascript/{module}#{name}")
        );
        assert_eq!(analysis.publication().namespace, owner);
    }
    Ok(())
}
