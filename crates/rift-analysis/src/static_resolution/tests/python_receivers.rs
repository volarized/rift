//! Python receivers whose class static resolution proves through joins, guards, slots,
//! rebinding, mapping views and properties.

use std::fmt::Write as _;

use super::{calls, resolution, source_of, target};

const HEADER: &str = "from functools import cached_property\nfrom typing import Optional\nclass Item:\n    def read(self) -> int: return 1\n";

/// The callers of each `.read()` call that resolves to `Item.read`.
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
            from.as_str()
                .strip_prefix("rift://symbol/python/main#")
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
        let resolved = resolution("python", &[("main.py", &source)], &[]);
        calls(&resolved, "main.py")
            .filter(|edge| source_of(edge, &source) == "Child().read()")
            .map(|edge| target(edge).to_owned())
            .collect::<Vec<_>>()
    };
    let base = "rift://symbol/python/main#Base/read";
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
    let result = resolution("python", &[("main.py", &source)], &[]);
    let targets = calls(&result, "main.py")
        .filter(|edge| source_of(edge, &source) == "maker.read(Item())")
        .map(|edge| target(edge).to_owned())
        .collect::<Vec<_>>();
    assert_eq!(targets, ["rift://symbol/python/main#Item/read"]);
}

#[test]
fn test_python_results_have_the_class_of_the_returned_value() {
    let observed = readers(
        "def make():\n    item = Item()\n    return (\n        # The object above.\n        item\n    )\ndef around():\n    def inner():\n        yield 1\n        return 1\n    other = lambda: (yield 1)\n    return Item()\ndef next_one():\n    return make()\ndef direct():\n    make().read()\ndef held():\n    value = around()\n    value.read()\ndef through():\n    next_one().read()\n",
    );
    assert_eq!(observed, ["direct", "held", "through"]);
}

#[test]
fn test_python_results_without_one_class_give_no_receiver() {
    for body in [
        "class Other:\n    pass\ndef make(flag):\n    if flag:\n        return Other()\n    return Item()\n",
        "def make(flag):\n    if flag:\n        return flag\n    return Item()\n",
        "def make(flag):\n    return Item() if flag else 1\n",
        "def make():\n    return Item\n",
        "def make():\n    yield 1\n    return Item()\n",
        "def make():\n    print((yield))\n    return Item()\n",
        "async def make():\n    return Item()\n",
        "@wrap\ndef make():\n    return Item()\n",
        "def make(flag):\n    if flag:\n        return make(None)\n    return Item()\n",
        "def make():\n    def inner():\n        return Item()\n    inner()\n",
        "def make():\n    def inner(value=(yield 1)):\n        pass\n    return Item()\n",
        "def make():\n    inner = lambda value=(yield 1): value\n    return Item()\n",
        "def make():\n    class Inner(wrap((yield 1))):\n        pass\n    return Item()\n",
        "def make():\n    @wrap((yield 1))\n    def inner():\n        pass\n    return Item()\n",
    ] {
        let observed = readers(&format!("{body}def use():\n    make().read()\n"));
        assert_eq!(observed, Vec::<String>::new(), "{body}");
    }
}

/// The call of an `async` function gives a coroutine, which has no member of the class that
/// `await` gives.
#[test]
fn test_python_coroutines_have_no_member_of_their_result() {
    for body in [
        "async def make() -> Item: ...\ndef use():\n    make().read()\n",
        "async def make() -> Item: ...\nasync def use():\n    made = make()\n    made.read()\n",
        "async def make() -> list[Item]: ...\ndef use():\n    for one in make(): one.read()\n",
        "class Shop:\n    async def make(self) -> Item: ...\ndef use(shop: Shop):\n    shop.make().read()\n",
        "class Shop:\n    @staticmethod\n    async def make() -> Item: ...\ndef use():\n    Shop.make().read()\n",
        "class Shop:\n    @property\n    async def made(self) -> Item: ...\ndef use(shop: Shop):\n    shop.made.read()\n",
        "async def make() -> Item:\n    async def inner():\n        yield 1\ndef use():\n    make().read()\n",
    ] {
        assert_eq!(readers(body), Vec::<String>::new(), "{body}");
    }
    for body in [
        "@blocking\nasync def make() -> Item: ...\ndef use():\n    make().read()\n",
        "import typing\nasync def make() -> typing.Iterator[Item]:\n    yield Item()\nasync def use():\n    async for one in make(): one.read()\n",
    ] {
        assert_eq!(readers(body), ["use"], "{body}");
    }
}

