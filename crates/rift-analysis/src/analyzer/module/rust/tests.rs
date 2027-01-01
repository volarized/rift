mod root_errors;

use std::collections::BTreeMap;

use rift_core::{ContributionOrigin, ProjectPath};
use rift_protocol::{
    identity::{SymbolAddress, SymbolNamespace},
    read::{PackageIdentity, SourceKind, SourceLocation},
};
use rift_syntax::{RustSyntaxProvider, SyntaxProvider, SyntaxSource};

use crate::{
    ExactPackageInput, ExactPackageLimits, ModulePlacementInput, PackageSource, RequestedSources,
};

const MANIFEST: &str = "[package]\nname='crate-root'\nversion='1.0.0'\n";

/// Rust facts parsed from `text` under the identity key of its bytes.
fn keyed_facts(
    file: PackageSource<'_>,
    limits: rift_syntax::SyntaxLimits,
) -> std::sync::Arc<rift_syntax::SyntaxFacts> {
    RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: file.path(),
                text: file.text(),
                identity: file.identity(),
            },
            limits,
        )
        .expect("parsed Rust source")
        .into_facts()
}

/// A selected source under its retained captured identity.
fn keyed<'a>(
    path: &'a ProjectPath,
    text: &'a str,
    key: &'a rift_core::FileKey,
) -> PackageSource<'a> {
    PackageSource::new(path, text).with_identity(key)
}

fn crate_owner() -> SymbolNamespace {
    SymbolNamespace::Package {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "crate-root".to_owned(),
    }
}

fn anchors(
    metadata: &[(&str, &str)],
    path: &str,
    source: &str,
) -> BTreeMap<String, rift_protocol::identity::SymbolAddress> {
    anchors_with_qualified_name(metadata, path, source, None)
}

fn anchors_with_qualified_name(
    metadata: &[(&str, &str)],
    path: &str,
    source: &str,
    qualified_name: Option<&str>,
) -> BTreeMap<String, rift_protocol::identity::SymbolAddress> {
    selected_anchors(metadata, &[(path, source)], qualified_name, false)
        .remove(path)
        .map(std::sync::Arc::unwrap_or_clone)
        .unwrap_or_default()
}

fn selected_anchors(
    metadata: &[(&str, &str)],
    selected: &[(&str, &str)],
    qualified_name: Option<&str>,
    restored_paths: bool,
) -> super::super::Anchors {
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual owner origin");
    selected_anchors_for_owner(
        metadata,
        selected,
        qualified_name,
        restored_paths,
        &owner,
        &origin,
    )
}

fn selected_anchors_for_owner(
    metadata: &[(&str, &str)],
    selected: &[(&str, &str)],
    qualified_name: Option<&str>,
    restored_paths: bool,
    owner: &rift_protocol::identity::SymbolNamespace,
    origin: &ContributionOrigin,
) -> super::super::Anchors {
    selected_anchors_for_context(
        metadata,
        selected,
        qualified_name,
        restored_paths,
        owner,
        origin,
        false,
    )
}

fn selected_anchors_for_context(
    metadata: &[(&str, &str)],
    selected: &[(&str, &str)],
    qualified_name: Option<&str>,
    restored_paths: bool,
    owner: &rift_protocol::identity::SymbolNamespace,
    origin: &ContributionOrigin,
    library: bool,
) -> super::super::Anchors {
    prepared_for_context(
        metadata,
        selected,
        qualified_name,
        restored_paths,
        owner,
        origin,
        library,
    )
    .anchors
}

fn prepared_for_context(
    metadata: &[(&str, &str)],
    selected: &[(&str, &str)],
    qualified_name: Option<&str>,
    restored_paths: bool,
    owner: &rift_protocol::identity::SymbolNamespace,
    origin: &ContributionOrigin,
    library: bool,
) -> super::super::PreparedModule {
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let paths = selected
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("selected physical path"))
        .collect::<Vec<_>>();
    let selected_keys = selected
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .zip(selected)
        .zip(&selected_keys)
        .map(|((path, (_, source)), key)| keyed(path, source, key))
        .collect::<Vec<_>>();
    let metadata_paths = metadata
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("captured metadata path"))
        .collect::<Vec<_>>();
    let metadata_keys = metadata
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let context = metadata_paths
        .iter()
        .zip(metadata)
        .zip(&metadata_keys)
        .map(|((path, (_, text)), key)| keyed(path, text, key))
        .collect::<Vec<_>>();
    let files_max = u32::try_from(selected.len().max(20) + 1).expect("selected file count");
    let limits = ExactPackageLimits::new(files_max, 16 * 1024 * 1024);
    let input = match owner {
        SymbolNamespace::Local
        | SymbolNamespace::NamedLocal { .. }
        | SymbolNamespace::ProfileLocal { .. } => {
            ModulePlacementInput::project(owner, &language, &files, &context, &[], limits)
                .expect("bounded project context")
        }
        _ => {
            let input = ExactPackageInput::new(owner, &language, origin, &files, limits)
                .expect("bounded input")
                .with_framework_context(&context, &[])
                .expect("captured Cargo metadata");
            let input = if library {
                selected_library(&input, owner, &context, &files)
            } else {
                input
            };
            input.module_placement_input()
        }
    };
    let facts = files
        .iter()
        .map(|file| context_facts(*file, input.syntax(), qualified_name, restored_paths))
        .collect::<Vec<_>>();
    let admitted = files
        .iter()
        .zip(&facts)
        .map(|(file, syntax)| super::super::SelectedFile {
            path: file.path(),
            source: file.text(),
            syntax,
            identity: file.identity().expect("captured fixture").clone(),
        })
        .collect::<Vec<_>>();
    let units = paths
        .iter()
        .map(|path| physical_unit(owner, path))
        .collect::<Vec<_>>();
    assert_original_sources(&input, selected, &units);
    super::prepare(&input, &admitted)
}

fn context_facts(
    file: PackageSource<'_>,
    limits: rift_syntax::SyntaxLimits,
    qualified_name: Option<&str>,
    restored_paths: bool,
) -> rift_syntax::SyntaxFacts {
    let source = file.text();
    let facts = keyed_facts(file, limits);
    if qualified_name.is_none() && !restored_paths {
        return (*facts).clone();
    }
    let mut symbols = facts.symbols().to_vec();
    if let Some(qualified_name) = qualified_name {
        symbols[0].qualified_name = qualified_name.to_owned();
    }
    if restored_paths {
        for symbol in &mut symbols {
            symbol.module_path = None;
        }
    }
    rift_syntax::SyntaxFacts::from_parts(
        source,
        limits,
        rift_syntax::SyntaxFactsParts {
            origin: facts.origin(),
            places: facts.places().clone(),
            language: facts.language().clone(),
            symbols,
            left_out_symbols: facts.left_out_symbols().to_vec(),
            has_errors: facts.has_errors(),
            variance_errors_only: facts.variance_errors_only(),
            left_out_declarations: 0,
            markdown_facts: None,
            export_bindings: None,
            macro_invocations: facts.macro_invocations().map(<[_]>::to_vec),
            scope: facts.scope().map(<[_]>::to_vec),
            static_facts: facts.static_facts().cloned(),
            source_identity: facts.source_identity().expect("captured fixture").clone(),
        },
    )
    .expect("checked captured syntax facts")
}

fn selected_library<'input>(
    input: &ExactPackageInput<'input>,
    owner: &SymbolNamespace,
    context: &[PackageSource<'input>],
    files: &[PackageSource<'input>],
) -> ExactPackageInput<'input> {
    let manifest = *context
        .iter()
        .find(|file| file.path().as_str() == "Cargo.toml")
        .expect("original selected manifest");
    let root = *files
        .iter()
        .find(|file| file.path().as_str() == "src/lib.rs")
        .expect("original selected library root");
    (*input)
        .with_library(owner, manifest, root)
        .expect("explicit selected library acquisition")
}

fn assert_original_sources(
    input: &ModulePlacementInput<'_>,
    selected: &[(&str, &str)],
    units: &[rift_core::SourceUnitId],
) {
    for ((file, (path, source)), unit) in input.files().iter().zip(selected).zip(units) {
        assert_eq!(file.path().as_str(), *path);
        assert_eq!(file.text(), *source);
        assert_eq!(
            physical_unit(
                input.namespace(),
                &ProjectPath::new(*path).expect("unchanged physical path")
            ),
            *unit
        );
    }
}

fn physical_unit(
    owner: &rift_protocol::identity::SymbolNamespace,
    path: &ProjectPath,
) -> rift_core::SourceUnitId {
    match owner {
        rift_protocol::identity::SymbolNamespace::Local
        | rift_protocol::identity::SymbolNamespace::NamedLocal { .. }
        | rift_protocol::identity::SymbolNamespace::ProfileLocal { .. } => {
            rift_syntax::source_unit_for_path(path).expect("physical project unit")
        }
        _ => rift_core::SourceUnitId::for_owner(owner.clone(), path.as_str())
            .expect("physical released unit"),
    }
}

#[test]
fn captured_cargo_library_root_and_inline_members_have_logical_namespace() {
    let found = anchors(
        &[("Cargo.toml", MANIFEST)],
        "src/lib.rs",
        "pub fn start() {}\npub mod inner { pub struct Runner; impl Runner { pub fn run(&self) {} } }",
    );
    assert_eq!(
        found["start"].as_str(),
        "rift://symbol/rust/crate_root#start"
    );
    assert_eq!(
        found["inner::Runner::run"].as_str(),
        "rift://symbol/rust/crate_root/inner#Runner/run"
    );
    assert!(
        !found
            .values()
            .any(|identity| identity.as_str().contains("src/lib.rs"))
    );
}

#[test]
fn unicode_source_names_keep_distinct_identities_and_original_ranges() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::unicode_source_names_keep_distinct_identities_and_original_ranges"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let source = "pub fn café() {}\npub fn cafè() {}\npub mod marché { pub fn début() {} }\npub fn r#café() {}\npub fn cafe\u{301}() {}";
    let found = anchors(&[("Cargo.toml", MANIFEST)], "src/lib.rs", source);
    assert_eq!(found.len(), 6);
    assert_ne!(found["café"], found["cafè"]);
    assert_eq!(found["café"], found["r#café"]);
    assert_eq!(found["café"], found["cafe\u{301}"]);
    for (name, expected) in [
        ("café", vec!["crate_root", "café"]),
        ("cafè", vec!["crate_root", "cafè"]),
        ("marché", vec!["crate_root", "marché"]),
        ("marché::début", vec!["crate_root", "marché", "début"]),
        ("r#café", vec!["crate_root", "café"]),
        ("cafe\u{301}", vec!["crate_root", "café"]),
    ] {
        let identity =
            SymbolAddress::parse(found[name].as_str()).expect("canonical Unicode identity");
        assert_eq!(identity.qualified_path(), expected);
    }
    let path = ProjectPath::new("src/lib.rs").expect("original path");
    let facts = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: source,
                identity: Some(&fixture_file_key_1),
            },
            ExactPackageLimits::new(20, 16 * 1024 * 1024).syntax(),
        )
        .expect("parsed Unicode identifiers")
        .into_facts();
    assert!(!facts.has_errors());
    for (name, declaration) in [
        ("café", "pub fn café() {}"),
        ("cafè", "pub fn cafè() {}"),
        ("marché::début", "pub fn début() {}"),
        ("r#café", "pub fn r#café() {}"),
        ("cafe\u{301}", "pub fn cafe\u{301}() {}"),
    ] {
        let symbol = facts
            .symbols()
            .iter()
            .find(|symbol| symbol.qualified_name == name)
            .expect("original declaration");
        let start = source.find(declaration).expect("original source bytes");
        let range_start = usize::try_from(symbol.item_range.start).expect("bounded source range");
        let range_end = usize::try_from(symbol.item_range.end).expect("bounded source range");
        assert_eq!(range_start, start);
        assert_eq!(range_end, start + declaration.len());
        assert_eq!(source.get(range_start..range_end), Some(declaration));
    }
}

#[test]
fn invalid_source_identifiers_and_unicode_crate_names_stay_unresolved() {
    for source in [
        "pub fn 1café() {}",
        "pub fn café-() {}",
        "pub fn ca\u{200c}fé() {}",
        "pub fn ca\u{200d}fé() {}",
        "pub fn r#self() {}",
        "pub fn r#Self() {}",
        "pub fn r#super() {}",
        "pub fn r#crate() {}",
        "pub fn r#_() {}",
    ] {
        assert!(
            anchors(&[("Cargo.toml", MANIFEST)], "src/lib.rs", source).is_empty(),
            "{source:?}"
        );
    }
    let manifest = format!("{MANIFEST}[lib]\nname='café'\n");
    assert!(
        anchors(
            &[("Cargo.toml", &manifest)],
            "src/lib.rs",
            "pub fn valid() {}"
        )
        .is_empty()
    );
}

#[test]
fn explicit_library_name_and_path_replace_physical_layout() {
    let found = anchors(
        &[(
            "nested/Cargo.toml",
            "[package]\nname='crate-root'\nversion='1.0.0'\nautolib=false\n[lib]\nname='actual_library'\npath='source/entry.rs'\n",
        )],
        "nested/source/entry.rs",
        "pub struct Runner;",
    );
    assert_eq!(
        found["Runner"].as_str(),
        "rift://symbol/rust/actual_library#Runner"
    );
}

#[test]
fn repeated_declarations_share_one_identity() {
    let source = "pub fn repeat() {}\npub fn repeat() {}";
    let found = anchors(&[("Cargo.toml", MANIFEST)], "src/lib.rs", source);
    let expected = "rift://symbol/rust/crate_root#repeat";
    assert_eq!(found.len(), 1, "both declarations spell one qualified name");
    assert_eq!(found["repeat"].as_str(), expected);
}

#[test]
fn qualified_name_differing_from_its_declared_path_stays_unresolved() {
    assert!(
        anchors_with_qualified_name(
            &[("Cargo.toml", MANIFEST)],
            "src/lib.rs",
            "pub fn repeat() {}",
            Some("other::repeat"),
        )
        .is_empty()
    );
}

#[test]
fn absent_malformed_wrong_owner_and_disabled_library_metadata_stay_unresolved() {
    for metadata in [
        vec![],
        vec![("Cargo.toml", "not a Cargo manifest")],
        vec![("Cargo.toml", "[package]\nname='other'\nversion='1.0.0'\n")],
        vec![(
            "Cargo.toml",
            "[package]\nname='crate-root'\nversion='2.0.0'\n",
        )],
        vec![(
            "Cargo.toml",
            "[package]\nname='crate-root'\nversion='1.0.0'\nautolib=false\n",
        )],
        vec![(
            "Cargo.toml",
            "[package]\nname='crate-root'\nversion.workspace=true\n",
        )],
    ] {
        assert!(anchors(&metadata, "src/lib.rs", "pub struct Runner;").is_empty());
    }
}

#[test]
fn external_module_file_is_unresolved_without_selected_module_graph() {
    assert!(
        anchors(
            &[("Cargo.toml", MANIFEST)],
            "src/task.rs",
            "pub struct Runner;"
        )
        .is_empty()
    );
}

#[test]
fn competing_library_roots_stay_unresolved() {
    let outer = "[package]\nname='crate-root'\nversion='1.0.0'\n[lib]\npath='nested/src/lib.rs'\n";
    assert!(
        anchors(
            &[("Cargo.toml", outer), ("nested/Cargo.toml", MANIFEST)],
            "nested/src/lib.rs",
            "pub struct Runner;"
        )
        .is_empty()
    );
}

// Issue #1049: `.` names the folder it stands in, as Cargo reads a target path.
#[test]
fn current_folder_segments_keep_the_target_path() {
    for path in ["./src/lib.rs", "src/./lib.rs", "././src/lib.rs"] {
        let manifest = format!("{MANIFEST}[lib]\npath='{path}'\n");
        let found = anchors(
            &[("Cargo.toml", &manifest)],
            "src/lib.rs",
            "pub struct Runner;",
        );
        assert_eq!(
            found["Runner"].as_str(),
            "rift://symbol/rust/crate_root#Runner",
            "{path}"
        );
        let found = anchors(
            &[("nested/Cargo.toml", &manifest)],
            "nested/src/lib.rs",
            "pub struct Runner;",
        );
        assert!(found.contains_key("Runner"), "{path}");
        let found = project_anchors(
            &rift_protocol::identity::SymbolNamespace::Local,
            &[("Cargo.toml", &manifest)],
            &[("src/lib.rs", "pub struct Root;")],
        );
        assert_eq!(
            found["src/lib.rs"]["Root"].as_str(),
            "rift://symbol/rust/crate_root#Root",
            "{path}"
        );
    }
}

#[test]
fn unsafe_library_paths_and_unsupported_crate_names_stay_unresolved() {
    for field in [
        "path='../lib.rs'",
        "path='./../lib.rs'",
        "path='src/./../src/lib.rs'",
        "path='/lib.rs'",
        "path='/./src/lib.rs'",
        "path='.//src/lib.rs'",
        "path='.'",
        "path='./'",
        "path=''",
        "name='wrong.name'",
        "name='4-wrong'",
        "name='wrong-nam\u{e9}'",
        "name=''",
        "name='4wrong'",
    ] {
        let manifest = format!("{MANIFEST}[lib]\n{field}\n");
        assert!(
            anchors(
                &[("Cargo.toml", &manifest)],
                "src/lib.rs",
                "pub struct Runner;"
            )
            .is_empty()
        );
    }
}

// Issue #1037: manifests published before RFC 940 spell a library name with a hyphen.
#[test]
fn hyphenated_library_names_form_crate_names() {
    let manifest = format!("{MANIFEST}[lib]\nname='actual-library-name'\n");
    let root = "pub mod a; pub struct Runner;";
    let found = selected_anchors(
        &[("Cargo.toml", &manifest)],
        &[("src/lib.rs", root), ("src/a.rs", "pub struct Sender;")],
        None,
        false,
    );
    assert_eq!(
        found["src/lib.rs"]["Runner"].as_str(),
        "rift://symbol/rust/actual_library_name#Runner"
    );
    assert_eq!(
        found["src/a.rs"]["Sender"].as_str(),
        "rift://symbol/rust/actual_library_name/a#Sender"
    );
    let selected = [("src/lib.rs", "pub struct Root;")];
    let local = project_anchors(
        &rift_protocol::identity::SymbolNamespace::Local,
        &[("Cargo.toml", &manifest)],
        &selected,
    );
    assert_eq!(
        local["src/lib.rs"]["Root"].as_str(),
        "rift://symbol/rust/actual_library_name#Root"
    );
    let runtime = runtime_anchors(&[("Cargo.toml", &manifest)], &selected);
    assert_eq!(
        runtime["src/lib.rs"]["Root"].as_str(),
        "rift://symbol/rust/actual_library_name#Root"
    );
}

#[test]
fn library_names_equal_as_crate_names_compete() {
    let hyphenated = "[package]\nname='first'\nversion='1.0.0'\n[lib]\nname='shared-name'\n";
    for other in [
        "[package]\nname='second'\nversion='1.0.0'\n[lib]\nname='shared_name'\n",
        "[package]\nname='shared-name'\nversion='1.0.0'\n",
    ] {
        let found = project_anchors(
            &rift_protocol::identity::SymbolNamespace::Local,
            &[("a/Cargo.toml", hyphenated), ("b/Cargo.toml", other)],
            &[
                ("a/src/lib.rs", "pub struct Root;"),
                ("b/src/lib.rs", "pub struct Root;"),
            ],
        );
        assert!(found.is_empty(), "{other}");
    }
}

#[test]
fn parser_errors_do_not_establish_library_declarations() {
    assert!(anchors(&[("Cargo.toml", MANIFEST)], "src/lib.rs", "pub fn broken(").is_empty());
}

#[test]
fn helper_uses_exact_package_owner_without_runtime_or_registry_defaults() {
    let found = anchors(
        &[("Cargo.toml", MANIFEST)],
        "src/lib.rs",
        "pub struct Runner;",
    );

    SymbolAddress::parse(found["Runner"].as_str()).expect("canonical logical identity");
}

#[test]
fn declared_sibling_modules_keep_distinct_logical_paths() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod a; mod b;"),
            ("src/a.rs", "pub struct Sender;"),
            ("src/b.rs", "pub struct Sender;"),
        ],
        None,
        false,
    );
    assert_eq!(
        found["src/a.rs"]["Sender"].as_str(),
        "rift://symbol/rust/crate_root/a#Sender"
    );
    assert_eq!(
        found["src/b.rs"]["Sender"].as_str(),
        "rift://symbol/rust/crate_root/b#Sender"
    );
    assert_ne!(found["src/a.rs"]["Sender"], found["src/b.rs"]["Sender"]);
}

#[test]
fn declared_default_modules_follow_file_and_inline_directories() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod a; mod outer { mod leaf; }"),
            ("src/a.rs", "mod b; pub struct First;"),
            ("src/a/b/mod.rs", "mod c; pub struct Second;"),
            ("src/a/b/c.rs", "pub struct Third;"),
            ("src/outer/leaf.rs", "pub fn run() {}"),
        ],
        None,
        false,
    );
    assert_eq!(
        found["src/a/b/c.rs"]["Third"].as_str(),
        "rift://symbol/rust/crate_root/a/b/c#Third"
    );
    assert_eq!(
        found["src/outer/leaf.rs"]["run"].as_str(),
        "rift://symbol/rust/crate_root/outer/leaf#run"
    );
}

#[test]
fn documented_modules_keep_default_external_and_inline_graph() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "/// External module.\nmod a;\n/// Inline module.\nmod outer {\n    /// Nested module.\n    mod leaf;\n}\n",
            ),
            ("src/a.rs", "pub struct Sender;"),
            ("src/outer/leaf.rs", "pub fn run() {}"),
        ],
        None,
        false,
    );
    assert_eq!(
        found["src/a.rs"]["Sender"].as_str(),
        "rift://symbol/rust/crate_root/a#Sender"
    );
    assert_eq!(
        found["src/outer/leaf.rs"]["run"].as_str(),
        "rift://symbol/rust/crate_root/outer/leaf#run"
    );
}

#[test]
fn default_module_paths_use_logical_names_and_keep_external_ascii_rules() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "mod r#type; mod marché { mod leaf; } mod café;",
            ),
            ("src/type.rs", "pub fn first() {}"),
            ("src/marché/leaf.rs", "pub fn next() {}"),
            ("src/café.rs", "pub fn refused() {}"),
        ],
        None,
        false,
    );
    for (path, name, expected) in [
        ("src/type.rs", "first", vec!["crate_root", "type", "first"]),
        (
            "src/marché/leaf.rs",
            "next",
            vec!["crate_root", "marché", "leaf", "next"],
        ),
    ] {
        let identity =
            SymbolAddress::parse(found[path][name].as_str()).expect("canonical module identity");
        assert_eq!(identity.qualified_path(), expected);
    }
    assert!(!found.contains_key("src/café.rs"));
}

#[test]
fn ambiguous_default_module_files_remain_unresolved() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod a; pub struct Root;"),
            ("src/a.rs", "pub struct Sender;"),
            ("src/a/mod.rs", "pub struct Sender;"),
        ],
        None,
        false,
    );
    assert!(found["src/lib.rs"].contains_key("Root"));
    assert!(!found.contains_key("src/a.rs"));
    assert!(!found.contains_key("src/a/mod.rs"));
}

#[test]
fn uncaptured_and_unlinked_module_files_do_not_supply_namespaces() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod absent; pub struct Root;"),
            ("src/unlinked.rs", "pub struct Sender;"),
        ],
        None,
        false,
    );
    assert!(found["src/lib.rs"].contains_key("Root"));
    assert!(!found.contains_key("src/unlinked.rs"));
}

#[test]
fn path_attributes_and_unknown_inline_attributes_refuse_default_file_mapping() {
    let supported = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "#[path = \"a.rs\"] mod a;"),
            ("src/a.rs", "pub struct Sender;"),
            ("src/outer/a.rs", "pub struct Sender;"),
        ],
        None,
        false,
    );
    let identity = SymbolAddress::parse(supported["src/a.rs"]["Sender"].as_str())
        .expect("original explicitly selected module");
    assert_eq!(identity.qualified_path(), vec!["crate_root", "a", "Sender"]);
    assert!(!supported.contains_key("src/outer/a.rs"));
    for root in [
        "#[path = \"missing.rs\"] mod a;",
        "#[cfg_attr(feature = \"other\", path = \"a.rs\")] mod a;",
        "#[custom] mod outer { mod a; }",
        "mod outer { #![path = \"custom\"] mod a; }",
        "mod outer { #![cfg_attr(feature = \"other\", path = \"custom\")] mod a; }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", root),
                ("src/a.rs", "pub struct Sender;"),
                ("src/outer/a.rs", "pub struct Sender;"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/a.rs"), "{root}");
        assert!(!found.contains_key("src/outer/a.rs"), "{root}");
    }
}

#[test]
fn restored_module_facts_without_path_state_remain_unresolved() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod a; pub struct Root;"),
            ("src/a.rs", "pub struct Sender;"),
        ],
        None,
        true,
    );
    assert!(found["src/lib.rs"].contains_key("Root"));
    assert!(!found.contains_key("src/a.rs"));
}

#[test]
fn a_library_root_that_declares_itself_keeps_its_own_items() {
    // rustc refuses `mod lib;` as a circular module and reads the other items.
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[("src/lib.rs", "mod lib; pub struct Root;")],
        None,
        false,
    );
    assert!(found["src/lib.rs"].contains_key("Root"));
}

#[test]
fn captured_long_library_name_preserves_declarations() {
    let metadata = format!("{MANIFEST}\n[lib]\nname = '{}'\n", "x".repeat(8_192));
    let found = selected_anchors(
        &[("Cargo.toml", &metadata)],
        &[
            ("src/lib.rs", "mod a; pub struct Root;"),
            ("src/a.rs", "pub struct Sender;"),
        ],
        None,
        false,
    );
    assert!(found["src/lib.rs"].contains_key("Root"));
    assert!(found["src/a.rs"].contains_key("Sender"));
}

fn runtime_anchors(metadata: &[(&str, &str)], selected: &[(&str, &str)]) -> super::super::Anchors {
    let owner = rift_protocol::identity::SymbolNamespace::Runtime {
        runtime: "rust".into(),
    };
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Stdlib {
            runtime: Some(rift_protocol::read::RuntimeIdentity {
                runtime: "rust".into(),
                version: "1.98.1".into(),
            }),
        }),
        SourceKind::Authored,
    )
    .expect("verified runtime origin");
    selected_anchors_for_owner(metadata, selected, None, false, &owner, &origin)
}

fn project_anchors(
    owner: &rift_protocol::identity::SymbolNamespace,
    metadata: &[(&str, &str)],
    selected: &[(&str, &str)],
) -> super::super::Anchors {
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("selected project origin");
    selected_anchors_for_owner(metadata, selected, None, false, owner, &origin)
}

#[test]
fn local_cargo_root_and_modules_keep_local_owner() {
    let found = project_anchors(
        &rift_protocol::identity::SymbolNamespace::Local,
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod a; pub struct Root;"),
            ("src/a.rs", "pub struct Sender;"),
        ],
    );
    assert_eq!(
        found["src/lib.rs"]["Root"].as_str(),
        "rift://symbol/rust/crate_root#Root"
    );
    assert_eq!(
        found["src/a.rs"]["Sender"].as_str(),
        "rift://symbol/rust/crate_root/a#Sender"
    );
    assert_eq!(found.len(), 2);
}

#[test]
fn named_project_keeps_registered_owner_and_captured_crate_target() {
    let owner = rift_protocol::identity::SymbolNamespace::NamedLocal {
        name: "extra".into(),
    };
    let found = project_anchors(
        &owner,
        &[(
            "Cargo.toml",
            "[package]\nname='beacon'\nversion.workspace=true\n[lib]\nname='compass'\npath='root.rs'\n",
        )],
        &[("root.rs", "pub struct Root;")],
    );
    assert_eq!(
        found["root.rs"]["Root"].as_str(),
        "rift://symbol/rust/compass#Root"
    );
    assert_eq!(found.len(), 1);
}

#[test]
fn local_workspace_without_captured_library_target_stays_unresolved() {
    assert!(
        project_anchors(
            &rift_protocol::identity::SymbolNamespace::Local,
            &[("Cargo.toml", "[workspace]\nmembers=['beacon']\n")],
            &[("src/lib.rs", "pub struct Root;")],
        )
        .is_empty()
    );
}

#[test]
fn named_project_refuses_competing_captured_crate_roots() {
    let owner = rift_protocol::identity::SymbolNamespace::NamedLocal {
        name: "extra".into(),
    };
    assert!(
        project_anchors(
            &owner,
            &[("a/Cargo.toml", MANIFEST), ("b/Cargo.toml", MANIFEST)],
            &[
                ("a/src/lib.rs", "pub struct Root;"),
                ("b/src/lib.rs", "pub struct Root;")
            ],
        )
        .is_empty()
    );
}

#[test]
fn runtime_cargo_roots_keep_acquisition_version_and_distinct_crates() {
    let found = runtime_anchors(
        &[
            (
                "core/Cargo.toml",
                "[package]\nname='core'\nversion='0.0.0'\n[lib]\ntest=false\n",
            ),
            (
                "alloc/Cargo.toml",
                "[package]\nname='alloc'\nversion='0.0.0'\n[lib]\ntest=false\n",
            ),
            (
                "std/Cargo.toml",
                "[package]\nname='std'\nversion='0.0.0'\n[lib]\ncrate-type=['dylib','rlib']\n",
            ),
        ],
        &[
            ("core/src/lib.rs", "mod option; pub struct Root;"),
            ("core/src/option.rs", "pub enum Option { None }"),
            ("alloc/src/lib.rs", "pub struct Root;"),
            ("std/src/lib.rs", "pub mod io { pub fn read() {} }"),
        ],
    );
    assert_eq!(
        found["core/src/lib.rs"]["Root"].as_str(),
        "rift://symbol/rust/core#Root"
    );
    assert_eq!(
        found["core/src/option.rs"]["Option"].as_str(),
        "rift://symbol/rust/core/option#Option"
    );
    assert_eq!(
        found["alloc/src/lib.rs"]["Root"].as_str(),
        "rift://symbol/rust/alloc#Root"
    );
    assert_eq!(
        found["std/src/lib.rs"]["io::read"].as_str(),
        "rift://symbol/rust/std/io#read"
    );
    assert_eq!(found.len(), 4);
}

#[test]
fn runtime_workspace_and_tools_require_selected_library_targets() {
    let found = runtime_anchors(
        &[
            ("Cargo.toml", "[workspace]\nmembers=['core','tool']"),
            ("core/Cargo.toml", "[package]\nname='core'\nversion='0.0.0'"),
            ("tool/Cargo.toml", "[package]\nname='tool'\nversion='0.1.0'"),
            (
                "disabled/Cargo.toml",
                "[package]\nname='disabled'\nversion='0.1.0'\nautolib=false",
            ),
        ],
        &[
            ("core/src/lib.rs", "pub struct Root;"),
            ("tool/src/main.rs", "fn main() {}"),
            ("disabled/src/lib.rs", "pub struct Unproved;"),
        ],
    );
    assert_eq!(found.len(), 1);
    assert!(found.contains_key("core/src/lib.rs"));
}

#[test]
fn runtime_duplicate_names_and_unsupported_paths_remain_unresolved() {
    let found = runtime_anchors(
        &[
            ("core/Cargo.toml", "[package]\nname='core'\nversion='0.0.0'"),
            (
                "first/Cargo.toml",
                "[package]\nname='compiler_builtins'\nversion='0.1.160'",
            ),
            (
                "second/Cargo.toml",
                "[package]\nname='compiler_builtins'\nversion='0.1.160'\n[lib]\npath='../first/src/lib.rs'",
            ),
            (
                "escape/Cargo.toml",
                "[package]\nname='escape'\nversion='0.0.0'\n[lib]\npath='../core/src/lib.rs'",
            ),
        ],
        &[
            ("core/src/lib.rs", "pub struct Root;"),
            ("first/src/lib.rs", "pub fn intrinsic() {}"),
            ("second/src/lib.rs", "pub fn intrinsic() {}"),
            ("escape/src/lib.rs", "pub struct Unproved;"),
        ],
    );
    assert_eq!(found.len(), 1);
    assert!(found.contains_key("core/src/lib.rs"));
}

#[test]
fn runtime_explicit_target_and_inherited_package_version_keep_runtime_owner() {
    let found = runtime_anchors(
        &[(
            "wrapper/Cargo.toml",
            "[package]\nname='rustc-std-workspace-core'\nversion={workspace=true}\n[lib]\npath='lib.rs'\nname='actual_core'",
        )],
        &[("wrapper/lib.rs", "pub struct Root;")],
    );
    assert_eq!(
        found["wrapper/lib.rs"]["Root"].as_str(),
        "rift://symbol/rust/actual_core#Root"
    );
}

#[test]
fn transparent_item_macros_use_captured_ordered_imports_for_module_roots() {
    let definition = "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] #[cfg_attr(docsrs, doc(cfg(feature = \"rt\")))] $item )* } }";
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "#[macro_use]\n#[doc(hidden)]\nmod macros;\ncfg_rt! { pub mod runtime; }\npub fn neighbor() {}",
            ),
            ("src/macros/mod.rs", "#[macro_use]\nmod cfg;"),
            ("src/macros/cfg.rs", definition),
            ("src/runtime/mod.rs", "mod builder; pub fn start() {}"),
            ("src/runtime/builder.rs", "pub struct Builder;"),
        ],
        None,
        false,
    );
    for (path, name, expected) in [
        (
            "src/runtime/mod.rs",
            "start",
            vec!["crate_root", "runtime", "start"],
        ),
        (
            "src/runtime/builder.rs",
            "Builder",
            vec!["crate_root", "runtime", "builder", "Builder"],
        ),
    ] {
        let identity =
            SymbolAddress::parse(found[path][name].as_str()).expect("captured module identity");
        assert_eq!(identity.qualified_path(), expected);
    }
    assert!(found["src/lib.rs"].contains_key("neighbor"));
}

