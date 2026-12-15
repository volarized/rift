use super::WorkspaceIndex;
use rift_core::{DeclarationBinding, ProjectPath, SourceRange, SourceUnitId};
use rift_protocol::{
    context::{LocalContext, ResolverInputs},
    identity::{SourceAddress, SourceTarget},
    occurrence::StoredOccurrence,
};

pub(crate) fn owned_occurrences(index: &WorkspaceIndex) -> Vec<StoredOccurrence> {
    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=fixture&worktree=main&path=fixture.rs",
        )
        .expect("source context"),
        ResolverInputs::default(),
    )
    .expect("local context");
    index
        .occurrence_records(&context)
        .expect("occurrence records")
        .into_iter()
        .filter(|row| row.owner.is_some())
        .collect()
}

pub(crate) fn binding(source: &SourceAddress) -> DeclarationBinding {
    let path = path(source);
    let range = source.range().expect("occurrence range");
    DeclarationBinding::new(
        SourceUnitId::for_project(&ProjectPath::new(path).expect("project path"))
            .expect("source unit"),
        SourceRange::new(range.start, range.end).expect("nonempty occurrence"),
    )
}

pub(crate) fn owner(row: &StoredOccurrence) -> &rift_protocol::identity::SymbolAddress {
    &row.owner
        .as_ref()
        .expect("occurrence owner")
        .candidate
        .owner
}

pub(crate) fn path(source: &SourceAddress) -> &str {
    let SourceTarget::Path(path) = source.target() else {
        panic!("expected a located occurrence: {source}");
    };
    path
}
