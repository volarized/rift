use super::*;
use rift_protocol::documentation::*;
use rift_protocol::read::{
    DerivationRevision, Language, ProjectPath, SourceKind, SourceLocationKind, SymbolAddress,
    SymbolOrigin, TextRange,
};
use rift_syntax::{
    MarkdownSyntaxProvider, PythonSyntaxProvider, RustSyntaxProvider, SyntaxLimits, SyntaxProvider,
    SyntaxSource,
};

pub(super) fn canonical_symbol(
    language: &str,
    namespace: &str,
    qualified_name: &str,
) -> SymbolAddress {
    let language = Language::from_identity_segment(language).expect("fixture language");
    let identity = crate::PackageAnalyzer::symbol_address(
        &(rift_protocol::identity::SymbolNamespace::Local),
        &language,
        &rift_protocol::identity::SymbolPath::declaration(
            vec![namespace.to_owned()],
            vec![qualified_name.to_owned()],
        ),
    )
    .expect("fixture identity");
    SymbolAddress::parse(identity.as_str()).expect("canonical fixture symbol")
}

fn source(path: &str, text: &str) -> DocumentationSource {
    let (format, media_type) = match path.rsplit('.').next().expect("extension") {
        "md" => (DocumentationSourceFormat::Markdown, "text/markdown"),
        "mdx" => (DocumentationSourceFormat::Mdx, "text/mdx"),
        "rst" => (DocumentationSourceFormat::RestructuredText, "text/x-rst"),
        "rs" | "py" => (DocumentationSourceFormat::AttachedComment, "text/markdown"),
        "txt" => (DocumentationSourceFormat::Text, "text/plain"),
        extension => panic!("unexpected fixture extension: {extension}"),
    };
    DocumentationSource {
        identity: DocumentationContentIdentity {
            source: DocumentationSourceIdentity::Project {
                path: ProjectPath(path.to_owned()),
            },
            cell: None,
        },
        origin: SymbolOrigin {
            location: Some(SourceLocationKind::Project),
            package: None,
            runtime: None,
            source_kind: SourceKind::Authored,
        },
        format,
        media_type: media_type.to_owned(),
        selection: if format == DocumentationSourceFormat::AttachedComment {
            DocumentationSelectionReason::AttachedComment
        } else {
            DocumentationSelectionReason::Workspace
        },
        byte_length: text.len() as u64,
        language: None,
        physical_ranges: Vec::new(),
        license: None,
    }
}

pub(super) fn input<'a>(path: &str, text: &'a str) -> DocumentationInput<'a> {
    input_with_key(path, text, crate::test_capture::digest(text))
}

pub(super) fn input_with_key<'a>(
    path: &str,
    text: &'a str,
    key: rift_core::FileKey,
) -> DocumentationInput<'a> {
    let chunks = crate::text_chunks(text, 16)
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| DocumentationChunk {
            identity: format!("{path}#{index}"),
            range: TextRange {
                start: chunk.byte_offset(),
                end: chunk.byte_offset() + chunk.content().len() as u64,
            },
        })
        .collect();
    DocumentationInput::new(source(path, text), text, key)
        .expect("source")
        .with_chunks(chunks)
        .expect("partition")
}

fn exact_text<'a>(text: &'a str, range: &TextRange) -> &'a str {
    let start = usize::try_from(range.start).expect("source range start fits");
    let end = usize::try_from(range.end).expect("source range end fits");
    &text[start..end]
}

fn collect(path: &str, text: &str) -> DocumentationCollection {
    collect_documentation(
        &DocumentationSourceSet::new(vec![input(path, text)]).expect("sources"),
        &[],
    )
    .expect("collection")
}

#[test]
fn incremental_collection_reuses_unchanged_source_facts_and_matches_full_build() {
    let previous_sources = DocumentationSourceSet::new(vec![
        input_with_key(
            "a.md",
            "# Alpha\n\nfirst body\n",
            crate::test_capture::static_digest("# Alpha\n\nfirst body\n"),
        ),
        input("b.md", "# Beta\n\nold body\n"),
    ])
    .expect("previous source set");
    let previous = collect_documentation(&previous_sources, &[]).expect("previous collection");

    let next_sources = DocumentationSourceSet::new(vec![
        input_with_key(
            "a.md",
            "# Alpha\n\nfirst body\n",
            crate::test_capture::static_digest("# Alpha\n\nfirst body\n"),
        ),
        input("b.md", "# Beta\n\nnew body\n"),
        input("c.md", "# Gamma\n\nnew source\n"),
    ])
    .expect("next source set");
    let incremental = collect_documentation_incremental(Some(&previous), &next_sources, &[])
        .expect("incremental collection");
    let full = collect_documentation(&next_sources, &[]).expect("full collection");

    assert_eq!(incremental.index(), full.index());
    let prior_cache = previous.extraction_cache().expect("process cache");
    let next_cache = incremental.extraction_cache().expect("next process cache");
    let alpha = &previous.index().sources[0].identity;
    let beta = &previous.index().sources[1].identity;
    assert!(std::sync::Arc::ptr_eq(
        &prior_cache.sources[alpha].facts,
        &next_cache.sources[alpha].facts,
    ));
    assert!(!std::sync::Arc::ptr_eq(
        &prior_cache.sources[beta].facts,
        &next_cache.sources[beta].facts,
    ));
}

#[test]
fn reused_block_facts_rebuild_complete_output_without_changing_prior_collection() {
    let content = "# Shared heading\n\nA body with enough text to cross chunk boundaries.\n";
    let previous_input = input("guide.md", content);
    let previous_sources =
        DocumentationSourceSet::new(vec![previous_input]).expect("previous source set");
    let previous = collect_documentation(&previous_sources, &[]).expect("previous collection");
    let previous_index = previous.index().clone();

    let next_input = input_with_key(
        "guide.md",
        content,
        previous_sources.sources()[0].captured_identity(),
    )
    .with_chunks(vec![rift_protocol::documentation::DocumentationChunk {
        identity: "guide.md#chunk/0".to_owned(),
        range: TextRange {
            start: 0,
            end: u64::try_from(content.len()).expect("fixture length"),
        },
    }])
    .expect("new chunk partition");
    let next_sources = DocumentationSourceSet::new(vec![next_input]).expect("next source set");
    let incremental = collect_documentation_incremental(Some(&previous), &next_sources, &[])
        .expect("incremental collection");
    let full = collect_documentation(&next_sources, &[]).expect("full collection");

    assert_eq!(incremental.index(), full.index());
    assert_eq!(previous.index(), &previous_index);
    let block = incremental.index().blocks.first().expect("document block");
    assert_eq!(block.source, next_sources.sources()[0].source().identity);
    let expected_chunks: Vec<_> = next_sources.sources()[0]
        .chunks()
        .iter()
        .filter(|chunk| chunk.range.end > block.range.start && chunk.range.start < block.range.end)
        .cloned()
        .collect();
    assert_eq!(block.chunks, expected_chunks);
    let identity = &previous.index().sources[0].identity;
    let previous_facts =
        &previous.extraction_cache().expect("previous cache").sources[identity].facts;
    let next_facts = &incremental.extraction_cache().expect("next cache").sources[identity].facts;
    assert!(std::sync::Arc::ptr_eq(previous_facts, next_facts));
}

