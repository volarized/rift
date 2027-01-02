use std::path::Path;

use super::*;
use crate::build_paths;

const DEFAULT: &str = "[build-system]\nrequires=['pdm-backend']\nbuild-backend='pdm.backend'\n";
const SOURCE: &str = "def application():\n    pass\n";
const SETUPTOOLS: &str = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['main','helper']\n";

#[test]
fn selected_metadata_and_context_metadata_require_same_captured_root_proof() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", SETUPTOOLS);
    write(directory.path(), "main.py", SOURCE);
    write(directory.path(), "helper.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("metadata path");
    let main = ProjectPath::new("main.py").expect("main path");
    let helper = ProjectPath::new("helper.py").expect("helper path");
    let metadata = PackageSource::new(&metadata_path, SETUPTOOLS);
    let files = [
        PackageSource::new(&main, SOURCE),
        PackageSource::new(&helper, SOURCE),
    ];
    let paths = observations(directory.path(), metadata, &files);
    let owner = rift_protocol::identity::SymbolNamespace::Local;
    let language = rift_syntax::ShippedLanguage::Python.language();
    let context = [metadata];
    let selected = [files[0], files[1], metadata];
    let mut expected = None;
    for (files, context) in [(&files[..], &context[..]), (&selected[..], &[][..])] {
        let input = ModulePlacementInput::workspace(
            &owner,
            &language,
            files,
            context,
            &[],
            (32, 16 * 1024 * 1024, SyntaxLimits::DEFAULT),
        )
        .expect("captured input");
        assert!(import_roots(&input).is_empty());
        let input = input
            .with_build_paths(&paths)
            .expect("captured path observations");
        let roots = import_roots(&input);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].modules(), ["main", "helper"]);
        assert_eq!(roots[0].origin(), PackageImportRootOrigin::PyModules);
        assert!(roots[0].prefix().is_none());
        let projected = super::super::python_module("main.py", &roots);
        assert_eq!(projected, Some(vec!["main".to_owned()]));
        if let Some(expected) = &expected {
            assert_eq!(&projected, expected);
        } else {
            expected = Some(projected);
        }
    }
}

