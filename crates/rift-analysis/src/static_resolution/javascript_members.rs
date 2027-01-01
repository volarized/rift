//! Resolves explicit ECMAScript receivers and statically named base members.

use rift_syntax::EcmaScriptKeyword;
use rift_syntax::EcmaScriptPredefinedType;
use rift_syntax::EcmaScriptToken;
use rift_syntax::EcmaScriptWellKnownName;
use rift_syntax::{ByteRange, StaticCallee, StaticReturn};
use rift_syntax::{EcmaScriptNodeKind, EcmaScriptSymbolKind};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;

use rift_core::ReferenceRole;
use rift_protocol::read::{EdgeKind, SymbolKind};

use super::javascript::MemberMode;
use super::replay::{record_result, record_tree};
use super::{File, Index, Target, Work};

#[cfg(test)]
thread_local! {
    pub(super) static WRITE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'source> Index<'source> {
    pub(super) fn javascript_object_member(
        &self,
        owner: Target<'source>,
        member: &str,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.javascript_object_keys(owner, member.split('.').map(str::trim), role, work)
    }

    /// One decoded key. A dot in the key does not start another member access.
    pub(super) fn javascript_object_key(
        &self,
        owner: Target<'source>,
        member: &str,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let file = self.files.of(owner)?;
        if role == ReferenceRole::Read
            && file.javascript_holds_object(owner.symbol)
            && let Some(target) = file.javascript_last_literal_key(owner, member)
        {
            return Some(target);
        }
        self.javascript_object_keys(owner, std::iter::once(member), role, work)
    }

    /// Look up one decoded instance key without splitting it at dots.
    pub(super) fn javascript_instance_key(
        &self,
        class: Target<'source>,
        member: &str,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.javascript_found_member(class, member, false, MemberMode::Instance, role, work)
            .map(|(target, _)| target)
    }

    fn javascript_object_keys<'key>(
        &self,
        mut owner: Target<'source>,
        keys: impl Iterator<Item = &'key str>,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        for member in keys {
            work.charge();
            let source = self.files.of(owner)?;
            if role != ReferenceRole::Type
                && let Some(annotation) = owner
                    .symbol
                    .name_range
                    .and_then(|name| source.declared_types.get(&name))
                    .copied()
                    .flatten()
            {
                let declared = self.javascript_declared_type(source, annotation, work)?;
                owner = self.javascript_instance_key(declared, member, role, work)?;
                continue;
            }
            // A member written once with `new` holds an instance of the class it constructs,
            // unless a written type gives it other members.
            if role == ReferenceRole::Call
                && let Some(value) = owner
                    .symbol
                    .name_range
                    .and_then(|name| source.facts.constructed_member(name))
            {
                let class = self.javascript_constructed_class(
                    source,
                    owner,
                    value,
                    None,
                    Some(member),
                    work,
                )?;
                owner =
                    self.javascript_class_member(class, member, MemberMode::Instance, role, work)?;
                continue;
            }
            let file = self.files.of(owner)?;
            let declared = file
                .qualified_target(&rift_syntax::ecmascript_qualified_name(
                    &owner.symbol.qualified_name,
                    member,
                ))
                .filter(|target| target.symbol.name == member);
            if let Some(target) = declared.filter(|target| assigned_member(owner, *target)) {
                if role == ReferenceRole::Call
                    && !file.javascript_member_is_stable(owner.symbol, member, target.symbol)
                {
                    return None;
                }
                owner = target;
                continue;
            }
            if owner.symbol.kind == EcmaScriptSymbolKind::Class.as_str() {
                owner =
                    self.javascript_class_member(owner, member, MemberMode::Static, role, work)?;
                continue;
            }
            let namespace = javascript_is_namespace(owner.symbol);
            let object_value = file.javascript_holds_object(owner.symbol);
            let written = declared.or_else(|| {
                object_value
                    .then(|| file.javascript_repeated_member(owner.symbol, member, work))
                    .flatten()
            });
            // What is written for the variable itself, a member assigned to it or one of its
            // literal, comes before the class of its value.
            if role != ReferenceRole::Type
                && !namespace
                && (!object_value || written.is_none())
                && EcmaScriptSymbolKind::Variable.matches(owner.symbol.kind)
                && let Some(name) = owner.symbol.name_range
                && let Some(class) = self.javascript_value_class(source, name, Some(member), work)
            {
                owner =
                    self.javascript_class_member(class, member, MemberMode::Instance, role, work)?;
                continue;
            }
            if !namespace && !object_value {
                if role == ReferenceRole::Type || !self.javascript_stable_class_value(owner) {
                    return None;
                }
                owner =
                    self.javascript_class_member(owner, member, MemberMode::Static, role, work)?;
                continue;
            }
            let target = written?;
            if object_value
                && (is_local_name(target.symbol)
                    || !owner.symbol.body_range?.encloses(target.symbol.item_range)
                    || role == ReferenceRole::Call
                        && !file.javascript_member_is_stable(owner.symbol, member, target.symbol))
            {
                return None;
            }
            owner = target;
        }
        Some(owner)
    }

    pub(super) fn javascript_declared_type(
        &self,
        file: &File<'source>,
        annotation: rift_syntax::ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let start = work.used;
        let mut current = self.javascript_named_type(file, annotation, work)?;
        let mut visited = BTreeSet::new();
        // A declaration met twice is an alias cycle, which names no type.
        loop {
            if !work.javascript_walk_step(
                start,
                file.document.path.as_str(),
                file.text(annotation).unwrap_or_default(),
            ) || !visited.insert((current.file.path, current.symbol.qualified_name.as_str()))
            {
                return None;
            }
            if matches!(
                EcmaScriptSymbolKind::parse(current.symbol.kind),
                Some(EcmaScriptSymbolKind::Class | EcmaScriptSymbolKind::Interface)
            ) {
                return Some(current);
            }
            let source = self.files.of(current)?;
            let Some(annotation) = source.declared_types.get(&current.symbol.name_range?) else {
                // An alias of a structural type declares its members itself.
                return (current.symbol.kind == EcmaScriptSymbolKind::TypeAlias.as_str())
                    .then_some(current);
            };
            let annotation = annotation.as_ref()?;
            current = self.javascript_named_type(source, *annotation, work)?;
        }
    }

    /// Whether a written type name is a type parameter in scope at its position.
    pub(super) fn javascript_type_parameter(
        &self,
        file: &File<'source>,
        annotation: rift_syntax::ByteRange,
        work: &mut Work,
    ) -> bool {
        file.text(annotation)
            .map(str::trim)
            .filter(|name| !name.contains('.'))
            .and_then(|name| {
                super::javascript::js_binding(
                    file,
                    &self.javascript,
                    name,
                    annotation.start,
                    ReferenceRole::Type,
                    work,
                )
            })
            .is_some_and(|binding| binding.kind == rift_syntax::StaticBindingKind::Shadow)
    }

    /// The declaration a written type name refers to, read through type parameters.
    ///
    /// A type parameter stands for its declared constraint: a value of that type has at
    /// least the constraint's members. A parameter without a constraint names nothing.
    fn javascript_named_type(
        &self,
        file: &File<'source>,
        mut annotation: rift_syntax::ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        // A constraint met twice is a cycle of type parameters, which names no type.
        let mut visited = BTreeSet::new();
        while visited.insert(annotation) {
            let name = file.text(annotation)?.trim();
            let constraint = (!name.contains('.'))
                .then(|| {
                    super::javascript::js_binding(
                        file,
                        &self.javascript,
                        name,
                        annotation.start,
                        ReferenceRole::Type,
                        work,
                    )
                })
                .flatten()
                .filter(|binding| binding.kind == rift_syntax::StaticBindingKind::Shadow)
                .and_then(|binding| file.declared_types.get(&binding.name).copied().flatten());
            match constraint {
                Some(written) => annotation = written,
                None => {
                    return self.javascript_target(file, annotation, ReferenceRole::Type, work);
                }
            }
        }
        None
    }

    fn javascript_class_receiver(
        &self,
        file: &File<'source>,
        position: u64,
        work: &mut Work,
    ) -> Option<(Target<'source>, MemberMode)> {
        let scopes = self.javascript.scopes_of(file)?;
        let symbol = scopes.class(file, position, position.checked_add(1)?)?;
        let class = Target {
            file: file.document,
            symbol,
        };
        if scopes
            .functions
            .resolve(position, position.checked_add(1)?)
            .is_some_and(|range| class.symbol.range.encloses(*range))
        {
            return None;
        }
        let mut mode = file.javascript_member_mode(class, position, scopes, work)?;

        if scopes
            .blocks
            .resolve(position, position.checked_add(1)?)
            .is_some_and(|range| class.symbol.range.encloses(*range))
        {
            mode = MemberMode::Static;
        }
        Some((class, mode))
    }

    pub(super) fn javascript_super_constructor(
        &self,
        file: &File<'source>,
        position: u64,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (class, mode) = self.javascript_class_receiver(file, position, work)?;
        if mode != MemberMode::Instance {
            return None;
        }
        let bases = self.javascript_bases(class, work)?;
        (bases.len() == 1).then(|| bases[0])
    }

    pub(super) fn javascript_receiver_member(
        &self,
        file: &File<'source>,
        position: u64,
        receiver: &str,
        member: &str,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let Some((class, mode)) = self.javascript_class_receiver(file, position, work) else {
            return (receiver == EcmaScriptKeyword::This.as_str())
                .then(|| self.javascript_object_receiver(file, position, member, work))
                .flatten();
        };
        if receiver == EcmaScriptKeyword::This.as_str() {
            return self.javascript_class_member(class, member, mode, role, work);
        }
        let mut found = None;
        for base in self.javascript_bases(class, work)? {
            let target = self.javascript_class_member(base, member, mode, role, work);
            if let Some(target) = target {
                if found.is_some() {
                    return None;
                }
                found = Some(target);
            }
        }
        found
    }

    /// The member `member` of the object literal whose method holds `position`, for `this`
    /// outside every class. The method must be the nearest function that binds `this`; the
    /// member is a direct member of that literal, written once.
    fn javascript_object_receiver(
        &self,
        file: &File<'source>,
        position: u64,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let entries = file.facts.object_members();
        let mut holder: Option<(rift_syntax::ByteRange, rift_syntax::ByteRange)> = None;
        for &(function, object) in entries {
            work.charge();
            if function.contains(position)
                && holder.is_none_or(|(inner, _)| inner.encloses(function))
            {
                holder = Some((function, object));
            }
        }
        let (function, object) = holder?;
        let scopes = self.javascript.scopes_of(file)?;
        if scopes
            .functions
            .resolve(position, position.checked_add(1)?)
            .is_some_and(|inner| function.encloses(*inner) && *inner != function)
        {
            return None;
        }
        Self::javascript_literal_member(file, object, member, work)
            .or_else(|| self.javascript_member_beside(file, object, member, work))
    }

    /// The member `member` that the file writes once through the name the literal at `object`
    /// is bound to: `api.run = function () {}` for `const api = {}`.
    fn javascript_member_beside(
        &self,
        file: &File<'source>,
        object: rift_syntax::ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        work.charge();
        let scopes = self.javascript.scopes_of(file)?;
        let owner = scopes.definition(file, object.start, object.end)?;
        if !EcmaScriptSymbolKind::Variable.matches(owner.kind) || owner.body_range != Some(object) {
            return None;
        }
        let symbol = file
            .named(&format!("{}.{member}", owner.qualified_name))
            .find(|symbol| {
                symbol.syntax_element_kind
                    == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
            })?;
        file.javascript_member_is_stable(owner, member, symbol)
            .then_some(Target {
                file: file.document,
                symbol,
            })
    }

    /// The direct member `member` of the object literal at `object`, written once. A member
    /// assigned inside the literal, as `api.run = function () {}` in a function of `api`,
    /// stands for it when the literal itself writes none.
    pub(super) fn javascript_literal_member(
        file: &File<'source>,
        object: rift_syntax::ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let entries = file.facts.object_members();
        let mut found: Option<&rift_syntax::SyntaxSymbol> = None;
        let mut assigned: Option<&rift_syntax::SyntaxSymbol> = None;
        let mut assigned_twice = false;
        let mut outer: Option<rift_syntax::ByteRange> = None;
        // Declarations whose name lies inside the literal, in source order.
        let names = rift_syntax::ByteRange {
            start: object.start,
            end: object.start,
        }..rift_syntax::ByteRange {
            start: object.end,
            end: object.end,
        };
        for symbol in file.symbols_in_range(names) {
            work.charge();
            let item = symbol.item_range;
            // A literal that a file exports as its value is a declaration itself.
            if !object.encloses(item) || item == object {
                continue;
            }
            // What stands inside another declaration belongs to that one, as a named function
            // written as the value of a member does. The name of a declaration comes first.
            // An assignment belongs to what it writes to.
            let is_inside = outer.is_some_and(|outer| outer.encloses(item));
            if !is_inside {
                outer = Some(item);
            }
            if symbol.name != member || is_local_name(symbol) {
                continue;
            }
            let is_assigned = symbol.syntax_element_kind
                == Some(EcmaScriptNodeKind::AssignmentExpression.as_str());
            let is_elsewhere = if is_assigned {
                file.writes_beside_literal(symbol, object, work)
            } else {
                is_inside
            };
            if is_elsewhere {
                continue;
            }
            // Neither is what stands in a function or a literal without a name.
            let nested = entries.iter().any(|&(inner, other)| {
                (object.encloses(inner) && inner.encloses(item) && inner != item)
                    || (other != object && object.encloses(other) && other.encloses(item))
            });
            if nested {
                continue;
            }
            if is_assigned {
                assigned_twice |= assigned.is_some_and(|first| !first.item_range.encloses(item));
                assigned.get_or_insert(symbol);
            } else if found.replace(symbol).is_some() {
                return None;
            }
        }
        Some(Target {
            file: file.document,
            symbol: found.or(assigned.filter(|_| !assigned_twice))?,
        })
    }

    pub(super) fn javascript_class_member(
        &self,
        class: Target<'source>,
        member: &str,
        mode: MemberMode,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (member, tail) = member
            .split_once('.')
            .map_or((member.trim(), None), |(head, tail)| {
                (head.trim(), Some(tail.trim()))
            });
        let Some(tail) = tail else {
            let found = self.javascript_found_member(class, member, false, mode, role, work)?;
            return Some(found.0);
        };
        let holder = self.javascript_value_holder(class, member, mode, role, work)?;
        self.javascript_object_member(holder, tail, role, work)
    }

    /// The member `member` of `class` that a chain reads on, as `bus` in `this.bus.go()`.
    fn javascript_value_holder(
        &self,
        class: Target<'source>,
        member: &str,
        mode: MemberMode,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (found, is_replaced) =
            self.javascript_found_member(class, member, true, mode, role, work)?;
        // A member written with a type holds a value of that type whatever writes it, so
        // a call through it keeps the members of that type. A written member without a
        // type gives the call no target.
        if is_replaced
            && !found.symbol.name_range.is_some_and(|name| {
                self.files
                    .of(found)
                    .and_then(|file| file.declared_types.get(&name).copied().flatten())
                    .is_some()
            })
        {
            return None;
        }
        Some(found)
    }

    /// The member `member` of `class` or of what it extends, and whether a write gives it
    /// another value. `is_read_on` says that a chain reads a member of the value.
    fn javascript_found_member(
        &self,
        class: Target<'source>,
        member: &str,
        is_read_on: bool,
        mode: MemberMode,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<(Target<'source>, bool)> {
        let mut pending = vec![class];
        let mut visited = BTreeSet::new();
        let mut found: Option<Target<'source>> = None;
        let mut assigned: Option<Target<'source>> = None;
        let mut replaced = false;
        while let Some(class) = pending.pop() {
            work.charge();
            if !visited.insert((class.file.path, class.symbol.qualified_name.as_str())) {
                continue;
            }
            let file = self.files.of(class)?;
            let target = file
                .javascript_declared_member(
                    &rift_syntax::ecmascript_qualified_name(&class.symbol.qualified_name, member),
                    class.symbol,
                    mode,
                    role,
                    work,
                )
                .map(|target| {
                    is_read_on
                        .then(|| file.javascript_constructing_write(target, class))
                        .flatten()
                        .unwrap_or(target)
                });
            if role == ReferenceRole::Call
                && class.symbol.kind != EcmaScriptSymbolKind::Interface.as_str()
            {
                let field = target.filter(|target| {
                    !is_read_on
                        && target.symbol.syntax_element_kind
                            == Some(EcmaScriptNodeKind::PublicFieldDefinition.as_str())
                });
                // The write of a member constructed through `this` is its own declaration.
                let constructed = target
                    .filter(|_| is_read_on)
                    .and_then(|target| target.symbol.name_range)
                    .filter(|&name| file.facts.constructed_member(name).is_some());
                if self.javascript_member_replaced(file, class, member, field, constructed, work) {
                    if !is_read_on {
                        return None;
                    }
                    replaced = true;
                }
            }
            match target {
                // A member assigned through `this` names the declaration an ancestor
                // makes when one resolves (D46); otherwise it is the class's own contribution.
                Some(target)
                    if target.symbol.syntax_element_kind
                        == Some(EcmaScriptNodeKind::AssignmentExpression.as_str()) =>
                {
                    assigned.get_or_insert(target);
                    if let Some(bases) = self.javascript_bases(class, work) {
                        pending.extend(bases);
                    }
                }
                Some(target) => {
                    if found.is_some_and(|previous| {
                        previous.file.path != target.file.path
                            || previous.symbol.qualified_name != target.symbol.qualified_name
                    }) {
                        return None;
                    }
                    found = Some(target);
                }
                None => pending.extend(self.javascript_bases(class, work)?),
            }
        }
        Some((found.or(assigned)?, replaced))
    }

    /// The class of the value that the member at `range` holds. A type written for the
    /// member decides it. Without one it is the class that the only write of the member
    /// constructs, and `const bus = this.bus; bus.go()` has the rules of `this.bus.go()`.
    /// `checked` is the class of an `instanceof` check around it.
    pub(super) fn javascript_held_class(
        &self,
        file: &File<'source>,
        range: ByteRange,
        checked: Option<Target<'source>>,
        read: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let member = (*file.members.get(&range)?)?;
        let target = self.javascript_target(file, range, ReferenceRole::Read, work)?;
        let is_this = EcmaScriptKeyword::This.matches(file.text(member.receiver)?.trim());
        let this = is_this
            .then(|| self.javascript_class_receiver(file, range.start, work))
            .flatten();
        let holder = self.files.of(target)?;
        let written = holder.declared_types.get(&target.symbol.name_range?);
        if let Some(&Some(written)) = written {
            // Behind another value, that value decides a type parameter of its class. The
            // constraint is the type only for `this` in the class that declares both.
            let is_own = this.is_some_and(|(class, _)| {
                class.file.path == target.file.path
                    && class.symbol.range.encloses(target.symbol.range)
            });
            if !is_own && self.javascript_type_parameter(holder, written, work) {
                return None;
            }
            return self.javascript_declared_type(holder, written, work);
        }
        let name = file.text(member.member?)?;
        let owner = this.or_else(|| {
            let class = self.javascript_value_class(file, member.receiver, Some(name), work)?;
            Some((class, MemberMode::Instance))
        });
        let target = match owner {
            Some((class, mode)) => {
                self.javascript_value_holder(class, name, mode, ReferenceRole::Call, work)?
            }
            None => self.javascript_target(file, range, ReferenceRole::Call, work)?,
        };
        let holder = self.files.of(target)?;
        let value = holder.facts.constructed_member(target.symbol.name_range?)?;
        self.javascript_constructed_class(holder, target, value, checked, read, work)
    }

    /// The class whose members the field or `this` member `owner` has when the `new`
    /// expression `value` constructs what it holds. A type written for the field that names
    /// no single declaration comes before the constructed class. When it names no class of the
    /// value, the class `checked` of an `instanceof` check counts if the value extends it.
    fn javascript_constructed_class(
        &self,
        file: &File<'source>,
        owner: Target<'source>,
        value: ByteRange,
        checked: Option<Target<'source>>,
        read: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let class = self.javascript_call_result(file, value, work)?;
        let Some(written) = file.javascript_field_type(owner.symbol, value) else {
            return Some(class);
        };
        match self.javascript_written_class(file, written, class, read, work) {
            WrittenClass::Named(named) => Some(named),
            // A type that is not understood does not show that the class is wrong.
            WrittenClass::Unclear => Some(class),
            WrittenClass::Absent => checked.filter(|&checked| {
                let (line, _) = self.javascript_class_line(class, work);
                line.iter().any(|&base| is_same_type(base, checked))
            }),
        }
    }

    /// Which class the written type at `written` names for an instance of `class`: the class
    /// itself or the nearest one it extends. `bus: Bus | Other` has the members of `Bus`.
    fn javascript_written_class(
        &self,
        file: &File<'source>,
        written: ByteRange,
        class: Target<'source>,
        read: Option<&str>,
        work: &mut Work,
    ) -> WrittenClass<'source> {
        let (line, _) = self.javascript_class_line(class, work);
        let mut nearest = line.len();
        let mut alternative = None;
        let start = work.used;
        let mut pending = vec![(file, written, false)];
        let mut seen = BTreeSet::new();
        // Follow each alias or selected property once, including across imports.
        while let Some((source, range, joined)) = pending.pop() {
            if !work.javascript_walk_step(
                start,
                file.document.path.as_str(),
                file.text(written).unwrap_or_default(),
            ) {
                return WrittenClass::Absent;
            }
            if !seen.insert((source.document.path, range, joined)) {
                continue;
            }
            let Some(text) = source.text(range) else {
                return WrittenClass::Unclear;
            };
            let names = match type_operands(text, joined) {
                TypeOperands::Open => return WrittenClass::Absent,
                TypeOperands::Unclear => return WrittenClass::Unclear,
                TypeOperands::Names(names) => names,
            };
            for (name, intersected) in names {
                if !work.javascript_walk_step(
                    start,
                    file.document.path.as_str(),
                    file.text(written).unwrap_or_default(),
                ) {
                    return WrittenClass::Absent;
                }
                let Some(written) = range_in(range, &name) else {
                    return WrittenClass::Unclear;
                };
                let Some((target, selected)) = self.javascript_type_operand(source, written, work)
                else {
                    return WrittenClass::Unclear;
                };
                if selected || EcmaScriptSymbolKind::TypeAlias.matches(target.symbol.kind) {
                    let Some(holder) = self.files.of(target) else {
                        return WrittenClass::Unclear;
                    };
                    let Some(value) = holder.javascript_type_value(target.symbol, selected) else {
                        return WrittenClass::Unclear;
                    };
                    if !selected
                        && holder
                            .text(value)
                            .is_some_and(|text| is_object_type(without_end(text).trim()))
                        && let Some(member) = read
                        && self
                            .javascript_instance_key(target, member, ReferenceRole::Read, work)
                            .is_some()
                    {
                        alternative = Some(target);
                    }
                    pending.push((holder, value, intersected));
                    continue;
                }
                let (bases, is_open) = self.javascript_class_line(target, work);
                if is_open && !line.iter().any(|&class| is_same_type(class, target)) {
                    return WrittenClass::Unclear;
                }
                // A shared base counts only where the written type inherits its member.
                if let Some(place) = line
                    .iter()
                    .position(|&class| bases.iter().any(|&base| is_same_type(class, base)))
                {
                    if let Some(member) = read
                        && !is_same_type(target, line[place])
                        && let Some(written) =
                            self.javascript_instance_key(target, member, ReferenceRole::Read, work)
                        && self
                            .javascript_instance_key(line[place], member, ReferenceRole::Read, work)
                            .is_none_or(|base| !is_same_type(base, written))
                    {
                        alternative = Some(target);
                        continue;
                    }
                    nearest = nearest.min(place);
                }
            }
        }
        line.get(nearest)
            .copied()
            .or(alternative)
            .map_or(WrittenClass::Absent, WrittenClass::Named)
    }

    /// One named type, optionally selecting a single literal property.
    fn javascript_type_operand(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(Target<'source>, bool)> {
        let text = file.text(range)?;
        let Some((name, key)) = text.split_once('[') else {
            return Some((self.javascript_declared_type(file, range, work)?, false));
        };
        let raw = key.strip_suffix(']')?;
        let key = raw.trim();
        let literal = if is_string_literal(key) {
            key
        } else {
            let at = name.len() + 1 + raw.find(key)?;
            let alias =
                self.javascript_declared_type(file, range_in(range, &(at..at + key.len()))?, work)?;
            if !EcmaScriptSymbolKind::TypeAlias.matches(alias.symbol.kind) {
                return None;
            }
            let holder = self.files.of(alias)?;
            let value = holder.javascript_type_value(alias.symbol, false)?;
            let literal = without_end(holder.text(value)?).trim();
            is_string_literal(literal).then_some(literal)?
        };
        let key = rift_syntax::ecmascript_property_name(literal)?;
        let owner = self.javascript_declared_type(
            file,
            range_in(range, &(0..name.trim_end().len()))?,
            work,
        )?;
        let (property, _) = self.javascript_found_member(
            owner,
            &key,
            false,
            MemberMode::Instance,
            ReferenceRole::Read,
            work,
        )?;
        Some((property, true))
    }

    /// `class` and every class or interface it extends, each before those it extends, and
    /// whether one of them extends something that is not understood, as `Omit<Bus, 'size'>`.
    pub(super) fn javascript_class_line(
        &self,
        class: Target<'source>,
        work: &mut Work,
    ) -> (Vec<Target<'source>>, bool) {
        let mut line = vec![class];
        let mut is_open = false;
        let mut next = 0;
        while let Some(&class) = line.get(next) {
            work.charge();
            let bases = self.javascript_written_bases(class, work);
            is_open |= bases.is_none();
            for base in bases.unwrap_or_default() {
                match base {
                    Some(base) if names_members(base) => {
                        if !line.iter().any(|&known| is_same_type(known, base)) {
                            line.push(base);
                        }
                    }
                    _ => is_open = true,
                }
            }
            next += 1;
        }
        (line, is_open)
    }

    /// Whether a write in the class's file gives `member` of `class` another value.
    ///
    /// Only a write that names the member counts: a dotted name or a quoted literal key. A
    /// computed key states no member, so it leaves every declared member as declared.
    /// A write changes a member of the object its receiver denotes. Source establishes
    /// that object as this class through `this` inside the class, the class name, its
    /// `prototype`, or a binding declared or constructed as the class. Any other receiver
    /// names another object, whatever property it writes. A member stored back bound to its
    /// own receiver is the same member. The write that constructs the member, named by
    /// `constructed`, declares it.
    fn javascript_member_replaced(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        member: &str,
        field: Option<Target<'source>>,
        constructed: Option<rift_syntax::ByteRange>,
        work: &mut Work,
    ) -> bool {
        for ordinal in file
            .assignments
            .writes_to(member, class.symbol.item_range.start)
        {
            #[cfg(test)]
            WRITE_VISITS.set(WRITE_VISITS.get() + 1);
            work.charge();
            let range = file.facts.assignments()[ordinal];
            let start = range.start;
            let target = file.text(range).expect("indexed assignment").trim();
            let Some((receiver, Some(property))) = super::written_member(target) else {
                continue;
            };
            let end = start.saturating_add(target.len() as u64);
            if property == member
                && (super::rebinds_itself(file.document.source, target, receiver, end)
                    || constructed.is_some_and(|name| name.end == end))
            {
                continue;
            }
            // A function or an object literal written in place through `this` declares
            // another contribution of the member (D38): the call still targets the member. Writes
            // through other receivers keep the refusal.
            if property == member
                && receiver.trim() == EcmaScriptKeyword::This.as_str()
                && file.function_writes.contains(&start)
            {
                continue;
            }
            // A subclass that writes the member through `this` gives its instances another
            // value than the one the class constructs.
            let subclass_write = constructed.is_some()
                && receiver.trim() == EcmaScriptKeyword::This.as_str()
                && self.javascript_subclass_receiver(file, class, start, work);
            if !(subclass_write
                || self.javascript_receiver_denotes(file, class, receiver, start, work))
            {
                continue;
            }
            // The written signature establishes a direct call after a write through
            // `this` or a checked copy of the same field between instances.
            if property == member
                && !matches!(
                    EcmaScriptWellKnownName::parse(property),
                    Some(EcmaScriptWellKnownName::Constructor | EcmaScriptWellKnownName::Prototype)
                )
                && field.is_some_and(|field| {
                    (receiver.trim() == EcmaScriptKeyword::This.as_str()
                        || (!field.symbol.kinds.contains(&SymbolKind::Static)
                            && self
                                .javascript_same_field_copy(
                                    file,
                                    class,
                                    rift_syntax::ByteRange { start, end },
                                    member,
                                    work,
                                )
                                .is_some()))
                        && self.javascript_declared_signature(field, false, work)
                })
            {
                continue;
            }
            return true;
        }
        false
    }

    /// Whether `this` at `position` is an instance of a class that extends `class`. An
    /// exhausted budget answers yes, which keeps the refusal.
    fn javascript_subclass_receiver(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        position: u64,
        work: &mut Work,
    ) -> bool {
        let Some((owner, _)) = self.javascript_class_receiver(file, position, work) else {
            return false;
        };
        let mut pending = vec![owner];
        let mut visited = BTreeSet::new();
        while let Some(current) = pending.pop() {
            work.charge();
            if !visited.insert((current.file.path, current.symbol.qualified_name.as_str())) {
                continue;
            }
            for base in self.javascript_bases(current, work).unwrap_or_default() {
                if base.file.path == class.file.path && std::ptr::eq(base.symbol, class.symbol) {
                    return true;
                }
                pending.push(base);
            }
        }
        false
    }

    /// Whether this write copies the same declared field between instances of one class.
    fn javascript_same_field_copy(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        target: rift_syntax::ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<()> {
        let copies = file.facts.member_copies();
        let position = copies
            .binary_search_by_key(&target.start, |copy| copy.target.start)
            .ok()?;
        let copy = copies.get(position).filter(|copy| copy.target == target)?;
        if file.blocked(target.start) {
            return None;
        }
        let written = file.members.get(&copy.target).copied().flatten()?;
        let value = file.members.get(&copy.value).copied().flatten()?;
        if file.text(value.receiver)? != EcmaScriptKeyword::This.as_str()
            || file.text(written.member?)? != member
            || file.text(value.member?)? != member
        {
            return None;
        }
        let name = file.text(written.receiver)?;
        let binding = super::javascript::js_binding(
            file,
            &self.javascript,
            name,
            written.receiver.start,
            ReferenceRole::Read,
            work,
        )?;
        let rift_syntax::StaticBindingKind::JavaScriptConstInstance { constructor } = binding.kind
        else {
            return None;
        };
        if file
            .assignments
            .name_writes
            .get(name)
            .is_some_and(|writes| writes.iter().any(|&write| binding.scope.contains(write)))
        {
            return None;
        }
        let (source, MemberMode::Instance) =
            self.javascript_class_receiver(file, value.receiver.start, work)?
        else {
            return None;
        };
        let destination = self.javascript_target(file, constructor, ReferenceRole::Call, work)?;
        [source, destination]
            .into_iter()
            .all(|owner| {
                owner.file.path == class.file.path && std::ptr::eq(owner.symbol, class.symbol)
            })
            .then_some(())
    }

    fn javascript_receiver_denotes(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        receiver: &str,
        position: u64,
        work: &mut Work,
    ) -> bool {
        let same = |target: Target<'source>| {
            target.file.path == class.file.path && std::ptr::eq(target.symbol, class.symbol)
        };
        let mut receiver = receiver.trim();
        // `(this as any)` and `item!` denote the same object as the expression they wrap.
        loop {
            let inner = receiver
                .strip_prefix('(')
                .and_then(|inner| inner.strip_suffix(')'))
                .map(|inner| inner.split(" as ").next().unwrap_or(inner))
                .or_else(|| receiver.strip_suffix('!'));
            match inner {
                Some(inner) => receiver = inner.trim(),
                None => break,
            }
        }
        if receiver == EcmaScriptKeyword::This.as_str() {
            return self
                .javascript_class_receiver(file, position, work)
                .is_some_and(|(owner, _)| same(owner));
        }
        let name = receiver
            .strip_suffix(EcmaScriptWellKnownName::Prototype.as_str())
            .and_then(|head| head.strip_suffix('.'))
            .unwrap_or(receiver)
            .trim();
        if name.contains(['.', '[', '(', ' ']) {
            return false;
        }
        let Some(binding) = super::javascript::js_binding(
            file,
            &self.javascript,
            name,
            position,
            ReferenceRole::Read,
            work,
        ) else {
            return false;
        };
        let written = file.target_at(binding.name);
        if written.is_some_and(same) {
            return true;
        }
        if name.len() != receiver.len() {
            return false;
        }
        // A variable that still holds a class's original value writes the same
        // object. Resolve a bare initializer name in the scope where it was written.
        if let Some(value) = written
            .filter(|target| {
                target.symbol.syntax_element_kind
                    == Some(EcmaScriptNodeKind::VariableDeclarator.as_str())
            })
            .and_then(|target| target.symbol.body_range)
            && !file.javascript_binding_reassigned(binding)
            && let Some(name) = file.text(value)
            && let Some(source) = super::javascript::js_binding(
                file,
                &self.javascript,
                name,
                value.start,
                ReferenceRole::Read,
                work,
            )
            && file.target_at(source.name).is_some_and(same)
        {
            return true;
        }
        if let Some(&Some(annotation)) = file.declared_types.get(&binding.name) {
            return self
                .javascript_declared_type(file, annotation, work)
                .is_some_and(same);
        }
        match binding.kind {
            rift_syntax::StaticBindingKind::JavaScriptInstance { constructor }
            | rift_syntax::StaticBindingKind::JavaScriptConstInstance { constructor } => self
                .javascript_target(file, constructor, ReferenceRole::Call, work)
                .is_some_and(same),
            _ => false,
        }
    }

    pub(super) fn javascript_bases(
        &self,
        class: Target<'source>,
        work: &mut Work,
    ) -> Option<Vec<Target<'source>>> {
        let bases = self.javascript_written_bases(class, work)?;
        Some(bases.into_iter().flatten().collect())
    }

    /// One entry for each `extends` of `class`, without a target where it names none.
    fn javascript_written_bases(
        &self,
        class: Target<'source>,
        work: &mut Work,
    ) -> Option<Vec<Option<Target<'source>>>> {
        let file = self.files.of(class)?;
        let mut bases = Vec::new();
        for edge in file.facts.heritage_edges() {
            work.charge();
            if edge.kind == EdgeKind::Extends && Some(edge.from) == class.symbol.name_range {
                bases.push(self.javascript_heritage_target(file, edge, work));
            }
        }
        Some(bases)
    }
}

