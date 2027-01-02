//! Checkpoint and source admission controls.

#![cfg(feature = "runtime")]

use rift_collect::{
    Batch, ByteRange, Category, CollectionCache, CollectionInput, CollectionSource,
    CollectionStats, Collector, Coverage, Error, Evidence, Inventory, Observation, Producer,
    SourceAnchor,
};
use rift_core::{FileKey, ProviderId, SourceUnitId};
use tempfile::tempdir;

fn unit(path: &str) -> SourceUnitId {
    SourceUnitId::parse(&format!("rift://source?namespace=local&path={path}"))
        .expect("fixture unit")
}

fn producer(revision: u64, context: &[u8]) -> Producer {
    Producer::new(
        ProviderId::new("fixture.collector").expect("fixture provider"),
        revision,
        context.to_vec(),
    )
}

fn inventory(dependency: Option<(&str, u8)>, filename: &str) -> Inventory {
    let mut inventory = Inventory::default();
    let mut add = |path: &str, filename: &str, text: &str, revision: u8| {
        inventory
            .insert(
                CollectionSource::new(
                    rift_core::FileKey::captured(
                        std::path::Path::new("fixture"),
                        rift_core::FileIdentity::Blob {
                            id: rift_core::GitBlobId::from_bytes([revision; 20]),
                            length: text.len() as u64,
                        },
                    ),
                    unit(path),
                    None,
                    None,
                    filename.into(),
                    text.into(),
                    0,
                )
                .expect("source"),
            )
            .expect("distinct source");
    };
    add("entry.py", filename, "é; f(); f()", 0);
    add("other.py", "other.py", "g()", 0);
    if let Some((text, revision)) = dependency {
        add("dependency.py", "dependency.py", text, revision);
    }
    inventory
}

#[derive(Default)]
enum OtherSource {
    #[default]
    Complete,
    Partial,
    Interrupted,
}

#[derive(Default)]
struct Fixture {
    requests: Vec<SourceUnitId>,
    other: OtherSource,
    invalid: bool,
    stale_target: bool,
}

impl Collector for Fixture {
    type Error = Error;

    fn collect(
        &mut self,
        input: &mut CollectionInput<'_>,
        category: Category,
    ) -> impl std::future::Future<Output = Result<Batch, Error>> {
        std::future::ready(self.batch(input, category))
    }
}

impl Fixture {
    fn batch(
        &mut self,
        input: &mut CollectionInput<'_>,
        category: Category,
    ) -> Result<Batch, Error> {
        let source = input.selected();
        self.requests.push(source.unit().clone());
        if category != Category::Calls {
            return Ok(Batch {
                bindings: None,
                coverage: Coverage::Unsupported,
                observations: vec![],
            });
        }
        if source.unit() == &unit("other.py") {
            let coverage = match self.other {
                OtherSource::Complete => Coverage::Complete,
                OtherSource::Partial => Coverage::Partial,
                OtherSource::Interrupted => return Err(Error::Deadline),
            };
            return Ok(Batch {
                bindings: None,
                coverage,
                observations: vec![],
            });
        }
        let target = input
            .read(&unit("dependency.py"))?
            .map(|dependency| SourceAnchor {
                unit: dependency.unit().to_string(),
                identity: if self.stale_target {
                    FileKey::released("stale".into(), "1".into(), "unknown.py".into())
                } else {
                    dependency.identity().clone()
                },
                range: ByteRange {
                    start: 0,
                    end: dependency.text().len() as u64,
                },
            });
        let observations = [4, 9]
            .into_iter()
            .enumerate()
            .map(|(id, start)| Observation {
                id: id.to_string(),
                occurrence: ByteRange {
                    start: if self.invalid { 1 } else { start },
                    end: start + 3,
                },
                enclosing: None,
                evidence: if target.is_some() {
                    Evidence::Candidate
                } else {
                    Evidence::Unresolved
                },
                target: target.clone(),
            })
            .collect();
        Ok(Batch {
            bindings: None,
            coverage: Coverage::Complete,
            observations,
        })
    }
}

