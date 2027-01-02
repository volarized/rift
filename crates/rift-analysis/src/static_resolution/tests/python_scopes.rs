//! Python scopes: which binding of a name a position reads.

use super::{calls, resolution, target};

const NAMES: &str = "def h(): pass\ndef o(): pass\n";

/// The calls of one module as `caller -> callee`.
fn called(body: &str) -> Vec<String> {
    let source = format!("{NAMES}{body}");
    let result = resolution("python", &[("main.py", &source)], &[]);

    let name = |identity: &str| {
        let identity = rift_protocol::identity::SymbolAddress::parse(identity)
            .expect("canonical Python declaration");
        assert_eq!(identity.path().module(), ["main"]);
        identity.path().declarations().join("/")
    };
    calls(&result, "main.py")
        .map(|call| {
            let from = call.edge_from.as_ref().expect("caller");
            format!("{} -> {}", name(from.as_str()), name(target(call)))
        })
        .collect()
}

#[test]
fn test_python_targets_outside_assignments_bind_local_names() {
    for body in [
        "def f(x):\n    with x as h: h()\n",
        "def f(x):\n    with x as (h, [o, *rest]): h(); o()\n",
        "def f(x):\n    with (x as h, x as o): h(); o()\n",
        "async def f(x):\n    async with x as h: h()\n",
        "def f():\n    try: pass\n    except Exception as h: h()\n",
        "def f():\n    try: pass\n    except* (ValueError, TypeError) as h: h()\n",
        "def f(v):\n    match v:\n        case h: h()\n",
        "def f(v):\n    match v:\n        case [h, *o]: h(); o()\n",
        "def f(v):\n    match v:\n        case {'k': h, **o}: h(); o()\n",
        "def f(v):\n    match v:\n        case int() as h: h()\n",
        "def f(v):\n    match v:\n        case list(h, items=o): h(); o()\n",
        "def f(v):\n    match v:\n        case (1 | 2) as h | h: h()\n",
        "def f(*h: int, **o: int): h(); o()\n",
        "def f():\n    del h\n    h()\n",
        "def f():\n    del (h, [o])\n    h(); o()\n",
        "def f(x):\n    del h\n    h()\n    x.h = 1\n",
        "def f(x):\n    del h\n    h()\n    for x.h in (): pass\n",
        "def f():\n    type h = int\n    h()\n",
        "def f():\n    type h[T] = list[T]\n    h()\n",
    ] {
        assert_eq!(called(body), Vec::<String>::new(), "{body}");
    }
}

#[test]
fn test_python_names_beside_targets_read_the_module() {
    for (body, expected) in [
        (
            "def f(x):\n    with h() as x.o: o()\n",
            ["f -> h", "f -> o"],
        ),
        (
            "def f(x):\n    with h() as x[o()]: pass\n",
            ["f -> h", "f -> o"],
        ),
        (
            "def f(v):\n    match v:\n        case o.h: h(); o()\n",
            ["f -> h", "f -> o"],
        ),
        (
            "def f(v):\n    match v:\n        case h(o=1): h(); o()\n",
            ["f -> h", "f -> o"],
        ),
        (
            "def f(x):\n    del x.h, x[o]\n    h(); o()\n",
            ["f -> h", "f -> o"],
        ),
    ] {
        assert_eq!(called(body), expected, "{body}");
    }
}

#[test]
fn test_python_deleted_local_keeps_its_receiver() {
    let body = "class C:\n    def m(self): pass\ndef f():\n    value = C()\n    value.m()\n    del value\n";
    assert_eq!(called(body), ["f -> C", "f -> C/m"]);
}

