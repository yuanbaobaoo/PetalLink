//! 验证 reconciliation 的私有行为与安全边界。

use super::*;
use crate::auth::service::AuthService;
use crate::data::repository::{sync_status, SyncItem};
use crate::drive::changes_api::ChangesApi;
use crate::drive::client::DriveClient;
use crate::drive::files_api::FilesApi;
use crate::drive::models::FileCategory;
use crate::mount::manager::{MountManager, XATTR_FILE_ID};
use crate::sync::state::{SyncAction, SyncActionType};
use crate::sync::status_aggregator::StatusAggregator;
use parking_lot::Mutex;
use rusqlite::Connection;
use std::sync::Arc;

/// 保留与实际基线一致的复合主键以模拟身份冲突。
const SYNC_ITEMS_DDL: &str = "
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
";

/// 在临时挂载和独立内存库中测试引擎内部结算。
fn test_engine(mount_root: &std::path::Path) -> (SyncEngine, Arc<Mutex<Connection>>) {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(SYNC_ITEMS_DDL).unwrap();
    let db = Arc::new(Mutex::new(connection));
    let auth = Arc::new(AuthService::new());
    let client = Arc::new(DriveClient::new(auth));
    let files_api = Arc::new(FilesApi::new(client.clone()));
    let changes_api = Arc::new(ChangesApi::new(client));
    let mut engine = SyncEngine::new(
        files_api,
        changes_api,
        db.clone(),
        Arc::new(StatusAggregator::default()),
        Vec::new(),
        0,
        0,
    );
    engine.set_mount(Arc::new(MountManager::new(mount_root)));
    (engine, db)
}

/// 固定本地与云端版本，便于区分单端和双端修改。
fn sync_item(file_id: &str, path: &str, is_folder: bool) -> SyncItem {
    SyncItem {
        file_id: file_id.into(),
        local_path: path.into(),
        parent_folder_id: None,
        name: path.rsplit('/').next().unwrap().into(),
        is_folder,
        size: if is_folder { 0 } else { 7 },
        local_size: Some(if is_folder { 0 } else { 7 }),
        sha256: (!is_folder).then(|| format!("sha-{file_id}")),
        local_mtime: Some(11),
        cloud_edited_time: Some(22),
        last_sync_time: Some(33),
        status: sync_status::SYNCED,
        error_message: None,
    }
}

/// 核验自愈事务没有残留重复基线。
fn count_rows_by_local_path(db: &Arc<Mutex<Connection>>, path: &str) -> i64 {
    db.lock()
        .query_row(
            "SELECT COUNT(*) FROM sync_items WHERE local_path=?1",
            rusqlite::params![path],
            |row| row.get(0),
        )
        .unwrap()
}

/// 提供稳定的父目录和云端身份，避免访问外部服务。
fn cloud_file(file_id: &str, name: &str, parent_id: &str, is_folder: bool) -> DriveFile {
    DriveFile {
        id: file_id.into(),
        name: name.into(),
        category: if is_folder {
            FileCategory::Folder
        } else {
            FileCategory::Document
        },
        size: if is_folder { 0 } else { 7 },
        parent_folder: Some(vec![parent_id.into()]),
        ..Default::default()
    }
}

