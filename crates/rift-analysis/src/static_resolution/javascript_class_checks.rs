//! The class that an `instanceof` check found in a name or member, where the check holds.

use std::collections::BTreeMap;
use std::ops::Range;

use rift_core::ReferenceRole;
use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, EcmaScriptKeyword, EcmaScriptNodeKind, EcmaScriptObjectMember,
    EcmaScriptPredefinedType, EcmaScriptSymbolKind, EcmaScriptWellKnownName, PythonClassCheck,
    ShippedLanguage, StaticBinding, StaticBindingKind, StaticMember, StaticValueKind, SyntaxSymbol,
};

use super::javascript::{MemberChain, MemberMode, js_binding};
use super::javascript_members::{
    TypeOperands, TypeRest, is_same_type, range_in, type_operands, type_rest,
};
use super::{EnclosingDefinitions, File, Index, Target, Work};

/// The checks of one file and the writes that end them, by the text of the name or member.
pub(super) struct ClassChecks<'source> {
    checks: BTreeMap<&'source str, EnclosingDefinitions<PythonClassCheck>>,
    /// Start offsets of the writes, in source order.
    writes: BTreeMap<String, Vec<u64>>,
}

/// What a name or member holds before a check.
enum Held<'source> {
    /// `any` or `unknown`.
    Open,
    Named {
        /// The declarations its type names.
        parts: Vec<Target<'source>>,
        /// What else its type names, as in `Bus | null` or `bus?: Bus`.
        rest: TypeRest,
    },
}

impl<'source> Held<'source> {
    fn one(class: Target<'source>) -> Self {
        Self::Named {
            parts: vec![class],
            rest: TypeRest::Nothing,
        }
    }
}

/// What a type needs of a value beyond the members of another type.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Beyond {
    #[default]
    Nothing,
    /// Only members such as `close?(): void`.
    Optional,
    Required,
}

/// Which members one type has and another lacks.
#[derive(Default)]
struct OwnMembers {
    beyond: Beyond,
    /// One that a value of the other type has from `Object`, such as `toString(): string`.
    has_inherited: bool,
    /// Whether a member of both is not written with the same type.
    is_unlike: bool,
}

/// How the types that declare a member write it.
struct WrittenMember<'source> {
    /// Whether each of them writes it with `?`.
    is_optional: bool,
    /// `None` when they differ or one of them states no type.
    form: Option<WrittenForm<'source>>,
}

/// The type that a declaration writes for a member.
#[derive(Clone, Copy)]
struct WrittenForm<'source> {
    /// The type that has the member.
    owner: Target<'source>,
    range: ByteRange,
    text: &'source str,
}

/// What lies between a check and a position in the part where it holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Between {
    Nothing,
    /// Arrow functions only, which run later with the same `this`.
    Arrow,
    /// A class or another function.
    Scope,
}

