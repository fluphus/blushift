/**
 * R109：标题预览 URL / 参数构造纯函数测试（**不访问光驱、不启动 mpv、不发 IPC**）。
 *
 * 运行：`node app/src/lib/titlePreview.test.ts`
 * （Node ≥ 22.18 内置 TypeScript type-stripping；仅用本地纯函数。）
 *
 * 覆盖：物理 BD/UHD、ISO、BDMV 目录、dev 设备、DVD（盘/ISO/目录）、缺 sourceMpls、
 * 非法盘符/来源/标题 id、窗口模式（仅设备参数、无 fullscreen/OSC/disc-menu/危险参数）、
 * 租约占用判定（物理盘/dev 盘符占租约；ISO/BDMV 目录不占）。
 */

import { discMenuPlan, titlePreviewPlan } from "./titlePreview.ts";
import type { TitlePreviewPlanInput } from "./titlePreview.ts";

let assertions = 0;
const failures: string[] = [];

function check(name: string, condition: boolean): void {
  assertions += 1;
  if (!condition) failures.push(name);
}

function eq(name: string, actual: unknown, expected: unknown): void {
  const actualText = JSON.stringify(actual);
  const expectedText = JSON.stringify(expected);
  check(`${name}（actual=${actualText}，expect=${expectedText}）`, actualText === expectedText);
}

/** 构造输入（默认：物理 BD 标题 0，源 mpls 800）。 */
function input(overrides: Partial<TitlePreviewPlanInput>): TitlePreviewPlanInput {
  return {
    sourceKind: "disc",
    drive: "F",
    sourceValue: "",
    mediaKind: "blu_ray",
    sourceMpls: 800,
    titleId: 0,
    ...overrides,
  };
}

/** 解析成功的 plan；失败时把原因记成失败并返回 null。 */
function planOk(name: string, overrides: Partial<TitlePreviewPlanInput>) {
  const result = titlePreviewPlan(input(overrides));
  if (!result.ok) {
    failures.push(`${name}（不应失败，但 reason=${result.reason}）`);
    return null;
  }
  return result.plan;
}

/** 解析失败的原因码；成功时把原因记成失败并返回 null。 */
function planFail(name: string, overrides: Partial<TitlePreviewPlanInput>) {
  const result = titlePreviewPlan(input(overrides));
  if (result.ok) {
    failures.push(`${name}（应失败，但构造出 ${result.plan.url}）`);
    return null;
  }
  return result;
}

for (const [drive, device] of [["F", "F:"], ["sr10", "/dev/sr10"]]) {
  for (const isDvd of [false, true]) {
    const arg = `--${isDvd ? "dvd" : "bluray"}-device=${device}`;
    const menu = discMenuPlan(drive, isDvd);
    eq("菜单 URL", menu.url, isDvd ? "dvd://menu" : "bd://menu");
    eq("全屏菜单", menu.extraArgs, ["--disc-menu=yes", arg, "--no-osc", "--no-osd-bar", "--fullscreen=yes"]);
    const preview = planOk("菜单与预览共用同一光驱", { drive, mediaKind: isDvd ? "dvd" : "blu_ray" });
    eq("预览设备", preview?.extraArgs, [arg]);
    eq("预览租约", preview?.occupiedDrive, drive);
  }
}

/* ─── 1. 物理光盘：BD / UHD → bd://mpls/<sourceMpls> + --bluray-device=F: ─── */

{
  const plan = planOk("物理 BD：URL/参数", { mediaKind: "blu_ray", sourceMpls: 800, titleId: 3 });
  if (plan !== null) {
    eq("物理 BD：kind", plan.kind, "bd");
    eq("物理 BD：url", plan.url, "bd://mpls/800");
    eq("物理 BD：extraArgs", plan.extraArgs, ["--bluray-device=F:"]);
    eq("物理 BD：占用租约盘符", plan.occupiedDrive, "F");
    check("物理 BD：label 含 mpls", plan.label.includes("bd://mpls/800"));
  }
}

{
  // 小写盘符 + 带冒号输入统一规范化为大写 `X:`。
  const plan = planOk("物理 UHD：盘符规范化", {
    mediaKind: "blu_ray",
    drive: "g:",
    sourceMpls: 1,
    titleId: 5,
  });
  if (plan !== null) {
    eq("物理 UHD：extraArgs", plan.extraArgs, ["--bluray-device=G:"]);
    eq("物理 UHD：occupiedDrive", plan.occupiedDrive, "G");
  }
}

/* ─── 2. ISO 来源（BD）：同 URL + --bluray-device=<iso 路径>，不占租约 ─── */

