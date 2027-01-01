use super::{Records, RetainedSourceLimits};

const CARGO_MANIFEST: &str = "[package]\nname = 'beacon'\nversion = '1.0.0'\n";
use crate::{ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageSource};
use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::{index::PACKAGE_SOURCE_BYTES_MAX, read::Language};

#[test]
fn explicit_retention_keeps_complete_source_and_current_declaration_ranges() {
    let source = format!(
        "pub fn run() {{ /*{}*/ }}",
        "x".repeat(PACKAGE_SOURCE_BYTES_MAX as usize)
    );
    let defaults = ExactPackageLimits::new(2, (source.len() + CARGO_MANIFEST.len()) as u64);
    let cut = analyze(&source, defaults).expect("default analysis");
    assert!(!cut.units[0].source_complete);
    assert_eq!(cut.units[0].source.len(), PACKAGE_SOURCE_BYTES_MAX as usize);
    assert!(!cut.warnings.is_empty());
    let complete = analyze(
        &source,
        defaults
            .with_retained_source_bytes(
                u32::try_from(source.len()).expect("fixture size"),
                (source.len() * 5) as u64,
            )
            .expect("retention bounds"),
    )
    .expect("complete analysis");
    assert!(complete.warnings.is_empty());
    assert!(complete.units[0].source_complete);
    assert_eq!(complete.units[0].source, source);
    assert_eq!(complete.units[0].unit, cut.units[0].unit);
    let full_document = complete
        .documents
        .iter()
        .find(|document| document.file_content.is_some())
        .expect("complete file document");
    let cut_document = cut
        .documents
        .iter()
        .find(|document| document.file_content.is_some())
        .expect("cut file document");
    assert_eq!(full_document.identity, cut_document.identity);
    assert_eq!(full_document.unit, cut_document.unit);
    assert_eq!(full_document.file_content.as_deref(), Some(source.as_str()));
    assert_eq!(complete.declarations.len(), cut.declarations.len());
    let find_run = |publication: &rift_protocol::index::PackagePublication| {
        publication
            .declarations
            .iter()
            .find(|row| row.symbol.as_str().ends_with("#run"))
            .cloned()
            .expect("original function")
    };
    let cut_run = find_run(&cut);
    let full_run = find_run(&complete);
    assert_eq!(full_run.symbol, cut_run.symbol);
    assert_eq!(full_run.range, cut_run.range);
    assert!(full_run.source_complete);
    assert_eq!(full_run.source, source);
    assert_eq!(
        complete
            .documents
            .iter()
            .find_map(|doc| doc.file_content.as_ref()),
        Some(&source)
    );
    assert_eq!(
        complete
            .documents
            .iter()
            .find_map(|doc| doc.declaration_source.as_ref()),
        Some(&source)
    );
    let schema: serde_json::Value =
        serde_json::from_str(&rift_protocol::schema::package_index_schema_document())
            .expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("schema validator");
    let artifact = rift_core::package_records::encode_package_publication(&complete)
        .expect("publication records");
    let instance = serde_json::from_str(&artifact).expect("publication JSON");
    let errors = validator
        .iter_errors(&instance)
        .map(|error| error.to_string())
        .collect::<Vec<_>>();
    assert!(
        errors.is_empty(),
        "complete source publication must validate: {errors:?}"
    );
}

#[test]
fn retention_limits_refuse_zero_order_and_supported_ceiling() {
    for (record, total) in [
        (0, 1),
        (1, 0),
        (2, 1),
        (
            rift_protocol::index::PACKAGE_SOURCE_BYTES_CEILING + 1,
            u64::MAX,
        ),
    ] {
        let error = ExactPackageLimits::new(1, 1)
            .with_retained_source_bytes(record, total)
            .expect_err("invalid limits");
        assert_eq!(
            error.slug().as_str(),
            "rift.analysis.package_retained_source_limits_invalid"
        );
    }
    ExactPackageLimits::new(1, 1)
        .with_retained_source_bytes(rift_protocol::index::PACKAGE_SOURCE_BYTES_CEILING, u64::MAX)
        .expect("supported record ceiling");
}

#[test]
fn retained_copies_are_charged_before_allocation_and_refusal_preserves_usage() {
    let mut records = Records {
        retained_source: Some(RetainedSourceLimits {
            record_bytes_max: 4,
            total_bytes_max: 8,
        }),
        ..Records::default()
    };
    let path = rift_protocol::read::ProjectPath("src/lib.rs".to_owned());
    assert_eq!(
        records
            .retained("abcd", &path, 2)
            .expect("exact limit")
            .text,
        "abcd"
    );
    let error = records.retained("x", &path, 1).err().expect("one over");
    assert_eq!(
        error.slug().as_str(),
        "rift.analysis.package_retained_source_bytes_exceeded"
    );
    assert_eq!(records.retained_source_bytes, 8);
    assert_eq!(
        error
            .context()
            .find(|(key, _)| *key == "observed")
            .map(|(_, value)| value),
        Some("9".to_owned())
    );
}

