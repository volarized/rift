//! Repeated macro arguments retain each emitted enum owner.

use super::*;
use rift_syntax::{RustGrammarSyntaxKind as K, RustSymbolKind};

const ROOT: &str = "rift://symbol/cargo/neutral-enum-pair/~/rust/neutral_enum_pair";

const MACRO: &str = r"macro_rules! define_pair {
    ($($variant:ident),+ $(,)?) => {
        pub enum Output { $($variant(u8),)+ }
        pub enum Input { $($variant,)+ }
    };
}

define_pair!(Red, Blue);
";
const USES: &str = r"
pub fn output() -> Output { Output::Red(7) }
pub fn input() -> Input { Input::Red }
impl Default for Output {
    fn default() -> Self { Self::Blue(0) }
}
impl Default for Input {
    fn default() -> Self { Self::Blue }
}
";

fn analyze(source: &str) -> PackagePublication {
    analyze_with_module(source, None)
}

fn analyze_with_module(source: &str, module: Option<&str>) -> PackagePublication {
    let mut package = fixture::identity();
    package.name = "neutral-enum-pair".to_owned();
    let owner = package.namespace().expect("package owner");
    let language = fixture::language(ShippedLanguage::Rust);
    let origin = fixture::origin(&package);
    let root = ProjectPath::new("src/lib.rs").expect("library path");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let module_path = ProjectPath::new("src/m.rs").expect("module path");
    let mut sources = vec![PackageSource::new(&root, source)];
    if let Some(module) = module {
        sources.push(PackageSource::new(&module_path, module));
    }
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='neutral-enum-pair'\nversion='1.0.0'\nedition='2024'\n",
    )];
    let input = ExactPackageInput::new(
        &owner,
        &language,
        &origin,
        &sources,
        ExactPackageLimits::new(
            u32::try_from(sources.len() + metadata.len()).expect("fixture file count"),
            1 << 20,
        ),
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

fn assert_pair(
    publication: &PackagePublication,
    source: &str,
    macro_form: bool,
    implementations: bool,
) {
    let mut variants = publication
        .objects
        .iter()
        .filter(|object| object.kinds.contains(&SymbolKind::Variant))
        .map(|object| {
            object
                .fqdn
                .as_ref()
                .expect("variant identity")
                .as_str()
                .to_owned()
        })
        .collect::<Vec<_>>();
    variants.sort();
    assert_eq!(
        variants,
        ["Input/Blue", "Input/Red", "Output/Blue", "Output/Red"]
            .map(|path| format!("{ROOT}#{path}"))
    );
    assert_enum_owners(publication, source, macro_form, implementations);
    let call = publication
        .edges
        .iter()
        .filter(|row| {
            row.kinds.contains(&EdgeKind::Calls)
                && row.from.as_str().ends_with("#output")
                && row.to.as_str().ends_with("#Output/Red")
        })
        .collect::<Vec<_>>();
    assert_eq!(call.len(), 1, "tuple constructor target");
    let occurrence = call[0].occurrence.as_ref().expect("written call");
    let start = source.find("Output::Red(7)").expect("constructor") as u64;
    assert_eq!(
        (occurrence.range.start, occurrence.range.end),
        (start, start + "Output::Red(7)".len() as u64)
    );
    publication.validate_facts().expect("valid publication");
}

#[test]
fn repeated_macro_arguments_keep_enum_variant_owners() {
    let source = format!("{MACRO}{USES}");
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn direct_enum_pair_keeps_enum_variant_owners() {
    let source =
        format!("pub enum Output {{ Red(u8), Blue(u8) }}\npub enum Input {{ Red, Blue }}\n{USES}");
    assert_pair(&analyze(&source), &source, false, true);
}

#[test]
fn repeated_macro_arguments_establish_owners_without_implementations() {
    let source = format!(
        "{MACRO}pub fn output() -> Output {{ Output::Red(7) }} pub fn input() -> Input {{ Input::Red }}"
    );
    assert_pair(&analyze(&source), &source, true, false);
}

#[test]
fn repeated_macro_arguments_allow_the_selected_trailing_comma() {
    let source = format!("{}{USES}", MACRO.replace("Red, Blue);", "Red, Blue,);"));
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_respect_textual_definition_shadowing() {
    let source = format!("{}{USES}", MACRO.replace(
        "define_pair!(Red, Blue);",
        "macro_rules! define_pair { ($($variant:ident),+ $(,)?) => {}; } define_pair!(Red, Blue);",
    ));
    assert_no_pair(&analyze(&source));
}

fn assert_no_pair(publication: &PackagePublication) {
    assert!(
        publication
            .objects
            .iter()
            .all(|object| !object.kinds.contains(&SymbolKind::Variant))
    );
    assert!(publication.objects.iter().all(|object| {
        !object.fqdn.as_ref().is_some_and(|id| {
            ["#Output", "#Input"]
                .iter()
                .any(|suffix| id.as_str().ends_with(suffix))
        }) || object.kind.0 != RustSymbolKind::ENUM
    }));
    assert!(publication.edges.iter().all(|edge| {
        !edge.kinds.contains(&EdgeKind::Calls) || !edge.to.as_str().ends_with("#Output/Red")
    }));
    publication
        .validate_facts()
        .expect("valid shadowed publication");
}

fn assert_enum_owners(
    publication: &PackagePublication,
    source: &str,
    macro_form: bool,
    implementations: bool,
) {
    for owner in ["Output", "Input"] {
        let owner_suffix = format!("#{owner}");
        let object = publication
            .objects
            .iter()
            .find(|row| {
                row.fqdn
                    .as_ref()
                    .is_some_and(|id| id.as_str().ends_with(&owner_suffix))
            })
            .expect("enum owner");
        assert_eq!(object.kind.0, RustSymbolKind::ENUM);
        let identity = object.fqdn.as_ref().expect("enum identity");
        assert_eq!(identity.as_str(), format!("{ROOT}#{owner}"));
        let contributions = publication
            .declarations
            .iter()
            .filter(|row| &row.symbol == identity)
            .collect::<Vec<_>>();
        assert_eq!(
            contributions.len(),
            if implementations { 2 } else { 1 },
            "enum declaration and written implementation: {owner}"
        );
        assert_eq!(
            contributions
                .iter()
                .any(|row| row.syntax_element_kind.as_deref() == Some(K::IMPL_ITEM)),
            implementations
        );
        let declaration = contributions
            .iter()
            .find(|row| row.syntax_element_kind.as_deref() != Some(K::IMPL_ITEM))
            .expect("enum declaration contribution");
        if macro_form {
            let start = source
                .find(&format!("enum {owner}"))
                .expect("template owner") as u64
                + 5;
            assert_eq!(
                (declaration.range.start, declaration.range.end),
                (start, start + owner.len() as u64)
            );
            assert_eq!(declaration.source, owner);
            assert_eq!(
                declaration.syntax_element_kind.as_deref(),
                Some(K::IDENTIFIER)
            );
        }
        for variant in ["Red", "Blue"] {
            let suffix = format!("#{owner}/{variant}");
            let declarations = publication
                .declarations
                .iter()
                .filter(|row| row.symbol.as_str().ends_with(&suffix))
                .collect::<Vec<_>>();
            assert_eq!(
                declarations.len(),
                1,
                "exact declaration: {owner}/{variant}"
            );
            let declaration = declarations[0];
            let variant_object = publication
                .objects
                .iter()
                .find(|row| row.fqdn.as_ref() == Some(&declaration.symbol))
                .expect("variant object");
            assert_eq!(variant_object.kind.0, RustSymbolKind::VARIANT);
            assert_eq!(variant_object.container.as_ref(), Some(identity));
            if macro_form {
                let invocation = source.find("define_pair!(").expect("invocation");
                let start =
                    (invocation + source[invocation..].find(variant).expect("argument")) as u64;
                assert_eq!(
                    (declaration.range.start, declaration.range.end),
                    (start, start + variant.len() as u64)
                );
                assert_eq!(declaration.source, variant);
                assert_eq!(
                    declaration.syntax_element_kind.as_deref(),
                    Some(K::IDENTIFIER)
                );
                assert!(declaration.signature_indices.is_empty());
            }
        }
    }
}

#[test]
fn repeated_macro_arguments_accept_star_matcher() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("($($variant:ident),+ $(,)?)", "($($variant:ident),* $(,)?)")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_separatorless_plus_matcher() {
    let source = format!(
        "{}{USES}",
        MACRO
            .replace("($($variant:ident),+ $(,)?)", "($($variant:ident)+)")
            .replace("Red, Blue);", "Red Blue);")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_separatorless_star_matcher() {
    let source = format!(
        "{}{USES}",
        MACRO
            .replace("($($variant:ident),+ $(,)?)", "($($variant:ident)*)")
            .replace("Red, Blue);", "Red Blue);")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_star_transcriber() {
    let source = format!("{}{USES}", MACRO.replace(")+", ")*"));
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_separated_plus_transcriber() {
    let source = format!(
        "{}{USES}",
        MACRO.replace(
            "pub enum Output { $($variant(u8),)+ }",
            "pub enum Output { $($variant(u8)),+ }"
        )
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_separated_star_transcriber() {
    let source = format!(
        "{}{USES}",
        MACRO.replace(
            "pub enum Output { $($variant(u8),)+ }",
            "pub enum Output { $($variant(u8)),* }"
        )
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_derive() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[derive(Debug)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_doc() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[doc = \"generated\"] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_allow() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[allow(dead_code)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_expect() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[expect(dead_code)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_warn() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[warn(dead_code)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_deny() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[deny(dead_code)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_forbid() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[forbid(dead_code)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_output_repr() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[repr(u8)] pub enum")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_definition_macro_export() {
    let source = format!("{}{MACRO}{USES}", "#[macro_export] ");
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_definition_doc() {
    let source = format!("{}{MACRO}{USES}", "#[doc = \"definition\"] ");
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_clear_definitions_after_inline_macro_use_module() {
    let source = format!("{}{USES}", MACRO.replace("define_pair!(Red, Blue);", "#[macro_use] mod m { macro_rules! define_pair { ($($variant:ident),+ $(,)?) => {}; } } define_pair!(Red, Blue);"));
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_clear_definitions_after_file_macro_use_module() {
    let source = format!(
        "{}{USES}",
        MACRO.replace(
            "define_pair!(Red, Blue);",
            "#[macro_use] mod m; define_pair!(Red, Blue);"
        )
    );
    assert_no_pair(&analyze_with_module(
        &source,
        Some("macro_rules! define_pair { ($($variant:ident),+ $(,)?) => {}; }"),
    ));
}

#[test]
fn repeated_macro_arguments_refuse_output_cfg() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[cfg(any())] pub enum")
    );
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_refuse_output_cfg_attr() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum", "#[cfg_attr(all(), repr(u8))] pub enum")
    );
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_accept_semicolon_separator() {
    let source = format!(
        "{}{USES}",
        MACRO
            .replace("($($variant:ident),+ $(,)?)", "($($variant:ident);+)")
            .replace("Red, Blue);", "Red; Blue);")
    );
    assert_pair(&analyze(&source), &source, true, true);
}

#[test]
fn repeated_macro_arguments_accept_empty_star_repetition() {
    for arguments in ["", ","] {
        let source = MACRO
            .replace("($($variant:ident),+ $(,)?)", "($($variant:ident),* $(,)?)")
            .replace(")+", ")*")
            .replace("Red, Blue", arguments);
        let publication = analyze(&source);
        let mut enums = publication
            .objects
            .iter()
            .filter(|object| object.kind.0 == RustSymbolKind::ENUM)
            .map(|object| object.fqdn.as_ref().expect("enum identity").as_str())
            .collect::<Vec<_>>();
        enums.sort_unstable();
        assert_eq!(enums, [format!("{ROOT}#Input"), format!("{ROOT}#Output")]);
        assert!(
            publication
                .objects
                .iter()
                .all(|object| !object.kinds.contains(&SymbolKind::Variant))
        );
        for owner in ["Output", "Input"] {
            let contributions = publication
                .declarations
                .iter()
                .filter(|row| row.symbol.as_str() == format!("{ROOT}#{owner}"))
                .collect::<Vec<_>>();
            assert_eq!(contributions.len(), 1);
            let start = source
                .find(&format!("enum {owner}"))
                .expect("template owner") as u64
                + 5;
            assert_eq!(
                (contributions[0].range.start, contributions[0].range.end),
                (start, start + owner.len() as u64)
            );
            assert_eq!(contributions[0].source, owner);
            assert_eq!(
                contributions[0].syntax_element_kind.as_deref(),
                Some(K::IDENTIFIER)
            );
        }
        publication.validate_facts().expect("valid empty enums");
    }
}

#[test]
fn repeated_macro_arguments_refuse_empty_plus_repetition() {
    let source = format!("{}{USES}", MACRO.replace("Red, Blue", ""));
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_refuse_definition_cfg() {
    let source = format!("#[cfg(any())] {MACRO}{USES}");
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_refuse_definition_cfg_attr() {
    let source = format!("#[cfg_attr(all(), macro_export)] {MACRO}{USES}");
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_refuse_inner_output_cfg() {
    let source = format!(
        "{}{USES}",
        MACRO.replace("pub enum Output", "#![cfg(any())] pub enum Output")
    );
    assert_no_pair(&analyze(&source));
}

#[test]
fn repeated_macro_arguments_refuse_inner_output_cfg_attr() {
    let source = format!(
        "{}{USES}",
        MACRO.replace(
            "pub enum Output",
            "#![cfg_attr(all(), repr(u8))] pub enum Output"
        )
    );
    assert_no_pair(&analyze(&source));
}
