/**
 * 全应用「当前光驱」单一事实来源（审计 D12）。
 *
 * 背景：光盘页（OpticalHub 槽位）、批量诊断页（DriveWorkspacePanel 的 `selected`）、
 * 抓取工作区（DiscRipPanel 的 `drive`）、CD 页（CdPanel 的 `drive`）与高级页
 * （MakemkvDriveDetailsCard 的 `drive`）原本各存一份「当前光驱」，切页/跨页后互相不一致
 * （硬件页选的是 G，光盘页还停在 F）。本模块把「当前光驱盘符」合并为一个模块级 store：
 *
 * - **单一事实来源**：值为大写盘符 `A`–`Z` 或 `null`（无选择）。只同步盘符，不同步
 *   介质工作流（影碟/音乐 CD）与本地媒体槽位——那些仍由各页自己的状态决定；
 * - **持久化**：写入 `localStorage`（隐私模式/不可用时退化为仅内存共享，不抛错）；
 * - **订阅**：`useSyncExternalStore` + 模块级订阅者，同窗口多页即时同步；另监听
 *   `storage` 事件，多窗口同步同一选择；
 * - **不伪造/不自动动作**：读取持久化记录时只做盘符格式校验，非法/缺失 → `null`
 *   （无选择），由各页保留原有「无光驱/未选择 → 首个可用光驱」本地回退；
 *   本模块**不触发**光驱枚举、盘片探测、SPTI/UAC、挂载或播放，选中/回退仍由页面在
 *   已有的只读枚举流程内写入。
 */

import { useSyncExternalStore } from "react";
import { normalizeDriveId } from "./format.ts";

/** localStorage 键（新键；缺失/非法一律按「无选择」处理，不读取其它缓存猜测）。 */
export const SELECTED_DRIVE_STORAGE_KEY = "blushift.selected-drive.v1";

/**
 * 归一化用户/持久化输入为跨平台光驱 ID（唯一实现见 `lib/format.ts`）：
 * - Windows：`"F"` / `"f"` / `"F:"` → `"F"`；
 * - Linux：`"sr0"` / `"SR0"` / `"/dev/sr0"` → `"sr0"`（只接受 0–35）；
 * - 其余（路径、多字符、越界编号、空串、`null`）返回 `null`（无选择）。不猜测、不截断。
 */
export function normalizeSelectedDrive(input: unknown): string | null {
  if (typeof input !== "string") return null;
  return normalizeDriveId(input);
}

function readPersistedDrive(): string | null {
  if (typeof window === "undefined") return null;
  try {
    return normalizeSelectedDrive(
      window.localStorage.getItem(SELECTED_DRIVE_STORAGE_KEY),
    );
  } catch {
    // localStorage 不可用（隐私模式/配额）：退化为仅内存共享，不影响功能。
    return null;
  }
}

let currentDrive: string | null = readPersistedDrive();
const subscribers = new Set<() => void>();

function notify(): void {
  for (const listener of subscribers) listener();
}

/** 当前选中的光驱盘符（`useSyncExternalStore` 的 getSnapshot；原始类型，引用稳定）。 */
export function getSelectedDrive(): string | null {
  return currentDrive;
}

/** 订阅「当前光驱」变化；返回退订函数。 */
export function subscribeSelectedDrive(listener: () => void): () => void {
  subscribers.add(listener);
  return () => {
    subscribers.delete(listener);
  };
}

/**
 * 写入「当前光驱」（全应用唯一写入口）。
 *
 * - 归一化后与当前值相同则不通知（避免各页回退/同步互相触发）；
 * - `null` / 非法值 = 清空选择（其它页保留各自的「未选择」回退）；
 * - localStorage 写入失败不影响内存共享；
 * - **不触发**任何光驱枚举/探测/UAC/挂载/播放：调用方仍负责原有的只读刷新与守卫。
 */
export function setSelectedDrive(next: string | null): void {
  const normalized = normalizeSelectedDrive(next);
  if (normalized === currentDrive) return;
  currentDrive = normalized;
  if (typeof window !== "undefined") {
    try {
      if (normalized === null) {
        window.localStorage.removeItem(SELECTED_DRIVE_STORAGE_KEY);
      } else {
        window.localStorage.setItem(SELECTED_DRIVE_STORAGE_KEY, normalized);
      }
    } catch {
      // 持久化失败只影响重启后记忆，不影响本次共享。
    }
  }
  notify();
}

/**
 * 多窗口/刷新同步：另一个窗口写入时本窗口 store 跟随；非法/缺失按「无选择」处理。
 * 模块级只注册一次监听（应用生命周期内常驻，无副作用）。
 */
function handleStorageEvent(event: StorageEvent): void {
  if (event.key !== SELECTED_DRIVE_STORAGE_KEY) return;
  const next = normalizeSelectedDrive(event.newValue);
  if (next === currentDrive) return;
  currentDrive = next;
  notify();
}

if (typeof window !== "undefined") {
  window.addEventListener("storage", handleStorageEvent);
}

/**
 * React 绑定：各页读同一份「当前光驱」；写入统一用 {@link setSelectedDrive}。
 *
 * 服务端/非浏览器渲染时 getServerSnapshot 返回当前快照（本应用无 SSR，仅为类型完整）。
 */
export function useSelectedDrive(): string | null {
  return useSyncExternalStore(
    subscribeSelectedDrive,
    getSelectedDrive,
    getSelectedDrive,
  );
}
