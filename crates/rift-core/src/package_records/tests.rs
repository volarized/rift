use rift_protocol::index::PackagePublication;
use serde_json::{Value, json};

use super::{decode_package_publication, encode_package_publication, record_digest};

const UNIT: &str = "rift://source?namespace=pypi&package=demo&path=demo/__init__.py";
const OTHER_UNIT: &str = "rift://source?namespace=pypi&package=demo&path=demo/other.py";
const MODULE: &str = "rift://symbol/python/demo";
const LEAF: &str = "rift://symbol/python/demo#leaf";
const INNER: &str = "rift://symbol/python/demo/inner";
const INNER_ITEM: &str = "rift://symbol/python/demo/inner#item";
const OTHER: &str = "rift://symbol/python/other#helper";
const EXTERNAL: &str = "rift://symbol/python/builtins#len";
const SOURCE: &str = "def leaf():\n    return len(())\n";
const OTHER_SOURCE: &str = "def helper():\n    return 0\n";

fn captured_key(source: &str) -> [u8; 32] {
    use rift_protocol::file_identity::{FileIdentity, FileStat};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "rift-record-capture-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::write(&path, source).expect("fixture bytes");
    let stat = FileStat::of(&std::fs::metadata(&path).expect("fixture stat"));
    std::fs::remove_file(path).expect("remove fixture");
    *crate::FileDigest::of_identity(FileIdentity::Stat(stat)).as_bytes()
}

fn publication() -> PackagePublication {
    let owner = json!({
        "kind": "package", "manager": "pypi", "registry": "pypi.org", "name": "demo"
    });
    let authored = json!({
        "location": "dependency",
        "package": {
            "manager": "pypi", "registry": "pypi.org", "name": "demo", "version": "1.0.0"
        },
        "source_kind": "authored"
    });
    let declaration = |symbol, origin: Value, source: &str| {
        json!({
            "symbol": symbol, "origin": origin, "unit": UNIT,
            "range": {"start": 0, "end": source.len()},
            "line": 1, "signature_indices": [], "type_indices": [],
            "documentation_indices": [], "source": source, "public": true,
            "source_complete": true, "digest": "00000000"
        })
    };
    let call = SOURCE.find("len").expect("call occurrence");
    let mut publication = serde_json::from_value(json!({
        "analyzer_revision": "00000000", "namespace": owner, "source_digest": "00000000",
        "revision": "rift://revision/pypi/demo@1.0.0",
        "units": [{
            "unit": UNIT, "path": "demo/__init__.py", "language": "python",
            "content_digest": "00000000", "file_digest": captured_key(SOURCE),
            "source": SOURCE, "source_complete": true,
            "digest": "00000000"
        }],
        "objects": [
            {"fqdn": MODULE, "name": "demo", "language": "python", "kind": "module",
             "kinds": ["module"], "origin": authored},
            {"fqdn": LEAF, "name": "leaf", "language": "python", "kind": "function",
             "kinds": ["callable"], "container": MODULE}
        ],
        "declarations": [
            declaration(MODULE, authored.clone(), SOURCE),
            declaration(LEAF, authored, SOURCE)
        ],
        "edges": [{
            "from": LEAF, "to": EXTERNAL, "kind": "calls", "kinds": ["calls"], "provider": "static",
            "derivation": "resolution",
            "occurrence": {"unit": UNIT, "range": {"start": call, "end": call + 3}}
        }],
        "coverage": [{
            "language": "python", "inventory_complete": true, "identity_complete": true,
            "applicability_complete": false, "edges": [],
            "facts": [{"kind": "edges"}, {"kind": "occurrences"}]
        }],
        "documents": [{
            "identity": UNIT, "kind": "file", "unit": UNIT, "language": "python",
            "namespace": owner, "content_digest": "00000000", "name": "__init__.py",
            "file_content": SOURCE, "digest": "00000000"
        }],
        "documentation": {
            "documentation_revision": "00000000", "selection_digest": "0".repeat(64),
            "sources": [], "blocks": [], "links": [], "references": [],
            "unresolved_references": [], "warnings": [],
            "coverage": rift_protocol::documentation::DocumentationCoverage::default()
        }
    }))
    .expect("fixture publication");
    refresh_digests(&mut publication);
    publication
}

