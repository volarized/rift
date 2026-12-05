//! Calls and reads through a JavaScript factory's returned object.

use super::*;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{EdgeDerivation, EdgeKind, EdgeProvider};

const RETURNED_EXPRESSION: &str = "async function read(ready) {\n    if (ready) return inspect({ state: 'first' });\n    return inspect({ state: 'second' });\n  }";
const RETURNED_FACTORY: &str = concat!(
    "function inspect(value) { return value; }\n\n",
    "const make = () => {\n",
    "  return async function read(ready) {\n",
    "    if (ready) return inspect({ state: 'first' });\n",
    "    return inspect({ state: 'second' });\n",
    "  };\n};\n\n",
    "function outside() { return typeof read; }\n",
    "export { make };\n",
);

fn analyze_named_return(worker: &str) -> PackageAnalysis {
    fixture::package_result_with_metadata(
        ShippedLanguage::JavaScript,
        vec![
            ("index.mjs", "export { make } from './worker.mjs';\n"),
            ("worker.mjs", worker),
        ],
        None,
        Some((
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","type":"module","main":"./index.mjs"}"#,
        )),
    )
    .expect("checked returned callable package")
}

#[test]
fn directly_returned_named_function_keeps_its_authored_local_declaration() {
    let analysis = analyze_named_return(RETURNED_FACTORY);
    let found = analysis.publication();
    found.validate_facts().expect("valid returned declaration");
    let returned = found
        .declarations
        .iter()
        .find(|row| row.symbol.as_str().ends_with("#make/read"))
        .expect("authored named return");
    assert_eq!(returned.source, RETURNED_EXPRESSION);
    assert!(returned.source_complete && !returned.public);
    assert_eq!(
        returned.syntax_element_kind.as_deref(),
        Some("function_expression")
    );
    let start = RETURNED_FACTORY
        .find(RETURNED_EXPRESSION)
        .expect("written function");
    assert_eq!(offset_in(returned.range.start), start);
    assert_eq!(
        offset_in(returned.range.end),
        start + RETURNED_EXPRESSION.len()
    );
    let object = found
        .objects
        .iter()
        .find(|row| row.fqdn.as_ref() == Some(&returned.symbol))
        .expect("local function object");
    assert_eq!(object.name, "read");
    assert!(object.kinds.contains(&SymbolKind::Callable));
    assert!(
        object
            .container
            .as_ref()
            .is_some_and(|owner| owner.as_str().ends_with("#make"))
    );
    assert_named_return_inspect_calls(found, RETURNED_FACTORY, "#make/read");
    assert!(
        found
            .declarations
            .iter()
            .any(|row| row.symbol.as_str().ends_with("#$callback%231/ready") && !row.public)
    );
    assert!(
        found.edges.iter().all(|edge| {
            !edge.from.as_str().ends_with("#outside") || edge.to != returned.symbol
        })
    );
}

fn assert_named_return_inspect_calls(found: &PackagePublication, source: &str, from: &str) {
    for written in [
        "inspect({ state: 'first' })",
        "inspect({ state: 'second' })",
    ] {
        let calls = found
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds == [EdgeKind::Calls]
                    && edge.to.as_str().ends_with("#inspect")
                    && edge.occurrence.as_ref().is_some_and(|site| {
                        site.unit.as_str().ends_with("/worker.mjs")
                            && source.get(offset_in(site.range.start)..offset_in(site.range.end))
                                == Some(written)
                    })
            })
            .collect::<Vec<_>>();
        let [call] = calls.as_slice() else {
            panic!("one written {written}: {calls:?}")
        };
        assert!(
            call.from.as_str().ends_with(from),
            "{written}: {}",
            call.from
        );
    }
}

