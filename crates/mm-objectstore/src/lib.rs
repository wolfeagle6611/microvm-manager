//! 对象存储的抽象与 Workspace 状态布局。
//!
//! 依据 overview §5.1：
//! - `blk`、`manifests`、`tree` 不可变，键是内容哈希。
//! - 只有 `HEAD` 是提交点，写它是条件写（`If-Match`，首次为 `If-None-Match: *`）。
//! - Epoch 递增也是一次 `HEAD` 条件写，只改 `epoch`，不改 `generation`。
//!
//! 因此数据面只有一个原子点。旧写者能在 `blk` 上写入的只能是相同内容，无法覆盖别人引用的字节。

use std::fmt;

use async_trait::async_trait;
use mm_core::{Epoch, WorkspaceId};
use sha2::{Digest, Sha256};

pub mod local_fs;
pub mod memory;

/// 单个 chunk 的上限。§5.2。
pub const CHUNK_MAX_BYTES: usize = 512 * 1024;

/// 内容哈希。键就是它。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash([u8; 32]);

impl Hash {
    pub fn of(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Self(out)
    }

    pub fn from_slice(raw: &[u8]) -> Option<Self> {
        if raw.len() != 32 {
            return None;
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(raw);
        Some(Self(out))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0xf));
        }
        out
    }
}

fn hex_digit(value: u8) -> char {
    match value {
        0..=9 => char::from(b'0' + value),
        _ => char::from(b'a' + (value - 10)),
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// 对象的 ETag。内存后端用单调序号，本地文件后端用内容哈希。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ETag(String);

impl ETag {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ETag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 读到的对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub body: Vec<u8>,
    pub etag: ETag,
}

/// 条件写的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    Written(ETag),
    /// `If-None-Match: *` 撞上已有对象。按 §5.1，调用方把它当成功处理。
    AlreadyExists,
    /// `If-Match` 的 ETag 不匹配。这是提交冲突。
    Conflict,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreIoError {
    #[error("object store io error: {0}")]
    Io(String),
    #[error("object store rejected key {key:?}: {reason}")]
    BadKey { key: String, reason: String },
}

#[async_trait]
pub trait ObjectStore: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<Stored>, StoreIoError>;
    async fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, StoreIoError>;
    async fn put_if_match(
        &self,
        key: &str,
        body: &[u8],
        etag: &ETag,
    ) -> Result<PutOutcome, StoreIoError>;
    async fn delete(&self, key: &str) -> Result<(), StoreIoError>;
    /// 前缀列举，用于 GC。
    async fn list(&self, prefix: &str) -> Result<Vec<String>, StoreIoError>;
}

/// `HEAD` 的内容。§5.1：`{epoch, generation, prev_generation, tree}`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub epoch: Epoch,
    pub generation: u64,
    /// 上一代。GC 保留它，保证在读的 Machine 不会读到被删的块。
    pub prev_generation: Option<u64>,
    pub tree: Hash,
}

/// `HEAD` 的线上编码：56 字节定长。`prev_generation` 用 0 表示没有。
const HEAD_BYTES: usize = 8 + 8 + 8 + 32;

impl Head {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEAD_BYTES);
        out.extend_from_slice(&self.epoch.get().to_le_bytes());
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&self.prev_generation.unwrap_or(0).to_le_bytes());
        out.extend_from_slice(self.tree.as_bytes());
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() != HEAD_BYTES {
            return None;
        }
        let epoch = u64::from_le_bytes(raw[0..8].try_into().expect("8 bytes"));
        let generation = u64::from_le_bytes(raw[8..16].try_into().expect("8 bytes"));
        let prev = u64::from_le_bytes(raw[16..24].try_into().expect("8 bytes"));
        Some(Self {
            epoch: Epoch::from_persisted(epoch)?,
            generation,
            prev_generation: (prev != 0).then_some(prev),
            tree: Hash::from_slice(&raw[24..56])?,
        })
    }
}

