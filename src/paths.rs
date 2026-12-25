use crate::{Error, Result};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

pub(crate) fn canonical(path: &Path, cwd: &Path) -> Result<PathBuf> {
    canonical_path(path, cwd, false)
}

pub(crate) fn source_identity(path: &Path, cwd: &Path) -> Result<PathBuf> {
    canonical_path(path, cwd, true)
}

fn canonical_path(path: &Path, cwd: &Path, source: bool) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            component => {
                resolved.push(component);
                match fs::canonicalize(&resolved) {
                    Ok(path) => resolved = path,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            || source
                                && matches!(
                                    e.kind(),
                                    std::io::ErrorKind::PermissionDenied
                                        | std::io::ErrorKind::NotADirectory
                                ) => {}
                    Err(source) => {
                        return Err(Error::Io {
                            path: resolved,
                            source,
                        });
                    }
                }
            }
        }
    }
    Ok(resolved)
}
