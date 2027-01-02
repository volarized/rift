//! Which rows of an ECMAScript file an edit inside one function body leaves alone.
//!
//! The static resolution of a file reads rows of the files it imports: declarations, exports,
//! written types, the literals a function returns, member writes. Name reads, calls and
//! member reads it takes from the file itself alone, so these may differ in the edited body,
//! apart from the calls around a write of a member.
//! Every other row has to be there again, at the place the edit moves it to.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ReferenceRole;

use super::{
    StaticBinding, StaticBindingKind, StaticFacts, StaticFactsParts, StaticFunctionContext,
    StaticParameter, StaticReference, StaticReturn,
};
use crate::{ByteRange, EcmaScriptKeyword, EcmaScriptToken, EcmaScriptWellKnownName, EditShift};

/// The local names an edit writes in one version of a function body, with what their
/// declarations hold. No other file can name one, and nothing it reads leads into them.
#[derive(Clone, Copy)]
pub(crate) struct WrittenLocals<'facts> {
    /// The edit in this version.
    pub(crate) edited: ByteRange,
    /// The outermost function around the edit in this version.
    around: ByteRange,
    /// The declarations, none when the edit writes no local name.
    pub(crate) places: &'facts [ByteRange],
}

impl WrittenLocals<'_> {
    pub(crate) fn holds(self, range: ByteRange) -> bool {
        self.places.iter().any(|place| place.encloses(range))
    }

    /// Whether the edit wrote `range` beside a local name, as the call in `const { a } = b()`.
    fn stands_beside(self, range: ByteRange) -> bool {
        !self.places.is_empty() && self.edited.encloses(range)
    }

    fn hold_both(self, (first, second): (ByteRange, ByteRange)) -> bool {
        self.holds(first) && self.holds(second)
    }

    fn hold_parameter(self, parameter: &StaticParameter) -> bool {
        self.hold_both((parameter.function, parameter.name))
            && parameter.owner.is_none_or(|owner| self.holds(owner))
    }

    fn hold_context(self, context: StaticFunctionContext) -> bool {
        self.holds(match context {
            StaticFunctionContext::Initializer(name) => name,
            StaticFunctionContext::Argument { call, .. } => call,
            StaticFunctionContext::Returned(function) => function,
        })
    }
}

/// One edit inside a function body, with the source on both sides.
#[derive(Clone, Copy)]
pub(crate) struct BodyShift<'source> {
    shift: EditShift,
    /// The innermost function around the edit in the old source: its body, or the whole
    /// function where it is a value.
    body: ByteRange,
    old: &'source str,
    new: &'source str,
    /// The local names that the edit took out, and those it wrote.
    gone: WrittenLocals<'source>,
    came: WrittenLocals<'source>,
}

impl<'source> BodyShift<'source> {
    /// The edit from `old` to `new` when one of `functions` of the old source encloses it.
    pub(crate) fn within(
        shift: EditShift,
        functions: impl Iterator<Item = ByteRange>,
        (old, new): (&'source str, &'source str),
        (gone, came): (&'source [ByteRange], &'source [ByteRange]),
    ) -> Option<Self> {
        let edited = shift.old_inside();
        let functions = functions
            .filter(|body| body.start < edited.start && edited.end <= body.end)
            .collect::<Vec<_>>();
        let length = |body: &ByteRange| body.end - body.start;
        let body = functions.iter().copied().min_by_key(length)?;
        let around = functions.iter().copied().max_by_key(length)?;
        let mut edit = Self {
            shift,
            body,
            old,
            new,
            gone: WrittenLocals {
                edited,
                around,
                places: gone,
            },
            came: WrittenLocals {
                edited: shift.new_inside(),
                around,
                places: came,
            },
        };
        edit.came.around = edit.place(around)?;
        Some(edit)
    }

    /// The new place of an old range; `None` when an end lies inside the edit. What stands
    /// right behind an insertion moves with it, and what stands right before it stays.
    pub(crate) fn place(self, range: ByteRange) -> Option<ByteRange> {
        let edited = self.shift.old_inside();
        let start = self
            .behind(range.start)
            .or_else(|| Some(range.start).filter(|&start| start <= edited.start))?;
        let end = Some(range.end)
            .filter(|&end| end <= edited.start)
            .or_else(|| self.behind(range.end))?;
        Some(ByteRange { start, end })
    }

