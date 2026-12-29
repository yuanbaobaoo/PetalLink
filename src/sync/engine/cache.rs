//! 云树缓存、可信 checkpoint 与全量/增量刷新。
//!
//! 只有完整持久化并安装的 checkpoint 才能驱动破坏性决策；刷新失败时保持不可信。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::data::repository;
use crate::drive::models::DriveFile;
use crate::error::{AppError, AppResult};
use crate::sync::cloud_tree;
use crate::sync::state::{
    SYNC_PHASE_INDEXING_AUTO_FULL, SYNC_PHASE_INDEXING_MANUAL, SYNC_PHASE_INDEXING_STARTUP,
    SYNC_PHASE_PLANNING_STARTUP, SYNC_PHASE_QUERYING_CHANGES, SYNC_PHASE_SYNCING_AUTO_INCREMENTAL,
    SYNC_PHASE_SYNCING_MANUAL,
};
use crate::sync::status_aggregator::RuntimeStatus;
use crate::sync::task_runner::RecoveredCloudFile;

use super::action_filters::is_blocked_path_identity;
use super::{SyncEngine, INCREMENTAL_FORCED_FULL_THRESHOLD};

/// 空增量（无实际变更、仅 cursor 前进）checkpoint 落盘的最小间隔。
/// cursor 滞后只会在崩溃重启后重放已应用的 changes，`apply_changes_to_candidate`
/// 按 id 写入/删除，幂等，因此允许按时间合并落盘而不损失正确性。
const CHECKPOINT_EMPTY_PERSIST_INTERVAL_MS: i64 = 60_000;

/// 决定增量刷新后是否需要落盘 checkpoint：
/// - 有实际变更：立即落盘（崩溃恢复语义不变）；
/// - 无变更且 cursor 未前进：完全跳过（昨天 3,875 次落盘中的大多数周期属于此类）；
/// - 无变更但 cursor 前进：按时间合并，避免每个周期都全量序列化 + fsync。
fn should_persist_incremental_checkpoint(
    changed: bool,
    cursor_advanced: bool,
    last_persist_ms: i64,
    now_ms: i64,
) -> bool {
    if changed {
        return true;
    }
    if !cursor_advanced {
        return false;
    }
    now_ms.saturating_sub(last_persist_ms) >= CHECKPOINT_EMPTY_PERSIST_INTERVAL_MS
}

/// 结束索引标记；仅成功刷新可推进阶段，失败时保留活动 phase 等待原子错误终态。
fn finish_indexing_phase(
    runtime: &mut RuntimeStatus,
    refresh_succeeded: bool,
    success_phase: &str,
) {
    runtime.is_indexing = false;
    if refresh_succeeded {
        runtime.sync_phase = Some(success_phase.to_string());
    }
}

