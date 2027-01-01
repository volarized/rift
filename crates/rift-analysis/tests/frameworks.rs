//! Framework context follows package ownership and original source bytes.
#![cfg(feature = "collector")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_analysis::{
    ExactPackageInput, ExactPackageLimits, FrameworkContext, PackageAnalysis, PackageAnalyzer,
    PackageSource, PackageSyntax, PackageSyntaxSource,
};
use rift_core::{ContributionOrigin, FileKey, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::canonical::canonical_json;
use rift_protocol::configuration::SyntaxFrameworkConfiguration;
use rift_protocol::read::{PackageIdentity, PathPattern, ReadWarning, SyntaxFramework};
use rift_syntax::{
    ShippedLanguage, SyntaxFacts, SyntaxFactsParts, SyntaxLimits, SyntaxNames, SyntaxSource,
};

fn sources<'a>(
    paths: &'a [ProjectPath],
    files: &'a [(&str, &str)],
    keys: &'a [rift_core::FileKey],
) -> Vec<PackageSource<'a>> {
    paths
        .iter()
        .zip(files)
        .zip(keys)
        .map(|((path, (_, text)), key)| PackageSource::new(path, text).with_identity(key))
        .collect()
}

fn paths(files: &[(&str, &str)]) -> Vec<ProjectPath> {
    files
        .iter()
        .map(|(path, _)| ProjectPath::new(*path).expect("fixture path"))
        .collect()
}

fn has_warning(warnings: &[ReadWarning], framework: SyntaxFramework) -> bool {
    warnings.iter().any(|warning| matches!(warning, ReadWarning::FrameworkContextUnresolved { framework: found, .. } if *found == framework))
}

#[test]
fn angular_component_ownership_keeps_plain_html_and_package_boundaries() {
    let files = [
        ("apps/beacon/package.json", "{}"),
        (
            "apps/beacon/component.ts",
            "import {Component} from '@angular/core'; @Component({templateUrl:'./owned.html', template:`<p>{{ title | uppercase }}</p>`}) export class Beacon {}",
        ),
        ("apps/beacon/owned.html", "@if (ready) {<p>{{ title }}</p>}"),
        ("apps/beacon/plain.html", "<p>{{ title }}</p>"),
        ("apps/other/package.json", "{}"),
        ("apps/other/plain.html", "<p>{{ title }}</p>"),
        (
            "apps/beacon/unresolved.ts",
            "import {Component} from '@angular/core'; @Component({template: selected, templateUrl:'../other/plain.html'}) class Other {} @Component({templateUrl:'./stylesheet.css'}) class Style {} @Component({templateUrl:'./component.ts'}) class Script {}",
        ),
        (
            "apps/beacon/module.mts",
            "import {Component} from '@angular/core'; @Component({template:`<p>{{title}}</p>`}) export class Module {}",
        ),
        (
            "apps/beacon/module.cts",
            "import {Component} from '@angular/core'; @Component({template:`<p>{{title}}</p>`}) export class Module {}",
        ),
        ("apps/beacon/stylesheet.css", "p {color:red;}"),
    ];
    let paths = paths(&files);
    let keys = files
        .iter()
        .map(|(_, text)| super::test_capture::static_key(text))
        .collect::<Vec<_>>();
    let sources = sources(&paths, &files, &keys);
    let context = FrameworkContext::resolve(&sources, &[], SyntaxLimits::default(), &|| false)
        .expect("component context");
    assert!(context.for_path(&paths[2]).expect("owned template").angular);
    assert_eq!(
        context
            .for_path(&paths[1])
            .expect("inline template")
            .templates
            .len(),
        1
    );
    assert!(context.for_path(&paths[3]).is_none());
    assert!(context.for_path(&paths[5]).is_none());
    assert!(context.for_path(&paths[9]).is_none());
    assert!(context.retains_edited_source(&paths[9], files[9].1, "p {color:blue;}"));
    for path in &paths[7..9] {
        assert_eq!(
            context
                .for_path(path)
                .expect("module template ownership")
                .templates
                .len(),
            1
        );
    }
    assert!(has_warning(context.warnings(), SyntaxFramework::Angular));
    for index in [1, 2, 3] {
        let source = SyntaxSource {
            path: &paths[index],
            text: files[index].1,
            identity: Some(&keys[index]),
        };
        let provider =
            rift_syntax::registry::provider_for_extension(if index == 1 { "ts" } else { "html" })
                .expect("source provider");
        let raw = provider
            .analyze(source, SyntaxLimits::default())
            .expect("raw syntax");
        let (document, _, _) = context
            .apply(source, SyntaxLimits::default(), raw)
            .expect("component syntax");
        assert_eq!(document.source_identity(), Some(&keys[index]));
        assert_eq!(
            document.language().identity_segment(),
            if index == 2 {
                "html:angular"
            } else if index == 1 {
                "typescript"
            } else {
                "html"
            }
        );
        if index != 3 {
            assert!(
                document
                    .syntax_elements()
                    .iter()
                    .any(|syntax_element| syntax_element.kind == "interpolation")
            );
        }
    }
}

