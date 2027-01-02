//! Deterministic git fixtures for tests across Rift crates.
//!
//! Every command runs with a fixed identity and clock, with signing off, and
//! with automatic maintenance off, so fixture repositories hash identically
//! across machines, never touch the developer's gpg configuration, and leave
//! no background git process behind.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One git invocation in `root` with `arguments`, and the fixture identity, clock, and
/// signing-off configuration every fixture command shares.
///
/// `root` and every argument that is a canonical Windows path lose their `\\?\` prefix:
/// Git for Windows reads that prefix as `//?/` and `git worktree add` then refuses the path
/// with "could not create leading directories".
fn command(root: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(rift_core::without_verbatim_prefix(root))
        .env("GIT_AUTHOR_NAME", "Rift Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@rift.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00 +0000")
        .env("GIT_COMMITTER_NAME", "Rift Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@rift.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00 +0000")
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            // A write such as `commit` otherwise starts a detached `git maintenance
            // run --auto`. Its `worktree-prune` task removes a worktree directory
            // that has no `gitdir` file yet, so a later `git worktree add` could
            // lose the directory it just created.
            "-c",
            "maintenance.auto=false",
        ])
        .args(arguments.iter().copied().map(git_argument));
    command
}

/// `argument` as Git reads it: a canonical Windows path without its `\\?\` prefix.
fn git_argument(argument: &str) -> &OsStr {
    rift_core::without_verbatim_prefix(Path::new(argument)).as_os_str()
}

/// `folder` as Rift prints it in an answer, a list or an error: canonical, without the
/// `\\?\` prefix Windows gives a canonical path.
///
/// # Panics
///
/// Panics when `folder` cannot be resolved.
#[must_use]
pub fn printed_folder(folder: &Path) -> String {
    let canonical = std::fs::canonicalize(folder).expect("a fixture folder must resolve");
    rift_core::without_verbatim_prefix(&canonical)
        .display()
        .to_string()
}

/// Runs one git command in `root`, panicking on failure.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero - a fixture that cannot be
/// built fails the test that needs it.
pub fn git(root: &Path, arguments: &[&str]) {
    let status = command(root, arguments).status().expect("git must run");
    assert!(status.success(), "git {arguments:?} must succeed");
}

/// Merges `branch` and requires an unresolved content conflict.
///
/// # Panics
/// Panics when git cannot run or fails without producing a conflict.
pub fn merge_conflict(root: &Path, branch: &str) {
    let output = command(root, &["merge", branch])
        .output()
        .expect("git must run");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("CONFLICT"),
        "merge must produce a conflict: {output:?}"
    );
}

/// Runs one git plumbing command in `root` with `stdin` bytes, returning its
/// trimmed stdout.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
fn plumb(root: &Path, arguments: &[&str], stdin: &[u8]) -> String {
    let mut child = command(root, arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("git must spawn");
    child
        .stdin
        .take()
        .expect("stdin must be piped")
        .write_all(stdin)
        .expect("stdin must accept the fixture bytes");
    let output = child.wait_with_output().expect("git must run");
    assert!(output.status.success(), "git {arguments:?} must succeed");
    String::from_utf8(output.stdout)
        .expect("plumbing output must be UTF-8")
        .trim()
        .to_owned()
}

/// The blob id `git hash-object` computes for the file at `path` below `root`.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
#[must_use]
pub fn hash_object(root: &Path, path: &str) -> String {
    plumb(root, &["hash-object", path], b"")
}

/// The object id of a tree named by a revision and path.
///
/// # Panics
/// Panics if Git cannot resolve the tree.
#[must_use]
pub fn tree_id(root: &Path, name: &str) -> String {
    plumb(root, &["rev-parse", "--verify", name], b"")
}

/// The file Git keeps the unpacked object `id` in, below the `.git` folder of `root`. A
/// fixture that moves it away leaves the repository as a clone that holds not every object.
///
/// # Panics
///
/// Panics when `id` is not an object id.
#[must_use]
pub fn loose_object(root: &Path, id: &str) -> PathBuf {
    let (folder, name) = id.split_at(2);
    root.join(".git/objects").join(folder).join(name)
}

/// Initializes a repository in `root` on branch `main`, with line-ending conversion off
/// in its own configuration: Rift reads that configuration, so it converts bytes as the
/// fixture's commands do whatever the machine's Git configuration sets, such as the
/// `core.autocrlf = true` Git for Windows installs.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn init(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "core.autocrlf", "false"]);
}

