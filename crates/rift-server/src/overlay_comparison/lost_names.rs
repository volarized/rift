//! Trees whose modules publish the names of a module that is deleted, renamed, emptied, made
//! private, replaced or added, while the files that publish them stay as they are.

use super::{Language, Part, TestResult, compare};

const RUST_HELD: &str = "pub struct Held;\npub fn unit() -> u32 {\n    1\n}\n";
const TYPESCRIPT_HELD: &str =
    "export class Held {}\nexport function unit(): number {\n  return 1;\n}\n";
const PYTHON_HELD: &str = "class Held:\n    pass\n\n\ndef unit():\n    return 1\n";

/// Modules that publish the names of one another over up to four files, by name, under another
/// name and by a glob, two that publish one name by the globs of a third, and the module of
/// a line whose file is absent.
const RUST: Language = Language {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod absent;\npub mod deep;\npub mod kept;\npub mod named;\npub mod one;\npub mod pair;\npub mod pair_a;\npub mod pair_b;\npub mod star;\npub mod user;\npub mod fill_a;\npub mod fill_b;\npub mod fill_c;\npub mod fill_d;\npub mod fill_e;\npub mod fill_f;\npub mod fill_g;\npub mod fill_h;\npub mod fill_i;\npub mod fill_j;\npub mod fill_k;\npub mod fill_l;\npub mod fill_m;\npub mod fill_n;\npub use absent::*;\npub use deep::unit as far;\npub use one::*;\n",
        ),
        (
            "src/one.rs",
            "pub mod held;\npub use held::Held;\npub use held::unit as made;\n",
        ),
        ("src/one/held.rs", RUST_HELD),
        ("src/star.rs", "pub use crate::one::held::*;\n"),
        (
            "src/named.rs",
            "pub use crate::star::unit;\npub use crate::star::Held as Kept;\n",
        ),
        ("src/deep.rs", "pub use crate::named::*;\n"),
        ("src/kept.rs", "pub fn kept() -> u32 {\n    3\n}\n"),
        (
            "src/user.rs",
            "pub fn user() -> u32 {\n    crate::far() + crate::late() + crate::made() + crate::deep::unit()\n        + crate::pair::paired()\n}\n",
        ),
        (
            "src/pair.rs",
            "pub use crate::pair_a::*;\npub use crate::pair_b::*;\n",
        ),
        ("src/pair_a.rs", "pub fn paired() -> u32 {\n    5\n}\n"),
        ("src/pair_b.rs", "pub fn paired() -> u32 {\n    6\n}\n"),
        ("src/fill_a.rs", "pub fn fill_a() {}\n"),
        ("src/fill_b.rs", "pub fn fill_b() {}\n"),
        ("src/fill_c.rs", "pub fn fill_c() {}\n"),
        ("src/fill_d.rs", "pub fn fill_d() {}\n"),
        ("src/fill_e.rs", "pub fn fill_e() {}\n"),
        ("src/fill_f.rs", "pub fn fill_f() {}\n"),
        ("src/fill_g.rs", "pub fn fill_g() {}\n"),
        ("src/fill_h.rs", "pub fn fill_h() {}\n"),
        ("src/fill_i.rs", "pub fn fill_i() {}\n"),
        ("src/fill_j.rs", "pub fn fill_j() {}\n"),
        ("src/fill_k.rs", "pub fn fill_k() {}\n"),
        ("src/fill_l.rs", "pub fn fill_l() {}\n"),
        ("src/fill_m.rs", "pub fn fill_m() {}\n"),
        ("src/fill_n.rs", "pub fn fill_n() {}\n"),
    ],
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        ("a published module that goes", &[("src/one/held.rs", None)]),
        (
            "a published module under another file name",
            &[
                ("src/one/held.rs", None),
                ("src/one/moved.rs", Some(RUST_HELD)),
            ],
        ),
        (
            "a published module renamed with its line",
            &[
                ("src/one/held.rs", None),
                ("src/one/moved.rs", Some(RUST_HELD)),
                (
                    "src/one.rs",
                    Some("pub mod moved;\npub use moved::Held;\npub use moved::unit as made;\n"),
                ),
            ],
        ),
        (
            "an emptied published module",
            &[("src/one/held.rs", Some(""))],
        ),
        // The sixth of eleven: the comparison of the main checkout folds it, and a worktree
        // that keeps the file lies over an index without it.
        (
            "one of two modules that publish the same name goes",
            &[("src/pair_b.rs", None)],
        ),
        (
            "published names made private",
            &[(
                "src/one/held.rs",
                Some("struct Held;\nfn unit() -> u32 {\n    1\n}\n"),
            )],
        ),
        (
            "published names moved to another module",
            &[
                ("src/one/held.rs", Some("")),
                (
                    "src/kept.rs",
                    Some(
                        "pub fn kept() -> u32 {\n    3\n}\npub struct Held;\npub fn unit() -> u32 {\n    1\n}\n",
                    ),
                ),
                ("src/star.rs", Some("pub use crate::kept::*;\n")),
            ],
        ),
        (
            "published names moved and their module gone",
            &[
                ("src/one/held.rs", None),
                (
                    "src/kept.rs",
                    Some(
                        "pub fn kept() -> u32 {\n    3\n}\npub struct Held;\npub fn unit() -> u32 {\n    1\n}\n",
                    ),
                ),
                ("src/star.rs", Some("pub use crate::kept::*;\n")),
            ],
        ),
        (
            "a published module that goes beside a new page",
            &[("src/one/held.rs", None), ("NOTES.md", Some("# beacon\n"))],
        ),
        (
            "a published module that comes",
            &[("src/absent.rs", Some("pub fn late() -> u32 {\n    4\n}\n"))],
        ),
    ],
};

