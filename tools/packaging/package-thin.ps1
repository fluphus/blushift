#Requires -Version 5.1
<#
.SYNOPSIS
    Blushift “thin” 发布包：构建 NSIS per-user 安装包 + 独立 exe，产出到 dist-packages\ 并写 manifest。

.DESCRIPTION
    thin 包只含 Blushift 本体（不含 mpv / JRE / MakeMKV 等第三方组件）。
    依赖由应用内「依赖向导」在线下载或导入离线 zip（见 docs/PACKAGING.md、docs/DEPENDENCIES.md）。

    GPL 合规（R101，GPL-3.0-or-later）：
      - 先由 tools/packaging/archive-app-source.ps1 的能力生成构建 commit 的完整对应源码
        `blushift-<version>-source.zip` + `.sha256` + `SOURCE-OFFER.txt`（与安装包同目录发布）；
      - thin 安装包内嵌 GPL 许可/源码声明资源（安装到 <install>\data\source\：
        LICENSE、NOTICE、GPL-SOURCE-OFFER.txt），源码归档不在安装包内（避免体积），
        通过同一发布渠道随附提供（written offer）。

    默认执行完整的 `npm run tauri build`（beforeBuildCommand = 构建 helper + 前端；cargo release；
    NSIS 打包）。默认未签名——签名钩子见 tools/packaging/sign-tool-hook.ps1。

    产物校验（R50 审查报告 Major 5/3）：
      - 安装包必须包含且仅包含一次 UAC helper（Tauri 自动随包的所有 bin）；
      - 不得含离线 payload（data\deps）与 .gitkeep（防止把 offline 安装包错标为 thin）；
      - 体积合理性检查（thin 安装包约 3 MB 级；> 30 MB 视为变体错贴）；
      - 实测 Authenticode 签名状态写入 manifest（-ConfigPath 签名配置有效时 signed=true）；
      - 把本次构建的 installer.nsi 复制到 dist-packages 作为校验证据（供 verify-artifacts 使用，
        避免共用 target\release\nsis\x64\installer.nsi 被后续构建覆盖导致误判）。

.EXAMPLE
    npm run package:thin

.EXAMPLE
    # 跳过构建，仅从已有 target\release 产物重新打点（CI 分步构建时用；会校验不是 offline 安装包）
    powershell -File tools/packaging/package-thin.ps1 -SkipBuild

.EXAMPLE
    # 带签名配置（先运行 sign-tool-hook.ps1 生成）
    powershell -File tools/packaging/package-thin.ps1 -ConfigPath target\packaging\tauri.sign.conf.json
#>
[CmdletBinding()]
param(
    [string]$OutDir,
    [switch]$SkipBuild,
    # 可选：用 --config 合并的自定义配置（如签名配置）；默认不使用。
    [string]$ConfigPath,
    # R101：复用预生成的源码归档（CI 分步：先 archive-app-source，再打包 thin/offline）。
    [string]$SourceArchivePath,
    # R101：允许从脏工作区生成源码归档（仅本地演练；发布校验会拒绝 treeClean=false）。
    [switch]$AllowDirtySource,
    # 7-Zip 完整版 7z.exe（安装包内容权威校验；不提供则自动探测完整版）。
    [string]$SevenZipPath,
    # 发布/CI 门禁：要求完整版 7-Zip 解包验证安装包内容。
    [switch]$Strict
)

. "$PSScriptRoot\common.ps1"