/// 验证整棵目录的移动只保留顶层动作。
fn assert_detect_directory_move_collapses_subtree(
    old_root: &str,
    new_root: &str,
    source_parent_id: &str,
    target_parent_id: &str,
) {
    let temp = tempfile::tempdir().unwrap();
    let new_nested = format!("{new_root}/nested");
    let new_file = format!("{new_nested}/note.txt");
    std::fs::create_dir_all(temp.path().join(&new_nested)).unwrap();
    std::fs::write(temp.path().join(&new_file), b"content").unwrap();
    crate::platform::xattr::set(
        &temp.path().join(new_root),
        XATTR_FILE_ID,
        b"folder-root-id",
    )
    .unwrap();

    let (engine, db) = test_engine(temp.path());
    let old_nested = format!("{old_root}/nested");
    let old_file = format!("{old_nested}/note.txt");
    for item in [
        sync_item("folder-root-id", old_root, true),
        sync_item("nested-folder-id", &old_nested, true),
        sync_item("nested-file-id", &old_file, false),
    ] {
        repository::upsert(&db.lock(), &item).unwrap();
    }
    for (path, file) in [
        (
            old_root.to_string(),
            cloud_file(
                "folder-root-id",
                old_root.rsplit('/').next().unwrap(),
                source_parent_id,
                true,
            ),
        ),
        (
            old_nested.clone(),
            cloud_file("nested-folder-id", "nested", "folder-root-id", true),
        ),
        (
            old_file.clone(),
            cloud_file("nested-file-id", "note.txt", "nested-folder-id", false),
        ),
    ] {
        engine.path_to_id_insert(path.clone(), file.id.clone());
        engine.cloud_tree_insert(path, file);
    }
    let target_parent_path = new_root.rsplit_once('/').map(|(parent, _)| parent);
    if let Some(target_parent_path) = target_parent_path {
        engine.path_to_id_insert(target_parent_path.into(), target_parent_id.into());
    }

    let mut actions = vec![
        SyncAction {
            action_type: SyncActionType::CreateFolder,
            relative_path: Some(new_root.into()),
            file_id: None,
            parent_file_id: None,
            local_path: Some(temp.path().join(new_root).to_string_lossy().into_owned()),
            cloud_file: None,
            reason: None,
        },
        SyncAction {
            action_type: SyncActionType::CreateFolder,
            relative_path: Some(new_nested.clone()),
            file_id: None,
            parent_file_id: None,
            local_path: Some(temp.path().join(&new_nested).to_string_lossy().into_owned()),
            cloud_file: None,
            reason: None,
        },
        SyncAction {
            action_type: SyncActionType::Upload,
            relative_path: Some(new_file.clone()),
            file_id: None,
            parent_file_id: None,
            local_path: Some(temp.path().join(&new_file).to_string_lossy().into_owned()),
            cloud_file: None,
            reason: None,
        },
        SyncAction {
            action_type: SyncActionType::DeleteFromCloud,
            relative_path: Some(old_root.into()),
            file_id: Some("folder-root-id".into()),
            parent_file_id: None,
            local_path: None,
            cloud_file: None,
            reason: None,
        },
        SyncAction {
            action_type: SyncActionType::DeleteFromCloud,
            relative_path: Some(old_nested),
            file_id: Some("nested-folder-id".into()),
            parent_file_id: None,
            local_path: None,
            cloud_file: None,
            reason: None,
        },
        SyncAction {
            action_type: SyncActionType::DeleteFromCloud,
            relative_path: Some(old_file),
            file_id: Some("nested-file-id".into()),
            parent_file_id: None,
            local_path: None,
            cloud_file: None,
            reason: None,
        },
    ];

    engine.detect_renames(&mut actions).unwrap();

    assert_eq!(
        actions.len(),
        1,
        "目录根路径变化必须折叠旧/新子树全部派生动作"
    );
    let moved = &actions[0];
    assert_eq!(moved.action_type, SyncActionType::MoveInCloud);
    assert_eq!(moved.relative_path.as_deref(), Some(new_root));
    assert_eq!(moved.file_id.as_deref(), Some("folder-root-id"));
    assert_eq!(moved.parent_file_id.as_deref(), Some(target_parent_id));
    assert!(moved
        .cloud_file
        .as_ref()
        .is_some_and(|file| file.is_folder() && file.id == "folder-root-id"));
}

/// 同一父目录的嵌套目录改名只生成一次根 MoveInCloud。
#[test]
fn detect_same_parent_directory_rename_collapses_entire_subtree() {
    assert_detect_directory_move_collapses_subtree(
        "projects/old",
        "projects/new",
        "projects-id",
        "projects-id",
    );
}

/// 跨父目录移动同样只生成根 MoveInCloud，并解析新 parentFolder。
#[test]
fn detect_cross_parent_directory_move_collapses_entire_subtree() {
    assert_detect_directory_move_collapses_subtree(
        "projects/old",
        "archive/new",
        "projects-id",
        "archive-id",
    );
}

