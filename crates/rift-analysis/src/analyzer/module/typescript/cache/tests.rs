use super::super::scope_prefix;
use super::*;
use crate::{ExactPackageLimits, PackageSource};
use rift_protocol::read::Language;
use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

fn file(path: &str, text: &str) -> IndexedFile {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::file").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let path = ProjectPath::new(path).expect("source path");
    let extension = path.as_str().rsplit_once('.').expect("extension").1;
    let facts = registry::provider_for_extension(extension)
        .expect("language provider")
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("source syntax");
    IndexedFile::new(
        path,
        Arc::new(text.to_owned()),
        fixture_file_key_1.clone(),
        false,
        facts,
    )
}

fn run(
    owner: &SymbolNamespace,
    files: &[&IndexedFile],
    manifest: Option<&str>,
    prior: Option<&TypeScriptModuleCache>,
) -> (PreparedModule, Arc<TypeScriptModuleCache>) {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(module_path!(), "::run").to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let language = Language::from_identity_segment("typescript").expect("TypeScript language");
    let sources = files
        .iter()
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()))
        .collect::<Vec<_>>();
    let manifest_path = ProjectPath::new("package.json").expect("manifest path");
    let metadata = manifest
        .map(|text| PackageSource::new(&manifest_path, text).with_identity(&fixture_file_key_1));
    let input = ModulePlacementInput::project(
        owner,
        &language,
        &sources,
        metadata.as_slice(),
        &[],
        ExactPackageLimits::new(32, 65536),
    )
    .expect("namespace input");
    let selected = files
        .iter()
        .map(|file| SelectedFile {
            path: file.path(),
            source: file.source(),
            syntax: file.syntax(),
            identity: file.file_key().clone(),
        })
        .collect::<Vec<_>>();
    let ordinary = super::super::prepare(&input, &selected);
    let (warm, cache) = prepare_captured(&input, &selected, files, prior);
    assert_eq!(ordinary.anchors, warm.anchors);
    assert_eq!(ordinary.scoped_anchors, warm.scoped_anchors);
    assert_eq!(ordinary.exports, warm.exports);
    assert_eq!(ordinary.unresolved_exports, warm.unresolved_exports);
    assert_eq!(ordinary.mappings, warm.mappings);
    assert_eq!(ordinary.commonjs_modules, warm.commonjs_modules);
    (warm, cache.expect("relative local module"))
}

#[test]
fn cached_scope_prefix_requires_the_exact_anchor_map() {
    let file = file(
        "src/nested/a.ts",
        "export function a() {} export function b() {}",
    );
    let (prepared, cache) = run(&SymbolNamespace::Local, &[&file], None, None);
    let path = file.path();
    let current = &prepared.anchors[path.as_str()];
    let namespace = &cache.files[path].module;
    let first = current.values().next().expect("first symbol");
    let scope = namespace.common_scope(current).expect("relative namespace");
    assert_eq!(Some(scope), scope_prefix(first));
    assert!(scope.ends_with("/src/nested/a"));

    let replacement = Arc::new(current.as_ref().clone());
    assert!(namespace.common_scope(&replacement).is_none());
}

