use std::collections::{HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use crate::{profiles, state::SharedState};

pub(super) static MODEL_CLEANUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) async fn prune(state: &SharedState, only: Option<PathBuf>) -> io::Result<Vec<String>> {
    let cleanup = MODEL_CLEANUP.lock().await;
    let paths = {
        let state = state.0.lock().await;
        state
            .profiles
            .all()
            .map(|p| p.artifact_path.clone())
            .chain(
                state
                    .installing_profiles
                    .values()
                    .filter_map(|i| i.model_id.as_deref())
                    .map(profiles::model_dir),
            )
            .collect::<Vec<_>>()
    };
    tokio::task::spawn_blocking(move || {
        let _cleanup = cleanup;
        prune_unused(paths, only.as_deref())
    })
    .await
    .map_err(io::Error::other)?
}

fn prune_unused(paths: Vec<PathBuf>, only: Option<&Path>) -> io::Result<Vec<String>> {
    let root = profiles::data_dir().join("models");
    if only.is_some_and(|path| !path.starts_with(&root) || path == root) {
        return Ok(Vec::new());
    }
    let metadata = match root.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    if !metadata.is_dir() {
        return Ok(Vec::new());
    }
    let mut protected = model_references(paths)?;
    let system = resolve_links(&profiles::system_data_dir().join("models"), &mut protected)?;
    protected.artifacts.insert(system);
    let mut removed = Vec::new();
    if let Some(path) = only {
        let canonical_root = root.canonicalize()?;
        let dependencies = model_references(vec![path.to_owned()])?;
        for artifact in dependencies.artifacts {
            let Ok(relative) = artifact.strip_prefix(&canonical_root) else {
                continue;
            };
            if relative.as_os_str().is_empty() {
                continue;
            }
            let target = root.join(relative);
            prune_directories(&root, &root, Some(&target), &protected, &mut removed)?;
        }
    } else {
        prune_directories(&root, &root, None, &protected, &mut removed)?;
    }
    Ok(removed)
}

fn model_references(paths: Vec<PathBuf>) -> io::Result<ModelReferences> {
    let mut protected = ModelReferences::default();
    let mut visited = HashSet::new();
    for path in paths {
        let directory = resolve_links(&path, &mut protected)?;
        protected.artifacts.insert(directory.clone());
        let mut pending = vec![directory];
        while let Some(dir) = pending.pop() {
            if !visited.insert(dir.clone()) {
                continue;
            }
            let entries = match dir.read_dir() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            for entry in entries {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_symlink() {
                    let target = resolve_links(&entry.path(), &mut protected)?;
                    if target.is_dir() {
                        pending.push(target.clone());
                    }
                    protected.artifacts.insert(target);
                }
            }
        }
    }
    Ok(protected)
}

#[derive(Default)]
struct ModelReferences {
    artifacts: HashSet<PathBuf>,
    traversed: HashSet<PathBuf>,
}

fn resolve_links(path: &Path, protected: &mut ModelReferences) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    let mut remaining: VecDeque<_> = std::path::absolute(path)?
        .iter()
        .map(|p| p.to_owned())
        .collect();
    let mut links = 0;
    while let Some(part) = remaining.pop_front() {
        if part == ".." {
            protected.traversed.insert(resolved.clone());
            resolved.pop();
            continue;
        }
        resolved.push(part);
        match resolved.read_link() {
            Ok(target) => {
                links += 1;
                if links > 40 {
                    return Err(io::Error::other(format!(
                        "too many symbolic links in {}",
                        path.display()
                    )));
                }
                protected.traversed.insert(resolved.clone());
                resolved.pop();
                for part in target.iter().rev() {
                    remaining.push_front(part.to_owned());
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(resolved)
}

fn prune_directories(
    root: &Path,
    parent: &Path,
    only: Option<&Path>,
    protected: &ModelReferences,
    removed: &mut Vec<String>,
) -> io::Result<()> {
    for entry in parent.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        if only.is_some_and(|target| !target.starts_with(&path) && !path.starts_with(target))
            || entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".aileron-")
        {
            continue;
        }
        let kind = entry.file_type()?;
        if !(kind.is_dir() || (parent != root && kind.is_file())) {
            continue;
        }
        let resolved = path.canonicalize()?;
        if protected.artifacts.iter().any(|p| resolved.starts_with(p)) {
            continue;
        }
        if only.is_some_and(|target| !path.starts_with(target))
            || protected
                .artifacts
                .iter()
                .chain(&protected.traversed)
                .any(|p| p.starts_with(&resolved))
        {
            if kind.is_dir() {
                prune_directories(root, &path, only, protected, removed)?;
            }
            continue;
        }
        if kind.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
        removed.push(
            path.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
    }
    Ok(())
}
