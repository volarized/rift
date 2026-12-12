use super::*;
use crate::identity::{Registry, SourceAddress, SourceDigest};
use crate::index::{PackageArtifact, WheelTag};
use crate::symbol_read::SymbolUnavailableReason;

fn owner(registry: &str) -> ContextOwner {
    ContextOwner::Package {
        manager: "pypi".into(),
        registry: Registry::parse(registry).expect("registry"),
        name: "beacon-tools".into(),
    }
}

fn digest(character: char) -> SourceDigest {
    SourceDigest::parse(&character.to_string().repeat(64)).expect("complete digest")
}

fn inputs(path: &str, content: Option<char>) -> ResolverInputs {
    ResolverInputs::new(vec![ResolverInput {
        source: SourceAddress::parse(&format!("rift://source?namespace=local&path={path}"))
            .expect("input address"),
        digest: content.map(digest),
    }])
    .expect("observed inputs")
}

fn release(owner: ContextOwner, version: &str) -> SelectedRelease {
    SelectedRelease::new(owner, version.into(), None, ResolverInputs::default())
        .expect("collected release")
}

fn evidence(corpus: &str) -> PublicationEvidence {
    PublicationEvidence::new("analyzer-v1", corpus).expect("covering evidence")
}

#[test]
fn registry_pins_limit_only_their_namespace_and_preserve_catalog_defaults() {
    let primary = owner("pypi.org");
    let mirror = owner("mirror.example/simple");
    let context = GlobalContext::new(vec![ContextPin::new(primary.clone(), None).expect("pin")])
        .expect("context");
    assert!(context.includes(&primary));
    assert!(!context.includes(&mirror));
    assert!(context.includes(&ContextOwner::Runtime {
        runtime: "cpython".into()
    }));
    assert!(context.includes(&ContextOwner::Package {
        manager: "cargo".into(),
        registry: Registry::parse("crates.io").expect("registry"),
        name: "beacon".into()
    }));
    let catalog = [
        release(primary.clone(), "1.0.0"),
        release(primary.clone(), "2.0.0"),
        release(mirror.clone(), "3.0.0"),
    ];
    let selected = context
        .select(&primary, None, Some("2.0.0"), &catalog, &[])
        .expect("catalog default");
    assert_eq!(selected, [&catalog[1]]);
    assert_eq!(
        context
            .select(&mirror, Some("3.0.0"), None, &catalog, &[])
            .expect("exact mirror endpoint"),
        [&catalog[2]]
    );
    assert_eq!(
        context.select(&primary, None, None, &catalog, &[]),
        Err(SelectionUnavailable::Unavailable)
    );
    assert_eq!(
        context.select(&primary, Some("4.0.0"), None, &catalog, &[]),
        Err(SelectionUnavailable::Unavailable)
    );
}

#[test]
fn pins_conflict_before_catalog_selection_and_top_level_revision_requires_one_owner() {
    let package = owner("pypi.org");
    let pin = || ContextPin::new(package.clone(), Some("1.0.0".into())).expect("pin");
    let context = GlobalContext::new(vec![pin(), pin()]).expect("identical pins merge");
    let catalog = [
        release(package.clone(), "1.0.0"),
        release(package.clone(), "2.0.0"),
    ];
    assert_eq!(
        context.select(&package, Some("2.0.0"), None, &catalog, &[]),
        Err(SelectionUnavailable::Conflicting)
    );
    assert!(
        GlobalContext::new(vec![
            pin(),
            ContextPin::new(package.clone(), None).expect("unversioned pin")
        ])
        .is_err()
    );
    assert_eq!(
        context.accept_starting(&[], Some("1.0.0")),
        Err(SelectionUnavailable::Ambiguous)
    );
    assert_eq!(
        context.accept_starting(&[package.clone(), owner("mirror.example")], Some("1.0.0")),
        Err(SelectionUnavailable::Ambiguous)
    );
    assert_eq!(
        context.accept_starting(&[package.clone(), package.clone()], Some("1.0.0")),
        Ok(())
    );
    assert_eq!(context.accept_starting(&[], None), Ok(()));
    for (failure, reason) in [
        (
            SelectionUnavailable::Ambiguous,
            SymbolUnavailableReason::InsufficientCoverage,
        ),
        (
            SelectionUnavailable::Conflicting,
            SymbolUnavailableReason::ViewContext,
        ),
        (
            SelectionUnavailable::Unavailable,
            SymbolUnavailableReason::ExactRelease,
        ),
        (
            SelectionUnavailable::Stale,
            SymbolUnavailableReason::ViewContext,
        ),
        (
            SelectionUnavailable::InsufficientCoverage,
            SymbolUnavailableReason::InsufficientCoverage,
        ),
        (
            SelectionUnavailable::Bound,
            SymbolUnavailableReason::InsufficientCoverage,
        ),
    ] {
        assert_eq!(failure.reason(), reason);
    }
}

