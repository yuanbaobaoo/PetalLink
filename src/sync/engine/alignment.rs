//! 手动对齐只处理用户选择的对象，复用三方决策和持久传输，不产生删除动作。

use super::SyncEngine;
use crate::data::repository::{self, transfer_direction, TransferTask};
use crate::drive::models::DriveFile;
use crate::error::{AppError, AppResult};
use crate::mount::manager::LocalFileEntry;
use crate::sync::download_guard;
use crate::sync::hydration::{
    inspect_destination, resolve_destination, validate_safe_parent_chain,
};
use crate::sync::planner::DbSnapshotEntry;
use crate::sync::state::{SyncAction, SyncActionType};
use crate::sync::task_runner::{same_transfer_intent, TaskDisposition};
use crate::sync::transfer_state::{TransferOperation, TransferState};
use std::sync::Arc;

/// 区分已完成与已投递，避免把入队误报为同步成功。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum AlignOutcome {
    /// 双方均与基线一致。
    Current,
    /// 上传任务已投递。
    UploadQueued,
    /// 下载任务已投递。
    DownloadQueued,
    /// 已安全保留冲突版本。
    ConflictSaved,
    /// 同路径已有活动任务。
    Busy,
}

/// 目录先完整收集决策，再按原快照投递，禁止重新读取文件生成覆盖许可。
pub(super) enum Alignment {
    /// 由传输队列结算。
    Transfer(Box<TransferTask>),
    /// 同一意图已经由后台队列接管。投递阶段复核原任务，避免再次调度。
    Existing(Box<TransferTask>),
    /// 需要先落地冲突副本。
    Conflict(Box<SyncAction>),
    /// 已一致，无需任务。
    Current,
    /// 等待现有意图完成。
    Busy,
}

impl SyncEngine {
    /// 只读取所选文件，避免点击单文件触发全盘动作。
    pub async fn align_file(self: &Arc<Self>, file_id: &str, rel: &str) -> AppResult<AlignOutcome> {
        self.ensure_available()?;
        crate::core::paths::validate_relative_path(rel, false)?;
        self.check_path_allowed(rel)?;
        // 先取得周期许可，再登记活动，避免与关闭屏障相互等待。
        let owner = self.cycle.lock_owner().await;
        self.ensure_available()?;
        let _guard = self
            .try_begin_folder_sync_guard()
            .ok_or_else(|| AppError::generic("目录正在规划，请稍后重试"))?;
        drop(owner);
        let _activity = self.begin_path_activity(rel)?;
        let cloud = self.files_api.get(file_id).await?;
        if cloud.id != file_id
            || cloud.name != rel.rsplit('/').next().unwrap_or_default()
            || cloud.is_folder()
        {
            return Err(AppError::generic("云端文件身份或名称已变化，请刷新列表"));
        }
        let parent = rel.rsplit_once('/').map(|(p, _)| p);
        let expected_parent = match parent {
            Some(path) => self.cloud_path_to_id_get(path),
            None => self.root_folder_id(),
        };
        if let Some(id) = expected_parent {
            if !cloud
                .parent_folder
                .as_ref()
                .is_some_and(|ids| ids.contains(&id))
            {
                return Err(AppError::generic("云端文件位置已变化，请刷新列表"));
            }
        } else if !self
            .cloud_file_at(rel)
            .is_some_and(|file| file.id == file_id)
        {
            return Err(AppError::generic("无法确认文件所在目录，请刷新索引"));
        }
        let plan = self.plan_alignment(rel, &cloud).await?;
        self.dispatch_alignment(plan).await
    }

