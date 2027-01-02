//! Functions emitted by the same local identifier-rule path as structs and enums.

use super::*;
use rift_protocol::read::{EdgeKind, ExtensionKey, SymbolKind};
use rift_syntax::{RustGrammarSyntaxKind as K, RustSymbolKind};

const ROOT: &str = "rift://symbol/rust/neutral_callbacks";
const PRELUDE: &str = "extern crate proc_macro;\nuse proc_macro::TokenStream;\n";

fn analyze(source: &str) -> PackagePublication {
    let mut package = fixture::identity();
    package.name = "neutral-callbacks".to_owned();
    let owner = package.namespace().expect("package owner");
    let language = fixture::language(ShippedLanguage::Rust);
    let origin = fixture::origin(&package);
    let root = ProjectPath::new("src/lib.rs").expect("library path");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let sources = [PackageSource::new(&root, source)];
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='neutral-callbacks'\nversion='1.0.0'\nedition='2024'\n[lib]\nproc-macro=true\n",
    )];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(2, 1 << 20),
    )
    .expect("bounded package")
    .with_framework_context(&metadata, &[])
    .expect("manifest")
    .with_library(&owner, metadata[0], sources[0])
    .expect("Cargo library");
    PackageAnalyzer::analyze(input, 1)
        .expect("publication")
        .into_parts()
        .0
}

fn range_of(source: &str, text: &str) -> (u64, u64) {
    let start = source.find(text).expect("authored text") as u64;
    (start, start + text.len() as u64)
}

