//! Static passes cut by the work budget at every step keep only edges the complete pass
//! also finds.

use std::collections::BTreeSet;

use super::{WORK_MAX, resolution, target};
use crate::static_resolution::StaticResolution;

/// Each resolved occurrence as its unit, start, end, role and target.
fn rows(result: &StaticResolution) -> BTreeSet<(String, u64, u64, String, String)> {
    result
        .occurrences
        .iter()
        .map(|occurrence| {
            let range = occurrence.binding.range();
            (
                occurrence.binding.unit().to_string(),
                range.start(),
                range.end(),
                format!("{:?}", occurrence.role),
                target(occurrence).to_owned(),
            )
        })
        .collect()
}

/// Resolves the fixture under every budget from none to the first that completes, and
/// returns how many budgets ended the pass early.
fn sweep(language: &str, sources: &[(&str, &str)]) -> usize {
    let complete = resolution(language, sources, &[], WORK_MAX);
    assert!(!complete.exhausted);
    let expected = rows(&complete);
    assert!(!expected.is_empty());
    for work_max in 0..WORK_MAX {
        let bounded = resolution(language, sources, &[], work_max);
        if !bounded.exhausted {
            assert_eq!(rows(&bounded), expected, "work_max={work_max}");
            return work_max;
        }
        let found = rows(&bounded);
        assert!(
            found.is_subset(&expected),
            "work_max={work_max}: {:?}",
            found.difference(&expected).collect::<Vec<_>>()
        );
    }
    panic!("no budget below {WORK_MAX} completes the pass");
}

#[test]
fn typescript_declaration_passes_cut_at_any_budget_keep_complete_edges() {
    let sources = [
        (
            "shapes.d.ts",
            "declare namespace Shapes {\n  export function area(): number;\n  export interface Box { size: number }\n}\nexport type Size = Shapes.Box['size'];\n",
        ),
        (
            "color.ts",
            "export enum Color { Red, Blue }\nexport type Pick = Color.Red;\nexport function paint(color: Color.Blue) { return color; }\n",
        ),
        (
            "types.d.ts",
            "export type Box = import('./shapes').Size;\nexport type Keys = { one: number }['one'];\n",
        ),
        (
            "broken.d.ts",
            "export declare function lost(): void;\nexport declare const value: number;\nexport { lost as found };\nexport {\n",
        ),
    ];
    assert!(sweep("typescript", &sources) > sources.len());
}

#[test]
fn javascript_passes_cut_at_any_budget_keep_complete_edges() {
    let sources = [(
        "main.mjs",
        "function make() { return { first: 1, second: 2 }; }\nconst { first, second } = make();\nfunction write() { var count = () => 1; var count = () => 2; count = null; return count(); }\nexport function read() { write(); return first + second; }\n",
    )];
    assert!(sweep("javascript", &sources) > 1);
}
