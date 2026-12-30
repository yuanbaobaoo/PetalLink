//! 回收有充分证据证明已被取代的任务。只撤销传输意图，不修改文件、成功基线或云端。
use super::admission::{has_persisted_remote_result, same_transfer_intent};
use super::persistence::transition_error;
use super::TaskRunner;
use crate::data::repository::{self, ColumnPatch, SyncItem, TransferPatch};
use crate::drive::models::DriveFile;
use crate::error::AppResult;
use crate::sync::transfer_state::{TransferErrorKind, TransferOperation, TransferState};

impl TaskRunner {
    /// 在可信云树追平后、分派旧任务前执行。按路径读取独立证据，未知、执行中和待核验写入保持原样。
    pub(crate) fn retire_superseded(
        &self,
        current: impl Fn(&str) -> Option<DriveFile>,
    ) -> AppResult<usize> {
        let candidates = self.list_states(&[
            TransferState::Pending,
            TransferState::Failed,
            TransferState::RestartRequired,
            TransferState::WaitingForNetwork,
            TransferState::BackingOff,
        ])?;
        let mut retired = 0;
        for task in candidates {
            // 先用快照筛选，消除没有关联证据的逐条写事务。
            if has_persisted_remote_result(&task) || !self.allows_recovery(&task) {
                continue;
            }
            let Some(path) = task.relative_path.as_deref() else {
                continue;
            };
            let Some(operation) = task.operation_kind().ok().flatten() else {
                continue;
            };
            // 旧目录已消失时不能再按旧路径查找。只允许按稳定身份追踪无远端结果的旧更新。
            let moved;
            let target = match operation {
                TransferOperation::Create | TransferOperation::DownloadUpdate => path,
                TransferOperation::Update => {
                    if !is_displaced_update(&task)
                        || crate::core::paths::validate_relative_path(path, false).is_err()
                        || !matches!(std::fs::symlink_metadata(self.mount_root.join(path)),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    let Some(id) = task.file_id.as_deref() else {
                        continue;
                    };
                    let Ok(Some(base)) = repository::find_by_file_id(&self.db.lock(), id) else {
                        continue;
                    };
                    if base.local_path == path {
                        continue;
                    }
                    moved = base.local_path;
                    moved.as_str()
                }
                _ => continue,
            };
            let Some(remote) = current(target) else {
                continue;
            };
            if remote.is_folder() || remote.id.is_empty() || remote.edited_time.is_none() {
                continue;
            }
            let _activity = self.begin_activity(&task)?;
            let conn = self.db.lock();
            let transaction = rusqlite::Transaction::new_unchecked(
                &conn,
                rusqlite::TransactionBehavior::Immediate,
            )
            .map_err(transition_error)?;
            // 任务可能已被执行、重规划或清理，不能撤销快照后的修订。
            if !repository::get_transfer_by_id(&transaction, task.id)?.is_some_and(|row| {
                row.state_revision == task.state_revision && row.state == task.state
            }) {
                continue;
            }
            let rows = repository::find_by_local_path(&transaction, target)?;
            let [base] = rows.as_slice() else { continue };
            if !baseline_matches_remote(base, &remote) {
                continue;
            }
            let proven = match operation {
                TransferOperation::Create => {
                    // 只有未尝试的重复创建，且另一任务已为完全相同的源快照结算，才可取消。
                    task.state_kind() == Ok(TransferState::Pending)
                        && task.state_revision == 0
                        && task.attempt_count == 0
                        && task.transferred == 0
                        && task.upload_id.is_none()
                        && task.session_url.is_none()
                        && task.source_mtime.is_some()
                        && task.source_mtime == base.local_mtime
                        && task.source_size == base.local_size
                        && task.source_size == Some(remote.size)
                        && repository::list_by_relative_path(&transaction, path)?
                            .iter()
                            .any(|done| {
                                done.state_kind() == Ok(TransferState::Completed)
                                    && done.remote_result_file_id.as_deref()
                                        == Some(remote.id.as_str())
                                    && same_transfer_intent(done, &task)
                            })
                }
                TransferOperation::Update => {
                    // 旧路径已经没有基线。同一 ID 在新路径必须确实完成了较新的写入，
                    // 并与当前成功基线相符；单纯移动、同名文件或旧云端快照均不足以撤销。
                    task.file_id.as_deref() == Some(&base.file_id)
                        && repository::find_by_local_path(&transaction, path)?.is_empty()
                        && task
                            .expected_cloud_edited_time
                            .zip(base.cloud_edited_time)
                            .is_some_and(|(old, new)| old < new)
                        && task
                            .source_mtime
                            .zip(base.local_mtime)
                            .is_some_and(|(old, new)| {
                                old < new || (old == new && task.source_size == base.local_size)
                            })
                        && repository::list_by_relative_path(&transaction, target)?
                            .iter()
                            .any(|done| {
                                done.id > task.id
                                    && done.created_at >= task.created_at
                                    && done.operation_kind() == Ok(Some(TransferOperation::Update))
                                    && done.state_kind() == Ok(TransferState::Completed)
                                    && done.remote_result_file_id.as_deref()
                                        == Some(base.file_id.as_str())
                                    && done.file_id == task.file_id
                                    && done.source_mtime == base.local_mtime
                                    && done.source_size == base.local_size
                            })
                }
                // 远端与成功基线已共同证明旧下载不再有意义。后续本地修改仍由三方比较处理。
                TransferOperation::DownloadUpdate => {
                    task.file_id.as_deref() == Some(&base.file_id)
                        && task
                            .expected_cloud_edited_time
                            .zip(base.cloud_edited_time)
                            .is_some_and(|(expected, confirmed)| expected < confirmed)
                }
                _ => false,
            };
            if !proven {
                continue;
            }
            repository::transition_transfer_in_transaction(
                &transaction,
                task.id,
                task.state_revision,
                TransferState::Canceled,
                TransferPatch {
                    next_retry_at: ColumnPatch::Clear,
                    error_kind: ColumnPatch::Clear,
                    error_message: ColumnPatch::Set("已有更新的成功基线，旧任务已撤销".into()),
                    finished_at: ColumnPatch::Set((self.now_ms)()),
                    ..Default::default()
                },
            )
            .map_err(transition_error)?;
            transaction.commit().map_err(transition_error)?;
            retired += 1;
        }
        if retired > 0 {
            self.notify_best_effort();
            tracing::info!(retired, "已撤销可信基线证明失效的传输意图");
        }
        Ok(retired)
    }
}

/// 单独的状态标记可能滞后，只凭稳定身份、已确认版本及大小证明是同一云端文件。
fn baseline_matches_remote(base: &SyncItem, remote: &DriveFile) -> bool {
    !base.is_folder
        && base.file_id == remote.id
        && base.size == remote.size
        && base.cloud_edited_time.is_some()
        && base.cloud_edited_time == remote.edited_time.map(|t| t.timestamp_millis())
}

/// 仅接受发送前源变更，以及没有写入进度或会话的历史未知失败。远端结果未决时继续核验。
fn is_displaced_update(task: &repository::TransferTask) -> bool {
    matches!(
        (task.state_kind(), task.error_kind_typed()),
        (
            Ok(TransferState::RestartRequired),
            Ok(Some(TransferErrorKind::LocalChanged))
        ) | (
            Ok(TransferState::Failed),
            Ok(Some(TransferErrorKind::Unknown))
        )
    ) && task.transferred == 0
        && task.attempt_count == 0
        && task.session_url.is_none()
        && task.upload_id.is_none()
        && task.resume_offset == 0
        && task.verify_attempt_count == 0
}
