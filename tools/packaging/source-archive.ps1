#Requires -Version 5.1
<#
Blushift 「GPL 对应源码」归档公共函数。

由同目录 common.ps1 在末尾点源引入，供以下脚本复用：
  - tools/packaging/archive-app-source.ps1   生成/校验 blushift-<version>-source.zip
  - tools/packaging/package-thin.ps1          thin 包随附源码归档 + 生成内嵌许可资源
  - tools/packaging/package-offline.ps1       源码归档进入 payload + manifest
  - tools/packaging/verify-artifacts.ps1      发布前断言源码归档/commit/版本/SHA256/内容

设计要点（GPL-3.0-or-later §6 对应源码义务）：
  - 归档必须来自 **构建 commit**（git archive <commit>），而不是工作区快照；
    工作区有未提交的跟踪改动时默认拒绝（-AllowDirtySource 仅用于本地演练，
    归档内 treeClean=false，发布校验会拒绝）；
  - 只收录构建所需的 git 跟踪源码：crates/（blushift-core 统一核心 +
    blushift-engine 统一运行时内核：内嵌 React WebUI、Headless V2、EAC/CTDB/RS、
    MakeMKV、章节/拆分/OCR、统一 CLI）、linux-headless/（薄 Linux server/CLI 壳）、
    app/、docs/、tools/、LICENSE、NOTICE、
    Cargo.lock、package-lock.json、deps-lock.json 等；research/tmp 等第三方资料/
    大文件缓存不入包；.git/target/node_modules/dist-packages/.worktrees/.scratch
    等未跟踪目录天然不会进入 git archive；
  - 构建产物目录必须排除：app/src-tauri/target/、crates/blushift-core/target/、
    crates/blushift-engine/target/、linux-headless/target/（即便被误 commit 也不得进入
    对应源码归档）；
  - 归档内附加 SOURCE-INFO.json / SOURCE-OFFER.txt / THIRD-PARTY-SOURCES.md
    自描述文件，并生成 .sha256 sidecar、构建元数据 json、可发布的 SOURCE-OFFER 文本；
  - 第三方组件（mpv/FFmpeg、cyanrip/libcdio、flac、libbluray、Temurin）的上游源码
    仍由 tools/packaging/archive-sources.ps1 与发布页同源提供，本归档给出清单与指引。
#>

$script:SourceArchiveAssembliesLoaded = $false
$script:AppSourceArchiveSchema = 1
$script:AppSourceArchiveLicense = 'GPL-3.0-or-later'

# git archive 收录的顶层路径（只含构建所需源码；research/ 与研究缓存不收录）。
# 注意：只在目标 commit 中真实存在（git ls-tree 命中）的路径才会传给 git archive；
$script:AppSourceArchiveIncludePaths = @(
    '.dockerignore',
    'Dockerfile',
    'compose.yaml',
    'docker',
    '.gitattributes',
    '.github',
    '.gitignore',
    'LICENSE',
    'NOTICE',
    'README.md',
    'README.zh-CN.md',
    'README.ja.md',
    'deps-lock.json',
    'app',
    'crates',
    'docs',
    'linux-headless',
    'scripts',
    'tools'
)

# 归档内必须存在的相对路径（相对 blushift-<version>/ 前缀）。
$script:AppSourceArchiveRequiredRelative = @(
    'LICENSE',
    'NOTICE',
    'deps-lock.json',
    'README.md',
    'README.zh-CN.md',
    'README.ja.md',
    '.dockerignore',
    'Dockerfile',
    'compose.yaml',
    'docker/compose.drive.yaml',
    'docs/DOCKER.md',
    'docs/DISC-GUIDE.md',
    'app/package.json',
    'app/package-lock.json',
    'app/src-tauri/Cargo.toml',
    'app/src-tauri/Cargo.lock',
    'app/src-tauri/tauri.conf.json',
    'crates/blushift-core/Cargo.toml',
    'crates/blushift-core/src/lib.rs',
    'crates/blushift-engine/Cargo.toml',
    'crates/blushift-engine/build.rs',
    'crates/blushift-engine/data/ps3-disc-keys.bin',
    'crates/blushift-engine/data/PS3-DISC-KEYS.md',
    'crates/blushift-engine/data/disc-catalog/catalog.zip',
    'crates/blushift-engine/data/disc-catalog/manifest.json',
    'crates/blushift-engine/data/disc-catalog/LICENSE',
    'tools/disc-catalog/build_catalog.py',
    'tools/disc-catalog/test_catalog.py',
    'crates/blushift-engine/src/lib.rs',
    'linux-headless/Cargo.toml',
    'linux-headless/Cargo.lock',
    'linux-headless/src/lib.rs',
    'scripts/check-linux.sh',
    'tools/packaging/common.ps1',
    'tools/packaging/package-offline.ps1',
    'tools/packaging/package-thin.ps1',
    'tools/packaging/verify-artifacts.ps1',
    'docs/PACKAGING.md',
    'docs/DEPENDENCIES.md',
    'SOURCE-INFO.json',
    'SOURCE-OFFER.txt',
    'THIRD-PARTY-SOURCES.md'
)

