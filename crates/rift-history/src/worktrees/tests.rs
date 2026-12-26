use std::fs;
use std::path::Path;

use crate::Repository;
use crate::fixture::{commit_all, git, init};

fn write(root: &Path, path: &str, text: &str) {
    fs::write(root.join(path), text).expect("fixture file");
}

/// A main worktree on `main` with two commits, the linked worktree `agent-a` on its own
/// branch one commit ahead, and the detached linked worktree `codex-1`.
fn three_checkouts() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    write(root, "lib.rs", "pub fn first() {}\n");
    commit_all(root, "first");
    write(root, "lib.rs", "pub fn second() {}\n");
    commit_all(root, "second");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/toml-errors",
            ".claude/worktrees/agent-a",
        ],
    );
    let agent = root.join(".claude/worktrees/agent-a");
    write(&agent, "lib.rs", "pub fn third() {}\n");
    commit_all(&agent, "third");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".codex/worktrees/codex-1",
            "HEAD~1",
        ],
    );
    directory
}

fn commit(root: &Path, rev: &str) -> String {
    Repository::open(root)
        .expect("repository")
        .resolve(rev)
        .expect("revision")
        .commit_id()
}

#[test]
fn worktrees_list_the_main_checkout_first_then_linked_ones_by_name() {
    let directory = three_checkouts();
    let root = fs::canonicalize(directory.path()).expect("root");
    let agent = root.join(".claude/worktrees/agent-a");
    let repository = Repository::open(&agent).expect("repository");

    let worktrees = repository.worktrees().expect("worktrees");

    let rows: Vec<_> = worktrees
        .iter()
        .map(|worktree| {
            (
                worktree.name(),
                worktree.root().to_path_buf(),
                worktree.branch(),
                worktree.head().map(crate::ResolvedRevision::commit_id),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                None,
                root.clone(),
                Some("main"),
                Some(commit(&root, "main"))
            ),
            (
                Some("agent-a"),
                agent.clone(),
                Some("feat/toml-errors"),
                Some(commit(&agent, "HEAD"))
            ),
            (
                Some("codex-1"),
                root.join(".codex/worktrees/codex-1"),
                None,
                Some(commit(&root, "main~1"))
            ),
        ]
    );
    assert!(worktrees[0].is_main());
    assert_eq!(
        worktrees[1].branch_ref(),
        Some("refs/heads/feat/toml-errors")
    );
}

#[test]
fn a_removed_linked_folder_leaves_the_list() {
    let directory = three_checkouts();
    let root = directory.path();
    fs::remove_dir_all(root.join(".codex/worktrees/codex-1")).expect("remove folder");

    let names: Vec<_> = Repository::open(root)
        .expect("repository")
        .worktrees()
        .expect("worktrees")
        .iter()
        .map(|worktree| worktree.name().map(str::to_owned))
        .collect();

    assert_eq!(names, [None, Some("agent-a".to_owned())]);
}

/// A worktree with a null `HEAD`, as `git worktree add` writes it first, and one with no
/// `HEAD` are listed with their cause beside the healthy ones.
#[test]
fn an_unreadable_head_marks_only_its_worktree() {
    let directory = three_checkouts();
    let root = directory.path();
    write(root, ".git/worktrees/agent-a/HEAD", &"0".repeat(40));
    fs::remove_file(root.join(".git/worktrees/codex-1/HEAD")).expect("remove HEAD");

    let worktrees = Repository::open(root)
        .expect("repository")
        .worktrees()
        .expect("worktrees");

    let rows: Vec<_> = worktrees
        .iter()
        .map(|worktree| {
            (
                worktree.name(),
                worktree.head().is_some(),
                worktree.unreadable().is_some(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (None, true, false),
            (Some("agent-a"), false, true),
            (Some("codex-1"), false, true),
        ]
    );
}

/// The count agrees with the list, from the common folder every worktree shares, and never
/// reads a linked worktree's `HEAD`.
#[test]
fn the_checkout_count_is_the_length_of_the_list() {
    let directory = three_checkouts();
    let root = directory.path();
    let counted = || {
        let repository = Repository::open(root).expect("repository");
        Repository::checkout_count(repository.common_directory()).expect("count")
    };
    assert_eq!(counted(), 3);
    write(root, ".git/worktrees/agent-a/HEAD", &"0".repeat(40));
    assert_eq!(counted(), 3);
    fs::remove_dir_all(root.join(".codex/worktrees/codex-1")).expect("remove folder");
    assert_eq!(counted(), 2);
}

#[test]
fn a_tag_wins_over_a_branch_of_the_same_name() {
    let directory = three_checkouts();
    let root = directory.path();
    git(root, &["tag", "-a", "-m", "dual", "dual", "HEAD~1"]);
    git(root, &["branch", "dual", "HEAD"]);
    let repository = Repository::open(root).expect("repository");

    let named = repository.resolve_named("dual").expect("dual");

    assert_eq!(named.reference(), Some("refs/tags/dual"));
    assert_eq!(named.revision().commit_id(), commit(root, "main~1"));
    let branch = repository.resolve_named("refs/heads/dual").expect("branch");
    assert_eq!(branch.reference(), Some("refs/heads/dual"));
    assert_eq!(branch.revision().commit_id(), commit(root, "main"));
}

#[test]
fn names_keep_the_full_reference_and_parents_resolve_inside_the_checkout() {
    let directory = three_checkouts();
    let root = directory.path();
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
    let agent = Repository::open(&root.join(".claude/worktrees/agent-a")).expect("agent-a");

    let main = agent.resolve_named("main").expect("main");
    let remote = agent.resolve_named("origin/main").expect("origin/main");
    let parent = agent.resolve_named("HEAD~1").expect("HEAD~1");
    let short = agent
        .resolve_named(&commit(root, "main")[..8])
        .expect("short id");

    assert_eq!(main.reference(), Some("refs/heads/main"));
    assert_eq!(remote.reference(), Some("refs/remotes/origin/main"));
    assert_eq!(remote.revision().commit_id(), commit(root, "main~1"));
    assert_eq!(parent.reference(), None);
    assert_eq!(parent.revision().commit_id(), commit(root, "main"));
    assert_eq!(short.reference(), None);
    assert_eq!(short.revision().commit_id(), commit(root, "main"));
}

#[test]
fn a_linked_entry_whose_folder_belongs_to_another_repository_is_left_out() {
    let directory = three_checkouts();
    let root = fs::canonicalize(directory.path()).expect("root");
    let other = tempfile::tempdir().expect("other repository");
    init(other.path());
    write(other.path(), "lib.rs", "pub fn other() {}\n");
    commit_all(other.path(), "other");
    let agent = root.join(".claude/worktrees/agent-a");
    fs::write(
        agent.join(".git"),
        format!("gitdir: {}\n", other.path().join(".git").display()),
    )
    .expect("repoint");

    let names: Vec<_> = Repository::open(&root)
        .expect("repository")
        .worktrees()
        .expect("worktrees")
        .iter()
        .map(|worktree| worktree.name().map(str::to_owned))
        .collect();

    assert_eq!(names, [None, Some("codex-1".to_owned())]);
}
