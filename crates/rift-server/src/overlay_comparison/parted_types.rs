//! Trees where a declaration of a type appears, changes or goes in another file than the type
//! itself, so that the declarations of one symbol lie in both layers of an index.

use super::{Language, Part, TestResult, compare};

/// Two types of one file, one of them with an implementation in another file, and a module that
/// publishes both.
const RUST: Language = Language {
    files: &[
        (
            "Cargo.toml",
            "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod held;\npub mod shape;\npub mod unit;\npub mod user;\npub mod fill_a;\npub mod fill_b;\npub mod fill_c;\npub mod fill_d;\npub mod fill_e;\npub mod fill_f;\npub mod fill_g;\npub mod fill_h;\npub mod fill_i;\npub mod fill_j;\npub mod fill_k;\npub mod fill_l;\npub use shape::Rect;\npub use shape::*;\n",
        ),
        (
            "src/shape.rs",
            "pub trait Named {\n    fn name(&self) -> u32;\n}\npub struct Rect {\n    pub side: u32,\n}\npub struct Held {\n    pub side: u32,\n}\n",
        ),
        (
            "src/held.rs",
            "impl crate::shape::Held {\n    pub fn held(&self) -> u32 {\n        self.side\n    }\n}\n",
        ),
        ("src/unit.rs", "pub fn unit() -> u32 {\n    1\n}\n"),
        (
            "src/user.rs",
            "pub fn user(rect: &crate::Rect, held: &crate::Held) -> u32 {\n    rect.side + held.held() + crate::unit::unit()\n}\n",
        ),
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
    ],
    flow: ("user", "unit"),
    edits: &[
        ("no edit", &[]),
        (
            "an implementation by a published name",
            &[(
                "src/unit.rs",
                Some(
                    "pub fn unit() -> u32 {\n    1\n}\nimpl crate::Rect {\n    pub fn probe(&self) -> u32 {\n        self.side\n    }\n}\n",
                ),
            )],
        ),
        (
            "a trait implemented in another file",
            &[(
                "src/unit.rs",
                Some(
                    "pub fn unit() -> u32 {\n    1\n}\nimpl crate::shape::Named for crate::shape::Rect {\n    fn name(&self) -> u32 {\n        self.side\n    }\n}\n",
                ),
            )],
        ),
        (
            "a trait of the standard library implemented in another file",
            &[(
                "src/unit.rs",
                Some(
                    "pub fn unit() -> u32 {\n    1\n}\nimpl Clone for crate::shape::Rect {\n    fn clone(&self) -> Self {\n        Self { side: self.side }\n    }\n}\n",
                ),
            )],
        ),
        (
            "implementations in two files",
            &[
                (
                    "src/unit.rs",
                    Some(
                        "pub fn unit() -> u32 {\n    1\n}\nimpl crate::shape::Rect {\n    pub fn probe(&self) -> u32 {\n        self.side\n    }\n}\n",
                    ),
                ),
                (
                    "src/fill_a.rs",
                    Some(
                        "pub fn fill_a() {}\nimpl crate::shape::Rect {\n    pub fn other(&self) -> u32 {\n        self.side\n    }\n}\n",
                    ),
                ),
            ],
        ),
        (
            "an implementation in another file",
            &[(
                "src/unit.rs",
                Some(
                    "pub fn unit() -> u32 {\n    1\n}\nimpl crate::shape::Rect {\n    pub fn probe(&self) -> u32 {\n        self.side\n    }\n}\n",
                ),
            )],
        ),
        (
            "an implementation in another file beside an edited type",
            &[
                (
                    "src/unit.rs",
                    Some(
                        "pub fn unit() -> u32 {\n    1\n}\nimpl crate::shape::Rect {\n    pub fn probe(&self) -> u32 {\n        self.side\n    }\n}\n",
                    ),
                ),
                (
                    "src/shape.rs",
                    Some(
                        "pub trait Named {\n    fn name(&self) -> u32;\n}\npub struct Rect {\n    pub side: u32,\n}\npub struct Held {\n    pub side: u32,\n}\npub fn more() {}\n",
                    ),
                ),
            ],
        ),
        (
            "a derived trait",
            &[(
                "src/shape.rs",
                Some(
                    "pub trait Named {\n    fn name(&self) -> u32;\n}\n#[derive(Clone, Debug)]\npub struct Rect {\n    pub side: u32,\n}\npub struct Held {\n    pub side: u32,\n}\n",
                ),
            )],
        ),
        (
            "a type whose implementation stays in another file",
            &[(
                "src/shape.rs",
                Some(
                    "pub trait Named {\n    fn name(&self) -> u32;\n}\npub struct Rect {\n    pub side: u32,\n}\npub struct Held {\n    pub top: u32,\n    pub side: u32,\n}\n",
                ),
            )],
        ),
        (
            "an implementation in another file that goes",
            &[("src/held.rs", Some(""))],
        ),
        (
            "an implementation moved to the file of its type",
            &[
                ("src/held.rs", Some("")),
                (
                    "src/shape.rs",
                    Some(
                        "pub trait Named {\n    fn name(&self) -> u32;\n}\npub struct Rect {\n    pub side: u32,\n}\npub struct Held {\n    pub side: u32,\n}\nimpl crate::shape::Held {\n    pub fn held(&self) -> u32 {\n        self.side\n    }\n}\n",
                    ),
                ),
            ],
        ),
    ],
};

