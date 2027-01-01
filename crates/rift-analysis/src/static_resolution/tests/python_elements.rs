//! Python receivers taken from the declared element type of an iterated container.

use super::{calls, resolution, source_of, target};
use rift_protocol::identity::SymbolAddress;

const HEADER: &str = "import typing\nimport typing as t\nfrom typing import List, Sequence\nclass Item:\n    def read(self) -> int: return 1\nclass Other:\n    def read(self) -> int: return 2\n";

fn readers(body: &str) -> Vec<String> {
    let source = format!("{HEADER}{body}");
    let result = resolution("python", &[("main.py", &source)], &[]);
    calls(&result, "main.py")
        .filter(|edge| {
            source_of(edge, &source).ends_with(".read()")
                && target(edge) == "rift://symbol/python/main#Item/read"
        })
        .filter_map(|edge| edge.edge_from.as_ref())
        .map(|from| {
            let identity = SymbolAddress::parse(from.as_str()).expect("canonical caller");
            assert_eq!(identity.language().name, "python");
            assert_eq!(identity.path().module(), ["main"]);
            identity.path().declarations().join("/")
        })
        .collect()
}

#[test]
fn test_python_loop_elements_take_the_declared_element_class() {
    let observed = readers(
        "class Holder:\n    items: t.List[Item]\n    def __init__(self, loaders: t.Sequence[Item]) -> None:\n        self.loaders = loaders\n    def fields(self) -> None:\n        for item in self.items:\n            item.read()\n    def each(self) -> None:\n        for loader in self.loaders:\n            loader.read()\ndef produce() -> typing.Iterable[Item]:\n    return []\ndef returned() -> None:\n    for field in produce():\n        field.read()\ndef builtin(values: list[Item]) -> None:\n    for value in values:\n        value.read()\ndef imported(values: Sequence['Item']) -> None:\n    for value in values:\n        value.read()\ndef optional(values: t.Optional[List[Item]]) -> None:\n    for value in values:\n        value.read()\n    for value in values:\n        value.read()\n",
    );
    assert_eq!(
        observed,
        [
            "Holder/fields",
            "Holder/each",
            "returned",
            "builtin",
            "imported",
            "optional",
            "optional",
        ]
    );
}

#[test]
fn test_python_loop_elements_refuse_unknown_and_shadowed_containers() {
    for body in [
        "def mapping(values: t.Dict[Other, Item]) -> None:\n    for value in values:\n        value.read()\n",
        "def either(values: t.List[Item]) -> None:\n    for value in values or []:\n        value.read()\n",
        "def untyped(values) -> None:\n    for value in values:\n        value.read()\n",
        "def unpacked(values: t.List[Item]) -> None:\n    for value, other in values:\n        value.read()\n",
        "def union(values: t.List[t.Union[Item, Other]]) -> None:\n    for value in values:\n        value.read()\n",
        "list = dict\ndef shadowed(values: list[Item]) -> None:\n    for value in values:\n        value.read()\n",
        "def rebound(values: t.List[Item]) -> None:\n    for value in values:\n        value = Other()\n        value.read()\n",
        "class Box:\n    pass\ndef local_generic(values: Box[Item]) -> None:\n    for value in values:\n        value.read()\n",
    ] {
        assert_eq!(readers(body), Vec::<String>::new(), "{body}");
    }
}