/// 重复 fileId 基线有歧义时必须保留普通本地动作，绝不能任选一路径远端移动。
#[test]
fn detect_directory_move_rejects_duplicate_file_id_baselines() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("new");
    std::fs::create_dir(&target).unwrap();
    crate::platform::xattr::set(&target, XATTR_FILE_ID, b"duplicate-folder-id").unwrap();
    let (engine, db) = test_engine(temp.path());
    repository::upsert(&db.lock(), &sync_item("duplicate-folder-id", "old-a", true)).unwrap();
    repository::upsert(&db.lock(), &sync_item("duplicate-folder-id", "old-b", true)).unwrap();
    engine.cloud_tree_insert(
        "old-a".into(),
        cloud_file("duplicate-folder-id", "old-a", "root", true),
    );
    let mut actions = vec![SyncAction {
        action_type: SyncActionType::CreateFolder,
        relative_path: Some("new".into()),
        file_id: None,
        parent_file_id: None,
        local_path: Some(target.to_string_lossy().into_owned()),
        cloud_file: None,
        reason: None,
    }];

    engine.detect_renames(&mut actions).unwrap();

    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action_type, SyncActionType::CreateFolder);
    assert!(actions[0].file_id.is_none());
}

/// 同路径目录已有不同稳定身份时必须阻断 reconcile，不能覆盖为云端身份。
#[test]
fn reconcile_rejects_directory_with_different_xattr_identity() {
    let temp = tempfile::tempdir().unwrap();
    let local_path = temp.path().join("occupied");
    std::fs::create_dir(&local_path).unwrap();
    crate::platform::xattr::set(&local_path, XATTR_FILE_ID, b"source-folder-id").unwrap();
    let (engine, db) = test_engine(temp.path());
    repository::upsert(
        &db.lock(),
        &sync_item("destination-folder-id", "occupied", true),
    )
    .unwrap();
    engine.cloud_tree_insert(
        "occupied".into(),
        cloud_file("destination-folder-id", "occupied", "root", true),
    );
    let local = HashMap::from([(
        "occupied".into(),
        LocalFileEntry {
            absolute_path: local_path,
            relative_path: "occupied".into(),
            size: 0,
            mtime: 11,
            is_folder: true,
            is_placeholder: false,
        },
    )]);
    let db_snapshot = engine.load_db_snapshot().unwrap();

    let error = engine
        .reconcile_db_records(&local, &db_snapshot, &[])
        .unwrap_err();

    assert!(error.to_string().contains("本地稳定身份不一致"));
    let record = repository::find_by_file_id(&db.lock(), "destination-folder-id")
        .unwrap()
        .unwrap();
    assert_eq!(record.local_path, "occupied");
    assert_eq!(
        crate::platform::xattr::get(&temp.path().join("occupied"), XATTR_FILE_ID)
            .unwrap()
            .as_deref(),
        Some(b"source-folder-id".as_slice()),
        "reconcile 不得覆盖不同目录身份"
    );
}

/// 同路径重复基线（服务器对覆盖上传换发新 fileId 后旧行残留）必须在加载时自愈
/// 收敛，不能拒绝规划导致整个引擎瘫痪。
#[test]
fn load_db_snapshot_heals_duplicate_path_baselines() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    let mut stale = sync_item("old-cloud-id", "docs/manual.pdf", false);
    stale.status = sync_status::CLOUD_ONLY;
    stale.last_sync_time = Some(10);
    let mut fresh = sync_item("new-cloud-id", "docs/manual.pdf", false);
    fresh.status = sync_status::CONFLICT;
    fresh.last_sync_time = Some(20);
    repository::upsert(&db.lock(), &stale).unwrap();
    repository::upsert(&db.lock(), &fresh).unwrap();

    let snapshot = engine.load_db_snapshot().unwrap();

    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot["docs/manual.pdf"].file_id, "new-cloud-id");
    assert!(
        repository::find_by_file_id(&db.lock(), "old-cloud-id")
            .unwrap()
            .is_none(),
        "旧身份残留行必须被自愈清除"
    );
    assert_eq!(
        count_rows_by_local_path(&db, "docs/manual.pdf"),
        1,
        "自愈后该路径只剩一行基线"
    );
}

/// 云树可信且命中该路径身份时，自愈必须保留云端权威行，即使它不是最近结算的。
#[test]
fn load_db_snapshot_heal_prefers_cloud_authority() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    let mut authoritative = sync_item("authoritative-id", "docs/manual.pdf", false);
    authoritative.last_sync_time = Some(10);
    let mut newer = sync_item("newer-orphan-id", "docs/manual.pdf", false);
    newer.last_sync_time = Some(20);
    repository::upsert(&db.lock(), &authoritative).unwrap();
    repository::upsert(&db.lock(), &newer).unwrap();
    engine.cloud_tree_insert(
        "docs/manual.pdf".into(),
        cloud_file("authoritative-id", "manual.pdf", "docs-id", false),
    );
    engine.set_cloud_tree_trusted(true);

    let snapshot = engine.load_db_snapshot().unwrap();

    assert_eq!(snapshot["docs/manual.pdf"].file_id, "authoritative-id");
    assert!(repository::find_by_file_id(&db.lock(), "newer-orphan-id")
        .unwrap()
        .is_none());
}