/// `await` gives what the `async` function returns, and nothing for any other call.
#[test]
fn test_python_awaited_calls_have_the_class_of_the_result() {
    const MAKERS: &str = "async def make() -> Item: ...\nasync def rows() -> list[Item]: ...\n\
                          async def pair() -> tuple[Item, int]: ...\ndef plain() -> Item: ...\n\
                          class Shop:\n    async def make(self) -> Item: ...\n\
                          async def use(shop: Shop):\n";
    for body in [
        "    made = await make()\n    made.read()\n",
        "    made = (await make())\n    made.read()\n",
        "    made = await (make())\n    made.read()\n",
        "    (await make()).read()\n",
        "    ((await make())).read()\n",
        "    made = await shop.make()\n    made.read()\n",
        "    for row in await rows(): row.read()\n",
        "    made = await rows()\n    for row in made: row.read()\n",
        "    one, count = await pair()\n    one.read()\n",
    ] {
        assert_eq!(readers(&format!("{MAKERS}{body}")), ["use"], "{body}");
    }
    let attribute = "async def make() -> Item: ...\nclass Own:\n    async def fill(self):\n        \
                     self.made = await make()\n    def use(self):\n        self.made.read()\n";
    assert_eq!(readers(attribute), ["Own/use"]);
    for body in [
        "    made = await plain()\n    made.read()\n",
        "    (await plain()).read()\n",
        "    made = await rows()\n    made.read()\n",
        "    made = await make\n    made.read()\n",
        "    made = make()\n    made.read()\n",
        "    made = await make() or plain\n    made.read()\n",
    ] {
        let observed = readers(&format!("{MAKERS}{body}"));
        assert_eq!(observed, Vec::<String>::new(), "{body}");
    }
}

/// A display gives each target the value written at its place, and `:=` gives its value to the
/// name and to the expression around it.
#[test]
fn test_python_names_bound_beside_others_have_the_class_of_their_value() {
    const CLASSES: &str = "class Other:\n    def read(self): ...\ndef make() -> Item: ...\n";
    for body in [
        "made, count = Item(), 1\n    made.read()",
        "(count, made) = (1, Item())\n    made.read()",
        "[made, count] = [Item(), 1]\n    made.read()",
        "made, count = make(), 1\n    made.read()",
        "first = Item()\n    made, count = first, 1\n    made.read()",
        "if (made := Item()):\n        made.read()",
        "if flag and (made := make()):\n        made.read()",
        "while (made := make()):\n        made.read()",
        "(made := Item()).read()",
        "made = (other := Item())\n    made.read()",
        "print(made := Item())\n    made.read()",
    ] {
        let observed = readers(&format!("{CLASSES}def use(flag):\n    {body}\n"));
        assert_eq!(observed, ["use"], "{body}");
    }
    for body in [
        "made, count = 1, Item()\n    made.read()",
        "made, count = Item(), 1, 2\n    made.read()",
        "made, count = *flag, Item()\n    count.read()",
        "made, *rest = Item(), 1\n    made.read()",
        "one, two = Item(), Other()\n    one, two = two, one\n    one.read()",
        "if flag:\n        made, count = Item(), 1\n    else:\n        made = Other()\n    made.read()",
        "made = Item()\n    if (made := flag): pass\n    made.read()",
        "made.read()\n    made, count = Item(), 1",
        "print(made.read(), made := Item())",
    ] {
        let observed = readers(&format!("{CLASSES}def use(flag):\n    {body}\n"));
        assert_eq!(observed, Vec::<String>::new(), "{body}");
    }
    let module = "made, count = Item(), 1\ndef use():\n    made.read()\n";
    assert_eq!(readers(module), ["use"]);
}

/// A conditional expression has a class when both sides have it. `None` has no member, so a
/// side that is `None` leaves the other one.
#[test]
fn test_python_conditional_values_have_the_class_of_both_sides() {
    const CLASSES: &str = "class Other:\n    def read(self): ...\nclass Late(Item): ...\n\
                           def make() -> Item: ...\nmade = Item()\n";
    for value in [
        "Item() if flag else Item()",
        "Item() if flag else make()",
        "made if flag else Item()",
        "Item() if flag else None",
        "None if flag else (make())",
        "Item() if flag else make() if made else None",
        "flag if isinstance(flag, Item) else None",
    ] {
        for body in [
            format!("one = {value}\n    one.read()"),
            format!("({value}).read()"),
        ] {
            let observed = readers(&format!("{CLASSES}def use(flag):\n    {body}\n"));
            assert_eq!(observed, ["use"], "{body}");
        }
    }
    for value in [
        "Item() if flag else Other()",
        "Item() if flag else Late()",
        "Item() if flag else flag",
        "Item() if flag else 1",
        "None if flag else None",
        "flag if Item() else flag",
        "Item if flag else Item",
    ] {
        let observed = readers(&format!(
            "{CLASSES}def use(flag):\n    one = {value}\n    one.read()\n"
        ));
        assert_eq!(observed, Vec::<String>::new(), "{value}");
    }
}