fn refresh_digests(publication: &mut PackagePublication) {
    for unit in &mut publication.units {
        unit.digest = record_digest(unit).expect("unit digest");
    }
    for declaration in &mut publication.declarations {
        declaration.digest = record_digest(declaration).expect("declaration digest");
    }
    for document in &mut publication.documents {
        document.digest = record_digest(document).expect("document digest");
    }
}

fn edge(to: &str, occurrence: Option<(&str, u64)>) -> rift_protocol::index::StoredEdge {
    let mut edge = json!({
        "from": LEAF, "to": to, "kind": "calls", "kinds": ["calls"], "provider": "static",
        "derivation": "resolution"
    });
    if let Some((unit, start)) = occurrence {
        edge["occurrence"] = json!({"unit": unit, "range": {"start": start, "end": start + 1}});
    }
    serde_json::from_value(edge).expect("fixture edge")
}

fn with_other_unit(publication: &mut PackagePublication) {
    publication.units.push(
        serde_json::from_value(json!({
            "unit": OTHER_UNIT, "path": "demo/other.py", "language": "python",
            "content_digest": "00000000", "file_digest": captured_key(OTHER_SOURCE),
            "source": OTHER_SOURCE, "source_complete": true,
            "digest": "00000000"
        }))
        .expect("second unit"),
    );
    refresh_digests(publication);
}

fn compact(bytes: &str) -> Value {
    serde_json::from_str(bytes).expect("record form")
}

/// Seals a changed unit record again, so a reader meets the change rather than its digest.
fn reseal(unit: &mut Value) {
    unit["digest"] = json!(record_digest(unit).expect("unit digest").0);
}

fn refusal(frame: &Value) -> String {
    let rendered = rift_protocol::canonical::canonical_json(frame).expect("frame");
    decode_package_publication(rendered.as_bytes())
        .expect_err("changed record form")
        .to_string()
}

#[test]
fn package_records_restore_unit_paths_origins_and_source() {
    let expected = publication();
    let bytes = encode_package_publication(&expected).expect("write publication");
    let frame = compact(&bytes);
    let unit = &frame["records"]["units"][0];
    assert_eq!(unit["base"], "python/demo");
    assert!(unit.get("unit").is_none());
    assert_eq!(unit["declarations"][0]["symbol"], ".");
    assert!(unit["declarations"][0].get("origin").is_none());
    assert!(unit["declarations"][0].get("source").is_none());
    assert_eq!(unit["edges"][0]["from"], ".#leaf");
    assert_eq!(unit["edges"][0]["to"], "python/builtins#len");
    assert_eq!(unit["documents"][0]["kind"], "file");
    assert!(unit["documents"][0].get("identity").is_none());
    assert_eq!(unit["documents"][0]["file_content_from_unit"], true);
    assert_eq!(frame["records"]["objects"][1]["id"], "python/demo#leaf");
    assert_eq!(frame["records"]["objects"][1]["container"], "python/demo");
    assert!(frame["records"]["objects"][1].get("origin").is_some());
    assert!(frame["records"]["objects"][0].get("origin").is_none());
    let actual = decode_package_publication(bytes.as_bytes()).expect("restore publication");
    assert_eq!(actual, expected);
    assert_eq!(
        encode_package_publication(&actual).expect("write restored rows"),
        bytes
    );
}

#[test]
fn package_records_round_trip_every_symbol_form() {
    let mut expected = publication();
    with_other_unit(&mut expected);
    let call = u64::try_from(SOURCE.find("len").expect("call")).expect("offset");
    expected.edges = vec![
        edge(EXTERNAL, Some((UNIT, call))),
        edge(INNER, Some((UNIT, 1))),
        edge(INNER_ITEM, Some((UNIT, 2))),
        edge(OTHER, Some((UNIT, 3))),
        edge(OTHER, None),
        edge(LEAF, Some((OTHER_UNIT, 0))),
    ];
    expected
        .edges
        .sort_by(rift_protocol::index::StoredEdge::stored_order);
    expected.occurrences = vec![
        serde_json::from_value(json!({
            "symbol": INNER, "unit": UNIT, "range": {"start": 4, "end": 8}
        }))
        .expect("occurrence"),
    ];
    let bytes = encode_package_publication(&expected).expect("write publication");
    let frame = compact(&bytes);
    let unit = &frame["records"]["units"][0];
    let targets: Vec<_> = unit["edges"]
        .as_array()
        .expect("unit edges")
        .iter()
        .map(|edge| edge["to"].as_str().expect("target").to_owned())
        .collect();
    for written in [
        "python/builtins#len",
        "./inner",
        "./inner#item",
        "python/other#helper",
    ] {
        assert!(
            targets.iter().any(|target| target == written),
            "{targets:?}"
        );
    }
    assert_eq!(unit["occurrences"][0]["symbol"], "./inner");
    assert_eq!(frame["records"]["edges"][0]["from"], "python/demo#leaf");
    assert_eq!(frame["records"]["edges"][0]["to"], "python/other#helper");
    let other = &frame["records"]["units"][1];
    assert!(other.get("base").is_none());
    assert_eq!(other["edges"][0]["from"], "python/demo#leaf");
    assert_eq!(
        decode_package_publication(bytes.as_bytes()).expect("restore publication"),
        expected
    );
}

