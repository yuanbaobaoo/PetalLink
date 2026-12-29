//! 释放空间与按需下载命令。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::AppHandle;

use crate::data::repository;
use crate::error::{AppError, AppResult};
use crate::sync::hydration::HydrationService;
use crate::sync::state::FreeUpCheckResult;

use super::{mount, sync_engine, try_sync_engine, DB, FILES_API};

/// 批量释放的并发上限。
const FREE_UP_BATCH_CONCURRENCY: usize = 4;

/// 可释放空间候选项（基于 DB 基线枚举，实际释放前再逐项安全核验）。
/// 与前端 `FreeableItem` interface 的合同为 camelCase，序列化/反序列化必须保持一致。
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct FreeableItem {
    /// 云端文件 ID
    pub file_id: String,
    /// 相对挂载目录的路径
    pub rel_path: String,
    /// 文件名
    pub name: String,
    /// 本地已下载字节数
    pub size: i64,
}

/// 批量释放空间结果统计。
/// 与前端 `FreeUpBatchResult` interface 的合同为 camelCase，缺失时前端读不到计数。
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct FreeUpBatchResult {
    /// 成功释放的文件数
    pub freed_count: usize,
    /// 因不满足条件被跳过的文件数
    pub skipped_count: usize,
    /// 成功释放的总字节数
    pub freed_bytes: i64,
    /// 被跳过项的错误原因（与跳过项一一对应，便于前端提示）
    pub errors: Vec<String>,
}

/// 记录释放空间的技术拒绝原因，并返回用户可理解的错误。
fn free_up_rejection(file_id: &str, rel_path: &str, technical_reason: &str) -> AppError {
    let user_message = crate::sync::user_messages::simplify_sync_error(technical_reason);
    tracing::warn!(
        file_id,
        rel_path,
        technical_reason,
        user_message = %user_message,
        "释放空间安全检查未通过"
    );
    AppError::generic(user_message.into_owned())
}

/// 检查文件是否可安全释放本地空间。
#[tauri::command]
#[specta::specta]
pub async fn sync_check_safe_free_up(
    rel_path: String,
    file_id: String,
) -> AppResult<FreeUpCheckResult> {
    // 引擎已启动 → 用 cloud_tree + DB 精确校验
    if let Some(e) = try_sync_engine() {
        return Ok(e.can_safely_free_up(&rel_path, &file_id));
    }
    // 未启动引擎时缺少可信云端 checkpoint 与 activity gate，按不安全处理。
    let _ = (rel_path, file_id);
    Ok(FreeUpCheckResult::NotSynced)
}

