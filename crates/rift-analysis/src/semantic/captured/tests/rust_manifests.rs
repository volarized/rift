//! The uses of a Rust project while one of its manifests has syntax errors.

use rift_core::ProjectPath;

use super::{assert_same_uses, project_with_metadata, source_file};
use crate::PackageSource;

const KIT: &str = "[package]\nname = 'kit'\nversion = '0.1.0'\nedition = '2021'\n";
const TWO: &str = "[package]\nname = 'two'\nversion = '0.1.0'\nedition = '2021'\n\
                   [dependencies]\nkit = { path = '../kit' }\n";

/// Each edit of the manifest gives what a whole reading gives, and only a lost crate name takes
/// the calls away until it is back.
#[test]
fn edits_of_a_manifest_with_syntax_errors_equal_whole_readings() {
    let files = [
        source_file(
            "kit/src/lib.rs",
            "pub mod a;\npub fn root() -> i32 { a::leaf() }\n",
        ),
        source_file("kit/src/a.rs", "pub fn leaf() -> i32 { 1 }\n"),
        source_file(
            "two/src/lib.rs",
            "pub fn other() -> i32 { kit::a::leaf() }\n",
        ),
    ];
    let sources = files.iter().collect::<Vec<_>>();
    let kit = ProjectPath::new("kit/Cargo.toml").expect("manifest path");
    let two = ProjectPath::new("two/Cargo.toml").expect("manifest path");
    let conflict = |from: &str, one: &str, other: &str| {
        let sides = format!("<<<<<<< one\n{one}\n=======\n{other}\n>>>>>>> two");
        KIT.replace(from, &sides)
    };
    let mut previous = None;
    for (revision, (text, calls)) in (1..).zip([
        (KIT.to_owned(), 2),
        (format!("{KIT}[dependencies]\nserde =\n"), 2),
        (format!("{KIT}[dependencies]\nserde = {{ version =\n"), 2),
        (
            conflict("version = '0.1.0'", "version = '1'", "version = '2'"),
            2,
        ),
        (KIT.replace("name = 'kit'", "name = 'kit"), 0),
        (conflict("name = 'kit'", "name = 'kit'", "name = 'set'"), 0),
        (KIT.to_owned(), 2),
    ]) {
        let metadata = [
            PackageSource::new(&kit, &text),
            PackageSource::new(&two, TWO),
        ];
        let edited = project_with_metadata(&sources, &metadata, revision, previous.as_ref());
        let whole = project_with_metadata(&sources, &metadata, revision, None);
        assert_same_uses(&edited, &whole);
        let leaf = "rift://symbol/rust/kit/a#leaf";
        let found = edited.static_uses().filter(|used| {
            used.kind == rift_protocol::read::EdgeKind::Calls
                && matches!(&used.target, rift_provider::NormalizedTarget::Symbol(target)
                    if target.as_str() == leaf)
        });
        assert_eq!(found.count(), calls, "{text}");
        previous = Some(edited);
    }
}
