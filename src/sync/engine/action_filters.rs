//! 同步动作的纯过滤、补全与规划去重。

use std::collections::{HashMap, HashSet};

use crate::data::repository::TransferTask;
use crate::mount::skip::SkipMatcher;
use crate::sync::path_recovery::BlockedPathChange;
use crate::sync::planner::DbSnapshotEntry;
use crate::sync::state::{SyncAction, SyncActionType};
use crate::sync::transfer_state::TransferState;

use crate::core::paths::{is_same_or_in_subtree as is_in_subtree, paths_overlap};

/// 移除命中统一 skip 规则的动作，保证本地扫描与双向规划口径一致。
pub(super) fn filter_skipped_paths(actions: &mut Vec<SyncAction>, skip_matcher: &SkipMatcher) {
    let before = actions.len();
    actions.retain(|action| {
        !action
            .relative_path
            .as_deref()
            .is_some_and(|path| skip_matcher.should_skip_relative_path(path))
    });
    let skipped = before.saturating_sub(actions.len());
    if skipped > 0 {
        tracing::debug!(skipped, "已忽略命中 skipPatterns 的同步动作");
    }
}

/// 隔离仍有持久活动任务的身份与路径，禁止结构动作抢先改写远端。
///
/// 返回被隔离的**结构性**动作数（删除/建目录/移动/占位等）：这些动作只是「本轮暂缓」，
/// 调用方把数量发布到同步状态，让用户看得到「删除点了没反应」的真实原因。
/// 上传/下载的暂缓由传输队列自身展示，不在这里重复计数。
pub(super) fn filter_active_transfer_actions(
    actions: &mut Vec<SyncAction>,
    db: &HashMap<String, DbSnapshotEntry>,
    tasks: &[TransferTask],
) -> usize {
    let active_tasks = tasks
        .iter()
        .filter(|task| task.occupies_path())
        .collect::<Vec<_>>();
    if active_tasks.is_empty() {
        return 0;
    }

    let db_path_by_file_id = db
        .iter()
        .map(|(path, entry)| (entry.file_id.as_str(), path.as_str()))
        .collect::<HashMap<_, _>>();
    let mut retained = Vec::with_capacity(actions.len());
    let mut deferred_structural = 0_usize;
    let mut skipped = 0_usize;
    for action in actions.drain(..) {
        let action_file_id = action.file_id.as_deref();
        let action_path = action.relative_path.as_deref();
        let source_path =
            action_file_id.and_then(|file_id| db_path_by_file_id.get(file_id).copied());
        let blocked = active_tasks.iter().any(|task| {
            let same_file_id =
                action_file_id.is_some() && action_file_id == task.file_id.as_deref();
            let overlaps_path = task.relative_path.as_deref().is_some_and(|task_path| {
                action_path.is_some_and(|path| paths_overlap(path, task_path))
                    || source_path.is_some_and(|path| paths_overlap(path, task_path))
            });
            same_file_id || overlaps_path
        });
        if !blocked {
            retained.push(action);
            continue;
        }
        skipped += 1;
        // 只统计结构性动作：文件传输的进度在传输队列里可见。
        if !matches!(
            action.action_type,
            SyncActionType::Upload | SyncActionType::Download
        ) {
            deferred_structural += 1;
        }
    }
    *actions = retained;
    // 只有结构性动作被隔离才值得 INFO（用户可能看到「删除没反应」）；
    // 文件传输被隔离属正常去重，压到 debug 避免批量上传时每周期刷一条 WARN。
    if deferred_structural > 0 {
        tracing::info!(
            skipped,
            structural = deferred_structural,
            active = active_tasks.len(),
            "已隔离尚有持久活动任务的同步动作"
        );
    } else if skipped > 0 {
        tracing::debug!(
            skipped,
            active = active_tasks.len(),
            "已隔离尚有持久活动任务的同步动作"
        );
    }
    deferred_structural
}