/// What a written type says of the class whose instance the field holds.
enum WrittenClass<'source> {
    /// It names the class, or this one that the class extends.
    Named(Target<'source>),
    /// It has a part that the lookup does not understand.
    Unclear,
    /// It is understood and names neither the class nor one it extends.
    Absent,
}

/// Whether a declaration states its members itself, as an alias does not.
fn names_members(base: Target<'_>) -> bool {
    [EcmaScriptSymbolKind::Class, EcmaScriptSymbolKind::Interface]
        .iter()
        .any(|kind| kind.matches(base.symbol.kind))
}

/// Whether both are one type: a class and an interface with its name are merged.
pub(super) fn is_same_type(left: Target<'_>, right: Target<'_>) -> bool {
    left.file.path == right.file.path && left.symbol.qualified_name == right.symbol.qualified_name
}

/// The place of `part` of the text at `whole` in the file.
pub(super) fn range_in(whole: ByteRange, part: &Range<usize>) -> Option<ByteRange> {
    Some(ByteRange {
        start: whole.start.checked_add(u64::try_from(part.start).ok()?)?,
        end: whole.start.checked_add(u64::try_from(part.end).ok()?)?,
    })
}

/// The parts of a union or an intersection.
pub(super) enum TypeOperands {
    /// `any` or `unknown`: the value has no members.
    Open,
    /// A part is written in a form that is not read, such as `Holder['bus']`.
    Unclear,
    /// Where the names of declarations stand. Primitive, function and object types are read
    /// and name none.
    Names(Vec<(Range<usize>, bool)>),
}