/// 墓碑行是该路径唯一基线时必须原样保留（用户主动删除的防重建语义）。
#[test]
fn load_db_snapshot_keeps_sole_tombstone_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    let mut tombstone = sync_item("deleted-id", "docs/manual.pdf", false);
    tombstone.status = sync_status::DELETED;
    repository::upsert(&db.lock(), &tombstone).unwrap();

    let snapshot = engine.load_db_snapshot().unwrap();

    assert_eq!(snapshot["docs/manual.pdf"].status, sync_status::DELETED);
    assert_eq!(count_rows_by_local_path(&db, "docs/manual.pdf"), 1);
}

/// 墓碑行与新身份基线并存时（同路径已被新文件取代），自愈保留正常基线并清除
/// 过期墓碑，避免"合法并存"永远锁死规划。
#[test]
fn load_db_snapshot_heal_supersedes_stale_tombstone() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    let mut tombstone = sync_item("deleted-id", "docs/manual.pdf", false);
    tombstone.status = sync_status::DELETED;
    tombstone.last_sync_time = Some(99);
    let mut active = sync_item("active-id", "docs/manual.pdf", false);
    active.last_sync_time = Some(20);
    repository::upsert(&db.lock(), &tombstone).unwrap();
    repository::upsert(&db.lock(), &active).unwrap();

    let snapshot = engine.load_db_snapshot().unwrap();

    assert_eq!(snapshot["docs/manual.pdf"].file_id, "active-id");
    assert!(
        repository::find_by_file_id(&db.lock(), "deleted-id")
            .unwrap()
            .is_none(),
        "被新身份取代的墓碑必须清除"
    );
}

/// 为冲突收敛测试建 transfer_queue 空表（test_engine 只建 sync_items）。
fn ensure_transfer_queue_table(db: &Arc<Mutex<Connection>>) {
    db.lock()
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS transfer_queue (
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
            );",
        )
        .unwrap();
}

/// 冲突已实际解决（云端权威身份与版本未变、本地与基线一致）时，
/// 过期的 CONFLICT 状态必须收敛回已同步，冲突提示不得永久残留。
#[test]
fn reconcile_resolved_conflicts_recovers_synced_status() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    let rel = "docs/manual.pdf";
    let mut conflicted = sync_item("conflict-id", rel, false);
    conflicted.status = sync_status::CONFLICT;
    repository::upsert(&db.lock(), &conflicted).unwrap();

    let mut cloud = cloud_file("conflict-id", "manual.pdf", "docs-id", false);
    cloud.edited_time = chrono::DateTime::from_timestamp_millis(22);
    let cloud = HashMap::from([(rel.to_string(), cloud)]);
    let local = HashMap::from([(
        rel.to_string(),
        LocalFileEntry {
            absolute_path: temp.path().join(rel),
            relative_path: rel.to_string(),
            size: 7,
            mtime: 11,
            is_folder: false,
            is_placeholder: false,
        },
    )]);
    let db_snapshot = engine.load_db_snapshot().unwrap();

    let resolved = engine
        .reconcile_resolved_conflicts(&local, &db_snapshot, &cloud)
        .unwrap();

    assert_eq!(resolved, 1);
    assert_eq!(
        repository::find_by_file_id(&db.lock(), "conflict-id")
            .unwrap()
            .unwrap()
            .status,
        sync_status::SYNCED
    );
}

