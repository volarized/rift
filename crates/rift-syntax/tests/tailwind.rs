//! Tailwind source facts retain authored ranges and checked parser identity.

use rift_core::ProjectPath;
use rift_syntax::{
    CssSyntaxProvider, HtmlSyntaxProvider, JavaScriptSyntaxProvider, SvelteSyntaxProvider,
    SyntaxFacts, SyntaxFactsParts, SyntaxLimits, SyntaxProvider, SyntaxSource, TypeScriptDialect,
    VueSyntaxProvider, append_framework_symbols, tailwind_symbols,
};

#[test]
fn tailwind_keeps_static_calls_and_references_in_jsx_and_tsx() {
    let javascript = JavaScriptSyntaxProvider::default();
    let tsx = TypeScriptDialect::Tsx.provider();
    let text = "function label() { return 'Beacon'; } export function Panel() { return <main className=\"flex\">{label()}</main>; }";
    let limits = SyntaxLimits::default();
    for (extension, provider) in [("jsx", &javascript as &dyn SyntaxProvider), ("tsx", &tsx)] {
        let path = ProjectPath::new(format!("src/panel.{extension}")).expect("fixture path");
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(rift_core::FileDigest::of(text.as_bytes())),
        };
        let document = provider.analyze(source, limits).expect("source document");
        let original = document.facts().static_facts().expect("static facts");
        assert_eq!(original.calls().len(), 1);
        assert!(!original.references().is_empty());

        let framework = tailwind_symbols(source, &document, 4, limits).expect("Tailwind facts");
        let interpreted = append_framework_symbols(source, limits, &document, framework.symbols)
            .expect("Tailwind document");
        assert!(
            interpreted
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "flex")
        );
        assert_eq!(interpreted.facts().static_facts(), Some(original));
    }
}

/// A framework file whose `module.exports` is an object literal keeps its checked export.
#[test]
fn tailwind_restores_an_exported_object_literal() {
    let text = "const panel = <main className=\"flex\" />;\nmodule.exports = { panel };\n";
    let limits = SyntaxLimits::default();
    let path = ProjectPath::new("src/panel.jsx").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = JavaScriptSyntaxProvider::default()
        .analyze(source, limits)
        .expect("source document");
    let original = document.facts().static_facts().expect("static facts");
    assert!(
        original
            .commonjs_export()
            .is_some_and(|export| export.literal.is_some())
    );
    let framework = tailwind_symbols(source, &document, 4, limits).expect("Tailwind facts");
    let interpreted = append_framework_symbols(source, limits, &document, framework.symbols)
        .expect("Tailwind document");
    assert_eq!(interpreted.facts().static_facts(), Some(original));
}

