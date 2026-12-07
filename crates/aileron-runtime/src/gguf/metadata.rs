use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

struct MetadataReader {
    input: BufReader<File>,
    length: u64,
    position: u64,
    big_endian: bool,
}

impl MetadataReader {
    fn read_exact(&mut self, bytes: &mut [u8]) -> Result<()> {
        self.input.read_exact(bytes)?;
        self.position += bytes.len() as u64;
        Ok(())
    }

    fn skip_bytes(&mut self, length: u64) -> Result<()> {
        let position = self
            .position
            .checked_add(length)
            .ok_or_else(|| anyhow::anyhow!("invalid GGUF offset"))?;
        ensure!(position <= self.length, "GGUF metadata exceeds file length");
        self.input.seek_relative(i64::try_from(length)?)?;
        self.position = position;
        Ok(())
    }
}

fn read_u32(file: &mut MetadataReader) -> Result<u32> {
    let mut bytes = [0; 4];
    file.read_exact(&mut bytes)?;
    Ok(if file.big_endian {
        u32::from_be_bytes(bytes)
    } else {
        u32::from_le_bytes(bytes)
    })
}
fn read_u64(file: &mut MetadataReader) -> Result<u64> {
    let mut bytes = [0; 8];
    file.read_exact(&mut bytes)?;
    Ok(if file.big_endian {
        u64::from_be_bytes(bytes)
    } else {
        u64::from_le_bytes(bytes)
    })
}
fn string(file: &mut MetadataReader) -> Result<String> {
    let length = read_u64(file)?;
    ensure!(length <= 1024 * 1024, "GGUF string exceeds metadata limit");
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}
fn scalar_size(kind: u32) -> Option<u64> {
    match kind {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

fn skip(file: &mut MetadataReader, kind: u32, depth: usize) -> Result<()> {
    ensure!(depth < 8, "GGUF metadata nesting exceeds limit");
    let length = match kind {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4..=6 => 4,
        10..=12 => 8,
        8 => read_u64(file)?,
        9 => {
            let kind = read_u32(file)?;
            let count = read_u64(file)?;
            if let Some(size) = scalar_size(kind) {
                return file.skip_bytes(
                    count
                        .checked_mul(size)
                        .ok_or_else(|| anyhow::anyhow!("invalid GGUF array size"))?,
                );
            }
            for _ in 0..count {
                skip(file, kind, depth + 1)?;
            }
            return Ok(());
        }
        _ => anyhow::bail!("unknown GGUF metadata type"),
    };
    file.skip_bytes(length)
}

fn read_metadata(
    path: &Path,
    mut field: impl FnMut(&mut MetadataReader, &str, u32) -> Result<bool>,
) -> Result<bool> {
    let input = File::open(path)?;
    let mut file = MetadataReader {
        length: input.metadata()?.len(),
        input: BufReader::with_capacity(128 * 1024, input),
        position: 0,
        big_endian: false,
    };
    let mut magic = [0; 4];
    if file.length < 4 {
        return Ok(false);
    }
    file.read_exact(&mut magic)?;
    if &magic != b"GGUF" {
        return Ok(false);
    }
    let version = read_u32(&mut file)?;
    file.big_endian = version == 3u32.swap_bytes();
    ensure!(
        file.big_endian || matches!(version, 2 | 3),
        "unsupported GGUF version"
    );
    let _tensors = read_u64(&mut file)?;
    let count = read_u64(&mut file)?;
    ensure!(count <= 1_000_000, "GGUF metadata count exceeds limit");
    for _ in 0..count {
        let key = string(&mut file)?;
        let kind = read_u32(&mut file)?;
        if field(&mut file, &key, kind)? {
            break;
        }
    }
    Ok(true)
}

pub fn validate_shard(path: &Path, name: &str) -> Result<()> {
    let expected = super::ShardName::parse(name);
    let mut part = None;
    let mut total = None;
    let gguf = read_metadata(path, |file, key, kind| {
        if matches!(key, "split.no" | "split.count") {
            ensure!(kind == 2, "invalid GGUF {key} type");
            let mut value = [0; 2];
            file.read_exact(&mut value)?;
            let value = if file.big_endian {
                u16::from_be_bytes(value)
            } else {
                u16::from_le_bytes(value)
            };
            if key == "split.no" {
                ensure!(
                    part.replace(usize::from(value)).is_none(),
                    "duplicate GGUF {key}"
                );
            } else {
                ensure!(value > 0, "invalid GGUF split.count of zero");
                ensure!(
                    total.replace(usize::from(value)).is_none(),
                    "duplicate GGUF {key}"
                );
            }
        } else {
            skip(file, kind, 0)?;
        }
        Ok(false)
    })?;
    ensure!(
        gguf || !super::ShardName::requires_siblings(name),
        "missing GGUF header in shard: {name}"
    );
    if gguf {
        let expected = expected.map_or((1, 1), |s| (s.part, s.total));
        let total = total.unwrap_or(1);
        ensure!(
            (total == 1 || part.is_some()) && expected == (part.unwrap_or(0) + 1, total),
            "GGUF shard metadata does not match installed filename: {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(feature = "llama-server")]
pub(crate) fn model_name(path: &Path) -> Result<String> {
    let mut architecture = String::new();
    let gguf = read_metadata(path, |file, key, kind| {
        if key == "general.name" && kind == 8 {
            let name = string(file)?;
            architecture = if architecture.is_empty() {
                name
            } else {
                format!("{architecture} {name}")
            };
            return Ok(true);
        }
        if key == "general.architecture" && kind == 8 {
            architecture = string(file)?;
        } else {
            skip(file, kind, 0)?;
        }
        Ok(false)
    })?;
    ensure!(gguf, "not a GGUF model");
    Ok(architecture)
}

#[cfg(all(test, feature = "llama-server"))]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    #[ignore = "requires AILERON_GGUF_TEST_MODEL pointing at a local GGUF"]
    fn real_model_identity_lookup_is_fast() {
        let path = std::env::var("AILERON_GGUF_TEST_MODEL").unwrap();
        let start = std::time::Instant::now();
        let name = model_name(Path::new(&path)).unwrap();
        eprintln!("model identity {name:?}, lookup {:?}", start.elapsed());
        assert!(!name.is_empty());
        assert!(start.elapsed() < std::time::Duration::from_millis(250));
    }
    #[test]
    fn split_metadata_requires_unique_keys_and_nonzero_count() {
        for (fields, valid) in [
            (vec![], true),
            (vec![("split.count", 0u16)], false),
            (vec![("split.no", 1), ("split.no", 0)], false),
            (vec![("split.count", 2), ("split.count", 1)], false),
        ] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            let mut data = b"GGUF".to_vec();
            data.extend(3u32.to_le_bytes());
            data.extend(0u64.to_le_bytes());
            data.extend((fields.len() as u64).to_le_bytes());
            for (key, value) in fields {
                data.extend((key.len() as u64).to_le_bytes());
                data.extend(key.as_bytes());
                data.extend(2u32.to_le_bytes());
                data.extend(value.to_le_bytes());
            }
            file.write_all(&data).unwrap();
            assert_eq!(validate_shard(file.path(), "model.gguf").is_ok(), valid);
        }
    }

    #[test]
    fn reads_identity_without_tensor_data_and_rejects_truncation() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut data = b"GGUF".to_vec();
        data.extend(3u32.to_le_bytes());
        data.extend(0u64.to_le_bytes());
        data.extend(1u64.to_le_bytes());
        data.extend(12u64.to_le_bytes());
        data.extend(b"general.name");
        data.extend(8u32.to_le_bytes());
        data.extend(9u64.to_le_bytes());
        data.extend(b"Gemma-4-B");
        file.write_all(&data).unwrap();
        assert_eq!(model_name(file.path()).unwrap(), "Gemma-4-B");
        file.as_file().set_len(30).unwrap();
        assert!(model_name(file.path()).is_err());
    }
}
