use super::*;
use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::configuration::HistoryConfiguration;
use rift_protocol::read::Pagination;

thread_local! {
    pub(super) static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn exact_name_search_visits_only_the_selected_symbols() -> Result<(), RiftError> {
    use rift_search::sparql::{GraphLimits, GraphQuery};

    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        root.path().join("entry.py"),
        "def beacon(): pass\ndef other(): pass\ndef another(): pass\n",
    )
    .expect("functions");
    std::fs::write(root.path().join("entry.js"), "export function beacon() {}")
        .expect("same name in another language");
    let reads = ReadService::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    let input = reads.local_search_view_input()?;
    for pattern in [
        "VALUES ?n { 'beacon' 'missing' } ?s a :Symbol; :name ?n; :language 'python'",
        "?s :name 'beacon'; :language 'python'",
    ] {
        let query = GraphQuery::parse(
            &format!("SELECT DISTINCT ?s {{ {pattern} }} ORDER BY ?s"),
            &GraphLimits::default(),
        )?;
        let selection = query.symbol_selection().expect("symbol query");
        VISITED.set(0);
        let names = selected_objects(&input.material.index, selection)
            .map(|(_, symbol)| {
                symbol.map(|s| (s.facts().name(), s.facts().language().identity_segment()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(VISITED.get(), 1, "{pattern}");
        assert_eq!(names, [("beacon", "python".to_owned())]);
    }
    Ok(())
}

fn fixture(
    metadata: bool,
) -> (
    tempfile::TempDir,
    Arc<ReadService>,
    rift_protocol::read::SymbolAddress,
) {
    let directory = tempfile::tempdir().expect("workspace");
    if metadata {
        std::fs::write(
            directory.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )
        .expect("captured metadata");
    }
    std::fs::write(
        directory.path().join("index.js"),
        "/** Implementation. */\nexport function open(path) {}\n",
    )
    .expect("implementation");
    std::fs::write(directory.path().join("index.d.ts"),
        "/** First overload. */\nexport declare function open(path: string): void;\n/** Second overload. */\nexport declare function open(path: number): void;\n")
        .expect("original overloads");
    let reads = Arc::new(
        ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )
        .expect("captured index"),
    );
    let id = if metadata {
        let matched = reads.index.symbols("open").expect("physical declaration")[0];
        rift_protocol::read::SymbolAddress::parse(
            reads
                .index
                .assembled_symbol(matched)
                .expect("assembled object")
                .identity()
                .expect("canonical identity")
                .as_str(),
        )
        .expect("canonical symbol FQDN")
    } else {
        rift_protocol::read::SymbolAddress::parse("rift://symbol/javascript/beacon/open")
            .expect("valid exact identity")
    };
    (directory, reads, id)
}

// `QUERY_RETAINED_VIEWS_DEFAULT`; `retained_view_limits_read_the_accepted_configuration` pins it.
const VIEWS_DEFAULT: usize = 256;

/// A store paired with the bounds every capture in one test states.
struct BoundedViews {
    store: LocalSymbolViews,
    limits: RetainedViewLimits,
}

impl std::ops::Deref for BoundedViews {
    type Target = LocalSymbolViews;

    fn deref(&self) -> &LocalSymbolViews {
        &self.store
    }
}

impl BoundedViews {
    fn new(bytes_max: usize, service_key: [u8; 32]) -> Self {
        Self::with_limits(
            RetainedViewLimits::new(VIEWS_DEFAULT, bytes_max),
            service_key,
        )
    }

    fn with_limits(limits: RetainedViewLimits, service_key: [u8; 32]) -> Self {
        Self {
            store: LocalSymbolViews::new(service_key),
            limits,
        }
    }

    fn publish_at(&self, now: SystemTime) {
        self.accept_limits_at(Some(self.limits), now);
    }

    fn capture_at(
        &self,
        input: LocalSymbolViewInput,
        now: SystemTime,
    ) -> Result<Option<CapturedView>, RiftError> {
        self.store.capture_at(input, self.limits, now)
    }

    fn capture_with_at(
        &self,
        input: LocalSymbolViewInput,
        now: SystemTime,
        admit: impl FnOnce(&CapturedView) -> Result<bool, RiftError>,
    ) -> Result<Option<CapturedView>, RiftError> {
        self.store.capture_with_at(input, self.limits, now, admit)
    }
}

fn capture(store: &BoundedViews, reads: &Arc<ReadService>, now: SystemTime) -> CapturedView {
    store
        .capture_at(captured_input(reads), now)
        .expect("capture succeeds")
        .expect("admitted material")
}

fn captured_input(reads: &ReadService) -> LocalSymbolViewInput {
    reads
        .local_search_view_input()
        .expect("measured publication")
}

#[test]
fn force_included_search_reads_the_source_it_selects() {
    let (directory, _reads, _) = fixture(true);
    let original = "pub fn phantom_signal() {}\n";
    std::fs::write(directory.path().join("hidden.rs"), original).expect("ignored source");
    std::fs::write(directory.path().join(".gitignore"), "hidden.rs\n").expect("ignored path");
    let reads = Arc::new(
        ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )
        .expect("base publication"),
    );
    let path = rift_core::ProjectPath::new("hidden.rs").expect("project path");
    assert!(reads.index.text_file(&path).is_none());
    let params = serde_json::from_value(serde_json::json!({
        "query": "phantom", "scope": "local", "target": "symbol",
        "paths": {"force_include": ["hidden.rs"]}
    }))
    .expect("forced search request");
    let store = crate::StoreAnswer::identifier_only();
    let references = crate::EngineReferences::default();
    let matches = reads
        .search_candidate_matches(&params, &store, &references)
        .expect("the forced file is selected");
    let (inputs, material) = reads
        .search_candidate_view_input(&params, &store, &references, matches, &|| false)
        .expect("same selected candidates and source");
    let selects = inputs
        .precise
        .iter()
        .flat_map(|input| &input.order)
        .any(|row| {
            row.hit
                .path
                .as_ref()
                .is_some_and(|path| path.0 == "hidden.rs")
        });
    assert!(selects, "forced declaration row");
    assert_eq!(material.material.index.source(&path), Some(original));
}

/// Each matched name is asked about twice, as it is screened and as it becomes a hit. Whichever
/// time nobody waits any more, the search ends there.
#[test]
fn a_search_nobody_waits_for_ends_at_the_next_candidate() {
    let (_directory, reads, _) = fixture(true);
    let params = serde_json::from_value(serde_json::json!({
        "query": "open", "scope": "local", "target": "symbol"
    }))
    .expect("search request");
    let store = crate::StoreAnswer::identifier_only();
    let references = crate::EngineReferences::default();
    let searched = |waited: usize| {
        let matches = reads
            .search_candidate_matches(&params, &store, &references)
            .expect("matched names");
        let names = matches.names();
        let asked = std::cell::Cell::new(0);
        let stopped = || {
            asked.set(asked.get() + 1);
            asked.get() > waited
        };
        let answer =
            reads.search_candidate_view_input(&params, &store, &references, matches, &stopped);
        (answer.map(drop), asked.get(), names)
    };
    let (answer, asked, names) = searched(usize::MAX);
    answer.expect("a search somebody waits for");
    assert!(names > 0, "the fixture declares the name");
    assert_eq!(asked, 2 * names);
    for waited in 0..asked {
        let (answer, stopped_at, _) = searched(waited);
        assert_eq!(
            answer.expect_err("nobody waits").slug(),
            rift_error::errors::server::read_cancelled::SLUG
        );
        assert_eq!(stopped_at, waited + 1);
    }
}

#[test]
fn captured_source_selection_refuses_different_root_owner_and_changed_file_identity() {
    let (directory, reads, _) = fixture(true);
    let input = reads.local_search_view_input().expect("base material");
    let (_foreign_directory, foreign, _) = fixture(true);
    assert!(input.with_sources(&foreign.index).is_err());
    let named = rift_index::WorkspaceIndex::build_with_owner(
        (
            directory.path(),
            SymbolNamespace::NamedLocal {
                name: "api".to_owned(),
            },
        ),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &rift_core::LanguageFileSelections::default(),
        None,
        &|| false,
    )
    .expect("same root with a different accepted owner");
    assert!(
        reads
            .local_search_view_input()
            .expect("original material")
            .with_sources(&named)
            .is_err()
    );
    std::fs::write(
        directory.path().join("index.js"),
        "export function changed() {}\n",
    )
    .expect("current source mutation");
    let changed = ReadService::build(
        directory.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )
    .expect("changed publication");
    assert!(
        reads
            .local_search_view_input()
            .expect("original material")
            .with_sources(&changed.index)
            .is_err()
    );
}

#[test]
fn local_view_response_refusal_keeps_only_prior_authority() {
    let (_directory, reads, _) = fixture(true);
    let store = BoundedViews::new(1 << 20, [13; 32]);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    store.publish_at(now);
    let first = capture(&store, &reads, now);
    let first_charge = store.state.lock().expect("store").retained_bytes();
    let refused = store
        .capture_with_at(captured_input(&reads), now, |_| Ok(false))
        .expect("response admission refusal");
    assert!(refused.is_none());
    let failed = store.capture_with_at(captured_input(&reads), now, |_| {
        Err(invalid("view", "response exceeds its byte bound"))
    });
    assert!(failed.is_err());
    let state = store.state.lock().expect("store");
    assert_eq!(state.views.len(), 1);
    assert!(state.views.contains_key(first.id.as_str()));
    assert_eq!(state.retained_bytes(), first_charge);
}

#[test]
fn local_view_response_admission_runs_only_after_material_admission() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let tiny = BoundedViews::new(1, [14; 32]);
    tiny.publish_at(now);
    assert!(
        tiny.capture_with_at(captured_input(&reads), now, |_| {
            panic!("material refusal must precede response admission")
        })
        .expect("material refusal")
        .is_none()
    );
    let store = BoundedViews::new(1 << 20, [15; 32]);
    store.publish_at(now);
    let mut response_view = None;
    let captured = store
        .capture_with_at(captured_input(&reads), now, |view| {
            response_view = Some(view.clone());
            Ok(true)
        })
        .expect("response admission")
        .expect("captured view");
    assert_eq!(response_view, Some(captured.clone()));
    assert!(
        store
            .state
            .lock()
            .expect("store")
            .views
            .contains_key(captured.id.as_str())
    );
}

#[test]
fn captured_view_keeps_original_expiry_and_refuses_changed_context() {
    let (_directory, reads, _) = fixture(true);
    let store = BoundedViews::new(1 << 20, [10; 32]);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    store.publish_at(now);
    let view = capture(&store, &reads, now);
    for elapsed in [0, 1, 899] {
        assert_eq!(
            store.captured_view_at(
                &view.id,
                reads.index.root(),
                reads.index.namespace(),
                now + Duration::from_secs(elapsed),
            ),
            Ok(view.clone()),
        );
    }
    let foreign = SymbolNamespace::NamedLocal {
        name: "api".to_owned(),
    };
    assert_eq!(
        store.captured_view_at(&view.id, reads.index.root(), &foreign, now),
        Err(SymbolUnavailableReason::ViewContext),
    );
    let other_root = tempfile::tempdir().expect("foreign root");
    assert_eq!(
        store.captured_view_at(&view.id, other_root.path(), reads.index.namespace(), now),
        Err(SymbolUnavailableReason::ViewContext),
    );
    assert_eq!(
        store.captured_view_at(
            &view.id,
            reads.index.root(),
            reads.index.namespace(),
            now + VIEW_LIFETIME,
        ),
        Err(SymbolUnavailableReason::ViewExpired),
    );
    assert!(
        store
            .captured_view("bad", reads.index.root(), reads.index.namespace())
            .is_err()
    );
}

#[test]
fn captured_view_refuses_unknown_keys_and_preparing_indices() {
    let (_directory, reads, _) = fixture(true);
    let store = BoundedViews::new(1 << 20, [11; 32]);
    let foreign_store = BoundedViews::new(1 << 20, [12; 32]);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let other = capture(&foreign_store, &reads, now);
    assert_eq!(
        store.captured_view_at(&other.id, reads.index.root(), reads.index.namespace(), now),
        Err(SymbolUnavailableReason::ViewContext),
    );
}

#[test]
fn query_material_keeps_original_expiry_and_releases_at_the_provider_bound() {
    let (_directory, reads, _) = fixture(true);
    let store = BoundedViews::new(usize::MAX, [42; 32]);
    let now = SystemTime::now();
    store.publish_at(now);
    let expires = now + Duration::from_secs(30);
    let input = captured_input(&reads)
        .with_query(
            [1; 32],
            b"answer".to_vec(),
            Some(expires),
            &Pagination::new(1, 1, 1),
        )
        .with_sources(&reads.index)
        .expect("sources")
        .with_warnings(vec![rift_protocol::read::ReadWarning::GlobalAccessDisabled])
        .expect("warnings");
    let view = store
        .capture_at(input, now)
        .expect("capture")
        .expect("view");
    let (held, bytes) = store.query_at(&[1; 32], 1, now).expect("query");
    assert_eq!(held, view);
    assert_eq!(&*bytes, b"answer");
    assert_eq!(
        view.expires_at,
        chrono::DateTime::<chrono::Utc>::from(expires).to_rfc3339()
    );
    assert!(store.query_at(&[2; 32], 1, now).is_none());
    assert!(
        store
            .query_at(&[1; 32], 1, expires - Duration::from_secs(1))
            .is_some()
    );
    assert!(store.query_at(&[1; 32], 1, expires).is_none());
    assert!(store.state.lock().expect("state").views.is_empty());
}

#[test]
fn a_page_keeps_its_own_witnesses_through_replacement_and_eviction() {
    let (_directory, reads, _) = fixture(true);
    let store = BoundedViews::new(usize::MAX, [91; 32]);
    let key = [7; 32];
    let capture = |number: u64| {
        let input = captured_input(&reads)
            .with_query(key, b"same rows".to_vec(), None, &Pagination::new(1, 2, 2))
            .with_query_witnesses(Arc::new(number), 8);
        store
            .capture_at(input, SystemTime::now())
            .expect("capture")
            .expect("fits")
    };
    let first = capture(1);
    let (page, bytes, old) = store
        .query_with_witnesses::<u64>(&key, 1)
        .expect("first page");
    assert_eq!(page, first);
    assert!(!store.release_oldest());
    let second = capture(2);
    let (page, updated, new) = store
        .query_with_witnesses::<u64>(&key, 1)
        .expect("fresh page");
    assert_eq!(page, second);
    store.release(&first.id);
    store.release(&second.id);
    assert!(store.query_with_witnesses::<u64>(&key, 1).is_none());
    assert_eq!(bytes, updated);
    assert_eq!(old.as_deref(), Some(&1));
    assert_eq!(new.as_deref(), Some(&2));
}

/// Two first pages of one query leave two answers. The later pages follow the last one, and
/// stay with it while it is read.
#[test]
fn a_later_page_reads_the_answer_captured_last() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let store = LocalSymbolViews::new([61; 32]);
    let limits = RetainedViewLimits::new(16, 1 << 20);
    for ordinal in 0..12 {
        let input = captured_input(&reads).with_query(
            [1; 32],
            vec![ordinal],
            None,
            &Pagination::new(1, 1, 1),
        );
        let view = store
            .capture_at(input, limits, now)
            .expect("capture")
            .expect("the answer fits the bound");
        for _ in 0..2 {
            let (held, bytes) = store.query_at(&[1; 32], 1, now).expect("a later page");
            assert_eq!(held, view);
            assert_eq!(&*bytes, [ordinal]);
        }
    }
}

