//! The types that the implementations, the fields and the callables of the Rust files name,
//! held by file from one publication to the next. Every step of these tests equals a build
//! from nothing.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::{ProjectPath, ReferenceRole};
use rift_provider::NormalizedTarget;

use super::{
    Followed, assert_a_chain_over_a_base_equals_cold_builds, assert_same_uses, local_file,
    project_following, source_file, static_outputs,
};
use crate::{IndexedFile, PackageSource, WorkspaceSemantics};

pub(super) const PLAIN: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
    [features]\nextra = []\n";
/// The same package with a feature that is on.
pub(super) const EXTRA: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
    [features]\ndefault = ['extra']\nextra = []\n";

/// A file with the texts it can have; `None` where the tree lacks it.
pub(super) type Texts = (&'static str, &'static [Option<&'static str>]);

pub(super) const LIB: Texts = (
    "src/lib.rs",
    &[Some("pub mod a;\npub mod b;\npub mod c;\npub mod d;\n")],
);
pub(super) const NO_C: Texts = ("src/c.rs", &[Some("")]);
pub(super) const NO_D: Texts = ("src/d.rs", &[Some("")]);

/// A type with a method below a function whose body the edits change.
const BELOW_A_BODY: &[Option<&str>] = &[
    Some("pub fn first() {}\npub struct T;\nimpl T { pub fn fire(&self) {} }\n"),
    Some(
        "pub fn first() { let one = 1; drop(one); }\npub struct T;\n\
         impl T { pub fn fire(&self) {} }\n",
    ),
    Some(
        "pub fn first() { let one = 1; let two = 2; drop((one, two)); }\npub struct T;\n\
         impl T { pub fn fire(&self) {} }\n",
    ),
];

/// One tree of a case: the text each file has, by its place in the list of the file, whether
/// the feature is on, and whether some call is known to reach a method `fire`.
pub(super) type State = (&'static [usize], bool, bool);

/// The texts the files can have, and the trees that follow each other.
pub(super) struct Case {
    pub(super) files: &'static [Texts],
    pub(super) states: &'static [State],
}

/// The build after `previous` in the main checkout, whose record may take `room` bytes.
pub(super) fn build(
    files: &[&IndexedFile],
    extra: bool,
    revision: u64,
    (previous, room): (Option<&WorkspaceSemantics>, Option<usize>),
) -> WorkspaceSemantics {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        if extra { EXTRA } else { PLAIN },
    )];
    let followed = Followed {
        previous,
        prepared: None,
        overlaid: None,
        room,
    };
    project_following(files, &metadata, revision, followed)
}

pub(super) fn assert_equal(warm: &WorkspaceSemantics, cold: &WorkspaceSemantics, step: &str) {
    assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
    assert_same_uses(warm, cold);
    assert_eq!(static_outputs(warm), static_outputs(cold), "{step}");
}

/// How many files looked their types up in this publication.
fn steps(view: &WorkspaceSemantics) -> usize {
    view.static_replay().expect("a record").rust_member_steps()
}

/// How many files have their types held, and how many look them up in every publication.
fn held(view: &WorkspaceSemantics) -> (usize, usize) {
    view.static_replay().expect("a record").rust_member_files()
}

impl Case {
    /// Follows the trees forwards and back in the main checkout, with the files as `parse`
    /// holds them. Gives how many files looked their types up in each publication after the
    /// first.
    fn check_main(&self, name: &str, parse: fn(&str, &str) -> IndexedFile) -> Vec<usize> {
        // Every text is parsed once: a file no step edits keeps its facts.
        let parsed = self.files.iter().map(|(path, texts)| {
            let files = texts.iter().map(|text| Some(parse(path, (*text)?)));
            files.collect::<Vec<_>>()
        });
        let parsed = parsed.collect::<Vec<_>>();
        let back = self.states.iter().rev().skip(1);
        let mut previous: Option<WorkspaceSemantics> = None;
        let mut counts = Vec::new();
        for (revision, (chosen, extra, reaches)) in (1..).zip(self.states.iter().chain(back)) {
            assert_eq!(chosen.len(), parsed.len(), "{name}");
            let files = parsed.iter().zip(*chosen);
            let files = files.filter_map(|(texts, &at)| texts[at].as_ref());
            let files = files.collect::<Vec<_>>();
            let warm = build(&files, *extra, revision, (previous.as_ref(), None));
            let cold = build(&files, *extra, revision, (None, None));
            let step = format!("{name}, revision {revision}: {chosen:?}");
            assert_equal(&warm, &cold, &step);
            if *reaches {
                let mut rows = cold.static_occurrences();
                assert!(
                    rows.any(|row| format!("{:?}", row.target).contains("fire")),
                    "{step}"
                );
            }
            if previous.is_some() {
                counts.push(steps(&warm));
            }
            previous = Some(warm);
        }
        counts
    }

    /// Follows drawn trees over a base that moves, as the builds of a worktree do.
    fn check_overlay(&self) {
        // The chain draws another text for each file, so a file with one text gets a second.
        let padded = self.files.iter().map(|(_, texts)| match texts {
            [Some(only)] => Some(format!("// Above.\n{only}")),
            _ => None,
        });
        let padded = padded.collect::<Vec<_>>();
        let texts = self
            .files
            .iter()
            .zip(&padded)
            .map(|((path, texts), padded)| {
                let padded = padded.as_deref().map(Some);
                let texts = texts.iter().copied().chain(padded);
                (*path, texts.collect::<Vec<Option<&str>>>())
            });
        let texts = texts.collect::<Vec<_>>();
        let tables = texts.iter().map(|(path, texts)| (*path, texts.as_slice()));
        let tables = tables.collect::<Vec<_>>();
        assert_a_chain_over_a_base_equals_cold_builds(&tables, ("Cargo.toml", &[PLAIN, EXTRA]));
    }

    /// Follows the trees in the main checkout and over a base.
    pub(super) fn check(&self, name: &str) {
        self.check_main(name, source_file);
        self.check_overlay();
    }
}

/// The implementation of `Deref` goes from one wrapper to the other and back. Both stand
/// above it, so neither moves, and the text of the row is the same for both.
/// Only a call with a closure among its arguments leads to what a returned wrapper holds.
#[test]
fn a_reader_follows_deref_from_one_wrapper_to_another() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::c::T;\n\
                     pub fn run(t: T) { let held = crate::b::lock(t, |_| {}); \
                     held.fire(); }\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some(
                        "use std::ops::Deref;\n\
                         pub struct Guard<T, F: FnMut(&mut T)> { value: T, last: F }\n\
                         pub struct Other<T, F: FnMut(&mut T)> { value: T, last: F }\n\
                         pub fn lock<T, F: FnMut(&mut T)>(value: T, last: F) \
                         -> Guard<T, F> { Guard { value, last } }\n\
                         impl<T, F: FnMut(&mut T)> Deref for Guard<T, F> { \
                         type Target = T; fn deref(&self) -> &T { &self.value } }\n",
                    ),
                    Some(
                        "use std::ops::Deref;\n\
                         pub struct Guard<T, F: FnMut(&mut T)> { value: T, last: F }\n\
                         pub struct Other<T, F: FnMut(&mut T)> { value: T, last: F }\n\
                         pub fn lock<T, F: FnMut(&mut T)>(value: T, last: F) \
                         -> Guard<T, F> { Guard { value, last } }\n\
                         impl<T, F: FnMut(&mut T)> Deref for Other<T, F> { \
                         type Target = T; fn deref(&self) -> &T { &self.value } }\n",
                    ),
                ],
            ),
            (
                "src/c.rs",
                &[Some("pub struct T;\nimpl T { pub fn fire(&self) {} }\n")],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, false),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    case.check("another wrapper");
}