#[test]
fn test_python_element_types_follow_container_position_and_view() {
    let header = "import collections.abc as cabc\nimport collections.abc\nfrom collections import abc, deque\n";
    for (signature, body) in [
        ("values: t.Dict[Item, Other]", "for value in values:"),
        ("values: dict[Other, Item]", "for value in values.values():"),
        ("values: dict[Item, Other]", "for value in values.keys():"),
        (
            "values: dict[Other, Item]",
            "for key, value in values.items():",
        ),
        (
            "values: t.Mapping[Item, Other]",
            "for value, key in values.items():",
        ),
        ("values: tuple[Item, ...]", "for value in values:"),
        (
            "values: list[tuple[Other, Item]]",
            "for key, value in values:",
        ),
        (
            "values: list[tuple[Item, ...]]",
            "for key, other, value in values:",
        ),
        ("values: list[list[Item]]", "for key, value in values:"),
        (
            "values: list[tuple[str, Item]]",
            "for [key, value] in values:",
        ),
        (
            "values: list[tuple[str, Item]]",
            "for (key, value) in values:",
        ),
        ("values: cabc.Sequence[Item]", "for value in values:"),
        (
            "values: collections.abc.Iterable[Item]",
            "for value in values:",
        ),
        (
            "values: abc.Mapping[str, Item]",
            "for key, value in values.items():",
        ),
        ("values: deque[Item]", "for value in values:"),
        (
            "values: collections.OrderedDict[str, Item]",
            "for value in values.values():",
        ),
        (
            "values: t.Generator[Item, None, Other]",
            "for value in values:",
        ),
        ("values: list[Item] | None", "for value in values:"),
        (
            "values: t.Optional[t.Dict[str, Item]]",
            "for value in values.values():",
        ),
        ("values: 'list[Item]'", "for value in values:"),
        (
            "groups: list[list[Item]]",
            "for values in groups:\n        for value in values:",
        ),
        (
            "groups: dict[str, list[Item]]",
            "for key, values in groups.items():\n        for value in values:",
        ),
        (
            "pair: tuple[Other, Item]",
            "key, value = pair\n    if value:",
        ),
        ("items: list[Item]", "key, value = items\n    if value:"),
    ] {
        let source = format!(
            "{header}def use({signature}) -> None:\n    {body}\n            value.read()\n"
        );
        assert_eq!(readers(&source), ["use"], "{signature} {body}");
    }
}

#[test]
fn test_python_element_types_follow_returns_names_and_comprehensions() {
    let observed = readers(
        "class Owner:\n    def all(self) -> list[Item]: return []\n    @property\n    def known(self) -> list[Item]: return []\n    def held(self):\n        for item in self.known:\n            item.read()\n    def named(self):\n        items = self.all()\n        for item in items:\n            item.read()\n    def kept(self, pair: tuple[Item, Other]):\n        self.item, self.other = pair\n    def later(self):\n        self.item.read()\ndef pairs() -> dict[str, Item]: return {}\ndef listed(values: list[Item]):\n    return [value.read() for value in values]\ndef generated(values: list[Item]):\n    return any(value.read() for value in values if value.read())\ndef entries():\n    return {key: value.read() for key, value in pairs().items()}\ndef unpacked():\n    item, count = split()\n    item.read()\ndef split() -> tuple[Item, int]: return Item(), 1\n",
    );
    assert_eq!(
        observed,
        [
            "Owner/held",
            "Owner/named",
            "Owner/later",
            "listed",
            "generated",
            "generated",
            "entries",
            "unpacked",
        ]
    );
}

#[test]
fn test_python_lists_built_by_appends_take_the_appended_class() {
    let observed = readers(
        "class Group:\n    def get(self, name) -> t.Optional[Item]: return None\n    def commands(self, names):\n        commands = []\n        for name in names:\n            cmd = self.get(name)\n            if cmd is None:\n                continue\n            commands.append((name, cmd))\n        if len(commands):\n            limit = max(len(cmd[0]) for cmd in commands)\n            for name, cmd in commands:\n                cmd.read()\ndef single(item: Item):\n    items = []\n    items.append(item)\n    items.append(Item())\n    items.sort()\n    for each in items:\n        each.read()\n",
    );
    assert_eq!(observed, ["Group/commands", "single"]);
}