/// Stages everything in `root` and commits it with `message`.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_all(root: &Path, message: &str) {
    git(root, &["add", "--all"]);
    git(root, &["commit", "-q", "-m", message]);
}

/// Moves the modification time of each of `paths` below `root` a minute back, then stages
/// everything and commits it with `message`. The index Git writes is then never in the
/// same timestamp tick as a file, so Git's racy rule keeps each clean file's entry even
/// where the racy comparison counts whole seconds.
///
/// # Panics
///
/// Panics when a path cannot be opened or timed, or git cannot run or exits nonzero.
pub fn commit_settled(
    root: &Path,
    message: &str,
    paths: impl IntoIterator<Item = impl AsRef<Path>>,
) {
    // Staged while its time still tells a file from the one an earlier commit settled in the
    // same second: Git compares whole seconds and the length before it reads a file again.
    git(root, &["add", "--all"]);
    let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for path in paths {
        std::fs::File::options()
            .write(true)
            .open(root.join(path))
            .and_then(|file| file.set_modified(settled))
            .expect("a fixture file takes a settled modification time");
    }
    commit_all(root, message);
}

/// Moves the modification time of each of `paths` below `root`, a linked worktree Git just
/// checked out, a minute back and has Git record the new times. The checkout writes its files
/// and its index in one moment, so a coarse file clock gives both one time and Git's racy rule
/// then proves no file unchanged; settled, each clean file names its blob.
///
/// # Panics
///
/// Panics when a path cannot be opened or timed, or git cannot run or exits nonzero.
pub fn settle_worktree(root: &Path, paths: impl IntoIterator<Item = impl AsRef<Path>>) {
    let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for path in paths {
        std::fs::File::options()
            .write(true)
            .open(root.join(path))
            .and_then(|file| file.set_modified(settled))
            .expect("a worktree file takes a settled modification time");
    }
    git(root, &["update-index", "--refresh"]);
}

/// Stages everything in `root` and commits it with `message`, authored and committed at
/// `date`, a date git reads such as `2026-01-01T00:01:00 +0000`, so a fixture orders its
/// commits by time.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_all_at(root: &Path, message: &str, date: &str) {
    git(root, &["add", "--all"]);
    let status = command(root, &["commit", "-q", "-m", message])
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .status()
        .expect("git must run");
    assert!(status.success(), "git commit at {date} must succeed");
}

/// Commits a tree naming a subtree the object store does not hold, reachable
/// as the ref `branch`.
///
/// Plumbing writes the tree entry without resolving it, so the commit is the
/// shape a truncated or corrupted object store leaves behind: every read that
/// descends into that subtree fails.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_missing_subtree(root: &Path, branch: &str) {
    commit_missing_object(root, "040000 tree", "absent", branch);
}

/// Commits a tree naming, at `path`, a blob the object store does not hold,
/// reachable as the ref `branch`: every read of that file's bytes fails.
/// `path` is one entry of the root tree, so it holds no `/`.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_missing_blob(root: &Path, path: &str, branch: &str) {
    commit_missing_object(root, "100644 blob", path, branch);
}

/// Commits a tree whose one entry, `mode_and_kind` at `path`, names an object
/// the object store does not hold, reachable as the ref `branch`.
fn commit_missing_object(root: &Path, mode_and_kind: &str, path: &str, branch: &str) {
    let absent = "0123456789abcdef0123456789abcdef01234567";
    let entry = format!("{mode_and_kind} {absent}\t{path}\n");
    let tree = plumb(root, &["mktree", "--missing"], entry.as_bytes());
    let commit = plumb(root, &["commit-tree", &tree, "-m", "missing object"], b"");
    git(root, &["update-ref", branch, &commit]);
}

/// Commits a tree that names `path` twice, each entry with a blob of its own,
/// reachable as the ref `branch`.
///
/// `git mktree` writes the entries without checking for a repeated name, so
/// the commit is the shape `git fsck` reports as `duplicateEntries`.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_duplicate_path(root: &Path, path: &str, branch: &str) {
    let first = plumb(
        root,
        &["hash-object", "-w", "--stdin"],
        b"pub fn first() {}\n",
    );
    let second = plumb(
        root,
        &["hash-object", "-w", "--stdin"],
        b"pub fn second() {}\n",
    );
    let entries = format!("100644 blob {first}\t{path}\n100644 blob {second}\t{path}\n");
    let tree = plumb(root, &["mktree"], entries.as_bytes());
    let commit = plumb(root, &["commit-tree", &tree, "-m", "duplicate path"], b"");
    git(root, &["update-ref", branch, &commit]);
}

