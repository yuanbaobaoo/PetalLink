//! 同步记录收敛。

use std::collections::HashMap;

use crate::data::repository;
use crate::drive::models::DriveFile;
use crate::error::{AppError, AppResult};
use crate::mount::manager::LocalFileEntry;
use crate::sync::planner::DbSnapshotEntry;
use crate::sync::transfer_state::TransferState;

use super::action_filters::is_blocked_path_identity;
use super::coordination::CycleRequest;
use super::{FailedRecordReconciliation, SyncEngine};
use crate::sync::path_recovery::BlockedPathChange;

/// 同路径重复基线分组（路径 → 该路径全部基线行）。
type DuplicateBaselines = HashMap<String, Vec<repository::SyncItem>>;

/// 从同路径重复基线中选择保留行：云端权威 fileId 命中优先；否则取最近成功结算的
/// 非墓碑行；全为墓碑行时取最近结算的一行。
fn select_baseline_to_keep<'a>(
    group: &'a [repository::SyncItem],
    authority_file_id: Option<&str>,
) -> &'a repository::SyncItem {
    if let Some(authority) = authority_file_id {
        if let Some(matched) = group.iter().find(|record| record.file_id == authority) {
            return matched;
        }
    }
    group
        .iter()
        .filter(|record| record.status != repository::sync_status::DELETED)
        .max_by_key(|record| record.last_sync_time.unwrap_or(0))
        .or_else(|| {
            group
                .iter()
                .max_by_key(|record| record.last_sync_time.unwrap_or(0))
        })
        .expect("重复基线分组非空")
}

