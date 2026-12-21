#Requires -Version 5.1
<#
.SYNOPSIS
    Blushift GPL 对应源码归档：从构建 commit 生成 blushift-<version>-source.zip。

.DESCRIPTION
    按 GPL-3.0-or-later §6（对应源码）要求，把 **构建 commit** 的完整应用源码导出为
    可发布的源码归档，并生成 SHA256 / 源码提供声明 / 第三方源码清单：

      <OutDir>\blushift-<version>-source.zip               # git archive 导出（含自描述文件）
      <OutDir>\blushift-<version>-source.zip.sha256        # SHA256 sidecar
      <OutDir>\blushift-<version>-source.meta.json         # 归档元数据（commit/版本/大小/SHA256/条目数）
      <OutDir>\blushift-<version>-SOURCE-OFFER.txt         # GPL 源码提供声明（written offer）

    归档内容：
      - 从指定提交导出 app/、crates/、linux-headless/、scripts/、tools/、docs/、
        Docker 与 Compose 配置、.github/、锁文件、三种语言的 README、LICENSE、NOTICE 及 Git 属性和忽略规则。
      - 仅收录被 Git 跟踪的文件，排除本机研究资料和缓存。
      - 归档根附加 SOURCE-INFO.json（版本/commit/导出方式）、SOURCE-OFFER.txt、
        THIRD-PARTY-SOURCES.md（第三方组件上游源码清单，含 cyanrip/libcdio 材料）。
    -VerifyOnly 只校验已有归档，不生成。

    默认要求工作区干净（无未提交跟踪改动）：GPL 对应源码必须与构建 commit 严格一致。
    本地演练可传 -AllowDirtySource（归档标记 treeClean=false，发布校验会拒绝）。

.PARAMETER OutDir
    输出目录（默认 <repo>\dist-packages）。

.PARAMETER Version
    版本号（默认读 app/src-tauri/tauri.conf.json；必须与其一致）。

.PARAMETER Commit
    源码导出 commit（默认 HEAD）。

.EXAMPLE
    powershell -File tools/packaging/archive-app-source.ps1
    powershell -File tools/packaging/archive-app-source.ps1 -Commit HEAD -OutDir dist-packages
    powershell -File tools/packaging/archive-app-source.ps1 -VerifyOnly -ArchivePath dist-packages\blushift-0.2.0-source.zip
    powershell -File tools/packaging/archive-app-source.ps1 -AllowDirtySource   # 仅本地演练
#>
[CmdletBinding()]
param(
    [string]$OutDir,
    [string]$Version,
    [string]$Commit = 'HEAD',
    # 允许工作区存在未提交跟踪改动（仅本地演练；归档 treeClean=false，发布校验拒绝）。
    [switch]$AllowDirtySource,
    # 只校验已有归档（需 -ArchivePath）。
    [switch]$VerifyOnly,
    [string]$ArchivePath
)

. "$PSScriptRoot\common.ps1"

$exitCode = 0
try {
    if ($VerifyOnly) {
        if (-not $ArchivePath) { throw '-VerifyOnly 需要 -ArchivePath 指定源码归档' }
        Assert-FileExists -Path $ArchivePath -Description 'GPL 对应源码归档'
        $validation = Test-AppSourceArchive -Path $ArchivePath -ExpectedVersion $Version -RequireClean:(-not $AllowDirtySource)
        Write-Section '源码归档校验通过（GPL 对应源码）'
        Write-Host "    归档    : $($validation.Path)"
        Write-Host "    版本    : $($validation.Version)"
        Write-Host "    commit  : $($validation.Commit)（$($validation.ShortCommit)）"
        Write-Host "    treeClean: $($validation.TreeClean)"
        Write-Host "    条目数  : $($validation.EntryCount)"
        Write-Host "    SHA256  : $(Get-FileSha256Hex -Path $validation.Path)"
    }
    else {
        Write-Section 'Blushift GPL 对应源码归档'
        Write-Note "仓库根：$script:RepoRoot"
        Write-Note "输出目录：$(if ($OutDir) { $OutDir } else { $script:DefaultOutDir })"
        $archive = New-AppSourceArchive -OutDir $OutDir -Version $Version -Commit $Commit -AllowDirtySource:$AllowDirtySource
        Write-Host ''
        Write-Host "    源码归档 : $($archive.Path)"
        Write-Host "    版本     : $($archive.Version)"
        Write-Host "    commit   : $($archive.Commit)（$($archive.ShortCommit)，treeClean=$($archive.TreeClean)）"
        Write-Host "    大小     : $(Format-Bytes $archive.SizeBytes)（$($archive.SizeBytes) B，$($archive.EntryCount) 个条目）"
        Write-Host "    SHA256   : $($archive.Sha256)"
        Write-Host "    sidecar  : $(Join-Path (Split-Path -Parent $archive.Path) $archive.SidecarFileName)"
        Write-Host "    源码声明 : $(Join-Path (Split-Path -Parent $archive.Path) $archive.OfferFileName)"
        Write-Host ''
        if (-not $archive.TreeClean) {
            Write-Warn '当前归档来自脏工作区（treeClean=false）：仅供本地演练，不可用于对外发布。'
        }
    }
}
catch {
    Write-Host ''
    Write-Host "源码归档失败：$($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
exit $exitCode