impl SyncEngine {
    /// 将任务恢复确认的远端写入合并并原子持久化到当前可信检查点。
    pub(super) fn commit_recovered_cloud_files(
        &self,
        recovered: &[RecoveredCloudFile],
    ) -> AppResult<()> {
        if recovered.is_empty() {
            return Ok(());
        }
        if !self.cloud_tree_is_trusted() {
            return Err(AppError::generic("云端检查点不可信，拒绝发布恢复任务结果"));
        }

        let (mut tree, mut path_to_id, root_folder_id, cursor) = {
            let cloud = self.cloud.lock();
            (
                cloud.tree.clone(),
                cloud.path_to_id.clone(),
                cloud.root_folder_id.clone(),
                cloud.cursor.clone(),
            )
        };
        for recovered_file in recovered {
            let existing_paths = tree
                .iter()
                .filter(|(_, file)| file.id == recovered_file.file.id)
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>();
            if existing_paths.len() > 1 {
                return Err(AppError::generic(format!(
                    "可信云端缓存中 fileId 重复，拒绝提交恢复结果：{}",
                    recovered_file.file.id
                )));
            }
            if let Some(existing_path) = existing_paths.first() {
                let existing = tree
                    .get(existing_path)
                    .ok_or_else(|| AppError::generic("云端缓存身份索引在恢复提交前发生变化"))?;
                if existing.is_folder() != recovered_file.file.is_folder() {
                    return Err(AppError::generic(format!(
                        "恢复结果类型与缓存稳定身份不一致：{}",
                        recovered_file.file.id
                    )));
                }
                if existing_path != &recovered_file.relative_path {
                    if recovered_file.file.is_folder() {
                        cloud_tree::rekey_folder_subtree(
                            &mut tree,
                            &mut path_to_id,
                            existing_path,
                            &recovered_file.relative_path,
                        )?;
                    } else {
                        tree.remove(existing_path);
                        path_to_id.remove(existing_path);
                    }
                }
            }
            if tree
                .get(&recovered_file.relative_path)
                .is_some_and(|file| file.id != recovered_file.file.id)
            {
                return Err(AppError::generic(format!(
                    "恢复结果目标路径已属于其他云端身份：{}",
                    recovered_file.relative_path
                )));
            }
            tree.insert(
                recovered_file.relative_path.clone(),
                recovered_file.file.clone(),
            );
            path_to_id.insert(
                recovered_file.relative_path.clone(),
                recovered_file.file.id.clone(),
            );
        }

        let cursor = cursor
            .filter(|cursor| !cursor.trim().is_empty())
            .ok_or_else(|| AppError::generic("可信云端检查点缺少 cursor"))?;
        let checkpoint =
            cloud_tree::CloudTreeCache::new_trusted(root_folder_id, tree, path_to_id, cursor)?;
        let mount_dir = self
            .mount_dir
            .lock()
            .clone()
            .ok_or_else(|| AppError::generic("同步挂载尚未初始化，无法持久化云端检查点"))?;
        let absolute_mount = crate::core::paths::expand_tilde(&mount_dir);
        if let Err(error) = cloud_tree::persist_cloud_checkpoint(&absolute_mount, &checkpoint) {
            self.set_cloud_tree_trusted(false);
            return Err(error);
        }
        self.last_checkpoint_persist_ms
            .store(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
        self.install_cloud_checkpoint(checkpoint);
        tracing::info!(
            recovered = recovered.len(),
            "已将恢复任务的权威远端结果提交到云端检查点"
        );
        Ok(())
    }

    /// 手动对齐和按需下载的实时版本可能领先于 Changes。先合并同一对象的已知版本，
    /// 防止落盘事件触发本地扫描后，旧云树重新投递刚被替换的版本。此处不推进游标或成功基线。
    pub(crate) fn observe_download_version(&self, rel: &str, file: &DriveFile) -> AppResult<()> {
        if file.is_folder() || file.size < 0 || file.edited_time.is_none() || file.id.is_empty() {
            return Err(AppError::generic("缺少可信下载版本"));
        }
        let mut cloud = self.cloud.lock();
        let (parent, name) = match rel.rsplit_once('/') {
            Some((path, name)) => (cloud.path_to_id.get(path), name),
            None => (cloud.root_folder_id.as_ref(), rel),
        };
        // 移动中的按需读取不能改写路径归属，交给既有移动恢复流程处理。
        if name != file.name
            || !parent.is_some_and(|id| {
                file.parent_folder
                    .as_ref()
                    .is_some_and(|ids| ids.contains(id))
            })
        {
            return Ok(());
        }
        if cloud.path_to_id.get(rel).is_some_and(|id| id != &file.id) {
            return Err(AppError::generic("云端路径身份已变化，请刷新索引"));
        }
        if let Some(cached) = cloud.tree.get(rel) {
            if cached.is_folder() || cached.id != file.id || cached.edited_time > file.edited_time {
                return Err(AppError::generic("云端索引已有其他版本，请刷新后重试"));
            }
            if cached.edited_time == file.edited_time && cached.size == file.size {
                return Ok(());
            }
        } else if cloud.path_to_id.values().any(|id| id == &file.id) {
            // 同一身份正在移动，不创建第二个索引位置。
            return Ok(());
        }
        cloud.path_to_id.insert(rel.into(), file.id.clone());
        cloud.tree.insert(rel.into(), file.clone());
        Ok(())
    }

    /// 向云树插入条目。
    pub fn cloud_tree_insert(&self, rel: String, file: DriveFile) {
        self.cloud.lock().tree.insert(rel, file);
    }

    /// 向路径索引插入条目。
    pub fn path_to_id_insert(&self, rel: String, id: String) {
        self.cloud.lock().path_to_id.insert(rel, id);
    }

    /// 原子写入一条云端条目及其路径索引（上传/建目录成功后的增量合并）。
    pub fn cloud_entry_insert(&self, rel: String, file: DriveFile) {
        let mut cloud = self.cloud.lock();
        cloud.path_to_id.insert(rel.clone(), file.id.clone());
        cloud.tree.insert(rel, file);
    }

    /// 从云树移除条目。
    pub fn cloud_tree_remove(&self, rel: &str) {
        self.cloud.lock().tree.remove(rel);
    }

    /// 从路径索引移除条目。
    pub fn path_to_id_remove(&self, rel: &str) {
        self.cloud.lock().path_to_id.remove(rel);
    }

    /// 按相对路径读取云端 fileId（rename 身份核验等命令侧点查）。
    pub fn cloud_path_to_id_get(&self, rel: &str) -> Option<String> {
        self.cloud.lock().path_to_id.get(rel).cloned()
    }

    /// 按 fileId 反查云端相对路径（命令侧目录解析）。
    pub fn find_cloud_path_by_file_id(&self, file_id: &str) -> Option<String> {
        self.cloud
            .lock()
            .path_to_id
            .iter()
            .find_map(|(path, id)| (id == file_id).then(|| path.clone()))
    }

    /// 读取云端相对路径处的完整条目（命令侧只读点查）。
    pub fn cloud_file_at(&self, rel: &str) -> Option<DriveFile> {
        self.cloud.lock().tree.get(rel).cloned()
    }

    /// 在云树快照里按文件名做大小写不敏感的子串匹配，可选限定相对路径子树。
    ///
    /// 服务端 `fileName contains` 只做**前缀**匹配（华为官方定义），无法满足用户对
    /// 「包含」的预期；云树是已同步范围的权威路径快照，用它兜住真正的子串搜索。
    /// 结果按「目录优先 + 名称」排序，与文件列表口径一致。
    pub fn search_cloud_tree(&self, keyword: &str, scope: Option<&str>) -> Vec<DriveFile> {
        let needle = keyword.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let cloud = self.cloud.lock();
        let mut matches: Vec<DriveFile> = cloud
            .tree
            .iter()
            .filter(|(path, file)| {
                // 空 scope 表示整盘；否则只接受该目录及其后代。
                scope
                    .filter(|scope| !scope.is_empty())
                    .is_none_or(|scope| crate::core::paths::is_same_or_in_subtree(path, scope))
                    && file.name.to_lowercase().contains(&needle)
            })
            .map(|(_, file)| file.clone())
            .collect();
        matches.sort_by(|left, right| {
            right
                .is_folder()
                .cmp(&left.is_folder())
                .then_with(|| left.name.cmp(&right.name))
        });
        matches
    }

    /// 按 fileId 列出云端全部 (路径, 是否目录)（命令侧删除前的身份核验）。
    pub fn find_cloud_entries_by_file_id(&self, file_id: &str) -> Vec<(String, bool)> {
        self.cloud
            .lock()
            .tree
            .iter()
            .filter(|(_, file)| file.id == file_id)
            .map(|(path, file)| (path.clone(), file.is_folder()))
            .collect()
    }

    /// 从云树与路径索引中同时移除一棵子树（云端删除核验后的内存收敛）。
    pub fn remove_cloud_subtree(&self, root: &str) {
        let mut cloud = self.cloud.lock();
        let prefix = format!("{root}/");
        cloud
            .tree
            .retain(|path, _| path != root && !path.starts_with(&prefix));
        cloud
            .path_to_id
            .retain(|path, _| path != root && !path.starts_with(&prefix));
    }

    /// 命令侧远端移动/改名结算后，在一次锁获取内重键云端子树，
    /// 并把根条目替换为已核验的远端版本。
    pub fn rekey_cloud_subtree_after_remote_move(
        &self,
        old_root: &str,
        new_root: &str,
        root_file_id: &str,
        verified: &DriveFile,
    ) {
        let mut cloud = self.cloud.lock();
        let prefix = format!("{old_root}/");
        let stale_paths: Vec<String> = cloud
            .tree
            .keys()
            .filter(|path| path.as_str() == old_root || path.starts_with(&prefix))
            .cloned()
            .collect();
        let mut moved = Vec::with_capacity(stale_paths.len());
        for old_path in stale_paths {
            if let Some(file) = cloud.tree.remove(&old_path) {
                cloud.path_to_id.remove(&old_path);
                let suffix = old_path.strip_prefix(old_root).unwrap_or_default();
                moved.push((format!("{new_root}{suffix}"), file));
            }
        }
        for (path, mut file) in moved {
            if file.id == root_file_id {
                file = verified.clone();
            }
            cloud.path_to_id.insert(path.clone(), file.id.clone());
            cloud.tree.insert(path, file);
        }
    }

    /// 记录近期删除路径，抑制监听器振荡。
    pub fn add_recently_deleted(&self, rel: &str) {
        self.recently_deleted_paths
            .lock()
            .insert(rel.to_string(), chrono::Utc::now().timestamp_millis());
    }

    /// 返回云树 checkpoint 是否可信。
    pub(crate) fn cloud_tree_is_trusted(&self) -> bool {
        self.cloud.lock().trusted
    }

    /// 更新云树 checkpoint 信任状态。
    pub(super) fn set_cloud_tree_trusted(&self, trusted: bool) {
        self.cloud.lock().trusted = trusted;
    }

    /// 在一次锁获取内原子安装完整 checkpoint。
    fn install_cloud_checkpoint(&self, checkpoint: cloud_tree::CloudTreeCache) {
        let mut cloud = self.cloud.lock();
        cloud.tree = checkpoint.tree;
        cloud.path_to_id = checkpoint.path_to_id;
        cloud.root_folder_id = checkpoint.root_folder_id;
        cloud.cursor = checkpoint.cursor;
        cloud.trusted = true;
    }

    /// 返回云盘根目录 ID。
    pub(crate) fn root_folder_id(&self) -> Option<String> {
        self.cloud.lock().root_folder_id.clone()
    }

    /// 加载 checkpoint：返回 true 表示仍需增量 catch-up；返回 false 表示已构建、重放并提交全量 checkpoint。
    pub(super) async fn load_or_refresh_cloud_tree(&self, mount_dir: &str) -> AppResult<bool> {
        let _activity = self.begin_external_activity()?;
        let abs_dir = crate::core::paths::expand_tilde(mount_dir);
        let loaded_from_cache = if let Some(cache) = cloud_tree::load_persisted_cloud_tree(&abs_dir)
        {
            self.install_cloud_checkpoint(cache);
            // 持久化 checkpoint 可供增量重放，但 catch-up 完成前不能驱动破坏性决策。
            self.set_cloud_tree_trusted(false);
            true
        } else {
            self.set_cloud_tree_trusted(false);
            self.update_runtime_and_broadcast(|runtime| {
                runtime.is_indexing = true;
                runtime.sync_phase = Some(SYNC_PHASE_INDEXING_STARTUP.to_string());
            })?;
            let refresh_result = self.build_and_commit_full_checkpoint(&abs_dir).await;
            let refresh_succeeded = refresh_result.is_ok();
            let reset_result = self.update_runtime_and_broadcast(|runtime| {
                finish_indexing_phase(runtime, refresh_succeeded, SYNC_PHASE_PLANNING_STARTUP);
            });
            if refresh_result.is_err() {
                self.set_cloud_tree_trusted(false);
                self.restore_idle_runtime_after_error();
            }
            refresh_result?;
            reset_result?;
            false
        };
        Ok(loaded_from_cache)
    }

    /// 仅在云树可信时清理已删除墓碑。
    pub(super) fn purge_deleted_tombstones_if_trusted(
        &self,
        blocked_changes: &[crate::sync::path_recovery::BlockedPathChange],
    ) -> AppResult<()> {
        if !self.cloud_tree_is_trusted() {
            return Err(AppError::generic("云端树尚未 catch-up，拒绝清理墓碑"));
        }
        let conn = self.db.lock();
        let cloud = self.cloud.lock();
        let to_purge: Vec<String> = {
            let mut statement = conn
                .prepare("SELECT local_path, file_id FROM sync_items WHERE status=?1")
                .map_err(|error| AppError::generic(format!("查询墓碑失败：{error}")))?;
            let rows = statement
                .query_map(rusqlite::params![repository::sync_status::DELETED], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|error| AppError::generic(format!("读取墓碑失败：{error}")))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| AppError::generic(format!("读取墓碑失败：{error}")))?
                .into_iter()
                .filter(|(path, file_id)| {
                    !is_blocked_path_identity(Some(path), Some(file_id), blocked_changes)
                })
                .filter(|(path, _)| !cloud.tree.contains_key(path))
                .map(|(path, _)| path)
                .collect()
        };
        drop(cloud);
        for path in &to_purge {
            conn.execute(
                "DELETE FROM sync_items WHERE local_path=?1 AND status=?2",
                rusqlite::params![path, repository::sync_status::DELETED],
            )
            .map_err(|error| AppError::generic(format!("清理墓碑失败：{error}")))?;
        }
        if !to_purge.is_empty() {
            tracing::info!(count = to_purge.len(), "已清理可信云树中不存在的墓碑");
        }
        Ok(())
    }

