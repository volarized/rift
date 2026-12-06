//! Python initializer keywords whose call and defining field both have authored evidence.

use std::collections::BTreeMap;

use rift_core::{DeclarationBinding, ReferenceRole};
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::read::SymbolKind;
use rift_provider::NormalizedTarget;
use rift_syntax::{ByteRange, PythonKeyword, StaticCall, StaticPythonInitializer};

use super::super::{File, Index, StaticResolution, Target, Work};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::static_resolution) enum InitializerLibrary {
    Attrs,
    Dataclasses,
}

/// Primary Call targets retained for the later keyword pass.
#[derive(Debug, Default)]
pub(crate) struct InitializerCalls(BTreeMap<ByteRange, (SymbolFqdn, DeclarationBinding)>);

impl InitializerCalls {
    pub(in crate::static_resolution) fn capture(
        file: &File<'_>,
        result: &StaticResolution,
    ) -> Option<Self> {
        if file.facts.python_keyword_arguments().is_empty() {
            return None;
        }
        let calls: BTreeMap<_, _> = result
            .occurrences
            .iter()
            .filter_map(|call| {
                if call.role != ReferenceRole::Call {
                    return None;
                }
                let NormalizedTarget::Symbol(target) = &call.target else {
                    return None;
                };
                let range = call.binding.range();
                let binding = call.target_binding.as_ref()?;
                Some((
                    ByteRange {
                        start: range.start(),
                        end: range.end(),
                    },
                    (target.clone(), binding.clone()),
                ))
            })
            .collect();
        (!calls.is_empty()).then_some(Self(calls))
    }
}

