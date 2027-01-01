//! Type arguments that an annotation gives a generic Python class.

use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, PythonKeyword, PythonResult, StaticBindingKind, StaticCallee};

use super::super::{File, Index, Target, Work};
use super::annotations::{annotation_text, slice_range, top_level_parts};
use super::edge_python_binding;
use super::elements::{Type, call_of};
use super::lookups::place;

impl<'source> Index<'source> {
    /// The type argument that the call at `site` gives: `method` returns a type parameter of
    /// its class, and an annotation states the receiver as that class with its arguments.
    pub(super) fn python_type_argument<'index>(
        &'index self,
        caller: &'index File<'source>,
        site: ByteRange,
        method: Target<'source>,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let StaticCallee::Member { receiver, .. } = call_of(caller, site)?.callee else {
            return None;
        };
        let declaring = self.files.declaring(method)?;
        let class = declaring
            .qualified_target(method.symbol.container.as_deref()?)
            .filter(|class| class.symbol.kinds.contains(&SymbolKind::Constructible))?;
        let StaticBindingKind::PythonFunction {
            annotation,
            result: PythonResult::Value | PythonResult::Unknown,
            ..
        } = *declaring
            .python_values
            .get(&method.symbol.name_range?.end)?
        else {
            return None;
        };
        let index = self.python_type_parameter(declaring, class, annotation, work)?;
        let Type::Written(file, stated) = self.python_value_type(caller, receiver, work)? else {
            return None;
        };
        let stated = self.python_stated_annotation(file, stated, work)?;
        let written = file.text(stated)?;
        let (head, arguments) = annotation_text(written).split_once('[')?;
        // A class below this one can give the parameter another argument.
        let head = slice_range(stated, written, head.trim())?;
        let stated_class = self.python_annotation(file, head, work)?;
        if place(stated_class) != place(class) {
            return None;
        }
        let arguments = top_level_parts(arguments.strip_suffix(']')?, ',', work);
        let argument = slice_range(stated, written, arguments.get(index)?)?;
        Some(Type::Written(file, argument))
    }

    /// Which type parameter of `class` the whole `annotation` names.
    fn python_type_parameter(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        annotation: ByteRange,
        work: &mut Work,
    ) -> Option<usize> {
        let name = annotation_text(file.text(annotation)?);
        if !is_name(name) {
            return None;
        }
        let parameter = edge_python_binding(self, file, name, annotation.start, work)?;
        let parameters = self.python_type_parameters(file, class, work)?;
        let named = |parameter: &ByteRange| file.text(*parameter) == Some(name);
        let index = parameters.iter().position(named)?;
        // A method can have a type parameter of the same name.
        let stated = edge_python_binding(self, file, name, parameters[index].start, work)?;
        (stated == parameter).then_some(index)
    }

    /// The names of the type parameters that `class` states, as `class C[T]` or by a base
    /// `Generic[T]`. A parameter that takes any number of arguments states no places.
    fn python_type_parameters(
        &self,
        file: &File<'source>,
        class: Target<'source>,
        work: &mut Work,
    ) -> Option<Vec<ByteRange>> {
        let name = class.symbol.name_range?;
        let end = class.symbol.item_range.end;
        let behind = |start| ByteRange { start, end };
        let list = bracketed(file, behind(name.end), work).or_else(|| {
            let mut bases = file.facts.heritage_edges().iter();
            let generic = bases.find(|base| {
                work.charge();
                base.from == name
                    && self.python_typing_name(file, base.target, PythonKeyword::Generic, work)
            })?;
            bracketed(file, behind(generic.target.end), work)
        })?;
        let written = file.text(list)?;
        top_level_parts(written, ',', work)
            .into_iter()
            .map(|parameter| {
                // `T: Bound = Default`
                let name = parameter.split([':', '=']).next()?.trim();
                slice_range(list, written, name).filter(|_| is_name(name))
            })
            .collect()
    }
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c == '_' || c.is_alphanumeric())
}

/// What the brackets hold that `range` starts with.
fn bracketed(file: &File<'_>, range: ByteRange, work: &mut Work) -> Option<ByteRange> {
    let written = file.text(range)?;
    let inner = written.trim_start().strip_prefix('[')?;
    let mut depth = 0_usize;
    for (index, character) in inner.char_indices() {
        work.charge();
        match character {
            '[' => depth += 1,
            ']' if depth == 0 => return slice_range(range, written, inner.get(..index)?),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}
