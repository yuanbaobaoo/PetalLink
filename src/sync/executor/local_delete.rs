//! 本地删除前的持久基线快照校验与安全执行。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::data::repository::{self, SyncItem};
use crate::error::{AppError, AppResult};
use crate::sync::state::{ActionResult, SyncAction};

use super::SyncExecutor;

/// 核验待删除内容仍与持久化同步基线一致。
pub(crate) fn verify_local_delete_snapshot(
    path: &Path,
    relative_path: &str,
    baselines: &HashMap<String, SyncItem>,
    allow_orphan_placeholder: bool,
) -> AppResult<()> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| AppError::generic(format!("读取待删除路径失败：{error}")))?;
    if metadata.file_type().is_symlink() {
        return Err(AppError::generic(format!(
            "待删除路径已变为符号链接：{relative_path}"
        )));
    }

    // 孤儿占位符没有远端删除证明，只允许清理仍无基线、仍为占位符的原路径。
    if allow_orphan_placeholder {
        if !baselines.contains_key(relative_path)
            && metadata.is_file()
            && crate::mount::manager::is_placeholder_file(path)
        {
            return Ok(());
        }
        return Err(AppError::generic("孤儿占位路径已被重新使用，保留本地内容"));
    }
    // 目录递归检查也核实各子项的已有身份，避免同名、同大小、同时间戳的替换被误删。
    if let Some(base) = baselines.get(relative_path) {
        crate::sync::download_guard::check_owner(path, &base.file_id)?;
    }

    if metadata.is_dir() {
        let baseline = baselines
            .get(relative_path)
            .ok_or_else(|| AppError::generic(format!("目录不在同步基线中：{relative_path}")))?;
        if !baseline.is_folder
            || baseline.local_mtime != crate::core::fs_meta::metadata_mtime_ms(&metadata)
            || baseline.local_size != Some(metadata.len() as i64)
        {
            return Err(AppError::generic(format!(
                "目录在删除执行前发生变化：{relative_path}"
            )));
        }
        for entry in std::fs::read_dir(path)
            .map_err(|error| AppError::generic(format!("读取目录失败：{error}")))?
        {
            let entry =
                entry.map_err(|error| AppError::generic(format!("读取目录项失败：{error}")))?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                AppError::generic(format!("目录包含非 UTF-8 名称：{relative_path}"))
            })?;
            let child_relative = if relative_path.is_empty() {
                name.to_string()
            } else {
                format!("{relative_path}/{name}")
            };
            verify_local_delete_snapshot(&entry.path(), &child_relative, baselines, false)?;
        }
        return Ok(());
    }

    if !metadata.is_file() {
        return Err(AppError::generic(format!(
            "拒绝删除非普通文件：{relative_path}"
        )));
    }
    if crate::mount::manager::is_placeholder_file(path) {
        let baseline = baselines
            .get(relative_path)
            .ok_or_else(|| AppError::generic(format!("占位符不在同步基线中：{relative_path}")))?;
        if baseline.is_folder {
            return Err(AppError::generic(format!(
                "占位符类型与同步基线不一致：{relative_path}"
            )));
        }
        return Ok(());
    }

    let baseline = baselines
        .get(relative_path)
        .ok_or_else(|| AppError::generic(format!("文件不在同步基线中：{relative_path}")))?;
    if baseline.is_folder
        || baseline.local_mtime != crate::core::fs_meta::metadata_mtime_ms(&metadata)
        || baseline.local_size != Some(metadata.len() as i64)
    {
        return Err(AppError::generic(format!(
            "文件在删除执行前发生变化：{relative_path}"
        )));
    }
    Ok(())
}

impl SyncExecutor {
    /// 所有会移除本地原件的远端删除分支都要求相同的实时证明。
    pub(super) async fn confirm_remote_absence(&self, file_id: &str) -> Result<(), String> {
        if file_id.is_empty() || file_id.starts_with(repository::PENDING_FILE_ID_PREFIX) {
            return Err("缺少可核验的远端身份，保留本地内容".into());
        }
        match self.files_api.verify_deleted(file_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err("云端文件仍存在，取消本地删除并等待重新规划".into()),
            Err(error) => Err(format!("无法确认云端已删除，保留本地内容：{error}")),
        }
    }

