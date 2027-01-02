use std::fs;
use std::path::Path;
use std::sync::Arc;

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_error::errors;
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
fn two_files_share_head_until_the_next_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    fs::write(root.join("a"), "one")?;
    fs::write(root.join("b"), "two")?;
    commit_all(root, "first");
    let (policy, cache) = reader(root);
    let mut files = super::SourceFiles::new(policy);
    let head = |path| address(&[("revision", "HEAD")], path);
    let (first, _) = files.read(&head("a"), &cache, &|| false)?;
    fs::write(root.join("b"), "three")?;
    commit_all(root, "second");
    let (second, bytes) = files.read(&head("b"), &cache, &|| false)?;
    assert_eq!(first.selector("revision"), second.selector("revision"));
    assert_eq!(bytes.as_slice(), b"two");
    let mut fresh = super::SourceFiles::new(reader(root).0);
    assert_eq!(
        fresh.read(&head("b"), &cache, &|| false)?.1.as_slice(),
        b"three"
    );
    Ok(())
}

#[test]
fn saved_index_and_commit_read_distinct_bytes_and_refs_replay_after_movement() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    fs::write(root.join("file.bin"), b"committed\r\n")?;
    commit_all(root, "initial");
    let (policy, cache) = reader(root);
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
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
fn a_range_read_between_truncation_and_write_gets_the_saved_bytes() -> TestResult {
    use std::cell::Cell;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("file");
    fs::write(&path, "old\n")?;
    let (policy, cache) = reader(directory.path());
    let whole = address(&[], "file");
    let range = whole.with_range(rift_protocol::read::TextRange { start: 0, end: 3 })?;
    fs::write(&path, "")?;

    // Let the first read finish while the file is empty. Count its cancellation
    // checks so the writer finishes on the next try, without racing a timer.
    let checks = Cell::new(0);
    let empty = super::local_source_bytes(&whole, &policy, &cache, &|| {
        checks.set(checks.get() + 1);
        false
    })?;
    assert!(empty.bytes().is_empty());
    for batch in [false, true] {
        fs::write(&path, "")?;
        let seen = Cell::new(0);
        let save = || {
            if seen.replace(seen.get() + 1) == checks.get() {
                fs::write(&path, "new\n").expect("finish the save");
            }
            false
        };
        if batch {
            let mut files = super::SourceFiles::new(reader(directory.path()).0);
            let (file, bytes) = files.read(&range, &cache, &save)?;
            assert_eq!(file, whole);
            assert_eq!(bytes.as_slice(), b"new\n");
        } else {
            let read = super::local_source_bytes(&range, &policy, &cache, &save)?;
            assert_eq!(read.bytes(), b"new");
        }
    }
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
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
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
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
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
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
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
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
    for state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        for path in ["link", "parent/file", ".git/config", ".rift/file"] {
            assert!(read(&address(&state, path)).is_err(), "{state:?}: {path}");
        }
        assert_eq!(read(&address(&state, "real/file"))?.bytes(), b"visible");
    }
    Ok(())
}

/// A folder that is a link to a folder outside the root serves no file of it, through the
/// policy of one source that a request compiles as through the policy of the whole root, and
/// through one reader of all the paths.
#[cfg(unix)]
#[test]
fn a_linked_folder_outside_the_root_serves_no_file() -> TestResult {
    let outside = tempfile::tempdir()?;
    fs::create_dir(outside.path().join("deep"))?;
    fs::write(outside.path().join("file"), "outside")?;
    fs::write(outside.path().join("deep/file"), "outside")?;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    fs::create_dir(root.join("real"))?;
    fs::write(root.join("real/file"), "visible")?;
    std::os::unix::fs::symlink(outside.path(), root.join("linked"))?;
    std::os::unix::fs::symlink(outside.path(), root.join("real/linked"))?;
    commit_all(root, "links that leave the root");
    let (whole, cache) = reader(root);
    let mut files = super::SourceFiles::new(reader(root).0);
    for state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        let mut read = |path: &str| {
            let alone = WorkspaceSourcePolicy::for_source(
                root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                path,
            )
            .and_then(|policy| {
                super::resolved_file(&address(&state, path), &policy, &cache, &|| false)
            })
            .map(|file| file.bytes);
            let beside = super::resolved_file(&address(&state, path), &whole, &cache, &|| false)
                .map(|file| file.bytes);
            let among = files
                .read(&address(&state, path), &cache, &|| false)
                .map(|(_, bytes)| bytes);
            [alone, beside, among]
        };
        for path in ["linked/file", "linked/deep/file", "real/linked/deep/file"] {
            for answer in read(path) {
                assert!(answer.is_err(), "{state:?}: {path}: {answer:?}");
            }
        }
        for answer in read("real/file") {
            assert_eq!(&**answer?, b"visible");
        }
    }
    Ok(())
}