#[test]
fn test_python_element_types_refuse_mismatched_and_computed_parts() {
    for body in [
        "def use(values: list[tuple[str, str, Item]]):\n    for key, value in values:\n        value.read()\n",
        "def use(values: list[tuple[Item, Other]]):\n    for key, value in values:\n        value.read()\n",
        "def use(values: list[tuple[Item, ...]]):\n    for key, *value in values:\n        value.read()\n",
        "def use(values: list[tuple[Item, Item]]):\n    for *key, value in values:\n        value.read()\n",
        "def use(values: list[tuple[int, tuple[Item, Item]]]):\n    for key, (value, other) in values:\n        value.read()\n",
        "def use(values: tuple[Item, Other]):\n    for value in values:\n        value.read()\n",
        "def use(values: dict[str, Item]):\n    for key, value in values:\n        value.read()\n",
        "def use(values: dict[str, Item]):\n    for key, value, other in values.items():\n        value.read()\n",
        "def use(values: list[Item]):\n    for value in values.values():\n        value.read()\n",
        "def use(values: list[Item] | set[Item]):\n    for value in values:\n        value.read()\n",
        "def use(values: list):\n    for value in values:\n        value.read()\n",
        "def use(values: list[tuple[str, Item]]):\n    for key, value in values:\n        value = Other()\n        value.read()\n",
        "def use(value: tuple[Item, Other]):\n    value.read()\n",
        "import local.abc as cabc\nclass Mapping: pass\ndef use(values: cabc.Mapping[str, Item]):\n    for value in values.values():\n        value.read()\n",
        "class Store:\n    def items(self): return []\ndef use(values: Store):\n    for key, value in values.items():\n        value.read()\n",
        "def use(item: Item, other: Other):\n    values = []\n    values.append(item)\n    values.append(other)\n    for value in values:\n        value.read()\n",
        "def use(item: Item, more):\n    values = []\n    values.append(item)\n    values.extend(more)\n    for value in values:\n        value.read()\n",
        "def use(item: Item, more):\n    values = []\n    values.append(item)\n    values += more\n    for value in values:\n        value.read()\n",
        "def use(item: Item, flag):\n    values = []\n    values.append((item, flag))\n    for value, flag, other in values:\n        value.read()\n",
        "values = []\ndef use(item: Item):\n    values.append(item)\n    for value in values:\n        value.read()\n",
        "def use(item: Item):\n    values = []\n    for value in values:\n        value.read()\n",
        "def use(values):\n    return [value.read() for value in values]\n",
        "def use(value: list[Item]):\n    value.read()\n",
    ] {
        assert_eq!(readers(body), Vec::<String>::new(), "{body}");
    }
}

#[test]
fn test_python_cyclic_elements_and_attributes_stay_within_their_budget() {
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let mut source = format!("{HEADER}class Owner:\n    def __init__(self):\n");
    for name in names {
        source += &["        self.", name, " = Item()\n"].concat();
        for other in names {
            source += &["        self.", name, " = self.", other, "\n"].concat();
        }
    }
    source.push_str("    def use(self):\n");
    for name in names {
        source += &["        self.", name, ".read()\n"].concat();
    }
    source.push_str("def use(item: Item):\n    stack = []\n");
    for _ in names {
        source.push_str("    for each in stack: stack.append(each)\n");
    }
    source.push_str("    for each in stack: each.read()\n    item.read()\n");
    let result = resolution("python", &[("main.py", &source)], &[]);
    assert_eq!(result.unavailable_sources, 0);

    let owners = calls(&result, "main.py")
        .filter(|edge| super::target_path_ends_with(edge, &["Item", "read"]))
        .filter_map(|edge| edge.edge_from.as_ref())
        .map(|from| from.as_str().to_owned())
        .collect::<Vec<_>>();
    let mut expected = vec!["rift://symbol/python/main#Owner/use"; names.len()];
    expected.push("rift://symbol/python/main#use");
    assert_eq!(owners, expected);
}

