//! 源站流式下载：把音频数据写入 `.part` 文件，完成时改名 `.complete`。
//!
//! 下载进度通过 `Notify` 广播，代理服务器据此把已下载部分喂给解码器。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::io::AsyncWriteExt;
use tokio::sync::OwnedSemaphorePermit;

use crate::cache::{
    CacheInner, DownloadHandle, EntryState, cache_file_name, complete_file_size,
    lock_metadata_store, trim_cache,
};

/// 下载请求的来源。点播必须永远优先于预取：代理发出 `200` 后客户端只能等数据，
/// 预热若占满并发槽位会让点播排队到 `seek_wait_timeout` 后断流。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DownloadPriority {
    /// 代理点播触发的下载：可以排队，但队列里绝不出现预取任务。
    OnDemand,
    /// 播放成功后的后台预热：只使用预留之外的槽位，拿不到立即让位。
    Prefetch,
}

/// 开始下载；幂等：已下载中/已完成则直接返回现有句柄。
///
/// 预取在预取名额耗尽时直接返回 `None`（不占位、不排队），因此不会影响点播。
pub(crate) async fn start_download(
    inner: &Arc<CacheInner>,
    hash: &str,
    priority: DownloadPriority,
) -> Option<DownloadView> {
    loop {
        let mut entries = inner.entries.write().await;
        let entry = entries.get_mut(hash)?;
        match &entry.state {
            EntryState::Complete { bytes } => {
                let expected_bytes = *bytes;
                entry.last_used = std::time::Instant::now();
                drop(entries);
                let directory = inner.config.directory.clone();
                let store = inner.metadata_store.clone();
                let owned_hash = hash.to_owned();
                let hit = tokio::task::spawn_blocking(move || {
                    let path = directory.join(cache_file_name(&owned_hash, true));
                    let Some(bytes) = std::fs::metadata(&path)
                        .ok()
                        .filter(|metadata| metadata.is_file())
                        .map(|metadata| metadata.len())
                    else {
                        let store = lock_metadata_store(&store);
                        if let Err(error) = store.clear_complete(&owned_hash) {
                            log::warn!("音频缓存热命中文件缺失，清除完整状态失败: {error}");
                        }
                        return None;
                    };
                    if let Ok(file) = std::fs::File::open(&path) {
                        let _ = file.set_modified(std::time::SystemTime::now());
                    }
                    let store = lock_metadata_store(&store);
                    if let Err(error) = store.touch(&owned_hash) {
                        log::warn!("音频缓存热命中刷新元数据失败: {error}");
                    }
                    Some(bytes)
                })
                .await
                .ok()
                .flatten();
                if let Some(bytes) = hit {
                    return Some(DownloadView::Complete { bytes });
                }
                let mut entries = inner.entries.write().await;
                if let Some(entry) = entries.get_mut(hash)
                    && matches!(entry.state, EntryState::Complete { bytes } if bytes == expected_bytes)
                {
                    entry.state = EntryState::Idle;
                }
                drop(entries);
                continue;
            }
            EntryState::Downloading(handle) => {
                entry.last_used = std::time::Instant::now();
                return Some(DownloadView::InProgress(handle.clone()));
            }
            EntryState::Idle => {
                // 磁盘已有完整文件（上次运行遗留或已下载过）：直接复用，跳过源站下载。
                // 命中后立即转 Complete，后续请求直接从本地文件服务，断网也能播。
                if let Some(bytes) = complete_file_size(&inner.config.directory, hash) {
                    // 刷新文件修改时间，让容量淘汰按最近使用（而非上次下载时间）进行。
                    let complete_path = inner.config.directory.join(cache_file_name(hash, true));
                    if let Ok(file) = std::fs::File::open(&complete_path) {
                        let _ = file.set_modified(std::time::SystemTime::now());
                    }
                    entry.state = EntryState::Complete { bytes };
                    entry.last_used = std::time::Instant::now();
                    // 释放注册表锁后，在阻塞线程池刷新元数据索引（失败仅 warning）。
                    drop(entries);
                    let store = inner.metadata_store.clone();
                    let hash = hash.to_owned();
                    let _ = tokio::task::spawn_blocking(move || {
                        let store = lock_metadata_store(&store);
                        if let Err(error) = store.touch(&hash) {
                            log::warn!("音频缓存命中刷新元数据失败: {error}");
                        }
                        if let Err(error) = store.mark_complete(&hash, bytes, false) {
                            log::warn!("音频缓存命中标记完整失败: {error}");
                        }
                    })
                    .await;
                    return Some(DownloadView::Complete { bytes });
                }
                // 先占位为 Downloading，再释放锁启动任务，防止并发重复下载。
                // 预取在这里同步抢占预取名额：名额耗尽就直接放弃本次预热，
                // 绝不创建 Downloading 占位（否则点播会等一个不会启动的下载）。
                let prefetch_permit = match priority {
                    DownloadPriority::Prefetch => {
                        match inner.prefetch_slots.clone().try_acquire_owned() {
                            Ok(permit) => Some(permit),
                            Err(_) => {
                                log::debug!("预取名额已满，跳过预热以让点播优先: {hash}");
                                return None;
                            }
                        }
                    }
                    DownloadPriority::OnDemand => None,
                };
                let handle = DownloadHandle {
                    token: Arc::new(()),
                    ready: Arc::new(tokio::sync::Notify::new()),
                    bytes: Arc::new(AtomicUsize::new(0)),
                    failed: Arc::new(AtomicBool::new(false)),
                    finished: Arc::new(AtomicBool::new(false)),
                };
                entry.state = EntryState::Downloading(handle.clone());
                let source = entry.source.clone();
                let file = entry.file.clone();
                let hash = hash.to_owned();
                drop(entries);
                let inner = inner.clone();
                let task_handle = handle.clone();
                tokio::spawn(async move {
                    run_download(
                        inner.clone(),
                        hash,
                        source,
                        file,
                        task_handle,
                        prefetch_permit,
                    )
                    .await;
                });
                return Some(DownloadView::InProgress(handle));
            }
        }
    }
}