#[test]
fn package_records_keep_the_stored_edge_order_across_units() {
    let mut expected = publication();
    with_other_unit(&mut expected);
    // Under the stored order these interleave the top level and both units, while the
    // record form groups them by unit.
    expected.edges = vec![
        edge(EXTERNAL, Some((UNIT, 0))),
        edge(EXTERNAL, Some((OTHER_UNIT, 0))),
        edge(INNER, None),
        edge(INNER, Some((OTHER_UNIT, 1))),
        edge(OTHER, Some((UNIT, 2))),
    ];
    assert!(
        expected
            .edges
            .is_sorted_by(|left, right| left.stored_order(right).is_le())
    );
    let bytes = encode_package_publication(&expected).expect("write publication");
    assert_eq!(
        decode_package_publication(bytes.as_bytes()).expect("restore publication"),
        expected
    );

    expected.edges.swap(0, 4);
    let refusal = encode_package_publication(&expected).expect_err("edges out of order");
    assert!(
        refusal.to_string().contains("out of their stored order"),
        "{refusal}"
    );
}

#[test]
fn package_records_preserve_explicit_cuts_and_unit_origin() {
    let mut expected = publication();
    expected.units[0].source_complete = false;
    expected.documents[0].file_content = None;
    for declaration in &mut expected.declarations {
        declaration.origin.source_kind = rift_protocol::read::SourceKind::Generated;
    }
    refresh_digests(&mut expected);
    let bytes = encode_package_publication(&expected).expect("write publication");
    let frame = compact(&bytes);
    let unit = &frame["records"]["units"][0];
    assert_eq!(unit["origin"]["source_kind"], "generated");
    assert!(unit["declarations"][0].get("origin").is_none());
    assert_eq!(unit["declarations"][0]["source"], SOURCE);
    assert!(unit["documents"][0].get("file_content_from_unit").is_none());
    assert_eq!(
        decode_package_publication(bytes.as_bytes()).expect("restore publication"),
        expected
    );
}

#[test]
fn package_records_preserve_a_foreign_or_custom_unit_identity() {
    for id in [
        "rift://source?namespace=pypi&package=companion&path=demo/__init__.py",
        "rift://source?namespace=local&path=demo/__init__.py",
    ] {
        let mut expected = publication();
        expected.units[0].unit =
            rift_protocol::identity::SourceAddress::parse(id).expect("source address");
        for declaration in &mut expected.declarations {
            declaration.unit =
                rift_protocol::identity::SourceAddress::parse(id).expect("source address");
        }
        expected.documents[0].identity = id.into();
        expected.documents[0].unit =
            rift_protocol::identity::SourceAddress::parse(id).expect("source address");
        expected.edges[0]
            .occurrence
            .as_mut()
            .expect("source occurrence")
            .unit = rift_protocol::identity::SourceAddress::parse(id).expect("source address");
        refresh_digests(&mut expected);
        let bytes = encode_package_publication(&expected).expect("write publication");
        assert_eq!(compact(&bytes)["records"]["units"][0]["unit"], id);
        assert_eq!(
            decode_package_publication(bytes.as_bytes()).expect("restore publication"),
            expected
        );

        expected.units[0].path.0 = "another.py".into();
        assert!(encode_package_publication(&expected).is_err());
    }
}