/// Modules that export the names of one another as the Rust tree publishes them, and one that
/// exports another as a namespace.
const TYPESCRIPT: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"main\": \"src/index.ts\"}\n",
        ),
        ("src/held.ts", TYPESCRIPT_HELD),
        (
            "src/one.ts",
            "export { Held } from './held';\nexport { unit as made } from './held';\n",
        ),
        ("src/star.ts", "export * from './held';\n"),
        (
            "src/named.ts",
            "export { Held as Kept, unit } from './star';\n",
        ),
        ("src/deep.ts", "export * from './named';\n"),
        ("src/space.ts", "export * as held from './star';\n"),
        (
            "src/index.ts",
            "export * from './absent';\nexport { unit as far } from './deep';\nexport * from './one';\nexport * from './space';\n",
        ),
        (
            "src/kept.ts",
            "export function kept(): number {\n  return 3;\n}\n",
        ),
        (
            "src/user.ts",
            "import { unit } from './deep';\nimport { far, late, made } from './index';\nimport { paired } from './pair';\nexport function user(): number {\n  return far() + late() + made() + unit() + paired();\n}\n",
        ),
        (
            "src/pair.ts",
            "export * from './pairA';\nexport * from './pairB';\n",
        ),
        (
            "src/pairA.ts",
            "export function paired(): number {\n  return 5;\n}\n",
        ),
        (
            "src/pairB.ts",
            "export function paired(): number {\n  return 6;\n}\n",
        ),
        ("src/fill_a.ts", "export function fill_a(): void {}\n"),
        ("src/fill_b.ts", "export function fill_b(): void {}\n"),
        ("src/fill_c.ts", "export function fill_c(): void {}\n"),
        ("src/fill_d.ts", "export function fill_d(): void {}\n"),
        ("src/fill_e.ts", "export function fill_e(): void {}\n"),
        ("src/fill_f.ts", "export function fill_f(): void {}\n"),
        ("src/fill_g.ts", "export function fill_g(): void {}\n"),
        ("src/fill_h.ts", "export function fill_h(): void {}\n"),
        ("src/fill_i.ts", "export function fill_i(): void {}\n"),
        ("src/fill_j.ts", "export function fill_j(): void {}\n"),
        ("src/fill_k.ts", "export function fill_k(): void {}\n"),
        ("src/fill_l.ts", "export function fill_l(): void {}\n"),
        ("src/fill_m.ts", "export function fill_m(): void {}\n"),
        ("src/fill_n.ts", "export function fill_n(): void {}\n"),
    ],
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        ("a published module that goes", &[("src/held.ts", None)]),
        (
            "a published module under another file name",
            &[
                ("src/held.ts", None),
                ("src/moved.ts", Some(TYPESCRIPT_HELD)),
            ],
        ),
        (
            "a published module renamed with its line",
            &[
                ("src/held.ts", None),
                ("src/moved.ts", Some(TYPESCRIPT_HELD)),
                ("src/star.ts", Some("export * from './moved';\n")),
            ],
        ),
        ("an emptied published module", &[("src/held.ts", Some(""))]),
        // The sixth of eleven: the comparison of the main checkout folds it, and a worktree
        // that keeps the file lies over an index without it.
        (
            "one of two modules that publish the same name goes",
            &[("src/pairB.ts", None)],
        ),
        (
            "published names made private",
            &[(
                "src/held.ts",
                Some("class Held {}\nfunction unit(): number {\n  return 1;\n}\n"),
            )],
        ),
        (
            "published names moved to another module",
            &[
                ("src/held.ts", Some("")),
                (
                    "src/kept.ts",
                    Some(
                        "export function kept(): number {\n  return 3;\n}\nexport class Held {}\nexport function unit(): number {\n  return 1;\n}\n",
                    ),
                ),
                ("src/star.ts", Some("export * from './kept';\n")),
            ],
        ),
        (
            "published names moved and their module gone",
            &[
                ("src/held.ts", None),
                (
                    "src/kept.ts",
                    Some(
                        "export function kept(): number {\n  return 3;\n}\nexport class Held {}\nexport function unit(): number {\n  return 1;\n}\n",
                    ),
                ),
                ("src/star.ts", Some("export * from './kept';\n")),
            ],
        ),
        (
            "a published module that goes beside a new page",
            &[("src/held.ts", None), ("NOTES.md", Some("# beacon\n"))],
        ),
        (
            "a published module that comes",
            &[(
                "src/absent.ts",
                Some("export function late(): number {\n  return 4;\n}\n"),
            )],
        ),
    ],
};

