//! 空间释放、占位清理和删除保护。

use super::*;
use crate::sync::state::FreeUpCheckResult;
use std::sync::atomic::Ordering;

impl SyncEngine {
    /// 确认云端副本、本地文件与成功基线一致后允许释放空间。
    pub fn can_safely_free_up(&self, rel_path: &str, file_id: &str) -> FreeUpCheckResult {
        if self.check_path_allowed(rel_path).is_err() || !self.cloud_tree_is_trusted() {
            return FreeUpCheckResult::NotSynced;
        }
        let cloud = self.cloud.lock();
        if cloud.tree.get(rel_path).map(|file| file.id.as_str()) != Some(file_id) {
            return FreeUpCheckResult::NotInCloud;
        }
        drop(cloud);
        let conn = self.db.lock();
        if repository::list_all_transfers(&conn).is_ok_and(|tasks| {
            tasks.into_iter().any(|task| {
                task.relative_path.as_deref() == Some(rel_path)
                    // 删除类判定用保守的非终态口径；状态损坏按活动处理（fail-closed）。
                    && task
                        .state_kind()
                        .map(|state| !state.is_terminal())
                        .unwrap_or(true)
            })
        }) {
            return FreeUpCheckResult::NotSynced;
        }
        if let Ok(Some(record)) = repository::find_by_file_id(&conn, file_id) {
            if record.local_path != rel_path || record.status != repository::sync_status::SYNCED {
                return FreeUpCheckResult::NotSynced;
            }
            let Some(mount) = &self.mount else {
                return FreeUpCheckResult::NotSynced;
            };
            let path = mount.mount_dir().join(&record.local_path);
            // 本地文件必须存在且与数据库基线一致；缺失文件或占位符均不可释放。
            let Ok(meta) = std::fs::metadata(path) else {
                return FreeUpCheckResult::NotSynced;
            };
            let mtime = crate::core::fs_meta::metadata_mtime_ms(&meta);
            if record.local_mtime != mtime || record.local_size != Some(meta.len() as i64) {
                FreeUpCheckResult::NotSynced
            } else {
                FreeUpCheckResult::Safe
            }
        } else {
            FreeUpCheckResult::NotSynced
        }
    }

    /// 清理「本地已失效的占位文件」。
    ///
    /// 只在以下条件同时成立时删除本地文件，避免把用户刚恢复的内容二次删掉：
    /// 1. 本地仍是 0 字节占位符（xattr 标记未变）；
    /// 2. 云端确实没有该路径（以当前可信云树为准）；
    /// 3. 调用方传入了该相对路径（必须来自 UI 上用户看到的那一条）。
    ///
    /// 返回实际清理数量。
    pub(in crate::sync::engine) fn cleanup_invalid_placeholder_inner(
        &self,
        relative_path: &str,
    ) -> AppResult<bool> {
        crate::core::paths::validate_relative_path(relative_path, false)?;
        self.check_path_allowed(relative_path)?;
        let mount_dir = self
            .mount_dir
            .lock()
            .clone()
            .ok_or_else(|| AppError::generic("同步挂载目录未就绪"))?;
        let mount_dir = std::path::PathBuf::from(crate::core::paths::expand_tilde(&mount_dir));
        // 云端仍存在 → 占位符有效，拒绝清理。
        if self.cloud.lock().tree.contains_key(relative_path) {
            return Err(AppError::generic("该文件的云端副本仍然存在，无需清理"));
        }
        let abs = mount_dir.join(relative_path);
        let metadata = std::fs::symlink_metadata(&abs)
            .map_err(|error| AppError::generic(format!("读取占位文件失败：{error}")))?;
        // 只允许删除 0 字节且带 placeholder 标记的文件：真实内容绝不在这里被删。
        if !metadata.is_file()
            || metadata.len() != 0
            || !crate::mount::manager::is_placeholder_file(&abs)
        {
            return Err(AppError::generic("该路径已不是失效占位文件，拒绝删除"));
        }
        std::fs::remove_file(&abs)
            .map_err(|error| AppError::generic(format!("清理占位文件失败：{error}")))?;
        tracing::info!(rel = relative_path, "已清理失效占位文件");
        Ok(true)
    }