#[test]
fn explicit_setuptools_modules_use_captured_files_without_directory_inventory() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", SETUPTOOLS);
    write(directory.path(), "main.py", SOURCE);
    write(directory.path(), "helper.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let main = ProjectPath::new("main.py").expect("path");
    let helper = ProjectPath::new("helper.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, SETUPTOOLS);
    let files = [
        PackageSource::new(&main, SOURCE),
        PackageSource::new(&helper, SOURCE),
    ];
    let paths = observations(directory.path(), metadata, &files);
    let root =
        captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("explicit modules");
    assert_eq!(root.modules(), ["main", "helper"]);
    assert_eq!(root.origin(), PackageImportRootOrigin::PyModules);
    assert!(root.prefix().is_none());
    assert_eq!(
        super::super::python_module("main.py", &[root]),
        Some(vec!["main".to_owned()])
    );
    assert!(!paths.contains_key(&ObservationPath("src".to_owned())));
    for missing in [
        "",
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "main.py",
        "helper.py",
    ] {
        let mut incomplete = paths.clone();
        incomplete.remove(&ObservationPath(missing.to_owned()));
        assert!(
            captured_root(metadata, &files, SyntaxLimits::DEFAULT, &incomplete).is_none(),
            "{missing}"
        );
    }
    assert!(captured_root(metadata, &files[..1], SyntaxLimits::DEFAULT, &paths).is_none());
    for filename in ["setup.py", "setup.cfg"] {
        write(directory.path(), filename, "# custom configuration");
        let paths = observations(directory.path(), metadata, &files);
        assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
        std::fs::remove_file(directory.path().join(filename)).expect("remove configuration");
    }
}

#[test]
fn explicit_setuptools_package_directory_preserves_original_paths() {
    let directory = tempfile::tempdir().expect("directory");
    let text = format!("{SETUPTOOLS}package-dir={{''='src'}}\npackages=[]\n");
    write(directory.path(), "nested/pyproject.toml", &text);
    write(directory.path(), "nested/src/main.py", SOURCE);
    write(directory.path(), "nested/src/helper.py", SOURCE);
    let metadata_path = ProjectPath::new("nested/pyproject.toml").expect("path");
    let main = ProjectPath::new("nested/src/main.py").expect("path");
    let helper = ProjectPath::new("nested/src/helper.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, &text);
    let files = [
        PackageSource::new(&main, SOURCE),
        PackageSource::new(&helper, SOURCE),
    ];
    let paths = observations(directory.path(), metadata, &files);
    let root =
        captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("explicit directory");
    assert_eq!(root.prefix().expect("prefix").as_str(), "nested/src");
    assert_eq!(files[0].path().as_str(), "nested/src/main.py");
    assert_eq!(
        super::super::python_module(main.as_str(), &[root]),
        Some(vec!["main".to_owned()])
    );
}

#[test]
fn unsupported_setuptools_configuration_never_supplies_roots() {
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    for field in [
        "cmdclass={build_py='custom.Builder'}",
        "dynamic={version={attr='main.version'}}",
        "ext-modules=[]",
        "packages={find={where=['src']}}",
        "package-dir={'other'='src'}",
        "package-dir={''='../src'}",
    ] {
        let text = format!("{SETUPTOOLS}{field}\n");
        assert!(
            build_paths(
                PackageSource::new(&metadata_path, &text),
                &[],
                SyntaxLimits::DEFAULT
            )
            .is_none(),
            "{field}"
        );
    }
    for text in [
        SETUPTOOLS.replace("setuptools==80.9.0", "setuptools>=61"),
        SETUPTOOLS.replace(
            "requires=['setuptools==80.9.0']",
            "requires=['setuptools==80.9.0','plugin']",
        ),
        format!("{SETUPTOOLS}[project]\ndynamic=['version']\n"),
        SETUPTOOLS.replace(
            "build-backend='setuptools.build_meta'",
            "build-backend='setuptools.build_meta'\nbackend-path=['.']",
        ),
        SETUPTOOLS.replace("['main','helper']", "['main','main']"),
        SETUPTOOLS.replace("['main','helper']", "['nested.main']"),
        SETUPTOOLS.replace("py-modules=['main','helper']", "zip-safe=true"),
        format!("{SETUPTOOLS}include-package-data='yes'\n"),
        format!("{SETUPTOOLS}license-files=true\n"),
    ] {
        assert!(
            build_paths(
                PackageSource::new(&metadata_path, &text),
                &[],
                SyntaxLimits::DEFAULT
            )
            .is_none()
        );
    }
}

#[test]
fn explicit_setuptools_modules_are_all_retained() {
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let modules = (0..5_000)
        .map(|index| format!("'module_{index}'"))
        .collect::<Vec<_>>()
        .join(",");
    let text = SETUPTOOLS.replace("['main','helper']", &format!("[{modules}]"));
    let metadata = PackageSource::new(&metadata_path, &text);
    let paths = build_paths(metadata, &[], SyntaxLimits::DEFAULT).expect("every module");
    assert!(paths.len() > 5_000, "{}", paths.len());
}

#[cfg(unix)]
#[test]
fn symlink_setuptools_module_never_establishes_root() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", SETUPTOOLS);
    write(directory.path(), "main.py", SOURCE);
    write(directory.path(), "actual.py", SOURCE);
    std::os::unix::fs::symlink("actual.py", directory.path().join("helper.py"))
        .expect("module symlink");
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let main = ProjectPath::new("main.py").expect("path");
    let helper = ProjectPath::new("helper.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, SETUPTOOLS);
    let files = [
        PackageSource::new(&main, SOURCE),
        PackageSource::new(&helper, SOURCE),
    ];
    let paths = observations(directory.path(), metadata, &files);
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
}

const PACKAGES: &str = "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[project]\nname='directory-selection'\nversion='1.0.0'\n[tool.setuptools]\npackages=['sample']\npy-modules=[]\n";

#[test]
fn setuptools_module_shadowing_listed_package_refuses_configuration() {
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    for package in ["sample", "sample.sub"] {
        let text = PACKAGES
            .replace("py-modules=[]", "py-modules=['sample']")
            .replace("packages=['sample']", &format!("packages=['{package}']"));
        assert!(
            build_paths(
                PackageSource::new(&metadata_path, &text),
                &[],
                SyntaxLimits::DEFAULT
            )
            .is_none(),
            "a top-level module shadows the listed package {package}"
        );
    }
}

#[test]
fn literal_setuptools_packages_and_modules_are_placed_together() {
    for prefix in ["", "nested/src/"] {
        let directory = tempfile::tempdir().expect("directory");
        let text = PACKAGES.replace("py-modules=[]", "py-modules=['main','helper']");
        let text = if prefix.is_empty() {
            text
        } else {
            format!("{text}package-dir={{''='src'}}\n")
        };
        let metadata_path = ProjectPath::new(if prefix.is_empty() {
            "pyproject.toml"
        } else {
            "nested/pyproject.toml"
        })
        .expect("metadata path");
        write(directory.path(), metadata_path.as_str(), &text);
        let sources = [
            "main.py",
            "helper.py",
            "sample/__init__.py",
            "sample/mod.py",
        ]
        .map(|path| ProjectPath::new(format!("{prefix}{path}")).expect("path"));
        for path in &sources {
            write(directory.path(), path.as_str(), SOURCE);
        }
        let metadata = PackageSource::new(&metadata_path, &text);
        let files = sources
            .iter()
            .map(|path| PackageSource::new(path, SOURCE))
            .collect::<Vec<_>>();
        let paths = observations(directory.path(), metadata, &files);
        let owner = rift_protocol::identity::SymbolNamespace::Local;
        let language = rift_syntax::ShippedLanguage::Python.language();
        let context = [metadata];
        let input = ModulePlacementInput::workspace(
            &owner,
            &language,
            &files,
            &context,
            &[],
            (32, 16 * 1024 * 1024, SyntaxLimits::DEFAULT),
        )
        .expect("input")
        .with_build_paths(&paths)
        .expect("build paths");
        let roots = import_roots(&input);
        assert_eq!(roots.len(), 1);
        for (path, expected) in [
            ("main.py", Some(&["main"][..])),
            ("helper.py", Some(&["helper"][..])),
            ("sample/__init__.py", Some(&["sample"][..])),
            ("sample/mod.py", Some(&["sample", "mod"][..])),
            ("sample.py", None),
            ("main/__init__.py", None),
            ("main/nested.py", None),
            ("sample/unlisted/__init__.py", None),
            ("sample/unlisted/deep.py", None),
            ("unlisted.py", None),
        ] {
            assert_eq!(
                super::super::python_module(&format!("{prefix}{path}"), &roots),
                expected.map(|parts| parts.iter().map(|part| (*part).to_owned()).collect()),
                "{path}"
            );
        }
        for missing in ["main.py", "helper.py", "sample"] {
            let mut incomplete = paths.clone();
            incomplete.remove(&ObservationPath(format!("{prefix}{missing}")));
            assert!(
                captured_root(metadata, &files, SyntaxLimits::DEFAULT, &incomplete).is_none(),
                "{missing}"
            );
        }
        assert!(captured_root(metadata, &files[1..], SyntaxLimits::DEFAULT, &paths).is_none());
    }
}

#[test]
fn literal_setuptools_packages_without_py_modules_are_placed() {
    assert_setuptools_packages_configuration_is_placed(&PACKAGES.replace("py-modules=[]\n", ""));
}

#[test]
fn literal_setuptools_packages_with_metadata_keys_are_placed() {
    for fields in [
        "include-package-data=true\nzip-safe=false\n",
        "include-package-data=false\nzip-safe=true\n",
        "license-files=['LICENSE*']\nplatforms=['any']\nprovides=['sample']\nobsoletes=['old_sample']\n",
    ] {
        assert_setuptools_packages_configuration_is_placed(&format!("{PACKAGES}{fields}"));
    }
}

fn assert_setuptools_packages_configuration_is_placed(text: &str) {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", text);
    write(directory.path(), "sample/mod.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let member = ProjectPath::new("sample/mod.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, text);
    let files = [PackageSource::new(&member, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let root =
        captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("packages selection");
    assert_eq!(
        super::super::python_module(member.as_str(), &[root]),
        Some(vec!["sample".to_owned(), "mod".to_owned()])
    );
}

#[test]
fn unmodeled_setuptools_file_keys_and_unknown_keys_stay_unresolved() {
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    for field in [
        "package-data={sample=['*.py']}",
        "exclude-package-data={sample=['*.py']}",
        "data-files={'sample'=['other.py']}",
        "script-files=['script.py']",
        "unknown-option=true",
    ] {
        let text = format!("{PACKAGES}{field}\n");
        assert!(
            build_paths(
                PackageSource::new(&metadata_path, &text),
                &[],
                SyntaxLimits::DEFAULT
            )
            .is_none(),
            "{field}"
        );
    }
}

#[test]
fn literal_setuptools_packages_place_listed_directories_and_direct_members() {
    let directory = tempfile::tempdir().expect("directory");
    let sources = [
        ("sample/__init__.py", "def from_package():\n    return 1\n"),
        ("sample/mod.py", "def from_member():\n    return 2\n"),
        ("sample.py", "def from_script():\n    return 3\n"),
        (
            "sample/unlisted/__init__.py",
            "def from_unlisted():\n    return 4\n",
        ),
        ("leaf.py", "def from_flat():\n    return 5\n"),
    ];
    write(directory.path(), "pyproject.toml", PACKAGES);
    for (path, text) in sources {
        write(directory.path(), path, text);
    }
    let metadata_path = ProjectPath::new("pyproject.toml").expect("metadata path");
    let paths = sources
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("source path"))
        .collect::<Vec<_>>();
    let metadata = PackageSource::new(&metadata_path, PACKAGES);
    let files = paths
        .iter()
        .zip(sources)
        .map(|(path, (_, text))| PackageSource::new(path, text))
        .collect::<Vec<_>>();
    let observed = observations(directory.path(), metadata, &files);
    let owner = rift_protocol::identity::SymbolNamespace::Local;
    let language = rift_syntax::ShippedLanguage::Python.language();
    let context = [metadata];
    let input = ModulePlacementInput::workspace(
        &owner,
        &language,
        &files,
        &context,
        &[],
        (32, 16 * 1024 * 1024, SyntaxLimits::DEFAULT),
    )
    .expect("captured input")
    .with_build_paths(&observed)
    .expect("captured path observations");
    let roots = import_roots(&input);
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].modules(), ["sample"]);
    assert_eq!(roots[0].origin(), PackageImportRootOrigin::Packages);
    assert!(roots[0].prefix().is_none());
    for (path, expected) in [
        ("sample/__init__.py", Some(&["sample"][..])),
        ("sample/mod.py", Some(&["sample", "mod"][..])),
        ("sample.py", None),
        ("sample/unlisted/__init__.py", None),
        ("sample/unlisted/deep.py", None),
        ("leaf.py", None),
    ] {
        assert_eq!(
            super::super::python_module(path, &roots),
            expected.map(|parts| parts.iter().map(|part| (*part).to_owned()).collect()),
            "{path}"
        );
    }
    for missing in ["", "pyproject.toml", "setup.py", "setup.cfg", "sample"] {
        let mut incomplete = observed.clone();
        incomplete.remove(&ObservationPath(missing.to_owned()));
        assert!(
            captured_root(metadata, &files, SyntaxLimits::DEFAULT, &incomplete).is_none(),
            "{missing}"
        );
    }
    let absent = PACKAGES.replace("['sample']", "['sample','absent']");
    let absent_metadata = PackageSource::new(&metadata_path, &absent);
    let observed = observations(directory.path(), absent_metadata, &files);
    assert!(captured_root(absent_metadata, &files, SyntaxLimits::DEFAULT, &observed).is_none());
}

#[test]
fn literal_setuptools_namespace_package_without_init_is_placed() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", PACKAGES);
    write(directory.path(), "sample/mod.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let member = ProjectPath::new("sample/mod.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, PACKAGES);
    let files = [PackageSource::new(&member, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let root =
        captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("namespace package");
    assert_eq!(root.modules(), ["sample"]);
    assert_eq!(root.origin(), PackageImportRootOrigin::Packages);
    assert_eq!(
        super::super::python_module(member.as_str(), &[root]),
        Some(vec!["sample".to_owned(), "mod".to_owned()])
    );
}

#[test]
fn literal_setuptools_packages_under_src_package_directory_preserve_original_paths() {
    let directory = tempfile::tempdir().expect("directory");
    let text = format!("{PACKAGES}package-dir={{''='src'}}\n");
    write(directory.path(), "nested/pyproject.toml", &text);
    write(directory.path(), "nested/src/sample/__init__.py", SOURCE);
    write(directory.path(), "nested/src/sample/mod.py", SOURCE);
    write(
        directory.path(),
        "nested/src/sample/unlisted/__init__.py",
        SOURCE,
    );
    write(directory.path(), "nested/sample/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("nested/pyproject.toml").expect("path");
    let sources = [
        "nested/src/sample/__init__.py",
        "nested/src/sample/mod.py",
        "nested/src/sample/unlisted/__init__.py",
        "nested/sample/__init__.py",
    ]
    .map(|path| ProjectPath::new(path).expect("path"));
    let metadata = PackageSource::new(&metadata_path, &text);
    let files = sources
        .iter()
        .map(|path| PackageSource::new(path, SOURCE))
        .collect::<Vec<_>>();
    let paths = observations(directory.path(), metadata, &files);
    assert!(paths.contains_key(&ObservationPath("nested/src/sample".to_owned())));
    let root = captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("src layout");
    assert_eq!(root.prefix().expect("prefix").as_str(), "nested/src");
    assert_eq!(root.modules(), ["sample"]);
    let roots = [root];
    for (path, expected) in [
        ("nested/src/sample/__init__.py", Some(&["sample"][..])),
        ("nested/src/sample/mod.py", Some(&["sample", "mod"][..])),
        ("nested/src/sample/unlisted/__init__.py", None),
        ("nested/sample/__init__.py", None),
    ] {
        assert_eq!(
            super::super::python_module(path, &roots),
            expected.map(|parts| parts.iter().map(|part| (*part).to_owned()).collect()),
            "{path}"
        );
    }
    let mut incomplete = paths.clone();
    incomplete.remove(&ObservationPath("nested/src/sample".to_owned()));
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &incomplete).is_none());
}

fn write(root: &Path, path: &str, bytes: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("file parent")).expect("directories");
    std::fs::write(path, bytes).expect("source");
}