#[test]
fn transparent_item_macros_refuse_shadowing_unknown_order_and_changed_items() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    for root in [
        "cfg_rt! { pub mod runtime; }\n#[macro_use] mod macros;",
        "mod macros; cfg_rt! { pub mod runtime; }",
        "#[macro_use] mod macros; macro_rules! cfg_rt { () => {}; } cfg_rt! { pub mod runtime; }",
        "#[macro_use] mod macros; cfg_rt! { #[path = \"renamed.rs\"] pub mod runtime; pub fn mixed() {} }",
        "#[macro_use] mod macros; cfg_rt! { other! { pub mod runtime; } }",
        "#[macro_use] mod macros; macros::cfg_rt! { pub mod runtime; }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", root),
                ("src/macros.rs", definition),
                ("src/runtime.rs", "pub fn refused() {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/runtime.rs"), "{root}");
    }
    for changed in [
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* }; () => {}; }",
        "macro_rules! cfg_rt { ($($item:item)*) => { pub mod runtime; } }",
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[path = \"runtime.rs\"] $item )* } }",
        "#[cfg(feature = \"rt\")] macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                (
                    "src/lib.rs",
                    "#[macro_use] mod macros; cfg_rt! { pub mod runtime; }",
                ),
                ("src/macros.rs", changed),
                ("src/runtime.rs", "pub fn refused() {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/runtime.rs"), "{changed}");
    }
}

/// The library file that reads `runtime` through a macro from the modules below `next`, and
/// `levels` files below each other, each with the items `items` gives for its level.
fn nested_macro_modules(levels: usize, items: impl Fn(usize) -> String) -> Vec<(String, String)> {
    let root = "#[macro_use] mod next;\ncfg_rt! { pub mod runtime; }\n";
    let mut files = vec![
        ("src/lib.rs".to_owned(), root.to_owned()),
        (
            "src/runtime.rs".to_owned(),
            "pub fn start() {}\n".to_owned(),
        ),
    ];
    let nested =
        (0..levels).map(|level| (format!("src{}.rs", "/next".repeat(level + 1)), items(level)));
    files.extend(nested);
    files
}

fn finds_runtime(files: &[(String, String)]) -> bool {
    let files = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()));
    let files = files.collect::<Vec<_>>();
    let found = selected_anchors(&[("Cargo.toml", MANIFEST)], &files, None, false);
    found.contains_key("src/runtime.rs")
}

const CFG_RT: &str =
    "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }\n";

/// Reading a level twice for each time the one above it is read would take 2^40 readings.
#[test]
fn macros_come_up_through_many_levels_of_modules() {
    for levels in [1, 2, 3, 40] {
        let last = levels - 1;
        let chain = nested_macro_modules(levels, |level| {
            if level == last {
                CFG_RT.to_owned()
            } else {
                "#[macro_use] mod next;\n".to_owned()
            }
        });
        assert!(finds_runtime(&chain), "{levels} levels");
        // The first file below the root gives the name another meaning, after its modules.
        let mut shadowed = chain;
        shadowed[2]
            .1
            .push_str("macro_rules! cfg_rt { () => {}; }\n");
        assert!(!finds_runtime(&shadowed), "{levels} levels, shadowed");
    }
}

/// Each level imports macros from several modules, and defines one between them, so each
/// module is read under another scope than the one beside it.
#[test]
fn macros_come_up_through_many_levels_of_several_modules() {
    const LEVELS: usize = 40;
    let mut files = nested_macro_modules(LEVELS, |level| {
        let next = if level + 1 == LEVELS {
            CFG_RT
        } else {
            "#[macro_use] mod next;\n"
        };
        format!(
            "#[macro_use] mod first;\nmacro_rules! own{level} {{ () => {{}}; }}\n{next}\
             #[macro_use] mod last;\n"
        )
    });
    for level in 0..LEVELS {
        let folder = format!("src{}", "/next".repeat(level + 1));
        for name in ["first", "last"] {
            let text = format!("macro_rules! {name}{level} {{ () => {{}}; }}\n");
            files.push((format!("{folder}/{name}.rs"), text));
        }
    }
    assert!(finds_runtime(&files));
}

/// No valid file names one module twice. Here each level does, with a definition between, so
/// the number of scopes a file could be read under doubles with each level. The macros of
/// such modules stay unproved.
#[test]
fn macros_of_a_module_named_twice_on_many_levels_stay_unproved() {
    const LEVELS: usize = 40;
    let files = nested_macro_modules(LEVELS, |level| {
        if level + 1 == LEVELS {
            return CFG_RT.to_owned();
        }
        format!(
            "#[macro_use] mod next;\nmacro_rules! own{level} {{ () => {{}}; }}\n\
             #[macro_use] mod next;\n"
        )
    });
    assert!(!finds_runtime(&files));
}

#[test]
fn transparent_item_macros_keep_direct_modules_in_mixed_item_bodies() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "#[macro_use] mod macros; cfg_rt! { pub mod runtime; } cfg_rt! { pub mod task; }",
            ),
            ("src/macros.rs", definition),
            (
                "src/runtime/mod.rs",
                "cfg_rt! { pub use builder::Builder; mod builder; }",
            ),
            ("src/runtime/builder.rs", "pub struct Builder;"),
            (
                "src/task/mod.rs",
                "cfg_rt! { pub use crate::runtime::{Builder}; mod spawn; pub use spawn::spawn; unknown! { mod hidden; } }",
            ),
            ("src/task/spawn.rs", "pub fn spawn() {}"),
            ("src/task/hidden.rs", "pub fn refused() {}"),
        ],
        None,
        false,
    );
    for (path, name, expected) in [
        (
            "src/runtime/builder.rs",
            "Builder",
            vec!["crate_root", "runtime", "builder", "Builder"],
        ),
        (
            "src/task/spawn.rs",
            "spawn",
            vec!["crate_root", "task", "spawn", "spawn"],
        ),
    ] {
        let identity = SymbolAddress::parse(found[path][name].as_str())
            .expect("captured direct module identity");
        assert_eq!(identity.qualified_path(), expected);
    }
    assert!(!found.contains_key("src/task/hidden.rs"));
}

#[test]
fn transparent_item_macros_accept_forwarding_to_earlier_definitions() {
    let definitions = "macro_rules! cfg_process { ($($item:item)*) => { $( #[cfg(feature = \"process\")] $item )* } }\nmacro_rules! cfg_process_driver { ($($item:item)*) => { #[cfg(unix)] #[cfg(not(loom))] cfg_process! { $($item)* } } }";
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "#[macro_use] mod macros; cfg_process_driver! { pub mod runtime; }",
            ),
            ("src/macros.rs", definitions),
            ("src/runtime.rs", "pub struct Runtime;"),
        ],
        None,
        false,
    );
    let identity = SymbolAddress::parse(found["src/runtime.rs"]["Runtime"].as_str())
        .expect("captured forwarding module identity");
    assert_eq!(
        identity.qualified_path(),
        ["crate_root", "runtime", "Runtime"]
    );
}

#[test]
fn transparent_item_macros_refuse_unproved_forwarding_and_changed_items() {
    let target = "macro_rules! cfg_process { ($($item:item)*) => { $( #[cfg(feature = \"process\")] $item )* } }";
    for definitions in [
        "macro_rules! forward { ($($item:item)*) => { #[cfg(unix)] unknown! { $($item)* } } }"
            .to_owned(),
        format!(
            "macro_rules! forward {{ ($($item:item)*) => {{ #[cfg(unix)] cfg_process! {{ $($item)* }} }} }} {target}"
        ),
        "macro_rules! forward { ($($item:item)*) => { #[cfg(unix)] forward! { $($item)* } } }"
            .to_owned(),
        format!(
            "{target} macro_rules! cfg_process {{ () => {{}}; }} macro_rules! forward {{ ($($item:item)*) => {{ #[cfg(unix)] cfg_process! {{ $($item)* }} }} }}"
        ),
        format!(
            "{target} macro_rules! forward {{ ($($item:item)*) => {{ #[cfg(unix)] cfg_process! {{ pub mod runtime; }} }} }}"
        ),
        format!(
            "{target} macro_rules! forward {{ ($($item:item)*) => {{ #[path = \"runtime.rs\"] cfg_process! {{ $($item)* }} }} }}"
        ),
        format!(
            "{target} macro_rules! forward {{ ($($item:item)*) => {{ #[cfg(unix)] cfg_process! {{ $($item)* }} }}; () => {{}}; }}"
        ),
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                (
                    "src/lib.rs",
                    "#[macro_use] mod macros; forward! { pub mod runtime; }",
                ),
                ("src/macros.rs", &definitions),
                ("src/runtime.rs", "pub struct Runtime;"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/runtime.rs"), "{definitions}");
    }
}

#[test]
fn selected_non_test_library_context_requires_original_owner_manifest_and_root() {
    let fixture_file_key_1 = crate::test_capture::captured_key(
        "pub struct Example;
",
    );
    let [fixture_file_key_2, fixture_file_key_3, fixture_file_key_4] =
        ["manifest", "missing", "changed"].map(|path| {
            rift_core::FileKey::released("selected-library".into(), "1".into(), path.into())
        });
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual owner origin");
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let root_path = ProjectPath::new("src/lib.rs").expect("library path");
    let missing_path = ProjectPath::new("src/missing.rs").expect("missing source path");
    let files =
        [PackageSource::new(&root_path, "pub struct Example;\n")
            .with_identity(&fixture_file_key_1)];
    let manifest_key = crate::test_capture::captured_key(MANIFEST);
    let metadata = [keyed(&manifest_path, MANIFEST, &manifest_key)];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(20, 16 * 1024 * 1024),
    )
    .expect("bounded original sources")
    .with_framework_context(&metadata, &[])
    .expect("original metadata");
    assert!(input.module_placement_input().library().is_none());
    let accepted = input
        .with_library(&owner, metadata[0], files[0])
        .expect("explicit selected library role");
    let (manifest, root) = accepted
        .module_placement_input()
        .library()
        .expect("captured selected context");
    assert_eq!(manifest.path(), &manifest_path);
    assert_eq!(manifest.text(), MANIFEST);
    assert_eq!(root.path(), &root_path);
    assert_eq!(root.text(), files[0].text());
    assert!(
        input
            .with_library(
                &rift_protocol::identity::SymbolNamespace::Local,
                metadata[0],
                files[0]
            )
            .is_err()
    );
    assert!(
        input
            .with_library(
                &owner,
                PackageSource::new(
                    &manifest_path,
                    "[package]\nname='foreign'\nversion='1.0.0'\n"
                )
                .with_identity(&fixture_file_key_2),
                files[0]
            )
            .is_err()
    );
    assert!(
        input
            .with_library(
                &owner,
                metadata[0],
                PackageSource::new(&missing_path, files[0].text())
                    .with_identity(&fixture_file_key_3)
            )
            .is_err()
    );
    assert!(
        input
            .with_library(
                &owner,
                metadata[0],
                PackageSource::new(&root_path, "pub struct Changed;\n")
                    .with_identity(&fixture_file_key_4)
            )
            .is_err()
    );
    assert!(accepted.with_framework_context(&[], &[]).is_err());
}

#[test]
fn selected_library_context_refuses_admitted_manifest_with_wrong_release_or_target() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::selected_library_context_refuses_admitted_manifest_with_wrong_release_or_target"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual owner origin");
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let root_path = ProjectPath::new("src/lib.rs").expect("library path");
    let files =
        [PackageSource::new(&root_path, "pub struct Example;\n")
            .with_identity(&fixture_file_key_1)];
    for text in [
        "[package]\nname='foreign'\nversion='1.0.0'\n",
        "[package]\nname='crate-root'\nversion='2.0.0'\n",
        "[package]\nname='crate-root'\nversion='1.0.0'\n[lib]\npath='src/other.rs'\n",
        "[package]\nname='crate-root'\nversion='1.0.0'\nautolib=false\n",
        "[package",
    ] {
        let manifest_key = crate::test_capture::captured_key(text);
        let metadata = [keyed(&manifest_path, text, &manifest_key)];
        let input = ExactPackageInput::new(
            &owner,
            &language,
            &origin,
            &files,
            ExactPackageLimits::new(20, 16 * 1024 * 1024),
        )
        .expect("bounded original sources")
        .with_framework_context(&metadata, &[])
        .expect("original metadata");
        assert!(
            input.with_library(&owner, metadata[0], files[0]).is_err(),
            "manifest {text}"
        );
        assert!(input.module_placement_input().library().is_none());
    }
}

#[test]
fn selected_library_context_accepts_a_hyphenated_library_name() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::selected_library_context_accepts_a_hyphenated_library_name"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::selected_library_context_accepts_a_hyphenated_library_name"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );

    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual owner origin");
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let root_path = ProjectPath::new("src/lib.rs").expect("library path");
    let files =
        [PackageSource::new(&root_path, "pub struct Example;\n")
            .with_identity(&fixture_file_key_1)];
    let manifest = format!("{MANIFEST}[lib]\nname='crate-root'\n");
    let metadata =
        [PackageSource::new(&manifest_path, &manifest).with_identity(&fixture_file_key_2)];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(20, 16 * 1024 * 1024),
    )
    .expect("bounded original sources")
    .with_framework_context(&metadata, &[])
    .expect("original metadata");
    let accepted = input
        .with_library(&owner, metadata[0], files[0])
        .expect("hyphenated library name");
    let (manifest, root) = accepted
        .module_placement_input()
        .library()
        .expect("captured selected context");
    assert_eq!(manifest.path(), &manifest_path);
    assert_eq!(root.path(), &root_path);
}

#[test]
fn complete_mixed_scope_keeps_selected_library_modules_after_literal_items() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let source = "#[macro_use] mod macros; #[cfg(test)] #[macro_use] mod tests; compile_error!(\"unsupported target\"); cfg_rt! { use other::{Debug as Compass, Copy as Pointer}; #[derive(Debug, Copy, Clone, PartialEq)] enum Timer { Ready } impl Timer { fn poll<'a>(&self) { let _ = r#\"unknown! {}\"#; let _ = '\\''; } } } cfg_rt! { pub mod runtime; }";
    let selected = [
        ("src/lib.rs", source),
        ("src/macros.rs", definition),
        ("src/runtime.rs", "pub struct Runtime;"),
    ];
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("owner origin");
    let found = selected_anchors_for_context(
        &[("Cargo.toml", MANIFEST)],
        &selected,
        None,
        false,
        &owner,
        &origin,
        true,
    );
    assert!(found["src/runtime.rs"].contains_key("Runtime"));
    let unknown = selected_anchors_for_context(
        &[("Cargo.toml", MANIFEST)],
        &selected,
        None,
        false,
        &owner,
        &origin,
        false,
    );
    assert!(!unknown.contains_key("src/runtime.rs"));
}

#[test]
fn complete_mixed_scope_refuses_later_alias_glob_nested_and_unknown_import_effects() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual origin");
    for (before, body, later) in [
        (
            "",
            "#[derive(Debug)] struct Timer;",
            "use other::Macro as Debug;",
        ),
        ("", "#[derive(Debug)] struct Timer;", "use other::*;"),
        ("", "#[derive(Debug)] struct Timer;", "unknown! {};"),
        (
            "#[macro_use] mod unknown; macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }",
            "#[derive(Debug)] struct Timer;",
            "",
        ),
        ("", "impl Timer { fn poll(&self) { unknown! {}; } }", ""),
        (
            "",
            "impl Timer { fn poll(&self) { #[macro_export] macro_rules! cfg_rt { () => {}; } } }",
            "",
        ),
        ("", "use other::Macro as cfg_rt;", ""),
    ] {
        let root = format!(
            "#[macro_use] mod macros; {before} cfg_rt! {{ {body} }} cfg_rt! {{ pub mod runtime; }} {later}"
        );
        let selected = [
            ("src/lib.rs", root.as_str()),
            ("src/macros.rs", definition),
            ("src/runtime.rs", "pub struct Runtime;"),
        ];
        let found = selected_anchors_for_context(
            &[("Cargo.toml", MANIFEST)],
            &selected,
            None,
            false,
            &owner,
            &origin,
            true,
        );
        assert!(!found.contains_key("src/runtime.rs"), "{root}");
    }
}

#[test]
#[ignore = "requires the immutable cold-run source artifact and verified Cargo manifest"]
fn cold_tokio_original_sources_keep_required_library_anchors() {
    let artifact_path = std::env::var("RIFT_COLD_TOKIO_ARTIFACT").expect("original artifact");
    let manifest_path = std::env::var("RIFT_COLD_TOKIO_MANIFEST").expect("verified manifest");
    let artifact: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact_path).expect("retained original artifact"))
            .expect("artifact data");
    let manifest =
        std::fs::read_to_string(manifest_path).expect("verified original Cargo metadata");
    let units = artifact["units"].as_array().expect("retained units");
    let selected = units
        .iter()
        .filter_map(|unit| {
            let path = unit["path"].as_str()?;
            (path.starts_with("src/macros/")
                || [
                    "src/lib.rs",
                    "src/runtime/mod.rs",
                    "src/runtime/runtime.rs",
                    "src/runtime/builder.rs",
                    "src/task/mod.rs",
                    "src/task/spawn.rs",
                ]
                .contains(&path))
            .then(|| {
                (
                    path,
                    unit["source"].as_str().expect("original complete source"),
                )
            })
        })
        .collect::<Vec<_>>();
    assert!(selected.len() < 20, "existing fixture input bound");
    let owner = serde_json::from_value(artifact["owner"].clone()).expect("actual captured owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "tokio".to_owned(),
                version: "1.53.2".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual captured origin");
    let found = selected_anchors_for_context(
        &[("Cargo.toml", manifest.as_str())],
        &selected,
        None,
        false,
        &owner,
        &origin,
        true,
    );
    eprintln!(
        "actual retained input paths: {:?}",
        selected.iter().map(|(path, _)| path).collect::<Vec<_>>()
    );
    eprintln!(
        "admitted namespace paths: {:?}",
        found.keys().collect::<Vec<_>>()
    );
    for (path, name) in [
        ("src/runtime/runtime.rs", "Runtime"),
        ("src/runtime/builder.rs", "Builder"),
        ("src/task/spawn.rs", "spawn"),
    ] {
        assert!(
            found
                .get(path)
                .is_some_and(|symbols| symbols.contains_key(name)),
            "required original anchor missing: {path}::{name}"
        );
    }
}

#[test]
#[ignore = "requires the immutable cold-run source artifact and verified Cargo manifest"]
fn cold_serde_original_sources_keep_required_library_anchors() {
    let artifact_path = std::env::var("RIFT_COLD_SERDE_ARTIFACT").expect("original artifact");
    let manifest_path = std::env::var("RIFT_COLD_SERDE_MANIFEST").expect("verified manifest");
    let artifact: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact_path).expect("retained original artifact"))
            .expect("artifact data");
    let manifest =
        std::fs::read_to_string(manifest_path).expect("verified original Cargo metadata");
    let units = artifact["units"].as_array().expect("retained units");
    let selected = units
        .iter()
        .filter_map(|unit| {
            let path = unit["path"].as_str()?;
            [
                "src/lib.rs",
                "src/core/lib.rs",
                "src/core/crate_root.rs",
                "src/core/macros.rs",
                "src/core/de/mod.rs",
                "src/core/de/ignored_any.rs",
                "src/core/de/impls.rs",
                "src/core/de/value.rs",
                "src/core/ser/mod.rs",
                "src/core/ser/fmt.rs",
                "src/core/ser/impls.rs",
                "src/core/ser/impossible.rs",
                "src/core/format.rs",
                "src/core/std_error.rs",
                "src/core/private/mod.rs",
                "src/core/private/doc.rs",
                "src/core/private/seed.rs",
                "src/private/mod.rs",
                "src/integer128.rs",
            ]
            .contains(&path)
            .then(|| {
                (
                    path,
                    unit["source"].as_str().expect("original complete source"),
                )
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 19, "original selected source count");
    let owner = serde_json::from_value(artifact["owner"].clone()).expect("actual captured owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "serde".to_owned(),
                version: "1.0.228".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual captured origin");
    let found = selected_anchors_for_context(
        &[("Cargo.toml", manifest.as_str())],
        &selected,
        None,
        false,
        &owner,
        &origin,
        true,
    );
    eprintln!(
        "actual retained input paths: {:?}",
        selected.iter().map(|(path, _)| path).collect::<Vec<_>>()
    );
    eprintln!(
        "admitted namespace paths: {:?}",
        found.keys().collect::<Vec<_>>()
    );
    for (path, name) in [
        ("src/core/de/mod.rs", "Deserialize"),
        ("src/core/ser/mod.rs", "Serialize"),
    ] {
        assert!(
            found
                .get(path)
                .is_some_and(|symbols| symbols.contains_key(name)),
            "required original anchor missing: {path}::{name}"
        );
    }
}

#[test]
fn attributes_without_effect_on_a_module_keep_complete_selected_library_scope() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("owner origin");
    for attribute in [
        "cfg_attr(docsrs, doc(cfg(feature = \"rt\")))",
        "allow(dead_code)",
        "expect(dead_code, reason = \"kept\")",
        "doc = \"Tasks.\"",
        "cfg_attr(not(feature = \"rt\"), allow(dead_code), deny(unused))",
        "cfg_attr(not(feature = \"rt\"), allow(dead_code), doc = \"Tasks.\")",
        "cfg_attr(unix, cfg_attr(not(feature = \"rt\"), allow(dead_code)))",
    ] {
        let source = format!(
            "#[macro_use] #[allow(unused_macros)] mod macros; #[{attribute}] pub mod task; \
             compile_error!(\"unsupported target\"); cfg_rt! {{ pub mod runtime; }}"
        );
        let found = selected_anchors_for_context(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", &source),
                ("src/macros.rs", definition),
                ("src/runtime.rs", "pub struct Runtime;"),
            ],
            None,
            false,
            &owner,
            &origin,
            true,
        );
        let runtime = found.get("src/runtime.rs").expect(attribute);
        let identity =
            SymbolAddress::parse(runtime["Runtime"].as_str()).expect("captured module identity");
        assert_eq!(
            identity.qualified_path(),
            ["crate_root", "runtime", "Runtime"],
            "{attribute}"
        );
    }
}

#[test]
fn conditional_documentation_refuses_mixed_unknown_path_and_macro_import_effects() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("owner origin");
    for attribute in [
        "cfg_attr(docsrs, doc(hidden), unknown())",
        "cfg_attr(docsrs, doc(hidden), path = \"other.rs\")",
        "cfg_attr(docsrs, doc(hidden), macro_use)",
        "cfg_attr(docsrs, doc(hidden), macro_use())",
        "cfg_attr(docsrs, unknown(), doc(hidden))",
        "cfg_attr(docsrs, cfg_attr(unix, macro_use))",
    ] {
        let source = format!(
            "#[macro_use] mod macros; #[{attribute}] pub mod task; compile_error!(\"unsupported target\"); cfg_rt! {{ pub mod runtime; }}"
        );
        let found = selected_anchors_for_context(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", &source),
                ("src/macros.rs", definition),
                ("src/runtime.rs", "pub struct Runtime;"),
            ],
            None,
            false,
            &owner,
            &origin,
            true,
        );
        assert!(!found.contains_key("src/runtime.rs"), "{attribute}");
    }
}

#[test]
#[ignore = "requires the immutable cold-run source artifact and verified Cargo manifest"]
fn cold_serde_core_original_sources_keep_required_defining_anchors() {
    let artifact_path = std::env::var("RIFT_COLD_SERDE_CORE_ARTIFACT").expect("original artifact");
    let manifest_path = std::env::var("RIFT_COLD_SERDE_CORE_MANIFEST").expect("verified manifest");
    let artifact: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact_path).expect("retained original artifact"))
            .expect("artifact data");
    let manifest =
        std::fs::read_to_string(manifest_path).expect("verified original Cargo metadata");
    let units = artifact["units"].as_array().expect("retained units");
    let selected = units
        .iter()
        .filter(|unit| unit["language"].as_str() == Some("rust"))
        .map(|unit| {
            assert_eq!(unit["source_complete"].as_bool(), Some(true));
            (
                unit["path"].as_str().expect("original Rust path"),
                unit["source"]
                    .as_str()
                    .expect("original complete Rust source"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 20, "complete original Rust source count");
    let owner = serde_json::from_value(artifact["owner"].clone()).expect("actual captured owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "serde_core".to_owned(),
                version: "1.0.228".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual captured origin");
    let found = selected_anchors_for_context(
        &[("Cargo.toml", manifest.as_str())],
        &selected,
        None,
        false,
        &owner,
        &origin,
        true,
    );
    eprintln!(
        "actual retained input paths: {:?}",
        selected.iter().map(|(path, _)| path).collect::<Vec<_>>()
    );
    eprintln!(
        "admitted namespace paths: {:?}",
        found.keys().collect::<Vec<_>>()
    );
    for (path, name) in [
        ("src/de/mod.rs", "Deserialize"),
        ("src/ser/mod.rs", "Serialize"),
    ] {
        assert!(
            found
                .get(path)
                .is_some_and(|symbols| symbols.contains_key(name)),
            "required original anchor missing: {path}::{name}"
        );
        let identity =
            SymbolAddress::parse(found[path][name].as_str()).expect("original defining identity");
        let module = if name == "Serialize" { "ser" } else { "de" };
        assert_eq!(identity.qualified_path(), ["serde_core", module, name]);
    }
}

#[test]
fn documented_module_prefix_keeps_complete_selected_library_scope() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    for newline in ["\n", "\r\n"] {
        let source = format!(
            "#[macro_use] mod macros;{newline}/// Original module documentation.{newline}/// ```{newline}/// use crate_root::runtime::Runtime;{newline}/// ```{newline}pub mod stream {{}}{newline}cfg_rt! {{ pub mod runtime; }}"
        );
        let owner = crate_owner();
        let origin = ContributionOrigin::new(
            Some(SourceLocation::Dependency {
                package: PackageIdentity {
                    manager: "cargo".to_owned(),
                    registry: "crates.io".to_owned(),
                    name: "crate-root".to_owned(),
                    version: "1.0.0".to_owned(),
                },
            }),
            SourceKind::Authored,
        )
        .expect("owner origin");
        let found = selected_anchors_for_context(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", &source),
                ("src/macros.rs", definition),
                ("src/runtime.rs", "pub struct Runtime;"),
            ],
            None,
            false,
            &owner,
            &origin,
            true,
        );
        let identity = SymbolAddress::parse(found["src/runtime.rs"]["Runtime"].as_str())
            .expect("captured module identity");
        assert_eq!(
            identity.qualified_path(),
            ["crate_root", "runtime", "Runtime"]
        );
    }
}

#[test]
fn documented_module_prefix_refuses_unknown_path_and_macro_import_effects() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("owner origin");
    for attribute in ["unknown()", "path = \"other.rs\"", "macro_use()"] {
        let source = format!(
            "#[macro_use] mod macros; /// Original module documentation.\n#[{attribute}] pub mod stream {{}} compile_error!(\"unsupported target\"); cfg_rt! {{ pub mod runtime; }}"
        );
        let found = selected_anchors_for_context(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", &source),
                ("src/macros.rs", definition),
                ("src/runtime.rs", "pub struct Runtime;"),
            ],
            None,
            false,
            &owner,
            &origin,
            true,
        );
        assert!(!found.contains_key("src/runtime.rs"), "{attribute}");
    }
}

fn cfg_expression_anchors(prefix: &str, suffix: &str, expression: &str) -> super::super::Anchors {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature=\"rt\")] $item )* } }";
    let source = format!(
        "{prefix}#[macro_use] mod macros; cfg_rt! {{ const BOX_FUTURE_THRESHOLD: usize = if {expression} {{ 2048 }} else {{ 16384 }}; pub mod runtime; }} {suffix}"
    );
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("owner origin");
    selected_anchors_for_context(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", &source),
            ("src/macros.rs", definition),
            ("src/runtime.rs", "pub struct Runtime;"),
        ],
        None,
        false,
        &owner,
        &origin,
        true,
    )
}

#[test]
fn cfg_expression_preserves_unknown_predicate_and_original_const_branches() {
    for expression in [
        "cfg!(debug_assertions)",
        "cfg!(all(feature=\"rt\",not(test)))",
    ] {
        let found = cfg_expression_anchors("", "", expression);
        assert!(found["src/runtime.rs"].contains_key("Runtime"));
    }
}

/// A local of a function has the name of an attribute of the crate and is none.
#[test]
fn a_word_in_a_function_body_is_no_attribute_of_the_crate() {
    for name in ["no_std", "no_implicit_prelude", "macro_use"] {
        let suffix = format!("pub fn plain() {{ let {name} = 1; drop({name}); }}");
        let found = cfg_expression_anchors("", &suffix, "cfg!(debug_assertions)");
        assert!(found["src/runtime.rs"].contains_key("Runtime"), "{name}");
    }
}

/// Whether the module that a macro call below `item` declares is found.
fn finds_the_module_below(item: &str) -> bool {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let source = format!("#[macro_use] mod macros; {item} cfg_rt! {{ pub mod runtime; }}");
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", source.as_str()),
            ("src/macros.rs", definition),
            ("src/runtime.rs", "pub struct Runtime;"),
        ],
        None,
        false,
    );
    found.contains_key("src/runtime.rs")
}

#[test]
fn a_function_body_keeps_the_macros_in_scope_below_it() {
    for item in [
        "",
        "pub fn fail() { panic!(\"x\"); }",
        "pub fn list() -> Vec<u8> { vec![1] }",
        "pub fn unknown() { unknown! {}; other::unknown!(); }",
        "pub fn defines() { macro_rules! cfg_rt { () => {}; } }",
        "pub fn imports() { use other::Macro as cfg_rt; }",
        "pub fn negates(x: bool) -> bool { if !(x) { true } else { false } }",
        "pub fn never() -> ! { loop {} }",
        "pub fn outer() { fn inner() { vec![1]; } vec![2]; }",
        "impl Timer { #[inline] pub fn poll(&self) { assert!(true); } fn stop(&self) -> ! { panic!() } }",
        "trait Poll { fn poll(&self) { assert!(true); } fn stop(&self); }",
    ] {
        assert!(finds_the_module_below(item), "{item}");
    }
}

#[test]
fn a_function_header_or_attribute_with_unknown_effects_ends_the_macro_scope() {
    for item in [
        "#[unknown] pub fn plain() {}",
        "pub fn sized(x: [u8; size!()]) {}",
        "impl Timer { #[unknown] fn poll(&self) {} }",
        "impl Timer { items! {} fn poll(&self) {} }",
        "const SIZE: u8 = { size!() };",
    ] {
        assert!(!finds_the_module_below(item), "{item}");
    }
}

/// `macro_export` makes a macro a name of the crate root, wherever its definition stands.
#[test]
fn a_macro_exported_from_a_function_body_can_replace_a_prelude_macro() {
    for (name, found) in [("cfg", false), ("other", true)] {
        let prefix =
            format!("pub fn plain() {{ #[macro_export] macro_rules! {name} {{ () => {{}}; }} }} ");
        let anchors = cfg_expression_anchors(&prefix, "", "cfg!(debug_assertions)");
        assert_eq!(anchors.contains_key("src/runtime.rs"), found, "{name}");
    }
}

#[test]
fn cfg_expression_refuses_shadow_import_unknown_effect_and_prelude_changes() {
    for (prefix, suffix) in [
        ("#![no_std]", ""),
        ("#![no_implicit_prelude]", ""),
        ("#![cfg_attr(feature=\"bare\",no_std)]", ""),
        ("use other::Macro as cfg;", ""),
        ("use other::*;", ""),
        ("macro_rules! cfg { ($($token:tt)*) => { false }; }", ""),
        ("", "unknown!{}"),
        ("", "use other::Macro as cfg;"),
    ] {
        let found = cfg_expression_anchors(prefix, suffix, "cfg!(debug_assertions)");
        assert!(!found.contains_key("src/runtime.rs"), "{prefix} {suffix}");
    }
}

#[test]
fn cfg_expression_refuses_qualified_computed_and_unknown_macro_forms() {
    for expression in [
        "other::cfg!(debug_assertions)",
        "cfg!(unknown!())",
        "unknown!(debug_assertions)",
        "cfg!{debug_assertions}",
    ] {
        let found = cfg_expression_anchors("", "", expression);
        assert!(!found.contains_key("src/runtime.rs"), "{expression}");
    }
}

#[test]
fn transparent_item_macros_validate_original_modules_before_unknown_effects() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    for (body, admitted) in [
        ("mod runtime; unknown! { mod hidden; }", true),
        ("unknown! { mod hidden; } mod runtime;", false),
        ("unknown! { mod runtime; } mod runtime;", false),
    ] {
        let source = format!("#[macro_use] mod macros; cfg_rt! {{ {body} }}");
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", source.as_str()),
                ("src/macros.rs", definition),
                ("src/runtime.rs", "pub struct Runtime;"),
                ("src/hidden.rs", "pub fn hidden() {}"),
            ],
            None,
            false,
        );
        assert_eq!(found.contains_key("src/runtime.rs"), admitted, "{source}");
        assert!(!found.contains_key("src/hidden.rs"), "{source}");
        if admitted {
            let identity = SymbolAddress::parse(found["src/runtime.rs"]["Runtime"].as_str())
                .expect("original direct module identity");
            assert_eq!(
                identity.qualified_path(),
                ["crate_root", "runtime", "Runtime"]
            );
        }
    }
}