/// 抑制「云端删除意图」子树下的本地物化动作。
///
/// 用户删除本地文件夹后，planner 会为云端目录提出 `DeleteFromCloud`；同一轮规划里
/// 「云端仍有、本地没有、DB 也没有」的子项会被判成「云端新文件 → 创建占位」。
/// 两者一起执行就会把刚删掉的目录“长回来”（2026-11-23 压测 D3）。
///
/// 安全方向：删除意图优先——包括被宽限期或批量闸门降级为 Skip 的路径，
/// 子树里的占位/建目录动作一律丢弃；云端数据不受影响（删除本身仍受各道闸门约束）。
pub(super) fn suppress_rehydration_under_delete_intents(
    actions: &mut Vec<SyncAction>,
    delete_intent_paths: &[String],
) {
    if delete_intent_paths.is_empty() {
        return;
    }
    let before = actions.len();
    actions.retain(|action| {
        let is_cloud_materialization = action.action_type == SyncActionType::CreatePlaceholder
            || (action.action_type == SyncActionType::CreateFolder && action.cloud_file.is_some());
        if !is_cloud_materialization {
            return true;
        }
        let Some(path) = action.relative_path.as_deref() else {
            return true;
        };
        // 只按「路径是删除意图的后代」判断：兄弟目录不受影响。
        !delete_intent_paths
            .iter()
            .any(|intent| is_in_subtree(path, intent))
    });
    let skipped = before.saturating_sub(actions.len());
    if skipped > 0 {
        tracing::info!(
            skipped,
            intents = delete_intent_paths.len(),
            "已抑制删除意图子树下的本地物化动作"
        );
    }
}

/// 隔离已被终态失败任务占位的路径。
///
/// 失败行是显式的人工重试锚点：同一路径每分钟重新规划出来的动作都会被这条行
/// 挡回成 `BlockedByActiveIntent`（历史每天上万条），除了刷日志没有任何进展。
/// 因此这些动作直接跳过，只保留每周期一条汇总告警。
///
/// 只保护「失败路径本身及其后代」：**祖先**路径必须放行。用户删除整个本地目录时，
/// 目录删除动作会与它下面每条失败行重叠；如果按对称重叠拦截，几百条
/// 「本地上传源不存在」的失败行会把父目录删除永久挡在门外（2026-11-23 压测 D3/D4）。
pub(super) fn filter_failed_transfer_actions(
    actions: &mut Vec<SyncAction>,
    tasks: &[TransferTask],
) {
    // 终态失败任务的相对路径；没有失败任务时不动动作列表。
    let failed_paths = tasks
        .iter()
        .filter(|task| task.state_kind() == Ok(TransferState::Failed))
        .filter_map(|task| task.relative_path.as_deref())
        .collect::<Vec<_>>();
    if failed_paths.is_empty() {
        return;
    }
    let before = actions.len();
    actions.retain(|action| {
        let Some(action_path) = action.relative_path.as_deref() else {
            return true;
        };
        // 失败锚点自身/后代：保留等待人工处理；祖先目录动作照常规划。
        !failed_paths
            .iter()
            .any(|failed_path| is_in_subtree(action_path, failed_path))
    });
    let skipped = before.saturating_sub(actions.len());
    if skipped > 0 {
        tracing::warn!(
            skipped,
            failed_paths = failed_paths.len(),
            "已跳过被失败任务占位的路径，等待人工重试或新的变更"
        );
    }
}

/// 隔离与待结算路径变化相交的动作，避免单个争议身份阻断无关同步。
pub(super) fn filter_blocked_path_changes(
    actions: &mut Vec<SyncAction>,
    blocked_changes: &[BlockedPathChange],
) {
    if blocked_changes.is_empty() {
        return;
    }
    let before = actions.len();
    let blocked_structure_roots = actions
        .iter()
        .filter(|action| action.action_type == SyncActionType::CreateFolder)
        .filter_map(|action| {
            let path = action.relative_path.as_deref()?;
            is_blocked_path_identity(Some(path), action.file_id.as_deref(), blocked_changes)
                .then(|| path.to_string())
        })
        .collect::<Vec<_>>();
    actions.retain(|action| {
        let directly_blocked = is_blocked_path_identity(
            action.relative_path.as_deref(),
            action.file_id.as_deref(),
            blocked_changes,
        );
        let depends_on_blocked_structure = action.relative_path.as_deref().is_some_and(|path| {
            blocked_structure_roots
                .iter()
                .any(|root| is_in_subtree(path, root))
        });
        !directly_blocked && !depends_on_blocked_structure
    });
    let skipped = before.saturating_sub(actions.len());
    if skipped > 0 {
        tracing::debug!(
            skipped,
            blocked = blocked_changes.len(),
            "已隔离待结算路径变化，其他同步动作继续执行"
        );
    }
}