#[test]
fn test_python_deleted_receivers_stop_at_the_deletion() {
    let classes = "class A:\n    def m(self): pass\nclass B:\n    def m(self): pass\n";
    for (body, expected) in [
        (
            "def f():\n    value = A()\n    value.m()\n    del value\n    value.m()\n",
            vec!["f -> A", "f -> A/m"],
        ),
        (
            "def f():\n    value = A()\n    del value\n    value = B()\n    value.m()\n",
            vec!["f -> A", "f -> B", "f -> B/m"],
        ),
        (
            "def f():\n    value = A()\n    del value\n    value: B\n    value.m()\n",
            vec!["f -> A"],
        ),
        (
            "def f():\n    value = A()\n    del value\n    value: B = B()\n    value.m()\n",
            vec!["f -> A", "f -> B", "f -> B/m"],
        ),
        (
            "def f():\n    value = A()\n    del value\n    if isinstance(value, B): value.m()\n",
            vec!["f -> A"],
        ),
        (
            "def f(flag):\n    value = A()\n    if flag:\n        del value\n        return value.m()\n    return value.m()\n",
            vec!["f -> A", "f -> A/m"],
        ),
        ("def f(value: A):\n    del value\n    value.m()\n", vec![]),
        (
            "def f():\n    value = A()\n    value.other = 1\n    del value.other\n    value.m()\n",
            vec!["f -> A", "f -> A/m"],
        ),
    ] {
        let source = format!("{classes}{body}");
        assert_eq!(called(&source), expected, "{body}");
    }
}

/// Between an `isinstance` check and a call on the checked name. Python was asked for each.
#[test]
fn test_python_checked_receivers_end_at_a_binding_of_the_same_variable() {
    let checked = |between: &str| {
        let source = format!(
            "class A:\n    def m(self): pass\ndef f(value, rows):\n    \
             if not isinstance(value, A): return\n{between}    value.m()\n"
        );
        called(&source)
    };
    for between in [
        "    [value for value in rows]\n",
        "    {value: value for value in rows}\n",
        "    any(value for value in rows)\n",
        "    lambda value: value\n",
        "    lambda: (value := rows)\n",
        "    def g(): value = rows\n",
        "    def g(value): return value\n",
        "    def g():\n        value = rows\n        del value\n",
        "    def g():\n        global value\n        value = rows\n",
        "    def g():\n        value = rows\n        def i():\n            nonlocal value\n            value = 1\n",
        "    class G: value = rows\n",
        "    match rows:\n        case A(value=other): pass\n",
        "    if rows:\n        del value\n        return\n",
        "    value: object\n",
        "    value.other = rows\n",
    ] {
        assert_eq!(checked(between), ["f -> A/m"], "{between}");
    }
    for between in [
        "    [(value := row) for row in rows]\n",
        "    [[(value := row) for row in rows] for _ in rows]\n",
        "    if (value := rows): pass\n",
        "    def g():\n        nonlocal value\n        value = rows\n",
        "    class G:\n        nonlocal value\n        value = rows\n",
        "    try: pass\n    except ValueError as value: pass\n",
        "    for value in rows: pass\n",
        "    with rows as value: pass\n",
        "    match rows:\n        case value: pass\n",
        "    match rows:\n        case [*value]: pass\n",
        "    match rows:\n        case int() as value: pass\n",
        "    del value\n",
        "    import other as value\n",
        "    value: object = rows\n",
        "    value = rows\n",
    ] {
        assert_eq!(checked(between), Vec::<String>::new(), "{between}");
    }
}

/// The first iterable of a comprehension and the defaults of a lambda read the checked name,
/// and what they stand in binds one of its own.
#[test]
fn test_python_checked_receivers_are_read_beside_a_scope_of_the_same_name() {
    for read in [
        "[value for value in value.m()]",
        "lambda value=value.m(): value",
    ] {
        let source = format!(
            "class A:\n    def m(self): pass\ndef f(value):\n    \
             if not isinstance(value, A): return\n    {read}\n"
        );
        assert_eq!(called(&source), ["f -> A/m"], "{read}");
    }
}

