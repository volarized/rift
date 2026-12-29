use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::WorkingForm;
use crate::fixture::{commit_all, git, init};
use crate::{GitIndexSource, Repository};

/// git-lfs 3.8.0's pointers for `binary payload of unedited\n` (27 bytes)
/// and `binary payload of edited\n` (25 bytes).
const UNEDITED_POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:84479338e39d2628d302e12c4dfc313cb10e7c1c2aa907b3a8b5a1b24fb61bf2\nsize 27\n";
const EDITED_POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:b0871cd408e4945b7e14b30515c92ba77c33e44e6d35f3ed2529d9415609b3e1\nsize 25\n";

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        fs::write(root.join(path), text).expect("fixture file");
    }
}

/// A driver command that leaves a marker file behind whenever git starts it,
/// so a test proves no read ran it.
fn marking_driver(root: &Path) -> (PathBuf, String) {
    let marker = root.join(".git/driver-ran");
    let command = format!("sh -c 'touch \"{}\"; cat'", shell_path(&marker));
    (marker, command)
}

/// `path` as the shell git starts a driver through reads it. That shell takes `\` for an
/// escape character, so a Windows path spells each separator `/`, the form Git for
/// Windows' shell reads as the same path.
fn shell_path(path: &Path) -> String {
    rift_core::without_verbatim_prefix(path)
        .display()
        .to_string()
        .replace('\\', "/")
}

/// Every path below `directory`, relative to it; empty when `directory` does not exist.
///
/// A host with git-lfs installed configures its filter for every repository, so the
/// fixture's own `git add` may already have run it and left `.git/lfs` behind. A read
/// proves it stores nothing there by leaving this listing as it found it.
fn listing(directory: &Path) -> BTreeSet<PathBuf> {
    let mut entries = BTreeSet::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let Ok(children) = fs::read_dir(&folder) else {
            continue;
        };
        for child in children {
            let path = child.expect("a listed entry").path();
            if path.is_dir() {
                pending.push(path.clone());
            }
            let relative = path
                .strip_prefix(directory)
                .expect("below the listed folder");
            entries.insert(relative.to_path_buf());
        }
    }
    entries
}

#[test]
fn a_comparison_over_lfs_paths_starts_no_driver_and_stores_nothing() {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    write(
        root,
        &[
            ("edited.bin", EDITED_POINTER),
            ("unedited.bin", UNEDITED_POINTER),
        ],
    );
    commit_all(root, "pointers");
    write(root, &[(".gitattributes", "*.bin filter=lfs -text\n")]);
    commit_all(root, "attributes");
    let (marker, command) = marking_driver(root);
    for key in [
        "filter.lfs.clean",
        "filter.lfs.smudge",
        "filter.lfs.process",
    ] {
        git(root, &["config", key, &command]);
    }
    git(root, &["config", "filter.lfs.required", "true"]);
    write(
        root,
        &[
            ("edited.bin", "binary payload of EDITED\n"),
            ("unedited.bin", "binary payload of unedited\n"),
        ],
    );

    let stored = listing(&root.join(".git/lfs"));

    let repository = Repository::open(root).expect("repository");
    let head = repository.resolve("HEAD").expect("head");
    let files = repository
        .tree_files(&head, &|path| {
            Path::new(path)
                .extension()
                .is_some_and(|extension| extension == "bin")
        })
        .expect("files");
    let mut forms = repository.working_forms().expect("working forms");
    for file in &files {
        assert_eq!(
            forms.form(file, 1024).expect("working form"),
            WorkingForm::Filtered {
                driver: "lfs".to_owned()
            }
        );
    }

    assert!(!marker.exists(), "no read starts the lfs driver");
    assert_eq!(
        listing(&root.join(".git/lfs")),
        stored,
        "no read stores an object under .git/lfs"
    );
}

#[test]
fn the_base_side_converts_built_in_filters_and_runs_no_driver() {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    let marker = root.join(".git/driver-ran");
    let command = format!("sh -c 'touch \"{}\"; tr a-z A-Z'", shell_path(&marker));
    git(root, &["config", "filter.upper.clean", &command]);
    git(root, &["config", "filter.upper.smudge", &command]);
    write(
        root,
        &[
            (
                ".gitattributes",
                "*.rs text eol=crlf\n*.up filter=upper\n*.u16 working-tree-encoding=UTF-16LE\n",
            ),
            ("lib.rs", "pub fn beacon() {\n}\n"),
            ("notes.up", "text\n"),
        ],
    );
    let utf16: Vec<u8> = "text\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
    fs::write(root.join("notes.u16"), utf16).expect("fixture file");
    commit_all(root, "base");
    fs::remove_file(&marker).expect("git add ran the clean command");
    write(root, &[("notes.up", "text\n")]);
    let repository = Repository::open(root).expect("repository");
    let head = repository.resolve("HEAD").expect("head");

    let files = repository
        .tree_files(&head, &|path| path != ".gitattributes")
        .expect("files");
    let mut converter = repository.working_forms().expect("working forms");
    let forms: Vec<WorkingForm> = files
        .iter()
        .map(|file| converter.form(file, 1024).expect("working form"))
        .collect();

    assert_eq!(
        forms,
        [
            WorkingForm::Converted(b"pub fn beacon() {\r\n}\r\n".to_vec()),
            WorkingForm::Encoded {
                encoding: "UTF-16LE".to_owned()
            },
            WorkingForm::Filtered {
                driver: "upper".to_owned()
            },
        ]
    );
    assert!(!marker.exists(), "no filter command runs during the read");
}

