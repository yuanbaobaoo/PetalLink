//! 验证引擎的安装与替换互斥。
use super::EngineOwnershipProtocol;

/// 活动替换事务存在时，普通安装必须被拒绝。
#[test]
fn active_replacement_blocks_installation() {
    let protocol = EngineOwnershipProtocol::new();
    let replacement = protocol.begin_replacement();

    assert!(protocol.install(|| Ok(())).is_err());

    drop(replacement);
    assert!(protocol.install(|| Ok(())).is_ok());
}

/// 异步替换门必须串行覆盖完整的关闭与重新安装区间。
#[tokio::test]
async fn replacement_operations_are_serialized() {
    let protocol = EngineOwnershipProtocol::new();
    let first_operation = protocol.replacement_gate.lock().await;

    assert!(protocol.replacement_gate.try_lock().is_err());

    drop(first_operation);
    assert!(protocol.replacement_gate.try_lock().is_ok());
}