impl<'source> Index<'source> {
    /// The member of a class that a check found in a part of the receiver, the longest such
    /// part first: `this.bus` in `this.bus.first.go`.
    pub(super) fn javascript_checked_member(
        &self,
        file: &File<'source>,
        mut member: &'source StaticMember,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.facts.class_checks().is_empty() {
            return None;
        }
        let mut names = Vec::new();
        // Each step descends within the admitted syntax depth.
        loop {
            let name = rift_syntax::ecmascript_property_name(file.text(member.member?)?)?;
            names.push(name);
            let name = names.last()?.as_ref();
            let read = (!name.contains('.')).then_some(name);
            let mut receiver = member.receiver;
            while let Some(value) = file.javascript_values().get(&receiver).filter(|value| {
                matches!(
                    value.kind,
                    StaticValueKind::Parenthesized | StaticValueKind::NonNull
                )
            }) {
                receiver = value.value;
            }
            if let Some(class) = self.javascript_checked_class(file, receiver, read, work) {
                // A quoted key with a dot is one member, which a joined name cannot state.
                if names.len() == 1 {
                    return self.javascript_instance_key(class, name, role, work);
                }
                if names.iter().any(|name| name.contains('.')) {
                    return None;
                }
                names.reverse();
                let names = names.join(".");
                return self.javascript_class_member(
                    class,
                    &names,
                    MemberMode::Instance,
                    role,
                    work,
                );
            }
            member = (*file.members.get(&receiver)?)?;
        }
    }

    /// The class that the checks around `range` found in the name or member there. With
    /// `member`, only a class that has it.
    pub(super) fn javascript_checked_class(
        &self,
        file: &File<'source>,
        range: ByteRange,
        member: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.facts.class_checks().is_empty() {
            return None;
        }
        let checks = self.javascript_checks_at(file, range, work)?;
        if checks.is_empty() {
            return None;
        }
        work.javascript_lookup(file, range, |work| {
            let member = member.and_then(|member| member.split('.').next());
            let member = member.map(str::trim);
            let mut held = self.javascript_held_type(file, range, work);
            for check in checks {
                match self.javascript_target(file, check.annotation, ReferenceRole::Read, work) {
                    Some(class) if EcmaScriptSymbolKind::Class.matches(class.symbol.kind) => {
                        let found = held
                            .and_then(|held| self.javascript_found_class(held, class, member, work))
                            .or_else(|| self.javascript_checked_value(file, range, class, work))?;
                        held = Some(Held::one(found));
                    }
                    // No declared class is above the built-in one, so it changes nothing.
                    None if self.javascript_built_in_error(file, check.annotation, work) => {}
                    _ => return None,
                }
            }
            let Some(Held::Named { parts, .. }) = held else {
                return None;
            };
            let &[class] = parts.as_slice() else {
                return None;
            };
            if let Some(member) = member {
                let (mode, role) = (MemberMode::Instance, ReferenceRole::Read);
                self.javascript_class_member(class, member, mode, role, work)?;
            }
            Some(class)
        })
    }

    /// `class`, when the type written for the member at `range` does not settle what a check
    /// leaves, and the only write of the member constructs a value of the class. A name that
    /// copies the member counts as well.
    fn javascript_checked_value(
        &self,
        file: &File<'source>,
        range: ByteRange,
        class: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        work.javascript_chain(file, range, |work, range, next| {
            if file.members.contains_key(&range) {
                let held = self.javascript_held_class(file, range, Some(class), None, work)?;
                return is_same_type(held, class).then_some(class);
            }
            let name = file.text(range)?.trim();
            let (start, role) = (range.start, ReferenceRole::Read);
            let binding = js_binding(file, &self.javascript, name, start, role, work)?;
            let value = Self::javascript_copied_value(file, binding)?;
            *next = Some(value);
            None
        })
    }

    /// The name or member that `binding` copies: `this.bus` in `const bus = this.bus`.
    fn javascript_copied_value(file: &File<'source>, binding: &StaticBinding) -> Option<ByteRange> {
        let value = Self::javascript_alias_initializer(file.target_at(binding.name)?)?;
        let is_copy =
            file.takes_type_of(binding.name, value) && !file.javascript_holds_value(value);
        is_copy.then_some(value)
    }

    /// What `x instanceof class` leaves of `held`, as TypeScript narrows it: the part that
    /// extends the class, or else the class, or the only part when it has more members.
    fn javascript_found_class(
        &self,
        held: Held<'source>,
        class: Target<'source>,
        member: Option<&str>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let Held::Named { parts, rest } = held else {
            return Some(class);
        };
        let (above, _) = self.javascript_class_line(class, work);
        let mut below = None;
        let mut is_above = false;
        for &part in &parts {
            work.charge();
            let (line, is_open) = self.javascript_class_line(part, work);
            if line.iter().any(|&base| is_same_type(base, class)) {
                if below.replace(part).is_some() {
                    return None;
                }
            } else if above.iter().any(|&base| is_same_type(base, part)) {
                is_above = true;
            } else if is_open {
                // A base that is not understood can be the class.
                return None;
            }
        }
        if below.is_some() || is_above {
            return Some(below.unwrap_or(class));
        }
        match parts.as_slice() {
            // Only the class can have a member that the written type lacks.
            &[part] if member.is_some_and(|member| self.javascript_lacks(part, member, work)) => {
                Some(class)
            }
            &[part] => self.javascript_alike_class(part, class, rest, work),
            parts => self
                .javascript_adds_class(parts, class, rest, work)
                .then_some(class),
        }
    }

    /// What `instanceof` leaves of `part` when neither it nor `class` extends the other. Then
    /// TypeScript compares their members. A value of `part` stays one when it has the members
    /// of the class, and both types name its members when each has some of its own.
    ///
    /// `None` when the written types do not settle it.
    fn javascript_alike_class(
        &self,
        part: Target<'source>,
        class: Target<'source>,
        rest: TypeRest,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (part_line, _) = self.javascript_class_line(part, work);
        let (class_line, is_open) = self.javascript_class_line(class, work);
        let more = self.javascript_own_members(&part_line, &class_line, work);
        let less = self.javascript_own_members(&class_line, &part_line, work);
        if rest == TypeRest::Unclear
            || more.is_unlike
            || less.is_unlike
            || more.has_inherited
            || self.javascript_has_signature(&part_line)
        {
            return None;
        }
        if more.beyond == Beyond::Nothing {
            return Some(class);
        }
        if is_open || less.has_inherited && more.beyond.max(less.beyond) != Beyond::Required {
            // A base that is not understood can have the members, and the members of `Object`
            // meet those of the class when their types agree.
            return None;
        }
        let is_kept = more.beyond == Beyond::Required
            || rest == TypeRest::Nothing && less.beyond != Beyond::Required;
        Some(if is_kept { part } else { class })
    }

    /// Whether `instanceof` adds `class` to several `parts` that neither extend it nor are
    /// extended by it. TypeScript keeps their union alone when a value of each has the members
    /// of the class, unless the class has those of one part.
    fn javascript_adds_class(
        &self,
        parts: &[Target<'source>],
        class: Target<'source>,
        rest: TypeRest,
        work: &mut Work,
    ) -> bool {
        if rest == TypeRest::Values {
            return true;
        }
        let (class_line, _) = self.javascript_class_line(class, work);
        parts.iter().any(|&part| {
            let (part_line, _) = self.javascript_class_line(part, work);
            let more = self.javascript_own_members(&part_line, &class_line, work);
            let less = self.javascript_own_members(&class_line, &part_line, work);
            let is_unlike = more.is_unlike || less.is_unlike || more.has_inherited;
            let has_more = more.beyond != Beyond::Nothing;
            less.beyond == Beyond::Required
                || !(is_unlike || has_more || self.javascript_has_signature(&part_line))
        })
    }

    /// Whether neither `part` nor a type above it declares `member`.
    fn javascript_lacks(&self, part: Target<'source>, member: &str, work: &mut Work) -> bool {
        let (line, is_open) = self.javascript_class_line(part, work);
        !is_open
            && EcmaScriptObjectMember::parse(member).is_none()
            && !line.iter().any(|&base| {
                self.files.of(base).is_none_or(|file| {
                    let mut members = file.javascript_instance_members(base.symbol);
                    members.any(|known| known.name == member)
                })
            })
    }

    /// Whether a type of `line` has a signature without a name: its value can be called or
    /// constructed, or has a member for every key.
    fn javascript_has_signature(&self, line: &[Target<'source>]) -> bool {
        line.iter().any(|&part| {
            self.files.of(part).is_some_and(|file| {
                let mut members = file.javascript_members_in(part.symbol);
                let mut declared = file.named(&part.symbol.qualified_name);
                members.any(SyntaxSymbol::is_typescript_index_signature_parameter)
                    || declared.any(|symbol| {
                        symbol.name_range.is_some_and(|name| {
                            [false, true].iter().any(|&constructs| {
                                file.type_signatures.contains(&(name, constructs))
                            })
                        })
                    })
            })
        })
    }

    /// Compare known instance members. Missing annotations do not by themselves
    /// contradict a bound, but incompatible primitive types do.
    pub(super) fn javascript_satisfies_bound(
        &self,
        required: &[Target<'source>],
        actual: &[Target<'source>],
        work: &mut Work,
    ) -> Option<bool> {
        let mut names = BTreeMap::new();
        for &class in actual {
            let file = self.files.of(class)?;
            for member in file.javascript_instance_members(class.symbol) {
                work.charge();
                names.entry(member.name.as_str()).or_insert((class, member));
            }
        }
        for &class in required {
            let file = self.files.of(class)?;
            for member in file.javascript_instance_members(class.symbol) {
                work.charge();
                let Some(&(owner, other)) = names.get(member.name.as_str()) else {
                    if file.javascript_is_optional(member) {
                        continue;
                    }
                    return Some(false);
                };
                let holder = self.files.of(owner)?;
                if (is_private(member) || is_private(other)) && !is_same_type(class, owner)
                    || !file.javascript_is_optional(member) && holder.javascript_is_optional(other)
                {
                    return Some(false);
                }
                if let (Some(left), Some(right)) = (
                    file.javascript_written_form(class, member),
                    holder.javascript_written_form(owner, other),
                ) {
                    let primitive = |text: &str| {
                        matches!(text, "string" | "number" | "boolean" | "bigint" | "symbol")
                    };
                    let result = |text: &'source str| {
                        text.rsplit_once(')')
                            .and_then(|(_, tail)| tail.trim().strip_prefix(':'))
                            .map_or(text, str::trim)
                    };
                    let (a, b) = (result(left.text), result(right.text));
                    if a != b && primitive(a) && primitive(b) {
                        return Some(false);
                    }
                }
            }
        }
        Some(true)
    }

    /// The members that the types of `line` declare and those of `other` lack.
    fn javascript_own_members(
        &self,
        line: &[Target<'source>],
        other: &[Target<'source>],
        work: &mut Work,
    ) -> OwnMembers {
        let mut names = BTreeMap::new();
        for &class in other {
            let Some(file) = self.files.of(class) else {
                continue;
            };
            for member in file.javascript_instance_members(class.symbol) {
                let is_optional = file.javascript_is_optional(member);
                let form = file.javascript_written_form(class, member);
                let known = names
                    .entry(member.name.as_str())
                    .or_insert(WrittenMember { is_optional, form });
                known.is_optional &= is_optional;
                known.form = known.form.filter(|&known| {
                    form.is_some_and(|form| self.javascript_is_same_form(known, form, work))
                });
            }
        }
        let mut own = OwnMembers::default();
        for &class in line {
            let is_shared = other.iter().any(|&base| is_same_type(base, class));
            let Some(file) = self.files.of(class).filter(|_| !is_shared) else {
                continue;
            };
            for member in file.javascript_instance_members(class.symbol) {
                work.charge();
                let is_optional = file.javascript_is_optional(member);
                let known = names.get(member.name.as_str());
                // An optional member can be missing where a required one is asked for. A
                // private member is the same only in the one class that declares it.
                let is_met = known.is_some_and(|known| is_optional || !known.is_optional);
                if is_met && !is_private(member) {
                    let form = file.javascript_written_form(class, member);
                    let known = known.and_then(|known| known.form);
                    own.is_unlike |= !known.zip(form).is_some_and(|(known, form)| {
                        self.javascript_is_same_form(known, form, work)
                    });
                } else if known.is_none() && EcmaScriptObjectMember::parse(&member.name).is_some() {
                    own.has_inherited = true;
                } else if known.is_some() || !is_optional {
                    own.beyond = Beyond::Required;
                } else {
                    own.beyond = own.beyond.max(Beyond::Optional);
                }
            }
        }
        own
    }

    /// Whether `left` and `right` have the same text, in which each name leads to the same
    /// declaration.
    fn javascript_is_same_form(
        &self,
        left: WrittenForm<'source>,
        right: WrittenForm<'source>,
        work: &mut Work,
    ) -> bool {
        let (Some(file), Some(other)) = (self.files.of(left.owner), self.files.of(right.owner))
        else {
            return false;
        };
        if left.text != right.text {
            return false;
        }
        // At the top level of a file a name has one meaning, apart from a type parameter.
        let is_plain = |file: &File<'source>, owner: Target<'source>| {
            owner.symbol.container.is_none() && !file.javascript_is_generic(owner.symbol)
        };
        let is_one_file = left.owner.file.path == right.owner.file.path;
        if is_same_type(left.owner, right.owner)
            || is_one_file && is_plain(file, left.owner) && is_plain(other, right.owner)
        {
            return true;
        }
        let Some(names) = type_names(left.text) else {
            return false;
        };
        names.iter().all(|name| {
            work.charge();
            let mut target_of = |file: &File<'source>, form: WrittenForm<'source>| {
                let name = range_in(form.range, name)?;
                self.javascript_target(file, name, ReferenceRole::Type, work)
            };
            match (target_of(file, left), target_of(other, right)) {
                (Some(left), Some(right)) => is_same_type(left, right),
                (None, None) => {
                    // A name of the language, unless a file binds it to something not found.
                    let first = left.text[name.clone()]
                        .split('.')
                        .next()
                        .unwrap_or_default();
                    ![file, other]
                        .iter()
                        .any(|file| file.by_name.contains_key(first))
                }
                _ => false,
            }
        })
    }

    /// Whether the name at `range` is the `Error` of the language and not a declared one.
    fn javascript_built_in_error(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> bool {
        file.text(range).is_some_and(|name| {
            EcmaScriptWellKnownName::Error.matches(name)
                && js_binding(
                    file,
                    &self.javascript,
                    name,
                    range.start,
                    ReferenceRole::Read,
                    work,
                )
                .is_none()
        })
    }

    /// What the name or member at `range` holds without the checks around it.
    fn javascript_held_type(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Held<'source>> {
        work.javascript_chain(file, range, |work, range, next| {
            let chain = file.javascript_member_chain(range, work)?;
            if file.javascript_holds_value(chain.root) {
                return None;
            }
            if !chain.names.is_empty() {
                let target = self.javascript_target(file, range, ReferenceRole::Read, work)?;
                let holder = self.files.of(target)?;
                let written = holder
                    .javascript_field(target.symbol)
                    .and_then(|field| holder.javascript_written_type(field.name_range?));
                if let Some(written) = written {
                    return self.javascript_named_parts(holder, written, work);
                }
                let class = self.javascript_unchecked_class(file, range, None, work)?;
                return Some(Held::one(class));
            }
            let name = file.text(chain.root)?.trim();
            let (start, role) = (chain.root.start, ReferenceRole::Read);
            let binding = js_binding(file, &self.javascript, name, start, role, work)?;
            if let Some(written) = file.javascript_written_type(binding.name) {
                return self.javascript_named_parts(file, written, work);
            }
            if file.javascript_is_caught(binding)
                || self.javascript_implicit_parameter(file, binding).is_some()
            {
                return Some(Held::Open);
            }
            let class = self
                .javascript_unchecked_class(file, binding.name, None, work)
                .or_else(|| self.javascript_callback_parameter(file, binding, work));
            class.map(Held::one).or_else(|| {
                // `const bus = this.bus` has the type written for the member.
                let value = Self::javascript_copied_value(file, binding)?;
                *next = Some(value);
                None
            })
        })
    }

    /// A plain parameter of a function declaration or class method has implicit `any`.
    /// Default values, accessors and documentation can give it another type.
    fn javascript_implicit_parameter(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
    ) -> Option<()> {
        if file.declared_types.contains_key(&binding.name)
            || file.element_types.contains_key(&binding.name)
            || file
                .facts
                .written_list(binding.name, rift_syntax::StaticListKind::DocumentedType)
                .is_some()
            || file
                .javascript_behind(binding.name)?
                .trim_start()
                .starts_with('=')
        {
            return None;
        }
        let function = file.callbacks.parameter_function(binding.name)?;
        let scopes = self.javascript.scopes_of(file)?;
        let owner = scopes.callable(file, function.start, function.end)?;
        // Around a callback or a method of an object stands another function, and where it is
        // written can give its parameters a type.
        if !function.encloses(owner.name_range?) {
            return None;
        }
        match owner
            .syntax_element_kind
            .and_then(EcmaScriptNodeKind::parse)
        {
            Some(
                EcmaScriptNodeKind::FunctionDeclaration
                | EcmaScriptNodeKind::GeneratorFunctionDeclaration,
            ) => Some(()),
            Some(EcmaScriptNodeKind::MethodDefinition) => {
                let class = scopes.class(file, function.start, function.end)?;
                if owner.container.as_deref() != Some(class.qualified_name.as_str()) {
                    return None;
                }
                // A method without modifiers starts at its name.
                let start = usize::try_from(owner.item_range.start).ok()?;
                let end = usize::try_from(owner.name_range?.start).ok()?;
                let header = file.document.source.get(start..end)?;
                (!header
                    .split_whitespace()
                    .any(|word| EcmaScriptKeyword::Set.matches(word)))
                .then_some(())
            }
            _ => None,
        }
    }

    /// The declarations that the written type at `written` names, when all of it is read.
    fn javascript_named_parts(
        &self,
        file: &File<'source>,
        written: ByteRange,
        work: &mut Work,
    ) -> Option<Held<'source>> {
        let text = file.text(written)?;
        let names = match type_operands(text, false) {
            TypeOperands::Open => return Some(Held::Open),
            TypeOperands::Names(names) if !text.contains('&') => names,
            // A check adds to `Bus & { size: number }` and takes nothing from it.
            TypeOperands::Names(_) | TypeOperands::Unclear => return None,
        };
        let mut parts = Vec::new();
        for (name, _) in names {
            work.charge();
            let name = range_in(written, &name)?;
            if self.javascript_type_parameter(file, name, work) {
                return None;
            }
            let part = self.javascript_declared_type(file, name, work)?;
            if EcmaScriptSymbolKind::TypeAlias.matches(part.symbol.kind) {
                return None;
            }
            parts.push(part);
        }
        let before = file
            .document
            .source
            .get(..usize::try_from(written.start).ok()?)?;
        let rest = if before.ends_with("?:") {
            TypeRest::Unclear
        } else {
            type_rest(text)
        };
        Some(Held::Named { parts, rest })
    }

    /// The checks of the name or member at `range` that hold there, in source order.
    fn javascript_checks_at(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Vec<PythonClassCheck>> {
        let chain = file.javascript_member_chain(range, work)?;
        if file.javascript_holds_value(chain.root)
            || chain.names.iter().any(|name| name.contains('.'))
        {
            return None;
        }
        let mut text = file.text(chain.root)?.trim().to_owned();
        let mut paths = vec![text.clone()];
        for name in &chain.names {
            text = format!("{text}.{name}");
            paths.push(text.clone());
        }
        let index = file.javascript_class_checks();
        let around = index.checks.get(text.as_str())?;
        let mut checks = Vec::new();
        for &check in around.containing(range.start, range.end)? {
            work.charge();
            if self.javascript_check_reaches(file, check, &chain, &paths, work) {
                checks.push(check);
            }
        }
        checks.sort_by_key(|check| check.name.start);
        Some(checks)
    }

    /// Whether the value that `check` saw is still the one at the start of `chain`: nothing
    /// between them writes it, and no function called later reads it.
    fn javascript_check_reaches(
        &self,
        file: &File<'source>,
        check: PythonClassCheck,
        chain: &MemberChain<'source>,
        paths: &[String],
        work: &mut Work,
    ) -> bool {
        let used = chain.root;
        let between = self.javascript_between(file, check.holds, used, work);
        if between == Between::Scope {
            return false;
        }
        let Some(root) = file.text(chain.root).map(str::trim) else {
            return false;
        };
        if !EcmaScriptKeyword::This.matches(root) {
            let mut bound = |position| {
                let role = ReferenceRole::Read;
                js_binding(file, &self.javascript, root, position, role, work)
            };
            let (Some(checked), Some(read)) = (bound(check.name.start), bound(used.start)) else {
                return false;
            };
            if checked.name != read.name {
                return false;
            }
            if between == Between::Arrow {
                // A name that nothing writes keeps its value until the function runs.
                return chain.names.is_empty() && !file.javascript_binding_reassigned(read);
            }
        }
        if between == Between::Arrow {
            return false;
        }
        // The part of an enclosing loop behind the use runs before it as well.
        let repeated = file
            .python_loops
            .containing(used.start, used.end)
            .into_iter()
            .flatten()
            .filter(|range| check.holds.encloses(**range))
            .last();
        let end = repeated.map_or(used.start, |range| range.end);
        let writes = &file.javascript_class_checks().writes;
        !paths
            .iter()
            .filter_map(|path| writes.get(path))
            .any(|starts| {
                let first = starts.partition_point(|&start| start < check.name.start);
                starts[first..]
                    .iter()
                    .take_while(|&&start| start < end)
                    .any(|&start| {
                        let at = ByteRange {
                            start,
                            end: start + 1,
                        };
                        self.javascript_between(file, check.holds, at, work) == Between::Nothing
                    })
            })
    }

    /// The functions and classes inside `holds` that contain `used`.
    fn javascript_between(
        &self,
        file: &File<'source>,
        holds: ByteRange,
        used: ByteRange,
        work: &mut Work,
    ) -> Between {
        let Some(scopes) = self.javascript.scopes_of(file) else {
            return Between::Scope;
        };
        let (mut start, mut end) = (used.start, used.end);
        let is_scope = scopes
            .functions
            .resolve(start, end)
            .is_some_and(|range| holds.encloses(*range))
            || scopes
                .class(file, start, end)
                .is_some_and(|class| holds.encloses(class.range));
        if is_scope {
            return Between::Scope;
        }
        // Each step takes a larger declaration.
        while let Some(symbol) = scopes.callable(file, start, end) {
            work.charge();
            if !holds.encloses(symbol.range) {
                break;
            }
            let is_function = [EcmaScriptSymbolKind::Function, EcmaScriptSymbolKind::Method]
                .iter()
                .any(|kind| kind.matches(symbol.kind));
            if is_function || (symbol.range.start, symbol.range.end) == (start, end) {
                return Between::Scope;
            }
            (start, end) = (symbol.range.start, symbol.range.end);
        }
        let arrow = scopes.function_values.resolve(used.start, used.end);
        if arrow.is_some_and(|range| holds.encloses(*range)) {
            Between::Arrow
        } else {
            Between::Nothing
        }
    }
}

impl<'source> File<'source> {
    /// Index the checks only when a lookup reads a file that has some.
    fn javascript_class_checks(&self) -> &ClassChecks<'source> {
        self.javascript_checks.get_or_init(|| {
            let mut checks = BTreeMap::<_, Vec<_>>::new();
            for &check in self.facts.class_checks() {
                if let Some(name) = self.text(check.name) {
                    let row = (check.holds.start, check.holds.end, check);
                    checks.entry(name).or_default().push(row);
                }
            }
            let mut writes = BTreeMap::<String, Vec<u64>>::new();
            for (&name, starts) in &self.assignments.name_writes {
                writes.entry(name.to_owned()).or_default().extend(starts);
            }
            for &(_, ordinal) in &self.assignments.member_writes {
                let range = self.facts.assignments()[ordinal];
                let start = range.start;
                let target = self.text(range).expect("indexed assignment");
                if let Some((receiver, Some(member))) = super::written_member(target) {
                    // `this.next!.bus` writes the member that `this.next.bus` reads.
                    let is_sign = |letter: char| letter.is_whitespace() || "?!".contains(letter);
                    let receiver = receiver.replace(is_sign, "");
                    let path = format!("{receiver}.{member}");
                    writes.entry(path).or_default().push(start);
                }
            }
            for starts in writes.values_mut() {
                starts.sort_unstable();
            }
            let checks = checks.into_iter();
            ClassChecks {
                checks: checks
                    .map(|(name, rows)| (name, EnclosingDefinitions::new(rows)))
                    .collect(),
                writes,
            }
        })
    }

    /// Whether `binding` is the name of a `catch`, which can hold anything.
    fn javascript_is_caught(&self, binding: &StaticBinding) -> bool {
        let before = ByteRange {
            start: binding.scope.start,
            end: binding.name.start,
        };
        binding.kind == StaticBindingKind::Local
            && self
                .text(before)
                .and_then(|text| text.trim_end().strip_suffix('('))
                .is_some_and(|text| EcmaScriptKeyword::Catch.matches(text.trim_end()))
    }

    /// What the declarations with the name of `class` contain.
    fn javascript_members_in(
        &self,
        class: &'source SyntaxSymbol,
    ) -> impl Iterator<Item = &'source SyntaxSymbol> + use<'_, 'source> {
        // Many checks can compare the classes of one file, so its symbols are read once.
        let members = self.javascript_members.get_or_init(|| {
            let mut members = BTreeMap::<_, Vec<_>>::new();
            for symbol in self.document.facts.symbols() {
                if let Some(container) = symbol.container.as_deref() {
                    members.entry(container).or_default().push(symbol);
                }
            }
            members
        });
        let members = members.get(class.qualified_name.as_str());
        members.into_iter().flatten().copied()
    }

    /// The members that an instance of `class` has from the declarations with its name.
    fn javascript_instance_members(
        &self,
        class: &'source SyntaxSymbol,
    ) -> impl Iterator<Item = &'source SyntaxSymbol> + use<'_, 'source> {
        let is_typescript = self.language.is_some_and(ShippedLanguage::is_typescript);
        self.javascript_members_in(class).filter(move |member| {
            // In JavaScript a write such as `this.size = 1` declares the member.
            let is_write = member.syntax_element_kind
                == Some(EcmaScriptNodeKind::AssignmentExpression.as_str());
            let is_member = [EcmaScriptSymbolKind::Method, EcmaScriptSymbolKind::Property]
                .iter()
                .any(|kind| kind.matches(member.kind));
            let is_on_the_class = member.kinds.contains(&SymbolKind::Static)
                || EcmaScriptWellKnownName::Constructor.matches(&member.name);
            is_member && !is_on_the_class && (!is_typescript || !is_write)
        })
    }

    /// Whether type parameters are written behind the name of `class`.
    fn javascript_is_generic(&self, class: &SyntaxSymbol) -> bool {
        let behind = class
            .name_range
            .and_then(|name| self.javascript_behind(name));
        behind.is_some_and(|text| text.trim_start().starts_with('<'))
    }

    /// Whether `member` is written with `?`, as in `close?(): void`.
    fn javascript_is_optional(&self, member: &SyntaxSymbol) -> bool {
        let behind = member
            .name_range
            .and_then(|name| self.javascript_behind(name));
        behind.is_some_and(|text| text.trim_start().starts_with('?'))
    }

    /// The type written for `member` of `owner`: `(size: number): void` in
    /// `close?(size: number): void`. `None` when it states none. `get close(): void`
    /// counts as none, because its text is the one of a method with another type.
    fn javascript_written_form(
        &self,
        owner: Target<'source>,
        member: &SyntaxSymbol,
    ) -> Option<WrittenForm<'source>> {
        let name = member.name_range?;
        let before = self.text(ByteRange {
            start: member.item_range.start,
            end: name.start,
        });
        let word = before.and_then(|text| text.split_whitespace().next_back());
        if word.is_some_and(|word| EcmaScriptKeyword::Get.matches(word)) {
            return None;
        }
        let written = self.javascript_written_type(name);
        let range = written.unwrap_or_else(|| ByteRange {
            start: name.end,
            end: member
                .body_range
                .map_or(member.item_range.end, |body| body.start),
        });
        let text = self.text(range)?.trim_start();
        let text = text.strip_prefix('?').unwrap_or(text).trim_start();
        if written.is_none() && !states_result(text) {
            return None;
        }
        let start = range.end.checked_sub(u64::try_from(text.len()).ok()?)?;
        Some(WrittenForm {
            owner,
            range: ByteRange { start, ..range },
            text: text.trim_end().trim_end_matches([';', ',']).trim_end(),
        })
    }

    fn javascript_behind(&self, name: ByteRange) -> Option<&'source str> {
        self.document.source.get(usize::try_from(name.end).ok()?..)
    }

    /// The type written behind the declared `name`: `Bus | Other` in
    /// `bus?: Bus | Other = made()`.
    pub(super) fn javascript_written_type(&self, name: ByteRange) -> Option<ByteRange> {
        let source = self.javascript_behind(name)?;
        let behind = source.trim_start();
        let behind = behind.strip_prefix(['?', '!']).unwrap_or(behind);
        let written = behind.trim_start().strip_prefix(':')?;
        let before = source.len().checked_sub(written.len())?;
        let start = name.end.checked_add(u64::try_from(before).ok()?)?;
        let length = u64::try_from(written_type_length(written)).ok()?;
        Some(ByteRange {
            start,
            end: start.checked_add(length)?,
        })
    }
}

