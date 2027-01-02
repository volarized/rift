//! Builds lookup tables for captured static references in source order.

use rift_syntax::ShippedLanguage;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use super::javascript_reexports::directory::DeferredFile;
use rift_syntax::StaticFacts;

use super::{
    Declarations, File, StaticReplay, StaticSource, Target, Work, admitted_facts, replay,
    supported_language,
};
use crate::analyzer::module::RustConfigurations;

// Containment can use retained Rust declarations without captured call facts.
static EMPTY_STATIC_FACTS: OnceLock<StaticFacts> = OnceLock::new();

#[derive(Default)]
pub(super) struct PreparedFiles<'source> {
    pub(super) files: BTreeMap<&'source str, File<'source>>,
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
        (previous, carrier): (Option<&StaticReplay>, Option<&replay::Carrier<'_>>),
    ) -> Option<Self> {
        let prepare = |document: &'source StaticSource<'source>, work: &mut Work| {
            // The carrier proved the syntax and placement together. The
            // declaration lookup belongs to those same facts.
            if let Some((source, declarations)) =
                carrier.and_then(|carrier| carrier.source(document))
            {
                return Some(PreparedFile::carried(document, source, declarations, work));
            }
            let declarations = previous.and_then(|previous| previous.declarations_for(document));
            PreparedFile::new(
                document,
                configurations,
                admitted_binding,
                work,
                declarations,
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
                work.charge();
                let Some(facts) = admitted_facts(document) else {
                    return Some(PreparedFile {
                        file: None,
                        unavailable: true,
                        deferred: None,
                    });
                };
                let slot = receipt(document);
                let before = work.used;
                if let Some(&used) = slot.and_then(OnceLock::get) {
                    work.used = work.used.saturating_add(used);
                    return Some(PreparedFile {
                        file: None,
                        unavailable: false,
                        deferred: Some(DeferredFile::new(document, facts)),
                    });
                }
                let held = previous.and_then(|previous| previous.declarations_for(document));
                let file = File::with_declarations(document, facts, None, &|_| false, work, held)?;
                if let Some(slot) =
                    slot.filter(|_| super::javascript_reexports::local_bindings(&file))
                {
                    let _ = slot.set(work.used - before);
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
        files.parallel(documents, prepare, work)?;
        #[cfg(not(feature = "parallel"))]
        files.in_order(documents, prepare, work)?;
        Some(files)
    }

    #[cfg(any(not(feature = "parallel"), test))]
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
            if self.deferred.contains_key(path) || self.files.insert(path, file).is_some() {
                return None;
            }
        }
        Some(())
    }

    /// Prepares every selected file on the worker pool and joins in source order.
    #[cfg(feature = "parallel")]
    fn parallel(
        &mut self,
        pending: &'source [StaticSource<'source>],
        prepare: &(
             impl Fn(&'source StaticSource<'source>, &mut Work) -> Option<PreparedFile<'source>> + Sync
         ),
        work: &mut Work,
    ) -> Option<()> {
        use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
        let budget = crate::ResolutionBudget::current();
        let prepared = pending
            .par_iter()
            .map(|document| {
                budget.enter(|| {
                    let mut work = Work::new();
                    (
                        budget.ready().and_then(|()| prepare(document, &mut work)),
                        work.used,
                    )
                })
            })
            .collect::<Vec<_>>();
        for (file, used) in prepared {
            work.used = work.used.saturating_add(used);
            self.join(file?)?;
        }
        Some(())
    }
}

/// The facts the lookups in `document` read, and whether its own are unavailable. Rust
/// declarations are looked up without static facts too.
fn lookup_facts<'source>(
    document: &'source StaticSource<'source>,
) -> (Option<&'source StaticFacts>, bool) {
    if !supported_language(document.facts) {
        return (None, false);
    }
    let facts = admitted_facts(document);
    let unavailable = facts.is_none();
    let facts = facts.or_else(|| {
        (document.language() == Some(ShippedLanguage::Rust)
            && document.facts.source_identity().is_some())
        .then(|| EMPTY_STATIC_FACTS.get_or_init(StaticFacts::default))
    });
    (facts, unavailable)
}

impl<'source> PreparedFile<'source> {
    const fn without_file(unavailable: bool) -> Self {
        Self {
            file: None,
            deferred: None,
            unavailable,
        }
    }

    /// The file as the previous publication captured it in `source`.
    fn carried(
        document: &'source StaticSource<'source>,
        source: &Arc<replay::Source>,
        declarations: Option<&Arc<Declarations>>,
        work: &mut Work,
    ) -> Self {
        work.charge();
        let (facts, unavailable) = lookup_facts(document);
        let Some(facts) = facts else {
            return Self::without_file(unavailable);
        };
        let declarations = declarations.filter(|_| Declarations::reusable(document, facts));
        let file = File::carried(document, facts, source, declarations);
        work.used = work.used.saturating_add(file.prepared);
        Self {
            file: Some(file),
            deferred: None,
            unavailable,
        }
    }

    fn new(
        document: &'source StaticSource<'source>,
        configurations: &RustConfigurations<'_>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<&Arc<Declarations>>,
    ) -> Option<Self> {
        work.charge();
        let (facts, unavailable) = lookup_facts(document);
        let Some(facts) = facts else {
            return Some(Self::without_file(unavailable));
        };
        let file = File::with_declarations(
            document,
            facts,
            Some(
                &configurations.for_file(document.path.as_str(), document.placement.rust_package()),
            ),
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

#[cfg(all(test, feature = "parallel"))]
mod tests {
    use rift_core::ProjectPath;
    use rift_protocol::identity::SymbolNamespace;
    use rift_protocol::read::Language;
    use rift_syntax::{DocumentPlacement, SyntaxLimits, SyntaxSource, registry};

    use super::{PreparedFile, PreparedFiles, RustConfigurations, StaticSource, Work};
    use crate::{ExactPackageLimits, ModulePlacementInput, PackageSource};

    #[derive(Debug, PartialEq, Eq)]
    struct Prepared {
        outcome: Option<(Vec<String>, usize)>,
        used: usize,
    }

    fn report(files: Option<PreparedFiles<'_>>, work: &Work) -> Prepared {
        let outcome = files.map(|files| {
            (
                files.files.keys().map(|path| (*path).to_owned()).collect(),
                files.unavailable_sources,
            )
        });
        Prepared {
            outcome,
            used: work.used,
        }
    }

    #[test]
    fn parallel_preparation_keeps_every_file_in_source_order() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::parallel_preparation_keeps_every_file_in_source_order"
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
            capture_identity: None,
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

        let mut sequential = PreparedFiles::default();
        let mut work = Work::new();
        let serial = sequential.in_order(&documents, &prepare, &mut work);
        let serial = report(serial.map(|()| sequential), &work);
        let mut parallel = PreparedFiles::default();
        let mut work = Work::new();
        let actual = parallel.parallel(&documents, &prepare, &mut work);
        let actual = report(actual.map(|()| parallel), &work);
        assert_eq!(actual, serial);
        assert_eq!(
            actual.outcome.expect("prepared files").0,
            ["a.ts", "m.ts", "z.ts"]
        );
    }
}
