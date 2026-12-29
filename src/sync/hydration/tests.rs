//! 验证 hydration 的私有行为与安全边界。

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;

use super::{
    build_download_task, inspect_destination, resolve_destination, resolve_hydration_metadata,
    retry_or_observe_failed_hydration, same_hydration_intent, DestinationSnapshot,
    HydrationMetadata,
};
use crate::data::repository::{self, SyncItem};
use crate::error::AppError;
use crate::sync::task_runner::{
    TaskExecutionError, TaskExecutionOutcome, TaskProgressReporter, TaskRunner, TransferOperations,
    TransferTask,
};
use crate::sync::transfer_state::{TransferErrorKind, TransferOperation, TransferState};

#[cfg(target_os = "linux")]
use super::{
    hydration_disposition_errno, hydration_error_errno, validate_fuse_backing_path,
    wait_for_task_settlement_in_db,
};

/// 模拟按需下载后端，隔离网络并观测实际执行次数。
struct DownloadTestOperations {
    execute_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl TransferOperations for DownloadTestOperations {
    /// 仅在通过重试准入后记录模拟传输。
    async fn execute(
        &self,
        task: &TransferTask,
        _progress: &TaskProgressReporter,
    ) -> Result<TaskExecutionOutcome, TaskExecutionError> {
        self.execute_calls.fetch_add(1, Ordering::SeqCst);
        std::fs::write(
            task.local_path.as_deref().expect("测试下载缺少目标"),
            b"data",
        )
        .map_err(AppError::from)?;
        Ok(TaskExecutionOutcome::default())
    }
}

/// 构造具有明确目标和远端版本的下载意图。
fn hydration_task(root: &std::path::Path) -> TransferTask {
    build_download_task(
        "cloud-file",
        "docs/report.pdf",
        &root.join("docs/report.pdf"),
        None,
        HydrationMetadata {
            edited_time: 55,
            size: 4,
            parent_file_id: Some("parent".to_string()),
        },
        77,
    )
}

/// 提供独立传输表，避免接触运行时数据库。
fn test_database(root: &std::path::Path) -> Arc<Mutex<rusqlite::Connection>> {
    Arc::new(Mutex::new(
        crate::data::open_at_with_mount(&root.join("state.db"), None).expect("创建测试数据库失败"),
    ))
}

/// 通过可控后端验证重试和任务复用。
fn test_runner(
    db: Arc<Mutex<rusqlite::Connection>>,
    root: &std::path::Path,
    execute_calls: Arc<AtomicUsize>,
) -> TaskRunner {
    TaskRunner::new(
        db,
        root.to_path_buf(),
        Arc::new(DownloadTestOperations { execute_calls }),
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
    )
}

/// 构造路径归属校验所需的同步基线。
fn sync_item(local_path: &str) -> SyncItem {
    SyncItem {
        file_id: "cloud-file".to_string(),
        local_path: local_path.to_string(),
        parent_folder_id: Some("parent".to_string()),
        name: "report.pdf".to_string(),
        is_folder: false,
        size: 42,
        local_size: Some(42),
        sha256: None,
        local_mtime: Some(1_000),
        cloud_edited_time: Some(2_000),
        last_sync_time: Some(3_000),
        status: repository::sync_status::SYNCED,
        error_message: None,
    }
}

/// 拒绝将已知身份的内容下载到错误路径。
#[test]
fn destination_identity_must_match_database_path() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let record = sync_item("docs/report.pdf");
    let (relative_path, destination) =
        resolve_destination(root.path(), "cloud-file", "docs/report.pdf", Some(&record))
            .expect("同一路径应通过");
    assert_eq!(relative_path, "docs/report.pdf");
    assert_eq!(destination, root.path().join("docs/report.pdf"));

    let error = resolve_destination(root.path(), "cloud-file", "other/report.pdf", Some(&record))
        .expect_err("无稳定身份的不同路径必须拒绝");
    assert!(error.to_string().contains("下载路径不一致"));
}