/// Two methods of one name are told apart by their order in the file. A third one above them
/// takes the first place, and each of the others goes on to the next.
#[test]
fn a_return_type_follows_its_method_past_another_of_its_name() {
    const FIRST: &str = "pub struct S;\npub trait One { fn make(&self) -> crate::c::T; }\n\
        pub trait Two { fn make(&self) -> crate::c::U; }\n\
        impl One for S { fn make(&self) -> crate::c::T { todo!() } }\n\
        impl Two for S { fn make(&self) -> crate::c::U { todo!() } }\n";
    const ABOVE: &str = "pub struct S;\npub trait One { fn make(&self) -> crate::c::T; }\n\
        pub trait Two { fn make(&self) -> crate::c::U; }\n\
        impl S { pub fn make(&self) -> crate::c::U { todo!() } }\n\
        impl One for S { fn make(&self) -> crate::c::T { todo!() } }\n\
        impl Two for S { fn make(&self) -> crate::c::U { todo!() } }\n";
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::{One, Two, S};\n\
                     pub fn first(s: S) { <S as One>::make(&s).fire(); }\n\
                     pub fn second(s: S) { <S as Two>::make(&s).fire(); }\n\
                     pub fn own(s: S) { s.make().fire(); }\n",
                )],
            ),
            ("src/b.rs", &[Some(FIRST), Some(ABOVE)]),
            (
                "src/c.rs",
                &[Some(
                    "pub struct T;\nimpl T { pub fn fire(&self) {} }\n\
                     pub struct U;\nimpl U { pub fn fire(&self) {} }\n",
                )],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    case.check("another method of the name");
}

/// A receiver written by an alias that names another alias of the same file. The edit of the
/// second one reaches the caller, which names the first.
#[test]
fn a_receiver_follows_an_alias_behind_an_alias() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::First;\npub fn run(value: First) { value.fire(); }\n\
                     pub fn held(value: &First) { value.fire(); }\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some("pub type First = Second;\npub type Second = Box<crate::c::T>;\n"),
                    Some("pub type First = Second;\npub type Second = Box<crate::c::U>;\n"),
                    Some(
                        "pub fn fresh() {}\npub type First = Second;\n\
                         pub type Second = Box<crate::c::T>;\n",
                    ),
                ],
            ),
            (
                "src/c.rs",
                &[Some(
                    "pub struct T;\nimpl T { pub fn fire(&self) {} }\n\
                     pub struct U;\nimpl U { pub fn fire(&self) {} }\n",
                )],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 1, 0, 0], false, false),
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 2, 0, 0], false, false),
        ],
    };
    case.check("an alias behind an alias");
}

/// The headers of two implementations in a function body write a type by a name from outside
/// the body. A type of that name declared beside them changes what the first header says.
#[test]
fn a_caller_follows_a_type_declared_beside_an_implementation_in_a_body() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::{Make, S};\nuse crate::c::{T, U};\n\
                     pub fn first(s: S) { <S as Make<T>>::make(&s).fire(); }\n\
                     pub fn second(s: S) { <S as Make<U>>::make(&s).fire(); }\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some(
                        "use crate::c::{T, U};\npub struct S;\n\
                         pub trait Make<A> { fn make(&self) -> A; }\npub fn hold() {\n    \
                         impl Make<T> for S { fn make(&self) -> T { todo!() } }\n    \
                         impl Make<U> for S { fn make(&self) -> U { todo!() } }\n}\n",
                    ),
                    Some(
                        "use crate::c::{T, U};\npub struct S;\n\
                         pub trait Make<A> { fn make(&self) -> A; }\npub fn hold() {\n    \
                         impl Make<T> for S { fn make(&self) -> T { todo!() } }\n    \
                         impl Make<U> for S { fn make(&self) -> U { todo!() } }\n    \
                         struct T;\n}\n",
                    ),
                ],
            ),
            (
                "src/c.rs",
                &[Some(
                    "pub struct T;\nimpl T { pub fn fire(&self) {} }\n\
                     pub struct U;\nimpl U { pub fn fire(&self) {} }\n",
                )],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    case.check("a type beside an implementation in a body");
}

/// Locals above a type move it among the declarations of its file, where the file is held with
/// them. As the local index holds it, without them, only the edited file looks its types up
/// again, and the file that names the type keeps what it found.
#[test]
fn a_field_follows_its_type_past_the_locals_above_it() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::T;\npub struct S { pub f: T }\npub fn run(s: &S) { s.f.fire(); }\n",
                )],
            ),
            ("src/b.rs", BELOW_A_BODY),
            NO_C,
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 0, 2, 0, 0], false, true),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    let counts = case.check_main("a body above a type", local_file);
    assert!(counts.iter().all(|steps| *steps == 1), "{counts:?}");
    case.check("locals above a type");
}

/// One publication edits a body in one file and declares a type in another. A third file
/// names both.
#[test]
fn a_body_edit_beside_a_new_type_reaches_the_file_that_names_both() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::{b::T, c::U};\npub struct S { pub f: T, pub g: U }\n\
                     pub fn run(s: &S) { s.f.fire(); s.g.fire(); }\n",
                )],
            ),
            ("src/b.rs", BELOW_A_BODY),
            (
                "src/c.rs",
                &[
                    Some("pub struct Other;\n"),
                    Some("pub struct Other;\npub struct U;\nimpl U { pub fn fire(&self) {} }\n"),
                ],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 1, 0], false, true),
            (&[0, 0, 2, 1, 0], false, true),
            (&[0, 0, 1, 0, 0], false, true),
        ],
    };
    case.check("a body and a new type");
}