#[derive(Clone)]
pub(crate) enum DownloadView {
    InProgress(DownloadHandle),
    Complete { bytes: u64 },
}

/// 等待下载推进到 `at_least` 字节。
///
/// 返回 true 表示「有进展或下载已结束」（调用方需复查注册表状态）；
/// 返回 false 表示已失败或超时。
/// 先创建 `notified()` future 再检查条件，避免「检查后、await 前」错过最后一次
/// notify 导致挂到超时（lost wakeup）。
pub(crate) async fn wait_for_bytes(
    handle: &DownloadHandle,
    at_least: usize,
    timeout: std::time::Duration,
) -> bool {
    tokio::time::timeout(timeout, async {
        loop {
            let notified = handle.ready.notified();
            if handle.failed.load(Ordering::SeqCst) {
                return false;
            }
            if handle.bytes.load(Ordering::SeqCst) >= at_least
                || handle.finished.load(Ordering::SeqCst)
            {
                return true;
            }
            notified.await;
        }
    })
    .await
    .unwrap_or(false)
}

async fn run_download(
    inner: Arc<CacheInner>,
    hash: String,
    source: crate::domain::StreamSource,
    part_file: PathBuf,
    task_handle: DownloadHandle,
    prefetch_permit: Option<OwnedSemaphorePermit>,
) {
    // 并发下载槽位：占满时排队等待，保证配置的并发上限生效。
    // 信号量只在进程退出时关闭，acquire 失败视为放弃本次下载。
    //
    // 关键区分：点播可以排队（队列里只有点播），预取**不可以**排队——
    // 预取只申请「当前空闲」的共享槽位，拿不到就立刻让位。否则预热任务
    // 会排在点播前面，代理已经写出 200 的响应只能等到超时后断流。
    let _permit = if prefetch_permit.is_some() {
        match inner.download_slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                log::debug!("共享下载槽位已满，预取让位给点播: {hash}");
                release_entry_after_aborted_download(
                    &inner,
                    &hash,
                    &task_handle,
                    "共享下载槽位已满，预取让位",
                )
                .await;
                return;
            }
        }
    } else {
        match inner.download_slots.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                release_entry_after_aborted_download(
                    &inner,
                    &hash,
                    &task_handle,
                    "下载信号量已关闭",
                )
                .await;
                return;
            }
        }
    };
    // 预取名额在整个下载期间保持占用，确保预取并发始终不超过预留上限。
    let _prefetch_permit = prefetch_permit;
    inner.active_downloads.fetch_add(1, Ordering::SeqCst);
    let result = download_to_file(&inner, &hash, &source, &part_file, &task_handle).await;
    inner.active_downloads.fetch_sub(1, Ordering::SeqCst);

    // 更新注册表状态（先取句柄，避免借用冲突）。
    // 容量上限每次下载结束按最新限额读取（配置可热更新，不重建缓存实例）。
    let max_bytes = (inner.limits)().max_bytes;
    let (notify, handle, completed, completed_size) = {
        let mut entries = inner.entries.write().await;
        // 以下两个提前返回实际不可达：下载中条目 last_used 最新不会被淘汰，
        // 幂等占位保证本任务执行期间状态恒为 Downloading；此处清理残留文件兜底。
        let Some(entry) = entries.get_mut(&hash) else {
            task_handle.finished.store(true, Ordering::SeqCst);
            task_handle.ready.notify_waiters();
            return;
        };
        let EntryState::Downloading(handle) = &entry.state else {
            task_handle.finished.store(true, Ordering::SeqCst);
            task_handle.ready.notify_waiters();
            return;
        };
        if !Arc::ptr_eq(&handle.token, &task_handle.token) {
            task_handle.finished.store(true, Ordering::SeqCst);
            task_handle.ready.notify_waiters();
            return;
        }
        let handle = handle.clone();
        match result {
            Ok(()) => {
                let size = complete_file_size(&inner.config.directory, &hash).unwrap_or(0);
                entry.state = EntryState::Complete { bytes: size };
                entry.last_used = std::time::Instant::now();
                inner
                    .downloaded_bytes
                    .fetch_add(size as usize, Ordering::SeqCst);
                (handle.ready.clone(), handle, true, Some(size))
            }
            Err(error) => {
                log::warn!("音频缓存下载失败，等待下次请求重试: {error}");
                let _ = std::fs::remove_file(&part_file);
                entry.state = EntryState::Idle;
                handle.failed.store(true, Ordering::SeqCst);
                (handle.ready.clone(), handle, false, None)
            }
        }
    };
    // 文件与注册表已经完成，先唤醒流式读取端发送结束帧，不能让 SQLite 挡住 EOF。
    handle.finished.store(true, Ordering::SeqCst);
    notify.notify_waiters();
    // 注册表锁已释放：在阻塞线程池同步元数据索引，标记完整并记录字节数
    // （失败仅 warning，不影响缓存可用性，下次对账可补齐）。
    if let Some(size) = completed_size {
        let store = inner.metadata_store.clone();
        let hash = hash.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let store = lock_metadata_store(&store);
            if let Err(error) = store.mark_complete(&hash, size, true) {
                log::warn!("音频缓存下载完成标记元数据失败: {error}");
            }
        })
        .await;
    }
    // 完成一个完整文件后做一次容量回收。
    if completed {
        trim_cache(inner.clone(), max_bytes).await;
    }
}

