//! Builds lookup tables for captured static references in source order.

use rift_syntax::ShippedLanguage;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use super::javascript_reexports::directory::DeferredFile;
use rift_syntax::StaticFacts;

use super::{
    Declarations, File, StaticReplay, StaticSource, Target, Work, admitted_facts,
    supported_language,
};
use crate::analyzer::module::RustConfigurations;

// Containment can use retained Rust declarations without captured call facts.
static EMPTY_STATIC_FACTS: OnceLock<StaticFacts> = OnceLock::new();

#[derive(Default)]
pub(super) struct PreparedFiles<'source> {
    pub(super) files: BTreeMap<&'source str, File<'source>>,
    pub(super) rust_extern_files: Vec<&'source str>,
    pub(super) unavailable_sources: usize,
    pub(super) deferred: BTreeMap<&'source str, DeferredFile<'source>>,
}

struct PreparedFile<'source> {
    file: Option<File<'source>>,
    unavailable: bool,
    deferred: Option<DeferredFile<'source>>,
}

impl<'source> PreparedFiles<'source> {
    pub(super) fn new(
        documents: &'source [StaticSource<'source>],
        configurations: &RustConfigurations<'_>,
        admitted_binding: &(impl Fn(Target<'source>) -> bool + Sync),
        work: &mut Work,
        previous: Option<&StaticReplay>,
    ) -> Option<Self> {
        let prepare = |document: &'source StaticSource<'source>, work: &mut Work| {
            PreparedFile::new(
                document,
                configurations,
                admitted_binding,
                work,
                previous.and_then(|previous| previous.declarations_for(document)),
            )
        };
        Self::prepare(documents, &prepare, work)
    }

    /// Builds re-export lookups for unique project paths in selection order.
    /// Package-scoped declaration slots stay unadmitted while resolving re-exports.
    pub(super) fn ecmascript<'receipt>(
        documents: &'source [StaticSource<'source>],
        work: &mut Work,
        previous: Option<&StaticReplay>,
        receipt: impl Fn(&StaticSource<'_>) -> Option<&'receipt OnceLock<usize>> + Sync,
    ) -> Option<Self> {
        Self::prepare(
            documents,
            &|document, work| {
                work.charge().then_some(())?;
                let Some(facts) = admitted_facts(document) else {
                    return Some(PreparedFile {
                        file: None,
                        unavailable: true,
                        deferred: None,
                    });
                };
                let slot = receipt(document);
                let before = work.budget.remaining();
                if let Some(&used) = slot.and_then(OnceLock::get).filter(|&&used| used <= before) {
                    work.budget = rift_core::LoopBudget::new(before - used);
                    return Some(PreparedFile {
                        file: None,
                        unavailable: false,
                        deferred: Some(DeferredFile::new(document, facts, used)),
                    });
                }
                let held = previous.and_then(|previous| previous.declarations_for(document));
                let file = File::with_declarations(document, facts, None, &|_| false, work, held)?;
                if let Some(slot) = slot.filter(|_| {
                    !work.exhausted && super::javascript_reexports::local_bindings(&file)
                }) {
                    let _ = slot.set(before - work.budget.remaining());
                }
                Some(PreparedFile {
                    file: Some(file),
                    unavailable: false,
                    deferred: None,
                })
            },
            work,
        )
    }

