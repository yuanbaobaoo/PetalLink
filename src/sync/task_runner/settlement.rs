//! 提供任务结果结算与失败恢复流程。

use std::path::Path;

use super::contracts::{TaskDisposition, TaskExecutionOutcome};
use super::persistence::{mark_compatibility_sync_failed, transition_error};
use super::preflight::PreflightFailure;
use super::TaskRunner;
use crate::data::repository::{self, ColumnPatch, TransferPatch, TransferTask};
use crate::error::{AppError, AppResult};
use crate::sync::retry_policy::{
    classify_transfer_error, retry_jitter_ms, RecoveryContext, RecoveryDecision,
};
use crate::sync::transfer_state::{TransferErrorKind, TransferOperation, TransferState};
use crate::sync::user_messages::simplify_sync_error;
use rusqlite::OptionalExtension;

/// 单个持久任务允许的最大自动重试次数。
const MAX_AUTOMATIC_ATTEMPTS: u32 = 5;
/// 等待网络任务重新检查的间隔（毫秒）。
///
/// 网络边沿只是「可能已恢复」的提示，恢复确认必须有一条兜底时间线；
/// 取 60 秒与自动刷新周期一致，避免离线任务永久停在 WaitingForNetwork。
const NETWORK_WAIT_RECHECK_MS: i64 = 60_000;

impl TaskRunner {
    /// 根据错误分类持久化失败或恢复状态。
    pub(super) fn settle_error(
        &self,
        running: &TransferTask,
        error: AppError,
    ) -> AppResult<TaskExecutionOutcome> {
        // 统一分类决定是否等待、退避、核验或永久失败。
        let operation = running
            .operation_kind()
            .map_err(transition_error)?
            .ok_or_else(|| AppError::generic("任务缺少 operation"))?;
        // 版本失效不消耗重试预算，也不能标记内容同步失败。下轮只接受新的传输意图。
        if matches!(error, AppError::RemoteVersionChanged { .. })
            && matches!(
                operation,
                TransferOperation::Download | TransferOperation::DownloadUpdate
            )
        {
            self.transition_failure(
                running,
                TransferState::RestartRequired,
                TransferErrorKind::RemoteChanged,
                "云端版本已改变，等待刷新后重新规划。",
            )?;
            return Ok(TaskExecutionOutcome {
                cloud_file: None,
                disposition: TaskDisposition::RestartRequired,
            });
        }
        // 本轮消耗的尝试次数（用于抖动与预算判定，尚未加一）。
        let attempt_before = running.attempt_count.max(0) as u32;
        let classified = classify_transfer_error(
            &error,
            RecoveryContext {
                operation,
                attempt_count: attempt_before,
                now_ms: (self.now_ms)(),
                // 抖动按任务 ID 与轮次确定性生成，避免一批任务同秒重试。
                jitter_ms: retry_jitter_ms(attempt_before, running.id),
                auth_already_replayed: false,
                max_attempts: MAX_AUTOMATIC_ATTEMPTS,
            },
        );
        // 只有真正消耗预算的错误增加尝试次数。
        let attempts = running
            .attempt_count
            .saturating_add(i64::from(classified.consumes_retry_budget));
        // 恢复决策同时确定持久状态、对外结果和下一次唤醒时间。
        let (state, disposition, next_retry_at) = match classified.decision {
            // 等待网络同样要留下恢复截止时间：否则离线任务只能等下一次
            // ONLINE_RECOVERY 周期，网络早已恢复也可能长时间停滞（D5）。
            RecoveryDecision::WaitForNetwork => (
                TransferState::WaitingForNetwork,
                Some(TaskDisposition::WaitingForNetwork),
                Some((self.now_ms)().saturating_add(NETWORK_WAIT_RECHECK_MS)),
            ),
            RecoveryDecision::Backoff { next_retry_at } => (
                TransferState::BackingOff,
                Some(TaskDisposition::BackingOff),
                Some(next_retry_at),
            ),
            RecoveryDecision::VerifyRemote => (
                TransferState::VerifyingRemote,
                Some(TaskDisposition::VerifyingRemote),
                Some((self.now_ms)().saturating_add(super::contracts::VERIFY_FIRST_RECHECK_MS)),
            ),
            // DriveClient 负责唯一一次带认证重放；到达此边界的首次 401 不由 runner 盲目重放。
            RecoveryDecision::RefreshAuth | RecoveryDecision::Fail => {
                (TransferState::Failed, None, None)
            }
        };
        let technical_message = error.to_string();
        let user_message = simplify_sync_error(&technical_message);
        tracing::warn!(
            task_id = running.id,
            operation = ?operation,
            target_state = ?state,
            error_kind = ?classified.kind,
            technical_reason = %technical_message,
            // Display 只含稳定文案；Debug 带上 status_code/transport_kind/auth 标志等结构化字段
            error_debug = ?error,
            user_message = %user_message,
            "传输任务执行失败"
        );
        // 所有错误字段一次性随状态迁移提交。
        let patch = TransferPatch {
            error_kind: ColumnPatch::Set(classified.kind),
            error_message: ColumnPatch::Set(user_message.to_string()),
            next_retry_at: next_retry_at
                .map(ColumnPatch::Set)
                .unwrap_or(ColumnPatch::Clear),
            finished_at: if state == TransferState::Failed {
                ColumnPatch::Set((self.now_ms)())
            } else {
                ColumnPatch::Clear
            },
            attempt_count: Some(attempts),
            ..Default::default()
        };
        // 永久失败还需同事务更新兼容表，避免两套状态不一致。
        if state == TransferState::Failed {
            let error_message = user_message.to_string();
            {
                let conn = self.db.lock();
                let transaction = conn.unchecked_transaction().map_err(|db_error| {
                    AppError::generic(format!("开始失败结算事务失败：{db_error}"))
                })?;
                let failed = repository::transition_transfer_in_transaction(
                    &transaction,
                    running.id,
                    running.state_revision,
                    state,
                    patch,
                )
                .map_err(transition_error)?;
                mark_compatibility_sync_failed(&transaction, &failed, &error_message)?;
                transaction.commit().map_err(|db_error| {
                    AppError::generic(format!("提交失败结算事务失败：{db_error}"))
                })?;
            }
            self.notify_best_effort();
            // 只有终态失败的上传才通知用户；可恢复结算（远端核验/退避/等待网络）
            // 由状态机自动收敛，提前通知会把随后的自动恢复误报成“上传失败”。
            if matches!(
                operation,
                TransferOperation::Create | TransferOperation::Update
            ) {
                self.notify_upload_failed(running, &user_message);
            }
        } else {
            self.transition(running.id, running.state_revision, state, patch)?;
        }
        // 可恢复错误作为正常 disposition 返回，终态失败才向调用方抛错。
        match disposition {
            Some(disposition) => Ok(TaskExecutionOutcome {
                cloud_file: None,
                disposition,
            }),
            None => Err(AppError::generic(user_message.into_owned())),
        }
    }

