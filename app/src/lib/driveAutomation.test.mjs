// node --test app/src/lib/driveAutomation.test.mjs。所有读写均使用内存中的模拟 IPC。
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  createAutomationSession, driveHasWork, drivePolicy, hasHeadlessWork, triggerBlocked, triggerNotice,
  mergeHeadlessForm, reviewChoices, validateReviewSelection, withDrivePolicy,
} from "./driveAutomation.ts";

const key = "device:" + "a".repeat(64);
const drive = { drive: "F", policyKey: key };
const settings = {
  enabled: false, videoEnabled: false, outputDir: "/video", cdEnabled: true, mkvScope: "main",
  startOnLogin: false, drivePolicies: { "slot:F": "observe", "slot:sr2": "backup" },
  futureField: "preserve",
};

function review(id, drive = "F", reason = "manual") {
  return {
    reviewId: id, drive, reason, titles: {
      drive, titles: [0, 3, 5, 7].map((id) => ({ id, suspectedFake: id === 5 })),
      guide: { recommendedIds: [3, 0, 5, 99, 0], needsReview: false, matches: [] },
    },
  };
}
const first = review("initial");
const other = review("other", "sr2", "similar");

function status(...reviews) {
  return {
    settings, phase: reviews.length ? "review" : "idle", active: false,
    reviews, activeRuns: [], pendingDrives: [], queuedDrives: [], pendingDelaySeconds: null,
  };
}

test("手动服务与监听失败都要区分运行状态和已保存偏好", () => {
  assert.equal(triggerBlocked(null), false);
  assert.equal(triggerBlocked(status()), false);
  const automatic = { ...status(), settings: { ...settings, enabled: true }, triggerState: "ready" };
  assert.equal(triggerBlocked(automatic), false);
  assert.equal(triggerNotice(automatic), null);
  for (const triggerState of ["disabled", "unavailable"]) {
    const current = { ...automatic, triggerState };
    assert.equal(triggerBlocked(current), true);
    assert.equal(triggerNotice(current).includes("--no-daemon"), triggerState === "disabled");
    assert.equal(current.settings.enabled, true);
  }
});

test("设备优先，回退槽位，跟随全局时移除当前光驱的两个键", () => {
  assert.equal(drivePolicy(settings, drive), "observe");
  assert.equal(drivePolicy(settings, { drive: "f:" }), "observe");
  assert.equal(drivePolicy(settings, { drive: "/dev/SR2" }), "backup");
  assert.equal(drivePolicy({ ...settings, drivePolicies: undefined }, drive), "inherit");
  const changed = withDrivePolicy(settings, drive, "observe", "smart");
  assert.deepEqual(changed, { ...settings, drivePolicies: { ...settings.drivePolicies, [key]: "smart" } });
  assert.equal(drivePolicy(changed, { drive: "G", policyKey: key }), "smart");
  assert.equal(drivePolicy(changed, { drive: "F", policyKey: "device:" + "b".repeat(64) }), "observe");
  const reset = withDrivePolicy(changed, drive, "smart", "inherit");
  assert.deepEqual(reset.drivePolicies, { "slot:sr2": "backup" });
  assert.equal(drivePolicy(reset, drive), "inherit");
  const linux = withDrivePolicy(reset, { drive: "/dev/sr35", policyKey: "" }, "inherit", "review");
  assert.equal(linux.drivePolicies["slot:sr35"], "review");
  assert.throws(() => withDrivePolicy(reset, { drive: "/dev/sr36" }, "inherit", "backup"));
  assert.equal(drivePolicy(settings, drive), "observe");
});

test("全局草稿只修改对应字段，保留异步更新的光驱策略、开关和未知字段，冲突不覆盖", () => {
  const latest = { ...settings, enabled: true, cdEnabled: false, futureField: "new",
    drivePolicies: { [key]: "backup", "slot:sr2": "review" } };
  const draft = { ...settings, outputDir: "/other", mkvScope: "smart" };
  assert.deepEqual(mergeHeadlessForm(latest, settings, draft),
    { ...latest, outputDir: "/other", mkvScope: "smart" });
  assert.throws(() => mergeHeadlessForm({ ...latest, outputDir: "/different" }, settings, draft));
  assert.throws(() => withDrivePolicy(latest, drive, "observe", "review"));
  assert.equal(withDrivePolicy(latest, drive, "observe", "backup"), latest);
});