    /// 云端删除前的四道闸门，返回被拦下的条目数。
    ///
    /// 失效方向是**最危险**的那一侧：一旦本地树被误判成「文件都没了」
    /// （挂载卷被卸载、目录被清空/替换、权限变化），planner 会为整库文件生成
    /// `DeleteFromCloud`，用户云端数据就被真正删除。因此这里宁可拒绝：
    ///
    /// 1. 空扫描闸门：本地扫描为空而基线非空 → 整体拒绝（典型未挂载/空目录）；
    /// 2. 批量闸门：单轮要删的云端条目超过阈值且用户未确认 → 整体拒绝；
    /// 3. 逐条复核：删除前重新 stat 本地路径，存在（含占位符）或无法证明缺失 → 拒绝；
    /// 4. 执行侧还有一次同样语义的复核（`do_delete_from_cloud`）。
    pub(in crate::sync::engine) fn guard_cloud_deletes(
        &self,
        actions: &mut [crate::sync::state::SyncAction],
        local_len: usize,
        db_len: usize,
        cloud: &std::collections::HashMap<String, crate::drive::models::DriveFile>,
    ) -> usize {
        // 本批涉及的云端删除动作下标。
        let delete_indexes: Vec<usize> = actions
            .iter()
            .enumerate()
            .filter(|(_, a)| a.action_type == crate::sync::state::SyncActionType::DeleteFromCloud)
            .map(|(index, _)| index)
            .collect();
        if delete_indexes.is_empty() {
            // 本轮没有任何云端删除提议：清空宽限期记录（文件已恢复或删除已执行）。
            self.pending_cloud_deletes.lock().clear();
            return 0;
        }
        // 没有挂载目录就无法做任何本地核验：一律拒绝，绝不盲删云端。
        if self.mount_dir.lock().is_none() {
            tracing::error!(
                deletes = delete_indexes.len(),
                "同步挂载目录缺失，拒绝全部云端删除"
            );
            for index in &delete_indexes {
                downgrade_to_skip(
                    &mut actions[*index],
                    "同步挂载目录未就绪，无法核验本地状态，已拒绝云端删除",
                );
            }
            return delete_indexes.len();
        }
        // 这批删除会波及的云端条目数（目录按子树展开）。
        let affected = affected_cloud_entries(actions, &delete_indexes, cloud);
        // 用户确认是一次性令牌：只有真正放行本批时才消费。
        let approved = self.mass_delete_approved.swap(false, Ordering::AcqRel);
        match cloud_delete_gate(local_len, db_len, affected, approved) {
            CloudDeleteGate::Allow => {}
            CloudDeleteGate::BlockEmptyScan => {
                tracing::error!(
                    local_len,
                    db_len,
                    affected,
                    "本地扫描为空但同步基线非空，拒绝全部云端删除（疑似挂载目录未挂载或被清空）"
                );
                for index in &delete_indexes {
                    downgrade_to_skip(
                        &mut actions[*index],
                        "本地扫描为空，拒绝批量删除云端（疑似挂载目录异常）",
                    );
                }
                return affected;
            }
            CloudDeleteGate::BlockMassDelete { threshold } => {
                tracing::error!(
                    affected,
                    threshold,
                    local_len,
                    db_len,
                    "单轮云端删除超过安全阈值且未获确认，已全部拦下"
                );
                for index in &delete_indexes {
                    downgrade_to_skip(
                        &mut actions[*index],
                        "批量删除超出安全阈值，需用户确认后才会执行",
                    );
                }
                return affected;
            }
        }
        // 宽限期：给用户留出撤销误删的窗口（本地删了又马上恢复）。
        // 只有同一路径「连续」缺席超过阈值才真正删除；文件一旦回来，记录被清掉。
        if self.defer_undeleted_paths(actions, &delete_indexes, approved) {
            // 本批全部处于宽限期：不做逐条复核，也不计入「被阻止」。
            return 0;
        }
        self.validate_delete_from_cloud(actions);
        0
    }

