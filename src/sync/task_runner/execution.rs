//! 提供传输任务执行主链。

use super::admission::RunningGateOutcome;
use super::contracts::{TaskDisposition, TaskExecutionError, TaskExecutionOutcome};
use super::persistence::transition_error;
use super::preflight::PreflightFailure;
use super::progress::TaskProgressReporter;
use super::TaskRunner;
use crate::data::repository::{ColumnPatch, TransferPatch, TransferTask};
use crate::error::{AppError, AppResult};
use crate::sync::transfer_state::{TransferErrorKind, TransferOperation, TransferState};

impl TaskRunner {
    /// 重试指定失败任务并执行。
    pub async fn retry(&self, task_id: i64) -> AppResult<TaskExecutionOutcome> {
        let pending = self.prepare_retry(task_id).await?;
        self.run_expected(pending, false).await
    }

    /// 执行指定任务。
    pub async fn run(&self, task_id: i64) -> AppResult<TaskExecutionOutcome> {
        let current = self.load(task_id)?;
        self.run_expected(current, true).await
    }

    /// 执行现有活动任务，或观察并发收敛结果。
    pub(super) async fn run_existing_or_observe(
        &self,
        existing: TransferTask,
    ) -> AppResult<TaskExecutionOutcome> {
        let state = existing.state_kind().map_err(transition_error)?;
        if matches!(
            state,
            TransferState::Pending | TransferState::WaitingForNetwork | TransferState::BackingOff
        ) {
            match self.run_expected(existing.clone(), true).await {
                Ok(outcome) => return Ok(outcome),
                Err(error) => {
                    let observed = self.load(existing.id)?;
                    if observed.state_revision != existing.state_revision {
                        return self.observed_concurrent_outcome(&observed);
                    }
                    return Err(error);
                }
            }
        }
        let disposition = TaskDisposition::from_active_state(state)
            .ok_or_else(|| AppError::generic("自动周期发现的任务已不再活动"))?;
        Ok(TaskExecutionOutcome {
            cloud_file: None,
            disposition,
        })
    }

    /// 将并发收敛后的任务状态映射为执行结果。
    fn observed_concurrent_outcome(
        &self,
        observed: &TransferTask,
    ) -> AppResult<TaskExecutionOutcome> {
        let state = observed.state_kind().map_err(transition_error)?;
        if state == TransferState::Completed {
            return Ok(TaskExecutionOutcome {
                cloud_file: None,
                disposition: TaskDisposition::Completed,
            });
        }
        if let Some(disposition) = TaskDisposition::from_active_state(state) {
            return Ok(TaskExecutionOutcome {
                cloud_file: None,
                disposition,
            });
        }
        Err(AppError::generic(format!(
            "任务已由并发执行收敛为 {state:?}{}",
            observed
                .error_message
                .as_deref()
                .map(|message| format!("：{message}"))
                .unwrap_or_default()
        )))
    }

    /// 执行已通过入队准入的任务。
    ///
    /// `run_backend_preflight` 为真时在后台执行链内完成稳定性窗口等后端前置校验；
    /// 用户重试入口把这项耗时校验放在这里，命令路径因此可以毫秒级返回。
    pub async fn run_prepared(
        &self,
        task_id: i64,
        run_backend_preflight: bool,
    ) -> AppResult<TaskExecutionOutcome> {
        let current = self.load(task_id)?;
        self.run_expected(current, run_backend_preflight).await
    }