    /// 设置当前同步阶段并广播。
    fn set_phase(&self, phase: &str) -> AppResult<()> {
        self.update_runtime_and_broadcast(|runtime| {
            runtime.sync_phase = Some(phase.to_string());
        })?;
        Ok(())
    }

    /// 构建、重放并原子安装全量 checkpoint。
    async fn build_and_commit_full_checkpoint(&self, abs_dir: &str) -> AppResult<()> {
        let result = async {
            self.ensure_cycle_active()?;
            let start_cursor = self.start_cursor_source.get_start_cursor().await?;
            self.ensure_cycle_active()?;
            let (mut tree, mut path_to_id, root_folder_id) =
                cloud_tree::refresh_cloud_tree(&self.files_api, &self.mount, abs_dir).await?;
            self.ensure_cycle_active()?;
            let (changes, final_cursor) = self.changes_api.list_all_changes(&start_cursor).await?;
            Self::apply_changes_to_candidate(
                &mut tree,
                &mut path_to_id,
                root_folder_id.as_deref(),
                &changes,
            )?;
            let checkpoint = cloud_tree::CloudTreeCache::new_trusted(
                root_folder_id,
                tree,
                path_to_id,
                final_cursor,
            )?;
            self.ensure_cycle_active()?;
            cloud_tree::persist_cloud_checkpoint(abs_dir, &checkpoint)?;
            self.last_checkpoint_persist_ms
                .store(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
            self.ensure_cycle_active()?;
            self.install_cloud_checkpoint(checkpoint);
            if let Ok(legacy_cursor) = crate::core::cache_paths::changes_cursor_file(abs_dir) {
                let _ = std::fs::remove_file(legacy_cursor);
            }
            self.incremental_since_full.store(0, Ordering::Relaxed);
            Ok(())
        }
        .await;
        if result.is_err() {
            // 失败时保留旧树用于非破坏性展示，同时撤销删除与清理所需的信任。
            self.set_cloud_tree_trusted(false);
        }
        result
    }

    /// 在同步周期中执行全量云树刷新。
    pub(super) async fn refresh_cloud_full_for_cycle(&self) -> AppResult<()> {
        let _activity = self.begin_external_activity()?;
        let mount_dir = self.mount_dir.lock().clone().unwrap_or_default();
        let abs_dir = crate::core::paths::expand_tilde(&mount_dir);

        // 刷新期间显式发布索引状态。
        self.update_runtime_and_broadcast(|runtime| {
            runtime.is_indexing = true;
            runtime.sync_phase = Some(SYNC_PHASE_INDEXING_MANUAL.to_string());
        })?;
        // 无论成功失败都复位索引状态。
        let refresh_result = self.build_and_commit_full_checkpoint(&abs_dir).await;
        self.ensure_cycle_active()?;
        let refresh_succeeded = refresh_result.is_ok();
        let reset_result = self.update_runtime_and_broadcast(|runtime| {
            finish_indexing_phase(runtime, refresh_succeeded, SYNC_PHASE_SYNCING_MANUAL);
        });
        match refresh_result {
            Ok(()) => {
                reset_result?;
            }
            Err(error) => {
                let _ = reset_result;
                return Err(error);
            }
        }
        Ok(())
    }

    /// 运行容错的自动云树刷新。
    pub(super) async fn run_auto_cloud_refresh(self: &Arc<Self>) {
        let result = self.run_sync_cycle("auto-cloud-refresh").await;
        if let Err(e) = result {
            tracing::warn!(error = %e, "自动云端刷新失败（忽略，下次定时重试）");
        }
    }

    /// 在同步周期中优先执行增量云树刷新。
    pub(super) async fn refresh_cloud_incremental_for_cycle(&self) -> AppResult<()> {
        let _activity = self.begin_external_activity()?;
        let mount_dir = self.mount_dir.lock().clone().unwrap_or_default();
        let abs_dir = crate::core::paths::expand_tilde(&mount_dir);

        // 具体阶段由增量/全量选择逻辑设置。
        self.update_runtime_and_broadcast(|runtime| runtime.is_indexing = true)?;

        // 增量失败或缺少 cursor 时回退全量刷新。
        let refresh_result = self.try_incremental_or_full_refresh(&abs_dir).await;
        // 仅在确有云端变更应用时通知前端刷新内容；无变化周期不置位，
        // 避免每个定时周期都触发前端列表重载（loading 遮罩闪烁）。
        let changed = refresh_result
            .as_ref()
            .map(|changed| *changed)
            .unwrap_or(false);
        let refresh_succeeded = refresh_result.is_ok();

        // 成功时直接进入同步阶段，避免运行中短暂发布空 phase。
        let reset_result = self.update_runtime_and_broadcast(|runtime| {
            finish_indexing_phase(
                runtime,
                refresh_succeeded,
                SYNC_PHASE_SYNCING_AUTO_INCREMENTAL,
            );
            runtime.content_changed = changed;
        });

        match refresh_result {
            Ok(_) => {
                reset_result?;
            }
            Err(error) => {
                let _ = reset_result;
                return Err(error);
            }
        }
        Ok(())
    }

    /// 优先增量刷新，必要时 fail-closed 回退全量刷新。
    /// 返回是否确有云端变更被应用（增量按 changes 计数，全量保守视为有变更）。
    async fn try_incremental_or_full_refresh(&self, abs_dir: &str) -> AppResult<bool> {
        let saved_cursor = self.cloud.lock().cursor.clone();
        let consecutive = self.incremental_since_full.load(Ordering::Relaxed);
        let force_full = consecutive >= INCREMENTAL_FORCED_FULL_THRESHOLD;
        if force_full {
            tracing::info!(
                consecutive,
                threshold = INCREMENTAL_FORCED_FULL_THRESHOLD,
                "连续增量达阈值，强制全量 BFS 纠偏"
            );
        }

        // 已校验 checkpoint 可用于增量重放，但 catch-up 前仍保持不可信。
        if !force_full {
            if let Some(cursor) = saved_cursor.filter(|cursor| !cursor.trim().is_empty()) {
                self.set_phase(SYNC_PHASE_QUERYING_CHANGES)?;
                let incremental = async {
                    let (changes, final_cursor) =
                        self.changes_api.list_all_changes(&cursor).await?;
                    self.ensure_cycle_active()?;
                    // 变更计数需在 moves 前取，用于判断是否通知前端刷新
                    let changed = !changes.is_empty();
                    let (mut tree, mut path_to_id, root_folder_id) = {
                        let cloud = self.cloud.lock();
                        (
                            cloud.tree.clone(),
                            cloud.path_to_id.clone(),
                            cloud.root_folder_id.clone(),
                        )
                    };
                    Self::apply_changes_to_candidate(
                        &mut tree,
                        &mut path_to_id,
                        root_folder_id.as_deref(),
                        &changes,
                    )?;
                    let checkpoint = cloud_tree::CloudTreeCache::new_trusted(
                        root_folder_id,
                        tree,
                        path_to_id,
                        final_cursor.clone(),
                    )?;
                    self.ensure_cycle_active()?;
                    // 空增量周期合并落盘；内存态始终安装（cursor 需前进而不管落盘与否）。
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let cursor_advanced = final_cursor != cursor;
                    let should_persist = should_persist_incremental_checkpoint(
                        changed,
                        cursor_advanced,
                        self.last_checkpoint_persist_ms.load(Ordering::Relaxed),
                        now_ms,
                    );
                    if should_persist {
                        cloud_tree::persist_cloud_checkpoint(abs_dir, &checkpoint)?;
                        self.last_checkpoint_persist_ms
                            .store(now_ms, Ordering::Relaxed);
                    } else {
                        tracing::debug!(
                            changed,
                            cursor_advanced,
                            "空增量周期合并落盘窗口内，跳过本次 checkpoint 写盘"
                        );
                    }
                    self.ensure_cycle_active()?;
                    self.install_cloud_checkpoint(checkpoint);
                    self.incremental_since_full.fetch_add(1, Ordering::Relaxed);
                    Ok::<bool, AppError>(changed)
                }
                .await;
                match incremental {
                    Ok(changed) => return Ok(changed),
                    Err(error) if error.is_transient() => {
                        // 瞬时网络/token 错误：全量 BFS 同样依赖网络，立即回退大概率再失败
                        // 并浪费一次全量扫描。候选树为克隆、cursor 未推进，活动状态无任何
                        // 变更，撤销信任后保留现场，等待下一周期用同一 cursor 增量补跑。
                        self.set_cloud_tree_trusted(false);
                        tracing::info!(%error, "增量刷新遇到瞬时错误，保留 cursor 等待下一周期重试");
                        return Err(error);
                    }
                    Err(error) => {
                        self.set_cloud_tree_trusted(false);
                        tracing::warn!(%error, "增量 checkpoint 失败，保留旧盘并回退可信全量刷新");
                    }
                }
            }
        }

        self.set_phase(SYNC_PHASE_INDEXING_AUTO_FULL)?;
        // 全量 BFS 不做差异比对，保守视为有变更
        self.build_and_commit_full_checkpoint(abs_dir)
            .await
            .map(|_| true)
    }

    /// 将 changes 批量应用到候选树；无法安全解析时直接失败。
    fn apply_changes_to_candidate(
        tree: &mut HashMap<String, DriveFile>,
        path_to_id: &mut HashMap<String, String>,
        root_folder_id: Option<&str>,
        changes: &[crate::drive::changes_api::Change],
    ) -> AppResult<()> {
        use crate::drive::changes_api::ChangeKind;
        // 反向索引用于按 fileId 定位旧路径和父目录。
        let mut id_to_path: HashMap<String, String> = path_to_id
            .iter()
            .map(|(path, id)| (id.clone(), path.clone()))
            .collect();
        if let Some(root_id) = root_folder_id.filter(|id| !id.trim().is_empty()) {
            id_to_path.insert(root_id.to_string(), String::new());
        }

        // 所有变更先应用到候选树，任一歧义都会放弃整批提交。
        for change in changes {
            match change.kind {
                ChangeKind::Removed => {
                    // 删除墓碑递归移除整棵子树及双向索引。
                    let Some(relative_path) = id_to_path.get(change.file_id()).cloned() else {
                        // 已从候选树删除的墓碑按幂等空操作处理。
                        continue;
                    };
                    if relative_path.is_empty() {
                        return Err(AppError::generic("Changes 试图删除云盘根目录"));
                    }

                    let prefix = format!("{relative_path}/");
                    let removed_paths: Vec<String> = tree
                        .keys()
                        .filter(|path| *path == &relative_path || path.starts_with(&prefix))
                        .cloned()
                        .collect();
                    for path in removed_paths {
                        tree.remove(&path);
                        if let Some(id) = path_to_id.remove(&path) {
                            id_to_path.remove(&id);
                        }
                    }
                }
                ChangeKind::Modified => {
                    // 修改事件必须携带可构造完整路径的文件与唯一父目录。
                    let file = change.file().ok_or_else(|| {
                        AppError::generic(format!(
                            "非删除 Change 缺少完整文件：{}",
                            change.file_id()
                        ))
                    })?;
                    crate::core::paths::validate_path_segment(&file.name)?;
                    let parents = file.parent_folder.as_ref().ok_or_else(|| {
                        AppError::generic(format!("Change {} 缺少 parentFolder", change.file_id()))
                    })?;
                    if parents.len() != 1 || parents[0].trim().is_empty() {
                        return Err(AppError::generic(format!(
                            "Change {} 的多父目录/空父目录语义不受支持",
                            change.file_id()
                        )));
                    }
                    let parent_id = &parents[0];
                    if parent_id == change.file_id() {
                        return Err(AppError::generic("Change 的 parentFolder 指向自身"));
                    }
                    let parent_path = id_to_path.get(parent_id).cloned().ok_or_else(|| {
                        AppError::generic(format!(
                            "Change {} 的 parentFolder {} 无法映射到可信路径",
                            change.file_id(),
                            parent_id
                        ))
                    })?;
                    let desired_path = if parent_path.is_empty() {
                        file.name.clone()
                    } else {
                        format!("{parent_path}/{}", file.name)
                    };

                    // 已知 fileId 路径变化时原子重键整棵子树。
                    if let Some(existing_path) = id_to_path.get(change.file_id()).cloned() {
                        if existing_path.is_empty() {
                            return Err(AppError::generic("Changes 不支持修改云盘根目录"));
                        }
                        if existing_path != desired_path {
                            if desired_path.starts_with(&format!("{existing_path}/")) {
                                return Err(AppError::generic("Change 试图把目录移动到自身子树"));
                            }
                            Self::rekey_candidate_subtree(
                                tree,
                                path_to_id,
                                &mut id_to_path,
                                &existing_path,
                                &desired_path,
                            )?;
                        }
                    } else if let Some(existing_id) = path_to_id.get(&desired_path) {
                        if existing_id != change.file_id() {
                            return Err(AppError::generic(format!(
                                "Change 目标路径冲突：{desired_path}"
                            )));
                        }
                    };

                    // 最后写入三份索引，保持路径与 fileId 一一对应。
                    tree.insert(desired_path.clone(), file.clone());
                    path_to_id.insert(desired_path.clone(), change.file_id().to_string());
                    id_to_path.insert(change.file_id().to_string(), desired_path);
                }
            }
        }
        Ok(())
    }

    /// 在候选树及双向索引中原子重键子树。
    fn rekey_candidate_subtree(
        tree: &mut HashMap<String, DriveFile>,
        path_to_id: &mut HashMap<String, String>,
        id_to_path: &mut HashMap<String, String>,
        old_root: &str,
        new_root: &str,
    ) -> AppResult<()> {
        let old_prefix = format!("{old_root}/");
        let moved_paths: Vec<String> = tree
            .keys()
            .filter(|path| path.as_str() == old_root || path.starts_with(&old_prefix))
            .cloned()
            .collect();
        if moved_paths.is_empty() {
            return Err(AppError::generic(format!(
                "Change 引用的旧路径不在候选树：{old_root}"
            )));
        }
        let moved_set: std::collections::HashSet<&str> =
            moved_paths.iter().map(String::as_str).collect();
        let targets: Vec<(String, String)> = moved_paths
            .iter()
            .map(|old_path| {
                let suffix = old_path.strip_prefix(old_root).unwrap_or_default();
                (old_path.clone(), format!("{new_root}{suffix}"))
            })
            .collect();
        for (_, target) in &targets {
            if tree.contains_key(target) && !moved_set.contains(target.as_str()) {
                return Err(AppError::generic(format!(
                    "Change 移动/改名目标路径已存在：{target}"
                )));
            }
        }

        let mut moved = Vec::with_capacity(targets.len());
        for (old_path, new_path) in targets {
            let file = tree
                .remove(&old_path)
                .ok_or_else(|| AppError::generic(format!("候选树移动时路径消失：{old_path}")))?;
            let file_id = path_to_id.remove(&old_path).ok_or_else(|| {
                AppError::generic(format!("候选路径索引移动时路径消失：{old_path}"))
            })?;
            id_to_path.remove(&file_id);
            moved.push((new_path, file_id, file));
        }
        for (new_path, file_id, file) in moved {
            id_to_path.insert(file_id.clone(), new_path.clone());
            path_to_id.insert(new_path.clone(), file_id);
            tree.insert(new_path, file);
        }
        Ok(())
    }
}

/// 覆盖索引退出时活动 phase 连续性的核心合同。
#[cfg(test)]
mod phase_tests {
    use super::{finish_indexing_phase, RuntimeStatus, SYNC_PHASE_PLANNING_STARTUP};