/// 在原文件同目录分配不存在的释放空间暂存路径。
fn allocate_free_up_staging_path(local_path: &std::path::Path) -> AppResult<std::path::PathBuf> {
    let parent = local_path
        .parent()
        .ok_or_else(|| AppError::generic("待释放文件缺少父目录"))?;
    for _ in 0..16 {
        let candidate = parent.join(format!(
            ".hwcloud_freeup-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        match crate::sync::path_recovery::optional_metadata(&candidate)? {
            None => return Ok(candidate),
            Some(_) => continue,
        }
    }
    Err(AppError::generic("无法分配释放空间临时路径"))
}

/// 判断 xattr 删除失败是否只表示该属性原本不存在。
fn is_missing_xattr_error(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    #[cfg(target_os = "linux")]
    if error.raw_os_error() == Some(libc::ENODATA) {
        return true;
    }
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(93) {
        return true;
    }
    false
}

/// 严格清理释放空间事务 marker；真实删除错误和读回残留都必须失败。
fn clear_free_up_marker_strict(path: &std::path::Path) -> AppResult<()> {
    match crate::platform::xattr::remove(path, crate::mount::manager::XATTR_FREE_UP_RELATIVE_PATH) {
        Ok(()) => {}
        Err(error) if is_missing_xattr_error(&error) => {}
        Err(error) => {
            return Err(AppError::generic(format!(
                "清理释放空间恢复标记失败：{error}"
            )))
        }
    }
    if crate::platform::xattr::get(path, crate::mount::manager::XATTR_FREE_UP_RELATIVE_PATH)
        .map_err(|error| AppError::generic(format!("复核释放空间恢复标记失败：{error}")))?
        .is_some()
    {
        return Err(AppError::generic("释放空间恢复标记清除后仍存在"));
    }
    Ok(())
}

/// 仅在原路径空缺或仍是本文件占位符时恢复暂存内容。
async fn restore_staged_free_up(
    local_path: &std::path::Path,
    staging_path: &std::path::Path,
    file_id: &str,
) -> AppResult<()> {
    if let Some(metadata) = crate::sync::path_recovery::optional_metadata(local_path)? {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AppError::generic(format!(
                "原路径已出现非普通文件，已保留旧内容于 {}",
                staging_path.display()
            )));
        }
        let state = crate::platform::xattr::get(local_path, crate::mount::manager::XATTR_STATE)
            .map_err(|error| AppError::generic(format!("读取回滚占位状态失败：{error}")))?;
        let owner = crate::platform::xattr::get(local_path, crate::mount::manager::XATTR_FILE_ID)
            .map_err(|error| AppError::generic(format!("读取回滚占位身份失败：{error}")))?;
        let is_owned_placeholder = state.as_deref()
            == Some(crate::mount::manager::STATE_PLACEHOLDER.as_bytes())
            && owner.as_deref() == Some(file_id.as_bytes());
        if !is_owned_placeholder {
            return Err(AppError::generic(format!(
                "原路径已出现新的用户文件，已保留旧内容于 {}",
                staging_path.display()
            )));
        }
        tokio::fs::remove_file(local_path)
            .await
            .map_err(|error| AppError::generic(format!("移除回滚占位符失败：{error}")))?;
    }
    crate::sync::path_recovery::rename_no_replace(staging_path, local_path)
        .map_err(|error| AppError::generic(format!("恢复释放空间原文件失败：{error}")))?;
    if let Err(error) = clear_free_up_marker_strict(local_path) {
        let rollback = crate::sync::path_recovery::rename_no_replace(local_path, staging_path);
        return Err(AppError::generic(format!(
            "{error}；文件回隔离结果：{}",
            rollback
                .map(|_| "已移回隐藏暂存".to_string())
                .unwrap_or_else(|rollback_error| rollback_error.to_string())
        )));
    }
    Ok(())
}

/// 仅在释放空间基线未被并发改写时恢复已同步状态。
fn rollback_free_up_baseline(
    file_id: &str,
    rel_path: &str,
    source_mtime: i64,
    source_size: i64,
) -> AppResult<()> {
    let conn = DB.lock();
    let changed = conn
        .execute(
            "UPDATE sync_items
             SET status=?1, local_size=?2, error_message=NULL
             WHERE file_id=?3 AND local_path=?4 AND status=?5
               AND local_mtime=?6 AND local_size=0",
            rusqlite::params![
                repository::sync_status::SYNCED,
                source_size,
                file_id,
                rel_path,
                repository::sync_status::CLOUD_ONLY,
                source_mtime,
            ],
        )
        .map_err(|error| AppError::generic(format!("回滚释放空间基线失败：{error}")))?;
    if changed != 1 {
        return Err(AppError::generic("释放空间基线已并发变化，无法自动回滚"));
    }
    Ok(())
}

/// 将已同步文件替换为按需下载占位符。
#[tauri::command]
#[specta::specta]
pub async fn sync_free_up_space(
    file_id: String,
    rel_path: String,
    local_path: String,
    _name: String,
    size: i64,
) -> AppResult<()> {
    let engine = sync_engine()?;
    let m = mount()?;
    // 校验前端传入的绝对路径与 rel_path 一致，避免路径错配释放错误文件。
    let frontend_rel = crate::core::paths::relative_path_from_mount(
        m.mount_dir(),
        &std::path::PathBuf::from(&local_path),
    )?;
    if frontend_rel != rel_path {
        return Err(AppError::config(format!(
            "释放空间路径不一致：rel_path={rel_path}, local_path={local_path}"
        )));
    }
    free_up_one(&engine, &m, &file_id, &rel_path, size).await?;
    Ok(())
}

