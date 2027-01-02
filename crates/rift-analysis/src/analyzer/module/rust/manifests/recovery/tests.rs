use toml::Table;

use super::{UNREAD, read};
use crate::analyzer::module::rust::{self, library_target, manifests::metadata_of};

const APP: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
     [dependencies]\nshapes = { path = '../shapes', version = '1' }\nserde = '1'\n\
     [features]\nextra = []\n[lib]\nname = 'core'\npath = 'lib.rs'\n";

/// [`APP`] with `to` in place of `from`, which has a syntax error.
fn damaged(from: &str, to: &str) -> String {
    let text = APP.replacen(from, to, 1);
    assert!(toml::from_str::<Table>(&text).is_err(), "{text}");
    text
}

/// The library crate and its root that `text` states.
fn library(text: &str) -> Option<(String, Option<String>)> {
    let (_, name, root) = library_target("app", &metadata_of(text)?)?;
    Some((name, root))
}

#[test]
fn the_library_keeps_its_name_and_root_beside_a_syntax_error() {
    let expected = library(APP);
    assert_eq!(expected, Some(("core".into(), Some("app/lib.rs".into()))));
    for (from, to) in [
        ("serde = '1'", "serde ="),
        ("serde = '1'", "serde = '1'\nser"),
        ("serde = '1'", "bad = { path = }\nserde = '1'"),
        ("serde = '1'", "serde = '1'\nbad = \"x"),
        (
            "[features]",
            "[dependencies.more\npath = '../more'\n[features]",
        ),
        ("[dependencies]", "[dependencies"),
        ("[package]", "???\n[package]"),
        ("version = '0.1.0'", "version = '0."),
        ("version = '0.1.0'", "version = '0.1.0'\nversion = '0.2.0'"),
        ("version = '0.1.0'", "keywords = [\nversion = '0.1.0'"),
        ("[lib]", "[lib]\ncrate-type = [rlib]"),
        ("path = 'lib.rs'", "path = 'lib.rs'\ncrate-type = ['rlib'"),
        ("path = 'lib.rs'", "path = 'lib.rs'\n["),
        ("extra = []", "extra = ["),
        (
            "extra = []",
            "extra = [\n  ['x'],\n  [[\"[lib]\"]],\n]\nmore",
        ),
        (
            "serde = '1'",
            "text = '''\n[lib]\nname = 'text'\n'''\nbad =",
        ),
        ("extra = []", "extra = []\nextra = ['serde']"),
    ] {
        let text = damaged(from, to);
        for text in [text.replace('\n', "\r\n"), format!("\u{feff}{text}"), text] {
            assert_eq!(library(&text), expected, "{text}");
        }
    }
}

/// Without the lost part, each of these would name another crate or another root.
#[test]
fn a_library_without_a_readable_name_or_root_has_none() {
    for (from, to) in [
        ("name = 'app'", "name ="),
        ("name = 'app'", "name = 'app'\nname = 'other'"),
        ("name = 'app'", "'name = 'app'"),
        ("name = 'core'", "name = 'core"),
        ("name = 'core'", "na me = 'core'"),
        ("path = 'lib.rs'", "path ="),
        ("path = 'lib.rs'", "path = 'lib.rs'\n[lib]\nname = 'other'"),
        ("[package]", "lib = 'core'\n[package]"),
        ("extra = []\n[lib]", "extra = [][lib]"),
        ("extra = []\n[lib]", "extra = [\n'x',[lib]"),
        ("[features]\nextra = []\n[lib]", "[features][lib]"),
        (
            "name = 'core'\npath = 'lib.rs'",
            "path = 'lib.rs'name = 'core'",
        ),
        ("[lib]\n", "[lib]\ncrate-type = [\n'rlib' "),
        ("[lib]\n", "[lib]\ncrate-type =\n['rlib']\n"),
        ("[lib]", "[l\nib]"),
        ("[lib]", "[lib.]"),
        ("[lib]", "ib]"),
        ("name = 'core'", "[name = 'core'"),
        ("name = 'core'", "na\nme = 'core'"),
        ("path = 'lib.rs'", "pat{h = 'lib.rs'"),
        ("[lib]", "[lib"),
        ("[lib]", "lib]"),
        ("[lib]", "[li"),
        ("[lib]", "["),
        ("[lib]", "[lib]\ncrate-type = ["),
        ("version = '0.1.0'", "description = '''"),
        ("[package]", "[package"),
        (
            "name = 'core'",
            "<<<<<<< one\nname = 'core'\n=======\n>>>>>>> two",
        ),
    ] {
        let text = damaged(from, to);
        assert_eq!(library(&text), None, "{text}");
    }
}

