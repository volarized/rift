//! Classes of authored value expressions.

use rift_core::ReferenceRole;
use rift_syntax::{ByteRange, StaticBinding, StaticBindingKind, StaticValue, StaticValueKind};

use super::javascript::{javascript_source, js_binding};
use super::replay::record_result;
use super::{File, Index, Target, Work};

impl<'source> Index<'source> {
    /// The class of the value at `range`, of which `member` is read when it is given. A
    /// member that is written through a variable on the way is another one than its class
    /// declares. Follows the indexed value ranges until a binding repeats.
    pub(super) fn javascript_value_class(
        &self,
        file: &File<'source>,
        range: ByteRange,
        member: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.javascript_checked_class(file, range, member, work)
            .or_else(|| self.javascript_unchecked_class(file, range, member, work))
    }

    /// The class of the value at `range` without the `instanceof` checks around it.
    pub(super) fn javascript_unchecked_class(
        &self,
        file: &File<'source>,
        range: ByteRange,
        member: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut check = false;
        work.javascript_chain(file, range, |work, range, next| {
            if check && let Some(target) = self.javascript_checked_class(file, range, member, work)
            {
                return Some(target);
            }
            check = true;
            if let Some(&value) = file.javascript_values().get(&range) {
                if matches!(
                    value.kind,
                    StaticValueKind::Parenthesized
                        | StaticValueKind::NonNull
                        | StaticValueKind::Satisfies
                ) {
                    *next = Some(value.value);
                    return None;
                }
                return self.javascript_selected_class(file, value, member, work);
            }
            if file.callbacks.is_call(range) {
                return self.javascript_call_result(file, range, work);
            }
            if file.members.contains_key(&range) {
                return self.javascript_held_class(file, range, None, member, work);
            }
            let binding = file.javascript_binding_at(range).or_else(|| {
                let name = file.text(range)?.trim();
                js_binding(
                    file,
                    &self.javascript,
                    name,
                    range.start,
                    ReferenceRole::Read,
                    work,
                )
            })?;
            if let Some(&Some(written)) = file.declared_types.get(&binding.name) {
                return self.javascript_declared_type(file, written, work);
            }
            // A written type that names no class, as `any`, still decides the value.
            let initializer = || {
                Self::javascript_alias_initializer(file.target_at(binding.name)?)
                    .filter(|&value| file.takes_type_of(binding.name, value))
            };
            match binding.kind {
                StaticBindingKind::JavaScriptInstance { constructor }
                | StaticBindingKind::JavaScriptConstInstance { constructor } => {
                    // The writes in the file of the class decide its members.
                    if !file.javascript_keeps_value(binding, None) {
                        return None;
                    }
                    initializer()?;
                    self.javascript_target(file, constructor, ReferenceRole::Call, work)
                }
                _ if !file.javascript_keeps_value(binding, member) => None,
                _ => self
                    .javascript_destructured_name(file, binding, work)
                    .or_else(|| {
                        *next = initializer();
                        None
                    }),
            }
        })
    }

    /// The class of the value that the form `value` keeps or selects.
    fn javascript_selected_class(
        &self,
        file: &File<'source>,
        value: &StaticValue,
        member: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let is_variable = matches!(
            value.kind,
            StaticValueKind::DestructuredInline
                | StaticValueKind::DestructuredType
                | StaticValueKind::DestructuredValue
                | StaticValueKind::ForOf
        );
        if is_variable
            && !file
                .javascript_binding_at(value.range)
                .is_some_and(|binding| file.javascript_keeps_value(binding, member))
        {
            return None;
        }
        match value.kind {
            StaticValueKind::Await => self.javascript_awaited_class(file, value.value, work),
            StaticValueKind::DynamicImport
            | StaticValueKind::Promise
            | StaticValueKind::Async
            | StaticValueKind::MapValue
            | StaticValueKind::ArrayElement => None,
            StaticValueKind::ForOf | StaticValueKind::Index => {
                let (owner, element) = self.javascript_element_type(file, value.value, work)?;
                let is_name = !file.callbacks.is_call(value.value)
                    && !file.members.contains_key(&value.value);
                if !is_name && self.javascript_type_parameter(owner, element, work) {
                    // The receiver decides a type parameter; its constraint is not that type.
                    return None;
                }
                self.javascript_declared_type(owner, element, work)
            }
            StaticValueKind::DestructuredInline => {
                self.javascript_declared_type(file, value.value, work)
            }
            StaticValueKind::DestructuredType | StaticValueKind::DestructuredValue => {
                let owner = if value.kind == StaticValueKind::DestructuredType {
                    self.javascript_declared_type(file, value.value, work)?
                } else {
                    // The member that is taken has a written type, which a write keeps.
                    self.javascript_value_class(file, value.value, None, work)?
                };
                let key = file.text(value.alternative?)?;
                let (holder, written) = self.javascript_member_written_type(owner, key, work)?;
                if self.javascript_type_parameter(holder, written, work) {
                    // The value decides a type parameter; its constraint is not that type.
                    return None;
                }
                self.javascript_declared_type(holder, written, work)
            }
            // An alias of its own parameter, as `Same<One>`, gives the type written for it.
            StaticValueKind::Assertion if file.type_arguments(value.value).is_some() => self
                .javascript_generic_type(file, value.value, &[], true, work)
                .map(|instance| instance.class),
            StaticValueKind::Assertion => self.javascript_declared_type(file, value.value, work),
            StaticValueKind::Conditional | StaticValueKind::Coalesce | StaticValueKind::Or => {
                self.javascript_joined_class(file, value.value, value.alternative?, member, work)
            }
            StaticValueKind::Parenthesized
            | StaticValueKind::NonNull
            | StaticValueKind::Satisfies => {
                self.javascript_value_class(file, value.value, member, work)
            }
        }
    }

