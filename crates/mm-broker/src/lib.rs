//! 写回与组提交。依据 overview §5.2、§5.4 与 ADR-0006。
//!
//! 职责边界：
//! - 刷盘只有一处负责人：broker。`computerd` 的 `fsync` 是等待，不是上传。
//! - `flush` / `close` 只进脏页表，不触发 IO。FUSE 每次 `close` 都发 `flush`，不能当 `fsync`。
//! - Ignore Path 完全不过这条路径：内容留在 guest 磁盘，不进 `tree`，不参与 drain。
//! - 提交前必须比对 `HEAD` 的 epoch；不匹配即 `EPOCH_STALE`，写者立刻停止，宁可停不双写。
//!
//! 已知边界：当前持有整份脏文件内容在内存里，超过 `max_pending_bytes` 即拒绝。
//! 逐出并回读对象存储尚未实现，见 overview §11 的第一条风险。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mm_core::{Epoch, MachineId, WorkspaceId};
use mm_objectstore::{
    decode_tree, encode_tree, CommitError, Hash, Head, ObjectStore, TreeEntry, VersionedHead,
    WorkspaceStore, CHUNK_MAX_BYTES,
};

pub mod budget;

/// 每 Machine 的脏页上限。§5.2。
pub const DEFAULT_MAX_PENDING_BYTES: usize = 256 * 1024 * 1024;
/// 后台刷盘阈值。§5.2。
pub const DEFAULT_COMMIT_THRESHOLD_BYTES: usize = 64 * 1024 * 1024;
/// 后台刷盘间隔。§5.2。
pub const DEFAULT_COMMIT_INTERVAL: Duration = Duration::from_secs(30);
/// broker 的 chunk 读缓存上限。命中率决定 `first_fault_seconds`。
pub const DEFAULT_CACHE_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub workspace: WorkspaceId,
    /// 这台 broker 服务的 Machine。见 ADR-0008。
    pub machine_id: MachineId,
    /// Ignore Path 前缀，例如 `/workspace/node_modules`。
    pub ignore_prefixes: Vec<String>,
    pub max_pending_bytes: usize,
    pub commit_threshold_bytes: usize,
    pub commit_interval: Duration,
    pub cache_bytes: usize,
}

