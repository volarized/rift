//! Follow a type parameter from its declaration to the argument of a call or impl.
use super::receivers::{ArgumentSite, CallPlace};
use super::references::ReceiverOwner;
use super::trait_scope::{Visible, distinct_defaults};
use super::value_types::Written;
use super::{File, Method, Namespaces, Target, Work, is_type_binding, same_declaration};
use crate::static_resolution::Binding;
use rift_syntax::{ByteRange, RustPrimitive, StaticBindingKind, StaticCall, StaticCallee};

fn argument(file: &File<'_>, call: &StaticCall, index: usize) -> Option<ByteRange> {
    file.facts.rust_list(call.range)?.get(index).copied()
}

fn input(callee: Target<'_>, parameter: &str, member: bool) -> Option<usize> {
    callee
        .file
        .facts
        .static_facts()?
        .rust_list(callee.symbol.item_range)?
        .iter()
        .skip(usize::from(member))
        .position(|part| {
            super::references::source_text(callee.file.source, *part) == Some(parameter)
        })
}

impl<'source> Namespaces<'source> {
    pub(super) fn generic_result(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        callee: Target<'source>,
        (declaring, returned): Written<'_, 'source>,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let name = declaring.text(returned)?;
        let Binding::Found(parameter) =
            declaring.binding(name, returned.start, is_type_binding, work)
        else {
            return None;
        };
        if parameter.kind != StaticBindingKind::RustTypeParameter {
            return None;
        }
        let actual = if callee.symbol.item_range.encloses(parameter.name) {
            if let Some(arguments) = file.facts.rust_generics(call.callee_range) {
                let parameters = declaring.facts.rust_generics(callee.symbol.name_range?)?;
                let index = parameters
                    .iter()
                    .position(|part| part.encloses(parameter.name))?;
                (file, *arguments.get(index)?)
            } else {
                let index = input(
                    callee,
                    name,
                    matches!(call.callee, StaticCallee::Member { .. }),
                )?;
                return self.receiver_owner(file, argument(file, call, index)?, work);
            }
        } else {
            let StaticCallee::Member { receiver, .. } = call.callee else {
                return None;
            };
            let implementation = super::inherent_member(declaring, callee.symbol)?;
            implementation
                .range
                .encloses(parameter.name)
                .then_some(())?;
            let header = declaring.facts.rust_generics(implementation.type_path)?;
            let index = header
                .iter()
                .position(|part| declaring.text(*part) == Some(name))?;
            let written = self.written_container(file, receiver, work)?;
            *self.arguments_behind(written, work)?.get(index)?
        };
        let behind = self.type_behind(actual, work)?;
        let (owner, read) =
            self.edge_type_target_in_crate(behind.written.0, behind.written.1, work)?;
        Some(ReceiverOwner::Target(owner, read))
    }

    pub(super) fn generic_default(
        &self,
        (file, _, site): CallPlace<'_, 'source>,
        candidates: &[Visible<'source>],
        work: &mut Work,
    ) -> Option<Method<'source>> {
        let ArgumentSite::Receiver(receiver) = site else {
            return None;
        };
        let provided = candidates
            .iter()
            .find(|candidate| candidate.method.is_default())?
            .method;
        let definition = provided.provided?;
        let declaring = self.source_files.naming(definition)?;
        let parameters = declaring
            .facts
            .rust_generics(definition.symbol.name_range?)?;
        let [parameter] = parameters else {
            return None;
        };
        let name = declaring.text(*parameter)?;
        let index = input(provided.target, name, true)?;
        let call = file.facts.call_lookup().on_receiver(receiver)?;
        let StaticCallee::Member { member, .. } = call.callee else {
            return None;
        };
        if file.text(member)? != provided.target.symbol.name {
            return None;
        }
        let actual = argument(file, call, index)?;
        let text = file.text(actual)?;
        let known = self.primitive_value(file, actual, work, 0);
        let operation = super::operators::operation_at(file, actual).is_some();
        let mut matching = Vec::new();
        for candidate in candidates {
            work.charge();
            let method = candidate.method;
            if candidate.is_inherent || !candidate.is_known {
                return None;
            }
            let declared = self.method_file(method)?;
            let body = if method.is_default() {
                method.target
            } else {
                self.trait_member(declared, method.target.symbol, work)?
            };
            if !same_declaration(body, provided.target) {
                return None;
            }
            let edge = self.implemented_traits(&method)?.next()?;
            let arguments = declared.facts.rust_generics(edge.target)?;
            let expected = *arguments.first()?;
            let expected = self.type_behind((declared, expected), work)?;
            let fits = if let Some(owner) = expected.named {
                if known.is_some() {
                    false
                } else {
                    let ReceiverOwner::Target(found, _) =
                        self.receiver_owner(file, actual, work)?
                    else {
                        return None;
                    };
                    same_declaration(owner, found)
                        && self.value_references(file, actual, work).known()?
                            == expected.references.as_slice()
                }
            } else {
                let primitive = RustPrimitive::parse(expected.written.0.text(expected.written.1)?)?;
                if let Some(actual) = known {
                    primitive == actual && expected.references.is_empty()
                } else if operation {
                    return None;
                } else if let Some(fits) = super::operators::literal_fits(text, primitive) {
                    fits
                } else {
                    let written = self.written_container(file, actual, work)?;
                    let found = self.type_behind(written, work)?;
                    found.named.is_none()
                        && found.written.0.text(found.written.1)? == primitive.as_str()
                        && found.references == expected.references
                }
            };
            if fits {
                matching.push(method);
            }
        }
        let matching = distinct_defaults(matching);
        let [method] = matching.as_slice() else {
            return None;
        };
        Some(*method)
    }
}