#[test]
fn incremental_collection_relinks_cached_candidates_after_declaration_changes() {
    let content = "Use `Compass`.\n";
    let owner = source("lib.rs", "pub struct Compass;").identity;
    let rust = Language::from_identity_segment("rust").expect("Rust language");
    let python = Language::from_identity_segment("python").expect("Python language");
    let rust_symbol = canonical_symbol("rust", "lib.rs", "Compass");
    let python_symbol = canonical_symbol("python", "lib.rs", "Compass");
    let rust_declaration = DocumentationDeclaration::new(
        &rust_symbol,
        &rust,
        "Compass",
        "Compass",
        &owner,
        TextRange { start: 0, end: 19 },
    )
    .expect("Rust declaration");
    let python_declaration = DocumentationDeclaration::new(
        &python_symbol,
        &python,
        "Compass",
        "Compass",
        &owner,
        TextRange { start: 0, end: 19 },
    )
    .expect("Python declaration");
    let previous_sources =
        DocumentationSourceSet::new(vec![input("guide.md", content)]).expect("source set");
    let previous =
        collect_documentation(&previous_sources, std::slice::from_ref(&rust_declaration))
            .expect("previous collection");
    assert_eq!(previous.index().references.len(), 1);
    assert_eq!(previous.index().references[0].target, rust_symbol);
    let next = collect_documentation_incremental(
        Some(&previous),
        &previous_sources,
        &[rust_declaration, python_declaration],
    )
    .expect("updated declaration resolution");
    let full = collect_documentation(
        &previous_sources,
        &[
            DocumentationDeclaration::new(
                &rust_symbol,
                &rust,
                "Compass",
                "Compass",
                &owner,
                TextRange { start: 0, end: 19 },
            )
            .expect("Rust declaration"),
            DocumentationDeclaration::new(
                &python_symbol,
                &python,
                "Compass",
                "Compass",
                &owner,
                TextRange { start: 0, end: 19 },
            )
            .expect("Python declaration"),
        ],
    )
    .expect("full collection");

    assert_eq!(next.index(), full.index());
    assert!(next.index().references.is_empty());
    assert_eq!(next.index().unresolved_references.len(), 1);
    assert_eq!(
        next.index().unresolved_references[0].reason,
        DocumentationUnresolvedReason::Ambiguous
    );
}

#[test]
fn incremental_collection_invalidates_selection_changes() {
    let text = "# Guide\n\nOne paragraph.\n";
    let original = package_input(text, DocumentationSelectionReason::PackageArchive);
    let previous_sources = DocumentationSourceSet::new(vec![original]).expect("source set");
    let previous = collect_documentation(&previous_sources, &[]).expect("previous collection");

    let changed = package_input(text, DocumentationSelectionReason::CloudResolver);
    let next_sources = DocumentationSourceSet::new(vec![changed]).expect("changed source set");
    let incremental = collect_documentation_incremental(Some(&previous), &next_sources, &[])
        .expect("incremental collection");
    let full = collect_documentation(&next_sources, &[]).expect("full collection");

    assert_eq!(incremental.index(), full.index());
    let previous_cache = previous.extraction_cache().expect("previous cache");
    let next_cache = incremental.extraction_cache().expect("next cache");
    let identity = &previous.index().sources[0].identity;
    assert!(!std::sync::Arc::ptr_eq(
        &previous_cache.sources[identity].facts,
        &next_cache.sources[identity].facts,
    ));
}

#[test]
fn incremental_collection_adds_removes_and_renames_sources_exactly() {
    let previous_sources = DocumentationSourceSet::new(vec![
        input("a.md", "# Alpha\n\nKeep this source.\n"),
        input("removed.md", "# Removed\n\nDrop this source.\n"),
    ])
    .expect("previous source set");
    let previous = collect_documentation(&previous_sources, &[]).expect("previous collection");
    let next_sources = DocumentationSourceSet::new(vec![
        input("a.md", "# Alpha\n\nKeep this source.\n"),
        input("renamed.md", "# Renamed\n\nSame bytes, new owner.\n"),
    ])
    .expect("next source set");

    let incremental = collect_documentation_incremental(Some(&previous), &next_sources, &[])
        .expect("incremental collection");
    let full = collect_documentation(&next_sources, &[]).expect("full collection");

    assert_eq!(incremental.index(), full.index());
    assert_eq!(incremental.index().sources.len(), 2);
    assert!(incremental.index().sources.iter().all(|source| !matches!(
        &source.identity.source,
        DocumentationSourceIdentity::Project { path } if path.0 == "removed.md"
    )));
}