#[test]
fn tailwind_static_classes_variants_and_dynamic_expressions_across_templates() {
    let html = HtmlSyntaxProvider::default();
    let vue = VueSyntaxProvider::default();
    let svelte = SvelteSyntaxProvider::default();
    let tsx = TypeScriptDialect::Tsx.provider();
    for (provider, text) in [
        (
            &html as &dyn SyntaxProvider,
            "<section class=\"flex md:hover:text-red-500 bg-[url(http://light)]\"></section>",
        ),
        (
            &vue,
            "<template><section class=\"flex md:hover:text-red-500 bg-[url(http://light)]\" :class=\"selected\" /></template>",
        ),
        (
            &svelte,
            "<section class=\"flex md:hover:text-red-500 bg-[url(http://light)]\" /><span class={selected}/>",
        ),
        (
            &tsx,
            "const panel = <section className=\"flex md:hover:text-red-500 bg-[url(http://light)]\"/>; const other=<span className={selected}/>;",
        ),
    ] {
        let path = ProjectPath::new("src/beacon.component").expect("fixture path");
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(rift_core::FileDigest::of(text.as_bytes())),
        };
        let document = provider
            .analyze(source, SyntaxLimits::default())
            .expect("template syntax");
        let facts = tailwind_symbols(source, &document, 4, SyntaxLimits::default())
            .expect("Tailwind source facts");
        for (kind, name) in [
            ("utility", "flex"),
            ("variant", "md"),
            ("variant", "hover"),
            ("utility", "text-red-500"),
            ("utility", "bg-[url(http://light)]"),
        ] {
            assert!(
                facts
                    .symbols
                    .iter()
                    .any(|symbol| symbol.kind == kind && symbol.name == name),
                "{name}: {text}; syntax_elements={:?}",
                document.syntax_elements()
            );
        }
        if text.contains("selected") {
            assert!(
                !facts.unresolved.is_empty(),
                "dynamic classes: {text}; syntax_elements={:?}; facts={facts:?}",
                document.syntax_elements()
            );
        }
        assert!(facts.symbols.iter().all(|symbol| text
            [usize::try_from(symbol.range.start).expect("bounded source bytes")
                ..usize::try_from(symbol.range.end).expect("bounded source bytes")]
            == symbol.name));
        let enriched =
            append_framework_symbols(source, SyntaxLimits::default(), &document, facts.symbols)
                .expect("enriched source");
        let parts = SyntaxFactsParts {
            origin: enriched.facts().origin(),
            language: enriched.language().clone(),
            symbols: enriched.symbols().to_vec(),
            left_out_symbols: enriched.facts().left_out_symbols().to_vec(),
            has_errors: enriched.has_errors(),
            variance_errors_only: enriched.facts().variance_errors_only(),
            left_out_declarations: enriched.left_out_declaration_count(),
            markdown_facts: None,
            export_bindings: enriched.facts().export_bindings().map(<[_]>::to_vec),
            macro_invocations: enriched.facts().macro_invocations().map(<[_]>::to_vec),
            scope: enriched.facts().scope().map(<[_]>::to_vec),
            static_facts: enriched.facts().static_facts().cloned(),
            source_identity: *enriched.source_identity().expect("digest"),
        };
        assert_eq!(
            SyntaxFacts::from_parts(text, SyntaxLimits::default(), parts)
                .expect("restored context"),
            *enriched.facts()
        );
    }
}

#[test]
fn tailwind_version_specific_directives_and_theme_configuration_references() {
    let text = "@import \"tailwindcss\"; @reference './base.css'; @config './tailwind.config.js'; @theme { --color-beacon: red; } @utility beacon { display:flex; } @custom-variant night (&:where(.night *)); .plain { color:blue; @apply flex hover:beacon !important; margin:theme(spacing.4); }";
    let path = ProjectPath::new("src/beacon.css").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = CssSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("CSS syntax");
    let facts = tailwind_symbols(source, &document, 4, SyntaxLimits::default()).expect("Tailwind4");
    for (kind, name) in [
        ("configuration", "tailwindcss"),
        ("configuration", "./tailwind.config.js"),
        ("configuration", "./base.css"),
        ("theme", "--color-beacon"),
        ("utility", "beacon"),
        ("variant", "night"),
        ("theme", "spacing.4"),
    ] {
        assert!(
            facts
                .symbols
                .iter()
                .any(|symbol| symbol.kind == kind && symbol.name == name),
            "{kind}:{name}; facts={facts:?}; syntax_elements={:?}",
            document.syntax_elements()
        );
    }
    let reference = facts
        .symbols
        .iter()
        .find(|symbol| symbol.kind == "configuration" && symbol.name == "./base.css")
        .expect("authored stylesheet reference");
    let start = usize::try_from(reference.range.start).expect("reference offset");
    let end = usize::try_from(reference.range.end).expect("reference offset");
    assert_eq!(&text[start..end], "./base.css");
    assert!(
        !facts
            .symbols
            .iter()
            .any(|symbol| symbol.name == "!important")
    );
    let facts3 =
        tailwind_symbols(source, &document, 3, SyntaxLimits::default()).expect("Tailwind3");
    assert!(!facts3.symbols.iter().any(|symbol| matches!(
        symbol.name.as_str(),
        "--color-beacon" | "night" | "./base.css"
    )));
    assert!(
        document
            .symbols()
            .iter()
            .any(|symbol| symbol.name == "color")
    );
}

