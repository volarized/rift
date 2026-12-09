//! Retained replay material: declaration tables and the bounded ECMAScript tier.

use std::fmt::Write as _;

use rift_core::ProjectPath;

use std::sync::Arc;

use super::{
    ParsedSource, WORK_MAX, calls, parse_sources, resolution_from_parsed, resolve_replayed,
    resolve_rust_shared, resolve_unshared,
};

/// The ECMAScript tier keeps at most this many charged bytes.
const TIER_BYTES_MAX: usize = 8 * 1024 * 1024;

fn leaf_module() -> String {
    let mut leaf = String::new();
    for suffix in 0..40 {
        writeln!(
            &mut leaf,
            "export function leaf{suffix}(value: number) {{ return value; }}"
        )
        .expect("a string accepts formatted text");
    }
    leaf
}

#[test]
fn a_held_declaration_table_counts_once_in_the_retained_size() {
    let leaf = leaf_module();
    let sources = [
        (
            "run.ts",
            "import { leaf3 } from './leaf.js'; export function run() { leaf3(1); }",
        ),
        ("leaf.ts", leaf.as_str()),
    ];
    let parsed = parse_sources(&sources);
    let result = resolve_replayed(&sources, &parsed, WORK_MAX, None);
    let replay = result.replay.as_deref().expect("retained lookup tables");
    let (total, beside, tables) = replay.retained_beside_declarations();
    assert!(tables > 0, "the pass keeps the leaf's declaration table");
    // Each table is an `Arc` allocation: its value and the two reference counts at least.
    let table_bytes = std::mem::size_of::<crate::static_resolution::declarations::Declarations>()
        + 2 * std::mem::size_of::<usize>();
    assert!(
        total >= beside + tables * table_bytes,
        "total={total} beside={beside} tables={tables}"
    );
}

fn path(name: &str) -> ProjectPath {
    ProjectPath::new(name).expect("fixture path")
}

#[test]
fn the_ecmascript_tier_releases_its_weakest_passes_at_its_byte_bound() {
    let calls = "leaf();".repeat(12);
    let busy = format!("function leaf() {{}} export function run() {{ {calls} }}");
    let sources = [
        (
            "main.ts",
            "function leaf() {} export function run() { leaf(); }",
        ),
        ("busy.ts", busy.as_str()),
    ];
    let parsed = parse_sources(&sources);
    let result = resolve_replayed(&sources, &parsed, WORK_MAX, None);
    let replay = result.replay.as_deref().expect("retained primary passes");
    let charge = |source| replay.ecmascript_tier_keeps(&[(path("p"), source)]).1;
    let (small, large) = (charge("main.ts"), charge("busy.ts"));
    assert!(small > 0 && large > small, "small={small} large={large}");

    // Enough equal passes to cross the bound twice; ranks differ only by path.
    let count = 2 * TIER_BYTES_MAX / small + 2;
    let offered = (0..count)
        .map(|index| (path(&format!("p{index:08}")), "main.ts"))
        .collect::<Vec<_>>();
    let (kept, bytes) = replay.ecmascript_tier_keeps(&offered);
    assert!(bytes <= TIER_BYTES_MAX, "bytes={bytes}");
    assert!(kept.len() < count);
    assert_eq!(kept.len() * small, bytes);
    // Later paths rank higher, so the tier holds the last passes it was offered.
    let last = offered[count - kept.len()..]
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    assert_eq!(kept, last);
    // Once full, a pass ranked below every held one is refused rather than admitted.
    let mut descending = offered.clone();
    descending.reverse();
    let (refused, refused_bytes) = replay.ecmascript_tier_keeps(&descending);
    assert_eq!((refused, refused_bytes), (last, bytes));

    // A pass of another size releases weaker passes until its own bytes fit, or stays out.
    for (fill, unit, newcomer, added) in [
        ("main.ts", small, "busy.ts", large),
        ("busy.ts", large, "main.ts", small),
    ] {
        let mut offered = (0..=TIER_BYTES_MAX / unit)
            .map(|index| (path(&format!("p{index:08}")), fill))
            .collect::<Vec<_>>();
        offered.push((path("q"), newcomer));
        let (kept, bytes) = replay.ecmascript_tier_keeps(&offered);
        assert!(bytes <= TIER_BYTES_MAX, "bytes={bytes}");
        let fills = kept.iter().filter(|kept| **kept != path("q")).count();
        let held = if kept.len() > fills { added } else { 0 };
        assert_eq!(bytes, fills * unit + held, "{fill} then {newcomer}");
    }
}

