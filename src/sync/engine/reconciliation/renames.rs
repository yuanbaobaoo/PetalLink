//! 通过稳定身份识别改名与跨目录移动。

use super::*;

impl SyncEngine {
    /// 通过稳定 fileId 识别本地改名，并将上传与删除动作收敛为远端移动。
    pub(in crate::sync::engine) fn detect_renames(
        &self,
        actions: &mut Vec<crate::sync::state::SyncAction>,
    ) -> AppResult<()> {
        use crate::mount::manager::XATTR_FILE_ID;
        use crate::sync::state::SyncActionType;
        let db = self.db.lock();
        // 先收集全体 DB 记录（按 fileId 索引）。重复 fileId 明确标成歧义，不能让
        // HashMap 静默覆盖后挑任一路径执行远端 move。
        let mut db_by_id: std::collections::HashMap<
            String,
            Option<crate::data::repository::SyncItem>,
        > = std::collections::HashMap::new();
        for record in repository::load_all(&db)?
            .into_iter()
            .filter(|record| !record.file_id.is_empty())
        {
            match db_by_id.entry(record.file_id.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Some(record));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.insert(None);
                }
            }
        }
        drop(db);

        let (path_to_id, root_folder_id) = {
            let cloud = self.cloud.lock();
            (cloud.path_to_id.clone(), cloud.root_folder_id.clone())
        };
        let cloud_guard = self.cloud.lock();
        let ct = &cloud_guard.tree;
        let mount_dir =
            crate::core::paths::expand_tilde(&self.mount_dir.lock().clone().unwrap_or_default());
        let mut renamed_sources = std::collections::HashSet::new();
        let mut superseded_cloud_paths = std::collections::HashSet::new();
        let mut deferred_replacement_sources = std::collections::HashSet::new();
        let mut directory_moves = Vec::<(String, String, String)>::new();
        for action in actions.iter_mut() {
            // 接纳三类候选：上传新文件（Upload，file_id 为空）、本地新目录
            // （CreateFolder，file_id 为空），以及孤儿占位符删除
            // （DeleteFromLocal + file_id 为空）。Finder 改名的纯占位符（0 字节）会被
            // planner 判为孤儿占位符 → DeleteFromLocal，但它仍带 XATTR_FILE_ID，
            // 借此可识别为同一文件的改名。合法的云端驱动 DeleteFromLocal 带 file_id，不会误命中。
            let is_orphan_placeholder_delete =
                action.action_type == SyncActionType::DeleteFromLocal && action.file_id.is_none();
            let is_local_folder_create =
                action.action_type == SyncActionType::CreateFolder && action.cloud_file.is_none();
            if !(action.action_type == SyncActionType::Upload
                || is_local_folder_create
                || is_orphan_placeholder_delete)
                || action.file_id.is_some()
            {
                continue;
            }
            let local_path = match &action.local_path {
                Some(p) => std::path::PathBuf::from(p),
                None => continue,
            };
            let local_metadata = match std::fs::symlink_metadata(&local_path) {
                Ok(metadata)
                    if !metadata.file_type().is_symlink()
                        && if is_local_folder_create {
                            metadata.is_dir()
                        } else {
                            metadata.is_file()
                        } =>
                {
                    metadata
                }
                _ => continue,
            };
            let xattr_id = crate::platform::xattr::get(&local_path, XATTR_FILE_ID)
                .ok()
                .flatten()
                .and_then(|b| String::from_utf8(b).ok())
                .filter(|file_id| !file_id.trim().is_empty());
            let Some(fid) = xattr_id else { continue };
            let Some(old_record) = db_by_id.get(&fid) else {
                continue;
            };
            let Some(old_record) = old_record.as_ref() else {
                tracing::warn!(
                    file_id = %fid,
                    new = action.relative_path.as_deref().unwrap_or("?"),
                    "同一 fileId 存在多条同步基线，拒绝识别远端路径移动"
                );
                continue;
            };
            if Some(&old_record.local_path) == action.relative_path.as_ref() {
                continue;
            }
            // 按稳定 fileId 而非旧数据库路径解析，可收敛远端已移动但本地结算未完成的状态。
            let Some((current_cloud_path, cloud_file)) =
                ct.iter().find(|(_, cloud_file)| cloud_file.id == fid)
            else {
                continue;
            };
            if old_record.is_folder != local_metadata.is_dir()
                || old_record.is_folder != cloud_file.is_folder()
            {
                tracing::warn!(
                    old = %old_record.local_path,
                    new = action.relative_path.as_deref().unwrap_or("?"),
                    file_id = %fid,
                    "稳定 fileId 的本地、数据库与云端类型不一致，拒绝识别路径移动"
                );
                continue;
            }
            // 只有旧路径仍携带同一 fileId 才能证明是复制；旧路径若已被其他文件占用，
            // 仍应把携带稳定身份的新路径识别为移动，随后由下一周期处理旧路径的新文件。
            let old_abs = std::path::PathBuf::from(&mount_dir).join(&old_record.local_path);
            match std::fs::symlink_metadata(&old_abs) {
                Ok(_) => {
                    let old_owner = match crate::platform::xattr::get(&old_abs, XATTR_FILE_ID) {
                        Ok(owner) => owner,
                        Err(error) => {
                            tracing::warn!(
                                old = %old_record.local_path,
                                new = action.relative_path.as_deref().unwrap_or("?"),
                                %error,
                                "无法核验旧路径身份，拒绝执行远端改名/移动"
                            );
                            continue;
                        }
                    };
                    if old_owner.as_deref() == Some(fid.as_bytes()) {
                        if let Err(error) =
                            crate::platform::xattr::remove(&local_path, XATTR_FILE_ID)
                        {
                            let already_absent =
                                crate::platform::xattr::get(&local_path, XATTR_FILE_ID)
                                    .map_err(|verify_error| {
                                        AppError::generic(format!(
                                            "复制检测清理 fileId 失败且无法复核（{}）：{error}；{verify_error}",
                                            local_path.display()
                                        ))
                                    })?
                                    .is_none();
                            if !already_absent {
                                return Err(AppError::generic(format!(
                                    "复制检测无法清除新路径的旧 fileId（{}）：{error}",
                                    local_path.display()
                                )));
                            }
                        }
                        if crate::platform::xattr::get(&local_path, XATTR_FILE_ID)
                            .map_err(|error| {
                                AppError::generic(format!(
                                    "复制检测复核新路径 fileId 失败（{}）：{error}",
                                    local_path.display()
                                ))
                            })?
                            .is_some()
                        {
                            return Err(AppError::generic(format!(
                                "复制检测清除后 fileId 仍存在：{}",
                                local_path.display()
                            )));
                        }
                        tracing::info!(
                            old = %old_record.local_path,
                            new = action.relative_path.as_deref().unwrap_or("?"),
                            "复制检测（旧路径仍属于同一 fileId），已清除新文件旧 xattr"
                        );
                        continue;
                    }
                    tracing::info!(
                        old = %old_record.local_path,
                        new = action.relative_path.as_deref().unwrap_or("?"),
                        "旧路径已被其他文件占用，按稳定 fileId 继续识别为移动"
                    );
                    // 旧路径的新文件不能在本周期继续用原 fileId 覆盖上传；移动结算后触发的
                    // 下一轮重扫会在旧基线清除后把它规划为全新上传。
                    deferred_replacement_sources
                        .insert((old_record.local_path.clone(), fid.clone()));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(
                        old = %old_record.local_path,
                        new = action.relative_path.as_deref().unwrap_or("?"),
                        %error,
                        "无法证明旧路径已经消失，拒绝执行远端改名/移动");
                    continue;
                }
            }

            let new_relative_path = action.relative_path.clone().unwrap_or_default();
            if old_record.is_folder
                && new_relative_path
                    .strip_prefix(current_cloud_path.as_str())
                    .is_some_and(|suffix| suffix.starts_with('/'))
            {
                tracing::warn!(
                    old = %current_cloud_path,
                    new = %new_relative_path,
                    file_id = %fid,
                    "拒绝把云端目录移动到自身子树"
                );
                continue;
            }
            let current_parent_path = current_cloud_path
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .unwrap_or("");
            let new_parent_path = new_relative_path
                .rsplit_once('/')
                .map(|(parent, _)| parent)
                .unwrap_or("");

            action.file_id = Some(fid.clone());
            action.cloud_file = Some(cloud_file.clone());
            // 同目录改名与跨目录移动都只修改远端路径元数据；内容差异留给下一轮版本校验。
            action.action_type = SyncActionType::MoveInCloud;
            if current_parent_path == new_parent_path {
                action.parent_file_id = cloud_file
                    .parent_folder
                    .as_ref()
                    .and_then(|v| v.first().cloned());
                action.reason = Some(format!(
                    "同目录改名检测：{} → {}（fileId={}，先于内容同步）",
                    old_record.local_path, new_relative_path, fid,
                ));
            } else {
                action.parent_file_id = if new_parent_path.is_empty() {
                    root_folder_id.clone()
                } else {
                    path_to_id.get(new_parent_path).cloned()
                };
                action.reason = Some(format!(
                    "跨目录移动检测：{} → {}（fileId={}，目标 parent={:?}）",
                    old_record.local_path, new_relative_path, fid, action.parent_file_id,
                ));
            }
            if current_cloud_path.as_str() != new_relative_path.as_str() {
                superseded_cloud_paths.insert((current_cloud_path.clone(), fid.clone()));
            }
            if old_record.is_folder {
                directory_moves.push((
                    old_record.local_path.clone(),
                    new_relative_path.clone(),
                    fid.clone(),
                ));
            }
            renamed_sources.insert((old_record.local_path.clone(), fid));
            tracing::info!(reason = action.reason.as_deref(), "检测到本地路径变化");
        }
        drop(cloud_guard);

        // fileId 证明为同一文件后，移除旧路径及其删除祖先，避免与移动并发回收目标文件。
        // 目录移动只保留最外层根 MoveInCloud：旧/新两棵子树上的上传、建目录、删除、
        // 占位和后代 Move 全部交给根移动后的下一轮版本对账，避免拆成大量破坏性动作。
        actions.retain(|action| {
            if let Some(path) = action.relative_path.as_deref() {
                for (old_root, new_root, root_file_id) in &directory_moves {
                    let in_old_subtree = path == old_root
                        || path
                            .strip_prefix(old_root)
                            .is_some_and(|suffix| suffix.starts_with('/'));
                    let in_new_subtree = path == new_root
                        || path
                            .strip_prefix(new_root)
                            .is_some_and(|suffix| suffix.starts_with('/'));
                    if in_old_subtree || in_new_subtree {
                        let is_root_move = action.action_type == SyncActionType::MoveInCloud
                            && path == new_root
                            && action.file_id.as_deref() == Some(root_file_id.as_str());
                        if !is_root_move {
                            return false;
                        }
                    }
                }
            }
            if let (Some(path), Some(file_id)) =
                (action.relative_path.as_ref(), action.file_id.as_ref())
            {
                if deferred_replacement_sources.contains(&(path.clone(), file_id.clone())) {
                    return false;
                }
            }
            if action.action_type == SyncActionType::CreatePlaceholder {
                if let (Some(path), Some(file_id)) =
                    (action.relative_path.as_ref(), action.file_id.as_ref())
                {
                    if superseded_cloud_paths.contains(&(path.clone(), file_id.clone())) {
                        return false;
                    }
                }
            }
            if action.action_type != SyncActionType::DeleteFromCloud {
                return true;
            }
            let Some(old_path) = action.relative_path.as_ref() else {
                return true;
            };
            let Some(file_id) = action.file_id.as_ref() else {
                return true;
            };
            !renamed_sources.iter().any(|(source_path, source_file_id)| {
                // 推迟精确源删除及其祖先目录删除；移动延迟时不得回收源文件，
                // 成功后由下一周期清理空目录。
                (source_path == old_path && source_file_id == file_id)
                    || source_path
                        .strip_prefix(old_path)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            })
        });
        Ok(())
    }
}