/// What this process may not open is refused with its path in the project, also where the file
/// that is asked for does not exist. A hidden file is refused as if it were open or missing, and
/// what Git stores is read.
#[cfg(unix)]
#[test]
fn a_closed_file_or_folder_is_refused_by_its_path_in_the_project() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let root = &directory.path().canonicalize()?;
    init(root);
    fs::write(root.join(".gitignore"), "hidden/\nkey\n")?;
    for folder in ["pkg/deep", "hidden"] {
        fs::create_dir_all(root.join(folder))?;
    }
    for path in ["alone", "key", "pkg/file", "pkg/deep/file", "hidden/file"] {
        fs::write(root.join(path), path)?;
    }
    commit_all(root, "files");
    let policy = |path: Option<&str>| {
        let (limits, source) = (WorkspaceIndexLimits::default(), SourceVisibility::default());
        let text = TextFileInclusion::default();
        match path {
            Some(path) => WorkspaceSourcePolicy::for_source(root, limits, &source, &text, path),
            None => WorkspaceSourcePolicy::for_sources(root, limits, &source, &text),
        }
    };
    let cache = WorkspaceContentCache::default();
    let set = |folders: u32, files: u32| -> std::io::Result<()> {
        for folder in ["pkg", "hidden"] {
            fs::set_permissions(root.join(folder), fs::Permissions::from_mode(folders))?;
        }
        for file in ["alone", "key"] {
            fs::set_permissions(root.join(file), fs::Permissions::from_mode(files))?;
        }
        Ok(())
    };
    let refusals = |paths: &[&str]| -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut files = super::SourceFiles::new(policy(None)?);
        let mut refusals = Vec::new();
        for path in paths {
            let address = address(&[], path);
            let alone = policy(Some(path))
                .and_then(|policy| super::resolved_file(&address, &policy, &cache, &|| false));
            let alone = alone.err().ok_or("a refusal")?.to_string();
            let among = files
                .read(&address, &cache, &|| false)
                .err()
                .ok_or("a refusal")?;
            assert_eq!(among.to_string(), alone);
            refusals.push(alone);
        }
        Ok(refusals)
    };
    let hidden = ["hidden", "hidden/file", "hidden/none", "key"];
    let open = refusals(&hidden)?;
    for mode in [0o000, 0o444] {
        set(mode, 0o000)?;
        let shown = refusals(&["pkg/file", "pkg/deep/file", "pkg/none", "pkg", "alone"]);
        let unshown = refusals(&hidden);
        let stored = policy(Some("pkg/deep/file")).and_then(|policy| {
            let committed = address(&[("revision", "HEAD")], "pkg/deep/file");
            super::resolved_file(&committed, &policy, &cache, &|| false)
        });
        set(0o755, 0o644)?;
        let refused = |entry: &str| {
            format!(
                "{entry} cannot be opened: Permission denied (os error 13); give the user that \
                 runs Rift permission to open it, then retry"
            )
        };
        let (folder, file) = (refused("folder pkg"), refused("file alone"));
        let expected = [&folder, &folder, &folder, &folder, &file];
        assert!(shown?.iter().eq(expected), "{mode:o}");
        assert_eq!(unshown?, open, "{mode:o}");
        assert_eq!(&**stored?.bytes, b"pkg/deep/file", "{mode:o}");
    }
    Ok(())
}

