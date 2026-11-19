//! 内存后端。测试与本地演示用，进程退出即丢。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{ETag, ObjectStore, PutOutcome, StoreIoError, Stored};

#[derive(Default)]
struct Inner {
    objects: BTreeMap<String, Stored>,
    sequence: u64,
}

/// 克隆共享同一份数据，方便测试同时从 broker 与对象存储侧观察。
#[derive(Default, Clone)]
pub struct MemoryStore {
    inner: Arc<Mutex<Inner>>,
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
}

#[async_trait]
impl ObjectStore for MemoryStore {
    async fn get(&self, key: &str) -> Result<Option<Stored>, StoreIoError> {
        Ok(self.lock().objects.get(key).cloned())
    }

    async fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, StoreIoError> {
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
        Ok(PutOutcome::Written(etag))
    }

    async fn put_if_match(
        &self,
        key: &str,
        body: &[u8],
        etag: &ETag,
    ) -> Result<PutOutcome, StoreIoError> {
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
        Ok(PutOutcome::Written(next))
    }

    async fn delete(&self, key: &str) -> Result<(), StoreIoError> {
        self.lock().objects.remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, StoreIoError> {
        Ok(self
            .lock()
            .objects
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect())
    }
}
