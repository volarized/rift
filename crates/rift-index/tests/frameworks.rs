//! Workspace framework context changes with captured package evidence.

use std::fs;
use std::path::Path;

use rift_core::{LanguageFileSelections, ProjectPath, SourceVisibility, TextFileInclusion};
use rift_index::{WorkspaceIndex, WorkspaceIndexLimits, WorkspaceIndexWarning};
use rift_protocol::configuration::{SyntaxFrameworkConfiguration, WorkspaceConfiguration};
use rift_protocol::read::PathPattern;
use rift_syntax::{ShippedLanguage, SyntaxLimits, SyntaxOrigin, SyntaxSource};

#[test]
fn inline_template_aggregate_bound_refuses_partial_workspace_publication() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::inline_template_aggregate_bound_refuses_partial_workspace_publication"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let directory = tempfile::tempdir().expect("workspace directory");
    let root = directory.path();
    let text = "import {Component} from '@angular/core'; @Component({template:`<section><p>{{title}}</p><p>{{other}}</p></section>`}) export class Beacon {}";
    write(root, "package.json", "{}");
    write(root, "component.ts", text);
    let path = ProjectPath::new("component.ts").expect("source path");
    let raw = rift_syntax::language::definition(ShippedLanguage::TypeScript)
        .syntax_provider()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("raw TypeScript syntax");
    let position =
        u64::try_from(text.find("title").expect("inline expression")).expect("source position");
    let mut configuration = WorkspaceConfiguration::default();
    configuration.providers.syntax.max_syntax_elements =
        u64::try_from(raw.syntax_elements().len()).expect("bounded syntax element count");
    let limits = WorkspaceIndexLimits::default()
        .with_syntax_configuration(&configuration.providers.syntax)
        .expect("raw syntax element bound");
    let index = WorkspaceIndex::build_with_languages(
        root,
        limits,
        &SourceVisibility::default(),
        &TextFileInclusion::from(&configuration),
        &LanguageFileSelections::from(&configuration),
    )
    .expect("bounded workspace index");
    assert!(index.file(&path).is_none());
    assert_eq!(
        index.text_file(&path).expect("held text").content(),
        text,
        "a file its framework syntax takes past the bound keeps its text"
    );
    assert!(
        index
            .syntax(&path)
            .map(|document| document.map(|document| document
                .syntax_elements_at(position)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()))
            .expect("refused source syntax elements")
            .is_none()
    );
    assert!(index.warnings().iter().any(|warning| {
        matches!(warning, WorkspaceIndexWarning::SyntaxTooLarge { path: refused, .. } if refused == &path)
    }));

    let accepted = build(root, &WorkspaceConfiguration::default());
    let file = accepted.file(&path).expect("accepted source");
    assert_eq!(file.source(), text);
    assert_eq!(file.syntax().language().identity_segment(), "typescript");
    assert!(
        accepted
            .syntax(&path)
            .map(|document| document.map(|document| document
                .syntax_elements_at(position)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()))
            .expect("accepted source syntax elements")
            .expect("selected source")
            .iter()
            .any(|syntax_element| syntax_element.kind == "interpolation")
    );
}

fn write(root: &Path, path: &str, source: &str) {
    let target = root.join(path);
    fs::create_dir_all(target.parent().expect("source directory")).expect("source directories");
    fs::write(target, source).expect("source file");
}

fn build(root: &Path, configuration: &WorkspaceConfiguration) -> WorkspaceIndex {
    WorkspaceIndex::build_with_languages(
        root,
        WorkspaceIndexLimits::default()
            .with_syntax_configuration(&configuration.providers.syntax)
            .expect("configured syntax bounds"),
        &SourceVisibility::default(),
        &TextFileInclusion::from(configuration),
        &LanguageFileSelections::from(configuration),
    )
    .expect("workspace framework index")
}

