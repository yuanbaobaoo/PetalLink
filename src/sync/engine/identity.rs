//! 核验同步目录身份，隔离有争议的子树，禁止旧任务借道恢复。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;

use super::SyncEngine;
use crate::core::paths::safe_join_under;
use crate::data::repository;
use crate::error::{AppError, AppResult};
use crate::mount::manager::XATTR_FILE_ID;
use crate::sync::path_recovery::BlockedPathChange;
use crate::sync::state::EngineLifecycle;

impl SyncEngine {
    /// 同步命令必须等首次扫描和必要后台服务全部就绪。
    pub(crate) fn ensure_available(&self) -> AppResult<()> {
        self.ensure_cycle_active()?;
        if !self.started.load(Ordering::Acquire)
            || !matches!(
                self.state.lock().lifecycle,
                EngineLifecycle::Ready | EngineLifecycle::Degraded
            )
        {
            return Err(AppError::generic("同步服务尚未就绪，请检查同步状态"));
        }
        Ok(())
    }

    /// 手动对齐和按需落地共享传输活动的隔离规则。
    pub(crate) fn check_path_allowed(&self, rel: &str) -> AppResult<()> {
        self.activity.check_path(rel)
    }

    /// 先发布故障再关闭准入，保留最后的失败快照供界面查询。
    pub(super) fn fail_service(&self, message: String) {
        self.started.store(false, Ordering::Release);
        let _ = self.update_runtime_and_broadcast(|runtime| {
            runtime.lifecycle = EngineLifecycle::Failed;
            runtime.engine_error = Some(message);
            runtime.is_running = false;
            runtime.is_indexing = false;
            runtime.sync_phase = None;
        });
        self.shutdown_sync();
    }

    /// 恢复延后的首次同步后，才允许目录消费者领取持久作业。
    pub(super) fn publish_ready(&self) -> AppResult<()> {
        self.update_runtime_and_broadcast(|runtime| {
            runtime.lifecycle = if runtime.isolated_paths.is_empty() {
                EngineLifecycle::Ready
            } else {
                EngineLifecycle::Degraded
            };
            runtime.engine_error = None;
        })?;
        self.notify_folder_queue_changed();
        Ok(())
    }

    /// 只核对当前可信云树与本地目录，不触发上传、下载或删除规划。
    pub(crate) async fn recheck_directories(self: &std::sync::Arc<Self>) -> AppResult<()> {
        let owner = self.cycle.lock_owner().await;
        self.ensure_available()?;
        if !self.cloud_tree_is_trusted() {
            return Err(AppError::generic("云端索引尚未就绪，请稍后重试"));
        }
        let _guard = self
            .try_begin_folder_sync_guard()
            .ok_or_else(|| AppError::generic("有对齐作业正在运行，请稍后重试"))?;
        drop(owner);
        let _activity = self.begin_external_activity()?;
        self.refresh_directory_identities().await?;
        Ok(())
    }

    /// 目录核验在阻塞线程中完成，避免持有数据库或云树锁访问文件系统。
    pub(super) async fn refresh_directory_identities(&self) -> AppResult<Vec<BlockedPathChange>> {
        let root = self
            .mount
            .as_ref()
            .ok_or_else(|| AppError::generic("同步挂载未初始化"))?
            .mount_dir()
            .to_owned();
        let records = repository::load_all(&self.db.lock())?;
        let mut entries = BTreeMap::new();
        // 云端新目录也需要检查，不能给不同身份的本地目录补写基线。
        {
            let cloud = self.cloud.lock();
            for (path, file) in &cloud.tree {
                if file.is_folder() {
                    entries.insert(path.clone(), (file.id.clone(), false));
                }
            }
            for row in records.into_iter().filter(|row| row.is_folder) {
                let mismatch = cloud
                    .tree
                    .get(&row.local_path)
                    .is_some_and(|f| !f.is_folder() || f.id != row.file_id);
                entries.insert(row.local_path, (row.file_id, mismatch));
            }
        }
        let blocked = tokio::task::spawn_blocking(move || inspect_directories(&root, entries))
            .await
            .map_err(|error| AppError::generic(format!("目录身份核验中断：{error}")))??;
        let roots = blocked
            .iter()
            .map(|b| b.old_path.clone())
            .collect::<Vec<_>>();
        self.activity.replace_isolated(roots.clone());
        // 只在集合变化时记录，避免固定轮询反复输出同一错误。
        if self.state.lock().isolated_paths != roots {
            if roots.is_empty() {
                tracing::info!("目录身份核验已恢复");
            } else {
                tracing::warn!(
                    count = roots.len(),
                    paths = ?roots.iter().take(20).collect::<Vec<_>>(),
                    "目录身份隔离范围变化"
                );
            }
            self.update_runtime_and_broadcast(|runtime| {
                runtime.isolated_paths = roots;
                if matches!(
                    runtime.lifecycle,
                    EngineLifecycle::Ready | EngineLifecycle::Degraded
                ) {
                    runtime.lifecycle = if runtime.isolated_paths.is_empty() {
                        EngineLifecycle::Ready
                    } else {
                        EngineLifecycle::Degraded
                    };
                }
            })?;
            self.notify_backoff_schedule_changed();
        }
        Ok(blocked)
    }
}

/// 不跟随符号链接，也不把挂载根消失误判成所有目录都被删除。
fn inspect_directories(
    root: &Path,
    entries: BTreeMap<String, (String, bool)>,
) -> AppResult<Vec<BlockedPathChange>> {
    if !root.is_dir() {
        return Err(AppError::generic("挂载根目录不可用，已暂停规划"));
    }
    let mut blocked = Vec::<BlockedPathChange>::new();
    for (rel, (id, mismatch)) in entries {
        if blocked
            .iter()
            .any(|b| crate::core::paths::is_same_or_in_subtree(&rel, &b.old_path))
        {
            continue;
        }
        let path = safe_join_under(root, &rel, true)?;
        let unsafe_identity = crate::sync::hydration::validate_safe_parent_chain(root, &path, true)
            .is_err()
            || match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    mismatch
                        || match crate::platform::xattr::get(&path, XATTR_FILE_ID) {
                            Ok(Some(owner)) => owner != id.as_bytes(),
                            Ok(None) => false,
                            Err(_) => true,
                        }
                }
                Ok(_) => true,
                Err(error) => error.kind() != std::io::ErrorKind::NotFound || mismatch,
            };
        if unsafe_identity {
            blocked.push(BlockedPathChange {
                old_path: rel.clone(),
                new_path: rel,
                file_id: id,
            });
        }
    }
    Ok(blocked)
}
