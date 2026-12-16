#Requires -Version 5.1
<#
.SYNOPSIS
    Blushift 依赖「对应源码」归档脚本（第三方源码清单与本地归档）。

.DESCRIPTION
    GPLv2 §3(a) / GPLv3 §6(d) 要求分发二进制时同源提供**完整对应源码**（含静态链接的库）。
    deps-lock.json 已为每个可再分发组件记录 `sourceUrls` / `sourceArchiveUrl` /
    `buildUrl`（mpv、libbluray-jar、jre8、cyanrip、flac）；本脚本负责把这些地址整理成
    `sources/SOURCES-MANIFEST.json` 归档清单，并（在提供本地缓存/后续实现下载后）把源码
    包复制到 `sources/<component>/`，供发布页 / 自建镜像同源托管。

    可用参数：
    - 默认 `-ManifestOnly`：只读 deps-lock.json 生成清单 + 打印人工待办（零网络、零写入大文件）；
    - `-Fetch`：下载源码包并记录 SHA256 —— **尚未实现**（会明确报错），避免误以为已合规；
    - `-Stage -OutDir <dir>`：把本地已缓存的源码包（.scratch 或手工放置）复制到 `<dir>/<component>/`。

    合规要求（完整清单见 docs/PACKAGING.md）：
    1. mpv 需归档其静态链接组件的源码：FFmpeg（GPL 变体）/ libdvdcss 1.6.0 /
       libdvdread / libdvdnav / libbluray 1.5.1，以及构建脚本与版本清单（BtbN/FFmpeg-Builds）；
    2. cyanrip 需归档 cyanrip 源码包 + 其静态链接的 libcdio 2.1.0 / libcdio-paranoia
       与 MSYS2 构建脚本（官方 .github/workflows/main.yml）；
    3. flac / libbluray / Temurin 各自归档上游源码 tarball；
    4. 自建在线镜像（deps-lock.json 中 role=mirror）同样属于再分发，必须同源附源码归档。

.EXAMPLE
    # 只生成归档清单（默认；零网络）
    powershell -File tools/packaging/archive-sources.ps1

    # 把本地缓存的源码包整理到 sources/（需先手工下载/放置）
    powershell -File tools/packaging/archive-sources.ps1 -Stage -OutDir .\dist-packages\sources

    # 下载模式（尚未实现，会报错）
    powershell -File tools/packaging/archive-sources.ps1 -Fetch
#>
[CmdletBinding()]
param(
    # 输出目录（默认 <仓库根>\dist-packages\sources）。
    [string]$OutDir,
    # 本地已缓存源码包的查找目录（默认 <仓库根>\.scratch\sources）。
    [string]$CacheDir,
    # 仅生成清单（默认行为；与 -Stage/-Fetch 互斥）。
    [switch]$ManifestOnly,
    # 把本地缓存的源码包复制到输出目录（不下载）。
    [switch]$Stage,
    # 下载源码包（未实现）。
    [switch]$Fetch
)

. "$PSScriptRoot\common.ps1"

# 需要归档的组件（可再分发 GPL/LGPL 二进制；不含社区数据）。
$sourceComponents = @('mpv', 'libbluray-jar', 'jre8', 'cyanrip', 'flac')
# mpv 静态链接依赖的额外源码（不在 deps-lock 的 sourceUrls 内，需人工收集）。
$mpvBundledSources = @(
    'FFmpeg（GPL 变体，版本以 BtbN/FFmpeg-Builds 构建清单为准）',
    'libdvdcss 1.6.0',
    'libdvdread',
    'libdvdnav',
    'libbluray 1.5.1',
    'BtbN/FFmpeg-Builds 构建脚本与版本清单'
)
# cyanrip 静态链接的额外源码。
$cyanripBundledSources = @(
    'libcdio 2.1.0（GPL-3.0-or-later）',
    'libcdio-paranoia（GPL-3.0-or-later）',
    'MSYS2 MINGW64 依赖源码（meson 构建）',
    'cyanrip .github/workflows/main.yml 构建脚本'
)