/// `with` gives its name what the context gives when it is entered, which can be another
/// object than the context.
#[test]
fn test_python_with_gives_a_name_what_entering_returns() {
    const CONTEXTS: &str = "import contextlib\nfrom contextlib import contextmanager\n\
                            from typing import Generator, Iterator\n\
                            def tagged(function): return function\n\
                            class Opens:\n    def __enter__(self) -> Item: ...\n\
                            class Gives:\n    def __enter__(self): return self\n\
                            class Both(Item, Gives): ...\n\
                            class Late:\n    async def __aenter__(self) -> Item: ...\n\
                            class Unread(Item):\n    def __enter__(self) -> int: ...\n\
                            @contextmanager\ndef managed() -> Iterator[Item]: ...\n\
                            @contextlib.contextmanager\ndef made() -> Generator[Item, None, None]: ...\n\
                            @tagged\ndef other() -> Iterator[Item]: ...\n";
    for body in [
        "with Opens() as one: one.read()",
        "with Opens() as one:\n        pass\n    one.read()",
        "with open(flag) as other, Opens() as one: one.read()",
        "opened = Opens()\n    with opened as one: one.read()",
        "with (Opens() if flag else None) as one: one.read()",
        "with Both() as one: one.read()",
        "with managed() as one: one.read()",
        "with made() as one: one.read()",
        "async with Late() as one: one.read()",
    ] {
        let observed = readers(&format!("{CONTEXTS}async def use(flag):\n    {body}\n"));
        assert_eq!(observed, ["use"], "{body}");
    }
    for body in [
        "with Item() as one: one.read()",
        "with Unread() as one: one.read()",
        "with Gives() as one: one.read()",
        "with Late() as one: one.read()",
        "async with Opens() as one: one.read()",
        "with Opens() as (one, two): one.read()",
        "with other() as one: one.read()",
        "async with managed() as one: one.read()",
        "with flag as one: one.read()",
        "with Opens() as one:\n        one = flag\n        one.read()",
    ] {
        let observed = readers(&format!("{CONTEXTS}async def use(flag):\n    {body}\n"));
        assert_eq!(observed, Vec::<String>::new(), "{body}");
    }
}

#[test]
fn test_python_results_have_the_class_every_return_agrees_on() {
    let observed = readers(
        "def branches(flag):\n    if flag:\n        return Item()\n    elif flag is None:\n        return None\n    item = Item()\n    return item\ndef use():\n    branches(True).read()\n",
    );
    assert_eq!(observed, ["use"]);
}