    /// 对首次观察到缺席的路径延迟删除，返回是否仍有路径处于宽限期。
    ///
    /// 已获用户确认（`approved`）时跳过宽限：用户已经明确表态。
    fn defer_undeleted_paths(
        &self,
        actions: &mut [crate::sync::state::SyncAction],
        delete_indexes: &[usize],
        approved: bool,
    ) -> bool {
        // 本批提出的路径集合，用于清理已经恢复/已删除的旧记录。
        let proposed: std::collections::HashSet<String> = delete_indexes
            .iter()
            .filter_map(|index| actions[*index].relative_path.clone())
            .collect();
        // 当前时间（毫秒），同时驱动宽限期判断与过期记录清理。
        let now = chrono::Utc::now().timestamp_millis();
        let mut pending = self.pending_cloud_deletes.lock();
        // 只保留本批仍在提的路径，文件恢复后记录自动消失。
        pending.retain(|path, _| proposed.contains(path));
        if approved {
            pending.clear();
            return false;
        }
        let mut deferred = 0usize;
        for index in delete_indexes {
            let Some(path) = actions[*index].relative_path.clone() else {
                continue;
            };
            match pending.get(&path).copied() {
                Some(first_seen) if now.saturating_sub(first_seen) >= CLOUD_DELETE_GRACE_MS => {
                    // 已连续缺席超过宽限期，允许进入逐条复核。
                }
                Some(first_seen) => {
                    deferred += 1;
                    tracing::info!(
                        rel = %path,
                        absent_ms = now.saturating_sub(first_seen),
                        grace_ms = CLOUD_DELETE_GRACE_MS,
                        "本地删除处于宽限期，暂不删除云端"
                    );
                    downgrade_to_skip(
                        &mut actions[*index],
                        "本地删除处于宽限期，暂时保留云端文件（可撤销误删）",
                    );
                }
                None => {
                    // 首次观察到缺席：先记账，本轮绝不删除。
                    pending.insert(path.clone(), now);
                    deferred += 1;
                    tracing::info!(rel = %path, "首次观察到本地删除，进入宽限期等待确认");
                    downgrade_to_skip(
                        &mut actions[*index],
                        "首次检测到本地删除，等待宽限期结束后再同步删除云端",
                    );
                }
            }
        }
        deferred > 0
    }

    /// 云端删除前逐条复核本地路径，存在内容或无法证明缺失时改为 Skip。
    ///
    /// 占位符同样视为「本地仍存在」：占位符代表该条目的内容本来就在云端，
    /// 用户并没有在本地删除它，因此不能据此删掉云端唯一副本。
    pub(in crate::sync::engine) fn validate_delete_from_cloud(
        &self,
        actions: &mut [crate::sync::state::SyncAction],
    ) {
        let mount_dir = match self.mount_dir.lock().clone() {
            Some(d) => std::path::PathBuf::from(crate::core::paths::expand_tilde(&d)),
            None => return,
        };
        for a in actions.iter_mut() {
            if a.action_type != crate::sync::state::SyncActionType::DeleteFromCloud {
                continue;
            }
            let Some(rel) = &a.relative_path else {
                continue;
            };
            let abs = mount_dir.join(rel);
            match std::fs::symlink_metadata(&abs) {
                Ok(meta) => {
                    let size = meta.len();
                    // 占位符（0 字节 + xattr state=placeholder）也计入「本地存在」：
                    // 它的内容本来就只在云端，删掉云端就等于删掉唯一副本。
                    let placeholder = size == 0 && crate::mount::manager::is_placeholder_file(&abs);
                    tracing::info!(
                        rel = %rel,
                        size,
                        placeholder,
                        reason = a.reason.as_deref().unwrap_or("?"),
                        "DeleteFromCloud 防误删：本地路径仍存在，改为 Skip"
                    );
                    downgrade_to_skip(
                        a,
                        if placeholder {
                            "防误删：本地占位符仍在，拒绝对唯一云端副本执行删除"
                        } else {
                            "防误删：本地文件实际存在，跳过 DeleteFromCloud"
                        },
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(rel = %rel, %error, "无法确认本地文件不存在，拒绝云端删除");
                    downgrade_to_skip(a, "本地路径访问异常，无法证明文件已删除，拒绝云端删除");
                    let _ = error;
                }
            }
        }
    }
}

/// 单轮云端删除的安全阈值：超过这个条目数就必须由用户显式确认。
///
/// 阈值不是「性能阈值」，而是「误删爆炸半径」：一次误判最多影响这么多条云端文件。
/// 正常的逐文件删除远低于它；删整棵子树会按子树条目数计入。
const MASS_DELETE_CONFIRM_THRESHOLD: usize = 100;
/// 本地删除到云端删除之间的宽限期（毫秒）。
///
/// 用户误删后常常在几秒到几十秒内从废纸篓恢复；宽限期让这类操作完全无害。
/// 取 60 秒：与默认自动周期一致，正常情况下删除会延后一轮周期执行。
const CLOUD_DELETE_GRACE_MS: i64 = 60_000;
/// 相对阈值：一次要删掉一半以上的同步基线时也必须确认。
///
/// 覆盖「挂载目录被清空但有少量残留文件」的形态：此时绝对阈值可能不触发，
/// 但「一半以上的文件同时消失」在真实使用里几乎只可能是环境异常。
/// 条目数下限避免小目录（如只有 4 个文件）频繁打扰。
const MASS_DELETE_RATIO_MIN_ENTRIES: usize = 10;

/// 云端删除闸门的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloudDeleteGate {
    /// 允许继续逐条复核。
    Allow,
    /// 本地扫描为空而基线非空：整体拒绝。
    BlockEmptyScan,
    /// 超出批量删除阈值且未获用户确认：整体拒绝。
    BlockMassDelete {
        /// 当前生效的阈值，便于日志与前端提示对齐。
        threshold: usize,
    },
}