#[test]
fn named_return_keeps_self_calls_local_and_preserves_a_nested_declaration() {
    let source = concat!(
        "const make = () => {\n",
        "  read();\n",
        "  return function read() {\n",
        "    function helper() { return 1; }\n",
        "    return helper() + read();\n",
        "  };\n};\n",
        "function outside() { return read(); }\n",
        "export { make };\n",
    );
    let analysis = analyze_named_return(source);
    let found = analysis.publication();
    assert!(
        found
            .declarations
            .iter()
            .any(|row| row.symbol.as_str().ends_with("#make/helper")
                && row.source == "function helper() { return 1; }"
                && !row.public)
    );
    let links = found
        .edges
        .iter()
        .filter(|edge| edge.kinds == [EdgeKind::Calls])
        .collect::<Vec<_>>();
    let self_calls = links
        .iter()
        .filter(|edge| edge.to.as_str().ends_with("#make/read"))
        .collect::<Vec<_>>();
    let [call] = self_calls.as_slice() else {
        panic!("one local self call: {self_calls:?}")
    };
    assert_eq!(call.from, call.to);
    let site = call.occurrence.as_ref().expect("written recursive call");
    assert_eq!(
        offset_in(site.range.start),
        source.find("+ read()").expect("recursive call") + 2
    );
    assert!(
        links
            .iter()
            .any(|edge| edge.from.as_str().ends_with("#make/read")
                && edge.to.as_str().ends_with("#make/helper"))
    );
}

#[test]
fn directly_returned_functions_keep_the_checked_owner_through_parentheses() {
    let source = "const make = (() => (function read() { return 1; }));\nexport { make };\n";
    let analysis = analyze_named_return(source);
    let found = analysis.publication();
    assert!(found.declarations.iter().any(|row| {
        row.symbol.as_str().ends_with("#make/read")
            && row.source == "function read() { return 1; }"
            && !row.public
    }));
}

#[test]
fn returned_function_name_does_not_replace_an_established_nested_declaration() {
    let source = concat!(
        "const make = () => {\n",
        "  function read() { return 1; }\n",
        "  return function read() { return 2; };\n",
        "};\nexport { make };\n",
    );
    let analysis = analyze_named_return(source);
    let reads = analysis
        .publication()
        .declarations
        .iter()
        .filter(|row| row.symbol.as_str().ends_with("#make/read"))
        .collect::<Vec<_>>();
    let [retained] = reads.as_slice() else {
        panic!("one established read: {reads:?}")
    };
    assert_eq!(
        retained.syntax_element_kind.as_deref(),
        Some("function_declaration")
    );
    assert_eq!(retained.source, "function read() { return 1; }");
}

#[test]
fn returned_function_controls_preserve_nested_anonymous_and_conditional_forms() {
    let nested = RETURNED_FACTORY
        .replace("return async function read", "async function read")
        .replace("  };\n};", "  }\n  return read;\n};");
    let anonymous = RETURNED_FACTORY.replace("function read(ready)", "function (ready)");
    let conditional = RETURNED_FACTORY
        .replace("return async function", "return flag ? async function")
        .replace("  };\n};", "  } : undefined;\n};");
    for (source, syntax_kind, caller) in [
        (nested, Some("function_declaration"), "#make/read"),
        (anonymous, None, "#make"),
        (conditional, None, "#make"),
    ] {
        let analysis = analyze_named_return(&source);
        let found = analysis.publication();
        let read = found
            .declarations
            .iter()
            .find(|row| row.symbol.as_str().ends_with("#make/read"));
        assert_eq!(
            read.and_then(|row| row.syntax_element_kind.as_deref()),
            syntax_kind
        );
        assert_named_return_inspect_calls(found, &source, caller);
    }
}

const MANIFEST: &str = r#"{"name":"beacon","version":"1.0.0","type":"commonjs","exports":{".":"./index.js","./route":"./route.js"}}"#;
const ORIGINAL_ROUTE: &str = "function buildRouting (options) {\n\
    function prepareRoute (url) { return url }\n\
    function routeHandler () { return options }\n\
    return { prepareRoute, routeHandler }\n}\n\
    module.exports = { buildRouting }\n";