/// A value that no caller gets does not count, and neither does a function whose statements
/// do not tell which value that is.
#[test]
fn test_python_results_count_the_returns_that_end_the_function() {
    let result = |body: &str| {
        let body = body.replace('\n', "\n    ");
        let source = format!("def make(flag):\n    {body}\ndef use():\n    make(1).read()\n");
        readers(&source).len()
    };
    for body in [
        "try:\n    return Item()\nfinally:\n    return",
        "try:\n    return Item()\nfinally:\n    return None",
        "for one in flag:\n    try:\n        return Item()\n    finally:\n        break",
        "while flag:\n    try:\n        return Item()\n    finally:\n        continue",
        "return None\nreturn Item()",
        "raise flag\nreturn Item()",
        "if flag:\n    return None\nelse:\n    return None\nreturn Item()",
        "if flag:\n    return None\nelif flag is 2:\n    raise flag\nelse:\n    return\nreturn Item()",
        "try:\n    return None\nexcept flag:\n    raise\nreturn Item()",
        "try:\n    return None\nexcept flag:\n    pass\nelse:\n    return Item()",
        "while True:\n    flag()\nreturn Item()",
        "for one in flag:\n    continue\n    return Item()",
        "match flag:\n    case 1:\n        return None\n    case _:\n        return None\nreturn Item()",
        "for one in flag:\n    flag()\nelse:\n    return None\nreturn Item()",
        "if False:\n    return Item()",
        "with flag:\n    return None\nreturn Item()",
        "try:\n    return Item()\nfinally:\n    raise flag",
        "try:\n    return Item()\nfinally:\n    while True:\n        flag()",
        "try:\n    return Item()\nfinally:\n    if flag:\n        raise flag\n    else:\n        raise",
        "while True:\n    return None\n    break\nreturn Item()",
        "for one in flag:\n    return None\n    break\nelse:\n    return None\nreturn Item()",
        "while True:\n    if flag:\n        return None\n    else:\n        raise flag\n    break\nreturn Item()",
        "while True:\n    for one in flag:\n        break\nreturn Item()",
        "while True:\n    while True:\n        flag()\n    else:\n        break\nreturn Item()",
        "while True:\n    return None\nelse:\n    return Item()",
        "while 1:\n    if flag:\n        break\nelse:\n    return Item()",
        "if not True:\n    return Item()",
        "if 0.0:\n    return Item()",
        "if []:\n    return Item()",
        "if flag and False:\n    return Item()",
        "match flag:\n    case 1 if False:\n        return Item()",
        "match flag:\n    case 1 if False:\n        flag()\n    case _:\n        return None\nreturn Item()",
    ] {
        assert_eq!(result(body), 0, "{body}");
    }
    for body in [
        "try:\n    return Item()\nfinally:\n    flag()",
        "try:\n    return Item()\nfinally:\n    for one in flag:\n        break",
        "try:\n    return Item()\nexcept flag:\n    return None",
        "return Item()\nreturn 1",
        "if flag:\n    return None\nreturn Item()",
        "if flag:\n    return Item()\nelse:\n    return None",
        "while True:\n    if flag:\n        break\nreturn Item()",
        "while 1:\n    if flag:\n        return Item()",
        "for one in flag:\n    if one:\n        return Item()\nreturn None",
        "match flag:\n    case 1:\n        return Item()\nreturn Item()",
        "for one in flag:\n    if one:\n        break\nelse:\n    raise flag\nreturn Item()",
        "with flag:\n    return Item()",
        "try:\n    return Item()\nfinally:\n    if flag:\n        raise flag",
        "while True:\n    if flag:\n        return None\n    break\nreturn Item()",
        "while True:\n    for one in flag:\n        pass\n    else:\n        break\nreturn Item()",
        "while True:\n    try:\n        flag()\n    except flag:\n        break\nreturn Item()",
        "for one in flag:\n    if one:\n        return None\n    break\nelse:\n    return None\nreturn Item()",
        "if not flag:\n    return Item()",
        "if flag == 1:\n    return Item()",
        "match flag:\n    case 1 if flag:\n        return Item()",
    ] {
        assert_eq!(result(body), 1, "{body}");
    }
}

#[test]
fn test_python_methods_give_the_class_of_the_returned_value() {
    let observed = readers(
        "class Maker:\n    part: Item\n    def new(self):\n        return Item()\n    def held(self):\n        return self.part\n    def again(self):\n        made = Maker()\n        return made\ndef method(maker: Maker):\n    maker.new().read()\ndef field(maker: Maker):\n    maker.held().read()\ndef chained():\n    other = Maker().again()\n    other.again().new().read()\n",
    );
    assert_eq!(observed, ["method", "field", "chained"]);
}

/// The class a method is called on decides what its receiver is, and which method answers
/// where the receiver is asked in turn.
#[test]
fn test_python_methods_give_what_they_give_for_the_class_they_are_called_on() {
    const CLASSES: &str = "    def new(self):\n        return Base()\n    \
                           def read(self) -> int: return 1\n\
                           class Child(Base):\n    def new(self):\n        return Child()\n    \
                           def read(self) -> int: return 2\n    \
                           def above(self):\n        return super().make()\n\
                           class Plain(Base):\n    pass\n";
    let read = |value: &str, called: &str| {
        let source = format!(
            "class Base:\n    def make(self):\n        {value}\n{CLASSES}\
             def use(child: Child, plain: Plain, base: Base):\n    {called}.read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let site = format!("{called}.read()");
        calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source) == site)
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>()
    };
    for value in [
        "return self",
        "other = self\n        return other",
        "return self.new()",
        "made = self.new()\n        return made",
        "def inner():\n            return self.new()\n        return inner()",
    ] {
        for (called, expected) in [
            ("child.make()", "Child/read"),
            ("Child().make().make()", "Child/read"),
            ("child.above()", "Child/read"),
            ("plain.make()", "Base/read"),
            ("base.make()", "Base/read"),
        ] {
            assert_eq!(read(value, called), [expected], "{value}, {called}");
        }
        // The call does not tell the class of its receiver.
        assert!(read(value, "Base.make(child)").is_empty(), "{value}");
    }
    for value in ["return Base()", "made = Base()\n        return made"] {
        for called in ["child.make()", "base.make().make()", "Base.make(child)"] {
            assert_eq!(read(value, called), ["Base/read"], "{value}, {called}");
        }
    }
}