{
  const iso = "D:\\Movies\\disc.iso";
  const plan = planOk("BD ISO：URL/参数", {
    sourceKind: "iso",
    sourceValue: iso,
    mediaKind: "blu_ray",
    sourceMpls: 42,
    titleId: 2,
  });
  if (plan !== null) {
    eq("BD ISO：url", plan.url, "bd://mpls/42");
    eq("BD ISO：extraArgs", plan.extraArgs, [`--bluray-device=${iso}`]);
    eq("BD ISO：不占租约", plan.occupiedDrive, null);
  }
}

/* ─── 3. BDMV 目录来源：同 URL + --bluray-device=<目录路径>，不占租约 ─── */

{
  const dir = "E:\\backup\\DISC";
  const plan = planOk("BDMV 目录：URL/参数", {
    sourceKind: "file",
    sourceValue: dir,
    mediaKind: "blu_ray",
    sourceMpls: 800,
    titleId: 0,
  });
  if (plan !== null) {
    eq("BDMV 目录：url", plan.url, "bd://mpls/800");
    eq("BDMV 目录：extraArgs", plan.extraArgs, [`--bluray-device=${dir}`]);
    eq("BDMV 目录：不占租约", plan.occupiedDrive, null);
  }
}

/* ─── 4. dev 设备来源：原样传给 mpv；盘符设备占租约 ─── */

{
  const plan = planOk("dev 盘符：URL/参数", {
    sourceKind: "dev",
    sourceValue: "\\\\.\\F:",
    mediaKind: "blu_ray",
    sourceMpls: 9,
    titleId: 1,
  });
  if (plan !== null) {
    eq("dev 盘符：extraArgs", plan.extraArgs, ["--bluray-device=\\\\.\\F:"]);
    eq("dev 盘符：occupiedDrive", plan.occupiedDrive, "F");
  }
}

{
  const plan = planOk("Linux 设备路径按光驱占用租约", {
    sourceKind: "dev",
    sourceValue: "/dev/sr0",
    mediaKind: "blu_ray",
    sourceMpls: 9,
    titleId: 1,
  });
  if (plan !== null) {
    eq("Linux 设备路径：extraArgs", plan.extraArgs, ["--bluray-device=/dev/sr0"]);
    eq("Linux 设备路径：occupiedDrive", plan.occupiedDrive, "sr0");
  }
}

/* ─── 5. DVD：dvd://<titleId> + --dvd-device（盘/ISO/目录；不依赖 sourceMpls）─── */

{
  const plan = planOk("DVD 光盘：URL/参数", {
    mediaKind: "dvd",
    sourceMpls: null,
    titleId: 0,
  });
  if (plan !== null) {
    eq("DVD 光盘：kind", plan.kind, "dvd");
    eq("DVD 光盘：url", plan.url, "dvd://0");
    eq("DVD 光盘：extraArgs", plan.extraArgs, ["--dvd-device=F:"]);
    eq("DVD 光盘：occupiedDrive", plan.occupiedDrive, "F");
  }
}

{
  // 即使 MakeMKV 也给了 sourceMpls，DVD 仍按 dvd://<titleId>（不使用 mpls）。
  const plan = planOk("DVD 忽略 mpls", { mediaKind: "dvd", sourceMpls: 7, titleId: 3 });
  if (plan !== null) eq("DVD 忽略 mpls：url", plan.url, "dvd://3");
}

{
  const iso = "D:\\dvd\\movie.iso";
  const plan = planOk("DVD ISO：URL/参数", {
    sourceKind: "iso",
    sourceValue: iso,
    mediaKind: "dvd",
    sourceMpls: null,
    titleId: 2,
  });
  if (plan !== null) {
    eq("DVD ISO：url", plan.url, "dvd://2");
    eq("DVD ISO：extraArgs", plan.extraArgs, [`--dvd-device=${iso}`]);
    eq("DVD ISO：不占租约", plan.occupiedDrive, null);
  }
}

{
  const dir = "E:\\dvd\\VIDEO_TS_DISC";
  const plan = planOk("DVD 目录：URL/参数", {
    sourceKind: "file",
    sourceValue: dir,
    mediaKind: "dvd",
    sourceMpls: null,
    titleId: 1,
  });
  if (plan !== null) {
    eq("DVD 目录：url", plan.url, "dvd://1");
    eq("DVD 目录：extraArgs", plan.extraArgs, [`--dvd-device=${dir}`]);
  }
}

/* ─── 6. 缺 sourceMpls 且非 DVD → 失败（不猜）；未知媒体类型有 mpls 仍可预览 ─── */