test("光盘类型仅顺序变化时不覆盖其他客户端，不重复提交已生效的全局设置", async () => {
  const base = { ...settings, allowedDiscKinds: ["dvd", "bd"] };
  const edited = { ...settings, allowedDiscKinds: ["bd", "dvd"], outputDir: "/changed" };
  const latest = { ...settings, allowedDiscKinds: ["uhd"] };
  assert.deepEqual(mergeHeadlessForm(latest, base, edited), { ...latest, outputDir: "/changed" });
  assert.deepEqual(base.allowedDiscKinds, ["dvd", "bd"]);
  const applied = { ...latest, outputDir: "/changed" };
  const session = createAutomationSession({
    get: async () => ({ ...status(other), settings: applied }),
    set: async () => assert.fail("未修改设置，不应重复写入"),
  });
  const result = await session.save("save", (now) => mergeHeadlessForm(now.settings, base, edited));
  assert.equal(result.settings, applied);
  assert.deepEqual(result.reviews, [other]);
});

test("推荐不含假轨、重复或无效编号，纠错可选非推荐标题，旧版、相似或重复光盘不默认全选", () => {
  assert.deepEqual([...reviewChoices(first).initial], [3, 0]);
  assert.deepEqual([...reviewChoices(first).selectable], [0, 3, 7]);
  assert.deepEqual([...reviewChoices(first).recommended], [3, 0]);
  for (const reason of ["similar", "duplicate", "ambiguous"]) {
    assert.equal(reviewChoices(review("r", "F", reason)).initial.size, 0);
  }
  const manual = review("r");
  manual.titles.guide.needsReview = true;
  assert.equal(reviewChoices(manual).initial.size, 0);
  delete manual.titles.guide;
  assert.equal(reviewChoices(manual).initial.size, 0);
  validateReviewSelection(manual, [7]);
  validateReviewSelection(manual, null);
  for (const ids of [[], [0, 0], [3, 5], [99], [-1]]) {
    assert.throws(() => validateReviewSelection(manual, ids));
  }
  manual.titles.titles.push({ id: 0, suspectedFake: true });
  assert.throws(() => validateReviewSelection(manual, [0]));
  for (const id of [-1, 0.1, 0x1_0000_0000, Number.NaN]) {
    manual.titles.titles.push({ id, suspectedFake: false });
    assert.throws(() => validateReviewSelection(manual, [id]));
  }
  manual.titles.drive = "G";
  assert.equal(reviewChoices(manual).selectable.size, 0);
});

test("逐驱动保存重读最新全局设置，防止并发覆盖和较早的刷新结果回滚", async () => {
  const delayedRead = Promise.withResolvers();
  const latest = { ...settings, outputDir: "/changed", startOnLogin: true };
  const saved = [];
  const session = createAutomationSession({
    status: () => delayedRead.promise,
    get: async () => ({ ...status(), settings: latest, settingsRevision: "new" }),
    set: async (value, revision) => {
      assert.equal(revision, "new");
      saved.push(value);
      return { ...status(), settings: value };
    },
  });
  const slow = session.refresh();
  const write = session.save("policy", (now) => withDrivePolicy(now.settings, drive, "observe", "review"));
  await assert.rejects(session.save("save", () => settings));
  await write;
  delayedRead.resolve(status());
  await slow;
  assert.deepEqual(saved, [{ ...latest, drivePolicies: { ...latest.drivePolicies, [key]: "review" } }]);
  assert.deepEqual(session.getSnapshot().status.settings, saved[0]);
  assert.equal(session.getSnapshot().action, null);
});

test("多驱选片隔离，忽略发送 null，重复确认和过期编号不会二次调用 IPC", async () => {
  const reply = Promise.withResolvers();
  const calls = [];
  const session = createAutomationSession({
    status: async () => status(first, other),
    resolve: async (id, ids) => {
      calls.push([id, ids]);
      return id === "initial" ? reply.promise : status();
    },
  });
  await session.refresh();
  session.select("initial", new Set([7]));
  session.select("other", new Set([3]));
  await session.refresh();
  assert.deepEqual([...session.getSnapshot().selections.get("initial")], [7]);
  const submit = session.resolve(first, [7]);
  await assert.rejects(session.resolve(first, null));
  reply.resolve(status(other));
  await submit;
  assert.deepEqual([...session.getSnapshot().selections.keys()], ["other"]);
  await assert.rejects(session.resolve(first, [7]));
  await assert.rejects(session.resolve(other, [5]));
  await assert.rejects(session.resolve(other, []));
  await session.resolve(other, null);
  assert.deepEqual(calls, [["initial", [7]], ["other", null]]);
  assert.equal(session.getSnapshot().selections.size, 0);
});

