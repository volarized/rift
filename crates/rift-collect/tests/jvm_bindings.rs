//! Compiler-selected physical targets retain candidate and callable identity.

use rift_collect::{
    Batch, ByteRange, Category, CollectionInput, CollectionSource, CompilationBindings,
    CompilerPublication, Coverage, Evidence, Inventory, Observation, SourceAnchor,
};
use rift_core::SourceUnitId;
use rift_protocol::{identity::SourceAddress, read::EdgeKind, symbol_read::SymbolBinding};

fn address(path: &str, range: Option<(u64, u64)>) -> SourceAddress {
    let fragment = range.map_or(String::new(), |(start, end)| format!("#{start}-{end}"));
    SourceAddress::parse(&format!(
        "rift://source?namespace=local&path={path}{fragment}"
    ))
    .expect("source")
}

pub(super) fn compilation(module: &str) -> CompilationBindings {
    serde_json::from_value(serde_json::json!({
        "unit":"rift://source?namespace=local&path=Client.java", "source":"rift://source?namespace=local&path=Client.java",
        "provider":"lsp", "provider_revision":3, "producer":{"name":"jvm.compiler","revision":"1"},
        "owners":[{"candidate":{"owner":"rift://symbol/java/com/acme#Client/run", "binding":{"jpms.module":"reader"},"provider":"jvm","member":"reader:Client/run"},
            "symbol":"rift://symbol/java/com/acme#Client/run", "provider":"jvm", "member":"run", "source":"rift://source?namespace=local&path=Client.java#0-40"}],
        "claims":[], "declarations":[{"unit":"rift://source?namespace=local&path=Parser.kt", "range":{"start":10,"end":30}, "target":{
            "candidate":{"owner":"rift://symbol/kotlin/com/acme#load", "binding":{
                "jpms.module":module,"jpms.graph":"reader-v1", "maven.artifact":"com.acme:parser:jar:linux:1.0", "classpath.entry":"0","classloader":"application"},
                "provider":"jvm", "member":format!("{module}:load")}, "symbol":"rift://symbol/kotlin/com/acme#load",
            "source":"rift://source?namespace=local&path=Parser.kt#0-60", "scope":"rift://source?namespace=local&path=Parser.kt#10-30"
        }}]
    })).expect("selected compiler bindings")
}

pub(super) fn inventory() -> Inventory {
    let mut inventory = Inventory::default();
    for path in ["Client.java", "Parser.kt"] {
        let unit = SourceUnitId::parse(&format!("rift://source?namespace=local&path={path}"))
            .expect("unit");
        inventory
            .insert(
                CollectionSource::new(
                    rift_core::FileKey::captured(std::path::Path::new("fixture"), super::CAPTURE),
                    unit,
                    None,
                    None,
                    path.into(),
                    "x".repeat(80).into(),
                    0,
                )
                .expect("source"),
            )
            .expect("inventory");
    }
    inventory
}

pub(super) fn batch(inventory: &Inventory) -> Batch {
    let unit = SourceUnitId::parse("rift://source?namespace=local&path=Parser.kt").expect("unit");
    Batch {
        bindings: None,
        coverage: Coverage::Complete,
        observations: vec![Observation {
            id: "call-1".into(),
            occurrence: ByteRange { start: 5, end: 9 },
            enclosing: Some(ByteRange { start: 0, end: 40 }),
            target: Some(SourceAnchor {
                unit: unit.to_string(),
                identity: inventory.get(&unit).expect("target").identity().clone(),
                range: ByteRange { start: 10, end: 30 },
            }),
            evidence: Evidence::Resolution,
        }],
    }
}

#[test]
fn overload_ranges_and_ownerless_imports_publish_independently() {
    let inventory = inventory();
    let mut compilation = compilation("first");
    let mut overload = compilation.declarations[0].clone();
    overload.range = ByteRange { start: 40, end: 60 };
    overload.target.scope = Some(address("Parser.kt", Some((40, 60))));
    overload.target.candidate.member = "load(String)".into();
    compilation.declarations.push(overload.clone());
    let unit = SourceUnitId::parse(&compilation.unit).expect("unit");
    let publication = CompilerPublication::new(compilation).expect("overloads");
    let mut batch = batch(&inventory);
    batch.observations[0].target.as_mut().expect("target").range = overload.range;
    batch.observations[0].enclosing = None;
    for (category, expected) in [
        (Category::Imports, EdgeKind::Imports),
        (Category::References, EdgeKind::References),
    ] {
        let mut input = CollectionInput::new(&inventory, &unit).expect("input");
        let published = publication
            .publish(&mut input, category, &batch)
            .expect("publication");
        let row = &published.occurrences[0];
        assert_eq!(row.target, overload.target);
        assert_eq!(row.kinds, [expected]);
        assert_eq!(row.owner, None);
    }
}