# 不得出现在归档内的路径片段（防御性校验；未跟踪目录本就不会进入 git archive）。
$script:AppSourceArchiveForbiddenPrefixes = @(
    '.git/',
    '.scratch/',
    '.worktrees/',
    'dist-packages/',
    'target/',
    'node_modules/',
    'app/node_modules/',
    'app/dist/',
    'app/src-tauri/target/',
    'crates/blushift-core/target/',
    'crates/blushift-engine/target/',
    'linux-headless/target/',
    'research/tmp/'
)

# 疑似本地密钥/缓存文件（不应随源码分发）。
$script:AppSourceArchiveForbiddenFilePatterns = @(
    '*.pfx',
    '*.p12',
    '*.pem',
    '*.key',
    '*.dkey',
    '*.snk',
    'id_rsa*',
    '*.keystore',
    '*.jks'
)

function Initialize-SourceArchiveAssemblies {
    if ($script:SourceArchiveAssembliesLoaded) { return }
    Add-Type -AssemblyName System.IO.Compression.FileSystem -ErrorAction Stop
    Add-Type -AssemblyName System.IO.Compression -ErrorAction SilentlyContinue
    $script:SourceArchiveAssembliesLoaded = $true
}

# blushift-<version>-source.zip（名称不含构建时间戳）。
function Get-AppSourceArchiveFileName {
    param([Parameter(Mandatory = $true)][string]$Version)
    return "blushift-$Version-source.zip"
}

function Get-AppSourceArchiveSidecarName {
    param([Parameter(Mandatory = $true)][string]$Version)
    return "$((Get-AppSourceArchiveFileName -Version $Version)).sha256"
}

function Get-AppSourceArchiveMetaName {
    param([Parameter(Mandatory = $true)][string]$Version)
    return "blushift-$Version-source.meta.json"
}

function Get-AppSourceArchiveOfferName {
    param([Parameter(Mandatory = $true)][string]$Version)
    return "blushift-$Version-SOURCE-OFFER.txt"
}

# 解析源码归档使用的 git 状态（commit/dirty/日期）。失败即 throw（缺 git 无法签发对应源码）。
function Get-AppSourceArchiveGitState {
    param([string]$Commit = 'HEAD')
    $repo = $script:RepoRoot
    $resolved = ''
    try {
        $resolved = ([string](& git -C $repo rev-parse --verify "$Commit^{commit}" 2>$null)).Trim()
    }
    catch {
        $resolved = ''
    }
    if ($LASTEXITCODE -ne 0 -or -not $resolved -or $resolved -notmatch '^[0-9a-f]{40}$') {
        throw "无法解析源码归档的 git commit：'$Commit'（仓库：$repo）。GPL 对应源码必须能追溯到构建 commit。"
    }
    $short = ''
    try { $short = ([string](& git -C $repo rev-parse --short=12 $resolved 2>$null)).Trim() } catch { $short = '' }
    if (-not $short) { $short = $resolved.Substring(0, 12) }
    $commitTimestamp = ''
    try { $commitTimestamp = ([string](& git -C $repo show -s --format=%cI $resolved 2>$null)).Trim() } catch { $commitTimestamp = '' }
    $ref = ''
    try { $ref = ([string](& git -C $repo rev-parse --abbrev-ref HEAD 2>$null)).Trim() } catch { $ref = '' }
    if (-not $ref) { $ref = 'HEAD' }

    $statusLines = @()
    try {
        $statusLines = @(& git -C $repo status --porcelain -uno 2>$null)
    }
    catch {
        throw "无法读取 git 工作区状态（$repo）：$($_.Exception.Message)"
    }
    $statusText = (@($statusLines | ForEach-Object { [string]$_ } | Where-Object { $_.Trim().Length -gt 0 }) -join "`n").Trim()
    $dirty = ($statusText.Length -gt 0)

    return [pscustomobject]@{
        Commit          = $resolved
        ShortCommit     = $short
        Ref             = $ref
        CommitTimestamp = $commitTimestamp
        Dirty           = $dirty
        StatusText      = $statusText
        DirtyPaths      = @($statusText -split "`n" | Where-Object { $_.Trim().Length -gt 0 })
    }
}

