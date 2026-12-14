use std::fs;
use std::path::Path;
use std::sync::Arc;

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_all, git, init};
use rift_index::{WorkspaceContentCache, WorkspaceIndexLimits, WorkspaceSourcePolicy};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn reader(root: &Path) -> (WorkspaceSourcePolicy, WorkspaceContentCache) {
    (
        WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy"),
        WorkspaceContentCache::default(),
    )
}

fn address(selectors: &[(&str, &str)], path: &str) -> SourceAddress {
    selectors
        .iter()
        .fold(
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path.into())),
            |builder, (key, value)| builder.selector(*key, *value),
        )
        .build()
        .expect("source address")
}

#[test]
fn saved_index_and_commit_read_distinct_bytes_and_refs_replay_after_movement() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    fs::write(root.join("file.bin"), b"committed\r\n")?;
    commit_all(root, "initial");
    let (policy, cache) = reader(root);
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    let committed = read(&address(&[("revision", "main")], "file.bin"))?;
    assert_eq!(committed.bytes(), b"committed\r\n");
    let pinned = committed.address().clone();
    assert_eq!(pinned.selector("revision").map(str::len), Some(40));
    fs::write(root.join("file.bin"), b"staged\r\n")?;
    git(root, &["add", "file.bin"]);
    fs::write(root.join("file.bin"), b"saved\r\n")?;
    assert_eq!(read(&address(&[], "file.bin"))?.bytes(), b"saved\r\n");
    assert_eq!(
        read(&address(&[("cached", "true")], "file.bin"))?.bytes(),
        b"staged\r\n"
    );
    commit_all(root, "advance branch");
    fs::remove_file(root.join("file.bin"))?;
    assert_eq!(read(&pinned)?.bytes(), b"committed\r\n");
    assert_eq!(
        read(&address(&[("revision", "main")], "file.bin"))?.bytes(),
        b"saved\r\n"
    );
    assert_eq!(
        read(&address(&[("cached", "true")], "file.bin"))?.bytes(),
        b"saved\r\n"
    );
    assert!(read(&address(&[], "file.bin")).is_err());
    Ok(())
}

#[test]
fn slices_use_original_bytes_including_empty_and_non_utf8_ranges() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    fs::write(
        directory.path().join("file.bin"),
        b"\xef\xbb\xbf\xc3\xa9\r\n\xff",
    )?;
    commit_all(directory.path(), "original binary bytes");
    let (policy, cache) = reader(directory.path());
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    for selectors in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        let whole = address(&selectors, "file.bin");
        for (start, end, expected) in [
            (0, 0, &b""[..]),
            (8, 8, b""),
            (3, 5, b"\xc3\xa9"),
            (4, 5, b"\xa9"),
            (5, 8, b"\r\n\xff"),
        ] {
            let slice = whole.with_range(rift_protocol::read::TextRange { start, end })?;
            assert_eq!(read(&slice)?.bytes(), expected);
        }
        for (start, end) in [(0, 9), (9, 9), (u64::MAX, u64::MAX)] {
            let slice = whole.with_range(rift_protocol::read::TextRange { start, end })?;
            assert!(read(&slice).is_err());
        }
    }
    let fileless =
        SourceAddress::builder(SourceNamespace::Local, SourceTarget::Key("builtin".into()))
            .build()?;
    assert!(read(&fileless).is_err());
    assert!(read(&address(&[("worktree", "/unserved")], "file.bin")).is_err());
    assert!(read(&address(&[("profile", "unserved")], "file.bin")).is_err());
    Ok(())
}

#[test]
fn unmerged_index_and_intent_to_add_never_read_saved_bytes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    git(root, &["config", "user.name", "Rift Fixture"]);
    git(root, &["config", "user.email", "fixture@rift.invalid"]);
    fs::write(root.join("file"), "base")?;
    commit_all(root, "base");
    git(root, &["checkout", "-b", "other"]);
    fs::write(root.join("file"), "other")?;
    commit_all(root, "other");
    git(root, &["checkout", "main"]);
    fs::write(root.join("file"), "main")?;
    commit_all(root, "main");
    let status = std::process::Command::new("git")
        .current_dir(root)
        .args(["-c", "commit.gpgsign=false", "merge", "other"])
        .status()?;
    assert!(!status.success(), "fixture creates an unresolved conflict");
    let unmerged = std::process::Command::new("git")
        .current_dir(root)
        .args(["ls-files", "--unmerged", "--", "file"])
        .output()?;
    assert!(unmerged.status.success());
    let unmerged = String::from_utf8(unmerged.stdout)?;
    let stages: Vec<_> = unmerged
        .lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        .collect();
    assert_eq!(stages, ["1", "2", "3"]);
    fs::write(root.join("intent"), "saved only")?;
    git(root, &["add", "--intent-to-add", "intent"]);
    let intent = std::process::Command::new("git")
        .current_dir(root)
        .args(["ls-files", "--debug", "--", "intent"])
        .output()?;
    assert!(intent.status.success());
    assert!(String::from_utf8(intent.stdout)?.contains("flags: 20004000"));
    let (policy, cache) = reader(root);
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    assert_eq!(read(&address(&[], "intent"))?.bytes(), b"saved only");
    assert_eq!(
        read(&address(&[("revision", "main")], "file"))?.bytes(),
        b"main"
    );
    for path in ["file", "intent"] {
        assert!(read(&address(&[("cached", "true")], path)).is_err());
        assert!(!read(&address(&[], path))?.bytes().is_empty());
    }
    Ok(())
}

