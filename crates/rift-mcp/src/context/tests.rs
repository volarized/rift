use std::fs;
use std::path::PathBuf;

use rift_history::fixture::{commit_all, git, init, printed_folder};
use rift_protocol::context::{ReadContext, Worktree};

use super::{AddressWorktrees, ContextReads, ResolvedContext, resolve_context, worktree_rows};

/// A main worktree on `main` with two commits, `agent-a` on `feat/toml-errors` one commit
/// ahead, the detached `codex-1` at `main~1`, and the tag and the branch `dual`.
struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("temp dir");
        let root = fs::canonicalize(directory.path()).expect("root");
        init(&root);
        fs::write(root.join("lib.rs"), "pub fn first() {}\n").expect("file");
        commit_all(&root, "first");
        fs::write(root.join("lib.rs"), "pub fn second() {}\n").expect("file");
        commit_all(&root, "second");
        git(
            &root,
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
        fs::create_dir_all(agent.join("src")).expect("folder");
        fs::write(agent.join("src/lib.rs"), "pub fn third() {}\n").expect("file");
        commit_all(&agent, "third");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                ".codex/worktrees/codex-1",
                "HEAD~1",
            ],
        );
        git(&root, &["tag", "-a", "-m", "dual", "dual", "HEAD~1"]);
        git(&root, &["branch", "dual", "HEAD"]);
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
        Self {
            _directory: directory,
            root,
        }
    }

    fn agent(&self) -> PathBuf {
        self.root.join(".claude/worktrees/agent-a")
    }

    fn resolve(&self, context: &str) -> ResolvedContext {
        resolve_context(&self.root, &ReadContext::parse(context).expect("context"))
            .expect("resolved context")
    }

    fn commit(&self, rev: &str) -> String {
        rift_history::Repository::open(&self.root)
            .expect("repository")
            .resolve(rev)
            .expect("revision")
            .commit_id()
    }
}

fn commit_of(resolved: &ResolvedContext) -> (Option<&str>, String) {
    let ContextReads::Commit(named) = resolved.reads() else {
        panic!("context reads a commit");
    };
    (named.reference(), named.revision().commit_id())
}

#[test]
fn no_context_reads_the_live_files_of_the_main_worktree() {
    let fixture = Fixture::new();

    let resolved = fixture.resolve("");

    assert_eq!(resolved.reads(), &ContextReads::Live);
    assert_eq!(resolved.worktree().root(), fixture.root);
    assert_eq!(resolved.worktree().branch(), Some("main"));
    let head = fixture.commit("HEAD");
    assert_eq!(resolved.worktree().head(), Some(head.as_str()));
    assert_eq!(resolved.context().to_string(), "worktree=. (main worktree)");
}

#[test]
fn a_worktree_resolves_by_name_and_by_a_folder_inside_it() {
    let fixture = Fixture::new();
    let folder = fixture.agent().join("src");

    let by_name = fixture.resolve("worktree=agent-a");
    let by_folder = fixture.resolve(&format!("worktree={}", folder.display()));
    let by_file = fixture.resolve(&format!("worktree={}", folder.join("lib.rs").display()));
    let main_folder = resolve_context(
        &fixture.agent(),
        &ReadContext::default().with_worktree(Worktree::Path(fixture.root.display().to_string())),
    )
    .expect("main folder context");

    assert_eq!(by_name, by_folder);
    assert_eq!(by_name, by_file);
    let printed = by_name.answer().worktree;
    assert_eq!(by_name, fixture.resolve(&format!("worktree={printed}")));
    assert_eq!(by_folder.worktree().root(), fixture.agent());
    assert_eq!(by_folder.worktree().branch(), Some("feat/toml-errors"));
    assert_eq!(by_folder.context().value(), "worktree=agent-a");
    assert_eq!(main_folder.worktree().worktree(), &Worktree::Main);
    let codex = fixture.resolve("worktree=codex-1");
    assert_eq!(codex.worktree().branch(), None);
}

/// A worktree with a null `HEAD`, as `git worktree add` writes it first, is refused by its
/// folder; the others resolve, and a refusal that lists worktrees lists them all.
#[test]
fn a_worktree_with_a_null_head_leaves_the_others_readable() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join(".git/worktrees/codex-1/HEAD"),
        format!("{}\n", "0".repeat(40)),
    )
    .expect("null HEAD");

    assert_eq!(
        fixture.resolve("worktree=.").worktree().root(),
        fixture.root
    );
    assert_eq!(
        fixture.resolve("worktree=agent-a").worktree().root(),
        fixture.agent()
    );
    let broken = ReadContext::parse("worktree=codex-1").expect("context");
    let error = resolve_context(&fixture.root, &broken).expect_err("unreadable worktree");
    assert_eq!(error.slug(), rift_error::errors::history::storage::SLUG);
    assert!(error.message().contains("worktree=codex-1"), "{error}");
    let listed = AddressWorktrees::of(&fixture.root)
        .expect("several worktrees")
        .context_required();
    assert!(listed.message().contains("worktree=codex-1"), "{listed}");
}

