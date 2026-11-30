//! Workspace boundary enforcement.
//!
//! Every filesystem tool routes user-supplied paths through this module. The
//! invariant is simple and absolute: a path handed to the filesystem must live
//! inside the configured workspace root, or it must be explicitly permitted by
//! configuration *and* approved by the user.
//!
//! Symlink escapes are handled by canonicalizing the deepest existing ancestor.
//! A path that does not exist yet cannot be canonicalized directly, so its
//! nearest existing parent is resolved first and the remaining components are
//! re-applied; this catches `workspace/link-to-/etc/passwd`.

use std::path::{Component, Path, PathBuf};

use crate::{config::PermissionConfig, error::ToolError};

/// A resolved, validated filesystem path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPath {
    /// Absolute path with symlinks in existing ancestors resolved.
    pub absolute: PathBuf,
    /// The path as expressed by the caller, relative to the workspace when possible.
    pub relative: PathBuf,
    /// Whether the path lies inside the workspace root.
    pub inside_workspace: bool,
    /// Whether the target already exists.
    pub exists: bool,
    /// Whether the target is a directory.
    pub is_dir: bool,
}

/// Resolve a tool-supplied path against the workspace root.
///
/// Returns [`ToolError::PathEscape`] when the path resolves outside the
/// workspace and `write_outside_workspace` is disabled.
pub fn resolve(
    workspace: &Path,
    input: &str,
    permissions: &PermissionConfig,
) -> Result<ResolvedPath, ToolError> {
    if input.trim().is_empty() {
        return Err(ToolError::InvalidArguments {
            tool: "path".into(),
            message: "path must not be empty".into(),
        });
    }

    let candidate = Path::new(input);
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    };
    let absolute = normalize(&absolute)?;

    let resolved = canonicalize_existing_prefix(&absolute);

    let inside_workspace = resolved.starts_with(workspace);
    if !inside_workspace {
        // Only paths that remain *inside* the workspace after normalization are
        // allowed without opt-in, regardless of how they were spelled.
        let normalized_workspace = normalize(workspace)?;
        if !resolved.starts_with(&normalized_workspace) || !permissions.write_outside_workspace {
            return Err(ToolError::PathEscape {
                root: workspace.to_path_buf(),
                path: resolved,
            });
        }
    }

    let metadata = std::fs::metadata(&resolved).ok();
    let relative = resolved
        .strip_prefix(workspace)
        .unwrap_or(&resolved)
        .to_path_buf();

    Ok(ResolvedPath {
        exists: metadata.is_some(),
        is_dir: metadata.map(|meta| meta.is_dir()).unwrap_or(false),
        absolute: resolved,
        relative,
        inside_workspace,
    })
}

/// Whether a relative path is blocked by the configured deny list.
///
/// Uses a small glob matcher supporting `*`, `**` and `?`, which is enough for
/// credential and object-store exclusions without pulling in a glob library.
pub fn is_denied(relative: &Path, permissions: &PermissionConfig) -> Option<String> {
    let text = relative.to_string_lossy().replace('\\', "/");
    let file_name = relative
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    for pattern in &permissions.deny_paths {
        if glob_match(pattern, &text) || glob_match(pattern, &file_name) {
            return Some(pattern.clone());
        }
    }
    None
}

/// Lexically normalize a path: resolve `.` and `..` without touching the disk.
///
/// Leading `..` components that escape the root are preserved rather than
/// dropped, so callers can still detect the escape.
pub fn normalize(path: &Path) -> Result<PathBuf, ToolError> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ToolError::InvalidArguments {
            tool: "path".into(),
            message: "path resolves to nothing".into(),
        });
    }
    Ok(out)
}

/// Canonicalize the longest existing prefix of `path`, preserving the rest.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    let mut suffix: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;
    loop {
        let Some(parent) = current.parent() else {
            return path.to_path_buf();
        };
        let Some(name) = current.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name);
        if let Ok(canonical) = parent.canonicalize() {
            let mut result = canonical;
            for part in suffix.iter().rev() {
                result.push(part);
            }
            return result;
        }
        current = parent;
    }
}

