use rift_analysis::{
    ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageImportRoot,
    PackageImportRootOrigin, PackageSource,
};
use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use std::cell::Cell;

use rift_error::RiftError;
use rift_protocol::index::{EdgeCoverage, PackagePublication};
use rift_protocol::producer::{FactKind, FactProducer, ProducerFacts};
use rift_protocol::read::{EdgeKind, Language, PackageIdentity, SourceAddress};
use rift_syntax::{ByteRange, SyntaxLimits, SyntaxMatch};
use serde_json::{Value, json};

use super::{
    ExtractionInput, FactExtractor, PublicationSyntax, accept_extracted_facts,
    accept_producer_facts,
};
use crate::located_syntax_element::SyntaxAddress;

const SOURCE: &str =
    "def echo(value):\n    return value\n\ndef shout(value):\n    return echo(value)\n";
const ECHO: &str = "rift://symbol/python/click/core#echo";
const MODULE: &str = "rift://symbol/python/click/core";
const SHOUT: &str = "rift://symbol/python/click/core#shout";
/// A plain-text unit, which no syntax provider parses.
const NOTES: &str = "echo returns its value\n";
/// The `echo` call inside `shout`.
const CALL: (u64, u64) = (64, 68);

fn python() -> Language {
    Language {
        name: "python".to_owned(),
        dialect: None,
    }
}

fn click() -> PackagePublication {
    let package = PackageIdentity {
        manager: "pypi".to_owned(),
        registry: "pypi.org".to_owned(),
        name: "click".to_owned(),
        version: "8.3.3".to_owned(),
    };
    let owner = package.namespace().expect("canonical package");
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Dependency { package }),
        SourceKind::Authored,
    )
    .expect("authored package");
    let path = ProjectPath::new("click/core.py".to_owned()).expect("package path");
    let notes = ProjectPath::new("click/notes.txt".to_owned()).expect("notes path");
    let captured = tempfile::NamedTempFile::new().expect("notes fixture");
    std::fs::write(captured.path(), NOTES).expect("notes bytes");
    let digest =
        rift_core::FileDigest::of_identity(rift_protocol::file_identity::FileIdentity::Stat(
            rift_protocol::file_identity::FileStat::of(
                &captured.as_file().metadata().expect("notes stat"),
            ),
        ));
    let sources = [
        PackageSource::new(&path, SOURCE),
        PackageSource::new(&notes, NOTES).with_identity(digest),
    ];
    let roots = [PackageImportRoot::new(
        None,
        vec!["click".to_owned()],
        PackageImportRootOrigin::Wheel,
    )
    .expect("import root")];
    let language = python();
    let limits = ExactPackageLimits::new(
        2,
        u64::try_from(SOURCE.len() + NOTES.len()).expect("length"),
    );
    let input = ExactPackageInput::new(&owner, &language, &origin, &sources, limits)
        .expect("bounded input")
        .with_import_roots(&roots)
        .expect("accepted placement");
    PackageAnalyzer::analyze(input, 1)
        .expect("analyzed package")
        .publication()
        .clone()
}

fn unit(publication: &PackagePublication) -> SourceAddress {
    publication.units[0].unit.clone()
}

fn facts(publication: &PackagePublication, body: Value) -> ProducerFacts {
    let mut facts = json!({
        "producer": {"name": "demo-indexer", "revision": "0.6.1"},
        "language": "python",
        "kinds": ["edges", "occurrences"],
    });
    let Value::Object(lists) = body else {
        panic!("fact lists must be an object: {body}");
    };
    for (key, value) in lists {
        facts[key] = value;
    }
    let text = facts
        .to_string()
        .replace("TEXT_UNIT", publication.units[1].unit.as_str())
        .replace("UNIT", publication.units[0].unit.as_str());
    serde_json::from_str(&text).expect("producer facts")
}

fn call_facts(publication: &PackagePublication) -> ProducerFacts {
    facts(
        publication,
        json!({
            "edges": [{
                "kind": "call",
                "kinds": ["calls"],
                "to": ECHO,
                "occurrence": {"unit": "UNIT", "range": {"start": CALL.0, "end": CALL.1}},
                "provider": "static", "derivation": "resolution",
            }, {
                "from": SHOUT,
                "kind": "reference",
                "kinds": ["references"],
                "to": ECHO,
                "provider": "static", "derivation": "heuristic",
                "confidence": 0.5,
            }],
            "occurrences": [{
                "symbol": ECHO,
                "unit": "UNIT",
                "range": {"start": CALL.0, "end": CALL.1},
            }, {
                "symbol": ECHO,
                "unit": "UNIT",
                "range": {"start": 4, "end": 8},
            }],
        }),
    )
}