/// 云端版本已再变化（edited_time 与基线不一致）时不得收敛，留给规划器处理。
#[test]
fn reconcile_resolved_conflicts_skips_when_cloud_changed() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    let rel = "docs/manual.pdf";
    let mut conflicted = sync_item("conflict-id", rel, false);
    conflicted.status = sync_status::CONFLICT;
    repository::upsert(&db.lock(), &conflicted).unwrap();

    let mut cloud = cloud_file("conflict-id", "manual.pdf", "docs-id", false);
    cloud.edited_time = chrono::DateTime::from_timestamp_millis(99);
    let cloud = HashMap::from([(rel.to_string(), cloud)]);
    let local = HashMap::from([(
        rel.to_string(),
        LocalFileEntry {
            absolute_path: temp.path().join(rel),
            relative_path: rel.to_string(),
            size: 7,
            mtime: 11,
            is_folder: false,
            is_placeholder: false,
        },
    )]);
    let db_snapshot = engine.load_db_snapshot().unwrap();

    let resolved = engine
        .reconcile_resolved_conflicts(&local, &db_snapshot, &cloud)
        .unwrap();

    assert_eq!(resolved, 0);
    assert_eq!(
        repository::find_by_file_id(&db.lock(), "conflict-id")
            .unwrap()
            .unwrap()
            .status,
        sync_status::CONFLICT
    );
}

/// 本地文件在冲突结算后又被修改（mtime 与基线不一致）时不得收敛。
#[test]
fn reconcile_resolved_conflicts_skips_when_local_edited() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    let rel = "docs/manual.pdf";
    let mut conflicted = sync_item("conflict-id", rel, false);
    conflicted.status = sync_status::CONFLICT;
    repository::upsert(&db.lock(), &conflicted).unwrap();

    let mut cloud = cloud_file("conflict-id", "manual.pdf", "docs-id", false);
    cloud.edited_time = chrono::DateTime::from_timestamp_millis(22);
    let cloud = HashMap::from([(rel.to_string(), cloud)]);
    let local = HashMap::from([(
        rel.to_string(),
        LocalFileEntry {
            absolute_path: temp.path().join(rel),
            relative_path: rel.to_string(),
            size: 7,
            mtime: 99,
            is_folder: false,
            is_placeholder: false,
        },
    )]);
    let db_snapshot = engine.load_db_snapshot().unwrap();

    let resolved = engine
        .reconcile_resolved_conflicts(&local, &db_snapshot, &cloud)
        .unwrap();

    assert_eq!(resolved, 0);
}

