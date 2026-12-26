//! Stored replay rows of dependency targets, local contributions and assigned members.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_core::ProjectPath;

use super::{
    ParsedSource, parse_sources, parse_sources_with_keys, resolution_from_parsed, resolve_unshared,
};
use crate::static_resolution::StaticResolution;

const SOURCES: [(&str, &str); 3] = [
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
    // The property a type selects and the members `keyof` names join in later stages.
    (
        "types.d.ts",
        "export interface Plain { safe: number; }\n\
         export type Earlier = Plain[\"safe\"];\n\
         export interface Routes { one: { response: number }; two: { response: string }; }\n\
         export type Result<R extends keyof Routes> = Routes[R][\"response\"];\n",
    ),
];
const PACKAGE: [(&str, &str); 1] = [(
    "package.json",
    "{\"name\":\"app\",\"dependencies\":{\"zod\":\"^4\"}}",
)];

type Artifacts = BTreeMap<ProjectPath, crate::StaticReplayArtifact>;

fn pass(parsed: &[ParsedSource], artifacts: Option<&Artifacts>) -> StaticResolution {
    resolution_from_parsed(
        "typescript",
        &SOURCES,
        &PACKAGE,
        parsed,
        &|graph, documents, namespace| match artifacts {
            Some(artifacts) => crate::static_resolution::resolve_reusing_with_artifacts(
                graph,
                documents,
                &[],
                namespace,
                None,
                &|path, context| {
                    artifacts
                        .get(path)
                        .filter(|row| row.context.as_ref() == context.as_ref())
                        .map(|row| Arc::clone(&row.bytes))
                },
            ),
            None => {
                crate::static_resolution::resolve_reusing(graph, documents, &[], namespace, None)
            }
        },
    )
}

/// Restores every row from `artifacts` after a restart and compares it with a cold pass.
fn restored_rows(artifacts: &Artifacts, keys: &[rift_core::FileKey]) -> usize {
    let parsed = parse_sources_with_keys(&SOURCES, keys);
    let mut restored = pass(&parsed, Some(artifacts));
    let cold = resolution_from_parsed("typescript", &SOURCES, &PACKAGE, &parsed, &resolve_unshared);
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
        .map(|(path, _, _)| {
            (
                path.clone(),
                replay.encode_path(path, None).expect("checked row"),
            )
        })
        .collect::<Artifacts>();
    let keys = parsed
        .iter()
        .map(|(_, facts, _)| facts.source_identity().expect("captured file").clone())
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
                == "rift://symbol/typescript/zod#z/string"),
        "{:?}",
        initial.external
    );
    assert_eq!(restored_rows(&artifacts, &keys), SOURCES.len());

    // A stored dependency target that is no symbol address refuses only its own row.
    let main = ProjectPath::new("main.ts").expect("fixture path");
    let text = String::from_utf8(artifacts[&main].bytes.to_vec()).expect("textual row");
    assert!(text.contains("rift://symbol/typescript/zod#z/string"));
    let mut damaged = artifacts.clone();
    damaged.insert(
        main.clone(),
        crate::StaticReplayArtifact {
            bytes: Arc::from(
                text.replace(
                    "rift://symbol/typescript/zod#z/string",
                    "rift://symbol/typescript/zod#%",
                )
                .into_bytes(),
            ),
            ..artifacts[&main].clone()
        },
    );
    assert_eq!(restored_rows(&damaged, &keys), SOURCES.len() - 1);
}

#[test]
fn stored_source_keys_require_the_current_placement_and_binding_admission() {
    let (_, artifacts, keys) = stored_rows();
    let main = ProjectPath::new("main.ts").expect("fixture path");
    let bytes = &artifacts[&main].bytes;
    let header = bytes
        .iter()
        .position(|byte| *byte == b'{')
        .expect("payload");
    let original: serde_json::Value = serde_json::from_slice(&bytes[header..]).expect("artifact");
    for member in ["placement", "package_binding_admission"] {
        let mut row = original.clone();
        match member {
            "placement" => {
                row["source"][member][2] = "rift://source?namespace=local&path=other.ts".into();
            }
            _ => row["source"][member]
                .as_array_mut()
                .expect("admissions")
                .push(true.into()),
        }
        let mut changed = bytes[..header].to_vec();
        serde_json::to_writer(&mut changed, &row).expect("encode artifact");
        let mut supplied = artifacts.clone();
        supplied.insert(
            main.clone(),
            crate::StaticReplayArtifact {
                bytes: changed.into(),
                ..artifacts[&main].clone()
            },
        );
        assert_eq!(
            restored_rows(&supplied, &keys),
            SOURCES.len() - 1,
            "{member}"
        );
    }
}

/// The later stages of a file are stored with it. Stages that do not divide the stored rows
/// refuse only their own file.
#[test]
fn stored_stages_divide_the_stored_rows_exactly() {
    const FIRST: &str = "\"steps\":[{\"stage\":\"PropertySelectors\",\"rows\":";
    let (_, artifacts, keys) = stored_rows();
    let types = ProjectPath::new("types.d.ts").expect("fixture path");
    let text = String::from_utf8(artifacts[&types].bytes.to_vec()).expect("textual row");
    assert_eq!(text.matches(FIRST).count(), 1, "{text}");
    for (changed, name) in [
        (format!("{FIRST}1"), "more rows than stored"),
        (
            FIRST.replace("PropertySelectors", "ReturnedLocalCalls"),
            "a later stage first",
        ),
    ] {
        let mut supplied = artifacts.clone();
        supplied.insert(
            types.clone(),
            crate::StaticReplayArtifact {
                bytes: Arc::from(text.replace(FIRST, &changed).into_bytes()),
                ..artifacts[&types].clone()
            },
        );
        assert_eq!(restored_rows(&supplied, &keys), SOURCES.len() - 1, "{name}");
    }
}

#[test]
fn a_restored_pass_keeps_its_questions_to_the_package_manifests() {
    const EDITED: [(&str, &str); 1] = [(
        "package.json",
        "{\"name\":\"app\",\"dependencies\":{\"zod\":\"npm:zod-next@^4\"}}",
    )];
    let (_, artifacts, keys) = stored_rows();
    let parsed = parse_sources_with_keys(&SOURCES, &keys);
    let restored = pass(&parsed, Some(&artifacts));
    let restored = restored.replay.as_deref().expect("restored replay");
    assert_eq!(restored.restored, SOURCES.len());
    let mut edited = resolution_from_parsed(
        "typescript",
        &SOURCES,
        &EDITED,
        &parsed,
        &|graph, documents, namespace| {
            crate::static_resolution::resolve_reusing(
                graph,
                documents,
                &[],
                namespace,
                Some(restored),
            )
        },
    );
    let cold = resolution_from_parsed("typescript", &SOURCES, &EDITED, &parsed, &resolve_unshared);
    let replay = edited.replay.take().expect("new replay");
    assert_eq!(format!("{edited:?}"), format!("{cold:?}"));
    // Only the file that names the dependency runs again.
    assert_eq!(replay.reused, SOURCES.len() - 1);
}