    /// 只使用相同身份的唯一同步基线。没有内容证据时不猜测修改方向。
    pub(super) async fn plan_alignment(
        &self,
        rel: &str,
        cloud: &DriveFile,
    ) -> AppResult<Alignment> {
        self.ensure_available()?;
        self.check_path_allowed(rel)?;
        if cloud.is_folder()
            || cloud.id.is_empty()
            || cloud.size < 0
            || rel
                .split('/')
                .any(|part| self.skip_matcher.should_skip(part))
        {
            return Err(AppError::generic("目标不是可同步文件或已被排除"));
        }
        let edited = cloud
            .edited_time
            .ok_or_else(|| AppError::generic("云端缺少文件版本，已停止对齐"))?
            .timestamp_millis();
        let mount = self
            .mount
            .as_ref()
            .ok_or_else(|| AppError::generic("挂载目录未配置"))?;
        let (record, active) = {
            let conn = self.db.lock();
            let mut active = None;
            for task in repository::list_by_relative_path(&conn, rel)? {
                let state = task
                    .state_kind()
                    .map_err(|e| AppError::generic(e.to_string()))?;
                if state == crate::sync::transfer_state::TransferState::Failed {
                    return Err(AppError::generic(
                        "该文件存在失败任务，请在任务队列核对原因后重试或取消",
                    ));
                }
                if state.occupies_path(task.remote_result_file_id.as_deref()) {
                    // 只允许复用唯一、正在排队或执行的任务；未决写入、重复占位仍然隔离。
                    if active.is_some()
                        || !can_reuse(&task, state)
                        || task.file_id.as_deref() != Some(&cloud.id)
                    {
                        return Ok(Alignment::Busy);
                    }
                    active = Some(task);
                }
            }
            let record = repository::find_by_file_id(&conn, &cloud.id)?;
            let rows = repository::find_by_local_path(&conn, rel)?;
            if rows.len() > 1
                || rows.iter().any(|r| r.file_id != cloud.id)
                || record.as_ref().is_some_and(|r| {
                    r.local_path != rel
                        || r.is_folder
                        || r.status == repository::sync_status::DELETED
                })
            {
                return Err(AppError::generic("文件身份不一致，已保留原文件"));
            }
            (record, active)
        };
        let (_, dest) = resolve_destination(mount.mount_dir(), &cloud.id, rel, record.as_ref())?;
        validate_safe_parent_chain(mount.mount_dir(), &dest, true)?;
        let snapshot = inspect_destination(&dest)?;
        download_guard::check_owner(&dest, &cloud.id)?;
        let parent = cloud
            .parent_folder
            .as_ref()
            .and_then(|p| p.first().cloned())
            .or_else(|| record.as_ref().and_then(|r| r.parent_folder_id.clone()));
        // 占位和缺失只允许首次下载。普通文件必须通过可信版本比较。
        let operation = if let Some(local) = snapshot {
            let Some(base) = record.as_ref().filter(|r| {
                r.local_mtime.is_some()
                    && r.local_size.is_some()
                    && r.cloud_edited_time.is_some()
                    && r.status != repository::sync_status::CLOUD_ONLY
            }) else {
                if active.is_some() {
                    return Ok(Alignment::Busy);
                }
                if let Some(hash) = cloud
                    .content_hash
                    .as_ref()
                    .filter(|v| v.len() == 64 && local.size == cloud.size)
                {
                    let actual = crate::mount::file_hasher::hash_file(&dest)
                        .await
                        .map_err(|error| AppError::generic(error.to_string()))?;
                    if actual.eq_ignore_ascii_case(hash) && inspect_destination(&dest)? == snapshot
                    {
                        return Ok(Alignment::Current);
                    }
                }
                return Err(AppError::generic(
                    "缺少可信同步基线，已保留双方文件，请核对内容",
                ));
            };
            let db = DbSnapshotEntry {
                file_id: base.file_id.clone(),
                local_mtime: base.local_mtime,
                local_size: base.local_size,
                cloud_edited_time: base.cloud_edited_time,
                status: base.status,
                is_folder: false,
            };
            let entry = LocalFileEntry {
                absolute_path: dest.clone(),
                relative_path: rel.into(),
                mtime: local.mtime,
                size: local.size as u64,
                is_folder: false,
                is_placeholder: false,
            };
            if crate::sync::planner::version_regressed(cloud, &db) {
                return Err(AppError::RemoteVersionChanged {
                    message: "远端版本早于已确认基线，已保留双方文件，等待重新核验".into(),
                });
            }
            let action = self.planner.plan_existing_file(rel, &entry, cloud, &db);
            tracing::info!(rel,local_size=local.size,baseline_size=?base.local_size,cloud_size=cloud.size,
                action=?action.as_ref().map(|a|&a.action_type),"手动双端对齐决策");
            let Some(mut action) = action else {
                return Ok(if active.is_some() {
                    Alignment::Busy
                } else {
                    Alignment::Current
                });
            };
            action.parent_file_id = parent.clone();
            match action.action_type {
                SyncActionType::Upload => TransferOperation::Update,
                SyncActionType::Download => TransferOperation::DownloadUpdate,
                SyncActionType::CreateConflictCopy if active.is_some() => {
                    return Ok(Alignment::Busy)
                }
                SyncActionType::CreateConflictCopy => {
                    return Ok(Alignment::Conflict(Box::new(action)))
                }
                _ => return Err(AppError::generic("对齐不允许此操作")),
            }
        } else {
            TransferOperation::Download
        };
        // 本地文件监听可能早于下一次增量刷新，投递下载前先更新同路径版本。
        if active.is_none()
            && matches!(
                operation,
                TransferOperation::Download | TransferOperation::DownloadUpdate
            )
        {
            self.observe_remote_version(rel, cloud)?;
        }
        let direction = match operation {
            TransferOperation::Update => transfer_direction::UPLOAD,
            TransferOperation::DownloadUpdate => transfer_direction::DOWNLOAD_UPDATE,
            _ => transfer_direction::DOWNLOAD,
        };
        let requested = TransferTask {
            direction,
            file_id: Some(cloud.id.clone()),
            local_path: Some(dest.to_string_lossy().into_owned()),
            relative_path: Some(rel.into()),
            name: cloud.name.clone(),
            total_size: if operation == TransferOperation::Update {
                snapshot.map_or(0, |s| s.size)
            } else {
                cloud.size
            },
            created_at: chrono::Utc::now().timestamp_millis(),
            parent_file_id: parent,
            operation: Some(operation.into()),
            source_mtime: snapshot.map(|s| s.mtime),
            source_size: snapshot.map(|s| s.size),
            expected_cloud_edited_time: Some(edited),
            ..TransferTask::fresh_intent()
        };
        // 不能只看同路径。方向、父目录、远端预期版本和本地源快照必须逐项一致。
        Ok(match active {
            Some(task) if same_transfer_intent(&task, &requested) => {
                Alignment::Existing(Box::new(task))
            }
            Some(_) => Alignment::Busy,
            None => Alignment::Transfer(Box::new(requested)),
        })
    }

