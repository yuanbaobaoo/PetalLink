//! 单文件双端对齐命令，不复用打开文件的按需下载语义。

use crate::error::AppResult;
use crate::sync::engine::AlignOutcome;

/// 对齐一个挂载目录下的文件，返回实际决策。
#[tauri::command]
#[specta::specta]
pub async fn sync_align_file(file_id: String, rel_path: String) -> AppResult<AlignOutcome> {
    super::sync_engine()?.align_file(&file_id, &rel_path).await
}