#[test]
fn explicit_angular_context_detects_conflicting_selections() {
    let files = [("view.html", "<p>{{ title }}</p>")];
    let paths = paths(&files);
    let keys = files
        .iter()
        .map(|(_, text)| super::test_capture::static_key(text))
        .collect::<Vec<_>>();
    let sources = sources(&paths, &files, &keys);
    let selections = [SyntaxFrameworkConfiguration {
        include: vec![PathPattern("view.html".to_owned())],
        angular: true,
    }];
    let explicit =
        FrameworkContext::resolve(&sources, &selections, SyntaxLimits::default(), &|| false)
            .expect("explicit context");
    let context = explicit.for_path(&paths[0]).expect("selected source");
    assert!(context.angular);
    let conflict = [selections[0].clone(), selections[0].clone()];
    let conflicted =
        FrameworkContext::resolve(&sources, &conflict, SyntaxLimits::default(), &|| false)
            .expect("conflicting context warning");
    assert!(conflicted.for_path(&paths[0]).is_none());
    assert!(has_warning(conflicted.warnings(), SyntaxFramework::Angular));
    assert!(FrameworkContext::resolve(&sources, &[], SyntaxLimits::default(), &|| true).is_err());
}

type Tree = BTreeMap<ProjectPath, (&'static str, FileKey)>;
type Change = (&'static str, Option<&'static str>);

fn changed_tree(mut tree: Tree, changes: &[Change]) -> Tree {
    for (path, text) in changes {
        let path = ProjectPath::new(*path).expect("fixture path");
        match text {
            Some(text) => tree.insert(path, (*text, super::test_capture::static_key(text))),
            None => tree.remove(&path),
        };
    }
    tree
}

fn tree_source<'tree>(tree: &'tree Tree, path: &ProjectPath) -> Option<PackageSource<'tree>> {
    let (path, (text, key)) = tree.get_key_value(path)?;
    Some(PackageSource::new(path, text).with_identity(key))
}

const COMPONENT_TREE: &[Change] = &[
    ("app/package.json", Some("{}")),
    (
        "app/view.ts",
        Some(
            "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html'}) class View {} @Component({templateUrl:'./late.html'}) class Late {} @Component({templateUrl:'./parts/part.html', template:`<p>{{a}}</p>`}) class Part {}",
        ),
    ),
    ("app/view.html", Some("<p>{{ a }}</p>")),
    ("app/parts/part.html", Some("<p>{{ b }}</p>")),
    ("app/style.css", Some("p {color:red;}")),
    ("app/helper.ts", Some("export const helper = 1;")),
    ("picked/one.html", Some("<p>{{ c }}</p>")),
];

/// Edits of that tree, each with whether it bears on the framework context.
const COMPONENT_EDITS: &[(&str, &[Change], bool)] = &[
    (
        "a plain script",
        &[("app/helper.ts", Some("export const helper = 2;"))],
        false,
    ),
    (
        "stylesheets",
        &[("app/other.css", Some("p {}")), ("app/style.css", None)],
        false,
    ),
    ("a page", &[("README.md", Some("# Read"))], false),
    (
        "an edited template",
        &[("app/view.html", Some("<b>{{ a }}</b>"))],
        true,
    ),
    (
        "a missing template added",
        &[("app/late.html", Some("<p>{{ l }}</p>"))],
        true,
    ),
    ("a template removed", &[("app/view.html", None)], true),
    (
        "a package below the component",
        &[("app/parts/package.json", Some("{}"))],
        true,
    ),
    ("a component removed", &[("app/view.ts", None)], true),
    (
        "a component that states another template",
        &[(
            "app/view.ts",
            Some(
                "import {Component} from '@angular/core'; @Component({template:`<i>{{z}}</i>`}) class View {}",
            ),
        )],
        true,
    ),
    (
        "a script that becomes a component",
        &[(
            "app/helper.ts",
            Some(
                "import {Component} from '@angular/core'; @Component({template: chosen}) class Helper {}",
            ),
        )],
        true,
    ),
    (
        "a selected file",
        &[("picked/three.html", Some("<p>{{ t }}</p>"))],
        true,
    ),
    (
        "a contested file",
        &[("picked/two.html", Some("<p>{{ t }}</p>"))],
        true,
    ),
];