/// A binding behind the read counts when it can run before the read runs again, or before the
/// lambda that reads is called. Python was asked for each.
#[test]
fn test_python_checked_receivers_end_at_a_later_binding_that_runs_first() {
    let checked = |body: &str| {
        let source = format!(
            "class A:\n    def m(self): pass\ndef f(value, rows):\n    \
             if not isinstance(value, A): return\n{body}"
        );
        called(&source)
    };
    for body in [
        "    for row in rows:\n        if not isinstance(value, A): break\n        value.m()\n        value = row\n",
        "    for row in rows:\n        if not isinstance(value, A): continue\n        value.m()\n        value = row\n",
        "    for row in rows:\n        if not isinstance(value, A): return\n        value.m()\n        value = row\n",
        "    for row in rows:\n        if isinstance(value, A):\n            value.m()\n        value = row\n",
        "    while isinstance(value, A):\n        value.m()\n        value = rows\n",
        "    for row in value.m():\n        value = row\n",
        "    for row in rows:\n        value.m()\n    else:\n        value = rows\n",
        "    while rows:\n        value.m()\n    else:\n        value = rows\n",
        "    for row in rows:\n        value.m()\n    value = rows\n",
        "    for row in rows:\n        value.m()\n        [value for value in rows]\n",
        "    for row in rows:\n        value.m()\n        value: object\n",
        "    for row in rows:\n        value.m()\n        def g(): value = row\n",
        "    lambda: value.m()\n    lambda value: value\n",
        "    lambda row=value.m(): row\n    value = rows\n",
        "    [value.m() for row in rows]\n    value = rows\n",
        "    any(value.m() for row in rows)\n    value = rows\n",
        "    for row in rows:\n        assert isinstance(value, A)\n        value.m()\n        value = row\n",
        "    for row in rows:\n        isinstance(value, A) and value.m()\n        value = row\n",
        "    for row in rows:\n        not isinstance(value, A) or value.m()\n        value = row\n",
        "    for row in rows:\n        value.m() if isinstance(value, A) else None\n        value = row\n",
        "    for row in rows:\n        if not isinstance(value, A): pass\n        else: value.m()\n        value = row\n",
        "    for row in rows:\n        if row: pass\n        elif isinstance(value, A) and row: value.m()\n        value = row\n",
        "    value = value.m()\n",
        "    value = value.m() + rows\n",
        "    value: object = value.m()\n",
        "    for value in value.m(): pass\n",
    ] {
        assert_eq!(checked(body), ["f -> A/m"], "{body}");
    }
    for body in [
        "    for row in rows:\n        value.m()\n        value = row\n",
        "    for row in rows:\n        if not isinstance(value, int): continue\n        value.m()\n        value = row\n",
        "    while value.m():\n        value = rows\n",
        "    for row in rows:\n        if not isinstance(value, A): break\n        for other in rows:\n            value.m()\n            value = other\n",
        "    for row in rows:\n        for other in rows:\n            value.m()\n        value = row\n",
        "    for other in rows:\n        for row in value.m():\n            value = row\n",
        "    for row in rows: pass\n    else:\n        for other in rows:\n            value.m()\n            value = other\n",
        "    for row in rows:\n        value.m()\n        def g():\n            nonlocal value\n            value = row\n",
        "    [(value.m(), (value := row)) for row in rows]\n",
        "    lambda: value.m()\n    value = rows\n",
        "    lambda: value.m()\n    for value in rows: pass\n",
        "    later = (value.m() for row in rows)\n    value = rows\n",
        "    for row in (value.m() for row in rows):\n        value = row\n",
        "    value = lambda: value.m()\n",
        "    for row in rows:\n        value = value.m()\n",
        "    for row in rows:\n        if isinstance(value, A): pass\n        value.m()\n        value = row\n",
        "    for row in rows:\n        if not isinstance(value, A): value.m()\n        value = row\n",
        "    for row in rows:\n        if isinstance(value, A) or row: value.m()\n        value = row\n",
        "    for row in rows:\n        [isinstance(value, A) for value in rows]\n        value.m()\n        value = row\n",
        "    for row in (rows if isinstance(value, A) else []):\n        value.m()\n        value = row\n",
    ] {
        assert_eq!(checked(body), Vec::<String>::new(), "{body}");
    }
}

/// What follows a check runs only for the class, whichever statement leaves otherwise.
#[test]
fn test_python_checks_that_leave_a_block_give_the_name_its_class() {
    for leave in ["continue", "break", "return", "raise ValueError"] {
        let source = format!(
            "class A:\n    def m(self): pass\ndef f(rows):\n    for value in rows:\n        \
             if not isinstance(value, A):\n            {leave}\n        value.m()\n"
        );
        assert_eq!(called(&source), ["f -> A/m"], "{leave}");
    }
}