#[test]
fn test_python_appended_lists_refuse_uses_that_may_change_their_elements() {
    for uses in [
        "    values[:] = more\n",
        "    values[0] = more\n",
        "    del values[0]\n",
        "    fill(values)\n",
        "    fill(into=values)\n",
        "    add = values.append\n    add(more)\n",
        "    other = values\n    other.append(more)\n",
        "    values.insert(0, more)\n",
        "    values.extend(more)\n",
        "    values += more\n",
        "    def inner(): values.append(more)\n    inner()\n",
        "    keep = lambda: values\n",
        "    held = [values]\n",
        "    yield values\n",
        "    values = []\n",
        "    other = values = []\n",
    ] {
        let body = format!(
            "def use(item: Item, more):\n    values = []\n    values.append(item)\n{uses}    for value in values:\n        value.read()\n"
        );
        assert_eq!(readers(&body), Vec::<String>::new(), "{body}");
    }
}

#[test]
fn test_python_appended_lists_refuse_uses_written_before_the_list() {
    for body in [
        "def use(item: Item, more):\n    def add(): values.extend(more)\n    values = []\n    values.append(item)\n    add()\n    for value in values:\n        value.read()\n",
        "def use(item: Item, more):\n    add = lambda: values.extend(more)\n    values = []\n    values.append(item)\n    add()\n    for value in values:\n        value.read()\n",
        "def use(item: Item, flags):\n    for flag in flags:\n        if flag:\n            fill(values)\n        else:\n            values = []\n            values.append(item)\n        for value in values:\n            value.read()\n",
        "def use(item: Item):\n    other = values = []\n    other.append(Other())\n    values.append(item)\n    for value in values:\n        value.read()\n",
        "def use(item: Item):\n    values = other = []\n    other.append(Other())\n    values.append(item)\n    for value in values:\n        value.read()\n",
    ] {
        assert_eq!(readers(body), Vec::<String>::new(), "{body}");
    }
    // A list of another scope is judged by its own uses alone.
    assert_eq!(
        readers(
            "def first(more):\n    values = []\n    fill(values)\ndef use(item: Item):\n    values = []\n    values.append(item)\n    for value in values:\n        value.read()\ndef last():\n    values = []\n    return values\n"
        ),
        ["use"]
    );
}

#[test]
fn test_python_appended_lists_hold_the_values_appended_before_the_read() {
    for (body, expected) in [
        (
            "def use(item: Item):\n    values = []\n    for value in values:\n        value.read()\n    values.append(item)\n",
            Vec::<&str>::new(),
        ),
        (
            "def use(item: Item, other: Other):\n    values = []\n    values.append(item)\n    for value in values:\n        value.read()\n    values.append(other)\n",
            vec!["use"],
        ),
        (
            "def use(item: Item, flag):\n    values = []\n    while flag:\n        for value in values:\n            value.read()\n        values.append(item)\n",
            vec!["use"],
        ),
        (
            "def use(item: Item):\n    values = []\n    values.append(item)\n    count = len(values)\n    values.sort()\n    values.pop()\n    obj.values = 1\n    call(values=1)\n    for value in values:\n        value.read()\n",
            vec!["use"],
        ),
    ] {
        assert_eq!(readers(body), expected, "{body}");
    }
}

#[test]
fn test_python_redefined_properties_supply_no_elements() {
    for property in [
        "    @property\n    def items(self) -> list[Item]: return []\n    @property\n    def items(self) -> list[Other]: return []\n",
        "    @property\n    def items(self) -> list[Item]: return []\n    @items.getter\n    def items(self) -> list[Other]: return []\n",
        "    @property\n    def items(self) -> list[Item]: return []\n    def items(self) -> list[Other]: return []\n",
        "    @property\n    def items(self) -> list[Item]: return []\n    items: list[Other] = []\n",
        "    def property(call): return call\n    @property\n    def items(self) -> list[Item]: return []\n",
    ] {
        let body = format!(
            "class Owner:\n{property}    def loop(self):\n        for item in self.items:\n            item.read()\n    def unpack(self):\n        first, second = self.items\n        first.read()\n"
        );
        assert_eq!(readers(&body), Vec::<String>::new(), "{body}");
    }
    let body = "class Owner:\n    @property\n    def items(self) -> list[Item]: return []\n    @items.setter\n    def items(self, value): pass\n    def loop(self):\n        for item in self.items:\n            item.read()\n    def unpack(self):\n        first, second = self.items\n        first.read()\n";
    assert_eq!(readers(body), ["Owner/loop", "Owner/unpack"]);
}

