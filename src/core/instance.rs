//! 进程内的引擎锁不能协调两个桌面进程。锁文件随配置目录长期保留，内核随进程退出释放锁。
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// 通过 Tauri 管理文件描述符，覆盖数据库、监听器、托盘和退出清理的完整生命周期。
pub(crate) struct InstanceLease {
    /// 不删除文件，防止并发启动者锁住不同的 inode。
    _file: File,
}

/// 非阻塞取得当前用户、当前应用配置的独占权。其他错误不能解释为允许启动。
pub(crate) fn acquire(support: &Path) -> io::Result<Option<InstanceLease>> {
    std::fs::create_dir_all(support)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(support.join("instance.lock"))?;
    // SAFETY: 文件描述符在整个系统调用期间由 file 持有，flock 不接收裸指针。
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(InstanceLease { _file: file }));
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock => Ok(None),
        _ => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 子进程使用独立文件描述符，验证重复启动被拒绝，以及原进程释放后能重新接管。
    #[test]
    fn process_lease_excludes_concurrent_writer() {
        const CHILD_DIR: &str = "PETALLINK_TEST_LEASE_DIR";
        if let Some(path) = std::env::var_os(CHILD_DIR) {
            assert!(acquire(Path::new(&path)).unwrap().is_none());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let lease = acquire(dir.path()).unwrap().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "core::instance::tests::process_lease_excludes_concurrent_writer",
            ])
            .env(CHILD_DIR, dir.path())
            .output()
            .unwrap();
        assert!(result.status.success());
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        drop(lease);
        assert!(acquire(dir.path()).unwrap().is_some());
    }
}
