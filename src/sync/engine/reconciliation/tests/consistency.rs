//! 不访问真实账号，仅对引擎私有快照与临时数据库复现并发顺序。
use super::*;
use crate::sync::cloud_tree::CloudTreeCache;
use crate::sync::executor::SyncExecutor;
use crate::sync::task_runner::TransferTask;
use crate::sync::transfer_state::{TransferOperation, TransferState};

/// 刷新先开始、上传先结束时，旧候选不得改树、推进游标或向磁盘发布。
#[test]
fn delayed_checkpoint_cannot_replace_a_settled_upload() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, _) = test_engine(temp.path());
    let candidate = CloudTreeCache::new_trusted(
        Some("root".into()),
        Default::default(),
        Default::default(),
        "cursor-1".into(),
    )
    .unwrap();
    engine
        .publish_checkpoint(candidate.clone(), 0, None)
        .unwrap();
    let revision = engine.cloud.lock().revision;
    let mut late = candidate;
    late.cursor = Some("cursor-2".into());
    let mut file = cloud_file("id", "report", "root", false);
    file.edited_time = chrono::DateTime::from_timestamp_millis(99);
    engine.observe_remote_version("report", &file).unwrap();
    assert!(matches!(
        engine.publish_checkpoint(late, revision, None),
        Err(AppError::CheckpointSuperseded)
    ));
    assert_eq!(engine.cloud.lock().cursor.as_deref(), Some("cursor-1"));
    assert_eq!(engine.cloud_file_at("report").unwrap().id, "id");
    assert_eq!(engine.cloud_path_to_id_get("report").as_deref(), Some("id"));
}

/// 模拟重复创建、过期下载和未决远端写入共存，只回收有成功证据的旧任务。
#[test]
fn retire_only_proven_duplicate_or_superseded_intents() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    let client = Arc::new(DriveClient::new(Arc::new(AuthService::new())));
    let mut executor = SyncExecutor::new(
        2,
        engine.files_api.clone(),
        Arc::new(crate::drive::download_api::DownloadApi::new(client.clone())),
        Arc::new(crate::drive::upload_api::UploadApi::new(client)),
    );
    executor.set_mount(engine.mount.clone().unwrap());
    executor.set_db(db.clone());
    let runner = executor.initialize_task_runner().unwrap();
    let mut remote = cloud_file("id", "a.md", "root", false);
    remote.edited_time = chrono::DateTime::from_timestamp_millis(22);
    repository::upsert(&db.lock(), &sync_item("id", "a.md", false)).unwrap();
    let mut create = TransferTask {
        relative_path: Some("a.md".into()),
        local_path: Some(temp.path().join("a.md").to_string_lossy().into_owned()),
        name: "a.md".into(),
        total_size: 7,
        source_size: Some(7),
        source_mtime: Some(11),
        operation: Some(TransferOperation::Create.into()),
        ..TransferTask::fresh_intent()
    };
    let insert = |task: &TransferTask| repository::insert_transfer(&db.lock(), task).unwrap();
    let duplicate = insert(&create);
    create.state = TransferState::Completed.into();
    create.remote_result_file_id = Some("id".into());
    insert(&create);
    create.state = TransferState::VerifyingRemote.into();
    let uncertain = insert(&create);
    create.state = TransferState::Pending.into();
    create.remote_result_file_id = None;
    create.source_mtime = Some(12);
    let newer = insert(&create);
    let mut download = TransferTask {
        operation: Some(TransferOperation::DownloadUpdate.into()),
        direction: 3,
        file_id: Some("id".into()),
        expected_cloud_edited_time: Some(10),
        state: TransferState::Failed.into(),
        ..create
    };
    let stale = insert(&download);
    download.expected_cloud_edited_time = Some(22);
    let actual_failure = insert(&download);
    assert_eq!(runner.retire_superseded(|_| None).unwrap(), 0);
    assert_eq!(
        runner.retire_superseded(|_| Some(remote.clone())).unwrap(),
        2
    );
    assert_eq!(
        runner.retire_superseded(|_| Some(remote.clone())).unwrap(),
        0
    );
    let state = |id| {
        repository::get_transfer_by_id(&db.lock(), id)
            .unwrap()
            .unwrap()
            .state_kind()
            .unwrap()
    };
    assert_eq!(state(duplicate), TransferState::Canceled);
    assert_eq!(state(stale), TransferState::Canceled);
    assert_eq!(state(uncertain), TransferState::VerifyingRemote);
    assert_eq!(state(newer), TransferState::Pending);
    assert_eq!(state(actual_failure), TransferState::Failed);

    // 移动完成后仅凭新路径基线不能撤销旧写入，必须另有新路径成功更新的证据。
    use crate::sync::transfer_state::TransferErrorKind;
    let mut update = TransferTask {
        operation: Some(TransferOperation::Update.into()),
        direction: 0,
        file_id: Some("id".into()),
        relative_path: Some("old/a.md".into()),
        local_path: Some(temp.path().join("old/a.md").to_string_lossy().into_owned()),
        expected_cloud_edited_time: Some(10),
        source_mtime: Some(11),
        source_size: Some(7),
        state: TransferState::RestartRequired.into(),
        error_kind: Some(TransferErrorKind::LocalChanged.into()),
        ..TransferTask::fresh_intent()
    };
    let displaced = insert(&update);
    update.state = TransferState::Failed.into();
    update.error_kind = Some(TransferErrorKind::Unknown.into());
    let legacy = insert(&update);
    update.error_kind = Some(TransferErrorKind::RemoteAmbiguous.into());
    let ambiguous = insert(&update);
    let at_target = |path: &str| (path == "a.md").then(|| remote.clone());
    assert_eq!(runner.retire_superseded(at_target).unwrap(), 0);
    update.relative_path = Some("a.md".into());
    update.state = TransferState::Completed.into();
    update.remote_result_file_id = Some("id".into());
    update.error_kind = None;
    insert(&update);
    assert_eq!(runner.retire_superseded(at_target).unwrap(), 2);
    assert_eq!(state(displaced), TransferState::Canceled);
    assert_eq!(state(legacy), TransferState::Canceled);
    assert_eq!(state(ambiguous), TransferState::Failed);
}