fn observations(
    root: &Path,
    metadata: PackageSource<'_>,
    files: &[PackageSource<'_>],
) -> BTreeMap<ObservationPath, Option<ArchiveMemberKind>> {
    build_paths(metadata, files, SyntaxLimits::DEFAULT)
        .expect("request paths")
        .into_iter()
        .filter_map(|path| {
            let kind = match std::fs::symlink_metadata(root.join(&path.0)) {
                Ok(metadata) if metadata.file_type().is_symlink() => Some(ArchiveMemberKind::Link),
                Ok(metadata) if metadata.is_dir() => Some(ArchiveMemberKind::Directory),
                Ok(metadata) if metadata.is_file() => Some(ArchiveMemberKind::File),
                Ok(_) => return None,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("capture failed: {error}"),
            };
            Some((path, kind))
        })
        .collect()
}

#[test]
fn verified_missing_src_establishes_default_package_root() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(directory.path(), "beacon/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("beacon/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let root = captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("root");
    assert!(root.prefix().is_none());
    assert_eq!(root.modules(), ["beacon"]);
    assert_eq!(root.origin(), PackageImportRootOrigin::Pdm);
    assert_eq!(paths.get(&ObservationPath("src".to_owned())), Some(&None));
}

#[test]
fn empty_src_directory_blocks_root_package_selection() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(directory.path(), "beacon/__init__.py", SOURCE);
    std::fs::create_dir(directory.path().join("src")).expect("empty src");
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("beacon/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let config = config(metadata, SyntaxLimits::DEFAULT).expect("config");
    assert_eq!(root(&config, &paths).expect("selected src").as_str(), "src");
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
}

#[test]
fn retained_src_package_preserves_original_path() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(directory.path(), "src/beacon/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("src/beacon/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let root = captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("root");
    assert_eq!(root.prefix().expect("prefix").as_str(), "src");
    assert_eq!(root.modules(), ["beacon"]);
    assert_eq!(files[0].path().as_str(), "src/beacon/__init__.py");
}

#[test]
fn missing_observations_never_prove_absence() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(directory.path(), "beacon/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("beacon/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    for missing in [
        "",
        "pyproject.toml",
        "src",
        "pdm_build.py",
        "beacon",
        "beacon/__init__.py",
    ] {
        let mut incomplete = paths.clone();
        incomplete.remove(&ObservationPath(missing.to_owned()));
        assert!(
            captured_root(metadata, &files, SyntaxLimits::DEFAULT, &incomplete).is_none(),
            "{missing}"
        );
    }
}

#[test]
fn present_default_hook_and_custom_build_settings_refuse_roots() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "beacon/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("beacon/__init__.py").expect("path");
    let files = [PackageSource::new(&path, SOURCE)];
    for setting in [
        "custom-hook='build.py'",
        "run-setuptools=true",
        "includes=['beacon']",
        "excludes=['beacon']",
    ] {
        let text = format!("{DEFAULT}\n[tool.pdm.build]\n{setting}\n");
        write(directory.path(), "pyproject.toml", &text);
        let metadata = PackageSource::new(&metadata_path, &text);
        let paths = observations(directory.path(), metadata, &files);
        assert!(
            captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none(),
            "{setting}"
        );
    }
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(
        directory.path(),
        "pdm_build.py",
        "def pdm_build_initialize(context): pass\n",
    );
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let paths = observations(directory.path(), metadata, &files);
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
}

