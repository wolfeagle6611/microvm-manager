//! 本地文件后端。阶段一替代"Workspace 存本地盘"，阶段二的 S3 后端实现同一个 trait。
//!
//! ETag 是文件内容的哈希，所以 `put_if_match` 靠"读回来比对再原子替换"实现。
//! 单进程下由互斥锁保证；跨进程需要文件锁，S3 后端则由服务端的条件写保证。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::{ETag, Hash, ObjectInfo, ObjectStore, PutOutcome, StoreIoError, Stored};

pub struct LocalFsStore {
    root: PathBuf,
    /// 单进程内串行化条件写。键不存在时也要留位，避免两个 put 同时通过检查。
    guard: Mutex<BTreeMap<String, ()>>,
}

impl LocalFsStore {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, StoreIoError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)
            .map_err(|e| StoreIoError::Io(format!("create {}: {e}", root.display())))?;
        Ok(Self {
            root,
            guard: Mutex::new(BTreeMap::new()),
        })
    }

    fn path_of(&self, key: &str) -> Result<PathBuf, StoreIoError> {
        if key.is_empty() || key.starts_with('/') || key.contains("..") {
            return Err(StoreIoError::BadKey {
                key: key.to_owned(),
                reason: "must be a relative key without parent segments".to_owned(),
            });
        }
        Ok(self.root.join(key))
    }

    fn read(&self, key: &str) -> Result<Option<(Vec<u8>, ETag)>, StoreIoError> {
        let path = self.path_of(key)?;
        match fs::read(&path) {
            Ok(body) => {
                let etag = ETag::new(Hash::of(&body).to_hex());
                Ok(Some((body, etag)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(StoreIoError::Io(format!("read {key}: {error}"))),
        }
    }

    /// 原子替换：先写临时文件，再改名。
    fn write_atomic(&self, key: &str, body: &[u8]) -> Result<ETag, StoreIoError> {
        let path = self.path_of(key)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| StoreIoError::Io(format!("mkdir {}: {e}", parent.display())))?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, body).map_err(|e| StoreIoError::Io(format!("write {key}: {e}")))?;
        fs::rename(&tmp, &path).map_err(|e| StoreIoError::Io(format!("rename {key}: {e}")))?;
        Ok(ETag::new(Hash::of(body).to_hex()))
    }
}

#[async_trait]
impl ObjectStore for LocalFsStore {
    async fn get(&self, key: &str) -> Result<Option<Stored>, StoreIoError> {
        Ok(self.read(key)?.map(|(body, etag)| Stored { body, etag }))
    }

    async fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, StoreIoError> {
        let _guard = self.guard.lock().expect("local store lock");
        if self.read(key)?.is_some() {
            return Ok(PutOutcome::AlreadyExists);
        }
        self.write_atomic(key, body).map(PutOutcome::Written)
    }

    async fn put_if_match(
        &self,
        key: &str,
        body: &[u8],
        etag: &ETag,
    ) -> Result<PutOutcome, StoreIoError> {
        let _guard = self.guard.lock().expect("local store lock");
        match self.read(key)? {
            Some((_, current)) if &current == etag => {
                self.write_atomic(key, body).map(PutOutcome::Written)
            }
            _ => Ok(PutOutcome::Conflict),
        }
    }

    async fn delete(&self, key: &str) -> Result<(), StoreIoError> {
        let path = self.path_of(key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StoreIoError::Io(format!("delete {key}: {error}"))),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StoreIoError> {
        let mut out = Vec::new();
        collect(&self.root, &self.root, prefix, &mut out)?;
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
}

fn collect(
    root: &Path,
    dir: &Path,
    prefix: &str,
    out: &mut Vec<ObjectInfo>,
) -> Result<(), StoreIoError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(StoreIoError::Io(format!("list {}: {error}", dir.display()))),
    };
    for entry in entries {
        let entry = entry.map_err(|e| StoreIoError::Io(format!("list entry: {e}")))?;
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, prefix, out)?;
            continue;
        }
        let key = path
            .strip_prefix(root)
            .map_err(|e| StoreIoError::Io(format!("strip prefix: {e}")))?
            .to_string_lossy()
            .replace('\\', "/");
        if key.ends_with(".tmp") {
            continue;
        }
        if key.starts_with(prefix) {
            let modified_at_ms = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            out.push(ObjectInfo {
                key,
                modified_at_ms,
            });
        }
    }
    Ok(())
}