/// An interface and a class that another module can add members to.
const TYPESCRIPT: Language = Language {
    files: &[
        (
            "package.json",
            "{\"name\": \"beacon\", \"version\": \"1.0.0\", \"main\": \"src/index.ts\"}\n",
        ),
        (
            "src/index.ts",
            "export * from \"./shape\";\nexport { unit } from \"./unit\";\n",
        ),
        (
            "src/shape.ts",
            "export interface Rect {\n  side: number;\n}\nexport class Box {\n  side = 1;\n}\n",
        ),
        (
            "src/unit.ts",
            "import { Box, type Rect } from \"./shape\";\nexport function unit(box: Box, rect: Rect): number {\n  return box.side + rect.side;\n}\n",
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
    ],
    flow: ("unit", "unit"),
    edits: &[
        ("no edit", &[]),
        (
            "members added to a global type",
            &[(
                "src/unit.ts",
                Some(
                    "import { Box, type Rect } from \"./shape\";\nexport function unit(box: Box, rect: Rect): number {\n  return box.side + rect.side;\n}\ndeclare global {\n  interface Array<T> {\n    probe(): T;\n  }\n}\n",
                ),
            )],
        ),
        (
            "members added from another module",
            &[(
                "src/unit.ts",
                Some(
                    "import { Box, type Rect } from \"./shape\";\nexport function unit(box: Box, rect: Rect): number {\n  return box.side + rect.side;\n}\ndeclare module \"./shape\" {\n  interface Rect {\n    top: number;\n  }\n  interface Box {\n    extra(): number;\n  }\n}\nBox.prototype.extra = function (): number {\n  return this.side;\n};\n",
                ),
            )],
        ),
        (
            "declarations merged in one file",
            &[(
                "src/shape.ts",
                Some(
                    "export interface Rect {\n  side: number;\n}\nexport class Box {\n  side = 1;\n}\nexport interface Rect {\n  top: number;\n}\nexport namespace Box {\n  export const unit = 1;\n}\n",
                ),
            )],
        ),
    ],
};

/// A class that another module extends or adds attributes to.
const PYTHON: Language = Language {
    files: &[
        (
            "pyproject.toml",
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        ),
        (
            "beacon/__init__.py",
            "from beacon.shape import Rect\n\n__all__ = [\"Rect\"]\n",
        ),
        (
            "beacon/shape.py",
            "class Rect:\n    def __init__(self):\n        self.side = 1\n",
        ),
        (
            "beacon/unit.py",
            "from beacon.shape import Rect\n\n\ndef unit(rect: Rect):\n    return rect.side\n",
        ),
        ("beacon/fill_a.py", "def fill_a():\n    return 1\n"),
        ("beacon/fill_b.py", "def fill_b():\n    return 1\n"),
        ("beacon/fill_c.py", "def fill_c():\n    return 1\n"),
        ("beacon/fill_d.py", "def fill_d():\n    return 1\n"),
        ("beacon/fill_e.py", "def fill_e():\n    return 1\n"),
        ("beacon/fill_f.py", "def fill_f():\n    return 1\n"),
        ("beacon/fill_g.py", "def fill_g():\n    return 1\n"),
        ("beacon/fill_h.py", "def fill_h():\n    return 1\n"),
        ("beacon/fill_i.py", "def fill_i():\n    return 1\n"),
        ("beacon/fill_j.py", "def fill_j():\n    return 1\n"),
        ("beacon/fill_k.py", "def fill_k():\n    return 1\n"),
        ("beacon/fill_l.py", "def fill_l():\n    return 1\n"),
    ],
    flow: ("unit", "unit"),
    edits: &[
        ("no edit", &[]),
        (
            "a class extended in another module",
            &[(
                "beacon/unit.py",
                Some(
                    "from beacon.shape import Rect\n\n\ndef unit(rect: Rect):\n    return rect.side\n\n\nclass Wide(Rect):\n    def area(self):\n        return self.side\n",
                ),
            )],
        ),
        (
            "attributes set from another module",
            &[(
                "beacon/unit.py",
                Some(
                    "from beacon.shape import Rect\n\n\ndef unit(rect: Rect):\n    return rect.side\n\n\ndef area(self):\n    return self.side\n\n\nRect.area = area\nRect.top = 2\n",
                ),
            )],
        ),
    ],
};

in_parts! {
    rust_checkouts_read_the_declarations_of_one_type_from_both_layers:
        compare(&RUST) in first second third fourth fifth;
    typescript_checkouts_read_the_declarations_of_one_type_from_both_layers:
        compare(&TYPESCRIPT) in first second third;
    python_checkouts_read_the_declarations_of_one_type_from_both_layers:
        compare(&PYTHON) in first second;
}