/// 读到的 `HEAD` 与它的 ETag。提交时要把 ETag 带回去。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedHead {
    pub head: Head,
    pub etag: ETag,
}

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("workspace {workspace} has no HEAD yet")]
    NoHead { workspace: String },
    #[error("workspace {workspace} is not at epoch {expected}")]
    EpochMismatch { workspace: String, expected: u64 },
    #[error("workspace {workspace} HEAD changed concurrently")]
    Conflict { workspace: String },
    #[error(transparent)]
    Io(#[from] StoreIoError),
}

/// Workspace 状态平面的键布局与提交语义。
pub struct WorkspaceStore<S> {
    store: S,
}

impl<S: ObjectStore> WorkspaceStore<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn head_key(workspace: &WorkspaceId) -> String {
        format!("{workspace}/HEAD")
    }

    pub fn tree_key(workspace: &WorkspaceId, generation: u64) -> String {
        format!("{workspace}/tree/{generation}")
    }

    pub fn manifest_key(hash: &Hash) -> String {
        format!("manifests/{hash}")
    }

    pub fn block_key(hash: &Hash) -> String {
        format!("blk/{hash}")
    }

    /// 存一个 chunk。内容寻址，重复写入是幂等的（412 视为成功）。
    pub async fn put_chunk(&self, body: &[u8]) -> Result<Hash, CommitError> {
        if body.len() > CHUNK_MAX_BYTES {
            return Err(CommitError::Io(StoreIoError::BadKey {
                key: "<chunk>".to_owned(),
                reason: format!("{} bytes exceeds {CHUNK_MAX_BYTES}", body.len()),
            }));
        }
        let hash = Hash::of(body);
        match self.store.put_if_absent(&Self::block_key(&hash), body).await? {
            PutOutcome::Written(_) | PutOutcome::AlreadyExists => Ok(hash),
            PutOutcome::Conflict => Err(CommitError::Io(StoreIoError::Io(
                "put_if_absent returned conflict".to_owned(),
            ))),
        }
    }

    /// 存一份有序 chunk 列表。键是列表的哈希。
    pub async fn put_manifest(&self, chunks: &[Hash]) -> Result<Hash, CommitError> {
        let mut body = Vec::with_capacity(chunks.len() * 32);
        for chunk in chunks {
            body.extend_from_slice(chunk.as_bytes());
        }
        let hash = Hash::of(&body);
        match self
            .store
            .put_if_absent(&Self::manifest_key(&hash), &body)
            .await?
        {
            PutOutcome::Written(_) | PutOutcome::AlreadyExists => Ok(hash),
            PutOutcome::Conflict => Err(CommitError::Io(StoreIoError::Io(
                "put_if_absent returned conflict".to_owned(),
            ))),
        }
    }

    pub async fn put_tree(
        &self,
        workspace: &WorkspaceId,
        generation: u64,
        body: &[u8],
    ) -> Result<Hash, CommitError> {
        match self
            .store
            .put_if_absent(&Self::tree_key(workspace, generation), body)
            .await?
        {
            PutOutcome::Written(_) | PutOutcome::AlreadyExists => Ok(Hash::of(body)),
            PutOutcome::Conflict => Err(CommitError::Io(StoreIoError::Io(
                "put_if_absent returned conflict".to_owned(),
            ))),
        }
    }

    /// 读回一份 manifest 的 chunk 列表。
    pub async fn get_manifest(&self, hash: &Hash) -> Result<Vec<Hash>, CommitError> {
        let stored = self
            .store
            .get(&Self::manifest_key(hash))
            .await?
            .ok_or_else(|| CommitError::Io(StoreIoError::Io(format!("manifest {hash} missing"))))?;
        if stored.body.len() % 32 != 0 {
            return Err(CommitError::Io(StoreIoError::Io(format!(
                "manifest {hash} has {} bytes, not a multiple of 32",
                stored.body.len()
            ))));
        }
        Ok(stored
            .body
            .chunks_exact(32)
            .filter_map(Hash::from_slice)
            .collect())
    }

    pub async fn load_head(
        &self,
        workspace: &WorkspaceId,
    ) -> Result<Option<VersionedHead>, CommitError> {
        let Some(stored) = self.store.get(&Self::head_key(workspace)).await? else {
            return Ok(None);
        };
        let head = Head::decode(&stored.body).ok_or_else(|| {
            CommitError::Io(StoreIoError::Io(format!(
                "HEAD for {workspace} is {} bytes, expected {HEAD_BYTES}",
                stored.body.len()
            )))
        })?;
        Ok(Some(VersionedHead {
            head,
            etag: stored.etag,
        }))
    }

    /// 提交新的 `HEAD`。`expected` 为 `None` 表示首次创建。
    ///
    /// 这是数据面唯一的原子点：并发提交只有一个赢，另一个拿到 `Conflict`。
    pub async fn commit(
        &self,
        workspace: &WorkspaceId,
        expected: Option<&ETag>,
        head: &Head,
    ) -> Result<VersionedHead, CommitError> {
        let key = Self::head_key(workspace);
        let body = head.encode();
        let outcome = match expected {
            None => self.store.put_if_absent(&key, &body).await?,
            Some(etag) => self.store.put_if_match(&key, &body, etag).await?,
        };
        match outcome {
            PutOutcome::Written(etag) => Ok(VersionedHead {
                head: *head,
                etag,
            }),
            PutOutcome::AlreadyExists | PutOutcome::Conflict => Err(CommitError::Conflict {
                workspace: workspace.to_string(),
            }),
        }
    }

    /// 只递增 `epoch`，不改 `generation`。建 Lease 时用。
    pub async fn bump_epoch(
        &self,
        workspace: &WorkspaceId,
        expected_epoch: Epoch,
    ) -> Result<VersionedHead, CommitError> {
        let current = self
            .load_head(workspace)
            .await?
            .ok_or_else(|| CommitError::NoHead {
                workspace: workspace.to_string(),
            })?;
        if current.head.epoch != expected_epoch {
            return Err(CommitError::EpochMismatch {
                workspace: workspace.to_string(),
                expected: expected_epoch.get(),
            });
        }
        let next = current
            .head
            .epoch
            .next()
            .ok_or_else(|| CommitError::Io(StoreIoError::Io("epoch exhausted".to_owned())))?;
        self.commit(
            workspace,
            Some(&current.etag),
            &Head {
                epoch: next,
                ..current.head
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_round_trip() {
        let head = Head {
            epoch: Epoch::from_persisted(7).expect("valid"),
            generation: 42,
            prev_generation: Some(41),
            tree: Hash::of(b"tree"),
        };
        let decoded = Head::decode(&head.encode()).expect("decode");
        assert_eq!(decoded, head);
    }

    #[test]
    fn head_without_previous_generation_round_trips() {
        let head = Head {
            epoch: Epoch::initial(),
            generation: 1,
            prev_generation: None,
            tree: Hash::of(b"tree"),
        };
        assert_eq!(Head::decode(&head.encode()).expect("decode"), head);
    }

    #[test]
    fn head_rejects_wrong_length_and_zero_epoch() {
        assert_eq!(Head::decode(&[0u8; 10]), None);

        let mut raw = Head {
            epoch: Epoch::initial(),
            generation: 1,
            prev_generation: None,
            tree: Hash::of(b"t"),
        }
        .encode();
        raw[0..8].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(Head::decode(&raw), None, "零 epoch 不可表示");
    }

    #[test]
    fn hash_is_stable_hex() {
        let hash = Hash::of(b"");
        assert_eq!(
            hash.to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(Hash::from_slice(hash.as_bytes()), Some(hash));
        assert_eq!(Hash::from_slice(&[0u8; 31]), None);
    }
}