#[test]
fn local_files_follow_exact_source_facts_path_and_owner_across_edits() {
    let owner = SymbolNamespace::Local;
    let text = "export const value = 1; export { value as beacon };";
    let a = file("src/a.ts", text);
    let b = file("src/b.js", "export function untouched() {}");
    let (before, first) = run(&owner, &[&a, &b], None, None);
    assert_eq!(before.exports.len(), 1);
    let moved = file("src/moved.ts", text);
    let formatted = file("src/a.ts", &format!("\n{text}"));
    let (after, next) = run(&owner, &[&b, &formatted, &moved], None, Some(&first));
    assert!(Arc::ptr_eq(
        &first.files[b.path()].module,
        &next.files[b.path()].module
    ));
    assert!(Arc::ptr_eq(
        &before.anchors[b.path().as_str()],
        &after.anchors[b.path().as_str()]
    ));
    assert!(Arc::ptr_eq(
        &after.anchors[b.path().as_str()],
        &next.files[b.path()].module.anchors
    ));
    assert!(!Arc::ptr_eq(
        &first.files[a.path()].module,
        &next.files[a.path()].module
    ));
    assert_ne!(
        before.exports[0].binding.range,
        after.exports[0].binding.range
    );
    let named = SymbolNamespace::NamedLocal {
        name: "tools".into(),
    };
    let (_, different) = run(&named, &[&b, &formatted], None, Some(&next));
    assert!(!Arc::ptr_eq(
        &next.files[b.path()].module,
        &different.files[b.path()].module
    ));

    // A caller can supply a distinct source allocation and the same provider facts.
    let replace_source = |text: &str| {
        IndexedFile::new_with_shared_syntax(
            a.path().clone(),
            Arc::new(text.to_owned()),
            a.file_key().clone(),
            false,
            Arc::clone(a.syntax_facts()),
        )
    };
    let equal = replace_source(text);
    let (_, equal_cache) = run(&owner, &[&equal], None, Some(&first));
    assert!(Arc::ptr_eq(
        &first.files[a.path()].module,
        &equal_cache.files[a.path()].module
    ));
    let other = file("src/a.ts", &text.replace("beacon", "latest"));
    let (_, changed) = run(&owner, &[&other], None, Some(&first));
    assert!(!Arc::ptr_eq(
        &first.files[a.path()].module,
        &changed.files[a.path()].module
    ));
    let reparsed = file("src/a.ts", text);
    let (_, reparsed_cache) = run(&owner, &[&reparsed], None, Some(&first));
    assert!(!Arc::ptr_eq(
        &first.files[a.path()].module,
        &reparsed_cache.files[reparsed.path()].module
    ));
    let equal_again = replace_source(text);
    drop(a);
    let (_, carried) = run(&owner, &[&equal_again], None, Some(&equal_cache));
    assert!(Arc::ptr_eq(
        &equal_cache.files[equal.path()].module,
        &carried.files[equal_again.path()].module,
    ));
}

#[test]
fn newly_present_or_absent_entry_rechecks_which_files_can_use_relative_identity() {
    let owner = SymbolNamespace::Local;
    let manifest = r#"{"name":"example","version":"1.0.0","types":"./index.d.ts"}"#;
    let a = file("index.d.ts", "export declare function entry(): void;");
    let b = file("src/b.ts", "export function other() {}");
    let (relative, initial) = run(&owner, &[&b, &a], None, None);
    let (entry, configured) = run(&owner, &[&a, &b], Some(manifest), Some(&initial));
    assert_ne!(
        relative.anchors[a.path().as_str()],
        entry.anchors[a.path().as_str()]
    );
    assert!(!configured.files.contains_key(a.path()));
    assert!(Arc::ptr_eq(
        &initial.files[b.path()].module,
        &configured.files[b.path()].module
    ));
    let (_, removed) = run(&owner, &[&b], Some(manifest), Some(&configured));
    assert_eq!(removed.files.len(), 1);
    let (_, back) = run(&owner, &[&a, &b], None, Some(&removed));
    assert!(back.files.contains_key(a.path()));
    assert!(Arc::ptr_eq(
        &removed.files[b.path()].module,
        &back.files[b.path()].module
    ));
}

#[test]
fn files_without_local_named_exports_keep_unresolved_external_bindings() {
    let owner = SymbolNamespace::Local;
    let plain = file("src/plain.ts", "function internal() {}");
    let external = file("src/forward.ts", "export * from './plain';");
    let (empty, first) = run(&owner, &[&plain], None, None);
    assert!(!empty.unresolved_exports);
    assert!(empty.exports.is_empty());
    let (unknown, next) = run(&owner, &[&external], None, Some(&first));
    assert!(unknown.unresolved_exports);
    assert!(unknown.exports.is_empty());
    let (present, reused) = run(&owner, &[&plain, &external], None, Some(&next));
    assert!(present.unresolved_exports);
    assert!(Arc::ptr_eq(
        &next.files[external.path()].module,
        &reused.files[external.path()].module
    ));
}

fn retain_unique_scoped_identities(prepared: &mut PreparedModule) {
    ScopedCheck::of(prepared, |_, _, _| true).apply(prepared);
}

