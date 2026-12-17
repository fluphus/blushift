#Requires -Version 5.1
<#
.SYNOPSIS
    Blushift “offline” 发布包：在 NSIS per-user 安装包内附 mpv + 便携 JRE + cyanrip + flac
    （BD/DVD 播放 + CD 抓轨全功能离线包）。

.DESCRIPTION
    从 .scratch\mpv-full（mpv v0.42.0 full 解压目录）、.scratch\jre8\jdk8u514-b01-jre
    （Temurin 8u514 JRE）、.scratch\cd-deps\cyanrip-win64.exe 与 flac-1.5.0-win.zip
    （R67 起纳入 CD 后端）复制必需文件到 staging，然后通过 tauri `--config` 资源映射打进
    NSIS 安装包，最终落地为 <安装目录>\data\deps\...（应用 `ProbeEnv::portable_deps_root()`
    的便携布局，运行时无需再联网安装 mpv/JRE/cyanrip/flac）。

    **单一真值源（R67）**：所有版本 / 固定 SHA256 / 源码地址 / 子文件哈希都从仓库根
    `deps-lock.json` 读取（`common.ps1::Read-DepsLock`），脚本不再硬编码任何哈希；
    与 Rust 侧 `include_str!` 编译进二进制的数据完全一致。

    GPL 对应源码（R101，GPL-3.0-or-later）：打包时从构建 commit 生成
    `blushift-<version>-source.zip`（+ `.sha256` / `SOURCE-OFFER.txt`），放入 payload 的
    `source\` 目录（安装后 `<install>\data\deps\source\`），并写入 OFFLINE-NOTICES /
    OFFLINE-PAYLOAD.json / manifest；安装器同时携带 Blushift LICENSE/NOTICE 与第三方许可全文。

    明确不随包分发（许可/合规）：
      - libmmbd64.dll（MakeMKV EULA，仅允许从用户本机 MakeMKV 目录探测/复制）
      - MakeMKV / KEYDB（见 docs/DEPENDENCIES.md）
      - cyanrip / flac 自 R67 起**随包分发**（GPL 合规：随包附 GPL-3.0/GPL-2.0/LGPL-2.1/
        BSD-3-Clause 全文 + OFFLINE-NOTICES + 同源源码归档说明，见 docs/PACKAGING.md）

    素材检查与归档校验：
      - 素材强校验：mpv.exe / jvm.dll 必须为 Windows x64 PE；JRE 必须存在
        bin\server\jvm.dll（不接受 32 位 bin\client）；默认固定版本额外做 SHA256 白名单校验；
      - staging 完整性：逐文件哈希与源一致、禁出组件扫描、JRE 许可文件强校验；
      - 构建后 payload 校验：7-Zip 完整版解包成功但缺少 payload → throw（不再降级）；
        无完整版 7z.exe 时降级为 installer.nsi 指令级校验并显式记录 verified=false；
        发布/CI 可加 -Strict 要求必须 7z 解包验证；
      - staging 清理移入 finally（任何失败路径都不再泄漏 ~262 MB）；
      - 移除无意义的 -SkipBuild，改为前置生效的 -StageOnly（只准备 payload staging）；
      - 新增 -ConfigPath：与 thin 一致地叠加签名配置（可多次 --config）。

.EXAMPLE
    npm run package:offline
    powershell -File tools/packaging/package-offline.ps1 -KeepStaging
    powershell -File tools/packaging/package-offline.ps1 -ConfigPath target\packaging\tauri.sign.conf.json
    powershell -File tools/packaging/package-offline.ps1 -StageOnly
#>
[CmdletBinding()]
param(
    [string]$OutDir,
    # 只准备 payload staging + 安装包内嵌清单，不执行 tauri build（保留 staging 供检查/复用）。
    [switch]$StageOnly,
    # 保留 staging（<target>\packaging\offline-payload，约 260 MB）便于排查；默认构建成功/失败后清理。
    [switch]$KeepStaging,
    # 素材源目录/文件（默认仓库根 .scratch 下的解压产物/缓存资产）
    [string]$MpvSource,
    [string]$JreSource,
    # R67：CD 后端素材（cyanrip 单文件 exe / flac 官方 win zip）
    [string]$CyanripSource,
    [string]$FlacArchive,
    # R93：官方 DriveOffsets.bin 快照（默认仓库 research\tmp；纳入离线 payload）
    [string]$DriveOffsetsSource,
    # 许可证全文目录（默认 tools\packaging\licenses；GPL-3.0/GPL-2.0/LGPL-2.1/BSD-3-Clause）
    [string]$LicenseSourceDir,
    # 7-Zip 完整版 7z.exe 路径（仅用于构建后只读校验安装包内容；不提供则自动探测完整版）。
    [string]$SevenZipPath,
    # 签名等 tauri --config 覆盖配置（可叠加在 offline 资源映射配置之后）。
    [string]$ConfigPath,
    # 发布/CI 门禁：要求必须用完整版 7-Zip 解包验证安装包内容（否则失败）。
    [switch]$Strict,
    # 允许非固定版本的 mpv/JRE 素材（跳过 SHA256 白名单校验；仍强制 PE x64/路径/完整性校验）。
    [switch]$AllowUnpinnedMaterials,
    # R101：复用预生成的源码归档（CI 分步：先 archive-app-source，再打包 thin/offline）。
    [string]$SourceArchivePath,
    # R101：允许从脏工作区生成源码归档（仅本地演练；发布校验会拒绝 treeClean=false）。
    [switch]$AllowDirtySource
)

. "$PSScriptRoot\common.ps1"

# ---------------------------------------------------------------------------
# 版本/素材约定：**唯一真值源 = 仓库根 deps-lock.json（R67）**
# ---------------------------------------------------------------------------
# 与 app/src-tauri/src/deps/manifest.rs 的 `include_str!("../../../../deps-lock.json")`
# 是同一份数据；升级依赖只改 JSON，本脚本与 Rust 同步生效（不再维护第二份哈希表）。
$depsLock = Read-DepsLock
$mpvLock = Get-DepsLockComponent -Lock $depsLock -Key 'mpv'
$jreLock = Get-DepsLockComponent -Lock $depsLock -Key 'jre8'
$jarLock = Get-DepsLockComponent -Lock $depsLock -Key 'libbluray-jar'
$cyanripLock = Get-DepsLockComponent -Lock $depsLock -Key 'cyanrip'
$flacLock = Get-DepsLockComponent -Lock $depsLock -Key 'flac'

$mpvVersion = [string]$mpvLock.version
$jreVersion = [string]$jreLock.version
$jreBuildLabel = [string]$jreLock.displayName
$jreTargetDir = [string]$jreLock.target
$cyanripVersion = [string]$cyanripLock.version
$cyanripTargetDir = [string]$cyanripLock.target
$cyanripExeName = 'cyanrip.exe'
$flacVersion = [string]$flacLock.version
$flacTargetDir = [string]$flacLock.target
$flacExeNames = @('flac.exe', 'metaflac.exe', 'libFLAC.dll')

# 固定版本素材的 SHA256 白名单：全部来自 deps-lock.json 的 pinnedBinaries。
$pinnedMaterialHashes = [ordered]@{
    'mpv.exe'            = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'mpv' -FileName 'mpv.exe')
    'bin/java.exe'       = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'jre8' -FileName 'bin/java.exe')
    'bin/server/jvm.dll' = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'jre8' -FileName 'bin/server/jvm.dll')
    'cyanrip.exe'        = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'cyanrip' -FileName 'cyanrip.exe')
    'flac.exe'           = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'flac' -FileName 'flac.exe')
    'metaflac.exe'       = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'flac' -FileName 'metaflac.exe')
    'libFLAC.dll'        = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'flac' -FileName 'libFLAC.dll')
}
foreach ($jarName in @($jarLock.files)) {
    $pinnedMaterialHashes["mpv/$([string]$jarName)"] = (Get-DepsLockPinnedHash -Lock $depsLock -ComponentKey 'libbluray-jar' -FileName ([string]$jarName))
}

$mpvFiles = @(
    'mpv.exe',
    'mpv.com'
) + @($jarLock.files) + @(
    'LICENSE.GPL'
)
$jreLicenseFiles = @('LICENSE', 'NOTICE', 'ASSEMBLY_EXCEPTION', 'THIRD_PARTY_README')

# 禁出组件（大小写不敏感的文件名/目录名片段；R67 起 cyanrip/flac 已合规纳管，移出禁出列表）
$forbiddenNameFragments = @('libmmbd64.dll', 'libmmbd.dll', 'mpv-register', 'mpv-unregister', 'makemkvcon', 'makemkv', 'keydb.cfg', 'keydb')

if (-not $MpvSource) { $MpvSource = $script:DefaultMpvSource }
if (-not $JreSource) { $JreSource = $script:DefaultJreSource }
if (-not $CyanripSource) { $CyanripSource = (Join-Path $script:RepoRoot '.scratch\cd-deps\cyanrip-win64.exe') }
if (-not $FlacArchive) { $FlacArchive = (Join-Path $script:RepoRoot '.scratch\cd-deps\flac-1.5.0-win.zip') }

# R93：官方 AccurateRip DriveOffsets.bin 内置快照（339,204 B = 4,916 × 0x45 字节）。
# 快照来源与发布要求见 docs/DEPENDENCIES.md 及 docs/PACKAGING.md。
if (-not $DriveOffsetsSource) { $DriveOffsetsSource = (Join-Path $script:RepoRoot 'research\tmp\DriveOffsets.bin') }
$driveOffsetsFileName = 'DriveOffsets.bin'
$driveOffsetsRecordSize = 0x45
$driveOffsetsExpectedRecords = 4916
$driveOffsetsBinUrl = 'https://www.accuraterip.com/accuraterip/DriveOffsets.bin'
$driveOffsetsHtmlUrl = 'https://www.accuraterip.com/driveoffsets.htm'
$driveOffsetsSnapshotDate = '2026-11'
if (-not $LicenseSourceDir) { $LicenseSourceDir = (Join-Path $script:PackagingDir 'licenses') }

$exitCode = 0
$stagingKept = $false
try {
    $version = Assert-VersionConsistency
    $product = Get-TauriConfigProductName
    $startedUtc = (Get-Date).ToUniversalTime()
    $stamp = Format-BuildStamp -UtcDate $startedUtc
    $out = Resolve-PackagingOutDir -OutDir $OutDir
    Ensure-CargoOnPath

    $targetDir = Get-CargoTargetDir
    $payloadRoot = Join-Path $targetDir 'packaging\offline-payload'
    $depsStage = Join-Path $payloadRoot 'deps'
    $mpvStage = Join-Path $depsStage "mpv\$mpvVersion"
    $jreStage = Join-Path $depsStage $jreTargetDir
    $cyanripStage = Join-Path $depsStage $cyanripTargetDir
    $flacStage = Join-Path $depsStage $flacTargetDir
    $licensesStage = Join-Path $depsStage 'licenses'
    $sourceStage = Join-Path $depsStage 'source'
    $flacExtractDir = Join-Path $targetDir 'packaging\flac-extract'
    $overlayConfig = Join-Path $targetDir 'packaging\tauri.offline.conf.json'

    Write-Section "Blushift offline 包（$product $version，$stamp）"
    Write-Note "deps-lock：$($depsLock.Path)（sha256 $($depsLock.Sha256)）"
    Write-Note "mpv 素材：$MpvSource"
    Write-Note "JRE 素材：$JreSource"
    Write-Note "cyanrip 素材：$CyanripSource"
    Write-Note "flac 素材：$FlacArchive"
    Write-Note "DriveOffsets 素材：$DriveOffsetsSource"
    Write-Note "staging ：$payloadRoot"

    # ------------------------------------------------------------------
    # 0) GPL 对应源码归档（R101：构建 commit 的完整应用源码，随 payload 同源提供）
    # ------------------------------------------------------------------
    Write-Section 'GPL 对应源码归档（blushift-<version>-source.zip）'
    $sourceArchive = Resolve-AppSourceArchive -OutDir $out -Version $version `
        -AllowDirtySource:$AllowDirtySource -SourceArchivePath $SourceArchivePath
    Assert-FileExists -Path $sourceArchive.Path -Description 'GPL 对应源码归档'
    $sourceArchivePayloadPath = "source/$($sourceArchive.FileName)"
    $sourceArchiveSidecarPayloadPath = "source/$($sourceArchive.SidecarFileName)"
    $sourceArchiveOfferPayloadPath = 'source/GPL-SOURCE-OFFER.txt'
    Write-Note "源码归档：$($sourceArchive.Path)（$(Format-Bytes $sourceArchive.SizeBytes)，sha256 $($sourceArchive.Sha256)）"
    Write-Note "构建 commit：$($sourceArchive.Commit)（treeClean=$($sourceArchive.TreeClean)）"
    Write-Note "payload 路径：data\deps\$($sourceArchivePayloadPath -replace '/', '\')"

    # ------------------------------------------------------------------
    # 1) 素材强校验（审查报告 Major 4）
    # ------------------------------------------------------------------
    Write-Section '检查离线素材（路径 / PE x64 / SHA256 白名单 / 许可文件）'
    Assert-DirectoryExists -Path $MpvSource -Description 'mpv 解压目录（.scratch\mpv-full）'
    Assert-DirectoryExists -Path $JreSource -Description 'JRE 解压目录（.scratch\jre8\jdk8u514-b01-jre）'
    Assert-FileExists -Path $CyanripSource -Description 'cyanrip 官方 win64 exe（.scratch\cd-deps\cyanrip-win64.exe）'
    Assert-FileExists -Path $FlacArchive -Description 'flac 官方 win zip（.scratch\cd-deps\flac-1.5.0-win.zip）'
    Assert-FileExists -Path $DriveOffsetsSource -Description '官方 DriveOffsets.bin 快照（research\tmp）'
    $driveOffsetsBytes = [long](Get-Item -LiteralPath $DriveOffsetsSource).Length
    if ($driveOffsetsBytes -le 0 -or ($driveOffsetsBytes % $driveOffsetsRecordSize) -ne 0) {
        throw "DriveOffsets.bin 长度异常（$driveOffsetsBytes B，应为 0x45=69 的整数倍）：$DriveOffsetsSource"
    }
    $driveOffsetsRecords = [int]($driveOffsetsBytes / $driveOffsetsRecordSize)
    if ($driveOffsetsRecords -ne $driveOffsetsExpectedRecords) {
        throw "DriveOffsets.bin 记录数异常（$driveOffsetsRecords，期望 $driveOffsetsExpectedRecords 条）：$DriveOffsetsSource"
    }
    $driveOffsetsSha256 = Get-FileSha256Hex -Path $DriveOffsetsSource
    Write-Note ("DriveOffsets.bin：{0} B / {1} 条记录 / sha256 {2}" -f $driveOffsetsBytes, $driveOffsetsRecords, $driveOffsetsSha256)
    Assert-DirectoryExists -Path $LicenseSourceDir -Description '许可证全文目录（tools\packaging\licenses）'
    foreach ($licenseName in @('GPL-2.0.txt', 'GPL-3.0.txt', 'LGPL-2.1.txt', 'BSD-3-Clause.txt')) {
        Assert-FileExists -Path (Join-Path $LicenseSourceDir $licenseName) -Description "许可证全文（$licenseName）"
    }

    foreach ($name in $mpvFiles) {
        Assert-FileExists -Path (Join-Path $MpvSource $name) -Description "mpv 组件文件（$name）"
    }
    $mpvExePath = Join-Path $MpvSource 'mpv.exe'
    $jreJavaPath = Join-Path $JreSource 'bin\java.exe'
    $jreJvmPath = Join-Path $JreSource 'bin\server\jvm.dll'
    Assert-FileExists -Path $jreJavaPath -Description 'JRE bin\java.exe'
    # 强制要求 bin\server\jvm.dll（64 位 server JVM）：不再递归取任意 jvm.dll 后静默记录成
    # 'bin/server/jvm.dll'（32 位 bin\client 会导致运行期 ERROR_BAD_EXE_FORMAT）。
    Assert-FileExists -Path $jreJvmPath -Description 'JRE bin\server\jvm.dll（64 位 server JVM）'
    foreach ($license in $jreLicenseFiles) {
        Assert-FileExists -Path (Join-Path $JreSource $license) -Description "JRE 许可文件（$license）"
    }

    $mpvPe = Assert-PeArchitecture -Path $mpvExePath -Expected 'x64' -Description 'mpv.exe'
    $jvmPe = Assert-PeArchitecture -Path $jreJvmPath -Expected 'x64' -Description 'JRE jvm.dll'
    $javaPe = Assert-PeArchitecture -Path $jreJavaPath -Expected 'x64' -Description 'JRE java.exe'
    Write-Note "PE 架构：mpv.exe=$($mpvPe.Architecture)、jvm.dll=$($jvmPe.Architecture)、java.exe=$($javaPe.Architecture)"

    # R67：cyanrip（单文件 exe）与 flac（官方 win zip）素材强校验。
    # 资产级 SHA256 来自 deps-lock.json 的 `sha256`；解包后的子文件再与 `pinnedBinaries` 对齐。
    $cyanripPe = Assert-PeArchitecture -Path $CyanripSource -Expected 'x64' -Description 'cyanrip.exe'
    $cyanripAssetSha = Get-FileSha256Hex -Path $CyanripSource
    if ($cyanripAssetSha -ne ([string]$cyanripLock.sha256).ToLowerInvariant()) {
        throw "cyanrip 资产 SHA256 与 deps-lock.json 不一致（期望 $($cyanripLock.sha256)，实际 $cyanripAssetSha）"
    }
    if ((Get-Item -LiteralPath $CyanripSource).Length -lt 1MB) {
        throw "cyanrip.exe 体积异常偏小（$((Get-Item -LiteralPath $CyanripSource).Length) B），疑似素材不完整"
    }

    $flacAssetSha = Get-FileSha256Hex -Path $FlacArchive
    if ($flacAssetSha -ne ([string]$flacLock.sha256).ToLowerInvariant()) {
        throw "flac zip 资产 SHA256 与 deps-lock.json 不一致（期望 $($flacLock.sha256)，实际 $flacAssetSha）"
    }
    if (Test-Path -LiteralPath $flacExtractDir) {
        Remove-Item -LiteralPath $flacExtractDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $flacExtractDir -Force | Out-Null
    Expand-Archive -LiteralPath $FlacArchive -DestinationPath $flacExtractDir -Force
    $flacPackageRoot = $flacExtractDir
    $flacWin64Dir = Join-Path $flacPackageRoot 'Win64'
    if (-not (Test-Path -LiteralPath $flacWin64Dir -PathType Container)) {
        # 官方 zip 是单层包装目录 `flac-1.5.0-win/`：自动下钻一层。
        $wrapper = Get-ChildItem -LiteralPath $flacExtractDir -Directory | Select-Object -First 1
        if ($null -ne $wrapper) {
            $flacPackageRoot = $wrapper.FullName
            $flacWin64Dir = Join-Path $flacPackageRoot 'Win64'
        }
    }
    Assert-DirectoryExists -Path $flacWin64Dir -Description 'flac zip 内 Win64 目录'
    foreach ($name in $flacExeNames) {
        Assert-FileExists -Path (Join-Path $flacWin64Dir $name) -Description "flac zip 内 Win64\$name"
        $expectedPin = [string]$pinnedMaterialHashes[$name]
        $actualPin = Get-FileSha256Hex -Path (Join-Path $flacWin64Dir $name)
        if ($expectedPin -ne $actualPin) {
            throw "flac zip 内 $name 的 SHA256 与 deps-lock.json pinnedBinaries 不一致（期望 $expectedPin，实际 $actualPin）"
        }
    }
    foreach ($name in @($flacExeNames)) {
        $null = Assert-PeArchitecture -Path (Join-Path $flacWin64Dir $name) -Expected 'x64' -Description "flac 组件 $name"
    }
    foreach ($licenseText in @('COPYING.GPL', 'COPYING.Xiph', 'AUTHORS')) {
        Assert-FileExists -Path (Join-Path $flacPackageRoot $licenseText) -Description "flac zip 内许可文本（$licenseText）"
    }
    Write-Note "CD 后端素材：cyanrip.exe=$($cyanripPe.Architecture) / flac Win64 三件套 + COPYING*（固定哈希通过）"

    $mpvExeBytes = (Get-Item -LiteralPath $mpvExePath).Length
    $jvmBytes = (Get-Item -LiteralPath $jreJvmPath).Length
    if ($mpvExeBytes -lt 100MB) { throw "mpv.exe 体积异常偏小（$mpvExeBytes B），疑似素材不完整：$mpvExePath" }
    if ($jvmBytes -lt 1MB) { throw "jvm.dll 体积异常偏小（$jvmBytes B），疑似素材不完整：$jreJvmPath" }

    $materialHashes = [ordered]@{
        'mpv.exe'            = Get-FileSha256Hex -Path $mpvExePath
        'bin/java.exe'       = Get-FileSha256Hex -Path $jreJavaPath
        'bin/server/jvm.dll' = Get-FileSha256Hex -Path $jreJvmPath
        'cyanrip.exe'        = $cyanripAssetSha
    }
    foreach ($file in $mpvFiles) {
        $materialHashes["mpv/$file"] = Get-FileSha256Hex -Path (Join-Path $MpvSource $file)
    }
    foreach ($name in $flacExeNames) {
        $materialHashes[$name] = Get-FileSha256Hex -Path (Join-Path $flacWin64Dir $name)
    }
    $hashMismatch = @()
    foreach ($key in $pinnedMaterialHashes.Keys) {
        if ($materialHashes[$key] -ne $pinnedMaterialHashes[$key]) {
            $hashMismatch += "$key（期望 $($pinnedMaterialHashes[$key])，实际 $($materialHashes[$key])）"
        }
    }
    $materialsPinned = $true
    if ($hashMismatch.Count -gt 0) {
        if ($AllowUnpinnedMaterials) {
            $materialsPinned = $false
            Write-Warn "素材哈希与固定白名单不符（-AllowUnpinnedMaterials 已放行）：$($hashMismatch -join '；')"
        }
        else {
            throw ("离线素材 SHA256 与 deps-lock.json 固定哈希不符：$($hashMismatch -join '；')。" +
                "请使用 deps-lock.json 锁定的 mpv $mpvVersion / $jreBuildLabel / cyanrip $cyanripVersion / flac $flacVersion，" +
                "或在确认素材来源可信后显式传 -AllowUnpinnedMaterials 并在发布记录中说明。")
        }
    }
    else {
        Write-Note "素材哈希白名单：通过（deps-lock.json：mpv $mpvVersion / $jreBuildLabel / cyanrip $cyanripVersion / flac $flacVersion）"
    }

    # ------------------------------------------------------------------
    # 2) staging（便携布局：<staging>\deps -> 安装目录\data\deps）
    # ------------------------------------------------------------------
    Write-Section '准备离线 payload staging'
    if (Test-Path -LiteralPath $payloadRoot) {
        Remove-Item -LiteralPath $payloadRoot -Recurse -Force
    }
    New-Item -ItemType Directory -Path $mpvStage -Force | Out-Null
    New-Item -ItemType Directory -Path $jreStage -Force | Out-Null
    New-Item -ItemType Directory -Path $cyanripStage -Force | Out-Null
    New-Item -ItemType Directory -Path $flacStage -Force | Out-Null
    New-Item -ItemType Directory -Path $licensesStage -Force | Out-Null
    New-Item -ItemType Directory -Path $sourceStage -Force | Out-Null

    # mpv：只复制白名单文件。libmmbd64.dll 属 MakeMKV EULA 范畴，不重分发；
    # mpv-register.bat / mpv-unregister.bat 依赖用户级注册表操作，离线包不使用。
    foreach ($name in $mpvFiles) {
        Copy-Item -LiteralPath (Join-Path $MpvSource $name) -Destination (Join-Path $mpvStage $name) -Force
    }
    Write-Note "mpv -> deps\mpv\$mpvVersion（$($mpvFiles.Count) 个文件；已排除 libmmbd64.dll、mpv-register*.bat）"

    # JRE：整体复制（Temurin JRE 根 = JAVA_HOME，含 LICENSE/NOTICE/ASSEMBLY_EXCEPTION/THIRD_PARTY_README）
    # 注意：-LiteralPath 不支持通配符，逐个子项复制（bin/lib/... 均在 JRE 根下）。
    Get-ChildItem -LiteralPath $JreSource -Force | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination $jreStage -Recurse -Force
    }

    # R67：CD 后端（cyanrip/flac）纳入离线 payload —— 安装后 CD 抓轨无需联网。
    # cyanrip：官方单文件 exe，下载资产名 cyanrip-win64.exe → 落盘统一为 cyanrip.exe。
    Copy-Item -LiteralPath $CyanripSource -Destination (Join-Path $cyanripStage $cyanripExeName) -Force
    Write-Note "cyanrip -> deps\$cyanripTargetDir\$cyanripExeName（$(Format-Bytes (Get-Item -LiteralPath (Join-Path $cyanripStage $cyanripExeName)).Length)）"
    # flac：官方 zip 的 Win64 三件套 + 许可证文本（exe 动态依赖 libFLAC.dll，必须同目录）。
    foreach ($name in $flacExeNames) {
        Copy-Item -LiteralPath (Join-Path $flacWin64Dir $name) -Destination (Join-Path $flacStage $name) -Force
    }
    foreach ($licenseText in @('COPYING.GPL', 'COPYING.Xiph', 'AUTHORS')) {
        Copy-Item -LiteralPath (Join-Path $flacPackageRoot $licenseText) -Destination (Join-Path $flacStage $licenseText) -Force
    }
    Write-Note "flac -> deps\$flacTargetDir（flac/metaflac/libFLAC 三件套 + COPYING.GPL/COPYING.Xiph/AUTHORS）"
    # R93：官方 DriveOffsets.bin 内置快照 -> data\deps\DriveOffsets.bin
    # （ProbeEnv::portable_deps_root 运行时查找；用户自动同步表位于 %LOCALAPPDATA%。）
    Copy-Item -LiteralPath $DriveOffsetsSource -Destination (Join-Path $depsStage $driveOffsetsFileName) -Force
    Assert-FileExists -Path (Join-Path $depsStage $driveOffsetsFileName) -Description 'staging 内 DriveOffsets.bin'
    Write-Note "DriveOffsets.bin -> deps\$driveOffsetsFileName（$driveOffsetsBytes B，$driveOffsetsRecords 条记录）"

    # R101：GPL 对应源码归档 + SHA256 sidecar + SOURCE-OFFER（安装后 data\deps\source\...）。
    Copy-Item -LiteralPath $sourceArchive.Path -Destination (Join-Path $sourceStage $sourceArchive.FileName) -Force
    Copy-Item -LiteralPath (Join-Path $out $sourceArchive.SidecarFileName) -Destination (Join-Path $sourceStage $sourceArchive.SidecarFileName) -Force
    [System.IO.File]::WriteAllText((Join-Path $sourceStage 'GPL-SOURCE-OFFER.txt'), $sourceArchive.OfferText, (New-Object System.Text.UTF8Encoding($false)))
    foreach ($sourceStaged in @($sourceArchive.FileName, $sourceArchive.SidecarFileName, 'GPL-SOURCE-OFFER.txt')) {
        Assert-FileExists -Path (Join-Path $sourceStage $sourceStaged) -Description "staging 内源码归档文件（$sourceStaged）"
    }
    Write-Note "源码归档 -> deps\source\$($sourceArchive.FileName)（$(Format-Bytes $sourceArchive.SizeBytes) / $($sourceArchive.EntryCount) 个条目）+ .sha256 + GPL-SOURCE-OFFER.txt"

    # staging 完整性：关键文件存在 + 内容与源一致（不允许复制过程丢文件）
    Assert-FileExists -Path (Join-Path $jreStage 'bin\java.exe') -Description 'staging 内 JRE bin\java.exe'
    Assert-FileExists -Path (Join-Path $jreStage 'bin\server\jvm.dll') -Description 'staging 内 JRE bin\server\jvm.dll'
    $stagedChecks = @(
        @{ Source = $mpvExePath; Staged = (Join-Path $mpvStage 'mpv.exe') },
        @{ Source = $jreJavaPath; Staged = (Join-Path $jreStage 'bin\java.exe') },
        @{ Source = $jreJvmPath; Staged = (Join-Path $jreStage 'bin\server\jvm.dll') },
        @{ Source = $CyanripSource; Staged = (Join-Path $cyanripStage $cyanripExeName) }
    )
    foreach ($name in $flacExeNames) {
        $stagedChecks += @{ Source = (Join-Path $flacWin64Dir $name); Staged = (Join-Path $flacStage $name) }
    }
    $stagedChecks += @{ Source = $DriveOffsetsSource; Staged = (Join-Path $depsStage $driveOffsetsFileName) }
    $stagedChecks += @{ Source = $sourceArchive.Path; Staged = (Join-Path $sourceStage $sourceArchive.FileName) }
    foreach ($check in $stagedChecks) {
        $expected = Get-FileSha256Hex -Path $check.Source
        $actual = Get-FileSha256Hex -Path $check.Staged
        if ($expected -ne $actual) {
            throw "staging 复制后哈希不一致：$($check.Staged)（期望 $expected，实际 $actual）"
        }
    }
    $stagedMpvFiles = @(Get-ChildItem -LiteralPath $mpvStage -File | Select-Object -ExpandProperty Name | Sort-Object)
    $expectedMpvNames = @($mpvFiles | Sort-Object)
    if ((($stagedMpvFiles -join '|') -ne ($expectedMpvNames -join '|'))) {
        throw "mpv staging 文件集合异常：实际 [$($stagedMpvFiles -join ', ')]，期望 [$($expectedMpvNames -join ', ')]"
    }
    $jreStageFiles = @(Get-ChildItem -LiteralPath $jreStage -Recurse -File)
    if ($jreStageFiles.Count -lt 100) {
        throw "JRE staging 文件数异常（$($jreStageFiles.Count) 个），请检查素材目录：$JreSource"
    }
    # 禁出组件扫描（全 staging）
    $forbiddenHits = @()
    foreach ($item in @(Get-ChildItem -LiteralPath $depsStage -Recurse -Force)) {
        foreach ($fragment in $forbiddenNameFragments) {
            if ($item.Name.IndexOf($fragment, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                $forbiddenHits += $item.FullName.Substring($depsStage.Length + 1)
                break
            }
        }
    }
    if ($forbiddenHits.Count -gt 0) {
        throw "离线 payload staging 含禁止分发的组件：$($forbiddenHits -join '；')（见 docs/DEPENDENCIES.md）"
    }
    Write-Note "JRE -> deps\$jreTargetDir（$jreBuildLabel，$($jreStageFiles.Count) 个文件）"

    # 许可证/声明文本（随包携带，满足 GPL/LGPL/BSD 分发义务的最小集合 + 来源说明）
    Copy-Item -LiteralPath (Join-Path $MpvSource 'LICENSE.GPL') -Destination (Join-Path $licensesStage 'mpv-LICENSE.GPL.txt') -Force
    foreach ($licenseFile in $jreLicenseFiles) {
        Copy-Item -LiteralPath (Join-Path $JreSource $licenseFile) -Destination (Join-Path $licensesStage "jre8-$licenseFile.txt") -Force
        Assert-FileExists -Path (Join-Path $licensesStage "jre8-$licenseFile.txt") -Description "staging 内 JRE 许可文件（jre8-$licenseFile.txt）"
    }
    Assert-FileExists -Path (Join-Path $licensesStage 'mpv-LICENSE.GPL.txt') -Description 'staging 内 mpv GPL 文本'
    # R101：Blushift 本体许可/声明全文（安装器内可核对；GPL-3.0-or-later）。
    Copy-Item -LiteralPath (Join-Path $script:RepoRoot 'LICENSE') -Destination (Join-Path $licensesStage 'Blushift-LICENSE.txt') -Force
    Copy-Item -LiteralPath (Join-Path $script:RepoRoot 'NOTICE') -Destination (Join-Path $licensesStage 'Blushift-NOTICE.txt') -Force
    Assert-FileExists -Path (Join-Path $licensesStage 'Blushift-LICENSE.txt') -Description 'staging 内 Blushift LICENSE'
    Assert-FileExists -Path (Join-Path $licensesStage 'Blushift-NOTICE.txt') -Description 'staging 内 Blushift NOTICE'

    # R67：cyanrip（有效许可 GPL-3.0-or-later）与 flac（CLI GPL-2.0-or-later / libFLAC BSD-3）
    # 需要**许可证全文**随包：GPL-3.0/GPL-2.0/LGPL-2.1/BSD-3-Clause（来源：tools\packaging\licenses\）。
    $licenseTextNames = @('GPL-2.0.txt', 'GPL-3.0.txt', 'LGPL-2.1.txt', 'BSD-3-Clause.txt')
    foreach ($licenseName in $licenseTextNames) {
        Copy-Item -LiteralPath (Join-Path $LicenseSourceDir $licenseName) -Destination (Join-Path $licensesStage $licenseName) -Force
        $copied = Join-Path $licensesStage $licenseName
        Assert-FileExists -Path $copied -Description "staging 内许可证全文（$licenseName）"
        if ((Get-Item -LiteralPath $copied).Length -lt 1000) {
            throw "许可证全文 $licenseName 体积异常（疑似占位文件）：$copied"
        }
    }
    Write-Note "licenses -> deps\licenses（mpv/JRE 文本 + GPL-2.0/GPL-3.0/LGPL-2.1/BSD-3-Clause 全文）"

    # 第三方声明（先写声明，再统计 payload —— 审查报告 Nit 11：manifest 计数必须与打包内容一致）
    $notice = @"
Blushift 离线依赖包（offline payload）第三方组件声明
====================================================
生成时间（UTC）: $(Get-UtcTimestamp)
Blushift 版本 : $version ($stamp)
便携布局      : <安装目录>\data\deps\...
单一真值源    : deps-lock.json（sha256 $($depsLock.Sha256)）

1) mpv $mpvVersion（含 FFmpeg / libdvdcss / libdvdread / libdvdnav / libbluray）
   许可: GPL-2.0-or-later（GPL 变体）
   源码: $(([string]$mpvLock.sourceUrls[0]))
   源码包: $(([string]$mpvLock.sourceArchiveUrl))
   说明: Blushift 以独立进程方式调用 mpv.exe（不链接 libmpv）；
         完整 GPLv2 文本见 deps\licenses\mpv-LICENSE.GPL.txt。
   文件: $($mpvFiles -join '、')