#[test]
fn literal_module_paths_keep_original_sources_and_logical_names() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "#[path = \"to.rs\"] pub mod kept; mod ordinary; mod inline { #[path = \"other.rs\"] mod child; }",
            ),
            ("src/to.rs", "pub fn travelled() {}"),
            (
                "src/ordinary.rs",
                "#[path = \"same.rs\"] mod kept; mod inline { #[path = \"nested.rs\"] mod child; }",
            ),
            ("src/same.rs", "pub fn sibling() {}"),
            ("src/inline/other.rs", "pub fn from_root() {}"),
            ("src/ordinary/inline/nested.rs", "pub fn from_inline() {}"),
        ],
        None,
        false,
    );
    for (path, name, expected) in [
        (
            "src/to.rs",
            "travelled",
            vec!["crate_root", "kept", "travelled"],
        ),
        (
            "src/same.rs",
            "sibling",
            vec!["crate_root", "ordinary", "kept", "sibling"],
        ),
        (
            "src/inline/other.rs",
            "from_root",
            vec!["crate_root", "inline", "child", "from_root"],
        ),
        (
            "src/ordinary/inline/nested.rs",
            "from_inline",
            vec!["crate_root", "ordinary", "inline", "child", "from_inline"],
        ),
    ] {
        let identity = SymbolAddress::parse(found[path][name].as_str())
            .expect("original literal module identity");
        assert_eq!(identity.qualified_path(), expected);
    }
}

#[test]
fn literal_module_paths_refuse_missing_unknown_and_conflicting_sources() {
    for root in [
        "#[path = \"missing.rs\"] mod kept;",
        "#[cfg_attr(docsrs, path = \"to.rs\")] mod kept;",
        "#[path = \"../to.rs\"] mod kept;",
        "#[path = \"directory\"] mod inline { #[path = \"to.rs\"] mod kept; }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[("src/lib.rs", root), ("src/to.rs", "pub fn refused() {}")],
            None,
            false,
        );
        assert!(!found.contains_key("src/to.rs"), "{root}");
    }
    let conflict = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "#[path = \"to.rs\"] mod first; #[cfg(unknown)] #[path = \"to.rs\"] mod second;",
            ),
            ("src/to.rs", "pub fn refused() {}"),
        ],
        None,
        false,
    );
    let identity = SymbolAddress::parse(conflict["src/to.rs"]["refused"].as_str())
        .expect("the established route owns the source");
    assert_eq!(
        identity.qualified_path(),
        ["crate_root", "first", "refused"],
        "an unknown route cannot establish a second logical owner"
    );
    let ambiguous = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "mod kept;"),
            ("src/kept.rs", "pub fn first() {}"),
            ("src/kept/mod.rs", "pub fn second() {}"),
        ],
        None,
        false,
    );
    assert!(!ambiguous.contains_key("src/kept.rs"));
    assert!(!ambiguous.contains_key("src/kept/mod.rs"));
}

#[test]
fn literal_macro_function_anchors_require_original_supported_invocations() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let source = format!(
        "{definition} cfg_rt! {{ pub fn spawn<F>(future: F) -> JoinHandle<F::Output> where F: Future + Send + 'static, F::Output: Send + 'static, {{ future }} }} pub fn plain() {{}}"
    );
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[("src/lib.rs", &source)],
        None,
        false,
    );
    let identity = SymbolAddress::parse(found["src/lib.rs"]["spawn"].as_str())
        .expect("original literal identity");
    assert_eq!(identity.qualified_path(), &["crate_root", "spawn"]);
    assert!(found["src/lib.rs"].contains_key("plain"));
}

#[test]
fn literal_macro_function_anchors_refuse_opaque_shadowed_and_unknown_effects() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    for source in [
        "opaque! { pub fn spawn() {} } pub fn plain() {}".to_owned(),
        format!(
            "{definition} macro_rules! cfg_rt {{ () => {{}} }} cfg_rt! {{ pub fn spawn() {{}} }} pub fn plain() {{}}"
        ),
        format!(
            "{definition} cfg_rt! {{ pub fn spawn() {{ unknown! {{}} }} }} pub fn plain() {{}}"
        ),
        format!("{definition} cfg_rt! {{ #[unknown] pub fn spawn() {{}} }} pub fn plain() {{}}"),
        format!(
            "#![no_std] {definition} cfg_rt! {{ pub fn spawn() {{ let _ = cfg!(feature = \"rt\"); }} }} pub fn plain() {{}}"
        ),
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[("src/lib.rs", &source)],
            None,
            false,
        );
        assert!(!found["src/lib.rs"].contains_key("spawn"), "{source}");
        assert!(found["src/lib.rs"].contains_key("plain"), "{source}");
    }
}

fn function_body_anchors(
    prefix: &str,
    body: &str,
    suffix: &str,
    library: bool,
) -> super::super::Anchors {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    let source = format!(
        "{prefix}{definition} cfg_rt! {{ pub fn spawn<F>(future: F) -> JoinHandle<F::Output> where F: Future + Send + 'static, F::Output: Send + 'static, {{ {body} }} }} {suffix} pub fn plain() {{}}"
    );
    let owner = crate_owner();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("owner origin");
    selected_anchors_for_context(
        &[("Cargo.toml", MANIFEST)],
        &[("src/lib.rs", &source)],
        None,
        false,
        &owner,
        &origin,
        library,
    )
}

#[test]
fn literal_function_bodies_keep_local_imports_and_checked_panic() {
    for body in [
        "use crate::runtime::{context, task}; let future = task::spawn(future); match context::with_current(future) { Ok(value) => value, Err(e) => panic!(\"{}\", e), }",
        "use crate::runtime::context as local_context; { use crate::runtime::task; } panic!(\"{}\", local_context)",
    ] {
        let found = function_body_anchors("", body, "", true);
        let identity = SymbolAddress::parse(found["src/lib.rs"]["spawn"].as_str())
            .expect("original function identity");
        assert_eq!(identity.qualified_path(), &["crate_root", "spawn"]);
        assert!(found["src/lib.rs"].contains_key("plain"));
    }
    let found = function_body_anchors(
        "pub fn borrowed(value: &Value) -> &Value { value }",
        "future",
        "#[track_caller] pub(super) fn spawn_inner<T>(future: T, meta: SpawnMeta<'_>) -> JoinHandle<T::Output> where T: Future + Send + 'static, T::Output: Send + 'static, { use crate::runtime::{context, task}; panic!(\"{}\", context); }",
        true,
    );
    assert!(found["src/lib.rs"].contains_key("spawn"));
    let found = function_body_anchors("", "use crate::runtime::{context, task}; future", "", false);
    assert!(found["src/lib.rs"].contains_key("spawn"));
}

#[test]
fn literal_function_bodies_keep_local_imports_out_of_outer_scope() {
    for body in [
        "use crate::other::Copy; future",
        "use crate::other::Macro as Copy; future",
    ] {
        let found =
            function_body_anchors("", body, "#[derive(Copy, Clone)] pub struct Marker;", true);
        assert!(found["src/lib.rs"].contains_key("spawn"), "{body}");
        assert!(found["src/lib.rs"].contains_key("Marker"), "{body}");
    }
}

#[test]
fn literal_function_bodies_refuse_panic_shadow_and_missing_prelude() {
    for (prefix, body, suffix, library) in [
        (
            "",
            "use crate::other::Macro as panic; panic!(\"message\");",
            "",
            true,
        ),
        (
            "",
            "panic!(\"message\"); use crate::other::Macro as panic;",
            "",
            true,
        ),
        ("", "use crate::other::*; panic!(\"message\");", "", true),
        (
            "use crate::other::Macro as panic;",
            "panic!(\"message\");",
            "",
            true,
        ),
        (
            "",
            "panic!(\"message\");",
            "use crate::other::Macro as panic;",
            true,
        ),
        ("#![no_std]", "panic!(\"message\");", "", true),
        ("#![no_implicit_prelude]", "panic!(\"message\");", "", true),
        (
            "#![cfg_attr(feature=\"bare\",no_std)]",
            "panic!(\"message\");",
            "",
            true,
        ),
        ("", "panic!(\"message\");", "", false),
        ("", "other::panic!(\"message\");", "", true),
    ] {
        let found = function_body_anchors(prefix, body, suffix, library);
        assert!(
            !found["src/lib.rs"].contains_key("spawn"),
            "{prefix} {body} {suffix}"
        );
        assert!(found["src/lib.rs"].contains_key("plain"));
    }
}

#[test]
fn literal_function_bodies_refuse_unknown_and_exported_macro_effects() {
    for (body, suffix) in [
        ("use crate::runtime::context; unknown! {}; future", ""),
        ("panic!(unknown!());", ""),
        ("macro_rules! panic { () => {} } panic!();", ""),
        (
            "#[macro_export] macro_rules! emitted { () => {} } future",
            "",
        ),
        ("#[unknown] let value = future; value", ""),
        ("extern crate other; future", ""),
        ("mod emitted; future", ""),
        ("panic!(\"message\");", "unknown! {};"),
    ] {
        let found = function_body_anchors("", body, suffix, true);
        assert!(
            !found["src/lib.rs"].contains_key("spawn"),
            "{body} {suffix}"
        );
        assert!(found["src/lib.rs"].contains_key("plain"));
    }
    let source = "opaque! { pub fn spawn() { use crate::runtime::context; panic!(\"message\"); } } pub fn plain() {}";
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[("src/lib.rs", source)],
        None,
        false,
    );
    assert!(!found["src/lib.rs"].contains_key("spawn"));
    assert!(found["src/lib.rs"].contains_key("plain"));
}

#[test]
fn literal_empty_matcher_definitions_keep_captured_conditional_declaration_sources() {
    let definition = "macro_rules! crate_root { () => { #[cfg_attr(all(docsrs, if_docsrs_then_no_serde_core), path=\"core/de/mod.rs\")] pub mod de; pub mod ser; include!(concat!(env!(\"OUT_DIR\"), \"/private.rs\")); }; }";
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "#[macro_use] mod crate_root; crate_root!();"),
            ("src/crate_root.rs", definition),
            ("src/de/mod.rs", "pub trait Deserialize {}"),
            ("src/ser/mod.rs", "pub trait Serialize {}"),
        ],
        None,
        false,
    );
    for (path, name, module) in [
        ("src/de/mod.rs", "Deserialize", "de"),
        ("src/ser/mod.rs", "Serialize", "ser"),
    ] {
        let identity = SymbolAddress::parse(found[path][name].as_str())
            .expect("original conditional declaration identity");
        assert_eq!(identity.qualified_path(), ["crate_root", module, name]);
    }
}

#[test]
fn literal_empty_matcher_modules_keep_original_rows_before_and_after_unknown_effects() {
    for definition in [
        "macro_rules! crate_root { () => { pub mod de; unknown! {}; pub mod ser; }; }",
        "macro_rules! crate_root { () => { include!(\"generated.rs\"); pub mod de; pub mod ser; }; }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", "#[macro_use] mod crate_root; crate_root!();"),
                ("src/crate_root.rs", definition),
                ("src/de.rs", "pub trait Deserialize {}"),
                ("src/ser.rs", "pub trait Serialize {}"),
            ],
            None,
            false,
        );
        assert!(found["src/de.rs"].contains_key("Deserialize"));
        assert!(found["src/ser.rs"].contains_key("Serialize"));
    }
}

#[test]
fn literal_empty_matcher_modules_refuse_missing_conflicting_and_duplicate_sources() {
    let root = "#[macro_use] mod crate_root; crate_root!();";
    for definition in [
        "macro_rules! crate_root { () => { #[path=\"missing.rs\"] pub mod de; }; }",
        "macro_rules! crate_root { () => { pub mod de; pub mod de; }; }",
        "macro_rules! crate_root { () => { #[cfg_attr(docsrs, path=\"other.rs\")] pub mod de; }; }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", root),
                ("src/crate_root.rs", definition),
                ("src/de.rs", "pub trait Deserialize {}"),
                ("src/other.rs", "pub trait Other {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/de.rs"), "{definition}");
        assert!(!found.contains_key("src/other.rs"), "{definition}");
    }
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", root),
            (
                "src/crate_root.rs",
                "macro_rules! crate_root { () => { pub mod de; }; }",
            ),
            ("src/de.rs", "pub trait First {}"),
            ("src/de/mod.rs", "pub trait Second {}"),
        ],
        None,
        false,
    );
    assert!(!found.contains_key("src/de.rs"));
    assert!(!found.contains_key("src/de/mod.rs"));
}

#[test]
fn literal_empty_matcher_modules_refuse_unknown_matchers_arguments_and_shadowed_definitions() {
    let definition = "macro_rules! crate_root { () => { pub mod de; }; }";
    for root in [
        "#[macro_use] mod crate_root; crate_root!(argument);",
        "#[macro_use] mod crate_root; use other::Macro as crate_root; crate_root!();",
        "#[macro_use] mod crate_root; unknown! {}; crate_root!();",
        "#[macro_use] mod crate_root; macro_rules! crate_root { () => {}; } crate_root!();",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", root),
                ("src/crate_root.rs", definition),
                ("src/de.rs", "pub trait Refused {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/de.rs"), "{root}");
    }
    for definition in [
        "macro_rules! crate_root { ($value:expr) => { pub mod de; }; }",
        "macro_rules! crate_root { () => { pub mod de; }; () => { pub mod other; }; }",
        "macro_rules! crate_root { () => { #[cfg_attr(docsrs, custom)] pub mod de; }; }",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", "#[macro_use] mod crate_root; crate_root!();"),
                ("src/crate_root.rs", definition),
                ("src/de.rs", "pub trait Refused {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/de.rs"), "{definition}");
    }
}

#[test]
fn literal_empty_matcher_modules_keep_references_after_opaque_exported_definitions() {
    for attribute in ["#[macro_export]", "#[macro_export(local_inner_macros)]"] {
        let macros = format!(
            "{attribute} macro_rules! helper {{ ($($tokens:tt)*) => {{ unknown! {{ $($tokens)* }} }}; }}"
        );
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                (
                    "src/lib.rs",
                    "#[macro_use] mod crate_root; #[macro_use] mod macros; crate_root!();",
                ),
                (
                    "src/crate_root.rs",
                    "macro_rules! crate_root { () => { pub mod de; }; }",
                ),
                ("src/macros.rs", macros.as_str()),
                ("src/de.rs", "pub trait Deserialize {}"),
            ],
            None,
            false,
        );
        let identity = SymbolAddress::parse(found["src/de.rs"]["Deserialize"].as_str())
            .expect("original declaration after opaque definition");
        assert_eq!(
            identity.qualified_path(),
            ["crate_root", "de", "Deserialize"]
        );
    }
}

#[test]
fn literal_empty_matcher_modules_refuse_exported_definition_invocations() {
    for attribute in ["#[macro_export]", "#[macro_export(local_inner_macros)]"] {
        let definition =
            format!("{attribute} macro_rules! crate_root {{ () => {{ pub mod de; }}; }}");
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", "#[macro_use] mod crate_root; crate_root!();"),
                ("src/crate_root.rs", definition.as_str()),
                ("src/de.rs", "pub trait Deserialize {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/de.rs"), "{definition}");
    }
}

#[test]
fn literal_empty_matcher_modules_refuse_unknown_and_misattached_export_attributes() {
    for macros in [
        "#[macro_export(unknown)] macro_rules! helper { () => {}; }",
        "#[macro_export(local_inner_macros)] pub fn helper() {}",
        "#[macro_export(local_inner_macros, unknown)] macro_rules! helper { () => {}; }",
        "#[macro_use] mod unknown; #[macro_export(local_inner_macros)] macro_rules! helper { () => {}; }",
        "#[macro_export(local_inner_macros)] macro_rules! helper { () => {}; } helper!();",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                (
                    "src/lib.rs",
                    "#[macro_use] mod crate_root; #[macro_use] mod macros; crate_root!();",
                ),
                (
                    "src/crate_root.rs",
                    "macro_rules! crate_root { () => { pub mod de; }; }",
                ),
                ("src/macros.rs", macros),
                ("src/de.rs", "pub trait Deserialize {}"),
            ],
            None,
            false,
        );
        assert!(!found.contains_key("src/de.rs"), "{macros}");
    }
}

fn local_alias_analysis(selected: &[(&str, &str)], manifest: &str) -> crate::PackageAnalysis {
    let package = PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "serde_core".to_owned(),
        version: "1.0.228".to_owned(),
    };
    let owner = package.namespace().expect("captured package owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )
    .expect("captured origin");
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let paths = selected
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("original path"))
        .collect::<Vec<_>>();
    let selected_keys = selected
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .zip(selected)
        .zip(&selected_keys)
        .map(|((path, (_, text)), key)| keyed(path, text, key))
        .collect::<Vec<_>>();
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest_key = crate::test_capture::captured_key(manifest);
    let metadata = keyed(&manifest_path, manifest, &manifest_key);
    let context = [metadata];
    let root = files
        .iter()
        .find(|file| file.path().as_str() == "src/lib.rs")
        .copied()
        .expect("original root");
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(21, 16 * 1024 * 1024),
    )
    .expect("bounded package")
    .with_framework_context(&context, &[])
    .expect("original manifest")
    .with_library(&owner, metadata, root)
    .expect("selected non-test library");
    crate::PackageAnalyzer::analyze(input, 1).expect("checked original publication")
}

const LOCAL_ALIAS_MANIFEST: &str =
    "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n";
const LOCAL_ALIAS_ROOT: &str = "#[macro_use]\nmod crate_root;\ncrate_root!();\n";
const LOCAL_ALIAS_DEFINITION: &str = "macro_rules! crate_root { () => { pub mod de; pub mod ser; #[doc(inline)] pub use crate::de::{Deserialize, Deserializer}; #[doc(inline)] pub use crate::ser::{Serialize, Serializer}; include!(concat!(env!(\"OUT_DIR\"), \"/private.rs\")); }; }\n";

fn local_alias_sources(definition: &str) -> Vec<(&str, &str)> {
    vec![
        ("src/lib.rs", LOCAL_ALIAS_ROOT),
        ("src/crate_root.rs", definition),
        (
            "src/de/mod.rs",
            "pub trait Deserialize {}\npub trait Deserializer {}\n",
        ),
        (
            "src/ser/mod.rs",
            "pub trait Serialize {}\npub trait Serializer {}\n",
        ),
    ]
}

fn assert_local_alias(
    publication: &rift_protocol::index::PackagePublication,
    name: &str,
    module: &str,
) {
    let alias = format!("rift://symbol/rust/serde_core#{name}");
    let target = format!("rift://symbol/rust/serde_core/{module}#{name}");
    let object = publication
        .objects
        .iter()
        .find(|object| object.fqdn.as_ref().is_some_and(|id| id.as_str() == alias))
        .expect("source-backed public alias");
    assert!(
        object
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Alias)
    );
    let binding = publication
        .declarations
        .iter()
        .find(|declaration| Some(&declaration.symbol) == object.fqdn.as_ref())
        .expect("original public binding");
    assert!(binding.public && binding.source_complete);
    let unit = publication
        .units
        .iter()
        .find(|unit| unit.unit == binding.unit)
        .expect("original defining unit");
    assert_eq!(unit.path.0, "src/crate_root.rs");
    assert_eq!(
        unit.source.get(
            usize::try_from(binding.range.start).expect("start")
                ..usize::try_from(binding.range.end).expect("end")
        ),
        Some(binding.source.as_str())
    );
    assert!(binding.source.contains("pub use crate::"));
    SymbolAddress::parse(object.fqdn.as_ref().expect("canonical alias").as_str())
        .expect("owner-preserving identity");
    let edge = publication
        .edges
        .iter()
        .find(|edge| {
            Some(&edge.from) == object.fqdn.as_ref()
                && edge.kind.0 == rift_protocol::read::EdgeKind::Aliases.as_ref()
        })
        .expect("explicit alias target");
    assert_eq!(edge.to.as_str(), target);
    assert_eq!(
        edge.occurrence
            .as_ref()
            .expect("original statement occurrence")
            .unit,
        binding.unit
    );
    assert_eq!(
        edge.occurrence
            .as_ref()
            .expect("original statement occurrence")
            .range,
        binding.range
    );
    assert!(publication.objects.iter().any(|object| {
        object.fqdn.as_ref().is_some_and(|id| id.as_str() == target)
            && object
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Type)
    }));
}

#[test]
fn literal_root_public_reexports_keep_original_defining_traits() {
    let sources = local_alias_sources(LOCAL_ALIAS_DEFINITION);
    let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);
    for (name, module) in [
        ("Deserialize", "de"),
        ("Deserializer", "de"),
        ("Serialize", "ser"),
        ("Serializer", "ser"),
    ] {
        assert_local_alias(analysis.publication(), name, module);
    }
    for (path, source) in sources {
        let unit = analysis
            .publication()
            .units
            .iter()
            .find(|unit| unit.path.0 == path)
            .expect("original unit");
        assert_eq!(unit.source, source);
        assert!(unit.source_complete);
    }
}

#[test]
fn literal_root_public_reexports_refuse_missing_and_conflicting_targets() {
    let mut sources = local_alias_sources(LOCAL_ALIAS_DEFINITION);
    sources.retain(|(path, _)| *path != "src/de/mod.rs");
    let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);
    assert!(!analysis.publication().objects.iter().any(|object| {
        object
            .fqdn
            .as_ref()
            .is_some_and(|id| id.as_str().ends_with("/serde_core#Deserialize"))
    }));
    assert_local_alias(analysis.publication(), "Serialize", "ser");
    let conflicting = "macro_rules! crate_root { () => { pub mod de; pub mod ser; pub use crate::de::Deserialize as Shared; pub use crate::ser::Serialize as Shared; }; }\n";
    let sources = local_alias_sources(conflicting);
    let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);
    assert!(!analysis.publication().objects.iter().any(|object| {
        object
            .fqdn
            .as_ref()
            .is_some_and(|id| id.as_str().ends_with("/serde_core#Shared"))
    }));
    assert!(analysis.publication().objects.iter().any(|object| {
        object
            .fqdn
            .as_ref()
            .is_some_and(|id| id.as_str().ends_with("/serde_core/ser#Serialize"))
    }));
}

#[test]
fn literal_root_public_reexports_refuse_opaque_and_unknown_attributes() {
    for definition in [
        "macro_rules! crate_root { ($item:item) => { pub mod ser; pub use crate::ser::Serialize; }; }\n",
        "macro_rules! crate_root { () => { pub mod ser; #[unknown] pub use crate::ser::Serialize; }; }\n",
        "macro_rules! crate_root { () => { pub mod ser; pub(crate) use crate::ser::Serialize; }; }\n",
    ] {
        let sources = local_alias_sources(definition);
        let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);
        assert!(
            !analysis.publication().objects.iter().any(|object| object
                .fqdn
                .as_ref()
                .is_some_and(|id| id.as_str().ends_with("/serde_core#Serialize"))),
            "opaque or unattested binding: {definition}"
        );
    }
}

#[test]
#[ignore = "requires immutable original serde_core source artifact and verified manifest"]
fn cold_serde_core_original_public_reexports_keep_defining_traits() {
    let artifact_path = std::env::var("RIFT_COLD_SERDE_CORE_ARTIFACT").expect("original artifact");
    let manifest_path = std::env::var("RIFT_COLD_SERDE_CORE_MANIFEST").expect("verified manifest");
    let artifact: serde_json::Value =
        serde_json::from_slice(&std::fs::read(artifact_path).expect("immutable original bytes"))
            .expect("original artifact");
    let manifest = std::fs::read_to_string(manifest_path).expect("verified original manifest");
    let selected = artifact["units"]
        .as_array()
        .expect("original units")
        .iter()
        .filter(|unit| unit["language"].as_str() == Some("rust"))
        .map(|unit| {
            assert_eq!(unit["source_complete"].as_bool(), Some(true));
            (
                unit["path"].as_str().expect("original path"),
                unit["source"].as_str().expect("original source"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 20);
    let analysis = local_alias_analysis(&selected, &manifest);
    assert_eq!(
        serde_json::to_value(&analysis.publication().namespace).expect("owner"),
        artifact["owner"]
    );
    for (name, module) in [
        ("Deserialize", "de"),
        ("Deserializer", "de"),
        ("Serialize", "ser"),
        ("Serializer", "ser"),
    ] {
        assert_local_alias(analysis.publication(), name, module);
    }
}

fn external_alias_analysis(
    target: &rift_protocol::index::PackagePublication,
    selected: &[(&str, &str)],
    manifest: &str,
    include_target: bool,
) -> crate::PackageAnalysis {
    external_crate_analysis(
        target,
        selected,
        manifest,
        include_target.then_some("serde_core"),
    )
}

fn external_crate_analysis(
    target: &rift_protocol::index::PackagePublication,
    selected: &[(&str, &str)],
    manifest: &str,
    binding: Option<&str>,
) -> crate::PackageAnalysis {
    let package = PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "serde".to_owned(),
        version: "1.0.228".to_owned(),
    };
    let owner = package.namespace().expect("source owner");
    let origin = crate::analyzer::fixture::origin(&package);
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let paths = selected
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("original path"))
        .collect::<Vec<_>>();
    let selected_keys = selected
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .zip(selected)
        .zip(&selected_keys)
        .map(|((path, (_, text)), key)| keyed(path, text, key))
        .collect::<Vec<_>>();
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest_key = crate::test_capture::captured_key(manifest);
    let metadata = keyed(&manifest_path, manifest, &manifest_key);
    let context = [metadata];
    let root = *files
        .iter()
        .find(|file| file.path().as_str() == "src/lib.rs")
        .expect("root");
    let rift_protocol::identity::SymbolNamespace::Package {
        manager,
        registry,
        name,
    } = &target.namespace
    else {
        panic!("released package target");
    };
    let version = target.revision.release_version().expect("package release");
    let target_origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: manager.clone(),
                registry: registry.clone(),
                name: name.clone(),
                version: version.to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("target origin");
    let target_records = target
        .units
        .iter()
        .map(|unit| {
            (
                ProjectPath::new(unit.path.0.as_str()).expect("admitted target path"),
                rift_core::SourceUnitId::parse(unit.unit.as_str()).expect("admitted target unit"),
                crate::test_capture::captured_key(&unit.source),
            )
        })
        .collect::<Vec<_>>();
    let target_sources = target
        .units
        .iter()
        .zip(&target_records)
        .map(|(unit, (path, source_unit, key))| {
            keyed(path, &unit.source, key)
                .with_source_unit(source_unit, &target_origin)
                .expect("original target source")
        })
        .collect::<Vec<_>>();
    let dependency =
        binding.map(|name| crate::PackageDependency::new(name, metadata, target, &target_sources));
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(128, 32 * 1024 * 1024),
    )
    .expect("bounded source")
    .with_framework_context(&context, &[])
    .expect("source manifest")
    .with_library(&owner, metadata, root)
    .expect("source library");
    let input = input
        .with_dependencies(dependency.as_slice())
        .expect("admitted dependencies");
    crate::PackageAnalyzer::analyze(input, 1).expect("checked external binding")
}

fn assert_external_alias(publication: &rift_protocol::index::PackagePublication, name: &str) {
    let alias = format!("rift://symbol/rust/serde#{name}");
    let target = format!("rift://symbol/rust/serde_core#{name}");
    let object = publication
        .objects
        .iter()
        .find(|object| object.fqdn.as_ref().is_some_and(|id| id.as_str() == alias))
        .expect("original public reexport");
    assert!(
        object
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Alias)
    );
    assert_eq!(
        object
            .origin
            .package
            .as_ref()
            .expect("package origin")
            .namespace()
            .expect("source owner"),
        publication.namespace
    );
    let binding = publication
        .declarations
        .iter()
        .find(|row| Some(&row.symbol) == object.fqdn.as_ref())
        .expect("source binding");
    assert!(binding.public && binding.source_complete);
    let unit = publication
        .units
        .iter()
        .find(|unit| unit.unit == binding.unit)
        .expect("source unit");
    assert_eq!(
        unit.source.get(
            usize::try_from(binding.range.start).expect("start")
                ..usize::try_from(binding.range.end).expect("end")
        ),
        Some(binding.source.as_str())
    );
    assert!(binding.source.contains("pub use serde_core"));
    let edge = publication
        .edges
        .iter()
        .find(|edge| {
            Some(&edge.from) == object.fqdn.as_ref()
                && edge.kind.0 == rift_protocol::read::EdgeKind::Aliases.as_ref()
        })
        .expect("explicit target binding");
    assert_eq!(edge.to.as_str(), target);
    assert_eq!(
        edge.occurrence.as_ref().expect("original occurrence").unit,
        binding.unit
    );
    assert_eq!(
        edge.occurrence.as_ref().expect("original occurrence").range,
        binding.range
    );
    assert!(
        !publication
            .objects
            .iter()
            .any(|object| object.fqdn.as_ref().is_some_and(|id| id.as_str() == target))
    );
    assert!(
        !publication
            .units
            .iter()
            .any(|unit| unit.unit.as_str().contains("serde_core@"))
    );
}

#[test]
fn external_public_reexports_keep_original_alias_chain_and_defining_owner() {
    let target = local_alias_analysis(
        &[
            (
                "src/lib.rs",
                "pub mod ser;\npub use crate::ser::Serialize;\n",
            ),
            ("src/ser.rs", "pub trait Serialize {}\n"),
        ],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    let source = external_alias_analysis(
        target.publication(),
        &[("src/lib.rs", "pub use serde_core::Serialize;\n")],
        "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n",
        true,
    );
    assert_external_alias(source.publication(), "Serialize");
    assert!(
        target.publication().edges.iter().any(|edge| edge
            .from
            .as_str()
            .ends_with("/serde_core#Serialize")
            && edge.to.as_str().ends_with("/serde_core/ser#Serialize"))
    );
}

/// A `pub use` path that starts at a child module, without `crate::` or
/// `self::`, names that module's item, and an `as` rename gives the alias
/// its own name.
#[test]
fn relative_public_reexports_alias_the_child_module_item() {
    let target = local_alias_analysis(
        &[
            (
                "src/lib.rs",
                "mod shapes;\npub use shapes::Circle as Round;\npub use shapes::Square;\n",
            ),
            ("src/shapes.rs", "pub struct Circle;\npub struct Square;\n"),
        ],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    for (alias, item) in [
        ("/serde_core#Round", "/serde_core/shapes#Circle"),
        ("/serde_core#Square", "/serde_core/shapes#Square"),
    ] {
        assert!(
            target.publication().edges.iter().any(|edge| edge
                .from
                .as_str()
                .ends_with(alias)
                && edge.to.as_str().ends_with(item)),
            "alias {alias} must target {item}"
        );
    }
}

#[test]
fn rust_public_reexports_keep_rust_identity_in_a_mixed_workspace() {
    let path = ProjectPath::new("src/lib.rs").expect("source path");
    let text = "mod shapes { pub struct Circle; }\npub use shapes::Circle as Round;\n";
    let source_key = crate::test_capture::captured_key(text);
    let files = [keyed(&path, text, &source_key)];
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest_key = crate::test_capture::captured_key(MANIFEST);
    let metadata = [keyed(&manifest_path, MANIFEST, &manifest_key)];
    let owner = SymbolNamespace::Local;
    let language = rift_syntax::ShippedLanguage::Toml.language();
    let limits = rift_syntax::SyntaxLimits::default();
    let input = ModulePlacementInput::workspace(
        &owner,
        &language,
        &files,
        &metadata,
        &[],
        (2, 4096, limits),
    )
    .expect("mixed workspace");
    let syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&source_key),
            },
            limits,
        )
        .expect("Rust syntax")
        .into_facts();
    let selected = [super::super::SelectedFile {
        path: &path,
        source: text,
        syntax: &syntax,
        identity: source_key.clone(),
    }];
    let prepared = super::prepare(&input, &selected);
    assert_eq!(prepared.exports.len(), 1);
    assert_eq!(
        prepared.exports[0].identity.as_str(),
        "rift://symbol/rust/crate_root#Round"
    );
    assert_eq!(
        prepared.exports[0].target.as_str(),
        "rift://symbol/rust/crate_root/shapes#Circle"
    );
}

#[test]
fn public_reexports_resolve_only_one_public_declaration_per_target() {
    let path = ProjectPath::new("src/lib.rs").expect("source path");
    let text = "mod shapes { pub struct Circle; pub struct Square; struct Hidden; pub fn twice() {} pub fn twice() {} }\npub use shapes::Circle as Round;\npub use shapes::Square;\npub use shapes::Hidden;\npub use shapes::twice;\npub use shapes::Circle as Disc;\n";
    let source_key = crate::test_capture::captured_key(text);
    let files = [keyed(&path, text, &source_key)];
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest_key = crate::test_capture::captured_key(MANIFEST);
    let metadata = [keyed(&manifest_path, MANIFEST, &manifest_key)];
    let owner = SymbolNamespace::Local;
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let limits = rift_syntax::SyntaxLimits::default();
    let input = ModulePlacementInput::workspace(
        &owner,
        &language,
        &files,
        &metadata,
        &[],
        (2, 4096, limits),
    )
    .expect("workspace");
    let syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&source_key),
            },
            limits,
        )
        .expect("Rust syntax")
        .into_facts();
    let selected = [super::super::SelectedFile {
        path: &path,
        source: text,
        syntax: &syntax,
        identity: source_key.clone(),
    }];
    let prepared = super::prepare(&input, &selected);
    let exports = prepared
        .exports
        .iter()
        .map(|export| (export.identity.as_str(), export.target.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        exports,
        [
            (
                "rift://symbol/rust/crate_root#Round",
                "rift://symbol/rust/crate_root/shapes#Circle"
            ),
            (
                "rift://symbol/rust/crate_root#Square",
                "rift://symbol/rust/crate_root/shapes#Square"
            ),
            (
                "rift://symbol/rust/crate_root#Disc",
                "rift://symbol/rust/crate_root/shapes#Circle"
            ),
        ],
        "a private target and a target two declarations share stay unresolved"
    );
}