#[test]
fn graph_query_pages_outlive_the_publication_they_answer_from() {
    let (_directory, reads, _) = fixture(true);
    let input = captured_input(&reads);
    let index = Arc::downgrade(&input.material.index);
    let root = input.root().to_owned();
    let owner = input.namespace().clone();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let expires = now + Duration::from_secs(60);
    let store = LocalSymbolViews::new([59; 32]);
    let limits = RetainedViewLimits::new(3, 1 << 20);
    store.accept_limits_at(Some(limits), now);
    let first = store
        .capture_at(
            input.with_query(
                [1; 32],
                b"original result".to_vec(),
                Some(expires),
                &Pagination::new(1, 1, 1),
            ),
            limits,
            now,
        )
        .expect("capture")
        .expect("query fits the bound");
    drop(reads);
    assert!(
        index.upgrade().is_none(),
        "a retained answer holds no publication"
    );
    std::fs::write(root.join("index.js"), "export function replacement() {}\n").expect("edit");
    let current = Arc::new(
        ReadService::build(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )
        .expect("publication after edit"),
    );
    store.accept_limits_at(Some(limits), now);
    let second = store
        .capture_at(
            captured_input(&current).with_query(
                [2; 32],
                b"new result".to_vec(),
                None,
                &Pagination::new(1, 1, 1),
            ),
            limits,
            now,
        )
        .expect("capture")
        .expect("both query views fit the bound");
    let oversized = captured_input(&current).with_query(
        [3; 32],
        vec![0; limits.bytes_max()],
        None,
        &Pagination::new(1, 1, 1),
    );
    assert!(
        store
            .capture_at(oversized, limits, now)
            .expect("byte-bound refusal")
            .is_none()
    );
    assert_ne!(first, second);
    assert_eq!(
        store.captured_view_at(&first.id, &root, &owner, now),
        Ok(first.clone())
    );
    let (view, bytes) = store.query_at(&[1; 32], 1, now).expect("first result");
    assert_eq!(view, first);
    assert_eq!(&*bytes, b"original result");
    let (view, bytes) = store.query_at(&[2; 32], 1, expires).expect("second result");
    assert_eq!(view, second);
    assert_eq!(&*bytes, b"new result");
    assert!(store.query_at(&[1; 32], 1, expires).is_none());
}