/// A folder that the rules hide is refused as a missing one is, saved, staged and committed. One
/// that they show is told apart.
#[test]
fn a_folder_that_the_rules_hide_is_refused_as_a_missing_one() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = &directory.path().canonicalize()?;
    init(root);
    fs::write(root.join(".gitignore"), "build/\n")?;
    for folder in ["build", "shown"] {
        fs::create_dir(root.join(folder))?;
        fs::write(root.join(folder).join("file"), folder)?;
    }
    git(root, &["add", "--force", "build/file"]);
    commit_all(root, "files");
    let cache = WorkspaceContentCache::default();
    let refusal = |selectors: &[(&str, &str)], path: &str| {
        let (limits, source) = (WorkspaceIndexLimits::default(), SourceVisibility::default());
        let text = TextFileInclusion::default();
        let policy = WorkspaceSourcePolicy::for_source(root, limits, &source, &text, path)?;
        let read = super::local_source_bytes(&address(selectors, path), &policy, &cache, &|| false);
        let refusal = read.err().ok_or("a refusal")?.to_string();
        Ok::<_, Box<dyn std::error::Error>>(refusal.replace(path, "missing"))
    };
    let states: [&[(&str, &str)]; 3] = [&[], &[("cached", "true")], &[("revision", "HEAD")]];
    for state in states {
        let missing = refusal(state, "missing")?;
        assert_eq!(refusal(state, "build")?, missing, "{state:?}");
        assert_ne!(refusal(state, "shown")?, missing, "{state:?}");
    }
    Ok(())
}

/// A disk that ignores letter case finds a closed folder under other names than its own. Nothing
/// is stored under those, so the refusal is that of a missing file and tells of no such folder.
#[cfg(unix)]
#[test]
fn a_closed_folder_is_named_only_by_its_own_name() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let root = &directory.path().canonicalize()?;
    for folder in ["build", "cafe\u{301}"] {
        fs::create_dir(root.join(folder))?;
        fs::write(root.join(folder).join("file"), folder)?;
    }
    if !root.join("Build").exists() || !root.join("caf\u{e9}").exists() {
        return Ok(());
    }
    let cache = WorkspaceContentCache::default();
    let refusal = |path: &str| {
        let source = SourceVisibility::new(Vec::new(), vec!["build/**".to_owned()], true);
        let (limits, text) = (
            WorkspaceIndexLimits::default(),
            TextFileInclusion::default(),
        );
        let policy = WorkspaceSourcePolicy::for_source(root, limits, &source, &text, path)?;
        let read = super::local_source_bytes(&address(&[], path), &policy, &cache, &|| false);
        Ok::<_, Box<dyn std::error::Error>>(read.err().ok_or("a refusal")?)
    };
    let set = |mode: u32| {
        ["build", "cafe\u{301}"].iter().try_for_each(|folder| {
            fs::set_permissions(root.join(folder), fs::Permissions::from_mode(mode))
        })
    };
    let paths = [
        "missing",
        "Build",
        "Build/file",
        "Build/none",
        "caf\u{e9}/file",
    ];
    for mode in [0o000, 0o444] {
        set(mode)?;
        let refusals = paths.map(refusal);
        set(0o755)?;
        let [missing, folder, file, none, composed] = refusals;
        let missing = missing?.to_string();
        for (path, refused) in [
            ("Build", folder),
            ("Build/file", file),
            ("Build/none", none),
        ] {
            assert_eq!(
                refused?.to_string().replace(path, "missing"),
                missing,
                "{mode:o}"
            );
        }
        assert_eq!(
            composed?.slug(),
            rift_error::errors::server::read_permission_denied::SLUG
        );
    }
    Ok(())
}

