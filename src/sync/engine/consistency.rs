//! 全量刷新、Changes、恢复任务及后台传输共享同一份版本化云端视图。
use super::{CloudCheckpointState, SyncEngine};
use crate::drive::models::DriveFile;
use crate::error::{AppError, AppResult};
use crate::sync::cloud_tree::{persist_cloud_checkpoint, CloudTreeCache};
use crate::sync::planner::DbSnapshotEntry;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

impl CloudCheckpointState {
    /// 在修改树、路径、游标或信任状态的临界区递增，禁止跨网络请求持锁。
    pub(super) fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}

impl SyncEngine {
    /// 先校验候选来源，再同步提交磁盘与内存，防止旧任务推进游标或覆盖新版本。
    pub(super) fn publish_checkpoint(
        &self,
        checkpoint: CloudTreeCache,
        revision: u64,
        persist_to: Option<&str>,
    ) -> AppResult<()> {
        let mut cloud = self.cloud.lock();
        if revision != cloud.revision {
            return Err(AppError::CheckpointSuperseded);
        }
        // 持久化路径共享同一临时文件，提交者必须串行。这里不取数据库锁、不发事件。
        if let Some(root) = persist_to {
            if let Err(error) = persist_cloud_checkpoint(root, &checkpoint) {
                cloud.trusted = false;
                cloud.changed();
                return Err(error);
            }
            self.last_checkpoint_persist_ms
                .store(chrono::Utc::now().timestamp_millis(), Ordering::Relaxed);
        }
        cloud.tree = checkpoint.tree;
        cloud.path_to_id = checkpoint.path_to_id;
        cloud.root_folder_id = checkpoint.root_folder_id;
        cloud.cursor = checkpoint.cursor;
        cloud.trusted = true;
        cloud.changed();
        Ok(())
    }

    /// 当索引落后于已提交的同一对象时，先按 ID 点查。仅修正云端视图，不修改成功基线。
    pub(super) async fn refresh_regressed_versions(
        &self,
        cloud: &mut HashMap<String, DriveFile>,
        db: &HashMap<String, DbSnapshotEntry>,
    ) -> AppResult<()> {
        use futures_util::{stream, StreamExt};
        let suspect = db
            .iter()
            .filter_map(|(path, item)| {
                let file = cloud.get(path)?;
                crate::sync::planner::version_regressed(file, item)
                    .then(|| (path.clone(), file.id.clone()))
            })
            .collect::<Vec<_>>();
        if suspect.is_empty() {
            return Ok(());
        }
        // 仅处理落后路径，限制并行度；单个文件的网络错误不阻断其他目录。
        let mut checks = stream::iter(suspect)
            .map(|(path, id)| async move {
                let result = self.files_api.get(&id).await;
                (path, id, result)
            })
            .buffer_unordered(4);
        while let Some((path, id, result)) = checks.next().await {
            self.ensure_cycle_active()?;
            let Ok(file) = result else { continue };
            if file.id != id || self.observe_remote_version(&path, &file).is_err() {
                continue;
            }
            // 以合并后的索引为准。若对象已移动，不能把新位置的内容下载到旧路径。
            if let Some(current) = self.cloud_file_at(&path).filter(|f| f.id == id) {
                cloud.insert(path, current);
            }
        }
        Ok(())
    }
}

/// 历史上传没有确定的服务器响应时，必须由本地稳定内容和远端摘要共同证明成功。
pub(super) fn verify_pending_content(
    path: &std::path::Path,
    remote: &DriveFile,
) -> Option<(i64, u64)> {
    let hash = remote.content_hash.as_deref()?;
    crate::sync::download_guard::check_owner(path, &remote.id).ok()?;
    if remote.is_folder() || remote.id.is_empty() || remote.edited_time.is_none() {
        return None;
    }
    let snapshot = || {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.is_file() || meta.len() as i64 != remote.size {
            return None;
        }
        Some((crate::core::fs_meta::metadata_mtime_ms(&meta)?, meta.len()))
    };
    let before = snapshot()?;
    let digest = crate::mount::file_hasher::hash_file_blocking(path).ok()?;
    (digest.eq_ignore_ascii_case(hash) && before == snapshot()?).then_some(before)
}

/// 目录删除会连带删除所有后代。即使文件级动作被拦截，也必须保护有版本争议的祖先。
pub(super) fn protect_unresolved_subtrees(
    actions: &mut Vec<crate::sync::state::SyncAction>,
    snapshot: &crate::sync::planner::SyncSnapshot,
) {
    use crate::sync::state::SyncActionType;
    if !actions
        .iter()
        .any(|a| a.action_type == SyncActionType::DeleteFromCloud)
    {
        return;
    }
    let mut protected = std::collections::HashSet::new();
    for (path, base) in &snapshot.db {
        let Some(remote) = snapshot.cloud.get(path) else {
            continue;
        };
        if remote.id == base.file_id
            && remote.is_folder() == base.is_folder
            && !crate::sync::planner::version_regressed(remote, base)
        {
            continue;
        }
        let mut prefix = path.as_str();
        while protected.insert(prefix) {
            let Some((parent, _)) = prefix.rsplit_once('/') else {
                break;
            };
            prefix = parent;
        }
    }
    actions.retain(|action| {
        let skip = action.action_type == SyncActionType::DeleteFromCloud
            && action.relative_path.as_deref().is_some_and(|rel| protected.contains(rel));
        if skip {
            tracing::warn!(path = ?action.relative_path, "子树存在未核实的身份或旧版本，暂缓云端删除");
        }
        !skip
    });
}
