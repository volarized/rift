use super::*;
use rift_protocol::symbol_read::SymbolBinding;

fn builder() -> ContributionBuilder {
    Contribution::builder(
        ContributionKey::new(
            ProviderId::new("candidate.tests").expect("provider"),
            ProviderRevision::new(1).expect("revision"),
            ProviderSymbolId::new("open").expect("member"),
        ),
        SourceApplicability::Independent,
        PortableSymbolFacts::new(
            Language {
                name: "rust".into(),
                dialect: None,
            },
            "open",
            "open",
            rift_protocol::read::ExactKind("function".into()),
        ),
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("origin"),
    )
    .source(DeclarationBinding::new(
        SourceUnitId::parse("rift://source?namespace=local&path=lib.rs").expect("unit"),
        SourceRange::new(0, 12).expect("range"),
    ))
}
#[test]
fn candidate_binding_is_retained_and_an_empty_one_is_absent() {
    let binding = SymbolBinding::new(std::collections::BTreeMap::from([
        ("module".into(), "reader".into()),
        ("graph".into(), "one".into()),
    ]))
    .expect("binding");
    let contribution = builder()
        .candidate_binding(binding.clone())
        .build()
        .expect("admitted contribution");
    assert_eq!(contribution.candidate_binding(), Some(&binding));
    let retained = get_size2::GetSize::get_heap_size(&contribution);
    assert!(retained > get_size2::GetSize::get_heap_size(&builder().build().expect("baseline")));
    let copied = contribution.clone();
    assert_eq!(copied, contribution);
    assert!(
        builder()
            .candidate_binding(SymbolBinding::default())
            .build()
            .expect("empty binding")
            .candidate_binding()
            .is_none()
    );
}
