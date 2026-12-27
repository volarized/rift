//! The lexical tier behind one index.

use rift_core::ProjectPath;
use rift_index::LexicalIndexLimits;
use rift_ranking::{
    DocumentFields, DocumentIdentity, DocumentKind, DocumentLocation, IndexDocument, ParsedQuery,
    QueryPhase, RankingInputKind, SearchableField,
};
use rift_search::{RevisionScoped, SearchIndex};

const REVISION: &str = "rev-one";

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Fallible<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn lexical_limits() -> LexicalIndexLimits {
    LexicalIndexLimits::new(1 << 20, 4, 1_000)
}

/// One symbol document carrying a declaration name and its signature.
fn symbol(identity: &str, path: &str, name: &str, signature: &str) -> Fallible<IndexDocument> {
    let fields = DocumentFields::empty()
        .with(SearchableField::Name, name)
        .with(SearchableField::Signature, signature);
    Ok(IndexDocument::new(
        DocumentIdentity::new(identity)?,
        DocumentLocation::Project(ProjectPath::new(path)?),
        DocumentKind::Symbol,
        fields,
    ))
}

/// The file keys an apply records are what the next build compares its files against, so
/// the store answers them back unchanged, and a clear leaves none for any build to keep.
#[tokio::test]
async fn recorded_lexical_files_answer_what_an_apply_recorded_until_a_clear() -> TestResult {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::recorded_lexical_files_answer_what_an_apply_recorded_until_a_clear"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let root = tempfile::tempdir()?;
    let index = SearchIndex::open(root.path(), lexical_limits()).await?;
    let path = ProjectPath::new("src/lib.rs")?;
    let source = rift_index::LexicalSource::new(fixture_file_key_1, "");
    let change = rift_index::LexicalChange::new(vec![path.clone()], Vec::new())
        .with_recorded(vec![(path.clone(), source.clone())]);
    index
        .apply_lexical(
            &change,
            &rift_index::LexicalStamp::published(REVISION, "derivation-a"),
        )
        .await?;
    assert_eq!(
        index.recorded_lexical_files("derivation-a").await?,
        Some(rift_index::WorkspaceFileKeys::new([(path, source)]))
    );

    index.clear_lexical("derivation-a").await?;
    assert_eq!(
        index.recorded_lexical_files("derivation-a").await?,
        Some(rift_index::WorkspaceFileKeys::new([])),
        "a clear keeps the derivation stamp and records no file"
    );
    Ok(())
}

/// A ranking answers through the full-text input alone, and a query carrying no member
/// answers no input at all.
#[tokio::test]
async fn a_ranking_carries_the_full_text_input_and_an_empty_query_carries_none() -> TestResult {
    let root = tempfile::tempdir()?;
    let index = SearchIndex::open(root.path(), lexical_limits()).await?;
    let documents = vec![
        symbol("alpha", "src/alpha.rs", "parse_config", "fn parse_config()")?,
        symbol("beta", "src/beta.rs", "render_page", "fn render_page()")?,
    ];
    index.replace_lexical(&documents, REVISION).await?;

    let query = ParsedQuery::parse("parse_config")?;
    let RevisionScoped::Matched(ranking) =
        index.rank(REVISION, &query, QueryPhase::Precise).await?
    else {
        return Err("the stamped tree must answer".into());
    };
    let kinds: Vec<_> = ranking
        .inputs()
        .iter()
        .map(rift_ranking::RankingInput::kind)
        .collect();
    assert_eq!(kinds, vec![RankingInputKind::Lexical]);

    let empty = ParsedQuery::parse("-- ...")?;
    let RevisionScoped::Matched(ranking) =
        index.rank(REVISION, &empty, QueryPhase::Precise).await?
    else {
        return Err("the stamped tree must answer".into());
    };
    assert!(ranking.inputs().is_empty());
    Ok(())
}