#[test]
fn tailwind_dynamic_class_strings_preserve_ranges_and_context_bound_refuses() {
    let text = "const panel=<section className={`text-${color}-500`}/>;";
    let path = ProjectPath::new("src/beacon.tsx").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = TypeScriptDialect::Tsx
        .provider()
        .analyze(source, SyntaxLimits::default())
        .expect("TSX syntax");
    let facts =
        tailwind_symbols(source, &document, 4, SyntaxLimits::default()).expect("dynamic context");
    assert!(facts.symbols.is_empty());
    assert_eq!(facts.unresolved.len(), 1);
    let limits =
        SyntaxLimits::new(text.len(), document.syntax_elements().len(), 128).expect("bounds");
    assert_eq!(
        tailwind_symbols(source, &document, 4, limits)
            .expect_err("combined context bound")
            .slug(),
        rift_error::errors::syntax::too_many_syntax_elements::SLUG
    );
}

#[test]
fn tailwind_conditional_class_expression_never_selects_one_branch() {
    let text = "const panel=<section className={selected ? 'flex' : 'block'}/>;";
    let path = ProjectPath::new("src/beacon.tsx").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = TypeScriptDialect::Tsx
        .provider()
        .analyze(source, SyntaxLimits::default())
        .expect("TSX syntax");
    let facts =
        tailwind_symbols(source, &document, 4, SyntaxLimits::default()).expect("dynamic context");
    assert!(facts.symbols.is_empty());
    assert_eq!(facts.unresolved.len(), 1);
    let range = facts.unresolved[0];
    assert_eq!(
        &text[usize::try_from(range.start).expect("bounded source bytes")
            ..usize::try_from(range.end).expect("bounded source bytes")],
        "className={selected ? 'flex' : 'block'}"
    );
}

#[test]
fn tailwind_many_classes_refuse_before_exceeding_available_fact_slots() {
    let text = format!("<section class=\"{}\"/>", "flex ".repeat(1000));
    let path = ProjectPath::new("src/beacon.html").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text: &text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = HtmlSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("HTML syntax");
    let limits =
        SyntaxLimits::new(text.len(), document.syntax_elements().len() + 1, 128).expect("bounds");
    assert_eq!(
        tailwind_symbols(source, &document, 4, limits)
            .expect_err("one fact slot")
            .slug(),
        rift_error::errors::syntax::too_many_syntax_elements::SLUG
    );
}

#[test]
fn tailwind_angular_classes_and_bindings_preserve_authored_names_and_expressions() {
    let text = "<section class=\"flex hover:text-red-500\" [ngClass]=\"classes\" [class.beacon]=\"ready\"></section>";
    let path = ProjectPath::new("src/beacon.html").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = rift_syntax::AngularSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("Angular syntax");
    let facts =
        tailwind_symbols(source, &document, 4, SyntaxLimits::default()).expect("Angular Tailwind");
    assert!(
        facts
            .symbols
            .iter()
            .any(|symbol| symbol.kind == "utility" && symbol.name == "flex")
    );
    assert!(
        facts
            .symbols
            .iter()
            .any(|symbol| symbol.kind == "utility" && symbol.name == "beacon")
    );
    assert_eq!(facts.unresolved.len(), 2);
    assert!(facts.symbols.iter().all(|symbol| text
        [usize::try_from(symbol.range.start).expect("bounded source bytes")
            ..usize::try_from(symbol.range.end).expect("bounded source bytes")]
        == symbol.name));
}

#[test]
fn tailwind_malformed_embedded_style_header_cannot_reach_other_host_bytes() {
    let text = "<template><section>灯</section></template><style>@apply flex</style><script>const title='hover:block';</script>";
    let path = ProjectPath::new("src/beacon.vue").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = VueSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("Vue syntax");
    let facts = tailwind_symbols(source, &document, 4, SyntaxLimits::default())
        .expect("bounded style facts");
    let style_end = text.find("</style>").expect("style end") as u64;
    assert!(
        facts
            .symbols
            .iter()
            .all(|symbol| symbol.range.end <= style_end)
    );
    assert!(
        !facts
            .symbols
            .iter()
            .any(|symbol| symbol.name.contains("title") || symbol.name.contains("</style>"))
    );
}