#[test]
fn incremental_attached_comments_invalidate_when_syntax_facts_appear_or_disappear() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::incremental_attached_comments_invalidate_when_syntax_facts_appear_or_disappear"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "/// Compass documentation.\npub struct Compass;\n";
    let path = rift_core::ProjectPath::new("lib.rs").expect("source path");
    let syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("Rust syntax");
    let syntax_symbol = syntax
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "Compass")
        .expect("Compass symbol");
    let language = syntax.language().clone();
    let symbol = canonical_symbol("rust", "lib.rs", "Compass");
    let owner = source("lib.rs", text).identity;
    let declaration = DocumentationDeclaration::new(
        &symbol,
        &language,
        &syntax_symbol.name,
        &syntax_symbol.qualified_name,
        &owner,
        TextRange {
            start: syntax_symbol.range.start,
            end: syntax_symbol.range.end,
        },
    )
    .expect("attached declaration");
    let absent_sources =
        DocumentationSourceSet::new(vec![input("lib.rs", text)]).expect("source without syntax");
    let absent = collect_documentation(&absent_sources, std::slice::from_ref(&declaration))
        .expect("collection without syntax");
    let present_input = input_with_key(
        "lib.rs",
        text,
        syntax
            .facts()
            .source_identity()
            .expect("captured file")
            .clone(),
    )
    .with_syntax(&syntax)
    .expect("matching syntax");
    let present_sources =
        DocumentationSourceSet::new(vec![present_input]).expect("source with syntax");

    let appeared = collect_documentation_incremental(
        Some(&absent),
        &present_sources,
        std::slice::from_ref(&declaration),
    )
    .expect("syntax appearance");
    let full_present = collect_documentation(&present_sources, std::slice::from_ref(&declaration))
        .expect("full source with syntax");
    assert_eq!(appeared.index(), full_present.index());
    assert!(!appeared.index().blocks.is_empty());

    let disappeared =
        collect_documentation_incremental(Some(&appeared), &absent_sources, &[declaration])
            .expect("syntax removal");
    assert_eq!(disappeared.index(), absent.index());
    assert!(disappeared.index().blocks.is_empty());
}

#[test]
fn incremental_attached_comments_reuse_facts_when_an_unattached_identity_changes() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::incremental_attached_comments_reuse_facts_when_an_unattached_identity_changes"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "/// Compass documentation.\npub struct Compass;\npub struct Needle;\n";
    let path = rift_core::ProjectPath::new("lib.rs").expect("source path");
    let syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("Rust syntax");
    let source = input_with_key(
        "lib.rs",
        text,
        syntax
            .facts()
            .source_identity()
            .expect("captured file")
            .clone(),
    )
    .with_syntax(&syntax)
    .expect("matching syntax");
    let sources = DocumentationSourceSet::new(vec![source]).expect("source with syntax");
    let owner = &sources.sources()[0].source().identity;
    let documented = canonical_symbol("rust", "lib.rs", "Compass");
    let original = canonical_symbol("rust", "lib.rs", "Needle");
    let renamed = canonical_symbol("rust", "example/lib.rs", "Needle");
    let declaration = |symbol, name| {
        let syntax_symbol = syntax
            .symbols()
            .iter()
            .find(|symbol| symbol.name == name)
            .expect("syntax declaration");
        DocumentationDeclaration::new(
            symbol,
            syntax.language(),
            &syntax_symbol.name,
            &syntax_symbol.qualified_name,
            owner,
            TextRange {
                start: syntax_symbol.range.start,
                end: syntax_symbol.range.end,
            },
        )
        .expect("declaration")
    };
    let previous = collect_documentation(
        &sources,
        &[
            declaration(&documented, "Compass"),
            declaration(&original, "Needle"),
        ],
    )
    .expect("previous collection");
    let next_declarations = [
        declaration(&documented, "Compass"),
        declaration(&renamed, "Needle"),
    ];
    let next = collect_documentation_incremental(Some(&previous), &sources, &next_declarations)
        .expect("incremental collection");
    let full = collect_documentation(&sources, &next_declarations).expect("cold collection");
    assert_eq!(next.index(), full.index());
    assert_eq!(next.index().blocks.len(), 1);
    let before = &previous
        .extraction_cache()
        .expect("previous extraction")
        .sources[owner]
        .facts;
    let after = &next.extraction_cache().expect("next extraction").sources[owner].facts;
    assert!(std::sync::Arc::ptr_eq(before, after));
}

#[test]
fn reopening_source_inputs_keeps_exact_bytes_syntax_and_partition() {
    use std::sync::Arc;
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::reopening_source_inputs_keeps_exact_bytes_syntax_and_partition"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = Arc::new("/// Compass documentation.\npub struct Compass;\n".to_owned());
    let path = rift_core::ProjectPath::new("lib.rs").expect("path");
    let parse = || {
        RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("Rust syntax")
    };
    let syntax = parse();
    let facts = syntax.shared_facts();
    let sources = DocumentationSourceSet::new(vec![
        input_with_key(
            "lib.rs",
            &text,
            syntax
                .facts()
                .source_identity()
                .expect("captured file")
                .clone(),
        )
        .with_syntax(&syntax)
        .expect("matching syntax")
        .with_shared_text(&text, 16),
    ])
    .expect("exact source");
    let identity = &sources.sources()[0].source().identity;
    let previous = collect_documentation(&sources, &[]).expect("input collected");
    let format = DocumentationSourceFormat::AttachedComment;
    let reopened = previous
        .reuse_source_input(identity, &text, Some(&facts), format, 16)
        .expect("prior input metadata");
    assert_eq!(reopened.source(), sources.sources()[0].source());
    assert!(std::ptr::eq(
        reopened.chunks(),
        sources.sources()[0].chunks()
    ));
    let different_text = Arc::new((*text).clone());
    let different_facts = parse().shared_facts();
    let refused = [
        (&different_text, Some(&facts), format, 16),
        (&text, Some(&different_facts), format, 16),
        (&text, None, format, 16),
        (&text, Some(&facts), format, 32),
        (&text, Some(&facts), DocumentationSourceFormat::Markdown, 16),
    ];
    for (text, syntax, format, chunk_bytes) in refused {
        assert!(
            previous
                .reuse_source_input(identity, text, syntax, format, chunk_bytes)
                .is_none()
        );
    }

    let documented = syntax
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "Compass")
        .expect("documented declaration");
    let id = canonical_symbol("rust", "fixture", "Compass");
    let declaration = DocumentationDeclaration::new(
        &id,
        syntax.language(),
        &documented.name,
        &documented.qualified_name,
        identity,
        TextRange {
            start: documented.range.start,
            end: documented.range.end,
        },
    )
    .expect("accepted documentation target");
    let reopened = DocumentationSourceSet::new(vec![reopened]).expect("reopened selection");
    let warm = collect_documentation_incremental(
        Some(&previous),
        &reopened,
        std::slice::from_ref(&declaration),
    )
    .expect("current attachments");
    let cold = collect_documentation(&sources, &[declaration]).expect("fresh attachments");
    assert_eq!(warm.index(), cold.index());
    assert_eq!(warm.index().blocks[0].symbol.as_ref(), Some(&id));
}

fn package_input(text: &str, selection: DocumentationSelectionReason) -> DocumentationInput<'_> {
    package_input_at("README.md", text, selection)
}