test("提交选片时暂停整体保存，另一光驱仍可独立修改策略并保留当前选片", async () => {
  const reply = Promise.withResolvers();
  let current = status(first);
  const writes = [];
  const session = createAutomationSession({
    status: async () => current,
    get: async () => current,
    set: async (settings) => {
      writes.push(settings);
      current = { ...current, settings };
      return current;
    },
    resolve: () => reply.promise,
  });
  const stop = session.subscribe(() => {});
  try {
    await session.refresh();
    session.select("initial", new Set([7]));
    const save = session.resolve(first, [7]);
    await assert.rejects(session.save("save", () => ({ ...settings, enabled: true })));
    await session.save("policy", (now) => withDrivePolicy(now.settings, { drive: "sr2" }, "backup", "smart"));
    assert.deepEqual(writes, [{ ...settings, drivePolicies: { "slot:F": "observe", "slot:sr2": "smart" } }]);
    assert.deepEqual([...session.getSnapshot().selections.get("initial")], [7]);
    current = { ...current, reviews: [] };
    reply.resolve(status());
    await save;
    await session.refresh();
    assert.equal(session.getSnapshot().status.settings.drivePolicies["slot:sr2"], "smart");
    assert.deepEqual(session.getSnapshot().status.reviews, []);
  } finally {
    stop();
  }
});

test("换盘立即清除旧选择，读请求和后端迟到的旧编号不能让它重新出现", async () => {
  const delayedRead = Promise.withResolvers();
  let read = async () => status(first, other);
  const session = createAutomationSession({ status: () => read() });
  await session.refresh();
  session.select("initial", new Set([3]));
  session.select("other", new Set([0]));
  read = () => delayedRead.promise;
  const slow = session.refresh();
  session.invalidate("f:");
  assert.deepEqual(session.getSnapshot().status.reviews, [other]);
  delayedRead.resolve(status(first));
  await slow;
  read = async () => status(first, other);
  await session.refresh();
  assert.deepEqual(session.getSnapshot().status.reviews, [other]);
  const next = review("new-disc");
  read = async () => status(next, other);
  await session.refresh();
  assert.deepEqual(session.getSnapshot().status.reviews, [next, other]);
  assert.deepEqual([...session.getSnapshot().selections.keys()], ["other"]);
  await assert.rejects(session.resolve(first, null));
});

test("同一台正在使用的光驱禁止提交，其他光驱可提交，冲突后只核对状态不重试写入", async () => {
  const busy = { ...status(first, other), active: true, activeRuns: [{ drive: "F:" }] };
  assert.equal(driveHasWork(busy, "F"), true);
  assert.equal(driveHasWork(busy, "/dev/sr2"), false);
  assert.equal(driveHasWork({ ...status(), pendingDrives: [{ drive: "sr2" }] }, "/dev/sr2"), true);
  const calls = [];
  let next = busy;
  const session = createAutomationSession({
    status: async () => next,
    resolve: async (id) => { calls.push(id); next = status(first); throw new Error("HEADLESS_REVIEW_STALE"); },
  });
  const unlisten = session.subscribe(() => {});
  try {
    await session.refresh();
    await assert.rejects(session.resolve(first, [3]));
    await assert.rejects(session.resolve(other, [0]), /HEADLESS_REVIEW_STALE/);
    await session.refresh();
    assert.deepEqual(calls, ["other"]);
    assert.deepEqual(session.getSnapshot().status.reviews, [first]);
  } finally {
    unlisten();
  }
});

