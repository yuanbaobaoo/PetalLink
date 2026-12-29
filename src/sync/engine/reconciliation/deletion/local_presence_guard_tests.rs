//! 验证 reconciliation 的私有行为与安全边界。

use super::*;
use crate::drive::models::FileCategory;
use crate::sync::state::{SyncAction, SyncActionType};
use std::sync::Arc;

/// 建一个带挂载目录的最小引擎。
fn engine_with_mount(root: &std::path::Path) -> SyncEngine {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sync_items (
                file_id TEXT NOT NULL, local_path TEXT NOT NULL, parent_folder_id TEXT,
                name TEXT NOT NULL, is_folder INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0, local_size INTEGER, sha256 TEXT,
                local_mtime INTEGER, cloud_edited_time INTEGER, last_sync_time INTEGER,
                status INTEGER NOT NULL DEFAULT 0, error_message TEXT,
                PRIMARY KEY (file_id, local_path)
            );
            CREATE TABLE transfer_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT, direction INTEGER NOT NULL,
                file_id TEXT, local_path TEXT, name TEXT NOT NULL,
                total_size INTEGER NOT NULL DEFAULT 0, transferred INTEGER NOT NULL DEFAULT 0,
                state INTEGER NOT NULL DEFAULT 0, error_message TEXT,
                created_at INTEGER NOT NULL, finished_at INTEGER, server_id TEXT,
                upload_id TEXT, resume_offset INTEGER NOT NULL DEFAULT 0, session_url TEXT,
                relative_path TEXT, parent_file_id TEXT, operation INTEGER,
                source_mtime INTEGER, source_size INTEGER, expected_cloud_edited_time INTEGER,
                attempt_count INTEGER NOT NULL DEFAULT 0,
                verify_attempt_count INTEGER NOT NULL DEFAULT 0, next_retry_at INTEGER,
                error_kind INTEGER, remote_result_file_id TEXT,
                state_revision INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
    let db = Arc::new(parking_lot::Mutex::new(connection));
    let auth = Arc::new(crate::auth::service::AuthService::new());
    let client = Arc::new(crate::drive::client::DriveClient::new(auth));
    let files_api = Arc::new(crate::drive::files_api::FilesApi::new(client.clone()));
    let changes_api = Arc::new(crate::drive::changes_api::ChangesApi::new(client));
    let mut engine = SyncEngine::new(
        files_api,
        changes_api,
        db,
        Arc::new(crate::sync::status_aggregator::StatusAggregator::default()),
        Vec::new(),
        3,
        0,
    );
    engine.set_mount(Arc::new(crate::mount::manager::MountManager::new(root)));
    engine
}

/// 构造一条云端删除动作。
fn delete_action(path: &str) -> SyncAction {
    SyncAction {
        action_type: SyncActionType::DeleteFromCloud,
        relative_path: Some(path.to_string()),
        file_id: Some(format!("id-{path}")),
        parent_file_id: None,
        local_path: None,
        cloud_file: None,
        reason: Some("会话内删除 → 双向删除云端".to_string()),
    }
}

/// 构造云端缓存：单文件 + 一个目录子树。
fn cloud_tree() -> HashMap<String, DriveFile> {
    // 最小 DriveFile。
    let file = |id: &str, name: &str, folder: bool| DriveFile {
        id: id.to_string(),
        name: name.to_string(),
        category: if folder {
            FileCategory::Folder
        } else {
            FileCategory::Video
        },
        size: 0,
        parent_folder: None,
        description: None,
        created_time: None,
        edited_time: None,
        mime_type: None,
        content_hash: None,
        thumbnail_link: None,
    };
    HashMap::from([
        ("gone.txt".to_string(), file("f-gone", "gone.txt", false)),
        ("docs".to_string(), file("f-docs", "docs", true)),
        ("docs/a.txt".to_string(), file("f-a", "a.txt", false)),
    ])
}