fn package_input_at<'a>(
    path: &str,
    text: &'a str,
    selection: DocumentationSelectionReason,
) -> DocumentationInput<'a> {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::package_input_at").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let mut record = source(path, text);
    record.identity.source = DocumentationSourceIdentity::Package {
        unit: rift_protocol::read::SourceAddress::parse(&format!(
            "rift://source?namespace=cargo&package=beacon&path={path}"
        ))
        .expect("source address"),
    };
    record.origin = SymbolOrigin {
        location: Some(SourceLocationKind::Dependency),
        package: Some(rift_protocol::read::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "beacon".to_owned(),
            version: "1.0.0".to_owned(),
        }),
        runtime: None,
        source_kind: SourceKind::Authored,
    };
    record.selection = selection;
    let chunks = crate::text_chunks(text, 16)
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| DocumentationChunk {
            identity: format!("{path}#{index}"),
            range: TextRange {
                start: chunk.byte_offset(),
                end: chunk.byte_offset() + chunk.content().len() as u64,
            },
        })
        .collect();
    DocumentationInput::new(record, text, fixture_file_key_1.clone())
        .expect("package source facts")
        .with_chunks(chunks)
        .expect("package source chunks")
}

fn compass_collection(text: &str) -> (DocumentationCollection, rift_protocol::read::SymbolAddress) {
    let symbol = canonical_symbol("rust", "lib.rs", "Compass");
    let owner = source("lib.rs", "pub struct Compass;").identity;
    let language = rift_protocol::read::Language::from_identity_segment("rust").expect("language");
    let declaration = DocumentationDeclaration::new(
        &symbol,
        &language,
        "Compass",
        "Compass",
        &owner,
        TextRange { start: 0, end: 19 },
    )
    .expect("declaration");
    let sources = DocumentationSourceSet::new(vec![input("guide.md", text)]).expect("sources");
    let collection = collect_documentation(&sources, &[declaration]).expect("collection");
    (collection, symbol)
}

#[test]
fn authored_declaration_links_resolve_without_selecting_or_fetching_code() {
    let address = canonical_symbol("rust", "lib.rs", "Compass");
    let text = format!(
        "Use [Compass](lib.rs#Compass), [address]({}), and `Compass`.\n",
        address.as_str()
    );
    let (collection, symbol) = compass_collection(&text);
    assert_eq!(collection.index().references.len(), 3);
    assert_eq!(collection.index().sources.len(), 1);
    for link in &collection.index().links {
        assert!(
            matches!(&link.resolution, DocumentationLinkResolution::Resolved { target: DocumentationTarget::Symbol { symbol: target } } if *target == symbol)
        );
    }
    assert_eq!(
        collection
            .references_to(&symbol)
            .filter(|reference| reference.evidence == DocumentationReferenceEvidence::AuthoredLink)
            .count(),
        2
    );
    let (absent, _) = compass_collection("[Missing](lib.rs#Missing)\n");
    assert!(absent.index().references.is_empty());
    assert!(matches!(
        absent.index().links[0].resolution,
        DocumentationLinkResolution::Unresolved { .. }
    ));
}

#[test]
fn package_sibling_link_resolves_with_exact_source_unit() {
    let sources = DocumentationSourceSet::new(vec![
        package_input_at(
            "README.md",
            "[source](src/lib.md)\n",
            DocumentationSelectionReason::PackageArchive,
        ),
        package_input_at(
            "src/lib.md",
            "# Library\n",
            DocumentationSelectionReason::PackageArchive,
        ),
    ])
    .expect("package source set");
    let collection = collect_documentation(&sources, &[]).expect("package collection");
    let link = collection
        .index()
        .links
        .iter()
        .find(|link| link.authored == "src/lib.md")
        .expect("sibling link");

    assert!(matches!(
        &link.resolution,
        DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Source { source, .. }
        } if matches!(
            &source.source,
            DocumentationSourceIdentity::Package { unit }
                if unit.as_str() == "rift://source?namespace=cargo&package=beacon&path=src/lib.md"
        )
    ));
}

#[test]
fn aggregate_collection_keeps_every_source_block() {
    let large = "entry.\n\n".repeat(3);
    let sources = DocumentationSourceSet::new(vec![
        input("a.txt", &large),
        input("b.txt", &large),
        input("z.txt", "kept.\n"),
    ])
    .expect("sources");
    let collection = collect_documentation(&sources, &[]).expect("collection");
    let index = collection.index();
    assert_eq!(index.blocks.len(), 7);
    let paths: std::collections::BTreeSet<_> = index
        .blocks
        .iter()
        .map(|block| &block.source.source)
        .collect();
    assert_eq!(
        paths,
        index
            .sources
            .iter()
            .map(|source| &source.identity.source)
            .collect()
    );
}

#[test]
fn context_returns_whole_excerpts_and_reports_missing_source() {
    let text = "αβγδ `Compass`.\n";
    let (collection, symbol) = compass_collection(text);
    let whole = documentation_context(&collection, &symbol, |_| Some(text));
    assert_eq!(whole.references[0].excerpt.as_deref(), Some(text));
    assert!(whole.warnings.is_empty());
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("warn")
        .install()
        .expect("warning recorder");
    let missing = documentation_context(&collection, &symbol, |_| None);
    assert_eq!(missing.references.len(), 1);
    assert!(missing.references[0].excerpt.is_none());
    let records = drain.queued_records();
    assert!(
        records
            .iter()
            .any(|record| record.operation() == "documentation.excerpt"
                && record.fields().contains("SourceUnavailable")),
        "{records:?}"
    );
    validate_documentation_context(&whole, &symbol).expect("valid context");
    validate_documentation_context(&missing, &symbol).expect("valid missing-source context");
}

#[test]
fn context_retains_references_when_source_is_unavailable() {
    let text = "See `Compass` first.\n\nSee `Compass` second.\n";
    let (collection, symbol) = compass_collection(text);
    let context = documentation_context(&collection, &symbol, |_| None);

    assert_eq!(context.references.len(), 2);
}

#[test]
fn context_names_source_unavailable_before_block_range() {
    let text = "`Compass` is documented here.\n";
    let (collection, symbol) = compass_collection(text);
    let context = documentation_context(&collection, &symbol, |_| Some("short"));

    assert_eq!(context.references.len(), 1);
    assert!(context.references[0].excerpt.is_none());
}