#[test]
fn package_records_keep_file_document_identities_under_one_unit() {
    let mut expected = publication();
    let cell = |ordinal: u32, content: &str| {
        let mut document = expected.documents[0].clone();
        document.identity = format!("\u{1f}documentation-cell/demo#chunk/{ordinal}");
        document.file_content = Some(content.to_owned());
        document
    };
    let cells = [cell(0, "# Guide\n"), cell(1, "leaf()\n")];
    expected.documents.extend(cells);
    expected
        .documents
        .sort_by(|left, right| (left.kind, &left.identity).cmp(&(right.kind, &right.identity)));
    refresh_digests(&mut expected);
    let bytes = encode_package_publication(&expected).expect("write publication");
    let frame = compact(&bytes);
    let documents = frame["records"]["units"][0]["documents"]
        .as_array()
        .expect("unit documents");
    assert_eq!(documents.len(), 3);
    assert!(
        documents
            .iter()
            .any(|document| document["identity"] == "\u{1f}documentation-cell/demo#chunk/1")
    );
    assert_eq!(
        decode_package_publication(bytes.as_bytes()).expect("restore publication"),
        expected
    );
}

#[test]
fn package_records_check_header_counts_before_decoding_rows() {
    let bytes = encode_package_publication(&publication()).expect("encode fixture");
    assert!(bytes.starts_with("{\"header\":{"));
    let mut frame = compact(&bytes);
    frame["header"]["counts"]["units"] = json!(rift_protocol::index::PACKAGE_UNITS_CEILING + 1);
    frame["records"] = json!(false);
    let refusal = refusal(&frame);
    assert!(
        refusal.contains("publication record counts exceed their bounds"),
        "{refusal}"
    );
}

#[test]
fn package_records_refuse_modified_unit_content() {
    let bytes = encode_package_publication(&publication()).expect("encode fixture");
    let mut frame = compact(&bytes);
    frame["records"]["units"][0]["source"] = json!(SOURCE.replace("len", "min"));
    let modified = rift_protocol::canonical::canonical_json(&frame).expect("modified frame");
    assert_eq!(modified.len(), bytes.len());
    let refusal = decode_package_publication(modified.as_bytes())
        .expect_err("digest differs")
        .to_string();
    assert!(
        refusal.contains("publication record digest differs"),
        "{refusal}"
    );
}

#[test]
fn package_records_refuse_rows_their_unit_cannot_restore() {
    let bytes = encode_package_publication(&publication()).expect("encode fixture");
    let frame = compact(&bytes);
    let changed = |change: fn(&mut Value)| {
        let mut frame = frame.clone();
        change(&mut frame["records"]["units"][0]);
        reseal(&mut frame["records"]["units"][0]);
        refusal(&frame)
    };

    let unbased = changed(|unit| {
        unit.as_object_mut().expect("unit").remove("base");
    });
    assert!(
        unbased.contains("unit-relative symbol has no base"),
        "{unbased}"
    );
    let refused: [fn(&mut Value); 6] = [
        |unit| unit["declarations"][1]["symbol"] = json!(".x"),
        |unit| unit["base"] = json!(MODULE),
        |unit| unit["base"] = json!("rift://symbol/python/other"),
        |unit| unit["documents"][0]["file_content_from_unit"] = json!(false),
        |unit| unit["declarations"][0]["unit"] = json!(UNIT),
        |unit| unit["unit"] = json!(UNIT),
    ];
    for change in refused {
        changed(change);
    }

    let mut moved = frame.clone();
    let mut loose = moved["records"]["units"][0]["edges"][0].clone();
    loose["from"] = json!("python/demo#leaf");
    moved["records"]["edges"] = json!([loose]);
    moved["records"]["units"][0]
        .as_object_mut()
        .expect("unit")
        .remove("edges");
    reseal(&mut moved["records"]["units"][0]);
    let moved = refusal(&moved);
    assert!(
        moved.contains("top-level edge has a source occurrence"),
        "{moved}"
    );
}

