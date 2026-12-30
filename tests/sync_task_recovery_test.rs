//! TaskRunner 远端结果核验恢复的集成测试。

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use petal_link_lib::drive::models::DriveFile;
use petal_link_lib::error::{AppError, AppResult, DriveTransportKind};
use petal_link_lib::sync::task_runner::{
    RemoteVerification, TaskActivityGate, TaskDisposition, TaskExecutionError,
    TaskExecutionOutcome, TaskProgressReporter, TaskRunner, TransferOperations, TransferTask,
};
use petal_link_lib::sync::transfer_state::{TransferErrorKind, TransferOperation, TransferState};
use rusqlite::{params, Connection};

/// 测试时钟的固定当前时间。
const NOW_MS: i64 = 10_000;
/// 远端写入确认后的稳定 fileId。
const FILE_ID: &str = "verified-file-id";
/// 测试任务使用的相对路径。
const RELATIVE_PATH: &str = "contracts/verified.docx";
/// 测试任务使用的文件名。
const FILE_NAME: &str = "verified.docx";
/// 测试任务上传的固定内容。
const FILE_CONTENT: &[u8] = b"data";
/// 上传方向的持久化协议值。
const UPLOAD_DIRECTION: i32 = 0;
/// 首次下载方向的持久化协议值。
const DOWNLOAD_DIRECTION: i32 = 1;
/// 本地改名前的云端对齐路径。
const OLD_RELATIVE_PATH: &str = "contracts/original.docx";
/// 本地改名后的 hydration 目标路径。
const MOVED_RELATIVE_PATH: &str = "contracts/moved.docx";
/// 测试占位与下载身份使用的逻辑 xattr。
const XATTR_FILE_ID: &str = "com.hwcloud.fileId";
const XATTR_STATE: &str = "com.hwcloud.state";
const STATE_PLACEHOLDER: &[u8] = b"placeholder";
const STATE_DOWNLOADED: &[u8] = b"downloaded";

/// 返回固定远端确认结果并记录核验次数。
struct CommittedOperations {
    cloud_file: DriveFile,
    verification_calls: Arc<AtomicUsize>,
    active_activities: Arc<AtomicUsize>,
}

/// 模拟恢复下载已写入内容与状态；可选择模拟 fileId xattr 补写失败。
struct RecoveredDownloadOperations {
    write_file_id: bool,
}

/// 模拟远端已返回结果，但本地 fileId xattr 尚未可靠落盘。
struct DeferredUploadIdentityOperations {
    execute_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl TransferOperations for RecoveredDownloadOperations {
    async fn execute(
        &self,
        task: &TransferTask,
        _progress: &TaskProgressReporter,
    ) -> Result<TaskExecutionOutcome, TaskExecutionError> {
        let local_path = Path::new(task.local_path.as_deref().expect("下载任务缺少绝对路径"));
        std::fs::write(local_path, FILE_CONTENT).map_err(AppError::from)?;
        petal_link_lib::platform::xattr::set(local_path, XATTR_STATE, STATE_DOWNLOADED)
            .map_err(AppError::from)?;
        if self.write_file_id {
            petal_link_lib::platform::xattr::set(local_path, XATTR_FILE_ID, FILE_ID.as_bytes())
                .map_err(AppError::from)?;
        } else {
            let _ = petal_link_lib::platform::xattr::remove(local_path, XATTR_FILE_ID);
        }
        Ok(TaskExecutionOutcome::default())
    }
}

#[async_trait]
impl TransferOperations for DeferredUploadIdentityOperations {
    async fn execute(
        &self,
        _task: &TransferTask,
        _progress: &TaskProgressReporter,
    ) -> Result<TaskExecutionOutcome, TaskExecutionError> {
        self.execute_calls.fetch_add(1, Ordering::SeqCst);
        Ok(TaskExecutionOutcome {
            cloud_file: Some(committed_cloud_file()),
            disposition: TaskDisposition::VerifyingRemote,
        })
    }
}

#[async_trait]
impl TransferOperations for CommittedOperations {
    /// 恢复核验用例不允许重新执行远端写入。
    async fn execute(
        &self,
        _task: &TransferTask,
        _progress: &TaskProgressReporter,
    ) -> Result<TaskExecutionOutcome, TaskExecutionError> {
        Err(TaskExecutionError::App(AppError::generic(
            "恢复核验不应重新执行远端写入",
        )))
    }

    /// 返回已提交结果，并确认远端 GET 期间持有路径许可。
    async fn verify_remote(&self, _task: &TransferTask) -> AppResult<RemoteVerification> {
        self.verification_calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(self.active_activities.load(Ordering::SeqCst), 1);
        Ok(RemoteVerification::Committed(self.cloud_file.clone()))
    }
}

/// 统计任务路径许可的获取次数与当前持有数量。
struct CountingActivityGate {
    active_activities: Arc<AtomicUsize>,
    begin_calls: Arc<AtomicUsize>,
}

/// 第二次准入失败，用于验证单任务错误不会丢弃先前恢复结果。
struct RejectSecondActivityGate {
    active_activities: Arc<AtomicUsize>,
    begin_calls: Arc<AtomicUsize>,
}

impl TaskActivityGate for RejectSecondActivityGate {
    /// 首个任务正常获取许可，后续任务模拟并发排他路径冲突。
    fn begin(&self, relative_path: Option<&str>) -> AppResult<Box<dyn Send>> {
        assert_eq!(relative_path, Some(RELATIVE_PATH));
        let call = self.begin_calls.fetch_add(1, Ordering::SeqCst);
        if call > 0 {
            return Err(AppError::generic("模拟第二个任务路径许可失败"));
        }
        self.active_activities.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(ActivityLease {
            active_activities: self.active_activities.clone(),
        }))
    }
}

