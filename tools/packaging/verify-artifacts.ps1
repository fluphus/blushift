#Requires -Version 5.1
<#
.SYNOPSIS
    校验 dist-packages\ 下 Blushift 打包产物：manifest 完整性、大小、SHA256、
    安装器内容（payload/helper/禁出项）、版本与 commit 一致性、签名状态；
    并校验已存在平台子目录的 SHA256SUMS.txt 与根目录源码归档 sidecar。

.DESCRIPTION
    不执行安装、不修改系统；只读文件 + 校验哈希。适合发布前 Gate 与回归。

    R101（GPL 合规）新增：
      - schema=3 起每个 manifest 必含 sourceArchive（blushift-<version>-source.zip）与 gplCompliance；
        校验文件存在/大小/SHA256/版本/commit、源码归档内部 SOURCE-INFO/必需文件/禁出路径；
      - offline 额外校验：payload 自描述清单与安装器 payload 均包含源码归档、.sha256、written offer、
        Blushift LICENSE/NOTICE；thin 额外校验安装器内嵌 data/source 许可资源且不内嵌源码归档；
      - 所有 manifest 必须引用同一份源码归档（同 commit/SHA256）；源码归档 treeClean=false 直接失败。

    发布校验范围：
      - 每个 manifest 绑定自己的 installer.nsi 证据文件（dist-packages 内），
        不再共用 target\release\nsis\x64\installer.nsi（会被后续构建覆盖导致误判）；
      - manifest 字段用 PSObject.Properties 安全检查，坏 manifest 汇总为失败项而不是中断；
      - 校验 helper 存在且仅一份、离线 payload 清单/计数逐项匹配、libmmbd64.dll 等禁出项；
      - 校验三处版本号一致性、manifest stamp/builtAtUtc/产物命名一致性、
        thin/offline 必须同一 commit 构建（-AllowMixedCommits 可放行）；
      - -Strict：要求完整版 7z.exe 解包验证（无 7z 或降级校验即失败），用于发布/CI 门禁。

    平台发布（无 manifest）新增：
      - 已存在的平台子目录（windows/linux/linux-headless，或其他带 SHA256SUMS.txt
        的直接子目录）必须逐条校验；清单缺文件、哈希不符、重复条目、路径越界
        （绝对路径 / `..` / 符号链接）以及未纳入清单的文件都会失败（README.txt 例外）；
      - 根目录 `blushift-<version>-source.zip` 独立校验 `.sha256` / `.meta.json` /
        `SOURCE-OFFER` sidecar；孤立的 sidecar（对应 zip 缺失）也会失败；
      - 仍保留老平铺 manifest 行为：根目录存在 *.manifest.json 时按原逻辑校验。

.EXAMPLE
    npm run package:verify
    npm run package:verify:strict
    powershell -File tools/packaging/verify-artifacts.ps1 -SevenZipPath 'C:\Program Files\7-Zip\7z.exe'
    powershell -File tools/packaging/verify-artifacts.ps1 -Installer dist-packages\xxx-setup.exe
#>
[CmdletBinding()]
param(
    [string]$OutDir,
    # 只校验指定安装包内部内容（跳过 manifest 扫描）
    [string]$Installer,
    [string]$SevenZipPath,
    # 发布/CI 门禁：要求完整版 7z.exe 解包校验；任何降级/告警都判失败。
    [switch]$Strict,
    # 7z 可用时校验解出的全部 payload 文件哈希（默认只校验 mpv.exe / java.exe / jvm.dll）。
    [switch]$FullPayloadHash,
    # 允许 thin/offline 来自不同 commit（默认拒绝：发布产物必须同一 commit 构建）。
    [switch]$AllowMixedCommits
)

. "$PSScriptRoot\common.ps1"

$exitCode = 0
$failures = New-Object System.Collections.Generic.List[string]
$warnings = New-Object System.Collections.Generic.List[string]
$checkedArtifacts = 0
$checkedManifests = 0
$checkedPlatformDirs = 0
$checkedPlatformFiles = 0
$checkedSourceArchives = 0

function Add-Failure {
    param([string]$Message)
    $script:failures.Add($Message) | Out-Null
}

function Add-Warning {
    param([string]$Message)
    $script:warnings.Add($Message) | Out-Null
}

function ConvertTo-ManifestUtc {
    param([string]$Text)
    if (-not $Text) { return $null }
    try {
        return [datetime]::Parse(
            $Text,
            [System.Globalization.CultureInfo]::InvariantCulture,
            ([System.Globalization.DateTimeStyles]::AssumeUniversal -bor [System.Globalization.DateTimeStyles]::AdjustToUniversal))
    }
    catch {
        return $null
    }
}