#[test]
fn scoped_owners_recheck_collisions_outside_the_candidate_path() {
    let id = |name| {
        SymbolAddress::parse(&format!("rift://symbol/typescript/file.ts#{name}")).expect("FQDN")
    };
    let anchor = id("original");
    let private = id("physical");
    let mut base = PreparedModule::default();
    base.anchors.insert(
        "file.ts".into(),
        BTreeMap::from([("name".into(), anchor.clone())]).into(),
    );
    base.scoped_anchors.insert(
        "file.ts".into(),
        BTreeMap::from([("name".into(), BTreeMap::from([(0, private.clone())]))]).into(),
    );
    let mut unique = base.clone();
    retain_unique_scoped_identities(&mut unique);
    assert_eq!(unique.scoped_anchors, base.scoped_anchors);
    assert!(Arc::ptr_eq(
        &unique.scoped_anchors["file.ts"],
        &base.scoped_anchors["file.ts"]
    ));
    let mut partial = base.clone();
    Arc::make_mut(partial.scoped_anchors.get_mut("file.ts").expect("raw"))
        .insert("other".into(), BTreeMap::from([(1, id("unique-physical"))]));
    let raw = Arc::clone(&partial.scoped_anchors["file.ts"]);
    partial.anchors.insert(
        "outside.ts".into(),
        BTreeMap::from([("outside".into(), private.clone())]).into(),
    );
    retain_unique_scoped_identities(&mut partial);
    let filtered = &partial.scoped_anchors["file.ts"];
    assert!(!Arc::ptr_eq(&raw, filtered));
    assert!(raw.contains_key("name") && raw.contains_key("other"));
    assert!(!filtered.contains_key("name") && filtered.contains_key("other"));
    for conflicting in [anchor, private] {
        let mut changed = base.clone();
        changed.anchors.insert(
            "elsewhere.ts".into(),
            BTreeMap::from([("outside".into(), conflicting)]).into(),
        );
        retain_unique_scoped_identities(&mut changed);
        assert!(changed.scoped_anchors.is_empty());
    }
}

/// Names declared in several scopes of one file: a second function body and a static
/// member beside an instance member of the same name. A name declared twice in one
/// function scope stays one identity.
const SCOPED: &str = "it(function () { function helper() {} });
it(function () { var helper = 1; });
it(function () { var again = 1; var again = 2; });
export class A { static x() {} x() {} }
export { A as Kept };
";