{
  const fail = planFail("缺 mpls 非 DVD：禁用原因", {
    mediaKind: "blu_ray",
    sourceMpls: null,
    titleId: 4,
  });
  if (fail !== null) {
    eq("缺 mpls 非 DVD：原因码", fail.code, "PREVIEW_MISSING_MPLS");
    check("缺 mpls 非 DVD：原因可展示", fail.reason.startsWith("[PREVIEW_MISSING_MPLS]"));
    check("缺 mpls 非 DVD：原因含标题 id", fail.reason.includes("#4"));
  }
}

{
  const fail = planFail("未知媒体且缺 mpls：禁用", { mediaKind: "unknown", sourceMpls: null });
  if (fail !== null) eq("未知媒体且缺 mpls：原因码", fail.code, "PREVIEW_MISSING_MPLS");
}

{
  // 媒体类型未知但 MakeMKV 给了 playlist：仍可安全映射（mediaKind 只是展示信息）。
  const plan = planOk("未知媒体有 mpls：可预览", {
    mediaKind: "unknown",
    sourceMpls: 6,
    titleId: 0,
  });
  if (plan !== null) eq("未知媒体有 mpls：url", plan.url, "bd://mpls/6");
}

/* ─── 7. 非法输入 → 明确失败（不猜测）────────────────────────────────── */

{
  const fail = planFail("disc 无盘符：禁用", { sourceKind: "disc", drive: "" });
  if (fail !== null) eq("disc 无盘符：原因码", fail.code, "PREVIEW_INVALID_DRIVE");
}

{
  const fail = planFail("disc 非法盘符：禁用", { sourceKind: "disc", drive: "ZZ:" });
  if (fail !== null) eq("disc 非法盘符：原因码", fail.code, "PREVIEW_INVALID_DRIVE");
}

{
  const fail = planFail("iso 相对路径：禁用", {
    sourceKind: "iso",
    sourceValue: "relative\\disc.iso",
  });
  if (fail !== null) eq("iso 相对路径：原因码", fail.code, "PREVIEW_INVALID_SOURCE");
}

{
  const fail = planFail("file 空来源：禁用", { sourceKind: "file", sourceValue: "   " });
  if (fail !== null) eq("file 空来源：原因码", fail.code, "PREVIEW_INVALID_SOURCE");
}

{
  const fail = planFail("dev 空来源：禁用", { sourceKind: "dev", sourceValue: "" });
  if (fail !== null) eq("dev 空来源：原因码", fail.code, "PREVIEW_INVALID_SOURCE");
}

{
  const fail = planFail("负数标题 id：禁用", { titleId: -1 });
  if (fail !== null) eq("负数标题 id：原因码", fail.code, "PREVIEW_INVALID_SOURCE");
}

{
  const fail = planFail("非整数 mpls：禁用", { sourceMpls: 1.5 });
  if (fail !== null) eq("非整数 mpls：原因码", fail.code, "PREVIEW_MISSING_MPLS");
}

/* ─── 8. 窗口模式 / 安全参数：只允许单个设备参数，无全屏/OSC/菜单/危险参数 ─── */

{
  const bd = planOk("BD 安全参数", { mediaKind: "blu_ray", sourceMpls: 800 });
  if (bd !== null) {
    eq("BD：恰好一个 extraArgs", bd.extraArgs.length, 1);
    check("BD：参数仅为 --bluray-device=", bd.extraArgs[0].startsWith("--bluray-device="));
    check("BD：不强制全屏", !bd.extraArgs.some((arg) => arg.startsWith("--fullscreen")));
    check("BD：不改 OSC", !bd.extraArgs.some((arg) => arg.includes("osc")));
    check("BD：不进入菜单", !bd.extraArgs.some((arg) => arg.startsWith("--disc-menu")));
    check("BD：url 为 mpls 直选（非菜单）", bd.url.startsWith("bd://mpls/"));
  }
}

{
  const dvd = planOk("DVD 安全参数", { mediaKind: "dvd", sourceMpls: null });
  if (dvd !== null) {
    eq("DVD：恰好一个 extraArgs", dvd.extraArgs.length, 1);
    check("DVD：参数仅为 --dvd-device=", dvd.extraArgs[0].startsWith("--dvd-device="));
    check("DVD：不强制全屏", !dvd.extraArgs.some((arg) => arg.startsWith("--fullscreen")));
    check("DVD：url 为具体标题（非 menu）", dvd.url.startsWith("dvd://") && dvd.url !== "dvd://menu");
  }
}

/* ─── 9. 结果汇总（失败即非零退出）──────────────────────────────────── */

if (failures.length > 0) {
  console.error(`[FAIL] titlePreviewPlan：${failures.length} 项失败`);
  for (const failure of failures) console.error(` - ${failure}`);
  throw new Error(`${failures.length} assertions failed`);
}

console.log(`[ok] titlePreviewPlan：${assertions} 项断言全部通过（未访问光驱、未启动 mpv）`);
