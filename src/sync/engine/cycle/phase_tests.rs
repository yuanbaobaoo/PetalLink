//! 验证 cycle 的私有行为与安全边界。

use super::*;

/// 首次同步必须从启动阶段连续进入规划阶段。
#[test]
fn startup_phase_remains_active_during_planning() {
    assert_eq!(
        active_phase_for_trigger("startup-resume"),
        SYNC_PHASE_SYNCING_STARTUP
    );
    assert_eq!(
        planning_phase_for_trigger("startup-resume"),
        SYNC_PHASE_PLANNING_STARTUP
    );
}

/// 所有非启动触发器也必须映射到非空活动阶段和通用规划阶段。
#[test]
fn non_startup_triggers_remain_active_during_planning() {
    for triggered_by in [
        "auto-cloud-refresh",
        "network-recovery",
        "local-watcher",
        "manual-refresh",
        "retry-failed",
    ] {
        assert!(!active_phase_for_trigger(triggered_by).is_empty());
        assert_eq!(
            planning_phase_for_trigger(triggered_by),
            SYNC_PHASE_PLANNING_SYNC
        );
    }
}

/// 云端文件与目录动作必须使用本地物化阶段。
#[test]
fn cloud_only_actions_use_materializing_phase() {
    let action = SyncAction {
        action_type: SyncActionType::CreatePlaceholder,
        relative_path: Some("cloud.txt".to_string()),
        file_id: Some("file-id".to_string()),
        parent_file_id: None,
        local_path: None,
        cloud_file: None,
        reason: None,
    };

    assert_eq!(
        execution_phase_for_actions(&[action]),
        SYNC_PHASE_MATERIALIZING_LOCAL
    );
}

/// 不包含本地树物化的动作必须使用通用执行阶段。
#[test]
fn transfer_actions_use_generic_execution_phase() {
    let action = SyncAction {
        action_type: SyncActionType::Upload,
        relative_path: Some("local.txt".to_string()),
        file_id: None,
        parent_file_id: None,
        local_path: Some("/mount/local.txt".to_string()),
        cloud_file: None,
        reason: None,
    };

    assert_eq!(
        execution_phase_for_actions(&[action]),
        SYNC_PHASE_EXECUTING_ACTIONS
    );
}

/// 云端目录物化属于本地树创建，本地新目录上传不属于。
#[test]
fn create_folder_phase_depends_on_cloud_origin() {
    let mut cloud_folder = test_action(SyncActionType::CreateFolder);
    cloud_folder.cloud_file = Some(crate::drive::models::DriveFile {
        id: "folder-id".to_string(),
        name: "cloud-folder".to_string(),
        mime_type: Some("application/vnd.huawei-apps.folder".to_string()),
        ..Default::default()
    });
    let local_folder = test_action(SyncActionType::CreateFolder);

    assert_eq!(
        execution_phase_for_actions(&[cloud_folder]),
        SYNC_PHASE_MATERIALIZING_LOCAL
    );
    assert_eq!(
        execution_phase_for_actions(&[local_folder]),
        SYNC_PHASE_EXECUTING_ACTIONS
    );
}

/// 占位创建与其他动作混合时使用通用执行阶段，避免长传输误显示为物化。
#[test]
fn mixed_actions_use_generic_execution_phase() {
    let placeholder = test_action(SyncActionType::CreatePlaceholder);
    let upload = test_action(SyncActionType::Upload);

    assert_eq!(
        execution_phase_for_actions(&[placeholder, upload]),
        SYNC_PHASE_EXECUTING_ACTIONS
    );
}

/// 构造阶段分类测试所需的最小同步动作。
fn test_action(action_type: SyncActionType) -> SyncAction {
    SyncAction {
        action_type,
        relative_path: Some("entry".to_string()),
        file_id: Some("file-id".to_string()),
        parent_file_id: None,
        local_path: None,
        cloud_file: None,
        reason: None,
    }
}
