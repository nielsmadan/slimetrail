use crate::{Error, Result};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

pub(crate) struct ProbedPath {
    pub(crate) id: PathBuf,
    pub(crate) read: PathBuf,
    pub(crate) is_leaf_symlink: bool,
    pub(crate) exists_or_unreadable: bool,
}

pub(crate) fn normalized(path: &Path, base: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut output = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                output.pop();
            }
            Component::CurDir => {}
            component => output.push(component),
        }
    }
    output
}

pub(crate) fn canonical(path: &Path, cwd: &Path) -> Result<PathBuf> {
    canonical_path(path, cwd, false)
}

pub(crate) fn source_identity(path: &Path, cwd: &Path) -> Result<PathBuf> {
    canonical_path(path, cwd, true)
}

pub(crate) fn probe_path(path: &Path, cwd: &Path) -> Result<ProbedPath> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    let components: Vec<_> = absolute.components().collect();
    let last_normal = components
        .iter()
        .rposition(|c| !matches!(c, Component::CurDir))
        .filter(|&i| matches!(components[i], Component::Normal(_)));
    let mut resolved = PathBuf::new();
    let mut read = None;
    let mut is_leaf_symlink = false;
    let mut leaf_exists_or_unreadable = None;
    for (idx, component) in components.into_iter().enumerate() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            component => {
                resolved.push(component);
                if Some(idx) == last_normal {
                    let meta = fs::symlink_metadata(&resolved);
                    if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
                        // Preserve leaf symlinks for Slugline's symlink guards while resolving parents identically to POSIX.
                        read = Some(resolved.clone());
                        is_leaf_symlink = true;
                    }
                    leaf_exists_or_unreadable = Some(
                        !meta.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                    );
                }
                canonicalize_step(&mut resolved, true)?;
            }
        }
    }
    let read = read.unwrap_or_else(|| resolved.clone());
    let exists_or_unreadable = leaf_exists_or_unreadable.unwrap_or_else(|| {
        !fs::symlink_metadata(&read)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    });
    Ok(ProbedPath {
        id: resolved,
        read,
        is_leaf_symlink,
        exists_or_unreadable,
    })
}

fn canonicalize_step(resolved: &mut PathBuf, source: bool) -> Result<()> {
    match fs::canonicalize(&*resolved) {
        Ok(path) => *resolved = path,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || source
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotADirectory
                    ) => {}
        Err(source) => {
            return Err(Error::Io {
                path: resolved.clone(),
                source,
            });
        }
    }
    Ok(())
}

fn canonical_path(path: &Path, cwd: &Path, source: bool) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    if let Ok(resolved) = fs::canonicalize(&absolute) {
        return Ok(resolved);
    }
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            component => {
                resolved.push(component);
                canonicalize_step(&mut resolved, source)?;
            }
        }
    }
    Ok(resolved)
}