impl TaskActivityGate for CountingActivityGate {
    /// 获取许可时增加活动计数，guard 释放时自动减少。
    fn begin(&self, relative_path: Option<&str>) -> AppResult<Box<dyn Send>> {
        assert_eq!(relative_path, Some(RELATIVE_PATH));
        self.begin_calls.fetch_add(1, Ordering::SeqCst);
        self.active_activities.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(ActivityLease {
            active_activities: self.active_activities.clone(),
        }))
    }
}

/// 离开恢复临界区时释放测试活动计数。
struct ActivityLease {
    active_activities: Arc<AtomicUsize>,
}

impl Drop for ActivityLease {
    /// 保证每次成功获取的许可只释放一次。
    fn drop(&mut self) {
        let previous = self.active_activities.fetch_sub(1, Ordering::SeqCst);
        assert_eq!(previous, 1);
    }
}

/// 创建恢复流程所需的最小临时数据库。
fn open_database(path: &Path) -> Arc<Mutex<Connection>> {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "
            CREATE TABLE sync_items (
                file_id TEXT NOT NULL,
                local_path TEXT NOT NULL,
                parent_folder_id TEXT,
                name TEXT NOT NULL,
                is_folder INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0,
                local_size INTEGER,
                sha256 TEXT,
                local_mtime INTEGER,
                cloud_edited_time INTEGER,
                last_sync_time INTEGER,
                status INTEGER NOT NULL DEFAULT 0,
                error_message TEXT,
                PRIMARY KEY (file_id, local_path)
            );
            CREATE TABLE transfer_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                direction INTEGER NOT NULL,
                file_id TEXT,
                local_path TEXT,
                name TEXT NOT NULL,
                total_size INTEGER NOT NULL DEFAULT 0,
                transferred INTEGER NOT NULL DEFAULT 0,
                state INTEGER NOT NULL DEFAULT 0,
                error_message TEXT,
                created_at INTEGER NOT NULL,
                finished_at INTEGER,
                server_id TEXT,
                upload_id TEXT,
                resume_offset INTEGER NOT NULL DEFAULT 0,
                session_url TEXT,
                relative_path TEXT,
                parent_file_id TEXT,
                operation INTEGER,
                source_mtime INTEGER,
                source_size INTEGER,
                expected_cloud_edited_time INTEGER,
                attempt_count INTEGER NOT NULL DEFAULT 0,
                verify_attempt_count INTEGER NOT NULL DEFAULT 0,
                next_retry_at INTEGER,
                error_kind INTEGER,
                remote_result_file_id TEXT,
                state_revision INTEGER NOT NULL DEFAULT 0
            );
            ",
        )
        .unwrap();
    Arc::new(Mutex::new(connection))
}

/// 创建与本地源快照一致的 VerifyingRemote 更新任务。
fn verifying_task(local_path: &Path, next_retry_at: i64) -> TransferTask {
    let metadata = std::fs::metadata(local_path).unwrap();
    let source_mtime = metadata
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    TransferTask {
        id: 0,
        direction: UPLOAD_DIRECTION,
        file_id: Some(FILE_ID.to_string()),
        local_path: Some(local_path.to_str().unwrap().to_string()),
        name: FILE_NAME.to_string(),
        total_size: FILE_CONTENT.len() as i64,
        transferred: FILE_CONTENT.len() as i64,
        state: i32::from(TransferState::VerifyingRemote),
        error_message: Some("远端响应不确定".to_string()),
        created_at: 1,
        finished_at: None,
        server_id: None,
        upload_id: None,
        resume_offset: 0,
        session_url: None,
        relative_path: Some(RELATIVE_PATH.to_string()),
        parent_file_id: Some("contracts-folder-id".to_string()),
        operation: Some(i32::from(TransferOperation::Update)),
        source_mtime: Some(source_mtime),
        source_size: Some(FILE_CONTENT.len() as i64),
        expected_cloud_edited_time: Some(2_000),
        attempt_count: 1,
        verify_attempt_count: 0,
        next_retry_at: Some(next_retry_at),
        error_kind: Some(i32::from(TransferErrorKind::RemoteAmbiguous)),
        remote_result_file_id: Some(FILE_ID.to_string()),
        state_revision: 0,
    }
}

/// 插入完整任务合同并返回持久化 ID。
fn insert_task(connection: &Connection, task: &TransferTask) -> i64 {
    connection
        .execute(
            "INSERT INTO transfer_queue (
                direction, file_id, local_path, name, total_size, transferred, state,
                error_message, created_at, finished_at, server_id, upload_id, resume_offset,
                session_url, relative_path, parent_file_id, operation, source_mtime,
                source_size, expected_cloud_edited_time, attempt_count, next_retry_at,
                error_kind, remote_result_file_id, state_revision
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25
             )",
            params![
                task.direction,
                task.file_id,
                task.local_path,
                task.name,
                task.total_size,
                task.transferred,
                task.state,
                task.error_message,
                task.created_at,
                task.finished_at,
                task.server_id,
                task.upload_id,
                task.resume_offset,
                task.session_url,
                task.relative_path,
                task.parent_file_id,
                task.operation,
                task.source_mtime,
                task.source_size,
                task.expected_cloud_edited_time,
                task.attempt_count,
                task.next_retry_at,
                task.error_kind,
                task.remote_result_file_id,
                task.state_revision,
            ],
        )
        .unwrap();
    connection.last_insert_rowid()
}