impl<'source> Index<'source> {
    pub(in crate::static_resolution) fn resolve_python_dataclass_keywords(
        &self,
        work: &mut Work,
        resolution: &mut StaticResolution,
    ) {
        let pending = std::mem::take(&mut resolution.pending_dataclass_calls);
        if pending.is_empty() || work.exhausted {
            return;
        }
        #[cfg(test)]
        let initial_work = work.budget.remaining();
        resolution.python_dataclass_initializer_start = Some(resolution.occurrences.len());
        for (path, mut remaining, calls) in pending {
            if let Some(file) = self.files.get(path.as_str()) {
                Self::resolve_python_shared_file_work(
                    file,
                    &mut remaining,
                    work,
                    resolution,
                    |file, work, resolution| {
                        self.python_initializer_keywords(
                            file,
                            &calls,
                            InitializerLibrary::Dataclasses,
                            work,
                            resolution,
                        );
                    },
                );
            }
        }
        #[cfg(test)]
        self.performed.fetch_add(
            initial_work.saturating_sub(work.budget.remaining()),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub(in crate::static_resolution) fn python_initializer_keywords(
        &self,
        file: &File<'source>,
        observed: &InitializerCalls,
        library: InitializerLibrary,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let mut calls = BTreeMap::new();
        for call in file.facts.calls() {
            if !work.charge() {
                return;
            }
            if observed.0.contains_key(&call.range) {
                calls.insert(call.range, call);
            }
        }
        for &(span, name) in file.facts.python_keyword_arguments() {
            if !work.charge() {
                return;
            }
            if let Some(call) = calls.get(&span)
                && let Some(field) =
                    self.python_initializer_keyword(file, observed, call, name, library, work)
            {
                result.record(self.python_access(file, name, ReferenceRole::Read, field));
            }
        }
    }

    fn python_initializer_keyword(
        &self,
        file: &File<'source>,
        observed: &InitializerCalls,
        call: &StaticCall,
        name: ByteRange,
        library: InitializerLibrary,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (symbol, declaration) = observed.0.get(&call.range)?;
        let class = self.call_target(file, call, work)?;
        if !class.symbol.kinds.contains(&SymbolKind::Constructible) {
            return None;
        }
        let selected = self.occurrence(
            file,
            call.range,
            call.callee_range,
            ReferenceRole::Call,
            class,
        )?;
        if selected.target_binding.as_ref() != Some(declaration)
            || selected.target != NormalizedTarget::Symbol(symbol.clone())
        {
            return None;
        }
        self.python_initializer_field(class, file.text(name)?, library, work)
    }

    fn python_initializer_field(
        &self,
        mut class: Target<'source>,
        name: &str,
        library: InitializerLibrary,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut selected = None;
        while work.charge() {
            let held = self.files.get(class.file.path.as_str())?;
            let initializer = self.python_generated_initializer(held, class, library, work)?;
            if selected.is_none() {
                for field in &initializer.fields {
                    if !work.charge() {
                        return None;
                    }
                    if held.text(field.name) != Some(name) {
                        continue;
                    }
                    if !self.python_initializer_annotation(held, field.annotation, work) {
                        return None;
                    }
                    let member = self.python_own_member(class, name, work)?;
                    if member.symbol.name_range != Some(field.name) {
                        return None;
                    }
                    selected = Some(member);
                    break;
                }
                if selected.is_none() && self.python_own_member(class, name, work).is_some() {
                    return None;
                }
            }
            let Some(base) = initializer.base else {
                return selected;
            };
            class = self.edge_python_base(held, base, work)?;
        }
        None
    }

    fn python_generated_initializer<'held>(
        &self,
        file: &'held File<'source>,
        class: Target<'source>,
        library: InitializerLibrary,
        work: &mut Work,
    ) -> Option<&'held StaticPythonInitializer> {
        for initializer in file.facts.python_initializers() {
            if !work.charge() {
                return None;
            }
            if initializer.class != class.symbol.item_range {
                continue;
            }
            let qualified = self.python_library_name(file, initializer.decorator, work)?;
            let (module, generator) = qualified.rsplit_once('.')?;
            let generated = match library {
                InitializerLibrary::Attrs => {
                    matches!(
                        PythonKeyword::parse(module),
                        Some(PythonKeyword::Attrs | PythonKeyword::Attr)
                    ) && matches!(
                        PythonKeyword::parse(generator),
                        Some(
                            PythonKeyword::Define | PythonKeyword::Frozen | PythonKeyword::Mutable
                        )
                    )
                }
                InitializerLibrary::Dataclasses => {
                    (module, generator)
                        == (
                            PythonKeyword::Dataclasses.as_str(),
                            PythonKeyword::Dataclass.as_str(),
                        )
                        && [
                            PythonKeyword::DunderInit.as_str(),
                            PythonKeyword::DunderNew.as_str(),
                        ]
                        .into_iter()
                        .all(|slot| self.python_generated_slot_available(class, slot, work))
                }
            };
            return (generated && self.python_writes.get(generator).is_none_or(Vec::is_empty))
                .then_some(initializer);
        }
        None
    }

    fn python_initializer_annotation(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> bool {
        let Some(written) = file.text(range) else {
            return false;
        };
        if !matches!(
            PythonKeyword::parse(written),
            Some(
                PythonKeyword::Bool
                    | PythonKeyword::Bytes
                    | PythonKeyword::Dict
                    | PythonKeyword::Float
                    | PythonKeyword::Int
                    | PythonKeyword::List
                    | PythonKeyword::Object
                    | PythonKeyword::Set
                    | PythonKeyword::Str
                    | PythonKeyword::Tuple
                    | PythonKeyword::Type
            )
        ) {
            return false;
        }
        self.external_type(file, range, work)
            .and_then(|symbol| SymbolFqdn::parse(symbol.as_str()).ok())
            .is_some_and(|identity| {
                matches!(identity.namespace(), SymbolNamespace::Runtime { runtime } if runtime == "cpython")
                    && identity
                        .qualified_path()
                        .iter()
                        .map(String::as_str)
                        .eq([PythonKeyword::Builtins.as_str(), written])
            })
    }
}
