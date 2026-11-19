//! 对象存储的抽象与 Workspace 状态布局。
//!
//! 依据 overview §5.1：
//! - `blk`、`manifests`、`tree` 不可变，键是内容哈希，且全部带 `{wid}` 前缀。
//! - 只有 `HEAD` 是提交点，写它是条件写（`If-Match`，首次为 `If-None-Match: *`）。
//! - Epoch 递增也是一次 `HEAD` 条件写，只改 `epoch`，不改 `generation`。
//! - GC 从 `HEAD` 出发做可达性分析，并保留 `prev_generation` 与一个宽限窗口。
//!
//! 因此数据面只有一个原子点。旧写者能在 `blk` 上写入的只能是相同内容，无法覆盖别人引用的字节。

use std::collections::BTreeSet;
use std::fmt;

use async_trait::async_trait;
use mm_core::{Epoch, WorkspaceId};
use sha2::{Digest, Sha256};

pub mod local_fs;
pub mod memory;

/// 单个 chunk 的上限。§5.2。
pub const CHUNK_MAX_BYTES: usize = 512 * 1024;

/// GC 的宽限窗口默认值。比一次提交的最长耗时更长，避免删掉在途提交的对象。
pub const DEFAULT_GC_GRACE_MS: u64 = 10 * 60 * 1000;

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

/// 列举出来的对象。GC 需要 `modified_at_ms` 才能区分"在途提交"与"垃圾"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub modified_at_ms: u64,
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
    /// 前缀列举，带修改时间，用于 GC。
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StoreIoError>;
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

/// GC 一轮的结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    /// 被删掉的对象。
    pub deleted: Vec<String>,
    /// 保留的对象，包括被 `HEAD` 引用的与还在宽限窗口里的。
    pub kept: usize,
}

/// 一个 Workspace 的状态平面。键全部带 `{wid}` 前缀，GC 因此可以按 Workspace 进行。
pub struct WorkspaceStore<S> {
    store: S,
    workspace: WorkspaceId,
}

impl<S: ObjectStore> WorkspaceStore<S> {
    pub fn new(store: S, workspace: WorkspaceId) -> Self {
        Self { store, workspace }
    }

    pub fn workspace(&self) -> &WorkspaceId {
        &self.workspace
    }

    pub fn head_key(&self) -> String {
        format!("{}/HEAD", self.workspace)
    }

    pub fn tree_key(&self, generation: u64) -> String {
        format!("{}/tree/{generation}", self.workspace)
    }

    pub fn manifest_key(&self, hash: &Hash) -> String {
        format!("{}/manifests/{hash}", self.workspace)
    }

    pub fn block_key(&self, hash: &Hash) -> String {
        format!("{}/blk/{hash}", self.workspace)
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
        self.put_immutable(&self.block_key(&hash), body).await?;
        Ok(hash)
    }

    /// 存一份有序 chunk 列表。键是列表的哈希。
    pub async fn put_manifest(&self, chunks: &[Hash]) -> Result<Hash, CommitError> {
        let mut body = Vec::with_capacity(chunks.len() * 32);
        for chunk in chunks {
            body.extend_from_slice(chunk.as_bytes());
        }
        let hash = Hash::of(&body);
        self.put_immutable(&self.manifest_key(&hash), &body).await?;
        Ok(hash)
    }