$exitCode = 0
try {
    $version = Assert-VersionConsistency
    $product = Get-TauriConfigProductName
    $startedUtc = (Get-Date).ToUniversalTime()
    $stamp = Format-BuildStamp -UtcDate $startedUtc
    $out = Resolve-PackagingOutDir -OutDir $OutDir
    Ensure-CargoOnPath

    Write-Section "Blushift thin 包（$product $version，$stamp）"

    # R101：GPL 对应源码（先于构建生成；thin 安装包同目录随附发布 + 安装器内嵌许可/声明资源）。
    Write-Section 'GPL 对应源码归档（blushift-<version>-source.zip）'
    $sourceArchive = Resolve-AppSourceArchive -OutDir $out -Version $version `
        -AllowDirtySource:$AllowDirtySource -SourceArchivePath $SourceArchivePath
    Assert-FileExists -Path $sourceArchive.Path -Description 'GPL 对应源码归档'
    Write-Note "源码归档：$($sourceArchive.Path)（$(Format-Bytes $sourceArchive.SizeBytes)，sha256 $($sourceArchive.Sha256)）"
    Write-Note "构建 commit：$($sourceArchive.Commit)（treeClean=$($sourceArchive.TreeClean)）"
    Write-Note "发布同目录证据：$($sourceArchive.SidecarFileName) / $($sourceArchive.OfferFileName) / $($sourceArchive.MetaFileName)"

    $extraArgs = @()
    $configDisplay = ''
    if ($ConfigPath) {
        Assert-FileExists -Path $ConfigPath -Description '配置覆盖文件（--config）'
        $resolvedConfig = (Resolve-Path -LiteralPath $ConfigPath).Path
        $extraArgs += @('--config', $resolvedConfig)
        $configDisplay = " --config `"$resolvedConfig`""
        Write-Note "使用配置覆盖：$resolvedConfig"
    }

    # R101：GPL 许可/源码声明随安装包落地（<install>\data\source），安装器内可核对许可全文。
    $targetPaths = Get-TauriTargetPaths
    $gplStage = Join-Path $targetPaths.TargetDir 'packaging\thin-gpl-resources'
    if (Test-Path -LiteralPath $gplStage) { Remove-Item -LiteralPath $gplStage -Recurse -Force }
    New-Item -ItemType Directory -Path $gplStage -Force | Out-Null
    Copy-Item -LiteralPath (Join-Path $script:RepoRoot 'LICENSE') -Destination (Join-Path $gplStage 'LICENSE') -Force
    Copy-Item -LiteralPath (Join-Path $script:RepoRoot 'NOTICE') -Destination (Join-Path $gplStage 'NOTICE') -Force
    $gplOfferPath = Join-Path $gplStage 'GPL-SOURCE-OFFER.txt'
    [System.IO.File]::WriteAllText($gplOfferPath, $sourceArchive.OfferText, (New-Object System.Text.UTF8Encoding($false)))
    Assert-FileExists -Path (Join-Path $gplStage 'LICENSE') -Description 'GPL 资源 staging LICENSE'
    Assert-FileExists -Path $gplOfferPath -Description 'GPL 资源 staging GPL-SOURCE-OFFER.txt'
    $resolvedGplStage = (Resolve-Path -LiteralPath $gplStage).Path
    $overlayConfig = Join-Path $targetPaths.TargetDir 'packaging\tauri.thin.conf.json'
    $overlay = [ordered]@{
        bundle = [ordered]@{
            resources = [ordered]@{
                $resolvedGplStage = 'data/source'
            }
        }
    }
    Write-JsonFile -Object $overlay -Path $overlayConfig
    $extraArgs += @('--config', $overlayConfig)
    $configDisplay += " --config `"$overlayConfig`""
    Write-Note "GPL 资源 overlay：$resolvedGplStage -> <install>\data\source（LICENSE/NOTICE/GPL-SOURCE-OFFER.txt）"

    if ($SkipBuild) {
        Write-Warn '已指定 -SkipBuild：跳过 tauri build，复用 target\release 现有产物（可能陈旧）。'
        $buildCommand = '（-SkipBuild）复用既有 target\release 产物，未执行 tauri build'
    }
    else {
        Write-Section '构建（npm run tauri build：beforeBuildCommand → 前端 + helper；cargo release；NSIS currentUser）'
        Invoke-TauriBuild -ExtraArgs $extraArgs
        $buildCommand = "npm run tauri -- build$configDisplay"
    }

    Write-Section '收集产物'
    $installer = Get-NsisInstaller -ExpectedVersion $version
    $appExe = Get-ReleaseAppExe
    $helperExe = Get-ReleaseHelperExe
    Write-Note "NSIS：$($installer.FullName)（$(Format-Bytes $installer.Length)）"
    Write-Note "exe ：$($appExe.FullName)（$(Format-Bytes $appExe.Length)）"
    Write-Note "helper：$($helperExe.FullName)（$(Format-Bytes $helperExe.Length)）"

    $helperPe = Assert-PeArchitecture -Path $helperExe.FullName -Expected 'x64' -Description "UAC helper（$($helperExe.Name)）"
    if ($helperPe.Subsystem -eq 3) {
        Write-Warn "release helper 为控制台子系统（PE Subsystem=3）；发布加固项：应在 helper 源码嵌 /MANIFESTUAC 或 GUI 子系统（见 docs/PACKAGING.md）。"
    }

    $artifacts = @()
    $artifacts += Copy-Artifact -Source $installer `
        -DestinationName "blushift-thin_${version}_${stamp}_x64-setup.exe" -OutDir $out
    $artifacts += Copy-Artifact -Source $appExe `
        -DestinationName "blushift-thin_${version}_${stamp}_x64.exe" -OutDir $out

    # ------------------------------------------------------------------
    # 安装包内容校验（不运行安装器；证据脚本随产物落地）
    # ------------------------------------------------------------------
    Write-Section '校验安装包内容（thin：无 data\deps / 单份 helper / 无 .gitkeep）'
    $paths = Get-TauriTargetPaths
    $evidence = Copy-InstallerEvidence -NsisScriptPath $paths.NsisScriptPath `
        -OutDir $out -BaseName "blushift-thin_${version}_${stamp}"
    $installerCopy = Join-Path $out $artifacts[0].file
    $contents = Test-InstallerPayloadContent -InstallerPath $installerCopy `
        -NsisScriptPath (Join-Path $out $evidence.file) `
        -PayloadFiles @() `
        -RequiredTopLevelFiles @('blushift-drive-helper.exe') `
        -RequiredPayloadPaths @() `
        -PayloadPrefix 'data/deps' `
        -ExtraExpectedTargets @('data/source/LICENSE', 'data/source/NOTICE', 'data/source/GPL-SOURCE-OFFER.txt') `
        -ForbiddenFragments @('libmmbd64.dll', 'libmmbd.dll', 'mpv-register', 'mpv-unregister', 'makemkvcon', 'makemkv', 'keydb.cfg', 'keydb') `
        -SevenZipPath $SevenZipPath `
        -HashMode 'none' `
        -RequireFullVerification:($Strict.IsPresent)

    if ([int]$contents.payloadFileCount -ne 0) {
        throw ("thin 安装包内出现 data\deps payload（$($contents.payloadFileCount) 条 File 指令）：" +
            "当前 target\release 产物很可能是 offline 构建；请重新执行 package-thin 完整构建，不要用 -SkipBuild 复用。")
    }
    $nsisTargets = Get-NsisFileTargets -NsisScriptPath (Join-Path $out $evidence.file)
    $allTargets = @($nsisTargets | ForEach-Object { ConvertTo-NormalizedTargetPath -Target $_.Target })
    if (@($allTargets | Where-Object { $_ -eq '.gitkeep' }).Count -gt 0) {
        throw 'thin 安装包含 .gitkeep（resources 映射未按 R50 修复：应移除 bundle.resources 的 binaries/ 映射）。'
    }
    # R101：GPL 许可/源码声明必须在安装器内；源码归档本身不入 thin 安装包（随发布目录同源提供）。
    $gplTargets = @($allTargets | Where-Object { $_ -like 'data/source/*' } | Sort-Object)
    $expectedGplTargets = @('data/source/GPL-SOURCE-OFFER.txt', 'data/source/LICENSE', 'data/source/NOTICE')
    if ((($gplTargets -join '|')) -ne (($expectedGplTargets | Sort-Object) -join '|')) {
        throw ("thin 安装包内 GPL 许可/声明资源集合异常：实际 [$($gplTargets -join ', ')]，期望 [$($expectedGplTargets -join ', ')]。" +
            "请完整构建（-SkipBuild 复用旧产物不满足 GPL 随包许可要求）。")
    }
    $embeddedArchives = @($allTargets | Where-Object { $_ -like '*-source.zip' })
    if ($embeddedArchives.Count -gt 0) {
        throw "thin 安装包内不应内嵌源码归档（$($embeddedArchives -join ', ')）：源码归档应与安装包同目录发布。"
    }
    $installerBytes = [long](Get-Item -LiteralPath $installerCopy).Length
    if ($installerBytes -gt 30MB) {
        throw ("thin 安装包体积异常：$(Format-Bytes $installerBytes)（> 30 MB）。" +
            "很可能把 offline 安装包错标为 thin；请检查 target\release\bundle\nsis 是否被 offline 构建覆盖后直接 -SkipBuild。")
    }
    if ($installerBytes -lt 1MB) {
        throw "thin 安装包体积异常偏小：$(Format-Bytes $installerBytes)（< 1 MB），安装包可能未正确生成。"
    }
    $appExeBytes = [long](Get-Item -LiteralPath (Join-Path $out $artifacts[1].file)).Length
    if ($appExeBytes -lt 2MB -or $appExeBytes -gt 40MB) {
        throw "thin 主程序体积异常：$(Format-Bytes $appExeBytes)（预期 2~40 MB）。"
    }

    # ------------------------------------------------------------------
    # 签名（实测；不硬编码 signed）
    # ------------------------------------------------------------------
    $installerSig = Get-CodeSignatureInfo -Path $installerCopy
    $appSig = Get-CodeSignatureInfo -Path (Join-Path $out $artifacts[1].file)
    $badSigStatuses = @('HashMismatch', 'NotTrusted', 'UnknownError', 'Error', 'NotSupported')
    foreach ($sigPair in @(
            @{ name = $artifacts[0].file; info = $installerSig },
            @{ name = $artifacts[1].file; info = $appSig }
        )) {
        if ($badSigStatuses -contains $sigPair.info.status) {
            throw "产物签名状态异常（$($sigPair.info.status)：$($sigPair.info.statusMessage)）：$($sigPair.name)"
        }
    }
    $signed = ($installerSig.status -eq 'Valid')
    if ($ConfigPath -and -not $signed) {
        Write-Warn "提供了 -ConfigPath 但安装包签名状态为 $($installerSig.status)（$($installerSig.statusMessage)）；manifest 将记录 signed=false。"
    }
    if ($signed) {
        Write-Note "签名：Valid（$($installerSig.signerSubject)）"
    }
    else {
        Write-Note "签名：$($installerSig.status)（未签名策略，见 docs/PACKAGING.md）"
    }

    $manifest = New-Manifest -Variant 'thin' -Version $version -Stamp $stamp `
        -BuildCommand $buildCommand -Artifacts $artifacts -StartedAtUtc $startedUtc.ToString('yyyy-MM-ddTHH:mm:ssZ') -Extra @{
        description       = '仅应用本体；mpv / JRE 由依赖向导在线安装或离线 zip 导入（单 exe 无 UAC helper，驱动模式不可用，见 docs/PACKAGING.md）'
        skippedBuild      = [bool]$SkipBuild
        signed            = $signed
        signature         = [ordered]@{
            installer = $installerSig
            appExe    = $appSig
        }
        signingNote       = '默认未签名构建；启用方法见 tools/packaging/sign-tool-hook.ps1 与 docs/PACKAGING.md'
        installerContents = $contents
        sourceArchive     = (ConvertTo-AppSourceArchiveManifestEntry -ArchiveInfo $sourceArchive -Embedded $false `
            -Location 'dist-packages：与 thin 安装包同目录发布（同一 blushift-<version>-source.zip 亦随 offline 包提供）；安装器内嵌 data\source\GPL-SOURCE-OFFER.txt（written offer）')
        gplCompliance     = [ordered]@{
            license                 = 'GPL-3.0-or-later（仓库根 LICENSE / NOTICE）'
            sourceArchive           = $sourceArchive.FileName
            sourceArchiveSha256     = $sourceArchive.Sha256
            sourceOffer             = $sourceArchive.OfferFileName
            embeddedLicenseFiles    = @('data/source/LICENSE', 'data/source/NOTICE', 'data/source/GPL-SOURCE-OFFER.txt')
            embeddedSourceArchive   = $false
            thirdPartySources       = 'deps-lock.json sourceUrls/sourceArchiveUrl；tools/packaging/archive-sources.ps1（cyanrip/libcdio 材料保留）；installer data\source\GPL-SOURCE-OFFER.txt'
        }
        helper            = [ordered]@{
            file         = $helperExe.Name
            sizeBytes    = [long]$helperExe.Length
            sha256       = Get-FileSha256Hex -Path $helperExe.FullName
            architecture = $helperPe.Architecture
            subsystem    = $helperPe.Subsystem
            bundling     = '同一 crate 的第二个 bin；由 Tauri 自动随包安装到 $INSTDIR（单条 File 指令，构建后校验）'
        }
        versionConsistency = 'tauri.conf.json / package.json / Cargo.toml 一致（构建时 Assert-VersionConsistency）'
    }
    $manifestPath = Join-Path $out "blushift-thin_${version}_${stamp}.manifest.json"
    Write-JsonFile -Object $manifest -Path $manifestPath

    Write-Section '完成'
    foreach ($artifact in $artifacts) {
        Write-Host ("    {0}" -f $artifact.file)
        Write-Host ("      大小   : {0} ({1} B)" -f $artifact.size, $artifact.sizeBytes)
        Write-Host ("      SHA256 : {0}" -f $artifact.sha256)
    }
    Write-Host ("    证据   : {0}（installer.nsi）" -f $evidence.file)
    Write-Host ("    源码   : {0}（{1} B，sha256 {2}）" -f $sourceArchive.FileName, $sourceArchive.SizeBytes, $sourceArchive.Sha256)
    Write-Host ("    源码声明: {0}" -f $sourceArchive.OfferFileName)
    Write-Host ("    helper : {0}（{1} B，{2}）" -f $helperExe.Name, $helperExe.Length, $helperPe.Architecture)
    Write-Host ("    签名   : {0}" -f $installerSig.status)
    Write-Host "    manifest : $manifestPath"
    Write-Host ''
    Write-Host "产物目录：$out" -ForegroundColor Green
}
catch {
    Write-Host ''
    Write-Host "thin 打包失败：$($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
}
exit $exitCode