#[test]
fn a_body_edit_recomputes_the_file_and_its_readers_only() {
    const MANIFEST: (&str, &str) = (
        "Cargo.toml",
        "[package]\nname = 'shift'\nversion = '0.1.0'\n",
    );
    // Each module file reads its `mod` declaration in the crate root, so the edited file is
    // a leaf module rather than the root.
    const ROOT: &str = "mod edited;\nmod other;\nmod reader;\n";
    const EDITED: &str = "pub fn first() -> u8 {\n    1\n}\n\npub fn second() -> u8 {\n    2\n}\n";
    // Reads `second`, which lies below the edit, so its position moves.
    const READER: &str = "pub fn read() -> u8 {\n    crate::edited::second()\n}\n";
    // Reads nothing of the edited file.
    const OTHER: &str =
        "fn helper() -> u8 {\n    3\n}\n\npub fn alone() -> u8 {\n    helper()\n}\n";
    const PATHS: [&str; 4] = [
        "src/lib.rs",
        "src/edited.rs",
        "src/reader.rs",
        "src/other.rs",
    ];
    fn sources<'text>(texts: &'text [(&str, Arc<String>)]) -> Vec<(&'text str, &'text str)> {
        texts
            .iter()
            .map(|(path, text)| (*path, text.as_str()))
            .collect()
    }
    let texts = |edited: &Arc<String>, rest: &[Arc<String>; 3]| {
        [
            (PATHS[0], Arc::clone(&rest[0])),
            (PATHS[1], Arc::clone(edited)),
            (PATHS[2], Arc::clone(&rest[1])),
            (PATHS[3], Arc::clone(&rest[2])),
        ]
    };
    // Every file but the edited one keeps its text and facts; the edited one gains a call.
    let rest = [ROOT, READER, OTHER].map(|text| Arc::new(text.to_owned()));
    let library = Arc::new(EDITED.to_owned());
    let edited = Arc::new(EDITED.replacen("    1\n", "    second();\n    1\n", 1));
    let before = texts(&library, &rest);
    let after = texts(&edited, &rest);
    let parsed_before: Vec<ParsedSource> = parse_sources(&sources(&before));
    let mut parsed_after = parsed_before.clone();
    parsed_after[1] = parse_sources(&sources(&after[1..2])).remove(0);

    // The earlier publication stays held while the next one builds, as the server holds it.
    let first = resolve_rust_shared(&before, &parsed_before, MANIFEST, None);
    let held = first.replay.as_deref().expect("retained Rust passes");
    for path in [PATHS[0], PATHS[2], PATHS[3]] {
        assert!(held.holds_primary(path), "{path}");
    }

    let mut warm = resolve_rust_shared(&after, &parsed_after, MANIFEST, Some(held));
    let cold = resolution_from_parsed(
        "rust",
        &sources(&after),
        &[MANIFEST],
        WORK_MAX,
        &parsed_after,
        &resolve_unshared,
    );
    let replay = warm.replay.take().expect("retained Rust passes");
    assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
    let reads_edited = calls(&cold, PATHS[2]).any(|occurrence| {
        occurrence
            .target_binding
            .as_ref()
            .is_some_and(|binding| binding.unit().key().as_str() == PATHS[1])
    });
    assert!(reads_edited, "the reader calls into the edited file");

    // The edited file and its reader run again; the root and the other file are replayed.
    let counts = (
        replay.shifted_rust,
        replay.recomputed_rust,
        replay.reused_rust,
    );
    assert_eq!(counts, (1, 2, 2), "(shifted, recomputed, reused)");
    assert!(replay.holds_same_primary(held, PATHS[0]));
    assert!(replay.holds_same_primary(held, PATHS[3]));
    assert!(!replay.holds_same_primary(held, PATHS[2]));
}