/// 释放单个已同步文件的本地空间：安全核验通过后把原文件替换为占位符。
///
/// 所有前置条件（可信云树、本地非占位、基线一致、远端核验、无活动传输）与原子 staging/回滚
/// 逻辑均集中在此，供单文件命令与目录批量释放复用。返回成功释放的字节数。
///
/// - `engine` 同步引擎，提供可信云树与路径租约
/// - `m` 挂载管理器，用于占位符创建
/// - `file_id` 云端文件 ID
/// - `rel_path` 相对挂载目录的路径
/// - `size` 预期本地字节数（与基线核验）
async fn free_up_one(
    engine: &crate::sync::engine::SyncEngine,
    m: &crate::mount::manager::MountManager,
    file_id: &str,
    rel_path: &str,
    size: i64,
) -> AppResult<i64> {
    // 转为拥有所有权的 String，使下游 baseline/staging/DB 等处的引用与格式化写法保持一致。
    let file_id = file_id.to_string();
    let rel_path = rel_path.to_string();
    let lp = crate::core::paths::safe_join_under(m.mount_dir(), &rel_path, false)?;
    let _path_lease = engine.begin_exclusive_path_activity(&rel_path)?;

    if size < 0 || !engine.cloud_tree_is_trusted() {
        return Err(free_up_rejection(
            &file_id,
            &rel_path,
            "云端索引尚未追平，拒绝释放本地唯一副本",
        ));
    }

    let metadata_snapshot = std::fs::symlink_metadata(&lp)
        .map_err(|error| AppError::generic(format!("读取待释放文件失败：{error}")))?;
    if !metadata_snapshot.file_type().is_file() || crate::mount::manager::is_placeholder_file(&lp) {
        return Err(AppError::generic("待释放目标不是已下载的普通文件"));
    }
    let source_mtime = crate::core::fs_meta::metadata_mtime_ms(&metadata_snapshot)
        .ok_or_else(|| AppError::generic("无法读取待释放文件修改时间"))?;
    let source_size = metadata_snapshot.len() as i64;
    if source_size != size {
        return Err(AppError::generic("待释放文件大小已变化，请刷新后重试"));
    }

    let baseline = {
        let conn = DB.lock();
        let active = repository::list_all_transfers(&conn)?
            .into_iter()
            .any(|task| {
                (task.relative_path.as_deref() == Some(rel_path.as_str())
                    || task.file_id.as_deref() == Some(file_id.as_str()))
                    && task.state_kind().is_ok_and(|state| {
                        !matches!(
                            state,
                            crate::sync::transfer_state::TransferState::Completed
                                | crate::sync::transfer_state::TransferState::Failed
                                | crate::sync::transfer_state::TransferState::Canceled
                        )
                    })
            });
        if active {
            return Err(AppError::generic("该文件存在活动传输任务，暂不能释放空间"));
        }
        repository::find_by_file_id(&conn, &file_id)?
            .filter(|record| record.local_path == rel_path)
            .ok_or_else(|| {
                free_up_rejection(&file_id, &rel_path, "找不到与路径匹配的成功同步基线")
            })?
    };
    if baseline.status != repository::sync_status::SYNCED
        || baseline.local_mtime != Some(source_mtime)
        || baseline.local_size != Some(source_size)
        || baseline.size != size
    {
        return Err(free_up_rejection(
            &file_id,
            &rel_path,
            "本地内容与最后成功同步基线不一致，拒绝释放",
        ));
    }
    {
        if engine
            .cloud_file_at(&rel_path)
            .map(|file| file.id.as_str() != file_id.as_str())
            .unwrap_or(true)
        {
            return Err(free_up_rejection(
                &file_id,
                &rel_path,
                "可信云树中不存在同一 fileId",
            ));
        }
    }

    // 远端核验位于两次本地与数据库检查之间，期间发生变化会使租约失效。
    let remote = FILES_API.get(&file_id).await?;
    let remote_edited_time = remote
        .edited_time
        .map(|edited_time| edited_time.timestamp_millis());
    if remote.id != file_id
        || remote.size != size
        || baseline.cloud_edited_time.is_none()
        || remote_edited_time != baseline.cloud_edited_time
        || FILES_API.verify_deleted(&file_id).await?
    {
        return Err(free_up_rejection(
            &file_id,
            &rel_path,
            "远端副本不存在、已回收、大小或版本与成功基线不一致",
        ));
    }

    let current_metadata = std::fs::symlink_metadata(&lp)
        .map_err(|error| AppError::generic(format!("释放前复核本地文件失败：{error}")))?;
    let current_mtime = crate::core::fs_meta::metadata_mtime_ms(&current_metadata);
    if !current_metadata.file_type().is_file()
        || current_metadata.len() as i64 != source_size
        || current_mtime != Some(source_mtime)
    {
        return Err(free_up_rejection(
            &file_id,
            &rel_path,
            "远端核验期间本地文件已变化，拒绝删除",
        ));
    }
    {
        let conn = DB.lock();
        let active = repository::list_all_transfers(&conn)?
            .into_iter()
            .any(|task| {
                (task.relative_path.as_deref() == Some(rel_path.as_str())
                    || task.file_id.as_deref() == Some(file_id.as_str()))
                    && task.state_kind().is_ok_and(|state| {
                        !matches!(
                            state,
                            crate::sync::transfer_state::TransferState::Completed
                                | crate::sync::transfer_state::TransferState::Failed
                                | crate::sync::transfer_state::TransferState::Canceled
                        )
                    })
            });
        let current = repository::find_by_file_id(&conn, &file_id)?;
        if active
            || current.as_ref().is_none_or(|record| {
                record.local_path != baseline.local_path
                    || record.status != baseline.status
                    || record.local_mtime != baseline.local_mtime
                    || record.local_size != baseline.local_size
                    || record.cloud_edited_time != baseline.cloud_edited_time
            })
        {
            return Err(free_up_rejection(
                &file_id,
                &rel_path,
                "释放租约已失效，请刷新后重试",
            ));
        }
    }

    // 原文件先原子移入 watcher 忽略的同目录 staging；占位或 DB 结算失败时可恢复，
    // 同时正确处理真实的 0 字节文件（delete_local 会有意保留这类文件，不能用于此处）。
    let staging_path = allocate_free_up_staging_path(&lp)?;
    crate::platform::xattr::set(
        &lp,
        crate::mount::manager::XATTR_FREE_UP_RELATIVE_PATH,
        rel_path.as_bytes(),
    )
    .map_err(|error| AppError::generic(format!("写入释放空间恢复标记失败：{error}")))?;
    std::fs::File::open(&lp)
        .and_then(|file| file.sync_all())
        .map_err(|error| AppError::generic(format!("持久化释放空间恢复标记失败：{error}")))?;
    if let Err(error) = crate::sync::path_recovery::rename_no_replace(&lp, &staging_path) {
        let marker_cleanup = clear_free_up_marker_strict(&lp);
        return Err(AppError::generic(format!(
            "暂存待释放文件失败：{error}；恢复标记清理：{}",
            marker_cleanup
                .map(|_| "成功".to_string())
                .unwrap_or_else(|cleanup_error| cleanup_error.to_string())
        )));
    }
    if let Err(error) = m.create_placeholder_strict(&rel_path, &file_id, size).await {
        let rollback = restore_staged_free_up(&lp, &staging_path, &file_id).await;
        return Err(AppError::generic(format!(
            "创建占位符失败：{error}；文件恢复结果：{}",
            rollback
                .map(|_| "已恢复".to_string())
                .unwrap_or_else(|rollback_error| rollback_error.to_string())
        )));
    }

    // 更新 DB
    let changed_result = {
        let conn = DB.lock();
        conn.execute(
            "UPDATE sync_items
             SET status=?1, local_size=0, error_message=NULL
             WHERE file_id=?2 AND local_path=?3 AND status=?4
               AND local_mtime=?5 AND local_size=?6",
            rusqlite::params![
                repository::sync_status::CLOUD_ONLY,
                file_id,
                rel_path,
                repository::sync_status::SYNCED,
                source_mtime,
                source_size,
            ],
        )
        .map_err(|error| AppError::generic(format!("提交释放空间基线失败：{error}")))
    };
    let changed = match changed_result {
        Ok(changed) => changed,
        Err(error) => {
            let rollback = restore_staged_free_up(&lp, &staging_path, &file_id).await;
            return Err(AppError::generic(format!(
                "{error}；文件恢复结果：{}",
                rollback
                    .map(|_| "已恢复".to_string())
                    .unwrap_or_else(|rollback_error| rollback_error.to_string())
            )));
        }
    };
    if changed != 1 {
        let rollback = restore_staged_free_up(&lp, &staging_path, &file_id).await;
        return Err(AppError::generic(format!(
            "释放空间后基线发生并发变化；文件恢复结果：{}",
            rollback
                .map(|_| "已恢复".to_string())
                .unwrap_or_else(|rollback_error| rollback_error.to_string())
        )));
    }

    if let Err(remove_error) = tokio::fs::remove_file(&staging_path).await {
        let restore_result = restore_staged_free_up(&lp, &staging_path, &file_id).await;
        let baseline_result = if restore_result.is_ok() {
            rollback_free_up_baseline(&file_id, &rel_path, source_mtime, source_size)
        } else {
            Ok(())
        };
        return Err(AppError::generic(format!(
            "清理释放空间暂存文件失败：{remove_error}；文件恢复：{}；基线恢复：{}",
            restore_result
                .map(|_| "成功".to_string())
                .unwrap_or_else(|error| error.to_string()),
            baseline_result
                .map(|_| "成功".to_string())
                .unwrap_or_else(|error| error.to_string())
        )));
    }

    // 实际释放的字节数（供批量释放统计）
    Ok(source_size)
}