/// The type an implementation is written for is missing, appears, moves behind a re-export
/// and goes. Then the name in the header leads from one type to another.
#[test]
fn an_implementation_follows_the_type_it_names() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::T;\nimpl T { pub fn fire(&self) {} }\n\
                     pub fn run(t: T) { t.fire(); }\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some(""),
                    Some("pub struct T;\n"),
                    Some("pub use crate::c::T;\n"),
                    Some("pub use crate::c::One as T;\n"),
                    Some("pub use crate::c::Two as T;\n"),
                ],
            ),
            (
                "src/c.rs",
                &[
                    Some(""),
                    Some("pub struct T;\n"),
                    Some(
                        "pub struct One;\npub struct Two;\n\
                         pub fn both(one: One, two: Two) { one.fire(); two.fire(); }\n",
                    ),
                ],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 0, 2, 1, 0], false, true),
            (&[0, 0, 2, 0, 0], false, false),
            (&[0, 0, 3, 2, 0], false, true),
            (&[0, 0, 4, 2, 0], false, true),
            (&[0, 0, 0, 2, 0], false, false),
        ],
    };
    case.check("the type of an implementation");
}

/// Two files state the same members of one type. One of them goes and comes back.
#[test]
fn a_member_two_files_state_belongs_to_the_one_that_is_left() {
    const BLOCK: &str = "impl crate::c::T { pub fn fire(&self) {} pub const LIMIT: u8 = 1; }\n";
    let case = Case {
        files: &[
            LIB,
            ("src/a.rs", &[Some(BLOCK), Some("")]),
            ("src/b.rs", &[Some(BLOCK), Some("")]),
            (
                "src/c.rs",
                &[Some(
                    "pub struct T;\npub fn run(t: T) -> u8 { t.fire(); T::LIMIT }\n",
                )],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 1, 0, 0, 0], false, true),
            (&[0, 1, 1, 0, 0], false, false),
            (&[0, 0, 1, 0, 0], false, true),
        ],
    };
    case.check("a member of two files");
}

/// A field and an implementation name an associated type. Nothing has the path at first, then
/// a trait's implementation states the type there, another one does, a module with an item of
/// that name comes in its place, and a condition takes the type away.
#[test]
fn an_associated_type_comes_goes_and_gives_way_to_an_item() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "pub struct S { pub f: crate::b::T::Out }\n\
                     pub fn make() -> crate::b::T::Out { loop {} }\n\
                     pub fn run(s: &S) { s.f.fire(); make().fire(); }\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some("pub struct T;\npub trait Tr { type Out; }\n"),
                    Some(
                        "pub struct T;\npub trait Tr { type Out; }\n\
                         impl Tr for T { type Out = u8; }\n",
                    ),
                    Some(
                        "pub fn first() {}\npub struct T;\npub trait Other { type Out; }\n\
                         impl Other for T { type Out = u16; }\n",
                    ),
                    Some("pub mod T { pub struct Out; }\n"),
                    Some(
                        "pub struct T;\npub trait Tr { type Out; }\n\
                         #[cfg(feature = \"extra\")]\nimpl Tr for T { type Out = u8; }\n",
                    ),
                ],
            ),
            (
                "src/c.rs",
                &[
                    Some("impl crate::b::T::Out { pub fn fire(&self) {} }\n"),
                    Some(
                        "impl crate::b::T::Out { pub fn fire(&self) {} }\n\
                         impl crate::d::U { pub fn fire(&self) {} }\n",
                    ),
                ],
            ),
            ("src/d.rs", &[Some("pub struct U;\n")]),
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 1, 0, 0], false, false),
            (&[0, 0, 2, 0, 0], false, false),
            (&[0, 0, 2, 1, 0], false, false),
            (&[0, 0, 3, 1, 0], false, false),
            (&[0, 0, 3, 0, 0], false, false),
            (&[0, 0, 4, 0, 0], true, false),
            (&[0, 0, 4, 0, 0], false, false),
        ],
    };
    case.check("an associated type");
}

/// The members of one implementation come to another type while the files that call them stay
/// as they are: the path the type is exported at leads elsewhere, first to nothing.
#[test]
fn the_members_of_an_implementation_move_with_the_type_it_names() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::c::{One, Two};\n\
                     pub fn run(one: One, two: Two) -> u8 { one.fire(); two.fire(); One::LIMIT }\n",
                )],
            ),
            (
                "src/b.rs",
                &[Some(
                    "impl crate::d::T { pub fn fire(&self) {} pub const LIMIT: u8 = 1; }\n",
                )],
            ),
            ("src/c.rs", &[Some("pub struct One;\npub struct Two;\n")]),
            (
                "src/d.rs",
                &[
                    Some(""),
                    Some("pub use crate::c::One as T;\n"),
                    Some("pub use crate::c::Two as T;\n"),
                    Some("pub struct T;\n"),
                ],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 0, 0, 1], false, true),
            (&[0, 0, 0, 0, 2], false, true),
            (&[0, 0, 0, 0, 3], false, false),
            (&[0, 0, 0, 0, 1], false, true),
        ],
    };
    case.check("the members of an implementation");
}

/// A name that only a glob import can give: missing, there, given by two globs, and then
/// declared in the file itself.
#[test]
fn a_field_type_through_a_glob_follows_what_the_glob_gives() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[
                    Some(
                        "use crate::b::*;\npub struct S { pub f: T }\n\
                         pub fn run(s: &S) { s.f.fire(); }\n",
                    ),
                    Some(
                        "use crate::b::*;\nuse crate::c::*;\npub struct S { pub f: T }\n\
                         pub fn run(s: &S) { s.f.fire(); }\n",
                    ),
                    Some(
                        "use crate::b::*;\npub struct T;\nimpl T { pub fn fire(&self) {} }\n\
                         pub struct S { pub f: T }\npub fn run(s: &S) { s.f.fire(); }\n",
                    ),
                ],
            ),
            (
                "src/b.rs",
                &[
                    Some("pub struct Other;\n"),
                    Some("pub struct T;\nimpl T { pub fn fire(&self) {} }\n"),
                    Some("pub use crate::d::*;\n"),
                ],
            ),
            (
                "src/c.rs",
                &[Some("pub struct T;\nimpl T { pub fn fire(&self) {} }\n")],
            ),
            (
                "src/d.rs",
                &[
                    Some(""),
                    Some("pub struct T;\nimpl T { pub fn fire(&self) {} }\n"),
                ],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 1, 1, 0, 0], false, false),
            (&[0, 2, 1, 0, 0], false, true),
            (&[0, 0, 2, 0, 0], false, false),
            (&[0, 0, 2, 0, 1], false, false),
        ],
    };
    case.check("a glob");
}

