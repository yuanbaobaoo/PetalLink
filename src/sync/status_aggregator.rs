//! 只读汇总持久化事实与运行时同步状态。

use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{Mutex, MutexGuard};
use rusqlite::{params, Connection};

use crate::data::repository::{sync_status, transfer_direction};
use crate::error::{AppError, AppResult};
use crate::sync::state::{EngineLifecycle, FailedItem, SyncGlobalState};
use crate::sync::transfer_state::TransferState;

/// SQLite 中没有持久化来源的运行时状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeStatus {
    /// 服务是否可用，独立于周期是否繁忙。
    pub lifecycle: EngineLifecycle,
    /// 引擎初始化失败或恢复等待原因。
    pub engine_error: Option<String>,
    /// 暂停同步的目录，解除冲突后由下一轮扫描移除。
    pub isolated_paths: Vec<String>,

    pub editing: u64,
    pub is_running: bool,
    pub last_sync_time: Option<i64>,
    pub is_indexing: bool,
    pub indexing_scanned_folders: u64,
    pub indexing_discovered_items: u64,
    pub content_changed: bool,
    pub sync_phase: Option<String>,
    /// 被安全闸门拦下的云端删除条目数（0 表示没有阻断）。
    pub blocked_cloud_deletes: u64,
    /// 因同路径仍有活动任务而暂缓的同步动作数。
    pub deferred_actions: u64,
    /// 本地已失效的占位文件（云端副本不存在）。
    pub invalid_placeholders: Vec<crate::sync::state::InvalidPlaceholder>,
}

impl From<&SyncGlobalState> for RuntimeStatus {
    /// 从完整全局状态中提取运行时字段。
    fn from(state: &SyncGlobalState) -> Self {
        Self {
            lifecycle: state.lifecycle,
            engine_error: state.engine_error.clone(),
            isolated_paths: state.isolated_paths.clone(),
            editing: state.editing,
            is_running: state.is_running,
            last_sync_time: state.last_sync_time,
            is_indexing: state.is_indexing,
            indexing_scanned_folders: state.indexing_scanned_folders,
            indexing_discovered_items: state.indexing_discovered_items,
            content_changed: state.content_changed,
            sync_phase: state.sync_phase.clone(),
            blocked_cloud_deletes: state.blocked_cloud_deletes,
            deferred_actions: state.deferred_actions,
            invalid_placeholders: state.invalid_placeholders.clone(),
        }
    }
}

impl RuntimeStatus {
    /// 即使数据库快照失败，也要保持生命周期门状态准确。
    pub(crate) fn apply_to(&self, state: &mut SyncGlobalState) {
        state.lifecycle = self.lifecycle;
        state.engine_error.clone_from(&self.engine_error);
        state.isolated_paths.clone_from(&self.isolated_paths);
        state.editing = self.editing;
        state.is_running = self.is_running;
        state.last_sync_time = self.last_sync_time;
        state.is_indexing = self.is_indexing;
        state.indexing_scanned_folders = self.indexing_scanned_folders;
        state.indexing_discovered_items = self.indexing_discovered_items;
        state.content_changed = self.content_changed;
        state.sync_phase.clone_from(&self.sync_phase);
        state.blocked_cloud_deletes = self.blocked_cloud_deletes;
        state.deferred_actions = self.deferred_actions;
        state
            .invalid_placeholders
            .clone_from(&self.invalid_placeholders);
    }
}

/// 在不改写持久化事实的前提下构建完整全局快照。
#[derive(Debug, Default)]
pub struct StatusAggregator {
    next_revision: AtomicU64,
    publication: Mutex<()>,
}

impl StatusAggregator {
    /// 已持有发布屏障时，即使统计查询失败也能按序发布服务故障。
    pub(crate) fn allocate_revision(&self) -> u64 {
        self.next_revision.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 串行化跨 Engine 替换的版本分配与状态发布。
    pub(crate) fn lock_publication(&self) -> MutexGuard<'_, ()> {
        self.publication.lock()
    }

