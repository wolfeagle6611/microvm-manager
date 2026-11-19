//! 内存后端。测试与本地演示用，进程退出即丢。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{ETag, ObjectInfo, ObjectStore, PutOutcome, StoreIoError, Stored};

#[derive(Default)]
struct Inner {
    objects: BTreeMap<String, Stored>,
    modified_at: BTreeMap<String, u64>,
    sequence: u64,
}

/// 克隆共享同一份数据，方便测试同时从 broker 与对象存储侧观察。
#[derive(Default, Clone)]
pub struct MemoryStore {
    inner: Arc<Mutex<Inner>>,
    /// 写入时打的时间戳。测试可以拨动它，用来制造"在途提交"与"过期垃圾"。
    now_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("memory store lock")
    }

    fn next_etag(inner: &mut Inner) -> ETag {
        inner.sequence += 1;
        ETag::new(format!("m{}", inner.sequence))
    }

    fn stamp(&self) -> u64 {
        let now = self.now_ms.load(std::sync::atomic::Ordering::Relaxed);
        if now > 0 {
            return now;
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// 拨动时间戳。之后写入的对象都记这个时间。
    pub fn set_now_ms(&self, now_ms: u64) {
        self.now_ms
            .store(now_ms, std::sync::atomic::Ordering::Relaxed);
    }
}

#[async_trait]
impl ObjectStore for MemoryStore {
    async fn get(&self, key: &str) -> Result<Option<Stored>, StoreIoError> {
        Ok(self.lock().objects.get(key).cloned())
    }

    async fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, StoreIoError> {
        let stamp = self.stamp();
        let mut inner = self.lock();
        if inner.objects.contains_key(key) {
            return Ok(PutOutcome::AlreadyExists);
        }
        let etag = Self::next_etag(&mut inner);
        inner.objects.insert(
            key.to_owned(),
            Stored {
                body: body.to_vec(),
                etag: etag.clone(),
            },
        );
        inner.modified_at.insert(key.to_owned(), stamp);
        Ok(PutOutcome::Written(etag))
    }

    async fn put_if_match(
        &self,
        key: &str,
        body: &[u8],
        etag: &ETag,
    ) -> Result<PutOutcome, StoreIoError> {
        let stamp = self.stamp();
        let mut inner = self.lock();
        match inner.objects.get(key) {
            Some(current) if &current.etag == etag => {}
            _ => return Ok(PutOutcome::Conflict),
        }
        let next = Self::next_etag(&mut inner);
        inner.objects.insert(
            key.to_owned(),
            Stored {
                body: body.to_vec(),
                etag: next.clone(),
            },
        );
        inner.modified_at.insert(key.to_owned(), stamp);
        Ok(PutOutcome::Written(next))
    }

    async fn delete(&self, key: &str) -> Result<(), StoreIoError> {
        let mut inner = self.lock();
        inner.objects.remove(key);
        inner.modified_at.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StoreIoError> {
        let inner = self.lock();
        Ok(inner
            .objects
            .keys()
            .filter(|key| key.starts_with(prefix))
            .map(|key| ObjectInfo {
                key: key.clone(),
                modified_at_ms: inner.modified_at.get(key).copied().unwrap_or(0),
            })
            .collect())
    }
}