#[test]
fn scoped_identities_are_carried_with_their_file_and_counted_once() {
    let owner = SymbolNamespace::Local;
    let source = file("src/k.ts", SCOPED);
    let (prepared, cache) = run(&owner, &[&source], None, None);
    let scoped = &prepared.scoped_anchors[source.path().as_str()];
    let namespace = &cache.files[source.path()].module;
    assert!(Arc::ptr_eq(
        namespace.scoped.as_ref().expect("captured scopes"),
        scoped
    ));
    assert!(
        scoped
            .values()
            .flat_map(BTreeMap::values)
            .any(|identity| identity.as_str().ends_with("%231")),
        "{scoped:?}"
    );
    assert!(!scoped.contains_key("again"), "{scoped:?}");
    let (again, reused) = run(&owner, &[&source], None, Some(&cache));
    assert!(Arc::ptr_eq(
        &again.scoped_anchors[source.path().as_str()],
        scoped
    ));
    assert!(Arc::ptr_eq(namespace, &reused.files[source.path()].module));

    let identities = scoped
        .values()
        .flat_map(BTreeMap::values)
        .chain(namespace.anchors.values())
        .map(SymbolAddress::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let text = identities
        .iter()
        .map(|identity| identity.len())
        .sum::<usize>();
    let (bytes, tracker) = cache.retained_size(get_size2::StandardTracker::new());
    assert!(bytes >= text, "{bytes} < {text}");
    // The second cache shares the first one's namespace, so the same tracker counts it once.
    let (shared, _) = reused.retained_size(tracker);
    assert!(shared < bytes, "{shared} >= {bytes}");
}

#[test]
fn scoped_identities_are_checked_again_only_after_a_file_states_others() {
    let owner = SymbolNamespace::Local;
    let steps = [
        // A longer body moves every scoped name of the file and changes none.
        (SCOPED.replace("var again = 1;", "var again = 100;\n"), true),
        (format!("// A line above.\n{SCOPED}"), true),
        (SCOPED.replace("helper", "assistant"), false),
        (format!("{SCOPED}export function added() {{}}\n"), false),
        (SCOPED.replace("export { A as Kept };\n", ""), false),
        (SCOPED.to_owned(), true),
    ];
    let other = file("src/other.ts", SCOPED);
    let source = file("src/k.ts", SCOPED);
    let (_, first) = run(&owner, &[&source, &other], None, None);
    // `run` compares each result with a preparation from nothing.
    for (text, is_held) in steps {
        let edited = file("src/k.ts", &text);
        let (_, next) = run(&owner, &[&edited, &other], None, Some(&first));
        assert_eq!(Arc::ptr_eq(&first.scoped, &next.scoped), is_held, "{text}");
    }
    let (_, fewer) = run(&owner, &[&source], None, Some(&first));
    assert!(!Arc::ptr_eq(&first.scoped, &fewer.scoped));
    let (_, back) = run(&owner, &[&source, &other], None, Some(&fewer));
    assert!(!Arc::ptr_eq(&fewer.scoped, &back.scoped));
}

#[test]
fn an_edited_file_keeps_its_addresses_while_it_declares_the_same_names() {
    const TEXT: &str = "export function first() { return 1; }
export class Second { static x() {} x() {} }
namespace Third { export const inner = 1; }
export { first as other };
";
    const ASSIGNED: &str = "function f() {} f.member = function () {}; exports.g = f;";
    const AMBIENT: &str = "declare module 'one' { export const value: number; }";
    let owner = SymbolNamespace::Local;
    let with = |old: &str, new: &str| TEXT.replace(old, new);
    let steps = [
        ("src/a.ts", TEXT, with("return 1", "return 100"), true),
        ("src/a.ts", TEXT, format!("// Above.\n{TEXT}"), true),
        (
            "src/a.ts",
            TEXT,
            with("first as other", "first as another"),
            true,
        ),
        (
            "src/a.ts",
            TEXT,
            with("function first", "function renamed"),
            false,
        ),
        (
            "src/a.ts",
            TEXT,
            with("static x() {}", "static y() {}"),
            false,
        ),
        (
            "src/a.ts",
            TEXT,
            with("inner = 1;", "inner = 1; const more = 2;"),
            false,
        ),
        (
            "src/a.ts",
            TEXT,
            with("namespace Third {", "namespace Third"),
            false,
        ),
        ("src/a.js", ASSIGNED, format!("\n{ASSIGNED}"), false),
        ("src/a.d.ts", AMBIENT, AMBIENT.replace("one", "two"), false),
    ];
    for (path, before, after, is_held) in steps {
        let held = file(path, before);
        let (_, first) = run(&owner, &[&held], None, None);
        let edited = file(path, &after);
        // `run` compares the names, the scopes and the exports with a preparation from nothing.
        let (_, next) = run(&owner, &[&edited], None, Some(&first));
        let [held, now] = [&first, &next].map(|cache| {
            let mut files = cache.files.values();
            Arc::clone(&files.next().expect("the prepared file").module.anchors)
        });
        assert_eq!(Arc::ptr_eq(&held, &now), is_held, "{after}");
    }
}

#[test]
fn edits_check_the_scoped_names_of_files_that_share_a_module() {
    let owner = SymbolNamespace::Local;
    let renamed = SCOPED.replace("helper", "assistant");
    let exported = SCOPED.replace("A as Kept", "A as Other");
    let (renamed, exported) = (renamed.as_str(), exported.as_str());
    let ambient = "declare module 'elsewhere' { export function helper(): void; }";
    // Both files declare the module `./src/k`, and so state the same identities.
    let steps: [&[(&str, &str)]; 9] = [
        &[("src/k.ts", SCOPED), ("src/other.ts", SCOPED)],
        &[
            ("src/k.mts", SCOPED),
            ("src/k.ts", SCOPED),
            ("src/other.ts", SCOPED),
        ],
        &[
            ("src/k.mts", SCOPED),
            ("src/k.ts", renamed),
            ("src/other.ts", SCOPED),
        ],
        &[
            ("src/k.mts", renamed),
            ("src/k.ts", renamed),
            ("src/other.ts", SCOPED),
        ],
        &[("src/k.mts", renamed), ("src/other.ts", exported)],
        &[
            ("src/k.mts", renamed),
            ("src/other.ts", exported),
            ("src/types.d.ts", ambient),
        ],
        &[
            ("src/k.mts", SCOPED),
            ("src/other.ts", exported),
            ("src/types.d.ts", ambient),
        ],
        &[("src/types.d.ts", ambient)],
        &[("src/k.ts", SCOPED), ("src/other.ts", SCOPED)],
    ];
    let mut prior: Option<Arc<TypeScriptModuleCache>> = None;
    for step in steps {
        let files = step
            .iter()
            .map(|(path, text)| file(path, text))
            .collect::<Vec<_>>();
        // `run` compares each result with a preparation from nothing.
        let (_, next) = run(
            &owner,
            &files.iter().collect::<Vec<_>>(),
            None,
            prior.as_deref(),
        );
        prior = Some(next);
    }
}

#[test]
fn a_check_of_the_changed_modules_refuses_what_a_check_of_every_file_does() {
    const ROUNDS: usize = 2_000;
    // A fixed xorshift sequence, so a failure names the same state on every run.
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut below = |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound
    };
    let id = |module: u64, name: u64| {
        SymbolAddress::parse(&format!("rift://symbol/typescript/m{module}.ts#n{name}"))
            .expect("symbol address")
    };
    let source = file("f.ts", "const value = 1; export { value as beacon };");
    let (exporting, _) = run(&SymbolNamespace::Local, &[&source], None, None);
    let export = exporting.exports.first().expect("one export");
    let mut prepared = PreparedModule::default();
    let mut check = ScopedCheck::default();
    let mut followed = 0_usize;
    let mut refusing = 0_usize;
    for round in 0..ROUNDS {
        // Six files of three modules. One of eight writes gives a file names of two modules.
        for _ in 0..=below(2) {
            let place = below(6);
            let path = format!("f{place}.ts");
            prepared.anchors.remove(&path);
            prepared.scoped_anchors.remove(&path);
            prepared.exports.retain(|export| export.path != path);
            if below(4) == 0 {
                continue;
            }
            let module = place % 3;
            let second = if below(8) == 0 {
                (module + 1) % 3
            } else {
                module
            };
            let anchors = BTreeMap::from([
                ("n0".to_owned(), id(module, below(5))),
                ("n1".to_owned(), id(module, below(5))),
                ("last".to_owned(), id(second, below(5))),
            ]);
            let scoped = BTreeMap::from([
                (
                    "n0".to_owned(),
                    BTreeMap::from([(1, id(module, 3 + below(8)))]),
                ),
                (
                    "own".to_owned(),
                    BTreeMap::from([(1, id(second, 3 + below(8)))]),
                ),
            ]);
            prepared.anchors.insert(path.clone(), anchors.into());
            prepared.scoped_anchors.insert(path.clone(), scoped.into());
            if below(3) == 0 {
                prepared.exports.push(ExportBinding {
                    path,
                    identity: id(module, 3 + below(8)),
                    ..export.clone()
                });
                prepared
                    .exports
                    .sort_by(|one, other| one.path.cmp(&other.path));
            }
        }
        let whole = ScopedCheck::of(&prepared, |_, _, _| true);
        let next = check.after(&prepared, |_, _| None);
        followed += usize::from(next.is_some());
        refusing += usize::from(!whole.refused.is_empty());
        if let Some(next) = &next {
            assert_eq!(next.refused, whole.refused, "round {round}: {prepared:?}");
        }
        check = next.unwrap_or(whole);
    }
    assert!(followed > ROUNDS / 4, "{followed}");
    assert!(refusing > ROUNDS / 4, "{refusing}");
}

