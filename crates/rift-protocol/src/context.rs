//! The context argument of a read, and context selection and publication agreement.

mod answer;
mod argument;
mod local;
mod publication;
mod selection;
mod source;

pub use answer::{AnswerContext, CONTEXT_LABEL};
pub use argument::{
    CONTEXT_BYTES_MAX, CONTEXT_DESCRIPTION, CONTEXT_KEYS, MAIN_WORKTREE_NOTE, PackageUrl,
    ReadContext, Worktree,
};
pub use local::{LocalContext, ResolverInput, ResolverInputs};
pub use publication::{
    PublicationAgreement, PublicationEvidence, PublicationRead, ReadPublications,
};
pub use selection::{
    ContextOwner, ContextPin, GlobalContext, SelectedRelease, SelectionUnavailable,
};

/// Most owners, resolver inputs or publication selections retained by one read.
pub const CONTEXT_SELECTIONS_MAX: usize = 20_000;

#[cfg(test)]
mod tests;