2) libbluray BD-J JAR（$(([string]$jarLock.version))，随 mpv full 包提供）
   许可: LGPL-2.1（全文见 deps\licenses\LGPL-2.1.txt）
   源码: $(([string]$jarLock.sourceUrls[0]))
   源码包: $(([string]$jarLock.sourceArchiveUrl))

3) Temurin 便携 JRE $jreBuildLabel
   许可: GPL-2.0-with-classpath-exception
   源码/获取: $(([string]$jreLock.sourceUrls[0]))
   源码包: $(([string]$jreLock.sourceArchiveUrl))
   完整文本: deps\licenses\jre8-LICENSE.txt、jre8-NOTICE.txt、jre8-ASSEMBLY_EXCEPTION.txt、
             jre8-THIRD_PARTY_README.txt

4) cyanrip $cyanripVersion（CD 抓轨引擎，官方 win64 单文件 exe）
   许可: GPL-3.0-or-later（源码 LGPL-2.1-or-later；官方 win64 exe 静态链接 GPLv3 的
         libcdio 2.1.0 / libcdio-paranoia，整包按 GPLv3 分发）
   源码: $(([string]$cyanripLock.sourceUrls[0]))
   源码包: $(([string]$cyanripLock.sourceArchiveUrl))
   构建来源: $(([string]$cyanripLock.buildUrl))
   许可证全文: deps\licenses\GPL-3.0.txt、LGPL-2.1.txt
   说明: 仅以独立进程方式调用 cyanrip.exe，未与 Blushift 主程序链接（GPL aggregate）。

