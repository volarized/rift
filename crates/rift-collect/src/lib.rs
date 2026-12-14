//! Incremental collection over an admitted source inventory.

#[cfg(feature = "runtime")]
mod cache;
mod compiler_bindings;
#[cfg(feature = "runtime")]
mod jvm;
mod model;
#[cfg(feature = "runtime")]
mod stdio;

#[cfg(feature = "runtime")]
pub use cache::{CollectionCache, CollectionStats};
pub use compiler_bindings::{
    CompilationBindings, CompilerClaim, CompilerOccurrenceBatch, CompilerPublication,
    DeclarationBinding,
};
#[cfg(feature = "runtime")]
pub use jvm::JvmSyntaxCollector;
pub use model::{
    Batch, ByteRange, Category, CollectionError, CollectionInput, CollectionSource, Collector,
    Coverage, Evidence, Inventory, Observation, Producer, SourceAnchor, SourceDependencies,
    SourceState,
};
#[cfg(feature = "runtime")]
pub use stdio::{StdioCollector, contract_schema};

/// Failure to admit, collect or retain a batch.
#[cfg(feature = "runtime")]
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The source inventory or collection request was invalid.
    #[error("collection input: {0}")]
    Input(String),
    /// Source or batch admission failed.
    #[error(transparent)]
    Admission(#[from] CollectionError),
    /// A language engine refused an operation.
    #[error(transparent)]
    Engine(#[from] rift_error::RiftError),
    /// A producer returned an invalid or unsupported protocol message.
    #[error("collector protocol: {0}")]
    Protocol(String),
    /// A producer failed to finish within the request deadline.
    #[error("collector exceeded its request deadline")]
    Deadline,
    /// Operating system I/O failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A message or retained batch could not be encoded or decoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A durable checkpoint could not be read or written.
    #[error(transparent)]
    Cache(#[from] toasty::Error),
}