fn refusal(publication: PackagePublication, facts: ProducerFacts) -> String {
    accept_producer_facts(publication, facts, SyntaxLimits::default())
        .expect_err("refused facts")
        .to_string()
}

#[test]
fn a_range_resolves_to_its_place_inside_the_enclosing_declaration() {
    let publication = click();
    let mut syntax_elements = PublicationSyntax::new(&publication, SyntaxLimits::default());
    let call = ByteRange {
        start: CALL.0,
        end: CALL.1,
    };
    let located = syntax_elements
        .syntax_element_at(&unit(&publication), call, SyntaxMatch::Exact)
        .expect("resolved call");
    assert_eq!(located.range, call);
    assert!(
        matches!(
            &located.address,
            SyntaxAddress::Contribution { symbol, index, .. } if symbol.as_str() == SHOUT && *index > 0
        ),
        "{located:?}"
    );
    let echo = syntax_elements
        .syntax_element_at(
            &unit(&publication),
            ByteRange { start: 0, end: 16 },
            SyntaxMatch::Enclosing,
        )
        .expect("resolved declaration");
    assert!(
        matches!(&echo.address, SyntaxAddress::Contribution { symbol, index: 0, .. } if symbol.as_str() == ECHO),
        "{echo:?}"
    );
    let between = syntax_elements
        .syntax_element_at(
            &unit(&publication),
            ByteRange { start: 34, end: 35 },
            SyntaxMatch::Enclosing,
        )
        .expect("resolved module");
    assert!(
        matches!(&between.address, SyntaxAddress::Contribution { symbol, index: 0, .. } if symbol.as_str() == MODULE),
        "{between:?}"
    );
    let text_unit = publication
        .units
        .iter()
        .find(|record| record.unit.as_str().ends_with("notes.txt"))
        .map(|record| record.unit.clone())
        .expect("notes unit");
    let file = syntax_elements
        .syntax_element_at(
            &text_unit,
            ByteRange { start: 0, end: 4 },
            SyntaxMatch::Enclosing,
        )
        .expect("a text unit answers its file syntax element");
    assert_eq!(file.address, SyntaxAddress::Unit { index: 0 });
    assert!(
        format!("{syntax_elements:?}").contains("units_parsed: 2"),
        "{syntax_elements:?}"
    );
}

#[test]
fn a_range_that_resolves_to_nothing_is_refused() {
    let publication = click();
    let mut syntax_elements = PublicationSyntax::new(&publication, SyntaxLimits::default());
    let past = u64::try_from(SOURCE.len()).expect("length") + 1;
    let outside = syntax_elements
        .syntax_element_at(
            &unit(&publication),
            ByteRange {
                start: 0,
                end: past,
            },
            SyntaxMatch::Enclosing,
        )
        .expect_err("range past the unit");
    assert!(
        outside
            .to_string()
            .contains("resolves to no syntax element of its source unit"),
        "{outside}"
    );
    let missing = SourceAddress::parse(&format!("{}.missing", unit(&publication).as_str()))
        .expect("source address");
    let absent = syntax_elements
        .syntax_element_at(
            &missing,
            ByteRange { start: 0, end: 1 },
            SyntaxMatch::Enclosing,
        )
        .expect_err("unit the publication does not carry");
    assert!(absent.to_string().contains(".missing"), "{absent}");
    let mut cut = publication.clone();
    cut.units[0].source_complete = false;
    let mut syntax_elements = PublicationSyntax::new(&cut, SyntaxLimits::default());
    assert!(
        syntax_elements
            .syntax_element_at(
                &unit(&cut),
                ByteRange { start: 0, end: 1 },
                SyntaxMatch::Enclosing
            )
            .is_err(),
        "a cut source resolves nothing"
    );
}