#[test]
fn public_reexports_remain_when_an_external_crate_is_declared() {
    let target = local_alias_analysis(
        &[
            (
                "src/lib.rs",
                "mod shapes;\npub use shapes::Circle as Round;\nextern crate core;\n",
            ),
            ("src/shapes.rs", "pub struct Circle;\n"),
        ],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    assert!(
        target.publication().edges.iter().any(|edge| edge
            .from
            .as_str()
            .ends_with("/serde_core#Round")
            && edge.to.as_str().ends_with("/serde_core/shapes#Circle"))
    );
}

#[test]
fn rust_module_name_keeps_an_absolute_dependency_reexport() {
    use rift_protocol::read::EdgeKind;

    let target = local_alias_analysis(
        &[("src/lib.rs", "pub trait Serialize {}")],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\nname='serde'\npath='src/lib.rs'\n",
    );
    let analysis = external_alias_analysis(
        target.publication(),
        &[(
            "src/lib.rs",
            "mod serde { pub fn helper() {} } pub use ::serde::Serialize;",
        )],
        "[package]\nname='serde'\nversion='1.0.228'\nedition='2021'\n[lib]\nname='base'\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n",
        true,
    );
    assert!(
        analysis.publication().edges.iter().any(|edge| {
            edge.kinds.contains(&EdgeKind::Aliases)
                && edge.from.as_str() == "rift://symbol/rust/base#Serialize"
                && edge.to.as_str() == "rift://symbol/rust/serde#Serialize"
        }),
        "{:?}",
        analysis.publication().edges
    );
}

#[test]
fn dependency_library_names_and_explicit_renames_choose_the_same_export() {
    use rift_protocol::read::{EdgeDerivation, EdgeKind};

    let target = local_alias_analysis(
        &[("src/lib.rs", "pub fn run() {}")],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\nname='engine'\npath='src/lib.rs'\n",
    );
    for (key, selector, binding) in [
        ("serde_core", "'=1.0.228'", "engine"),
        (
            "my-api",
            "{package='serde_core',version='=1.0.228'}",
            "my_api",
        ),
    ] {
        let manifest = format!(
            "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\n{key}={selector}\n"
        );
        let text = format!(
            "pub use {binding}::run as exported; pub fn consumer() {{ {binding}::run(); }}"
        );
        let analysis = external_crate_analysis(
            target.publication(),
            &[("src/lib.rs", &text)],
            &manifest,
            Some(key),
        );
        let edges = &analysis.publication().edges;
        let run = "rift://symbol/rust/engine#run";
        let call = edges
            .iter()
            .find(|edge| {
                edge.kinds.contains(&EdgeKind::Calls)
                    && edge.from.as_str() == "rift://symbol/rust/serde#consumer"
            })
            .expect("dependency call");
        assert_eq!(call.to.as_str(), run);
        assert_eq!(call.derivation, EdgeDerivation::Resolution);
        assert!(call.target_source.is_some());
        assert_eq!(
            call.target_revision.as_ref(),
            Some(&target.publication().revision)
        );
        assert!(
            edges.iter().any(|edge| {
                edge.kinds.contains(&EdgeKind::Aliases)
                    && edge.from.as_str() == "rift://symbol/rust/serde#exported"
                    && edge.to.as_str() == run
            }),
            "{binding} re-export"
        );
    }
}

/// A package's calls, heritage, and type uses into a dependency and the standard library
/// are published as edges to the other owner. An admitted dependency publication supplies
/// the defining identity; without one the edge names the spelled public path.
#[test]
fn package_edges_reach_dependency_and_standard_library_owners() {
    use rift_protocol::read::{EdgeDerivation, EdgeKind};
    let target = local_alias_analysis(
        &[
            ("src/lib.rs", "pub mod ser;\npub use crate::ser::encode;\n"),
            ("src/ser.rs", "pub trait Serialize {}\npub fn encode() {}\n"),
        ],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    let text = "use serde_core::encode;\npub struct Wrapper;\n\
                impl serde_core::ser::Serialize for Wrapper {}\n\
                pub fn run() -> Vec<u8> { encode(); Vec::new() }\n";
    let manifest = "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n";
    let edges = |admitted: bool| {
        let source = external_alias_analysis(
            target.publication(),
            &[("src/lib.rs", text)],
            manifest,
            admitted,
        );
        source
            .publication()
            .edges
            .iter()
            .filter(|edge| !edge.to.as_str().contains("/serde/rust/"))
            .map(|edge| {
                (
                    SymbolAddress::parse(edge.from.as_str())
                        .expect("source identity")
                        .qualified_path()
                        .last()
                        .expect("source name")
                        .clone(),
                    edge.kinds.clone(),
                    edge.to.as_str().to_owned(),
                    edge.derivation,
                )
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    let run = "run".to_owned();
    let core = "rift://symbol/rust/serde_core";
    let declared = edges(true);
    for expected in [
        (
            run.clone(),
            vec![EdgeKind::Calls],
            format!("{core}/ser#encode"),
            EdgeDerivation::Resolution,
        ),
        (
            run.clone(),
            vec![EdgeKind::Calls],
            "rift://symbol/rust/alloc/vec#Vec/new".to_owned(),
            EdgeDerivation::Syntax,
        ),
        (
            "Wrapper".to_owned(),
            vec![EdgeKind::Implements],
            format!("{core}/ser#Serialize"),
            EdgeDerivation::Resolution,
        ),
    ] {
        assert!(
            declared.contains(&expected),
            "{expected:?} not in {declared:#?}"
        );
    }
    let spelled = edges(false);
    for target in [
        format!("{core}#encode"),
        "rift://symbol/rust/alloc/vec#Vec/new".to_owned(),
    ] {
        assert!(spelled.contains(&(
            run.clone(),
            vec![EdgeKind::Calls],
            target,
            EdgeDerivation::Syntax
        )));
    }
    assert!(
        spelled
            .iter()
            .all(|(_, _, target, _)| target != &format!("{core}/ser#Serialize"))
    );
}

#[test]
fn external_public_reexports_without_admitted_target_remain_unresolved() {
    let target = local_alias_analysis(
        &[("src/lib.rs", "pub trait Serialize {}\n")],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    let source = external_alias_analysis(
        target.publication(),
        &[("src/lib.rs", "pub use serde_core::Serialize;\n")],
        "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n",
        false,
    );
    assert!(!source.publication().objects.iter().any(|object| {
        object
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Alias)
    }));
}

#[test]
fn external_public_reexports_refuse_missing_target_and_opaque_source() {
    let target = local_alias_analysis(
        &[("src/lib.rs", "pub trait Other {}\n")],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    for text in [
        "pub use serde_core::Serialize;\n",
        "unknown! { pub use serde_core::Other; }\n",
    ] {
        let source = external_alias_analysis(
            target.publication(),
            &[("src/lib.rs", text)],
            "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n",
            true,
        );
        assert!(!source.publication().objects.iter().any(|object| {
            object
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Alias)
        }));
    }
}

#[test]
#[ignore = "requires immutable original Serde and serde_core artifacts and verified manifests"]
fn cold_serde_original_public_reexports_keep_serde_core_owner() {
    let core_artifact: serde_json::Value = serde_json::from_slice(
        &std::fs::read(std::env::var("RIFT_COLD_SERDE_CORE_ARTIFACT").expect("target artifact"))
            .expect("original target bytes"),
    )
    .expect("target artifact");
    let core_manifest = std::fs::read_to_string(
        std::env::var("RIFT_COLD_SERDE_CORE_MANIFEST").expect("target manifest"),
    )
    .expect("original target manifest");
    let target_files = core_artifact["units"]
        .as_array()
        .expect("target units")
        .iter()
        .filter(|unit| unit["language"].as_str() == Some("rust"))
        .map(|unit| {
            assert_eq!(unit["source_complete"].as_bool(), Some(true));
            (
                unit["path"].as_str().expect("target path"),
                unit["source"].as_str().expect("target source"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(target_files.len(), 20);
    let target = local_alias_analysis(&target_files, &core_manifest);
    for (name, module) in [("Deserialize", "de"), ("Serialize", "ser")] {
        assert_local_alias(target.publication(), name, module);
    }
    let artifact: serde_json::Value = serde_json::from_slice(
        &std::fs::read(std::env::var("RIFT_COLD_SERDE_ARTIFACT").expect("source artifact"))
            .expect("original source bytes"),
    )
    .expect("source artifact");
    let manifest = std::fs::read_to_string(
        std::env::var("RIFT_COLD_SERDE_MANIFEST").expect("source manifest"),
    )
    .expect("original source manifest");
    let selected = artifact["units"]
        .as_array()
        .expect("source units")
        .iter()
        .filter(|unit| unit["language"].as_str() == Some("rust"))
        .map(|unit| {
            assert_eq!(unit["source_complete"].as_bool(), Some(true));
            (
                unit["path"].as_str().expect("source path"),
                unit["source"].as_str().expect("source bytes"),
            )
        })
        .collect::<Vec<_>>();
    let source = external_alias_analysis(target.publication(), &selected, &manifest, true);
    assert_eq!(
        serde_json::to_value(&source.publication().namespace).expect("source owner"),
        artifact["owner"]
    );
    for name in ["Deserialize", "Serialize"] {
        assert_external_alias(source.publication(), name);
    }
}

#[test]
fn build_scripts_and_files_no_target_reaches_sit_outside_namespaces() {
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("selected project origin");
    let manifest = "[package]\nname='app'\nversion='1.0.0'\nedition='2021'\n\
                    build='scripts/generate.rs'\n[[test]]\nname='checks'\npath='checks/all.rs'\n[[bin]]\nname='named'\n";
    let prepared = prepared_for_context(
        &[
            ("Cargo.toml", "[workspace]\nmembers=['crates/*']\n"),
            ("crates/app/Cargo.toml", manifest),
            ("crates/broken/Cargo.toml", "[package\nname='broken'\n"),
        ],
        &[
            ("crates/app/src/lib.rs", "pub mod shared;\n"),
            ("crates/app/src/shared.rs", "pub fn shared() {}\n"),
            (
                "crates/app/src/main.rs",
                "mod cli;\nmod shared;\nfn main() {}\n",
            ),
            ("crates/app/src/cli.rs", "mod flags;\npub fn run() {}\n"),
            ("crates/app/src/cli/flags.rs", "pub fn parse() {}\n"),
            ("crates/app/src/bin/named.rs", "fn main() {}\n"),
            (
                "crates/app/src/bin/tool/main.rs",
                "mod helper;\nfn main() {}\n",
            ),
            ("crates/app/src/bin/tool/helper.rs", "pub fn help() {}\n"),
            ("crates/app/src/bin/tool/unused.rs", "pub fn unused() {}\n"),
            ("crates/app/benches/deep/nested/main.rs", "fn main() {}\n"),
            ("crates/app/scripts/generate.rs", "fn main() {}\n"),
            ("crates/app/checks/all.rs", "fn checks() {}\n"),
            ("crates/app/build.rs", "fn main() {}\n"),
            ("crates/app/src/orphan.rs", "pub fn orphan() {}\n"),
            ("crates/broken/src/main.rs", "fn main() {}\n"),
        ],
        None,
        false,
        &SymbolNamespace::Local,
        &origin,
        false,
    );
    assert_eq!(
        prepared
            .outside_modules
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "crates/app/benches/deep/nested/main.rs",
            "crates/app/build.rs",
            "crates/app/scripts/generate.rs",
            "crates/app/src/bin/tool/unused.rs",
            "crates/app/src/orphan.rs",
            "crates/broken/src/main.rs",
        ]
    );
    for (path, name, address) in [
        ("crates/app/src/shared.rs", "shared", "app/shared#shared"),
        ("crates/app/src/main.rs", "main", "app#main"),
        (
            "crates/app/src/cli/flags.rs",
            "parse",
            "app/cli/flags#parse",
        ),
        ("crates/app/src/bin/named.rs", "main", "named#main"),
        (
            "crates/app/src/bin/tool/helper.rs",
            "help",
            "tool/helper#help",
        ),
        ("crates/app/checks/all.rs", "checks", "checks#checks"),
    ] {
        assert_eq!(
            prepared.anchors[path][name].as_str(),
            format!("rift://symbol/rust/{address}"),
            "{path}"
        );
    }
}

fn prepared_project(manifest: &str, selected: &[(&str, &str)]) -> super::super::PreparedModule {
    prepared_workspace(&[("Cargo.toml", manifest)], selected)
}

/// The placement of the Rust files of a project with several manifests.
fn prepared_workspace(
    manifests: &[(&str, &str)],
    selected: &[(&str, &str)],
) -> super::super::PreparedModule {
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("selected project origin");
    prepared_for_context(
        manifests,
        selected,
        None,
        false,
        &SymbolNamespace::Local,
        &origin,
        false,
    )
}

fn assert_addresses(prepared: &super::super::PreparedModule, expected: &[(&str, &str, &str)]) {
    for (path, name, address) in expected {
        assert_eq!(
            prepared
                .anchors
                .get(*path)
                .and_then(|anchors| anchors.get(*name))
                .map(SymbolAddress::as_str),
            Some(format!("rift://symbol/rust/{address}").as_str()),
            "{path} {name}"
        );
    }
}

#[test]
fn a_package_with_only_a_binary_addresses_every_declaration() {
    let prepared = prepared_project(
        "[package]\nname='example-project'\nversion='0.1.0'\n",
        &[
            (
                "src/main.rs",
                "mod cli;\nstruct Root;\nimpl Root { fn path(&self) {} }\n\
                 fn print_root() {}\nfn main() { print_root(); }\n",
            ),
            (
                "src/cli.rs",
                "pub enum Command { Run }\npub fn parse() {}\n",
            ),
        ],
    );
    assert!(prepared.outside_modules.is_empty());
    assert_eq!(prepared.anchors["src/main.rs"].len(), 5);
    assert_addresses(
        &prepared,
        &[
            ("src/main.rs", "cli", "example_project/cli"),
            ("src/main.rs", "Root", "example_project#Root"),
            ("src/main.rs", "Root::path", "example_project#Root/path"),
            ("src/main.rs", "print_root", "example_project#print_root"),
            ("src/main.rs", "main", "example_project#main"),
            ("src/cli.rs", "Command", "example_project/cli#Command"),
            ("src/cli.rs", "parse", "example_project/cli#parse"),
        ],
    );
    assert_eq!(prepared.rust_crates["src/cli.rs"], "example_project");
}

#[test]
fn each_target_kind_takes_the_crate_name_cargo_gives_it() {
    let prepared = prepared_project(
        "[package]\nname='example-project'\nversion='0.1.0'\n",
        &[
            ("src/main.rs", "fn main() {}"),
            ("src/bin/tool.rs", "fn main() {}"),
            ("src/bin/split-tool/main.rs", "mod part;\nfn main() {}"),
            ("src/bin/split-tool/part.rs", "pub fn part() {}"),
            ("tests/it.rs", "#[test]\nfn works() {}"),
            ("examples/demo.rs", "fn main() {}"),
            ("benches/speed.rs", "fn measure() {}"),
        ],
    );
    assert!(prepared.outside_modules.is_empty());
    assert_addresses(
        &prepared,
        &[
            ("src/main.rs", "main", "example_project#main"),
            ("src/bin/tool.rs", "main", "tool#main"),
            ("src/bin/split-tool/main.rs", "main", "split_tool#main"),
            ("src/bin/split-tool/part.rs", "part", "split_tool/part#part"),
            ("tests/it.rs", "works", "it#works"),
            ("examples/demo.rs", "main", "demo#main"),
            ("benches/speed.rs", "measure", "speed#measure"),
        ],
    );
}

#[test]
fn manifest_targets_name_their_roots_and_turn_discovery_off() {
    let manifest = "[package]\nname='app'\nversion='0.1.0'\nautotests=false\n\
                    [[bin]]\nname='cli-tool'\npath='front/cli.rs'\n\
                    [[example]]\nname='walk'\n\
                    [[bench]]\nname='app'\npath='benches/main.rs'\n";
    let prepared = prepared_project(
        manifest,
        &[
            ("front/cli.rs", "fn main() {}"),
            ("examples/walk/main.rs", "fn main() {}"),
            ("benches/main.rs", "fn measure() {}"),
            ("tests/skipped.rs", "fn skipped() {}"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("front/cli.rs", "main", "cli_tool#main"),
            ("examples/walk/main.rs", "main", "walk#main"),
            ("benches/main.rs", "measure", "app#measure"),
        ],
    );
    assert!(!prepared.anchors.contains_key("tests/skipped.rs"));
    assert_eq!(
        prepared.outside_modules.into_iter().collect::<Vec<_>>(),
        ["tests/skipped.rs"]
    );
}

#[test]
fn a_library_and_a_binary_of_one_name_give_one_symbol_two_sources() {
    let prepared = prepared_project(
        "[package]\nname='example-project'\nversion='0.1.0'\n",
        &[
            ("src/lib.rs", "pub mod shared;\npub fn run() {}\n"),
            (
                "src/main.rs",
                "mod shared;\nfn run() {}\nfn main() { println!(\"run\"); }\n",
            ),
            ("src/shared.rs", "pub struct Sender;\n"),
            ("fixtures/orphan.rs", "pub struct Orphan;\n"),
        ],
    );
    assert_eq!(
        prepared.outside_modules.iter().collect::<Vec<_>>(),
        ["fixtures/orphan.rs"]
    );
    assert_addresses(
        &prepared,
        &[
            ("src/lib.rs", "run", "example_project#run"),
            ("src/main.rs", "run", "example_project#run"),
            ("src/main.rs", "main", "example_project#main"),
            ("src/shared.rs", "Sender", "example_project/shared#Sender"),
        ],
    );
}

#[test]
fn a_binary_keeps_a_module_its_library_reaches_under_the_library_name() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n[lib]\nname='engine'\n",
        &[
            ("src/lib.rs", "pub mod shared;\n"),
            ("src/main.rs", "mod shared;\nfn main() {}\n"),
            ("src/shared.rs", "pub struct Sender;\n"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("src/main.rs", "main", "app#main"),
            ("src/shared.rs", "Sender", "engine/shared#Sender"),
        ],
    );
    assert_projected(&prepared, "src/shared.rs", "Sender", &["app/shared#Sender"]);
    assert_eq!(prepared.rust_crates["src/shared.rs"], "engine");
}

#[test]
fn targets_of_one_crate_name_share_the_namespace_of_a_module_both_declare() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n\
         [[example]]\nname='suite'\npath='demos/suite.rs'\n",
        &[
            ("tests/suite.rs", "mod common;\nfn check() {}\n"),
            (
                "demos/suite.rs",
                "#[path = \"../tests/common/mod.rs\"]\nmod common;\nfn main() {}\n",
            ),
            ("tests/common/mod.rs", "pub fn helper() {}\n"),
        ],
    );
    assert!(prepared.outside_modules.is_empty());
    assert_addresses(
        &prepared,
        &[
            ("tests/suite.rs", "check", "suite#check"),
            ("demos/suite.rs", "main", "suite#main"),
            ("tests/common/mod.rs", "helper", "suite/common#helper"),
        ],
    );
}

#[test]
fn an_edition_2015_package_that_declares_a_target_discovers_none_of_its_kind() {
    let files = [
        ("src/main.rs", "fn main() {}"),
        ("src/tool.rs", "fn main() {}"),
        ("src/bin/extra.rs", "fn main() {}"),
        ("tests/it.rs", "fn works() {}"),
    ];
    let declared = "[[bin]]\nname='tool'\npath='src/tool.rs'\n";
    let prepared = prepared_project(
        &format!("[package]\nname='app'\nversion='0.1.0'\n{declared}"),
        &files,
    );
    assert_addresses(
        &prepared,
        &[
            ("src/tool.rs", "main", "tool#main"),
            ("tests/it.rs", "works", "it#works"),
        ],
    );
    for path in ["src/main.rs", "src/bin/extra.rs"] {
        assert!(!prepared.anchors.contains_key(path), "{path}");
    }
    for package in [
        "[package]\nname='app'\nversion='0.1.0'\nautobins=true\n",
        "[package]\nname='app'\nversion='0.1.0'\nedition='2018'\n",
    ] {
        let prepared = prepared_project(&format!("{package}{declared}"), &files);
        assert_addresses(
            &prepared,
            &[
                ("src/tool.rs", "main", "tool#main"),
                ("src/main.rs", "main", "app#main"),
                ("src/bin/extra.rs", "main", "extra#main"),
            ],
        );
    }
}

#[test]
fn a_target_at_a_path_no_build_script_uses_keeps_its_namespace() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\nbuild=false\n\
         [[bin]]\nname='tool'\npath='build.rs'\n",
        &[("build.rs", "fn main() {}")],
    );
    assert_addresses(&prepared, &[("build.rs", "main", "tool#main")]);
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n\
         build='tools/generate.rs'\n[[bin]]\nname='gen'\npath='build.rs'\n",
        &[
            ("build.rs", "fn main() {}"),
            ("tools/generate.rs", "fn main() {}"),
        ],
    );
    assert_addresses(&prepared, &[("build.rs", "main", "gen#main")]);
    assert!(!prepared.anchors.contains_key("tools/generate.rs"));
    assert_eq!(
        prepared.outside_modules.into_iter().collect::<Vec<_>>(),
        ["tools/generate.rs"]
    );
}

/// The addresses the projections of `path` give to the declaration `name`.
fn projected_addresses(
    prepared: &super::super::PreparedModule,
    path: &str,
    name: &str,
) -> Vec<String> {
    prepared
        .shared_rust_modules
        .get(path)
        .into_iter()
        .flatten()
        .filter_map(|projection| projection.anchors().get(name))
        .map(|address| address.as_str().to_owned())
        .collect()
}

fn assert_projected(
    prepared: &super::super::PreparedModule,
    path: &str,
    name: &str,
    expected: &[&str],
) {
    assert_eq!(
        projected_addresses(prepared, path, name),
        expected
            .iter()
            .map(|address| format!("rift://symbol/rust/{address}"))
            .collect::<Vec<_>>(),
        "{path} {name}"
    );
}

#[test]
fn a_module_two_targets_declare_under_two_paths_has_an_address_in_each() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            ("tests/first.rs", "mod common;\nfn first() {}\n"),
            ("tests/second.rs", "mod common;\nfn second() {}\n"),
            (
                "tests/common/mod.rs",
                "pub mod fixtures;\npub fn helper() {}\n",
            ),
            ("tests/common/fixtures.rs", "pub struct Fixture;\n"),
        ],
    );
    assert!(prepared.outside_modules.is_empty());
    assert_addresses(
        &prepared,
        &[
            ("tests/first.rs", "first", "first#first"),
            ("tests/second.rs", "second", "second#second"),
        ],
    );
    assert_projected(
        &prepared,
        "tests/common/mod.rs",
        "helper",
        &["first/common#helper", "second/common#helper"],
    );
    assert_projected(
        &prepared,
        "tests/common/mod.rs",
        "fixtures",
        &["first/common/fixtures", "second/common/fixtures"],
    );
    assert_projected(
        &prepared,
        "tests/common/fixtures.rs",
        "Fixture",
        &[
            "first/common/fixtures#Fixture",
            "second/common/fixtures#Fixture",
        ],
    );
}

#[test]
fn a_library_module_used_as_a_target_root_keeps_its_library_address() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n[lib]\nname='engine'\n\
         [[bin]]\nname='tool'\npath='src/tool.rs'\n",
        &[
            ("src/lib.rs", "pub mod tool;\n"),
            ("src/tool.rs", "pub fn run() {}\nfn main() {}\n"),
        ],
    );
    assert_addresses(&prepared, &[("src/tool.rs", "run", "engine/tool#run")]);
    assert_projected(&prepared, "src/tool.rs", "run", &["tool#run"]);
}

#[test]
fn a_module_two_library_routes_and_a_binary_reach_has_every_address() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n[lib]\nname='engine'\n",
        &[
            (
                "src/lib.rs",
                "#[path = \"common/mod.rs\"]\npub mod first;\n\
                 #[path = \"common/mod.rs\"]\npub mod second;\n",
            ),
            (
                "src/main.rs",
                "#[path = \"common/mod.rs\"]\nmod common;\nfn main() {}\n",
            ),
            (
                "src/common/mod.rs",
                "pub mod child;\nthread_local! { static VALUE: u8 = 0; }\npub struct Sender;\n",
            ),
            ("src/common/child.rs", "pub struct Leaf;\n"),
        ],
    );
    let mut senders = projected_addresses(&prepared, "src/common/mod.rs", "Sender");
    senders.sort();
    assert_eq!(
        senders,
        [
            "rift://symbol/rust/app/common#Sender",
            "rift://symbol/rust/engine/second#Sender",
        ]
    );
    let mut leaves = projected_addresses(&prepared, "src/common/child.rs", "Leaf");
    leaves.sort();
    assert_eq!(
        leaves,
        [
            "rift://symbol/rust/app/common/child#Leaf",
            "rift://symbol/rust/engine/second/child#Leaf",
        ]
    );
    assert_addresses(
        &prepared,
        &[
            ("src/common/mod.rs", "Sender", "engine/first#Sender"),
            ("src/common/child.rs", "Leaf", "engine/first/child#Leaf"),
        ],
    );
}

#[test]
fn a_file_a_plain_and_a_written_module_name_has_an_address_at_both_paths() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            (
                "src/lib.rs",
                "pub mod deep;\npub mod one;\n#[path = \"one.rs\"]\npub mod two;\n",
            ),
            ("src/deep.rs", "pub fn go() {}\n"),
            ("src/one.rs", "pub mod below;\npub struct Kept;\n"),
            ("src/one/below.rs", "pub struct Leaf;\n"),
            ("src/below.rs", "pub struct Beside;\n"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("src/deep.rs", "go", "app/deep#go"),
            ("src/one.rs", "Kept", "app/one#Kept"),
            ("src/one/below.rs", "Leaf", "app/one/below#Leaf"),
        ],
    );
    assert_projected(&prepared, "src/one.rs", "Kept", &["app/two#Kept"]);
    assert_addresses(
        &prepared,
        &[("src/below.rs", "Beside", "app/two/below#Beside")],
    );
}

#[test]
fn a_file_two_libraries_name_has_an_address_in_each() {
    let prepared = prepared_workspace(
        &[
            ("Cargo.toml", "[workspace]\nmembers=['left','left/right']\n"),
            (
                "left/Cargo.toml",
                "[package]\nname='left'\nversion='0.1.0'\n[lib]\npath='lib.rs'\n",
            ),
            (
                "left/right/Cargo.toml",
                "[package]\nname='right'\nversion='0.1.0'\n",
            ),
        ],
        &[
            (
                "left/lib.rs",
                "#[path = \"right/src/shared.rs\"]\nmod taken;\npub struct Left;\n",
            ),
            ("left/right/src/lib.rs", "mod shared;\npub struct Right;\n"),
            ("left/right/src/shared.rs", "pub struct Kept;\n"),
        ],
    );
    let own = |path: &str, name: &str| {
        let address = prepared.anchors[path][name].as_str().to_owned();
        (address, projected_addresses(&prepared, path, name))
    };
    assert_eq!(own("left/lib.rs", "Left").0, "rift://symbol/rust/left#Left");
    assert_eq!(
        own("left/right/src/lib.rs", "Right").0,
        "rift://symbol/rust/right#Right"
    );
    let (kept, mut both) = own("left/right/src/shared.rs", "Kept");
    both.push(kept);
    both.sort();
    assert_eq!(
        both,
        [
            "rift://symbol/rust/left/taken#Kept",
            "rift://symbol/rust/right/shared#Kept",
        ]
    );
}

#[test]
fn a_path_attribute_that_leaves_its_folder_places_the_file_it_names() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            (
                "src/bin/other.rs",
                "#[path = \"../tool.rs\"]\nmod tool;\nfn main() { tool::one(); }\n",
            ),
            ("src/tool.rs", "pub fn one() -> i32 { 1 }\n"),
            (
                "tests/checks.rs",
                "#[cfg_attr(all(), path = \"./../support/help.rs\")]\nmod help;\n",
            ),
            ("support/help.rs", "pub fn two() {}\n"),
            (
                "tests/outside.rs",
                "#[path = \"../../help.rs\"]\nmod help;\nfn kept() {}\n",
            ),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("src/tool.rs", "one", "other/tool#one"),
            ("support/help.rs", "two", "checks/help#two"),
            ("tests/outside.rs", "kept", "outside#kept"),
        ],
    );
}

#[test]
fn a_file_a_path_attribute_names_has_its_modules_beside_it() {
    // rustc reads a file a `#[path]` attribute names like a `mod.rs`. The library names
    // the same file without one, and has its modules in the folder named after it.
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n[lib]\nname='engine'\n",
        &[
            (
                "src/lib.rs",
                "mod shared;\n#[path = \"sub/odd.rs\"]\nmod renamed;\n",
            ),
            (
                "src/main.rs",
                "#[path = \"shared.rs\"]\nmod taken;\nfn main() {}\n",
            ),
            ("src/shared.rs", "pub mod leaf;\n"),
            ("src/shared/leaf.rs", "pub struct Below;\n"),
            ("src/leaf.rs", "pub struct Beside;\n"),
            (
                "src/sub/odd.rs",
                "pub mod child;\npub mod inner { pub mod deep; }\n",
            ),
            ("src/sub/child.rs", "pub struct Child;\n"),
            ("src/sub/odd/child.rs", "pub struct Unused;\n"),
            ("src/sub/inner/deep.rs", "pub struct Deep;\n"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("src/shared/leaf.rs", "Below", "engine/shared/leaf#Below"),
            ("src/leaf.rs", "Beside", "app/taken/leaf#Beside"),
            ("src/sub/child.rs", "Child", "engine/renamed/child#Child"),
            (
                "src/sub/inner/deep.rs",
                "Deep",
                "engine/renamed/inner/deep#Deep",
            ),
        ],
    );
    assert!(!prepared.anchors.contains_key("src/sub/odd/child.rs"));
}

#[test]
fn a_file_placed_under_an_open_condition_first_supplies_no_edges() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            (
                "src/lib.rs",
                "#[cfg(custom)]\nmod maybe;\n#[path = \"maybe.rs\"]\nmod sure;\n",
            ),
            ("src/maybe.rs", "pub struct Kept;\n"),
        ],
    );
    assert_addresses(&prepared, &[("src/maybe.rs", "Kept", "app/maybe#Kept")]);
    assert_projected(&prepared, "src/maybe.rs", "Kept", &["app/sure#Kept"]);
    let admitted = super::module_admission(
        &std::collections::BTreeMap::from([(
            "src/maybe.rs".to_owned(),
            vec![(
                "src/lib.rs".to_owned(),
                super::Declaring::Known(super::Admission::both(Some(true))),
            )],
        )]),
        &std::collections::BTreeSet::from(["src/maybe.rs".to_owned()]),
        1,
    );
    assert_eq!(admitted["src/maybe.rs"], super::Admission::default());
}

#[test]
fn files_that_include_each_other_through_path_attributes_have_their_first_addresses() {
    // rustc refuses the second `mod a;` as a circular module and reads the other items.
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n[lib]\nname='engine'\n",
        &[
            ("src/lib.rs", "#[path = \"a.rs\"]\npub mod a;\n"),
            ("src/main.rs", "#[path = \"a.rs\"]\nmod a;\nfn main() {}\n"),
            (
                "src/a.rs",
                "#[path = \"b.rs\"]\npub mod b;\npub struct A;\n",
            ),
            (
                "src/b.rs",
                "#[path = \"a.rs\"]\npub mod a;\npub struct B;\n",
            ),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("src/a.rs", "A", "engine/a#A"),
            ("src/b.rs", "B", "engine/a/b#B"),
        ],
    );
    assert!(!prepared.anchors.contains_key("src/main.rs"));
    assert!(prepared.shared_rust_modules.is_empty());
}

#[test]
fn a_library_with_circular_modules_leaves_the_other_members_their_addresses() {
    let prepared = prepared_workspace(
        &[
            ("Cargo.toml", "[workspace]\nmembers=['left','right']\n"),
            (
                "left/Cargo.toml",
                "[package]\nname='left'\nversion='0.1.0'\n",
            ),
            (
                "right/Cargo.toml",
                "[package]\nname='right'\nversion='0.1.0'\n",
            ),
        ],
        &[
            ("left/src/lib.rs", "mod lib;\npub mod kept;\n"),
            ("left/src/kept.rs", "pub struct Kept;\n"),
            ("right/src/lib.rs", "pub mod other;\n"),
            ("right/src/other.rs", "pub struct Other;\n"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("left/src/kept.rs", "Kept", "left/kept#Kept"),
            ("right/src/other.rs", "Other", "right/other#Other"),
        ],
    );
}

#[test]
fn a_binary_root_that_declares_itself_leaves_the_library_its_placements() {
    // The library holds `src/main.rs` at `app::main`, where `mod main;` names
    // `src/main/main.rs`. The binary root `src/main.rs` declares `mod main;` as well, which
    // names the root itself there: rustc refuses the binary alone as circular modules,
    // and the library keeps the file at `app::main`.
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            ("src/lib.rs", "mod main;\n"),
            ("src/main.rs", "pub struct Root;\nmod main;\nfn main() {}\n"),
            ("src/main/main.rs", "pub struct Leaf;\n"),
        ],
    );
    assert_addresses(&prepared, &[("src/main.rs", "Root", "app/main#Root")]);
}

#[test]
fn a_binary_root_a_module_the_library_placed_declares_leaves_the_library_its_placements() {
    // The library holds `src/c.rs` at `app::c`, and the binary root `src/main.rs` declares
    // it there as well. `src/c.rs` declares the binary root again through `#[path]`, so
    // the module tree of the binary returns to its root below a module the library walk
    // placed first: rustc refuses the binary alone as circular modules.
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            ("src/lib.rs", "mod c;\n"),
            ("src/main.rs", "pub struct Root;\nmod c;\nfn main() {}\n"),
            ("src/c.rs", "#[path = \"main.rs\"]\nmod b;\n"),
            ("src/main/c.rs", "pub struct Leaf;\n"),
        ],
    );
    assert_addresses(&prepared, &[("src/main.rs", "Root", "app/c/b#Root")]);
}

#[test]
fn a_module_five_integration_tests_declare_has_an_address_in_each() {
    let names = ["alpha", "beta", "delta", "gamma", "omega"];
    let mut files = names
        .iter()
        .map(|name| (format!("tests/{name}.rs"), "mod common;\n".to_owned()))
        .collect::<Vec<_>>();
    files.push((
        "tests/common/mod.rs".to_owned(),
        "pub fn helper() {}\n".to_owned(),
    ));
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let prepared = prepared_project("[package]\nname='app'\nversion='0.1.0'\n", &selected);
    let mut helpers = projected_addresses(&prepared, "tests/common/mod.rs", "helper");
    helpers.sort();
    assert_eq!(
        helpers,
        names.map(|name| format!("rift://symbol/rust/{name}/common#helper"))
    );
}