/// Reads the union or intersection `text`: `Bus` and `Other` in
/// `Bus | (Other<T> & { size: number }) | null`.
pub(super) fn type_operands(text: &str, joined: bool) -> TypeOperands {
    // A comment can stand anywhere in a type.
    if ["/*", "//"].iter().any(|comment| text.contains(comment)) {
        return TypeOperands::Unclear;
    }
    let text = without_end(text);
    let mut names = Vec::new();
    let mut is_clear = true;
    let mut pending = vec![(0, text, joined)];
    while let Some((start, text, is_joined)) = pending.pop() {
        let parts = match type_parts(text) {
            TypeParts::Function => continue,
            TypeParts::Conditional => {
                is_clear = false;
                continue;
            }
            TypeParts::Operands(parts) => parts,
        };
        for (at, operand, is_intersected) in parts {
            let start = start + at;
            // `Bus & unknown` is `Bus`, and `Bus | unknown` is `unknown`.
            let is_joined = is_joined || is_intersected;
            let inner = operand.strip_prefix('(');
            if let Some(inner) = inner.and_then(|inner| inner.strip_suffix(')')) {
                pending.push((start + 1, inner, is_joined));
                continue;
            }
            match EcmaScriptPredefinedType::parse(operand) {
                Some(EcmaScriptPredefinedType::Any) => return TypeOperands::Open,
                Some(EcmaScriptPredefinedType::Unknown) if !is_joined => {
                    return TypeOperands::Open;
                }
                Some(_) => continue,
                None => {}
            }
            if operand.is_empty() || is_string_literal(operand) || is_object_type(operand) {
                continue;
            }
            if let Some((owner, key)) = operand.split_once('[')
                && type_name(owner.trim()).is_some()
                && key.strip_suffix(']').is_some_and(|key| {
                    is_string_literal(key.trim()) || type_name(key.trim()).is_some()
                })
            {
                names.push((start..start + operand.len(), is_joined));
                continue;
            }
            match type_name(operand) {
                Some(name) => names.push((start..start + name.len(), is_joined)),
                None => is_clear = false,
            }
        }
    }
    if is_clear {
        TypeOperands::Names(names)
    } else {
        TypeOperands::Unclear
    }
}