# 从 deps-lock.json 生成归档内 THIRD-PARTY-SOURCES.md（第三方源码定位/许可，
# 保留 cyanrip/libcdio 既有源码材料与 CUETools 归属）。
function New-AppSourceThirdPartyMd {
    param(
        [Parameter(Mandatory = $true)][string]$Version,
        [Parameter(Mandatory = $true)][string]$Commit
    )
    $depsLock = Read-DepsLock
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('# Blushift 第三方组件对应源码（third-party sources）') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add("本文件由 tools/packaging/archive-app-source.ps1 依据仓库根 ``deps-lock.json`` 生成。") | Out-Null
    $lines.Add("Blushift 版本：$Version；构建 commit：$Commit；deps-lock SHA256：$($depsLock.Sha256)") | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('Blushift 主程序（应用本体）的完整对应源码即本归档；以下为随包分发或以独立进程调用的') | Out-Null
    $lines.Add('第三方组件。按 GPL-2.0 §3 / GPL-3.0 §6 要求，发布方必须在**同一发布位置**提供这些') | Out-Null
    $lines.Add('组件的**完整对应源码**（上游源码包或可复现构建材料），仅链接上游主页不构成合规。') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('## 组件与上游源码') | Out-Null
    $lines.Add('') | Out-Null

    $componentNotes = @{
        'mpv'           = @(
            'Blushift 以独立进程方式调用 mpv.exe（不链接 libmpv，GPL aggregate）。',
            'mpv full 构建静态链接：FFmpeg（GPL 变体）、libdvdcss 1.6.0、libdvdread、libdvdnav、libbluray 1.5.1；',
            '还需归档 BtbN/FFmpeg-Builds 构建脚本与版本清单。'
        )
        'libbluray-jar' = @(
            'BD-J 菜单所需的 libbluray JAR 随 mpv full 包提供（LGPL-2.1）。'
        )
        'jre8'          = @(
            'Temurin JRE 8（GPL-2.0 with Classpath Exception），仅运行期依赖；源码与构建材料见上游 release。'
        )
        'cyanrip'       = @(
            'cyanrip 官方 win64 单文件 exe（GPL-3.0-or-later 有效许可；源码许可 LGPL-2.1-or-later），',
            '静态链接 GPLv3 的 libcdio 2.1.0 / libcdio-paranoia，必须同源提供其源码与 MSYS2 构建脚本；',
            '既有 cyanrip/libcdio 源码材料（tools/packaging/archive-sources.ps1 与 OFFLINE-NOTICES.txt）继续保留。'
        )
        'flac'          = @(
            'FLAC 1.5.0：flac.exe / metaflac.exe 为 GPL-2.0-or-later，libFLAC.dll 为 BSD-3-Clause。'
        )
    }

    foreach ($key in @('mpv', 'libbluray-jar', 'jre8', 'cyanrip', 'flac')) {
        $component = Get-DepsLockComponent -Lock $depsLock -Key $key
        $componentVersion = [string](Get-ManifestProperty -Object $component -Name 'version' -Default '')
        $license = [string](Get-ManifestProperty -Object $component -Name 'license' -Default '')
        $sourceUrls = @(@(Get-ManifestProperty -Object $component -Name 'sourceUrls' -Default @()) | Where-Object { $_ } | ForEach-Object { [string]$_ })
        $archiveUrl = [string](Get-ManifestProperty -Object $component -Name 'sourceArchiveUrl' -Default '')
        $buildUrl = [string](Get-ManifestProperty -Object $component -Name 'buildUrl' -Default '')
        $lines.Add("### $key $componentVersion") | Out-Null
        $lines.Add("") | Out-Null
        $lines.Add("- 许可：$license") | Out-Null
        if ($sourceUrls.Count -gt 0) {
            foreach ($url in $sourceUrls) { $lines.Add("- 源码入口：$url") | Out-Null }
        }
        if ($archiveUrl) { $lines.Add("- 源码归档（上游）：$archiveUrl") | Out-Null }
        if ($buildUrl) { $lines.Add("- 构建脚本/构建材料：$buildUrl") | Out-Null }
        if ($componentNotes.ContainsKey($key)) {
            foreach ($note in $componentNotes[$key]) { $lines.Add("- $note") | Out-Null }
        }
        $lines.Add('') | Out-Null
    }

    $lines.Add('## TheDiscDB 离线盘表') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('盘表源自 [TheDiscDb/data](https://github.com/TheDiscDb/data)，采用 MIT 许可。') | Out-Null
    $lines.Add('固定版本、摘要及许可见 `crates/blushift-engine/data/disc-catalog/`，生成步骤见 `docs/DISC-GUIDE.md`。') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('## 第三方源码整理工具') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('- `tools/packaging/archive-sources.ps1`：读取 deps-lock.json 生成') | Out-Null
    $lines.Add('  `sources/SOURCES-MANIFEST.json`（`-ManifestOnly` 零网络；`-Stage -OutDir <dir>` 整理本地缓存；') | Out-Null
    $lines.Add('  `-Fetch` 尚未实现，需发布方人工下载上游源码包并填写 SHA256）。') | Out-Null
    $lines.Add('- 离线安装包内 `data\deps\OFFLINE-NOTICES.txt` 逐项列出随包第三方组件的版本/许可/源码地址。') | Out-Null
    $lines.Add('- `data\deps\source\GPL-SOURCE-OFFER.txt` 为 Blushift 本体的源码提供声明。') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('## 派生代码归属') | Out-Null
    $lines.Add('') | Out-Null
    $lines.Add('- CTDB / parity repair 派生自 CUETools：Copyright (C) 2008-2024 Gregory S. Chudov') | Out-Null
    $lines.Add('  and CUETools contributors，GPL-2.0-or-later；派生部分以 GPL-3.0-or-later 分发并保留归属，') | Out-Null
    $lines.Add('  详见仓库根 NOTICE。') | Out-Null
    $lines.Add('- Tauri / React / Rust crates 等依赖按各自许可分发；锁定版本见 Cargo.lock / package-lock.json。') | Out-Null
    $lines.Add('') | Out-Null
    return (($lines -join "`n") + "`n")
}