#[test]
fn tailwind_v3_utility_layer_records_authored_class_names_only_in_v3_context() {
    let text = "@tailwind utilities; @layer utilities { .content-auto:hover { content-visibility:auto; } } .plain { color:blue; }";
    let path = ProjectPath::new("src/beacon.css").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = CssSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("CSS syntax");
    assert!(
        !document
            .symbols()
            .iter()
            .any(|symbol| symbol.kind == "utility")
    );
    let facts = tailwind_symbols(source, &document, 3, SyntaxLimits::default()).expect("Tailwind3");
    assert!(
        facts
            .symbols
            .iter()
            .any(|symbol| symbol.kind == "utility" && symbol.name == "content-auto")
    );
    assert!(
        !facts
            .symbols
            .iter()
            .any(|symbol| symbol.kind == "utility" && symbol.name == "plain")
    );
    let facts4 =
        tailwind_symbols(source, &document, 4, SyntaxLimits::default()).expect("Tailwind4");
    assert!(
        !facts4
            .symbols
            .iter()
            .any(|symbol| symbol.name == "content-auto")
    );
}

#[test]
fn tailwind_vue_and_angular_dynamic_class_bindings_preserve_expression_ranges() {
    let vue = VueSyntaxProvider::default();
    let angular = rift_syntax::AngularSyntaxProvider::default();
    for (provider, text) in [
        (
            &vue as &dyn SyntaxProvider,
            "<template><section v-bind:class=\"classes\" /></template>",
        ),
        (
            &angular,
            "<section [attr.class]=\"classes\" [className]=\"classes\"></section>",
        ),
    ] {
        let path = ProjectPath::new("src/beacon.component").expect("fixture path");
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(rift_core::FileDigest::of(text.as_bytes())),
        };
        let document = provider
            .analyze(source, SyntaxLimits::default())
            .expect("template syntax");
        let facts = tailwind_symbols(source, &document, 4, SyntaxLimits::default())
            .expect("Tailwind context");
        assert!(facts.symbols.is_empty());
        assert_eq!(
            facts.unresolved.len(),
            if text.contains("className") { 2 } else { 1 }
        );
        assert!(
            facts
                .unresolved
                .iter()
                .all(|range| range.end <= text.len() as u64)
        );
        assert_eq!(document.language(), provider.language());
    }
}

#[test]
fn tailwind_svelte_class_directives_keep_authored_names_and_dynamic_ranges() {
    let text = "<section class:flex={selected} class:beacon={custom} />";
    let path = ProjectPath::new("src/beacon.svelte").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = SvelteSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("Svelte syntax");
    assert!(!document.has_errors());
    let facts = tailwind_symbols(source, &document, 4, SyntaxLimits::default())
        .expect("Tailwind source facts");
    for (name, attribute) in [
        ("flex", "class:flex={selected}"),
        ("beacon", "class:beacon={custom}"),
    ] {
        let symbol = facts
            .symbols
            .iter()
            .find(|symbol| symbol.kind == "utility" && symbol.name == name)
            .unwrap_or_else(|| panic!("missing authored utility {name}: {facts:?}"));
        let start = usize::try_from(symbol.range.start).expect("bounded source bytes");
        let end = usize::try_from(symbol.range.end).expect("bounded source bytes");
        assert_eq!(&text[start..end], name);
        assert!(facts.unresolved.iter().any(|range| {
            let start = usize::try_from(range.start).expect("bounded source bytes");
            let end = usize::try_from(range.end).expect("bounded source bytes");
            &text[start..end] == attribute
        }));
    }
    assert_eq!(facts.symbols.len(), 2);
    assert_eq!(facts.unresolved.len(), 2);
}