    /// The new place of an old position behind the edit.
    fn behind(self, position: u64) -> Option<u64> {
        let distance = position.checked_sub(self.shift.old_inside().end)?;
        self.shift.new_inside().end.checked_add(distance)
    }

    /// The new place of a range whose text another file reads. The edit lies outside it, or
    /// inside a function it holds whole.
    pub(crate) fn kept(self, range: ByteRange) -> Option<ByteRange> {
        let edited = self.shift.old_inside();
        let overlaps = range.start < edited.end && edited.start < range.end;
        self.place(range)
            .filter(|_| !overlaps || range.encloses(self.body))
    }

    pub(crate) fn same(self, old: ByteRange, new: ByteRange) -> bool {
        self.kept(old) == Some(new)
    }

    pub(crate) fn same_optional(self, old: Option<ByteRange>, new: Option<ByteRange>) -> bool {
        match (old, new) {
            (Some(old), Some(new)) => self.same(old, new),
            (None, None) => true,
            _ => false,
        }
    }

    /// Whether a declaration lies entirely inside the function containing the edit.
    pub(crate) fn inside_body(self, range: ByteRange) -> bool {
        self.body.encloses(range)
    }

    pub(crate) fn placed(self, old: ByteRange, new: ByteRange) -> bool {
        self.place(old) == Some(new)
    }

    /// Whether the same stands before the declarator `old` as before `new`: `const`, the comma
    /// behind another declarator, or neither. A second name of a value is read from that text.
    pub(crate) fn is_constant_alike(self, old: ByteRange, new: ByteRange) -> bool {
        let stands_behind = |source: &str, declarator: ByteRange| {
            let before = ByteRange {
                start: 0,
                end: declarator.start,
            };
            let ends = [EcmaScriptKeyword::Const.as_str(), ","];
            text(source, before).map(|text| ends.map(|end| text.trim_end().ends_with(end)))
        };
        stands_behind(self.old, old) == stands_behind(self.new, new)
    }

    /// Whether `old` and `new` pair row by row.
    pub(crate) fn rows<T>(self, old: &[T], new: &[T], same: impl Fn(Self, &T, &T) -> bool) -> bool {
        old.len() == new.len() && old.iter().zip(new).all(|(old, new)| same(self, old, new))
    }