/// Minimal glob matcher supporting `*`, `**` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    glob_match_bytes(pattern.as_bytes(), text.as_bytes())
}

fn glob_match_bytes(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some(b'*') => {
            // `**` matches across separators; `*` stops at them.
            let double = pattern.get(1) == Some(&b'*');
            let rest = if double { &pattern[2..] } else { &pattern[1..] };
            if double {
                // Skip an optional following '/' so `**/x` also matches `x`.
                let rest = if rest.first() == Some(&b'/') {
                    &rest[1..]
                } else {
                    rest
                };
                for index in 0..=text.len() {
                    if glob_match_bytes(rest, &text[index..]) {
                        return true;
                    }
                }
                false
            } else {
                for index in 0..=text.len() {
                    if glob_match_bytes(rest, &text[index..]) {
                        return true;
                    }
                    if text.get(index) == Some(&b'/') {
                        break;
                    }
                }
                false
            }
        }
        Some(b'?') => match text.first() {
            Some(&byte) if byte != b'/' => glob_match_bytes(&pattern[1..], &text[1..]),
            _ => false,
        },
        Some(&expected) => match text.first() {
            Some(&actual) if actual == expected => glob_match_bytes(&pattern[1..], &text[1..]),
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn permissions() -> PermissionConfig {
        PermissionConfig::default()
    }

    #[test]
    fn relative_paths_resolve_inside_workspace() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().canonicalize().expect("canonical");

        let resolved = resolve(&root, "src/main.rs", &permissions()).expect("resolve");
        assert!(resolved.inside_workspace);
        assert_eq!(resolved.relative, PathBuf::from("src/main.rs"));
        assert!(!resolved.exists);
    }

    #[test]
    fn parent_traversal_is_rejected() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().canonicalize().expect("canonical");

        let error = resolve(&root, "../../etc/passwd", &permissions()).expect_err("must reject");
        assert!(matches!(error, ToolError::PathEscape { .. }));
    }

    #[test]
    fn absolute_paths_outside_workspace_are_rejected() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().canonicalize().expect("canonical");

        let error = resolve(&root, "/etc/passwd", &permissions()).expect_err("must reject");
        assert!(matches!(error, ToolError::PathEscape { .. }));
    }

    #[test]
    fn absolute_paths_inside_workspace_are_allowed() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().canonicalize().expect("canonical");
        let file = root.join("notes.md");

        let resolved = resolve(&root, &file.to_string_lossy(), &permissions()).expect("resolve");
        assert!(resolved.inside_workspace);
        assert_eq!(resolved.relative, PathBuf::from("notes.md"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_detected() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().canonicalize().expect("canonical");
        std::os::unix::fs::symlink("/etc", root.join("escape")).expect("symlink");

        let error = resolve(&root, "escape/passwd", &permissions()).expect_err("must reject");
        assert!(matches!(error, ToolError::PathEscape { .. }));
    }

    #[test]
    fn deny_list_matches_globs() {
        let permissions = permissions();
        assert!(is_denied(Path::new(".env"), &permissions).is_some());
        assert!(is_denied(Path::new(".git/objects/ab/cdef"), &permissions).is_some());
        assert!(is_denied(Path::new("src/main.rs"), &permissions).is_none());
    }

    #[test]
    fn glob_semantics() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "main.rs"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
        assert!(glob_match(".git/objects/**", ".git/objects/ab/cd"));
    }

    #[test]
    fn normalize_collapses_dots() {
        assert_eq!(
            normalize(Path::new("/a/b/../c/./d")).expect("normalize"),
            PathBuf::from("/a/c/d")
        );
    }

    #[test]
    fn directory_detection() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path().canonicalize().expect("canonical");
        fs::create_dir_all(root.join("src")).expect("mkdir");

        let resolved = resolve(&root, "src", &permissions()).expect("resolve");
        assert!(resolved.exists);
        assert!(resolved.is_dir);
    }
}
