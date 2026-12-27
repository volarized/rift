//! Edits of the manifests, build scripts and package files of a tree, one for each value a
//! reader of the index takes from them:
//! in a linked worktree over the main checkout's index, in that worktree edit after edit, and
//! in the main checkout edit after edit, each beside a whole build of the same tree. A few
//! are made in turns, one in main and another one in the worktree over it.
//!
//! No list says which values are read. An edit of a value nothing reads resolves the manifest
//! alone, and one of a value that is read resolves the files that asked for it or are placed
//! by it.

use std::sync::Arc;

use rift_core::ProjectPath;
use rift_index::WorkspaceIndex;

use super::{Answers, Part, TestResult, answers, assert_none_differ, differences};
use crate::overlay_fixture::{Edit, LinkedWorktree};
use crate::read::ReadService;

/// One tree, and the edits made to its manifests.
struct Tree {
    files: &'static [(&'static str, &'static str)],
    /// The names of two functions a flow is walked between.
    flow: (&'static str, &'static str),
    /// Files no edit reaches.
    apart: &'static [&'static str],
    edits: &'static [ManifestEdit],
}

struct ManifestEdit {
    name: &'static str,
    edits: &'static [Edit],
    resolves: Resolves,
}

/// The files an edit resolves again beside the ones it writes.
enum Resolves {
    /// None: no reader takes a value the edit changes.
    Nothing,
    /// These, and others that name them.
    Files(&'static [&'static str]),
    /// Whichever the tree asks for: the answers alone are compared.
    Any,
}

impl ManifestEdit {
    /// The paths `service` resolved again that this edit does not account for, and those it
    /// left out.
    fn differences(
        &self,
        place: &str,
        apart: &[&str],
        service: &ReadService,
    ) -> TestResult<Vec<String>> {
        let resolved = service
            .index()
            .invalidated()
            .ok_or("the edit lies over a base")?;
        let holds = |path: &str| ProjectPath::new(path).map(|path| resolved.contains(&path));
        let mut differing = Vec::new();
        for path in apart {
            if holds(path)? {
                differing.push(format!("{}: {place} resolves {path} again", self.name));
            }
        }
        match self.resolves {
            Resolves::Any => {}
            Resolves::Files(files) => {
                for path in files {
                    if !holds(path)? {
                        differing.push(format!("{}: {place} keeps the rows of {path}", self.name));
                    }
                }
            }
            Resolves::Nothing => {
                let written = self.edits.iter().map(|(path, _)| *path).collect::<Vec<_>>();
                differing.extend(
                    resolved
                        .iter()
                        .filter(|path| !written.contains(&path.as_str()))
                        .map(|path| format!("{}: {place} resolves {path} again", self.name)),
                );
            }
        }
        Ok(differing)
    }
}

/// The publications of one checkout, each made from the one before.
enum Checkout {
    /// A worktree laid over the index of the unedited main checkout.
    Worktree(Arc<WorkspaceIndex>),
    /// The main checkout.
    Main,
}

impl Checkout {
    fn place(&self) -> &'static str {
        match self {
            Self::Worktree(_) => "an edited worktree",
            Self::Main => "the main checkout",
        }
    }

    /// The publication after `current`.
    fn follow(&self, checkouts: &LinkedWorktree, current: &ReadService) -> TestResult<ReadService> {
        match self {
            Self::Worktree(_) => checkouts.edited(current),
            Self::Main => checkouts.edited_main(current),
        }
    }
}

/// [`compare`] for a worktree. Each edit is compared in a new worktree as well.
fn compare_worktree(tree: &Tree, part: Part) -> TestResult {
    let checkouts = LinkedWorktree::of(&[("main", tree.files)])?;
    let base = checkouts.main_index()?;
    let worktree = checkouts.overlay_on(Arc::clone(&base))?;
    compare(
        tree,
        part,
        &checkouts,
        (&Checkout::Worktree(base), worktree),
    )
}

/// [`compare`] for the main checkout.
fn compare_main(tree: &Tree, part: Part) -> TestResult {
    let checkouts = LinkedWorktree::of(&[("main", tree.files)])?;
    let main = checkouts.whole_main()?;
    compare(tree, part, &checkouts, (&Checkout::Main, main))
}

/// Makes each edit of `tree` to a worktree and to the main checkout, compares every read of
/// `checkout` with a whole build, and takes the edit back before the next one. `current` is its
/// publication of the unedited tree. A publication is made from the one before it and the files
/// of its own checkout, so the two are compared in tests of their own. Both checkouts have one
/// tree, so a build of the worktree answers for either; the last part of the main checkout
/// checks that for the unedited tree. The edits before the ones of `part` are made and taken
/// back, and not compared.
fn compare(
    tree: &Tree,
    part: Part,
    checkouts: &LinkedWorktree,
    (checkout, mut current): (&Checkout, ReadService),
) -> TestResult {
    let unedited = answers(&checkouts.whole()?, tree.flow)?;
    let mut differing = Vec::new();
    if matches!(checkout, Checkout::Main) && part.is_last() {
        let state = "a whole build of the main checkout";
        differing.extend(differences(
            state,
            &answers(&current, tree.flow)?,
            &unedited,
        ));
    }
    let own = part.compared(tree.edits.len(), None);
    for edit in &tree.edits[..own.start] {
        checkouts.edit(edit.edits)?;
        checkouts.edit_main(edit.edits)?;
        current = checkout.follow(checkouts, &current)?;
        checkouts.restore(tree.files, edit.edits)?;
        checkouts.restore_main(tree.files, edit.edits)?;
        current = checkout.follow(checkouts, &current)?;
    }
    for edit in &tree.edits[own] {
        checkouts.edit(edit.edits)?;
        checkouts.edit_main(edit.edits)?;
        let first = match checkout {
            Checkout::Worktree(base) => Some(checkouts.overlay_on(Arc::clone(base))?),
            Checkout::Main => None,
        };
        current = checkout.follow(checkouts, &current)?;
        let whole = answers(&checkouts.whole()?, tree.flow)?;
        let first = first.iter().map(|service| ("a new worktree", service));
        for (place, service) in first.chain([(checkout.place(), &current)]) {
            let name = format!("{} in {place}", edit.name);
            differing.extend(differences(&name, &answers(service, tree.flow)?, &whole));
            differing.extend(edit.differences(place, tree.apart, service)?);
        }

        checkouts.restore(tree.files, edit.edits)?;
        checkouts.restore_main(tree.files, edit.edits)?;
        current = checkout.follow(checkouts, &current)?;
        let name = format!("{} taken back in {}", edit.name, checkout.place());
        differing.extend(differences(
            &name,
            &answers(&current, tree.flow)?,
            &unedited,
        ));
        let left = current.index().resolved_file_count();
        if left > 0 {
            differing.push(format!("{name}: {left} files still differ"));
        }
    }
    assert_none_differ(&differing);
    Ok(())
}