async fn collect(
    cache: &CollectionCache,
    producer: &Producer,
    collector: &mut Fixture,
    inventory: &Inventory,
    selection: &[SourceUnitId],
    category: Category,
) -> Result<(CollectionStats, Vec<Batch>), Error> {
    let mut result = Vec::new();
    let stats = cache
        .collect(
            producer,
            collector,
            inventory,
            selection,
            category,
            |_, batch| {
                result.push(batch.clone());
                Ok(())
            },
        )
        .await?;
    Ok((stats, result))
}

#[tokio::test]
async fn restart_reuses_exact_batches_and_recollects_changed_or_missing_dependencies() {
    let directory = tempdir().expect("fixture directory");
    let path = directory.path().join("facts.sqlite");
    let selected = [unit("entry.py"), unit("other.py")];
    let first_inventory = inventory(Some(("def f(): pass", 1)), "entry.py");
    let id = producer(1, b"context");
    let mut worker = Fixture::default();
    let cache = CollectionCache::open(&path).await.expect("open");
    let (cold, held) = collect(
        &cache,
        &id,
        &mut worker,
        &first_inventory,
        &selected,
        Category::Calls,
    )
    .await
    .expect("cold");
    assert_eq!(cold.collected, 2);
    assert_eq!(held[0].observations.len(), 2);
    assert_ne!(
        held[0].observations[0].occurrence,
        held[0].observations[1].occurrence
    );
    drop(cache);

    let cache = CollectionCache::open(&path).await.expect("restart");
    worker.requests.clear();
    let (warm, reused) = collect(
        &cache,
        &id,
        &mut worker,
        &first_inventory,
        &selected,
        Category::Calls,
    )
    .await
    .expect("warm");
    assert_eq!(warm.reused, 2);
    assert!(worker.requests.is_empty());
    assert_eq!(held, reused);

    let changed = inventory(Some(("def f(): return 1", 2)), "entry.py");
    let (delta, after_edit) = collect(
        &cache,
        &id,
        &mut worker,
        &changed,
        &selected,
        Category::Calls,
    )
    .await
    .expect("edit");
    assert_eq!((delta.reused, delta.collected), (1, 1));
    assert_eq!(worker.requests, [unit("entry.py")]);
    assert_ne!(held[0], after_edit[0]);
    let independent = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("fresh cache");
    let (_, cold_changed) = collect(
        &independent,
        &id,
        &mut Fixture::default(),
        &changed,
        &selected,
        Category::Calls,
    )
    .await
    .expect("independent cold edit");
    assert_eq!(after_edit, cold_changed);

    worker.requests.clear();
    let removed = inventory(None, "entry.py");
    let (_, after_delete) = collect(
        &cache,
        &id,
        &mut worker,
        &removed,
        &selected[..1],
        Category::Calls,
    )
    .await
    .expect("delete");
    assert_eq!(after_delete.len(), 1);
    assert_eq!(
        after_delete[0].observations[0].evidence,
        Evidence::Unresolved
    );
    assert_eq!(worker.requests, [unit("entry.py")]);

    worker.requests.clear();
    let (restored, restored_output) = collect(
        &cache,
        &id,
        &mut worker,
        &first_inventory,
        &selected,
        Category::Calls,
    )
    .await
    .expect("original selection");
    assert_eq!(restored.reused, 2);
    assert!(worker.requests.is_empty());
    assert_eq!(held, restored_output);
}

#[tokio::test]
async fn adding_a_previously_absent_unit_invalidates_its_dependent() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let selected = [unit("entry.py"), unit("other.py")];
    let id = producer(1, b"context");
    let mut worker = Fixture::default();
    let missing = inventory(None, "entry.py");
    collect(
        &cache,
        &id,
        &mut worker,
        &missing,
        &selected,
        Category::Calls,
    )
    .await
    .expect("missing");
    worker.requests.clear();
    let added = inventory(Some(("new dependency", 3)), "entry.py");
    let (stats, output) = collect(&cache, &id, &mut worker, &added, &selected, Category::Calls)
        .await
        .expect("added");
    assert_eq!((stats.reused, stats.collected), (1, 1));
    assert_eq!(worker.requests, [unit("entry.py")]);
    assert_eq!(output[0].observations[0].evidence, Evidence::Candidate);
}