#[test]
fn importer_bindings_can_select_two_versions_but_owner_pins_still_apply() {
    let dependency = owner("pypi.org");
    let context = GlobalContext::default();
    let catalog = [
        release(dependency.clone(), "1.0.0"),
        release(dependency.clone(), "2.0.0"),
    ];
    let first = context
        .select(&dependency, Some("1.0.0"), None, &catalog, &[])
        .expect("first importer");
    let second = context
        .select(&dependency, Some("2.0.0"), None, &catalog, &[])
        .expect("second importer");
    let mut publications = ReadPublications::default();
    for selected in first.into_iter().chain(second) {
        assert_eq!(
            publications.admit(selected, Some(&evidence("corpus-v1"))),
            Ok(())
        );
    }
    let pinned = GlobalContext::new(vec![
        ContextPin::new(dependency.clone(), Some("1.0.0".into())).expect("pin"),
    ])
    .expect("context");
    assert_eq!(
        pinned.select(&dependency, Some("2.0.0"), None, &catalog, &[]),
        Err(SelectionUnavailable::Conflicting)
    );
}

#[test]
fn discovery_keeps_compatible_artifacts_and_exact_addresses_select_the_artifact() {
    let tags = WheelTag::parse("py3-none-any").expect("wheel tags");
    let native = WheelTag::parse("cp314-cp314-manylinux_x86_64").expect("native tags");
    let artifact = |filename, tags: &[WheelTag], byte| {
        PackageArtifact::new(filename, digest(byte), tags).expect("artifact")
    };
    let wheel = artifact("beacon_tools-1.0.0-py3-none-any.whl", &tags, 'a');
    let native_wheel = artifact(
        "beacon_tools-1.0.0-cp314-cp314-manylinux_x86_64.whl",
        &native,
        'b',
    );
    assert!(!wheel.applicable(&[]));
    let source = artifact("beacon_tools-1.0.0.tar.gz", &[], 'c');
    let package = owner("pypi.org");
    let catalog = [wheel.clone(), native_wheel, source].map(|artifact| {
        SelectedRelease::new(
            package.clone(),
            "1.0.0".into(),
            Some(artifact),
            ResolverInputs::default(),
        )
        .expect("selected artifact")
    });
    let selected = GlobalContext::default()
        .select(&package, None, Some("1.0.0"), &catalog, &tags)
        .expect("applicable artifacts");
    assert_eq!(selected, [&catalog[0], &catalog[2]]);
    let address = SourceAddress::parse("rift://source?namespace=pypi&registry=pypi.org&package=beacon-tools&revision=1.0.0&artifact=beacon_tools-1.0.0-py3-none-any.whl&path=beacon.py").expect("exact artifact");
    assert_eq!(catalog[0].accept_source(&address), Ok(()));
    assert_eq!(
        GlobalContext::default().select_exact(&address, &catalog, &[]),
        Err(SelectionUnavailable::InsufficientCoverage)
    );
    assert_eq!(
        GlobalContext::default().select_exact(&address, &catalog, &native),
        Err(SelectionUnavailable::Unavailable)
    );
    let source_address = SourceAddress::parse("rift://source?namespace=pypi&registry=pypi.org&package=beacon-tools&revision=1.0.0&artifact=beacon_tools-1.0.0.tar.gz&path=beacon.py").expect("source artifact");
    assert_eq!(
        GlobalContext::default().select_exact(&source_address, &catalog, &[]),
        Ok(&catalog[2])
    );

    assert_eq!(
        GlobalContext::default().select_exact(&address, &catalog, &tags),
        Ok(&catalog[0])
    );
    assert_eq!(
        GlobalContext::default().select_exact(
            &address,
            &[catalog[0].clone(), catalog[0].clone()],
            &tags
        ),
        Ok(&catalog[0])
    );
    assert_eq!(
        GlobalContext::default().select_exact(&address, &catalog[2..], &tags),
        Err(SelectionUnavailable::Unavailable)
    );
    assert_eq!(
        catalog[2].accept_source(&address),
        Err(SelectionUnavailable::Conflicting)
    );
    assert_eq!(
        owner("mirror.example").accept_source(&address),
        Err(SelectionUnavailable::Conflicting)
    );
}

