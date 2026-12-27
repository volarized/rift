//! Deferred Rust passes that run on several workers before their turns.

use std::sync::Arc;

use super::{
    ParsedSource, parse_sources, resolution_from_parsed, resolve_rust_shared, resolve_unshared,
    target,
};
use crate::static_resolution::{
    PIECE_SITES, StaticOccurrence, StaticReplay, StaticResolution, WHOLE_SITES_MAX, replay::Replay,
    resolve_by,
};
use rift_core::{ProjectPath, ReferenceRole};
use rift_protocol::read::EdgeKind;

const MANIFEST: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = 'ahead'\nversion = '0.1.0'\n",
);

/// How the passes run: at most so many before their turns, and on so many workers.
type Order = (usize, usize);

/// Every pass in its turn.
const IN_TURN: Order = (1, 1);
/// Groups that end within a round of turns, and one that holds all of them.
const AHEAD: [Order; 4] = [(3, 1), (3, 4), (128, 1), (128, 4)];

/// A package with a library and a binary that both hold `src/shared.rs`, and with textual
/// macros, exported ones, imports of them, and locals.
fn package() -> Vec<(String, String)> {
    const FILES: usize = 12;
    let modules = (0..FILES).map(|file| format!("pub mod f{file};\n"));
    let root = "mod leaf;\nmod shared;\n\
                macro_rules! twice { ($e:expr) => { $e; $e }; }\n\
                #[macro_export]\nmacro_rules! shout { () => {}; }\n\
                pub fn root() { let local = 1; let _ = local; twice!(leaf::run()); shared::both(); }\n";
    let mut texts = vec![
        ("src/lib.rs".to_owned(), modules.collect::<String>() + root),
        (
            "src/main.rs".to_owned(),
            "mod shared;\nfn main() { let local = 1; let _ = local; shared::both(); }\n".to_owned(),
        ),
        (
            "src/shared.rs".to_owned(),
            "pub fn both() { let value = 1; let _ = value; self::inner::run(); }\n\
             mod inner { pub fn run() {} }\n"
                .to_owned(),
        ),
        (
            "src/leaf.rs".to_owned(),
            "use crate::shout;\npub fn run() { let value = 2; let _ = value; shout!(); }\n"
                .to_owned(),
        ),
    ];
    texts.extend((0..FILES).map(|file| {
        let next = (file + 1) % FILES;
        let text = format!(
            "use crate::shout;\nmacro_rules! own {{ () => {{}}; }}\n\
             pub fn run() {{ let value = {file}; let _ = value; own!(); shout!(); \
             crate::shout!(); crate::leaf::run(); crate::f{next}::run(); }}\n"
        );
        (format!("src/f{file}.rs"), text)
    }));
    texts
}

fn borrowed(texts: &[(String, String)]) -> Vec<(&str, &str)> {
    let texts = texts.iter();
    texts
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect()
}

/// Runs `run` in a pool of so many workers.
pub(super) fn with_workers<R: Send>(workers: usize, run: impl FnOnce() -> R + Send) -> R {
    #[cfg(feature = "parallel")]
    {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(workers);
        pool.build().expect("a pool of workers").install(run)
    }
    #[cfg(not(feature = "parallel"))]
    {
        let _ = workers;
        run()
    }
}

/// Resolves `sources` after `previous` with at most `maximum` bytes for what is kept.
/// Returns the result written out, and what is kept.
fn resolve_in(
    (ahead, workers): Order,
    (sources, parsed): (&[(&str, &str)], &[ParsedSource]),
    previous: Option<&StaticReplay>,
    maximum: usize,
) -> (String, Arc<StaticReplay>) {
    with_workers(workers, || {
        let mut resolution = resolution_from_parsed(
            "rust",
            sources,
            &[MANIFEST],
            parsed,
            &|graph, documents, namespace| {
                resolve_by(
                    graph,
                    (documents, &[]),
                    namespace,
                    |index, work, resolution| {
                        let succession = previous
                            .map(|previous| previous.succession(index, &[]))
                            .unwrap_or_default();
                        let mut replay =
                            Replay::new(index, namespace, &[], previous, None, succession);
                        replay.set_retained_bytes_max(maximum);
                        replay.set_rust_ahead_max(ahead);
                        index.resolve_files_using(work, resolution, Some(replay));
                    },
                )
            },
        );
        let replay = resolution.replay.take().expect("a retained replay");
        (format!("{resolution:?}"), replay)
    })
}

/// The passes held of each file and those settled, and what everything is charged.
type Kept = (Vec<(Vec<usize>, Vec<usize>)>, (usize, usize, usize));