/// Compares main and the worktree over it while each makes an edit of its own: main first, then
/// the worktree. Main's index is folded with its edit, both go on over the fold, and the edits
/// are taken back in the same order. After each step every read of both checkouts is compared
/// with a whole build of its own tree, so neither may take a value from the other's manifest.
fn compare_in_turns(tree: &Tree, (in_main, in_worktree): (&str, &str)) -> TestResult {
    let edits_named = |name: &str| {
        let edit = tree.edits.iter().find(|edit| edit.name == name);
        edit.map(|edit| edit.edits).ok_or("the tree has the edit")
    };
    let (in_main, in_worktree) = (edits_named(in_main)?, edits_named(in_worktree)?);
    let compared = |step: &str, both: [(&ReadService, &Answers); 2]| -> TestResult<Vec<String>> {
        let mut differing = Vec::new();
        let places = ["the main checkout", "the worktree"];
        for (place, (service, whole)) in places.into_iter().zip(both) {
            let name = format!("{place} after {step}");
            differing.extend(differences(&name, &answers(service, tree.flow)?, whole));
        }
        Ok(differing)
    };
    let checkouts = LinkedWorktree::of(&[("main", tree.files)])?;
    let mut main = checkouts.whole_main()?;
    let mut worktree = checkouts.overlay_on(main.workspace_index_handle())?;
    let unedited = answers(&checkouts.whole()?, tree.flow)?;

    checkouts.edit_main(in_main)?;
    main = checkouts.edited_main(&main)?;
    let of_main = answers(&checkouts.whole_main()?, tree.flow)?;
    let both = [(&main, &of_main), (&worktree, &unedited)];
    let mut differing = compared("main's edit", both)?;

    checkouts.edit(in_worktree)?;
    worktree = checkouts.edited(&worktree)?;
    let of_worktree = answers(&checkouts.whole()?, tree.flow)?;
    assert!(
        of_main != unedited && of_worktree != unedited && of_main != of_worktree,
        "an edit read in the wrong checkout shows in the answers"
    );
    let both = [(&main, &of_main), (&worktree, &of_worktree)];
    differing.extend(compared("the worktree's edit", both)?);

    let folded = Arc::new(main.index().folded(&|| false)?);
    main = checkouts.rebased_main(&main, &folded)?;
    worktree = checkouts.rebased(&worktree, &folded)?;
    let both = [(&main, &of_main), (&worktree, &of_worktree)];
    differing.extend(compared("a fold of main's edit", both)?);

    checkouts.restore_main(tree.files, in_main)?;
    main = checkouts.edited_main(&main)?;
    let both = [(&main, &unedited), (&worktree, &of_worktree)];
    differing.extend(compared("main's edit taken back", both)?);

    checkouts.restore(tree.files, in_worktree)?;
    worktree = checkouts.edited(&worktree)?;
    let both = [(&main, &unedited), (&worktree, &unedited)];
    differing.extend(compared("the worktree's edit taken back", both)?);
    assert_none_differ(&differing);
    Ok(())
}