const ORIGINAL_INDEX: &str = "const { buildRouting } = require('./route')\n\
    function local () {\nfunction inner () { return 1 }\nreturn { inner }\n}\n\
    function app () {\nconst router = buildRouting({})\nconst made = local()\n\
    return [router.prepareRoute('/'), router.routeHandler(), made.inner()]\n}\n\
    module.exports = app\n";
const ALIAS_ROUTE: &str = "function buildRouting () {\n\
    function prepareRoute (url) { return url }\n\
    return { prepareRoute, explicit: prepareRoute }\n}\n\
    module.exports = { buildRouting }\n";
const ALIAS_INDEX: &str = "const { buildRouting } = require('./route')\n\
    function app (value) {\nconst router = buildRouting(value)\n\
    return [router.prepareRoute('/'), router.explicit('/'), router.explicit]\n}\n\
    module.exports = app\n";
const MUTATED_INDEX: &str = "const { buildRouting } = require('./route')\n\
    function app (replacement) {\nconst router = buildRouting()\n\
    router.explicit = replacement\nreturn router.explicit('/')\n}\n\
    module.exports = app\n";
const ALIAS_CALL: &str = "router.explicit('/')";

fn analyze_returned_calls(index: &str, route: &str) -> PackageAnalysis {
    fixture::package_result_with_metadata(
        ShippedLanguage::JavaScript,
        vec![("index.js", index), ("route.js", route)],
        None,
        Some(("package.json", MANIFEST)),
    )
    .expect("captured JavaScript package")
}

fn occurrence_in_index(edge: &StoredEdge, source: &str, written: &str) -> bool {
    edge.occurrence.as_ref().is_some_and(|occurrence| {
        occurrence.unit.as_str().ends_with("/index.js")
            && source.get(offset_in(occurrence.range.start)..offset_in(occurrence.range.end))
                == Some(written)
    })
}

#[test]
fn returned_member_calls_keep_shorthand_and_resolve_an_explicit_callable_value() {
    let original = analyze_returned_calls(ORIGINAL_INDEX, ORIGINAL_ROUTE);
    for (written, path) in [
        ("router.prepareRoute('/')", "#buildRouting/prepareRoute"),
        ("router.routeHandler()", "#buildRouting/routeHandler"),
        ("made.inner()", "#local/inner"),
    ] {
        assert!(original.publication().edges.iter().any(|edge| {
            edge.kinds == [EdgeKind::Calls]
                && occurrence_in_index(edge, ORIGINAL_INDEX, written)
                && edge.to.as_str().ends_with(path)
        }));
    }

    let (publication, files, semantics, _) =
        analyze_returned_calls(ALIAS_INDEX, ALIAS_ROUTE).into_parts();
    let route = files
        .iter()
        .find(|file| file.file().path().as_str() == "route.js")
        .expect("factory source");
    let alias = route
        .file()
        .syntax()
        .symbols()
        .iter()
        .find(|symbol| symbol.name == "explicit")
        .expect("explicit field declaration");
    assert_eq!(alias.syntax_element_kind, Some("pair"));
    let value = alias.body_range.expect("written field value");
    assert_eq!(
        ALIAS_ROUTE.get(offset_in(value.start)..offset_in(value.end)),
        Some("prepareRoute")
    );
    let call = publication
        .edges
        .iter()
        .find(|edge| {
            edge.kinds == [EdgeKind::Calls] && occurrence_in_index(edge, ALIAS_INDEX, ALIAS_CALL)
        })
        .expect("explicit alias call");
    let index = files
        .iter()
        .find(|file| file.file().path().as_str() == "index.js")
        .expect("caller source");
    let app = index
        .placement()
        .logical_identity("app")
        .expect("authored app identity");
    assert_eq!(call.from.as_str(), app.as_str());
    assert!(call.to.as_str().ends_with("#buildRouting/prepareRoute"));
    assert_eq!(call.provider, EdgeProvider::Static);
    assert_eq!(call.derivation, EdgeDerivation::Resolution);
    assert!(
        semantics
            .edges()
            .edges()
            .any(|edge| &edge.to_protocol() == call)
    );
    assert!(publication.edges.iter().any(|edge| {
        edge.kinds == [EdgeKind::Reads]
            && occurrence_in_index(edge, ALIAS_INDEX, "router.explicit")
            && edge.to.as_str().ends_with("#buildRouting/explicit")
    }));
}