/// An answer read after each of several edits stays readable, and none of the publications
/// the edits replaced stays with it.
#[test]
fn answers_between_edits_hold_no_earlier_publication() {
    let (directory, _, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let store = BoundedViews::new(1 << 20, [60; 32]);
    let mut publications = Vec::new();
    for edit in 0..6_u8 {
        std::fs::write(
            directory.path().join("index.js"),
            format!("export function open{edit}() {{}}\n"),
        )
        .expect("edit");
        let reads = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )
        .expect("publication after an edit");
        store.publish_at(now);
        store
            .capture_at(query_input(&reads, edit, 1), now)
            .expect("capture")
            .expect("view");
        publications.push(Arc::downgrade(
            &reads.index.symbol_view().expect("the view the answer read"),
        ));
    }
    let alive = publications
        .iter()
        .filter(|publication| publication.strong_count() > 0)
        .count();
    assert_eq!(alive, 0, "publications held after their last read");
    for edit in 0..6_u8 {
        let (_, bytes) = store.query_at(&[edit; 32], 1, now).expect("a later page");
        assert_eq!(&*bytes, &[edit]);
    }
}

#[test]
fn query_material_uses_the_existing_byte_and_view_bounds() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::now();
    let measured = BoundedViews::new(usize::MAX, [43; 32]);
    measured.publish_at(now);
    capture(&measured, &reads, now);
    let budget = measured.state.lock().expect("state").retained_bytes();
    let limited = BoundedViews::new(budget, [44; 32]);
    limited.publish_at(now);
    capture(&limited, &reads, now);
    let input =
        captured_input(&reads).with_query([1; 32], vec![0; 1024], None, &Pagination::new(1, 1, 1));
    assert!(
        limited
            .capture_at(input, now)
            .expect("byte bound")
            .is_none()
    );
    assert!(limited.query_at(&[1; 32], 1, now).is_none());
    assert_eq!(limited.state.lock().expect("state").views.len(), 1);
    for ordinal in 0..VIEWS_DEFAULT {
        let mut key = [0; 32];
        key[..8].copy_from_slice(&(ordinal as u64).to_be_bytes());
        let input =
            captured_input(&reads).with_query(key, vec![0], None, &Pagination::new(1, 1, 1));
        let admitted = measured.capture_at(input, now).expect("capture");
        assert!(admitted.is_some(), "a full store releases its oldest view");
    }
    assert_eq!(
        measured.state.lock().expect("state").views.len(),
        VIEWS_DEFAULT
    );
    assert!(
        measured
            .query_at(&[0; 32], 1, now + VIEW_LIFETIME - Duration::from_secs(1))
            .is_some()
    );
    assert!(
        measured
            .query_at(&[0; 32], 1, now + VIEW_LIFETIME)
            .is_none()
    );
    assert!(measured.state.lock().expect("state").views.is_empty());
}

fn query_input(reads: &ReadService, ordinal: u8, bytes: usize) -> LocalSymbolViewInput {
    captured_input(reads).with_query(
        [ordinal; 32],
        vec![ordinal; bytes],
        None,
        &Pagination::new(1, 1, 1),
    )
}