    /// 按预期状态执行任务主链。
    pub(super) async fn run_expected(
        &self,
        current: TransferTask,
        run_backend_preflight: bool,
    ) -> AppResult<TaskExecutionOutcome> {
        // 统一传输入口在同一信号量上排队；FUSE hydration 不得绕过 planner 的并发上限。
        let _execution_slot = self
            .execution_slots()
            .acquire_owned()
            .await
            .map_err(|error| AppError::generic(format!("传输并发控制已关闭：{error}")))?;
        // 等待传输槽期间，旧意图可能已撤销或被其他执行者接管，静态校验也不能再创建目录。
        let observed = self.load(current.id)?;
        if observed.state_revision != current.state_revision || observed.state != current.state {
            return self.observed_concurrent_outcome(&observed);
        }
        // 活动许可覆盖校验、执行和结算，关闭同步时不会留下半准入任务。
        let state = current.state_kind().map_err(transition_error)?;
        // 这里是单行任务的线性化点，且有意先于静态校验：校验失败需要持久化，
        // 下载校验也可能创建父目录。准入许可持续到后端结算完成，包括远端写入歧义。
        let _activity = self.begin_activity(&current)?;
        if !matches!(
            state,
            TransferState::Pending | TransferState::WaitingForNetwork | TransferState::BackingOff
        ) {
            self.notify_rejection();
            return Err(AppError::generic(format!("任务状态 {state:?} 不可执行")));
        }
        if state == TransferState::BackingOff && current.next_retry_at.is_none() {
            let failure = PreflightFailure::validation("退避任务缺少 next_retry_at，拒绝立即重放");
            self.persist_preflight_rejection(&current, failure.clone())?;
            return Err(AppError::generic(failure.user_message().into_owned()));
        }
        // 静态拒绝必须持久化，避免同一坏任务在恢复循环中热重试。
        if let Err(failure) = self.validate_static(&current) {
            self.persist_preflight_rejection(&current, failure.clone())?;
            if failure.target == TransferState::RestartRequired {
                return Ok(TaskExecutionOutcome {
                    cloud_file: None,
                    disposition: TaskDisposition::RestartRequired,
                });
            }
            return Err(AppError::generic(failure.user_message().into_owned()));
        }
        // 离线任务进入可恢复等待态，不消耗自动重试预算。
        if !(self.online_check)() {
            if state == TransferState::Pending {
                self.transition_failure(
                    &current,
                    TransferState::WaitingForNetwork,
                    TransferErrorKind::Network,
                    "网络不可用，等待恢复",
                )?;
            } else {
                self.notify_rejection();
            }
            return Ok(TaskExecutionOutcome {
                cloud_file: None,
                disposition: if state == TransferState::BackingOff {
                    TaskDisposition::BackingOff
                } else {
                    TaskDisposition::WaitingForNetwork
                },
            });
        }
        if state == TransferState::BackingOff
            && current
                .next_retry_at
                .is_some_and(|next_retry_at| next_retry_at > (self.now_ms)())
        {
            self.notify_rejection();
            return Ok(TaskExecutionOutcome {
                cloud_file: None,
                disposition: TaskDisposition::BackingOff,
            });
        }
        // 后端前置校验仅在自动恢复等需要重新确认远端状态的入口执行。
        if run_backend_preflight {
            if let Err(failure) = self.operations.preflight(&current).await {
                let failure = PreflightFailure::from(failure);
                self.persist_preflight_rejection(&current, failure.clone())?;
                if failure.target == TransferState::RestartRequired {
                    return Ok(TaskExecutionOutcome {
                        cloud_file: None,
                        disposition: TaskDisposition::RestartRequired,
                    });
                }
                return Err(AppError::generic(failure.user_message().into_owned()));
            }
        }
        // Pending→Running 是路径级线性化点，竞争失败返回可观察的阻塞态。
        let running = match self.transition_to_running_or_block(&current)? {
            RunningGateOutcome::Running(running) => *running,
            RunningGateOutcome::Blocked => {
                return Ok(TaskExecutionOutcome {
                    cloud_file: None,
                    disposition: TaskDisposition::BlockedByActiveIntent,
                });
            }
        };
        let progress = TaskProgressReporter::new(
            self.db.clone(),
            running.id,
            running.state_revision,
            running.total_size,
            self.state_sink.clone(),
            self.transfer_update_tx.clone(),
        );
        // 后端结果先验证再结算，远端写入歧义绝不能直接标记失败后重放。
        match self.operations.execute(&running, &progress).await {
            Ok(mut output) => {
                progress.ensure_current()?;
                if output.disposition != TaskDisposition::Completed {
                    if matches!(
                        output.disposition,
                        TaskDisposition::Pending
                            | TaskDisposition::Running
                            | TaskDisposition::BlockedByActiveIntent
                            | TaskDisposition::BackingOff
                    ) {
                        return self.settle_error(
                            &running,
                            AppError::generic(format!(
                                "后端返回缺少可持久化恢复条件的状态 {:?}",
                                output.disposition
                            )),
                        );
                    }
                    self.persist_backend_disposition(&running, &output)?;
                    return Ok(output);
                }
                // “执行成功”仍需满足操作合同，否则转为可恢复状态。
                if let Err(failure) = self.validate_success_outcome(&running, &output) {
                    let remote_id = output.cloud_file.as_ref().map(|file| file.id.clone());
                    let remote_write_is_ambiguous = remote_id
                        .as_deref()
                        .is_some_and(|file_id| !file_id.trim().is_empty())
                        && matches!(
                            running.operation_kind().map_err(transition_error)?,
                            Some(TransferOperation::Create | TransferOperation::Update)
                        );
                    let (target, kind, technical_message) = if remote_write_is_ambiguous {
                        (
                            TransferState::VerifyingRemote,
                            TransferErrorKind::RemoteAmbiguous,
                            format!("{}；远端已返回资源 ID，禁止直接重放", failure.message),
                        )
                    } else {
                        (failure.target, failure.kind, failure.message)
                    };
                    let user_message =
                        crate::sync::user_messages::simplify_sync_error(&technical_message);
                    tracing::warn!(
                        task_id = running.id,
                        target_state = ?target,
                        error_kind = ?kind,
                        technical_reason = %technical_message,
                        user_message = %user_message,
                        "传输结果检查未通过"
                    );
                    self.transition(
                        running.id,
                        running.state_revision,
                        target,
                        TransferPatch {
                            error_kind: ColumnPatch::Set(kind),
                            error_message: ColumnPatch::Set(user_message.into_owned()),
                            remote_result_file_id: remote_id
                                .map(ColumnPatch::Set)
                                .unwrap_or(ColumnPatch::Keep),
                            ..Default::default()
                        },
                    )?;
                    output.disposition = match target {
                        TransferState::VerifyingRemote => TaskDisposition::VerifyingRemote,
                        TransferState::RestartRequired => TaskDisposition::RestartRequired,
                        _ => return Err(AppError::generic("非法成功核验目标状态")),
                    };
                    return Ok(output);
                }
                // 完成结算失败时保留远端结果，交由专用恢复路径收敛。
                match self.settle_success(&running, &output) {
                    Ok(completed) => {
                        debug_assert_eq!(completed.id, running.id);
                        output.disposition = TaskDisposition::Completed;
                        Ok(output)
                    }
                    Err(error) => {
                        self.recover_success_settlement_failure(&running, &mut output, error)
                    }
                }
            }
            Err(TaskExecutionError::RestartRequired(message)) => {
                let user_message = crate::sync::user_messages::simplify_sync_error(&message);
                tracing::warn!(
                    task_id = running.id,
                    technical_reason = %message,
                    user_message = %user_message,
                    "文件状态变化，任务需要重新检查"
                );
                self.transition_failure(
                    &running,
                    TransferState::RestartRequired,
                    TransferErrorKind::LocalChanged,
                    &user_message,
                )?;
                Ok(TaskExecutionOutcome {
                    cloud_file: None,
                    disposition: TaskDisposition::RestartRequired,
                })
            }
            Err(TaskExecutionError::NameConflict(message)) => {
                tracing::warn!(
                    task_id = running.id,
                    technical_reason = %message,
                    "同名远端文件内容不一致，等待用户选择处理方式"
                );
                self.transition_failure(
                    &running,
                    TransferState::RestartRequired,
                    TransferErrorKind::NameConflict,
                    &message,
                )?;
                Ok(TaskExecutionOutcome {
                    cloud_file: None,
                    disposition: TaskDisposition::RestartRequired,
                })
            }
            Err(TaskExecutionError::App(error)) => self.settle_error(&running, error),
        }
    }
}