fn is_private(member: &SyntaxSymbol) -> bool {
    let modifiers = [EcmaScriptKeyword::Private, EcmaScriptKeyword::Protected];
    let written = member.visibility.as_deref();
    member.name.starts_with('#')
        || written.is_some_and(|written| modifiers.iter().any(|word| word.matches(written)))
}

/// Where names of types can stand in the written type `text`, each with its dots. `None` when
/// more than these names decides what it means, as in `import('./bus').Bus`.
fn type_names(text: &str) -> Option<Vec<Range<usize>>> {
    let is_name = |letter: char| letter.is_alphanumeric() || "_$.".contains(letter);
    let mut names = Vec::new();
    let mut end = 0;
    while let Some(before) = text[end..].find(is_name) {
        let written = &text[end + before..];
        let length = written.find(|letter: char| !is_name(letter));
        let length = length.unwrap_or(written.len());
        end += before + length;
        // `...rest` has dots before the name.
        let name = written[..length].trim_start_matches('.');
        let keywords = [EcmaScriptKeyword::Import, EcmaScriptKeyword::Extends];
        if keywords.iter().any(|keyword| keyword.matches(name)) {
            return None;
        }
        // `size` names a parameter or a member in `(size?: number)`.
        let behind = text[end..].trim_start();
        let behind = behind.strip_prefix('?').unwrap_or(behind).trim_start();
        let is_type = name.starts_with(|letter: char| !letter.is_numeric())
            && !behind.starts_with(':')
            && EcmaScriptPredefinedType::parse(name).is_none();
        if is_type {
            names.push(end - name.len()..end);
        }
    }
    Some(names)
}