#[test]
fn pressure_releases_other_views_while_two_queries_have_pages() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::now();
    let store = BoundedViews::with_limits(RetainedViewLimits::new(4, 1 << 20), [62; 32]);
    let first = |key, value, size| {
        captured_input(&reads).with_query([key], vec![value], None, &Pagination::new(1, size, 2))
    };
    for input in [
        first(1, 10, 1),
        first(2, 20, 2),
        first(1, 11, 2),
        query_input(&reads, 3, 32),
    ] {
        store
            .capture_at(input, now)
            .expect("capture")
            .expect("fits");
    }
    // A smaller page of the second answer now leaves another page to read.
    assert!(store.query(&[2], 1).is_some());
    store.publish_at(now);
    // Both the superseded answer and the single page can go.
    assert!(store.release_oldest());
    assert!(store.release_oldest());
    assert!(!store.release_oldest());
    assert!(
        store
            .capture_with_at(first(2, 21, 2), now, |_| Ok(false))
            .expect("response")
            .is_none()
    );
    assert!(!store.release_oldest());
    for (key, value) in [(1, 11), (2, 20)] {
        let (_, bytes) = store.query(&[key], 1).expect("current answer");
        assert_eq!(&*bytes, [value]);
    }
    store.accept_limits(Some(RetainedViewLimits::new(1, 1 << 20)));
    assert!(store.query(&[1], 1).is_none());
    assert!(store.query(&[2], 1).is_some());
    assert!(store.query_at(&[2], 1, now + VIEW_LIFETIME).is_none());
}

#[test]
fn pressure_keeps_staged_parts_for_each_reader_until_finish_or_release() {
    let store = BoundedViews::with_limits(RetainedViewLimits::new(2, 1 << 20), [63; 32]);
    let root = PathBuf::from(".");
    let owner = SymbolNamespace::Local;
    let selected = StagedSourceState {
        index: None,
        configuration: None,
    };
    let capture = |value| {
        store
            .capture_query_parts(
                (root.clone(), owner.clone()),
                vec![1],
                vec![(0, vec![0]), (3, vec![value])],
                (Some(selected), None),
                store.limits,
            )
            .expect("staged parts")
    };
    let read = |view: &CapturedView, key: u8, value: u8| {
        let (_, bytes, range) = store
            .query_part_in_view(&view.id, &root, &owner, &[key], 3)
            .expect("unread part");
        assert_eq!(&bytes[range], &[value]);
    };

    // Both readers ask the same question but continue by their own view IDs.
    let first = capture(10);
    let second = capture(20);
    assert!(!store.release_oldest());
    read(&first, 1, 10);
    store.finish_query_parts(&first.id);
    assert!(store.release_oldest());
    assert_eq!(
        store.source_state(&first.id, &root, &owner, selected),
        Err(SymbolUnavailableReason::ViewExpired)
    );
    read(&second, 1, 20);

    store.finish_query_parts(&second.id);
    let replaced = store
        .replace_query_parts(
            &second.id,
            (&root, &owner),
            vec![2],
            vec![(0, vec![0]), (3, vec![30])],
            store.limits,
        )
        .expect("replacement")
        .expect("staged selection");
    assert_eq!(replaced, second);
    assert!(!store.release_oldest());
    read(&second, 2, 30);
    store.release(&second.id);
    assert_eq!(
        store.source_state(&second.id, &root, &owner, selected),
        Err(SymbolUnavailableReason::ViewExpired)
    );
}

#[test]
fn full_store_releases_least_recently_used_view_and_admits_the_next() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let store = BoundedViews::with_limits(RetainedViewLimits::new(3, usize::MAX), [45; 32]);
    let views: Vec<_> = (1..=3)
        .map(|ordinal| {
            store
                .capture_at(query_input(&reads, ordinal, 1), now)
                .expect("capture")
                .expect("view below the bound")
        })
        .collect();
    let (root, owner) = (reads.index.root(), reads.index.namespace());
    assert_eq!(
        store.captured_view_at(&views[0].id, root, owner, now),
        Ok(views[0].clone()),
        "reading the oldest view makes it the most recently used"
    );
    let fourth = store
        .capture_at(query_input(&reads, 4, 1), now)
        .expect("capture")
        .expect("a full store admits the next view");
    let state = store.state.lock().expect("store");
    assert_eq!(state.views.len(), 3);
    assert!(state.views.contains_key(views[0].id.as_str()));
    assert!(!state.views.contains_key(views[1].id.as_str()));
    assert!(state.views.contains_key(views[2].id.as_str()));
    assert!(state.views.contains_key(fourth.id.as_str()));
    drop(state);
    assert_eq!(
        store.captured_view_at(&views[1].id, root, owner, now),
        Err(SymbolUnavailableReason::ViewExpired),
        "a released view reads as expired, not as another context"
    );
    assert!(
        store.query_at(&[2; 32], 1, now).is_none(),
        "a released view's answer is gone, so its next page is refused"
    );
    assert!(store.query_at(&[3; 32], 1, now).is_some());
    store
        .capture_at(query_input(&reads, 5, 1), now)
        .expect("capture")
        .expect("next view");
    assert!(
        store.query_at(&[3; 32], 1, now).is_some(),
        "a query read keeps its view in use"
    );
    assert!(
        store.query_at(&[1; 32], 1, now).is_none(),
        "the view read least recently is released next"
    );
}

#[test]
fn byte_bound_releases_old_views_and_refuses_only_an_oversized_view() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let measured = BoundedViews::new(usize::MAX, [46; 32]);
    measured.publish_at(now);
    for ordinal in 1..=2 {
        measured
            .capture_at(query_input(&reads, ordinal, 4096), now)
            .expect("capture")
            .expect("unbounded view");
    }
    // Slack below one view's query bytes leaves room for released keys, not a third view.
    let budget = measured.state.lock().expect("store").retained_bytes() + 2048;
    let store = BoundedViews::new(budget, [47; 32]);
    store.publish_at(now);
    let first = store
        .capture_at(query_input(&reads, 1, 4096), now)
        .expect("capture")
        .expect("first view");
    let second = store
        .capture_at(query_input(&reads, 2, 4096), now)
        .expect("capture")
        .expect("second view fits the measured budget");
    let third = store
        .capture_at(query_input(&reads, 3, 4096), now)
        .expect("capture")
        .expect("the byte bound releases the oldest view");
    {
        let state = store.state.lock().expect("store");
        assert!(!state.views.contains_key(first.id.as_str()));
        assert!(state.views.contains_key(second.id.as_str()));
        assert!(state.views.contains_key(third.id.as_str()));
        assert!(state.retained_bytes() <= budget);
    }
    assert!(
        store
            .capture_at(query_input(&reads, 4, budget), now)
            .expect("oversized refusal")
            .is_none(),
        "a view larger than the whole bound is refused"
    );
    let state = store.state.lock().expect("store");
    assert_eq!(
        state.views.len(),
        2,
        "refusing an oversized view releases nothing"
    );
    assert!(state.views.contains_key(second.id.as_str()));
    assert!(state.views.contains_key(third.id.as_str()));
}

