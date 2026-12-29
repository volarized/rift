//! Root files selected by a configuration, with paths relative to their declaring file.

use super::{Config, folder_path};

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct RootSelection {
    files: Option<Vec<String>>,
    include: Option<Patterns>,
    exclude: Option<Patterns>,
    out_dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Patterns {
    paths: Vec<String>,
}

/// TypeScript gives only `*`, `?` and a whole `**` component wildcard meaning.
fn component_matches(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pattern = pattern.encode_utf16().collect::<Vec<_>>();
    let name = name.encode_utf16().collect::<Vec<_>>();
    let (mut p, mut n, mut star, mut retry) = (0, 0, None, 0);
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == u16::from(b'?') || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == u16::from(b'*') {
            star = Some(p);
            p += 1;
            retry = n;
        } else if let Some(at) = star {
            retry += 1;
            n = retry;
            p = at + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == u16::from(b'*') {
        p += 1;
    }
    p == pattern.len()
}

fn path_matches(pattern: &str, path: &str) -> bool {
    let parts = path.split('/').collect::<Vec<_>>();
    let mut matched = vec![false; parts.len() + 1];
    matched[0] = true;
    for component in pattern.split('/') {
        let mut next = vec![false; matched.len()];
        if component == "**" {
            next[0] = matched[0];
            for at in 0..parts.len() {
                next[at + 1] = matched[at + 1] || (next[at] && !parts[at].starts_with('.'));
            }
        } else {
            for at in 0..parts.len() {
                next[at + 1] = matched[at] && component_matches(component, parts[at]);
            }
        }
        matched = next;
    }
    matched[parts.len()]
}

impl Patterns {
    fn new(directory: &str, paths: &[String]) -> Self {
        let paths = paths
            .iter()
            .filter_map(|path| folder_path(directory, path))
            .map(|path| {
                let last = path.rsplit('/').next().unwrap_or(&path);
                if last.contains(['*', '?', '.']) {
                    path
                } else if path.is_empty() {
                    "**/*".to_owned()
                } else {
                    format!("{path}/**/*")
                }
            })
            .collect();
        Self { paths }
    }

    fn accepts(&self, path: &str) -> bool {
        self.paths.iter().any(|pattern| path_matches(pattern, path))
    }

    fn excludes(&self, path: &str) -> bool {
        std::iter::once(path.len())
            .chain(path.rmatch_indices('/').map(|(at, _)| at))
            .any(|end| self.accepts(&path[..end]))
    }
}

impl RootSelection {
    pub(super) fn written_in(config: &Config, directory: &str) -> Self {
        Self {
            files: config.files.as_ref().map(|files| {
                files
                    .iter()
                    .filter_map(|path| folder_path(directory, path))
                    .collect()
            }),
            include: config
                .include
                .as_ref()
                .map(|paths| Patterns::new(directory, paths)),
            exclude: config
                .exclude
                .as_ref()
                .map(|paths| Patterns::new(directory, paths)),
            out_dir: config
                .compiler_options
                .out_dir
                .as_deref()
                .and_then(|path| folder_path(directory, path)),
        }
    }

    pub(super) fn merge(&mut self, other: Self) {
        self.files = other.files.or(self.files.take());
        self.include = other.include.or(self.include.take());
        self.exclude = other.exclude.or(self.exclude.take());
        self.out_dir = other.out_dir.or(self.out_dir.take());
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (files, mut tracker) = self.files.get_heap_size_with_tracker(tracker);
        let mut bytes = files;
        for patterns in [&self.include, &self.exclude].into_iter().flatten() {
            let (size, next) = patterns.paths.get_heap_size_with_tracker(tracker);
            bytes = bytes.saturating_add(size);
            tracker = next;
        }
        let (out, tracker) = self.out_dir.get_heap_size_with_tracker(tracker);
        (bytes.saturating_add(out), tracker)
    }

    pub(super) fn prefixes(&self, directory: &str) -> Vec<String> {
        let mut prefixes = self.files.clone().unwrap_or_default();
        if let Some(include) = &self.include {
            prefixes.extend(include.paths.iter().map(|path| {
                let before = path
                    .find(['*', '?'])
                    .map_or(path.as_str(), |at| &path[..at]);
                if before.len() == path.len() {
                    before.trim_end_matches('/').to_owned()
                } else {
                    before
                        .rsplit_once('/')
                        .map_or("", |(directory, _)| directory)
                        .to_owned()
                }
            }));
        } else if self.files.is_none() {
            prefixes.push(directory.to_owned());
        }
        prefixes
    }

    pub(super) fn accepts(&self, path: &str, directory: &str) -> bool {
        if self
            .files
            .as_ref()
            .is_some_and(|files| files.iter().any(|file| file == path))
        {
            return true;
        }
        let included = self.include.as_ref().map_or_else(
            || {
                self.files.is_none()
                    && !path
                        .strip_prefix(directory)
                        .unwrap_or(path)
                        .split('/')
                        .any(|part| part.starts_with('.'))
                    && (directory.is_empty()
                        || path
                            .strip_prefix(directory)
                            .is_some_and(|rest| rest.starts_with('/')))
            },
            |include| include.accepts(path),
        );
        let excluded = self.exclude.as_ref().map_or_else(
            || {
                path.split('/').any(|part| {
                    matches!(part, "node_modules" | "bower_components" | "jspm_packages")
                }) || self.out_dir.as_deref().is_some_and(|out| {
                    path.strip_prefix(out)
                        .is_some_and(|tail| tail.starts_with('/'))
                })
            },
            |exclude| exclude.excludes(path),
        );
        included && !excluded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_uses_typescript_wildcards_and_literal_brackets() {
        let patterns = |values: &[&str]| {
            Patterns::new(
                "",
                &values
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert!(patterns(&["src/[id]"]).accepts("src/[id]/main.ts"));
        assert!(!patterns(&["src/[id]"]).accepts("src/i/main.ts"));
        assert!(patterns(&["src/*"]).excludes("src/sub/main.ts"));
        assert!(!patterns(&["src/**/*"]).accepts("src/.hidden/main.ts"));
        assert!(!patterns(&["src/**/*"]).accepts("src/.main.ts"));
        assert!(patterns(&["."]).accepts("src/main.ts"));
        assert!(patterns(&["src/.hidden/*"]).accepts("src/.hidden/main.ts"));
    }
    #[test]
    fn default_selection_starts_inside_the_configuration_folder_and_excludes_output() {
        let config =
            Config::parse(r#"{"compilerOptions":{"outDir":"dist"}}"#).expect("configuration");
        let selection = RootSelection::written_in(&config, ".storybook");
        assert!(selection.accepts(".storybook/main.ts", ".storybook"));
        assert!(!selection.accepts(".storybook/.hidden/main.ts", ".storybook"));
        assert!(!selection.accepts(".storybook/dist/main.ts", ".storybook"));
        assert!(!selection.accepts(".storybook/node_modules/pkg/main.ts", ".storybook"));
    }
}