#[test]
fn a_module_one_target_declares_twice_and_another_once_has_every_address() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            (
                "tests/first.rs",
                "#[path = \"support/shared.rs\"]\nmod left;\n#[path = \"support/shared.rs\"]\nmod right;\n",
            ),
            (
                "tests/second.rs",
                "#[path = \"support/shared.rs\"]\nmod only;\n",
            ),
            ("tests/support/shared.rs", "pub fn helper() {}\n"),
        ],
    );
    let mut helpers = projected_addresses(&prepared, "tests/support/shared.rs", "helper");
    helpers.sort();
    assert_eq!(
        helpers,
        [
            "rift://symbol/rust/first/left#helper",
            "rift://symbol/rust/first/right#helper",
            "rift://symbol/rust/second/only#helper",
        ]
    );
}

#[test]
fn a_thread_local_static_has_an_address_in_each_placement_of_its_module() {
    let single = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[(
            "src/lib.rs",
            "thread_local! { static VALUE: u8 = 0; }\npub struct Root;\n",
        )],
    );
    assert_addresses(&single, &[("src/lib.rs", "VALUE", "app#VALUE")]);
    let binary = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[(
            "src/main.rs",
            "thread_local! { static VALUE: u8 = 0; }\nfn main() {}\n",
        )],
    );
    assert_addresses(&binary, &[("src/main.rs", "VALUE", "app#VALUE")]);
    let shared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n[lib]\nname='engine'\n",
        &[
            ("src/lib.rs", "pub mod state;\n"),
            ("src/main.rs", "mod state;\nfn main() {}\n"),
            (
                "src/state.rs",
                "thread_local! { static VALUE: u8 = 0; }\npub struct State;\n",
            ),
        ],
    );
    assert_addresses(&shared, &[("src/state.rs", "VALUE", "engine/state#VALUE")]);
    assert_projected(&shared, "src/state.rs", "VALUE", &["app/state#VALUE"]);
}

/// A library whose module tree is a diamond of `#[path]` includes `depth` levels deep: two
/// files at each level both include the two files of the next, which declare `Leaf`.
fn path_diamond(depth: usize) -> super::super::PreparedModule {
    path_diamond_with("[package]\nname='app'\nversion='0.1.0'\n", depth, &[])
}

/// The diamond of `path_diamond` in a package of `manifest` that also holds `others`.
fn path_diamond_with(
    manifest: &str,
    depth: usize,
    others: &[(&str, &str)],
) -> super::super::PreparedModule {
    let include = |level: usize| {
        format!(
            "#[path = \"l{level}.rs\"]\npub mod left;\n#[path = \"r{level}.rs\"]\npub mod right;\n"
        )
    };
    let mut files = vec![("src/lib.rs".to_owned(), include(0))];
    files.extend(
        others
            .iter()
            .map(|(path, source)| ((*path).to_owned(), (*source).to_owned())),
    );
    for level in 0..depth {
        files.push((format!("src/l{level}.rs"), include(level + 1)));
        files.push((format!("src/r{level}.rs"), include(level + 1)));
    }
    for side in ["l", "r"] {
        files.push((
            format!("src/{side}{depth}.rs"),
            "pub struct Leaf;\n".to_owned(),
        ));
    }
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    prepared_project(manifest, &selected)
}

fn diamond_leaves(prepared: &super::super::PreparedModule, path: &str) -> Vec<String> {
    let mut leaves = projected_addresses(prepared, path, "Leaf");
    leaves.push(prepared.anchors[path]["Leaf"].as_str().to_owned());
    leaves
}

#[test]
fn a_library_and_its_binary_each_walk_a_diamond_within_their_own_budget() {
    // Three levels give the leaf eight module paths per crate. The binary named after the
    // package walks the diamond again below its own module names.
    let prepared = path_diamond_with(
        "[package]\nname='app'\nversion='0.1.0'\n",
        3,
        &[(
            "src/main.rs",
            "#[path = \"l0.rs\"]\nmod first;\n#[path = \"r0.rs\"]\nmod second;\nfn main() {}\n",
        )],
    );
    let leaves = diamond_leaves(&prepared, "src/l3.rs");
    for expected in [
        "rift://symbol/rust/app/left/left/left/left#Leaf",
        "rift://symbol/rust/app/right/right/right/left#Leaf",
        "rift://symbol/rust/app/first/left/left/left#Leaf",
        "rift://symbol/rust/app/second/right/right/left#Leaf",
    ] {
        assert!(leaves.iter().any(|leaf| leaf == expected), "{expected}");
    }
    assert_eq!(leaves.len(), 16, "{leaves:?}");
}

#[test]
fn declarations_of_another_target_leave_the_budget_of_a_walk_alone() {
    // Eight levels give the leaf 256 module paths in the library. The two declarations of
    // the tool belong to its own walk, which counts its repeated module paths apart.
    let prepared = path_diamond_with(
        "[package]\nname='app'\nversion='0.1.0'\n[[bin]]\nname='tool'\npath='src/tool.rs'\n",
        8,
        &[(
            "src/tool.rs",
            "#[path = \"l8.rs\"]\nmod first;\n#[path = \"l8.rs\"]\nmod second;\nfn main() {}\n",
        )],
    );
    let leaves = diamond_leaves(&prepared, "src/l8.rs");
    assert_eq!(leaves.len(), 258, "{}", leaves.len());
    assert!(
        leaves
            .iter()
            .any(|leaf| leaf == "rift://symbol/rust/tool/second#Leaf")
    );
}

#[test]
fn a_module_a_library_and_its_binary_reach_at_nested_paths_has_both_addresses() {
    // The library holds the file at `app::shared`; the binary named after the package
    // reaches it one module below that path through another parent file. Each target is
    // its own crate, so this is no module cycle.
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            ("src/lib.rs", "#[path = \"common.rs\"]\npub mod shared;\n"),
            (
                "src/main.rs",
                "#[path = \"other.rs\"]\nmod shared;\nfn main() {}\n",
            ),
            ("src/other.rs", "#[path = \"common.rs\"]\npub mod nested;\n"),
            ("src/common.rs", "pub struct Common;\n"),
        ],
    );
    assert_addresses(
        &prepared,
        &[("src/common.rs", "Common", "app/shared#Common")],
    );
    assert_projected(
        &prepared,
        "src/common.rs",
        "Common",
        &["app/shared/nested#Common"],
    );
}

#[test]
fn a_module_one_target_declares_sixty_five_times_has_every_address() {
    let declarations = (0..65)
        .map(|index| format!("#[path = \"support/shared.rs\"]\nmod m{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n",
        &[
            ("tests/first.rs", declarations.as_str()),
            (
                "tests/second.rs",
                "#[path = \"support/shared.rs\"]\nmod only;\n",
            ),
            ("tests/support/shared.rs", "pub fn helper() {}\n"),
        ],
    );
    let helpers = projected_addresses(&prepared, "tests/support/shared.rs", "helper");
    assert_eq!(helpers.len(), 66, "{helpers:?}");
    for expected in [
        "rift://symbol/rust/first/m0#helper",
        "rift://symbol/rust/first/m64#helper",
        "rift://symbol/rust/second/only#helper",
    ] {
        assert!(
            helpers.iter().any(|helper| helper == expected),
            "{expected}"
        );
    }
}

#[test]
fn a_diamond_of_path_includes_doubles_the_module_paths_of_each_level() {
    let shallow = path_diamond(1);
    let mut leaves = diamond_leaves(&shallow, "src/l1.rs");
    leaves.sort();
    assert_eq!(
        leaves,
        [
            "rift://symbol/rust/app/left/left#Leaf",
            "rift://symbol/rust/app/right/left#Leaf",
        ]
    );
}

#[test]
fn a_target_that_repeats_includes_past_its_budget_leaves_the_other_crates_their_addresses() {
    // The example includes one file 200 times, and that file includes 260 others once:
    // no file has more than 200 module paths, and the walk of the example 52200. The
    // example alone leaves the inventory, after a count of steps the work of the
    // inventory bounds.
    let repeated = (0..200)
        .map(|index| format!("#[path = \"wide/hub.rs\"]\nmod m{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    let hub = (0..260)
        .map(|index| format!("#[path = \"n{index}.rs\"]\npub mod n{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    let mut files = vec![
        (
            "src/lib.rs".to_owned(),
            "pub struct Root;\nmod inner;\n".to_owned(),
        ),
        ("src/inner.rs".to_owned(), "pub struct Inner;\n".to_owned()),
        ("examples/sound.rs".to_owned(), "fn main() {}\n".to_owned()),
        (
            "examples/wide.rs".to_owned(),
            format!("{repeated}fn main() {{}}\n"),
        ),
        ("examples/wide/hub.rs".to_owned(), hub),
    ];
    files.extend((0..260).map(|index| {
        (
            format!("examples/wide/n{index}.rs"),
            "pub struct Leaf;\n".to_owned(),
        )
    }));
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let prepared = prepared_project("[package]\nname='app'\nversion='0.1.0'\n", &selected);
    assert_addresses(
        &prepared,
        &[
            ("src/lib.rs", "Root", "app#Root"),
            ("src/inner.rs", "Inner", "app/inner#Inner"),
            ("examples/sound.rs", "main", "sound#main"),
        ],
    );
    assert!(!prepared.anchors.contains_key("examples/wide.rs"));
    assert!(!prepared.anchors.contains_key("examples/wide/n0.rs"));
    let steps_max = super::shared::Work::of(files.len()).steps_max();
    let (_, steps) = super::WALK_WORK.get();
    assert!(steps <= steps_max + 2 * files.len(), "{steps}");
}

/// A package of one library file, with `ex/hub.rs` and the `leaves` files it includes
/// once each. An example that includes the hub `n` times costs a walk `n * (leaves + 1)`
/// steps beside its root, and `cargo check` builds it.
fn hub_files(leaves: usize) -> Vec<(String, String)> {
    let hub = (0..leaves)
        .map(|index| format!("#[path = \"hub/n{index}.rs\"]\npub mod n{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    let mut files = vec![
        ("src/lib.rs".to_owned(), "pub struct Root;\n".to_owned()),
        ("ex/hub.rs".to_owned(), hub),
    ];
    files.extend((0..leaves).map(|index| {
        (
            format!("ex/hub/n{index}.rs"),
            "pub struct Leaf;\n".to_owned(),
        )
    }));
    files
}

/// The source of an example that includes `ex/hub.rs` at `count` module paths.
fn hub_example(count: usize) -> String {
    let includes = (0..count)
        .map(|index| format!("#[path = \"hub.rs\"]\nmod m{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    format!("{includes}fn main() {{}}\n")
}

#[test]
fn a_refusal_past_the_spent_work_leaves_a_sound_example_its_addresses() {
    // The examples of the successive refusals stand beside `wide`, which includes a hub
    // of 150 files 80 times: 12081 steps for each read of its root and each walk of it.
    // The first pass refuses `first` and `third`, and the second spends the work of the
    // inventory inside `wide`. The closing pass refuses `second` and takes back what it
    // placed: `sound` and the library keep their addresses, within twice the work.
    let keep = "macro_rules! keep { ($($item:item)*) => { $( #[cfg(all())] $item )* } }\n";
    let mut files = hub_files(150);
    files.extend(
        [
            (
                "ex/a.rs",
                format!("{keep}keep! {{ mod a; }}\n#[path = \"t.rs\"]\nmod t;\nfn main() {{}}\n"),
            ),
            (
                "ex/b.rs",
                format!("{keep}keep! {{ mod mid; }}\nfn main() {{}}\n"),
            ),
            (
                "ex/c.rs",
                format!("{keep}keep! {{ mod c; }}\n#[path = \"t.rs\"]\nmod t;\nfn main() {{}}\n"),
            ),
            ("ex/mid.rs", "#[path = \"t.rs\"]\npub mod u;\n".to_owned()),
            ("ex/t.rs", "#[path = \"b.rs\"]\npub mod back;\n".to_owned()),
            ("ex/sound.rs", "fn main() {}\n".to_owned()),
            ("ex/wide.rs", hub_example(80)),
        ]
        .map(|(path, source)| (path.to_owned(), source)),
    );
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\nautoexamples=false\n\
         [[example]]\nname='first'\npath='ex/a.rs'\n\
         [[example]]\nname='second'\npath='ex/b.rs'\n\
         [[example]]\nname='third'\npath='ex/c.rs'\n\
         [[example]]\nname='sound'\npath='ex/sound.rs'\n\
         [[example]]\nname='wide'\npath='ex/wide.rs'\n",
        &selected,
    );
    assert_addresses(
        &prepared,
        &[
            ("src/lib.rs", "Root", "app#Root"),
            ("ex/sound.rs", "main", "sound#main"),
        ],
    );
    assert!(!prepared.anchors.contains_key("ex/b.rs"));
    assert!(!prepared.anchors.contains_key("ex/a.rs"));
    let steps_max = super::shared::Work::of(files.len()).steps_max();
    let (passes, steps) = super::WALK_WORK.get();
    assert_eq!(passes, 3);
    assert!(steps > steps_max, "{steps}");
    assert!(steps <= 2 * steps_max + files.len(), "{steps}");
}

#[test]
fn examples_that_spend_the_work_together_leave_the_library_its_addresses() {
    // Each of ten examples includes a hub of 150 files 40 times: 6041 steps for the read
    // of its root, far below the work of the inventory, and 60410 for the ten. The walks
    // end within twice that work beside the steps of the library, which keeps its address.
    let mut files = hub_files(150);
    files.extend((0..10).map(|index| (format!("examples/e{index}.rs"), hub_example(40))));
    for (path, _) in &mut files {
        if let Some(rest) = path.strip_prefix("ex/") {
            *path = format!("examples/{rest}");
        }
    }
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let prepared = prepared_project("[package]\nname='app'\nversion='0.1.0'\n", &selected);
    assert_addresses(&prepared, &[("src/lib.rs", "Root", "app#Root")]);
    let steps_max = super::shared::Work::of(files.len()).steps_max();
    let (_, steps) = super::WALK_WORK.get();
    assert!(steps > steps_max, "{steps}");
    assert!(steps <= 2 * steps_max + files.len(), "{steps}");
}

#[test]
fn the_closing_pass_takes_back_a_refused_example_by_its_journal_alone() {
    // Each of eighty examples includes a hub of 30 files ten times: 311 steps for the
    // read of its root and for its walk. The reads and the walks of the first pass spend
    // the work inside one example. The closing pass reads the other roots again and walks
    // them one by one, each on top of what every example before it placed, until its own
    // steps end inside one more example. That one is taken back by the entries its walk
    // added; the examples behind it are left out.
    let mut files = hub_files(30);
    files.extend((0..80).map(|index| (format!("ex/e{index}.rs"), hub_example(10))));
    for (path, _) in &mut files {
        if let Some(rest) = path.strip_prefix("ex/") {
            *path = format!("examples/{rest}");
        }
    }
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let prepared = prepared_project("[package]\nname='app'\nversion='0.1.0'\n", &selected);
    assert_addresses(&prepared, &[("src/lib.rs", "Root", "app#Root")]);
    let steps_max = super::shared::Work::of(files.len()).steps_max();
    let (passes, steps) = super::WALK_WORK.get();
    assert_eq!(passes, 2);
    assert!(steps > steps_max, "{steps}");
    assert!(steps <= 2 * steps_max + files.len(), "{steps}");

    let seen = super::WALK_JOURNAL.get();
    assert!(seen.targets > 40, "{seen:?}");
    assert_eq!(seen.refused, 1, "{seen:?}");
    // The walk of an example adds entries for its root and for the 310 module paths of
    // the hub and its files; the walk before it holds those of every example it kept.
    assert!(seen.added > 310, "{seen:?}");
    assert_eq!(seen.taken, seen.added, "{seen:?}");
    assert_eq!(seen.after, seen.before, "{seen:?}");
    assert!(seen.before > 40 * 310, "{seen:?}");
    assert!(seen.added < seen.before / 20, "{seen:?}");

    let kept = (0..80)
        .filter(|index| {
            prepared
                .anchors
                .contains_key(&format!("examples/e{index}.rs"))
        })
        .collect::<Vec<_>>();
    assert_eq!(kept.len(), seen.targets - 1, "{seen:?}");
    let leaves = projected_addresses(&prepared, "examples/hub/n0.rs", "Leaf");
    assert_eq!(leaves.len(), 10 * kept.len(), "{}", leaves.len());
    for index in kept {
        let expected = format!("rift://symbol/rust/e{index}/m9/n0#Leaf");
        assert!(leaves.contains(&expected), "{expected}");
    }
}

#[test]
fn examples_refused_on_successive_walks_leave_a_sound_example_its_addresses() {
    // `first` and `third` declare themselves through the `mod` item a transparent macro
    // passes on, which only the walk itself reads: the first walk refuses both. Both
    // include `ex/t.rs`, so the walk of `second` stops at that file, which they contest
    // at other module paths. Without them it follows the file back to its own root, and
    // the second walk refuses `second`. `sound` declares no module: every walk keeps it.
    let keep = "macro_rules! keep { ($($item:item)*) => { $( #[cfg(all())] $item )* } }\n";
    let (first, second, third) = (
        format!("{keep}keep! {{ mod a; }}\n#[path = \"t.rs\"]\nmod t;\nfn main() {{}}\n"),
        format!("{keep}keep! {{ mod mid; }}\nfn main() {{}}\n"),
        format!("{keep}keep! {{ mod c; }}\n#[path = \"t.rs\"]\nmod t;\nfn main() {{}}\n"),
    );
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\nautoexamples=false\n\
         [[example]]\nname='first'\npath='ex/a.rs'\n\
         [[example]]\nname='second'\npath='ex/b.rs'\n\
         [[example]]\nname='third'\npath='ex/c.rs'\n\
         [[example]]\nname='sound'\npath='ex/sound.rs'\n",
        &[
            ("src/lib.rs", "pub struct Root;\n"),
            ("ex/a.rs", first.as_str()),
            ("ex/b.rs", second.as_str()),
            ("ex/c.rs", third.as_str()),
            ("ex/mid.rs", "#[path = \"t.rs\"]\npub mod u;\n"),
            ("ex/t.rs", "#[path = \"b.rs\"]\npub mod back;\n"),
            ("ex/sound.rs", "fn main() {}\n"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("src/lib.rs", "Root", "app#Root"),
            ("ex/sound.rs", "main", "sound#main"),
        ],
    );
    assert!(!prepared.anchors.contains_key("ex/b.rs"));
    let (passes, _) = super::WALK_WORK.get();
    assert_eq!(passes, 3);
}

#[test]
fn circular_examples_cost_one_more_walk_whatever_their_count() {
    // Half of the examples declare themselves through `#[path]`, the other half through
    // a `mod` item a transparent macro passes on, which only the walk itself reads. One
    // walk finds every one of them, and one more walks the library without them.
    let wrapped = |name: &str| {
        format!(
            "macro_rules! keep {{ ($($item:item)*) => {{ $( #[cfg(all())] $item )* }} }}\n\
             keep! {{ mod {name}; }}\nfn main() {{}}\n"
        )
    };
    for count in [4_usize, 8, 16] {
        let mut files = vec![(
            "src/lib.rs".to_owned(),
            "pub struct Root;\nmod inner;\n".to_owned(),
        )];
        files.push(("src/inner.rs".to_owned(), "pub struct Inner;\n".to_owned()));
        for index in 0..count {
            let name = format!("e{index}");
            let source = if index % 2 == 0 {
                format!("#[path = \"{name}.rs\"]\nmod again;\nfn main() {{}}\n")
            } else {
                wrapped(&name)
            };
            files.push((format!("examples/{name}.rs"), source));
        }
        let selected = files
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str()))
            .collect::<Vec<_>>();
        let prepared = prepared_project("[package]\nname='app'\nversion='0.1.0'\n", &selected);
        assert_addresses(
            &prepared,
            &[
                ("src/lib.rs", "Root", "app#Root"),
                ("src/inner.rs", "Inner", "app/inner#Inner"),
            ],
        );
        let (passes, steps) = super::WALK_WORK.get();
        assert_eq!(passes, 2, "{count} examples");
        // The read of the target roots takes two steps for each example that names itself
        // through `#[path]` and one for each other one. The first pass takes the two
        // library files and the root of each example the walk itself refuses, the second
        // the library files alone.
        assert_eq!(steps, 2 * count + 4, "{count} examples");
    }
}

#[test]
fn targets_of_two_names_at_one_root_address_it_under_each_name() {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\n\
         [[bin]]\nname='first'\npath='src/main.rs'\n\
         [[bin]]\nname='second-tool'\npath='src/main.rs'\n",
        &[
            ("src/main.rs", "mod cli;\nfn main() {}\n"),
            ("src/cli.rs", "pub fn parse() {}\n"),
        ],
    );
    assert!(prepared.outside_modules.is_empty());
    assert_projected(
        &prepared,
        "src/main.rs",
        "main",
        &["first#main", "second_tool#main"],
    );
    assert_projected(
        &prepared,
        "src/cli.rs",
        "parse",
        &["first/cli#parse", "second_tool/cli#parse"],
    );
}

#[test]
fn skipped_library_files_do_not_exempt_their_hidden_children() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::skipped_library_files_do_not_exempt_their_hidden_children"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::skipped_library_files_do_not_exempt_their_hidden_children"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );

    let paths = ["src/lib.rs", "src/child.rs", "src/child/hidden.rs"]
        .map(|path| ProjectPath::new(path).expect("source path"));
    let texts = ["mod child;", "mod hidden;", "pub struct Hidden;"];
    let source_keys = texts.map(crate::test_capture::captured_key);
    let files = paths
        .iter()
        .zip(texts)
        .zip(&source_keys)
        .map(|((path, text), key)| keyed(path, text, key))
        .collect::<Vec<_>>();
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest_key = crate::test_capture::captured_key(MANIFEST);
    let metadata = [keyed(&manifest, MANIFEST, &manifest_key)];
    let owner = SymbolNamespace::Local;
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let limits = rift_syntax::SyntaxLimits::default();
    let input = ModulePlacementInput::workspace(
        &owner,
        &language,
        &files,
        &metadata,
        &[],
        (4, 4096, limits),
    )
    .expect("workspace");
    for (selected_source, syntax_source) in [
        ("mod hidden; // changed", "mod hidden; // changed"),
        ("mod hidden;", "mod other;"),
    ] {
        let facts = paths
            .iter()
            .zip(texts)
            .enumerate()
            .map(|(index, (path, text))| {
                RustSyntaxProvider::default()
                    .analyze(
                        SyntaxSource {
                            path,
                            text: if index == 1 { syntax_source } else { text },
                            identity: Some(&fixture_file_key_1),
                        },
                        limits,
                    )
                    .expect("Rust syntax")
                    .into_facts()
            })
            .collect::<Vec<_>>();
        let selected = paths
            .iter()
            .zip(&facts)
            .zip(texts)
            .enumerate()
            .map(
                |(index, ((path, syntax), text))| super::super::SelectedFile {
                    path,
                    source: if index == 1 { selected_source } else { text },
                    syntax,
                    identity: fixture_file_key_2.clone(),
                },
            )
            .collect::<Vec<_>>();
        let prepared = super::prepare(&input, &selected);
        assert!(!prepared.anchors.contains_key("src/child.rs"));
        assert!(!prepared.anchors.contains_key("src/child/hidden.rs"));
        assert!(!prepared.outside_modules.contains("src/child/hidden.rs"));
    }
}

#[test]
fn non_library_targets_remain_exempt_when_the_library_walk_is_not_closed() {
    let prepared = prepared_package(&[
        ("src/lib.rs", "include!(\"hidden.rs\");"),
        ("src/hidden.rs", "pub struct Hidden;"),
        ("src/main.rs", "mod cli; fn main() {}"),
        ("src/cli.rs", "pub fn run() {}"),
        ("tests/check.rs", "mod helper;"),
        ("tests/helper.rs", "pub fn check() {}"),
        ("examples/show.rs", "mod helper; fn main() {}"),
        ("examples/helper.rs", "pub fn show() {}"),
        ("benches/measure.rs", "mod helper;"),
        ("benches/helper.rs", "pub fn measure() {}"),
        ("build.rs", "mod build_helper; fn main() {}"),
        ("build_helper.rs", "pub fn generate() {}"),
        ("fixtures/orphan.rs", "pub struct Orphan;"),
    ]);
    // Each discovered target has its own module tree even though the
    // library includes an unknown item. Only the build script stays outside.
    assert_eq!(
        prepared
            .outside_modules
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["build.rs", "build_helper.rs"]
    );
    for (root, name, child) in [
        ("benches/measure.rs", "measure", "benches/helper.rs"),
        ("examples/show.rs", "show", "examples/helper.rs"),
        ("src/main.rs", "crate_root", "src/cli.rs"),
        ("tests/check.rs", "check", "tests/helper.rs"),
    ] {
        assert_eq!(
            prepared.rust_package_roots[root].as_str(),
            format!("rift://symbol/rust/{name}")
        );
        let module = if child == "src/cli.rs" {
            "cli"
        } else {
            "helper"
        };
        let placements = prepared.rust_modules.get(child).into_iter().chain(
            prepared
                .shared_rust_modules
                .get(child)
                .into_iter()
                .flatten()
                .map(super::SharedRustModule::module),
        );
        let expected = format!("rift://symbol/rust/{name}/{module}");
        assert_eq!(
            placements
                .filter(|address| address.as_str() == expected)
                .count(),
            1,
            "{child}"
        );
    }
}

#[test]
fn unresolved_library_modules_keep_unassigned_files_inside_coverage() {
    let prepared = prepared_package(&[
        ("src/lib.rs", "#[path = \"../x.rs\"] mod x;"),
        ("src/x.rs", "pub struct Hidden;"),
        ("x.rs", "pub struct Hidden;"),
    ]);
    assert_eq!(
        prepared.outside_modules.into_iter().collect::<Vec<_>>(),
        ["src/x.rs"]
    );
    assert!(prepared.anchors["x.rs"].contains_key("Hidden"));
    for source in [
        "#[path = \"../../x.rs\"] mod x;",
        "#[unknown] mod x;",
        "include!(\"x.rs\");",
        "mod inline { include!(\"x.rs\"); }",
        "mod inline { unknown!(); }",
        "unknown! { mod x; }",
        "unknown!();",
        "mod missing;",
    ] {
        let prepared = prepared_package(&[
            ("src/lib.rs", source),
            ("src/x.rs", "pub struct Hidden;"),
            ("x.rs", "pub struct Hidden;"),
        ]);
        assert!(prepared.outside_modules.is_empty(), "{source}");
    }
}

#[test]
fn files_no_target_reaches_sit_outside_namespaces() {
    let prepared = prepared_package(&[
        ("src/lib.rs", "pub fn finish() {}"),
        ("fixtures/orphan.rs", "pub fn stray() {}"),
    ]);
    assert_eq!(
        prepared.outside_modules.into_iter().collect::<Vec<_>>(),
        ["fixtures/orphan.rs"]
    );
    assert!(prepared.anchors.contains_key("src/lib.rs"));
    assert!(!prepared.anchors.contains_key("fixtures/orphan.rs"));
}

#[test]
fn a_binary_with_parse_errors_keeps_identities_of_its_valid_modules() {
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("selected project origin");
    let prepared = prepared_for_context(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/main.rs", "mod a;\nfn main( {}\n"),
            ("src/a.rs", "mod b;\npub fn run( {}\n"),
            ("src/a/b.rs", "pub fn run() {}\n"),
        ],
        None,
        false,
        &SymbolNamespace::Local,
        &origin,
        false,
    );
    assert!(prepared.outside_modules.is_empty());
    assert_eq!(
        prepared.anchors["src/a/b.rs"]["run"].as_str(),
        "rift://symbol/rust/crate_root/a/b#run"
    );
}

#[test]
fn library_modules_keep_identities_beside_parse_errors() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "pub mod a;\npub fn broken( {}\n"),
            ("src/a.rs", "pub mod b;\npub fn broken( {}\n"),
            ("src/a/b.rs", "pub struct Sender;\n"),
        ],
        None,
        false,
    );
    assert_eq!(
        found["src/lib.rs"]["a"].as_str(),
        "rift://symbol/rust/crate_root/a"
    );
    assert_eq!(
        found["src/a.rs"]["b"].as_str(),
        "rift://symbol/rust/crate_root/a/b"
    );
    assert_eq!(
        found["src/a/b.rs"]["Sender"].as_str(),
        "rift://symbol/rust/crate_root/a/b#Sender"
    );
}

#[test]
fn modules_inside_error_subtrees_are_not_followed() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::modules_inside_error_subtrees_are_not_followed"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "pub mod a;\nfn broken() { mod hidden;\n";
    let path = ProjectPath::new("src/lib.rs").expect("source path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(&fixture_file_key_1),
    };
    let provider = RustSyntaxProvider::default();
    let limits = rift_syntax::SyntaxLimits::default();
    let document = provider.analyze(source, limits).expect("captured syntax");
    let hidden = document
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "hidden")
        .expect("captured module inside error subtree");
    assert!(hidden.container.is_none());
    let invalid = provider
        .invalid_declarations(source, limits, &[hidden.item_range])
        .expect("declaration validation");
    assert!(invalid.contains(&hidden.item_range));
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("selected project origin");
    for root in ["src/lib.rs", "src/main.rs"] {
        let prepared = prepared_for_context(
            &[("Cargo.toml", MANIFEST)],
            &[
                (root, text),
                ("src/a.rs", "pub struct Sender;\n"),
                ("src/hidden.rs", "pub struct Hidden;\n"),
            ],
            None,
            false,
            &SymbolNamespace::Local,
            &origin,
            false,
        );
        assert!(!prepared.anchors.contains_key("src/hidden.rs"), "{root}");
        assert!(prepared.anchors.contains_key("src/a.rs"), "{root}");
        // Only a library walk can hide library items, so a module hidden in the binary
        // stays exempt.
        assert_eq!(
            prepared.outside_modules.contains("src/hidden.rs"),
            root == "src/main.rs",
            "{root}"
        );
    }
}

#[test]
fn library_and_binary_with_parse_errors_share_one_crate_namespace() {
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Project { package: None }),
        SourceKind::Authored,
    )
    .expect("selected project origin");
    let prepared = prepared_for_context(
        &[("Cargo.toml", MANIFEST)],
        &[
            ("src/lib.rs", "pub mod shared;\npub fn broken( {}\n"),
            ("src/main.rs", "mod shared;\nfn main( {}\n"),
            ("src/shared.rs", "pub struct Sender;\n"),
        ],
        None,
        false,
        &SymbolNamespace::Local,
        &origin,
        false,
    );
    assert_eq!(
        prepared.anchors["src/shared.rs"]["Sender"].as_str(),
        "rift://symbol/rust/crate_root/shared#Sender"
    );
    assert!(prepared.outside_modules.is_empty());
}

#[test]
fn ordinary_restricted_reexports_keep_non_public_bindings() {
    // #828: crate-scoped aliases keep their source and never become public aliases.
    for visibility in ["pub(crate)", "pub(super)", "pub(in crate)"] {
        let bridge = format!("{visibility} use crate::ser::Serialize;");
        let sources = [
            ("src/lib.rs", "mod ser; pub mod bridge;"),
            ("src/bridge.rs", bridge.as_str()),
            ("src/ser.rs", "pub trait Serialize {}"),
        ];
        let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);
        let publication = analysis.publication();
        let declaration = publication
            .declarations
            .iter()
            .find(|declaration| {
                declaration
                    .symbol
                    .as_str()
                    .ends_with("/serde_core/bridge#Serialize")
            })
            .expect("restricted alias identity");
        SymbolAddress::parse(declaration.symbol.as_str()).expect("identity");
        let unit = publication
            .units
            .iter()
            .find(|unit| unit.unit == declaration.unit)
            .expect("authored unit");
        assert_eq!(unit.path.0, "src/bridge.rs");
        assert_eq!(declaration.source, bridge);
        assert!(declaration.source_complete);
        assert_eq!(
            unit.source.get(
                usize::try_from(declaration.range.start).expect("start")
                    ..usize::try_from(declaration.range.end).expect("end")
            ),
            Some(bridge.as_str())
        );
        assert!(
            publication
                .edges
                .iter()
                .any(|edge| edge.from == declaration.symbol
                    && edge.kind.0 == rift_protocol::read::EdgeKind::Aliases.as_ref()
                    && edge.to.as_str().ends_with("/serde_core/ser#Serialize"))
        );
        assert!(
            !declaration.public,
            "restricted alias became public: {visibility}"
        );
        let object = publication
            .objects
            .iter()
            .find(|object| object.fqdn.as_ref() == Some(&declaration.symbol))
            .expect("alias object");
        assert!(
            object
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Alias)
        );
        assert!(
            !object
                .kinds
                .contains(&rift_protocol::read::SymbolKind::Public)
        );
        let graph = analysis.semantics.graph();
        let record = graph
            .records()
            .iter()
            .find(|record| {
                record
                    .identity()
                    .is_some_and(|id| id.as_str() == declaration.symbol.as_str())
            })
            .expect("alias record");
        assert!(
            record
                .contributions()
                .iter()
                .filter_map(|key| graph.contribution(key))
                .filter_map(|contribution| contribution.facts())
                .any(|facts| facts.visibility_spelling() == Some(visibility))
        );
    }
}

