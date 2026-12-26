//! 音频数据缓存：本地代理 + 磁盘缓存 + 流式下载。
//!
//! 播放前的音源 URL 被改写为本机代理地址；代理首次请求时向源站发起
//! 流式下载，边下载边以 chunked 传输喂给解码器，同时把数据写盘；
//! 下载完成后后续播放直接从本地文件服务（支持 Range），断网也能播。

mod download;
mod metadata;
mod proxy;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::{Mutex, Notify, RwLock, watch};

use serde::Serialize;

use crate::domain::{SongKey, StreamSource};
use crate::model::TrackMetadata;

/// 代理 URL 的路径前缀。
pub(crate) const PROXY_PATH_PREFIX: &str = "/audio/";

/// 本地代理地址（`http://127.0.0.1:<port>/audio/<hash>`）。把它写回 `entry.source`
/// 会让缓存条目指向代理自己：磁盘文件缺失时向自身发 GET，互等到超时。
fn is_local_proxy_url(url: &str) -> bool {
    url.contains(PROXY_PATH_PREFIX)
        && (url.contains("127.0.0.1") || url.contains("localhost") || url.contains("[::1]"))
}

/// 条目没有真实上游源时的不可达占位地址，保证不会被当作可下载源。
fn unreachable_placeholder_source() -> StreamSource {
    StreamSource {
        url: "http://127.0.0.1:1/unreachable.mp3"
            .parse()
            .expect("placeholder url is well-formed"),
        headers: Default::default(),
        expires_at_epoch_ms: None,
    }
}

/// 默认磁盘缓存上限（20 GiB）。
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 20 * 1024 * 1024 * 1024;

/// 默认运行时缓存条目上限；与默认播放池容量保持一致。
pub const DEFAULT_MAX_REGISTRY_ENTRIES: usize = 1000;

#[derive(Clone, Debug)]
pub struct AudioCacheConfig {
    pub enabled: bool,
    /// 缓存根目录；为空时使用系统临时目录。
    pub directory: PathBuf,
    /// 统一播放数据库目录；数据库文件固定为 playback.sqlite3。
    /// 为空时使用系统临时目录下的独立数据目录。
    pub metadata_directory: PathBuf,
    /// 磁盘占用上限，超出后按最近使用时间淘汰完整文件。
    pub max_bytes: u64,
    /// 同时进行的源站下载任务上限。
    pub max_concurrent_downloads: usize,
    /// 源站连接/响应超时。
    pub request_timeout: Duration,
    /// 请求尚未下载完成的位置时，等待下载推进的最长时间。
    pub seek_wait_timeout: Duration,
    /// 注册表条目上限（防止过期条目堆积）。
    pub max_registry_entries: usize,
}

impl Default for AudioCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory: PathBuf::new(),
            metadata_directory: PathBuf::new(),
            max_bytes: DEFAULT_MAX_CACHE_BYTES,
            max_concurrent_downloads: 2,
            request_timeout: Duration::from_secs(15),
            seek_wait_timeout: Duration::from_secs(10),
            max_registry_entries: DEFAULT_MAX_REGISTRY_ENTRIES,
        }
    }
}

/// 运行期可变的缓存限额（容量上限 + 两个超时）。
///
/// 上层通过 [`CacheLiveLimitsProvider`] 在每次下载/淘汰/seek 等待时取最新值：
/// 配置热更新只需让 provider 返回新值，**不重建缓存实例、不断开在播音频流**。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CacheLiveLimits {
    /// 磁盘占用上限（字节）。
    pub max_bytes: u64,
    /// 单次源站请求（响应头/分块）超时。
    pub request_timeout: Duration,
    /// 等待下载推进（seek 到未完成位置）的最长时间。
    pub seek_wait_timeout: Duration,
}

/// 缓存限额提供者：每次使用时调用，返回当前生效值。
pub type CacheLiveLimitsProvider = Arc<dyn Fn() -> CacheLiveLimits + Send + Sync>;

impl AudioCacheConfig {
    /// 由启动配置派生一份静态限额（未注入 provider 时使用）。
    pub(crate) fn default_live_limits(&self) -> CacheLiveLimits {
        CacheLiveLimits {
            max_bytes: self.max_bytes,
            request_timeout: self.request_timeout,
            seek_wait_timeout: self.seek_wait_timeout,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioCacheStats {
    pub enabled: bool,
    pub directory: String,
    pub complete_entries: usize,
    pub complete_bytes: u64,
    pub max_bytes: u64,
    pub active_downloads: usize,
    pub lyrics_entries: usize,
    pub lyrics_bytes: u64,
    pub play_count: u64,
    pub requested_play_count: u64,
    pub pool_play_count: u64,
    pub cache_hit_count: u64,
    pub failure_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioCacheTrackStatus {
    pub source: String,
    pub id: String,
    pub cached: bool,
    pub bytes: Option<u64>,
    pub play_count: u64,
    pub requested_play_count: u64,
    pub pool_play_count: u64,
    pub cache_hit_count: u64,
    pub failure_count: u64,
    pub last_played_at_ms: Option<u64>,
    pub last_failure_code: Option<String>,
}

/// 磁盘缓存歌曲列表中的单条记录（数据来自元数据索引）。
///
/// 对账登记的孤儿完整文件尚无身份信息，此时 source/id/title/artists/
/// album/durationMs 均为 None，前端展示为「未知缓存」。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedTrackInfo {
    /// 缓存键哈希（source:id 的 md5），也是磁盘文件名与索引主键。
    pub hash: String,
    pub source: Option<String>,
    pub id: Option<String>,
    pub title: Option<String>,
    pub artists: Option<Vec<String>>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    /// 完整文件字节数（未完整时为 0）。
    pub bytes: u64,
    /// 音频完整文件是否已落盘。
    pub complete: bool,
    /// 首次登记缓存的时间（Unix 毫秒）。
    pub cached_at_ms: u64,
    /// 最近使用时间（Unix 毫秒）。
    pub last_used_at_ms: u64,
    pub play_count: u64,
    pub requested_play_count: u64,
    pub pool_play_count: u64,
    pub cache_hit_count: u64,
    pub failure_count: u64,
    pub last_played_at_ms: Option<u64>,
    pub last_failure_code: Option<String>,
    pub downloaded_at_ms: Option<u64>,
}

/// 磁盘缓存歌曲列表的排序键。HTTP 查询参数与 SQL 列的白名单映射，
/// 避免把外部输入拼进 ORDER BY。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheTrackSortKey {
    /// 最近使用（updated_at），默认。
    #[default]
    LastUsed,
    PlayCount,
    /// 点歌触发的播放次数。
    RequestedPlayCount,
    CacheHitCount,
    FailureCount,
    Bytes,
}

impl CacheTrackSortKey {
    pub(crate) fn column(self) -> &'static str {
        match self {
            Self::LastUsed => "updated_at",
            Self::PlayCount => "play_count",
            Self::RequestedPlayCount => "requested_play_count",
            Self::CacheHitCount => "cache_hit_count",
            Self::FailureCount => "failure_count",
            Self::Bytes => "bytes",
        }
    }
}

/// 磁盘缓存歌曲分页结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedTrackPage {
    /// 缓存歌曲总条数（与 offset/limit 无关）。
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub tracks: Vec<CachedTrackInfo>,
}

impl CachedTrackPage {
    /// 空页：缓存未启用或查询失败时使用，保留请求的分页参数。
    pub fn empty(offset: usize, limit: usize) -> Self {
        Self {
            total: 0,
            offset,
            limit,
            tracks: Vec::new(),
        }
    }
}

pub(crate) fn cache_file_name(hash: &str, complete: bool) -> String {
    if complete {
        format!("{hash}.complete")
    } else {
        format!("{hash}.part")
    }
}

/// 缓存文件的两个阶段：下载中的 `.part` 与已完成 `.complete`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheFileStage {
    Part,
    Complete,
}