/// 没有挂载目录时无法核验本地状态，必须一律拒绝。
#[test]
fn missing_mount_blocks_every_delete() {
    // 与 engine_with_mount 相同的构造，但不绑定挂载目录。
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sync_items (
                file_id TEXT NOT NULL, local_path TEXT NOT NULL, parent_folder_id TEXT,
                name TEXT NOT NULL, is_folder INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0, local_size INTEGER, sha256 TEXT,
                local_mtime INTEGER, cloud_edited_time INTEGER, last_sync_time INTEGER,
                status INTEGER NOT NULL DEFAULT 0, error_message TEXT,
                PRIMARY KEY (file_id, local_path)
            );",
        )
        .unwrap();
    let db = Arc::new(parking_lot::Mutex::new(connection));
    let auth = Arc::new(crate::auth::service::AuthService::new());
    let client = Arc::new(crate::drive::client::DriveClient::new(auth));
    let files_api = Arc::new(crate::drive::files_api::FilesApi::new(client.clone()));
    let changes_api = Arc::new(crate::drive::changes_api::ChangesApi::new(client));
    let engine = SyncEngine::new(
        files_api,
        changes_api,
        db,
        Arc::new(crate::sync::status_aggregator::StatusAggregator::default()),
        Vec::new(),
        3,
        0,
    );
    let cloud = cloud_tree();
    let mut actions = vec![delete_action("gone.txt")];

    let blocked = engine.guard_cloud_deletes(&mut actions, 10, 10, &cloud);

    assert_eq!(blocked, 1);
    assert_eq!(actions[0].action_type, SyncActionType::Skip);
}

/// 失效占位清理必须三重守卫：真文件、云端仍存在、已不是占位符都不能删。
#[test]
fn cleanup_only_removes_genuinely_stale_placeholder() {
    let temp = tempfile::tempdir().unwrap();
    let engine = engine_with_mount(temp.path());
    // 云端仍存在该路径 → 拒绝清理。
    let existing = temp.path().join("kept.txt");
    std::fs::write(&existing, b"").unwrap();
    assert!(engine
        .cleanup_invalid_placeholder_inner("gone.txt")
        .is_err());

    // 云端不存在，但本地是普通空文件（无 placeholder 标记）→ 拒绝清理。
    let empty_file = temp.path().join("empty.txt");
    std::fs::write(&empty_file, b"").unwrap();
    assert!(engine
        .cleanup_invalid_placeholder_inner("empty.txt")
        .is_err());

    // 本地是真实内容 → 拒绝清理。
    let real_file = temp.path().join("real.txt");
    std::fs::write(&real_file, b"content").unwrap();
    assert!(engine
        .cleanup_invalid_placeholder_inner("real.txt")
        .is_err());
    assert!(real_file.exists(), "真实内容绝不能被这里删掉");
}

/// 场景一：本地误删后很快恢复 —— 宽限期挡住删除，恢复后不再提出删除且记录清空。
#[test]
fn quick_restore_within_grace_window_cancels_cloud_delete() {
    let temp = tempfile::tempdir().unwrap();
    let engine = engine_with_mount(temp.path());
    let cloud = cloud_tree();
    let mut actions = vec![delete_action("gone.txt")];

    // 第一次观察：进入宽限期，拒绝删除。
    let blocked = engine.guard_cloud_deletes(&mut actions, 10, 10, &cloud);
    assert_eq!(blocked, 0, "宽限期不算「被安全闸门阻止」");
    assert_eq!(actions[0].action_type, SyncActionType::Skip);

    // 用户在宽限期内恢复文件：planner 不再为该路径提出删除。
    std::fs::write(temp.path().join("gone.txt"), b"restored").unwrap();
    let mut no_actions: Vec<SyncAction> = Vec::new();
    engine.guard_cloud_deletes(&mut no_actions, 10, 10, &cloud);
    assert!(
        engine.pending_cloud_deletes.lock().is_empty(),
        "文件恢复后宽限期记录必须清空"
    );

    // 即使某轮仍然错误地提出了删除，逐条复核也会因文件存在而拦住。
    let mut stale_actions = vec![delete_action("gone.txt")];
    engine.guard_cloud_deletes(&mut stale_actions, 10, 10, &cloud);
    assert_eq!(stale_actions[0].action_type, SyncActionType::Skip);
}