/// 计算一批删除动作波及的云端条目数（目录按子树展开）。
fn affected_cloud_entries(
    actions: &[crate::sync::state::SyncAction],
    delete_indexes: &[usize],
    cloud: &std::collections::HashMap<String, crate::drive::models::DriveFile>,
) -> usize {
    let mut affected = 0usize;
    for index in delete_indexes {
        let Some(relative_path) = actions[*index].relative_path.as_deref() else {
            affected += 1;
            continue;
        };
        // 目录删除会被云端级联到整棵子树，按实际条目计入爆炸半径。
        let is_folder = cloud
            .get(relative_path)
            .map(|file| file.is_folder())
            .unwrap_or(false);
        if !is_folder {
            affected += 1;
            continue;
        }
        // 子树前缀。
        let prefix = format!("{relative_path}/");
        affected += 1 + cloud
            .keys()
            .filter(|path| path.starts_with(&prefix))
            .count();
    }
    affected
}

/// 计算闸门判定，纯函数便于单测覆盖。
fn cloud_delete_gate(
    local_len: usize,
    db_len: usize,
    affected: usize,
    approved: bool,
) -> CloudDeleteGate {
    // 空扫描 + 非空基线：唯一可能是本地树不可见（未挂载/被清空/权限变化）。
    if local_len == 0 && db_len > 0 {
        return CloudDeleteGate::BlockEmptyScan;
    }
    // 绝对阈值：一次误判的爆炸半径过大。
    if affected >= MASS_DELETE_CONFIRM_THRESHOLD && !approved {
        return CloudDeleteGate::BlockMassDelete {
            threshold: MASS_DELETE_CONFIRM_THRESHOLD,
        };
    }
    // 相对阈值：一次删掉一半以上基线，通常意味着本地树不可见而不是用户手删。
    if !approved
        && affected >= MASS_DELETE_RATIO_MIN_ENTRIES
        && affected.saturating_mul(2) >= db_len
    {
        return CloudDeleteGate::BlockMassDelete {
            threshold: MASS_DELETE_RATIO_MIN_ENTRIES,
        };
    }
    CloudDeleteGate::Allow
}

/// 把云端删除动作降级为 Skip，并记录面向用户的原因。
fn downgrade_to_skip(action: &mut crate::sync::state::SyncAction, reason: &str) {
    action.action_type = crate::sync::state::SyncActionType::Skip;
    action.reason = Some(reason.to_string());
}

/// 验证 reconciliation 模块的私有合同。
#[cfg(test)]
mod delete_gate_tests;

/// 云端删除「逐条本地复核」的回归测试：只有本地确实不存在（且不是占位符）才允许删云端。
/// 验证 reconciliation 模块的私有合同。
#[cfg(test)]
mod local_presence_guard_tests;