/// The middle of a chain of re-exports changes, and then closes a circle.
#[test]
fn a_type_behind_a_chain_of_exports_follows_its_middle() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::T;\npub struct S { pub f: T }\n\
                     impl T { pub fn fire(&self) {} }\npub fn run(s: &S) { s.f.fire(); }\n",
                )],
            ),
            ("src/b.rs", &[Some("pub use crate::c::T;\n")]),
            (
                "src/c.rs",
                &[
                    Some("pub use crate::d::T;\n"),
                    Some("pub struct T;\n"),
                    Some("pub use crate::b::T;\n"),
                    Some("pub use crate::d::Last as T;\n"),
                ],
            ),
            ("src/d.rs", &[Some("pub struct T;\npub struct Last;\n")]),
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 0, 1, 0], false, true),
            (&[0, 0, 0, 2, 0], false, false),
            (&[0, 0, 0, 3, 0], false, true),
        ],
    };
    case.check("a chain of exports");
}

/// The manifest alone admits a type and a module.
#[test]
fn a_type_under_a_condition_follows_the_manifest() {
    let case = Case {
        files: &[
            (
                "src/lib.rs",
                &[Some(
                    "pub mod a;\npub mod b;\n#[cfg(feature = \"extra\")]\npub mod c;\n",
                )],
            ),
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::T;\npub struct S { pub f: T, pub g: crate::c::U }\n\
                     pub fn run(s: &S) { s.f.fire(); s.g.fire(); }\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some(
                        "pub fn first() {}\n#[cfg(feature = \"extra\")]\npub struct T;\n\
                         #[cfg(feature = \"extra\")]\nimpl T { pub fn fire(&self) {} }\n",
                    ),
                    Some(
                        "pub fn first() { let one = 1; drop(one); }\n\
                         #[cfg(feature = \"extra\")]\npub struct T;\n\
                         #[cfg(feature = \"extra\")]\nimpl T { pub fn fire(&self) {} }\n",
                    ),
                ],
            ),
            (
                "src/c.rs",
                &[Some("pub struct U;\nimpl U { pub fn fire(&self) {} }\n")],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0], false, false),
            (&[0, 0, 0, 0], true, true),
            (&[0, 0, 1, 0], false, false),
            (&[0, 0, 0, 0], true, true),
        ],
    };
    case.check("a condition");
}

/// One publication puts a module under a condition that does not hold and edits a body in
/// the file of that module. The body alone would leave the types of the file in place.
#[test]
fn a_body_edit_in_a_module_that_goes_takes_its_types_away() {
    let case = Case {
        files: &[
            (
                "src/lib.rs",
                &[
                    Some("pub mod a;\npub mod c;\n"),
                    Some("pub mod a;\n#[cfg(feature = \"extra\")]\npub mod c;\n"),
                ],
            ),
            (
                "src/a.rs",
                &[Some(
                    "pub struct S { pub f: crate::c::T }\npub fn run(s: &S) { s.f.fire(); }\n",
                )],
            ),
            ("src/c.rs", BELOW_A_BODY),
        ],
        states: &[
            (&[0, 0, 0], false, true),
            (&[1, 0, 1], false, false),
            (&[0, 0, 2], false, true),
        ],
    };
    case.check("a body in a module that goes");
}

/// A file two crates compile implements a type of its own. One crate stops compiling it.
/// The field of a value and a returned type are followed in both.
#[test]
fn an_implementation_in_a_file_of_two_crates_stays_when_one_leaves() {
    let case = Case {
        files: &[
            ("src/lib.rs", &[Some("pub fn alone() {}\n")]),
            (
                "tests/common/mod.rs",
                &[
                    Some(
                        "pub struct T;\npub struct S { pub f: T }\n\
                         impl T { pub fn fire(&self) {} }\npub fn make() -> S { loop {} }\n\
                         pub fn own() -> T { T }\n",
                    ),
                    Some(
                        "pub struct T;\npub struct Own;\npub struct S { pub f: Own }\n\
                         impl Own { pub fn fire(&self) {} }\npub fn make() -> S { loop {} }\n\
                         pub fn own() -> Own { Own }\n",
                    ),
                ],
            ),
            (
                "tests/one.rs",
                &[Some(
                    "mod common;\nfn one() { common::make().f.fire(); common::own().fire(); }\n",
                )],
            ),
            (
                "tests/two.rs",
                &[
                    Some(
                        "mod common;\nfn two() { common::make().f.fire(); common::own().fire(); }\n",
                    ),
                    Some("fn two() {}\n"),
                    None,
                ],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0], false, true),
            (&[0, 0, 0, 1], false, true),
            (&[0, 1, 0, 1], false, true),
            (&[0, 1, 0, 0], false, true),
            (&[0, 0, 0, 2], false, true),
        ],
    };
    case.check("a file of two crates");
}

/// Two test crates compile a module and read a field of a type there, a private one within
/// the module as well. Each crate reaches the field and the method of its own copy.
#[test]
fn a_field_in_a_file_of_two_crates_has_an_edge_from_each() {
    const COMMON: &str = "pub struct Held { pub size: Part, own: Part }\npub struct Part;\n\
        impl Part { pub fn travel(&self) {} }\n\
        impl Held { pub fn run(&self) { self.own.travel(); } }\n";
    const ONE: &str = "mod common;\nfn one(held: common::Held) { held.size.travel(); }\n";
    const TWO: &str = "mod common;\nfn two(held: common::Held) { held.size.travel(); }\n";
    let lib = source_file("src/lib.rs", "pub fn alone() {}\n");
    let common = source_file("tests/common/mod.rs", COMMON);
    let [one, two] =
        [("tests/one.rs", ONE), ("tests/two.rs", TWO)].map(|(path, text)| source_file(path, text));
    let view = build(&[&lib, &common, &one, &two], false, 1, (None, None));
    let targets = |path: &str, role: ReferenceRole, name: &str| {
        let rows = view
            .static_occurrences()
            .filter(|row| row.role == role && row.binding.unit().key().as_str() == path);
        let targets = rows.map(|row| format!("{:?}", row.target));
        targets
            .filter(|target| target.contains(name))
            .collect::<BTreeSet<_>>()
    };
    for (role, name) in [
        (ReferenceRole::Read, "size"),
        (ReferenceRole::Call, "travel"),
    ] {
        let reached = ["tests/one.rs", "tests/two.rs"].map(|path| targets(path, role, name));
        assert_eq!(reached.each_ref().map(BTreeSet::len), [1, 1], "{name}");
        assert_ne!(reached[0], reached[1], "each crate has a copy of {name}");
    }
    for (role, name) in [
        (ReferenceRole::Call, "travel"),
        (ReferenceRole::Read, "own"),
    ] {
        let within = targets("tests/common/mod.rs", role, name);
        assert_eq!(within.len(), 2, "{name}: {within:?}");
    }
}

