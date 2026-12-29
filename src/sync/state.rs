//! 同步状态类型 —— SyncAction / SyncGlobalState。
//!
//! 对齐 `legacy/lib/sync/sync_state.dart`。

use serde::Serialize;
use specta::Type;

/// 首次启动正在构建云端索引。
pub(crate) const SYNC_PHASE_INDEXING_STARTUP: &str = "indexing-startup";
/// 手动刷新正在构建云端索引。
pub(crate) const SYNC_PHASE_INDEXING_MANUAL: &str = "indexing-manual";
/// 自动刷新正在执行全量云端索引。
pub(crate) const SYNC_PHASE_INDEXING_AUTO_FULL: &str = "indexing-auto-full";
/// 正在读取 Changes 增量。
pub(crate) const SYNC_PHASE_QUERYING_CHANGES: &str = "querying-changes";
/// 自动刷新正在同步云端变化。
pub(crate) const SYNC_PHASE_SYNCING_AUTO_INCREMENTAL: &str = "syncing-auto-incremental";
/// 本地 watcher 触发的同步正在运行。
pub(crate) const SYNC_PHASE_SYNCING_LOCAL: &str = "syncing-local";
/// 手动同步正在运行。
pub(crate) const SYNC_PHASE_SYNCING_MANUAL: &str = "syncing-manual";
/// 失败重试正在运行。
pub(crate) const SYNC_PHASE_SYNCING_RETRY: &str = "syncing-retry";
/// 启动恢复同步正在运行。
pub(crate) const SYNC_PHASE_SYNCING_STARTUP: &str = "syncing-startup";
/// 首次同步正在规划可信快照对应的动作。
pub(crate) const SYNC_PHASE_PLANNING_STARTUP: &str = "planning-startup";
/// 非首次同步正在规划可信快照对应的动作。
pub(crate) const SYNC_PHASE_PLANNING_SYNC: &str = "planning-sync";
/// 正在把可信云端文件树物化为本地目录和占位文件。
pub(crate) const SYNC_PHASE_MATERIALIZING_LOCAL: &str = "materializing-local";
/// 正在执行不属于本地物化的同步动作。
pub(crate) const SYNC_PHASE_EXECUTING_ACTIONS: &str = "executing-actions";

/// 同步动作类型（对齐 dart SyncActionType 枚举）
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SyncActionType {
    Upload,
    CreatePlaceholder,
    Download,
    DeleteFromCloud,
    DeleteFromLocal,
    CreateConflictCopy,
    Skip,
    CreateFolder,
    /// 本地文件改名或跨目录移动：远端保持同一 fileId，通过 Files:update 更新名称与父目录。
    MoveInCloud,
    /// 云端已删除该文件，但本地有未上传的真实修改 → 改名备份副本（保内容），
    /// 原路径腾空即满足云端删除。副本清掉占位 xattr，下轮作为全新本地文件上传。
    BackupBeforeCloudDelete,
}

/// 同步动作（对齐 dart SyncAction）
#[derive(Debug, Clone)]
pub struct SyncAction {
    /// 动作类型
    pub action_type: SyncActionType,
    /// 相对路径
    pub relative_path: Option<String>,
    /// 云端文件 ID
    pub file_id: Option<String>,
    /// 父目录 fileId
    pub parent_file_id: Option<String>,
    /// 本地绝对路径
    pub local_path: Option<String>,
    /// 云端文件元数据；Update 用其版本快照防止覆盖规划后的远端修改。
    pub cloud_file: Option<crate::drive::models::DriveFile>,
    /// 原因（日志用）
    pub reason: Option<String>,
}

/// 引擎服务状态，空闲与未启动必须可区分。
#[derive(Debug, Clone, Copy, Serialize, Default, Type, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EngineLifecycle {
    /// 尚未安装同步服务。
    #[default]
    Stopped,
    /// 初始化或等待首次云端追平。
    Starting,
    /// 同步服务已就绪。
    Ready,
    /// 部分目录隔离，其他路径继续处理。
    Degraded,
    /// 启动或必要后台服务失败。
    Failed,
    /// 正在关闭活动准入。
    Stopping,
}

/// 同步全局状态（对齐 dart SyncGlobalState，供 UI 透传）
#[derive(Debug, Clone, Serialize, Default, Type)]
pub struct SyncGlobalState {
    /// 服务是否可用，独立于周期是否繁忙。
    pub lifecycle: EngineLifecycle,
    /// 引擎初始化失败或恢复等待原因。
    pub engine_error: Option<String>,
    /// 暂停同步的目录，解除冲突后由下一轮扫描移除。
    pub isolated_paths: Vec<String>,

