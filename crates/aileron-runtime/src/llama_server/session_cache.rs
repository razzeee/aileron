use std::{io::Read, path::Path};

use nix::sys::statfs::{TMPFS_MAGIC, statfs};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};

use super::transport::Transport;

pub(super) fn snapshot_directory() -> Option<TempDir> {
    let path = Path::new("/tmp/aileron-slot-cache");
    let fs = statfs(path).ok()?;
    let capacity = fs.blocks().checked_mul(fs.block_size().try_into().ok()?)?;
    if fs.filesystem_type() != TMPFS_MAGIC || !(1..=64 * 1024 * 1024).contains(&capacity) {
        return None;
    }
    tempfile::Builder::new()
        .prefix("sessions-")
        .tempdir_in(path)
        .ok()
}

struct Snapshot {
    session: String,
    file: NamedTempFile,
    bytes: u64,
    digest: [u8; 32],
}

impl Snapshot {
    fn digest(file: &NamedTempFile, bytes: u64) -> Option<[u8; 32]> {
        let mut input = file.reopen().ok()?;
        if input.metadata().ok()?.len() != bytes {
            return None;
        }
        let mut hash = Sha256::new();
        let mut buffer = [0; 8192];
        loop {
            let count = input.read(&mut buffer).ok()?;
            if count == 0 {
                return Some(hash.finalize().into());
            }
            hash.update(&buffer[..count]);
        }
    }

    fn filename(file: &NamedTempFile) -> Option<&str> {
        file.path().file_name()?.to_str()
    }

    fn save(directory: &Path, session: String, transport: &Transport) -> Option<Self> {
        let file = tempfile::Builder::new()
            .prefix("slot-")
            .tempfile_in(directory)
            .ok()?;
        let filename = Self::filename(&file)?;
        let reply = transport
            .post_json("/slots/0?action=save", &json!({ "filename": filename }))
            .ok()?;
        let bytes = reply["n_written"].as_u64()?;
        if bytes == 0 {
            return None;
        }
        let digest = Self::digest(&file, bytes)?;
        Some(Self {
            session,
            file,
            bytes,
            digest,
        })
    }

    fn restore(&self, transport: &Transport) -> bool {
        if Self::digest(&self.file, self.bytes) != Some(self.digest) {
            return false;
        }
        let Some(filename) = Self::filename(&self.file) else {
            return false;
        };
        transport
            .post_json("/slots/0?action=restore", &json!({ "filename": filename }))
            .is_ok_and(|reply| reply["n_read"].as_u64() == Some(self.bytes))
    }
}

#[derive(Default)]
pub(super) struct SessionCache {
    pub live: Option<String>,
    parked: Option<Snapshot>,
}

impl SessionCache {
    pub fn prepare(
        &mut self,
        incoming: Option<&str>,
        directory: Option<&TempDir>,
        transport: &Transport,
    ) -> bool {
        let live = self.live.take();
        let Some(incoming) = incoming else {
            self.parked = None;
            return false;
        };
        if live.as_deref() == Some(incoming) {
            return true;
        }

        if self.parked.as_ref().is_some_and(|s| s.session != incoming) {
            self.parked = None;
        }
        let returning = self.parked.take();
        if let (Some(directory), Some(live)) = (directory, live) {
            self.parked = Snapshot::save(directory.path(), live, transport);
        }
        returning.is_some_and(|s| s.restore(transport))
    }
}
