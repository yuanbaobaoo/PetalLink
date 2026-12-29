//! 验证 transfer_operations 的私有行为与安全边界。

use chrono::TimeZone;

use super::{decide_name_collision, NameCollisionDecision, COLLISION_WINDOW_BACK_MS};
use crate::drive::models::{DriveFile, FileCategory};

/// 构建用于同名碰撞判定的云端候选。
fn file(id: &str, size: i64, created_offset_ms: i64, hash: Option<&str>) -> DriveFile {
    let task_created_at = 1_000_000_000_i64;
    DriveFile {
        id: id.to_string(),
        name: "报告.docx".to_string(),
        category: FileCategory::Document,
        size,
        parent_folder: None,
        description: None,
        created_time: Some(
            chrono::Utc
                .timestamp_millis_opt(task_created_at + created_offset_ms)
                .unwrap(),
        ),
        edited_time: None,
        mime_type: None,
        content_hash: hash.map(str::to_string),
        thumbnail_link: None,
    }
}

/// 作为同名候选创建时间窗口的起点。
const TASK_CREATED_AT: i64 = 1_000_000_000;
/// 固定传输大小以独立验证内容和时间约束。
const SIZE: i64 = 2048;
/// 与本地内容一致的摘要。
const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
/// 模拟同名同大小的不同内容。
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// 缺少候选时禁止收编未知远端结果。
#[test]
fn no_candidates_is_conflict() {
    match decide_name_collision(vec![], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("无同名候选应判冲突"),
    }
}

/// 没有摘要时仅允许收编时间窗口内的唯一候选。
#[test]
fn unique_candidate_in_window_without_hash_is_adopted() {
    let candidate = file("f1", SIZE, 60_000, None);
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Adopt(file) => assert_eq!(file.id, "f1"),
        _ => panic!("窗口内唯一同名同大小候选应被采纳"),
    }
}

/// 没有摘要时过期的同名文件不能被当作上传结果。
#[test]
fn candidate_outside_window_without_hash_is_conflict() {
    // 窗口下界之外（早于任务创建 120s 容忍）
    let candidate = file("f1", SIZE, -COLLISION_WINDOW_BACK_MS - 1, None);
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("窗口外且哈希不可比的候选应判冲突"),
    }
}

/// 摘要一致时允许核验跨越创建窗口的结果。
#[test]
fn hash_equal_candidate_is_adopted_regardless_of_window() {
    // 远早于窗口下界，但哈希一致即内容已证明。
    let candidate = file("f1", SIZE, -30 * 24 * 60 * 60 * 1_000, Some(HASH_A));
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, Some(HASH_A)) {
        NameCollisionDecision::Adopt(file) => assert_eq!(file.id, "f1"),
        _ => panic!("哈希一致的候选应无视创建窗口被采纳"),
    }
}

/// 时间接近不能抵消摘要不一致。
#[test]
fn hash_mismatch_is_conflict_even_in_window() {
    let candidate = file("f1", SIZE, 60_000, Some(HASH_B));
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, Some(HASH_A)) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("哈希不一致的候选必须判冲突，绝不采纳"),
    }
}

/// 长度不同的候选不可用作上传结算依据。
#[test]
fn size_mismatch_is_conflict() {
    let candidate = file("f1", SIZE + 1, 60_000, None);
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("大小不一致应判冲突"),
    }
}

/// 缺少唯一候选时保留冲突。
#[test]
fn multiple_candidates_are_conflict() {
    let c1 = file("f1", SIZE, 60_000, None);
    let c2 = file("f2", SIZE, 120_000, None);
    match decide_name_collision(vec![c1, c2], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("多个候选无法证明唯一性，应判冲突"),
    }
}

/// 多个候选中只允许收编内容唯一匹配的文件。
#[test]
fn hash_disambiguates_multiple_candidates() {
    // 两个同名同大小候选，只有哈希一致者可被证明。
    let c1 = file("f1", SIZE, 60_000, Some(HASH_B));
    let c2 = file("f2", SIZE, 120_000, Some(HASH_A));
    match decide_name_collision(vec![c1, c2], SIZE, TASK_CREATED_AT, Some(HASH_A)) {
        NameCollisionDecision::Adopt(file) => assert_eq!(file.id, "f2"),
        _ => panic!("哈希应从多候选中收敛出唯一匹配"),
    }
}

/// 目录不可作为文件上传结果。
#[test]
fn folder_candidate_is_never_adopted() {
    let mut candidate = file("f1", SIZE, 60_000, None);
    candidate.category = FileCategory::Folder;
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("目录候选不应被采纳"),
    }
}

/// 无摘要且无法验证创建时间时拒绝收编。
#[test]
fn missing_created_time_without_hash_is_conflict() {
    let mut candidate = file("f1", SIZE, 60_000, None);
    candidate.created_time = None;
    match decide_name_collision(vec![candidate], SIZE, TASK_CREATED_AT, None) {
        NameCollisionDecision::Conflict => {}
        _ => panic!("缺创建时间且哈希不可比的候选应判冲突"),
    }
}