#[test]
fn a_working_form_past_the_byte_bound_refuses_the_blob() {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    write(root, &[("lib.rs", "pub fn beacon() {}\n")]);
    commit_all(root, "base");
    let repository = Repository::open(root).expect("repository");
    let head = repository.resolve("HEAD").expect("head");
    let files = repository.tree_files(&head, &|_| true).expect("files");
    let mut converter = repository.working_forms().expect("working forms");

    let error = converter
        .form(&files[0], 4)
        .expect_err("the blob is past 4 bytes");

    assert_eq!(
        error.slug(),
        rift_error::errors::history::blob_too_large::SLUG
    );
    assert!(
        error
            .context()
            .any(|(key, value)| key == "bytes_max" && value == "4")
    );
    let rendered = format!("{converter:?}");
    assert!(rendered.starts_with("WorkingForms"), "{rendered}");
}

fn assert_storage_refusal(error: &rift_error::RiftError, operation: &str, detail: &str) {
    assert_eq!(error.slug().as_str(), "rift.history.storage");
    assert_eq!(
        error
            .context()
            .collect::<std::collections::BTreeMap<_, _>>(),
        std::collections::BTreeMap::from([
            ("operation", operation.to_owned()),
            ("detail", detail.to_owned()),
        ])
    );
    assert_eq!(error.context().count(), 2);
    assert_eq!(
        error.message(),
        format!("repository storage failed during {operation}: {detail}")
    );
    assert_eq!(error.action(), "check repository storage and retry");
    assert!(std::error::Error::source(error).is_none());
}

#[test]
fn a_corrupt_index_refuses_working_forms_with_its_decode_detail() {
    // The converter retains the index decoder operation and detail.
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    write(root, &[("lib.rs", "pub fn beacon() {}\n")]);
    commit_all(root, "base");
    let index = root.join(".git/index");
    let original = fs::read(&index).expect("index");
    // A null checksum leaves the invalid signature for the index decoder to report.
    fs::write(&index, [0_u8; 32]).expect("corrupt index");
    let repository = Repository::open(root).expect("repository");
    let detail = "Signature mismatch - this doesn't claim to be a header file";

    let error = repository
        .working_forms()
        .expect_err("the index is corrupt");
    assert_storage_refusal(&error, "build filter pipeline", detail);

    fs::write(&index, original).expect("restore index");
    let restored = Repository::open(root).expect("repository");
    restored
        .working_forms()
        .expect("the restored index converts");
}

#[test]
fn a_boolean_working_tree_encoding_refuses_conversion_with_its_attribute_detail() {
    // Issue #535: invalid attribute values retain the filter's actual explanation.
    for attribute in ["working-tree-encoding", "-working-tree-encoding"] {
        let directory = tempfile::tempdir().expect("temp dir");
        let root = directory.path();
        init(root);
        write(root, &[("lib.rs", "pub fn beacon() {}\n")]);
        commit_all(root, "base");
        fs::write(root.join(".gitattributes"), format!("*.rs {attribute}\n")).expect("attributes");
        let repository = Repository::open(root).expect("repository");
        let head = repository.resolve("HEAD").expect("head");
        let files = repository.tree_files(&head, &|_| true).expect("files");
        let mut converter = repository.working_forms().expect("working forms");
        let error = converter
            .form(&files[0], 1024)
            .expect_err("encoding requires a name");
        assert_storage_refusal(
            &error,
            "convert to working form",
            "Encodings must be names, like UTF-16, and cannot be booleans.",
        );
    }
}

#[test]
fn a_workspace_below_the_repository_root_reads_its_own_paths() {
    for (autocrlf, expected) in [
        ("false", b"pub fn beacon() {}\n".as_slice()),
        ("true", b"pub fn beacon() {}\r\n".as_slice()),
    ] {
        let directory = tempfile::tempdir().expect("temp dir");
        let root = directory.path();
        init(root);
        git(root, &["config", "core.autocrlf", autocrlf]);
        fs::create_dir_all(root.join("sub")).expect("workspace folder");
        write(
            root,
            &[
                ("sub/lib.rs", "pub fn beacon() {}\n"),
                ("other.rs", "pub fn other() {}\n"),
            ],
        );
        commit_all(root, "base");
        write(
            root,
            &[
                ("sub/lib.rs", "pub fn beacon(flag: bool) {}\n"),
                ("sub/new.rs", "pub fn new() {}\n"),
                ("other.rs", "pub fn other(flag: bool) {}\n"),
            ],
        );
        let repository = Repository::open(&root.join("sub")).expect("repository");
        let base = repository.resolve("HEAD").expect("base");

        let files = repository.tree_files(&base, &|_| true).expect("files");
        let mut forms = repository.working_forms().expect("working forms");
        let form = forms.form(&files[0], 1024).expect("working form");

        assert_eq!(files.len(), 1, "the workspace holds its own files alone");
        assert_eq!(
            form,
            WorkingForm::Converted(expected.to_vec()),
            "core.autocrlf={autocrlf}"
        );
    }
}