/// A workspace: `app` calls `kit` through the workspace dependency, a target and a package lie
/// where no manifest names them yet, a build script declares a module, and `fill` stands alone.
const RUST: Tree = Tree {
    files: &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\", \"fill\", \"kit\"]\n\n[workspace.package]\nedition = \"2021\"\n\n[workspace.dependencies]\nkit = { path = \"kit\" }\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n",
        ),
        (
            "app/build.rs",
            "mod made;\nfn main() {\n    made::made();\n}\n",
        ),
        ("app/made.rs", "pub fn made() {}\n"),
        (
            "app/src/lib.rs",
            "pub mod alone;\npub mod calls;\npub mod outside;\n",
        ),
        (
            "app/src/alone.rs",
            "pub fn alone() {\n    inner();\n}\nfn inner() {}\n",
        ),
        (
            "app/src/calls.rs",
            "pub fn run() -> u32 {\n    kit::gated::always() + kit::gated::more()\n}\n",
        ),
        (
            "app/src/outside.rs",
            "pub fn outside() {\n    other::call();\n}\n",
        ),
        (
            "app/src/bin/tool.rs",
            "fn main() {\n    tooled();\n}\nfn tooled() {}\n",
        ),
        (
            "app/tools/extra.rs",
            "fn main() {\n    helper();\n}\nfn helper() {}\n",
        ),
        (
            "app/tests/check.rs",
            "#[test]\nfn check() {\n    fill::fill_a::fill_a();\n}\n",
        ),
        (
            "kit/Cargo.toml",
            "[package]\nname = \"kit\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
        ),
        ("kit/src/lib.rs", "pub mod deep;\npub mod gated;\n"),
        (
            "kit/src/deep.rs",
            "pub fn deep() -> u32 {\n    crate::gated::always()\n}\n",
        ),
        (
            "kit/src/gated.rs",
            "pub fn always() -> u32 {\n    1\n}\n#[cfg(feature = \"extra\")]\npub fn more() -> u32 {\n    2\n}\n",
        ),
        ("kit/src/second.rs", "pub mod gated;\n"),
        (
            "fill/Cargo.toml",
            "[package]\nname = \"fill\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        (
            "fill/src/lib.rs",
            "pub mod fill_a;\npub mod fill_b;\npub mod fill_c;\npub mod fill_d;\npub mod fill_e;\npub mod fill_f;\npub mod fill_g;\npub mod fill_h;\npub mod fill_i;\npub mod fill_j;\npub mod fill_k;\npub mod fill_l;\npub mod fill_m;\npub mod fill_n;\n",
        ),
        ("fill/src/fill_a.rs", "pub fn fill_a() {}\n"),
        ("fill/src/fill_b.rs", "pub fn fill_b() {}\n"),
        ("fill/src/fill_c.rs", "pub fn fill_c() {}\n"),
        ("fill/src/fill_d.rs", "pub fn fill_d() {}\n"),
        ("fill/src/fill_e.rs", "pub fn fill_e() {}\n"),
        ("fill/src/fill_f.rs", "pub fn fill_f() {}\n"),
        ("fill/src/fill_g.rs", "pub fn fill_g() {}\n"),
        ("fill/src/fill_h.rs", "pub fn fill_h() {}\n"),
        ("fill/src/fill_i.rs", "pub fn fill_i() {}\n"),
        ("fill/src/fill_j.rs", "pub fn fill_j() {}\n"),
        ("fill/src/fill_k.rs", "pub fn fill_k() {}\n"),
        ("fill/src/fill_l.rs", "pub fn fill_l() {}\n"),
        ("fill/src/fill_m.rs", "pub fn fill_m() {}\n"),
        ("fill/src/fill_n.rs", "pub fn fill_n() {}\n"),
    ],
    flow: ("run", "always"),
    apart: &[
        "app/src/alone.rs",
        "fill/src/fill_a.rs",
        "fill/src/fill_n.rs",
    ],
    edits: &[
        ManifestEdit {
            name: "a version, a description, metadata and a comment",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"2.0.0\"\nedition.workspace = true\ndescription = \"An app\"\nrust-version = \"1.80\"\n\n[package.metadata.probe]\nname = \"probe\"\n# a comment\n\n[dependencies]\nkit.workspace = true\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a profile and lints",
            edits: &[(
                "Cargo.toml",
                Some(
                    "[workspace]\nmembers = [\"app\", \"fill\", \"kit\"]\n\n[workspace.package]\nedition = \"2021\"\n\n[workspace.dependencies]\nkit = { path = \"kit\" }\n\n[profile.release]\nlto = true\n\n[workspace.lints.rust]\nunsafe_code = \"forbid\"\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a feature that is on by default",
            edits: &[(
                "kit/Cargo.toml",
                Some(
                    "[package]\nname = \"kit\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[features]\ndefault = [\"extra\"]\nextra = []\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a dependency on a registry package",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\nother = \"1\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/outside.rs"]),
        },
        ManifestEdit {
            name: "a dependency for one platform",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[target.'cfg(unix)'.dependencies]\nother = \"1\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/outside.rs"]),
        },
        ManifestEdit {
            name: "a dependency taken from the workspace",
            edits: &[
                (
                    "Cargo.toml",
                    Some(
                        "[workspace]\nmembers = [\"app\", \"fill\", \"kit\"]\n\n[workspace.package]\nedition = \"2021\"\n\n[workspace.dependencies]\nkit = { path = \"kit\" }\nother = \"1\"\n",
                    ),
                ),
                (
                    "app/Cargo.toml",
                    Some(
                        "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\nother.workspace = true\n",
                    ),
                ),
            ],
            resolves: Resolves::Files(&["app/src/outside.rs"]),
        },
        ManifestEdit {
            name: "a workspace dependency removed",
            edits: &[(
                "Cargo.toml",
                Some(
                    "[workspace]\nmembers = [\"app\", \"fill\", \"kit\"]\n\n[workspace.package]\nedition = \"2021\"\n\n[workspace.dependencies]\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a path dependency removed",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a path dependency under another name",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\ntool = { path = \"../kit\", package = \"kit\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a dependency for tests",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[dev-dependencies]\nfill = { path = \"../fill\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["app/tests/check.rs"]),
        },
        ManifestEdit {
            name: "the edition of the workspace",
            edits: &[(
                "Cargo.toml",
                Some(
                    "[workspace]\nmembers = [\"app\", \"fill\", \"kit\"]\n\n[workspace.package]\nedition = \"2015\"\n\n[workspace.dependencies]\nkit = { path = \"kit\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "the edition of a package",
            edits: &[(
                "kit/Cargo.toml",
                Some(
                    "[package]\nname = \"kit\"\nversion = \"1.0.0\"\nedition = \"2015\"\n\n[features]\nextra = []\n",
                ),
            )],
            resolves: Resolves::Any,
        },
        ManifestEdit {
            name: "the members of the workspace",
            edits: &[(
                "Cargo.toml",
                Some(
                    "[workspace]\nmembers = [\"app\", \"kit\"]\n\n[workspace.package]\nedition = \"2021\"\n\n[workspace.dependencies]\nkit = { path = \"kit\" }\n",
                ),
            )],
            resolves: Resolves::Any,
        },
        ManifestEdit {
            name: "the name of a library",
            edits: &[(
                "kit/Cargo.toml",
                Some(
                    "[package]\nname = \"kit\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n\n[lib]\nname = \"renamed\"\n",
                ),
            )],
            resolves: Resolves::Files(&["kit/src/lib.rs", "kit/src/deep.rs", "app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "the root of a library",
            edits: &[(
                "kit/Cargo.toml",
                Some(
                    "[package]\nname = \"kit\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n\n[lib]\npath = \"src/second.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["kit/src/lib.rs", "kit/src/second.rs", "kit/src/deep.rs"]),
        },
        ManifestEdit {
            name: "no library",
            edits: &[(
                "kit/Cargo.toml",
                Some(
                    "[package]\nname = \"kit\"\nversion = \"1.0.0\"\nedition = \"2021\"\nautolib = false\n\n[features]\nextra = []\n",
                ),
            )],
            resolves: Resolves::Files(&["kit/src/deep.rs", "app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "the name of a package",
            edits: &[(
                "kit/Cargo.toml",
                Some(
                    "[package]\nname = \"renamed\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
                ),
            )],
            resolves: Resolves::Files(&["kit/src/lib.rs", "kit/src/deep.rs", "app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a declared target of kind bin",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[[bin]]\nname = \"extra\"\npath = \"tools/extra.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/tools/extra.rs"]),
        },
        ManifestEdit {
            name: "a declared target of kind test",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[[test]]\nname = \"extra\"\npath = \"tools/extra.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/tools/extra.rs"]),
        },
        ManifestEdit {
            name: "a declared target of kind example",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[[example]]\nname = \"extra\"\npath = \"tools/extra.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/tools/extra.rs"]),
        },
        ManifestEdit {
            name: "a declared target of kind bench",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[[bench]]\nname = \"extra\"\npath = \"tools/extra.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/tools/extra.rs"]),
        },
        ManifestEdit {
            name: "a binary under another name",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\nkit.workspace = true\n\n[[bin]]\nname = \"renamed\"\npath = \"src/bin/tool.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/bin/tool.rs"]),
        },
        ManifestEdit {
            name: "no binary found by its folder",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\nautobins = false\n\n[dependencies]\nkit.workspace = true\n",
                ),
            )],
            resolves: Resolves::Files(&["app/src/bin/tool.rs"]),
        },
        ManifestEdit {
            name: "a build script under another path",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\nbuild = \"tools/extra.rs\"\n\n[dependencies]\nkit.workspace = true\n",
                ),
            )],
            resolves: Resolves::Any,
        },
        ManifestEdit {
            name: "a dependency no file names",
            edits: &[(
                "app/Cargo.toml",
                Some(
                    "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition.workspace = true\n\n[dependencies]\ncfg-if = \"1\"\nkit.workspace = true\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "the text of a build script",
            edits: &[(
                "app/build.rs",
                Some("mod made;\nfn main() {\n    made::made();\n    more();\n}\nfn more() {}\n"),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            // `made.rs` counts toward no library before and after: no line of the library names a
            // module without a file, which `made.rs` could belong to.
            name: "a build script without its module",
            edits: &[("app/build.rs", Some("fn main() {}\n"))],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a removed build script",
            edits: &[("app/build.rs", None)],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            // The library names a module without a file, so a file that no target reaches
            // counts toward it.
            name: "a build script without its module beside a library that misses one",
            edits: &[
                ("app/build.rs", Some("fn main() {}\n")),
                (
                    "app/src/lib.rs",
                    Some("pub mod alone;\npub mod calls;\npub mod outside;\nmod gone;\n"),
                ),
            ],
            resolves: Resolves::Files(&["app/made.rs"]),
        },
        ManifestEdit {
            name: "an added build script",
            edits: &[(
                "kit/build.rs",
                Some("fn main() {\n    built();\n}\nfn built() {}\n"),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "an added manifest",
            edits: &[(
                "app/tools/Cargo.toml",
                Some(
                    "[package]\nname = \"tools\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n[lib]\npath = \"extra.rs\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/tools/extra.rs"]),
        },
        ManifestEdit {
            name: "a removed manifest",
            edits: &[("kit/Cargo.toml", None)],
            resolves: Resolves::Files(&["kit/src/deep.rs", "app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a manifest that does not parse",
            edits: &[("kit/Cargo.toml", Some("[package\n"))],
            resolves: Resolves::Files(&["kit/src/deep.rs", "app/src/calls.rs"]),
        },
        ManifestEdit {
            name: "a workspace manifest that does not parse",
            edits: &[("Cargo.toml", Some("[workspace\n"))],
            resolves: Resolves::Files(&["app/src/calls.rs"]),
        },
    ],
};

/// A package with a workspace package, an import alias, registry dependencies and two compiler
/// configurations, each of which extends another file.
const PACKAGES: Tree = Tree {
    files: &[
        (
            "package.json",
            "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
        ),
        (
            "tsconfig.json",
            "{\n  \"extends\": \"./tsconfig.base.json\",\n  \"compilerOptions\": {\n    \"strict\": true\n  }\n}\n",
        ),
        (
            "tsconfig.base.json",
            "{\n  \"compilerOptions\": {\n    \"module\": \"esnext\"\n  }\n}\n",
        ),
        (
            "tsconfig.node.json",
            "{\n  \"compilerOptions\": {\n    \"moduleResolution\": \"nodenext\"\n  }\n}\n",
        ),
        (
            "modern/tsconfig.json",
            "{\n  \"extends\": \"../tsconfig.node.json\"\n}\n",
        ),
        (
            "modern/strict.mts",
            "import { plain } from '../src/plain';\nexport function modern(): number {\n  return plain();\n}\n",
        ),
        (
            "src/index.ts",
            "export { plain } from './plain';\nexport function entry(): number {\n  return 1;\n}\n",
        ),
        (
            "src/plain.ts",
            "export function plain(): number {\n  return 1;\n}\n",
        ),
        (
            "src/made.ts",
            "export function plain(): number {\n  return 2;\n}\n",
        ),
        (
            "src/alias.ts",
            "import { plain } from '#plain';\nexport function alias(): number {\n  return plain();\n}\n",
        ),
        (
            "src/alone.ts",
            "export function alone(): number {\n  return inner();\n}\nexport function inner(): number {\n  return 1;\n}\n",
        ),
        (
            "src/calls.ts",
            "import { plain } from './plain';\nexport function calls(): number {\n  return plain();\n}\n",
        ),
        (
            "src/external.ts",
            "import { z } from 'zod';\nexport function external(): unknown {\n  return z.string();\n}\n",
        ),
        (
            "src/other.ts",
            "import { left } from 'left';\nexport function other(): unknown {\n  return left();\n}\n",
        ),
        (
            "src/member.ts",
            "import { tool } from '@app/tool';\nexport function member(): number {\n  return tool();\n}\n",
        ),
        (
            "src/folder.ts",
            "import { tool } from '../packages/tool';\nexport function folder(): number {\n  return tool();\n}\n",
        ),
        (
            "src/reexport.ts",
            "export { tool } from '../packages/tool';\n",
        ),
        (
            "src/strict.mts",
            "import { plain } from './plain';\nexport function strict(): number {\n  return plain();\n}\n",
        ),
        (
            "lib/format.js",
            "const made = require('./made');\nexports.format = function format() {\n  return made.made();\n};\n",
        ),
        (
            "lib/made.js",
            "exports.made = function made() {\n  return 1;\n};\n",
        ),
        (
            "packages/tool/package.json",
            "{\n  \"name\": \"@app/tool\",\n  \"version\": \"1.0.0\",\n  \"main\": \"./index.ts\",\n  \"exports\": \"./index.ts\"\n}\n",
        ),
        (
            "packages/tool/index.ts",
            "export function tool(): number {\n  return 1;\n}\n",
        ),
        (
            "packages/tool/second.ts",
            "export function tool(): number {\n  return 2;\n}\n",
        ),
        ("fill/fill_a.ts", "export function fill_a(): void {}\n"),
        ("fill/fill_b.ts", "export function fill_b(): void {}\n"),
        ("fill/fill_c.ts", "export function fill_c(): void {}\n"),
        ("fill/fill_d.ts", "export function fill_d(): void {}\n"),
        ("fill/fill_e.ts", "export function fill_e(): void {}\n"),
        ("fill/fill_f.ts", "export function fill_f(): void {}\n"),
        ("fill/fill_g.ts", "export function fill_g(): void {}\n"),
        ("fill/fill_h.ts", "export function fill_h(): void {}\n"),
        ("fill/fill_i.ts", "export function fill_i(): void {}\n"),
        ("fill/fill_j.ts", "export function fill_j(): void {}\n"),
        ("fill/fill_k.ts", "export function fill_k(): void {}\n"),
        ("fill/fill_l.ts", "export function fill_l(): void {}\n"),
        ("fill/fill_m.ts", "export function fill_m(): void {}\n"),
        ("fill/fill_n.ts", "export function fill_n(): void {}\n"),
        ("fill/fill_o.ts", "export function fill_o(): void {}\n"),
        ("fill/fill_p.ts", "export function fill_p(): void {}\n"),
    ],
    flow: ("calls", "plain"),
    apart: &["src/alone.ts", "fill/fill_a.ts", "fill/fill_p.ts"],
    edits: &[
        ManifestEdit {
            name: "a version, scripts, engines and a dependency's version",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"2.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^4.0.0\"\n  },\n  \"description\": \"A beacon\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  },\n  \"engines\": {\n    \"node\": \">=22\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a dependency moved to another section",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"zod\": \"^3.0.0\"\n  },\n  \"devDependencies\": {\n    \"left\": \"^1.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a compiler option that loads no module",
            edits: &[(
                "tsconfig.json",
                Some(
                    "{\n  \"extends\": \"./tsconfig.base.json\",\n  \"compilerOptions\": {\n    \"strict\": false,\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\n        \"src/*\"\n      ]\n    }\n  },\n  \"include\": [\n    \"src\"\n  ],\n  \"references\": [\n    {\n      \"path\": \"./packages/tool\"\n    }\n  ]\n}\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a comment in a compiler configuration",
            edits: &[(
                "tsconfig.base.json",
                Some(
                    "// a comment\n{\n  \"compilerOptions\": {\n    \"module\": \"esnext\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "the name of the package",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"lantern\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/index.ts"]),
        },
        ManifestEdit {
            name: "the exported entry",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/plain.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/index.ts", "src/plain.ts"]),
        },
        ManifestEdit {
            name: "an entry named by main and types",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  },\n  \"main\": \"./src/plain.ts\",\n  \"types\": \"./src/plain.ts\"\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/index.ts", "src/plain.ts"]),
        },
        ManifestEdit {
            name: "the target of an import alias",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/made.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/alias.ts"]),
        },
        ManifestEdit {
            name: "an import alias removed",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/alias.ts"]),
        },
        ManifestEdit {
            name: "the module format",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  },\n  \"type\": \"module\"\n}\n",
                ),
            )],
            resolves: Resolves::Any,
        },
        ManifestEdit {
            name: "a dependency removed",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/external.ts"]),
        },
        ManifestEdit {
            name: "a dependency that names another package",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"npm:other@^1.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/external.ts"]),
        },
        ManifestEdit {
            name: "a dependency from a repository",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"github:colinhacks/zod\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/external.ts"]),
        },
        ManifestEdit {
            name: "no workspaces",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"dependencies\": {\n    \"@app/tool\": \"workspace:*\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/member.ts"]),
        },
        ManifestEdit {
            name: "a workspace dependency by its version",
            edits: &[(
                "package.json",
                Some(
                    "{\n  \"name\": \"beacon\",\n  \"version\": \"1.0.0\",\n  \"exports\": \"./src/index.ts\",\n  \"imports\": {\n    \"#plain\": \"./src/plain.ts\"\n  },\n  \"workspaces\": [\n    \"packages/*\"\n  ],\n  \"dependencies\": {\n    \"@app/tool\": \"^1.0.0\",\n    \"left\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/member.ts"]),
        },
        ManifestEdit {
            name: "the entry of a workspace package",
            edits: &[(
                "packages/tool/package.json",
                Some(
                    "{\n  \"name\": \"@app/tool\",\n  \"version\": \"1.0.0\",\n  \"main\": \"./second.ts\",\n  \"exports\": \"./second.ts\"\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/member.ts", "src/folder.ts", "src/reexport.ts"]),
        },
        ManifestEdit {
            name: "the name of a workspace package",
            edits: &[(
                "packages/tool/package.json",
                Some(
                    "{\n  \"name\": \"@app/other\",\n  \"version\": \"1.0.0\",\n  \"main\": \"./index.ts\",\n  \"exports\": \"./index.ts\"\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/member.ts"]),
        },
        ManifestEdit {
            name: "a workspace package without a manifest",
            edits: &[("packages/tool/package.json", None)],
            resolves: Resolves::Files(&["src/member.ts"]),
        },
        ManifestEdit {
            name: "a workspace manifest that does not parse",
            edits: &[("packages/tool/package.json", Some("{\n"))],
            resolves: Resolves::Files(&["src/member.ts"]),
        },
        ManifestEdit {
            name: "an added manifest",
            edits: &[(
                "src/package.json",
                Some("{\n  \"name\": \"inner\",\n  \"version\": \"1.0.0\"\n}\n"),
            )],
            resolves: Resolves::Files(&["src/alias.ts", "src/external.ts"]),
        },
        ManifestEdit {
            name: "no root manifest",
            edits: &[("package.json", None)],
            resolves: Resolves::Files(&["src/index.ts", "src/alias.ts", "src/external.ts"]),
        },
        ManifestEdit {
            name: "a root manifest that does not parse",
            edits: &[("package.json", Some("{\n"))],
            resolves: Resolves::Files(&["src/index.ts", "src/alias.ts", "src/external.ts"]),
        },
        ManifestEdit {
            name: "the resolution of modules",
            edits: &[(
                "tsconfig.json",
                Some(
                    "{\n  \"extends\": \"./tsconfig.base.json\",\n  \"compilerOptions\": {\n    \"moduleResolution\": \"nodenext\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/strict.mts"]),
        },
        ManifestEdit {
            name: "the module kind",
            edits: &[(
                "tsconfig.json",
                Some(
                    "{\n  \"extends\": \"./tsconfig.base.json\",\n  \"compilerOptions\": {\n    \"module\": \"node16\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/strict.mts"]),
        },
        ManifestEdit {
            name: "the resolution of modules in an extended configuration",
            edits: &[(
                "tsconfig.base.json",
                Some("{\n  \"compilerOptions\": {\n    \"module\": \"nodenext\"\n  }\n}\n"),
            )],
            resolves: Resolves::Files(&["src/strict.mts"]),
        },
        ManifestEdit {
            name: "another extended configuration",
            edits: &[(
                "tsconfig.json",
                Some("{\n  \"extends\": \"./tsconfig.node.json\"\n}\n"),
            )],
            resolves: Resolves::Files(&["src/strict.mts"]),
        },
        ManifestEdit {
            name: "an added compiler configuration",
            edits: &[(
                "src/tsconfig.json",
                Some(
                    "{\n  \"compilerOptions\": {\n    \"moduleResolution\": \"nodenext\"\n  }\n}\n",
                ),
            )],
            resolves: Resolves::Files(&["src/strict.mts"]),
        },
        ManifestEdit {
            name: "a removed compiler configuration",
            edits: &[("modern/tsconfig.json", None)],
            resolves: Resolves::Files(&["modern/strict.mts"]),
        },
        ManifestEdit {
            name: "a compiler configuration that does not parse",
            edits: &[("modern/tsconfig.json", Some("{\n"))],
            resolves: Resolves::Files(&["modern/strict.mts"]),
        },
        ManifestEdit {
            name: "an extended configuration that does not parse",
            edits: &[("tsconfig.node.json", Some("{\n"))],
            resolves: Resolves::Files(&["modern/strict.mts"]),
        },
    ],
};

/// A project beside one that setuptools builds, one that pdm builds, and a folder with a `src`
/// that no manifest makes a project yet.
const PYTHON: Tree = Tree {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests\"]\n",
        ),
        ("app/__init__.py", ""),
        (
            "app/client.py",
            "import requests\n\n\ndef client():\n    return requests.get(\"a\")\n",
        ),
        (
            "app/extras.py",
            "import numpy\n\n\ndef extras():\n    return numpy.array([1])\n",
        ),
        (
            "app/alone.py",
            "def alone():\n    return inner()\n\n\ndef inner():\n    return 1\n",
        ),
        (
            "app/uses.py",
            "from tool.shape import scale\n\n\ndef uses():\n    return scale()\n",
        ),
        (
            "app/plug_user.py",
            "from plug import value\n\n\ndef plugged():\n    return value()\n",
        ),
        (
            "app/held_user.py",
            "from held.core import core\n\n\ndef held_user():\n    return core()\n",
        ),
        ("plugins/src/plug.py", "def value():\n    return 1\n"),
        (
            "service/pyproject.toml",
            "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
        ),
        ("service/code/tool/__init__.py", ""),
        ("service/code/tool/shape.py", "def scale():\n    return 2\n"),
        (
            "hold/pyproject.toml",
            "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\npackage-dir = \"lib\"\n",
        ),
        ("hold/lib/held/__init__.py", ""),
        ("hold/lib/held/core.py", "def core():\n    return 3\n"),
        ("fill/__init__.py", ""),
        ("fill/fill_a.py", "def fill_a():\n    return 1\n"),
        ("fill/fill_b.py", "def fill_b():\n    return 1\n"),
        ("fill/fill_c.py", "def fill_c():\n    return 1\n"),
        ("fill/fill_d.py", "def fill_d():\n    return 1\n"),
        ("fill/fill_e.py", "def fill_e():\n    return 1\n"),
        ("fill/fill_f.py", "def fill_f():\n    return 1\n"),
        ("fill/fill_g.py", "def fill_g():\n    return 1\n"),
        ("fill/fill_h.py", "def fill_h():\n    return 1\n"),
        ("fill/fill_i.py", "def fill_i():\n    return 1\n"),
        ("fill/fill_j.py", "def fill_j():\n    return 1\n"),
        ("fill/fill_k.py", "def fill_k():\n    return 1\n"),
        ("fill/fill_l.py", "def fill_l():\n    return 1\n"),
        ("fill/fill_m.py", "def fill_m():\n    return 1\n"),
        ("fill/fill_n.py", "def fill_n():\n    return 1\n"),
    ],
    flow: ("uses", "scale"),
    apart: &["app/alone.py", "fill/fill_a.py", "fill/fill_n.py"],
    edits: &[
        ManifestEdit {
            name: "a folder without its package file",
            edits: &[("fill/__init__.py", None)],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a package file that declares a name",
            edits: &[("app/__init__.py", Some("def declared():\n    return 1\n"))],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a built package without its package file",
            edits: &[("hold/lib/held/__init__.py", None)],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "a version, scripts, a tool's settings and a comment",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"2.0.0\"\ndescription = \"A beacon\"\nrequires-python = \">=3.12\"\ndependencies = [\"requests\"]\n\n[project.scripts]\nbeacon = \"app.alone:alone\"\n\n[tool.ruff]\nline-length = 100\n# a comment\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "the version of a dependency",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests[socks]>=2\"]\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a description of a built project",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\ndescription = \"A service\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a dependency removed",
            edits: &[(
                "pyproject.toml",
                Some("[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = []\n"),
            )],
            resolves: Resolves::Files(&["app/client.py"]),
        },
        ManifestEdit {
            name: "an optional dependency",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests\"]\n\n[project.optional-dependencies]\nfast = [\"numpy\"]\n",
                ),
            )],
            resolves: Resolves::Files(&["app/extras.py"]),
        },
        ManifestEdit {
            name: "a dependency group",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests\"]\n\n[dependency-groups]\ndev = [\"numpy\"]\n",
                ),
            )],
            resolves: Resolves::Files(&["app/extras.py"]),
        },
        ManifestEdit {
            name: "a dependency in the poetry table",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests\"]\n\n[tool.poetry.dependencies]\nnumpy = \"^2\"\n",
                ),
            )],
            resolves: Resolves::Files(&["app/extras.py"]),
        },
        ManifestEdit {
            name: "a dependency from a path",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests\"]\n\n[tool.uv.sources]\nrequests = { path = \"vendor/requests\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["app/client.py"]),
        },
        ManifestEdit {
            name: "a dependency from a repository",
            edits: &[(
                "pyproject.toml",
                Some(
                    "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\ndependencies = [\"requests\"]\n\n[tool.poetry.dependencies]\nrequests = { git = \"https://example.com/requests\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["app/client.py"]),
        },
        ManifestEdit {
            name: "another build backend",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"hatchling.build\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "another version of the build backend",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools>=61\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "a backend read from a path",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\nbackend-path = [\".\"]\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "another package folder",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "other packages",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"other\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "a field the backend computes",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\ndynamic = [\"readme\"]\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "a build setting that is not read",
            edits: &[(
                "service/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"setuptools==80.9.0\"]\nbuild-backend = \"setuptools.build_meta\"\n\n[project]\nname = \"service\"\nversion = \"1.0.0\"\n\n[tool.setuptools]\npackages = [\"tool\"]\npy-modules = []\npackage-dir = { \"\" = \"code\" }\npackage-data = { tool = [\"*.txt\"] }\n",
                ),
            )],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "another pdm package folder",
            edits: &[(
                "hold/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\n",
                ),
            )],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "files pdm includes",
            edits: &[(
                "hold/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\npackage-dir = \"lib\"\nincludes = [\"lib\"]\n",
                ),
            )],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "files pdm excludes",
            edits: &[(
                "hold/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\npackage-dir = \"lib\"\nexcludes = [\"docs\"]\n",
                ),
            )],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "files pdm packs with the sources",
            edits: &[(
                "hold/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\npackage-dir = \"lib\"\nsource-includes = [\"lib/held\"]\n",
                ),
            )],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "a pdm build that runs setuptools",
            edits: &[(
                "hold/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\npackage-dir = \"lib\"\nrun-setuptools = true\n",
                ),
            )],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "a pdm build with a hook",
            edits: &[(
                "hold/pyproject.toml",
                Some(
                    "[build-system]\nrequires = [\"pdm-backend\"]\nbuild-backend = \"pdm.backend\"\n\n[project]\nname = \"held\"\nversion = \"1.0.0\"\n\n[tool.pdm.build]\npackage-dir = \"lib\"\ncustom-hook = \"hook.py\"\n",
                ),
            )],
            resolves: Resolves::Files(&["hold/lib/held/core.py", "app/held_user.py"]),
        },
        ManifestEdit {
            name: "an added manifest",
            edits: &[(
                "plugins/pyproject.toml",
                Some("[project]\nname = \"plug\"\nversion = \"1.0.0\"\n"),
            )],
            resolves: Resolves::Files(&["plugins/src/plug.py", "app/plug_user.py"]),
        },
        ManifestEdit {
            name: "a removed manifest",
            edits: &[("service/pyproject.toml", None)],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "a manifest that does not parse",
            edits: &[("service/pyproject.toml", Some("[project\n"))],
            resolves: Resolves::Files(&["service/code/tool/shape.py", "app/uses.py"]),
        },
        ManifestEdit {
            name: "no root manifest",
            edits: &[("pyproject.toml", None)],
            resolves: Resolves::Files(&["app/client.py"]),
        },
        ManifestEdit {
            name: "a root manifest that does not parse",
            edits: &[("pyproject.toml", Some("[project\n"))],
            resolves: Resolves::Files(&["app/client.py"]),
        },
    ],
};

