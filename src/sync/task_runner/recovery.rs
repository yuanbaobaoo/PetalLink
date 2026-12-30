//! 提供任务恢复流程。

use std::collections::HashMap;

use super::admission::has_ambiguous_remote_write_result;
use super::contracts::{
    RecoveredCloudFile, RemoteVerification, StartupRecoverySummary, TaskDisposition,
    TaskExecutionOutcome, TaskRecoverySummary,
};
use super::persistence::transition_error;
use super::TaskRunner;
use crate::data::repository::{self, ColumnPatch, TransferPatch, TransferTask};
use crate::error::AppResult;
use crate::sync::transfer_state::{TransferErrorKind, TransferOperation, TransferState};

/// 远端核验的最大自动次数。Ambiguous/核验不可用达到上限后转 Failed 交人工重试，
/// 避免任务在网络长期异常或云端始终不返回完整元数据时在 VerifyingRemote 永久循环。
const MAX_VERIFY_ATTEMPTS: i64 = 60;

/// 「核验确认未提交 → 重放」环路的最大轮次。每轮重放都是一次完整上传尝试；
/// 历史上该路径会把核验计数清零（2026-09-15 事故），配合不消耗预算的歧义决策
/// 形成无限循环，五个大文件任务全天各循环 2,200+ 次、白烧上百 GB 上行流量。
const MAX_REPLAY_ROUNDS: i64 = 5;

/// 孤儿 RestartRequired 任务的最低年龄。文件改名/替换瞬间可能短暂消失，
/// 低龄任务不回收，交由后续周期重新复核，规避监听器竞态。
const ORPHAN_RESTART_MIN_AGE_MS: i64 = 24 * 60 * 60 * 1000;

impl TaskRunner {
    /// 争议路径不参与恢复和截止时间计算，解除隔离后由引擎重新唤醒。
    pub(super) fn allows_recovery(&self, task: &TransferTask) -> bool {
        self.activity_gate
            .read()
            .as_ref()
            .is_none_or(|gate| gate.allows_recovery(task.relative_path.as_deref()))
    }

    /// 将保存了远端结果 ID 的 RestartRequired 恢复为待核验状态。
    pub fn promote_ambiguous_restarts(&self) -> AppResult<usize> {
        let tasks = self.list_states(&[TransferState::RestartRequired])?;
        let mut promoted = 0usize;
        for task in tasks
            .into_iter()
            .filter(has_ambiguous_remote_write_result)
            .filter(|task| self.allows_recovery(task))
        {
            let _activity = self.begin_activity(&task)?;
            let conn = self.db.lock();
            let transaction = conn.unchecked_transaction().map_err(transition_error)?;
            self.promote_restart_to_verifying(&transaction, &task)?;
            transaction.commit().map_err(transition_error)?;
            promoted += 1;
        }
        if promoted > 0 {
            self.notify_best_effort();
        }
        Ok(promoted)
    }

