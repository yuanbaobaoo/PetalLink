//! PetalLink 应用装配 —— 状态构造、命令注册、事件桥接。
//!
//! 对齐 `legacy/lib/app.dart` 的 ProviderScope 装配职责。

use std::sync::Arc;
use tauri::Manager;

/// OAuth 授权与 token 生命周期。
pub mod auth;
/// Tauri 命令入口。
pub mod commands;
/// 应用级常量。
pub mod constants;
/// 配置、日志与路径基础设施。
pub mod core;
/// SQLite 数据访问层。
mod data;
/// 华为云盘 API 客户端。
pub mod drive;
/// 统一错误模型。
pub mod error;
/// Tauri IPC 合同与 TypeScript bindings。
pub mod ipc;
/// 本地挂载与文件监听（对 crate 外开放以支撑拖拽导入复制的集成测试）。
pub mod mount;
/// 桌面平台集成。
pub mod platform;
/// 应用全局运行时（服务单例、引擎与 FUSE 会话生命周期）。
pub mod runtime;
/// 双向同步引擎。
pub mod sync;
/// Linux 按需云盘的 FUSE 用户态文件系统。
#[cfg(target_os = "linux")]
pub mod virtual_fs;

/// 日志初始化：三路输出（默认 INFO，对齐 dart `initLogger`）。
/// - stdout fmt（控制台，debug 带颜色）
/// - 滚动文件 fmt（`<support_dir>/logs`，每日轮转，完整持久日志供导出）
/// - 环形缓冲 Layer（供设置页日志查看，最近 1000 条）
///
/// 之前只装 fmt(stdout)，缓冲恒空 → 日志查看页空白；文件 sink 也缺位 → 无可导出。
pub fn init_logger() {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};

    // 默认过滤器：业务模块 INFO 起步；tauri_plugin_updater 关闭——静默检查失败已由
    // 前端按退避间隔重试（stores/updater.ts），手动检查失败在 UI 呈现，插件的 ERROR
    // 只会在网络不可达时周期性刷日志且不承载用户可见信息。排查更新问题时可用 RUST_LOG 覆盖。
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,petal_link_lib=info,tauri_plugin_updater=off"));

    let stdout_layer = fmt::layer()
        .with_target(false)
        .with_ansi(cfg!(debug_assertions));

    let buffer_layer = crate::core::logging::LogBufferLayer;

    // 滚动文件日志（每日轮转）。目录不可用时降级为 stdout+buffer，不阻断启动。
    // 用 match 两分支各自构造 + try_init，规避静态类型下条件层无法统一类型的约束。
    let _ = match crate::core::logging::log_dir() {
        Ok(dir) => {
            let _ = std::fs::create_dir_all(&dir);
            let appender = tracing_appender::rolling::daily(&dir, "PetalLink.log");
            tracing_subscriber::registry()
                .with(filter)
                .with(stdout_layer)
                .with(
                    fmt::layer()
                        .with_writer(appender)
                        .with_ansi(false)
                        .with_target(true),
                )
                .with(buffer_layer)
                .try_init()
        }
        Err(e) => {
            eprintln!("日志目录不可用，跳过文件日志：{e}");
            tracing_subscriber::registry()
                .with(filter)
                .with(stdout_layer)
                .with(buffer_layer)
                .try_init()
        }
    };
    // 启动时清理超期日志（保留 30 天）
    crate::core::logging::cleanup_old_logs();
}

/// 加载 .env（开发期便利）。
pub fn load_env() {
    if let Ok(env_vars) = dotenvy::dotenv() {
        tracing::info!(path = ?env_vars, "已加载 .env 配置");
    } else {
        tracing::debug!(".env 不存在或加载失败，使用默认/构建期注入的配置");
    }
    if let Ok(secret) = std::env::var("HWCLOUD_CLIENT_SECRET") {
        constants::set_env_secret(secret);
    }
    if let Ok(client_id) = std::env::var("HWCLOUD_CLIENT_ID") {
        constants::set_env_client_id(client_id);
    }
}

/// 仅记住用户主动调整的窗口大小与最大化状态。
///
/// 不持久化可见性、全屏、装饰或位置：
/// - 可见性由手动启动、`--hidden` 与托盘逻辑统一控制；
/// - Wayland 不允许客户端可靠决定窗口位置，跨显示器恢复位置也容易落到屏幕外。
fn remembered_window_state_flags() -> tauri_plugin_window_state::StateFlags {
    use tauri_plugin_window_state::StateFlags;

    StateFlags::SIZE | StateFlags::MAXIMIZED
}