/// 宽限期到期后才允许真正删除云端。
#[test]
fn cloud_delete_proceeds_after_grace_window() {
    let temp = tempfile::tempdir().unwrap();
    let engine = engine_with_mount(temp.path());
    let cloud = cloud_tree();
    let mut actions = vec![delete_action("gone.txt")];
    engine.guard_cloud_deletes(&mut actions, 10, 10, &cloud);

    // 把首次观察时间改成「很久以前」，模拟宽限期已过。
    {
        let mut pending = engine.pending_cloud_deletes.lock();
        let first_seen = pending.get("gone.txt").copied().expect("应已记账");
        pending.insert("gone.txt".to_string(), first_seen - 120_000);
    }
    let mut actions = vec![delete_action("gone.txt")];
    engine.guard_cloud_deletes(&mut actions, 10, 10, &cloud);

    assert_eq!(actions[0].action_type, SyncActionType::DeleteFromCloud);
}

/// 本地文件仍在 → 拒绝云端删除；本地确实不存在 → 允许（需已过宽限期）。
#[test]
fn existing_local_file_blocks_cloud_delete() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("gone.txt"), b"still here").unwrap();
    let engine = engine_with_mount(temp.path());
    // 预先让宽限期过期，聚焦「逐条本地复核」这一层。
    {
        let mut pending = engine.pending_cloud_deletes.lock();
        for path in ["gone.txt", "docs"] {
            pending.insert(path.to_string(), 0);
        }
    }
    let cloud = cloud_tree();
    let mut actions = vec![
        delete_action("gone.txt"),
        // 本地不存在的目录可以删。
        delete_action("docs"),
    ];

    let blocked = engine.guard_cloud_deletes(&mut actions, 10, 10, &cloud);

    assert_eq!(blocked, 0, "逐条复核不产生「批量拦截」计数");
    assert_eq!(
        actions[0].action_type,
        SyncActionType::Skip,
        "本地文件仍存在时必须降级为 Skip"
    );
    assert_eq!(actions[1].action_type, SyncActionType::DeleteFromCloud);
}

/// 本地为空而基线非空 → 整批拒绝（挂载目录被清空/未挂载的典型形态）。
#[test]
fn empty_local_scan_blocks_every_delete() {
    let temp = tempfile::tempdir().unwrap();
    let engine = engine_with_mount(temp.path());
    let cloud = cloud_tree();
    let mut actions = vec![delete_action("gone.txt"), delete_action("docs")];

    let blocked = engine.guard_cloud_deletes(&mut actions, 0, 500, &cloud);

    // gone.txt 1 条 + docs 子树（docs 自身 + docs/a.txt）2 条。
    assert_eq!(blocked, 3);
    assert!(actions
        .iter()
        .all(|action| action.action_type == SyncActionType::Skip));
}

/// 批量阈值：未确认时整批拦下，确认后放行（确认同时跳过宽限期）。
#[test]
fn mass_delete_requires_approval_then_allows() {
    let temp = tempfile::tempdir().unwrap();
    let engine = engine_with_mount(temp.path());
    // 构造 100 个云端文件。
    let mut cloud = HashMap::new();
    for index in 0..100 {
        // 每个云端条目的路径。
        let path = format!("bulk-{index}.txt");
        cloud.insert(
            path.clone(),
            DriveFile {
                id: format!("f-{index}"),
                name: path.clone(),
                category: FileCategory::Video,
                size: 0,
                parent_folder: None,
                description: None,
                created_time: None,
                edited_time: None,
                mime_type: None,
                content_hash: None,
                thumbnail_link: None,
            },
        );
    }
    let mut actions: Vec<SyncAction> = (0..100)
        .map(|index| delete_action(&format!("bulk-{index}.txt")))
        .collect();

    // 未确认：全部拦下。
    let blocked = engine.guard_cloud_deletes(&mut actions, 1000, 1000, &cloud);
    assert_eq!(blocked, 100);
    assert!(actions
        .iter()
        .all(|action| action.action_type == SyncActionType::Skip));

    // 用户确认后放行（本地均不存在）。
    let mut actions: Vec<SyncAction> = (0..100)
        .map(|index| delete_action(&format!("bulk-{index}.txt")))
        .collect();
    engine.approve_mass_delete();
    let blocked = engine.guard_cloud_deletes(&mut actions, 1000, 1000, &cloud);
    assert_eq!(blocked, 0);
    assert!(actions
        .iter()
        .all(|action| action.action_type == SyncActionType::DeleteFromCloud));
}