/// 严格识别缓存文件名：32 位小写十六进制（`cache_key_hash` 的 md5 输出）+ 阶段后缀。
///
/// 缓存目录来自用户可配置的 `playback.audio_cache.directory`，可能直接指向
/// 用户目录（甚至在磁盘根目录）。启动清理与容量淘汰**只能**删除本模块生成
/// 的文件，绝不能按 `.part`/`.complete` 后缀误删用户文件。
fn cache_file_stage(name: &str) -> Option<(&str, CacheFileStage)> {
    let (stem, suffix) = name.rsplit_once('.')?;
    let stage = match suffix {
        "part" => CacheFileStage::Part,
        "complete" => CacheFileStage::Complete,
        _ => return None,
    };
    if stem.len() != 32
        || !stem
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((stem, stage))
}

/// 记一条 debug：目录里出现了形如缓存文件、但文件名不是本缓存生成的条目。
///
/// 只在后缀匹配 `.part`/`.complete` 时记录，避免对用户目录中的无关文件刷日志。
fn log_skipped_cache_candidate(name: &str, action: &str) {
    if name.ends_with(".part") || name.ends_with(".complete") {
        log::debug!("跳过非缓存命名的文件（仅处理 32 位小写 hex 文件名）: {name}, {action}");
    }
}

pub(crate) fn cache_key_hash(key: &SongKey) -> String {
    let digest = md5::compute(format!("{}:{}", key.source, key.id));
    format!("{digest:x}")
}

/// 下载进度句柄：供代理等待数据推进。
#[derive(Clone)]
pub(crate) struct DownloadHandle {
    /// 下载任务身份令牌；状态被替换后旧任务不得再更新新条目。
    pub(crate) token: Arc<()>,
    pub(crate) ready: Arc<Notify>,
    pub(crate) bytes: Arc<AtomicUsize>,
    pub(crate) failed: Arc<AtomicBool>,
    /// 下载任务结束（成功或失败）后置位，避免等待方在最后一块数据后挂到超时。
    pub(crate) finished: Arc<AtomicBool>,
}

#[derive(Clone)]
enum EntryState {
    /// 已注册但尚未开始下载。
    Idle,
    /// 下载进行中；`failed` 置位表示下载失败可重试。
    Downloading(DownloadHandle),
    /// 文件完整可用。
    Complete { bytes: u64 },
}

pub(crate) struct Entry {
    source: StreamSource,
    file: PathBuf,
    state: EntryState,
    last_used: Instant,
}

/// 音频缓存门面：持有本地代理服务器与磁盘缓存状态。
#[derive(Clone)]
pub struct AudioCache {
    inner: Arc<CacheInner>,
}

pub(crate) struct CacheInner {
    pub(crate) config: AudioCacheConfig,
    /// 容量/超时的运行期最新值（每次下载/淘汰/seek 时调用，不缓存）。
    pub(crate) limits: CacheLiveLimitsProvider,
    pub(crate) port: std::sync::atomic::AtomicU16,
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) entries: RwLock<HashMap<String, Entry>>,
    pub(crate) client: reqwest::Client,
    pub(crate) active_downloads: Arc<AtomicUsize>,
    pub(crate) downloaded_bytes: Arc<AtomicUsize>,
    /// 并发下载槽位：限制同时进行的源站下载任务数（点播与预取的共享上限）。
    pub(crate) download_slots: Arc<tokio::sync::Semaphore>,
    /// 预取专用名额：只占共享槽位的一部分，保证点播永远能立即拿到空槽。
    ///
    /// 预取绝不会排进 [`Self::download_slots`] 的等待队列：拿不到空槽就直接
    /// 让位（见 `download::run_download`），否则预热会饿死点播——代理已经写出
    /// `200`，客户端却只能等到 `seek_wait_timeout` 后断流。
    pub(crate) prefetch_slots: Arc<tokio::sync::Semaphore>,
    /// SQLite 元数据索引（曲目身份/完整状态/歌词正文）。
    metadata_store: Arc<std::sync::Mutex<metadata::MetadataStore>>,
    /// 串行化容量淘汰，避免并发扫描并重复删除同一批文件。
    trim_lock: Mutex<()>,
}

/// 获取元数据存储锁；被 panic 污染时恢复使用，保证缓存功能不受影响。
/// 异步路径不得直接调用（SQLite 会阻塞 runtime），须经 `spawn_blocking`。
fn lock_metadata_store(
    store: &Arc<std::sync::Mutex<metadata::MetadataStore>>,
) -> std::sync::MutexGuard<'_, metadata::MetadataStore> {
    store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn inner_concurrency(configured: usize) -> usize {
    if configured == 0 { 1 } else { configured }
}

/// 预取名额：共享并发上限中预留至少 1 个点播槽位。
///
/// `max_concurrent_downloads == 1` 时预取名额为 0：单槽位下预取会让点播
/// 排队饥饿，因此预取整体让位于点播（播放时再按需下载）。
fn prefetch_concurrency(download_slots: usize) -> usize {
    download_slots.saturating_sub(1)
}

/// 注册表容量淘汰：超出上限时按最近使用移除非下载条目。
/// 下载中条目持有代理等待方与任务身份，绝不能因容量被移除；
/// 全部条目均在下载时允许暂时超限，下载结束后后续注册再收敛。
fn enforce_registry_limit(entries: &mut HashMap<String, Entry>, max_entries: usize) {
    while entries.len() > max_entries {
        let oldest = entries
            .iter()
            .filter(|(_, entry)| !matches!(entry.state, EntryState::Downloading(_)))
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(hash, _)| hash.clone());
        if let Some(oldest) = oldest {
            entries.remove(&oldest);
        } else {
            break;
        }
    }
}

/// 构造本地代理地址的音源（代理 URL + 空请求头）。
fn local_proxy_stream(
    inner: &CacheInner,
    hash: &str,
    expires_at_epoch_ms: Option<u64>,
) -> StreamSource {
    let url = format!(
        "http://127.0.0.1:{}{}{}",
        inner.port.load(Ordering::SeqCst),
        PROXY_PATH_PREFIX,
        hash
    )
    .parse()
    .expect("local proxy url is well-formed");
    StreamSource {
        url,
        headers: Default::default(),
        expires_at_epoch_ms,
    }
}

impl AudioCache {
    /// 当前生效的限额（读取注入的 provider；测试与诊断用）。
    pub fn live_limits(&self) -> CacheLiveLimits {
        (self.inner.limits)()
    }

    /// 启动本地代理服务器（监听 127.0.0.1 随机端口）并加载已有缓存。
    pub async fn spawn(config: AudioCacheConfig) -> Result<Self, CacheError> {
        Self::spawn_with_limits(config, None).await
    }