fn kept(sources: &[(&str, &str)], replay: &StaticReplay) -> Kept {
    let paths = sources.iter().map(|(path, _)| ProjectPath::new(*path));
    let passes = paths.map(|path| replay.passes_over(&path.expect("a fixture path")));
    (passes.collect(), replay.charges())
}

#[test]
fn rust_passes_ahead_of_their_turns_leave_the_same_result_and_record() {
    let texts = package();
    let sources = borrowed(&texts);
    let parsed = parse_sources(&sources);
    let input = (sources.as_slice(), parsed.as_slice());
    let complete =
        resolution_from_parsed("rust", &sources, &[MANIFEST], &parsed, &resolve_unshared);
    let (first, held) = resolve_in(IN_TURN, input, None, usize::MAX);
    assert_eq!(first, format!("{complete:?}"));
    assert_eq!(held.rust_passes_ahead, 0);

    // Another declaration in the file that all others call.
    let mut edited = texts.clone();
    edited[3].1 = "use crate::shout;\npub fn other() {}\npub fn walk() { shout!(); }\n".to_owned();
    let edited = borrowed(&edited);
    let mut parsed_again = parsed.clone();
    parsed_again[3] = parse_sources(&edited[3..4]).remove(0);
    let input_again = (edited.as_slice(), parsed_again.as_slice());
    let complete = resolution_from_parsed(
        "rust",
        &edited,
        &[MANIFEST],
        &parsed_again,
        &resolve_unshared,
    );
    let (second, held_again) = resolve_in(IN_TURN, input_again, Some(&held), usize::MAX);
    assert_eq!(second, format!("{complete:?}"));

    for order in AHEAD {
        let (result, replay) = resolve_in(order, input, None, usize::MAX);
        assert_eq!(result, first, "{order:?}");
        assert!(replay.rust_passes_ahead > 0, "{order:?}");
        assert_eq!(kept(&sources, &replay), kept(&sources, &held), "{order:?}");

        let (result, replay) = resolve_in(order, input_again, Some(&held), usize::MAX);
        assert_eq!(result, second, "{order:?}: after an edit");
        assert_eq!(
            kept(&edited, &replay),
            kept(&edited, &held_again),
            "{order:?}: after an edit"
        );
    }
}

/// A library whose `src/many.rs` several workers share. A file of its own declares what the
/// last call, the last import, the last parameter type and the last declaration there name.
/// Nothing else there leads to that file: a glob binds no name that is resolved by itself,
/// and an `impl` without a trait has no edge to one. It names nothing of `src/apart.rs`.
fn large() -> Vec<(String, String)> {
    let several = (0..=PIECE_SITES).map(|site| {
        format!(
            "use crate::other::run as run{site};\n\
             pub fn takes{site}(_: crate::other::Held) {{}}\n"
        )
    });
    let calls = "crate::other::run(); ".repeat(WHOLE_SITES_MAX);
    let many = format!(
        "{}use crate::imported::Kind::*;\n\
         pub fn many(_: crate::named::Held) {{ {calls}crate::called::run(); }}\n\
         impl crate::declared::Own {{ pub fn step(&self) {{}} }}\n",
        several.collect::<String>()
    );
    let root = "pub mod apart;\npub mod called;\npub mod declared;\npub mod imported;\n\
                pub mod many;\npub mod named;\npub mod other;\n";
    let texts = [
        ("src/lib.rs", root),
        ("src/many.rs", many.as_str()),
        ("src/other.rs", "pub fn run() {}\npub struct Held;\n"),
        ("src/called.rs", "pub fn run() {}\n"),
        ("src/imported.rs", "pub enum Kind {}\n"),
        ("src/named.rs", "pub struct Held;\n"),
        ("src/declared.rs", "pub type Own = crate::other::Held;\n"),
        ("src/apart.rs", "pub fn alone() {}\n"),
    ];
    texts
        .map(|(path, text)| (path.to_owned(), text.to_owned()))
        .into()
}