#[test]
fn relative_and_outside_worktree_paths_list_every_worktree() {
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().expect("outside folder");
    let listed = worktree_rows(
        &rift_history::Repository::open(&fixture.root)
            .expect("repository")
            .worktrees()
            .expect("worktrees")
            .iter()
            .map(super::ContextWorktree::from_git)
            .collect::<Vec<_>>(),
    );

    for path in [
        "./lib.rs".to_owned(),
        "../agent-a".to_owned(),
        ".claude/worktrees/agent-a/src/lib.rs".to_owned(),
        outside.path().display().to_string(),
        fixture.root.join("missing.rs").display().to_string(),
    ] {
        let context = ReadContext::parse(&format!("worktree={path}")).expect("path context");
        let error = resolve_context(&fixture.root, &context).expect_err("path refused");
        assert_eq!(
            error.slug().as_str(),
            "rift.server.context_worktree_unknown"
        );
        assert_eq!(
            error.message(),
            format!(
                "There is no worktree {path} in this repository. Available worktrees are:\n\n{listed}"
            )
        );
    }
}

#[test]
fn worktrees_with_the_same_folder_name_resolve_by_their_git_names() {
    let fixture = Fixture::new();
    git(
        &fixture.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".rift/worktrees/agent-a",
        ],
    );
    let other = fixture.root.join(".rift/worktrees/agent-a");

    assert_eq!(
        fixture.resolve("worktree=agent-a").worktree().root(),
        fixture.agent()
    );
    let named = fixture.resolve("worktree=agent-a1");
    assert_eq!(named.worktree().root(), other);
    assert_eq!(named.context().value(), "worktree=agent-a1");
    assert_eq!(
        fixture.resolve(&format!("worktree={}", other.join("lib.rs").display())),
        named
    );
}

#[cfg(unix)]
#[test]
fn symlinked_worktree_paths_and_roots_resolve_to_the_same_checkout() {
    let fixture = Fixture::new();
    let directory = tempfile::tempdir().expect("symlink folder");
    let alias = directory.path().join("example-project");
    std::os::unix::fs::symlink(&fixture.root, &alias).expect("symlink");
    git(
        &fixture.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            alias
                .join(".rift/worktrees/agent-a")
                .to_str()
                .expect("UTF-8 path"),
        ],
    );

    let named = fixture.resolve("worktree=agent-a1");
    for root in [&fixture.root, &alias] {
        let path = root.join(".rift/worktrees/agent-a/lib.rs");
        assert_eq!(
            fixture.resolve(&format!("worktree={}", path.display())),
            named
        );
    }
    assert_eq!(
        fixture.resolve(&format!("worktree={}", alias.join("lib.rs").display())),
        fixture.resolve("worktree=.")
    );
}

#[test]
fn each_revision_row_resolves_as_git_does() {
    let fixture = Fixture::new();
    let main = fixture.commit("main");
    let parent = fixture.commit("main~1");

    assert_eq!(
        commit_of(&fixture.resolve("revision=main")),
        (Some("refs/heads/main"), main.clone())
    );
    assert_eq!(
        commit_of(&fixture.resolve("revision=origin/main")),
        (Some("refs/remotes/origin/main"), parent.clone())
    );
    assert_eq!(
        commit_of(&fixture.resolve("revision=dual")),
        (Some("refs/tags/dual"), parent.clone())
    );
    assert_eq!(
        commit_of(&fixture.resolve(&format!("revision={}", &main[..8]))),
        (None, main.clone())
    );
    assert_eq!(
        commit_of(&fixture.resolve("revision=main~1")),
        (None, parent.clone())
    );
    let agent_parent = fixture.resolve("worktree=agent-a&revision=HEAD~1");
    assert_eq!(commit_of(&agent_parent), (None, main.clone()));
    assert_eq!(
        agent_parent.context().value(),
        "worktree=agent-a&revision=HEAD~1"
    );
    assert_eq!(
        commit_of(&fixture.resolve("revision=HEAD~1")),
        (None, parent)
    );
}