    /// 刷新失败只退出 indexing，必须保留原活动 phase 供错误终态原子清理。
    #[test]
    fn failed_refresh_preserves_active_phase() {
        let mut runtime = RuntimeStatus {
            is_running: true,
            is_indexing: true,
            sync_phase: Some("indexing-startup".to_string()),
            ..RuntimeStatus::default()
        };

        finish_indexing_phase(&mut runtime, false, SYNC_PHASE_PLANNING_STARTUP);

        assert!(!runtime.is_indexing);
        assert_eq!(runtime.sync_phase.as_deref(), Some("indexing-startup"));
    }

    /// 刷新成功退出 indexing 并直接推进至下一活动阶段。
    #[test]
    fn successful_refresh_advances_phase() {
        let mut runtime = RuntimeStatus {
            is_running: true,
            is_indexing: true,
            sync_phase: Some("indexing-startup".to_string()),
            ..RuntimeStatus::default()
        };

        finish_indexing_phase(&mut runtime, true, SYNC_PHASE_PLANNING_STARTUP);

        assert!(!runtime.is_indexing);
        assert_eq!(
            runtime.sync_phase.as_deref(),
            Some(SYNC_PHASE_PLANNING_STARTUP)
        );
    }
}

/// 覆盖空增量 checkpoint 落盘合并决策的核心合同：变更立即落盘、不变跳过、
/// 仅 cursor 前进按时间合并。该决策依赖私有实现，无法经公开合同覆盖。
#[cfg(test)]
mod checkpoint_persist_tests {
    use super::should_persist_incremental_checkpoint;