/// Three modules, built by a pom, a Gradle script and one in Kotlin, whose files use each
/// other within a module and across two of them. No reader of the index takes a value from any
/// of the scripts.
const JVM: Tree = Tree {
    files: &[
        (
            "pom.xml",
            "<project>\n  <groupId>com.acme</groupId>\n  <artifactId>beacon</artifactId>\n  <version>1.0.0</version>\n  <dependencies>\n    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId><version>2.0.0</version></dependency>\n  </dependencies>\n</project>\n",
        ),
        (
            "src/main/java/com/acme/Shape.java",
            "package com.acme;\npublic interface Shape {\n  int area();\n}\n",
        ),
        (
            "src/main/java/com/acme/Square.java",
            "package com.acme;\nimport org.slf4j.Logger;\npublic class Square implements Shape {\n  private Logger logger;\n  public int area() { return scaled(2); }\n  public int scaled(int side) { return side * side; }\n}\n",
        ),
        (
            "tool/build.gradle",
            "plugins { id 'java' }\ndependencies {\n  implementation 'org.slf4j:slf4j-api:2.0.0'\n}\n",
        ),
        (
            "tool/src/main/java/com/tool/Use.java",
            "package com.tool;\nimport com.acme.Square;\npublic class Use {\n  public int use() { return new Square().area(); }\n}\n",
        ),
        (
            "kit/build.gradle.kts",
            "plugins { kotlin(\"jvm\") version \"2.2.0\" }\nval release = 17\n",
        ),
        (
            "kit/src/main/kotlin/com/kit/Held.kt",
            "package com.kit\nimport com.acme.Shape\nopen class Held(val shape: Shape) {\n  fun size(): Int = shape.area()\n}\n",
        ),
    ],
    flow: ("area", "scaled"),
    apart: &[
        "src/main/java/com/acme/Shape.java",
        "src/main/java/com/acme/Square.java",
        "tool/src/main/java/com/tool/Use.java",
        "kit/src/main/kotlin/com/kit/Held.kt",
    ],
    edits: &[
        ManifestEdit {
            name: "a pom comment",
            edits: &[(
                "pom.xml",
                Some(
                    "<project><!-- built nightly -->\n  <groupId>com.acme</groupId>\n  <artifactId>beacon</artifactId>\n  <version>1.0.0</version>\n  <dependencies>\n    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId><version>2.0.0</version></dependency>\n  </dependencies>\n</project>\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a pom version",
            edits: &[(
                "pom.xml",
                Some(
                    "<project>\n  <groupId>com.acme</groupId>\n  <artifactId>beacon</artifactId>\n  <version>1.1.0</version>\n  <dependencies>\n    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId><version>2.0.0</version></dependency>\n  </dependencies>\n</project>\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a pom dependency",
            edits: &[(
                "pom.xml",
                Some(
                    "<project>\n  <groupId>com.acme</groupId>\n  <artifactId>beacon</artifactId>\n  <version>1.0.0</version>\n  <dependencies>\n    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-simple</artifactId><version>2.0.0</version></dependency>\n  </dependencies>\n</project>\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a pom source folder",
            edits: &[(
                "pom.xml",
                Some(
                    "<project>\n  <groupId>com.acme</groupId>\n  <artifactId>beacon</artifactId>\n  <version>1.0.0</version>\n  <build><sourceDirectory>code</sourceDirectory></build>\n  <dependencies>\n    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId><version>2.0.0</version></dependency>\n  </dependencies>\n</project>\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a removed pom",
            edits: &[("pom.xml", None)],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a Gradle dependency",
            edits: &[(
                "tool/build.gradle",
                Some(
                    "plugins { id 'java' }\ndependencies {\n  implementation 'org.slf4j:slf4j-api:2.1.0'\n}\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a Gradle plugin and source set",
            edits: &[(
                "tool/build.gradle",
                Some(
                    "plugins { id 'war' }\ndependencies {\n  implementation 'org.slf4j:slf4j-api:2.0.0'\n}\nsourceSets { main { java { srcDirs = ['code'] } } }\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a removed Gradle script",
            edits: &[("tool/build.gradle", None)],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "a Gradle script in Kotlin",
            edits: &[(
                "kit/build.gradle.kts",
                Some("plugins { kotlin(\"jvm\") version \"2.2.0\" }\nval release = 21\n"),
            )],
            resolves: Resolves::Nothing,
        },
        ManifestEdit {
            name: "an added pom",
            edits: &[(
                "kit/pom.xml",
                Some(
                    "<project>\n  <groupId>com.acme</groupId>\n  <artifactId>beacon</artifactId>\n  <version>1.0.0</version>\n  <dependencies>\n    <dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId><version>2.0.0</version></dependency>\n  </dependencies>\n</project>\n",
                ),
            )],
            resolves: Resolves::Nothing,
        },
    ],
};

in_parts! {
    an_edited_cargo_manifest_resolves_the_files_of_a_worktree_that_read_it:
        compare_worktree(&RUST) in first second third fourth fifth sixth seventh eighth ninth;
    an_edited_cargo_manifest_resolves_the_files_of_main_that_read_it:
        compare_main(&RUST) in first second third fourth fifth sixth seventh;
    an_edited_package_manifest_or_compiler_configuration_resolves_the_files_of_a_worktree:
        compare_worktree(&PACKAGES) in first second third fourth fifth sixth seventh eighth ninth;
    an_edited_package_manifest_or_compiler_configuration_resolves_the_files_of_main:
        compare_main(&PACKAGES) in first second third fourth fifth sixth seventh;
    an_edited_python_manifest_resolves_the_files_of_a_worktree_that_read_it:
        compare_worktree(&PYTHON) in first second third fourth fifth;
    an_edited_python_manifest_resolves_the_files_of_main_that_read_it:
        compare_main(&PYTHON) in first second third fourth;
}

#[test]
fn cargo_manifests_edited_in_main_and_in_a_worktree_stay_apart() -> TestResult {
    compare_in_turns(
        &RUST,
        (
            "a path dependency under another name",
            "the name of a library",
        ),
    )
}

#[test]
fn package_manifests_edited_in_main_and_in_a_worktree_stay_apart() -> TestResult {
    compare_in_turns(
        &PACKAGES,
        ("the target of an import alias", "an import alias removed"),
    )
}

/// Main loses the manifest the worktree still has.
#[test]
fn python_manifests_edited_in_main_and_in_a_worktree_stay_apart() -> TestResult {
    compare_in_turns(
        &PYTHON,
        ("a removed manifest", "another pdm package folder"),
    )
}

#[test]
fn an_edited_gradle_or_maven_script_resolves_no_other_file() -> TestResult {
    compare_worktree(&JVM, Part::WHOLE)?;
    compare_main(&JVM, Part::WHOLE)
}

/// The backend asks whether `setup.py` exists, and an ignored one is no file of the tree.
#[test]
fn an_ignored_file_a_manifest_asks_for_places_the_packages_again() -> TestResult {
    let checkouts = LinkedWorktree::of(&[
        ("main", PYTHON.files),
        (
            "ignored",
            &[(
                ".gitignore",
                "service/setup.py
",
            )],
        ),
    ])?;
    let base = checkouts.main_index()?;
    checkouts.edit(&[(
        "service/setup.py",
        Some(
            "import setuptools
",
        ),
    )])?;
    let worktree = checkouts.overlay_on(base)?;
    let resolved = worktree
        .index()
        .invalidated()
        .ok_or("the worktree lies over a base")?;
    for path in ["service/code/tool/shape.py", "app/uses.py"] {
        assert!(resolved.contains(&ProjectPath::new(path)?), "{path}");
    }
    assert_none_differ(&differences(
        "an ignored file",
        &answers(&worktree, PYTHON.flow)?,
        &answers(&checkouts.whole()?, PYTHON.flow)?,
    ));
    Ok(())
}