#[test]
fn unresolved_membership_preserves_physical_observations() {
    let inventory = inventory();
    let compilation = compilation("first");
    let unit = SourceUnitId::parse(&compilation.unit).expect("unit");
    let publication = CompilerPublication::new(compilation).expect("publication");
    let mut batch = batch(&inventory);
    batch.coverage = Coverage::Partial;
    batch.observations[0].target.as_mut().expect("target").range = ByteRange { start: 11, end: 30 };
    let mut input = CollectionInput::new(&inventory, &unit).expect("input");
    let published = publication
        .publish(&mut input, Category::Calls, &batch)
        .expect("unresolved member");
    assert_eq!(published.unresolved, batch.observations);
    let mut other = batch.clone();
    other.observations[0].evidence = Evidence::Candidate;
    let published = publication
        .publish(&mut input, Category::Calls, &other)
        .expect("possible match");
    assert_eq!(published.unresolved, other.observations);
}

#[test]
fn compilation_refuses_conflicting_membership_and_source_ownership() {
    let original = compilation("first");
    let changes: [fn(&mut CompilationBindings); 10] = [
        |c| c.declarations.push(c.declarations[0].clone()),
        |c| c.owners.push(c.owners[0].clone()),
        |c| c.owners[0].source = address("Other.java", Some((0, 40))),
        |c| c.provider_revision = 0,
        |c| c.unit = "invalid".into(),
        |c| c.source = address("Other.java", None),
        |c| {
            c.source =
                SourceAddress::parse("rift://source?namespace=pypi&package=demo&path=Client.java")
                    .expect("different source namespace");
        },
        |c| c.declarations[0].unit = "invalid".into(),
        |c| c.owners[0].source = address("Client.java", None),
        |c| c.declarations[0].target.candidate.binding = SymbolBinding::default(),
    ];
    for change in changes {
        let mut invalid = original.clone();
        change(&mut invalid);
        assert!(CompilerPublication::new(invalid).is_err());
    }
    let inventory = inventory();
    let batch = batch(&inventory);
    let publication = CompilerPublication::new(original).expect("publication");
    let other =
        SourceUnitId::parse("rift://source?namespace=local&path=Parser.kt").expect("other unit");
    let mut input = CollectionInput::new(&inventory, &other).expect("input");
    assert!(
        publication
            .publish(&mut input, Category::Calls, &batch)
            .is_err()
    );
}

#[test]
fn publication_refuses_invalid_candidate_source_evidence() {
    let inventory = inventory();
    let mut compilation = compilation("first");
    compilation.declarations[0].target.scope = Some(address("Parser.kt", None));
    let unit = SourceUnitId::parse(&compilation.unit).expect("unit");
    let publication = CompilerPublication::new(compilation).expect("compilation");
    let mut input = CollectionInput::new(&inventory, &unit).expect("input");
    assert!(
        publication
            .publish(&mut input, Category::Calls, &batch(&inventory))
            .is_err()
    );
}

#[test]
fn same_address_module_candidates_keep_exact_physical_selection() {
    let inventory = inventory();
    for module in ["first", "second"] {
        let compilation = compilation(module);
        let unit = SourceUnitId::parse(&compilation.unit).expect("unit");
        let expected = compilation.declarations[0].target.clone();
        let publication = CompilerPublication::new(compilation).expect("publication");
        let batch = batch(&inventory);
        let mut input = CollectionInput::new(&inventory, &unit).expect("input");
        let physical = publication
            .publish(&mut input, Category::Calls, &batch)
            .expect("physical selection");
        let row = &physical.occurrences[0];
        assert_eq!(row.target, expected);
        assert_eq!(row.kinds, [EdgeKind::Calls]);
        assert_eq!(
            row.owner.as_ref().expect("owning contribution").member,
            "run"
        );
        assert_eq!(row.source, address("Client.java", Some((5, 9))));
        assert_eq!(row.provider_revision, 3);
        assert_eq!(input.dependencies().len(), 1);
    }
}

#[test]
fn compilation_preserves_selected_package_and_release_state() {
    let mut selected = compilation("first");
    selected.unit = "rift://source?namespace=maven&package=com.acme:demo&path=Client.java".into();
    selected.source = SourceAddress::parse(
        "rift://source?namespace=maven&package=com.acme:demo&revision=1.0.0&path=Client.java",
    )
    .expect("selected release");
    selected.owners[0].source = selected
        .source
        .with_range(rift_protocol::read::TextRange { start: 0, end: 40 })
        .expect("release contribution");
    assert!(CompilerPublication::new(selected.clone()).is_ok());
    selected.source = SourceAddress::parse(
        "rift://source?namespace=maven&package=com.acme:other&revision=1.0.0&path=Client.java",
    )
    .expect("another package at the same path");
    assert!(CompilerPublication::new(selected).is_err());
}