/// 确认移动后允许旧路径缺失或已归属其他身份。
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pending_move_destination_accepts_missing_or_reassigned_old_path() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let record = sync_item("docs/report.pdf");
    std::fs::create_dir_all(root.path().join("moved")).expect("创建移动目标目录失败");
    let moved = root.path().join("moved/report.pdf");
    std::fs::write(&moved, b"").expect("创建移动目标失败");
    crate::platform::xattr::set(&moved, crate::mount::manager::XATTR_FILE_ID, b"cloud-file")
        .expect("写入移动目标身份失败");

    let (relative_path, destination) =
        resolve_destination(root.path(), "cloud-file", "moved/report.pdf", Some(&record))
            .expect("旧路径消失时应识别为待同步移动");
    assert_eq!(relative_path, "moved/report.pdf");
    assert_eq!(destination, moved);

    std::fs::create_dir_all(root.path().join("docs")).expect("创建旧路径目录失败");
    let old = root.path().join("docs/report.pdf");
    std::fs::write(&old, b"replacement").expect("创建旧路径替代文件失败");
    crate::platform::xattr::set(
        &old,
        crate::mount::manager::XATTR_FILE_ID,
        b"different-file",
    )
    .expect("写入旧路径替代身份失败");
    resolve_destination(root.path(), "cloud-file", "moved/report.pdf", Some(&record))
        .expect("旧路径已属于其他文件时仍应识别为待同步移动");
}

/// 存在歧义副本或身份属性损坏时拒绝推断移动。
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pending_move_destination_rejects_ambiguous_copy_and_malformed_owner() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let record = sync_item("docs/report.pdf");
    std::fs::create_dir_all(root.path().join("docs")).expect("创建旧路径目录失败");
    std::fs::create_dir_all(root.path().join("moved")).expect("创建移动目标目录失败");
    let old = root.path().join("docs/report.pdf");
    let moved = root.path().join("moved/report.pdf");
    for path in [&old, &moved] {
        std::fs::write(path, b"").expect("创建身份文件失败");
        crate::platform::xattr::set(path, crate::mount::manager::XATTR_FILE_ID, b"cloud-file")
            .expect("写入身份失败");
    }

    let error = resolve_destination(root.path(), "cloud-file", "moved/report.pdf", Some(&record))
        .expect_err("新旧路径同时携带身份时必须拒绝复制歧义");
    assert!(error.to_string().contains("复制误判为移动"));

    std::fs::remove_file(&old).expect("删除旧路径失败");
    crate::platform::xattr::set(&moved, crate::mount::manager::XATTR_FILE_ID, &[0xff, 0xfe])
        .expect("写入损坏身份失败");
    let error = resolve_destination(root.path(), "cloud-file", "moved/report.pdf", Some(&record))
        .expect_err("非 UTF-8 身份不能匹配 fileId");
    assert!(error.to_string().contains("fileId 不匹配"));
}

/// 禁止借移动恢复穿过符号链接。
#[cfg(unix)]
#[test]
fn pending_move_destination_rejects_symlink_target_or_parent() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let outside = tempfile::tempdir().expect("创建外部目录失败");
    let record = sync_item("docs/report.pdf");
    let outside_file = outside.path().join("report.pdf");
    std::fs::write(&outside_file, b"").expect("创建外部文件失败");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::platform::xattr::set(
        &outside_file,
        crate::mount::manager::XATTR_FILE_ID,
        b"cloud-file",
    )
    .expect("写入外部文件身份失败");

    let direct_link = root.path().join("report.pdf");
    std::os::unix::fs::symlink(&outside_file, &direct_link).expect("创建文件符号链接失败");
    let error = resolve_destination(root.path(), "cloud-file", "report.pdf", Some(&record))
        .expect_err("文件符号链接必须拒绝");
    assert!(error.to_string().contains("安全的普通文件"));

    std::fs::remove_file(&direct_link).expect("删除文件符号链接失败");
    let parent_link = root.path().join("moved");
    std::os::unix::fs::symlink(outside.path(), &parent_link).expect("创建目录符号链接失败");
    let error = resolve_destination(root.path(), "cloud-file", "moved/report.pdf", Some(&record))
        .expect_err("父目录符号链接必须拒绝");
    assert!(error.to_string().contains("父目录不安全"));
}