/// 装配 Tauri 插件、命令与生命周期钩子，并启动桌面应用事件循环。
pub fn run() {
    init_logger();
    load_env();

    let ipc_builder = ipc::builder();

    tracing::info!(
        bundle_id = constants::BUNDLE_IDENTIFIER,
        pid = std::process::id(),
        version = constants::APP_VERSION,
        "PetalLink 启动中"
    );

    let app = tauri::Builder::default()
        // 单实例守护：第二个进程启动时直接退出（已运行实例聚焦到前台）。
        // 防止双进程各自监听同一挂载目录 → 互相触发 sync cycle
        // → 基于 stale cloud_tree 误判「本地新建」疯狂上传。必须最先注册。
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // 第二实例尝试启动。
            // 若新实例带 --hidden（登录启动项重复触发），不显示窗口；
            // 否则是用户手动打开 → 聚焦已运行实例的主窗口。
            // 关键：若 app 此前因关窗拦截进入 accessory 模式，必须切回 regular 才能响应用户输入，
            // 否则窗口虽 show 但所有按钮点不动（accessory app 不接收鼠标事件）。
            let is_hidden = argv.iter().any(|a| a == "--hidden");
            if let Some(w) = app.get_webview_window("main") {
                if !is_hidden {
                    let _ = w.show();
                    let _ = w.set_focus();
                    #[cfg(target_os = "macos")]
                    crate::platform::activation::set_regular();
                }
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(remembered_window_state_flags())
                .build(),
        )
        .invoke_handler(ipc_builder.invoke_handler())
        // 托盘可用时关窗仅隐藏到后台；托盘不可用时放行关闭，避免无入口后台进程。
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if !platform::activation::should_real_quit()
                        && platform::activation::is_tray_icon_visible()
                    {
                        api.prevent_close();
                        let _ = window.hide();
                        #[cfg(target_os = "macos")]
                        platform::activation::set_accessory();
                    }
                }
                // 窗口获焦：若此前因关窗/Cmd+Q 拦截进入 accessory 模式，切回 regular 恢复可交互。
                // 覆盖所有恢复路径（最小化恢复、Dock 点击、单实例 show、托盘点击等），
                // 确保 accessory 模式下窗口恢复后能正常接收输入。
                tauri::WindowEvent::Focused(true) => {
                    #[cfg(target_os = "macos")]
                    platform::activation::ensure_regular_if_was_accessory();
                }
                _ => {}
            }
        })
        .setup(move |app| {
            // 插件负责唤醒已运行的窗口。即使插件并发绑定失败，也绝不允许第二个写入者进入。
            let support = core::config_store::support_dir()?;
            match core::instance::acquire(&support) {
                Ok(Some(lease)) => { app.manage(lease); }
                Ok(None) => {
                    tracing::warn!(pid = std::process::id(), "已有实例占用应用数据目录，退出重复进程");
                    std::process::exit(0);
                }
                Err(error) => {
                    tracing::error!(%error, "无法确认应用数据目录独占权，终止启动");
                    return Err(error.into());
                }
            }
            ipc_builder.mount_events(app);
            // 最早阶段：根据 --hidden 参数设置 activationPolicy
            platform::activation::init_activation_policy();
            // ★ macOS 必须最早安装：拦截 Dock/Cmd+Q 退出，防止直接杀进程
            platform::activation::install_terminate_interceptor();
            // Linux SIGTERM/SIGINT 默认会绕过 Tauri RunEvent；转成正常退出以先卸载 FUSE。
            platform::shutdown::install_signal_handler(app.handle().clone());
            // ★ 检测上次崩溃标记（panic hook 写入），记录到日志后清理
            if let Ok(support) = crate::core::config_store::support_dir() {
                let marker = support.join("last_crash.marker");
                if marker.exists() {
                    if let Ok(content) = std::fs::read_to_string(&marker) {
                        tracing::warn!(
                            crash = %content.trim(),
                            "检测到上次启动异常退出（last_crash.marker），详情见上次日志末尾"
                        );
                    }
                    let _ = std::fs::remove_file(&marker);
                }
            }
            // 统一展示名：dev 配置把 productName 覆盖成 `PetalLink-Dev`，
            // 窗口标题、托盘菜单与 tooltip 全部跟着带 `-Dev`，两个包一眼可区分。
            let display_name = crate::constants::display_name(app.handle());
            if let Some(window) = app.get_webview_window("main") {
                if let Err(error) = window.set_title(&crate::constants::app_full_title(&display_name)) {
                    tracing::warn!(%error, "设置窗口标题失败");
                }
            }
            // 创建系统托盘
            platform::tray::setup(app.handle());

            // ★ macOS 启动期清理：若 LaunchAgent 已启用，移除 Login Items 中的重复项。
            //   避免「LaunchAgent 带 --hidden」+「Login Items 不带 --hidden」双重启动，
            //   Login Items 触发 single-instance 回调顶出窗口。
            if platform::launch_at_login::is_enabled() {
                platform::launch_at_login::remove_from_login_items(&display_name);
            }

            // 手动启动 → 显示主窗口并聚焦；登录启动（--hidden）→ 仅保留托盘图标后台运行。
            if platform::activation::is_launched_manually() {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                    tracing::info!("手动启动：显示主窗口");
                }
            } else {
                tracing::info!("--hidden 模式：主窗口保持隐藏，仅保留托盘图标");
            }

            // 加载配置（仅一次，token 检测 + 引擎初始化共用）
            let mut config = core::config_store::ConfigStore::load().unwrap_or_default();
            tracing::info!(mount = %config.mount_dir, configured = config.mount_configured, "配置加载成功");

            // ★ 最优先：token 丢失但旧配置/缓存仍在 → 先清空再走后续流程。
            // 首次安装 config 默认 mount_configured=false → 跳过清理。
            {
                use crate::auth::token_store::global_store;
                let logged_in = global_store()
                    .load()
                    .ok()
                    .flatten()
                    .is_some();
                if !logged_in && config.mount_configured {
                    commands::cleanup_orphan_state();
                    // 清理后磁盘 config 已变（mount_configured=false），重新加载
                    config = core::config_store::ConfigStore::load().unwrap_or_default();
                }
            }

            // 初始化 MountManager + SyncEngine（仅当已配置目录且已登录）
            if config.mount_configured {
                let abs_dir = config.expanded_mount_dir();
                let m = Arc::new(mount::manager::MountManager::new(&abs_dir));
                if m.ensure_mount_dir().is_ok() {
                    commands::set_mount_manager(m);
                    tracing::info!("MountManager 已初始化");
                    if let Err(error) = commands::ensure_engine_started(app.handle()) {
                        // 能力探测等安装前检查失败时清除已注入但不可用的 MountManager。
                        commands::drop_runtime();
                        tracing::error!(%error, "SyncEngine 初始化失败");
                    }
                }
            }

            // 应用托盘图标可见性，并同步退出拦截标志。
            platform::tray::set_tray_visible(app.handle(), config.show_tray_icon);

            tracing::info!("PetalLink 初始化完成");
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("运行 PetalLink 时出错");

    // 托盘可用时退出请求隐藏到后台；托盘退出/重启/关机等真实退出执行 flush。
    app.run(|handle, event| match event {
        tauri::RunEvent::ExitRequested { api, code, .. } => {
            // 托盘隐藏时后台保活无退出入口，不再拦截，直接真退出
            if !platform::activation::should_real_quit()
                && platform::activation::is_tray_icon_visible()
                && code.is_none()
            {
                api.prevent_exit();
                if let Some(w) = handle.get_webview_window("main") {
                    let _ = w.hide();
                }
                #[cfg(target_os = "macos")]
                platform::activation::set_accessory();
            }
        }
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            // macOS：关窗/Cmd+Q 被拦截后进程仍在后台（accessory 无 Dock 图标）。
            // 此时用户再次点击应用图标，系统不会新建进程，只发 Reopen 事件
            // （single-instance 回调也不会触发），必须在此顶出主窗口，
            // 否则窗口永远隐藏，表现为「退出后再启动界面弹不出来」。
            if !platform::activation::should_real_quit() {
                if let Some(w) = handle.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
                #[cfg(target_os = "macos")]
                platform::activation::set_regular();
            }
        }
        tauri::RunEvent::Exit => {
            crate::core::net_guard::shutdown_probe();
            platform::shutdown::flush_with_timeout(handle);
        }
        _ => {}
    });
}

#[cfg(test)]
mod window_state_tests {
    use super::remembered_window_state_flags;
    use tauri_plugin_window_state::StateFlags;

    #[test]
    fn remembers_only_size_and_maximized_state() {
        let flags = remembered_window_state_flags();

        assert!(flags.contains(StateFlags::SIZE));
        assert!(flags.contains(StateFlags::MAXIMIZED));
        assert!(!flags.intersects(
            StateFlags::POSITION
                | StateFlags::VISIBLE
                | StateFlags::DECORATIONS
                | StateFlags::FULLSCREEN
        ));
    }
}
