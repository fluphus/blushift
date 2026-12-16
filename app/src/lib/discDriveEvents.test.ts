// @ts-nocheck
// 运行：node app/src/lib/discDriveEvents.test.ts
//
// 前端纯函数/事件归一化单测（离线，不访问设备/网络）。
// 本文件直接用 Node 内置模块注册扩展名解析钩子，因此不需要 @types/node；
// 生产 app 的 tsconfig 不包含 Node 类型（`@ts-nocheck` 仅作用于本测试文件）。
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

// `lib` 源码使用 Vite 风格的无扩展名相对导入；Node 直跑时补齐 `.ts`。
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      !/\.[cm]?[jt]sx?$/.test(specifier)
    ) {
      const parent = context.parentURL;
      if (parent !== undefined) {
        const base = resolve(dirname(fileURLToPath(parent)), specifier);
        for (const ext of [".ts", ".tsx", "/index.ts", "/index.tsx"]) {
          if (existsSync(base + ext)) {
            return { url: pathToFileURL(base + ext).href, shortCircuit: true };
          }
        }
      }
    }
    return nextResolve(specifier, context);
  },
});

const { normalizeDiscChangeEvent } = await import("../hooks/useDiscEvents.ts");
const { normalizeDriveLeases } = await import("../hooks/useDriveLeases.ts");

let checks = 0;

function fail(message) {
  throw new Error(message);
}

function eq(actual, expected, name) {
  checks += 1;
  if (actual !== expected) {
    fail(`${name}，预期 ${JSON.stringify(expected)}，实际 ${JSON.stringify(actual)}`);
  }
}

function notNull(value, name) {
  if (value === null || value === undefined) fail(`${name}：结果为 null`);
  return value;
}

function lease(drive) {
  return {
    drive,
    kind: "playback",
    kindLabel: "播放中",
    jobId: null,
    phase: null,
    percent: null,
    pid: 4321,
    note: null,
    heldForSeconds: 12,
    stale: false,
    staleReason: null,
  };
}

/* ─── disc://event：Linux sr0 不能被 /^[A-Z]$/ 丢弃 ───────────────────── */

const linuxInserted = notNull(
  normalizeDiscChangeEvent({
    kind: "inserted",
    drive: "sr0",
    discKind: "uhdBluRay",
    label: "DISC",
    at: "2026-12-11T00:00:00Z",
  }),
  "Linux sr0 插入事件",
);
eq(linuxInserted.drive, "sr0", "Linux sr0 盘符保留");
eq(linuxInserted.kind, "inserted", "Linux sr0 事件类型");
eq(linuxInserted.discKind, "uhdBluRay", "Linux sr0 光盘类型");
eq(linuxInserted.label, "DISC", "Linux sr0 卷标");

const devPath = notNull(
  normalizeDiscChangeEvent({ kind: "ejected", drive: "/dev/sr0", at: "at" }),
  "Linux /dev/sr0 弹盘事件",
);
eq(devPath.drive, "sr0", "/dev/sr0 归一化为 sr0");
eq(devPath.discKind, undefined, "ejected 不带 discKind");
eq(devPath.label, undefined, "ejected 不带 label");

const upperSlot = notNull(
  normalizeDiscChangeEvent({ kind: "updated", drive: "SR10", at: "at" }),
  "Linux 大写槽位事件",
);
eq(upperSlot.drive, "sr10", "SR10 归一化为 sr10");

const windowsDrive = notNull(
  normalizeDiscChangeEvent({ kind: "inserted", drive: "f:", at: "at" }),
  "Windows 盘符事件",
);
eq(windowsDrive.drive, "F", "Windows f: 归一化为 F");

for (const invalid of ["sda", "", "sr36", "sr00", "/dev/sda", "1"]) {
  eq(
    normalizeDiscChangeEvent({ kind: "inserted", drive: invalid, at: "at" }),
    null,
    `非法盘符 ${JSON.stringify(invalid)} 丢弃`,
  );
}
eq(normalizeDiscChangeEvent({ kind: "inserted", drive: null, at: "at" }), null, "null 盘符丢弃");
eq(
  normalizeDiscChangeEvent({ kind: "inserted", drive: "sr0", at: "at", label: 42 }),
  null,
  "非字符串 label 丢弃",
);
eq(
  normalizeDiscChangeEvent({ kind: "inserted", drive: "sr0", at: "at", discKind: "cd" }),
  null,
  "未知 discKind 丢弃",
);
eq(
  normalizeDiscChangeEvent({ kind: "exploded", drive: "sr0", at: "at" }),
  null,
  "未知事件类型丢弃",
);
eq(normalizeDiscChangeEvent(null), null, "null payload 丢弃");

const originalPayload = {
  kind: "inserted",
  drive: "/dev/sr0",
  discKind: "bluRay",
  label: "ORIG",
  at: "at",
};
normalizeDiscChangeEvent(originalPayload);
eq(originalPayload.drive, "/dev/sr0", "归一化不修改后端原始 payload");

/* ─── disc_lease_snapshot：Linux sr0 租约不能被丢弃 ───────────────────── */

const leases = normalizeDriveLeases([
  lease("sr0"),
  lease("F"),
  lease("/dev/sr10"),
  lease("sda"),
  { ...lease("sr1"), kind: 7 },
  { ...lease("sr2"), kind: "" },
  null,
]);
eq(leases.length, 3, "仅保留 3 条合法租约");
eq(leases[0].drive, "sr0", "Linux sr0 租约保留");
eq(leases[1].drive, "F", "Windows F 租约保留");
eq(leases[2].drive, "sr10", "/dev/sr10 租约归一化");
eq(leases[0].kind, "playback", "租约类型保留");
eq(leases[0].heldForSeconds, 12, "租约已持有时长保留");

const { chooseLanguage } = await import("../i18n/locale.ts");
const busy = normalizeDriveLeases([
  { ...lease("sr1"), kind: "cd_rip", kindLabel: null },
  { ...lease("F"), kind: "bd_rip", kindLabel: "不可信文案" },
  { ...lease("G"), kind: "future", kindLabel: "" },
  { ...lease("H"), kind: "cdRip", kindLabel: "" },
]);
eq(busy.length, 4, "无文案、未知操作的占用都必须保留");
eq(busy[0].kind, "cdRip", "原生 CD 任务号归一化");
eq(busy[1].kind, "bdRip", "原生 BD 任务号归一化");
eq(busy[2].kindLabel, "使用中", "未知租约仍标记忙碌");
eq(busy[3].kind, busy[0].kind, "兼容驼峰标识");
chooseLanguage("en");
eq(busy[1].kindLabel, "Blu-ray Rip", "原有光驱快照可切换语言");
chooseLanguage("ja");
eq(busy[0].kindLabel, "CD リッピング", "无服务端标签仍显示日文");
chooseLanguage("system");

const devLease = lease("/dev/sr0");
const normalizedDevLease = normalizeDriveLeases([devLease])[0];
eq(normalizedDevLease.drive, "sr0", "/dev/sr0 租约归一化为 sr0");
eq(devLease.drive, "/dev/sr0", "租约归一化不修改原始快照");
eq(normalizeDriveLeases([]).length, 0, "空租约快照");

console.log(`[ok] discDriveEvents：${checks} 项断言全部通过`);