/// The store keeps its byte count with each view that comes or goes; it never adds the
/// views up again.
#[test]
fn the_kept_byte_count_follows_every_view_that_comes_or_goes() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let store = BoundedViews::with_limits(RetainedViewLimits::new(3, 1 << 20), [50; 32]);
    let counted = |step: &str| {
        let state = store.state.lock().expect("store");
        let views = state
            .views
            .iter()
            .map(|(key, held)| held.bytes(key.capacity()))
            .sum::<usize>();
        let keys = state.expired.iter().map(String::capacity).sum::<usize>();
        assert_eq!(state.held_bytes, views + keys, "{step}");
    };
    for ordinal in 1..=5 {
        store
            .capture_at(
                query_input(&reads, ordinal, usize::from(ordinal) * 100),
                now,
            )
            .expect("capture")
            .expect("view");
        counted("a capture that releases the oldest view");
    }
    let refused = store
        .capture_with_at(captured_input(&reads), now, |_| Ok(false))
        .expect("refusal");
    assert!(refused.is_none());
    counted("a refused response");
    let oversized = store
        .capture_at(query_input(&reads, 6, 1 << 20), now)
        .expect("oversized");
    assert!(oversized.is_none());
    counted("an answer past the bound");
    store.accept_limits_at(Some(RetainedViewLimits::new(1, 1 << 20)), now);
    assert_eq!(store.state.lock().expect("store").views.len(), 1);
    counted("a lowered bound");
    store.publish_at(now + VIEW_LIFETIME);
    assert!(store.state.lock().expect("store").views.is_empty());
    counted("expiry");
}

#[test]
fn lowered_bounds_release_views_down_to_the_new_count() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let store = LocalSymbolViews::new([48; 32]);
    let wide = RetainedViewLimits::new(4, usize::MAX);
    for ordinal in 1..=4 {
        store
            .capture_at(query_input(&reads, ordinal, 1), wide, now)
            .expect("capture")
            .expect("view");
    }
    let narrow = RetainedViewLimits::new(2, usize::MAX);
    store
        .capture_at(query_input(&reads, 5, 1), narrow, now)
        .expect("capture")
        .expect("view under the lowered bound");
    let state = store.state.lock().expect("store");
    assert_eq!(state.views.len(), 2);
    drop(state);
    for released in 1..=3 {
        assert!(store.query_at(&[released; 32], 1, now).is_none());
    }
    assert!(store.query_at(&[4; 32], 1, now).is_some());
    assert!(store.query_at(&[5; 32], 1, now).is_some());
}

#[test]
fn released_keys_stay_bounded() {
    let (_directory, reads, _) = fixture(true);
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let store = LocalSymbolViews::new([49; 32]);
    let single = RetainedViewLimits::new(1, usize::MAX);
    for _ in 0..=RELEASED_KEYS_MAX {
        store
            .capture_at(captured_input(&reads), single, now)
            .expect("capture")
            .expect("view");
    }
    let state = store.state.lock().expect("store");
    assert_eq!(state.views.len(), 1);
    assert_eq!(state.expired.len(), RELEASED_KEYS_MAX);
}

#[test]
fn retained_view_limits_read_the_accepted_configuration() {
    let defaults = RetainedViewLimits::for_server(
        &rift_protocol::query::QueryConfiguration::default(),
        rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
    );
    assert_eq!(defaults.views_max(), VIEWS_DEFAULT);
    assert_eq!(
        u64::try_from(RELEASED_KEYS_MAX),
        Ok(rift_protocol::query::QUERY_RETAINED_VIEWS_MAX)
    );
    assert_eq!(
        u64::try_from(defaults.bytes_max()).expect("default fits"),
        rift_protocol::configuration::SERVER_MEMORY_DEFAULT
    );
    let configured = rift_protocol::query::QueryConfiguration {
        retained_views: 8,
        ..Default::default()
    };
    assert_eq!(
        RetainedViewLimits::for_server(&configured, 64 << 20),
        RetainedViewLimits::new(8, 64 << 20)
    );
}

#[test]
#[should_panic(expected = "a retained view store must admit at least one view")]
fn retained_view_limits_refuse_an_empty_store() {
    let _ = RetainedViewLimits::new(0, usize::MAX);
}

#[test]
fn a_retrieval_page_past_the_byte_bound_is_refused_without_releasing_another_view() {
    let (_directory, reads, _) = fixture(false);
    let store = BoundedViews::with_limits(RetainedViewLimits::new(1, 4096), [7; 32]);
    let view = store
        .capture_at(captured_input(&reads), SystemTime::now())
        .expect("capture")
        .expect("view");
    let error = store
        .capture_query_parts(
            (
                reads.workspace_index().root().to_path_buf(),
                reads.workspace_index().namespace().clone(),
            ),
            b"retrieval".to_vec(),
            vec![(0, vec![0; 8192])],
            (None, None),
            store.limits,
        )
        .expect_err("oversized page");
    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    for detail in [
        "byte bound on retained views",
        "4096 bytes",
        "server.limits.memory",
        "fewer results or narrower path filters",
    ] {
        assert!(error.to_string().contains(detail), "{error}");
    }
    assert!(
        store
            .captured_view_at(
                &view.id,
                reads.workspace_index().root(),
                reads.workspace_index().namespace(),
                SystemTime::now()
            )
            .is_ok()
    );
}

#[test]
fn a_staged_view_releases_its_index_and_checks_the_recaptured_selection() {
    let (directory, reads, _) = fixture(false);
    let owner = reads.workspace_index().namespace().clone();
    let root = reads.workspace_index().root().to_path_buf();
    let weak = Arc::downgrade(&reads);
    let path = directory.path().join("index");
    std::fs::write(&path, "first").expect("index");
    let stat = rift_protocol::file_identity::FileStat::of(&std::fs::metadata(&path).expect("stat"));
    let selected = StagedSourceState {
        index: Some(stat),
        configuration: None,
    };
    let store = BoundedViews::with_limits(RetainedViewLimits::new(1, usize::MAX), [7; 32]);
    let view = store
        .capture_query_parts(
            (root.clone(), owner.clone()),
            vec![1],
            vec![(0, vec![1])],
            (Some(selected), None),
            store.limits,
        )
        .expect("capture");
    store.finish_query_parts(&view.id);
    assert!(
        store
            .state
            .lock()
            .expect("store")
            .views
            .get(view.id.as_str())
            .expect("capture state")
            .query
            .is_none()
    );
    drop(reads);
    assert!(weak.upgrade().is_none());
    assert!(
        store
            .source_state(&view.id, &root, &owner, selected)
            .is_ok()
    );
    let foreign = SymbolNamespace::NamedLocal {
        name: "api".to_owned(),
    };
    assert_eq!(
        store
            .source_state(&view.id, &root, &foreign, selected)
            .expect_err("another owner"),
        SymbolUnavailableReason::ViewContext
    );
    assert_eq!(
        store
            .source_state(&view.id, &root.join("other"), &owner, selected)
            .expect_err("another root"),
        SymbolUnavailableReason::ViewContext
    );
    assert_eq!(
        store
            .source_state(
                &view.id,
                &root,
                &owner,
                StagedSourceState {
                    configuration: Some(stat),
                    ..selected
                }
            )
            .expect_err("another configuration"),
        SymbolUnavailableReason::ViewContext
    );
    std::fs::write(&path, "second index").expect("changed index");
    let changed = rift_protocol::file_identity::FileStat::of(
        &std::fs::metadata(&path).expect("changed stat"),
    );
    assert_eq!(
        store
            .source_state(
                &view.id,
                &root,
                &owner,
                StagedSourceState {
                    index: Some(changed),
                    ..selected
                }
            )
            .expect_err("another index"),
        SymbolUnavailableReason::ViewContext
    );
}