/// 首次扫描隔离目录的同时仍可调度其他文件，身份修复后解除父子路径保护。
#[tokio::test]
async fn isolate_only_conflicting_subtree_before_recovery() {
    use crate::sync::state::EngineLifecycle;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("docs/src");
    std::fs::create_dir_all(&path).unwrap();
    crate::platform::xattr::set(&path, XATTR_FILE_ID, b"other").unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    engine.state.lock().lifecycle = EngineLifecycle::Ready;
    repository::upsert(&db.lock(), &sync_item("expected", "docs/src", true)).unwrap();
    engine.cloud_tree_insert(
        "docs/src".into(),
        cloud_file("expected", "src", "docs", true),
    );
    let blocked = engine.refresh_directory_identities().await.unwrap();
    assert_eq!(blocked.len(), 1);
    assert_eq!(engine.current_state().lifecycle, EngineLifecycle::Degraded);
    assert!(engine.begin_path_activity("docs/src/file").is_err());
    assert!(engine.begin_exclusive_path_activity("docs").is_err());
    assert!(engine.begin_path_activity("docs/src2/file").is_ok());
    // 相同异常不会重复广播，也不反复写入隔离状态。
    let revision = engine.current_state().revision;
    assert_eq!(
        engine.refresh_directory_identities().await.unwrap().len(),
        1
    );
    assert_eq!(engine.current_state().revision, revision);
    let db_snapshot = engine.load_db_snapshot().unwrap();
    let local = engine.scan_local().await.unwrap();
    engine
        .reconcile_db_records(&local, &db_snapshot, &blocked)
        .unwrap();
    assert_eq!(
        crate::platform::xattr::get(&path, XATTR_FILE_ID)
            .unwrap()
            .unwrap(),
        b"other"
    );
    // 冲突解除后只恢复该子树的准入。
    crate::platform::xattr::set(&path, XATTR_FILE_ID, b"expected").unwrap();
    assert!(engine
        .refresh_directory_identities()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(engine.current_state().lifecycle, EngineLifecycle::Ready);
    assert!(engine.begin_path_activity("docs/src/file").is_ok());
}

/// 对真实磁盘文件和 SQLite 基线验证手动决策生成的持久任务方向。
#[tokio::test]
async fn manual_alignment_preserves_local_size_and_requires_identity() {
    use crate::sync::engine::alignment::Alignment;
    use crate::sync::state::EngineLifecycle;
    use crate::sync::transfer_state::TransferOperation;
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    engine
        .started
        .store(true, std::sync::atomic::Ordering::Release);
    engine.state.lock().lifecycle = EngineLifecycle::Ready;
    let rel = "file.md";
    let path = temp.path().join(rel);
    std::fs::write(&path, [7; 108]).unwrap();
    let mut cloud = cloud_file("id", rel, "root", false);
    cloud.size = 51;
    cloud.edited_time = chrono::DateTime::from_timestamp_millis(22);
    assert!(engine.plan_alignment(rel, &cloud).await.is_err());
    let mut base = sync_item("id", rel, false);
    base.local_size = Some(51);
    base.size = 51;
    repository::upsert(&db.lock(), &base).unwrap();
    let Alignment::Transfer(task) = engine.plan_alignment(rel, &cloud).await.unwrap() else {
        panic!("必须上传本地修改");
    };
    assert_eq!(
        task.operation_kind().unwrap(),
        Some(TransferOperation::Update)
    );
    assert_eq!(task.source_size, Some(108));
    assert_eq!(task.total_size, 108);
    assert_eq!(task.expected_cloud_edited_time, Some(22));
    cloud.edited_time = chrono::DateTime::from_timestamp_millis(99);
    assert!(matches!(
        engine.plan_alignment(rel, &cloud).await.unwrap(),
        Alignment::Conflict(_)
    ));
    // 有成功基线且只改了云端时允许更新下载，保留规划时的目标信息。
    base.local_size = Some(108);
    base.local_mtime = crate::core::fs_meta::metadata_mtime_ms(&std::fs::metadata(&path).unwrap());
    repository::upsert(&db.lock(), &base).unwrap();
    let Alignment::Transfer(download) = engine.plan_alignment(rel, &cloud).await.unwrap() else {
        panic!("仅云端修改必须更新下载");
    };
    assert_eq!(
        download.operation_kind().unwrap(),
        Some(TransferOperation::DownloadUpdate)
    );
    assert_eq!(download.source_size, Some(108));
    assert_eq!(download.source_mtime, base.local_mtime);
    crate::platform::xattr::set(&path, XATTR_FILE_ID, b"different").unwrap();
    assert!(engine.plan_alignment(rel, &cloud).await.is_err());
    assert_eq!(std::fs::read(path).unwrap(), [7; 108]);
}

/// 统计表损坏时也必须发布可见故障，已关闭实例不能再次启动。
#[tokio::test]
async fn failure_is_published_even_if_stats_are_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, _) = test_engine(temp.path());
    let engine = Arc::new(engine);
    let mut events = engine.state_receiver();
    engine.fail_service("启动失败".into());
    let state = events.try_recv().unwrap();
    assert!(state.revision > 0);
    assert_eq!(state.lifecycle, crate::sync::state::EngineLifecycle::Failed);
    assert!(engine.enqueue_folder_sync("id", "folder").is_err());
    assert!(engine.start().await.is_err());
    engine.shutdown().await;
    assert_eq!(
        engine.current_state().engine_error.as_deref(),
        Some("启动失败")
    );
}

/// 等待打开和批量下载都必须在访问云端之前拒绝已被编辑的文件。
#[tokio::test]
async fn hydration_rejects_dirty_target_before_fetch_or_enqueue() {
    use crate::sync::hydration::HydrationService;
    use crate::sync::state::EngineLifecycle;
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    let engine = Arc::new(engine);
    ensure_transfer_queue_table(&db);
    engine
        .started
        .store(true, std::sync::atomic::Ordering::Release);
    engine.state.lock().lifecycle = EngineLifecycle::Ready;
    let rel = "draft.md";
    let path = temp.path().join(rel);
    std::fs::write(&path, [1; 108]).unwrap();
    let mut base = sync_item("id", rel, false);
    base.local_size = Some(51);
    base.size = 51;
    repository::upsert(&db.lock(), &base).unwrap();
    let service = HydrationService::new(
        engine.clone(),
        engine.mount.clone().unwrap(),
        db.clone(),
        engine.files_api.clone(),
    );
    for wait in [true, false] {
        let error = service.ensure_local("id", rel, wait).await.unwrap_err();
        assert!(error.to_string().contains("未同步修改"));
    }
    assert!(repository::list_by_relative_path(&db.lock(), rel)
        .unwrap()
        .is_empty());
    assert_eq!(std::fs::read(path).unwrap(), [1; 108]);
}

