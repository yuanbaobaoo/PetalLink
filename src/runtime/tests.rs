//! 验证 runtime 的私有行为与安全边界。

#[cfg(target_os = "linux")]
use super::EnginePathLease;

/// FUSE 在非 Tokio 线程释放租约时也必须通知同步引擎。
#[cfg(target_os = "linux")]
#[test]
fn fuse_lease_drop_dispatches_sync_notification_from_non_tokio_thread() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use parking_lot::Mutex;
    use rusqlite::Connection;

    let runtime = tokio::runtime::Runtime::new().expect("创建测试 runtime 失败");
    let auth = Arc::new(crate::auth::service::AuthService::new());
    let client = Arc::new(crate::drive::client::DriveClient::new(auth));
    let files_api = Arc::new(crate::drive::files_api::FilesApi::new(client.clone()));
    let changes_api = Arc::new(crate::drive::changes_api::ChangesApi::new(client));
    let online_checks = Arc::new(AtomicUsize::new(0));
    let observed_checks = online_checks.clone();
    let mut engine = crate::sync::engine::SyncEngine::new(
        files_api,
        changes_api,
        Arc::new(Mutex::new(
            Connection::open_in_memory().expect("创建内存数据库失败"),
        )),
        Arc::new(crate::sync::status_aggregator::StatusAggregator::default()),
        Vec::new(),
        0,
        0,
    );
    // 保持周期离线，使测试不访问数据库或网络；只验证通知已进入 runtime。
    engine.set_online_check(Arc::new(move || {
        observed_checks.fetch_add(1, Ordering::SeqCst);
        false
    }));
    let lease = EnginePathLease {
        guards: Some(Vec::new()),
        engine: Arc::new(engine),
        runtime: runtime.handle().clone(),
        notify_local_change: true,
    };

    // fuser 的 release 回调正是在这种没有 Tokio reactor 的工作线程上析构句柄。
    std::thread::spawn(move || drop(lease))
        .join()
        .expect("FUSE 工作线程析构租约不应 panic");

    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while online_checks.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("同步通知应在应用 runtime 中得到执行");
    });
}