#[test]
fn package_records_keep_unit_bytes_across_release_only_changes() {
    let mut original = publication();
    let target_source = rift_protocol::read::SourceUnitSpan {
        unit: original.units[0].unit.clone(),
        range: original.declarations[1].range.clone(),
    };
    let mut own_edge = edge(LEAF, Some((UNIT, 0)));
    own_edge.target_source = Some(target_source.clone());
    own_edge.target_revision = Some(original.revision.clone());
    original.edges.push(own_edge);
    let foreign = rift_protocol::revision::Revision::parse("rift://revision/stdlib/cpython@3.12.0")
        .expect("foreign runtime release");
    original.edges[0].target_revision = Some(foreign.clone());
    original
        .edges
        .sort_by(rift_protocol::index::StoredEdge::stored_order);
    original
        .occurrences
        .push(rift_protocol::index::PackageOccurrence {
            symbol: original.declarations[1].symbol.clone(),
            unit: original.units[0].unit.clone(),
            range: rift_protocol::read::TextRange { start: 0, end: 3 },
            target_source: Some(target_source),
            target_revision: Some(original.revision.clone()),
            producer: None,
        });

    let mut next = original.clone();
    next.revision = rift_protocol::revision::Revision::release(&next.namespace, "2.0.0")
        .expect("next package release");
    for origin in next
        .declarations
        .iter_mut()
        .map(|declaration| &mut declaration.origin)
        .chain(next.objects.iter_mut().map(|symbol| &mut symbol.origin))
    {
        if let Some(package) = &mut origin.package {
            package.version = "2.0.0".into();
        }
    }
    for edge in &mut next.edges {
        if edge.target_revision.as_ref() == Some(&original.revision) {
            edge.target_revision = Some(next.revision.clone());
        }
    }
    next.occurrences[0].target_revision = Some(next.revision.clone());
    refresh_digests(&mut next);
    assert_ne!(original.declarations[0].digest, next.declarations[0].digest);
    let encode = |publication: &PackagePublication| {
        let bytes = encode_package_publication(publication).expect("encode fixture release");
        let decoded =
            decode_package_publication(bytes.as_bytes()).expect("restore target precision");
        assert_eq!(&decoded, publication);
        compact(&bytes)
    };
    let left = encode(&original);
    let right = encode(&next);
    assert_ne!(left["header"]["revision"], right["header"]["revision"]);
    assert_eq!(left["records"]["units"], right["records"]["units"]);
    let unit = &right["records"]["units"][0];
    assert_eq!(unit["occurrences"][0]["target_revision"], "publication");
    assert!(
        unit["edges"]
            .as_array()
            .expect("edges")
            .iter()
            .any(|edge| { edge["target_revision"] == foreign.to_string() })
    );
}

#[test]
fn package_records_conform_to_the_publication_schema() {
    let bytes = encode_package_publication(&publication()).expect("encode fixture");
    let frame = compact(&bytes);
    let schema: Value =
        serde_json::from_str(&rift_protocol::schema::package_index_schema_document())
            .expect("publication schema JSON");
    let validator = jsonschema::validator_for(&schema).expect("publication schema");
    if let Err(error) = validator.validate(&frame) {
        panic!("encoded records must follow the schema: {error}");
    }
    for (path, value) in [
        ("/records/units/0/edges/0/occurrence", json!([1, 2, 3])),
        ("/records/units/0/declarations/0/symbol", json!(".x")),
        ("/records/units/0/base", json!("rift://symbol/python/demo")),
        (
            "/records/units/0/documents/0/file_content_from_unit",
            json!(false),
        ),
    ] {
        let mut bad = frame.clone();
        *bad.pointer_mut(path).expect(path) = value;
        assert!(!validator.is_valid(&bad), "{path}");
    }
    for path in ["/header", "/records/units/0/documents/0"] {
        let mut bad = frame.clone();
        let record = bad
            .pointer_mut(path)
            .and_then(Value::as_object_mut)
            .expect(path);
        let namespace = record.remove("namespace").expect("current namespace field");
        record.insert("owner".to_owned(), namespace);
        assert!(!validator.is_valid(&bad), "{path}");
        let bytes = rift_protocol::canonical::canonical_json(&bad).expect("encode obsolete field");
        assert!(
            decode_package_publication(bytes.as_bytes()).is_err(),
            "{path}"
        );
    }
}

#[test]
fn package_records_refuse_a_file_that_is_not_the_current_shape() {
    let expected = publication();
    let flat = rift_protocol::canonical::canonical_json(&expected).expect("flat artifact");
    assert!(decode_package_publication(flat.as_bytes()).is_err());

    let encoded = encode_package_publication(&expected).expect("encode publication");
    let mut frame: Value = serde_json::from_str(&encoded).expect("record frame");
    frame["header"]
        .as_object_mut()
        .expect("header")
        .insert("unknown_field".to_owned(), json!(1));
    let bytes = rift_protocol::canonical::canonical_json(&frame).expect("encode extra field");
    assert!(decode_package_publication(bytes.as_bytes()).is_err());
}