#[tokio::test]
async fn interruption_and_partial_coverage_do_not_mark_work_complete() {
    let directory = tempdir().expect("fixture directory");
    let path = directory.path().join("facts.sqlite");
    let selected = [unit("entry.py"), unit("other.py")];
    let inputs = inventory(None, "entry.py");
    let id = producer(1, b"context");
    let mut worker = Fixture {
        other: OtherSource::Interrupted,
        ..Fixture::default()
    };
    let cache = CollectionCache::open(&path).await.expect("open");
    assert!(matches!(
        collect(
            &cache,
            &id,
            &mut worker,
            &inputs,
            &selected,
            Category::Calls
        )
        .await,
        Err(Error::Deadline)
    ));
    drop(cache);

    let cache = CollectionCache::open(&path).await.expect("restart");
    worker = Fixture {
        other: OtherSource::Partial,
        ..Fixture::default()
    };
    let (partial, output) = collect(
        &cache,
        &id,
        &mut worker,
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect("partial");
    assert_eq!(
        (partial.reused, partial.collected, partial.partial),
        (1, 0, 1)
    );
    assert_eq!(output[1].coverage, Coverage::Partial);
    worker = Fixture::default();
    let (resumed, _) = collect(
        &cache,
        &id,
        &mut worker,
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect("resume");
    assert_eq!(
        (resumed.reused, resumed.collected, resumed.partial),
        (1, 1, 0)
    );
    assert_eq!(worker.requests, [unit("other.py")]);
}

#[tokio::test]
async fn category_context_and_parser_filename_are_independent_inputs() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let selected = [unit("entry.py")];
    let inputs = inventory(None, "entry.py");
    let id = producer(1, b"context");
    let mut worker = Fixture::default();
    collect(
        &cache,
        &id,
        &mut worker,
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect("calls");
    let (different, batch) = collect(
        &cache,
        &id,
        &mut worker,
        &inputs,
        &selected,
        Category::Imports,
    )
    .await
    .expect("imports");
    assert_eq!(different.collected, 1);
    assert_eq!(batch[0].coverage, Coverage::Unsupported);
    for changed in [producer(2, b"context"), producer(1, b"another context")] {
        let (stats, _) = collect(
            &cache,
            &changed,
            &mut worker,
            &inputs,
            &selected,
            Category::Calls,
        )
        .await
        .expect("changed context");
        assert_eq!(stats.collected, 1);
    }
    let renamed = inventory(None, "alias.py");
    let (stats, _) = collect(
        &cache,
        &id,
        &mut worker,
        &renamed,
        &selected,
        Category::Calls,
    )
    .await
    .expect("renamed parser input");
    assert_eq!(stats.collected, 1);
}

#[tokio::test]
async fn refuses_a_split_utf8_boundary_before_checkpointing() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let selected = [unit("entry.py")];
    let inputs = inventory(None, "entry.py");
    let id = producer(1, b"context");
    let mut invalid = Fixture {
        invalid: true,
        ..Fixture::default()
    };
    assert!(matches!(
        collect(
            &cache,
            &id,
            &mut invalid,
            &inputs,
            &selected,
            Category::Calls
        )
        .await,
        Err(Error::Admission(_))
    ));
    let (stats, _) = collect(
        &cache,
        &id,
        &mut Fixture::default(),
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect("valid producer");
    assert_eq!(stats.collected, 1);
}

#[tokio::test]
async fn a_stale_target_identity_cannot_checkpoint_a_plausible_range() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let selected = [unit("entry.py")];
    let inputs = inventory(Some(("def f(): pass", 1)), "entry.py");
    let id = producer(1, b"context");
    let mut invalid = Fixture {
        stale_target: true,
        ..Fixture::default()
    };
    let error = collect(
        &cache,
        &id,
        &mut invalid,
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect_err("stale target must be refused");
    assert!(
        error
            .to_string()
            .contains("target file identity does not match")
    );
    let (stats, _) = collect(
        &cache,
        &id,
        &mut Fixture::default(),
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect("valid producer");
    assert_eq!(stats.collected, 1);
}

#[tokio::test]
async fn earlier_dependency_selections_remain_reusable() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let selected = [unit("entry.py")];
    let id = producer(1, b"context");
    let mut worker = Fixture::default();
    for index in 0_u8..=16 {
        let dependency = format!("def f(): return {index}");
        let inputs = inventory(Some((&dependency, index)), "entry.py");
        let (stats, _) = collect(
            &cache,
            &id,
            &mut worker,
            &inputs,
            &selected,
            Category::Calls,
        )
        .await
        .expect("new dependency");
        assert_eq!(stats.collected, 1);
    }
    let original = inventory(Some(("def f(): return 0", 0)), "entry.py");
    let (stats, _) = collect(
        &cache,
        &id,
        &mut worker,
        &original,
        &selected,
        Category::Calls,
    )
    .await
    .expect("reuse original dependency selection");
    assert_eq!(stats.reused, 1);
    let (stats, _) = collect(
        &cache,
        &id,
        &mut worker,
        &original,
        &selected,
        Category::Calls,
    )
    .await
    .expect("reuse original");
    assert_eq!(stats.reused, 1);
}

#[test]
fn inventory_retains_large_sources_and_rejects_duplicates() {
    let id = unit("entry.py");
    let admit = |filename: &str, text: &str| {
        CollectionSource::new(
            rift_core::FileKey::captured(std::path::Path::new("fixture"), super::CAPTURE),
            id.clone(),
            None,
            None,
            filename.into(),
            text.into(),
            7,
        )
    };
    let mut sources = Inventory::default();
    let source = admit("entry.py", "f()").expect("admit");
    assert_eq!(
        source.identity(),
        &FileKey::captured(std::path::Path::new("fixture"), super::CAPTURE)
    );
    assert_eq!(source.binding_revision(), 7);
    sources.insert(source).expect("insert");
    assert_eq!(sources.units().collect::<Vec<_>>(), [&id]);
    assert!(
        sources
            .insert(admit("other.py", "g()").expect("admit"))
            .is_err()
    );
    assert!(admit("", "f()").is_err());
    assert!(admit("entry.py", &" ".repeat((1 << 20) + 1)).is_ok());
    assert!(CollectionInput::new(&sources, &unit("other.py")).is_err());
}

#[test]
fn evidence_and_coverage_must_match_admitted_occurrences() {
    let sources = inventory(None, "entry.py");
    let mut input = CollectionInput::new(&sources, &unit("entry.py")).expect("selection");
    let occurrence = ByteRange { start: 4, end: 7 };
    let syntax = Observation {
        id: "authored".into(),
        occurrence,
        enclosing: None,
        evidence: Evidence::Syntax,
        target: None,
    };
    let invalid = [
        (Coverage::Unsupported, vec![syntax.clone()]),
        (Coverage::Complete, vec![syntax.clone(); 2]),
        (
            Coverage::Complete,
            vec![Observation {
                enclosing: Some(ByteRange { start: 5, end: 7 }),
                ..syntax.clone()
            }],
        ),
        (
            Coverage::Complete,
            vec![Observation {
                evidence: Evidence::Resolution,
                ..syntax.clone()
            }],
        ),
        (
            Coverage::Complete,
            vec![Observation {
                evidence: Evidence::Candidate,
                target: Some(SourceAnchor {
                    unit: "rift://source?namespace=local&path=unknown.py".into(),
                    identity: FileKey::released("stale".into(), "1".into(), "unknown.py".into()),
                    range: occurrence,
                }),
                ..syntax
            }],
        ),
    ];
    for (coverage, observations) in invalid {
        assert!(
            input
                .validate(&Batch {
                    bindings: None,
                    coverage,
                    observations
                })
                .is_err()
        );
    }
}

#[tokio::test]
async fn invalid_selection_runs_no_collector() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let inputs = inventory(None, "entry.py");
    let id = producer(1, b"context");
    let mut worker = Fixture::default();
    let duplicate = [unit("entry.py"), unit("entry.py")];
    let missing = [unit("entry.py"), unit("missing.py")];
    for selection in [duplicate, missing] {
        assert!(
            collect(
                &cache,
                &id,
                &mut worker,
                &inputs,
                &selection,
                Category::Calls
            )
            .await
            .is_err()
        );
    }
    assert!(worker.requests.is_empty());
    let exact = producer(1, &vec![0; 1 << 20]);
    let (stats, _) = collect(
        &cache,
        &exact,
        &mut worker,
        &inputs,
        &[unit("entry.py")],
        Category::Calls,
    )
    .await
    .expect("large resolver context");
    assert_eq!(stats.collected, 1);
    assert_eq!(worker.requests, [unit("entry.py")]);
}

#[tokio::test]
async fn a_host_deadline_leaves_the_batch_owed() {
    let cache = CollectionCache::open(std::path::Path::new(":memory:"))
        .await
        .expect("open");
    let selected = [unit("entry.py")];
    let inputs = inventory(None, "entry.py");
    let id = producer(1, b"context");
    let mut worker = rift_collect::StdioCollector::new(
        std::env::current_exe()
            .expect("test executable")
            .into_os_string(),
        super::compiler::ARGS.map(Into::into).into(),
        std::time::Duration::from_millis(50),
    );
    let result = cache
        .collect(
            &id,
            &mut worker,
            &inputs,
            &selected,
            Category::Calls,
            |_, _| Ok(()),
        )
        .await;
    assert!(matches!(result, Err(Error::Deadline)), "{result:?}");
    worker.close().await.expect("failed child has closed");
    let (stats, _) = collect(
        &cache,
        &id,
        &mut Fixture::default(),
        &inputs,
        &selected,
        Category::Calls,
    )
    .await
    .expect("resume");
    assert_eq!(stats.collected, 1);
}

#[tokio::test]
async fn released_checkpoints_keep_one_unit_under_distinct_origins() {
    use rift_core::{Registry, ReleaseOrigin, Revision};

    let directory = tempdir().expect("fixture directory");
    let path = directory.path().join("facts.sqlite");
    let selected = SourceUnitId::parse("rift://source?namespace=pypi&package=demo&path=entry.py")
        .expect("source unit");

    let release = Revision::parse("pkg:pypi/demo@1.2.3").expect("release");
    let later = Revision::parse("pkg:pypi/demo@1.2.4").expect("later release");
    let registry = |endpoint| Registry::parse(endpoint).expect("registry origin").into();
    let inventory = |release: &Revision, origin: ReleaseOrigin, text: &'static str| {
        let mut inventory = Inventory::default();
        inventory
            .insert(
                CollectionSource::new(
                    rift_core::FileKey::captured(std::path::Path::new("fixture"), super::CAPTURE),
                    selected.clone(),
                    Some(release.clone()),
                    Some(origin),
                    "entry.py".into(),
                    text.into(),
                    0,
                )
                .expect("released source"),
            )
            .expect("inventory");
        inventory
    };
    let public_bytes = "é; f(); f()";
    let mirror_bytes = "é; g(); g()";
    let inventories = [
        inventory(&release, registry("pypi.org"), public_bytes),
        inventory(&release, registry("mirror.example"), mirror_bytes),
        inventory(&release, registry("another.example"), public_bytes),
        inventory(
            &release,
            ReleaseOrigin::Git {
                url: "https://git.example/demo".into(),
                commit: "a1b2c3d4".repeat(5),
            },
            mirror_bytes,
        ),
        inventory(
            &release,
            ReleaseOrigin::Path {
                path: "/development/demo".into(),
            },
            public_bytes,
        ),
        inventory(&later, registry("pypi.org"), public_bytes),
    ];
    let other = Revision::parse("pkg:pypi/other@1.2.3").expect("other release");
    assert!(
        CollectionSource::new(
            rift_core::FileKey::captured(std::path::Path::new("fixture"), super::CAPTURE),
            selected.clone(),
            Some(other),
            Some(registry("pypi.org")),
            "entry.py".into(),
            public_bytes.into(),
            0
        )
        .is_err()
    );
    let id = producer(1, b"context");
    let mut worker = Fixture::default();
    let cache = CollectionCache::open(&path).await.expect("cache");
    for inventory in &inventories {
        let (stats, _) = collect(
            &cache,
            &id,
            &mut worker,
            inventory,
            std::slice::from_ref(&selected),
            Category::Calls,
        )
        .await
        .expect("checkpoint");
        assert_eq!(stats.collected, 1);
        assert_eq!(stats.reused, 0);
    }
    drop(cache);
    let cache = CollectionCache::open(&path).await.expect("reopened cache");
    for inventory in &inventories {
        let (stats, _) = collect(
            &cache,
            &id,
            &mut worker,
            inventory,
            std::slice::from_ref(&selected),
            Category::Calls,
        )
        .await
        .expect("held checkpoint");
        assert_eq!(stats.collected, 0);
        assert_eq!(stats.reused, 1);
    }
}