/// 没有历史基线时仍必须限制路径在挂载内。
#[test]
fn destination_rejects_escape_without_database_record() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    for unsafe_path in ["../outside", "/tmp/outside", "docs//report.pdf"] {
        let error = resolve_destination(root.path(), "cloud-file", unsafe_path, None)
            .expect_err("不安全相对路径必须拒绝");
        assert!(error.to_string().contains("路径"));
    }
}

/// 首次下载与覆盖下载需要不同的目标快照。
#[test]
fn destination_snapshot_distinguishes_missing_and_existing_file() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let missing = root.path().join("missing.bin");
    assert_eq!(inspect_destination(&missing).unwrap(), None);

    let existing = root.path().join("existing.bin");
    let mut file = std::fs::File::create(&existing).expect("创建测试文件失败");
    file.write_all(b"content").expect("写入测试文件失败");
    file.sync_all().expect("持久化测试文件失败");
    let snapshot = inspect_destination(&existing)
        .expect("读取文件快照失败")
        .expect("普通文件应产生快照");
    assert_eq!(snapshot.size, 7);
}

/// 符号链接不能作为覆盖目标。
#[cfg(unix)]
#[test]
fn destination_snapshot_rejects_symbolic_link() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let target = root.path().join("target");
    std::fs::write(&target, b"content").expect("写入目标文件失败");
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("创建符号链接失败");
    let error = inspect_destination(&link).expect_err("符号链接必须拒绝");
    assert!(error.to_string().contains("安全的普通文件"));
}

/// 仅完整的版本基线可用于元数据回退。
#[test]
fn cached_metadata_requires_complete_version_baseline() {
    let record = sync_item("docs/report.pdf");
    let metadata = resolve_hydration_metadata(None, Some(&record)).expect("完整基线应可回退");
    assert_eq!(
        metadata,
        HydrationMetadata {
            edited_time: 2_000,
            size: 42,
            parent_file_id: Some("parent".to_string()),
        }
    );

    let mut incomplete = record;
    incomplete.cloud_edited_time = None;
    let error =
        resolve_hydration_metadata(None, Some(&incomplete)).expect_err("缺少云端版本必须拒绝");
    assert!(error.to_string().contains("editedTime"));
}

/// 下载任务需要保留目标和云端版本供二次校验。
#[test]
fn task_builder_preserves_download_contract() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let destination = root.path().join("report.pdf");
    let metadata = HydrationMetadata {
        edited_time: 55,
        size: 100,
        parent_file_id: Some("parent".to_string()),
    };
    let task = build_download_task(
        "cloud-file",
        "docs/report.pdf",
        &destination,
        None,
        metadata.clone(),
        77,
    );
    assert_eq!(task.direction, repository::transfer_direction::DOWNLOAD);
    assert_eq!(task.operation, Some(i32::from(TransferOperation::Download)));
    assert_eq!(task.state, i32::from(TransferState::Pending));
    assert_eq!(task.source_mtime, None);
    assert_eq!(task.source_size, None);
    assert_eq!(task.expected_cloud_edited_time, Some(55));
    assert_eq!(task.total_size, 100);
    assert_eq!(task.parent_file_id.as_deref(), Some("parent"));

    let update = build_download_task(
        "cloud-file",
        "docs/report.pdf",
        &destination,
        Some(DestinationSnapshot {
            mtime: 88,
            size: 99,
        }),
        metadata,
        77,
    );
    assert_eq!(
        update.direction,
        repository::transfer_direction::DOWNLOAD_UPDATE
    );
    assert_eq!(
        update.operation,
        Some(i32::from(TransferOperation::DownloadUpdate))
    );
    assert_eq!(update.source_mtime, Some(88));
    assert_eq!(update.source_size, Some(99));
}

/// 只有目标和版本完全一致的下载意图可复用旧任务。
#[test]
fn hydration_retry_requires_the_exact_same_download_intent() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let requested = hydration_task(root.path());
    let mut existing = requested.clone();
    assert!(same_hydration_intent(&existing, &requested));

    existing.operation = Some(i32::from(TransferOperation::Create));
    existing.direction = repository::transfer_direction::UPLOAD;
    assert!(
        !same_hydration_intent(&existing, &requested),
        "同路径失败上传绝不能由文件 open 自动重试"
    );

    let mut wrong_file = requested.clone();
    wrong_file.file_id = Some("different-cloud-file".to_string());
    assert!(!same_hydration_intent(&wrong_file, &requested));
}