    /// Whether `old` and `new` pair row by row, without the rows that belong to the local
    /// names the edit took out or wrote. `belongs` states which do. A row is left out only
    /// where a reader comes to it by one of the ranges that `belongs` names.
    pub(crate) fn rows_beside<T>(
        self,
        (old, new): (&[T], &[T]),
        belongs: impl Fn(WrittenLocals<'_>, &T) -> bool,
        same: impl Fn(Self, &T, &T) -> bool,
    ) -> bool {
        let mut old = old.iter().filter(|row| !belongs(self.gone, row));
        let mut new = new.iter().filter(|row| !belongs(self.came, row));
        loop {
            match (old.next(), new.next()) {
                (None, None) => return true,
                (Some(old), Some(new)) if same(self, old, new) => {}
                _ => return false,
            }
        }
    }

    fn all_kept(self, old: &[ByteRange], new: &[ByteRange]) -> bool {
        self.rows(old, new, |edit, old, new| edit.same(*old, *new))
    }

    fn all_placed(self, old: &[ByteRange], new: &[ByteRange]) -> bool {
        self.rows(old, new, |edit, old, new| edit.placed(*old, *new))
    }

    fn pairs_kept(self, old: &[(ByteRange, ByteRange)], new: &[(ByteRange, ByteRange)]) -> bool {
        self.rows(old, new, Self::pair)
    }

    fn pairs_kept_beside(
        self,
        old: &[(ByteRange, ByteRange)],
        new: &[(ByteRange, ByteRange)],
    ) -> bool {
        let belongs =
            |locals: WrittenLocals<'_>, row: &(ByteRange, ByteRange)| locals.hold_both(*row);
        self.rows_beside((old, new), belongs, Self::pair)
    }

    fn pairs_placed_beside(
        self,
        old: &[(ByteRange, ByteRange)],
        new: &[(ByteRange, ByteRange)],
    ) -> bool {
        self.rows_beside(
            (old, new),
            |locals, row| locals.hold_both(*row),
            |edit, old, new| edit.placed(old.0, new.0) && edit.placed(old.1, new.1),
        )
    }

    fn pair(self, old: &(ByteRange, ByteRange), new: &(ByteRange, ByteRange)) -> bool {
        self.same(old.0, new.0) && self.same(old.1, new.1)
    }

    fn binding(self, old: &StaticBinding, new: &StaticBinding) -> bool {
        let evidence = match (old.kind, new.kind) {
            (
                StaticBindingKind::JavaScriptImport { module, export },
                StaticBindingKind::JavaScriptImport {
                    module: new_module,
                    export: new_export,
                },
            ) => self.same(module, new_module) && self.same_optional(export, new_export),
            (
                StaticBindingKind::JavaScriptEdgeNamespace { module },
                StaticBindingKind::JavaScriptEdgeNamespace { module: new_module },
            ) => self.same(module, new_module),
            (
                StaticBindingKind::JavaScriptRequire {
                    require,
                    module,
                    export,
                },
                StaticBindingKind::JavaScriptRequire {
                    require: new_require,
                    module: new_module,
                    export: new_export,
                },
            ) => {
                self.same(require, new_require)
                    && self.same(module, new_module)
                    && self.same_optional(export, new_export)
            }
            (
                StaticBindingKind::JavaScriptTypeImport { module, export },
                StaticBindingKind::JavaScriptTypeImport {
                    module: new_module,
                    export: new_export,
                },
            ) => self.same(module, new_module) && self.same(export, new_export),
            (
                StaticBindingKind::JavaScriptClassValue { body },
                StaticBindingKind::JavaScriptClassValue { body: new_body },
            ) => self.same(body, new_body),
            (
                StaticBindingKind::JavaScriptInstance { constructor },
                StaticBindingKind::JavaScriptInstance {
                    constructor: new_constructor,
                },
            )
            | (
                StaticBindingKind::JavaScriptConstInstance { constructor },
                StaticBindingKind::JavaScriptConstInstance {
                    constructor: new_constructor,
                },
            ) => self.same(constructor, new_constructor),
            // The other evidence of an ECMAScript binding holds no range.
            (old, new) => old == new,
        };
        let (from, now) = (old.available_from, new.available_from);
        let available =
            self.behind(from) == Some(now) || from == now && from <= self.shift.old_inside().start;
        evidence && self.same(old.name, new.name) && self.placed(old.scope, new.scope) && available
    }

    fn parameter(self, old: &StaticParameter, new: &StaticParameter) -> bool {
        self.placed(old.function, new.function)
            && self.same_optional(old.owner, new.owner)
            && old.index == new.index
            && self.same(old.name, new.name)
    }

    /// Whether both give the same literal or none. What else they give is compared for each
    /// function ([`StaticFacts::changed_results`]).
    fn returned_value(self, old: StaticReturn, new: StaticReturn) -> bool {
        self.same_optional(old.object(), new.object())
    }

    /// Whether a class name in an edited `return` can stand for a local name of the edit.
    fn can_rebind(self, values: &[StaticReturn]) -> bool {
        let writes_locals = !self.gone.places.is_empty() || !self.came.places.is_empty();
        let mut classes = values.iter().filter_map(|value| value.instance());
        writes_locals && classes.any(|class| self.kept(class).is_none())
    }

    fn context(self, old: StaticFunctionContext, new: StaticFunctionContext) -> bool {
        match (old, new) {
            (StaticFunctionContext::Initializer(old), StaticFunctionContext::Initializer(new)) => {
                self.same(old, new)
            }
            (
                StaticFunctionContext::Argument { call, index },
                StaticFunctionContext::Argument {
                    call: new_call,
                    index: new_index,
                },
            ) => index == new_index && self.placed(call, new_call),
            (StaticFunctionContext::Returned(old), StaticFunctionContext::Returned(new)) => {
                self.placed(old, new)
            }
            _ => false,
        }
    }

    /// Whether the literals among `bodies` that hold the edited function answer as before
    /// whether a spread or a computed key follows a property: that is read from their text.
    fn settles_alike(self, bodies: impl Iterator<Item = ByteRange>) -> bool {
        let later = |source: &str, range: ByteRange| {
            let tokens = [EcmaScriptToken::Spread.as_str(), "["];
            text(source, range).map(|text| tokens.map(|token| text.contains(token)))
        };
        let mut around = bodies.filter(|body| body.encloses(self.body));
        around.next().is_none()
            || self
                .place(self.body)
                .is_some_and(|new| later(self.old, self.body) == later(self.new, new))
    }

    /// Whether the edited function itself names `exports`. What its local names hold then
    /// decides what the file exports: `const run = pick(); exports.run = run;`.
    fn may_export(self) -> bool {
        text(self.old, self.body)
            .is_none_or(|body| body.contains(EcmaScriptWellKnownName::Exports.as_str()))
    }

    /// Whether the edit may lie in a value written to a member. `this.run =
    /// this.run.bind(this)` keeps the member it writes, which is read from that text.
    fn writes_a_member(self, target: ByteRange) -> bool {
        let edited = self.shift.old_inside();
        self.body.start <= target.start
            && target.end <= edited.start
            && text(self.old, target).is_none_or(|target| target.contains(['.', '[']))
            && text(
                self.old,
                ByteRange {
                    start: target.end,
                    end: edited.start,
                },
            )
            .is_none_or(|between| !between.contains([';', '{', '}']))
    }
}

pub(crate) fn text(source: &str, range: ByteRange) -> Option<&str> {
    let start = usize::try_from(range.start).ok()?;
    source.get(start..usize::try_from(range.end).ok()?)
}

/// The written element types, each with whether it is the type of a bound name.
fn named_types(
    types: &[(ByteRange, ByteRange)],
    bindings: &[StaticBinding],
) -> Vec<((ByteRange, ByteRange), bool)> {
    let bound = bindings.iter().map(|binding| binding.name);
    let bound = bound.collect::<BTreeSet<_>>();
    let types = types.iter().copied();
    types.map(|row| (row, bound.contains(&row.0))).collect()
}

/// What another file reads of the `return`s of a function besides their literals.
#[derive(PartialEq, Eq)]
struct GivenResult<'source> {
    /// The classes of its instances as written; none when a `return` gives another value.
    classes: Option<BTreeSet<&'source str>>,
    /// Whether a `return` gives a value that is no literal.
    gives_value: bool,
}