/// 插入一条云端对齐同步基线。
fn insert_sync_baseline(connection: &Connection, relative_path: &str) {
    connection
        .execute(
            "INSERT INTO sync_items (
                file_id, local_path, parent_folder_id, name, is_folder, size, local_size,
                sha256, local_mtime, cloud_edited_time, last_sync_time, status, error_message
             ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, NULL, ?7, ?8, ?9, 0, NULL)",
            params![
                FILE_ID,
                relative_path,
                "contracts-folder-id",
                "original.docx",
                FILE_CONTENT.len() as i64,
                FILE_CONTENT.len() as i64,
                1_000_i64,
                2_000_i64,
                3_000_i64,
            ],
        )
        .unwrap();
}

/// 创建一次进程中断的占位下载任务。
fn running_moved_download_task(local_path: &Path) -> TransferTask {
    TransferTask {
        id: 0,
        direction: DOWNLOAD_DIRECTION,
        file_id: Some(FILE_ID.to_string()),
        local_path: Some(local_path.to_str().unwrap().to_string()),
        name: "moved.docx".to_string(),
        total_size: FILE_CONTENT.len() as i64,
        transferred: 0,
        state: i32::from(TransferState::Running),
        error_message: None,
        created_at: 1,
        finished_at: None,
        server_id: None,
        upload_id: None,
        resume_offset: 0,
        session_url: None,
        relative_path: Some(MOVED_RELATIVE_PATH.to_string()),
        parent_file_id: Some("contracts-folder-id".to_string()),
        operation: Some(i32::from(TransferOperation::Download)),
        source_mtime: None,
        source_size: None,
        expected_cloud_edited_time: Some(2_000),
        attempt_count: 0,
        verify_attempt_count: 0,
        next_retry_at: None,
        error_kind: None,
        remote_result_file_id: None,
        state_revision: 0,
    }
}

/// 创建改名后的占位目标，并按需保留其稳定 fileId。
fn create_moved_placeholder(mount_root: &Path, with_file_id: bool) -> std::path::PathBuf {
    let local_path = mount_root.join(MOVED_RELATIVE_PATH);
    std::fs::create_dir_all(local_path.parent().unwrap()).unwrap();
    std::fs::write(&local_path, b"").unwrap();
    petal_link_lib::platform::xattr::set(&local_path, XATTR_STATE, STATE_PLACEHOLDER).unwrap();
    if with_file_id {
        petal_link_lib::platform::xattr::set(&local_path, XATTR_FILE_ID, FILE_ID.as_bytes())
            .unwrap();
    }
    local_path
}

/// 构造下载恢复 runner。
fn recovered_download_runner(
    database: Arc<Mutex<Connection>>,
    mount_root: std::path::PathBuf,
    write_file_id: bool,
) -> TaskRunner {
    TaskRunner::new_with_clock(
        database,
        mount_root,
        Arc::new(RecoveredDownloadOperations { write_file_id }),
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    )
}

/// 构造核验后可安全结算的完整远端元数据。
fn committed_cloud_file() -> DriveFile {
    DriveFile {
        id: FILE_ID.to_string(),
        name: FILE_NAME.to_string(),
        size: FILE_CONTENT.len() as i64,
        parent_folder: Some(vec!["contracts-folder-id".to_string()]),
        edited_time: chrono::DateTime::from_timestamp_millis(4_000),
        ..Default::default()
    }
}

/// 创建测试文件并返回挂载根与文件绝对路径。
fn create_local_source(temp: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let mount_root = temp.path().join("mount");
    let local_path = mount_root.join(RELATIVE_PATH);
    std::fs::create_dir_all(local_path.parent().unwrap()).unwrap();
    std::fs::write(&local_path, FILE_CONTENT).unwrap();
    (mount_root, local_path)
}