#[test]
fn replacing_staged_parts_preserves_the_view_and_refuses_oversized_parts() {
    let (_directory, reads, _) = fixture(false);
    let root = reads.workspace_index().root().to_path_buf();
    let owner = reads.workspace_index().namespace().clone();
    let store = BoundedViews::with_limits(RetainedViewLimits::new(1, 4096), [7; 32]);
    let selected = StagedSourceState {
        index: None,
        configuration: None,
    };
    let view = store
        .capture_query_parts(
            (root.clone(), owner.clone()),
            vec![1],
            vec![(0, vec![1])],
            (Some(selected), None),
            store.limits,
        )
        .expect("first parts");
    store.finish_query_parts(&view.id);
    let same = store
        .replace_query_parts(
            &view.id,
            (&root, &owner),
            vec![2],
            vec![(0, vec![2, 3])],
            store.limits,
        )
        .expect("next service")
        .expect("available view");
    assert_eq!(same, view);
    let (_, bytes, range) = store
        .query_part_in_view(&view.id, &root, &owner, &[2], 0)
        .expect("retained parts");
    assert_eq!(&bytes[range], &[2, 3]);
    let error = store
        .replace_query_parts(
            &view.id,
            (&root, &owner),
            vec![3],
            vec![(0, vec![0; 8192])],
            store.limits,
        )
        .expect_err("oversized replacement");
    assert!(
        error
            .to_string()
            .contains("4096 bytes from server.limits.memory")
    );
    assert!(
        error
            .to_string()
            .contains("fewer results or narrower path filters")
    );
    assert_eq!(error.slug(), errors::server::read_invalid::SLUG);
    let (_, bytes, range) = store
        .query_part_in_view(&view.id, &root, &owner, &[2], 0)
        .expect("original parts survive refusal");
    assert_eq!(&bytes[range], &[2, 3]);
    store.release(&view.id);
    assert_eq!(
        store
            .replace_query_parts(
                &view.id,
                (&root, &owner),
                vec![4],
                vec![(0, vec![4])],
                store.limits
            )
            .expect("a released capture is a view refusal"),
        Err(SymbolUnavailableReason::ViewExpired)
    );
}

fn prepared_reads(index: rift_index::WorkspaceIndex) -> ReadService {
    ReadService::from_prepared_index(
        index,
        None,
        Arc::default(),
        HistoryConfiguration::default(),
        rift_protocol::dependencies::DependenciesConfiguration::default(),
    )
}

/// Measures the preparation and capture work used by the Bun retained-material job.
/// Check that later pages still read the bytes captured from each publication.
#[test]
#[ignore = "requires the pinned Bun corpus"]
fn captured_preparation_views_measure_shared_accounting_cost() {
    use std::time::Instant;

    let root =
        PathBuf::from(std::env::var_os("RIFT_RETAINED_MATERIAL_ROOT").expect("measurement root"));
    let started = Instant::now();
    let mut preparation = rift_index::WorkspaceIndexPreparation::new(
        &root,
        WorkspaceIndexLimits::default(),
        &TextFileInclusion::default(),
        &rift_core::LanguageFileSelections::default(),
    )
    .expect("workspace preparation");
    let total = preparation
        .discover(&SourceVisibility::default(), &|| false)
        .expect("selected files");
    assert!(total > 0, "measurement requires selected files");
    let mut reads = prepared_reads(preparation.empty_snapshot().expect("empty snapshot"));
    let limits = RetainedViewLimits::for_server(
        &rift_protocol::query::QueryConfiguration::default(),
        rift_protocol::configuration::SERVER_MEMORY_DEFAULT,
    );
    let store = BoundedViews::with_limits(limits, [23; 32]);
    let without_payloads = BoundedViews::with_limits(limits, [23; 32]);
    let now = SystemTime::now();
    store.publish_at(now);
    without_payloads.publish_at(now);

    let mut captured = Vec::new();
    let mut target = 0;
    let mut payload_bytes = 0;
    for _ in 0..64 {
        let prepare_started = Instant::now();
        if target != 0 {
            let index = reads
                .advance_workspace_preparation(&mut preparation, target, &|| false)
                .expect("preparation snapshot");
            reads = prepared_reads(index);
        }
        let input = captured_input(&reads);
        let source = reads
            .index
            .files()
            .map(|file| file.source().as_bytes())
            .find(|bytes| !bytes.is_empty() && bytes.len() <= 65_536)
            .unwrap_or_default();
        let key = target.to_le_bytes();
        let input = input.with_query(key, source.to_vec(), None, &Pagination::new(1, 1, 2));
        let prepare_elapsed = prepare_started.elapsed();
        let capture_started = Instant::now();
        let view = store
            .capture_at(input, now)
            .expect("material admission")
            .expect("the byte bound admits a captured answer");
        let capture_elapsed = capture_started.elapsed();
        without_payloads
            .capture_at(
                captured_input(&reads).with_query(key, Vec::new(), None, &Pagination::new(1, 1, 2)),
                now,
            )
            .expect("empty answer admission")
            .expect("the byte bound admits an empty answer");
        captured.push((key, view, source.to_vec()));
        payload_bytes += source.len();
        let retained_bytes = store.state.lock().expect("store").retained_bytes();
        assert!(
            retained_bytes <= limits.bytes_max(),
            "retained answer byte bound"
        );
        let empty_bytes = without_payloads
            .state
            .lock()
            .expect("store")
            .retained_bytes();
        assert_eq!(
            retained_bytes,
            empty_bytes + payload_bytes,
            "the retained views charge the bytes of their captured answers"
        );
        for (key, original_view, original_bytes) in &captured {
            let (view, bytes) = store.query_at(key, 1, now).expect("retained answer");
            assert_eq!(view.id, original_view.id);
            assert_eq!(&*bytes, original_bytes.as_slice());
        }
        println!(
            "prepared={target} total={total} retained_bytes={retained_bytes} prepare_elapsed={prepare_elapsed:?} capture_elapsed={capture_elapsed:?}"
        );
        if target == total {
            assert!(captured.iter().any(|(_, _, bytes)| !bytes.is_empty()));
            println!("elapsed={:?}", started.elapsed());
            return;
        }
        target = target.saturating_add(512).min(total);
    }
    panic!("measurement did not prepare the workspace within 64 captures");
}