    /// 持久化后端返回的非完成状态。
    pub(super) fn persist_backend_disposition(
        &self,
        running: &TransferTask,
        output: &TaskExecutionOutcome,
    ) -> AppResult<TransferTask> {
        let (state, kind) = match output.disposition {
            TaskDisposition::Completed => {
                return Err(AppError::generic("Completed 不应走延迟结算"));
            }
            TaskDisposition::Pending
            | TaskDisposition::Running
            | TaskDisposition::BlockedByActiveIntent => {
                return Err(AppError::generic("活动任务状态不应由后端返回"));
            }
            TaskDisposition::WaitingForNetwork => {
                (TransferState::WaitingForNetwork, TransferErrorKind::Network)
            }
            TaskDisposition::BackingOff => {
                return Err(AppError::generic("后端 BackingOff 缺少 next_retry_at"));
            }
            TaskDisposition::VerifyingRemote => (
                TransferState::VerifyingRemote,
                TransferErrorKind::RemoteAmbiguous,
            ),
            TaskDisposition::RestartRequired => (
                TransferState::RestartRequired,
                TransferErrorKind::LocalChanged,
            ),
        };
        let user_message = output.disposition.user_message();
        tracing::info!(
            task_id = running.id,
            disposition = ?output.disposition,
            user_message,
            "传输任务进入等待处理状态"
        );
        self.transition(
            running.id,
            running.state_revision,
            state,
            TransferPatch {
                error_kind: ColumnPatch::Set(kind),
                error_message: ColumnPatch::Set(user_message.to_string()),
                next_retry_at: if output.disposition == TaskDisposition::VerifyingRemote {
                    ColumnPatch::Set(
                        (self.now_ms)().saturating_add(super::contracts::VERIFY_FIRST_RECHECK_MS),
                    )
                } else {
                    ColumnPatch::Clear
                },
                remote_result_file_id: output
                    .cloud_file
                    .as_ref()
                    .map(|file| ColumnPatch::Set(file.id.clone()))
                    .unwrap_or(ColumnPatch::Keep),
                ..Default::default()
            },
        )
    }