#[test]
fn local_context_checks_every_explicit_selector_without_reading_bytes() {
    let commit = "a".repeat(40);
    let selected = SourceAddress::parse(&format!("rift://source?namespace=local&project=api&worktree=main&submodule=vendor/core&revision={commit}&profile=server&path=lib.rs")).expect("resolved local address");
    let context = LocalContext::capture(selected.clone(), inputs("Cargo.lock", Some('a')))
        .expect("local context");
    assert_eq!(context.source(), &selected);
    assert_eq!(context.inputs(), &inputs("Cargo.lock", Some('a')));
    assert_eq!(
        context.accept_source(
            &SourceAddress::parse("rift://source?namespace=local&path=other.rs")
                .expect("implicit selectors")
        ),
        Ok(())
    );
    for selectors in [
        "project=other",
        "worktree=other",
        "submodule=other",
        "profile=other",
        "cached=true",
        "revision=HEAD",
    ] {
        let address = SourceAddress::parse(&format!(
            "rift://source?namespace=local&{selectors}&path=other.rs"
        ))
        .expect("explicit selector");
        assert_eq!(
            context.accept_source(&address),
            Err(SelectionUnavailable::Conflicting)
        );
    }
    assert!(
        LocalContext::capture(
            SourceAddress::parse("rift://source?namespace=local&path=lib.rs")
                .expect("unresolved source"),
            ResolverInputs::default()
        )
        .is_err()
    );
    assert!(
        LocalContext::capture(
            SourceAddress::parse(
                "rift://source?namespace=local&project=api&worktree=main&revision=HEAD&path=lib.rs"
            )
            .expect("reference"),
            ResolverInputs::default()
        )
        .is_err()
    );
}

#[test]
fn changed_missing_inputs_invalidate_failed_and_resolved_occurrences() {
    let absent = inputs("missing.ts", None);
    let present = inputs("missing.ts", Some('a'));
    assert_eq!(absent.changes(&present).len(), 1);
    assert!(absent.invalidates(&present, Some(&absent)));
    assert!(absent.invalidates(&present, None));
    assert!(!absent.invalidates(&absent, None));
    let unrelated = inputs("unrelated.ts", None);
    assert!(absent.invalidates(&present, Some(&unrelated)));
    let with_unrelated = |observed: &ResolverInputs| {
        ResolverInputs::new(
            observed
                .inputs()
                .chain(unrelated.inputs())
                .cloned()
                .collect(),
        )
        .expect("complete occurrence inputs")
    };
    assert!(!with_unrelated(&absent).invalidates(&with_unrelated(&present), Some(&unrelated)));
    let first = inputs("glob.ts", Some('a'));
    let next = inputs("glob.ts", Some('b'));
    assert!(first.invalidates(&next, Some(&first)));
    let mut inconsistent = Vec::<ResolverInput>::from(first.clone());
    inconsistent.extend(Vec::<ResolverInput>::from(next));
    assert_eq!(
        ResolverInputs::new(inconsistent),
        Err(SelectionUnavailable::Stale)
    );
    let encoded = serde_json::to_value(&absent).expect("resolver observations");
    assert_eq!(
        serde_json::from_value::<ResolverInputs>(encoded).expect("observed absence round trip"),
        absent
    );
    assert!(
        serde_json::from_value::<ResolverInputs>(
            serde_json::json!([{"source":"rift://source?namespace=local&path=x","digest":"bad"}])
        )
        .is_err()
    );
}

#[test]
fn publication_changes_and_missing_evidence_refuse_results_including_misses() {
    let selected = release(owner("pypi.org"), "1.0.0");
    let mut read = ReadPublications::default();
    assert_eq!(read.admit(&selected, Some(&evidence("corpus-v1"))), Ok(()));
    // Retrieval, locator, adjacency, source and position misses use the same admission.
    for _ in ["retrieval", "locator", "adjacency", "source", "position"] {
        assert_eq!(read.admit(&selected, Some(&evidence("corpus-v1"))), Ok(()));
    }
    assert_eq!(
        read.admit(&selected, Some(&evidence("corpus-v2"))),
        Err(SelectionUnavailable::Stale)
    );
    assert_eq!(
        read.admit(&selected, None),
        Err(SelectionUnavailable::InsufficientCoverage)
    );
    let changed = SelectedRelease::new(
        selected.owner().clone(),
        selected.revision().into(),
        None,
        inputs("lock", Some('b')),
    )
    .expect("changed resolver inputs");
    assert_eq!(
        read.admit(&changed, Some(&evidence("corpus-v1"))),
        Err(SelectionUnavailable::Stale)
    );
    let mut missing = ReadPublications::default();
    assert_eq!(missing.admit(&selected, None), Ok(()));
    assert_eq!(
        missing.admit(&selected, None),
        Err(SelectionUnavailable::InsufficientCoverage)
    );
    assert!(PublicationEvidence::new("", "corpus").is_err());
    assert!(PublicationEvidence::new("analyzer", "bad\n").is_err());
    assert!(
        serde_json::from_value::<PublicationEvidence>(
            serde_json::json!({"analyzer_revision":"a","corpus_revision":""})
        )
        .is_err()
    );
    let mut agreement = PublicationAgreement::default();
    assert!(agreement.evidence().is_none());
    assert_eq!(agreement.observe(Some(&evidence("v1"))), Ok(()));
    assert_eq!(agreement.observe(Some(&evidence("v1"))), Ok(()));
    assert_eq!(
        agreement.observe(Some(&evidence("v2"))),
        Err(SelectionUnavailable::Stale)
    );
    assert_eq!(
        agreement.observe(None),
        Err(SelectionUnavailable::InsufficientCoverage)
    );
    let mut missing = PublicationAgreement::default();
    missing.observe(None).expect("single operation");
    assert_eq!(
        missing.observe(Some(&evidence("v1"))),
        Err(SelectionUnavailable::InsufficientCoverage)
    );
}