#[test]
fn syntax_unit_reads_only_the_selected_file_with_or_without_a_name() {
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    };

    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        root.path().join("chosen.js"),
        "export function shared() {}\nexport function other() {}\n",
    )
    .expect("chosen file");
    for number in 0..32 {
        std::fs::write(
            root.path().join(format!("part{number}.js")),
            "export function shared() {}\n",
        )
        .expect("other file");
    }
    let reads = ReadService::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )
    .expect("publication");
    let input = captured_input(&reads);
    let limits = GraphLimits::default();
    let cancellation = QueryCancellation::new();
    for (name, expected) in [
        ("", vec!["other", "shared"]),
        ("?s :name 'shared' .", vec!["shared"]),
        ("?s :name 'absent' .", vec![]),
    ] {
        let query = GraphQuery::parse(&format!(
            "SELECT DISTINCT ?s {{ {name} ?e :of ?s; :index 0; :range [ :unit <rift://source?namespace=local&path=chosen.js> ] . }} ORDER BY ?s"
        ), &limits).expect("syntax query");
        let mut dataset = GraphDataset::builder(limits);
        let before = rift_index::symbol_rows_read();
        input
            .project_syntax_elements(
                &reads,
                query.syntax_element_selection().expect("syntax selection"),
                &mut dataset,
                &cancellation,
                std::time::Instant::now() + Duration::from_secs(60),
            )
            .expect("syntax");
        let read = rift_index::symbol_rows_read() - before;
        assert!(read <= 6, "{name} read {read} rows for two declarations");
        let Ok(GraphAnswer::Solutions(table)) = dataset
            .build()
            .evaluate(&query, &cancellation)
            .expect("answer")
        else {
            panic!("symbol rows");
        };
        let expected = expected
            .into_iter()
            .map(|name| {
                vec![Some(GraphTerm::Iri(format!(
                    "rift://symbol/javascript/chosen#{name}"
                )))]
            })
            .collect::<Vec<_>>();
        assert_eq!(table.rows, expected);
    }
}

#[test]
fn syntax_unit_reads_only_catalogs_with_a_declaration_in_the_file() -> Result<(), RiftError> {
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, QueryCancellation,
    };

    let root = tempfile::tempdir().expect("workspace");
    for file in ["chosen.js", "other.js"] {
        std::fs::write(root.path().join(file), "export function shared() {}\n")
            .expect("declaration");
    }
    let reads = ReadService::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    reads.prepare_reads();
    let input = captured_input(&reads);
    let limits = GraphLimits::default();
    let cancellation = QueryCancellation::new();
    for (symbol, expected) in [
        ("?s", 1),
        ("<rift://symbol/javascript/chosen#shared>", 1),
        ("<rift://symbol/javascript/other#shared>", 0),
    ] {
        let query = GraphQuery::parse(
            &format!(
                "SELECT DISTINCT ?e {{ ?e :of {symbol}; :index 0; :range [ :unit <rift://source?namespace=local&path=chosen.js> ] . }} ORDER BY ?e"
            ),
            &limits,
        )?;
        let mut dataset = GraphDataset::builder(limits);
        let before = rift_index::symbol_rows_read();
        input.project_syntax_elements(
            &reads,
            query.syntax_element_selection().expect("file selection"),
            &mut dataset,
            &cancellation,
            std::time::Instant::now() + Duration::from_secs(60),
        )?;
        let read = rift_index::symbol_rows_read() - before;
        assert_eq!(read, expected, "{symbol} read {read} catalogs");
        let Ok(GraphAnswer::Solutions(table)) = dataset.build().evaluate(&query, &cancellation)?
        else {
            panic!("expected elements");
        };
        assert_eq!(table.rows.len(), expected, "{symbol}");
    }
    Ok(())
}

#[test]
fn syntax_unit_refuses_a_bare_rust_field_and_method_address()
-> Result<(), Box<dyn std::error::Error>> {
    use rift_search::sparql::{GraphDataset, GraphLimits, GraphQuery, QueryCancellation};

    let root = tempfile::tempdir()?;
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n",
    )?;
    std::fs::create_dir(root.path().join("src"))?;
    std::fs::write(
        root.path().join("src/lib.rs"),
        "pub struct View { head: u32 }\nimpl View { pub fn head(&self) -> u32 { self.head } }\n",
    )?;
    let reads = ReadService::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    let input = captured_input(&reads);
    let limits = GraphLimits::default();
    for suffix in ["@field", "@value", ""] {
        let query = GraphQuery::parse(
            &format!(
                "SELECT DISTINCT ?e {{ ?e :of <rift://symbol/rust/beacon#View/head{suffix}>; :index 0; :range [ :unit <rift://source?namespace=local&path=src/lib.rs> ] . }} ORDER BY ?e"
            ),
            &limits,
        )?;
        let before = rift_index::symbol_rows_read();
        let result = input.project_syntax_elements(
            &reads,
            query.syntax_element_selection().expect("file selection"),
            &mut GraphDataset::builder(limits),
            &QueryCancellation::new(),
            std::time::Instant::now() + Duration::from_secs(60),
        );
        if suffix.is_empty() {
            let error = result.expect_err("the field and method require a qualifier");
            assert!(error.detail().contains("ambiguous Rust address"), "{error}");
        } else {
            result?;
            assert_eq!(rift_index::symbol_rows_read() - before, 1, "{suffix}");
        }
    }
    Ok(())
}

#[test]
fn syntax_unit_keeps_typescript_facts_of_the_javascript_implementation() {
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    };
    let (_directory, reads, identity) = fixture(true);
    let limits = GraphLimits::default();
    let query = GraphQuery::parse(
        "SELECT DISTINCT ?s { ?s :name 'open'; :language 'typescript' . ?e :of ?s; :index 0; :range [ :unit <rift://source?namespace=local&path=index.js> ] . } ORDER BY ?s",
        &limits,
    ).expect("merged declaration");
    let mut dataset = GraphDataset::builder(limits);
    let cancellation = QueryCancellation::new();
    captured_input(&reads)
        .project_syntax_elements(
            &reads,
            query.syntax_element_selection().expect("syntax selection"),
            &mut dataset,
            &cancellation,
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .expect("syntax");
    let Ok(GraphAnswer::Solutions(table)) = dataset
        .build()
        .evaluate(&query, &cancellation)
        .expect("answer")
    else {
        panic!("symbol rows")
    };
    assert_eq!(
        table.rows,
        vec![vec![Some(GraphTerm::Iri(identity.as_str().to_owned()))]]
    );
}

#[test]
fn ordered_blank_names_scan_once_and_preserve_every_page() -> Result<(), RiftError> {
    use rift_protocol::read::Pagination;
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
        RevisionIri, SymbolNode,
    };
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(root.path().join("package.json"), r#"{"name":"beacon"}"#).expect("package");
    for i in 0..24 {
        std::fs::write(
            root.path().join(format!("part{i}.ts")),
            "export const run = { value: (globalThis as any)?.value ?? }\n",
        )
        .expect("unestablished declaration");
    }
    let reads = ReadService::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    let input = captured_input(&reads);
    let mut labels = BTreeSet::new();
    for row in input
        .material
        .index
        .unestablished_declarations(Some(&["run"]), None)
    {
        let row = row?;
        let reference = row.assembled().contributions()[0].reference();
        labels.insert(SymbolNode::blank(reference).as_str().to_owned());
    }
    assert_eq!(labels.len(), 24);
    let labels: Vec<_> = labels.into_iter().collect();
    let revision = RevisionIri::of(&reads.served_revision()?)?;
    let limits = GraphLimits::default();
    for (order, page, expected) in [
        ("?s", 1, 0),
        ("DESC(?s)", 1, 23),
        ("?s", 14, 13),
        ("DESC(?s)", 24, 0),
    ] {
        let query = GraphQuery::parse(
            &format!("SELECT DISTINCT ?s {{ ?s :name 'run' }} ORDER BY {order}"),
            &limits,
        )?;
        let pagination = Pagination::new(page, 1, 0);
        let mut window = query.ordered_symbol_name(&pagination).expect("name window");
        let mut dataset = GraphDataset::builder(limits);
        let visits = std::cell::Cell::new(0);
        captured_input(&reads).project_blank_names(&mut window, &mut dataset, &revision, || {
            visits.set(visits.get() + 1);
            Ok(())
        })?;
        let maximum = if order == "?s" && page == 1 {
            3 * labels.len()
        } else {
            1
        };
        assert!(
            visits.get() <= maximum,
            "{} visits for {} labels",
            visits.get(),
            labels.len()
        );
        let mut reference = query.ordered_symbol_name(&pagination).expect("window");
        for i in 0..labels.len() {
            let j = if window.descending {
                labels.len() - 1 - i
            } else {
                i
            };
            assert_eq!(reference.project(&labels[j], true, false), j == expected);
        }
        assert_eq!(window.total, labels.len());
        assert_eq!(window.omitted_bytes, reference.omitted_bytes);
        assert!(window.blank_prefix > 0);
        let Ok(GraphAnswer::Solutions(table)) = dataset
            .build()
            .evaluate(&query, &QueryCancellation::new())?
        else {
            panic!("expected solutions");
        };
        assert_eq!(
            table.rows,
            vec![vec![Some(GraphTerm::BlankNode(labels[expected].clone()))]]
        );
    }
    Ok(())
}