/// 打开文件重试失败下载时复用原任务且只执行一次。
#[tokio::test]
async fn failed_hydration_open_retries_same_task_id_and_completes() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let db = test_database(root.path());
    let mut failed = hydration_task(root.path());
    failed.state = i32::from(TransferState::Failed);
    failed.error_kind = Some(i32::from(TransferErrorKind::Network));
    failed.error_message = Some("先前下载失败".to_string());
    let task_id = {
        let conn = db.lock();
        repository::insert_transfer(&conn, &failed).expect("插入失败下载任务")
    };
    let execute_calls = Arc::new(AtomicUsize::new(0));
    let runner = test_runner(db.clone(), root.path(), execute_calls.clone());

    let disposition =
        retry_or_observe_failed_hydration(&runner, &db, task_id, &hydration_task(root.path()))
            .await
            .expect("再次打开应重试相同 hydration");

    assert_eq!(
        disposition,
        Some(crate::sync::task_runner::TaskDisposition::Completed)
    );
    assert_eq!(execute_calls.load(Ordering::SeqCst), 1);
    let persisted = {
        let conn = db.lock();
        repository::get_transfer_by_id(&conn, task_id)
            .expect("读取任务")
            .expect("任务应保留")
    };
    assert_eq!(persisted.state_kind().unwrap(), TransferState::Completed);
}

/// 打开文件不得触发同路径的失败上传。
#[tokio::test]
async fn failed_upload_on_same_path_is_never_replayed_by_hydration() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    std::fs::create_dir_all(root.path().join("docs")).expect("创建上传父目录");
    let upload_path = root.path().join("docs/report.pdf");
    std::fs::write(&upload_path, b"data").expect("创建上传源");
    let metadata = std::fs::metadata(&upload_path).expect("读取上传源");
    let mut failed_upload = hydration_task(root.path());
    failed_upload.direction = repository::transfer_direction::UPLOAD;
    failed_upload.operation = Some(i32::from(TransferOperation::Update));
    failed_upload.source_mtime = crate::core::fs_meta::metadata_mtime_ms(&metadata);
    failed_upload.source_size = Some(metadata.len() as i64);
    failed_upload.state = i32::from(TransferState::Failed);
    failed_upload.error_kind = Some(i32::from(TransferErrorKind::Network));
    failed_upload.error_message = Some("上传失败".to_string());
    let db = test_database(root.path());
    let task_id = {
        let conn = db.lock();
        repository::insert_transfer(&conn, &failed_upload).expect("插入失败上传任务")
    };
    let execute_calls = Arc::new(AtomicUsize::new(0));
    let runner = test_runner(db.clone(), root.path(), execute_calls.clone());

    let error =
        retry_or_observe_failed_hydration(&runner, &db, task_id, &hydration_task(root.path()))
            .await
            .expect_err("打开文件不得重试同路径上传");

    assert!(error.to_string().contains("非下载操作"));
    assert_eq!(execute_calls.load(Ordering::SeqCst), 0);
    let persisted = {
        let conn = db.lock();
        repository::get_transfer_by_id(&conn, task_id)
            .expect("读取任务")
            .expect("任务应保留")
    };
    assert_eq!(persisted.state_kind().unwrap(), TransferState::Failed);
}

/// 并发重试已被接受时只观察原任务。
#[tokio::test]
async fn concurrently_accepted_hydration_is_observed_instead_of_retried() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let db = test_database(root.path());
    let mut running = hydration_task(root.path());
    running.state = i32::from(TransferState::Running);
    let task_id = {
        let conn = db.lock();
        repository::insert_transfer(&conn, &running).expect("插入运行中下载任务")
    };
    let execute_calls = Arc::new(AtomicUsize::new(0));
    let runner = test_runner(db.clone(), root.path(), execute_calls.clone());

    let disposition =
        retry_or_observe_failed_hydration(&runner, &db, task_id, &hydration_task(root.path()))
            .await
            .expect("并发接受后的任务应转入观察");

    assert_eq!(
        disposition,
        Some(crate::sync::task_runner::TaskDisposition::Running)
    );
    assert_eq!(execute_calls.load(Ordering::SeqCst), 0);
}