/// Modules that publish the names of one another as the Rust tree does.
const PYTHON: Language = Language {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        (
            "beacon/__init__.py",
            "from .absent import *\nfrom .deep import unit as far\nfrom .one import Held, made\n\n__all__ = [\"Held\", \"far\", \"made\"]\n",
        ),
        ("beacon/held.py", PYTHON_HELD),
        (
            "beacon/one.py",
            "from beacon.held import Held\nfrom beacon.held import unit as made\n\n__all__ = [\"Held\", \"made\"]\n",
        ),
        ("beacon/star.py", "from beacon.held import *\n"),
        (
            "beacon/named.py",
            "from beacon.star import Held as Kept, unit\n\n__all__ = [\"Kept\", \"unit\"]\n",
        ),
        ("beacon/deep.py", "from beacon.named import *\n"),
        ("beacon/kept.py", "def kept():\n    return 3\n"),
        (
            "beacon/user.py",
            "from beacon import far, late, made\nfrom beacon.deep import unit\nfrom beacon.pair import paired\n\n\ndef user():\n    return far() + late() + made() + unit() + paired()\n",
        ),
        (
            "beacon/pair.py",
            "from beacon.pair_a import *\nfrom beacon.pair_b import *\n",
        ),
        ("beacon/pair_a.py", "def paired():\n    return 5\n"),
        ("beacon/pair_b.py", "def paired():\n    return 6\n"),
        ("other/__init__.py", ""),
        ("other/fill_a.py", "def fill_a():\n    return 1\n"),
        ("other/fill_b.py", "def fill_b():\n    return 1\n"),
        ("other/fill_c.py", "def fill_c():\n    return 1\n"),
        ("other/fill_d.py", "def fill_d():\n    return 1\n"),
        ("other/fill_e.py", "def fill_e():\n    return 1\n"),
        ("other/fill_f.py", "def fill_f():\n    return 1\n"),
        ("other/fill_g.py", "def fill_g():\n    return 1\n"),
        ("other/fill_h.py", "def fill_h():\n    return 1\n"),
        ("other/fill_i.py", "def fill_i():\n    return 1\n"),
        ("other/fill_j.py", "def fill_j():\n    return 1\n"),
        ("other/fill_k.py", "def fill_k():\n    return 1\n"),
        ("other/fill_l.py", "def fill_l():\n    return 1\n"),
        ("other/fill_m.py", "def fill_m():\n    return 1\n"),
        ("other/fill_n.py", "def fill_n():\n    return 1\n"),
    ],
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        ("a published module that goes", &[("beacon/held.py", None)]),
        (
            "a published module under another file name",
            &[
                ("beacon/held.py", None),
                ("beacon/moved.py", Some(PYTHON_HELD)),
            ],
        ),
        (
            "a published module renamed with its line",
            &[
                ("beacon/held.py", None),
                ("beacon/moved.py", Some(PYTHON_HELD)),
                ("beacon/star.py", Some("from beacon.moved import *\n")),
            ],
        ),
        (
            "an emptied published module",
            &[("beacon/held.py", Some(""))],
        ),
        // The sixth of eleven: the comparison of the main checkout folds it, and a worktree
        // that keeps the file lies over an index without it.
        (
            "one of two modules that publish the same name goes",
            &[("beacon/pair_b.py", None)],
        ),
        (
            "published names made private",
            &[(
                "beacon/held.py",
                Some("class _Held:\n    pass\n\n\ndef _unit():\n    return 1\n"),
            )],
        ),
        (
            "published names moved to another module",
            &[
                ("beacon/held.py", Some("")),
                (
                    "beacon/kept.py",
                    Some(
                        "def kept():\n    return 3\n\n\nclass Held:\n    pass\n\n\ndef unit():\n    return 1\n",
                    ),
                ),
                ("beacon/star.py", Some("from beacon.kept import *\n")),
            ],
        ),
        (
            "published names moved and their module gone",
            &[
                ("beacon/held.py", None),
                (
                    "beacon/kept.py",
                    Some(
                        "def kept():\n    return 3\n\n\nclass Held:\n    pass\n\n\ndef unit():\n    return 1\n",
                    ),
                ),
                ("beacon/star.py", Some("from beacon.kept import *\n")),
            ],
        ),
        (
            "a published module that goes beside a new page",
            &[("beacon/held.py", None), ("NOTES.md", Some("# beacon\n"))],
        ),
        (
            "a published module that comes",
            &[("beacon/absent.py", Some("def late():\n    return 4\n"))],
        ),
    ],
};

in_parts! {
    rust_checkouts_lose_the_published_names_of_a_lost_module:
        compare(&RUST) in first second third fourth fifth;
    typescript_checkouts_lose_the_published_names_of_a_lost_module:
        compare(&TYPESCRIPT) in first second third fourth fifth;
    python_checkouts_lose_the_published_names_of_a_lost_module:
        compare(&PYTHON) in first second third fourth fifth;
}
