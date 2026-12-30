use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use rift_core::{SourceVisibility, TextFileInclusion};

use super::*;
use crate::WorkspaceIndexLimits;

/// A list can name many missing addresses. However many ask, each manifest above the closed
/// places is read once.
#[test]
fn many_addresses_read_each_manifest_above_the_closed_places_once() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    let closed = ["alone.py", "lib", "one", "two"];
    for folder in ["lib", "one", "two"] {
        fs::create_dir(root.join(folder)).expect("fixture folder");
    }
    for (path, text) in [
        ("pyproject.toml", "[project]\nname = 'demo'\n"),
        ("open.py", "def held(): pass\n"),
        ("alone.py", "def held(): pass\n"),
        ("lib/a.ts", "export function held() {}\n"),
        ("one/a.py", "def held(): pass\n"),
        ("two/b.py", "def held(): pass\n"),
    ] {
        fs::write(root.join(path), text).expect("fixture file");
    }
    let set_mode = |mode| {
        for path in closed {
            fs::set_permissions(root.join(path), fs::Permissions::from_mode(mode))
                .expect("fixture permissions");
        }
    };
    set_mode(0o000);
    let built = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    );
    set_mode(0o755);
    let index = built.expect("closed places cost their own files alone");

    let before = MANIFESTS_READ.get();
    for _ in 0..3 {
        for (address, place) in [
            ("python/alone#x", Some("alone.py")),
            ("typescript/lib/a#x", Some("lib")),
            ("python/one/a#x", Some("one")),
            ("python/two/b#x", Some("two")),
            ("python/open#x", None),
        ] {
            let address = SymbolAddress::parse(&format!("rift://symbol/{address}"));
            let address = address.expect("fixture address");
            let found = index.denied_place_of(&address).expect("index read");
            let found = found.map(|warning| warning.path().as_str());
            assert_eq!(found, place, "{address:?}");
        }
    }
    // Those of the root, of `lib`, of `one` and of `two`.
    assert_eq!(MANIFESTS_READ.get() - before, 4);
}