#[test]
fn context_rejects_excerpt_longer_than_block_range() {
    let text = "`Compass` is documented here.\n";
    let (collection, symbol) = compass_collection(text);
    let mut context = documentation_context(&collection, &symbol, |_| Some(text));
    let block = &collection.index().blocks[0];
    let range_bytes =
        usize::try_from(block.range.end - block.range.start).expect("block range fits memory");
    context.references[0].excerpt = Some("x".repeat(range_bytes + 1));

    let error = validate_documentation_context(&context, &symbol).expect_err("oversized excerpt");
    assert_eq!(
        crate::documentation::failure::violation(&error),
        DocumentationViolation::Range
    );
    assert_eq!(
        crate::documentation::failure::context_value(&error, "field").as_deref(),
        Some("excerpt")
    );
}

#[test]
fn attached_comment_without_matching_syntax_is_omitted_with_warning() {
    let text = "pub fn serve() {}\n";
    let collection = collect("src/lib.rs", text);

    assert!(collection.index().blocks.is_empty());
    assert!(collection.index().warnings.iter().any(|warning| {
        warning.kind == DocumentationWarningKind::UnsupportedFormat
            && warning.stage == DocumentationStage::Extract
    }));
}

#[test]
fn context_returns_every_reference_in_order() {
    let text = "`Compass`\n\n".repeat(100);
    let (collection, symbol) = compass_collection(&text);
    let context = documentation_context(&collection, &symbol, |_| Some(&text));
    assert_eq!(context.references.len(), 100);
    assert!(context.warnings.is_empty());
    let expected: Vec<_> = collection
        .references_to(&symbol)
        .map(|reference| &reference.identity)
        .collect();
    let observed: Vec<_> = context
        .references
        .iter()
        .map(|hit| &hit.reference.identity)
        .collect();
    assert_eq!(observed, expected);
    validate_documentation_context(&context, &symbol).expect("valid reference context");
    let subset = DocumentationCollection::from_candidate_blocks(
        collection.index().documentation_revision.clone(),
        collection.index().sources.clone(),
        collection.index().blocks.clone(),
    )
    .expect("projection metadata");
    assert_eq!(subset.index().blocks, collection.index().blocks);
    assert!(subset.index().references.is_empty());
    assert!(
        DocumentationCollection::from_candidate_blocks(
            DerivationRevision("oldrev".to_owned()),
            collection.index().sources.clone(),
            collection.index().blocks.clone()
        )
        .is_err()
    );
}

#[test]
fn markdown_metadata_maps_exact_bytes_without_retaining_text() {
    for ending in ["\n", "\r\n"] {
        let text = format!(
            "# Guide{ending}{ending}Use `Beacon`.{ending}{ending}```rust{ending}let x = 1;{ending}```{ending}"
        );
        let collection = collect("README.md", &text);
        let index = collection.index();
        assert!(
            index
                .blocks
                .iter()
                .any(|block| block.kind == DocumentationBlockKind::Code
                    && block.language.as_deref() == Some("rust"))
        );
        for block in &index.blocks {
            assert!(!exact_text(&text, &block.range).is_empty());
            assert_eq!(block.source, index.sources[0].identity);
            assert!(!block.chunks.is_empty());
            assert_eq!(block.heading_path.last().expect("heading").name, "Guide");
        }
        assert_eq!(index.unresolved_references.len(), 1);
        assert_eq!(index.unresolved_references[0].authored, "Beacon");
        let encoded = serde_json::to_value(index).expect("JSON");
        assert!(encoded["blocks"][0].get("text").is_none());
    }
}

#[test]
fn supplied_markdown_syntax_produces_same_metadata_as_owned_parse() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::supplied_markdown_syntax_produces_same_metadata_as_owned_parse"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "# Notes\n\nOne paragraph.\n\n## Notes\nTwo.\n";
    let path = rift_core::ProjectPath::new("README.md").expect("path");
    let syntax = MarkdownSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let sources = DocumentationSourceSet::new(vec![
        input_with_key(
            "README.md",
            text,
            syntax
                .facts()
                .source_identity()
                .expect("captured file")
                .clone(),
        )
        .with_syntax(&syntax)
        .expect("matching syntax"),
    ])
    .expect("set");
    assert_eq!(
        collect_documentation(&sources, &[])
            .expect("collection")
            .index(),
        collect("README.md", text).index()
    );
}

#[test]
fn supplied_markdown_syntax_keeps_every_parser_fact() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::supplied_markdown_syntax_keeps_every_parser_fact"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "# Notes\n\nOne paragraph.\n\n## Notes\nTwo.\n";
    let path = rift_core::ProjectPath::new("README.md").expect("path");
    let syntax = MarkdownSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let shared = input_with_key(
        "README.md",
        text,
        syntax
            .facts()
            .source_identity()
            .expect("captured file")
            .clone(),
    )
    .with_syntax(&syntax)
    .expect("matching syntax");
    let sources = DocumentationSourceSet::new(vec![shared]).expect("sources");
    let collection = collect_documentation(&sources, &[]).expect("collection");
    assert_eq!(collection.index(), collect("README.md", text).index());
    assert_eq!(collection.index().blocks.len(), 4);
}

#[test]
fn rst_references_resolve_local_targets_and_keep_missing_or_ambiguous_names() {
    let text = concat!(
        "See target_ and external_ and missing_ and repeated_.\n\n",
        ".. _target:\n\n",
        ".. _external: https://example.invalid/path\n\n",
        ".. _Repeated:\n\n",
        ".. _repeated:\n",
    );
    let collection = collect("README.rst", text);
    let links = &collection.index().links;
    let local = links
        .iter()
        .find(|link| link.authored == "#target")
        .unwrap_or_else(|| panic!("local target link missing: {links:#?}"));
    assert!(matches!(
        local.resolution,
        DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Source { .. }
        }
    ));
    assert!(links.iter().any(|link| {
        link.authored == "https://example.invalid/path"
            && link.resolution
                == DocumentationLinkResolution::Unresolved {
                    reason: DocumentationUnresolvedReason::External,
                }
    }));
    assert!(links.iter().any(|link| {
        link.authored == "missing"
            && link.resolution
                == DocumentationLinkResolution::Unresolved {
                    reason: DocumentationUnresolvedReason::Missing,
                }
    }));
    assert!(links.iter().any(|link| {
        link.authored == "repeated"
            && link.resolution
                == DocumentationLinkResolution::Unresolved {
                    reason: DocumentationUnresolvedReason::Ambiguous,
                }
    }));
}

