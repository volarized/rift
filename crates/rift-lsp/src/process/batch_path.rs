//! Search the configured and inherited Windows paths for a language engine.
use std::ffi::OsString;
use std::path::PathBuf;

pub(super) fn script_in_path(
    paths: &[Option<OsString>],
    program: &str,
    excluded: &[PathBuf],
) -> Option<PathBuf> {
    // Match discovery: a .cmd in an earlier folder wins over a later .bat.
    find_in_path(
        paths,
        &[&format!("{program}.bat"), &format!("{program}.cmd")],
        excluded,
    )
}

pub(super) fn in_path(
    paths: &[Option<OsString>],
    file: &str,
    excluded: &[PathBuf],
) -> Option<PathBuf> {
    find_in_path(paths, &[file], excluded)
}

/// Check both PATHs in order. Resolve directory aliases before probing for a
/// script, but keep the original spelling for cmd.exe.
fn find_in_path(
    paths: &[Option<OsString>],
    files: &[&str],
    excluded: &[PathBuf],
) -> Option<PathBuf> {
    paths
        .iter()
        .flatten()
        .flat_map(std::env::split_paths)
        .filter(|folder| folder.is_absolute())
        .filter(|folder| {
            excluded.is_empty()
                || folder.canonicalize().is_ok_and(|actual| {
                    !excluded
                        .iter()
                        .any(|dir| dir.as_os_str().eq_ignore_ascii_case(actual.as_os_str()))
                })
        })
        .find_map(|folder| {
            files
                .iter()
                .map(|file| folder.join(file))
                .find(|path| path.is_file())
        })
}

#[cfg(test)]
mod tests {
    use super::{in_path, script_in_path};

    #[test]
    fn batch_scripts_follow_path_folder_order() {
        let first = tempfile::tempdir().expect("first folder");
        let later = tempfile::tempdir().expect("later folder");
        let cmd = first.path().join("engine.cmd");
        let bat = later.path().join("engine.bat");
        std::fs::write(&cmd, "").expect("cmd script");
        std::fs::write(&bat, "").expect("bat script");
        let paths = [
            Some(std::env::join_paths([first.path(), later.path()]).expect("PATH")),
            None,
        ];
        assert_eq!(script_in_path(&paths, "engine", &[]).as_ref(), Some(&cmd));
        assert_eq!(in_path(&paths, "engine.bat", &[]).as_ref(), Some(&bat));
        let reversed = [
            Some(std::env::join_paths([later.path(), first.path()]).expect("PATH")),
            None,
        ];
        assert_eq!(
            script_in_path(&reversed, "engine", &[]).as_ref(),
            Some(&bat)
        );
        let separate = [
            Some(first.path().as_os_str().to_owned()),
            Some(later.path().as_os_str().to_owned()),
        ];
        assert_eq!(script_in_path(&separate, "engine", &[]), Some(cmd));
    }
}