/// fileId xattr 补写未完成时必须保存远端 ID 并阻止同一上传被再次执行。
#[tokio::test]
async fn deferred_upload_identity_enters_verifying_and_deduplicates_reenqueue() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let mut pending = verifying_task(&local_path, NOW_MS);
    pending.state = i32::from(TransferState::Pending);
    pending.error_message = None;
    pending.error_kind = None;
    pending.next_retry_at = None;
    pending.remote_result_file_id = None;
    pending.attempt_count = 0;
    let execute_calls = Arc::new(AtomicUsize::new(0));
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        Arc::new(DeferredUploadIdentityOperations {
            execute_calls: execute_calls.clone(),
        }),
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    );

    let first = runner.enqueue_and_run(pending.clone()).await.unwrap();
    assert_eq!(first.outcome.disposition, TaskDisposition::VerifyingRemote);
    assert_eq!(execute_calls.load(Ordering::SeqCst), 1);
    let persisted: (i32, Option<String>, Option<i64>) = {
        let connection = database.lock();
        connection
            .query_row(
                "SELECT state, remote_result_file_id, next_retry_at
                 FROM transfer_queue WHERE id=?1",
                [first.task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(persisted.0, i32::from(TransferState::VerifyingRemote));
    assert_eq!(persisted.1.as_deref(), Some(FILE_ID));
    assert_eq!(persisted.2, Some(NOW_MS + 3_000));

    let second = runner.enqueue_and_run(pending).await.unwrap();
    assert_eq!(second.task_id, first.task_id);
    assert_eq!(second.outcome.disposition, TaskDisposition::VerifyingRemote);
    assert_eq!(
        execute_calls.load(Ordering::SeqCst),
        1,
        "远端已有结果的上传不得重复执行"
    );
}

/// 启动恢复下载也必须完成目标 hydration，但保留旧云端路径基线等待 MoveInCloud。
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn recovered_moved_download_completes_without_rekeying_cloud_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let mount_root = temp.path().join("mount");
    let moved_path = create_moved_placeholder(&mount_root, true);
    let old_path = mount_root.join(OLD_RELATIVE_PATH);
    std::fs::write(&old_path, b"replacement").unwrap();
    petal_link_lib::platform::xattr::set(&old_path, XATTR_FILE_ID, b"replacement-file").unwrap();
    let database = open_database(&temp.path().join("state.db"));
    insert_sync_baseline(&database.lock(), OLD_RELATIVE_PATH);
    let task_id = insert_task(&database.lock(), &running_moved_download_task(&moved_path));
    let runner = recovered_download_runner(database.clone(), mount_root, true);

    let summary = runner.recover_startup().await.unwrap();

    assert_eq!(summary.completed, 1);
    assert_eq!(summary.failed, 0);
    assert_eq!(std::fs::read(&moved_path).unwrap(), FILE_CONTENT);
    assert_eq!(
        petal_link_lib::platform::xattr::get(&moved_path, XATTR_STATE).unwrap(),
        Some(STATE_DOWNLOADED.to_vec())
    );
    assert_eq!(
        petal_link_lib::platform::xattr::get(&moved_path, XATTR_FILE_ID).unwrap(),
        Some(FILE_ID.as_bytes().to_vec())
    );
    let connection = database.lock();
    let task: (i32, i64, Option<String>) = connection
        .query_row(
            "SELECT state, transferred, remote_result_file_id
             FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(task.0, i32::from(TransferState::Completed));
    assert_eq!(task.1, FILE_CONTENT.len() as i64);
    assert_eq!(task.2.as_deref(), Some(FILE_ID));
    let baselines = connection
        .prepare(
            "SELECT local_path, name, local_size, local_mtime, cloud_edited_time, last_sync_time
             FROM sync_items WHERE file_id=?1 ORDER BY local_path",
        )
        .unwrap()
        .query_map([FILE_ID], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<i64>>(5)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        baselines,
        vec![(
            OLD_RELATIVE_PATH.to_string(),
            "original.docx".to_string(),
            Some(FILE_CONTENT.len() as i64),
            Some(1_000),
            Some(2_000),
            Some(3_000),
        )]
    );
}

/// 旧路径重新出现同一 fileId 时是复制歧义，下载产物不得生成第二条同步基线。
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn recovered_moved_download_refuses_ambiguous_copy_settlement() {
    let temp = tempfile::tempdir().unwrap();
    let mount_root = temp.path().join("mount");
    let moved_path = create_moved_placeholder(&mount_root, true);
    let old_path = mount_root.join(OLD_RELATIVE_PATH);
    std::fs::write(&old_path, b"original").unwrap();
    petal_link_lib::platform::xattr::set(&old_path, XATTR_FILE_ID, FILE_ID.as_bytes()).unwrap();
    let database = open_database(&temp.path().join("state.db"));
    insert_sync_baseline(&database.lock(), OLD_RELATIVE_PATH);
    let task_id = insert_task(&database.lock(), &running_moved_download_task(&moved_path));
    let runner = recovered_download_runner(database.clone(), mount_root, true);

    let summary = runner.recover_startup().await.unwrap();

    assert_eq!(summary.completed, 0);
    assert_eq!(summary.failed, 1);
    let connection = database.lock();
    let state: i32 = connection
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, i32::from(TransferState::RestartRequired));
    let paths = connection
        .prepare("SELECT local_path FROM sync_items WHERE file_id=?1 ORDER BY local_path")
        .unwrap()
        .query_map([FILE_ID], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(paths, vec![OLD_RELATIVE_PATH.to_string()]);
}

/// 下载后缺少稳定目标身份时不能仅凭路径不同跳过常规基线结算。
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn recovered_download_without_move_identity_does_not_add_new_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let mount_root = temp.path().join("mount");
    let moved_path = create_moved_placeholder(&mount_root, false);
    let database = open_database(&temp.path().join("state.db"));
    insert_sync_baseline(&database.lock(), OLD_RELATIVE_PATH);
    let task_id = insert_task(&database.lock(), &running_moved_download_task(&moved_path));
    let runner = recovered_download_runner(database.clone(), mount_root, false);

    let summary = runner.recover_startup().await.unwrap();

    assert_eq!(summary.completed, 0);
    assert_eq!(summary.failed, 1);
    let connection = database.lock();
    let state: i32 = connection
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, i32::from(TransferState::RestartRequired));
    let paths = connection
        .prepare("SELECT local_path FROM sync_items WHERE file_id=?1 ORDER BY local_path")
        .unwrap()
        .query_map([FILE_ID], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(paths, vec![OLD_RELATIVE_PATH.to_string()]);
}

/// 已损坏的重复 fileId 基线必须阻止结算，不能再扩展为第三条路径。
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn recovered_download_does_not_expand_duplicate_file_id_baselines() {
    let temp = tempfile::tempdir().unwrap();
    let mount_root = temp.path().join("mount");
    let moved_path = create_moved_placeholder(&mount_root, true);
    let database = open_database(&temp.path().join("state.db"));
    insert_sync_baseline(&database.lock(), OLD_RELATIVE_PATH);
    insert_sync_baseline(&database.lock(), "contracts/duplicate.docx");
    let task_id = insert_task(&database.lock(), &running_moved_download_task(&moved_path));
    let runner = recovered_download_runner(database.clone(), mount_root, true);

    let summary = runner.recover_startup().await.unwrap();

    assert_eq!(summary.completed, 0);
    assert_eq!(summary.failed, 1);
    let connection = database.lock();
    let state: i32 = connection
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, i32::from(TransferState::RestartRequired));
    let paths = connection
        .prepare("SELECT local_path FROM sync_items WHERE file_id=?1 ORDER BY local_path")
        .unwrap()
        .query_map([FILE_ID], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        paths,
        vec![
            "contracts/duplicate.docx".to_string(),
            OLD_RELATIVE_PATH.to_string(),
        ]
    );
}