/// The library and the binary of a package compile one module. The binary reaches what the
/// module declares, in an inline module and through a `use` item too, whether or not the
/// two crates share a name. Under another name its copy has the same edges inside.
#[test]
fn a_module_of_a_library_and_a_binary_has_the_same_edges_in_both() {
    const MAIN: &str = "const LIMIT: u8 = 2; mod shared;\nfn main() {\n    shared::inner::step();\n    \
        shared::again();\n    shared::Kind::Small(1);\n}\nfn read(held: shared::Held) { held.kind.travel(); }\n";
    const SHARED: &str = "pub enum Kind { Small(u8) }\nimpl Kind { pub fn travel(&self) {} }\npub struct Held { pub(crate) kind: Kind }\n\
        pub use inner::step as again;\npub fn go() { let run = || inner::step(); run(); }\n\
        pub mod inner { pub fn step() { super::go(); } }\n\
        pub fn value() -> u8 { super::LIMIT }\n\
        pub struct Counter; impl core::ops::Add for Counter { type Output = Self; fn add(self, _: Self) -> Self { self } }\n\
        pub fn combine(left: Counter, right: Counter) { left + right; }\n";
    let files = [
        source_file("src/lib.rs", "pub mod shared; pub const LIMIT: u8 = 1;\n"),
        source_file("src/main.rs", MAIN),
        source_file("src/shared.rs", SHARED),
    ];
    let files = files.iter().collect::<Vec<_>>();
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let other_name = format!("{PLAIN}[lib]\nname = 'engine'\n");
    for manifest_text in [PLAIN, other_name.as_str()] {
        let metadata = [PackageSource::new(&manifest, manifest_text)];
        let followed = Followed {
            previous: None,
            prepared: None,
            overlaid: None,
            room: None,
        };
        let view = project_following(&files, &metadata, 1, followed);
        // Each use as the written name, the declaration around it and the one it reaches.
        let uses = |path: &str, text: &str, from: &str| {
            let rows = view.static_occurrences();
            let rows = rows.filter(|row| row.binding.unit().key().as_str() == path);
            let rows = rows.filter_map(|row| {
                let owner = row.edge_from.as_ref().map_or("", |owner| owner.as_str());
                let NormalizedTarget::Symbol(target) = &row.target else {
                    return None;
                };
                let start = usize::try_from(row.callee_range.start).ok()?;
                let end = usize::try_from(row.callee_range.end).ok()?;
                let written = text.get(start..end)?.to_owned();
                let target = target.as_str().strip_prefix("rift://symbol/rust/")?;
                owner.contains(from).then(|| (written, target.to_owned()))
            });
            rows.collect::<BTreeSet<_>>()
        };
        let main = uses("src/main.rs", MAIN, "");
        for (written, target) in [
            ("shared::inner::step", "app/shared/inner#step"),
            ("shared::again", "app/shared/inner#step"),
            ("shared::Kind::Small", "app/shared#Kind/Small"),
            ("held.kind", "app/shared#Held/kind"),
            ("held.kind.travel", "app/shared#Kind/travel"),
        ] {
            let expected = (written.to_owned(), target.to_owned());
            assert!(main.contains(&expected), "{expected:?} in {main:?}");
        }
        let within = uses("src/shared.rs", SHARED, "/app/shared");
        for (written, target) in [
            ("inner::step", "app/shared/inner#step"),
            ("super::go", "app/shared#go"),
            ("Kind", "app/shared#Kind"),
            ("super::LIMIT", "app#LIMIT"),
            ("+", "app/shared#Counter/add"),
        ] {
            let expected = (written.to_owned(), target.to_owned());
            assert!(within.contains(&expected), "{expected:?} in {within:?}");
        }
    }
}

/// The type a function returns is missing, appears, and then is another one behind the same
/// name. A signature changes beside it, and a function comes above the others.
#[test]
fn a_return_type_follows_the_name_in_the_signature() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some("pub fn run() { crate::b::make().fire(); }\n")],
            ),
            (
                "src/b.rs",
                &[
                    Some("use crate::c::T;\npub fn make() -> T { loop {} }\n"),
                    Some(
                        "use crate::c::T;\npub fn above() -> T { make() }\n\
                         pub fn make() -> T { loop {} }\n",
                    ),
                    Some("pub fn make() -> crate::d::Two { loop {} }\n"),
                    Some("pub fn make() -> u8 { 1 }\n"),
                ],
            ),
            (
                "src/c.rs",
                &[
                    Some(""),
                    Some("pub struct T;\nimpl T { pub fn fire(&self) {} }\n"),
                    Some("pub use crate::d::One as T;\n"),
                    Some("pub use crate::d::Two as T;\n"),
                ],
            ),
            (
                "src/d.rs",
                &[Some(
                    "pub struct One;\npub struct Two;\nimpl One { pub fn fire(&self) {} }\n\
                     impl Two { pub fn fire(&self) {} }\n",
                )],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, false),
            (&[0, 0, 0, 1, 0], false, true),
            (&[0, 0, 1, 1, 0], false, true),
            (&[0, 0, 1, 2, 0], false, true),
            (&[0, 0, 0, 3, 0], false, true),
            (&[0, 0, 2, 3, 0], false, true),
            (&[0, 0, 3, 3, 0], false, false),
        ],
    };
    case.check("a return type");
}

/// Callables that return `Self`, in an implementation and in a trait, and one that returns
/// an associated type.
#[test]
fn a_returned_self_follows_the_implementation_and_the_trait() {
    let case = Case {
        files: &[
            LIB,
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::{Make, T};\npub fn run(t: &T) {\n    T::new().fire();\n    \
                     t.again().fire();\n    t.part().fire();\n}\n",
                )],
            ),
            (
                "src/b.rs",
                &[
                    Some(
                        "pub struct T;\npub trait Make { fn again(&self) -> Self; fn fire(&self); }\n\
                         impl T { pub fn new() -> Self { T } pub fn fire(&self) {}\n\
                         pub fn part(&self) -> crate::c::Part { loop {} } }\n",
                    ),
                    Some(
                        "pub struct T;\npub trait Make { fn again(&self) -> T; fn fire(&self); }\n\
                         impl T { pub fn new() -> crate::c::Part { loop {} } pub fn fire(&self) {}\n\
                         pub fn part(&self) -> Self { T } }\n",
                    ),
                    Some("pub struct T;\npub trait Make { fn again(&self) -> Self; }\n"),
                ],
            ),
            (
                "src/c.rs",
                &[
                    Some("pub struct Part;\nimpl Part { pub fn fire(&self) {} }\n"),
                    Some("pub struct Other;\n"),
                ],
            ),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 0, 1, 1, 0], false, true),
            (&[0, 0, 2, 0, 0], false, false),
        ],
    };
    case.check("a returned Self");
}