#[test]
fn tailwind_screen_variant_keeps_version_and_escaped_configuration_unresolved() {
    let text = r"@screen md { .beacon { display:block; } } @config './tailwind\.config.js';";
    let path = ProjectPath::new("src/beacon.css").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = CssSyntaxProvider::default()
        .analyze(source, SyntaxLimits::default())
        .expect("CSS syntax");
    assert!(document.has_errors());
    let errors: Vec<_> = document
        .syntax_elements()
        .iter()
        .filter(|syntax_element| syntax_element.kind == "ERROR")
        .collect();
    assert_eq!(errors.len(), 1);
    let start = usize::try_from(errors[0].range.start).expect("bounded source bytes");
    let end = usize::try_from(errors[0].range.end).expect("bounded source bytes");
    assert_eq!(&text[start..end], r"'./tailwind\.config.js';");
    for major in [3, 4] {
        let facts = tailwind_symbols(source, &document, major, SyntaxLimits::default())
            .expect("Tailwind source facts");
        let variant = facts
            .symbols
            .iter()
            .find(|symbol| symbol.kind == "variant" && symbol.name == "md");
        assert_eq!(variant.is_some(), major == 3);
        if let Some(variant) = variant {
            let start = usize::try_from(variant.range.start).expect("bounded source bytes");
            let end = usize::try_from(variant.range.end).expect("bounded source bytes");
            assert_eq!(&text[start..end], "md");
        }
        assert!(
            !facts
                .symbols
                .iter()
                .any(|symbol| symbol.kind == "configuration")
        );
        assert!(facts.unresolved.iter().any(|range| {
            let start = usize::try_from(range.start).expect("bounded source bytes");
            let end = usize::try_from(range.end).expect("bounded source bytes");
            text[start..end].contains(r"'./tailwind\.config.js'")
        }));
    }
}

#[test]
fn pinned_nextjs_post_body_keeps_multiline_facts_with_tailwind() {
    let original = include_str!("nextjs-post-body.module.css");
    let lf = original.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    for text in [original, lf.as_str(), crlf.as_str()] {
        let path = ProjectPath::new("examples/cms-umbraco/components/post-body.module.css")
            .expect("pinned Next path");
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(rift_core::FileDigest::of(text.as_bytes())),
        };
        let limits = SyntaxLimits::default();
        let original = CssSyntaxProvider::default()
            .analyze(source, limits)
            .expect("CSS facts");
        assert!(!original.has_errors());
        let retained = original.facts().left_out_symbols();
        let start = text.find(".content p,").expect("original selector start");
        let final_selector = ".content blockquote";
        let end = start
            + text[start..]
                .find(final_selector)
                .expect("original selector end")
            + final_selector.len();
        let expected = &text[start..end];
        let retained_selector = retained
            .iter()
            .find(|symbol| symbol.name == expected)
            .expect("retained selector keeps original line endings");
        assert_eq!(retained_selector.name.as_bytes(), expected.as_bytes());
        let retained_start =
            usize::try_from(retained_selector.range.start).expect("bounded source bytes");
        let retained_end =
            usize::try_from(retained_selector.range.end).expect("bounded source bytes");
        assert!(text[retained_start..retained_end].starts_with(expected));
        let facts = tailwind_symbols(source, &original, 4, limits).expect("Tailwind facts");
        assert!(facts.unresolved.is_empty());
        let combined = append_framework_symbols(source, limits, &original, facts.symbols)
            .expect("pinned multiline selectors and Tailwind facts remain admitted");
        for symbol in retained {
            assert!(
                combined.facts().left_out_symbols().contains(symbol),
                "original retained fact: {symbol:?}"
            );
        }
        for symbol in original.symbols() {
            assert!(
                combined.symbols().contains(symbol),
                "original portable fact: {symbol:?}"
            );
        }
        assert!(
            combined
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "text-lg")
        );
        assert!(
            combined
                .symbols()
                .iter()
                .any(|symbol| symbol.name == ".content a")
        );
    }
}

#[test]
fn contextual_facts_keep_the_checked_variance_state() {
    let text = "export interface Box<out T> { item: T }\n";
    let path = ProjectPath::new("src/beacon.ts").expect("fixture path");
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(rift_core::FileDigest::of(text.as_bytes())),
    };
    let document = TypeScriptDialect::TypeScript
        .provider()
        .analyze(source, SyntaxLimits::default())
        .expect("TypeScript syntax");
    assert!(document.has_errors());
    assert!(document.facts().declaration_syntax_complete());
    let enriched = append_framework_symbols(source, SyntaxLimits::default(), &document, Vec::new())
        .expect("contextual source");
    assert!(enriched.has_errors());
    assert!(enriched.facts().declaration_syntax_complete());
}
