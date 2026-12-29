//! References read from the names written in a declaration, each by its definition.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use lsp_types::{Location, Range};
use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_index::IndexedFile;
use rift_lsp::{EngineSession, LineIndex, PositionEncoding};
use rift_protocol::read::{EdgeProvider, ReadWarning, SymbolAddress};

use super::super::{ReferenceDefinitions, ReferenceMapping, edge_enclosing_symbol, reference_key};
use super::InventoryReport;
use crate::ReadService;

/// One name an engine is asked for the definition of.
#[derive(Clone, Debug)]
pub(super) struct Name {
    utf8: Range,
    utf16: Range,
}

/// The names an engine defined, and how many it could not be asked about.
#[derive(Debug, Default)]
pub(super) struct Answer {
    defined: Vec<Location>,
    unasked: usize,
}

/// The names `file` writes in the declarations of `owners`. A name in a declaration inside
/// another belongs to the inner one, as the place of a reference does.
pub(super) fn written(
    reads: &ReadService,
    file: &IndexedFile,
    owners: &BTreeSet<SymbolAddress>,
) -> Result<Vec<Name>, RiftError> {
    let Some(document) = reads.index().syntax(file.path())? else {
        return Ok(Vec::new());
    };
    let lines = LineIndex::new(file.source());
    let mut names = Vec::new();
    // Neighbors mostly stand in one declaration, whose address is read once.
    let mut last = None;
    for name in document.written_names(file.source()) {
        let declaration = file
            .enclosing_symbol(name.start, name.end)
            .map(std::ptr::from_ref);
        let owned = match last {
            Some((held, owned)) if held == declaration => owned,
            _ => edge_enclosing_symbol(reads, file, name.start, name.end)?
                .is_some_and(|owner| owners.contains(&owner)),
        };
        last = Some((declaration, owned));
        if !owned {
            continue;
        }
        let offset = |at: u64| usize::try_from(at).map_err(|_| super::graph_call_coverage());
        let (start, end) = (offset(name.start)?, offset(name.end)?);
        let range = |encoding| -> Result<Range, RiftError> {
            Ok(Range {
                start: lines.position(encoding, start)?,
                end: lines.position(encoding, end)?,
            })
        };
        names.push(Name {
            utf8: range(PositionEncoding::Utf8)?,
            utf16: range(PositionEncoding::Utf16)?,
        });
    }
    Ok(names)
}

/// Asks the engine for the definition of each of `names`, written in the file at `path`.
pub(super) async fn read(
    session: &mut EngineSession,
    path: &ProjectPath,
    names: &[Name],
    maximum: usize,
    report: &mut InventoryReport,
) -> Result<(), RiftError> {
    // An engine that knows no uses gives no references, whichever way they are read.
    if names.is_empty() || !session.capabilities().references {
        return Ok(());
    }
    if !session.capabilities().definitions.definition {
        report.names.unasked = names.len();
        return Ok(());
    }
    let encoding = session.capabilities().position_encoding;
    let uri = session.root().document_uri(path)?;
    for chunk in names.chunks(maximum.clamp(1, rift_lsp::correlation::PENDING_REQUESTS_MAX)) {
        let places: Vec<_> = chunk
            .iter()
            .map(|name| {
                let range = match encoding {
                    PositionEncoding::Utf8 => name.utf8,
                    PositionEncoding::Utf16 => name.utf16,
                };
                Location::new(uri.clone(), range)
            })
            .collect();
        let requests: Vec<_> = places
            .iter()
            .map(|place| (path.clone(), place.range.start))
            .collect();
        let answers = session.definition_batch(&requests).await?;
        for (place, mut definitions) in places.into_iter().zip(answers) {
            // The empty start of a file stands for the file, which the name of a module
            // refers to, not for what is declared there.
            definitions.retain(|definition| definition.range != Range::default());
            if !definitions.is_empty() {
                let key = reference_key(&place);
                report.reference_definitions.insert(key, definitions);
                report.names.defined.push(place);
            }
        }
    }
    Ok(())
}

impl Answer {
    /// The warning of an engine that could not be asked for definitions.
    pub(super) fn warning(&self) -> Option<ReadWarning> {
        (self.unasked > 0).then(|| ReadWarning::EngineAnalysisUnavailable {
            language: None,
            detail: format!(
                "the language engine answers no definitions, so the references of {} names \
                 are missing",
                self.unasked
            ),
        })
    }

    /// The defined names by the project declaration each refers to. One that refers to a
    /// local variable or a module refers to none.
    pub(super) fn by_target(
        self,
        reads: &ReadService,
        root: &Path,
        (encoding, provider): (PositionEncoding, EdgeProvider),
        definitions: &ReferenceDefinitions,
    ) -> Result<BTreeMap<SymbolAddress, Vec<Location>>, RiftError> {
        let mut mapping = ReferenceMapping::new(reads, root, encoding, provider)?;
        let mut targets = BTreeMap::<_, Vec<_>>::new();
        for name in self.defined {
            for target in mapping.targets(definitions, &name)?.into_keys() {
                targets.entry(target).or_default().push(name.clone());
            }
        }
        Ok(targets)
    }
}
