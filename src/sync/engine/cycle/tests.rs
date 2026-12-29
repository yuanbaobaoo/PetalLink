//! 验证 cycle 的私有行为与安全边界。

use super::*;
use crate::error::{AppError, DriveTransportKind, RequestSemantics};

/// 可恢复失败必须保留请求位；确定性失败才允许作为终态结束本次请求。
#[test]
fn only_recoverable_cycle_errors_restore_sticky_requests() {
    // 网络/解码类传输错误属于瞬时失败。
    assert!(SyncEngine::is_recoverable_cycle_error(
        &AppError::drive_transport_with_submission(DriveTransportKind::Network, false, false)
    ));
    // 限流与服务端 5xx 可恢复。
    assert!(SyncEngine::is_recoverable_cycle_error(
        &AppError::drive_from_response(503, "{}", None, RequestSemantics::Read, false)
    ));
    assert!(SyncEngine::is_recoverable_cycle_error(
        &AppError::drive_from_response(429, "{}", None, RequestSemantics::Read, false)
    ));
    // 4xx 与本地配置错误不可恢复，不应无限重试。
    assert!(!SyncEngine::is_recoverable_cycle_error(
        &AppError::drive_from_response(403, "{}", None, RequestSemantics::Read, false)
    ));
    assert!(!SyncEngine::is_recoverable_cycle_error(&AppError::generic(
        "云端检查点不可信"
    )));
}