    /// 仅在本地内容仍匹配持久基线时执行递归删除。
    pub(super) async fn do_delete_from_local(&self, action: &SyncAction) -> ActionResult {
        // 缺少本地路径表示仅清理数据库，不需要文件系统副作用。
        let path = match &action.local_path {
            Some(p) => PathBuf::from(p),
            None => return ActionResult::ok(None), // DB 清理场景
        };
        let rel = action.relative_path.as_deref().unwrap_or("?");
        let fail = |technical_message: String, deferred: bool| {
            let user_message = crate::sync::user_messages::simplify_sync_error(&technical_message);
            tracing::warn!(
                rel,
                technical_reason = %technical_message,
                user_message = %user_message,
                "本地删除安全检查未通过"
            );
            ActionResult {
                success: false,
                error_message: Some(user_message.into_owned()),
                deferred,
                cloud_file: None,
            }
        };
        let Some(mount) = &self.mount else {
            return fail("mount manager 未初始化，拒绝删除本地内容".into(), false);
        };

        // 删除前加载唯一基线映射，重复路径时 fail closed。
        let baselines = match &self.db {
            Some(db) => {
                let conn = db.lock();
                match repository::load_all(&conn) {
                    Ok(items) => {
                        let mut by_path = HashMap::with_capacity(items.len());
                        let mut duplicate = None;
                        for item in items {
                            let path = item.local_path.clone();
                            if by_path.insert(path.clone(), item).is_some() {
                                duplicate = Some(path);
                                break;
                            }
                        }
                        if let Some(path) = duplicate {
                            return fail(format!("同步基线存在重复路径，拒绝删除：{path}"), true);
                        }
                        by_path
                    }
                    Err(error) => {
                        return fail(format!("读取同步基线失败，保留本地内容：{error}"), true)
                    }
                }
            }
            None => return fail("同步数据库未初始化，拒绝删除本地内容".into(), false),
        };

        // 远端证明必须对应规划时的身份，不能用旧 ID 的回收状态删除后来复用路径的文件。
        if action.file_id.as_deref() != baselines.get(rel).map(|item| item.file_id.as_str()) {
            return fail("待删除路径的身份已改变，等待重新规划".into(), true);
        }

        // 第一次本地快照校验发生在远端证明之前。
        let mut path_exists = match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return fail(format!("无法读取待删除路径，保留本地内容：{error}"), true),
            Ok(_) => {
                let allow_orphan_placeholder = action.file_id.is_none();
                if let Err(error) =
                    verify_local_delete_snapshot(&path, rel, &baselines, allow_orphan_placeholder)
                {
                    return fail(error.to_string(), true);
                }
                true
            }
        };

        // 远端删除证明尽量贴近不可逆的本地删除动作。
        if let Some(file_id) = action.file_id.as_deref() {
            if let Err(reason) = self.confirm_remote_absence(file_id).await {
                return fail(reason, true);
            }
        }

        // 远端核验返回后重新检查完整本地快照。
        if path_exists {
            path_exists = match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => {
                    return fail(
                        format!("远端核验后无法读取待删除路径，保留本地内容：{error}"),
                        true,
                    )
                }
                Ok(_) => {
                    let allow_orphan_placeholder = action.file_id.is_none();
                    if let Err(error) = verify_local_delete_snapshot(
                        &path,
                        rel,
                        &baselines,
                        allow_orphan_placeholder,
                    ) {
                        return fail(
                            format!("远端核验期间本地内容发生变化，已取消删除：{error}"),
                            true,
                        );
                    }
                    true
                }
            };
        }

        // 两次校验均通过后才进入不可逆删除；已不存在按幂等成功处理。
        let result = if !path_exists {
            ActionResult::ok(None)
        } else {
            match mount.delete_local_confirmed(&path).await {
                Ok(()) => ActionResult::ok(None),
                Err(error) => fail(error.to_string(), true),
            }
        };
        Self::log_action_result(rel, "删除本地文件成功", "删除本地文件失败", &result);
        result
    }
}