/// Every form that lets a read run only for the class.
#[test]
fn test_python_reads_behind_a_check_that_found_the_class() {
    let checked = |body: &str| {
        let source = format!("class A:\n    def m(self): pass\ndef f(value, rows):\n{body}");
        called(&source)
    };
    for body in [
        "    if isinstance(value, A):\n        value.m()\n",
        "    if rows and isinstance(value, A) and rows:\n        value.m()\n",
        "    if (value := rows) and isinstance(value, A):\n        value.m()\n",
        "    if rows: pass\n    elif isinstance(value, A):\n        value.m()\n",
        "    if not isinstance(value, A): pass\n    else:\n        value.m()\n",
        "    if not isinstance(value, A): return\n    elif rows: value.m()\n",
        "    if not isinstance(value, A):\n        value = rows\n        return\n    value.m()\n",
        "    assert isinstance(value, A), rows\n    value.m()\n",
        "    while isinstance(value, A):\n        value.m()\n        value = rows\n",
        "    return isinstance(value, A) and value.m()\n",
        "    return not isinstance(value, A) or value.m()\n",
        "    return value.m() if isinstance(value, A) else rows\n",
        "    if isinstance(value, A):\n        return [value.m() for row in rows]\n",
        "    for value in rows:\n        if isinstance(value, A):\n            value.m()\n",
    ] {
        assert_eq!(checked(body), ["f -> A/m"], "{body}");
    }
    for body in [
        "    if isinstance(value, A): pass\n    value.m()\n",
        "    if isinstance(value, A) or rows:\n        value.m()\n",
        "    if not isinstance(value, A):\n        value.m()\n",
        "    if not (isinstance(value, A) and rows): pass\n    elif rows: pass\n    value.m()\n",
        "    if isinstance(value, A):\n        value = rows\n        value.m()\n",
        "    if isinstance(value, A) and (value := rows):\n        value.m()\n",
        "    if not isinstance(value, A) or not (value := rows): return\n    value.m()\n",
        "    return value.m() if isinstance(value, A) and (value := rows) else rows\n",
        "    if isinstance(value, A):\n        for value in rows: value.m()\n",
        "    return isinstance(value, A) and [value.m() for value in rows]\n",
        "    if isinstance(value, (A, int)):\n        value.m()\n",
        "    try:\n        assert isinstance(value, A)\n    except AssertionError: pass\n    value.m()\n",
    ] {
        assert_eq!(checked(body), Vec::<String>::new(), "{body}");
    }
}

/// The body of a `case` with a class pattern runs only for an instance of the class.
#[test]
fn test_python_reads_in_a_case_of_a_class_pattern_have_the_class() {
    let checked = |body: &str| {
        let source = format!(
            "class A:\n    def m(self): pass\nclass B(A): ...\ndef f(value, rows):\n    {body}\n"
        );
        called(&source)
    };
    for body in [
        "match value:\n        case A(): value.m()",
        "match value:\n        case int(): pass\n        case A(part=1): value.m()",
        "match value:\n        case A() if value.m(): pass",
        "match value:\n        case A() as one: value.m()",
        "match value:\n        case A() as one: one.m()",
        "match rows[0]:\n        case A() as one if rows: one.m()",
        "match value:\n        case B() as value: value.m()",
        "for value in rows:\n        match value:\n            case A(): value.m()",
    ] {
        assert_eq!(checked(body), ["f -> A/m"], "{body}");
    }
    for body in [
        "match value:\n        case A(): pass\n    value.m()",
        "match value:\n        case A(): pass\n        case _: value.m()",
        "match value:\n        case A(), : value.m()",
        "match value, rows:\n        case A(): value.m()",
        "match value:\n        case [A()]: value.m()",
        "match value:\n        case A() | int(): value.m()",
        "match value:\n        case A(part=value): value.m()",
        "match value:\n        case A() if (value := rows): value.m()",
        "match value:\n        case A():\n            value = rows\n            value.m()",
        "match value:\n        case [value]: pass\n        case A(): value.m()",
        "match value:\n        case A(part=one): one.m()",
        "match value:\n        case A() as one: pass\n    one.m()",
        "match value.part:\n        case A(): value.m()",
    ] {
        assert_eq!(checked(body), Vec::<String>::new(), "{body}");
    }
}