/// A module two test crates compile names a type of the crate around it, in a field, a
/// signature and an implementation. Each crate changes its own type.
#[test]
fn a_shared_module_names_the_types_of_each_crate() {
    const COMMON: &str = "pub struct S { pub f: crate::Local }\npub fn make() -> crate::Local { loop {} }\n\
        impl crate::Local { pub fn fire(&self) {} }\n";
    let case = Case {
        files: &[
            ("src/lib.rs", &[Some("pub fn alone() {}\n")]),
            (
                "tests/common/mod.rs",
                &[
                    Some(COMMON),
                    Some("pub fn make() -> crate::Local { let one = 1; loop {} }\n"),
                ],
            ),
            (
                "tests/one.rs",
                &[
                    Some("mod common;\npub struct Local;\nfn one() { common::make().fire(); }\n"),
                    Some("mod common;\nfn one() { common::make().fire(); }\n"),
                    Some(
                        "mod common;\npub struct Above;\npub struct Local;\n\
                         fn one(s: common::S) { common::make().fire(); s.f.fire(); }\n",
                    ),
                ],
            ),
            (
                "tests/two.rs",
                &[
                    Some("mod common;\npub struct Local;\nfn two() { common::make().fire(); }\n"),
                    Some(
                        "mod common;\npub struct Other;\nuse Other as Local;\n\
                         fn two() { common::make().fire(); }\n",
                    ),
                    Some("fn two() {}\n"),
                    None,
                ],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0], false, false),
            (&[0, 0, 2, 1], false, false),
            (&[0, 0, 2, 2], false, false),
            (&[0, 1, 0, 0], false, false),
            (&[0, 0, 0, 3], false, false),
        ],
    };
    case.check("a shared module");
}

/// Two test crates compile a module. A second file its module lines can mean comes, is
/// emptied and goes, and the first file stays as it is.
#[test]
fn the_methods_of_a_shared_module_follow_a_second_file_for_it() {
    const COMMON: &str = "pub struct T;\nimpl T { pub fn fire(&self) {} }\n\
        pub fn make() -> T { T }\n";
    let case = Case {
        files: &[
            ("src/lib.rs", &[Some("pub fn alone() {}\n")]),
            ("tests/common/mod.rs", &[Some(COMMON)]),
            ("tests/common.rs", &[None, Some(COMMON), Some("")]),
            (
                "tests/one.rs",
                &[Some("mod common;\nfn one() { common::make().fire(); }\n")],
            ),
            (
                "tests/two.rs",
                &[
                    Some("mod common;\nfn two() { common::make().fire(); }\n"),
                    Some(
                        "#[path = \"common.rs\"]\nmod common;\n\
                         fn two() { common::make().fire(); }\n",
                    ),
                ],
            ),
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, false),
            (&[0, 0, 1, 0, 1], false, false),
            (&[0, 0, 2, 0, 0], false, false),
            (&[0, 0, 0, 0, 0], false, true),
        ],
    };
    case.check("a second file for a module");
}

#[test]
fn shared_fields_and_methods_keep_their_own_edges_in_each_crate() {
    let files = [
        source_file("src/lib.rs", "pub fn alone() {}"),
        source_file(
            "tests/common/mod.rs",
            "pub const LIMIT: u8 = 5;
             pub struct A { pub name: u8 }
             impl A { pub fn name(&self) -> u8 {
                 let x = self.name;
                 match x { LIMIT => 1, _ => 0 }
             } }
             pub fn run(a: &A) { a.name(); }",
        ),
        source_file("tests/one.rs", "mod common;"),
        source_file("tests/two.rs", "mod common;"),
    ];
    let view = build(&files.each_ref(), false, 1, (None, None));
    for name in ["one", "two"] {
        let root = format!("rift://symbol/rust/{name}/common#");
        for (role, from, to) in [
            (ReferenceRole::Call, "run", "A/name@value"),
            (ReferenceRole::Read, "A/name@value", "A/name@field"),
            (ReferenceRole::Read, "A/name@value", "LIMIT"),
        ] {
            let from = format!("{root}{from}");
            let to = format!("{root}{to}");
            assert!(
                view.static_occurrences().any(|row| {
                    row.role == role
                        && row.edge_from.as_ref().is_some_and(|id| id.as_str() == from)
                        && matches!(&row.target, NormalizedTarget::Symbol(id) if id.as_str() == to)
                }),
                "missing {role:?} from {from} to {to}"
            );
        }
    }
}

/// Two test crates compile a module that calls a method of a trait it declares. The trait is
/// in scope in the module of each crate, so each call reaches the copy of its own crate.
#[test]
fn a_trait_beside_its_call_in_a_file_of_two_crates_is_in_scope_in_both() {
    const COMMON: &str = "pub struct Held;\npub trait Travel { fn travel(&self); }\n\
        impl Travel for Held { fn travel(&self) {} }\n\
        pub fn run(held: &Held) { held.travel(); }\n";
    const CALLER: &str = "mod common;\nfn go(held: common::Held) { common::run(&held); }\n";
    let files = [
        source_file("src/lib.rs", "pub fn alone() {}\n"),
        source_file("tests/common/mod.rs", COMMON),
        source_file("tests/one.rs", CALLER),
        source_file("tests/two.rs", CALLER),
    ];
    let view = build(&files.each_ref(), false, 1, (None, None));
    let calls = view.static_occurrences().filter(|row| {
        row.role == rift_core::ReferenceRole::Call
            && row.binding.unit().key().as_str() == "tests/common/mod.rs"
    });
    let mut targets = calls
        .map(|row| format!("{:?}", row.target))
        .collect::<Vec<_>>();
    targets.sort_unstable();
    targets.dedup();
    assert_eq!(targets.len(), 2, "{targets:?}");
    assert!(
        targets.iter().all(|target| target.contains("travel")),
        "{targets:?}"
    );
}

