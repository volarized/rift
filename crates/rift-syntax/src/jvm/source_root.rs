//! Source roots established by a JVM source layout and its package declaration.

/// One source root, with the module folder and source set established by its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JvmSourceRoot<'a> {
    root: &'a str,
    module: &'a str,
    test: bool,
}

impl<'a> JvmSourceRoot<'a> {
    /// Finds a conventional source root, or removes the written package from the directory.
    #[must_use]
    pub fn for_file(path: &'a str, package: Option<&str>) -> Self {
        for (marker, test) in [("src/main/", false), ("src/test/", true)] {
            if let Some(offset) = path
                .find(marker)
                .filter(|offset| *offset == 0 || path.as_bytes()[offset - 1] == b'/')
            {
                let rest = &path[offset + marker.len()..];
                if rest.split_once('/').is_some() {
                    return Self {
                        root: &path[..offset + marker.len() - 1],
                        module: &path[..offset],
                        test,
                    };
                }
            }
        }
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        let root = package
            .and_then(|package| directory.strip_suffix(&package.replace('.', "/")))
            .filter(|root| root.is_empty() || root.ends_with('/'))
            .map_or(directory, |root| root.trim_end_matches('/'));
        Self {
            root,
            module: root,
            test: false,
        }
    }

    /// Whether this caller root can read a target root without a build source-set model.
    #[must_use]
    pub fn admits(self, target: Self) -> bool {
        self.root == target.root
            || (self.test
                && !target.test
                && self.module == target.module
                && target.root.ends_with("src/main"))
    }
}

#[cfg(test)]
mod tests {
    use super::JvmSourceRoot;

    #[test]
    fn main_and_test_roots_stay_inside_their_module() {
        let main = JvmSourceRoot::for_file("left/src/main/java/sample/Client.java", Some("sample"));
        let test = JvmSourceRoot::for_file("left/src/test/java/sample/Use.java", Some("sample"));
        let other =
            JvmSourceRoot::for_file("right/src/main/java/sample/Client.java", Some("sample"));
        let kotlin = JvmSourceRoot::for_file("left/src/main/kotlin/sample/Use.kt", Some("sample"));
        let kotlin_test =
            JvmSourceRoot::for_file("left/src/test/kotlin/sample/Use.kt", Some("sample"));
        assert!(main.admits(kotlin));
        assert!(kotlin.admits(main));
        assert!(kotlin_test.admits(test));
        assert!(!main.admits(kotlin_test));
        assert!(main.admits(main));
        assert!(test.admits(main));
        assert!(!main.admits(test));
        assert!(!test.admits(other));
        assert!(!main.admits(other));
    }
}
