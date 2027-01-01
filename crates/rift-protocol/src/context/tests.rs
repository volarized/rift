use super::*;
use crate::file_identity::{FileIdentity, GitBlobId};
use crate::identity::{Registry, SourceAddress};
use crate::index::{PackageArtifact, WheelTag};
use crate::symbol_read::SymbolUnavailableReason;

fn owner(registry: &str) -> ContextOwner {
    ContextOwner::Package {
        manager: "pypi".into(),
        registry: Registry::parse(registry).expect("registry"),
        name: "beacon-tools".into(),
    }
}

fn inputs(path: &str, blob: Option<u8>) -> ResolverInputs {
    ResolverInputs::new(vec![ResolverInput {
        source: SourceAddress::parse(&format!("rift://source?namespace=local&path={path}"))
            .expect("input address"),
        identity: blob.map(|byte| FileIdentity::Blob {
            id: GitBlobId::from_bytes([byte; 20]),
            length: 1,
        }),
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
        Err(SelectionUnavailable::NoResultsFound)
    );
    assert_eq!(
        context.accept_starting(&[package.clone(), owner("mirror.example")], Some("1.0.0")),
        Err(SelectionUnavailable::NoResultsFound)
    );
    assert_eq!(
        context.accept_starting(&[package.clone(), package.clone()], Some("1.0.0")),
        Ok(())
    );
    assert_eq!(context.accept_starting(&[], None), Ok(()));
    for (failure, reason) in [
        (
            SelectionUnavailable::NoResultsFound,
            SymbolUnavailableReason::NoResultsFound,
        ),
        (
            SelectionUnavailable::Conflicting,
            SymbolUnavailableReason::Selection,
        ),
        (
            SelectionUnavailable::Unavailable,
            SymbolUnavailableReason::ExactRelease,
        ),
        (
            SelectionUnavailable::Stale,
            SymbolUnavailableReason::ReadFailed,
        ),
        (
            SelectionUnavailable::NoResultsFound,
            SymbolUnavailableReason::NoResultsFound,
        ),
        (
            SelectionUnavailable::Bound,
            SymbolUnavailableReason::ResultBound,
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
        assert_eq!(publications.admit(selected, &evidence("corpus-v1")), Ok(()));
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
    let artifact =
        |filename, tags: &[WheelTag]| PackageArtifact::new(filename, tags).expect("artifact");
    let wheel = artifact("beacon_tools-1.0.0-py3-none-any.whl", &tags);
    let native_wheel = artifact(
        "beacon_tools-1.0.0-cp314-cp314-manylinux_x86_64.whl",
        &native,
    );
    assert!(!wheel.applicable(&[]));
    let source = artifact("beacon_tools-1.0.0.tar.gz", &[]);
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
        Err(SelectionUnavailable::NoResultsFound)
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
    let context = LocalContext::capture(selected.clone(), inputs("Cargo.lock", Some(1)))
        .expect("local context");
    assert_eq!(context.source(), &selected);
    assert_eq!(context.inputs(), &inputs("Cargo.lock", Some(1)));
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
    let present = inputs("missing.ts", Some(1));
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
    let first = inputs("glob.ts", Some(1));
    let next = inputs("glob.ts", Some(2));
    assert!(first.invalidates(&next, Some(&first)));
    let mut inconsistent = Vec::<ResolverInput>::from(first.clone());
    inconsistent.extend(Vec::<ResolverInput>::from(next));
    assert_eq!(
        ResolverInputs::new(inconsistent),
        Err(SelectionUnavailable::Stale)
    );
    assert!(absent.inputs().all(|input| input.identity.is_none()));
}

#[test]
fn publication_changes_and_missing_evidence_refuse_results_including_misses() {
    let selected = release(owner("pypi.org"), "1.0.0");
    let mut read = ReadPublications::default();
    assert_eq!(read.admit(&selected, &evidence("corpus-v1")), Ok(()));
    // Retrieval, locator, adjacency, source and position misses use the same admission.
    for _ in ["retrieval", "locator", "adjacency", "source", "position"] {
        assert_eq!(read.admit(&selected, &evidence("corpus-v1")), Ok(()));
    }
    assert_eq!(
        read.admit(&selected, &evidence("corpus-v2")),
        Err(SelectionUnavailable::Stale)
    );
    let changed = SelectedRelease::new(
        selected.owner().clone(),
        selected.revision().into(),
        None,
        inputs("lock", Some(2)),
    )
    .expect("changed resolver inputs");
    assert_eq!(
        read.admit(&changed, &evidence("corpus-v1")),
        Err(SelectionUnavailable::Stale)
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
    assert_eq!(agreement.observe(&evidence("v1")), Ok(()));
    assert_eq!(agreement.observe(&evidence("v1")), Ok(()));
    assert_eq!(
        agreement.observe(&evidence("v2")),
        Err(SelectionUnavailable::Stale)
    );
    let mut joined = PublicationAgreement::default();
    assert_eq!(joined.join(&PublicationAgreement::Unread), Ok(()));
    assert_eq!(joined.join(&agreement), Ok(()));
    assert_eq!(joined.evidence(), Some(&evidence("v1")));
    assert!(
        serde_json::from_value::<PublicationAgreement>(
            serde_json::json!({"state":"read","evidence":null})
        )
        .is_err()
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
    read.admit(&selected, &evidence("git-corpus"))
        .expect("repository publication");
    read.admit(&runtime, &evidence("runtime-corpus"))
        .expect("separate owner publication");
}

#[test]
fn request_pin_and_owner_bounds_refuse_before_retention() {
    let package = owner("pypi.org");
    let pin = ContextPin::new(package.clone(), None).expect("pin");
    assert!(GlobalContext::new(vec![pin.clone(); CONTEXT_SELECTIONS_MAX]).is_ok());
    assert!(matches!(
        GlobalContext::new(vec![pin; CONTEXT_SELECTIONS_MAX + 1]),
        Err(SelectionUnavailable::Bound)
    ));
    let context = GlobalContext::default();
    assert_eq!(
        context.accept_starting(&vec![package.clone(); CONTEXT_SELECTIONS_MAX + 1], None),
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
fn artifact_filenames_select_independent_publications() {
    let selected = |filename| {
        SelectedRelease::new(
            owner("pypi.org"),
            "1.0.0".into(),
            Some(PackageArtifact::new(filename, &[]).expect("artifact")),
            ResolverInputs::default(),
        )
        .expect("release")
    };
    let first = selected("beacon_tools-1.0.0.tar.gz");
    let second = selected("beacon_tools-1.0.0.zip");
    let source = SourceAddress::parse("rift://source?namespace=pypi&registry=pypi.org&package=beacon-tools&revision=1.0.0&artifact=beacon_tools-1.0.0.tar.gz&path=beacon.py").expect("artifact source");
    let catalog = [first.clone(), second.clone()];
    assert_eq!(
        GlobalContext::default().select_exact(&source, &catalog, &[]),
        Ok(&catalog[0])
    );
    let mut read = ReadPublications::default();
    read.admit(&first, &evidence("v1")).expect("first artifact");
    read.admit(&second, &evidence("v1"))
        .expect("second artifact");
    assert_eq!(
        read.admit(&first, &evidence("v2")),
        Err(SelectionUnavailable::Stale)
    );
}

mod read_context {
    use rift_error::errors;

    use super::{CONTEXT_BYTES_MAX, MAIN_WORKTREE_NOTE, PackageUrl, ReadContext, Worktree};

    fn parsed(value: &str) -> ReadContext {
        ReadContext::parse(value).unwrap_or_else(|error| panic!("{value}: {error}"))
    }

    fn refused(value: &str) -> rift_error::RiftError {
        ReadContext::parse(value).expect_err(value)
    }

    /// Every example row of the context table, the Git table and the branch table.
    const EXAMPLES: [&str; 19] = [
        "",
        "worktree=/work/example-project/.claude/worktrees/agent-a/src",
        "worktree=agent-a",
        "revision=main",
        "worktree=agent-a&revision=HEAD~1",
        "staged=true",
        "package=pkg:cargo/serde@1.0.228",
        "profile=docs",
        "project=docs-site&profile=docs",
        "worktree=.&staged=true",
        "worktree=.&revision=HEAD",
        "worktree=.",
        "revision=origin/main",
        "revision=v0.0.126",
        "revision=5b0e1c7d",
        "revision=main~3",
        "revision=HEAD^2",
        "revision=feat%2312",
        "worktree=codex-1",
    ];

    #[test]
    fn every_example_parses() {
        for example in EXAMPLES {
            parsed(example);
        }
        assert_eq!(parsed(""), ReadContext::default());
        let path = parsed("worktree=/work/example-project/.claude/worktrees/agent-a/src");
        assert_eq!(
            path.worktree(),
            &Worktree::Path("/work/example-project/.claude/worktrees/agent-a/src".into())
        );
        let head = parsed("worktree=agent-a&revision=HEAD~1");
        assert_eq!(head.worktree(), &Worktree::Name("agent-a".into()));
        assert_eq!(head.revision(), Some("HEAD~1"));
        assert_eq!(parsed("worktree=.").worktree(), &Worktree::Main);
        assert_eq!(parsed("worktree=."), parsed(""));
        assert_eq!(parsed("revision=main"), parsed("worktree=.&revision=main"));
        assert!(parsed("worktree=.&staged=true").staged());
        assert!(!parsed("staged=false").staged());
        assert_eq!(parsed("profile=docs").profile(), Some("docs"));
        let registered = parsed("project=docs-site&profile=docs");
        assert_eq!(registered.project(), Some("docs-site"));
        assert_eq!(registered.profile(), Some("docs"));
        assert_eq!(parsed("project=local"), parsed(""));
        let package = parsed("package=pkg:cargo/serde@1.0.228");
        let package = package.package().expect("package");
        assert_eq!(
            (package.manager(), package.name(), package.version()),
            ("cargo", "serde", "1.0.228")
        );
    }

    #[test]
    fn values_are_percent_decoded() {
        assert_eq!(parsed("revision=feat%2312").revision(), Some("feat#12"));
        assert_eq!(parsed("revision=a%26b%3Dc%25d").revision(), Some("a&b=c%d"));
        let scoped = parsed("package=pkg:npm/%40scope/name@2.0.0");
        let scoped: &PackageUrl = scoped.package().expect("package");
        assert_eq!((scoped.manager(), scoped.name()), ("npm", "@scope/name"));
    }

    #[test]
    fn worktree_paths_are_kept_for_resolution_against_the_worktree_list() {
        for path in [
            "/work/example-project",
            "/work/example-project/.claude/worktrees/agent-a/src/lib.rs",
            "./src/lib.rs",
            "../agent-a",
            "src/lib.rs",
            "..",
        ] {
            let context = parsed(&format!("worktree={path}"));
            assert_eq!(context.worktree(), &Worktree::Path(path.to_owned()));
            assert_eq!(parsed(&context.value()), context);
        }
    }

    #[test]
    fn display_spells_the_default_worktree_and_the_note() {
        let cases = [
            ("", "worktree=. (main worktree)"),
            ("worktree=.", "worktree=. (main worktree)"),
            ("revision=main", "worktree=.&revision=main (main worktree)"),
            (
                "package=pkg:cargo/serde@1.0.228",
                "worktree=.&package=pkg:cargo/serde@1.0.228 (main worktree)",
            ),
            ("worktree=agent-a", "worktree=agent-a"),
            (
                "worktree=agent-a&revision=HEAD~1",
                "worktree=agent-a&revision=HEAD~1",
            ),
            (
                "revision=feat%2312",
                "worktree=.&revision=feat%2312 (main worktree)",
            ),
            (
                "staged=true&worktree=.",
                "worktree=.&staged=true (main worktree)",
            ),
            ("staged=false", "worktree=. (main worktree)"),
            ("profile=docs", "worktree=.&profile=docs (main worktree)"),
            (
                "profile=docs&project=docs-site",
                "worktree=.&project=docs-site&profile=docs (main worktree)",
            ),
            (
                "project=docs-site&worktree=agent-a&revision=main",
                "worktree=agent-a&revision=main&project=docs-site",
            ),
            ("project=local", "worktree=. (main worktree)"),
        ];
        for (value, written) in cases {
            assert_eq!(parsed(value).to_string(), written, "{value}");
        }
        assert_eq!(parsed("revision=main").value(), "worktree=.&revision=main");
    }

    /// A context line of a read in a registered project parses back to the same project,
    /// and the backend of that project reads it without the project and the profile.
    #[test]
    fn a_project_context_line_reads_the_same_project() {
        let context = parsed("worktree=agent-a&project=docs-site&profile=docs");
        let line = format!("context: {context}");
        assert_eq!(
            line,
            "context: worktree=agent-a&project=docs-site&profile=docs"
        );
        assert_eq!(parsed(&line), context);
        assert_eq!(
            context.clone().without_project().value(),
            "worktree=agent-a&profile=docs"
        );
        let served = context.without_owner();
        assert_eq!(served.value(), "worktree=agent-a");
        assert_eq!(
            served
                .with_project(Some("docs-site"))
                .with_profile(Some("docs"))
                .value(),
            "worktree=agent-a&project=docs-site&profile=docs"
        );
    }

    fn assert_round_trip(value: &str) {
        let context = parsed(value);
        let written = context.to_string();
        let again = parsed(&written);
        assert_eq!(again, context, "{value}");
        assert_eq!(again.to_string(), written, "{value}");
        assert_eq!(parsed(&context.value()), context, "{value}");
    }

    #[test]
    fn display_parses_back_to_the_same_value() {
        for example in EXAMPLES {
            assert_round_trip(example);
        }
    }

    #[test]
    fn spaces_in_values_survive_the_round_trip() {
        let trailing = parsed("worktree=agent-a%20");
        assert_eq!(trailing.worktree(), &Worktree::Name("agent-a ".into()));
        assert_eq!(trailing.to_string(), "worktree=agent-a%20");
        let noted = parsed("worktree=/work/example-project/a%20(main%20worktree)");
        assert_eq!(
            noted.worktree(),
            &Worktree::Path("/work/example-project/a (main worktree)".into())
        );
        assert_eq!(
            noted.to_string(),
            "worktree=/work/example-project/a%20(main%20worktree)"
        );
        for value in [
            "worktree=agent-a%20",
            "worktree=/work/example-project/a%20(main%20worktree)",
            "revision=%20main",
            "profile=docs&revision=a%20b",
        ] {
            assert_round_trip(value);
        }
    }

    #[test]
    fn the_length_bound_holds_for_the_written_line() {
        let written_extra = "worktree=.&".len() + 1 + MAIN_WORKTREE_NOTE.len();
        let longest = format!(
            "revision={}",
            "a".repeat(CONTEXT_BYTES_MAX - "revision=".len() - written_extra)
        );
        assert_eq!(parsed(&longest).to_string().len(), CONTEXT_BYTES_MAX);
        assert_round_trip(&longest);
        let cases = [
            format!("{longest}a"),
            format!(
                "revision={}",
                "a".repeat(CONTEXT_BYTES_MAX - "revision=".len())
            ),
            format!("revision={}", "a".repeat(CONTEXT_BYTES_MAX)),
            format!("revision={}a", "a ".repeat(CONTEXT_BYTES_MAX / 3)),
        ];
        for value in cases {
            let error = refused(&value);
            assert_eq!(error.slug(), errors::server::context_invalid::SLUG);
            assert_eq!(
                error.message(),
                "context is not key=value pairs joined by &: key context, violation length"
            );
        }
        let spaced_extra = "worktree=.&revision=".len() + 1 + MAIN_WORKTREE_NOTE.len();
        let spaced = format!(
            "revision=a{}",
            "%20a".repeat((CONTEXT_BYTES_MAX - spaced_extra - 1) / 4)
        );
        assert_round_trip(&spaced);
    }

    #[test]
    fn a_copied_context_line_parses() {
        let line = parsed("context: worktree=.&revision=main (main worktree)");
        assert_eq!(line, parsed("worktree=.&revision=main"));
        assert_eq!(parsed("worktree=. (main worktree)"), parsed("worktree=."));
        assert_eq!(
            parsed(&format!("revision=main {MAIN_WORKTREE_NOTE}")),
            parsed("revision=main")
        );
        assert_eq!(
            parsed("context: worktree=agent-a&revision=HEAD~1"),
            parsed("worktree=agent-a&revision=HEAD~1")
        );
    }

    #[test]
    fn spaces_beside_the_separators_are_left_out() {
        for spaced in [
            "worktree=. & revision=HEAD",
            " worktree = . &revision= HEAD ",
            "context: worktree=. & revision=HEAD (main worktree)",
        ] {
            assert_eq!(
                parsed(spaced),
                parsed("worktree=.&revision=HEAD"),
                "{spaced}"
            );
        }
        for named in ["revision=HEAD & worktree=agent-a", "worktree =agent-a"] {
            assert!(ReadContext::names_worktree(named), "{named}");
            assert!(!ReadContext::lacks_worktree(named), "{named}");
        }
        // A space of the value itself is written as `%20` and stays.
        let folder = parsed("worktree=/work/last%20 & revision=main");
        assert_eq!(folder.worktree(), &Worktree::Path("/work/last ".to_owned()));
        assert_round_trip("worktree=/work/last%20 & revision=main");
        assert_eq!(
            refused("worktree=. & rev=HEAD").message(),
            "context has no key rev; the keys are worktree, revision, staged, package, project, profile"
        );
    }

    /// Live files, staged files and a revision each worktree has for itself need a worktree;
    /// a branch, a tag, a commit id and a package mean the same in every one.
    #[test]
    fn a_written_context_lacks_a_worktree_when_each_one_reads_its_own() {
        for revision in [
            "HEAD",
            "HEAD~1",
            "HEAD^",
            "HEAD^2~3",
            "HEAD@{1}",
            "@",
            "@~2",
            "@{1}",
            "@{upstream}",
            "ORIG_HEAD",
            "MERGE_HEAD^",
            "refs/bisect/bad",
            "refs/worktree/kept~1",
            "refs/rewritten/onto",
            "bisect/bad",
            "worktree/kept~1",
            "rewritten/onto",
        ] {
            let context = format!("revision={revision}");
            assert!(ReadContext::lacks_worktree(&context), "{context}");
            for named in [
                format!("worktree=agent-a&{context}"),
                format!("{context}&worktree=."),
                format!("{context} {MAIN_WORKTREE_NOTE}"),
            ] {
                assert!(!ReadContext::lacks_worktree(&named), "{named}");
            }
        }
        for revision in [
            "main",
            "main~1",
            "main^2",
            "main@{1}",
            "origin/main",
            "origin/HEAD",
            "refs/heads/main",
            "refs/heads/worktree/kept",
            "refs/tags/v0.0.126",
            "v0.0.126",
            "RC1",
            "5b0e1c7d",
            "038ba410ffc77064f73241cbb1101cada0c8dd6f",
            "agent-a/worktree",
        ] {
            let context = format!("revision={revision}");
            assert!(!ReadContext::lacks_worktree(&context), "{context}");
        }
        for lacking in [
            "",
            "context: staged=true",
            "profile=docs",
            "project=docs-site",
        ] {
            assert!(ReadContext::lacks_worktree(lacking), "{lacking}");
        }
        for complete in [
            "worktree=.",
            "context: worktree=agent-a",
            "worktree=.&staged=true",
            "package=pkg:cargo/serde@1.0.228",
            "package=pkg:cargo/serde@1.0.228&profile=docs",
            "branch=main",
        ] {
            assert!(!ReadContext::lacks_worktree(complete), "{complete}");
        }
        // A search reads live files also under a package.
        let package = "package=pkg:cargo/serde@1.0.228";
        assert!(ReadContext::search_lacks_worktree(package));
        assert!(!ReadContext::search_lacks_worktree(&format!(
            "worktree=.&{package}"
        )));
        assert!(!ReadContext::search_lacks_worktree("revision=main"));
    }

    #[test]
    fn serde_carries_the_written_value() {
        let context: ReadContext =
            serde_json::from_str("\"worktree=agent-a&revision=HEAD~1\"").expect("context");
        assert_eq!(
            serde_json::to_string(&context).expect("json"),
            "\"worktree=agent-a&revision=HEAD~1\""
        );
        let error = serde_json::from_str::<ReadContext>("\"branch=main\"").expect_err("key");
        assert!(error.to_string().contains("branch"), "{error}");
    }

    #[test]
    fn an_unknown_key_is_refused_with_the_keys() {
        let error = refused("branch=main");
        assert_eq!(error.slug(), errors::server::context_key_unknown::SLUG);
        assert_eq!(
            error.message(),
            "context has no key branch; the keys are worktree, revision, staged, package, project, profile"
        );
        assert_eq!(
            refused("worktree=agent-a&rev=main").slug(),
            errors::server::context_key_unknown::SLUG
        );
        assert_eq!(
            refused("Revision=main").slug(),
            errors::server::context_key_unknown::SLUG
        );
    }

    #[test]
    fn staged_with_revision_is_refused() {
        for value in ["staged=true&revision=main", "revision=HEAD&staged=true"] {
            let error = refused(value);
            assert_eq!(
                error.slug(),
                errors::server::context_staged_with_revision::SLUG
            );
            assert_eq!(
                error.message(),
                "context names staged=true and revision; the staged files and a commit are two places"
            );
        }
        parsed("staged=false&revision=main");
    }

    #[test]
    fn a_revision_range_is_refused() {
        for value in [
            "main..feature",
            "main...feature",
            "^main",
            "HEAD^@",
            "HEAD^!",
            "HEAD^-",
            "HEAD^-1",
            "main^-12",
        ] {
            let error = refused(&format!("revision={value}"));
            assert_eq!(
                error.slug(),
                errors::server::context_revision_range::SLUG,
                "{value}"
            );
            assert_eq!(
                error.message(),
                format!("context revision {value} is a range, not one commit")
            );
        }
    }

    #[test]
    fn malformed_pairs_are_refused_by_key() {
        let cases = [
            ("main", "main", "pair"),
            ("revision=", "revision", "empty"),
            ("worktree=a&worktree=b", "worktree", "duplicate"),
            ("staged=yes", "staged", "boolean"),
            ("package=serde@1.0.228", "package", "package_url"),
            ("package=pkg:cargo/serde", "package", "package_url"),
            ("profile=Docs", "profile", "profile_name"),
            ("project=Docs", "project", "project_name"),
            ("project=global", "project", "project_name"),
            ("revision=%FF", "revision", "encoding"),
            ("revision=a%0Ab", "revision", "control"),
            (
                "worktree=agent-a (main worktree)",
                "worktree",
                "main_worktree_note",
            ),
            ("worktree=.&", "", "pair"),
        ];
        for (value, key, violation) in cases {
            let error = refused(value);
            assert_eq!(
                error.slug(),
                errors::server::context_invalid::SLUG,
                "{value}"
            );
            assert_eq!(
                error.message(),
                format!(
                    "context is not key=value pairs joined by &: key {key}, violation {violation}"
                ),
                "{value}"
            );
        }
    }
}