/// 尚未到达 next_retry_at 时不得占用路径许可或发起远端核验。
#[tokio::test]
async fn future_verification_deadline_skips_remote_check() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let task_id = insert_task(&database.lock(), &verifying_task(&local_path, NOW_MS + 1));
    let active_activities = Arc::new(AtomicUsize::new(0));
    let begin_calls = Arc::new(AtomicUsize::new(0));
    let verification_calls = Arc::new(AtomicUsize::new(0));
    let operations = Arc::new(CommittedOperations {
        cloud_file: committed_cloud_file(),
        verification_calls: verification_calls.clone(),
        active_activities: active_activities.clone(),
    });
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    );
    runner.set_activity_gate(Arc::new(CountingActivityGate {
        active_activities: active_activities.clone(),
        begin_calls: begin_calls.clone(),
    }));

    let summary = runner.resume_verifying().await.unwrap();

    assert_eq!(summary.completed, 0);
    assert!(summary.recovered_cloud_files.is_empty());
    assert_eq!(verification_calls.load(Ordering::SeqCst), 0);
    assert_eq!(begin_calls.load(Ordering::SeqCst), 0);
    assert_eq!(active_activities.load(Ordering::SeqCst), 0);
    let persisted: (i32, Option<i64>, i64) = database
        .lock()
        .query_row(
            "SELECT state, next_retry_at, state_revision FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(persisted.0, i32::from(TransferState::VerifyingRemote));
    assert_eq!(persisted.1, Some(NOW_MS + 1));
    assert_eq!(persisted.2, 0);
}

/// 首轮错过 deadline 的任务在后续恢复入口中必须无需状态通知即可完成核验。
#[tokio::test]
async fn overdue_verification_progresses_on_next_recovery_pass() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let task_id = insert_task(&database.lock(), &verifying_task(&local_path, NOW_MS + 1));
    let active_activities = Arc::new(AtomicUsize::new(0));
    let begin_calls = Arc::new(AtomicUsize::new(0));
    let verification_calls = Arc::new(AtomicUsize::new(0));
    let operations = Arc::new(CommittedOperations {
        cloud_file: committed_cloud_file(),
        verification_calls: verification_calls.clone(),
        active_activities: active_activities.clone(),
    });
    let clock = Arc::new(AtomicI64::new(NOW_MS));
    let runner_clock = clock.clone();
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(move || runner_clock.load(Ordering::SeqCst)),
    );
    runner.set_activity_gate(Arc::new(CountingActivityGate {
        active_activities: active_activities.clone(),
        begin_calls: begin_calls.clone(),
    }));

    let first = runner.resume_verifying().await.unwrap();
    clock.store(NOW_MS + 1, Ordering::SeqCst);
    let second = runner.resume_verifying().await.unwrap();

    assert_eq!(first.completed, 0);
    assert_eq!(second.completed, 1);
    assert_eq!(verification_calls.load(Ordering::SeqCst), 1);
    assert_eq!(begin_calls.load(Ordering::SeqCst), 1);
    assert_eq!(active_activities.load(Ordering::SeqCst), 0);
    let state: i32 = database
        .lock()
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, i32::from(TransferState::Completed));
}

/// 同一恢复周期处理中跨过后续任务 deadline 时，后续任务必须在本轮继续核验。
#[tokio::test]
async fn verification_rechecks_clock_for_each_task() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let mut first_task = verifying_task(&local_path, NOW_MS);
    first_task.created_at = 2;
    let first_task_id = insert_task(&database.lock(), &first_task);
    let mut second_task = verifying_task(&local_path, NOW_MS + 1);
    second_task.created_at = 1;
    let second_task_id = insert_task(&database.lock(), &second_task);
    let active_activities = Arc::new(AtomicUsize::new(0));
    let begin_calls = Arc::new(AtomicUsize::new(0));
    let verification_calls = Arc::new(AtomicUsize::new(0));
    let operations = Arc::new(CommittedOperations {
        cloud_file: committed_cloud_file(),
        verification_calls: verification_calls.clone(),
        active_activities: active_activities.clone(),
    });
    let clock = Arc::new(AtomicI64::new(NOW_MS));
    let runner_clock = clock.clone();
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(move || runner_clock.fetch_add(1, Ordering::SeqCst)),
    );
    runner.set_activity_gate(Arc::new(CountingActivityGate {
        active_activities: active_activities.clone(),
        begin_calls: begin_calls.clone(),
    }));

    let summary = runner.resume_verifying().await.unwrap();

    assert_eq!(summary.completed, 2);
    assert_eq!(summary.recovered_cloud_files.len(), 2);
    assert_eq!(verification_calls.load(Ordering::SeqCst), 2);
    assert_eq!(begin_calls.load(Ordering::SeqCst), 2);
    assert_eq!(active_activities.load(Ordering::SeqCst), 0);
    let connection = database.lock();
    for task_id in [first_task_id, second_task_id] {
        let state: i32 = connection
            .query_row(
                "SELECT state FROM transfer_queue WHERE id=?1",
                [task_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, i32::from(TransferState::Completed));
    }
}