#[test]
fn metadata_parent_and_explicit_package_directory_use_captured_paths() {
    let directory = tempfile::tempdir().expect("directory");
    let text = format!("{DEFAULT}\n[tool.pdm.build]\npackage-dir='lib'\n");
    write(directory.path(), "nested/pyproject.toml", &text);
    write(directory.path(), "nested/lib/beacon/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("nested/pyproject.toml").expect("path");
    let path = ProjectPath::new("nested/lib/beacon/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, &text);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let root = captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("root");
    assert_eq!(root.prefix().expect("prefix").as_str(), "nested/lib");
    assert!(paths.contains_key(&ObservationPath("nested/pdm_build.py".to_owned())));
    assert!(!paths.contains_key(&ObservationPath("pdm_build.py".to_owned())));
}

#[test]
fn fastapi_source_includes_preserve_installed_module_name() {
    let directory = tempfile::tempdir().expect("directory");
    let text = format!(
        "{DEFAULT}\n[tool.pdm.build]\nsource-includes=['tests/','docs_src/','scripts/','docs/en/docs/img/favicon.png']\n"
    );
    write(directory.path(), "pyproject.toml", &text);
    write(directory.path(), "fastapi/__init__.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("fastapi/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, &text);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    let root = captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).expect("root");
    let wheel = PackageImportRoot::new(
        None,
        vec!["fastapi".to_owned()],
        PackageImportRootOrigin::Wheel,
    )
    .expect("wheel root");
    assert_eq!(
        super::super::python_module("fastapi/applications.py", &[root]),
        super::super::python_module("fastapi/applications.pyi", &[wheel])
    );
}

#[test]
fn module_only_layout_and_unsupported_metadata_remain_unresolved() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(directory.path(), "beacon.py", SOURCE);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("beacon.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
    for text in [
        "[broken",
        "[build-system]\nbuild-backend='other'\nrequires=['other']",
        "[build-system]\nbuild-backend='pdm.backend'\nrequires=['pdm-backend','plugin']",
    ] {
        assert!(
            build_paths(
                PackageSource::new(&metadata_path, text),
                &files,
                SyntaxLimits::DEFAULT
            )
            .is_none()
        );
    }
}

#[cfg(unix)]
#[test]
fn symlink_src_and_package_paths_do_not_establish_roots() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    write(directory.path(), "actual/beacon/__init__.py", SOURCE);
    std::os::unix::fs::symlink("actual", directory.path().join("src")).expect("symlink");
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let path = ProjectPath::new("src/beacon/__init__.py").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
    std::fs::remove_file(directory.path().join("src")).expect("remove symlink");
    std::os::unix::fs::symlink("actual/beacon", directory.path().join("beacon"))
        .expect("package symlink");
    let path = ProjectPath::new("beacon/__init__.py").expect("path");
    let files = [PackageSource::new(&path, SOURCE)];
    let paths = observations(directory.path(), metadata, &files);
    assert!(captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none());
}