# 生成 SOURCE-OFFER.txt（GPLv3 §6 源码提供声明；随源码归档与安装目录同放）。
function New-AppSourceOfferText {
    param(
        [Parameter(Mandatory = $true)][string]$Version,
        [Parameter(Mandatory = $true)][string]$ArchiveFileName,
        [Parameter(Mandatory = $true)][string]$Commit,
        [string]$CommitTimestamp,
        [bool]$TreeClean = $true
    )
    $template = @'
Blushift — complete corresponding source code
==============================================
Product        : Blushift
Version        : {0}
Source archive : {1}
Build commit   : {2}
Commit time    : {3}
License        : GNU General Public License v3.0 or later (GPL-3.0-or-later); see LICENSE.
Tree clean     : {4}

This archive is the complete corresponding source code for the Blushift
binaries published from the same release directory / release page, as required
by GPL-3.0-or-later section 6. The tree was exported with `git archive` from the
exact build commit above; the release binaries are built from that commit.

Third-party components that are bundled with, or invoked by, the release are
listed in THIRD-PARTY-SOURCES.md inside this archive and in the offline
package's OFFLINE-NOTICES.txt. Their upstream source packages (mpv/FFmpeg,
libbluray, Temurin JRE, cyanrip/libcdio, FLAC) are offered from the same
release channel. tools/packaging/archive-sources.ps1 documents and stages the
required upstream source archives, including the existing cyanrip/libcdio
source material.

Written offer: if you received a Blushift binary without this source archive,
the distributor offers to supply the corresponding source code for at least
three years from the date of distribution, on the same medium or through the
same network location. Contact the distributor identified on the release page.

中文说明：本归档为 Blushift 二进制所对应的完整源码（GPL-3.0-or-later §6）。
若您收到的二进制未附带本归档，发布方承诺自发布之日起至少三年内，通过同一
渠道/介质提供对应源码。第三方组件的上游源码清单见 THIRD-PARTY-SOURCES.md
及离线包内 OFFLINE-NOTICES.txt。
'@
    $treeCleanText = if ($TreeClean) { 'true (SOURCE-INFO.json treeClean=true)' } else { 'false（开发演练归档，不用于发布）' }
    return ($template -f $Version, $ArchiveFileName, $Commit, $CommitTimestamp, $treeCleanText)
}

# 读取 zip 归档内某个文本条目（按相对名后缀匹配；兼容前缀目录）。
function Get-AppSourceArchiveTextEntry {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$RelativeName
    )
    Assert-FileExists -Path $Path -Description 'GPL 对应源码归档'
    Initialize-SourceArchiveAssemblies
    $resolved = (Resolve-Path -LiteralPath $Path).Path
    $zip = [System.IO.Compression.ZipFile]::OpenRead($resolved)
    try {
        $wanted = $RelativeName -replace '\\', '/'
        $entry = @($zip.Entries | Where-Object {
                $name = $_.FullName -replace '\\', '/'
                ($name -eq $wanted) -or $name.EndsWith("/$wanted")
            } | Select-Object -First 1)
        if ($entry.Count -eq 0) { throw "源码归档缺少条目：$RelativeName（$Path）" }
        $stream = $entry[0].Open()
        try {
            $reader = New-Object System.IO.StreamReader($stream, (New-Object System.Text.UTF8Encoding($false)))
            try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
        }
        finally {
            $stream.Dispose()
        }
    }
    finally {
        $zip.Dispose()
    }
}