/// 到期且远端已提交时，任务与同步基线必须在路径许可内原子结算并返回云端结果。
#[tokio::test]
async fn due_committed_verification_settles_while_activity_is_held() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let task_id = insert_task(&database.lock(), &verifying_task(&local_path, NOW_MS));
    let active_activities = Arc::new(AtomicUsize::new(0));
    let begin_calls = Arc::new(AtomicUsize::new(0));
    let verification_calls = Arc::new(AtomicUsize::new(0));
    let state_sink_calls = Arc::new(AtomicUsize::new(0));
    let settled_while_active = Arc::new(AtomicBool::new(false));
    let sink_database = database.clone();
    let sink_active_activities = active_activities.clone();
    let sink_state_calls = state_sink_calls.clone();
    let sink_settled_while_active = settled_while_active.clone();
    let state_sink = Arc::new(move || {
        sink_state_calls.fetch_add(1, Ordering::SeqCst);
        let connection = sink_database.lock();
        let task_state: i32 = connection
            .query_row(
                "SELECT state FROM transfer_queue WHERE id=?1",
                [task_id],
                |row| row.get(0),
            )
            .map_err(|error| AppError::generic(format!("状态发布读取任务失败：{error}")))?;
        let baseline: (String, Option<i64>) = connection
            .query_row(
                "SELECT local_path, cloud_edited_time FROM sync_items WHERE file_id=?1",
                [FILE_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| AppError::generic(format!("状态发布读取同步基线失败：{error}")))?;
        if sink_active_activities.load(Ordering::SeqCst) == 1
            && task_state == i32::from(TransferState::Completed)
            && baseline.0 == RELATIVE_PATH
            && baseline.1 == Some(4_000)
        {
            sink_settled_while_active.store(true, Ordering::SeqCst);
        }
        Ok(())
    });
    let cloud_file = committed_cloud_file();
    let operations = Arc::new(CommittedOperations {
        cloud_file: cloud_file.clone(),
        verification_calls: verification_calls.clone(),
        active_activities: active_activities.clone(),
    });
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        state_sink,
        None,
        Arc::new(|| NOW_MS),
    );
    runner.set_activity_gate(Arc::new(CountingActivityGate {
        active_activities: active_activities.clone(),
        begin_calls: begin_calls.clone(),
    }));

    let summary = runner.resume_verifying().await.unwrap();

    assert_eq!(summary.completed, 1);
    assert_eq!(summary.recovered_cloud_files.len(), 1);
    assert_eq!(
        summary.recovered_cloud_files[0].relative_path,
        RELATIVE_PATH
    );
    assert_eq!(summary.recovered_cloud_files[0].file.id, cloud_file.id);
    assert_eq!(
        summary.recovered_cloud_files[0]
            .file
            .edited_time
            .map(|time| time.timestamp_millis()),
        Some(4_000)
    );
    assert_eq!(verification_calls.load(Ordering::SeqCst), 1);
    assert_eq!(begin_calls.load(Ordering::SeqCst), 1);
    assert!(state_sink_calls.load(Ordering::SeqCst) >= 1);
    assert!(settled_while_active.load(Ordering::SeqCst));
    assert_eq!(active_activities.load(Ordering::SeqCst), 0);
    let connection = database.lock();
    let persisted: (i32, i64, Option<i64>) = connection
        .query_row(
            "SELECT state, transferred, next_retry_at FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(persisted.0, i32::from(TransferState::Completed));
    assert_eq!(persisted.1, FILE_CONTENT.len() as i64);
    assert_eq!(persisted.2, None);
    let baseline: (String, String, Option<i64>, Option<i64>) = connection
        .query_row(
            "SELECT local_path, name, local_size, cloud_edited_time
             FROM sync_items WHERE file_id=?1",
            [FILE_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(baseline.0, RELATIVE_PATH);
    assert_eq!(baseline.1, FILE_NAME);
    assert_eq!(baseline.2, Some(FILE_CONTENT.len() as i64));
    assert_eq!(baseline.3, Some(4_000));
}

/// 后续任务准入失败时，先前已完成的任务及其云端结果仍必须返回给 checkpoint 提交方。
#[tokio::test]
async fn later_activity_failure_preserves_completed_recovery_summary() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let mut first_task = verifying_task(&local_path, NOW_MS);
    first_task.created_at = 2;
    let first_task_id = insert_task(&database.lock(), &first_task);
    let mut second_task = verifying_task(&local_path, NOW_MS);
    second_task.created_at = 1;
    let second_task_id = insert_task(&database.lock(), &second_task);
    let active_activities = Arc::new(AtomicUsize::new(0));
    let begin_calls = Arc::new(AtomicUsize::new(0));
    let verification_calls = Arc::new(AtomicUsize::new(0));
    let operations = Arc::new(CommittedOperations {
        cloud_file: committed_cloud_file(),
        verification_calls: verification_calls.clone(),
        active_activities: active_activities.clone(),
    });
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    );
    runner.set_activity_gate(Arc::new(RejectSecondActivityGate {
        active_activities: active_activities.clone(),
        begin_calls: begin_calls.clone(),
    }));

    let summary = runner.resume_verifying().await.unwrap();

    assert_eq!(summary.completed, 1);
    assert_eq!(summary.recovered_cloud_files.len(), 1);
    assert_eq!(verification_calls.load(Ordering::SeqCst), 1);
    assert_eq!(begin_calls.load(Ordering::SeqCst), 2);
    assert_eq!(active_activities.load(Ordering::SeqCst), 0);
    let connection = database.lock();
    let first_state: i32 = connection
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [first_task_id],
            |row| row.get(0),
        )
        .unwrap();
    let second_state: i32 = connection
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [second_task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first_state, i32::from(TransferState::Completed));
    assert_eq!(second_state, i32::from(TransferState::VerifyingRemote));
}