# ---------------------------------------------------------------------------
# 平台子目录 SHA256SUMS.txt（无 manifest 的平台发布布局）
# ---------------------------------------------------------------------------
function Test-PlatformSha256Sums {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$PlatformDir,
        [Parameter(Mandatory = $true)][string]$PlatformName
    )

    $platformItem = Get-Item -LiteralPath $PlatformDir -Force
    if (($platformItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        Add-Failure "平台目录 $PlatformName 是符号链接/重解析点（拒绝越界）"
        return
    }
    $sumsPath = Join-Path $PlatformDir 'SHA256SUMS.txt'
    if (-not (Test-Path -LiteralPath $sumsPath -PathType Leaf)) {
        Add-Failure "平台目录 $PlatformName 缺少 SHA256SUMS.txt（拒绝漏验）"
        return
    }
    $sumsItem = Get-Item -LiteralPath $sumsPath -Force
    if (($sumsItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 是符号链接/重解析点（拒绝越界）"
        return
    }
    $rootFull = [System.IO.Path]::GetFullPath($PlatformDir)
    $rootPrefix = $rootFull.TrimEnd([char[]]@('\', '/')) + [System.IO.Path]::DirectorySeparatorChar
    $lines = @(Get-Content -LiteralPath $sumsPath -Encoding UTF8)
    if ($lines.Count -eq 0) {
        Add-Failure "平台目录 $PlatformName 的 SHA256SUMS.txt 为空（拒绝漏验）"
        return
    }

    $seen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    $entries = 0
    $lineNumber = 0
    foreach ($rawLine in $lines) {
        $lineNumber++
        $line = ([string]$rawLine).Trim()
        if ($line.Length -eq 0) { continue }
        if ($line.StartsWith('#')) {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 第 $lineNumber 行是注释而非校验条目（拒绝漏验）"
            continue
        }
        $match = [regex]::Match($line, '^(?<hash>[0-9A-Fa-f]{64})[ \t]+\*?(?<path>.+)$')
        if (-not $match.Success) {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 第 $lineNumber 行格式非法（拒绝漏验）：$line"
            continue
        }
        $expectedHash = $match.Groups['hash'].Value.ToLowerInvariant()
        $relative = $match.Groups['path'].Value
        $normalized = $relative -replace '\\', '/'
        if ($normalized.StartsWith('/') -or $normalized.StartsWith('//') -or
            $normalized.Contains(':') -or $normalized -match '(^|/)\.\.(/|$)') {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 第 $lineNumber 行越界路径（拒绝越界）：$relative"
            continue
        }
        if ($normalized -eq 'SHA256SUMS.txt') {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 不得自引用：$relative"
            continue
        }

        $fullPath = ''
        try {
            $fullPath = [System.IO.Path]::GetFullPath((Join-Path $PlatformDir $relative))
        }
        catch {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 第 $lineNumber 行路径无法解析：$relative（$($_.Exception.Message)）"
            continue
        }
        if ($fullPath.Equals($rootFull, [System.StringComparison]::OrdinalIgnoreCase)) {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 第 $lineNumber 行必须指向文件而非目录：$relative"
            continue
        }
        if (-not $fullPath.StartsWith($rootPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 第 $lineNumber 行越界路径（拒绝越界）：$relative"
            continue
        }
        $canonicalRelative = $fullPath.Substring($rootFull.Length).TrimStart([char[]]@('\', '/')) -replace '\\', '/'
        if (-not $seen.Add($canonicalRelative)) {
            Add-Failure "平台目录 $PlatformName/SHA256SUMS.txt 重复条目：$relative"
            continue
        }
        if (-not (Test-Path -LiteralPath $fullPath -PathType Leaf)) {
            Add-Failure "平台目录 $PlatformName 清单条目缺失：$relative"
            continue
        }
        $item = Get-Item -LiteralPath $fullPath -Force
        if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            Add-Failure "平台目录 $PlatformName 清单条目是符号链接/重解析点（拒绝越界）：$relative"
            continue
        }
        $parent = $item.Directory
        $escaped = $false
        while ($null -ne $parent -and $parent.FullName.Length -gt $rootFull.Length) {
            if (($parent.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                $escaped = $true
                break
            }
            $parent = $parent.Parent
        }
        if ($escaped) {
            Add-Failure "平台目录 $PlatformName 清单条目的父目录是符号链接/重解析点（拒绝越界）：$relative"
            continue
        }
        $actualHash = Get-FileSha256Hex -Path $fullPath
        if ($actualHash -ne $expectedHash) {
            Add-Failure "平台目录 $PlatformName/$relative SHA256 不符：清单=$expectedHash 实际=$actualHash"
            continue
        }
        $script:checkedPlatformFiles++
        $entries++
        Write-Host ("    OK  {0}/{1}  sha256={2}" -f $PlatformName, $relative, $actualHash)
    }

    if ($entries -eq 0) {
        Add-Failure "平台目录 $PlatformName 的 SHA256SUMS.txt 没有有效校验条目（拒绝漏验）"
    }

    # 清单之外的文件默认也不放过：仅 README.txt（发布说明）允许不进入哈希清单。
    $unlisted = New-Object System.Collections.Generic.List[string]
    $directories = New-Object System.Collections.Generic.Stack[string]
    $directories.Push($rootFull)
    while ($directories.Count -gt 0) {
        $directory = $directories.Pop()
        try {
            $entryPaths = @([System.IO.Directory]::EnumerateFileSystemEntries($directory))
        }
        catch {
            Add-Failure "平台目录 $PlatformName 无法枚举：$directory（$($_.Exception.Message)）"
            continue
        }
        foreach ($entryPath in $entryPaths) {

            $entryAttributes = [System.IO.File]::GetAttributes($entryPath)
            $relativeEntry = $entryPath.Substring($rootFull.Length).TrimStart([char[]]@('\', '/')) -replace '\\', '/'
            if (($entryAttributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                Add-Failure "平台目录 $PlatformName 含符号链接/重解析点（拒绝越界）：$relativeEntry"
                continue
            }
            if (($entryAttributes -band [System.IO.FileAttributes]::Directory) -ne 0) {
                $directories.Push($entryPath)
                continue
            }
            if ($relativeEntry -eq 'SHA256SUMS.txt') { continue }
            if ($relativeEntry -eq 'README.txt') { continue }
            if (-not $seen.Contains($relativeEntry)) {
                $unlisted.Add($relativeEntry) | Out-Null
            }
        }
    }
    foreach ($relativeEntry in @($unlisted | Sort-Object)) {
        Add-Failure "平台目录 $PlatformName 存在未纳入 SHA256SUMS.txt 的文件（拒绝漏验）：$relativeEntry"
    }
    $script:checkedPlatformDirs++
    Write-Note "平台目录 $PlatformName：$entries 条 SHA256SUMS 全部一致"
}

# ---------------------------------------------------------------------------
# 根目录源码归档 sidecar（.sha256 / .meta.json / SOURCE-OFFER）
# ---------------------------------------------------------------------------
function Test-RootSourceArchive {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$ArchivePath,
        [string]$ExpectedVersion
    )

    $archiveItem = Get-Item -LiteralPath $ArchivePath -Force
    if (($archiveItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        Add-Failure "根源码归档是符号链接/重解析点（拒绝越界）：$ArchivePath"
        return
    }
    $archiveName = $archiveItem.Name
    $nameMatch = [regex]::Match($archiveName, '^blushift-(?<version>[0-9A-Za-z][0-9A-Za-z._-]*)-source\.zip$')
    if (-not $nameMatch.Success) {
        Add-Failure "根源码归档命名不符合 blushift-<version>-source.zip：$archiveName"
        return
    }
    $version = $nameMatch.Groups['version'].Value
    if ($ExpectedVersion -and $version -ne $ExpectedVersion) {
        Add-Warning "根源码归档 $archiveName 版本 $version 与当前配置版本 $ExpectedVersion 不同（仍校验其 sidecar）"
    }
    $archiveDir = $archiveItem.DirectoryName
    $actualHash = Get-FileSha256Hex -Path $ArchivePath
    $sidecarName = "$archiveName.sha256"
    $metaName = "blushift-$version-source.meta.json"
    $offerName = "blushift-$version-SOURCE-OFFER.txt"

    $sidecarPath = Join-Path $archiveDir $sidecarName
    if (-not (Test-Path -LiteralPath $sidecarPath -PathType Leaf)) {
        Add-Failure "根源码归档 $archiveName 缺少 SHA256 sidecar：$sidecarName（拒绝漏验）"
    }
    else {
        $sidecarLines = @(Get-Content -LiteralPath $sidecarPath -Encoding UTF8 |
            Where-Object { ([string]$_).Trim().Length -gt 0 })
        if ($sidecarLines.Count -ne 1) {
            Add-Failure "根源码 sidecar $sidecarName 必须恰好一行校验记录（实际 $($sidecarLines.Count) 行）"
        }
        else {
            $sidecarMatch = [regex]::Match(([string]$sidecarLines[0]).Trim(),
                '^(?<hash>[0-9A-Fa-f]{64})(?:[ \t]+\*?(?<file>.+))?$')
            if (-not $sidecarMatch.Success) {
                Add-Failure "根源码 sidecar $sidecarName 格式非法"
            }
            else {
                $sidecarHash = $sidecarMatch.Groups['hash'].Value.ToLowerInvariant()
                $sidecarFile = $sidecarMatch.Groups['file'].Value
                if ($sidecarHash -ne $actualHash) {
                    Add-Failure "根源码 sidecar $sidecarName SHA256 不符：sidecar=$sidecarHash 实际=$actualHash"
                }
                if ($sidecarFile -and
                    -not $sidecarFile.Equals($archiveName, [System.StringComparison]::OrdinalIgnoreCase)) {
                    Add-Failure "根源码 sidecar $sidecarName 指向的文件名不符：$sidecarFile（期望 $archiveName）"
                }
            }
        }
    }

    $metaPath = Join-Path $archiveDir $metaName
    if (-not (Test-Path -LiteralPath $metaPath -PathType Leaf)) {
        Add-Failure "根源码归档 $archiveName 缺少元数据 sidecar：$metaName（拒绝漏验）"
    }
    else {
        try {
            $meta = Get-Content -LiteralPath $metaPath -Raw -Encoding UTF8 | ConvertFrom-Json
            $metaArchive = [string](Get-ManifestProperty -Object $meta -Name 'archive')
            $metaSha = [string](Get-ManifestProperty -Object $meta -Name 'sha256')
            $metaSize = Get-ManifestProperty -Object $meta -Name 'sizeBytes'
            $metaVersion = [string](Get-ManifestProperty -Object $meta -Name 'version')
            $metaTreeClean = Get-ManifestProperty -Object $meta -Name 'treeClean'
            $metaSidecar = [string](Get-ManifestProperty -Object $meta -Name 'sidecar')
            $metaOffer = [string](Get-ManifestProperty -Object $meta -Name 'offerFile')
            if ($metaArchive -ne $archiveName) {
                Add-Failure "根源码元数据 $metaName archive=$metaArchive 与归档 $archiveName 不一致"
            }
            if ($metaSha -ne $actualHash) {
                Add-Failure "根源码元数据 $metaName sha256=$metaSha 与实际 $actualHash 不一致"
            }
            if ($null -eq $metaSize -or [long]$metaSize -ne [long]$archiveItem.Length) {
                Add-Failure "根源码元数据 $metaName sizeBytes=$metaSize 与实际 $($archiveItem.Length) 不一致"
            }
            if ($metaVersion -and $metaVersion -ne $version) {
                Add-Failure "根源码元数据 $metaName version=$metaVersion 与文件名版本 $version 不一致"
            }
            if ($null -ne $metaTreeClean -and -not [bool]$metaTreeClean) {
                Add-Failure "根源码元数据 $metaName treeClean=false（源码归档来自脏工作区）"
            }
            if ($metaSidecar -and $metaSidecar -ne $sidecarName) {
                Add-Failure "根源码元数据 $metaName sidecar=$metaSidecar 与 $sidecarName 不一致（拒绝越界）"
            }
            if ($metaOffer -and $metaOffer -ne $offerName) {
                Add-Failure "根源码元数据 $metaName offerFile=$metaOffer 与 $offerName 不一致（拒绝越界）"
            }
        }
        catch {
            Add-Failure "根源码元数据 $metaName 解析失败：$($_.Exception.Message)"
        }
    }

    $offerPath = Join-Path $archiveDir $offerName
    if (-not (Test-Path -LiteralPath $offerPath -PathType Leaf)) {
        Add-Failure "根源码归档 $archiveName 缺少 written offer：$offerName（拒绝漏验）"
    }
    else {
        $offerText = Get-Content -LiteralPath $offerPath -Raw -Encoding UTF8
        if ($offerText.IndexOf($archiveName, [System.StringComparison]::OrdinalIgnoreCase) -lt 0) {
            Add-Failure "根源码 written offer $offerName 未引用归档 $archiveName"
        }
    }

    $script:checkedSourceArchives++
    Write-Host ("    OK  {0}  {1}  sha256={2}  version={3}" -f `
            $archiveName, (Format-Bytes ([long]$archiveItem.Length)), $actualHash, $version)
}

try {
    $out = Resolve-PackagingOutDir -OutDir $OutDir

    # ------------------------------------------------------------------
    # 指定安装包：只读列举内容
    # ------------------------------------------------------------------
    if ($Installer) {
        Assert-FileExists -Path $Installer -Description '安装包'
        $sz = $SevenZipPath
        if ($sz) { Assert-SevenZipFull -Path $sz }
        if (-not $sz) { $sz = Find-SevenZipFull }
        if (-not $sz) {
            Add-Failure '未找到完整版 7z.exe（7za/7zr 不含 NSIS 解析器），无法列举安装包内容；请安装完整版 7-Zip 或传 -SevenZipPath。'
        }
        else {
            Write-Section "安装包内容（只读，不安装）：$Installer"
            foreach ($entry in @(Get-InstallerFileList -InstallerPath $Installer -SevenZipPath $sz | Sort-Object)) {
                Write-Host "    $entry"
            }
        }
        if ($failures.Count -gt 0) { foreach ($f in $failures) { Write-Host "  FAIL  $f" -ForegroundColor Red }; exit 1 }
        exit 0
    }

    # ------------------------------------------------------------------
    # 全局前置：版本号一致性（Nit 12）
    # ------------------------------------------------------------------
    $configVersion = Assert-VersionConsistency
    $configProduct = Get-TauriConfigProductName
    $git = Get-GitInfo
    $sevenZipFull = $SevenZipPath
    if ($sevenZipFull) {
        Assert-SevenZipFull -Path $sevenZipFull
    }
    else {
        $sevenZipFull = Find-SevenZipFull
    }
    if (-not $sevenZipFull) {
        Add-Warning '未找到完整版 7z.exe：安装器内容只能做 installer.nsi 指令级降级校验（发布/CI 应使用 -Strict + 完整版 7-Zip）。'
    }
    else {
        Write-Note "7-Zip 完整版：$sevenZipFull"
    }

    # ------------------------------------------------------------------
    # 扫描 manifest / 平台子目录 / 根源码 sidecar
    # ------------------------------------------------------------------
    $manifests = @(Get-ChildItem -LiteralPath $out -Filter '*.manifest.json' -File -ErrorAction SilentlyContinue | Sort-Object Name)
    $knownPlatformNames = @('windows', 'linux', 'linux-headless')
    $platformDirs = @()
    foreach ($platformName in $knownPlatformNames) {
        $candidate = Join-Path $out $platformName
        if (Test-Path -LiteralPath $candidate -PathType Container) {
            $platformDirs += Get-Item -LiteralPath $candidate
        }
    }
    foreach ($dir in @(Get-ChildItem -LiteralPath $out -Directory -Force -ErrorAction SilentlyContinue | Sort-Object Name)) {
        if ($knownPlatformNames -contains $dir.Name) { continue }
        if (Test-Path -LiteralPath (Join-Path $dir.FullName 'SHA256SUMS.txt') -PathType Leaf) {
            $platformDirs += $dir
        }
    }
    $platformDirs = @($platformDirs | Sort-Object Name)
    $rootSourceArchives = @(Get-ChildItem -LiteralPath $out -Filter '*-source.zip' -File -ErrorAction SilentlyContinue | Sort-Object Name)
    $sourceEvidenceFiles = @(
        Get-ChildItem -LiteralPath $out -Filter '*-source.zip.sha256' -File -ErrorAction SilentlyContinue
        Get-ChildItem -LiteralPath $out -Filter '*-source.meta.json' -File -ErrorAction SilentlyContinue
        Get-ChildItem -LiteralPath $out -Filter '*-SOURCE-OFFER.txt' -File -ErrorAction SilentlyContinue
    )
    if ($manifests.Count -eq 0 -and $platformDirs.Count -eq 0 -and
        $rootSourceArchives.Count -eq 0 -and $sourceEvidenceFiles.Count -eq 0) {
        Write-Warn "在 $out 未找到 *.manifest.json、平台目录 SHA256SUMS.txt 或根源码归档 sidecar —— 先运行 npm run package:thin / package:offline，或准备平台发布目录。"
        exit 2
    }

    Write-Section "校验产物：$out（$($manifests.Count) 个 manifest；$($platformDirs.Count) 个平台子目录；$($rootSourceArchives.Count) 个根源码归档；期望版本 $configVersion）"
    if ($manifests.Count -eq 0) {
        Write-Note '未发现 *.manifest.json：按平台 SHA256SUMS.txt / 根源码 sidecar 校验（老平铺 manifest 逻辑不适用）。'
    }

    $commitBases = New-Object System.Collections.Generic.List[string]
    $referencedFiles = New-Object System.Collections.Generic.HashSet[string]
    $sourceArchiveRefs = New-Object System.Collections.Generic.List[string]
    $sourceArchiveFiles = New-Object System.Collections.Generic.List[string]

    # 平台子目录：已存在的目录必须逐条校验 SHA256SUMS.txt（拒绝漏验/越界）。
    foreach ($platformDir in $platformDirs) {
        Write-Host ''
        Write-Host "  [$($platformDir.Name)/SHA256SUMS.txt]" -ForegroundColor Cyan
        Test-PlatformSha256Sums -PlatformDir $platformDir.FullName -PlatformName $platformDir.Name
    }

    # 根源码归档 sidecar：即使没有 manifest 也要独立校验。
    if ($rootSourceArchives.Count -gt 0) {
        Write-Section '根源码归档 sidecars'
        foreach ($archive in $rootSourceArchives) {
            Test-RootSourceArchive -ArchivePath $archive.FullName -ExpectedVersion $configVersion
        }
    }
    foreach ($sidecar in @(Get-ChildItem -LiteralPath $out -Filter '*-source.zip.sha256' -File -ErrorAction SilentlyContinue)) {
        $zipName = $sidecar.Name.Substring(0, $sidecar.Name.Length - 7)
        if (-not (Test-Path -LiteralPath (Join-Path $out $zipName) -PathType Leaf)) {
            Add-Failure "孤立源码 sidecar（对应归档缺失）：$($sidecar.Name)"
        }
    }
    foreach ($metaFile in @(Get-ChildItem -LiteralPath $out -Filter '*-source.meta.json' -File -ErrorAction SilentlyContinue)) {
        $zipName = [regex]::Replace($metaFile.Name, '-source\.meta\.json$', '-source.zip')
        if (-not (Test-Path -LiteralPath (Join-Path $out $zipName) -PathType Leaf)) {
            Add-Failure "孤立源码元数据 sidecar（对应归档缺失）：$($metaFile.Name)"
        }
    }
    foreach ($offerFile in @(Get-ChildItem -LiteralPath $out -Filter '*-SOURCE-OFFER.txt' -File -ErrorAction SilentlyContinue)) {
        $zipName = [regex]::Replace($offerFile.Name, '(?i)-SOURCE-OFFER\.txt$', '-source.zip')
        if (-not (Test-Path -LiteralPath (Join-Path $out $zipName) -PathType Leaf)) {
            Add-Failure "孤立源码 written offer（对应归档缺失）：$($offerFile.Name)"
        }
    }

    foreach ($manifestFile in $manifests) {
        Write-Host ''
        Write-Host "  [$($manifestFile.Name)]" -ForegroundColor Cyan
        $checkedManifests++
        try {
            $manifest = Get-Content -LiteralPath $manifestFile.FullName -Raw -Encoding UTF8 | ConvertFrom-Json
        }
        catch {
            Add-Failure "manifest 解析失败：$($manifestFile.Name)（$($_.Exception.Message)）"
            continue
        }

        # --- 字段完整性（安全访问，坏 manifest 汇总失败而非中断）---
        $requiredFields = @('schema', 'product', 'version', 'variant', 'stamp', 'startedAtUtc', 'builtAtUtc', 'commit', 'buildCommand', 'artifacts', 'installerContents', 'sourceArchive')
        $schema = Get-ManifestProperty -Object $manifest -Name 'schema'
        if ($null -ne $schema -and [int]$schema -lt 3) {
            Add-Failure "$($manifestFile.Name) schema=$schema（产物应为 schema=3，含 GPL sourceArchive）；请用当前脚本重新打包。"
        }
        foreach ($required in $requiredFields) {
            if ($null -eq (Get-ManifestProperty -Object $manifest -Name $required)) {
                Add-Failure "$($manifestFile.Name) 缺字段：$required"
            }
        }
        $variant = [string](Get-ManifestProperty -Object $manifest -Name 'variant')
        if ($variant -notin @('thin', 'offline')) {
            Add-Failure "$($manifestFile.Name) variant 非法：'$variant'（应为 thin/offline）"
        }
        $manifestVersion = [string](Get-ManifestProperty -Object $manifest -Name 'version')
        if ($manifestVersion -and $manifestVersion -ne $configVersion) {
            Add-Failure "$($manifestFile.Name) version=$manifestVersion 与配置版本 $configVersion 不一致"
        }
        $manifestProduct = [string](Get-ManifestProperty -Object $manifest -Name 'product')
        if ($manifestProduct -and $manifestProduct -ne $configProduct) {
            Add-Failure "$($manifestFile.Name) product=$manifestProduct 与配置 productName $configProduct 不一致"
        }

        # --- 时间戳/stamp 一致性 ---
        $stamp = [string](Get-ManifestProperty -Object $manifest -Name 'stamp')
        if ($stamp -and $stamp -notmatch '^\d{8}-\d{6}Z$') {
            Add-Failure "$($manifestFile.Name) stamp 格式非法：'$stamp'（应为 yyyyMMdd-HHmmssZ）"
        }
        $builtAt = ConvertTo-ManifestUtc -Text ([string](Get-ManifestProperty -Object $manifest -Name 'builtAtUtc'))
        $startedAt = ConvertTo-ManifestUtc -Text ([string](Get-ManifestProperty -Object $manifest -Name 'startedAtUtc'))
        if (-not $builtAt) {
            Add-Failure "$($manifestFile.Name) builtAtUtc 无法解析：'$(Get-ManifestProperty -Object $manifest -Name 'builtAtUtc')'"
        }
        if (-not $startedAt) {
            Add-Failure "$($manifestFile.Name) startedAtUtc 无法解析"
        }
        if ($builtAt -and $startedAt -and ($builtAt -lt $startedAt)) {
            Add-Failure "$($manifestFile.Name) builtAtUtc 早于 startedAtUtc"
        }

        # --- commit ---
        $commit = [string](Get-ManifestProperty -Object $manifest -Name 'commit')
        if ($commit -and $commit -ne 'nogit') {
            $commitBase = $commit -replace '-dirty$', ''
            if (-not $commitBases.Contains($commitBase)) { $commitBases.Add($commitBase) | Out-Null }
            if ($git.available -and $git.short -and ($commitBase -ne $git.short)) {
                Add-Warning "$($manifestFile.Name) 记录 commit=$commit 与当前 HEAD=$($git.short) 不同（构建后被提交/改动属正常，发布校验请在构建 commit 上执行）"
            }
        }

        # --- 产物哈希/大小/命名/签名 ---
        $artifactList = @(Get-ManifestProperty -Object $manifest -Name 'artifacts' -Default @())
        if ($artifactList.Count -eq 0) {
            Add-Failure "$($manifestFile.Name) artifacts 为空"
        }
        $artifactNames = @()
        foreach ($artifact in $artifactList) {
            $checkedArtifacts++
            $fileName = [string](Get-ManifestProperty -Object $artifact -Name 'file')
            $sizeBytes = Get-ManifestProperty -Object $artifact -Name 'sizeBytes'
            $sha256 = [string](Get-ManifestProperty -Object $artifact -Name 'sha256')
            if (-not $fileName) { Add-Failure "$($manifestFile.Name) artifacts 存在缺少 file 的条目"; continue }
            $artifactNames += $fileName
            $referencedFiles.Add($fileName) | Out-Null
            if ($null -eq $sizeBytes) { Add-Failure "$($manifestFile.Name) 产物 $fileName 缺 sizeBytes" }
            if (-not $sha256) { Add-Failure "$($manifestFile.Name) 产物 $fileName 缺 sha256" }
            if ($sha256 -and $sha256 -notmatch '^[0-9a-f]{64}$') { Add-Failure "$($manifestFile.Name) 产物 $fileName sha256 格式非法" }
            if ($manifestVersion -and $stamp) {
                if ($fileName.IndexOf("_${manifestVersion}_", [System.StringComparison]::Ordinal) -lt 0 -or
                    $fileName.IndexOf("_${stamp}", [System.StringComparison]::Ordinal) -lt 0) {
                    Add-Failure "$($manifestFile.Name) 产物命名与 manifest version/stamp 不一致：$fileName"
                }
            }
            $path = Join-Path $out $fileName
            if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
                Add-Failure "缺失产物：$fileName"
                continue
            }
            $item = Get-Item -LiteralPath $path
            if ($null -ne $sizeBytes -and [long]$sizeBytes -ne [long]$item.Length) {
                Add-Failure "$fileName 大小不符：manifest=$sizeBytes 实际=$($item.Length)"
            }
            if ($sha256) {
                $actualHash = Get-FileSha256Hex -Path $path
                if ($actualHash -ne $sha256.ToLowerInvariant()) {
                    Add-Failure "$fileName SHA256 不符：manifest=$sha256 实际=$actualHash"
                }
                else {
                    Write-Host ("    OK  {0}  {1}  sha256={2}" -f $fileName, (Format-Bytes ([long]$item.Length)), $actualHash)
                }
            }
            if ($builtAt) {
                $deltaMinutes = [math]::Abs(($item.LastWriteTimeUtc - $builtAt).TotalMinutes)
                if ($deltaMinutes -gt 15) {
                    Add-Warning "$fileName 文件时间与 builtAtUtc 相差 $([math]::Round($deltaMinutes,1)) 分钟（> 15 分钟，疑似混入旧产物）"
                }
            }

            # 签名：实测与 manifest 声明一致性
            $sig = Get-CodeSignatureInfo -Path $path
            $manifestSigned = Get-ManifestProperty -Object $manifest -Name 'signed'
            if ($manifestSigned -ne $null) {
                if ([bool]$manifestSigned -and $sig.status -ne 'Valid') {
                    Add-Failure "manifest 声明已签名，但 $fileName 实测签名状态为 $($sig.status)（$($sig.statusMessage)）"
                }
                elseif (-not [bool]$manifestSigned -and $sig.status -eq 'Valid') {
                    Add-Warning "manifest 声明未签名，但 $fileName 实测签名状态为 Valid（manifest 可能未更新）"
                }
            }
            if (@('HashMismatch', 'NotTrusted', 'UnknownError', 'Error', 'NotSupported') -contains $sig.status) {
                Add-Failure "$fileName 签名状态异常：$($sig.status)（$($sig.statusMessage)）"
            }
        }

        # --- R101：GPL 对应源码归档（sourceArchive）---
        $sourceArchiveManifest = Get-ManifestProperty -Object $manifest -Name 'sourceArchive'
        $sourceArchiveFile = ''
        $sourceArchiveSha = ''
        $sourceArchiveCommit = ''
        $sourceArchivePayloadPath = ''
        $sourceArchiveTreeClean = $null
        if ($null -eq $sourceArchiveManifest) {
            Add-Failure "$($manifestFile.Name) 缺 sourceArchive（R101：GPL-3.0-or-later 要求 manifest 记录构建 commit 的完整对应源码归档）"
        }
        else {
            $sourceArchiveFile = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'file')
            $sourceArchiveFormat = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'format')
            $sourceArchiveVersion = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'version')
            $sourceArchiveCommit = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'commit')
            $sourceArchiveShortCommit = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'shortCommit')
            $sourceArchiveTreeClean = Get-ManifestProperty -Object $sourceArchiveManifest -Name 'treeClean'
            $sourceArchiveSize = Get-ManifestProperty -Object $sourceArchiveManifest -Name 'sizeBytes'
            $sourceArchiveSha = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'sha256')
            $sourceArchiveSidecar = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'sidecar')
            $sourceArchiveOffer = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'offerFile')
            $sourceArchiveMeta = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'metaFile')
            $sourceArchiveEmbedded = Get-ManifestProperty -Object $sourceArchiveManifest -Name 'embedded'
            $sourceArchivePayloadPath = ([string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'payloadPath')) -replace '\\', '/'
            $sourceArchiveLicense = [string](Get-ManifestProperty -Object $sourceArchiveManifest -Name 'license')
            $expectedSourceArchiveName = if ($manifestVersion) { "blushift-$manifestVersion-source.zip" } else { '' }
            if (-not $sourceArchiveFile) {
                Add-Failure "$($manifestFile.Name) sourceArchive 缺 file"
            }
            else {
                if ($expectedSourceArchiveName -and ($sourceArchiveFile -ne $expectedSourceArchiveName)) {
                    Add-Failure "$($manifestFile.Name) sourceArchive.file=$sourceArchiveFile（期望 GPL 命名 $expectedSourceArchiveName）"
                }
                $referencedFiles.Add($sourceArchiveFile) | Out-Null
                $sourceArchiveFullPath = Join-Path $out $sourceArchiveFile
                if (-not (Test-Path -LiteralPath $sourceArchiveFullPath -PathType Leaf)) {
                    Add-Failure "缺失源码归档：$sourceArchiveFile（GPL 对应源码必须与安装包同目录/同源提供）"
                    $sourceArchiveFullPath = $null
                }
                else {
                    $sourceArchiveItem = Get-Item -LiteralPath $sourceArchiveFullPath
                    if ($null -ne $sourceArchiveSize -and [long]$sourceArchiveSize -ne [long]$sourceArchiveItem.Length) {
                        Add-Failure "$sourceArchiveFile 大小不符：manifest=$sourceArchiveSize 实际=$($sourceArchiveItem.Length)"
                    }
                    if (-not $sourceArchiveSha -or $sourceArchiveSha -notmatch '^[0-9a-f]{64}$') {
                        Add-Failure "$($manifestFile.Name) sourceArchive.sha256 缺失或格式非法"
                    }
                    else {
                        $actualSourceArchiveHash = Get-FileSha256Hex -Path $sourceArchiveFullPath
                        if ($actualSourceArchiveHash -ne $sourceArchiveSha.ToLowerInvariant()) {
                            Add-Failure "$sourceArchiveFile SHA256 不符：manifest=$sourceArchiveSha 实际=$actualSourceArchiveHash"
                        }
                    }
                    if ($sourceArchiveFormat -and ($sourceArchiveFormat -ne 'zip')) {
                        Add-Failure "$($manifestFile.Name) sourceArchive.format=$sourceArchiveFormat（当前实现为 zip）"
                    }
                    if ($sourceArchiveLicense -and ($sourceArchiveLicense -notlike 'GPL-3.0-or-later*')) {
                        Add-Failure "$($manifestFile.Name) sourceArchive.license=$sourceArchiveLicense（期望 GPL-3.0-or-later）"
                    }
                    if ($sourceArchiveVersion -and $manifestVersion -and ($sourceArchiveVersion -ne $manifestVersion)) {
                        Add-Failure "$sourceArchiveFile version=$sourceArchiveVersion 与 manifest version=$manifestVersion 不一致"
                    }
                    if ($null -ne $sourceArchiveTreeClean -and -not [bool]$sourceArchiveTreeClean) {
                        Add-Failure "$($manifestFile.Name) sourceArchive.treeClean=false（源码归档来自脏工作区，不满足 GPL 对应源码要求；请提交后重新打包）"
                    }
                    $commitBaseForSource = ''
                    if ($commit -and $commit -ne 'nogit') { $commitBaseForSource = $commit -replace '-dirty$', '' }
                    if ($commitBaseForSource -and $sourceArchiveCommit -and -not $sourceArchiveCommit.StartsWith($commitBaseForSource, [System.StringComparison]::Ordinal)) {
                        Add-Failure "$sourceArchiveFile commit=$sourceArchiveCommit 与 manifest commit=$commit 不一致"
                    }
                    try {
                        $sourceValidation = Test-AppSourceArchive -Path $sourceArchiveFullPath -ExpectedVersion $manifestVersion `
                            -ExpectedCommitBase $commitBaseForSource -RequireClean
                        if ($sourceArchiveShortCommit -and ($sourceValidation.ShortCommit -ne $sourceArchiveShortCommit)) {
                            Add-Failure "$sourceArchiveFile shortCommit 不符：manifest=$sourceArchiveShortCommit 归档=$($sourceValidation.ShortCommit)"
                        }
                        if ($sourceArchiveVersion -and ($sourceValidation.Version -ne $sourceArchiveVersion)) {
                            Add-Failure "$sourceArchiveFile 内部 SOURCE-INFO version=$($sourceValidation.Version) 与 manifest=$sourceArchiveVersion 不一致"
                        }
                        Write-Host ("    OK  {0}  {1}  sha256={2}  commit={3}  entries={4}" -f `
                                $sourceArchiveFile, (Format-Bytes ([long]$sourceArchiveItem.Length)), $sourceArchiveSha, $sourceValidation.ShortCommit, $sourceValidation.EntryCount)
                        $sourceArchiveRefs.Add("$sourceArchiveFile|$sourceArchiveSha|$($sourceValidation.Commit)") | Out-Null
                        $sourceArchiveFiles.Add($sourceArchiveFile) | Out-Null
                    }
                    catch {
                        Add-Failure "源码归档内容校验失败（$($manifestFile.Name)）：$($_.Exception.Message)"
                    }
                    $metaRelative = if ($sourceArchiveMeta) { $sourceArchiveMeta } else { "blushift-$manifestVersion-source.meta.json" }
                    $metaPath = Join-Path $out $metaRelative
                    if (Test-Path -LiteralPath $metaPath -PathType Leaf) {
                        $referencedFiles.Add($metaRelative) | Out-Null
                        try {
                            $sourceMetaDoc = Get-Content -LiteralPath $metaPath -Raw -Encoding UTF8 | ConvertFrom-Json
                            $metaSha = [string](Get-ManifestProperty -Object $sourceMetaDoc -Name 'sha256')
                            $metaArchive = [string](Get-ManifestProperty -Object $sourceMetaDoc -Name 'archive')
                            if ($sourceArchiveSha -and ($metaSha -ne $sourceArchiveSha.ToLowerInvariant())) {
                                Add-Failure "$metaRelative sha256=$metaSha 与 sourceArchive.sha256=$sourceArchiveSha 不一致"
                            }
                            if ($metaArchive -and ($metaArchive -ne $sourceArchiveFile)) {
                                Add-Failure "$metaRelative archive=$metaArchive 与 sourceArchive.file=$sourceArchiveFile 不一致"
                            }
                        }
                        catch {
                            Add-Failure "$metaRelative 解析失败：$($_.Exception.Message)"
                        }
                    }
                    else {
                        Add-Failure "缺失源码归档元数据证据：$metaRelative（archive-app-source 生成）"
                    }
                }
            }
            if ($sourceArchiveSidecar) {
                $referencedFiles.Add($sourceArchiveSidecar) | Out-Null
                $sidecarPath = Join-Path $out $sourceArchiveSidecar
                if (-not (Test-Path -LiteralPath $sidecarPath -PathType Leaf)) {
                    Add-Failure "缺失源码归档 SHA256 sidecar：$sourceArchiveSidecar"
                }
                else {
                    $sidecarText = (Get-Content -LiteralPath $sidecarPath -Raw -Encoding UTF8).Trim()
                    if ($sourceArchiveSha -and ($sidecarText.IndexOf($sourceArchiveSha.ToLowerInvariant(), [System.StringComparison]::Ordinal) -lt 0)) {
                        Add-Failure "$sourceArchiveSidecar 内容与 manifest sourceArchive.sha256 不一致"
                    }
                }
            }
            else {
                Add-Failure "$($manifestFile.Name) sourceArchive 缺 sidecar（SHA256 证据）"
            }
            if ($sourceArchiveOffer) {
                $referencedFiles.Add($sourceArchiveOffer) | Out-Null
                if (-not (Test-Path -LiteralPath (Join-Path $out $sourceArchiveOffer) -PathType Leaf)) {
                    Add-Failure "缺失源码提供声明（written offer）：$sourceArchiveOffer"
                }
            }
            else {
                Add-Failure "$($manifestFile.Name) sourceArchive 缺 offerFile（GPLv3 §6 written offer）"
            }
            if ($null -eq $sourceArchiveEmbedded) {
                Add-Failure "$($manifestFile.Name) sourceArchive 缺 embedded 标志"
            }
        }

        # --- 安装器内容证据（每个 manifest 绑定自己的 installer.nsi）---
        $nsisFile = ''
        $nsisSha = ''
        $contents = Get-ManifestProperty -Object $manifest -Name 'installerContents'
        if ($null -eq $contents) {
            Add-Failure "$($manifestFile.Name) 缺 installerContents（无法证明安装包内内容）"
        }
        else {
            $nsisFile = [string](Get-ManifestProperty -Object $contents -Name 'nsisFile')
            $nsisSha = [string](Get-ManifestProperty -Object $contents -Name 'nsisSha256')
            if (-not $nsisFile) {
                Add-Failure "$($manifestFile.Name) installerContents 缺 nsisFile（R50 应随产物复制 installer.nsi 证据）"
            }
            else {
                $referencedFiles.Add($nsisFile) | Out-Null
                $nsisPath = Join-Path $out $nsisFile
                if (-not (Test-Path -LiteralPath $nsisPath -PathType Leaf)) {
                    Add-Failure "缺失 installer.nsi 证据文件：$nsisFile"
                }
                elseif ($nsisSha) {
                    $actualNsiSha = Get-FileSha256Hex -Path $nsisPath
                    if ($actualNsiSha -ne $nsisSha.ToLowerInvariant()) {
                        Add-Failure "installer.nsi 证据哈希不符：$nsisFile"
                    }
                }
                else {
                    Add-Failure "$($manifestFile.Name) installerContents 缺 nsisSha256"
                }
            }
            $nsisHelperCount = [string](Get-ManifestProperty -Object $contents -Name 'helperFileCount')
            if ($nsisHelperCount -ne '1') {
                Add-Failure "$($manifestFile.Name) installer.nsi 中 UAC helper File 指令数应为 1，实际为 '$nsisHelperCount'"
            }
        }

        # --- 变体相关校验 ---
        if ($variant -eq 'thin') {
            $skippedBuild = Get-ManifestProperty -Object $manifest -Name 'skippedBuild' -Default $false
            if ([bool]$skippedBuild) {
                Add-Warning "$($manifestFile.Name) 由 -SkipBuild 复用既有产物生成（发布前应完整重建）"
            }
            $payloadCount = [int](Get-ManifestProperty -Object $contents -Name 'payloadFileCount' -Default 0)
            if ($payloadCount -ne 0) {
                Add-Failure "thin 安装包内出现 $payloadCount 条 data\deps payload File 指令（变体错贴：很可能是 offline 安装包）"
            }
            foreach ($artifactName in $artifactNames) {
                $artifactPath = Join-Path $out $artifactName
                if (-not (Test-Path -LiteralPath $artifactPath -PathType Leaf)) { continue }
                $len = (Get-Item -LiteralPath $artifactPath).Length
                if ($artifactName -like '*-setup.exe' -and ($len -gt 30MB -or $len -lt 1MB)) {
                    Add-Failure "thin 安装包体积异常：$artifactName = $(Format-Bytes $len)（预期 1–30 MiB）"
                }
                elseif ($artifactName -like '*_x64.exe') {
                    try { Assert-ThinAppBinary -Path $artifactPath }
                    catch { Add-Failure "$artifactName 校验失败：$($_.Exception.Message)" }
                }
            }
            # R101：thin 安装器必须内嵌 GPL 许可/源码声明（data/source），且不得内嵌源码归档。
            $thinInstaller = @($artifactNames | Where-Object { $_ -like '*-setup.exe' } | Select-Object -First 1)
            if ($thinInstaller.Count -eq 0) {
                Add-Failure "$($manifestFile.Name) thin 产物缺少 *-setup.exe"
            }
            elseif ($nsisFile -and (Test-Path -LiteralPath (Join-Path $out $nsisFile) -PathType Leaf)) {
                try {
                    $thinContents = Test-InstallerPayloadContent -InstallerPath (Join-Path $out $thinInstaller[0]) `
                        -NsisScriptPath (Join-Path $out $nsisFile) `
                        -PayloadFiles @() `
                        -RequiredTopLevelFiles @('blushift-drive-helper.exe', 'blushift-cli.exe') `
                        -ExtraExpectedTargets @('data/source/LICENSE', 'data/source/NOTICE', 'data/source/GPL-SOURCE-OFFER.txt') `
                        -PayloadPrefix 'data/deps' `
                        -SevenZipPath $sevenZipFull `
                        -HashMode 'none' `
                        -RequireFullVerification:($Strict.IsPresent)
                    if ([int]$thinContents.payloadFileCount -ne 0) {
                        Add-Failure "$($manifestFile.Name) thin 安装包含 data\deps payload（$($thinContents.payloadFileCount) 条 File 指令）"
                    }
                    $thinNsiTargetsRaw = Get-NsisFileTargets -NsisScriptPath (Join-Path $out $nsisFile)
                    $thinNsiTargets = @($thinNsiTargetsRaw | ForEach-Object { ConvertTo-NormalizedTargetPath -Target $_.Target })
                    $thinEmbeddedArchives = @($thinNsiTargets | Where-Object { $_ -like '*-source.zip' })
                    if ($thinEmbeddedArchives.Count -gt 0) {
                        Add-Failure "$($manifestFile.Name) thin 安装包内不应内嵌源码归档：$($thinEmbeddedArchives -join ', ')"
                    }
                }
                catch {
                    Add-Failure "thin 安装器 GPL 许可资源校验失败（$($manifestFile.Name)）：$($_.Exception.Message)"
                }
            }
        }
        elseif ($variant -eq 'offline') {
            $payload = Get-ManifestProperty -Object $manifest -Name 'payload'
            if ($null -eq $payload) {
                Add-Failure "$($manifestFile.Name) offline manifest 缺 payload 块"
            }
            else {
                $payloadMpv = [string](Get-ManifestProperty -Object $payload -Name 'mpv')
                $payloadJre = [string](Get-ManifestProperty -Object $payload -Name 'jre8')
                $jreDir = [string](Get-ManifestProperty -Object $payload -Name 'jreDir')
                # R67：CD 后端（cyanrip/flac）纳入离线包；老 manifest 无这些字段时跳过对应校验。
                $payloadCyanrip = [string](Get-ManifestProperty -Object $payload -Name 'cyanrip')
                $payloadCyanripDir = [string](Get-ManifestProperty -Object $payload -Name 'cyanripDir')
                $payloadFlac = [string](Get-ManifestProperty -Object $payload -Name 'flac')
                $payloadFlacDir = [string](Get-ManifestProperty -Object $payload -Name 'flacDir')
                if ($payloadCyanrip -and -not $payloadCyanripDir) { $payloadCyanripDir = "cyanrip/$payloadCyanrip" }
                if ($payloadFlac -and -not $payloadFlacDir) { $payloadFlacDir = "flac/$payloadFlac" }
                # R93：离线包必须内置官方 DriveOffsets.bin 快照（339,204 B = 4,916 条记录）。
                $payloadDriveOffsets = Get-ManifestProperty -Object $payload -Name 'driveOffsets'
                $payloadDriveOffsetsSha = $null
                $payloadDriveOffsetsRecords = $null
                if ($null -eq $payloadDriveOffsets) {
                    Add-Failure "$($manifestFile.Name) payload 缺 driveOffsets（R93：离线包必须内置官方 DriveOffsets.bin 快照）"
                }
                else {
                    # 兼容两种 manifest 形态：
                    #  a) payload.driveOffsets = { records, sha256, ... }（对象）
                    #  b) payload.driveOffsets = "official-<日期>" 字符串 + 同级
                    #     payload.driveOffsetsRecords / driveOffsetsSha256（package-offline.ps1 实际输出）
                    $isObjectShape = ($payloadDriveOffsets -is [System.Management.Automation.PSCustomObject]) -or ($payloadDriveOffsets -is [System.Collections.IDictionary])
                    if ($isObjectShape) {
                        $payloadDriveOffsetsRecords = Get-ManifestProperty -Object $payloadDriveOffsets -Name 'records'
                        $payloadDriveOffsetsSha = [string](Get-ManifestProperty -Object $payloadDriveOffsets -Name 'sha256')
                    }
                    else {
                        $payloadDriveOffsetsRecords = Get-ManifestProperty -Object $payload -Name 'driveOffsetsRecords'
                        $payloadDriveOffsetsSha = [string](Get-ManifestProperty -Object $payload -Name 'driveOffsetsSha256')
                    }
                    if ($null -eq $payloadDriveOffsetsRecords -or [int]$payloadDriveOffsetsRecords -ne 4916) {
                        Add-Failure "$($manifestFile.Name) payload.driveOffsetsRecords 非法（期望 4916，实际 $payloadDriveOffsetsRecords）"
                    }
                    if (-not $payloadDriveOffsetsSha -or $payloadDriveOffsetsSha -notmatch '^[0-9a-f]{64}$') {
                        Add-Failure "$($manifestFile.Name) payload.driveOffsets.sha256 非法（必须 64 位小写 hex，实际 '$payloadDriveOffsetsSha'）"
                    }
                }
                foreach ($pair in @(@('cyanrip', $payloadCyanripDir), @('flac', $payloadFlacDir))) {
                    $label = $pair[0]
                    $dir = $pair[1]
                    if (-not $dir) { continue }
                    if ($dir -notmatch "^$label/[0-9A-Za-z._-]+$") {
                        Add-Failure "$($manifestFile.Name) payload.${label}Dir 格式非法：'$dir'"
                    }
                }
                $totalFiles = Get-ManifestProperty -Object $payload -Name 'totalFiles'
                $totalBytes = Get-ManifestProperty -Object $payload -Name 'totalBytes'
                if (-not $payloadMpv) { Add-Failure "$($manifestFile.Name) payload 缺 mpv 版本" }
                if (-not $payloadJre) { Add-Failure "$($manifestFile.Name) payload 缺 jre8 版本标签" }
                if (-not $jreDir) {
                    Add-Failure "$($manifestFile.Name) payload 缺 jreDir（Minor 8：应直接记录安装内 JRE 目录，如 jre8/8u512，禁止用正则从展示名反推）"
                }
                elseif ($jreDir -notmatch '^jre8/[0-9A-Za-z._-]+$') {
                    Add-Failure "$($manifestFile.Name) payload.jreDir 格式非法：'$jreDir'"
                }
                if ($null -eq $totalFiles -or [long]$totalFiles -le 0) { Add-Failure "$($manifestFile.Name) payload.totalFiles 非法" }
                if ($null -eq $totalBytes -or [long]$totalBytes -le 0) { Add-Failure "$($manifestFile.Name) payload.totalBytes 非法" }

                # 自描述 payload 清单（dist-packages 内副本）：结构 + 计数 + 哈希逐项
                $payloadManifestName = [string](Get-ManifestProperty -Object $payload -Name 'payloadManifest')
                $noticesName = [string](Get-ManifestProperty -Object $payload -Name 'notices')
                $payloadFiles = @()
                if ($payloadManifestName) {
                    $referencedFiles.Add($payloadManifestName) | Out-Null
                    $payloadManifestPath = Join-Path $out $payloadManifestName
                    if (-not (Test-Path -LiteralPath $payloadManifestPath -PathType Leaf)) {
                        Add-Failure "缺失 payload 清单证据文件：$payloadManifestName"
                    }
                    else {
                        try {
                            $payloadDoc = Get-Content -LiteralPath $payloadManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
                            $docFiles = @(Get-ManifestProperty -Object $payloadDoc -Name 'files' -Default @())
                            $docTotalFiles = Get-ManifestProperty -Object $payloadDoc -Name 'totalFiles'
                            $docTotalBytes = Get-ManifestProperty -Object $payloadDoc -Name 'totalBytes'
                            $docVersion = [string](Get-ManifestProperty -Object $payloadDoc -Name 'version')
                            $payloadFiles = $docFiles
                            if ($docVersion -and $manifestVersion -and ($docVersion -ne $manifestVersion)) {
                                Add-Failure "$payloadManifestName version=$docVersion 与 manifest version=$manifestVersion 不一致"
                            }
                            if ($null -ne $totalFiles -and $null -ne $docTotalFiles -and [long]$totalFiles -ne [long]$docTotalFiles) {
                                Add-Failure "$payloadManifestName totalFiles=$docTotalFiles 与 manifest=$totalFiles 不一致"
                            }
                            if ($null -ne $totalBytes -and $null -ne $docTotalBytes -and [long]$totalBytes -ne [long]$docTotalBytes) {
                                Add-Failure "$payloadManifestName totalBytes=$docTotalBytes 与 manifest=$totalBytes 不一致"
                            }
                            if ($null -ne $docTotalFiles -and $docFiles.Count -ne [int]$docTotalFiles) {
                                Add-Failure "$payloadManifestName 文件数不符：声明 $docTotalFiles，实际 $($docFiles.Count)"
                            }
                            $sumBytes = [long]0
                            foreach ($file in $docFiles) {
                                $rel = [string](Get-ManifestProperty -Object $file -Name 'path')
                                $size = Get-ManifestProperty -Object $file -Name 'sizeBytes'
                                $hash = [string](Get-ManifestProperty -Object $file -Name 'sha256')
                                if (-not $rel) { Add-Failure "$payloadManifestName 存在缺少 path 的文件条目"; continue }
                                $normalizedRel = $rel -replace '\\', '/'
                                if ($normalizedRel.StartsWith('/') -or $normalizedRel -match '(^|/)\.\.(/|$)') {
                                    Add-Failure "$payloadManifestName 非法相对路径：$rel"
                                }
                                # R67：cyanrip/flac 已合规纳管进离线包（不再列入禁出项）。
                                foreach ($bad in @('libmmbd64.dll', 'libmmbd.dll', 'mpv-register', 'mpv-unregister', 'makemkvcon', 'makemkv', 'keydb.cfg', 'keydb')) {
                                    if ($normalizedRel.IndexOf($bad, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                                        Add-Failure "$payloadManifestName 含禁止分发文件：$rel"
                                    }
                                }
                                if ($null -eq $size) { Add-Failure "$payloadManifestName '$rel' 缺 sizeBytes" }
                                else { $sumBytes += [long]$size }
                                if (-not $hash -or $hash -notmatch '^[0-9a-f]{64}$') { Add-Failure "$payloadManifestName '$rel' sha256 非法" }
                                # R93：payload 内 DriveOffsets.bin 的 sha256 必须与 manifest 声明一致。
                                if ($normalizedRel -eq 'DriveOffsets.bin' -and $payloadDriveOffsetsSha -and ($hash -ne $payloadDriveOffsetsSha)) {
                                    Add-Failure "$payloadManifestName DriveOffsets.bin sha256=$hash 与 payload.driveOffsets.sha256=$payloadDriveOffsetsSha 不一致"
                                }
                            }
                            if ($null -ne $docTotalBytes -and $docTotalBytes -ne $sumBytes) {
                                Add-Failure "$payloadManifestName totalBytes=$docTotalBytes 与文件清单求和 $sumBytes 不一致"
                            }
                        }
                        catch {
                            Add-Failure "$payloadManifestName 解析失败：$($_.Exception.Message)"
                        }
                    }
                }
                else {
                    Add-Failure "$($manifestFile.Name) payload 缺 payloadManifest（dist-packages 内 payload.json 证据）"
                }
                # R101：payload.sourceArchive 与 manifest.sourceArchive 一致；payload 自描述清单需含源码归档条目。
                $payloadSourceArchiveDoc = Get-ManifestProperty -Object $payload -Name 'sourceArchive'
                if ($null -eq $payloadSourceArchiveDoc) {
                    Add-Failure "$($manifestFile.Name) payload 缺 sourceArchive（R101：offline 包必须随附 GPL 对应源码归档）"
                }
                else {
                    $paFile = [string](Get-ManifestProperty -Object $payloadSourceArchiveDoc -Name 'file')
                    $paPayloadPath = (([string](Get-ManifestProperty -Object $payloadSourceArchiveDoc -Name 'payloadPath')) -replace '\\', '/').TrimStart('/')
                    $paSha = [string](Get-ManifestProperty -Object $payloadSourceArchiveDoc -Name 'sha256')
                    $paCommit = [string](Get-ManifestProperty -Object $payloadSourceArchiveDoc -Name 'commit')
                    if ($sourceArchiveFile -and ($paFile -ne $sourceArchiveFile)) {
                        Add-Failure "$($manifestFile.Name) payload.sourceArchive.file=$paFile 与 manifest.sourceArchive.file=$sourceArchiveFile 不一致"
                    }
                    if ($sourceArchivePayloadPath -and ($paPayloadPath -ne $sourceArchivePayloadPath)) {
                        Add-Failure "$($manifestFile.Name) payload.sourceArchive.payloadPath=$paPayloadPath 与 manifest=$sourceArchivePayloadPath 不一致"
                    }
                    if ($sourceArchiveSha -and ($paSha -ne $sourceArchiveSha.ToLowerInvariant())) {
                        Add-Failure "$($manifestFile.Name) payload.sourceArchive.sha256=$paSha 与 manifest=$sourceArchiveSha 不一致"
                    }
                    if ($sourceArchiveCommit -and ($paCommit -ne $sourceArchiveCommit)) {
                        Add-Failure "$($manifestFile.Name) payload.sourceArchive.commit=$paCommit 与 manifest=$sourceArchiveCommit 不一致"
                    }
                    if (-not $paPayloadPath -or $paPayloadPath -notmatch '^source/[^/]+-source\.zip$') {
                        Add-Failure "$($manifestFile.Name) payload.sourceArchive.payloadPath 格式非法：'$paPayloadPath'"
                    }
                    if ($payloadFiles.Count -gt 0) {
                        $saPayloadEntry = @($payloadFiles | Where-Object {
                                (([string](Get-ManifestProperty -Object $_ -Name 'path')) -replace '\\', '/').TrimStart('/') -eq $paPayloadPath
                            } | Select-Object -First 1)
                        if ($saPayloadEntry.Count -eq 0) {
                            Add-Failure "$payloadManifestName 未登记源码归档条目：$paPayloadPath"
                        }
                        else {
                            $saPayloadEntrySha = [string](Get-ManifestProperty -Object $saPayloadEntry[0] -Name 'sha256')
                            if ($sourceArchiveSha -and ($saPayloadEntrySha -ne $sourceArchiveSha.ToLowerInvariant())) {
                                Add-Failure "$payloadManifestName 源码归档条目 sha256=$saPayloadEntrySha 与 manifest=$sourceArchiveSha 不一致"
                            }
                        }
                    }
                }

                if ($noticesName) {
                    $referencedFiles.Add($noticesName) | Out-Null
                    if (-not (Test-Path -LiteralPath (Join-Path $out $noticesName) -PathType Leaf)) {
                        Add-Failure "缺失第三方声明证据文件：$noticesName"
                    }
                }
                else {
                    Add-Failure "$($manifestFile.Name) payload 缺 notices 文件名"
                }

                # installerContents 计数必须与 payload 清单一致
                $payloadDeclared = Get-ManifestProperty -Object $contents -Name 'payloadDeclaredCount'
                $payloadInInstaller = Get-ManifestProperty -Object $contents -Name 'payloadFileCount'
                if ($null -eq $payloadDeclared -or ($null -ne $totalFiles -and [int]$payloadDeclared -ne [int]$totalFiles)) {
                    Add-Failure "$($manifestFile.Name) installerContents.payloadDeclaredCount=$payloadDeclared 与 payload.totalFiles=$totalFiles 不一致"
                }
                if ($null -ne $payloadInInstaller -and $null -ne $totalFiles -and [int]$payloadInInstaller -ne ([int]$totalFiles + 1)) {
                    Add-Failure ("$($manifestFile.Name) installerContents.payloadFileCount=$payloadInInstaller 应为 payload.totalFiles+1=" +
                        (([int]$totalFiles + 1)) + "（含 OFFLINE-PAYLOAD.json 自身）")
                }

                # 用 dist-packages 内的安装包 + 证据 nsi 独立重做内容校验
                $installerArtifact = @($artifactNames | Where-Object { $_ -like '*-setup.exe' } | Select-Object -First 1)
                if ($installerArtifact.Count -eq 0) {
                    Add-Failure "$($manifestFile.Name) offline 产物缺少 *-setup.exe"
                }
                elseif ($nsisFile -and (Test-Path -LiteralPath (Join-Path $out $nsisFile) -PathType Leaf)) {
                    $installerPath = Join-Path $out $installerArtifact[0]
                    $payloadHashMode = if ($FullPayloadHash) { 'all' } else { 'key' }
                    $requiredPayloadPaths = @(
                        "mpv/$payloadMpv/mpv.exe",
                        "$jreDir/bin/java.exe",
                        "$jreDir/bin/server/jvm.dll",
                        'OFFLINE-NOTICES.txt'
                        'DriveOffsets.bin'
                    )
                    # R101：GPL 对应源码归档 / .sha256 / written offer / Blushift 许可必须随 payload 进入安装器。
                    if ($sourceArchivePayloadPath) {
                        $requiredPayloadPaths += @(
                            $sourceArchivePayloadPath,
                            "$sourceArchivePayloadPath.sha256",
                            'source/GPL-SOURCE-OFFER.txt',
                            'licenses/Blushift-LICENSE.txt',
                            'licenses/Blushift-NOTICE.txt'
                        )
                    }
                    if ($payloadCyanripDir) { $requiredPayloadPaths += "$payloadCyanripDir/cyanrip.exe" }
                    if ($payloadFlacDir) {
                        $requiredPayloadPaths += @(
                            "$payloadFlacDir/flac.exe",
                            "$payloadFlacDir/metaflac.exe",
                            "$payloadFlacDir/libFLAC.dll"
                        )
                    }
                    # R67：GPL/LGPL/BSD 许可证全文必须随包（仅新格式 payload 要求；旧包无此字段时跳过）。
                    if ($payloadCyanripDir -or $payloadFlacDir) {
                        $requiredPayloadPaths += @(
                            'licenses/GPL-2.0.txt',
                            'licenses/GPL-3.0.txt',
                            'licenses/LGPL-2.1.txt',
                            'licenses/BSD-3-Clause.txt'
                        )
                    }
                    try {
                        $contentResult = Test-InstallerPayloadContent -InstallerPath $installerPath `
                            -NsisScriptPath (Join-Path $out $nsisFile) `
                            -PayloadFiles $payloadFiles `
                            -RequiredTopLevelFiles @('blushift-drive-helper.exe') `
                            -RequiredPayloadPaths $requiredPayloadPaths `
                            -ExtraExpectedTargets @('data/deps/OFFLINE-PAYLOAD.json') `
                            -PayloadPrefix 'data/deps' `
                            -SevenZipPath $sevenZipFull `
                            -HashMode $payloadHashMode `
                            -RequireFullVerification:($Strict.IsPresent)
                        $manifestVerified = Get-ManifestProperty -Object $contents -Name 'verified' -Default $false
                        if (-not [bool]$contentResult.verified) {
                            Add-Warning "$($manifestFile.Name) 安装包内容为降级校验（installer.nsi 指令级，verified=false）"
                        }
                        if (-not [bool]$manifestVerified -and [bool]$contentResult.verified) {
                            Add-Warning "$($manifestFile.Name) 打包时记录 verified=false，但本次已用 7-Zip 完整版验证通过（可重新打包刷新 manifest）"
                        }
                        if (-not [bool]$manifestVerified -and -not [bool]$contentResult.verified -and $Strict) {
                            Add-Failure "$($manifestFile.Name) 安装包内容未通过完整 7-Zip 解包校验（-Strict）"
                        }
                    }
                    catch {
                        Add-Failure "offline 安装包内容校验失败（$($manifestFile.Name)）：$($_.Exception.Message)"
                    }
                }
            }
        }
    }

    # ------------------------------------------------------------------
    # 跨 manifest 一致性（同一 commit / 变体齐全 / 无未登记产物）
    # ------------------------------------------------------------------
    if ($manifests.Count -gt 0) {
        Write-Section '跨 manifest 一致性'
        if ($commitBases.Count -gt 1) {
            $message = "dist-packages 内 manifest 来自不同 commit：$($commitBases -join ', ')（发布要求同 commit 连续构建 thin/offline）"
            if ($AllowMixedCommits) { Add-Warning $message } else { Add-Failure $message }
        }
        elseif ($commitBases.Count -eq 1) {
            Write-Note "commit：$($commitBases[0])"
        }

        # R101：所有 manifest 必须引用同一份源码归档（同一构建 commit / SHA256）。
        if ($sourceArchiveRefs.Count -gt 0) {
            $distinctSourceArchives = @($sourceArchiveRefs | Sort-Object -Unique)
            if ($distinctSourceArchives.Count -gt 1) {
                Add-Failure "dist-packages 内 manifest 引用了不同的源码归档：$($distinctSourceArchives -join '；')（thin/offline 必须同 commit、同 SHA256）"
            }
            else {
                $firstRef = $distinctSourceArchives[0] -split '\|'
                Write-Note "源码归档：$($firstRef[0])（commit $($firstRef[2])，SHA256 全部 manifest 一致）"
            }
        }

        $variants = @($manifests | ForEach-Object {
                try { [string]((Get-Content -LiteralPath $_.FullName -Raw -Encoding UTF8 | ConvertFrom-Json).variant) } catch { '' }
            } | Where-Object { $_ })
        foreach ($expectedVariant in @('thin', 'offline')) {
            if ($variants -notcontains $expectedVariant) {
                Add-Warning "dist-packages 内缺少 $expectedVariant 产物（当前变体：$($variants -join ', ')）"
            }
        }

        $unreferenced = @(Get-ChildItem -LiteralPath $out -File -Filter '*.exe' -ErrorAction SilentlyContinue |
            Where-Object { -not $referencedFiles.Contains($_.Name) })
        if ($unreferenced.Count -gt 0) {
            Add-Warning "dist-packages 内存在未被任何 manifest 登记的 .exe：$(($unreferenced | Select-Object -ExpandProperty Name) -join ', ')"
        }
        $unreferencedSourceArchives = @(Get-ChildItem -LiteralPath $out -File -Filter '*-source.zip' -ErrorAction SilentlyContinue |
            Where-Object { -not $referencedFiles.Contains($_.Name) })
        if ($unreferencedSourceArchives.Count -gt 0) {
            Add-Warning "dist-packages 内存在未被任何 manifest 登记的源码归档：$(($unreferencedSourceArchives | Select-Object -ExpandProperty Name) -join ', ')"
        }
    }

    # ------------------------------------------------------------------
    # 结果
    # ------------------------------------------------------------------
    Write-Section '结果'
    foreach ($warning in $warnings) {
        Write-Host "  WARN  $warning" -ForegroundColor Yellow
    }
    if ($failures.Count -gt 0) {
        foreach ($failure in $failures) {
            Write-Host "  FAIL  $failure" -ForegroundColor Red
        }
        Write-Host ''
        Write-Host ("校验失败：{0} 项失败 / {1} 项告警（{2} 个 manifest，{3} 个产物，{4} 个平台目录/{5} 个清单条目，{6} 个根源码归档）" -f `
                $failures.Count, $warnings.Count, $checkedManifests, $checkedArtifacts,
                $checkedPlatformDirs, $checkedPlatformFiles, $checkedSourceArchives) -ForegroundColor Red
        $exitCode = 1
    }
    elseif ($Strict -and $warnings.Count -gt 0) {
        Write-Host ''
        Write-Host "严格校验失败：$($warnings.Count) 项告警（-Strict 要求零告警，含安装器内容必须 7-Zip 完整版解包验证）" -ForegroundColor Red
        $exitCode = 1
    }
    else {
        $checkedScope = if ($checkedManifests -gt 0) {
            'manifest + 大小 + SHA256 + GPL 源码归档/许可 + 安装包内容 + 版本/commit 一致性'
        }
        else {
            '平台 SHA256SUMS + 根源码 sidecar'
        }
        Write-Host ("全部通过：{0} 个 manifest / {1} 个产物 / {2} 个平台目录（{3} 个 SHA256SUMS 条目）/ {4} 个根源码归档（{5}）" -f `
                $checkedManifests, $checkedArtifacts, $checkedPlatformDirs, $checkedPlatformFiles, $checkedSourceArchives, $checkedScope) -ForegroundColor Green
    }
}
catch {
    Write-Host ''
    Write-Host "产物校验异常：$($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
exit $exitCode