/// 同名同大小不能证明旧上传成功，内容确认后才能替换待确认基线。
#[test]
fn pending_upload_requires_matching_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    let path = temp.path().join("a.md");
    std::fs::write(&path, b"1234567").unwrap();
    let id = "pending:a.md";
    repository::upsert(&db.lock(), &sync_item(id, "a.md", false)).unwrap();
    let mut file = cloud_file("remote", "a.md", "root", false);
    file.edited_time = chrono::DateTime::from_timestamp_millis(22);
    let mut action = SyncAction {
        action_type: SyncActionType::Skip,
        relative_path: Some("a.md".into()),
        file_id: Some("remote".into()),
        parent_file_id: None,
        local_path: None,
        cloud_file: None,
        reason: None,
    };
    for (hash, expected) in [
        (None, id),
        (Some("0".repeat(64)), id),
        (
            Some(crate::mount::file_hasher::hash_file_blocking(&path).unwrap()),
            "remote",
        ),
    ] {
        file.content_hash = hash;
        action.cloud_file = Some(file.clone());
        engine
            .apply_results(
                std::slice::from_ref(&action),
                &[crate::sync::state::ActionResult::ok(None)],
            )
            .unwrap();
        let rows = repository::find_by_local_path(&db.lock(), "a.md").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].file_id, expected);
    }
}