/// `super()` searches behind its class in the order of the class of the object, where a class
/// beside it can come before the base of both.
#[test]
fn test_python_super_gives_what_the_order_of_the_called_class_finds() {
    let source = "class One:\n    def read(self): pass\nclass Two:\n    def read(self): pass\n\
                  class Root:\n    def new(self): return One()\n\
                  class Left(Root):\n    def make(self): return super().new()\n\
                  class Right(Root):\n    def new(self): return Two()\n\
                  class Child(Left, Right):\n    pass\n\
                  def use():\n    Child().make().read()\n    Left().make().read()\n    \
                  Left.make(Child()).read()\n";
    let result = resolution("python", &[("main.py", source)], &[]);
    let read = |called: &str| {
        let site = format!("{called}.read()");
        calls(&result, "main.py")
            .filter(|edge| source_of(edge, source) == site)
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>()
    };
    assert_eq!(read("Child().make()"), ["Two/read"]);
    assert_eq!(read("Left().make()"), ["One/read"]);
    // The call does not tell the class of its receiver.
    assert!(read("Left.make(Child())").is_empty());
}

/// The one target of `{called}.read()` behind the statements `before` in a function that
/// takes an instance of each class. `Child` replaces the method `make` of `Base`.
fn made_reader(base: &str, before: &str, called: &str) -> Vec<String> {
    let source = format!(
        "class One:\n    def read(self) -> int: return 1\n\
         class Two:\n    def read(self) -> int: return 2\n\
         class Base:\n    {base}\n\
         class Child(Base):\n    def make(self):\n        return Two()\n\
         class Plain(Base):\n    pass\n\
         def use(child: Child, plain: Plain, base: Base):\n    {before}{called}.read()\n"
    );
    let result = resolution("python", &[("main.py", &source)], &[]);
    let site = format!("{called}.read()");
    calls(&result, "main.py")
        .filter(|edge| source_of(edge, &source) == site)
        .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
        .collect()
}

/// The class an attribute is read from decides which method supplies its value and return
/// annotation.
#[test]
fn test_python_attributes_hold_what_the_class_they_are_read_from_makes() {
    for init in [
        "self.part = self.make()",
        "made = self.make()\n        self.part = made",
        "self.other = self.make()\n        self.part = self.other",
        "self.part = self.make()\n        self.part = self.make()",
    ] {
        let base = |written: &str| {
            format!(
                "def __init__(self):\n        {init}\n    \
                 def make(self){written}:\n        return One()"
            )
        };
        for (called, expected) in [
            ("child.part", "Two/read"),
            ("plain.part", "One/read"),
            ("base.part", "One/read"),
        ] {
            let inferred = made_reader(&base(""), "", called);
            assert_eq!(inferred, [expected], "{init}, {called}");
            let written = made_reader(&base(" -> One"), "", called);
            assert_eq!(written, [expected], "{init}, {called}");
        }
        assert!(
            made_reader(&base(""), "", "Child.part").is_empty(),
            "{init}"
        );
    }
    let base = "def __init__(self):\n        pairs = []\n        \
                pairs.append((1, self.make()))\n        for pair in pairs:\n            \
                self.pair = pair\n    def make(self):\n        return One()";
    for (value, expected) in [("child", "Two/read"), ("base", "One/read")] {
        let before = format!("count, part = {value}.pair\n    ");
        assert_eq!(made_reader(base, &before, "part"), [expected], "{value}");
    }
}

/// An assignment of a value without a class leaves the one class an attribute holds.
#[test]
fn test_python_attributes_keep_their_class_beside_a_value_without_one() {
    for (method, expected) in [
        ("def close(self): return None", vec!["One/read"]),
        ("def close(self): return 1", vec!["One/read"]),
        ("def close(self) -> None: pass", vec!["One/read"]),
        ("def close(self): return Two()", vec![]),
    ] {
        let base = format!(
            "def __init__(self): self.part = self.make()\n    \
             def make(self): return One()\n    \
             def stop(self): self.part = self.close()\n    {method}"
        );
        assert_eq!(made_reader(&base, "", "base.part"), expected, "{method}");
    }
}