/// `parsed` resolved without an earlier publication.
fn resolve_all(parsed: &[ParsedSource]) -> StaticResolution {
    let sources = parsed.iter();
    let sources = sources
        .map(|(path, _, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    resolution_from_parsed("rust", &sources, &[MANIFEST], parsed, &resolve_unshared)
}

/// `parsed` with another text in the file at `at`.
fn with_text(parsed: &[ParsedSource], at: usize, text: &str) -> Vec<ParsedSource> {
    let mut parsed = parsed.to_vec();
    parsed[at] = parse_sources(&[(parsed[at].0.as_str(), text)]).remove(0);
    parsed
}

/// What becomes of `src/many.rs` in the publication after each of the `edits`, as an update of
/// the index makes it: the edited file, whether the earlier result of the large file stays,
/// and whether everything is as without an earlier publication.
fn follow_large<'parsed>(
    parsed: &'parsed [ParsedSource],
    edits: &[(usize, &str)],
) -> Vec<(&'parsed str, bool, bool)> {
    let publish = |parsed: &[ParsedSource], previous| {
        let texts = parsed.iter();
        let texts = texts
            .map(|(path, _, text)| (path.as_str(), Arc::clone(text)))
            .collect::<Vec<_>>();
        resolve_rust_shared(&texts, parsed, MANIFEST, previous)
    };
    // The record names the rows of the first publication, which stays until the last edit.
    let (graph, first) = publish(parsed, None);
    let held = first.replay.as_deref().expect("a retained replay");
    let follow = |&(at, text): &(usize, &str)| {
        let edited = with_text(parsed, at, text);
        let (_, mut next) = publish(&edited, Some((&graph, held)));
        let replay = next.replay.take().expect("a retained replay");
        let stays = replay.holds_same_primary(held, "src/many.rs");
        let is_alike = format!("{next:?}") == format!("{:?}", resolve_all(&edited));
        (parsed[at].0.as_str(), stays, is_alike)
    };
    edits.iter().map(follow).collect()
}

/// Several workers share the sites of a large file, and what each of them reads joins one
/// record: what only the last call, import, type or declaration names runs the file again,
/// and a declaration that nothing there names does not.
#[test]
fn a_large_rust_file_follows_a_declaration_that_one_site_names() {
    type Row = fn(&StaticOccurrence) -> bool;
    fn names(row: &StaticOccurrence, path: &str, name: &str) -> bool {
        let declared = row.target_binding.as_ref();
        declared.is_some_and(|declared| declared.unit().key().as_str() == path)
            && target(row).ends_with(name)
    }
    // The file, its text after the edit, and the row that leads there before.
    let edits: [(usize, &str, Row); 4] = [
        (3, "pub fn walk() {}\n", |row| {
            row.role == ReferenceRole::Call && names(row, "src/called.rs", "run")
        }),
        (4, "pub enum Other {}\n", |row| {
            row.role == ReferenceRole::Import && names(row, "src/imported.rs", "Kind")
        }),
        (5, "pub struct Kept;\n", |row| {
            row.role == ReferenceRole::Type && names(row, "src/named.rs", "Held")
        }),
        (6, "pub type Other = crate::other::Held;\n", |row| {
            let from = row.edge_from.as_ref();
            row.edge_kind == Some(EdgeKind::Contains)
                && names(row, "src/many.rs", "step")
                && from.is_some_and(|from| from.as_str().ends_with("Own"))
        }),
    ];
    let texts = large();
    let parsed = parse_sources(&borrowed(&texts));
    // Whether the large file states such a row.
    let states = |result: &StaticResolution, is_row: Row| {
        let mut rows = result.occurrences.iter();
        rows.any(|row| row.binding.unit().key().as_str() == "src/many.rs" && is_row(row))
    };
    let before = resolve_all(&parsed);
    for (at, text, is_row) in edits {
        let after = resolve_all(&with_text(&parsed, at, text));
        assert!(states(&before, is_row), "{text}");
        assert!(!states(&after, is_row), "{text}");
    }
    let mut edits = edits.map(|(at, text, _)| (at, text)).to_vec();
    edits.push((7, "pub fn other() {}\n"));
    let expected = [
        ("src/called.rs", false, true),
        ("src/imported.rs", false, true),
        ("src/named.rs", false, true),
        ("src/declared.rs", false, true),
        ("src/apart.rs", true, true),
    ];
    for workers in [1, 4] {
        let found = with_workers(workers, || follow_large(&parsed, &edits));
        assert_eq!(found, expected, "{workers} workers: file, stays, is alike");
    }
}

/// The links of a chain take the types of the links before them from each other, also from
/// those of another worker. An edit that changes what the first link returns reaches all of
/// them, and the result is the one of a build from nothing.
#[test]
fn a_large_rust_file_follows_a_type_that_a_whole_chain_passes_on() {
    const LINKS: usize = WHOLE_SITES_MAX + 1;
    let links = (0..LINKS).map(|link| format!("let v{} = v{link}.next();\n", link + 1));
    let many = format!(
        "pub fn many(v0: crate::one::Link) {{\n{}}}\n",
        links.collect::<String>()
    );
    let texts = [
        (
            "src/lib.rs",
            "pub mod apart;\npub mod many;\npub mod one;\npub mod two;\n",
        ),
        ("src/many.rs", many.as_str()),
        (
            "src/one.rs",
            "pub struct Link;\n\
             impl Link { pub fn next(&self) -> crate::two::Link { crate::two::Link } }\n",
        ),
        (
            "src/two.rs",
            "pub struct Link;\n\
             impl Link { pub fn next(&self) -> crate::one::Link { crate::one::Link } }\n",
        ),
        ("src/apart.rs", "pub fn alone() {}\n"),
    ];
    // How many links lead to the type of each file.
    let found = |parsed: &[ParsedSource]| {
        let result = resolve_all(parsed);
        ["src/one.rs", "src/two.rs"].map(|path| {
            let calls = result.occurrences.iter().filter(|row| {
                let declared = row.target_binding.as_ref();
                row.role == ReferenceRole::Call
                    && row.binding.unit().key().as_str() == "src/many.rs"
                    && declared.is_some_and(|declared| declared.unit().key().as_str() == path)
            });
            calls.count()
        })
    };
    let parsed = parse_sources(&texts);
    let itself = "pub struct Link;\nimpl Link { pub fn next(&self) -> Link { Link } }\n";
    let nothing = "pub struct Link;\nimpl Link { pub fn next(&self) {} }\n";
    assert_eq!(found(&parsed), [LINKS.div_ceil(2), LINKS / 2]);
    assert_eq!(found(&with_text(&parsed, 2, itself)), [LINKS, 0]);
    assert_eq!(found(&with_text(&parsed, 3, nothing)), [1, 1]);

    let edits = [(2, itself), (3, nothing), (4, "pub fn other() {}\n")];
    let expected = [
        ("src/one.rs", false, true),
        ("src/two.rs", false, true),
        ("src/apart.rs", true, true),
    ];
    for workers in [1, 4] {
        let found = with_workers(workers, || follow_large(&parsed, &edits));
        assert_eq!(found, expected, "{workers} workers: file, stays, is alike");
    }
}

/// Each result is charged in the turn of its pass, so the budget ends at the same pass.
#[test]
fn rust_passes_ahead_of_their_turns_meet_the_budget_where_they_would_in_turn() {
    let texts = package();
    let sources = borrowed(&texts);
    let parsed = parse_sources(&sources);
    let input = (sources.as_slice(), parsed.as_slice());
    let (complete, full) = resolve_in(IN_TURN, input, None, usize::MAX);
    let (passes, answers, base) = full.charges();
    let maximum = base + answers + passes / 2;
    for previous in [None, Some(full.as_ref())] {
        let (result, held) = resolve_in(IN_TURN, input, previous, maximum);
        assert_eq!(result, complete);
        let expected = kept(&sources, &held);
        assert_ne!(
            expected.0,
            kept(&sources, &full).0,
            "not every pass has room"
        );
        for order in AHEAD {
            let (result, replay) = resolve_in(order, input, previous, maximum);
            assert_eq!(result, complete, "{order:?}");
            assert!(
                previous.is_some() || replay.rust_passes_ahead > 0,
                "{order:?}"
            );
            assert_eq!(kept(&sources, &replay), expected, "{order:?}");
        }
    }
}

/// With a full budget a result after an edit can displace a held one, which then runs again
/// in a turn between those of the passes that wait.
#[test]
fn rust_passes_ahead_of_their_turns_displace_the_held_ones_they_would_in_turn() {
    let texts = package();
    let sources = borrowed(&texts);
    let parsed = parse_sources(&sources);
    let input = (sources.as_slice(), parsed.as_slice());
    let (_, full) = resolve_in(IN_TURN, input, None, usize::MAX);
    let (passes, answers, base) = full.charges();

    // Two files with others between them have more to do now.
    let mut edited = texts.clone();
    for file in [5, 9] {
        let more = "crate::leaf::run(); shout!(); ".repeat(8);
        edited[file].1 = edited[file]
            .1
            .replace("own!(); ", &format!("own!(); {more}"));
    }
    let edited = borrowed(&edited);
    let parsed = parse_sources(&edited);
    let input_again = (edited.as_slice(), parsed.as_slice());
    let complete = resolution_from_parsed("rust", &edited, &[MANIFEST], &parsed, &resolve_unshared);
    for eighths in 1..8 {
        let maximum = base + answers + passes * eighths / 8;
        let (_, held) = resolve_in(IN_TURN, input, None, maximum);
        let (result, held_again) = resolve_in(IN_TURN, input_again, Some(&held), maximum);
        assert_eq!(result, format!("{complete:?}"), "{eighths} eighths");
        let expected = kept(&edited, &held_again);
        for order in AHEAD {
            let (result, replay) = resolve_in(order, input_again, Some(&held), maximum);
            assert_eq!(
                result,
                format!("{complete:?}"),
                "{order:?}, {eighths} eighths"
            );
            assert_eq!(
                kept(&edited, &replay),
                expected,
                "{order:?}, {eighths} eighths"
            );
        }
    }
}