/// 判断路径或稳定 fileId 是否与待结算路径变化相交。
pub(super) fn is_blocked_path_identity(
    path: Option<&str>,
    file_id: Option<&str>,
    blocked_changes: &[BlockedPathChange],
) -> bool {
    let file_id_blocked = file_id.is_some_and(|file_id| {
        blocked_changes
            .iter()
            .any(|change| change.file_id == file_id)
    });
    let path_blocked = path.is_some_and(|path| {
        blocked_changes.iter().any(|change| {
            paths_overlap(path, &change.old_path) || paths_overlap(path, &change.new_path)
        })
    });
    file_id_blocked || path_blocked
}

/// 丢弃近期远端删除路径上的回摆动作，但保留继续确认云端删除的动作。
pub(super) fn filter_anti_oscillation(actions: &mut Vec<SyncAction>, rdp: &HashMap<String, i64>) {
    actions.retain(|a| {
        let rel = match &a.relative_path {
            Some(p) => p,
            None => return true,
        };
        !rdp.contains_key(rel) || matches!(a.action_type, SyncActionType::DeleteFromCloud)
    });
}

/// 依据父路径映射，为尚未指定父目录的嵌套动作补充云端目录标识。
pub(super) fn fill_parent_file_ids(actions: &mut [SyncAction], p2i: &HashMap<String, String>) {
    for a in actions {
        if a.parent_file_id.is_some() || a.relative_path.is_none() {
            continue;
        }
        let rel = a.relative_path.as_ref().unwrap();
        if let Some(pos) = rel.rfind('/') {
            if let Some(pid) = p2i.get(&rel[..pos]) {
                a.parent_file_id = Some(pid.clone());
            }
        }
    }
}