#[test]
fn producer_facts_enter_the_publication_under_their_producer() {
    let publication = click();
    let before = publication.edges.len();
    let facts = call_facts(&publication);
    let producer = facts.producer.clone();
    let accepted =
        accept_producer_facts(publication, facts, SyntaxLimits::default()).expect("accepted");
    assert_eq!(accepted.edges.len(), before + 2);
    let added = accepted
        .edges
        .iter()
        .filter(|edge| edge.producer.is_some())
        .collect::<Vec<_>>();
    assert_eq!(added.len(), 2);
    assert_eq!(
        added[0].from.as_str(),
        SHOUT,
        "range resolved to its declaration"
    );
    assert_eq!(added[1].from.as_str(), SHOUT, "a named symbol is kept");
    assert!(
        added
            .iter()
            .all(|edge| edge.producer.as_ref() == Some(&producer))
    );
    let ranges = accepted
        .occurrences
        .iter()
        .filter(|occurrence| occurrence.producer.is_some())
        .map(|occurrence| (occurrence.range.start, occurrence.range.end))
        .collect::<Vec<_>>();
    assert_eq!(
        ranges,
        [(4, 8), CALL],
        "occurrences in unit and range order"
    );
    assert!(
        accepted
            .occurrences
            .iter()
            .filter(|occurrence| occurrence.producer.is_some())
            .all(|occurrence| occurrence.producer.as_ref() == Some(&producer))
    );
    let coverage = &accepted.coverage[0];
    assert!(coverage.covers(FactKind::Edges, None));
    assert!(coverage.covers(FactKind::Edges, Some(&producer)));
    assert!(coverage.covers(FactKind::Occurrences, Some(&producer)));
    accepted.validate_facts().expect("facts agree");
    let wire = serde_json::to_string(&accepted).expect("serialize");
    let read: PackagePublication = serde_json::from_str(&wire).expect("deserialize");
    assert_eq!(read, accepted);
}