/// 文件级保护不能被上层目录递归删除绕过；相邻同名前缀不受影响。
#[test]
fn unresolved_child_blocks_only_its_own_ancestor_deletion() {
    use crate::sync::planner::{DbSnapshotEntry, SyncSnapshot};
    let mut file = cloud_file("id", "a.md", "folder", false);
    file.edited_time = chrono::DateTime::from_timestamp_millis(11);
    let snapshot = SyncSnapshot {
        local: Default::default(),
        cloud: [("doc/dir/a.md".into(), file)].into(),
        db: [(
            "doc/dir/a.md".into(),
            DbSnapshotEntry {
                file_id: "id".into(),
                local_mtime: Some(11),
                local_size: Some(7),
                cloud_edited_time: Some(22),
                status: sync_status::SYNCED,
                is_folder: false,
            },
        )]
        .into(),
        is_startup_resume: false,
        cloud_tree_trusted: true,
    };
    let mut actions = ["doc", "doc/dir", "docs"]
        .into_iter()
        .map(|path| SyncAction {
            action_type: SyncActionType::DeleteFromCloud,
            relative_path: Some(path.into()),
            file_id: Some(path.into()),
            parent_file_id: None,
            local_path: None,
            cloud_file: None,
            reason: None,
        })
        .collect();
    crate::sync::engine::consistency::protect_unresolved_subtrees(&mut actions, &snapshot);
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].relative_path.as_deref(), Some("docs"));
}

/// 同一路径即使大小与时间一致，换了 fileId 也不能沿用旧删除证明。
#[test]
fn reused_path_cannot_inherit_an_old_delete_proof() {
    use crate::sync::executor::verify_local_delete_snapshot;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("a.md");
    std::fs::write(&path, b"content").unwrap();
    let mut base = sync_item("id", "a.md", false);
    base.local_mtime = crate::core::fs_meta::metadata_mtime_ms(&std::fs::metadata(&path).unwrap());
    let rows = [("a.md".to_owned(), base)].into();
    verify_local_delete_snapshot(&path, "a.md", &rows, false).unwrap();
    crate::platform::xattr::set(&path, XATTR_FILE_ID, b"other").unwrap();
    assert!(verify_local_delete_snapshot(&path, "a.md", &rows, false).is_err());
    assert!(verify_local_delete_snapshot(&path, "a.md", &rows, true).is_err());
}

/// 监听先入队、随后手动对齐时，仅复用同一意图。已取消、重新编辑或未决的任务不得误报。
#[tokio::test]
async fn manual_alignment_reuses_only_matching_active_snapshot() {
    use crate::sync::engine::alignment::{AlignOutcome, Alignment};
    use crate::sync::state::EngineLifecycle;
    let temp = tempfile::tempdir().unwrap();
    let (engine, db) = test_engine(temp.path());
    ensure_transfer_queue_table(&db);
    engine
        .started
        .store(true, std::sync::atomic::Ordering::Release);
    engine.state.lock().lifecycle = EngineLifecycle::Ready;
    let engine = Arc::new(engine);
    let rel = "work.md";
    let path = temp.path().join(rel);
    std::fs::write(&path, b"local changes").unwrap();
    let mut cloud = cloud_file("fid", rel, "root", false);
    cloud.edited_time = chrono::DateTime::from_timestamp_millis(22);
    repository::upsert(&db.lock(), &sync_item("fid", rel, false)).unwrap();
    let Alignment::Transfer(task) = engine.plan_alignment(rel, &cloud).await.unwrap() else {
        panic!("本地修改应上传")
    };
    let id = repository::insert_transfer(&db.lock(), &task).unwrap();
    let plan = engine.plan_alignment(rel, &cloud).await.unwrap();
    assert!(matches!(plan, Alignment::Existing(_)));
    assert_eq!(
        engine.dispatch_alignment(plan).await.unwrap(),
        AlignOutcome::UploadQueued
    );
    assert_eq!(
        repository::list_by_relative_path(&db.lock(), rel)
            .unwrap()
            .len(),
        1
    );
    // 队列未变，但本地文件已不同，不能当作同一个上传。
    let stale = engine.plan_alignment(rel, &cloud).await.unwrap();
    std::fs::write(&path, b"another local version").unwrap();
    assert!(matches!(
        engine.plan_alignment(rel, &cloud).await.unwrap(),
        Alignment::Busy
    ));
    db.lock()
        .execute(
            "UPDATE transfer_queue SET state=?1 WHERE id=?2",
            rusqlite::params![i32::from(TransferState::Canceled), id],
        )
        .unwrap();
    assert_eq!(
        engine.dispatch_alignment(stale).await.unwrap(),
        AlignOutcome::Busy
    );
    engine.shutdown().await;
}
