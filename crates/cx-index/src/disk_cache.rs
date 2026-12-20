use crate::lexical::CompiledBm25s;
use crate::parsers::ParsedFile;
use cx_core::hash::file_hash;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_BYTES: u64 = 128 * 1024 * 1024;
const FORMAT: &str = concat!("cx-index-1:", env!("CARGO_PKG_VERSION"));

#[derive(Default, Deserialize)]
pub(crate) struct Image {
    files: HashMap<String, (String, ParsedFile)>,
    compiled: CompiledBm25s,
}

impl Image {
    pub fn take(&mut self, path: &str, hash: &str, source: &str) -> Option<ParsedFile> {
        let (stored, mut parsed) = self.files.remove(path)?;
        if stored != hash {
            return None;
        }
        for block in &mut parsed.blocks {
            if block.file_path != path || block.file_hash != hash {
                return None;
            }
            let [start, end] = block.byte_range;
            block.body = source.get(start..end)?.to_owned();
        }
        Some(parsed)
    }

    pub fn complete(self, all_hit: bool) -> Option<CompiledBm25s> {
        (all_hit && self.files.is_empty()).then_some(self.compiled)
    }
}

pub(crate) struct DiskCache {
    path: PathBuf,
    key: String,
}

impl DiskCache {
    pub fn open(parent: &Path, root: &Path) -> Option<Self> {
        let dir = parent.join("cx-index-cache");
        if dir.starts_with(root) || root.starts_with(&dir) || !dir.is_absolute() {
            return None;
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .ok()?;
        let meta = dir.symlink_metadata().ok()?;
        let canonical = dir.canonicalize().ok()?;
        if canonical.starts_with(root) || root.starts_with(&canonical) {
            return None;
        }
        if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        let id = file_hash(root.as_os_str().as_encoded_bytes());
        Some(Self {
            path: dir.join(format!("{id}.idx")),
            key: format!("{FORMAT}:{id}"),
        })
    }

    pub fn load(&self) -> Option<Image> {
        let meta = self.path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        let data = fs::read(&self.path).ok()?;
        let (digest, bytes) = data.split_at_checked(64)?;
        if file_hash(bytes).as_bytes() != digest {
            return None;
        }
        let (key, rest) = postcard::take_from_bytes::<&str>(bytes).ok()?;
        if key != self.key {
            return None;
        }
        postcard::from_bytes(rest).ok()
    }

    pub fn save(
        &self,
        files: &[(String, String, Arc<ParsedFile>)],
        compiled: &CompiledBm25s,
    ) -> anyhow::Result<()> {
        // Store parser metadata and postings, not duplicate copies of the source bodies.
        let metadata: HashMap<_, _> = files
            .iter()
            .map(|(path, hash, parsed)| {
                let mut file = parsed.as_ref().clone();
                for block in &mut file.blocks {
                    block.body = String::new();
                }
                (path, (hash, file))
            })
            .collect();
        #[derive(Serialize)]
        struct Snapshot<'a> {
            files: HashMap<&'a String, (&'a String, ParsedFile)>,
            compiled: &'a CompiledBm25s,
        }
        let data = postcard::to_stdvec(&(
            &self.key,
            Snapshot {
                files: metadata,
                compiled,
            },
        ))?;
        if data.len() as u64 + 64 > MAX_BYTES {
            return Ok(());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        tmp.write_all(file_hash(&data).as_bytes())?;
        tmp.write_all(&data)?;
        tmp.persist(&self.path)?;
        Ok(())
    }
}
