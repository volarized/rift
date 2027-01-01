//! Supplied raw syntax must exclude facts from removed framework context.
#![cfg(feature = "collector")]

use rift_analysis::{
    ExactPackageInput, ExactPackageLimits, FrameworkContext, PackageAnalyzer, PackageSource,
    PackageSyntax,
};
use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::configuration::SyntaxFrameworkConfiguration;
use rift_protocol::read::{PackageIdentity, PathPattern};
use rift_syntax::{
    ShippedLanguage, SyntaxFacts, SyntaxFactsParts, SyntaxLimits, SyntaxOrigin, SyntaxSource,
};

#[test]
fn supplied_angular_template_facts_are_refused_when_current_context_is_unresolved() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::supplied_angular_template_facts_are_refused_when_current_context_is_unresolved"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let package = PackageIdentity {
        manager: "npm".to_owned(),
        name: "beacon".to_owned(),
        registry: "npmjs.org".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("package origin");
    let path = ProjectPath::new("view.ts").expect("fixture path");
    let text = "import {Component} from '@angular/core'; @Component({template:'<script>const lamp = 1;</script>'}) class Beacon {}";
    let sources = [PackageSource::new(&path, text).with_identity(&fixture_file_key_1)];
    let limits = SyntaxLimits::default();
    let context = FrameworkContext::resolve(&sources, &[], limits, &|| false)
        .expect("owned component context");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(&fixture_file_key_1),
    };
    let raw = rift_syntax::language::definition(ShippedLanguage::TypeScript)
        .syntax_provider()
        .analyze(source, limits)
        .expect("raw TypeScript");
    let (enriched, _, _) = context
        .apply(source, limits, raw)
        .expect("Angular template syntax elements");
    assert!(
        enriched
            .symbols()
            .iter()
            .any(|symbol| symbol.name == "lamp" && symbol.kind == "variable")
    );
    let restored = checked_facts(text, limits, &enriched.into_package_facts());
    assert_eq!(restored.origin(), SyntaxOrigin::Framework);
    let selection = SyntaxFrameworkConfiguration {
        include: vec![PathPattern("view.ts".to_owned())],
        angular: true,
    };
    let selections = [selection.clone(), selection];
    let language = ShippedLanguage::TypeScript.language();
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(1, u64::try_from(text.len()).expect("fixture bytes")),
    )
    .expect("raw package input")
    .with_framework_context(&[], &selections)
    .expect("conflicting context input");
    let analysis = PackageAnalyzer::analyze_with_syntax(input, 1, |source| {
        Some(PackageSyntax::new(
            source.identity().clone(),
            std::sync::Arc::new(restored.clone()),
        ))
    })
    .expect("raw package analysis with unresolved context");
    assert!(
        analysis.files()[0]
            .file()
            .syntax()
            .symbols()
            .iter()
            .all(|symbol| symbol.kind != "selector" && symbol.name != "lamp")
    );
    assert_eq!(analysis.syntax_work().reused_files, 0);
    assert_eq!(analysis.syntax_work().provider_calls, 1);
    assert!(!analysis.warnings().is_empty());
}

fn checked_facts(text: &str, limits: SyntaxLimits, facts: &SyntaxFacts) -> SyntaxFacts {
    SyntaxFacts::from_parts(
        text,
        limits,
        SyntaxFactsParts {
            origin: facts.origin(),
            places: facts.places().clone(),
            language: facts.language().clone(),
            symbols: facts.symbols().to_vec(),
            left_out_symbols: facts.left_out_symbols().to_vec(),
            has_errors: facts.has_errors(),
            variance_errors_only: facts.variance_errors_only(),
            left_out_declarations: facts.left_out_declaration_count(),
            markdown_facts: facts.markdown_facts().cloned(),
            export_bindings: facts.export_bindings().map(<[_]>::to_vec),
            macro_invocations: facts.macro_invocations().map(<[_]>::to_vec),
            scope: facts.scope().map(<[_]>::to_vec),
            static_facts: facts.static_facts().cloned(),
            source_identity: facts.source_identity().expect("source witness").clone(),
        },
    )
    .expect("checked facts retain origin")
}

#[test]
fn raw_embedded_provider_facts_remain_reusable_after_checked_restoration() {
    let package = PackageIdentity {
        manager: "npm".to_owned(),
        name: "beacon".to_owned(),
        registry: "npmjs.org".to_owned(),
        version: "1.0.0".to_owned(),
    };
    let owner = package.namespace().expect("fixture owner");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )
    .expect("package origin");
    let text = "<script>const lamp = 1;</script><style>.beacon {color:red;}</style>";
    for (shipped, name) in [
        (ShippedLanguage::Html, "view.html"),
        (ShippedLanguage::Vue, "view.vue"),
        (ShippedLanguage::Svelte, "view.svelte"),
    ] {
        let path = ProjectPath::new(name).expect("source path");
        let limits = SyntaxLimits::default();
        let file_key = super::test_capture::static_key(text);
        let raw = rift_syntax::language::definition(shipped)
            .syntax_provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&file_key),
                },
                limits,
            )
            .expect("raw embedded source");
        let restored = checked_facts(text, limits, &raw.into_package_facts());
        assert_eq!(restored.origin(), SyntaxOrigin::Provider);
        assert!(
            restored
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "lamp")
        );
        let sources = [PackageSource::new(&path, text).with_identity(&file_key)];
        let language = ShippedLanguage::TypeScript.language();
        let input = ExactPackageInput::new(
            &owner,
            &language,
            &origin,
            &sources,
            ExactPackageLimits::new(1, u64::try_from(text.len()).expect("source bytes")),
        )
        .expect("package input");
        let analysis = PackageAnalyzer::analyze_with_syntax(input, 1, |source| {
            Some(PackageSyntax::new(
                source.identity().clone(),
                std::sync::Arc::new(restored.clone()),
            ))
        })
        .expect("raw reuse");
        assert_eq!(analysis.syntax_work().reused_files, 1, "{shipped:?}");
        assert_eq!(analysis.syntax_work().provider_calls, 0, "{shipped:?}");
    }
}