/// 为「云端已删除目录下、有云端内容要创建」的动作补建目录链到云端。
///
/// 场景：云端删了整个目录 B（含 B/sub），本地改过 B/sub/f2.txt → f2 走
/// BackupBeforeCloudDelete 改名备份（本地目录链已保留）。但副本下轮 Upload、
/// 或本轮有 Upload/冲突副本/本地新目录落在被删目录下时，父目录已不在云端
/// path_to_id → 内容会落到云端根目录。本方法为这些「被删但有内容要放进去」的
/// 祖先目录补 CreateFolder（cloud_file=None，本地→云端重建），execute_actions_ordered
/// 阶段 1 会先建它们并回填 path_to_id，内容即落到正确目录。
pub(super) fn add_rescue_folder_recreations(
    actions: &mut Vec<SyncAction>,
    snapshot: &crate::sync::planner::SyncSnapshot,
    recently_deleted: &HashMap<String, i64>,
) {
    // 仅对「创建云端内容」的动作（上传/备份副本/冲突副本/本地新建目录）补建父目录链；
    // 下载/删除/占位不创建云端内容，无需为其父目录重建（避免误重建正在清理的目录）。
    let rescue_paths: Vec<String> = actions
        .iter()
        .filter(|a| {
            matches!(
                a.action_type,
                SyncActionType::Upload
                    | SyncActionType::MoveInCloud
                    | SyncActionType::BackupBeforeCloudDelete
                    | SyncActionType::CreateConflictCopy
            ) || (a.action_type == SyncActionType::CreateFolder && a.cloud_file.is_none())
        })
        .filter_map(|a| a.relative_path.clone())
        .collect();
    if rescue_paths.is_empty() {
        return;
    }

    // 已有动作的路径（owned，避免与下方 push 的可变借用冲突）
    let existing: HashSet<String> = actions
        .iter()
        .filter_map(|a| a.relative_path.clone())
        .collect();

    let mut to_recreate: HashSet<String> = HashSet::new();
    for path in &rescue_paths {
        // 枚举所有祖先目录前缀
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            let ancestor = parts[..i].join("/");
            if existing.contains(&ancestor) {
                continue;
            }
            // 祖先是「云端已删除的本地目录」：本地有目录 + 云端无 + db 有
            // ★ 跳过用户主动删除的目录（已在 recently_deleted 中），避免"救援重建"已删除目录
            let is_deleted_folder = snapshot
                .local
                .get(&ancestor)
                .map(|e| e.is_folder)
                .unwrap_or(false)
                && !snapshot.cloud.contains_key(&ancestor)
                && snapshot.db.contains_key(&ancestor)
                && !recently_deleted.contains_key(&ancestor);
            if is_deleted_folder {
                to_recreate.insert(ancestor);
            }
        }
    }
    if to_recreate.is_empty() {
        return;
    }

    // 按深度升序加入（父先建）；execute_actions_ordered 阶段 1 会再排一次并回填 path_to_id
    let mut folders: Vec<String> = to_recreate.into_iter().collect();
    folders.sort_by_key(|p| p.matches('/').count());
    for rel in folders {
        let Some(entry) = snapshot.local.get(&rel) else {
            continue;
        };
        actions.push(SyncAction {
            action_type: SyncActionType::CreateFolder,
            relative_path: Some(rel.clone()),
            file_id: None,
            parent_file_id: None,
            local_path: Some(entry.absolute_path.to_string_lossy().to_string()),
            cloud_file: None,
            reason: Some("云端已删除但内有内容需救援 → 重建目录到云端".to_string()),
        });
        tracing::info!(rel = %rel, "为救援内容补建云端目录");
    }
}

/// 目录级联删除只做纯规划去重：仅当 planner 已明确产生一个真实云端目录的
/// `DeleteFromCloud` 时，才移除其子孙删除动作。绝不能把“直接文件恰好都删除”扩大为
/// 父目录删除，也绝不能在远端确认前修改成功基线。
pub(super) fn dedupe_directory_deletes(
    actions: &mut Vec<SyncAction>,
    cloud_tree: &HashMap<String, crate::drive::models::DriveFile>,
) {
    let explicit_directory_deletes: Vec<String> = actions
        .iter()
        .filter(|a| a.action_type == SyncActionType::DeleteFromCloud)
        .filter_map(|action| action.relative_path.as_ref())
        .filter(|path| {
            cloud_tree
                .get(path.as_str())
                .is_some_and(|entry| entry.is_folder())
        })
        .cloned()
        .collect();
    if explicit_directory_deletes.is_empty() {
        return;
    }

    let mut removed = 0usize;
    actions.retain(|action| {
        if action.action_type != SyncActionType::DeleteFromCloud {
            return true;
        }
        let Some(path) = action.relative_path.as_deref() else {
            return true;
        };
        let covered = explicit_directory_deletes
            .iter()
            .any(|directory| path != directory && path.starts_with(&format!("{directory}/")));
        if covered {
            removed += 1;
        }
        !covered
    });
    if removed > 0 {
        tracing::info!(removed, "显式目录删除覆盖子孙动作；仅去重，不提前结算");
    }
}

