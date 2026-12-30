//! 同步动作的并发编排与非传输动作实现。

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{stream, FutureExt, StreamExt};
use tokio::sync::Semaphore;

use crate::data::repository::{self, sync_status, SyncItem};
use crate::error::{AppError, AppResult};
use crate::sync::state::{ActionResult, SyncAction, SyncActionType};

use super::SyncExecutor;

/// 文件冲突与备份操作。
mod conflict;

impl SyncExecutor {
    /// 并发执行全部动作。
    /// 对齐 dart `executor.executeAll`。
    pub async fn execute_all(&self, actions: &[SyncAction]) -> Vec<ActionResult> {
        // 历史修剪会修改数据库，因此单独申请活动许可；每个动作取得并发槽后仍会复查。
        if self.db.is_some() {
            let prune_activity = match self.begin_action_activity(None) {
                Ok(activity) => activity,
                Err(error) => {
                    return actions
                        .iter()
                        .map(|_| Self::engine_stopped_result(&error))
                        .collect()
                }
            };
            self.prune_transfer_history();
            drop(prune_activity);
        }

        let concurrency = self.concurrency.max(1) as usize;
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut indexed_results: Vec<(usize, ActionResult)> =
            stream::iter(actions.iter().cloned().enumerate())
                .map(|(action_id, action)| {
                    let sem = semaphore.clone();
                    let executor = self.clone_executor();
                    async move {
                        let execution = std::panic::AssertUnwindSafe(async {
                            let _slot = match sem.acquire_owned().await {
                                Ok(slot) => slot,
                                Err(error) => {
                                    return ActionResult {
                                        success: false,
                                        error_message: Some(format!("执行器已关闭：{error}")),
                                        deferred: true,
                                        cloud_file: None,
                                    }
                                }
                            };
                            // 关闭先封门再等待旧任务，排队动作不得在此后启动回调。
                            let _activity = match executor
                                .begin_action_activity(action.relative_path.as_deref())
                            {
                                Ok(activity) => activity,
                                Err(error) => return Self::engine_stopped_result(&error),
                            };
                            executor.execute_one(&action).await
                        })
                        .catch_unwind()
                        .await;
                        let result = match execution {
                            Ok(result) => result,
                            Err(_) => ActionResult {
                                success: false,
                                error_message: Some(format!(
                                    "动作 {action_id} 执行 panic，已按原身份记录失败"
                                )),
                                deferred: false,
                                cloud_file: None,
                            },
                        };
                        (action_id, result)
                    }
                })
                .buffer_unordered(concurrency)
                .collect()
                .await;
        indexed_results.sort_by_key(|(action_id, _)| *action_id);
        indexed_results
            .into_iter()
            .map(|(_, result)| result)
            .collect()
    }

    /// 在动作真正执行前通过引擎活动门。
    fn begin_action_activity(
        &self,
        relative_path: Option<&str>,
    ) -> AppResult<Option<Box<dyn Send>>> {
        self.action_activity_gate
            .as_ref()
            .map(|gate| gate.begin(relative_path))
            .transpose()
    }

    /// 为冲突副本登记路径活动，防止 FUSE 在副本落位期间并发写入。
    fn begin_copy_activity(&self, copy_path: &std::path::Path) -> AppResult<Option<Box<dyn Send>>> {
        let mount = self
            .mount
            .as_ref()
            .ok_or_else(|| AppError::generic("mount manager 未初始化，无法保护冲突副本路径"))?;
        let relative = crate::core::paths::relative_path_from_mount(mount.mount_dir(), copy_path)?;
        self.begin_action_activity(Some(&relative))
    }

    /// 使用 no-replace 原子重命名分配冲突副本；EEXIST 时重新选名，绝不覆盖竞态目标。
    fn rename_to_unique_copy(
        &self,
        source: &std::path::Path,
        local_path: &std::path::Path,
        side_label: &str,
        stamp: &chrono::DateTime<chrono::Utc>,
    ) -> AppResult<(PathBuf, Option<Box<dyn Send>>)> {
        for _ in 0..32 {
            let candidate = crate::sync::conflict::dedupe_copy_path(local_path, side_label, stamp);
            let activity = self.begin_copy_activity(&candidate)?;
            match crate::sync::path_recovery::rename_no_replace(source, &candidate) {
                Ok(()) => return Ok((candidate, activity)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    drop(activity);
                }
                Err(error) => {
                    return Err(AppError::generic(format!("原子创建冲突副本失败：{error}")))
                }
            }
        }
        Err(AppError::generic("冲突副本路径持续被占用，请稍后重试"))
    }

