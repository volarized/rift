//! Text layout of the workspace map.

use rift_protocol::map::WorkspaceMap;
use serde_json::json;

use super::text_of;

#[test]
fn workspace_map_explains_a_configured_text_only_language() {
    let map: WorkspaceMap = serde_json::from_value(json!({
        "revision": "8a4d20bc",
        "languages": [{
            "language": "go", "files": 2, "symbols": 0, "enabled": true,
            "include": ["**/*.go"], "execution": false, "syntax": false,
            "lsp": {"process": "gopls", "state": "stopped"}
        }],
    }))
    .expect("map");
    assert_eq!(
        text_of(&map).expect("map renders"),
        concat!(
            "workspace map\nlanguages:\n",
            "\tgo: 2 files | 0 symbols\n",
            "\t\tinclude: **/*.go\n",
            "\t\tenabled: true\n\t\tsyntax: false\n\t\texecution: false\n",
            "\t\tRift reads go files as text only because no syntax provider is available for this language; use search for their text, or sources with the address of a file\n",
        )
    );
}

#[test]
fn workspace_map_renders_indexed_totals_and_language_settings_together() {
    let map: WorkspaceMap = serde_json::from_value(json!({
        "revision": "8a4d20bc",
        "languages": [{
            "language": "typescript:tsx", "files": 4, "symbols": 12, "enabled": true,
            "include": ["src/**/*.tsx", "examples/**/*.tsx"], "exclude": ["src/generated/**"],
            "execution": false, "syntax": true,
            "lsp": {"process": "typescript:tsx", "state": "ready"}
        }],
        "warnings": [{"code": "global_access_disabled"}],
    }))
    .expect("the map fixture deserializes");
    assert_eq!(
        text_of(&map).expect("map renders"),
        concat!(
            "workspace map\n",
            "languages:\n",
            "\ttypescript:tsx: 4 files | 12 symbols\n",
            "\t\tinclude: src/**/*.tsx, examples/**/*.tsx\n",
            "\t\texclude: src/generated/**\n",
            "\t\tenabled: true\n",
            "\t\tsyntax: true\n",
            "\t\texecution: false\n",
            "\t\tlsp: typescript:tsx | ready\n",
        )
    );
}

#[test]
fn workspace_map_names_every_language_and_collapses_unused_settings() {
    use rift_protocol::map::MapLanguage;
    use rift_protocol::read::Language;

    let mut map: WorkspaceMap = serde_json::from_value(json!({"revision": "3f9a1c2e"}))
        .expect("the map fixture deserializes");
    for index in 0..12 {
        let language = Language::from_identity_segment(&format!("active-{index:02}"))
            .expect("indexed language identity");
        let files = u64::from(index != 11);
        map.languages.push(MapLanguage::indexed(language, files, 1));
    }
    let unused: Vec<String> = (0..12).map(|index| format!("unused-{index:02}")).collect();
    for name in &unused {
        let language = Language::from_identity_segment(name).expect("unused language identity");
        let mut entry = MapLanguage::indexed(language, 0, 0);
        entry.execution = true;
        map.languages.push(entry);
    }
    let text = text_of(&map).expect("map renders");
    for index in 0..11 {
        assert!(text.contains(&format!("\tactive-{index:02}: 1 file | 1 symbol\n")));
    }
    assert!(text.contains("\tactive-11: 0 files | 1 symbol\n"));
    assert!(text.ends_with(&format!(
        "\tunused, but can be configured: [{}]\n",
        unused.join(", ")
    )));
    assert!(!text.contains("execution: true"), "{text}");
}

/// The text names the first symbols of the ranking and counts the other used ones.
#[test]
fn workspace_map_names_the_most_referenced_symbols_and_counts_the_rest() {
    let ranked = |used: u64| -> WorkspaceMap {
        let hubs = (0..used)
            .map(|rank| (rank, used - rank))
            .chain([(used, 0)])
            .map(|(rank, references)| {
                json!({
                    "symbol": format!("rift://symbol/rust/example#used_{rank:02}"),
                    "kind": "function",
                    "references": references,
                })
            })
            .collect::<Vec<_>>();
        let map: WorkspaceMap = serde_json::from_value(json!({
            "revision": "3f9a1c2e", "hubs": hubs, "referenced_symbols": used
        }))
        .expect("the map fixture deserializes");
        crate::resource::CachedMap::from(map).map
    };
    let text = text_of(&ranked(23)).expect("map renders");
    assert!(text.contains("most referenced:\n"), "{text}");
    assert!(text.contains("#used_00 | 23 references\n"), "{text}");
    assert!(
        text.contains(concat!(
            "#used_19 | 4 references\n",
            "\t20 of 23 used symbols. Count the usages of another with `search`, ",
            "its address inside `<>`:\n",
            "\t\tSELECT (COUNT(?u) AS ?n) {<symbol-address> :usages ?u}\n",
        )),
        "{text}"
    );
    assert!(!text.contains("JSON"), "{text}");
    let every = ranked(20);
    let text = text_of(&every).expect("map renders");
    assert!(text.contains("#used_19 | 1 reference\n"), "{text}");
    let json = serde_json::to_value(ranked(3)).expect("map serializes");
    let hubs = json["hubs"].as_array().expect("ranked symbols");
    assert_eq!(hubs.len(), 4);
    assert_eq!(hubs.iter().filter(|hub| hub["references"] != 0).count(), 3);
    assert_eq!(json["referenced_symbols"], 3);
    assert_eq!(json["pagination"]["total"], 4);
}