/// How a written type is put together.
enum TypeParts<'text> {
    Function,
    Conditional,
    /// The parts between `|` and `&`, each with its start and whether an `&` stands beside it.
    Operands(Vec<(usize, &'text str, bool)>),
}

/// Splits the written type `text` at the signs outside brackets.
fn type_parts(text: &str) -> TypeParts<'_> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    let mut previous = ' ';
    let mut is_function = false;
    let mut is_intersected = false;
    for (at, character) in text.char_indices() {
        match character {
            '>' if previous == '=' => is_function |= depth == 0,
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            '?' | ':' if depth == 0 => return TypeParts::Conditional,
            '|' | '&' if depth == 0 => {
                parts.push((start, &text[start..at], is_intersected || character == '&'));
                is_intersected = character == '&';
                start = at + 1;
            }
            _ => {}
        }
        previous = character;
    }
    if is_function {
        return TypeParts::Function;
    }
    parts.push((start, &text[start..], is_intersected));
    for (start, part, _) in &mut parts {
        let trimmed = part.trim_start();
        *start += part.len() - trimmed.len();
        *part = trimmed.trim_end();
    }
    TypeParts::Operands(parts)
}

/// What stands beside the names of declarations in a written type.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TypeRest {
    Nothing,
    /// Values without the members of a class, as in `Bus | string`.
    Values,
    /// `null` or `undefined`, which count only in strict mode, or a type that names no
    /// declaration, such as `{ size: number }`.
    Unclear,
}