impl SyncEngine {
    /// 用可信云树和本地身份补齐缺失的数据库基线。
    /// 仅在路径、类型与 fileId 可证明一致时创建或迁移记录。
    pub(super) fn reconcile_db_records(
        &self,
        local: &HashMap<String, LocalFileEntry>,
        db: &HashMap<String, DbSnapshotEntry>,
        blocked_changes: &[BlockedPathChange],
    ) -> AppResult<()> {
        let conn = self.db.lock();
        let durable_records = repository::load_all(&conn)?;
        let cloud_guard = self.cloud.lock();
        let ct = &cloud_guard.tree;
        let mount_dir =
            crate::core::paths::expand_tilde(&self.mount_dir.lock().clone().unwrap_or_default());
        for (rel, entry) in local {
            if is_blocked_path_identity(Some(rel), None, blocked_changes) {
                continue;
            }
            if let Some(db_entry) = db.get(rel) {
                if entry.is_folder && db_entry.is_folder {
                    if let Some(cloud_folder) = ct.get(rel) {
                        if !cloud_folder.is_folder() || cloud_folder.id != db_entry.file_id {
                            return Err(AppError::generic(format!(
                                "目录 {rel} 的数据库与云端稳定身份不一致，拒绝继续规划"
                            )));
                        }
                    }
                    let mount = self.mount.as_ref().ok_or_else(|| {
                        AppError::generic("同步挂载未初始化，无法核验目录稳定身份")
                    })?;
                    mount
                        .ensure_folder_with_file_id(rel, &db_entry.file_id)
                        .map_err(|error| {
                            AppError::generic(format!(
                                "目录 {rel} 的本地稳定身份不一致，拒绝继续规划：{error}"
                            ))
                        })?;
                }
                // 若 DB 记录标记为 DELETED 但用户重新粘贴了文件 → 复活为正常状态
                if db_entry.status == repository::sync_status::DELETED {
                    let status = if entry.is_placeholder {
                        repository::sync_status::CLOUD_ONLY
                    } else {
                        repository::sync_status::SYNCED
                    };
                    conn.execute(
                        "UPDATE sync_items SET status=?1 WHERE local_path=?2",
                        rusqlite::params![status, rel],
                    )
                    .map_err(|error| AppError::generic(format!("复活删除墓碑失败：{error}")))?;
                    tracing::info!(rel = %rel, "DELETED 墓碑已复活");
                }
                continue;
            }

            // 可信云树中同路径、同类型且本地 xattr 可绑定为同一 fileId 的目录，可以
            // 恢复创建成功但数据库尚未写入的崩溃窗口。不同 xattr 必须 fail closed，
            // 不能把恰好同名的另一目录覆盖成当前云端身份。
            if entry.is_folder {
                if let Some(cloud_folder) = ct.get(rel).filter(|file| file.is_folder()) {
                    let mount = self.mount.as_ref().ok_or_else(|| {
                        AppError::generic("同步挂载未初始化，无法核验目录稳定身份")
                    })?;
                    mount
                        .ensure_folder_with_file_id(rel, &cloud_folder.id)
                        .map_err(|error| {
                            AppError::generic(format!(
                                "目录 {rel} 无法绑定可信云端身份，拒绝恢复基线：{error}"
                            ))
                        })?;
                    let metadata =
                        std::fs::symlink_metadata(&entry.absolute_path).map_err(|error| {
                            AppError::generic(format!("读取待恢复目录基线失败：{error}"))
                        })?;
                    repository::upsert(
                        &conn,
                        &repository::SyncItem {
                            file_id: cloud_folder.id.clone(),
                            local_path: rel.clone(),
                            parent_folder_id: cloud_folder
                                .parent_folder
                                .as_ref()
                                .and_then(|parents| parents.first().cloned()),
                            name: cloud_folder.name.clone(),
                            is_folder: true,
                            size: cloud_folder.size,
                            local_size: Some(metadata.len() as i64),
                            sha256: None,
                            local_mtime: Some(entry.mtime),
                            cloud_edited_time: cloud_folder
                                .edited_time
                                .map(|time| time.timestamp_millis()),
                            last_sync_time: Some(chrono::Utc::now().timestamp_millis()),
                            status: repository::sync_status::SYNCED,
                            error_message: None,
                        },
                    )?;
                    continue;
                }
            }
            let status = if entry.is_placeholder {
                repository::sync_status::CLOUD_ONLY
            } else {
                repository::sync_status::SYNCED
            };
            // 尝试从 xattr 获取 fileId（占位符有 xattr）
            let file_id = std::fs::metadata(&entry.absolute_path)
                .ok()
                .and_then(|_| {
                    use crate::mount::manager::XATTR_FILE_ID;
                    crate::platform::xattr::get(&entry.absolute_path, XATTR_FILE_ID)
                        .ok()
                        .flatten()
                        .and_then(|b| String::from_utf8(b).ok())
                })
                .unwrap_or_default();
            if file_id.is_empty() {
                continue; // 无 fileId 无法 upsert（本地新增文件由 planner Upload 处理）
            }
            if is_blocked_path_identity(Some(rel), Some(&file_id), blocked_changes) {
                continue;
            }
            // 仅当 xattr fileId 与可信云树同路径记录一致时创建基线；复制文件交由正常上传规划。
            let Some(cloud_file) = ct.get(rel) else {
                tracing::debug!(
                    rel = %rel,
                    xattr_fid = %file_id,
                    "reconcile 跳过：可信 cloud_tree 同路径不存在，禁止制造已同步 baseline"
                );
                continue;
            };
            if cloud_file.id != file_id {
                tracing::debug!(
                    rel = %rel,
                    xattr_fid = %file_id,
                    cloud_fid = %cloud_file.id,
                    "reconcile 跳过：xattr fileId 与 cloud_tree 不一致（可能为复制文件），由 planner 正常处理"
                );
                continue;
            }

            // 恢复已确认远端移动的基线时，只有旧本地路径确实消失才迁移键，
            // 并保留旧内容版本，不把目标当前 mtime 和 size 误记为已同步。
            if let Some(previous) = durable_records
                .iter()
                .find(|record| record.file_id == file_id && record.local_path != rel.as_str())
            {
                let previous_path = std::path::PathBuf::from(&mount_dir).join(&previous.local_path);
                match std::fs::symlink_metadata(&previous_path) {
                    Ok(_) => {
                        tracing::warn!(
                            old = %previous.local_path,
                            new = %rel,
                            file_id,
                            "同一 fileId 的旧本地路径仍存在，按复制/歧义处理，拒绝迁移成功基线"
                        );
                        continue;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(
                            old = %previous.local_path,
                            new = %rel,
                            file_id,
                            %error,
                            "无法证明旧本地路径已消失，拒绝迁移成功基线"
                        );
                        continue;
                    }
                }

                let migration = (|| -> AppResult<()> {
                    let transaction = conn.unchecked_transaction().map_err(|error| {
                        AppError::generic(format!("开始恢复云端移动基线事务失败：{error}"))
                    })?;
                    transaction
                        .execute(
                            "DELETE FROM sync_items WHERE file_id=?1 AND local_path<>?2",
                            rusqlite::params![file_id, rel],
                        )
                        .map_err(|error| {
                            AppError::generic(format!("清理移动前旧路径基线失败：{error}"))
                        })?;
                    repository::upsert(
                        &transaction,
                        &repository::SyncItem {
                            file_id: file_id.clone(),
                            local_path: rel.clone(),
                            parent_folder_id: cloud_file
                                .parent_folder
                                .as_ref()
                                .and_then(|parents| parents.first().cloned()),
                            name: cloud_file.name.clone(),
                            is_folder: previous.is_folder,
                            size: cloud_file.size,
                            local_size: previous.local_size,
                            sha256: previous.sha256.clone(),
                            local_mtime: previous.local_mtime,
                            cloud_edited_time: cloud_file
                                .edited_time
                                .map(|time| time.timestamp_millis()),
                            last_sync_time: previous.last_sync_time,
                            status: previous.status,
                            error_message: previous.error_message.clone(),
                        },
                    )?;
                    transaction.commit().map_err(|error| {
                        AppError::generic(format!("提交恢复云端移动基线失败：{error}"))
                    })?;
                    Ok(())
                })();
                match migration {
                    Ok(()) => {
                        tracing::info!(
                            old = %previous.local_path,
                            new = %rel,
                            file_id,
                            "已恢复响应丢失/进程中断后的云端移动基线"
                        );
                        self.cycle.request(CycleRequest::LOCAL_RESCAN);
                    }
                    Err(error) => {
                        tracing::warn!(old = %previous.local_path, new = %rel, file_id, %error, "恢复云端移动基线失败");
                    }
                }
                continue;
            }
            repository::upsert(
                &conn,
                &repository::SyncItem {
                    file_id,
                    local_path: rel.clone(),
                    parent_folder_id: None,
                    name: entry
                        .relative_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry.relative_path)
                        .to_string(),
                    is_folder: entry.is_folder,
                    size: 0,
                    local_size: if entry.is_placeholder {
                        None
                    } else {
                        Some(entry.size as i64)
                    },
                    sha256: None,
                    local_mtime: Some(entry.mtime),
                    cloud_edited_time: None,
                    last_sync_time: Some(chrono::Utc::now().timestamp_millis()),
                    status,
                    error_message: None,
                },
            )?;
        }
        drop(conn);
        Ok(())
    }

    /// 复核失败记录，并在事务中清理两端均缺失的残余基线。
    pub(super) fn reconcile_failed_and_purge_stale_records(
        &self,
        local: &HashMap<String, LocalFileEntry>,
        cloud: &HashMap<String, DriveFile>,
        blocked_changes: &[BlockedPathChange],
    ) -> AppResult<FailedRecordReconciliation> {
        // 失败修复与残余清理必须同事务提交，避免只完成其中一半。
        let conn = self.db.lock();
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| AppError::generic(format!("开始失败状态复核事务失败：{error}")))?;
        let items = repository::load_all(&transaction)?;
        let mut reconciliation = FailedRecordReconciliation::default();

        // 仅复核未被当前变更阻塞的失败记录。
        for item in items
            .iter()
            .filter(|item| item.status == repository::sync_status::FAILED)
            .filter(|item| {
                !is_blocked_path_identity(
                    Some(&item.local_path),
                    Some(&item.file_id),
                    blocked_changes,
                )
            })
        {
            // 两端同时存在才具备自动恢复为已同步的充分条件。
            let (local_entry, cloud_file) =
                match (local.get(&item.local_path), cloud.get(&item.local_path)) {
                    (None, None) => continue,
                    (Some(local_entry), Some(cloud_file)) => (local_entry, cloud_file),
                    _ => {
                        reconciliation.missing_side += 1;
                        if item.file_id.starts_with(repository::PENDING_FILE_ID_PREFIX) {
                            reconciliation.pending_id += 1;
                        }
                        continue;
                    }
                };
            if item.file_id.starts_with(repository::PENDING_FILE_ID_PREFIX) {
                reconciliation.pending_id += 1;
                continue;
            }
            if item.file_id != cloud_file.id {
                reconciliation.id_mismatch += 1;
                continue;
            }
            if local_entry.is_folder != cloud_file.is_folder() {
                reconciliation.type_conflict += 1;
                continue;
            }
            // 目录没有内容哈希，身份与类型一致即可恢复基线。
            if local_entry.is_folder && cloud_file.is_folder() {
                let updated = transaction
                    .execute(
                        "UPDATE sync_items SET
                            parent_folder_id=?1, name=?2, is_folder=1, size=?3,
                            local_size=?4, sha256=NULL, local_mtime=?5, cloud_edited_time=?6,
                            last_sync_time=?7, status=?8, error_message=NULL
                         WHERE file_id=?9 AND local_path=?10 AND status=?11
                           AND NOT EXISTS (
                               SELECT 1 FROM transfer_queue
                               WHERE relative_path=?10 AND state NOT IN (?12, ?13)
                           )",
                        rusqlite::params![
                            cloud_file
                                .parent_folder
                                .as_ref()
                                .and_then(|parents| parents.first()),
                            cloud_file.name,
                            cloud_file.size,
                            local_entry.size as i64,
                            local_entry.mtime,
                            cloud_file.edited_time.map(|time| time.timestamp_millis()),
                            chrono::Utc::now().timestamp_millis(),
                            repository::sync_status::SYNCED,
                            item.file_id,
                            item.local_path,
                            repository::sync_status::FAILED,
                            i32::from(TransferState::Completed),
                            i32::from(TransferState::Canceled),
                        ],
                    )
                    .map_err(|error| AppError::generic(format!("恢复目录失败状态失败：{error}")))?;
                reconciliation.healed += updated;
                if updated == 0 {
                    reconciliation.transfer_blocked += 1;
                }
                continue;
            }

            let cloud_edited_time = cloud_file.edited_time.map(|time| time.timestamp_millis());
            if item.is_folder {
                reconciliation.type_conflict += 1;
                continue;
            }
            // 文件必须同时匹配本地与云端快照，不能仅凭 fileId 清错。
            let file_converged = !local_entry.is_placeholder
                && item.local_size == Some(local_entry.size as i64)
                && item.local_mtime == Some(local_entry.mtime)
                && item.size == cloud_file.size
                && item.cloud_edited_time.is_some()
                && item.cloud_edited_time == cloud_edited_time;
            if file_converged {
                let updated = transaction
                    .execute(
                        "UPDATE sync_items SET status=?1, error_message=NULL
                         WHERE file_id=?2 AND local_path=?3 AND status=?4
                           AND NOT EXISTS (
                               SELECT 1 FROM transfer_queue
                               WHERE relative_path=?3 AND state NOT IN (?5, ?6)
                           )",
                        rusqlite::params![
                            repository::sync_status::SYNCED,
                            item.file_id,
                            item.local_path,
                            repository::sync_status::FAILED,
                            i32::from(TransferState::Completed),
                            i32::from(TransferState::Canceled),
                        ],
                    )
                    .map_err(|error| AppError::generic(format!("恢复文件失败状态失败：{error}")))?;
                reconciliation.healed += updated;
                if updated == 0 {
                    reconciliation.transfer_blocked += 1;
                }
            } else {
                reconciliation.baseline_changed += 1;
            }
        }

        // 两端均已消失的基线可清理，但活跃传输仍拥有该路径时必须保留。
        for item in items
            .iter()
            .filter(|item| {
                !is_blocked_path_identity(
                    Some(&item.local_path),
                    Some(&item.file_id),
                    blocked_changes,
                )
            })
            .filter(|item| {
                !local.contains_key(&item.local_path) && !cloud.contains_key(&item.local_path)
            })
        {
            let deleted = transaction
                .execute(
                    "DELETE FROM sync_items
                     WHERE local_path=?1
                       AND NOT EXISTS (
                           SELECT 1 FROM transfer_queue
                           WHERE relative_path=?1 AND state NOT IN (?2, ?3)
                       )",
                    rusqlite::params![
                        item.local_path,
                        i32::from(TransferState::Completed),
                        i32::from(TransferState::Canceled),
                    ],
                )
                .map_err(|error| AppError::generic(format!("清理残余基线失败：{error}")))?;
            reconciliation.purged += deleted;
            if deleted == 0 {
                reconciliation.transfer_blocked += 1;
                reconciliation.stale_transfer_blocked += 1;
            }
        }
        // 在提交前统计最终失败数，保证日志与事务结果属于同一快照。
        reconciliation.remaining_failed = transaction
            .query_row(
                "SELECT COUNT(*) FROM sync_items WHERE status=?1",
                rusqlite::params![repository::sync_status::FAILED],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| AppError::generic(format!("统计剩余失败状态失败：{error}")))?
            as usize;
        transaction
            .commit()
            .map_err(|error| AppError::generic(format!("提交失败状态复核事务失败：{error}")))?;
        tracing::debug!(
            healed = reconciliation.healed,
            purged = reconciliation.purged,
            remaining_failed = reconciliation.remaining_failed,
            pending_id = reconciliation.pending_id,
            missing_side = reconciliation.missing_side,
            id_mismatch = reconciliation.id_mismatch,
            type_conflict = reconciliation.type_conflict,
            baseline_changed = reconciliation.baseline_changed,
            transfer_blocked = reconciliation.transfer_blocked,
            stale_transfer_blocked = reconciliation.stale_transfer_blocked,
            "失败状态复核完成"
        );
        Ok(reconciliation)
    }

    /// 扫描挂载目录并按相对路径构建本地快照。
    pub(super) async fn scan_local(&self) -> AppResult<HashMap<String, LocalFileEntry>> {
        match &self.mount {
            Some(m) => Ok(m
                .scan_local(self.skip_matcher.clone())
                .await?
                .into_iter()
                .map(|e| (e.relative_path.clone(), e))
                .collect()),
            None => Err(AppError::generic("同步挂载尚未初始化，拒绝按空本地树规划")),
        }
    }

    /// 收敛已实际解决的冲突基线：冲突处理成功结算后状态停在 CONFLICT；若云端
    /// 权威身份与编辑时间均未再变、本地文件与基线快照一致且无未终态传输，
    /// 说明冲突两端内容已对齐，恢复 synced，避免冲突提示在解决后永久残留。
    pub(super) fn reconcile_resolved_conflicts(
        &self,
        local: &HashMap<String, LocalFileEntry>,
        db: &HashMap<String, DbSnapshotEntry>,
        cloud: &HashMap<String, DriveFile>,
    ) -> AppResult<usize> {
        let candidates: Vec<(String, String)> = db
            .iter()
            .filter(|(_, entry)| entry.status == repository::sync_status::CONFLICT)
            .filter_map(|(rel, entry)| {
                self.check_path_allowed(rel).ok()?;
                let cloud_file = cloud.get(rel)?;
                // 云端权威身份与基线一致，且云端版本自冲突结算后未再变化。
                if cloud_file.id != entry.file_id
                    || cloud_file.edited_time.map(|time| time.timestamp_millis())
                        != entry.cloud_edited_time
                {
                    return None;
                }
                // 本地文件存在且与基线快照一致（冲突处理后无新修改）。
                let local_file = local.get(rel)?;
                if local_file.is_placeholder || local_file.is_folder != entry.is_folder {
                    return None;
                }
                if Some(local_file.mtime) != entry.local_mtime
                    || Some(local_file.size as i64) != entry.local_size
                {
                    return None;
                }
                Some((rel.clone(), entry.file_id.clone()))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(0);
        }
        let conn = self.db.lock();
        // 有未终态传输的路径不收敛，等传输结算后下一周期再判。
        let active_paths: std::collections::HashSet<String> =
            repository::list_all_transfers(&conn)?
                .into_iter()
                .filter(|task| {
                    task.state_kind()
                        .map(|state| !state.is_terminal())
                        .unwrap_or(true)
                })
                .filter_map(|task| task.relative_path)
                .collect();
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| AppError::generic(format!("开始冲突收敛事务失败：{error}")))?;
        let mut resolved = 0;
        for (rel, file_id) in &candidates {
            if active_paths.contains(rel) {
                continue;
            }
            // 事务内复核仍是 CONFLICT 再收敛，防止与并发结算竞争。
            let updated = transaction
                .execute(
                    "UPDATE sync_items SET status=?1, error_message=NULL
                     WHERE file_id=?2 AND local_path=?3 AND status=?4",
                    rusqlite::params![
                        repository::sync_status::SYNCED,
                        file_id,
                        rel,
                        repository::sync_status::CONFLICT
                    ],
                )
                .map_err(|error| {
                    AppError::generic(format!("冲突收敛更新失败（{rel}）：{error}"))
                })?;
            if updated > 0 {
                resolved += updated;
                tracing::info!(rel = %rel, file_id = %file_id, "冲突已解决：基线状态收敛为已同步");
            }
        }
        transaction
            .commit()
            .map_err(|error| AppError::generic(format!("提交冲突收敛事务失败：{error}")))?;
        Ok(resolved)
    }

    /// 加载并校验按本地路径唯一的数据库基线快照。
    ///
    /// 同路径出现多行基线（如服务器对覆盖上传换发新 fileId 后旧行残留）会锁死全部
    /// 规划，因此在加载时自愈收敛而不是拒绝启动；收敛失败才维持 fail-fast。
    pub(super) fn load_db_snapshot(&self) -> AppResult<HashMap<String, DbSnapshotEntry>> {
        let (snapshot, duplicates) = {
            let conn = self.db.lock();
            let records = repository::load_all(&conn)?;
            Self::build_path_unique_snapshot(records)?
        };
        if duplicates.is_empty() {
            return Ok(snapshot);
        }
        self.heal_duplicate_path_baselines(&duplicates)?;
        let conn = self.db.lock();
        let (snapshot, remaining) = Self::build_path_unique_snapshot(repository::load_all(&conn)?)?;
        if let Some(relative_path) = remaining.keys().next() {
            return Err(AppError::generic(format!(
                "同步基线自愈后仍存在重复本地路径，拒绝继续规划：{relative_path}"
            )));
        }
        Ok(snapshot)
    }

    /// 构建路径唯一的快照；返回快照与按路径分组的重复基线（组内 ≥2 行）。
    fn build_path_unique_snapshot(
        records: Vec<repository::SyncItem>,
    ) -> AppResult<(HashMap<String, DbSnapshotEntry>, DuplicateBaselines)> {
        let mut by_path: HashMap<String, Vec<repository::SyncItem>> = HashMap::new();
        for record in records {
            by_path
                .entry(record.local_path.clone())
                .or_default()
                .push(record);
        }
        let mut snapshot = HashMap::new();
        let mut duplicates = HashMap::new();
        for (relative_path, mut group) in by_path {
            if group.len() > 1 {
                // 全表扫描行序不稳定，按 fileId 排序保证裁决与日志输出确定。
                group.sort_by(|a, b| a.file_id.cmp(&b.file_id));
                duplicates.insert(relative_path, group);
                continue;
            }
            let record = group.into_iter().next().expect("分组非空");
            let entry = DbSnapshotEntry {
                file_id: record.file_id,
                local_mtime: record.local_mtime,
                local_size: record.local_size,
                cloud_edited_time: record.cloud_edited_time,
                status: record.status,
                is_folder: record.is_folder,
            };
            snapshot.insert(relative_path, entry);
        }
        Ok((snapshot, duplicates))
    }

    /// 收敛同路径重复基线：可信云树命中该路径身份的行保留；否则保留最近成功结算
    /// 的非墓碑行；全为墓碑行时保留最近结算的墓碑行。其余行（含被新身份取代的
    /// 墓碑行）在同一事务内删除。孤行墓碑不经过此处，防重建语义不受影响。
    fn heal_duplicate_path_baselines(&self, duplicates: &DuplicateBaselines) -> AppResult<()> {
        let conn = self.db.lock();
        let authority_ids: HashMap<String, Option<String>> = {
            let cloud = self.cloud.lock();
            let trusted = cloud.trusted;
            duplicates
                .keys()
                .map(|path| {
                    let authority = trusted
                        .then(|| cloud.tree.get(path).map(|file| file.id.clone()))
                        .flatten();
                    (path.clone(), authority)
                })
                .collect()
        };
        let transaction = conn
            .unchecked_transaction()
            .map_err(|error| AppError::generic(format!("开始基线自愈事务失败：{error}")))?;
        for (relative_path, group) in duplicates {
            if self.check_path_allowed(relative_path).is_err() {
                continue;
            }
            let authority = authority_ids.get(relative_path).cloned().flatten();
            let keep = select_baseline_to_keep(group, authority.as_deref());
            let removed: Vec<&str> = group
                .iter()
                .filter(|record| record.file_id != keep.file_id)
                .map(|record| record.file_id.as_str())
                .collect();
            for file_id in &removed {
                transaction
                    .execute(
                        "DELETE FROM sync_items WHERE file_id=?1 AND local_path=?2",
                        rusqlite::params![file_id, relative_path],
                    )
                    .map_err(|error| {
                        AppError::generic(format!(
                            "基线自愈清理旧身份行失败（{relative_path}）：{error}"
                        ))
                    })?;
            }
            tracing::warn!(
                rel = %relative_path,
                kept = %keep.file_id,
                removed = ?removed,
                authority = authority.as_deref().unwrap_or("<latest>"),
                "基线自愈：同路径重复基线已收敛"
            );
        }
        transaction
            .commit()
            .map_err(|error| AppError::generic(format!("提交基线自愈事务失败：{error}")))
    }
}

/// 保护本地与云端删除。
mod deletion;
/// 通过稳定身份识别移动。
mod renames;
/// 验证 reconciliation 模块的私有合同。
#[cfg(test)]
mod tests;