#[test]
fn same_objects_share_bytes_without_sharing_contributions_or_syntax() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    for path in ["a.rs", "b.txt"] {
        fs::write(root.join(path), "same bytes")?;
    }
    commit_all(root, "identical objects");
    let (policy, cache) = reader(root);
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    let first = read(&address(&[("revision", "HEAD")], "a.rs"))?;
    let second = read(&address(&[("cached", "true")], "b.txt"))?;
    assert!(Arc::ptr_eq(&first.bytes, &second.bytes));
    assert_ne!(first.address().target(), second.address().target());
    fs::write(root.join("a.rs"), "replacement")?;
    assert_eq!(first.bytes(), b"same bytes");
    assert_eq!(read(&address(&[], "a.rs"))?.bytes(), b"replacement");
    Ok(())
}

#[cfg(unix)]
#[test]
fn links_and_linked_parents_are_refused_in_saved_index_and_commit() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    fs::create_dir(root.join("real"))?;
    fs::write(root.join("real/file"), "visible")?;
    std::os::unix::fs::symlink("real/file", root.join("link"))?;
    std::os::unix::fs::symlink("real", root.join("parent"))?;
    commit_all(root, "links");
    let (policy, cache) = reader(root);
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    for state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        for path in ["link", "parent/file", ".git/config", ".rift/file"] {
            assert!(read(&address(&state, path)).is_err(), "{state:?}: {path}");
        }
        assert_eq!(read(&address(&state, "real/file"))?.bytes(), b"visible");
    }
    Ok(())
}

#[test]
fn nested_submodules_follow_parent_gitlinks_or_saved_child_checkouts() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let child_origin = tempfile::tempdir()?;
    let nested_origin = tempfile::tempdir()?;
    init(nested_origin.path());
    fs::write(nested_origin.path().join("file"), "committed child")?;
    commit_all(nested_origin.path(), "nested initial");
    init(child_origin.path());
    add_submodule(child_origin.path(), nested_origin.path(), "vendor/nested");
    commit_all(child_origin.path(), "child initial");
    init(root);
    add_submodule(root, child_origin.path(), "modules/child");
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    commit_all(root, "parent initial");
    let child = root.join("modules/child");
    let nested = child.join("vendor/nested");
    fs::write(nested.join("file"), "index child")?;
    commit_all(&nested, "nested next");
    git(&child, &["add", "vendor/nested"]);
    commit_all(&child, "child next");
    git(root, &["add", "modules/child"]);
    fs::write(nested.join("file"), "saved child")?;
    let (policy, cache) = reader(root);
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    let submodule = "modules/child/vendor/nested";
    for (state, expected) in [
        (vec![("submodule", submodule)], "saved child"),
        (
            vec![("submodule", submodule), ("cached", "true")],
            "index child",
        ),
        (
            vec![("submodule", submodule), ("revision", "HEAD")],
            "committed child",
        ),
    ] {
        assert_eq!(read(&address(&state, "file"))?.bytes(), expected.as_bytes());
    }
    for mut state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        state.push(("submodule", "modules"));
        assert!(read(&address(&state, "file")).is_err());
    }
    fs::rename(&nested, child.join("vendor/unserved"))?;
    for mut state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        state.push(("submodule", submodule));
        assert!(read(&address(&state, "file")).is_err());
    }
    Ok(())
}

fn add_submodule(root: &Path, origin: &Path, path: &str) {
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            origin.to_str().expect("fixture origin"),
            path,
        ],
    );
}

#[test]
fn source_byte_bound_applies_to_whole_files_and_slices() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let bound = usize::try_from(rift_protocol::read::SOURCE_READ_BYTES_MAX)?;
    fs::write(directory.path().join("file.bin"), vec![0xff; bound + 1])?;
    commit_all(directory.path(), "bounded source");
    let (policy, cache) = reader(directory.path());
    let read = |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache);
    for state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        let whole = address(&state, "file.bin");
        assert!(read(&whole).is_err());
        let slice = whole.with_range(rift_protocol::read::TextRange {
            start: 0,
            end: bound as u64,
        })?;
        assert_eq!(read(&slice)?.bytes().len(), bound);
        let empty = whole.with_range(rift_protocol::read::TextRange {
            start: bound as u64 + 1,
            end: bound as u64 + 1,
        })?;
        assert!(read(&empty)?.bytes().is_empty());
    }
    Ok(())
}