    /// 同 [`Self::spawn`]，但可注入运行期限额提供者（见 [`CacheLiveLimits`]）。
    pub async fn spawn_with_limits(
        mut config: AudioCacheConfig,
        limits: Option<CacheLiveLimitsProvider>,
    ) -> Result<Self, CacheError> {
        let limits = limits.unwrap_or_else(|| {
            let snapshot = config.default_live_limits();
            Arc::new(move || snapshot)
        });
        // 空目录解析为系统临时目录，并回写配置：后续文件路径与容量回收都以解析后的目录为准。
        let directory = if config.directory.as_os_str().is_empty() {
            std::env::temp_dir().join("miliastra-audio-cache")
        } else {
            config.directory.clone()
        };
        config.directory = directory.clone();
        // 统一播放数据库目录默认放在系统临时目录下的独立数据目录。
        // 音频容量淘汰只扫描缓存目录，不会触碰数据库。
        let metadata_directory = if config.metadata_directory.as_os_str().is_empty() {
            std::env::temp_dir().join("miliastra-playback-data")
        } else {
            config.metadata_directory.clone()
        };
        config.metadata_directory = metadata_directory.clone();
        let metadata = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&directory)
                .map_err(|error| CacheError::Io(format!("创建音频缓存目录失败: {error}")))?;
            // 打开（或创建）元数据数据库：启动期 open/schema 错误直接失败。
            metadata::MetadataStore::open(&metadata_directory)
                .map_err(|error| CacheError::Metadata(error.to_string()))
        })
        .await
        .map_err(|error| CacheError::Io(format!("初始化音频缓存任务失败: {error}")))??;
        let client = reqwest::Client::builder()
            .connect_timeout(config.request_timeout)
            // 保留平台指定的 Referer，避免重定向时被上一跳带签名的 URL 覆盖。
            .referer(false)
            .build()
            .map_err(|error| CacheError::Io(format!("构建下载客户端失败: {error}")))?;
        let (shutdown, shutdown_rx) = watch::channel(false);
        let download_slots = inner_concurrency(config.max_concurrent_downloads);
        let inner = Arc::new(CacheInner {
            config,
            limits,
            port: std::sync::atomic::AtomicU16::new(0),
            shutdown,
            entries: RwLock::new(HashMap::new()),
            client,
            active_downloads: Arc::new(AtomicUsize::new(0)),
            downloaded_bytes: Arc::new(AtomicUsize::new(0)),
            download_slots: Arc::new(tokio::sync::Semaphore::new(download_slots)),
            prefetch_slots: Arc::new(tokio::sync::Semaphore::new(prefetch_concurrency(
                download_slots,
            ))),
            metadata_store: Arc::new(std::sync::Mutex::new(metadata)),
            trim_lock: Mutex::new(()),
        });
        let port = proxy::spawn_proxy_server(inner.clone(), shutdown_rx).await?;
        inner.port.store(port, Ordering::SeqCst);
        // 启动时清理上次运行残留的半成品，再做 DB 与磁盘的双向对账；
        // 文件扫描和 SQLite 操作全部放入阻塞线程池。
        let reconcile_inner = inner.clone();
        let complete_bytes = tokio::task::spawn_blocking(move || {
            cleanup_partial_files(&reconcile_inner)?;
            Ok::<_, CacheError>(reconcile_metadata(&reconcile_inner))
        })
        .await
        .map_err(|error| CacheError::Io(format!("音频缓存对账任务失败: {error}")))??;
        inner
            .downloaded_bytes
            .store(complete_bytes as usize, Ordering::SeqCst);
        let startup_max_bytes = (inner.limits)().max_bytes;
        trim_cache(inner.clone(), startup_max_bytes).await;
        Ok(Self { inner })
    }

    /// 把音源改写为本机代理地址并注册缓存条目；曲目元数据（若有）随
    /// 注册一并 upsert 进元数据索引。索引失败只 warning，不影响播放。
    pub async fn rewrite(
        &self,
        key: &SongKey,
        metadata: Option<&TrackMetadata>,
        locator: Option<&crate::ResolverLocator>,
        stream: StreamSource,
    ) -> StreamSource {
        let inner = &self.inner;
        if !inner.config.enabled {
            return stream;
        }
        let hash = cache_key_hash(key);
        // 登记必须先于下载完整状态写入，避免并发时 mark_complete 找不到曲目行；
        // SQLite 在阻塞线程池执行，不占用异步 runtime。
        {
            let store = inner.metadata_store.clone();
            let key = key.clone();
            let metadata = metadata.cloned();
            let locator = locator.map(|value| value.clone());
            let _ = tokio::task::spawn_blocking(move || {
                let store = lock_metadata_store(&store);
                if let Err(error) = store.upsert_track(&key, metadata.as_ref(), locator.as_ref()) {
                    log::warn!("音频缓存元数据登记失败: {error}");
                }
            })
            .await;
        }
        {
            let mut entries = inner.entries.write().await;
            let file = inner.config.directory.join(cache_file_name(&hash, false));
            entries
                .entry(hash.clone())
                .and_modify(|entry| {
                    // 不把本地代理地址写回 source：否则条目自指，磁盘文件缺失时死等。
                    if !is_local_proxy_url(stream.url.as_str()) {
                        entry.source = stream.clone();
                    }
                    entry.last_used = Instant::now();
                })
                .or_insert_with(|| Entry {
                    source: if is_local_proxy_url(stream.url.as_str()) {
                        unreachable_placeholder_source()
                    } else {
                        stream.clone()
                    },
                    file,
                    state: EntryState::Idle,
                    last_used: Instant::now(),
                });
            enforce_registry_limit(&mut entries, inner.config.max_registry_entries);
        }
        local_proxy_stream(inner, &hash, stream.expires_at_epoch_ms)
    }

    /// 磁盘已有完整音频文件时直接注册本地代理条目并返回代理音源，
    /// 不访问源站、不要求源 URL 可访问（代理直接服务磁盘文件）。
    /// 未命中（无 `.complete` 文件）返回 None。供播放/预加载在调用
    /// provider resolve 之前优先命中磁盘。
    pub async fn proxy_for_complete(
        &self,
        key: &SongKey,
        metadata: Option<&TrackMetadata>,
    ) -> Option<StreamSource> {
        let inner = &self.inner;
        if !inner.config.enabled {
            return None;
        }
        let hash = cache_key_hash(key);
        // 磁盘无完整文件：交给调用方走网络解析。
        let bytes = complete_file_size(&inner.config.directory, &hash)?;
        // 元数据登记先于条目注册（失败仅 warning，不影响播放）。
        {
            let store = inner.metadata_store.clone();
            let key = key.clone();
            let metadata = metadata.cloned();
            let _ = tokio::task::spawn_blocking(move || {
                let store = lock_metadata_store(&store);
                if let Err(error) = store.upsert_track(&key, metadata.as_ref(), None) {
                    log::warn!("音频缓存元数据登记失败: {error}");
                }
            })
            .await;
        }
        {
            let mut entries = inner.entries.write().await;
            entries
                .entry(hash.clone())
                .and_modify(|entry| {
                    // 已有条目（Idle/下载中/Complete）保持原状态与源地址：
                    // 代理请求时自行命中磁盘或继续下载，不打断进行中的任务。
                    entry.last_used = Instant::now();
                })
                .or_insert_with(|| Entry {
                    // 占位源地址：完整文件存在时代理直接服务磁盘，不会发起下载。
                    source: unreachable_placeholder_source(),
                    file: inner.config.directory.join(cache_file_name(&hash, false)),
                    state: EntryState::Complete { bytes },
                    last_used: Instant::now(),
                });
            enforce_registry_limit(&mut entries, inner.config.max_registry_entries);
        }
        Some(local_proxy_stream(inner, &hash, None))
    }

    /// 停止代理服务器（进程退出时调用）。
    pub async fn shutdown(&self) {
        let _ = self.inner.shutdown.send_replace(true);
    }

    /// 持久化已进入 Playing 的会话；围栏在 SQL 内原子判重。
    pub async fn record_play(
        &self,
        key: &SongKey,
        session: uuid::Uuid,
        generation: u64,
        requested: bool,
    ) {
        let store = self.inner.metadata_store.clone();
        let hash = cache_key_hash(key);
        let session = session.to_string();
        let _ = tokio::task::spawn_blocking(move || {
            let store = lock_metadata_store(&store);
            if let Err(error) = store.record_play(&hash, &session, generation, requested) {
                log::warn!("播放统计写入失败: {error}");
            }
        })
        .await;
    }

    /// 清零单曲统计；保留音频完整状态、曲目身份、元数据与歌词正文。
    pub async fn reset_statistics(&self, key: &SongKey) -> bool {
        let store = self.inner.metadata_store.clone();
        let hash = cache_key_hash(key);
        tokio::task::spawn_blocking(move || {
            let store = lock_metadata_store(&store);
            match store.reset_statistics(&hash) {
                Ok(changed) => changed,
                Err(error) => {
                    log::warn!("播放统计清零失败: {error}");
                    false
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    /// 持久化最终播放失败；调用方负责排除可重试中间态与过期会话。
    pub async fn record_failure(
        &self,
        key: &SongKey,
        session: uuid::Uuid,
        generation: u64,
        code: &str,
    ) {
        let store = self.inner.metadata_store.clone();
        let hash = cache_key_hash(key);
        let session = session.to_string();
        let code = code.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            let store = lock_metadata_store(&store);
            if let Err(error) = store.record_failure(&hash, &session, generation, &code) {
                log::warn!("播放失败统计写入失败: {error}");
            }
        })
        .await;
    }

    /// 删除曲目的缓存条目与磁盘文件（播放解码失败后自愈：下次播放重新下载）。
    /// 下载进行中的任务会被标记失败并自行清理残留。
    /// 即使内存注册表无条目，也会删除磁盘 `.part`/`.complete` 文件与
    /// 元数据数据库记录（含歌词正文）；返回是否实际删除了任何内容。
    pub async fn invalidate(&self, key: &SongKey) -> bool {
        let inner = &self.inner;
        if !inner.config.enabled {
            return false;
        }
        let hash = cache_key_hash(key);
        // 1. 移除内存条目；下载中的任务标记失败并唤醒等待方。
        let removed_entry = {
            let mut entries = inner.entries.write().await;
            match entries.remove(&hash) {
                Some(entry) => {
                    if let EntryState::Downloading(handle) = &entry.state {
                        handle.failed.store(true, Ordering::SeqCst);
                        handle.ready.notify_waiters();
                    }
                    true
                }
                None => false,
            }
        };
        // 2. 文件删除与 SQLite 操作均放入阻塞线程池。
        let directory = inner.config.directory.clone();
        let store = inner.metadata_store.clone();
        let blocking_hash = hash.clone();
        let (removed_part, removed_complete, removed_db, removed_lyrics, complete_bytes) =
            tokio::task::spawn_blocking(move || {
                let part_path = directory.join(cache_file_name(&blocking_hash, false));
                let complete_path = directory.join(cache_file_name(&blocking_hash, true));
                let complete_bytes = std::fs::metadata(&complete_path).ok().map(|m| m.len());
                let removed_part = std::fs::remove_file(&part_path).is_ok();
                let removed_complete = std::fs::remove_file(&complete_path).is_ok();
                let store = lock_metadata_store(&store);
                // 缓存失效只清资产状态，保留播放/失败历史。重试自愈不得抹掉统计。
                let removed_db = match store.clear_complete(&blocking_hash) {
                    Ok(changed) => changed,
                    Err(error) => {
                        log::warn!("音频缓存元数据状态清理失败: {error}");
                        false
                    }
                };
                // 歌词正文存于 SQLite，失效时一并删除。
                let removed_lyrics = store.remove_lyrics(&blocking_hash).unwrap_or(false);
                (
                    removed_part,
                    removed_complete,
                    removed_db,
                    removed_lyrics,
                    complete_bytes,
                )
            })
            .await
            .unwrap_or((false, false, false, false, None));
        if removed_complete && let Some(bytes) = complete_bytes {
            saturating_sub_atomic(&inner.downloaded_bytes, bytes as usize);
        }
        removed_entry || removed_part || removed_complete || removed_lyrics || removed_db
    }

    /// 主动下载曲目音源到缓存（播放成功后的后台预热）。
    /// 条目必须先经 `rewrite` 注册；下载失败静默，条目保持 Idle 等待下次代理请求重试。
    pub async fn prefetch(&self, key: &SongKey) -> bool {
        let inner = &self.inner;
        if !inner.config.enabled {
            return false;
        }
        let hash = cache_key_hash(key);
        match download::start_download(inner, &hash, download::DownloadPriority::Prefetch).await {
            Some(download::DownloadView::Complete { .. })
            | Some(download::DownloadView::InProgress(_)) => true,
            None => false,
        }
    }

    /// 返回缓存统计与指定曲目的完整缓存状态（数据来自元数据索引；
    /// 歌词条目数与字节数由 DB 聚合，不再扫描磁盘）。
    pub fn stats(&self, keys: &[SongKey]) -> (AudioCacheStats, Vec<AudioCacheTrackStatus>) {
        let inner = &self.inner;
        let directory = &inner.config.directory;
        let store = lock_metadata_store(&inner.metadata_store);
        let (stats, statuses) = match store.stats(keys) {
            Ok(result) => result,
            Err(error) => {
                log::warn!("音频缓存统计查询失败: {error}");
                (metadata::MetadataStats::default(), Vec::new())
            }
        };
        let tracks = statuses
            .into_iter()
            .map(|status| AudioCacheTrackStatus {
                source: status.key.source,
                id: status.key.id,
                cached: status.recorded && status.complete,
                bytes: status.bytes,
                play_count: status.play_count,
                requested_play_count: status.requested_play_count,
                pool_play_count: status.pool_play_count,
                cache_hit_count: status.cache_hit_count,
                failure_count: status.failure_count,
                last_played_at_ms: status.last_played_at_ms,
                last_failure_code: status.last_failure_code,
            })
            .collect();
        (
            AudioCacheStats {
                enabled: inner.config.enabled,
                directory: directory.to_string_lossy().into_owned(),
                complete_entries: stats.complete_tracks,
                complete_bytes: stats.complete_bytes,
                max_bytes: (inner.limits)().max_bytes,
                active_downloads: inner.active_downloads.load(Ordering::SeqCst),
                lyrics_entries: stats.lyrics_tracks,
                lyrics_bytes: stats.lyrics_bytes,
                play_count: stats.play_count,
                requested_play_count: stats.requested_play_count,
                pool_play_count: stats.pool_play_count,
                cache_hit_count: stats.cache_hit_count,
                failure_count: stats.failure_count,
            },
            tracks,
        )
    }

    /// 分页查询磁盘缓存歌曲列表（支持排序键与升降序；数据来自元数据索引）。
    /// 缓存未启用或查询失败时返回空页并记录 warning，不中断调用方。
    pub fn cached_tracks(
        &self,
        offset: usize,
        limit: usize,
        sort: CacheTrackSortKey,
        ascending: bool,
    ) -> CachedTrackPage {
        let inner = &self.inner;
        if !inner.config.enabled {
            return CachedTrackPage::empty(offset, limit);
        }
        let store = lock_metadata_store(&inner.metadata_store);
        match store.list_tracks(offset, limit, sort, ascending) {
            Ok((total, records)) => CachedTrackPage {
                total,
                offset,
                limit,
                tracks: records.into_iter().map(cached_track_info).collect(),
            },
            Err(error) => {
                log::warn!("音频缓存歌曲列表查询失败: {error}");
                CachedTrackPage::empty(offset, limit)
            }
        }
    }

    /// AI 曲库检索使用的本地元数据搜索；由运行时在阻塞线程池调用。
    pub(crate) fn search_library(
        &self,
        query: &crate::SearchQuery,
    ) -> Result<Vec<crate::SearchCandidate>, CacheError> {
        if !self.inner.config.enabled {
            return Ok(Vec::new());
        }
        lock_metadata_store(&self.inner.metadata_store)
            .search_library(query)
            .map_err(|error| CacheError::Metadata(error.to_string()))
    }

    /// 读取曲目的缓存歌词（未命中或无歌词缓存返回 None）。
    /// 歌词正文存于 SQLite，读取在阻塞线程池执行。
    pub async fn get_lyrics(&self, key: &SongKey) -> Option<crate::lyrics::TimedLyrics> {
        let inner = &self.inner;
        if !inner.config.enabled {
            return None;
        }
        let hash = cache_key_hash(key);
        let store = inner.metadata_store.clone();
        let json = tokio::task::spawn_blocking(move || {
            let store = lock_metadata_store(&store);
            match store.get_lyrics_json(&hash) {
                Ok(json) => json,
                Err(error) => {
                    log::warn!("音频缓存歌词读取失败: {error}");
                    None
                }
            }
        })
        .await
        .unwrap_or(None)?;
        serde_json::from_slice(&json).ok()
    }

    /// 写入曲目的歌词缓存（跟随音频缓存的启用状态；正文存 SQLite）。
    pub async fn put_lyrics(&self, key: &SongKey, lyrics: &crate::lyrics::TimedLyrics) -> bool {
        let inner = &self.inner;
        if !inner.config.enabled {
            return false;
        }
        let Ok(json) = serde_json::to_vec(lyrics) else {
            return false;
        };
        let hash = cache_key_hash(key);
        let key = key.clone();
        let store = inner.metadata_store.clone();
        // SQLite 在阻塞线程池执行，不阻塞异步 runtime；失败返回 false。
        tokio::task::spawn_blocking(move || {
            let store = lock_metadata_store(&store);
            if let Err(error) = store.upsert_track(&key, None, None) {
                log::warn!("音频缓存歌词曲目登记失败: {error}");
                return false;
            }
            match store.upsert_lyrics(&hash, &json) {
                Ok(()) => true,
                Err(error) => {
                    log::warn!("音频缓存歌词保存失败: {error}");
                    false
                }
            }
        })
        .await
        .unwrap_or(false)
    }
}

/// 把元数据索引记录转换为公开的缓存歌曲信息（秒级时间戳换算为毫秒）。
fn cached_track_info(record: metadata::TrackRecord) -> CachedTrackInfo {
    let metadata = record.metadata.as_ref();
    CachedTrackInfo {
        hash: record.hash,
        source: record.source,
        id: record.id,
        title: metadata.map(|meta| meta.title.clone()),
        artists: metadata.map(|meta| meta.artists.clone()),
        album: metadata.and_then(|meta| meta.album.clone()),
        duration_ms: metadata.and_then(|meta| meta.duration_ms),
        bytes: record.bytes,
        complete: record.complete,
        cached_at_ms: record.created_at_epoch_secs.max(0) as u64 * 1000,
        last_used_at_ms: record.updated_at_epoch_secs.max(0) as u64 * 1000,
        play_count: record.play_count,
        requested_play_count: record.requested_play_count,
        pool_play_count: record.pool_play_count,
        cache_hit_count: record.cache_hit_count,
        failure_count: record.failure_count,
        last_played_at_ms: record.last_played_at_ms,
        last_failure_code: record.last_failure_code,
        downloaded_at_ms: record.downloaded_at_ms,
    }
}

/// 歌词正文存于 SQLite，容量回收仅针对音频文件，无歌词磁盘淘汰。
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("audio cache io error: {0}")]
    Io(String),
    #[error("audio cache metadata error: {0}")]
    Metadata(String),
}