#[test]
fn test_python_comprehension_iterables_read_the_enclosing_name() {
    assert_eq!(
        readers("def use(value: list[Item]):\n    return [value.read() for value in value]\n"),
        ["use"]
    );
    assert_eq!(
        readers(
            "def use(pairs: list[Item], groups: list[list[Other]]):\n    return [value.read() for value in pairs for pairs in groups]\n"
        ),
        ["use"]
    );
    for body in [
        "def use(pairs: list[Other], groups: list[list[Item]]):\n    return [value.read() for value in pairs for pairs in groups]\n",
        "def use(pairs: list[Other], groups: list[tuple[Item, Item]]):\n    return [value.read() for value in pairs for pairs, *rest in groups]\n",
        "def use(groups: list[list[Item]]):\n    return [group.read() for group in groups for group in group]\n",
        "def use(groups: list[Other], value: list[Item]):\n    return [value.read() for group in groups for value in value]\n",
    ] {
        assert_eq!(readers(body), Vec::<String>::new(), "{body}");
    }
}

/// An index gives one element of a sequence or a tuple, and the value of a mapping. A slice
/// gives another container, and a set has no index.
#[test]
fn test_python_elements_taken_by_index_have_the_declared_class() {
    for (annotation, value) in [
        ("list[Item]", "values[0]"),
        ("Sequence[Item]", "values[-1]"),
        ("t.Optional[List[Item]]", "values[count + 1]"),
        ("list[list[Item]]", "values[0][1]"),
        ("tuple[Other, Item]", "values[1]"),
        ("tuple[Item, ...]", "values[-1]"),
        ("dict[str, Item]", "values['a']"),
        ("dict[Other, Item]", "values[count]"),
        ("dict[str, Item]", "values.get('a')"),
        ("dict[str, list[Item]]", "values.get(count)[0]"),
        ("t.Mapping[str, Item]", "(values.get(count))"),
    ] {
        for body in [
            format!("{value}.read()"),
            format!("one = {value}\n    one.read()"),
        ] {
            let observed = readers(&format!(
                "def use(values: {annotation}, count):\n    {body}\n"
            ));
            assert_eq!(observed, ["use"], "{annotation}: {body}");
        }
    }
    for (annotation, value) in [
        ("list[Item]", "values[1:]"),
        ("list[Item]", "values[count]"),
        ("list[list[Item]]", "values[0]"),
        ("set[Item]", "values[0]"),
        ("t.Iterable[Item]", "values[0]"),
        ("tuple[Item, Other]", "values[1]"),
        ("tuple[Item, Other]", "values[-1]"),
        ("tuple[Item, Item]", "values[2]"),
        ("tuple[int, *tuple[str, ...], Item]", "values[2]"),
        ("dict[Item, Other]", "values[count]"),
        ("dict[str, Item]", "values.get('a', count)"),
        ("dict[str, Item]", "values.get(*count)"),
        ("dict[str, Item]", "values.pop('a')"),
        ("Item", "values[0]"),
    ] {
        let observed = readers(&format!(
            "def use(values: {annotation}, count):\n    one = {value}\n    one.read()\n"
        ));
        assert_eq!(observed, Vec::<String>::new(), "{annotation}: {value}");
    }
}

#[test]
fn test_python_elements_taken_by_index_are_iterated_and_unpacked() {
    for body in [
        "for one in groups[0]:\n        one.read()",
        "for one in named.get('a'):\n        one.read()",
        "found = named.get('a')\n    for one in found:\n        one.read()",
        "one, two = groups[0]\n    one.read()",
        "entries = named.items()\n    for key, ones in entries:\n        ones[0].read()",
    ] {
        let observed = readers(&format!(
            "def use(groups: list[list[Item]], named: dict[str, list[Item]]):\n    {body}\n"
        ));
        assert_eq!(observed, ["use"], "{body}");
    }
}