#[test]
fn staged_reads_the_index_of_its_worktree() {
    let fixture = Fixture::new();

    let staged = fixture.resolve("worktree=agent-a&staged=true");

    let ContextReads::Staged { index } = staged.reads() else {
        panic!("context reads the staged files");
    };
    assert!(
        index.ends_with("worktrees/agent-a/index"),
        "{}",
        index.display()
    );
}

#[test]
fn a_package_and_a_profile_resolve() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root.join("docs")).expect("docs");
    fs::write(
        fixture.root.join("rift.toml"),
        "[profiles.docs]\nroot = 'docs'\n",
    )
    .expect("toml");

    let resolved = fixture.resolve("package=pkg:cargo/serde@1.0.228&profile=docs");

    assert_eq!(
        resolved.package().map(ToString::to_string).as_deref(),
        Some("pkg:cargo/serde@1.0.228")
    );
    let profile = resolved.profile().expect("profile");
    assert_eq!(profile.name, "docs");
    assert_eq!(profile.root, fixture.root.join("docs"));
    let unknown = resolve_context(
        &fixture.root,
        &ReadContext::parse("profile=web").expect("context"),
    )
    .expect_err("unknown profile");
    assert_eq!(
        unknown.slug().as_str(),
        "rift.server.context_profile_unknown"
    );
    assert_eq!(
        unknown.message(),
        "context names profile web, which rift.toml does not define; the profiles are docs"
    );
}

#[test]
fn an_unknown_worktree_lists_every_worktree() {
    let fixture = Fixture::new();
    let root = printed_folder(&fixture.root);
    let agent = printed_folder(&fixture.agent());
    let codex = printed_folder(&fixture.root.join(".codex/worktrees/codex-1"));

    let error = resolve_context(
        &fixture.root,
        &ReadContext::parse("worktree=agent-c").expect("context"),
    )
    .expect_err("unknown worktree");

    let width = codex.len().max(agent.len());
    let expected = format!(
        "There is no worktree agent-c in this repository. Available worktrees are:\n\n\
         context: worktree=.        | {root:<width$}  | main\n\
         context: worktree=agent-a  | {agent:<width$}  | feat/toml-errors\n\
         context: worktree=codex-1  | {codex:<width$}  | detached"
    );
    assert_eq!(error.message(), expected);
    assert_eq!(
        crate::failure::wire_code_for_error(&error).as_deref(),
        Some("invalid_request")
    );
}

#[test]
fn worktree_rows_match_the_mock_layout() {
    let rows = worktree_rows(&[
        super::ContextWorktree {
            worktree: Worktree::Main,
            root: PathBuf::from("/work/example-project"),
            branch: Some("main".to_owned()),
            head: None,
            created: None,
            unreadable: None,
        },
        super::ContextWorktree {
            worktree: Worktree::Name("agent-a".to_owned()),
            root: PathBuf::from("/work/example-project/.claude/worktrees/agent-a"),
            branch: Some("feat/toml-errors".to_owned()),
            head: None,
            created: None,
            unreadable: None,
        },
        super::ContextWorktree {
            worktree: Worktree::Name("codex-1".to_owned()),
            root: PathBuf::from("/work/example-project/.codex/worktrees/codex-1"),
            branch: None,
            head: None,
            created: None,
            unreadable: None,
        },
    ]);

    assert_eq!(
        rows,
        "context: worktree=.        | /work/example-project                            | main\n\
         context: worktree=agent-a  | /work/example-project/.claude/worktrees/agent-a  | feat/toml-errors\n\
         context: worktree=codex-1  | /work/example-project/.codex/worktrees/codex-1   | detached"
    );
}

/// Windows writes a canonical folder as `\\?\C:\work`; an answer and an error print
/// `C:\work`, which a context takes back.
#[test]
fn a_printed_root_has_no_verbatim_prefix() {
    let worktree = super::ContextWorktree {
        worktree: Worktree::Main,
        root: PathBuf::from(r"\\?\C:\work\example-project"),
        branch: Some("main".to_owned()),
        head: None,
        created: None,
        unreadable: None,
    };
    assert_eq!(
        worktree_rows(std::slice::from_ref(&worktree)),
        r"context: worktree=.  | C:\work\example-project  | main"
    );
    let resolved = ResolvedContext {
        context: ReadContext::default(),
        worktree,
        reads: ContextReads::Live,
        profile: None,
    };
    assert_eq!(resolved.answer().worktree, r"C:\work\example-project");
}

