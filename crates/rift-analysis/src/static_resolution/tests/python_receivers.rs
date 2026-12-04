//! Python receivers whose class static resolution proves through joins, guards, slots,
//! rebinding, mapping views and properties.

use super::{WORK_MAX, calls, resolution, source_of, target};

const HEADER: &str = "from functools import cached_property\nfrom typing import Optional\nclass Item:\n    def read(self) -> int: return 1\n";

/// The callers of each `.read()` call that resolves to `Item.read`.
fn readers(body: &str) -> Vec<String> {
    let source = format!("{HEADER}{body}");
    let result = resolution("python", &[("main.py", &source)], &[], WORK_MAX);
    calls(&result, "main.py")
        .filter(|edge| {
            source_of(edge, &source).ends_with(".read()")
                && target(edge) == "rift://symbol/local/~/python/main#Item/read"
        })
        .filter_map(|edge| edge.edge_from.as_ref())
        .map(|from| {
            from.as_str()
                .strip_prefix("rift://symbol/local/~/python/main#")
                .expect("declaration in the main module")
                .to_owned()
        })
        .collect()
}

#[test]
fn test_python_joined_receivers_need_an_instance_on_every_branch() {
    let observed = readers(
        "def joined(flag: bool) -> None:\n    if flag:\n        value = Item()\n    else:\n        value = Item()\n    value.read()\ndef mixed(flag: bool) -> None:\n    if flag:\n        value = Item()\n    else:\n        value = Item\n    value.read()\n",
    );
    assert_eq!(observed, ["joined"]);
}

#[test]
fn test_python_guards_inside_a_loop_keep_the_guarded_receiver() {
    let observed = readers(
        "def looped(flag: bool) -> None:\n    value = None\n    if flag:\n        value = Item()\n    for _ in range(2):\n        if value is not None:\n            value.read()\ndef outside(flag: bool) -> None:\n    value = None\n    if flag:\n        value = Item()\n    if value is not None:\n        for _ in range(2):\n            value.read()\n",
    );
    assert_eq!(observed, ["looped"]);
}

#[test]
fn test_python_member_writes_to_unrelated_classes_keep_an_inherited_slot() {
    let classes = "class Base:\n    def read(self) -> int: return 1\nclass Child(Base):\n    pass\nclass Other:\n    def read(self) -> int: return 2\n";
    let result = |writes: &str| {
        let source = format!("{classes}{writes}def use() -> None:\n    Child().read()\n");
        let resolved = resolution("python", &[("main.py", &source)], &[], WORK_MAX);
        calls(&resolved, "main.py")
            .filter(|edge| source_of(edge, &source) == "Child().read()")
            .map(|edge| target(edge).to_owned())
            .collect::<Vec<_>>()
    };
    let base = "rift://symbol/local/~/python/main#Base/read";
    assert_eq!(
        result(
            "def patch() -> None:\n    Other.read = len\n    other = Other()\n    other.read = len\n"
        ),
        [base]
    );
    assert_eq!(
        result("def patch() -> None:\n    Child.read = len\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_python_class_rebinding_keeps_only_the_class_or_its_wrapper() {
    assert_eq!(
        readers("Item = Item\ndef kept() -> None:\n    Item().read()\n"),
        ["kept"]
    );
    assert_eq!(
        readers("Item: object = Item\ndef annotated() -> None:\n    Item().read()\n"),
        Vec::<String>::new()
    );
}

#[test]
fn test_python_mapping_views_type_their_elements_and_other_methods_do_not() {
    let observed = readers(
        "def views(values: dict[str, Item]) -> None:\n    for value in values.values():\n        value.read()\n    for value in values.copy():\n        value.read()\n",
    );
    assert_eq!(observed, ["views"]);
}

#[test]
fn test_python_only_a_plain_property_types_its_member() {
    let observed = readers(
        "class Holder:\n    @property\n    def kept(self) -> Item: return Item()\n    @cached_property\n    def cached(self) -> Item: return Item()\ndef use(holder: Holder) -> None:\n    holder.kept.read()\n    holder.cached.read()\n",
    );
    assert_eq!(observed, ["use"]);
}

#[test]
fn test_python_a_class_object_annotation_holds_the_class_itself() {
    let source =
        format!("{HEADER}maker: type[Item] = Item\ndef built() -> None:\n    maker.read(Item())\n");
    let result = resolution("python", &[("main.py", &source)], &[], WORK_MAX);
    let targets = calls(&result, "main.py")
        .filter(|edge| source_of(edge, &source) == "maker.read(Item())")
        .map(|edge| target(edge).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(targets, ["rift://symbol/local/~/python/main#Item/read"]);
}