/// `enumerate` puts a number before each element, and `zip` one element of each argument
/// beside the others.
#[test]
fn test_python_loops_over_enumerate_and_zip_have_the_element_classes() {
    for (names, iterable) in [
        ("index, value", "enumerate(items)"),
        ("index, value", "enumerate(items, start=1)"),
        ("index, value", "enumerate(named.values())"),
        ("value, other", "zip(items, others)"),
        ("other, value", "zip(others, items, strict=True)"),
        ("one, two, value", "zip(count, others, items)"),
    ] {
        for body in [
            format!("for {names} in {iterable}:\n        value.read()"),
            format!("pairs = {iterable}\n    for {names} in pairs: value.read()"),
            format!("return [value.read() for {names} in {iterable}]"),
        ] {
            let observed = readers(&format!(
                "def use(items: list[Item], others: set[Other], named: dict[str, Item], count):\n    {body}\n"
            ));
            assert_eq!(observed, ["use"], "{body}");
        }
    }
    for (names, iterable) in [
        ("value, index", "enumerate(items)"),
        ("value", "enumerate(items)"),
        ("index, value", "enumerate(*items)"),
        ("value, other", "zip(others, items)"),
        ("value, other", "zip(items)"),
        ("value, other", "zip(items, *others)"),
        ("other, value", "pair(others, items)"),
    ] {
        let observed = readers(&format!(
            "def use(items: list[Item], others: list[Other]):\n    for {names} in {iterable}:\n        value.read()\n"
        ));
        assert_eq!(observed, Vec::<String>::new(), "{names} in {iterable}");
    }
    let shadowed = "def zip(*all): ...\ndef use(items: list[Item]):\n    for value, other in zip(items, items):\n        value.read()\n";
    assert_eq!(readers(shadowed), Vec::<String>::new());
}

/// A method that returns a type parameter of its class gives the argument that the annotation
/// of its receiver writes in the place of that parameter.
#[test]
fn test_python_generic_classes_give_their_type_arguments() {
    const CLASSES: &str = "from typing import Generic, TypeVar\nT = TypeVar('T')\nU = TypeVar('U')\n\
        class Box(Generic[T]):\n    def get(self) -> T: ...\n    def all(self) -> list[T]: ...\n\
        class Pair(Other, t.Generic[T, U]):\n    def get(self) -> 'U': ...\n\
        class New[K, V: list[int]]:\n    def get(self) -> V: ...\n    \
        def own[V](self, made: V) -> V: ...\n\
        class Late(Box[Other], Generic[U]): ...\n\
        class Many[*T, U]:\n    def get(self) -> U: ...\n\
        class Based(Box[T]):\n    def find(self) -> T: ...\n\
        class Holder:\n    box: Box[Item]\n";
    for (annotation, value) in [
        ("Box[Item]", "box.get()"),
        ("t.Optional[Box['Item']]", "box.get()"),
        ("Pair[Other, Item]", "box.get()"),
        ("New[list[Other], Item]", "box.get()"),
        ("Holder", "box.box.get()"),
        ("list[Box[Item]]", "box[0].get()"),
    ] {
        for body in [
            format!("{value}.read()"),
            format!("one = {value}\n    one.read()"),
        ] {
            let observed = readers(&format!(
                "{CLASSES}def use(box: {annotation}):\n    {body}\n"
            ));
            assert_eq!(observed, ["use"], "{annotation}: {body}");
        }
    }
    for (annotation, value) in [
        ("Box", "box.get()"),
        ("Box[Other]", "box.get()"),
        ("Box[Item]", "box.all()"),
        ("Pair[Item, Other]", "box.get()"),
        ("Pair[Item]", "box.get()"),
        ("New[Other, Item]", "box.own(1)"),
        ("Late[Item]", "box.get()"),
        ("Many[Item, Item]", "box.get()"),
        ("Based[Item]", "box.find()"),
    ] {
        let observed = readers(&format!(
            "{CLASSES}def use(box: {annotation}):\n    {value}.read()\n"
        ));
        assert_eq!(observed, Vec::<String>::new(), "{annotation}: {value}");
    }
}

