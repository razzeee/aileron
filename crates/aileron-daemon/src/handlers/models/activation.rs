use super::runtime_cleanup::remove_runtime_tree;
use anyhow::{Context, Result};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

// The atomic replacement of the external metadata file is the commit point.
// Its inode changes even when reinstalling the same digest.
#[derive(Serialize, Deserialize)]
struct Activation {
    new_rootfs_inode: u64,
    old_metadata_inode: Option<u64>,
    had_rootfs: bool,
}

fn inode(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(stat) => Ok(Some(stat.ino())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn exchange(first: &Path, second: &Path) -> Result<()> {
    renameat_with(CWD, first, CWD, second, RenameFlags::EXCHANGE)?;
    Ok(())
}

impl Activation {
    fn backup_path(&self, store: &Path) -> PathBuf {
        store
            .join("tmp")
            .join(format!("old-rootfs-{}", self.new_rootfs_inode))
    }

    fn finish(&self, store: &Path, key: &str, committed: bool) -> Result<()> {
        let live = store.join("rootfs").join(key);
        let backup = self.backup_path(store);
        if !committed && inode(&live)? == Some(self.new_rootfs_inode) {
            if self.had_rootfs {
                exchange(&backup, &live).with_context(|| {
                    format!(
                        "runtime rollback failed; previous image retained at {}",
                        backup.display()
                    )
                })?;
            } else {
                remove_runtime_tree(&live)?;
            }
        }
        remove_runtime_tree(&backup)
            .with_context(|| format!("failed to clean runtime image at {}", backup.display()))?;
        fs::remove_file(store.join("activations").join(key))?;
        Ok(())
    }
}

pub(super) fn recover(store: &Path, key: &str) -> Result<()> {
    let journal = store.join("activations").join(key);
    if !journal.try_exists()? {
        return Ok(());
    }
    let activation: Activation = serde_json::from_reader(fs::File::open(journal)?)?;
    let metadata = store.join("metadata").join(format!("{key}.json"));
    activation.finish(
        store,
        key,
        inode(&metadata)? != activation.old_metadata_inode,
    )
}

pub(super) fn pull_lock(store: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(store.join("pull.lock"))?)
}

pub(crate) fn recover_runtime_activations(store: &Path) -> Result<()> {
    let staging = store.join("tmp");
    if !staging.try_exists()? {
        return Ok(());
    }
    let lock = pull_lock(store)?;
    lock.lock()?;
    let dir = store.join("activations");
    if dir.try_exists()? {
        for entry in fs::read_dir(dir)? {
            let key = entry?.file_name();
            if let Some(key) = key.to_str() {
                recover(store, key)?;
            }
        }
    }
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name
            .strip_prefix("oci-layout-")
            .or_else(|| name.strip_prefix("rootfs-"))
            .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
        {
            let path = entry.path();
            if name.starts_with("oci-layout-") && path.join("copy.lock").try_exists()? {
                let lease = fs::File::open(path.join("copy.lock"))?;
                match lease.try_lock() {
                    Ok(()) => {}
                    Err(fs::TryLockError::WouldBlock) => {
                        // This UUID belongs to an orphaned copy; no new pull reuses it.
                        std::thread::Builder::new().spawn(move || {
                            if let Err(error) = lease.lock().and_then(|()| remove_runtime_tree(&path)) {
                                tracing::warn!(%error, path = %path.display(), "could not clean abandoned OCI layout");
                            }
                        })?;
                        continue;
                    }
                    Err(fs::TryLockError::Error(error)) => return Err(error.into()),
                }
            }
            remove_runtime_tree(&path)?;
        }
    }
    if let Err(error) = super::blob_cache::prune(store) {
        tracing::warn!(%error, "could not prune runtime blob cache after recovery");
    }
    Ok(())
}

pub(super) fn replace_runtime_rootfs(
    store: &Path,
    key: &str,
    staged: &Path,
    write_metadata: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let dir = store.join("activations");
    fs::create_dir_all(&dir)?;
    recover(store, key)?;
    let live = store.join("rootfs").join(key);
    let metadata = store.join("metadata").join(format!("{key}.json"));
    let activation = Activation {
        new_rootfs_inode: fs::metadata(staged)?.ino(),
        old_metadata_inode: inode(&metadata)?,
        had_rootfs: live.try_exists()?,
    };
    // Stage the record outside activations: every entry in that directory is complete.
    let mut journal = tempfile::NamedTempFile::new_in(store.join("tmp"))?;
    serde_json::to_writer(&mut journal, &activation)?;
    journal.persist(dir.join(key))?;
    let backup = activation.backup_path(store);
    let result = (|| {
        if activation.had_rootfs {
            fs::rename(staged, &backup)?;
            exchange(&backup, &live)?;
        } else {
            fs::rename(staged, &live)?;
        }
        write_metadata()
    })();
    match result {
        Ok(()) => activation.finish(store, key, true).map_err(|error| {
            error.context(format!(
                "runtime installed, but failed to clean {}",
                backup.display()
            ))
        }),
        Err(error) => match activation.finish(store, key, false) {
            Ok(()) => Err(error),
            Err(rollback) => Err(error.context(format!("{rollback:#}"))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_recovers_interrupted_activation() {
        const STORE: &str = "AILERON_TEST_INTERRUPTED_ACTIVATION";
        if let Some(store) = std::env::var_os(STORE) {
            let store = Path::new(&store);
            let staged = store.join("tmp/new");
            replace_runtime_rootfs(store, "engine", &staged, || {
                if store.join("commit").exists() {
                    fs::rename(store.join("next.json"), store.join("metadata/engine.json"))?;
                }
                std::process::exit(23);
            })
            .unwrap();
            unreachable!();
        }
        for commit in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let store = temp.path();
            for dir in ["rootfs/engine", "tmp/new", "metadata"] {
                fs::create_dir_all(store.join(dir)).unwrap();
            }
            fs::write(store.join("rootfs/engine/version"), "old").unwrap();
            fs::write(store.join("tmp/new/version"), "new").unwrap();
            fs::write(store.join("metadata/engine.json"), "old").unwrap();
            fs::write(store.join("next.json"), "new").unwrap();
            let layout = store.join(format!(
                "tmp/oci-layout-{}/blobs/sha256",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&layout).unwrap();
            let blob = store.join("downloaded-blob");
            fs::write(&blob, "compressed layer").unwrap();
            fs::hard_link(&blob, layout.join("digest")).unwrap();
            if commit {
                fs::write(store.join("commit"), "").unwrap();
            }
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "handlers::models::activation::tests::restart_recovers_interrupted_activation",
                ])
                .env(STORE, store)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(23));
            recover_runtime_activations(store).unwrap();
            assert_eq!(fs::metadata(blob).unwrap().nlink(), 1);
            let expected = if commit { "new" } else { "old" };
            assert_eq!(
                fs::read_to_string(store.join("rootfs/engine/version")).unwrap(),
                expected
            );
            assert_eq!(
                fs::read_to_string(store.join("metadata/engine.json")).unwrap(),
                expected
            );
            for dir in ["tmp", "activations"] {
                assert_eq!(fs::read_dir(store.join(dir)).unwrap().count(), 0);
            }
        }
    }
}