#[test]
fn excluded_package_directories_do_not_establish_import_roots() {
    let directory = tempfile::tempdir().expect("directory");
    write(directory.path(), "pyproject.toml", DEFAULT);
    let metadata_path = ProjectPath::new("pyproject.toml").expect("path");
    let metadata = PackageSource::new(&metadata_path, DEFAULT);
    for name in ["__pycache__", "__pypackages__", "build"] {
        let path = ProjectPath::new(format!("{name}/__init__.py")).expect("path");
        write(directory.path(), path.as_str(), SOURCE);
        let files = [PackageSource::new(&path, SOURCE)];
        let paths = observations(directory.path(), metadata, &files);
        assert!(
            captured_root(metadata, &files, SyntaxLimits::DEFAULT, &paths).is_none(),
            "{name}"
        );
    }
}

/// Publishes `selected` as a Python runtime library and reads its alias edges.
fn published_aliases(selected: &[(&str, &str)]) -> Vec<(String, String)> {
    let runtime = rift_protocol::read::RuntimeIdentity {
        runtime: "python".to_owned(),
        version: "3.14.7".to_owned(),
    };
    let owner = runtime.namespace().expect("exact runtime owner");
    let origin = rift_core::ContributionOrigin::new(
        Some(rift_core::SourceLocation::Stdlib {
            runtime: Some(runtime),
        }),
        rift_core::SourceKind::Authored,
    )
    .expect("original runtime origin");
    let language = rift_syntax::ShippedLanguage::Python.language();
    let paths = selected
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("original path"))
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .zip(selected)
        .map(|(path, (_, text))| PackageSource::new(path, text))
        .collect::<Vec<_>>();
    let roots = [
        crate::PackageImportRoot::runtime(owner.clone(), None).expect("selected runtime layout")
    ];
    let input = crate::ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        crate::ExactPackageLimits::new(8, 16 * 1024),
    )
    .expect("selected sources")
    .with_import_roots(&roots)
    .expect("same owner and original layout");
    let analysis = crate::PackageAnalyzer::analyze(input, 1).expect("runtime publication");
    let publication = analysis.publication();
    let prefix = "rift://symbol/python/";
    let mut aliases = publication
        .edges
        .iter()
        .filter(|edge| edge.kind.0 == rift_protocol::read::EdgeKind::Aliases.as_ref())
        .filter_map(|edge| {
            Some((
                edge.from.as_str().strip_prefix(prefix)?.to_owned(),
                edge.to.as_str().strip_prefix(prefix)?.to_owned(),
            ))
        })
        .collect::<Vec<_>>();
    aliases.sort();

    aliases
}