/// Commits the working tree's bytes of the files `names`, each directly below `root`, on top
/// of `HEAD`, and moves the branch of `HEAD` to that commit.
///
/// The tree is written through git plumbing, so the branch is the one Git file that changes:
/// `git commit` takes and releases `index.lock` first and moves the branch after it.
///
/// # Panics
///
/// Panics when a file cannot be read, or when git cannot run or exits nonzero.
pub fn commit_moving_the_branch_alone(root: &Path, message: &str, names: &[&str]) {
    let mut entries = plumb(root, &["ls-tree", "HEAD"], b"")
        .lines()
        .filter(|entry| {
            entry
                .split_once('\t')
                .is_none_or(|(_, name)| !names.contains(&name))
        })
        .fold(String::new(), |entries, entry| entries + entry + "\n");
    for name in names {
        let bytes = std::fs::read(root.join(name)).expect("a committed file must be readable");
        let blob = plumb(root, &["hash-object", "-w", "--stdin"], &bytes);
        writeln!(entries, "100644 blob {blob}\t{name}").expect("a String takes every write");
    }
    let tree = plumb(root, &["mktree"], entries.as_bytes());
    let commit = plumb(
        root,
        &["commit-tree", &tree, "-p", "HEAD", "-m", message],
        b"",
    );
    git(root, &["update-ref", "HEAD", &commit]);
}

/// Commits `count` files `wide/<index>.txt` naming one blob, on top of the
/// commit `branch` names, and moves `branch` to it.
///
/// The tree is written through git plumbing, so a commit changing more paths
/// than a comparison's bound costs one blob and one tree, not one file on
/// disk per path.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_wide_folder(root: &Path, count: usize, branch: &str) {
    let blob = plumb(root, &["hash-object", "-w", "--stdin"], b"wide\n");
    // `mktree` looks up the object of every entry: a packed blob is found in memory, a
    // loose one opens its file again for each path.
    let pack = plumb(root, &["rev-parse", "--git-path", "objects/pack/pack"], b"");
    plumb(root, &["pack-objects", "-q", &pack], blob.as_bytes());
    let mut entries = String::new();
    for index in 0..count {
        writeln!(entries, "100644 blob {blob}\t{index:06}.txt")
            .expect("a String takes every write");
    }
    let wide = plumb(root, &["mktree"], entries.as_bytes());
    let parent = plumb(root, &["rev-parse", branch], b"");
    let parent_tree = plumb(root, &["rev-parse", &format!("{parent}^{{tree}}")], b"");
    let mut listing = plumb(root, &["ls-tree", &parent_tree], b"");
    writeln!(listing, "\n040000 tree {wide}\twide").expect("a String takes every write");
    let tree = plumb(root, &["mktree"], listing.trim_start().as_bytes());
    let commit = plumb(
        root,
        &["commit-tree", &tree, "-p", &parent, "-m", "wide folder"],
        b"",
    );
    git(root, &["update-ref", branch, &commit]);
}

/// Commits a symbolic link at `path` naming `target`, in place of the entry
/// the commit `branch` names holds there, on top of that commit, and moves
/// `branch` to it. `path` is one entry of the root tree, so it holds no `/`.
///
/// The tree is written through git plumbing, so the link never touches the
/// host filesystem and the fixture builds alike on a platform where creating
/// a symbolic link needs a privilege.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_symlink_in_place(root: &Path, path: &str, target: &str, branch: &str) {
    let link = plumb(root, &["hash-object", "-w", "--stdin"], target.as_bytes());
    let parent = plumb(root, &["rev-parse", branch], b"");
    let parent_tree = plumb(root, &["rev-parse", &format!("{parent}^{{tree}}")], b"");
    let listing = plumb(root, &["ls-tree", &parent_tree], b"");
    let replaced = format!("\t{path}");
    let mut entries = String::new();
    for entry in listing.lines().filter(|entry| !entry.ends_with(&replaced)) {
        writeln!(entries, "{entry}").expect("a String takes every write");
    }
    writeln!(entries, "120000 blob {link}\t{path}").expect("a String takes every write");
    let tree = plumb(root, &["mktree"], entries.as_bytes());
    let commit = plumb(
        root,
        &["commit-tree", &tree, "-p", &parent, "-m", "link in place"],
        b"",
    );
    git(root, &["update-ref", branch, &commit]);
}