/// A checkpoint table of another layout: same name, other columns.
#[derive(Debug, toasty::Model)]
#[table = "collection_checkpoints"]
struct OtherLayoutCheckpoint {
    #[key]
    #[auto]
    sequence: i64,
    producer: String,
}

#[tokio::test]
async fn a_cache_of_another_layout_is_dropped_and_collected_again() {
    let directory = tempdir().expect("fixture directory");
    let path = directory.path().join("facts.sqlite");
    {
        let database = toasty::Db::builder()
            .models(toasty::models!(OtherLayoutCheckpoint))
            .max_pool_size(1)
            .build(toasty_driver_sqlite::Sqlite::open(&path))
            .await
            .expect("other layout");
        let mut connection = database.connection().await.expect("connection");
        toasty::sql::query(
            "CREATE TABLE collection_checkpoints (sequence INTEGER PRIMARY KEY, producer TEXT NOT NULL)",
        )
        .exec(&mut connection)
        .await
        .expect("other table");
    }
    let selected = [unit("entry.py")];
    let inventory = inventory(None, "entry.py");
    let id = producer(1, b"context");
    let mut worker = Fixture::default();

    let cache = CollectionCache::open(&path).await.expect("open");
    let (cold, _) = collect(
        &cache,
        &id,
        &mut worker,
        &inventory,
        &selected,
        Category::Calls,
    )
    .await
    .expect("cold");

    assert_eq!(cold.collected, 1);
}