#[test]
fn ordered_name_counts_every_match_without_visiting_every_entry() -> Result<(), RiftError> {
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
    };
    let root = tempfile::tempdir().expect("workspace");
    let mut ids = Vec::new();
    for n in 0..128 {
        let module = if n < 64 { "part" } else { "unit" };
        std::fs::write(
            root.path().join(format!("{module}{n}.js")),
            "export function shared() {}\nexport function other() {}\n",
        )
        .expect("declarations");
        ids.push(format!("rift://symbol/javascript/{module}{n}#shared"));
    }
    std::fs::write(
        root.path().join("shared.js"),
        "export function other() {}\n",
    )
    .expect("file module");
    ids.push("rift://symbol/javascript/shared".to_owned());
    ids.sort();
    let reads = ReadService::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    reads.prepare_reads();
    let input = captured_input(&reads);
    let limits = GraphLimits::default();
    let cancellation = QueryCancellation::new();
    for (order, page) in [
        ("?s", 1),
        ("?s", 13),
        ("?s", 26),
        ("?s", 27),
        ("DESC(?s)", 1),
        ("DESC(?s)", 13),
        ("DESC(?s) LIMIT 17 OFFSET 2", 3),
        ("?s LIMIT 17 OFFSET 2", 4),
    ] {
        let query = GraphQuery::parse(
            &format!("SELECT DISTINCT ?s {{ ?s :name 'shared' }} ORDER BY {order}"),
            &limits,
        )?;
        let pagination = Pagination::new(page, 5, 0);
        let mut window = query.ordered_symbol_name(&pagination).expect("name window");
        let mut dataset = GraphDataset::builder(limits);
        VISITED.set(0);
        let before = rift_index::WorkspaceIndex::name_entries_read();
        input.project_name_window(
            &reads,
            &mut window,
            &mut dataset,
            &cancellation,
            std::time::Instant::now() + Duration::from_secs(60),
        )?;
        let visited = rift_index::WorkspaceIndex::name_entries_read() - before + VISITED.get();
        // Two searches for the name, one split at the file module, page and byte endpoints.
        assert!(
            visited <= 40,
            "{order} page {page} visited {visited} entries"
        );
        let mut reference = query.ordered_symbol_name(&pagination).expect("reference");
        let mut expected = Vec::new();
        for i in 0..ids.len() {
            let id = &ids[if window.descending {
                ids.len() - 1 - i
            } else {
                i
            }];
            if reference.project(id, false, false) {
                expected.push(vec![Some(GraphTerm::Iri(id.clone()))]);
            }
        }
        assert_eq!(window.total, reference.total);
        assert_eq!(window.rows(), reference.rows());
        assert_eq!(window.omitted_bytes, reference.omitted_bytes);
        let Ok(GraphAnswer::Solutions(table)) = dataset
            .build()
            .evaluate(&query.without_slice(), &cancellation)?
        else {
            panic!("expected solutions");
        };
        assert_eq!(table.rows, expected, "{order} page {page}");
    }
    Ok(())
}

#[test]
fn ordered_name_tracks_added_and_deleted_declarations() -> Result<(), Box<dyn std::error::Error>> {
    use crate::overlay_fixture::LinkedWorktree;
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, QueryCancellation,
    };

    let tree = LinkedWorktree::new(&[
        ("pkg/moved.py", None),
        ("pkg/renamed.py", Some("def moved():\n    return 4\n")),
    ])?;
    let limits = GraphLimits::default();
    let query = GraphQuery::parse(
        "SELECT DISTINCT ?s { ?s :name 'moved' } ORDER BY ?s",
        &limits,
    )?;
    let cancellation = QueryCancellation::new();
    let page = |reads: &ReadService| -> Result<_, RiftError> {
        let mut window = query
            .ordered_symbol_name(&Pagination::new(1, 5, 0))
            .expect("window");
        let mut dataset = GraphDataset::builder(limits);
        captured_input(reads).project_name_window(
            reads,
            &mut window,
            &mut dataset,
            &cancellation,
            std::time::Instant::now() + Duration::from_secs(60),
        )?;
        let Ok(GraphAnswer::Solutions(table)) = dataset.build().evaluate(&query, &cancellation)?
        else {
            panic!("expected symbols");
        };
        assert_eq!(window.total, 1);
        assert_eq!(table.rows.len(), 1);
        Ok(table.rows)
    };
    assert_eq!(page(&tree.overlay()?)?, page(&tree.whole()?)?);
    Ok(())
}

#[test]
fn ordered_name_skips_unrelated_changes_in_a_linked_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::overlay_fixture::LinkedWorktree;
    use rift_search::sparql::{GraphDataset, GraphLimits, GraphQuery, QueryCancellation};

    let tree = LinkedWorktree::new(&[("pkg/gone.py", None)])?;
    let source = (0..1000)
        .map(|n| format!("export function item{n}() {{}}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(tree.whole()?.index().root().join("added.js"), source)?;
    let reads = tree.overlay()?;
    reads.prepare_reads();
    let input = captured_input(&reads);
    let limits = GraphLimits::default();
    for (name, total) in [("absent", 0), ("item999", 1), ("gone", 0), ("held", 1)] {
        let query = GraphQuery::parse(
            &format!("SELECT DISTINCT ?s {{ ?s :name '{name}' }} ORDER BY ?s"),
            &limits,
        )?;
        let mut window = query
            .ordered_symbol_name(&Pagination::new(1, 5, 0))
            .expect("name window");
        let before = rift_index::WorkspaceIndex::name_entries_read();
        VISITED.set(0);
        input.project_name_window(
            &reads,
            &mut window,
            &mut GraphDataset::builder(limits),
            &QueryCancellation::new(),
            std::time::Instant::now() + Duration::from_secs(60),
        )?;
        let visited = rift_index::WorkspaceIndex::name_entries_read() - before + VISITED.get();
        assert_eq!(window.total, total, "{name}");
        assert!(visited <= 40, "{name} visited {visited} entries");
    }
    Ok(())
}