# 校验源码归档：命名/版本/commit/SHA?（SHA 由调用方比对）/必需文件/禁出路径/SOURCE-INFO。
# 失败 throw；成功返回归档元数据（含内部 SOURCE-INFO.json 对象）。
function Test-AppSourceArchive {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$ExpectedVersion,
        [string]$ExpectedCommitBase,
        [switch]$RequireClean
    )
    Assert-FileExists -Path $Path -Description 'GPL 对应源码归档'
    Initialize-SourceArchiveAssemblies
    $resolved = (Resolve-Path -LiteralPath $Path).Path
    $leaf = Split-Path -Leaf $resolved
    $nameMatch = [regex]::Match($leaf, '^blushift-(?<version>[0-9A-Za-z][0-9A-Za-z._-]*)-source\.zip$')
    if (-not $nameMatch.Success) {
        throw "源码归档命名不符合 blushift-<version>-source.zip（GPL 对应源码约定）：$leaf"
    }
    $nameVersion = $nameMatch.Groups['version'].Value
    if ($ExpectedVersion -and ($nameVersion -ne $ExpectedVersion)) {
        throw "源码归档文件名版本（$nameVersion）与期望版本（$ExpectedVersion）不一致：$leaf"
    }

    $zip = [System.IO.Compression.ZipFile]::OpenRead($resolved)
    try {
        $entries = @($zip.Entries | ForEach-Object {
                [pscustomobject]@{
                    Name   = ($_.FullName -replace '\\', '/')
                    Length = [long]$_.Length
                }
            })
        if ($entries.Count -lt 20) {
            throw "源码归档条目过少（$($entries.Count)），疑似残缺或导出失败：$resolved"
        }

        $prefixMatch = [regex]::Match($entries[0].Name, '^(?<prefix>blushift-[^/]+/)')
        if (-not $prefixMatch.Success) {
            throw "源码归档缺少 blushift-<version>/ 顶层目录（git archive --prefix 未生效）：$resolved"
        }
        $prefix = $prefixMatch.Groups['prefix'].Value
        $expectedPrefix = "blushift-$nameVersion/"
        if ($prefix -ne $expectedPrefix) {
            throw "源码归档顶层目录（$prefix）与文件名版本（$nameVersion）不一致"
        }
        $relative = @()
        foreach ($entry in $entries) {
            if ($entry.Name.StartsWith($prefix)) {
                $relative += $entry.Name.Substring($prefix.Length)
            }
            else {
                $relative += $entry.Name
            }
        }
        foreach ($required in $script:AppSourceArchiveRequiredRelative) {
            if (@($relative | Where-Object { $_ -eq $required }).Count -eq 0) {
                throw "源码归档缺少必需文件：$required"
            }
        }
        foreach ($entry in $entries) {
            if ($entry.Name -match '(^|/)\.\.(/|$)' -or $entry.Name -match '(^|/)\.(/|$)') {
                throw "源码归档含非法相对路径：$($entry.Name)"
            }
            foreach ($bad in $script:AppSourceArchiveForbiddenPrefixes) {
                $normalizedBad = $bad -replace '\\', '/'
                if ($entry.Name.StartsWith($normalizedBad) -or $entry.Name.IndexOf("/$normalizedBad", [System.StringComparison]::Ordinal) -ge 0) {
                    throw "源码归档包含应排除的路径：$($entry.Name)（命中 $bad）"
                }
            }
            foreach ($pattern in $script:AppSourceArchiveForbiddenFilePatterns) {
                if ($entry.Name -like $pattern) {
                    throw "源码归档包含疑似本地密钥/缓存文件：$($entry.Name)"
                }
            }
        }

        $infoText = Get-AppSourceArchiveTextEntry -Path $resolved -RelativeName 'SOURCE-INFO.json'
        try {
            $sourceInfo = $infoText | ConvertFrom-Json
        }
        catch {
            throw "源码归档内 SOURCE-INFO.json 解析失败：$($_.Exception.Message)"
        }
        $schema = Get-ManifestProperty -Object $sourceInfo -Name 'schema' -Default 0
        if ([int]$schema -ne 1) { throw "源码归档 SOURCE-INFO.json schema=$schema（期望 1）" }
        $product = [string](Get-ManifestProperty -Object $sourceInfo -Name 'product')
        if ($product -ne 'Blushift') { throw "源码归档 SOURCE-INFO.json product='$product'（期望 Blushift）" }
        $infoVersion = [string](Get-ManifestProperty -Object $sourceInfo -Name 'version')
        if ($infoVersion -ne $nameVersion) {
            throw "源码归档 SOURCE-INFO.json version=$infoVersion 与文件名版本 $nameVersion 不一致"
        }
        if ($ExpectedVersion -and $infoVersion -ne $ExpectedVersion) {
            throw "源码归档 SOURCE-INFO.json version=$infoVersion 与期望版本 $ExpectedVersion 不一致"
        }
        $infoCommit = [string](Get-ManifestProperty -Object $sourceInfo -Name 'commit')
        if ($infoCommit -notmatch '^[0-9a-f]{40}$') {
            throw "源码归档 SOURCE-INFO.json commit='$infoCommit'（应为 40 位小写 hex）"
        }
        if ($ExpectedCommitBase) {
            $expectedBase = $ExpectedCommitBase -replace '-dirty$', ''
            if (-not $infoCommit.StartsWith($expectedBase, [System.StringComparison]::Ordinal)) {
                throw "源码归档 commit=$infoCommit 与期望构建 commit=$ExpectedCommitBase 不一致"
            }
        }
        $treeClean = [bool](Get-ManifestProperty -Object $sourceInfo -Name 'treeClean' -Default $false)
        if ($RequireClean -and -not $treeClean) {
            throw "源码归档 SOURCE-INFO.json treeClean=false（生成时工作区有未提交跟踪改动），不满足发布要求"
        }
        $license = [string](Get-ManifestProperty -Object $sourceInfo -Name 'license' -Default '')
        if ($license -notlike 'GPL-3.0-or-later*') {
            throw "源码归档 SOURCE-INFO.json license='$license'（期望 GPL-3.0-or-later）"
        }
        foreach ($metaName in @('SOURCE-OFFER.txt', 'THIRD-PARTY-SOURCES.md')) {
            $text = Get-AppSourceArchiveTextEntry -Path $resolved -RelativeName $metaName
            if (-not $text -or $text.Trim().Length -lt 64) {
                throw "源码归档内 $metaName 内容异常（过短），疑似生成失败"
            }
        }

        return [pscustomobject]@{
            Path        = $resolved
            FileName    = $leaf
            Format      = 'zip'
            Version     = $infoVersion
            Commit      = $infoCommit
            ShortCommit = [string](Get-ManifestProperty -Object $sourceInfo -Name 'shortCommit')
            TreeClean   = $treeClean
            License     = $license
            Prefix      = $prefix
            EntryCount  = $entries.Count
            SourceInfo  = $sourceInfo
        }
    }
    finally {
        $zip.Dispose()
    }
}

# 向 zip 追加/替换文本条目（UTF-8 无 BOM；使用 commit 时间戳保证可复现）。
function Add-AppSourceArchiveTextEntry {
    param(
        $Zip,
        [Parameter(Mandatory = $true)][string]$Prefix,
        [Parameter(Mandatory = $true)][string]$RelativeName,
        [Parameter(Mandatory = $true)][string]$Text,
        $Timestamp
    )
    $entryName = "$Prefix$($RelativeName -replace '\\', '/')"
    $existing = $Zip.GetEntry($entryName)
    if ($null -ne $existing) { $existing.Delete() }
    $entry = $Zip.CreateEntry($entryName, [System.IO.Compression.CompressionLevel]::Optimal)
    if ($null -ne $Timestamp) {
        try { $entry.LastWriteTime = $Timestamp } catch { }
    }
    $stream = $entry.Open()
    try {
        $writer = New-Object System.IO.StreamWriter($stream, (New-Object System.Text.UTF8Encoding($false)))
        try { $writer.Write($Text) } finally { $writer.Dispose() }
    }
    finally {
        $stream.Dispose()
    }
}