/// A number beside an instance leaves the one class an attribute holds.
#[test]
fn test_python_attributes_keep_their_class_beside_a_number() {
    for number in ["0", "-1", "1 + 2"] {
        let base = format!(
            "def __init__(self): self.part = One()\n    def stop(self): self.part = {number}"
        );
        assert_eq!(
            made_reader(&base, "", "base.part"),
            ["One/read"],
            "{number}"
        );
    }
}

/// A class below can give an instance where the method that is known gives none.
#[test]
fn test_python_checks_tell_the_class_of_a_value_without_one() {
    let base = "def find(self): return None";
    let before = "part = base.find()\n    if isinstance(part, One): ";
    assert_eq!(made_reader(base, before, "part"), ["One/read"]);
    assert!(made_reader(base, "part = base.find()\n    ", "part").is_empty());
}

/// Where the methods of the object give an attribute different classes, what the base states
/// still counts (#2075).
#[test]
fn test_python_attributes_of_several_classes_keep_the_written_type() {
    let base = "def __init__(self): self.part = self.make()\n    \
                def make(self) -> One: return One()\n    \
                def stop(self): self.part = self.close()\n    \
                def close(self): return One()";
    assert_eq!(made_reader(base, "", "child.part"), ["One/read"]);
    let single = base.replace("self.part = self.close()", "self.close()");
    assert_eq!(made_reader(&single, "", "child.part"), ["Two/read"]);
}

/// A method that gives no instance decides alone only where no other assignment of the
/// attribute can give one (#2075).
#[test]
fn test_python_attributes_with_another_instance_keep_the_written_type() {
    for result in ["(self): return None", "(self) -> None: pass"] {
        for (other, expected) in [
            ("One()", vec!["One/read"]),
            ("self.other()", vec!["One/read"]),
            ("self.held", vec!["One/read"]),
            ("self.none()", vec![]),
        ] {
            for (before, called) in [
                ("", "lazy.part"),
                ("part = lazy.part\n    ", "part"),
                ("", "lazy.again"),
            ] {
                let source = format!(
                    "class One:\n    def read(self) -> int: return 1\n\
                     class Base:\n    def __init__(self):\n        self.part = self.make()\n        \
                     self.held = One()\n        self.again = self.part\n    \
                     def make(self) -> One: return One()\n    \
                     def connect(self): self.part = {other}\n    \
                     def other(self): return One()\n    def none(self): return None\n\
                     class Lazy(Base):\n    def make{result}\n\
                     def use(lazy: Lazy):\n    {before}{called}.read()\n"
                );
                let result = resolution("python", &[("main.py", &source)], &[]);
                let site = format!("{called}.read()");
                let read = calls(&result, "main.py")
                    .filter(|edge| source_of(edge, &source) == site)
                    .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
                    .collect::<Vec<_>>();
                assert_eq!(read, expected, "{source}");
            }
        }
    }
}

/// The same holds for each attribute on the way to the method that gives no instance, and for
/// the elements an attribute holds.
#[test]
fn test_python_attributes_that_pass_a_value_on_keep_the_written_type() {
    const AGAIN: &str = "self.again = self.part\n    def connect(self): self.again = {}";
    const PAIRS: &str = "pairs = []\n        pairs.append((1, self.make()))\n        \
                         for pair in pairs: self.pair = pair\n    \
                         def connect(self):\n        pairs = []\n        \
                         pairs.append((1, {}))\n        for pair in pairs: self.pair = pair";
    const ITEMS: &str = "self.items = self.rows()\n    def connect(self): self.items = {}";
    for (held, other, before, called, expected) in [
        (AGAIN, "One()", "", "lazy.again", vec!["One/read"]),
        (
            AGAIN,
            "One()",
            "part = lazy.again\n    ",
            "part",
            vec!["One/read"],
        ),
        (AGAIN, "self.none()", "", "lazy.again", vec![]),
        (
            PAIRS,
            "One()",
            "count, part = lazy.pair\n    ",
            "part",
            vec!["One/read"],
        ),
        (
            ITEMS,
            "self.more()",
            "for item in lazy.items: ",
            "item",
            vec!["One/read"],
        ),
        (
            ITEMS,
            "self.none()",
            "for item in lazy.items: ",
            "item",
            vec![],
        ),
    ] {
        let held = held.replace("{}", other);
        let source = format!(
            "class One:\n    def read(self) -> int: return 1\n\
             class Base:\n    def __init__(self):\n        self.part = self.make()\n        \
             {held}\n    def make(self) -> One: return One()\n    \
             def rows(self) -> list[One]: return []\n    \
             def more(self) -> list[One]: return []\n    def none(self) -> None: pass\n\
             class Lazy(Base):\n    def make(self): return None\n    \
             def rows(self) -> None: pass\n\
             def use(lazy: Lazy):\n    {before}{called}.read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let site = format!("{called}.read()");
        let read = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source) == site)
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>();
        assert_eq!(read, expected, "{source}");
    }
}