/// 模拟重启前排队的目录已被移动，消费者应明确结案并继续处理下一项。
#[tokio::test]
async fn folder_worker_drains_old_queue_and_reports_stale_identity() {
    use crate::data::repository::folder_sync_jobs::{self, job_state};
    use crate::sync::state::EngineLifecycle;
    let temp = tempfile::tempdir().unwrap();
    let (mut engine, db) = test_engine(temp.path());
    // 使用独立迁移库，目录身份不匹配会在任何网络操作之前失败。
    let conn = Connection::open_in_memory().unwrap();
    crate::data::migrations::run_with_mount(&conn, None).unwrap();
    *db.lock() = conn;
    let first = folder_sync_jobs::enqueue(&db.lock(), "old", "docs", 1).unwrap();
    let next = folder_sync_jobs::enqueue(&db.lock(), "other", "photos", 2).unwrap();
    engine.set_online_check(Arc::new(|| true));
    let engine = Arc::new(engine);
    engine
        .started
        .store(true, std::sync::atomic::Ordering::Release);
    engine.state.lock().lifecycle = EngineLifecycle::Ready;
    assert!(engine.enqueue_folder_sync("new", "more").is_err());
    let mut events = engine.subscribe_folder_queue();
    engine.start_folder_sync_worker();
    engine.start_folder_sync_worker();
    // 等待持久终态而非固定延迟，确保异常路径不会使 worker 退出。
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if folder_sync_jobs::list_active(&db.lock())
                .unwrap()
                .is_empty()
            {
                break;
            }
            events.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
    for id in [first.id, next.id] {
        let job = folder_sync_jobs::get(&db.lock(), id).unwrap().unwrap();
        assert_eq!(job.state, job_state::FAILED);
        assert!(job.error_message.unwrap().contains("目录身份"));
    }
    engine.shutdown().await;
}

/// 云端单边变化落盘后，紧随其后的本地监听不能按旧快照再创建一次反向下载。
#[tokio::test]
async fn manual_download_advances_observed_version_without_advancing_success_baseline() {
    use crate::sync::engine::alignment::Alignment;
    use crate::sync::state::EngineLifecycle;
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    engine
        .started
        .store(true, std::sync::atomic::Ordering::Release);
    engine.state.lock().lifecycle = EngineLifecycle::Ready;
    let rel = "docs/remote.md";
    let path = temp.path().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, [1; 51]).unwrap();
    let mut base = sync_item("id", rel, false);
    base.local_size = Some(51);
    base.size = 51;
    base.local_mtime = crate::core::fs_meta::metadata_mtime_ms(&std::fs::metadata(&path).unwrap());
    repository::upsert(&db.lock(), &base).unwrap();
    let mut old = cloud_file("id", "remote.md", "parent", false);
    old.size = 51;
    old.edited_time = chrono::DateTime::from_timestamp_millis(22);
    engine.path_to_id_insert("docs".into(), "parent".into());
    engine.cloud_entry_insert(rel.into(), old.clone());
    let mut fresh = old.clone();
    fresh.size = 77;
    fresh.edited_time = chrono::DateTime::from_timestamp_millis(99);
    assert!(matches!(
        engine.plan_alignment(rel, &fresh).await.unwrap(),
        Alignment::Transfer(_)
    ));
    // 尚未下载时只更新远端视图，绝不能伪造已成功落地的记录。
    assert_eq!(engine.cloud_file_at(rel).unwrap().size, 77);
    assert_eq!(
        engine.load_db_snapshot().unwrap()[rel].cloud_edited_time,
        Some(22)
    );
    assert!(engine.observe_remote_version(rel, &old).is_err());
    assert_eq!(
        engine.cloud_file_at(rel).unwrap().edited_time,
        fresh.edited_time
    );
    let mut other = fresh.clone();
    other.id = "other".into();
    assert!(engine.observe_remote_version(rel, &other).is_err());
    assert_eq!(engine.cloud_path_to_id_get(rel).as_deref(), Some("id"));
}

/// 复用隔离引擎，构造快照发布与历史任务恢复的交错现场。
mod consistency;