#[test]
fn restricted_reexports_of_ancestor_visible_types_keep_alias_identity() {
    for (declared, visibility) in [
        ("pub(in super::super)", "pub(super)"),
        ("pub(in self::super::super)", "pub(super)"),
        ("pub(in super::super::super)", "pub(crate)"),
        ("pub(in super::super)", "pub(in crate::aead)"),
        ("pub(in super::super)", "pub(in super)"),
        ("pub", "pub"),
    ] {
        let source =
            format!("mod ffi {{ {declared} struct Counter; }} {visibility} use ffi::Counter;");
        let sources = [
            ("src/lib.rs", "mod aead;"),
            ("src/aead/mod.rs", "mod aes;"),
            ("src/aead/aes.rs", source.as_str()),
        ];
        let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);
        let publication = analysis.publication();
        let alias = publication
            .declarations
            .iter()
            .find(|row| {
                row.symbol
                    .as_str()
                    .ends_with("/serde_core/aead/aes#Counter")
            })
            .unwrap_or_else(|| {
                panic!("missing alias for {declared} target and {visibility} reexport")
            });
        assert_eq!(alias.public, visibility == "pub");
        assert_eq!(alias.source, format!("{visibility} use ffi::Counter;"));
        assert!(publication.objects.iter().any(|object| {
            object.fqdn.as_ref() == Some(&alias.symbol)
                && object
                    .kinds
                    .contains(&rift_protocol::read::SymbolKind::Alias)
        }));
        assert!(publication.edges.iter().any(|edge| {
            edge.from == alias.symbol
                && edge.kind.0 == rift_protocol::read::EdgeKind::Aliases.as_ref()
                && edge
                    .to
                    .as_str()
                    .ends_with("/serde_core/aead/aes/ffi#Counter")
        }));
        let graph = analysis.semantics.graph();
        assert!(
            graph
                .records()
                .iter()
                .filter(|record| {
                    record
                        .identity()
                        .is_some_and(|id| id.as_str() == alias.symbol.as_str())
                })
                .flat_map(rift_core::SymbolRecord::contributions)
                .filter_map(|key| graph.contribution(key))
                .filter_map(|contribution| contribution.facts())
                .any(|facts| facts.visibility_spelling()
                    == Some(if visibility == "pub" {
                        "public"
                    } else {
                        visibility
                    })),
            "{source}"
        );
    }
}

#[test]
fn unresolved_restricted_reexports_count_omissions() {
    for (declared, visibility, target) in [
        ("pub(in super::super)", "pub(crate)", "ffi::Counter"),
        ("pub(in super)", "pub(super)", "ffi::Counter"),
        ("pub", "pub(super)", "ffi::Missing"),
        (
            "pub(in super::super::super::super)",
            "pub(super)",
            "ffi::Counter",
        ),
    ] {
        let source = format!("mod ffi {{ {declared} struct Counter; }} {visibility} use {target};");
        let sources = [
            ("src/lib.rs", "mod aead;"),
            ("src/aead/mod.rs", "mod aes;"),
            ("src/aead/aes.rs", source.as_str()),
        ];
        let prepared = prepared_package(&sources);
        assert!(prepared.exports.is_empty(), "{source}");
        assert!(prepared.unresolved_exports, "{source}");
        let analysis = local_alias_analysis(&sources, LOCAL_ALIAS_MANIFEST);

        if target == "ffi::Missing" {
            assert_eq!(
                analysis
                    .semantics
                    .static_targets_omitted()
                    .get(&rift_protocol::read::EdgeKind::Imports),
                Some(&1),
                "{source}"
            );
        }
    }
}

#[test]
fn partial_library_extraction_keeps_original_source_and_incomplete_coverage() {
    let text = "pub mod a;\n}\n";
    let analysis = local_alias_analysis(
        &[("src/lib.rs", text), ("src/a.rs", "pub struct Sender;\n")],
        LOCAL_ALIAS_MANIFEST,
    );
    let publication = analysis.publication();
    let sender = publication
        .objects
        .iter()
        .find(|object| object.name == "Sender")
        .expect("valid module declaration");
    assert_eq!(
        sender.fqdn.as_ref().expect("library identity").as_str(),
        "rift://symbol/rust/serde_core/a#Sender"
    );
    assert!(
        publication
            .objects
            .iter()
            .all(|object| object.fqdn.is_some())
    );
    let root = publication
        .units
        .iter()
        .find(|unit| unit.path.0 == "src/lib.rs")
        .expect("original root");
    assert_eq!(root.source, text);
    assert!(root.source_complete);
    let parsed_root = analysis
        .files()
        .iter()
        .find(|held| held.file().path().as_str() == "src/lib.rs")
        .expect("captured root");
    assert!(parsed_root.file().syntax().has_errors());
}

fn export_at(identity: &str) -> super::super::ExportBinding {
    let identity =
        rift_protocol::identity::SymbolAddress::parse(identity).expect("fixture identity");
    super::super::ExportBinding {
        target_owner: SymbolNamespace::Local,
        target_range: None,
        path: "src/lib.rs".to_owned(),
        binding: rift_syntax::SyntaxExportBinding {
            kind: rift_syntax::SyntaxExportKind::Named,
            range: rift_syntax::ByteRange { start: 0, end: 1 },
            local: None,
            exported: None,
            source: None,
            container: None,
            type_only: false,
        },
        identity: identity.clone(),
        target: identity,
        target_path: "src/lib.rs".to_owned(),
        target_ordinal: 0,
        target_qualified_name: "Item".to_owned(),
        name: "Item".to_owned(),
        qualified_name: "Item".to_owned(),
    }
}

/// The scan the export path index replaces, ending at the first binding at `path`.
fn scanned_export(
    exports: &[super::super::ExportBinding],
    path: &[String],
) -> (Option<usize>, usize) {
    for (index, export) in exports.iter().enumerate() {
        if export.identity.qualified_path() == path {
            return (Some(index), index + 1);
        }
    }
    (None, exports.len())
}

#[test]
fn export_paths_answer_and_charge_what_a_scan_in_order_does() {
    let identities = [
        "rift://symbol/rust/root/a#Item",
        "rift://symbol/rust/root/b#Item",
        "rift://symbol/rust/root/a#Item",
        "rift://symbol/typescript/root/b#Item",
        "rift://symbol/rust/root/c#Item",
        "rift://symbol/rust/root/b#Item",
    ];
    let paths = [
        vec!["root".to_owned(), "a".to_owned(), "Item".to_owned()],
        vec!["root".to_owned(), "b".to_owned(), "Item".to_owned()],
        vec!["root".to_owned(), "c".to_owned(), "Item".to_owned()],
        vec!["root".to_owned(), "absent".to_owned()],
    ];
    let mut exports = Vec::new();
    let mut indexed = super::ExportPaths::default();
    for path in &paths {
        assert_eq!(indexed.first(&exports, path), (None, 0));
    }
    // The bindings join one at a time, as the passes add them.
    for identity in identities {
        exports.push(export_at(identity));
        for path in &paths {
            assert_eq!(
                indexed.first(&exports, path),
                scanned_export(&exports, path),
                "exports={}, path={path:?}",
                exports.len()
            );
        }
    }
    assert_eq!(indexed.first(&exports, &paths[2]), (Some(4), 5));
    assert!(SymbolAddress::parse("not a symbol FQDN").is_err());
}

/// Anchors of one library, as the path after `crate_root/` by file and declared name.
fn placed(files: &[(&str, &str)]) -> BTreeMap<(String, String), String> {
    placed_with_manifest(MANIFEST, files)
}

/// [`placed`] under the package manifest `manifest`.
fn placed_with_manifest(
    manifest: &str,
    files: &[(&str, &str)],
) -> BTreeMap<(String, String), String> {
    selected_anchors(&[("Cargo.toml", manifest)], files, None, false)
        .into_iter()
        .flat_map(|(path, anchors)| {
            std::sync::Arc::unwrap_or_clone(anchors)
                .into_iter()
                .map(move |(name, identity)| {
                    let identity = SymbolAddress::parse(identity.as_str()).expect("identity");
                    (
                        (path.clone(), name),
                        identity.qualified_path()[1..].join("/"),
                    )
                })
        })
        .collect()
}

const OWNERS: &str = "pub struct Task; pub struct Holder<T>(T); pub enum Mode { On } pub union Bits { pub value: u8 } pub type Alias = Task; pub trait Run { fn go(&self) {} } pub mod prelude; pub mod types; mod user;";

#[test]
fn implementations_outside_the_type_module_take_the_type_identity() {
    // #775: the written type of an implementation names its owner through the module's
    // imports; the file's own declarations keep the file's module path.
    let prelude = "pub use crate::types::Inner as Outer; pub use crate::types as renamed;";
    let types = "pub struct Inner; pub mod nested { pub struct Deep; impl super::Inner { pub fn up(&self) {} } }";
    for (user, expected) in [
        (
            "use crate::Task; impl Task { pub fn run(&self) { fn helper() {} } } fn local() {}",
            &[
                ("Task", "Task"),
                ("Task::run", "Task/run"),
                ("Task::run::helper", "Task/run/helper"),
                ("local", "user/local"),
            ][..],
        ),
        (
            "use crate::Task as Job; impl Job { pub fn run(&self) {} }",
            &[("Job", "Task"), ("Job::run", "Task/run")],
        ),
        (
            "use crate::{types::{Inner, nested::Deep as Low}, Mode, Bits}; impl Inner { fn a(&self) {} } impl Low { fn b(&self) {} } impl Mode { fn c(&self) {} } impl Bits { fn d(&self) {} }",
            &[
                ("Inner::a", "types/Inner/a"),
                ("Low::b", "types/nested/Deep/b"),
                ("Mode::c", "Mode/c"),
                ("Bits::d", "Bits/d"),
            ],
        ),
        (
            "use super::Holder; impl<T> Holder<T> { fn a(&self) {} } impl<T: Clone> Clone for Holder<T> { fn clone(&self) -> Self { loop {} } }",
            &[
                ("Holder", "Holder"),
                ("Holder::a", "Holder/a"),
                ("Holder::clone", "Holder/clone"),
            ],
        ),
        (
            "impl crate::Task { fn a(&self) {} } impl super::types::Inner { fn b(&self) {} }",
            &[
                ("crate::Task::a", "Task/a"),
                ("super::types::Inner::b", "types/Inner/b"),
            ],
        ),
        (
            "use crate::types; impl types::Inner { fn a(&self) {} } impl self::types::nested::Deep { fn b(&self) {} }",
            &[
                ("types::Inner::a", "types/Inner/a"),
                ("self::types::nested::Deep::b", "types/nested/Deep/b"),
            ],
        ),
        (
            "use crate::prelude::{Outer, renamed::nested::Deep}; impl Outer { fn a(&self) {} } impl Deep { fn b(&self) {} }",
            &[
                ("Outer::a", "types/Inner/a"),
                ("Deep::b", "types/nested/Deep/b"),
            ],
        ),
        (
            "mod inner { use super::super::Task; impl Task { fn a(&self) {} } }",
            &[("inner", "user/inner"), ("inner::Task::a", "Task/a")],
        ),
        (
            "use derive::Error; pub struct Error; use crate::Task; impl Task { fn a(&self) {} } impl Error { fn b(&self) {} }",
            &[("Task::a", "Task/a"), ("Error::b", "user/Error/b")],
        ),
        (
            "#[cfg(unix)] use crate::Task; #[cfg(windows)] use crate::Mode as Task; impl Task { fn a(&self) {} }",
            &[("Task::a", "Task/a")],
        ),
    ] {
        let found = placed(&[
            ("src/lib.rs", OWNERS),
            ("src/prelude.rs", prelude),
            ("src/types.rs", types),
            ("src/user.rs", user),
        ]);
        for (name, path) in expected {
            assert_eq!(
                found
                    .get(&("src/user.rs".to_owned(), (*name).to_owned()))
                    .map(String::as_str),
                Some(*path),
                "{user}: {found:?}"
            );
        }
        assert_eq!(
            found[&(
                "src/types.rs".to_owned(),
                "nested::super::Inner::up".to_owned()
            )],
            "types/Inner/up"
        );
    }
}

#[test]
fn leading_global_paths_name_the_crate_root_only_in_edition_2015() {
    // #976: edition 2015 reads `::data::CFData` as `crate::data::CFData`. Later editions
    // read a leading `::` as an extern crate, which owns no local type.
    let edition_2015 = format!("{MANIFEST}edition='2015'\n");
    let library = "pub mod data { pub struct CFData; } pub trait Sub { fn s(&self); }";
    let root = format!("{library} impl Sub for ::data::CFData {{ fn s(&self) {{}} }}");
    let found = placed_with_manifest(&edition_2015, &[("src/lib.rs", &root)]);
    for (name, path) in [
        ("::data::CFData", "data/CFData"),
        ("::data::CFData::s", "data/CFData/s"),
    ] {
        assert_eq!(
            found
                .get(&("src/lib.rs".to_owned(), name.to_owned()))
                .map(String::as_str),
            Some(path),
            "{found:?}"
        );
    }
    let root = format!("{library} pub mod user;");
    let found = placed_with_manifest(
        &edition_2015,
        &[
            ("src/lib.rs", &root),
            (
                "src/user.rs",
                "impl super::Sub for ::data::CFData { fn s(&self) {} }",
            ),
        ],
    );
    assert_eq!(
        found
            .get(&("src/user.rs".to_owned(), "::data::CFData::s".to_owned()))
            .map(String::as_str),
        Some("data/CFData/s"),
        "{found:?}"
    );
    let edition_2021 = format!("{MANIFEST}edition='2021'\n");
    let found = placed_with_manifest(
        &edition_2021,
        &[(
            "src/lib.rs",
            "pub mod serde { pub struct Value; } pub trait Tr { fn t(&self); } impl Tr for ::serde::Value { fn t(&self) {} }",
        )],
    );
    assert_eq!(
        found
            .get(&("src/lib.rs".to_owned(), "serde::Value".to_owned()))
            .map(String::as_str),
        Some("serde/Value"),
        "{found:?}"
    );
    for name in ["::serde::Value", "::serde::Value::t"] {
        assert!(
            found
                .get(&("src/lib.rs".to_owned(), name.to_owned()))
                .is_none_or(|path| !path.starts_with("serde/Value")),
            "{name}: {found:?}"
        );
    }
}

#[test]
fn inherited_workspace_editions_select_where_leading_global_paths_start() {
    // #976: `edition.workspace = true` takes `[workspace.package] edition`, as Cargo
    // resolves it. A member that inherits edition 2015 reads `::data::CFData` as
    // `crate::data::CFData`; one that inherits a later edition reads an extern crate there.
    let member = "[package]\nname='member'\nversion='1.0.0'\nedition.workspace=true\n";
    let root = "pub mod data { pub struct CFData; } pub trait Sub { fn s(&self); } \
                impl Sub for ::data::CFData { fn s(&self) {} }";
    for edition in ["2015", "2021"] {
        let workspace =
            format!("[workspace]\nmembers=['member']\n[workspace.package]\nedition='{edition}'\n");
        let anchors = project_anchors(
            &rift_protocol::identity::SymbolNamespace::Local,
            &[("Cargo.toml", &workspace), ("member/Cargo.toml", member)],
            &[("member/src/lib.rs", root)],
        );
        let file = anchors
            .get("member/src/lib.rs")
            .expect("anchored member root");
        assert!(file.contains_key("data::CFData"), "{edition}");
        let placed = file.get("::data::CFData").map(|identity| {
            SymbolAddress::parse(identity.as_str())
                .expect("identity")
                .qualified_path()[1..]
                .join("/")
        });
        assert_eq!(
            placed.as_deref() == Some("data/CFData"),
            edition == "2015",
            "{edition}: {placed:?}"
        );
    }
}

#[test]
fn implementations_without_one_established_owner_keep_their_module() {
    for (user, name, path) in [
        (
            "use crate::*; impl Task { fn a(&self) {} }",
            "Task::a",
            "user/Task/a",
        ),
        (
            "use crate::Alias; impl Alias { fn a(&self) {} }",
            "Alias::a",
            "user/Alias/a",
        ),
        (
            "use std::vec::Vec; use crate::Run; impl Run for Vec<u8> { fn go(&self) {} }",
            "Vec::go",
            "user/Vec/go",
        ),
        (
            "use crate::{Run, Task}; impl<Task> Run for Task { fn go(&self) {} }",
            "Task::go",
            "user/Task/go",
        ),
        (
            "use crate::{Run, Task}; impl Run for &Task { fn go(&self) {} }",
            "&Task::go",
            "user/&Task/go",
        ),
        (
            "#[cfg(custom)] use crate::Task; impl Task { fn a(&self) {} }",
            "Task::a",
            "user/Task/a",
        ),
        (
            "use crate::Task; use crate::Mode as Task; impl Task { fn a(&self) {} }",
            "Task::a",
            "user/Task/a",
        ),
        (
            "fn body() { use crate::Task; impl Task { fn a(&self) {} } }",
            "body::Task::a",
            "user/body/Task/a",
        ),
        (
            "use crate::Missing; impl Missing { fn a(&self) {} }",
            "Missing::a",
            "user/Missing/a",
        ),
        (
            "use self::loops as loops; impl loops::Task { fn a(&self) {} }",
            "loops::Task::a",
            "user/loops/Task/a",
        ),
    ] {
        let found = placed(&[
            ("src/lib.rs", OWNERS),
            ("src/prelude.rs", ""),
            ("src/types.rs", ""),
            ("src/user.rs", user),
        ]);
        assert_eq!(
            found
                .get(&("src/user.rs".to_owned(), name.to_owned()))
                .map(String::as_str),
            Some(path),
            "{user}: {found:?}"
        );
    }
}

const TWO_TASKS: &str = "pub struct Task; pub mod other { pub struct Task; } pub mod user;";

#[test]
fn implementations_follow_imports_past_values_modules_and_leading_lines() {
    let cases = [
        // A value import shares the name of the module that holds the implementation.
        (
            vec![
                ("src/lib.rs", "pub struct Task; pub mod format;"),
                ("src/format.rs", "mod parse; pub use parse::{parse, Wide};"),
                (
                    "src/format/parse.rs",
                    "use crate::Task; pub struct Wide; pub fn parse() {} impl Task { fn a(&self) {} } impl super::Wide { fn b(&self) {} }",
                ),
            ],
            "src/format/parse.rs",
        ),
        (
            vec![
                ("src/lib.rs", TWO_TASKS),
                (
                    "src/user.rs",
                    "\n\n  use crate::Task;\nimpl Task { fn a(&self) {} }\n",
                ),
            ],
            "src/user.rs",
        ),
        (
            vec![
                ("src/lib.rs", TWO_TASKS),
                (
                    "src/user.rs",
                    "// Comment first.\nuse crate::Task;\nimpl Task { fn a(&self) {} }\n",
                ),
            ],
            "src/user.rs",
        ),
        // A block's imports apply to the block alone.
        (
            vec![
                ("src/lib.rs", TWO_TASKS),
                (
                    "src/user.rs",
                    "const _: () = { use crate::other::Task; }; use crate::Task; impl Task { fn a(&self) {} }",
                ),
            ],
            "src/user.rs",
        ),
    ];
    assert_task_owner(&cases);
}

#[test]
fn implementations_follow_the_active_condition() {
    let cases = [
        // An inactive module leaves its name to the import of the active condition.
        (
            vec![
                (
                    "src/lib.rs",
                    "#[cfg(windows)] pub mod imp { pub struct Task; } #[cfg(unix)] use crate as imp; pub struct Task; pub mod user;",
                ),
                (
                    "src/user.rs",
                    "use crate::imp::Task; impl Task { fn a(&self) {} }",
                ),
            ],
            "src/user.rs",
        ),
        (
            vec![
                (
                    "src/lib.rs",
                    "pub mod imp { #![cfg(windows)] pub struct Task; } use crate as imp; pub struct Task; pub mod user;",
                ),
                (
                    "src/user.rs",
                    "use crate::imp::Task; impl Task { fn a(&self) {} }",
                ),
            ],
            "src/user.rs",
        ),
        // An inactive glob competes with nothing.
        (
            vec![
                (
                    "src/lib.rs",
                    "#[cfg(custom)] pub struct Task; #[cfg(windows)] use other::*; pub mod other { pub struct Task; } pub mod user;",
                ),
                (
                    "src/user.rs",
                    "use crate::Task; impl Task { fn a(&self) {} }",
                ),
            ],
            "src/user.rs",
        ),
        // An unknown condition without a competing import names one type.
        (
            vec![
                (
                    "src/lib.rs",
                    "#[cfg(custom)] pub struct Task; pub mod user;",
                ),
                (
                    "src/user.rs",
                    "use crate::Task; impl Task { fn a(&self) {} }",
                ),
            ],
            "src/user.rs",
        ),
    ];
    assert_task_owner(&cases);
}

/// Each case's implementation of `Task` in the named file belongs to the library's `Task`.
fn assert_task_owner(cases: &[(Vec<(&str, &str)>, &str)]) {
    for (files, path) in cases {
        let found = placed(files);
        assert_eq!(
            found
                .get(&((*path).to_owned(), "Task::a".to_owned()))
                .map(String::as_str),
            Some("Task/a"),
            "{files:?}: {found:?}"
        );
    }
}

#[test]
fn implementations_refuse_competing_names_and_blocks() {
    // An explicit import in an initializer selects its own Task before the file import.
    for user in [
        "use crate::Task; const _: () = { use crate::other::Task; impl Task { fn a(&self) {} } };",
        "use crate::Task; static VALUE: u8 = { use crate::other::Task; impl Task { fn a(&self) {} } 1 };",
        "use crate::Task; enum Kind { One = { use crate::other::Task; impl Task { fn a(&self) {} } 1 } }",
    ] {
        let found = placed(&[("src/lib.rs", TWO_TASKS), ("src/user.rs", user)]);
        let moved = found
            .iter()
            .filter(|((path, _), owner)| path == "src/user.rs" && !owner.starts_with("user/"))
            .map(|(_, owner)| owner.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            moved,
            ["other/Task", "other/Task/a", "other/Task/a/self#parameter0"],
            "{user}: {found:?}"
        );
    }
    for (library, user) in [
        // Beside a declaration with an unknown condition the import can be the type.
        (
            "#[cfg(custom)] pub struct Task; #[cfg(not(custom))] use other::Task; pub mod other { pub struct Task; } pub mod user;",
            "use crate::Task; impl Task { fn a(&self) {} }",
        ),
        // A module of unknown condition competes with an import of its name.
        (
            "#[cfg(custom)] pub mod imp { pub struct Task; } #[cfg(not(custom))] use real as imp; pub mod real { pub struct Task; } pub mod user;",
            "impl crate::imp::Task { fn a(&self) {} }",
        ),
        (
            "#[cfg(custom)] pub mod imp { pub struct Task; } use real as imp; pub mod real { pub struct Task; } pub mod user;",
            "impl crate::imp::Task { fn a(&self) {} }",
        ),
        (
            "pub mod imp { #![cfg(custom)] pub struct Task; } #[cfg(not(custom))] use real as imp; pub mod real { pub struct Task; } pub mod user;",
            "impl crate::imp::Task { fn a(&self) {} }",
        ),
        (
            "pub mod imp { #![cfg(custom)] pub struct Task; } use real as imp; pub mod real { pub struct Task; } pub mod user;",
            "impl crate::imp::Task { fn a(&self) {} }",
        ),
        // A glob can supply a name whose declaration has an unknown condition.
        (
            "#[cfg(custom)] pub struct Task; #[cfg(not(custom))] use other::*; pub mod other { pub struct Task; } pub mod user;",
            "use crate::Task; impl Task { fn a(&self) {} }",
        ),
        (
            "#[cfg(custom)] pub mod imp { pub struct Task; } use other::*; pub mod other { pub mod imp { pub struct Task; } } pub mod user;",
            "impl crate::imp::Task { fn a(&self) {} }",
        ),
        // Two imports of one name refuse it, whatever a shorter path names.
        (
            "pub mod first { pub struct Task; } pub mod second { pub struct Task; } pub mod facade { pub use crate::first::Task; pub use crate::second::Task; } pub mod user;",
            "use crate::facade::Task; impl Task { fn a(&self) {} }",
        ),
        // A block reads its own names, whatever the file imports.
        (
            TWO_TASKS,
            "use crate::Task; const _: () = { use crate::other::*; impl Task { fn a(&self) {} } };",
        ),
        (
            TWO_TASKS,
            "use crate::Task; fn body() { use crate::other::Task; impl Task { fn a(&self) {} } }",
        ),
        // A type declared in a block is no item of its module.
        (
            "pub fn body() { pub struct Task; } pub mod user;",
            "use crate::body::Task; impl Task { fn a(&self) {} }",
        ),
        (
            "const _: () = { pub struct Task; }; pub mod user;",
            "use crate::Task; impl Task { fn a(&self) {} }",
        ),
    ] {
        let found = placed(&[("src/lib.rs", library), ("src/user.rs", user)]);
        assert!(
            found
                .iter()
                .filter(|((path, _), _)| path == "src/user.rs")
                .all(|(_, path)| path.starts_with("user/")),
            "{user}: {found:?}"
        );
    }
}

#[test]
fn registry_conditional_chain_admits_the_authored_nested_module() {
    let cases = [
        (
            "[dependencies]\ncfg-if = '1'\n",
            "use cfg_if::cfg_if;",
            true,
            true,
        ),
        (
            "[dependencies.cfg-if]\nversion = '1.0'\n",
            "use cfg_if::cfg_if;",
            true,
            true,
        ),
        ("", "use cfg_if::cfg_if;", true, false),
        (
            "[dependencies]\ncfg-if = '1'\n",
            "#[cfg(override_path)] use cfg_if::cfg_if;",
            true,
            false,
        ),
        (
            "[dependencies]\ncfg-if = '1'\n",
            "mod cfg_if { pub use crate::different; } use cfg_if::cfg_if;",
            true,
            false,
        ),
        (
            "[dependencies.cfg-if]\nversion = '1'\npath = 'local'\n",
            "use cfg_if::cfg_if;",
            true,
            false,
        ),
        (
            "[dependencies]\ncfg-if = '1'\n",
            "use other::cfg_if;",
            true,
            false,
        ),
        // Without captured flags no branch condition is decided, so every branch keeps
        // its module as an unknown `#[cfg]` item does, and edges stay refused while
        // admission is unknown.
        (
            "[dependencies]\ncfg-if = '1'\n",
            "use cfg_if::cfg_if;",
            false,
            true,
        ),
        (
            "[dependencies]\ncfg-if = '1'\n",
            "use cfg_if::cfg_if; macro_rules! cfg_if { ($($token:tt)*) => {}; }",
            true,
            false,
        ),
    ];
    for (dependency, import, captured, selected) in cases {
        let analysis = registry_conditional_chain_analysis(dependency, import, captured);
        let publication = analysis.publication();
        let identity = |module: &str| {
            let suffix = format!("/crate_root/engines/{module}");
            publication.objects.iter().any(|object| {
                object
                    .fqdn
                    .as_ref()
                    .is_some_and(|id| id.as_str().ends_with(&suffix))
            })
        };
        assert_eq!(identity("chosen#Chosen"), selected, "{dependency} {import}");
        if selected {
            assert!(publication.declarations.iter().any(|declaration| {
                declaration
                    .symbol
                    .as_str()
                    .ends_with("/crate_root/engines/chosen#Chosen")
                    && declaration.source == "pub struct Chosen;"
                    && declaration.unit.as_str().ends_with("src/engines/chosen.rs")
            }));
        }
        let call = |module: &str| {
            let target = format!("/crate_root/engines/{module}#target");
            publication.edges.iter().any(|edge| {
                edge.kind.0 == rift_protocol::read::EdgeKind::Calls.as_ref()
                    && edge.to.as_str().ends_with(&target)
            })
        };
        // Edges stay refused while admission is unknown.
        assert_eq!(
            call("chosen"),
            selected && captured,
            "{dependency} {import}"
        );
        assert!(
            !call("alternate") && !call("fallback"),
            "{dependency} {import}"
        );
        if selected && !captured {
            assert!(
                identity("alternate#Alternate") && identity("fallback#Fallback"),
                "{dependency} {import}"
            );
        }
    }
}

fn registry_conditional_chain_analysis(
    dependency: &str,
    import: &str,
    captured: bool,
) -> crate::PackageAnalysis {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::registry_conditional_chain_analysis").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(module_path!(), "::registry_conditional_chain_analysis").to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_3 = rift_core::FileKey::released(
        concat!(module_path!(), "::registry_conditional_chain_analysis").to_owned(),
        "3".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_4 = rift_core::FileKey::released(
        concat!(module_path!(), "::registry_conditional_chain_analysis").to_owned(),
        "4".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_5 = rift_core::FileKey::released(
        concat!(module_path!(), "::registry_conditional_chain_analysis").to_owned(),
        "5".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_6 = rift_core::FileKey::released(
        concat!(module_path!(), "::registry_conditional_chain_analysis").to_owned(),
        "6".to_owned(),
        "source".to_owned(),
    );

    let manifest = format!("{MANIFEST}edition='2021'\n{dependency}");
    let branch = format!(
        r#"{import}
        cfg_if! {{
            if #[cfg(override_path)] {{ pub mod alternate; }}
            else if #[cfg(target_arch = "aarch64")] {{ pub mod chosen; }}
            else {{ pub mod fallback; }}
        }}"#
    );
    let package = PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "crate-root".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )
    .expect("fixture origin");
    let lib = ProjectPath::new("src/lib.rs").expect("library path");
    let engines = ProjectPath::new("src/engines.rs").expect("nested module path");
    let chosen = ProjectPath::new("src/engines/chosen.rs").expect("chosen module path");
    let alternate = ProjectPath::new("src/engines/alternate.rs").expect("alternate module path");
    let fallback = ProjectPath::new("src/engines/fallback.rs").expect("fallback module path");
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let files = [
        PackageSource::new(&lib, "#![doc = include_str!(\"engines.rs\")]\nmod engines;")
            .with_identity(&fixture_file_key_1),
        PackageSource::new(&engines, &branch).with_identity(&fixture_file_key_2),
        PackageSource::new(
            &chosen,
            "pub struct Chosen; fn caller() { target(); } fn target() {}",
        )
        .with_identity(&fixture_file_key_3),
        PackageSource::new(
            &alternate,
            "pub struct Alternate; fn caller() { target(); } fn target() {}",
        )
        .with_identity(&fixture_file_key_4),
        PackageSource::new(
            &fallback,
            "pub struct Fallback; fn caller() { target(); } fn target() {}",
        )
        .with_identity(&fixture_file_key_5),
    ];
    let metadata = PackageSource::new(&manifest_path, &manifest).with_identity(&fixture_file_key_6);
    let context = [metadata];
    let flags = [r#"target_arch="aarch64""#];
    let mut input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(21, 16 * 1024 * 1024),
    )
    .expect("bounded input")
    .with_framework_context(&context, &[])
    .expect("captured metadata")
    .with_library(&owner, metadata, files[0])
    .expect("selected library");
    if captured {
        input = input
            .with_rust_configuration(&manifest_path, &flags)
            .expect("checked flags");
    }
    crate::PackageAnalyzer::analyze(input, 1).expect("published package")
}

const REGISTRY_CFG_IF: &str = "[dependencies]\ncfg-if = '1'\n";

/// Anchors of a crate root that declares `modules` through the cfg-if crate, with
/// `dependency` in its edition 2021 manifest.
fn registry_cfg_if_anchors(
    dependency: &str,
    root: &str,
    modules: &[(&str, &str)],
) -> super::super::Anchors {
    let manifest = format!("{MANIFEST}edition='2021'\n{dependency}");
    let mut selected = vec![("src/lib.rs", root)];
    selected.extend_from_slice(modules);
    selected_anchors(&[("Cargo.toml", manifest.as_str())], &selected, None, false)
}

/// The qualified path of `name` in the module file `path`, `None` when it has no identity.
fn declared_path(found: &super::super::Anchors, path: &str, name: &str) -> Option<Vec<String>> {
    let identity = found.get(path)?.get(name)?;
    Some(
        SymbolAddress::parse(identity.as_str())
            .expect("module identity")
            .qualified_path(),
    )
}

#[test]
fn registry_cfg_if_path_declares_branch_modules() {
    let root = r#"cfg_if::cfg_if! {
    if #[cfg(feature = "std")] {
        mod inner;
    }
}
"#;
    let modules = [("src/inner.rs", "pub struct Inner;")];
    let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, root, &modules);
    assert_eq!(
        declared_path(&found, "src/inner.rs", "Inner").expect("cfg-if branch module identity"),
        ["crate_root", "inner", "Inner"]
    );
    // Without the registry dependency the path names no known macro.
    let found = registry_cfg_if_anchors("", root, &modules);
    assert_eq!(declared_path(&found, "src/inner.rs", "Inner"), None);
    // A `cfg_if` the crate root binds itself, or may bind through a glob, comes before the
    // extern prelude, so the relative path no longer names the registry macro.
    for binding in [
        "use other::cfg_if;",
        "use other::thing as cfg_if;",
        "extern crate other as cfg_if;",
        "use other::*;",
    ] {
        let shadowed = format!("{binding}\n{root}");
        let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, &shadowed, &modules);
        assert_eq!(
            declared_path(&found, "src/inner.rs", "Inner"),
            None,
            "{binding}"
        );
    }
    // A leading `::` names the extern crate whatever the module binds.
    let global = format!("use other::cfg_if;\n::{root}");
    let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, &global, &modules);
    assert_eq!(
        declared_path(&found, "src/inner.rs", "Inner").expect("global cfg-if path identity"),
        ["crate_root", "inner", "Inner"]
    );
}

#[test]
fn imported_registry_cfg_if_declares_modules_in_every_branch() {
    let root = r#"use cfg_if::cfg_if;

cfg_if! {
    if #[cfg(feature = "std")] {
        mod inner;
    } else {
        pub mod other;
    }
}
"#;
    let modules = [
        ("src/inner.rs", "pub struct Inner;"),
        ("src/other.rs", "pub struct Other;"),
    ];
    let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, root, &modules);
    for (path, name, module) in [
        ("src/inner.rs", "Inner", "inner"),
        ("src/other.rs", "Other", "other"),
    ] {
        let declared = declared_path(&found, path, name).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(declared, ["crate_root", module, name], "{path}");
    }
}