/// §2.13 目录删除保护：若云端目录下有文件被 BackupBeforeCloudDelete（本地修改过
/// 需要备份保存），则移除该目录的 DeleteFromLocal，保留目录作为备份副本的栖身之所。
/// 其余无本地修改的目录正常删除。
pub(super) fn preserve_dirs_with_pending_backups(actions: &mut Vec<SyncAction>) {
    // 收集所有 BackupBeforeCloudDelete 的目标路径（owned，避免 borrow 冲突）
    let backup_paths: HashSet<String> = actions
        .iter()
        .filter(|a| a.action_type == SyncActionType::BackupBeforeCloudDelete)
        .filter_map(|a| a.relative_path.clone())
        .collect();
    if backup_paths.is_empty() {
        return;
    }
    // 找出哪些 DeleteFromLocal 目标是目录，且其下有文件需要备份
    let mut preserved = 0usize;
    actions.retain(|a| {
        if a.action_type != SyncActionType::DeleteFromLocal {
            return true;
        }
        let Some(rel) = &a.relative_path else {
            return true;
        };
        // 检查是否有 BackupBeforeCloudDelete 的文件在此目录下
        let has_backup_child = backup_paths
            .iter()
            .any(|bp| bp.starts_with(&format!("{}/", rel)));
        if has_backup_child {
            tracing::info!(
                dir = %rel,
                "保留本地目录：目录下有文件需 BackupBeforeCloudDelete（备份副本需要栖身目录）"
            );
            preserved += 1;
            return false; // 移除 DeleteFromLocal
        }
        true
    });
    if preserved > 0 {
        tracing::info!(
            preserved,
            "目录删除保护：保留 {} 个有备份子文件的目录",
            preserved
        );
    }
}

/// DeleteFromLocal 祖先去重：若目录自身已在 DeleteFromLocal 列表中，
/// 则其子孙的文件删除动作是多余的（目录 delete 会级联清空）。移除它们，
/// 避免并发执行时报 "No such file or directory"。
pub(super) fn dedupe_local_descendants(actions: &mut Vec<SyncAction>) {
    // 收集所有 DeleteFromLocal 的路径（owned，避免 borrow 冲突）
    let delete_paths: Vec<String> = actions
        .iter()
        .filter(|a| a.action_type == SyncActionType::DeleteFromLocal)
        .filter_map(|a| a.relative_path.clone())
        .collect();
    let ancestor_set: HashSet<&str> = delete_paths.iter().map(|s| s.as_str()).collect();
    let mut skipped = 0usize;
    actions.retain(|a| {
        if a.action_type != SyncActionType::DeleteFromLocal {
            return true;
        }
        let Some(rel) = &a.relative_path else {
            return true;
        };
        let has_ancestor = (0..rel.len())
            .any(|i| rel.as_bytes().get(i) == Some(&b'/') && ancestor_set.contains(&rel[..i]));
        if has_ancestor {
            skipped += 1;
            return false;
        }
        true
    });
    if skipped > 0 {
        tracing::info!(
            skipped,
            "DeleteFromLocal 祖先去重：跳过 {} 个被子目录删除覆盖的文件",
            skipped
        );
    }
}