/// 删除上次运行残留的半成品文件。
///
/// 只处理文件名严格匹配 `^[0-9a-f]{32}\.part$` 的残留；缓存目录可能被
/// 配置到用户目录，其它 `*.part` 一律跳过（debug 记录）。
fn cleanup_partial_files(inner: &CacheInner) -> Result<(), CacheError> {
    let Ok(entries) = std::fs::read_dir(&inner.config.directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        match cache_file_stage(name) {
            Some((_, CacheFileStage::Part)) => {
                let _ = std::fs::remove_file(&path);
            }
            Some((_, CacheFileStage::Complete)) => {
                // 完整文件由对账/容量淘汰处理，不在启动清理阶段删除。
            }
            None => log_skipped_cache_candidate(name, "startup_cleanup"),
        }
    }
    Ok(())
}

/// 按最近使用时间淘汰完整缓存文件，直到占用不超上限。
/// 阻塞阶段只做文件与 SQLite 操作并返回已删 hash；随后异步取得注册表锁，
/// 把仍为 Complete 的条目转回 Idle，避免状态继续指向已删除文件。
async fn trim_cache(inner: Arc<CacheInner>, max_bytes: u64) {
    let _trim_guard = inner.trim_lock.lock().await;
    let blocking_inner = inner.clone();
    let removed =
        tokio::task::spawn_blocking(move || trim_cache_blocking(&blocking_inner, max_bytes))
            .await
            .unwrap_or_default();
    if removed.is_empty() {
        return;
    }
    let removed: HashSet<String> = removed.into_iter().collect();
    let mut entries = inner.entries.write().await;
    for (hash, entry) in entries.iter_mut() {
        if removed.contains(hash) && matches!(entry.state, EntryState::Complete { .. }) {
            entry.state = EntryState::Idle;
            // 完整文件已被淘汰：恢复不可达占位源，避免条目仍指向本地代理而形成自指。
            entry.source = unreachable_placeholder_source();
            entry.file = inner.config.directory.join(cache_file_name(hash, false));
        }
    }
}

