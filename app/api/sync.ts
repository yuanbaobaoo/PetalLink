/**
 * Sync API —— 同步引擎操作。
 */
export type {
  FailedItem,
  FreeableItem,
  FreeUpBatchResult,
  SyncGlobalState,
} from "./generated";
import type { SyncGlobalState } from "./generated";

// 与 Rust 服务生命周期保持一致。
const ENGINE_STATES = new Set(["stopped", "starting", "ready", "degraded", "failed", "stopping"]);

/**
 * 判断动态值是否为可安全表示的非负整数。
 */
function isNonNegativeInteger(value: unknown): value is number {
  return Number.isSafeInteger(value) && (value as number) >= 0;
}

/**
 * 校验来自 Tauri 事件的完整同步快照。
 *
 * 不接受缺字段或 revision=0 的默认对象，避免把“刷新信号”误当成真实状态。
 */
export function isSyncGlobalState(value: unknown): value is SyncGlobalState {
  // 先拒绝无法安全读取字段的输入。
  if (typeof value !== "object" || value === null) return false;
  // 事件载荷只在本函数内按动态键读取。
  const state = value as Record<string, unknown>;
  // 生命周期和隔离详情必须随同一版本的快照到达。
  if (typeof state.lifecycle !== "string" || !ENGINE_STATES.has(state.lifecycle)) return false;
  if (state.engine_error !== null && typeof state.engine_error !== "string") return false;
  if (!Array.isArray(state.isolated_paths) || !state.isolated_paths.every((path) => typeof path === "string")) return false;
  // 所有计数器必须是可精确表示的非负整数。
  const counters = [
    "revision",
    "total",
    "completed",
    "uploading",
    "downloading",
    "waiting_network",
    "failed",
    "transfer_failed",
    "conflict",
    "editing",
    "indexing_scanned_folders",
    "indexing_discovered_items",
  ];
  if (!counters.every((key) => isNonNegativeInteger(state[key]))) return false;
  // revision=0 是默认占位对象，不能覆盖已展示状态。
  if ((state.revision as number) === 0) return false;
  if (!Array.isArray(state.failed_items)) return false;
  if (!state.failed_items.every((item) => {
    if (typeof item !== "object" || item === null) return false;
    // 失败项合同只允许字符串路径和可空错误。
    const failedItem = item as Record<string, unknown>;
    return typeof failedItem.relative_path === "string"
      && (failedItem.error_message === null
        || typeof failedItem.error_message === "string");
  })) return false;
  // 布尔状态缺失会改变界面分支，因此不接受部分快照。
  if (
    typeof state.is_running !== "boolean"
    || typeof state.is_indexing !== "boolean"
    || typeof state.content_changed !== "boolean"
  ) return false;
  // 时间戳只允许有限数值或 null。
  if (
    state.last_sync_time !== null
    && (typeof state.last_sync_time !== "number"
      || !Number.isFinite(state.last_sync_time))
  ) return false;
  if (state.sync_phase !== undefined && typeof state.sync_phase !== "string") return false;
  return true;
}

/**
 * 文件本地同步状态（供删除确认用）
 */
export type { FileLocalStatus } from "./generated";