/// 创建等待执行的 Create 上传任务。
fn pending_create_task(local_path: &Path) -> TransferTask {
    let metadata = std::fs::metadata(local_path).unwrap();
    let source_mtime = metadata
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    TransferTask {
        id: 0,
        direction: UPLOAD_DIRECTION,
        file_id: None,
        local_path: Some(local_path.to_str().unwrap().to_string()),
        name: FILE_NAME.to_string(),
        total_size: FILE_CONTENT.len() as i64,
        transferred: 0,
        state: i32::from(TransferState::Pending),
        error_message: None,
        created_at: 1,
        finished_at: None,
        server_id: None,
        upload_id: None,
        resume_offset: 0,
        session_url: None,
        relative_path: Some(RELATIVE_PATH.to_string()),
        parent_file_id: Some("contracts-folder-id".to_string()),
        operation: Some(i32::from(TransferOperation::Create)),
        source_mtime: Some(source_mtime),
        source_size: Some(FILE_CONTENT.len() as i64),
        expected_cloud_edited_time: None,
        attempt_count: 0,
        verify_attempt_count: 0,
        next_retry_at: None,
        error_kind: None,
        remote_result_file_id: None,
        state_revision: 0,
    }
}

/// 执行时始终返回固定错误的操作集，用于失败结算测试。
struct FailingOperations {
    error: AppError,
}

#[async_trait]
impl TransferOperations for FailingOperations {
    /// 模拟执行期失败，错误按任务结算层分类决定去向。
    async fn execute(
        &self,
        _task: &TransferTask,
        _progress: &TaskProgressReporter,
    ) -> Result<TaskExecutionOutcome, TaskExecutionError> {
        Err(TaskExecutionError::App(self.error.clone()))
    }
}

/// 终态失败的上传任务必须触发一次用户通知，且持久状态为 Failed。
#[tokio::test]
async fn permanent_upload_failure_notifies_user_once() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let task_id = insert_task(&database.lock(), &pending_create_task(&local_path));
    // Generic 错误分类为永久失败，结算状态为 Failed。
    let operations = Arc::new(FailingOperations {
        error: AppError::generic("源文件校验永久失败"),
    });
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    );
    let notifications: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = notifications.clone();
    runner.set_upload_failed_notifier(Arc::new(move |task, user_message| {
        recorded
            .lock()
            .push((task.name.clone(), user_message.to_string()));
    }));

    // 终态失败以 Err 返回调用方。
    let result = runner.run(task_id).await;

    assert!(result.is_err());
    let recorded = notifications.lock();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, FILE_NAME);
    assert!(recorded[0].1.contains("源文件校验永久失败"));
    drop(recorded);
    let persisted: i32 = database
        .lock()
        .query_row(
            "SELECT state FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(persisted, i32::from(TransferState::Failed));
}

/// 响应丢失的不确定写入必须结算为 VerifyingRemote 静默等待核验，不得触发失败通知。
#[tokio::test]
async fn ambiguous_upload_error_settles_without_failure_notification() {
    let temp = tempfile::tempdir().unwrap();
    let (mount_root, local_path) = create_local_source(&temp);
    let database = open_database(&temp.path().join("state.db"));
    let task_id = insert_task(&database.lock(), &pending_create_task(&local_path));
    // Decode + 写请求可能已到达服务端 → RemoteAmbiguous → VerifyingRemote。
    let operations = Arc::new(FailingOperations {
        error: AppError::drive_transport_with_submission(DriveTransportKind::Decode, true, false),
    });
    let runner = TaskRunner::new_with_clock(
        database.clone(),
        mount_root,
        operations,
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    );
    let notifications: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = notifications.clone();
    runner.set_upload_failed_notifier(Arc::new(move |task, user_message| {
        recorded
            .lock()
            .push((task.name.clone(), user_message.to_string()));
    }));

    let outcome = runner.run(task_id).await.unwrap();

    assert_eq!(outcome.disposition, TaskDisposition::VerifyingRemote);
    assert!(notifications.lock().is_empty());
    let persisted: (i32, Option<i32>) = database
        .lock()
        .query_row(
            "SELECT state, error_kind FROM transfer_queue WHERE id=?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(persisted.0, i32::from(TransferState::VerifyingRemote));
    assert_eq!(
        persisted.1,
        Some(i32::from(TransferErrorKind::RemoteAmbiguous))
    );
}

/// 旧版下载会把点击时已经修改过的 108 B 文件记作合法目标，恢复必须再查 51 B 基线。
#[tokio::test]
async fn interrupted_update_cannot_overwrite_preexisting_local_edits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("mount");
    let path = root.join(MOVED_RELATIVE_PATH);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, [7; 108]).unwrap();
    let db = open_database(&temp.path().join("state.db"));
    insert_sync_baseline(&db.lock(), MOVED_RELATIVE_PATH);
    db.lock()
        .execute("UPDATE sync_items SET local_size=51,size=51", [])
        .unwrap();

    // 构造与当前本地文件完全匹配、与成功基线不符的旧下载快照。
    let mut task = running_moved_download_task(&path);
    task.direction = 3;
    task.operation = Some(TransferOperation::DownloadUpdate.into());
    task.source_size = Some(108);
    task.source_mtime =
        petal_link_lib::core::fs_meta::metadata_mtime_ms(&std::fs::metadata(&path).unwrap());
    task.total_size = 51;
    let id = insert_task(&db.lock(), &task);
    let runner = recovered_download_runner(db.clone(), root, true);
    let summary = runner.recover_startup().await.unwrap();
    assert_eq!(summary.failed, 1);
    assert_eq!(std::fs::read(&path).unwrap(), [7; 108]);
    let state: i32 = db
        .lock()
        .query_row("SELECT state FROM transfer_queue WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(state, i32::from(TransferState::RestartRequired));
    let reason = runner.enqueue_retry(id).await.unwrap_err().to_string();
    assert!(reason.contains("未同步修改"), "{reason}");
    assert_eq!(std::fs::read(&path).unwrap(), [7; 108]);
}

