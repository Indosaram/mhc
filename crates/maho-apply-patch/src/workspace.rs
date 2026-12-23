use maho_tools::path_utils::{expand_shell_path, home_variable};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
/// The file a patch header names. Permission checks call this too, so what is checked is what is written.
///
/// SAFETY-DIVERGENCE(senpi gpt-apply-patch/workspace.ts): upstream joins `~/x` to the working directory and leaves
/// `/c/x` on the current Windows drive; both name the same file here as for the other file tools.
pub fn resolve_patch_path(cwd: &Path, file_path: &Path) -> PathBuf {
    resolve_patch_path_with(cwd, file_path, home_variable)
}
fn resolve_patch_path_with(
    cwd: &Path,
    file_path: &Path,
    home: impl FnOnce() -> Option<OsString>,
) -> PathBuf {
    let file_path = match file_path.to_str() {
        Some(text) => expand_shell_path(text, home),
        None => file_path.to_path_buf(),
    };
    let path = if file_path.is_absolute() {
        file_path
    } else {
        let cwd = if cwd.is_absolute() {
            cwd.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(cwd)
        };
        cwd.join(file_path)
    };
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            // At the root, or a Windows drive root, this keeps the root.
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relative_cwd_resolves_against_process_directory() {
        assert_eq!(
            resolve_patch_path(Path::new("relative"), Path::new("../file")),
            std::env::current_dir().unwrap().join("file")
        );
    }
    #[test]
    fn relative_parent_is_resolved() {
        let (project, file) = if cfg!(windows) {
            (
                Path::new(r"C:\project\src"),
                PathBuf::from(r"C:\project\file"),
            )
        } else {
            (Path::new("/project/src"), PathBuf::from("/project/file"))
        };
        assert_eq!(resolve_patch_path(project, Path::new("../file")), file);
    }
    #[test]
    fn absolute_path_ignores_cwd() {
        let (project, elsewhere) = if cfg!(windows) {
            (
                Path::new(r"C:\project"),
                PathBuf::from(r"C:\elsewhere\file"),
            )
        } else {
            (Path::new("/project"), PathBuf::from("/elsewhere/file"))
        };
        assert_eq!(resolve_patch_path(project, &elsewhere), elsewhere);
    }
    #[test]
    fn tilde_names_the_home_directory_and_other_characters_stay() {
        let (project, home) = if cfg!(windows) {
            (Path::new(r"C:\project"), PathBuf::from(r"C:\Users\me"))
        } else {
            (Path::new("/project"), PathBuf::from("/home/me"))
        };
        for (input, expected) in [
            ("~/notes/x.md", home.join("notes").join("x.md")),
            ("~", home.clone()),
            ("~/../x", home.parent().unwrap().join("x")),
            ("~x", project.join("~x")),
            ("./~/x", project.join("~").join("x")),
            ("@x", project.join("@x")),
            ("a\u{3000}b", project.join("a\u{3000}b")),
        ] {
            assert_eq!(
                resolve_patch_path_with(project, Path::new(input), || Some(home.clone().into())),
                expected,
                "{input}"
            );
        }
    }
    #[cfg(windows)]
    #[test]
    fn windows_shell_spellings_name_native_paths() {
        for (input, expected) in [
            ("/c/work/x", PathBuf::from(r"C:\work\x")),
            ("/mnt/d/x", PathBuf::from(r"D:\x")),
            ("/tmp/x", std::env::temp_dir().join("x")),
        ] {
            assert_eq!(
                resolve_patch_path(Path::new(r"E:\project"), Path::new(input)),
                expected
            );
        }
    }
    #[cfg(windows)]
    #[test]
    fn windows_resolution_preserves_drive_prefix_and_clamps_parent_at_root() {
        assert_eq!(
            resolve_patch_path(Path::new(r"C:\project\src"), Path::new(r"..\..\file")),
            PathBuf::from(r"C:\file")
        );
    }
}
