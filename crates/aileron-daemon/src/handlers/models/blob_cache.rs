use super::{OciManifest, RuntimeRootfsMetadata, blob_path};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

// Serialize publication of blob names and their installed-image references with pruning.
// Active transfers hold hard links in their private OCI layout, including during rendering.
pub(super) fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn seed(store: &Path, layout: &Path, manifest: Option<&OciManifest>) -> Result<()> {
    fs::create_dir_all(layout.join("blobs/sha256"))?;
    let cache = store.join("cache");
    let mut digests = HashSet::new();
    if let Some(manifest) = manifest {
        for descriptor in std::iter::once(&manifest.config).chain(&manifest.layers) {
            digests.insert(descriptor.digest.clone());
        }
    } else if cache.join("blobs/sha256").is_dir() {
        // If only Skopeo can select the platform, offer it all verified candidates.
        for entry in fs::read_dir(cache.join("blobs/sha256"))? {
            digests.insert(format!("sha256:{}", entry?.file_name().to_string_lossy()));
        }
    }
    for digest in digests {
        let source = blob_path(&cache, &digest)?;
        let target = blob_path(layout, &digest)?;
        match fs::hard_link(source, &target) {
            Ok(()) => {}
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::AlreadyExists) => {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        // Skopeo trusts an existing destination blob. Verify it before offering it for reuse.
        let mut file = BufReader::with_capacity(1024 * 1024, fs::File::open(&target)?);
        let mut hash = Sha256::new();
        loop {
            let bytes = file.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            hash.update(bytes);
            let n = bytes.len();
            file.consume(n);
        }
        if format!("sha256:{}", super::hex_digest(&hash.finalize())) != digest {
            fs::remove_file(target)?;
        }
    }
    Ok(())
}

pub(super) fn retain(store: &Path, layout: &Path, manifest: &OciManifest) -> Result<()> {
    let cache = store.join("cache");
    fs::create_dir_all(cache.join("blobs/sha256"))?;
    for descriptor in std::iter::once(&manifest.config).chain(&manifest.layers) {
        let source = blob_path(layout, &descriptor.digest)?;
        let target = blob_path(&cache, &descriptor.digest)?;
        if let Ok(current) = target.metadata() {
            if current.ino() == source.metadata()?.ino() {
                continue;
            }
            // The copy fetched a fresh blob (e.g. a corrupt cached copy failed verification).
            fs::remove_file(&target)?;
        }
        fs::hard_link(source, target)?;
    }
    Ok(())
}

pub(super) fn prune(store: &Path) -> Result<()> {
    let _guard = lock();
    prune_locked(store)
}

pub(super) fn prune_locked(store: &Path) -> Result<()> {
    let cache = store.join("cache/blobs/sha256");
    if !cache.is_dir() {
        return Ok(());
    }
    let mut live = HashSet::new();
    for entry in fs::read_dir(store.join("metadata"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some(key) = path.file_stem()
            && store.join("rootfs").join(key).is_dir()
        {
            let record: RuntimeRootfsMetadata = serde_json::from_reader(fs::File::open(path)?)?;
            live.extend(record.cached_blobs);
        }
    }
    for entry in fs::read_dir(cache)? {
        let entry = entry?;
        if !live.contains(&format!("sha256:{}", entry.file_name().to_string_lossy())) {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
