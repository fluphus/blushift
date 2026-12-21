import { tr } from "../i18n/text.ts";
import { deviceKey } from "./driveHardware.ts";
import { normalizeDriveId } from "./format.ts";
import type {
  DriveSummary,
  HeadlessDrivePolicy,
  HeadlessReviewDto,
  HeadlessSettings,
  HeadlessStatusDto,
} from "./types.ts";

export type DrivePolicyChoice = "inherit" | HeadlessDrivePolicy;

export function triggerBlocked(status: HeadlessStatusDto | null) {
  return status?.triggerState === "disabled" || status?.triggerState === "unavailable";
}

export function triggerNotice(status: HeadlessStatusDto | null) {
  switch (status?.triggerState) {
    case "disabled":
      return tr("服务以手动模式启动。要在插盘后自动备份，请去掉启动参数 --no-daemon 或 --dry-run 并重启服务。");
    case "unavailable":
      return tr("无法监听插盘。请检查光驱访问权限并重启 Blushift。");
    default:
      return null;
  }
}

function policyKeys(drive: DriveSummary) {
  const id = normalizeDriveId(drive.drive);
  if (!id) throw new Error(tr("光驱已切换，请重新读取。"));
  const slot = `slot:${id}`;
  return { slot, key: drive.policyKey?.trim() || slot };
}

export function drivePolicy(settings: HeadlessSettings, drive: DriveSummary): DrivePolicyChoice {
  const { slot, key } = policyKeys(drive);
  return settings.drivePolicies?.[key] ?? settings.drivePolicies?.[slot] ?? "inherit";
}

/** 用刚读取的完整设置合并指定光驱，绝不连带打开总开关、改写其他设备或保存全局草稿。 */
export function withDrivePolicy(
  current: HeadlessSettings, drive: DriveSummary, expected: DrivePolicyChoice, choice: DrivePolicyChoice,
): HeadlessSettings {
  const { slot, key } = policyKeys(drive);
  const actual = drivePolicy(current, drive);
  if (actual === choice) return current;
  if (actual !== expected) throw new Error(tr("这台光驱的设置已更改，请核对后重新选择。"));
  const drivePolicies = { ...current.drivePolicies };
  if (choice === "inherit") {
    // 也要移除当前槽位的旧值，否则删除设备键后仍会回落到单独设置。
    delete drivePolicies[key];
    delete drivePolicies[slot];
  } else {
    drivePolicies[key] = choice;
  }
  return { ...current, drivePolicies };
}

/** 后端接收完整设置。只叠加本次全局表单中实际改过的字段，保留新字段和最新设备策略。 */
export function mergeHeadlessForm(
  current: HeadlessSettings, base: HeadlessSettings, edited: HeadlessSettings,
): HeadlessSettings {
  const changes: Partial<HeadlessSettings> = {};
  for (const field of Object.keys(edited) as (keyof HeadlessSettings)[]) {
    if (field === "drivePolicies") continue;
    // 复选框集合与顺序无关。其它客户端保存的顺序不能被表单排序误判为用户修改。
    const value = (source: HeadlessSettings) => JSON.stringify(
      field === "allowedDiscKinds" && source.allowedDiscKinds ? [...source.allowedDiscKinds].sort() : source[field],
    );
    const previous = value(base);
    const proposed = value(edited);
    if (proposed === previous) continue;
    const latest = value(current);
    if (latest === proposed) continue;
    if (latest !== previous) {
      throw new Error(tr("部分设置已在别处更改。请重新载入设置，再修改并保存。"));
    }
    Object.assign(changes, { [field]: edited[field] });
  }
  return Object.keys(changes).length ? { ...current, ...changes } : current;
}

/** 待确认不是执行中的任务，只有实际工作、排队或倒计时才需要刷新进度。 */
export function hasHeadlessWork(status: HeadlessStatusDto | null): boolean {
  return !!status && !!(status.active || status.activeRuns?.length || status.queuedDrives?.length ||
    status.pendingDrives?.length || status.pendingDelaySeconds != null);
}

export function driveHasWork(status: HeadlessStatusDto, drive: string): boolean {
  const id = normalizeDriveId(drive);
  const sameDrive = (item: { drive: string }) => normalizeDriveId(item.drive) === id;
  return !!(status.activeRuns?.some(sameDrive) || status.queuedDrives?.some(sameDrive) ||
    status.pendingDrives?.some(sameDrive) || (status.active && normalizeDriveId(status.drive) === id));
}