/// A checked name of a known class is of both classes. A type checker reads the more derived
/// one, and of two that do not inherit each other the known one first.
#[test]
fn test_python_checks_narrow_the_class_a_name_has() {
    const CLASSES: &str = "class A:\n    def m(self): pass\n    def a(self): pass\n\
                           class B(A):\n    def m(self): pass\n    def b(self): pass\n\
                           class C:\n    def m(self): pass\n    def c(self): pass\n";
    for (known, checked, member, expected) in [
        ("B", "A", "m", vec!["f -> B/m"]),
        ("B", "A", "a", vec!["f -> A/a"]),
        ("B", "A", "b", vec!["f -> B/b"]),
        ("A", "B", "m", vec!["f -> B/m"]),
        ("A", "B", "b", vec!["f -> B/b"]),
        ("A", "C", "m", vec!["f -> A/m"]),
        ("A", "C", "a", vec!["f -> A/a"]),
        ("A", "C", "c", vec!["f -> C/c"]),
        ("A", "C", "b", vec![]),
        ("A", "int", "m", vec!["f -> A/m"]),
        ("int", "A", "m", vec!["f -> A/m"]),
    ] {
        for leave in ["continue", "return"] {
            for read in [
                format!("value.{member}()"),
                format!("other = value\n        other.{member}()"),
            ] {
                let source = format!(
                    "{CLASSES}def f(value: {known}, rows):\n    for row in rows:\n        \
                     if not isinstance(value, {checked}): {leave}\n        {read}\n"
                );
                assert_eq!(called(&source), expected, "{source}");
            }
        }
    }
}

/// Two checks of one name hold together, and a binding between them ends the first alone.
#[test]
fn test_python_checks_of_two_classes_hold_together() {
    for (between, member, expected) in [
        ("", "a", vec!["f -> A/a"]),
        ("", "b", vec!["f -> B/b"]),
        ("", "m", vec!["f -> A/m"]),
        ("value = rows", "a", vec![]),
        ("value = rows", "b", vec!["f -> B/b"]),
        ("value = rows", "m", vec!["f -> B/m"]),
    ] {
        let source = format!(
            "class A:\n    def m(self): pass\n    def a(self): pass\n\
             class B:\n    def m(self): pass\n    def b(self): pass\n\
             def f(value, rows):\n    if not isinstance(value, A): return\n    {between}\n    \
             if not isinstance(value, B): return\n    value.{member}()\n"
        );
        assert_eq!(called(&source), expected, "{source}");
    }
}

/// Every check that holds counts, however many classes that do not inherit each other they
/// name. A class takes the place of the ones it inherits.
#[test]
fn test_python_checks_for_several_classes_all_hold() {
    let classes = "class A:\n    def a(self): pass\nclass B:\n    def b(self): pass\n\
                   class C:\n    def c(self): pass\nclass Both(A, B):\n    def b(self): pass\n";
    for (checks, member, expected) in [
        (&["A", "B", "C"][..], "a", "f -> A/a"),
        (&["A", "B", "C"], "b", "f -> B/b"),
        (&["A", "B", "C"], "c", "f -> C/c"),
        (&["A", "B", "C", "Both"], "b", "f -> Both/b"),
        (&["A", "B", "C", "Both"], "c", "f -> C/c"),
        (&["C", "A", "Both"], "c", "f -> C/c"),
        (&["C", "A", "Both"], "b", "f -> Both/b"),
        (&["Both", "C", "B"], "b", "f -> Both/b"),
    ] {
        let checks = checks
            .iter()
            .map(|class| format!("    if not isinstance(value, {class}): return\n"))
            .collect::<Vec<_>>()
            .concat();
        let source = format!("{classes}def f(value):\n{checks}    value.{member}()\n");
        assert_eq!(called(&source), [expected], "{source}");
    }
}

/// A name keeps what its bindings say where a check of it does not hold.
#[test]
fn test_python_names_keep_their_class_where_a_check_has_ended() {
    let classes = "class A:\n    def m(self): pass\nclass C:\n    def m(self): pass\n";
    for (body, expected) in [
        (
            "def f(value: C, rows):\n    for row in rows:\n        \
             if not isinstance(value, A): continue\n        value = C()\n        value.m()\n",
            vec!["f -> C", "f -> C/m"],
        ),
        (
            "def f(value: C):\n    if not isinstance(value, A):\n        value.m()\n        \
             return\n",
            vec!["f -> C/m"],
        ),
        (
            "def f(value: C):\n    if not isinstance(value, A): return\n    \
             def g(): value.m()\n",
            vec!["f/g -> C/m"],
        ),
    ] {
        let source = format!("{classes}{body}");
        assert_eq!(called(&source), expected, "{body}");
    }
}