/// One file of a raw tree: the bytes of its name, and its text.
pub type RawFile<'file> = (&'file [u8], &'file str);

/// Commits a tree of `files`, each a raw byte path with its text, reachable as
/// the ref `branch`. A path is one entry of the root tree, so it holds no `/`.
///
/// The tree is built through git plumbing, so the path never touches the
/// host filesystem - the way a spelling the platform forbids, or bytes that
/// are not UTF-8, still become a committed tree entry.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_raw_paths(root: &Path, files: &[RawFile<'_>], branch: &str) {
    let tree = raw_files(root, files);
    commit_raw_tree(root, &tree, branch);
}

/// Commits `files` as [`commit_raw_paths`] does, beside a symbolic link stored as `link`.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_raw_paths_and_link(root: &Path, files: &[RawFile<'_>], link: &[u8], branch: &str) {
    let files = files
        .iter()
        .map(|(name, text)| (*name, format!("100644 blob {}", raw_blob(root, text))));
    let link = (link, format!("120000 blob {}", raw_blob(root, "target")));
    let entries: Vec<_> = files.chain([link]).collect();
    let tree = raw_tree(root, &entries);
    commit_raw_tree(root, &tree, branch);
}

/// Commits `folders`, each a name and its files, to `branch` as [`commit_raw_paths`] does.
///
/// # Panics
///
/// Panics when git cannot run or exits nonzero.
pub fn commit_raw_folders(root: &Path, folders: &[(&[u8], &[RawFile<'_>])], branch: &str) {
    let entries: Vec<_> = folders
        .iter()
        .map(|(name, files)| (*name, format!("040000 tree {}", raw_files(root, files))))
        .collect();
    let tree = raw_tree(root, &entries);
    commit_raw_tree(root, &tree, branch);
}

/// Writes a tree that holds `files` alone and answers its object id.
fn raw_files(root: &Path, files: &[RawFile<'_>]) -> String {
    let entries: Vec<_> = files
        .iter()
        .map(|(name, text)| (*name, format!("100644 blob {}", raw_blob(root, text))))
        .collect();
    raw_tree(root, &entries)
}

/// Writes a blob that holds `text` and answers its object id.
fn raw_blob(root: &Path, text: &str) -> String {
    plumb(root, &["hash-object", "-w", "--stdin"], text.as_bytes())
}

/// Writes a tree of `entries`, each a raw name and the mode, kind and id behind it.
fn raw_tree(root: &Path, entries: &[(&[u8], String)]) -> String {
    let mut lines = Vec::new();
    for (name, object) in entries {
        lines.extend_from_slice(object.as_bytes());
        lines.push(b'\t');
        lines.extend_from_slice(name);
        lines.push(0);
    }
    plumb(root, &["mktree", "-z"], &lines)
}

fn commit_raw_tree(root: &Path, tree: &str, branch: &str) {
    let commit = plumb(root, &["commit-tree", tree, "-m", "raw path"], b"");
    git(root, &["update-ref", branch, &commit]);
}

/// Initializes reftable storage, skipping only when Git predates its introduction.
///
/// # Panics
/// Panics when Git cannot run, its version cannot be read, or initialization fails.
#[must_use]
pub fn init_reftable(root: &Path) -> bool {
    let version = command(root, &["version"]).output().expect("Git version");
    assert!(version.status.success(), "Git must report its version");
    let text = String::from_utf8(version.stdout).expect("Git version text");
    let number = text.split_whitespace().nth(2).expect("Git version number");
    let mut parts = number.split('.');
    let major = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .expect("major version");
    let minor = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .expect("minor version");
    if (major, minor) < (2, 45) {
        eprintln!("skipping reftable test: installed Git {number} is older than 2.45");
        return false;
    }
    git(root, &["init", "-q", "-b", "main", "--ref-format=reftable"]);
    git(root, &["config", "core.autocrlf", "false"]);
    true
}