#[test]
fn an_updated_context_is_the_context_of_the_changed_tree() {
    let base = changed_tree(Tree::new(), COMPONENT_TREE);
    let explicit =
        ["picked/*.html", "picked/two.html"].map(|pattern| SyntaxFrameworkConfiguration {
            include: vec![PathPattern(pattern.to_owned())],
            angular: true,
        });
    let limits = SyntaxLimits::default();
    let resolve = |tree: &Tree| {
        let sources = tree
            .keys()
            .filter_map(|path| tree_source(tree, path))
            .collect::<Vec<_>>();
        FrameworkContext::resolve(&sources, &explicit, limits, &|| false).expect("context")
    };
    let context = resolve(&base);
    assert!(context.resolved_under(&explicit, limits));
    assert!(!context.resolved_under(&[], limits));
    for (name, changes, bears) in COMPONENT_EDITS {
        let tree = changed_tree(base.clone(), changes);
        let paths = changes
            .iter()
            .map(|(path, _)| ProjectPath::new(*path).expect("changed path"))
            .collect::<BTreeSet<_>>();
        let updated = context
            .updated(&paths, &|path| tree_source(&tree, path), &|| false)
            .expect("updated context");
        assert_eq!(updated.is_some(), *bears, "{name}");
        let updated = updated.as_ref().unwrap_or(&context);
        let whole = resolve(&tree);
        assert_eq!(updated.warnings(), whole.warnings(), "{name}");
        assert_eq!(
            updated.paths().collect::<Vec<_>>(),
            whole.paths().collect::<Vec<_>>(),
            "{name}"
        );
        for path in tree.keys() {
            let identity = tree_source(&tree, path).and_then(PackageSource::identity);
            assert_eq!(updated.for_path(path), whole.for_path(path), "{name}");
            assert_eq!(
                updated.for_source(path, identity),
                whole.for_source(path, identity),
                "{name}"
            );
        }
    }
    let edited = BTreeSet::from([ProjectPath::new("app/helper.ts").expect("changed path")]);
    let cancelled = context.updated(&edited, &|path| tree_source(&base, path), &|| true);
    assert!(cancelled.is_err());
}