#[test]
fn repository_endpoints_require_full_commits_and_keep_cross_owner_states_separate() {
    let repository = ContextOwner::Repository {
        host: "github.com".into(),
        repository: "volarized/rift".into(),
    };
    assert!(
        SelectedRelease::new(
            repository.clone(),
            "main".into(),
            None,
            ResolverInputs::default()
        )
        .is_err()
    );
    let commit = "a".repeat(40);
    let selected = release(repository, &commit);
    let address = SourceAddress::parse(&format!("rift://source?namespace=git&host=github.com&repository=volarized/rift&revision={commit}&path=lib.rs")).expect("collected commit");
    assert_eq!(selected.accept_source(&address), Ok(()));
    let runtime = ContextOwner::Runtime {
        runtime: "cpython".into(),
    };
    let runtime = release(runtime, "3.14.0");
    let address = SourceAddress::parse(
        "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&key=builtins.len",
    )
    .expect("fileless runtime source");
    assert_eq!(runtime.accept_source(&address), Ok(()));
    assert_eq!(
        selected.accept_source(&address),
        Err(SelectionUnavailable::Conflicting)
    );
    let mut read = ReadPublications::default();
    read.admit(&selected, Some(&evidence("git-corpus")))
        .expect("repository publication");
    read.admit(&runtime, Some(&evidence("runtime-corpus")))
        .expect("separate owner publication");
}

#[test]
fn selection_and_observation_bounds_refuse_before_retention() {
    let package = owner("pypi.org");
    let pin = ContextPin::new(package.clone(), None).expect("pin");
    assert!(GlobalContext::new(vec![pin.clone(); CONTEXT_SELECTIONS_MAX]).is_ok());
    assert!(matches!(
        GlobalContext::new(vec![pin; CONTEXT_SELECTIONS_MAX + 1]),
        Err(SelectionUnavailable::Bound)
    ));
    let input = inputs("Cargo.lock", None)
        .inputs()
        .next()
        .expect("missing input")
        .clone();
    assert!(ResolverInputs::new(vec![input.clone(); CONTEXT_SELECTIONS_MAX]).is_ok());
    assert_eq!(
        ResolverInputs::new(vec![input; CONTEXT_SELECTIONS_MAX + 1]),
        Err(SelectionUnavailable::Bound)
    );
    let context = GlobalContext::default();
    assert_eq!(
        context.accept_starting(&vec![package.clone(); CONTEXT_SELECTIONS_MAX + 1], None),
        Err(SelectionUnavailable::Bound)
    );
    let catalog = vec![release(package.clone(), "1.0.0"); CONTEXT_SELECTIONS_MAX + 1];
    assert_eq!(
        context.select(&package, None, Some("1.0.0"), &catalog, &[]),
        Err(SelectionUnavailable::Bound)
    );
    assert!(
        ContextPin::new(
            ContextOwner::Repository {
                host: "bad/host".into(),
                repository: "repo".into()
            },
            None
        )
        .is_err()
    );
    assert!(ContextPin::new(package, Some(String::new())).is_err());
}

#[test]
fn changing_bytes_under_one_artifact_filename_refuses_publication_agreement() {
    let selected = |byte| {
        SelectedRelease::new(
            owner("pypi.org"),
            "1.0.0".into(),
            Some(
                PackageArtifact::new("beacon_tools-1.0.0.tar.gz", digest(byte), &[])
                    .expect("artifact"),
            ),
            ResolverInputs::default(),
        )
        .expect("release")
    };
    let source = SourceAddress::parse("rift://source?namespace=pypi&registry=pypi.org&package=beacon-tools&revision=1.0.0&artifact=beacon_tools-1.0.0.tar.gz&path=beacon.py").expect("artifact source");
    assert_eq!(
        GlobalContext::default().select_exact(&source, &[selected('a'), selected('b')], &[]),
        Err(SelectionUnavailable::Ambiguous)
    );
    let mut read = ReadPublications::default();
    read.admit(&selected('a'), Some(&evidence("v1")))
        .expect("first artifact");
    assert_eq!(
        read.admit(&selected('b'), Some(&evidence("v1"))),
        Err(SelectionUnavailable::Stale)
    );
}