    /// 在原文件同目录分配 watcher/FUSE 都会忽略的冲突下载暂存路径。
    fn allocate_conflict_staging(local_path: &std::path::Path) -> AppResult<PathBuf> {
        let parent = local_path
            .parent()
            .ok_or_else(|| AppError::generic("冲突文件缺少父目录"))?;
        for _ in 0..32 {
            let candidate = parent.join(format!(
                ".hwcloud_conflict-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            match std::fs::symlink_metadata(&candidate) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
                Ok(_) => continue,
                Err(error) => {
                    return Err(AppError::generic(format!(
                        "检查冲突下载暂存路径失败：{error}"
                    )))
                }
            }
        }
        Err(AppError::generic("无法分配冲突下载暂存路径"))
    }

    /// 将引擎关闭拒绝转为不记录同步失败的延迟结果。
    fn engine_stopped_result(error: &AppError) -> ActionResult {
        ActionResult {
            success: false,
            error_message: Some(error.to_string()),
            // 取消不是同步失败，不应生成 FAILED 兼容基线。
            deferred: true,
            cloud_file: None,
        }
    }

    /// 执行单个动作。
    async fn execute_one(&self, action: &SyncAction) -> ActionResult {
        tracing::debug!(rel = action.relative_path.as_deref(), action_type = ?action.action_type, "executor: 开始执行");

        if matches!(
            action.action_type,
            SyncActionType::Upload | SyncActionType::Download
        ) {
            return self.execute_transfer_action(action).await;
        }

        let result = match action.action_type {
            SyncActionType::Upload | SyncActionType::Download => unreachable!(),
            SyncActionType::CreatePlaceholder => self.do_create_placeholder(action).await,
            SyncActionType::CreateFolder => self.do_create_folder(action).await,
            SyncActionType::MoveInCloud => self.do_move_in_cloud(action).await,
            SyncActionType::DeleteFromCloud => self.do_delete_from_cloud(action).await,
            SyncActionType::DeleteFromLocal => self.do_delete_from_local(action).await,
            SyncActionType::CreateConflictCopy => self.do_conflict(action).await,
            SyncActionType::BackupBeforeCloudDelete => {
                self.do_backup_before_cloud_delete(action).await
            }
            SyncActionType::Skip => ActionResult {
                success: true,
                error_message: Some(action.reason.clone().unwrap_or_default()),
                deferred: false,
                cloud_file: None,
            },
        };

        result
    }

    /// 修剪传输历史（保留最近 100 条已结束任务）。
    fn prune_transfer_history(&self) {
        if let Some(db) = &self.db {
            {
                let conn = db.lock();
                let _ = repository::prune_transfer_history(&conn, 100);
            }
        }
    }

    // ===== 各动作实现 =====

    /// 统一记录动作执行结果日志（成功 info / 失败 warn）。
    ///
    /// 替代各 do_* 方法中重复的 `if result.success { info } else { warn }` 模式。
    /// - `deferred` 为 true 时跳过失败日志（仅 do_upload/do_download 的延迟场景用）
    pub(super) fn log_action_result(
        rel: &str,
        verb_success: &str,
        verb_fail: &str,
        result: &ActionResult,
    ) {
        if result.success {
            tracing::info!(rel, "{verb_success}");
        } else if !result.deferred {
            tracing::warn!(
                rel,
                error = result.error_message.as_deref().unwrap_or("?"),
                "{verb_fail}"
            );
        }
    }

    /// 为云端文件创建本地占位符并记录 cloud-only 基线。
    async fn do_create_placeholder(&self, action: &SyncAction) -> ActionResult {
        // 占位符必须同时具备云端元数据和可定位的相对路径。
        let cloud = match &action.cloud_file {
            Some(c) => c,
            None => return ActionResult::fail("缺少云端文件元数据", false),
        };
        let rel_path = match &action.relative_path {
            Some(p) => p,
            None => return ActionResult::fail("缺少相对路径", false),
        };
        // 先确保磁盘占位符，再写入 cloud-only 基线。
        if let Some(m) = &self.mount {
            match m
                .create_placeholder_if_needed(rel_path, &cloud.id, cloud.size)
                .await
            {
                Ok(()) => {
                    // 对齐 dart：写 DB 记录（status=cloudOnly），防止孤儿占位符
                    if let (Some(db), Some(local_path)) = (&self.db, &action.local_path) {
                        {
                            let conn = db.lock();
                            let _ = repository::upsert(
                                &conn,
                                &SyncItem {
                                    file_id: cloud.id.clone(),
                                    local_path: local_path.clone(),
                                    parent_folder_id: cloud
                                        .parent_folder
                                        .as_ref()
                                        .and_then(|v| v.first().cloned()),
                                    name: cloud.name.clone(),
                                    is_folder: false,
                                    size: cloud.size,
                                    local_size: None,
                                    sha256: None,
                                    local_mtime: None,
                                    cloud_edited_time: cloud
                                        .edited_time
                                        .map(|t| t.timestamp_millis()),
                                    last_sync_time: None,
                                    status: sync_status::CLOUD_ONLY,
                                    error_message: None,
                                },
                            );
                        }
                    }
                    ActionResult::ok(None)
                }
                Err(e) => ActionResult::fail(e.to_string(), false),
            }
        } else {
            ActionResult::fail("mount manager 未初始化", false)
        }
    }

    /// 确保本地目录存在，或在云端安全创建新目录。
    async fn do_create_folder(&self, action: &SyncAction) -> ActionResult {
        let rel = action.relative_path.as_deref().unwrap_or("?");
        // 本地新文件夹（无云端文件）→ 调 createFolder API
        let result = if let Some(cloud_file) = &action.cloud_file {
            // 云端已有文件夹 → 本地 ensure
            if !cloud_file.is_folder() {
                return ActionResult::fail("创建本地目录动作携带的云端资源不是文件夹", false);
            }
            if let Some(m) = &self.mount {
                match m.ensure_folder_with_file_id(rel, &cloud_file.id) {
                    Ok(_) => ActionResult::ok(None),
                    Err(e) => ActionResult::fail(e.to_string(), false),
                }
            } else {
                ActionResult::ok(None)
            }
        } else {
            // 云端文件名只取相对路径最后一段，避免路径分隔符触发接口校验失败。
            // 之前 name = "学习/程序设计"（含 /）撞华为文件名校验 → 400 21004002
            // 该取值与引擎写入数据库时提取末段名称的规则保持一致。
            let full = action.relative_path.as_deref().unwrap_or("新建文件夹");
            let name = full.rsplit('/').next().unwrap_or(full);

            // FilesApi 内部统一执行父目录范围查重、严格响应核验和响应丢失后的唯一收敛；
            // 列表失败时会 fail closed，绝不会继续发送非幂等 POST。
            match self
                .files_api
                .create_folder(name, action.parent_file_id.as_deref())
                .await
            {
                Ok(f) => {
                    // 远端身份确认后立即回填本地目录 xattr。若本地已被另一身份占用，
                    // 远端结果由下轮查重收敛，但本轮不得写入错误基线。
                    if let Some(mount) = &self.mount {
                        if let Err(error) = mount.ensure_folder_with_file_id(rel, &f.id) {
                            ActionResult {
                                success: false,
                                error_message: Some(error.to_string()),
                                deferred: true,
                                cloud_file: Some(f),
                            }
                        } else {
                            ActionResult::ok(Some(f))
                        }
                    } else {
                        ActionResult::ok(Some(f))
                    }
                }
                Err(e) => ActionResult::fail(e.to_string(), false),
            }
        };
        Self::log_action_result(rel, "创建目录成功", "创建目录失败", &result);
        result
    }

    /// 在本地身份与目标去重校验通过后更新云端文件路径。
    async fn do_move_in_cloud(&self, action: &SyncAction) -> ActionResult {
        // 所有不确定前置条件均延迟重规划，不直接标记永久失败。
        let deferred = |technical_message: String| {
            let user_message = crate::sync::user_messages::simplify_sync_error(&technical_message);
            tracing::info!(
                technical_reason = %technical_message,
                user_message = %user_message,
                "云端路径变更等待重新检查"
            );
            ActionResult::fail(user_message.into_owned(), true)
        };
        // 远端身份、目标父目录和本地路径缺一不可。
        let Some(file_id) = action.file_id.as_deref() else {
            return deferred("云端路径变更缺少 fileId，等待重新规划".to_string());
        };
        let Some(target_parent) = action.parent_file_id.as_deref() else {
            return deferred("云端路径变更的目标父目录尚未取得 fileId，等待重新规划".to_string());
        };
        let Some(relative_path) = action.relative_path.as_deref() else {
            return deferred("云端路径变更缺少目标相对路径，等待重新规划".to_string());
        };
        let Some(local_path) = action.local_path.as_deref().map(PathBuf::from) else {
            return deferred("云端路径变更缺少本地路径，等待重新规划".to_string());
        };
        let Some(planned_cloud_file) = action.cloud_file.as_ref() else {
            return deferred("云端路径变更缺少规划时的稳定身份与类型，等待重新规划".to_string());
        };
        if planned_cloud_file.id != file_id {
            return deferred("云端路径变更的规划身份与 fileId 不一致，等待重新规划".to_string());
        }

        // 写入前确认目标仍携带同一远端身份；本地再次移动时等待重新规划。
        let local_identity = std::fs::symlink_metadata(&local_path)
            .ok()
            .filter(|metadata| {
                !metadata.file_type().is_symlink()
                    && if planned_cloud_file.is_folder() {
                        metadata.is_dir()
                    } else {
                        metadata.is_file()
                    }
            })
            .and_then(|_| {
                crate::platform::xattr::get(&local_path, crate::mount::manager::XATTR_FILE_ID)
                    .ok()
                    .flatten()
            })
            .and_then(|bytes| String::from_utf8(bytes).ok());
        if local_identity.as_deref() != Some(file_id) {
            return deferred(
                "云端路径变更执行前本地路径或 fileId 已变化，等待重新规划".to_string(),
            );
        }

        // 目标名称来自规范化相对路径的末段。
        let target_name = relative_path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(relative_path);
        // 写入前列出目标目录，存在同名不同 ID 时禁止覆盖。
        let target_files = match self.files_api.list_all(Some(target_parent)).await {
            Ok(files) => files,
            Err(error) => {
                return deferred(format!("核验移动目标目录失败，未发送远端写入：{error}"))
            }
        };
        if target_files
            .iter()
            .any(|file| file.id.as_str() != file_id && file.name.as_str() == target_name)
        {
            return deferred(format!(
                "目标目录已存在同名云端文件 {target_name}，拒绝覆盖并等待重新规划"
            ));
        }

        // 写入后按 fileId 复核名称和父目录，使响应丢失的路径变更仍可幂等收敛。
        let result = match self
            .files_api
            .update(file_id, Some(target_name), Some(target_parent), None)
            .await
        {
            Ok(file)
                if file.id == file_id
                    && file.is_folder() == planned_cloud_file.is_folder() =>
            {
                ActionResult::ok(Some(file))
            }
            Ok(_) => deferred(
                "云端路径变更响应的稳定身份或文件类型不一致，等待重新核验".to_string(),
            ),
            Err(error) => match self.files_api.get(file_id).await {
                Ok(file)
                    if file.id.as_str() == file_id
                        && file.is_folder() == planned_cloud_file.is_folder()
                        && file.name.as_str() == target_name
                        && file.parent_folder.as_deref().is_some_and(|parents| {
                            parents.len() == 1 && parents[0].as_str() == target_parent
                        }) =>
                {
                    tracing::info!(
                        file_id,
                        target_parent,
                        target_name,
                        %error,
                        "路径变更响应不确定，但 fileId GET 已确认目标名称与父目录"
                    );
                    ActionResult::ok(Some(file))
                }
                Ok(_) => deferred(format!(
                    "远端路径变更尚未生效，保留原基线等待重新规划：{error}"
                )),
                Err(verification_error) => deferred(format!(
                    "远端路径变更结果不确定，保留原基线等待重新规划：{error}；核验失败：{verification_error}"
                )),
            },
        };
        Self::log_action_result(
            relative_path,
            "更新云端文件路径成功",
            "更新云端文件路径失败",
            &result,
        );
        result
    }

    /// 回收云端文件，并在响应不确定时核实真实结果。
    async fn do_delete_from_cloud(&self, action: &SyncAction) -> ActionResult {
        let file_id = match &action.file_id {
            Some(id) => id.clone(),
            None => return ActionResult::fail("缺少 fileId", false),
        };
        let rel = action.relative_path.as_deref().unwrap_or("?");
        // 执行前最后一次本地复核：规划到执行之间路径可能已经恢复（用户撤销删除、
        // 卷重新挂载、目录被替换）。这一步与周期闸门同语义，是防误删的最后一道。
        if let (Some(mount), Some(relative_path)) = (&self.mount, action.relative_path.as_deref()) {
            let abs = mount.mount_dir().join(relative_path);
            match std::fs::symlink_metadata(&abs) {
                Ok(_) => {
                    tracing::warn!(rel, "拒绝删除云端文件：本地路径在执行时仍然存在");
                    return ActionResult::fail(
                        "本地路径仍然存在，已拒绝删除云端文件",
                        // 延后而非失败：下一轮重新规划，交给周期闸门统一判定。
                        true,
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(rel, %error, "无法确认本地路径不存在，拒绝删除云端文件");
                    return ActionResult::fail("无法确认本地路径不存在，已拒绝删除云端文件", true);
                }
            }
        }
        let result = match self.files_api.delete(&file_id).await {
            Ok(()) => ActionResult::ok(None),
            Err(e) => match self.files_api.verify_deleted(&file_id).await {
                Ok(true) => {
                    tracing::info!(
                        rel,
                        file_id,
                        "删除响应不确定，但 fileId 核验已确认回收/不存在"
                    );
                    ActionResult::ok(None)
                }
                Ok(false) => ActionResult {
                    success: false,
                    error_message: Some(format!("{e}；远端核验显示文件仍未回收")),
                    deferred: false,
                    cloud_file: None,
                },
                Err(verification_error) => ActionResult {
                    success: false,
                    error_message: Some(format!("{e}；删除结果核验失败：{verification_error}")),
                    deferred: true,
                    cloud_file: None,
                },
            },
        };
        Self::log_action_result(rel, "删除云端文件成功", "删除云端文件失败", &result);
        result
    }
}