test("只在实际运行、排队或倒计时时共用单次轮询，空闲、待确认、卸载后停止", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  assert.equal(hasHeadlessWork({ ...status(), pendingDelaySeconds: 0 }), true);
  assert.equal(hasHeadlessWork({ ...status(), queuedDrives: [{ drive: "F" }] }), true);
  assert.equal(hasHeadlessWork({ ...status(), activeRuns: [{ drive: "F" }] }), true);
  const waiting = { ...status(), pendingDrives: [{ drive: "F", remainingSeconds: 1 }] };
  const replies = [status(), waiting, status(first), waiting];
  let reads = 0;
  const session = createAutomationSession({ status: async () => replies[reads++] });
  const stopA = session.subscribe(() => {});
  const stopB = session.subscribe(() => {});
  await Promise.all([session.refresh(), session.refresh()]);
  t.mock.timers.tick(60000);
  assert.equal(reads, 1);
  await session.refresh();
  t.mock.timers.tick(2500);
  assert.equal(reads, 3);
  await session.refresh(); // 与尚未返回的轮询合并。
  assert.equal(hasHeadlessWork(session.getSnapshot().status), false);
  t.mock.timers.tick(60000);
  assert.equal(reads, 3);
  await session.refresh();
  stopA();
  stopB();
  t.mock.timers.tick(60000);
  assert.equal(reads, 4);
});

test("确认慢盘时可处理另一台，较早的全量回包和期间的定时读数不能恢复已忽略的请求", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const slow = Promise.withResolvers();
  const progress = Promise.withResolvers();
  const calls = [];
  let fresh = status(first, other);
  let readingProgress = false;
  const session = createAutomationSession({
    status: () => readingProgress ? progress.promise : Promise.resolve(fresh),
    resolve: (id, titles) => {
      calls.push([id, titles]);
      if (id === first.reviewId) return slow.promise;
      fresh = status(first);
      return Promise.resolve(fresh);
    },
  });
  const stop = session.subscribe(() => {});
  try {
    await session.refresh();
    const save = session.resolve(first, [0, 3]);
    assert.equal(session.getSnapshot().resolving.get("initial"), "save");
    await session.resolve(other, null);
    assert.deepEqual(session.getSnapshot().status.reviews, [first]);
    await assert.rejects(session.resolve(first, [7]));
    readingProgress = true;
    t.mock.timers.tick(2500);
    assert.equal(session.getSnapshot().reading, true);
    readingProgress = false;
    fresh = status();
    slow.resolve(status(other));
    await save;
    progress.resolve(status(first, other));
    await session.refresh();
    assert.deepEqual(session.getSnapshot().status.reviews, []);
    assert.equal(session.getSnapshot().resolving.size, 0);
    assert.deepEqual(calls, [["initial", [0, 3]], ["other", null]]);
  } finally {
    stop();
  }
});

test("换盘后旧操作返回，不能将同一槽位的新请求误删或带回旧选择", async () => {
  const slow = Promise.withResolvers();
  const replacement = review("replacement");
  let fresh = status(first);
  const session = createAutomationSession({
    status: async () => fresh,
    resolve: () => slow.promise,
  });
  const stop = session.subscribe(() => {});
  try {
    await session.refresh();
    const save = session.resolve(first, [0]);
    session.invalidate("F");
    fresh = status(replacement);
    await session.refresh();
    session.select("replacement", new Set([7]));
    slow.resolve(status());
    await save;
    await session.refresh();
    assert.deepEqual(session.getSnapshot().status.reviews, [replacement]);
    assert.deepEqual([...session.getSnapshot().selections.get("replacement")], [7]);
  } finally {
    stop();
  }
});

test("页面已有枚举可识别漏报的退盘、换卷或同槽换驱，不把忙盘的临时不可读当退盘", async () => {
  const source = { ...drive, label: "MOVIE", ready: true, mediaPresent: true };
  for (const changed of [
    { ...source, label: null, ready: false, mediaPresent: false },
    { ...source, label: "OTHER" },
    { ...source, policyKey: "device:" + "c".repeat(64) },
  ]) {
    let reads = 0;
    let next = status(first, other);
    const session = createAutomationSession({ status: async () => { reads++; return next; } });
    await session.refresh();
    session.observeDrive(source);
    session.observeDrive({ ...source, ready: false, mediaPresent: undefined, label: null });
    assert.deepEqual(session.getSnapshot().status.reviews, [first, other]);
    session.observeDrive(changed);
    assert.deepEqual(session.getSnapshot().status.reviews, [other]);
    assert.equal(reads, 1);
    await session.refresh();
    assert.deepEqual(session.getSnapshot().status.reviews, [other]);
    const replacement = review("F-replacement");
    next = status(replacement, other);
    await session.refresh();
    session.observeDrive({ ...source, label: "NEW DISC" });
    assert.deepEqual(session.getSnapshot().status.reviews, [replacement, other]);
  }
});