/// The entries of a captured index decide a conversion, also after Git wrote another index.
#[test]
fn a_captured_index_decides_the_repository_form() {
    const CRLF: &str = "first\r\nsecond\r\n";
    const LF: &str = "first\nsecond\n";
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    write(root, &[("lib.rs", CRLF)]);
    commit_all(root, "line endings");
    git(root, &["config", "core.autocrlf", "true"]);
    let snapshot = GitIndexSource::open(root)
        .and_then(|source| source.snapshot())
        .expect("index snapshot");
    git(root, &["config", "core.autocrlf", "false"]);
    write(root, &[("lib.rs", LF)]);
    git(root, &["add", "lib.rs"]);
    git(root, &["config", "core.autocrlf", "true"]);

    let repository = Repository::open(root).expect("repository");
    let mut captured = repository.working_forms_at(&snapshot).expect("converter");
    let mut latest = repository.working_forms().expect("converter");
    for (forms, expected) in [(&mut captured, CRLF), (&mut latest, LF)] {
        assert!(!forms.has_read_index());
        let form = forms.repository_form("lib.rs", CRLF.as_bytes());
        let expected = WorkingForm::Converted(expected.as_bytes().to_vec());
        assert_eq!(form.expect("repository form"), expected);
        assert!(forms.has_read_index());
        let form = forms.repository_form("lib.rs", LF.as_bytes());
        let expected = WorkingForm::Converted(LF.as_bytes().to_vec());
        assert_eq!(form.expect("repository form"), expected);
        assert!(!forms.has_read_index(), "text without CRLF needs no entry");
    }
}

#[test]
fn the_shell_reads_a_canonical_drive_path() {
    assert_eq!(
        shell_path(Path::new(r"\\?\C:\work\example-project\own-attributes")),
        "C:/work/example-project/own-attributes"
    );
}

#[test]
fn attribute_files_are_those_above_a_path_and_those_of_the_user() {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = fs::canonicalize(directory.path()).expect("canonical root");
    init(&root);
    fs::create_dir_all(root.join("sub/deep")).expect("folders");
    let own = root.join("own-attributes");
    fs::write(&own, "*.rs text\n").expect("user attributes");
    git(&root, &["config", "core.attributesFile", &shell_path(&own)]);
    let repository = Repository::open(&root.join("sub")).expect("repository");

    let files = repository
        .attribute_files(["deep/one.rs", "deep/two.rs", "lib.rs"].into_iter())
        .expect("attribute files");

    // Git uses a drive path, while canonical paths on Windows have a verbatim prefix.
    let below = files
        .iter()
        .map(|file| rift_core::without_verbatim_prefix(file))
        .filter_map(|file| {
            file.strip_prefix(rift_core::without_verbatim_prefix(&root))
                .ok()
        })
        .collect::<BTreeSet<_>>();
    let expected = [
        ".git/info/attributes",
        ".gitattributes",
        "own-attributes",
        "sub/.gitattributes",
        "sub/deep/.gitattributes",
    ];
    assert_eq!(below, BTreeSet::from(expected.map(Path::new)));
    let mut forms = repository.working_forms().expect("converter");
    assert_eq!(
        forms
            .repository_form("deep/one.rs", b"one\r\n")
            .expect("user text rule"),
        WorkingForm::Converted(b"one\n".to_vec())
    );
}

#[test]
fn repository_forms_follow_git_input_conversions_and_the_index() {
    let directory = tempfile::tempdir().expect("temp dir");
    let root = directory.path();
    init(root);
    write(
        root,
        &[
            ("lf.rs", "first\nsecond\n"),
            ("crlf.rs", "first\r\nsecond\r\n"),
        ],
    );
    commit_all(root, "line endings");
    git(root, &["config", "core.autocrlf", "true"]);
    let repository = Repository::open(root).expect("repository");
    let mut forms = repository.working_forms().expect("converter");
    for (path, input, expected) in [
        ("lf.rs", "first\nsecond\n", "first\nsecond\n"),
        ("lf.rs", "first\r\nsecond\r\n", "first\nsecond\n"),
        ("crlf.rs", "first\r\nsecond\r\n", "first\r\nsecond\r\n"),
    ] {
        assert_eq!(
            forms
                .repository_form(path, input.as_bytes())
                .expect("repository form"),
            WorkingForm::Converted(expected.as_bytes().to_vec()),
            "{path}: {input:?}",
        );
    }
    write(root, &[(".gitattributes", "*.rs text eol=crlf ident\n")]);
    let repository = Repository::open(root).expect("repository");
    let mut forms = repository.working_forms().expect("converter");
    assert_eq!(
        forms
            .repository_form("lf.rs", b"$Id: expanded $\r\nsecond\r\n")
            .expect("repository form"),
        WorkingForm::Converted(b"$Id$\nsecond\n".to_vec()),
    );
}