    fn prepare(
        documents: &'source [StaticSource<'source>],
        prepare: &(
             impl Fn(&'source StaticSource<'source>, &mut Work) -> Option<PreparedFile<'source>> + Sync
         ),
        work: &mut Work,
    ) -> Option<Self> {
        let mut files = Self::default();
        #[cfg(feature = "parallel")]
        files.parallel(documents, prepare, work, share)?;
        #[cfg(not(feature = "parallel"))]
        files.in_order(documents, prepare, work)?;
        Some(files)
    }

    fn in_order(
        &mut self,
        documents: &'source [StaticSource<'source>],
        prepare: &impl Fn(&'source StaticSource<'source>, &mut Work) -> Option<PreparedFile<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        for document in documents {
            self.join(prepare(document, work)?)?;
        }
        Some(())
    }

    fn join(&mut self, prepared: PreparedFile<'source>) -> Option<()> {
        self.unavailable_sources += usize::from(prepared.unavailable);
        if let Some(deferred) = prepared.deferred {
            let path = deferred.document.path.as_str();
            if self.files.contains_key(path) || self.deferred.insert(path, deferred).is_some() {
                return None;
            }
        }
        if let Some(file) = prepared.file {
            let path = file.document.path.as_str();
            if !file.rust_extern_aliases.is_empty() {
                self.rust_extern_files.push(path);
            }
            if self.deferred.contains_key(path) || self.files.insert(path, file).is_some() {
                return None;
            }
        }
        Some(())
    }

    /// Runs consecutive files only when the full run's reservations fit. Real charges
    /// join in source order. A local cut sends the file and all remaining files through
    /// the sequential pass with exactly the remaining budget. Only one run can be
    /// abandoned, so wasted charges are bounded by its reserved work.
    #[cfg(feature = "parallel")]
    fn parallel(
        &mut self,
        mut pending: &'source [StaticSource<'source>],
        prepare: &(
             impl Fn(&'source StaticSource<'source>, &mut Work) -> Option<PreparedFile<'source>> + Sync
         ),
        work: &mut Work,
        share: impl Fn(&StaticSource<'_>) -> usize + Sync,
    ) -> Option<()> {
        use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
        use rift_core::LoopBudget;

        // Reserve a bounded batch of consecutive files. The tables that join are
        // retained by the caller anyway. The batch only bounds the speculative
        // output discarded when a local cut needs to run again in source order.
        const FILES_PER_WORKER: usize = 32;
        let files_max = rayon::current_num_threads().saturating_mul(FILES_PER_WORKER);
        while !pending.is_empty() {
            let left = work.budget.remaining();
            let mut reserved = 0_usize;
            let count = pending
                .iter()
                .take(files_max)
                .take_while(|document| {
                    reserved = reserved.saturating_add(share(document));
                    reserved <= left
                })
                .count();
            if count < 2 {
                return self.in_order(pending, prepare, work);
            }
            let (run, rest) = pending.split_at(count);
            let prepared = run
                .par_iter()
                .map(|document| {
                    let maximum = share(document);
                    let mut work = Work::new(maximum);
                    let file = prepare(document, &mut work);
                    (
                        file,
                        maximum.saturating_sub(work.budget.remaining()),
                        work.exhausted,
                    )
                })
                .collect::<Vec<_>>();
            for (position, (file, used, exhausted)) in prepared.into_iter().enumerate() {
                if exhausted {
                    return self.in_order(&pending[position..], prepare, work);
                }
                work.budget = LoopBudget::new(work.budget.remaining().saturating_sub(used));
                self.join(file?)?;
            }
            pending = rest;
        }
        Some(())
    }
}

impl<'source> PreparedFile<'source> {
    fn new(
        document: &'source StaticSource<'source>,
        configurations: &RustConfigurations<'_>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<&Arc<Declarations>>,
    ) -> Option<Self> {
        work.charge().then_some(())?;
        if !supported_language(document.facts) {
            return Some(Self {
                file: None,
                deferred: None,
                unavailable: false,
            });
        }
        let captured = admitted_facts(document);
        let unavailable = captured.is_none();
        let facts = if let Some(facts) = captured {
            facts
        } else {
            if document.language() != Some(ShippedLanguage::Rust)
                || document.facts.source_identity().is_none()
            {
                return Some(Self {
                    file: None,
                    deferred: None,
                    unavailable,
                });
            }
            EMPTY_STATIC_FACTS.get_or_init(StaticFacts::default)
        };
        let file = File::with_declarations(
            document,
            facts,
            Some(&configurations.file(document.path.as_str())),
            admitted_binding,
            work,
            previous.filter(|_| Declarations::reusable(document, facts)),
        )?;
        Some(Self {
            file: Some(file),
            deferred: None,
            unavailable,
        })
    }
}