#[test]
fn grouped_registry_cfg_if_imports_declare_branch_modules() {
    let chain = r#"{
    if #[cfg(feature = "std")] {
        mod inner;
    }
}
"#;
    let modules = [("src/inner.rs", "pub struct Inner;")];
    // A group that holds the macro, or the macro and the crate itself, imports the registry
    // macro and binds no other `cfg_if` before the extern prelude.
    for import in [
        "use cfg_if::{cfg_if};",
        "use cfg_if::{self, cfg_if};",
        "use ::cfg_if::{cfg_if};",
    ] {
        for invocation in ["cfg_if!", "cfg_if::cfg_if!"] {
            let root = format!("{import}\n\n{invocation} {chain}");
            let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, &root, &modules);
            assert_eq!(
                declared_path(&found, "src/inner.rs", "Inner").unwrap_or_else(|| panic!("{root}")),
                ["crate_root", "inner", "Inner"],
                "{root}"
            );
        }
    }
    // An import of the crate itself binds no other `cfg_if` before the extern prelude.
    for import in ["use cfg_if;", "use ::cfg_if;"] {
        let root = format!("{import}\n\ncfg_if::cfg_if! {chain}");
        let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, &root, &modules);
        assert_eq!(
            declared_path(&found, "src/inner.rs", "Inner").unwrap_or_else(|| panic!("{root}")),
            ["crate_root", "inner", "Inner"],
            "{root}"
        );
    }
    // A group of another path still binds its own `cfg_if` before the extern prelude.
    let root = format!("use other::{{cfg_if}};\n\ncfg_if::cfg_if! {chain}");
    let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, &root, &modules);
    assert_eq!(declared_path(&found, "src/inner.rs", "Inner"), None);
}

#[test]
fn registry_cfg_if_chains_keep_documented_and_attributed_branch_modules() {
    let root = r#"use cfg_if::cfg_if;

cfg_if! {
    if #[cfg(loom)] {
        /// Model-checked support.
        #[cfg(feature = "std")]
        mod first;
    } else if #[cfg(miri)] {
        #[doc = "Interpreted support."]
        #[allow(dead_code)]
        pub(crate) mod second;
        #[path = "elsewhere.rs"]
        mod moved;
    } else {
        #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
        pub mod third;
        #[deprecated]
        mod fourth;
        #[cfg_attr(feature = "std", allow(dead_code), doc = "Conditionally documented.")]
        mod fifth;
        #[macro_use]
        mod imported;
    }
}
"#;
    let modules = [
        ("src/first.rs", "pub struct First;"),
        ("src/second.rs", "pub struct Second;"),
        ("src/third.rs", "pub struct Third;"),
        ("src/fourth.rs", "pub struct Fourth;"),
        ("src/fifth.rs", "pub struct Fifth;"),
        ("src/moved.rs", "pub struct Moved;"),
        ("src/imported.rs", "pub struct Imported;"),
    ];
    let found = registry_cfg_if_anchors(REGISTRY_CFG_IF, root, &modules);
    for (path, name, module) in [
        ("src/first.rs", "First", "first"),
        ("src/second.rs", "Second", "second"),
        ("src/third.rs", "Third", "third"),
        ("src/fourth.rs", "Fourth", "fourth"),
        ("src/fifth.rs", "Fifth", "fifth"),
    ] {
        let declared = declared_path(&found, path, name).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(declared, ["crate_root", module, name], "{path}");
    }
    // A `path` attribute moves the module away from its default file.
    assert_eq!(declared_path(&found, "src/moved.rs", "Moved"), None);
    // A `macro_use` attribute is not one a plain module keeps unchecked.
    assert_eq!(declared_path(&found, "src/imported.rs", "Imported"), None);
}

const GUARDED_MACRO: &str = r"
macro_rules! select {
    (#![$condition:meta] $($item:item)*) => {
        $(#[cfg($condition)] $item)*
    };
}
";

const GUARDED_INVOCATION: &str = r#"
select! {
    #![feature = "checked"]
    pub mod chosen;
}
"#;

const GUARDED_CHILD: &str = "pub fn used() -> u8 { leaf() }\nfn leaf() -> u8 { 1 }\n";
const GUARDED_FEATURE: &[&str] = &["feature=\"checked\""];
const GUARDED_MANIFEST: &str =
    "[package]\nname = 'crate-root'\nversion = '1.0.0'\n[features]\nchecked = []\nother = []\n";

#[test]
fn rust_captured_macro_predicate_places_only_selected_outline_modules() {
    const FIXED: &str = r#"
macro_rules! select {
    ($($item:item)*) => { $(#[cfg(feature = "checked")] $item)* };
}
select! { pub mod chosen; }
"#;
    let source = format!("{GUARDED_MACRO}{GUARDED_INVOCATION}");
    let direct = "#[cfg(feature = \"checked\")] pub mod chosen;";
    let ambiguous = source.replace("    (#![", "    ($($other:tt)*) => {};\n    (#![");
    let transformed = source.replace(
        "#[cfg($condition)] $item",
        "#[cfg($condition)] mod hidden {} $item",
    );
    let unknown = source.replace("feature = \"checked\"", "unknown_predicate");
    let inactive_invocation = source.replace("select! {", "#[cfg(any())]\nselect! {");
    let inactive_definition = source.replace("macro_rules!", "#[cfg(any())]\nmacro_rules!");
    let unknown_attribute = source.replace(
        "#[cfg($condition)] $item",
        "#[cfg($condition)] #[forged] $item",
    );
    let cases = [
        ("direct attribute", direct, GUARDED_FEATURE, true),
        ("fixed macro predicate", FIXED, GUARDED_FEATURE, true),
        ("captured predicate", source.as_str(), GUARDED_FEATURE, true),
        (
            "unselected feature",
            source.as_str(),
            &["feature=\"other\""][..],
            false,
        ),
        (
            "inactive invocation",
            inactive_invocation.as_str(),
            GUARDED_FEATURE,
            false,
        ),
        (
            "inactive definition",
            inactive_definition.as_str(),
            GUARDED_FEATURE,
            false,
        ),
        ("unknown predicate", unknown.as_str(), &[], false),
        (
            "unknown attribute",
            unknown_attribute.as_str(),
            GUARDED_FEATURE,
            false,
        ),
        ("multiple arms", ambiguous.as_str(), GUARDED_FEATURE, false),
        (
            "transformed items",
            transformed.as_str(),
            GUARDED_FEATURE,
            false,
        ),
    ];
    for (name, root, flags, expected) in cases {
        let root = format!("{root}\npub mod direct;\n");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/chosen.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            flags,
        );
        assert_guarded_module(&publication, "src/chosen.rs", name, expected);
    }
}

#[test]
fn rust_captured_macro_predicate_keeps_checked_imported_definitions_with_docs() {
    let documented = GUARDED_MACRO.replace(
        "#[cfg($condition)] $item",
        "#[cfg($condition)] #[cfg_attr(docsrs, doc(cfg($condition)))] $item",
    );
    for (guard, expected) in [("", true), ("#[cfg(any())]\n", false)] {
        let root = format!("{guard}#[macro_use] mod macros;\npub mod branch;\npub mod direct;");
        let inactive = GUARDED_INVOCATION
            .replace("checked", "other")
            .replace("chosen", "inactive");
        let branch = format!("{inactive}{GUARDED_INVOCATION}");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/macros.rs", &documented),
                ("src/branch.rs", &branch),
                ("src/branch/inactive.rs", GUARDED_CHILD),
                ("src/branch/chosen.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/branch/inactive.rs", guard, false);
        assert_guarded_module(&publication, "src/branch/chosen.rs", guard, expected);
    }
}

#[test]
fn rust_captured_macro_predicate_keeps_scope_after_checked_plain_outlines() {
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let shadowed = GUARDED_INVOCATION.replace(
        "pub mod chosen;",
        "pub mod chosen; macro_rules! select { ($($rest:tt)*) => {} }",
    );
    let opaque = format!("{GUARDED_INVOCATION} opaque! {{}}");
    let ambiguous = GUARDED_INVOCATION.replace("pub mod chosen;", "pub mod chosen; mod chosen;");
    let inner = format!("#![macro_use]\n{GUARDED_CHILD}");
    let guarded_inner = format!(
        r#"#![cfg_attr(feature = "checked", macro_use)]
{GUARDED_CHILD}"#
    );
    for (label, first, child, expected) in [
        (
            "two selected outlines",
            GUARDED_INVOCATION,
            GUARDED_CHILD,
            true,
        ),
        (
            "selected macro declaration",
            shadowed.as_str(),
            GUARDED_CHILD,
            false,
        ),
        (
            "opaque intervening macro",
            opaque.as_str(),
            GUARDED_CHILD,
            false,
        ),
        (
            "duplicate outline names",
            ambiguous.as_str(),
            GUARDED_CHILD,
            false,
        ),
        (
            "inner macro import",
            GUARDED_INVOCATION,
            inner.as_str(),
            false,
        ),
        (
            "conditional inner macro import",
            GUARDED_INVOCATION,
            guarded_inner.as_str(),
            false,
        ),
    ] {
        let root = format!("{GUARDED_MACRO}{first}{next} pub mod direct;");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/chosen.rs", child),
                ("src/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_macro_predicate_tracks_only_complete_named_import_effects() {
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    for (label, tail, expected) in [
        ("ordinary named import", "pub use chosen::used;", true),
        (
            "grouped renamed import",
            "pub use chosen::{used as alias};",
            true,
        ),
        ("wildcard import", "pub use chosen::*;", false),
        (
            "potential macro rebinding",
            "pub use chosen::used as select;",
            false,
        ),
        ("opaque sibling", "unknown! {}", false),
    ] {
        let first =
            GUARDED_INVOCATION.replace("pub mod chosen;", &format!("pub mod chosen; {tail}"));
        let root = format!("{GUARDED_MACRO}{first}{next} pub mod direct;");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/chosen.rs", GUARDED_CHILD),
                ("src/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/chosen.rs", label, true);
        assert_guarded_module(&publication, "src/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_keeps_macro_scope_after_a_checked_sibling_glob() {
    let root = format!("{GUARDED_MACRO} pub mod branch; pub mod direct;");
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let ordinary = format!("#[derive(Clone)] pub struct Marker;\n{GUARDED_CHILD}");
    let guarded = format!(
        r#"{GUARDED_CHILD}
        select! {{
            #![feature = "checked"]
            use crate::direct::preserved;
            struct Marker;
            impl Marker {{}}
        }}"#
    );
    let conflicting = format!(
        "{GUARDED_CHILD} macro_rules! select {{ ($($rest:tt)*) => {{}} }} pub(crate) use select;"
    );
    let unknown = format!("{GUARDED_CHILD} unknown! {{}}");
    let wildcard = format!("{GUARDED_CHILD} pub use self::unknown::*;");
    for (label, import, child, expected) in [
        (
            "checked sibling",
            "pub use self::chosen::*;",
            GUARDED_CHILD,
            true,
        ),
        (
            "checked inert attributes",
            "pub use self::chosen::*;",
            ordinary.as_str(),
            true,
        ),
        (
            "captured sibling items",
            "pub use self::chosen::*;",
            guarded.as_str(),
            true,
        ),
        (
            "unqualified glob",
            "pub use chosen::*;",
            GUARDED_CHILD,
            false,
        ),
        (
            "different module",
            "pub use self::unknown::*;",
            GUARDED_CHILD,
            false,
        ),
        (
            "competing macro",
            "pub use self::chosen::*;",
            conflicting.as_str(),
            false,
        ),
        (
            "opaque child item",
            "pub use self::chosen::*;",
            unknown.as_str(),
            false,
        ),
        (
            "transitive wildcard",
            "pub use self::chosen::*;",
            wildcard.as_str(),
            false,
        ),
        (
            "introduced macro name",
            "pub use self::chosen::*; use self::chosen::used as select;",
            GUARDED_CHILD,
            false,
        ),
    ] {
        let first =
            GUARDED_INVOCATION.replace("pub mod chosen;", &format!("pub mod chosen; {import}"));
        let branch = format!("{first}{next}");
        let result = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", child),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&result, "src/branch/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_keeps_scope_across_an_ordinary_extern_crate() {
    let first = GUARDED_INVOCATION.replace(
        "pub mod chosen;",
        "pub mod chosen; pub use self::chosen::*;",
    );
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let branch = format!("{first}{next}");
    let plain = "extern crate alloc;";
    let active = "#[cfg(feature = \"checked\")] extern crate alloc;";
    let inactive = "#[cfg(feature = \"off\")] extern crate alloc;";
    let unknown = "#[cfg(version(\"1.88\"))] extern crate alloc;";
    let macro_import = "#[macro_use] extern crate alloc;";
    let conditional_import = "#[cfg_attr(feature = \"checked\", macro_use)] extern crate alloc;";
    for (label, parent_extern, child_extern, expected) in [
        ("no extern", "", "", true),
        ("parent extern", plain, "", true),
        ("sibling extern", "", plain, true),
        ("both externs", plain, plain, true),
        ("selected parent extern", active, "", true),
        ("unselected parent extern", inactive, "", true),
        ("selected sibling extern", "", active, true),
        ("unselected sibling extern", "", inactive, true),
        ("unproved parent condition", unknown, "", false),
        ("unproved sibling condition", "", unknown, false),
        ("parent macro import", macro_import, "", false),
        ("sibling macro import", "", macro_import, false),
        ("conditional macro import", conditional_import, "", false),
    ] {
        let root = format!("{parent_extern} {GUARDED_MACRO} pub mod branch; pub mod direct;");
        let chosen = format!("{child_extern} #[derive(Debug)] pub struct Marker;\n{GUARDED_CHILD}");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", &chosen),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_checks_globs_in_the_selected_inline_module_profile() {
    let root = format!("{GUARDED_MACRO} pub mod branch; pub mod direct;");
    let first = GUARDED_INVOCATION.replace(
        "pub mod chosen;",
        "pub mod chosen; pub use self::chosen::*;",
    );
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let branch = format!("{first}{next}");
    let with_test = ["feature=\"checked\"", "test"];
    for (label, header, flags, expected) in [
        ("inactive test", "#[cfg(test)]", GUARDED_FEATURE, true),
        ("active test", "#[cfg(test)]", &with_test[..], false),
        (
            "inactive feature",
            "#[cfg(feature = \"off\")]",
            GUARDED_FEATURE,
            true,
        ),
        (
            "active feature",
            "#[cfg(feature = \"checked\")]",
            GUARDED_FEATURE,
            false,
        ),
        (
            "unknown predicate",
            "#[cfg(version(\"1.88\"))]",
            GUARDED_FEATURE,
            false,
        ),
        (
            "unresolved attribute",
            "#[cfg(test)] #[custom]",
            GUARDED_FEATURE,
            false,
        ),
        ("unguarded", "", GUARDED_FEATURE, false),
    ] {
        let chosen = format!(
            "{header} mod nested {{ use super::*; macro_rules! local {{ () => {{}} }} }} #[derive(Debug)] pub struct Marker;\n{GUARDED_CHILD}"
        );
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", &chosen),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            flags,
        );
        assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_keeps_active_inline_imports_in_their_own_scope() {
    let root = format!("{GUARDED_MACRO} pub mod branch; pub mod direct;");
    let first = GUARDED_INVOCATION.replace(
        "pub mod chosen;",
        "pub mod chosen; pub use self::chosen::*;",
    );
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let branch = format!("{first}{next}");
    for (label, nested, expected) in [
        (
            "ordinary inline scope",
            "mod nested { use super::*; }",
            true,
        ),
        (
            "selected inline scope",
            "#[cfg(feature = \"checked\")] mod nested { use super::*; }",
            true,
        ),
        (
            "ordinary tests",
            "mod nested { use super::*; #[test] fn check() { assert!(true); } }",
            true,
        ),
        (
            "unknown enclosing cfg",
            "#[cfg(version(\"1.88\"))] mod nested { use super::*; }",
            false,
        ),
        (
            "enclosing transformer",
            "#[custom] mod nested { use super::*; }",
            false,
        ),
        (
            "outer wildcard",
            "use crate::direct::*; mod nested { use super::*; }",
            false,
        ),
        (
            "macro import",
            "#[macro_use] mod nested { use super::*; macro_rules! imported { () => {} } }",
            false,
        ),
        (
            "macro export",
            "mod nested { use super::*; #[macro_export] macro_rules! exported { () => {} } }",
            false,
        ),
        (
            "opaque item macro",
            "mod nested { use super::*; unknown! {} }",
            false,
        ),
        (
            "opaque attribute",
            "mod nested { use super::*; #[custom] fn check() {} }",
            false,
        ),
    ] {
        let chosen = format!("{nested} #[derive(Debug)] pub struct Marker;\n{GUARDED_CHILD}");
        let test_profile = ["feature=\"checked\"", "test"];
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", &chosen),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            &test_profile,
        );
        assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_keeps_scope_across_inert_cfg_attribute_lists() {
    let first = GUARDED_INVOCATION.replace(
        "pub mod chosen;",
        "pub mod chosen; pub use self::chosen::*;",
    );
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let branch = format!("{first}{next}");
    let child = format!("#[derive(Debug)] pub struct Marker;\n{GUARDED_CHILD}");
    for (label, attribute, expected) in [
        (
            "one control",
            "#![cfg_attr(feature = \"checked\", allow(dead_code))]",
            true,
        ),
        (
            "active lint list",
            "#![cfg_attr(feature = \"checked\", allow(dead_code, unused), warn(unused_imports),)]",
            true,
        ),
        (
            "inactive lint list",
            "#![cfg_attr(feature = \"off\", allow(dead_code), warn(unused_imports))]",
            true,
        ),
        (
            "nested predicate and inert metadata",
            "#![cfg_attr(all(feature = \"checked\", not(test)), doc(hidden), allow(dead_code),)]",
            true,
        ),
        (
            "macro-importing arm",
            "#![cfg_attr(feature = \"checked\", allow(dead_code), macro_use)]",
            false,
        ),
        (
            "transforming arm",
            "#![cfg_attr(feature = \"checked\", allow(dead_code), custom)]",
            false,
        ),
        (
            "conditional declaration arm",
            "#![cfg_attr(feature = \"checked\", allow(dead_code), cfg(test))]",
            false,
        ),
        (
            "malformed separator",
            "#![cfg_attr(feature = \"checked\", allow(dead_code),, warn(unused_imports))]",
            false,
        ),
    ] {
        let root = format!("{attribute}\n{GUARDED_MACRO} pub mod branch; pub mod direct;");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", &child),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_keeps_scope_across_inactive_outer_globs() {
    let root = format!("{GUARDED_MACRO} pub mod branch; pub mod direct;");
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    for (label, import, expected) in [
        ("no import", "", true),
        (
            "inactive import",
            "#[cfg(not(feature = \"checked\"))] pub use self::fallback::*;",
            true,
        ),
        (
            "active import",
            "#[cfg(feature = \"checked\")] pub use self::fallback::*;",
            false,
        ),
        (
            "unknown import",
            "#[cfg(version(\"1.88\"))] pub use self::fallback::*;",
            false,
        ),
        (
            "unknown attribute",
            "#[cfg(not(feature = \"checked\"))] #[custom] pub use self::fallback::*;",
            false,
        ),
        ("unguarded import", "pub use self::fallback::*;", false),
    ] {
        let branch =
            format!("{GUARDED_INVOCATION} {import} {next} mod fallback {{ pub fn marker() {{}} }}");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", GUARDED_CHILD),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
    }
}

#[test]
fn rust_captured_predicate_keeps_scope_after_a_checked_ordinary_sibling_glob() {
    let root = format!("{GUARDED_MACRO} pub mod branch; pub mod direct;");
    let next = GUARDED_INVOCATION.replace("chosen", "later");
    let forwarded = format!(
        r#"{GUARDED_CHILD}
        select! {{
            #![feature = "checked"]
            use crate::direct::preserved;
            struct Marker;
            impl Marker {{}}
        }}"#
    );
    let conflict = format!(
        "{GUARDED_CHILD} macro_rules! select {{ ($($rest:tt)*) => {{}} }} pub(crate) use select;"
    );
    let opaque = format!("{GUARDED_CHILD} unknown! {{}}");
    // The glob target is charged by its tokens, so a trailing comment changes no charge.
    let commented = format!("{GUARDED_CHILD}\n// {}\n", "trailing ".repeat(64));
    let ambiguous = "pub mod chosen; pub mod chosen; pub use self::chosen::*;";
    for (label, prefix, child, expected) in [
        (
            "direct positive",
            "pub mod chosen; pub use self::chosen::*;",
            GUARDED_CHILD,
            true,
        ),
        (
            "checked child invocation",
            "pub mod chosen; pub use self::chosen::*;",
            forwarded.as_str(),
            true,
        ),
        (
            "active selected declaration",
            "#[cfg(feature=\"checked\")] pub mod chosen; pub use self::chosen::*;",
            GUARDED_CHILD,
            true,
        ),
        (
            "inactive target",
            "#[cfg(feature=\"off\")] pub mod chosen; pub use self::chosen::*;",
            GUARDED_CHILD,
            false,
        ),
        (
            "uncertain target",
            "#[cfg(version(\"1.88\"))] pub mod chosen; pub use self::chosen::*;",
            GUARDED_CHILD,
            false,
        ),
        (
            "unqualified route",
            "pub mod chosen; pub use chosen::*;",
            GUARDED_CHILD,
            false,
        ),
        (
            "missing declaration",
            "pub use self::chosen::*;",
            GUARDED_CHILD,
            false,
        ),
        (
            "later declaration",
            "pub use self::chosen::*; pub mod chosen;",
            GUARDED_CHILD,
            false,
        ),
        ("ambiguous declaration", ambiguous, GUARDED_CHILD, false),
        (
            "competing macro",
            "pub mod chosen; pub use self::chosen::*;",
            conflict.as_str(),
            false,
        ),
        (
            "opaque child macro",
            "pub mod chosen; pub use self::chosen::*;",
            opaque.as_str(),
            false,
        ),
        (
            "commented child",
            "pub mod chosen; pub use self::chosen::*;",
            commented.as_str(),
            true,
        ),
    ] {
        let branch = format!("{prefix} {next}");
        let publication = guarded_macro_publication(
            &[
                ("src/lib.rs", &root),
                ("src/branch.rs", &branch),
                ("src/branch/chosen.rs", child),
                ("src/branch/later.rs", GUARDED_CHILD),
                ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
            ],
            GUARDED_FEATURE,
        );
        assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
    }
}

const THREAD_LOCAL_CELL: &str =
    "pub(crate) static VALUE: std::cell::Cell<u8> = const { std::cell::Cell::new(2) };";

#[test]
fn rust_captured_predicate_keeps_scope_across_standard_thread_local_statics() {
    let braced = format!("thread_local! {{ {THREAD_LOCAL_CELL} }}");
    let imported = format!("use std::thread_local; {braced}");
    let parenthesized = "pub use ::std::thread_local; thread_local!( /// Count.\n #[allow(dead_code)] static FIRST: std::cell::Cell<u8> = std::cell::Cell::new(1); static SECOND: u8 = const { 2 } );";
    for (label, root, chosen, ordinary) in [
        ("imported standard macro", "", imported.as_str(), false),
        ("ordinary sibling glob", "", &imported, true),
        (
            "standard crate under no_std",
            "#![no_std] extern crate std;",
            &imported,
            false,
        ),
        (
            "qualified standard macro",
            "",
            &format!("std::{braced}"),
            false,
        ),
        (
            "absolute standard macro",
            "",
            &format!("::std::{braced}"),
            false,
        ),
        ("parenthesized expression statics", "", parenthesized, false),
        ("standard prelude macro", "", &braced, false),
        ("standard prelude ordinary glob", "", &braced, true),
    ] {
        assert_thread_local_scope(label, GUARDED_MANIFEST, root, chosen, ordinary, true);
    }
}

#[test]
fn rust_captured_predicate_refuses_unverified_thread_local_statics() {
    let braced = format!("thread_local! {{ {THREAD_LOCAL_CELL} }}");
    let imported = format!("use std::thread_local; {braced}");
    let renamed =
        format!("{GUARDED_MANIFEST}[dependencies]\nstd = {{ package = 'other', version = '1' }}\n");
    let shadow = "macro_rules! thread_local { ($($rest:tt)*) => {}; }";
    for (label, manifest, root, chosen, ordinary) in [
        (
            "no_std root without import",
            GUARDED_MANIFEST,
            "#![no_std] extern crate std;",
            braced.as_str(),
            false,
        ),
        (
            "no_std ordinary glob without import",
            GUARDED_MANIFEST,
            "#![no_std] extern crate std;",
            &braced,
            true,
        ),
        (
            "second macro binding",
            GUARDED_MANIFEST,
            "",
            &format!("{imported} use crate::direct::preserved as thread_local;"),
            false,
        ),
        (
            "local shadowing",
            GUARDED_MANIFEST,
            "",
            &format!("{shadow} {imported}"),
            false,
        ),
        (
            "inherited shadowing",
            GUARDED_MANIFEST,
            shadow,
            &imported,
            false,
        ),
        (
            "local crate name",
            GUARDED_MANIFEST,
            "",
            &format!("use crate::direct as std; std::{braced}"),
            false,
        ),
        (
            "renamed crate under no_std",
            GUARDED_MANIFEST,
            "#![no_std] |extern crate alloc as std;",
            &imported,
            false,
        ),
        (
            "custom same-named dependency",
            &renamed,
            "",
            &imported,
            false,
        ),
        (
            "nested macro argument",
            GUARDED_MANIFEST,
            "",
            "use std::thread_local; thread_local! { static VALUE: u8 = const { line!() as u8 }; }",
            false,
        ),
        (
            "other declared item",
            GUARDED_MANIFEST,
            "",
            "use std::thread_local; thread_local! { pub struct Hidden; }",
            false,
        ),
        (
            "unsupported attribute",
            GUARDED_MANIFEST,
            "",
            &format!("use std::thread_local; thread_local! {{ #[cfg(test)] {THREAD_LOCAL_CELL} }}"),
            false,
        ),
    ] {
        assert_thread_local_scope(label, manifest, root, chosen, ordinary, false);
    }
}

/// Checks the module after a glob of a sibling with `chosen` thread-local items. Text of
/// `root` after `|` follows the module declarations. An `ordinary` glob is written outside
/// the selecting invocation.
fn assert_thread_local_scope(
    label: &str,
    manifest: &str,
    root: &str,
    chosen: &str,
    ordinary: bool,
    expected: bool,
) {
    let (prefix, suffix) = root.split_once('|').unwrap_or((root, ""));
    let root = format!("{prefix} {GUARDED_MACRO} pub mod branch; pub mod direct; {suffix}");
    let glob = if ordinary {
        "pub mod chosen; pub use self::chosen::*;".to_owned()
    } else {
        GUARDED_INVOCATION.replace(
            "pub mod chosen;",
            "pub mod chosen; pub use self::chosen::*;",
        )
    };
    let branch = format!("{glob} {}", GUARDED_INVOCATION.replace("chosen", "later"));
    let chosen = format!("{chosen} #[derive(Debug)] pub struct Work;\n{GUARDED_CHILD}");
    let publication = guarded_manifest_publication(
        manifest,
        &[
            ("src/lib.rs", &root),
            ("src/branch.rs", &branch),
            ("src/branch/chosen.rs", &chosen),
            ("src/branch/later.rs", GUARDED_CHILD),
            ("src/direct.rs", "pub fn preserved() -> u8 { 2 }\n"),
        ],
        GUARDED_FEATURE,
        true,
    );
    assert_guarded_module(&publication, "src/branch/later.rs", label, expected);
}

fn assert_guarded_module(
    publication: &rift_protocol::index::PackagePublication,
    path: &str,
    control: &str,
    expected: bool,
) {
    let call = "leaf()";
    let call_start = u64::try_from(GUARDED_CHILD.find(call).expect("written invocation"))
        .expect("source offset");
    let call_end = call_start + u64::try_from(call.len()).expect("call length");
    let unit = publication
        .units
        .iter()
        .find(|unit| unit.path.0 == path)
        .expect("retained original module bytes");
    assert_eq!(unit.source, GUARDED_CHILD);
    assert!(unit.source_complete);
    assert!(publication.declarations.iter().any(|row| {
        row.symbol.as_str().ends_with("/direct#preserved")
            && row.unit.as_str().ends_with("src/direct.rs")
    }));
    let module = path
        .rsplit('/')
        .next()
        .and_then(|file| file.strip_suffix(".rs"))
        .expect("module name");
    let caller = format!("/{module}#used");
    let target = format!("/{module}#leaf");
    let used = publication.declarations.iter().any(|row| {
        row.symbol.as_str().ends_with(&caller)
            && row.unit == unit.unit
            && row.source == "pub fn used() -> u8 { leaf() }"
    });
    assert_eq!(used, expected, "{control}");
    let calls_leaf = publication.edges.iter().any(|edge| {
        edge.kinds == [rift_protocol::read::EdgeKind::Calls]
            && edge.from.as_str().ends_with(&caller)
            && edge.to.as_str().ends_with(&target)
            && edge.occurrence.as_ref().is_some_and(|site| {
                site.unit == unit.unit
                    && site.range.start == call_start
                    && site.range.end == call_end
            })
    });
    assert_eq!(calls_leaf, expected, "{control}");
}

fn guarded_macro_publication(
    files: &[(&str, &str)],
    flags: &[&str],
) -> rift_protocol::index::PackagePublication {
    guarded_manifest_publication(GUARDED_MANIFEST, files, flags, false)
}

/// The publication of `files`, with the captured library root `src/lib.rs` when
/// `library` is set.
fn guarded_manifest_publication(
    manifest_source: &str,
    files: &[(&str, &str)],
    flags: &[&str],
    library: bool,
) -> rift_protocol::index::PackagePublication {
    let package = PackageIdentity {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "crate-root".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture package owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )
    .expect("fixture source origin");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest_key = crate::test_capture::captured_key(manifest_source);
    let metadata = [keyed(&manifest, manifest_source, &manifest_key)];
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let paths = files
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("fixture path"))
        .collect::<Vec<_>>();
    let files_keys = files
        .iter()
        .map(|(_, text)| crate::test_capture::captured_key(text))
        .collect::<Vec<_>>();
    let sources = paths
        .iter()
        .zip(files)
        .zip(&files_keys)
        .map(|((path, (_, source)), key)| keyed(path, source, key))
        .collect::<Vec<_>>();
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(16, 16_384),
    )
    .expect("authored package")
    .with_framework_context(&metadata, &[])
    .expect("captured manifest");
    let input = match sources
        .iter()
        .find(|source| source.path().as_str() == "src/lib.rs")
    {
        Some(root) if library => input
            .with_library(&owner, metadata[0], *root)
            .expect("selected library root"),
        _ => input,
    };
    let input = if flags.is_empty() {
        input
    } else {
        input
            .with_rust_configuration(&manifest, flags)
            .expect("selected Cargo flags")
    };
    crate::PackageAnalyzer::analyze(input, 1)
        .expect("published package")
        .into_parts()
        .0
}

/// The prepared namespace of one released crate, owned as [`selected_anchors`] owns it.
fn prepared_package(selected: &[(&str, &str)]) -> super::super::PreparedModule {
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "crate-root".to_owned(),
                version: "1.0.0".to_owned(),
            },
        }),
        SourceKind::Authored,
    )
    .expect("actual owner origin");
    let manifest = format!("{MANIFEST}[features]\noff=[]\n");
    prepared_for_context(
        &[("Cargo.toml", manifest.as_str())],
        selected,
        None,
        false,
        &crate_owner(),
        &origin,
        false,
    )
}

fn export_pairs(prepared: &super::super::PreparedModule) -> Vec<(&str, &str)> {
    prepared
        .exports
        .iter()
        .map(|export| (export.identity.as_str(), export.target.as_str()))
        .collect()
}

const PACKAGE_ROOT: &str = "rift://symbol/rust/crate_root";

#[test]
fn a_module_two_integration_tests_declare_has_both_package_paths() {
    let prepared = prepared_package(&[
        ("src/lib.rs", "pub fn library() {}"),
        (
            "tests/first.rs",
            "mod common; fn first() { common::helper(); }",
        ),
        (
            "tests/second.rs",
            "mod common; fn second() { common::helper(); }",
        ),
        ("tests/common/mod.rs", "pub fn helper() {}"),
    ]);
    // Cargo compiles the helper once in each test crate.
    assert!(prepared.outside_modules.is_empty());
    assert_addresses(
        &prepared,
        &[
            ("src/lib.rs", "library", "crate_root#library"),
            ("tests/first.rs", "first", "first#first"),
            ("tests/second.rs", "second", "second#second"),
        ],
    );
    assert_projected(
        &prepared,
        "tests/common/mod.rs",
        "helper",
        &["first/common#helper", "second/common#helper"],
    );
}

#[test]
fn a_file_module_inside_nested_inline_modules_keeps_every_enclosing_name() {
    let found = selected_anchors(
        &[("Cargo.toml", MANIFEST)],
        &[
            (
                "src/lib.rs",
                "pub mod outer { pub mod inner { pub mod leaf; } }",
            ),
            ("src/outer/inner/leaf.rs", "pub fn reached() {}"),
        ],
        None,
        false,
    );
    let identity = SymbolAddress::parse(found["src/outer/inner/leaf.rs"]["reached"].as_str())
        .expect("captured module identity");
    assert_eq!(
        identity.qualified_path(),
        ["crate_root", "outer", "inner", "leaf", "reached"]
    );
}

#[test]
fn inactive_declarations_leave_each_reexported_name_available() {
    let mut exports = library_exports(
        r"
        mod source {
            pub struct Task { #[cfg(any())] platform: usize }
            pub fn start() { #[cfg(any())] let unused = 0; }
            pub const LIMIT: usize = 1;
            pub static COUNT: usize = 2;
            pub fn notify() {}
        }
        #[cfg(any())] pub struct Task;
        pub use crate::source::Task;
        pub mod outer {
            pub mod inner {
                #[cfg(any())] pub fn start() {}
                #[cfg(any())] pub const LIMIT: usize = 0;
                #[cfg(any())] pub static COUNT: usize = 0;
                #[cfg(any())] macro_rules! notify { () => {} }
                pub use crate::source::{start, LIMIT, COUNT, notify};
            }
        }
        ",
    );
    exports.sort();
    let expected = [
        ("app#Task", "Task"),
        ("app/outer/inner#COUNT", "COUNT"),
        ("app/outer/inner#LIMIT", "LIMIT"),
        ("app/outer/inner#notify", "notify"),
        ("app/outer/inner#start", "start"),
    ]
    .map(|(alias, name)| (alias.to_owned(), format!("app/source#{name}")));
    assert_eq!(exports, expected);
}

#[test]
fn inactive_named_imports_do_not_reserve_glob_members() {
    for visibility in ["", "pub "] {
        let exports = library_exports(&format!(
            "mod selected {{ pub struct Task; }}
             mod other {{ pub struct Task; }}
             pub mod outer {{ pub mod inner {{
                 #[cfg(any())] {visibility}use crate::other::Task;
                 pub use crate::selected::*;
             }} }}"
        ));
        assert_eq!(
            exports,
            [(
                "app/outer/inner#Task".to_owned(),
                "app/selected#Task".to_owned()
            )],
            "visibility {visibility:?}"
        );
    }
}

#[test]
fn an_active_or_unknown_declaration_still_shadows_a_glob() {
    for condition in ["", "#[cfg(unknown)]"] {
        let exports = library_exports(&format!(
            "mod other {{ pub fn start() {{}} }}
             #[cfg(any())] pub fn start() {{}}
             {condition} pub fn start() {{ #[cfg(any())] let unused = 0; }}
             pub use crate::other::*;"
        ));
        assert!(exports.is_empty(), "{condition}: {exports:?}");
    }
}

#[test]
fn reexports_under_inactive_and_unknown_conditions_publish_no_alias() {
    let prepared = prepared_package(&[(
        "src/lib.rs",
        "mod shapes { pub struct Circle; pub struct Square; pub struct Line; }\n\
         #[cfg(feature = \"off\")] pub use shapes::Circle as Round;\n\
         #[cfg(unknown)] pub use shapes::Line as Segment;\n\
         pub use shapes::Square;\n",
    )]);
    assert_eq!(
        export_pairs(&prepared),
        [(
            format!("{PACKAGE_ROOT}#Square").as_str(),
            format!("{PACKAGE_ROOT}/shapes#Square").as_str()
        )]
    );
    assert!(prepared.unresolved_exports);
}

#[test]
fn a_macro_reexported_at_its_own_path_publishes_no_alias() {
    let prepared = prepared_package(&[(
        "src/lib.rs",
        "macro_rules! helper { () => {} }\npub(crate) use helper;\n\
         mod shapes { pub fn area() { struct Scratch; } }\npub use shapes::area;\n",
    )]);
    // The function-local `Scratch` has no module path, so it never stands for `area`.
    assert_eq!(
        export_pairs(&prepared),
        [(
            format!("{PACKAGE_ROOT}#area").as_str(),
            format!("{PACKAGE_ROOT}/shapes#area").as_str()
        )]
    );
}

#[test]
fn transparent_item_macros_accept_hidden_documentation_and_refuse_comment_prefixes() {
    let body =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    for (definition, reached) in [
        (format!("#[doc(hidden)]\n{body}"), true),
        (
            format!("#![cfg_attr(docsrs, feature(doc_cfg))]\n{body}"),
            true,
        ),
        (
            format!("/// Expands each item when the runtime is enabled.\n{body}"),
            false,
        ),
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                (
                    "src/lib.rs",
                    "#[macro_use] mod macros; cfg_rt! { pub mod runtime; }",
                ),
                ("src/macros.rs", definition.as_str()),
                ("src/runtime.rs", "pub fn start() {}"),
            ],
            None,
            false,
        );
        assert_eq!(
            found.contains_key("src/runtime.rs"),
            reached,
            "{definition}"
        );
    }
}

#[test]
fn module_scope_tracks_nested_use_groups_and_relative_heads() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::module_scope_tracks_nested_use_groups_and_relative_heads"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("src/lib.rs").expect("Rust source path");
    let text = r"
        use self::outer::{self as Renamed, Item as Root};
        use ::outer::Item as GlobalRoot;
        use super::Item as PastRoot;
        impl GlobalRoot { fn root() {} }
        mod outer {
            pub struct Item;
            use self::inner::{self as Nested, Item as Child};
            use ::inner::{Item as GlobalChild};
            impl GlobalChild { fn child() {} }
            mod inner {
                pub struct Item;
                use super::{Item as Parent, self as ParentModule};
                use self::Item as Local;
                use crate::outer::Item as CrateRoot;
                use super::super::super::Item as PastNestedRoot;
                fn block() { use super::Item as Block; }
            }
        }
    ";
    let syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            rift_syntax::SyntaxLimits::default(),
        )
        .expect("Rust syntax")
        .into_facts();
    let file = super::super::SelectedFile {
        path: &path,
        source: text,
        syntax: &syntax,
        identity: fixture_file_key_1.clone(),
    };
    let anchors = anchors(&[("Cargo.toml", MANIFEST)], path.as_str(), text);
    let namespace = vec!["crate_root".to_owned()];
    let scope = super::module_scope::ModuleScope::new(&file, &namespace, &anchors);
    let mut imports = Vec::new();
    for imported in syntax.static_facts().expect("Rust facts").rust_uses() {
        let name = scope.name(text, imported).expect("bound name");
        let Some(module) = scope.module_of(imported.scope) else {
            assert_eq!(name, "Block");
            continue;
        };
        let segments =
            super::module_scope::import_segments(&file, &imported.path).expect("use path");
        assert_eq!(
            segments.global,
            matches!(name.as_str(), "GlobalRoot" | "GlobalChild")
        );
        // Reexports keep their existing interpretation of global paths.
        let target = super::requested_path(module, &segments.segments).map(|path| path.join("::"));
        imports.push((module.join("::"), name, target));
    }
    let imports = imports
        .iter()
        .map(|(module, name, target)| (module.as_str(), name.as_str(), target.as_deref()))
        .collect::<Vec<_>>();
    let outer = "crate_root::outer";
    let inner = "crate_root::outer::inner";
    assert_eq!(
        imports,
        [
            ("crate_root", "Root", Some("crate_root::outer::Item")),
            ("crate_root", "Renamed", Some(outer)),
            ("crate_root", "GlobalRoot", Some("crate_root::outer::Item")),
            ("crate_root", "PastRoot", None),
            (outer, "Child", Some("crate_root::outer::inner::Item")),
            (outer, "Nested", Some(inner)),
            (outer, "GlobalChild", Some("crate_root::outer::inner::Item")),
            (inner, "ParentModule", Some(outer)),
            (inner, "Parent", Some("crate_root::outer::Item")),
            (inner, "Local", Some("crate_root::outer::inner::Item")),
            (inner, "CrateRoot", Some("crate_root::outer::Item")),
            (inner, "PastNestedRoot", None),
        ]
    );
    // A global import must not give an implementation a same-named local type's identity.
    let found = placed(&[(path.as_str(), text)]);
    for (name, expected) in [
        ("GlobalRoot::root", "GlobalRoot/root"),
        ("outer::GlobalChild::child", "outer/GlobalChild/child"),
    ] {
        assert_eq!(
            found[&(path.as_str().to_owned(), name.to_owned())],
            expected
        );
    }
}

/// The re-exports of one library file: each address with the one it stands for, in the
/// order they were resolved.
fn library_exports(source: &str) -> Vec<(String, String)> {
    let prepared = prepared_project(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        &[("src/lib.rs", source)],
    );
    let address = |address: &SymbolAddress| {
        let address = address.as_str();
        address
            .strip_prefix("rift://symbol/rust/")
            .unwrap_or(address)
            .to_owned()
    };
    prepared
        .exports
        .iter()
        .map(|export| (address(&export.identity), address(&export.target)))
        .collect()
}

#[test]
fn a_long_chain_of_re_exports_reads_each_link_once() {
    const LINKS: usize = 2_000;
    let chain = |name: &str| {
        let links = (0..LINKS)
            .map(|link| {
                format!(
                    "pub mod m{link} {{ pub use super::m{}::{name}; }}\n",
                    link + 1
                )
            })
            .collect::<Vec<_>>()
            .concat();
        format!("{links}pub mod m{LINKS} {{ pub struct Item; }}\n")
    };
    let mut sorted = Vec::new();
    // One name moves up one module with each pass over the globs, and in source order each
    // named import waits for the one below it.
    for name in ["*", "Item"] {
        let mut exports = library_exports(&chain(name));
        let (globs, requests) = super::EXPORT_WORK.get();
        assert_eq!(exports.len(), LINKS, "{name}");
        assert!(globs <= 10 * LINKS, "{name}: {globs}");
        assert!(requests <= 2 * LINKS, "{name}: {requests}");
        let target = format!("app/m{LINKS}#Item");
        assert!(exports.iter().all(|(_, to)| *to == target), "{name}");
        exports.sort();
        sorted.push(exports);
    }
    assert_eq!(sorted[0], sorted[1]);
}

#[test]
fn a_cycle_of_glob_re_exports_gives_each_module_the_names_of_the_others() {
    let exports = library_exports(
        "pub mod a { pub use super::b::*; pub struct A; }\n\
         pub mod b { pub use super::c::*; pub struct B; }\n\
         pub mod c { pub use super::a::*; pub struct C; }\n",
    );
    let expected = [
        ("app/a#B", "app/b#B"),
        ("app/b#C", "app/c#C"),
        ("app/c#A", "app/a#A"),
        ("app/a#C", "app/c#C"),
        ("app/b#A", "app/a#A"),
        ("app/c#B", "app/b#B"),
    ];
    assert_eq!(
        exports,
        expected.map(|(from, to)| (from.to_owned(), to.to_owned()))
    );
    let (globs, _) = super::EXPORT_WORK.get();
    assert!(globs <= 60, "{globs}");
}

/// The files one request for the module sources of `src/held.rs` names while the build holds
/// `held`, and the steps the placement of the modules took for it.
fn requested_sources(held: &[(&str, &str)], requested: RequestedSources) -> (Vec<String>, usize) {
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let captured = held
        .iter()
        .chain(&[("Cargo.toml", MANIFEST)])
        .map(|(path, text)| {
            let path = ProjectPath::new(*path).expect("captured path");
            (path, *text, crate::test_capture::captured_key(text))
        })
        .collect::<Vec<_>>();
    let sources = captured
        .iter()
        .map(|(path, text, key)| keyed(path, text, key))
        .collect::<Vec<_>>();
    let (files, metadata) = sources.split_at(held.len());
    let limits = ExactPackageLimits::new(20, 16 * 1024 * 1024);
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        files,
        metadata,
        &[],
        limits,
    )
    .expect("bounded project context");
    let documents = files
        .iter()
        .map(|file| {
            crate::IndexedFile::new_with_shared_syntax(
                file.path().clone(),
                std::sync::Arc::new(file.text().to_owned()),
                file.identity().expect("captured fixture").clone(),
                false,
                keyed_facts(*file, input.syntax()),
            )
        })
        .collect::<Vec<_>>();
    let selected = std::iter::once(ProjectPath::new("src/held.rs").expect("selected path"));
    super::WALK_WORK.set((0, 0));
    let sources = input
        .module_source_paths(
            &documents.iter().collect::<Vec<_>>(),
            (
                &|path| ["src/lib.rs", "src/held.rs", "src/shape.rs"].contains(&path),
                &|_| Ok(Vec::new()),
            ),
            &selected.collect(),
            requested,
        )
        .expect("bounded request");
    let names = sources.iter().map(|path| path.as_str().to_owned());
    (names.collect(), super::WALK_WORK.get().1)
}

#[test]
fn a_request_places_the_modules_only_to_find_the_missing_file_of_a_type() {
    let files = [
        ("src/lib.rs", "pub mod held;\npub mod shape;\n"),
        (
            "src/held.rs",
            "impl crate::shape::Held { pub fn held(&self) {} }\n",
        ),
        ("src/shape.rs", "pub struct Held;\n"),
    ];
    let (modules, steps) = requested_sources(&files[..2], RequestedSources::Modules);
    assert_eq!(modules, ["src/held.rs", "src/lib.rs"]);
    assert_eq!(steps, 0);
    let (types, steps) = requested_sources(&files[..2], RequestedSources::ModulesAndTypes);
    assert_eq!(types, ["src/held.rs", "src/lib.rs", "src/shape.rs"]);
    assert!(steps > 0);
    let (all, steps) = requested_sources(&files, RequestedSources::ModulesAndTypes);
    assert_eq!(all, ["src/held.rs", "src/lib.rs"]);
    assert_eq!(steps, 0);
}

#[test]
fn a_request_names_the_modules_beside_a_file_a_path_attribute_names() {
    let files = [
        ("src/lib.rs", "#[path = \"held.rs\"]\npub mod renamed;\n"),
        ("src/held.rs", "pub mod shape;\n"),
    ];
    let (modules, _) = requested_sources(&files, RequestedSources::Modules);
    assert_eq!(modules, ["src/held.rs", "src/lib.rs", "src/shape.rs"]);
}

#[test]
fn a_child_module_must_be_enabled_in_the_same_build_as_its_parent() {
    use super::{Admission, Declaring};
    let tests = Admission {
        normal: Some(false),
        test: Some(true),
    };
    let ordinary = Admission {
        normal: Some(true),
        test: Some(false),
    };
    let declaring = std::collections::BTreeMap::from([
        (
            "parent".to_owned(),
            vec![("root".to_owned(), Declaring::Known(tests))],
        ),
        (
            "child".to_owned(),
            vec![("parent".to_owned(), Declaring::Known(ordinary))],
        ),
    ]);
    let admitted = super::module_admission(&declaring, &std::collections::BTreeSet::new(), 2);
    assert_eq!(admitted["parent"], tests);
    assert_eq!(admitted["child"], Admission::both(Some(false)));
}

#[test]
fn unnamed_modules_cannot_place_children_in_the_parent_directory() {
    for source in [
        "mod { mod child; } pub fn kept() {}",
        r#"#[path "a.rs"] mod child; pub fn kept() {}"#,
        "mod /* note */ { pub fn lost() {} mod child; } pub fn kept() {}",
    ] {
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[("src/lib.rs", source), ("src/child.rs", "pub fn lost() {}")],
            None,
            false,
        );
        assert!(found["src/lib.rs"].contains_key("kept"));
        assert!(!found.contains_key("src/child.rs"));
    }
}

#[test]
fn shared_module_paths_follow_the_features_of_each_compiling_package() {
    const COMMON: &str = r#"#[cfg_attr(feature="wide", path="wide.rs")]
        #[cfg_attr(not(feature="wide"), path="narrow.rs")]
        pub mod leaf;"#;
    for (library, test, wide) in [
        (
            r#"#[path="right/src/shared.rs"] pub mod shared;"#,
            "pub fn check() {}",
            "outer/shared/leaf#Wide",
        ),
        (
            "pub fn helper() {}",
            r#"#[path="../right/src/shared.rs"] pub mod shared;"#,
            "check/shared/leaf#Wide",
        ),
    ] {
        let prepared = prepared_workspace(
            &[
                ("Cargo.toml", "[workspace]\nmembers=['left','left/right']\n"),
                (
                    "left/Cargo.toml",
                    "[package]\nname='left'\nversion='0.1.0'\n[lib]\nname='outer'\npath='lib.rs'\n[features]\nwide=[]\ndefault=['wide']\n",
                ),
                (
                    "left/right/Cargo.toml",
                    "[package]\nname='right'\nversion='0.1.0'\n[features]\nwide=[]\n",
                ),
            ],
            &[
                ("left/lib.rs", library),
                ("left/tests/check.rs", test),
                ("left/right/src/lib.rs", "pub mod shared;"),
                ("left/right/src/shared.rs", COMMON),
                ("left/right/src/wide.rs", "pub struct Wide;"),
                ("left/right/src/narrow.rs", "pub struct Narrow;"),
            ],
        );
        assert_addresses(
            &prepared,
            &[
                ("left/right/src/wide.rs", "Wide", wide),
                (
                    "left/right/src/narrow.rs",
                    "Narrow",
                    "right/shared/leaf#Narrow",
                ),
            ],
        );
        assert_projected(&prepared, "left/right/src/wide.rs", "Wide", &[]);
        assert_projected(&prepared, "left/right/src/narrow.rs", "Narrow", &[]);
    }
}

#[test]
fn the_crate_root_distinguishes_a_test_and_library_named_check() {
    let prepared = prepared_workspace(
        &[
            ("Cargo.toml", "[workspace]\nmembers=['a','a/b']\n"),
            (
                "a/Cargo.toml",
                "[package]\nname='a'\nversion='0.1.0'\n[features]\nwide=[]\ndefault=['wide']\n",
            ),
            (
                "a/b/Cargo.toml",
                "[package]\nname='b'\nversion='0.1.0'\n[lib]\nname='check'\n[features]\nwide=[]\n",
            ),
        ],
        &[
            ("a/src/lib.rs", "pub fn a() {}"),
            (
                "a/tests/check.rs",
                r#"#[path="../b/src/common.rs"] pub mod taken;"#,
            ),
            ("a/b/src/lib.rs", "pub mod common;"),
            (
                "a/b/src/common.rs",
                r#"#[cfg_attr(feature="wide", path="wide.rs")]
                #[cfg_attr(not(feature="wide"), path="narrow.rs")] pub mod leaf;"#,
            ),
            ("a/b/src/wide.rs", "pub struct Wide;"),
            ("a/b/src/narrow.rs", "pub struct Narrow;"),
        ],
    );
    assert_addresses(
        &prepared,
        &[
            ("a/b/src/wide.rs", "Wide", "check/taken/leaf#Wide"),
            ("a/b/src/narrow.rs", "Narrow", "check/common/leaf#Narrow"),
        ],
    );
    assert_projected(&prepared, "a/b/src/wide.rs", "Wide", &[]);
    assert_projected(&prepared, "a/b/src/narrow.rs", "Narrow", &[]);
    assert_eq!(prepared.rust_packages["a/b/src/wide.rs"], "a");
    assert_eq!(prepared.rust_packages["a/b/src/narrow.rs"], "a/b");
}

#[test]
fn dependency_calls_reads_and_types_select_the_matching_declaration() {
    use rift_protocol::read::{EdgeDerivation, EdgeKind};

    let target = local_alias_analysis(
        &[("src/lib.rs", "pub struct Make {} pub fn Make() {}")],
        LOCAL_ALIAS_MANIFEST,
    );
    let manifest = "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n";
    let source =
        "pub fn run(_: serde_core::Make) { serde_core::Make(); let _ = serde_core::Make; }";
    let analysis = external_alias_analysis(
        target.publication(),
        &[("src/lib.rs", source)],
        manifest,
        true,
    );
    for (kind, name) in [
        (EdgeKind::Calls, "Make@value"),
        (EdgeKind::Reads, "Make@value"),
        (EdgeKind::HasType, "Make@type"),
    ] {
        let address = format!("rift://symbol/rust/serde_core#{name}");
        let declaration = target
            .publication()
            .declarations
            .iter()
            .find(|row| row.symbol.as_str() == address)
            .expect("declaration in the selected namespace");
        let edges = analysis
            .publication()
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds.contains(&kind) && edge.to.as_str().contains("/serde_core#Make")
            })
            .collect::<Vec<_>>();
        assert_eq!(edges.len(), 1, "{kind:?} {edges:?}");
        let edge = edges[0];
        assert_eq!(edge.to, declaration.symbol);
        assert_eq!(edge.derivation, EdgeDerivation::Resolution);
        assert_eq!(
            edge.target_revision.as_ref(),
            Some(&target.publication().revision)
        );
        let binding = edge.target_source.as_ref().expect("defining contribution");
        assert_eq!(binding.unit, declaration.unit);
        assert_eq!(binding.range, declaration.range);
    }
}

#[test]
fn dependency_value_reads_share_the_defining_binding_in_both_passes() {
    use rift_protocol::read::{EdgeDerivation, EdgeKind};
    let target = local_alias_analysis(
        &[
            ("src/lib.rs", "pub mod imp; pub use crate::imp::FLAG;"),
            (
                "src/imp.rs",
                "pub const FLAG: u8 = 1; pub trait NotValue {}",
            ),
        ],
        "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n",
    );
    let manifest = "[package]\nname='serde'\nversion='1.0.228'\n[lib]\npath='src/lib.rs'\n[dependencies]\nserde_core='=1.0.228'\n";
    let source = "fn take(_: u8) {} pub fn run() { let _ = serde_core::FLAG; take(serde_core::FLAG); let _ = serde_core::imp::FLAG; let _ = serde_core::MISSING; let _ = serde_core::imp::NotValue; }";
    for admitted in [false, true, false] {
        let analysis = external_alias_analysis(
            target.publication(),
            &[("src/lib.rs", source)],
            manifest,
            admitted,
        );
        let reads = analysis
            .publication()
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds.contains(&EdgeKind::Reads) && edge.to.as_str().contains("/serde_core")
            })
            .collect::<Vec<_>>();
        assert_eq!(reads.len(), if admitted { 3 } else { 0 });
        for edge in reads {
            assert_eq!(edge.to.as_str(), "rift://symbol/rust/serde_core/imp#FLAG");
            assert_eq!(edge.derivation, EdgeDerivation::Resolution);
            assert!(edge.target_source.is_some());
            assert_eq!(
                edge.target_revision.as_ref(),
                Some(&target.publication().revision)
            );
        }
    }
}

