//! Type edges at written JavaScript documentation types.

use super::*;
use rift_protocol::read::EdgeKind;

#[test]
fn javascript_jsdoc_import_and_require_types_publish_has_type_edges() {
    for (source, name, owner) in [
        (
            "/** @type {import('x').T} */\nexports.value = function() {};\n",
            "T",
            "value",
        ),
        (
            "const { Thing } = require('x');\n/** @param {Thing} value */\nexports.use = function(value) {};\n",
            "Thing",
            "use",
        ),
    ] {
        let analysis = fixture::package_result_with_metadata(
            ShippedLanguage::JavaScript,
            vec![("index.js", source)],
            None,
            Some(("package.json", r#"{"name":"beacon","version":"1.0.0","main":"index.js","type":"commonjs","dependencies":{"x":"1.0.0"}}"#)),
        ).expect("JavaScript package");
        let publication = analysis.publication();
        publication
            .validate_facts()
            .expect("valid JSDoc publication");
        let expected = format!("rift://symbol/javascript/x#{name}");
        assert!(
            publication.edges.iter().any(|edge| {
                edge.kinds == [EdgeKind::HasType]
                    && edge.to.as_str() == expected
                    && edge
                        .from
                        .path()
                        .declarations()
                        .last()
                        .is_some_and(|name| name == owner)
                    && edge.occurrence.as_ref().is_some_and(|site| {
                        let start = usize::try_from(site.range.start).expect("type start");
                        let end = usize::try_from(site.range.end).expect("type end");
                        source.get(start..end) == Some(name)
                    })
            }),
            "{source}: {:?}",
            publication.edges
        );
    }
}