$depsLock = Read-DepsLock
$exitCode = 0
try {
    if ($Fetch) {
        throw ("archive-sources.ps1 -Fetch 尚未实现：请先手工下载源码包到 " +
            "$CacheDir 后用 -Stage 整理，或按 docs/PACKAGING.md 上传到发布页/镜像桶。")
    }
    if (-not $OutDir) { $OutDir = Join-Path $script:DefaultOutDir 'sources' }
    if (-not $CacheDir) { $CacheDir = Join-Path $script:RepoRoot '.scratch\sources' }

    Write-Section 'Blushift 依赖对应源码归档'
    Write-Note "deps-lock：$($depsLock.Path)（sha256 $($depsLock.Sha256)）"
    Write-Note "输出目录：$OutDir"
    Write-Note "本地缓存：$CacheDir"

    $entries = [ordered]@{}
    foreach ($key in $sourceComponents) {
        $component = Get-DepsLockComponent -Lock $depsLock -Key $key
        $sourceUrls = @()
        foreach ($url in @($component.sourceUrls)) { if ($url) { $sourceUrls += [string]$url } }
        $archiveUrl = [string](Get-ManifestProperty -Object $component -Name 'sourceArchiveUrl' -Default '')
        $buildUrl = [string](Get-ManifestProperty -Object $component -Name 'buildUrl' -Default '')
        $entry = [ordered]@{
            version           = [string]$component.version
            license           = [string]$component.license
            sourceUrls        = $sourceUrls
            sourceArchiveUrl  = $archiveUrl
            buildUrl          = $buildUrl
            extraBundledSources = @()
            stagedArchive     = $null
            note              = '使用 -Stage 记录本地源码包的 SHA256，脚本不联网'
        }
        if ($key -eq 'mpv') { $entry.extraBundledSources = $mpvBundledSources }
        if ($key -eq 'cyanrip') { $entry.extraBundledSources = $cyanripBundledSources }
        if (-not $archiveUrl) {
            Write-Warn "$key 缺少 sourceArchiveUrl（deps-lock.json），需人工补齐源码归档清单"
        }
        $entries[$key] = $entry
    }

    $manifest = [ordered]@{
        schema      = 1
        generatedAt = Get-UtcTimestamp
        product     = 'Blushift'
        appVersion  = Get-TauriConfigVersion
        depsLock    = [ordered]@{
            path   = 'deps-lock.json'
            sha256 = $depsLock.Sha256
        }
        status      = if ($Stage) { 'staged-local-cache' } else { 'manifest-only-placeholder' }
        components  = $entries
        compliance  = [ordered]@{
            gplv2  = 'GPLv2 §3(a)：随二进制提供/同源托管完整对应源码（含静态链接库）'
            gplv3  = 'GPLv3 §6(d)：通过同一网络位置提供对应源码'
            mirror = '自建镜像（role=mirror）属于再分发，必须同源附源码归档；镜像须内容寻址且不可变'
            todo   = @(
                '下载并归档 mpv 及其静态链接依赖（FFmpeg/libdvdcss/libdvdread/libdvdnav/libbluray）源码',
                '下载并归档 cyanrip 源码包 + libcdio/libcdio-paranoia 源码与构建脚本',
                '下载并归档 flac / libbluray / Temurin 源码 tarball',
                '为每个源码包填写 SHA256 并随发布页公示'
            )
        }
    }

    $stagedCount = 0
    if ($Stage) {
        if (-not (Test-Path -LiteralPath $CacheDir -PathType Container)) {
            Write-Warn "本地缓存目录不存在（$CacheDir）：仅生成清单，无源码包被复制"
        }
        else {
            foreach ($key in $sourceComponents) {
                $componentDir = Join-Path $OutDir $key
                New-Item -ItemType Directory -Path $componentDir -Force | Out-Null
                $candidates = @(Get-ChildItem -LiteralPath $CacheDir -File -Recurse -ErrorAction SilentlyContinue |
                    Where-Object { $_.Name.IndexOf($key, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 })
                foreach ($file in $candidates) {
                    Copy-Item -LiteralPath $file.FullName -Destination (Join-Path $componentDir $file.Name) -Force
                    $sha = Get-FileSha256Hex -Path (Join-Path $componentDir $file.Name)
                    $entries[$key].stagedArchive = [ordered]@{ file = $file.Name; sha256 = $sha }
                    $stagedCount += 1
                    Write-Note "已归档 $key/$($file.Name)（sha256 $sha）"
                }
            }
        }
    }

    New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    $manifestPath = Join-Path $OutDir 'SOURCES-MANIFEST.json'
    Write-JsonFile -Object $manifest -Path $manifestPath

    Write-Section '完成'
    Write-Host "   清单 : $manifestPath"
    Write-Host "   组件 : $($sourceComponents -join ', ')"
    if ($Stage) { Write-Host "   已复制源码包：$stagedCount 个" }
    Write-Host ''
    Write-Host '人工待办（发布前必须完成）：' -ForegroundColor Yellow
    foreach ($todo in $manifest.compliance.todo) { Write-Host "   - $todo" }
    Write-Host ''
    Write-Host '（未实现自动下载；见 docs/PACKAGING.md）' -ForegroundColor Yellow
}
catch {
    Write-Host ''
    Write-Host "源码归档失败：$($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
exit $exitCode