impl StaticFacts {
    /// The names of the functions whose `return`s give other files another result in `new`:
    /// instances of other classes, or a value where there was none.
    pub(crate) fn changed_results(&self, new: &Self, edit: BodyShift<'_>) -> Vec<ByteRange> {
        let (before, now) = (self.returns_by_function(), new.returns_by_function());
        let (async_before, async_now) = (self.async_functions(), new.async_functions());
        let changed = before.iter().filter(|(function, values)| {
            let place = edit.place(**function);
            let Some((place, now)) = place.and_then(|place| Some((place, now.get(&place)?))) else {
                return false;
            };
            edit.can_rebind(values)
                || async_before.contains(*function) != async_now.contains(&place)
                || self.given_result(**function, values, edit.old)
                    != new.given_result(place, now, edit.new)
        });
        changed.map(|(function, _)| *function).collect()
    }

    /// The names of the async functions, whose results are read through an await expression.
    fn async_functions(&self) -> BTreeSet<ByteRange> {
        let values = self.values().iter();
        values
            .filter(|value| value.kind == super::StaticValueKind::Async)
            .map(|value| value.range)
            .collect()
    }

    fn returns_by_function(&self) -> BTreeMap<ByteRange, Vec<StaticReturn>> {
        let mut returns = BTreeMap::<_, Vec<_>>::new();
        for &(function, value) in self.returned_values() {
            returns.entry(function).or_default().push(value);
        }
        returns
    }