/// A read that meets fewer saves than it has pauses answers, of one address as of several.
#[test]
fn a_file_saved_during_its_read_answers() -> TestResult {
    use std::io::Write as _;
    // Half the pauses, as the length and the time of one save may show one after the other.
    const SAVES: u32 = WorkspaceSourcePolicy::READ_PAUSES_MAX / 2;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    // Large enough that its read lasts while the saves fall.
    fs::write(root.join("file"), vec![b'x'; 16 << 20])?;
    let mut file = fs::File::options().append(true).open(root.join("file"))?;
    let (policy, cache) = reader(root);
    let address = address(&[], "file");
    for round in 0..20 {
        let mut files = super::SourceFiles::new(reader(root).0);
        let start = std::sync::Barrier::new(2);
        let read = std::thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..SAVES {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    file.write_all(b"x").expect("save the file");
                }
            });
            start.wait();
            if round % 2 == 0 {
                super::resolved_file(&address, &policy, &cache, &|| false).map(|_| ())
            } else {
                files.read(&address, &cache, &|| false).map(|_| ())
            }
        });
        read?;
    }
    Ok(())
}

/// A refusal shows a bounded part of a very long address, whichever part of it is long, and the
/// same for a path in an unlisted checkout as for one where nothing exists.
#[test]
fn a_refusal_shows_a_bounded_part_of_a_long_address() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (root, other) = (
        directory.path().join("main"),
        directory.path().join("other"),
    );
    for repository in [&root, &other] {
        fs::create_dir(repository)?;
        init(repository);
        fs::write(repository.join("file"), "text")?;
        commit_all(repository, "initial");
    }
    let nested = root.join("nested");
    let folder = nested.to_str().expect("UTF-8 path");
    git(&other, &["worktree", "add", "-q", "--detach", folder]);
    let mut files = super::SourceFiles::new(reader(&root).0);
    let cache = WorkspaceContentCache::default();
    let long = "z".repeat(3_000);
    for (state, path) in [
        (vec![], format!("nested/{long}")),
        (vec![("revision", "HEAD")], format!("nested/{long}")),
        (vec![("revision", "HEAD")], format!("gone/{long}")),
        (vec![("cached", "true")], format!("gone/{long}")),
        (vec![], long.clone()),
        (vec![], format!("{long}/file")),
        (vec![("cached", "true")], format!("{long}/file")),
        (vec![("revision", "HEAD")], format!("{long}/file")),
    ] {
        let address = address(&state, &path);
        let error = files
            .read(&address, &cache, &|| false)
            .expect_err("no served file");
        assert_eq!(
            error.slug(),
            errors::server::read_not_found::SLUG,
            "{error}"
        );
        let shown: String = address.to_string().chars().take(200).collect();
        assert_eq!(
            error.message(),
            format!("requested source path does not exist: {shown}...")
        );
    }
    for key in ["project", "worktree", "profile", "revision"] {
        let address = address(&[(key, long.as_str())], "file");
        let error = files
            .read(&address, &cache, &|| false)
            .expect_err("nothing has that name");
        let message = error.message();
        assert!(
            message.ends_with(&format!("{}...", "z".repeat(200))),
            "{key}: {message}"
        );
        assert!(message.len() < 300, "{key}: {}", message.len());
    }
    Ok(())
}

