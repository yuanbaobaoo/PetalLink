//! 验证 reconciliation 的私有行为与安全边界。

use super::{affected_cloud_entries, cloud_delete_gate, CloudDeleteGate};
use crate::drive::models::DriveFile;
use crate::sync::state::{SyncAction, SyncActionType};
use std::collections::HashMap;

/// 构造最小动作。
fn action(action_type: SyncActionType, path: &str) -> SyncAction {
    SyncAction {
        action_type,
        relative_path: Some(path.to_string()),
        file_id: Some(format!("id-{path}")),
        parent_file_id: None,
        local_path: None,
        cloud_file: None,
        reason: None,
    }
}

/// 构造最小云端条目（目录或文件）。
fn cloud_file(id: &str, name: &str, folder: bool) -> DriveFile {
    DriveFile {
        id: id.to_string(),
        name: name.to_string(),
        category: if folder {
            crate::drive::models::FileCategory::Folder
        } else {
            crate::drive::models::FileCategory::Video
        },
        size: 0,
        parent_folder: None,
        description: None,
        created_time: None,
        edited_time: None,
        mime_type: None,
        content_hash: None,
        thumbnail_link: None,
    }
}

/// 空扫描 + 非空基线必须整体拒绝：这是「挂载目录被清空」的典型形态。
#[test]
fn empty_scan_blocks_every_cloud_delete() {
    assert_eq!(
        cloud_delete_gate(0, 1024, 1, false),
        CloudDeleteGate::BlockEmptyScan
    );
    // 用户确认也不能放行：空扫描不是「用户要删很多」，而是「本地看不见」。
    assert_eq!(
        cloud_delete_gate(0, 1024, 1, true),
        CloudDeleteGate::BlockEmptyScan
    );
    // 基线也为空（首轮同步）时没有可删的东西，放行。
    assert_eq!(cloud_delete_gate(0, 0, 0, false), CloudDeleteGate::Allow);
}

/// 一次删掉一半以上基线也要确认：覆盖「目录被清空但有残留」的形态。
#[test]
fn deleting_half_of_baseline_requires_approval() {
    // 80 / 85：绝对阈值没到，但超过一半 → 拦下。
    assert!(matches!(
        cloud_delete_gate(85, 85, 80, false),
        CloudDeleteGate::BlockMassDelete { .. }
    ));
    // 少量删除（低于条目下限）不打扰。
    assert_eq!(cloud_delete_gate(85, 85, 9, false), CloudDeleteGate::Allow);
    // 大库里删少量文件不受影响。
    assert_eq!(
        cloud_delete_gate(1000, 1000, 50, false),
        CloudDeleteGate::Allow
    );
    // 用户确认后放行。
    assert_eq!(cloud_delete_gate(85, 85, 80, true), CloudDeleteGate::Allow);
}

/// 批量删除超过阈值必须等用户确认。
#[test]
fn mass_delete_requires_explicit_approval() {
    assert_eq!(
        cloud_delete_gate(1024, 1024, 99, false),
        CloudDeleteGate::Allow
    );
    assert!(matches!(
        cloud_delete_gate(1024, 1024, 100, false),
        CloudDeleteGate::BlockMassDelete { .. }
    ));
    // 用户确认后放行。
    assert_eq!(
        cloud_delete_gate(1024, 1024, 100, true),
        CloudDeleteGate::Allow
    );
}

/// 目录删除按整棵子树计入爆炸半径：一条动作可能代表上千个文件。
#[test]
fn folder_delete_counts_whole_subtree() {
    let cloud = HashMap::from([
        ("photos".to_string(), cloud_file("f-photos", "photos", true)),
        (
            "photos/a.jpg".to_string(),
            cloud_file("f-a", "a.jpg", false),
        ),
        (
            "photos/b.jpg".to_string(),
            cloud_file("f-b", "b.jpg", false),
        ),
        (
            "photos/sub/c.jpg".to_string(),
            cloud_file("f-c", "c.jpg", false),
        ),
        (
            "other.txt".to_string(),
            cloud_file("f-other", "other.txt", false),
        ),
    ]);
    let actions = vec![
        action(SyncActionType::DeleteFromCloud, "photos"),
        action(SyncActionType::DeleteFromCloud, "other.txt"),
    ];

    // photos 自身 + 3 个后代，加 other.txt 共 5 条。
    assert_eq!(affected_cloud_entries(&actions, &[0, 1], &cloud), 5);
}
