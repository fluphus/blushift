#Requires -Version 5.1
<#
.SYNOPSIS
    构建 UAC helper（blushift-drive-helper.exe），并做 profile 隔离的就绪性检查。

.DESCRIPTION
    背景：Blushift 的 UAC 提权 helper 是同一 crate 的第二个 bin
    （`app/src-tauri/src/bin/blushift-drive-helper.rs`）。主程序运行期按
    `std::env::current_exe().parent()/blushift-drive-helper.exe` 定位它，因此 helper
    必须与主 exe 同目录。

    R50 修复（审查报告 Blocking 2 / Minor 7 / Minor 10）：
      - **不再**把 helper 复制进 `app/src-tauri/binaries/`（旧 resources staging 方案）：
        Tauri 2 构建时会自动把同一 package 的所有 bin（含 `src/bin/` 第二 bin）以
        “external binaries” 形式打进 NSIS 安装包，且每 bin 仅一条 File 指令。
        旧方案既造成 .gitkeep 被安装、helper 重复 File 指令，又让 `tauri dev` 监听
        binaries/ 写入触发重编、并存在 debug/release 交叉污染；
      - 现在只做“构建 + 定位 + 校验”：release 产物位于 `target\release\`，debug 产物位于
        `target\debug\`（`tauri dev` 直接使用，天然按 profile 隔离，绝不进入安装包）；
      - 尊重 `CARGO_TARGET_DIR`；`-TargetTriple` 现在会真正传给 `cargo build --target`，
        产物按 `<target>\<triple>\<profile>\` 定位（Minor 10）；
      - 构建顺序保证：`beforeBuildCommand`（npm run build:before → npm run sidecar）与
        `beforeBundleCommand`（npm run sidecar）都会先构建 helper，失败即中止 tauri build。

.PARAMETER Profile
    release（默认，给 tauri build）或 debug（给 tauri dev）。

.PARAMETER TargetTriple
    目标三元组（可选；不传则用 host）。传入时等价于 `cargo build --target <triple>`，
    产物目录相应为 `target\<triple>\<profile>\`。

.EXAMPLE
    powershell -File tools/packaging/prepare-sidecar.ps1
    powershell -File tools/packaging/prepare-sidecar.ps1 -Profile debug
#>
[CmdletBinding()]
param(
    [ValidateSet('release', 'debug')]
    [string]$Profile = 'release',
    [string]$TargetTriple
)

. "$PSScriptRoot\common.ps1"

$exitCode = 0
try {
    Ensure-CargoOnPath

    $helperBinName = 'blushift-drive-helper'
    $helperSource = Join-Path $script:TauriDir "src\bin\$helperBinName.rs"
    $binariesDir = Join-Path $script:TauriDir 'binaries'

    if (-not (Test-Path -LiteralPath $helperSource)) {
        throw "找不到 helper 源文件：$helperSource（若 UAC helper 被移除，请同步移除 tauri.conf.json 的 bundle.targets/打包脚本相关逻辑）"
    }

    # 仅在显式传 -TargetTriple 时才给 cargo 传 --target（否则与 tauri build 一样用 host
    # 产物目录 target\release\，否则 bundler 在 target\release 找不到 helper）。
    $explicitTriple = [bool]$TargetTriple
    if (-not $TargetTriple) {
        $cargoHost = (& cargo -vV 2>$null | Select-String -Pattern '^host:' | Select-Object -First 1)
        if ($cargoHost) {
            $TargetTriple = (($cargoHost -split ':', 2)[1]).Trim()
        }
        else {
            $TargetTriple = 'x86_64-pc-windows-msvc'
        }
    }

    $tripleLabel = 'host，不传 --target'
    if ($explicitTriple) { $tripleLabel = '--target 显式指定' }
    Write-Section "构建 UAC helper（$helperBinName，$Profile，$TargetTriple；$tripleLabel）"
    Write-Note "CARGO_TARGET_DIR：$(Get-CargoTargetDir)"

    $cargoArgs = @(
        'build',
        '--manifest-path', (Join-Path $script:TauriDir 'Cargo.toml'),
        '--bin', $helperBinName
    )
    if ($explicitTriple) {
        $cargoArgs += @('--target', $TargetTriple)
    }
    if ($Profile -eq 'release') {
        $cargoArgs += '--release'
    }
    Write-Note "cargo $($cargoArgs -join ' ')"
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --bin $helperBinName 失败（exit=$LASTEXITCODE）"
    }

    $artifactTriple = if ($explicitTriple) { $TargetTriple } else { $null }
    $builtHelper = Resolve-CargoArtifactPath -Profile $Profile -TargetTriple $artifactTriple -FileName "$helperBinName.exe"
    Assert-FileExists -Path $builtHelper -Description "cargo 构建产物（$($helperBinName).exe）"
    $builtItem = Get-Item -LiteralPath $builtHelper
    if ($builtItem.Length -lt 100KB) {
        throw "helper 构建产物大小异常（$($builtItem.Length) B）：$builtHelper"
    }
    $pe = Assert-PeArchitecture -Path $builtHelper -Expected 'x64' -Description 'UAC helper'
    if ($Profile -eq 'release' -and $pe.Subsystem -eq 3) {
        Write-Warn "release helper 为控制台子系统（PE Subsystem=3）；发布加固项：在 helper 源码嵌 /MANIFESTUAC 或 GUI 子系统（见 docs/PACKAGING.md）。"
    }

    # 清理旧版 staging 遗留文件（R50 之前的 resources 方案产物，已不再参与打包）。
    $legacyStaging = Join-Path $binariesDir "$helperBinName.exe"
    if (Test-Path -LiteralPath $legacyStaging) {
        Remove-Item -LiteralPath $legacyStaging -Force -ErrorAction SilentlyContinue
        Write-Warn "已清理旧版 resources staging 遗留文件：$legacyStaging（R50 起 helper 由 Tauri 自动随包，不再经 binaries/）"
    }

    Write-Host ("    helper ：{0}" -f $builtHelper)
    Write-Host ("    大小   ：{0}（{1} B）" -f (Format-Bytes ([long]$builtItem.Length)), $builtItem.Length)
    Write-Host ("    SHA256 ：{0}" -f (Get-FileSha256Hex -Path $builtHelper))
    Write-Host ("    PE     ：{0}（Subsystem={1}）" -f $pe.Architecture, $pe.Subsystem)
    Write-Host ''
    if ($Profile -eq 'release') {
        Write-Host "helper 就绪：tauri build 会把它随包安装到 `$INSTDIR\blushift-drive-helper.exe（与主 exe 同目录）" -ForegroundColor Green
    }
    else {
        Write-Host "debug helper 就绪：与 target\debug\blushift.exe 同目录（tauri dev 使用；不会进入发布安装包）" -ForegroundColor Green
    }
}
catch {
    Write-Host ''
    Write-Host "helper 准备失败：$($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
exit $exitCode
