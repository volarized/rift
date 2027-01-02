use std::fs;
use std::path::PathBuf;

use rift_history::fixture::{commit_all, git, init, printed_folder};
use rift_protocol::context::{ReadContext, Worktree};

use super::{
    AddressWorktrees, ContextReads, ResolvedContext, accept_addresses, change_selection,
    resolve_context, worktree_rows,
};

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

/// A repository that cannot be opened is refused with its cause, also for live reads.
#[test]
fn unreadable_repository_configuration_refuses_context_resolution() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join(".git/config"), "[core\n").expect("invalid Git configuration");
    let expected =
        rift_history::Repository::open(&fixture.root).expect_err("invalid configuration");
    assert_eq!(expected.slug(), rift_error::errors::history::storage::SLUG);
    assert!(
        expected.message().contains("discover repository"),
        "{expected}"
    );
    assert!(expected.message().contains("config"), "{expected}");
    let error = resolve_context(&fixture.root, &ReadContext::default())
        .expect_err("a failed repository open refuses live reads");
    assert_eq!(error.to_string(), expected.to_string());
}

/// A bare repository has no main checkout. Its only linked checkout supplies the
/// default context, including revisions and both sides of a change (#2003).
#[test]
fn one_checkout_of_a_bare_repository_needs_no_context() {
    let directory = tempfile::tempdir().expect("temporary folder");
    let root = directory.path().canonicalize().expect("root");
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn first() {}\n").expect("source");
    commit_all(&root, "first");
    git(&root, &["clone", "-q", "--bare", ".", "repository.git"]);
    let bare = root.join("repository.git");
    git(&bare, &["worktree", "add", "-q", "-b", "one", "../one"]);
    let checkout = root.join("one").canonicalize().expect("checkout");
    let named = Worktree::Name("one".to_owned());

    assert!(AddressWorktrees::of(&checkout).is_none());
    for value in ["", "revision=one", "staged=true"] {
        let resolved = resolve_context(&checkout, &ReadContext::parse(value).expect("context"))
            .expect("the only checkout supplies the default");
        assert_eq!(resolved.worktree().root(), checkout);
        assert_eq!(resolved.context().worktree(), &named);
    }
    let (selection, from, to) =
        change_selection(&checkout, rift_protocol::change::ChangeParams::default())
            .expect("change reads the only checkout");
    assert_eq!(from.value.worktree(), &named);
    assert_eq!(to.value.worktree(), &named);
    assert_eq!(selection.from, selection.to);

    git(&bare, &["worktree", "add", "-q", "-b", "two", "../two"]);
    let listed = AddressWorktrees::of(&checkout).expect("two checkouts require context");
    let refusal = listed.context_required();
    assert!(refusal.message().contains("worktree=one"), "{refusal}");
    assert!(refusal.message().contains("worktree=two"), "{refusal}");
    assert!(resolve_context(&checkout, &ReadContext::default()).is_err());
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
    let mut listed = super::ListedCheckouts::default();
    let codex = fixture.root.join(".codex/worktrees/codex-1");
    listed.addresses(&codex).expect("before the edit");
    fs::write(
        fixture.root.join(".git/worktrees/codex-1/HEAD"),
        format!("{}\n", "0".repeat(40)),
    )
    .expect("null HEAD");

    let mut arguments = serde_json::json!({
        "context": "worktree=codex-1",
        "source": "rift://source?namespace=local&worktree=codex-1&path=src/lib.rs",
    });
    accept_addresses(
        &mut listed,
        &codex,
        "sources",
        arguments.as_object().expect("arguments"),
    )
    .expect("the call still reads its first listing");
    super::address_folders(&mut listed, &codex, &mut arguments);
    let source = rift_protocol::identity::SourceAddress::parse(
        arguments["source"].as_str().expect("address"),
    )
    .expect("source");
    assert_eq!(source.selector("worktree"), codex.to_str());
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

/// A route to a branch can be selected before Git finishes creating another
/// checkout. The address of that checkout becomes readable within the same call.
#[test]
fn a_source_checks_a_repaired_head_before_refusing_the_address() {
    let fixture = Fixture::new();
    let head = fixture.root.join(".git/worktrees/codex-1/HEAD");
    let original = fs::read(&head).expect("detached HEAD");
    fs::write(&head, format!("{}\n", "0".repeat(40))).expect("null HEAD");
    let mut listed = fixture.resolve("revision=main").into_checkouts();
    fs::write(&head, original).expect("restore HEAD");
    let arguments = serde_json::json!({
        "context": "revision=main",
        "source": "rift://source?namespace=local&worktree=codex-1&path=lib.rs",
    });
    accept_addresses(
        &mut listed,
        &fixture.root,
        "sources",
        arguments.as_object().expect("arguments"),
    )
    .expect("the checkout finished opening");
    let (checkout, _) = listed
        .checkout(&fixture.root, &Worktree::Name("codex-1".to_owned()))
        .expect("the refreshed listing serves the rest of the call");
    assert_eq!(
        checkout.root(),
        fixture.root.join(".codex/worktrees/codex-1")
    );
}

/// A folder on a network share that holds no worktree is refused from its text. The address
/// is reserved for documentation, so resolving it would wait for an answer.
#[cfg(windows)]
#[test]
fn a_folder_on_another_share_is_an_unknown_worktree_without_a_wait() {
    let fixture = Fixture::new();
    for path in [
        r"\\192.0.2.1\projects\agent-a",
        r"\\?\UNC\192.0.2.1\projects\agent-a",
    ] {
        let context = ReadContext::default().with_worktree(Worktree::Path(path.to_owned()));
        let started = std::time::Instant::now();
        let error = resolve_context(&fixture.root, &context).expect_err("path refused");
        let elapsed = started.elapsed();
        assert_eq!(
            error.slug().as_str(),
            "rift.server.context_worktree_unknown",
            "{path}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{path}: {elapsed:?}"
        );
    }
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

/// A project below the root of its repository is read from the same folder of the worktree a
/// context names, whatever files it reads; a worktree without that folder is refused.
#[test]
fn a_project_inside_a_repository_keeps_its_folder_in_each_worktree() {
    let fixture = Fixture::new();
    let below = PathBuf::from("packages").join("web");
    let project = fixture.root.join(&below);
    for checkout in [&fixture.root, &fixture.agent()] {
        fs::create_dir_all(checkout.join(&below)).expect("project folder");
    }
    let resolve =
        |context: &str| resolve_context(&project, &ReadContext::parse(context).expect("context"));

    for (context, checkout) in [
        ("", &fixture.root),
        ("staged=true", &fixture.root),
        ("revision=main", &fixture.root),
        ("worktree=agent-a", &fixture.agent()),
        ("worktree=agent-a&staged=true", &fixture.agent()),
        ("worktree=agent-a&revision=HEAD", &fixture.agent()),
    ] {
        let resolved = resolve(context).expect("resolved context");
        assert_eq!(resolved.folder(), checkout.join(&below), "{context}");
        assert_eq!(resolved.worktree().root(), checkout, "{context}");
    }
    assert_eq!(
        fixture.resolve("worktree=agent-a").folder(),
        fixture.agent()
    );

    let missing = resolve("worktree=codex-1").expect_err("a worktree without the folder");
    assert_eq!(
        missing.slug().as_str(),
        "rift.server.context_project_folder_missing"
    );
    assert_eq!(
        missing.message(),
        format!(
            "worktree codex-1 has no folder {}, which this project is read from",
            below.display()
        )
    );
}

/// The server of a profile resolves the context that names it from the folder of the
/// profile, in Git and outside. A project beside it has none of the profiles that the
/// `rift.toml` above both defines.
#[test]
fn a_folder_below_the_configuration_has_only_the_profile_it_is_the_root_of() {
    let fixture = Fixture::new();
    let unversioned = tempfile::tempdir().expect("folder outside Git");
    let unversioned = fs::canonicalize(unversioned.path()).expect("root");
    for root in [&fixture.root, &unversioned] {
        for folder in ["docs", "web"] {
            fs::create_dir_all(root.join(folder)).expect("folder");
        }
        fs::write(root.join("rift.toml"), "[profiles.docs]\nroot = 'docs'\n").expect("toml");
        let context = ReadContext::parse("profile=docs").expect("context");

        let resolved = resolve_context(&root.join("docs"), &context).expect("own profile");
        let profile = resolved.profile().expect("profile");
        assert_eq!(profile.root, root.join("docs"));

        let refused = resolve_context(&root.join("web"), &context).expect_err("no profile");
        assert_eq!(
            refused.message(),
            "context names profile docs, which rift.toml does not define; the profiles are none"
        );
    }
}

#[tokio::test]
async fn a_change_keeps_the_selected_head_on_both_sides() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let context = ReadContext::parse("worktree=.&revision=HEAD").expect("context");
    super::QueryRevisions::scope(async {
        let first = super::QueryRevisions::current()
            .resolve(root, &context)
            .expect("first selection");
        fs::write(root.join("lib.rs"), "pub fn replacement() {}\n").expect("edit");
        // Only stage the file in the main worktree.
        git(root, &["add", "lib.rs"]);
        git(root, &["commit", "-m", "replacement"]);
        let next = resolve_context(root, &context).expect("new HEAD").answer();
        assert_ne!(first.answer().commit, next.commit);
        let params = rift_protocol::change::ChangeParams {
            from: Some(context.clone()),
            to: Some(context),
            ..Default::default()
        };
        let (selection, from, to) = change_selection(root, params).expect("comparison");
        assert_eq!(from.commit, first.answer().commit);
        assert_eq!(from.commit, to.commit);
        assert_eq!(selection.from.revision, selection.to.revision);
    })
    .await;
}

/// A change started in a linked worktree hands on the folder of the main one, for its live and
/// staged files and for a profile. Started in the main worktree, that side needs no folder.
#[test]
fn a_change_reads_the_worktree_each_side_names_wherever_it_starts() {
    let fixture = Fixture::new();
    for checkout in [&fixture.root, &fixture.agent()] {
        fs::create_dir_all(checkout.join("docs")).expect("docs");
        fs::write(
            checkout.join("rift.toml"),
            "[profiles.docs]\nroot = 'docs'\n",
        )
        .expect("toml");
    }
    let folder = |path: PathBuf| Some(path.to_str().expect("UTF-8 folder").to_owned());
    let main = folder(fixture.root.clone());
    let agent = folder(fixture.agent());
    for rest in ["", "&staged=true", "&profile=docs", "&revision=main"] {
        for (start, expected) in [(fixture.root.clone(), &None), (fixture.agent(), &main)] {
            let params = serde_json::from_value(serde_json::json!({
                "from": format!("worktree=.{rest}"),
                "to": format!("worktree=agent-a{rest}"),
            }))
            .expect("change parameters");
            let (selection, from, to) = change_selection(&start, params).expect("selection");
            assert_eq!(&selection.from.worktree, expected, "{rest}");
            assert_eq!(selection.to.worktree, agent, "{rest}");
            assert_eq!(selection.from.cached, rest == "&staged=true");
            assert_eq!(selection.from.profile.is_some(), rest == "&profile=docs");
            assert_eq!(from.value.worktree(), &Worktree::Main);
            assert_eq!(to.value.worktree(), &Worktree::Name("agent-a".to_owned()));
        }
    }
}

/// An address that names a worktree is read from that checkout or refused, whatever the
/// context says. Under a commit alone every checkout reads the same, except for the staged
/// files and for a revision such as `HEAD`.
#[test]
fn an_address_is_accepted_for_the_checkout_it_names() {
    let fixture = Fixture::new();
    let agent = fixture.agent();
    let accept = |root: &PathBuf, context: &str, selectors: &str| {
        let address = format!("rift://source?namespace=local{selectors}&path=src/lib.rs");
        let arguments = serde_json::json!({"context": context, "source": [address]});
        accept_addresses(
            &mut super::ListedCheckouts::default(),
            root,
            "sources",
            arguments.as_object().expect("arguments"),
        )
    };
    let folder = format!("&worktree={}", agent.display());
    for (root, context, selectors) in [
        (&agent, "worktree=agent-a", "&worktree=agent-a"),
        (&agent, "worktree=agent-a", folder.as_str()),
        (&agent, "worktree=agent-a", ""),
        (&agent, "worktree=agent-a", "&worktree=local"),
        (&fixture.root, "worktree=.", "&worktree=."),
        (&fixture.root, "revision=main", "&worktree=agent-a"),
        (&fixture.root, "revision=main", "&worktree=.&cached=true"),
    ] {
        accept(root, context, selectors)
            .unwrap_or_else(|error| panic!("{context} {selectors}: {error}"));
    }
    for (root, context, selectors, named, opened) in [
        (&agent, "worktree=agent-a", "&worktree=.", ".", "agent-a"),
        (
            &fixture.root,
            "revision=main",
            "&worktree=agent-a&cached=true",
            "agent-a",
            ".",
        ),
        (
            &fixture.root,
            "revision=main",
            "&worktree=agent-a&revision=HEAD",
            "agent-a",
            ".",
        ),
        (
            &fixture.root,
            "worktree=.&revision=main",
            "&worktree=agent-a",
            "agent-a",
            ".",
        ),
    ] {
        let error = accept(root, context, selectors).expect_err("another checkout is refused");
        assert_eq!(
            error.message(),
            format!(
                "source address rift://source?namespace=local{selectors}&path=src/lib.rs names \
                 worktree {named}, but context {context} reads it in worktree {opened}"
            )
        );
    }
    // The addresses of one call share a listing, and each is still judged by itself.
    let accept_all = |selectors: &[&str]| {
        let addresses = selectors
            .iter()
            .map(|selectors| format!("rift://source?namespace=local{selectors}&path=src/lib.rs"));
        let addresses = addresses.collect::<Vec<_>>();
        let arguments = serde_json::json!({"context": "worktree=agent-a", "source": addresses});
        accept_addresses(
            &mut super::ListedCheckouts::default(),
            &agent,
            "sources",
            arguments.as_object().expect("arguments"),
        )
    };
    accept_all(&["", "&worktree=agent-a", folder.as_str()]).expect("addresses of the checkout");
    let error = accept_all(&["&worktree=agent-a", "&worktree=.", "&worktree=missing"])
        .expect_err("the second address names another checkout");
    assert_eq!(
        error.slug().as_str(),
        "rift.server.context_address_worktree"
    );
    let missing = accept(&agent, "worktree=agent-a", "&worktree=missing").expect_err("no worktree");
    assert_eq!(
        missing.slug().as_str(),
        "rift.server.context_worktree_unknown"
    );
}

#[test]
fn a_refused_address_is_shown_in_part_when_it_is_long() {
    let fixture = Fixture::new();
    let long = "z".repeat(100_000);
    let refused = |context: &str, address: &str| {
        let arguments = serde_json::json!({"context": context, "source": [address]});
        accept_addresses(
            &mut super::ListedCheckouts::default(),
            &fixture.root,
            "sources",
            arguments.as_object().expect("arguments"),
        )
        .expect_err("the address is refused")
        .message()
        .to_owned()
    };
    let unknown = format!("rift://source?namespace=local&worktree={long}&path=src/lib.rs");
    let message = refused("worktree=.", &unknown);
    let shown = "z".repeat(200);
    assert!(
        message.starts_with(&format!(
            "There is no worktree {shown}... in this repository."
        )),
        "{}",
        message.len()
    );
    let other = format!("rift://source?namespace=local&worktree=agent-a&path={long}");
    let message = refused("worktree=.", &other);
    let shown = &other[..200];
    assert_eq!(
        message,
        format!(
            "source address {shown}... names worktree agent-a, but context worktree=. reads it \
             in worktree ."
        )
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

#[test]
fn a_worktree_with_hidden_characters_keeps_one_row() {
    let rows = worktree_rows(&[super::ContextWorktree {
        worktree: Worktree::Name("agent-a".to_owned()),
        root: PathBuf::from("/work/agent\na"),
        branch: Some("feat/\u{202e}a".to_owned()),
        head: None,
        created: None,
        unreadable: None,
    }]);

    assert_eq!(
        rows,
        "context: worktree=agent-a  | /work/agent\\na  | feat/\\u{202e}a"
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
        folder: worktree.root().to_path_buf(),
        worktree,
        reads: ContextReads::Live,
        profile: None,
        worktrees: Vec::new(),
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

/// A commit is independent of the checkout that opens a bare repository. Live and
/// checkout-relative reads still require a checkout (#2034).
#[test]
fn a_bare_repository_with_several_checkouts_reads_commits_without_a_worktree() {
    let directory = tempfile::tempdir().expect("temporary folder");
    let root = directory.path().canonicalize().expect("root");
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn first() {}\n").expect("source");
    commit_all(&root, "first");
    git(&root, &["tag", "release"]);
    git(&root, &["clone", "-q", "--bare", ".", "repository.git"]);
    let bare = root.join("repository.git");
    for name in ["one", "two"] {
        git(
            &bare,
            &["worktree", "add", "-q", "-b", name, &format!("../{name}")],
        );
    }
    let commit = rift_history::Repository::open(&root)
        .expect("repository")
        .resolve("main")
        .expect("commit")
        .commit_id();
    for name in ["one", "two"] {
        let checkout = root.join(name);
        for revision in ["main", "release", commit.as_str()] {
            let context = ReadContext::parse(&format!("revision={revision}")).expect("context");
            let resolved = resolve_context(&checkout, &context).expect("commit needs no checkout");
            assert_eq!(commit_of(&resolved).1, commit);
            let (selection, from, to) = change_selection(
                &checkout,
                rift_protocol::change::ChangeParams {
                    from: Some(context.clone()),
                    to: Some(context),
                    ..rift_protocol::change::ChangeParams::default()
                },
            )
            .expect("both commit sides need no checkout");
            assert_eq!(selection.from.revision, Some(commit.clone()));
            assert_eq!(selection.from, selection.to);
            assert_eq!(from, to);
        }
        for value in ["", "staged=true", "revision=HEAD", "revision=HEAD~1"] {
            assert!(
                resolve_context(&checkout, &ReadContext::parse(value).expect("context")).is_err()
            );
        }
    }
}

/// Repository-wide revisions use the checkout that holds the project, even when the
/// first listed checkout lacks that project or has an unreadable HEAD (#2034).
#[test]
fn a_bare_commit_uses_the_checkout_holding_the_project() {
    let directory = tempfile::tempdir().expect("temporary folder");
    let root = directory.path().canonicalize().expect("root");
    init(&root);
    fs::write(root.join("lib.rs"), "pub fn first() {}\n").expect("source");
    commit_all(&root, "first");
    git(&root, &["clone", "-q", "--bare", ".", "repository.git"]);
    let bare = root.join("repository.git");
    for name in ["one", "two"] {
        git(
            &bare,
            &["worktree", "add", "-q", "-b", name, &format!("../{name}")],
        );
    }
    let project = root.join("two/docs");
    fs::create_dir(&project).expect("project folder");
    let context = ReadContext::parse("revision=main").expect("context");
    let resolved = resolve_context(&project, &context).expect("the current checkout has docs");
    assert_eq!(resolved.folder(), project);
    assert_eq!(resolved.worktree().root(), root.join("two"));
    fs::create_dir(root.join("one/docs")).expect("the first checkout now has docs");
    fs::write(bare.join("worktrees/one/HEAD"), "invalid HEAD\n").expect("unreadable HEAD");
    let resolved = resolve_context(&project, &context).expect("the current checkout has a HEAD");
    assert_eq!(resolved.folder(), project);
    assert_eq!(resolved.context().worktree().as_str(), "two");
}

#[test]
#[cfg(unix)]
fn a_listed_name_can_look_like_a_windows_path() {
    let name = r"dev\qa&1";
    let tree = super::ContextWorktree {
        worktree: Worktree::Name(name.to_owned()),
        ..super::ContextWorktree::unversioned(PathBuf::from("/work/example-project"))
    };
    let listed = [tree];
    assert_eq!(
        super::select_worktree(&listed, &Worktree::parse(name)).expect("literal name"),
        &listed[0]
    );
    assert!(super::select_worktree(&listed, &Worktree::parse(r"dev\qa&2")).is_err());
}

#[test]
fn sha256_live_files_resolve_and_revisions_name_the_object_format() {
    let directory = tempfile::tempdir().expect("folder");
    let root = directory.path();
    git(root, &["init", "-q", "--object-format=sha256"]);
    fs::write(root.join("lib.rs"), "pub fn beacon() {}\n").expect("source");
    commit_all(root, "source");
    let live = resolve_context(root, &ReadContext::default()).expect("live files");
    assert_eq!(live.reads(), &ContextReads::Live);
    for value in ["revision=HEAD", "worktree=.&revision=HEAD"] {
        let context = ReadContext::parse(value).expect("context");
        let error = resolve_context(root, &context).expect_err("SHA-256 history");
        assert_eq!(
            error.slug(),
            rift_error::errors::history::object_format::SLUG
        );
    }
}

#[test]
fn reftable_worktrees_select_live_files_and_refuse_commit_contexts() {
    let directory = tempfile::tempdir().expect("folder");
    let main = directory.path().join("main");
    fs::create_dir(&main).expect("main folder");
    let root = main.as_path();
    let linked = directory.path().join("linked");
    if !rift_history::fixture::init_reftable(root) {
        return;
    }
    fs::write(root.join("lib.rs"), "pub fn beacon() {}\n").expect("source");
    commit_all(root, "source");
    git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            linked.to_str().expect("linked path"),
        ],
    );
    for (context, folder) in [
        ("worktree=.", root.to_path_buf()),
        ("worktree=linked", linked.clone()),
    ] {
        let parsed = ReadContext::parse(context).expect("context");
        let live = resolve_context(root, &parsed).expect("live worktree");
        assert_eq!(live.reads(), &ContextReads::Live);
        assert_eq!(live.worktree().root(), folder.canonicalize().expect("root"));
        for revision in ["HEAD", "1111111111111111111111111111111111111111"] {
            let parsed = ReadContext::parse(&format!("{context}&revision={revision}"))
                .expect("commit context");
            let error = resolve_context(root, &parsed).expect_err("reftable commits");
            assert_eq!(
                error.slug(),
                rift_error::errors::history::reference_format::SLUG
            );
            assert_eq!(
                error.message(),
                "Rift does not read commits in the reftable reference format; migrate references with `git refs migrate --ref-format=files`"
            );
        }
    }
    for from in ["worktree=.&revision=HEAD", "worktree=linked&revision=HEAD"] {
        let params = serde_json::from_value(serde_json::json!({"from": from, "to": "worktree=."}))
            .expect("change");
        let error = change_selection(root, params).expect_err("reftable change from commit");
        assert_eq!(
            error.slug(),
            rift_error::errors::history::reference_format::SLUG
        );
    }
    let live = resolve_context(
        &linked,
        &ReadContext::parse("worktree=linked").expect("context"),
    )
    .expect("linked connection");
    assert_eq!(live.reads(), &ContextReads::Live);
}

#[test]
fn package_candidates_refuse_a_project_owned_by_another_connection() {
    let directory = tempfile::tempdir().expect("workspace");
    let listed = super::Checkouts::of(directory.path()).expect("checkout listing");
    let context = ReadContext::parse("project=api&package=pkg:cargo/demo@1.0.0").expect("context");
    let refused =
        super::resolve_context_in(&listed, &context).expect_err("another project connection");
    assert_eq!(
        refused.slug(),
        rift_error::errors::server::context_invalid::SLUG
    );
}