    pub async fn get_manifest(&self, hash: &Hash) -> Result<Vec<Hash>, CommitError> {
        let stored = self
            .store
            .get(&self.manifest_key(hash))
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

    pub async fn put_tree(&self, generation: u64, body: &[u8]) -> Result<Hash, CommitError> {
        self.put_immutable(&self.tree_key(generation), body).await?;
        Ok(Hash::of(body))
    }

    /// 直接读一个对象。挂载路径要用它取 tree 与 chunk。
    pub async fn get(&self, key: &str) -> Result<Option<Stored>, CommitError> {
        Ok(self.store.get(key).await?)
    }

    /// 列举本 Workspace 下的对象，供 GC 与对账使用。
    pub async fn list(&self) -> Result<Vec<ObjectInfo>, CommitError> {
        Ok(self.store.list(&format!("{}/", self.workspace)).await?)
    }

    pub async fn load_head(&self) -> Result<Option<VersionedHead>, CommitError> {
        let Some(stored) = self.store.get(&self.head_key()).await? else {
            return Ok(None);
        };
        let head = Head::decode(&stored.body).ok_or_else(|| {
            CommitError::Io(StoreIoError::Io(format!(
                "HEAD for {} is {} bytes, expected {HEAD_BYTES}",
                self.workspace,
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
        expected: Option<&ETag>,
        head: &Head,
    ) -> Result<VersionedHead, CommitError> {
        let key = self.head_key();
        let body = head.encode();
        let outcome = match expected {
            None => self.store.put_if_absent(&key, &body).await?,
            Some(etag) => self.store.put_if_match(&key, &body, etag).await?,
        };
        match outcome {
            PutOutcome::Written(etag) => Ok(VersionedHead { head: *head, etag }),
            PutOutcome::AlreadyExists | PutOutcome::Conflict => Err(CommitError::Conflict {
                workspace: self.workspace.to_string(),
            }),
        }
    }

    /// 只递增 `epoch`，不改 `generation`。建 Lease 时用。
    pub async fn bump_epoch(&self, expected_epoch: Epoch) -> Result<VersionedHead, CommitError> {
        let current = self.load_head().await?.ok_or_else(|| CommitError::NoHead {
            workspace: self.workspace.to_string(),
        })?;
        if current.head.epoch != expected_epoch {
            return Err(CommitError::EpochMismatch {
                workspace: self.workspace.to_string(),
                expected: expected_epoch.get(),
            });
        }
        let next = current
            .head
            .epoch
            .next()
            .ok_or_else(|| CommitError::Io(StoreIoError::Io("epoch exhausted".to_owned())))?;
        self.commit(
            Some(&current.etag),
            &Head {
                epoch: next,
                ..current.head
            },
        )
        .await
    }

    /// GC：删掉从 `HEAD` 与 `prev_generation` 出发不可达、且超出宽限窗口的对象。
    ///
    /// 宽限窗口不可省：在途提交已经写了 `blk` 与 `manifests`，但还没写 `HEAD`。
    /// 没有窗口就会删掉别人正在提交的字节。§4.3。
    pub async fn collect_garbage(
        &self,
        now_ms: u64,
        grace_ms: u64,
    ) -> Result<GcReport, CommitError> {
        let reachable = self.reachable_keys().await?;
        let objects = self.list().await?;
        let cutoff = now_ms.saturating_sub(grace_ms);

        let mut report = GcReport::default();
        for object in objects {
            let referenced = reachable.contains(&object.key);
            let too_young = object.modified_at_ms >= cutoff;
            if referenced || too_young {
                report.kept += 1;
                continue;
            }
            // HEAD 永远不删。
            if object.key == self.head_key() {
                report.kept += 1;
                continue;
            }
            self.store.delete(&object.key).await?;
            report.deleted.push(object.key);
        }
        Ok(report)
    }

    /// 从 `HEAD` 与 `prev_generation` 出发能到达的对象。
    async fn reachable_keys(&self) -> Result<BTreeSet<String>, CommitError> {
        let mut reachable = BTreeSet::new();
        let Some(VersionedHead { head, .. }) = self.load_head().await? else {
            return Ok(reachable);
        };
        reachable.insert(self.head_key());

        for generation in std::iter::once(head.generation).chain(head.prev_generation) {
            let key = self.tree_key(generation);
            let Some(tree) = self.store.get(&key).await? else {
                continue;
            };
            reachable.insert(key);
            for manifest in decode_tree(&tree.body).values().map(|entry| &entry.manifest) {
                let manifest_key = self.manifest_key(manifest);
                reachable.insert(manifest_key.clone());
                for chunk in self.get_manifest(manifest).await.unwrap_or_default() {
                    reachable.insert(self.block_key(&chunk));
                }
            }
        }
        Ok(reachable)
    }

    async fn put_immutable(&self, key: &str, body: &[u8]) -> Result<(), CommitError> {
        match self.store.put_if_absent(key, body).await? {
            PutOutcome::Written(_) | PutOutcome::AlreadyExists => Ok(()),
            PutOutcome::Conflict => Err(CommitError::Io(StoreIoError::Io(
                "put_if_absent returned conflict".to_owned(),
            ))),
        }
    }
}

/// `tree` 的一行：一个路径指向一份 manifest，附带文件大小。
///
/// 大小必须进 tree：否则 `getattr` 要读完所有 chunk 才能回答文件多大。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeEntry {
    pub manifest: Hash,
    pub size: u64,
}

/// 解析 `tree` 内容：每行 `路径\0manifest-hex\0大小`。用于挂载、GC 与对账。
pub fn decode_tree(body: &[u8]) -> std::collections::BTreeMap<String, TreeEntry> {
    let text = String::from_utf8_lossy(body);
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let path = fields.next()?;
            let manifest = Hash::from_slice(&decode_hex(fields.next()?)?)?;
            let size = fields.next()?.parse().ok()?;
            Some((path.to_owned(), TreeEntry { manifest, size }))
        })
        .collect()
}

/// 生成 `tree` 内容。写入与解析放在一处，避免两侧格式漂移。
pub fn encode_tree(entries: &std::collections::BTreeMap<String, TreeEntry>) -> String {
    let mut out = String::new();
    for (path, entry) in entries {
        out.push_str(path);
        out.push('\0');
        out.push_str(&entry.manifest.to_hex());
        out.push('\0');
        out.push_str(&entry.size.to_string());
        out.push('\n');
    }
    out
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok())
        .collect()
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
        assert_eq!(Head::decode(&head.encode()).expect("decode"), head);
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

    #[test]
    fn tree_round_trips() {
        let manifest = Hash::of(b"manifest");
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "/a.txt".to_owned(),
            TreeEntry {
                manifest,
                size: 5,
            },
        );
        entries.insert(
            "/dir/b".to_owned(),
            TreeEntry {
                manifest,
                size: 0,
            },
        );
        let body = encode_tree(&entries);
        assert_eq!(decode_tree(body.as_bytes()), entries);
    }

    #[test]
    fn tree_without_size_is_rejected() {
        let hash = Hash::of(b"m");
        let body = format!("/a.txt\0{}", hash.to_hex());
        assert!(decode_tree(body.as_bytes()).is_empty(), "缺大小视为坏行");
    }

    #[test]
    fn garbage_tree_lines_are_skipped() {
        assert!(decode_tree(b"no-nul-here\n/bad\0zzzz\n").is_empty());
    }
}
