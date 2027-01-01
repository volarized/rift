use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::index::PackageArtifact;
use rift_protocol::read::{Language, PackageIdentity};

use super::{PackageImportRoot, PackageImportRootOrigin, validate_roots};
use crate::{ExactPackageInput, ExactPackageLimits, PackageSource};

fn root(prefix: Option<&str>, modules: &[&str]) -> PackageImportRoot {
    PackageImportRoot::new(
        prefix.map(|path| ProjectPath::new(path).expect("prefix")),
        modules.iter().map(|module| (*module).to_owned()).collect(),
        PackageImportRootOrigin::Flit,
    )
    .expect("import root")
}

#[test]
fn roots_preserve_original_paths_and_selected_artifact() {
    let package = PackageIdentity {
        manager: "pypi".to_owned(),
        registry: "pypi.org".to_owned(),
        name: "click".to_owned(),
        version: "8.3.3".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let language = Language::from_identity_segment("python").expect("language");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("origin");
    let path = ProjectPath::new("src/click/core.py").expect("source path");
    let files = [PackageSource::new(&path, "def command(): pass")];
    let roots = [root(Some("src"), &["click"])];
    let artifact = PackageArtifact::new("click-8.3.3.tar.gz", &[]).expect("source artifact");
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(1, 64),
    )
    .expect("input");
    assert!(input.import_roots().is_empty());
    assert!(input.artifact().is_none());
    let input = input
        .with_import_roots(&roots)
        .expect("bounded roots")
        .with_artifact(&artifact);
    assert_eq!(input.files()[0].path().as_str(), "src/click/core.py");
    assert_eq!(input.import_roots()[0].prefix(), roots[0].prefix());
    assert_eq!(input.import_roots()[0].modules(), ["click"]);
    assert_eq!(
        input.import_roots()[0].origin(),
        PackageImportRootOrigin::Flit
    );
    assert_eq!(input.artifact(), Some(&artifact));
}

#[test]
fn module_grammar_and_unique_prefixes_are_validated() {
    let unicode = root(None, &["α.module", "six"]);
    assert!(unicode.prefix().is_none());
    for modules in [
        vec![],
        vec![""],
        vec!["a..b"],
        vec!["a-b"],
        vec!["9a"],
        vec!["a", "a"],
    ] {
        assert!(
            PackageImportRoot::new(
                None,
                modules.into_iter().map(str::to_owned).collect(),
                PackageImportRootOrigin::PyModules,
            )
            .is_err()
        );
    }
    assert!(
        PackageImportRoot::new(
            Some(ProjectPath::new("").expect("root path")),
            vec!["six".to_owned()],
            PackageImportRootOrigin::Wheel,
        )
        .is_err()
    );
    assert!(validate_roots(&[root(None, &["six"]), root(None, &["click"])]).is_err());
    assert!(validate_roots(&[]).is_ok());
}

#[test]
fn every_module_and_root_is_retained() {
    let modules = (0..10_000)
        .map(|index| format!("m{index}"))
        .collect::<Vec<_>>();
    let wheel = PackageImportRoot::new(None, modules, PackageImportRootOrigin::Wheel)
        .expect("a wheel with 10,000 top-level modules");
    assert_eq!(wheel.modules().len(), 10_000);
    let long = PackageImportRoot::new(
        Some(ProjectPath::new("src").expect("prefix")),
        vec!["x".repeat(100_000)],
        PackageImportRootOrigin::PyModules,
    )
    .expect("a long module name");
    let mut roots = (0..10_000)
        .map(|index| root(Some(&format!("root{index}")), &["module"]))
        .collect::<Vec<_>>();
    roots.extend([wheel, long]);
    assert!(validate_roots(&roots).is_ok());
}

#[test]
fn setuptools_lists_share_one_root() {
    let modules = (0..10_000)
        .map(|index| format!("module_{index}"))
        .collect::<Vec<_>>();
    let combined =
        PackageImportRoot::setuptools(None, modules, vec!["sample".to_owned(), "other".to_owned()])
            .expect("every module and package");
    assert!(validate_roots(std::slice::from_ref(&combined)).is_ok());
    assert_eq!(combined.modules().len(), 10_002);
    for package in ["sample", "sample.sub"] {
        assert!(
            PackageImportRoot::setuptools(
                None,
                vec!["sample".to_owned()],
                vec![package.to_owned()]
            )
            .is_err(),
            "a top-level module shadows the listed package {package}"
        );
    }
}

#[test]
fn egg_info_needs_a_source_inventory() {
    assert!(
        PackageImportRoot::new(
            None,
            vec!["widget".into()],
            PackageImportRootOrigin::EggInfo
        )
        .is_err()
    );
}