/// 下载在真正开始前被放弃（预取让位/信号量关闭）时恢复条目状态。
///
/// 不置 `failed`：等待方应把「下载已结束但状态回到 Idle」理解为可重试，
/// 由代理按点播优先级重新申请槽位；置 `failed` 会让已写出的响应直接断流。
async fn release_entry_after_aborted_download(
    inner: &Arc<CacheInner>,
    hash: &str,
    task_handle: &DownloadHandle,
    reason: &'static str,
) {
    let notify = {
        let mut entries = inner.entries.write().await;
        let Some(entry) = entries.get_mut(hash) else {
            return;
        };
        let EntryState::Downloading(handle) = &entry.state else {
            return;
        };
        if !Arc::ptr_eq(&handle.token, &task_handle.token) {
            return;
        }
        let notify = handle.ready.clone();
        entry.state = EntryState::Idle;
        notify
    };
    log::debug!("缓存下载在开始前放弃，条目恢复为可重试: {hash}, {reason}");
    task_handle.finished.store(true, Ordering::SeqCst);
    notify.notify_waiters();
}

// 206 的 Content-Length 只表示本段长度。仅允许明确覆盖整个音频的范围。
fn full_range_length(response: &reqwest::Response) -> Option<u64> {
    let range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let (unit, range) = range.split_once(' ')?;
    let (end, total) = range.strip_prefix("0-")?.split_once('/')?;
    let total = total.parse::<u64>().ok()?;
    (unit.eq_ignore_ascii_case("bytes")
        && end.parse::<u64>().ok()?.checked_add(1)? == total
        && response.content_length().is_none_or(|bytes| bytes == total))
    .then_some(total)
}