/// Reads what stands beside the names in the union `text`.
pub(super) fn type_rest(text: &str) -> TypeRest {
    let TypeParts::Operands(parts) = type_parts(without_end(text)) else {
        return TypeRest::Unclear;
    };
    // A type can start with a `|` that joins nothing.
    let parts = parts.iter().filter(|(_, part, _)| !part.is_empty());
    let rests = parts.map(
        |&(_, part, _)| match EcmaScriptPredefinedType::parse(part) {
            None if is_string_literal(part) => TypeRest::Values,
            None if type_name(part).is_some() => TypeRest::Nothing,
            None
            | Some(
                EcmaScriptPredefinedType::Any
                | EcmaScriptPredefinedType::Unknown
                | EcmaScriptPredefinedType::Never
                | EcmaScriptPredefinedType::Void
                | EcmaScriptPredefinedType::Undefined
                | EcmaScriptPredefinedType::Null,
            ) => TypeRest::Unclear,
            Some(_) => TypeRest::Values,
        },
    );
    rests.max().unwrap_or(TypeRest::Unclear)
}

/// Skip trivia before the colon and before the first type.
fn skip_type_comments(mut text: &str) -> Option<&str> {
    loop {
        text = text.trim_start();
        if let Some(rest) = text.strip_prefix("/*") {
            text = rest.split_once("*/")?.1;
        } else if let Some(rest) = text.strip_prefix("//") {
            text = rest.split_once(['\n', '\r'])?.1;
        } else {
            return Some(text);
        }
    }
}