/** 只接纳同盘的有效编号。显式假轨及有歧义的重复编号均不允许经推荐或手选提交。 */
export function reviewChoices(review: HeadlessReviewDto) {
  const { titles } = review;
  const selectable = new Set<number>();
  const blocked = new Set<number>();
  const drive = normalizeDriveId(review.drive);
  if (drive && (titles.drive == null || normalizeDriveId(titles.drive) === drive)) {
    for (const title of titles.titles) {
      const id = title.id;
      if (!Number.isInteger(id) || id < 0 || id > 0xffff_ffff || title.suspectedFake || selectable.has(id)) {
        blocked.add(id);
        selectable.delete(id);
      } else if (!blocked.has(id)) {
        selectable.add(id);
      }
    }
  }
  const recommended = new Set(titles.guide?.recommendedIds?.filter((id) => selectable.has(id)));
  // 手动策略可以沿用明确的推荐。需要消歧或疑似重复时，由用户明确勾选。
  const initial = review.reason === "manual" && !titles.similarLongTitles && !titles.guide?.needsReview
    ? recommended : new Set<number>();
  return { selectable, recommended, initial };
}

export function validateReviewSelection(review: HeadlessReviewDto, ids: number[] | null): void {
  if (ids === null) return;
  const { selectable } = reviewChoices(review);
  if (!ids.length || ids.some((id) => !selectable.has(id)) || new Set(ids).size !== ids.length) {
    throw new Error(tr("所选视频已失效，请重新选片。"));
  }
}

interface HeadlessTransport {
  status: () => Promise<HeadlessStatusDto>;
  get: () => Promise<HeadlessStatusDto>;
  set: (settings: HeadlessSettings, expectedRevision?: string) => Promise<HeadlessStatusDto>;
  resolve: (reviewId: string, titleIds: number[] | null) => Promise<HeadlessStatusDto>;
}

type Action = "policy" | "save" | "run" | "cancel";
type ReviewAction = { reviewId: string; mode: "save" | "ignore" };

interface Snapshot {
  status: HeadlessStatusDto | null;
  action: Action | null;
  resolving: ReadonlyMap<string, ReviewAction["mode"]>;
  reading: boolean;
  readError: unknown;
  selections: ReadonlyMap<string, ReadonlySet<number>>;
}

/**
 * 设置页进入后常驻，光驱页随设备和介质重挂。两个入口共用同一份运行快照、
 * 一条进度定时器和写入锁，防止旧读数回滚已处理的选片，或两次整体保存相互覆盖。
 */