#[test]
fn a_held_check_refuses_the_same_names_again() {
    let refusing = || {
        let id = |name| {
            SymbolAddress::parse(&format!("rift://symbol/typescript/file.ts#{name}"))
                .expect("symbol address")
        };
        let mut prepared = PreparedModule::default();
        let anchors = BTreeMap::from([("name".into(), id("original"))]);
        prepared.anchors.insert("file.ts".into(), anchors.into());
        let outside = BTreeMap::from([("outside".into(), id("physical"))]);
        prepared.anchors.insert("outside.ts".into(), outside.into());
        let scoped = BTreeMap::from([
            ("name".into(), BTreeMap::from([(0, id("physical"))])),
            ("other".into(), BTreeMap::from([(1, id("unique-physical"))])),
        ]);
        prepared
            .scoped_anchors
            .insert("file.ts".into(), scoped.into());
        prepared
    };
    let mut first = refusing();
    let check = ScopedCheck::of(&first, |_, _, _| true);
    check.apply(&mut first);
    let mut next = refusing();
    assert!(check.holds_for(&next));
    check.apply(&mut next);
    assert_eq!(next.scoped_anchors, first.scoped_anchors);
    let names = next.scoped_anchors["file.ts"].keys().collect::<Vec<_>>();
    assert_eq!(names, ["other"]);
}

#[test]
fn an_export_name_that_cannot_be_read_leaves_the_exports_unresolved() {
    let owner = SymbolNamespace::Local;
    let readable = file("src/a.ts", "const value = 1; export { value as beacon };");
    let (complete, _) = run(&owner, &[&readable], None, None);
    assert!(!complete.unresolved_exports);
    let escaped = file(
        "src/a.ts",
        "const value = 1; export { value as beacon }; export { value as 'od\\x64' };",
    );
    let (unreadable, _) = run(&owner, &[&escaped], None, None);
    assert!(unreadable.unresolved_exports);
    assert_eq!(
        unreadable
            .exports
            .iter()
            .map(|export| export.name.as_str())
            .collect::<Vec<_>>(),
        ["beacon"]
    );
}