/// 持续停滞的传输必须解除打开等待。
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn settlement_observer_times_out_only_when_progress_stalls() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let db = test_database(root.path());
    let mut running = hydration_task(root.path());
    running.state = i32::from(TransferState::Running);
    let task_id = {
        let conn = db.lock();
        repository::insert_transfer(&conn, &running).expect("插入运行中下载任务")
    };

    let error = wait_for_task_settlement_in_db(
        &db,
        task_id,
        std::time::Duration::from_millis(5),
        std::time::Duration::from_millis(20),
    )
    .await
    .expect_err("无进度任务必须结束等待");

    assert!(error.to_string().contains("长时间没有进展"));
}

/// 只要实际传输持续推进就允许跨过单个超时窗口。
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn settlement_observer_allows_downloads_longer_than_stall_window_when_progress_moves() {
    let root = tempfile::tempdir().expect("创建临时目录失败");
    let db = test_database(root.path());
    let mut running = hydration_task(root.path());
    running.state = i32::from(TransferState::Running);
    let task_id = {
        let conn = db.lock();
        repository::insert_transfer(&conn, &running).expect("插入运行中下载任务")
    };
    let updater_db = db.clone();
    let updater = tokio::spawn(async move {
        for transferred in 1_i64..=3 {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            updater_db
                .lock()
                .execute(
                    "UPDATE transfer_queue SET transferred=?1 WHERE id=?2",
                    rusqlite::params![transferred, task_id],
                )
                .expect("推进下载进度");
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        updater_db
            .lock()
            .execute(
                "UPDATE transfer_queue SET state=?1, state_revision=state_revision+1 WHERE id=?2",
                rusqlite::params![i32::from(TransferState::Completed), task_id],
            )
            .expect("完成下载");
    });

    let disposition = wait_for_task_settlement_in_db(
        &db,
        task_id,
        std::time::Duration::from_millis(5),
        std::time::Duration::from_millis(20),
    )
    .await
    .expect("持续推进的长下载不应超时");
    updater.await.expect("等待进度任务");

    assert_eq!(
        disposition,
        crate::sync::task_runner::TaskDisposition::Completed
    );
}

/// FUSE 请求必须解析到同一底层文件。
#[cfg(target_os = "linux")]
#[test]
fn fuse_request_must_resolve_to_same_backing_file() {
    let root = tempfile::tempdir().expect("创建 backing 目录失败");
    let other = tempfile::tempdir().expect("创建外部目录失败");
    std::fs::create_dir(root.path().join("docs")).expect("创建 backing 子目录失败");
    let expected = root.path().join("docs/report.pdf");
    std::fs::write(&expected, b"placeholder").expect("创建 backing 文件失败");
    let outside = other.path().join("report.pdf");
    std::fs::write(&outside, b"outside").expect("创建外部文件失败");

    assert_eq!(
        validate_fuse_backing_path(
            root.path(),
            std::path::Path::new("docs/report.pdf"),
            &expected,
        )
        .expect("同一 backing 文件应通过"),
        "docs/report.pdf"
    );
    let error = validate_fuse_backing_path(
        root.path(),
        std::path::Path::new("docs/report.pdf"),
        &outside,
    )
    .expect_err("外部 backing 路径必须拒绝");
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
}

/// 向 FUSE 区分临时网络失败和不可恢复的读写失败。
#[cfg(target_os = "linux")]
#[test]
fn fuse_error_mapping_distinguishes_network_retry_and_io_failure() {
    let network = crate::error::AppError::drive_network();
    assert_eq!(hydration_error_errno(&network), libc::EHOSTUNREACH);

    let throttled = crate::error::AppError::drive_from_status(429, "{}");
    assert_eq!(hydration_error_errno(&throttled), libc::EAGAIN);

    let invalid = crate::error::AppError::generic("invalid");
    assert_eq!(hydration_error_errno(&invalid), libc::EIO);

    assert_eq!(
        hydration_disposition_errno(crate::sync::task_runner::TaskDisposition::WaitingForNetwork),
        libc::EHOSTUNREACH
    );
    assert_eq!(
        hydration_disposition_errno(crate::sync::task_runner::TaskDisposition::Pending),
        libc::EAGAIN
    );
}