#[test]
fn utf8_cut_and_overflow_refusal_keep_full_byte_accounting() {
    let path = rift_protocol::read::ProjectPath("src/lib.rs".to_owned());
    let mut records = Records {
        retained_source: Some(RetainedSourceLimits {
            record_bytes_max: 3,
            total_bytes_max: 4,
        }),
        ..Records::default()
    };
    let retained = records.retained("éé", &path, 2).expect("bounded UTF-8");
    assert_eq!(retained.text, "é");
    assert!(!retained.complete);
    assert_eq!(records.retained_source_bytes, 4);
    records.retained_source_bytes = u64::MAX;
    assert!(records.retained("x", &path, 1).is_err());
    assert_eq!(records.retained_source_bytes, u64::MAX);
}

#[test]
fn publication_retention_counts_file_documents_and_public_declaration_copies() {
    for (source, copies) in [("fn run() {}", 4), ("pub fn run() {}", 5)] {
        let source_bytes = source.len() as u64;
        let maximum = source_bytes * copies;
        let defaults = ExactPackageLimits::new(2, source_bytes + CARGO_MANIFEST.len() as u64);
        let accepted_limits = defaults
            .with_retained_source_bytes(u32::try_from(source.len()).expect("fixture size"), maximum)
            .expect("exact retention total");
        let accepted = analyze(source, accepted_limits).expect("exact total publication");
        let retained_bytes = accepted
            .units
            .iter()
            .map(|unit| unit.source.len())
            .sum::<usize>()
            + accepted
                .declarations
                .iter()
                .map(|symbol| symbol.source.len())
                .sum::<usize>()
            + accepted
                .documents
                .iter()
                .map(|document| {
                    document.file_content.as_ref().map_or(0, String::len)
                        + document.declaration_source.as_ref().map_or(0, String::len)
                })
                .sum::<usize>();
        assert_eq!(retained_bytes as u64, maximum);
        let refused_limits = defaults
            .with_retained_source_bytes(
                u32::try_from(source.len()).expect("fixture size"),
                maximum - 1,
            )
            .expect("one below exact retention total");
        let error = analyze(source, refused_limits).expect_err("retention total exceeded");
        assert_eq!(
            error.slug().as_str(),
            "rift.analysis.package_retained_source_bytes_exceeded"
        );
    }
}

fn analyze(
    source: &str,
    limits: ExactPackageLimits,
) -> Result<rift_protocol::index::PackagePublication, rift_error::RiftError> {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::analyze").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let package = super::fixture::identity();
    let owner = package.namespace().expect("fixture owner");
    let language = Language {
        name: "rust".to_owned(),
        dialect: None,
    };
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency {
            package: package.clone(),
        }),
        SourceKind::Authored,
    )?;
    let path = ProjectPath::new("src/lib.rs")?;
    let files = [PackageSource::new(&path, source).with_identity(&fixture_file_key_1)];
    let manifest_path = ProjectPath::new("Cargo.toml")?;
    let context = [PackageSource::new(&manifest_path, CARGO_MANIFEST)];
    let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)?
        .with_framework_context(&context, &[])?;
    Ok(PackageAnalyzer::analyze(input, 1)?.into_parts().0)
}

#[test]
fn restored_places_keep_nested_declaration_roots() {
    let source = "pub mod lamp { pub fn light() -> u8 { 1 } }";
    let files = vec![("src/lib.rs", source)];
    let rust = rift_syntax::ShippedLanguage::Rust;
    let fresh = super::fixture::package_result(rust, files.clone(), None).expect("fresh");
    let restored = super::fixture::package_result_with_syntax(rust, files, None, None, |input| {
        let parsed = input.parse().expect("parse once");
        let facts = rift_syntax::SyntaxFacts::decode(
            input.text(),
            input.identity().source_identity.clone(),
            input.identity().limits,
            &parsed.facts().encode().expect("encode"),
        )
        .expect("decode");
        Some(crate::PackageSyntax::new(
            input.identity().clone(),
            std::sync::Arc::new(facts),
        ))
    })
    .expect("restored");
    assert_eq!(restored.syntax_work().provider_calls, 1);
    let (file, places) = restored.declaration_places().next().expect("unit");
    assert_eq!(places, fresh.declaration_places().next().expect("unit").1);
    let facts = file.file().syntax();
    assert!(facts.syntax_elements().is_none());
    for name in ["lamp", "light"] {
        let index = file
            .declaration_symbols()
            .position(|symbol| symbol.name == name)
            .expect("symbol");
        assert!(places.contains(&rift_syntax::SyntaxPlace {
            holder: rift_syntax::SyntaxHolder::Declaration(index),
            index: 0,
            parent: None,
        }));
    }
}