fn without_end(text: &str) -> &str {
    let text = text.trim_end();
    text.strip_suffix(['=', ';']).unwrap_or(text)
}

/// Whether `operand` is one string, as in `'none' | Bus`.
fn is_string_literal(operand: &str) -> bool {
    ['\'', '"'].iter().any(|&quote| {
        operand
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
            .is_some_and(|text| !text.contains(quote))
    })
}

/// Whether `operand` states its members itself. `{ [K in keyof Bus]: Bus[K] }` takes them from
/// another type.
fn is_object_type(operand: &str) -> bool {
    let is_mapped = operand.split_once('[').is_some_and(|(_, key)| {
        key.split_whitespace()
            .nth(1)
            .is_some_and(|word| EcmaScriptKeyword::In.matches(word))
    });
    operand.starts_with('{') && operand.ends_with('}') && !is_mapped
}

/// The name of a declaration that `operand` consists of, without its type arguments.
fn type_name(operand: &str) -> Option<&str> {
    let is_name = |letter: char| letter.is_alphanumeric() || "_$.".contains(letter);
    let length = operand
        .find(|letter: char| !is_name(letter))
        .unwrap_or(operand.len());
    let (name, arguments) = operand.split_at(length);
    let is_whole =
        arguments.is_empty() || arguments.trim_start().starts_with('<') && arguments.ends_with('>');
    (!name.is_empty() && is_whole).then_some(name)
}

/// Whether `symbol` is a variable or function that code declares. It has the qualified name
/// `f.x` when it stands in `f`, but a function, a class and an object literal have no such
/// member: a member of theirs is a method, a property or an assignment.
fn is_local_name(symbol: &rift_syntax::SyntaxSymbol) -> bool {
    matches!(
        EcmaScriptSymbolKind::parse(symbol.kind),
        Some(EcmaScriptSymbolKind::Variable | EcmaScriptSymbolKind::Function)
    ) && symbol.syntax_element_kind != Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
}

fn assigned_member(owner: Target<'_>, target: Target<'_>) -> bool {
    EcmaScriptNodeKind::AssignmentExpression.as_str()
        == target.symbol.syntax_element_kind.unwrap_or_default()
        && EcmaScriptSymbolKind::Method.matches(target.symbol.kind)
        && (!matches!(
            EcmaScriptSymbolKind::parse(owner.symbol.kind),
            Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Class)
        ) || target.symbol.kinds.contains(&SymbolKind::Static))
}

/// Whether `symbol` holds the declarations written inside it as its members.
fn javascript_is_namespace(symbol: &rift_syntax::SyntaxSymbol) -> bool {
    matches!(
        EcmaScriptSymbolKind::parse(symbol.kind),
        Some(
            EcmaScriptSymbolKind::Namespace
                | EcmaScriptSymbolKind::Enum
                | EcmaScriptSymbolKind::Object
        )
    )
}

impl<'source> File<'source> {
    /// Whether the member that `write` assigns inside the object literal at `object` belongs
    /// to something else: to a function, a class, or a variable that never holds the literal.
    /// A member of `exports` has no declaration it belongs to. Of several with one name, as
    /// `self` in a function and in a callback there, one that may hold the literal is enough.
    fn writes_beside_literal(
        &self,
        write: &rift_syntax::SyntaxSymbol,
        object: rift_syntax::ByteRange,
        work: &mut Work,
    ) -> bool {
        let is_member = matches!(
            EcmaScriptSymbolKind::parse(write.kind),
            Some(EcmaScriptSymbolKind::Method | EcmaScriptSymbolKind::ClassProperty)
        );
        let Some(owner) = write.container.as_deref().filter(|_| is_member) else {
            return false;
        };
        let mut owners = self.named(owner).peekable();
        owners.peek().is_some()
            && !owners.any(|owner| {
                self.may_hold_literal(owner, object)
                    || self
                        .javascript_second_name(owner, work)
                        .is_some_and(|named| self.may_hold_literal(named, object))
            })
    }

    /// Whether `variable` is declared with the object literal at `object`, or is written
    /// again and could hold it then.
    fn may_hold_literal(
        &self,
        variable: &rift_syntax::SyntaxSymbol,
        object: rift_syntax::ByteRange,
    ) -> bool {
        if !EcmaScriptSymbolKind::Variable.matches(variable.kind)
            || variable.kinds.contains(&SymbolKind::Callable)
        {
            return false;
        }
        // In `{ part: {} }` the variable holds the outer literal alone.
        variable.body_range.is_some_and(|value| {
            value.encloses(object)
                && (value.start == object.start
                    || self.text(value).is_some_and(|text| !text.starts_with('{')))
        }) || self.is_written_again(variable)
    }

    fn is_written_again(&self, variable: &rift_syntax::SyntaxSymbol) -> bool {
        let bindings = self.by_name.get(variable.name.as_str());
        bindings.into_iter().flatten().any(|binding| {
            Some(binding.name) == variable.name_range && self.javascript_binding_reassigned(binding)
        })
    }