#[test]
fn returned_explicit_pairs_agree_on_one_callable_across_literals() {
    let route = "function buildRouting (flag) {\n\
        function prepareRoute (url) { return url }\n\
        if (flag) return { prepareRoute, explicit: prepareRoute };\n\
        return { prepareRoute, explicit: prepareRoute }; }\n\
        module.exports = { buildRouting }";
    let (publication, _, semantics, _) = analyze_returned_calls(ALIAS_INDEX, route).into_parts();
    let call = publication
        .edges
        .iter()
        .find(|edge| {
            edge.kinds == [EdgeKind::Calls] && occurrence_in_index(edge, ALIAS_INDEX, ALIAS_CALL)
        })
        .expect("both returned fields name the same function");
    assert!(call.to.as_str().ends_with("#buildRouting/prepareRoute"));
    assert_eq!(call.provider, EdgeProvider::Static);
    assert_eq!(call.derivation, EdgeDerivation::Resolution);
    assert!(
        semantics
            .edges()
            .edges()
            .any(|edge| &edge.to_protocol() == call)
    );
}

#[test]
fn returned_explicit_calls_refuse_uncertain_or_replaced_values() {
    let other_returns = "function buildRouting (flag) { function a () {} function b () {}\n\
        if (flag) return { explicit: a }; return { explicit: b }; }\n\
        module.exports = { buildRouting }";
    let mutated_literal = "function buildRouting (replacement) { function a () {}\n\
        const result = { explicit: a }; result.explicit = replacement; return result; }\n\
        module.exports = { buildRouting }";
    let dynamic_after = "function buildRouting (replacement) { function a () {}\n\
        return { explicit: a, ...replacement }; }\nmodule.exports = { buildRouting }";
    let rebound = "function buildRouting (replacement) { function a () {}\n\
        a = replacement; return { explicit: a }; }\nmodule.exports = { buildRouting }";
    let different_scopes = "'use strict';\nfunction buildRouting (flag) {\n\
        if (flag) { function a () { return 1 }; return { explicit: a }; }\n\
        else { function a () { return 2 }; return { explicit: a }; } }\n\
        module.exports = { buildRouting }";
    let dynamic_second = "function buildRouting (flag, replacement) { function a () {}\n\
        if (flag) return { explicit: a };\n\
        return { explicit: a, ...replacement }; }\nmodule.exports = { buildRouting }";
    for (index, route) in [
        (ALIAS_INDEX, other_returns),
        (ALIAS_INDEX, mutated_literal),
        (ALIAS_INDEX, dynamic_after),
        (ALIAS_INDEX, rebound),
        (ALIAS_INDEX, different_scopes),
        (ALIAS_INDEX, dynamic_second),
        (MUTATED_INDEX, ALIAS_ROUTE),
    ] {
        let (publication, _, semantics, _) = analyze_returned_calls(index, route).into_parts();
        assert!(publication.edges.iter().all(|edge| {
            edge.kinds != [EdgeKind::Calls] || !occurrence_in_index(edge, index, ALIAS_CALL)
        }));
        assert!(semantics.edges().edges().all(|edge| {
            edge.kind() != EdgeKind::Calls
                || !occurrence_in_index(&edge.to_protocol(), index, ALIAS_CALL)
        }));
    }
}
