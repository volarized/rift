//! Erroneous Python publications retain independent files across consecutive edits.

use super::*;

const ERRORS: &[&str] = &[
    "return a.",
    "s = ",
    "if a",
    "leaf(",
    "s = \"",
    "s = [",
    "<<<<<<< HEAD\n    a = 1\n=======\n    a = 2\n>>>>>>> branch",
];

fn text(body: &str, position: usize) -> String {
    let mut parts = vec![
        "def leaf():\n    return 1\n".to_owned(),
        "def top():\n    return leaf()\n".to_owned(),
    ];
    parts.insert(position, format!("def draft(a):\n    {body}\n"));
    parts.join("\n")
}

#[test]
fn python_break_second_edit_and_repair_equal_cold_publications() {
    let user = source_file(
        "app/user.py",
        "from app.a import top\n\ndef u():\n    return top()\n",
    );
    let independent = source_file(
        "alone.py",
        "def leaf():\n    pass\ndef top():\n    leaf()\n",
    );
    for &error in ERRORS {
        for position in 0..3 {
            let healthy = text("return a", position);
            let initial = source_file("app/a.py", &healthy);
            let mut previous = static_project(&[&initial, &user, &independent], 1, None);
            for (revision, source) in (2..).zip([
                text(error, position),
                text(&format!("{error}\n    # editing"), position),
                healthy,
            ]) {
                let edited = source_file("app/a.py", &source);
                let files = [&edited, &user, &independent];
                let warm = static_project(&files, revision, Some(&previous));
                let cold = static_project(&files, revision, None);
                assert_eq!(warm.graph().records(), cold.graph().records(), "{source}");
                assert_eq!(warm.graph().edges(), cold.graph().edges(), "{source}");
                assert_same_uses(&warm, &cold);
                assert_eq!(static_outputs(&warm), static_outputs(&cold), "{source}");
                assert!(shares_python_file(&previous, &warm, &independent));
                let replay = warm.static_replay().expect("retained replay");
                assert!(replay.reused_python >= 1, "unrelated file resolved again");
                assert!(replay.recomputed_python <= 2, "{source}");
                previous = warm;
            }
        }
    }
}

#[test]
fn python_conflict_duplicates_keep_the_existing_duplicate_rule() {
    let source = concat!(
        "<<<<<<< HEAD\ndef same():\n    pass\n=======\n",
        "def same():\n    pass\n>>>>>>> branch\n",
        "def leaf():\n    pass\ndef top():\n    leaf()\n",
    );
    let user = "from a import same, top\ndef u():\n    same()\n    top()\n";
    let a = source_file("a.py", source);
    let u = source_file("user.py", user);
    let view = static_project(&[&a, &u], 1, None);
    let calls = view
        .static_uses()
        .filter(|used| used.kind == rift_protocol::read::EdgeKind::Calls)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2, "{calls:?}");
}