5) flac $flacVersion（FLAC 编码器）
   CLI 许可: GPL-2.0-or-later（flac.exe / metaflac.exe，许可证全文 deps\licenses\GPL-2.0.txt）
   libFLAC.dll 许可: BSD-3-Clause（全文 deps\licenses\BSD-3-Clause.txt）
   源码: $(([string]$flacLock.sourceUrls[0]))
   源码包: $(([string]$flacLock.sourceArchiveUrl))
   说明: flac.exe 动态依赖同目录 libFLAC.dll；仅外部进程调用。

6) AccurateRip DriveOffsets.bin（官方光驱读偏移表快照，R93 内置）
   内容: $driveOffsetsRecords 条 69 字节记录（$driveOffsetsBytes B），快照日期 $driveOffsetsSnapshotDate；
         sha256 $driveOffsetsSha256
   官方直链: $driveOffsetsBinUrl（自动更新主路径；条件 GET ETag/Last-Modified，304 不重复下载）
   公开表格: $driveOffsetsHtmlUrl（HTML 后备解析）
   许可边界: AccurateRip / Illustrate 社区数据（用户提交的光驱读偏移统计）；本项目不声明其版权，
         仅内置只读快照，自动更新由用户本机发起；对外再分发请注明来源并遵守数据提供方条款。
   说明: 运行时优先使用内置快照；用户自动同步/导入的表位于 %LOCALAPPDATA%\Blushift\data\DriveOffsets.bin
         （带 .bak 可回滚），并优先于内置快照生效。