async fn download_to_file(
    inner: &Arc<CacheInner>,
    hash: &str,
    source: &crate::domain::StreamSource,
    part_file: &std::path::Path,
    task_handle: &DownloadHandle,
) -> Result<(), String> {
    // 每次下载开始时读取当前限额：超时/单文件上限随配置热更新，不重建缓存。
    let limits = (inner.limits)();
    let mut request = inner.client.get(source.url.clone());
    for (name, value) in &source.headers {
        request = request.header(name, value);
    }
    let mut response = tokio::time::timeout(limits.request_timeout, request.send())
        .await
        .map_err(|_| "等待源站响应头超时".to_owned())?
        .map_err(|_| "源站请求失败".to_owned())?;
    if !response.status().is_success() {
        return Err(format!("源站返回 HTTP {}", response.status()));
    }
    // 有明确 Content-Length 时，下载结束必须与之相符，否则视为源站截断：
    // 残缺文件一旦改名 .complete 会被当作完整缓存反复播放失败。
    let expected_bytes = if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        Some(full_range_length(&response).ok_or_else(|| "源站未返回完整音频范围".to_owned())?)
    } else {
        response.content_length()
    };
    if expected_bytes.is_some_and(|bytes| bytes > limits.max_bytes) {
        return Err(format!(
            "源站文件超过单文件缓存上限 {} 字节",
            limits.max_bytes
        ));
    }
    // 响应头可能在任务被替换后才返回；在锁内确认所有权再创建共享 .part。
    let mut file = {
        let entries = inner.entries.read().await;
        if !entries.get(hash).is_some_and(|entry| {
            matches!(&entry.state, EntryState::Downloading(handle)
                if Arc::ptr_eq(&handle.token, &task_handle.token))
        }) {
            return Err("下载任务身份已失效".to_owned());
        }
        tokio::fs::File::create(part_file)
            .await
            .map_err(|error| format!("创建缓存文件失败: {error}"))?
    };
    let mut written = 0usize;
    loop {
        let chunk = tokio::time::timeout(limits.request_timeout, response.chunk())
            .await
            .map_err(|_| "读取源站响应流超时".to_owned())?
            .map_err(|_| "读取源站响应流失败".to_owned())?;
        let Some(chunk) = chunk else {
            break;
        };
        if (written as u64).saturating_add(chunk.len() as u64) > limits.max_bytes {
            return Err(format!(
                "源站文件超过单文件缓存上限 {} 字节",
                limits.max_bytes
            ));
        }
        let entries = inner.entries.read().await;
        let owns_entry = entries.get(hash).is_some_and(|entry| {
            matches!(&entry.state, EntryState::Downloading(handle)
                if Arc::ptr_eq(&handle.token, &task_handle.token))
        });
        if !owns_entry {
            return Err("下载任务身份已失效".to_owned());
        }
        // 持有读锁直到本块落盘，保证 invalidate 不能在身份检查与写入间替换任务。
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("写入缓存文件失败: {error}"))?;
        // Tokio File 的写入任务可能尚未结束；flush 后其他句柄才能按已发布的长度读取。
        file.flush()
            .await
            .map_err(|error| format!("刷新缓存数据失败: {error}"))?;
        drop(entries);
        written += chunk.len();
        task_handle.bytes.store(written, Ordering::SeqCst);
        task_handle.ready.notify_waiters();
    }
    if let Some(expected) = expected_bytes
        && written as u64 != expected
    {
        return Err(format!(
            "源站响应提前结束: 期望 {expected} 字节，实际 {written} 字节"
        ));
    }
    file.flush()
        .await
        .map_err(|error| format!("刷新缓存文件失败: {error}"))?;
    drop(file);
    let entries = inner.entries.read().await;
    let owns_entry = entries.get(hash).is_some_and(|entry| {
        matches!(&entry.state, EntryState::Downloading(handle)
            if Arc::ptr_eq(&handle.token, &task_handle.token))
    });
    if !owns_entry {
        return Err("下载任务身份已失效".to_owned());
    }
    // 持有读锁完成改名，防止 invalidate+rewrite 在最终身份检查后插入新任务。
    let complete_path = part_file.with_extension("complete");
    std::fs::rename(part_file, &complete_path)
        .map_err(|error| format!("缓存文件落盘失败: {error}"))?;
    drop(entries);
    Ok(())
}
