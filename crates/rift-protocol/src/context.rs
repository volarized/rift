//! Context selection and publication agreement for one read.

mod local;
mod publication;
mod selection;
mod source;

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