/// One reader of several addresses answers each as a read of that address alone does: in the
/// served checkout, a linked one and a profile, with the refused addresses among the others.
#[test]
fn one_reader_of_several_addresses_reads_each_as_if_alone() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = &directory.path().canonicalize()?;
    init(root);
    fs::create_dir_all(root.join("src/a"))?;
    fs::create_dir(root.join("docs"))?;
    fs::write(root.join("docs/file"), "docs file")?;
    fs::write(root.join("rift.toml"), "[profiles.docs]\nroot = 'docs'\n")?;
    for path in ["file", "src/file", "src/hidden", "src/a/hidden"] {
        fs::write(root.join(path), format!("main {path}"))?;
    }
    commit_all(root, "main files");
    fs::write(root.join("src/.gitignore"), "hidden\n")?;
    let linked = tempfile::tempdir()?;
    let linked = linked.path().canonicalize()?.join("agent");
    let folder = linked.to_str().ok_or("worktree folder")?;
    git(root, &["worktree", "add", "-q", "--detach", folder]);
    fs::write(linked.join("file"), "agent file")?;
    fs::write(linked.join("src/.gitignore"), "file\n")?;
    let policy = |path: Option<&str>| {
        let (limits, source) = (WorkspaceIndexLimits::default(), SourceVisibility::default());
        let text = TextFileInclusion::default();
        match path {
            Some(path) => WorkspaceSourcePolicy::for_source(root, limits, &source, &text, path),
            None => WorkspaceSourcePolicy::for_sources(root, limits, &source, &text),
        }
    };
    let cache = WorkspaceContentCache::default();
    let mut files = super::SourceFiles::new(policy(None)?);
    let mut answers = Vec::new();
    for state in [
        vec![],
        vec![("worktree", folder)],
        vec![("profile", "docs")],
        vec![("worktree", folder), ("profile", "docs")],
        vec![("worktree", "/unserved")],
        vec![("revision", "HEAD")],
        vec![("worktree", folder), ("cached", "true")],
    ] {
        for path in ["file", "src/hidden", "src/a/hidden", "src/file", "gone"] {
            let address = address(&state, path);
            let text = |read: Result<(SourceAddress, Arc<Vec<u8>>), rift_error::RiftError>| {
                read.map(|(address, bytes)| (address, String::from_utf8_lossy(&bytes).into_owned()))
                    .map_err(|error| (error.slug(), error.message().to_owned()))
            };
            let alone = policy(Some(path))
                .and_then(|policy| super::resolved_file(&address, &policy, &cache, &|| false))
                .map(|file| (file.address, file.bytes));
            let among = text(files.read(&address, &cache, &|| false));
            assert_eq!(among, text(alone), "{address}");
            answers.push(among.map(|(_, text)| text).ok());
        }
    }
    let read = |text: &str| Some(text.to_owned());
    assert_eq!(
        answers[..10],
        [
            read("main file"),
            None,
            None,
            read("main src/file"),
            None,
            read("agent file"),
            read("main src/hidden"),
            read("main src/a/hidden"),
            None,
            None,
        ]
    );
    assert_eq!(answers[10], read("docs file"), "the profile's own file");
    assert_eq!(files.others.len(), 4, "each other root is resolved once");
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
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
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
    assert!(read(&address(&[("submodule", submodule)], "file")).is_err());
    for (selector, expected) in [
        (("cached", "true"), "index child"),
        (("revision", "HEAD"), "committed child"),
    ] {
        let state = [("submodule", submodule), selector];
        assert_eq!(read(&address(&state, "file"))?.bytes(), expected.as_bytes());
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

/// An implicit child path reads the commit recorded by the selected outer revision.
#[test]
fn a_revision_source_inside_a_submodule_reads_its_recorded_bytes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let origin = tempfile::tempdir()?;
    init(directory.path());
    init(origin.path());
    fs::write(origin.path().join("file"), "recorded child")?;
    commit_all(origin.path(), "initial");
    let root = directory.path();
    add_submodule(root, origin.path(), "vendor/lib");
    commit_all(root, "record child");
    git(root, &["tag", "recorded"]);
    fs::write(root.join("vendor/lib/file"), "later child")?;
    commit_all(&root.join("vendor/lib"), "move child");
    commit_all(root, "move gitlink");
    let (policy, cache) = reader(root);
    for (selectors, path) in [
        (vec![("revision", "recorded")], "vendor/lib/file"),
        (
            vec![("revision", "recorded"), ("submodule", "vendor/lib")],
            "file",
        ),
    ] {
        let source = address(&selectors, path);
        let read = super::local_source_bytes(&source, &policy, &cache, &|| false)?;
        assert_eq!(read.bytes(), b"recorded child");
        assert_eq!(read.address().target(), source.target());
    }
    let source = address(&[("revision", "HEAD")], "vendor/lib/file");
    assert_eq!(
        super::local_source_bytes(&source, &policy, &cache, &|| false)?.bytes(),
        b"later child"
    );
    fs::write(root.join(".gitignore"), "vendor/\n")?;
    let (policy, cache) = reader(root);
    assert!(super::local_source_bytes(&source, &policy, &cache, &|| false).is_err());
    Ok(())
}