# 写发布证据：<archive>.sha256 / SOURCE-OFFER.txt / source.meta.json（dist-packages 内）。
function Write-AppSourceArchiveEvidence {
    param(
        [Parameter(Mandatory = $true)]$ArchiveInfo,
        [string]$OutDir
    )
    if (-not $OutDir) { $OutDir = Split-Path -Parent $ArchiveInfo.Path }
    if (-not (Test-Path -LiteralPath $OutDir -PathType Container)) {
        New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    }
    $encoding = New-Object System.Text.UTF8Encoding($false)
    $sidecarPath = Join-Path $OutDir $ArchiveInfo.SidecarFileName
    [System.IO.File]::WriteAllText($sidecarPath, "$($ArchiveInfo.Sha256)  $($ArchiveInfo.FileName)`n", $encoding)
    $offerPath = Join-Path $OutDir $ArchiveInfo.OfferFileName
    [System.IO.File]::WriteAllText($offerPath, $ArchiveInfo.OfferText, $encoding)
    $metaPath = Join-Path $OutDir $ArchiveInfo.MetaFileName
    $meta = [ordered]@{
        schema        = 1
        product       = 'Blushift'
        version       = $ArchiveInfo.Version
        license       = $script:AppSourceArchiveLicense
        archive       = $ArchiveInfo.FileName
        archiveFormat = $ArchiveInfo.Format
        commit        = $ArchiveInfo.Commit
        shortCommit   = $ArchiveInfo.ShortCommit
        treeClean     = [bool]$ArchiveInfo.TreeClean
        sizeBytes     = [long]$ArchiveInfo.SizeBytes
        sha256        = $ArchiveInfo.Sha256
        entryCount    = [int]$ArchiveInfo.EntryCount
        sidecar       = $ArchiveInfo.SidecarFileName
        offerFile     = $ArchiveInfo.OfferFileName
        generator     = 'tools/packaging/archive-app-source.ps1'
        verification  = 'Test-AppSourceArchive: naming, version, commit, required paths, forbidden paths, SOURCE-INFO, self-describing files'
    }
    Write-JsonFile -Object $meta -Path $metaPath
    Write-Note "源码归档证据：$($ArchiveInfo.FileName).sha256 / $($ArchiveInfo.OfferFileName) / $($ArchiveInfo.MetaFileName)"
}