/// 枚举目录（含子树）下可释放空间的文件候选项。
///
/// 仅基于 DB 成功同步基线筛选 status=SYNCED 且非目录的记录，供前端弹窗预览；
/// 实际释放前由 `free_up_one` 逐项重新核验，避免预览与释放之间状态漂移造成误释放。
/// 路径匹配用精确前缀加路径分隔符边界，避免 `docs` 误匹配 `docs-backup` 这类同级异名目录。
///
/// - `folder_rel_path` 目录相对挂载根的路径，传空串表示从根枚举
#[tauri::command]
#[specta::specta]
pub fn sync_list_freeable_in_folder(folder_rel_path: String) -> AppResult<Vec<FreeableItem>> {
    let conn = DB.lock();
    // 根目录（空路径）枚举全部 SYNCED 文件；子目录用「等于自身 或 以「dir/」为前缀」匹配，
    // 带分隔符边界杜绝 `docs` 误匹配 `docs-backup` 这类同级异名。
    let rows: Vec<repository::SyncItem> = if folder_rel_path.is_empty() {
        let mut stmt = conn
            .prepare("SELECT * FROM sync_items WHERE status=?1 AND is_folder=0")
            .map_err(|error| AppError::generic(format!("查询可释放候选项失败：{error}")))?;
        let collected = stmt
            .query_map(
                rusqlite::params![repository::sync_status::SYNCED],
                repository::SyncItem::from_row,
            )
            .map_err(|error| AppError::generic(format!("读取可释放候选项失败：{error}")))?;
        collected
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| AppError::generic(format!("解析可释放候选项失败：{error}")))?
    } else {
        let prefix = format!("{folder_rel_path}/");
        let mut stmt = conn
            .prepare(
                "SELECT * FROM sync_items
                 WHERE status=?1 AND is_folder=0
                   AND (local_path=?2 OR substr(local_path, 1, length(?3))=?3)",
            )
            .map_err(|error| AppError::generic(format!("查询可释放候选项失败：{error}")))?;
        let collected = stmt
            .query_map(
                rusqlite::params![repository::sync_status::SYNCED, folder_rel_path, prefix,],
                repository::SyncItem::from_row,
            )
            .map_err(|error| AppError::generic(format!("读取可释放候选项失败：{error}")))?;
        collected
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| AppError::generic(format!("解析可释放候选项失败：{error}")))?
    };
    Ok(rows
        .into_iter()
        .map(|record| FreeableItem {
            file_id: record.file_id,
            rel_path: record.local_path,
            name: record.name,
            size: record.local_size.unwrap_or(0),
        })
        .collect())
}