/// Each established integer form can index a sequence, directly and through an alias (#2073).
#[test]
fn test_python_integer_indexes_keep_the_element_class() {
    for (parameters, before, index) in [
        ("", "index = 0\n    ", "index"),
        (", count: int", "index = count + 1\n    ", "index"),
        (", index: int", "", "index"),
        (", int, index: int", "", "index"),
        ("", "index: int\n    ", "index"),
        (", holder: Holder", "", "holder.index"),
        ("", "for index in range(len(values)):\n        ", "index"),
        (
            "",
            "for index, value in enumerate(values):\n        ",
            "index",
        ),
        ("", "", "len(values)"),
        ("", "index = len(values)\n    ", "index"),
        ("", "index = 0\n    index = 1\n    ", "index"),
    ] {
        let in_loop = before.starts_with("for ");
        let indent = if in_loop { "        " } else { "    " };
        for (alias, index) in [
            (String::new(), index),
            (format!("other = {index}\n{indent}"), "other"),
        ] {
            let body = format!(
                "class Holder:\n    index: int\ndef use(values: list[Item]{parameters}):\n    \
                 {before}{alias}values[{index}].read()\n"
            );
            assert_eq!(readers(&body), ["use"], "{body}");
        }
    }
}

/// Imported builtin annotations and calls have the same meaning as their unbound names.
#[test]
fn test_python_integer_indexes_accept_imported_builtins() {
    for body in [
        "import builtins\ndef use(values: list[Item], index: builtins.int):\n    values[index].read()\n",
        "from builtins import int as Count\ndef use(values: list[Item], index: Count):\n    values[index].read()\n",
        "from builtins import len as size\ndef use(values: list[Item]):\n    index = size(values)\n    values[index].read()\n",
        "from builtins import enumerate as pairs\ndef use(values: list[Item]):\n    for index, value in pairs(values):\n        values[index].read()\n",
        "def shadow(int, len, range, enumerate): pass\ndef use(values: list[Item], index: int):\n    values[index].read()\n",
        "def shadow(int, len, range, enumerate): pass\ndef use(values: list[Item]):\n    for index, value in enumerate(values):\n        values[index].read()\n",
    ] {
        assert_eq!(readers(body), ["use"], "{body}");
    }
}

/// A star import behind an integer can replace it, here and for a module that imports it.
#[test]
fn test_python_integer_indexes_refuse_a_later_star_import() {
    for (star, expected) in [("", true), ("from other import *\n", false)] {
        for (other, is_replaced) in [("INDEX = slice(1)\n", true), ("OTHER = 1\n", false)] {
            let main = format!(
                "class Item:\n    def read(self): pass\nINDEX = 0\n{star}\
                 def use(values: list[Item]):\n    values[INDEX].read()\n"
            );
            let user = "from main import INDEX, Item\n\
                        def use(values: list[Item]):\n    values[INDEX].read()\n";
            let files = [
                ("main.py", main.as_str()),
                ("user.py", user),
                ("other.py", other),
            ];
            let result = resolution("python", &files, &[]);
            for (path, text) in [("main.py", main.as_str()), ("user.py", user)] {
                let is_read = calls(&result, path)
                    .any(|edge| source_of(edge, text) == "values[INDEX].read()");
                assert_eq!(is_read, expected || !is_replaced, "{path}: {star}{other}");
            }
        }
    }
}