#[test]
fn rst_embedded_uris_keep_the_destination_and_its_bytes() {
    let text = concat!(
        "See `text <https://example.invalid/a>`_, ",
        "`anonymous <https://example.invalid/end_>`__, ",
        "and `<docs/other.rst>`__.\n",
    );
    let sources = DocumentationSourceSet::new(vec![
        input("README.rst", text),
        input("docs/other.rst", "Details.\n"),
    ])
    .expect("sources");
    let collection = collect_documentation(&sources, &[]).expect("collection");
    let links = &collection.index().links;
    assert_eq!(links.len(), 3);
    for target in ["https://example.invalid/a", "https://example.invalid/end_"] {
        let link = links
            .iter()
            .find(|link| link.authored == target)
            .expect("external link");
        assert_eq!(exact_text(text, &link.range), target);
        assert_eq!(
            link.resolution,
            DocumentationLinkResolution::Unresolved {
                reason: DocumentationUnresolvedReason::External,
            }
        );
    }
    let local = links
        .iter()
        .find(|link| link.authored == "docs/other.rst")
        .expect("local link");
    assert_eq!(exact_text(text, &local.range), "docs/other.rst");
    assert!(matches!(
        local.resolution,
        DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Source { .. }
        }
    ));
}

#[test]
fn rst_embedded_aliases_follow_the_named_target() {
    let text = concat!(
        "See `alias <named_>`_ and `another <named phrase_>`__.\n\n",
        ".. _named: https://example.invalid/a\n\n",
        ".. _named phrase: https://example.invalid/b\n",
    );
    let collection = collect("README.rst", text);
    let links = &collection.index().links;
    assert_eq!(links.len(), 2);
    for (authored, target) in [
        ("https://example.invalid/a", "named"),
        ("https://example.invalid/b", "named phrase"),
    ] {
        let link = links
            .iter()
            .find(|link| link.authored == authored)
            .expect("alias link");
        assert_eq!(exact_text(text, &link.range), target);
        assert_eq!(
            link.resolution,
            DocumentationLinkResolution::Unresolved {
                reason: DocumentationUnresolvedReason::External,
            }
        );
    }
}

#[test]
fn markdown_publication_omits_whitespace_only_blocks() {
    for path in ["README.md", "guide.mdx"] {
        let text = "\u{00a0}\u{2003}\n\nKept.\n\n```text\n  payload\n```\n";
        let collection = collect(path, text);
        let blocks = &collection.index().blocks;
        assert_eq!(blocks.len(), 2, "{path}");
        assert_eq!(exact_text(text, &blocks[0].range), "Kept.\n");
        assert_eq!(blocks[1].kind, DocumentationBlockKind::Code);
        assert!(exact_text(text, &blocks[1].range).contains("  payload"));
        assert!(collect(path, "\u{2003}\n").index().blocks.is_empty());
    }
}

#[test]
fn rst_collection_keeps_code_block_language() {
    let text = ".. code-block:: rust\n\n    fn main() {}\n";
    let collection = collect("guide.rst", text);
    let block = collection
        .index()
        .blocks
        .iter()
        .find(|block| block.kind == DocumentationBlockKind::Code)
        .expect("code block");

    assert_eq!(block.language.as_deref(), Some("rust"));
    assert!(exact_text(text, &block.range).contains("fn main()"));
}

#[test]
fn missing_markdown_reference_label_stays_unresolved() {
    let collection = collect("README.md", "See [Compass][unknown].\n");
    let link = collection.index().links.first().expect("reference link");

    assert!(link.authored.contains("unknown"));
    assert_eq!(
        link.resolution,
        DocumentationLinkResolution::Unresolved {
            reason: DocumentationUnresolvedReason::Missing,
        }
    );
}

#[test]
fn rst_double_underscore_reference_range_omits_markers() {
    let text = "See target__.\n";
    let collection = collect("README.rst", text);
    let link = collection
        .index()
        .links
        .iter()
        .find(|link| link.authored == "target")
        .expect("double-underscore reference");

    assert_eq!(exact_text(text, &link.range), "target");
}

#[test]
fn rst_collection_keeps_every_source() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::rst_collection_keeps_every_source").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "item.\n\n".repeat(128);
    let rst = DocumentationInput::new(
        source("guide.rst", &text),
        &text,
        fixture_file_key_1.clone(),
    )
    .expect("RST source");
    let markdown = input("z-guide.md", "# Guide\n\nKept.\n");
    let sources = DocumentationSourceSet::new(vec![rst, markdown]).expect("sources");
    let collection = collect_documentation(&sources, &[]).expect("collection");
    assert_eq!(collection.index().blocks.len(), 130);
}

#[test]
fn markdown_syntax_bound_omits_source_and_keeps_following_source() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::markdown_syntax_bound_omits_source_and_keeps_following_source"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let mut nested = String::new();
    for _ in 0..100_001 {
        nested.push_str("item\n\n");
    }
    let markdown = DocumentationInput::new(
        source("guide.md", &nested),
        &nested,
        fixture_file_key_1.clone(),
    )
    .expect("bounded source bytes");
    let next = input("z-guide.md", "# Guide\n\nKept.\n");
    let sources = DocumentationSourceSet::new(vec![markdown, next]).expect("sources");

    let collection = collect_documentation(&sources, &[]).expect("partial collection");

    assert_eq!(collection.index().blocks.len(), 2);
    assert!(collection.index().warnings.iter().any(|warning| {
        warning.source.source
            == DocumentationSourceIdentity::Project {
                path: ProjectPath("guide.md".to_owned()),
            }
            && warning.kind == DocumentationWarningKind::MalformedSource
            && warning.stage == DocumentationStage::Extract
    }));
}

#[test]
fn supplied_syntax_with_same_path_and_different_bytes_is_refused() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::supplied_syntax_with_same_path_and_different_bytes_is_refused"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "# Guide\n";
    let other_text = "# Other\n";
    let path = rift_core::ProjectPath::new("README.md").expect("path");
    let syntax = MarkdownSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: other_text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("syntax");
    let error = input("README.md", text)
        .with_syntax(&syntax)
        .expect_err("unrelated syntax facts");
    assert_eq!(
        crate::documentation::failure::violation(&error),
        DocumentationViolation::Format
    );
}