/// 批量释放多个文件的本地空间，逐项独立执行。
///
/// 单项失败（如并发改动、远端版本漂移）只记录原因并跳过，不中断整体释放；
/// 每项独立持有路径租约，互不阻塞。返回成功/跳过计数与释放总字节。
///
/// - `items` 由前端弹窗确认的可释放候选项清单
#[tauri::command]
#[specta::specta]
pub async fn sync_free_up_batch(items: Vec<FreeableItem>) -> AppResult<FreeUpBatchResult> {
    use futures::StreamExt;
    let engine = sync_engine()?;
    let m = mount()?;
    // 并发上限：释放包含远端核验 + 本地截断，4 路已能吞满带宽又不会压垮服务端。
    let concurrency = FREE_UP_BATCH_CONCURRENCY.min(items.len().max(1));
    // 每项独立持有路径租约，并发之间互不阻塞；结果按到达顺序收集。
    let outcomes = futures::stream::iter(items.into_iter().map(|item| {
        let engine = engine.clone();
        let mount = m.clone();
        async move {
            match free_up_one(&engine, &mount, &item.file_id, &item.rel_path, item.size).await {
                Ok(bytes) => Ok((item.name, bytes)),
                Err(error) => Err((item.name, error)),
            }
        }
    }))
    .buffer_unordered(concurrency)
    .collect::<Vec<_>>()
    .await;

    // 汇总阶段保持顺序无关：只累加计数与可读原因。
    let mut result = FreeUpBatchResult {
        freed_count: 0,
        skipped_count: 0,
        freed_bytes: 0,
        errors: Vec::new(),
    };
    for outcome in outcomes {
        match outcome {
            Ok((_, bytes)) => {
                result.freed_count += 1;
                result.freed_bytes += bytes;
            }
            Err((name, error)) => {
                result.skipped_count += 1;
                result.errors.push(format!("{name}：{error}"));
            }
        }
    }
    Ok(result)
}