/// A module variable that a function between the check and the call can rebind.
#[test]
fn test_python_checked_module_names_end_at_a_global_binding() {
    for (body, expected) in [
        ("    global value\n    value = 1\n", vec![]),
        ("    value = 1\n", vec![" -> A/m"]),
    ] {
        let source = format!(
            "class A:\n    def m(self): pass\nvalue = unknown()\nif not isinstance(value, A):\n    \
             raise ValueError\ndef g():\n{body}value.m()\n"
        );
        assert_eq!(called(&source), expected, "{body}");
    }
}

#[test]
fn test_python_redirected_names_follow_local_deletions() {
    for (body, expected) in [
        (
            "def f():\n    global h\n    del h\n    h(); o()\n",
            vec!["f -> o"],
        ),
        (
            "def f():\n    global h\n    h()\n    del h\n    h()\n",
            vec!["f -> h"],
        ),
        (
            "def f():\n    global h\n    del h\n    h = o\n    h()\n",
            vec!["f -> o"],
        ),
        (
            "def f():\n    def h(): pass\n    def g():\n        nonlocal h\n        h()\n        del h\n        h()\n",
            vec!["f/g -> f/h"],
        ),
        (
            "def f():\n    def h(): pass\n    def o(): pass\n    def g():\n        nonlocal h\n        del h\n        h = o\n        h()\n",
            vec!["f/g -> f/o"],
        ),
    ] {
        assert_eq!(called(body), expected, "{body}");
    }
}

#[test]
fn test_python_local_receiver_uses_the_selected_assignment() {
    let source = "class A:\n    def m(self): pass\nclass B:\n    def m(self): pass\ndef f():\n    value = A()\n    value.m()\n    value = B()\n";
    assert_eq!(called(source), ["f -> A", "f -> A/m", "f -> B"]);
}

#[test]
fn test_python_annotated_collected_parameters_hold_no_instance() {
    let body = "class C:\n    def m(self): pass\n    def n(*args: int): args.m()\ndef f(*args: C, **kwargs: C):\n    args.m()\n    kwargs.m()\n";
    assert_eq!(called(body), Vec::<String>::new());
}

#[test]
fn test_python_defaults_annotations_and_class_arguments_read_the_enclosing_scope() {
    for (body, expected) in [
        ("def f(h=h()): pass\n", vec!["f -> h"]),
        ("def f(o=1, h=o()): pass\n", vec!["f -> o"]),
        ("value = lambda h=h(): 0\n", vec![" -> h"]),
        ("value = lambda h=1: h()\n", vec![]),
        ("def f():\n    h = 1\n    def g(o=h()): pass\n", vec![]),
        (
            "class C:\n    def m(self):\n        def g(h=h()): pass\n    h = 1\n",
            vec!["C/m/g -> h"],
        ),
        (
            "class C:\n    h = 1\n    def m(self, value=h()): pass\n",
            vec![],
        ),
        ("class C(metaclass=h()):\n    h = 1\n", vec!["C -> h"]),
        (
            "def f[h](value=h(), *, other=h()): h()\n",
            vec!["f -> h", "f -> h"],
        ),
        ("def f[h](value: h() = h()) -> h(): pass\n", vec!["f -> h"]),
        ("def f[h]():\n    def g[h](value=h()): pass\n", vec![]),
        ("class C[h](metaclass=h()): pass\n", vec![]),
        ("class C[h]:\n    def m(self): h()\n", vec![]),
    ] {
        assert_eq!(called(body), expected, "{body}");
    }
}

#[test]
fn test_python_class_scopes_are_read_in_their_own_code_only() {
    for (body, expected) in [
        ("class C:\n    h = 1\n    value = h()\n", vec![]),
        (
            "class C:\n    h = 1\n    def m(self): h()\n",
            vec!["C/m -> h"],
        ),
        (
            "class C:\n    h = 1\n    value = [h() for item in (1,)]\n",
            vec!["C -> h"],
        ),
        (
            "class C:\n    h = 1\n    value = [item for item in h()]\n",
            vec![],
        ),
        (
            "class C:\n    h = 1\n    value = lambda self: h()\n",
            vec!["C -> h"],
        ),
        (
            "class C:\n    h = 1\n    value = lambda self=h(): 0\n",
            vec![],
        ),
        (
            "def f():\n    class C:\n        h = 1\n        value = h()\n",
            vec![],
        ),
        (
            "def f():\n    class C:\n        h = 1\n        def m(self, value=h()):\n            def g(value=h()): pass\n            h()\n",
            vec!["f/C/m/g -> h", "f/C/m -> h"],
        ),
        (
            "class C:\n    h = 1\n    class D:\n        value = h()\n",
            vec!["C/D -> h"],
        ),
    ] {
        assert_eq!(called(body), expected, "{body}");
    }
}

