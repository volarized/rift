//! Retained replay material: declaration tables and the bounded ECMAScript tier.

use std::fmt::Write as _;

use rift_core::ProjectPath;

use super::{WORK_MAX, parse_sources, resolve_replayed};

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
