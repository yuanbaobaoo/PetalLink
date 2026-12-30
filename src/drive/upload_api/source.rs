//! 小文件在发送前固定请求字节。仅在还没有写入远端时允许直接重规划。
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use tokio::io::AsyncReadExt;

use super::{ProgressFn, UploadApi, SMALL_LARGE_THRESHOLD};
use crate::drive::models::DriveFile;
use crate::error::{AppError, AppResult};

impl UploadApi {
    /// 对同一份源快照完成容量预检和读取。返回空值意味着没有发出写请求。
    pub(crate) async fn upload_snapshot(
        &self,
        update_id: Option<&str>,
        path: &Path,
        parent_id: Option<&str>,
        progress: Option<&ProgressFn>,
        version: (i64, i64),
    ) -> AppResult<Option<DriveFile>> {
        if !(0..=SMALL_LARGE_THRESHOLD as i64).contains(&version.1) {
            return Err(AppError::generic("上传快照大小超出单次请求范围"));
        }
        crate::drive::about_api::AboutApi::new(self.client.clone())
            .ensure_capacity(version.1)
            .await?;
        let Some(bytes) = read_snapshot(path, version).await? else {
            return Ok(None);
        };
        let result = match update_id {
            Some(id) => {
                self.send_update_bytes(id, path, parent_id, progress, &bytes)
                    .await?
            }
            None => {
                self.send_small_bytes(path, parent_id, progress, &bytes)
                    .await?
            }
        };
        Ok(Some(result))
    }
}

/// 校验打开的对象和最终路径仍指向同一普通文件。最多读取预期长度加一字节。
async fn read_snapshot(path: &Path, (mtime, size): (i64, i64)) -> AppResult<Option<Vec<u8>>> {
    let read = async {
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .await?;
        let before = file.metadata().await?;
        let matches = |m: &std::fs::Metadata| {
            m.is_file()
                && m.len() as i64 == size
                && crate::core::fs_meta::metadata_mtime_ms(m) == Some(mtime)
        };
        if !matches(&before) {
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity(size as usize);
        file.take(size as u64 + 1).read_to_end(&mut bytes).await?;
        let after = tokio::fs::symlink_metadata(path).await?;
        if bytes.len() as i64 != size
            || !matches(&after)
            || before.ino() != after.ino()
            || before.dev() != after.dev()
            || before.modified()? != after.modified()?
        {
            return Ok(None);
        }
        Ok::<_, std::io::Error>(Some(bytes))
    }
    .await;
    match read {
        Ok(bytes) => Ok(bytes),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || matches!(
                    e.raw_os_error(),
                    Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR)
                ) =>
        {
            Ok(None)
        }
        Err(e) => Err(AppError::generic(format!("读取上传源失败：{e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟远端元数据请求返回前，用户改名、替换或重写了源文件。
    #[tokio::test]
    async fn moved_or_replaced_source_never_reaches_multipart_send() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a.md");
        std::fs::write(&path, b"original").unwrap();
        let version = (
            crate::core::fs_meta::metadata_mtime_ms(&path.metadata().unwrap()).unwrap(),
            8,
        );
        assert_eq!(
            read_snapshot(&path, version).await.unwrap().unwrap(),
            b"original"
        );
        let target = temp.path().join("b.md");
        std::fs::rename(&path, &target).unwrap();
        assert!(read_snapshot(&path, version).await.unwrap().is_none());
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(read_snapshot(&path, version).await.unwrap().is_none());
        std::fs::write(&target, b"changed").unwrap();
        assert!(read_snapshot(&target, version).await.unwrap().is_none());
    }
}