/// 按需下载的处理结果。
///
/// 「已加入任务队列」不是失败：文件会在队列里完成落盘，UI 必须给出可继续的提示，
/// 而不是把成功入队渲染成红色的「同步失败」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DownloadOnDemandOutcome {
    /// 本次已下载完成，可以立即打开。
    Completed,
    /// 已加入任务队列，完成后自动落盘。
    Queued,
}

/// 按需下载占位文件，并等待本次任务结算（「下载后立即打开」依赖这一点）。
#[tauri::command]
#[specta::specta]
pub async fn sync_download_on_demand(
    _app: AppHandle,
    file_id: String,
    dest_path: String,
) -> AppResult<DownloadOnDemandOutcome> {
    sync_download_direct(file_id, dest_path).await
}

/// 旧下载命令也必须通过统一的落盘保护。
pub(super) async fn sync_download_direct(
    file_id: String,
    dest_path: String,
) -> AppResult<DownloadOnDemandOutcome> {
    download_on_demand(file_id, dest_path, true).await
}

/// 批量按需下载：只入队并立即返回，进度由传输队列呈现。
///
/// 批量场景逐个等待下载完成会让界面卡住数分钟，且失败难以汇总；
/// 这里只投递任务，由后台按并发槽执行。
#[tauri::command]
#[specta::specta]
pub async fn sync_download_enqueue(
    _app: AppHandle,
    file_id: String,
    dest_path: String,
) -> AppResult<DownloadOnDemandOutcome> {
    download_on_demand(file_id, dest_path, false).await
}

/// 解析挂载内目标路径并投递按需下载任务。
///
/// `wait` 决定是否等待任务结算：单文件点击为真，批量投递为假。
async fn download_on_demand(
    file_id: String,
    dest_path: String,
    wait: bool,
) -> AppResult<DownloadOnDemandOutcome> {
    let m = mount()?;
    let frontend_dest = PathBuf::from(&dest_path);
    let frontend_rel = crate::core::paths::relative_path_from_mount(m.mount_dir(), &frontend_dest)?;
    let service = HydrationService::new(sync_engine()?, m, DB.clone(), FILES_API.clone());
    let result = service.ensure_local(&file_id, &frontend_rel, wait).await?;
    match result.disposition() {
        crate::sync::task_runner::TaskDisposition::Completed => {
            Ok(DownloadOnDemandOutcome::Completed)
        }
        // 排队/执行/退避/核验都属于「已在队列里推进」，不是失败。
        disposition @ (crate::sync::task_runner::TaskDisposition::Pending
        | crate::sync::task_runner::TaskDisposition::Running
        | crate::sync::task_runner::TaskDisposition::WaitingForNetwork
        | crate::sync::task_runner::TaskDisposition::BackingOff
        | crate::sync::task_runner::TaskDisposition::VerifyingRemote) => {
            tracing::info!(
                task_id = result.task_id(),
                local_path = %result.local_path().display(),
                disposition = ?disposition,
                "按需下载已进入传输队列"
            );
            Ok(DownloadOnDemandOutcome::Queued)
        }
        // 被其它意图占用或文件状态已变化，属于真正无法继续的情况。
        disposition => Err(AppError::generic(disposition.user_message())),
    }
}