/// Nothing tells a method of a class inside a method what the outer one is called on.
#[test]
fn test_python_classes_inside_a_method_do_not_know_its_receiver() {
    const RESULT: &str = "def part(inner):\n                return {}";
    const HELD: &str = "def __init__(inner):\n                inner.part = {}";
    for (inner, result, value, is_known) in [
        (RESULT, "Inner().part()", "self.make()", false),
        (HELD, "Inner().part", "self.make()", false),
        (RESULT, "Inner().part()", "One()", true),
        (HELD, "Inner().part", "One()", true),
    ] {
        let inner = inner.replace("{}", value);
        let base = format!(
            "def make(self):\n        return One()\n    def build(self):\n        \
             class Inner:\n            {inner}\n        return {result}"
        );
        for called in ["child.build()", "base.build()"] {
            let expected: &[&str] = if is_known { &["One/read"] } else { &[] };
            assert_eq!(made_reader(&base, "", called), expected, "{base}, {called}");
        }
    }
}

/// A name that an attribute is assigned to holds what the class of the instance makes, however
/// many attributes lead to it.
#[test]
fn test_python_names_hold_what_the_attribute_they_are_assigned_holds() {
    let mut chain = String::from("def __init__(self):\n        self.part_0 = self.make()\n");
    for link in 1..100 {
        let before = link - 1;
        writeln!(chain, "        self.part_{link} = self.part_{before}").expect("source");
    }
    for (written, child) in [("", "Two/read"), (" -> One", "Two/read")] {
        let base = format!("{chain}    def make(self){written}:\n        return One()");
        for (value, expected) in [("child", child), ("base", "One/read")] {
            let before = format!("part = {value}.part_99\n    ");
            assert_eq!(
                made_reader(&base, &before, "part"),
                [expected],
                "{written}, {value}"
            );
        }
    }
}