    /// 有实际变更时无视合并窗口立即落盘。
    #[test]
    fn changed_checkpoint_persists_immediately() {
        assert!(should_persist_incremental_checkpoint(
            true,
            false,
            i64::MAX,
            i64::MAX
        ));
        assert!(should_persist_incremental_checkpoint(true, true, 0, 1_000));
    }

    /// 无变更且 cursor 未前进时完全跳过落盘。
    #[test]
    fn empty_cycle_without_cursor_advance_skips_persist() {
        assert!(!should_persist_incremental_checkpoint(
            false,
            false,
            0,
            i64::MAX
        ));
    }

    /// 仅 cursor 前进时按时间合并：窗口内跳过，窗口外落盘。
    #[test]
    fn cursor_only_advance_coalesces_by_time() {
        // 启动后首轮（last=0，now 为真实 epoch 毫秒）应落盘。
        assert!(should_persist_incremental_checkpoint(
            false,
            true,
            0,
            1_800_000_000_000
        ));
        // 窗口内跳过。
        assert!(!should_persist_incremental_checkpoint(
            false,
            true,
            10_000,
            10_000 + 59_999
        ));
        // 窗口外落盘。
        assert!(should_persist_incremental_checkpoint(
            false,
            true,
            10_000,
            10_000 + 60_000
        ));
    }
}
