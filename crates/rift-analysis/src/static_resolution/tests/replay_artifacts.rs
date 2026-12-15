//! Stored replay rows of dependency targets, local contributions and assigned members.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_core::ProjectPath;

use super::{
    ParsedSource, WORK_MAX, parse_sources, parse_sources_with_keys, resolution_from_parsed,
    resolve_unshared,
};
use crate::static_resolution::StaticResolution;

const SOURCES: [(&str, &str); 2] = [
    (
        "main.ts",
        "import { z } from \"zod\";\n\
         const made = missing();\n\
         export function build(box: Box) {\n  \
             z.string();\n  box.open();\n  made.run();\n  made.value;\n  \
             function inner() {}\n  inner();\n}\n\
         interface Box { open(): void; }\n",
    ),
    ("other.ts", "export function other() {}\n"),
];
const PACKAGE: [(&str, &str); 1] = [(
    "package.json",
    "{\"name\":\"app\",\"dependencies\":{\"zod\":\"^4\"}}",
)];

type Artifacts = BTreeMap<ProjectPath, (Arc<str>, Vec<u8>)>;

fn pass(parsed: &[ParsedSource], artifacts: Option<&Artifacts>) -> StaticResolution {
    resolution_from_parsed(
        "typescript",
        &SOURCES,
        &PACKAGE,
        WORK_MAX,
        parsed,
        &|graph, documents, namespace, budget| match artifacts {
            Some(artifacts) => crate::static_resolution::resolve_reusing_with_artifacts(
                graph,
                documents,
                &[],
                namespace,
                budget,
                None,
                &|path, context| {
                    let (held, bytes) = artifacts.get(path)?;
                    (held.as_ref() == context.as_ref()).then(|| Arc::from(bytes.as_slice()))
                },
            ),
            None => crate::static_resolution::resolve_reusing(
                graph,
                documents,
                &[],
                namespace,
                budget,
                None,
            ),
        },
    )
}

/// Restores every row from `artifacts` after a restart and compares it with a cold pass.
fn restored_rows(artifacts: &Artifacts, keys: &[rift_core::FileKey]) -> usize {
    let parsed = parse_sources_with_keys(&SOURCES, keys);
    let mut restored = pass(&parsed, Some(artifacts));
    let cold = resolution_from_parsed(
        "typescript",
        &SOURCES,
        &PACKAGE,
        WORK_MAX,
        &parsed,
        &resolve_unshared,
    );
    let replay = restored.replay.take().expect("new replay");
    assert_eq!(format!("{restored:?}"), format!("{cold:?}"));
    replay.restored
}

/// Encodes every row of a first pass, with that pass.
fn stored_rows() -> (StaticResolution, Artifacts, Vec<rift_core::FileKey>) {
    let parsed = parse_sources(&SOURCES);
    let mut initial = pass(&parsed, None);
    let replay = initial.replay.take().expect("retained replay");
    let artifacts = parsed
        .iter()
        .map(|(path, _)| {
            (
                path.clone(),
                replay.encode_path(path, None).expect("checked row"),
            )
        })
        .collect::<Artifacts>();
    let keys = parsed
        .iter()
        .map(|(_, facts)| facts.source_identity().expect("captured file").clone())
        .collect();
    (initial, artifacts, keys)
}

#[test]
fn dependency_and_assigned_member_rows_restore_after_restart() {
    let (initial, artifacts, keys) = stored_rows();
    assert!(
        initial
            .external
            .iter()
            .any(|occurrence| occurrence.target.as_str()
                == "rift://symbol/npm/zod/~/typescript/zod#z/string"),
        "{:?}",
        initial.external
    );
    assert_eq!(restored_rows(&artifacts, &keys), SOURCES.len());

    // A stored dependency target that is no symbol FQDN refuses only its own row.
    let main = ProjectPath::new("main.ts").expect("fixture path");
    let text = String::from_utf8(artifacts[&main].1.clone()).expect("textual row");
    assert!(text.contains("rift://symbol/npm/zod/~/typescript/zod#z/string"));
    let mut damaged = artifacts.clone();
    damaged.insert(
        main.clone(),
        (
            Arc::clone(&artifacts[&main].0),
            text.replace(
                "rift://symbol/npm/zod/~/typescript/zod#z/string",
                "rift://symbol/npm/zod/~/typescript/zod#",
            )
            .into_bytes(),
        ),
    );
    assert_eq!(restored_rows(&damaged, &keys), SOURCES.len() - 1);
}