#[tokio::test]
async fn partial_sources_warn_once_per_collection_run() {
    struct Partial;
    impl Collector for Partial {
        type Error = Error;
        fn collect(
            &mut self,
            _: &mut CollectionInput<'_>,
            _: Category,
        ) -> impl std::future::Future<Output = Result<Batch, Error>> {
            std::future::ready(Ok(Batch {
                bindings: None,
                coverage: Coverage::Partial,
                observations: vec![],
            }))
        }
    }
    let (_recorder, mut logs) = rift_tracing::ScopedRecorder::builder()
        .capture("warn")
        .install()
        .expect("recorder");
    let directory = tempdir().expect("cache directory");
    let cache = CollectionCache::open(&directory.path().join("cache.sqlite"))
        .await
        .expect("cache");
    let inputs = inventory(None, "entry.py");
    let producer = producer(3, b"context");
    let stats = cache
        .collect(
            &producer,
            &mut Partial,
            &inputs,
            &[unit("entry.py"), unit("other.py")],
            Category::Calls,
            |_, _| Ok(()),
        )
        .await
        .expect("partial run");
    assert_eq!(stats.partial, 2);
    let records = logs.queued_records();
    assert_eq!(records.len(), 1);
}

#[test]
fn admitted_batches_retain_every_distinct_observation() {
    let sources = inventory(None, "entry.py");
    let mut input = CollectionInput::new(&sources, &unit("entry.py")).expect("selection");
    let batch = Batch {
        bindings: None,
        coverage: Coverage::Complete,
        observations: (0..20_000)
            .map(|id| Observation {
                id: id.to_string(),
                occurrence: ByteRange { start: 4, end: 7 },
                enclosing: None,
                evidence: Evidence::Syntax,
                target: None,
            })
            .collect(),
    };
    input.validate(&batch).expect("all observations admitted");
    assert_eq!(batch.observations.len(), 20_000);
}