/// The library and the binary of a package share a crate name, and both compile a module
/// that names a type of the crate around it.
#[test]
fn a_module_of_a_library_and_its_binary_names_the_types_of_both() {
    let case = Case {
        files: &[
            (
                "src/lib.rs",
                &[
                    Some(
                        "pub mod m;\npub struct Local;\nimpl Local { pub fn fire(&self) {} }\n\
                         pub fn run() { m::make().fire(); }\n",
                    ),
                    Some("pub mod m;\npub fn run() { m::make().fire(); }\n"),
                    Some("pub fn run() {}\n"),
                ],
            ),
            (
                "src/main.rs",
                &[
                    Some(
                        "mod m;\npub struct Local;\nimpl Local { pub fn fire(&self) {} }\n\
                         fn main() { m::make().fire(); }\n",
                    ),
                    Some(
                        "mod m;\npub struct Above;\npub struct Local;\n\
                         fn main() { m::make().fire(); }\n",
                    ),
                    Some("fn main() {}\n"),
                    None,
                ],
            ),
            (
                "src/m.rs",
                &[
                    Some(
                        "pub struct S { pub f: crate::Local }\n\
                         pub fn make() -> crate::Local { loop {} }\n",
                    ),
                    Some(
                        "pub struct S { pub f: crate::Local }\npub fn above() {}\n\
                         pub fn make() -> crate::Local { let one = 1; loop {} }\n",
                    ),
                ],
            ),
        ],
        states: &[
            (&[0, 0, 0], false, true),
            (&[0, 1, 0], false, false),
            (&[1, 0, 0], false, false),
            (&[1, 0, 1], false, false),
            (&[0, 2, 1], false, false),
            (&[2, 0, 0], false, false),
            (&[0, 3, 0], false, false),
        ],
    };
    case.check("a module of a library and its binary");
}

/// The texts `src/b.rs` has in turn below: a function, two edited functions in one edit, a
/// `use` with another field and signature, attributes, a syntax error above the type, and
/// another name for the type. At last the file goes.
const EDITED: &[Option<&str>] = &[
    Some("pub struct T;\nimpl T { pub fn fire(&self) {} }\n"),
    Some("pub struct T;\npub fn new() {}\nimpl T { pub fn fire(&self) {} }\n"),
    Some(
        "pub struct T;\npub fn new() { let one = 1; drop(one); }\n\
         impl T { pub fn fire(&self) { new(); } }\n",
    ),
    Some(
        "use crate::c::U;\npub struct T { pub u: U }\npub fn new(u: U) -> T { T { u } }\n\
         impl T { pub fn fire(&self) { self.u.fire(); } }\n",
    ),
    Some(
        "#[derive(Clone)]\npub struct T;\n#[inline]\npub fn new(t: &T) { t.fire(); }\n\
         impl T { pub fn fire(&self) {} }\n",
    ),
    Some("pub fn broken( {\npub struct T;\nimpl T { pub fn fire(&self) {} }\n"),
    Some("pub struct Renamed;\nimpl Renamed { pub fn fire(&self) {} }\n"),
    None,
];

/// Every kind of edit of a file whose type another file names, then a module line that goes
/// and a macro that declares the modules.
#[test]
fn every_kind_of_edit_reaches_the_files_that_name_a_type() {
    let case = Case {
        files: &[
            (
                "src/lib.rs",
                &[
                    Some("pub mod a;\npub mod b;\npub mod c;\npub mod d;\n"),
                    Some("pub mod a;\npub mod b;\npub mod d;\n"),
                    Some(
                        "macro_rules! modules { ($($name:ident)*) => { $(pub mod $name;)* }; }\n\
                         modules! { a b c d }\n",
                    ),
                ],
            ),
            (
                "src/a.rs",
                &[Some(
                    "use crate::b::T;\npub struct S { pub f: T, pub g: crate::c::U }\n\
                     impl crate::c::U { pub fn fire(&self) {} }\n\
                     pub fn run(s: &S) { s.f.fire(); s.g.fire(); }\n",
                )],
            ),
            ("src/b.rs", EDITED),
            ("src/c.rs", &[Some("pub struct U;\n")]),
            NO_D,
        ],
        states: &[
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 1, 0, 0], false, true),
            (&[0, 0, 2, 0, 0], false, true),
            (&[0, 0, 3, 0, 0], false, true),
            (&[0, 0, 4, 0, 0], false, true),
            (&[0, 0, 5, 0, 0], false, false),
            (&[0, 0, 0, 0, 0], false, true),
            (&[0, 0, 6, 0, 0], false, true),
            (&[0, 0, 7, 0, 0], false, true),
            (&[1, 0, 0, 0, 0], false, true),
            (&[2, 0, 0, 0, 0], false, false),
        ],
    };
    case.check("every kind of edit");
}

/// Files in a ring, each with a field of the type of the next one.
struct Ring {
    files: BTreeMap<usize, IndexedFile>,
}

impl Ring {
    const LENGTH: usize = 12;

    fn new() -> Self {
        let modules = (0..Self::LENGTH).map(|number| format!("pub mod m{number};\n"));
        let lib = source_file("src/lib.rs", &modules.collect::<String>());
        let members = (0..Self::LENGTH).map(|number| (number, Self::member(number, "")));
        Self {
            files: members.chain([(Self::LENGTH, lib)]).collect(),
        }
    }

    fn member(number: usize, more: &str) -> IndexedFile {
        let next = (number + 1) % Self::LENGTH;
        let text = format!(
            "use crate::m{next}::T as Next;\npub struct T {{ pub next: Next }}\n\
             impl T {{ pub fn fire(&self) {{ self.next.fire(); }} }}\n{more}"
        );
        source_file(&format!("src/m{number}.rs"), &text)
    }