fn assert_function(
    publication: &PackagePublication,
    source: &str,
    item: &str,
    visibility: &str,
    module: &str,
    generated: bool,
) {
    let owner = format!("{ROOT}{module}");
    let identity = format!("{owner}#echo");
    let public = visibility == "pub";
    let mut kinds = vec![SymbolKind::Value, SymbolKind::Callable];
    if public {
        kinds.push(SymbolKind::Public);
    }
    let objects = publication
        .objects
        .iter()
        .filter(|row| row.kind.0 == RustSymbolKind::FUNCTION)
        .map(|row| {
            (
                row.fqdn.as_ref().map(SymbolAddress::as_str),
                row.name.as_str(),
                row.kind.0.as_str(),
                row.kinds.clone(),
                row.visibility.as_deref(),
                row.container.as_ref().map(SymbolAddress::as_str),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        objects,
        [(
            Some(identity.as_str()),
            "echo",
            RustSymbolKind::FUNCTION,
            kinds,
            Some(visibility),
            (!module.is_empty()).then_some(owner.as_str()),
        )],
        "{source}"
    );
    let declarations = publication
        .declarations
        .iter()
        .filter(|row| row.symbol.as_str() == identity)
        .collect::<Vec<_>>();
    assert_eq!(declarations.len(), 1, "one function declaration");
    let declaration = declarations[0];
    let text = if generated {
        "echo"
    } else {
        item.lines().last().expect("function item")
    };
    let range = range_of(source, text);
    assert_eq!((declaration.range.start, declaration.range.end), range);
    assert_eq!(declaration.source, text);
    assert_eq!(declaration.public, public);
    assert_eq!(
        declaration.syntax_element_kind.as_deref(),
        Some(if generated {
            K::IDENTIFIER
        } else {
            K::FUNCTION_ITEM
        })
    );
    let object = publication
        .objects
        .iter()
        .find(|row| row.fqdn.as_ref().is_some_and(|id| id.as_str() == identity))
        .expect("function object");
    let key = ExtensionKey("org.rift.rust-macro-expansion".to_owned());
    if generated {
        let unit = publication
            .units
            .iter()
            .find(|row| row.path.0 == "src/lib.rs")
            .expect("library unit");
        let invocation = range_of(source, "callbacks!(echo)");
        let definition = range_of(source, "callbacks");
        assert_eq!(
            object.extensions.0[&key].data,
            serde_json::json!({
                "invocation": [invocation.0, invocation.1],
                "definition": [definition.0, definition.1],
                "definition_unit": unit.unit,
            })
        );
        assert!(declaration.signature_indices.is_empty());
        assert!(publication.objects.iter().all(|row| {
            row.fqdn
                .as_ref()
                .is_none_or(|id| !id.as_str().starts_with(&format!("{identity}/")))
        }));
    } else {
        assert!(!object.extensions.0.contains_key(&key));
    }
    publication.validate_facts().expect("valid publication");
}

const ENTRY_POINTS: &[(&str, &str)] = &[
    ("#[proc_macro]", "_: TokenStream"),
    ("#[proc_macro_attribute]", "_: TokenStream, _: TokenStream"),
    (
        "#[proc_macro_derive(Echo, attributes(helper))]",
        "_: TokenStream",
    ),
];

#[test]
fn local_and_written_proc_macro_functions_keep_authored_identity() {
    for (attribute, parameters) in ENTRY_POINTS {
        let item = format!(
            "{attribute}\npub fn $name({parameters}) -> TokenStream {{ TokenStream::new() }}"
        );
        let source = format!(
            "{PRELUDE}macro_rules! callbacks {{ ($name:ident) => {{ {item} }}; }}\ncallbacks!(echo);\n"
        );
        let generated = analyze(&source);
        let written_item = item.replace("$name", "echo");
        let written_source = format!("{PRELUDE}{written_item}\n");
        let written = analyze(&written_source);
        assert_function(&generated, &source, &item, "pub", "", true);
        assert_function(&written, &written_source, &written_item, "pub", "", false);
        let definition = format!("{ROOT}#callbacks");
        let objects = |publication: &PackagePublication| {
            publication
                .objects
                .iter()
                .filter(|row| row.fqdn.as_ref().is_none_or(|id| id.as_str() != definition))
                .map(|row| {
                    (
                        row.fqdn.clone(),
                        row.kind.clone(),
                        row.kinds.clone(),
                        row.visibility.clone(),
                        row.container.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let edges = |publication: &PackagePublication| {
            publication
                .edges
                .iter()
                .filter(|edge| {
                    edge.to.as_str().ends_with("#echo") && !edge.kinds.contains(&EdgeKind::Contains)
                })
                .map(|edge| {
                    (
                        edge.from.clone(),
                        edge.to.clone(),
                        edge.kind.clone(),
                        edge.kinds.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(objects(&generated), objects(&written), "{source}");
        assert_eq!(edges(&generated), edges(&written), "{source}");
    }
}

#[test]
fn local_macro_functions_keep_visibility_in_inline_modules() {
    for visibility in ["pub", "pub(crate)", "private"] {
        let prefix = if visibility == "private" {
            ""
        } else {
            visibility
        };
        let item = format!("{prefix} fn $name(input: u8) -> u8 {{ input }}");
        let source = format!(
            "macro_rules! callbacks {{ ($name:ident) => {{ {item} }}; }}\npub mod api {{ callbacks!(echo); }}\n"
        );
        assert_function(&analyze(&source), &source, &item, visibility, "/api", true);
    }
}

#[test]
fn written_functions_keep_visibility_in_inline_modules() {
    for visibility in ["pub", "pub(crate)", "private"] {
        let prefix = if visibility == "private" {
            ""
        } else {
            visibility
        };
        let item = format!("{prefix} fn echo(input: u8) -> u8 {{ input }}");
        let source = format!("pub mod api {{ {item} }}\n");
        assert_function(
            &analyze(&source),
            &source,
            item.trim_start(),
            visibility,
            "/api",
            false,
        );
    }
}

#[test]
fn local_macro_function_with_argument_in_visibility_stays_unpublished() {
    let source = "macro_rules! callbacks { ($name:ident) => { pub(in crate::$name) fn echo() {} }; } callbacks!(api);";
    let publication = analyze(source);
    assert!(
        publication
            .objects
            .iter()
            .all(|row| row.kind.0 != RustSymbolKind::FUNCTION)
    );
    publication.validate_facts().expect("valid publication");
}

#[test]
fn local_macro_function_with_unknown_attribute_stays_unpublished() {
    let source = "macro_rules! callbacks { ($name:ident) => { #[unknown] pub fn $name() {} }; } callbacks!(echo);";
    let publication = analyze(source);
    assert!(
        publication
            .objects
            .iter()
            .all(|row| row.kind.0 != RustSymbolKind::FUNCTION)
    );
    publication.validate_facts().expect("valid publication");
}

#[test]
fn local_macro_function_named_main_keeps_written_kinds() {
    for module in [false, true] {
        let written = if module {
            "mod api { fn main() {} }"
        } else {
            "fn main() {}"
        };
        let invocation = if module {
            "mod api { callbacks!(main); }"
        } else {
            "callbacks!(main);"
        };
        let source = format!(
            "macro_rules! callbacks {{ ($name:ident) => {{ fn $name() {{}} }}; }} {invocation}"
        );
        let functions = |publication: PackagePublication| {
            publication
                .objects
                .into_iter()
                .filter(|row| row.kind.0 == RustSymbolKind::FUNCTION)
                .map(|row| (row.fqdn, row.kind, row.kinds, row.visibility, row.container))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            functions(analyze(&source)),
            functions(analyze(written)),
            "{source}"
        );
    }
}

#[test]
fn copied_impl_items_keep_their_body_calls_and_authored_ranges() {
    for rule in [
        "($($item:item)*) => { $($item)* }",
        "($(#[$($a:tt)*])* $($tt:tt)*) => { $(#[$($a)*])* $($tt)* }",
    ] {
        let method = "pub fn spec(&self) { leaf() }";
        let source = format!(
            "macro_rules! default_fn {{ {rule}; }} pub struct Table; impl Table {{ default_fn! {{ {method} }} pub fn plain(&self) {{ self.spec(); }} }} pub fn leaf() {{}}"
        );
        let publication = analyze(&source);
        let spec = format!("{ROOT}#Table/spec");
        let declaration = publication
            .declarations
            .iter()
            .find(|row| row.symbol.as_str() == spec)
            .expect("copied method");
        assert_eq!(
            (declaration.range.start, declaration.range.end),
            range_of(&source, method)
        );
        for (from, to) in [("Table/plain", "Table/spec"), ("Table/spec", "leaf")] {
            assert!(
                publication
                    .edges
                    .iter()
                    .any(|edge| edge.kinds.contains(&EdgeKind::Calls)
                        && edge.from.as_str() == format!("{ROOT}#{from}")
                        && edge.to.as_str() == format!("{ROOT}#{to}")),
                "{rule}: {from} -> {to}"
            );
        }
    }
}

#[test]
fn copied_methods_follow_inline_scope_and_reject_a_broken_impl() {
    for (body, expected) in [("", true), ("fn broken() { let x = ; }", false)] {
        let source = format!(
            "macro_rules! pass {{ ($($it:item)*) => {{ $($it)* }}; }} pub mod inner {{ pub struct Table; impl Table {{ pass! {{ pub fn spec(&self) {{ leaf() }} }} pub fn plain(&self) {{ self.spec(); }} {body} }} pub fn leaf() {{}} }}"
        );
        let publication = analyze(&source);
        assert_eq!(
            publication
                .declarations
                .iter()
                .any(|row| row.symbol.as_str() == format!("{ROOT}/inner#Table/spec")),
            expected
        );
        for (from, to) in [("Table/plain", "Table/spec"), ("Table/spec", "leaf")] {
            assert_eq!(
                publication
                    .edges
                    .iter()
                    .any(|edge| edge.kinds.contains(&EdgeKind::Calls)
                        && edge.from.as_str() == format!("{ROOT}/inner#{from}")
                        && edge.to.as_str() == format!("{ROOT}/inner#{to}")),
                expected
            );
        }
    }
}