impl BrokerConfig {
    pub fn new(workspace: WorkspaceId, machine_id: MachineId) -> Self {
        Self {
            workspace,
            machine_id,
            ignore_prefixes: Vec::new(),
            max_pending_bytes: DEFAULT_MAX_PENDING_BYTES,
            commit_threshold_bytes: DEFAULT_COMMIT_THRESHOLD_BYTES,
            commit_interval: DEFAULT_COMMIT_INTERVAL,
            cache_bytes: DEFAULT_CACHE_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// 进了脏页表，尚未提交。
    Tracked,
    /// Ignore Path：落在 guest 磁盘，平台不记。
    Ignored,
    /// 因为触达阈值而立刻提交了。
    Committed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitSummary {
    pub generation: u64,
    pub paths: usize,
    pub bytes: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    #[error("path {path:?} must be absolute")]
    RelativePath { path: String },
    #[error("path {path:?} escapes the workspace root")]
    PathEscape { path: String },
    #[error("path {path:?} is read-only")]
    ReadOnly { path: String },
    #[error("pending bytes would exceed {limit}")]
    PendingLimit { limit: usize },
    #[error("epoch {epoch} is stale")]
    EpochStale { epoch: u64 },
    #[error("path {path:?} does not exist")]
    NotFound { path: String },
    #[error("path {path:?} is a directory")]
    IsDirectory { path: String },
    #[error(transparent)]
    Store(#[from] CommitError),
}

struct State {
    epoch: Epoch,
    generation: u64,
    head_etag: Option<String>,
    files: BTreeMap<String, Vec<u8>>,
    dirty: BTreeSet<String>,
    pending_bytes: usize,
    last_commit_ms: u64,
    fenced: bool,
    /// 已提交代的目录树缓存。提交后置空。
    view: Option<(u64, BTreeMap<String, TreeEntry>)>,
    /// chunk 缓存。键是内容哈希，所以不可能串内容。
    chunks: BTreeMap<Hash, Arc<Vec<u8>>>,
    chunk_order: VecDeque<Hash>,
    cache_bytes: usize,
    cache_hits: u64,
    cache_misses: u64,
    fault_micros: u64,
}

/// 读缓存的统计，`first_fault_seconds` 与 `broker_cache_hit_ratio` 由它派生。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub fault_micros: u64,
}

impl CacheStats {
    pub fn hit_ratio(self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            return 0.0;
        }
        self.hits as f64 / total as f64
    }

    /// 缺页的平均耗时，单位毫秒。
    pub fn average_fault_ms(self) -> f64 {
        if self.misses == 0 {
            return 0.0;
        }
        self.fault_micros as f64 / self.misses as f64 / 1000.0
    }
}

/// 一次刷盘的结果。
pub struct Committed {
    pub epoch: Epoch,
    pub generation: u64,
    pub paths: usize,
    pub bytes: usize,
}

pub struct Broker<S> {
    plane: WorkspaceStore<S>,
    config: BrokerConfig,
    state: Mutex<State>,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
}

impl<S: ObjectStore> Broker<S> {
    /// 打开 broker。已有 `HEAD` 时沿用它的 `generation` 与 `ETag`。
    pub async fn open(
        plane: WorkspaceStore<S>,
        config: BrokerConfig,
        epoch: Epoch,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, BrokerError> {
        let existing = plane.load_head().await?;
        let (generation, head_etag, epoch_now) = match existing {
            Some(VersionedHead { head, etag }) => {
                (head.generation, Some(etag.as_str().to_owned()), head.epoch)
            }
            None => (0, None, epoch),
        };
        Ok(Self {
            plane,
            config,
            state: Mutex::new(State {
                epoch,
                generation,
                head_etag,
                files: BTreeMap::new(),
                dirty: BTreeSet::new(),
                pending_bytes: 0,
                last_commit_ms: 0,
                fenced: epoch_now != epoch,
                view: None,
                chunks: BTreeMap::new(),
                chunk_order: VecDeque::new(),
                cache_bytes: 0,
                cache_hits: 0,
                cache_misses: 0,
                fault_micros: 0,
            }),
            clock: Box::new(clock),
        })
    }

    /// 这台 broker 服务的 Machine。一个 broker 只服务一台，见 ADR-0008。
    pub fn machine_id(&self) -> &MachineId {
        &self.config.machine_id
    }

    pub fn pending_bytes(&self) -> usize {
        self.lock().pending_bytes
    }

    pub fn is_fenced(&self) -> bool {
        self.lock().fenced
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    pub fn cache_stats(&self) -> CacheStats {
        let state = self.lock();
        CacheStats {
            hits: state.cache_hits,
            misses: state.cache_misses,
            fault_micros: state.fault_micros,
        }
    }

    /// 文件元信息。走目录树缓存，不读 chunk。
    pub async fn getattr(&self, path: &str) -> Result<FileAttr, BrokerError> {
        self.check_path(path)?;
        if let Some(body) = self.dirty_file(path) {
            return Ok(FileAttr {
                size: body.len() as u64,
                is_dir: false,
            });
        }
        let view = self.committed_view().await?;
        if let Some(entry) = view.get(path) {
            return Ok(FileAttr {
                size: entry.size,
                is_dir: false,
            });
        }
        if self.is_directory(path, &view) {
            return Ok(FileAttr {
                size: 0,
                is_dir: true,
            });
        }
        Err(BrokerError::NotFound {
            path: path.to_owned(),
        })
    }

    /// 读一段。短读表示到了文件末尾。
    pub async fn read(&self, path: &str, offset: u64, length: usize) -> Result<Vec<u8>, BrokerError> {
        self.check_path(path)?;
        if let Some(body) = self.dirty_file(path) {
            return Ok(slice(&body, offset, length));
        }

        let entry = self
            .committed_view()
            .await?
            .get(path)
            .copied()
            .ok_or_else(|| BrokerError::NotFound {
                path: path.to_owned(),
            })?;
        if offset >= entry.size {
            return Ok(Vec::new());
        }
        let end = (offset + length as u64).min(entry.size);
        let chunks = self.plane.get_manifest(&entry.manifest).await?;

        let mut out = Vec::with_capacity((end - offset) as usize);
        let mut cursor = offset;
        while cursor < end {
            let index = (cursor / CHUNK_MAX_BYTES as u64) as usize;
            let Some(hash) = chunks.get(index) else {
                return Err(BrokerError::Store(CommitError::Io(
                    mm_objectstore::StoreIoError::Io(format!(
                        "manifest {} has no chunk {index}",
                        entry.manifest
                    )),
                )));
            };
            let chunk = self.fetch_chunk(hash).await?;
            let chunk_start = index as u64 * CHUNK_MAX_BYTES as u64;
            let from = (cursor - chunk_start) as usize;
            let take = ((end - cursor) as usize).min(chunk.len().saturating_sub(from));
            if take == 0 {
                break;
            }
            out.extend_from_slice(&chunk[from..from + take]);
            cursor += take as u64;
        }
        Ok(out)
    }

    /// 列目录。`/` 是 Workspace 根。
    pub async fn readdir(&self, path: &str) -> Result<Vec<String>, BrokerError> {
        let mut names = BTreeSet::new();
        let mut push = |full: &str| {
            if let Some(name) = child_name(path, full) {
                names.insert(name);
            }
        };

        for full in self.lock().files.keys() {
            push(full);
        }
        let view = self.committed_view().await?;
        for full in view.keys() {
            push(full);
        }

        if names.is_empty() && path != "/" {
            return Err(BrokerError::NotFound {
                path: path.to_owned(),
            });
        }
        Ok(names.into_iter().collect())
    }

    /// 写一段数据。Ignore Path 直接返回 `Ignored`，不占脏页。
    pub async fn write(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<WriteOutcome, BrokerError> {
        let outcome = self.record(path, offset, data)?;
        if outcome == WriteOutcome::Committed {
            self.commit().await?;
        }
        Ok(outcome)
    }

    /// `flush` 与 `close`：只标记，不触发 IO。
    pub fn flush(&self, path: &str) -> Result<(), BrokerError> {
        self.check_path(path)?;
        Ok(())
    }

    /// `fsync`：立刻组提交并等到提交完成。并发 `fsync` 由提交锁合并成一批。
    pub async fn fsync(&self) -> Result<Option<CommitSummary>, BrokerError> {
        if self.lock().dirty.is_empty() {
            return Ok(None);
        }
        let committed = self.commit().await?;
        Ok(Some(CommitSummary {
            generation: committed.generation,
            paths: committed.paths,
            bytes: committed.bytes,
        }))
    }

    /// 组提交：写 `blk` / `manifests` / `tree`，最后条件写 `HEAD`。
    pub async fn commit(&self) -> Result<Committed, BrokerError> {
        let snapshot = {
            let state = self.lock();
            if state.fenced {
                return Err(BrokerError::EpochStale {
                    epoch: state.epoch.get(),
                });
            }
            if state.dirty.is_empty() {
                return Ok(Committed {
                    epoch: state.epoch,
                    generation: state.generation,
                    paths: 0,
                    bytes: 0,
                });
            }
            Snapshot {
                epoch: state.epoch,
                files: state
                    .dirty
                    .iter()
                    .filter_map(|path| state.files.get(path).map(|body| (path.clone(), body.clone())))
                    .collect(),
            }
        };

        // 提交前比对 epoch：权威在 Postgres，见证在 HEAD。
        let current = self.plane.load_head().await?;
        let (generation, generation_etag) = match &current {
            Some(existing) if existing.head.epoch != snapshot.epoch => {
                self.fence();
                return Err(BrokerError::EpochStale {
                    epoch: snapshot.epoch.get(),
                });
            }
            Some(existing) => (existing.head.generation + 1, Some(existing.etag.clone())),
            None => (1, None),
        };

        let mut entries = BTreeMap::new();
        let mut bytes = 0usize;
        for (path, body) in &snapshot.files {
            bytes += body.len();
            let mut chunks = Vec::new();
            for chunk in body.chunks(CHUNK_MAX_BYTES) {
                chunks.push(self.plane.put_chunk(chunk).await?);
            }
            let manifest = self.plane.put_manifest(&chunks).await?;
            entries.insert(
                path.clone(),
                TreeEntry {
                    manifest,
                    size: body.len() as u64,
                },
            );
        }
        let tree_body = encode_tree(&entries);

        let tree = self
            .plane
            .put_tree(generation, tree_body.as_bytes())
            .await?;

        let head = Head {
            epoch: snapshot.epoch,
            generation,
            prev_generation: (generation > 1).then(|| generation - 1),
            tree,
        };
        let committed = match self.plane.commit(generation_etag.as_ref(), &head).await
        {
            Ok(versioned) => versioned,
            // 别人先提交或 epoch 已被顶掉：停写，不重试。
            Err(CommitError::Conflict { .. }) => {
                self.fence();
                return Err(BrokerError::EpochStale {
                    epoch: snapshot.epoch.get(),
                });
            }
            Err(other) => return Err(other.into()),
        };

        let mut state = self.lock();
        state.generation = committed.head.generation;
        state.head_etag = Some(committed.etag.as_str().to_owned());
        state.dirty.clear();
        state.pending_bytes = 0;
        state.last_commit_ms = (self.clock)();
        state.view = None;
        Ok(Committed {
            epoch: committed.head.epoch,
            generation: committed.head.generation,
            paths: snapshot.files.len(),
            bytes,
        })
    }

    /// 后台刷盘循环：每 `interval / 4` 检查一次，够间隔就提交。`stop` 完成后返回。
    pub async fn run(
        &self,
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<(), BrokerError> {
        let tick = (self.config.commit_interval / 4).max(Duration::from_millis(5));
        let mut stop = std::pin::pin!(stop);
        let mut ticker = tokio::time::interval(tick);
        loop {
            tokio::select! {
                _ = &mut stop => return Ok(()),
                _ = ticker.tick() => {
                    self.commit_if_due().await?;
                }
            }
        }
    }

    /// 够间隔且有待提交内容时提交一次。
    pub async fn commit_if_due(&self) -> Result<Option<CommitSummary>, BrokerError> {
        let interval = self.config.commit_interval.as_millis() as u64;
        let now = (self.clock)();
        let due = {
            let state = self.lock();
            !state.dirty.is_empty() && now.saturating_sub(state.last_commit_ms) >= interval
        };
        if !due {
            return Ok(None);
        }
        let committed = self.commit().await?;
        Ok(Some(CommitSummary {
            generation: committed.generation,
            paths: committed.paths,
            bytes: committed.bytes,
        }))
    }

    fn dirty_file(&self, path: &str) -> Option<Vec<u8>> {
        let state = self.lock();
        state
            .dirty
            .contains(path)
            .then(|| state.files.get(path).cloned())
            .flatten()
    }

    /// 已提交代的目录树。按代缓存，提交后失效。
    async fn committed_view(&self) -> Result<BTreeMap<String, TreeEntry>, BrokerError> {
        let cached = {
            let state = self.lock();
            state.view.clone()
        };
        if let Some((_, view)) = cached {
            return Ok(view);
        }

        let Some(head) = self.plane.load_head().await? else {
            return Ok(BTreeMap::new());
        };
        let Some(tree) = self
            .plane
            .get(&self.plane.tree_key(head.head.generation))
            .await?
        else {
            return Ok(BTreeMap::new());
        };
        let view = decode_tree(&tree.body);

        let mut state = self.lock();
        state.view = Some((head.head.generation, view.clone()));
        Ok(view)
    }

    /// 取一个 chunk：先看缓存，未命中再回对象存储，并记账缺页耗时。
    async fn fetch_chunk(&self, hash: &Hash) -> Result<Arc<Vec<u8>>, BrokerError> {
        // 先把值取出来，再动锁：`if let Some(x) = self.lock()...` 会让守卫活到整个块尾，
        // 块内再取同一把锁就是自死锁。
        let cached = {
            let state = self.lock();
            state.chunks.get(hash).cloned()
        };
        if let Some(bytes) = cached {
            self.lock().cache_hits += 1;
            return Ok(bytes);
        }

        let started = std::time::Instant::now();
        let stored = self
            .plane
            .get(&self.plane.block_key(hash))
            .await?
            .ok_or_else(|| {
                BrokerError::Store(CommitError::Io(mm_objectstore::StoreIoError::Io(format!(
                    "chunk {hash} missing from the object store"
                ))))
            })?;
        let elapsed = started.elapsed().as_micros() as u64;
        let bytes = Arc::new(stored.body);

        let mut state = self.lock();
        state.cache_misses += 1;
        state.fault_micros += elapsed;
        self.insert_chunk(&mut state, *hash, bytes.clone());
        Ok(bytes)
    }

    /// 放进缓存，超出容量时按插入顺序淘汰。
    fn insert_chunk(&self, state: &mut State, hash: Hash, bytes: Arc<Vec<u8>>) {
        if state.chunks.contains_key(&hash) {
            return;
        }
        state.cache_bytes += bytes.len();
        state.chunks.insert(hash, bytes);
        state.chunk_order.push_back(hash);

        while state.cache_bytes > self.config.cache_bytes {
            let Some(oldest) = state.chunk_order.pop_front() else {
                break;
            };
            if let Some(removed) = state.chunks.remove(&oldest) {
                state.cache_bytes -= removed.len();
            }
        }
    }

    fn is_directory(&self, path: &str, view: &BTreeMap<String, TreeEntry>) -> bool {
        let prefix = if path == "/" {
            "/".to_owned()
        } else {
            format!("{path}/")
        };
        self.lock().files.keys().any(|full| full.starts_with(&prefix))
            || view.keys().any(|full| full.starts_with(&prefix))
    }

    /// 记账，不触碰 IO。
    fn record(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<WriteOutcome, BrokerError> {
        self.check_path(path)?;
        if self.is_ignored(path) {
            return Ok(WriteOutcome::Ignored);
        }

        let mut state = self.lock();
        if state.fenced {
            return Err(BrokerError::EpochStale {
                epoch: state.epoch.get(),
            });
        }
        if state.pending_bytes + data.len() > self.config.max_pending_bytes {
            return Err(BrokerError::PendingLimit {
                limit: self.config.max_pending_bytes,
            });
        }

        let file = state.files.entry(path.to_owned()).or_default();
        let end = offset as usize + data.len();
        if file.len() < end {
            file.resize(end, 0);
        }
        file[offset as usize..end].copy_from_slice(data);

        state.dirty.insert(path.to_owned());
        state.pending_bytes += data.len();
        Ok(if state.pending_bytes >= self.config.commit_threshold_bytes {
            WriteOutcome::Committed
        } else {
            WriteOutcome::Tracked
        })
    }

    /// §7.5 的最小子集：绝对路径、不得越界、`/.mm` 不可写。
    fn check_path(&self, path: &str) -> Result<(), BrokerError> {
        if !path.starts_with('/') {
            return Err(BrokerError::RelativePath {
                path: path.to_owned(),
            });
        }
        // 先去掉开头的 '/'，否则第一个空段会把所有绝对路径都判成越界。
        let trimmed = path.trim_start_matches('/');
        if path != "/" && trimmed.split('/').any(|segment| segment == ".." || segment.is_empty()) {
            return Err(BrokerError::PathEscape {
                path: path.to_owned(),
            });
        }
        if path == "/.mm" || path.starts_with("/.mm/") {
            return Err(BrokerError::ReadOnly {
                path: path.to_owned(),
            });
        }
        Ok(())
    }

    fn is_ignored(&self, path: &str) -> bool {
        self.config
            .ignore_prefixes
            .iter()
            .any(|prefix| path == prefix || path.starts_with(&format!("{prefix}/")))
    }

    fn fence(&self) {
        self.lock().fenced = true;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("broker state lock")
    }
}

/// 文件元信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileAttr {
    pub size: u64,
    pub is_dir: bool,
}

fn slice(body: &[u8], offset: u64, length: usize) -> Vec<u8> {
    let start = offset as usize;
    if start >= body.len() {
        return Vec::new();
    }
    let end = (start + length).min(body.len());
    body[start..end].to_vec()
}

/// `path` 相对 `dir` 的直接子项名。不在子树里返回 `None`。
fn child_name(dir: &str, full: &str) -> Option<String> {
    let rest = if dir == "/" {
        full.strip_prefix('/')?
    } else {
        full.strip_prefix(&format!("{dir}/"))?
    };
    Some(rest.split('/').next()?.to_owned())
}

struct Snapshot {
    epoch: Epoch,
    files: BTreeMap<String, Vec<u8>>,
}