#[test]
fn source_byte_bound_applies_to_whole_files_and_slices() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let bound = usize::try_from(rift_protocol::read::SOURCE_READ_BYTES_MAX)?;
    fs::write(directory.path().join("file.bin"), vec![0xff; bound + 1])?;
    commit_all(directory.path(), "bounded source");
    let (policy, cache) = reader(directory.path());
    let read =
        |address: &SourceAddress| super::local_source_bytes(address, &policy, &cache, &|| false);
    for state in [vec![], vec![("cached", "true")], vec![("revision", "HEAD")]] {
        let whole = address(&state, "file.bin");
        assert!(read(&whole).is_err());
        let file = super::resolved_file(&whole, &policy, &cache, &|| false)?;
        assert_eq!(
            file.bytes.len(),
            bound + 1,
            "a whole file has its own bound"
        );
        let missing = super::resolved_file(&address(&state, "absent"), &policy, &cache, &|| false)
            .map(|file| file.bytes)
            .expect_err("no such file");
        assert_eq!(
            missing.slug(),
            rift_error::errors::server::read_not_found::SLUG,
            "{state:?}"
        );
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

#[test]
fn source_metadata_matches_local_placement_for_nested_and_equal_range_nodes() -> TestResult {
    use rift_core::LanguageFileSelections;
    use rift_protocol::configuration::HistoryConfiguration;
    use rift_protocol::dependencies::{DependenciesConfiguration, DependencyResolution};
    use rift_protocol::read::SourceUnitSpan;
    use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceInclude};
    use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};
    for (text, names) in [
        (
            "pub mod lamp { pub fn light() -> u8 { 1 + 2 } }\n",
            vec!["lamp", "light"],
        ),
        ("pub fn beacon() {}", vec!["beacon"]),
        (
            "pub mod lamp {\r\n    pub fn light() -> u8 { 1 + 2 }\r\n}\r\n",
            vec!["lamp", "light"],
        ),
    ] {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='probe'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(root.path().join("lib.rs"), text)?;
        fs::File::options()
            .write(true)
            .open(root.path().join("lib.rs"))?
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))?;
        let reads = crate::ReadService::build_with_languages(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            HistoryConfiguration::default(),
            DependenciesConfiguration {
                resolution: DependencyResolution::Static,
                ..DependenciesConfiguration::default()
            },
        )?;
        let mut request = ReadSourceParams::bytes(SourceAddress::local_file("lib.rs")?);
        request.include.insert(SourceInclude::Syntax);
        let policy = reads.source_policy().ok_or("source policy")?;
        let cache = WorkspaceContentCache::default();
        let ReadSourceResult::Read(read) = reads.read_source(&request, policy, &cache)? else {
            panic!("source bytes")
        };
        let elements = read.syntax.as_ref().ok_or("established syntax")?;
        for name in names {
            let id = crate::read::tests::declared_fqdn(&reads, name)?;
            let request = SymbolCandidatesParams {
                fqdn: id.clone(),
                revision: None,
                source: None,
                binding: None,
                include: std::collections::BTreeSet::default(),
                page: 1,
                max_results: rift_protocol::read::MAX_RESULTS_DEFAULT,
            };
            let SymbolCandidatesResult { candidates, .. } =
                reads.symbol_candidates(&request, &reads.local_context()?)?;
            let revision = reads.served_revision()?;
            for source in candidates
                .into_iter()
                .flat_map(|candidate| candidate.sources)
            {
                let span = SourceUnitSpan {
                    unit: crate::read::file_id(&super::super::publication_path(&source.uri)?),
                    range: source.uri.range().cloned().ok_or("source range")?,
                };
                assert_source_projection(&id, &revision, &span, &read, text, name)?;
            }
            if name == "beacon" {
                assert!(
                    elements
                        .iter()
                        .enumerate()
                        .any(|(index, left)| elements[index + 1..]
                            .iter()
                            .any(|right| left.range == right.range && left.kind != right.kind)),
                    "fixture exercises equal-range grammar nodes"
                );
            }
        }
    }
    Ok(())
}