7) Blushift 本体对应源码（GPL-3.0-or-later）
   许可: GPL-3.0-or-later（完整文本 deps\licenses\GPL-3.0.txt；Blushift 的 LICENSE/NOTICE
         亦随包于 deps\licenses\Blushift-LICENSE.txt、deps\licenses\Blushift-NOTICE.txt）
   源码归档: deps\source\$($sourceArchive.FileName)（$(Format-Bytes $sourceArchive.SizeBytes)，$($sourceArchive.SizeBytes) B）
   归档 SHA256: $($sourceArchive.Sha256)
   校验文件: deps\source\$($sourceArchive.SidecarFileName)
   构建 commit: $($sourceArchive.Commit)（short $($sourceArchive.ShortCommit)，treeClean=$($sourceArchive.TreeClean)）
   源码声明: deps\source\GPL-SOURCE-OFFER.txt（written offer）
   说明: 该归档由 tools\packaging\archive-app-source.ps1 从构建 commit 用 git archive 导出，
         含 app/、docs/、tools/、LICENSE、NOTICE、app/src-tauri/Cargo.lock、
         app/package-lock.json、deps-lock.json 等完整构建源码；第三方组件上游源码清单见
         归档内 THIRD-PARTY-SOURCES.md 与下文本包各组件的源码地址。

