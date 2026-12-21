use std::collections::{HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use crate::{profiles, state::SharedState};

pub(super) static MODEL_CLEANUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) async fn prune(state: &SharedState, only: Option<PathBuf>) -> io::Result<Vec<String>> {
    let cleanup = MODEL_CLEANUP.lock().await;
    let paths = {
        let state = state.0.lock().await;
        profiles::sync_profile_directories()?;
        state
            .profiles
            .all()
            .map(|p| p.artifact_path.clone())
            .chain(
                state
                    .installing_profiles
                    .values()
                    .flat_map(|i| i.artifact_paths.iter().cloned()),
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
    let protected = protected_models(paths)?;
    let mut removed = Vec::new();
    let mut remove = |path: &Path| {
        if path.symlink_metadata()?.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        removed.push(
            path.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
        Ok(())
    };
    if let Some(path) = only {
        for target in removal_targets(&root, vec![path.to_owned()])? {
            visit_unused(&root, &root, Some(&target), &protected, None, &mut remove)?;
        }
    } else {
        visit_unused(&root, &root, None, &protected, None, &mut remove)?;
    }
    Ok(removed)
}

fn protected_models(paths: Vec<PathBuf>) -> io::Result<ModelReferences> {
    let mut protected = model_references(paths)?;
    let system = resolve_links(
        &profiles::system_data_dir().join("models"),
        &mut protected.traversed,
    )?;
    protected.artifacts.insert(system);
    Ok(protected)
}

fn removal_targets(root: &Path, paths: Vec<PathBuf>) -> io::Result<Vec<PathBuf>> {
    let canonical_root = root.canonicalize()?;
    let dependencies = model_references(paths)?;
    Ok(dependencies
        .artifacts
        .iter()
        .filter_map(|artifact| {
            let relative = artifact.strip_prefix(&canonical_root).ok()?;
            (!relative.as_os_str().is_empty()).then(|| root.join(relative))
        })
        .collect())
}

pub(super) fn estimate(kept: Vec<PathBuf>, selected: Vec<PathBuf>) -> io::Result<i64> {
    estimate_in(&profiles::data_dir().join("models"), kept, selected)
}

fn estimate_in(root: &Path, kept: Vec<PathBuf>, mut selected: Vec<PathBuf>) -> io::Result<i64> {
    selected.retain(|p| p.starts_with(root) && p != root);
    if selected.is_empty() || !root.try_exists()? || !root.symlink_metadata()?.is_dir() {
        return Ok(0);
    }
    let protected = protected_models(kept)?;
    let mut paths = HashSet::new();
    for target in removal_targets(root, selected)? {
        visit_unused(root, root, Some(&target), &protected, None, &mut |path| {
            paths.insert(path.to_owned());
            Ok(())
        })?;
    }
    Ok(paths
        .iter()
        .filter(|p| !p.ancestors().skip(1).any(|a| paths.contains(a)))
        .map(|p| super::stored_size_bytes(p))
        .fold(0, i64::saturating_add))
}

fn model_references(paths: Vec<PathBuf>) -> io::Result<ModelReferences> {
    let mut protected = ModelReferences::default();
    let mut visited = HashSet::new();
    for path in paths {
        let directory = resolve_links(&path, &mut protected.traversed)?;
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
                    let target = resolve_links(&entry.path(), &mut protected.traversed)?;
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

pub(super) fn resolve_links(path: &Path, traversed: &mut HashSet<PathBuf>) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    let mut remaining: VecDeque<_> = std::path::absolute(path)?
        .iter()
        .map(|p| p.to_owned())
        .collect();
    let mut links = 0;
    while let Some(part) = remaining.pop_front() {
        if part == ".." {
            traversed.insert(resolved.clone());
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
                traversed.insert(resolved.clone());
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

fn legacy_partial_directories(directory: &Path) -> io::Result<HashSet<PathBuf>> {
    let mut ancestors = HashSet::new();
    let mut pending = vec![directory.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in dir.read_dir()? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file()
                && let Some(keys) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix(".aileron-")?.strip_suffix(".part"))
                && let Some((target, rest)) = keys.split_once('-')
                && let Some((filename, digest)) = rest.split_once('-')
                && [target, filename, digest]
                    .iter()
                    .all(|key| crate::manifests::validate_sha256(key).is_ok())
            {
                for ancestor in dir.ancestors() {
                    if !ancestors.insert(ancestor.to_owned()) || ancestor == directory {
                        break;
                    }
                }
            }
        }
    }
    Ok(ancestors)
}

fn visit_unused(
    root: &Path,
    parent: &Path,
    only: Option<&Path>,
    protected: &ModelReferences,
    partial_directories: Option<&HashSet<PathBuf>>,
    visit: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    for entry in parent.read_dir()? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let managed_weights = parent == root
            && name
                .to_str()
                .and_then(|s| s.strip_prefix(".aileron-weights-"))
                .is_some_and(|s| {
                    let (digest, repair) =
                        s.split_once('.').map_or((s, None), |(d, r)| (d, Some(r)));
                    crate::manifests::validate_sha256(digest).is_ok()
                        && repair.is_none_or(|r| r.parse::<u64>().is_ok())
                });
        if only.is_some_and(|target| !target.starts_with(&path) && !path.starts_with(target))
            || (name.as_encoded_bytes().starts_with(b".aileron-") && !managed_weights)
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
                visit_unused(root, &path, only, protected, partial_directories, visit)?;
            }
            continue;
        }
        if kind.is_dir() {
            let discovered;
            let partial_directories = match partial_directories {
                Some(known) => known,
                None => {
                    discovered = legacy_partial_directories(&path)?;
                    &discovered
                }
            };
            if partial_directories.contains(&path) {
                visit_unused(
                    root,
                    &path,
                    only,
                    protected,
                    Some(partial_directories),
                    visit,
                )?;
                continue;
            }
        }
        visit(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_counts_shared_weights_only_after_the_last_reference() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let a = root.join("a");
        let b = root.join("b");
        let weights = root.join("weights");
        std::fs::create_dir(&weights).unwrap();
        std::fs::write(weights.join("model"), [0; 100]).unwrap();
        for path in [&a, &b] {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("config"), [0; 10]).unwrap();
            std::os::unix::fs::symlink(&weights, path.join("shared")).unwrap();
        }
        assert_eq!(
            estimate_in(root, vec![b.clone()], vec![a.clone()]).unwrap(),
            10
        );
        assert_eq!(estimate_in(root, vec![], vec![a, b]).unwrap(), 120);
        assert!(weights.join("model").exists());
    }

    #[test]
    fn nested_partials_preserve_ancestors_and_report_only_removed_roots() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let digest = "a".repeat(64);
        let partial = format!(".aileron-{digest}-{digest}-{digest}.part");
        for keep in ["a/b/c", "a/b/d", "a/e/.aileron-hidden"] {
            let directory = root.join(keep);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(&partial), []).unwrap();
        }
        for orphan in ["a/b/c/orphan", "a/b/unneeded", "a/useless"] {
            std::fs::create_dir_all(root.join(orphan).join("nested")).unwrap();
        }
        let mut removed = Vec::new();
        visit_unused(
            root,
            root,
            None,
            &ModelReferences::default(),
            None,
            &mut |path| {
                std::fs::remove_dir_all(path)?;
                removed.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
                Ok(())
            },
        )
        .unwrap();
        removed.sort();
        assert_eq!(removed, ["a/b/c/orphan", "a/b/unneeded", "a/useless"]);
        for keep in ["a/b/c", "a/b/d", "a/e/.aileron-hidden"] {
            assert!(root.join(keep).join(&partial).is_file());
        }
    }
}