fn trim_cache_blocking(inner: &CacheInner, max_bytes: u64) -> Vec<String> {
    let mut total = inner.downloaded_bytes.load(Ordering::SeqCst) as u64;
    if total <= max_bytes {
        return Vec::new();
    }
    let mut complete_files: Vec<(PathBuf, u64, u64, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&inner.config.directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // 只淘汰本缓存生成的 `[0-9a-f]{32}.complete`：缓存目录可指向用户目录，
            // 按后缀删除会把用户自己的 `*.complete` 当成缓存清掉。
            let hash = match cache_file_stage(name) {
                Some((hash, CacheFileStage::Complete)) => hash.to_owned(),
                _ => {
                    log_skipped_cache_candidate(name, "trim_cache");
                    continue;
                }
            };
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            complete_files.push((path, metadata.len(), modified, hash));
        }
    }
    complete_files.sort_by_key(|(_, _, modified, _)| *modified);
    let mut removed = Vec::new();
    for (path, size, _, hash) in complete_files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
            saturating_sub_atomic(&inner.downloaded_bytes, size as usize);
            // 只清除音频完整状态，保留曲目身份、元数据和歌词正文。
            removed.push(hash.clone());
            let store = lock_metadata_store(&inner.metadata_store);
            if let Err(error) = store.clear_complete(&hash) {
                log::warn!("音频缓存淘汰后清除完整状态失败: {error}");
            }
        }
    }
    removed
}

fn saturating_sub_atomic(value: &AtomicUsize, amount: usize) {
    let _ = value.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
        Some(current.saturating_sub(amount))
    });
}

/// 启动对账：DB 与磁盘双向校准音频完整状态/大小。
///
/// - DB 有完整记录但磁盘无 `.complete` 文件：清完整状态；
/// - 磁盘有 `.complete` 文件但 DB 无记录：登记无身份记录；
/// - 完整大小一律以磁盘文件为准；
///
/// 歌词正文存于 SQLite，无磁盘文件需要对账。
///
/// SQLite 错误只记录 warning，不影响缓存启动；返回磁盘完整音频总字节数，
/// 供调用方初始化下载量计数。
fn reconcile_metadata(inner: &CacheInner) -> u64 {
    let directory = &inner.config.directory;
    let store = lock_metadata_store(&inner.metadata_store);
    // 磁盘完整文件集合：hash → 实际大小。
    let mut disk_complete: HashMap<String, u64> = HashMap::new();
    let mut total_bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // 与淘汰同口径：只认本缓存生成的 32 位 hex 文件名，避免把用户目录里的
            // 其它 `*.complete` 计入缓存占用、进而触发对真实缓存的误淘汰。
            let Some((hash, CacheFileStage::Complete)) = cache_file_stage(name) else {
                log_skipped_cache_candidate(name, "reconcile");
                continue;
            };
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            if metadata.is_file() {
                let bytes = metadata.len();
                disk_complete.insert(hash.to_owned(), bytes);
                total_bytes = total_bytes.saturating_add(bytes);
            }
        }
    }
    let records = match store.all_tracks() {
        Ok(records) => records,
        Err(error) => {
            log::warn!("音频缓存元数据对账失败（读取曲目记录）: {error}");
            return total_bytes;
        }
    };
    let mut db_hashes: HashSet<&str> = records.iter().map(|record| record.hash.as_str()).collect();
    // 1. DB 记录 vs 磁盘完整文件：文件缺失清完整状态；大小以文件为准刷新。
    for record in &records {
        match disk_complete.get(&record.hash) {
            Some(bytes) => {
                if (!record.complete || record.bytes != *bytes)
                    && let Err(error) = store.mark_complete(&record.hash, *bytes, false)
                {
                    log::warn!("音频缓存对账刷新完整状态失败: {error}");
                }
            }
            None => {
                if record.complete
                    && let Err(error) = store.clear_complete(&record.hash)
                {
                    log::warn!("音频缓存对账清除完整状态失败: {error}");
                }
            }
        }
    }
    // 2. 磁盘孤儿完整文件：DB 无记录则登记（source/id 未知，待 rewrite 补齐）。
    for (hash, bytes) in &disk_complete {
        if !db_hashes.contains(hash.as_str()) {
            match store.insert_unknown_complete(hash, *bytes) {
                Ok(()) => {
                    db_hashes.insert(hash);
                }
                Err(error) => log::warn!("音频缓存对账登记孤儿完整文件失败: {error}"),
            }
        }
    }
    total_bytes
}