    fn given_result<'source>(
        &self,
        function: ByteRange,
        values: &[StaticReturn],
        source: &'source str,
    ) -> GivenResult<'source> {
        let is_other =
            |value: &StaticReturn| matches!(value, StaticReturn::Object(_) | StaticReturn::Other);
        let classes = values.iter().filter_map(|value| value.instance());
        let classes = classes
            .map(|class| text(source, class))
            .collect::<Option<BTreeSet<_>>>();
        let given = values
            .iter()
            .filter(|value| matches!(value, StaticReturn::Instance(_) | StaticReturn::Other));
        // Each conditional return with two literals has one value and two branches.
        let branches = self.returned_branch_objects().iter();
        let conditional = branches.filter(|(owner, _)| *owner == function).count() / 2;
        GivenResult {
            classes: classes.filter(|classes| !classes.is_empty() && !values.iter().any(is_other)),
            gives_value: given.count() > conditional,
        }
    }

    /// Whether `new` holds the rows of these facts that the resolution of another file
    /// reads, each at the place `edit` moves it to. `classes` are the class bodies of the
    /// file, whose members no spread replaces.
    #[expect(
        clippy::too_many_lines,
        reason = "one place names every row an ECMAScript file states"
    )]
    pub(crate) fn agrees_outside_body(
        &self,
        new: &Self,
        edit: BodyShift<'_>,
        classes: &BTreeSet<ByteRange>,
    ) -> bool {
        // Each field is named, so that a new one has to be placed here.
        let StaticFactsParts {
            jvm_arguments: _,
            jvm_methods: _,
            javascript_module_syntax,
            commonjs_writes,
            unbound_imports,
            object_writes,
            skippable,
            javascript_module_statement,
            typescript_module_imports,
            javascript_dynamic_imports,
            type_imports,
            commonjs_export,
            commonjs_expression_export,
            references,
            javascript_documented_types,
            members: _,
            values: _,
            loops: _,
            class_checks: _,
            member_aliases,
            declared_types,
            written_lists,
            type_signatures,
            parameters,
            callback_pattern_parameters,
            function_types,
            return_types,
            function_contexts,
            member_callbacks,
            member_type_shapes,
            declared_returns,
            destructured,
            call_object_selectors,
            function_values,
            javascript_wrapped_arrow_bodies,
            javascript_default_properties,
            function_scopes,
            static_blocks,
            heritage_edges,
            calls: _,
            bindings,
            reexports,
            assignments,
            assigned_calls,
            assigned_objects,
            function_writes,
            member_copies,
            element_types,
            element_returns,
            object_members,
            body_members,
            typescript_union_branches,
            returned_values,
            plain_return_objects,
            returned_branch_objects,
            spread_values,
            constructed_members,
            valueless_fields,
            unread_places,
            unsupported_bindings,
            conditional_items,
            // Only Rust and Python fill the rest.
            rust_uses: _,
            rust_value_reads: _,
            rust_argument_value_reads: _,
            rust_generic_references: _,
            rust_crate_paths: _,
            rust_crate_visibility: _,
            rust_parent_module_references: _,
            rust_local_values: _,
            rust_local_types: _,
            rust_field_sites: _,
            rust_root_macro_calls: _,
            rust_textual_macro_calls: _,
            rust_macro_definitions: _,
            rust_macro_barriers: _,
            rust_mutable_locals: _,
            rust_crate_prelude: _,
            rust_file_prelude: _,
            inherent_impls: _,
            receiver_arguments: _,
            expression_scopes: _,
            evaluated_outside: _,
            python_deletions: _,
            python_local_reads: _,
            python_captured_local_reads: _,
            python_receiver_reads: _,
            python_variadic_reads: _,
            python_comprehension_reads: _,
            python_initializers: _,
            python_keyword_arguments: _,
            non_none_guards: _,
            python_returns: _,
            python_operations: _,
            closure_calls: _,
            rust_branch_values: _,
            rust_lists: _,
            rust_operators: _,
            rust_pattern_bindings: _,
        } = &self.0;
        let now = &new.0;
        let types = |references: &[StaticReference]| {
            let types = references.iter().copied();
            types
                .filter(|reference| reference.role == ReferenceRole::Type)
                .collect::<Vec<_>>()
        };
        let module = || {
            *javascript_module_syntax == now.javascript_module_syntax
                && *javascript_module_statement == now.javascript_module_statement
                && *commonjs_expression_export == now.commonjs_expression_export
                && edit.rows(commonjs_writes, &now.commonjs_writes, |edit, old, new| {
                    edit.same(old.0, new.0) && old.1 == new.1
                })
                && edit.rows(object_writes, &now.object_writes, |edit, old, new| {
                    edit.same(old.0, new.0)
                        && edit.same(old.1, new.1)
                        && edit.same_optional(old.2, new.2)
                })
                && edit.rows(unbound_imports, &now.unbound_imports, |edit, old, new| {
                    edit.same(old.0, new.0) && edit.same_optional(old.1, new.1) && old.2 == new.2
                })
                && edit.all_placed(skippable, &now.skippable)
                && edit.all_kept(typescript_module_imports, &now.typescript_module_imports)
                && edit.all_kept(javascript_dynamic_imports, &now.javascript_dynamic_imports)
                && edit.all_kept(type_imports, &now.type_imports)
                && match (commonjs_export, &now.commonjs_export) {
                    (Some(old), Some(new)) => {
                        // The file scans its own reads for the name of such an export.
                        !old.synchronized
                            && !new.synchronized
                            && edit.same(old.assignment, new.assignment)
                            && edit.all_kept(&old.initialized, &new.initialized)
                            && edit.same_optional(old.literal, new.literal)
                            && edit.same_optional(old.anonymous_callable, new.anonymous_callable)
                    }
                    (None, None) => true,
                    _ => false,
                }
                && edit.rows(reexports, &now.reexports, |edit, old, new| {
                    edit.same(old.name, new.name)
                        && edit.same(old.module, new.module)
                        && edit.same(old.export, new.export)
                })
                && !self.writes_an_export_twice(edit.old)
                && !edit.may_export()
        };
        let written_types = || {
            edit.rows_beside(
                (&types(references), &types(&now.references)),
                |locals, row| locals.holds(row.target),
                |edit, old, new| edit.same(old.target, new.target),
            ) && edit.all_kept(
                javascript_documented_types,
                &now.javascript_documented_types,
            ) && edit.pairs_kept_beside(declared_types, &now.declared_types)
                && edit.rows_beside(
                    (type_signatures, &now.type_signatures),
                    |locals, row| locals.holds(row.0),
                    |edit, old, new| edit.same(old.0, new.0) && old.1 == new.1,
                )
                // No other file reads a call or the documentation of a parameter inside a
                // function, and so none reads its list. It can read a call around the function,
                // as `export const box = pair(() => 1, one)`. The named types of the parts are
                // among the references above.
                && edit.rows_beside(
                    (written_lists, &now.written_lists),
                    |locals, row| {
                        row.1.is_read_locally() && locals.around.encloses(row.0)
                            || locals.holds(row.0)
                    },
                    |edit, old, new| {
                        edit.same(old.0, new.0)
                            && old.1 == new.1
                            && edit.all_placed(&old.2, &new.2)
                    },
                )
                && edit.pairs_kept_beside(function_types, &now.function_types)
                && edit.rows_beside(
                    (return_types, &now.return_types),
                    |locals, row| locals.hold_both(*row),
                    |edit, old, new| edit.placed(old.0, new.0) && edit.same(old.1, new.1),
                )
                && edit.pairs_kept(member_type_shapes, &now.member_type_shapes)
                && edit.rows_beside(
                    (declared_returns, &now.declared_returns),
                    |locals, row| {
                        locals.hold_both((row.owner, row.function))
                            && locals.holds(row.annotation)
                            && row.member.is_none_or(|member| locals.holds(member))
                    },
                    |edit, old, new| {
                        edit.same(old.owner, new.owner)
                            && edit.placed(old.function, new.function)
                            && edit.same_optional(old.member, new.member)
                            && edit.same(old.annotation, new.annotation)
                    },
                )
                // A class is searched for each `this.name` with such a type, so only the types
                // of the names themselves are left out.
                && edit.rows_beside(
                    (
                        &named_types(element_types, bindings),
                        &named_types(&now.element_types, &now.bindings),
                    ),
                    |locals, (row, is_binding)| *is_binding && locals.hold_both(*row),
                    |edit, old, new| edit.pair(&old.0, &new.0),
                )
                && edit.pairs_kept_beside(element_returns, &now.element_returns)
                && edit.rows(
                    typescript_union_branches,
                    &now.typescript_union_branches,
                    |edit, old, new| {
                        edit.same(old.owner, new.owner)
                            && edit.same(old.union, new.union)
                            && edit.same(old.branch, new.branch)
                    },
                )
                && edit.rows(heritage_edges, &now.heritage_edges, |edit, old, new| {
                    edit.same(old.from, new.from)
                        && edit.same(old.target, new.target)
                        && old.kind == new.kind
                })
        };
        let functions = || {
            let belongs =
                |locals: WrittenLocals<'_>, row: &StaticParameter| locals.hold_parameter(row);
            edit.rows_beside((parameters, &now.parameters), belongs, BodyShift::parameter)
                && edit.rows_beside(
                    (
                        callback_pattern_parameters,
                        &now.callback_pattern_parameters,
                    ),
                    belongs,
                    BodyShift::parameter,
                )
                && edit.rows_beside(
                    (function_contexts, &now.function_contexts),
                    |locals, row| locals.holds(row.0) && locals.hold_context(row.1),
                    |edit, old, new| edit.placed(old.0, new.0) && edit.context(old.1, new.1),
                )
                && edit.rows(member_callbacks, &now.member_callbacks, |edit, old, new| {
                    edit.same(old.parameter, new.parameter)
                        && edit.same(old.property, new.property)
                        && edit.placed(old.callback, new.callback)
                        && edit.same(old.asserted, new.asserted)
                        && edit.same_optional(old.intersection, new.intersection)
                })
                && edit.pairs_placed_beside(function_values, &now.function_values)
                && edit.pairs_placed_beside(
                    javascript_wrapped_arrow_bodies,
                    &now.javascript_wrapped_arrow_bodies,
                )
                && edit.all_kept(
                    javascript_default_properties,
                    &now.javascript_default_properties,
                )
                && edit.rows_beside(
                    (function_scopes, &now.function_scopes),
                    |locals, row| locals.holds(*row),
                    |edit, old, new| edit.placed(*old, *new),
                )
                && edit.all_placed(static_blocks, &now.static_blocks)
                && edit.rows_beside(
                    (returned_values, &now.returned_values),
                    |locals, row| {
                        locals.holds(row.0) && row.1.range().is_none_or(|value| locals.holds(value))
                    },
                    |edit, old, new| edit.same(old.0, new.0) && edit.returned_value(old.1, new.1),
                )
                && edit.rows_beside(
                    (plain_return_objects, &now.plain_return_objects),
                    |locals, row| locals.holds(*row),
                    |edit, old, new| edit.same(*old, *new),
                )
                && edit.pairs_kept(returned_branch_objects, &now.returned_branch_objects)
        };
        let values = || {
            edit.rows_beside(
                (bindings, &now.bindings),
                |locals, row| locals.holds(row.name),
                BodyShift::binding,
            ) && edit.rows_beside(
                (destructured, &now.destructured),
                |locals, row| {
                    locals.holds(row.0)
                        && row.1.is_none_or(|key| locals.stands_beside(key))
                        && locals.stands_beside(row.2)
                },
                |edit, old, new| {
                    edit.same(old.0, new.0)
                        && edit.same_optional(old.1, new.1)
                        && edit.placed(old.2, new.2)
                },
            ) && edit.rows_beside(
                (call_object_selectors, &now.call_object_selectors),
                |locals, row| locals.stands_beside(row.0) && locals.stands_beside(row.1),
                |edit, old, new| edit.same(old.0, new.0) && edit.placed(old.1, new.1),
            ) && edit.all_kept(assignments, &now.assignments)
                && edit.rows(assigned_calls, &now.assigned_calls, |edit, old, new| {
                    edit.same(old.target, new.target)
                        && edit.placed(old.call, new.call)
                        && edit.placed(old.block, new.block)
                })
                && edit.rows(assigned_objects, &now.assigned_objects, |edit, old, new| {
                    edit.same(old.target, new.target)
                        && edit.same(old.object, new.object)
                        && edit.placed(old.block, new.block)
                })
                && edit.all_kept(function_writes, &now.function_writes)
                && edit.rows(member_aliases, &now.member_aliases, |edit, old, new| {
                    edit.same(old.name, new.name) && edit.same(old.target, new.target)
                })
                && edit.rows(member_copies, &now.member_copies, |edit, old, new| {
                    edit.same(old.assignment, new.assignment)
                        && edit.same(old.target, new.target)
                        && edit.same(old.value, new.value)
                })
                && edit.pairs_placed_beside(object_members, &now.object_members)
                && edit.rows_beside(
                    (body_members, &now.body_members),
                    |locals, row| {
                        locals.hold_both((row.member, row.body)) && locals.holds(row.holder)
                    },
                    |edit, old, new| {
                        edit.placed(old.member, new.member)
                            && edit.placed(old.body, new.body)
                            && edit.placed(old.holder, new.holder)
                    },
                )
                && edit.pairs_kept_beside(spread_values, &now.spread_values)
                && edit.pairs_kept(constructed_members, &now.constructed_members)
                && edit.all_kept(valueless_fields, &now.valueless_fields)
                && edit.all_placed(unread_places, &now.unread_places)
                && edit.all_placed(unsupported_bindings, &now.unsupported_bindings)
                && conditional_items.is_empty()
                && now.conditional_items.is_empty()
        };
        let text_checks = || {
            let literals = body_members.iter().map(|row| row.body);
            edit.settles_alike(literals.filter(|body| !classes.contains(body)))
                && !assignments
                    .iter()
                    .any(|&target| edit.writes_a_member(target))
        };
        let callees = || {
            edit.rows_beside(
                (&self.callees_around_names(), &new.callees_around_names()),
                |locals, row| locals.holds(*row),
                |edit, old, new| edit.placed(*old, *new),
            )
        };
        module() && written_types() && functions() && values() && text_checks() && callees()
    }

    /// The callees that hold a name another file can follow: the receiver of a write, the
    /// value of a member or of a spread, the base of a class. A function in a callee runs
    /// before what follows it, so a name declared later stands for nothing there.
    fn callees_around_names(&self) -> Vec<ByteRange> {
        let facts = &self.0;
        let names = facts.assignments.iter().map(|write| write.start);
        let names = names
            .chain(facts.body_members.iter().map(|row| row.member.start))
            .chain(facts.spread_values.iter().map(|row| row.1.start))
            .chain(facts.heritage_edges.iter().map(|edge| edge.target.start))
            .collect::<BTreeSet<_>>();
        let callees = facts.calls.iter().map(|call| call.callee_range);
        callees
            .filter(|callee| names.range(callee.start..callee.end).next().is_some())
            .collect()
    }

    /// The names that a member is written through, as `alias` in `alias.run = value`.
    pub(crate) fn written_receivers<'source>(
        &self,
        source: &'source str,
    ) -> BTreeSet<&'source str> {
        let targets = self.0.assignments.iter();
        targets
            .filter_map(|&target| {
                let target = text(source, target)?
                    .trim_start_matches(|next: char| next == '(' || next.is_whitespace());
                let end = target
                    .find(|next: char| !(next.is_alphanumeric() || matches!(next, '_' | '$')))?;
                Some(&target[..end])
            })
            .collect()
    }

    /// Whether two assignments write the same export. Which of them initializes a class is
    /// read from the statements between them.
    fn writes_an_export_twice(&self, source: &str) -> bool {
        let mut written = BTreeSet::new();
        let targets = self.0.assignments.iter();
        targets
            .filter_map(|&target| text(source, target))
            .filter(|target| target.contains(EcmaScriptWellKnownName::Exports.as_str()))
            .any(|target| !written.insert(target))
    }

    /// The function values, each from its parameters to the end of its body.
    pub(crate) fn function_value_ranges(&self) -> impl Iterator<Item = ByteRange> + '_ {
        self.0.function_values.iter().map(|&(function, _)| function)
    }
}