    /// 校验完成结果是否可安全结算。
    pub(super) fn validate_success_outcome(
        &self,
        running: &TransferTask,
        output: &TaskExecutionOutcome,
    ) -> Result<(), PreflightFailure> {
        // 按操作类型验证可证明的最终产物，避免仅凭后端返回成功结算。
        let operation = running
            .operation_kind()
            .map_err(|error| PreflightFailure::validation(error.to_string()))?
            .ok_or_else(|| PreflightFailure::validation("成功核验缺少 operation"))?;
        let local_path = running
            .local_path
            .as_deref()
            .ok_or_else(|| PreflightFailure::validation("成功核验缺少本地路径"))?;
        match operation {
            TransferOperation::Create | TransferOperation::Update => {
                // 上传必须得到与源快照一致的远端资源。身份确认只依赖 id/名称/大小（+内容哈希），
                // 不要求 edited_time：华为上传完成后常延迟返回该字段，若作为硬条件会让已传成功的
                // 文件在核验阶段永远无法结算（免重传恢复也因此失效）。缺失版本时间由 settle_success
                // 保留旧基线，交由下一轮 planner 按 mtime/size 复核。
                let cloud = output
                    .cloud_file
                    .as_ref()
                    .ok_or_else(|| PreflightFailure::remote_ambiguous("上传结果缺少远端资源"))?;
                if cloud.id.trim().is_empty()
                    || cloud.name.trim().is_empty()
                    || cloud.name != running.name
                    || cloud.size != running.source_size.unwrap_or(-1)
                    || (operation == TransferOperation::Update
                        && running.file_id.as_deref() != Some(cloud.id.as_str()))
                {
                    return Err(PreflightFailure::remote_ambiguous(
                        "上传结果元数据不完整或大小不一致",
                    ));
                }
            }
            TransferOperation::Download | TransferOperation::DownloadUpdate => {
                // 下载必须在预期路径形成普通文件且大小一致。
                let metadata = std::fs::metadata(local_path)
                    .map_err(|_| PreflightFailure::local_changed("成功核验时下载文件不存在"))?;
                if !metadata.is_file() {
                    return Err(PreflightFailure::local_changed(
                        "成功核验时下载目标不是普通文件",
                    ));
                }
                if running.expected_cloud_edited_time.is_none()
                    || metadata.len() as i64 != running.total_size
                {
                    return Err(PreflightFailure::local_changed(
                        "下载结果大小或云端版本不匹配",
                    ));
                }
            }
            _ => return Err(PreflightFailure::validation("不支持该成功结果")),
        }
        Ok(())
    }