/// A package's re-export of its own selected submodule, `from . import sub as sub`,
/// aliases that module whether it is a file or a package, and leaves the package's
/// identity complete.
#[test]
fn reexported_selected_submodule_aliases_its_module() {
    for submodule in ["pkg/sub.py", "pkg/sub/__init__.py"] {
        let aliases = published_aliases(&[
            ("pkg/__init__.py", "from . import sub as sub\n"),
            (submodule, SOURCE),
        ]);
        assert_eq!(
            aliases,
            [("pkg#sub".to_owned(), "pkg/sub".to_owned())],
            "{submodule}"
        );
    }
}

/// A package that lists its own selected submodule in a static `__all__` after
/// `from . import sub` re-exports it as `from . import sub as sub` does: the alias
/// reaches that module whether it is a file or a package, and the package's identity
/// stays complete.
#[test]
fn listed_selected_submodule_aliases_its_module() {
    for submodule in ["pkg/sub.py", "pkg/sub/__init__.py"] {
        let aliases = published_aliases(&[
            (
                "pkg/__init__.py",
                "from . import sub\n__all__ = [\"sub\"]\n",
            ),
            (submodule, SOURCE),
        ]);
        assert_eq!(
            aliases,
            [("pkg#sub".to_owned(), "pkg/sub".to_owned())],
            "{submodule}"
        );
    }
}

