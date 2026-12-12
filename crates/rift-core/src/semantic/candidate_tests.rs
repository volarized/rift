use super::*;
use rift_protocol::{identity::SourceAddress, symbol_read::SymbolBinding};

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
        SourceUnitId::parse("rift://source/project/lib.rs").expect("unit"),
        SourceRange::new(0, 12).expect("range"),
    ))
}
#[test]
fn candidate_source_metadata_validates_coordinates_and_retains_full_binding() {
    let address =
        SourceAddress::parse("rift://source?namespace=local&path=lib.rs#0-12").expect("address");
    let binding = SymbolBinding::new(std::collections::BTreeMap::from([
        ("module".into(), "reader".into()),
        ("graph".into(), "one".into()),
    ]))
    .expect("binding");
    let contribution = builder()
        .source_address(address.clone())
        .candidate_binding(binding.clone())
        .build()
        .expect("admitted contribution");
    assert_eq!(contribution.source_address(), Some(&address));
    assert_eq!(contribution.candidate_binding(), Some(&binding));
    let retained = get_size2::GetSize::get_heap_size(&contribution);
    assert!(retained > get_size2::GetSize::get_heap_size(&builder().build().expect("baseline")));
    let copied = contribution.clone();
    assert_eq!(copied, contribution);
    assert_eq!(copied.source_address(), Some(&address));
    for address in [
        "rift://source?namespace=local&path=other.rs#0-12",
        "rift://source?namespace=local&path=lib.rs#0-13",
        "rift://source?namespace=local&key=other",
    ] {
        assert!(
            builder()
                .source_address(SourceAddress::parse(address).expect("address"))
                .build()
                .is_err(),
            "{address}"
        );
    }
    assert!(
        builder()
            .candidate_binding(SymbolBinding::default())
            .build()
            .expect("empty binding")
            .candidate_binding()
            .is_none()
    );
}