/// A dependency is known by all its keys or not at all, and the others stay known.
#[test]
fn a_dependency_that_cannot_be_read_is_unread_as_a_whole() {
    let written = toml::from_str::<Table>(APP).expect("valid TOML");
    for (from, to, name) in [
        ("serde = '1'", "serde =", "serde"),
        ("serde = '1'", "serde = '1'\nserde = '2'", "serde"),
        (
            "serde = '1'",
            "serde = { version = '1', optional = tru }",
            "serde",
        ),
        (
            "serde = '1'",
            "serde.version = '1'\nserde.package = 'other",
            "serde",
        ),
        (
            "serde = '1'\n",
            "[dependencies.serde]\nversion = '1'\npath =\n",
            "serde",
        ),
        ("version = '1' }", "version = }", "shapes"),
    ] {
        let text = damaged(from, to);
        let mut expected = written["dependencies"].clone();
        expected[name] = UNREAD;
        assert_eq!(read(&text)["dependencies"], expected, "{text}");
        let held = super::super::tests::manifests(&text, None);
        let is_registry = held.knows_crate("serde");
        assert_eq!(is_registry, name != "serde", "{text}");
        assert!(
            matches!(held.configurations().get("app"), Some(Some(_))),
            "{text}"
        );
    }
}

/// `from` in [`APP`] as a conflict between `one` and `other`.
fn conflict(from: &str, one: &str, other: &str) -> String {
    let sides = format!("<<<<<<< one\n{one}\n||||||| base\n{from}\n=======\n{other}\n>>>>>>> two");
    damaged(from, &sides)
}

/// Only what both sides state names a crate, whichever side is the first.
#[test]
fn a_conflict_leaves_what_both_sides_state() {
    let written = super::super::tests::manifests(APP, None);
    for (from, one, other) in [
        ("version = '0.1.0'", "version = '1'", "version = '2'"),
        ("version = '0.1.0'", "description = 'a'", ""),
        ("serde = '1'", "serde = '2'", "serde = { version = '3' }"),
    ] {
        let text = conflict(from, one, other);
        assert_eq!(
            super::super::tests::manifests(&text, None),
            written,
            "{text}"
        );
    }
    for (from, one, other) in [
        ("name = 'app'", "name = 'one'", "name = 'two'"),
        ("name = 'core'", "name = 'one'", "name = 'two'"),
        ("name = 'core'", "name = 'core'", ""),
        (
            "path = 'lib.rs'",
            "path = 'lib.rs'\nname =",
            "path = 'lib.rs'",
        ),
        ("[lib]", "[lib]", "[[bin]]"),
    ] {
        for (one, other) in [(one, other), (other, one)] {
            let text = conflict(from, one, other);
            assert_eq!(library(&text), None, "{text}");
        }
    }
    let half_merged = damaged("name = 'core'", "name = 'core'\n=======");
    assert_eq!(library(&half_merged), None);
}

#[test]
fn a_dependency_of_one_side_stays_and_one_with_two_sources_is_unread() {
    let one = "serde = '1'\nkit = { path = '../kit' }";
    let other = "serde = { git = 'https://example.com/serde' }\nclock = '1'";
    for (one, other) in [(one, other), (other, one)] {
        let dependencies = &read(&conflict("serde = '1'", one, other))["dependencies"];
        assert_eq!(dependencies["serde"], UNREAD);
        assert_eq!(dependencies["kit"]["path"].as_str(), Some("../kit"));
        assert_eq!(dependencies["shapes"]["path"].as_str(), Some("../shapes"));
        assert!(dependencies["clock"].is_table());
    }
}

#[test]
fn each_row_of_an_array_of_tables_keeps_what_it_states() {
    let rows = "[[bin]]\nname = 'one'\npath = 'one.rs'\n[[bin]]\nname = 'two'\npath =\n\
                [[bin.more]]\n[[bin]]\n'a b'.c = 1\n";
    let expected = "[[bin]]\nname = 'one'\npath = 'one.rs'\n[[bin]]\nname = 'two'\npath = 0\n\
                    [[bin.more]]\n[[bin]]\n'a b'.c = 1\n";
    let expected = toml::from_str::<Table>(expected).expect("valid TOML");
    assert_eq!(read(rows), expected);
}

/// The crate names of each target of the package `text`, whose files are always the same.
fn targets(text: &str) -> Vec<String> {
    let files = std::collections::BTreeMap::from([
        ("app/src/bin/one.rs", "fn main() {}"),
        ("app/src/bin/two.rs", "fn main() {}"),
        ("app/src/main.rs", "fn main() {}"),
        ("app/tests/run.rs", "#[test] fn run() {}"),
    ]);
    let targets = super::super::tests::of_app(text, |input| rust::cargo_targets(input, &files));
    let named = targets.iter().map(|(path, target)| {
        let names = target.crates.iter().map(String::as_str).collect::<Vec<_>>();
        format!("{} {}", &path["app/".len()..], names.join(","))
    });
    named.collect()
}