fn assert_source_projection(
    id: &rift_protocol::read::SymbolAddress,
    revision: &rift_protocol::revision::Revision,
    span: &rift_protocol::read::SourceUnitSpan,
    read: &rift_protocol::source_bytes::SourceRead,
    text: &str,
    name: &str,
) -> TestResult {
    let elements = read.syntax.as_ref().ok_or("established syntax")?;
    let held = elements
        .iter()
        .filter(|element| {
            element
                .contribution
                .as_ref()
                .is_some_and(|source| source.range() == Some(&span.range))
        })
        .collect::<Vec<_>>();
    assert_eq!(held.first().ok_or("item syntax")?.range, span.range);
    let indexes = held
        .iter()
        .enumerate()
        .map(|(index, element)| (element.index, index))
        .collect::<std::collections::BTreeMap<_, _>>();
    let expected = held
        .iter()
        .enumerate()
        .map(|(index, element)| {
            vec![
                index.to_string(),
                element.kind.0.clone(),
                element.range.start.to_string(),
                element.range.end.to_string(),
                text[usize::try_from(element.range.start).expect("fixture offset")
                    ..usize::try_from(element.range.end).expect("fixture offset")]
                    .to_owned(),
                element
                    .parent
                    .and_then(|parent| indexes.get(&parent))
                    .map_or_else(|| "unbound".to_owned(), ToString::to_string),
            ]
        })
        .collect::<Vec<_>>();
    let actual = source_projection_rows(id, revision, span, read)?;
    assert_eq!(
        actual, expected,
        "same placement, indexes, parents and bytes for {name}"
    );
    if name == "lamp" {
        assert!(!held.iter().any(|element| element.kind.0 == "function_item"));
    }
    Ok(())
}

fn source_projection_rows(
    id: &rift_protocol::read::SymbolAddress,
    revision: &rift_protocol::revision::Revision,
    span: &rift_protocol::read::SourceUnitSpan,
    read: &rift_protocol::source_bytes::SourceRead,
) -> Result<Vec<Vec<String>>, Box<dyn std::error::Error>> {
    use rift_search::sparql::{
        GraphAnswer, GraphDataset, GraphLimits, GraphQuery, GraphTerm, QueryCancellation,
        RevisionIri, SyntaxLocation,
    };
    let mut dataset = GraphDataset::builder(GraphLimits::default());
    dataset.insert_contribution_syntax(
        id,
        &RevisionIri::of(revision)?,
        SyntaxLocation {
            unit: &span.unit,
            range: &span.range,
        },
        read,
        true,
    )?;
    let dataset = dataset.build();
    let query = GraphQuery::parse(
        "SELECT ?index ?kind ?start ?end ?source ?parent { ?node a :SyntaxElement; :index ?index; :kind ?kind; :source ?source; :range [ :start ?start; :end ?end ] OPTIONAL { ?node :parent/:index ?parent } } ORDER BY ?index",
        dataset.limits(),
    )?;
    let Ok(GraphAnswer::Solutions(table)) = dataset.evaluate(&query, &QueryCancellation::new())?
    else {
        panic!("syntax rows")
    };
    let actual = table
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|term| match term {
                    Some(GraphTerm::Literal { value, .. }) => value,
                    None => "unbound".to_owned(),
                    other => panic!("syntax literal: {other:?}"),
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    Ok(actual)
}

/// #2069: the path an index lists reads the same saved bytes through the sources reader.
#[test]
fn saved_sources_read_the_composed_path_the_index_lists() -> TestResult {
    for stored in ["caf\u{e9}.rs", "cafe\u{301}.rs"] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let bytes = b"pub fn accent() {}\r\n";
        fs::write(root.join(stored), bytes)?;
        let index = rift_index::WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )?;
        let (policy, cache) = reader(root);
        for file in index.files() {
            assert_eq!(file.path().as_str(), "caf\u{e9}.rs");
            let uri = address(&[], file.path().as_str());
            let source = super::local_source_bytes(&uri, &policy, &cache, &|| false)?;
            assert_eq!(source.bytes(), bytes);
        }
        assert_eq!(index.files().count(), 1);
    }
    Ok(())
}