    /// The files, with `edited` in place of the one at that number.
    fn tree<'a>(&'a self, edited: Option<(usize, &'a IndexedFile)>) -> Vec<&'a IndexedFile> {
        let files = self.files.iter().map(|(number, file)| (*number, file));
        let files = files.chain(edited).collect::<BTreeMap<_, _>>();
        files.into_values().collect()
    }
}

/// With room for the results of some files only, the others look their types up in every
/// publication, and no answer differs.
#[test]
fn types_without_room_are_looked_up_in_every_publication() {
    const EDITED: usize = 3;
    let ring = Ring::new();
    let member = Ring::member(EDITED, "pub fn more() {}\n");
    let (before, now) = (ring.tree(None), ring.tree(Some((EDITED, &member))));
    let cold = build(&now, false, 2, (None, None));
    // The least room that holds the types of any file. The next ones come in small steps, so
    // that some hold a part of the files.
    let (mut none, mut room) = (0_usize, 16 * 1024 * 1024_usize);
    while room - none > 256 {
        let middle = usize::midpoint(none, room);
        if held(&build(&before, false, 1, (None, Some(middle)))).0 > 0 {
            room = middle;
        } else {
            none = middle;
        }
    }
    let mut partly = 0_usize;
    loop {
        let first = build(&before, false, 1, (None, Some(room)));
        let (kept, left) = held(&first);
        assert_eq!(kept + left, before.len(), "{room} bytes");
        let warm = build(&now, false, 2, (Some(&first), Some(room)));
        assert_equal(&warm, &cold, &format!("{room} bytes"));
        let ran = steps(&warm);
        assert!(ran >= left, "{room} bytes: {ran} of {left}");
        if left == 0 {
            // The edited file, and the one that names its type.
            assert!(ran <= 2, "{ran} files with room for every one");
            break;
        }
        partly += usize::from(kept > 0);
        room += 1024;
    }
    assert!(partly > 0, "no room held the results of some files only");
}

#[test]
fn a_shared_module_keeps_the_calls_of_a_test_named_like_another_packages_test() {
    shared_test_after_adding_another_root(false);
}

fn shared_test_after_adding_another_root(second: bool) {
    let files = [
        (
            "one/src/lib.rs",
            "#[path = \"../tests/support.rs\"] mod helpers;",
        ),
        (
            "one/tests/it.rs",
            "mod support; fn run() { support::helper(); }",
        ),
        (
            "one/tests/support.rs",
            "pub fn helper() { inner(); } fn inner() {}",
        ),
        ("two/src/lib.rs", "pub fn other() {}"),
        (
            "two/tests/it.rs",
            if second {
                "mod support; fn run() { support::helper(); }"
            } else {
                "fn main() {}"
            },
        ),
        (
            "two/tests/support.rs",
            "pub fn helper() { inner(); } fn inner() {}",
        ),
    ]
    .map(|(path, text)| local_file(path, text));
    let manifests = ["one", "two"]
        .map(|name| ProjectPath::new(format!("{name}/Cargo.toml")).expect("manifest"));
    let metadata = [
        PackageSource::new(
            &manifests[0],
            "[package]\nname='one'\nversion='0.1.0'\nautotests=false\n[[test]]\nname='it'\npath='tests/it.rs'\n",
        ),
        PackageSource::new(&manifests[1], "[package]\nname='two'\nversion='0.1.0'\n"),
    ];
    let files = files
        .iter()
        .take(5 + usize::from(second))
        .collect::<Vec<_>>();
    let first = super::project_with_metadata(&files[..4], &metadata, 1, None);
    let cold = super::project_with_metadata(&files, &metadata, 2, None);
    for suffix in [
        "/it/support#helper",
        "/it/support#inner",
        "/one/helpers#inner",
    ] {
        assert!(cold.static_occurrences().any(|row| {
            row.role == ReferenceRole::Call
                && matches!(&row.target, NormalizedTarget::Symbol(id) if id.as_str().ends_with(suffix))
        }), "missing call to {suffix}");
    }
    for name in ["one", "two"].iter().take(1 + usize::from(second)) {
        let path = format!("{name}/tests/support.rs");
        assert!(cold.static_occurrences().any(|row| {
            row.role == ReferenceRole::Call && row.binding.unit().key().as_str() == path
                && row.target_binding.as_ref().is_some_and(|binding| binding.unit() == row.binding.unit())
                && matches!(&row.target, NormalizedTarget::Symbol(id) if id.as_str().ends_with("/it/support#inner"))
        }), "missing call within {path}");
    }
    let warm = super::project_with_metadata(&files, &metadata, 2, Some(&first));
    assert_equal(&warm, &cold, "adding the other test root");
}

#[test]
fn shared_test_roots_keep_calls_in_their_own_package() {
    shared_test_after_adding_another_root(true);
}

#[test]
fn same_named_tests_call_the_module_each_package_mounts() {
    let files = [
        ("one/tests/it.rs", "mod gate; fn run() { gate::live(); }"),
        ("one/tests/gate.rs", "pub fn live() {}"),
        (
            "two/tests/it.rs",
            "#[path = \"../../three/tests/gate.rs\"] mod gate; fn run() { gate::live(); }",
        ),
        ("three/tests/other.rs", "mod gate;"),
        ("three/tests/gate.rs", "pub fn live() {}"),
    ]
    .map(|(path, text)| local_file(path, text));
    let manifests = ["one", "two", "three"]
        .map(|name| ProjectPath::new(format!("{name}/Cargo.toml")).expect("manifest"));
    let metadata = [
        PackageSource::new(
            &manifests[0],
            "[package]\nname='one'\nversion='0.1.0'\nautotests=false\n[[test]]\nname='it'\npath='tests/it.rs'\n",
        ),
        PackageSource::new(
            &manifests[1],
            "[package]\nname='two'\nversion='0.1.0'\nautotests=false\n[[test]]\nname='it'\npath='tests/it.rs'\n",
        ),
        PackageSource::new(
            &manifests[2],
            "[package]\nname='three'\nversion='0.1.0'\nautotests=false\n[[test]]\nname='other'\npath='tests/other.rs'\n",
        ),
    ];
    let view = super::project_with_metadata(&files.each_ref(), &metadata, 1, None);
    let mut calls = view
        .static_occurrences()
        .filter(|row| {
            row.role == ReferenceRole::Call
                && matches!(&row.target, NormalizedTarget::Symbol(id)
                    if id.as_str() == "rift://symbol/rust/it/gate#live")
        })
        .map(|row| {
            let target = row.target_binding.as_ref().expect("target");
            (
                row.binding.unit().key().as_str(),
                target.unit().key().as_str(),
            )
        })
        .collect::<Vec<_>>();
    calls.sort_unstable();
    assert_eq!(
        calls,
        [
            ("one/tests/it.rs", "one/tests/gate.rs"),
            ("two/tests/it.rs", "three/tests/gate.rs"),
        ]
    );
}

#[test]
fn shared_child_keeps_its_library_and_test_addresses() {
    let files = [
        ("one/src/lib.rs", "#[cfg(test)] mod support;"),
        (
            "one/src/support.rs",
            "#[path = \"support/key.rs\"] mod key;",
        ),
        (
            "one/src/support/key.rs",
            "pub fn get() { static VALUE: usize = 0; }",
        ),
        (
            "one/tests/it.rs",
            "#[path = \"../src/support.rs\"] mod support;",
        ),
        (
            "two/src/lib.rs",
            "#[cfg(test)] #[path = \"../../one/src/support/key.rs\"] mod other;",
        ),
    ]
    .map(|(path, text)| local_file(path, text));
    let manifests = ["one", "two"]
        .map(|name| ProjectPath::new(format!("{name}/Cargo.toml")).expect("manifest"));
    let metadata = [
        PackageSource::new(&manifests[0], "[package]\nname='one'\nversion='0.1.0'\n"),
        PackageSource::new(&manifests[1], "[package]\nname='two'\nversion='0.1.0'\n"),
    ];
    let view = super::project_with_metadata(&files.each_ref(), &metadata, 1, None);
    let ids = view
        .graph()
        .records()
        .iter()
        .filter_map(|record| record.identity())
        .map(rift_protocol::identity::SymbolAddress::as_str)
        .collect::<BTreeSet<_>>();
    for module in ["one/support/key", "it/support/key", "two/other"] {
        for suffix in ["#get", "#get/VALUE"] {
            let address = format!("rift://symbol/rust/{module}{suffix}");
            assert!(
                ids.contains(address.as_str()),
                "missing {address} in {ids:?}"
            );
        }
    }
}