    /// 重用传输准入和冲突副本发布流程，不允许直接覆盖任一方。
    pub(super) async fn dispatch_alignment(
        self: &Arc<Self>,
        plan: Alignment,
    ) -> AppResult<AlignOutcome> {
        self.ensure_available()?;
        match plan {
            Alignment::Current => Ok(AlignOutcome::Current),
            Alignment::Busy => Ok(AlignOutcome::Busy),
            Alignment::Existing(task) => {
                // 目录会先收集所有计划。期间被取消、替换或转入核验的行不可计入已投递。
                let Some(row) = repository::get_transfer_by_id(&self.db.lock(), task.id)? else {
                    return Ok(AlignOutcome::Busy);
                };
                if !same_transfer_intent(&row, &task) {
                    return Ok(AlignOutcome::Busy);
                }
                let state = row
                    .state_kind()
                    .map_err(|e| AppError::generic(e.to_string()))?;
                if state == TransferState::Completed {
                    return Ok(AlignOutcome::Current);
                }
                if !can_reuse(&row, state) {
                    return Ok(AlignOutcome::Busy);
                }
                tracing::info!(task_id = row.id, "双端对齐复用同一版本的活动传输");
                Ok(if row.direction == transfer_direction::UPLOAD {
                    AlignOutcome::UploadQueued
                } else {
                    AlignOutcome::DownloadQueued
                })
            }
            Alignment::Transfer(task) => {
                let upload = task.direction == transfer_direction::UPLOAD;
                let enqueued = self.task_runner()?.enqueue(*task)?;
                if enqueued.disposition == TaskDisposition::BlockedByActiveIntent {
                    return Ok(AlignOutcome::Busy);
                }
                self.spawn_background_transfer(enqueued.task_id);
                Ok(if upload {
                    AlignOutcome::UploadQueued
                } else {
                    AlignOutcome::DownloadQueued
                })
            }
            Alignment::Conflict(action) => {
                let executor = self
                    .executor
                    .as_ref()
                    .ok_or_else(|| AppError::generic("冲突处理器尚未就绪"))?;
                let actions = [*action];
                let results = executor.execute_all(&actions).await;
                let result = results
                    .first()
                    .ok_or_else(|| AppError::generic("冲突结果缺失"))?;
                if !result.success {
                    return Err(AppError::generic(
                        result
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "冲突副本未能保存".into()),
                    ));
                }
                self.apply_results(&actions, &results)?;
                self.update_runtime_and_broadcast(|r| r.content_changed = true)?;
                Ok(AlignOutcome::ConflictSaved)
            }
        }
    }
}

/// 仅复用仍有自动执行路径且没有未结算远端结果的传输。
fn can_reuse(task: &TransferTask, state: TransferState) -> bool {
    matches!(
        state,
        TransferState::Pending
            | TransferState::Running
            | TransferState::WaitingForNetwork
            | TransferState::BackingOff
    ) && task.remote_result_file_id.is_none()
}
