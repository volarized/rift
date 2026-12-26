//! Return-type owners rebound from a checked complete Rust source set.

use rift_syntax::ShippedLanguage;
use std::collections::BTreeMap;
use std::mem::{size_of, size_of_val};
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_syntax::ByteRange;

use super::{CallableReturn, File, Namespaces, ReadCrate, Target, Work};

// Return owners share the overall replay budget with primary and namespace tables.
const RETAINED_BYTES_MAX: usize = 2 * 1024 * 1024;

/// Physical endpoint ordinals from one accepted Rust file sequence.
#[derive(Debug)]
struct Row {
    file: u32,
    name: ByteRange,
    owner_file: u32,
    owner_symbol: u32,
    written: ByteRange,
    ended: Ended,
}

/// The crate a declared type resolves in, among those that compile the owner's file.
#[derive(Debug, Clone, Copy)]
enum Ended {
    /// The crate that reads the declared type.
    Reader,
    /// The own crate of the owner's file.
    Own,
    /// The crate at this position among the crate contexts of the owner's file.
    Context(u32),
}

#[derive(Debug)]
pub(in crate::static_resolution) struct PreparedReturns {
    rows: Box<[Row]>,
    file_count: usize,
    used: usize,
}

impl PreparedReturns {
    pub(super) fn prepare<'source>(
        namespaces: &mut Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        previous: Option<&Arc<Self>>,
        capture: bool,
    ) -> (Option<Arc<Self>>, bool) {
        let before = work.used;
        if let Some(previous) = previous
            && previous.restore(namespaces, files)
        {
            work.used = work.used.saturating_add(previous.used);
            return (Some(Arc::clone(previous)), true);
        }
        namespaces.index_returns(files, work);
        let saved = (capture && work.used > before)
            .then(|| Self::capture(namespaces, files, work.used - before))
            .flatten()
            .map(Arc::new);
        (saved, false)
    }

    fn capture(
        namespaces: &Namespaces<'_>,
        files: &BTreeMap<&str, File<'_>>,
        used: usize,
    ) -> Option<Self> {
        if namespaces.return_owners.prepared_rows().len()
            > (RETAINED_BYTES_MAX - Self::header_size()) / size_of::<Row>()
        {
            return None;
        }
        let files = rust_files(files);
        let ordinal = |path: &str| {
            let position = files
                .binary_search_by(|file| file.document.path.as_str().cmp(path))
                .ok()?;
            u32::try_from(position).ok()
        };
        let rows = namespaces
            .return_owners
            .prepared_rows()
            .iter()
            .map(|(&(path, name), returned)| {
                let owner_symbol = returned
                    .owner
                    .file
                    .facts
                    .symbols()
                    .element_offset(returned.owner.symbol)?;
                let ended = match returned.ended {
                    None => Ended::Reader,
                    Some(ended) if ended.path != returned.owner.file.path.as_str() => return None,
                    Some(ended) => ended.context.map_or(Some(Ended::Own), |context| {
                        u32::try_from(context).ok().map(Ended::Context)
                    })?,
                };
                Some(Row {
                    file: ordinal(path)?,
                    name,
                    owner_file: ordinal(returned.owner.file.path.as_str())?,
                    owner_symbol: u32::try_from(owner_symbol).ok()?,
                    written: returned.written,
                    ended,
                })
            })
            .collect::<Option<Box<[_]>>>()?;
        Some(Self {
            rows,
            file_count: files.len(),
            used,
        })
    }

    fn restore<'source>(
        &self,
        namespaces: &mut Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
    ) -> bool {
        let files = rust_files(files);
        if files.len() != self.file_count {
            return false;
        }
        let Some(returns) = self
            .rows
            .iter()
            .map(|row| {
                let path = files.get(row.file as usize)?.document.path.as_str();
                let file = files.get(row.owner_file as usize)?.document;
                let symbol = file.facts.symbols().get(row.owner_symbol as usize)?;
                Some((
                    (path, row.name),
                    CallableReturn {
                        owner: Target { file, symbol },
                        written: row.written,
                        ended: match row.ended {
                            Ended::Reader => None,
                            Ended::Own => Some(None),
                            Ended::Context(context) => Some(Some(context as usize)),
                        }
                        .map(|context| ReadCrate {
                            path: file.path.as_str(),
                            context,
                        }),
                    },
                ))
            })
            .collect::<Option<BTreeMap<_, _>>>()
        else {
            return false;
        };
        // Every endpoint is rebound before replacing the namespace tables. The caller
        // proved the complete Rust sequence, placement, configuration and admissions.
        namespaces.return_owners.set_rows(returns);
        namespaces.calls = files
            .into_iter()
            .filter(|file| !file.facts.calls().is_empty())
            .map(|file| (file.document.path.as_str(), file.facts.call_lookup()))
            .collect();
        true
    }

    const fn header_size() -> usize {
        size_of::<Self>() + 2 * size_of::<usize>()
    }

    pub(in crate::static_resolution) fn measured_size(&self) -> usize {
        Self::header_size() + size_of_val(self.rows.as_ref())
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        (size_of_val(self.rows.as_ref()), tracker)
    }
}

fn rust_files<'a, 'source>(
    files: &'a BTreeMap<&'source str, File<'source>>,
) -> Vec<&'a File<'source>> {
    files
        .values()
        .filter(|file| file.language == Some(ShippedLanguage::Rust))
        .collect()
}