/// A re-export of a submodule the selection does not hold stays unresolved.
#[test]
fn reexported_unselected_submodule_stays_unresolved() {
    let aliases = published_aliases(&[
        ("pkg/__init__.py", "from . import sub as sub\n"),
        ("pkg/other.py", SOURCE),
    ]);
    assert!(aliases.is_empty(), "{aliases:?}");
}

/// A name a module declares itself is no alias of what the module imports under it.
#[test]
fn a_declared_name_takes_no_alias_of_its_module() {
    let aliases = published_aliases(&[
        (
            "pkg/__init__.py",
            "from .core import Reader as Reader\nclass Reader:\n    pass\n",
        ),
        ("pkg/core.py", "class Reader:\n    pass\n"),
    ]);
    assert!(aliases.is_empty(), "{aliases:?}");
}

/// The nearest project above a file names its module, and only a project's `src`
/// directory is left out of it.
#[test]
fn a_local_module_starts_at_the_nearest_project() {
    let module = |projects: &[&str], path: &str| {
        local_module(&projects.iter().copied().collect(), path).map(|module| module.join("."))
    };
    for (projects, path, expected) in [
        (&[][..], "src/pkg/core.py", Some("src.pkg.core")),
        (&[""][..], "src/pkg/core.py", Some("pkg.core")),
        (&["", "lib"][..], "lib/src/pkg/core.py", Some("pkg.core")),
        (
            &["", "lib"][..],
            "library/pkg/__init__.py",
            Some("library.pkg"),
        ),
        (
            &["lib"][..],
            "library/pkg/core.py",
            Some("library.pkg.core"),
        ),
        (&["lib/inner"][..], "lib/core.py", Some("lib.core")),
        (&["lib"][..], "lib/__init__.py", None),
    ] {
        assert_eq!(module(projects, path).as_deref(), expected, "{path}");
    }
}

