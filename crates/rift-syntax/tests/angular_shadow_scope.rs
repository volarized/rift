//! Local bindings must not inherit Angular import ownership.

use rift_core::ProjectPath;
use rift_syntax::{ShippedLanguage, SyntaxLimits, SyntaxSource};

#[test]
fn local_component_bindings_do_not_own_templates() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::local_component_bindings_do_not_own_templates"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    for declaration in [
        "const Component = local;",
        "function Component(value:any) {}",
    ] {
        let path = ProjectPath::new("component.ts").expect("fixture path");
        let text = format!(
            "import {{Component}} from '@angular/core'; function build() {{ {declaration} @Component({{template:'<p>灯</p>'}}) class Local {{}} }}"
        );
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: Some(&fixture_file_key_1),
        };
        let document = rift_syntax::language::definition(ShippedLanguage::TypeScript)
            .syntax_provider()
            .analyze(source, SyntaxLimits::default())
            .expect("TypeScript source");
        assert!(
            rift_syntax::angular_components(source, &document).is_empty(),
            "local binding: {declaration}; syntax_elements={:?}",
            document.syntax_elements()
        );
    }
}

#[test]
fn single_arrow_parameter_does_not_inherit_component_import_ownership() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::single_arrow_parameter_does_not_inherit_component_import_ownership"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new("component.ts").expect("fixture path");
    let text = "import {Component} from '@angular/core'; const build = Component => { @Component({template:'<p>灯</p>'}) class Local {} };";
    let source = SyntaxSource {
        path: &path,
        text,
        identity: Some(&fixture_file_key_1),
    };
    let document = rift_syntax::language::definition(ShippedLanguage::TypeScript)
        .syntax_provider()
        .analyze(source, SyntaxLimits::default())
        .expect("TypeScript source");
    assert!(
        rift_syntax::angular_components(source, &document).is_empty(),
        "single arrow parameter; syntax_elements={:?}",
        document.syntax_elements()
    );
}