/// 完整文件是否已存在于磁盘（供代理命中后直接服务）。
pub(crate) fn complete_file_size(directory: &Path, hash: &str) -> Option<u64> {
    let path = directory.join(cache_file_name(hash, true));
    path.metadata()
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 注入的限额 provider 必须在每次读取时返回最新值（配置热更新路径），
    /// 且不重建缓存实例（同一实例 live_limits 随 provider 变化）。
    #[tokio::test]
    async fn cache_live_limits_provider_is_read_on_every_call() {
        use std::sync::Mutex as StdMutex;
        let shared = Arc::new(StdMutex::new(CacheLiveLimits {
            max_bytes: 1024,
            request_timeout: Duration::from_millis(111),
            seek_wait_timeout: Duration::from_millis(222),
        }));
        let provider = {
            let shared = Arc::clone(&shared);
            Arc::new(move || *shared.lock().unwrap())
        };
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-live-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn_with_limits(
            AudioCacheConfig {
                directory: directory.clone(),
                metadata_directory: directory.join("index"),
                ..Default::default()
            },
            Some(provider),
        )
        .await
        .unwrap();
        assert_eq!(cache.live_limits().max_bytes, 1024);
        assert_eq!(
            cache.live_limits().seek_wait_timeout,
            Duration::from_millis(222)
        );

        // 模拟配置热更新：只改 provider 来源值，不重建实例。
        *shared.lock().unwrap() = CacheLiveLimits {
            max_bytes: 2048,
            request_timeout: Duration::from_millis(333),
            seek_wait_timeout: Duration::from_millis(444),
        };
        assert_eq!(cache.live_limits().max_bytes, 2048);
        assert_eq!(
            cache.live_limits().request_timeout,
            Duration::from_millis(333)
        );
        assert_eq!(
            cache.live_limits().seek_wait_timeout,
            Duration::from_millis(444)
        );
    }

    /// 未注入 provider 时，默认 provider 取启动配置值。
    #[tokio::test]
    async fn cache_without_provider_uses_startup_config_limits() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-static-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            max_bytes: 4096,
            request_timeout: Duration::from_millis(55),
            seek_wait_timeout: Duration::from_millis(66),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(cache.live_limits().max_bytes, 4096);
        assert_eq!(
            cache.live_limits().request_timeout,
            Duration::from_millis(55)
        );
        assert_eq!(
            cache.live_limits().seek_wait_timeout,
            Duration::from_millis(66)
        );
    }

    #[test]
    fn cache_key_hash_is_stable_and_source_scoped() {
        let key_a = SongKey::new("qqmusic", "song-1").unwrap();
        let key_b = SongKey::new("netease", "song-1").unwrap();
        assert_eq!(cache_key_hash(&key_a), cache_key_hash(&key_a));
        assert_ne!(cache_key_hash(&key_a), cache_key_hash(&key_b));
    }

    #[test]
    fn file_names_reflect_stage() {
        assert_eq!(cache_file_name("abc", false), "abc.part");
        assert_eq!(cache_file_name("abc", true), "abc.complete");
    }

    #[tokio::test]
    async fn idle_entry_reuses_disk_complete_file_without_downloading() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            ..Default::default()
        })
        .await
        .unwrap();
        let key = crate::domain::SongKey::new("kugou", "abcdef0123456789").unwrap();
        let hash = cache_key_hash(&key);
        // 注册条目（Idle）。
        cache
            .rewrite(
                &key,
                None,
                None,
                crate::domain::StreamSource {
                    url: "http://127.0.0.1:1/unreachable.mp3".parse().unwrap(),
                    headers: std::collections::BTreeMap::new(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;
        // 磁盘预置上次运行遗留的完整文件。
        let complete_path = directory.join(format!("{hash}.complete"));
        std::fs::write(&complete_path, b"fake-audio-bytes").unwrap();

        // 触发下载判断：应直接命中磁盘（源站不可达也不触发下载）。
        assert!(cache.prefetch(&key).await);
        assert!(complete_path.exists());

        let state = cache
            .inner
            .entries
            .read()
            .await
            .get(&hash)
            .map(|entry| entry.state.clone());
        assert!(matches!(state, Some(EntryState::Complete { .. })));
        cache.shutdown().await;
        drop(cache);
        // Windows 上代理任务和 SQLite 连接可能仍在异步收尾，测试只做尽力清理。
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn proxy_for_complete_serves_disk_file_without_source() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-disk-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            ..Default::default()
        })
        .await
        .unwrap();
        // 磁盘预置完整文件（模拟上次运行遗留；源 URL 不存在）。
        let key = SongKey::new("kugou", "disk-only").unwrap();
        let hash = cache_key_hash(&key);
        let body: Vec<u8> = vec![7u8; 2048];
        std::fs::write(directory.join(format!("{hash}.complete")), &body).unwrap();

        // 未命中：无完整文件时返回 None。
        let missing = SongKey::new("kugou", "missing").unwrap();
        assert!(cache.proxy_for_complete(&missing, None).await.is_none());

        // 命中：直接返回本地代理地址。
        let stream = cache
            .proxy_for_complete(&key, None)
            .await
            .expect("磁盘完整文件应命中");
        assert!(
            stream.url.as_str().starts_with("http://127.0.0.1:"),
            "应返回本地代理地址: {}",
            stream.url
        );

        // 代理直接服务磁盘完整文件（不发起任何源站请求）。
        let data = reqwest::get(stream.url)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&data[..], &body[..]);

        // 条目已注册为 Complete。
        let state = cache
            .inner
            .entries
            .read()
            .await
            .get(&hash)
            .map(|entry| entry.state.clone());
        assert!(matches!(state, Some(EntryState::Complete { .. })));

        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    async fn proxy_fixture(
        redirect: bool,
        response: &'static str,
    ) -> (Option<Vec<u8>>, Option<u64>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = tokio::spawn(async move {
            let mut redirect_pending = redirect;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut lines = BufReader::new(&mut socket).lines();
                let mut headers = Vec::new();
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    headers.push(line.to_ascii_lowercase());
                }
                let reply = if !headers
                    .iter()
                    .any(|h| h == "referer: https://www.bilibili.com/")
                    || !headers.iter().any(|h| h == "user-agent: fixture")
                    || headers.iter().any(|h| h.starts_with("cookie:"))
                {
                    "403 Forbidden\r\nContent-Length: 0\r\n\r\n"
                } else if redirect_pending {
                    "302 Found\r\nLocation: /media.m4s\r\nContent-Length: 0\r\n\r\n"
                } else {
                    response
                };
                socket
                    .write_all(format!("HTTP/1.1 {reply}").as_bytes())
                    .await
                    .unwrap();
                if !reply.starts_with("302 ") {
                    break;
                }
                redirect_pending = false;
            }
        });
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-http-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            ..Default::default()
        })
        .await
        .unwrap();
        let key = SongKey::new("bilibili", "fixture").unwrap();
        let stream = cache
            .rewrite(
                &key,
                None,
                None,
                StreamSource {
                    url: format!("http://{address}/start?example=placeholder")
                        .parse()
                        .unwrap(),
                    headers: [
                        ("Referer".into(), "https://www.bilibili.com/".into()),
                        ("User-Agent".into(), "fixture".into()),
                    ]
                    .into(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;
        let body = match reqwest::get(stream.url).await {
            Ok(response) => Some(response.bytes().await.unwrap().to_vec()),
            Err(_) => None,
        };
        tokio::time::timeout(Duration::from_secs(3), origin)
            .await
            .unwrap()
            .unwrap();
        let size = complete_file_size(&directory, &cache_key_hash(&key));
        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
        (body, size)
    }

    #[tokio::test]
    async fn cache_redirect_preserves_provider_headers() {
        let result = proxy_fixture(true, "200 OK\r\nContent-Length: 4\r\n\r\ndata").await;
        assert_eq!(result, (Some(b"data".to_vec()), Some(4)));
    }

    #[tokio::test]
    async fn cache_accepts_full_source_range() {
        let result = proxy_fixture(
            false,
            "206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\n\r\ndata",
        )
        .await;
        assert_eq!(result, (Some(b"data".to_vec()), Some(4)));
    }

    #[tokio::test]
    async fn cache_rejects_partial_source_and_forbidden_response() {
        for reply in [
            "403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            "206 Partial Content\r\nContent-Length: 4\r\n\r\ndata",
            "206 Partial Content\r\nContent-Range: bytes 4-7/8\r\nContent-Length: 4\r\n\r\ndata",
            "206 Partial Content\r\nContent-Range: bytes 0-3/8\r\nContent-Length: 4\r\n\r\ndata",
        ] {
            assert_eq!(proxy_fixture(false, reply).await, (None, None));
        }
    }

    #[tokio::test]
    async fn proxy_does_not_finish_chunked_response_after_truncated_source() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let source_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_address = source_listener.local_addr().unwrap();
        // 先发足 64 KiB 再截断：代理因此能拿到首块数据并写出 `200 chunked` 响应头，
        // 用例走「边下边播中途断流」这条主路径，而不是在源站快速失败时退化成
        // 「代理不写响应头」的连接层错误。`Content-Length` 仍声明得比实际发送量大，
        // 所以源站依旧是截断的（不能改成发完整 body，否则测不到截断）。
        let source_body = vec![0x5a_u8; 64 * 1024];
        let declared_length = source_body.len() + 4096;
        // 由用例控制掐断时机：代理已经回包之后再让源站断开，消除调度抖动。
        let (close_source, wait_close) = tokio::sync::oneshot::channel::<()>();
        let source = tokio::spawn(async move {
            let (mut stream, _) = source_listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared_length}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(&source_body).await.unwrap();
            stream.flush().await.unwrap();
            let _ = wait_close.await;
            let _ = stream.shutdown().await;
        });

        let directory = std::env::temp_dir().join(format!(
            "miliastra-cache-truncated-{}",
            uuid::Uuid::new_v4()
        ));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            request_timeout: Duration::from_secs(2),
            seek_wait_timeout: Duration::from_secs(2),
            ..Default::default()
        })
        .await
        .unwrap();
        let key = SongKey::new("kugou", "truncated-source").unwrap();
        let proxy_stream = cache
            .rewrite(
                &key,
                None,
                None,
                StreamSource {
                    url: format!("http://{source_address}/audio").parse().unwrap(),
                    headers: Default::default(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;

        match reqwest::get(proxy_stream.url).await {
            Ok(response) => {
                let status = response.status();
                // 代理已回包，此刻再让源站截断。
                let _ = close_source.send(());
                // 两种形态都满足「不得把截断源当成干净的 chunked EOF」：
                // - 代理已写出 `200 chunked`：响应体必须在流中途报错；
                // - 代理未写响应头（显式 503 或连接层直接失败）：调用方看到的是
                //   明确的失败，同样不是「干净结束」。
                if status.is_success() {
                    assert!(
                        response.bytes().await.is_err(),
                        "proxy must not mark a truncated source as a clean chunked EOF"
                    );
                }
            }
            // 连接层就明确失败（新逻辑在写响应头之前判定源站失败）：
            Err(_) => {
                let _ = close_source.send(());
            }
        }
        source.await.unwrap();

        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn trim_resets_complete_entry_and_preserves_identity_and_lyrics() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-trim-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            max_bytes: 1024,
            ..Default::default()
        })
        .await
        .unwrap();
        let key = SongKey::new("kugou", "trim-song").unwrap();
        let hash = cache_key_hash(&key);
        cache
            .rewrite(
                &key,
                None,
                None,
                StreamSource {
                    url: "http://127.0.0.1:1/unreachable.mp3".parse().unwrap(),
                    headers: Default::default(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;
        let lyrics_json = b"lyrics";
        let complete_path = directory.join(cache_file_name(&hash, true));
        std::fs::write(&complete_path, vec![1u8; 2048]).unwrap();
        {
            let mut entries = cache.inner.entries.write().await;
            entries.get_mut(&hash).unwrap().state = EntryState::Complete { bytes: 2048 };
        }
        cache.inner.downloaded_bytes.store(2048, Ordering::SeqCst);
        {
            let store = lock_metadata_store(&cache.inner.metadata_store);
            store.mark_complete(&hash, 2048, true).unwrap();
            store.upsert_lyrics(&hash, lyrics_json).unwrap();
        }

        trim_cache(cache.inner.clone(), 1024).await;

        assert!(!complete_path.exists());
        assert!(matches!(
            cache.inner.entries.read().await.get(&hash).unwrap().state,
            EntryState::Idle
        ));
        {
            let store = lock_metadata_store(&cache.inner.metadata_store);
            let record = store.track(&hash).unwrap().unwrap();
            assert_eq!(record.source.as_deref(), Some("kugou"));
            assert!(!record.complete);
            // 歌词正文存于 SQLite，容量淘汰不影响。
            assert_eq!(
                store.get_lyrics_json(&hash).unwrap().as_deref(),
                Some(lyrics_json.as_slice())
            );
        }
        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 回归（B17-P1-2）：缓存目录可被配置到用户目录，清理只能删本模块生成的文件。
    #[tokio::test]
    async fn cleanup_only_removes_cache_owned_partial_files() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-cleanup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let owned_hash = cache_key_hash(&SongKey::new("kugou", "owned").unwrap());
        let owned_part = directory.join(cache_file_name(&owned_hash, false));
        std::fs::write(&owned_part, b"stale").unwrap();
        // 用户目录里的同名后缀文件：绝不能被清理。
        let user_part = directory.join("notes.part");
        let user_complete = directory.join("backup.complete");
        let uppercase_part = directory.join(format!("{}.part", owned_hash.to_uppercase()));
        let short_hex_part = directory.join("abc123.part");
        for path in [&user_part, &user_complete, &uppercase_part, &short_hex_part] {
            std::fs::write(path, b"user data").unwrap();
        }

        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            ..Default::default()
        })
        .await
        .unwrap();

        assert!(
            !owned_part.exists(),
            "本缓存的残留 .part 必须在启动清理时删除"
        );
        for path in [&user_part, &user_complete, &uppercase_part, &short_hex_part] {
            assert!(
                path.exists(),
                "非缓存命名的文件不得被删除: {}",
                path.display()
            );
        }

        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn cache_file_stage_requires_exactly_32_lowercase_hex_chars() {
        assert_eq!(
            cache_file_stage("0123456789abcdef0123456789abcdef.part"),
            Some(("0123456789abcdef0123456789abcdef", CacheFileStage::Part))
        );
        assert_eq!(
            cache_file_stage("0123456789abcdef0123456789abcdef.complete"),
            Some(("0123456789abcdef0123456789abcdef", CacheFileStage::Complete))
        );
        // 大小写不一致、长度不符、非 hex、无后缀、其它后缀：全部拒绝。
        assert_eq!(
            cache_file_stage("0123456789ABCDEF0123456789abcdef.part"),
            None
        );
        assert_eq!(
            cache_file_stage("0123456789abcdef0123456789abcde.part"),
            None
        );
        assert_eq!(
            cache_file_stage("0123456789abcdef0123456789abcdefg.part"),
            None
        );
        assert_eq!(cache_file_stage("0123456789abcdef0123456789abcdef"), None);
        assert_eq!(cache_file_stage("notes.part"), None);
        assert_eq!(
            cache_file_stage("0123456789abcdef0123456789abcdef.tmp"),
            None
        );
    }

    #[tokio::test]
    async fn trim_never_deletes_files_that_are_not_cache_files() {
        let directory = std::env::temp_dir().join(format!(
            "miliastra-cache-trim-guard-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            max_bytes: 16,
            ..Default::default()
        })
        .await
        .unwrap();
        // 用户文件：后缀相同但不是 32 位 hex 文件名。
        let user_complete = directory.join("user-backup.complete");
        std::fs::write(&user_complete, vec![9u8; 4096]).unwrap();
        // 本缓存的真实条目，应当被淘汰。
        let key = SongKey::new("kugou", "trim-guard").unwrap();
        let hash = cache_key_hash(&key);
        let owned_complete = directory.join(cache_file_name(&hash, true));
        std::fs::write(&owned_complete, vec![1u8; 4096]).unwrap();
        // 人为抬高统计占用，触发淘汰。
        cache.inner.downloaded_bytes.store(4096, Ordering::SeqCst);

        trim_cache(cache.inner.clone(), 16).await;

        assert!(
            user_complete.exists(),
            "淘汰不得删除非缓存命名的 .complete 文件"
        );
        assert!(!owned_complete.exists(), "本缓存的完整文件应被淘汰");

        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 回归（B17-P1-1）：预取名额耗尽时不占位、点播仍能立即拿到槽位。
    #[tokio::test]
    async fn prefetch_yields_so_on_demand_downloads_never_starve() {
        // 2 个共享槽位 → 预取上限 1：另一个槽位永远留给点播。
        assert_eq!(prefetch_concurrency(2), 1);
        assert_eq!(prefetch_concurrency(1), 0);
        assert_eq!(prefetch_concurrency(8), 7);

        let directory = std::env::temp_dir().join(format!(
            "miliastra-cache-prefetch-slots-{}",
            uuid::Uuid::new_v4()
        ));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            max_concurrent_downloads: 2,
            request_timeout: Duration::from_millis(200),
            seek_wait_timeout: Duration::from_millis(200),
            ..Default::default()
        })
        .await
        .unwrap();

        // 预取名额占满：后续预取必须直接放弃（不创建 Downloading 占位）。
        let first = cache.inner.prefetch_slots.clone().try_acquire_owned();
        assert!(first.is_ok(), "第一个预取应能拿到名额");
        let prefetch_key = SongKey::new("kugou", "prefetch-blocked").unwrap();
        cache
            .rewrite(
                &prefetch_key,
                None,
                None,
                StreamSource {
                    url: "http://127.0.0.1:1/unreachable.mp3".parse().unwrap(),
                    headers: Default::default(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;
        assert!(
            !cache.prefetch(&prefetch_key).await,
            "预取名额耗尽时必须直接让位，而不是排队或占位"
        );
        let hash = cache_key_hash(&prefetch_key);
        assert!(
            matches!(
                cache
                    .inner
                    .entries
                    .read()
                    .await
                    .get(&hash)
                    .map(|e| &e.state),
                Some(EntryState::Idle)
            ),
            "放弃的预取不得留下 Downloading 占位"
        );

        // 点播仍能拿到共享槽位（预取未占用等待队列）。
        let on_demand = cache.inner.download_slots.clone().try_acquire_owned();
        assert!(on_demand.is_ok(), "点播必须能立即拿到下载槽位");

        drop(first);
        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 回归（B17-P1-1）：点播在等待窗口内拿不到数据（槽位饱和）时，代理必须
    /// 在写出响应头之前回 503 + Retry-After，而不是先 200 再断流。
    #[tokio::test]
    async fn proxy_returns_503_when_the_download_never_produces_bytes() {
        let directory = std::env::temp_dir().join(format!(
            "miliastra-cache-proxy-503-{}",
            uuid::Uuid::new_v4()
        ));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            max_concurrent_downloads: 1,
            request_timeout: Duration::from_millis(500),
            seek_wait_timeout: Duration::from_millis(150),
            ..Default::default()
        })
        .await
        .unwrap();
        // 占满唯一的下载槽位：点播只能排队，等待窗口内不会产出任何字节。
        let held = cache
            .inner
            .download_slots
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let key = SongKey::new("kugou", "starved-source").unwrap();
        let proxy_stream = cache
            .rewrite(
                &key,
                None,
                None,
                StreamSource {
                    url: "http://127.0.0.1:1/starved.mp3".parse().unwrap(),
                    headers: Default::default(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;

        let response = reqwest::get(proxy_stream.url).await.unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            "拿不到下载槽位时必须返回 503（而不是 200 后等到超时断流）"
        );
        assert!(
            response
                .headers()
                .contains_key(reqwest::header::RETRY_AFTER),
            "503 必须带 Retry-After"
        );

        drop(held);
        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 源站失败（而非排队饥饿）时保持既有语义：不写响应头，客户端看到连接错误，
    /// 绝不能被当作干净的 chunked EOF。
    #[tokio::test]
    async fn proxy_reports_source_failure_without_a_response_head() {
        let directory = std::env::temp_dir().join(format!(
            "miliastra-cache-proxy-source-fail-{}",
            uuid::Uuid::new_v4()
        ));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            request_timeout: Duration::from_millis(200),
            seek_wait_timeout: Duration::from_millis(500),
            ..Default::default()
        })
        .await
        .unwrap();
        let key = SongKey::new("kugou", "unavailable-source").unwrap();
        let proxy_stream = cache
            .rewrite(
                &key,
                None,
                None,
                StreamSource {
                    // 端口 1 不可达：下载必然失败。
                    url: "http://127.0.0.1:1/unavailable.mp3".parse().unwrap(),
                    headers: Default::default(),
                    expires_at_epoch_ms: None,
                },
            )
            .await;

        let response = reqwest::get(proxy_stream.url).await;
        assert!(
            response.is_err(),
            "源站失败时不得返回任何响应头（否则会被当成干净的 EOF）"
        );

        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn registry_limit_never_evicts_downloading_entries() {
        let directory =
            std::env::temp_dir().join(format!("miliastra-cache-registry-{}", uuid::Uuid::new_v4()));
        let cache = AudioCache::spawn(AudioCacheConfig {
            directory: directory.clone(),
            metadata_directory: directory.join("index"),
            max_registry_entries: 1,
            ..Default::default()
        })
        .await
        .unwrap();
        let first = SongKey::new("kugou", "downloading").unwrap();
        let first_hash = cache_key_hash(&first);
        let source = StreamSource {
            url: "http://127.0.0.1:1/audio".parse().unwrap(),
            headers: Default::default(),
            expires_at_epoch_ms: None,
        };
        cache.rewrite(&first, None, None, source.clone()).await;
        {
            let mut entries = cache.inner.entries.write().await;
            entries.get_mut(&first_hash).unwrap().state = EntryState::Downloading(DownloadHandle {
                token: Arc::new(()),
                ready: Arc::new(Notify::new()),
                bytes: Arc::new(AtomicUsize::new(0)),
                failed: Arc::new(AtomicBool::new(false)),
                finished: Arc::new(AtomicBool::new(false)),
            });
        }

        let second = SongKey::new("kugou", "idle").unwrap();
        cache.rewrite(&second, None, None, source).await;
        let entries = cache.inner.entries.read().await;
        assert!(entries.contains_key(&first_hash));
        assert_eq!(entries.len(), 1, "应优先淘汰非下载条目");
        drop(entries);
        cache.shutdown().await;
        drop(cache);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