#[test]
fn egg_info_places_only_listed_members_of_one_distribution() {
    for prefix in ["", "src/"] {
        let paths = [
            "widget/core/util.py",
            "widget/extra.py",
            "my_widget.egg-info/top_level.txt",
            "my_widget.egg-info/SOURCES.txt",
            "other.egg-info/PKG-INFO",
        ]
        .map(|name| ProjectPath::new(format!("{prefix}{name}")).expect("path"));
        let files = [
            PackageSource::new(&paths[0], SOURCE),
            PackageSource::new(&paths[1], SOURCE),
        ];
        let listed = PackageSource::new(&paths[3], paths[0].as_str());
        let top = PackageSource::new(&paths[2], "widget\n");
        let other = PackageSource::new(&paths[4], "");
        let capture =
            |name: &str, context: &[PackageSource<'_>]| egg_info_root(name, &files, context, 1024);
        let root = capture("My-Widget", &[top, listed]).expect("recorded layout");
        assert_eq!(root.origin(), PackageImportRootOrigin::EggInfo);
        let roots = [root];
        assert_eq!(
            super::super::python_module(paths[0].as_str(), &roots),
            Some(vec![
                "widget".to_owned(),
                "core".to_owned(),
                "util".to_owned()
            ])
        );
        assert_eq!(super::super::python_module(paths[1].as_str(), &roots), None);
        assert!(capture("other", &[top, listed]).is_none());
        assert!(capture("my-widget", &[top, listed, other]).is_none());
        assert!(capture("my-widget", &[top]).is_none());
        for names in [
            "widget\nmissing",
            "bad-name",
            "widget.core",
            "widget\nwidget",
        ] {
            assert!(
                capture("my-widget", &[PackageSource::new(&paths[2], names), listed]).is_none()
            );
        }
    }
}