    /// 取消源与云端同路径对象均已消失、长期滞留的 RestartRequired 上传任务。
    ///
    /// RestartRequired 只能被同路径新规划意图收编（admission replan）复活；本地文件
    /// 被改名/删除后该路径不会再产生意图，任务将永久滞留并连带阻塞残余基线清理。
    /// 仅回收上传任务：下载任务的本地路径缺失是执行中的常态。任一守卫不满足即保留，
    /// 由下一周期重新复核。
    pub fn cancel_orphaned_restart_tasks(
        &self,
        cloud_contains: &dyn Fn(&str) -> bool,
    ) -> AppResult<usize> {
        let now = (self.now_ms)();
        // 一次性读出全部任务后立即释放锁：后续 transition 需再次加锁，禁止跨锁持有。
        let tasks = {
            let conn = self.db.lock();
            repository::list_all_transfers(&conn)?
        };
        // 统计各路径的非终态任务数：候选任务自身也计入，计数 >1 即存在活跃兄弟任务。
        let mut active_by_path: HashMap<String, usize> = HashMap::new();
        for task in &tasks {
            if let (Some(path), Ok(state)) = (task.relative_path.as_ref(), task.state_kind()) {
                if !matches!(
                    state,
                    TransferState::Completed | TransferState::Failed | TransferState::Canceled
                ) {
                    *active_by_path.entry(path.clone()).or_default() += 1;
                }
            }
        }

        let mut cancelled = 0usize;
        for task in tasks {
            if task.state_kind().map_err(transition_error)? != TransferState::RestartRequired {
                continue;
            }
            // 只回收上传类任务；下载任务的本地缺失是执行中的正常状态。
            let is_upload = matches!(
                task.operation_kind().map_err(transition_error)?,
                Some(TransferOperation::Create | TransferOperation::Update)
            );
            if !is_upload {
                continue;
            }
            let Some(relative_path) = task.relative_path.as_deref() else {
                continue;
            };
            // 年龄守卫：规避改名/替换瞬间文件短暂消失的监听器竞态。
            if now.saturating_sub(task.created_at) < ORPHAN_RESTART_MIN_AGE_MS {
                continue;
            }
            // 云端同路径仍存在时保留：该路径仍可能产生重新规划意图。
            if cloud_contains(relative_path) {
                continue;
            }
            // 本地文件仍存在时保留：可能只是等待网络恢复重试。
            if self
                .mount_root
                .join(relative_path)
                .symlink_metadata()
                .is_ok()
            {
                continue;
            }
            // 同路径存在其他非终态任务时保留，避免误杀核验/重放流程中的任务。
            if active_by_path
                .get(relative_path)
                .is_some_and(|count| *count > 1)
            {
                continue;
            }
            // 终态迁移带 CAS：任务已被并发恢复/取消时放弃本次取消，保留对方结果。
            if let Err(error) = self.transition(
                task.id,
                task.state_revision,
                TransferState::Canceled,
                TransferPatch {
                    error_kind: ColumnPatch::Set(TransferErrorKind::LocalChanged),
                    error_message: ColumnPatch::Set(
                        "本地文件已消失且云端无同路径对象，任务自动取消".to_string(),
                    ),
                    finished_at: ColumnPatch::Set(now),
                    ..Default::default()
                },
            ) {
                tracing::warn!(task_id = task.id, %error, "孤儿 RestartRequired 任务取消失败，跳过");
                continue;
            }
            tracing::info!(
                task_id = task.id,
                relative_path,
                "已取消长期滞留的孤儿 RestartRequired 任务"
            );
            cancelled += 1;
        }
        if cancelled > 0 {
            self.notify_best_effort();
        }
        Ok(cancelled)
    }