/// A file is not discovered under its own name where the manifest may name it.
#[test]
fn a_target_has_no_name_that_a_syntax_error_can_change() {
    const TOOL: &str = "[package]\nname = 'app'\nedition = '2021'\n[[bin]]\nname = 'tool'\n\
                        path = 'src/bin/two.rs'\n";
    let all = [
        "src/bin/one.rs one",
        "src/bin/two.rs tool",
        "src/main.rs app",
        "tests/run.rs run",
    ];
    assert_eq!(targets(TOOL), all);
    assert_eq!(targets(&format!("{TOOL}[dependencies]\nserde =\n")), all);
    let (run, tool) = ("tests/run.rs run", "src/bin/two.rs tool");
    for (from, to, expected) in [
        ("path = 'src/bin/two.rs'", "path =", vec![run]),
        ("name = 'tool'", "name =", vec!["src/bin/two.rs ", run]),
        ("[[bin]]", "[[bin]", vec![run]),
        ("'2021'", "'2021", vec![tool, run]),
        ("'2021'", "'2021'\nautobins = fals", vec![tool, run]),
    ] {
        assert_eq!(targets(&TOOL.replace(from, to)), expected, "{to}");
    }
}

#[test]
fn a_manifest_with_a_syntax_error_asks_for_the_library_root_it_states() {
    let path = rift_core::ProjectPath::new("app/Cargo.toml").expect("manifest path");
    let asked = |text: &str| {
        let paths = rust::build_paths(crate::PackageSource::new(&path, text), 1024)?;
        Some(paths.into_iter().map(|path| path.0).collect::<Vec<_>>())
    };
    let text = "[package]\nname = 'app'\n[dependencies]\nserde =\n";
    assert_eq!(asked(text), Some(vec!["app/src/lib.rs".to_owned()]));
    assert_eq!(asked("[package]\nname =\n"), None);
}

/// No reader takes the marker for a value of its own.
#[test]
fn every_reader_refuses_the_value_of_an_unread_key() {
    assert_eq!(UNREAD.as_str(), None);
    assert_eq!(UNREAD.as_bool(), None);
    assert_eq!(UNREAD.as_array(), None);
    assert_eq!(UNREAD.as_table(), None);
    let written = toml::from_str::<Table>(APP).expect("valid TOML");
    for key in ["package.name", "package", "lib.name", "lib.path", "lib"] {
        let mut manifest = written.clone();
        let (table, key) = match key.split_once('.') {
            Some((table, key)) => (manifest[table].as_table_mut().expect("a table"), key),
            None => (&mut manifest, key),
        };
        table.insert(key.to_owned(), UNREAD);
        assert!(super::super::metadata(&manifest).is_none(), "{key}");
    }
    for name in [
        "package",
        "features",
        "dependencies",
        "target",
        "patch",
        "replace",
    ] {
        let header = format!("[{name}]");
        let text = APP.replace(&header, &header[..=name.len()]);
        let text = if text == APP {
            format!("{APP}[{name}\n")
        } else {
            text
        };
        assert_eq!(read(&text).get(name), Some(&UNREAD), "{text}");
        let held = super::super::tests::manifests(&text, None);
        assert_eq!(held.configurations().get("app"), Some(&None), "{text}");
    }
}

#[test]
fn explicit_libraries_ignore_unknown_discovery_settings() {
    for text in [
        damaged("edition = '2021'", "autolib = f"),
        conflict("edition = '2021'", "autolib = false", ""),
    ] {
        assert_eq!(library(&text), library(APP));
        let inferred = text.split_once("[lib]").expect("explicit library").0;
        assert_eq!(library(inferred), None);
    }
    let mut table = toml::from_str::<Table>(APP).expect("manifest");
    table["package"]
        .as_table_mut()
        .expect("package table")
        .insert("autolib".to_owned(), UNREAD);
    assert!(super::super::metadata(&table).is_some());
    table.remove("lib");
    assert!(super::super::metadata(&table).is_none());
}

#[test]
fn unread_quoted_keys_have_toml_spelling() {
    let broken = damaged("name = 'core'", r#""n\u0061me" ="#);
    assert_eq!(library(&broken), None);
    let unrelated = damaged("name = 'core'", r"'n\u0061me' =");
    assert_eq!(
        library(&unrelated),
        Some(("app".into(), Some("app/lib.rs".into())))
    );
}
