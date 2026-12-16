#!/usr/bin/env node
// 跨平台 sidecar 准备入口。
//
// 背景：`app/src-tauri/tauri.conf.json` 的 `beforeBuildCommand`（`npm run build:before`
// → `npm run sidecar`）与 `beforeBundleCommand`（`npm run sidecar`）在 Windows 和 Linux
// 上都会执行。UAC helper（`blushift-drive-helper.exe`）是 Windows 专属产物：
//   - Windows：调用既有 `prepare-sidecar.ps1`（cargo 构建 helper + 就绪性校验），
//     参数 `release`（tauri build）或 `debug`（tauri dev）；失败时把 PS1 退出码透传给
//     Tauri CLI，确保构建中止而不是留下不完整的安装包。
//   - 非 Windows（Linux/macOS）：helper 无法构建也不需要，打印 skip 说明并以 0 退出，
//     这样 `npx tauri build` 可以直接用未修改的 `tauri.conf.json` 跑通，Linux 源码构建
//     可复现（不再需要临时把 beforeBuildCommand/beforeBundleCommand 改成空串）。
//
// 用法：node tools/packaging/prepare-sidecar.mjs [release|debug]（默认 release）
// 退出码：0 = 成功/skip；1 = 参数错误或 helper 准备失败（错误信息透传）。

import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const PROFILES = ['release', 'debug'];
const DEFAULT_PROFILE = 'release';
const scriptDir = dirname(fileURLToPath(import.meta.url));
const ps1Path = join(scriptDir, 'prepare-sidecar.ps1');

function fail(message) {
  console.error(`[sidecar] ${message}`);
  process.exit(1);
}

const rawProfile = process.argv[2] ?? DEFAULT_PROFILE;
const profile = rawProfile.toLowerCase();
if (!PROFILES.includes(profile)) {
  fail(`未知 profile：${rawProfile}（可用值：${PROFILES.join(' / ')}）`);
}

// 非 Windows：skip（exit 0）。这是 Linux 源码构建可复现的关键——Tauri 的
// beforeBuildCommand/beforeBundleCommand 仍按原样引用 `npm run sidecar`，不 patch config。
if (process.platform !== 'win32') {
  console.log(
    `[sidecar] 平台 ${process.platform}：UAC helper 是 Windows 专属产物，跳过 sidecar 准备（profile=${profile}，exit 0）。`,
  );
  process.exit(0);
}

if (!existsSync(ps1Path)) {
  fail(`找不到 PowerShell 脚本：${ps1Path}`);
}

// Windows：调用既有 PS1（#Requires PowerShell 5.1，使用 Windows PowerShell 以匹配
// 现有打包脚本；参数用数组传递，避免路径含空格时的引号拆分问题）。
const args = [
  '-NoProfile',
  '-ExecutionPolicy',
  'Bypass',
  '-File',
  ps1Path,
  '-Profile',
  profile,
];
console.log(`[sidecar] Windows：调用 prepare-sidecar.ps1 -Profile ${profile}`);
const result = spawnSync('powershell.exe', args, { stdio: 'inherit', windowsHide: false });

if (result.error) {
  fail(`启动 PowerShell 失败：${result.error.message}`);
}
if (result.signal) {
  fail(`PowerShell 被信号终止：${result.signal}`);
}
// 透传 PS1 退出码（0 = 成功；非 0 = helper 构建/校验失败，tauri build 必须中止）。
process.exit(result.status ?? 1);