/// Whether the signature `text` states what it returns, as `(size: number): void` does.
fn states_result(text: &str) -> bool {
    let mut depth = 0_usize;
    for (at, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' if depth == 1 => return text[at + 1..].trim_start().starts_with(':'),
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Where the type at the start of `text` ends: at the value, the next declaration or the
/// bracket around it.
fn written_type_length(text: &str) -> usize {
    let mut depth = 0_usize;
    let mut previous = ' ';
    for (at, character) in text.char_indices() {
        let is_end = match character {
            '>' if previous == '=' => false,
            '(' | '[' | '{' | '<' => {
                depth += 1;
                false
            }
            ')' | ']' | '}' | '>' => {
                let is_outer = depth == 0;
                depth = depth.saturating_sub(1);
                is_outer
            }
            ',' | ';' => depth == 0,
            '=' => depth == 0 && !text[at..].starts_with("=>"),
            '\n' => {
                let (before, after) = (text[..at].trim_end(), text[at..].trim_start());
                let goes_on = before.is_empty()
                    || before.ends_with(['|', '&'])
                    || before.ends_with("=>")
                    || after.starts_with(['|', '&']);
                depth == 0 && !goes_on
            }
            _ => false,
        };
        if is_end {
            return at;
        }
        previous = character;
    }
    text.len()
}