/// 普通下载不能把同路径待上传任务改写成下载。
#[test]
fn download_does_not_replace_pending_upload() {
    let temp = tempfile::tempdir().unwrap();
    let (root, path) = create_local_source(&temp);
    let db = open_database(&temp.path().join("state.db"));
    let runner = recovered_download_runner(db.clone(), root, true);
    let mut task = verifying_task(&path, NOW_MS);
    task.state = TransferState::Pending.into();
    task.remote_result_file_id = None;
    task.error_kind = None;
    task.error_message = None;
    task.next_retry_at = None;
    let id = insert_task(&db.lock(), &task);
    task.direction = 3;
    task.operation = Some(TransferOperation::DownloadUpdate.into());
    let result = runner.enqueue(task).unwrap();
    assert_eq!(result.task_id, id);
    assert_eq!(result.disposition, TaskDisposition::BlockedByActiveIntent);
    let direction: i32 = db
        .lock()
        .query_row(
            "SELECT direction FROM transfer_queue WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(direction, UPLOAD_DIRECTION);
}

/// 每个线程使用独立连接模拟两个进程同时规划同一文件，所有入队者只能观察到同一个任务。
#[test]
fn concurrent_connections_admit_exactly_one_intent() {
    let temp = tempfile::tempdir().unwrap();
    let (root, path) = create_local_source(&temp);
    let database = temp.path().join("state.db");
    let db = open_database(&database);
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut workers = Vec::new();
    for _ in 0..8 {
        let connection = Connection::open(&database).unwrap();
        let runner =
            recovered_download_runner(Arc::new(Mutex::new(connection)), root.clone(), true);
        let task = pending_create_task(&path);
        let start = barrier.clone();
        workers.push(std::thread::spawn(move || {
            start.wait();
            runner.enqueue(task).unwrap().task_id
        }));
    }
    let ids = workers
        .into_iter()
        .map(|w| w.join().unwrap())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 1);
    let count: i64 = db
        .lock()
        .query_row("SELECT count(*) FROM transfer_queue", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

/// 更新下载只拥有旧目标，用户已移动整棵子树时必须释放旧路径而不重建目录。
#[tokio::test]
async fn moved_parent_is_not_recreated_by_an_old_download_or_upload() {
    let temp = tempfile::tempdir().unwrap();
    let (root, path) = create_local_source(&temp);
    let db = open_database(&temp.path().join("state.db"));
    let runner = recovered_download_runner(db.clone(), root.clone(), true);
    let mut task = pending_create_task(&path);
    let old_parent = path.parent().unwrap();
    let new_parent = root.join("新资料");
    std::fs::rename(old_parent, &new_parent).unwrap();
    for operation in [TransferOperation::Create, TransferOperation::DownloadUpdate] {
        if operation == TransferOperation::DownloadUpdate {
            task.direction = 3;
            task.file_id = Some(FILE_ID.into());
            task.expected_cloud_edited_time = Some(2_000);
            task.operation = Some(operation.into());
        }
        let id = insert_task(&db.lock(), &task);
        assert_eq!(
            runner.run_prepared(id, true).await.unwrap().disposition,
            TaskDisposition::RestartRequired
        );
        assert!(!old_parent.exists());
        assert_eq!(
            std::fs::read(new_parent.join(FILE_NAME)).unwrap(),
            FILE_CONTENT
        );
    }
}

/// 下载失效后只允许新的远端版本重规划，原任务不得进入失败屏障或自动重放循环。
#[tokio::test]
async fn expired_download_waits_for_new_intent_without_poisoning_baseline() {
    let temp = tempfile::tempdir().unwrap();
    let (root, path) = create_local_source(&temp);
    let db = open_database(&temp.path().join("state.db"));
    insert_sync_baseline(&db.lock(), RELATIVE_PATH);
    let mut task = pending_create_task(&path);
    task.direction = 3;
    task.operation = Some(TransferOperation::DownloadUpdate.into());
    task.file_id = Some(FILE_ID.into());
    task.expected_cloud_edited_time = Some(3_000);
    db.lock()
        .execute("UPDATE sync_items SET local_mtime=?1", [task.source_mtime])
        .unwrap();
    let runner = TaskRunner::new_with_clock(
        db.clone(),
        root,
        Arc::new(FailingOperations {
            error: AppError::RemoteVersionChanged {
                message: "模拟云端版本在下载前更新".into(),
            },
        }),
        Arc::new(|| true),
        Arc::new(|| Ok(())),
        None,
        Arc::new(|| NOW_MS),
    );
    let id = runner.enqueue(task.clone()).unwrap().task_id;
    assert_eq!(
        runner.run_prepared(id, true).await.unwrap().disposition,
        TaskDisposition::RestartRequired
    );
    let kind: i32 = db
        .lock()
        .query_row(
            "SELECT error_kind FROM transfer_queue WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kind, i32::from(TransferErrorKind::RemoteChanged));
    assert_eq!(
        runner.enqueue(task.clone()).unwrap().disposition,
        TaskDisposition::BlockedByActiveIntent
    );
    let status: i32 = db
        .lock()
        .query_row("SELECT status FROM sync_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, 0);
    task.expected_cloud_edited_time = Some(4_000);
    let fresh = runner.enqueue(task).unwrap();
    assert_eq!(fresh.task_id, id);
    assert_eq!(fresh.disposition, TaskDisposition::Pending);
    assert_eq!(std::fs::read(path).unwrap(), FILE_CONTENT);
}