    /// The variable `api` that `alias` is a second name of: `const self = api`. The value is
    /// the name alone, and `alias` holds nothing else later.
    fn javascript_second_name(
        &self,
        alias: &rift_syntax::SyntaxSymbol,
        work: &mut Work,
    ) -> Option<&'source rift_syntax::SyntaxSymbol> {
        let value = alias.body_range?;
        let name = self.text(value)?;
        let before = self.text(rift_syntax::ByteRange {
            start: 0,
            end: alias.item_range.start,
        })?;
        let before = before.trim_end();
        // Behind a comma stands a further name of a declaration.
        let is_constant =
            before.ends_with(EcmaScriptKeyword::Const.as_str()) || before.ends_with(',');
        if !is_constant
            || !EcmaScriptSymbolKind::Variable.matches(alias.kind)
            || self.is_written_again(alias)
        {
            return None;
        }
        // A function of the literal runs once the name is bound, so its place is not asked.
        let mut named = None;
        self.innermost_bindings(
            name,
            value.start,
            work,
            |_| true,
            |binding, is_first| named = is_first.then_some(binding),
        );
        self.target_at(named?.name).map(|target| target.symbol)
    }

    /// A plain name with a single binding can only pass the direct comparison
    /// in `javascript_receiver_denotes` unless its initializer names a binding,
    /// its type is written, or it is constructed. Leave those lookups with the
    /// caller so each reader still records the questions it asks.
    pub(super) fn javascript_write_owner(&self, receiver: &str) -> Option<u64> {
        use rift_syntax::StaticBindingKind::{JavaScriptConstInstance, JavaScriptInstance};

        if !self
            .language
            .is_some_and(rift_syntax::ShippedLanguage::is_ecmascript)
            || receiver == EcmaScriptKeyword::This.as_str()
            || receiver.contains(['(', '.', '!'])
        {
            return None;
        }
        let [binding] = self.by_name.get(receiver)?.as_slice() else {
            return None;
        };
        if matches!(
            binding.kind,
            JavaScriptInstance { .. } | JavaScriptConstInstance { .. }
        ) || matches!(self.declared_types.get(&binding.name), Some(Some(_)))
        {
            return None;
        }
        let symbol = self.target_at(binding.name)?.symbol;
        if symbol.syntax_element_kind == Some(EcmaScriptNodeKind::VariableDeclarator.as_str())
            && let Some(value) = symbol.body_range.and_then(|range| self.text(range))
            && self.by_name.contains_key(value)
        {
            return None;
        }
        Some(symbol.item_range.start)
    }

    pub(super) fn index_javascript_object_write(
        &mut self,
        member: &rift_syntax::StaticMember,
        name: Option<Cow<'source, str>>,
        work: &mut Work,
    ) {
        let Some(receiver) = self.text(member.receiver) else {
            return;
        };
        let binding = match self.binding(receiver, member.receiver.start, |_| true, work) {
            super::Binding::Found(binding)
                if matches!(
                    binding.kind,
                    rift_syntax::StaticBindingKind::Local
                        | rift_syntax::StaticBindingKind::JavaScriptClassValue { .. }
                ) =>
            {
                binding
            }
            super::Binding::Blocked => {
                self.unknown_member_writes.insert(Some(receiver));
                return;
            }
            _ => return,
        };
        self.member_writes
            .entry((binding.name, name))
            .and_modify(|position| {
                if *position != Some(member.range.start) {
                    *position = None;
                }
            })
            .or_insert(Some(member.range.start));
    }

    fn javascript_member_is_stable(
        &self,
        owner: &rift_syntax::SyntaxSymbol,
        member: &str,
        target: &rift_syntax::SyntaxSymbol,
    ) -> bool {
        if self.javascript_reassigned(&owner.name, None)
            || self.unknown_member_writes.contains(&None)
            || self
                .unknown_member_writes
                .contains(&Some(owner.name.as_str()))
        {
            return false;
        }
        let Some(name) = owner.name_range else {
            return false;
        };
        if self.member_writes.contains_key(&(name, None)) {
            return false;
        }
        match self.member_writes.get(&(name, Some(Cow::Borrowed(member)))) {
            None => true,
            Some(Some(position)) => {
                target.syntax_element_kind
                    == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
                    && *position == target.item_range.start
            }
            Some(None) => false,
        }
    }

    pub(super) fn javascript_container(
        &self,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut found = None;
        for symbol in self.named(name) {
            work.charge();
            if matches!(
                EcmaScriptSymbolKind::parse(symbol.kind),
                Some(EcmaScriptSymbolKind::Class | EcmaScriptSymbolKind::Interface)
            ) {
                if found.is_some() {
                    return None;
                }
                found = Some(Target {
                    file: self.document,
                    symbol,
                });
            }
        }
        found
    }

    /// The `this` write of `class` that constructs the member `field` declares without a
    /// value or a written type: the declaration leaves the value to that write.
    fn javascript_constructing_write(
        &self,
        field: Target<'source>,
        class: Target<'source>,
    ) -> Option<Target<'source>> {
        let name = field.symbol.name_range?;
        if !self.facts.valueless_field(name) || self.declared_types.contains_key(&name) {
            return None;
        }
        let static_field = field.symbol.kinds.contains(&SymbolKind::Static);
        self.named(&field.symbol.qualified_name)
            .find(|symbol| {
                symbol.syntax_element_kind
                    == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
                    && class.symbol.range.encloses(symbol.range)
                    && symbol.kinds.contains(&SymbolKind::Static) == static_field
                    && symbol
                        .name_range
                        .is_some_and(|name| self.facts.constructed_member(name).is_some())
            })
            .map(|symbol| Target {
                file: self.document,
                symbol,
            })
    }

    /// The field that `owner` declares or that it writes through `this`. The declaration stands
    /// apart from the write that gives its value.
    pub(super) fn javascript_field(
        &self,
        owner: &'source rift_syntax::SyntaxSymbol,
    ) -> Option<&'source rift_syntax::SyntaxSymbol> {
        if owner.syntax_element_kind != Some(EcmaScriptNodeKind::AssignmentExpression.as_str()) {
            return Some(owner);
        }
        let is_static = owner.kinds.contains(&SymbolKind::Static);
        self.named(&owner.qualified_name).find(|field| {
            field.kinds.contains(&SymbolKind::Static) == is_static
                && field
                    .name_range
                    .is_some_and(|name| self.facts.valueless_field(name))
        })
    }

    fn javascript_type_value(
        &self,
        symbol: &rift_syntax::SyntaxSymbol,
        selected: bool,
    ) -> Option<ByteRange> {
        let end = symbol.item_range.end;
        let after = self.text(ByteRange {
            start: symbol.name_range?.end,
            end,
        })?;
        let after = skip_type_comments(after)?;
        let value = if selected {
            after
                .strip_prefix('?')
                .unwrap_or(after)
                .trim_start()
                .strip_prefix(':')?
        } else {
            after.strip_prefix('=')?
        };
        let value = skip_type_comments(value)?;
        Some(ByteRange {
            start: end.checked_sub(u64::try_from(value.len()).ok()?)?,
            end,
        })
    }

    /// The type written for the field that `owner` declares or that it writes through `this`,
    /// up to the value or the end of the field: `Bus | Other = ` in
    /// `bus?: Bus | Other = new Bus()`. `value` is the value of `owner`.
    fn javascript_field_type(
        &self,
        owner: &'source rift_syntax::SyntaxSymbol,
        value: ByteRange,
    ) -> Option<ByteRange> {
        let field = self.javascript_field(owner)?;
        let name = field.name_range?;
        let end = if std::ptr::eq(field, owner) {
            value.start
        } else {
            field.item_range.end
        };
        let behind = self.text(ByteRange {
            start: name.end,
            end,
        })?;
        let behind = skip_type_comments(behind)?;
        let behind = behind.strip_prefix(['?', '!']).unwrap_or(behind);
        let written = skip_type_comments(skip_type_comments(behind)?.strip_prefix(':')?)?;
        let start = end.checked_sub(u64::try_from(written.len()).ok()?)?;
        Some(ByteRange { start, end })
    }

    /// The last direct pair for a key of this literal, including repeated decoded keys.
    /// Both searches use source-ordered tables; no pass over the other keys is needed.
    fn javascript_last_literal_key(
        &self,
        owner: Target<'source>,
        member: &str,
    ) -> Option<Target<'source>> {
        if owner
            .symbol
            .name_range
            .is_some_and(|name| self.declared_types.contains_key(&name))
        {
            return None;
        }
        let name = rift_syntax::ecmascript_qualified_name(&owner.symbol.qualified_name, member);
        let symbols = self.document.facts.symbols();
        let ordinal = self.declarations().names(&name, symbols).last()?;
        let symbol = &symbols[*ordinal];
        let bodies = self.facts.body_members();
        let body = bodies
            .binary_search_by_key(&symbol.item_range, |row| row.member)
            .ok()?;
        (EcmaScriptNodeKind::Pair.matches(symbol.syntax_element_kind?)
            && Some(bodies[body].body) == owner.symbol.body_range
            && symbol.name == member)
            .then_some(Target {
                file: self.document,
                symbol,
            })
    }

    /// Whether the variable `name` has the type of its value: no type is written for it, not
    /// even one that names no declaration, as in `const next: any = first`.
    pub(super) fn takes_type_of(&self, name: ByteRange, value: ByteRange) -> bool {
        let between = ByteRange {
            start: name.end,
            end: value.start,
        };
        self.text(between)
            .is_some_and(|text| EcmaScriptToken::Equals.matches(text.trim()))
    }

    /// Whether the value written for `symbol` is an object literal.
    fn javascript_holds_object(&self, symbol: &rift_syntax::SyntaxSymbol) -> bool {
        matches!(
            EcmaScriptSymbolKind::parse(symbol.kind),
            Some(
                EcmaScriptSymbolKind::Variable
                    | EcmaScriptSymbolKind::Property
                    | EcmaScriptSymbolKind::Object
            )
        ) && symbol
            .body_range
            .and_then(|range| self.text(range))
            .is_some_and(|value| value.starts_with('{'))
    }

    /// Repeated members of an asserted literal are resolved in the literal itself.
    pub(super) fn asserted_literal_member(
        &self,
        name: ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let owner = self.target_at(name)?;
        let value = Index::javascript_alias_initializer(owner)?;
        if self.javascript_values().get(&value)?.kind != rift_syntax::StaticValueKind::Assertion
            || !self.takes_type_of(name, value)
        {
            return None;
        }
        self.javascript_repeated_member(owner.symbol, member, work)
    }

    /// The member `member` of the object literal that `owner` holds, when several declarations
    /// have its qualified name: a function without a name in the literal gives its own names
    /// and the members of its literals the same one.
    fn javascript_repeated_member(
        &self,
        owner: &rift_syntax::SyntaxSymbol,
        member: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.named(&format!("{}.{member}", owner.qualified_name))
            .nth(1)?;
        let value = owner.body_range?;
        // `{ .. } as const` is a value that starts with its literal.
        let literal = self
            .facts
            .object_members()
            .iter()
            .map(|&(_, object)| object)
            .filter(|object| object.start == value.start && value.encloses(*object))
            .max_by_key(|object| object.end)
            .unwrap_or(value);
        Index::javascript_literal_member(self, literal, member, work)
    }

    /// Whether `new` on the function `owner` can give an object with the member `symbol` of a
    /// literal written in it. It does when the function returns the literal. It cannot when
    /// the member stands in another member of a returned literal, or when the literal only
    /// goes to a statement that sees nothing else of the function: `later({ go() {} });`. Any other literal can
    /// become part of the object, as in `return Object.freeze({ .. })` or `mix(this, { .. })`.
    fn javascript_constructs_member(
        &self,
        owner: &rift_syntax::SyntaxSymbol,
        symbol: &rift_syntax::SyntaxSymbol,
        work: &mut Work,
    ) -> bool {
        let Some(name) = owner.name_range else {
            return false;
        };
        record_result(self.document.path.as_str(), &owner.qualified_name);
        let values = self.callbacks.returned_values(name);
        let branches = || {
            let branches = self.facts.returned_branch_objects().iter();
            branches
                .filter(|(function, _)| *function == name)
                .map(|&(_, object)| object)
        };
        let returned = values
            .iter()
            .filter_map(|value| value.object())
            .chain(branches())
            .find(|object| object.encloses(symbol.item_range));
        if let Some(object) = returned {
            // What stands in the value of another member is not a member itself. A literal in
            // a spread, as in `{ ...wrap({ go() {} }) }`, can give the object its members.
            let mut entries = self.facts.object_members().iter();
            return !entries.any(|&(entry, holder)| {
                holder == object && entry != symbol.item_range && entry.encloses(symbol.item_range)
            });
        }
        // Each conditional return with two literals has one value and two branches.
        let conditional = branches().count() / 2;
        let others = values
            .iter()
            .filter(|value| matches!(value, StaticReturn::Instance(_) | StaticReturn::Other))
            .count();
        others > conditional || !self.goes_to_a_call_alone(owner, symbol.item_range, work)
    }

    /// Whether the literal with the member at `member` is the only argument of a call that is
    /// a statement of its own, by a name that `function` does not declare itself.
    fn goes_to_a_call_alone(
        &self,
        function: &rift_syntax::SyntaxSymbol,
        member: ByteRange,
        work: &mut Work,
    ) -> bool {
        // An edit of the body can change the text, the calls and the local names read here.
        record_tree(self.document.path.as_str());
        let mut rows = self.facts.body_members().iter();
        let Some(row) = rows.find(|row| row.member == member) else {
            return false;
        };
        let between = |start, end| self.text(ByteRange { start, end }).map(str::trim);
        let is_alone = between(row.holder.start, row.body.start) == Some("(")
            && between(row.body.end, row.holder.end)
                .is_some_and(|end| end.trim_start_matches(',').trim_start() == ")");
        if !is_alone {
            return false;
        }
        let mut calls = self.facts.calls().iter();
        let call = calls.find(|call| {
            work.charge();
            call.range.end == row.holder.end && call.callee_range.end <= row.holder.start
        });
        let Some(call) = call.filter(|call| call.callee == StaticCallee::Direct) else {
            return false;
        };
        let Some(callee) = self.text(call.callee_range) else {
            return false;
        };
        if !self.is_statement(function.range, call.range) {
            return false;
        }
        match self.binding(callee, call.range.start, |_| true, work) {
            super::Binding::Found(binding) => !function.range.encloses(binding.name),
            super::Binding::Missing => true,
            super::Binding::Blocked => false,
        }
    }

    /// Whether `range` in the function at `function` is a whole statement by the signs around
    /// it. A line that ends without one can go on, and so counts as none.
    fn is_statement(&self, function: ByteRange, range: ByteRange) -> bool {
        let before = self.text(ByteRange {
            start: function.start,
            end: range.start,
        });
        let behind = self.text(ByteRange {
            start: range.end,
            end: function.end,
        });
        before.is_some_and(|text| {
            let text = text.trim_end();
            text.ends_with([';', '}']) || text.ends_with('{') && !text.ends_with("${")
        }) && behind.is_some_and(|text| text.trim_start().starts_with([';', '}']))
    }

    fn javascript_declared_member(
        &self,
        name: &str,
        class: &rift_syntax::SyntaxSymbol,
        mode: MemberMode,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut found: Option<Target<'source>> = None;
        // A member assigned through `this` is another contribution of a declared member (D38); it
        // stands for the member only when nothing declares it.
        let mut assigned: Option<Target<'source>> = None;
        let is_function = matches!(
            EcmaScriptSymbolKind::parse(class.kind),
            Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method)
        );
        // A literal in a local initializer has the local name between the
        // constructor and the member, even when the result spreads that value.
        let mut nested = Vec::new();
        if is_function {
            let member = name.rsplit('.').next();
            let start = ByteRange {
                start: class.range.start,
                end: class.range.start,
            };
            let end = ByteRange {
                start: class.range.end,
                end: class.range.end,
            };
            for symbol in self.symbols_in_range(start..end) {
                work.charge();
                if symbol.qualified_name != name
                    && Some(symbol.name.as_str()) == member
                    && self
                        .facts
                        .object_members()
                        .iter()
                        .any(|&(entry, _)| entry == symbol.item_range)
                    && self
                        .callable_at(
                            symbol.item_range.start.saturating_sub(1),
                            symbol.item_range.end,
                        )
                        .is_some_and(|parent| std::ptr::eq(parent, class))
                {
                    nested.push(symbol);
                }
            }
        }
        for symbol in self.named(name).chain(nested) {
            work.charge();
            if !class.range.encloses(symbol.range)
                || symbol.kinds.contains(&SymbolKind::Static) != (mode == MemberMode::Static)
            {
                continue;
            }
            if symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
            {
                assigned.get_or_insert(Target {
                    file: self.document,
                    symbol,
                });
                continue;
            }
            if is_local_name(symbol)
                || (is_function && !self.javascript_constructs_member(class, symbol, work))
            {
                continue;
            }
            if let Some(previous) = found {
                if symbol.kind != previous.symbol.kind {
                    return None;
                }
                // Overload signatures share a member, but two bodies are ambiguous.
                if role != ReferenceRole::Type {
                    if symbol.kind != EcmaScriptSymbolKind::Method.as_str()
                        || (symbol.body_range.is_some() && previous.symbol.body_range.is_some())
                    {
                        return None;
                    }
                    if symbol.body_range.is_some() {
                        found = Some(Target {
                            file: self.document,
                            symbol,
                        });
                    }
                }
            } else {
                found = Some(Target {
                    file: self.document,
                    symbol,
                });
            }
        }
        found.or(assigned)
    }

    fn javascript_member_mode(
        &self,
        class: Target<'source>,
        position: u64,
        scopes: &super::javascript_scopes::Scopes,
        work: &mut Work,
    ) -> Option<MemberMode> {
        let mut symbol = scopes.definition(self, position, position.checked_add(1)?)?;
        while let Some(container) = symbol.container.as_deref() {
            if symbol.kind == EcmaScriptSymbolKind::Function.as_str()
                || (symbol.kind == EcmaScriptSymbolKind::Method.as_str()
                    && container != class.symbol.qualified_name)
            {
                return None;
            }
            if container == class.symbol.qualified_name {
                return Some(if symbol.kinds.contains(&SymbolKind::Static) {
                    MemberMode::Static
                } else {
                    MemberMode::Instance
                });
            }
            let Some(parent) = self.qualified_target(container) else {
                // The container has no single declaration, as a member of an object
                // literal beside a declared return type of the same shape. The class
                // member that holds the position decides.
                return Some(self.javascript_holding_member_mode(class, position, work));
            };
            symbol = parent.symbol;
        }
        Some(MemberMode::Instance)
    }

    /// The mode of the member of `class` whose source holds `position`.
    fn javascript_holding_member_mode(
        &self,
        class: Target<'source>,
        position: u64,
        work: &mut Work,
    ) -> MemberMode {
        let mut mode = MemberMode::Instance;
        for symbol in self.document.facts.symbols() {
            work.charge();
            if symbol.container.as_deref() == Some(class.symbol.qualified_name.as_str())
                && class.symbol.range.encloses(symbol.range)
                && symbol.range.contains(position)
                && symbol.kinds.contains(&SymbolKind::Static)
            {
                mode = MemberMode::Static;
            }
        }
        mode
    }
}