#[test]
fn attached_comment_blocks_keep_original_bytes_and_exact_symbol() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::attached_comment_blocks_keep_original_bytes_and_exact_symbol"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "/// Answers one request.\npub fn serve() {}\n";
    let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
    let syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("Rust syntax");
    let symbol = &syntax.symbols()[0];
    let symbol_fqdn = canonical_symbol(
        &syntax.language().identity_segment(),
        path.as_str(),
        &symbol.qualified_name,
    );
    let identity = DocumentationContentIdentity {
        source: DocumentationSourceIdentity::Project {
            path: ProjectPath("src/lib.rs".to_owned()),
        },
        cell: None,
    };
    let declaration = DocumentationDeclaration::new(
        &symbol_fqdn,
        syntax.language(),
        &symbol.name,
        &symbol.qualified_name,
        &identity,
        TextRange {
            start: symbol.range.start,
            end: symbol.range.end,
        },
    )
    .expect("declaration");
    let sources = DocumentationSourceSet::new(vec![
        input_with_key(
            "src/lib.rs",
            text,
            syntax
                .facts()
                .source_identity()
                .expect("captured file")
                .clone(),
        )
        .with_syntax(&syntax)
        .expect("matching syntax"),
    ])
    .expect("sources");

    let collection = collect_documentation(&sources, &[declaration]).expect("collection");
    let block = collection
        .index()
        .blocks
        .first()
        .expect("attached comment block");
    assert_eq!(block.symbol.as_ref(), Some(&symbol_fqdn));
    assert_eq!(exact_text(text, &block.range), "/// Answers one request.\n");
    assert!(!block.chunks.is_empty());
}

#[test]
fn attached_comment_blocks_keep_each_source_declaration() {
    let first_text = "/// First documentation.\npub fn first() {}\n";
    let second_text = "/// Second documentation.\npub fn second() {}\n";
    let first_input = input("src/first.rs", first_text);
    let second_input = input("src/second.rs", second_text);
    let fixture_file_key_1 = first_input.captured_identity();
    let fixture_file_key_2 = second_input.captured_identity();
    let first_path = rift_core::ProjectPath::new("src/first.rs").expect("first path");
    let second_path = rift_core::ProjectPath::new("src/second.rs").expect("second path");
    let first_syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &first_path,
                text: first_text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("first Rust syntax");
    let second_syntax = RustSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &second_path,
                text: second_text,
                identity: Some(&fixture_file_key_2),
            },
            SyntaxLimits::default(),
        )
        .expect("second Rust syntax");
    let first_symbol = &first_syntax.symbols()[0];
    let second_symbol = &second_syntax.symbols()[0];
    let first_symbol_fqdn = canonical_symbol(
        &first_syntax.language().identity_segment(),
        first_path.as_str(),
        &first_symbol.qualified_name,
    );
    let second_symbol_fqdn = canonical_symbol(
        &second_syntax.language().identity_segment(),
        second_path.as_str(),
        &second_symbol.qualified_name,
    );
    let first_identity = source("src/first.rs", first_text).identity;
    let second_identity = source("src/second.rs", second_text).identity;
    let first_declaration = DocumentationDeclaration::new(
        &first_symbol_fqdn,
        first_syntax.language(),
        &first_symbol.name,
        &first_symbol.qualified_name,
        &first_identity,
        TextRange {
            start: first_symbol.range.start,
            end: first_symbol.range.end,
        },
    )
    .expect("first declaration");
    let second_declaration = DocumentationDeclaration::new(
        &second_symbol_fqdn,
        second_syntax.language(),
        &second_symbol.name,
        &second_symbol.qualified_name,
        &second_identity,
        TextRange {
            start: second_symbol.range.start,
            end: second_symbol.range.end,
        },
    )
    .expect("second declaration");
    let sources = DocumentationSourceSet::new(vec![
        first_input
            .with_syntax(&first_syntax)
            .expect("matching first syntax"),
        second_input
            .with_syntax(&second_syntax)
            .expect("matching second syntax"),
    ])
    .expect("sources");

    let collection = collect_documentation(&sources, &[first_declaration, second_declaration])
        .expect("collection");
    assert_eq!(collection.index().blocks.len(), 2);
    assert_eq!(
        collection.index().blocks[0].symbol.as_ref(),
        Some(&first_symbol_fqdn)
    );
    assert_eq!(
        collection.index().blocks[1].symbol.as_ref(),
        Some(&second_symbol_fqdn)
    );
    assert_eq!(
        exact_text(first_text, &collection.index().blocks[0].range),
        "/// First documentation.\n"
    );
    assert_eq!(
        exact_text(second_text, &collection.index().blocks[1].range),
        "/// Second documentation.\n"
    );
}

#[test]
fn python_docstring_blocks_keep_exact_content_range_and_symbol() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::python_docstring_blocks_keep_exact_content_range_and_symbol"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let text = "def serve():\n    \"\"\"Answers one request.\"\"\"\n    return True\n";
    let path = rift_core::ProjectPath::new("src/app.py").expect("path");
    let syntax = PythonSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("Python syntax");
    let symbol = syntax
        .symbols()
        .iter()
        .find(|symbol| symbol.qualified_name == "serve")
        .expect("function symbol");
    let symbol_fqdn = canonical_symbol(
        &syntax.language().identity_segment(),
        path.as_str(),
        &symbol.qualified_name,
    );
    let identity = source("src/app.py", text).identity;
    let declaration = DocumentationDeclaration::new(
        &symbol_fqdn,
        syntax.language(),
        &symbol.name,
        &symbol.qualified_name,
        &identity,
        TextRange {
            start: symbol.range.start,
            end: symbol.range.end,
        },
    )
    .expect("declaration");
    let sources = DocumentationSourceSet::new(vec![
        input_with_key(
            "src/app.py",
            text,
            syntax
                .facts()
                .source_identity()
                .expect("captured file")
                .clone(),
        )
        .with_syntax(&syntax)
        .expect("matching syntax"),
    ])
    .expect("sources");

    let collection = collect_documentation(&sources, &[declaration]).expect("collection");
    let block = collection.index().blocks.first().expect("docstring block");
    assert_eq!(block.symbol.as_ref(), Some(&symbol_fqdn));
    assert_eq!(exact_text(text, &block.range), "Answers one request.");
}