许可证全文（随包携带）:
- deps\licenses\GPL-2.0.txt（GNU GPL v2，适用于 mpv/flac CLI）
- deps\licenses\GPL-3.0.txt（GNU GPL v3，适用于 cyanrip 及其静态链接的 libcdio 与 Blushift 本体）
- deps\licenses\LGPL-2.1.txt（GNU LGPL v2.1，适用于 libbluray）
- deps\licenses\BSD-3-Clause.txt（BSD 3-Clause，适用于 libFLAC.dll）
- deps\licenses\Blushift-LICENSE.txt（Blushift 本体 GPL-3.0 全文）
- deps\licenses\Blushift-NOTICE.txt（Blushift 版权/第三方声明/CTDB-CUETools 归属）

不随包分发：
- libmmbd64.dll（MakeMKV EULA；仅从用户本机已安装 MakeMKV 目录复制，见 docs/DEPENDENCIES.md）
- MakeMKV、KEYDB

发布方 GPL 义务提示（对外分发 offline 包/自建镜像前必须完成）：
- Blushift 本体的**完整对应源码**已由 R101 自动打包含入本包：
    deps\source\$($sourceArchive.FileName)（sha256 $($sourceArchive.Sha256)，commit $($sourceArchive.ShortCommit)）
    发布页/镜像桶应同时放置 dist-packages 内的同名源码归档 + .sha256 + SOURCE-OFFER 证据文件。