#[test]
fn angular_workspace_keeps_owned_templates_separate_from_plain_html() {
    let directory = tempfile::tempdir().expect("workspace directory");
    let root = directory.path();
    write(root, "apps/beacon/package.json", "{}");
    write(
        root,
        "apps/beacon/component.ts",
        "import {Component} from '@angular/core'; @Component({templateUrl:'./owned.html',template:`<p>{{title}}</p>`}) export class Beacon {}",
    );
    write(
        root,
        "apps/beacon/owned.html",
        "@if (ready) {<p>{{title}}</p>}",
    );
    write(root, "apps/beacon/plain.html", "<p>{{title}}</p>");
    write(root, "apps/other/package.json", "{}");
    write(root, "apps/other/plain.html", "<p>{{title}}</p>");
    std::fs::File::options()
        .write(true)
        .open(root.join("apps").join("beacon").join("owned.html"))
        .expect("template handle")
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
        .expect("unproven template stat");
    let index = build(root, &WorkspaceConfiguration::default());
    for (path, language) in [
        ("apps/beacon/owned.html", "html:angular"),
        ("apps/beacon/plain.html", "html"),
        ("apps/other/plain.html", "html"),
        ("apps/beacon/component.ts", "typescript"),
    ] {
        let file = index
            .file(&ProjectPath::new(path).expect("source path"))
            .expect("indexed source");
        assert_eq!(file.syntax().language().identity_segment(), language);
        if path.ends_with("component.ts") {
            let position = u64::try_from(file.source().find("title").expect("inline expression"))
                .expect("source position");
            let syntax_elements = index
                .syntax(file.path())
                .map(|document| {
                    document.map(|document| {
                        document
                            .syntax_elements_at(position)
                            .into_iter()
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                })
                .expect("inline template syntax elements")
                .expect("selected source");
            assert!(
                syntax_elements
                    .iter()
                    .any(|syntax_element| syntax_element.kind == "interpolation")
            );
        }
    }
    write(root, "apps/beacon/component.ts", "export class Beacon {}");
    let plain = index
        .rescanned(&SourceVisibility::default())
        .expect("component ownership rescan");
    let file = plain
        .file(&ProjectPath::new("apps/beacon/owned.html").expect("template path"))
        .expect("indexed template");
    assert_eq!(file.syntax().language().identity_segment(), "html");
}

#[test]
fn explicit_angular_context_applies_without_package_evidence() {
    let directory = tempfile::tempdir().expect("workspace directory");
    let root = directory.path();
    write(
        root,
        "view.html",
        "<p class=\"flex\" [attr.class]=\"selected\">{{title}}</p>",
    );
    write(root, "plain.html", "<p class=\"flex\">{{title}}</p>");
    let mut configuration = WorkspaceConfiguration::default();
    configuration.providers.syntax.frameworks = vec![SyntaxFrameworkConfiguration {
        include: vec![PathPattern("view.html".to_owned())],
        angular: true,
    }];
    let index = build(root, &configuration);
    assert_eq!(
        index
            .file(&ProjectPath::new("view.html").expect("view path"))
            .expect("view source")
            .syntax()
            .language()
            .identity_segment(),
        "html:angular"
    );
}

#[test]
fn workspace_publishes_assigned_members_and_global_augmentation() {
    let directory = tempfile::tempdir().expect("workspace directory");
    let root = directory.path();
    write(
        root,
        "page.jsx",
        "export default function Page() {\n  return <p className=\"flex\" />;\n}\n\nPage.getInitialProps = () => ({ prop: true });\n",
    );
    write(
        root,
        "types.d.ts",
        "declare global {\n  export namespace JSX {\n    interface Intrinsic {}\n  }\n}\nexport {};\n",
    );
    // A nested ordinary block cannot directly export a declaration into the global scope.
    write(
        root,
        "refused.d.ts",
        "declare global {\n  { export namespace Hidden {} }\n}\nexport {};\n",
    );
    write(root, "other.js", "export function other() {}\n");
    let index = build(root, &WorkspaceConfiguration::default());

    let page = index
        .file(&ProjectPath::new("page.jsx").expect("source path"))
        .expect("indexed page");
    assert!(
        page.syntax()
            .symbols()
            .iter()
            .any(|symbol| symbol.qualified_name == "Page.getInitialProps"
                && symbol.container.as_deref() == Some("Page")),
        "a member assigned after its owner keeps the owner as container"
    );

    let types = ProjectPath::new("types.d.ts").expect("source path");
    let augmented = index
        .file(&types)
        .expect("syntax of the global augmentation");
    assert_eq!(augmented.syntax().origin(), SyntaxOrigin::Provider);
    assert!(
        augmented
            .syntax()
            .symbols()
            .iter()
            .any(|symbol| symbol.qualified_name == "global.JSX.Intrinsic")
    );

    let refused_path = ProjectPath::new("refused.d.ts").expect("refused source path");
    let refused = index
        .file(&refused_path)
        .expect("ordinary syntax of the refused file");
    assert_eq!(refused.syntax().origin(), SyntaxOrigin::Provider);
    assert!(
        refused
            .syntax()
            .symbols()
            .iter()
            .any(|symbol| symbol.qualified_name == "global.Hidden")
    );
    assert!(
        index
            .file(&ProjectPath::new("other.js").expect("source path"))
            .expect("indexed other file")
            .syntax()
            .symbols()
            .iter()
            .any(|symbol| symbol.name == "other")
    );
}