#[test]
fn block_identity_tracks_structural_ranges_and_keeps_same_range_edits() {
    let before = collect("README.md", "# Guide\n\nFirst.\n");
    let edited = collect("README.md", "# Other\n\nLater.\n");
    assert_eq!(before.index().blocks.len(), edited.index().blocks.len());
    for (before, edited) in before.index().blocks.iter().zip(&edited.index().blocks) {
        assert_eq!(before.identity, edited.identity);
        assert_eq!(before.range, edited.range);
    }
    let shifted = collect("README.md", "\n\n# Guide\n\nChanged.\n");
    for (before, shifted) in before.index().blocks.iter().zip(&shifted.index().blocks) {
        assert_ne!(before.identity, shifted.identity);
        assert_ne!(before.range, shifted.range);
    }
    let changes = shifted.changes_from(Some(&before));
    assert_eq!(changes.blocks.added.len(), shifted.index().blocks.len());
    assert_eq!(changes.blocks.removed.len(), before.index().blocks.len());
}

#[test]
fn plain_text_paragraphs_preserve_crlf_and_missing_final_newline() {
    let text = "First\r\ncontinued.\r\n\r\nSecond.";
    let collection = collect("guide.txt", text);
    let blocks = &collection.index().blocks;
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        exact_text(text, &blocks[0].range),
        "First\r\ncontinued.\r\n"
    );
    assert_eq!(exact_text(text, &blocks[1].range), "Second.");
    assert_eq!(blocks[1].line, 4);
}

#[test]
fn local_links_resolve_and_generated_fragments_remain_unresolved() {
    let text = "# Guide\n\n[Other](other.md) [heading](other.md#title) [remote](https://example.com) [ref][other]\n\n[other]: other.md\n";
    let sources = DocumentationSourceSet::new(vec![
        input("README.md", text),
        input("other.md", "# Title\n"),
    ])
    .expect("set");
    let collection = collect_documentation(&sources, &[]).expect("collection");
    let links = &collection.index().links;
    assert!(links.iter().any(|link| matches!(
        link.resolution,
        DocumentationLinkResolution::Unresolved {
            reason: DocumentationUnresolvedReason::Fragment
        }
    )));
    assert!(links.iter().any(|link| matches!(
        link.resolution,
        DocumentationLinkResolution::Unresolved {
            reason: DocumentationUnresolvedReason::External
        }
    )));
    assert!(
        links
            .iter()
            .filter(|link| link.authored == "other.md"
                && matches!(
                    link.resolution,
                    DocumentationLinkResolution::Resolved { .. }
                ))
            .count()
            >= 2
    );
}

#[test]
fn authored_destinations_refuse_invalid_paths_and_never_fetch_external_urls() {
    let text = concat!(
        "[outside](../../outside.md) ",
        "[query](next.md?view=full) ",
        "[backslash](folder\\file.md) ",
        "[control](bad%00path.md) ",
        "[remote](//example.invalid/guide)\n",
    );
    let collection = collect("docs/README.md", text);
    let links = &collection.index().links;

    for authored in [
        "../../outside.md",
        "next.md?view=full",
        "folder\\file.md",
        "bad%00path.md",
    ] {
        assert!(
            links.iter().any(|link| {
                link.authored == authored
                    && link.resolution
                        == DocumentationLinkResolution::Unresolved {
                            reason: DocumentationUnresolvedReason::Invalid,
                        }
            }),
            "expected invalid destination: {authored}; links={links:#?}"
        );
    }
    assert!(links.iter().any(|link| {
        link.authored == "//example.invalid/guide"
            && link.resolution
                == DocumentationLinkResolution::Unresolved {
                    reason: DocumentationUnresolvedReason::External,
                }
    }));
}

#[test]
fn mdx_omitted_construct_stays_out_of_metadata() {
    let text = "# Guide\n\nPlain.\n\n<Component />\n\n{value}\n\n```jsx\n<Component />\n```\n";
    let collection = collect("guide.mdx", text);
    assert!(
        collection
            .index()
            .warnings
            .iter()
            .any(|warning| warning.kind == DocumentationWarningKind::OmittedRange)
    );
    assert!(
        collection
            .index()
            .blocks
            .iter()
            .any(|block| block.kind == DocumentationBlockKind::Code)
    );
    assert!(
        !collection
            .index()
            .blocks
            .iter()
            .any(|block| block.kind == DocumentationBlockKind::Prose
                && exact_text(text, &block.range).contains("{value}"))
    );
}

#[test]
fn incomplete_or_overlapping_baseline_partition_is_refused() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::incomplete_or_overlapping_baseline_partition_is_refused"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    for ranges in [
        vec![(0, 2)],
        vec![(0, 2), (1, 4)],
        vec![(1, 4)],
        vec![(0, 5)],
    ] {
        let chunks = ranges
            .into_iter()
            .enumerate()
            .map(|(index, (start, end))| DocumentationChunk {
                identity: format!("README.md#{index}"),
                range: TextRange { start, end },
            })
            .collect();
        assert!(
            DocumentationInput::new(
                source("README.md", "text"),
                "text",
                fixture_file_key_1.clone()
            )
            .expect("input")
            .with_chunks(chunks)
            .is_err()
        );
    }
}

#[test]
fn removal_publishes_without_stale_blocks() {
    let before = collect("README.md", "# Before\n\n`Missing`\n");
    let empty = collect_documentation(
        &DocumentationSourceSet::new(Vec::new()).expect("empty"),
        &[],
    )
    .expect("collection");
    assert_eq!(
        empty.changes_from(Some(&before)).blocks.removed.len(),
        before.index().blocks.len()
    );
    assert!(collect("empty.txt", "").index().blocks.is_empty());
}

#[test]
fn long_fragment_names_resolve_to_their_complete_target() {
    let collection = collect("guide.md", "Body.\n");
    let index = collection.index();
    let name = "a".repeat((1 << 20) + 1);
    let range = TextRange { start: 0, end: 4 };
    let fragments = [DocumentationFragment {
        source: index.sources[0].identity.clone(),
        name: name.clone(),
        range: range.clone(),
    }];
    let mut links = [DocumentationLink {
        block: index.blocks[0].identity.clone(),
        authored: format!("#{name}"),
        range: range.clone(),
        resolution: DocumentationLinkResolution::Unresolved {
            reason: DocumentationUnresolvedReason::Missing,
        },
    }];
    resolve_links(&index.sources, &index.blocks, &mut links, &fragments)
        .expect("resolved fragment");
    assert_eq!(
        links[0].resolution,
        DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Source {
                source: index.sources[0].identity.clone(),
                range
            }
        }
    );
}