/// An inherited assignment calls the method found in the object's C3 order (#2075).
#[test]
fn test_python_inherited_attributes_use_the_object_order_for_written_results() {
    for annotation in ["", " -> One"] {
        let source = format!(
            "class One:\n    def read(self): pass\nclass Two:\n    def read(self): pass\n\
             class Root:\n    def make(self){annotation}: return One()\n\
             class Left(Root):\n    def __init__(self):\n        self.part = self.make()\n\
             class Right(Root):\n    def make(self) -> Two: return Two()\n\
             class Child(Left, Right):\n    def use(self): self.part.read()\n\
             def use():\n    Child().part.read()\n    Left().part.read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let observed = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source).ends_with(".part.read()"))
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>();
        assert_eq!(
            observed,
            ["Two/read", "Two/read", "One/read"],
            "{annotation}"
        );
    }
}

/// An annotation on the attribute itself still states its class.
#[test]
fn test_python_attribute_annotations_keep_their_declared_class() {
    let base = "part: One\n    def __init__(self):\n        self.part = self.make()\n    \
                def make(self) -> One: return One()";
    for called in ["child.part", "plain.part", "base.part"] {
        assert_eq!(made_reader(base, "", called), ["One/read"], "{called}");
    }
}

/// Unknown overrides retain the written base type; a known refusal does not (#2075).
#[test]
fn test_python_attribute_results_distinguish_unknown_from_no_class() {
    for (body, expected) in [
        ("return registry[0]()", vec!["One/read"]),
        ("return Two()", vec!["Two/read"]),
        (
            "if flag:\n            return One()\n        return Two()",
            vec!["One/read"],
        ),
        (
            "if flag:\n            return One()\n        return More()",
            vec!["One/read"],
        ),
        (
            "if flag:\n            return One()\n        return False",
            vec!["One/read"],
        ),
        (
            "if flag:\n            return self.none()\n        return Two()",
            vec!["One/read"],
        ),
        ("raise NotImplementedError", vec!["One/read"]),
        ("...", vec!["One/read"]),
        ("return self.none()", vec![]),
        ("value = flag + 1\n        return value", vec!["One/read"]),
        ("return None", vec![]),
        ("return 1", vec![]),
        ("pass", vec![]),
    ] {
        let base = "def __init__(self):\n        self.part = self.make()\n    \
                    def make(self) -> One: return One()";
        let source = format!(
            "class One:\n    def read(self): pass\nclass Two:\n    def read(self): pass\n\
             class More(One): pass\n\
             class Base:\n    {base}\n    def none(self): return None\n\
             class Child(Base):\n    def make(self):\n        {body}\n\
             def use():\n    Child().part.read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let observed = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source) == "Child().part.read()")
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>();
        assert_eq!(observed, expected, "{body}");
    }
}

/// A written builtin result has no class of the project. `object` tells nothing about the class,
/// so the type that the base states stays (#2075).
#[test]
fn test_python_written_builtin_results_stand_before_the_type_of_the_base() {
    for (result, expected) in [
        ("int", vec![]),
        ("None", vec![]),
        ("builtins.int", vec![]),
        ("Number", vec![]),
        ("object", vec!["One/read"]),
        ("builtins.object", vec!["One/read"]),
        ("Two", vec!["Two/read"]),
    ] {
        let source = format!(
            "import builtins\nfrom builtins import int as Number\n\
             class One:\n    def read(self): pass\nclass Two:\n    def read(self): pass\n\
             class Base:\n    def __init__(self): self.part = self.make()\n    \
             def make(self) -> One: return One()\nclass Child(Base):\n    \
             def make(self) -> {result}: return made()\ndef use(): Child().part.read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let observed = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source) == "Child().part.read()")
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>();
        assert_eq!(observed, expected, "{source}");
    }
}

/// A stored call follows the order of the object, and gives nothing where the call of the
/// method does not tell the object.
#[test]
fn test_python_stored_super_results_follow_the_receiver_order() {
    for (store, read) in [
        ("value = super().new()", "value"),
        ("self.value = super().new()", "self.value"),
        (
            "owner = self\n        self.value = super().new()",
            "owner.value",
        ),
    ] {
        let source = format!(
            "class One:\n    def read(self): pass\nclass Two:\n    def read(self): pass\n\
             class Root:\n    def new(self) -> One: return One()\n\
             class Left(Root):\n    def make(self):\n        {store}\n        return {read}\n\
             class Right(Root):\n    def new(self) -> Two: return Two()\n\
             class Child(Left, Right): pass\nclass Other(Left, Unknown): pass\n\
             def use():\n    Child().make().read()\n    Left().make().read()\n    \
             Left.make(Child()).read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        for (site, expected) in [
            ("Child().make().read()", vec!["Two/read"]),
            ("Left().make().read()", vec!["One/read"]),
            ("Left.make(Child()).read()", vec![]),
        ] {
            let observed = calls(&result, "main.py")
                .filter(|edge| source_of(edge, &source) == site)
                .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
                .collect::<Vec<_>>();
            assert_eq!(observed, expected, "{store}, {site}");
        }
    }
}

/// Returning self preserves the object, and the final method decides the edge.
#[test]
fn test_python_super_returning_self_reaches_the_final_method() {
    let source = "class Root:\n    def identity(self): return self\n    def read(self): pass\n\
                  class Left(Root):\n    def make(self):\n        value = super().identity()\n        return value\n\
                  class Plain(Left): pass\nclass Child(Left):\n    def read(self): pass\n\
                  def use():\n    Left().make().read()\n    Plain().make().read()\n    Child().make().read()\n";
    let result = resolution("python", &[("main.py", source)], &[]);
    let observed = calls(&result, "main.py")
        .filter(|edge| source_of(edge, source).ends_with(".make().read()"))
        .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
        .collect::<Vec<_>>();
    assert_eq!(observed, ["Root/read", "Root/read", "Child/read"]);
}

/// A stored super call also retains a written container type.
#[test]
fn test_python_stored_super_container_results_keep_their_type() {
    for (store, iterable) in [
        ("values = super().rows()", "values"),
        ("self.values = super().rows()", "self.values"),
    ] {
        let source = format!(
            "class One:\n    def read(self): pass\nclass Base:\n    \
            def rows(self) -> list[One]: return []\nclass Child(Base):\n    \
            def use(self):\n        {store}\n        for value in {iterable}:\n            value.read()\n"
        );
        let result = resolution("python", &[("main.py", &source)], &[]);
        let observed = calls(&result, "main.py")
            .filter(|edge| source_of(edge, &source) == "value.read()")
            .map(|edge| target(edge).replace("rift://symbol/python/main#", ""))
            .collect::<Vec<_>>();
        assert_eq!(observed, ["One/read"], "{store}");
    }
}