#[test]
fn test_python_annotations_read_past_the_parameters() {
    let body = "class C:\n    def m(self): pass\ndef f(C: C, o: C): o.m()\n";
    assert_eq!(called(body), ["f -> C/m"]);
}

#[test]
fn test_python_external_names_follow_the_same_scopes() {
    let source = "import re\nclass C:\n    re = 1\n    len = 1\n    def m(self, re=re.compile('')): return len('')\n    def n(self): re.escape('')\ndef f(len=len('')): pass\ndef g():\n    with f() as re: re.escape('')\n";
    let result = resolution("python", &[("main.py", source)], &[]);
    let called = result
        .external
        .iter()
        .filter(|external| external.role == super::ReferenceRole::Call)
        .map(|external| external.target.as_str().rsplit("/python/").next())
        .collect::<Vec<_>>();
    assert_eq!(
        called,
        [
            Some("builtins#len"),
            Some("re#escape"),
            Some("builtins#len")
        ]
    );
}

fn checked_calls(statement: &str) -> Vec<String> {
    let source = format!(
        "class One:\n    def leaf(self): ...\n\nclass Two:\n    def leaf(self): ...\n\n\
         def run(part):\n    \
         if not isinstance(part, One):\n        return\n    {statement}\n"
    );
    called(&source)
}

/// Python evaluates the assigned value and the loop iterable before binding the target.
#[test]
fn test_python_calls_the_checked_receiver_before_rebinding_it() {
    for statement in [
        "part = part.leaf()",
        "part = [part.leaf()]",
        "for part in part.leaf(): pass",
    ] {
        assert_eq!(checked_calls(statement), ["run -> One/leaf"], "{statement}");
    }
}

#[test]
fn test_python_checked_receiver_in_augmented_assignment() {
    for statement in ["part += part.leaf()", "part *= part.leaf()"] {
        assert_eq!(checked_calls(statement), ["run -> One/leaf"], "{statement}");
    }
    assert!(checked_calls("part += 1\n    part.leaf()").is_empty());
}

#[test]
fn test_python_checked_receiver_in_assignment_expression() {
    for statement in ["(part := part.leaf())", "(part := [part.leaf()])"] {
        assert_eq!(checked_calls(statement), ["run -> One/leaf"], "{statement}");
    }
    assert!(checked_calls("((part := []), part.leaf())").is_empty());
    assert!(checked_calls("(part := lambda: part.leaf())").is_empty());
}

#[test]
fn test_python_checked_receiver_in_unpacking_assignment() {
    for statement in ["x, part = part.leaf(), 1", "x, part = part.leaf(), []"] {
        assert_eq!(checked_calls(statement), ["run -> One/leaf"], "{statement}");
    }
    assert!(checked_calls("x, part = 1, []\n    part.leaf()").is_empty());
    assert!(checked_calls("out = {}\n    part, out[part.leaf()] = [], 0").is_empty());
}

#[test]
fn test_python_assignment_order_in_later_targets() {
    for statement in [
        "x, part = out[part.leaf()] = (0, Two())",
        "x, part = other = out[part.leaf()] = (0, Two())",
        "part, out[part.leaf()] = Two(), 0",
        "part, part, out[part.leaf()] = [], Two(), 0",
        "part = out[part.leaf()] = Two()",
    ] {
        assert_eq!(
            checked_calls(&format!("out = {{}}\n    {statement}")),
            ["run -> Two/leaf", "run -> Two"],
            "{statement}"
        );
    }
    assert_eq!(
        checked_calls("out = {}\n    out[part.leaf()], part = 0, Two()"),
        ["run -> One/leaf", "run -> Two"]
    );
}

#[test]
fn test_python_assignment_order_on_the_right_side() {
    assert_eq!(
        checked_calls("out = {}\n    x, part, out[0] = 0, [], part.leaf()"),
        ["run -> One/leaf"]
    );
    assert_eq!(
        checked_calls("out = {}\n    part, out[part.leaf()] = Two(), part.leaf()"),
        ["run -> Two/leaf", "run -> Two", "run -> One/leaf"]
    );
}