# 生成 blushift-<version>-source.zip（从指定 commit 用 git archive 导出）。
function New-AppSourceArchive {
    [CmdletBinding()]
    param(
        [string]$OutDir,
        [string]$Version,
        [string]$Commit = 'HEAD',
        [switch]$AllowDirtySource,
        [switch]$NoEvidence
    )
    $configVersion = Get-TauriConfigVersion
    if (-not $Version) { $Version = $configVersion }
    if ($Version -ne $configVersion) {
        throw "源码归档版本（$Version）必须与 app/src-tauri/tauri.conf.json 版本（$configVersion）一致"
    }
    if ($Version -notmatch '^[0-9A-Za-z][0-9A-Za-z._-]{0,63}$') {
        throw "版本号无法安全用于源码归档文件名：'$Version'"
    }
    $out = Resolve-PackagingOutDir -OutDir $OutDir
    $git = Get-AppSourceArchiveGitState -Commit $Commit
    if ($git.Dirty -and -not $AllowDirtySource) {
        throw ("工作区存在未提交的跟踪文件改动，拒绝生成 GPL「对应源码」归档（必须与构建 commit 严格对应）：`n" +
            $git.StatusText + "`n" +
            "请先 git commit；仅在本地开发演练时可显式传 -AllowDirtySource（归档会被标记 treeClean=false，发布校验会拒绝）。")
    }

    $archiveName = Get-AppSourceArchiveFileName -Version $Version
    $prefix = "blushift-$Version/"
    $tmpRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("blushift-source-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmpRoot -Force | Out-Null
    $tmpZip = Join-Path $tmpRoot $archiveName
    try {
        # 仅收录在目标 commit 中真实存在的顶层路径（避免 pathspec 报错）。
        $includePaths = New-Object System.Collections.Generic.List[string]
        foreach ($relativePath in $script:AppSourceArchiveIncludePaths) {
            $probe = @()
            try { $probe = @(& git -C $script:RepoRoot ls-tree --name-only $git.Commit -- $relativePath 2>$null) } catch { $probe = @() }
            if ($LASTEXITCODE -eq 0 -and @($probe | Where-Object { [string]$_ }).Count -gt 0) {
                $includePaths.Add($relativePath) | Out-Null
            }
        }
        if ($includePaths.Count -eq 0) { throw "在 commit $($git.ShortCommit) 中没有找到可归档的源码路径" }

        $gitArgs = @('-C', $script:RepoRoot, 'archive', '--format=zip', "--prefix=$prefix", '-o', $tmpZip, $git.Commit, '--') + @($includePaths)
        & git @gitArgs
        if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $tmpZip -PathType Leaf)) {
            throw "git archive 导出源码失败（exit=$LASTEXITCODE，commit=$($git.Commit)）"
        }

        # 自描述元数据（随归档同放；SOURCE-INFO 不含自身 SHA，SHA 由 sidecar/manifest 记录）。
        $sourceInfo = [ordered]@{
            schema           = $script:AppSourceArchiveSchema
            product          = 'Blushift'
            version          = $Version
            license          = $script:AppSourceArchiveLicense
            commit           = $git.Commit
            shortCommit      = $git.ShortCommit
            ref              = $git.Ref
            treeClean        = (-not $git.Dirty)
            dirty            = [bool]$git.Dirty
            dirtyPaths       = @($git.DirtyPaths)
            archiveFormat    = 'zip'
            exportMethod     = 'git archive（只含 git 跟踪文件；未跟踪的 .git/target/node_modules/dist-packages/.worktrees/.scratch 不入包）'
            includePaths     = @($includePaths)
            commitTimestamp  = $git.CommitTimestamp
            generator        = 'tools/packaging/archive-app-source.ps1'
            requiredFiles    = @($script:AppSourceArchiveRequiredRelative)
            thirdPartySources = 'THIRD-PARTY-SOURCES.md'
            sourceOffer      = 'SOURCE-OFFER.txt'
        }
        $sourceInfoJson = (($sourceInfo | ConvertTo-Json -Depth 8) + "`n")
        $thirdPartyMd = New-AppSourceThirdPartyMd -Version $Version -Commit $git.Commit
        $offerText = New-AppSourceOfferText -Version $Version -ArchiveFileName $archiveName -Commit $git.Commit -CommitTimestamp $git.CommitTimestamp -TreeClean (-not $git.Dirty)

        $timestamp = $null
        if ($git.CommitTimestamp) {
            try {
                $timestamp = [datetimeoffset]::Parse($git.CommitTimestamp, [System.Globalization.CultureInfo]::InvariantCulture)
            }
            catch { $timestamp = $null }
        }

        Initialize-SourceArchiveAssemblies
        $zip = [System.IO.Compression.ZipFile]::Open($tmpZip, [System.IO.Compression.ZipArchiveMode]::Update)
        try {
            Add-AppSourceArchiveTextEntry -Zip $zip -Prefix $prefix -RelativeName 'SOURCE-INFO.json' -Text $sourceInfoJson -Timestamp $timestamp
            Add-AppSourceArchiveTextEntry -Zip $zip -Prefix $prefix -RelativeName 'SOURCE-OFFER.txt' -Text $offerText -Timestamp $timestamp
            Add-AppSourceArchiveTextEntry -Zip $zip -Prefix $prefix -RelativeName 'THIRD-PARTY-SOURCES.md' -Text $thirdPartyMd -Timestamp $timestamp
        }
        finally {
            $zip.Dispose()
        }

        # 先验证（含内部 SOURCE-INFO/命名/必需文件/禁出路径），再落盘并计算 SHA256。
        $validation = Test-AppSourceArchive -Path $tmpZip -ExpectedVersion $Version -ExpectedCommitBase $git.ShortCommit
        $sha256 = Get-FileSha256Hex -Path $tmpZip
        $sizeBytes = [long](Get-Item -LiteralPath $tmpZip).Length
        $archivePath = Join-Path $out $archiveName
        if (Test-Path -LiteralPath $archivePath -PathType Leaf) {
            Remove-Item -LiteralPath $archivePath -Force
        }
        Move-Item -LiteralPath $tmpZip -Destination $archivePath -Force

        $info = [pscustomobject]@{
            FileName         = $archiveName
            Path             = $archivePath
            Format           = 'zip'
            Version          = $Version
            Commit           = $git.Commit
            ShortCommit      = $git.ShortCommit
            TreeClean        = (-not $git.Dirty)
            Dirty            = [bool]$git.Dirty
            SizeBytes        = $sizeBytes
            Sha256           = $sha256
            EntryCount       = [int]$validation.EntryCount
            License          = $script:AppSourceArchiveLicense
            SourceInfo       = $sourceInfo
            OfferText        = $offerText
            ThirdPartyMd     = $thirdPartyMd
            IncludePaths     = @($includePaths)
            SidecarFileName  = (Get-AppSourceArchiveSidecarName -Version $Version)
            MetaFileName     = (Get-AppSourceArchiveMetaName -Version $Version)
            OfferFileName    = (Get-AppSourceArchiveOfferName -Version $Version)
        }
        if (-not $NoEvidence) { Write-AppSourceArchiveEvidence -ArchiveInfo $info -OutDir $out }
        return $info
    }
    finally {
        if (Test-Path -LiteralPath $tmpRoot) {
            Remove-Item -LiteralPath $tmpRoot -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

# 复用预生成的源码归档（CI 分步：先归档，再分别打包 thin/offline）；校验后复制到 OutDir 并写证据。
function Import-AppSourceArchive {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$OutDir,
        [string]$Version,
        [switch]$RequireClean
    )
    $configVersion = Get-TauriConfigVersion
    if (-not $Version) { $Version = $configVersion }
    if ($Version -ne $configVersion) {
        throw "源码归档版本（$Version）必须与 tauri.conf.json 版本（$configVersion）一致"
    }
    $validation = Test-AppSourceArchive -Path $Path -ExpectedVersion $Version -RequireClean:$RequireClean
    $out = Resolve-PackagingOutDir -OutDir $OutDir
    $archiveName = Get-AppSourceArchiveFileName -Version $Version
    $dest = Join-Path $out $archiveName
    $sourceResolved = (Resolve-Path -LiteralPath $Path).Path
    if ($sourceResolved -ne $dest) {
        if (Test-Path -LiteralPath $dest -PathType Leaf) { Remove-Item -LiteralPath $dest -Force }
        Copy-Item -LiteralPath $sourceResolved -Destination $dest -Force
    }
    $sha256 = Get-FileSha256Hex -Path $dest
    $sizeBytes = [long](Get-Item -LiteralPath $dest).Length
    $offerText = Get-AppSourceArchiveTextEntry -Path $dest -RelativeName 'SOURCE-OFFER.txt'
    $info = [pscustomobject]@{
        FileName        = $archiveName
        Path            = $dest
        Format          = 'zip'
        Version         = $validation.Version
        Commit          = $validation.Commit
        ShortCommit     = $validation.ShortCommit
        TreeClean       = [bool]$validation.TreeClean
        Dirty           = (-not [bool]$validation.TreeClean)
        SizeBytes       = $sizeBytes
        Sha256          = $sha256
        EntryCount      = [int]$validation.EntryCount
        License         = $validation.License
        SourceInfo      = $validation.SourceInfo
        OfferText       = $offerText
        ThirdPartyMd    = $null
        IncludePaths    = @()
        SidecarFileName = (Get-AppSourceArchiveSidecarName -Version $Version)
        MetaFileName    = (Get-AppSourceArchiveMetaName -Version $Version)
        OfferFileName   = (Get-AppSourceArchiveOfferName -Version $Version)
    }
    Write-AppSourceArchiveEvidence -ArchiveInfo $info -OutDir $out
    return $info
}

# 解析本次打包应使用的源码归档：优先复用指定归档（-SourceArchivePath）或 dist-packages 内
# 与当前 commit/版本匹配的既有归档（同一发布批次 thin/offline 必须引用同一 SHA256）；
# 否则从构建 commit 重新生成。
function Resolve-AppSourceArchive {
    [CmdletBinding()]
    param(
        [string]$OutDir,
        [string]$Version,
        [string]$Commit = 'HEAD',
        [switch]$AllowDirtySource,
        [string]$SourceArchivePath
    )
    if ($SourceArchivePath) {
        return Import-AppSourceArchive -Path $SourceArchivePath -OutDir $OutDir -Version $Version -RequireClean:(-not $AllowDirtySource)
    }
    $configVersion = Get-TauriConfigVersion
    if (-not $Version) { $Version = $configVersion }
    $out = Resolve-PackagingOutDir -OutDir $OutDir
    $candidate = Join-Path $out (Get-AppSourceArchiveFileName -Version $Version)
    if (Test-Path -LiteralPath $candidate -PathType Leaf) {
        $git = Get-AppSourceArchiveGitState -Commit $Commit
        try {
            $existing = Test-AppSourceArchive -Path $candidate -ExpectedVersion $Version `
                -ExpectedCommitBase $git.ShortCommit -RequireClean:(-not $git.Dirty)
            if ($existing.TreeClean -eq (-not $git.Dirty)) {
                Write-Note "复用 dist-packages 内既有源码归档（同 commit/版本）：$($existing.FileName)"
                return Import-AppSourceArchive -Path $candidate -OutDir $out -Version $Version -RequireClean:(-not $git.Dirty)
            }
        }
        catch {
            Write-Warn "dist-packages 内既有源码归档不可复用（$($_.Exception.Message)）；将从当前 commit 重新生成。"
        }
    }
    return New-AppSourceArchive -OutDir $out -Version $Version -Commit $Commit -AllowDirtySource:$AllowDirtySource
}

# 转换成 manifest 里的 sourceArchive 块（verify-artifacts 逐字段断言）。
function ConvertTo-AppSourceArchiveManifestEntry {
    param(
        [Parameter(Mandatory = $true)]$ArchiveInfo,
        [Parameter(Mandatory = $true)][bool]$Embedded,
        [string]$PayloadPath,
        [string]$Location
    )
    $entry = [ordered]@{
        file        = [string]$ArchiveInfo.FileName
        format      = 'zip'
        version     = [string]$ArchiveInfo.Version
        commit      = [string]$ArchiveInfo.Commit
        shortCommit = [string]$ArchiveInfo.ShortCommit
        treeClean   = [bool]$ArchiveInfo.TreeClean
        sizeBytes   = [long]$ArchiveInfo.SizeBytes
        sha256      = [string]$ArchiveInfo.Sha256
        sidecar     = [string]$ArchiveInfo.SidecarFileName
        metaFile    = [string]$ArchiveInfo.MetaFileName
        offerFile   = [string]$ArchiveInfo.OfferFileName
        license     = $script:AppSourceArchiveLicense
        embedded    = $Embedded
    }
    if ($Location) { $entry.location = $Location }
    if ($Embedded) {
        if (-not $PayloadPath) { throw '嵌入式源码归档必须给出 PayloadPath（payload 内相对路径）' }
        $entry.payloadPath = $PayloadPath
    }
    return $entry
}