    /// 获取发布锁，并仅在确认竞争时执行回调。
    pub(crate) fn lock_publication_with_contention_hook(
        &self,
        on_contention: impl FnOnce(),
    ) -> MutexGuard<'_, ()> {
        match self.publication.try_lock() {
            Some(guard) => guard,
            None => {
                on_contention();
                self.publication.lock()
            }
        }
    }

    /// 汇总数据库事实与运行时字段，生成新版本快照。
    pub fn snapshot(
        &self,
        conn: &Connection,
        runtime: RuntimeStatus,
    ) -> AppResult<SyncGlobalState> {
        // 单条 SQL 在同一数据库快照内汇总基线与传输状态。
        let (total, failed, conflict, uploading, downloading, waiting_network, transfer_failed): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM sync_items),
                    (SELECT COUNT(*) FROM sync_items WHERE status=?1),
                    (SELECT COUNT(*) FROM sync_items WHERE status=?2),
                    (SELECT COUNT(*) FROM transfer_queue WHERE state=?3 AND direction=?4),
                    (SELECT COUNT(*) FROM transfer_queue
                        WHERE state=?3 AND direction IN (?5, ?6)),
                    (SELECT COUNT(*) FROM transfer_queue WHERE state=?7),
                    (SELECT COUNT(*) FROM transfer_queue WHERE state=?8)",
                params![
                    sync_status::FAILED,
                    sync_status::CONFLICT,
                    i32::from(TransferState::Running),
                    transfer_direction::UPLOAD,
                    transfer_direction::DOWNLOAD,
                    transfer_direction::DOWNLOAD_UPDATE,
                    i32::from(TransferState::WaitingForNetwork),
                    i32::from(TransferState::Failed),
                ],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .map_err(|error| AppError::generic(format!("聚合同步状态失败：{error}")))?;

        // 失败明细限制为 20 条，避免高频状态事件携带无界数据。
        // 同时左连失败任务，让「单条重试」不必再去传输队列里翻 ID。
        let failed_items = {
            let mut statement = conn
                .prepare(
                    "SELECT item.local_path, item.error_message,
                            (SELECT task.id FROM transfer_queue AS task
                             WHERE task.relative_path = item.local_path AND task.state = ?2
                             ORDER BY task.created_at DESC LIMIT 1)
                     FROM sync_items AS item
                     WHERE item.status=?1
                     ORDER BY item.local_path
                     LIMIT 20",
                )
                .map_err(|error| AppError::generic(format!("查询失败项失败：{error}")))?;
            // 查询阶段与逐行读取阶段分别映射为可诊断错误。
            let rows = statement
                .query_map(
                    params![
                        sync_status::FAILED,
                        crate::sync::transfer_state::TransferState::Failed as i32
                    ],
                    |row| {
                        Ok(FailedItem {
                            relative_path: row.get(0)?,
                            error_message: row.get(1)?,
                            task_id: row.get(2)?,
                        })
                    },
                )
                .map_err(|error| AppError::generic(format!("查询失败项失败：{error}")))?;
            let mut items = Vec::new();
            for row in rows {
                items.push(
                    row.map_err(|error| AppError::generic(format!("读取失败项失败：{error}")))?,
                );
            }
            items
        };

        // SQL 计数转换后计算完成数，并分配严格递增 revision。
        let total = total as u64;
        let failed = failed as u64;
        let conflict = conflict as u64;
        let revision = self.allocate_revision();

        // 数据库事实与调用方提供的运行时字段合成一个权威快照。
        Ok(SyncGlobalState {
            revision,
            total,
            completed: total.saturating_sub(failed + conflict),
            uploading: uploading as u64,
            downloading: downloading as u64,
            waiting_network: waiting_network as u64,
            failed,
            transfer_failed: transfer_failed as u64,
            failed_items,
            conflict,
            lifecycle: runtime.lifecycle,
            engine_error: runtime.engine_error,
            isolated_paths: runtime.isolated_paths,
            editing: runtime.editing,
            is_running: runtime.is_running,
            last_sync_time: runtime.last_sync_time,
            is_indexing: runtime.is_indexing,
            indexing_scanned_folders: runtime.indexing_scanned_folders,
            indexing_discovered_items: runtime.indexing_discovered_items,
            content_changed: runtime.content_changed,
            sync_phase: runtime.sync_phase,
            blocked_cloud_deletes: runtime.blocked_cloud_deletes,
            deferred_actions: runtime.deferred_actions,
            invalid_placeholders: runtime.invalid_placeholders,
        })
    }
}