    /// 原子完成任务与同步基线结算。
    pub(super) fn settle_success(
        &self,
        running: &TransferTask,
        output: &TaskExecutionOutcome,
    ) -> AppResult<TransferTask> {
        // 先从已验证结果组装同步基线，再进入唯一写事务。
        let operation = running
            .operation_kind()
            .map_err(transition_error)?
            .ok_or_else(|| AppError::generic("任务缺少 operation"))?;
        let relative_path = running
            .relative_path
            .as_deref()
            .ok_or_else(|| AppError::generic("任务缺少相对路径"))?;
        let local_path = running
            .local_path
            .as_deref()
            .ok_or_else(|| AppError::generic("任务缺少本地路径"))?;
        // 上传结算记录实际送达华为云的源快照，而非路径当前内容。若上传期间文件被编辑
        // 或替换，下一轮 planner 会发现差异并发起带版本校验的 Update，避免已提交任务
        // 因远端核验而循环执行。
        let (local_mtime, local_size) = if matches!(
            operation,
            TransferOperation::Create | TransferOperation::Update
        ) {
            (
                running
                    .source_mtime
                    .ok_or_else(|| AppError::generic("上传成功结算缺少源修改时间快照"))?,
                running
                    .source_size
                    .ok_or_else(|| AppError::generic("上传成功结算缺少源大小快照"))?,
            )
        } else {
            let metadata = std::fs::metadata(local_path)
                .map_err(|error| AppError::generic(format!("成功结算读取下载文件失败：{error}")))?;
            if !metadata.is_file() {
                return Err(AppError::generic("成功结算下载目标不是普通文件"));
            }
            let local_mtime = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as i64)
                .ok_or_else(|| AppError::generic("成功结算无法读取下载文件修改时间"))?;
            (local_mtime, metadata.len() as i64)
        };
        // 上传采用服务端权威元数据，下载采用任务中锁定的云端快照。
        let (file_id, name, size, cloud_edited_time, parent_folder_id) = match operation {
            TransferOperation::Create | TransferOperation::Update => {
                let cloud = output
                    .cloud_file
                    .as_ref()
                    .ok_or_else(|| AppError::generic("上传成功但缺少远端文件结果，拒绝结算"))?;
                (
                    cloud.id.clone(),
                    cloud.name.clone(),
                    cloud.size,
                    cloud.edited_time.map(|time| time.timestamp_millis()),
                    cloud
                        .parent_folder
                        .as_ref()
                        .and_then(|parents| parents.first().cloned())
                        .or_else(|| running.parent_file_id.clone()),
                )
            }
            TransferOperation::Download | TransferOperation::DownloadUpdate => (
                running
                    .file_id
                    .clone()
                    .ok_or_else(|| AppError::generic("下载成功结算缺少 fileId"))?,
                running.name.clone(),
                running.total_size,
                running.expected_cloud_edited_time,
                running.parent_file_id.clone(),
            ),
            _ => return Err(AppError::generic("该 operation 不支持成功结算")),
        };
        let finished_at = chrono::Utc::now().timestamp_millis();
        // 任务完成、旧基线清理和新基线写入必须原子提交。
        let completed = {
            let conn = self.db.lock();
            let transaction = conn
                .unchecked_transaction()
                .map_err(|error| AppError::generic(format!("开始传输结算事务失败：{error}")))?;
            // 本地/FUSE 改名后的占位 hydration 仍以新路径执行下载，但在云端移动成功前，
            // fileId 的唯一同步基线必须继续指向旧云端路径，供 detect_renames 规划 MoveInCloud。
            let existing_download_baseline = if matches!(
                operation,
                TransferOperation::Download | TransferOperation::DownloadUpdate
            ) {
                repository::find_by_file_id(&transaction, &file_id)?
            } else {
                None
            };
            let preserve_moved_download_baseline = if let Some(baseline) =
                existing_download_baseline.filter(|baseline| baseline.local_path != relative_path)
            {
                let recorded_destination = crate::core::paths::safe_join_under(
                    &self.mount_root,
                    &baseline.local_path,
                    false,
                )?;
                crate::sync::hydration::validate_pending_move_destination(
                    &self.mount_root,
                    &file_id,
                    Path::new(local_path),
                    &recorded_destination,
                )?;
                true
            } else {
                false
            };
            // 服务端缺少更新时间时保留 Update 前基线，避免误判成无版本。
            let preserved_cloud_edited_time =
                if operation == TransferOperation::Update && cloud_edited_time.is_none() {
                    transaction
                        .query_row(
                            "SELECT cloud_edited_time FROM sync_items WHERE file_id=?1 LIMIT 1",
                            [file_id.as_str()],
                            |row| row.get::<_, Option<i64>>(0),
                        )
                        .optional()
                        .map_err(|error| {
                            AppError::generic(format!("读取更新前云端版本基线失败：{error}"))
                        })?
                        .flatten()
                } else {
                    None
                };
            let completed = repository::transition_transfer_in_transaction(
                &transaction,
                running.id,
                running.state_revision,
                TransferState::Completed,
                TransferPatch {
                    error_kind: ColumnPatch::Clear,
                    error_message: ColumnPatch::Clear,
                    next_retry_at: ColumnPatch::Clear,
                    finished_at: ColumnPatch::Set(finished_at),
                    remote_result_file_id: ColumnPatch::Set(file_id.clone()),
                    transferred: Some(running.total_size),
                    // 成功结算后核验计数归零，便于审计与后续重新核验从头计。
                    verify_attempt_count: Some(0),
                    ..Default::default()
                },
            )
            .map_err(transition_error)?;
            // 清理同路径的临时 pending 身份，避免与真实 fileId 并存。
            transaction
                .execute(
                    "DELETE FROM sync_items
                     WHERE local_path=?1 AND file_id=?2",
                    rusqlite::params![
                        relative_path,
                        format!("{}{}", repository::PENDING_FILE_ID_PREFIX, relative_path)
                    ],
                )
                .map_err(|error| AppError::generic(format!("清理待确认同步基线失败：{error}")))?;
            if preserve_moved_download_baseline {
                tracing::info!(
                    task_id = running.id,
                    file_id,
                    requested_path = relative_path,
                    "改名占位 hydration 已完成，保留旧云端路径同步基线等待 MoveInCloud"
                );
            } else {
                // 改名或移动后的 Update 只保留当前路径基线。
                if operation == TransferOperation::Update {
                    transaction
                        .execute(
                            "DELETE FROM sync_items WHERE file_id=?1 AND local_path<>?2",
                            rusqlite::params![file_id, relative_path],
                        )
                        .map_err(|error| {
                            AppError::generic(format!("清理改名/移动旧基线路径失败：{error}"))
                        })?;
                }
                // 覆盖上传（服务器可能换发新 fileId）成功后，任务结果是该路径唯一权威
                // 身份；清理同路径旧 fileId 残留行，防止重复基线在下一周期锁死规划。
                // 墓碑行有独立防重建语义，不在清理之列。
                transaction
                    .execute(
                        "DELETE FROM sync_items WHERE local_path=?1 AND file_id<>?2 AND status<>?3",
                        rusqlite::params![
                            relative_path,
                            file_id.as_str(),
                            repository::sync_status::DELETED
                        ],
                    )
                    .map_err(|error| {
                        AppError::generic(format!("清理同路径旧身份基线失败：{error}"))
                    })?;
                // 最后写入已同步基线，提交后再对外发布状态。
                repository::upsert(
                    &transaction,
                    &repository::SyncItem {
                        file_id,
                        local_path: relative_path.to_string(),
                        parent_folder_id,
                        name,
                        is_folder: false,
                        size,
                        local_size: Some(local_size),
                        sha256: None,
                        local_mtime: Some(local_mtime),
                        cloud_edited_time: cloud_edited_time.or(preserved_cloud_edited_time),
                        last_sync_time: Some(finished_at),
                        status: repository::sync_status::SYNCED,
                        error_message: None,
                    },
                )?;
            }
            transaction
                .commit()
                .map_err(|error| AppError::generic(format!("提交传输结算事务失败：{error}")))?;
            completed
        };
        // 结算即通知前端刷新当前目录：文件列表不再等一个云轮询周期（默认 60 秒）。
        self.notify_transfer_settled(relative_path);
        self.notify_best_effort();
        Ok(completed)
    }

    /// 收敛后端完成但本地结算失败的任务。
    pub(super) fn recover_success_settlement_failure(
        &self,
        running: &TransferTask,
        output: &mut TaskExecutionOutcome,
        error: AppError,
    ) -> AppResult<TaskExecutionOutcome> {
        // 远端写入与本地下载采用不同恢复策略，均禁止伪装成 Completed。
        let operation = running
            .operation_kind()
            .map_err(transition_error)?
            .ok_or_else(|| AppError::generic("成功结算恢复缺少 operation"))?;
        let technical_message = format!("后端已完成，但本地同步基线结算失败：{error}");
        let (target, kind, disposition) = match operation {
            TransferOperation::Create | TransferOperation::Update => (
                TransferState::VerifyingRemote,
                TransferErrorKind::RemoteAmbiguous,
                TaskDisposition::VerifyingRemote,
            ),
            TransferOperation::Download | TransferOperation::DownloadUpdate => (
                TransferState::RestartRequired,
                TransferErrorKind::Unknown,
                TaskDisposition::RestartRequired,
            ),
            _ => return Err(error),
        };
        let user_message = disposition.user_message();
        tracing::warn!(
            task_id = running.id,
            disposition = ?disposition,
            technical_reason = %technical_message,
            user_message,
            "传输已完成但本地记录更新失败"
        );
        // 保留远端资源 ID，后续核验可以收敛而无需重复写入。
        self.transition(
            running.id,
            running.state_revision,
            target,
            TransferPatch {
                error_kind: ColumnPatch::Set(kind),
                error_message: ColumnPatch::Set(user_message.to_string()),
                remote_result_file_id: output
                    .cloud_file
                    .as_ref()
                    .map(|cloud| ColumnPatch::Set(cloud.id.clone()))
                    .unwrap_or(ColumnPatch::Keep),
                ..Default::default()
            },
        )?;
        output.disposition = disposition;
        Ok(output.clone())
    }
}
