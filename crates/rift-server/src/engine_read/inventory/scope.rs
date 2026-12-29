//! What an engine has to be asked about for the edges of one address.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_index::IndexedFile;
use rift_protocol::identity::{SourceNamespace, SourceTarget};
use rift_protocol::language::ShippedLanguage;
use rift_protocol::read::{EdgeKind, Language, SymbolAddress, SymbolKind, TraversalDirection};

use crate::traversal::graph_bindings;
use crate::{EnginePool, ReadService};

/// What an engine is asked about for the edges of one kind at one address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EngineInventoryScope {
    /// No engine answer can hold such an edge.
    Nothing,
    /// The declarations of the address name every such edge.
    Address,
    /// The address is a type of the project. The Rust and Java declarations that can have one
    /// are those [`ReadService::engine_incoming_files`] reads.
    Naming {
        /// Whether a declaration of another language can have one. Such a declaration can
        /// leave its type out, so each of them is asked about.
        inferring: bool,
    },
    /// Each declaration of the project can name one.
    Project,
}

/// Whether code in `language` writes the name of everything it refers to.
///
/// Kotlin calls a function without its name: `a + b` calls `plus`, `x in y` calls `contains`.
pub(super) fn names_every_use(language: &Language) -> bool {
    !matches!(
        ShippedLanguage::of(language),
        Some(ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript)
    )
}

impl ReadService {
    /// What `engines` have to be asked about for the edges of `kind` that leave `address`
    /// (`Out`), or that reach it (`In`).
    ///
    /// # Errors
    /// Returns an identity, declaration coverage or captured edge failure.
    pub fn engine_inventory_scope(
        &self,
        address: &SymbolAddress,
        (kind, direction): (EdgeKind, TraversalDirection),
        engines: &EnginePool,
    ) -> Result<EngineInventoryScope, RiftError> {
        let references = kind == EdgeKind::References;
        if direction == TraversalDirection::Out && !references {
            return Ok(EngineInventoryScope::Address);
        }
        let typed = matches!(
            kind,
            EdgeKind::Extends | EdgeKind::Implements | EdgeKind::HasType
        );
        if direction == TraversalDirection::In && !typed {
            return Ok(EngineInventoryScope::Project);
        }
        let files = self.declaring_files(std::slice::from_ref(address))?;
        if direction == TraversalDirection::Out {
            let served = |file: &&IndexedFile| {
                let language = file.syntax().language();
                engines.engine_for(language).is_some()
            };
            let names_all = |file: &&IndexedFile| names_every_use(file.syntax().language());
            return Ok(if files.is_empty() {
                EngineInventoryScope::Nothing
            } else if files.iter().all(served) && files.iter().all(names_all) {
                EngineInventoryScope::Address
            } else {
                // The engine of another language can name uses in a file no engine serves.
                EngineInventoryScope::Project
            });
        }
        // Each of these edges ends at a type. An address the project does not declare can be
        // a type of a dependency.
        let is_type = |declaration: &rift_index::SymbolMatch<'_>| {
            declaration.symbol.kinds.contains(&SymbolKind::Type)
        };
        Ok(if files.is_empty() {
            EngineInventoryScope::Project
        } else if graph_bindings(self.index(), address)?.iter().any(is_type) {
            // No declaration of another language reaches a type of Rust, and only those of
            // Kotlin reach one of Java.
            let is_kotlin = |file: &IndexedFile| {
                matches!(
                    ShippedLanguage::of(file.syntax().language()),
                    Some(ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript)
                )
            };
            EngineInventoryScope::Naming {
                inferring: match ShippedLanguage::of(&address.language()) {
                    Some(ShippedLanguage::Rust) => false,
                    Some(ShippedLanguage::Java) => self.index().files().any(is_kotlin),
                    _ => true,
                },
            }
        } else {
            EngineInventoryScope::Nothing
        })
    }

    /// The project files with code of `addresses`: those that declare one of them, and for a
    /// module those whose code outside every declaration it owns.
    pub(super) fn declaring_files(
        &self,
        addresses: &[SymbolAddress],
    ) -> Result<Vec<&IndexedFile>, RiftError> {
        let mut files = BTreeMap::new();
        for address in addresses {
            for declaration in graph_bindings(self.index(), address)? {
                files.insert(declaration.file.path().clone(), declaration.file);
            }
            if !address.path().declarations().is_empty() {
                continue;
            }
            // The records name a module's file also when it holds no use.
            let asked = BTreeSet::from([address.clone()]);
            let read = self.adjacent_uses(&asked, TraversalDirection::Out)?;
            for record in read.values().flat_map(|uses| uses.records()) {
                let (SourceNamespace::Local, SourceTarget::Path(path)) =
                    (record.source.namespace(), record.source.target())
                else {
                    continue;
                };
                let path = ProjectPath::new(path)?;
                if let Some(file) = self.index().file(&path) {
                    files.insert(path, file);
                }
            }
        }
        Ok(files.into_values().collect())
    }
}