fn analyze_package(
    files: &[(&str, &str)],
    metadata: &[(&str, &str)],
    supplied: impl FnMut(&PackageSyntaxSource<'_>) -> Option<PackageSyntax>,
) -> PackageAnalysis {
    let package = PackageIdentity {
        manager: "npm".to_owned(),
        registry: "npmjs.org".to_owned(),
        name: "beacon".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let language = ShippedLanguage::TypeScript.language();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("package origin");
    let paths = paths(files);
    let metadata_paths = self::paths(metadata);
    let keys = files
        .iter()
        .map(|(_, text)| super::test_capture::static_key(text))
        .collect::<Vec<_>>();
    let sources = sources(&paths, files, &keys);
    let metadata_keys = metadata
        .iter()
        .map(|(_, text)| super::test_capture::static_key(text))
        .collect::<Vec<_>>();
    let metadata_sources = self::sources(&metadata_paths, metadata, &metadata_keys);
    let bytes = files
        .iter()
        .chain(metadata)
        .map(|(_, text)| u64::try_from(text.len()).expect("fixture bytes"))
        .sum();
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(
            u32::try_from(files.len() + metadata.len()).expect("fixture count"),
            bytes,
        ),
    )
    .expect("package input")
    .with_framework_context(&metadata_sources, &[])
    .expect("package context input");
    PackageAnalyzer::analyze_with_syntax(input, 1, supplied).expect("package framework analysis")
}

#[test]
fn package_framework_publication_matches_fresh_supplied_and_restored_syntax() {
    let files = [
        (
            "component.ts",
            "import {Component} from '@angular/core'; @Component({templateUrl:'./view.html',template:`<p class=\"flex\">{{title}}</p>`}) export class Beacon {}",
        ),
        (
            "view.html",
            "<p class=\"md:flex\" [className]=\"selected\">{{title}}</p>",
        ),
        (
            "view.vue",
            "<template><p class=\"flex\"/></template><script setup lang=\"ts\">const beacon = 1;</script>",
        ),
    ];
    let metadata = [("package.json", "{}"), ("theme.css", "p { color: red; }")];
    let fresh = analyze_package(&files, &metadata, |_| None);
    let mut retained = Vec::new();
    let supplied = analyze_package(&files, &metadata, |source| {
        let syntax = source.parse().expect("raw supplied syntax");
        retained.push(syntax.clone());
        Some(syntax)
    });
    let restored = retained
        .iter()
        .map(|syntax| {
            let text = files
                .iter()
                .find(|(_, text)| {
                    super::test_capture::static_key(text) == syntax.identity().source_identity
                })
                .expect("source witness")
                .1;
            let facts = syntax.facts();
            let names = SyntaxNames::new(facts.language()).expect("syntax names");
            let mut symbols = facts.symbols().to_vec();
            for symbol in &mut symbols {
                symbol.kind = names.symbol_kind(symbol.kind).expect("symbol kind");
                symbol.syntax_element_kind = symbol.syntax_element_kind.map(|kind| {
                    names
                        .syntax_element_kind(kind)
                        .expect("syntax element kind")
                });
            }
            let facts = SyntaxFacts::from_parts(
                text,
                syntax.identity().limits,
                SyntaxFactsParts {
                    origin: facts.origin(),
                    places: facts.places().clone(),
                    language: facts.language().clone(),
                    symbols,
                    left_out_symbols: facts.left_out_symbols().to_vec(),
                    has_errors: facts.has_errors(),
                    variance_errors_only: facts.variance_errors_only(),
                    left_out_declarations: facts.left_out_declaration_count(),
                    markdown_facts: facts.markdown_facts().cloned(),
                    export_bindings: facts.export_bindings().map(<[_]>::to_vec),
                    macro_invocations: facts.macro_invocations().map(<[_]>::to_vec),
                    scope: facts.scope().map(<[_]>::to_vec),
                    static_facts: facts.static_facts().cloned(),
                    source_identity: syntax.identity().source_identity.clone(),
                },
            )
            .expect("restored raw facts");
            PackageSyntax::new(syntax.identity().clone(), Arc::new(facts))
        })
        .collect::<Vec<_>>();
    let reused = analyze_package(&files, &metadata, |source| {
        restored
            .iter()
            .find(|syntax| syntax.identity() == source.identity())
            .cloned()
    });
    let canonical = |analysis: &PackageAnalysis| {
        canonical_json(analysis.publication()).expect("canonical publication")
    };
    assert_eq!(canonical(&fresh), canonical(&supplied));
    assert_eq!(canonical(&fresh), canonical(&reused));
    assert_eq!(fresh.warnings(), supplied.warnings());
    assert_eq!(fresh.warnings(), reused.warnings());
    assert_eq!(fresh.publication().units.len(), files.len());
    for unit in &fresh.publication().units {
        let (_, text) = files
            .iter()
            .find(|(path, _)| unit.path.0.as_str() == *path)
            .expect("published source");
        assert_eq!(unit.source, *text);
        assert!(unit.source_complete);
    }
}

#[test]
fn framework_application_checks_source_witness_and_aggregate_bounds() {
    let files = [("view.html", "<p>{{title}}</p>")];
    let paths = paths(&files);
    let keys = files
        .iter()
        .map(|(_, text)| super::test_capture::static_key(text))
        .collect::<Vec<_>>();
    let sources = sources(&paths, &files, &keys);
    let explicit = [SyntaxFrameworkConfiguration {
        include: vec![PathPattern("view.html".to_owned())],
        angular: true,
    }];
    let limits = SyntaxLimits::default();
    let context = FrameworkContext::resolve(&sources, &explicit, limits, &|| false)
        .expect("explicit context");
    let provider = rift_syntax::registry::provider_for_extension("html").expect("HTML provider");
    let source = SyntaxSource {
        path: &paths[0],
        text: files[0].1,
        identity: Some(&keys[0]),
    };
    let raw = provider.analyze(source, limits).expect("raw syntax");
    let limited = SyntaxLimits::new(
        source.text.len() - 1,
        limits.syntax_elements_max(),
        limits.syntax_depth_max(),
    )
    .expect("source bound");
    assert!(context.apply(source, limited, raw).is_err());
    let changed = SyntaxSource {
        path: &paths[0],
        text: "<p>{{other}}</p>",
        identity: Some(&rift_core::FileKey::released(
            "fixture-record".into(),
            "1".into(),
            "source".into(),
        )),
    };
    let changed_raw = provider
        .analyze(changed, limits)
        .expect("changed raw syntax");
    let changed_facts = changed_raw.facts().clone();
    let (unchanged, warnings, _) = context
        .apply(changed, limits, changed_raw)
        .expect("stale context retains source");
    assert_eq!(unchanged.facts(), &changed_facts);
    assert!(has_warning(&warnings, SyntaxFramework::Angular));
}

#[test]
fn package_context_metadata_shares_source_count_bytes_and_distinct_path_bounds() {
    let package = PackageIdentity {
        manager: "npm".to_owned(),
        registry: "npmjs.org".to_owned(),
        name: "beacon".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let language = ShippedLanguage::TypeScript.language();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("package origin");
    let path = ProjectPath::new("view.html").expect("source path");
    let metadata_path = ProjectPath::new("package.json").expect("metadata path");
    let text = "<p class=\"flex\"></p>";
    let metadata_text = "{}";
    let selected = [PackageSource::new(&path, text)];
    let metadata = [PackageSource::new(&metadata_path, metadata_text)];
    let bytes = u64::try_from(text.len() + metadata_text.len()).expect("fixture bytes");
    for limits in [
        ExactPackageLimits::new(1, bytes),
        ExactPackageLimits::new(2, bytes - 1),
    ] {
        let input = ExactPackageInput::new(&owner, &language, &origin, &selected, limits)
            .expect("selected source fits");
        assert!(input.with_framework_context(&metadata, &[]).is_err());
    }
    let limits = ExactPackageLimits::new(2, bytes);
    assert!(
        ExactPackageInput::new(&owner, &language, &origin, &selected, limits)
            .expect("selected source")
            .with_framework_context(&metadata, &[])
            .is_ok()
    );
    let duplicate = [PackageSource::new(&path, metadata_text)];
    assert!(
        ExactPackageInput::new(&owner, &language, &origin, &selected, limits)
            .expect("selected source")
            .with_framework_context(&duplicate, &[])
            .is_err()
    );
}

#[test]
fn framework_selection_uses_captured_git_and_stat_identities() {
    use rift_core::{FileIdentity, FileStat, GitBlobId};
    let path = ProjectPath::new("view.html").expect("path");
    let text = "<p>{{title}}</p>";
    let source = PackageSource::new(&path, text);
    let explicit = [SyntaxFrameworkConfiguration {
        include: vec![PathPattern("view.html".into())],
        angular: true,
    }];
    let fixture = tempfile::NamedTempFile::new().expect("file");
    std::fs::write(fixture.path(), text).expect("source");
    let stat = FileStat::of(&std::fs::metadata(fixture.path()).expect("metadata"));
    let changed = FileIdentity::Blob {
        id: GitBlobId::from_bytes([2; 20]),
        length: text.len() as u64,
    };
    for identity in [
        FileIdentity::Blob {
            id: GitBlobId::from_bytes([1; 20]),
            length: text.len() as u64,
        },
        FileIdentity::Stat(stat),
    ] {
        let file_key = FileKey::captured(std::path::Path::new(path.as_str()), identity);
        let context = FrameworkContext::resolve(
            &[source.with_identity(&file_key)],
            &explicit,
            SyntaxLimits::default(),
            &|| false,
        )
        .expect("context");
        assert!(context.for_source(&path, Some(&file_key)).is_some());
        assert!(
            context
                .for_source(
                    &path,
                    Some(&FileKey::captured(
                        std::path::Path::new(path.as_str()),
                        changed
                    ))
                )
                .is_none()
        );
    }
}
