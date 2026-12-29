//! What `pnpm-workspace.yaml` states of the packages of a workspace.

/// The file pnpm reads the packages of a workspace from.
pub const PNPM_WORKSPACE_FILE_NAME: &str = "pnpm-workspace.yaml";

const PACKAGES_KEY: &str = "packages";
const LINK_KEY: &str = "linkWorkspacePackages";

/// The packages and the link setting of `pnpm-workspace.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PnpmWorkspace {
    /// The globs of the package folders, those that leave folders out last, since they decide
    /// for pnpm wherever they stand.
    pub packages: Vec<String>,
    /// Whether pnpm links a package whose version fits a plain range, where the file says so.
    pub links_ranges: Option<bool>,
}

/// Reads the two settings where they stand as pnpm's own documentation writes them: a key at
/// the start of a line, with a plain or quoted value behind it, or a list of these in brackets
/// or below it. Every other form states nothing.
#[must_use]
pub fn pnpm_workspace(text: &str) -> PnpmWorkspace {
    let mut read = PnpmWorkspace::default();
    let mut is_in_packages = false;
    for line in text.lines() {
        let line = without_comment(line).trim_end();
        if line.trim_start().is_empty() {
            continue;
        }
        if is_in_packages && let Some(item) = line.trim_start().strip_prefix("- ") {
            read.packages.extend(scalar(item));
            continue;
        }
        is_in_packages = false;
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            PACKAGES_KEY if value.is_empty() => is_in_packages = true,
            PACKAGES_KEY => {
                let listed = value
                    .strip_prefix('[')
                    .and_then(|value| value.strip_suffix(']'));
                let items = listed.into_iter().flat_map(|items| items.split(','));
                read.packages.extend(items.filter_map(scalar));
            }
            LINK_KEY => read.links_ranges = scalar(value).map(|value| value != "false"),
            _ => {}
        }
    }
    read.packages.sort_by_key(|glob| glob.starts_with('!'));
    read
}

/// The line up to a comment: a `#` at its start or behind a space, outside of quotes.
fn without_comment(line: &str) -> &str {
    let mut quote = None;
    let mut previous = ' ';
    for (at, character) in line.char_indices() {
        match (quote, character) {
            (None, '#') if previous.is_whitespace() => return &line[..at],
            (None, '\'' | '"') => quote = Some(character),
            (Some(open), character) if open == character => quote = None,
            _ => {}
        }
        previous = character;
    }
    line
}

/// The text of a plain or quoted value.
fn scalar(text: &str) -> Option<String> {
    let text = text.trim();
    let quoted = ['\'', '"']
        .into_iter()
        .find_map(|quote| text.strip_prefix(quote)?.strip_suffix(quote));
    let text = quoted.unwrap_or(text);
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_packages_and_the_link_setting_are_read() {
        let packages = |text: &str| pnpm_workspace(text).packages;
        let listed = "# the packages\r\npackages:\r\n  - 'packages/*' # all\r\n\r\n  - \"!**/test/**\"\r\n  - apps/web\r\ncatalog:\r\n  - other\r\n";
        assert_eq!(packages(listed), ["packages/*", "apps/web", "!**/test/**"]);
        assert_eq!(packages("packages:\n- a\n- b/*"), ["a", "b/*"]);
        assert_eq!(packages("packages: ['a', b/*]\n"), ["a", "b/*"]);
        assert_eq!(
            packages("catalog:\n  packages:\n    - a\n"),
            Vec::<String>::new()
        );
        assert_eq!(packages("packages: []\n"), Vec::<String>::new());

        let links = |text: &str| pnpm_workspace(text).links_ranges;
        assert_eq!(links("linkWorkspacePackages: true\n"), Some(true));
        assert_eq!(links("linkWorkspacePackages: deep\n"), Some(true));
        assert_eq!(
            links("packages: [a]\nlinkWorkspacePackages: false\n"),
            Some(false)
        );
        assert_eq!(links("packages: [a]\n"), None);
    }
}