    fn javascript_awaited_class(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        use rift_syntax::EcmaScriptWellKnownName as Name;
        let class = work.javascript_chain(file, range, |work, range, next| {
            if let Some(value) = file.javascript_values().get(&range)
                && matches!(
                    value.kind,
                    StaticValueKind::Parenthesized | StaticValueKind::NonNull
                )
            {
                *next = Some(value.value);
                return None;
            }
            if let Some(call) = file.callbacks.calls.get(&range) {
                let callee = self.javascript_call(file, call, work)?;
                let declared = self.files.of(callee)?;
                let owner = callee.symbol.name_range?;
                if let Some(entries) = declared.callbacks.returns.get(&owner) {
                    let [(None, written)] = entries.as_ref()?.as_slice() else {
                        return None;
                    };
                    let argument = declared.javascript_values().get(written)?.value;
                    if self.javascript_type_parameter(declared, argument, work) {
                        // The call decides a type parameter; its constraint is not that type.
                        return None;
                    }
                    return self.javascript_promise_argument(declared, *written, work);
                }
                if !declared.javascript_gives_promise(callee)?
                    || js_binding(
                        declared,
                        &self.javascript,
                        Name::Promise.as_str(),
                        owner.start,
                        ReferenceRole::Type,
                        work,
                    )
                    .is_some()
                {
                    return None;
                }
                return self.javascript_constructed_result(callee, work);
            }
            let binding = js_binding(
                file,
                &self.javascript,
                file.text(range)?,
                range.start,
                ReferenceRole::Read,
                work,
            )?;
            let written = file.declared_types.get(&binding.name).copied().flatten()?;
            self.javascript_promise_argument(file, written, work)
        })?;
        self.javascript_class_member(
            class,
            Name::Then.as_str(),
            super::javascript::MemberMode::Instance,
            ReferenceRole::Read,
            work,
        )
        .is_none()
        .then_some(class)
    }

    fn javascript_promise_argument(
        &self,
        file: &File<'source>,
        written: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let value = file.javascript_values().get(&written)?;
        if value.kind != StaticValueKind::Promise
            || js_binding(
                file,
                &self.javascript,
                file.text(written)?,
                written.start,
                ReferenceRole::Type,
                work,
            )
            .is_some()
        {
            return None;
        }
        self.javascript_declared_type(file, value.value, work)
    }

    fn javascript_joined_class(
        &self,
        file: &File<'source>,
        left: ByteRange,
        right: ByteRange,
        member: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        use rift_syntax::{EcmaScriptKeyword, EcmaScriptWellKnownName};
        let empty = |range: ByteRange, work: &mut Work| {
            file.text(range).is_some_and(|text| {
                EcmaScriptKeyword::Null.matches(text)
                    || (EcmaScriptWellKnownName::Undefined.matches(text)
                        && js_binding(
                            file,
                            &self.javascript,
                            text,
                            range.start,
                            ReferenceRole::Read,
                            work,
                        )
                        .is_none())
            })
        };
        if empty(left, work) {
            return self.javascript_value_class(file, right, member, work);
        }
        if empty(right, work) {
            return self.javascript_value_class(file, left, member, work);
        }
        let left = self.javascript_value_class(file, left, member, work)?;
        let right = self.javascript_value_class(file, right, member, work)?;
        std::ptr::eq(left.symbol, right.symbol).then_some(left)
    }

    pub(super) fn javascript_map_value(
        &self,
        file: &File<'source>,
        call: &rift_syntax::StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let rift_syntax::StaticCallee::Member { receiver, member } = call.callee else {
            return None;
        };
        if !rift_syntax::EcmaScriptKeyword::Get.matches(file.text(member)?) {
            return None;
        }
        let binding = js_binding(
            file,
            &self.javascript,
            file.text(receiver)?,
            receiver.start,
            ReferenceRole::Read,
            work,
        )?;
        let written = file.declared_types.get(&binding.name).copied().flatten()?;
        let value = file.javascript_values().get(&written)?;
        if value.kind != StaticValueKind::MapValue
            || js_binding(
                file,
                &self.javascript,
                file.text(written)?,
                written.start,
                ReferenceRole::Type,
                work,
            )
            .is_some()
        {
            return None;
        }
        self.javascript_declared_type(file, value.value, work)
    }
}

impl<'source> File<'source> {
    /// The binding whose own name stands at `name`.
    fn javascript_binding_at(&self, name: ByteRange) -> Option<&'source StaticBinding> {
        let bindings = self.by_name.get(self.text(name)?)?;
        bindings
            .iter()
            .copied()
            .find(|binding| binding.name == name)
    }

    /// Whether the variable `binding` still has the value it is given, and `member` of it is
    /// the one of that value. A JavaScript variable that is written again can hold anything;
    /// a TypeScript one keeps its type.
    fn javascript_keeps_value(&self, binding: &StaticBinding, member: Option<&str>) -> bool {
        let is_written = javascript_source(self.document.path.as_str())
            && self.javascript_binding_reassigned(binding);
        let first = member.and_then(|member| member.split('.').next());
        !is_written
            && first.is_none_or(|name| !self.javascript_member_written(binding, name.trim()))
    }

    /// Whether the function `callee` of this file is `async`, so that a call gives a promise.
    /// The answer is part of what the function returns, which an edit can change.
    pub(super) fn javascript_gives_promise(&self, callee: Target<'source>) -> Option<bool> {
        let name = callee.symbol.name_range?;
        record_result(self.document.path.as_str(), &callee.symbol.qualified_name);
        Some(
            self.javascript_values()
                .get(&name)
                .is_some_and(|value| value.kind == StaticValueKind::Async),
        )
    }
}