#[test]
fn a_call_without_context_lists_the_main_worktree_then_the_newest_first() {
    let made = |seconds| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds));
    let worktrees = super::AddressWorktrees {
        served: Worktree::Main,
        worktrees: vec![
            super::ContextWorktree {
                worktree: Worktree::Main,
                root: PathBuf::from("/work/example-project"),
                branch: Some("main".to_owned()),
                head: None,
                created: None,
                unreadable: None,
            },
            super::ContextWorktree {
                worktree: Worktree::Name("agent-a".to_owned()),
                root: PathBuf::from("/work/example-project/.claude/worktrees/agent-a"),
                branch: Some("feat/toml-errors".to_owned()),
                head: None,
                created: made(10),
                unreadable: None,
            },
            super::ContextWorktree {
                worktree: Worktree::Name("codex-1".to_owned()),
                root: PathBuf::from("/work/example-project/.codex/worktrees/codex-1"),
                branch: None,
                head: None,
                created: made(20),
                unreadable: None,
            },
        ],
    };

    let error = worktrees.context_required();

    assert_eq!(error.slug().as_str(), "rift.server.context_required");
    assert_eq!(
        error.message(),
        "context is required: this repository has several worktrees. Pass the context of the \
         worktree whose folder holds your working directory:\n\n\
         context: worktree=.        | /work/example-project                            | main\n\
         context: worktree=codex-1  | /work/example-project/.codex/worktrees/codex-1   | detached\n\
         context: worktree=agent-a  | /work/example-project/.claude/worktrees/agent-a  | feat/toml-errors"
    );
    assert_eq!(
        crate::failure::wire_code_for_error(&error).as_deref(),
        Some("invalid_request")
    );
}

#[test]
fn a_printed_context_line_reads_the_same_worktree_or_branch() {
    let fixture = Fixture::new();
    let folder = fixture.agent().join("src");
    let contexts = [
        String::new(),
        format!("worktree={}", folder.display()),
        "worktree=agent-a".to_owned(),
        "revision=main".to_owned(),
        "worktree=agent-a&revision=HEAD~1".to_owned(),
        "staged=true".to_owned(),
        "revision=dual".to_owned(),
    ];

    for context in contexts {
        let first = fixture.resolve(&context).answer();
        let line = format!("context: {first}");
        let again = resolve_context(
            &fixture.agent(),
            &ReadContext::parse(&line).expect("printed line parses"),
        )
        .expect("printed line resolves")
        .answer();

        assert_eq!(again, first, "{line}");
    }
}

#[test]
fn the_answer_context_names_the_checkout_and_the_revision() {
    let fixture = Fixture::new();

    let live = fixture.resolve("");
    let branch = fixture.resolve("revision=main");
    let parent = fixture.resolve("worktree=agent-a&revision=HEAD~1");
    let tag = fixture.resolve("revision=dual");

    let head = fixture.commit("HEAD");
    assert_eq!(
        serde_json::to_value(live.answer()).expect("json"),
        serde_json::json!({
            "value": "worktree=.",
            "worktree": printed_folder(&fixture.root),
            "branch": "main",
            "head": head,
        })
    );
    assert_eq!(
        serde_json::to_value(branch.answer()).expect("json"),
        serde_json::json!({
            "value": "worktree=.&revision=main",
            "worktree": printed_folder(&fixture.root),
            "ref": "refs/heads/main",
            "commit": head,
        })
    );
    assert_eq!(
        branch.answer().to_string(),
        "worktree=.&revision=main (main worktree)"
    );
    let parent_answer = parent.answer();
    assert_eq!(
        parent_answer.to_string(),
        "worktree=agent-a&revision=HEAD~1"
    );
    assert_eq!(parent_answer.reference, None);
    assert_eq!(parent_answer.commit, Some(head));
    assert_eq!(tag.answer().reference.as_deref(), Some("refs/tags/dual"));
}

/// A source read and a preview hold authored bytes: a file that is one complete explicit
/// address keeps its bytes, while the typed address fields beside them are spelled short.
#[test]
fn authored_text_and_previews_keep_a_complete_address() {
    let explicit = "rift://source?namespace=local&project=local&worktree=local&path=a.rs";
    let mut answer = serde_json::json!({
        "sources": [{"source": explicit, "text": explicit}],
        "symbols": [{"sources": [{"source": explicit, "preview": explicit}]}],
    });
    assert!(super::name_typed(None, &mut answer));
    let short = "rift://source?namespace=local&path=a.rs";
    assert_eq!(answer["sources"][0]["source"], short);
    assert_eq!(answer["sources"][0]["text"], explicit);
    assert_eq!(answer["symbols"][0]["sources"][0]["source"], short);
    assert_eq!(answer["symbols"][0]["sources"][0]["preview"], explicit);
}