- 本包内第三方 GPL 组件的**对应源码**必须与二进制同源提供（同一发布页/同一镜像桶）：
    mpv:        $(([string]$mpvLock.sourceArchiveUrl))
    libbluray:  $(([string]$jarLock.sourceArchiveUrl))
    jre8:       $(([string]$jreLock.sourceArchiveUrl))
    cyanrip:    $(([string]$cyanripLock.sourceArchiveUrl))
                + 其静态链接的 libcdio 2.1.0 / libcdio-paranoia / 依赖源码
    flac:       $(([string]$flacLock.sourceArchiveUrl))
  仅贴上游主页链接不满足 GPLv2 §3(a) / GPLv3 §6(d)。可用
  tools\packaging\archive-sources.ps1 生成 sources\ 归档清单（见 docs/PACKAGING.md）。
- 自建在线镜像（deps-lock.json 中 role=mirror 的 URL）同样属于「再分发」，须在同源位置附
  上述源码归档；镜像 URL 必须为内容寻址（sha256 路径）且不可变。

组件级 SHA256 见本目录 OFFLINE-PAYLOAD.json。
"@
    [System.IO.File]::WriteAllText(
        (Join-Path $depsStage 'OFFLINE-NOTICES.txt'),
        $notice + [Environment]::NewLine,
        (New-Object System.Text.UTF8Encoding($false))
    )
    Assert-FileExists -Path (Join-Path $depsStage 'OFFLINE-NOTICES.txt') -Description 'payload OFFLINE-NOTICES.txt'

    # 全量文件清单（排除自身清单文件；清单声明的 totalFiles/totalBytes 即 payload 实际内容）
    $inventory = Get-PayloadFileInventory -Root $depsStage -ExcludeRelativePath 'OFFLINE-PAYLOAD.json'
    Write-Note ("payload 合计：{0} 个文件 / {1}（不含 OFFLINE-PAYLOAD.json 自身）" -f `
            $inventory.TotalFiles, (Format-Bytes ([long]$inventory.TotalBytes)))

    $mpvComponentFiles = [ordered]@{}
    foreach ($name in $mpvFiles) {
        $mpvComponentFiles[$name] = $materialHashes["mpv/$name"]
    }
    $flacComponentFiles = [ordered]@{}
    foreach ($name in $flacExeNames) {
        $flacComponentFiles[$name] = $materialHashes[$name]
    }
    # R101：Blushift 本体源码归档/许可文件在 payload 内的哈希（与 manifest sourceArchive 交叉校验）。
    $blushiftLicensePayloadPath = 'licenses/Blushift-LICENSE.txt'
    $blushiftNoticePayloadPath = 'licenses/Blushift-NOTICE.txt'
    $sourcePayloadFiles = [ordered]@{
        $sourceArchivePayloadPath      = $sourceArchive.Sha256
        $sourceArchiveSidecarPayloadPath = Get-FileSha256Hex -Path (Join-Path $sourceStage $sourceArchive.SidecarFileName)
        $sourceArchiveOfferPayloadPath = Get-FileSha256Hex -Path (Join-Path $sourceStage 'GPL-SOURCE-OFFER.txt')
        $blushiftLicensePayloadPath   = Get-FileSha256Hex -Path (Join-Path $licensesStage 'Blushift-LICENSE.txt')
        $blushiftNoticePayloadPath    = Get-FileSha256Hex -Path (Join-Path $licensesStage 'Blushift-NOTICE.txt')
    }
    $payloadManifest = [ordered]@{
        schema        = 3
        product       = $product
        version       = $version
        generatedAt   = Get-UtcTimestamp
        layout        = 'portable: <install>\data\deps（Blushift ProbeEnv::portable_deps_root）'
        depsLock      = [ordered]@{
            path   = 'deps-lock.json'
            sha256 = $depsLock.Sha256
        }
        sourceArchive = [ordered]@{
            file        = $sourceArchive.FileName
            payloadPath = $sourceArchivePayloadPath
            sidecar     = $sourceArchiveSidecarPayloadPath
            offer       = $sourceArchiveOfferPayloadPath
            sizeBytes   = [long]$sourceArchive.SizeBytes
            sha256      = $sourceArchive.Sha256
            commit      = $sourceArchive.Commit
            shortCommit = $sourceArchive.ShortCommit
            version     = $sourceArchive.Version
            treeClean   = [bool]$sourceArchive.TreeClean
            license     = 'GPL-3.0-or-later'
        }
        components    = [ordered]@{
            mpv            = [ordered]@{
                version = $mpvVersion
                target  = "mpv/$mpvVersion"
                sources = @(([string]$mpvLock.sourceUrls[0]))
                sourceArchive = [string]$mpvLock.sourceArchiveUrl
                license = 'GPL-2.0-or-later（含 FFmpeg/libdvdcss/libdvdread/libdvdnav 的 GPL 变体）'
                pinned  = $materialsPinned
                files   = $mpvComponentFiles
            }
            jre8           = [ordered]@{
                version   = $jreBuildLabel
                target    = $jreTargetDir
                targetDir = $jreTargetDir
                sources   = @(([string]$jreLock.sourceUrls[0]))
                sourceArchive = [string]$jreLock.sourceArchiveUrl
                license   = 'GPL-2.0-with-classpath-exception'
                pinned    = $materialsPinned
                files     = [ordered]@{
                    'bin/java.exe'       = $materialHashes['bin/java.exe']
                    'bin/server/jvm.dll' = $materialHashes['bin/server/jvm.dll']
                }
            }
            libbluray_j2se = [ordered]@{
                version = [string]$jarLock.version
                target  = "mpv/$mpvVersion"
                license = 'LGPL-2.1'
                sourceArchive = [string]$jarLock.sourceArchiveUrl
                files   = @($jarLock.files)
            }
            cyanrip        = [ordered]@{
                version = $cyanripVersion
                target  = $cyanripTargetDir
                sources = @(([string]$cyanripLock.sourceUrls[0]))
                sourceArchive = [string]$cyanripLock.sourceArchiveUrl
                buildUrl = [string]$cyanripLock.buildUrl
                license = 'GPL-3.0-or-later（静态链接 GPLv3 libcdio；源码 LGPL-2.1-or-later）'
                pinned  = $materialsPinned
                files   = [ordered]@{ $cyanripExeName = $materialHashes['cyanrip.exe'] }
            }
            flac           = [ordered]@{
                version = $flacVersion
                target  = $flacTargetDir
                sources = @(([string]$flacLock.sourceUrls[0]))
                sourceArchive = [string]$flacLock.sourceArchiveUrl
                license = 'CLI GPL-2.0-or-later；libFLAC.dll BSD-3-Clause'
                pinned  = $materialsPinned
                files   = $flacComponentFiles
            }
            app_source     = [ordered]@{
                version   = $sourceArchive.Version
                target    = 'source'
                sources   = @('同一发布目录：blushift-<version>-source.zip（由 git archive 从构建 commit 导出）')
                archive   = $sourceArchivePayloadPath
                sidecar   = $sourceArchiveSidecarPayloadPath
                offer     = $sourceArchiveOfferPayloadPath
                commit    = $sourceArchive.Commit
                shortCommit = $sourceArchive.ShortCommit
                treeClean = [bool]$sourceArchive.TreeClean
                license   = 'GPL-3.0-or-later'
                licenseFiles = @($blushiftLicensePayloadPath, $blushiftNoticePayloadPath)
                files     = $sourcePayloadFiles
            }
            drive_offsets  = [ordered]@{
                version      = "official-$driveOffsetsSnapshotDate"
                target       = $driveOffsetsFileName
                sources      = @($driveOffsetsBinUrl, $driveOffsetsHtmlUrl)
                records      = $driveOffsetsRecords
                snapshotDate = $driveOffsetsSnapshotDate
                sha256       = $driveOffsetsSha256
                licenseNote  = 'AccurateRip/Illustrate 社区数据（用户提交统计）；仅内置只读快照，不声明版权'
                license      = 'community data snapshot (AccurateRip public drive-offset table)'
                files        = [ordered]@{ $driveOffsetsFileName = $driveOffsetsSha256 }
            }
        }
        excluded      = @(
            'libmmbd64.dll（MakeMKV EULA，不重分发；由依赖向导从用户本机 MakeMKV 目录探测/复制）',
            'MakeMKV / makemkvcon（用户自行安装，商业软件）',
            'KEYDB（社区数据，不随包分发，见 docs/DEPENDENCIES.md）'
        )
        totalFiles    = $inventory.TotalFiles
        totalBytes    = [long]$inventory.TotalBytes
        totalsScope   = '不含本清单文件 OFFLINE-PAYLOAD.json 自身；实际解包文件数为 totalFiles + 1'
        files         = @($inventory.Files)
    }
    $payloadManifestPath = Join-Path $depsStage 'OFFLINE-PAYLOAD.json'
    Write-JsonFile -Object $payloadManifest -Path $payloadManifestPath
    Assert-FileExists -Path $payloadManifestPath -Description 'payload OFFLINE-PAYLOAD.json'

    # ------------------------------------------------------------------
    # 3) 生成 tauri 配置覆盖：staging deps 绝对路径 -> 安装目录 data/deps
    # ------------------------------------------------------------------
    Write-Section '生成 tauri 配置覆盖（resources 映射）'
    $resolvedDepsStage = (Resolve-Path -LiteralPath $depsStage).Path
    $overlay = [ordered]@{
        bundle = [ordered]@{
            resources = [ordered]@{
                $resolvedDepsStage = 'data/deps'
            }
        }
    }
    Write-JsonFile -Object $overlay -Path $overlayConfig
    Write-Note "overlay：$overlayConfig"
    Write-Note "resources：$resolvedDepsStage -> <install>\data\deps"

    if ($StageOnly) {
        Write-Section 'StageOnly：payload staging 已完成（未执行 tauri build）'
        Write-Host "    staging : $payloadRoot"
        Write-Host "    清单    : $payloadManifestPath"
        Write-Host "    overlay : $overlayConfig"
        Write-Host "    payload : $($inventory.TotalFiles) 个文件 / $(Format-Bytes ([long]$inventory.TotalBytes))"
        Write-Host "    源码    : $sourceArchivePayloadPath（$($sourceArchive.Sha256)）"
        Write-Host "    源码证据: $($sourceArchive.SidecarFileName) / $sourceArchiveOfferPayloadPath"
        Write-Host ''
        Write-Host '（staging 保留；确认后可直接复用或手工删除）' -ForegroundColor Green
        $stagingKept = $true
        # StageOnly 是成功路径，跳过构建/产物收集，finally 保留 staging。
        $exitCode = 0
        return
    }

    # ------------------------------------------------------------------
    # 4) 构建（基础 tauri 配置 + offline 资源映射 + 可选签名配置叠加）
    # ------------------------------------------------------------------
    Write-Section '构建（tauri build + 内嵌 payload；LZMA 压缩 250MB+，可能需要数分钟）'
    $extraArgs = @('--config', $overlayConfig)
    $configDisplay = " --config `"$overlayConfig`""
    if ($ConfigPath) {
        Assert-FileExists -Path $ConfigPath -Description '签名等配置覆盖文件（--config）'
        $resolvedConfig = (Resolve-Path -LiteralPath $ConfigPath).Path
        $extraArgs += @('--config', $resolvedConfig)
        $configDisplay += " --config `"$resolvedConfig`""
        Write-Note "叠加配置覆盖：$resolvedConfig"
    }
    Invoke-TauriBuild -ExtraArgs $extraArgs

    # ------------------------------------------------------------------
    # 5) 收集产物 + 构建后 payload 校验（校验失败即 abort，不产出 manifest、非零退出）
    # ------------------------------------------------------------------
    Write-Section '收集产物'
    $installer = Get-NsisInstaller -ExpectedVersion $version
    Write-Note "NSIS：$($installer.FullName)（$(Format-Bytes $installer.Length)）"

    $artifacts = @()
    $artifacts += Copy-Artifact -Source $installer `
        -DestinationName "blushift-offline_${version}_${stamp}_x64-setup.exe" -OutDir $out
    $installerCopy = Join-Path $out $artifacts[0].file

    Copy-Item -LiteralPath $payloadManifestPath `
        -Destination (Join-Path $out "blushift-offline_${version}_${stamp}.payload.json") -Force
    Copy-Item -LiteralPath (Join-Path $depsStage 'OFFLINE-NOTICES.txt') `
        -Destination (Join-Path $out "blushift-offline_${version}_${stamp}.OFFLINE-NOTICES.txt") -Force
    # R101：源码提供声明副本随产物同目录（dist-packages 内的 .sha256/meta 已由 archive 脚本写入）。
    [System.IO.File]::WriteAllText((Join-Path $out $sourceArchive.OfferFileName), $sourceArchive.OfferText, (New-Object System.Text.UTF8Encoding($false)))
    Assert-FileExists -Path (Join-Path $out $sourceArchive.OfferFileName) -Description 'dist-packages 内源码提供声明（SOURCE-OFFER）'

    $installerBytes = [long](Get-Item -LiteralPath $installerCopy).Length
    if ($installerBytes -lt 30MB) {
        throw ("offline 安装包体积异常：$(Format-Bytes $installerBytes)（< 30 MB）。" +
            "参照物：R46 实测 78.7 MB；payload 可能未被打进安装包（resources 映射失效）。")
    }

    Write-Section '校验安装包 payload（不运行安装器；7z 完整版解包或 installer.nsi 指令级）'
    $paths = Get-TauriTargetPaths
    $evidence = Copy-InstallerEvidence -NsisScriptPath $paths.NsisScriptPath `
        -OutDir $out -BaseName "blushift-offline_${version}_${stamp}"
    $contents = Test-InstallerPayloadContent -InstallerPath $installerCopy `
        -NsisScriptPath (Join-Path $out $evidence.file) `
        -PayloadFiles @($inventory.Files) `
        -RequiredTopLevelFiles @('blushift-drive-helper.exe') `
        -RequiredPayloadPaths @(
            "mpv/$mpvVersion/mpv.exe",
            "$jreTargetDir/bin/java.exe",
            "$jreTargetDir/bin/server/jvm.dll",
            "$cyanripTargetDir/$cyanripExeName",
            "$flacTargetDir/flac.exe",
            "$flacTargetDir/metaflac.exe",
            "$flacTargetDir/libFLAC.dll",
            $sourceArchivePayloadPath,
            $sourceArchiveSidecarPayloadPath,
            $sourceArchiveOfferPayloadPath,
            $blushiftLicensePayloadPath,
            $blushiftNoticePayloadPath,
            $driveOffsetsFileName,
            'licenses/GPL-3.0.txt',
            'licenses/GPL-2.0.txt',
            'licenses/LGPL-2.1.txt',
            'licenses/BSD-3-Clause.txt',
            'OFFLINE-NOTICES.txt'
        ) `
        -ExtraExpectedTargets @('data/deps/OFFLINE-PAYLOAD.json') `
        -PayloadPrefix 'data/deps' `
        -SevenZipPath $SevenZipPath `
        -HashMode 'none' `
        -RequireFullVerification:($Strict.IsPresent)
    if (-not $contents.verified -and $Strict) {
        throw 'offline 安装包内容未通过完整 7-Zip 解包校验（-Strict）。'
    }
    if (-not $contents.verified) {
        Write-Warn ('offline 安装包内容为降级校验（installer.nsi 指令级，verified=false）：' + $contents.detail)
        Write-Warn '发布/CI 建议安装 7-Zip 完整版后用 -Strict（或 npm run package:verify:strict）做权威校验。'
    }

    # 签名（实测）
    $installerSig = Get-CodeSignatureInfo -Path $installerCopy
    $badSigStatuses = @('HashMismatch', 'NotTrusted', 'UnknownError', 'Error', 'NotSupported')
    if ($badSigStatuses -contains $installerSig.status) {
        throw "离线安装包签名状态异常（$($installerSig.status)：$($installerSig.statusMessage)）"
    }
    $signed = ($installerSig.status -eq 'Valid')

    # ------------------------------------------------------------------
    # 6) manifest
    # ------------------------------------------------------------------
    $manifest = New-Manifest -Variant 'offline' -Version $version -Stamp $stamp `
        -BuildCommand "npm run tauri -- build$configDisplay" -Artifacts $artifacts `
        -StartedAtUtc $startedUtc.ToString('yyyy-MM-ddTHH:mm:ssZ') -Extra @{
        description       = "NSIS 安装包内附 mpv $mpvVersion + $jreBuildLabel + cyanrip $cyanripVersion + flac $flacVersion（便携布局 data\deps，安装后免联网）"
        payload           = [ordered]@{
            mpv             = $mpvVersion
            jre8            = $jreBuildLabel
            jreDir          = $jreTargetDir
            cyanrip         = $cyanripVersion
            cyanripDir      = $cyanripTargetDir
            flac            = $flacVersion
            flacDir         = $flacTargetDir
            driveOffsets    = "official-$driveOffsetsSnapshotDate"
            driveOffsetsRecords = $driveOffsetsRecords
            driveOffsetsSha256  = $driveOffsetsSha256
            driveOffsetsTarget  = $driveOffsetsFileName
            depsLockSha256  = $depsLock.Sha256
            sourceArchive   = [ordered]@{
                file        = $sourceArchive.FileName
                payloadPath = $sourceArchivePayloadPath
                sidecar     = $sourceArchiveSidecarPayloadPath
                offer       = $sourceArchiveOfferPayloadPath
                sizeBytes   = [long]$sourceArchive.SizeBytes
                sha256      = $sourceArchive.Sha256
                commit      = $sourceArchive.Commit
                shortCommit = $sourceArchive.ShortCommit
                treeClean   = [bool]$sourceArchive.TreeClean
            }
            materialsPinned = $materialsPinned
            stagedPath      = $payloadRoot
            payloadManifest = "blushift-offline_${version}_${stamp}.payload.json"
            notices         = "blushift-offline_${version}_${stamp}.OFFLINE-NOTICES.txt"
            totalFiles      = $inventory.TotalFiles
            totalBytes      = [long]$inventory.TotalBytes
            totalsScope     = '不含 OFFLINE-PAYLOAD.json 自身'
            # R67：cyanrip/flac 已合规纳管（不再随包分发的是 libmmbd/MakeMKV/KEYDB）。
            excluded        = @('libmmbd64.dll', 'MakeMKV', 'KEYDB', 'mpv-register*.bat')
            includedCd      = @('cyanrip', 'flac')
            stagingKept     = [bool]$KeepStaging
        }
        installerContents = $contents
        sourceArchive     = (ConvertTo-AppSourceArchiveManifestEntry -ArchiveInfo $sourceArchive -Embedded $true -PayloadPath $sourceArchivePayloadPath `
            -Location '安装目录：<install>\data\deps\source\（随安装器 payload 同源提供）；dist-packages 内亦保留同名源码归档 + .sha256 + SOURCE-OFFER 证据')
        gplCompliance     = [ordered]@{
            license                  = 'GPL-3.0-or-later（Blushift 本体；仓库 LICENSE/NOTICE 随包 deps\licenses\Blushift-*.txt）'
            sourceArchive            = $sourceArchive.FileName
            sourceArchivePayloadPath = $sourceArchivePayloadPath
            sourceArchiveSha256      = $sourceArchive.Sha256
            sourceArchiveCommit      = $sourceArchive.Commit
            sourceOffer              = $sourceArchiveOfferPayloadPath
            embeddedSourceArchive    = $true
            thirdPartySources        = 'deps-lock.json sourceUrls/sourceArchiveUrl；tools/packaging/archive-sources.ps1（cyanrip/libcdio 材料保留）；payload source\GPL-SOURCE-OFFER.txt + 归档内 THIRD-PARTY-SOURCES.md'
        }
        signed            = $signed
        signature         = [ordered]@{
            installer = $installerSig
        }
        signingNote       = '默认未签名构建；启用方法见 tools/packaging/sign-tool-hook.ps1（-ConfigPath 叠加签名配置）'
        licenseNote       = 'GPL/LGPL/BSD 声明与全文随包携带：<install>\data\deps\OFFLINE-NOTICES.txt 与 deps\licenses\（GPL-2.0/GPL-3.0/LGPL-2.1/BSD-3-Clause/Blushift-LICENSE/NOTICE）；Blushift 本体完整对应源码已随安装器 payload 提供（data\deps\source\blushift-<version>-source.zip + .sha256 + GPL-SOURCE-OFFER.txt，manifest.sourceArchive）；第三方上游源码仍需按 archive-sources 清单同源提供（见 docs/PACKAGING.md）'
    }
    $manifestPath = Join-Path $out "blushift-offline_${version}_${stamp}.manifest.json"
    Write-JsonFile -Object $manifest -Path $manifestPath

    Write-Section '完成'
    foreach ($artifact in $artifacts) {
        Write-Host ("    {0}" -f $artifact.file)
        Write-Host ("      大小   : {0} ({1} B)" -f $artifact.size, $artifact.sizeBytes)
        Write-Host ("      SHA256 : {0}" -f $artifact.sha256)
    }
    Write-Host ("    证据   : {0}（installer.nsi）" -f $evidence.file)
    Write-Host ("    payload : {0} 个文件 / {1}" -f $inventory.TotalFiles, (Format-Bytes ([long]$inventory.TotalBytes)))
    Write-Host ("    源码    : {0}（{1} B，sha256 {2}）" -f $sourceArchive.FileName, $sourceArchive.SizeBytes, $sourceArchive.Sha256)
    Write-Host ("    源码声明: {0}" -f $sourceArchive.OfferFileName)
    Write-Host ("    内容校验: {0}（verified={1}）" -f $contents.detail, $contents.verified)
    Write-Host ("    签名   : {0}" -f $installerSig.status)
    Write-Host "    manifest: $manifestPath"
    Write-Host ''
    Write-Host "产物目录：$out" -ForegroundColor Green
}
catch {
    Write-Host ''
    Write-Host "offline 打包失败：$($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
finally {
    # 审查报告 Major 6：任何失败路径都必须清理 staging（约 262 MB），除非显式保留。
    if (-not $stagingKept) {
        $cleanupRoot = $null
        if (Get-Variable -Name payloadRoot -Scope 0 -ErrorAction SilentlyContinue) {
            $cleanupRoot = $payloadRoot
        }
        if ($cleanupRoot -and (Test-Path -LiteralPath $cleanupRoot)) {
            if ($KeepStaging) {
                Write-Note "保留 staging（-KeepStaging）：$cleanupRoot"
            }
            else {
                Write-Note "清理 staging：$cleanupRoot"
                Remove-Item -LiteralPath $cleanupRoot -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
    }
}
exit $exitCode