    /// 恢复并核验远端写入结果不确定的任务。
    pub async fn resume_verifying(&self) -> AppResult<TaskRecoverySummary> {
        if !(self.online_check)() {
            return Ok(TaskRecoverySummary::default());
        }
        let tasks = self.list_states(&[TransferState::VerifyingRemote])?;
        let mut summary = TaskRecoverySummary::default();
        for task in tasks.into_iter().filter(|task| self.allows_recovery(task)) {
            // 核验可能串行执行较久，逐任务取时钟，避免本轮处理中跨过 deadline 后仍被跳过。
            let now = (self.now_ms)();
            if task
                .next_retry_at
                .is_some_and(|next_retry_at| next_retry_at > now)
            {
                continue;
            }
            match self.resume_verifying_task(&task).await {
                Ok(Some(outcome)) => Self::record_recovered_task(&mut summary, &task, &outcome),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(task_id = task.id, %error, "单个远端核验任务恢复失败，继续处理其他任务");
                }
            }
        }
        Ok(summary)
    }

    /// 在单一路径许可内核验并结算一个远端结果不确定的任务。
    async fn resume_verifying_task(
        &self,
        task: &TransferTask,
    ) -> AppResult<Option<TaskExecutionOutcome>> {
        // Committed 的状态校验与本地结算必须和远端 GET 共用同一路径许可。
        let activity = self.begin_activity(task)?;
        // 核验结果分为已提交、未提交和仍歧义三类，禁止互相降级。
        match self.operations.verify_remote(task).await {
            Ok(RemoteVerification::Committed(file)) => {
                // 已提交仍需通过本地成功合同，再原子结算基线。
                let mut outcome = TaskExecutionOutcome {
                    cloud_file: Some(file.clone()),
                    disposition: TaskDisposition::Completed,
                };
                if let Err(failure) = self.validate_success_outcome(task, &outcome) {
                    // 已确认提交但结算合同持续不满足时，同样不能无限重试。
                    // 核验计数独立于全局重试预算（attempt_count），避免虚增预算导致重传被误判耗尽。
                    let attempts = task.verify_attempt_count.saturating_add(1);
                    if failure.target == TransferState::VerifyingRemote
                        && attempts >= MAX_VERIFY_ATTEMPTS
                    {
                        self.transition_failure(
                            task,
                            TransferState::Failed,
                            failure.kind,
                            "远端写入已确认，但结果多次无法安全结算，已停止自动重试，请手动重试",
                        )?;
                        self.notify_best_effort();
                        return Ok(None);
                    }
                    let patch = TransferPatch {
                        error_kind: ColumnPatch::Set(failure.kind),
                        error_message: ColumnPatch::Set(format!(
                            "远端写入已确认，但结果仍无法安全结算：{}",
                            failure.message
                        )),
                        next_retry_at: if failure.target == TransferState::VerifyingRemote {
                            ColumnPatch::Set(
                                (self.now_ms)()
                                    .saturating_add(super::contracts::VERIFY_RETRY_BACKOFF_MS),
                            )
                        } else {
                            ColumnPatch::Clear
                        },
                        remote_result_file_id: ColumnPatch::Set(file.id),
                        verify_attempt_count: Some(attempts),
                        ..Default::default()
                    };
                    if failure.target == TransferState::VerifyingRemote {
                        // 事务与状态发布严格分离：发布回调会再次获取同一把 DB 锁，
                        // parking_lot 不可重入，持锁调用必然整机挂起。
                        {
                            let conn = self.db.lock();
                            repository::patch_transfer_in_state(
                                &conn,
                                task.id,
                                task.state_revision,
                                TransferState::VerifyingRemote,
                                patch,
                            )
                            .map_err(transition_error)?;
                        }
                        self.notify_best_effort();
                    } else {
                        self.transition(task.id, task.state_revision, failure.target, patch)?;
                    }
                    return Ok(None);
                }
                // 结算失败保留已确认远端结果，避免重复写入。
                if let Err(error) = self.settle_success(task, &outcome) {
                    self.recover_success_settlement_failure(task, &mut outcome, error)?;
                }
                Ok(Some(outcome))
            }
            Ok(RemoteVerification::NotCommitted) => {
                // 只有明确证明未提交后才可清理旧会话并重新进入 Pending。
                // 重放轮次递增且不再清零：反复「未提交 + 重放失败」说明会话或请求
                // 本身已损坏，达到上限后转 Failed 并清理会话，人工重试从全新会话开始。
                let rounds = task.verify_attempt_count.saturating_add(1);
                if rounds >= MAX_REPLAY_ROUNDS {
                    tracing::warn!(
                        task_id = task.id,
                        rounds,
                        "远端核验多次确认未提交且重放仍失败，停止自动重试并清理会话"
                    );
                    self.transition(
                        task.id,
                        task.state_revision,
                        TransferState::Failed,
                        TransferPatch {
                            error_kind: ColumnPatch::Set(TransferErrorKind::RemoteAmbiguous),
                            error_message: ColumnPatch::Set(
                                "多次重传仍无法确认云端结果，已停止自动重试，请手动重试"
                                    .to_string(),
                            ),
                            next_retry_at: ColumnPatch::Clear,
                            finished_at: ColumnPatch::Set((self.now_ms)()),
                            remote_result_file_id: ColumnPatch::Clear,
                            // 清除续传会话与断点：损坏会话无法证明服务端已接收哪些字节，
                            // 续传不可信，人工重试必须走全新会话。
                            session_url: ColumnPatch::Clear,
                            resume_offset: Some(0),
                            verify_attempt_count: Some(rounds),
                            ..Default::default()
                        },
                    )?;
                    return Ok(None);
                }
                let session_expired = task.error_kind_typed().map_err(transition_error)?
                    == Some(TransferErrorKind::SessionExpired);
                let restart_patch = TransferPatch {
                    error_kind: ColumnPatch::Set(if session_expired {
                        TransferErrorKind::SessionExpired
                    } else {
                        TransferErrorKind::RemoteAmbiguous
                    }),
                    error_message: ColumnPatch::Set(if session_expired {
                        "远端核验确认写入未提交，已清理失效会话，可以安全新建会话".to_string()
                    } else {
                        "远端核验确认写入未提交，可以安全重放".to_string()
                    }),
                    next_retry_at: ColumnPatch::Clear,
                    finished_at: ColumnPatch::Clear,
                    remote_result_file_id: ColumnPatch::Clear,
                    // 核验计数跨重放轮次累积，作为环路熔断依据；
                    // 仅在成功结算（`settle_success`）时归零。
                    verify_attempt_count: Some(rounds),
                    ..Default::default()
                };
                let restart = if session_expired {
                    self.transition_clearing_upload_session(
                        task.id,
                        task.state_revision,
                        TransferState::RestartRequired,
                        restart_patch,
                    )?
                } else {
                    self.transition(
                        task.id,
                        task.state_revision,
                        TransferState::RestartRequired,
                        restart_patch,
                    )?
                };
                // RestartRequired 作为审计边界，随后清错进入可执行状态。
                let pending = self.transition(
                    restart.id,
                    restart.state_revision,
                    TransferState::Pending,
                    TransferPatch {
                        error_kind: ColumnPatch::Clear,
                        error_message: ColumnPatch::Clear,
                        next_retry_at: ColumnPatch::Clear,
                        finished_at: ColumnPatch::Clear,
                        ..Default::default()
                    },
                )?;
                // 重放属于数据面：确认未提交后只投递意图，绝不在核验通道里同步等待上传。
                drop(activity);
                if self.dispatch_background(pending.id) {
                    tracing::info!(
                        task_id = pending.id,
                        rounds,
                        session_expired,
                        "远端核验确认写入未提交，重放已入队后台执行"
                    );
                    return Ok(None);
                }
                // 未注入调度器（独立运行/测试）时保持原来的同步重放语义。
                self.run_expected(pending, true).await.map(Some)
            }
            Ok(RemoteVerification::Ambiguous(message)) => {
                // 仍歧义时延后一轮核验，并保留会话过期的原始分类。
                let error_kind = if task.error_kind_typed().map_err(transition_error)?
                    == Some(TransferErrorKind::SessionExpired)
                {
                    TransferErrorKind::SessionExpired
                } else {
                    TransferErrorKind::RemoteAmbiguous
                };
                // 核验次数到达上限后停止自动重试，转 Failed 交人工重试，避免永久循环。
                // 计数用独立的 verify_attempt_count，不消耗全局重试预算。
                let attempts = task.verify_attempt_count.saturating_add(1);
                if attempts >= MAX_VERIFY_ATTEMPTS {
                    self.transition_failure(
                        task,
                        TransferState::Failed,
                        error_kind,
                        "云端结果多次确认仍不确定，已停止自动重试，请手动重试",
                    )?;
                    self.notify_best_effort();
                    return Ok(None);
                }
                {
                    let conn = self.db.lock();
                    repository::patch_transfer_in_state(
                        &conn,
                        task.id,
                        task.state_revision,
                        TransferState::VerifyingRemote,
                        TransferPatch {
                            // 保留会话过期标记，直至确定远端不存在结果，才能丢弃旧会话标识。
                            error_kind: ColumnPatch::Set(error_kind),
                            error_message: ColumnPatch::Set(message),
                            next_retry_at: ColumnPatch::Set(
                                (self.now_ms)()
                                    .saturating_add(super::contracts::VERIFY_RETRY_BACKOFF_MS),
                            ),
                            verify_attempt_count: Some(attempts),
                            ..Default::default()
                        },
                    )
                    .map_err(transition_error)?;
                }
                self.notify_best_effort();
                Ok(None)
            }
            Err(error) => {
                // 核验基础设施暂不可用不改变写入事实，只缩短重试间隔。
                tracing::debug!(task_id = task.id, %error, "远端写入核验暂不可用，保留歧义状态");
                // 核验不可用达到上限后转 Failed 交人工重试，避免网络长期异常时永久重试。
                // 计数用独立的 verify_attempt_count，不消耗全局重试预算。
                let attempts = task.verify_attempt_count.saturating_add(1);
                if attempts >= MAX_VERIFY_ATTEMPTS {
                    self.transition_failure(
                        task,
                        TransferState::Failed,
                        TransferErrorKind::RemoteAmbiguous,
                        "远端核验持续不可用（网络或服务异常），已停止自动重试，请检查网络后手动重试",
                    )?;
                    self.notify_best_effort();
                    return Ok(None);
                }
                {
                    let conn = self.db.lock();
                    repository::patch_transfer_in_state(
                        &conn,
                        task.id,
                        task.state_revision,
                        TransferState::VerifyingRemote,
                        TransferPatch {
                            error_message: ColumnPatch::Set(format!("远端核验暂不可用：{error}")),
                            next_retry_at: ColumnPatch::Set(
                                (self.now_ms)().saturating_add(
                                    super::contracts::VERIFY_UNAVAILABLE_BACKOFF_MS,
                                ),
                            ),
                            verify_attempt_count: Some(attempts),
                            ..Default::default()
                        },
                    )
                    .map_err(transition_error)?;
                }
                self.notify_best_effort();
                Ok(None)
            }
        }
    }

    /// 恢复等待网络的任务。
    pub async fn resume_waiting(&self) -> AppResult<TaskRecoverySummary> {
        if !(self.online_check)() {
            self.notify_rejection();
            return Ok(TaskRecoverySummary::default());
        }
        let now = (self.now_ms)();
        let tasks = self.list_states(&[TransferState::WaitingForNetwork])?;
        let mut summary = TaskRecoverySummary::default();
        for task in tasks.into_iter().filter(|task| self.allows_recovery(task)) {
            // 只有到期任务才唤醒：一条任务的 deadline 不应把其它等待任务一起拉起来。
            if task
                .next_retry_at
                .is_some_and(|next_retry_at| next_retry_at > now)
            {
                continue;
            }
            // 只判定可运行；真正执行交给统一并发通道，避免恢复循环被单条长任务占住。
            summary.runnable_task_ids.push(task.id);
        }
        // 未注入后台通道（独立测试）时退回内联执行，保持既有语义。
        if self.has_background_dispatcher() {
            Ok(summary)
        } else {
            Ok(self.run_runnable_inline(summary).await)
        }
    }

    /// 未注入后台执行通道时内联执行可运行任务（仅供独立测试/引擎未装配场景）。
    async fn run_runnable_inline(&self, mut summary: TaskRecoverySummary) -> TaskRecoverySummary {
        let runnable = std::mem::take(&mut summary.runnable_task_ids);
        for task_id in runnable {
            let Ok(task) = self.load(task_id) else {
                continue;
            };
            match self.run_prepared(task_id, true).await {
                Ok(outcome) => Self::record_recovered_task(&mut summary, &task, &outcome),
                Err(error) => tracing::warn!(task_id, %error, "恢复任务内联执行失败"),
            }
        }
        summary
    }

    /// 记录真正完成的恢复任务，并保留远端写入的权威路径元数据。
    fn record_recovered_task(
        summary: &mut TaskRecoverySummary,
        task: &TransferTask,
        outcome: &TaskExecutionOutcome,
    ) {
        if outcome.disposition != TaskDisposition::Completed {
            return;
        }
        summary.completed += 1;
        if let (Some(relative_path), Some(file)) =
            (task.relative_path.as_ref(), outcome.cloud_file.as_ref())
        {
            summary.recovered_cloud_files.push(RecoveredCloudFile {
                relative_path: relative_path.clone(),
                file: file.clone(),
            });
        }
    }

    /// 恢复已到期的退避任务，不执行休眠。
    pub async fn resume_due_backoff(&self) -> AppResult<TaskRecoverySummary> {
        let now = (self.now_ms)();
        let tasks = self.list_states(&[TransferState::BackingOff])?;
        let mut summary = TaskRecoverySummary::default();
        for task in tasks.into_iter().filter(|task| self.allows_recovery(task)) {
            if task
                .next_retry_at
                .is_some_and(|next_retry_at| next_retry_at > now)
            {
                continue;
            }
            // 只判定可运行；执行由调度方投递到并发通道。
            summary.runnable_task_ids.push(task.id);
        }
        // 未注入后台通道（独立测试）时退回内联执行，保持既有语义。
        if self.has_background_dispatcher() {
            Ok(summary)
        } else {
            Ok(self.run_runnable_inline(summary).await)
        }
    }

    /// 返回下一次恢复截止时间。
    ///
    /// 覆盖退避、远端核验与等待网络三类：它们都需要一条兜底时间线，
    /// 否则网络早恢复、核验机会已到，任务仍要等下一个恢复周期。
    pub fn next_backoff_deadline_ms(&self) -> AppResult<Option<i64>> {
        let now = (self.now_ms)();
        Ok(self
            .list_states(&[
                TransferState::BackingOff,
                TransferState::VerifyingRemote,
                TransferState::WaitingForNetwork,
            ])?
            .into_iter()
            .filter(|task| self.allows_recovery(task))
            .map(|task| task.next_retry_at.unwrap_or(now))
            .min())
    }

    /// 返回当前时间戳（毫秒）。
    pub(crate) fn current_time_ms(&self) -> i64 {
        (self.now_ms)()
    }

    /// 恢复启动时遗留的任务。
    pub async fn recover_startup(&self) -> AppResult<StartupRecoverySummary> {
        self.recover_startup_matching(|_| true).await
    }

    /// 分组前排除隔离任务，避免去重时误改尚未核验身份的旧任务。
    pub(crate) async fn recover_startup_matching(
        &self,
        mut include: impl FnMut(&TransferTask) -> bool,
    ) -> AppResult<StartupRecoverySummary> {
        // 同一路径优先保留最新任务，旧重复行必须先收敛为可解释状态。
        let mut tasks = self.list_states(&[TransferState::Pending, TransferState::Running])?;
        tasks.retain(|task| include(task));
        tasks.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        let mut summary = StartupRecoverySummary::default();
        let mut selected_tasks = Vec::new();
        let mut grouped = std::collections::HashMap::<String, Vec<TransferTask>>::new();
        // 无路径任务单独处理，有路径任务按路径分组去重。
        for task in tasks {
            match task.relative_path.clone() {
                Some(relative_path) => grouped.entry(relative_path).or_default().push(task),
                None => selected_tasks.push(task),
            }
        }
        for (_, mut same_path) in grouped {
            // 中断的远端写入结果不确定，同路径所有任务都禁止直接重放。
            let has_running_remote_write = same_path.iter().any(|task| {
                task.state_kind() == Ok(TransferState::Running)
                    && matches!(
                        task.operation_kind().ok().flatten(),
                        Some(TransferOperation::Create | TransferOperation::Update)
                    )
            });
            if has_running_remote_write {
                for task in same_path {
                    match self.suppress_startup_duplicate(&task) {
                        Ok(true) => summary.verifying_remote += 1,
                        Ok(false) => summary.failed += 1,
                        Err(error) => {
                            tracing::warn!(task_id = task.id, %error, "启动期重复任务收敛失败");
                            summary.failed += 1;
                        }
                    }
                }
                continue;
            }
            // 分组已按新到旧排序，仅恢复最新一条，其余转换为重复任务结果。
            let selected = same_path.remove(0);
            selected_tasks.push(selected);
            for task in same_path {
                match self.suppress_startup_duplicate(&task) {
                    Ok(true) => summary.verifying_remote += 1,
                    Ok(false) => summary.failed += 1,
                    Err(error) => {
                        tracing::warn!(task_id = task.id, %error, "启动期重复任务收敛失败");
                        summary.failed += 1;
                    }
                }
            }
        }
        // 单任务失败不终止整轮恢复，确保其他路径仍能继续。
        for task in selected_tasks {
            let task_id = task.id;
            match self.recover_startup_task(task).await {
                Ok(task_summary) => Self::merge_startup_summary(&mut summary, task_summary),
                Err(error) => {
                    tracing::debug!(task_id, %error, "单个启动任务恢复失败，继续处理其他任务");
                    summary.failed += 1;
                }
            }
        }
        // 未注入后台通道（独立测试/引擎未装配）时退回内联执行；生产路径由调度方并发投递。
        if !self.has_background_dispatcher() {
            let runnable = std::mem::take(&mut summary.runnable_task_ids);
            for task_id in runnable {
                match self.run_prepared(task_id, true).await {
                    Ok(outcome) => match outcome.disposition {
                        TaskDisposition::Completed => summary.completed += 1,
                        TaskDisposition::WaitingForNetwork => summary.waiting_network += 1,
                        TaskDisposition::VerifyingRemote => summary.verifying_remote += 1,
                        TaskDisposition::RestartRequired => summary.failed += 1,
                        _ => {}
                    },
                    Err(error) => {
                        tracing::warn!(task_id, %error, "启动任务内联恢复失败");
                        summary.failed += 1;
                    }
                }
            }
        }
        Ok(summary)
    }

    /// 独立恢复一个启动期任务，避免后续任务失败丢失已经完成的恢复结果。
    ///
    /// 只做状态判定与准入，不内联执行传输：执行统一交给后台并发通道。
    async fn recover_startup_task(&self, task: TransferTask) -> AppResult<StartupRecoverySummary> {
        let mut summary = StartupRecoverySummary::default();
        // 逐行获取许可，确保关闭时尚未准入的任务保持原样。
        let _activity = self.begin_activity(&task)?;
        let state = task.state_kind().map_err(transition_error)?;
        // Pending 任务保持原样，交给后台执行通道并发执行。
        if state != TransferState::Running {
            summary.runnable_task_ids.push(task.id);
            return Ok(summary);
        }

        let operation = match task.operation_kind().map_err(transition_error)? {
            Some(operation) => operation,
            None => {
                self.transition_failure(
                    &task,
                    TransferState::Failed,
                    TransferErrorKind::Validation,
                    "中断任务缺少合法 operation",
                )?;
                summary.failed += 1;
                return Ok(summary);
            }
        };
        // 中断写入进入远端核验；中断下载只复用本地已验证的临时文件长度。
        match operation {
            TransferOperation::Create | TransferOperation::Update => {
                self.transition_failure(
                    &task,
                    TransferState::VerifyingRemote,
                    TransferErrorKind::RemoteAmbiguous,
                    "进程中断时远端写入结果不确定，等待核验",
                )?;
                summary.verifying_remote += 1;
            }
            TransferOperation::Download | TransferOperation::DownloadUpdate => {
                if let Err(failure) = self.validate_static(&task) {
                    self.persist_preflight_rejection(&task, failure)?;
                    summary.failed += 1;
                    return Ok(summary);
                }
                let relative_path = task
                    .relative_path
                    .as_deref()
                    .expect("validated download task has relative path");
                let validated_destination = self.mount_root.join(relative_path);
                let tmp_path = crate::drive::download_api::tmp_path(&validated_destination);
                // 断点以磁盘临时文件为准，不能相信进程中断前未落盘的计数。
                let durable_offset = std::fs::metadata(&tmp_path)
                    .ok()
                    .filter(|metadata| metadata.is_file())
                    .map(|metadata| metadata.len().min(task.total_size as u64) as i64)
                    .unwrap_or(0);
                let restart = self.transition_failure(
                    &task,
                    TransferState::RestartRequired,
                    TransferErrorKind::SessionExpired,
                    "进程中断，保留已验证下载断点并重新建立 Range 请求",
                )?;
                let pending = self.transition(
                    restart.id,
                    restart.state_revision,
                    TransferState::Pending,
                    TransferPatch {
                        error_kind: ColumnPatch::Clear,
                        error_message: ColumnPatch::Clear,
                        finished_at: ColumnPatch::Clear,
                        transferred: Some(durable_offset),
                        resume_offset: Some(durable_offset),
                        ..Default::default()
                    },
                )?;
                // 断点已回写，执行交给后台并发通道。
                summary.runnable_task_ids.push(pending.id);
            }
            _ => {
                self.transition_failure(
                    &task,
                    TransferState::Failed,
                    TransferErrorKind::Validation,
                    "该中断操作暂不支持自动恢复",
                )?;
                summary.failed += 1;
            }
        }
        Ok(summary)
    }

    /// 将单任务启动恢复统计合并到本轮汇总。
    fn merge_startup_summary(
        summary: &mut StartupRecoverySummary,
        task_summary: StartupRecoverySummary,
    ) {
        summary.completed += task_summary.completed;
        summary.waiting_network += task_summary.waiting_network;
        summary.verifying_remote += task_summary.verifying_remote;
        summary.failed += task_summary.failed;
        summary
            .recovered_cloud_files
            .extend(task_summary.recovered_cloud_files);
        summary
            .runnable_task_ids
            .extend(task_summary.runnable_task_ids);
    }

    /// 抑制启动期同路径旧任务，并保留可能的远程写入结果。
    fn suppress_startup_duplicate(&self, task: &TransferTask) -> AppResult<bool> {
        let _activity = self.begin_activity(task)?;
        let state = task.state_kind().map_err(transition_error)?;
        let operation = task.operation_kind().map_err(transition_error)?;
        if state == TransferState::Running
            && matches!(
                operation,
                Some(TransferOperation::Create | TransferOperation::Update)
            )
        {
            self.transition_failure(
                task,
                TransferState::VerifyingRemote,
                TransferErrorKind::RemoteAmbiguous,
                "启动恢复发现同路径多个活动任务；旧远端写入等待核验",
            )?;
            return Ok(true);
        }
        self.transition_failure(
            task,
            TransferState::RestartRequired,
            if state == TransferState::Running {
                TransferErrorKind::SessionExpired
            } else {
                TransferErrorKind::LocalChanged
            },
            "启动恢复仅保留同路径最新任务，旧任务等待重新规划",
        )?;
        Ok(false)
    }
}
