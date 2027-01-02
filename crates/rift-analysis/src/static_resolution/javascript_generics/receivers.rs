//! Substitutions on the class or interface that declares a member.

use super::{Index, Instance, Target, Work};
use rift_protocol::read::EdgeKind;
use std::collections::BTreeSet;

impl<'source> Index<'source> {
    pub(super) fn javascript_generic_heritage(
        &self,
        class: Target<'source>,
        work: &mut Work,
    ) -> bool {
        let Some(file) = self.files.of(class) else {
            return false;
        };
        let Some(name) = class.symbol.name_range else {
            return false;
        };
        if file.type_parameters(name).is_some() {
            return true;
        }
        file.heritage_from(name).any(|edge| {
            work.charge();
            edge.kind == EdgeKind::Extends && file.type_arguments(edge.target).is_some()
        })
    }

    pub(super) fn javascript_generic_declaring(
        &self,
        receiver: &Instance<'source>,
        member: Target<'source>,
        work: &mut Work,
    ) -> Option<Instance<'source>> {
        let container = member.symbol.container.as_deref()?;
        let mut pending = vec![receiver.clone()];
        let mut visited = BTreeSet::new();
        let mut found = None;
        while let Some(receiver) = pending.pop() {
            work.charge();
            let class = receiver.class;
            if !visited.insert((class.file.path, class.symbol.qualified_name.as_str())) {
                continue;
            }
            if class.file.path == member.file.path && class.symbol.qualified_name == container {
                found = Some(receiver);
                continue;
            }
            let file = self.files.of(class)?;
            for edge in file.heritage_from(class.symbol.name_range?) {
                if edge.kind != EdgeKind::Extends {
                    continue;
                }
                if let Some(base) = self.javascript_generic_type(
                    file,
                    edge.target,
                    &receiver.arguments,
                    false,
                    work,
                ) {
                    pending.push(base);
                }
            }
        }
        found
    }
}