export function createAutomationSession(io: HeadlessTransport) {
  const listeners = new Set<() => void>();
  const retired = new Map<string, string>();
  const seen = new Map<string, { reviewId: string; device: string; label: string | null }>();
  let snapshot: Snapshot = {
    status: null, action: null, reading: false, readError: null, selections: new Map(), resolving: new Map(),
  };
  let generation = 0;
  let reading: Promise<void> | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;

  function update(change: Partial<Snapshot>) {
    snapshot = { ...snapshot, ...change };
    for (const listener of listeners) listener();
  }

  function accept(next: HeadlessStatusDto) {
    const reviews = next.reviews?.filter((item) =>
      item.reviewId && retired.get(normalizeDriveId(item.drive) ?? item.drive) !== item.reviewId);
    const selections = new Map<string, ReadonlySet<number>>();
    for (const review of reviews ?? []) {
      const previous = snapshot.selections.get(review.reviewId);
      if (previous) selections.set(review.reviewId, previous);
    }
    update({ status: { ...next, reviews }, selections, readError: null });
  }

  function schedule() {
    clearTimeout(timer);
    if (!listeners.size || snapshot.action || reading ||
        (!snapshot.resolving.size && !hasHeadlessWork(snapshot.status))) return;
    timer = setTimeout(() => void refresh(), snapshot.readError ? 10000 : 2500);
  }

  function subscribe(listener: () => void) {
    listeners.add(listener);
    if (listeners.size === 1) schedule();
    return () => {
      listeners.delete(listener);
      if (!listeners.size) clearTimeout(timer);
    };
  }

  function refresh(loadSettings = false): Promise<void> {
    if (snapshot.action) return Promise.resolve();
    if (reading) return reading;
    const request = ++generation;
    clearTimeout(timer);
    update({ reading: true });
    reading = (loadSettings ? io.get() : io.status()).then(
      (next) => { if (generation === request) accept(next); },
      (error) => { if (generation === request) update({ readError: error }); },
    ).finally(() => {
      if (generation !== request) return;
      reading = undefined;
      update({ reading: false });
      schedule();
    });
    return reading;
  }

  function supersedeReads() {
    reading = undefined;
    clearTimeout(timer);
    return ++generation;
  }

  function retire(review: HeadlessReviewDto) {
    if (!snapshot.status?.reviews?.some((item) => item.reviewId === review.reviewId)) return;
    const id = normalizeDriveId(review.drive) ?? review.drive;
    seen.delete(id);
    retired.set(id, review.reviewId);
    accept(snapshot.status);
  }

  function invalidate(drive: string) {
    // 事件可能早于后台状态更新。旧请求及新快照里已退盘的同一 reviewId 都不能恢复。
    supersedeReads();
    const id = normalizeDriveId(drive);
    const old = snapshot.status?.reviews?.find((item) => normalizeDriveId(item.drive) === id);
    if (old) retire(old);
    update({ reading: false });
    schedule();
  }

  /** 复用页面已有的枚举，覆盖 watcher 漏发事件的情况。暂时读不到卷不等于退盘。 */
  function observeDrive(drive: DriveSummary) {
    const id = normalizeDriveId(drive.drive);
    if (!id) return;
    const review = snapshot.status?.reviews?.find((item) => normalizeDriveId(item.drive) === id);
    if (!review) return;
    const previous = seen.get(id);
    const device = drive.policyKey || deviceKey(drive);
    const same = previous?.reviewId === review.reviewId;
    if (drive.mediaPresent === false || (same && (previous.device !== device ||
        (previous.label && drive.label && previous.label !== drive.label)))) {
      invalidate(id);
      return;
    }
    seen.set(id, { reviewId: review.reviewId, device, label: drive.label || (same ? previous.label : null) });
  }

  async function execute(action: Action | ReviewAction, operation: () => Promise<HeadlessStatusDto>) {
    if (snapshot.action || (action === "save" && snapshot.resolving.size) ||
        (typeof action !== "string" && snapshot.resolving.has(action.reviewId))) {
      throw new Error(tr("正在处理上一次操作，请稍候。"));
    }
    const request = supersedeReads();
    if (typeof action === "string") {
      update({ action, reading: false });
    } else {
      // 只锁这一条和会影响全部光驱的设置保存，其它光驱仍可选择、提交和取消。
      update({ resolving: new Map(snapshot.resolving).set(action.reviewId, action.mode), reading: false });
      schedule();
    }
    let applied = false;
    try {
      const next = await operation();
      if (generation === request) {
        accept(next);
        applied = true;
      }
      return next;
    } finally {
      if (typeof action === "string") {
        update({ action: null });
      } else {
        const resolving = new Map(snapshot.resolving);
        resolving.delete(action.reviewId);
        update({ resolving });
      }
      // 其他窗口先处理、换盘或多驱并发返回时，丢弃操作期间的读数，核对一次最新状态。
      if (!applied && listeners.size) {
        supersedeReads();
        void refresh();
      } else schedule();
    }
  }

  function save(action: "save" | "policy", edit: (now: HeadlessStatusDto) => HeadlessSettings) {
    return execute(action, async () => {
      const now = await io.get();
      const settings = edit(now);
      return settings === now.settings ? now : io.set(settings, now.settingsRevision);
    });
  }

  function select(reviewId: string, ids: ReadonlySet<number>) {
    if (snapshot.resolving.has(reviewId) || !snapshot.status?.reviews?.some((review) => review.reviewId === reviewId)) return;
    update({ selections: new Map(snapshot.selections).set(reviewId, ids) });
  }

  async function resolve(review: HeadlessReviewDto, ids: number[] | null) {
    const current = snapshot.status?.reviews?.find((item) =>
      item.reviewId === review.reviewId && item.drive === review.drive);
    if (!current) throw new Error(tr("这张光盘的选片请求已失效。"));
    validateReviewSelection(current, ids);
    if (ids !== null && snapshot.status && driveHasWork(snapshot.status, current.drive)) {
      throw new Error(tr("光驱正在使用中。"));
    }
    const { reviewId } = current;
    return execute({ reviewId, mode: ids === null ? "ignore" : "save" }, async () => {
      const next = await io.resolve(reviewId, ids);
      // 慢盘返回期间其他光驱可能已更新。先撤下已处理的请求，不能让迟到的读数恢复按钮。
      retire(current);
      return next;
    });
  }

  return { getSnapshot: () => snapshot, subscribe, refresh, invalidate, observeDrive, execute, save, select, resolve };
}