#[test]
fn macro_module_items_keep_attributes_and_inline_module_paths() {
    let definition =
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"rt\")] $item )* } }";
    for (invocation, path, expected) in [
        (
            "cfg_rt! { #[cfg(unix)] pub mod inner; }",
            "src/inner.rs",
            "crate_root/inner",
        ),
        (
            "cfg_rt! { #[allow(dead_code)] pub mod inner; }",
            "src/inner.rs",
            "crate_root/inner",
        ),
        (
            "pub mod outer { pub mod deeper { cfg_rt! { #[allow(dead_code)] pub mod inner; fn other() {} } } }",
            "src/outer/deeper/inner.rs",
            "crate_root/outer/deeper/inner",
        ),
        (
            "pub mod outer { cfg_rt! { pub mod inner; } }",
            "src/outer/inner.rs",
            "crate_root/outer/inner",
        ),
    ] {
        let root = format!("{definition}\n{invocation}");
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[("src/lib.rs", &root), (path, "pub struct Inner;")],
            None,
            false,
        );
        assert_eq!(
            found[path]["Inner"].as_str(),
            format!("rift://symbol/rust/{expected}#Inner"),
            "{root}"
        );
    }
}

#[test]
fn a_macro_module_keeps_its_file_beside_a_broken_function() {
    for tail in [
        "pub struct V; impl V { pub fn h() where (): Copy {} }",
        "pub fn broken( {}",
    ] {
        let root = format!(
            "macro_rules! items {{ ($($item:item)*) => {{ $( #[cfg(feature = \"rt\")] $item )* }} }}\nitems! {{ pub mod inner; }}\npub fn f() {{ inner::leaf(); }}\n{tail}"
        );
        let found = selected_anchors(
            &[("Cargo.toml", MANIFEST)],
            &[
                ("src/lib.rs", &root),
                ("src/inner.rs", "pub fn leaf() {} pub fn g() { leaf(); }"),
            ],
            None,
            false,
        );
        for name in ["leaf", "g"] {
            assert_eq!(
                found["src/inner.rs"][name].as_str(),
                format!("rift://symbol/rust/crate_root/inner#{name}")
            );
        }
    }
}

#[test]
fn initializer_blocks_separate_locals_but_keep_the_implemented_type() {
    let source = "pub struct Outer; pub trait Tr { fn run(); } const _: () = { impl Tr for Outer { fn run() {} } struct Inner; impl Inner { fn f() {} } }; static S: () = { struct Inner; };";
    let paths = placed(&[("src/lib.rs", source)]);
    let locals = paths
        .values()
        .filter(|path| path.ends_with("/Inner"))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(locals.len(), 2, "{paths:?}");
    assert!(paths.values().any(|path| path == "Outer/run"), "{paths:?}");
    assert!(
        paths.values().any(|path| path.ends_with("/Inner/f")),
        "{paths:?}"
    );
}

#[test]
fn nested_initializer_impl_uses_the_nearest_type_or_import() {
    for (local, expected) in [
        ("struct A;", "/A/run"),
        ("use crate::Other as A;", "Other/run"),
        ("", "A/run"),
    ] {
        let source = format!(
            "pub struct A; pub struct Other; const _: () = {{ {local} {{ impl A {{ fn run(&self) {{}} }} }} }};"
        );
        let paths = placed(&[("src/lib.rs", &source)]);
        let method = paths
            .values()
            .find(|path| path.ends_with("/run"))
            .expect("method");
        if local == "struct A;" {
            assert!(
                method.contains("@block") && method.ends_with(expected),
                "{paths:?}"
            );
            assert_eq!(method.matches("@block").count(), 1);
        } else {
            assert_eq!(method, expected);
        }
    }
}

#[test]
fn a_refused_glob_never_publishes_a_partial_set_of_names() {
    let source = "pub mod base { pub struct A; pub struct B; }
        pub mod one { pub use crate::base::*; }
        pub mod two { pub use crate::base::*; }";
    let resolve = || library_exports(source);
    let enough = crate::ResolutionBudget::new(1 << 20, || false);
    assert_eq!(enough.checked(resolve).expect("all exports").len(), 4);
    let small = crate::ResolutionBudget::new(1, || false);
    assert!(
        small
            .checked(resolve)
            .expect("other declarations remain available")
            .is_empty()
    );
    let source = format!("pub use crate::base::A as Kept; {source}");
    let narrow = crate::ResolutionBudget::new(4096, || false);
    let exports = narrow
        .checked(|| library_exports(&source))
        .expect("publish explicit exports");
    assert!(exports.iter().any(|(name, _)| name.ends_with("#Kept")));
    assert!(exports.len() < 5);
    let checks = std::sync::atomic::AtomicUsize::new(0);
    let ended = crate::ResolutionBudget::new(1 << 20, move || {
        checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 2
    });
    assert_eq!(
        ended.checked(resolve).expect_err("cancellation").slug(),
        rift_error::errors::index::workspace_cancelled()
            .error()
            .slug()
    );
}

#[test]
fn rust_export_private_glob_member_cannot_hide_a_visible_one() {
    let source = "mod a { pub fn f() {} } mod b { fn f() { #[cfg(any())] let n = 0; } }";
    for imports in ["pub use a::*; pub use b::*;", "pub use b::*; pub use a::*;"] {
        assert_eq!(
            library_exports(&format!("{source} {imports}")),
            [("app#f".to_owned(), "app/a#f".to_owned())]
        );
        let both = source.replace("mod b { fn", "mod b { pub fn");
        assert!(library_exports(&format!("{both} {imports}")).is_empty());
    }
}

#[test]
fn rust_export_inner_condition_controls_the_function() {
    assert!(library_exports("mod b { pub fn f() { #![cfg(any())] } } pub use b::*;").is_empty());
    assert_eq!(
        library_exports(
            "mod b { pub fn f() { #![cfg(all())] #[cfg(any())] let n = 0; } } pub use b::*;"
        ),
        [("app#f".to_owned(), "app/b#f".to_owned())]
    );
}

#[test]
fn rust_export_type_and_imported_value_keep_separate_addresses() {
    for local in ["pub type f = u8;", "pub struct f {}"] {
        for import in ["pub use a::f;", "pub use a::*;"] {
            let source = format!(
                "mod a {{ pub fn f() {{}} }} #[cfg(any())] pub fn f() {{}} {local} {import}"
            );
            assert_eq!(
                library_exports(&source),
                [("app#f@value".to_owned(), "app/a#f".to_owned())],
                "{source}"
            );
        }
    }
    for constructor in ["pub struct f;", "pub struct f(u8);"] {
        assert!(
            library_exports(&format!(
                "mod a {{ pub fn f() {{}} }} {constructor} pub use a::*;"
            ))
            .is_empty()
        );
    }
}

#[test]
fn rust_export_points_at_the_active_declaration_of_a_repeated_name() {
    let source = "mod a { #[cfg(any())] pub type f = u8; pub fn f() {} }
                  #[cfg(any())] pub fn f() {} pub use a::f;";
    for tail in ["", "pub use crate::f as again;"] {
        let text = format!("{source} {tail}");
        let analysis = local_alias_analysis(&[("src/lib.rs", &text)], LOCAL_ALIAS_MANIFEST);
        let publication = analysis.publication();
        publication.validate_facts().expect("checked alias");
        let alias = if tail.is_empty() { "f" } else { "again" };
        let from = format!("rift://symbol/rust/serde_core#{alias}");
        let targets = publication
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds == [rift_protocol::read::EdgeKind::Aliases] && edge.from.as_str() == from
            })
            .map(|edge| edge.to.as_str())
            .collect::<Vec<_>>();
        assert_eq!(targets, ["rift://symbol/rust/serde_core/a#f@value"]);
    }
}

#[test]
fn rust_export_visits_only_the_conditions_around_each_import() {
    use std::fmt::Write as _;
    let visits = |count| {
        let mut source = String::from("mod a { pub fn f() {} } pub use a::*;\n");
        for index in 0..count {
            writeln!(source, "#[cfg(any())] use a::f as f{index};").expect("write fixture");
        }
        super::configuration::CONDITION_VISITS.set(0);
        assert_eq!(
            library_exports(&source),
            [("app#f".to_owned(), "app/a#f".to_owned())]
        );
        super::configuration::CONDITION_VISITS.get()
    };
    let small = visits(128);
    let large = visits(256);
    assert!(
        small >= 128 && large >= 256 && large <= 2 * small,
        "{small} then {large}"
    );
}

#[test]
fn rust_export_carries_each_namespace_through_a_second_use() {
    let source = "mod a { pub fn f() {} }
                  pub mod b {
                      #[cfg(any())] pub fn f() {}
                      pub type f = u8;
                      pub use crate::a::f;
                  }";
    for second in ["pub use crate::b::f as g;", "pub use crate::b::*;"] {
        let name = if second.ends_with("*;") { "f" } else { "g" };
        for text in [format!("{source} {second}"), format!("{second} {source}")] {
            let mut found = library_exports(&text);
            found.sort();
            assert_eq!(
                found,
                [
                    (format!("app#{name}@type"), "app/b#f".to_owned()),
                    (format!("app#{name}@value"), "app/a#f".to_owned()),
                    ("app/b#f@value".to_owned(), "app/a#f".to_owned())
                ],
                "{text}"
            );
        }
    }
}

#[test]
fn rust_export_distinct_globs_bind_independent_namespaces() {
    let items = "mod a { pub fn f() {} } mod b { pub type f = u8; }
                 #[cfg(any())] pub struct f;";
    for imports in [
        "pub use a::*; pub use b::*;",
        "pub use b::*; pub use a::*;",
        "pub use a::f; pub use b::f;",
    ] {
        let mut found = library_exports(&format!("{items} {imports}"));
        found.sort();
        assert_eq!(
            found,
            [
                ("app#f@type".to_owned(), "app/b#f".to_owned()),
                ("app#f@value".to_owned(), "app/a#f".to_owned())
            ],
            "{imports}"
        );
    }
}

#[test]
fn rust_export_a_macro_does_not_shadow_an_imported_value() {
    let text = "mod a { pub fn f() {} } macro_rules! f { () => {} }
                #[cfg(any())] pub fn f() {} pub use a::*;";
    assert_eq!(
        library_exports(text),
        [("app#f@value".to_owned(), "app/a#f".to_owned())]
    );
}

#[test]
fn rust_export_one_use_preserves_both_active_ordinals() {
    let source = "mod a { #[cfg(any())] pub fn f() {} pub type f = u8; pub fn f() {} }
                  pub use crate::a::f;";
    let analysis = local_alias_analysis(&[("src/lib.rs", source)], LOCAL_ALIAS_MANIFEST);
    let publication = analysis.publication();
    publication.validate_facts().expect("checked aliases");
    let mut aliases = publication
        .edges
        .iter()
        .filter(|edge| edge.kinds == [rift_protocol::read::EdgeKind::Aliases])
        .map(|edge| (edge.from.as_str(), edge.to.as_str()))
        .collect::<Vec<_>>();
    aliases.sort_unstable();
    assert_eq!(
        aliases,
        [
            (
                "rift://symbol/rust/serde_core#f@type",
                "rift://symbol/rust/serde_core/a#f@type"
            ),
            (
                "rift://symbol/rust/serde_core#f@value",
                "rift://symbol/rust/serde_core/a#f@value"
            )
        ]
    );
}

#[test]
fn rust_export_a_restricted_value_does_not_replace_a_public_type() {
    let source = "mod a { pub fn f() {} }
                  pub mod b {
                      #[cfg(any())] pub fn f() {}
                      pub type f = u8;
                      pub(crate) use crate::a::f;
                  } pub use crate::b::*;";
    let mut found = library_exports(source);
    found.sort();
    assert_eq!(
        found,
        [
            ("app#f".to_owned(), "app/b#f".to_owned()),
            ("app/b#f@value".to_owned(), "app/a#f".to_owned())
        ]
    );
}

#[test]
fn rust_export_a_local_value_only_hides_the_constructor_from_a_glob() {
    for constructor in ["pub struct Item;", "pub struct Item(pub u8);"] {
        let text = format!(
            "mod a {{ {constructor} }}
            #[cfg(any())] pub type Item = u8; pub fn Item() {{}} pub use a::*;"
        );
        assert_eq!(
            library_exports(&text),
            [("app#Item@type".to_owned(), "app/a#Item".to_owned())]
        );
    }
}

#[test]
fn rust_export_only_a_matching_named_import_shadows_a_glob() {
    let source = "mod a { pub fn f() {} } mod b { pub type f = u8; }
                  #[cfg(any())] pub fn f() {} pub use a::*;";
    let mut both = library_exports(&format!("{source} pub use b::f;"));
    both.sort();
    assert_eq!(
        both,
        [
            ("app#f@type".to_owned(), "app/b#f".to_owned()),
            ("app#f@value".to_owned(), "app/a#f".to_owned())
        ]
    );
    assert_eq!(
        library_exports(&format!("{source} use b::f;")),
        [("app#f".to_owned(), "app/a#f".to_owned())]
    );
    let same = source.replace("pub type f = u8;", "pub fn f() {}");
    assert!(library_exports(&format!("{same} use b::f;")).is_empty());
    assert_eq!(
        library_exports(&format!("{same} pub use b::f;")),
        [("app#f".to_owned(), "app/b#f".to_owned())]
    );
}