/// 覆盖依赖私有规划快照与持久任务实体的活动路径隔离合同。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::transfer_state::{TransferOperation, TransferState};

    /// 命中 skipPatterns 的历史云端删除动作必须被移除，避免每轮转成 Skip 后重复出现。
    #[test]
    fn skipped_cloud_delete_action_is_removed() {
        let skip_patterns = vec![".DS_Store".to_string()];
        let skip_matcher = SkipMatcher::new(&skip_patterns);
        let mut actions = vec![
            SyncAction {
                action_type: SyncActionType::DeleteFromCloud,
                relative_path: Some("projects/.DS_Store".to_string()),
                file_id: Some("skipped-file-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: None,
                reason: None,
            },
            SyncAction {
                action_type: SyncActionType::DeleteFromCloud,
                relative_path: Some("projects/keep.txt".to_string()),
                file_id: Some("kept-file-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: None,
                reason: None,
            },
        ];

        filter_skipped_paths(&mut actions, &skip_matcher);

        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].relative_path.as_deref(),
            Some("projects/keep.txt")
        );
    }

    /// 构造只用于活动身份过滤的最小持久任务。
    fn verifying_task(relative_path: &str, file_id: &str) -> TransferTask {
        TransferTask {
            id: 1,
            direction: 0,
            file_id: Some(file_id.to_string()),
            local_path: None,
            name: relative_path.rsplit('/').next().unwrap().to_string(),
            total_size: 4,
            transferred: 4,
            state: i32::from(TransferState::VerifyingRemote),
            error_message: None,
            created_at: 1,
            finished_at: None,
            server_id: None,
            upload_id: None,
            resume_offset: 0,
            session_url: None,
            relative_path: Some(relative_path.to_string()),
            parent_file_id: None,
            operation: Some(i32::from(TransferOperation::Update)),
            source_mtime: Some(1),
            source_size: Some(4),
            expected_cloud_edited_time: Some(1),
            attempt_count: 1,
            verify_attempt_count: 0,
            next_retry_at: None,
            error_kind: None,
            remote_result_file_id: Some(file_id.to_string()),
            state_revision: 1,
        }
    }

    /// 活动任务必须同时阻止同 fileId 改名和旧目录子树移动，但不影响无关删除。
    #[test]
    fn active_transfer_blocks_identity_and_source_subtree_only() {
        let db = HashMap::from([
            (
                "contracts/old.docx".to_string(),
                DbSnapshotEntry {
                    file_id: "document-id".to_string(),
                    local_mtime: Some(1),
                    local_size: Some(4),
                    cloud_edited_time: Some(1),
                    status: 0,
                    is_folder: false,
                },
            ),
            (
                "projects/old-folder".to_string(),
                DbSnapshotEntry {
                    file_id: "folder-id".to_string(),
                    local_mtime: None,
                    local_size: None,
                    cloud_edited_time: Some(1),
                    status: 0,
                    is_folder: true,
                },
            ),
        ]);
        let tasks = vec![
            verifying_task("contracts/old.docx", "document-id"),
            verifying_task("projects/old-folder/child.txt", "child-id"),
        ];
        let mut actions = vec![
            SyncAction {
                action_type: SyncActionType::MoveInCloud,
                relative_path: Some("contracts/new.docx".to_string()),
                file_id: Some("document-id".to_string()),
                parent_file_id: Some("contracts-folder-id".to_string()),
                local_path: None,
                cloud_file: None,
                reason: None,
            },
            SyncAction {
                action_type: SyncActionType::MoveInCloud,
                relative_path: Some("archive/new-folder".to_string()),
                file_id: Some("folder-id".to_string()),
                parent_file_id: Some("archive-folder-id".to_string()),
                local_path: None,
                cloud_file: None,
                reason: None,
            },
            SyncAction {
                action_type: SyncActionType::DeleteFromCloud,
                relative_path: Some("unrelated.txt".to_string()),
                file_id: Some("unrelated-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: None,
                reason: None,
            },
        ];

        filter_active_transfer_actions(&mut actions, &db, &tasks);

        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].relative_path.as_deref(), Some("unrelated.txt"));
    }

    /// 终态失败任务的路径必须跳过后再规划，避免每分钟被同一条失败行挡回。
    #[test]
    fn failed_transfer_paths_are_skipped_before_execution() {
        // 与失败任务同路径、同子树以及无关的三条动作。
        let mut actions = vec![
            SyncAction {
                action_type: SyncActionType::Upload,
                relative_path: Some("contracts/failed-folder".to_string()),
                file_id: None,
                parent_file_id: Some("contracts-folder-id".to_string()),
                local_path: None,
                cloud_file: None,
                reason: None,
            },
            SyncAction {
                action_type: SyncActionType::DeleteFromCloud,
                relative_path: Some("contracts/failed-folder/child.txt".to_string()),
                file_id: Some("child-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: None,
                reason: None,
            },
            SyncAction {
                action_type: SyncActionType::DeleteFromCloud,
                relative_path: Some("unrelated.txt".to_string()),
                file_id: Some("unrelated-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: None,
                reason: None,
            },
        ];
        // 终态失败任务：占用该路径，但不再参与自动执行。
        let mut failed = verifying_task("contracts/failed-folder", "failed-folder-id");
        failed.state = i32::from(TransferState::Failed);
        failed.remote_result_file_id = None;
        let tasks = vec![failed];

        filter_failed_transfer_actions(&mut actions, &tasks);

        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].relative_path.as_deref(), Some("unrelated.txt"));
    }

    /// 失败子项不能挡住父目录删除：用户删除整个目录后，云端目录仍必须能收敛。
    #[test]
    fn failed_child_does_not_block_ancestor_delete() {
        // 父目录删除动作。
        let mut actions = vec![SyncAction {
            action_type: SyncActionType::DeleteFromCloud,
            relative_path: Some("bulk-test".to_string()),
            file_id: Some("bulk-folder-id".to_string()),
            parent_file_id: None,
            local_path: None,
            cloud_file: None,
            reason: None,
        }];
        // 目录内一条终态失败的上传任务（本地源已删除，保留失败历史）。
        let mut failed = verifying_task("bulk-test/child.dat", "child-id");
        failed.state = i32::from(TransferState::Failed);
        failed.remote_result_file_id = None;

        filter_failed_transfer_actions(&mut actions, &[failed]);

        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].relative_path.as_deref(), Some("bulk-test"));
    }

    /// 删除意图子树里的占位/建目录动作必须被抑制：
    /// 否则「删本地文件夹」会被同一轮的「云端→本地占位」镜像撤销（D3）。
    #[test]
    fn rehydration_under_cloud_delete_intent_is_suppressed() {
        // 被删除目录的云端条目。
        let cloud_folder = crate::drive::models::DriveFile {
            id: "bulk-folder-id".to_string(),
            name: "bulk-test".to_string(),
            category: crate::drive::models::FileCategory::Folder,
            size: 0,
            parent_folder: None,
            description: None,
            created_time: None,
            edited_time: None,
            mime_type: None,
            content_hash: None,
            thumbnail_link: None,
        };
        let mut actions = vec![
            // 目录删除意图（可能随后被闸门降级为 Skip）。
            SyncAction {
                action_type: SyncActionType::DeleteFromCloud,
                relative_path: Some("bulk-test".to_string()),
                file_id: Some("bulk-folder-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: None,
                reason: None,
            },
            // 同子树里“云端新文件 → 创建占位”的镜像动作。
            SyncAction {
                action_type: SyncActionType::CreatePlaceholder,
                relative_path: Some("bulk-test/child.dat".to_string()),
                file_id: Some("child-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: Some(crate::drive::models::DriveFile {
                    id: "child-id".to_string(),
                    name: "child.dat".to_string(),
                    category: crate::drive::models::FileCategory::Video,
                    size: 1,
                    parent_folder: None,
                    description: None,
                    created_time: None,
                    edited_time: None,
                    mime_type: None,
                    content_hash: None,
                    thumbnail_link: None,
                }),
                reason: None,
            },
            // 同子树的“云端文件夹 → 本地创建”。
            SyncAction {
                action_type: SyncActionType::CreateFolder,
                relative_path: Some("bulk-test/sub".to_string()),
                file_id: Some("sub-folder-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: Some(cloud_folder),
                reason: None,
            },
            // 兄弟目录不受影响。
            SyncAction {
                action_type: SyncActionType::CreatePlaceholder,
                relative_path: Some("bulk-test-2/keep.dat".to_string()),
                file_id: Some("keep-id".to_string()),
                parent_file_id: None,
                local_path: None,
                cloud_file: Some(crate::drive::models::DriveFile {
                    id: "keep-id".to_string(),
                    name: "keep.dat".to_string(),
                    category: crate::drive::models::FileCategory::Video,
                    size: 1,
                    parent_folder: None,
                    description: None,
                    created_time: None,
                    edited_time: None,
                    mime_type: None,
                    content_hash: None,
                    thumbnail_link: None,
                }),
                reason: None,
            },
        ];

        suppress_rehydration_under_delete_intents(&mut actions, &["bulk-test".to_string()]);

        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].action_type, SyncActionType::DeleteFromCloud);
        assert_eq!(
            actions[1].relative_path.as_deref(),
            Some("bulk-test-2/keep.dat")
        );
    }
}