/// A slice, unknown value or conflicting binding cannot establish an integer index.
#[test]
fn test_python_integer_indexes_refuse_slices_and_conflicting_bindings() {
    for (parameters, before, index) in [
        (", index", "", "index"),
        (", index: slice", "", "index"),
        ("", "index = slice(1)\n    ", "index"),
        ("", "index = 0\n    index = slice(1)\n    ", "index"),
        ("", "index = slice(1)\n    index = 0\n    ", "index"),
        ("", "first = slice(1)\n    index = first\n    ", "index"),
        (
            ", flag",
            "if flag:\n        index = 0\n    else:\n        index = slice(1)\n    ",
            "index",
        ),
        (", len", "index = len(values)\n    ", "index"),
        (", range", "for index in range(3):\n        ", "index"),
        (
            ", enumerate",
            "for index, value in enumerate(values):\n        ",
            "index",
        ),
        ("", "first = second\n    second = first\n    ", "first"),
    ] {
        let body = format!(
            "def use(values: list[Item]{parameters}):\n    {before}values[{index}].read()\n"
        );
        assert_eq!(readers(&body), Vec::<String>::new(), "{body}");
    }
    let body =
        "class int: pass\ndef use(values: list[Item], index: int):\n    values[index].read()\n";
    assert_eq!(readers(body), Vec::<String>::new());
}

/// A container's `copy` must not become the element's own method through a slice name.
#[test]
fn test_python_named_slice_does_not_call_the_element_copy() {
    for (assigned, expected) in [
        ("index = 0", vec!["rift://symbol/python/main#Element/copy"]),
        ("index = slice(1)", vec![]),
        ("index = 0\n    index = slice(1)", vec![]),
    ] {
        let source = format!(
            "class Element:\n    def copy(self): pass\n\
             def use(values: list[Element]):\n    {assigned}\n    values[index].copy()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let observed = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source) == "values[index].copy()")
            .map(target)
            .collect::<Vec<_>>();
        assert_eq!(observed, expected, "{assigned}");
    }
}

/// Import chains can end in a missing module, even behind a local re-export.
#[test]
fn test_python_integer_indexes_stop_at_unresolved_imports() {
    let source = "from missing import index\nclass Element:\n    def copy(self): pass\n\
                  def use(values: list[Element]):\n    values[index].copy()\n";
    let user = "from main import index, Element\n\
                def use(values: list[Element]):\n    values[index].copy()\n";
    let result = resolution("python", &[("main.py", source), ("user.py", user)], &[]);
    for (path, text) in [("main.py", source), ("user.py", user)] {
        assert!(!calls(&result, path).any(|edge| source_of(edge, text) == "values[index].copy()"));
    }
}

/// Redirected writes leave both local and imported integer names uncertain.
#[test]
fn test_python_integer_indexes_refuse_global_and_nonlocal_writes() {
    for module in [
        "index = 0\ndef change():\n    global index\n    index = slice(1)\n",
        "index = 0\nindex = 1\n",
    ] {
        let source = format!(
            "class Element:\n    def copy(self): pass\n{module}\
            def use(values: list[Element]):\n    values[index].copy()\n"
        );
        let imported = "from main import index, Element\ndef use(values: list[Element]):\n    values[index].copy()\n";
        let result = resolution(
            "python",
            &[("main.py", &source), ("other.py", imported)],
            &[],
        );
        for (path, text) in [("main.py", source.as_str()), ("other.py", imported)] {
            assert!(
                !calls(&result, path).any(|edge| source_of(edge, text) == "values[index].copy()"),
                "{module}, {path}"
            );
        }
    }
    let body = "def outer(values: list[Item]):\n    index = 0\n    \
        def change():\n        nonlocal index\n        index = slice(1)\n    \
        values[index].read()\n";
    assert!(readers(body).is_empty());
}

/// Integer operands are required even when arithmetic can return a slice.
#[test]
fn test_python_named_arithmetic_requires_integer_operands() {
    for (expression, parameters, expected) in [
        ("S() + 1", "", false),
        ("value + 1", ", value", false),
        ("value + 1", ", value: int", true),
        ("~value", ", value: int", true),
        ("1 / 2", "", false),
        ("2 ** -1", "", false),
        ("2 ** 3", "", true),
    ] {
        let body = format!(
            "class S:\n    def __add__(self, value): return slice(1)\n\
            def use(values: list[Item]{parameters}):\n    index = {expression}\n    values[index].read()\n"
        );
        assert_eq!(!readers(&body).is_empty(), expected, "{expression}");
    }
}