/// Reserves a fixed floor plus work relative to the size of the captured lookup inputs.
/// [`File::new`] still checks each charge, including long scoped-binding and condition walks.
#[cfg(feature = "parallel")]
fn share(document: &StaticSource<'_>) -> usize {
    const FLOOR: usize = 4_096;
    const PER_FACT: usize = 32;
    let mut facts = document.facts.symbols().len();
    if let Some(static_facts) = document.facts.static_facts() {
        facts = [
            facts,
            static_facts.bindings().len(),
            static_facts.calls().len(),
            static_facts.references().len(),
            static_facts.members().len(),
            static_facts.conditional_items().len(),
        ]
        .into_iter()
        .fold(0, usize::saturating_add);
    }
    FLOOR.saturating_add(facts.saturating_mul(PER_FACT))
}

#[cfg(all(test, feature = "parallel"))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rift_core::ProjectPath;
    use rift_protocol::identity::SymbolNamespace;
    use rift_protocol::read::Language;
    use rift_syntax::{DocumentPlacement, SyntaxLimits, SyntaxSource, registry};

    use super::{PreparedFile, PreparedFiles, RustConfigurations, StaticSource, Work};
    use crate::{ExactPackageLimits, ModulePlacementInput, PackageSource};

    #[derive(Debug, PartialEq, Eq)]
    struct Prepared {
        outcome: Option<(Vec<String>, usize, usize)>,
        remaining: usize,
        exhausted: bool,
    }

    fn report(files: Option<PreparedFiles<'_>>, work: &Work) -> Prepared {
        let outcome = files.map(|files| {
            (
                files.files.keys().map(|path| (*path).to_owned()).collect(),
                files.rust_extern_files.len(),
                files.unavailable_sources,
            )
        });
        Prepared {
            outcome,
            remaining: work.budget.remaining(),
            exhausted: work.exhausted,
        }
    }

    #[test]
    fn parallel_preparation_keeps_order_when_a_reservation_ends() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::parallel_preparation_keeps_order_when_a_reservation_ends"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = "export function call() { const local = 1; return local; }";
        let paths = ["z.ts", "a.ts", "m.ts"].map(|path| ProjectPath::new(path).expect("path"));
        let provider = registry::provider_for_extension("ts").expect("TypeScript provider");
        let parsed = paths.each_ref().map(|path| {
            provider
                .analyze(
                    SyntaxSource {
                        path,
                        text: source,
                        identity: Some(&fixture_file_key_1),
                    },
                    SyntaxLimits::default(),
                )
                .expect("fixture source")
                .into_facts()
        });
        let placements = paths
            .each_ref()
            .map(|path| DocumentPlacement::project_path(path).expect("fixture placement"));
        let documents = std::array::from_fn::<_, 3, _>(|index| StaticSource {
            path: &paths[index],
            source,
            facts: &parsed[index],
            placement: &placements[index],
            captured: None,
            replay_facts: Some(&parsed[index]),
            replay_content: None,
            replay_placement: None,
            identity: fixture_file_key_1.clone(),
        });
        let sources = paths
            .each_ref()
            .map(|path| PackageSource::new(path, source));
        let language = Language::from_identity_segment("typescript").expect("fixture language");
        let namespace = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &[],
            &[],
            ExactPackageLimits::new(32, 32_768),
        )
        .expect("fixture namespace");
        let configuration = RustConfigurations::new(&namespace);
        let prepare = |source, work: &mut Work| {
            PreparedFile::new(source, &configuration, &|_| false, work, None)
        };

        for maximum in 0..=64 {
            let mut sequential = PreparedFiles::default();
            let mut work = Work::new(maximum);
            let serial = sequential.in_order(&documents, &prepare, &mut work);
            let serial = report(serial.map(|()| sequential), &work);

            for reserved in [2, 32] {
                let mut parallel = PreparedFiles::default();
                let mut work = Work::new(maximum);
                let actual = parallel.parallel(&documents, &prepare, &mut work, |_| reserved);
                assert_eq!(report(actual.map(|()| parallel), &work), serial);
            }
        }

        let exhausted = AtomicUsize::new(0);
        let prepared = PreparedFiles::default().parallel(
            &documents,
            &|source, work| {
                let result = prepare(source, work);
                if work.exhausted {
                    exhausted.fetch_add(1, Ordering::Relaxed);
                }
                result
            },
            &mut Work::new(64),
            |_| 2,
        );
        assert!(prepared.is_some());
        assert!(exhausted.load(Ordering::Relaxed) > 0);
    }
}
