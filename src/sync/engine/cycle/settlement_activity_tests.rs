//! 验证 cycle 的私有行为与安全边界。

use super::*;

/// 构造结构动作，验证结算期间保护的路径范围。
fn action(action_type: SyncActionType, relative_path: &str, file_id: Option<&str>) -> SyncAction {
    SyncAction {
        action_type,
        relative_path: Some(relative_path.to_string()),
        file_id: file_id.map(str::to_string),
        parent_file_id: None,
        local_path: None,
        cloud_file: None,
        reason: None,
    }
}

/// 构造移动前的唯一身份基线。
fn db_entry(file_id: &str, is_folder: bool) -> DbSnapshotEntry {
    DbSnapshotEntry {
        file_id: file_id.to_string(),
        local_mtime: None,
        local_size: None,
        cloud_edited_time: None,
        status: 0,
        is_folder,
    }
}

/// 移动要同时保护来源和目标，父路径许可已覆盖子树。
#[test]
fn settlement_paths_cover_move_source_destination_and_compress_descendants() {
    let actions = vec![
        action(
            SyncActionType::MoveInCloud,
            "archive/new-folder",
            Some("folder-id"),
        ),
        action(
            SyncActionType::CreatePlaceholder,
            "archive/new-folder/remote.txt",
            Some("child-id"),
        ),
        action(SyncActionType::CreateFolder, "independent", None),
        action(SyncActionType::Download, "unlocked-download.txt", None),
    ];
    let db = std::collections::HashMap::from([(
        "projects/old-folder".to_string(),
        db_entry("folder-id", true),
    )]);

    assert_eq!(
        structural_settlement_paths(&actions, &db).unwrap(),
        vec![
            "archive/new-folder".to_string(),
            "independent".to_string(),
            "projects/old-folder".to_string(),
        ]
    );
}

/// 同一身份对应多个源路径时不猜测保护范围。
#[test]
fn settlement_paths_reject_ambiguous_move_identity() {
    let actions = vec![action(
        SyncActionType::MoveInCloud,
        "archive/report.txt",
        Some("same-id"),
    )];
    let db = std::collections::HashMap::from([
        ("one/report.txt".to_string(), db_entry("same-id", false)),
        ("two/report.txt".to_string(), db_entry("same-id", false)),
    ]);

    assert!(structural_settlement_paths(&actions, &db).is_err());
}
