//! 对真实文件执行覆盖下载前，必须证明目标仍是上次同步版本。
use std::path::Path;

use crate::data::repository::{self, sync_status};
use crate::error::{AppError, AppResult};
use crate::mount::manager::XATTR_FILE_ID;

/// 缺少扩展属性时仍可由唯一的持久基线证明身份，已有不同身份则拒绝写入。
pub(super) fn check_owner(path: &Path, id: &str) -> AppResult<()> {
    match crate::platform::xattr::get(path, XATTR_FILE_ID) {
        Ok(Some(owner)) if owner != id.as_bytes() => {
            Err(AppError::generic("本地文件身份不一致，已保留原文件"))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppError::generic(format!("无法核验文件身份：{error}"))),
    }
}

/// 同时绑定路径、身份和内容版本，拒绝把点击时的本地修改当作覆盖许可。
pub(super) fn validate_update(
    conn: &rusqlite::Connection,
    rel: &str,
    id: &str,
    path: &Path,
    mtime: i64,
    size: i64,
    expected_cloud_edited_time: Option<i64>,
) -> AppResult<()> {
    check_owner(path, id)?;
    let rows = repository::find_by_local_path(conn, rel)?;
    let [base] = rows.as_slice() else {
        return Err(AppError::generic("缺少唯一同步基线，已保留本地文件"));
    };
    if base.file_id != id
        || base.is_folder
        || base.cloud_edited_time.is_none()
        || matches!(base.status, sync_status::CLOUD_ONLY | sync_status::DELETED)
        || repository::find_by_file_id(conn, id)?.is_none()
        || base.local_mtime != Some(mtime)
        || base.local_size != Some(size)
    {
        tracing::warn!(rel, size, baseline_size=?base.local_size, "阻止覆盖未确认同步的本地文件");
        return Err(AppError::generic(
            "本地文件存在未同步修改或版本无法确认，已保留原文件，请执行双端对齐",
        ));
    }
    // 任务可能在新上传提交前就已排队，执行时必须重新核对版本。
    if expected_cloud_edited_time.is_none() || expected_cloud_edited_time < base.cloud_edited_time {
        return Err(AppError::RemoteVersionChanged {
            message: "下载版本缺失或早于已确认基线，等待重新核验".into(),
        });
    }
    Ok(())
}