#[test]
fn test_edge_occurrences_keep_independent_producers_for_the_same_source_range() {
    let publication = click();
    let facts = call_facts(&publication);
    let producer = facts.producer.clone();
    let accepted = accept_producer_facts(publication, facts, SyntaxLimits::default())
        .expect("accepted edge facts");
    let observations = accepted
        .occurrences
        .iter()
        .filter(|occurrence| {
            (occurrence.range.start, occurrence.range.end) == CALL
                && occurrence.symbol.as_str() == ECHO
        })
        .map(|occurrence| occurrence.producer.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(observations, [None, Some(&producer)]);
    accepted
        .validate_facts()
        .expect("independent producer facts");
}

#[test]
fn producer_facts_naming_a_symbol_keep_it_and_still_resolve_their_range() {
    let publication = click();
    let facts = facts(
        &publication,
        json!({
            "kinds": ["edges"],
            "edges": [{
                "from": SHOUT,
                "kind": "call",
                "kinds": ["calls"],
                "to": ECHO,
                "occurrence": {"unit": "UNIT", "range": {"start": 0, "end": 200}},
                "provider": "static", "derivation": "resolution",
            }],
        }),
    );
    assert!(refusal(publication, facts).contains("resolves to no syntax element"));
    let publication = click();
    let edge_occurrences = publication.occurrences.clone();
    let covered_only = facts_with_kinds(&publication, &["occurrences"]);
    let accepted = accept_producer_facts(publication, covered_only, SyntaxLimits::default())
        .expect("a covered kind without facts");
    assert_eq!(accepted.occurrences, edge_occurrences);
    assert!(accepted.coverage[0].covers(FactKind::Occurrences, Some(&accepted_producer())));
}

fn accepted_producer() -> rift_protocol::producer::FactProducer {
    serde_json::from_value(json!({"name": "demo-indexer", "revision": "0.6.1"})).expect("producer")
}

fn facts_with_kinds(publication: &PackagePublication, kinds: &[&str]) -> ProducerFacts {
    facts(publication, json!({"kinds": kinds}))
}

#[test]
fn producer_facts_outside_their_coverage_or_address_are_refused() {
    let cases = [
        (
            json!({"language": "javascript"}),
            "field language, violation uncovered",
        ),
        (
            json!({"kinds": ["occurrences"], "edges": [{
                "from": SHOUT, "kind": "call", "kinds": ["calls"], "to": ECHO,
                "provider": "static", "derivation": "resolution",
            }]}),
            "field kinds, violation uncovered",
        ),
        (
            json!({"kinds": ["occurrences", "occurrences"]}),
            "field kinds, violation duplicate",
        ),
        (
            json!({"edges": [{
                "kind": "call", "kinds": ["calls"], "to": ECHO, "provider": "static", "derivation": "resolution",
            }]}),
            "field edges.from, violation missing",
        ),
        (
            json!({"edges": [{
                "kind": "call", "kinds": ["calls"], "to": ECHO, "provider": "static", "derivation": "resolution",
                "occurrence": {"unit": "TEXT_UNIT", "range": {"start": 0, "end": 4}},
            }]}),
            "field edges.occurrence, violation outside_declaration",
        ),
    ];
    for (body, expected) in cases {
        let publication = click();
        let facts = facts(&publication, body);
        let message = refusal(publication, facts);
        assert!(message.contains(expected), "{expected}: {message}");
    }
    let publication = click();
    let once = accept_producer_facts(
        publication,
        facts_with_kinds(&click(), &["occurrences"]),
        SyntaxLimits::default(),
    )
    .expect("first acceptance");
    let again = facts_with_kinds(&once, &["occurrences"]);
    assert!(refusal(once, again).contains("field kinds, violation duplicate"));
}

#[test]
fn producer_facts_require_their_inputs() {
    let wire = json!({
        "producer": {"name": "demo-indexer", "revision": "0.6.1"},
        "language": "python",
        "kinds": ["edges"],
    });
    let facts = serde_json::from_value::<ProducerFacts>(wire.clone()).expect("producer facts");
    assert_eq!(serde_json::to_value(facts).expect("serialize"), wire);
    for field in ["producer", "language", "kinds"] {
        let mut incomplete = wire.clone();
        incomplete.as_object_mut().expect("object").remove(field);
        assert!(serde_json::from_value::<ProducerFacts>(incomplete).is_err());
    }
}

#[test]
fn accept_producer_facts_leaves_edge_coverage_unchanged() {
    let mut publication = click();
    publication.coverage[0].edges = vec![
        EdgeCoverage {
            kind: EdgeKind::Calls,
            complete: true,
        },
        EdgeCoverage {
            kind: EdgeKind::References,
            complete: false,
        },
    ];
    let before = serde_json::to_string(&publication.coverage[0].edges).expect("before");
    let facts = call_facts(&publication);
    let accepted =
        accept_producer_facts(publication, facts, SyntaxLimits::default()).expect("accepted");
    let after = serde_json::to_string(&accepted.coverage[0].edges).expect("after");
    assert_eq!(after, before);
}

#[test]
fn producer_extensions_reach_the_stored_edge() {
    let publication = click();
    let before = publication.edges.len();
    let extension = json!({"dev.demo-indexer.precision": {
        "data": {"class": "compiler binding", "observation": 17},
    }});
    let facts = facts(
        &publication,
        json!({
            "kinds": ["edges"],
            "edges": [{
                "from": SHOUT, "kind": "call", "kinds": ["calls"], "to": ECHO,
                "provider": "static", "derivation": "resolution", "extensions": extension,
            }],
        }),
    );
    let accepted =
        accept_producer_facts(publication, facts, SyntaxLimits::default()).expect("accepted");
    assert_eq!(accepted.edges.len(), before + 1);
    let imported = accepted
        .edges
        .iter()
        .position(|edge| edge.producer.is_some())
        .expect("imported edge");
    let stored = &accepted.edges[imported];
    assert_eq!(
        serde_json::to_value(&stored.extensions).expect("extensions"),
        extension
    );
    accepted.validate_facts().expect("facts agree");
    let wire = serde_json::to_string(&accepted).expect("serialize");
    let read: PackagePublication = serde_json::from_str(&wire).expect("deserialize");
    assert_eq!(read.edges[imported].extensions, stored.extensions);
}

#[test]
fn imported_edges_do_not_depend_on_emission_order() {
    let publication = click();
    let forward = call_facts(&publication);
    let mut reversed = forward.clone();
    reversed.edges.reverse();
    let first = accept_producer_facts(publication.clone(), forward, SyntaxLimits::default())
        .expect("forward");
    let second = accept_producer_facts(publication.clone(), reversed, SyntaxLimits::default())
        .expect("reversed");
    let canonical = |accepted: &PackagePublication| {
        rift_protocol::canonical::canonical_json(accepted).expect("canonical publication")
    };
    assert_eq!(canonical(&first), canonical(&second));
    assert!(
        first
            .edges
            .is_sorted_by(|left, right| left.stored_order(right).is_le()),
        "imported edges join the built-in ones in the stored edge order"
    );
    assert!(
        publication
            .edges
            .iter()
            .all(|edge| first.edges.contains(edge)),
        "every built-in edge stays"
    );
}

/// An extractor fake: it writes one occurrence for every `echo` its units name, and records
/// how often it ran and how many units of its language and of the publication it saw.
struct DemoExtractor {
    producer: FactProducer,
    language: Language,
    written: Value,
    runs: Cell<usize>,
    seen: Cell<(usize, usize)>,
}

impl DemoExtractor {
    fn new(written: Value) -> Self {
        Self {
            producer: accepted_producer(),
            language: python(),
            written,
            runs: Cell::new(0),
            seen: Cell::new((0, 0)),
        }
    }
}

impl FactExtractor for DemoExtractor {
    fn producer(&self) -> &FactProducer {
        &self.producer
    }

    fn language(&self) -> &Language {
        &self.language
    }

    fn extract(&self, input: &ExtractionInput<'_>) -> Result<ProducerFacts, RiftError> {
        self.runs.set(self.runs.get() + 1);
        self.seen
            .set((input.units().count(), input.publication().units.len()));
        let occurrences = input
            .units()
            .flat_map(|unit| {
                unit.source.match_indices("echo").map(move |(start, _)| {
                    json!({
                        "symbol": ECHO,
                        "unit": unit.unit.as_str(),
                        "range": {"start": start, "end": start + 4},
                    })
                })
            })
            .collect::<Vec<_>>();
        let mut wire = json!({
            "producer": self.producer,
            "language": input.language().name,
            "kinds": ["occurrences"],
            "occurrences": occurrences,
        });
        let Value::Object(written) = &self.written else {
            panic!("written fields must be an object: {}", self.written);
        };
        for (key, value) in written {
            wire[key] = value.clone();
        }
        serde_json::from_value(wire).map_err(|_| super::invalid("extractor", "output"))
    }
}

#[test]
fn an_extractor_reads_its_language_units_and_its_facts_enter_the_publication() {
    let publication = click();
    let extractor = DemoExtractor::new(json!({}));
    let accepted = accept_extracted_facts(publication.clone(), &extractor, SyntaxLimits::default())
        .expect("extracted");
    assert_eq!(extractor.runs.get(), 1);
    let ranges = accepted
        .occurrences
        .iter()
        .filter(|occurrence| occurrence.producer.is_some())
        .map(|occurrence| (occurrence.range.start, occurrence.range.end))
        .collect::<Vec<_>>();
    assert_eq!(
        ranges,
        [(4, 8), CALL],
        "the notes unit is not python, so its `echo` is not read"
    );
    assert!(accepted.coverage[0].covers(FactKind::Occurrences, Some(&accepted_producer())));
    assert_eq!(extractor.seen.get(), (1, publication.units.len()));
}

#[test]
fn an_extractor_output_naming_another_producer_or_language_is_refused() {
    for (written, expected) in [
        (
            json!({"producer": {"name": "other-indexer", "revision": "1"}}),
            "field producer, violation mismatch",
        ),
        (
            json!({"language": "javascript"}),
            "field language, violation mismatch",
        ),
        (
            json!({"kinds": "edges"}),
            "field extractor, violation output",
        ),
    ] {
        let extractor = DemoExtractor::new(written);
        let error = accept_extracted_facts(click(), &extractor, SyntaxLimits::default())
            .expect_err("refused output");
        assert!(error.to_string().contains(expected), "{expected}: {error}");
    }
}

#[test]
fn an_extractor_for_an_uncovered_language_never_runs() {
    let mut extractor = DemoExtractor::new(json!({}));
    extractor.language = Language {
        name: "javascript".to_owned(),
        dialect: None,
    };
    let error = accept_extracted_facts(click(), &extractor, SyntaxLimits::default())
        .expect_err("uncovered language");
    assert!(
        error
            .to_string()
            .contains("field language, violation uncovered"),
        "{error}"
    );
    assert_eq!(extractor.runs.get(), 0);
}

#[test]
fn producer_edge_provider_survives_package_publication_storage() {
    use rift_protocol::read::EdgeProvider;
    for provider in [
        EdgeProvider::Static,
        EdgeProvider::Engine,
        EdgeProvider::Lsp,
    ] {
        let publication = click();
        let mut input = call_facts(&publication);
        for edge in &mut input.edges {
            edge.provider = provider;
        }
        let output = accept_producer_facts(publication, input, SyntaxLimits::default())
            .expect("accepted facts");
        let restored: PackagePublication =
            serde_json::from_value(serde_json::to_value(&output).expect("stored publication"))
                .expect("restored publication");
        let imported = restored
            .edges
            .iter()
            .filter(|edge| edge.producer.is_some())
            .collect::<Vec<_>>();
        assert_eq!(imported.len(), 2);
        assert!(imported.iter().all(|edge| edge.provider == provider));
    }
}

#[test]
fn producer_rows_keep_their_static_engine_lsp_order() {
    let mut publication = click();
    let mut selected = call_facts(&publication);
    let mut rows = Vec::new();
    for provider in ["lsp", "engine", "static"] {
        let mut edge = selected.edges[0].clone();
        edge.provider = serde_json::from_value(json!(provider)).expect("stored provider");
        rows.push(edge);
    }
    selected.edges = rows;
    publication = accept_producer_facts(publication, selected, SyntaxLimits::default())
        .expect("producer rows");
    let providers = publication
        .edges
        .iter()
        .filter(|edge| edge.producer.is_some())
        .map(|edge| edge.provider.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(providers, ["static", "engine", "lsp"]);
}
