//! Module aliases that an edit moves: an alias is the name it binds, wherever it stands.

use super::*;

/// With a call, because a pass that did no work is not held.
const CLASSES: &str = "class One:\n    def leaf(self):\n        return 1\n\n\n\
                       class Two:\n    def leaf(self):\n        return 2\n\n\n\
                       def both():\n    return One(), Two()\n";
const MODULE: &str = "from first import Leaf as P\nfrom second import Leaf as Q\n\n\n\
                      def early():\n    return 1\n\n\nA = P\nB = Q\n";
/// [`MODULE`] with one more line in the body, as long as the line of an alias. So `A` stands
/// where `B` stood, and both name the same class.
const MOVED: &str = "from first import Leaf as P\nfrom second import Leaf as Q\n\n\n\
                     def early():\n    1\n    return 1\n\n\nA = P\nB = Q\n";
const ONE: &str = "from classes import One as Leaf\n";
const TWO: &str = "from classes import Two as Leaf\n";

/// The files that call a method of the class `B` holds: one names `B`, and one an alias of it.
const READERS: [&str; 2] = ["use.py", "through.py"];

const TREE: &[(&str, &str)] = &[
    ("classes.py", CLASSES),
    ("far.py", "from module import B\n\nC = B\n"),
    ("first.py", ONE),
    ("module.py", MODULE),
    ("second.py", ONE),
    (
        "through.py",
        "from far import C\n\n\ndef run():\n    return C().leaf()\n",
    ),
    (
        "use.py",
        "from module import B\n\n\ndef run():\n    return B().leaf()\n",
    ),
];

fn assert_leaves(view: &WorkspaceSemantics, class: &str) {
    for reader in READERS {
        let used = used_by(view, reader);
        let leaves = used.iter().filter(|used| used.contains("/leaf"));
        let leaves = leaves.collect::<Vec<_>>();
        let names = |used: &&String| used.contains(&format!("#{class}/leaf"));
        assert!(!leaves.is_empty() && leaves.iter().all(names), "{used:?}");
    }
}

#[test]
fn an_alias_on_the_place_of_another_one_hides_no_later_edit() {
    assert_eq!(MOVED.find("A = P"), MODULE.find("B = Q"));
    let mut tree = Tree::of(TREE);
    let first = tree.publish(1, None);
    assert_leaves(&first, "One");
    tree.edit(("module.py", Some(MOVED)));
    let moved = tree.warm(2, &first, "the aliases moved");
    // One file with its three chains. Nobody else reads a place.
    assert_eq!(counts(&moved), (1, TREE.len() - 1, 3));
    tree.edit(("second.py", Some(TWO)));
    let other = tree.warm(3, &moved, "`B` holds another class");
    assert_leaves(&other, "Two");
    tree.edit(("module.py", Some(MODULE)));
    let back = tree.warm(4, &other, "the aliases moved back");
    assert_leaves(&back, "Two");
    tree.edit(("second.py", Some(ONE)));
    let whole = tree.warm(5, &back, "`B` holds the first class again");
    assert_leaves(&whole, "One");
}

/// The same in a worktree: with both edits there, and with the first one in the project.
#[test]
fn an_alias_in_an_overlay_on_the_place_of_another_one_hides_no_later_edit() {
    let tree = Tree::of(TREE);
    let moved = source_file("module.py", MOVED);
    let two = source_file("second.py", TWO);
    let with = |after: &[&IndexedFile]| {
        let files = tree.files.values().map(|file| {
            let edited = after.iter().find(|edited| edited.path() == file.path());
            edited.copied().unwrap_or(file).clone()
        });
        files.collect::<Vec<_>>()
    };
    let trees = [with(&[]), with(&[&moved]), with(&[&moved, &two])];
    let [plain, first, second] = trees
        .each_ref()
        .map(|files| files.iter().collect::<Vec<_>>());
    let changed = |files: &[&IndexedFile]| {
        let paths = files.iter().map(|file| file.path().clone());
        paths.collect::<BTreeSet<_>>()
    };
    let cold = project_with_metadata(&second, &[], 3, None);
    assert_leaves(&cold, "Two");
    let expected = sorted_uses(cold.static_uses());

    let base = project_with_metadata(&plain, &[], 1, None);
    let earlier = OverlaidProject::build(&first, &[], 2, (&base, None), &changed(&[&moved]));
    let follows = (&base, Some(&earlier));
    let warm = OverlaidProject::build(&second, &[], 3, follows, &changed(&[&moved, &two]));
    assert_eq!(warm.uses(&base), expected, "both in the worktree");

    let base = project_with_metadata(&first, &[], 2, Some(&base));
    let warm = OverlaidProject::build(&second, &[], 3, (&base, None), &changed(&[&two]));
    assert_eq!(warm.uses(&base), expected, "the first in the project");
}