    /// 权威快照的进程内单调版本。
    pub revision: u64,
    pub total: u64,
    pub completed: u64,
    pub uploading: u64,
    pub downloading: u64,
    /// 因网络不可用而等待恢复的传输任务数（不属于永久失败）。
    pub waiting_network: u64,
    pub failed: u64,
    /// 传输队列中永久失败的历史任务数，与当前同步失败分开统计。
    pub transfer_failed: u64,
    /// 失败项详情（供 SyncStatusBar 失败项弹窗，最多 20 条）
    pub failed_items: Vec<FailedItem>,
    pub conflict: u64,
    /// 被暂停编辑的文件数（F-MOUNT-11）
    pub editing: u64,
    /// 引擎是否正在运行
    pub is_running: bool,
    /// 上次同步时间（毫秒 epoch）
    pub last_sync_time: Option<i64>,
    /// 是否正在索引云端目录
    pub is_indexing: bool,
    /// 已扫描的文件夹数（索引用）
    pub indexing_scanned_folders: u64,
    /// 已发现的文件总数（索引用）
    pub indexing_discovered_items: u64,
    /// 是否有目录结构变更（触发前端目录重拉）
    pub content_changed: bool,
    /// 本地已失效的占位文件（云端副本已不存在）。
    ///
    /// 这些路径本地只剩 0 字节占位符，云端内容已被删除：既不能上传成空文件，
    /// 也不应静默清理。UI 展示出来让用户决定「恢复云端副本」还是「清理本地残留」。
    pub invalid_placeholders: Vec<InvalidPlaceholder>,
    /// 本轮被安全闸门拦下的云端删除条目数。
    ///
    /// 大于 0 表示存在「疑似误删」的批量删除（例如挂载目录被清空、卷未挂载、
    /// 或一次要删掉超过阈值的文件），引擎已拒绝执行，必须由用户显式确认。
    pub blocked_cloud_deletes: u64,
    /// 本轮因同路径仍有活动任务而被暂缓的**结构性**同步动作数。
    ///
    /// 只统计删除/建目录/移动/占位等结构动作（文件传输的暂缓由传输队列自身展示）。
    /// 这些动作不是失败：等占用路径的传输任务结算（或被取消）后，下一轮会自动重试。
    /// 大于 0 时 UI 必须提示「N 项同步等待任务结束」，避免用户把暂缓当成按钮失灵。
    pub deferred_actions: u64,
    /// 当前同步阶段（供前端状态条精确显示）。None = 空闲。
    /// 值由本模块 `SYNC_PHASE_*` 常量定义；运行中不得为空。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub sync_phase: Option<String>,
}

/// 失效占位文件明细（前端提示用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct InvalidPlaceholder {
    /// 相对挂载根的路径。
    pub relative_path: String,
}

/// 失败项详情（前端失败项弹窗用）
#[derive(Debug, Clone, Serialize, Type)]
pub struct FailedItem {
    /// 相对路径（取自 sync_items.local_path）
    pub relative_path: String,
    /// 错误信息
    pub error_message: Option<String>,
    /// 该路径对应的传输任务 ID；没有对应任务（纯基线失败）时为 None。
    /// 前端据此提供「单条重试」，无需再去传输队列里翻。
    pub task_id: Option<i64>,
}

impl SyncGlobalState {
    /// 同步完成度 0.0~1.0
    pub fn progress(&self) -> f64 {
        if self.total == 0 {
            1.0
        } else {
            self.completed as f64 / self.total as f64
        }
    }
}

/// 同步动作执行结果
#[derive(Debug, Clone)]
pub struct ActionResult {
    /// 是否成功
    pub success: bool,
    /// 错误信息
    pub error_message: Option<String>,
    /// 是否延迟（稳定性检查未通过或用户编辑中）
    pub deferred: bool,
    /// 生成的云端文件（上传/建文件夹成功时）
    pub cloud_file: Option<crate::drive::models::DriveFile>,
}

impl ActionResult {
    /// 执行成功；上传/建目录成功时携带云端文件。
    pub fn ok(cloud_file: Option<crate::drive::models::DriveFile>) -> Self {
        Self {
            success: true,
            error_message: None,
            deferred: false,
            cloud_file,
        }
    }

    /// 执行失败。deferred=true 表示仅为暂时性延迟（稳定性未过/用户编辑中），
    /// 结算时不计为真失败。
    pub fn fail(error_message: impl Into<String>, deferred: bool) -> Self {
        Self {
            success: false,
            error_message: Some(error_message.into()),
            deferred,
            cloud_file: None,
        }
    }
}

/// 释放空间安全校验结果
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum FreeUpCheckResult {
    /// 可以安全释放
    Safe,
    /// 云端不存在（释放后无法找回）
    NotInCloud,
    /// 本地尚未同步到云端（有未上传修改）
    NotSynced,
}
